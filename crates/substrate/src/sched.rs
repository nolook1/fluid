// SPDX-License-Identifier: MPL-2.0
//! Threads and the scheduler mechanism (spec §7.3): strict priority,
//! preempted by the timer. Inside a priority the ready thread with the
//! earliest passport deadline runs first (`substrate_core::passport`);
//! threads without one run round-robin after them.
//!
//! The substrate has one kernel stack per CPU and never blocks inside the
//! kernel: entering saves the user registers into the current thread's
//! control block, the request is handled, and leaving loads the registers
//! of whichever thread should run next (or the idle loop).

use crate::arch::FpuState;
use crate::cpu::{self, Frame};
use crate::object::{self, AddressSpace, ObjRef, Tcb, ThreadState};
use crate::sync::SpinLock;
use substrate_core::cap::ObjType;

pub const PRIORITIES: usize = 32;

struct Queues {
    head: [u64; PRIORITIES],
    tail: [u64; PRIORITIES],
    current: u64,
}

static Q: SpinLock<Queues> = SpinLock::new(Queues { head: [0; PRIORITIES], tail: [0; PRIORITIES], current: 0 });

fn tcb<'a>(t: u64) -> &'a mut Tcb {
    // SAFETY: callers pass live threads; the substrate is single-threaded
    // with interrupts masked, and no caller holds two references to the same
    // thread across these calls.
    unsafe { object::get::<Tcb>(t) }
}

/// The running thread, or 0 when idle.
pub fn current() -> u64 {
    Q.lock().current
}

fn enqueue(t: u64) {
    let mut q = Q.lock();
    let p = tcb(t).prio as usize;
    tcb(t).next = 0;
    tcb(t).prev = q.tail[p];
    if q.tail[p] != 0 {
        tcb(q.tail[p]).next = t;
    } else {
        q.head[p] = t;
    }
    q.tail[p] = t;
}

fn dequeue(t: u64) {
    let mut q = Q.lock();
    let p = tcb(t).prio as usize;
    let (prev, next) = (tcb(t).prev, tcb(t).next);
    if prev != 0 {
        tcb(prev).next = next;
    } else {
        q.head[p] = next;
    }
    if next != 0 {
        tcb(next).prev = prev;
    } else {
        q.tail[p] = prev;
    }
    tcb(t).next = 0;
    tcb(t).prev = 0;
}

/// Makes `t` runnable. A no-op if it already is.
pub fn make_ready(t: u64) {
    match tcb(t).state {
        ThreadState::Ready | ThreadState::Running => {}
        _ => {
            tcb(t).state = ThreadState::Ready;
            enqueue(t);
        }
    }
}

/// Takes `t` off the CPU or the ready queue and puts it in `state`.
pub fn block(t: u64, state: ThreadState) {
    match tcb(t).state {
        ThreadState::Ready => dequeue(t),
        ThreadState::Running => {
            let mut q = Q.lock();
            if q.current == t {
                q.current = 0;
            }
        }
        _ => {}
    }
    tcb(t).state = state;
}

/// Timer tick or `yield`: the running thread goes to the back of its queue.
pub fn preempt() {
    let t = current();
    if t != 0 {
        Q.lock().current = 0;
        tcb(t).state = ThreadState::Inactive; // so make_ready enqueues it
        make_ready(t);
    }
}

fn pick() -> u64 {
    let q = Q.lock();
    for p in (0..PRIORITIES).rev() {
        let mut t = q.head[p];
        if t == 0 {
            continue;
        }
        // Spent budgets last, then the earliest deadline; the first in
        // the queue among equals.
        let (mut best, mut n) = (t, tcb(t).next);
        while n != 0 {
            if substrate_core::passport::runs_before(&tcb(n).passport, &tcb(best).passport) {
                best = n;
            }
            n = tcb(n).next;
        }
        t = best;
        drop(q);
        dequeue(t);
        return t;
    }
    0
}

pub fn thread_space(t: u64) -> Option<u64> {
    tcb(t).space.live(ObjType::AddressSpace)
}

/// Copies the user frame into the running thread's control block.
pub fn save_current(frame: &Frame) {
    let t = current();
    if t != 0 {
        tcb(t).regs.copy_from(frame);
        charge(t);
        if crate::arch::pku() {
            tcb(t).pkru = u64::from(crate::arch::rdpkru());
        }
    }
}

/// Charges thread `t`'s time in user mode since it last entered it to
/// its passport's energy budget, in nanoseconds of CPU time.
fn charge(t: u64) {
    let since = core::mem::take(&mut tcb(t).ran_since);
    if since == 0 || tcb(t).passport.energy_budget == 0 {
        return;
    }
    let cycles = crate::arch::rdtsc().saturating_sub(since);
    let khz = crate::apic::tsc_khz().max(1);
    let ns = cycles / khz * 1_000_000 + cycles % khz * 1_000_000 / khz;
    substrate_core::passport::charge(&mut tcb(t).passport, ns);
}

// ------------------------------------------------------------ idle

const IDLE_STACK: usize = 4096;
#[repr(C, align(16))]
struct Stack<const N: usize>([u8; N]);
static mut IDLE: Stack<IDLE_STACK> = Stack([0; IDLE_STACK]);

fn idle_range() -> (u64, u64) {
    let b = (&raw const IDLE) as u64;
    (b, b + IDLE_STACK as u64)
}

extern "sysv64" fn idle_loop() -> ! {
    loop {
        crate::arch::wait_for_interrupt();
    }
}

/// True if the interrupted kernel context was the idle loop.
pub fn interrupted_idle(frame: &Frame) -> bool {
    let (lo, hi) = idle_range();
    frame.cs & 3 == 0 && frame.rsp > lo && frame.rsp <= hi
}

