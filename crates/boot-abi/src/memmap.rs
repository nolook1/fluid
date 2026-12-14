// SPDX-License-Identifier: MPL-2.0
//! The physical memory map handed to the substrate.

use crate::PAGE_SIZE;

/// What a range of physical memory may be used for.
///
/// Stored as a `u32` in [`MemoryRegion`] so that a corrupt value can never
/// produce an invalid enum; use [`MemoryRegion::kind`] to decode it.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RegionKind {
    /// Free RAM.
    Usable = 1,
    /// Loader and firmware boot-services memory. Free once the substrate has
    /// installed its own GDT, IDT and stack and stopped using the identity map.
    LoaderReclaimable = 2,
    /// Page tables, boot info and boot stack built by the loader. Free once
    /// the substrate has replaced all three.
    BootData = 3,
    /// The substrate image.
    KernelImage = 4,
    /// ACPI tables; free after they have been parsed.
    AcpiReclaimable = 5,
    /// ACPI non-volatile storage; never touch.
    AcpiNvs = 6,
    /// UEFI runtime services code and data; never touch.
    RuntimeServices = 7,
    /// Memory-mapped I/O.
    Mmio = 8,
    /// Persistent memory.
    Persistent = 9,
    /// Faulty RAM.
    Unusable = 10,
    /// Anything else.
    Reserved = 11,
}

impl RegionKind {
    pub const fn from_u32(v: u32) -> RegionKind {
        match v {
            1 => RegionKind::Usable,
            2 => RegionKind::LoaderReclaimable,
            3 => RegionKind::BootData,
            4 => RegionKind::KernelImage,
            5 => RegionKind::AcpiReclaimable,
            6 => RegionKind::AcpiNvs,
            7 => RegionKind::RuntimeServices,
            8 => RegionKind::Mmio,
            9 => RegionKind::Persistent,
            10 => RegionKind::Unusable,
            _ => RegionKind::Reserved,
        }
    }

    /// How strongly a region must be protected from reuse. When two firmware
    /// entries overlap, the stricter one wins.
    const fn strictness(self) -> u8 {
        match self {
            RegionKind::Usable => 0,
            RegionKind::LoaderReclaimable => 1,
            _ => 2,
        }
    }
}

/// Memory type the loader uses in `AllocatePages` for the substrate image.
/// UEFI reserves 0x8000_0000..=0xFFFF_FFFF for operating-system use.
pub const UEFI_TYPE_KERNEL_IMAGE: u32 = 0x8000_0001;
/// Memory type the loader uses for page tables, boot info and the boot stack.
pub const UEFI_TYPE_BOOT_DATA: u32 = 0x8000_0002;

/// Translates a UEFI `EFI_MEMORY_TYPE` into a [`RegionKind`].
pub const fn kind_from_uefi(memory_type: u32) -> RegionKind {
    match memory_type {
        7 => RegionKind::Usable,                // EfiConventionalMemory
        1..=4 => RegionKind::LoaderReclaimable, // Loader/BootServices Code/Data
        5 | 6 => RegionKind::RuntimeServices,
        8 => RegionKind::Unusable,
        9 => RegionKind::AcpiReclaimable,
        10 => RegionKind::AcpiNvs,
        11 | 12 => RegionKind::Mmio,
        14 => RegionKind::Persistent,
        UEFI_TYPE_KERNEL_IMAGE => RegionKind::KernelImage,
        UEFI_TYPE_BOOT_DATA => RegionKind::BootData,
        _ => RegionKind::Reserved,
    }
}

/// One contiguous range of physical memory.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryRegion {
    /// Physical start address, page aligned.
    pub base: u64,
    /// Length in 4 KiB pages.
    pub pages: u64,
    /// A [`RegionKind`] as `u32`.
    pub kind: u32,
    pub reserved: u32,
}

impl MemoryRegion {
    pub const fn new(base: u64, pages: u64, kind: RegionKind) -> MemoryRegion {
        MemoryRegion { base, pages, kind: kind as u32, reserved: 0 }
    }

    pub const fn kind(&self) -> RegionKind {
        RegionKind::from_u32(self.kind)
    }

    /// Exclusive end address. Saturates instead of overflowing.
    pub const fn end(&self) -> u64 {
        self.base.saturating_add(self.pages.saturating_mul(PAGE_SIZE))
    }

    pub const fn len(&self) -> u64 {
        self.end() - self.base
    }

    pub const fn is_empty(&self) -> bool {
        self.pages == 0
    }
}

/// The output buffer passed to [`normalise`] was too small.
#[derive(Debug, PartialEq, Eq)]
pub struct OutputFull;

