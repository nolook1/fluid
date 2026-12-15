// SPDX-License-Identifier: MPL-2.0
//! The sandbox host: the language-isolated rung of the isolation ladder.
//!
//! Several IR cells share this one address space. The supervisor compiled
//! each cell's IR, vouched for the code (spec I7) and mapped it here with
//! the cell's memory and an [`Instance`] record (layout in
//! `rt::sandbox`); it starts one host thread per cell, which runs the
//! cell's `_start`.
//!
//! An IR cell cannot reach anything outside its own memory except through
//! its imports, and this host is the only provider of them:
//!
//! * `fluid_syscall` makes a system call for the cell after checking it:
//!   addresses are translated into the cell's memory (bounds-checked) and
//!   the cell's IPC buffer is copied to and from the thread's real one.
//!   Capability slots are not translated: the call goes to the substrate
//!   as a windowed call (`abi::sys::windowed`), which resolves every slot
//!   it names, sends or receives into in the cell's window of the host's
//!   table, and refuses anything outside it with `InvalidCap`. Calls that
//!   would let the cell change the host (retype, derive, threads, address
//!   spaces) are refused. The host still translates slots itself where it
//!   acts across windows: direct calls, which move capabilities from the
//!   caller's window to the server's, and its attach-window bookkeeping.
//! * A call on an endpoint whose server is another IR cell in this
//!   sandbox does not go through the substrate at all: the host runs the
//!   server's request handler (`fluid_dispatch`, see `rt::idl`) directly,
//!   on the caller's thread. That is the rung's point: a crossing costs
//!   two host transitions instead of two context switches.
//! * `fluid_rdtsc` reads the clock; `fluid_abort` ends the cell.
//!
//! One thread runs a cell's code at a time: each instance has a lock,
//! released around blocking system calls (unless a direct call into the
//! cell is in progress, so a request is never interleaved with another).
//!
//! Recovery is per cell. A trap ends the cell's code (the compiled
//! code unwinds to its entry), and the host reports it to the supervisor
//! (`rt::sandbox::CRASHED`), which rolls that cell alone back and starts
//! its thread again; the other cells keep running. If the trap was in a
//! direct call, the caller's call fails with `NoReply`, as if the server
//! had crashed behind an endpoint, and its stub replays or fails the
//! request by the operation's IDL marking. Until it is recovered the cell
//! is marked broken, and calls to it go through its endpoint, where they
//! wait. A fault in the host's own code (a bug here) recovers the cells
//! the faulting thread was in the middle of (its own, and any whose lock
//! it held, which is why a lock holds its owner); only if that does not
//! clear the fault does the supervisor restart the whole sandbox (0.1.1).
//!
//! **Memory keys** (Phase 8). When the CPU has protection keys, each cell's
//! memory and context, and each host thread's stack, carry their own key
//! (`rt::sandbox::memory_key`, `stack_key`), and the host's own pages key
//! 0. The host switches PKRU around the cell's code: [`run`] allows only
//! the running cell's key, those of cells fused into it and the thread's
//! stack; the gate the code calls for an import opens every key and
//! restores the cell's set on return. A miscompiled access outside the
//! cell then faults instead of reaching the host or another cell, and
//! the supervisor stops that cell as if it had trapped. The host trusts
//! nothing on the cell's pages for addresses: a cell's memory bounds come
//! from the host's part of its record, which is on key 0.
//!
//! This is trusted code: it is in the sandbox's address space with every
//! cell, so its correctness is part of the rung's safety, like the IR
//! compiler's. Its decisions (which calls a cell may make, how slots and
//! pointers are confined, which words are copied) are pure functions in
//! `sandbox-core`, model-checked with Kani; what is left here acts on them.

#![no_std]
#![no_main]

use core::sync::atomic::{AtomicBool, Ordering};
use rt::abi::{self, IpcBuffer, MAX_CAPS, sys as nr};
use rt::cell;
use rt::sandbox::{self, ATTACH_PAGES, ATTACH_SLOTS, Ctx, HOST_TABLE, Instance, NONE, import, state, trap};
use rt::sys::{self, Error, perm};
use sandbox_core::{Rule, extra_words, in_memory, rule};

rt::manifest!(b"name=sandbox\n");

/// The compiled code's entry trampoline (`cellir::x64`).
type Entry = extern "sysv64" fn(*mut Ctx, *const u64, u64, u64) -> u32;
/// What compiled code calls for an import.
type HostFn = extern "sysv64" fn(*mut Ctx, u32, *const u64, u32) -> u32;

/// Stack the host keeps below the compiled code's limit for its own
/// frames (import handling, direct calls).
const RESERVE: u64 = 16 * 1024;
const GRANT: u64 = 8;
/// How often the host reports its share of direct calls.
const STATS_EVERY: u64 = 10_000;

/// Why the host stops a cell; reported as a host trap.
const BAD_POINTER: u64 = 1;
const ABORTED: u64 = 2;
const NOT_PROVIDED: u64 = 3;
/// A cell whose own thread was in a direct call when another thread
/// found it broken.
const BROKEN_WHILE_AWAY: u64 = 4;
/// A fused callee made a system call other than printing.
const FUSED_SYSCALL: u64 = 5;

