// SPDX-License-Identifier: MPL-2.0
//! DMA remapping with Intel VT-d (spec §5.7).
//!
//! With the IOMMU on, a PCI device can reach only memory mapped into the
//! `IoSpace` it is bound to; a device bound to none can reach nothing.
//! That is what lets a driver cell sit behind the address-space rung: its
//! device cannot be aimed at memory the cell holds no capability for.
//!
//! Structures (VT-d spec, legacy translation mode): a root table with one
//! entry per bus points to a context table with one entry per
//! device/function; a present context entry names a domain and its
//! second-level page tables, which live in the `IoSpace` object's own
//! pages (the cell pays for them). Root and context tables are substrate
//! memory: one page plus one page per bus that has a bound device.
//!
//! Limits of this version: one remapping unit (see `acpi::Dmar`), PCI
//! segment 0; a device outside that unit's scope cannot be bound; one device per
//! `IoSpace`; invalidation is global and synchronous through the register
//! interface (no queued invalidation); interrupt remapping is not
//! enabled, so a device can still raise any interrupt vector (MSI) it
//! is programmed with.

use crate::mm::{self, IOMMU_VIRT};
use crate::object::{self, ObjRef};
use crate::sync::SpinLock;
use crate::{acpi, kprintln};
use boot_abi::PAGE_SIZE;
use substrate_core::abi::{Error, perm};
use substrate_core::cap::{Cap, FRAME_DEVICE, ObjType};

// Register offsets.
const CAP: u64 = 0x08;
const ECAP: u64 = 0x10;
const GCMD: u64 = 0x18;
const GSTS: u64 = 0x1c;
const RTADDR: u64 = 0x20;
const CCMD: u64 = 0x28;

const GCMD_TE: u32 = 1 << 31;
const GCMD_SRTP: u32 = 1 << 30;
/// GSTS bits that are persistent state, as opposed to one-shot commands.
const GSTS_PERSISTENT: u32 = 0x96ff_ffff;

#[repr(C)]
pub struct IoSpace {
    pub hdr: object::ObjHeader,
    /// Root of the second-level tables (the object's second page).
    pub root: u64,
    pub pool_next: u64,
    pub pool_end: u64,
    pub domain: u16,
    /// Bound device as bus << 8 | devfn, or `UNBOUND`.
    pub bdf: u32,
}

pub const UNBOUND: u32 = u32::MAX;

struct Unit {
    dmar: acpi::Dmar,
    /// Page-table levels: 3 (39-bit) or 4 (48-bit).
    levels: u32,
    /// Byte offset of the IOTLB invalidation register.
    iotlb: u64,
    /// Page walks are not cache-coherent: flush written table lines.
    flush: bool,
    root_table: u64,
    next_domain: u16,
    max_domain: u32,
}

static UNIT: SpinLock<Option<Unit>> = SpinLock::new(None);
/// Physical address of the unit's registers, which no capability may map.
static REGISTERS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

fn r32(off: u64) -> u32 {
    // SAFETY: the register page is mapped uncached at IOMMU_VIRT by
    // `kernel_space::init` whenever a unit was found.
    unsafe { ((IOMMU_VIRT + off) as *const u32).read_volatile() }
}
fn r64(off: u64) -> u64 {
    // SAFETY: as above.
    unsafe { ((IOMMU_VIRT + off) as *const u64).read_volatile() }
}
fn w32(off: u64, v: u32) {
    // SAFETY: as above.
    unsafe { ((IOMMU_VIRT + off) as *mut u32).write_volatile(v) }
}
fn w64(off: u64, v: u64) {
    // SAFETY: as above.
    unsafe { ((IOMMU_VIRT + off) as *mut u64).write_volatile(v) }
}

fn spin_until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..10_000_000 {
        if done() {
            return;
        }
        core::hint::spin_loop();
    }
    panic!("iommu: timed out waiting for {what}");
}

fn command(bit: u32, status: u32) {
    let s = r32(GSTS) & GSTS_PERSISTENT;
    w32(GCMD, s | bit);
    spin_until("a global command", || r32(GSTS) & status != 0);
}

/// Writes back the cache line holding `phys` if the unit's page walks do
/// not snoop the CPU caches.
fn flush(u: &Unit, phys: u64) {
    if u.flush {
        // SAFETY: `phys` is direct-mapped RAM; clflush has no other effect.
        unsafe { core::arch::asm!("clflush [{}]", in(reg) object::ptr::<u8>(phys), options(nostack)) };
    }
}

fn invalidate_context() {
    w64(CCMD, 1 << 63 | 1 << 61); // ICC, global
    spin_until("context-cache invalidation", || r64(CCMD) & 1 << 63 == 0);
}

