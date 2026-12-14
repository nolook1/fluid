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
//! service must be started before its users; a faulting cell is reported
//! and left stopped (restart and replay are kernel undo, Phase 3); PCI
//! enumeration covers bus 0 only.

use crate::Slots;
use boot_abi::elf::Elf;
use rt::cell as abi;
use rt::sys::{self, init_slots as slots, kind, label, perm};
use rt::{ipc, println};

const CELLS: [&[u8]; 4] = [
    include_bytes!(env!("FLUID_CELL_CONSOLE")),
    include_bytes!(env!("FLUID_CELL_VIRTIO_BLK")),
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

/// Finds a device on bus 0, enables I/O decoding and bus mastering, and
/// returns its I/O BAR 0 as (first port, length).
fn pci_device(vendor: u32, device: u32) -> Result<(u64, u64), &'static str> {
    for dev in 0..32u32 {
        for func in 0..8u32 {
            let bdf = dev << 3 | func;
            if pci_read(bdf, 0) != device << 16 | vendor {
                continue;
            }
            let cmd = pci_read(bdf, 4) & 0xffff;
            pci_write(bdf, 4, cmd & !3); // decoding off while sizing the BAR
            let bar = pci_read(bdf, 0x10);
            pci_write(bdf, 0x10, u32::MAX);
            let mask = pci_read(bdf, 0x10);
            pci_write(bdf, 0x10, bar);
            if bar & 1 == 0 {
                return Err("BAR 0 is not an I/O BAR");
            }
            let len = u64::from((!(mask & !3)).wrapping_add(1) & 0xffff);
            pci_write(bdf, 4, cmd | 1 | 4); // I/O space, bus master
            return Ok((u64::from(bar & !3), len));
        }
    }
    Err("PCI device not found")
}

struct Service {
    name: &'static str,
    endpoint: u64,
}

struct Started {
    name: &'static str,
}

fn page_range(start: u64, end: u64) -> impl Iterator<Item = u64> {
    (boot_abi::align_down(start, PAGE)..boot_abi::align_up(end, PAGE)).step_by(PAGE as usize)
}

