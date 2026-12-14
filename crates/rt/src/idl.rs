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
//! or `Replayable`; an `Irreversible` one fails with [`err::RESTARTED`],
//! because the stub cannot know whether its effect happened.
//!
//! Wire format: the message label is the operation number, the words are
//! the arguments in order. The reply label is [`OK`] or [`ERR`] and word 0
//! is the value or the error code.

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
    /// line consumed). Never re-sent; the client gets an error instead.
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
}

static BADGE: AtomicU64 = AtomicU64::new(0);
/// Requests this cell re-sent after a server restart.
static REPLAYED: AtomicU64 = AtomicU64::new(0);

pub fn replayed() -> u64 {
    REPLAYED.load(Ordering::Relaxed)
}

/// How often one request is re-sent before giving up.
const MAX_REPLAYS: u32 = 16;

/// The badge of the client whose request is being served.
pub fn badge() -> u64 {
    BADGE.load(Ordering::Relaxed)
}

/// Client side of one operation. `attached` is the frame slot last
/// attached to this server (0 for none), re-attached after a restart.
pub fn invoke(ep: u64, attached: u64, label: u64, args: &[u64], replay: Replay) -> Result<u64, u64> {
    let mut tries = 0;
    loop {
        match ipc::call(ep, label, args, &[]) {
            Err(Error::NoReply) if replay != Replay::Irreversible && tries < MAX_REPLAYS => {
                tries += 1;
                REPLAYED.fetch_add(1, Ordering::Relaxed);
                if attached != 0 {
                    let _ = attach(ep, attached);
                }
            }
            Err(Error::NoReply) => {
                if attached != 0 {
                    let _ = attach(ep, attached);
                }
                return Err(err::RESTARTED);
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

/// Server loop shared by every interface. `dispatch` gets the message and
/// returns the result; `attach` gets the slot a received frame landed in.
pub fn serve(
    ep: u64,
    first_cap_slot: u64,
    mut dispatch: impl FnMut(&Msg) -> Result<u64, u64>,
    mut attach: impl FnMut(u64) -> Result<u64, u64>,
) -> ! {
    let slot = core::cell::Cell::new(first_cap_slot);
    let checkpointed = crate::sys::identify(crate::cell::CHECKPOINT).is_ok();
    let commit = || {
        if checkpointed {
            let _ = crate::sys::call(crate::cell::CHECKPOINT, crate::cell::COMMIT, [0; 4]);
        }
    };
    // One request, from either an IPC message or a direct call: returns
    // the reply label and value.
    let mut handle = |m: &Msg| -> (u64, u64) {
        BADGE.store(m.badge, Ordering::Relaxed);
        let traced = crate::trace::current().map(|p| (p, crate::sys::rdtsc()));
        let result = if m.label == ATTACH {
            if m.caps == 1 {
                let r = attach(slot.get());
                slot.set(slot.get() + 1);
                r
            } else {
                Err(err::INVALID)
            }
        } else {
            dispatch(m)
        };
        if let Some((p, t0)) = traced {
            crate::trace::served(&p, m.label, m.badge, t0);
        }
        // The request is complete: this state is the new checkpoint. A
        // crash in the next request rolls back to here.
        commit();
        match result {
            Ok(v) => (OK, v),
            Err(e) => (ERR, e),
        }
    };
    commit();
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
                }
            }
        }
        let mut next = ipc::recv(ep, &[slot.get()]);
        loop {
            let (label, value) = match next {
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
        unsafe { (*r)() }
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

/// Reads the arguments of a received message.
pub fn args<const N: usize>(m: &Msg) -> [u64; N] {
    core::array::from_fn(|i| ipc::word(m, i))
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
            let server = core::cell::RefCell::new(server);
            $crate::idl::serve(
                ep,
                first_cap_slot,
                |m| match m.label {
                    $(
                        $label => {
                            let [$($arg),*] = $crate::idl::args(m);
                            server.borrow_mut().$op($($arg),*)
                        }
                    )*
                    _ => Err($crate::idl::err::UNSUPPORTED),
                },
                |slot| server.borrow_mut().attach(slot),
            )
        }
    };
}
