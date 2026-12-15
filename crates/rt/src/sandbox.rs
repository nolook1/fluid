// SPDX-License-Identifier: MPL-2.0
//! The sandbox rung: how the supervisor hands IR cells to the sandbox
//! host (`crates/cells/src/bin/sandbox.rs`).
//!
//! The host is one address space holding several IR cells ("instances").
//! The supervisor compiles each cell's IR, maps the code read+execute
//! (vouched for, spec I7), maps the cell's linear memory, writes one
//! [`Instance`] record per cell, and starts one host thread per cell.
//! Instance `k`'s capabilities live in a window of the host's table:
//! the cell's slot `s` (in the usual `rt::cell` layout) is host slot
//! `slot(k, s)`. The cell reaches the substrate only through the host,
//! which translates slots and addresses (see `rt::sys::raw`).
//!
//! Recovery is per cell. When a cell traps, the host tells the
//! supervisor ([`CRASHED`]), which stops the cell's thread, fails the
//! request it was serving, copies the cell's memory and globals back
//! from their shadows (its last checkpoint, or its initial state), and
//! starts the thread again at the host's entry with [`RESUME`] (re-enter
//! the server loop) or [`START`] (run `_start` again). The other cells
//! in the sandbox keep running.

/// Most IR cells in one sandbox.
pub const MAX_INSTANCES: u64 = 8;
/// Capability slots per instance: the whole `rt::cell` layout, heap
/// frames included.
pub use sandbox_core::{SLOT_BASE, WINDOW};
/// Most heap pages of an IR cell in the sandbox: its slot window holds
/// copies of them.
pub const IR_HEAP_MAX: u64 = 64;
const _: () = assert!(WINDOW == crate::cell::HEAP_FRAMES + IR_HEAP_MAX);
/// The host's own capability table (to move capabilities between
/// windows for direct calls).
pub const HOST_TABLE: u64 = 17;
/// Host slots of the frames behind each instance's attach window,
/// [`ATTACH_PAGES`] per instance.
pub const ATTACH_SLOTS: u64 = 64;
/// Pages at the end of each instance's memory where frames it receives
/// are mapped (`rt::cell::map_attached`).
pub const ATTACH_PAGES: u64 = 16;

/// Where the supervisor puts instance `k`'s record, code, memory, stack
/// and IPC buffer in the host's address space.
pub const fn info(k: u64) -> u64 {
    0x0000_5000_0000_0000 + k * 0x10_0000
}
pub const fn code(k: u64) -> u64 {
    0x0000_5100_0000_0000 + k * 0x1_0000_0000
}
pub const fn memory(k: u64) -> u64 {
    0x0000_6000_0000_0000 + k * 0x2_0000_0000
}
pub const STACK_PAGES: u64 = 32;
pub const fn stack_top(k: u64) -> u64 {
    0x0000_7000_0000_0000 - k * 0x100_0000
}
pub const fn ipc_buffer(k: u64) -> u64 {
    substrate_core::abi::INIT_IPC_BUFFER + k * 4096
}

/// How the host thread of instance `k` starts: the argument of the
/// host's entry point is `k | mode << 8`.
pub const START: u64 = 0;
pub const RESUME: u64 = 1;
pub const fn entry_arg(k: u64, mode: u64) -> u64 {
    k | mode << 8
}

/// Badge of the fault endpoint of instance `k`'s thread in the sandbox
/// cell `host_id`, so the supervisor knows which cell a fault is in.
pub const fn fault_badge(host_id: u64, k: u64) -> u64 {
    host_id | (k + 1) << 8
}

/// Host to supervisor: instance `words[0]` trapped; `words[1]` is 1 if
/// the caller is that instance's own thread (which then waits to be
/// restarted), 0 if it is another thread (which gets a reply);
/// `words[2]` is the trap code ([`trap`]). The rest says what it was
/// doing, for the bug report and for quarantine across clients: the
/// request it was serving (`words[3]` its operation, 0 if none,
/// `words[4..8]` its arguments, `words[8]` its hash as
/// `rt::idl::request_hash` makes it), `words[9]` the requests it had
/// finished, and, if it panicked, the message (`words[10]` bytes, from
/// `words[11]` on, at most [`PANIC_MAX`]).
pub const CRASHED: u64 = 0xc7_a54e;
/// Test builds only (the host's `host-fault` feature): a system call
/// that makes the host fault in its own code while it serves the cell
/// that made it. `a0` = 1: once; 2: also each time that cell's thread
/// starts again, so recovering the cell alone does not help and the
/// whole sandbox restarts.
pub const HOST_FAULT: u64 = 0xfa17;

