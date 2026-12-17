// SPDX-License-Identifier: MPL-2.0
//! An app's window: its surface lives in the app's own heap pages, which
//! it attaches to the compositor with its notification, then opens a
//! window over them. Waiting for an event sleeps on the notification, so
//! an app nobody touches never runs.

use crate::ui::{Rect, Surface};
use interfaces::{Compositor, CompositorClient, RESIZABLE, event};
use rt::cell::{HEAP_FRAMES, IRQ_NOTE, USES, heap};
use rt::sys;

pub struct Window {
    pub compositor: CompositorClient,
    pub surface: Surface,
    /// The heap page the surface starts at, and how many pages it has
    /// attached to the compositor (they hold `pages * 1024` pixels).
    base: u64,
    pages: u64,
    resizable: bool,
    /// Resized since the compositor last saw it.
    resized: bool,
}

/// The largest window body: the largest screen
/// ([`interfaces::display::MAX_W`] x [`interfaces::display::MAX_H`])
/// below the top bar and a title bar. A resizable app's manifest says
/// `grow=` this many pages plus one ([`Window::open_resizable`]).
pub const MAX_W: u32 = interfaces::display::MAX_W;
pub const MAX_H: u32 = interfaces::display::MAX_H - 32 - 30;
pub const MAX_PAGES: u64 = (MAX_W as u64 * MAX_H as u64 * 4).div_ceil(4096);

/// Heap pages a surface of `w` x `h` takes.
pub const fn pages_for(w: u32, h: u32) -> u64 {
    (w as u64 * h as u64 * 4).div_ceil(4096)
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
    /// The user resized the window: call [`Window::set_size`], redraw,
    /// and present.
    Resize {
        w: u32,
        h: u32,
    },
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
            event::RESIZE => Event::Resize { w: (b & 0xffff) as u32, h: (b >> 16 & 0xffff) as u32 },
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
        Self::open_with(slot, 0, w, h, false, title)
    }

    /// Opens an overlay (`interfaces::OVERLAY`, system cells only): no
    /// title bar, above every window at the top right, never focused.
    /// The surface is from heap page `base`.
    pub fn open_overlay(slot: u64, base: u64, w: u32, h: u32, title: &[u8]) -> Result<Window, u64> {
        Self::open_flags(slot, base, w, h, interfaces::OVERLAY, title)
    }

    /// Opens a window the user may resize, up to the whole screen
    /// ([`MAX_W`] x [`MAX_H`]). Heap page 0 stays the app's own (for the
    /// frame it shares with services); the surface starts at page 1. The
    /// manifest asks for `heap=` pages enough for the opening size and
    /// `grow=` [`MAX_PAGES`] + 1: the surface takes more pages from the
    /// supervisor only when the user makes the window larger.
    pub fn open_resizable(w: u32, h: u32, title: &[u8]) -> Result<Window, u64> {
        Self::open_with(USES, 1, w, h, true, title)
    }

    /// As [`Window::open_resizable`], with the surface from heap page
    /// `base` (the pages before it are the app's own, for frames it
    /// shares with services).
    pub fn open_resizable_at(base: u64, w: u32, h: u32, title: &[u8]) -> Result<Window, u64> {
        Self::open_with(USES, base, w, h, true, title)
    }

    fn open_with(slot: u64, base: u64, w: u32, h: u32, resizable: bool, title: &[u8]) -> Result<Window, u64> {
        Self::open_flags(slot, base, w, h, if resizable { RESIZABLE } else { 0 }, title)
    }

    fn open_flags(slot: u64, base: u64, w: u32, h: u32, flags: u64, title: &[u8]) -> Result<Window, u64> {
        let resizable = flags & RESIZABLE != 0;
        let mut c = CompositorClient::new(slot);
        let pages = pages_for(w, h);
        for i in 0..pages {
            c.attach(HEAP_FRAMES + base + i)?;
        }
        c.attach(IRQ_NOTE)?;
        let mut t = [0u8; 16];
        let n = title.len().min(16);
        t[..n].copy_from_slice(&title[..n]);
        let word = |i: usize| u64::from_le_bytes(t[i..i + 8].try_into().unwrap_or([0; 8]));
        // SAFETY: the heap pages are mapped read-write for this cell and
        // hold at least `pages` pages from `base` (attached above, so
        // they exist).
        let surface = unsafe { Surface::new(heap(base) as *mut u32, w, h) };
        c.open(u64::from(w) | u64::from(h) << 16 | flags, word(0), word(8))?;
        Ok(Window { compositor: c, surface, base, pages, resizable, resized: false })
    }

    /// Takes the size from a [`Event::Resize`]; the next present shows
    /// the whole window at that size. A larger window asks the
    /// supervisor for more heap pages (`GROW`) and hands them to the
    /// compositor; if it cannot have them, the window keeps its width and
    /// takes the height its pages hold. Pages stay once lent: a window
    /// made smaller again keeps them until the app exits.
    pub fn set_size(&mut self, w: u32, mut h: u32) {
        if !self.resizable || w == 0 || h == 0 || w > MAX_W || h > MAX_H {
            return;
        }
        let need = pages_for(w, h);
        if need > self.pages && rt::cell::grow(self.base + need) {
            while self.pages < need && self.compositor.attach(HEAP_FRAMES + self.base + self.pages).is_ok() {
                self.pages += 1;
            }
        }
        if need > self.pages {
            h = h.min((self.pages * 1024 / u64::from(w)) as u32);
            if h == 0 {
                return;
            }
        }
        // SAFETY: the heap pages from `base` are mapped read-write and
        // `pages` of them exist (lent before `grow` returned, or there
        // from the start); w * h * 4 bytes fit in them.
        self.surface = unsafe { Surface::new(heap(self.base) as *mut u32, w, h) };
        self.resized = true;
    }

    /// Shows the rectangle just drawn.
    pub fn present(&mut self, r: Rect) {
        if self.resized {
            self.resized = false;
            let (w, h) = (u64::from(self.surface.w), u64::from(self.surface.h));
            let _ = self.compositor.resized(w | h << 16);
            return;
        }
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
