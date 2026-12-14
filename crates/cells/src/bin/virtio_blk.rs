// SPDX-License-Identifier: MPL-2.0
//! Virtio block driver cell (legacy PCI transport, virtio 0.9.5 layout),
//! serving `Block` with 4 KiB blocks.
//!
//! The supervisor finds the device (`pci=1af4:1001`), enables it, hands
//! over its I/O BAR and passes the first port as the start argument.
//! Requests DMA straight into the client's attached frame, so file data is
//! never copied through this cell. Without an IOMMU (a later Phase 2
//! step) that DMA is not confined: this cell is trusted not to aim the
//! device elsewhere. Completion is polled (yielding between polls);
//! interrupt-driven completion comes with PCI interrupt routing.

#![no_std]
#![no_main]

use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{Ordering, fence};
use interfaces::{Block, serve_block};
use rt::cell::{self, HEAP_FRAMES, PORTS, heap};
use rt::idl::err;
use rt::sys;

// Five pages: up to three for a 256-entry queue, one for headers.
rt::manifest!(b"name=virtio-blk\nprovides=block\npci=1af4:1001\nheap=5\n");
rt::cell_main!(main);

// Legacy register offsets in the I/O BAR.
const DEVICE_FEATURES: u64 = 0x00;
const GUEST_FEATURES: u64 = 0x04;
const QUEUE_PFN: u64 = 0x08;
const QUEUE_SIZE: u64 = 0x0c;
const QUEUE_SELECT: u64 = 0x0e;
const QUEUE_NOTIFY: u64 = 0x10;
const STATUS: u64 = 0x12;
const ISR: u64 = 0x13;
const CAPACITY: u64 = 0x14; // u64, in 512-byte sectors

const ACKNOWLEDGE: u64 = 1;
const DRIVER: u64 = 2;
const DRIVER_OK: u64 = 4;
const FAILED: u64 = 0x80;

const DESC_NEXT: u16 = 1;
const DESC_WRITE: u16 = 2;
const T_IN: u32 = 0;
const T_OUT: u32 = 1;
const SECTORS_PER_BLOCK: u64 = 8;

#[repr(C)]
struct Desc {
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
}

struct Device {
    io: u64,
    size: u16,
    /// The queue (heap pages 0..3).
    queue: u64,
    /// Header (16 bytes) and status byte, heap page 4.
    req: u64,
    req_phys: u64,
    avail_idx: u16,
    used_seen: u16,
    blocks: u64,
    /// Physical address of the client's attached frame.
    data_phys: Option<u64>,
}

fn reg_in(io: u64, off: u64, width: u64) -> u64 {
    sys::port_in(PORTS, io + off, width).unwrap_or(0)
}

fn reg_out(io: u64, off: u64, width: u64, v: u64) {
    let _ = sys::port_out(PORTS, io + off, width, v);
}

/// Byte offsets of the avail and used rings in a legacy queue of `q`
/// entries, and its total length.
fn layout(q: u64) -> (u64, u64, u64) {
    let avail = 16 * q;
    let used = (avail + 6 + 2 * q).next_multiple_of(4096);
    (avail, used, used + 6 + 8 * q)
}

impl Device {
    fn init(io: u64) -> Device {
        reg_out(io, STATUS, 1, 0); // reset
        reg_out(io, STATUS, 1, ACKNOWLEDGE);
        reg_out(io, STATUS, 1, ACKNOWLEDGE | DRIVER);
        let _ = reg_in(io, DEVICE_FEATURES, 4);
        reg_out(io, GUEST_FEATURES, 4, 0); // no optional features
        reg_out(io, QUEUE_SELECT, 2, 0);
        let size = reg_in(io, QUEUE_SIZE, 2);
        let (_, _, bytes) = layout(size);
        if size == 0 || bytes > 4 * 4096 {
            reg_out(io, STATUS, 1, FAILED);
            panic!("virtio-blk: unsupported queue size {size}");
        }
        // The heap pages are physically contiguous; check, because the
        // device sees one physical range.
        let base = sys::frame_phys(HEAP_FRAMES).expect("heap frame");
        for i in 1..5 {
            assert_eq!(sys::frame_phys(HEAP_FRAMES + i), Ok(base + i * 4096), "heap not contiguous");
        }
        reg_out(io, QUEUE_PFN, 4, base >> 12);
        reg_out(io, STATUS, 1, ACKNOWLEDGE | DRIVER | DRIVER_OK);
        let lo = reg_in(io, CAPACITY, 4);
        let hi = reg_in(io, CAPACITY + 4, 4);
        Device {
            io,
            size: size as u16,
            queue: heap(0),
            req: heap(4),
            req_phys: base + 4 * 4096,
            avail_idx: 0,
            used_seen: 0,
            blocks: (hi << 32 | lo) / SECTORS_PER_BLOCK,
            data_phys: None,
        }
    }

