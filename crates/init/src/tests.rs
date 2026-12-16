// SPDX-License-Identifier: MPL-2.0
//! The user-mode half of the substrate test suite (`cargo xtask test`). It
//! checks the substrate interface from the outside, through system calls
//! only, and covers the Phase 1 "done when": two processes exchange
//! messages through capabilities, and a process cannot touch memory it
//! holds no capability for.

use crate::{Boot, Slots};
use core::sync::atomic::{AtomicU64, Ordering};
use rt::println;
use rt::sys::{self, Error, init_slots as slots, kind, label, perm};

const R: u8 = 1;
const W: u8 = 2;
const X: u8 = 4;
const GRANT: u8 = 8;
const REVOKE: u8 = 16;
const ALL: u8 = 0x1f;

type Test = fn(&Boot, &mut Slots);

/// Written by init only. The child process tries to read it and must fault.
static SECRET: AtomicU64 = AtomicU64::new(0x5ec2e7);

/// Shared with the second thread in init's own address space.
static SPIN_COUNTER: AtomicU64 = AtomicU64::new(0);

const CHILD_STACK: u64 = 0x7000_0000;
const SCRATCH: u64 = 0x1000_0000;
const CHILD_ENDPOINT: u64 = 1; // slot in the child's own table

pub fn run(boot: &Boot, s: &mut Slots) {
    let tests: &[(&str, Test)] = &[
        ("bad_capabilities_are_refused", bad_capabilities_are_refused),
        ("notification_signal_and_wait", notification_signal_and_wait),
        ("map_rules", map_rules),
        ("page_bits_report_use", page_bits_report_use),
        ("two_processes_talk_through_capabilities", two_processes_talk_through_capabilities),
        ("shared_memory_ring_with_doorbell", shared_memory_ring_with_doorbell),
        ("timer_preempts_threads", timer_preempts_threads),
        ("untrusted_code_needs_its_own_space", untrusted_code_needs_its_own_space),
        ("revoke_memory_reclaims_everything", revoke_memory_reclaims_everything),
        ("earliest_deadline_runs_first", earliest_deadline_runs_first),
        ("replies_carry_no_capabilities", replies_carry_no_capabilities),
    ];
    for (name, test) in tests {
        sys::print("utest: ");
        sys::print(name);
        sys::print(" ... ");
        test(boot, s);
        sys::print("ok\n");
    }
    println!("utest: all {} user tests passed", tests.len());
}

fn bad_capabilities_are_refused(_: &Boot, s: &mut Slots) {
    // Empty slot, slot 0, out-of-range slot, wrong object kind.
    assert_eq!(sys::call(s.0 + 5, 0, [0; 4]), Err(Error::InvalidCap));
    assert_eq!(sys::call(0, 0, [0; 4]), Err(Error::InvalidCap));
    assert_eq!(sys::call(100_000, 0, [0; 4]), Err(Error::InvalidCap));
    assert_eq!(sys::call(slots::MEMORY, 0, [0; 4]), Err(Error::InvalidCap));
    // Rights only shrink: a read-only copy of an endpoint cannot send.
    let ep = s.take();
    sys::retype(slots::MEMORY, kind::ENDPOINT, 1, slots::SELF_CAP_TABLE, ep).unwrap();
    let ro = s.take();
    sys::derive(ep, slots::SELF_CAP_TABLE, ro, R, 0).unwrap();
    assert_eq!(sys::send(ro, 0, [0; 4]), Err(Error::InsufficientRights));
    assert_eq!(sys::derive(ro, slots::SELF_CAP_TABLE, s.0, R | W, 0), Err(Error::InsufficientRights));
    // Memory cannot be copied, and occupied slots cannot be overwritten.
    assert_eq!(sys::derive(slots::MEMORY, slots::SELF_CAP_TABLE, s.0, ALL, 0), Err(Error::InvalidArgument));
    assert_eq!(sys::retype(slots::MEMORY, kind::ENDPOINT, 1, slots::SELF_CAP_TABLE, ep), Err(Error::SlotOccupied));
    sys::delete(ro).unwrap();
    assert_eq!(sys::identify(ro), Err(Error::InvalidCap));
}

