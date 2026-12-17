// SPDX-License-Identifier: MPL-2.0
//! The notifications service (0.3.0, roadmap [21]), cell `notify`.
//!
//! An app posts a title and a body; this cell draws it as an overlay at
//! the top right of the screen (`interfaces::OVERLAY`, which only system
//! cells may open), headed with the name the supervisor gives the app's
//! cell. The app chooses the words, never the name, so it cannot pass a
//! notification off as another app's or as the system's.
//!
//! One notification shows at a time; up to [`QUEUE`] more wait behind it
//! ("+2 more"). A click dismisses it. There is no timer to wake anything,
//! so the compositor ends it instead: the first time the user is active
//! after it has been up for six seconds, it sends the overlay `Close`.
//! With nothing to show the overlay is closed, and the cell sleeps.
//!
//! Window events and posts both wake the server loop: the cell's
//! notification is bound to its thread (`sys::note_bind`), so an event
//! ends the wait for a request like a message does.

#![no_std]
#![no_main]

use cells::Shared;
use cells::ui::{LIGHT, Rect, SANS, SANS_BOLD};
use cells::window::{Event, Window};
use interfaces::{Notify, notify, serve_notify};
use rt::cell::{self, SUPERVISOR};
use rt::idl::err;
use rt::sys;

rt::manifest!(b"name=notify\nprovides=notify\nuses=display\nheap=29\nnotify=yes\n");
rt::cell_main!(main);

const W: i32 = 340;
const H: i32 = 84;
const _: () = assert!(W as u64 * H as u64 * 4 <= 29 * 4096);
const MAX_CLIENTS: usize = 8;
/// Notifications waiting behind the one shown.
const QUEUE: usize = 4;

struct Client {
    badge: u64,
    slot: u64,
    frame: Shared,
}

#[derive(Clone, Copy)]
struct Note {
    /// The sender's name, from the supervisor.
    from: [u8; 16],
    text: [u8; notify::MAX],
    len: usize,
}

impl Note {
    fn from(&self) -> &str {
        let n = self.from.iter().position(|&b| b == 0).unwrap_or(16);
        core::str::from_utf8(&self.from[..n]).unwrap_or("?")
    }
    fn title(&self) -> &str {
        let t = core::str::from_utf8(&self.text[..self.len]).unwrap_or("");
        t.split('\n').next().unwrap_or("")
    }
    fn body(&self) -> &str {
        let t = core::str::from_utf8(&self.text[..self.len]).unwrap_or("");
        t.split_once('\n').map_or("", |(_, b)| b)
    }
}

struct Service {
    clients: [Option<Client>; MAX_CLIENTS],
    /// Shown first, then the rest in order.
    notes: [Option<Note>; QUEUE + 1],
    win: Option<Window>,
}

impl Service {
    fn frame(&self) -> Result<&Shared, u64> {
        let b = rt::idl::badge();
        self.clients.iter().flatten().find(|c| c.badge == b).map(|c| &c.frame).ok_or(err::NOT_ATTACHED)
    }

    fn waiting(&self) -> usize {
        self.notes.iter().flatten().count()
    }

    /// Shows the first notification, or closes the overlay if there is
    /// none. Each notification gets an overlay of its own, so the
    /// compositor times each from when it appeared.
    fn show(&mut self) {
        if let Some(w) = self.win.take() {
            w.close();
        }
        if self.notes[0].is_none() {
            return;
        }
        match Window::open_overlay(cell::USES, 0, W as u32, H as u32, b"Notification") {
            Ok(win) => self.win = Some(win),
            Err(_) => {
                rt::println!("notify: the compositor refused the overlay");
                return;
            }
        }
        self.draw();
    }

    /// Draws the first notification and how many wait, in the overlay
    /// that is open.
    fn draw(&mut self) {
        let more = self.waiting().saturating_sub(1);
        let (Some(n), Some(win)) = (self.notes[0], self.win.as_mut()) else { return };
        let t = &LIGHT;
        let s = &mut win.surface;
        s.fill(Rect::new(0, 0, W, H), t.field);
        s.fill(Rect::new(0, 0, 4, H), t.accent);
        // Who sent it, as the supervisor names the cell: not the app's
        // own words.
        s.text(&SANS_BOLD, 16, 10, n.from(), t.accent);
        if more > 0 {
            let mut b = [0u8; 20];
            let k = cells::ui::fmt_u64(more as u64, &mut b);
            let x = s.text(&SANS, W - 70, 10, "+", t.muted);
            let x = s.text(&SANS, x, 10, k, t.muted);
            s.text(&SANS, x, 10, " more", t.muted);
        }
        s.text_fit(&SANS_BOLD, 16, 32, n.title(), W - 32, t.text);
        s.text_fit(&SANS, 16, 54, n.body(), W - 32, t.muted);
        win.present_all();
    }

