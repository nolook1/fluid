// SPDX-License-Identifier: MPL-2.0
//! The cell ABI: where a cell finds its capabilities at start, and how a
//! cell declares what it needs (its manifest).
//!
//! The supervisor fills a new cell's capability table like this:

/// The endpoint this cell serves, if its manifest says `provides=`.
pub const SERVE: u64 = 1;
/// Endpoints of the services listed in `uses=`, in order (up to
/// [`MAX_USES`]). They
/// carry the Grant right, so the cell can `attach` frames to them.
pub const USES: u64 = 2;
pub const MAX_USES: u64 = 9;
/// Send-only endpoint to the supervisor (badged with the cell's id). The
/// server loop sends [`READY`] on it before waiting for its first
/// request, which is how the supervisor times recovery.
pub const SUPERVISOR: u64 = 16;
pub const READY: u64 = 0x2ead;
/// To the supervisor, from a `launcher=yes` cell: start the
/// `start=demand` cell named in `words[0]` (Phase 10).
pub const LAUNCH: u64 = 0x1a0c;
/// To the supervisor: memory use (`words[0]`: 0 RAM in use, 1 total RAM,
/// 2 cells running).
pub const MEMINFO: u64 = 0x3e3f;
/// To the supervisor, from the launcher (the compositor) or a server of
/// an app-facing service: what the cell with badge `words[0]` is. `words[1]` 0: its kind ([`cellinfo`] bits);
/// 1 and 2: bytes 0..8 and 8..16 of its name. [`REFUSED`] for anyone
/// else.
pub const CELLINFO: u64 = 0xce11;
/// To the supervisor, from the launcher: the `words[0]`th app it can
/// start (from the manifests of `app=yes`, `start=demand` cells), or
/// [`REFUSED`] past the last. `words[1]` 0: its name (8 bytes, for
/// [`LAUNCH`]); 1 and 2: bytes 0..8 and 8..16 of its `title=` (0 if it
/// has none).
pub const APPS: u64 = 0xa995;
/// The supervisor's answer to a call the caller may not make.
pub const REFUSED: u64 = u64::MAX;

/// Kinds of cell, from [`CELLINFO`].
pub mod cellinfo {
    /// An app (`app=yes`).
    pub const APP: u64 = 1;
    /// A device driver (it has a PCI device, ports or an interrupt).
    pub const DRIVER: u64 = 2;
    /// Running now.
    pub const RUNNING: u64 = 4;
    /// An app that may manage all of the user's documents
    /// (`documents=yes`).
    pub const DOCUMENTS: u64 = 8;
    /// An assistive cell, such as a screen reader (`assistive=yes`).
    pub const ASSISTIVE: u64 = 16;
    /// An app that may change the system's settings
    /// (`syssettings=yes`: the Settings app).
    pub const SYSSETTINGS: u64 = 32;
    /// A launcher (`launcher=yes`: the compositor, the shell), which no
    /// app may be: it sees the user's input (0.3.0, for the clipboard's
    /// grants).
    pub const LAUNCHER: u64 = 64;
}

/// To the supervisor, from a `start=demand` cell: it is done (an app whose
/// window was closed). The supervisor stops it and takes its memory back;
/// a launcher can start it again.
pub const EXIT: u64 = 0xe417;

/// To the supervisor, from a cell whose manifest says `grow=N`: map heap
/// pages up to `words[0]` (at most N), lent from a pool, for a window
/// the user made larger. Replies 0, or [`REFUSED`]. The pages go back
/// when the cell stops.
pub const GROW: u64 = 0x960e;

/// Asks for the heap to reach `pages` pages (see [`GROW`]).
pub fn grow(pages: u64) -> bool {
    crate::sys::call(SUPERVISOR, GROW, [pages, 0, 0, 0]).is_ok_and(|m| m.words[0] == 0)
}

/// Asks for the arena (`arena=` in the manifest) to reach `pages` pages,
/// mapped from [`ARENA_BASE`] (a [`GROW`] with `words[1]` = 1).
pub fn grow_arena(pages: u64) -> bool {
    crate::sys::call(SUPERVISOR, GROW, [pages, 1, 0, 0]).is_ok_and(|m| m.words[0] == 0)
}

