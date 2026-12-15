// SPDX-License-Identifier: MPL-2.0
//! Moves native-code cache entries between init and the file system
//! (Phase 10): a second thread in init, a client of the `fs` cell.
//!
//! The supervisor never calls a cell itself: the call waits until the
//! cell answers, and the cell may first need the supervisor (a commit, a
//! fault), which would deadlock. So this thread makes the calls, and
//! reports to the supervisor's endpoint when it is done, like any event.
//! It does not allocate (init's heap is single-threaded): the supervisor
//! hands it a buffer, and takes it back with the report.
//!
//! What it does: at boot, before the sandbox host starts, reads every
//! `code-*` file into the buffer (`LOAD`); after the host has compiled
//! its cells, writes the new entries (`STORE`), each as a staged write so
//! that a crash leaves either the old file or the whole new one.

use core::sync::atomic::{AtomicU64, Ordering};

use rt::idl;
use rt::sys::{self, init_slots as slots, kind, perm};

use crate::Slots;

pub const LOAD: u64 = 1;
pub const STORE: u64 = 2;
/// The watchdog's report: the load did not finish in time (0.1.1).
pub const TIMEOUT: u64 = 3;
/// How long the sandbox waits for the cache to load at boot, in
/// milliseconds (an estimate: four entries load in well under a second
/// under QEMU TCG; a disk that has not answered in three has failed).
pub const LOAD_TIMEOUT_MS: u64 = 3000;
/// Badge of this thread's reports on the supervisor's endpoint (no cell
/// has it: cells' badges are their index plus one, below 32).
pub const REPORT_BADGE: u64 = 0xfe;
/// Badge of this thread's calls to `fs`.
const FS_BADGE: u64 = 0xfd;

const IPC: u64 = 0x6003_0000;
const FRAME: u64 = 0x6004_0000;
const STACK: u64 = 0x6005_0000;
const STACK_PAGES: u64 = 4;
const WATCHDOG_IPC: u64 = 0x6009_0000;
const WATCHDOG_STACK: u64 = 0x600a_0000;
const PAGE: u64 = 4096;
const W: u8 = 2;
const GRANT: u8 = 8;
/// `Fs` operations (`interfaces::Fs`).
const LIST: u64 = 1;
const STAGE: u64 = 5;
const PUT: u64 = 6;
const COMMIT: u64 = 7;
const READ_AT: u64 = 8;
/// Layout of the shared frame (`interfaces::FS_NAME` and so on).
const FS_NAME: u64 = 0;
const FS_DATA: u64 = 256;
const FS_MAX_DATA: u64 = 4096 - FS_DATA;
/// Files in a FLUIDFS0 directory.
const ENTRIES: u64 = 64;

/// What the supervisor asked for, and where.
static OP: AtomicU64 = AtomicU64::new(0);
static BUF: AtomicU64 = AtomicU64::new(0);
static LEN: AtomicU64 = AtomicU64::new(0);
static FS: AtomicU64 = AtomicU64::new(0);
static REPORT: AtomicU64 = AtomicU64::new(0);
static FRAME_CAP: AtomicU64 = AtomicU64::new(0);

/// The time stamp the watchdog reports at (0: disarmed).
static DEADLINE: AtomicU64 = AtomicU64::new(0);

/// The thread's notification, which starts each job, and the
/// watchdog's.
pub struct DiskCache {
    note: u64,
    watchdog: u64,
    pub busy: bool,
}

