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

/// Every cell built into init, as a native executable (the address-space
/// rung). A cell's id (its badge) is its position here plus one.
const CELLS: [(&str, &[u8]); 10] = [
    ("console", include_bytes!(env!("FLUID_CELL_CONSOLE"))),
    ("virtio-blk", include_bytes!(env!("FLUID_CELL_VIRTIO_BLK"))),
    ("virtio-net", include_bytes!(env!("FLUID_CELL_VIRTIO_NET"))),
    ("framebuffer", include_bytes!(env!("FLUID_CELL_FRAMEBUFFER"))),
    ("kv", include_bytes!(env!("FLUID_CELL_KV"))),
    ("fs", include_bytes!(env!("FLUID_CELL_FS"))),
    ("ping", include_bytes!(env!("FLUID_CELL_PING"))),
    ("pinger", include_bytes!(env!("FLUID_CELL_PINGER"))),
    ("shell", include_bytes!(env!("FLUID_CELL_SHELL"))),
    ("sandbox", include_bytes!(env!("FLUID_CELL_SANDBOX"))),
];

/// The same cells' source built to IR (the sandbox rung), for those that
/// have been.
const IR_CELLS: [(&str, &[u8]); 5] = [
    ("console", include_bytes!(env!("FLUID_IR_CONSOLE"))),
    ("kv", include_bytes!(env!("FLUID_IR_KV"))),
    ("ping", include_bytes!(env!("FLUID_IR_PING"))),
    ("pinger", include_bytes!(env!("FLUID_IR_PINGER"))),
    ("shell", include_bytes!(env!("FLUID_IR_SHELL"))),
];

/// Placement policy, v0: the cells to run on the sandbox rung, chosen at
/// build time (`FLUID_SANDBOX`, comma-separated). Everything else runs on
/// the address-space rung. Phase 5 replaces this with a policy cell.
const SANDBOX: &str = env!("FLUID_SANDBOX");

/// The IR image of `name`, if the placement puts it in the sandbox.
fn placed(name: &str) -> Option<&'static [u8]> {
    if !SANDBOX.split(',').any(|n| n == name) {
        return None;
    }
    IR_CELLS.iter().find(|(n, i)| *n == name && !i.is_empty()).map(|(_, i)| *i)
}

/// Window in init's own space used to fill a cell's pages.
pub(crate) const SCRATCH: u64 = 0x3000_0000;
const STACK_PAGES: u64 = 16;
const STACK_TOP: u64 = 0x0000_7000_0000_0000;
const TABLE_PAGES: u64 = 4;
const SPACE_PAGES: u64 = 24;
pub(crate) const CELL_PRIORITY: u64 = 10;
pub(crate) const PAGE: u64 = 4096;

pub(crate) const R: u8 = 1;
pub(crate) const W: u8 = 2;
pub(crate) const X: u8 = 4;
const GRANT: u8 = 8;

/// A parsed manifest.
#[derive(Default)]
pub(crate) struct Manifest<'a> {
    pub name: &'a str,
    pub provides: Option<&'a str>,
    pub uses: &'a str,
    pub ports: Option<(u64, u64)>,
    pub irq: Option<u64>,
    pub pci: Option<(u32, u32)>,
    pub heap: u64,
    pub checkpoint: bool,
}

fn number(s: &str) -> Result<u64, &'static str> {
    let r = match s.strip_prefix("0x") {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => s.parse(),
    };
    r.map_err(|_| "bad number in manifest")
}