/// Loads and starts one cell. `id` is its badge on the fault endpoint and
/// on every endpoint it uses.
fn start(
    image: &'static [u8],
    id: u64,
    fault_ep: u64,
    services: &mut [Option<Service>],
    s: &mut Slots,
) -> Result<&'static str, &'static str> {
    let elf = Elf::parse(image).map_err(|_| "not a valid ELF executable")?;
    let m = parse(manifest(&elf)?)?;
    let me = slots::SELF_CAP_TABLE;
    let e = |_| "out of memory or slots";

    let (table, space, thread) = (s.take(), s.take(), s.take());
    sys::retype(slots::MEMORY, kind::CAP_TABLE, TABLE_PAGES, me, table).map_err(e)?;
    sys::retype(slots::MEMORY, kind::ADDRESS_SPACE, SPACE_PAGES, me, space).map_err(e)?;
    sys::retype(slots::MEMORY, kind::THREAD, 1, me, thread).map_err(e)?;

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
            sys::retype(slots::MEMORY, kind::FRAME, 1, me, f).map_err(e)?;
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
        }
    }

    // Stack, IPC buffer, heap.
    for i in 0..STACK_PAGES {
        let f = s.take();
        sys::retype(slots::MEMORY, kind::FRAME, 1, me, f).map_err(e)?;
        sys::map(space, f, STACK_TOP - (STACK_PAGES - i) * PAGE, perm::READ | perm::WRITE).map_err(e)?;
    }
    let ipc_buffer = s.take();
    sys::retype(slots::MEMORY, kind::FRAME, 1, me, ipc_buffer).map_err(e)?;
    sys::map(space, ipc_buffer, rt::abi::INIT_IPC_BUFFER, perm::READ | perm::WRITE).map_err(e)?;
    // Back to back from the same memory, so physically contiguous.
    for i in 0..m.heap {
        let f = s.take();
        sys::retype(slots::MEMORY, kind::FRAME, 1, me, f).map_err(e)?;
        sys::map(space, f, abi::heap(i), perm::READ | perm::WRITE).map_err(e)?;
        sys::derive(f, table, abi::HEAP_FRAMES + i, R | W, 0).map_err(e)?;
    }
    sys::derive(space, table, abi::SELF_SPACE, R | W, 0).map_err(e)?;

    // Endpoints.
    if let Some(name) = m.provides {
        let ep = s.take();
        sys::retype(slots::MEMORY, kind::ENDPOINT, 1, me, ep).map_err(e)?;
        sys::derive(ep, table, abi::SERVE, R | W, 0).map_err(e)?;
        let free = services.iter_mut().find(|x| x.is_none()).ok_or("too many services")?;
        *free = Some(Service { name, endpoint: ep });
    }
    for (i, want) in m.uses.split(',').filter(|u| !u.is_empty()).enumerate() {
        if i >= 4 {
            return Err("a cell may use at most 4 services");
        }
        let svc = services.iter().flatten().find(|x| x.name == want).ok_or("uses a service nobody provides")?;
        sys::derive(svc.endpoint, table, abi::USES + i as u64, W | GRANT, id).map_err(e)?;
    }

    // Devices.
    let mut arg = 0;
    let mut ports = m.ports;
    if let Some((ven, dev)) = m.pci {
        let (first, len) = pci_device(ven, dev)?;
        ports = Some((first, len));
        arg = first;
    }
    if let Some((first, count)) = ports {
        sys::ports_split(slots::IO_PORTS, first, count, table, abi::PORTS).map_err(|_| "ports refused")?;
    }
    if let Some(line) = m.irq {
        sys::irq_create(slots::INTERRUPT_CONTROL, line, true, table, abi::IRQ).map_err(|_| "interrupt refused")?;
        let n = s.take();
        sys::retype(slots::MEMORY, kind::NOTIFICATION, 1, me, n).map_err(e)?;
        sys::derive(n, table, abi::IRQ_NOTE, R | W, 0).map_err(e)?;
    }

    let fault = s.take();
    sys::derive(fault_ep, me, fault, W, id).map_err(e)?;
    sys::thread_configure(thread, space, table, fault, CELL_PRIORITY).map_err(|_| "thread configure")?;
    sys::set_ipc_buffer(thread, ipc_buffer).map_err(e)?;
    sys::thread_start(thread, elf.entry, STACK_TOP - 8, arg).map_err(|_| "thread start")?;
    Ok(m.name)
}

pub fn run(s: &mut Slots) -> ! {
    let fault_ep = s.take();
    sys::retype(slots::MEMORY, kind::ENDPOINT, 1, slots::SELF_CAP_TABLE, fault_ep).expect("fault endpoint");
    let mut services: [Option<Service>; 8] = Default::default();
    let mut started: [Option<Started>; 8] = Default::default();
    for (i, image) in CELLS.iter().enumerate() {
        if image.is_empty() {
            continue;
        }
        let id = i as u64 + 1;
        match start(image, id, fault_ep, &mut services, s) {
            Ok(name) => {
                println!("supervisor: started cell {name} (badge {id})");
                started[i] = Some(Started { name });
            }
            Err(why) => println!("supervisor: cell {i} not started: {why}"),
        }
    }
    let n = started.iter().flatten().count();
    println!("supervisor: {n} cells running, each in its own address space");
    loop {
        let Ok(m) = ipc::recv(fault_ep, &[]) else { continue };
        let name = started.get(m.badge as usize - 1).and_then(|c| c.as_ref()).map_or("?", |c| c.name);
        if m.label & !0xffff == label::FAULT {
            println!(
                "supervisor: cell {name} faulted (vector {}, address {:#x}); it stays stopped until kernel undo (Phase 3)",
                m.label & 0xffff,
                m.words[0]
            );
        }
    }
}
