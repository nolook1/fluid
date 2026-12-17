// SPDX-License-Identifier: MPL-2.0
//! The interface definition language (v0).
//!
//! An interface is declared once with [`interface!`](crate::interface):
//!
//! ```ignore
//! rt::interface! {
//!     /// A block device with 4 KiB blocks.
//!     pub trait Block, client BlockClient, serve serve_block {
//!         1 Idempotent fn capacity();
//!         2 Idempotent fn read(block, offset);
//!         3 Replayable fn write(block, offset);
//!     }
//! }
//! ```
//!
//! and produces:
//!
//! * the trait `Block`, which is what both sides program against. Every
//!   operation takes `u64` arguments and returns `Result<u64, u64>`; bulk
//!   data goes through a shared frame handed over with the built-in
//!   `attach` operation;
//! * `BlockClient::new(ep)`, which implements `Block` by calling across an
//!   endpoint, and holds the in-flight request until it is answered (see
//!   "Kernel undo" below). A fused or language-isolated placement (later phases)
//!   implements the same trait by a direct call, so the caller's code does
//!   not change with the rung;
//! * `serve_block(&mut impl Block, ep, first_cap_slot) -> !`, the server
//!   loop: receive, dispatch on the label, reply;
//! * `BlockClient::OPS`, the operation table with replay markings that
//!   kernel undo (Phase 3) reads to decide which logged requests may be
//!   re-sent to a restarted cell.
//!
//! Kernel undo (Phase 3): if the server dies while handling a request, the
//! substrate fails the call with `NoReply` and the supervisor restarts the
//! server behind the same endpoint. The client stub then re-attaches its
//! shared frame and re-sends the request if the operation is `Idempotent`
//! or `Replayable`. An `Irreversible` one is re-sent with the same request
//! id, and the server decides: a server with an outbox (`rt::outbox`)
//! runs it again without repeating the effects the first attempt already
//! had; any other server refuses the replay with [`err::RESTARTED`],
//! because it cannot know whether the effect happened.
//!
//! Wire format: the message label is the operation number, the words are
//! the arguments in order. An `Irreversible` operation (at most four
//! arguments) has its arguments padded to four words, then its request id
//! and attempt number (0 the first time). The reply label is [`OK`] or
//! [`ERR`] and word 0 is the value or the error code.

use crate::ipc;
use crate::sys::{Error, Msg};
use core::sync::atomic::{AtomicU64, Ordering};

/// What may happen to a logged request when the server cell is restarted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Replay {
    /// Same arguments, same result, no lasting effect (reads). May be
    /// re-sent any number of times.
    Idempotent,
    /// Has an effect, but re-running it against the restored checkpoint
    /// gives the same state (writes of whole blocks, file replacement).
    Replayable,
    /// Has an effect outside the cell's state (bytes on a wire, a console
    /// line consumed, a request to another cell). Re-sent with its request
    /// id; only a server with an outbox runs it again, others refuse.
    Irreversible,
}

#[derive(Clone, Copy, Debug)]
pub struct Op {
    pub label: u64,
    pub name: &'static str,
    pub replay: Replay,
}

pub const OK: u64 = 0;
pub const ERR: u64 = 1;
/// Label of the built-in `attach` operation.
pub const ATTACH: u64 = 0xa77a;

/// Error codes carried in an [`ERR`] reply. Values below 0x100 are the
/// substrate's own [`Error`] codes (an IPC failure).
pub mod err {
    pub const UNSUPPORTED: u64 = 0x100;
    pub const INVALID: u64 = 0x101;
    pub const NOT_FOUND: u64 = 0x102;
    pub const NO_SPACE: u64 = 0x103;
    pub const IO: u64 = 0x104;
    pub const NOT_ATTACHED: u64 = 0x105;
    pub const EXISTS: u64 = 0x106;
    /// The server restarted while handling an irreversible request.
    pub const RESTARTED: u64 = 0x107;
    /// The request crashed its server on every try and is no longer sent
    /// (Phase 10, quarantine).
    pub const QUARANTINED: u64 = 0x108;
    /// The server crashed while its device was carrying out the request,
    /// which may or may not have taken effect, and the effect must not be
    /// repeated (`rt::outbox::device` with `Repeat::Never`).
    pub const UNCERTAIN: u64 = 0x109;
    /// The caller may not make this request (an app asking for what only
    /// a driver or the system may do).
    pub const DENIED: u64 = 0x10a;
    /// The request would make more irreversible calls than the server's
    /// outbox log holds (`rt::outbox`): the call that would not fit was
    /// not sent, and the request stops there.
    pub const OUTBOX_FULL: u64 = 0x10b;
}

