// SPDX-License-Identifier: MPL-2.0
//! x86-64 primitives. Every `unsafe` hardware access in the substrate goes
//! through this module, so it is the one place to audit.

/// Writes a byte to an I/O port.
///
/// # Safety
/// Port writes can reconfigure hardware; the caller must own the device.
#[inline]
pub unsafe fn outb(port: u16, value: u8) {
    // SAFETY: forwarded to the caller.
    unsafe { core::arch::asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack, preserves_flags)) }
}

/// Reads a byte from an I/O port.
///
/// # Safety
/// Port reads can have side effects; the caller must own the device.
#[inline]
pub unsafe fn inb(port: u16) -> u8 {
    let v: u8;
    // SAFETY: forwarded to the caller.
    unsafe { core::arch::asm!("in al, dx", in("dx") port, out("al") v, options(nomem, nostack, preserves_flags)) };
    v
}

/// Writes a 32-bit value to an I/O port.
///
/// # Safety
/// As for [`outb`].
#[inline]
pub unsafe fn outl(port: u16, value: u32) {
    // SAFETY: forwarded to the caller.
    unsafe { core::arch::asm!("out dx, eax", in("dx") port, in("eax") value, options(nomem, nostack, preserves_flags)) }
}

/// Reads a model-specific register.
pub fn rdmsr(msr: u32) -> u64 {
    let (lo, hi): (u32, u32);
    // SAFETY: reading the architectural MSRs used here has no side effects;
    // a non-existent MSR faults, which is a substrate bug, not memory unsafety.
    unsafe {
        core::arch::asm!("rdmsr", in("ecx") msr, out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags))
    };
    (hi as u64) << 32 | lo as u64
}

pub const IA32_EFER: u32 = 0xc000_0080;

