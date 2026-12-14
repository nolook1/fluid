// SPDX-License-Identifier: MPL-2.0
//! The TPM 2.0 device key that signs the native-code cache (Phase 9).
//!
//! Only what the cache needs: the TIS (FIFO) interface at locality 0, and
//! three commands. `TPM2_CreatePrimary` derives an HMAC key in the owner
//! hierarchy from the TPM's seed, so it is the same key on every boot of
//! the same machine and never leaves the TPM; `TPM2_HMAC` signs with it.
//! `TPM2_Startup` is sent in case the firmware did not.
//!
//! The key is symmetric: only this machine can check what it signed, which
//! is all a per-machine cache needs. Without a TPM (the MacBook Pro has
//! none we know of; QEMU has one only with swtpm attached), [`Key`] falls
//! back to a key made from `rdrand` (or, without it, the time stamp
//! counter) at boot and held in init's memory. That
//! fallback is labelled wherever it is used: it does not survive a reboot
//! and protects nothing init's own memory does not already protect.

use rt::println;
use rt::sys::{self, init_slots as slots, perm};

use crate::Slots;

/// The TIS registers' physical address (locality 0) and where init maps
/// them (above the checkpoint windows and the mover's pages, see
/// `crate::supervisor`).
const TIS_PHYS: u64 = 0xfed4_0000;
const TIS_VIRT: u64 = 0x6800_0000;

const ACCESS: u64 = 0x000;
const STS: u64 = 0x018;
const FIFO: u64 = 0x024;
const DID_VID: u64 = 0xf00;

const ACCESS_VALID: u8 = 0x80;
const ACCESS_ACTIVE: u8 = 0x20;
const ACCESS_REQUEST: u8 = 0x02;
const STS_VALID: u32 = 0x80;
const STS_READY: u32 = 0x40;
const STS_GO: u32 = 0x20;
const STS_AVAIL: u32 = 0x10;

const ST_NO_SESSIONS: u16 = 0x8001;
const ST_SESSIONS: u16 = 0x8002;
const CC_CREATE_PRIMARY: u32 = 0x131;
const CC_STARTUP: u32 = 0x144;
const CC_HMAC: u32 = 0x155;
const RH_OWNER: u32 = 0x4000_0001;
const RS_PW: u32 = 0x4000_0009;
const ALG_KEYEDHASH: u16 = 0x0008;
const ALG_SHA256: u16 = 0x000b;
const ALG_HMAC: u16 = 0x0005;
/// fixedTPM | fixedParent | sensitiveDataOrigin | userWithAuth | noDA |
/// sign. noDA: the key has no password to guess, and without it the TPM
/// counts every boot that did not shut it down cleanly as a failed
/// authorisation, until it locks the key out.
const KEY_ATTRIBUTES: u32 = 1 << 1 | 1 << 4 | 1 << 5 | 1 << 6 | 1 << 10 | 1 << 18;
/// Bounds every wait on the TPM.
const SPINS: u32 = 2_000_000;

/// The key that signs cache entries.
pub enum Key {
    /// An HMAC key inside the TPM (its transient handle).
    Tpm(u32),
    /// No TPM: a key from `rdrand`, for this boot only.
    Memory([u8; 32]),
}

impl Key {
    /// Finds the TPM and makes the device key, or falls back.
    pub fn new(s: &mut Slots) -> Key {
        match open(s).and_then(|()| primary()) {
            Ok(h) => {
                println!("tpm: TPM 2.0 found; native-code cache entries are signed with an HMAC key held in the TPM");
                Key::Tpm(h)
            }
            Err(why) => {
                println!(
                    "tpm: {why}; native-code cache entries are signed with a key in init's memory, for this boot only \
                     (fallback, not TPM-backed)"
                );
                let mut k = [0u8; 32];
                for c in k.chunks_mut(8) {
                    c.copy_from_slice(&rdrand().to_le_bytes());
                }
                Key::Memory(k)
            }
        }
    }

    pub fn tpm(&self) -> bool {
        matches!(self, Key::Tpm(_))
    }

