// SPDX-License-Identifier: MPL-2.0
//! The native-code cache (Phase 9): compiled IR cells, kept so that the
//! same cell is not compiled twice, each entry signed with the device key
//! (`crate::tpm`) and checked before its code is mapped executable.
//!
//! An entry's key is everything the code depends on: the IR's hash, the
//! compiler's digest, the CPU profile, the optimisation profile and the
//! fused-call links. Its signature is an HMAC under the device key over a
//! hash of the key and the compiled code with its tables.
//!
//! Where it stands: entries live in init's memory and are used when the
//! sandbox host restarts (a fault in the host's own code), so the
//! signature only starts to matter once entries are stored outside init.
//! That is the plan for Phase 10 (code pages of idle cells dropped and
//! reloaded, compile on demand), which needs a file system that holds
//! files of a few hundred KiB and the disk stack started before the
//! sandbox.

use alloc::vec::Vec;

use cellir::Module;
use cellir::sha256::Sha256;
use cellir::x64::{Compiled, Link};
use rt::println;

use crate::Slots;
use crate::lowering::{self, Lowering};
use crate::tpm::Key;

struct Entry {
    key: [u8; 32],
    compiled: Compiled,
    mac: [u8; 32],
}

struct Cache {
    device: Key,
    entries: Vec<Entry>,
}

static mut CACHE: Option<Cache> = None;

fn cache(s: &mut Slots) -> &'static mut Cache {
    // SAFETY: init has one thread while it loads cells; nothing else holds
    // a reference across calls.
    let p = &raw mut CACHE;
    unsafe { (*p).get_or_insert_with(|| Cache { device: Key::new(s), entries: Vec::new() }) }
}

/// Makes the device key (finding the TPM), before any cell is compiled.
pub fn init(s: &mut Slots) {
    cache(s);
}

/// What an entry's code depends on.
fn key_of(ir: &[u8; 32], l: &Lowering, links: &[Link]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"fluid code key v1");
    h.update(ir);
    h.update(lowering::compiler().as_bytes());
    h.update(&l.options.cpu.bits().to_le_bytes());
    h.update(&[l.options.optimise as u8]);
    h.update(&l.profile.encode());
    for k in links {
        for w in [k.ep, k.ctx, k.badge] {
            h.update(&w.to_le_bytes());
        }
    }
    h.finish()
}

/// What the device key signs: the entry's key, its code and its tables.
fn digest(key: &[u8; 32], c: &Compiled) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"fluid code v1");
    h.update(key);
    h.update(&c.exit.to_le_bytes());
    for f in &c.funcs {
        h.update(&f.to_le_bytes());
    }
    for s in &c.sigs {
        h.update(&s.to_le_bytes());
    }
    h.update(&(c.code.len() as u64).to_le_bytes());
    h.update(&c.code);
    h.finish()
}

/// Constant-time comparison.
fn same(a: &[u8; 32], b: &[u8; 32]) -> bool {
    a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

/// The compiled code for `module` (already optimised and validated):
/// from the cache if an entry is there and its signature checks out,
/// compiled (and cached) otherwise.
pub fn get(name: &str, ir: &[u8; 32], module: &Module, links: &[Link], l: &Lowering, s: &mut Slots) -> Compiled {
    let c = cache(s);
    let key = key_of(ir, l, links);
    if let Some(i) = c.entries.iter().position(|e| e.key == key) {
        let e = &c.entries[i];
        let ok = c.device.sign(&digest(&key, &e.compiled)).is_some_and(|m| same(&m, &e.mac));
        if ok {
            println!(
                "codecache: {name} loaded from the cache, signature checked ({})",
                if c.device.tpm() { "TPM key" } else { "fallback key, not TPM-backed" }
            );
            return e.compiled.clone();
        }
        println!("codecache: {name}'s cache entry failed its signature check; dropped and compiled again");
        c.entries.swap_remove(i);
    }
    let compiled = cellir::x64::compile_with(module, links, &l.options);
    match c.device.sign(&digest(&key, &compiled)) {
        Some(mac) => c.entries.push(Entry { key, compiled: compiled.clone(), mac }),
        None => println!("codecache: could not sign {name}'s code; not cached"),
    }
    #[cfg(feature = "tamper-cache")]
    if name == "store"
        && let Some(e) = c.entries.last_mut()
        && let Some(b) = e.compiled.code.get_mut(64)
    {
        // Test builds only: what a tampered or torn entry looks like.
        *b ^= 0x01;
        println!("codecache: (test build) flipped one bit of store's cached code");
    }
    compiled
}
