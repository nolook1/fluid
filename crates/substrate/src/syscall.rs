// SPDX-License-Identifier: MPL-2.0
//! System-call dispatch (spec §7, ABI in `substrate_core::abi`).
//!
//! Every call resolves its capability arguments first and changes no state
//! when any check fails.

use crate::object::{self, AddressSpace, ObjRef, Tcb};
use crate::{ipc, kprintln, sched, vspace};
use substrate_core::abi::{Error, sys};
use substrate_core::cap::{self, Cap, ObjType, Rights};

fn regs<'a>(t: u64) -> &'a mut crate::cpu::Frame {
    // SAFETY: `t` is the live, current thread.
    unsafe { &mut object::get::<Tcb>(t).regs }
}

pub fn dispatch(t: u64) {
    let r = *regs(t);
    let (a0, a1, a2, a3, a4) = (r.rdi, r.rsi, r.rdx, r.r10, r.r8);
    let result = match r.rax {
        sys::DEBUG_PRINT => debug_print(t, a0, a1),
        sys::CALL => endpoint(t, a0, Rights::WRITE).map(|(e, c)| ipc::send(t, e, c.badge, true)),
        sys::SEND => endpoint(t, a0, Rights::WRITE).map(|(e, c)| ipc::send(t, e, c.badge, false)),
        sys::RECV => endpoint(t, a0, Rights::READ).map(|(e, _)| ipc::recv(t, e)),
        sys::REPLY_RECV => endpoint(t, a0, Rights::READ).map(|(e, _)| {
            let _ = ipc::reply(t);
            ipc::recv(t, e)
        }),
        sys::SIGNAL => object::lookup(t, a0, Some(ObjType::Notification), Rights::WRITE)
            .map(|(_, c)| ipc::signal(c.object, c.badge)),
        sys::WAIT => {
            object::lookup(t, a0, Some(ObjType::Notification), Rights::READ).and_then(|(_, c)| ipc::wait(t, c.object))
        }
        sys::YIELD => {
            sched::preempt();
            Ok(())
        }
        sys::RETYPE => retype(t, a0, a1, a2, a3, a4),
        sys::DERIVE => derive(t, a0, a1, a2, a3, a4),
        sys::DELETE => delete(t, a0),
        sys::REVOKE => revoke(t, a0),
        sys::MAP => map(t, a0, a1, a2, a3),
        sys::UNMAP => object::lookup(t, a0, Some(ObjType::Frame), Rights::NONE).and_then(|(s, c)| vspace::unmap(s, c)),
        sys::THREAD_CONFIGURE => thread_configure(t, a0, a1, a2, a3, a4),
        sys::THREAD_START => thread_start(t, a0, a1, a2, a3),
        sys::THREAD_SUSPEND => object::lookup(t, a0, Some(ObjType::Thread), Rights::WRITE).map(|(_, c)| {
            ipc::cancel(c.object);
            sched::block(c.object, object::ThreadState::Inactive);
        }),
        sys::DEBUG_EXIT => debug_exit(a0),
        sys::IDENTIFY => object::lookup(t, a0, None, Rights::NONE).map(|(_, c)| {
            let out = regs(t);
            out.rdi = c.kind as u64;
            out.rsi = c.rights.0 as u64;
            out.rdx = c.badge;
        }),
        _ => Err(Error::InvalidSyscall),
    };
    match result {
        // Blocking calls set the result when they complete.
        Ok(()) if blocks(r.rax) => {}
        Ok(()) => regs(t).rax = Error::Ok as u64,
        Err(e) => regs(t).rax = e as u64,
    }
}

fn blocks(nr: u64) -> bool {
    matches!(nr, sys::CALL | sys::SEND | sys::RECV | sys::REPLY_RECV | sys::WAIT)
}

fn endpoint(t: u64, idx: u64, rights: Rights) -> Result<(u64, Cap), Error> {
    object::lookup(t, idx, Some(ObjType::Endpoint), rights).map(|(_, c)| (c.object, c))
}