fn notification_signal_and_wait(_: &Boot, s: &mut Slots) {
    let n = s.take();
    sys::retype(slots::MEMORY, kind::NOTIFICATION, 1, slots::SELF_CAP_TABLE, n).unwrap();
    let b = s.take();
    sys::derive(n, slots::SELF_CAP_TABLE, b, W, 0b100).unwrap();
    sys::signal(b).unwrap();
    sys::signal(n).unwrap(); // unbadged signals bit 0
    assert_eq!(sys::wait(n), Ok(0b101));
}

fn map_rules(_: &Boot, s: &mut Slots) {
    let f = s.take();
    sys::retype(slots::MEMORY, kind::FRAME, 1, slots::SELF_CAP_TABLE, f).unwrap();
    let space = slots::SELF_SPACE;
    assert_eq!(sys::map(space, f, SCRATCH, perm::READ | perm::WRITE | perm::EXECUTE), Err(Error::WouldViolateWX));
    assert_eq!(sys::map(space, f, 0xffff_8000_0000_0000, perm::READ), Err(Error::InvalidArgument));
    assert_eq!(sys::map(space, f, SCRATCH + 1, perm::READ), Err(Error::InvalidArgument));
    sys::map(space, f, SCRATCH, perm::READ | perm::WRITE).unwrap();
    assert_eq!(sys::map(space, f, SCRATCH + 0x1000, perm::READ), Err(Error::AlreadyMapped));
    let p = SCRATCH as *mut u64;
    // SAFETY: just mapped read-write at SCRATCH.
    unsafe {
        assert_eq!(p.read_volatile(), 0, "new frames are zeroed");
        p.write_volatile(0xfeed);
        assert_eq!(p.read_volatile(), 0xfeed);
    }
    // A read-only copy cannot be mapped writable.
    let ro = s.take();
    sys::derive(f, slots::SELF_CAP_TABLE, ro, R, 0).unwrap();
    assert_eq!(sys::map(space, ro, SCRATCH + 0x1000, perm::READ | perm::WRITE), Err(Error::InsufficientRights));
    // The copy maps the same frame elsewhere.
    sys::map(space, ro, SCRATCH + 0x1000, perm::READ).unwrap();
    // SAFETY: mapped read-only to the same frame.
    assert_eq!(unsafe { ((SCRATCH + 0x1000) as *const u64).read_volatile() }, 0xfeed);
    // Deleting the copy removes its mapping (I4); unmap the original too.
    sys::delete(ro).unwrap();
    sys::unmap(f).unwrap();
    assert_eq!(sys::unmap(f), Err(Error::NotMapped));
}

/// `page_bits` (Phase 7): the accessed and dirty bits of a mapping, read
/// through the frame capability, with the accessed bit cleared each time.
fn page_bits_report_use(_: &Boot, s: &mut Slots) {
    let (a, b) = (s.take(), s.take());
    for f in [a, b] {
        sys::retype(slots::MEMORY, kind::FRAME, 1, slots::SELF_CAP_TABLE, f).unwrap();
    }
    assert_eq!(sys::page_bits(a, 2), Ok((0, 0)), "unmapped frames read as unused");
    sys::map(slots::SELF_SPACE, a, SCRATCH, perm::READ | perm::WRITE).unwrap();
    sys::map(slots::SELF_SPACE, b, SCRATCH + 0x1000, perm::READ | perm::WRITE).unwrap();
    assert_eq!(sys::page_bits(a, 2), Ok((0, 0)), "new mappings are unused");
    // SAFETY: both frames are mapped read-write just above.
    unsafe {
        (SCRATCH as *const u64).read_volatile();
        ((SCRATCH + 0x1000) as *mut u64).write_volatile(1);
    }
    assert_eq!(sys::page_bits(a, 2), Ok((0b11, 0b10)));
    assert_eq!(sys::page_bits(a, 2), Ok((0, 0b10)), "accessed bits are cleared, dirty ones stay");
    // SAFETY: as above. The cleared bit must come back: the stale
    // translation was flushed.
    unsafe { (SCRATCH as *const u64).read_volatile() };
    assert_eq!(sys::page_bits(a, 1), Ok((1, 0)));
    assert_eq!(sys::page_bits(a, 0), Err(Error::InvalidArgument));
    assert_eq!(sys::page_bits(a, 65), Err(Error::InvalidArgument));
    assert_eq!(sys::page_bits(slots::MEMORY, 1), Err(Error::InvalidCap));
    sys::delete(a).unwrap();
    sys::delete(b).unwrap();
}

