// SPDX-License-Identifier: MPL-2.0
//! Virtio 1.x over PCI (the "modern" transport), as a driver cell sees it:
//! the supervisor has mapped the device's memory BARs at
//! `rt::cell::DEVICE_BASE` and left a copy of its configuration space at
//! `rt::cell::PCI_CONFIG`. Queues live in the cell's heap pages and are
//! handed to the device by DMA address (an IOVA behind the IOMMU).
//!
//! Split virtqueues only; one request in flight per queue (the driver
//! waits for each), which keeps the bookkeeping trivial.

use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{Ordering, fence};
use rt::cell::{self, BAR_WINDOW, DEVICE_BASE, PCI_CONFIG};
use rt::sys;

const ACKNOWLEDGE: u8 = 1;
const DRIVER: u8 = 2;
const DRIVER_OK: u8 = 4;
const FEATURES_OK: u8 = 8;
const FAILED: u8 = 0x80;

/// Feature bits (in the upper 32 of 64).
const VERSION_1: u32 = 1; // bit 32
const ACCESS_PLATFORM: u32 = 1 << 1; // bit 33

pub const DESC_NEXT: u16 = 1;
pub const DESC_WRITE: u16 = 2;

// Common configuration structure offsets.
const DRIVER_FEATURE_SELECT: u64 = 0x08;
const DRIVER_FEATURE: u64 = 0x0c;
const DEVICE_FEATURE_SELECT: u64 = 0x00;
const DEVICE_FEATURE: u64 = 0x04;
const DEVICE_STATUS: u64 = 0x14;
const QUEUE_SELECT: u64 = 0x16;
const QUEUE_SIZE: u64 = 0x18;
const QUEUE_ENABLE: u64 = 0x1c;
const QUEUE_NOTIFY_OFF: u64 = 0x1e;
const QUEUE_DESC: u64 = 0x20;
const QUEUE_DRIVER: u64 = 0x28;
const QUEUE_DEVICE: u64 = 0x30;
const CONFIG_MSIX_VECTOR: u64 = 0x10;
const QUEUE_MSIX_VECTOR: u64 = 0x1a;
const NO_VECTOR: u16 = 0xffff;

fn cfg8(off: u64) -> u8 {
    // SAFETY: the configuration-space copy is a read-only page mapped by
    // the supervisor at PCI_CONFIG.
    unsafe { read_volatile((PCI_CONFIG + (off & 0xff)) as *const u8) }
}

fn cfg32(off: u64) -> u32 {
    u32::from_le_bytes([cfg8(off), cfg8(off + 1), cfg8(off + 2), cfg8(off + 3)])
}

/// Addresses of the device's register structures.
pub struct Device {
    common: u64,
    notify: u64,
    notify_mult: u64,
    /// The device-specific configuration structure.
    pub device: u64,
    /// Queues signal MSI-X vector 0 (`use_msix`).
    msix: core::cell::Cell<bool>,
}

fn rd<T>(a: u64) -> T {
    // SAFETY: every address passed here lies in a BAR the supervisor
    // mapped for this cell (checked against the capability list).
    unsafe { read_volatile(a as *const T) }
}

fn wr<T>(a: u64, v: T) {
    // SAFETY: as in `rd`.
    unsafe { write_volatile(a as *mut T, v) }
}

pub fn read_config<T>(dev: &Device, off: u64) -> T {
    rd(dev.device + off)
}

pub fn write_config<T>(dev: &Device, off: u64, v: T) {
    wr(dev.device + off, v)
}

/// One split virtqueue in three heap pages (descriptors, driver ring,
/// device ring).
pub struct Queue {
    index: u16,
    size: u16,
    desc: u64,
    avail: u64,
    used: u64,
    next_avail: u16,
    seen_used: u16,
    notify_at: u64,
}

#[repr(C)]
pub struct Desc {
    pub addr: u64,
    pub len: u32,
    pub flags: u16,
    pub next: u16,
}

