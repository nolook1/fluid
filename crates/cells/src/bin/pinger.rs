// SPDX-License-Identifier: MPL-2.0
//! Pinger cell: measures what one `Ping` call costs from here to the
//! `ping` cell, wherever the supervisor placed the two (the cell's code
//! is the same on every rung), and what the same call costs to a `Ping`
//! inside this cell, which is what a fused placement would cost. It
//! measures when asked (`Bench`, the shell's `bench` command), so the
//! rest of the system is idle.

#![no_std]
#![no_main]

use interfaces::{Bench, Ping, PingClient, serve_bench};
use rt::{cell, sys};

rt::manifest!(b"name=pinger\nprovides=bench\nuses=ping\noutbox=yes\nheap=1\n");
rt::cell_main!(main);

struct Local;

impl Ping for Local {
    fn ping(&mut self, x: u64) -> Result<u64, u64> {
        Ok(x.wrapping_add(1))
    }

    fn crash(&mut self) -> Result<u64, u64> {
        Err(rt::idl::err::INVALID)
    }

    fn check(&mut self, _: u64) -> Result<u64, u64> {
        Err(rt::idl::err::INVALID)
    }

    fn bump(&mut self) -> Result<u64, u64> {
        Err(rt::idl::err::INVALID)
    }

    fn poison(&mut self, _: u64) -> Result<u64, u64> {
        Err(rt::idl::err::INVALID)
    }
}

/// Cycles per call of `ping`; an error if an answer was wrong.
fn measure(p: &mut dyn Ping, calls: u64) -> Result<u64, u64> {
    for i in 0..100 {
        p.ping(i)?; // warm up
    }
    let t0 = sys::rdtsc();
    for i in 0..calls {
        let x = core::hint::black_box(i);
        if p.ping(x)? != x + 1 {
            return Err(rt::idl::err::INVALID);
        }
    }
    Ok((sys::rdtsc() - t0) / calls.max(1))
}

struct Pinger;

impl Bench for Pinger {
    fn remote(&mut self, calls: u64) -> Result<u64, u64> {
        measure(&mut PingClient::new(cell::USES), calls)
    }

    fn local(&mut self, calls: u64) -> Result<u64, u64> {
        measure(&mut Local, calls)
    }

    fn crash(&mut self) -> Result<u64, u64> {
        // The shell replays this request and this cell has an outbox, so
        // the replay runs here again: it reports the crash instead.
        if rt::outbox::replaying() {
            return Err(rt::idl::err::RESTARTED);
        }
        panic!("crashing on request")
    }

    fn crash_server(&mut self) -> Result<u64, u64> {
        match PingClient::new(cell::USES).crash() {
            Ok(_) => Err(rt::idl::err::INVALID),
            Err(e) => Ok(e),
        }
    }

    fn check(&mut self, x: u64) -> Result<u64, u64> {
        PingClient::new(cell::USES).check(x)
    }

    fn logged(&mut self) -> Result<u64, u64> {
        let n = PingClient::new(cell::USES).bump()?;
        if !rt::outbox::replaying() {
            panic!("crashing after an irreversible call (outbox test)");
        }
        Ok(n)
    }

    fn logged_many(&mut self, n: u64) -> Result<u64, u64> {
        let mut ping = PingClient::new(cell::USES);
        let mut last = 0;
        for _ in 0..n {
            last = ping.bump()?;
        }
        if !rt::outbox::replaying() {
            panic!("crashing after {n} irreversible calls (outbox overflow test)");
        }
        Ok(last)
    }

    fn poison(&mut self, x: u64) -> Result<u64, u64> {
        // Like a client with a shared buffer: it attaches a frame first, so
        // after every crash the client sends ATTACH again before it
        // retries. Those must not count as progress, or the supervisor's
        // crash streak would restart and quarantine would never come.
        // (ping refuses the frame; the ATTACH still reaches its server.)
        let mut ping = PingClient::new(cell::USES);
        let _ = ping.attach(cell::HEAP_FRAMES);
        match ping.poison(x) {
            Ok(v) => Ok(v),
            Err(e) => Ok(e),
        }
    }
}

fn main() -> ! {
    serve_bench(&mut Pinger, cell::SERVE, cell::FIRST_FREE)
}
