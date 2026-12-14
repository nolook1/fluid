// SPDX-License-Identifier: MPL-2.0
//! The supervisor: loads the cells built into init, each in its own
//! address space (the address-space rung of the isolation ladder), wires
//! them together as their manifests ask, and receives their faults.
//!
//! Cell format v0 is an ELF executable linked with `rt`'s layout plus a
//! manifest of `key=value` lines covered by a PT_NOTE program header (see
//! `rt::manifest!`). The supervisor grants exactly what the manifest
//! names and nothing else: no untyped memory, no thread or table
//! capabilities, no ports or interrupts beyond the listed ones.
//!
//! Phase 2 limits: cells start in the order they are built in, and a
//! service must be started before its users (`uses=name?` marks a service
//! the cell can do without); a faulting cell is reported
//! and left stopped (restart and replay are kernel undo, Phase 3); PCI
//! enumeration covers bus 0 only.

use crate::Slots;
use crate::checkpoint::Checkpoint;
use boot_abi::elf::Elf;
use rt::cell as abi;
use rt::sys::{self, init_slots as slots, kind, label, perm};
use rt::{ipc, println};

const CELLS: [&[u8]; 7] = [
    include_bytes!(env!("FLUID_CELL_CONSOLE")),
    include_bytes!(env!("FLUID_CELL_VIRTIO_BLK")),
    include_bytes!(env!("FLUID_CELL_VIRTIO_NET")),
    include_bytes!(env!("FLUID_CELL_FRAMEBUFFER")),
    include_bytes!(env!("FLUID_CELL_KV")),
    include_bytes!(env!("FLUID_CELL_FS")),
    include_bytes!(env!("FLUID_CELL_SHELL")),
];

/// Window in init's own space used to fill a cell's pages.
const SCRATCH: u64 = 0x3000_0000;
const STACK_PAGES: u64 = 16;
const STACK_TOP: u64 = 0x0000_7000_0000_0000;
const TABLE_PAGES: u64 = 4;
const SPACE_PAGES: u64 = 24;
const CELL_PRIORITY: u64 = 10;
const PAGE: u64 = 4096;

const R: u8 = 1;
const W: u8 = 2;
const GRANT: u8 = 8;

/// A parsed manifest.
#[derive(Default)]
struct Manifest<'a> {
    name: &'a str,
    provides: Option<&'a str>,
    uses: &'a str,
    ports: Option<(u64, u64)>,
    irq: Option<u64>,
    pci: Option<(u32, u32)>,
    heap: u64,
    checkpoint: bool,
}

fn number(s: &str) -> Result<u64, &'static str> {
    let r = match s.strip_prefix("0x") {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => s.parse(),
    };
    r.map_err(|_| "bad number in manifest")
}

fn parse(text: &str) -> Result<Manifest<'_>, &'static str> {
    let mut m = Manifest::default();
    for line in text.lines().filter(|l| !l.is_empty()) {
        let (k, v) = line.split_once('=').ok_or("manifest line without '='")?;
        match k {
            "name" => m.name = v,
            "provides" => m.provides = Some(v),
            "uses" => m.uses = v,
            "ports" => {
                let (first, count) = v.split_once('+').ok_or("ports= wants first+count")?;
                m.ports = Some((number(first)?, number(count)?));
            }
            "irq" => m.irq = Some(number(v.strip_prefix("isa:").ok_or("irq= supports isa:N only")?)?),
            "pci" => {
                let (ven, dev) = v.split_once(':').ok_or("pci= wants vendor:device")?;
                let hex = |s| u32::from_str_radix(s, 16).map_err(|_| "bad pci id");
                m.pci = Some((hex(ven)?, hex(dev)?));
            }
            "heap" => m.heap = number(v)?,
            "checkpoint" => m.checkpoint = v == "yes",
            _ => return Err("unknown manifest key"),
        }
    }
    if m.name.is_empty() || m.heap > abi::HEAP_MAX {
        return Err("manifest needs a name and at most HEAP_MAX heap pages");
    }
    Ok(m)
}

