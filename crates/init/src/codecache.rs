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
//! Entries live in init's memory, and on disk as files `code-<key>` in
//! the file system (`crate::diskcache` moves them). The disk is outside
//! what init trusts: an entry read from it is parsed defensively and used
//! only if its signature checks out, so a forged or torn file costs a
//! compile, never wrong code. Entries signed with the fallback key (no
//! TPM) are not stored: that key changes every boot, so they could never
//! be used again.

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
    /// Already in the file system.
    stored: bool,
    /// Read from the file system (not compiled during this boot).
    from_disk: bool,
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
                "codecache: {name} loaded from the cache{}, signature checked ({})",
                if e.from_disk { " on disk" } else { "" },
                if c.device.tpm() { "TPM key" } else { "fallback key, not TPM-backed" }
            );
            return e.compiled.clone();
        }
        println!("codecache: {name}'s cache entry failed its signature check; dropped and compiled again");
        c.entries.swap_remove(i);
    }
    let compiled = cellir::x64::compile_with(module, links, &l.options);
    match c.device.sign(&digest(&key, &compiled)) {
        Some(mac) => c.entries.push(Entry { key, compiled: compiled.clone(), mac, stored: false, from_disk: false }),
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

/// Name of an entry's file: `code-` and the first 16 bytes of its key.
fn file_name(key: &[u8; 32], out: &mut [u8; 37]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out[..5].copy_from_slice(b"code-");
    for (i, b) in key[..16].iter().enumerate() {
        out[5 + 2 * i] = HEX[usize::from(b >> 4)];
        out[6 + 2 * i] = HEX[usize::from(b & 15)];
    }
}

/// Format of an entry on disk (little-endian): magic, key, signature,
/// `exit`, the number of functions, signatures and code bytes, then the
/// three arrays.
const MAGIC: &[u8; 8] = b"FLCODE01";
const HEADER: usize = 8 + 32 + 32 + 4 + 4 + 4 + 4;
/// Larger than any cell's code, so a corrupt length cannot make init
/// allocate without bound.
const MAX_ENTRY: usize = 1 << 20;

fn encode(e: &Entry, out: &mut Vec<u8>) {
    let c = &e.compiled;
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&e.key);
    out.extend_from_slice(&e.mac);
    for n in [c.exit, c.funcs.len() as u32, c.sigs.len() as u32, c.code.len() as u32] {
        out.extend_from_slice(&n.to_le_bytes());
    }
    for f in &c.funcs {
        out.extend_from_slice(&f.to_le_bytes());
    }
    for s in &c.sigs {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out.extend_from_slice(&c.code);
}

/// Decodes an entry read from the disk. Checks only the format: the
/// signature is checked when the entry is used.
fn decode(b: &[u8]) -> Option<Entry> {
    let u32_at = |at: usize| Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?));
    if b.len() < HEADER || b.len() > MAX_ENTRY || &b[..8] != MAGIC {
        return None;
    }
    let key: [u8; 32] = b[8..40].try_into().ok()?;
    let mac: [u8; 32] = b[40..72].try_into().ok()?;
    let (exit, nf, ns, nc) = (u32_at(72)?, u32_at(76)? as usize, u32_at(80)? as usize, u32_at(84)? as usize);
    // Checked arithmetic: the counts come from the disk.
    let sigs_at = HEADER.checked_add(nf.checked_mul(4)?)?;
    let code_at = sigs_at.checked_add(ns.checked_mul(8)?)?;
    if code_at.checked_add(nc)? != b.len() {
        return None;
    }
    let funcs = b[HEADER..sigs_at].chunks_exact(4).map(|x| u32::from_le_bytes([x[0], x[1], x[2], x[3]])).collect();
    let sigs = b[sigs_at..code_at].chunks_exact(8).map(|x| u64::from_le_bytes(x.try_into().unwrap())).collect();
    let compiled = Compiled { code: b[code_at..].to_vec(), funcs, sigs, exit };
    Some(Entry { key, compiled, mac, stored: true, from_disk: true })
}

/// The entries not yet in the file system, as records for
/// `crate::diskcache`: name length (1 byte), name, data length (u32),
/// data. Marks them stored. Empty without a TPM key (see the module
/// notes).
pub fn unstored(s: &mut Slots) -> Vec<u8> {
    let c = cache(s);
    let mut out = Vec::new();
    if !c.device.tpm() {
        return out;
    }
    for e in c.entries.iter_mut().filter(|e| !e.stored) {
        let mut name = [0u8; 37];
        file_name(&e.key, &mut name);
        out.push(name.len() as u8);
        out.extend_from_slice(&name);
        let at = out.len();
        out.extend_from_slice(&[0; 4]);
        encode(e, &mut out);
        let len = (out.len() - at - 4) as u32;
        out[at..at + 4].copy_from_slice(&len.to_le_bytes());
        e.stored = true;
    }
    out
}

/// Adds entries read from the file system: records of a length (u32)
/// and an entry. Returns how many were well-formed and new.
pub fn load(records: &[u8], s: &mut Slots) -> usize {
    let c = cache(s);
    let mut at = 0;
    let mut added = 0;
    while let Some(len) = records.get(at..at + 4).map(|x| u32::from_le_bytes(x.try_into().unwrap()) as usize) {
        let Some(b) = records.get(at + 4..(at + 4).saturating_add(len)) else { break };
        at += 4 + len;
        if let Some(e) = decode(b)
            && !c.entries.iter().any(|x| x.key == e.key)
        {
            c.entries.push(e);
            added += 1;
        }
    }
    added
}

/// Whether entries are worth storing (a TPM-backed key).
pub fn persistent(s: &mut Slots) -> bool {
    cache(s).device.tpm()
}