/// Starts the thread: a client of `fs_ep` (unbadged, init's own), and a
/// reporter on `report_ep`.
pub fn spawn(fs_ep: u64, report_ep: u64, s: &mut Slots) -> Result<DiskCache, &'static str> {
    let me = slots::SELF_CAP_TABLE;
    let e = |_| "out of memory or slots";
    let (thread, ipc, note, frame, fs, report) = (s.take(), s.take(), s.take(), s.take(), s.take(), s.take());
    sys::retype(slots::MEMORY, kind::THREAD, 1, me, thread).map_err(e)?;
    sys::retype(slots::MEMORY, kind::NOTIFICATION, 1, me, note).map_err(e)?;
    sys::retype(slots::MEMORY, kind::FRAME, 1, me, ipc).map_err(e)?;
    sys::map(slots::SELF_SPACE, ipc, IPC, perm::READ | perm::WRITE).map_err(e)?;
    sys::retype(slots::MEMORY, kind::FRAME, 1, me, frame).map_err(e)?;
    sys::map(slots::SELF_SPACE, frame, FRAME, perm::READ | perm::WRITE).map_err(e)?;
    for i in 0..STACK_PAGES {
        let f = s.take();
        sys::retype(slots::MEMORY, kind::FRAME, 1, me, f).map_err(e)?;
        sys::map(slots::SELF_SPACE, f, STACK + i * PAGE, perm::READ | perm::WRITE).map_err(e)?;
    }
    // Test builds only: the cache thread's file system is an endpoint
    // nobody serves, so the load never finishes (the timeout test).
    #[cfg(feature = "stall-cache-load")]
    let fs_ep = {
        let dead = s.take();
        sys::retype(slots::MEMORY, kind::ENDPOINT, 1, me, dead).map_err(e)?;
        let _ = fs_ep;
        dead
    };
    sys::derive(fs_ep, me, fs, W | GRANT, FS_BADGE).map_err(e)?;
    sys::derive(report_ep, me, report, W, REPORT_BADGE).map_err(e)?;
    FS.store(fs, Ordering::Relaxed);
    REPORT.store(report, Ordering::Relaxed);
    FRAME_CAP.store(frame, Ordering::Relaxed);
    sys::thread_configure(thread, slots::SELF_SPACE, me, 0, crate::supervisor::CELL_PRIORITY).map_err(e)?;
    sys::set_ipc_buffer(thread, ipc).map_err(e)?;
    sys::thread_start(thread, helper as *const () as u64, STACK + STACK_PAGES * PAGE - 8, note).map_err(e)?;
    // The watchdog: a third thread, which only runs while a deadline is
    // armed. The substrate has no timed wait, so it yields until the
    // deadline passes; at the cells' priority it takes a turn between
    // theirs, so it fires even if `fs` spins instead of blocking.
    let (wthread, wipc, wnote, wstack) = (s.take(), s.take(), s.take(), s.take());
    sys::retype(slots::MEMORY, kind::THREAD, 1, me, wthread).map_err(e)?;
    sys::retype(slots::MEMORY, kind::NOTIFICATION, 1, me, wnote).map_err(e)?;
    sys::retype(slots::MEMORY, kind::FRAME, 1, me, wipc).map_err(e)?;
    sys::map(slots::SELF_SPACE, wipc, WATCHDOG_IPC, perm::READ | perm::WRITE).map_err(e)?;
    sys::retype(slots::MEMORY, kind::FRAME, 1, me, wstack).map_err(e)?;
    sys::map(slots::SELF_SPACE, wstack, WATCHDOG_STACK, perm::READ | perm::WRITE).map_err(e)?;
    sys::thread_configure(wthread, slots::SELF_SPACE, me, 0, crate::supervisor::CELL_PRIORITY).map_err(e)?;
    sys::set_ipc_buffer(wthread, wipc).map_err(e)?;
    sys::thread_start(wthread, watchdog as *const () as u64, WATCHDOG_STACK + PAGE - 8, wnote).map_err(e)?;
    Ok(DiskCache { note, watchdog: wnote, busy: false })
}

impl DiskCache {
    /// Arms the watchdog: [`TIMEOUT`] is reported at time stamp `at`
    /// unless [`DiskCache::disarm`] comes first.
    pub fn arm(&mut self, at: u64) {
        DEADLINE.store(at.max(1), Ordering::Release);
        let _ = sys::signal(self.watchdog);
    }

    pub fn disarm(&mut self) {
        DEADLINE.store(0, Ordering::Release);
    }

    /// Starts `op` on `buf` (records to store, or room for what is
    /// loaded). The supervisor must not touch `buf` until the report.
    pub fn start(&mut self, op: u64, buf: &mut [u8]) {
        BUF.store(buf.as_mut_ptr() as u64, Ordering::Relaxed);
        LEN.store(buf.len() as u64, Ordering::Relaxed);
        OP.store(op, Ordering::Release);
        self.busy = true;
        let _ = sys::signal(self.note);
    }
}

/// One call to `fs`: the result, or the error code.
fn fs(label: u64, w: [u64; 4]) -> Result<u64, u64> {
    match sys::call(FS.load(Ordering::Relaxed), label, w) {
        Ok(m) if m.label == idl::OK => Ok(m.words[0]),
        Ok(m) => Err(m.words[0]),
        Err(e) => Err(e as u64),
    }
}

fn frame() -> &'static mut [u8; 4096] {
    // SAFETY: mapped read-write by `spawn`, used by this thread only.
    unsafe { &mut *(FRAME as *mut [u8; 4096]) }
}

