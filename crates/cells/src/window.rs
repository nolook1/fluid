// SPDX-License-Identifier: MPL-2.0
//! An app's window (Phase 10): its surface lives in the app's own heap
//! pages, which it attaches to the compositor with its notification,
//! then opens a window over them. Waiting for an event sleeps on the
//! notification, so an app nobody touches never runs.

use crate::ui::Surface;
use interfaces::{Compositor, CompositorClient};
use rt::cell::{HEAP_FRAMES, IRQ_NOTE, USES, heap};
use rt::sys;

pub struct Window {
    pub compositor: CompositorClient,
    pub surface: Surface,
}

impl Window {
    /// Opens a `w` x `h` window titled `title` (up to 16 bytes) on the
    /// compositor the cell uses first. The surface takes the first
    /// `w * h * 4` bytes of the heap; the manifest must ask for that many
    /// `heap=` pages and for `notify=yes`.
    pub fn open(w: u32, h: u32, title: &[u8]) -> Result<Window, u64> {
        let mut c = CompositorClient::new(USES);
        let pages = (u64::from(w) * u64::from(h) * 4).div_ceil(4096);
        for i in 0..pages {
            c.attach(HEAP_FRAMES + i)?;
        }
        c.attach(IRQ_NOTE)?;
        let mut t = [0u8; 16];
        let n = title.len().min(16);
        t[..n].copy_from_slice(&title[..n]);
        let word = |i: usize| u64::from_le_bytes(t[i..i + 8].try_into().unwrap_or([0; 8]));
        // SAFETY: the heap pages are mapped read-write for this cell and
        // hold at least `pages` pages (attached above, so they exist).
        let surface = unsafe { Surface::new(heap(0) as *mut u32, w, h) };
        c.open(u64::from(w) | u64::from(h) << 16, word(0), word(8))?;
        Ok(Window { compositor: c, surface })
    }

    /// Shows the rectangle just drawn.
    pub fn present(&mut self, x: u32, y: u32, w: u32, h: u32) {
        let _ = self.compositor.present(u64::from(x) | u64::from(y) << 16, u64::from(w) | u64::from(h) << 16);
    }

    pub fn present_all(&mut self) {
        let (w, h) = (self.surface.w, self.surface.h);
        self.present(0, 0, w, h);
    }

    /// The next event ([`interfaces::event`]), sleeping until there is one.
    pub fn next_event(&mut self) -> u64 {
        loop {
            if let Ok(e) = self.compositor.event() {
                return e;
            }
            let _ = sys::wait(IRQ_NOTE);
        }
    }
}
