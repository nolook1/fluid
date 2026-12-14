// SPDX-License-Identifier: MPL-2.0
//! init: the first user process.
//!
//! In Phase 1 init is the user-mode half of the test suite. It checks the
//! substrate interface from the outside, through system calls only, and
//! covers the roadmap's "done when": two processes exchange messages
//! through capabilities, and a process cannot touch memory it holds no
//! capability for.

#![no_std]
#![no_main]

mod sys;

use core::sync::atomic::{AtomicU64, Ordering};
use sys::{Error, init_slots as slots, kind, label, perm};

const R: u8 = 1;
const W: u8 = 2;
const X: u8 = 4;
const GRANT: u8 = 8;
const REVOKE: u8 = 16;
const ALL: u8 = 0x1f;

/// What the substrate told init at entry.
struct Boot {
    image_first: u64,
    text_pages: u64,
    code_base: u64,
    ro_pages: u64,
}

type Test = fn(&Boot, &mut Slots);

/// Hands out free capability slots in init's own table.
struct Slots(u64);

impl Slots {
    fn take(&mut self) -> u64 {
        self.0 += 1;
        self.0 - 1
    }
}

/// Written by init only. The child process tries to read it and must fault.
static SECRET: AtomicU64 = AtomicU64::new(0x5ec2e7);

/// Shared with the second thread in init's own address space.
static SPIN_COUNTER: AtomicU64 = AtomicU64::new(0);

const CHILD_STACK: u64 = 0x7000_0000;
const SCRATCH: u64 = 0x1000_0000;
const CHILD_ENDPOINT: u64 = 1; // slot in the child's own table

#[unsafe(no_mangle)]
#[unsafe(link_section = ".text.entry")]
extern "sysv64" fn _start(image_first: u64, text_pages: u64, code_base: u64, ro_pages: u64, free_slot: u64) -> ! {
    let boot = Boot { image_first, text_pages, code_base, ro_pages };
    let mut s = Slots(free_slot);
    println!("init: running in user mode, {text_pages} code pages at {code_base:#x}");
    let tests: &[(&str, Test)] = &[
        ("bad_capabilities_are_refused", bad_capabilities_are_refused),
        ("notification_signal_and_wait", notification_signal_and_wait),
        ("map_rules", map_rules),
        ("two_processes_talk_through_capabilities", two_processes_talk_through_capabilities),
        ("shared_memory_ring_with_doorbell", shared_memory_ring_with_doorbell),
        ("timer_preempts_threads", timer_preempts_threads),
        ("untrusted_code_needs_its_own_space", untrusted_code_needs_its_own_space),
        ("revoke_memory_reclaims_everything", revoke_memory_reclaims_everything),
    ];
    for (name, test) in tests {
        sys::print("utest: ");
        sys::print(name);
        sys::print(" ... ");
        test(&boot, &mut s);
        sys::print("ok\n");
    }
    println!("utest: all {} user tests passed", tests.len());
    println!("ktest: all tests passed");
    sys::debug_exit(0);
    // Without the QEMU exit device, just stay alive.
    loop {
        sys::yield_now();
    }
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
    sys::retype(slots::MEMORY, kind::ADDRESS_SPACE, 16, table, sp).unwrap();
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

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    println!("\nPANIC in init: {info}");
    sys::debug_exit(1);
    loop {
        sys::yield_now();
    }
}
