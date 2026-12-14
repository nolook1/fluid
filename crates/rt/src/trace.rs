// SPDX-License-Identifier: MPL-2.0
//! Request tracing with passports (spec §7.4, Phase 5).
//!
//! A client starts a trace by giving its requests a passport with a trace
//! id, the [`TRACE`] flag and a deadline ([`begin`]). The substrate carries
//! that passport to every cell the work reaches, and no cell can drop it
//! (`substrate_core::passport::outgoing`). Each server loop
//! (`idl::serve`) logs one line per traced request it serves:
//!
//! ```text
//! trace 3f2a9c01: fs served op 3 for badge 9 in 412 us, deadline slack 47390 us
//! ```
//!
//! so the serial log shows the request's path through every cell. The
//! lines go straight to the debug console, never through a cell, so a
//! trace does not trace itself.

use crate::abi::Passport;
use crate::{ipc, sys};
use core::sync::atomic::{AtomicU64, Ordering};

pub use substrate_core::passport::{EXHAUSTED, TRACE};

static TSC_KHZ: AtomicU64 = AtomicU64::new(0);

/// Nanoseconds since boot (from the TSC), the time base of deadlines.
pub fn now_ns() -> u64 {
    let mut khz = TSC_KHZ.load(Ordering::Relaxed);
    if khz == 0 {
        khz = sys::tsc_khz().max(1);
        TSC_KHZ.store(khz, Ordering::Relaxed);
    }
    // Without 128-bit arithmetic, which IR cells lack.
    let t = sys::rdtsc();
    t / khz * 1_000_000 + t % khz * 1_000_000 / khz
}

/// Starts a trace: this thread's following requests carry a new trace
/// id and a deadline `budget_ns` from now. Returns the id.
pub fn begin(budget_ns: u64) -> u64 {
    let t = sys::rdtsc();
    let id = (t ^ t >> 29 ^ t << 17) & 0xffff_ffff;
    ipc::set_passport(Passport {
        deadline_ns: now_ns() + budget_ns,
        energy_budget: 0,
        trace_id: [id, 0],
        flags: TRACE,
    });
    id
}

/// Ends this thread's trace (its requests carry no passport again).
pub fn end() {
    ipc::set_passport(Passport::default());
}

/// The passport of the request being served, if it is traced.
pub fn current() -> Option<Passport> {
    let p = ipc::passport();
    if p.flags & TRACE != 0 { Some(p) } else { None }
}

/// Logs that this cell served operation `label` of traced request `p`
/// for `badge`, starting at TSC `t0`. The slack is the time left before
/// the deadline (negative: missed).
pub fn served(p: &Passport, label: u64, badge: u64, t0: u64) {
    let slack = (p.deadline_ns as i64).wrapping_sub(now_ns() as i64) / 1000;
    let khz = TSC_KHZ.load(Ordering::Relaxed).max(1); // set by `now_ns`
    let us = (sys::rdtsc() - t0) * 1000 / khz;
    crate::println!(
        "trace {:08x}: {} served op {label} for badge {badge} in {us} us, deadline slack {slack} us",
        p.trace_id[0],
        crate::cell::name()
    );
}
