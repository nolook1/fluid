// SPDX-License-Identifier: MPL-2.0
//! Console cell: drives the 16550 UART on COM1 and serves `Console`.
//!
//! Receives through the UART's interrupt (ISA IRQ 4); transmits by polling
//! the line-status register. Only one client at a time: the shared frame
//! is whichever was attached last.

#![no_std]
#![no_main]

use cells::Shared;
use interfaces::{Console, serve_console};
use rt::cell::{self, IRQ, IRQ_NOTE, PORTS};
use rt::idl::err;
use rt::sys;

rt::manifest!(b"name=console\nprovides=console\noutbox=yes\nports=0x3f8+8\nirq=isa:4\n");
rt::cell_main!(main);

const COM1: u64 = 0x3f8;
const DATA: u64 = COM1;
const IER: u64 = COM1 + 1;
const MCR: u64 = COM1 + 4;
const LSR: u64 = COM1 + 5;
const LSR_DATA_READY: u64 = 1;
const LSR_THR_EMPTY: u64 = 0x20;

fn inb(port: u64) -> u8 {
    sys::port_in(PORTS, port, 1).unwrap_or(0) as u8
}

fn outb(port: u64, v: u8) {
    let _ = sys::port_out(PORTS, port, 1, u64::from(v));
}

fn put(b: u8) {
    while u64::from(inb(LSR)) & LSR_THR_EMPTY == 0 {
        core::hint::spin_loop();
    }
    outb(DATA, b);
}

fn put_all(bytes: &[u8]) {
    for &b in bytes {
        if b == b'\n' {
            put(b'\r');
        }
        put(b);
    }
}

struct Uart {
    shared: Option<Shared>,
}

impl Uart {
    /// Next received byte; sleeps on the interrupt when none is waiting.
    fn get(&mut self) -> u8 {
        loop {
            if u64::from(inb(LSR)) & LSR_DATA_READY != 0 {
                return inb(DATA);
            }
            // Drained: re-arm the line, check once more (a byte may have
            // arrived before the unmask), then sleep.
            let _ = sys::irq_ack(IRQ);
            if u64::from(inb(LSR)) & LSR_DATA_READY != 0 {
                continue;
            }
            let _ = sys::wait(IRQ_NOTE);
        }
    }
}

impl Console for Uart {
    fn write(&mut self, len: u64) -> Result<u64, u64> {
        let s = self.shared.as_ref().ok_or(err::NOT_ATTACHED)?;
        let len = len.min(4096) as usize;
        // Text written again after a crash is only a repeated line on the
        // screen, so an interrupted write is redone.
        rt::outbox::device(rt::outbox::Repeat::Safe, || {
            put_all(&s.bytes()[..len]);
            Ok(len as u64)
        })
    }

    fn read_line(&mut self, max: u64) -> Result<u64, u64> {
        let s = self.shared.as_ref().ok_or(err::NOT_ATTACHED)?.0;
        let buf = Shared(s).bytes();
        let max = max.min(4096) as usize;
        // The keys a crashed attempt read are gone: a replay must not wait
        // for another line as if nothing had been typed, so it answers
        // `UNCERTAIN` (the shell prompts again).
        rt::outbox::device(rt::outbox::Repeat::Never, || {
            let mut n = 0;
            loop {
                match self.get() {
                    b'\r' | b'\n' => {
                        put_all(b"\n");
                        return Ok(n as u64);
                    }
                    0x08 | 0x7f => {
                        if n > 0 {
                            n -= 1;
                            put_all(b"\x08 \x08");
                        }
                    }
                    b @ 0x20..0x7f if n < max => {
                        buf[n] = b;
                        n += 1;
                        put(b);
                    }
                    _ => {}
                }
            }
        })
    }

    fn attach(&mut self, slot: u64) -> Result<u64, u64> {
        let v = cell::map_attached(slot).map_err(|e| e as u64)?;
        self.shared = Some(Shared(v));
        Ok(0)
    }
}

fn main() -> ! {
    sys::irq_bind(IRQ, IRQ_NOTE).expect("bind IRQ 4");
    // The substrate set the line speed and format at boot. Enable the
    // received-data interrupt, and OUT2, which gates the UART's interrupt
    // line on PC hardware (plus DTR and RTS).
    outb(IER, 0x01);
    outb(MCR, 0x0b);
    while u64::from(inb(LSR)) & LSR_DATA_READY != 0 {
        let _ = inb(DATA); // discard anything typed before we were ready
    }
    serve_console(&mut Uart { shared: None }, cell::SERVE, cell::FIRST_FREE)
}