/// Test builds only: instances whose thread faults in the host again
/// each time it starts (`sandbox::HOST_FAULT` with 2), one bit each.
#[cfg(feature = "host-fault")]
static STICKY: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Test builds only: a bug in the host's own code, while it serves
/// instance `k`: a store to an unmapped address.
#[cfg(feature = "host-fault")]
fn host_fault(k: u64, sticky: bool) {
    if sticky {
        STICKY.fetch_or(1 << k, Ordering::Relaxed);
    }
    rt::println!("sandbox: faulting in the host's own code (planted, for instance {k})");
    // SAFETY: none: this is the bug under test. Address 8 is unmapped.
    unsafe { (8 as *mut u64).write_volatile(0) };
}

/// Whether the memory-key rung is on (the CPU has protection keys).
static KEYS: AtomicBool = AtomicBool::new(false);

/// The PKRU the cell code running on each host thread uses, by thread;
/// the import gate restores it. Host memory (key 0), so no cell reaches it.
static mut CURRENT: [u32; sandbox::MAX_INSTANCES as usize] = [0; sandbox::MAX_INSTANCES as usize];

// Every `wrpkru` in the host is followed by a check of the value it
// wrote (ERIM's gates): compiled cell code holds no `wrpkru` of its own
// (`sandbox_core::scan`), so code whose control flow was hijacked can
// only jump to one of these, and the check stops it (`ud2`, a fault in
// the host) unless the value is one the gate is meant to write. Opening
// writes 0 and nothing else; closing must leave the host's key 0 shut.

/// Opens every key, for host code.
fn open_keys() {
    // SAFETY: only called with keys on (CR4.PKE); PKRU only limits data
    // accesses to user pages.
    unsafe {
        core::arch::asm!(
            "xor eax, eax",
            "xor ecx, ecx",
            "xor edx, edx",
            "wrpkru",
            "test eax, eax",
            "jz 2f",
            "ud2",
            "2:",
            out("eax") _, out("ecx") _, out("edx") _,
            options(nostack),
        )
    };
}

/// Sets the keys cell code runs with: `v` must shut key 0 (the host).
fn close_keys(v: u32) {
    // SAFETY: as above; the check after `wrpkru` faults on a value that
    // leaves the host open, whoever jumped there.
    unsafe {
        core::arch::asm!(
            "xor ecx, ecx",
            "xor edx, edx",
            "wrpkru",
            "mov ecx, eax",
            "and ecx, 3",
            "cmp ecx, 3",
            "je 2f",
            "ud2",
            "2:",
            inout("eax") v => _, out("ecx") _, out("edx") _,
            options(nostack),
        )
    };
}

/// The keys instance `p`'s code may use on thread `t`: its own, those of
/// cells fused into it (one recovery unit, so no boundary between them)
/// and the stack it runs on.
fn allowed(p: *mut Instance, t: u64) -> u32 {
    // SAFETY: the host's part of the record (key 0); `index` and `fused`
    // never change.
    let (k, fused) = unsafe { ((*p).index, (*p).fused) };
    let mut keys = 1 << sandbox::memory_key(k) | 1 << sandbox::stack_key(t);
    for j in fused.into_iter().filter(|&j| j != NONE) {
        keys |= 1 << sandbox::memory_key(u64::from(j));
    }
    sandbox::pkru_only(keys)
}

// The import gate for the memory-key rung: open every key (eax = ecx =
// edx = 0), run the host's import handler, then restore the PKRU the
// handler returns in the high half of rax (the running cell's), and
// return its status. Each `wrpkru` is checked as in `open_keys` and
// `close_keys`. The arguments in rdx and rcx survive the wrpkru in
// r9 and r8; rbx is pushed only to keep the stack aligned.
core::arch::global_asm!(
    ".global fluid_bridge_gate",
    "fluid_bridge_gate:",
    "    push rbx",
    "    mov r8, rcx",
    "    mov r9, rdx",
    "    xor eax, eax",
    "    xor ecx, ecx",
    "    xor edx, edx",
    "    wrpkru",
    "    test eax, eax",
    "    jnz 9f",
    "    mov rdx, r9",
    "    mov rcx, r8",
    "    call {inner}",
    "    mov r8, rax",
    "    shr rax, 32",
    "    xor ecx, ecx",
    "    xor edx, edx",
    "    wrpkru",
    "    mov ecx, eax",
    "    and ecx, 3",
    "    cmp ecx, 3",
    "    jne 9f",
    "    mov eax, r8d",
    "    pop rbx",
    "    ret",
    "9:  ud2",
    inner = sym bridge_keyed,
);

unsafe extern "sysv64" {
    fn fluid_bridge_gate(ctx: *mut Ctx, imp: u32, args: *const u64, n: u32) -> u32;
}

/// [`bridge`] behind the gate: the status, and above it the PKRU to go
/// back to.
extern "sysv64" fn bridge_keyed(ctx: *mut Ctx, imp: u32, args: *const u64, n: u32) -> u64 {
    let status = bridge(ctx, imp, args, n);
    // SAFETY: host memory; this thread's entry, set by `run`.
    let current = &raw const CURRENT;
    let back = unsafe { (*current)[thread_index() as usize] };
    u64::from(status) | u64::from(back) << 32
}

