// SPDX-License-Identifier: MPL-2.0
//! Virtio network driver cell (virtio 1.x PCI), serving `Net`.
//!
//! Eight receive buffers stay posted; transmit is one frame at a time.
//! Frames are copied between the client's shared frame and this cell's
//! DMA buffers (the client's frame holds one whole frame, and the
//! device needs a header in front of it). Like the block driver, the
//! device is behind the IOMMU when there is one, and completion is polled.

#![no_std]
#![no_main]

use cells::Shared;
use cells::virtio::{self, DESC_WRITE, Desc, Device, Queue};
use interfaces::{Net, serve_net};
use rt::cell::{self, heap};
use rt::idl::err;
use rt::sys;

// Pages 0-2 receive queue, 3-5 transmit queue, 6-9 receive buffers
// (two per page), 10 transmit buffer.
rt::manifest!(b"name=virtio-net\nprovides=net\noutbox=yes\npci=1af4:1041\nheap=11\n");
rt::cell_main!(main);

const F_MAC: u32 = 1 << 5;
/// virtio_net_hdr with VERSION_1 (num_buffers included).
const HDR: usize = 12;
const RX_BUFFERS: u16 = 8;
const RX_PAGE: u64 = 6;
const TX_PAGE: u64 = 10;
const BUF: u64 = 2048;
/// Rough calibration of the receive wait: polls per millisecond.
const POLLS_PER_MS: u64 = 200;

struct Driver {
    dev: Device,
    rx: Queue,
    tx: Queue,
    rx_dma: [u64; RX_BUFFERS as usize],
    tx_dma: u64,
    mac: [u8; 6],
    client: Option<Shared>,
}

fn buffer(i: u16) -> u64 {
    heap(RX_PAGE) + u64::from(i) * BUF
}

impl Net for Driver {
    fn mac(&mut self) -> Result<u64, u64> {
        Ok(self.mac.iter().rev().fold(0, |a, b| a << 8 | u64::from(*b)))
    }

    fn send(&mut self, len: u64) -> Result<u64, u64> {
        let c = self.client.as_ref().ok_or(err::NOT_ATTACHED)?.bytes();
        let len = len as usize;
        if !(14..=1514).contains(&len) {
            return Err(err::INVALID);
        }
        // Networks already drop and duplicate frames, so a frame whose send
        // was cut off by a crash is sent again.
        rt::outbox::device(rt::outbox::Repeat::Safe, || {
            let tx = heap(TX_PAGE) as *mut u8;
            // SAFETY: the transmit page is this cell's heap page, mapped
            // read-write; the device reads it only inside `run`.
            unsafe {
                core::ptr::write_bytes(tx, 0, HDR);
                core::ptr::copy_nonoverlapping(c.as_ptr(), tx.add(HDR), len);
            }
            let chain = [Desc { addr: self.tx_dma, len: (HDR + len) as u32, flags: 0, next: 0 }];
            self.tx.run(&chain, &self.dev).map_err(|_| err::IO)?;
            Ok(len as u64)
        })
    }

    fn recv(&mut self, ms: u64) -> Result<u64, u64> {
        let c = self.client.as_ref().ok_or(err::NOT_ATTACHED)?.bytes();
        // A frame a crashed attempt took off the ring is lost, as frames
        // are on any network; the replay waits for the next one.
        rt::outbox::device(rt::outbox::Repeat::Safe, || {
            for _ in 0..ms.max(1) * POLLS_PER_MS {
                if let Some((id, written)) = self.rx.take_used() {
                    let n = (written as usize).saturating_sub(HDR).min(c.len());
                    // SAFETY: receive buffer `id` is in this cell's heap pages
                    // and the device has handed it back.
                    unsafe { core::ptr::copy_nonoverlapping((buffer(id) as *const u8).add(HDR), c.as_mut_ptr(), n) };
                    self.rx.post(id, self.rx_dma[id as usize], BUF as u32, DESC_WRITE);
                    self.rx.notify();
                    return Ok(n as u64);
                }
                if self.dev.failed() {
                    return Err(err::IO);
                }
                sys::yield_now();
            }
            Err(err::NOT_FOUND)
        })
    }

    fn attach(&mut self, slot: u64) -> Result<u64, u64> {
        self.client = Some(Shared(cell::map_attached(slot).map_err(|e| e as u64)?));
        Ok(0)
    }
}

fn start() -> Result<Driver, &'static str> {
    let dev = Device::probe(F_MAC)?;
    let mut rx = dev.queue(0, 0, RX_BUFFERS)?;
    let tx = dev.queue(1, 3, 4)?;
    let mut rx_dma = [0; RX_BUFFERS as usize];
    for (i, d) in rx_dma.iter_mut().enumerate() {
        let page = RX_PAGE + i as u64 / 2;
        *d = virtio::dma_heap(page)? + (i as u64 % 2) * BUF;
    }
    if rx.size() < RX_BUFFERS {
        return Err("receive queue too small");
    }
    let tx_dma = virtio::dma_heap(TX_PAGE)?;
    let mut mac = [0u8; 6];
    for (i, b) in mac.iter_mut().enumerate() {
        *b = virtio::read_config::<u8>(&dev, i as u64);
    }
    dev.ready();
    for (i, d) in rx_dma.iter().enumerate() {
        rx.post(i as u16, *d, BUF as u32, DESC_WRITE);
    }
    rx.notify();
    Ok(Driver { dev, rx, tx, rx_dma, tx_dma, mac, client: None })
}

fn main() -> ! {
    let mut drv = start().unwrap_or_else(|e| panic!("virtio-net: {e}"));
    let m = drv.mac;
    rt::println!("virtio-net: MAC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}", m[0], m[1], m[2], m[3], m[4], m[5]);
    serve_net(&mut drv, cell::SERVE, cell::FIRST_FREE)
}