    /// The shown notification goes; the next one, if any, shows.
    fn dismiss(&mut self, why: &str) {
        if let Some(n) = self.notes[0].take() {
            rt::println!("notify: {} from {} dismissed ({why})", n.title(), n.from());
        }
        self.notes.rotate_left(1);
        self.show();
    }
}

impl Notify for Service {
    fn post(&mut self, len: u64) -> Result<u64, u64> {
        let n = len as usize;
        let f = self.frame()?.bytes();
        if n == 0 || n > notify::MAX || core::str::from_utf8(&f[..n]).is_err() {
            return Err(err::INVALID);
        }
        let badge = rt::idl::badge();
        let mut note = Note { from: [0; 16], text: [0; notify::MAX], len: n };
        for (k, part) in [1u64, 2].into_iter().enumerate() {
            let w = sys::call(SUPERVISOR, cell::CELLINFO, [badge, part, 0, 0]).map_or(0, |m| m.words[0]);
            if w != cell::REFUSED {
                note.from[k * 8..k * 8 + 8].copy_from_slice(&w.to_le_bytes());
            }
        }
        note.from[0] = note.from[0].to_ascii_uppercase();
        note.text[..n].copy_from_slice(&f[..n]);
        rt::println!("notify: {}: {} \u{2014} {}", note.from(), note.title(), note.body());
        // A full queue drops the oldest waiting one, never the one shown.
        let at = match self.notes.iter().position(Option::is_none) {
            Some(at) => at,
            None => {
                self.notes[1..].rotate_left(1);
                QUEUE
            }
        };
        self.notes[at] = Some(note);
        // A new first notification gets an overlay of its own; one that
        // waits only changes the "+N more" of the one shown, whose time
        // on screen goes on.
        if at == 0 || self.win.is_none() {
            self.show();
        } else {
            self.draw();
        }
        Ok(0)
    }

    fn attach(&mut self, slot: u64) -> Result<u64, u64> {
        let badge = rt::idl::badge();
        let r = cell::map_attached(slot).map_err(|e| e as u64).and_then(|addr| {
            let i = (self.clients.iter().position(|c| c.as_ref().is_some_and(|c| c.badge == badge)))
                .or_else(|| self.clients.iter().position(Option::is_none))
                .or_else(|| {
                    self.clients.iter().position(|c| c.as_ref().is_some_and(|c| sys::identify(c.slot).is_err()))
                })
                .ok_or(err::NO_SPACE)?;
            if let Some(old) = self.clients[i].take().filter(|c| c.slot != slot) {
                let _ = sys::unmap(old.slot);
                let _ = sys::delete(old.slot);
            }
            self.clients[i] = Some(Client { badge, slot, frame: Shared(addr) });
            Ok(0)
        });
        if r.is_err() {
            let _ = sys::unmap(slot);
            let _ = sys::delete(slot);
        }
        let held = |s: u64| self.clients.iter().flatten().any(|c| c.slot == s);
        if let Some(s) = (cell::FIRST_FREE..cell::HEAP_FRAMES).find(|&s| !held(s)) {
            rt::idl::receive_next_into(s);
        }
        r
    }

    /// The overlay has events: a click dismisses, and so does the
    /// compositor's `Close` once it has been up long enough.
    fn notified(&mut self, _bits: u64) {
        loop {
            let Some(e) = self.win.as_mut().and_then(Window::poll) else { return };
            match e {
                Event::Button { down: true, .. } => self.dismiss("clicked"),
                Event::Close => self.dismiss("timed out"),
                _ => {}
            }
        }
    }
}

fn main() -> ! {
    let _ = sys::note_bind(cell::IRQ_NOTE);
    let mut s = Service { clients: [const { None }; MAX_CLIENTS], notes: [None; QUEUE + 1], win: None };
    serve_notify(&mut s, cell::SERVE, cell::FIRST_FREE)
}
