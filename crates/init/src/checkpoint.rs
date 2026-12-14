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
//!
//! IR cells in the sandbox use the same pages and shadows, without the
//! registers: an IR cell's whole state is its memory and globals, so a
//! rollback restores those and the host re-enters the cell's server loop
//! on a fresh stack. Their shadows start as the cell's initial state
//! ([`Checkpoint::prime`]), so a cell that never commits is restored to
//! that, which is a restart from scratch.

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
    /// Where the supervisor keeps the page's initial content, if it was
    /// not all zero (IR cells, to start them again from scratch).
    pristine: u64,
}

pub struct Checkpoint {
    pages: [Page; MAX_PAGES],
    count: usize,
    regs: Option<Registers>,
    /// A commit happened since `clear` (the shadows hold its state).
    committed: bool,
    pub rollbacks: u64,
}

impl Checkpoint {
    pub const fn new() -> Checkpoint {
        Checkpoint {
            pages: [Page { frame: 0, vaddr: 0, view: 0, shadow: 0, dirty: false, pristine: 0 }; MAX_PAGES],
            count: 0,
            regs: None,
            committed: false,
            rollbacks: 0,
        }
    }

    /// Forgets everything (the cell is being started from its image).
    pub fn clear(&mut self) {
        self.count = 0;
        self.regs = None;
        self.committed = false;
    }

    /// The pages hold the cell's initial state: copy it to the shadows,
    /// and mark every page as needing a restore on rollback.
    pub fn prime(&mut self) {
        for p in &mut self.pages[..self.count] {
            // SAFETY: as in `copy_on_write`; the cell has not started.
            unsafe { core::ptr::copy_nonoverlapping(p.view as *const u8, p.shadow as *mut u8, 4096) };
            p.dirty = true;
        }
    }

    pub fn committed(&self) -> bool {
        self.committed
    }

    /// Keeps a copy of every page that is not all zero, in a page
    /// `alloc(index)` maps for the supervisor, so `reset` can start the
    /// cell afresh.
    pub fn keep_pristine(
        &mut self,
        alloc: &mut dyn FnMut(usize) -> Result<u64, &'static str>,
    ) -> Result<(), &'static str> {
        for (i, p) in self.pages[..self.count].iter_mut().enumerate() {
            // SAFETY: `view` is a whole page mapped in the supervisor.
            let page = unsafe { core::slice::from_raw_parts(p.view as *const u64, 512) };
            if page.iter().any(|w| *w != 0) {
                p.pristine = alloc(i)?;
                // SAFETY: both are whole pages mapped in the supervisor.
                unsafe { core::ptr::copy_nonoverlapping(p.view as *const u8, p.pristine as *mut u8, 4096) };
            }
        }
        Ok(())
    }

    /// Puts every page back to its initial content and forgets the last
    /// commit, as if the cell had never run. The cell must be stopped.
    pub fn reset(&mut self) -> Result<(), sys::Error> {
        for p in &mut self.pages[..self.count] {
            if self.committed && !p.dirty {
                sys::protect(p.frame, perm::READ | perm::WRITE)?;
            }
            // SAFETY: as in `keep_pristine`.
            unsafe {
                match p.pristine {
                    0 => core::ptr::write_bytes(p.view as *mut u8, 0, 4096),
                    src => core::ptr::copy_nonoverlapping(src as *const u8, p.view as *mut u8, 4096),
                }
            }
        }
        self.committed = false;
        self.prime();
        Ok(())
    }

    pub fn add(&mut self, frame: u64, vaddr: u64, view: u64, shadow: u64) -> Result<(), &'static str> {
        let p = self.pages.get_mut(self.count).ok_or("too many writable pages to checkpoint")?;
        *p = Page { frame, vaddr, view, shadow, dirty: false, pristine: 0 };
        self.count += 1;
        Ok(())
    }

    /// The cell finished a request: its current state is the checkpoint.
    pub fn commit(&mut self, thread: u64) -> Result<(), sys::Error> {
        self.regs = Some(sys::thread_read_registers(thread)?);
        self.commit_pages()
    }

    /// The cell's current memory is the checkpoint (registers aside).
    pub fn commit_pages(&mut self) -> Result<(), sys::Error> {
        let first = !self.committed;
        for p in &mut self.pages[..self.count] {
            if first || p.dirty {
                sys::protect(p.frame, perm::READ)?;
                p.dirty = false;
            }
        }
        self.committed = true;
        Ok(())
    }

    /// Handles a write fault at `addr` if it is the first write to a
    /// checkpointed page since the last commit.
    pub fn copy_on_write(&mut self, addr: u64) -> bool {
        if !self.committed {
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
        let restored = self.restore()?;
        sys::thread_abandon_reply(thread).ok()?;
        regs[0] = 0; // the COMMIT call returns Ok,
        regs[3] = rt::cell::ROLLED_BACK; // with this in word 0 (rdx)
        sys::thread_write_registers(thread, &regs).ok()?;
        self.rollbacks += 1;
        Some(restored)
    }

    /// Copies the shadows back over the pages written since the last
    /// commit (every page, if there was none). The cell must be stopped.
    pub fn restore(&mut self) -> Option<usize> {
        let mut restored = 0;
        for p in &mut self.pages[..self.count] {
            if p.dirty {
                // SAFETY: as in `copy_on_write`.
                unsafe { core::ptr::copy_nonoverlapping(p.shadow as *const u8, p.view as *mut u8, 4096) };
                if self.committed {
                    sys::protect(p.frame, perm::READ).ok()?;
                    p.dirty = false;
                }
                restored += 1;
            }
        }
        Some(restored)
    }
}
