// SPDX-License-Identifier: MPL-2.0
//! Quarantine across clients (0.1.1): which requests a cell refuses,
//! whoever sends them.
//!
//! Each client's stub already gives up on a request that crashed its
//! server on the first try and on every replay (`rt::idl`), but only for
//! that client: another client could send the same request and crash the
//! server the same number of times again. So the supervisor, which hears
//! of every crash on every rung, also learns which request the cell was
//! serving (its hash, from the cell's request note or from the sandbox
//! host) and counts crashes in a row on the same request. A request that
//! crashed the cell [`AFTER`] times in a row, with no request finished in
//! between, goes on the cell's list; the cell's server loop reads the list
//! when it starts and after every rollback, and refuses those requests
//! from every client with `QUARANTINED`, without running them.
//!
//! "In a row" is judged from the cell's count of finished requests: if it
//! is the same at this crash as right after the last one was recovered,
//! nothing finished in between. Requests that only crash at random (fault
//! injection, about one in ten) are interleaved with finished ones and
//! never reach [`AFTER`]. A hash that collides with another request's is
//! possible (64 bits, so not in practice); the cost would be a refused
//! request, never an unsafe one.

/// Crashes in a row on one request before it is quarantined: the first
/// try and the client stub's eight replays (`rt::idl::MAX_REPLAYS`), so
/// the client that found it gives up at the same moment.
pub const AFTER: u32 = 9;
/// Quarantined requests kept per cell (`rt::idl` reads this many).
pub const SLOTS: usize = 8;

/// `Suspects::finished` after a move: not known.
const MOVED: u64 = u64::MAX;

/// One cell's crash history and quarantine list.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Suspects {
    /// The request the last crash was in (0: none known).
    last: u64,
    /// The cell's finished-request count once that crash was recovered.
    finished: u64,
    /// Crashes in a row on `last`.
    count: u32,
    /// Quarantined requests (0: free), and how many were ever added.
    list: [u64; SLOTS],
    added: u32,
}

/// What a crash did to the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Not (yet) a request to refuse: its crashes in a row so far.
    Counting(u32),
    /// The request has just been quarantined.
    Quarantined,
    /// It was already on the list (a client sent it before reading the
    /// list again; the server loop refuses it from now on).
    Already,
}

impl Suspects {
    pub const fn new() -> Suspects {
        Suspects { last: 0, finished: 0, count: 0, list: [0; SLOTS], added: 0 }
    }

    /// The cell crashed while serving `hash` (0: between requests, or not
    /// known), having finished `finished` requests; after recovery it will
    /// have finished `after` (the same count if rolled back to a
    /// checkpoint, 0 if restarted from scratch).
    pub fn crashed(&mut self, hash: u64, finished: u64, after: u64) -> Verdict {
        if hash == 0 {
            self.last = 0;
            self.count = 0;
            self.finished = after;
            return Verdict::Counting(0);
        }
        if self.contains(hash) {
            self.finished = after;
            return Verdict::Already;
        }
        if hash == self.last && (finished == self.finished || self.finished == MOVED) {
            self.count += 1;
        } else {
            self.last = hash;
            self.count = 1;
        }
        self.finished = after;
        if self.count < AFTER {
            return Verdict::Counting(self.count);
        }
        // The oldest entry makes room once the list is full.
        self.list[self.added as usize % SLOTS] = hash;
        self.added = self.added.wrapping_add(1);
        self.last = 0;
        self.count = 0;
        Verdict::Quarantined
    }

    /// The cell moved to another rung, where its finished-request count
    /// starts again: the next crash continues the count whatever it says.
    pub fn moved(&mut self) {
        self.finished = MOVED;
    }

    pub fn contains(&self, hash: u64) -> bool {
        hash != 0 && self.list.contains(&hash)
    }

    /// Entry `i` of the list (0 past the end or for a free entry).
    pub fn entry(&self, i: u64) -> u64 {
        self.list.get(i as usize).copied().unwrap_or(0)
    }