pub(crate) fn parse(text: &str) -> Result<Manifest<'_>, &'static str> {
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

pub(crate) struct Service {
    pub name: &'static str,
    pub endpoint: u64,
}

fn page_range(start: u64, end: u64) -> impl Iterator<Item = u64> {
    (boot_abi::align_down(start, PAGE)..boot_abi::align_up(end, PAGE)).step_by(PAGE as usize)
}

/// Copies each page of an ELF image through the scratch window into a new
/// frame from `mem` and maps it into `space` with its segment's
/// permissions; `writable(frame, address)` hears of every writable page.
/// Code pages are vouched for (spec I7) if `trusted`: only for the
/// sandbox host, which is built into init like the supervisor itself.
/// Otherwise they are executable only because the cell's space has a
/// single thread.
pub(crate) fn load_elf(
    elf: &Elf<'_>,
    mem: u64,
    space: u64,
    s: &mut Slots,
    trusted: bool,
    writable: &mut dyn FnMut(u64, u64),
) -> Result<(), &'static str> {
    let me = slots::SELF_CAP_TABLE;
    let e = |_| "out of memory or slots";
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
            let f = if trusted && seg.executable() { vouch(f, s)? } else { f };
            sys::map(space, f, page, perms).map_err(|_| "cannot map image page")?;
            if seg.writable() {
                writable(f, page);
            }
        }
    }
    Ok(())
}

/// Replaces the frame capability in `f` (filled, unmapped) by a trusted
/// read+execute one in a new slot, and gives up the writable one, so that
/// nothing can write the code any more (spec I7, O1).
pub(crate) fn vouch(f: u64, s: &mut Slots) -> Result<u64, &'static str> {
    let me = slots::SELF_CAP_TABLE;
    let (rx, trusted) = (s.take(), s.take());
    let e = |_| "cannot vouch for code";
    sys::derive(f, me, rx, R | X, 0).map_err(e)?;
    sys::vouch(slots::CODE_SIGNING, rx, me, trusted).map_err(e)?;
    // The trusted copy stays a descendant of the cell's memory, so
    // revoking that still takes it back.
    sys::delete(rx).map_err(e)?;
    sys::delete(f).map_err(e)?;
    Ok(trusted)
}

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

    load_elf(&elf, mem, space, s, false, &mut |f, page| {
        if nw < writable.len() {
            writable[nw] = (f, page);
            nw += 1;
        }
    })?;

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

    let confined = grant(&m, 0, id, table, mem, space, fault_ep, services, s)?;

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

/// Gives a cell what its manifest asks for: its service endpoint, the
/// endpoints it uses (badged with `id`), its device, ports and interrupt.
/// Slots are the `rt::cell` layout plus `base` (a window of the sandbox
/// host's table for an IR cell). Returns whether the device's DMA is
/// confined, if it has one.
#[allow(clippy::too_many_arguments)]
pub(crate) fn grant(
    m: &Manifest<'_>,
    base: u64,
    id: u64,
    table: u64,
    mem: u64,
    space: u64,
    fault_ep: u64,
    services: &[Option<Service>],
    s: &mut Slots,
) -> Result<Option<bool>, &'static str> {
    let me = slots::SELF_CAP_TABLE;
    let e = |_| "out of memory or slots";
    if let Some(name) = m.provides {
        let svc = services.iter().flatten().find(|x| x.name == name).ok_or("service endpoint missing")?;
        sys::derive(svc.endpoint, table, base + abi::SERVE, R | W, 0).map_err(e)?;
    }
    sys::derive(fault_ep, table, base + abi::SUPERVISOR, W, id).map_err(e)?;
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
            Some(svc) => sys::derive(svc.endpoint, table, base + abi::USES + i as u64, W | GRANT, id).map_err(e)?,
            None if optional => {}
            None => return Err("uses a service nobody provides"),
        }
    }
    let mut confined = None;
    if let Some((ven, dev)) = m.pci {
        if base != 0 {
            return Err("PCI devices are not offered on the sandbox rung yet");
        }
        let d = pci_device(ven, dev)?;
        confined = Some(grant_device(&d, mem, space, table, s)?);
    }
    if let Some((first, count)) = m.ports {
        sys::ports_split(slots::IO_PORTS, first, count, table, base + abi::PORTS).map_err(|_| "ports refused")?;
    }
    if let Some(line) = m.irq {
        sys::irq_create(slots::INTERRUPT_CONTROL, line, true, table, base + abi::IRQ)
            .map_err(|_| "interrupt refused")?;
        let n = s.take();
        sys::retype(mem, kind::NOTIFICATION, 1, me, n).map_err(e)?;
        sys::derive(n, table, base + abi::IRQ_NOTE, R | W, 0).map_err(e)?;
    }
    Ok(confined)
}

