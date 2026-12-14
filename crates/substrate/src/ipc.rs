// SPDX-License-Identifier: MPL-2.0
//! Inter-process communication (spec §7.4): synchronous rendezvous on
//! endpoints, one-shot replies, and notifications. Messages are copied
//! between saved register sets; nothing is buffered in the substrate.

use crate::object::{self, EP_IDLE, EP_RECEIVERS, EP_SENDERS, Endpoint, Notification, ObjRef, Tcb, ThreadState};
use crate::sched;
use substrate_core::abi::{Error, label};
use substrate_core::cap::ObjType;

fn tcb<'a>(t: u64) -> &'a mut Tcb {
    // SAFETY: callers pass live threads (see `sched::tcb`).
    unsafe { object::get::<Tcb>(t) }
}

fn ep<'a>(e: u64) -> &'a mut Endpoint {
    // SAFETY: callers pass live endpoints.
    unsafe { object::get::<Endpoint>(e) }
}

/// Label and four words: what thread `t` is sending.
fn outgoing(t: u64) -> [u64; 5] {
    let th = tcb(t);
    if th.is_fault {
        th.fault_msg
    } else {
        let r = &th.regs;
        [r.rsi, r.rdx, r.r10, r.r8, r.r9]
    }
}

fn deliver(to: u64, badge: u64, msg: [u64; 5]) {
    let r = &mut tcb(to).regs;
    r.rax = Error::Ok as u64;
    r.rdi = badge;
    r.rsi = msg[0];
    r.rdx = msg[1];
    r.r10 = msg[2];
    r.r8 = msg[3];
    r.r9 = msg[4];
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
pub fn send(t: u64, e: u64, badge: u64, is_call: bool) {
    if ep(e).waiting == EP_RECEIVERS {
        let r = ep(e).head;
        unlink(e, r);
        deliver(r, badge, outgoing(t));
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
        sched::block(t, ThreadState::BlockedSend);
        push(e, t, EP_SENDERS);
    }
}

pub fn recv(t: u64, e: u64) {
    if ep(e).waiting == EP_SENDERS {
        let s = ep(e).head;
        unlink(e, s);
        deliver(t, tcb(s).send_badge, outgoing(s));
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
        let r = &tcb(t).regs;
        deliver(c, 0, [r.rsi, r.rdx, r.r10, r.r8, r.r9]);
    }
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
    send(t, e, badge, true);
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
    let w = unsafe { core::mem::replace(&mut object::get::<Notification>(n).waiter, 0) };
    if w != 0 {
        tcb(w).blocked_on = 0;
        tcb(w).state = ThreadState::Inactive;
        set_result(w, Error::InvalidCap);
        sched::make_ready(w);
    }
}