/// Instance `p`'s memory: its base and size, from the host's part of its
/// record (never from its context, which its code can write).
fn memory(p: *mut Instance) -> (u64, u64) {
    // SAFETY: the host's part of the record; these never change.
    unsafe { (sandbox::memory((*p).index), (*p).attach_base + ATTACH_PAGES * 4096) }
}

/// Map permissions for a page of instance `k`'s memory.
fn keyed(k: u64, perms: u64) -> u64 {
    if KEYS.load(Ordering::Relaxed) { perms | perm::key(sandbox::memory_key(k)) } else { perms }
}

fn instance(k: u64) -> *mut Instance {
    sandbox::info(k) as *mut Instance
}

#[unsafe(no_mangle)]
#[unsafe(link_section = ".text.entry")]
extern "sysv64" fn _start(arg: u64) -> ! {
    let (k, mode) = (arg & 0xff, arg >> 8);
    let p = instance(k);
    // Taken first: after a crash in a direct call, the caller may still
    // hold it while the supervisor restarts this thread.
    lock(p);
    // SAFETY: the supervisor mapped this instance's record read-write for
    // the life of the sandbox, and this thread holds its lock.
    let i = unsafe { &mut *p };
    KEYS.store(sandbox::keys_on(), Ordering::Relaxed);
    // What compiled code calls for its imports.
    let host =
        if KEYS.load(Ordering::Relaxed) { fluid_bridge_gate as *const () as usize } else { bridge as HostFn as usize };
    i.ctx.host = host as u64;
    i.ctx.stack_limit = sandbox::stack_top(k) - sandbox::STACK_PAGES * 4096 + RESERVE;
    (i.ctx.saved_rsp, i.ctx.depth, i.ctx.result, i.ctx.fused_in) = (0, 0, 0, 0);
    i.nested = 0;
    if mode == sandbox::START {
        fresh(i);
    }
    if !WINDOWS_CHECKED.swap(true, Ordering::Relaxed) {
        check_windows(k);
    }
    #[cfg(feature = "host-fault")]
    if STICKY.load(Ordering::Relaxed) & 1 << k != 0 {
        host_fault(k, true);
    }
    // Recovered, but a move the supervisor started still holds.
    i.state.fetch_and(state::MOVING, Ordering::AcqRel);
    let status = match mode {
        sandbox::RESUME if i.resume != 0 && i.resume_sp != 0 => {
            rt::println!("sandbox: {} resumes its server loop", i.name());
            // The loop's stack starts where it first did: the frames below
            // belong to what the rollback abandoned.
            match run(p, i.resume_sp, &[]) {
                0 if i.ctx.result != 0 && i.ctx.result < memory(p).1 => {
                    // SAFETY: global 0 (the stack pointer) is the first u64
                    // of the globals, which the supervisor mapped for this
                    // instance after its record; this thread holds its lock.
                    let globals = sandbox::info(k) + sandbox::globals_offset();
                    unsafe { (globals as *mut u64).write(i.ctx.result) };
                    run(p, i.resume, &[])
                }
                0 => run(p, i.start, &[]),
                status => status,
            }
        }
        _ => run(p, i.start, &[]),
    };
    crashed(p, status)
}

static WINDOWS_CHECKED: AtomicBool = AtomicBool::new(false);

/// Checks, once, that the substrate confines windowed system calls: a
/// slot inside cell `k`'s window resolves to that window's capability,
/// slots outside it and windows the thread does not have are refused,
/// and a windowed call cannot change the windows.
fn check_windows(k: u64) {
    let identify = |n: u64, s: u64| sys::raw(n, [s, 0, 0, 0, 0, 0]);
    let own = sandbox::slot(k, cell::SUPERVISOR).map(|h| identify(nr::IDENTIFY, h));
    let inside = identify(nr::windowed(nr::IDENTIFY, k), cell::SUPERVISOR);
    let refused = |r: (u64, [u64; 6]), e: Error| r.0 == e as u64;
    let ok = own.is_some_and(|o| o.0 == 0 && inside.0 == 0 && o.1[..3] == inside.1[..3])
        && refused(identify(nr::windowed(nr::IDENTIFY, k), 0), Error::InvalidCap)
        && refused(identify(nr::windowed(nr::IDENTIFY, k), sandbox::WINDOW), Error::InvalidCap)
        && refused(identify(nr::windowed(nr::IDENTIFY, sandbox::MAX_INSTANCES), 1), Error::InvalidSyscall)
        && refused(sys::raw(nr::windowed(nr::THREAD_WINDOW, k), [0; 6]), Error::InvalidSyscall);
    if ok {
        rt::println!("sandbox: the substrate keeps each cell's slots inside its own window (checked)");
    } else {
        rt::println!("sandbox: the substrate does NOT confine windowed calls");
    }
}