fn manifest<'a>(elf: &Elf<'a>) -> Result<&'a str, &'static str> {
    const PT_NOTE: u32 = 4;
    let seg = elf.segments().find(|s| s.kind == PT_NOTE && s.file_size > 0).ok_or("cell has no manifest")?;
    core::str::from_utf8(elf.segment_data(&seg)).map_err(|_| "manifest is not UTF-8")
}

/// PCI configuration space through the legacy 0xcf8/0xcfc ports.
fn pci_read(bdf: u32, off: u32) -> u32 {
    let _ = sys::port_out(slots::IO_PORTS, 0xcf8, 4, u64::from(0x8000_0000 | bdf << 8 | (off & 0xfc)));
    sys::port_in(slots::IO_PORTS, 0xcfc, 4).unwrap_or(u64::from(u32::MAX)) as u32
}

fn pci_write(bdf: u32, off: u32, v: u32) {
    let _ = sys::port_out(slots::IO_PORTS, 0xcf8, 4, u64::from(0x8000_0000 | bdf << 8 | (off & 0xfc)));
    let _ = sys::port_out(slots::IO_PORTS, 0xcfc, 4, u64::from(v));
}

#[derive(Clone, Copy, Default)]
struct Bar {
    io: bool,
    base: u64,
    len: u64,
}

/// A PCI function the supervisor hands to a driver cell.
struct Device {
    bdf: u32,
    bars: [Bar; 6],
}

/// Finds a function on bus 0, sizes its BARs, and enables memory and I/O
/// decoding and bus mastering.
fn pci_device(vendor: u32, device: u32) -> Result<Device, &'static str> {
    for dev in 0..32u32 {
        for func in 0..8u32 {
            let bdf = dev << 3 | func;
            if pci_read(bdf, 0) != device << 16 | vendor {
                continue;
            }
            let cmd = pci_read(bdf, 4) & 0xffff;
            pci_write(bdf, 4, cmd & !7); // decoding off while sizing the BARs
            let mut bars = [Bar::default(); 6];
            let mut i = 0;
            while i < 6 {
                let off = 0x10 + 4 * i as u32;
                let lo = pci_read(bdf, off);
                pci_write(bdf, off, u32::MAX);
                let mask_lo = pci_read(bdf, off);
                pci_write(bdf, off, lo);
                let io = lo & 1 != 0;
                let wide = !io && (lo >> 1) & 3 == 2;
                let (mut base, mut mask) = if io {
                    (u64::from(lo & !3), u64::from(mask_lo & !3) | 0xffff_ffff_0000_0000)
                } else {
                    (u64::from(lo & !0xf), u64::from(mask_lo & !0xf))
                };
                if wide && i < 5 {
                    let hi = pci_read(bdf, off + 4);
                    pci_write(bdf, off + 4, u32::MAX);
                    let mask_hi = pci_read(bdf, off + 4);
                    pci_write(bdf, off + 4, hi);
                    base |= u64::from(hi) << 32;
                    mask |= u64::from(mask_hi) << 32;
                } else if !io {
                    mask |= 0xffff_ffff_0000_0000;
                }
                let len = if mask_lo == 0 { 0 } else { (!mask).wrapping_add(1) };
                bars[i] = Bar { io, base, len: if io { len & 0xffff } else { len } };
                i += if wide { 2 } else { 1 };
            }
            pci_write(bdf, 4, cmd | 7); // I/O space, memory space, bus master
            return Ok(Device { bdf, bars });
        }
    }
    Err("PCI device not found")
}

