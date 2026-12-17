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
use core::sync::atomic::{AtomicU64, Ordering};
use rt::cell as abi;
use rt::placement::{self, Board, Entry, rung};
use rt::sandbox as sb;
use rt::sys::{self, init_slots as slots, kind, label, perm};
use rt::{ipc, println};

/// Every cell built into init, as a native executable (the address-space
/// rung). A cell's id (its badge) is its position here plus one.
const CELLS: [(&str, &[u8]); 30] = [
    ("console", include_bytes!(env!("FLUID_CELL_CONSOLE"))),
    ("virtio-blk", include_bytes!(env!("FLUID_CELL_VIRTIO_BLK"))),
    ("virtio-net", include_bytes!(env!("FLUID_CELL_VIRTIO_NET"))),
    ("compositor", include_bytes!(env!("FLUID_CELL_COMPOSITOR"))),
    ("kv", include_bytes!(env!("FLUID_CELL_KV"))),
    ("fs", include_bytes!(env!("FLUID_CELL_FS"))),
    ("ping", include_bytes!(env!("FLUID_CELL_PING"))),
    ("pinger", include_bytes!(env!("FLUID_CELL_PINGER"))),
    ("shell", include_bytes!(env!("FLUID_CELL_SHELL"))),
    ("sandbox", include_bytes!(env!("FLUID_CELL_SANDBOX"))),
    ("placement", include_bytes!(env!("FLUID_CELL_PLACEMENT"))),
    ("pager", include_bytes!(env!("FLUID_CELL_PAGER"))),
    ("pressure", include_bytes!(env!("FLUID_CELL_PRESSURE"))),
    ("ramdisk", include_bytes!(env!("FLUID_CELL_RAMDISK"))),
    ("store", include_bytes!(env!("FLUID_CELL_STORE"))),
    ("virtio-keyboard", include_bytes!(env!("FLUID_CELL_VIRTIO_KEYBOARD"))),
    ("virtio-tablet", include_bytes!(env!("FLUID_CELL_VIRTIO_TABLET"))),
    ("notes", include_bytes!(env!("FLUID_CELL_NOTES"))),
    ("monitor", include_bytes!(env!("FLUID_CELL_MONITOR"))),
    ("audio", include_bytes!(env!("FLUID_CELL_AUDIO"))),
    ("documents", include_bytes!(env!("FLUID_CELL_DOCUMENTS"))),
    ("files", include_bytes!(env!("FLUID_CELL_FILES"))),
    ("terminal", include_bytes!(env!("FLUID_CELL_TERMINAL"))),
    ("intruder", include_bytes!(env!("FLUID_CELL_INTRUDER"))),
    ("access", include_bytes!(env!("FLUID_CELL_ACCESS"))),
    ("reader", include_bytes!(env!("FLUID_CELL_READER"))),
    ("prefs", include_bytes!(env!("FLUID_CELL_PREFS"))),
    ("settings", include_bytes!(env!("FLUID_CELL_SETTINGS"))),
    ("clipboard", include_bytes!(env!("FLUID_CELL_CLIPBOARD"))),
    ("notify", include_bytes!(env!("FLUID_CELL_NOTIFY"))),
];

/// The same cells' source built to IR (the sandbox rung), for those that
/// have been.
const IR_CELLS: [(&str, &[u8]); 7] = [
    ("console", include_bytes!(env!("FLUID_IR_CONSOLE"))),
    ("kv", include_bytes!(env!("FLUID_IR_KV"))),
    ("ping", include_bytes!(env!("FLUID_IR_PING"))),
    ("pinger", include_bytes!(env!("FLUID_IR_PINGER"))),
    ("shell", include_bytes!(env!("FLUID_IR_SHELL"))),
    ("ramdisk", include_bytes!(env!("FLUID_IR_RAMDISK"))),
    ("store", include_bytes!(env!("FLUID_IR_STORE"))),
];

/// Where cells start (`FLUID_SANDBOX`, comma-separated, chosen at build
/// time): those named run on the sandbox rung if the invariants allow it
/// (`rt::placement::allowed`), everything else on the address-space rung.
/// Page-fault error code bit: a protection key denied the access.
const PF_PROTECTION_KEY: u64 = 1 << 5;

const SANDBOX: &str = env!("FLUID_SANDBOX");

/// `policy`: the placement policy cell runs and may move cells between
/// rungs at run time (Phase 5). `fixed` (tests that need a fixed layout):
/// cells stay where they start.
const PLACEMENT: &str = env!("FLUID_PLACEMENT");

/// Cells built from third-party source (`FLUID_THIRD_PARTY`,
/// comma-separated). Trust comes from how a cell was built and signed,
/// never from its own manifest: a cell cannot vouch for itself. Until
/// local signing exists (roadmap), the build says which cells are ours.
const THIRD_PARTY: &str = env!("FLUID_THIRD_PARTY");

/// Fused groups (`FLUID_FUSE`, Phase 8): `client>server` pairs. The
/// supervisor fuses a pair only if both may (see `Supervisor::fuse`).
const FUSE: &str = env!("FLUID_FUSE");

/// Whether the launcher may offer and start the app `name`: every app
/// except the hostile test app, which only test builds offer.
fn offered(name: &str) -> bool {
    name != "intruder" || cfg!(feature = "test-apps")
}

fn listed(list: &str, name: &str) -> bool {
    list.split(',').any(|n| n == name)
}

fn dynamic() -> bool {
    PLACEMENT == "policy"
}

fn trust_of(name: &str) -> u64 {
    if listed(THIRD_PARTY, name) { placement::trust::THIRD_PARTY } else { placement::trust::FIRST_PARTY }
}

/// The IR build of `name`, if there is one.
fn ir_image(name: &str) -> Option<&'static [u8]> {
    IR_CELLS.iter().find(|(n, i)| *n == name && !i.is_empty()).map(|(_, i)| *i)
}

/// Window in init's own space used to fill a cell's pages.
pub(crate) const SCRATCH: u64 = 0x3000_0000;
const STACK_TOP: u64 = abi::STACK_TOP;
/// Where the supervisor sees each native cell's request note (the top
/// page of its stack, read-only), by cell id.
const NOTE_VIEW: u64 = 0x6100_0000;
// Manifests and the memory a cell gets: pure, tested and proved there.
use supervisor_core::quarantine::{Suspects, Verdict};
use supervisor_core::{Call, STACK_PAGES, may_call, space_pages, table_pages};
pub(crate) use supervisor_core::{IRQ_MSI, Manifest, parse};
const _: () = assert!(supervisor_core::HEAP_MAX == abi::HEAP_MAX);
pub(crate) const CELL_PRIORITY: u64 = 10;
pub(crate) const PAGE: u64 = 4096;

pub(crate) const R: u8 = 1;
pub(crate) const W: u8 = 2;
pub(crate) const X: u8 = 4;
const GRANT: u8 = 8;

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

/// What a PCI class code is, for the hardware report.
fn class_name(class: u32) -> &'static str {
    match class >> 8 {
        0x0100 => "storage (SCSI, virtio)",
        0x0106 => "SATA (AHCI)",
        0x0108 if class & 0xff == 2 => "NVMe storage",
        0x0108 => "non-volatile memory",
        0x0200 => "Ethernet",
        0x0280 => "network (Wi-Fi?)",
        0x0300 => "display (VGA)",
        0x0380 | 0x0302 => "display",
        0x0403 => "audio (HD Audio)",
        0x0600 => "host bridge",
        0x0601 => "ISA bridge",
        0x0604 => "PCI bridge",
        0x0880 => "system peripheral",
        0x0c03 if class & 0xff == 0x30 => "USB (xHCI)",
        0x0c03 => "USB",
        0x0c05 => "SMBus",
        0x0c80 => "Thunderbolt",
        0x0700 | 0x0780 => "serial/communication",
        0x1180 => "signal processing",
        _ => "other",
    }
}