/// Runs in a separate address space with one capability: a send-only,
/// badged copy of init's endpoint in its slot 1.
extern "sysv64" fn child_main(secret_addr: u64) -> ! {
    // 1. A call through the one capability it holds.
    let reply = sys::call(CHILD_ENDPOINT, 1, [1, 2, 3, 4]);
    let ok = matches!(reply, Ok(m) if m.label == 2 && m.words[0] == 10);
    // 2. A capability it was never given.
    let denied = sys::call(2, 0, [0; 4]) == Err(Error::InvalidCap);
    let _ = sys::call(CHILD_ENDPOINT, 3, [ok as u64, denied as u64, 0, 0]);
    // 3. Memory it has no capability for: this faults, and init gets the fault.
    // SAFETY: deliberately invalid; the substrate turns it into a fault message.
    let v = unsafe { (secret_addr as *const u64).read_volatile() };
    let _ = sys::call(CHILD_ENDPOINT, 99, [v, 0, 0, 0]); // never reached
    loop {
        sys::yield_now();
    }
}

fn two_processes_talk_through_capabilities(b: &Boot, s: &mut Slots) {
    let table = slots::SELF_CAP_TABLE;
    let ep = s.take();
    sys::retype(slots::MEMORY, kind::ENDPOINT, 1, table, ep).unwrap();
    let c = make_child(b, s);
    // Its only capability: send-only, badge 42.
    sys::derive(ep, c.table, CHILD_ENDPOINT, W, 42).unwrap();
    // Faults come to us with badge 99.
    let fault_ep = s.take();
    sys::derive(ep, table, fault_ep, W, 99).unwrap();
    let secret = &SECRET as *const AtomicU64 as u64;
    start_child(&c, child_main, secret, fault_ep);

    // 1. The child's call arrives with the badge we gave it.
    let m = sys::recv(ep).unwrap();
    assert_eq!((m.badge, m.label, m.words), (42, 1, [1, 2, 3, 4]));
    // 2. Reply and wait for its report.
    let m = sys::reply_recv(ep, 2, [m.words.iter().sum(), 0, 0, 0]).unwrap();
    assert_eq!((m.badge, m.label), (42, 3));
    assert_eq!(m.words[0], 1, "child did not get our reply");
    assert_eq!(m.words[1], 1, "child could use a capability it does not hold");
    // 3. Its read of our memory faulted and came to us.
    let m = sys::reply_recv(ep, 0, [0; 4]).unwrap();
    assert_eq!(m.badge, 99, "fault must use the fault badge");
    assert_eq!(m.label, label::FAULT | 14, "expected a page fault");
    assert_eq!(m.words[0], secret, "fault address");
    assert_ne!(SECRET.load(Ordering::Relaxed), 0);

    // Revoking the endpoint removes the child's copy and our fault copy.
    sys::revoke(ep).unwrap();
    assert_eq!(sys::identify(fault_ep), Err(Error::InvalidCap));
    // Deleting the last capability to the thread destroys it.
    sys::delete(c.thread).unwrap();
}

