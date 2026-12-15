// SPDX-License-Identifier: MPL-2.0
//! Placement (Phase 5): how the supervisor and the placement policy cell
//! talk, and the two invariants no policy can override.
//!
//! Policy and mechanism are split as the design says. The supervisor
//! (mechanism) keeps a *board*, one shared page listing every cell: where
//! it runs, how far it is trusted, whether it holds secrets, and how many
//! requests it has served and crashes it has had. It signals the policy
//! cell's notification whenever the board changes. The policy cell reads
//! the board and asks the supervisor to [`MOVE`] cells between rungs; the
//! supervisor checks every request against [`allowed`] and refuses what
//! would break an invariant, so a wrong or compromised policy can make
//! the system slower, never unsafe.
//!
//! The supervisor never waits for the policy cell: it only signals it,
//! and answers its requests.

pub mod policy;

/// Rungs a cell can run on today (Phase 5 has two of the ladder's five).
pub mod rung {
    /// Its own address space (and I/O space): a hardware boundary.
    pub const ADDRESS_SPACE: u64 = 0;
    /// The sandbox host's address space, isolated by the cell IR.
    pub const SANDBOX: u64 = 1;

    pub const fn name(r: u64) -> &'static str {
        match r {
            ADDRESS_SPACE => "address-space",
            SANDBOX => "sandbox",
            _ => "?",
        }
    }
}

/// Trust levels (manifest `trust=`); a cell without one is untrusted.
pub mod trust {
    pub const UNTRUSTED: u64 = 0;
    pub const THIRD_PARTY: u64 = 1;
    pub const FIRST_PARTY: u64 = 2;
}

/// Most cells on the board (the supervisor's table of cells).
pub const MAX_CELLS: usize = 32;

/// One cell on the board. Written by the supervisor only.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Entry {
    /// The cell's name, NUL-padded; empty for an unused entry.
    pub name: [u8; 16],
    pub rung: u64,
    pub trust: u64,
    /// The manifest says `secrets=yes`.
    pub secrets: u64,
    /// It can move between rungs: it has an IR build and an endpoint, and
    /// owns no hardware (interrupts, ports and devices are not handed
    /// over yet).
    pub has_ir: u64,
    /// Requests served (reported by its server loop every [`LOAD_EVERY`]).
    pub requests: u64,
    /// Crashes, on any rung.
    pub crashes: u64,
    /// Moves between rungs completed.
    pub moves: u64,
    /// A move is in progress.
    pub moving: u64,
    /// Requests quarantined for it so far (it crashed on each of them on
    /// every try, `supervisor_core::quarantine`).
    pub quarantined: u64,
}

impl Entry {
    pub fn name(&self) -> &str {
        let n = self.name.iter().position(|&b| b == 0).unwrap_or(self.name.len());
        core::str::from_utf8(&self.name[..n]).unwrap_or("?")
    }
}

/// The board: one page, mapped read-write in the supervisor and
/// read-only in the policy cell.
#[repr(C)]
pub struct Board {
    /// Bumped on every change.
    pub version: u64,
    pub cells: [Entry; MAX_CELLS],
}

const _: () = assert!(core::mem::size_of::<Board>() <= 4096);

/// Policy to supervisor, on its `SUPERVISOR` capability: move the cell
/// with index `words[0]` (its id - 1) to rung `words[1]`. The reply value
/// is 0 if the move started, or an error code ([`refused`]).
pub const MOVE: u64 = 0x30fe;

/// Why the supervisor refused a move.
pub mod refused {
    /// It would put code that is not first-party in a shared address space.
    pub const NOT_FIRST_PARTY: u64 = 1;
    /// It would put a cell holding secrets in a shared address space.
    pub const SECRETS: u64 = 2;
    /// The cell has no IR build.
    pub const NO_IR: u64 = 3;
    /// Already there, already moving, another move in progress, or no
    /// such cell or rung.
    pub const BUSY: u64 = 4;
    pub const INVALID: u64 = 5;
    /// Not now: the user is interacting (input in the last half second),
    /// and a move must not land inside a frame or input deadline. Ask
    /// again later (Phase 10).
    pub const DEFERRED: u64 = 6;
}

/// From the compositor (a `launcher=yes` cell) to the supervisor: input
/// arrived; keep placement changes away for `words[0]` milliseconds.
pub const INTERACTIVE: u64 = 0x1a7e;

/// The invariants, checked by the supervisor on every placement whatever
/// asked for it: code that may be hostile stays behind a hardware
/// boundary (only first-party cells may share the sandbox's address
/// space), and cells holding secrets never share an address space.
/// `Err` carries a [`refused`] code.
pub fn allowed(e: &Entry, to: u64) -> Result<(), u64> {
    match to {
        rung::ADDRESS_SPACE => Ok(()),
        rung::SANDBOX if e.trust != trust::FIRST_PARTY => Err(refused::NOT_FIRST_PARTY),
        rung::SANDBOX if e.secrets != 0 => Err(refused::SECRETS),
        rung::SANDBOX if e.has_ir == 0 => Err(refused::NO_IR),
        rung::SANDBOX => Ok(()),
        _ => Err(refused::INVALID),
    }
}

/// Cell to supervisor: the server loop served `words[0]` requests since
/// its last report. Sent every [`LOAD_EVERY`] requests.
pub const LOAD: u64 = 0x10ad;
pub const LOAD_EVERY: u64 = 32;

/// Supervisor to cell, on the cell's own service endpoint, with one frame
/// capability: write your state into the frame (a little-endian u64
/// length, then the bytes; see `idl::serve`), then report [`PARKED`] and
/// stop serving. Requests that arrive meanwhile wait on the endpoint for
/// the cell's next placement, which restores the state before it serves.
pub const MIGRATE: u64 = 0x316;

/// Cell to supervisor: state saved for a move (`words[0]` bytes, or
/// `u64::MAX` if it did not fit), and this cell will serve nothing more.
pub const PARKED: u64 = 0x9a4c;

/// Bytes of state a cell can carry across a move (one page, less the
/// length word).
pub const STATE_MAX: usize = 4096 - 8;

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(trust: u64, secrets: u64, has_ir: u64) -> Entry {
        Entry { trust, secrets, has_ir, ..Entry::default() }
    }

    #[test]
    fn only_first_party_secret_free_cells_share_the_sandbox() {
        assert_eq!(allowed(&entry(trust::FIRST_PARTY, 0, 1), rung::SANDBOX), Ok(()));
        assert_eq!(allowed(&entry(trust::THIRD_PARTY, 0, 1), rung::SANDBOX), Err(refused::NOT_FIRST_PARTY));
        assert_eq!(allowed(&entry(trust::UNTRUSTED, 0, 1), rung::SANDBOX), Err(refused::NOT_FIRST_PARTY));
        assert_eq!(allowed(&entry(trust::FIRST_PARTY, 1, 1), rung::SANDBOX), Err(refused::SECRETS));
        assert_eq!(allowed(&entry(trust::FIRST_PARTY, 0, 0), rung::SANDBOX), Err(refused::NO_IR));
    }

    #[test]
    fn every_cell_may_have_its_own_address_space() {
        for t in [trust::UNTRUSTED, trust::THIRD_PARTY, trust::FIRST_PARTY] {
            assert_eq!(allowed(&entry(t, 1, 0), rung::ADDRESS_SPACE), Ok(()));
        }
        assert_eq!(allowed(&entry(trust::FIRST_PARTY, 0, 1), 7), Err(refused::INVALID));
    }
}
