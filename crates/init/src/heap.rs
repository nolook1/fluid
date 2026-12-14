// SPDX-License-Identifier: MPL-2.0
//! init's heap, for the IR compiler (the sandbox rung, Phase 4).
//!
//! A bump allocator over frames mapped at [`BASE`]: allocation moves a
//! pointer; freeing the most recent block, or growing it, works in place;
//! and once every block is freed the whole heap is reused. That fits how
//! the supervisor uses it: decode, compile and copy one module, drop
//! everything, start the next. init has one thread here (the user-mode
//! tests that start a second one never allocate).

use crate::Slots;
use core::alloc::{GlobalAlloc, Layout};
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
use rt::sys::{self, init_slots as slots, kind, perm};

const BASE: u64 = 0x2000_0000;
/// 8 MiB: compiling one cell peaks at about 2.5 MiB (measured on the
/// Phase 4 cells), and a bump allocator wastes some of what it frees.
pub const PAGES: u64 = 2048;

struct Bump {
    /// End of the mapped heap (0 until `init`).
    end: AtomicU64,
    next: AtomicU64,
    /// Start of the most recent block, for in-place free and growth.
    last: AtomicU64,
    live: AtomicU64,
}

#[global_allocator]
static HEAP: Bump =
    Bump { end: AtomicU64::new(0), next: AtomicU64::new(BASE), last: AtomicU64::new(0), live: AtomicU64::new(0) };

/// Maps the heap's frames. Called once, before anything allocates.
pub fn init(s: &mut Slots) -> Result<(), &'static str> {
    if HEAP.end.load(Relaxed) != 0 {
        return Ok(());
    }
    for i in 0..PAGES {
        let f = s.take();
        sys::retype(slots::MEMORY, kind::FRAME, 1, slots::SELF_CAP_TABLE, f)
            .map_err(|_| "out of memory for the heap")?;
        sys::map(slots::SELF_SPACE, f, BASE + i * 4096, perm::READ | perm::WRITE).map_err(|_| "cannot map the heap")?;
    }
    HEAP.end.store(BASE + PAGES * 4096, Relaxed);
    Ok(())
}

// SAFETY: blocks never overlap: each is carved above `next`, and space is
// reused only for the most recent block or once no block is live.
unsafe impl GlobalAlloc for Bump {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let at = self.next.load(Relaxed).next_multiple_of(l.align() as u64);
        let end = at + l.size() as u64;
        if end > self.end.load(Relaxed) {
            return core::ptr::null_mut();
        }
        self.next.store(end, Relaxed);
        self.last.store(at, Relaxed);
        self.live.fetch_add(1, Relaxed);
        at as *mut u8
    }

    unsafe fn dealloc(&self, ptr: *mut u8, _: Layout) {
        if self.live.fetch_sub(1, Relaxed) == 1 {
            self.next.store(BASE, Relaxed);
            self.last.store(0, Relaxed);
        } else if ptr as u64 == self.last.load(Relaxed) {
            self.next.store(ptr as u64, Relaxed);
            self.last.store(0, Relaxed);
        }
    }

    unsafe fn realloc(&self, ptr: *mut u8, l: Layout, new_size: usize) -> *mut u8 {
        if ptr as u64 == self.last.load(Relaxed) {
            let end = ptr as u64 + new_size as u64;
            if end <= self.end.load(Relaxed) {
                self.next.store(end, Relaxed);
                return ptr;
            }
            return core::ptr::null_mut();
        }
        // SAFETY: the caller's contract for `realloc`.
        unsafe {
            let new = self.alloc(Layout::from_size_align_unchecked(new_size, l.align()));
            if !new.is_null() {
                core::ptr::copy_nonoverlapping(ptr, new, l.size().min(new_size));
                self.dealloc(ptr, l);
            }
            new
        }
    }
}
