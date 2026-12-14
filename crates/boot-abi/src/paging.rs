// SPDX-License-Identifier: MPL-2.0
//! x86-64 four-level page-table construction.
//!
//! The mapper is generic over how physical frames are reached, so the same
//! code builds tables in the loader (identity-mapped), in the substrate
//! (through the direct map) and in host unit tests (a fake RAM array).

/// Page-table entry bits.
pub mod flags {
    pub const PRESENT: u64 = 1 << 0;
    pub const WRITABLE: u64 = 1 << 1;
    pub const USER: u64 = 1 << 2;
    pub const WRITE_THROUGH: u64 = 1 << 3;
    pub const NO_CACHE: u64 = 1 << 4;
    pub const ACCESSED: u64 = 1 << 5;
    pub const DIRTY: u64 = 1 << 6;
    pub const HUGE: u64 = 1 << 7;
    pub const GLOBAL: u64 = 1 << 8;
    pub const NO_EXECUTE: u64 = 1 << 63;
}

/// Bits 12..=51 of an entry hold the physical address.
pub const ADDR_MASK: u64 = 0x000f_ffff_ffff_f000;

/// The leaf sizes the mapper supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageSize {
    Size4K,
    Size2M,
}

impl PageSize {
    pub const fn bytes(self) -> u64 {
        match self {
            PageSize::Size4K => 0x1000,
            PageSize::Size2M => 0x20_0000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapError {
    /// Address not aligned to the page size.
    Misaligned,
    /// Virtual address is not canonical (bits 63..47 not all equal).
    NonCanonical,
    /// Physical address does not fit in 52 bits.
    PhysTooLarge,
    /// The virtual page is already mapped.
    AlreadyMapped,
    /// A larger page already covers this address.
    HugePageInTheWay,
    /// No frame was available for an intermediate table.
    OutOfFrames,
}

/// Access to physical memory for the page-table walker.
///
/// # Safety
/// `table` must return a pointer to 512 writable `u64`s that back the frame
/// at physical address `phys`, for any frame that `alloc_table` returned or
/// that the root/existing entries refer to. `alloc_table` must return a
/// zeroed, 4 KiB aligned frame that nothing else uses.
pub unsafe trait PhysAccess {
    fn table(&mut self, phys: u64) -> *mut u64;
    fn alloc_table(&mut self) -> Option<u64>;
}

pub const fn is_canonical(virt: u64) -> bool {
    let top = virt >> 47;
    top == 0 || top == 0x1_ffff
}

const fn index(virt: u64, level: u32) -> usize {
    ((virt >> (12 + 9 * level)) & 0x1ff) as usize
}

/// Maps one page `virt -> phys` with the given leaf `flags` (PRESENT is
/// added automatically; HUGE is added for 2 MiB pages).
///
/// Intermediate tables are created PRESENT | WRITABLE, with USER set if the
/// leaf has USER; restrictions are enforced at the leaf. Callers that need
/// NX on large ranges set it on every leaf.
pub fn map<P: PhysAccess>(
    mem: &mut P,
    root: u64,
    virt: u64,
    phys: u64,
    size: PageSize,
    leaf_flags: u64,
) -> Result<(), MapError> {
    if !virt.is_multiple_of(size.bytes()) || !phys.is_multiple_of(size.bytes()) {
        return Err(MapError::Misaligned);
    }
    if !is_canonical(virt) {
        return Err(MapError::NonCanonical);
    }
    if phys & !ADDR_MASK != 0 {
        return Err(MapError::PhysTooLarge);
    }
    let leaf_level = match size {
        PageSize::Size4K => 0,
        PageSize::Size2M => 1,
    };
    let table_flags = flags::PRESENT | flags::WRITABLE | (leaf_flags & flags::USER);
    let mut table = root;
    let mut level = 3;
    while level > leaf_level {
        let ptr = mem.table(table);
        let i = index(virt, level);
        // SAFETY: `PhysAccess` guarantees `ptr` points at 512 entries; i < 512.
        let entry = unsafe { ptr.add(i).read() };
        if entry & flags::PRESENT == 0 {
            let new = mem.alloc_table().ok_or(MapError::OutOfFrames)?;
            // Fetch the pointer again: allocating may have moved the backing.
            let ptr = mem.table(table);
            // SAFETY: as above.
            unsafe { ptr.add(i).write(new | table_flags) };
            table = new;
        } else if entry & flags::HUGE != 0 {
            return Err(MapError::HugePageInTheWay);
        } else {
            if entry & table_flags != table_flags {
                // Widen permissions on the intermediate entry if needed.
                // SAFETY: as above.
                unsafe { ptr.add(i).write(entry | table_flags) };
            }
            table = entry & ADDR_MASK;
        }
        level -= 1;
    }
    let ptr = mem.table(table);
    let i = index(virt, leaf_level);
    // SAFETY: as above.
    let entry = unsafe { ptr.add(i).read() };
    if entry & flags::PRESENT != 0 {
        return Err(MapError::AlreadyMapped);
    }
    let huge = if leaf_level == 1 { flags::HUGE } else { 0 };
    // SAFETY: as above.
    unsafe { ptr.add(i).write(phys | leaf_flags | huge | flags::PRESENT) };
    Ok(())
}

/// Walks the tables and returns the physical address and leaf flags that
/// `virt` translates to, or `None` if it is unmapped.
pub fn translate<P: PhysAccess>(mem: &mut P, root: u64, virt: u64) -> Option<(u64, u64)> {
    if !is_canonical(virt) {
        return None;
    }
    let mut table = root;
    let mut level = 3;
    loop {
        let ptr = mem.table(table);
        // SAFETY: `PhysAccess` guarantees 512 valid entries.
        let entry = unsafe { ptr.add(index(virt, level)).read() };
        if entry & flags::PRESENT == 0 {
            return None;
        }
        let leaf = level == 0 || (entry & flags::HUGE != 0 && (level == 1 || level == 2));
        if leaf {
            let page = 1u64 << (12 + 9 * level);
            let base = entry & ADDR_MASK & !(page - 1);
            return Some((base + (virt & (page - 1)), entry & !ADDR_MASK));
        }
        table = entry & ADDR_MASK;
        level -= 1;
    }
}

/// Returns a pointer to the 4 KiB leaf entry for `virt`, if every level
/// above it is present and none is a large page. The entry itself may be
/// empty.
pub fn leaf_entry<P: PhysAccess>(mem: &mut P, root: u64, virt: u64) -> Option<*mut u64> {
    if !is_canonical(virt) {
        return None;
    }
    let mut table = root;
    for level in (1..=3).rev() {
        let ptr = mem.table(table);
        // SAFETY: `PhysAccess` guarantees 512 valid entries.
        let entry = unsafe { ptr.add(index(virt, level)).read() };
        if entry & flags::PRESENT == 0 || entry & flags::HUGE != 0 {
            return None;
        }
        table = entry & ADDR_MASK;
    }
    // SAFETY: as above; index < 512.
    Some(unsafe { mem.table(table).add(index(virt, 0)) })
}

/// Maps `[phys, phys + len)` at `virt` using 2 MiB pages. All three values
/// must be 2 MiB aligned.
pub fn map_range_2m<P: PhysAccess>(
    mem: &mut P,
    root: u64,
    virt: u64,
    phys: u64,
    len: u64,
    leaf_flags: u64,
) -> Result<(), MapError> {
    let step = PageSize::Size2M.bytes();
    if !len.is_multiple_of(step) {
        return Err(MapError::Misaligned);
    }
    let mut off = 0;
    while off < len {
        map(mem, root, virt + off, phys + off, PageSize::Size2M, leaf_flags)?;
        off += step;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::flags::*;
    use super::*;
    use std::vec::Vec;

    /// Fake physical memory: frame `n` lives at physical address
    /// `0x100_0000 + n * 4096`.
    struct FakeRam {
        frames: Vec<std::boxed::Box<[u64; 512]>>,
        limit: usize,
    }

    const RAM_BASE: u64 = 0x100_0000;

    impl FakeRam {
        fn new(limit: usize) -> (FakeRam, u64) {
            let mut ram = FakeRam { frames: Vec::new(), limit };
            let root = ram.alloc_table().unwrap();
            (ram, root)
        }
    }

    // SAFETY: every address handed out maps to a live boxed table.
    unsafe impl PhysAccess for FakeRam {
        fn table(&mut self, phys: u64) -> *mut u64 {
            let n = ((phys - RAM_BASE) / 4096) as usize;
            self.frames[n].as_mut_ptr()
        }
        fn alloc_table(&mut self) -> Option<u64> {
            if self.frames.len() == self.limit {
                return None;
            }
            self.frames.push(std::boxed::Box::new([0; 512]));
            Some(RAM_BASE + (self.frames.len() as u64 - 1) * 4096)
        }
    }

    const KBASE: u64 = 0xffff_ffff_8000_0000;

    #[test]
    fn map_and_translate_4k() {
        let (mut ram, root) = FakeRam::new(16);
        map(&mut ram, root, KBASE + 0x3000, 0x20_5000, PageSize::Size4K, WRITABLE | NO_EXECUTE).unwrap();
        let (phys, f) = translate(&mut ram, root, KBASE + 0x3abc).unwrap();
        assert_eq!(phys, 0x20_5abc);
        assert_eq!(f & (PRESENT | WRITABLE | NO_EXECUTE | HUGE), PRESENT | WRITABLE | NO_EXECUTE);
        assert_eq!(translate(&mut ram, root, KBASE + 0x4000), None);
        assert_eq!(ram.frames.len(), 4, "root + PDPT + PD + PT");
    }

    #[test]
    fn map_2m_and_translate() {
        let (mut ram, root) = FakeRam::new(16);
        map_range_2m(&mut ram, root, 0xffff_8000_0000_0000, 0, 0x60_0000, WRITABLE | NO_EXECUTE).unwrap();
        assert_eq!(translate(&mut ram, root, 0xffff_8000_0041_2345).map(|t| t.0), Some(0x41_2345));
        assert_eq!(translate(&mut ram, root, 0xffff_8000_0060_0000), None);
    }

    #[test]
    fn errors() {
        let (mut ram, root) = FakeRam::new(4);
        assert_eq!(map(&mut ram, root, 0x1001, 0, PageSize::Size4K, 0), Err(MapError::Misaligned));
        assert_eq!(map(&mut ram, root, 0x0000_8000_0000_0000, 0, PageSize::Size4K, 0), Err(MapError::NonCanonical));
        assert_eq!(map(&mut ram, root, 0x1000, 1 << 52, PageSize::Size4K, 0), Err(MapError::PhysTooLarge));
        map(&mut ram, root, 0x1000, 0x5000, PageSize::Size4K, 0).unwrap();
        assert_eq!(map(&mut ram, root, 0x1000, 0x6000, PageSize::Size4K, 0), Err(MapError::AlreadyMapped));
        assert_eq!(map(&mut ram, root, 0x20_0000, 0x20_0000, PageSize::Size2M, 0), Ok(()));
        assert_eq!(map(&mut ram, root, 0x20_1000, 0, PageSize::Size4K, 0), Err(MapError::HugePageInTheWay));
        // Four frames used: root, PDPT, PD, PT. A new PDPT is needed for this one.
        assert_eq!(map(&mut ram, root, 0x80_0000_0000, 0, PageSize::Size4K, 0), Err(MapError::OutOfFrames));
    }

    #[test]
    fn leaf_entry_finds_and_clears() {
        let (mut ram, root) = FakeRam::new(16);
        map(&mut ram, root, 0x40_0000, 0x1000, PageSize::Size4K, WRITABLE).unwrap();
        let e = leaf_entry(&mut ram, root, 0x40_0000).unwrap();
        // SAFETY: points into FakeRam's boxed table.
        unsafe { e.write(0) };
        assert_eq!(translate(&mut ram, root, 0x40_0000), None);
        assert!(leaf_entry(&mut ram, root, 0x8000_0000).is_none());
        map(&mut ram, root, 0x40_0000, 0x2000, PageSize::Size4K, 0).unwrap();
    }

    #[test]
    fn user_bit_propagates_to_intermediate_tables() {
        let (mut ram, root) = FakeRam::new(16);
        map(&mut ram, root, 0x40_0000, 0x1000, PageSize::Size4K, 0).unwrap();
        map(&mut ram, root, 0x40_1000, 0x2000, PageSize::Size4K, USER).unwrap();
        let pml4e = ram.frames[0][0];
        assert_ne!(pml4e & USER, 0);
        // The kernel-only leaf stays kernel-only.
        assert_eq!(translate(&mut ram, root, 0x40_0000).unwrap().1 & USER, 0);
    }
}
