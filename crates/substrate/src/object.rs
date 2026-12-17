// SPDX-License-Identifier: MPL-2.0
//! Kernel objects (spec §3) and capability storage.
//!
//! Every object except `Frame` starts with an [`ObjHeader`] in its first
//! page. Objects are identified by physical address; because memory can be
//! reused after a `Memory` capability is revoked, long-lived kernel
//! references (a thread's address space, a fault endpoint, a pending reply)
//! are stored as [`ObjRef`] = (address, unique id) and checked before use.
//! A stale reference is treated as "object gone", never dereferenced as the
//! wrong type.
//!
//! All raw memory access to objects goes through [`ptr`], the one place
//! that turns a physical address into a pointer.

use crate::cpu::Frame;
use boot_abi::{DIRECT_MAP_BASE, PAGE_SIZE};
use core::mem::size_of;
use core::sync::atomic::{AtomicU64, Ordering};
use substrate_core::abi::Error;
use substrate_core::cap::{self, Cap, ObjType, Rights, Slot, SlotRef, SlotStore};

/// Common prefix of every kernel object.
#[repr(C)]
pub struct ObjHeader {
    pub kind: u8,
    _pad: [u8; 3],
    /// Number of capabilities naming this object.
    pub refs: u32,
    /// Unique for the lifetime of the system; 0 = destroyed.
    pub id: u64,
    /// Size in pages.
    pub pages: u64,
    /// Link in the destruction work list.
    pub next_dead: u64,
}

/// A checked reference: valid only while the object at `addr` still has
/// identity `id`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct ObjRef {
    pub addr: u64,
    pub id: u64,
}

impl ObjRef {
    pub const NONE: ObjRef = ObjRef { addr: 0, id: 0 };