    /// HMAC-SHA-256 of `digest` (a 32-byte hash) under the device key.
    pub fn sign(&self, digest: &[u8; 32]) -> Option<[u8; 32]> {
        match self {
            Key::Tpm(h) => match hmac(*h, digest) {
                Ok(m) => Some(m),
                Err(Rc(rc)) => {
                    println!("tpm: TPM2_HMAC failed (response code {rc:#x})");
                    None
                }
            },
            Key::Memory(k) => Some(cellir::sha256::hmac(k, digest)),
        }
    }
}

fn rdrand() -> u64 {
    let has = core::arch::x86_64::__cpuid_count(1, 0).ecx & (1 << 30) != 0;
    for _ in 0..if has { 100 } else { 0 } {
        let (v, ok): (u64, u8);
        // SAFETY: rdrand touches no memory; CPUID said the CPU has it.
        unsafe { core::arch::asm!("rdrand {}", "setc {}", out(reg) v, out(reg_byte) ok, options(nomem, nostack)) };
        if ok == 1 {
            return v;
        }
    }
    // No rdrand (QEMU's qemu64 model has none): the time stamp counter.
    // Weak, and only ever the labelled fallback.
    sys::rdtsc().wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

fn reg8(off: u64) -> *mut u8 {
    (TIS_VIRT + off) as *mut u8
}

fn rd8(off: u64) -> u8 {
    // SAFETY: the TIS page is mapped at TIS_VIRT by `open`.
    unsafe { reg8(off).read_volatile() }
}

fn wr8(off: u64, v: u8) {
    // SAFETY: as above.
    unsafe { reg8(off).write_volatile(v) }
}

fn rd32(off: u64) -> u32 {
    // SAFETY: as above; the registers are 4-byte aligned.
    unsafe { (reg8(off) as *mut u32).read_volatile() }
}

fn wr32(off: u64, v: u32) {
    // SAFETY: as above.
    unsafe { (reg8(off) as *mut u32).write_volatile(v) }
}

fn wait(what: impl Fn() -> bool) -> Result<(), &'static str> {
    for _ in 0..SPINS {
        if what() {
            return Ok(());
        }
        core::hint::spin_loop();
    }
    Err("the TPM did not answer")
}

/// Maps the TIS registers and claims locality 0.
fn open(s: &mut Slots) -> Result<(), &'static str> {
    let f = s.take();
    sys::device_frame(slots::DEVICE_MEMORY, TIS_PHYS, slots::SELF_CAP_TABLE, f).map_err(|_| "no TPM (refused)")?;
    sys::map(slots::SELF_SPACE, f, TIS_VIRT, perm::READ | perm::WRITE).map_err(|_| "no TPM (cannot map)")?;
    let id = rd32(DID_VID);
    if id == 0 || id == u32::MAX {
        let _ = sys::unmap(f);
        return Err("no TPM");
    }
    wr8(ACCESS, ACCESS_REQUEST);
    wait(|| rd8(ACCESS) & (ACCESS_VALID | ACCESS_ACTIVE) == ACCESS_VALID | ACCESS_ACTIVE)?;
    match command(&Cmd::new(ST_NO_SESSIONS, CC_STARTUP).u16(0).done()) {
        // TPM_RC_INITIALIZE: the firmware already started it.
        Ok(_) | Err(Rc(0x100)) => Ok(()),
        Err(_) => Err("TPM2_Startup failed"),
    }
}

/// A TPM response code other than success.
#[derive(Debug)]
struct Rc(u32);

impl From<&'static str> for Rc {
    fn from(_: &'static str) -> Rc {
        Rc(u32::MAX)
    }
}

const MAX: usize = 1024;

/// A command being built (big-endian, as the TPM wants).
struct Cmd {
    b: [u8; MAX],
    n: usize,
}

impl Cmd {
    fn new(tag: u16, cc: u32) -> Cmd {
        Cmd { b: [0; MAX], n: 10 }.at(0, &tag.to_be_bytes()).at(6, &cc.to_be_bytes())
    }
    fn at(mut self, i: usize, v: &[u8]) -> Cmd {
        self.b[i..i + v.len()].copy_from_slice(v);
        self
    }
    fn bytes(mut self, v: &[u8]) -> Cmd {
        self.b[self.n..self.n + v.len()].copy_from_slice(v);
        self.n += v.len();
        self
    }
    fn u16(self, v: u16) -> Cmd {
        self.bytes(&v.to_be_bytes())
    }
    fn u32(self, v: u32) -> Cmd {
        self.bytes(&v.to_be_bytes())
    }
    /// An empty password authorisation (the owner's and the key's auth
    /// values are empty).
    fn password(self) -> Cmd {
        self.u32(9).u32(RS_PW).u16(0).bytes(&[0]).u16(0)
    }
    fn done(self) -> Cmd {
        let n = self.n as u32;
        self.at(2, &n.to_be_bytes())
    }
}

