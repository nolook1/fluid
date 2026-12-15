// SPDX-License-Identifier: MPL-2.0
//! The placement policy as ECS systems (Phase 7).
//!
//! One entity per cell on the board, with three components: what the
//! board says about it ([`Entry`]), what happened since it last moved
//! ([`Since`]), and the move the policy wants ([`Want`], the outbox). One
//! [`step`] takes a copy of the board and runs three systems:
//!
//! * **observe** spawns and despawns entities as cells appear and go, and
//!   copies their board entries in;
//! * **track** restarts a cell's counters when a move finished or was
//!   refused;
//! * **decide** fills the outbox: demote a cell that crashed
//!   [`DEMOTE_AFTER`] times in the sandbox, or that had a request
//!   quarantined on any rung (0.1.1), and never promote it again;
//!   promote a first-party cell that served [`PROMOTE_AFTER`] requests
//!   on the address-space rung without crashing.
//!
//! The rules are the Phase 5 policy's, unchanged. What the ECS adds is
//! that a step is a pure function of the world and the board, so the
//! placement cell can journal each board and the digest after it, and
//! replay the journal from a snapshot to check that the same inputs give
//! the same decisions ([`ecs::digest::replay`]).
//!
//! A wrong decision is still only slow, never unsafe: the supervisor
//! checks every move against [`super::allowed`].

use super::{Entry, MAX_CELLS, rung, trust};
use ecs::digest::{Digest, Record};
use ecs::schedule::{self, Access, System};
use ecs::{Column, Entities, Entity};

pub const PROMOTE_AFTER: u64 = 100;
pub const DEMOTE_AFTER: u64 = 2;

// Component kinds (and the board input), for the systems' declarations.
const INPUT: u32 = 0;
const OBSERVED: u32 = 1;
const SINCE: u32 = 2;
const WANT: u32 = 3;

/// A cell's history since it last moved.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Since {
    pub moves: u64,
    pub requests: u64,
    pub crashes: u64,
    /// Requests quarantined for it, as last seen.
    pub quarantined: u64,
    /// Demoted for crashing: stays behind a hardware boundary.
    pub demoted: bool,
    /// A move was asked for and not yet seen done.
    pub asked: bool,
}

/// A move the policy wants: the cell's board index, where to, and why
/// (the requests served or crashes counted since its last move).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Want {
    pub index: u8,
    pub to: u64,
    pub count: u64,
    /// A demotion because a request was quarantined (`count` is then the
    /// number quarantined).
    pub quarantine: bool,
}

impl Record for Since {
    fn record(&self, d: &mut Digest) {
        d.word(self.moves).word(self.requests).word(self.crashes).word(self.quarantined);
        d.word(self.demoted as u64 | (self.asked as u64) << 1);
    }
}

impl Record for Want {
    fn record(&self, d: &mut Digest) {
        d.word(self.index as u64).word(self.to).word(self.count).word(self.quarantine as u64);
    }
}

impl Record for Entry {
    fn record(&self, d: &mut Digest) {
        for w in self.name.chunks(8) {
            d.word(u64::from_le_bytes(w.try_into().unwrap_or([0; 8])));
        }
        for w in [
            self.rung,
            self.trust,
            self.secrets,
            self.has_ir,
            self.requests,
            self.crashes,
            self.moves,
            self.moving,
            self.quarantined,
        ] {
            d.word(w);
        }
    }
}

#[derive(Clone)]
pub struct World {
    input: [Entry; MAX_CELLS],
    cells: Entities<MAX_CELLS>,
    /// The entity of each board index.
    at: [Option<Entity>; MAX_CELLS],
    observed: Column<Entry, MAX_CELLS>,
    since: Column<Since, MAX_CELLS>,
    want: Column<Want, MAX_CELLS>,
}

impl Default for World {
    fn default() -> Self {
        Self::new()
    }
}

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

impl World {
    pub const fn new() -> Self {
        World {
            input: [EMPTY; MAX_CELLS],
            cells: Entities::new(),
            at: [None; MAX_CELLS],
            observed: Column::new(EMPTY),
            since: Column::new(Since {
                moves: 0,
                requests: 0,
                crashes: 0,
                quarantined: 0,
                demoted: false,
                asked: false,
            }),
            want: Column::new(Want { index: 0, to: 0, count: 0, quarantine: false }),
        }
    }

