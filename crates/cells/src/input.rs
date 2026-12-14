// SPDX-License-Identifier: MPL-2.0
//! Virtio input devices (Phase 10): QEMU's virtio keyboard and tablet.
//! The cell posts buffers for the device's events, sleeps on its MSI-X
//! interrupt, and forwards each event to the compositor. An idle input
//! cell has no running thread and takes no timer ticks.

use crate::virtio::{self, DESC_WRITE, Device};
use interfaces::CompositorClient;
use rt::cell::{self, heap};
use rt::sys;

/// Heap pages: 0-2 the event queue, 3 the event buffers.
const BUFFERS: u16 = 64;
const BUF_PAGE: u64 = 3;
/// One event: type, code (u16 each), value (u32).
const EVENT: u64 = 8;

/// The device-specific configuration: `select`, `subsel`, `size`, data.
const CFG_SELECT: u64 = 0;
const CFG_SUBSEL: u64 = 1;
const CFG_SIZE: u64 = 2;
const CFG_DATA: u64 = 8;
const ID_NAME: u8 = 1;

/// Runs the driver forever; `what` names it in messages.
pub fn run(what: &str) -> ! {
    let dev = Device::probe(0).unwrap_or_else(|e| panic!("{what}: {e}"));
    dev.use_msix().unwrap_or_else(|e| panic!("{what}: {e}"));
    let mut q = dev.queue(0, 0, BUFFERS).unwrap_or_else(|e| panic!("{what}: {e}"));
    let base = virtio::dma_heap(BUF_PAGE).unwrap_or_else(|e| panic!("{what}: {e}"));
    // The device's name, for the log.
    let mut name = [0u8; 32];
    virtio::write_config::<u8>(&dev, CFG_SELECT, ID_NAME);
    virtio::write_config::<u8>(&dev, CFG_SUBSEL, 0);
    let n = usize::from(virtio::read_config::<u8>(&dev, CFG_SIZE)).min(name.len());
    for (i, b) in name.iter_mut().enumerate().take(n) {
        *b = virtio::read_config::<u8>(&dev, CFG_DATA + i as u64);
    }
    dev.ready();
    let size = q.size().min(BUFFERS);
    for i in 0..size {
        q.post(i, base + u64::from(i) * EVENT, EVENT as u32, DESC_WRITE);
    }
    q.notify();
    sys::irq_bind(cell::IRQ, cell::IRQ_NOTE).unwrap_or_else(|_| panic!("{what}: cannot bind the interrupt"));
    rt::println!("{what}: {} ready, MSI-X", core::str::from_utf8(&name[..n]).unwrap_or("?"));
    let mut comp = CompositorClient::new(cell::USES);
    loop {
        let _ = sys::wait(cell::IRQ_NOTE);
        let _ = sys::irq_ack(cell::IRQ);
        while let Some((id, _)) = q.take_used() {
            let at = heap(BUF_PAGE) + u64::from(id) * EVENT;
            // SAFETY: buffer `id` is in this cell's heap page, which the
            // device has handed back.
            let (kind, code, value) = unsafe {
                (
                    core::ptr::read_volatile(at as *const u16),
                    core::ptr::read_volatile((at + 2) as *const u16),
                    core::ptr::read_volatile((at + 4) as *const u32),
                )
            };
            q.post(id, base + u64::from(id) * EVENT, EVENT as u32, DESC_WRITE);
            // A compositor that crashed or is not there yet loses the
            // event, which is what a user would expect of a stuck screen.
            let _ = interfaces::Compositor::input(&mut comp, kind.into(), code.into(), value.into());
        }
        q.notify();
    }
}
