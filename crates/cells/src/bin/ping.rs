// SPDX-License-Identifier: MPL-2.0
//! Ping cell: serves `Ping`, the smallest service there is, so that
//! `pinger` can measure the cost of one call between cells.

#![no_std]
#![no_main]

use interfaces::{Ping, serve_ping};
use rt::cell;

rt::manifest!(b"name=ping\nprovides=ping\n");
rt::cell_main!(main);

struct Server {
    bumps: u64,
}

impl Ping for Server {
    fn ping(&mut self, x: u64) -> Result<u64, u64> {
        Ok(x.wrapping_add(1))
    }

    fn crash(&mut self) -> Result<u64, u64> {
        panic!("crashing on request")
    }

    fn check(&mut self, x: u64) -> Result<u64, u64> {
        let x = core::hint::black_box(x);
        let y = x as u32;
        let got = [x.leading_zeros(), x.trailing_zeros(), x.count_ones(), y.leading_zeros(), y.trailing_zeros()];
        let want = [leading(x, 64), trailing(x, 64), ones(x), leading(y.into(), 32), trailing(y.into(), 32)];
        const WHAT: [&str; 5] =
            ["leading_zeros", "trailing_zeros", "count_ones", "leading_zeros (u32)", "trailing_zeros (u32)"];
        for i in 0..got.len() {
            if got[i] != want[i] {
                panic!("check({x:#x}): {} gave {}, counting bit by bit gives {}", WHAT[i], got[i], want[i]);
            }
        }
        Ok(got[0].into())
    }

    fn bump(&mut self) -> Result<u64, u64> {
        self.bumps += 1;
        Ok(self.bumps)
    }

    fn poison(&mut self, x: u64) -> Result<u64, u64> {
        if core::hint::black_box(x) == 13 {
            panic!("poison({x}): this request crashes the cell every time");
        }
        Ok(x)
    }
}

/// Leading zeros of the low `bits` bits of `x`, one bit at a time.
fn leading(x: u64, bits: u32) -> u32 {
    let mut n = 0;
    while n < bits && x >> (bits - 1 - n) & 1 == 0 {
        n += 1;
    }
    n
}

fn trailing(x: u64, bits: u32) -> u32 {
    let mut n = 0;
    while n < bits && x >> n & 1 == 0 {
        n += 1;
    }
    n
}

fn ones(x: u64) -> u32 {
    (0..64).map(|i| (x >> i & 1) as u32).sum()
}

fn main() -> ! {
    serve_ping(&mut Server { bumps: 0 }, cell::SERVE, cell::FIRST_FREE)
}
