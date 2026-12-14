// SPDX-License-Identifier: MPL-2.0
//! Memory-pressure workload (Phase 7): touches more pages than its pager
//! keeps resident, and measures the stalls.
//!
//! Its paged window is [`PAGES`] pages; the pager keeps 32 of them
//! resident. Each round touches a hot set (most touches on 16 pages, the
//! rest on 12 warm ones, about a third of them writes), then reads 8 cold
//! pages in turn, like a scan through a file. The pattern comes from a
//! fixed seed, so every run touches the same pages in the same order.
//! An LRU-like policy keeps the hot set resident through the scans; FIFO
//! evicts hot pages simply because they were loaded long ago.
//!
//! Every page holds a stamp the workload also keeps outside the window, so
//! a page that comes back from the pager with the wrong contents is
//! counted as a data error (the test fails on any).

#![no_std]
#![no_main]

use interfaces::{Pager, Pressure, serve_pressure};
use interfaces::{PagerClient, pager};
use rt::{cell, println, sys};

rt::manifest!(b"name=pressure\nprovides=pressure\nuses=pager\npager=pager\n");
rt::cell_main!(main);

const PAGES: u64 = 128;
const HOT: u64 = 16;
const WARM: u64 = 12;
const COLD_FIRST: u64 = HOT + WARM;
const HOT_TOUCHES: u32 = 64;
const SCAN: u32 = 8;

struct Workload {
    pager: PagerClient,
    attached: bool,
    /// What each page should hold.
    stamps: [u32; PAGES as usize],
}

/// xorshift64: a fixed, reproducible sequence.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

#[derive(Default)]
struct Stalls {
    touches: u64,
    count: u64,
    cycles: u64,
    worst: u64,
    errors: u64,
}

impl Workload {
    fn touch(&mut self, page: u64, write: bool, threshold: u64, st: &mut Stalls) {
        let p = (cell::PAGED_BASE + page * 4096) as *mut u32;
        let t0 = sys::rdtsc();
        // SAFETY: the paged window: the pager maps the page on a fault and
        // this thread resumes once it has.
        unsafe {
            if write {
                self.stamps[page as usize] += 1;
                p.write_volatile(self.stamps[page as usize]);
            } else if p.read_volatile() != self.stamps[page as usize] {
                st.errors += 1;
            }
        }
        let dt = sys::rdtsc() - t0;
        st.touches += 1;
        if dt > threshold {
            st.count += 1;
            st.cycles += dt;
            st.worst = st.worst.max(dt);
        }
    }
}

impl Pressure for Workload {
    fn run(&mut self, policy: u64, rounds: u64) -> Result<u64, u64> {
        if !self.attached {
            self.pager.attach(cell::SELF_SPACE)?;
            self.attached = true;
        }
        self.pager.reset(policy, PAGES)?;
        self.stamps = [0; PAGES as usize];
        let khz = sys::tsc_khz().max(1);
        // A touch slower than 5 µs is a stall: no hit takes that long.
        let threshold = khz * 5 / 1000;
        let mut rng = Rng(0x5eed_f00d_1234_5678);
        let mut st = Stalls::default();
        let mut cursor = 0;
        for _ in 0..rounds {
            for _ in 0..HOT_TOUCHES {
                let r = rng.next();
                let page = if r % 10 < 8 { (r >> 8) % HOT } else { HOT + (r >> 8) % WARM };
                self.touch(page, (r >> 32).is_multiple_of(3), threshold, &mut st);
            }
            for _ in 0..SCAN {
                self.touch(COLD_FIRST + cursor, false, threshold, &mut st);
                cursor = (cursor + 1) % (PAGES - COLD_FIRST);
            }
        }
        let stat = |p: &mut PagerClient, which| p.stat(which).unwrap_or(0);
        let faults = stat(&mut self.pager, pager::FAULTS);
        let writebacks = stat(&mut self.pager, pager::WRITEBACKS);
        let pager_us = stat(&mut self.pager, pager::CYCLES) * 1000 / khz;
        println!(
            "pressure: {}: {} touches, {faults} faults, {} stalls measured ({} us stalled, worst {} us), {writebacks} \
             write-backs, pager busy {pager_us} us, {} data errors",
            pager::policy_name(policy),
            st.touches,
            st.count,
            st.cycles * 1000 / khz,
            st.worst * 1000 / khz,
            st.errors
        );
        if st.errors > 0 {
            return Err(rt::idl::err::IO);
        }
        Ok(faults)
    }
}

fn main() -> ! {
    let mut w = Workload { pager: PagerClient::new(cell::USES), attached: false, stamps: [0; PAGES as usize] };
    serve_pressure(&mut w, cell::SERVE, cell::FIRST_FREE)
}