fn invalidate_iotlb(u: &Unit) {
    w64(u.iotlb + 8, 1 << 63 | 1 << 60 | 1 << 49 | 1 << 48); // IVT, global, drain
    spin_until("IOTLB invalidation", || r64(u.iotlb + 8) & 1 << 63 == 0);
}

/// Finds the unit, builds an empty root table and turns translation on, so
/// from here every device's DMA is blocked until it is bound.
pub fn init(dmar: Option<acpi::Dmar>) {
    let Some(d) = dmar else {
        kprintln!("iommu: none found; device DMA is NOT confined");
        return;
    };
    REGISTERS.store(d.register_base, core::sync::atomic::Ordering::Relaxed);
    let (cap, ecap) = (r64(CAP), r64(ECAP));
    let sagaw = (cap >> 8) & 0x1f;
    let levels = if sagaw & 4 != 0 {
        4
    } else if sagaw & 2 != 0 {
        3
    } else {
        kprintln!("iommu: no supported page-table depth (SAGAW {sagaw:#x}); DMA is NOT confined");
        return;
    };
    let iotlb = ((ecap >> 8) & 0x3ff) * 16;
    if iotlb + 16 > 2 * PAGE_SIZE {
        kprintln!("iommu: IOTLB registers outside the mapped window; DMA is NOT confined");
        return;
    }
    let root_table = mm::frames::alloc_zeroed_range(1).expect("iommu root table");
    let caching_mode = cap & 1 << 7 != 0;
    let u = Unit {
        dmar: d,
        levels,
        iotlb,
        flush: ecap & 1 == 0,
        root_table,
        // Domain 0 is reserved when caching mode is on; skip it always.
        next_domain: 1,
        max_domain: 1 << (4 + 2 * (cap & 7)),
    };
    w64(RTADDR, root_table);
    command(GCMD_SRTP, GCMD_SRTP);
    invalidate_context();
    invalidate_iotlb(&u);
    command(GCMD_TE, GCMD_TE);
    kprintln!(
        "iommu: VT-d unit at {:#x} ({} in total, {}), {}-level tables, {} domains{}; unbound devices have no DMA",
        d.register_base,
        d.units,
        if d.include_all { "all devices" } else { "listed devices" },
        levels,
        u.max_domain,
        if caching_mode { ", caching mode" } else { "" }
    );
    if d.rmrrs > 0 {
        kprintln!("iommu: the firmware lists {} reserved regions (RMRR); they are not mapped yet", d.rmrrs);
    }
    *UNIT.lock() = Some(u);
}

/// Whether `phys` is one of the unit's register pages.
pub fn owns(phys: u64) -> bool {
    let b = REGISTERS.load(core::sync::atomic::Ordering::Relaxed);
    b != 0 && (b..b + 2 * PAGE_SIZE).contains(&phys)
}

/// Reads 64-bit word `index` of a table page. Every table this module
/// touches is either substrate memory (root and context tables) or a
/// page of a live IoSpace object, reached through the direct map, and
/// only this module writes them.
fn get(table: u64, index: u64) -> u64 {
    // SAFETY: see above; `index` < 512 at every call site.
    unsafe { object::ptr::<u64>(table + index * 8).read() }
}

fn set(table: u64, index: u64, v: u64) {
    // SAFETY: as in `get`.
    unsafe { object::ptr::<u64>(table + index * 8).write(v) }
}

/// Prepares a new IoSpace object (zeroed pages at `phys`).
pub fn create(phys: u64, pages: u64) {
    // SAFETY: freshly created object.
    let s = unsafe { object::get::<IoSpace>(phys) };
    s.root = phys + PAGE_SIZE;
    s.pool_next = phys + 2 * PAGE_SIZE;
    s.pool_end = phys + pages * PAGE_SIZE;
    s.bdf = UNBOUND;
}

