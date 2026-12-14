// SPDX-License-Identifier: MPL-2.0
//! The sandbox host's rules, as pure functions with proofs.
//!
//! The sandbox host (`crates/cells/src/bin/sandbox.rs`) is trusted: it
//! shares an address space with every IR cell on the sandbox rung and
//! makes their system calls for them. Everything it decides about what a
//! cell may reach is here, apart from the code that acts on it:
//!
//! * [`rule`]: which system calls a cell may make, and which of their
//!   arguments name capability slots. Anything not listed is refused.
//! * [`window_slot`]: a cell's slot `s` is a slot in its own window of
//!   the host's table; windows never overlap.
//! * [`in_memory`]: a pointer a cell passes is an offset into its own
//!   memory, and the whole range must be inside it.
//! * [`extra_words`]: the message words copied between IPC buffers.
//! * [`scan`]: compiled cell code holds no instruction, at any byte
//!   offset, that changes protection-key rights or enters the substrate.
//!
//! The Kani proofs at the end check these for every input (`cargo xtask
//! verify`); the unit tests pin the concrete layout. What stays in the
//! host is plumbing: copying, locking, and running compiled code.

#![no_std]

use substrate_core::abi::{MAX_WORDS, sys};

/// The host's first slot of instance 0's window, and slots per window
/// (`rt::sandbox` checks the latter against the cell layout).
pub const SLOT_BASE: u64 = 256;
pub const WINDOW: u64 = 112;

/// How the host treats one argument of a system call it passes on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Arg {
    /// Passed unchanged (a number: a port, a value, a label).
    Value,
    /// A capability slot of the cell: translated into its window.
    Slot,
    /// Not used by the call: passed as 0.
    Zero,
}

/// What the host does with a system call number from a cell.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Rule {
    /// Pass it to the substrate with the arguments translated as listed.
    Pass([Arg; 6]),
    /// `DEBUG_PRINT(pointer, length)`: the text must be in the cell's memory.
    Print,
    /// `CALL`: run the server directly if it is an IR cell here, else IPC.
    Call,
    /// `SEND`, `RECV`, `REPLY_RECV`: IPC through the endpoint in argument
    /// 0, with the IPC buffer copied and its slots translated.
    Ipc,
    /// `WAIT` on the notification in argument 0, letting go of the cell.
    Wait,
    /// `MAP(SELF_SPACE, frame, 0, perms)`: into the cell's attach window.
    Map,
    /// `UNMAP(frame)` of a frame in the attach window.
    Unmap,
    /// `DELETE(slot)` of the cell's own capability.
    Delete,
    /// Not offered: the call fails with `InvalidSyscall`.
    Refuse,
}

use Arg::{Slot as S, Value as V, Zero as Z};

/// The system calls an IR cell may make. Everything else (retype, derive,
/// revoke, threads, address spaces, devices, IOMMU binding, protection,
/// vouching) could change the host or reach beyond the cell's grants, so
/// it is refused.
pub const fn rule(n: u64) -> Rule {
    match n {
        sys::DEBUG_PRINT => Rule::Print,
        sys::CALL => Rule::Call,
        sys::SEND | sys::RECV | sys::REPLY_RECV => Rule::Ipc,
        sys::WAIT => Rule::Wait,
        sys::MAP => Rule::Map,
        sys::UNMAP => Rule::Unmap,
        sys::DELETE => Rule::Delete,
        sys::YIELD | sys::TSC_KHZ => Rule::Pass([Z; 6]),
        sys::DEBUG_EXIT => Rule::Pass([V, Z, Z, Z, Z, Z]),
        sys::SIGNAL | sys::IDENTIFY | sys::FRAME_PHYS | sys::IRQ_ACK => Rule::Pass([S, Z, Z, Z, Z, Z]),
        sys::PORT_IN | sys::PORT_OUT => Rule::Pass([S, V, V, V, Z, Z]),
        sys::IRQ_BIND => Rule::Pass([S, S, Z, Z, Z, Z]),
        sys::IOSPACE_MAP => Rule::Pass([S, S, V, V, Z, Z]),
        _ => Rule::Refuse,
    }
}

/// Every system call [`rule`] does not refuse. A proof checks the two
/// agree, so offering a new call means changing both, on purpose.
pub const OFFERED: [u64; 20] = [
    sys::DEBUG_PRINT,
    sys::CALL,
    sys::SEND,
    sys::RECV,
    sys::REPLY_RECV,
    sys::WAIT,
    sys::MAP,
    sys::UNMAP,
    sys::DELETE,
    sys::YIELD,
    sys::TSC_KHZ,
    sys::DEBUG_EXIT,
    sys::SIGNAL,
    sys::IDENTIFY,
    sys::FRAME_PHYS,
    sys::IRQ_ACK,
    sys::PORT_IN,
    sys::PORT_OUT,
    sys::IRQ_BIND,
    sys::IOSPACE_MAP,
];

