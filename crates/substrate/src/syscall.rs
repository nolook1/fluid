// SPDX-License-Identifier: MPL-2.0
//! System-call dispatch (spec §7, ABI in `substrate_core::abi`).
//!
//! Every call resolves its capability arguments first and changes no state
//! when any check fails.

use crate::object::{self, AddressSpace, ObjRef, Tcb};
use crate::{ipc, irq, kprintln, sched, vspace};
use substrate_core::abi::{Error, sys};
use substrate_core::cap::{self, Cap, ObjType, Rights};

fn regs<'a>(t: u64) -> &'a mut crate::cpu::Frame {
    // SAFETY: `t` is the live, current thread.
    unsafe { &mut object::get::<Tcb>(t).regs }
}

pub fn dispatch(t: u64) {
    let r = *regs(t);
    let (a0, a1, a2, a3, a4) = (r.rdi, r.rsi, r.rdx, r.r10, r.r8);
    // A windowed call resolves every slot in one of the thread's windows
    // (see `object::own_slot`); a thread without that window cannot make
    // one.
    let windowed = r.rax & sys::WINDOWED != 0;
    let nr = if windowed { r.rax & 0xff } else { r.rax };
    {
        // SAFETY: `t` is the live, current thread.
        let th = unsafe { object::get::<Tcb>(t) };
        let k = r.rax >> 16 & 0xffff;
        th.windowed = if windowed { k + 1 } else { 0 };
        if windowed && k >= th.window.2 {
            th.windowed = 0;
            regs(t).rax = Error::InvalidSyscall as u64;
            return;
        }
    }
    let result = match nr {
        sys::DEBUG_PRINT => debug_print(t, a0, a1),
        sys::CALL => endpoint(t, a0, Rights::WRITE).map(|(e, c)| ipc::send(t, e, c.badge, grants(&c), true)),
        sys::SEND => endpoint(t, a0, Rights::WRITE).map(|(e, c)| ipc::send(t, e, c.badge, grants(&c), false)),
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
            // Memory: its size and how much has been carved out of it.
            if c.kind == ObjType::Memory {
                out.r10 = c.extra;
                out.r8 = c.aux[0];
                out.r9 = crate::mm::frames::total() << 32 | crate::mm::frames::free_count();
            }
            // An MSI interrupt: what the driver programs into its device.
            if c.kind == ObjType::Interrupt
                && let Some(v) = irq::msi_vector(c.object as u32)
            {
                out.r10 = crate::apic::msi_address();
                out.r8 = v;
            }
        }),
        sys::SET_IPC_BUFFER => set_ipc_buffer(t, a0, a1),
        sys::PORT_IN => ports(t, a0, a1, a2).map(|(p, w)| regs(t).rdi = irq::port_in(p, w)),
        sys::PORT_OUT => ports(t, a0, a1, a2).map(|(p, w)| irq::port_out(p, w, a3)),
        sys::PORTS_SPLIT => ports_split(t, a0, a1, a2, a3, a4),
        sys::DEVICE_FRAME => device_frame(t, a0, a1, a2, a3),
        sys::FRAME_PHYS => {
            object::lookup(t, a0, Some(ObjType::Frame), Rights::NONE).map(|(_, c)| regs(t).rdi = c.object)
        }
        sys::IRQ_CREATE => irq_create(t, a0, a1, a2, a3, a4),
        sys::PROTECT => {
            object::lookup(t, a0, Some(ObjType::Frame), Rights::NONE).and_then(|(_, c)| vspace::protect(c, a1))
        }
        sys::THREAD_READ_REGISTERS => other_thread(t, a0).and_then(|th| thread_registers(t, th, false)),
        sys::THREAD_WRITE_REGISTERS => other_thread(t, a0).and_then(|th| thread_registers(t, th, true)),
        sys::THREAD_ABANDON_REPLY => other_thread(t, a0).map(ipc::abandon_reply),
        sys::TSC_KHZ if a0 == 2 => {
            // SAFETY: `t` is the live, current thread.
            let last = unsafe { object::get::<Tcb>(t).last_reply };
            (regs(t).rdi, regs(t).rsi) = last;
            Ok(())
        }
        sys::TSC_KHZ if a0 == 1 => {
            regs(t).rdi = crate::timer::ticks();
            regs(t).rsi = crate::timer::wakeups();
            Ok(())
        }
        sys::TSC_KHZ => {
            regs(t).rdi = crate::apic::tsc_khz();
            Ok(())
        }
        sys::IOSPACE_BIND => object::lookup(t, a1, Some(ObjType::DmaControl), Rights::NONE).and_then(|_| {
            let (_, s) = object::lookup(t, a0, Some(ObjType::IoSpace), Rights::WRITE)?;
            crate::iommu::bind(s.object, a2 as u32)
        }),
        sys::IOSPACE_MAP => object::lookup(t, a0, Some(ObjType::IoSpace), Rights::WRITE).and_then(|(_, s)| {
            let (slot, f) = object::lookup(t, a1, Some(ObjType::Frame), Rights::NONE)?;
            crate::iommu::map(s.object, slot, f, a2, a3)
        }),
        sys::IRQ_BIND => irq_bind(t, a0, a1),
        sys::VOUCH => vouch(t, a0, a1, a2, a3),
        sys::PAGE_BITS => page_bits(t, a0, a1),
        sys::NOTE_BIND => match a0 {
            0 => ipc::bind_note(t, 0),
            _ => object::lookup(t, a0, Some(ObjType::Notification), Rights::READ)
                .and_then(|(_, c)| ipc::bind_note(t, c.object)),
        },
        // Only from outside a window: a windowed thread cannot widen it.
        sys::THREAD_WINDOW if !windowed => other_thread(t, a0).map(|th| {
            // SAFETY: `th` is a live thread.
            unsafe { object::get::<Tcb>(th).window = (a1, a2, a3) };
        }),
        sys::IRQ_ACK => {
            object::lookup(t, a0, Some(ObjType::Interrupt), Rights::NONE).map(|(_, c)| irq::ack(c.object as u32))
        }
        _ => Err(Error::InvalidSyscall),
    };
    match result {
        // Blocking calls set the result when they complete.
        Ok(()) if blocks(nr) => {}
        Ok(()) => regs(t).rax = Error::Ok as u64,
        Err(e) => regs(t).rax = e as u64,
    }
}

