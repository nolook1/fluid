// SPDX-License-Identifier: MPL-2.0
//! Placement policy cell, v2 (Phase 7): decides which rung each cell runs
//! on. It is policy only: it reads the supervisor's board (`rt::placement`)
//! and asks for moves; the supervisor enforces the invariants and does the
//! moving, so a mistake here costs speed, not safety.
//!
//! The rules are those of v1 (Phase 5), now written as ECS systems in
//! `rt::placement::policy`:
//!
//! * **Promote on traffic.** A cell on the address-space rung that may
//!   share the sandbox (first-party, no secrets, has an IR build) and has
//!   served `PROMOTE_AFTER` requests since it last moved, without
//!   crashing, moves to the sandbox, where IR clients call it directly.
//! * **Demote on fault.** A cell in the sandbox that crashes
//!   `DEMOTE_AFTER` times since it last moved goes back behind a
//!   hardware boundary, and is not promoted again.
//!
//! Every step is journalled (the board it saw and the digest of the
//! policy's state after it). When the journal is full the cell replays it
//! from the snapshot taken when it started, checks that every step gives
//! the same state, and starts a new journal: deterministic replay of
//! policy, as the design asks, checked live.
//!
//! It only ever waits on its notification, which the supervisor signals
//! when the board changes.

#![no_std]
#![no_main]

use ecs::digest::{Journal, replay};
use rt::placement::policy::{self, DEMOTE_AFTER, PROMOTE_AFTER, World};
use rt::placement::{self, Board, Entry, MAX_CELLS, rung};
use rt::{cell, sys};

rt::manifest!(b"name=placement\nplacement=yes\n");
rt::cell_main!(main);

/// Steps between replays.
const JOURNAL: usize = 16;

/// The policy's state, the snapshot the journal starts from, and the
/// journal (statics: together they are larger than a cell's stack).
static mut WORLD: World = World::new();
static mut SNAPSHOT: World = World::new();
static mut JOURNAL_STEPS: Journal<[Entry; MAX_CELLS], JOURNAL> = Journal::new([EMPTY; MAX_CELLS]);
const EMPTY: Entry = Entry {
    name: [0; 16],
    rung: 0,
    trust: 0,
    secrets: 0,
    has_ir: 0,
    requests: 0,
    crashes: 0,
    moves: 0,
    moving: 0,
    quarantined: 0,
};

fn main() -> ! {
    let at = cell::ATTACH_BASE + cell::PLACEMENT_BOARD * 4096;
    if sys::map(cell::SELF_SPACE, cell::PLACEMENT_BOARD, at, sys::perm::READ).is_err() {
        rt::println!("placement: no board; nothing to decide");
        sys::abort();
    }
    // SAFETY: the supervisor's board page, mapped read-only here for the
    // life of the cell; only the supervisor writes it.
    let board = unsafe { &*(at as *const Board) };
    // SAFETY: this cell's only thread is the only user of these statics.
    let (world, snapshot, journal) =
        unsafe { ((&raw mut WORLD).as_mut(), (&raw mut SNAPSHOT).as_mut(), (&raw mut JOURNAL_STEPS).as_mut()) };
    let (Some(world), Some(snapshot), Some(journal)) = (world, snapshot, journal) else { sys::abort() };
    let mut replays = 0u64;
    rt::println!(
        "placement: policy v2 running as ECS systems (promote after {PROMOTE_AFTER} requests, demote after \
         {DEMOTE_AFTER} crashes)"
    );
    let _ = sys::send(cell::SUPERVISOR, cell::READY, [0; 4]);
    loop {
        let _ = sys::wait(cell::PLACEMENT_NOTE);
        let mut cells = [EMPTY; MAX_CELLS];
        for (i, c) in cells.iter_mut().enumerate() {
            // SAFETY: plain reads of a page the supervisor updates; a torn
            // read only delays a decision to the next signal.
            *c = unsafe { core::ptr::read_volatile(&board.cells[i]) };
        }
        policy::step(world, &cells);
        journal.record(cells, world.digest());
        for want in world.wants() {
            let e = &cells[want.index as usize];
            if want.to == rung::SANDBOX {
                rt::println!("placement: {} served {} requests: promoting it to the sandbox", e.name(), want.count);
            } else if want.quarantine {
                rt::println!("placement: {} had a request quarantined: demoting it", e.name());
            } else {
                rt::println!("placement: {} crashed {} times in the sandbox: demoting it", e.name(), want.count);
            }
            match sys::call(cell::SUPERVISOR, placement::MOVE, [want.index as u64, want.to, 0, 0]) {
                Ok(m) if m.words[0] == 0 || m.words[0] == placement::refused::DEFERRED => {}
                Ok(m) => rt::println!("placement: the supervisor refused to move {} (reason {})", e.name(), m.words[0]),
                Err(err) => rt::println!("placement: move request failed: {err:?}"),
            }
        }
        if journal.is_full() {
            match replay(snapshot, journal.inputs(), journal.digests(), policy::step, World::digest) {
                Ok(_) => {
                    replays += 1;
                    if replays == 1 {
                        rt::println!("placement: replayed {JOURNAL} steps from the journal: same decisions");
                    }
                }
                Err(k) => rt::println!("placement: REPLAY DIVERGED at step {k} of {JOURNAL}"),
            }
            *snapshot = world.clone();
            journal.clear();
        }
    }
}
