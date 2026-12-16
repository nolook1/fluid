// SPDX-License-Identifier: MPL-2.0
//! The memory allocator behind std's `System` in an app cell.
//!
//! Memory comes from the cell's arena (`arena=` in its manifest): pages
//! the supervisor lends on demand at `rt::cell::ARENA_BASE` and takes back
//! when the cell stops. The bottom of the arena is the app's stack
//! ([`STACK_PAGES`], set up by `app_main!`); the allocator owns the rest.
//!
//! Small blocks (up to 1 KiB, 16-byte aligned) come from size classes,
//! each with a free list, carved from 16 KiB runs. Anything larger, or
//! more strictly aligned, takes whole pages from a first-fit list of free
//! spans that merges neighbours. Pages never go back to the supervisor
//! while the app runs. One thread runs a cell, so there is no locking.

use core::cell::UnsafeCell;
use core::ptr;

/// Pages at the bottom of the arena kept for the stack (256 KiB). Below
/// it nothing is mapped, so an overflow faults.
pub const STACK_PAGES: u64 = 64;
const PAGE: usize = 4096;
/// Pages asked of the supervisor at a time (64 KiB), to keep `GROW`
/// calls few.
const GROW_STEP: usize = 16;
/// Small size classes, in bytes.
const CLASSES: [usize; 20] =
    [16, 32, 48, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 640, 768, 896, 1024];
const SMALL_MAX: usize = 1024;
const RUN: usize = 16 * 1024;

struct Heap {
    /// Start of the allocator's part of the arena, the first unused byte
    /// (bump pointer), and the end of what the supervisor has mapped.
    base: usize,
    top: usize,
    mapped: usize,
    /// Free blocks of each class, linked through their first word.
    free: [usize; CLASSES.len()],
    /// The run each class carves from: next block and end.
    run: [(usize, usize); CLASSES.len()],
    /// Free page spans, sorted by address, linked through their first
    /// two words (pages, next).
    spans: usize,
    /// Bytes handed out now, and the most ever.
    used: usize,
    peak: usize,
}

struct Global(UnsafeCell<Heap>);
// SAFETY: a cell has one thread, and std is built without threads for
// fluid (`no_threads`), so the heap is never touched concurrently.
unsafe impl Sync for Global {}

static HEAP: Global = Global(UnsafeCell::new(Heap {
    base: 0,
    top: 0,
    mapped: 0,
    free: [0; CLASSES.len()],
    run: [(0, 0); CLASSES.len()],
    spans: 0,
    used: 0,
    peak: 0,
}));

fn heap() -> &'static mut Heap {
    // SAFETY: single-threaded (see `Global`), and no caller keeps the
    // reference across another call into the allocator.
    unsafe { &mut *HEAP.0.get() }
}

/// Where the stack ends and the allocator's memory begins.
pub fn heap_base() -> usize {
    rt::cell::ARENA_BASE as usize + STACK_PAGES as usize * PAGE
}

/// Maps the stack's pages; called by `app_main!` before anything
/// allocates. Returns the stack's top, or 0 if the supervisor refused.
pub fn init() -> usize {
    let h = heap();
    h.base = heap_base();
    h.top = h.base;
    h.mapped = h.base;
    if rt::cell::grow_arena(STACK_PAGES) { h.base } else { 0 }
}

/// Bytes in use now, the most ever in use, and the arena's mapped size
/// (stack included), for measuring what an app costs.
pub fn stats() -> (usize, usize, usize) {
    let h = heap();
    (h.used, h.peak, h.mapped - rt::cell::ARENA_BASE as usize)
}

fn class_of(size: usize) -> usize {
    CLASSES.iter().position(|&c| c >= size).unwrap_or(CLASSES.len())
}

impl Heap {
    /// `n` fresh pages from the top of the arena, asking the supervisor
    /// for more when needed.
    fn bump(&mut self, n: usize) -> usize {
        let end = self.top + n * PAGE;
        if end > self.mapped {
            let want = (end - self.mapped).div_ceil(PAGE).max(GROW_STEP);
            let pages = (self.mapped + want * PAGE - rt::cell::ARENA_BASE as usize) / PAGE;
            if !rt::cell::grow_arena(pages as u64) {
                // Not the full step: try exactly what is needed.
                let pages = (end - rt::cell::ARENA_BASE as usize) / PAGE;
                if !rt::cell::grow_arena(pages as u64) {
                    return 0;
                }
                self.mapped = end;
            } else {
                self.mapped += want * PAGE;
            }
        }
        let p = self.top;
        self.top = end;
        p
    }

