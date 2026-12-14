// SPDX-License-Identifier: MPL-2.0
//! RAM disk cell: a `Block` device in the cell's own memory (Phase 8).
//!
//! It is the far end of the fused storage path (store → ramdisk): it
//! touches no hardware, so it can run on every rung, and its blocks are
//! part of its checkpointed memory, so a fused group with it rolls back
//! consistently. With fault injection it crashes in the middle of a
//! write, after copying half of the block.

#![no_std]
#![no_main]

use cells::Shared;
use interfaces::{Block, serve_block};
use rt::cell;
use rt::idl::err;

rt::manifest!(b"name=ramdisk\nprovides=ramdisk\ncheckpoint=yes\n");
rt::cell_main!(main);

pub const BLOCKS: usize = 16;
const INJECT_RATE: u64 = 24;

static mut DISK: [[u8; 4096]; BLOCKS] = [[0; 4096]; BLOCKS];

struct Disk {
    shared: Option<Shared>,
}

fn block(b: u64) -> Result<&'static mut [u8; 4096], u64> {
    if b as usize >= BLOCKS {
        return Err(err::INVALID);
    }
    // SAFETY: this cell has one thread of control at a time (its server
    // loop, or a fused caller's request), so no other reference is live.
    let disk = &raw mut DISK;
    Ok(unsafe { &mut (*disk)[b as usize] })
}

impl Block for Disk {
    fn capacity(&mut self) -> Result<u64, u64> {
        Ok(BLOCKS as u64)
    }

    fn read(&mut self, b: u64) -> Result<u64, u64> {
        let buf = self.shared.as_ref().ok_or(err::NOT_ATTACHED)?.bytes();
        buf.copy_from_slice(block(b)?);
        Ok(0)
    }

    fn write(&mut self, b: u64) -> Result<u64, u64> {
        let buf = self.shared.as_ref().ok_or(err::NOT_ATTACHED)?.bytes();
        let dst = block(b)?;
        dst[..2048].copy_from_slice(&buf[..2048]);
        cells::maybe_crash("ramdisk: halfway through a write", INJECT_RATE);
        dst[2048..].copy_from_slice(&buf[2048..]);
        Ok(0)
    }

    fn attach(&mut self, slot: u64) -> Result<u64, u64> {
        self.shared = Some(Shared(cell::map_attached(slot).map_err(|e| e as u64)?));
        Ok(0)
    }
}

fn main() -> ! {
    serve_block(&mut Disk { shared: None }, cell::SERVE, cell::FIRST_FREE)
}