/// Starting (or restarting) a cell from scratch: its attach window gets
/// its placeholder frames back, and capabilities it received are dropped.
fn fresh(i: &mut Instance) {
    let k = i.index;
    for n in 0..ATTACH_PAGES {
        let v = sandbox::memory(k) + i.attach_base + n * 4096;
        let placeholder = ATTACH_SLOTS + k * ATTACH_PAGES + n;
        let attached = core::mem::take(&mut i.attached[n as usize]);
        if attached != 0 {
            let _ = sys::unmap(attached);
        }
        let _ = sys::unmap(placeholder);
        if sys::map(cell::SELF_SPACE, placeholder, v, keyed(k, perm::READ | perm::WRITE)).is_err() {
            rt::println!("sandbox: {}: cannot map its attach window", i.name());
            sys::abort();
        }
    }
    for s in cell::FIRST_FREE..cell::HEAP_FRAMES {
        if let Some(h) = sandbox::slot(k, s) {
            let _ = sys::delete(h);
        }
    }
    (i.attach_used, i.serving, i.ipc, i.in_request) = (0, 0, 0, 0);
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    rt::println!("\npanic in the sandbox host: {info}");
    sys::abort()
}

/// Runs the compiled function at offset `off` of the instance's code.
/// With memory keys, only the keys [`allowed`] are open while it runs.
fn run(p: *mut Instance, off: u64, args: &[u64]) -> u32 {
    let t = thread_index() as usize;
    let keys = KEYS.load(Ordering::Relaxed);
    let pkru = if keys { allowed(p, t as u64) } else { 0 };
    // SAFETY: the code at `code` was compiled for this instance by the
    // supervisor, with the entry trampoline at offset 0; the context
    // points at the instance's memory, globals and table. `CURRENT` is
    // this thread's entry (host memory).
    unsafe {
        let code = (*p).code;
        let entry: Entry = core::mem::transmute(code as *const ());
        let ctx = &raw mut (*p).ctx;
        let current = &raw mut CURRENT;
        let outer = (*current)[t];
        (*current)[t] = pkru;
        if keys {
            close_keys(pkru);
        }
        let status = entry(ctx, args.as_ptr(), args.len() as u64, code + off);
        if keys {
            open_keys();
        }
        (*current)[t] = outer;
        status
    }
}

/// Says why the cell's code stopped (`why`: its `ctx.result` then).
fn report(p: *mut Instance, status: u32, why: u64) {
    // SAFETY: read-only use of the record; `name` never changes.
    let i = unsafe { &*p };
    let what = trap::NAMES.get(status as usize).copied().unwrap_or("?");
    if status == trap::HOST {
        let why = match why {
            BAD_POINTER => "passed a pointer outside its memory",
            ABORTED => "aborted",
            BROKEN_WHILE_AWAY => "crashed while its own thread was in a direct call",
            FUSED_SYSCALL => "a cell fused into it made a system call, which fused cells may not",
            _ => "called an import the host does not provide",
        };
        rt::println!("sandbox: cell {} {why}", i.name());
    } else if status == 0 {
        rt::println!("sandbox: cell {} returned from its entry point", i.name());
    } else {
        rt::println!("sandbox: cell {} trapped: {what}", i.name());
    }
}

/// The cell's code stopped on its own thread: mark it broken, let go of
/// it, and ask the supervisor to recover it. The supervisor restarts this
/// thread at `_start`, so this does not return.
fn crashed(p: *mut Instance, status: u32) -> ! {
    // SAFETY: this thread holds the lock.
    report(p, status, unsafe { (*p).ctx.result });
    // SAFETY: this thread holds the lock; the state is atomic.
    let k = unsafe {
        (*p).state.fetch_or(state::BROKEN, Ordering::AcqRel);
        (*p).index
    };
    // SAFETY: this thread still holds the lock (taken back below).
    // The request it was in is over (it failed); it was not finished.
    let request = unsafe {
        (*p).in_request = 0;
        core::mem::take(&mut (*p).request)
    };
    unlock(p);
    tell_crashed(p, k, true, status, request);
    // The supervisor gave up on the cell (too many restarts).
    loop {
        sys::yield_now();
    }
}

/// Takes instance `p`'s lock. The lock holds the taking thread's index
/// plus one, so that after a fault in the host's own code the supervisor
/// knows which cells that thread was in the middle of.
/// Tells the supervisor that instance `k` (record `p`) trapped while
/// serving `request` (operation 0: none known), with its panic message if
/// it had one (see `sandbox::CRASHED`). `own`: on its own thread, which
/// the supervisor then restarts.
fn tell_crashed(p: *mut Instance, k: u64, own: bool, status: u32, request: [u64; 5]) {
    let mut w = [0u64; sandbox::CRASHED_WORDS + sandbox::PANIC_MAX / 8];
    w[0] = k;
    w[1] = u64::from(own);
    w[2] = u64::from(status);
    w[3..8].copy_from_slice(&request);
    if request[0] != 0 {
        w[8] = rt::idl::request_hash(request[0], [request[1], request[2], request[3], request[4]]);
    }
    // SAFETY: the record's host part; the cell's code is not running (it
    // trapped), and only this thread reports it.
    let i = unsafe { &mut *p };
    w[9] = i.finished;
    let len = core::mem::take(&mut i.panic_len).min(sandbox::PANIC_MAX as u64) as usize;
    w[10] = len as u64;
    for (n, b) in i.panic[..len].iter().enumerate() {
        w[sandbox::CRASHED_WORDS + n / 8] |= u64::from(*b) << (8 * (n % 8));
    }
    // Words past the fourth go through this thread's IPC buffer (the
    // host's threads each have their own, not `rt::ipc`'s).
    let real = sandbox::ipc_buffer(thread_index()) as *mut IpcBuffer;
    // SAFETY: this thread's IPC buffer, used by no one else.
    unsafe { (&mut (*real).words)[4..w.len()].copy_from_slice(&w[4..]) };
    let info = abi::info(sandbox::CRASHED, w.len() as u64, 0);
    let _ = sys::raw(nr::CALL, [cell::SUPERVISOR, info, w[0], w[1], w[2], w[3]]);
}