/// A child process: its own capability table, address space, thread and
/// stack, sharing init's code read+execute.
struct Child {
    table: u64,
    space: u64,
    thread: u64,
}

fn make_child(b: &Boot, s: &mut Slots) -> Child {
    let table = slots::SELF_CAP_TABLE;
    let (ct, sp, th, stack) = (s.take(), s.take(), s.take(), s.take());
    sys::retype(slots::MEMORY, kind::CAP_TABLE, 1, table, ct).unwrap();
    // A page table per 512 pages of init's code and read-only data
    // mapped below (0.2.0: the app images and fonts made it larger than
    // 16 pages hold), and room for the stack and the tests' own mappings.
    let image_tables = (b.text_pages + b.ro_pages).div_ceil(512);
    sys::retype(slots::MEMORY, kind::ADDRESS_SPACE, 16 + image_tables, table, sp).unwrap();
    sys::retype(slots::MEMORY, kind::THREAD, 1, table, th).unwrap();
    sys::retype(slots::MEMORY, kind::FRAME, 1, table, stack).unwrap();
    for i in 0..b.text_pages + b.ro_pages {
        let copy = s.take();
        sys::derive(b.image_first + i, table, copy, R | X, 0).unwrap();
        sys::map(sp, copy, b.code_base + i * 0x1000, perm::READ | perm::EXECUTE).unwrap();
    }
    sys::map(sp, stack, CHILD_STACK, perm::READ | perm::WRITE).unwrap();
    Child { table: ct, space: sp, thread: th }
}

fn start_child(c: &Child, entry: extern "sysv64" fn(u64) -> !, arg: u64, fault_ep: u64) {
    sys::thread_configure(c.thread, c.space, c.table, fault_ep, 10).unwrap();
    sys::thread_start(c.thread, entry as *const () as u64, CHILD_STACK + 0x1000 - 8, arg).unwrap();
}

const RING: u64 = 0x2000_0000;
const RING_ITEMS: u64 = 64;

/// Producer: fills a ring in shared memory, then rings the doorbell.
extern "sysv64" fn producer(_: u64) -> ! {
    let ring = RING as *mut u64;
    for i in 0..RING_ITEMS {
        // SAFETY: the shared frame is mapped read-write at RING.
        unsafe { ring.add(1 + i as usize).write_volatile(i * i) };
    }
    // SAFETY: as above; the count is published last.
    unsafe { ring.write_volatile(RING_ITEMS) };
    let _ = sys::signal(1);
    loop {
        sys::yield_now();
    }
}

fn shared_memory_ring_with_doorbell(b: &Boot, s: &mut Slots) {
    // The roadmap's second IPC form: frames mapped into both processes plus
    // a notification as the doorbell. No copying through the substrate.
    let (frame, copy, bell) = (s.take(), s.take(), s.take());
    sys::retype(slots::MEMORY, kind::FRAME, 1, slots::SELF_CAP_TABLE, frame).unwrap();
    sys::derive(frame, slots::SELF_CAP_TABLE, copy, R | W, 0).unwrap();
    sys::retype(slots::MEMORY, kind::NOTIFICATION, 1, slots::SELF_CAP_TABLE, bell).unwrap();
    sys::map(slots::SELF_SPACE, frame, RING, perm::READ).unwrap(); // consumer side: read-only
    let c = make_child(b, s);
    sys::map(c.space, copy, RING, perm::READ | perm::WRITE).unwrap();
    sys::derive(bell, c.table, 1, W, 1).unwrap(); // signal-only
    start_child(&c, producer, 0, 0);
    assert_eq!(sys::wait(bell), Ok(1));
    let ring = RING as *const u64;
    // SAFETY: mapped read-only at RING.
    unsafe {
        assert_eq!(ring.read_volatile(), RING_ITEMS);
        for i in 0..RING_ITEMS {
            assert_eq!(ring.add(1 + i as usize).read_volatile(), i * i);
        }
    }
    sys::delete(c.thread).unwrap();
    sys::unmap(frame).unwrap();
}

