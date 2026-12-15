// SPDX-License-Identifier: MPL-2.0
//! Store cell: a key-value store in the blocks of a block device (Phase 8).
//!
//! Key `k` lives in block `k % blocks`, which holds up to 255 (key, value)
//! pairs after a count. A put reads and writes that block; a get reads it.
//! With the ramdisk cell this is the storage path the fused rung is
//! measured on: `bench` runs it through the ramdisk cell, wherever the
//! supervisor placed the two, and `local` runs the same code against a
//! block device inside this cell, which is what "monolithic" means here.
//!
//! `checkpoint=yes`: when fused with the ramdisk, the two are one recovery
//! unit, checkpointed after each request and rolled back together.

#![no_std]
#![no_main]

use cells::Shared;
use interfaces::{Block, BlockClient, Ping, PingClient, Store, serve_store};
use rt::cell::{self, HEAP_FRAMES, heap};
use rt::idl::err;
use rt::sys;

rt::manifest!(b"name=store\nprovides=store\nuses=ramdisk,ping?\nheap=1\ncheckpoint=yes\n");
rt::cell_main!(main);

const SLOTS: usize = 255;

/// A block device and the page its blocks travel through.
trait Disk {
    fn blocks(&self) -> u64;
    fn read(&mut self, b: u64) -> Result<(), u64>;
    fn write(&mut self, b: u64) -> Result<(), u64>;
    fn buf(&mut self) -> &mut [u8; 4096];
}

struct Remote {
    dev: BlockClient,
    shared: Shared,
    blocks: u64,
}

impl Disk for Remote {
    fn blocks(&self) -> u64 {
        self.blocks
    }
    fn read(&mut self, b: u64) -> Result<(), u64> {
        self.dev.read(b).map(|_| ())
    }
    fn write(&mut self, b: u64) -> Result<(), u64> {
        self.dev.write(b).map(|_| ())
    }
    fn buf(&mut self) -> &mut [u8; 4096] {
        self.shared.bytes()
    }
}

/// The same device inside this cell.
struct Local {
    disk: [[u8; 4096]; 16],
    buf: [u8; 4096],
}

impl Disk for Local {
    fn blocks(&self) -> u64 {
        16
    }
    fn read(&mut self, b: u64) -> Result<(), u64> {
        self.buf.copy_from_slice(self.disk.get(b as usize).ok_or(err::INVALID)?);
        Ok(())
    }
    fn write(&mut self, b: u64) -> Result<(), u64> {
        self.disk.get_mut(b as usize).ok_or(err::INVALID)?.copy_from_slice(&self.buf);
        Ok(())
    }
    fn buf(&mut self) -> &mut [u8; 4096] {
        &mut self.buf
    }
}

fn word(buf: &[u8; 4096], i: usize) -> u64 {
    u64::from_le_bytes(buf[i * 8..i * 8 + 8].try_into().unwrap_or([0; 8]))
}

fn set_word(buf: &mut [u8; 4096], i: usize, v: u64) {
    buf[i * 8..i * 8 + 8].copy_from_slice(&v.to_le_bytes());
}

fn put(d: &mut dyn Disk, key: u64, value: u64) -> Result<u64, u64> {
    let b = key % d.blocks();
    d.read(b)?;
    let buf = d.buf();
    let n = (word(buf, 0) as usize).min(SLOTS);
    let at = (0..n).find(|&i| word(buf, 1 + 2 * i) == key).unwrap_or(n);
    if at == SLOTS {
        return Err(err::NO_SPACE);
    }
    set_word(buf, 1 + 2 * at, key);
    set_word(buf, 2 + 2 * at, value);
    if at == n {
        set_word(buf, 0, n as u64 + 1);
    }
    d.write(b)?;
    Ok(0)
}

fn get(d: &mut dyn Disk, key: u64) -> Result<u64, u64> {
    d.read(key % d.blocks())?;
    let buf = d.buf();
    let n = (word(buf, 0) as usize).min(SLOTS);
    (0..n).find(|&i| word(buf, 1 + 2 * i) == key).map(|i| word(buf, 2 + 2 * i)).ok_or(err::NOT_FOUND)
}

/// `ops` puts then `ops` gets of keys far from the shell's; cycles per op.
fn bench(d: &mut dyn Disk, ops: u64) -> Result<u64, u64> {
    const BASE: u64 = 1 << 40;
    let t0 = sys::rdtsc();
    for i in 0..ops {
        put(d, BASE + i, i * 3)?;
    }
    for i in 0..ops {
        if get(d, BASE + i)? != i * 3 {
            return Err(err::INVALID);
        }
    }
    Ok((sys::rdtsc() - t0) / (2 * ops).max(1))
}

struct Server {
    remote: Remote,
}

static mut LOCAL: Local = Local { disk: [[0; 4096]; 16], buf: [0; 4096] };

impl Store for Server {
    fn put(&mut self, key: u64, value: u64) -> Result<u64, u64> {
        put(&mut self.remote, key, value)
    }
    fn get(&mut self, key: u64) -> Result<u64, u64> {
        get(&mut self.remote, key)
    }
    fn bench(&mut self, ops: u64) -> Result<u64, u64> {
        bench(&mut self.remote, ops.min(SLOTS as u64 * 8))
    }
    fn stray(&mut self, addr: u64) -> Result<u64, u64> {
        // Test builds only: addresses 1 and 2 make the sandbox host fault
        // in its own code while it serves this cell (see the host).
        #[cfg(all(feature = "host-fault", target_arch = "x86"))]
        if addr == 1 || addr == 2 {
            sys::raw(rt::sandbox::HOST_FAULT, [addr, 0, 0, 0, 0, 0]);
            return Ok(0);
        }
        #[cfg(all(feature = "planted-bug", target_arch = "x86"))]
        {
            unsafe extern "C" {
                /// The planted compiler bug: an unchecked store.
                fn fluid_poke(addr: u64, value: u64);
            }
            // SAFETY: none: this is the bug under test.
            unsafe { fluid_poke(addr, 0xdead_beef) };
            Ok(0)
        }
        #[cfg(not(all(feature = "planted-bug", target_arch = "x86")))]
        {
            let _ = addr;
            Err(err::UNSUPPORTED)
        }
    }

    fn poison(&mut self, x: u64) -> Result<u64, u64> {
        match PingClient::new(cell::USES + 1).poison(x) {
            Ok(v) => Ok(v),
            Err(e) => Ok(e),
        }
    }

    fn local(&mut self, ops: u64) -> Result<u64, u64> {
        // SAFETY: one request at a time; nothing else uses LOCAL.
        let local = &raw mut LOCAL;
        let l = unsafe { &mut *local };
        for b in l.disk.iter_mut() {
            b.fill(0);
        }
        bench(l, ops.min(SLOTS as u64 * 8))
    }
}

fn main() -> ! {
    let mut dev = BlockClient::new(cell::USES);
    let blocks = match (dev.attach(HEAP_FRAMES), dev.capacity()) {
        (Ok(_), Ok(n)) if n > 0 => n.min(16),
        _ => {
            rt::println!("store: no block device; not serving");
            sys::abort()
        }
    };
    let mut s = Server { remote: Remote { dev, shared: Shared(heap(0)), blocks } };
    serve_store(&mut s, cell::SERVE, cell::FIRST_FREE)
}
