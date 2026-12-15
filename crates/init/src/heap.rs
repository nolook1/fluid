// SPDX-License-Identifier: MPL-2.0
//! init's heap, for the IR compiler (the sandbox rung, Phase 4).
//!
//! Frames mapped at [`BASE`]. Blocks of up to 4 KiB come in power-of-two
//! size classes with free lists; larger ones come from an address-ordered
//! free list that merges neighbours (first fit), or from the uncarved top,
//! where the last block can also grow in place. Phase 9's optimiser and
//! register allocator free many blocks per function, which the earlier
//! bump allocator never got back. Once every block is freed the whole
//! heap is reused. That fits how
//! the supervisor uses it: decode, compile and copy one module, drop
//! everything, start the next. init has one thread here (the user-mode
//! tests that start a second one never allocate).

use crate::Slots;
use core::alloc::{GlobalAlloc, Layout};
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
use rt::sys::{self, init_slots as slots, kind, perm};

const BASE: u64 = 0x2000_0000;
/// At most 10 MiB: compiling one cell peaks at about 2.5 MiB (measured on
/// the Phase 4 cells), and a bump allocator wastes some of what it frees.
/// Pages are mapped as the carved top first reaches them (Phase 10), so
/// init holds its high-water mark, not the maximum. It was 8 MiB until
/// 0.1.1, whose cells' code is about 8% larger: a boot that reads the
/// native-code cache from disk (a 2 MiB buffer) and compiles one cell
/// whose entry failed its check ran out of it.
pub const PAGES: u64 = 2560;

struct Bump {
    /// End of the mapped heap (0 until `init`).
    end: AtomicU64,
    /// Slot of the frame for heap page 0; page `i` is in slot `first + i`.
    first: AtomicU64,
    /// Top of the carved part of the heap.
    next: AtomicU64,
    live: AtomicU64,
    /// Free blocks of each small size class (16 B to 4 KiB, powers of
    /// two), linked through their first word; 0 ends a list.
    free: [AtomicU64; CLASSES],
    /// Free large blocks, in address order, each holding (next, size) in
    /// its first two words; neighbours are merged.
    large: AtomicU64,
}

const CLASSES: usize = 9;
const MIN_CLASS: u32 = 4;

/// The size class of a layout, if it is small: blocks of `1 << (k + 4)`
/// bytes, carved at a multiple of their size.
fn class(l: Layout) -> Option<usize> {
    let size = l.size().max(l.align()).max(1 << MIN_CLASS).next_power_of_two();
    let k = size.trailing_zeros() - MIN_CLASS;
    ((k as usize) < CLASSES).then_some(k as usize)
}

/// A large block's size as carved: a multiple of 16.
fn large_size(l: Layout) -> u64 {
    (l.size() as u64).next_multiple_of(16)
}

#[global_allocator]
static HEAP: Bump = Bump {
    end: AtomicU64::new(0),
    first: AtomicU64::new(0),
    next: AtomicU64::new(BASE),
    live: AtomicU64::new(0),
    free: [const { AtomicU64::new(0) }; CLASSES],
    large: AtomicU64::new(0),
};

/// Maps the heap's frames. Called once, before anything allocates.
pub fn init(s: &mut Slots) -> Result<(), &'static str> {
    if HEAP.end.load(Relaxed) != 0 {
        return Ok(());
    }
    // Slots for every page, filled as the heap grows.
    HEAP.first.store(s.0, Relaxed);
    s.0 += PAGES;
    HEAP.end.store(BASE, Relaxed);
    if HEAP.grow(BASE + 4096) { Ok(()) } else { Err("out of memory for the heap") }
}

/// Bytes of heap mapped so far (its high-water mark).
pub fn mapped() -> u64 {
    HEAP.end.load(Relaxed).saturating_sub(BASE)
}

/// The two words of a free large block.
///
/// # Safety
/// `at` must be a free large block of the heap.
unsafe fn node(at: u64) -> &'static mut [u64; 2] {
    // SAFETY: per the contract, 16 free, aligned bytes.
    unsafe { &mut *(at as *mut [u64; 2]) }
}

impl Bump {
    /// Maps heap pages until the heap reaches `to`; false if it cannot.
    fn grow(&self, to: u64) -> bool {
        while self.end.load(Relaxed) < to {
            let end = self.end.load(Relaxed);
            let i = (end - BASE) / 4096;
            if i >= PAGES {
                return false;
            }
            let f = self.first.load(Relaxed) + i;
            if sys::retype(slots::MEMORY, kind::FRAME, 1, slots::SELF_CAP_TABLE, f).is_err()
                || sys::map(slots::SELF_SPACE, f, end, perm::READ | perm::WRITE).is_err()
            {
                return false;
            }
            self.end.store(end + 4096, Relaxed);
        }
        true
    }

