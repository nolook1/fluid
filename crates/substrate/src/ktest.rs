// SPDX-License-Identifier: MPL-2.0
//! In-kernel tests, run under QEMU by `cargo xtask test`.
//!
//! Each test is a plain function; a failing assertion panics, and the panic
//! handler reports the failure and exits QEMU with a failure status. Tests
//! run in order and stop at the first failure.

use crate::{arch, kprintln, mm};
use boot_abi::paging::flags::{NO_EXECUTE, USER, WRITABLE};
use boot_abi::{BootInfo, PAGE_SIZE, RegionKind};

type Test = (&'static str, fn(&BootInfo));

const TESTS: &[Test] = &[
    ("boot_info_is_valid", boot_info_is_valid),
    ("memory_map_is_normalised", memory_map_is_normalised),
    ("kernel_image_is_reserved_in_map", kernel_image_is_reserved_in_map),
    ("nx_and_write_protect_enabled", nx_and_write_protect_enabled),
    ("image_is_write_xor_execute", image_is_write_xor_execute),
    ("section_permissions", section_permissions),
    ("direct_map_aliases_kernel_data", direct_map_aliases_kernel_data),
    ("direct_map_is_not_executable", direct_map_is_not_executable),
    ("boot_stack_has_guard_page", boot_stack_has_guard_page),
    ("nothing_is_user_accessible", nothing_is_user_accessible),
    ("breakpoint_returns", breakpoint_returns),
    ("own_gdt_and_tss_loaded", own_gdt_and_tss_loaded),
    ("frames_are_unique_usable_and_reusable", frames_are_unique_usable_and_reusable),
    ("own_page_tables_without_identity_map", own_page_tables_without_identity_map),
    ("timer_interrupts_arrive", timer_interrupts_arrive),
];

/// Runs the in-kernel tests. The user-mode half of the suite runs next, in
/// init, which ends the QEMU run.
pub fn run(info: &BootInfo) {
    kprintln!("ktest: running {} tests", TESTS.len());
    for (name, test) in TESTS {
        crate::serial::print(format_args!("ktest: {name} ... "));
        test(info);
        kprintln!("ok");
    }
    kprintln!("ktest: all {} kernel tests passed", TESTS.len());
}

fn regions(info: &BootInfo) -> &[boot_abi::MemoryRegion] {
    // SAFETY: `info` was validated in `_start`.
    unsafe { info.memory_map() }
}

fn boot_info_is_valid(info: &BootInfo) {
    assert!(info.is_valid());
    assert_eq!(info.direct_map_base, boot_abi::DIRECT_MAP_BASE);
    assert!(info.direct_map_size >= 4 << 30);
    assert_eq!(info.kernel_virt_base, mm::image::start());
    assert_eq!(info.kernel_size, mm::image::end() - mm::image::start());
    assert!(info.memory_map_len > 0);
    assert_ne!(info.acpi_rsdp, 0, "OVMF always provides ACPI tables");
}

fn memory_map_is_normalised(info: &BootInfo) {
    let map = regions(info);
    for r in map {
        assert!(r.pages > 0 && r.base % PAGE_SIZE == 0);
    }
    for w in map.windows(2) {
        assert!(w[0].end() <= w[1].base, "overlap: {:?} {:?}", w[0], w[1]);
        assert!(!(w[0].end() == w[1].base && w[0].kind == w[1].kind), "unmerged");
    }
    let usable: u64 = map.iter().filter(|r| r.kind() == RegionKind::Usable).map(|r| r.len()).sum();
    // QEMU runs with 256 MiB; most of it must be free.
    assert!(usable > 128 << 20, "only {} MiB usable", usable >> 20);
}

fn kernel_image_is_reserved_in_map(info: &BootInfo) {
    let (s, e) = (info.kernel_phys_base, info.kernel_phys_base + info.kernel_size);
    let covered = regions(info).iter().any(|r| r.kind() == RegionKind::KernelImage && r.base <= s && e <= r.end());
    assert!(covered, "kernel image {s:#x}..{e:#x} not marked KernelImage");
    // The page tables are BootData.
    let root = info.page_table_root;
    assert!(regions(info).iter().any(|r| r.kind() == RegionKind::BootData && r.base <= root && root < r.end()));
}

fn nx_and_write_protect_enabled(_: &BootInfo) {
    assert_ne!(arch::rdmsr(arch::IA32_EFER) & (1 << 11), 0, "EFER.NXE");
    assert_ne!(arch::read_cr0() & (1 << 16), 0, "CR0.WP");
}

fn image_is_write_xor_execute(_: &BootInfo) {
    let mut page = mm::image::start();
    while page < mm::image::end() {
        let (_, f) = mm::translate(page).expect("image page unmapped");
        let w = f & WRITABLE != 0;
        let x = f & NO_EXECUTE == 0;
        assert!(!(w && x), "page {page:#x} is writable and executable");
        page += PAGE_SIZE;
    }
}

static DATA_PROBE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0x1234_5678_9abc_def0);
static RODATA_PROBE: u64 = 0x0fed_cba9_8765_4321;

fn section_permissions(_: &BootInfo) {
    let flags = |v: u64| mm::translate(v).expect("unmapped").1;
    let text = section_permissions as *const () as u64;
    let (ts, te) = mm::image::text();
    assert!(ts <= text && text < te);
    assert_eq!(flags(text) & (WRITABLE | NO_EXECUTE), 0, "text must be R+X");
    let ro = &RODATA_PROBE as *const u64 as u64;
    let (rs, re) = mm::image::rodata();
    assert!(rs <= ro && ro < re);
    assert_eq!(flags(ro) & (WRITABLE | NO_EXECUTE), NO_EXECUTE, "rodata must be R");
    let d = &DATA_PROBE as *const _ as u64;
    let (ds, de) = mm::image::data();
    assert!(ds <= d && d < de);
    assert_eq!(flags(d) & (WRITABLE | NO_EXECUTE), WRITABLE | NO_EXECUTE, "data must be R+W");
}