impl Device {
    /// Finds the capability structures, resets the device and negotiates
    /// features: `want` (device-specific, low 32 bits) plus VERSION_1, and
    /// ACCESS_PLATFORM whenever the device offers it (so its DMA goes
    /// through the IOMMU).
    pub fn probe(want: u32) -> Result<Device, &'static str> {
        if cfg8(0x06) & 0x10 == 0 {
            return Err("no PCI capability list");
        }
        let (mut common, mut notify, mut device, mut mult) = (0, 0, 0, 0);
        let mut p = u64::from(cfg8(0x34)) & !3;
        let mut guard = 0;
        while p != 0 && guard < 48 {
            guard += 1;
            if cfg8(p) == 0x09 {
                let (kind, bar, off) = (cfg8(p + 3), u64::from(cfg8(p + 4)), u64::from(cfg32(p + 8)));
                if bar < 6 && off < cell::BAR_MAX_PAGES * 4096 {
                    let at = DEVICE_BASE + bar * BAR_WINDOW + off;
                    match kind {
                        1 => common = at,
                        2 => {
                            notify = at;
                            mult = u64::from(cfg32(p + 16));
                        }
                        4 => device = at,
                        _ => {}
                    }
                }
            }
            p = u64::from(cfg8(p + 1)) & !3;
        }
        if common == 0 || notify == 0 {
            return Err("not a virtio 1.x device");
        }
        let d = Device { common, notify, notify_mult: mult, device, msix: core::cell::Cell::new(false) };
        wr::<u8>(common + DEVICE_STATUS, 0);
        while rd::<u8>(common + DEVICE_STATUS) != 0 {
            core::hint::spin_loop();
        }
        wr::<u8>(common + DEVICE_STATUS, ACKNOWLEDGE | DRIVER);
        wr::<u32>(common + DEVICE_FEATURE_SELECT, 1);
        let high = rd::<u32>(common + DEVICE_FEATURE);
        wr::<u32>(common + DEVICE_FEATURE_SELECT, 0);
        let low = rd::<u32>(common + DEVICE_FEATURE);
        if high & VERSION_1 == 0 {
            return Err("device does not offer VERSION_1");
        }
        wr::<u32>(common + DRIVER_FEATURE_SELECT, 0);
        wr::<u32>(common + DRIVER_FEATURE, low & want);
        wr::<u32>(common + DRIVER_FEATURE_SELECT, 1);
        wr::<u32>(common + DRIVER_FEATURE, VERSION_1 | (high & ACCESS_PLATFORM));
        wr::<u8>(common + DEVICE_STATUS, ACKNOWLEDGE | DRIVER | FEATURES_OK);
        if rd::<u8>(common + DEVICE_STATUS) & FEATURES_OK == 0 {
            wr::<u8>(common + DEVICE_STATUS, FAILED);
            return Err("device refused our features");
        }
        Ok(d)
    }

    /// Interrupts instead of polling (Phase 10): programs MSI-X table
    /// entry 0 with the cell's MSI interrupt (`irq=msi` in the manifest;
    /// the supervisor has enabled MSI-X) and has every queue set up after
    /// this signal it. Configuration changes signal nothing.
    pub fn use_msix(&self) -> Result<(), &'static str> {
        let (addr, data) = sys::msi_target(cell::IRQ).map_err(|_| "no MSI interrupt (irq=msi)")?;
        let mut p = u64::from(cfg8(0x34)) & !3;
        let mut table = 0;
        for _ in 0..48 {
            if p == 0 {
                break;
            }
            if cfg8(p) == 0x11 {
                let t = u64::from(cfg32(p + 4));
                let (bar, off) = (t & 7, t & !7);
                if bar < 6 && off < cell::BAR_MAX_PAGES * 4096 {
                    table = DEVICE_BASE + bar * BAR_WINDOW + off;
                }
                break;
            }
            p = u64::from(cfg8(p + 1)) & !3;
        }
        if table == 0 {
            return Err("device has no usable MSI-X table");
        }
        wr::<u32>(table, addr as u32);
        wr::<u32>(table + 4, (addr >> 32) as u32);
        wr::<u32>(table + 8, data as u32);
        wr::<u32>(table + 12, 0); // unmasked
        wr::<u16>(self.common + CONFIG_MSIX_VECTOR, NO_VECTOR);
        self.msix.set(true);
        Ok(())
    }

    /// Sets up queue `index` in heap pages `first..first + 3` (whose frame
    /// copies are in `HEAP_FRAMES + first..`), at most `max` entries.
    pub fn queue(&self, index: u16, first: u64, max: u16) -> Result<Queue, &'static str> {
        let c = self.common;
        wr::<u16>(c + QUEUE_SELECT, index);
        let size = rd::<u16>(c + QUEUE_SIZE).min(max);
        if size == 0 {
            return Err("queue not available");
        }
        wr::<u16>(c + QUEUE_SIZE, size);
        let mut dma = [0u64; 3];
        for (i, a) in dma.iter_mut().enumerate() {
            let page = first + i as u64;
            *a = dma_heap(page)?;
        }
        wr::<u64>(c + QUEUE_DESC, dma[0]);
        wr::<u64>(c + QUEUE_DRIVER, dma[1]);
        wr::<u64>(c + QUEUE_DEVICE, dma[2]);
        if self.msix.get() {
            wr::<u16>(c + QUEUE_MSIX_VECTOR, 0);
            if rd::<u16>(c + QUEUE_MSIX_VECTOR) != 0 {
                return Err("device refused the MSI-X vector");
            }
        }
        let notify_at = self.notify + u64::from(rd::<u16>(c + QUEUE_NOTIFY_OFF)) * self.notify_mult;
        wr::<u16>(c + QUEUE_ENABLE, 1);
        Ok(Queue {
            index,
            size,
            desc: cell::heap(first),
            avail: cell::heap(first + 1),
            used: cell::heap(first + 2),
            next_avail: 0,
            seen_used: 0,
            notify_at,
        })
    }

    /// Configuration changes signal MSI-X vector 0 too (after
    /// [`Device::use_msix`]): a virtio GPU reports a new display size so.
    pub fn config_interrupts(&self) -> Result<(), &'static str> {
        wr::<u16>(self.common + CONFIG_MSIX_VECTOR, 0);
        if rd::<u16>(self.common + CONFIG_MSIX_VECTOR) != 0 {
            return Err("device refused the MSI-X vector for configuration changes");
        }
        Ok(())
    }

    pub fn ready(&self) {
        wr::<u8>(self.common + DEVICE_STATUS, ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK);
    }

    pub fn failed(&self) -> bool {
        rd::<u8>(self.common + DEVICE_STATUS) & 0x40 != 0 // DEVICE_NEEDS_RESET
    }
}

