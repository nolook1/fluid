// SPDX-License-Identifier: MPL-2.0
//! The user-visible system-call ABI (spec §9). Shared by the substrate and
//! user-mode code so both sides always agree.
//!
//! Registers: `rax` = call number, arguments in `rdi, rsi, rdx, r10, r8, r9`.
//! On return `rax` = [`Error`] code (0 = success) and results come back in
//! `rdi, rsi, rdx, r10, r8, r9`.
//!
//! IPC messages (v0): `rsi` = label, `rdx, r10, r8, r9` = four data words;
//! receivers also get the sender's badge in `rdi`. Longer messages, the
//! passport and capability transfer through the IPC buffer come next.

/// System-call numbers.
pub mod sys {
    pub const DEBUG_PRINT: u64 = 0;
    pub const CALL: u64 = 1;
    pub const REPLY_RECV: u64 = 2;
    pub const RECV: u64 = 3;
    pub const SEND: u64 = 4;
    pub const SIGNAL: u64 = 5;
    pub const WAIT: u64 = 6;
    pub const YIELD: u64 = 7;
    pub const RETYPE: u64 = 8;
    pub const DERIVE: u64 = 9;
    pub const DELETE: u64 = 10;
    pub const REVOKE: u64 = 11;
    pub const MAP: u64 = 12;
    pub const UNMAP: u64 = 13;
    pub const THREAD_CONFIGURE: u64 = 14;
    pub const THREAD_START: u64 = 15;
    pub const THREAD_SUSPEND: u64 = 16;
    pub const DEBUG_EXIT: u64 = 17;
    pub const IDENTIFY: u64 = 18;
}

/// Error codes returned in `rax` (spec §8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u64)]
pub enum Error {
    Ok = 0,
    InvalidCap = 1,
    InsufficientRights = 2,
    InvalidArgument = 3,
    NotEnoughMemory = 4,
    SlotOccupied = 5,
    AlreadyMapped = 6,
    NotMapped = 7,
    WouldViolateWX = 8,
    WouldViolateIsolation = 9,
    NoReply = 10,
    InvalidSyscall = 11,
}

impl Error {
    pub fn from_u64(v: u64) -> Error {
        match v {
            0 => Error::Ok,
            1 => Error::InvalidCap,
            2 => Error::InsufficientRights,
            3 => Error::InvalidArgument,
            4 => Error::NotEnoughMemory,
            5 => Error::SlotOccupied,
            6 => Error::AlreadyMapped,
            7 => Error::NotMapped,
            8 => Error::WouldViolateWX,
            9 => Error::WouldViolateIsolation,
            10 => Error::NoReply,
            _ => Error::InvalidSyscall,
        }
    }
}

/// Mapping permissions for `MAP` (subset of capability rights).
pub mod perm {
    pub const READ: u64 = 1;
    pub const WRITE: u64 = 2;
    pub const EXECUTE: u64 = 4;
}

/// Object kinds for `RETYPE` (values of `cap::ObjType`).
pub mod kind {
    pub const MEMORY: u64 = 1;
    pub const FRAME: u64 = 2;
    pub const ADDRESS_SPACE: u64 = 3;
    pub const CAP_TABLE: u64 = 4;
    pub const THREAD: u64 = 5;
    pub const ENDPOINT: u64 = 6;
    pub const NOTIFICATION: u64 = 7;
}

/// Message labels the substrate itself generates.
pub mod label {
    /// Fault messages: `FAULT | vector`. Words: faulting address (CR2 for
    /// page faults), instruction pointer, error code, 0.
    pub const FAULT: u64 = 0xfa17_0000;
}

/// Lowest address that is not user space. Mappings must lie below it.
pub const USER_TOP: u64 = 0x0000_8000_0000_0000;

/// Capability slots of the first user process (spec §10, v0 layout).
pub mod init_slots {
    /// Index 0 is never a valid capability.
    pub const NULL: u64 = 0;
    pub const SELF_THREAD: u64 = 1;
    pub const SELF_SPACE: u64 = 2;
    pub const SELF_CAP_TABLE: u64 = 3;
    /// Untyped memory for everything init creates.
    pub const MEMORY: u64 = 4;
    /// First of the read+execute frame capabilities for init's own code
    /// and read-only data, in address order; the count is passed in `rsi`
    /// at entry and the first mapped address in `rdx`.
    pub const IMAGE_FRAMES: u64 = 8;
}

/// `(pages of the CapTable object, usable slots)` for `RETYPE` of a cap
/// table with `size` = number of pages. Slot 0 of every table is never
/// valid, so a one-page table has `SLOT_BYTES`-sized slots 1..N.
pub const fn cap_table_slots(pages: u64, slot_bytes: u64) -> u64 {
    pages * 4096 / slot_bytes - 1
}
