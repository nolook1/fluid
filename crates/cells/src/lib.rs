// SPDX-License-Identifier: MPL-2.0
//! Code shared by the Phase 2 cells. Each cell is a binary in `src/bin`.

#![no_std]

pub mod font;
pub mod input;
pub mod ui;
pub mod virtio;
pub mod window;

/// Fault injection for kernel-undo tests: with the `inject-faults`
/// feature, crashes the cell at `point` with probability 1 in `rate`,
/// alternating between an invalid instruction and a wild write. Without
/// the feature it does nothing.
#[inline(always)]
pub fn maybe_crash(point: &str, rate: u64) {
    #[cfg(feature = "inject-faults")]
    {
        use core::sync::atomic::{AtomicU64, Ordering};
        static STATE: AtomicU64 = AtomicU64::new(0);
        // The clock is mixed in on every draw: the state below lives in
        // the cell's memory, which a checkpoint rollback restores, and a
        // replayed request must not crash again just because the
        // generator repeated itself.
        let mut x = STATE.load(Ordering::Relaxed) ^ rt::sys::rdtsc() | 1;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        STATE.store(x, Ordering::Relaxed);
        if x % rate == 0 {
            rt::println!("inject: crashing at {point}");
            // In an IR cell: a trap, alternating between an out-of-bounds
            // write and `unreachable` (an abort).
            #[cfg(target_arch = "x86")]
            {
                if x & 0x100 == 0 {
                    // SAFETY: deliberately out of bounds of the cell's
                    // memory; the compiled code traps before the store.
                    unsafe { core::ptr::write_volatile(0xffff_fff0usize as *mut u64, x) };
                }
                rt::sys::abort();
            }
            #[cfg(not(target_arch = "x86"))]
            if x & 0x100 == 0 {
                // SAFETY: deliberately raises #UD; nothing after it runs.
                unsafe { core::arch::asm!("ud2", options(noreturn)) }
            }
            // SAFETY: deliberately faults; no memory is mapped at 8.
            #[cfg(not(target_arch = "x86"))]
            unsafe {
                core::ptr::write_volatile(8 as *mut u64, x)
            };
        }
    }
    #[cfg(not(feature = "inject-faults"))]
    let _ = (point, rate);
}

/// A shared 4 KiB frame mapped in this cell, viewed as bytes.
pub struct Shared(pub u64);

impl Shared {
    pub fn bytes(&self) -> &'static mut [u8; 4096] {
        // SAFETY: the supervisor (heap frames) or `rt::cell::map_attached`
        // mapped a whole read-write page at this address for the life of
        // the cell. The peer may change it concurrently only while this
        // cell is blocked in a call or waiting for a request, never while
        // the returned slice is in use, because the interfaces are
        // synchronous.
        unsafe { &mut *(self.0 as *mut [u8; 4096]) }
    }
}