fn direct_map_aliases_kernel_data(info: &BootInfo) {
    use core::sync::atomic::Ordering;
    let virt = &DATA_PROBE as *const _ as u64;
    let (phys, _) = mm::translate(virt).unwrap();
    assert_eq!(phys - info.kernel_phys_base, virt - info.kernel_virt_base);
    let alias = mm::phys_to_virt(info, phys).unwrap() as *const u64;
    DATA_PROBE.store(0x5555_aaaa_0000_ffff, Ordering::SeqCst);
    // SAFETY: `alias` is the direct-map view of DATA_PROBE's own frame.
    let seen = unsafe { core::ptr::read_volatile(alias) };
    assert_eq!(seen, 0x5555_aaaa_0000_ffff);
}

fn direct_map_is_not_executable(info: &BootInfo) {
    for probe in [0, info.kernel_phys_base, info.direct_map_size - PAGE_SIZE] {
        let (_, f) = mm::translate(info.direct_map_base + probe).expect("direct map hole");
        assert_ne!(f & NO_EXECUTE, 0);
    }
}

fn boot_stack_has_guard_page(_: &BootInfo) {
    let top = boot_abi::BOOT_STACK_TOP;
    let bottom = top - boot_abi::BOOT_STACK_SIZE;
    let rsp = arch::read_rsp();
    assert!(bottom < rsp && rsp <= top, "running on the boot stack");
    assert!(mm::translate(bottom).is_some());
    assert!(mm::translate(bottom - PAGE_SIZE).is_none(), "guard page must be unmapped");
    assert!(mm::translate(top).is_none());
}

fn nothing_is_user_accessible(info: &BootInfo) {
    // Sample the three kernel regions; no user mode exists yet.
    for v in [mm::image::start(), boot_abi::BOOT_STACK_TOP - PAGE_SIZE, info.direct_map_base] {
        assert_eq!(mm::translate(v).unwrap().1 & USER, 0, "{v:#x} is user-accessible");
    }
}

fn breakpoint_returns(_: &BootInfo) {
    use core::sync::atomic::Ordering;
    let before = crate::cpu::BREAKPOINTS.load(Ordering::Relaxed);
    // SAFETY: int3 traps into our handler, which returns.
    unsafe { core::arch::asm!("int3") };
    assert_eq!(crate::cpu::BREAKPOINTS.load(Ordering::Relaxed), before + 1);
}

fn own_gdt_and_tss_loaded(_: &BootInfo) {
    let (cs, tr): (u16, u16);
    // SAFETY: reading segment selectors has no side effects.
    unsafe { core::arch::asm!("mov {0:x}, cs", "str {1:x}", out(reg) cs, out(reg) tr) };
    assert_eq!(cs, crate::cpu::KERNEL_CS);
    assert_eq!(tr, 0x28);
}

fn frames_are_unique_usable_and_reusable(info: &BootInfo) {
    use substrate_core::frames::FrameError;
    let before = mm::frames::free_count();
    assert!(before > 128 * 256, "expected over 128 MiB of free frames");
    let mut got = [0u64; 64];
    for (i, slot) in got.iter_mut().enumerate() {
        let f = mm::frames::alloc().expect("out of frames");
        assert!(f != 0 && f.is_multiple_of(PAGE_SIZE));
        let usable = regions(info).iter().any(|r| r.kind() == RegionKind::Usable && r.base <= f && f < r.end());
        assert!(usable, "frame {f:#x} is not in a Usable region");
        // Write a pattern through the direct map.
        let p = mm::phys_to_virt(info, f).unwrap() as *mut u64;
        // SAFETY: we own this frame until it is freed below.
        unsafe { p.write_volatile(i as u64) };
        *slot = f;
    }
    for i in 0..got.len() {
        for j in i + 1..got.len() {
            assert_ne!(got[i], got[j], "frame handed out twice");
        }
        let p = mm::phys_to_virt(info, got[i]).unwrap() as *const u64;
        // SAFETY: still owned.
        assert_eq!(unsafe { p.read_volatile() }, i as u64, "frames overlap");
    }
    assert_eq!(mm::frames::free_count(), before - 64);
    for f in got {
        mm::frames::free(f).unwrap();
    }
    assert_eq!(mm::frames::free(got[0]), Err(FrameError::DoubleFree));
    assert_eq!(mm::frames::free_count(), before);
}

fn own_page_tables_without_identity_map(info: &BootInfo) {
    let root = arch::read_cr3();
    assert_ne!(root, info.page_table_root, "still on the loader's tables");
    assert_eq!(root, mm::kernel_space::root());
    let pml4 = mm::phys_to_virt(info, root).unwrap() as *const u64;
    for i in 0..256 {
        // SAFETY: the root table is a live, direct-mapped frame.
        assert_eq!(unsafe { pml4.add(i).read() }, 0, "lower-half entry {i} present");
    }
    // Kernel mappings are global.
    assert_ne!(mm::translate(mm::image::start()).unwrap().1 & boot_abi::paging::flags::GLOBAL, 0);
}

fn timer_interrupts_arrive(_: &BootInfo) {
    let start = crate::timer::ticks();
    // Wait for three ticks (30 ms) with interrupts on, then mask again.
    while crate::timer::ticks() < start + 3 {
        arch::wait_for_interrupt();
    }
    arch::interrupts_disable();
    assert!(crate::apic::ticks_per_ms() > 0);
}