static BADGE: AtomicU64 = AtomicU64::new(0);
/// Where the next received capability lands, if a server chose (0: the
/// slot after the last one).
static NEXT_SLOT: AtomicU64 = AtomicU64::new(0);

/// For a server's `attach`: the next capability it receives lands in
/// `slot`, an empty slot it picked, instead of the slot after this one.
/// A server that frees the frames of clients that went away (the
/// compositor) reuses their slots this way, so its table does not run
/// out over a long session.
pub fn receive_next_into(slot: u64) {
    NEXT_SLOT.store(slot, Ordering::Relaxed);
}
/// Requests this cell re-sent after a server restart.
static REPLAYED: AtomicU64 = AtomicU64::new(0);

pub fn replayed() -> u64 {
    REPLAYED.load(Ordering::Relaxed)
}

/// How often one request is re-sent before giving up. A request that
/// crashes its server on the first try and on every replay is treated as
/// the cause, not a victim: it is quarantined.
const MAX_REPLAYS: u32 = 8;

/// Requests quarantined by this cell, as hashes of (endpoint, label,
/// arguments): the most recent [`QUARANTINE_SLOTS`], 0 for none.
const QUARANTINE_SLOTS: usize = 8;
static QUARANTINE: [AtomicU64; QUARANTINE_SLOTS] = [const { AtomicU64::new(0) }; QUARANTINE_SLOTS];
static QUARANTINED: AtomicU64 = AtomicU64::new(0);

/// FNV-1a over the request, never 0.
fn client_hash(ep: u64, label: u64, args: &[u64]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for w in [ep, label].iter().chain(args) {
        h = (h ^ w).wrapping_mul(0x0000_0100_0000_01b3);
    }
    h | 1
}

fn quarantined(h: u64) -> bool {
    QUARANTINE.iter().any(|q| q.load(Ordering::Relaxed) == h)
}

/// Server side: the hash of a request, from its label and first four
/// words (an irreversible request's id and attempt, words 4 and 5, are
/// left out, so every replay and every client sending the same request
/// gets the same hash). Never 0. The supervisor computes the same hash
/// for IR cells from what the sandbox host saw.
pub fn request_hash(label: u64, words: [u64; 4]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for w in [label, words[0], words[1], words[2], words[3]] {
        h = (h ^ w).wrapping_mul(0x0000_0100_0000_01b3);
    }
    h | 1
}

/// Requests this cell refuses whichever client sends them: the
/// supervisor's quarantine list for it (see [`crate::cell::QUARANTINE`]).
/// In ordinary memory: a rollback may revert it, so the server loop reads
/// it again after every rollback.
static REFUSED: [AtomicU64; QUARANTINE_SLOTS] = [const { AtomicU64::new(0) }; QUARANTINE_SLOTS];

/// Reads this cell's quarantine list from the supervisor.
fn load_refused() {
    for (i, r) in REFUSED.iter().enumerate() {
        let h = match crate::sys::call(crate::cell::SUPERVISOR, crate::cell::QUARANTINE, [i as u64, 0, 0, 0]) {
            Ok(m) => m.words[0],
            Err(_) => 0,
        };
        r.store(h, Ordering::Relaxed);
    }
}

fn refused(h: u64) -> bool {
    REFUSED.iter().any(|q| {
        let v = q.load(Ordering::Relaxed);
        v != 0 && v == h
    })
}

/// Requests this cell has finished (for the request note).
static FINISHED: AtomicU64 = AtomicU64::new(0);

/// Writes the request note the supervisor reads when this cell crashes
/// (`cell::REQUEST_NOTE`). IR cells have none: the sandbox host sees
/// their requests itself.
#[inline(always)]
fn note(hash: u64, label: u64) {
    #[cfg(not(target_arch = "x86"))]
    // SAFETY: the top of this cell's stack, above where its thread
    // started (the supervisor leaves the note area free); only this
    // thread writes it.
    unsafe {
        let n = crate::cell::REQUEST_NOTE as *mut [u64; 4];
        n.write_volatile([crate::cell::NOTE_MAGIC, hash, FINISHED.load(Ordering::Relaxed), label]);
    }
    #[cfg(target_arch = "x86")]
    let _ = (hash, label);
}

fn quarantine(h: u64) {
    let n = QUARANTINED.fetch_add(1, Ordering::Relaxed) as usize;
    QUARANTINE[n % QUARANTINE_SLOTS].store(h, Ordering::Relaxed);
}

