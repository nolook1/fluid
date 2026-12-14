// SPDX-License-Identifier: MPL-2.0
//! The tick counter. Scheduling decisions on ticks come with threads.

use core::sync::atomic::{AtomicU64, Ordering};

/// Tick period in milliseconds.
pub const PERIOD_MS: u32 = 10;

static TICKS: AtomicU64 = AtomicU64::new(0);

pub fn tick() {
    TICKS.fetch_add(1, Ordering::Relaxed);
}

pub fn ticks() -> u64 {
    TICKS.load(Ordering::Relaxed)
}
