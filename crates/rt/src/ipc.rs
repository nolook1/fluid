// SPDX-License-Identifier: MPL-2.0
//! Message-level IPC through the IPC buffer.

use crate::sys::{self, Error, Msg};
use substrate_core::abi::{self, IpcBuffer, Passport, sys as nr};

/// This thread's IPC buffer. Every cell's buffer is mapped at
/// [`abi::INIT_IPC_BUFFER`] (the supervisor sets it up the same way the
/// substrate does for init).
#[cfg(not(target_arch = "x86"))]
pub fn buffer() -> &'static mut IpcBuffer {
    // SAFETY: the page at this address is the thread's IPC buffer, mapped
    // read-write for the life of the cell; cells are single-threaded, so
    // no other reference to it is live while one returned here is used.
    unsafe { &mut *(abi::INIT_IPC_BUFFER as *mut IpcBuffer) }
}

/// An IR cell's IPC buffer is in its own memory; the sandbox host copies
/// it to and from the real one around each system call.
#[cfg(target_arch = "x86")]
pub fn buffer() -> &'static mut IpcBuffer {
    static mut BUFFER: IpcBuffer = unsafe { core::mem::zeroed() };
    // SAFETY: as above: one thread runs the cell's code at a time (the
    // host serialises direct calls with the cell's own thread).
    unsafe { &mut *(&raw mut BUFFER) }
}

fn load(words: &[u64], caps: &[u64]) -> (u64, [u64; 4]) {
    let mut regs = [0u64; 4];
    let b = buffer();
    for (i, w) in words.iter().enumerate().take(abi::MAX_WORDS as usize) {
        if i < 4 {
            regs[i] = *w;
        } else {
            b.words[i] = *w;
        }
    }
    for (i, c) in caps.iter().enumerate().take(abi::MAX_CAPS as usize) {
        b.send_caps[i] = *c;
    }
    (words.len().min(64) as u64, regs)
}

/// Reads word `i` of the last received message.
pub fn word(m: &Msg, i: usize) -> u64 {
    if i < 4 { m.words[i] } else { buffer().words[i] }
}

/// `call` with any number of words (≤ 64) and capabilities (≤ 4).
pub fn call(ep: u64, label: u64, words: &[u64], caps: &[u64]) -> Result<Msg, Error> {
    let (n, r) = load(words, caps);
    let info = abi::info(label, n, caps.len() as u64);
    let (rax, out) = sys::raw(nr::CALL, [ep, info, r[0], r[1], r[2], r[3]]);
    sys::check(rax).map(|_| sys::msg(out))
}

/// Receives, after setting where incoming capabilities may land.
pub fn recv(ep: u64, cap_slots: &[u64]) -> Result<Msg, Error> {
    set_recv_slots(cap_slots);
    let (rax, out) = sys::raw(nr::RECV, [ep, 0, 0, 0, 0, 0]);
    sys::check(rax).map(|_| sys::msg(out))
}

/// Replies with `words` and waits for the next message.
pub fn reply_recv(ep: u64, label: u64, words: &[u64], cap_slots: &[u64]) -> Result<Msg, Error> {
    let (n, r) = load(words, &[]);
    set_recv_slots(cap_slots);
    let info = abi::info(label, n, 0);
    let (rax, out) = sys::raw(nr::REPLY_RECV, [ep, info, r[0], r[1], r[2], r[3]]);
    sys::check(rax).map(|_| sys::msg(out))
}

pub(crate) fn set_recv_slots(slots: &[u64]) {
    let b = buffer();
    b.recv_slots = [0; 4];
    for (i, s) in slots.iter().enumerate().take(4) {
        b.recv_slots[i] = *s;
    }
}

/// The passport that arrived with the last message (or that will leave
/// with the next one; forwarding is automatic).
pub fn passport() -> Passport {
    buffer().passport
}

pub fn set_passport(p: Passport) {
    buffer().passport = p;
}
