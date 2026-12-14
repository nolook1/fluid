// SPDX-License-Identifier: MPL-2.0
//! Virtio block driver cell (virtio 1.x PCI), serving `Block` with 4 KiB
//! blocks.
//!
//! Requests DMA straight into the client's attached frame, so file data is
//! never copied through this cell. Behind an IOMMU the device can reach
//! only the frames this cell maps into its I/O space: its queue, its
//! request header and the attached frame. Completion is polled (yielding
//! between polls); interrupt-driven completion needs MSI or PCI interrupt
//! routing, which comes later.

#![no_std]
#![no_main]

use cells::virtio::{self, DESC_WRITE, Desc, Device, Queue};
use core::ptr::{read_volatile, write_volatile};
use interfaces::{Block, serve_block};
use rt::cell::{self, heap};
use rt::idl::err;
use rt::sys;

// Pages 0-2: the queue. Page 3: request header and status byte. Page 4:
// the boundary self-check.
rt::manifest!(b"name=virtio-blk\nprovides=block\npci=1af4:1042\nheap=5\n");
rt::cell_main!(main);

const T_IN: u32 = 0;
const T_OUT: u32 = 1;
const SECTORS_PER_BLOCK: u64 = 8;
const REQ_PAGE: u64 = 3;
const CHECK_PAGE: u64 = 4;
/// Fault-injection builds: chance of a crash at each injection point.
const INJECT_RATE: u64 = 48;

struct Driver {
    dev: Device,
    queue: Queue,
    req_dma: u64,
    blocks: u64,
    /// DMA address of the client's attached frame.
    data: Option<u64>,
    attached: u64,
}

impl Driver {
    fn request(&mut self, kind: u32, block: u64) -> Result<u64, u64> {
        cells::maybe_crash("request start", INJECT_RATE);
        let data = self.data.ok_or(err::NOT_ATTACHED)?;
        if block >= self.blocks {
            return Err(err::INVALID);
        }
        let req = heap(REQ_PAGE);
        // SAFETY: heap page REQ_PAGE is mapped read-write; the device
        // reads the header and writes the status byte only while `run`
        // waits below.
        unsafe {
            write_volatile(req as *mut u32, kind);
            write_volatile((req + 4) as *mut u32, 0);
            write_volatile((req + 8) as *mut u64, block * SECTORS_PER_BLOCK);
            write_volatile((req + 16) as *mut u8, 0xff);
        }
        let data_flags = if kind == T_IN { DESC_WRITE } else { 0 };
        let chain = [
            Desc { addr: self.req_dma, len: 16, flags: 0, next: 0 },
            Desc { addr: data, len: 4096, flags: data_flags, next: 0 },
            Desc { addr: self.req_dma + 16, len: 1, flags: DESC_WRITE, next: 0 },
        ];
        cells::maybe_crash("before submitting to the device", INJECT_RATE);
        self.queue.run(&chain, &self.dev).map_err(|e| {
            rt::println!("virtio-blk: {e}");
            err::IO
        })?;
        cells::maybe_crash("after the device completed", INJECT_RATE);
        // SAFETY: as above; the device has finished with the request.
        match unsafe { read_volatile((req + 16) as *const u8) } {
            0 => Ok(0),
            _ => Err(err::IO),
        }
    }
}

impl Block for Driver {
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
        // The device reads and writes the frame; this cell never maps it.
        let iova = virtio::IOVA_ATTACHED + self.attached * 4096;
        self.data = Some(cell::dma_address(slot, iova).map_err(|e| e as u64)?);
        self.attached += 1;
        Ok(0)
    }
}

fn start() -> Result<Driver, &'static str> {
    let dev = Device::probe(0)?;
    let queue = dev.queue(0, 0, 64)?;
    let req_dma = virtio::dma_heap(REQ_PAGE)?;
    dev.ready();
    let blocks = virtio::read_config::<u64>(&dev, 0) / SECTORS_PER_BLOCK;
    Ok(Driver { dev, queue, req_dma, blocks, data: None, attached: 0 })
}

/// Boundary self-check, run once at start when the device is behind the
/// IOMMU. Reads block 0 into heap page `CHECK_PAGE` through its I/O
/// mapping (which must change the page), then removes the mapping and
/// reads again into the same I/O address (which must not). This shows
/// both that the device sees only what is mapped and that unmapping
/// takes its access away.
fn dma_is_confined(drv: &mut Driver) -> Result<bool, &'static str> {
    let page = heap(CHECK_PAGE);
    let fill = || {
        // SAFETY: heap page CHECK_PAGE is mapped read-write for this cell.
        unsafe { core::ptr::write_bytes(page as *mut u8, 0xaa, 4096) }
    };
    // SAFETY: as above.
    let untouched = || (0..4096).all(|i| unsafe { read_volatile((page + i) as *const u8) } == 0xaa);
    fill();
    drv.data = Some(virtio::dma_heap(CHECK_PAGE)?);
    drv.request(T_IN, 0).map_err(|_| "read through the mapping failed")?;
    if untouched() {
        return Err("read through the mapping did not arrive");
    }
    fill();
    sys::unmap(cell::HEAP_FRAMES + CHECK_PAGE).map_err(|_| "unmap")?;
    let _ = drv.request(T_IN, 0); // may fail: the device cannot complete it
    drv.data = None;
    Ok(untouched())
}

fn main() -> ! {
    let mut drv = start().unwrap_or_else(|e| panic!("virtio-blk: {e}"));
    if sys::identify(cell::IOSPACE).is_ok() {
        match dma_is_confined(&mut drv) {
            Ok(true) => rt::println!("virtio-blk: self-check: DMA blocked once its mapping was removed"),
            Ok(false) => panic!("virtio-blk: self-check: DMA reached a page after its mapping was removed"),
            Err(e) => panic!("virtio-blk: self-check: {e}"),
        }
        if drv.dev.failed() {
            drv = start().unwrap_or_else(|e| panic!("virtio-blk: {e}"));
        }
    }
    rt::println!("virtio-blk: {} blocks of 4 KiB", drv.blocks);
    serve_block(&mut drv, cell::SERVE, cell::FIRST_FREE)
}