/// The badge of the client whose request is being served.
pub fn badge() -> u64 {
    BADGE.load(Ordering::Relaxed)
}

/// Client side of one operation. `attached` is the frame slot last
/// attached to this server (0 for none), re-attached after a restart.
pub fn invoke(ep: u64, attached: u64, label: u64, args: &[u64], replay: Replay) -> Result<u64, u64> {
    // The fused rung's path first, kept small: a fused call returns its
    // value and leaves the status in the context word, with no `Option`
    // or `Result` built in memory on the way.
    #[cfg(target_arch = "x86")]
    if args.len() <= 4 {
        let w = |i: usize| args.get(i).copied().unwrap_or(0);
        // SAFETY: imports the compiler resolves (fused rung) or the host
        // answers with status 0 ("not fused").
        let value = unsafe { fluid_fused(ep, label, w(0), w(1), w(2), w(3)) };
        match unsafe { fluid_aux_get() } {
            FUSED_OK => return Ok(value),
            FUSED_ERR => return Err(value),
            _ => {}
        }
    }
    send_request(ep, attached, label, args, replay)
}

#[inline(never)]
fn send_request(ep: u64, attached: u64, label: u64, args: &[u64], replay: Replay) -> Result<u64, u64> {
    let hash = client_hash(ep, label, args);
    if quarantined(hash) {
        return Err(err::QUARANTINED);
    }
    // An irreversible call made while serving a request with an outbox:
    // if the first attempt at that request already made it, its answer.
    let mut seq = u64::MAX;
    let mut words = [0u64; 6];
    if replay == Replay::Irreversible {
        if args.len() > 4 {
            return Err(err::INVALID);
        }
        match crate::outbox::before_call() {
            Ok(logged) => return logged,
            Err(s) => seq = s,
        }
        words[..args.len()].copy_from_slice(args);
        words[4] = crate::outbox::rid(seq);
    }
    let r =
        send_tagged(ep, attached, label, if replay == Replay::Irreversible { &mut words } else { &mut [] }, args, hash);
    crate::outbox::after_call(seq, r);
    r
}

/// The message loop of [`send_request`]. `tagged` is the six words of an
/// irreversible request (empty for others), whose attempt number goes up
/// with each replay.
fn send_tagged(ep: u64, attached: u64, label: u64, tagged: &mut [u64], args: &[u64], hash: u64) -> Result<u64, u64> {
    let mut tries = 0;
    // Server restarts during this request, in a row.
    let mut crashes = 0;
    loop {
        let words = if tagged.is_empty() { args } else { &*tagged };
        match ipc::call(ep, label, words, &[]) {
            Err(Error::NoReply) if tries < MAX_REPLAYS => {
                tries += 1;
                crashes += 1;
                REPLAYED.fetch_add(1, Ordering::Relaxed);
                if let Some(a) = tagged.get_mut(5) {
                    *a += 1;
                }
                if attached != 0 {
                    let _ = attach(ep, attached);
                }
            }
            Err(Error::NoReply) => {
                if attached != 0 {
                    let _ = attach(ep, attached);
                }
                quarantine(hash);
                crate::println!(
                    "rt: request {label:#x} crashed its server {} times in a row; quarantined",
                    crashes + 1
                );
                return Err(err::QUARANTINED);
            }
            r => match reply(r) {
                // The server was restarted between requests and lost the
                // frame we attached: hand it over again and retry (it did
                // nothing, so this is safe for every replay class).
                Err(err::NOT_ATTACHED) if attached != 0 && tries < MAX_REPLAYS => {
                    tries += 1;
                    let _ = attach(ep, attached);
                }
                other => return other,
            },
        }
    }
}

/// Client side of `attach`: hands a frame capability to the server.
pub fn attach(ep: u64, frame: u64) -> Result<u64, u64> {
    reply(ipc::call(ep, ATTACH, &[], &[frame]))
}

fn reply(r: Result<Msg, Error>) -> Result<u64, u64> {
    match r {
        Ok(m) if m.label == OK => Ok(m.words[0]),
        Ok(m) if m.label == ERR => Err(m.words[0]),
        Ok(_) => Err(err::INVALID),
        Err(e) => Err(e as u64),
    }
}

/// A frame received in `slot`, mapped read-write: its address.
fn map_frame(slot: u64) -> Option<*mut u8> {
    crate::cell::map_attached(slot).ok().map(|a| a as usize as *mut u8)
}

