// SPDX-License-Identifier: MPL-2.0
//! The outbox: irreversible requests replayed exactly once.
//!
//! An `Irreversible` request carries a request id and an attempt number
//! (message words 4 and 5; its arguments are padded to four words). When
//! the server crashes, the client stub replays it with the same id, and
//! the server decides whether that is safe:
//!
//! * A server without an outbox (no `outbox=yes` in its manifest) refuses
//!   a replay with `RESTARTED` and does nothing, as before.
//! * A server with an outbox runs the request again from its rolled-back
//!   (or fresh) state. Every irreversible call it makes downstream while
//!   serving the request is logged in its outbox page, which survives
//!   rollbacks and restarts: on the replay the same call (same request,
//!   same position) is not sent again, and its logged answer is returned.
//!   Downstream calls carry an id derived from the request's, so a
//!   downstream server with an outbox recognises a replay too.
//! * A finished request's answer is kept in the cell's ordinary memory,
//!   which a checkpoint commits together with the request's effects on
//!   the cell's state: a replay of a request the checkpoint already holds
//!   gets that answer without running again.
//!
//! * A driver's effects on its own device go through [`device`]: it
//!   records in the outbox page that the effect started, and then its
//!   answer once the device has carried it out. A replay that finds the
//!   answer returns it without touching the device again, so a crash
//!   after the effect (before the reply, or before a checkpoint) does not
//!   repeat it. A crash while the device was working leaves only the
//!   "started" record; whether the effect happened is then unknown, and
//!   the driver says per operation whether repeating it is harmless
//!   ([`Repeat::Safe`], such as a packet, which networks may duplicate
//!   anyway) or not ([`Repeat::Never`], such as a sound: the replay
//!   answers `UNCERTAIN` instead).
//!
//! The log is a ring of [`CAPACITY`] entries. A request uses one to say
//! it started, one per irreversible call and two per device effect. A
//! request that would need more than the ring holds would overwrite its
//! own oldest entries, and a replay would then send those calls again; so
//! the call that would not fit is refused with `OUTBOX_FULL` before it is
//! sent, on the first attempt and on every replay alike (0.1.1). The
//! request fails there, cleanly: every call it made is still logged.

use crate::cell;
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Where a cell maps its outbox page (the frame in [`cell::OUTBOX`],
/// which the supervisor keeps across restarts). It is not checkpointed,
/// so a rollback leaves it as it is. It sits just past the largest heap,
/// so it shares the heap's page tables: a cell's address space has a
/// fixed budget of them (`SPACE_PAGES`), and a page in a region of its
/// own took three more, enough to leave a driver none to map what its
/// clients attach.
pub const ADDRESS: u64 = cell::HEAP_BASE + cell::HEAP_MAX * 4096;

/// One logged downstream call: the request it was made for, its position
/// in that request, and its answer.
#[repr(C)]
#[derive(Clone, Copy)]
struct Entry {
    badge: u64,
    rid: u64,
    /// Position of the call in the request, or [`STARTED`].
    seq: u64,
    ok: u64,
    value: u64,
}

/// `seq` of the entry that records that a request started (so a replay
/// knows it is one).
const STARTED: u64 = u64::MAX;
/// Entry 0 is the header: where the next entry goes (in `badge`). It
/// lives in the page, not in the cell's memory, which a rollback resets.
const ENTRIES: usize = 4096 / size_of::<Entry>();
/// Entries one request may use (the ring, without the header): 101.
pub const CAPACITY: usize = ENTRIES - 1;

/// Whether this cell has an outbox (mapped by [`open`]).
static ENABLED: AtomicU64 = AtomicU64::new(0);

/// The request being served, while it has an id: `(badge, rid)`.
static BADGE: AtomicU64 = AtomicU64::new(0);
static RID: AtomicU64 = AtomicU64::new(0);
/// Irreversible calls made so far while serving it.
static SEQ: AtomicU64 = AtomicU64::new(0);
static REPLAYING: AtomicU64 = AtomicU64::new(0);
/// Log entries the request being served has (found or appended).
static USED: AtomicU64 = AtomicU64::new(0);

/// Answers of finished requests, in the cell's ordinary memory (so a
/// checkpoint commits them with the state): `(badge, rid, ok, value)`.
const DONE: usize = 16;
static DONE_LOG: [[AtomicU64; 4]; DONE] = [const { [const { AtomicU64::new(0) }; 4] }; DONE];
static DONE_NEXT: AtomicU64 = AtomicU64::new(0);

/// Maps the outbox page, if the supervisor gave this cell one (manifest
/// `outbox=yes`, address-space rung). Called by the server loop before
/// it serves; a cell rolled back to a checkpoint keeps the mapping.
pub(crate) fn open() {
    let rw = substrate_core::abi::perm::READ | substrate_core::abi::perm::WRITE;
    if crate::sys::identify(cell::OUTBOX).is_ok()
        && crate::sys::map(cell::SELF_SPACE, cell::OUTBOX, ADDRESS, rw).is_ok()
    {
        ENABLED.store(1, Relaxed);
    }
}

/// Whether this cell has an outbox.
pub fn enabled() -> bool {
    ENABLED.load(Relaxed) != 0
}

fn log() -> &'static mut [Entry; ENTRIES] {
    // SAFETY: `open` mapped one read-write page at ADDRESS (every caller
    // checks `enabled`, directly or through RID being set), and only this
    // cell's single thread uses it.
    unsafe { &mut *(ADDRESS as *mut [Entry; ENTRIES]) }
}

