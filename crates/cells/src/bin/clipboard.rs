// SPDX-License-Identifier: MPL-2.0
//! The clipboard service (0.3.0, roadmap [20]), cell `clipboard`.
//!
//! It holds one piece of text. An app copies into it and pastes from it
//! through the frame it attached, but only right after the user asked:
//! the compositor, which alone sees the user's keys, calls `grant` for
//! the focused window's cell when Ctrl+C, Ctrl+X or Ctrl+V is pressed,
//! and that cell may then make one call of that kind within
//! `clipboard::GRANT_MS`. Any other call is refused, so an app in the
//! background can neither read what the user copied elsewhere nor put
//! text there behind the user's back.
//!
//! What it holds is in memory only: a restart of the cell empties the
//! clipboard, as a reboot does.

#![no_std]
#![no_main]

use cells::Shared;
use interfaces::{Clipboard, clipboard, serve_clipboard};
use rt::cell::{self, SUPERVISOR, heap};
use rt::idl::err;
use rt::sys;

rt::manifest!(b"name=clipboard\nprovides=clipboard\nheap=1\n");
rt::cell_main!(main);

const MAX_CLIENTS: usize = 8;

struct Client {
    badge: u64,
    slot: u64,
    frame: Shared,
}

/// One use of the clipboard the user asked for.
#[derive(Clone, Copy)]
struct Grant {
    badge: u64,
    kind: u64,
    at: u64,
}

struct Service {
    clients: [Option<Client>; MAX_CLIENTS],
    grants: [Option<Grant>; 4],
    /// The text, in heap page 0.
    len: usize,
    khz: u64,
}

impl Service {
    fn frame(&self) -> Result<&Shared, u64> {
        let b = rt::idl::badge();
        self.clients.iter().flatten().find(|c| c.badge == b).map(|c| &c.frame).ok_or(err::NOT_ATTACHED)
    }

    /// Takes the caller's grant for `kind`, if it has a fresh one.
    fn take_grant(&mut self, kind: u64) -> bool {
        let b = rt::idl::badge();
        let now = sys::rdtsc();
        let fresh = |g: &Grant| now.wrapping_sub(g.at) < self.khz * clipboard::GRANT_MS;
        match self.grants.iter_mut().find(|g| g.is_some_and(|g| g.badge == b && g.kind == kind)) {
            Some(g) => {
                let ok = g.is_some_and(|g| fresh(&g));
                *g = None;
                ok
            }
            None => false,
        }
    }

    /// The name of the cell with `badge`, for the log.
    fn name(badge: u64) -> [u8; 16] {
        let mut n = [0u8; 16];
        for (k, part) in [1, 2].into_iter().enumerate() {
            if let Ok(m) = sys::call(SUPERVISOR, cell::CELLINFO, [badge, part, 0, 0])
                && m.words[0] != cell::REFUSED
            {
                n[k * 8..k * 8 + 8].copy_from_slice(&m.words[0].to_le_bytes());
            }
        }
        n
    }
}

fn shown(n: &[u8; 16]) -> &str {
    let end = n.iter().position(|&b| b == 0).unwrap_or(16);
    core::str::from_utf8(&n[..end]).unwrap_or("?")
}

impl Clipboard for Service {
    fn grant(&mut self, badge: u64, kind: u64) -> Result<u64, u64> {
        // Only a launcher that is not an app: the compositor.
        let caller = rt::idl::badge();
        let k = sys::call(SUPERVISOR, cell::CELLINFO, [caller, 0, 0, 0]).map_or(cell::REFUSED, |m| m.words[0]);
        if k == cell::REFUSED || k & cell::cellinfo::LAUNCHER == 0 || k & cell::cellinfo::APP != 0 {
            rt::println!("clipboard: refused a grant from {}, which is not the compositor", shown(&Self::name(caller)));
            return Err(err::DENIED);
        }
        if kind != clipboard::COPY && kind != clipboard::PASTE {
            return Err(err::INVALID);
        }
        let g = Grant { badge, kind, at: sys::rdtsc() };
        let slot = self.grants.iter().position(|g| g.is_none_or(|g| g.badge == badge && g.kind == kind));
        let i = slot
            .unwrap_or_else(|| (0..self.grants.len()).min_by_key(|&i| self.grants[i].map_or(0, |g| g.at)).unwrap_or(0));
        self.grants[i] = Some(g);
        Ok(0)
    }

    fn copy(&mut self, len: u64) -> Result<u64, u64> {
        let n = len as usize;
        if n > clipboard::MAX || core::str::from_utf8(&self.frame()?.bytes()[..n]).is_err() {
            return Err(err::INVALID);
        }
        let who = Self::name(rt::idl::badge());
        if !self.take_grant(clipboard::COPY) {
            rt::println!("clipboard: refused a copy from {}: the user did not ask", shown(&who));
            return Err(err::DENIED);
        }
        let text = Shared(heap(0)).bytes();
        text[..n].copy_from_slice(&self.frame()?.bytes()[..n]);
        self.len = n;
        rt::println!("clipboard: {} copied {} bytes", shown(&who), n);
        Ok(0)
    }

    fn paste(&mut self) -> Result<u64, u64> {
        let who = Self::name(rt::idl::badge());
        self.frame()?;
        if !self.take_grant(clipboard::PASTE) {
            rt::println!("clipboard: refused a paste to {}: the user did not ask", shown(&who));
            return Err(err::DENIED);
        }
        let n = self.len;
        let text = Shared(heap(0)).bytes();
        self.frame()?.bytes()[..n].copy_from_slice(&text[..n]);
        rt::println!("clipboard: {} pasted {} bytes", shown(&who), n);
        Ok(n as u64)
    }

    /// A client's frame for its text.
    fn attach(&mut self, slot: u64) -> Result<u64, u64> {
        let r = self.take(slot);
        if r.is_err() {
            let _ = sys::unmap(slot);
            let _ = sys::delete(slot);
        }
        // The next frame goes to the lowest slot no client holds, so
        // repeated app launches do not run out of slots.
        let held = |s: u64| self.clients.iter().flatten().any(|c| c.slot == s);
        if let Some(s) = (cell::FIRST_FREE..cell::HEAP_FRAMES).find(|&s| !held(s)) {
            rt::idl::receive_next_into(s);
        }
        r
    }
}

impl Service {
    fn take(&mut self, slot: u64) -> Result<u64, u64> {
        let badge = rt::idl::badge();
        let frame = Shared(cell::map_attached(slot).map_err(|e| e as u64)?);
        // Its own entry (a restarted cell), else a free one, else one
        // whose cell stopped (its frame is gone).
        let i = (self.clients.iter().position(|c| c.as_ref().is_some_and(|c| c.badge == badge)))
            .or_else(|| self.clients.iter().position(Option::is_none))
            .or_else(|| self.clients.iter().position(|c| c.as_ref().is_some_and(|c| sys::identify(c.slot).is_err())))
            .ok_or(err::NO_SPACE)?;
        if let Some(old) = self.clients[i].take().filter(|c| c.slot != slot) {
            let _ = sys::unmap(old.slot);
            let _ = sys::delete(old.slot);
        }
        self.clients[i] = Some(Client { badge, slot, frame });
        Ok(0)
    }
}

fn main() -> ! {
    let mut s =
        Service { clients: [const { None }; MAX_CLIENTS], grants: [None; 4], len: 0, khz: sys::tsc_khz().max(1) };
    serve_clipboard(&mut s, cell::SERVE, cell::FIRST_FREE)
}
