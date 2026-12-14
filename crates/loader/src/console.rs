// SPDX-License-Identifier: MPL-2.0
//! Text output through the firmware console, until boot services exit.

use crate::uefi::SimpleTextOutput;
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicPtr, Ordering};

static CONSOLE: AtomicPtr<SimpleTextOutput> = AtomicPtr::new(core::ptr::null_mut());

pub fn init(con_out: *mut SimpleTextOutput) {
    CONSOLE.store(con_out, Ordering::Relaxed);
}

/// Called right after ExitBootServices; later output is dropped.
pub fn disable() {
    CONSOLE.store(core::ptr::null_mut(), Ordering::Relaxed);
}

struct Console;

impl Write for Console {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let out = CONSOLE.load(Ordering::Relaxed);
        if out.is_null() {
            return Ok(());
        }
        let mut buf = [0u16; 129];
        let mut n = 0;
        let flush = |buf: &mut [u16; 129], n: &mut usize| {
            buf[*n] = 0;
            // SAFETY: `out` is the firmware console, valid until
            // ExitBootServices (after which it is null), and `buf` is
            // NUL-terminated.
            unsafe { ((*out).output_string)(out, buf.as_ptr()) };
            *n = 0;
        };
        for c in s.chars() {
            if n + 2 >= 128 {
                flush(&mut buf, &mut n);
            }
            if c == '\n' {
                buf[n] = '\r' as u16;
                n += 1;
            }
            let mut units = [0u16; 2];
            for u in c.encode_utf16(&mut units) {
                buf[n] = *u;
                n += 1;
            }
        }
        flush(&mut buf, &mut n);
        Ok(())
    }
}

pub fn print(args: fmt::Arguments) {
    let _ = Console.write_fmt(args);
}

#[macro_export]
macro_rules! println {
    ($($arg:tt)*) => { $crate::console::print(format_args!("{}\n", format_args!($($arg)*))) };
}