extern "sysv64" fn spinner(_: u64) -> ! {
    loop {
        SPIN_COUNTER.fetch_add(1, Ordering::Relaxed);
    }
}

fn timer_preempts_threads(_: &Boot, s: &mut Slots) {
    // A second thread in our own address space, same priority, that never
    // yields. We never yield either: progress on both sides needs the timer.
    let (th, stack) = (s.take(), s.take());
    sys::retype(slots::MEMORY, kind::THREAD, 1, slots::SELF_CAP_TABLE, th).unwrap();
    sys::retype(slots::MEMORY, kind::FRAME, 1, slots::SELF_CAP_TABLE, stack).unwrap();
    sys::map(slots::SELF_SPACE, stack, CHILD_STACK, perm::READ | perm::WRITE).unwrap();
    sys::thread_configure(th, slots::SELF_SPACE, slots::SELF_CAP_TABLE, 0, 16).unwrap();
    sys::thread_start(th, spinner as *const () as u64, CHILD_STACK + 0x1000 - 8, 0).unwrap();
    // Neither side yields, so each change we see needs a timer preemption
    // from us to the spinner, and seeing it needs one back to us. Wait for
    // three changes.
    for _ in 0..3 {
        let seen = SPIN_COUNTER.load(Ordering::Relaxed);
        while SPIN_COUNTER.load(Ordering::Relaxed) == seen {
            core::hint::spin_loop();
        }
    }
    // Leave the spinner bound to this space for the next test, but stop it.
    sys::raw(sys::sys::THREAD_SUSPEND, [th, 0, 0, 0, 0, 0]);
    SPINNER.store(th, Ordering::Relaxed);
}

static SPINNER: AtomicU64 = AtomicU64::new(0);

fn untrusted_code_needs_its_own_space(_: &Boot, s: &mut Slots) {
    // Our space now has two threads bound, so it is shared: a frame we
    // made ourselves (not Trusted) may not become executable here (I7).
    let f = s.take();
    sys::retype(slots::MEMORY, kind::FRAME, 1, slots::SELF_CAP_TABLE, f).unwrap();
    assert_eq!(
        sys::map(slots::SELF_SPACE, f, SCRATCH + 0x8000, perm::READ | perm::EXECUTE),
        Err(Error::WouldViolateIsolation)
    );
    // In a fresh space with no threads it is allowed, and then a second
    // thread may not join that space.
    let (sp, t1, t2) = (s.take(), s.take(), s.take());
    sys::retype(slots::MEMORY, kind::ADDRESS_SPACE, 8, slots::SELF_CAP_TABLE, sp).unwrap();
    sys::retype(slots::MEMORY, kind::THREAD, 1, slots::SELF_CAP_TABLE, t1).unwrap();
    sys::retype(slots::MEMORY, kind::THREAD, 1, slots::SELF_CAP_TABLE, t2).unwrap();
    sys::thread_configure(t1, sp, slots::SELF_CAP_TABLE, 0, 1).unwrap();
    sys::map(sp, f, 0x40_0000, perm::READ | perm::EXECUTE).unwrap();
    assert_eq!(sys::thread_configure(t2, sp, slots::SELF_CAP_TABLE, 0, 1), Err(Error::WouldViolateIsolation));
    // Unmapping the untrusted code lifts the restriction.
    sys::unmap(f).unwrap();
    sys::thread_configure(t2, sp, slots::SELF_CAP_TABLE, 0, 1).unwrap();
    // Code vouched for with the CodeSigning capability may be mapped
    // executable in the shared space; vouching needs that capability and
    // a frame that is not writable.
    let (rx, trusted) = (s.take(), s.take());
    assert_eq!(sys::vouch(slots::CODE_SIGNING, f, slots::SELF_CAP_TABLE, trusted), Err(Error::InsufficientRights));
    sys::derive(f, slots::SELF_CAP_TABLE, rx, R | X, 0).unwrap();
    assert_eq!(sys::vouch(slots::MEMORY, rx, slots::SELF_CAP_TABLE, trusted), Err(Error::InvalidCap));
    sys::vouch(slots::CODE_SIGNING, rx, slots::SELF_CAP_TABLE, trusted).unwrap();
    assert_eq!(sys::map(sp, rx, 0x40_0000, perm::READ | perm::EXECUTE), Err(Error::WouldViolateIsolation));
    sys::map(sp, trusted, 0x40_0000, perm::READ | perm::EXECUTE).unwrap();
    let (_, rights, _) = sys::identify(trusted).unwrap();
    assert_eq!(rights, u64::from(R | X), "a trusted copy is read+execute only");
    sys::unmap(trusted).unwrap();
    // Grant and revoke rights exist too.
    let _ = (GRANT, REVOKE);
    sys::delete(SPINNER.load(Ordering::Relaxed)).unwrap();
}