fn debug_print(t: u64, ptr: u64, len: u64) -> Result<(), Error> {
    let mut buf = [0u8; 256];
    let buf = buf.get_mut(..len as usize).ok_or(Error::InvalidArgument)?;
    let space = sched::thread_space(t).ok_or(Error::InvalidCap)?;
    vspace::copy_from_user(space, ptr, buf)?;
    match core::str::from_utf8(buf) {
        Ok(s) => crate::kprint!("{s}"),
        Err(_) => return Err(Error::InvalidArgument),
    }
    Ok(())
}

fn retype(t: u64, mem: u64, kind: u64, size: u64, dest_table: u64, dest_index: u64) -> Result<(), Error> {
    let (mslot, mcap) = object::lookup(t, mem, Some(ObjType::Memory), Rights::NONE)?;
    let kind = match kind {
        1 => ObjType::Memory,
        2 => ObjType::Frame,
        3 => ObjType::AddressSpace,
        4 => ObjType::CapTable,
        5 => ObjType::Thread,
        6 => ObjType::Endpoint,
        7 => ObjType::Notification,
        _ => return Err(Error::InvalidArgument),
    };
    let pages = object::object_pages(kind, size).ok_or(Error::InvalidArgument)?;
    let (_, tcap) = object::lookup(t, dest_table, Some(ObjType::CapTable), Rights::WRITE)?;
    let dest = object::slot_ref(tcap.object, dest_index).ok_or(Error::InvalidArgument)?;
    if object::read_cap(dest).is_some() {
        return Err(Error::SlotOccupied);
    }
    let used = mcap.aux[0];
    let bytes = pages * boot_abi::PAGE_SIZE;
    if used.checked_add(bytes).is_none_or(|end| end > mcap.extra) {
        return Err(Error::NotEnoughMemory);
    }
    let phys = mcap.object + used;
    object::zero(phys, pages);
    let new = object::create(kind, phys, pages);
    cap::insert_child(&mut object::Slots, mslot, dest, new).map_err(|_| Error::SlotOccupied)?;
    let mut m = object::read_cap(mslot).ok_or(Error::InvalidCap)?;
    m.aux[0] = used + bytes;
    object::write_cap(mslot, m);
    Ok(())
}

fn derive(t: u64, src: u64, dest_table: u64, dest_index: u64, rights: u64, badge: u64) -> Result<(), Error> {
    let (sslot, scap) = object::lookup(t, src, None, Rights::NONE)?;
    if scap.kind == ObjType::Memory {
        // A copy would share the retype watermark; Memory is moved, not copied (v0).
        return Err(Error::InvalidArgument);
    }
    let (_, tcap) = object::lookup(t, dest_table, Some(ObjType::CapTable), Rights::WRITE)?;
    let dest = object::slot_ref(tcap.object, dest_index).ok_or(Error::InvalidArgument)?;
    let badge = (badge != 0).then_some(badge);
    let new =
        cap::derive(&mut object::Slots, sslot, dest, Rights((rights & 0x1f) as u8), badge).map_err(|e| match e {
            cap::CapError::SlotOccupied => Error::SlotOccupied,
            cap::CapError::InsufficientRights => Error::InsufficientRights,
            _ => Error::InvalidArgument,
        })?;
    if new.kind != ObjType::Frame {
        // SAFETY: the source capability keeps the object alive.
        unsafe { (*object::header(new.object)).refs += 1 };
    }
    Ok(())
}

fn delete(t: u64, idx: u64) -> Result<(), Error> {
    let (slot, _) = object::lookup(t, idx, None, Rights::NONE)?;
    let c = cap::delete(&mut object::Slots, slot).map_err(|_| Error::InvalidCap)?;
    object::cap_removed(c);
    Ok(())
}

fn revoke(t: u64, idx: u64) -> Result<(), Error> {
    let (slot, c) = object::lookup(t, idx, None, Rights::REVOKE)?;
    cap::revoke(&mut object::Slots, slot, object::cap_removed).map_err(|_| Error::InvalidCap)?;
    if c.kind == ObjType::Memory {
        // Everything carved from it is gone; it can be retyped afresh.
        let mut m = object::read_cap(slot).ok_or(Error::InvalidCap)?;
        m.aux[0] = 0;
        object::write_cap(slot, m);
    }
    Ok(())
}

