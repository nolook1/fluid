// SPDX-License-Identifier: MPL-2.0
//! User address spaces: mapping frames (spec §7.2), invariants I4–I7, and
//! reading user memory safely.

use crate::object::{self, AddressSpace, ObjRef};
use boot_abi::PAGE_SIZE;
use boot_abi::paging::{self, PageSize, PhysAccess, flags};
use substrate_core::abi::{Error, USER_TOP, perm};
use substrate_core::cap::{Cap, FRAME_DEVICE, FRAME_TRUSTED, ObjType, Rights, SlotRef};

/// Page-table frames come from the address space object's own pool, so a
/// user process pays for its own page tables (spec rule 3).
struct Pool(u64);

// SAFETY: page tables of a space are its own pages, zeroed at retype and
// reached through the direct map; the pool hands each out once.
unsafe impl PhysAccess for Pool {
    fn table(&mut self, phys: u64) -> *mut u64 {
        object::ptr(phys)
    }
    fn alloc_table(&mut self) -> Option<u64> {
        // SAFETY: `self.0` is a live address space.
        let a = unsafe { object::get::<AddressSpace>(self.0) };
        if a.pool_next >= a.pool_end {
            return None;
        }
        let f = a.pool_next;
        a.pool_next += PAGE_SIZE;
        Some(f)
    }
}

/// Reaches existing tables only.
struct Walk;

// SAFETY: only reads/clears entries of tables that exist; never allocates.
unsafe impl PhysAccess for Walk {
    fn table(&mut self, phys: u64) -> *mut u64 {
        object::ptr(phys)
    }
    fn alloc_table(&mut self) -> Option<u64> {
        None
    }
}

pub fn root_of(space: u64) -> u64 {
    // SAFETY: `space` is a live address space.
    unsafe { object::get::<AddressSpace>(space).root }
}

/// Maps the frame in slot `frame_slot` into `space` at `vaddr`.
pub fn map(space: u64, frame_slot: SlotRef, frame: Cap, vaddr: u64, perms: u64) -> Result<(), Error> {
    if vaddr >= USER_TOP
        || !vaddr.is_multiple_of(PAGE_SIZE)
        || perms & !(perm::READ | perm::WRITE | perm::EXECUTE | perm::KEY_MASK) != 0
    {
        return Err(Error::InvalidArgument);
    }
    let key = (perms & perm::KEY_MASK) >> perm::KEY_SHIFT;
    if key != 0 && !crate::arch::pku() {
        return Err(Error::NotSupported);
    }
    let want = Rights((perms & 7) as u8); // perm bits equal the R/W/X rights bits
    if !frame.rights.contains(want) {
        return Err(Error::InsufficientRights);
    }
    if perms & perm::WRITE != 0 && perms & perm::EXECUTE != 0 {
        return Err(Error::WouldViolateWX); // I6
    }
    if frame.aux[2] != 0 {
        return Err(Error::AlreadyMapped); // one mapping per frame capability
    }
    let exec = perms & perm::EXECUTE != 0;
    let trusted = frame.extra & FRAME_TRUSTED != 0;
    let device = frame.extra & FRAME_DEVICE != 0;
    if exec && device {
        return Err(Error::WouldViolateWX);
    }
    // SAFETY: `space` is a live address space.
    let a = unsafe { object::get::<AddressSpace>(space) };
    if exec && !trusted && a.bound_threads > 1 {
        return Err(Error::WouldViolateIsolation); // I7
    }
    let mut f = flags::USER;
    if perms & perm::WRITE != 0 {
        f |= flags::WRITABLE;
    }
    if !exec {
        f |= flags::NO_EXECUTE;
    }
    if device {
        f |= flags::NO_CACHE | flags::WRITE_THROUGH;
    }
    f |= key << 59; // the protection key (ignored by the CPU without CR4.PKE)
    let root = a.root;
    match paging::map(&mut Pool(space), root, vaddr, frame.object, PageSize::Size4K, f) {
        Ok(()) => {}
        Err(paging::MapError::AlreadyMapped) => return Err(Error::AlreadyMapped),
        Err(paging::MapError::OutOfFrames) => return Err(Error::NotEnoughMemory),
        Err(_) => return Err(Error::InvalidArgument),
    }
    if exec && !trusted {
        // SAFETY: as above; the previous borrow ended.
        unsafe { object::get::<AddressSpace>(space).untrusted_exec += 1 };
    }
    let r = object::obj_ref(space);
    let mut cap = frame;
    cap.aux = [r.addr, r.id, vaddr | 1 | if exec && !trusted { 2 } else { 0 }];
    object::write_cap(frame_slot, cap);
    Ok(())
}