/// Gives up a frame mapped with `map_frame`, and its capability.
fn drop_frame(slot: u64) {
    let _ = crate::sys::unmap(slot);
    let _ = crate::sys::delete(slot);
}

/// A cell moved here from another rung: restores the state its previous
/// placement saved (`placement::MIGRATE`), if the supervisor passed one.
fn restore_moved(restore: &mut impl FnMut(&[u8])) {
    let slot = crate::cell::MIGRATE_IN;
    if crate::sys::identify(slot).is_err() {
        return;
    }
    if let Some(at) = map_frame(slot) {
        // SAFETY: a whole page mapped read-write at `at`; the length word
        // is checked against the page before the bytes are used.
        unsafe {
            let len = (at as *const u64).read_unaligned() as usize;
            if len <= crate::placement::STATE_MAX {
                restore(core::slice::from_raw_parts(at.add(8), len));
            }
        }
    }
    drop_frame(slot);
}

/// The supervisor moves this cell to another rung: saves its state into
/// the frame in `slot`, reports `PARKED`, and stops serving (the
/// supervisor tears this placement down). Returns only if the
/// supervisor called the move off.
fn park(slot: u64, save: &mut impl FnMut(&mut [u8]) -> Option<usize>) {
    let mut len = u64::MAX;
    if let Some(at) = map_frame(slot) {
        // SAFETY: a whole page mapped read-write at `at`.
        let out = unsafe { core::slice::from_raw_parts_mut(at.add(8), crate::placement::STATE_MAX) };
        if let Some(n) = save(out) {
            len = n.min(crate::placement::STATE_MAX) as u64;
        }
        // SAFETY: as above.
        unsafe { (at as *mut u64).write_unaligned(len) };
    }
    drop_frame(slot);
    let _ = crate::sys::call(crate::cell::SUPERVISOR, crate::placement::PARKED, [len, 0, 0, 0]);
}

