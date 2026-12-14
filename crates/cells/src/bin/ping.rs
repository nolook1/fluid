// SPDX-License-Identifier: MPL-2.0
//! Ping cell: serves `Ping`, the smallest service there is, so that
//! `pinger` can measure the cost of one call between cells.

#![no_std]
#![no_main]

use interfaces::{Ping, serve_ping};
use rt::cell;

rt::manifest!(b"name=ping\nprovides=ping\n");
rt::cell_main!(main);

struct Server;

impl Ping for Server {
    fn ping(&mut self, x: u64) -> Result<u64, u64> {
        Ok(x.wrapping_add(1))
    }

    fn crash(&mut self) -> Result<u64, u64> {
        panic!("crashing on request")
    }
}

fn main() -> ! {
    serve_ping(&mut Server, cell::SERVE, cell::FIRST_FREE)
}