fn lock(p: *mut Instance) {
    // SAFETY: the record lives as long as the sandbox; the lock is atomic.
    let l = unsafe { &(*p).lock };
    let me = thread_index() + 1;
    while l.compare_exchange(0, me, Ordering::Acquire, Ordering::Relaxed).is_err() {
        sys::yield_now();
    }
}

fn unlock(p: *mut Instance) {
    // SAFETY: as in `lock`.
    unsafe { (*p).lock.store(0, Ordering::Release) };
}

/// Before a blocking call: lets other threads run this cell, unless a
/// direct call into it is in progress. Returns whether it did.
fn release(p: *mut Instance) -> bool {
    // SAFETY: this thread holds the lock, so it may read `nested`.
    let top = unsafe { (*p).nested } == 0;
    if top {
        unlock(p);
    }
    top
}

/// Index of the thread running this code, from where its stack is.
fn thread_index() -> u64 {
    let here = 0u8;
    (sandbox::stack_top(0) - (&raw const here as u64)) / (sandbox::stack_top(0) - sandbox::stack_top(1))
}

extern "sysv64" fn bridge(ctx: *mut Ctx, imp: u32, args: *const u64, n: u32) -> u32 {
    // The context is the first field of the instance record.
    let p = ctx as *mut Instance;
    // SAFETY: the compiled code passes its argument array and count.
    let args = unsafe { core::slice::from_raw_parts(args, n as usize) };
    // SAFETY: this thread holds the instance's lock.
    let which = unsafe { (*p).imports.get(imp as usize).copied().unwrap_or(0) };
    // SAFETY: as above.
    let fused_in = unsafe { (*p).ctx.fused_in };
    let r = match which {
        // A fused callee runs on its caller's thread, which holds neither
        // its lock nor its IPC buffer: it may print, nothing more.
        import::SYSCALL if fused_in != 0 && args.first() != Some(&nr::DEBUG_PRINT) => Err(FUSED_SYSCALL),
        import::SYSCALL if args.len() == 9 => {
            let t0 = sys::rdtsc();
            // SAFETY: this thread holds the instance's lock.
            unsafe { (*p).handler_cycles = u64::MAX };
            let r = syscall(p, args);
            // SAFETY: as above (re-taken if the call blocked).
            let i = unsafe { &mut *p };
            if i.handler_cycles != u64::MAX {
                // A direct call: account for the host's share of it.
                i.direct_calls += 1;
                i.direct_cycles += (sys::rdtsc() - t0).saturating_sub(i.handler_cycles);
                i.served_cycles += i.handler_cycles;
                if i.direct_calls % STATS_EVERY == 0 {
                    rt::println!(
                        "sandbox: {}: {} direct calls, {} cycles each in the host, {} in the server's code",
                        i.name(),
                        i.direct_calls,
                        i.direct_cycles / i.direct_calls,
                        i.served_cycles / i.direct_calls
                    );
                }
            }
            r
        }
        import::RDTSC => Ok(sys::rdtsc()),
        import::ABORT => {
            // A panic: keep its message for the bug report. A bad pointer
            // only loses the message.
            let len = args.get(1).copied().unwrap_or(0).min(sandbox::PANIC_MAX as u64);
            let at = args.first().map(|&a| native(p, a, len));
            // SAFETY: this thread holds the instance's lock; `at` is `len`
            // bytes inside the cell's memory (checked).
            unsafe {
                (*p).panic_len = 0;
                if let Some(Ok(at)) = at {
                    let msg = core::slice::from_raw_parts(at as *const u8, len as usize);
                    (&mut (*p).panic)[..len as usize].copy_from_slice(msg);
                    (*p).panic_len = len;
                }
            }
            Err(ABORTED)
        }
        import::FUSED => {
            // Not fused: status 0, and the stub sends a message instead.
            // SAFETY: this thread holds the instance's lock.
            unsafe { (*p).ctx.aux = 0 };
            Ok(0)
        }
        _ => Err(NOT_PROVIDED),
    };
    // SAFETY: as above.
    unsafe {
        match r {
            Ok(v) => {
                (*p).ctx.result = v;
                0
            }
            Err(why) => {
                (*p).ctx.result = why;
                // The trap unwinds the caller's request: it reports it.
                // `fused_in` is on the callee's page, so only an
                // instance's context is believed.
                let k = fused_in.wrapping_sub(sandbox::info(0)) / (sandbox::info(1) - sandbox::info(0));
                if fused_in != 0 && k < sandbox::MAX_INSTANCES && fused_in == sandbox::info(k) {
                    (*(fused_in as *mut Ctx)).result = why;
                }
                trap::HOST
            }
        }
    }
}

/// Whether a request with this operation counts for quarantine (as in
/// `rt::idl`'s server loop): not an attach, which every client sends
/// alike, nor the supervisor's move.
/// `in_request` while the cell serves a control request (ATTACH,
/// MIGRATE), which does not count as progress for quarantine.
const CONTROL: u64 = 1;
/// `in_request` while the cell serves a real request.
const REQUEST: u64 = 2;