/// The arguments of a passed call, translated by `rules` with `slot`
/// (the cell's slot to a host slot). `None` if a slot is outside the
/// cell's window.
pub fn translate(rules: [Arg; 6], a: [u64; 6], slot: impl Fn(u64) -> Option<u64>) -> Option<[u64; 6]> {
    let mut out = [0u64; 6];
    for i in 0..6 {
        out[i] = match rules[i] {
            Arg::Value => a[i],
            Arg::Slot => slot(a[i])?,
            Arg::Zero => 0,
        };
    }
    Some(out)
}

/// Host slot of slot `s` in window `k`, for windows of `size` slots
/// starting at host slot `base`: slot 0 (the null slot) and anything at
/// or past `size` are outside.
pub const fn window_slot(base: u64, size: u64, k: u64, s: u64) -> Option<u64> {
    substrate_core::abi::window_slot(base + k * size, size, s)
}

/// The offset of `len` bytes at `addr` in a memory of `size` bytes, if
/// they are all inside it. Addresses are 32-bit (the IR's), so the high
/// half of `addr` is ignored, as the compiled code ignores it.
pub const fn in_memory(addr: u64, len: u64, size: u64) -> Option<u64> {
    let addr = addr & 0xffff_ffff;
    match addr.checked_add(len) {
        Some(end) if end <= size => Some(addr),
        _ => None,
    }
}

/// The message words beyond the four in registers that a message of
/// `words` words carries in the IPC buffer: indices `4..end`.
pub const fn extra_words(words: u64) -> core::ops::Range<usize> {
    let end = if words < 4 {
        4
    } else if words > MAX_WORDS {
        MAX_WORDS
    } else {
        words
    };
    4..end as usize
}

/// Instructions compiled cell code must not contain at any byte offset,
/// whether the compiler meant them or they hide inside other
/// instructions' bytes (ERIM's binary inspection): with them, a cell
/// whose control flow is hijacked could change its own memory-key rights
/// or call the substrate with the host's capabilities.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Forbidden {
    /// `wrpkru` (0F 01 EF): sets the protection-key rights.
    Wrpkru,
    /// `xrstor`/`xrstor64` with a memory operand (0F AE /5): can load the
    /// PKRU register from memory.
    Xrstor,
    /// `syscall` (0F 05) or `sysenter` (0F 34): enters the substrate
    /// directly, with the host thread's capabilities.
    Syscall,
    /// `wrfsbase`/`wrgsbase` (F3 0F AE /2, /3): would change the
    /// segment bases the gates use.
    WriteSegmentBase,
}

impl Forbidden {
    pub const fn name(self) -> &'static str {
        match self {
            Forbidden::Wrpkru => "wrpkru",
            Forbidden::Xrstor => "xrstor",
            Forbidden::Syscall => "syscall",
            Forbidden::WriteSegmentBase => "wrfsbase",
        }
    }
}