fn grants(c: &Cap) -> bool {
    c.rights.contains(Rights::GRANT)
}

/// Places a derived copy of `cap` (held in `src`) in empty slot `dst`,
/// taking an object reference. Memory capabilities are never copied.
pub fn copy_cap(src: cap::SlotRef, c: Cap, dst: cap::SlotRef) -> bool {
    if !copyable(c.kind) || object::read_cap(dst).is_some() {
        return false;
    }
    if cap::derive(&mut object::Slots, src, dst, c.rights, None).is_err() {
        return false;
    }
    take_ref(&c);
    true
}

/// Memory (shared watermark) and Interrupt (one owner per line)
/// capabilities are moved, never copied.
fn copyable(k: ObjType) -> bool {
    !matches!(k, ObjType::Memory | ObjType::Interrupt)
}

/// Objects with a header count the capabilities that name them.
fn take_ref(c: &Cap) {
    if object::has_header(c.kind) {
        // SAFETY: the source capability keeps the object alive.
        unsafe { (*object::header(c.object)).refs += 1 };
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
        12 => ObjType::IoSpace,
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
    if !copyable(scap.kind) {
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
    take_ref(&new);
    Ok(())
}

/// Spec I7, O1: only the holder of the `CodeSigning` capability may mark
/// code as trusted.
fn vouch(t: u64, signing: u64, frame: u64, dest_table: u64, dest_index: u64) -> Result<(), Error> {
    object::lookup(t, signing, Some(ObjType::CodeSigning), Rights::NONE)?;
    let (sslot, _) = object::lookup(t, frame, Some(ObjType::Frame), Rights::NONE)?;
    let (_, tcap) = object::lookup(t, dest_table, Some(ObjType::CapTable), Rights::WRITE)?;
    let dest = object::slot_ref(tcap.object, dest_index).ok_or(Error::InvalidArgument)?;
    let new = cap::vouch(&mut object::Slots, sslot, dest).map_err(|e| match e {
        cap::CapError::SlotOccupied => Error::SlotOccupied,
        cap::CapError::InsufficientRights => Error::InsufficientRights,
        _ => Error::InvalidArgument,
    })?;
    take_ref(&new);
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
    let fpu = prio & substrate_core::abi::THREAD_FPU != 0;
    let prio = prio & 0xff;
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
    sched::configure(th.object, object::obj_ref(sp.object), object::obj_ref(cs.object), fep, fbadge, prio as u8, fpu);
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
    // SAFETY: a live thread (looked up above). A fresh start: every key allowed, and no fault
    // pending (a thread restarted while its fault message waited for a
    // reply would otherwise send that message as its next call).
    unsafe {
        let tcb = object::get::<Tcb>(th.object);
        tcb.pkru = 0;
        tcb.is_fault = false;
    }
    sched::fpu_reset(th.object);
    r.rip = rip;
    r.rsp = rsp;
    r.rdi = arg;
    r.rflags = 0x202;
    sched::make_ready(th.object);
    Ok(())
}

/// A thread other than the caller, through a capability with Write.
fn other_thread(t: u64, idx: u64) -> Result<u64, Error> {
    let (_, th) = object::lookup(t, idx, Some(ObjType::Thread), Rights::WRITE)?;
    if th.object == t { Err(Error::InvalidArgument) } else { Ok(th.object) }
}

/// Copies a stopped thread's user registers to or from the caller's IPC
/// buffer, words 0..19: rax rbx rcx rdx rsi rdi rbp r8–r15 rip rsp rflags.
/// Writing cannot change privilege: segments are not touched, and only
/// the status flags, TF and DF are taken from `rflags` (IF stays set,
/// IOPL stays 0).
fn thread_registers(t: u64, th: u64, write: bool) -> Result<(), Error> {
    let buf = object::ipc_buffer(t).ok_or(Error::InvalidArgument)?;
    let r = regs(th);
    let fields: [&mut u64; 18] = [
        &mut r.rax,
        &mut r.rbx,
        &mut r.rcx,
        &mut r.rdx,
        &mut r.rsi,
        &mut r.rdi,
        &mut r.rbp,
        &mut r.r8,
        &mut r.r9,
        &mut r.r10,
        &mut r.r11,
        &mut r.r12,
        &mut r.r13,
        &mut r.r14,
        &mut r.r15,
        &mut r.rip,
        &mut r.rsp,
        &mut r.rflags,
    ];
    if write {
        let (rip, rsp) = (buf.words[15], buf.words[16]);
        if rip >= substrate_core::abi::USER_TOP || rsp >= substrate_core::abi::USER_TOP {
            return Err(Error::InvalidArgument);
        }
        for (i, f) in fields.into_iter().enumerate() {
            *f = buf.words[i];
        }
        // Carry, parity, adjust, zero, sign, trap, direction, overflow; IF on.
        r.rflags = (r.rflags & 0xdd5) | 0x202;
    } else {
        for (i, f) in fields.into_iter().enumerate() {
            buf.words[i] = *f;
        }
    }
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

fn set_ipc_buffer(t: u64, thread: u64, frame: u64) -> Result<(), Error> {
    let (_, th) = object::lookup(t, thread, Some(ObjType::Thread), Rights::WRITE)?;
    let (fslot, fcap) = object::lookup(t, frame, Some(ObjType::Frame), Rights::READ.union(Rights::WRITE))?;
    if fcap.extra & cap::FRAME_DEVICE != 0 {
        return Err(Error::InvalidArgument);
    }
    let slot = object::ipc_buffer_slot(th.object);
    if let Ok(old) = cap::delete(&mut object::Slots, slot) {
        object::cap_removed(old);
    }
    if copy_cap(fslot, fcap, slot) { Ok(()) } else { Err(Error::InvalidArgument) }
}

fn ports(t: u64, idx: u64, port: u64, width: u64) -> Result<(u16, u64), Error> {
    let (_, c) = object::lookup(t, idx, Some(ObjType::IoPorts), Rights::NONE)?;
    if !irq::port_allowed(c.object, c.extra, port, width) {
        return Err(Error::InsufficientRights);
    }
    Ok((port as u16, width))
}

fn ports_split(t: u64, idx: u64, first: u64, count: u64, table: u64, index: u64) -> Result<(), Error> {
    let (src, c) = object::lookup(t, idx, Some(ObjType::IoPorts), Rights::NONE)?;
    if first < c.object || first.checked_add(count).is_none_or(|e| e > c.object + c.extra) || count == 0 {
        return Err(Error::InvalidArgument);
    }
    let (_, tc) = object::lookup(t, table, Some(ObjType::CapTable), Rights::WRITE)?;
    let dst = object::slot_ref(tc.object, index).ok_or(Error::InvalidArgument)?;
    let new = Cap { extra: count, aux: [0; 3], ..Cap::new(ObjType::IoPorts, first, c.rights) };
    cap::insert_child(&mut object::Slots, src, dst, new).map_err(|_| Error::SlotOccupied)
}

fn device_frame(t: u64, idx: u64, phys: u64, table: u64, index: u64) -> Result<(), Error> {
    let (src, c) = object::lookup(t, idx, Some(ObjType::DeviceMemory), Rights::NONE)?;
    if phys < c.object || phys >= c.object + c.extra || !irq::device_frame_allowed(phys) {
        return Err(Error::InvalidArgument);
    }
    let (_, tc) = object::lookup(t, table, Some(ObjType::CapTable), Rights::WRITE)?;
    let dst = object::slot_ref(tc.object, index).ok_or(Error::InvalidArgument)?;
    let new = Cap { extra: cap::FRAME_DEVICE, ..Cap::new(ObjType::Frame, phys, Rights::READ.union(Rights::WRITE)) };
    cap::insert_child(&mut object::Slots, src, dst, new).map_err(|_| Error::SlotOccupied)?;
    // A driver has the display now: the boot console stops drawing on it.
    crate::fbcon::release(phys);
    Ok(())
}

fn irq_create(t: u64, ctl: u64, line: u64, flags: u64, table: u64, index: u64) -> Result<(), Error> {
    let (src, _) = object::lookup(t, ctl, Some(ObjType::InterruptControl), Rights::NONE)?;
    let (_, tc) = object::lookup(t, table, Some(ObjType::CapTable), Rights::WRITE)?;
    let dst = object::slot_ref(tc.object, index).ok_or(Error::InvalidArgument)?;
    if object::read_cap(dst).is_some() {
        return Err(Error::SlotOccupied);
    }
    let input = if flags & 2 != 0 { irq::claim_msi() } else { irq::claim(line as u32, flags & 1 != 0) }
        .ok_or(Error::InvalidArgument)?;
    let new = Cap::new(ObjType::Interrupt, input as u64, Rights::ALL);
    cap::insert_child(&mut object::Slots, src, dst, new).map_err(|_| Error::SlotOccupied)
}

fn irq_bind(t: u64, irq_idx: u64, note: u64) -> Result<(), Error> {
    let (_, i) = object::lookup(t, irq_idx, Some(ObjType::Interrupt), Rights::NONE)?;
    let (_, n) = object::lookup(t, note, Some(ObjType::Notification), Rights::WRITE)?;
    irq::bind(i.object as u32, object::obj_ref(n.object), if n.badge == 0 { 1 } else { n.badge });
    Ok(())
}

/// `page_bits`: checks every slot first (so a bad one changes nothing),
/// then reads and clears.
fn page_bits(t: u64, first: u64, count: u64) -> Result<(), Error> {
    if count == 0 || count > 64 || first.checked_add(count).is_none() {
        return Err(Error::InvalidArgument);
    }
    for i in 0..count {
        object::lookup(t, first + i, Some(ObjType::Frame), Rights::READ)?;
    }
    let (mut accessed, mut dirty) = (0u64, 0u64);
    for i in 0..count {
        let (_, c) = object::lookup(t, first + i, Some(ObjType::Frame), Rights::READ)?;
        let (a, d) = vspace::page_bits(&c);
        accessed |= (a as u64) << i;
        dirty |= (d as u64) << i;
    }
    let out = regs(t);
    out.rdi = accessed;
    out.rsi = dirty;
    Ok(())
}
