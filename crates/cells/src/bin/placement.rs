// SPDX-License-Identifier: MPL-2.0
//! Placement policy cell, v1 (Phase 5): decides which rung each cell runs
//! on. It is policy only: it reads the supervisor's board (`rt::placement`)
//! and asks for moves; the supervisor enforces the invariants and does the
//! moving, so a mistake here costs speed, not safety.
//!
//! The rules, deliberately simple:
//!
//! * **Promote on traffic.** A cell on the address-space rung that may
//!   share the sandbox (first-party, no secrets, has an IR build) and has
//!   served [`PROMOTE_AFTER`] requests since it last moved, without
//!   crashing, moves to the sandbox, where IR clients call it directly.
//! * **Demote on fault.** A cell in the sandbox that crashes
//!   [`DEMOTE_AFTER`] times since it last moved goes back behind a
//!   hardware boundary, and is not promoted again.
//!
//! It only ever waits on its notification, which the supervisor signals
//! when the board changes.

#![no_std]
#![no_main]

use rt::placement::{self, Board, MAX_CELLS, rung, trust};
use rt::{cell, sys};

rt::manifest!(b"name=placement\nplacement=yes\n");
rt::cell_main!(main);

const PROMOTE_AFTER: u64 = 100;
const DEMOTE_AFTER: u64 = 2;

/// What the policy remembers about a cell since its last move.
#[derive(Clone, Copy, Default)]
struct Seen {
    moves: u64,
    requests: u64,
    crashes: u64,
    /// Demoted for faults: stays behind a hardware boundary.
    demoted: bool,
    /// A move was asked for and not yet seen done.
    asked: bool,
}

fn main() -> ! {
    let at = cell::ATTACH_BASE + cell::PLACEMENT_BOARD * 4096;
    if sys::map(cell::SELF_SPACE, cell::PLACEMENT_BOARD, at, sys::perm::READ).is_err() {
        rt::println!("placement: no board; nothing to decide");
        sys::abort();
    }
    // SAFETY: the supervisor's board page, mapped read-only here for the
    // life of the cell; only the supervisor writes it.
    let board = unsafe { &*(at as *const Board) };
    let mut seen = [Seen::default(); MAX_CELLS];
    rt::println!(
        "placement: policy v1 running (promote after {PROMOTE_AFTER} requests, demote after {DEMOTE_AFTER} crashes)"
    );
    let _ = sys::send(cell::SUPERVISOR, cell::READY, [0; 4]);
    loop {
        let _ = sys::wait(cell::PLACEMENT_NOTE);
        for (i, s) in seen.iter_mut().enumerate() {
            // SAFETY: plain reads of a page the supervisor updates; a torn
            // read only delays a decision to the next signal.
            let e = unsafe { core::ptr::read_volatile(&board.cells[i]) };
            if e.name[0] == 0 || e.moving != 0 {
                continue;
            }
            if e.moves != s.moves || (s.asked && e.moving == 0) {
                // A move finished (or was refused): count from here.
                *s =
                    Seen { moves: e.moves, requests: e.requests, crashes: e.crashes, demoted: s.demoted, asked: false };
            }
            let (requests, crashes) = (e.requests - s.requests, e.crashes - s.crashes);
            let to = if e.rung == rung::SANDBOX && crashes >= DEMOTE_AFTER {
                rt::println!("placement: {} crashed {crashes} times in the sandbox: demoting it", e.name());
                s.demoted = true;
                rung::ADDRESS_SPACE
            } else if e.rung == rung::ADDRESS_SPACE
                && !s.demoted
                && crashes == 0
                && requests >= PROMOTE_AFTER
                && placement::allowed(&e, rung::SANDBOX).is_ok()
                && e.trust == trust::FIRST_PARTY
            {
                rt::println!("placement: {} served {requests} requests: promoting it to the sandbox", e.name());
                rung::SANDBOX
            } else {
                continue;
            };
            s.asked = true;
            match sys::call(cell::SUPERVISOR, placement::MOVE, [i as u64, to, 0, 0]) {
                Ok(m) if m.words[0] == 0 => {}
                Ok(m) => rt::println!("placement: the supervisor refused to move {} (reason {})", e.name(), m.words[0]),
                Err(err) => rt::println!("placement: move request failed: {err:?}"),
            }
        }
    }
}