/// The manifest of a cell's native image.
fn native_manifest(image: &'static [u8]) -> Result<&'static str, &'static str> {
    manifest(&Elf::parse(image).map_err(|_| "not a valid ELF executable")?)
}

/// Creates the endpoint for the service a cell provides, from init's own
/// memory.
fn register_service(
    manifest: &'static str,
    services: &mut [Option<Service>],
    s: &mut Slots,
) -> Result<(), &'static str> {
    let Some(name) = parse(manifest)?.provides else { return Ok(()) };
    let ep = s.take();
    sys::retype(slots::MEMORY, kind::ENDPOINT, 1, slots::SELF_CAP_TABLE, ep).map_err(|_| "out of memory")?;
    let free = services.iter_mut().find(|x| x.is_none()).ok_or("too many services")?;
    *free = Some(Service { name, endpoint: ep });
    Ok(())
}

/// Where the supervisor maps checkpointed cells' pages and shadows.
pub(crate) const CHECKPOINT_BASE: u64 = 0x4000_0000;
pub(crate) const CHECKPOINT_WINDOW: u64 = 0x100_0000;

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
    /// This is the sandbox host, holding the IR cells placed there.
    sandbox: bool,
    /// For the sandbox: its entry and each IR cell's thread, and how
    /// each IR cell has been recovered.
    started: crate::sandbox::Started,
    members: [Member; rt::sandbox::MAX_INSTANCES as usize],
}

/// Recovery bookkeeping of one IR cell in the sandbox.
#[derive(Clone, Copy, Default)]
struct Member {
    restarts: u32,
    /// TSC when it last crashed, until it reports ready again.
    crashed_at: u64,
}

/// The sandbox host's index in `CELLS`, and instance `k` of the IR cell
/// with index `index` there.
fn member_of(index: usize) -> Option<(usize, usize)> {
    let host = CELLS.iter().position(|(name, _)| *name == "sandbox")?;
    let k = sandbox_members().get().iter().position(|m| m.id as usize == index + 1)?;
    Some((host, k))
}

/// Per-cell recovery in the sandbox: IR cell `k` trapped. Stops its
/// thread, fails the request it was serving, copies its memory and
/// globals back from their shadows, and starts the thread again: back
/// in its server loop if it has a checkpoint, from `_start` otherwise.
fn recover_member(cell: &mut Cell, k: usize, ckpts: &mut [Checkpoint], tsc_khz: u64) {
    let members = sandbox_members();
    let Some(m) = members.get().get(k) else { return };
    let (thread, t0) = (cell.started.threads[k], sys::rdtsc());
    println!("supervisor: cell {} crashed in the sandbox", m.name);
    let _ = sys::thread_suspend(thread);
    let _ = sys::thread_abandon_reply(thread);
    let st = &mut cell.members[k];
    if st.restarts >= MAX_RESTARTS {
        println!("supervisor: {} restarted too often; leaving it stopped", m.name);
        return;
    }
    st.restarts += 1;
    let ckpt = &mut ckpts[m.id as usize - 1];
    let pages = ckpt.restore().unwrap_or(0);
    let mode = if ckpt.committed() { rt::sandbox::RESUME } else { rt::sandbox::START };
    let (top, arg) = (rt::sandbox::stack_top(k as u64) - 8, rt::sandbox::entry_arg(k as u64, mode));
    if sys::thread_start(thread, cell.started.entry, top, arg).is_err() {
        println!("supervisor: {} could not be restarted", m.name);
        return;
    }
    let us = (sys::rdtsc() - t0) * 1000 / tsc_khz;
    if mode == rt::sandbox::RESUME {
        ckpt.rollbacks += 1;
        println!(
            "supervisor: {} rolled back to its last checkpoint in {us} us ({pages} pages restored, rollback {}); \
             the rest of the sandbox kept running",
            m.name, ckpt.rollbacks
        );
    } else {
        println!(
            "supervisor: {} restarted from its initial state ({pages} pages restored); the rest of the sandbox \
             kept running",
            m.name
        );
        if st.crashed_at == 0 {
            st.crashed_at = t0;
        }
    }
}