pub fn read_cr0() -> u64 {
    let v: u64;
    // SAFETY: reading CR0 has no side effects.
    unsafe { core::arch::asm!("mov {}, cr0", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

/// Physical address of the active top-level page table.
pub fn read_cr3() -> u64 {
    let v: u64;
    // SAFETY: reading CR3 has no side effects.
    unsafe { core::arch::asm!("mov {}, cr3", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v & boot_abi::paging::ADDR_MASK
}

pub fn read_rsp() -> u64 {
    let v: u64;
    // SAFETY: reading RSP has no side effects.
    unsafe { core::arch::asm!("mov {}, rsp", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

/// Stops this CPU for good.
pub fn halt_forever() -> ! {
    loop {
        // SAFETY: masks interrupts and halts; no memory is touched.
        unsafe { core::arch::asm!("cli", "hlt", options(nomem, nostack)) };
    }
}

/// The faulting address of the last page fault.
pub fn read_cr2() -> u64 {
    let v: u64;
    // SAFETY: reading CR2 has no side effects.
    unsafe { core::arch::asm!("mov {}, cr2", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

/// Switches to another top-level page table.
///
/// # Safety
/// `root` must be a valid PML4 that maps the currently executing code,
/// the current stack and everything the caller touches afterwards.
pub unsafe fn write_cr3(root: u64) {
    // SAFETY: forwarded to the caller.
    unsafe { core::arch::asm!("mov cr3, {}", in(reg) root, options(nostack, preserves_flags)) };
}

pub fn read_cr4() -> u64 {
    let v: u64;
    // SAFETY: reading CR4 has no side effects.
    unsafe { core::arch::asm!("mov {}, cr4", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

/// # Safety
/// Changing CR4 changes paging and feature behaviour; the caller must know
/// every bit it sets is supported and consistent with the current state.
pub unsafe fn write_cr4(v: u64) {
    // SAFETY: forwarded to the caller.
    unsafe { core::arch::asm!("mov cr4, {}", in(reg) v, options(nostack, preserves_flags)) };
}

/// Whether protection keys for user pages are on (CR4.PKE); set once at
/// boot by [`enable_pku`].
static PKU: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Turns on protection keys for user pages if the CPU has them (CPUID
/// leaf 7, ECX bit 3). Afterwards every user page carries a key (bits
/// 59..=62 of its entry) and each thread's PKRU says which keys it may
/// read or write. Kernel pages are not affected.
pub fn enable_pku() -> bool {
    use core::arch::x86_64::__cpuid_count;
    let on = __cpuid_count(0, 0).eax >= 7 && __cpuid_count(7, 0).ecx & 1 << 3 != 0;
    if on {
        // SAFETY: the CPU reports PKU; with PKRU = 0 (its reset value)
        // every key allows everything, so nothing changes until a thread
        // writes its PKRU.
        unsafe { write_cr4(read_cr4() | 1 << 22) };
        PKU.store(true, core::sync::atomic::Ordering::Relaxed);
    }
    on
}

/// The x87/SSE register file of one thread, as `fxsave` writes it.
#[derive(Clone, Copy)]
#[repr(C, align(16))]
pub struct FpuState(pub [u8; 512]);

impl FpuState {
    /// The state after `fninit` with SSE exceptions masked: control word
    /// 0x37f, MXCSR 0x1f80, every register zero.
    pub const CLEAN: FpuState = {
        let mut b = [0u8; 512];
        b[0] = 0x7f;
        b[1] = 0x03;
        b[24] = 0x80;
        b[25] = 0x1f;
        FpuState(b)
    };
}

/// Lets user mode use the x87 and SSE units (CR0.MP and NE, CR4.OSFXSR
/// and OSXMMEXCPT, CR0.EM clear), with CR0.TS set: a thread not allowed
/// to use them faults (#NM) on its first such instruction. The substrate
/// itself is built without them and never touches the registers except
/// to switch them (`sched`).
pub fn enable_fpu() {
    // SAFETY: SSE2 is architectural on x86-64; the substrate uses no
    // floating point, and TS makes any user use trap until a thread with
    // its own saved state runs.
    unsafe {
        let mut cr0: u64;
        core::arch::asm!("mov {}, cr0", out(reg) cr0, options(nomem, nostack, preserves_flags));
        cr0 = (cr0 & !(1 << 2)) | 1 << 1 | 1 << 3 | 1 << 5;
        core::arch::asm!("mov cr0, {}", in(reg) cr0, options(nostack, preserves_flags));
        write_cr4(read_cr4() | 1 << 9 | 1 << 10);
    }
}

/// Clears CR0.TS: user mode may use the x87/SSE registers.
pub fn fpu_allow() {
    // SAFETY: clts only changes whether FPU instructions trap.
    unsafe { core::arch::asm!("clts", options(nomem, nostack, preserves_flags)) };
}

/// Sets CR0.TS: the next x87/SSE instruction in user mode traps (#NM).
pub fn fpu_forbid() {
    // SAFETY: only sets TS; the registers stay as they are.
    unsafe {
        core::arch::asm!("mov {t}, cr0", "or {t}, 8", "mov cr0, {t}", t = out(reg) _, options(nostack, preserves_flags))
    };
}

/// Saves the registers into `to` and loads them from `from`. TS must be
/// clear.
pub fn fpu_swap(to: Option<&mut FpuState>, from: &FpuState) {
    // SAFETY: both areas are 512 bytes and 16-aligned (the type says so);
    // TS is clear, so neither instruction traps.
    unsafe {
        if let Some(to) = to {
            core::arch::asm!("fxsave64 [{}]", in(reg) to.0.as_mut_ptr(), options(nostack, preserves_flags));
        }
        core::arch::asm!("fxrstor64 [{}]", in(reg) from.0.as_ptr(), options(nostack, preserves_flags));
    }
}

pub fn pku() -> bool {
    PKU.load(core::sync::atomic::Ordering::Relaxed)
}

/// The running thread's PKRU. Only when [`pku`] is on.
pub fn rdpkru() -> u32 {
    let v: u32;
    // SAFETY: CR4.PKE is set (caller checked `pku`); rdpkru only reads.
    unsafe {
        core::arch::asm!("rdpkru", in("ecx") 0, out("eax") v, out("edx") _, options(nomem, nostack, preserves_flags))
    };
    v
}

/// Sets PKRU. Only when [`pku`] is on. PKRU only restricts user pages,
/// which the substrate never touches through user addresses.
pub fn wrpkru(v: u32) {
    // SAFETY: as above; the substrate's own pages are supervisor pages.
    unsafe { core::arch::asm!("wrpkru", in("eax") v, in("ecx") 0, in("edx") 0, options(nostack, preserves_flags)) };
}

/// Writes a model-specific register.
///
/// # Safety
/// MSRs control core CPU behaviour; the caller must own the setting.
pub unsafe fn wrmsr(msr: u32, value: u64) {
    // SAFETY: forwarded to the caller.
    unsafe {
        core::arch::asm!("wrmsr", in("ecx") msr, in("eax") value as u32, in("edx") (value >> 32) as u32,
            options(nostack, preserves_flags))
    };
}

/// Invalidates the TLB entry for one page.
/// Reads the time-stamp counter.
pub fn rdtsc() -> u64 {
    // SAFETY: rdtsc only reads the counter (user mode may too, CR4.TSD is clear).
    unsafe { core::arch::x86_64::_rdtsc() }
}

pub fn invlpg(virt: u64) {
    // SAFETY: dropping a TLB entry never breaks memory safety; at worst the
    // CPU walks the page tables again.
    unsafe { core::arch::asm!("invlpg [{}]", in(reg) virt, options(nostack, preserves_flags)) };
}

pub fn interrupts_disable() {
    // SAFETY: masking interrupts is always safe.
    unsafe { core::arch::asm!("cli", options(nomem, nostack)) };
}

/// Waits for the next interrupt with interrupts enabled.
pub fn wait_for_interrupt() {
    // SAFETY: `sti; hlt` is the standard idle sequence; `sti` takes effect
    // after `hlt` begins, so no wake-up is lost.
    unsafe { core::arch::asm!("sti", "hlt", options(nomem, nostack)) };
}
