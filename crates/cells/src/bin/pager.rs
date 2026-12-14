// SPDX-License-Identifier: MPL-2.0
//! Pager cell (Phase 7): demand paging for one client cell, with page
//! reclaim written as ECS systems.
//!
//! The client's manifest says `pager=pager`, so the supervisor sends its
//! page faults here. The client attaches its address space; from then on
//! a fault inside its paged window (`cell::PAGED_BASE`) is answered by
//! copying the page in from the store into one of [`RESIDENT`] frames and
//! mapping that frame. When every frame is in use, one is reclaimed: its
//! mapping is removed and, if it may have been written, its page is copied
//! back to the store. The client sees each fault as a stall.
//!
//! Which frame to reclaim is the policy, chosen per run:
//!
//! * **FIFO (the baseline)** evicts the page loaded longest ago and writes
//!   every evicted page back, because it looks at nothing.
//! * **ECS** keeps one entity per resident page with three components
//!   (where it lives, its use bits, its age) and runs three systems when
//!   it needs a frame: *sample* reads the accessed and dirty bits through
//!   the frame capabilities (`page_bits`, one call for all frames),
//!   *age* shifts each page's age right and puts its accessed bit on top
//!   (the "aging" approximation of LRU from the 1970s), and *pick* takes
//!   the oldest page, a clean one on ties. Only dirty pages are written
//!   back. The batch plan (`ecs::schedule`) orders them sample, age, pick.
//!
//! The store is memory here (like a RAM swap tier), so a stall costs a
//! fault round trip and a page copy; with a disk each stall would cost a
//! disk read as well, and the policies would differ by more.
//!
//! The client trusts this cell with its address space. Faults outside the
//! window (a crash) are reported and left unanswered: handing them back to
//! the supervisor for kernel undo is not done yet.

#![no_std]
#![no_main]

use ecs::schedule::{self, Access, System};
use ecs::{Column, Entities, Entity};
use interfaces::pager::{self, CYCLES, ECS, EVICTIONS, FAULTS, FIFO, MAX_PAGES, WRITEBACKS};
use rt::sys::{self, kind, perm};
use rt::{cell, ipc, println};

rt::manifest!(b"name=pager\nprovides=pager\nmemory=176\n");
rt::cell_main!(main);

const RESIDENT: usize = pager::RESIDENT as usize;
const STORE: usize = MAX_PAGES as usize;
const PAGE: u64 = 4096;

/// The client's address space, once attached.
const SPACE: u64 = cell::FIRST_FREE;
/// Resident frames as this cell sees them (mapped at `VIEW_AT`) ...
const VIEW: u64 = 64;
/// ... and the copies mapped into the client: consecutive, so one
/// `page_bits` call covers them all.
const MAPPED: u64 = VIEW + RESIDENT as u64;
/// Store frames, mapped at `STORE_AT`.
const STORE_SLOTS: u64 = MAPPED + RESIDENT as u64;
const VIEW_AT: u64 = 0x0000_5000_0000_0000;
const STORE_AT: u64 = 0x0000_5000_1000_0000;

// Component kinds, for the systems' declarations.
const HOME: u32 = 0;
const BITS: u32 = 1;
const AGE: u32 = 2;
const VICTIM: u32 = 3;

/// Where a resident page lives (the page itself is in `frame_page`).
#[derive(Clone, Copy, Default)]
struct Home {
    frame: u8,
}

/// Its use since the last sample, from the hardware.
#[derive(Clone, Copy, Default)]
struct Bits {
    accessed: bool,
    dirty: bool,
}

/// The reclaim world: one entity per resident page.
struct World {
    pages: Entities<RESIDENT>,
    home: Column<Home, RESIDENT>,
    bits: Column<Bits, RESIDENT>,
    age: Column<u32, RESIDENT>,
    /// What `pick` chose.
    victim: Option<Entity>,
}

impl World {
    const fn new() -> Self {
        World {
            pages: Entities::new(),
            home: Column::new(Home { frame: 0 }),
            bits: Column::new(Bits { accessed: false, dirty: false }),
            age: Column::new(0),
            victim: None,
        }
    }
}

struct Sample;
impl System<World> for Sample {
    fn name(&self) -> &'static str {
        "sample"
    }
    fn access(&self) -> Access {
        Access::NONE.read(HOME).write(BITS)
    }
    fn run(&mut self, w: &mut World) {
        let (accessed, dirty) = sys::page_bits(MAPPED, RESIDENT as u64).unwrap_or((0, 0));
        for (e, home) in w.home.iter() {
            let bit = 1u64 << home.frame;
            if let Some(b) = w.bits.get_mut(e) {
                *b = Bits { accessed: accessed & bit != 0, dirty: dirty & bit != 0 };
            }
        }
    }
}