/// Gives a driver cell its device: a copy of the configuration space,
/// its memory BARs mapped uncached, its first I/O BAR as a port
/// capability, and an I/O space bound to the device when there is an
/// IOMMU.
fn grant_device(d: &Device, mem: u64, space: u64, table: u64, s: &mut Slots) -> Result<bool, &'static str> {
    let me = slots::SELF_CAP_TABLE;
    let e = |_| "out of memory or slots";
    let cfg = s.take();
    sys::retype(mem, kind::FRAME, 1, me, cfg).map_err(e)?;
    sys::map(slots::SELF_SPACE, cfg, SCRATCH, perm::READ | perm::WRITE).map_err(e)?;
    for off in (0..256u32).step_by(4) {
        // SAFETY: the frame is mapped read-write at SCRATCH.
        unsafe { ((SCRATCH + u64::from(off)) as *mut u32).write_volatile(pci_read(d.bdf, off)) };
    }
    sys::unmap(cfg).map_err(e)?;
    sys::map(space, cfg, abi::PCI_CONFIG, perm::READ).map_err(e)?;

    let mut ports_done = false;
    for (n, bar) in d.bars.iter().enumerate() {
        if bar.len == 0 {
            continue;
        }
        if bar.io {
            if !ports_done {
                sys::ports_split(slots::IO_PORTS, bar.base, bar.len, table, abi::PORTS).map_err(|_| "ports refused")?;
                ports_done = true;
            }
            continue;
        }
        for page in 0..(bar.len / PAGE).min(abi::BAR_MAX_PAGES) {
            let f = s.take();
            sys::device_frame(slots::DEVICE_MEMORY, bar.base + page * PAGE, me, f).map_err(|_| "BAR refused")?;
            let v = abi::DEVICE_BASE + n as u64 * abi::BAR_WINDOW + page * PAGE;
            sys::map(space, f, v, perm::READ | perm::WRITE).map_err(e)?;
        }
    }

    let io = s.take();
    sys::retype(mem, kind::IO_SPACE, 8, me, io).map_err(e)?;
    match sys::iospace_bind(io, slots::DMA_CONTROL, u64::from(d.bdf)) {
        Ok(()) => {
            sys::derive(io, table, abi::IOSPACE, R | W, 0).map_err(e)?;
            Ok(true)
        }
        Err(_) => {
            let _ = sys::delete(io);
            Ok(false)
        }
    }
}

struct Service {
    name: &'static str,
    endpoint: u64,
}

fn page_range(start: u64, end: u64) -> impl Iterator<Item = u64> {
    (boot_abi::align_down(start, PAGE)..boot_abi::align_up(end, PAGE)).step_by(PAGE as usize)
}

