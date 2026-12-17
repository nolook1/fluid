// SPDX-License-Identifier: MPL-2.0
//! Inter-process communication (spec §7.4): synchronous rendezvous on
//! endpoints, one-shot replies, and notifications. Messages are copied
//! between saved register sets; nothing is buffered in the substrate.

use crate::object::{self, EP_IDLE, EP_RECEIVERS, EP_SENDERS, Endpoint, Notification, ObjRef, Tcb, ThreadState};
use crate::sched;
use substrate_core::abi::{self, Error, label};
use substrate_core::cap::{ObjType, Rights};

fn tcb<'a>(t: u64) -> &'a mut Tcb {
    // SAFETY: callers pass live threads (see `sched::tcb`).
    unsafe { object::get::<Tcb>(t) }
}

fn ep<'a>(e: u64) -> &'a mut Endpoint {
    // SAFETY: callers pass live endpoints.
    unsafe { object::get::<Endpoint>(e) }
}

/// Copies a message from `from` to `to`: label and words 0..4 from
/// registers (or the fault message), longer words, capabilities (only if
/// `grant`) and the passport through the two IPC buffers. Sets the
/// receiver's badge, message info and result. A request (not a reply)
/// also becomes the receiver's current passport, limited by the
/// sender's (`substrate_core::passport::outgoing`).
fn transfer(from: u64, to: u64, badge: u64, grant: bool, reply: bool) {
    let f = tcb(from);
    let (info, regs) = if f.is_fault {
        let m = f.fault_msg;
        (abi::info(m[0], 4, 0), [m[1], m[2], m[3], m[4]])
    } else {
        let r = &f.regs;
        (r.rsi, [r.rdx, r.r10, r.r8, r.r9])
    };
    let mut words = abi::info_words(info).min(abi::MAX_WORDS);
    let mut received = 0;
    let fbuf = if f.is_fault { None } else { object::ipc_buffer(from) };
    let asked = fbuf.as_ref().map_or(f.passport, |b| b.passport);
    let passport = if reply { asked } else { substrate_core::passport::outgoing(&f.passport, &asked) };
    if !reply {
        tcb(to).passport = passport;
    }
    match (fbuf, object::ipc_buffer(to)) {
        (Some(src), Some(dst)) => {
            if words > 4 {
                dst.words[4..words as usize].copy_from_slice(&src.words[4..words as usize]);
            }
            // A reply leaves the caller's passport alone, so a client's
            // passport lasts across its calls.
            if !reply {
                dst.passport = passport;
            }
            if grant {
                let send = src.send_caps;
                let slots = dst.recv_slots;
                received = transfer_caps(from, to, &send[..abi::info_caps(info) as usize], &slots);
            }
        }
        _ => words = words.min(4),
    }
    let r = &mut tcb(to).regs;
    r.rax = Error::Ok as u64;
    r.rdi = badge;
    r.rsi = abi::info(abi::info_label(info), words, received);
    r.rdx = regs[0];
    r.r10 = regs[1];
    r.r8 = regs[2];
    r.r9 = regs[3];
}

/// Copies each capability `send[i]` of `from` into slot `slots[i]` of `to`,
/// as a derived copy with the same rights. Stops at the first capability
/// that cannot be sent or received. Returns how many were transferred.
fn transfer_caps(from: u64, to: u64, send: &[u64], slots: &[u64]) -> u64 {
    let Some(dest_table) = object::cspace_of(to) else { return 0 };
    let mut n = 0;
    for (i, &idx) in send.iter().enumerate() {
        let Ok((src, c)) = object::lookup(from, idx, None, Rights::NONE) else { break };
        let Some(dst) = object::own_slot(to, slots[i]).and_then(|s| object::slot_ref(dest_table, s)) else { break };
        if !crate::syscall::copy_cap(src, c, dst) {
            break;
        }
        n += 1;
    }
    n
}

pub fn set_result(t: u64, e: Error) {
    tcb(t).regs.rax = e as u64;
}

fn push(e: u64, t: u64, kind: u8) {
    let q = ep(e);
    q.waiting = kind;
    tcb(t).next = 0;
    tcb(t).prev = q.tail;
    if q.tail != 0 {
        tcb(q.tail).next = t;
    } else {
        q.head = t;
    }
    q.tail = t;
    tcb(t).blocked_on = e;
}

