// SPDX-License-Identifier: MPL-2.0
//! How this machine lowers IR cells (Phase 9): the optimisation profile
//! and the CPU profile, chosen once at boot.
//!
//! By default the CPU profile is what this CPU has (of the extensions the
//! compiler can use) and the optimisation profile is the default one. A
//! build can pin either (`FLUID_LOWER_CPU`, `FLUID_LOWER_OPT`), which is
//! how a bug report is reproduced on another machine: the same IR, the
//! same compiler, the same two profiles give the same code.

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
            "supervisor: lowering for CPU profile {} (this CPU: {}), optimisation profile {}",
            CpuName(l.options.cpu),
            CpuName(l.host),
            if l.profile.enabled { "default v1" } else { "none" }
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
