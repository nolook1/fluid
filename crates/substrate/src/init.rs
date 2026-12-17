// SPDX-License-Identifier: MPL-2.0
//! Creates the first user process (spec §10) from the init ELF embedded at
//! build time, and hands it the capabilities it starts with.

use crate::object::{self, Slots};
use crate::{kprintln, mm, sched, vspace};
use boot_abi::PAGE_SIZE;
use boot_abi::elf::Elf;
use substrate_core::abi::{init_slots, perm};
use substrate_core::cap::{self, Cap, FRAME_TRUSTED, ObjType, Rights};

/// The init program, built by `cargo xtask` and passed in `FLUID_INIT_ELF`
/// (see build.rs).
const INIT_ELF: &[u8] = include_bytes!(env!("FLUID_INIT_PATH"));

/// Frames the substrate keeps for itself when it gives init the rest of
/// memory (Phase 10; before, init got a fixed 32 MiB).
const SUBSTRATE_RESERVE_PAGES: u64 = 1024; // 4 MiB
const INIT_STACK_PAGES: u64 = 16;
/// Room for the capabilities of every page of every cell init starts
/// (about 26,200 slots; the 0.2.0 desktop, with its egui apps open, took
/// more than the 13,100 of 256 pages: a slot per page of each app's image
/// and arena). 2 MiB. 0.3.0 doubled it (about 52,400 slots, 4 MiB): with
/// windows up to 1920x1200, an app may grow by 2,138 pages, and five apps
/// open at once took more than 26,200.
const INIT_TABLE_PAGES: u64 = 1024;
const INIT_STACK_TOP: u64 = 0x0000_7fff_0000_0000;
const INIT_PRIORITY: u8 = 16;

fn alloc(kind: ObjType, pages: u64) -> Cap {
    let phys = mm::frames::alloc_zeroed_range(pages).expect("out of memory creating init");
    object::create(kind, phys, pages)
}

fn put(table: u64, index: u64, cap: Cap) {
    let r = object::slot_ref(table, index).expect("init slot");
    cap::insert_root(&mut Slots, r, cap).expect("init slot free");
}