    /// Requests quarantined so far (for the placement board).
    pub fn added(&self) -> u32 {
        self.added
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nine_crashes_in_a_row_quarantine() {
        let mut s = Suspects::new();
        for n in 1..AFTER {
            // Rolled back each time: the finished count stays at 5.
            assert_eq!(s.crashed(0xabc, 5, 5), Verdict::Counting(n));
        }
        assert_eq!(s.crashed(0xabc, 5, 5), Verdict::Quarantined);
        assert!(s.contains(0xabc));
        assert_eq!(s.entry(0), 0xabc);
        assert_eq!(s.added(), 1);
        assert_eq!(s.crashed(0xabc, 9, 9), Verdict::Already);
    }

    #[test]
    fn restarts_count_from_zero() {
        // A cell without checkpoints starts from scratch: it has finished
        // 0 requests after each restart, and the next crash finds 0.
        let mut s = Suspects::new();
        for _ in 1..AFTER {
            s.crashed(7, 0, 0);
        }
        assert_eq!(s.crashed(7, 0, 0), Verdict::Quarantined);
    }

    #[test]
    fn a_finished_request_in_between_resets() {
        let mut s = Suspects::new();
        for _ in 0..AFTER - 1 {
            s.crashed(7, 3, 3);
        }
        // Some request finished since: not in a row.
        assert_eq!(s.crashed(7, 4, 4), Verdict::Counting(1));
        // Another request crashed in between: not in a row either.
        for _ in 0..AFTER - 2 {
            s.crashed(7, 4, 4);
        }
        assert_eq!(s.crashed(8, 4, 4), Verdict::Counting(1));
        assert_eq!(s.crashed(7, 4, 4), Verdict::Counting(1));
        assert!(!s.contains(7));
    }

    #[test]
    fn a_move_keeps_the_count() {
        let mut s = Suspects::new();
        for _ in 0..4 {
            s.crashed(7, 12, 12);
        }
        // Moved to another rung mid-way: its count starts again there.
        s.moved();
        assert_eq!(s.crashed(7, 0, 0), Verdict::Counting(5));
        for _ in 0..3 {
            s.crashed(7, 0, 0);
        }
        assert_eq!(s.crashed(7, 0, 0), Verdict::Quarantined);
    }

    #[test]
    fn unknown_requests_are_never_quarantined() {
        let mut s = Suspects::new();
        for _ in 0..3 * AFTER {
            assert_eq!(s.crashed(0, 0, 0), Verdict::Counting(0));
        }
        assert!(!s.contains(0));
        assert_eq!((0..SLOTS as u64).map(|i| s.entry(i)).filter(|&e| e != 0).count(), 0);
    }

    #[test]
    fn the_list_keeps_the_latest() {
        let mut s = Suspects::new();
        for h in 1..=SLOTS as u64 + 2 {
            for _ in 0..AFTER {
                s.crashed(h, 0, 0);
            }
        }
        assert!(!s.contains(1) && !s.contains(2));
        assert!((3..=SLOTS as u64 + 2).all(|h| s.contains(h)));
        assert_eq!(s.entry(SLOTS as u64), 0);
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// Fewer than [`AFTER`] crashes, whatever they are, quarantine
    /// nothing.
    #[kani::proof]
    #[kani::unwind(10)]
    fn nothing_before_enough_crashes() {
        let mut s = Suspects::new();
        for _ in 0..AFTER - 1 {
            let v = s.crashed(kani::any(), kani::any(), kani::any());
            assert!(v != Verdict::Quarantined);
        }
        assert_eq!(s.added(), 0);
    }

    /// A crash outside any known request (hash 0) is never quarantined,
    /// and resets the count.
    #[kani::proof]
    #[kani::unwind(10)]
    fn unknown_requests_never_listed() {
        let mut s = Suspects::new();
        for _ in 0..AFTER {
            let (hash, done): (u64, u64) = (kani::any(), kani::any());
            if s.crashed(hash, done, done) == Verdict::Quarantined {
                assert!(hash != 0);
            }
        }
        assert!(!s.contains(0));
    }
}
