// SPDX-License-Identifier: MPL-2.0
//! The accessibility service (0.2.0).
//!
//! Every cell that shows something on the screen may publish what it
//! shows as a tree of nodes (`interfaces::access`): egui apps through
//! their platform layer (from AccessKit's tree), the file picker from its
//! own widgets. An assistive cell (a screen reader, `assistive=yes` in
//! its manifest, which the supervisor tells this service by `CELLINFO`)
//! reads every tree and asks for actions on nodes: press a button, choose
//! a list item, set a text field. The action goes to the cell that owns
//! the tree, which does it as if the user had (this service never draws
//! or types anything itself).
//!
//! Authority follows the badge: a cell can publish only its own tree and
//! receive only actions on it; only assistive cells read trees or act,
//! and the supervisor refuses `assistive=yes` to apps. Clients attach
//! their frame and, to be woken, their notification: an app is signalled
//! when an action waits for it, an assistive cell whenever a tree
//! changes. A client attaches its notification first and its frame
//! last, so that the frame is what its client re-attaches if this
//! service restarts.

#![no_std]
#![no_main]

use cells::Shared;
use interfaces::access::{self, TREE_MAX};
use interfaces::{Access, serve_access};
use rt::abi::kind;
use rt::cell::{self, HEAP_FRAMES, SUPERVISOR, heap};
use rt::idl::err;
use rt::sys;

rt::manifest!(b"name=access\nprovides=access\nheap=8\n");
rt::cell_main!(main);

/// Cells with a tree (or a reader) at once; each keeps a copy of its
/// tree in heap page `i`.
const MAX_CLIENTS: usize = 8;

#[derive(Clone, Copy)]
struct Pending {
    kind: u64,
    node: u64,
    value: [u8; access::VALUE_MAX],
    len: usize,
}

struct Client {
    badge: u64,
    frame: Option<Shared>,
    note: Option<u64>,
    name: [u8; 16],
    app: bool,
    assistive: bool,
    /// Bytes of its published tree, in heap page `i`.
    tree: usize,
    pending: Option<Pending>,
}

struct Service {
    clients: [Option<Client>; MAX_CLIENTS],
    /// Slots holding received capabilities, bit `k` for slot
    /// `FIRST_FREE + k`: freed when a client goes or attaches again, and
    /// reused, so repeated app launches do not run out of slots.
    used: u64,
}

/// Slots for received capabilities: from the first free one up to the
/// heap frames. Each client holds at most two (frame and notification).
const SLOTS: u64 = HEAP_FRAMES - cell::FIRST_FREE;
const _: () = assert!(SLOTS as usize >= 2 * MAX_CLIENTS);

impl Service {
    /// Gives a received capability's slot back.
    fn free(&mut self, slot: u64) {
        let _ = sys::unmap(slot);
        let _ = sys::delete(slot);
        if let Some(k) = slot.checked_sub(cell::FIRST_FREE).filter(|&k| k < SLOTS) {
            self.used &= !(1 << k);
        }
    }

    /// Drops client `i` and the capabilities it gave.
    fn drop_client(&mut self, i: usize) {
        if let Some(c) = self.clients[i].take() {
            for s in [c.frame.as_ref().map(|_| slot_of(&c)), c.note].into_iter().flatten() {
                self.free(s);
            }
        }
    }

    fn index(&self) -> Result<usize, u64> {
        let b = rt::idl::badge();
        self.clients.iter().position(|c| c.as_ref().is_some_and(|c| c.badge == b)).ok_or(err::NOT_ATTACHED)
    }

    fn frame(&self, i: usize) -> Result<&'static mut [u8; 4096], u64> {
        self.clients[i].as_ref().and_then(|c| c.frame.as_ref()).map(Shared::bytes).ok_or(err::NOT_ATTACHED)
    }

    fn assistive(&self) -> Result<usize, u64> {
        let i = self.index()?;
        if self.clients[i].as_ref().is_some_and(|c| c.assistive) { Ok(i) } else { Err(err::DENIED) }
    }

    /// Wakes every assistive cell: a tree changed.
    fn tell_readers(&self) {
        for c in self.clients.iter().flatten() {
            if c.assistive
                && let Some(n) = c.note
            {
                let _ = sys::signal(n);
            }
        }
    }
}

fn copy(i: usize) -> &'static mut [u8; 4096] {
    Shared(heap(i as u64)).bytes()
}

impl Access for Service {
    fn publish(&mut self, len: u64) -> Result<u64, u64> {
        let i = self.index()?;
        let len = len as usize;
        if len > TREE_MAX {
            return Err(err::INVALID);
        }
        let f = self.frame(i)?;
        copy(i)[..len].copy_from_slice(&f[..len]);
        if let Some(c) = self.clients[i].as_mut() {
            c.tree = len;
            if len == 0 {
                c.pending = None;
            }
        }
        self.tell_readers();
        Ok(0)
    }

    fn action(&mut self) -> Result<u64, u64> {
        let i = self.index()?;
        let f = self.frame(i)?;
        let c = self.clients[i].as_mut().ok_or(err::NOT_ATTACHED)?;
        let p = c.pending.take().ok_or(err::NOT_FOUND)?;
        access::put_action(f, p.node, core::str::from_utf8(&p.value[..p.len]).unwrap_or(""));
        Ok(p.kind)
    }