fn find(badge: u64, rid: u64, seq: u64) -> Option<usize> {
    log()[1..].iter().position(|e| e.rid == rid && e.badge == badge && e.seq == seq).map(|i| i + 1)
}

fn append(e: Entry) {
    USED.fetch_add(1, Relaxed);
    let l = log();
    let n = l[0].badge as usize % (ENTRIES - 1);
    l[0].badge = n as u64 + 1;
    l[n + 1] = e;
}

/// The id of an irreversible call: fresh for one a cell makes on its
/// own, derived from the request being served and the call's position
/// `seq` (from [`before_call`]) for one it makes while serving, so that
/// a replay of that request sends the same id.
pub(crate) fn rid(seq: u64) -> u64 {
    let rid = RID.load(Relaxed);
    if rid == 0 || seq == u64::MAX {
        let t = crate::sys::rdtsc();
        return (t ^ t.rotate_left(29) ^ 0x9e37_79b9_7f4a_7c15) | 1;
    }
    (rid.rotate_left(17) ^ BADGE.load(Relaxed).wrapping_mul(0x0100_0000_01b3) ^ seq.wrapping_mul(0x9e37_79b9)) | 1
}

/// A finished request's answer, if this replay is of one.
pub(crate) fn finished(badge: u64, rid: u64) -> Option<(bool, u64)> {
    DONE_LOG.iter().find_map(|d| {
        (d[1].load(Relaxed) == rid && d[0].load(Relaxed) == badge)
            .then(|| (d[2].load(Relaxed) != 0, d[3].load(Relaxed)))
    })
}

/// Starts serving request `rid` from `badge` (outbox cells only).
pub(crate) fn begin(badge: u64, rid: u64) {
    BADGE.store(badge, Relaxed);
    RID.store(rid, Relaxed);
    SEQ.store(0, Relaxed);
    let replay = find(badge, rid, STARTED).is_some();
    REPLAYING.store(u64::from(replay), Relaxed);
    // What an earlier attempt left in the log counts against this one.
    let used = log()[1..].iter().filter(|e| e.rid == rid && e.badge == badge).count();
    USED.store(used as u64, Relaxed);
    if !replay {
        append(Entry { badge, rid, seq: STARTED, ok: 0, value: 0 });
    }
}