/// Removes the mapping recorded in a frame capability, if its address space
/// still exists. Used by `unmap`, `delete` and `revoke` (I4).
pub fn unmap_cap_state(cap: &Cap) {
    if cap.aux[2] == 0 {
        return;
    }
    if cap.aux[2] & 4 != 0 {
        let space = ObjRef { addr: cap.aux[0], id: cap.aux[1] };
        return crate::iommu::unmap(space, cap.aux[2] & !(PAGE_SIZE - 1));
    }
    let space = ObjRef { addr: cap.aux[0], id: cap.aux[1] };
    let Some(space) = space.live(ObjType::AddressSpace) else { return };
    let vaddr = cap.aux[2] & !(PAGE_SIZE - 1);
    if let Some(e) = paging::leaf_entry(&mut Walk, root_of(space), vaddr) {
        // SAFETY: `e` points into a live page table of this space.
        unsafe { e.write(0) };
        crate::arch::invlpg(vaddr);
    }
    if cap.aux[2] & 2 != 0 {
        // SAFETY: live address space.
        unsafe { object::get::<AddressSpace>(space).untrusted_exec -= 1 };
    }
}

/// Changes a data mapping between read-only and read-write (spec §7.2
/// `protect`), for copy-on-write checkpoints. Code mappings and I/O
/// mappings cannot be changed; rights still bound what is allowed.
pub fn protect(frame: Cap, perms: u64) -> Result<(), Error> {
    if frame.aux[2] & 1 == 0 || frame.aux[2] & 4 != 0 {
        return Err(Error::NotMapped);
    }
    if perms != perm::READ && perms != perm::READ | perm::WRITE {
        return Err(Error::InvalidArgument);
    }
    if !frame.rights.contains(Rights((perms & 7) as u8)) {
        return Err(Error::InsufficientRights);
    }
    let space = ObjRef { addr: frame.aux[0], id: frame.aux[1] };
    let space = space.live(ObjType::AddressSpace).ok_or(Error::NotMapped)?;
    let vaddr = frame.aux[2] & !(PAGE_SIZE - 1);
    let e = paging::leaf_entry(&mut Walk, root_of(space), vaddr).ok_or(Error::NotMapped)?;
    // SAFETY: `e` points into a live page table of this space.
    unsafe {
        let v = e.read();
        if v & flags::NO_EXECUTE == 0 {
            return Err(Error::InvalidArgument); // code stays as mapped
        }
        e.write(if perms & perm::WRITE != 0 { v | flags::WRITABLE } else { v & !flags::WRITABLE });
    }
    if crate::arch::read_cr3() == root_of(space) {
        crate::arch::invlpg(vaddr);
    }
    Ok(())
}

/// Reads the accessed and dirty bits of the mapping recorded in a frame
/// capability and clears the accessed bit (spec §7.2 `page_bits`). An
/// unmapped frame, or one mapped for a device's DMA, reads as neither.
pub fn page_bits(frame: &Cap) -> (bool, bool) {
    if frame.aux[2] & 1 == 0 || frame.aux[2] & 4 != 0 {
        return (false, false);
    }
    let space = ObjRef { addr: frame.aux[0], id: frame.aux[1] };
    let Some(space) = space.live(ObjType::AddressSpace) else { return (false, false) };
    let vaddr = frame.aux[2] & !(PAGE_SIZE - 1);
    let Some(e) = paging::leaf_entry(&mut Walk, root_of(space), vaddr) else { return (false, false) };
    // SAFETY: `e` points into a live page table of this space.
    let v = unsafe { e.read() };
    let (a, d) = (v & flags::ACCESSED != 0, v & flags::DIRTY != 0);
    if a {
        // SAFETY: as above. The processor sets the bit again on the next
        // access once the stale translation is gone: other spaces' entries
        // go at the next CR3 switch, this one's now.
        unsafe { e.write(v & !flags::ACCESSED) };
        if crate::arch::read_cr3() == root_of(space) {
            crate::arch::invlpg(vaddr);
        }
    }
    (a, d)
}

pub fn unmap(frame_slot: SlotRef, frame: Cap) -> Result<(), Error> {
    if frame.aux[2] == 0 {
        return Err(Error::NotMapped);
    }
    unmap_cap_state(&frame);
    object::write_cap(frame_slot, Cap { aux: [0; 3], ..frame });
    Ok(())
}

/// Called when an address space dies: stop using its tables.
pub fn destroy_space(space: u64) {
    if crate::arch::read_cr3() == root_of(space) {
        // SAFETY: the kernel root maps everything the substrate uses.
        unsafe { crate::arch::write_cr3(crate::mm::kernel_space::root()) };
    }
}

/// Copies user memory into `buf`; fails unless every byte is mapped
/// user-readable in `space`.
pub fn copy_from_user(space: u64, vaddr: u64, buf: &mut [u8]) -> Result<(), Error> {
    let root = root_of(space);
    for (i, b) in buf.iter_mut().enumerate() {
        let v = vaddr.checked_add(i as u64).ok_or(Error::InvalidArgument)?;
        if v >= USER_TOP {
            return Err(Error::InvalidArgument);
        }
        let (phys, f) = paging::translate(&mut Walk, root, v).ok_or(Error::NotMapped)?;
        if f & flags::USER == 0 {
            return Err(Error::NotMapped);
        }
        // SAFETY: `phys` is RAM mapped user-readable in this space.
        *b = unsafe { object::ptr::<u8>(phys).read() };
    }
    Ok(())
}
