// SPDX-License-Identifier: MPL-2.0
//! Memory management: the direct map, the frame allocator and the
//! substrate's own kernel address space.

use boot_abi::paging::{self, PhysAccess};
use boot_abi::{BootInfo, DIRECT_MAP_BASE};

/// Reaches physical frames through the direct map, read-only use only.
pub struct DirectMap;

// SAFETY: the loader maps all physical memory up to `direct_map_size` at
// DIRECT_MAP_BASE, and page tables always live in RAM below that limit.
// `alloc_table` never hands out frames.
unsafe impl PhysAccess for DirectMap {
    fn table(&mut self, phys: u64) -> *mut u64 {
        (DIRECT_MAP_BASE + phys) as *mut u64
    }
    fn alloc_table(&mut self) -> Option<u64> {
        None
    }
}

/// Translates a virtual address using the active page tables.
pub fn translate(virt: u64) -> Option<(u64, u64)> {
    paging::translate(&mut DirectMap, crate::arch::read_cr3(), virt)
}

/// Pointer to physical address `phys` through the direct map.
pub fn phys_to_virt(info: &BootInfo, phys: u64) -> Option<*const u8> {
    (phys < info.direct_map_size).then(|| (info.direct_map_base + phys) as *const u8)
}

/// Linker-script symbols bounding the image sections.
pub mod image {
    unsafe extern "C" {
        static __image_start: u8;
        static __text_start: u8;
        static __text_end: u8;
        static __rodata_start: u8;
        static __rodata_end: u8;
        static __data_start: u8;
        static __data_end: u8;
        static __image_end: u8;
    }

    macro_rules! addr {
        ($sym:ident) => {
            // Taking the address of an extern static is safe; it is never read.
            core::ptr::addr_of!($sym) as u64
        };
    }

    pub fn start() -> u64 {
        addr!(__image_start)
    }
    pub fn end() -> u64 {
        addr!(__image_end)
    }
    pub fn text() -> (u64, u64) {
        (addr!(__text_start), addr!(__text_end))
    }
    pub fn rodata() -> (u64, u64) {
        (addr!(__rodata_start), addr!(__rodata_end))
    }
    pub fn data() -> (u64, u64) {
        (addr!(__data_start), addr!(__data_end))
    }
}

/// The physical frame allocator, built from the boot memory map.
pub mod frames {
    use crate::sync::SpinLock;
    use boot_abi::{BootInfo, PAGE_SIZE, RegionKind};
    use substrate_core::frames::{FrameBitmap, FrameError};

    static FRAMES: SpinLock<Option<FrameBitmap<'static>>> = SpinLock::new(None);

    /// Free frames right after `init`: the usable RAM.
    static USABLE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

    /// Covers every `Usable` region. Boot-reclaimable memory joins later,
    /// once the substrate no longer depends on it.
    pub fn init(info: &BootInfo) {
        // SAFETY: `info` was validated in `_start`.
        let map = unsafe { info.memory_map() };
        let usable = || map.iter().filter(|r| r.kind() == RegionKind::Usable);
        let top = usable().map(|r| r.end()).max().expect("no usable memory");
        let frames = top / PAGE_SIZE;
        let words = FrameBitmap::words_needed(frames);
        let bytes = boot_abi::align_up(words as u64 * 8, PAGE_SIZE);
        let home = usable().find(|r| r.base != 0 && r.len() >= bytes).expect("no room for the frame bitmap");
        assert!(home.end() <= info.direct_map_size);
        // SAFETY: `home` is Usable RAM that nothing else uses yet, reached
        // through the direct map, and is reserved below before any frame is
        // handed out, so this slice is never aliased.
        let storage = unsafe { core::slice::from_raw_parts_mut((info.direct_map_base + home.base) as *mut u64, words) };
        let mut bitmap = FrameBitmap::new(storage, frames);
        for r in usable() {
            bitmap.release_range(r.base / PAGE_SIZE, r.pages);
        }
        // Frame 0 is never handed out, so a physical address of 0 can mean "none".
        bitmap.reserve_range(0, 1);
        bitmap.reserve_range(home.base / PAGE_SIZE, bytes / PAGE_SIZE);
        USABLE.store(bitmap.free_count(), core::sync::atomic::Ordering::Relaxed);
        *FRAMES.lock() = Some(bitmap);
    }

