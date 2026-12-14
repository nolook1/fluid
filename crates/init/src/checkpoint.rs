// SPDX-License-Identifier: MPL-2.0
//! Copy-on-write checkpoints of a cell (kernel undo for cells whose state
//! lives in memory; manifest `checkpoint=yes`).
//!
//! After each request the cell's server loop calls COMMIT. The supervisor
//! then saves the cell's registers and makes every writable page of the
//! cell read-only. The cell's first write to a page during the next
//! request faults to the supervisor, which copies the page to its shadow
//! frame, makes it writable again and resumes the cell. If the cell
//! crashes, the supervisor copies the shadows back over the pages it
//! dirtied, restores the registers and resumes it at the end of the last
//! completed request; the request it was serving fails with `NoReply`, and
//! the client's stub replays it by its IDL marking.
//!
//! Cost: one IPC round trip per request for COMMIT, plus one fault round
//! trip and a 4 KiB copy for each page a request writes (the stack page at
//! least). Memory: one shadow page per writable page.

use rt::sys::{self, Registers, perm};

pub const MAX_PAGES: usize = 64;

#[derive(Clone, Copy, Default)]
struct Page {
    /// The frame capability mapped into the cell (for `protect`).
    frame: u64,
    /// Where the cell sees the page.
    vaddr: u64,
    /// Where the supervisor sees the page and its shadow.
    view: u64,
    shadow: u64,
    dirty: bool,
}

pub struct Checkpoint {
    pages: [Page; MAX_PAGES],
    count: usize,
    regs: Option<Registers>,
    pub rollbacks: u64,
}

impl Checkpoint {
    pub const fn new() -> Checkpoint {
        Checkpoint {
            pages: [Page { frame: 0, vaddr: 0, view: 0, shadow: 0, dirty: false }; MAX_PAGES],
            count: 0,
            regs: None,
            rollbacks: 0,
        }
    }

    /// Forgets everything (the cell is being started from its image).
    pub fn clear(&mut self) {
        self.count = 0;
        self.regs = None;
    }

    pub fn add(&mut self, frame: u64, vaddr: u64, view: u64, shadow: u64) -> Result<(), &'static str> {
        let p = self.pages.get_mut(self.count).ok_or("too many writable pages to checkpoint")?;
        *p = Page { frame, vaddr, view, shadow, dirty: false };
        self.count += 1;
        Ok(())
    }

    /// The cell finished a request: its current state is the checkpoint.
    pub fn commit(&mut self, thread: u64) -> Result<(), sys::Error> {
        let first = self.regs.is_none();
        self.regs = Some(sys::thread_read_registers(thread)?);
        for p in &mut self.pages[..self.count] {
            if first || p.dirty {
                sys::protect(p.frame, perm::READ)?;
                p.dirty = false;
            }
        }
        Ok(())
    }

    /// Handles a write fault at `addr` if it is the first write to a
    /// checkpointed page since the last commit.
    pub fn copy_on_write(&mut self, addr: u64) -> bool {
        if self.regs.is_none() {
            return false;
        }
        let vaddr = addr & !0xfff;
        let Some(p) = self.pages[..self.count].iter_mut().find(|p| p.vaddr == vaddr && !p.dirty) else {
            return false;
        };
        // SAFETY: `view` and `shadow` are whole pages mapped read-write in
        // the supervisor's space; the cell is stopped in this fault.
        unsafe { core::ptr::copy_nonoverlapping(p.view as *const u8, p.shadow as *mut u8, 4096) };
        if sys::protect(p.frame, perm::READ | perm::WRITE).is_err() {
            return false;
        }
        p.dirty = true;
        true
    }

    /// Puts the cell back to its last checkpoint and fails the request it
    /// was serving. Returns the number of pages restored, or `None` if
    /// there is no checkpoint yet.
    pub fn rollback(&mut self, thread: u64) -> Option<usize> {
        let mut regs = self.regs?;
        let mut restored = 0;
        for p in &mut self.pages[..self.count] {
            if p.dirty {
                // SAFETY: as in `copy_on_write`.
                unsafe { core::ptr::copy_nonoverlapping(p.shadow as *const u8, p.view as *mut u8, 4096) };
                sys::protect(p.frame, perm::READ).ok()?;
                p.dirty = false;
                restored += 1;
            }
        }
        sys::thread_abandon_reply(thread).ok()?;
        regs[0] = 0; // the COMMIT call returns Ok
        sys::thread_write_registers(thread, &regs).ok()?;
        self.rollbacks += 1;
        Some(restored)
    }
}
