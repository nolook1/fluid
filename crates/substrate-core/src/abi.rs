// SPDX-License-Identifier: MPL-2.0
//! The user-visible system-call ABI (spec §9). Shared by the substrate and
//! user-mode code so both sides always agree.
//!
//! Registers: `rax` = call number, arguments in `rdi, rsi, rdx, r10, r8, r9`.
//! On return `rax` = [`Error`] code (0 = success) and results come back in
//! `rdi, rsi, rdx, r10, r8, r9`.
//!
//! IPC messages: `rsi` = message info ([`info`]: label, word count,
//! capability count), `rdx, r10, r8, r9` = words 0..4; words 4..64, the
//! capabilities to send, the slots to receive into and the passport live in
//! the thread's [`IpcBuffer`]. Receivers also get the sender's badge in
//! `rdi`.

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
    pub const SET_IPC_BUFFER: u64 = 19;
    pub const PORT_IN: u64 = 20;
    pub const PORT_OUT: u64 = 21;
    pub const DEVICE_FRAME: u64 = 22;
    pub const IRQ_CREATE: u64 = 23;
    pub const IRQ_BIND: u64 = 24;
    pub const IRQ_ACK: u64 = 25;
    pub const FRAME_PHYS: u64 = 26;
    pub const PORTS_SPLIT: u64 = 27;
    pub const IOSPACE_BIND: u64 = 28;
    pub const IOSPACE_MAP: u64 = 29;
    /// Returns the time-stamp counter frequency in kHz (in `rdi`). With
    /// `rdi` = 1: timer ticks so far in `rdi`, and in `rsi` interrupts
    /// that woke the idle processor (Phase 10, for measuring idle). With
    /// 2: the energy budget left in `rdi` and the flags in `rsi` of the
    /// request the last reply to this thread answered (Phase 10).
    pub const TSC_KHZ: u64 = 30;
    pub const PROTECT: u64 = 31;
    pub const THREAD_READ_REGISTERS: u64 = 32;
    pub const THREAD_WRITE_REGISTERS: u64 = 33;
    pub const THREAD_ABANDON_REPLY: u64 = 34;
    /// `vouch(code_signing, frame, table, index)`: places a `Trusted`
    /// read+execute copy of `frame` (which must be read+execute and not
    /// writable) at `index` of `table` (spec I7, O1).
    pub const VOUCH: u64 = 35;
    /// `page_bits(first, count)`: for the `count` (1..=64) frame
    /// capabilities in slots `first..first + count`, returns in `rdi` a
    /// mask of those whose mapping was accessed and in `rsi` a mask of
    /// those whose mapping was written, and clears the accessed bits.
    /// Bit `i` is slot `first + i`; an unmapped frame reads as neither.
    /// This is how a pager cell sees page use (Phase 7): through the
    /// frame capabilities it holds, never through a global table.
    pub const PAGE_BITS: u64 = 36;
    /// `thread_window(thread, first, size, count)`: gives the thread
    /// `count` slot windows of `size` slots each, window `k` starting
    /// after slot `first + k * size` of its table. A system call made with
    /// [`windowed`]`(nr, k)` sees only window `k`, as slots `1 .. size`:
    /// every capability it names, every capability it sends and every
    /// slot it receives into. `count` 0 removes the windows. A windowed
    /// call cannot change them. The sandbox host's threads get one window
    /// per IR cell, so the substrate, not the host, keeps each cell's
    /// slots inside its own window.
    pub const THREAD_WINDOW: u64 = 37;
    /// `note_bind(notification)`: binds the notification (Read right) to
    /// the calling thread, so that a `recv` or `reply_recv` it makes also
    /// returns once the notification is signalled, with label
    /// [`super::label::NOTIFIED`], badge 0 and the signalled bits as word 0
    /// (the bits are cleared). Slot 0 unbinds. A notification is bound to
    /// at most one thread and a thread to at most one notification
    /// (`InvalidArgument` otherwise). This is how a server that also
    /// drives a device hears its interrupts without a second thread or
    /// polling (0.3.0; seL4's bound notifications are the prior art).
    pub const NOTE_BIND: u64 = 38;
    /// Flag in the system call number: see [`windowed`].
    pub const WINDOWED: u64 = 1 << 8;

    /// System call `nr` with its slots resolved in window `k` of the
    /// calling thread (`InvalidSyscall` if it has no such window).
    pub const fn windowed(nr: u64, k: u64) -> u64 {
        nr | WINDOWED | (k & 0xffff) << 16
    }
}