/// Ends this cell: asks the supervisor to stop it, which never returns.
pub fn exit() -> ! {
    let _ = crate::sys::call(SUPERVISOR, EXIT, [0; 4]);
    // Not a `start=demand` cell, or the supervisor refused: sleep forever.
    loop {
        let _ = crate::sys::wait(IRQ_NOTE);
    }
}
/// Present only in cells whose manifest says `checkpoint=yes`: the server
/// loop calls [`COMMIT`] on it after each request, before replying. The
/// supervisor then makes the cell's current memory and registers its
/// checkpoint (copy-on-write, see `crates/init/src/supervisor.rs`).
pub const CHECKPOINT: u64 = 17;
pub const COMMIT: u64 = 0xc0aa17;
/// Word 0 of the reply to [`COMMIT`] when the cell has just been rolled
/// back to that commit: capabilities it received after it are still in
/// its table, and the server loop drops them.
pub const ROLLED_BACK: u64 = 0x0b0a_c4ed;
/// I/O ports for the device the cell drives (`ports=` or `pci=`).
pub const PORTS: u64 = 11;
/// The device's interrupt (`irq=`), and a notification for the cell to
/// bind it to.
pub const IRQ: u64 = 12;
pub const IRQ_NOTE: u64 = 13;
/// The cell's own address space, so a server can map frames its clients
/// attach. A cell has exactly one thread, so it may map them anywhere
/// (spec I7).
pub const SELF_SPACE: u64 = 14;
/// The DMA address space its PCI device is bound to (IOMMU domain), if
/// the machine has an IOMMU. See [`dma_address`].
pub const IOSPACE: u64 = 15;
/// Present only when the cell was moved here from another rung: a frame
/// holding the state its previous placement saved (`rt::placement`).
/// The server loop restores it before serving, then deletes it.
pub const MIGRATE_IN: u64 = 18;
/// Only in the placement policy cell (`placement=yes`): the supervisor's
/// board (read-only frame) and the notification it signals on changes.
pub const PLACEMENT_BOARD: u64 = 19;
pub const PLACEMENT_NOTE: u64 = 20;
/// Only in cells whose manifest says `memory=N`: the cell's own
/// capability table and `N` pages of untyped memory, so it can make its
/// own frames (the pager does).
pub const OWN_TABLE: u64 = 21;
pub const OWN_MEMORY: u64 = 22;
/// Only in cells whose manifest says `outbox=yes`, on the address-space
/// rung: the cell's outbox page, which outlives restarts and rollbacks
/// (see [`crate::outbox`]).
pub const OUTBOX: u64 = 23;
/// First slot for capabilities the cell receives.
pub const FIRST_FREE: u64 = 24;
/// Top of a native cell's stack. The supervisor starts the thread below a
/// small area at the very top, [`REQUEST_NOTE`].
pub const STACK_TOP: u64 = 0x0000_7000_0000_0000;
/// The request note of a native cell (four words at the top of its
/// stack): [`NOTE_MAGIC`], the hash of the request its server loop is
/// serving (0 between requests), the requests it has finished, and the
/// request's label. The supervisor reads it when the cell crashes, before
/// rolling it back or restarting it: a request that crashes the cell
/// again and again is quarantined for every client (`rt::idl`).
pub const REQUEST_NOTE: u64 = STACK_TOP - 32;
pub const NOTE_MAGIC: u64 = 0x5e5f_ed0c_a11e_d000;

/// Cell to supervisor: entry `words[0]` of the cell's quarantine list
/// (requests that crashed it on every try, from any client, as hashes
/// from `rt::idl::request_hash`); 0 past the end. The server loop reads
/// the list when it starts and after every rollback.
pub const QUARANTINE: u64 = 0x9a2a;
/// Copies of the heap frames (`heap=` pages), in address order, so the
/// cell can hand them to servers.
pub const HEAP_FRAMES: u64 = 48;
/// Most heap pages a manifest may ask for (9 MiB: an app's window
/// surface lives here, up to the largest screen, 1920x1200, below the
/// top bar; 0.3.0). IR
/// cells in the sandbox may have at most [`crate::sandbox::IR_HEAP_MAX`].
pub const HEAP_MAX: u64 = 2304;