/// Builds a clean memory map from raw firmware entries.
///
/// Guarantees on the output `out[..n]`:
/// * sorted by `base`, every entry non-empty and page aligned;
/// * no two entries overlap;
/// * no two touching entries have the same kind;
/// * exactly the pages covered by some input entry are covered;
/// * where input entries overlap, the stricter kind wins (see
///   [`RegionKind`]), so reserved memory never becomes usable.
///
/// Inputs are assumed page aligned (UEFI guarantees this). The output needs
/// at most `2 * input.len()` entries. Runs in O(n²) time with no allocation,
/// which is fine for firmware maps of a few hundred entries.
pub fn normalise(input: &[MemoryRegion], out: &mut [MemoryRegion]) -> Result<usize, OutputFull> {
    let mut n = 0usize;
    // Sweep over the elementary intervals between consecutive boundaries.
    let Some(mut x) = input.iter().filter(|r| !r.is_empty()).map(|r| r.base).min() else {
        return Ok(0);
    };
    loop {
        // Next boundary strictly after x.
        let next = input.iter().filter(|r| !r.is_empty()).flat_map(|r| [r.base, r.end()]).filter(|&b| b > x).min();
        let Some(next) = next else { break };
        // Strictest kind covering [x, next), if any.
        let kind = input
            .iter()
            .filter(|r| !r.is_empty() && r.base <= x && x < r.end())
            .map(|r| r.kind())
            .max_by_key(|k| (k.strictness(), *k as u32));
        if let Some(kind) = kind {
            let pages = (next - x) / PAGE_SIZE;
            match out[..n].last_mut() {
                Some(last) if last.end() == x && last.kind() == kind => last.pages += pages,
                _ => {
                    *out.get_mut(n).ok_or(OutputFull)? = MemoryRegion::new(x, pages, kind);
                    n += 1;
                }
            }
        }
        x = next;
    }
    Ok(n)
}

/// The highest physical address (exclusive) of any region.
pub fn max_physical_address(regions: &[MemoryRegion]) -> u64 {
    regions.iter().map(MemoryRegion::end).max().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use RegionKind::*;

    const P: u64 = PAGE_SIZE;

    fn r(base_page: u64, pages: u64, kind: RegionKind) -> MemoryRegion {
        MemoryRegion::new(base_page * P, pages, kind)
    }

    fn check(input: &[MemoryRegion], expected: &[MemoryRegion]) {
        let mut out = [MemoryRegion::new(0, 0, Reserved); 16];
        let n = normalise(input, &mut out).unwrap();
        assert_eq!(&out[..n], expected);
    }

    #[test]
    fn empty() {
        check(&[], &[]);
        check(&[r(3, 0, Usable)], &[]);
    }

    #[test]
    fn sorts_and_merges() {
        check(
            &[r(10, 5, Usable), r(0, 5, Usable), r(5, 5, Usable), r(20, 1, Mmio)],
            &[r(0, 15, Usable), r(20, 1, Mmio)],
        );
    }

    #[test]
    fn keeps_different_kinds_apart() {
        check(&[r(0, 0, Usable), r(0, 4, Usable), r(4, 4, BootData)], &[r(0, 4, Usable), r(4, 4, BootData)]);
    }

    #[test]
    fn stricter_overlap_cuts_usable_in_the_middle() {
        check(&[r(0, 10, Usable), r(3, 2, AcpiNvs)], &[r(0, 3, Usable), r(3, 2, AcpiNvs), r(5, 5, Usable)]);
    }

    #[test]
    fn looser_overlap_is_trimmed() {
        check(&[r(0, 10, Reserved), r(5, 10, Usable)], &[r(0, 10, Reserved), r(10, 5, Usable)]);
        check(&[r(0, 10, Reserved), r(2, 3, Usable)], &[r(0, 10, Reserved)]);
    }

    #[test]
    fn same_start_stricter_wins() {
        check(&[r(0, 4, Usable), r(0, 2, KernelImage)], &[r(0, 2, KernelImage), r(2, 2, Usable)]);
    }

    #[test]
    fn output_too_small() {
        let mut out = [MemoryRegion::new(0, 0, Reserved); 1];
        assert_eq!(normalise(&[r(0, 1, Usable), r(5, 1, Usable)], &mut out), Err(OutputFull));
    }

    #[test]
    fn exhaustive_small_layouts() {
        // Every page keeps exactly the strictest input kind covering it, and
        // the output is sorted, disjoint and merged.
        let kinds = [Usable, LoaderReclaimable, Reserved, AcpiNvs];
        for a in 0..4u64 {
            for la in 1..4u64 {
                for b in 0..4u64 {
                    for lb in 1..4u64 {
                        for c in 0..4u64 {
                            for ka in kinds {
                                for kb in kinds {
                                    for kc in [Usable, Mmio] {
                                        let input = [r(a, la, ka), r(b, lb, kb), r(c, 1, kc)];
                                        let mut out = [MemoryRegion::new(0, 0, Reserved); 8];
                                        let n = normalise(&input, &mut out).unwrap();
                                        let out = &out[..n];
                                        for w in out.windows(2) {
                                            assert!(w[0].end() <= w[1].base, "overlap in {out:?}");
                                            assert!(
                                                !(w[0].end() == w[1].base && w[0].kind == w[1].kind),
                                                "unmerged {out:?}"
                                            );
                                        }
                                        for page in 0..8u64 {
                                            let addr = page * P;
                                            let want = input
                                                .iter()
                                                .filter(|x| x.base <= addr && addr < x.end())
                                                .map(|x| x.kind())
                                                .max_by_key(|k| (k.strictness(), *k as u32));
                                            let got =
                                                out.iter().find(|x| x.base <= addr && addr < x.end()).map(|x| x.kind());
                                            assert_eq!(want, got, "page {page}: {input:?} -> {out:?}");
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn uefi_types() {
        assert_eq!(kind_from_uefi(7), Usable);
        assert_eq!(kind_from_uefi(4), LoaderReclaimable);
        assert_eq!(kind_from_uefi(UEFI_TYPE_KERNEL_IMAGE), KernelImage);
        assert_eq!(kind_from_uefi(0x7000_0000), Reserved);
    }
}