fn revoke_memory_reclaims_everything(_: &Boot, s: &mut Slots) {
    // Split off 64 KiB of our memory, fill it, revoke it, fill it again.
    let m = s.take();
    sys::retype(slots::MEMORY, kind::MEMORY, 16, slots::SELF_CAP_TABLE, m).unwrap();
    let first = s.0;
    for _ in 0..16 {
        let e = s.take();
        sys::retype(m, kind::ENDPOINT, 1, slots::SELF_CAP_TABLE, e).unwrap();
    }
    assert_eq!(sys::retype(m, kind::ENDPOINT, 1, slots::SELF_CAP_TABLE, s.0), Err(Error::NotEnoughMemory));
    sys::revoke(m).unwrap();
    for i in 0..16 {
        assert_eq!(sys::identify(first + i), Err(Error::InvalidCap));
    }
    for i in 0..16 {
        sys::retype(m, kind::ENDPOINT, 1, slots::SELF_CAP_TABLE, first + i).unwrap();
    }
}

/// Order in which the deadline workers ran (worker ids, 1-based).
static RAN: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
static RAN_COUNT: AtomicU64 = AtomicU64::new(0);

/// Receives one message (which sets this thread's passport), then waits
/// to be released, records that it ran, and reports done.
extern "sysv64" fn deadline_worker(arg: u64) -> ! {
    let (id, ep, go, done) = (arg & 0xff, (arg >> 8) & 0xffff, (arg >> 24) & 0xffff, arg >> 40);
    sys::recv(ep).unwrap();
    sys::wait(go).unwrap();
    let n = RAN_COUNT.fetch_add(1, Ordering::AcqRel);
    RAN[n as usize].store(id, Ordering::Release);
    sys::signal(done).unwrap();
    loop {
        sys::wait(go).ok();
    }
}