/// Words of a [`CRASHED`] message before the panic message.
pub const CRASHED_WORDS: usize = 11;
/// Bytes of a panic message the host keeps for the bug report.
pub const PANIC_MAX: usize = 96;

/// Bits of `Instance::state`.
pub mod state {
    /// The cell trapped and waits for recovery: no direct calls into it.
    pub const BROKEN: u64 = 1;
    /// The cell's own thread is running a direct call in another cell
    /// (so the supervisor must not stop it now).
    pub const AWAY: u64 = 2;
    /// The supervisor is moving the cell to another rung, or has moved it
    /// away (`rt::placement`): no direct calls into it. Only the
    /// supervisor sets and clears this bit.
    pub const MOVING: u64 = 8;
}

/// The record is followed, on the next page boundary, by the cell's
/// globals and table (`Ctx::globals`), which are checkpointed with its
/// memory; the record itself is the host's and never rolled back.
pub const fn globals_offset() -> u64 {
    (core::mem::size_of::<Instance>() as u64).next_multiple_of(4096)
}

/// Host slot of instance `k`'s slot `s`, if `s` is in its window.
pub const fn slot(k: u64, s: u64) -> Option<u64> {
    sandbox_core::window_slot(SLOT_BASE, WINDOW, k, s)
}

/// What the compiled code sees of its instance. Must match
/// `cellir::x64::Ctx` field for field (`crates/cellir/tests/x64.rs`
/// checks it).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Ctx {
    pub mem_base: u64,
    pub mem_size: u64,
    pub globals: u64,
    pub table: u64,
    pub host: u64,
    pub saved_rsp: u64,
    pub result: u64,
    pub depth: u64,
    pub stack_limit: u64,
    pub mem_max_pages: u64,
    pub fused_op: u64,
    pub aux: u64,
    pub fused_in: u64,
}

/// Imports the host provides, by number; `Instance::imports` maps the
/// module's import index to one of these.
pub mod import {
    pub const SYSCALL: u8 = 1;
    pub const RDTSC: u8 = 2;
    pub const ABORT: u8 = 3;
    /// `fluid_fused` when the compiler did not fuse the call: "not fused".
    pub const FUSED: u8 = 4;
    /// Intrinsics the compiler emits inline; the host never sees them.
    pub const NONE_HOST: u8 = 5;
    pub const MAX: usize = 8;
}

/// Trap codes the compiled code returns. Must match
/// `cellir::x64::code` (checked in `crates/cellir/tests/x64.rs`).
pub mod trap {
    pub const NAMES: [&str; 11] = [
        "none",
        "unreachable",
        "out-of-bounds memory access",
        "division by zero",
        "overflow",
        "bad indirect call",
        "signature mismatch",
        "stack exhausted",
        "host",
        "blocked by its memory key",
        "memory fault",
    ];
    pub const HOST: u32 = 8;
    /// A protection key stopped an access (the memory-key rung); the
    /// supervisor makes the code take its trap exit with this code.
    pub const MEMORY_KEY: u32 = 9;
    /// Any other fault in the cell's compiled code (an access to an
    /// unmapped address, which only a compiler bug makes): the supervisor
    /// sends the code to its trap exit with this code (0.1.1; it used to
    /// restart the whole sandbox).
    pub const FAULT: u32 = 10;
}

/// Padding that puts the host's fields of [`Instance`] on its second page.
pub const CTX_PAD: usize = 4096 - size_of::<Ctx>();

/// The memory-key rung (Phase 8). With protection keys on the CPU, each
/// instance's memory, record and globals get key [`memory_key`], and each
/// host thread's stack key [`stack_key`]. While compiled code runs, the
/// thread's PKRU allows only its own memory key, those of cells fused into
/// it, and the stack key of the thread it runs on; the host (key 0) and
/// every other cell are out of reach, whatever the compiled code computes.
/// Keys 1..=15 cover [`KEYED`] instances.
pub const KEYED: u64 = 7;
pub const fn memory_key(k: u64) -> u64 {
    if k < KEYED { k + 1 } else { 0 }
}
pub const fn stack_key(k: u64) -> u64 {
    if k < KEYED { k + 1 + KEYED } else { 0 }
}

/// PKRU allowing only the keys in the mask `keys` (bit `n` = key `n`).
pub const fn pkru_only(keys: u32) -> u32 {
    let mut v = 0;
    let mut key = 0;
    while key < 16 {
        if keys & 1 << key == 0 {
            v |= 3 << (2 * key); // access and write disabled
        }
        key += 1;
    }
    v
}

