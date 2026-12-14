// SPDX-License-Identifier: MPL-2.0
//! The tick counter, and the timer that drives it.
//!
//! The timer only preempts: nothing in the substrate sleeps on it (cells
//! wait on notifications and endpoints). So it runs only while a thread
//! does, and stops when the processor goes idle (Phase 10, tickless
//! idle): an idle system takes no interrupts unless a device sends one.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Tick period in milliseconds.
pub const PERIOD_MS: u32 = 10;

static TICKS: AtomicU64 = AtomicU64::new(0);
static RUNNING: AtomicBool = AtomicBool::new(false);
/// Interrupts that woke the processor from idle.
static WAKEUPS: AtomicU64 = AtomicU64::new(0);

pub fn tick() {
    TICKS.fetch_add(1, Ordering::Relaxed);
}

pub fn ticks() -> u64 {
    TICKS.load(Ordering::Relaxed)
}

/// Starts the periodic timer.
pub fn start() {
    crate::apic::start_timer(PERIOD_MS);
    RUNNING.store(true, Ordering::Relaxed);
}

/// A thread is about to run (`true`) or the processor goes idle
/// (`false`): the timer runs only in the first case.
pub fn needed(yes: bool) {
    if RUNNING.swap(yes, Ordering::Relaxed) != yes {
        if yes {
            crate::apic::start_timer(PERIOD_MS);
        } else {
            crate::apic::stop_timer();
        }
    }
}

/// An interrupt arrived while the processor was idle.
pub fn woke() {
    WAKEUPS.fetch_add(1, Ordering::Relaxed);
}

pub fn wakeups() -> u64 {
    WAKEUPS.load(Ordering::Relaxed)
}