    /// The moves wanted after the last step.
    pub fn wants(&self) -> impl Iterator<Item = &Want> {
        self.want.values().iter()
    }

    /// What the policy knows about board index `i`.
    pub fn since(&self, i: usize) -> Option<&Since> {
        self.at.get(i).copied().flatten().and_then(|e| self.since.get(e))
    }

    pub fn digest(&self) -> u64 {
        let mut d = Digest::new();
        self.observed.record(&mut d);
        self.since.record(&mut d);
        self.want.record(&mut d);
        d.finish()
    }
}

struct Observe;
impl System<World> for Observe {
    fn name(&self) -> &'static str {
        "observe"
    }
    fn access(&self) -> Access {
        // Spawning and despawning touch every component.
        Access::NONE.read(INPUT).write(OBSERVED).write(SINCE).write(WANT)
    }
    fn run(&mut self, w: &mut World) {
        for i in 0..MAX_CELLS {
            let e = w.input[i];
            match (e.name[0] != 0, w.at[i]) {
                (true, Some(id)) => {
                    let _ = w.observed.insert(id, e);
                }
                (true, None) => {
                    if let Some(id) = w.cells.spawn() {
                        let _ = w.observed.insert(id, e);
                        let _ = w.since.insert(
                            id,
                            Since {
                                moves: e.moves,
                                requests: e.requests,
                                crashes: e.crashes,
                                quarantined: e.quarantined,
                                ..Since::default()
                            },
                        );
                        w.at[i] = Some(id);
                    }
                }
                (false, Some(id)) => {
                    w.observed.remove(id);
                    w.since.remove(id);
                    w.want.remove(id);
                    w.cells.despawn(id);
                    w.at[i] = None;
                }
                (false, None) => {}
            }
        }
    }
}

struct Track;
impl System<World> for Track {
    fn name(&self) -> &'static str {
        "track"
    }
    fn access(&self) -> Access {
        Access::NONE.read(OBSERVED).write(SINCE)
    }
    fn run(&mut self, w: &mut World) {
        for (id, s) in w.since.iter_mut() {
            let Some(e) = w.observed.get(id) else { continue };
            if e.moving == 0 && (e.moves != s.moves || s.asked) {
                // A move finished (or was refused): count from here.
                *s = Since {
                    moves: e.moves,
                    requests: e.requests,
                    crashes: e.crashes,
                    quarantined: s.quarantined,
                    demoted: s.demoted,
                    asked: false,
                };
            }
        }
    }
}

struct Decide;
impl System<World> for Decide {
    fn name(&self) -> &'static str {
        "decide"
    }
    fn access(&self) -> Access {
        Access::NONE.read(OBSERVED).write(SINCE).write(WANT)
    }
    fn run(&mut self, w: &mut World) {
        w.want.clear();
        for i in 0..MAX_CELLS {
            let Some(id) = w.at[i] else { continue };
            let (Some(e), Some(s)) = (w.observed.get(id), w.since.get_mut(id)) else { continue };
            if e.moving != 0 || s.asked {
                continue;
            }
            let (requests, crashes) = (e.requests - s.requests, e.crashes - s.crashes);
            // A quarantined request is a deterministic crash: the cell
            // goes behind a hardware boundary at once, and stays there.
            let quarantined = e.quarantined > s.quarantined;
            if quarantined {
                s.quarantined = e.quarantined;
                s.demoted = true;
            }
            let want = if e.rung == rung::SANDBOX && quarantined {
                Want { index: i as u8, to: rung::ADDRESS_SPACE, count: e.quarantined, quarantine: true }
            } else if e.rung == rung::SANDBOX && crashes >= DEMOTE_AFTER {
                s.demoted = true;
                Want { index: i as u8, to: rung::ADDRESS_SPACE, count: crashes, quarantine: false }
            } else if e.rung == rung::ADDRESS_SPACE
                && !s.demoted
                && crashes == 0
                && requests >= PROMOTE_AFTER
                && e.trust == trust::FIRST_PARTY
                && super::allowed(e, rung::SANDBOX).is_ok()
            {
                Want { index: i as u8, to: rung::SANDBOX, count: requests, quarantine: false }
            } else {
                continue;
            };
            s.asked = true;
            let _ = w.want.insert(id, want);
        }
    }
}