/// The table slot that slot `s` of a window names: windows start after
/// slot `first` and hold `size - 1` slots, `1 .. size` (slot 0 stays the
/// null slot). `None` outside the window. The substrate resolves windowed
/// system calls with this; the sandbox host lays its windows out with it.
pub const fn window_slot(first: u64, size: u64, s: u64) -> Option<u64> {
    if s >= 1 && s < size { first.checked_add(s) } else { None }
}

/// The table slot that slot `s` names in window `k` of a thread whose
/// windows are `(first, size, count)` (`sys::THREAD_WINDOW`): `None` if
/// the thread has no window `k` or `s` is outside it.
pub const fn thread_window_slot(window: (u64, u64, u64), k: u64, s: u64) -> Option<u64> {
    let (first, size, count) = window;
    if k >= count {
        return None;
    }
    match k.checked_mul(size) {
        Some(off) => match first.checked_add(off) {
            Some(start) => window_slot(start, size, s),
            None => None,
        },
        None => None,
    }
}

/// Packs a message label (32 bits), word count (0..=64) and capability
/// count (0..=4) into the `rsi` message-info register.
pub const fn info(label: u64, words: u64, caps: u64) -> u64 {
    let w = if words > MAX_WORDS { MAX_WORDS } else { words };
    let c = if caps > MAX_CAPS { MAX_CAPS } else { caps };
    (label & 0xffff_ffff) | (w << 32) | (c << 40)
}
pub const fn info_label(i: u64) -> u64 {
    i & 0xffff_ffff
}
pub const fn info_words(i: u64) -> u64 {
    (i >> 32) & 0x7f
}
pub const fn info_caps(i: u64) -> u64 {
    (i >> 40) & 0x7
}

pub const MAX_WORDS: u64 = 64;
pub const MAX_CAPS: u64 = 4;

/// Request passport (spec §7.4): copied from sender to receiver on every
/// message, so it follows work across cells.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Passport {
    pub deadline_ns: u64,
    pub energy_budget: u64,
    pub trace_id: [u64; 2],
    pub flags: u64,
}

/// Per-thread message buffer, one page, registered with `SET_IPC_BUFFER`.
#[repr(C)]
pub struct IpcBuffer {
    /// Message words; 0..4 travel in registers and are unused here.
    pub words: [u64; MAX_WORDS as usize],
    /// Capability slots to send (count in the message info). Requires the
    /// `Grant` right on the endpoint capability used.
    pub send_caps: [u64; MAX_CAPS as usize],
    /// Where received capabilities go, in the receiver's own table;
    /// 0 = refuse. The count received is in the incoming message info.
    pub recv_slots: [u64; MAX_CAPS as usize],
    /// Outgoing passport before sending; incoming passport after receiving.
    pub passport: Passport,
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
    /// The hardware this call needs is absent (for example no IOMMU).
    NotSupported = 12,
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
            12 => Error::NotSupported,
            _ => Error::InvalidSyscall,
        }
    }
}

/// `THREAD_CONFIGURE`'s priority argument with this bit set: the thread
/// may use the x87 and SSE registers, which the substrate saves and
/// restores for it (0.2.0). Other threads fault (#NM) if they try.
pub const THREAD_FPU: u64 = 1 << 8;

/// Mapping permissions for `MAP` (subset of capability rights).
pub mod perm {
    pub const READ: u64 = 1;
    pub const WRITE: u64 = 2;
    pub const EXECUTE: u64 = 4;
    /// Bits 8..=11: the page's protection key (memory-key rung). Key 0 is
    /// every page's default; a nonzero key needs protection keys on the
    /// CPU (`NotSupported` otherwise). User code sees whether they are on
    /// in CPUID leaf 7, ECX bit 4 (OSPKE), and sets which keys it may use
    /// with `wrpkru`; the substrate keeps each thread's PKRU.
    pub const KEY_SHIFT: u64 = 8;
    pub const KEY_MASK: u64 = 0xf << KEY_SHIFT;
    pub const fn key(k: u64) -> u64 {
        (k & 0xf) << KEY_SHIFT
    }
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
    pub const IO_PORTS: u64 = 10;
    pub const DEVICE_MEMORY: u64 = 11;
    pub const INTERRUPT: u64 = 8;
    pub const INTERRUPT_CONTROL: u64 = 9;
    pub const IO_SPACE: u64 = 12;
    pub const DMA_CONTROL: u64 = 13;
    pub const CODE_SIGNING: u64 = 14;
}