    fn tree(&mut self, index: u64) -> Result<u64, u64> {
        let me = self.assistive()?;
        let f = self.frame(me)?;
        // A cell that stopped took its frame with it: its tree goes too.
        for i in 0..MAX_CLIENTS {
            if self.clients[i].as_ref().is_some_and(|c| c.tree > 0 && !alive(c)) {
                self.drop_client(i);
            }
        }
        let (h, c) = (self.clients.iter().enumerate())
            .filter_map(|(h, c)| c.as_ref().filter(|c| c.tree > 0).map(|c| (h, c)))
            .nth(index as usize)
            .ok_or(err::NOT_FOUND)?;
        f[..c.tree].copy_from_slice(&copy(h)[..c.tree]);
        f[access::NAME..access::NAME + 16].copy_from_slice(&c.name);
        Ok(c.tree as u64 | (h as u64) << 16 | u64::from(!c.app) << 24)
    }

    fn act(&mut self, handle: u64, node: u64, kind: u64) -> Result<u64, u64> {
        let me = self.assistive()?;
        let (_, value) = access::get_action(self.frame(me)?);
        let mut p = Pending { kind, node, value: [0; access::VALUE_MAX], len: value.len() };
        p.value[..value.len()].copy_from_slice(value.as_bytes());
        let c = (self.clients.get_mut(handle as usize).and_then(Option::as_mut))
            .filter(|c| c.tree > 0)
            .ok_or(err::NOT_FOUND)?;
        // One action waits at a time: a newer one replaces it.
        c.pending = Some(p);
        if let Some(n) = c.note {
            let _ = sys::signal(n);
        }
        Ok(0)
    }

    fn attach(&mut self, slot: u64) -> Result<u64, u64> {
        if let Some(k) = slot.checked_sub(cell::FIRST_FREE).filter(|&k| k < SLOTS) {
            self.used |= 1 << k;
        }
        let r = self.take(slot);
        if r.is_err() {
            self.free(slot);
        }
        // The next capability goes to the lowest free slot.
        if let Some(k) = (0..SLOTS).find(|&k| self.used & 1 << k == 0) {
            rt::idl::receive_next_into(cell::FIRST_FREE + k);
        }
        r
    }
}

impl Service {
    /// A frame or notification a client attached, in `slot`.
    fn take(&mut self, slot: u64) -> Result<u64, u64> {
        let badge = rt::idl::badge();
        let (k, _, _) = sys::identify(slot).map_err(|_| err::INVALID)?;
        let i = match self.index() {
            Ok(i) => i,
            Err(_) => {
                let ask = |part| {
                    sys::call(SUPERVISOR, cell::CELLINFO, [badge, part, 0, 0]).map_or(cell::REFUSED, |m| m.words[0])
                };
                let info = ask(0);
                if info == cell::REFUSED {
                    return Err(err::DENIED);
                }
                let mut name = [0u8; 16];
                name[..8].copy_from_slice(&ask(1).to_le_bytes());
                name[8..].copy_from_slice(&ask(2).to_le_bytes());
                // An entry whose cell went away (its frame is gone) is
                // reused, with its slots.
                let free =
                    (self.clients.iter()).position(|c| c.as_ref().is_none_or(|c| c.frame.is_some() && !alive(c)));
                let i = free.ok_or(err::NO_SPACE)?;
                self.drop_client(i);
                self.clients[i] = Some(Client {
                    badge,
                    frame: None,
                    note: None,
                    name,
                    app: info & cell::cellinfo::APP != 0,
                    assistive: info & cell::cellinfo::ASSISTIVE != 0,
                    tree: 0,
                    pending: None,
                });
                if self.clients[i].as_ref().is_some_and(|c| c.assistive) {
                    let n = core::str::from_utf8(&name).unwrap_or("?").trim_end_matches('\0');
                    rt::println!("access: {n} is assistive: it may read every tree and act on it");
                }
                i
            }
        };
        // Attached again (a restarted cell): the old one goes.
        let c = self.clients[i].as_ref().ok_or(err::NOT_ATTACHED)?;
        let old = match k {
            kind::FRAME => c.frame.as_ref().map(|_| slot_of(c)),
            kind::NOTIFICATION => c.note,
            _ => return Err(err::INVALID),
        };
        if let Some(o) = old.filter(|&o| o != slot) {
            self.free(o);
        }
        let c = self.clients[i].as_mut().ok_or(err::NOT_ATTACHED)?;
        if k == kind::FRAME {
            c.frame = Some(Shared(cell::map_attached(slot).map_err(|e| e as u64)?));
            c.tree = 0; // a restarted cell publishes again
            c.pending = None;
        } else {
            c.note = Some(slot);
        }
        Ok(0)
    }
}

/// Whether the client's frame still exists (its cell has not stopped).
fn alive(c: &Client) -> bool {
    sys::identify(slot_of(c)).is_ok()
}

/// The slot a client's frame was received in (its mapping's page).
fn slot_of(c: &Client) -> u64 {
    c.frame.as_ref().map_or(0, |f| (f.0 - cell::ATTACH_BASE) / 4096)
}

fn main() -> ! {
    let mut svc = Service { clients: [const { None }; MAX_CLIENTS], used: 0 };
    serve_access(&mut svc, cell::SERVE, cell::FIRST_FREE)
}