/// Loads and starts one cell. `id` is its badge on the fault endpoint and
/// on every endpoint it uses.
/// Loads and starts one cell, carving everything it gets from `mem` so
/// that revoking `mem` takes all of it back. Its service endpoint (made by
/// `register_service`) is the exception: it outlives restarts, so clients
/// keep their capabilities.
fn start(
    image: &'static [u8],
    id: u64,
    mem: u64,
    fault_ep: u64,
    services: &[Option<Service>],
    s: &mut Slots,
    ckpt: &mut Checkpoint,
) -> Result<(&'static str, u64), &'static str> {
    let elf = Elf::parse(image).map_err(|_| "not a valid ELF executable")?;
    let m = parse(manifest(&elf)?)?;
    let me = slots::SELF_CAP_TABLE;
    let e = |_| "out of memory or slots";

    let (table, space, thread) = (s.take(), s.take(), s.take());
    // Writable pages (frame slot, address), for checkpoints.
    let mut writable = [(0u64, 0u64); crate::checkpoint::MAX_PAGES + 16];
    let mut nw = 0;
    sys::retype(mem, kind::CAP_TABLE, TABLE_PAGES, me, table).map_err(e)?;
    sys::retype(mem, kind::ADDRESS_SPACE, SPACE_PAGES, me, space).map_err(e)?;
    sys::retype(mem, kind::THREAD, 1, me, thread).map_err(e)?;

    // Image: copy each page through the scratch window, then map it into
    // the cell with its segment's permissions. The frames are not Trusted,
    // so code pages are executable only because the cell's space will
    // have a single thread (I7).
    for seg in elf.load_segments() {
        if seg.vaddr + seg.mem_size > abi::HEAP_BASE {
            return Err("segment outside the cell image area");
        }
        let data = elf.segment_data(&seg);
        let perms = perm::READ
            | if seg.writable() { perm::WRITE } else { 0 }
            | if seg.executable() { perm::EXECUTE } else { 0 };
        for page in page_range(seg.vaddr, seg.vaddr + seg.mem_size) {
            let f = s.take();
            sys::retype(mem, kind::FRAME, 1, me, f).map_err(e)?;
            let lo = page.max(seg.vaddr);
            let hi = (page + PAGE).min(seg.vaddr + data.len() as u64);
            if lo < hi {
                sys::map(slots::SELF_SPACE, f, SCRATCH, perm::READ | perm::WRITE).map_err(e)?;
                let src = &data[(lo - seg.vaddr) as usize..(hi - seg.vaddr) as usize];
                // SAFETY: the frame is mapped read-write at SCRATCH and
                // `lo - page + src.len()` is at most one page.
                unsafe {
                    core::ptr::copy_nonoverlapping(src.as_ptr(), (SCRATCH + lo - page) as *mut u8, src.len());
                }
                sys::unmap(f).map_err(e)?;
            }
            sys::map(space, f, page, perms).map_err(|_| "cannot map image page")?;
            if seg.writable() && nw < writable.len() {
                writable[nw] = (f, page);
                nw += 1;
            }
        }
    }

    // Stack, IPC buffer, heap.
    for i in 0..STACK_PAGES {
        let f = s.take();
        sys::retype(mem, kind::FRAME, 1, me, f).map_err(e)?;
        let v = STACK_TOP - (STACK_PAGES - i) * PAGE;
        sys::map(space, f, v, perm::READ | perm::WRITE).map_err(e)?;
        if nw < writable.len() {
            writable[nw] = (f, v);
            nw += 1;
        }
    }
    let ipc_buffer = s.take();
    sys::retype(mem, kind::FRAME, 1, me, ipc_buffer).map_err(e)?;
    sys::map(space, ipc_buffer, rt::abi::INIT_IPC_BUFFER, perm::READ | perm::WRITE).map_err(e)?;
    // Back to back from the same memory, so physically contiguous.
    for i in 0..m.heap {
        let f = s.take();
        sys::retype(mem, kind::FRAME, 1, me, f).map_err(e)?;
        sys::map(space, f, abi::heap(i), perm::READ | perm::WRITE).map_err(e)?;
        sys::derive(f, table, abi::HEAP_FRAMES + i, R | W, 0).map_err(e)?;
        if nw < writable.len() {
            writable[nw] = (f, abi::heap(i));
            nw += 1;
        }
    }
    ckpt.clear();
    if m.checkpoint {
        // The supervisor's own view of each writable page, and a shadow.
        for (k, &(f, v)) in writable[..nw].iter().enumerate() {
            let (view, shadow) = (s.take(), s.take());
            let at = CHECKPOINT_BASE + id * CHECKPOINT_WINDOW + k as u64 * 2 * PAGE;
            sys::derive(f, me, view, R | W, 0).map_err(e)?;
            sys::map(slots::SELF_SPACE, view, at, perm::READ | perm::WRITE).map_err(e)?;
            sys::retype(mem, kind::FRAME, 1, me, shadow).map_err(e)?;
            sys::map(slots::SELF_SPACE, shadow, at + PAGE, perm::READ | perm::WRITE).map_err(e)?;
            ckpt.add(f, v, at, at + PAGE)?;
        }
        sys::derive(fault_ep, table, abi::CHECKPOINT, W, id).map_err(e)?;
    }
    sys::derive(space, table, abi::SELF_SPACE, R | W, 0).map_err(e)?;

    // Endpoints.
    if let Some(name) = m.provides {
        let svc = services.iter().flatten().find(|x| x.name == name).ok_or("service endpoint missing")?;
        sys::derive(svc.endpoint, table, abi::SERVE, R | W, 0).map_err(e)?;
    }
    sys::derive(fault_ep, table, abi::SUPERVISOR, W, id).map_err(e)?;
    for (i, want) in m.uses.split(',').filter(|u| !u.is_empty()).enumerate() {
        if i as u64 >= abi::MAX_USES {
            return Err("a cell uses too many services");
        }
        // `name?` is optional: the slot stays empty if nobody provides it.
        let (want, optional) = match want.strip_suffix('?') {
            Some(w) => (w, true),
            None => (want, false),
        };
        match services.iter().flatten().find(|x| x.name == want) {
            Some(svc) => sys::derive(svc.endpoint, table, abi::USES + i as u64, W | GRANT, id).map_err(e)?,
            None if optional => {}
            None => return Err("uses a service nobody provides"),
        }
    }

    // Devices.
    let mut confined = None;
    if let Some((ven, dev)) = m.pci {
        let d = pci_device(ven, dev)?;
        confined = Some(grant_device(&d, mem, space, table, s)?);
    }
    if let Some((first, count)) = m.ports {
        sys::ports_split(slots::IO_PORTS, first, count, table, abi::PORTS).map_err(|_| "ports refused")?;
    }
    if let Some(line) = m.irq {
        sys::irq_create(slots::INTERRUPT_CONTROL, line, true, table, abi::IRQ).map_err(|_| "interrupt refused")?;
        let n = s.take();
        sys::retype(mem, kind::NOTIFICATION, 1, me, n).map_err(e)?;
        sys::derive(n, table, abi::IRQ_NOTE, R | W, 0).map_err(e)?;
    }

    let fault = s.take();
    sys::derive(fault_ep, me, fault, W, id).map_err(e)?;
    sys::thread_configure(thread, space, table, fault, CELL_PRIORITY).map_err(|_| "thread configure")?;
    sys::set_ipc_buffer(thread, ipc_buffer).map_err(e)?;
    sys::thread_start(thread, elf.entry, STACK_TOP - 8, 0).map_err(|_| "thread start")?;
    match confined {
        Some(true) => println!("supervisor: {}: device DMA confined to its I/O space (IOMMU)", m.name),
        Some(false) => println!("supervisor: {}: no IOMMU for its device; DMA is NOT confined", m.name),
        None => {}
    }
    Ok((m.name, thread))
}

/// Creates the endpoint for the service a cell provides, from init's own
/// memory.
fn register_service(image: &'static [u8], services: &mut [Option<Service>], s: &mut Slots) -> Result<(), &'static str> {
    let elf = Elf::parse(image).map_err(|_| "not a valid ELF executable")?;
    let Some(name) = parse(manifest(&elf)?)?.provides else { return Ok(()) };
    let ep = s.take();
    sys::retype(slots::MEMORY, kind::ENDPOINT, 1, slots::SELF_CAP_TABLE, ep).map_err(|_| "out of memory")?;
    let free = services.iter_mut().find(|x| x.is_none()).ok_or("too many services")?;
    *free = Some(Service { name, endpoint: ep });
    Ok(())
}

/// Where the supervisor maps checkpointed cells' pages and shadows.
const CHECKPOINT_BASE: u64 = 0x4000_0000;
const CHECKPOINT_WINDOW: u64 = 0x100_0000;

/// Pages of memory each cell's objects are carved from.
const CELL_PAGES: u64 = 192;
/// Restarts after which a cell is left stopped.
const MAX_RESTARTS: u32 = 1000;

struct Cell {
    name: &'static str,
    image: &'static [u8],
    mem: u64,
    /// The slots `start` used, reused on every restart.
    first_slot: u64,
    end_slot: u64,
    restarts: u32,
    /// TSC when the cell last crashed, until it reports ready again.
    crashed_at: u64,
    thread: u64,
}

pub fn run(s: &mut Slots) -> ! {
    let fault_ep = s.take();
    sys::retype(slots::MEMORY, kind::ENDPOINT, 1, slots::SELF_CAP_TABLE, fault_ep).expect("fault endpoint");
    let mut services: [Option<Service>; 8] = Default::default();
    let mut cells: [Option<Cell>; 8] = Default::default();
    let mut ckpts: [Checkpoint; 8] = [const { Checkpoint::new() }; 8];
    for (i, image) in CELLS.iter().enumerate() {
        if image.is_empty() {
            continue;
        }
        let id = i as u64 + 1;
        let mem = s.take();
        if sys::retype(slots::MEMORY, kind::MEMORY, CELL_PAGES, slots::SELF_CAP_TABLE, mem).is_err() {
            println!("supervisor: out of memory for cell {i}");
            continue;
        }
        if let Err(why) = register_service(image, &mut services, s) {
            println!("supervisor: cell {i} not started: {why}");
            continue;
        }
        let first_slot = s.0;
        match start(image, id, mem, fault_ep, &services, s, &mut ckpts[i]) {
            Ok((name, thread)) => {
                println!("supervisor: started cell {name} (badge {id})");
                cells[i] =
                    Some(Cell { name, image, mem, first_slot, end_slot: s.0, restarts: 0, crashed_at: 0, thread });
            }
            Err(why) => println!("supervisor: cell {i} not started: {why}"),
        }
    }
    let n = cells.iter().flatten().count();
    println!("supervisor: {n} cells running, each in its own address space");
    let tsc_khz = sys::tsc_khz().max(1);
    let mut reply = false;
    loop {
        let next = if reply { ipc::reply_recv(fault_ep, 0, &[], &[]) } else { ipc::recv(fault_ep, &[]) };
        reply = false;
        let Ok(m) = next else { continue };
        let index = (m.badge as usize).wrapping_sub(1);
        let Some(cell) = cells.get_mut(index).and_then(|c| c.as_mut()) else { continue };
        let ckpt = &mut ckpts[index];
        if m.label == abi::COMMIT {
            if let Err(err) = ckpt.commit(cell.thread) {
                println!("supervisor: {}: checkpoint failed: {err:?}", cell.name);
            }
            reply = true;
            continue;
        }
        let write_fault = m.label == label::FAULT | 14 && m.words[2] & 3 == 3;
        if write_fault && ckpt.copy_on_write(m.words[0]) {
            reply = true;
            continue;
        }
        if m.label == abi::READY {
            if cell.crashed_at != 0 {
                let us = (sys::rdtsc() - cell.crashed_at) * 1000 / tsc_khz;
                println!("supervisor: {} recovered in {us} us (restart {})", cell.name, cell.restarts);
                cell.crashed_at = 0;
            }
            continue;
        }
        if m.label & !0xffff != label::FAULT {
            continue;
        }
        let t0 = sys::rdtsc();
        println!(
            "supervisor: cell {} crashed (vector {}, address {:#x}, rip {:#x})",
            cell.name,
            m.label & 0xffff,
            m.words[0],
            m.words[1]
        );
        if let Some(pages) = ckpt.rollback(cell.thread) {
            let us = (sys::rdtsc() - t0) * 1000 / tsc_khz;
            println!(
                "supervisor: {} rolled back to its last checkpoint in {us} us ({pages} pages restored, rollback {})",
                cell.name, ckpt.rollbacks
            );
            reply = true;
            continue;
        }
        if cell.restarts >= MAX_RESTARTS {
            println!("supervisor: {} restarted too often; leaving it stopped", cell.name);
            continue;
        }
        restart(cell, m.badge, fault_ep, &services, ckpt);
        // A crash before the restarted cell was ready extends the same
        // recovery, so it is timed from the first crash.
        if cell.crashed_at == 0 {
            cell.crashed_at = t0;
        }
    }
}

/// Kernel undo, v1: throw the cell away and start it again from its
/// image (its checkpoint) behind the same endpoint. Revoking its memory
/// destroys its thread, which fails the request it was serving with
/// `NoReply`; the client's stub then replays or fails the request by its
/// IDL marking.
fn restart(cell: &mut Cell, id: u64, fault_ep: u64, services: &[Option<Service>], ckpt: &mut Checkpoint) {
    cell.restarts += 1;
    let _ = sys::revoke(cell.mem);
    for slot in cell.first_slot..cell.end_slot {
        let _ = sys::delete(slot); // device frames and the fault badge copy
    }
    let mut s = Slots(cell.first_slot);
    match start(cell.image, id, cell.mem, fault_ep, services, &mut s, ckpt) {
        Ok((_, thread)) => cell.thread = thread,
        Err(why) => println!("supervisor: {} could not be restarted: {why}", cell.name),
    }
}
