// SPDX-License-Identifier: MPL-2.0
//! Interrupt objects (spec §7.6) and device access: I/O ports and device
//! memory. An `Interrupt` capability names one I/O APIC input; binding it
//! to a notification makes each interrupt a `signal`. The input stays
//! masked from delivery until the driver acknowledges it, so a level-
//! triggered device cannot storm the CPU.
//!
//! Message-signalled interrupts (Phase 10) use inputs `MAX_GSI..` and the
//! vectors from `apic::MSI_BASE`. They are edge-triggered and cannot be
//! masked here (the device's own MSI-X vector control does that); each
//! one is a `signal`, which coalesces. Without interrupt remapping a
//! device can write any vector, so an MSI capability confines the
//! driver's intent, not a malicious device (see `iommu`).

use crate::apic::{self, MAX_GSI};
use crate::object::{self, ObjRef};
use crate::sync::SpinLock;
use boot_abi::{BootInfo, MemoryRegion, PAGE_SIZE, RegionKind};
use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};
use substrate_core::cap::ObjType;

#[derive(Clone, Copy)]
struct Line {
    claimed: bool,
    note: ObjRef,
    badge: u64,
}

const FREE: Line = Line { claimed: false, note: ObjRef::NONE, badge: 0 };
const INPUTS: usize = MAX_GSI + apic::MSI_COUNT;
static LINES: SpinLock<[Line; INPUTS]> = SpinLock::new([FREE; INPUTS]);

/// The boot memory map, kept to refuse device frames over RAM.
static MAP: AtomicPtr<MemoryRegion> = AtomicPtr::new(core::ptr::null_mut());
static MAP_LEN: AtomicUsize = AtomicUsize::new(0);

pub fn init(info: &BootInfo) {
    MAP.store(info.memory_map as *mut MemoryRegion, Ordering::Relaxed);
    MAP_LEN.store(info.memory_map_len as usize, Ordering::Relaxed);
}

/// Claims an input for a new `Interrupt` capability. Returns the input.
pub fn claim(line: u32, isa: bool) -> Option<u32> {
    let (input, low, level) = apic::resolve(line, isa)?;
    let mut lines = LINES.lock();
    let l = &mut lines[input as usize];
    if l.claimed {
        return None;
    }
    *l = Line { claimed: true, note: ObjRef::NONE, badge: 0 };
    drop(lines);
    apic::route(input, low, level, true);
    Some(input)
}

/// Claims a free MSI input. Returns the input; its vector is
/// [`msi_vector`].
pub fn claim_msi() -> Option<u32> {
    let mut lines = LINES.lock();
    let m = (MAX_GSI..INPUTS).find(|&i| !lines[i].claimed)?;
    lines[m] = Line { claimed: true, note: ObjRef::NONE, badge: 0 };
    Some(m as u32)
}

/// The MSI data word (the vector) for an MSI input, or `None` for an
/// I/O APIC input.
pub fn msi_vector(input: u32) -> Option<u64> {
    let m = (input as usize).checked_sub(MAX_GSI).filter(|&m| m < apic::MSI_COUNT)?;
    Some(u64::from(apic::MSI_BASE) + m as u64)
}

/// The capability for `input` was deleted.
pub fn release(input: u32) {
    if let Some(l) = LINES.lock().get_mut(input as usize) {
        *l = FREE;
    }
    if (input as usize) < MAX_GSI {
        apic::set_masked(input, true);
    }
}

/// Binds an input to a notification and unmasks it.
pub fn bind(input: u32, note: ObjRef, badge: u64) {
    let mut lines = LINES.lock();
    let l = &mut lines[input as usize];
    l.note = note;
    l.badge = badge;
    drop(lines);
    if (input as usize) < MAX_GSI {
        apic::set_masked(input, false);
    }
}

pub fn ack(input: u32) {
    if (input as usize) < MAX_GSI {
        apic::set_masked(input, false);
    }
}