/// Whether the substrate turned protection keys on (CPUID leaf 7, ECX
/// bit 4, OSPKE).
#[cfg(target_arch = "x86_64")]
pub fn keys_on() -> bool {
    use core::arch::x86_64::__cpuid_count;
    __cpuid_count(0, 0).eax >= 7 && __cpuid_count(7, 0).ecx & 1 << 4 != 0
}

/// No instance (in `Instance::routes`).
pub const NONE: u8 = 0xff;

/// One IR cell in the sandbox. The supervisor fills it in; the host owns
/// it afterwards. The context is alone on the record's first page, which
/// carries the cell's memory key: the compiled code writes its context.
/// Everything after it, which the host trusts, is on pages with key 0,
/// out of the compiled code's reach on the memory-key rung.
#[repr(C)]
pub struct Instance {
    pub ctx: Ctx,
    pub _pad: [u8; CTX_PAD],
    /// This instance's number in the sandbox.
    pub index: u64,
    /// Where its code is mapped.
    pub code: u64,
    /// The cell's name, NUL-padded.
    pub name: [u8; 16],
    /// The cell's badge (its supervisor id).
    pub id: u64,
    /// Offsets in the code of `_start`, `fluid_dispatch`, `fluid_resume`
    /// and `fluid_resume_sp` (0: none). The entry trampoline is at
    /// offset 0.
    pub start: u64,
    pub dispatch: u64,
    pub resume: u64,
    pub resume_sp: u64,
    /// Host import number of each of the module's imports.
    pub imports: [u8; import::MAX],
    /// For each service in the cell's `uses=` list: the instance in this
    /// sandbox that provides it (calls to it become direct calls), or
    /// [`NONE`].
    pub routes: [u8; crate::cell::MAX_USES as usize],
    /// Where the attach window starts in the cell's memory.
    pub attach_base: u64,
    // The host's state.
    /// Pages of the attach window in use (bit mask), and the host slot of
    /// the frame mapped in each.
    pub attach_used: u64,
    pub attached: [u64; ATTACH_PAGES as usize],
    /// [`state`] bits.
    pub state: core::sync::atomic::AtomicU64,
    /// Held by the thread running this instance's code.
    pub lock: core::sync::atomic::AtomicU64,
    /// Direct calls into this instance in progress; while there are any,
    /// its blocking system calls keep the lock.
    pub nested: u64,
    /// The cell's IPC buffer (an address in its memory), as last seen.
    pub ipc: u64,
    /// The cell's server loop is running (it reported ready), so the host
    /// may call its `fluid_dispatch`.
    pub serving: u64,
    /// The cell's own thread is inside a request: it has received one and
    /// not yet gone back to wait for the next. Direct calls into the cell
    /// then go through its endpoint instead, so they wait for that
    /// request to finish: two requests never interleave in one cell, and
    /// a checkpoint never holds half of one (the mixed-state bug).
    /// 1 for a control request (ATTACH, MIGRATE), 2 for a real one: only
    /// a real one counts towards `finished`.
    pub in_request: u64,
    /// Direct calls turned away for that reason.
    pub deferred_calls: u64,
    /// Direct calls this cell made, and the cycles the host spent on them
    /// outside the server's handler (the rung's own crossing cost).
    pub direct_calls: u64,
    pub direct_cycles: u64,
    /// Cycles spent in the servers' handlers for those calls.
    pub served_cycles: u64,
    /// Cycles the last direct call spent in the server's handler.
    pub handler_cycles: u64,
    /// Members fused into this one ([`NONE`] for none): if this cell's
    /// code traps, their contexts are reset too (a trap inside a fused
    /// call leaves the callee's context set up for the caller's stack).
    pub fused: [u8; 4],
    /// The request the cell's own thread is serving: its operation (0
    /// when none) and four argument words, for bug reports and
    /// quarantine ([`CRASHED`]).
    pub request: [u64; 5],
    /// Requests the cell has finished (on its own thread or in direct
    /// calls). The host's, so a rollback leaves it as it is.
    pub finished: u64,
    /// The message of the cell's last panic (`fluid_abort`), until it is
    /// reported.
    pub panic_len: u64,
    pub panic: [u8; PANIC_MAX],
}

impl Instance {
    pub fn name(&self) -> &str {
        let n = self.name.iter().position(|&b| b == 0).unwrap_or(self.name.len());
        core::str::from_utf8(&self.name[..n]).unwrap_or("?")
    }
}