fn earliest_deadline_runs_first(_: &Boot, s: &mut Slots) {
    // Two workers at one priority, below ours. Worker 1 gets a request
    // without a deadline, worker 2 one with a deadline. Both are then made
    // ready, worker 1 first: round-robin would run it first, but the
    // scheduler must pick worker 2, whose current passport has a deadline.
    let me = slots::SELF_CAP_TABLE;
    let done = s.take();
    sys::retype(slots::MEMORY, kind::NOTIFICATION, 1, me, done).unwrap();
    let mut workers = [(0u64, 0u64, 0u64); 2];
    for (i, w) in workers.iter_mut().enumerate() {
        let (th, stack, ep, go) = (s.take(), s.take(), s.take(), s.take());
        sys::retype(slots::MEMORY, kind::THREAD, 1, me, th).unwrap();
        sys::retype(slots::MEMORY, kind::FRAME, 1, me, stack).unwrap();
        sys::retype(slots::MEMORY, kind::ENDPOINT, 1, me, ep).unwrap();
        sys::retype(slots::MEMORY, kind::NOTIFICATION, 1, me, go).unwrap();
        let top = CHILD_STACK + 0x10000 * (i as u64 + 1);
        sys::map(slots::SELF_SPACE, stack, top - 0x1000, perm::READ | perm::WRITE).unwrap();
        sys::thread_configure(th, slots::SELF_SPACE, me, 0, 15).unwrap();
        let arg = (i as u64 + 1) | ep << 8 | go << 24 | done << 40;
        sys::thread_start(th, deadline_worker as *const () as u64, top - 8, arg).unwrap();
        *w = (th, ep, go);
    }
    // `send` returns once the worker has received.
    sys::send(workers[0].1, 1, [0; 4]).unwrap();
    rt::ipc::set_passport(rt::abi::Passport { deadline_ns: 1_000_000, ..Default::default() });
    sys::send(workers[1].1, 1, [0; 4]).unwrap();
    rt::ipc::set_passport(rt::abi::Passport::default());
    sys::signal(workers[0].2).unwrap();
    sys::signal(workers[1].2).unwrap();
    while RAN_COUNT.load(Ordering::Acquire) < 2 {
        sys::wait(done).unwrap();
    }
    let order = [RAN[0].load(Ordering::Acquire), RAN[1].load(Ordering::Acquire)];
    assert_eq!(order, [2, 1], "the worker with a deadline must run first");
    for (th, _, _) in workers {
        sys::delete(th).unwrap();
    }
}

/// The child of `replies_carry_no_capabilities`: offers slot 5 for a
/// capability, calls, and reports what the reply brought.
extern "sysv64" fn reply_child(_: u64) -> ! {
    rt::ipc::buffer().recv_slots = [5, 0, 0, 0];
    let (rax, out) = sys::raw(sys::sys::CALL, [CHILD_ENDPOINT, rt::abi::info(1, 0, 0), 0, 0, 0, 0]);
    let caps = rt::abi::info_caps(out[1]);
    let empty = sys::identify(5).is_err();
    let _ = sys::call(CHILD_ENDPOINT, 2, [rax, caps, u64::from(empty), 0]);
    loop {
        sys::yield_now();
    }
}

/// 0.1.1: a reply never carries a capability, whatever the server puts
/// in it, so a cell's own calls cannot leave capabilities in its table
/// that a rollback would not know about. Only requests carry them, into
/// the slots a server loop offers (which it drops after a rollback).
fn replies_carry_no_capabilities(b: &Boot, s: &mut Slots) {
    let table = slots::SELF_CAP_TABLE;
    let (ep, frame, ipc) = (s.take(), s.take(), s.take());
    sys::retype(slots::MEMORY, kind::ENDPOINT, 1, table, ep).unwrap();
    sys::retype(slots::MEMORY, kind::FRAME, 1, table, frame).unwrap();
    let c = make_child(b, s);
    sys::derive(ep, c.table, CHILD_ENDPOINT, W | GRANT, 7).unwrap();
    sys::retype(slots::MEMORY, kind::FRAME, 1, table, ipc).unwrap();
    sys::map(c.space, ipc, rt::abi::INIT_IPC_BUFFER, perm::READ | perm::WRITE).unwrap();
    sys::set_ipc_buffer(c.thread, ipc).unwrap();
    start_child(&c, reply_child, 0, 0);
    let m = sys::recv(ep).unwrap();
    assert_eq!((m.badge, m.label), (7, 1));
    // Reply with a frame capability attached.
    rt::ipc::buffer().send_caps[0] = frame;
    let (rax, out) = sys::raw(sys::sys::REPLY_RECV, [ep, rt::abi::info(9, 0, 1), 0, 0, 0, 0]);
    assert_eq!(rax, 0);
    assert_eq!(out[0], 7);
    assert_eq!((out[2], out[3], out[4]), (0, 0, 1), "the reply arrived, carried no capability, and slot 5 is empty");
    sys::delete(c.thread).unwrap();
}
