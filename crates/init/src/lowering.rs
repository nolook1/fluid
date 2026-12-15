// SPDX-License-Identifier: MPL-2.0
//! How this machine lowers IR cells (Phase 9): the optimisation profile
//! and the CPU profile, chosen once at boot.
//!
//! By default the CPU profile is what this CPU has (of the extensions the
//! compiler can use) and the optimisation profile is the default one. A
//! build can pin either (`FLUID_LOWER_CPU`, `FLUID_LOWER_OPT`), which is
//! how a bug report is reproduced on another machine: the same IR, the
//! same compiler, the same two profiles give the same code.
//!
//! A bug report names those four things (the report tuple): the IR's
//! SHA-256, the compiler's digest (`FLUID_COMPILER_DIGEST`, which the
//! build computes over the compiler's sources, its features and the
//! toolchain that built it), the CPU profile and the optimisation profile
//! (its encoding, so the report alone is enough to pin it). It also names
//! the compiled code's SHA-256, which a reproduction must match.

use core::sync::atomic::{AtomicBool, Ordering};

use cellir::opt::Profile;
use cellir::x64::{Cpu, Options};

pub struct Lowering {
    pub profile: Profile,
    pub options: Options,
    /// What this CPU has, whatever the build pinned.
    pub host: Cpu,
}

static READY: AtomicBool = AtomicBool::new(false);
static mut LOWERING: Option<Lowering> = None;

/// The extensions this CPU has, of those the compiler can use.
pub fn host_cpu() -> Cpu {
    use core::arch::x86_64::__cpuid_count;
    let max_ext = __cpuid_count(0x8000_0000, 0).eax;
    let l1 = __cpuid_count(1, 0);
    let l7 = if __cpuid_count(0, 0).eax >= 7 { __cpuid_count(7, 0).ebx } else { 0 };
    let e1 = if max_ext >= 0x8000_0001 { __cpuid_count(0x8000_0001, 0).ecx } else { 0 };
    Cpu { popcnt: l1.ecx & (1 << 23) != 0, lzcnt: e1 & (1 << 5) != 0, bmi1: l7 & (1 << 3) != 0 }
}

/// Parses a CPU profile: `baseline`, or extensions joined by `+`
/// (`popcnt+lzcnt+bmi1`).
pub fn parse_cpu(s: &str) -> Option<Cpu> {
    let mut c = Cpu::BASELINE;
    if s == "baseline" {
        return Some(c);
    }
    for part in s.split('+') {
        match part {
            "popcnt" => c.popcnt = true,
            "lzcnt" => c.lzcnt = true,
            "bmi1" => c.bmi1 = true,
            _ => return None,
        }
    }
    Some(c)
}

/// The machine's lowering. The first call decides it.
pub fn get() -> &'static Lowering {
    if !READY.load(Ordering::Acquire) {
        let host = host_cpu();
        let cpu = option_env!("FLUID_LOWER_CPU").and_then(parse_cpu).unwrap_or(host);
        let (profile, optimise) = match option_env!("FLUID_LOWER_OPT") {
            Some("none") => (Profile::NONE, false),
            Some(hex) if !hex.is_empty() => match unhex(hex).as_deref().and_then(Profile::decode) {
                Some(p) => (p, true),
                None => panic!("FLUID_LOWER_OPT is not an optimisation profile"),
            },
            _ => (Profile::DEFAULT, true),
        };
        let l = Lowering { profile, options: Options { optimise, cpu }, host };
        // SAFETY: init has one thread while it loads cells, and this is
        // written once, before READY is set.
        let p = &raw mut LOWERING;
        unsafe { p.write(Some(l)) };
        READY.store(true, Ordering::Release);
        let l = get();
        rt::println!(
            "supervisor: lowering for CPU profile {} (this CPU: {}), optimisation profile {}, compiler {}",
            CpuName(l.options.cpu),
            CpuName(l.host),
            if !l.options.optimise {
                "none"
            } else if l.profile == Profile::DEFAULT {
                "default"
            } else {
                "pinned"
            },
            compiler()
        );
    }
    let p = &raw const LOWERING;
    // SAFETY: set above, never written again.
    unsafe { (*p).as_ref().expect("lowering set") }
}

/// A CPU profile as `parse_cpu` reads it.
pub struct CpuName(pub Cpu);

impl core::fmt::Display for CpuName {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let c = self.0;
        if c == Cpu::BASELINE {
            return f.write_str("baseline");
        }
        let mut sep = "";
        for (on, name) in [(c.popcnt, "popcnt"), (c.lzcnt, "lzcnt"), (c.bmi1, "bmi1")] {
            if on {
                write!(f, "{sep}{name}")?;
                sep = "+";
            }
        }
        Ok(())
    }
}

/// The compiler's digest, as the build computed it.
pub fn compiler() -> &'static str {
    match option_env!("FLUID_COMPILER_DIGEST") {
        Some(d) if !d.is_empty() => d,
        _ => "unknown",
    }
}

fn unhex(s: &str) -> Option<alloc::vec::Vec<u8>> {
    let b = s.as_bytes();
    if !b.len().is_multiple_of(2) {
        return None;
    }
    let digit = |c: u8| (c as char).to_digit(16);
    b.chunks(2).map(|p| Some((digit(p[0])? * 16 + digit(p[1])?) as u8)).collect()
}

/// The optimisation profile as a report names it: `none`, or its
/// encoding in hex (what `FLUID_LOWER_OPT` takes).
pub struct OptName<'a>(pub &'a Lowering);

impl core::fmt::Display for OptName<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if !self.0.options.optimise {
            return f.write_str("none");
        }
        write!(f, "{}", cellir::sha256::Hex(&self.0.profile.encode()))
    }
}

/// Prints the bug report for an IR cell that trapped: the report tuple,
/// what happened, and the hash of the code that ran.
pub fn report(cell: &str, status: u64, request: &Request, ir: &[u8; 32], code: &[u8; 32]) {
    let l = get();
    let trap = rt::sandbox::trap::NAMES.get(status as usize).copied().unwrap_or("?");
    let a = request.args;
    rt::println!(
        "bug report: cell={cell} trap=\"{trap}\" op={} args={:#x},{:#x},{:#x},{:#x} ir={} compiler={} cpu={} opt={} \
         code={}{}",
        request.op,
        a[0],
        a[1],
        a[2],
        a[3],
        cellir::sha256::Hex(&ir[..16]),
        compiler(),
        CpuName(l.options.cpu),
        OptName(l),
        cellir::sha256::Hex(&code[..16]),
        Panic(request.panic),
    );
}

/// What the cell was doing when it trapped: the request it was serving
/// (operation 0: none known) and its panic message, if it panicked.
pub struct Request<'a> {
    pub op: u64,
    pub args: [u64; 4],
    pub panic: &'a [u8],
}

/// ` panic="..."`, with quotes and anything unprintable escaped; nothing
/// without a message.
struct Panic<'a>(&'a [u8]);

impl core::fmt::Display for Panic<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if self.0.is_empty() {
            return Ok(());
        }
        f.write_str(" panic=\"")?;
        for &b in self.0 {
            match b {
                b'"' | b'\\' => write!(f, "\\{}", b as char)?,
                0x20..=0x7e => write!(f, "{}", b as char)?,
                _ => write!(f, "\\x{b:02x}")?,
            }
        }
        f.write_str("\"")
    }
}
