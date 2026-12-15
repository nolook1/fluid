// SPDX-License-Identifier: MPL-2.0
//! The fluid-boundary kernel substrate.
//!
//! Phase 0: entered from the fluid UEFI loader with a `BootInfo`, brings up
//! the debug console, checks the boot contract and either halts or runs the
//! in-kernel tests. See `spec/` for the boot protocol and the substrate
//! interface this crate will grow into.

#![no_std]
#![no_main]
#![forbid(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]
// Inspection helpers are only used by the in-kernel tests in Phase 0.
#![cfg_attr(not(feature = "ktest"), allow(dead_code))]

mod acpi;
mod apic;
mod arch;
mod cpu;
mod fbcon;
mod init;
mod iommu;
mod ipc;
mod irq;
#[cfg(feature = "ktest")]
mod ktest;
mod mm;
mod object;
#[cfg(feature = "qemu-exit")]
mod qemu;
mod sched;
mod serial;
mod sync;
mod syscall;
mod timer;
mod vspace;

use boot_abi::{BootInfo, RegionKind};

/// Entry point, jumped to by the loader with interrupts masked, on the boot
/// stack, with `info` in `rdi`.
///
/// # Safety
/// Only the loader may call this, exactly once, with a pointer to a
/// readable `BootInfo` (as defined in `spec/boot-protocol.md`).
#[unsafe(no_mangle)]
#[unsafe(link_section = ".text.entry")]
pub unsafe extern "sysv64" fn _start(info: *const BootInfo) -> ! {
    serial::init();
    cpu::init();
    // SAFETY: the loader passes a pointer into the direct map; we check the
    // magic, version and size before trusting anything else in it.
    let info = unsafe { &*info };
    if !info.is_valid() {
        panic!("boot info failed validation (magic {:#x}, version {})", info.magic, info.version);
    }
    fbcon::init(info);
    kmain(info)
}

// Kept out of line so debuggers can stop at it (`cargo xtask gdb`).
#[inline(never)]
fn kmain(info: &BootInfo) -> ! {
    kprintln!("fluid substrate {} (phase 3)", env!("CARGO_PKG_VERSION"));
    print_memory_summary(info);
    mm::frames::init(info);
    let madt = acpi::madt(info);
    let dmar = acpi::dmar(info);
    let (sigs, n) = acpi::signatures(info);
    kprint!("acpi:");
    for s in &sigs[..n] {
        kprint!(" {}", core::str::from_utf8(s).unwrap_or("????"));
    }
    kprintln!("{}", if n == 0 { " no tables" } else { "" });
    mm::kernel_space::init(
        info,
        apic::phys_base(),
        madt.as_ref().map(|m| m.ioapic_phys),
        dmar.map(|d| d.register_base),
    );
    apic::init();
    if let Some(m) = &madt {
        apic::ioapic_init(m);
    }
    irq::init(info);
    iommu::init(dmar);
    timer::start();
    arch::enable_fpu();
    kprintln!("pku: {}", if arch::enable_pku() { "protection keys on" } else { "absent (no memory-key rung)" });
    kprintln!(
        "frames: {} free; kernel tables at {:#x}; APIC timer {} ticks/ms; TSC {} MHz ({})",
        mm::frames::free_count(),
        mm::kernel_space::root(),
        apic::ticks_per_ms(),
        apic::tsc_khz() / 1000,
        apic::tsc_source()
    );

    #[cfg(feature = "ktest")]
    ktest::run(info);

    #[cfg(feature = "ktest-panic")]
    panic!("deliberate panic to test the panic path");

    #[cfg(feature = "ktest-pagefault")]
    {
        // Touch the boot stack's guard page: must be reported, not reset.
        let guard = (boot_abi::BOOT_STACK_TOP - boot_abi::BOOT_STACK_SIZE - 8) as *const u64;
        // SAFETY: deliberately faulting; the read never completes.
        unsafe { core::ptr::read_volatile(guard) };
    }

    #[allow(unreachable_code)]
    {
        init::create();
        kprintln!("substrate: boot complete, entering user mode");
        sched::run()
    }
}

fn print_memory_summary(info: &BootInfo) {
    // SAFETY: validated in `_start`.
    let map = unsafe { info.memory_map() };
    let bytes = |k: RegionKind| -> u64 { map.iter().filter(|r| r.kind() == k).map(|r| r.len()).sum() };
    kprintln!(
        "memory: {} regions, {} MiB usable, {} MiB reclaimable after boot, image {} KiB at {:#x}",
        map.len(),
        bytes(RegionKind::Usable) >> 20,
        (bytes(RegionKind::LoaderReclaimable) + bytes(RegionKind::BootData)) >> 20,
        info.kernel_size >> 10,
        info.kernel_phys_base,
    );
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    serial::print_panic(format_args!("\nPANIC: {info}\n"));
    #[cfg(feature = "qemu-exit")]
    qemu::exit(qemu::ExitCode::Failure);
    #[cfg(not(feature = "qemu-exit"))]
    arch::halt_forever()
}