    /// Allocates one 4 KiB frame and returns its physical address.
    pub fn alloc() -> Option<u64> {
        FRAMES.lock().as_mut()?.alloc().map(|f| f * PAGE_SIZE)
    }

    /// Allocates `count` physically contiguous, zeroed frames.
    pub fn alloc_zeroed_range(count: u64) -> Option<u64> {
        let f = FRAMES.lock().as_mut()?.alloc_range(count)? * PAGE_SIZE;
        crate::object::zero(f, count);
        Some(f)
    }

    /// Returns a frame allocated by [`alloc`].
    pub fn free(phys: u64) -> Result<(), FrameError> {
        FRAMES.lock().as_mut().ok_or(FrameError::OutOfRange)?.free(phys / PAGE_SIZE)
    }

    /// The longest run of free frames.
    pub fn largest_run() -> u64 {
        FRAMES.lock().as_ref().map_or(0, |b| b.largest_run())
    }

    /// Usable RAM in frames: what the firmware called usable, less the
    /// allocator's own bitmap (holes and firmware memory excluded).
    pub fn total() -> u64 {
        USABLE.load(core::sync::atomic::Ordering::Relaxed)
    }

    pub fn free_count() -> u64 {
        FRAMES.lock().as_ref().map_or(0, |b| b.free_count())
    }
}

/// Page-table access for building new tables: frames come from the frame
/// allocator and are reached through the direct map.
pub struct FrameTables;

// SAFETY: every frame `alloc_table` returns is freshly allocated (so unused
// elsewhere), zeroed, and below the direct-map limit.
unsafe impl PhysAccess for FrameTables {
    fn table(&mut self, phys: u64) -> *mut u64 {
        (DIRECT_MAP_BASE + phys) as *mut u64
    }
    fn alloc_table(&mut self) -> Option<u64> {
        let f = frames::alloc()?;
        // SAFETY: the frame was just allocated and is direct-mapped.
        unsafe { core::ptr::write_bytes((DIRECT_MAP_BASE + f) as *mut u8, 0, 4096) };
        Some(f)
    }
}

/// Fixed virtual addresses for device registers the substrate itself uses.
pub const MMIO_BASE: u64 = 0xffff_fe00_0000_0000;
pub const LAPIC_VIRT: u64 = MMIO_BASE;
pub const IOAPIC_VIRT: u64 = MMIO_BASE + 0x1000;
/// VT-d remapping unit registers (two pages).
pub const IOMMU_VIRT: u64 = MMIO_BASE + 0x2000;

/// The substrate's own address space. The upper half of every address
/// space is a copy of this one's (PML4 entries 256..512), so all top-level
/// entries the kernel will ever use are created here, before any user
/// address space exists.
pub mod kernel_space {
    use super::{FrameTables, image};
    use crate::arch;
    use boot_abi::paging::{self, PageSize, flags::*};
    use boot_abi::{BootInfo, PAGE_SIZE};
    use core::sync::atomic::{AtomicU64, Ordering};

    static ROOT: AtomicU64 = AtomicU64::new(0);

    pub fn root() -> u64 {
        ROOT.load(Ordering::Relaxed)
    }

    fn map_pages(root: u64, start: u64, end: u64, phys_of: impl Fn(u64) -> u64, flags: u64) {
        let mut v = start;
        while v < end {
            paging::map(&mut FrameTables, root, v, phys_of(v), PageSize::Size4K, flags).expect("kernel map");
            v += PAGE_SIZE;
        }
    }