    /// The object's address if it still exists with this identity and kind.
    pub fn live(&self, kind: ObjType) -> Option<u64> {
        if self.addr == 0 {
            return None;
        }
        let h = header(self.addr);
        // SAFETY: `addr` was a kernel object of ours; its first page is RAM
        // in the direct map whatever it holds now, and reading the header
        // words is harmless. Identity and kind are both checked.
        let (id, k) = unsafe { ((*h).id, (*h).kind) };
        (id == self.id && k == kind as u8).then_some(self.addr)
    }
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Pointer to a `T` at physical address `phys` through the direct map.
pub fn ptr<T>(phys: u64) -> *mut T {
    debug_assert!(phys != 0 && phys.is_multiple_of(align_of::<T>() as u64));
    (DIRECT_MAP_BASE + phys) as *mut T
}

pub fn header(phys: u64) -> *mut ObjHeader {
    ptr(phys)
}

pub fn obj_ref(phys: u64) -> ObjRef {
    // SAFETY: callers pass the address of a live object.
    ObjRef { addr: phys, id: unsafe { (*header(phys)).id } }
}

// ------------------------------------------------------------ cap storage

pub const SLOT_BYTES: u64 = size_of::<Slot>() as u64;
const _: () = assert!(size_of::<ObjHeader>() as u64 <= SLOT_BYTES, "header must fit in slot 0");

/// Slots of all capability tables, addressed by physical address.
pub struct Slots;

impl SlotStore for Slots {
    fn slot(&self, r: SlotRef) -> &Slot {
        // SAFETY: slot references are only ever formed by `slot_ref` from a
        // live CapTable and an in-range index, or read from CDT links that
        // `substrate_core::cap` keeps consistent.
        unsafe { &*ptr::<Slot>(r) }
    }
    fn slot_mut(&mut self, r: SlotRef) -> &mut Slot {
        // SAFETY: as above; the substrate is single-threaded with
        // interrupts masked, so no other reference is live.
        unsafe { &mut *ptr::<Slot>(r) }
    }
}

/// Number of usable slots in a capability table.
pub fn table_slots(table: u64) -> u64 {
    // SAFETY: `table` is a live CapTable.
    let pages = unsafe { (*header(table)).pages };
    pages * PAGE_SIZE / SLOT_BYTES - 1
}

/// The slot at `index` (1-based) of a capability table.
pub fn slot_ref(table: u64, index: u64) -> Option<SlotRef> {
    (index >= 1 && index <= table_slots(table)).then(|| table + index * SLOT_BYTES)
}

pub fn read_cap(r: SlotRef) -> Option<Cap> {
    Slots.slot(r).cap
}

pub fn write_cap(r: SlotRef, cap: Cap) {
    Slots.slot_mut(r).cap = Some(cap);
}

// ------------------------------------------------------------ object types

#[repr(C)]
pub struct Endpoint {
    pub hdr: ObjHeader,
    /// Threads waiting on this endpoint, all senders or all receivers.
    pub head: u64,
    pub tail: u64,
    pub waiting: u8,
}

pub const EP_IDLE: u8 = 0;
pub const EP_SENDERS: u8 = 1;
pub const EP_RECEIVERS: u8 = 2;

#[repr(C)]
pub struct Notification {
    pub hdr: ObjHeader,
    pub bits: u64,
    /// Thread blocked in `wait`, or 0.
    pub waiter: u64,
    /// The thread bound to it (`NOTE_BIND`), or 0: a signal also ends
    /// that thread's `recv` (0.3.0).
    pub bound: u64,
}

#[repr(C)]
pub struct AddressSpace {
    pub hdr: ObjHeader,
    /// Physical address of the PML4 (the object's second page).
    pub root: u64,
    /// Next unused page-table frame of this object, and the end.
    pub pool_next: u64,
    pub pool_end: u64,
    /// Threads bound to this space (spec I7: an approximation of "cells").
    pub bound_threads: u64,
    /// Executable mappings of frames without the `Trusted` flag.
    pub untrusted_exec: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum ThreadState {
    Inactive = 0,
    Ready = 1,
    Running = 2,
    BlockedSend = 3,
    BlockedRecv = 4,
    BlockedReply = 5,
    BlockedWait = 6,
}

#[repr(C)]
pub struct Tcb {
    pub hdr: ObjHeader,
    pub regs: Frame,
    /// The thread's PKRU (protection-key rights), saved and restored with
    /// its registers when keys are on. Zero (every key allowed) at start.
    pub pkru: u64,
    pub state: ThreadState,
    pub prio: u8,
    /// Set while blocked sending a `call` (expects a reply).
    pub is_call: bool,
    /// Set while the pending outgoing message is a fault message.
    pub is_fault: bool,
    pub space: ObjRef,
    pub cspace: ObjRef,
    pub fault_ep: ObjRef,
    pub fault_badge: u64,
    /// Badge of the endpoint capability used for a pending send.
    pub send_badge: u64,
    /// Queue links (ready queue or endpoint queue) and the object waited on.
    pub next: u64,
    pub prev: u64,
    pub blocked_on: u64,
    /// The caller waiting for this thread's reply.
    pub reply_to: ObjRef,
    /// Fault message: label, then four words.
    pub fault_msg: [u64; 5],
    /// Whether the pending send may transfer capabilities.
    pub send_grant: bool,
    /// A copy of the IPC buffer's frame capability, held by the thread
    /// itself. When the frame is revoked this slot empties, so the substrate
    /// can never write into memory that has been reused.
    pub ipc_buffer: Slot,
    /// The passport of the request this thread is working on (see
    /// `substrate_core::passport`); zero when none.
    pub passport: substrate_core::abi::Passport,
    /// TSC when the thread last entered user mode, for charging its
    /// running time to its passport's energy budget (Phase 10).
    pub ran_since: u64,
    /// The energy budget left and the flags of the request the last reply
    /// to this thread answered (Phase 10; `TSC_KHZ` with 2 reads them).
    pub last_reply: (u64, u64),
    /// The thread's slot windows, `(first, size, count)`
    /// (`THREAD_WINDOW`), and the window of its current system call plus
    /// one (0 for none): then every slot it names, sends from or receives
    /// into is in that window. It stays set while the call blocks, so a
    /// message delivered later lands in the window too.
    pub window: (u64, u64, u64),
    pub windowed: u64,
    /// May use the x87/SSE registers (`abi::THREAD_FPU`, 0.2.0), and
    /// their saved values while it does not run (see `sched::fpu_switch`).
    pub fpu: bool,
    pub fpu_state: crate::arch::FpuState,
    /// The notification bound to this thread (`NOTE_BIND`, 0.3.0), or 0:
    /// a `recv` also returns when it is signalled.
    pub bound_note: u64,
}

/// Slot reference of a thread's embedded IPC-buffer slot.
pub fn ipc_buffer_slot(tcb: u64) -> SlotRef {
    tcb + core::mem::offset_of!(Tcb, ipc_buffer) as u64
}

/// The thread's IPC buffer, if it has one.
pub fn ipc_buffer<'a>(tcb: u64) -> Option<&'a mut substrate_core::abi::IpcBuffer> {
    let cap = read_cap(ipc_buffer_slot(tcb))?;
    // SAFETY: the embedded capability keeps naming a live frame (it is
    // deleted with its ancestors), and the frame is a whole page of RAM.
    Some(unsafe { get::<substrate_core::abi::IpcBuffer>(cap.object) })
}

const _: () = assert!(size_of::<Tcb>() as u64 <= PAGE_SIZE);
const _: () = assert!(size_of::<Endpoint>() as u64 <= PAGE_SIZE);

/// Pages an object of `kind` occupies for a requested `size`.
pub fn object_pages(kind: ObjType, size: u64) -> Option<u64> {
    match kind {
        ObjType::Frame | ObjType::Thread | ObjType::Endpoint | ObjType::Notification => Some(1),
        // Header, PML4 and at least one page-table frame.
        ObjType::AddressSpace => (3..=512).contains(&size).then_some(size),
        // Header, root table and at least one more table.
        ObjType::IoSpace => (3..=64).contains(&size).then_some(size),
        ObjType::CapTable => (1..=256).contains(&size).then_some(size),
        ObjType::Memory => (size >= 1).then_some(size),
        _ => None,
    }
}

/// Initialises a new object in zeroed memory at `phys` and returns its
/// capability (refcount 1). For `Memory`, `phys` is the start of the range.
pub fn create(kind: ObjType, phys: u64, pages: u64) -> Cap {
    // SAFETY: the caller hands over `pages` zeroed pages at `phys` that no
    // other object or mapping uses (they come from a Memory watermark or
    // the boot frame allocator).
    unsafe {
        let mut cap = Cap::new(kind, phys, Rights::ALL);
        match kind {
            ObjType::Frame => return Cap { rights: Rights::READ.union(Rights::WRITE).union(Rights::EXECUTE), ..cap },
            ObjType::Memory => {
                cap.extra = pages * PAGE_SIZE;
                return cap;
            }
            _ => {}
        }
        let h = header(phys);
        (*h).kind = kind as u8;
        (*h).refs = 1;
        (*h).id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        (*h).pages = pages;
        if kind == ObjType::AddressSpace {
            let a = ptr::<AddressSpace>(phys);
            (*a).root = phys + PAGE_SIZE;
            (*a).pool_next = phys + 2 * PAGE_SIZE;
            (*a).pool_end = phys + pages * PAGE_SIZE;
            // Share the kernel half.
            let pml4 = ptr::<u64>((*a).root);
            for (i, e) in crate::mm::kernel_space::upper_half().iter().enumerate() {
                pml4.add(256 + i).write(*e);
            }
        }
        if kind == ObjType::IoSpace {
            crate::iommu::create(phys, pages);
        }
        cap.extra = pages;
        cap
    }
}

/// Zeroes `pages` pages at `phys`.
pub fn zero(phys: u64, pages: u64) {
    // SAFETY: callers pass memory they own (fresh from a Memory watermark).
    unsafe { core::ptr::write_bytes(ptr::<u8>(phys), 0, (pages * PAGE_SIZE) as usize) };
}

// ------------------------------------------------------------ lifetime

/// Objects whose last capability is gone, waiting to be finalised.
static DEAD: AtomicU64 = AtomicU64::new(0);

/// Whether objects of this kind start with an [`ObjHeader`] (and so are
/// reference-counted). Frames, memory, ports and device memory are plain
/// ranges.
pub fn has_header(kind: ObjType) -> bool {
    !matches!(
        kind,
        ObjType::Frame
            | ObjType::Memory
            | ObjType::IoPorts
            | ObjType::DeviceMemory
            | ObjType::Interrupt
            | ObjType::InterruptControl
            | ObjType::DmaControl
            | ObjType::CodeSigning
    )
}

/// Called whenever a capability leaves the system (delete or revoke).
/// Undoes per-capability state and drops the object reference.
pub fn cap_removed(cap: Cap) {
    match cap.kind {
        ObjType::Frame => crate::vspace::unmap_cap_state(&cap),
        ObjType::Interrupt => crate::irq::release(cap.object as u32),
        k if !has_header(k) => {}
        _ => {
            let h = header(cap.object);
            // SAFETY: a capability keeps its object alive, so the header is
            // valid until the reference below is dropped.
            unsafe {
                (*h).refs -= 1;
                if (*h).refs == 0 {
                    (*h).next_dead = DEAD.load(Ordering::Relaxed);
                    DEAD.store(cap.object, Ordering::Relaxed);
                }
            }
        }
    }
}

/// Finalises every dead object. Iterative, so destroying a capability table
/// full of capabilities to other tables cannot overflow the kernel stack.
pub fn reap() {
    loop {
        let obj = DEAD.load(Ordering::Relaxed);
        if obj == 0 {
            break;
        }
        // SAFETY: objects on the dead list are still intact (only their
        // identity is cleared at the end of this iteration).
        let (kind, next) = unsafe { ((*header(obj)).kind, (*header(obj)).next_dead) };
        DEAD.store(next, Ordering::Relaxed);
        match kind {
            k if k == ObjType::Thread as u8 => crate::sched::destroy_thread(obj),
            k if k == ObjType::Endpoint as u8 => crate::ipc::destroy_endpoint(obj),
            k if k == ObjType::Notification as u8 => crate::ipc::destroy_notification(obj),
            k if k == ObjType::AddressSpace as u8 => crate::vspace::destroy_space(obj),
            k if k == ObjType::IoSpace as u8 => crate::iommu::destroy(obj),
            k if k == ObjType::CapTable as u8 => {
                for i in 1..=table_slots(obj) {
                    let r = obj + i * SLOT_BYTES;
                    if let Ok(c) = cap::delete(&mut Slots, r) {
                        cap_removed(c);
                    }
                }
            }
            _ => {}
        }
        // SAFETY: as above.
        unsafe {
            (*header(obj)).id = 0;
            (*header(obj)).kind = 0;
        }
    }
}

// ------------------------------------------------------------ cap lookup

/// Looks up capability `index` in thread `tcb`'s table, checking its kind
/// and rights.
pub fn lookup(tcb: u64, index: u64, kind: Option<ObjType>, rights: Rights) -> Result<(SlotRef, Cap), Error> {
    let table = cspace_of(tcb).ok_or(Error::InvalidCap)?;
    let r = slot_ref(table, own_slot(tcb, index).ok_or(Error::InvalidCap)?).ok_or(Error::InvalidCap)?;
    let cap = read_cap(r).ok_or(Error::InvalidCap)?;
    if kind.is_some_and(|k| k != cap.kind) {
        return Err(Error::InvalidCap);
    }
    if !cap.rights.contains(rights) {
        return Err(Error::InsufficientRights);
    }
    Ok((r, cap))
}

/// The table slot that slot `index` of thread `tcb` names: itself, or in
/// a windowed system call the slot of the thread's window (`None` outside).
pub fn own_slot(tcb: u64, index: u64) -> Option<u64> {
    // SAFETY: `tcb` is a live thread.
    let t = unsafe { &*ptr::<Tcb>(tcb) };
    match t.windowed {
        0 => Some(index),
        k => substrate_core::abi::thread_window_slot(t.window, k - 1, index),
    }
}

pub fn cspace_of(tcb: u64) -> Option<u64> {
    // SAFETY: `tcb` is a live thread.
    unsafe { (*ptr::<Tcb>(tcb)).cspace.live(ObjType::CapTable) }
}

/// Reads object kind `T` from a capability that was just looked up.
///
/// # Safety
/// `phys` must be a live object of type `T` and no other reference to it
/// may be in use while the returned one is.
pub unsafe fn get<'a, T>(phys: u64) -> &'a mut T {
    // SAFETY: forwarded to the caller.
    unsafe { &mut *ptr::<T>(phys) }
}