/// Builds init and makes it ready to run.
pub fn create() {
    if INIT_ELF.is_empty() {
        kprintln!("init: no init program was built into this image");
        return;
    }
    let elf = Elf::parse(INIT_ELF).expect("init ELF");
    let thread = alloc(ObjType::Thread, 1);
    let space = alloc(ObjType::AddressSpace, 64);
    let table = alloc(ObjType::CapTable, INIT_TABLE_PAGES);
    let t = table.object;
    put(t, init_slots::SELF_THREAD, thread);
    put(t, init_slots::SELF_SPACE, space);
    put(t, init_slots::SELF_CAP_TABLE, table);
    put(t, init_slots::IO_PORTS, Cap { extra: 0x1_0000, ..Cap::new(ObjType::IoPorts, 0, Rights::ALL) });
    put(t, init_slots::INTERRUPT_CONTROL, Cap::new(ObjType::InterruptControl, 0, Rights::ALL));
    put(t, init_slots::DEVICE_MEMORY, Cap { extra: 1 << 46, ..Cap::new(ObjType::DeviceMemory, 0, Rights::ALL) });
    put(t, init_slots::DMA_CONTROL, Cap::new(ObjType::DmaControl, 0, Rights::ALL));
    put(t, init_slots::CODE_SIGNING, Cap::new(ObjType::CodeSigning, 0, Rights::ALL));

    // Image: one frame capability per page, in address order. Code and
    // read-only data were loaded by the substrate from the boot volume, so
    // they are marked Trusted (spec I7); writable data is not executable.
    let mut slot = init_slots::IMAGE_FRAMES;
    let (mut text_pages, mut ro_pages) = (0u64, 0u64);
    let mut code_base = u64::MAX;
    for seg in elf.load_segments() {
        let start = boot_abi::align_down(seg.vaddr, PAGE_SIZE);
        let end = boot_abi::align_up(seg.vaddr + seg.mem_size, PAGE_SIZE);
        let data = elf.segment_data(&seg);
        let perms = if seg.executable() {
            perm::READ | perm::EXECUTE
        } else if seg.writable() {
            perm::READ | perm::WRITE
        } else {
            perm::READ
        };
        let mut v = start;
        while v < end {
            let mut f = alloc(ObjType::Frame, 1);
            // Copy the part of the segment that overlaps this page (only
            // that part: walking the whole segment for every page made
            // booting quadratic in the image's size).
            let (lo, hi) = (v.max(seg.vaddr), (v + PAGE_SIZE).min(seg.vaddr + data.len() as u64));
            if lo < hi {
                let src = &data[(lo - seg.vaddr) as usize..(hi - seg.vaddr) as usize];
                // SAFETY: fresh frame; `lo - v + src.len()` <= 4096.
                unsafe {
                    core::ptr::copy_nonoverlapping(src.as_ptr(), object::ptr::<u8>(f.object + (lo - v)), src.len())
                };
            }
            f.rights =
                if seg.writable() { Rights::READ.union(Rights::WRITE) } else { Rights::READ.union(Rights::EXECUTE) };
            if !seg.writable() {
                f.extra = FRAME_TRUSTED;
                code_base = code_base.min(v);
                if seg.executable() { text_pages += 1 } else { ro_pages += 1 }
            }
            put(t, slot, f);
            let r = object::slot_ref(t, slot).unwrap();
            vspace::map(space.object, r, f, v, perms).expect("map init image");
            slot += 1;
            v += PAGE_SIZE;
        }
    }
    for i in 0..INIT_STACK_PAGES {
        let f = alloc(ObjType::Frame, 1);
        put(t, slot, f);
        let r = object::slot_ref(t, slot).unwrap();
        let v = INIT_STACK_TOP - (INIT_STACK_PAGES - i) * PAGE_SIZE;
        vspace::map(space.object, r, f, v, perm::READ | perm::WRITE).expect("map init stack");
        slot += 1;
    }

    // IPC buffer: mapped for init, and a copy held by the thread itself.
    let buf = alloc(ObjType::Frame, 1);
    put(t, slot, buf);
    let r = object::slot_ref(t, slot).unwrap();
    vspace::map(space.object, r, buf, substrate_core::abi::INIT_IPC_BUFFER, perm::READ | perm::WRITE)
        .expect("ipc buffer");
    let buf = object::read_cap(r).unwrap();
    assert!(crate::syscall::copy_cap(r, buf, object::ipc_buffer_slot(thread.object)));
    slot += 1;

    // Untyped memory: the longest free run, less a reserve (a Memory
    // object is one contiguous block). Taken after the image's frames
    // (single pages, from anywhere): taken before, it left the image only
    // the reserve and the smaller runs, which a 0.2.0 image outgrew.
    let init_pages = mm::frames::largest_run().saturating_sub(SUBSTRATE_RESERVE_PAGES);
    put(t, init_slots::MEMORY, alloc(ObjType::Memory, init_pages));

    let none = object::ObjRef::NONE;
    sched::configure(thread.object, object::obj_ref(space.object), object::obj_ref(t), none, 0, INIT_PRIORITY, false);
    // SAFETY: freshly created thread, not yet visible to anything else.
    let tcb = unsafe { object::get::<object::Tcb>(thread.object) };
    tcb.prio = INIT_PRIORITY;
    let r = &mut tcb.regs;
    r.rip = elf.entry;
    r.rsp = INIT_STACK_TOP - 8; // as if called: rsp + 8 is 16-byte aligned
    r.rflags = 0x202;
    r.rdi = init_slots::IMAGE_FRAMES;
    r.rsi = text_pages;
    r.rdx = code_base;
    r.rcx = ro_pages;
    r.r8 = slot; // first free slot
    r.r9 = cfg!(feature = "ktest") as u64; // run the user-mode tests, then exit
    sched::make_ready(thread.object);
    kprintln!(
        "init: {} image pages, {} MiB of memory, {} free slots from {}",
        slot - init_slots::IMAGE_FRAMES - INIT_STACK_PAGES - 1,
        (init_pages * PAGE_SIZE) >> 20,
        object::table_slots(t) - slot + 1,
        slot
    );
}