    /// Builds the substrate's tables from scratch and switches to them,
    /// dropping the loader's identity mapping. After this, nothing the
    /// loader built is in use except the boot stack frames and `BootInfo`.
    pub fn init(info: &BootInfo, lapic_phys: u64, ioapic_phys: Option<u64>, iommu_phys: Option<u64>) {
        let root = FrameTables.alloc_table_checked();
        // Global pages survive CR3 switches between address spaces.
        // SAFETY: PGE is architectural on every x86-64 CPU.
        unsafe { arch::write_cr4(arch::read_cr4() | 1 << 7) };

        paging::map_range_2m(
            &mut FrameTables,
            root,
            info.direct_map_base,
            0,
            info.direct_map_size,
            WRITABLE | NO_EXECUTE | GLOBAL,
        )
        .expect("direct map");

        let image_phys = |v: u64| info.kernel_phys_base + (v - info.kernel_virt_base);
        let (ts, te) = image::text();
        let (rs, re) = image::rodata();
        let (ds, de) = image::data();
        let up = |x: u64| boot_abi::align_up(x, PAGE_SIZE);
        map_pages(root, ts, up(te), image_phys, GLOBAL);
        map_pages(root, rs, up(re), image_phys, NO_EXECUTE | GLOBAL);
        map_pages(root, ds, up(de), image_phys, WRITABLE | NO_EXECUTE | GLOBAL);

        // The boot stack keeps its frames; only the tables are new.
        let top = boot_abi::BOOT_STACK_TOP;
        let bottom = top - boot_abi::BOOT_STACK_SIZE;
        map_pages(root, bottom, top, |v| super::translate(v).expect("boot stack").0, WRITABLE | NO_EXECUTE | GLOBAL);

        // Local APIC registers: uncached.
        paging::map(
            &mut FrameTables,
            root,
            super::LAPIC_VIRT,
            lapic_phys,
            PageSize::Size4K,
            WRITABLE | NO_EXECUTE | NO_CACHE | WRITE_THROUGH | GLOBAL,
        )
        .expect("lapic");
        if let Some(io) = ioapic_phys {
            let f = WRITABLE | NO_EXECUTE | NO_CACHE | WRITE_THROUGH | GLOBAL;
            paging::map(&mut FrameTables, root, super::IOAPIC_VIRT, io, PageSize::Size4K, f).expect("ioapic");
        }
        if let Some(io) = iommu_phys {
            let f = WRITABLE | NO_EXECUTE | NO_CACHE | WRITE_THROUGH | GLOBAL;
            for i in 0..2 {
                let (v, p) = (super::IOMMU_VIRT + i * PAGE_SIZE, io + i * PAGE_SIZE);
                paging::map(&mut FrameTables, root, v, p, PageSize::Size4K, f).expect("iommu");
            }
        }

        // SAFETY: the new tables map the image (including this code), the
        // current stack, the direct map (BootInfo, frame bitmap) and the
        // APIC, which is everything the substrate touches from now on.
        unsafe { arch::write_cr3(root) };
        ROOT.store(root, Ordering::Relaxed);
    }

    /// The PML4 entries for the kernel half, to copy into a new address space.
    pub fn upper_half() -> &'static [u64] {
        // SAFETY: the root is a live, direct-mapped page table that is
        // never freed; its upper half does not change after `init`.
        unsafe { core::slice::from_raw_parts((boot_abi::DIRECT_MAP_BASE + root() + 256 * 8) as *const u64, 256) }
    }

    trait AllocChecked {
        fn alloc_table_checked(&mut self) -> u64;
    }
    impl AllocChecked for FrameTables {
        fn alloc_table_checked(&mut self) -> u64 {
            use boot_abi::paging::PhysAccess;
            self.alloc_table().expect("out of memory building kernel tables")
        }
    }
}