    fn pages(&mut self, n: usize) -> usize {
        // First fit among the free spans.
        let mut prev: *mut usize = &mut self.spans;
        // SAFETY: every span on the list is mapped, free memory owned by
        // the allocator, holding (pages, next) in its first two words.
        unsafe {
            while *prev != 0 {
                let s = *prev;
                let (len, next) = (*(s as *const usize), *(s as *const usize).add(1));
                if len >= n {
                    if len == n {
                        *prev = next;
                    } else {
                        let rest = s + n * PAGE;
                        *(rest as *mut usize) = len - n;
                        *(rest as *mut usize).add(1) = next;
                        *prev = rest;
                    }
                    return s;
                }
                prev = (s as *mut usize).add(1);
            }
        }
        self.bump(n)
    }

    fn free_pages(&mut self, p: usize, n: usize) {
        // SAFETY: as in `pages`; `p` is `n` pages this allocator handed
        // out and the caller no longer uses.
        unsafe {
            let mut prev: *mut usize = &mut self.spans;
            let mut before = 0usize;
            while *prev != 0 && *prev < p {
                before = *prev;
                prev = (*prev as *mut usize).add(1);
            }
            let after = *prev;
            let (mut start, mut len) = (p, n);
            // Merge with the next span.
            let next = if after != 0 && p + n * PAGE == after {
                len += *(after as *const usize);
                *(after as *const usize).add(1)
            } else {
                after
            };
            // Merge with the previous one.
            if before != 0 && before + *(before as *const usize) * PAGE == p {
                start = before;
                len += *(before as *const usize);
                *(start as *mut usize) = len;
                *(start as *mut usize).add(1) = next;
                return;
            }
            *(start as *mut usize) = len;
            *(start as *mut usize).add(1) = next;
            *prev = start;
        }
    }

    fn alloc(&mut self, size: usize, align: usize) -> *mut u8 {
        let size = size.max(1);
        let p = if size <= SMALL_MAX && align <= 16 {
            let c = class_of(size);
            let f = self.free[c];
            if f != 0 {
                // SAFETY: a free block of this class holds the next link.
                self.free[c] = unsafe { *(f as *const usize) };
                f
            } else {
                let (mut next, mut end) = self.run[c];
                if next + CLASSES[c] > end {
                    next = self.pages(RUN / PAGE);
                    if next == 0 {
                        return ptr::null_mut();
                    }
                    end = next + RUN;
                }
                self.run[c] = (next + CLASSES[c], end);
                next
            }
        } else if align <= PAGE {
            self.pages(size.div_ceil(PAGE))
        } else {
            0
        };
        if p != 0 {
            self.used += size;
            self.peak = self.peak.max(self.used);
        }
        p as *mut u8
    }

    fn dealloc(&mut self, p: *mut u8, size: usize, align: usize) {
        let size = size.max(1);
        self.used -= size;
        let p = p as usize;
        if size <= SMALL_MAX && align <= 16 {
            let c = class_of(size);
            // SAFETY: the block is at least 16 bytes and no longer used.
            unsafe { *(p as *mut usize) = self.free[c] };
            self.free[c] = p;
        } else {
            self.free_pages(p, size.div_ceil(PAGE));
        }
    }

    fn realloc(&mut self, p: *mut u8, size: usize, align: usize, new: usize) -> *mut u8 {
        let same = |a: usize, b: usize| {
            let (a, b) = (a.max(1), b.max(1));
            if a <= SMALL_MAX && b <= SMALL_MAX && align <= 16 {
                class_of(a) == class_of(b)
            } else {
                a > SMALL_MAX && b > SMALL_MAX && a.div_ceil(PAGE) == b.div_ceil(PAGE)
            }
        };
        if same(size, new) {
            self.used = self.used - size.max(1) + new.max(1);
            self.peak = self.peak.max(self.used);
            return p;
        }
        let q = self.alloc(new, align);
        if !q.is_null() {
            // SAFETY: both blocks are live, distinct, and at least
            // `min(size, new)` bytes long.
            unsafe { ptr::copy_nonoverlapping(p, q, size.min(new)) };
            self.dealloc(p, size, align);
        }
        q
    }
}

#[unsafe(no_mangle)]
extern "C" fn __fluid_alloc(size: usize, align: usize) -> *mut u8 {
    heap().alloc(size, align)
}

#[unsafe(no_mangle)]
extern "C" fn __fluid_dealloc(p: *mut u8, size: usize, align: usize) {
    heap().dealloc(p, size, align)
}

#[unsafe(no_mangle)]
extern "C" fn __fluid_realloc(p: *mut u8, size: usize, align: usize, new: usize) -> *mut u8 {
    heap().realloc(p, size, align, new)
}
