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