fn unlink(e: u64, t: u64) {
    let q = ep(e);
    let (prev, next) = (tcb(t).prev, tcb(t).next);
    if prev != 0 {
        tcb(prev).next = next;
    } else {
        q.head = next;
    }
    if next != 0 {
        tcb(next).prev = prev;
    } else {
        q.tail = prev;
    }
    if q.head == 0 {
        q.waiting = EP_IDLE;
    }
    let th = tcb(t);
    th.next = 0;
    th.prev = 0;
    th.blocked_on = 0;
}

/// `send` (`is_call` false) or `call` from thread `t` on endpoint `e`.
pub fn send(t: u64, e: u64, badge: u64, grant: bool, is_call: bool) {
    if ep(e).waiting == EP_RECEIVERS {
        let r = ep(e).head;
        unlink(e, r);
        transfer(t, r, badge, grant, false);
        sched::make_ready(r);
        if is_call {
            tcb(r).reply_to = object::obj_ref(t);
            sched::block(t, ThreadState::BlockedReply);
        } else {
            set_result(t, Error::Ok);
        }
    } else {
        tcb(t).is_call = is_call;
        tcb(t).send_badge = badge;
        tcb(t).send_grant = grant;
        sched::block(t, ThreadState::BlockedSend);
        push(e, t, EP_SENDERS);
    }
}

/// Hands thread `t` the bits of its bound notification `n` as a
/// [`label::NOTIFIED`] message (they are cleared).
fn deliver_note(t: u64, n: u64) {
    // SAFETY: a bound notification is live (unbound when destroyed).
    let note = unsafe { object::get::<Notification>(n) };
    let bits = core::mem::replace(&mut note.bits, 0);
    let r = &mut tcb(t).regs;
    r.rax = Error::Ok as u64;
    r.rdi = 0;
    r.rsi = abi::info(label::NOTIFIED, 1, 0);
    r.rdx = bits;
    r.r10 = 0;
    r.r8 = 0;
    r.r9 = 0;
}

pub fn recv(t: u64, e: u64) {
    let n = tcb(t).bound_note;
    // SAFETY: a bound notification is live (unbound when destroyed).
    if n != 0 && unsafe { object::get::<Notification>(n).bits } != 0 {
        deliver_note(t, n);
        return;
    }
    if ep(e).waiting == EP_SENDERS {
        let s = ep(e).head;
        unlink(e, s);
        transfer(s, t, tcb(s).send_badge, tcb(s).send_grant, false);
        if tcb(s).is_call {
            tcb(s).state = ThreadState::BlockedReply;
            tcb(t).reply_to = object::obj_ref(s);
        } else {
            set_result(s, Error::Ok);
            tcb(s).state = ThreadState::Inactive;
            sched::make_ready(s);
        }
    } else {
        sched::block(t, ThreadState::BlockedRecv);
        push(e, t, EP_RECEIVERS);
    }
}

/// Replies to the thread that last called `t`. A faulted caller resumes
/// with its registers untouched; a normal caller receives the message.
pub fn reply(t: u64) -> Result<(), Error> {
    let caller = core::mem::replace(&mut tcb(t).reply_to, ObjRef::NONE);
    let c = caller.live(ObjType::Thread).ok_or(Error::NoReply)?;
    if tcb(c).state != ThreadState::BlockedReply {
        return Err(Error::NoReply);
    }
    if tcb(c).is_fault {
        tcb(c).is_fault = false;
    } else {
        // Replies carry words and the passport, never capabilities.
        transfer(t, c, 0, false, true);
    }
    // The request is answered: the replier no longer works for it, and
    // what it spent of the request's energy budget is spent for the
    // caller too.
    tcb(c).passport = substrate_core::passport::returned(&tcb(c).passport, &tcb(t).passport);
    tcb(c).last_reply = (tcb(t).passport.energy_budget, tcb(t).passport.flags);
    tcb(t).passport = Default::default();
    tcb(c).state = ThreadState::Inactive;
    sched::make_ready(c);
    Ok(())
}

/// Sends a fault message for thread `t` to its fault endpoint, as a call.
/// Returns false if there is no live fault endpoint.
pub fn deliver_fault(t: u64, vector: u64, addr: u64, error: u64) -> bool {
    let Some(e) = tcb(t).fault_ep.live(ObjType::Endpoint) else { return false };
    let th = tcb(t);
    th.fault_msg = [label::FAULT | vector, addr, th.regs.rip, error, 0];
    th.is_fault = true;
    let badge = th.fault_badge;
    send(t, e, badge, false, true);
    true
}