/// Points the device's context entry at the space's tables.
pub fn bind(space: u64, bdf: u32) -> Result<(), Error> {
    let mut guard = UNIT.lock();
    let u = guard.as_mut().ok_or(Error::NotSupported)?;
    // SAFETY: `space` is a live IoSpace.
    let s = unsafe { object::get::<IoSpace>(space) };
    if s.bdf != UNBOUND || bdf > 0xffff || u32::from(u.next_domain) >= u.max_domain {
        return Err(Error::InvalidArgument);
    }
    if !u.dmar.covers(bdf as u16) {
        return Err(Error::NotSupported); // not behind this unit
    }
    let (bus, devfn) = (u64::from(bdf >> 8), u64::from(bdf & 0xff));
    let mut ctx = get(u.root_table, bus * 2) & !0xfff;
    if ctx == 0 {
        ctx = mm::frames::alloc_zeroed_range(1).ok_or(Error::NotEnoughMemory)?;
        set(u.root_table, bus * 2, ctx | 1);
        flush(u, u.root_table + bus * 16);
    }
    if get(ctx, devfn * 2) & 1 != 0 {
        return Err(Error::SlotOccupied); // already bound elsewhere
    }
    let domain = u.next_domain;
    u.next_domain += 1;
    let aw = if u.levels == 4 { 2 } else { 1 };
    set(ctx, devfn * 2 + 1, aw | u64::from(domain) << 8);
    set(ctx, devfn * 2, s.root | 1); // present, translation type 0 (second level only)
    flush(u, ctx + devfn * 16);
    s.domain = domain;
    s.bdf = bdf;
    invalidate_context();
    invalidate_iotlb(u);
    Ok(())
}

/// Clears the device's context entry when its IoSpace dies.
pub fn destroy(space: u64) {
    let guard = UNIT.lock();
    let Some(u) = guard.as_ref() else { return };
    // SAFETY: the object is still intact while being finalised.
    let s = unsafe { object::get::<IoSpace>(space) };
    if s.bdf == UNBOUND {
        return;
    }
    let (bus, devfn) = (u64::from(s.bdf >> 8), u64::from(s.bdf & 0xff));
    let ctx = get(u.root_table, bus * 2) & !0xfff;
    set(ctx, devfn * 2, 0);
    set(ctx, devfn * 2 + 1, 0);
    flush(u, ctx + devfn * 16);
    s.bdf = UNBOUND;
    invalidate_context();
    invalidate_iotlb(u);
}

/// Maps `frame` at `iova` in the space. Records the mapping in the frame
/// capability like a CPU mapping (bit 4 marks it as I/O), so `unmap`,
/// `delete` and `revoke` remove it (I4 holds for DMA too).
pub fn map(space: u64, slot: substrate_core::cap::SlotRef, frame: Cap, iova: u64, perms: u64) -> Result<(), Error> {
    let guard = UNIT.lock();
    let u = guard.as_ref().ok_or(Error::NotSupported)?;
    if frame.aux[2] != 0 {
        return Err(Error::AlreadyMapped);
    }
    if frame.extra & FRAME_DEVICE != 0 || perms & !(perm::READ | perm::WRITE) != 0 || perms == 0 {
        return Err(Error::InvalidArgument);
    }
    let want = substrate_core::cap::Rights((perms & 3) as u8);
    if !frame.rights.contains(want) {
        return Err(Error::InsufficientRights);
    }
    if !iova.is_multiple_of(PAGE_SIZE) || iova >> (12 + 9 * u.levels) != 0 {
        return Err(Error::InvalidArgument);
    }
    // SAFETY: live IoSpace.
    let s = unsafe { object::get::<IoSpace>(space) };
    let mut table = s.root;
    for level in (1..u.levels).rev() {
        let i = (iova >> (12 + 9 * level)) & 511;
        let v = get(table, i);
        table = if v & 3 != 0 {
            v & 0x000f_ffff_ffff_f000
        } else {
            if s.pool_next >= s.pool_end {
                return Err(Error::NotEnoughMemory);
            }
            let t = s.pool_next; // zeroed at retype
            s.pool_next += PAGE_SIZE;
            set(table, i, t | 3);
            flush(u, table + i * 8);
            t
        };
    }
    let i = (iova >> 12) & 511;
    if get(table, i) != 0 {
        return Err(Error::AlreadyMapped);
    }
    set(table, i, frame.object | (perms & 3));
    flush(u, table + i * 8);
    invalidate_iotlb(u);
    let r = object::obj_ref(space);
    object::write_cap(slot, Cap { aux: [r.addr, r.id, iova | 1 | 4], ..frame });
    Ok(())
}

/// Removes an I/O mapping recorded in a frame capability.
pub fn unmap(space: ObjRef, iova: u64) {
    let Some(space) = space.live(ObjType::IoSpace) else { return };
    let guard = UNIT.lock();
    let Some(u) = guard.as_ref() else { return };
    // SAFETY: live IoSpace, no other reference held.
    let mut table = unsafe { object::get::<IoSpace>(space).root };
    for level in (1..u.levels).rev() {
        let v = get(table, (iova >> (12 + 9 * level)) & 511);
        if v & 3 == 0 {
            return;
        }
        table = v & 0x000f_ffff_ffff_f000;
    }
    let i = (iova >> 12) & 511;
    set(table, i, 0);
    flush(u, table + i * 8);
    invalidate_iotlb(u);
}