/// Where the heap pages are mapped.
pub const HEAP_BASE: u64 = 0x0000_1000_0000_0000;
/// Where [`map_attached`] maps received frames, one page per slot.
pub const ATTACH_BASE: u64 = 0x0000_2000_0000_0000;
/// A cell whose manifest says `pager=SERVICE` has its page faults sent
/// to that service instead of the supervisor; the pager backs this window
/// with memory on demand (Phase 7). The cell hands the pager its address
/// space with `attach`, so it trusts the pager as an L4 task trusts its
/// pager.
pub const PAGED_BASE: u64 = 0x0000_4000_0000_0000;
/// Where the arena (`arena=`) is mapped: memory a `std` app cell's
/// allocator grows into ([`grow_arena`]).
pub const ARENA_BASE: u64 = 0x0000_5000_0000_0000;
/// A read-only copy of the PCI device's configuration space (`pci=`).
pub const PCI_CONFIG: u64 = 0x0000_3000_0000_0000;
/// Memory BAR `n` of the device is mapped (uncached) at
/// `DEVICE_BASE + n * BAR_WINDOW`, up to [`BAR_MAX_PAGES`] pages each.
pub const DEVICE_BASE: u64 = 0x0000_3000_1000_0000;
pub const BAR_WINDOW: u64 = 0x1000_0000;
pub const BAR_MAX_PAGES: u64 = 2304;

/// Makes the frame in `slot` reachable by the cell's device and returns
/// the address the device must use. Behind an IOMMU the frame is mapped
/// into the device's I/O space at `iova`; without one the device uses
/// physical addresses and its DMA is not confined.
pub fn dma_address(slot: u64, iova: u64) -> Result<u64, crate::sys::Error> {
    match crate::sys::iospace_map(
        IOSPACE,
        slot,
        iova,
        substrate_core::abi::perm::READ | substrate_core::abi::perm::WRITE,
    ) {
        Ok(()) => Ok(iova),
        Err(crate::sys::Error::InvalidCap) => crate::sys::frame_phys(slot),
        Err(e) => Err(e),
    }
}

/// Maps a frame received in `slot` read-write and returns its address.
/// In an IR cell the sandbox host picks the address, inside the cell's
/// memory, and returns it.
#[cfg(target_arch = "x86")]
pub fn map_attached(slot: u64) -> Result<u64, crate::sys::Error> {
    let rw = substrate_core::abi::perm::READ | substrate_core::abi::perm::WRITE;
    let (rax, r) = crate::sys::raw(crate::sys::sys::MAP, [SELF_SPACE, slot, 0, rw, 0, 0]);
    crate::sys::check(rax).map(|_| r[0])
}

/// Maps a frame received in `slot` read-write and returns its address.
#[cfg(not(target_arch = "x86"))]
pub fn map_attached(slot: u64) -> Result<u64, crate::sys::Error> {
    let vaddr = ATTACH_BASE + slot * 4096;
    crate::sys::map(SELF_SPACE, slot, vaddr, substrate_core::abi::perm::READ | substrate_core::abi::perm::WRITE)
        .map(|_| vaddr)
}

/// Address of heap page `i`.
#[cfg(not(target_arch = "x86"))]
pub const fn heap(i: u64) -> u64 {
    HEAP_BASE + i * 4096
}

/// Address of heap page `i`. In an IR cell the heap is part of its
/// memory: the IR linker reserves the `heap=` pages, page-aligned, at
/// the symbol `__fluid_heap`, and the supervisor backs them with
/// physically contiguous frames (whose copies are at [`HEAP_FRAMES`]).
#[cfg(target_arch = "x86")]
pub fn heap(i: u64) -> u64 {
    unsafe extern "C" {
        static __fluid_heap: u8;
    }
    (&raw const __fluid_heap) as usize as u64 + i * 4096
}

/// The cell's manifest, registered by `cell_main!` before `main` runs.
static mut MANIFEST: &[u8] = b"";

#[doc(hidden)]
pub fn set_manifest(m: &'static [u8]) {
    // SAFETY: written once, by the cell's entry point, before any other
    // code of the cell runs.
    unsafe { (&raw mut MANIFEST).write(m) };
}

/// The cell's manifest (empty before `main`).
pub fn manifest() -> &'static [u8] {
    // SAFETY: only written before `main`.
    unsafe { (&raw const MANIFEST).read() }
}

/// The cell's name, from its manifest (empty before `main`).
pub fn name() -> &'static str {
    // SAFETY: only written before `main`.
    let m: &'static [u8] = unsafe { (&raw const MANIFEST).read() };
    // By hand rather than with `str` methods: this is linked into every
    // cell, and IR cells pay for code size (no optimiser yet).
    let mut i = 0;
    while i + 5 <= m.len() {
        if (i == 0 || m[i - 1] == b'\n') && &m[i..i + 5] == b"name=" {
            let start = i + 5;
            let mut end = start;
            while end < m.len() && m[end] != b'\n' && m[end].is_ascii() {
                end += 1;
            }
            // SAFETY: the bytes in `start..end` are ASCII, so UTF-8.
            return unsafe { core::str::from_utf8_unchecked(&m[start..end]) };
        }
        i += 1;
    }
    "?"
}

