// SPDX-License-Identifier: MPL-2.0
//! Local APIC: interrupt acknowledgement and the per-CPU timer, calibrated
//! against the TSC (frequency from CPUID) or, failing that, the legacy PIT.
//! The 8259 PICs are masked and never used.

use crate::arch::{inb, outb, rdmsr};
use crate::mm::LAPIC_VIRT;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

pub const TIMER_VECTOR: u8 = 32;
pub const SPURIOUS_VECTOR: u8 = 255;

const IA32_APIC_BASE: u32 = 0x1b;
const REG_TPR: u64 = 0x80;
const REG_EOI: u64 = 0xb0;
const REG_SVR: u64 = 0xf0;
const REG_LVT_TIMER: u64 = 0x320;
const REG_TIMER_INITIAL: u64 = 0x380;
const REG_TIMER_CURRENT: u64 = 0x390;
const REG_TIMER_DIVIDE: u64 = 0x3e0;
const LVT_MASKED: u32 = 1 << 16;
const TIMER_PERIODIC: u32 = 1 << 17;

/// Timer ticks per millisecond at divide-by-16, from calibration.
static TICKS_PER_MS: AtomicU32 = AtomicU32::new(0);

/// Physical address of this CPU's local APIC registers.
pub fn phys_base() -> u64 {
    rdmsr(IA32_APIC_BASE) & 0x000f_ffff_ffff_f000
}

fn write(reg: u64, v: u32) {
    // SAFETY: LAPIC_VIRT maps the local APIC uncached (mm::kernel_space);
    // register offsets are architectural.
    unsafe { core::ptr::write_volatile((LAPIC_VIRT + reg) as *mut u32, v) }
}

fn read(reg: u64) -> u32 {
    // SAFETY: as in `write`.
    unsafe { core::ptr::read_volatile((LAPIC_VIRT + reg) as *const u32) }
}

/// Masks the legacy PICs, enables the local APIC and calibrates its timer.
/// Interrupts must be masked. Requires the kernel address space.
pub fn init() {
    // SAFETY: the 8259 data ports; masking every line is always safe.
    unsafe {
        outb(0x21, 0xff);
        outb(0xa1, 0xff);
    }
    write(REG_TPR, 0);
    write(REG_SVR, 0x100 | SPURIOUS_VECTOR as u32);
    calibrate();
}

/// Time-stamp counter ticks per millisecond, from calibration.
static TSC_PER_MS: AtomicU64 = AtomicU64::new(0);
/// Where the TSC frequency came from (for the boot log).
static TSC_SOURCE: AtomicU32 = AtomicU32::new(0);

/// The TSC frequency in kHz as the CPU reports it, if it does
/// (`substrate_core::tsc`). Laptops may not have a working legacy PIT, so
/// this comes first.
fn tsc_khz_from_cpuid() -> Option<(u64, u32)> {
    use core::arch::x86_64::__cpuid;
    let max_leaf = __cpuid(0).eax;
    let c = substrate_core::tsc::Cpuid {
        max_leaf,
        leaf15: if max_leaf >= 0x15 {
            let l = __cpuid(0x15);
            (l.eax, l.ebx, l.ecx)
        } else {
            (0, 0, 0)
        },
        signature: __cpuid(1).eax,
        base_mhz: if max_leaf >= 0x16 { __cpuid(0x16).eax } else { 0 },
    };
    substrate_core::tsc::khz(&c).map(|(khz, source)| match source {
        substrate_core::tsc::Source::Crystal => (khz, 1),
        substrate_core::tsc::Source::Base => (khz, 2),
    })
}

/// Measures the APIC timer (and the TSC, if CPUID did not give it)
/// against a 10 ms reference: the TSC itself, or PIT channel 2.
fn calibrate() {
    write(REG_TIMER_DIVIDE, 0x3); // divide by 16
    write(REG_LVT_TIMER, LVT_MASKED);
    if let Some((khz, source)) = tsc_khz_from_cpuid() {
        let start = crate::arch::rdtsc();
        write(REG_TIMER_INITIAL, u32::MAX);
        while crate::arch::rdtsc() - start < 10 * khz {
            core::hint::spin_loop();
        }
        let elapsed = u32::MAX - read(REG_TIMER_CURRENT);
        write(REG_TIMER_INITIAL, 0);
        TSC_PER_MS.store(khz, Ordering::Relaxed);
        TSC_SOURCE.store(source, Ordering::Relaxed);
        TICKS_PER_MS.store((elapsed / 10).max(1), Ordering::Relaxed);
        return;
    }
    const PIT_HZ: u32 = 1_193_182;
    let count = PIT_HZ / 100; // 10 ms
    // SAFETY: PIT channel 2 and port 0x61 are legacy devices owned by the
    // substrate at boot; channel 2 drives only the (disconnected) speaker.
    unsafe {
        let gate = inb(0x61) & !0x02; // speaker data off
        outb(0x61, gate & !0x01); // gate low
        outb(0x43, 0b1011_0000); // channel 2, lobyte/hibyte, mode 0
        outb(0x42, count as u8);
        outb(0x42, (count >> 8) as u8);
        outb(0x61, gate | 0x01); // gate high: start counting
        write(REG_TIMER_INITIAL, u32::MAX);
    }
    let tsc0 = crate::arch::rdtsc();
    // A missing or gated PIT never finishes: give up after far longer
    // than 10 ms at any plausible clock (2^34 cycles is seconds).
    // SAFETY: as above.
    while unsafe { inb(0x61) } & 0x20 == 0 {
        if crate::arch::rdtsc() - tsc0 > 1 << 34 {
            panic!("no timer reference: CPUID gives no TSC frequency and the PIT does not count");
        }
        core::hint::spin_loop();
    }
    TSC_PER_MS.store(((crate::arch::rdtsc() - tsc0) / 10).max(1), Ordering::Relaxed);
    TSC_SOURCE.store(3, Ordering::Relaxed);
    let elapsed = u32::MAX - read(REG_TIMER_CURRENT);
    write(REG_TIMER_INITIAL, 0);
    TICKS_PER_MS.store((elapsed / 10).max(1), Ordering::Relaxed);
}