/// Sends a command; returns the response and its length.
fn command(c: &Cmd) -> Result<([u8; MAX], usize), Rc> {
    wr32(STS, STS_READY);
    wait(|| rd32(STS) & STS_READY != 0)?;
    let mut i = 0;
    while i < c.n {
        let burst = ((rd32(STS) >> 8) & 0xffff) as usize;
        if burst == 0 {
            core::hint::spin_loop();
            continue;
        }
        for _ in 0..burst.min(c.n - i) {
            wr8(FIFO, c.b[i]);
            i += 1;
        }
    }
    wait(|| rd32(STS) & STS_VALID != 0)?;
    wr32(STS, STS_GO);
    wait(|| rd32(STS) & (STS_VALID | STS_AVAIL) == STS_VALID | STS_AVAIL)?;
    let mut r = [0u8; MAX];
    let mut n = 0;
    let mut want = 10;
    while n < want {
        wait(|| rd32(STS) & STS_AVAIL != 0)?;
        let burst = (((rd32(STS) >> 8) & 0xffff) as usize).max(1);
        for _ in 0..burst.min(want - n) {
            r[n] = rd8(FIFO);
            n += 1;
        }
        if n == 10 {
            want = (u32::from_be_bytes([r[2], r[3], r[4], r[5]]) as usize).clamp(10, MAX);
        }
    }
    wr32(STS, STS_READY);
    match u32::from_be_bytes([r[6], r[7], r[8], r[9]]) {
        0 => Ok((r, n)),
        rc => Err(Rc(rc)),
    }
}

/// Creates the device key; returns its handle.
fn primary() -> Result<u32, &'static str> {
    // `unique` names this key among the owner hierarchy's primaries.
    let unique = cellir::sha256::sha256(b"fluid native-code cache key v1");
    let mut public = Cmd { b: [0; MAX], n: 0 }
        .u16(ALG_KEYEDHASH)
        .u16(ALG_SHA256)
        .u32(KEY_ATTRIBUTES)
        .u16(0) // authPolicy
        .u16(ALG_HMAC)
        .u16(ALG_SHA256)
        .u16(32)
        .bytes(&unique);
    let len = public.n;
    public.n = 0;
    let c = Cmd::new(ST_SESSIONS, CC_CREATE_PRIMARY)
        .u32(RH_OWNER)
        .password()
        .u16(4) // inSensitive: empty userAuth, empty data
        .u16(0)
        .u16(0)
        .u16(len as u16)
        .bytes(&public.b[..len])
        .u16(0) // outsideInfo
        .u32(0) // creationPCR: none
        .done();
    let (r, n) = command(&c).map_err(|_| "TPM2_CreatePrimary failed")?;
    if n < 14 {
        return Err("TPM2_CreatePrimary: short response");
    }
    Ok(u32::from_be_bytes([r[10], r[11], r[12], r[13]]))
}

fn hmac(key: u32, digest: &[u8; 32]) -> Result<[u8; 32], Rc> {
    let c = Cmd::new(ST_SESSIONS, CC_HMAC).u32(key).password().u16(32).bytes(digest).u16(ALG_SHA256).done();
    let mut tries = 0;
    let (r, n) = loop {
        match command(&c) {
            // TPM_RC_RETRY, TPM_RC_YIELDED, TPM_RC_TESTING: ask again.
            Err(Rc(0x922 | 0x908 | 0x90a)) if tries < 100 => tries += 1,
            other => break other?,
        }
    };
    // Header, parameterSize, then outHMAC (TPM2B: size 32).
    if n < 16 + 32 || u16::from_be_bytes([r[14], r[15]]) != 32 {
        return Err(Rc(u32::MAX));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&r[16..48]);
    Ok(out)
}