fn quarantinable(label: u64) -> bool {
    label != rt::idl::ATTACH && label != rt::placement::MIGRATE
}

/// The native address of `len` bytes at `addr` in the instance's memory.
fn native(p: *mut Instance, addr: u64, len: u64) -> Result<u64, u64> {
    let (base, size) = memory(p);
    in_memory(addr, len, size).map(|off| base + off).ok_or(BAD_POINTER)
}

/// `fluid_syscall(nr, a0..a5, out, ipc)`: returns `rax`, or why the cell
/// must stop.
fn syscall(p: *mut Instance, args: &[u64]) -> Result<u64, u64> {
    #[cfg(feature = "host-fault")]
    if args[0] == sandbox::HOST_FAULT {
        // SAFETY: `index` never changes.
        host_fault(unsafe { (*p).index }, args[1] == 2);
    }
    let out = native(p, args[7], 48)? as *mut [u64; 6];
    let ipc = native(p, args[8], size_of::<IpcBuffer>() as u64)? as *mut IpcBuffer;
    // SAFETY: this thread holds the instance's lock.
    unsafe { (*p).ipc = args[8] & 0xffff_ffff };
    let a = [args[1], args[2], args[3], args[4], args[5], args[6]];
    let (rax, r) = match translate(p, args[0], a, ipc) {
        Ok(Some(x)) => x,
        Ok(None) => (Error::InvalidSyscall as u64, [0; 6]),
        Err(Fail::Refused(e)) => (e as u64, [0; 6]),
        Err(Fail::Stop(why)) => return Err(why),
    };
    // SAFETY: `out` is 48 bytes inside the instance's memory.
    unsafe { out.write_unaligned(r) };
    Ok(rax)
}

enum Fail {
    /// The call fails with this error, as the substrate would fail it.
    Refused(Error),
    /// The cell broke the rules (a bad pointer): it is stopped.
    Stop(u64),
}

impl From<Error> for Fail {
    fn from(e: Error) -> Fail {
        Fail::Refused(e)
    }
}

type Done = Result<Option<(u64, [u64; 6])>, Fail>;

/// Host slot of the cell's slot `s`.
fn slot(p: *mut Instance, s: u64) -> Result<u64, Fail> {
    // SAFETY: `index` never changes.
    let k = unsafe { (*p).index };
    sandbox::slot(k, s).ok_or(Fail::Refused(Error::InvalidCap))
}

/// System call `n` with the cell's slots: the substrate resolves them in
/// the cell's window of the host's table (`abi::sys::windowed`).
fn in_window(p: *mut Instance, n: u64) -> u64 {
    // SAFETY: `index` never changes.
    nr::windowed(n, unsafe { (*p).index })
}

fn translate(p: *mut Instance, n: u64, a: [u64; 6], ipc: *mut IpcBuffer) -> Done {
    match rule(n) {
        Rule::Pass(args) => {
            // Slots go through as the cell named them: the substrate
            // keeps them in its window.
            let a = sandbox_core::translate(args, a, Some).ok_or(Error::InvalidCap)?;
            Ok(Some(sys::raw(in_window(p, n), a)))
        }
        Rule::Print => {
            let len = a[1].min(4096);
            let at = native(p, a[0], len).map_err(Fail::Stop)?;
            Ok(Some(sys::raw(n, [at, len, 0, 0, 0, 0])))
        }
        Rule::Call => match direct(p, a, ipc)? {
            Some(r) => Ok(Some(r)),
            None => ipc_call(p, n, a, ipc),
        },
        Rule::Ipc => ipc_call(p, n, a, ipc),
        Rule::Wait => {
            let released = release(p);
            let r = sys::raw(in_window(p, n), [a[0], 0, 0, 0, 0, 0]);
            if released {
                lock(p);
            }
            Ok(Some(r))
        }
        Rule::Map => map_attached(p, a),
        Rule::Unmap => unmap_attached(p, slot(p, a[0])?),
        Rule::Delete => {
            // Its own capability; a frame mapped in the attach window is
            // unmapped first, so the window gets its placeholder back.
            let h = slot(p, a[0])?;
            let _ = unmap_attached(p, h);
            Ok(Some(sys::raw(in_window(p, n), [a[0], 0, 0, 0, 0, 0])))
        }
        Rule::Refuse => Ok(None),
    }
}

/// `map(SELF_SPACE, frame, 0, perms)`: maps a frame the cell received into
/// a free page of its attach window, and returns that page's address in
/// the cell's memory.
fn map_attached(p: *mut Instance, a: [u64; 6]) -> Done {
    if a[0] != cell::SELF_SPACE || a[2] != 0 || a[3] & !(perm::READ | perm::WRITE) != 0 {
        return Err(Fail::Refused(Error::InvalidArgument));
    }
    let frame = slot(p, a[1])?;
    // SAFETY: this thread holds the instance's lock.
    let i = unsafe { &mut *p };
    let n = (0..ATTACH_PAGES).find(|n| i.attach_used & 1 << n == 0).ok_or(Error::NotEnoughMemory)?;
    let placeholder = ATTACH_SLOTS + i.index * ATTACH_PAGES + n;
    let at = i.attach_base + n * 4096;
    let v = sandbox::memory(i.index) + at;
    sys::unmap(placeholder)?;
    if let Err(e) = sys::map(cell::SELF_SPACE, frame, v, keyed(i.index, a[3])) {
        let _ = sys::map(cell::SELF_SPACE, placeholder, v, keyed(i.index, perm::READ | perm::WRITE));
        return Err(e.into());
    }
    i.attach_used |= 1 << n;
    i.attached[n as usize] = frame;
    Ok(Some((Error::Ok as u64, [at, 0, 0, 0, 0, 0])))
}

