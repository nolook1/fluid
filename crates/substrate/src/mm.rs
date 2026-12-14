// SPDX-License-Identifier: MPL-2.0
//! Memory-management helpers. Phase 0 only inspects what the loader built;
//! the frame allocator and address spaces arrive in Phase 1.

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
        *FRAMES.lock() = Some(bitmap);
    }

    /// Allocates one 4 KiB frame and returns its physical address.
    pub fn alloc() -> Option<u64> {
        FRAMES.lock().as_mut()?.alloc().map(|f| f * PAGE_SIZE)
    }

    /// Returns a frame allocated by [`alloc`].
    pub fn free(phys: u64) -> Result<(), FrameError> {
        FRAMES.lock().as_mut().ok_or(FrameError::OutOfRange)?.free(phys / PAGE_SIZE)
    }

    pub fn free_count() -> u64 {
        FRAMES.lock().as_ref().map_or(0, |b| b.free_count())
    }
}