/// IOVA ranges a driver cell uses: its heap pages, and frames clients
/// attach. Nothing is mapped at [`IOVA_NOWHERE`].
pub const IOVA_HEAP: u64 = 0x1000_0000;
pub const IOVA_ATTACHED: u64 = 0x2000_0000;
pub const IOVA_NOWHERE: u64 = 0x3000_0000;

/// DMA address of heap page `page`, mapping it on first use.
pub fn dma_heap(page: u64) -> Result<u64, &'static str> {
    let iova = IOVA_HEAP + page * 4096;
    match cell::dma_address(cell::HEAP_FRAMES + page, iova) {
        Ok(a) => Ok(a),
        Err(sys::Error::AlreadyMapped) => Ok(iova), // only ever mapped here
        Err(_) => Err("DMA map"),
    }
}

impl Queue {
    pub fn size(&self) -> u16 {
        self.size
    }

    /// Makes descriptor `id` a single buffer and offers it to the device
    /// (call [`Queue::notify`] afterwards).
    pub fn post(&mut self, id: u16, addr: u64, len: u32, flags: u16) {
        wr(self.desc + 16 * u64::from(id), Desc { addr, len, flags: flags & !DESC_NEXT, next: 0 });
        let slot = u64::from(self.next_avail % self.size);
        wr::<u16>(self.avail + 4 + 2 * slot, id);
        fence(Ordering::SeqCst);
        self.next_avail = self.next_avail.wrapping_add(1);
        wr::<u16>(self.avail + 2, self.next_avail);
    }

