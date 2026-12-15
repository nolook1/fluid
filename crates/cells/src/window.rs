// SPDX-License-Identifier: MPL-2.0
//! An app's window: its surface lives in the app's own heap pages, which
//! it attaches to the compositor with its notification, then opens a
//! window over them. Waiting for an event sleeps on the notification, so
//! an app nobody touches never runs.

use crate::ui::{Rect, Surface};
use interfaces::{Compositor, CompositorClient, event};
use rt::cell::{HEAP_FRAMES, IRQ_NOTE, USES, heap};
use rt::sys;

pub struct Window {
    pub compositor: CompositorClient,
    pub surface: Surface,
}

/// What happened to the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// A key went down: its character, if it has one, its code
    /// (`ui::key`) and the modifiers (`ui::key::SHIFT`, ...).
    Key {
        ch: Option<char>,
        code: u16,
        mods: u16,
    },
    /// A pointer button went down or up.
    Button {
        x: i32,
        y: i32,
        down: bool,
        button: u8,
    },
    Motion {
        x: i32,
        y: i32,
    },
    /// Wheel steps, positive towards the user.
    Wheel(i32),
    Close,
    Focus(bool),
    Leave,
    Other,
}

impl Event {
    pub fn decode(e: u64) -> Event {
        let (a, b) = (event::a(e), event::b(e));
        let (x, y) = ((a & 0xfff) as i32, (a >> 12 & 0xfff) as i32);
        match event::kind(e) {
            event::KEY => {
                let ch = match a {
                    0 => None,
                    8 | 127 => None,
                    10 => Some('\n'),
                    c => char::from_u32(c as u32),
                };
                Event::Key { ch, code: (b & 0xffff) as u16, mods: (b >> 16) as u16 }
            }
            event::BUTTON => Event::Button { x, y, down: b & 0xff != 0, button: (b >> 8) as u8 },
            event::MOTION => Event::Motion { x, y },
            event::WHEEL => Event::Wheel(b as u32 as i32),
            event::CLOSE => Event::Close,
            event::FOCUS => Event::Focus(b != 0),
            event::LEAVE => Event::Leave,
            _ => Event::Other,
        }
    }
}

impl Window {
    /// Opens a `w` x `h` window titled `title` (up to 16 bytes) on the
    /// compositor the cell uses first. The surface takes the first
    /// `w * h * 4` bytes of the heap; the manifest must ask for that many
    /// `heap=` pages and for `notify=yes`.
    pub fn open(w: u32, h: u32, title: &[u8]) -> Result<Window, u64> {
        Self::open_on(USES, w, h, title)
    }

    /// As [`Window::open`], on the compositor whose endpoint is in `slot`
    /// (a cell that uses other services first).
    pub fn open_on(slot: u64, w: u32, h: u32, title: &[u8]) -> Result<Window, u64> {
        let mut c = CompositorClient::new(slot);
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
    pub fn present(&mut self, r: Rect) {
        let Some(r) = r.and(self.surface.bounds()) else { return };
        let _ = self.compositor.present(r.x as u64 | (r.y as u64) << 16, r.w as u64 | (r.h as u64) << 16);
    }

    pub fn present_all(&mut self) {
        self.present(self.surface.bounds());
    }

    /// The next raw event ([`interfaces::event`]), sleeping until there
    /// is one.
    pub fn next_event(&mut self) -> u64 {
        loop {
            if let Ok(e) = self.compositor.event() {
                return e;
            }
            let _ = sys::wait(IRQ_NOTE);
        }
    }

    /// The next event, sleeping until there is one.
    pub fn wait(&mut self) -> Event {
        Event::decode(self.next_event())
    }

    /// The next event if one is already waiting, without sleeping.
    pub fn poll(&mut self) -> Option<Event> {
        self.compositor.event().ok().map(Event::decode)
    }

    /// Takes the window down (a service that shows one only now and then,
    /// such as the file picker).
    pub fn close(mut self) {
        let _ = self.compositor.close();
    }

    /// Closes the window and ends the app.
    pub fn close_and_exit(mut self) -> ! {
        let _ = self.compositor.close();
        rt::cell::exit()
    }
}