/// `unmap(frame)` for a frame `map_attached` mapped (host slot `h`): its
/// page of the attach window gets its placeholder frame back.
fn unmap_attached(p: *mut Instance, h: u64) -> Done {
    // SAFETY: this thread holds the instance's lock.
    let i = unsafe { &mut *p };
    let n = (0..ATTACH_PAGES).find(|&n| i.attached[n as usize] == h).ok_or(Error::NotMapped)?;
    sys::unmap(h)?;
    let v = sandbox::memory(i.index) + i.attach_base + n * 4096;
    let placeholder = ATTACH_SLOTS + i.index * ATTACH_PAGES + n;
    if sys::map(cell::SELF_SPACE, placeholder, v, keyed(i.index, perm::READ | perm::WRITE)).is_err() {
        return Err(Fail::Stop(BAD_POINTER));
    }
    i.attached[n as usize] = 0;
    i.attach_used &= !(1 << n);
    Ok(Some((Error::Ok as u64, [0; 6])))
}

/// An IPC system call through the endpoint: the cell's IPC buffer is
/// copied to this thread's real one, with slots translated, and back.
fn ipc_call(p: *mut Instance, n: u64, a: [u64; 6], ipc: *mut IpcBuffer) -> Done {
    let real = sandbox::ipc_buffer(thread_index()) as *mut IpcBuffer;
    let (words, caps) = (abi::info_words(a[1]), abi::info_caps(a[1]) as usize);
    // SAFETY: `ipc` is inside the instance's memory (checked) and `real`
    // is this thread's IPC buffer; neither is used by anyone else now.
    let (cell_buf, real) = unsafe { (&mut *ipc, &mut *real) };
    if matches!(n, nr::CALL | nr::SEND | nr::REPLY_RECV) {
        let w = extra_words(words);
        real.words[w.clone()].copy_from_slice(&cell_buf.words[w]);
        // Slots as the cell named them: the substrate resolves them in
        // its window.
        real.send_caps[..caps.min(MAX_CAPS as usize)]
            .copy_from_slice(&cell_buf.send_caps[..caps.min(MAX_CAPS as usize)]);
        real.passport = cell_buf.passport;
    }
    real.recv_slots = cell_buf.recv_slots;
    if matches!(n, nr::RECV | nr::REPLY_RECV) && a[0] == cell::SERVE {
        // The cell's server loop waits for requests: from now on its
        // handler can be called directly. Not earlier (at its `READY`):
        // a direct call puts the capabilities it carries in the slots the
        // cell names for its next receive, which are set only now.
        // SAFETY: this thread holds the instance's lock.
        unsafe { (*p).serving = 1 };
    }
    let serve_loop = matches!(n, nr::RECV | nr::REPLY_RECV) && a[0] == cell::SERVE;
    if serve_loop {
        // Between requests: direct calls may come in now.
        // SAFETY: this thread holds the instance's lock.
        unsafe {
            // Only real requests count as progress for quarantine (not
            // ATTACH, which a client resends after every crash).
            if (*p).in_request == REQUEST {
                (*p).finished += 1;
            }
            (*p).in_request = 0;
            (*p).request = [0; 5];
        }
    }
    let released = release(p);
    let r = sys::raw(in_window(p, n), a);
    if released {
        lock(p);
    }
    if serve_loop && r.0 == Error::Ok as u64 {
        // A request arrived: until the loop comes back here, direct calls
        // into the cell queue on its endpoint. What it is goes into bug
        // reports and quarantine if the cell traps on it.
        let label = abi::info_label(r.1[1]);
        // SAFETY: as above.
        unsafe {
            (*p).in_request = CONTROL;
            if quarantinable(label) {
                (*p).in_request = REQUEST;
                (*p).request = [label, r.1[2], r.1[3], r.1[4], r.1[5]];
            }
        }
    }
    cell_buf.words[4..].copy_from_slice(&real.words[4..]);
    cell_buf.passport = real.passport;
    Ok(Some(r))
}