/// Pages of memory the sandbox host and its IR cells are carved from.
const SANDBOX_PAGES: u64 = 2048;

/// The IR cells placed in the sandbox, with their ids. (Not on the heap:
/// it is reused whenever nothing on it is live.)
fn sandbox_members() -> crate::sandbox::Members {
    let mut m = crate::sandbox::Members::default();
    for (i, (name, _)) in CELLS.iter().enumerate() {
        if let Some(image) = placed(name)
            && m.len < m.items.len()
        {
            m.items[m.len] = crate::sandbox::Member { name, image, id: i as u64 + 1 };
            m.len += 1;
        }
    }
    m
}

pub fn run(s: &mut Slots) -> ! {
    let fault_ep = s.take();
    sys::retype(slots::MEMORY, kind::ENDPOINT, 1, slots::SELF_CAP_TABLE, fault_ep).expect("fault endpoint");
    let mut services: [Option<Service>; 16] = Default::default();
    let mut cells: [Option<Cell>; 16] = Default::default();
    let mut ckpts: [Checkpoint; 16] = [const { Checkpoint::new() }; 16];
    let sandboxed = CELLS.iter().any(|(name, _)| placed(name).is_some());
    if sandboxed && let Err(why) = crate::heap::init(s) {
        println!("supervisor: no heap for the IR compiler: {why}");
    }
    // Every service endpoint first, so that start order does not matter.
    let mut ok = [false; 16];
    for (i, (name, image)) in CELLS.iter().enumerate() {
        if image.is_empty() || *name == "sandbox" {
            continue;
        }
        let text = match placed(name) {
            Some(ir) => crate::sandbox::manifest(ir),
            None => native_manifest(image),
        };
        match text.and_then(|t| register_service(t, &mut services, s)) {
            Ok(()) => ok[i] = true,
            Err(why) => println!("supervisor: cell {name} not started: {why}"),
        }
    }
    let host = CELLS.iter().position(|(name, _)| *name == "sandbox").expect("sandbox host");
    if sandboxed && !CELLS[host].1.is_empty() {
        let id = host as u64 + 1;
        let mem = s.take();
        let first_slot = s.0;
        let members = sandbox_members();
        let r = sys::retype(slots::MEMORY, kind::MEMORY, SANDBOX_PAGES, slots::SELF_CAP_TABLE, mem)
            .map_err(|_| "out of memory")
            .and_then(|_| {
                crate::sandbox::start(CELLS[host].1, members.get(), id, mem, fault_ep, &services, s, &mut ckpts)
            });
        match r {
            Ok(started) => {
                for m in members.get() {
                    println!("supervisor: started cell {} (badge {}) in the sandbox", m.name, m.id);
                }
                cells[host] = Some(Cell {
                    name: "sandbox",
                    image: CELLS[host].1,
                    mem,
                    first_slot,
                    end_slot: s.0,
                    restarts: 0,
                    crashed_at: 0,
                    thread: started.threads[0],
                    sandbox: true,
                    started,
                    members: Default::default(),
                });
            }
            Err(why) => println!("supervisor: sandbox not started: {why}"),
        }
    }
    for (i, (name, image)) in CELLS.iter().enumerate() {
        if !ok[i] || placed(name).is_some() {
            continue;
        }
        let id = i as u64 + 1;
        let mem = s.take();
        if sys::retype(slots::MEMORY, kind::MEMORY, CELL_PAGES, slots::SELF_CAP_TABLE, mem).is_err() {
            println!("supervisor: out of memory for cell {name}");
            continue;
        }
        let first_slot = s.0;
        match start(image, id, mem, fault_ep, &services, s, &mut ckpts[i]) {
            Ok((name, thread)) => {
                println!("supervisor: started cell {name} (badge {id})");
                cells[i] = Some(Cell {
                    name,
                    image,
                    mem,
                    first_slot,
                    end_slot: s.0,
                    restarts: 0,
                    crashed_at: 0,
                    thread,
                    sandbox: false,
                    started: Default::default(),
                    members: Default::default(),
                });
            }
            Err(why) => println!("supervisor: cell {name} not started: {why}"),
        }
    }
    let n = cells.iter().flatten().filter(|c| !c.sandbox).count();
    match cells.iter().flatten().any(|c| c.sandbox) {
        true => println!(
            "supervisor: {n} cells running in their own address spaces, {} in the sandbox ({SANDBOX})",
            sandbox_members().len
        ),
        false => println!("supervisor: {n} cells running, each in its own address space"),
    }
    let tsc_khz = sys::tsc_khz().max(1);
    let mut reply = false;
    loop {
        let next = if reply { ipc::reply_recv(fault_ep, 0, &[], &[]) } else { ipc::recv(fault_ep, &[]) };
        reply = false;
        let Ok(m) = next else { continue };
        // Faults of an IR cell's thread carry its instance above the
        // sandbox's id (`rt::sandbox::fault_badge`).
        let index = ((m.badge & 0xff) as usize).wrapping_sub(1);
        if matches!(cells.get(index), Some(None)) {
            // An IR cell in the sandbox, through its own capabilities.
            let Some((host, k)) = member_of(index) else { continue };
            let Some(cell) = cells[host].as_mut() else { continue };
            if m.label == abi::COMMIT {
                if let Err(err) = ckpts[index].commit_pages() {
                    println!("supervisor: {}: checkpoint failed: {err:?}", CELLS[index].0);
                }
                reply = true;
            } else if m.label == abi::READY && cell.members[k].crashed_at != 0 {
                let st = &mut cell.members[k];
                let us = (sys::rdtsc() - st.crashed_at) * 1000 / tsc_khz;
                println!("supervisor: {} recovered in {us} us (restart {})", CELLS[index].0, st.restarts);
                st.crashed_at = 0;
            }
            continue;
        }
        let Some(cell) = cells.get_mut(index).and_then(|c| c.as_mut()) else { continue };
        if cell.sandbox && m.label == rt::sandbox::CRASHED {
            recover_member(cell, m.words[0] as usize, &mut ckpts, tsc_khz);
            // The cell's own thread was restarted; another thread waits.
            reply = m.words[1] == 0;
            continue;
        }
        let write_fault = m.label == label::FAULT | 14 && m.words[2] & 3 == 3;
        if cell.sandbox && write_fault {
            let addr = m.words[0];
            if sandbox_members().get().iter().any(|x| ckpts[x.id as usize - 1].copy_on_write(addr)) {
                reply = true;
                continue;
            }
        }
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
        restart(cell, index as u64 + 1, fault_ep, &services, &mut ckpts);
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
fn restart(cell: &mut Cell, id: u64, fault_ep: u64, services: &[Option<Service>], ckpts: &mut [Checkpoint]) {
    cell.restarts += 1;
    let _ = sys::revoke(cell.mem);
    for slot in cell.first_slot..cell.end_slot {
        let _ = sys::delete(slot); // device frames and the fault badge copy
    }
    let mut s = Slots(cell.first_slot);
    let r = if cell.sandbox {
        crate::sandbox::start(cell.image, sandbox_members().get(), id, cell.mem, fault_ep, services, &mut s, ckpts).map(
            |started| {
                cell.started = started;
                started.threads[0]
            },
        )
    } else {
        start(cell.image, id, cell.mem, fault_ep, services, &mut s, &mut ckpts[id as usize - 1]).map(|(_, t)| t)
    };
    match r {
        Ok(thread) => cell.thread = thread,
        Err(why) => println!("supervisor: {} could not be restarted: {why}", cell.name),
    }
}
