// SPDX-License-Identifier: MPL-2.0
//! Key-value cell: a small table kept only in memory, serving `Kv`.
//!
//! It exists to exercise copy-on-write checkpoints (`checkpoint=yes`):
//! its state is not on any disk, so restarting it from its image would
//! lose everything, and an insert updates two things (the entry and the
//! running sum) that a crash in between would leave inconsistent. With
//! fault injection it crashes exactly there.

#![no_std]
#![no_main]

use interfaces::{Kv, serve_kv};
use rt::cell;
use rt::idl::err;

rt::manifest!(b"name=kv\nprovides=kv\ncheckpoint=yes\n");
rt::cell_main!(main);

const CAPACITY: usize = 256;
const INJECT_RATE: u64 = 12;

struct Table {
    keys: [u64; CAPACITY],
    values: [u64; CAPACITY],
    len: usize,
    /// Sum of all values: must always equal the sum over the table.
    sum: u64,
}

impl Kv for Table {
    fn put(&mut self, key: u64, value: u64) -> Result<u64, u64> {
        cells::maybe_crash("kv: before the insert", INJECT_RATE);
        let i = match self.keys[..self.len].iter().position(|k| *k == key) {
            Some(i) => {
                self.sum = self.sum.wrapping_sub(self.values[i]);
                i
            }
            None if self.len < CAPACITY => {
                self.keys[self.len] = key;
                self.len += 1;
                self.len - 1
            }
            None => return Err(err::NO_SPACE),
        };
        self.values[i] = value;
        cells::maybe_crash("kv: between the entry and the sum", INJECT_RATE);
        self.sum = self.sum.wrapping_add(value);
        Ok(0)
    }

    fn get(&mut self, key: u64) -> Result<u64, u64> {
        let i = self.keys[..self.len].iter().position(|k| *k == key).ok_or(err::NOT_FOUND)?;
        Ok(self.values[i])
    }

    fn len(&mut self) -> Result<u64, u64> {
        Ok(self.len as u64)
    }

    fn sum(&mut self) -> Result<u64, u64> {
        Ok(self.sum)
    }
}

fn main() -> ! {
    let mut t = Table { keys: [0; CAPACITY], values: [0; CAPACITY], len: 0, sum: 0 };
    serve_kv(&mut t, cell::SERVE, cell::FIRST_FREE)
}