struct Age;
impl System<World> for Age {
    fn name(&self) -> &'static str {
        "age"
    }
    fn access(&self) -> Access {
        Access::NONE.read(BITS).write(AGE)
    }
    fn run(&mut self, w: &mut World) {
        for (e, age) in w.age.iter_mut() {
            let used = w.bits.get(e).is_some_and(|b| b.accessed);
            *age = *age >> 1 | (used as u32) << 31;
        }
    }
}

struct Pick;
impl System<World> for Pick {
    fn name(&self) -> &'static str {
        "pick"
    }
    fn access(&self) -> Access {
        Access::NONE.read(AGE).read(BITS).write(VICTIM)
    }
    fn run(&mut self, w: &mut World) {
        // Oldest first; among equals a clean page (no write-back), then the
        // lowest frame, so that runs are reproducible.
        w.victim = w
            .age
            .iter()
            .map(|(e, &age)| {
                let dirty = w.bits.get(e).is_some_and(|b| b.dirty);
                let frame = w.home.get(e).map_or(0, |h| h.frame);
                ((age, dirty, frame), e)
            })
            .min_by_key(|(k, _)| *k)
            .map(|(_, e)| e);
    }
}

struct Pager {
    policy: u64,
    pages: u64,
    /// The page in each resident frame.
    frame_page: [Option<u32>; RESIDENT],
    /// The entity of each resident frame (ECS policy).
    frame_entity: [Option<Entity>; RESIDENT],
    /// Frames in load order (FIFO policy): a ring.
    fifo: [u8; RESIDENT],
    fifo_head: usize,
    fifo_len: usize,
    world: World,
    stats: [u64; 4],
}

fn view(frame: usize) -> *mut u8 {
    (VIEW_AT + frame as u64 * PAGE) as *mut u8
}

fn store(page: usize) -> *mut u8 {
    (STORE_AT + page as u64 * PAGE) as *mut u8
}

impl Pager {
    /// Makes the frames and the store from this cell's own memory.
    fn setup() -> Result<(), sys::Error> {
        let make = |slot: u64, at: u64| -> Result<(), sys::Error> {
            sys::retype(cell::OWN_MEMORY, kind::FRAME, 1, cell::OWN_TABLE, slot)?;
            sys::map(cell::SELF_SPACE, slot, at, perm::READ | perm::WRITE)
        };
        for f in 0..RESIDENT as u64 {
            make(VIEW + f, VIEW_AT + f * PAGE)?;
            sys::derive(VIEW + f, cell::OWN_TABLE, MAPPED + f, 3, 0)?;
        }
        for p in 0..STORE as u64 {
            make(STORE_SLOTS + p, STORE_AT + p * PAGE)?;
        }
        Ok(())
    }

    fn reset(&mut self, policy: u64, pages: u64) {
        for f in 0..RESIDENT {
            if self.frame_page[f].take().is_some() {
                let _ = sys::unmap(MAPPED + f as u64);
            }
        }
        for p in 0..STORE {
            // SAFETY: store page `p` is mapped read-write by `setup`.
            unsafe { core::ptr::write_bytes(store(p), 0, PAGE as usize) };
        }
        self.frame_entity = [None; RESIDENT];
        self.fifo_len = 0;
        self.world = World::new();
        self.stats = [0; 4];
        self.policy = policy;
        self.pages = pages;
    }

    /// A frame for a new page: a free one, or a reclaimed one.
    fn frame(&mut self) -> usize {
        if let Some(f) = self.frame_page.iter().position(|p| p.is_none()) {
            return f;
        }
        self.stats[EVICTIONS as usize] += 1;
        let (f, dirty) = match self.policy {
            ECS => {
                schedule::run(&mut self.world, &mut [&mut Sample, &mut Age, &mut Pick]);
                let e = self.world.victim.take().expect("a resident page to reclaim");
                let f = self.world.home.get(e).map_or(0, |h| h.frame as usize);
                let dirty = self.world.bits.get(e).is_some_and(|b| b.dirty);
                self.forget(f);
                (f, dirty)
            }
            _ => {
                let f = self.fifo[self.fifo_head] as usize;
                self.fifo_head = (self.fifo_head + 1) % RESIDENT;
                self.fifo_len -= 1;
                (f, true)
            }
        };
        let _ = sys::unmap(MAPPED + f as u64);
        let old = self.frame_page[f].take().expect("a reclaimed frame holds a page") as usize;
        if dirty {
            self.stats[WRITEBACKS as usize] += 1;
            // SAFETY: both are distinct, mapped read-write pages of this cell.
            unsafe { core::ptr::copy_nonoverlapping(view(f), store(old), PAGE as usize) };
        }
        f
    }