/// Attaches the shared frame (again, after an `fs` restart).
fn attach() -> bool {
    // SAFETY: this thread's own IPC buffer, mapped by `spawn`.
    let b = unsafe { &mut *(IPC as *mut rt::abi::IpcBuffer) };
    b.send_caps[0] = FRAME_CAP.load(Ordering::Relaxed);
    let info = rt::abi::info(idl::ATTACH, 0, 1);
    let (rax, r) = sys::raw(rt::abi::sys::CALL, [FS.load(Ordering::Relaxed), info, 0, 0, 0, 0]);
    rax == 0 && rt::abi::info_label(r[1]) == idl::OK
}

/// Reads every `code-*` file into `out` as records of a length (u32)
/// and the file; returns the bytes used and the number of files.
fn load(out: &mut [u8]) -> (u64, u64) {
    let (mut used, mut files) = (0usize, 0u64);
    for index in 0..ENTRIES {
        let Ok(r) = fs(LIST, [index, 0, 0, 0]) else { break };
        let (name_len, size) = ((r & 0xffff_ffff) as usize, (r >> 32) as usize);
        if !frame()[FS_NAME as usize..].starts_with(b"code-") || used + 4 + size > out.len() {
            continue;
        }
        let mut at = 0;
        while at < size {
            match fs(READ_AT, [name_len as u64, at as u64, 0, 0]) {
                Ok(n @ 1..) if at + n as usize <= size => {
                    let n = n as usize;
                    let data = &frame()[FS_DATA as usize..FS_DATA as usize + n];
                    out[used + 4 + at..used + 4 + at + n].copy_from_slice(data);
                    at += n;
                }
                _ => break,
            }
        }
        if at == size {
            out[used..used + 4].copy_from_slice(&(size as u32).to_le_bytes());
            used += 4 + size;
            files += 1;
        }
    }
    (used as u64, files)
}

/// Writes records of a name length (1 byte), name, data length (u32) and
/// data; returns the number of files written.
fn store(records: &[u8]) -> u64 {
    let (mut at, mut files) = (0usize, 0u64);
    while let Some(&n) = records.get(at) {
        let n = usize::from(n);
        let (Some(name), Some(len)) = (records.get(at + 1..at + 1 + n), records.get(at + 1 + n..at + 5 + n)) else {
            break;
        };
        let len = u32::from_le_bytes(len.try_into().unwrap()) as usize;
        let Some(data) = records.get(at + 5 + n..at + 5 + n + len) else { break };
        at += 5 + n + len;
        if fs(STAGE, [len as u64, 0, 0, 0]).is_err() {
            continue;
        }
        let ok = data.chunks(FS_MAX_DATA as usize).enumerate().all(|(k, piece)| {
            frame()[FS_DATA as usize..FS_DATA as usize + piece.len()].copy_from_slice(piece);
            fs(PUT, [(k * FS_MAX_DATA as usize) as u64, piece.len() as u64, 0, 0]).is_ok()
        });
        frame()[FS_NAME as usize..FS_NAME as usize + n].copy_from_slice(name);
        if ok && fs(COMMIT, [n as u64, 0, 0, 0]).is_ok() {
            files += 1;
        }
    }
    files
}

extern "sysv64" fn watchdog(note: u64) -> ! {
    loop {
        if sys::wait(note).is_err() {
            sys::yield_now();
            continue;
        }
        loop {
            let at = DEADLINE.load(Ordering::Acquire);
            if at == 0 {
                break;
            }
            if sys::rdtsc() >= at {
                if DEADLINE.compare_exchange(at, 0, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
                    let _ = sys::send(REPORT.load(Ordering::Relaxed), TIMEOUT, [0; 4]);
                }
                break;
            }
            sys::yield_now();
        }
    }
}

extern "sysv64" fn helper(note: u64) -> ! {
    loop {
        if sys::wait(note).is_err() {
            sys::yield_now();
            continue;
        }
        let op = OP.load(Ordering::Acquire);
        let (buf, len) = (BUF.load(Ordering::Relaxed), LEN.load(Ordering::Relaxed) as usize);
        // SAFETY: the supervisor handed this buffer over in `start` and
        // does not touch it until the report below.
        let buf = unsafe { core::slice::from_raw_parts_mut(buf as *mut u8, len) };
        // Each time: `fs` may have restarted since, and forgotten it.
        let (bytes, files) = match (op, attach()) {
            (_, false) => (0, 0),
            (LOAD, true) => load(buf),
            (_, true) => (0, store(buf)),
        };
        let _ = sys::send(REPORT.load(Ordering::Relaxed), op, [bytes, files, 0, 0]);
    }
}