/// Message labels the substrate itself generates.
pub mod label {
    /// Fault messages: `FAULT | vector`. Words: faulting address (CR2 for
    /// page faults), instruction pointer, error code, 0.
    pub const FAULT: u64 = 0xfa17_0000;
    /// A bound notification was signalled (`sys::NOTE_BIND`). Word 0:
    /// the bits. Badge 0, which no client's endpoint capability has.
    pub const NOTIFIED: u64 = 0xb07e_0000;
}

/// Where the substrate maps init's IPC buffer.
pub const INIT_IPC_BUFFER: u64 = 0x0000_7ffe_0000_0000;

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
    /// All I/O ports the substrate does not keep for itself.
    pub const IO_PORTS: u64 = 5;
    /// Creates interrupt capabilities.
    pub const INTERRUPT_CONTROL: u64 = 6;
    /// Physical address space that is not RAM (device registers), below 64 TiB.
    pub const DEVICE_MEMORY: u64 = 7;
    /// Binds PCI devices to I/O spaces (IOMMU domains).
    pub const DMA_CONTROL: u64 = 8;
    /// Marks frames `Trusted` (`VOUCH`): the supervisor uses it for the
    /// code its IR compiler writes (spec I7, O1).
    pub const CODE_SIGNING: u64 = 9;
    /// First of the read+execute frame capabilities for init's own code
    /// and read-only data, in address order; the count is passed in `rsi`
    /// at entry and the first mapped address in `rdx`.
    pub const IMAGE_FRAMES: u64 = 10;
}

/// `(pages of the CapTable object, usable slots)` for `RETYPE` of a cap
/// table with `size` = number of pages. Slot 0 of every table is never
/// valid, so a one-page table has `SLOT_BYTES`-sized slots 1..N.
pub const fn cap_table_slots(pages: u64, slot_bytes: u64) -> u64 {
    pages * 4096 / slot_bytes - 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows() {
        // Slot 0 and slots at or past the size are outside.
        assert_eq!(window_slot(256, 112, 0), None);
        assert_eq!(window_slot(256, 112, 1), Some(257));
        assert_eq!(window_slot(256, 112, 111), Some(367));
        assert_eq!(window_slot(256, 112, 112), None);
        assert_eq!(window_slot(u64::MAX, 112, 1), None);
        // The call number keeps its low byte; the window is in bits 16..32.
        let n = sys::windowed(sys::IDENTIFY, 3);
        assert_eq!((n & 0xff, n & sys::WINDOWED != 0, n >> 16 & 0xffff), (sys::IDENTIFY, true, 3));
    }
}

/// Kani proofs (`cargo xtask verify`): a windowed system call resolves
/// every slot strictly inside its own window, so two windows of a thread
/// never share a slot and none reaches slot `first` or below.
#[cfg(kani)]
mod proofs {
    use super::*;

    /// For the window size the sandbox host uses (112 slots) and any
    /// first slot, count, window and slot: a symbolic size makes the
    /// solver's multiplication too slow, as in `sandbox-core`.
    #[kani::proof]
    fn windows_confine() {
        let window: (u64, u64, u64) = (kani::any(), 112, kani::any());
        let (k, s): (u64, u64) = (kani::any(), kani::any());
        // The call number holds a 16-bit window index.
        kani::assume(k < 1 << 16);
        if let Some(r) = thread_window_slot(window, k, s) {
            let (first, size, count) = window;
            assert!(k < count && s >= 1 && s < size);
            // Inside window k: after its start, before the next window's.
            let start = first as u128 + k as u128 * size as u128;
            assert!((r as u128) > start && (r as u128) < start + size as u128);
        }
    }
}