/// The hardware report: every PCI function on every bus, through the
/// legacy configuration ports. On a new machine this is the list of
/// drivers it needs.
fn pci_report() {
    let mut n = 0;
    for bus in 0..256u32 {
        for dev in 0..32u32 {
            for func in 0..8u32 {
                let bdf = bus << 8 | dev << 3 | func;
                let id = pci_read(bdf, 0);
                if id & 0xffff == 0xffff {
                    if func == 0 {
                        break;
                    }
                    continue;
                }
                let class = pci_read(bdf, 8) >> 8;
                println!(
                    "pci: {bus:02x}:{dev:02x}.{func} {:04x}:{:04x} class {class:06x} {}",
                    id & 0xffff,
                    id >> 16,
                    class_name(class)
                );
                n += 1;
                // Single-function devices answer at every function number.
                if func == 0 && pci_read(bdf, 0xc) >> 16 & 0x80 == 0 {
                    break;
                }
            }
        }
    }
    println!("pci: {n} functions");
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
fn pci_device(vendor: u32, device: u32, nth: u32) -> Result<Device, &'static str> {
    let mut seen = 0;
    for dev in 0..32u32 {
        for func in 0..8u32 {
            let bdf = dev << 3 | func;
            if pci_read(bdf, 0) != device << 16 | vendor {
                continue;
            }
            seen += 1;
            if seen <= nth {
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

/// Turns on MSI-X for a device (its configuration space is the
/// supervisor's to write) and turns off its legacy interrupt line. Every
/// table entry starts masked; the driver programs and unmasks its own
/// (`rt::sys::msi_target`).
fn enable_msix(bdf: u32) -> Result<(), &'static str> {
    let mut p = pci_read(bdf, 0x34) & 0xfc;
    for _ in 0..48 {
        if p == 0 {
            break;
        }
        let head = pci_read(bdf, p);
        if head & 0xff == 0x11 {
            let control = (head >> 16 | 0x8000) & !0x4000; // enable, unmask the function
            pci_write(bdf, p, head & 0xffff | control << 16);
            pci_write(bdf, 4, pci_read(bdf, 4) & 0xffff | 1 << 10); // INTx off
            return Ok(());
        }
        p = head >> 8 & 0xfc;
    }
    Err("irq=msi, but the device has no MSI-X")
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
    /// The provider's outbox page (`outbox=yes`), or 0. Like the
    /// endpoint, it is made from init's own memory and outlives restarts.
    pub outbox: u64,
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
/// read+execute one in the same slot, and gives up the writable one, so
/// that nothing can write the code any more (spec I7, O1). Uses one
/// scratch slot, the same every time (code pages are many: slots are not
/// reused otherwise).
pub(crate) fn vouch(f: u64, s: &mut Slots) -> Result<u64, &'static str> {
    let me = slots::SELF_CAP_TABLE;
    let rx = match VOUCH_SCRATCH.load(Ordering::Relaxed) {
        0 => {
            let rx = s.take();
            VOUCH_SCRATCH.store(rx, Ordering::Relaxed);
            rx
        }
        rx => rx,
    };
    let e = |_| "cannot vouch for code";
    sys::derive(f, me, rx, R | X, 0).map_err(e)?;
    sys::delete(f).map_err(e)?;
    // The trusted copy stays a descendant of the cell's memory, so
    // revoking that still takes it back.
    let r = sys::vouch(slots::CODE_SIGNING, rx, me, f).map_err(e);
    sys::delete(rx).map_err(e)?;
    r.map(|()| f)
}

static VOUCH_SCRATCH: AtomicU64 = AtomicU64::new(0);

/// Capabilities a native cell gets besides its manifest's: the state it
/// moves in with, and the placement board (for the policy cell).
/// The system's fonts (`rt::fonts`), in pages of init's own image so
/// that they can be mapped into cells without a copy.
#[repr(C, align(4096))]
struct FontPages([u8; rt::fonts::PAGES * 4096]);
static FONTS: FontPages = FontPages(*include_bytes!(concat!(env!("OUT_DIR"), "/system-fonts.bin")));

/// Where init's code and read-only data start, and their frame
/// capabilities (`init_slots::IMAGE_FRAMES`): set once by `run`.
static IMAGE: AtomicU64 = AtomicU64::new(0);
static IMAGE_PAGES: AtomicU64 = AtomicU64::new(0);

/// Maps the system's fonts read-only at `rt::fonts::BASE` in `space`
/// (`fonts=yes`): the frames of init's image that hold them, through
/// read-only copies in slots of the cell's range.
fn map_fonts(space: u64, s: &mut Slots) -> Result<(), &'static str> {
    let e = |_| "out of slots for the fonts";
    let first = ((&raw const FONTS) as u64 - IMAGE.load(Ordering::Relaxed)) / PAGE;
    if first + rt::fonts::PAGES as u64 > IMAGE_PAGES.load(Ordering::Relaxed) {
        return Err("the fonts are not in init's read-only image");
    }
    for i in 0..rt::fonts::PAGES as u64 {
        let copy = s.take();
        // A restart reuses the cell's slots; this copy outlives the cell's
        // memory, so drop the last one first.
        let _ = sys::delete(copy);
        sys::derive(slots::IMAGE_FRAMES + first + i, slots::SELF_CAP_TABLE, copy, R, 0).map_err(e)?;
        sys::map(space, copy, rt::fonts::BASE + i * PAGE, perm::READ).map_err(e)?;
    }
    Ok(())
}

#[derive(Clone, Copy, Default)]
struct Links {
    migrate: u64,
    board: u64,
    note: u64,
}

/// Loads and starts one cell, carving everything it gets from `mem` so
/// that revoking `mem` takes all of it back. Its service endpoint (made by
/// `register_service`) is the exception: it outlives restarts, so clients
/// keep their capabilities.
#[allow(clippy::too_many_arguments)]
fn start(
    image: &'static [u8],
    id: u64,
    mem: u64,
    fault_ep: u64,
    services: &[Option<Service>],
    links: Links,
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
    sys::retype(mem, kind::CAP_TABLE, table_pages(&m), me, table).map_err(e)?;
    sys::retype(mem, kind::ADDRESS_SPACE, space_pages(&m), me, space).map_err(e)?;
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
        if i == STACK_PAGES - 1 {
            // The top page holds the cell's request note: the supervisor
            // reads it when the cell crashes (quarantine across clients).
            let view = s.take();
            sys::derive(f, me, view, R, 0).map_err(e)?;
            sys::map(slots::SELF_SPACE, view, NOTE_VIEW + id * PAGE, perm::READ).map_err(e)?;
        }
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
    if m.fonts {
        map_fonts(space, s)?;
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
    if m.memory > 0 {
        sys::retype(mem, kind::MEMORY, m.memory, table, abi::OWN_MEMORY).map_err(e)?;
        sys::derive(table, table, abi::OWN_TABLE, R | W, 0).map_err(e)?;
    }

    let confined = grant(&m, 0, id, table, mem, space, fault_ep, services, s)?;
    if links.migrate != 0 {
        sys::derive(links.migrate, table, abi::MIGRATE_IN, R | W, 0).map_err(e)?;
    }
    if m.placement {
        if links.board == 0 {
            return Err("no placement board");
        }
        sys::derive(links.board, table, abi::PLACEMENT_BOARD, R, 0).map_err(e)?;
        sys::derive(links.note, table, abi::PLACEMENT_NOTE, R, 0).map_err(e)?;
    }

    // Faults go to the supervisor, or to the cell's pager. The pager
    // gets them badged with the cell's id, like its requests.
    let fault = s.take();
    let fault_to = match m.pager {
        Some(name) => services.iter().flatten().find(|x| x.name == name).ok_or("its pager is missing")?.endpoint,
        None => fault_ep,
    };
    sys::derive(fault_to, me, fault, W, id).map_err(e)?;
    // The launcher (the compositor) runs above every other cell: on one
    // processor an app cannot run, crash and have its memory revoked while
    // the compositor is in the middle of reading its window (it checks
    // that a window's frames still exist before each read).
    let prio = if m.launcher { CELL_PRIORITY + 1 } else { CELL_PRIORITY };
    let prio = if m.fpu { prio | rt::abi::THREAD_FPU } else { prio };
    sys::thread_configure(thread, space, table, fault, prio).map_err(|_| "thread configure")?;
    sys::set_ipc_buffer(thread, ipc_buffer).map_err(e)?;
    // Below the request note, which the thread's stack never reaches.
    sys::thread_start(thread, elf.entry, abi::REQUEST_NOTE - 8, 0).map_err(|_| "thread start")?;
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
        // The outbox is offered on the address-space rung only: the
        // sandbox host would have to map it into the cell's memory.
        if svc.outbox != 0 && base == 0 {
            sys::derive(svc.outbox, table, abi::OUTBOX, R | W, 0).map_err(e)?;
        }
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
    let mut bdf = None;
    if let Some((ven, dev, nth)) = m.pci {
        if base != 0 {
            return Err("PCI devices are not offered on the sandbox rung yet");
        }
        let d = pci_device(ven, dev, nth)?;
        confined = Some(grant_device(&d, mem, space, table, s)?);
        bdf = Some(d.bdf);
    }
    if let Some((first, count)) = m.ports {
        sys::ports_split(slots::IO_PORTS, first, count, table, base + abi::PORTS).map_err(|_| "ports refused")?;
    }
    if let Some(line) = m.irq {
        if line == IRQ_MSI {
            let bdf = bdf.ok_or("irq=msi needs a PCI device")?;
            sys::irq_create_msi(slots::INTERRUPT_CONTROL, table, base + abi::IRQ).map_err(|_| "no MSI vector free")?;
            enable_msix(bdf)?;
        } else {
            sys::irq_create(slots::INTERRUPT_CONTROL, line, true, table, base + abi::IRQ)
                .map_err(|_| "interrupt refused")?;
        }
        let n = s.take();
        sys::retype(mem, kind::NOTIFICATION, 1, me, n).map_err(e)?;
        sys::derive(n, table, base + abi::IRQ_NOTE, R | W, 0).map_err(e)?;
    }
    if m.notify && m.irq.is_none() {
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
    m: &Manifest<'static>,
    services: &mut [Option<Service>],
    s: &mut Slots,
) -> Result<(), &'static str> {
    let Some(name) = m.provides else { return Ok(()) };
    let ep = s.take();
    sys::retype(slots::MEMORY, kind::ENDPOINT, 1, slots::SELF_CAP_TABLE, ep).map_err(|_| "out of memory")?;
    let mut outbox = 0;
    if m.outbox {
        outbox = s.take();
        sys::retype(slots::MEMORY, kind::FRAME, 1, slots::SELF_CAP_TABLE, outbox).map_err(|_| "out of memory")?;
    }
    let free = services.iter_mut().find(|x| x.is_none()).ok_or("too many services")?;
    *free = Some(Service { name, endpoint: ep, outbox });
    Ok(())
}

/// Where the supervisor maps checkpointed cells' pages and shadows.
pub(crate) const CHECKPOINT_BASE: u64 = 0x1_0000_0000;
pub(crate) const CHECKPOINT_WINDOW: u64 = 0x100_0000;

/// Pages of memory cell `image`'s objects are carved from: exactly what
/// `start` retypes from it (Phase 10; it was a fixed 768 KiB, of which
/// cells used about a third).
fn cell_pages(image: &'static [u8], m: &Manifest) -> Result<u64, &'static str> {
    let elf = Elf::parse(image).map_err(|_| "not a valid ELF executable")?;
    let (mut code, mut data) = (0, 0);
    for seg in elf.load_segments() {
        let n = page_range(seg.vaddr, seg.vaddr + seg.mem_size).count() as u64;
        if seg.writable() { data += n } else { code += n }
    }
    Ok(supervisor_core::cell_pages(m, code, data))
}
/// Restarts after which a cell is left stopped.
const MAX_RESTARTS: u32 = 1000;
/// Pages of memory the sandbox host and its IR cells are carved from.
const SANDBOX_PAGES: u64 = 2048;
/// Checkpoints: a cell's address-space placement at its index, its
/// sandbox placement at `IR_CKPT` + its index.
const IR_CKPT: usize = MAX_CELLS;
const MAX_CELLS: usize = rt::placement::MAX_CELLS;

/// Where the supervisor sees the placement board, and the mover thread's
/// IPC buffer and stack.
const BOARD_VIEW: u64 = 0x6000_0000;
const MOVER_IPC: u64 = 0x6001_0000;
const MOVER_STACK: u64 = 0x6002_0000;
const MOVER_STACK_PAGES: u64 = 4;

/// Checkpoints live outside the stack (init's is 64 KiB).
static mut CKPTS: [Checkpoint; 2 * IR_CKPT] = [const { Checkpoint::new() }; 2 * IR_CKPT];

fn board() -> &'static mut Board {
    // SAFETY: `run` maps the board frame read-write at BOARD_VIEW for good;
    // only the supervisor's own thread uses this reference.
    unsafe { &mut *(BOARD_VIEW as *mut Board) }
}

struct Cell {
    name: &'static str,
    image: &'static [u8],
    /// Its service endpoint (unbadged), if it provides one.
    endpoint: u64,
    /// Its memory for the address-space rung: 0 until it first runs there.
    mem: u64,
    /// The slots `start` used, reused on every restart.
    first_slot: u64,
    end_slot: u64,
    restarts: u32,
    /// TSC when the cell last crashed, until it reports ready again.
    crashed_at: u64,
    thread: u64,
    /// The rung it runs on now.
    rung: u64,
    /// Its instance in the sandbox, if it has one (it may be dormant).
    k: Option<usize>,
    /// It is the placement policy.
    policy: bool,
    /// `start=demand` and `launcher=yes` (see `Manifest`).
    demand: bool,
    launcher: bool,
    /// `app=yes` and `sysinfo=yes`; it drives a device.
    app: bool,
    sysinfo: bool,
    driver: bool,
    documents: bool,
    /// `assistive=yes`: a screen reader (`CELLINFO` tells the
    /// accessibility service).
    assistive: bool,
    /// `title=`: the launcher's name for an app.
    title: Option<&'static str>,
    syssettings: bool,
    serves_apps: bool,
    /// The frame its state moves in (0 before its first move), and the
    /// slot of the copy sent to it.
    migrate: u64,
    migrate_copy: u64,
    /// `heap=` and `grow=` pages, and how many heap pages it has now
    /// (more than `heap` once `GROW` lent it frames from the pool).
    heap: u64,
    grow: u64,
    heap_now: u64,
    /// `arena=` pages, and how many it has now (all lent by `GROW`).
    arena: u64,
    arena_now: u64,
}

/// A frame of the grow pool (see [`Supervisor::grow`]): its slot in
/// init's table and the cell it is lent to (its index + 1, 0 when free).
#[derive(Clone, Copy)]
struct Lent {
    slot: u64,
    owner: usize,
}

/// Most frames the grow pool holds (64 MiB), lent or free: window
/// surfaces (`grow=`) and the arenas of `std` apps (`arena=`).
const POOL_MAX: usize = 16384;

/// The sandbox host.
struct Host {
    image: &'static [u8],
    mem: u64,
    first_slot: u64,
    end_slot: u64,
    restarts: u32,
    crashed_at: u64,
    /// Its entry and each IR cell's thread.
    started: crate::sandbox::Started,
    /// Recovery bookkeeping of each IR cell in it.
    members: [Member; sb::MAX_INSTANCES as usize],
}

/// Recovery bookkeeping of one IR cell in the sandbox.
#[derive(Clone, Copy, Default)]
struct Member {
    /// Its finished-request count when it was last recovered from a
    /// fault in the host's own code, until the next.
    fault_finished: Option<u64>,
    restarts: u32,
    /// TSC when it last crashed, until it reports ready again.
    crashed_at: u64,
}

/// A move in progress: the cell, where to, and when it started.
#[derive(Clone, Copy)]
struct Move {
    index: usize,
    to: u64,
    t0: u64,
}

struct Supervisor {
    cells: [Option<Cell>; MAX_CELLS],
    host: Option<Host>,
    /// The host's index in `CELLS` (faults of IR cells' threads carry it).
    host_index: usize,
    /// The IR cells with an instance in the sandbox, running or dormant.
    members: crate::sandbox::Members,
    services: [Option<Service>; MAX_CELLS],
    ckpts: &'static mut [Checkpoint; 2 * IR_CKPT],
    fault_ep: u64,
    links: Links,
    /// The mover thread's notification (0: no mover, placement is fixed).
    mover: u64,
    /// No moves before this time stamp: input is in progress (Phase 10).
    quiet_until: u64,
    /// A move was deferred since the last input report (printed once).
    deferred: bool,
    moving: Option<Move>,
    s: Slots,
    tsc_khz: u64,
    /// The thread that moves native-code cache entries to and from the
    /// file system, and the buffer it has while it works.
    disk: Option<crate::diskcache::DiskCache>,
    disk_buf: alloc::vec::Vec<u8>,
    disk_started: u64,
    /// The cache load timed out: the thread's report comes late, if ever.
    disk_late: bool,
    /// The sandbox host waits for the cache to load: its cells.
    pending_host: Option<[bool; sb::MAX_INSTANCES as usize]>,
    /// Frames lent to cells that grew their heap, and frames given back.
    pool: alloc::vec::Vec<Lent>,
    /// Each cell's crash history and quarantine list (whatever its rung).
    suspects: [Suspects; MAX_CELLS],
}

/// Work for the mover thread: the endpoint and the frame to send.
static MOVE_EP: AtomicU64 = AtomicU64::new(0);
static MOVE_FRAME: AtomicU64 = AtomicU64::new(0);

/// The mover: a second thread in init that delivers `MIGRATE` to a cell's
/// endpoint. The supervisor cannot send it itself: the send waits until
/// the cell takes it, and the cell may first need the supervisor (a
/// checkpoint, a fault), which would deadlock.
extern "sysv64" fn mover(note: u64) -> ! {
    loop {
        if sys::wait(note).is_err() {
            sys::yield_now();
            continue;
        }
        let (ep, frame) = (MOVE_EP.load(Ordering::Acquire), MOVE_FRAME.load(Ordering::Acquire));
        // SAFETY: this thread's own IPC buffer, mapped by `spawn_mover`
        // and used by no other thread.
        let b = unsafe { &mut *(MOVER_IPC as *mut rt::abi::IpcBuffer) };
        b.send_caps[0] = frame;
        let info = rt::abi::info(placement::MIGRATE, 0, 1);
        let _ = sys::raw(rt::abi::sys::SEND, [ep, info, 0, 0, 0, 0]);
    }
}

/// What native cell `i` was serving when it crashed, from its request
/// note: the request's hash (0 between requests), the requests it had
/// finished, and the operation. `None` if the note is not there (the
/// cell never reached its server loop).
fn request_note(i: usize) -> Option<(u64, u64, u64)> {
    let at = NOTE_VIEW + (i as u64 + 1) * PAGE + (abi::REQUEST_NOTE - (STACK_TOP - PAGE));
    // SAFETY: `start` mapped the top page of the cell's stack read-only at
    // this view; the cell is stopped (it faulted), so the words are stable.
    let n = unsafe { (at as *const [u64; 4]).read_volatile() };
    (n[0] == abi::NOTE_MAGIC).then_some((n[1], n[2], n[3]))
}

fn refusal(code: u64) -> &'static str {
    match code {
        placement::refused::NOT_FIRST_PARTY => "it is not first-party code, so it stays behind a hardware boundary",
        placement::refused::SECRETS => "it holds secrets, so it never shares an address space",
        placement::refused::NO_IR => "it has no IR build, no endpoint, or owns hardware that cannot be handed over",
        placement::refused::BUSY => "already there, or another move is in progress",
        placement::refused::DEFERRED => "the user is interacting; deferred",
        _ => "invalid request",
    }
}

pub fn run(s: &mut Slots, boot: &crate::Boot) -> ! {
    IMAGE.store(boot.code_base, Ordering::Relaxed);
    IMAGE_PAGES.store(boot.text_pages + boot.ro_pages, Ordering::Relaxed);
    pci_report();
    let me = slots::SELF_CAP_TABLE;
    let fault_ep = s.take();
    sys::retype(slots::MEMORY, kind::ENDPOINT, 1, me, fault_ep).expect("fault endpoint");
    // Outside every cell's range of slots, which restarts reuse.
    VOUCH_SCRATCH.store(s.take(), Ordering::Relaxed);
    // The board, and the notification the policy waits on.
    let (board_frame, note) = (s.take(), s.take());
    sys::retype(slots::MEMORY, kind::FRAME, 1, me, board_frame).expect("placement board");
    sys::map(slots::SELF_SPACE, board_frame, BOARD_VIEW, perm::READ | perm::WRITE).expect("placement board");
    sys::retype(slots::MEMORY, kind::NOTIFICATION, 1, me, note).expect("placement notification");
    let mut sup = Supervisor {
        cells: Default::default(),
        host: None,
        host_index: CELLS.iter().position(|(name, _)| *name == "sandbox").expect("sandbox host"),
        members: Default::default(),
        services: Default::default(),
        // SAFETY: the only reference to CKPTS: `run` never returns and is
        // called once.
        ckpts: unsafe { (&raw mut CKPTS).as_mut() }.expect("checkpoints"),
        fault_ep,
        links: Links { migrate: 0, board: board_frame, note },
        mover: 0,
        quiet_until: 0,
        deferred: false,
        moving: None,
        s: Slots(s.0),
        tsc_khz: sys::tsc_khz().max(1),
        disk: None,
        disk_buf: alloc::vec::Vec::new(),
        disk_started: 0,
        disk_late: false,
        pending_host: None,
        pool: alloc::vec::Vec::new(),
        suspects: [Suspects::new(); MAX_CELLS],
    };
    sup.boot();
    sup.serve()
}

impl Supervisor {
    fn boot(&mut self) {
        let fixed = !dynamic();
        // The board: every cell, with what placement goes by.
        let mut manifests: [Option<Manifest<'static>>; MAX_CELLS] = Default::default();
        for (i, (name, image)) in CELLS.iter().enumerate() {
            if image.is_empty() || i == self.host_index || (fixed && *name == "placement") {
                continue;
            }
            let m = match native_manifest(image).and_then(parse) {
                Ok(m) => m,
                Err(why) => {
                    println!("supervisor: cell {name} not started: {why}");
                    continue;
                }
            };
            let e = &mut board().cells[i];
            let n = name.len().min(e.name.len());
            e.name[..n].copy_from_slice(&name.as_bytes()[..n]);
            e.trust = trust_of(name);
            e.secrets = u64::from(m.secrets);
            // Movable to the sandbox: an IR build, an endpoint to be asked
            // on, and no hardware. A device's interrupt, ports or PCI
            // function belong to one placement at a time and cannot be
            // handed over yet, so a driver stays on the rung it starts on.
            let hardware = m.pci.is_some() || m.irq.is_some() || m.ports.is_some();
            e.has_ir = u64::from(ir_image(name).is_some() && !hardware && m.provides.is_some());
            e.rung = rung::ADDRESS_SPACE;
            manifests[i] = Some(m);
        }
        // Which cells get an instance in the sandbox, and which start there.
        let mut active = [false; sb::MAX_INSTANCES as usize];
        for (i, (name, _)) in CELLS.iter().enumerate() {
            let e = board().cells[i];
            let wanted = listed(SANDBOX, name);
            let ir = ir_image(name);
            // Dormant instances only for cells that can move in later;
            // one for a driver would claim its interrupt and ports twice.
            if manifests[i].is_none() || ir.is_none() || !(wanted || (!fixed && e.has_ir != 0)) {
                continue;
            }
            // An IR cell that provides no service can still start there;
            // it just cannot move (it has no endpoint to be asked on).
            let e = Entry { has_ir: 1, ..e };
            if let Err(why) = placement::allowed(&e, rung::SANDBOX) {
                if wanted {
                    println!("supervisor: refused to place {name} in the sandbox: {}", refusal(why));
                }
                continue;
            }
            let m = &mut self.members;
            if let (Some(image), true) = (ir, m.len < m.items.len()) {
                m.items[m.len] = crate::sandbox::Member { name, image, id: i as u64 + 1, fused_into: None };
                active[m.len] = wanted;
                m.len += 1;
            }
        }
        self.fuse(&manifests, &active);
        if self.members.len > 0
            && let Err(why) = crate::heap::init(&mut self.s)
        {
            println!("supervisor: no heap for the IR compiler: {why}");
        }
        if self.members.len > 0 {
            crate::codecache::init(&mut self.s);
        }
        // Every service endpoint first, so that start order does not matter.
        for i in 0..MAX_CELLS {
            let Some(m) = &manifests[i] else { continue };
            if let Err(why) = register_service(m, &mut self.services, &mut self.s) {
                println!("supervisor: cell {} not started: {why}", CELLS[i].0);
                manifests[i] = None;
            }
        }
        let mut in_sandbox = [false; MAX_CELLS];
        // With a TPM-backed key, cache entries on disk can be trusted once
        // checked, so the host waits until the file system (started
        // below, on its own rung) has handed them over. `fs` must not be
        // one of the host's cells, nor anything under it.
        let fs_native = CELLS.iter().position(|c| c.0 == "fs").is_some_and(|i| {
            manifests[i].is_some() && !self.members.get().iter().zip(&active).any(|(m, &a)| a && m.id as usize == i + 1)
        });
        let host_wanted = self.members.len > 0 && !CELLS[self.host_index].1.is_empty();
        if host_wanted && fs_native && crate::codecache::persistent(&mut self.s) {
            for (k, m) in self.members.get().iter().enumerate() {
                in_sandbox[m.id as usize - 1] = active[k];
            }
            self.pending_host = Some(active);
        } else if host_wanted {
            match self.start_host(&active) {
                Ok(()) => {
                    for (k, m) in self.members.get().iter().enumerate() {
                        if active[k] {
                            println!("supervisor: started cell {} (badge {}) in the sandbox", m.name, m.id);
                            in_sandbox[m.id as usize - 1] = true;
                        }
                    }
                }
                Err(why) => {
                    println!("supervisor: sandbox not started ({why}); its cells run in their own address spaces");
                    self.members.len = 0;
                }
            }
        }
        for (i, m) in manifests.iter().enumerate() {
            let Some(m) = m else { continue };
            let (name, image) = CELLS[i];
            let k = self.members.get().iter().position(|x| x.id as usize == i + 1);
            let endpoint = m.provides.and_then(|p| self.services.iter().flatten().find(|x| x.name == p));
            let cell = Cell {
                name,
                image,
                endpoint: endpoint.map_or(0, |x| x.endpoint),
                mem: 0,
                first_slot: 0,
                end_slot: 0,
                restarts: 0,
                crashed_at: 0,
                thread: 0,
                rung: if in_sandbox[i] { rung::SANDBOX } else { rung::ADDRESS_SPACE },
                k,
                policy: m.placement,
                demand: m.demand,
                launcher: m.launcher,
                app: m.app,
                sysinfo: m.sysinfo,
                driver: m.pci.is_some() || m.ports.is_some() || m.irq.is_some(),
                documents: m.documents,
                assistive: m.assistive,
                title: m.title,
                syssettings: m.syssettings,
                serves_apps: supervisor_core::serves_apps(m),
                migrate: 0,
                migrate_copy: 0,
                heap: m.heap,
                grow: m.grow,
                heap_now: m.heap,
                arena: m.arena,
                arena_now: 0,
            };
            board().cells[i].rung = cell.rung;
            self.cells[i] = Some(cell);
            if in_sandbox[i] {
                continue;
            }
            if m.demand {
                println!("supervisor: cell {name} (badge {}) starts on demand", i + 1);
                continue;
            }
            if name == "reader" && !cfg!(feature = "test-apps") {
                continue; // the test screen reader runs in test builds only
            }
            match self.start_native(i, 0) {
                Ok(()) => println!("supervisor: started cell {name} (badge {})", i + 1),
                Err(why) => {
                    println!("supervisor: cell {name} not started: {why}");
                    if name == "console" {
                        println!(
                            "supervisor: WARNING: without the console cell the shell can neither print nor read \
                             keys; the system runs but you cannot use it from the serial line"
                        );
                    }
                    self.cells[i] = None;
                    board().cells[i] = Entry::default();
                }
            }
        }
        if !fixed && let Err(why) = self.spawn_mover() {
            println!("supervisor: no mover thread ({why}); cells stay where they are");
        }
        if self.pending_host.is_some() {
            self.load_cache();
        }
        self.changed();
        let native = self.cells.iter().flatten().filter(|c| c.rung == rung::ADDRESS_SPACE && c.thread != 0).count();
        if self.host.is_none() && self.pending_host.is_none() {
            println!("supervisor: {native} cells running, each in its own address space");
            return;
        }
        // "name,name,…" of the cells in the sandbox, without the heap.
        let mut list = [0u8; 96];
        let mut n = 0;
        for c in self.cells.iter().flatten().filter(|c| c.rung == rung::SANDBOX) {
            for b in (if n == 0 { "" } else { "," }).bytes().chain(c.name.bytes()) {
                if n < list.len() {
                    list[n] = b;
                    n += 1;
                }
            }
        }
        let list = core::str::from_utf8(&list[..n]).unwrap_or("?");
        let dormant = self.members.len - self.cells.iter().flatten().filter(|c| c.rung == rung::SANDBOX).count();
        let placement = if fixed { "fixed" } else { "dynamic" };
        match self.members.len - dormant {
            0 => println!(
                "supervisor: {native} cells running in their own address spaces, none in the sandbox; placement is \
                 {placement}"
            ),
            n => println!(
                "supervisor: {native} cells running in their own address spaces, {n} in the sandbox ({list}); \
                 placement is {placement}"
            ),
        }
        if dormant > 0 {
            println!("supervisor: {dormant} more IR cells compiled and dormant in the sandbox, ready to move in");
        }
    }

    /// Forms the fused groups `FLUID_FUSE` asks for, where allowed. A pair
    /// fuses only if both run in the sandbox from the start and stay there
    /// (fused calls bypass the host, so a group cannot be split while it
    /// runs), both are first-party and hold no secrets (they share one
    /// address space and one stack), both keep checkpoints (the group
    /// rolls back as one), and the client is the server's only user (the
    /// server's handler then never runs on two threads).
    fn fuse(&mut self, manifests: &[Option<Manifest<'static>>; MAX_CELLS], active: &[bool]) {
        for pair in FUSE.split(',').filter(|p| !p.is_empty()) {
            let Some((client, server)) = pair.split_once('>') else {
                println!("supervisor: FLUID_FUSE entry {pair:?} is not client>server");
                continue;
            };
            let find = |n: &str| self.members.get().iter().position(|m| m.name == n);
            let why = match (find(client), find(server)) {
                (Some(c), Some(s)) => {
                    let man = |k: usize| manifests[self.members.get()[k].id as usize - 1].as_ref();
                    match (man(c), man(s)) {
                        (Some(mc), Some(ms)) => {
                            let first = |n: &str| trust_of(n) == placement::trust::FIRST_PARTY;
                            supervisor_core::may_fuse(&supervisor_core::FusePair {
                                first_party: (first(client), first(server)),
                                active: (active[c], active[s]),
                                server_fused: self.members.get()[s].fused_into.is_some(),
                                ..supervisor_core::FusePair::new(mc, ms, manifests.iter().flatten())
                            })
                            .map(|()| (c, s))
                        }
                        _ => Err("both must be IR cells placed in the sandbox"),
                    }
                }
                _ => Err("both must be IR cells placed in the sandbox"),
            };
            match why {
                Ok((c, s)) => {
                    self.members.items[s].fused_into = Some(c as u8);
                    println!(
                        "supervisor: fused {server} into {client}: its calls become direct calls, one recovery unit"
                    );
                }
                Err(why) => println!("supervisor: refused to fuse {server} into {client}: {why}"),
            }
        }
    }

    /// Members fused into member `k`.
    fn fused_into(&self, k: usize) -> impl Iterator<Item = usize> + '_ {
        self.members.get().iter().enumerate().filter(move |(_, m)| m.fused_into == Some(k as u8)).map(|(j, _)| j)
    }

    /// Starts (or restarts) the sandbox host with every member, running
    /// those marked `active`.
    /// Starts the cache thread and has it read the cache's files; the
    /// sandbox host starts when it reports (`on_disk`), or now if the
    /// thread cannot start.
    fn load_cache(&mut self) {
        let fs = self.services.iter().flatten().find(|x| x.name == "fs").map(|x| x.endpoint);
        let r = fs.ok_or("no file system").and_then(|ep| crate::diskcache::spawn(ep, self.fault_ep, &mut self.s));
        match r {
            Ok(mut d) => {
                // Room for every entry (each is 150-250 KiB), taken back
                // once they are loaded.
                self.disk_buf = alloc::vec![0; 2 << 20];
                d.start(crate::diskcache::LOAD, &mut self.disk_buf);
                self.disk_started = sys::rdtsc();
                // A file system that never answers must not keep the
                // sandbox from starting.
                d.arm(self.disk_started + crate::diskcache::LOAD_TIMEOUT_MS * self.tsc_khz);
                self.disk = Some(d);
            }
            Err(why) => {
                println!("codecache: no disk cache ({why})");
                self.start_pending_host();
            }
        }
    }

    /// The cache thread's report, or the watchdog's.
    fn on_disk(&mut self, m: &sys::Msg) {
        let Some(d) = self.disk.as_mut() else { return };
        if m.label == crate::diskcache::TIMEOUT {
            if self.pending_host.is_some() && d.busy {
                // The thread still has the buffer and may yet write it:
                // leave it there, and start without the cache. Its late
                // report, if any, is then ignored.
                println!(
                    "codecache: the file system did not answer in {} ms; starting the sandbox without the disk cache",
                    crate::diskcache::LOAD_TIMEOUT_MS
                );
                self.disk_late = true;
                self.start_pending_host();
            }
            return;
        }
        d.busy = false;
        d.disarm();
        let buf = core::mem::take(&mut self.disk_buf);
        let (bytes, files) = (m.words[0] as usize, m.words[1]);
        if m.label == crate::diskcache::LOAD && core::mem::take(&mut self.disk_late) {
            println!("codecache: the file system answered after the timeout; its {files} files were not used");
            drop(buf);
            self.store_cache();
        } else if m.label == crate::diskcache::LOAD {
            let n = crate::codecache::load(&buf[..bytes.min(buf.len())], &mut self.s);
            let ms = (sys::rdtsc() - self.disk_started) / self.tsc_khz;
            println!(
                "codecache: read {files} files ({} KiB) from the file system in {ms} ms; {n} entries to check before use",
                bytes / 1024
            );
            drop(buf);
            self.start_pending_host();
        } else {
            println!("codecache: stored {files} {} in the file system", if files == 1 { "entry" } else { "entries" });
        }
    }

    /// Hands the cache thread the entries the file system lacks.
    fn store_cache(&mut self) {
        let Some(d) = self.disk.as_mut().filter(|d| !d.busy) else { return };
        let records = crate::codecache::unstored(&mut self.s);
        if !records.is_empty() {
            self.disk_buf = records;
            d.start(crate::diskcache::STORE, &mut self.disk_buf);
        }
    }

    /// Starts the host that waited for the cache; if it cannot start, its
    /// cells start on their own rung instead.
    fn start_pending_host(&mut self) {
        let Some(active) = self.pending_host.take() else { return };
        match self.start_host(&active) {
            Ok(()) => {
                for (k, m) in self.members.get().iter().enumerate() {
                    if active[k] {
                        println!("supervisor: started cell {} (badge {}) in the sandbox", m.name, m.id);
                    }
                }
                self.store_cache();
            }
            Err(why) => {
                println!("supervisor: sandbox not started ({why}); its cells run in their own address spaces");
                let ids: alloc::vec::Vec<usize> = self
                    .members
                    .get()
                    .iter()
                    .zip(&active)
                    .filter(|(_, a)| **a)
                    .map(|(m, _)| m.id as usize - 1)
                    .collect();
                self.members.len = 0;
                for i in ids {
                    if let Some(c) = self.cells[i].as_mut() {
                        c.rung = rung::ADDRESS_SPACE;
                        c.k = None;
                        board().cells[i].rung = rung::ADDRESS_SPACE;
                        if let Err(why) = self.start_native(i, 0) {
                            println!("supervisor: cell {} not started: {why}", CELLS[i].0);
                        }
                    }
                }
                self.changed();
            }
        }
    }

    fn start_host(&mut self, active: &[bool]) -> Result<(), &'static str> {
        let id = self.host_index as u64 + 1;
        let (image, mem, first_slot) = match &self.host {
            Some(h) => (h.image, h.mem, h.first_slot),
            None => {
                let mem = self.s.take();
                sys::retype(slots::MEMORY, kind::MEMORY, SANDBOX_PAGES, slots::SELF_CAP_TABLE, mem)
                    .map_err(|_| "out of memory")?;
                (CELLS[self.host_index].1, mem, self.s.0)
            }
        };
        let fresh = self.host.is_none();
        let mut restart_slots = Slots(first_slot);
        let s = if fresh { &mut self.s } else { &mut restart_slots };
        let ckpts = &mut self.ckpts[IR_CKPT..];
        let t0 = sys::rdtsc();
        let r =
            crate::sandbox::start(image, self.members.get(), active, id, mem, self.fault_ep, &self.services, s, ckpts);
        if r.is_ok() {
            let ms = (sys::rdtsc() - t0) / self.tsc_khz.max(1);
            println!(
                "supervisor: sandbox host and its cells set up in {ms} ms (including compiling or loading code); \
                 init's heap high-water mark {} KiB",
                crate::heap::mapped() / 1024
            );
        }
        let end_slot = s.0;
        let started = r?;
        match &mut self.host {
            Some(h) => h.started = started,
            None => {
                self.host = Some(Host {
                    image,
                    mem,
                    first_slot,
                    end_slot,
                    restarts: 0,
                    crashed_at: 0,
                    started,
                    members: Default::default(),
                })
            }
        }
        Ok(())
    }

    /// Starts cell `i` on the address-space rung, with the state in
    /// `migrate` if it moves there. Its memory and slots are taken the
    /// first time and reused after.
    fn start_native(&mut self, i: usize, migrate: u64) -> Result<(), &'static str> {
        let links = Links { migrate, ..self.links };
        let Some(cell) = self.cells[i].as_mut() else { return Err("no such cell") };
        let id = i as u64 + 1;
        let r = if cell.mem == 0 {
            let mem = self.s.take();
            let m = native_manifest(cell.image).and_then(parse)?;
            let pages = cell_pages(cell.image, &m)?;
            sys::retype(slots::MEMORY, kind::MEMORY, pages, slots::SELF_CAP_TABLE, mem).map_err(|_| "out of memory")?;
            cell.mem = mem;
            cell.first_slot = self.s.0;
            let r = start(cell.image, id, mem, self.fault_ep, &self.services, links, &mut self.s, &mut self.ckpts[i]);
            cell.end_slot = self.s.0;
            r
        } else {
            let mut s = Slots(cell.first_slot);
            start(cell.image, id, cell.mem, self.fault_ep, &self.services, links, &mut s, &mut self.ckpts[i])
        };
        cell.thread = r?.1;
        Ok(())
    }

    /// Throws away cell `i`'s address-space placement: revoking its memory
    /// destroys its thread, which fails the request it was serving.
    fn stop_native(&mut self, i: usize) {
        let Some(cell) = self.cells[i].as_mut() else { return };
        // Take back the frames it grew into first: revoking a frame
        // destroys every copy of it, the ones it handed on included (the
        // compositor's view of its window), and unmapping it here leaves
        // it free to lend again.
        for lent in self.pool.iter_mut().filter(|l| l.owner == i + 1) {
            let _ = sys::revoke(lent.slot);
            let _ = sys::unmap(lent.slot);
            lent.owner = 0;
        }
        cell.heap_now = cell.heap;
        cell.arena_now = 0;
        let _ = sys::revoke(cell.mem);
        for slot in cell.first_slot..cell.end_slot {
            let _ = sys::delete(slot); // device frames and the fault badge copy
        }
        cell.thread = 0;
        self.ckpts[i].clear();
    }

    /// `GROW`: lends cell `i` frames until its heap has `pages` pages, up
    /// to its manifest's `grow=`. They come from a pool that init carves
    /// lazily and reuses: a substrate memory is a watermark, so frames
    /// given back cannot return to it, but they can be lent again (zeroed
    /// first, so nothing leaks from one cell to the next). The cell keeps
    /// them until it stops; a heap never shrinks while it runs. With
    /// `arena` the same goes for the cell's arena (`arena=`), whose
    /// frames are only mapped, not handed to the cell.
    fn grow(&mut self, i: usize, pages: u64, arena: bool) -> Result<(), &'static str> {
        let me = slots::SELF_CAP_TABLE;
        let e = |_| "out of memory or slots";
        let Some(cell) = self.cells[i].as_mut() else { return Err("no such cell") };
        if pages > if arena { cell.arena } else { cell.grow } {
            return Err("more than its grow= or arena= pages");
        }
        let (table, space) = (cell.first_slot, cell.first_slot + 1);
        while if arena { cell.arena_now } else { cell.heap_now } < pages {
            let k = match self.pool.iter().position(|l| l.owner == 0) {
                Some(k) => {
                    let f = self.pool[k].slot;
                    sys::map(slots::SELF_SPACE, f, SCRATCH, perm::READ | perm::WRITE).map_err(e)?;
                    // SAFETY: the frame is mapped read-write at SCRATCH,
                    // and nothing else maps it (it is free).
                    unsafe { core::ptr::write_bytes(SCRATCH as *mut u8, 0, PAGE as usize) };
                    sys::unmap(f).map_err(e)?;
                    k
                }
                None if self.pool.len() < POOL_MAX => {
                    let f = self.s.take();
                    sys::retype(slots::MEMORY, kind::FRAME, 1, me, f).map_err(e)?;
                    self.pool.push(Lent { slot: f, owner: 0 });
                    self.pool.len() - 1
                }
                None => return Err("the grow pool is empty"),
            };
            let f = self.pool[k].slot;
            if arena {
                sys::map(space, f, abi::ARENA_BASE + cell.arena_now * PAGE, perm::READ | perm::WRITE).map_err(e)?;
                cell.arena_now += 1;
            } else {
                let page = cell.heap_now;
                sys::map(space, f, abi::heap(page), perm::READ | perm::WRITE).map_err(e)?;
                if let Err(x) = sys::derive(f, table, abi::HEAP_FRAMES + page, R | W, 0) {
                    let _ = sys::unmap(f);
                    return Err(e(x));
                }
                cell.heap_now += 1;
            }
            self.pool[k].owner = i + 1;
        }
        Ok(())
    }

    fn spawn_mover(&mut self) -> Result<(), &'static str> {
        let me = slots::SELF_CAP_TABLE;
        let e = |_| "out of memory or slots";
        let (thread, ipc_buffer, note) = (self.s.take(), self.s.take(), self.s.take());
        sys::retype(slots::MEMORY, kind::THREAD, 1, me, thread).map_err(e)?;
        sys::retype(slots::MEMORY, kind::NOTIFICATION, 1, me, note).map_err(e)?;
        sys::retype(slots::MEMORY, kind::FRAME, 1, me, ipc_buffer).map_err(e)?;
        sys::map(slots::SELF_SPACE, ipc_buffer, MOVER_IPC, perm::READ | perm::WRITE).map_err(e)?;
        for i in 0..MOVER_STACK_PAGES {
            let f = self.s.take();
            sys::retype(slots::MEMORY, kind::FRAME, 1, me, f).map_err(e)?;
            sys::map(slots::SELF_SPACE, f, MOVER_STACK + i * PAGE, perm::READ | perm::WRITE).map_err(e)?;
        }
        sys::thread_configure(thread, slots::SELF_SPACE, me, 0, CELL_PRIORITY).map_err(e)?;
        sys::set_ipc_buffer(thread, ipc_buffer).map_err(e)?;
        let top = MOVER_STACK + MOVER_STACK_PAGES * PAGE - 8;
        sys::thread_start(thread, mover as *const () as u64, top, note).map_err(e)?;
        self.mover = note;
        Ok(())
    }

    /// Starts a `start=demand` cell named by up to 8 bytes in `word`
    /// (little-endian, NUL-padded). 0: started; 1: already running;
    /// 2: no such cell, or it cannot start.
    fn launch(&mut self, word: u64) -> u64 {
        let bytes = word.to_le_bytes();
        let n = bytes.iter().position(|&b| b == 0).unwrap_or(8);
        let Ok(want) = core::str::from_utf8(&bytes[..n]) else { return 2 };
        let Some(i) = CELLS.iter().position(|c| c.0 == want && offered(c.0)) else { return 2 };
        match self.cells[i].as_ref() {
            Some(c) if c.demand && c.thread == 0 => {}
            Some(c) if c.demand => return 1,
            _ => return 2,
        }
        let t0 = sys::rdtsc();
        match self.start_native(i, 0) {
            Ok(()) => {
                let us = (sys::rdtsc() - t0) * 1000 / self.tsc_khz.max(1);
                println!("supervisor: started cell {want} (badge {}) on demand in {us} us", i + 1);
                0
            }
            Err(why) => {
                println!("supervisor: cell {want} could not start: {why} ({} of init's slots taken)", self.s.0);
                2
            }
        }
    }

    /// What cell `badge` is (`CELLINFO`): its kind, or part of its name.
    fn cellinfo(&self, badge: u64, part: u64) -> u64 {
        let i = (badge as usize).wrapping_sub(1);
        let Some(c) = self.cells.get(i).and_then(|c| c.as_ref()) else { return abi::REFUSED };
        let name = c.name.as_bytes();
        let word = |at: usize| {
            let mut b = [0u8; 8];
            for (k, x) in b.iter_mut().enumerate() {
                *x = name.get(at + k).copied().unwrap_or(0);
            }
            u64::from_le_bytes(b)
        };
        match part {
            0 => {
                use abi::cellinfo::*;
                let running = c.thread != 0 || c.rung == rung::SANDBOX;
                (if c.app { APP } else { 0 })
                    | (if c.driver { DRIVER } else { 0 })
                    | (if running { RUNNING } else { 0 })
                    | (if c.documents { DOCUMENTS } else { 0 })
                    | (if c.assistive { ASSISTIVE } else { 0 })
                    | (if c.syssettings { SYSSETTINGS } else { 0 })
                    | (if c.launcher { LAUNCHER } else { 0 })
            }
            1 => word(0),
            2 => word(8),
            _ => abi::REFUSED,
        }
    }

    /// The `k`th app the launcher may offer (`APPS`), from the manifests
    /// of the `app=yes`, `start=demand` cells: `part` 0 is its name (8
    /// bytes, which `LAUNCH` takes), 1 and 2 bytes 0..8 and 8..16 of its
    /// title (`title=`, or 0 for none).
    fn app_name(&self, k: usize, part: u64) -> u64 {
        let apps = self.cells.iter().flatten().filter(|c| c.app && c.demand && offered(c.name) && c.name.len() <= 8);
        let Some(c) = apps.into_iter().nth(k) else { return abi::REFUSED };
        let word = |s: &[u8], at: usize| {
            let mut b = [0u8; 8];
            for (i, x) in b.iter_mut().enumerate() {
                *x = s.get(at + i).copied().unwrap_or(0);
            }
            u64::from_le_bytes(b)
        };
        let title = c.title.unwrap_or("").as_bytes();
        match part {
            0 => word(c.name.as_bytes(), 0),
            1 => word(title, 0),
            2 => word(title, 8),
            _ => abi::REFUSED,
        }
    }

    /// Memory use, for the system monitor: `what` 0 is RAM in use (bytes
    /// allocated by the substrate, less what init holds but has not handed
    /// out), 1 total RAM, 2 cells running, 3 the part of 0 that init
    /// handed out (cells, their tables and copies; the rest is the
    /// substrate, its tables and init's own image).
    fn meminfo(&self, what: u64) -> u64 {
        let Ok((size, used, total, free)) = sys::memory_usage(slots::MEMORY) else { return 0 };
        match what {
            0 => (total - free) * PAGE - (size - used),
            1 => total * PAGE,
            2 => self.cells.iter().flatten().filter(|c| c.thread != 0 || c.rung == rung::SANDBOX).count() as u64,
            3 => used,
            4 => {
                self.memory_report(used);
                0
            }
            _ => 0,
        }
    }

    /// Prints where init's memory went, cell by cell (`MEMINFO` 4).
    fn memory_report(&self, used: u64) {
        let kib = |m: u64| sys::memory_usage(m).map_or((0, 0), |(size, used, _, _)| (size >> 10, used >> 10));
        let mut cells = 0;
        for c in self.cells.iter().flatten().filter(|c| c.mem != 0) {
            let (size, u) = kib(c.mem);
            cells += size;
            println!("supervisor: memory: {} {u} of {size} KiB", c.name);
        }
        if let Some(h) = &self.host {
            let (size, u) = kib(h.mem);
            cells += size;
            println!("supervisor: memory: sandbox host and its IR cells {u} of {size} KiB");
        }
        println!(
            "supervisor: memory: {} KiB handed out by init, {cells} KiB of it in cells' blocks, {} KiB in init's heap",
            used >> 10,
            crate::heap::mapped() >> 10
        );
    }

    /// The board changed: tell the policy.
    fn changed(&mut self) {
        board().version += 1;
        let _ = sys::signal(self.links.note);
    }

    fn serve(mut self) -> ! {
        let mut reply: Option<u64> = None;
        loop {
            let next = match reply.take() {
                Some(v) => ipc::reply_recv(self.fault_ep, 0, &[v], &[]),
                None => ipc::recv(self.fault_ep, &[]),
            };
            let Ok(m) = next else { continue };
            if m.badge == crate::diskcache::REPORT_BADGE {
                self.on_disk(&m);
                continue;
            }
            // Faults of an IR cell's thread carry its instance above the
            // sandbox's id (`rt::sandbox::fault_badge`).
            let index = ((m.badge & 0xff) as usize).wrapping_sub(1);
            reply = if index == self.host_index { self.on_host(&m) } else { self.on_cell(index, &m) };
        }
    }

    /// A message from cell `i` (on either rung) or a fault of its thread.
    /// Returns the reply, if the sender waits for one.
    fn on_cell(&mut self, i: usize, m: &sys::Msg) -> Option<u64> {
        let tsc_khz = self.tsc_khz;
        let cell = self.cells.get_mut(i)?.as_mut()?;
        match m.label {
            placement::MOVE if cell.policy => return Some(self.request_move(m.words[0] as usize, m.words[1])),
            placement::LOAD => {
                board().cells[i].requests += m.words[0].min(placement::LOAD_EVERY);
                self.changed();
                return None;
            }
            placement::PARKED => return self.parked(i, m.words[0]),
            abi::QUARANTINE => return Some(self.suspects[i].entry(m.words[0])),
            abi::LAUNCH if cell.launcher => return Some(self.launch(m.words[0])),
            abi::LAUNCH => return Some(2),
            abi::MEMINFO if may_call(cell.app, cell.sysinfo, cell.launcher, cell.serves_apps, Call::SysInfo) => {
                return Some(self.meminfo(m.words[0]));
            }
            abi::CELLINFO if may_call(cell.app, cell.sysinfo, cell.launcher, cell.serves_apps, Call::CellInfo) => {
                return Some(self.cellinfo(m.words[0], m.words[1]));
            }
            abi::APPS if cell.launcher => return Some(self.app_name(m.words[0] as usize, m.words[1])),
            abi::MEMINFO | abi::CELLINFO | abi::APPS => {
                println!("supervisor: refused {:#x} from {}", m.label, cell.name);
                return Some(abi::REFUSED);
            }
            abi::GROW if (cell.grow > 0 || cell.arena > 0) && cell.rung == rung::ADDRESS_SPACE => {
                let r = self.grow(i, m.words[0], m.words[1] == 1);
                return Some(if r.is_ok() { 0 } else { abi::REFUSED });
            }
            abi::GROW => {
                println!("supervisor: refused GROW from {}", cell.name);
                return Some(abi::REFUSED);
            }
            abi::EXIT if cell.demand && cell.rung == rung::ADDRESS_SPACE => {
                let name = cell.name;
                self.stop_native(i);
                println!("supervisor: {name} exited");
                return None;
            }
            placement::INTERACTIVE if cell.launcher => {
                self.quiet_until = sys::rdtsc() + m.words[0].min(2000) * self.tsc_khz;
                self.deferred = false;
                return Some(0);
            }
            abi::READY => {
                let (crashed_at, restarts) = match (cell.rung, cell.k, self.host.as_mut()) {
                    (rung::SANDBOX, Some(k), Some(h)) => {
                        (core::mem::take(&mut h.members[k].crashed_at), h.members[k].restarts)
                    }
                    _ => (core::mem::take(&mut cell.crashed_at), cell.restarts),
                };
                if crashed_at != 0 {
                    let us = (sys::rdtsc() - crashed_at) * 1000 / tsc_khz;
                    println!("supervisor: {} recovered in {us} us (restart {restarts})", cell.name);
                }
                return None;
            }
            abi::COMMIT => {
                let r = match cell.rung {
                    rung::SANDBOX => {
                        // A fused group commits as one, at its entry.
                        let mut r = self.ckpts[IR_CKPT + i].commit_pages();
                        if let Some(k) = cell.k {
                            let ids: [usize; sb::MAX_INSTANCES as usize] = core::array::from_fn(|n| {
                                let ms = self.members.get().iter();
                                let mut group = ms.filter(|m| m.fused_into == Some(k as u8));
                                group.nth(n).map_or(usize::MAX, |m| m.id as usize - 1)
                            });
                            for id in ids.into_iter().filter(|&x| x != usize::MAX) {
                                r = r.and(self.ckpts[IR_CKPT + id].commit_pages());
                            }
                        }
                        r
                    }
                    _ => self.ckpts[i].commit(cell.thread),
                };
                if let Err(err) = r {
                    println!("supervisor: {}: checkpoint failed: {err:?}", cell.name);
                }
                return Some(0);
            }
            _ => {}
        }
        if cell.rung == rung::SANDBOX {
            // Its faults come through the host (`on_host`).
            return None;
        }
        let ckpt = &mut self.ckpts[i];
        let write_fault = m.label == label::FAULT | 14 && m.words[2] & 3 == 3;
        if write_fault && ckpt.copy_on_write(m.words[0]) {
            return Some(0);
        }
        if m.label & !0xffff != label::FAULT {
            return None;
        }
        let t0 = sys::rdtsc();
        println!(
            "supervisor: cell {} crashed (vector {}, address {:#x}, rip {:#x})",
            cell.name,
            m.label & 0xffff,
            m.words[0],
            m.words[1]
        );
        let name = cell.name;
        let note = request_note(i);
        let rolled = ckpt.rollback(cell.thread).map(|pages| (pages, ckpt.rollbacks));
        self.crashed(i);
        if let Some((hash, finished, op)) = note {
            let after = if rolled.is_some() { finished } else { 0 };
            self.suspect(i, hash, finished, after, op);
        }
        if let Some((pages, n)) = rolled {
            let us = (sys::rdtsc() - t0) * 1000 / tsc_khz;
            println!(
                "supervisor: {name} rolled back to its last checkpoint in {us} us ({pages} pages restored, rollback {n})"
            );
            return Some(0);
        }
        self.restart(i, t0);
        None
    }

    /// Kernel undo, v1: throw the cell away and start it again from its
    /// image (its checkpoint) behind the same endpoint. Revoking its memory
    /// destroys its thread, which fails the request it was serving with
    /// `NoReply`; the client's stub then replays or fails the request by its
    /// IDL marking.
    fn restart(&mut self, i: usize, t0: u64) {
        let Some(cell) = self.cells[i].as_mut() else { return };
        if cell.restarts >= MAX_RESTARTS {
            println!("supervisor: {} restarted too often; leaving it stopped", cell.name);
            return;
        }
        cell.restarts += 1;
        // A crash before the restarted cell was ready extends the same
        // recovery, so it is timed from the first crash.
        if cell.crashed_at == 0 {
            cell.crashed_at = t0;
        }
        let name = cell.name;
        self.stop_native(i);
        if let Err(why) = self.start_native(i, 0) {
            println!("supervisor: {name} could not be restarted: {why}");
        }
    }

    /// Cell `i` crashed while serving the request `hash` (operation `op`),
    /// having finished `finished` requests, and has `after` finished once
    /// recovered. Quarantines the request for every client once it has
    /// crashed the cell often enough in a row; the policy hears of it
    /// (and demotes the cell).
    fn suspect(&mut self, i: usize, hash: u64, finished: u64, after: u64, op: u64) {
        let Some(s) = self.suspects.get_mut(i) else { return };
        if s.crashed(hash, finished, after) != Verdict::Quarantined {
            return;
        }
        let name = self.cells[i].as_ref().map_or("?", |c| c.name);
        println!(
            "supervisor: operation {op} crashed {name} {} times in a row; quarantined for every client",
            supervisor_core::quarantine::AFTER
        );
        if let Some(e) = board().cells.get_mut(i) {
            e.quarantined = u64::from(s.added());
        }
        self.changed();
    }

    /// Cell `i` crashed, on any rung: the policy hears of it.
    fn crashed(&mut self, i: usize) {
        if let Some(e) = board().cells.get_mut(i) {
            e.crashes += 1;
        }
        self.changed();
    }

    /// A message from the sandbox host, or a fault of one of its threads.
    fn on_host(&mut self, m: &sys::Msg) -> Option<u64> {
        self.host.as_ref()?;
        if m.label == sb::CRASHED {
            let k = m.words[0] as usize;
            let w = |n: usize| ipc::word(m, n);
            let (op, args, hash, finished) = (w(3), [w(4), w(5), w(6), w(7)], w(8), w(9));
            let mut panic = [0u8; sb::PANIC_MAX];
            let len = (w(10) as usize).min(sb::PANIC_MAX);
            for (n, b) in panic[..len].iter_mut().enumerate() {
                *b = (w(sb::CRASHED_WORDS + n / 8) >> (8 * (n % 8))) as u8;
            }
            if let Some(member) = self.members.get().get(k).copied() {
                if let Some(host) = self.host.as_ref() {
                    let st = &host.started;
                    let request = crate::lowering::Request { op, args, panic: &panic[..len] };
                    crate::lowering::report(member.name, m.words[2], &request, &st.ir_hash[k], &st.code_hash[k]);
                }
                let i = member.id as usize - 1;
                self.crashed(i);
                // The host keeps the finished count, which a rollback
                // leaves as it is.
                self.suspect(i, hash, finished, finished, op);
            }
            self.recover_member(k);
            // A fused group is one recovery unit: what the crashed request
            // did to the cells fused into this one is rolled back too.
            let group: [Option<usize>; sb::MAX_INSTANCES as usize] =
                core::array::from_fn(|n| self.fused_into(k).nth(n));
            for j in group.into_iter().flatten() {
                self.recover_member(j);
            }
            // The cell's own thread was restarted; another thread waits.
            return (m.words[1] == 0).then_some(0);
        }
        // A protection key stopped an access (the memory-key rung): the
        // code of the cell it was in takes its trap exit, as if it had
        // trapped, and the host recovers that cell alone.
        if m.label == label::FAULT | 14
            && m.words[2] & PF_PROTECTION_KEY != 0
            && let Some(r) = self.key_fault(m, sb::trap::MEMORY_KEY)
        {
            return Some(r);
        }
        let write_fault = m.label == label::FAULT | 14 && m.words[2] & 3 == 3 && m.words[2] & PF_PROTECTION_KEY == 0;
        if write_fault {
            let addr = m.words[0];
            let ckpts = &mut self.ckpts[IR_CKPT..];
            if self.members.get().iter().any(|x| ckpts[x.id as usize - 1].copy_on_write(addr)) {
                return Some(0);
            }
        }
        if m.label & !0xffff != label::FAULT {
            return None;
        }
        // Any other fault in a cell's compiled code (a compiler bug) is a
        // trap of that cell, as a memory key's is.
        if let Some(r) = self.key_fault(m, sb::trap::FAULT) {
            return Some(r);
        }
        // A fault in the host's own code: recover only the cells its
        // thread was serving, if that is enough.
        if self.host_fault(m) {
            return None;
        }
        let t0 = sys::rdtsc();
        println!(
            "supervisor: cell sandbox crashed (vector {}, address {:#x}, rip {:#x})",
            m.label & 0xffff,
            m.words[0],
            m.words[1]
        );
        let host = self.host.as_mut()?;
        if host.restarts >= MAX_RESTARTS {
            println!("supervisor: sandbox restarted too often; leaving it stopped");
            return None;
        }
        host.restarts += 1;
        if host.crashed_at == 0 {
            host.crashed_at = t0;
        }
        let _ = sys::revoke(host.mem);
        for slot in host.first_slot..host.end_slot {
            let _ = sys::delete(slot);
        }
        let mut active = [false; sb::MAX_INSTANCES as usize];
        for (k, x) in self.members.get().iter().enumerate() {
            active[k] = self.cells[x.id as usize - 1].as_ref().is_some_and(|c| c.rung == rung::SANDBOX);
        }
        if let Err(why) = self.start_host(&active) {
            println!("supervisor: sandbox could not be restarted: {why}");
        }
        self.store_cache();
        None
    }

    /// A fault on a sandbox thread in an IR cell's compiled code (a
    /// protection key stopped an access, or an access hit an unmapped
    /// address): sends that code to its trap exit with `trap` and
    /// resumes the thread, so the host recovers that cell alone. `None`
    /// if it was anywhere else (the host's own code).
    fn key_fault(&mut self, m: &sys::Msg, trap: u32) -> Option<u64> {
        let host = self.host.as_ref()?;
        let t = ((m.badge >> 8) as usize).checked_sub(1)?;
        let thread = *host.started.threads.get(t)?;
        let (addr, rip) = (m.words[0], m.words[1]);
        let span = sb::code(1) - sb::code(0);
        let q = rip.checked_sub(sb::code(0))? / span;
        let member = self.members.get().get(q as usize)?;
        let mut regs = sys::thread_read_registers(thread).ok()?;
        regs[0] = u64::from(trap); // rax
        regs[15] = sb::code(q) + u64::from(host.started.exits[q as usize]); // rip
        sys::thread_write_registers(thread, &regs).ok()?;
        if trap == sb::trap::MEMORY_KEY {
            println!("supervisor: memory key stopped {} accessing {addr:#x} (rip {rip:#x})", member.name);
        } else {
            println!("supervisor: {} faulted accessing {addr:#x} in its compiled code (rip {rip:#x})", member.name);
        }
        Some(0)
    }

    /// A fault in the sandbox host's own code (a bug in the host) on the
    /// thread of instance `t`. The host's state for the other cells is
    /// separate from what that thread was doing, so only the cells it was
    /// in the middle of are recovered, as if they had trapped: its own
    /// cell, and any whose lock it held (a direct call it was serving).
    /// Returns false if that is not enough, and the whole sandbox must
    /// restart: the thread is not a running cell's, or one of those cells
    /// faulted the host before and has finished no request since (the
    /// per-cell reset did not clear the fault).
    fn host_fault(&mut self, m: &sys::Msg) -> bool {
        let Some(host) = self.host.as_ref() else { return false };
        let Some(t) = ((m.badge >> 8) as usize).checked_sub(1) else { return false };
        let members = self.members.get();
        let Some(member) = members.get(t).copied() else { return false };
        let running = |k: usize| {
            members.get(k).is_some_and(|x| {
                self.cells[x.id as usize - 1].as_ref().is_some_and(|c| c.rung == rung::SANDBOX && c.k == Some(k))
            })
        };
        if !running(t) {
            return false;
        }
        // Its own cell, and the cells whose lock it holds.
        let mut involved = [false; sb::MAX_INSTANCES as usize];
        for (k, x) in involved.iter_mut().enumerate().take(members.len()) {
            *x = k == t || crate::sandbox::record(k).lock.load(Ordering::Acquire) == t as u64 + 1;
        }
        let ks = || involved.iter().enumerate().filter(|(_, x)| **x).map(|(k, _)| k);
        if ks().any(|k| !running(k) || host.members[k].fault_finished == Some(crate::sandbox::record(k).finished)) {
            println!("supervisor: the sandbox host faulted again before {} finished a request", member.name);
            return false;
        }
        let mut names = alloc::string::String::new();
        for k in ks() {
            if !names.is_empty() {
                names.push_str(", ");
            }
            names.push_str(members[k].name);
        }
        println!(
            "supervisor: the sandbox host faulted in its own code (address {:#x}, rip {:#x}) on {}'s thread; \
             recovering {names} only",
            m.words[0], m.words[1], member.name
        );
        let ids: [Option<usize>; sb::MAX_INSTANCES as usize] = core::array::from_fn(|n| ks().nth(n));
        for k in ids.into_iter().flatten() {
            let r = crate::sandbox::record(k);
            // No direct calls into it until it is recovered, then let go
            // of the lock the faulted thread held.
            r.state.fetch_or(sb::state::BROKEN, Ordering::AcqRel);
            r.in_request = 0;
            r.request = [0; 5];
            r.lock.store(0, Ordering::Release);
            if let Some(h) = self.host.as_mut() {
                h.members[k].fault_finished = Some(r.finished);
            }
            self.recover_member(k);
            let group: [Option<usize>; sb::MAX_INSTANCES as usize] =
                core::array::from_fn(|n| self.fused_into(k).nth(n));
            for j in group.into_iter().flatten() {
                self.recover_member(j);
            }
        }
        true
    }

    /// Per-cell recovery in the sandbox: IR cell `k` trapped. Stops its
    /// thread, fails the request it was serving, copies its memory and
    /// globals back from their shadows, and starts the thread again: back
    /// in its server loop if it has a checkpoint, from `_start` otherwise.
    fn recover_member(&mut self, k: usize) {
        let Some(m) = self.members.get().get(k).copied() else { return };
        let Some(host) = self.host.as_mut() else { return };
        let (thread, t0) = (host.started.threads[k], sys::rdtsc());
        println!("supervisor: cell {} crashed in the sandbox", m.name);
        let _ = sys::thread_suspend(thread);
        let _ = sys::thread_abandon_reply(thread);
        let st = &mut host.members[k];
        if st.restarts >= MAX_RESTARTS {
            println!("supervisor: {} restarted too often; leaving it stopped", m.name);
            return;
        }
        st.restarts += 1;
        let ckpt = &mut self.ckpts[IR_CKPT + m.id as usize - 1];
        let pages = ckpt.restore().unwrap_or(0);
        let mode = if ckpt.committed() { sb::RESUME } else { sb::START };
        let (top, arg) = (sb::stack_top(k as u64) - 8, sb::entry_arg(k as u64, mode));
        if sys::thread_start(thread, host.started.entry, top, arg).is_err() {
            println!("supervisor: {} could not be restarted", m.name);
            return;
        }
        let us = (sys::rdtsc() - t0) * 1000 / self.tsc_khz;
        if mode == sb::RESUME {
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

    /// The policy asks to move cell `i` to rung `to`. Returns 0 if the move
    /// started, or why not (`placement::refused`). The invariants are
    /// checked here, whoever asks.
    fn request_move(&mut self, i: usize, to: u64) -> u64 {
        // Not inside an input or frame deadline: moves are not urgent.
        if sys::rdtsc() < self.quiet_until {
            if !self.deferred {
                let name = self.cells.get(i).and_then(|c| c.as_ref()).map_or("?", |c| c.name);
                println!("supervisor: deferred moving {name} to the {} rung: input in progress", rung::name(to));
                self.deferred = true;
            }
            return placement::refused::DEFERRED;
        }
        let r = self.check_move(i, to).and_then(|()| self.begin_move(i, to).map_err(|_| placement::refused::INVALID));
        match r {
            Ok(()) => 0,
            Err(code) => {
                let name = self.cells.get(i).and_then(|c| c.as_ref()).map_or("?", |c| c.name);
                println!("supervisor: refused to move {name} to the {} rung: {}", rung::name(to), refusal(code));
                code
            }
        }
    }

    fn check_move(&self, i: usize, to: u64) -> Result<(), u64> {
        use supervisor_core::Refusal;
        let cell = self.cells.get(i).and_then(|c| c.as_ref()).ok_or(placement::refused::INVALID)?;
        let busy = self.moving.is_some() || cell.rung == to || self.mover == 0;
        if busy {
            return Err(placement::refused::BUSY);
        }
        // The invariants first (trust, secrets), whoever asked.
        placement::allowed(&board().cells[i], to)?;
        let fused =
            cell.k.is_some_and(|k| self.members.get()[k].fused_into.is_some() || self.fused_into(k).next().is_some());
        supervisor_core::may_move(&supervisor_core::MoveFacts {
            busy,
            same_rung: cell.rung == to,
            fused,
            // Only cells that could move in can move at all: a driver
            // started in the sandbox keeps its interrupt and ports there.
            has_ir: board().cells[i].has_ir != 0,
            to_sandbox: to == rung::SANDBOX,
            sandbox_ready: cell.k.is_some() && self.host.is_some(),
            endpoint: cell.endpoint != 0,
        })
        .map_err(|r| match r {
            Refusal::Busy => placement::refused::BUSY,
            Refusal::NoIr => placement::refused::NO_IR,
            Refusal::Invalid => placement::refused::INVALID,
        })
    }

    /// Starts moving cell `i`: asks it (through the mover) to save its
    /// state and park. Requests that arrive meanwhile wait on its
    /// endpoint; IR clients stop calling it directly.
    fn begin_move(&mut self, i: usize, to: u64) -> Result<(), &'static str> {
        let me = slots::SELF_CAP_TABLE;
        let e = |_| "out of memory or slots";
        let Some(cell) = self.cells[i].as_mut() else { return Err("no such cell") };
        if cell.migrate == 0 {
            let (f, copy) = (self.s.take(), self.s.take());
            sys::retype(slots::MEMORY, kind::FRAME, 1, me, f).map_err(e)?;
            (cell.migrate, cell.migrate_copy) = (f, copy);
        }
        let _ = sys::delete(cell.migrate_copy);
        sys::derive(cell.migrate, me, cell.migrate_copy, R | W, 0).map_err(e)?;
        if let (rung::SANDBOX, Some(k)) = (cell.rung, cell.k) {
            crate::sandbox::record(k).state.fetch_or(sb::state::MOVING, Ordering::AcqRel);
        }
        println!(
            "supervisor: moving {} from the {} rung to the {} rung",
            cell.name,
            rung::name(cell.rung),
            rung::name(to)
        );
        MOVE_EP.store(cell.endpoint, Ordering::Release);
        MOVE_FRAME.store(cell.migrate_copy, Ordering::Release);
        self.moving = Some(Move { index: i, to, t0: sys::rdtsc() });
        board().cells[i].moving = 1;
        self.changed();
        sys::signal(self.mover).map_err(|_| "mover")
    }

    /// Cell `i` saved `len` bytes of state and parked: tear down where it
    /// was and start it where it goes, with that state.
    fn parked(&mut self, i: usize, len: u64) -> Option<u64> {
        let mv = self.moving.filter(|m| m.index == i)?;
        self.moving = None;
        board().cells[i].moving = 0;
        let cell = self.cells[i].as_mut()?;
        let (from, name, migrate) = (cell.rung, cell.name, cell.migrate);
        if len == u64::MAX {
            println!("supervisor: {name} cannot move: its state does not fit in a page; it stays where it is");
            if let (rung::SANDBOX, Some(k)) = (from, cell.k) {
                crate::sandbox::record(k).state.fetch_and(!sb::state::MOVING, Ordering::AcqRel);
            }
            self.changed();
            return Some(0);
        }
        match (from, cell.k, self.host.as_ref()) {
            (rung::SANDBOX, Some(k), Some(h)) => {
                // Its host thread waits in PARKED: stop it there. It stays
                // MOVING, so nothing calls into it directly.
                let t = h.started.threads[k];
                let _ = sys::thread_suspend(t);
                let _ = sys::thread_abandon_reply(t);
                crate::sandbox::record(k).serving = 0;
            }
            _ => self.stop_native(i),
        }
        let mut to = mv.to;
        if let Err(why) = self.place(i, to, migrate) {
            println!(
                "supervisor: {name} could not start on the {} rung ({why}); back to the {}",
                rung::name(to),
                rung::name(from)
            );
            to = from;
            if let Err(why) = self.place(i, from, migrate) {
                println!("supervisor: {name} could not be started again: {why}");
            }
        }
        let us = (sys::rdtsc() - mv.t0) * 1000 / self.tsc_khz;
        let cell = self.cells[i].as_mut()?;
        cell.rung = to;
        let e = &mut board().cells[i];
        e.rung = to;
        e.moves += 1;
        self.changed();
        println!(
            "supervisor: moved {name} to the {} rung in {us} us, with {len} bytes of state; requests that came \
             meanwhile waited on its endpoint",
            rung::name(to)
        );
        None
    }

    /// Starts cell `i` on rung `to` with the state in frame `migrate`.
    fn place(&mut self, i: usize, to: u64, migrate: u64) -> Result<(), &'static str> {
        // Its finished-request count starts again on the new rung.
        if let Some(x) = self.suspects.get_mut(i) {
            x.moved();
        }
        if to != rung::SANDBOX {
            return self.start_native(i, migrate);
        }
        let k = self.cells[i].as_ref().and_then(|c| c.k).ok_or("no instance in the sandbox")?;
        let host = self.host.as_ref().ok_or("no sandbox")?;
        // Back to its initial memory, as if it had never run, then the
        // state it moves in with.
        self.ckpts[IR_CKPT + i].reset().map_err(|_| "cannot reset its memory")?;
        let slot = sb::slot(k as u64, abi::MIGRATE_IN).ok_or("bad slot")?;
        // The slot may still hold the same frame from an earlier move in.
        let _ = sys::derive(migrate, host.started.table, slot, R | W, 0);
        crate::sandbox::record(k).state.store(0, Ordering::Release);
        let (top, arg) = (sb::stack_top(k as u64) - 8, sb::entry_arg(k as u64, sb::START));
        sys::thread_start(host.started.threads[k], host.started.entry, top, arg).map_err(|_| "thread start")
    }
}