/// Where the TSC frequency came from.
pub fn tsc_source() -> &'static str {
    match TSC_SOURCE.load(Ordering::Relaxed) {
        1 => "CPUID leaf 0x15",
        2 => "CPUID base frequency",
        _ => "PIT",
    }
}

/// TSC frequency in kHz (ticks per millisecond).
pub fn tsc_khz() -> u64 {
    TSC_PER_MS.load(Ordering::Relaxed)
}

pub fn ticks_per_ms() -> u32 {
    TICKS_PER_MS.load(Ordering::Relaxed)
}

/// Starts the periodic timer interrupt.
pub fn start_timer(period_ms: u32) {
    write(REG_TIMER_DIVIDE, 0x3);
    write(REG_LVT_TIMER, TIMER_VECTOR as u32 | TIMER_PERIODIC);
    write(REG_TIMER_INITIAL, ticks_per_ms().saturating_mul(period_ms));
}

/// Stops the timer (no interrupt until it is started again).
pub fn stop_timer() {
    write(REG_TIMER_INITIAL, 0);
}

/// Acknowledges the interrupt being handled.
pub fn eoi() {
    write(REG_EOI, 0);
}

// ------------------------------------------------------------ I/O APIC

use crate::sync::SpinLock;

/// First IDT vector used for I/O APIC inputs; input `g` uses `IRQ_BASE + g`.
pub const IRQ_BASE: u8 = 48;
pub const MAX_GSI: usize = 24;
/// Vectors for message-signalled interrupts (MSI / MSI-X): slot `m` uses
/// `MSI_BASE + m`.
pub const MSI_BASE: u8 = 72;
pub const MSI_COUNT: usize = 16;

/// The MSI address that targets this CPU (physical destination mode).
pub fn msi_address() -> u64 {
    0xfee0_0000 | u64::from(read(0x20) >> 24) << 12
}

struct IoApic {
    /// Number of redirection entries (0 = no I/O APIC found).
    entries: u32,
    gsi_base: u32,
    overrides: [Option<crate::acpi::Override>; 16],
}

static IOAPIC: SpinLock<IoApic> = SpinLock::new(IoApic { entries: 0, gsi_base: 0, overrides: [None; 16] });

fn ioapic_write(reg: u32, v: u32) {
    // SAFETY: IOAPIC_VIRT maps the I/O APIC registers uncached; IOREGSEL at
    // +0 and IOWIN at +0x10 are architectural. Callers hold the IOAPIC lock.
    unsafe {
        core::ptr::write_volatile(crate::mm::IOAPIC_VIRT as *mut u32, reg);
        core::ptr::write_volatile((crate::mm::IOAPIC_VIRT + 0x10) as *mut u32, v);
    }
}

fn ioapic_read(reg: u32) -> u32 {
    // SAFETY: as in `ioapic_write`.
    unsafe {
        core::ptr::write_volatile(crate::mm::IOAPIC_VIRT as *mut u32, reg);
        core::ptr::read_volatile((crate::mm::IOAPIC_VIRT + 0x10) as *const u32)
    }
}

/// Sets up the I/O APIC found in the MADT, with every input masked.
/// Requires `mm::kernel_space` to have mapped it.
pub fn ioapic_init(madt: &crate::acpi::Madt) {
    let mut io = IOAPIC.lock();
    io.gsi_base = madt.ioapic_gsi_base;
    io.overrides = madt.overrides;
    io.entries = ((ioapic_read(1) >> 16) & 0xff) + 1;
    for i in 0..io.entries {
        ioapic_write(0x10 + 2 * i, 1 << 16); // masked
        ioapic_write(0x11 + 2 * i, 0);
    }
}

/// Resolves a line to (GSI, active-low, level-triggered). ISA lines go
/// through the MADT overrides; PCI lines are level-triggered, active low.
pub fn resolve(line: u32, isa: bool) -> Option<(u32, bool, bool)> {
    let io = IOAPIC.lock();
    let (gsi, low, level) = if isa {
        match io.overrides.get(line as usize).copied().flatten() {
            Some(o) => (o.gsi, o.flags & 3 == 3, (o.flags >> 2) & 3 == 3),
            None => (line, false, false),
        }
    } else {
        (line, true, true)
    };
    let input = gsi.checked_sub(io.gsi_base)?;
    (input < io.entries && (input as usize) < MAX_GSI).then_some((input, low, level))
}

/// Routes input `input` to its vector on this CPU, unmasked or masked.
pub fn route(input: u32, low: bool, level: bool, masked: bool) {
    let _io = IOAPIC.lock();
    let dest = read(0x20) >> 24; // this CPU's local APIC id
    let low_word = (IRQ_BASE as u32 + input) | (low as u32) << 13 | (level as u32) << 15 | (masked as u32) << 16;
    ioapic_write(0x11 + 2 * input, dest << 24);
    ioapic_write(0x10 + 2 * input, low_word);
}

pub fn set_masked(input: u32, masked: bool) {
    let _io = IOAPIC.lock();
    let reg = 0x10 + 2 * input;
    let v = ioapic_read(reg);
    ioapic_write(reg, if masked { v | 1 << 16 } else { v & !(1 << 16) });
}