fn map(t: u64, space: u64, frame: u64, vaddr: u64, perms: u64) -> Result<(), Error> {
    let (_, scap) = object::lookup(t, space, Some(ObjType::AddressSpace), Rights::WRITE)?;
    let (fslot, fcap) = object::lookup(t, frame, Some(ObjType::Frame), Rights::NONE)?;
    vspace::map(scap.object, fslot, fcap, vaddr, perms)
}

fn thread_configure(t: u64, thread: u64, space: u64, cspace: u64, fault_ep: u64, prio: u64) -> Result<(), Error> {
    let (_, th) = object::lookup(t, thread, Some(ObjType::Thread), Rights::WRITE)?;
    let (_, sp) = object::lookup(t, space, Some(ObjType::AddressSpace), Rights::WRITE)?;
    let (_, cs) = object::lookup(t, cspace, Some(ObjType::CapTable), Rights::WRITE)?;
    let (fep, fbadge) = if fault_ep == 0 {
        (ObjRef::NONE, 0)
    } else {
        let (_, f) = object::lookup(t, fault_ep, Some(ObjType::Endpoint), Rights::WRITE)?;
        (object::obj_ref(f.object), f.badge)
    };
    // SAFETY: `t` is the live, current thread.
    let own_prio = unsafe { object::get::<Tcb>(t).prio } as u64;
    if prio > own_prio {
        return Err(Error::InsufficientRights);
    }
    // I7: untrusted code may only run in a space with a single thread.
    // SAFETY: live address space.
    let a = unsafe { object::get::<AddressSpace>(sp.object) };
    let already_bound = sched::thread_space(th.object) == Some(sp.object);
    if !already_bound && a.untrusted_exec > 0 && a.bound_threads >= 1 {
        return Err(Error::WouldViolateIsolation);
    }
    sched::configure(th.object, object::obj_ref(sp.object), object::obj_ref(cs.object), fep, fbadge, prio as u8);
    Ok(())
}

fn thread_start(t: u64, thread: u64, rip: u64, rsp: u64, arg: u64) -> Result<(), Error> {
    let (_, th) = object::lookup(t, thread, Some(ObjType::Thread), Rights::WRITE)?;
    if sched::thread_space(th.object).is_none() || object::cspace_of(th.object).is_none() {
        return Err(Error::InvalidArgument);
    }
    if rip >= substrate_core::abi::USER_TOP || rsp >= substrate_core::abi::USER_TOP {
        return Err(Error::InvalidArgument);
    }
    let r = regs(th.object);
    *r = crate::cpu::Frame::zeroed();
    r.rip = rip;
    r.rsp = rsp;
    r.rdi = arg;
    r.rflags = 0x202;
    sched::make_ready(th.object);
    Ok(())
}

fn debug_exit(code: u64) -> Result<(), Error> {
    #[cfg(feature = "qemu-exit")]
    {
        use crate::qemu::{ExitCode, exit};
        exit(if code == 0 { ExitCode::Success } else { ExitCode::Failure })
    }
    #[cfg(not(feature = "qemu-exit"))]
    {
        let _ = code;
        Err(Error::InvalidSyscall)
    }
}

/// A CPU exception in user mode: deliver it to the thread's fault endpoint,
/// or stop the thread if it has none (spec §7.5). The system goes on.
pub fn user_fault(t: u64, vector: u64, error: u64) {
    let addr = if vector == 14 { crate::arch::read_cr2() } else { 0 };
    if !ipc::deliver_fault(t, vector, addr, error) {
        kprintln!(
            "substrate: thread {t:#x} stopped: {} at rip {:#x}, address {addr:#x} (no fault handler)",
            crate::cpu::exception_name(vector),
            regs(t).rip
        );
        sched::block(t, object::ThreadState::Inactive);
    }
}