    /// Drops frame `f`'s entity and components.
    fn forget(&mut self, f: usize) {
        if let Some(e) = self.frame_entity[f].take() {
            self.world.home.remove(e);
            self.world.bits.remove(e);
            self.world.age.remove(e);
            self.world.pages.despawn(e);
        }
    }

    /// Brings `page` in. Returns false if it is outside the window.
    fn fault(&mut self, page: u64) -> bool {
        if page >= self.pages {
            return false;
        }
        let t0 = sys::rdtsc();
        self.stats[FAULTS as usize] += 1;
        let f = self.frame();
        // SAFETY: as in `frame`.
        unsafe { core::ptr::copy_nonoverlapping(store(page as usize), view(f), PAGE as usize) };
        let at = cell::PAGED_BASE + page * PAGE;
        if let Err(e) = sys::map(SPACE, MAPPED + f as u64, at, perm::READ | perm::WRITE) {
            println!("pager: cannot map page {page}: {e:?}");
            return false;
        }
        self.frame_page[f] = Some(page as u32);
        match self.policy {
            ECS => {
                if let Some(e) = self.world.pages.spawn() {
                    let _ = self.world.home.insert(e, Home { frame: f as u8 });
                    let _ = self.world.bits.insert(e, Bits::default());
                    let _ = self.world.age.insert(e, 0);
                    self.frame_entity[f] = Some(e);
                }
            }
            _ => {
                self.fifo[(self.fifo_head + self.fifo_len) % RESIDENT] = f as u8;
                self.fifo_len += 1;
            }
        }
        self.stats[CYCLES as usize] += sys::rdtsc() - t0;
        true
    }
}

fn main() -> ! {
    if let Err(e) = Pager::setup() {
        println!("pager: no memory for frames ({e:?}); not paging");
        sys::abort();
    }
    let mut p = Pager {
        policy: FIFO,
        pages: 0,
        frame_page: [None; RESIDENT],
        frame_entity: [None; RESIDENT],
        fifo: [0; RESIDENT],
        fifo_head: 0,
        fifo_len: 0,
        world: World::new(),
        stats: [0; 4],
    };
    println!("pager: {RESIDENT} resident frames, a store of {STORE} pages; reclaim policies fifo and ecs");
    // The badge of the client that attached its space.
    let mut client = 0u64;
    let _ = sys::send(cell::SUPERVISOR, cell::READY, [0; 4]);
    let recv_slot = |client: u64| if client == 0 { SPACE } else { 0 };
    let mut next = ipc::recv(cell::SERVE, &[recv_slot(client)]);
    loop {
        let m = match next {
            Ok(m) => m,
            Err(_) => {
                next = ipc::recv(cell::SERVE, &[recv_slot(client)]);
                continue;
            }
        };
        let (label, value) = if m.label & 0xffff_0000 == sys::label::FAULT {
            let addr = m.words[0];
            let page = addr.wrapping_sub(cell::PAGED_BASE) / PAGE;
            if m.badge == client && addr >= cell::PAGED_BASE && p.fault(page) {
                (0, 0)
            } else {
                println!(
                    "pager: client {} crashed (fault {:#x} at {addr:#x}, rip {:#x}); it stays stopped",
                    m.badge,
                    m.label & 0xffff,
                    m.words[1]
                );
                next = ipc::recv(cell::SERVE, &[recv_slot(client)]);
                continue;
            }
        } else {
            match m.label {
                rt::idl::ATTACH if m.caps == 1 && client == 0 => {
                    client = m.badge;
                    (rt::idl::OK, 0)
                }
                1 if m.badge == client && m.words[1] <= MAX_PAGES => {
                    p.reset(m.words[0], m.words[1]);
                    (rt::idl::OK, 0)
                }
                2 if (m.words[0] as usize) < p.stats.len() => (rt::idl::OK, p.stats[m.words[0] as usize]),
                _ => (rt::idl::ERR, rt::idl::err::INVALID),
            }
        };
        next = ipc::reply_recv(cell::SERVE, label, &[value], &[recv_slot(client)]);
    }
}