    fn carve(&self, size: u64, align: u64) -> *mut u8 {
        let at = self.next.load(Relaxed).next_multiple_of(align);
        let end = at + size;
        if end > self.end.load(Relaxed) && !self.grow(end) {
            return core::ptr::null_mut();
        }
        if at > self.next.load(Relaxed) {
            // Keep the alignment gap, if it is big enough to be useful.
            self.free_large(self.next.load(Relaxed), at - self.next.load(Relaxed));
        }
        self.next.store(end, Relaxed);
        at as *mut u8
    }

    /// First fit in the large free list, splitting what is left over.
    fn take_large(&self, size: u64, align: u64) -> *mut u8 {
        let mut prev = 0u64;
        let mut cur = self.large.load(Relaxed);
        while cur != 0 {
            // SAFETY: `cur` is on the free list.
            let [next, len] = *unsafe { node(cur) };
            let at = cur.next_multiple_of(align);
            if at + size <= cur + len {
                // Unlink, then give back the front and tail remainders.
                if prev == 0 {
                    self.large.store(next, Relaxed);
                } else {
                    // SAFETY: `prev` is on the free list.
                    unsafe { node(prev)[0] = next };
                }
                self.free_large(cur, at - cur);
                self.free_large(at + size, cur + len - (at + size));
                return at as *mut u8;
            }
            prev = cur;
            cur = next;
        }
        core::ptr::null_mut()
    }

    /// Returns `[at, at + len)` to the large free list, merging it with
    /// its neighbours, or to the uncarved top if it ends there.
    fn free_large(&self, at: u64, len: u64) {
        if len < 16 {
            return; // too small to track; lost until the heap empties
        }
        if at + len == self.next.load(Relaxed) {
            self.next.store(at, Relaxed);
            // The last free block may now touch the top as well.
            let mut prev = 0u64;
            let mut cur = self.large.load(Relaxed);
            while cur != 0 {
                // SAFETY: on the free list.
                let [next, len] = *unsafe { node(cur) };
                if next == 0 && cur + len == at {
                    if prev == 0 {
                        self.large.store(0, Relaxed);
                    } else {
                        // SAFETY: on the free list.
                        unsafe { node(prev)[0] = 0 };
                    }
                    self.next.store(cur, Relaxed);
                }
                prev = cur;
                cur = next;
            }
            return;
        }
        let mut prev = 0u64;
        let mut cur = self.large.load(Relaxed);
        while cur != 0 && cur < at {
            prev = cur;
            // SAFETY: on the free list.
            cur = unsafe { node(cur)[0] };
        }
        let (mut start, mut size, mut next) = (at, len, cur);
        // Merge with the following block.
        if cur != 0 && at + len == cur {
            // SAFETY: on the free list.
            let [n, l] = *unsafe { node(cur) };
            size += l;
            next = n;
        }
        // Merge with the preceding block, or link after it.
        // SAFETY: `prev` (if any) is on the free list; `start` is free.
        unsafe {
            if prev != 0 && prev + node(prev)[1] == start {
                start = prev;
                size += node(prev)[1];
                *node(start) = [next, size];
            } else {
                *node(start) = [next, size];
                if prev == 0 {
                    self.large.store(start, Relaxed);
                } else {
                    node(prev)[0] = start;
                }
            }
        }
    }
}

// SAFETY: blocks never overlap: each is carved above `next`, or taken
// from a free list it was put on when freed, and free lists hold only
// blocks no one uses.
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
                    self.carve(size, size)
                }
            }
            None => {
                let (size, align) = (large_size(l), (l.align() as u64).max(16));
                let p = self.take_large(size, align);
                if p.is_null() { self.carve(size, align) } else { p }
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
            self.free.iter().for_each(|f| f.store(0, Relaxed));
            self.large.store(0, Relaxed);
            return;
        }
        match class(l) {
            Some(k) => {
                // SAFETY: the block is at least 16 bytes and no longer used.
                unsafe { *(ptr as *mut u64) = self.free[k].load(Relaxed) };
                self.free[k].store(ptr as u64, Relaxed);
            }
            None => self.free_large(ptr as u64, large_size(l)),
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
        if class(l).is_none() && class(new_l).is_none() {
            let (old, new) = (large_size(l), large_size(new_l));
            let at = ptr as u64;
            if new <= old {
                self.free_large(at + new, old - new);
                return ptr;
            }
            // At the top of the carved heap: grow in place.
            if at + old == self.next.load(Relaxed) && (at + new <= self.end.load(Relaxed) || self.grow(at + new)) {
                self.next.store(at + new, Relaxed);
                return ptr;
            }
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