/// The first forbidden instruction in `code` at any byte offset, and the
/// offset. Byte-wise, so an instruction hidden in the middle of another
/// (an immediate, a displacement) counts too. Prefixes before the
/// opcode bytes do not matter: the bytes from 0F on decode the same way.
pub fn scan(code: &[u8]) -> Option<(usize, Forbidden)> {
    let at = |i: usize| code.get(i).copied();
    for (i, &b) in code.iter().enumerate() {
        if b != 0x0f {
            continue;
        }
        let found = match (at(i + 1), at(i + 2)) {
            (Some(0x01), Some(0xef)) => Some(Forbidden::Wrpkru),
            (Some(0x05 | 0x34), _) => Some(Forbidden::Syscall),
            // ModRM: mod != 3 (memory) with reg 5 is xrstor; with an F3
            // prefix, mod == 3 and reg 2 or 3 is wr{fs,gs}base.
            (Some(0xae), Some(m)) if m >> 6 != 3 && (m >> 3) & 7 == 5 => Some(Forbidden::Xrstor),
            (Some(0xae), Some(m)) if m >> 6 == 3 && matches!((m >> 3) & 7, 2 | 3) => Some(Forbidden::WriteSegmentBase),
            _ => None,
        };
        if let Some(f) = found {
            return Some((i, f));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forbidden_instructions_are_found_anywhere() {
        assert_eq!(scan(&[0x90, 0x0f, 0x01, 0xef]), Some((1, Forbidden::Wrpkru)));
        // Inside an immediate: mov eax, 0x00050f00.
        assert_eq!(scan(&[0xb8, 0x00, 0x0f, 0x05, 0x00]), Some((2, Forbidden::Syscall)));
        assert_eq!(scan(&[0x0f, 0x34]), Some((0, Forbidden::Syscall)));
        // xrstor [rax] (0F AE 28) and xrstor64 [rdi] (48 0F AE 2F).
        assert_eq!(scan(&[0x0f, 0xae, 0x28]), Some((0, Forbidden::Xrstor)));
        assert_eq!(scan(&[0x48, 0x0f, 0xae, 0x2f]), Some((1, Forbidden::Xrstor)));
        // wrfsbase rax (F3 0F AE D0).
        assert_eq!(scan(&[0xf3, 0x0f, 0xae, 0xd0]), Some((1, Forbidden::WriteSegmentBase)));
        // Allowed: lfence (0F AE E8), xsave [rax] (0F AE 20), cpuid
        // (0F A2), ud2 (0F 0B), a lone 0F at the end.
        assert_eq!(scan(&[0x0f, 0xae, 0xe8, 0x0f, 0xae, 0x20, 0x0f, 0xa2, 0x0f, 0x0b, 0x0f]), None);
    }

    #[test]
    fn offered_calls_are_exactly_those_not_refused() {
        for n in 0..64 {
            assert_eq!(rule(n) != Rule::Refuse, OFFERED.contains(&n), "system call {n}");
        }
    }

    #[test]
    fn calls_that_change_the_host_are_refused() {
        for n in [
            sys::RETYPE,
            sys::DERIVE,
            sys::REVOKE,
            sys::THREAD_CONFIGURE,
            sys::THREAD_START,
            sys::THREAD_SUSPEND,
            sys::SET_IPC_BUFFER,
            sys::DEVICE_FRAME,
            sys::IRQ_CREATE,
            sys::PORTS_SPLIT,
            sys::IOSPACE_BIND,
            sys::PROTECT,
            sys::THREAD_READ_REGISTERS,
            sys::THREAD_WRITE_REGISTERS,
            sys::THREAD_ABANDON_REPLY,
            sys::VOUCH,
        ] {
            assert_eq!(rule(n), Rule::Refuse, "system call {n}");
        }
    }

    #[test]
    fn windows_and_pointers() {
        assert_eq!(window_slot(256, 112, 0, 0), None);
        assert_eq!(window_slot(256, 112, 0, 1), Some(257));
        assert_eq!(window_slot(256, 112, 1, 111), Some(256 + 223));
        assert_eq!(window_slot(256, 112, 1, 112), None);
        assert_eq!(in_memory(0x1_0000_0010, 8, 0x20), Some(0x10));
        assert_eq!(in_memory(0x18, 9, 0x20), None);
        assert_eq!(in_memory(u64::MAX, 2, 0xffff_ffff), None);
        assert_eq!(in_memory(0, u64::MAX, u64::MAX - 1), None);
        assert_eq!(extra_words(2), 4..4);
        assert_eq!(extra_words(10), 4..10);
        assert_eq!(extra_words(1000), 4..MAX_WORDS as usize);
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// The allowlist is exactly what `rule` lets through.
    #[kani::proof]
    fn only_offered_calls_pass() {
        let n: u64 = kani::any();
        assert_eq!(rule(n) != Rule::Refuse, OFFERED.contains(&n));
    }

    /// A slot a cell names lands inside its own window, never in another
    /// cell's, nor in the host's own slots below `base`. Checked for the
    /// layout the host uses (`rt::sandbox`: 112-slot windows from slot
    /// 256) and any 256 windows; symbolic window sizes make the solver's
    /// multiplications too slow.
    #[kani::proof]
    fn windows_are_disjoint() {
        let (base, size) = (SLOT_BASE, WINDOW);
        let (k1, k2): (u8, u8) = (kani::any(), kani::any());
        let (k1, k2) = (u64::from(k1), u64::from(k2));
        let (s1, s2): (u64, u64) = (kani::any(), kani::any());
        if let (Some(h1), Some(h2)) = (window_slot(base, size, k1, s1), window_slot(base, size, k2, s2)) {
            assert!(h1 > base + k1 * size && h1 < base + (k1 + 1) * size);
            if k1 != k2 {
                assert_ne!(h1, h2);
            }
        }
    }

    /// Every slot argument of a passed call is translated into the
    /// window; no raw slot number reaches the substrate.
    #[kani::proof]
    fn passed_slots_are_translated() {
        let n: u64 = kani::any();
        let a: [u64; 6] = kani::any();
        let (base, size, k) = (SLOT_BASE, WINDOW, 3u64);
        if let Rule::Pass(rules) = rule(n)
            && let Some(out) = translate(rules, a, |s| window_slot(base, size, k, s))
        {
            for i in 0..6 {
                match rules[i] {
                    Arg::Slot => assert!(out[i] > base + k * size && out[i] < base + (k + 1) * size),
                    Arg::Zero => assert_eq!(out[i], 0),
                    Arg::Value => assert_eq!(out[i], a[i]),
                }
            }
        }
    }

    /// A pointer range the host accepts is wholly inside the memory.
    #[kani::proof]
    fn accepted_pointers_are_inside() {
        let (addr, len, size): (u64, u64, u64) = (kani::any(), kani::any(), kani::any());
        if let Some(off) = in_memory(addr, len, size) {
            assert!(off <= size && len <= size - off);
            assert_eq!(off, addr & 0xffff_ffff);
        }
    }

    /// The words copied between IPC buffers are inside them.
    #[kani::proof]
    fn copied_words_fit() {
        let r = extra_words(kani::any());
        assert!(r.start == 4 && r.end >= 4 && r.end <= MAX_WORDS as usize);
    }
}