fn idle_frame(frame: &mut Frame) {
    *frame = Frame::zeroed();
    frame.rip = idle_loop as *const () as u64;
    frame.cs = cpu::KERNEL_CS as u64;
    frame.ss = cpu::KERNEL_DS as u64;
    frame.rsp = idle_range().1;
    frame.rflags = 0x202; // IF
}

/// Chooses what runs next and writes its state into `frame`.
pub fn exit_to(frame: &mut Frame, from_idle: bool) {
    loop {
        let mut t = current();
        if t == 0 {
            t = pick();
            if t == 0 {
                crate::timer::needed(false);
                if !from_idle {
                    idle_frame(frame);
                }
                return;
            }
            Q.lock().current = t;
            tcb(t).state = ThreadState::Running;
        }
        let Some(space) = thread_space(t) else {
            // Its address space is gone: the thread cannot run.
            block(t, ThreadState::Inactive);
            continue;
        };
        crate::timer::needed(true);
        tcb(t).ran_since = crate::arch::rdtsc();
        frame.copy_from(&tcb(t).regs);
        if crate::arch::pku() {
            crate::arch::wrpkru(tcb(t).pkru as u32);
        }
        // Never trust saved selectors or flags: always user mode, interrupts
        // on, IOPL 0, no trap flag.
        frame.cs = cpu::USER_CS as u64;
        frame.ss = cpu::USER_DS as u64;
        frame.rflags = (frame.rflags & 0xcd5) | 0x202;
        fpu_switch(t);
        let root = crate::vspace::root_of(space);
        if crate::arch::read_cr3() != root {
            // SAFETY: every address space shares the kernel half, so the
            // substrate keeps running after the switch.
            unsafe { crate::arch::write_cr3(root) };
        }
        return;
    }
}

/// Leaves the boot path for good and starts scheduling.
pub fn run() -> ! {
    let top = cpu::kernel_stack_top();
    let frame = (top - size_of::<Frame>() as u64) as *mut Frame;
    // SAFETY: the kernel entry stack is not in use yet (we are on the boot
    // stack); the frame fits below its top.
    let f = unsafe {
        frame.write(Frame::zeroed());
        &mut *frame
    };
    exit_to(f, false);
    // SAFETY: `frame` holds a complete, sanitised return frame.
    unsafe { cpu::return_to(frame) }
}

// ------------------------------------------------------------ lifetime

/// Binds a thread to its address space and capability table.
pub fn configure(t: u64, space: ObjRef, cspace: ObjRef, fault_ep: ObjRef, fault_badge: u64, prio: u8, fpu: bool) {
    unbind_space(t);
    fpu_reset(t);
    let th = tcb(t);
    th.fpu = fpu;
    th.space = space;
    th.cspace = cspace;
    th.fault_ep = fault_ep;
    th.fault_badge = fault_badge;
    th.prio = prio.min(PRIORITIES as u8 - 1);
    if let Some(s) = space.live(ObjType::AddressSpace) {
        // SAFETY: live address space.
        unsafe { object::get::<AddressSpace>(s).bound_threads += 1 };
    }
}

fn unbind_space(t: u64) {
    if let Some(s) = tcb(t).space.live(ObjType::AddressSpace) {
        // SAFETY: live address space.
        unsafe { object::get::<AddressSpace>(s).bound_threads -= 1 };
    }
    tcb(t).space = ObjRef::NONE;
}

pub fn destroy_thread(t: u64) {
    fpu_reset(t);
    crate::ipc::cancel(t);
    crate::ipc::unbind_thread(t);
    crate::ipc::abandon_reply(t);
    block(t, ThreadState::Inactive);
    unbind_space(t);
    // Unlink the embedded IPC-buffer capability from the derivation tree.
    if let Ok(c) = substrate_core::cap::delete(&mut object::Slots, object::ipc_buffer_slot(t)) {
        object::cap_removed(c);
    }
}

// ------------------------------------------------------------ x87 / SSE

/// The thread whose values are in the x87/SSE registers, or 0 when they
/// hold [`FpuState::CLEAN`]. CR0.TS is clear exactly when this is not 0.
static FPU_LOADED: SpinLock<u64> = SpinLock::new(0);

/// Before `t` runs: a thread with `fpu` gets its own registers back
/// (saving the previous owner's), and any other thread runs with clean
/// registers and TS set, so it can neither use nor (even speculatively,
/// as in LazyFP) read another thread's values. Eager, not lazy: the
/// cost is a save and a load when the owner changes, nothing when the
/// same thread keeps running.
fn fpu_switch(t: u64) {
    let mut loaded = FPU_LOADED.lock();
    if *loaded == t || *loaded == 0 && !tcb(t).fpu {
        return;
    }
    let to = if *loaded != 0 { Some(&mut tcb(*loaded).fpu_state) } else { None };
    if to.is_none() {
        crate::arch::fpu_allow();
    }
    if tcb(t).fpu {
        crate::arch::fpu_swap(to, &tcb(t).fpu_state);
        *loaded = t;
    } else if to.is_some() {
        crate::arch::fpu_swap(to, &FpuState::CLEAN);
        crate::arch::fpu_forbid();
        *loaded = 0;
    }
}

/// Gives `t` fresh x87/SSE state (a new start, a new configuration, or
/// its end); if its values are in the registers, they are cleared.
pub fn fpu_reset(t: u64) {
    tcb(t).fpu_state = FpuState::CLEAN;
    let mut loaded = FPU_LOADED.lock();
    if *loaded == t {
        crate::arch::fpu_swap(None, &FpuState::CLEAN);
        crate::arch::fpu_forbid();
        *loaded = 0;
    }
}
