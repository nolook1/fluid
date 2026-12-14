// SPDX-License-Identifier: MPL-2.0
//! The boot contract between the fluid loader and the substrate.
//!
//! Everything in this crate is plain data or pure functions so that it can be
//! unit-tested on the host and, later, verified. The loader fills in a
//! [`BootInfo`] and jumps to the substrate's entry point with a pointer to it
//! in `rdi` (System V calling convention).
//!
//! See `spec/boot-protocol.md` for the normative description.

#![no_std]
#![forbid(unsafe_op_in_unsafe_fn)]

pub mod elf;
pub mod memmap;
pub mod paging;

pub use memmap::{MemoryRegion, RegionKind};

/// "FLUIDBT0" in little-endian byte order.
pub const BOOT_MAGIC: u64 = u64::from_le_bytes(*b"FLUIDBT0");

/// Bumped whenever the layout of [`BootInfo`] or [`MemoryRegion`] changes.
pub const BOOT_ABI_VERSION: u32 = 2;

/// All physical memory is mapped, read-write and non-executable, starting
/// at this virtual address (the "direct map").
pub const DIRECT_MAP_BASE: u64 = 0xffff_8000_0000_0000;

/// The substrate is linked to run from the top 2 GiB of the address space.
pub const KERNEL_BASE: u64 = 0xffff_ffff_8000_0000;

/// Size of the boot stack the loader hands to the substrate.
pub const BOOT_STACK_SIZE: u64 = 64 * 1024;

/// Top of the boot stack. One unmapped guard page sits below the stack.
pub const BOOT_STACK_TOP: u64 = KERNEL_BASE - 0x10_0000;

/// Information the loader passes to the substrate.
///
/// All pointers are virtual addresses inside the direct map, so they stay
/// valid after the substrate drops the loader's identity mapping.
#[repr(C)]
#[derive(Debug)]
pub struct BootInfo {
    /// Must equal [`BOOT_MAGIC`].
    pub magic: u64,
    /// Must equal [`BOOT_ABI_VERSION`].
    pub version: u32,
    /// Size of this structure in bytes, for forward compatibility.
    pub size: u32,
    /// Virtual address at which physical address 0 is mapped.
    pub direct_map_base: u64,
    /// Number of bytes covered by the direct map.
    pub direct_map_size: u64,
    /// Physical address of the PML4 the loader installed.
    pub page_table_root: u64,
    /// Physical start of the contiguous block that holds the substrate image.
    pub kernel_phys_base: u64,
    /// Virtual address the image block is mapped at (lowest PT_LOAD page).
    pub kernel_virt_base: u64,
    /// Size of the image block in bytes (page aligned).
    pub kernel_size: u64,
    /// Sorted, non-overlapping, merged memory map (direct-map pointer).
    pub memory_map: *const MemoryRegion,
    /// Number of entries in `memory_map`.
    pub memory_map_len: u64,
    /// Physical address of the ACPI RSDP, or 0 if the firmware had none.
    pub acpi_rsdp: u64,
    /// The firmware's framebuffer (UEFI GOP), for the boot console on
    /// machines without a serial port.
    pub framebuffer: Framebuffer,
}

/// A linear framebuffer left set up by the firmware.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Framebuffer {
    /// Physical address; 0 if there is none.
    pub phys: u64,
    pub size: u64,
    pub width: u32,
    pub height: u32,
    /// Pixels (4 bytes each) from one row to the next.
    pub stride: u32,
    pub format: u32,
}

impl Framebuffer {
    /// 32-bit pixels, red in the low byte.
    pub const RGB: u32 = 1;
    /// 32-bit pixels, blue in the low byte.
    pub const BGR: u32 = 2;

    /// Usable as a console: known format, and every row inside `size`.
    pub fn usable(&self) -> bool {
        let rows = u64::from(self.stride) * u64::from(self.height) * 4;
        self.phys != 0
            && matches!(self.format, Self::RGB | Self::BGR)
            && self.width > 0
            && self.height > 0
            && self.stride >= self.width
            && rows <= self.size
    }
}

impl BootInfo {
    /// Returns `true` if the magic number, version and size all match what
    /// this build of the substrate expects.
    pub fn is_valid(&self) -> bool {
        self.magic == BOOT_MAGIC
            && self.version == BOOT_ABI_VERSION
            && self.size as usize == core::mem::size_of::<BootInfo>()
    }

    /// The memory map as a slice.
    ///
    /// # Safety
    /// `memory_map` and `memory_map_len` must describe a valid, live array,
    /// which the loader guarantees for a `BootInfo` that [`is_valid`](Self::is_valid).
    pub unsafe fn memory_map(&self) -> &[MemoryRegion] {
        // SAFETY: guaranteed by the caller.
        unsafe { core::slice::from_raw_parts(self.memory_map, self.memory_map_len as usize) }
    }
}

/// Rounds `x` up to a multiple of `align`, which must be a power of two.
pub const fn align_up(x: u64, align: u64) -> u64 {
    (x + align - 1) & !(align - 1)
}

/// Rounds `x` down to a multiple of `align`, which must be a power of two.
pub const fn align_down(x: u64, align: u64) -> u64 {
    x & !(align - 1)
}

pub const PAGE_SIZE: u64 = 4096;
