// SPDX-License-Identifier: MPL-2.0
//! Boot-time debug console on the first 16550 UART (COM1).
//!
//! This is the one device the substrate drives itself, and only for
//! diagnostics. The real console will be a driver cell (Phase 2).

use crate::arch::{inb, outb};
use crate::sync::SpinLock;
use core::fmt::{self, Write};

const COM1: u16 = 0x3f8;

struct Uart {
    base: u16,
    present: bool,
}

static PORT: SpinLock<Uart> = SpinLock::new(Uart { base: COM1, present: false });

impl Uart {
    fn init(&mut self) {
        let b = self.base;
        // SAFETY: COM1 is a legacy device owned by the substrate at boot.
        unsafe {
            // Probe with the scratch register; no UART means no console.
            outb(b + 7, 0x5a);
            if inb(b + 7) != 0x5a {
                self.present = false;
                return;
            }
            outb(b + 1, 0x00); // no interrupts
            outb(b + 3, 0x80); // DLAB on
            outb(b, 0x01); // divisor 1 = 115200 baud
            outb(b + 1, 0x00);
            outb(b + 3, 0x03); // 8 data bits, no parity, 1 stop bit
            outb(b + 2, 0xc7); // FIFO on, cleared, 14-byte threshold
            outb(b + 4, 0x03); // DTR, RTS
        }
        self.present = true;
    }

    fn write_byte(&mut self, byte: u8) {
        if !self.present {
            return;
        }
        // SAFETY: as in `init`.
        unsafe {
            // Wait for the transmit holding register to empty, but never
            // forever: a wedged UART must not hang the substrate.
            for _ in 0..100_000 {
                if inb(self.base + 5) & 0x20 != 0 {
                    break;
                }
                core::hint::spin_loop();
            }
            outb(self.base, byte);
        }
    }
}

impl Write for Uart {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for b in s.bytes() {
            if b == b'\n' {
                self.write_byte(b'\r');
            }
            self.write_byte(b);
        }
        Ok(())
    }
}

pub fn init() {
    PORT.lock().init();
}

/// Prints to the serial port and the framebuffer console (`fbcon`).
pub fn print(args: fmt::Arguments) {
    let _ = PORT.lock().write_fmt(args);
    crate::fbcon::print(args);
}

/// Prints even if the lock is held (for example by code that panicked
/// while printing). Output may interleave, which beats losing it.
pub fn print_panic(args: fmt::Arguments) {
    match PORT.try_lock() {
        Some(mut g) => {
            let _ = g.write_fmt(args);
        }
        None => {
            let mut u = Uart { base: COM1, present: true };
            let _ = u.write_fmt(args);
        }
    }
    crate::fbcon::print_panic(args);
}

#[macro_export]
macro_rules! kprint {
    ($($arg:tt)*) => { $crate::serial::print(format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! kprintln {
    () => { $crate::kprint!("\n") };
    ($($arg:tt)*) => { $crate::serial::print(format_args!("{}\n", format_args!($($arg)*))) };
}
