// SPDX-License-Identifier: MPL-2.0
//! The display: QEMU's virtio-vga (0.3.0; the Bochs display before).
//!
//! Its framebuffer and mode registers are the Bochs display's: the
//! framebuffer is BAR 0 and the Bochs ("DISPI") registers are at 0x500 in
//! BAR 2, so setting a mode is a few register writes and drawing is
//! writing to memory. Its virtio side, at the end of BAR 2, is a virtio
//! GPU; the compositor uses it for one thing only: the size of the window
//! QEMU shows the display in. When the user resizes that window, QEMU
//! raises a configuration interrupt with the `DISPLAY` event, and
//! `GET_DISPLAY_INFO` returns the size it would like. The compositor
//! never sets a virtio scanout, so the screen stays the framebuffer.

use cells::virtio::{self, DESC_WRITE, Desc, Device, Queue};
use rt::cell::{self, BAR_MAX_PAGES, BAR_WINDOW, DEVICE_BASE, heap};
use rt::sys;

pub const FRAMEBUFFER: u64 = DEVICE_BASE;
const DISPI: u64 = DEVICE_BASE + 2 * BAR_WINDOW + 0x500;
const _: () = assert!(
    interfaces::display::MAX_W as u64 * interfaces::display::MAX_H as u64 * 4 <= BAR_MAX_PAGES * 4096,
    "the largest screen does not fit in the mapped framebuffer"
);

fn dispi(reg: u64, v: u16) {
    // SAFETY: BAR 2 is mapped uncached for this cell by the supervisor.
    unsafe { core::ptr::write_volatile((DISPI + reg * 2) as *mut u16, v) }
}

/// The framebuffer's size in pixels of 32 bits, as the device says
/// (Bochs register 0xa, in 64 KiB units), at most what is mapped.
pub fn pixels() -> u32 {
    // SAFETY: as in `dispi`; reading the register has no side effect.
    let units = unsafe { core::ptr::read_volatile((DISPI + 0xa * 2) as *const u16) };
    let bytes = (u64::from(units) * 64 * 1024).min(BAR_MAX_PAGES * 4096);
    if bytes == 0 { interfaces::display::MAX_PIXELS } else { (bytes / 4) as u32 }
}

/// Sets the display mode: `w` x `h`, 32 bits per pixel, linear.
pub fn set_mode(w: u32, h: u32) {
    dispi(4, 0); // disable
    dispi(1, w as u16);
    dispi(2, h as u16);
    dispi(3, 32);
    dispi(4, 0x41); // enabled, linear
    dispi(6, w as u16);
    dispi(7, h as u16);
    dispi(8, 0);
    dispi(9, 0);
}

/// Heap pages of the control queue (three) and of the command and its
/// answer (one).
pub const QUEUE_PAGE: u64 = 61;
const CMD_PAGE: u64 = 64;
pub const PAGES: u64 = 4;

/// `virtio_gpu_config`: events the device has raised, and the ones the
/// driver clears.
const EVENTS_READ: u64 = 0;
const EVENTS_CLEAR: u64 = 4;
pub const EVENT_DISPLAY: u32 = 1;
const GET_DISPLAY_INFO: u32 = 0x0100;
const OK_DISPLAY_INFO: u32 = 0x1101;
/// A command header is 24 bytes; the display info answer is the header
/// and 16 scanouts of (x, y, w, h, enabled, flags).
const HEADER: u32 = 24;
const ANSWER: u64 = 512;
const ANSWER_LEN: u32 = HEADER + 16 * 24;

/// The virtio side of the device.
pub struct Gpu {
    dev: Device,
    ctrl: Queue,
    cmd: u64,
}

impl Gpu {
    /// Sets the device up and binds its interrupt to this cell's thread
    /// (`sys::note_bind`), so a configuration change ends the server
    /// loop's wait like a message (`Compositor::notified`).
    pub fn start() -> Result<Gpu, &'static str> {
        let dev = Device::probe(0)?;
        dev.use_msix()?;
        dev.config_interrupts()?;
        let ctrl = dev.queue(0, QUEUE_PAGE, 8)?;
        let cmd = virtio::dma_heap(CMD_PAGE)?;
        dev.ready();
        sys::irq_bind(cell::IRQ, cell::IRQ_NOTE).map_err(|_| "cannot bind the interrupt")?;
        sys::note_bind(cell::IRQ_NOTE).map_err(|_| "cannot bind the notification")?;
        Ok(Gpu { dev, ctrl, cmd })
    }

    /// The size QEMU would like the display to be (scanout 0), if it
    /// says.
    pub fn preferred(&mut self) -> Option<(u32, u32)> {
        let page = heap(CMD_PAGE);
        // SAFETY: the command page is this cell's heap page; the device
        // writes only the answer area, after this.
        unsafe {
            core::ptr::write_bytes(page as *mut u8, 0, 4096);
            core::ptr::write_volatile(page as *mut u32, GET_DISPLAY_INFO);
        }
        let descs = [
            Desc { addr: self.cmd, len: HEADER, flags: 0, next: 0 },
            Desc { addr: self.cmd + ANSWER, len: ANSWER_LEN, flags: DESC_WRITE, next: 0 },
        ];
        self.ctrl.run(&descs, &self.dev).ok()?;
        let word = |off: u64| {
            // SAFETY: inside the command page, which the device has
            // finished writing.
            unsafe { core::ptr::read_volatile((page + ANSWER + off) as *const u32) }
        };
        if word(0) != OK_DISPLAY_INFO || word(u64::from(HEADER) + 16) == 0 {
            return None;
        }
        let (w, h) = (word(u64::from(HEADER) + 8), word(u64::from(HEADER) + 12));
        (w > 0 && h > 0).then_some((w, h))
    }

    /// Events raised since the last call (they are cleared).
    pub fn events(&mut self) -> u32 {
        let _ = sys::irq_ack(cell::IRQ);
        let e = virtio::read_config::<u32>(&self.dev, EVENTS_READ);
        if e != 0 {
            virtio::write_config::<u32>(&self.dev, EVENTS_CLEAR, e);
        }
        e
    }
}