    fn desc(&self, i: u64) -> *mut Desc {
        (self.queue + 16 * i) as *mut Desc
    }

    /// One request: header, 4 KiB of data, status. Returns the status.
    fn request(&mut self, kind: u32, block: u64) -> Result<u64, u64> {
        let data = self.data_phys.ok_or(err::NOT_ATTACHED)?;
        if block >= self.blocks {
            return Err(err::INVALID);
        }
        let (avail, used, _) = layout(u64::from(self.size));
        let q = u64::from(self.size);
        // SAFETY: the queue and request pages are this cell's heap pages,
        // mapped read-write; the device only touches the parts the
        // protocol gives it, and only while we poll below.
        unsafe {
            let hdr = self.req as *mut u32;
            write_volatile(hdr, kind);
            write_volatile(hdr.add(1), 0);
            write_volatile((self.req + 8) as *mut u64, block * SECTORS_PER_BLOCK);
            let status = (self.req + 16) as *mut u8;
            write_volatile(status, 0xff);
            let data_flags = if kind == T_IN { DESC_WRITE } else { 0 };
            write_volatile(self.desc(0), Desc { addr: self.req_phys, len: 16, flags: DESC_NEXT, next: 1 });
            write_volatile(self.desc(1), Desc { addr: data, len: 4096, flags: data_flags | DESC_NEXT, next: 2 });
            write_volatile(self.desc(2), Desc { addr: self.req_phys + 16, len: 1, flags: DESC_WRITE, next: 0 });
            let ring = (self.queue + avail + 4) as *mut u16;
            write_volatile(ring.add((u64::from(self.avail_idx) % q) as usize), 0);
            fence(Ordering::SeqCst);
            self.avail_idx = self.avail_idx.wrapping_add(1);
            write_volatile((self.queue + avail + 2) as *mut u16, self.avail_idx);
            fence(Ordering::SeqCst);
            reg_out(self.io, QUEUE_NOTIFY, 2, 0);
            let used_idx = (self.queue + used + 2) as *const u16;
            while read_volatile(used_idx) == self.used_seen {
                sys::yield_now();
            }
            fence(Ordering::SeqCst);
            self.used_seen = self.used_seen.wrapping_add(1);
            let _ = reg_in(self.io, ISR, 1); // acknowledge
            match read_volatile(status) {
                0 => Ok(0),
                _ => Err(err::IO),
            }
        }
    }
}

impl Block for Device {
    fn capacity(&mut self) -> Result<u64, u64> {
        Ok(self.blocks)
    }

    fn read(&mut self, block: u64) -> Result<u64, u64> {
        self.request(T_IN, block)
    }

    fn write(&mut self, block: u64) -> Result<u64, u64> {
        self.request(T_OUT, block)
    }

    fn attach(&mut self, slot: u64) -> Result<u64, u64> {
        // Only the physical address is needed: the device reads and writes
        // the frame, this cell never maps it.
        self.data_phys = Some(sys::frame_phys(slot).map_err(|e| e as u64)?);
        Ok(0)
    }
}

fn main(io: u64) -> ! {
    let mut dev = Device::init(io);
    rt::println!("virtio-blk: {} blocks of 4 KiB at ports {io:#x}", dev.blocks);
    serve_block(&mut dev, cell::SERVE, cell::FIRST_FREE)
}