/// One policy step over a copy of the board. The moves to ask for are
/// then in [`World::wants`].
pub fn step(w: &mut World, board: &[Entry; MAX_CELLS]) {
    w.input = *board;
    schedule::run(w, &mut [&mut Observe, &mut Track, &mut Decide]);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(name: &str, trust: u64) -> Entry {
        let mut e = Entry { trust, has_ir: 1, ..Entry::default() };
        e.name[..name.len()].copy_from_slice(name.as_bytes());
        e
    }

    #[test]
    fn promotes_on_traffic_and_demotes_on_crashes() {
        let mut board = [Entry::default(); MAX_CELLS];
        board[0] = cell("kv", trust::FIRST_PARTY);
        board[1] = cell("ping", trust::THIRD_PARTY);
        let mut w = World::new();
        step(&mut w, &board);
        assert_eq!(w.wants().count(), 0);
        board[0].requests = 128;
        board[1].requests = 128;
        step(&mut w, &board);
        assert_eq!(
            w.want.values(),
            [Want { index: 0, to: rung::SANDBOX, count: 128, quarantine: false }],
            "third-party code stays"
        );
        // Asked once: no second request while it waits.
        step(&mut w, &board);
        assert_eq!(w.wants().count(), 0);
        board[0].moving = 1;
        step(&mut w, &board);
        board[0] = Entry { moving: 0, moves: 1, rung: rung::SANDBOX, ..board[0] };
        step(&mut w, &board);
        board[0].crashes = 2;
        step(&mut w, &board);
        assert_eq!(w.want.values(), [Want { index: 0, to: rung::ADDRESS_SPACE, count: 2, quarantine: false }]);
        board[0] = Entry { moves: 2, rung: rung::ADDRESS_SPACE, requests: 1000, ..board[0] };
        step(&mut w, &board);
        assert_eq!(w.wants().count(), 0, "a demoted cell is not promoted again");
        assert!(w.since(0).unwrap().demoted);
        // A cell that leaves the board leaves the world.
        board[1] = Entry::default();
        step(&mut w, &board);
        assert!(w.since(1).is_none());
    }

    #[test]
    fn a_quarantine_demotes_at_once_and_for_good() {
        let mut board = [Entry::default(); MAX_CELLS];
        board[0] = Entry { rung: rung::SANDBOX, ..cell("ping", trust::FIRST_PARTY) };
        board[1] = cell("kv", trust::FIRST_PARTY);
        let mut w = World::new();
        step(&mut w, &board);
        // One crash only (below DEMOTE_AFTER), but its request was
        // quarantined: demoted now.
        board[0].crashes = 1;
        board[0].quarantined = 1;
        step(&mut w, &board);
        assert_eq!(w.want.values(), [Want { index: 0, to: rung::ADDRESS_SPACE, count: 1, quarantine: true }]);
        board[0] = Entry { moves: 1, rung: rung::ADDRESS_SPACE, requests: 1000, ..board[0] };
        step(&mut w, &board);
        assert_eq!(w.wants().count(), 0, "never promoted again");
        // On the address-space rung already: no move, but no promotion
        // later either.
        board[1].quarantined = 1;
        step(&mut w, &board);
        board[1].requests = 1000;
        step(&mut w, &board);
        assert_eq!(w.wants().count(), 0);
        assert!(w.since(1).unwrap().demoted);
    }

    #[test]
    fn a_journal_replays_to_the_same_decisions() {
        let mut board = [Entry::default(); MAX_CELLS];
        board[2] = cell("kv", trust::FIRST_PARTY);
        let start = World::new();
        let mut w = start.clone();
        let mut j = ecs::digest::Journal::<[Entry; MAX_CELLS], 16>::new(board);
        for k in 0..12u64 {
            board[2].requests = k * 20;
            if k == 7 {
                board[2] = Entry { moves: 1, rung: rung::SANDBOX, ..board[2] };
            }
            if k > 8 {
                board[2].crashes += 1;
            }
            step(&mut w, &board);
            j.record(board, w.digest());
        }
        let replayed = ecs::digest::replay(&start, j.inputs(), j.digests(), step, World::digest).ok().unwrap();
        assert_eq!(replayed.digest(), w.digest());
        // A policy with another threshold diverges, and replay says where.
        let other = |w: &mut World, b: &[Entry; MAX_CELLS]| {
            let mut b = *b;
            b[2].requests += 30;
            step(w, &b)
        };
        assert!(ecs::digest::replay(&start, j.inputs(), j.digests(), other, World::digest).is_err());
    }
}
