// SPDX-License-Identifier: MPL-2.0
//! init's heap, for the IR compiler (the sandbox rung, Phase 4).
//!
//! Frames mapped at [`BASE`]: blocks of up to 64 KiB come in power-of-two
//! size classes with free lists (Phase 9: the optimising compiler frees
//! many small blocks per function, which a pure bump allocator never got
//! back); larger blocks are bumped, and freeing the most recent one, or
//! growing it, works in place. Once every block is freed the whole heap
//! is reused. That fits how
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
    /// Start of the most recent large block, for in-place free and growth.
    last: AtomicU64,
    live: AtomicU64,
    /// Free blocks of each small size class (16 B to 64 KiB, powers of
    /// two), linked through their first word; 0 ends a list.
    free: [AtomicU64; CLASSES],
}

const CLASSES: usize = 13;
const MIN_CLASS: u32 = 4;

/// The size class of a layout, if it is small: blocks of `1 << (k + 4)`
/// bytes, carved at a multiple of their size (or of 4 KiB).
fn class(l: Layout) -> Option<usize> {
    let size = l.size().max(l.align()).max(1 << MIN_CLASS).next_power_of_two();
    let k = size.trailing_zeros() - MIN_CLASS;
    ((k as usize) < CLASSES && l.align() <= 4096).then_some(k as usize)
}

#[global_allocator]
static HEAP: Bump = Bump {
    end: AtomicU64::new(0),
    next: AtomicU64::new(BASE),
    last: AtomicU64::new(0),
    live: AtomicU64::new(0),
    free: [const { AtomicU64::new(0) }; CLASSES],
};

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

impl Bump {
    fn carve(&self, size: u64, align: u64) -> *mut u8 {
        let at = self.next.load(Relaxed).next_multiple_of(align);
        let end = at + size;
        if end > self.end.load(Relaxed) {
            return core::ptr::null_mut();
        }
        self.next.store(end, Relaxed);
        at as *mut u8
    }
}

// SAFETY: blocks never overlap: each is carved above `next` or taken from
// a free list it was put on when freed; a large block's space is reused
// only when it is the most recent one or once no block is live.
unsafe impl GlobalAlloc for Bump {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = match class(l) {
            Some(k) => {
                let head = self.free[k].load(Relaxed);
                if head != 0 {
                    // SAFETY: a free block of this class holds the next one.
                    self.free[k].store(unsafe { *(head as *const u64) }, Relaxed);
                    head as *mut u8
                } else {
                    let size = 1u64 << (k as u32 + MIN_CLASS);
                    // The most recent large block can no longer grow in place.
                    self.last.store(0, Relaxed);
                    self.carve(size, size.min(4096))
                }
            }
            None => {
                let p = self.carve(l.size() as u64, l.align() as u64);
                self.last.store(p as u64, Relaxed);
                p
            }
        };
        if !p.is_null() {
            self.live.fetch_add(1, Relaxed);
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, l: Layout) {
        if self.live.fetch_sub(1, Relaxed) == 1 {
            // Nothing is live: start again from an empty heap.
            self.next.store(BASE, Relaxed);
            self.last.store(0, Relaxed);
            self.free.iter().for_each(|f| f.store(0, Relaxed));
            return;
        }
        match class(l) {
            Some(k) => {
                // SAFETY: the block is at least 16 bytes and no longer used.
                unsafe { *(ptr as *mut u64) = self.free[k].load(Relaxed) };
                self.free[k].store(ptr as u64, Relaxed);
            }
            None if ptr as u64 == self.last.load(Relaxed) => {
                self.next.store(ptr as u64, Relaxed);
                self.last.store(0, Relaxed);
            }
            None => {}
        }
    }

    unsafe fn realloc(&self, ptr: *mut u8, l: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: the caller's contract for `realloc`.
        let new_l = unsafe { Layout::from_size_align_unchecked(new_size, l.align()) };
        if let Some(k) = class(l)
            && class(new_l) == Some(k)
        {
            return ptr;
        }
        if class(l).is_none() && class(new_l).is_none() && ptr as u64 == self.last.load(Relaxed) {
            let end = ptr as u64 + new_size as u64;
            if end <= self.end.load(Relaxed) {
                self.next.store(end, Relaxed);
                return ptr;
            }
            return core::ptr::null_mut();
        }
        // SAFETY: as above.
        unsafe {
            let new = self.alloc(new_l);
            if !new.is_null() {
                core::ptr::copy_nonoverlapping(ptr, new, l.size().min(new_size));
                self.dealloc(ptr, l);
            }
            new
        }
    }
}