/// Server loop shared by every interface. `irreversible` tells which
/// labels are `Irreversible` operations (see `rt::outbox`); `dispatch` gets the message and
/// returns the result; `attach` gets the slot a received frame landed in;
/// `save` and `restore` carry the server's state across a move to
/// another rung (`rt::placement`). `fused` is the same dispatch as a plain
/// function and its data, for callers fused with this cell.
// Called only by the code `interface!` generates, one argument per part
// of the interface.
#[allow(clippy::too_many_arguments)]
pub fn serve(
    ep: u64,
    first_cap_slot: u64,
    irreversible: fn(u64) -> bool,
    mut dispatch: impl FnMut(&Msg) -> Result<u64, u64>,
    mut attach: impl FnMut(u64) -> Result<u64, u64>,
    mut save: impl FnMut(&mut [u8]) -> Option<usize>,
    mut restore: impl FnMut(&[u8]),
    mut notified: impl FnMut(u64),
    fused: Fused,
) -> ! {
    restore_moved(&mut restore);
    crate::outbox::open();
    #[cfg(target_arch = "x86")]
    // SAFETY: `fused`'s data outlives this function, which never returns.
    unsafe {
        *(&raw mut FUSED) = Some(fused)
    };
    #[cfg(not(target_arch = "x86"))]
    let _ = fused;
    let slot = core::cell::Cell::new(first_cap_slot);
    // Requests served since the last load report to the supervisor.
    let served = core::cell::Cell::new(0u64);
    let checkpointed = crate::sys::identify(crate::cell::CHECKPOINT).is_ok();
    // Commits; true if the cell was rolled back to this commit since.
    let commit = || {
        checkpointed
            && matches!(crate::sys::call(crate::cell::CHECKPOINT, crate::cell::COMMIT, [0; 4]),
                Ok(m) if m.words[0] == crate::cell::ROLLED_BACK)
    };
    // One request, from either an IPC message or a direct call: returns
    // the reply label and value.
    let mut handle = |m: &Msg| -> (u64, u64) {
        BADGE.store(m.badge, Ordering::Relaxed);
        let traced = crate::trace::current().map(|p| (p, crate::sys::rdtsc()));
        // Only real requests count as progress for quarantine: a client
        // with a shared frame sends ATTACH again after every crash, and
        // counting it would reset the supervisor's crash streak.
        let mut progress = false;
        let result = if m.label == ATTACH {
            if m.caps == 1 {
                let r = attach(slot.get());
                // The server may have picked a free slot for the next one
                // (a slot it emptied); otherwise the next slot up.
                let next = NEXT_SLOT.swap(0, Ordering::Relaxed);
                slot.set(if next != 0 { next } else { slot.get() + 1 });
                // The next capability lands in the next slot. Set it now,
                // not only at the next receive: a direct call (sandbox
                // rung) delivers into the slot the IPC buffer names
                // while this thread is still inside its last receive.
                // Without this, a client restarted from scratch could not
                // attach its frames again (they collided with the old one).
                ipc::set_recv_slots(&[slot.get()]);
                r
            } else {
                Err(err::INVALID)
            }
        } else if m.label == crate::placement::MIGRATE && m.badge == 0 && m.caps == 1 {
            // Only the supervisor holds the unbadged endpoint.
            park(slot.get(), &mut save);
            Err(err::INVALID)
        } else {
            // A request the supervisor quarantined for this cell (it
            // crashed the cell on every try, from whichever client) is
            // refused without running it.
            let hash = request_hash(m.label, m.words);
            note(hash, m.label);
            let r = if refused(hash) {
                Err(err::QUARANTINED)
            } else if irreversible(m.label) && m.word_count >= 6 {
                serve_irreversible(m, &mut dispatch)
            } else {
                dispatch(m)
            };
            progress = true;
            r
        };
        if progress {
            FINISHED.fetch_add(1, Ordering::Relaxed);
        }
        note(0, 0);
        served.set(served.get() + 1);
        if served.get() == crate::placement::LOAD_EVERY {
            served.set(0);
            let w = [crate::placement::LOAD_EVERY, 0, 0, 0];
            let _ = crate::sys::send(crate::cell::SUPERVISOR, crate::placement::LOAD, w);
        }
        if let Some((p, t0)) = traced {
            crate::trace::served(&p, m.label, m.badge, t0);
        }
        // The request is complete: this state is the new checkpoint. A
        // crash in the next request rolls back to here.
        if commit() {
            recovered(slot.get());
        }
        match result {
            Ok(v) => (OK, v),
            Err(e) => (ERR, e),
        }
    };
    note(0, 0);
    load_refused();
    if commit() {
        recovered(slot.get());
    }
    #[cfg(target_arch = "x86")]
    {
        let h: *mut (dyn FnMut(&Msg) -> (u64, u64) + '_) = &mut handle;
        // SAFETY: this function never returns, so `handle` lives for the
        // rest of the cell; only the lifetime is erased.
        unsafe { *(&raw mut DIRECT) = Some(core::mem::transmute(h)) };
    }
    let _ = crate::sys::send(crate::cell::SUPERVISOR, crate::cell::READY, [0; 4]);
    // The loop proper. An IR cell's state is all in its memory, so after
    // a rollback to its last checkpoint the sandbox host can re-enter
    // this loop on a fresh stack (`resume`): `handle` and `slot` live in
    // this frame, which the checkpoint holds.
    let mut run = || {
        #[cfg(target_arch = "x86")]
        {
            // Where this frame is in the cell's stack (in its memory): a
            // resumed loop starts its stack here again, so that resuming
            // after resuming does not stack frames on frames.
            let here = 0u8;
            let at = core::hint::black_box(&raw const here) as usize as u64;
            // SAFETY: written by this cell's only server loop, read by
            // `resume_sp`; one thread runs the cell's code at a time.
            unsafe {
                if (&raw const RESUME_SP).read() == 0 {
                    (&raw mut RESUME_SP).write(at & !15);
                    // Into the checkpoint now: a crash in the very first
                    // request must find the loop resumable, not start the
                    // cell from scratch (which attaches its frames again).
                    let _ = commit();
                }
            }
            // Rolled back to the last checkpoint by the sandbox host.
            // SAFETY: as above.
            if unsafe { (&raw mut RESUMED).replace(false) } {
                recovered(slot.get());
            }
        }
        let mut next = ipc::recv(ep, &[slot.get()]);
        loop {
            let (label, value) = match next {
                // The cell's bound notification (`sys::note_bind`), from
                // the substrate: no client is waiting for a reply.
                Ok(m) if m.label == substrate_core::abi::label::NOTIFIED && m.badge == 0 => {
                    notified(m.words[0]);
                    next = ipc::recv(ep, &[slot.get()]);
                    continue;
                }
                Ok(m) => handle(&m),
                Err(e) => (ERR, e as u64),
            };
            next = ipc::reply_recv(ep, label, &[value], &[slot.get()]);
        }
    };
    #[cfg(target_arch = "x86")]
    {
        let r: *mut (dyn FnMut() + '_) = &mut run;
        // SAFETY: as for `DIRECT`.
        unsafe { *(&raw mut RESUME) = Some(core::mem::transmute(r)) };
    }
    loop {
        run()
    }
}

/// One irreversible request (see `rt::outbox`): a replay of one this
/// cell already answered gets the same answer; a replay of one it did not
/// finish runs again only if the cell has an outbox.
fn serve_irreversible(m: &Msg, dispatch: &mut impl FnMut(&Msg) -> Result<u64, u64>) -> Result<u64, u64> {
    use crate::outbox;
    let (rid, attempt) = (ipc::word(m, 4), ipc::word(m, 5));
    if let Some((ok, v)) = outbox::finished(m.badge, rid) {
        return if ok { Ok(v) } else { Err(v) };
    }
    if !outbox::enabled() {
        return if attempt == 0 { dispatch(m) } else { Err(err::RESTARTED) };
    }
    outbox::begin(m.badge, rid);
    let r = dispatch(m);
    match r {
        // The server lost the client's frame (it restarted between
        // requests) and did nothing: the client attaches it again and
        // retries with the same id, which must run, not get this answer.
        Err(err::NOT_ATTACHED) => outbox::abandon(),
        Ok(v) => outbox::end(true, v),
        Err(e) => outbox::end(false, e),
    }
    r
}

/// The cell was just rolled back to its last checkpoint: drops what the
/// restored state does not know it holds, and reads its quarantine list
/// again (the request that crashed it may have just been added).
fn recovered(first: u64) {
    drop_unclaimed(first);
    load_refused();
}

/// Capabilities that arrived after the checkpoint the cell was just
/// rolled back to (a frame attached in the request that crashed): the
/// restored state does not know them, so the next one would collide with
/// them. Drops them, and their mappings, from `first` (the next slot the
/// restored server loop will offer) on.
fn drop_unclaimed(first: u64) {
    for s in first..(first + 4).min(crate::cell::HEAP_FRAMES) {
        if crate::sys::identify(s).is_ok() {
            drop_frame(s);
        }
    }
}

/// Set by [`resume`]: the server loop restarts after a rollback.
#[cfg(target_arch = "x86")]
static mut RESUMED: bool = false;

/// The server loop, for [`resume`] (IR cells only).
#[cfg(target_arch = "x86")]
static mut RESUME: Option<*mut (dyn FnMut() + 'static)> = None;

/// The stack pointer to resume the server loop with (IR cells only).
#[cfg(target_arch = "x86")]
static mut RESUME_SP: u64 = 0;

/// Where the sandbox host must set the cell's stack pointer (global 0)
/// before calling [`resume`] (exported as `fluid_resume_sp`); 0 if the
/// loop never ran. Every frame below it belongs to the loop or to calls
/// it made, which a rollback abandons; the frames above, `serve`'s among
/// them, are kept.
#[cfg(target_arch = "x86")]
pub fn resume_sp() -> u64 {
    // SAFETY: see `serve`.
    unsafe { (&raw const RESUME_SP).read() }
}

/// Re-enters the server loop after the sandbox host rolled the cell back
/// to its last checkpoint (exported as `fluid_resume`). The request the
/// cell was serving when it crashed has already failed with `NoReply`.
/// Returns only if the cell never reached its server loop.
#[cfg(target_arch = "x86")]
pub fn resume() {
    // SAFETY: set once by `serve`, which never returns; the restored
    // memory holds the frame it points into.
    if let Some(r) = unsafe { *(&raw const RESUME) } {
        // SAFETY: as above.
        unsafe {
            (&raw mut RESUMED).write(true);
            (*r)()
        }
    }
}

/// The server loop's request handler, for direct calls (IR cells only).
#[cfg(target_arch = "x86")]
static mut DIRECT: Option<*mut (dyn FnMut(&Msg) -> (u64, u64) + 'static)> = None;

/// A direct call from the sandbox host: an IR client in the same sandbox
/// called this cell's endpoint, and the host runs the request here, on
/// the client's thread, instead of sending a message. `info` is the
/// message info word (word and capability counts); words past 4 and the
/// passport are already in this cell's IPC buffer, and a capability in
/// the slot the server loop last offered. The reply label and value go to
/// words 0 and 1 of the IPC buffer. Returns 0, or 1 if the cell is not
/// serving yet (the host then sends a real message instead).
#[cfg(target_arch = "x86")]
pub fn dispatch_direct(label: u64, words: [u64; 4], info: u64, badge: u64) -> u64 {
    // SAFETY: set once by `serve`, which never returns; the host runs one
    // request at a time per cell.
    let Some(h) = (unsafe { *(&raw const DIRECT) }) else { return 1 };
    let m = Msg {
        badge,
        label,
        words,
        word_count: substrate_core::abi::info_words(info),
        caps: substrate_core::abi::info_caps(info),
    };
    // SAFETY: as above.
    let (l, v) = unsafe { (*h)(&m) };
    let b = ipc::buffer();
    b.words[0] = l;
    b.words[1] = v;
    0
}

// The fused rung (Phase 8). A call through `fluid_fused` on an endpoint
// whose server is fused with this cell is compiled into a direct call of
// the server's `fluid_op` (see `cellir::x64::compile_fused`), which runs
// the server's handler on this cell's thread and stack: no message, no
// host, no server loop. The status travels in the context's `aux` word.
#[cfg(target_arch = "x86")]
unsafe extern "C" {
    fn fluid_fused(ep: u64, label: u64, w0: u64, w1: u64, w2: u64, w3: u64) -> u64;
    fn fluid_aux_get() -> u64;
    fn fluid_aux_set(v: u64);
}

#[cfg(target_arch = "x86")]
const FUSED_OK: u64 = 1;
#[cfg(target_arch = "x86")]
const FUSED_ERR: u64 = 2;

/// A fused entry: an interface's dispatch as a plain function, and the
/// server it dispatches to. A plain function, not a closure behind a
/// `dyn` pointer: the fused path is the hot path, and each layer of
/// indirection costs a call in the IR compiler.
#[doc(hidden)]
pub type Fused = (fn(*const (), u64, u64, u64, u64, u64) -> Result<u64, u64>, *const ());

/// The server's handler for fused calls: the interface's dispatch only.
/// Tracing, load reports and checkpoints belong to the fused group's
/// entry, whose request this is part of.
#[cfg(target_arch = "x86")]
static mut FUSED: Option<Fused> = None;

/// A fused caller's request (exported as `fluid_op`). Status 0 if this
/// cell is not serving yet, so the caller falls back to a message.
#[cfg(target_arch = "x86")]
pub fn fused_op(badge: u64, label: u64, w0: u64, w1: u64, w2: u64, w3: u64) -> u64 {
    // SAFETY: set once by `serve`, which never returns; a fused group runs
    // one request at a time on its entry's thread.
    let (status, value) = match unsafe { *(&raw const FUSED) } {
        None => (0, 0),
        Some((dispatch, server)) => {
            // A plain write: in the IR an atomic store is a call into
            // `core`, and a fused group runs one request at a time.
            // SAFETY: nothing else touches BADGE during this request.
            unsafe { BADGE.as_ptr().write(badge) };
            // Straight to the operation, the words as scalars: no message
            // to build and decode, no array copied through memory.
            match dispatch(server, label, w0, w1, w2, w3) {
                Ok(v) => (FUSED_OK, v),
                Err(e) => (FUSED_ERR, e),
            }
        }
    };
    // SAFETY: an intrinsic: writes this cell's context word.
    unsafe { fluid_aux_set(status) };
    value
}

/// Binds an operation's arguments to a fused call's words, in order.
#[doc(hidden)]
#[macro_export]
macro_rules! __fused_args {
    ([$($w:ident),*];) => {};
    // More arguments than a fused call carries: `invoke` never sends such
    // an operation down the fused path, so refuse it here.
    ([]; $a:ident $(, $more:ident)*) => {
        #[allow(unreachable_code)]
        return Err($crate::idl::err::UNSUPPORTED);
        let $a: u64 = 0;
        $crate::__fused_args!([]; $($more),*);
    };
    ([$w:ident $(, $rest:ident)*]; $a:ident $(, $more:ident)*) => {
        let $a = $w;
        $crate::__fused_args!([$($rest),*]; $($more),*);
    };
}

/// Reads the arguments of a received message.
pub fn args<const N: usize>(m: &Msg) -> [u64; N] {
    // A plain loop, not `core::array::from_fn`: every request runs this,
    // and the IR compiler does not optimise away `from_fn`'s layers.
    let mut a = [0; N];
    for (i, w) in a.iter_mut().enumerate() {
        *w = ipc::word(m, i);
    }
    a
}

/// Declares an interface; see the [module documentation](self).
#[macro_export]
macro_rules! interface {
    (
        $(#[$meta:meta])*
        $vis:vis trait $name:ident, client $client:ident, serve $serve:ident {
            $(
                $(#[$op_meta:meta])*
                $label:literal $replay:ident fn $op:ident($($arg:ident),* $(,)?);
            )*
        }
    ) => {
        $(#[$meta])*
        $vis trait $name {
            $(
                $(#[$op_meta])*
                fn $op(&mut self, $($arg: u64),*) -> Result<u64, u64>;
            )*
            /// Built-in: receive a shared frame from the client. The default
            /// refuses it.
            fn attach(&mut self, frame_slot: u64) -> Result<u64, u64> {
                let _ = frame_slot;
                Err($crate::idl::err::UNSUPPORTED)
            }
            /// Built-in: write the server's state into `out` before it moves
            /// to another rung; the number of bytes, or `None` if it does
            /// not fit (the move is then called off). The default: no state.
            fn save_state(&mut self, out: &mut [u8]) -> Option<usize> {
                let _ = out;
                Some(0)
            }
            /// Built-in: take the state `save_state` wrote, before serving.
            fn restore_state(&mut self, state: &[u8]) {
                let _ = state;
            }
            /// Built-in: the notification bound to the server's thread
            /// (`rt::sys::note_bind`) was signalled with `bits`, such as
            /// its device's interrupt. The default ignores it.
            fn notified(&mut self, bits: u64) {
                let _ = bits;
            }
        }

        /// Calls the interface across an endpoint.
        #[derive(Clone, Copy, Debug)]
        $vis struct $client {
            pub ep: u64,
            /// Frame slot last attached (re-attached after a restart).
            pub attached: u64,
        }

        impl $client {
            pub const fn new(ep: u64) -> Self {
                Self { ep, attached: 0 }
            }

            pub const OPS: &'static [$crate::idl::Op] = &[
                $($crate::idl::Op {
                    label: $label,
                    name: stringify!($op),
                    replay: $crate::idl::Replay::$replay,
                },)*
            ];
        }

        impl $name for $client {
            $(
                fn $op(&mut self, $($arg: u64),*) -> Result<u64, u64> {
                    $crate::idl::invoke(self.ep, self.attached, $label, &[$($arg),*], $crate::idl::Replay::$replay)
                }
            )*
            fn attach(&mut self, frame_slot: u64) -> Result<u64, u64> {
                self.attached = frame_slot;
                $crate::idl::attach(self.ep, frame_slot)
            }
        }

        /// Serves the interface on `ep` forever. Frames received through
        /// `attach` land in consecutive slots from `first_cap_slot`.
        $vis fn $serve<S: $name>(server: &mut S, ep: u64, first_cap_slot: u64) -> ! {
            fn dispatch<S: $name>(server: &core::cell::RefCell<&mut S>, m: &$crate::sys::Msg) -> Result<u64, u64> {
                match m.label {
                    $(
                        $label => {
                            let [$($arg),*] = $crate::idl::args(m);
                            server.borrow_mut().$op($($arg),*)
                        }
                    )*
                    _ => Err($crate::idl::err::UNSUPPORTED),
                }
            }
            let server = core::cell::RefCell::new(server);
            /// The fused rung's dispatch: the words as they came, no
            /// message.
            #[allow(unreachable_code)] // operations with more than four arguments
            fn direct<S: $name>(
                server: *const (),
                label: u64,
                w0: u64,
                w1: u64,
                w2: u64,
                w3: u64,
            ) -> Result<u64, u64> {
                let _ = (w0, w1, w2, w3);
                // SAFETY: `server` is the `RefCell` below, which lives as
                // long as the cell: `serve` never returns.
                let server = unsafe { &*(server as *const core::cell::RefCell<&mut S>) };
                match label {
                    $(
                        $label => {
                            $crate::__fused_args!([w0, w1, w2, w3]; $($arg),*);
                            server.borrow_mut().$op($($arg),*)
                        }
                    )*
                    _ => Err($crate::idl::err::UNSUPPORTED),
                }
            }
            let fused: $crate::idl::Fused = (
                // The function itself, not a closure around it: one call
                // fewer on the fused path.
                direct::<S>,
                &server as *const core::cell::RefCell<&mut S> as *const (),
            );
            fn irreversible(label: u64) -> bool {
                $(
                    if label == $label {
                        return $crate::idl::Replay::$replay == $crate::idl::Replay::Irreversible;
                    }
                )*
                false
            }
            $crate::idl::serve(
                ep,
                first_cap_slot,
                irreversible,
                |m| dispatch(&server, m),
                |slot| server.borrow_mut().attach(slot),
                |out| server.borrow_mut().save_state(out),
                |state| server.borrow_mut().restore_state(state),
                |bits| server.borrow_mut().notified(bits),
                fused,
            )
        }
    };
}
