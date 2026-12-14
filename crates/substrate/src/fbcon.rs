// SPDX-License-Identifier: MPL-2.0
//! Boot console on the firmware's framebuffer, for machines without a
//! serial port (the first real target is a laptop).
//!
//! Text is drawn with our own 5x7 font, scaled to the screen. Lines wrap
//! around from the bottom to the top instead of scrolling: scrolling
//! means reading the framebuffer back, which is slow on real hardware.
//! The line after the newest one is kept blank, so the newest line is
//! easy to find. The console stops for good when a driver cell takes the
//! display (`release`): from then on the screen is the driver's.

use crate::sync::SpinLock;
use boot_abi::{BootInfo, Framebuffer};
use core::fmt::{self, Write};

/// Glyphs for ASCII 0x20..=0x7e: seven rows of five bits, top row
/// first, the high bit on the left. Drawn for fluid by hand.
#[rustfmt::skip]
const FONT: [[u8; 7]; 95] = [
    [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000],
    [0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00000, 0b00100],
    [0b01010, 0b01010, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000],
    [0b01010, 0b11111, 0b01010, 0b01010, 0b11111, 0b01010, 0b00000],
    [0b00100, 0b01111, 0b10100, 0b01110, 0b00101, 0b11110, 0b00100],
    [0b11001, 0b11010, 0b00010, 0b00100, 0b01000, 0b01011, 0b10011],
    [0b01100, 0b10010, 0b10100, 0b01000, 0b10101, 0b10010, 0b01101],
    [0b00100, 0b00100, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000],
    [0b00010, 0b00100, 0b01000, 0b01000, 0b01000, 0b00100, 0b00010],
    [0b01000, 0b00100, 0b00010, 0b00010, 0b00010, 0b00100, 0b01000],
    [0b00000, 0b00100, 0b10101, 0b01110, 0b10101, 0b00100, 0b00000],
    [0b00000, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00000],
    [0b00000, 0b00000, 0b00000, 0b00000, 0b00110, 0b00010, 0b00100],
    [0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000],
    [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b01100, 0b01100],
    [0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000],
    [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
    [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
    [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b01000, 0b11111],
    [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
    [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
    [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
    [0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
    [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
    [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
    [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100],
    [0b00000, 0b01100, 0b01100, 0b00000, 0b01100, 0b01100, 0b00000],
    [0b00000, 0b01100, 0b01100, 0b00000, 0b01100, 0b00100, 0b01000],
    [0b00010, 0b00100, 0b01000, 0b10000, 0b01000, 0b00100, 0b00010],
    [0b00000, 0b00000, 0b11111, 0b00000, 0b11111, 0b00000, 0b00000],
    [0b01000, 0b00100, 0b00010, 0b00001, 0b00010, 0b00100, 0b01000],
    [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b00000, 0b00100],
    [0b01110, 0b10001, 0b10111, 0b10101, 0b10111, 0b10000, 0b01110],
    [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
    [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
    [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110],
    [0b11110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11110],
    [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
    [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
    [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01111],
    [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
    [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
    [0b00111, 0b00010, 0b00010, 0b00010, 0b00010, 0b10010, 0b01100],
    [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
    [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
    [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
    [0b10001, 0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001],
    [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
    [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
    [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
    [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
    [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
    [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
    [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
    [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
    [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b10101, 0b01010],
    [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
    [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
    [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111],
    [0b01110, 0b01000, 0b01000, 0b01000, 0b01000, 0b01000, 0b01110],
    [0b10000, 0b01000, 0b01000, 0b00100, 0b00010, 0b00010, 0b00001],
    [0b01110, 0b00010, 0b00010, 0b00010, 0b00010, 0b00010, 0b01110],
    [0b00100, 0b01010, 0b10001, 0b00000, 0b00000, 0b00000, 0b00000],
    [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b11111],
    [0b01000, 0b00100, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000],
    [0b00000, 0b00000, 0b01110, 0b00001, 0b01111, 0b10001, 0b01111],
    [0b10000, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b11110],
    [0b00000, 0b00000, 0b01110, 0b10000, 0b10000, 0b10001, 0b01110],
    [0b00001, 0b00001, 0b01111, 0b10001, 0b10001, 0b10001, 0b01111],
    [0b00000, 0b00000, 0b01110, 0b10001, 0b11111, 0b10000, 0b01110],
    [0b00110, 0b01001, 0b01000, 0b11100, 0b01000, 0b01000, 0b01000],
    [0b00000, 0b01111, 0b10001, 0b10001, 0b01111, 0b00001, 0b01110],
    [0b10000, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b10001],
    [0b00100, 0b00000, 0b01100, 0b00100, 0b00100, 0b00100, 0b01110],
    [0b00010, 0b00000, 0b00110, 0b00010, 0b00010, 0b10010, 0b01100],
    [0b10000, 0b10000, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010],
    [0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
    [0b00000, 0b00000, 0b11010, 0b10101, 0b10101, 0b10101, 0b10101],
    [0b00000, 0b00000, 0b11110, 0b10001, 0b10001, 0b10001, 0b10001],
    [0b00000, 0b00000, 0b01110, 0b10001, 0b10001, 0b10001, 0b01110],
    [0b00000, 0b00000, 0b11110, 0b10001, 0b11110, 0b10000, 0b10000],
    [0b00000, 0b00000, 0b01111, 0b10001, 0b01111, 0b00001, 0b00001],
    [0b00000, 0b00000, 0b10110, 0b11001, 0b10000, 0b10000, 0b10000],
    [0b00000, 0b00000, 0b01111, 0b10000, 0b01110, 0b00001, 0b11110],
    [0b01000, 0b01000, 0b11100, 0b01000, 0b01000, 0b01001, 0b00110],
    [0b00000, 0b00000, 0b10001, 0b10001, 0b10001, 0b10011, 0b01101],
    [0b00000, 0b00000, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
    [0b00000, 0b00000, 0b10001, 0b10001, 0b10101, 0b10101, 0b01010],
    [0b00000, 0b00000, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001],
    [0b00000, 0b00000, 0b10001, 0b10001, 0b01111, 0b00001, 0b01110],
    [0b00000, 0b00000, 0b11111, 0b00010, 0b00100, 0b01000, 0b11111],
    [0b00011, 0b00100, 0b00100, 0b01000, 0b00100, 0b00100, 0b00011],
    [0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
    [0b11000, 0b00100, 0b00100, 0b00010, 0b00100, 0b00100, 0b11000],
    [0b00000, 0b00000, 0b01000, 0b10101, 0b00010, 0b00000, 0b00000]
];

/// A glyph's cell, in font pixels: one column and two rows of spacing.
const CELL_W: u32 = 6;
const CELL_H: u32 = 9;
const FG: u32 = 0x00d8_dee9;
const BG: u32 = 0x0010_1820;

struct Console {
    /// Virtual address of pixel (0, 0).
    base: u64,
    fb: Framebuffer,
    scale: u32,
    cols: u32,
    rows: u32,
    col: u32,
    row: u32,
}

static CONSOLE: SpinLock<Option<Console>> = SpinLock::new(None);

/// Starts the console if the loader found a usable framebuffer inside the
/// direct map.
pub fn init(info: &BootInfo) {
    let fb = info.framebuffer;
    if !fb.usable() || fb.phys.saturating_add(fb.size) > info.direct_map_size {
        return;
    }
    // About 100 columns and 40 rows at least, at a whole-number scale.
    let scale = (fb.width / (CELL_W * 100)).min(fb.height / (CELL_H * 40)).max(1);
    let mut c = Console {
        base: info.direct_map_base + fb.phys,
        fb,
        scale,
        cols: fb.width / (CELL_W * scale),
        rows: fb.height / (CELL_H * scale),
        col: 0,
        row: 0,
    };
    c.fill(0, 0, fb.width, fb.height, BG);
    *CONSOLE.lock() = Some(c);
}

/// A driver cell was given frame `phys`: if it is part of the
/// framebuffer, the display is the driver's now and the console stops.
pub fn release(phys: u64) {
    let mut c = CONSOLE.lock();
    if c.as_ref().is_some_and(|c| (c.fb.phys..c.fb.phys + c.fb.size).contains(&phys)) {
        *c = None;
    }
}

pub fn print(args: fmt::Arguments) {
    if let Some(c) = CONSOLE.lock().as_mut() {
        let _ = c.write_fmt(args);
    }
}

/// For the panic path: prints unless the lock is held (output may then
/// be lost on screen; the serial port still has it).
pub fn print_panic(args: fmt::Arguments) {
    if let Some(mut g) = CONSOLE.try_lock()
        && let Some(c) = g.as_mut()
    {
        let _ = c.write_fmt(args);
    }
}

impl Console {
    fn pixel(&self, x: u32, y: u32) -> *mut u32 {
        (self.base + 4 * (u64::from(y) * u64::from(self.fb.stride) + u64::from(x))) as *mut u32
    }

    fn colour(&self, rgb: u32) -> u32 {
        match self.fb.format {
            Framebuffer::RGB => (rgb & 0xff) << 16 | (rgb & 0xff00) | (rgb >> 16 & 0xff),
            _ => rgb,
        }
    }

    fn fill(&mut self, x: u32, y: u32, w: u32, h: u32, rgb: u32) {
        let v = self.colour(rgb);
        for yy in y..(y + h).min(self.fb.height) {
            for xx in x..(x + w).min(self.fb.width) {
                // SAFETY: inside the framebuffer (`Framebuffer::usable`
                // checked that every row fits), mapped by the direct map.
                unsafe { self.pixel(xx, yy).write_volatile(v) };
            }
        }
    }

    fn glyph(&mut self, b: u8) {
        let g = match b {
            0x20..=0x7e => &FONT[usize::from(b - 0x20)],
            _ => &FONT[usize::from(b'?' - 0x20)],
        };
        let s = self.scale;
        let (x0, y0) = (self.col * CELL_W * s, self.row * CELL_H * s);
        let (fg, bg) = (self.colour(FG), self.colour(BG));
        for y in 0..CELL_H * s {
            let bits = g.get((y / s) as usize).copied().unwrap_or(0);
            for x in 0..CELL_W * s {
                let on = x / s < 5 && bits & (0x10 >> (x / s)) != 0;
                // SAFETY: as in `fill`; the cell is inside the screen
                // because `cols` and `rows` were computed from its size.
                unsafe { self.pixel(x0 + x, y0 + y).write_volatile(if on { fg } else { bg }) };
            }
        }
    }

    fn newline(&mut self) {
        self.col = 0;
        self.row = (self.row + 1) % self.rows;
        let h = CELL_H * self.scale;
        // Clear the new line and keep the one after it blank.
        for r in [self.row, (self.row + 1) % self.rows] {
            self.fill(0, r * h, self.fb.width, h, BG);
        }
    }
}

impl Write for Console {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for b in s.bytes() {
            match b {
                b'\n' => self.newline(),
                b'\r' => {}
                _ => {
                    if self.col == self.cols {
                        self.newline();
                    }
                    self.glyph(b);
                    self.col += 1;
                }
            }
        }
        Ok(())
    }
}