/// Called from the interrupt entry for vectors `IRQ_BASE..IRQ_BASE + 24`.
pub fn handle(vector: u64) {
    let input = (vector - apic::IRQ_BASE as u64) as u32;
    apic::set_masked(input, true);
    apic::eoi();
    let l = LINES.lock().get(input as usize).copied();
    if let Some(l) = l
        && let Some(n) = l.note.live(ObjType::Notification)
    {
        crate::ipc::signal(n, l.badge);
    }
}

/// Called from the interrupt entry for vectors `MSI_BASE..MSI_BASE + MSI_COUNT`.
pub fn handle_msi(vector: u64) {
    apic::eoi();
    let input = MAX_GSI + (vector - u64::from(apic::MSI_BASE)) as usize;
    let l = LINES.lock().get(input).copied();
    if let Some(l) = l
        && let Some(n) = l.note.live(ObjType::Notification)
    {
        crate::ipc::signal(n, l.badge);
    }
}

// ------------------------------------------------------------ devices

/// Ports the substrate keeps: legacy PICs, the PIT, port 0x61, the ELCR
/// and the QEMU exit device.
fn port_denied(port: u64, width: u64) -> bool {
    const DENY: [(u64, u64); 6] =
        [(0x20, 0x21), (0xa0, 0xa1), (0x40, 0x43), (0x61, 0x61), (0x4d0, 0x4d1), (0xf4, 0xf7)];
    DENY.iter().any(|&(lo, hi)| port <= hi && port + width > lo)
}

/// Checks a port access against an `IoPorts` capability range.
pub fn port_allowed(first: u64, count: u64, port: u64, width: u64) -> bool {
    matches!(width, 1 | 2 | 4) && port >= first && port + width <= first + count && !port_denied(port, width)
}

pub fn port_in(port: u16, width: u64) -> u64 {
    let v: u32;
    // SAFETY: the caller checked the port against a capability and the
    // substrate's own ports (`port_allowed`).
    unsafe {
        match width {
            1 => core::arch::asm!("in al, dx", in("dx") port, out("eax") v, options(nomem, nostack)),
            2 => core::arch::asm!("in ax, dx", in("dx") port, out("eax") v, options(nomem, nostack)),
            _ => core::arch::asm!("in eax, dx", in("dx") port, out("eax") v, options(nomem, nostack)),
        }
    }
    match width {
        1 => (v & 0xff) as u64,
        2 => (v & 0xffff) as u64,
        _ => v as u64,
    }
}

pub fn port_out(port: u16, width: u64, value: u64) {
    let v = value as u32;
    // SAFETY: as in `port_in`.
    unsafe {
        match width {
            1 => core::arch::asm!("out dx, al", in("dx") port, in("al") v as u8, options(nomem, nostack)),
            2 => core::arch::asm!("out dx, ax", in("dx") port, in("ax") v as u16, options(nomem, nostack)),
            _ => core::arch::asm!("out dx, eax", in("dx") port, in("eax") v, options(nomem, nostack)),
        }
    }
}

/// A device frame may only cover physical memory that is not RAM and not
/// the substrate's own APIC or IOMMU registers (I2, I5).
pub fn device_frame_allowed(phys: u64) -> bool {
    if !phys.is_multiple_of(PAGE_SIZE) {
        return false;
    }
    let lapic = apic::phys_base();
    if phys == lapic || (0xfec0_0000..0xfed0_0000).contains(&phys) || crate::iommu::owns(phys) {
        return false;
    }
    let (p, n) = (MAP.load(Ordering::Relaxed), MAP_LEN.load(Ordering::Relaxed));
    if p.is_null() {
        return false;
    }
    // SAFETY: the boot memory map lives in BootData pages the substrate
    // never reclaims (yet); it was validated at boot.
    let map =
        unsafe { core::slice::from_raw_parts(object::ptr::<MemoryRegion>(p as u64 - boot_abi::DIRECT_MAP_BASE), n) };
    !map.iter().any(|r| {
        let ram = !matches!(r.kind(), RegionKind::Mmio | RegionKind::Reserved);
        ram && r.base < phys + PAGE_SIZE && phys < r.end()
    })
}