pub fn signal(n: u64, badge: u64) {
    // SAFETY: live notification.
    let note = unsafe { object::get::<Notification>(n) };
    note.bits |= if badge == 0 { 1 } else { badge };
    if note.waiter != 0 {
        let w = core::mem::replace(&mut note.waiter, 0);
        let bits = core::mem::replace(&mut note.bits, 0);
        tcb(w).blocked_on = 0;
        set_result(w, Error::Ok);
        tcb(w).regs.rdi = bits;
        sched::make_ready(w);
    } else if note.bound != 0 && tcb(note.bound).state == ThreadState::BlockedRecv {
        // The bound thread is waiting for a message: this ends its wait.
        let t = note.bound;
        unlink(tcb(t).blocked_on, t);
        deliver_note(t, n);
        tcb(t).state = ThreadState::Inactive;
        sched::make_ready(t);
    }
}

/// `note_bind`: binds notification `n` (0: none) to thread `t`.
pub fn bind_note(t: u64, n: u64) -> Result<(), Error> {
    let old = tcb(t).bound_note;
    if n != 0 {
        // SAFETY: live notification.
        let note = unsafe { object::get::<Notification>(n) };
        if note.bound != 0 && note.bound != t || old != 0 && old != n {
            return Err(Error::InvalidArgument);
        }
        note.bound = t;
    } else if old != 0 {
        // SAFETY: a bound notification is live.
        unsafe { object::get::<Notification>(old).bound = 0 };
    }
    tcb(t).bound_note = n;
    Ok(())
}

/// Thread `t` is being destroyed: its notification forgets it.
pub fn unbind_thread(t: u64) {
    let n = core::mem::replace(&mut tcb(t).bound_note, 0);
    if n != 0 {
        // SAFETY: a bound notification is live.
        unsafe { object::get::<Notification>(n).bound = 0 };
    }
}

pub fn wait(t: u64, n: u64) -> Result<(), Error> {
    // SAFETY: live notification.
    let note = unsafe { object::get::<Notification>(n) };
    if note.bits != 0 {
        tcb(t).regs.rdi = core::mem::replace(&mut note.bits, 0);
        set_result(t, Error::Ok);
        return Ok(());
    }
    if note.waiter != 0 {
        return Err(Error::InvalidArgument); // one waiter per notification in v0
    }
    note.waiter = t;
    tcb(t).blocked_on = n;
    sched::block(t, ThreadState::BlockedWait);
    Ok(())
}

/// A thread that owed a reply is being destroyed: its caller fails with
/// `NoReply` instead of waiting forever. This is what lets a client tell
/// that the server handling its request died (kernel undo, spec §7.5).
/// A faulted caller stays blocked; its supervisor deals with it.
pub fn abandon_reply(t: u64) {
    let caller = core::mem::replace(&mut tcb(t).reply_to, ObjRef::NONE);
    let Some(c) = caller.live(ObjType::Thread) else { return };
    if tcb(c).state == ThreadState::BlockedReply && !tcb(c).is_fault {
        tcb(c).state = ThreadState::Inactive;
        set_result(c, Error::NoReply);
        sched::make_ready(c);
    }
}

/// Removes `t` from whatever it is waiting on (thread being destroyed).
pub fn cancel(t: u64) {
    let on = tcb(t).blocked_on;
    if on == 0 {
        return;
    }
    match tcb(t).state {
        ThreadState::BlockedSend | ThreadState::BlockedRecv => unlink(on, t),
        ThreadState::BlockedWait => {
            // SAFETY: a waiter's `blocked_on` is its live notification.
            unsafe { object::get::<Notification>(on).waiter = 0 };
            tcb(t).blocked_on = 0;
        }
        _ => {}
    }
}

/// An endpoint died: every thread queued on it fails with `InvalidCap`.
pub fn destroy_endpoint(e: u64) {
    while ep(e).head != 0 {
        let t = ep(e).head;
        unlink(e, t);
        let faulted = tcb(t).is_fault;
        tcb(t).state = ThreadState::Inactive;
        if !faulted {
            set_result(t, Error::InvalidCap);
            sched::make_ready(t);
        }
    }
}

pub fn destroy_notification(n: u64) {
    // SAFETY: the notification is still intact during destruction.
    let b = unsafe { core::mem::replace(&mut object::get::<Notification>(n).bound, 0) };
    if b != 0 {
        tcb(b).bound_note = 0;
    }
    // SAFETY: as above.
    let w = unsafe { core::mem::replace(&mut object::get::<Notification>(n).waiter, 0) };
    if w != 0 {
        tcb(w).blocked_on = 0;
        tcb(w).state = ThreadState::Inactive;
        set_result(w, Error::InvalidCap);
        sched::make_ready(w);
    }
}