/// Declares the cell's manifest: a `key=value` text placed in the ELF
/// section `.fluid_manifest`, which the supervisor reads before loading
/// the cell. Keys (v0): `name`, `provides`, `uses` (comma-separated;
/// `name?` marks an optional service), `ports` (`first+count`), `irq`
/// (`isa:N`), `pci` (`vendor:device`: the supervisor then maps the
/// device's registers, see [`PCI_CONFIG`] and [`DEVICE_BASE`], and binds
/// it to an [`IOSPACE`]),
/// `heap` (pages of zeroed memory at [`HEAP_BASE`]; physically contiguous,
/// so a driver can use them for DMA).
#[macro_export]
macro_rules! manifest {
    ($text:literal) => {
        #[unsafe(link_section = ".fluid_manifest")]
        #[used]
        static MANIFEST: [u8; $text.len()] = *$text;
    };
}

/// Entry point and panic handler for a cell: `cell_main!(main)` where
/// `fn main() -> !`.
///
/// An IR cell also exports `fluid_dispatch`, through which the sandbox
/// host calls the cell's server loop directly when its client is an IR
/// cell in the same sandbox (see [`crate::idl::dispatch_direct`]).
#[macro_export]
macro_rules! cell_main {
    ($main:path) => {
        #[cfg(not(target_arch = "x86"))]
        #[unsafe(no_mangle)]
        #[unsafe(link_section = ".text.entry")]
        extern "sysv64" fn _start() -> ! {
            $crate::cell::set_manifest(&MANIFEST);
            $main()
        }

        #[cfg(target_arch = "x86")]
        #[unsafe(no_mangle)]
        extern "C" fn _start() {
            $crate::cell::set_manifest(&MANIFEST);
            $main()
        }

        #[cfg(target_arch = "x86")]
        #[unsafe(no_mangle)]
        extern "C" fn fluid_resume() {
            $crate::idl::resume()
        }

        #[cfg(target_arch = "x86")]
        #[unsafe(no_mangle)]
        extern "C" fn fluid_resume_sp() -> u64 {
            $crate::idl::resume_sp()
        }

        #[cfg(target_arch = "x86")]
        #[unsafe(no_mangle)]
        extern "C" fn fluid_dispatch(label: u64, w0: u64, w1: u64, w2: u64, w3: u64, info: u64, badge: u64) -> u64 {
            $crate::idl::dispatch_direct(label, [w0, w1, w2, w3], info, badge)
        }

        #[cfg(target_arch = "x86")]
        #[unsafe(no_mangle)]
        extern "C" fn fluid_op(badge: u64, label: u64, w0: u64, w1: u64, w2: u64, w3: u64) -> u64 {
            $crate::idl::fused_op(badge, label, w0, w1, w2, w3)
        }

        #[panic_handler]
        fn panic(info: &core::panic::PanicInfo) -> ! {
            $crate::println!("\npanic in cell: {info}");
            // An invalid-opcode fault (or, in an IR cell, a trap) goes to
            // the supervisor, which decides what happens to the cell.
            $crate::cell::panicked(info)
        }
    };
}

/// Ends the cell after a panic. An IR cell hands the sandbox host the
/// message (the first `rt::sandbox::PANIC_MAX` bytes), for the bug
/// report; a native cell's is on the console only.
pub fn panicked(info: &core::panic::PanicInfo) -> ! {
    #[cfg(target_arch = "x86")]
    {
        struct Buf {
            bytes: [u8; crate::sandbox::PANIC_MAX],
            len: usize,
        }
        impl core::fmt::Write for Buf {
            fn write_str(&mut self, s: &str) -> core::fmt::Result {
                let n = s.len().min(self.bytes.len() - self.len);
                self.bytes[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
                self.len += n;
                Ok(())
            }
        }
        // A static: the stack may be what ran out.
        static mut BUF: Buf = Buf { bytes: [0; crate::sandbox::PANIC_MAX], len: 0 };
        // SAFETY: one thread runs the cell's code at a time, and this one
        // does not return.
        let b = unsafe { &mut *(&raw mut BUF) };
        b.len = 0;
        let _ = core::fmt::write(b, format_args!("{}", info.message()));
        crate::sys::abort_with(&b.bytes[..b.len])
    }
    #[cfg(not(target_arch = "x86"))]
    {
        let _ = info;
        crate::sys::abort()
    }
}