/// Whether `n` more entries fit in the log for the request being served.
fn fits(n: u64) -> bool {
    USED.load(Relaxed) + n <= CAPACITY as u64
}

/// The request was answered: its answer goes into the cell's memory, to
/// be committed with its state.
pub(crate) fn end(ok: bool, value: u64) {
    let (badge, rid) = (BADGE.load(Relaxed), RID.load(Relaxed));
    let n = DONE_NEXT.fetch_add(1, Relaxed) as usize % DONE;
    for (w, v) in DONE_LOG[n].iter().zip([badge, rid, u64::from(ok), value]) {
        w.store(v, Relaxed);
    }
    RID.store(0, Relaxed);
    REPLAYING.store(0, Relaxed);
}

/// The request was refused before it did anything (`NOT_ATTACHED`):
/// nothing is recorded, so a retry with the same id runs it.
pub(crate) fn abandon() {
    RID.store(0, Relaxed);
    REPLAYING.store(0, Relaxed);
}

/// Whether the request being served ran before and crashed (for tests).
pub fn replaying() -> bool {
    REPLAYING.load(Relaxed) != 0
}

/// Before an irreversible call made while serving a logged request: its
/// answer, if the earlier attempt made the same call. Otherwise the
/// call's position, to log its answer under.
pub(crate) fn before_call() -> Result<Result<u64, u64>, u64> {
    let rid = RID.load(Relaxed);
    if rid == 0 {
        return Err(u64::MAX);
    }
    let seq = SEQ.fetch_add(1, Relaxed);
    match find(BADGE.load(Relaxed), rid, seq) {
        Some(i) => {
            let e = log()[i];
            Ok(if e.ok != 0 { Ok(e.value) } else { Err(e.value) })
        }
        // Its answer would not fit: refused, not sent.
        None if !fits(1) => Ok(Err(crate::idl::err::OUTBOX_FULL)),
        None => Err(seq),
    }
}

/// After that call: logs its answer.
pub(crate) fn after_call(seq: u64, r: Result<u64, u64>) {
    if seq == u64::MAX {
        return;
    }
    let (ok, value) = match r {
        Ok(v) => (1, v),
        Err(e) => (0, e),
    };
    append(Entry { badge: BADGE.load(Relaxed), rid: RID.load(Relaxed), seq, ok, value });
}

/// Whether a device effect may run again when a replay cannot tell if
/// the crashed attempt carried it out.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Repeat {
    /// Repeating it is harmless (or expected, as for network packets).
    Safe,
    /// It must not happen twice: the replay answers `UNCERTAIN`.
    Never,
}

/// `seq` bit of a device effect's "started" record; its answer is logged
/// under the plain position.
const IN_FLIGHT: u64 = 1 << 62;

/// Carries out a device effect at most once per request: `effect` runs
/// unless an earlier attempt at this request finished it, in which case
/// its logged answer is returned. Outside a logged request (no outbox, or
/// not an irreversible request) it simply runs.
pub fn device(repeat: Repeat, effect: impl FnOnce() -> Result<u64, u64>) -> Result<u64, u64> {
    let seq = match before_call() {
        // Finished by an earlier attempt.
        Ok(answer) => return answer,
        Err(u64::MAX) => return effect(),
        Err(seq) => seq,
    };
    let (badge, rid) = (BADGE.load(Relaxed), RID.load(Relaxed));
    let started = find(badge, rid, seq | IN_FLIGHT).is_some();
    // A device effect logs that it started and then its answer.
    if !started && !fits(2) {
        return Err(crate::idl::err::OUTBOX_FULL);
    }
    if started && repeat == Repeat::Never {
        // Started and never finished: it may have happened.
        let r = Err(crate::idl::err::UNCERTAIN);
        after_call(seq, r);
        return r;
    }
    if !started {
        append(Entry { badge, rid, seq: seq | IN_FLIGHT, ok: 0, value: 0 });
    }
    let r = effect();
    after_call(seq, r);
    r
}