    pub fn notify(&self) {
        fence(Ordering::SeqCst);
        wr::<u16>(self.notify_at, self.index);
    }

    /// The next buffer the device has finished with: (descriptor id,
    /// bytes written).
    pub fn take_used(&mut self) -> Option<(u16, u32)> {
        if rd::<u16>(self.used + 2) == self.seen_used {
            return None;
        }
        fence(Ordering::SeqCst);
        let slot = u64::from(self.seen_used % self.size);
        self.seen_used = self.seen_used.wrapping_add(1);
        let id = rd::<u32>(self.used + 4 + 8 * slot);
        Some((id as u16, rd::<u32>(self.used + 4 + 8 * slot + 4)))
    }

    /// Offers the chain `descs` to the device in descriptors `first..`
    /// (linked in order) and notifies it; [`Queue::take_used`] reports it
    /// done by `first`. The caller keeps chains in flight from overlapping.
    pub fn submit(&mut self, first: u16, descs: &[Desc]) {
        for (i, d) in descs.iter().enumerate() {
            let id = first + i as u16;
            let last = i + 1 == descs.len();
            let flags = if last { d.flags & !DESC_NEXT } else { d.flags | DESC_NEXT };
            let entry = Desc { addr: d.addr, len: d.len, flags, next: if last { 0 } else { id + 1 } };
            wr(self.desc + 16 * u64::from(id), entry);
        }
        let slot = u64::from(self.next_avail % self.size);
        wr::<u16>(self.avail + 4 + 2 * slot, first);
        fence(Ordering::SeqCst);
        self.next_avail = self.next_avail.wrapping_add(1);
        wr::<u16>(self.avail + 2, self.next_avail);
        self.notify();
    }

    /// Posts the chain `descs` (linked in order) and waits until the
    /// device has used it. Returns the length the device wrote.
    pub fn run(&mut self, descs: &[Desc], dev: &Device) -> Result<u32, &'static str> {
        if descs.len() > usize::from(self.size) {
            return Err("chain longer than the queue");
        }
        for (i, d) in descs.iter().enumerate() {
            let last = i + 1 == descs.len();
            let flags = if last { d.flags & !DESC_NEXT } else { d.flags | DESC_NEXT };
            let entry = Desc { addr: d.addr, len: d.len, flags, next: if last { 0 } else { i as u16 + 1 } };
            wr(self.desc + 16 * i as u64, entry);
        }
        let slot = u64::from(self.next_avail % self.size);
        wr::<u16>(self.avail + 4 + 2 * slot, 0);
        fence(Ordering::SeqCst);
        self.next_avail = self.next_avail.wrapping_add(1);
        wr::<u16>(self.avail + 2, self.next_avail);
        fence(Ordering::SeqCst);
        wr::<u16>(self.notify_at, self.index);
        while rd::<u16>(self.used + 2) == self.seen_used {
            if dev.failed() {
                return Err("device needs reset (bad DMA address?)");
            }
            sys::yield_now();
        }
        fence(Ordering::SeqCst);
        let slot = u64::from(self.seen_used % self.size);
        self.seen_used = self.seen_used.wrapping_add(1);
        Ok(rd::<u32>(self.used + 4 + 8 * slot + 4))
    }
}
