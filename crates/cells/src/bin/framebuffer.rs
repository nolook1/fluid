// SPDX-License-Identifier: MPL-2.0
//! Framebuffer cell: drives QEMU's Bochs display (PCI 1234:1111, also
//! the register interface of QEMU's standard VGA) and serves `Display`.
//!
//! The mode is set through the display registers in BAR 2; pixels are
//! written straight into the linear framebuffer in BAR 0. The device does
//! no DMA, so it needs no I/O space.

#![no_std]
#![no_main]

use core::ptr::write_volatile;
use interfaces::{Display, serve_display};
use rt::cell::{self, BAR_MAX_PAGES, BAR_WINDOW, DEVICE_BASE};
use rt::idl::err;

rt::manifest!(b"name=framebuffer\nprovides=display\npci=1234:1111\n");
rt::cell_main!(main);

const WIDTH: u64 = 640;
const HEIGHT: u64 = 480;
const BPP: u64 = 32;
const _: () = assert!(WIDTH * HEIGHT * 4 <= BAR_MAX_PAGES * 4096, "mode larger than the mapped framebuffer");

const FRAMEBUFFER: u64 = DEVICE_BASE;
/// Display register file (16-bit registers) inside BAR 2.
const DISPI: u64 = DEVICE_BASE + 2 * BAR_WINDOW + 0x500;
const XRES: u64 = 1;
const YRES: u64 = 2;
const BPP_REG: u64 = 3;
const ENABLE: u64 = 4;
const VIRT_WIDTH: u64 = 6;
const VIRT_HEIGHT: u64 = 7;
const X_OFFSET: u64 = 8;
const Y_OFFSET: u64 = 9;
const ENABLED: u16 = 0x01;
const LINEAR: u16 = 0x40;

fn dispi(reg: u64, v: u16) {
    // SAFETY: BAR 2 is mapped uncached for this cell by the supervisor.
    unsafe { write_volatile((DISPI + reg * 2) as *mut u16, v) }
}

struct Screen;

impl Display for Screen {
    fn info(&mut self) -> Result<u64, u64> {
        Ok(WIDTH | HEIGHT << 16 | BPP << 32)
    }

    fn fill(&mut self, xy: u64, wh: u64, color: u64) -> Result<u64, u64> {
        let (x, y, w, h) = (xy & 0xffff, xy >> 16 & 0xffff, wh & 0xffff, wh >> 16 & 0xffff);
        if x + w > WIDTH || y + h > HEIGHT {
            return Err(err::INVALID);
        }
        for row in y..y + h {
            let line = FRAMEBUFFER + row * WIDTH * 4;
            for col in x..x + w {
                // SAFETY: inside the visible mode, which lies within the
                // mapped part of BAR 0 (checked at compile time above).
                unsafe { write_volatile((line + col * 4) as *mut u32, color as u32) };
            }
        }
        Ok(w * h)
    }
}

fn main() -> ! {
    dispi(ENABLE, 0);
    dispi(XRES, WIDTH as u16);
    dispi(YRES, HEIGHT as u16);
    dispi(BPP_REG, BPP as u16);
    dispi(ENABLE, ENABLED | LINEAR);
    // The line stride follows the virtual width, which the firmware may
    // have left wider than our mode.
    dispi(VIRT_WIDTH, WIDTH as u16);
    dispi(VIRT_HEIGHT, HEIGHT as u16);
    dispi(X_OFFSET, 0);
    dispi(Y_OFFSET, 0);
    let mut s = Screen;
    let _ = s.fill(0, WIDTH | HEIGHT << 16, 0x0010_1830);
    rt::println!("framebuffer: {WIDTH}x{HEIGHT}, {BPP} bits per pixel");
    serve_display(&mut s, cell::SERVE, cell::FIRST_FREE)
}
