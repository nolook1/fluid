// SPDX-License-Identifier: MPL-2.0
//! Local APIC: interrupt acknowledgement and the per-CPU timer, calibrated
//! against the legacy PIT. The 8259 PICs are masked and never used.

use crate::arch::{inb, outb, rdmsr};
use crate::mm::LAPIC_VIRT;
use core::sync::atomic::{AtomicU32, Ordering};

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

/// Measures APIC timer ticks over 10 ms of PIT channel 2.
fn calibrate() {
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
        write(REG_TIMER_DIVIDE, 0x3); // divide by 16
        write(REG_LVT_TIMER, LVT_MASKED);
        outb(0x61, gate | 0x01); // gate high: start counting
        write(REG_TIMER_INITIAL, u32::MAX);
        while inb(0x61) & 0x20 == 0 {
            core::hint::spin_loop();
        }
    }
    let elapsed = u32::MAX - read(REG_TIMER_CURRENT);
    write(REG_TIMER_INITIAL, 0);
    TICKS_PER_MS.store((elapsed / 10).max(1), Ordering::Relaxed);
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

/// Acknowledges the interrupt being handled.
pub fn eoi() {
    write(REG_EOI, 0);
}