/// A call to an endpoint served by another IR cell in this sandbox runs
/// that cell's request handler on this thread. `None`: not such a call,
/// or the server is not ready; it then goes through the endpoint.
fn direct(p: *mut Instance, a: [u64; 6], ipc: *mut IpcBuffer) -> Result<Option<(u64, [u64; 6])>, Fail> {
    let use_index = a[0].wrapping_sub(cell::USES);
    // SAFETY: this thread holds the caller's lock.
    let (me, route) = unsafe { ((*p).index, (*p).routes.get(use_index as usize).copied().unwrap_or(NONE)) };
    if route == NONE || u64::from(route) == me {
        return Ok(None);
    }
    let q = instance(u64::from(route));
    let ep = slot(p, a[0])?;
    let (_, rights, badge) = sys::identify(ep)?;
    let (label, words, caps) = (abi::info_label(a[1]), abi::info_words(a[1]), abi::info_caps(a[1]) as usize);
    if caps > 0 && rights & GRANT == 0 {
        return Err(Fail::Refused(Error::InsufficientRights));
    }
    // While this thread runs the server's code, the caller's own state
    // says so: if the caller is found broken meanwhile, the supervisor
    // must leave this thread alone, and it stops the caller on return.
    // SAFETY: this thread holds the caller's lock.
    let own = unsafe { (*p).nested } == 0;
    if own {
        // SAFETY: as above; the state is atomic.
        unsafe { (*p).state.fetch_or(state::AWAY, Ordering::AcqRel) };
    }
    let released = release(p);
    lock(q);
    let reply = serve_directly(p, q, label, a, words, caps, badge, ipc);
    unlock(q);
    if released {
        lock(p);
    }
    if own {
        // SAFETY: as above.
        let was = unsafe { (*p).state.fetch_and(!state::AWAY, Ordering::AcqRel) };
        if was & state::BROKEN != 0 {
            return Err(Fail::Stop(BROKEN_WHILE_AWAY));
        }
    }
    reply
}

#[allow(clippy::too_many_arguments)]
fn serve_directly(
    p: *mut Instance,
    q: *mut Instance,
    label: u64,
    a: [u64; 6],
    words: u64,
    caps: usize,
    badge: u64,
    ipc: *mut IpcBuffer,
) -> Result<Option<(u64, [u64; 6])>, Fail> {
    // SAFETY: this thread holds the server's lock, so its record and
    // memory are ours until it is released; the caller's IPC buffer is
    // only read.
    let (qi, from) = unsafe { (&mut *q, &*ipc) };
    if qi.in_request != 0 {
        // Its own thread is halfway through a request (blocked in a call
        // it makes): this one waits on the endpoint until that is done.
        qi.deferred_calls += 1;
        return Ok(None);
    }
    if qi.serving == 0
        || qi.dispatch == 0
        || qi.ipc == 0
        || qi.state.load(Ordering::Acquire) & (state::BROKEN | state::MOVING) != 0
    {
        return Ok(None);
    }
    let to_ptr = native(q, qi.ipc, size_of::<IpcBuffer>() as u64).map_err(Fail::Stop)? as *mut IpcBuffer;
    // SAFETY: inside the server's memory, which only this thread uses now.
    let to = unsafe { &mut *to_ptr };
    let w = extra_words(words);
    to.words[w.clone()].copy_from_slice(&from.words[w]);
    to.passport = from.passport;
    for c in 0..caps.min(MAX_CAPS as usize) {
        let src = slot(p, from.send_caps[c])?;
        let dst = sandbox::slot(qi.index, to.recv_slots[c]).ok_or(Error::InvalidCap)?;
        let (_, rights, _) = sys::identify(src)?;
        sys::derive(src, HOST_TABLE, dst, rights as u8, 0)?;
    }
    // The server's own thread is blocked in a system call inside its
    // code; run the handler below that, on this thread's stack, and put
    // its context back afterwards.
    let saved = (qi.ctx.saved_rsp, qi.ctx.depth, qi.ctx.result, qi.ctx.stack_limit);
    // SAFETY: the caller's context is current on this thread.
    qi.ctx.stack_limit = unsafe { (*p).ctx.stack_limit };
    qi.nested += 1;
    let dispatch = qi.dispatch;
    let t0 = sys::rdtsc();
    let status = run(q, dispatch, &[label, a[2], a[3], a[4], a[5], a[1], badge]);
    let spent = sys::rdtsc() - t0;
    // SAFETY: as above; `run` has returned.
    let qi = unsafe { &mut *q };
    qi.nested -= 1;
    let result = qi.ctx.result;
    (qi.ctx.saved_rsp, qi.ctx.depth, qi.ctx.result, qi.ctx.stack_limit) = saved;
    if status != 0 {
        // The server crashed in the caller's request. Recover it unless
        // its own thread is busy in another cell (it then reports the
        // crash itself when it gets back), and fail this call.
        report(q, status, result);
        rt::println!("sandbox: the request was operation {label} ({}, {}, {}, {})", a[2], a[3], a[4], a[5]);
        let was = qi.state.fetch_or(state::BROKEN, Ordering::AcqRel);
        if was & state::AWAY == 0 {
            let request = if quarantinable(label) { [label, a[2], a[3], a[4], a[5]] } else { [0; 5] };
            tell_crashed(q, qi.index, false, status, request);
        }
        return Err(Fail::Refused(Error::NoReply));
    }
    if quarantinable(label) {
        qi.finished += 1;
    }
    if result != 0 {
        return Ok(None);
    }
    // SAFETY: the caller's record; its thread is this one.
    unsafe { (*p).handler_cycles = spent };
    // SAFETY: as above; the handler wrote its reply there.
    let (l, v) = unsafe { ((*to_ptr).words[0], (*to_ptr).words[1]) };
    Ok(Some((Error::Ok as u64, [0, abi::info(l, 1, 0), v, 0, 0, 0])))
}
