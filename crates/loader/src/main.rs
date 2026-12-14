// SPDX-License-Identifier: MPL-2.0
//! The fluid UEFI loader.
//!
//! 1. Reads `\fluid\substrate.elf` from the volume the loader was started from.
//! 2. Copies its loadable segments into freshly allocated pages.
//! 3. Builds page tables: a direct map of all physical memory, the substrate
//!    at its link address with per-segment permissions, a boot stack with a
//!    guard page, and an identity mapping of the loader itself so the final
//!    jump survives the switch.
//! 4. Collects the memory map, exits boot services, writes a `BootInfo`
//!    and jumps to the substrate.
//!
//! The protocol is specified in `spec/boot-protocol.md`.

#![no_std]
#![no_main]
#![forbid(unsafe_op_in_unsafe_fn)]

mod console;
mod uefi;

use boot_abi::elf::Elf;
use boot_abi::memmap::{self, MemoryRegion, RegionKind, UEFI_TYPE_BOOT_DATA, UEFI_TYPE_KERNEL_IMAGE};
use boot_abi::paging::{self, PageSize, PhysAccess, flags};
use boot_abi::{BootInfo, PAGE_SIZE, align_down, align_up};
use core::ffi::c_void;
use core::fmt;
use core::ptr;
use uefi::{BootServices, Handle, Status, SystemTable, w};

const KERNEL_PATH: &[u16] = w!("\\fluid\\substrate.elf");
const GIB: u64 = 1 << 30;

/// Something went wrong before boot services were exited.
enum LoaderError {
    Uefi(&'static str, Status),
    Elf(boot_abi::elf::ElfError),
    Map(paging::MapError),
    Other(&'static str),
}

impl fmt::Display for LoaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoaderError::Uefi(what, s) => write!(f, "{what} failed (status {s:#x})"),
            LoaderError::Elf(e) => write!(f, "bad substrate ELF: {e:?}"),
            LoaderError::Map(e) => write!(f, "page-table construction failed: {e:?}"),
            LoaderError::Other(s) => f.write_str(s),
        }
    }
}

fn check(what: &'static str, status: Status) -> Result<(), LoaderError> {
    if status == uefi::SUCCESS { Ok(()) } else { Err(LoaderError::Uefi(what, status)) }
}

#[unsafe(no_mangle)]
extern "efiapi" fn efi_main(image: Handle, system_table: *mut SystemTable) -> Status {
    // SAFETY: the firmware passes a valid system table that outlives us
    // until ExitBootServices.
    let st = unsafe { &*system_table };
    console::init(st.con_out);
    // SAFETY: boot services are valid until ExitBootServices.
    let bs = unsafe { &*st.boot_services };
    // Disable the firmware's 5-minute watchdog; we either boot or return.
    // SAFETY: documented UEFI call with valid arguments.
    unsafe { (bs.set_watchdog_timer)(0, 0, 0, ptr::null()) };
    apple_text_mode(bs);

    println!("fluid loader {}", env!("CARGO_PKG_VERSION"));
    match load(image, st, bs) {
        Ok(never) => match never {},
        Err(e) => {
            println!("fluid loader: {e}");
            uefi::LOAD_ERROR
        }
    }
}

/// Everything the substrate needs that is known before ExitBootServices.
struct Prepared {
    entry: u64,
    root: u64,
    kernel_phys: u64,
    kernel_virt: u64,
    kernel_size: u64,
    direct_map_size: u64,
    acpi_rsdp: u64,
    framebuffer: boot_abi::Framebuffer,
    map_buf: *mut u8,
    map_buf_size: usize,
    info_phys: u64,
    region_capacity: usize,
}

fn load(image: Handle, st: &SystemTable, bs: &BootServices) -> Result<core::convert::Infallible, LoaderError> {
    require_cpu_features()?;

    let file = read_kernel_file(image, bs)?;
    let elf = Elf::parse(file).map_err(LoaderError::Elf)?;
    let (vstart, vend) = elf.load_span();
    if vstart < boot_abi::KERNEL_BASE {
        return Err(LoaderError::Other("substrate is not linked in the top 2 GiB"));
    }
    let kernel_size = vend - vstart;
    let kernel_phys = allocate_pages(bs, UEFI_TYPE_KERNEL_IMAGE, kernel_size / PAGE_SIZE)?;
    // SAFETY: freshly allocated, identity-mapped pages of exactly this size.
    let kernel = unsafe { core::slice::from_raw_parts_mut(kernel_phys as *mut u8, kernel_size as usize) };
    kernel.fill(0);
    for seg in elf.load_segments() {
        let off = (seg.vaddr - vstart) as usize;
        let data = elf.segment_data(&seg);
        kernel[off..off + data.len()].copy_from_slice(data);
    }
    println!("  substrate: {} KiB at phys {kernel_phys:#x}, entry {:#x}", kernel_size / 1024, elf.entry);

    let stack_phys = allocate_pages(bs, UEFI_TYPE_BOOT_DATA, boot_abi::BOOT_STACK_SIZE / PAGE_SIZE)?;

    // Size the direct map from the RAM in the current memory map, and cover
    // at least 4 GiB so the usual MMIO hole (local APIC, IOAPIC, HPET,
    // flash) is included. Reserved and MMIO ranges above 4 GiB, such as the
    // 12 GiB HyperTransport hole QEMU reports just below 1 TiB, are left
    // out: mapping them would cost megabytes of page tables for nothing.
    let (map_size, desc_size) = memory_map_size(bs)?;
    let probe = allocate_pool(bs, map_size + 8 * desc_size)?;
    let mut probe_size = map_size + 8 * desc_size;
    let (mut key, mut dsize, mut dver) = (0usize, 0usize, 0u32);
    // SAFETY: buffer is `probe_size` bytes.
    check("GetMemoryMap", unsafe { (bs.get_memory_map)(&mut probe_size, probe, &mut key, &mut dsize, &mut dver) })?;
    let max_phys = descriptors(probe, probe_size, dsize)
        .filter(|d| is_ram(memmap::kind_from_uefi(d.memory_type)))
        .map(|d| d.physical_start + d.number_of_pages * PAGE_SIZE)
        .max()
        .unwrap_or(0);
    let direct_map_size = align_up(max_phys.max(4 * GIB), GIB);

    // Page tables come from one pre-allocated pool so nothing needs to be
    // allocated from the firmware while building them.
    let gib = direct_map_size / GIB;
    let pool_pages = 1 + gib.div_ceil(512) + gib + (kernel_size / PAGE_SIZE).div_ceil(512) + 32;
    let pool_phys = allocate_pages(bs, UEFI_TYPE_BOOT_DATA, pool_pages)?;
    let mut pool = Pool { next: pool_phys, end: pool_phys + pool_pages * PAGE_SIZE };
    let root = pool.alloc_table().ok_or(LoaderError::Other("page-table pool empty"))?;

    use flags::{NO_EXECUTE, WRITABLE};
    paging::map_range_2m(&mut pool, root, boot_abi::DIRECT_MAP_BASE, 0, direct_map_size, WRITABLE | NO_EXECUTE)
        .map_err(LoaderError::Map)?;
    for seg in elf.load_segments() {
        let mut page = align_down(seg.vaddr, PAGE_SIZE);
        let end = align_up(seg.vaddr + seg.mem_size, PAGE_SIZE);
        let f = (if seg.writable() { WRITABLE } else { 0 }) | (if seg.executable() { 0 } else { NO_EXECUTE });
        while page < end {
            paging::map(&mut pool, root, page, kernel_phys + (page - vstart), PageSize::Size4K, f)
                .map_err(LoaderError::Map)?;
            page += PAGE_SIZE;
        }
    }
    let stack_bottom = boot_abi::BOOT_STACK_TOP - boot_abi::BOOT_STACK_SIZE;
    for i in 0..boot_abi::BOOT_STACK_SIZE / PAGE_SIZE {
        let off = i * PAGE_SIZE;
        paging::map(&mut pool, root, stack_bottom + off, stack_phys + off, PageSize::Size4K, WRITABLE | NO_EXECUTE)
            .map_err(LoaderError::Map)?;
    }
    // Identity-map the loader image (read + execute) for the final jump.
    let li = loaded_image(image, bs)?;
    let img_start = align_down(li.image_base as u64, PAGE_SIZE);
    let img_end = align_up(li.image_base as u64 + li.image_size, PAGE_SIZE);
    let mut page = img_start;
    while page < img_end {
        paging::map(&mut pool, root, page, page, PageSize::Size4K, 0).map_err(LoaderError::Map)?;
        page += PAGE_SIZE;
    }
    println!("  page tables: {} KiB used, direct map {} GiB", (pool.next - pool_phys) / 1024, direct_map_size / GIB);

    let acpi_rsdp = find_rsdp(st);
    let framebuffer = find_framebuffer(st, bs);
    match framebuffer.usable() {
        true => println!(
            "  framebuffer: {}x{} at phys {:#x}, {} pixels per row",
            framebuffer.width, framebuffer.height, framebuffer.phys, framebuffer.stride
        ),
        false => println!("  framebuffer: none the substrate can use; its log goes to the serial port only"),
    }

    // Final buffers. Allocating them can split firmware entries, so leave
    // generous slack in the raw map buffer.
    let (map_size, desc_size) = memory_map_size(bs)?;
    let map_buf_size = map_size + 32 * desc_size;
    let map_buf = allocate_pool(bs, map_buf_size)?;
    let max_entries = map_buf_size / desc_size;
    // Output needs up to 2n entries; the unnormalised input needs n.
    let region_capacity = 2 * max_entries;
    let info_bytes = size_of::<BootInfo>() + (region_capacity + max_entries) * size_of::<MemoryRegion>();
    let info_phys = allocate_pages(bs, UEFI_TYPE_BOOT_DATA, (info_bytes as u64).div_ceil(PAGE_SIZE))?;

    let prepared = Prepared {
        entry: elf.entry,
        root,
        kernel_phys,
        kernel_virt: vstart,
        kernel_size,
        direct_map_size,
        acpi_rsdp,
        framebuffer,
        map_buf,
        map_buf_size,
        info_phys,
        region_capacity,
    };
    println!("  exiting boot services");
    exit_and_jump(image, bs, prepared)
}

/// Region kinds backed by RAM, which the direct map must cover.
fn is_ram(kind: RegionKind) -> bool {
    !matches!(kind, RegionKind::Mmio | RegionKind::Reserved | RegionKind::Unusable)
}

fn require_cpu_features() -> Result<(), LoaderError> {
    // CPUID leaf 0x8000_0001, EDX bit 20 = NX.
    let ext = core::arch::x86_64::__cpuid(0x8000_0001);
    if ext.edx & (1 << 20) == 0 {
        return Err(LoaderError::Other("CPU lacks the NX bit"));
    }
    Ok(())
}

fn allocate_pages(bs: &BootServices, memory_type: u32, pages: u64) -> Result<u64, LoaderError> {
    let mut addr = 0u64;
    // SAFETY: documented UEFI call.
    check("AllocatePages", unsafe {
        (bs.allocate_pages)(uefi::ALLOCATE_ANY_PAGES, memory_type, pages as usize, &mut addr)
    })?;
    Ok(addr)
}

fn allocate_pool(bs: &BootServices, size: usize) -> Result<*mut u8, LoaderError> {
    let mut p = ptr::null_mut();
    // SAFETY: documented UEFI call.
    check("AllocatePool", unsafe { (bs.allocate_pool)(uefi::LOADER_DATA, size, &mut p) })?;
    Ok(p)
}

/// Returns `(bytes needed for the map, descriptor size)`.
fn memory_map_size(bs: &BootServices) -> Result<(usize, usize), LoaderError> {
    let (mut size, mut key, mut dsize, mut dver) = (0usize, 0usize, 0usize, 0u32);
    // SAFETY: a zero-sized buffer is allowed and returns BUFFER_TOO_SMALL.
    let s = unsafe { (bs.get_memory_map)(&mut size, ptr::null_mut(), &mut key, &mut dsize, &mut dver) };
    if s != uefi::BUFFER_TOO_SMALL || dsize < size_of::<uefi::MemoryDescriptor>() {
        return Err(LoaderError::Uefi("GetMemoryMap (size query)", s));
    }
    Ok((size, dsize))
}

fn descriptors(buf: *const u8, size: usize, stride: usize) -> impl Iterator<Item = uefi::MemoryDescriptor> {
    (0..size / stride).map(move |i| {
        // SAFETY: the firmware filled `size` bytes with descriptors of `stride` bytes.
        unsafe { ptr::read_unaligned(buf.add(i * stride) as *const uefi::MemoryDescriptor) }
    })
}

fn loaded_image(image: Handle, bs: &BootServices) -> Result<&'static uefi::LoadedImage, LoaderError> {
    let mut li: *mut c_void = ptr::null_mut();
    // SAFETY: documented UEFI call; the protocol lives as long as the image.
    check("HandleProtocol(LoadedImage)", unsafe {
        (bs.handle_protocol)(image, &uefi::LOADED_IMAGE_PROTOCOL, &mut li)
    })?;
    // SAFETY: the firmware returned a valid protocol instance.
    Ok(unsafe { &*(li as *const uefi::LoadedImage) })
}

fn read_kernel_file(image: Handle, bs: &BootServices) -> Result<&'static [u8], LoaderError> {
    let li = loaded_image(image, bs)?;
    let mut sfs: *mut c_void = ptr::null_mut();
    // SAFETY: documented UEFI calls on firmware-provided protocol instances.
    unsafe {
        check(
            "HandleProtocol(SimpleFileSystem)",
            (bs.handle_protocol)(li.device_handle, &uefi::SIMPLE_FILE_SYSTEM_PROTOCOL, &mut sfs),
        )?;
        let sfs = sfs as *mut uefi::SimpleFileSystem;
        let mut root = ptr::null_mut();
        check("OpenVolume", ((*sfs).open_volume)(sfs, &mut root))?;
        let mut file = ptr::null_mut();
        check(
            "Open(\\fluid\\substrate.elf)",
            ((*root).open)(root, &mut file, KERNEL_PATH.as_ptr(), uefi::FILE_MODE_READ, 0),
        )?;
        // Seeking to u64::MAX moves to the end of the file.
        check("SetPosition(end)", ((*file).set_position)(file, u64::MAX))?;
        let mut size = 0u64;
        check("GetPosition", ((*file).get_position)(file, &mut size))?;
        check("SetPosition(0)", ((*file).set_position)(file, 0))?;
        let size = size as usize;
        let buf = allocate_pool(bs, size.max(1))?;
        let mut done = 0;
        while done < size {
            let mut chunk = size - done;
            check("Read", ((*file).read)(file, &mut chunk, buf.add(done)))?;
            if chunk == 0 {
                return Err(LoaderError::Other("substrate.elf ended early"));
            }
            done += chunk;
        }
        ((*file).close)(file);
        ((*root).close)(root);
        Ok(core::slice::from_raw_parts(buf, size))
    }
}

/// Up to 16 handles that carry `guid`.
fn handles_with(bs: &BootServices, guid: &uefi::Guid) -> ([Handle; 16], usize) {
    let mut out = [ptr::null_mut(); 16];
    let mut size = size_of_val(&out);
    // SAFETY: documented UEFI call; `out` holds `size` bytes.
    let s = unsafe { (bs.locate_handle)(uefi::BY_PROTOCOL, guid, ptr::null(), &mut size, out.as_mut_ptr()) };
    if s != uefi::SUCCESS {
        return (out, 0);
    }
    (out, size / size_of::<Handle>())
}

/// Apple firmware shows text only after its ConsoleControl protocol is
/// switched to text mode (rEFInd does the same). Other firmware does not
/// have the protocol, and this does nothing.
fn apple_text_mode(bs: &BootServices) {
    let (handles, n) = handles_with(bs, &uefi::CONSOLE_CONTROL_PROTOCOL);
    for &h in &handles[..n] {
        let mut cc: *mut core::ffi::c_void = ptr::null_mut();
        // SAFETY: documented UEFI call; the protocol stays installed.
        if unsafe { (bs.handle_protocol)(h, &uefi::CONSOLE_CONTROL_PROTOCOL, &mut cc) } == uefi::SUCCESS
            && !cc.is_null()
        {
            let cc = cc.cast::<uefi::ConsoleControl>();
            // SAFETY: a ConsoleControl instance from the firmware.
            unsafe { ((*cc).set_mode)(cc, 0) };
            return;
        }
    }
}

/// The framebuffer the firmware set up: the graphics output on the console
/// handle first (what is on screen), then any other.
fn find_framebuffer(st: &SystemTable, bs: &BootServices) -> boot_abi::Framebuffer {
    let (others, n) = handles_with(bs, &uefi::GRAPHICS_OUTPUT_PROTOCOL);
    let candidates = core::iter::once(st.console_out_handle).chain(others[..n].iter().copied());
    for h in candidates.filter(|h| !h.is_null()) {
        let mut gop: *mut core::ffi::c_void = ptr::null_mut();
        // SAFETY: documented UEFI call.
        if unsafe { (bs.handle_protocol)(h, &uefi::GRAPHICS_OUTPUT_PROTOCOL, &mut gop) } != uefi::SUCCESS
            || gop.is_null()
        {
            continue;
        }
        // SAFETY: a GraphicsOutput instance and its current mode, from the
        // firmware, valid until ExitBootServices (the values are copied).
        let fb = unsafe {
            let mode = &*(*gop.cast::<uefi::GraphicsOutput>()).mode;
            let info = &*mode.info;
            boot_abi::Framebuffer {
                phys: mode.frame_buffer_base,
                size: mode.frame_buffer_size as u64,
                width: info.horizontal_resolution,
                height: info.vertical_resolution,
                stride: info.pixels_per_scan_line,
                format: match info.pixel_format {
                    0 => boot_abi::Framebuffer::RGB,
                    1 => boot_abi::Framebuffer::BGR,
                    _ => 0,
                },
            }
        };
        if fb.usable() {
            return fb;
        }
    }
    boot_abi::Framebuffer::default()
}

fn find_rsdp(st: &SystemTable) -> u64 {
    // SAFETY: the firmware provides `number_of_table_entries` valid entries.
    let tables = unsafe { core::slice::from_raw_parts(st.configuration_table, st.number_of_table_entries) };
    let find = |g| tables.iter().find(|t| t.vendor_guid == g).map(|t| t.vendor_table as u64);
    find(uefi::ACPI_20_TABLE).or_else(|| find(uefi::ACPI_10_TABLE)).unwrap_or(0)
}

/// Bump allocator over the pre-allocated page-table pool. The firmware's
/// identity mapping is still active, so physical addresses are pointers.
struct Pool {
    next: u64,
    end: u64,
}

// SAFETY: every frame comes from a firmware allocation that only the page
// tables use, is zeroed before use, and is reachable through the identity map.
unsafe impl PhysAccess for Pool {
    fn table(&mut self, phys: u64) -> *mut u64 {
        phys as *mut u64
    }
    fn alloc_table(&mut self) -> Option<u64> {
        if self.next >= self.end {
            return None;
        }
        let f = self.next;
        self.next += PAGE_SIZE;
        // SAFETY: the frame is inside the pool and identity-mapped.
        unsafe { ptr::write_bytes(f as *mut u8, 0, PAGE_SIZE as usize) };
        Some(f)
    }
}

fn exit_and_jump(image: Handle, bs: &BootServices, p: Prepared) -> Result<core::convert::Infallible, LoaderError> {
    let mut dsize = 0usize;
    let mut size = 0usize;
    let mut exited = false;
    // The map key can go stale if the firmware allocates between the two
    // calls; the spec allows retrying GetMemoryMap + ExitBootServices.
    for _ in 0..4 {
        size = p.map_buf_size;
        let (mut key, mut dver) = (0usize, 0u32);
        // SAFETY: buffer is `map_buf_size` bytes.
        let s = unsafe { (bs.get_memory_map)(&mut size, p.map_buf, &mut key, &mut dsize, &mut dver) };
        check("GetMemoryMap (final)", s)?;
        // SAFETY: documented UEFI call.
        if unsafe { (bs.exit_boot_services)(image, key) } == uefi::SUCCESS {
            exited = true;
            break;
        }
    }
    if !exited {
        return Err(LoaderError::Other("ExitBootServices kept failing"));
    }
    console::disable();

    // From here on there is no firmware, no console and no way to report an
    // error except halting.
    let info_ptr = p.info_phys as *mut BootInfo;
    let regions_ptr = (p.info_phys as usize + size_of::<BootInfo>()) as *mut MemoryRegion;
    // SAFETY: the BootInfo allocation holds `region_capacity` output entries
    // followed by `region_capacity / 2` scratch entries, all identity-mapped.
    let (out, scratch) = unsafe {
        (
            core::slice::from_raw_parts_mut(regions_ptr, p.region_capacity),
            core::slice::from_raw_parts_mut(regions_ptr.add(p.region_capacity), p.region_capacity / 2),
        )
    };
    let mut n_in = 0;
    for d in descriptors(p.map_buf, size, dsize) {
        if n_in == scratch.len() {
            halt();
        }
        scratch[n_in] = MemoryRegion::new(d.physical_start, d.number_of_pages, memmap::kind_from_uefi(d.memory_type));
        n_in += 1;
    }
    let Ok(n) = memmap::normalise(&scratch[..n_in], out) else { halt() };
    debug_assert!(out[..n].iter().any(|r| r.kind() == RegionKind::KernelImage));

    let dm = boot_abi::DIRECT_MAP_BASE;
    let info = BootInfo {
        magic: boot_abi::BOOT_MAGIC,
        version: boot_abi::BOOT_ABI_VERSION,
        size: size_of::<BootInfo>() as u32,
        direct_map_base: dm,
        direct_map_size: p.direct_map_size,
        page_table_root: p.root,
        kernel_phys_base: p.kernel_phys,
        kernel_virt_base: p.kernel_virt,
        kernel_size: p.kernel_size,
        memory_map: (dm + regions_ptr as u64) as *const MemoryRegion,
        memory_map_len: n as u64,
        acpi_rsdp: p.acpi_rsdp,
        framebuffer: p.framebuffer,
    };
    // SAFETY: identity-mapped BootData allocation sized for a BootInfo.
    unsafe { info_ptr.write(info) };

    // SAFETY: the new tables map this code (identity), the stack and the
    // substrate; NX is supported (checked earlier) and enabled before the
    // switch so NX bits are not reserved. Nothing after `mov cr3` touches
    // memory except through the new tables.
    unsafe { jump(p.root, boot_abi::BOOT_STACK_TOP, p.entry, dm + p.info_phys) }
}

/// Switches to the substrate's page tables and stack and jumps to its entry.
///
/// # Safety
/// See the call site.
unsafe fn jump(root: u64, stack_top: u64, entry: u64, info: u64) -> ! {
    // SAFETY: forwarded from the caller. All inputs are pinned to registers
    // that `rdmsr`/`wrmsr` and the CR0 update do not touch.
    unsafe {
        core::arch::asm!(
            "cli",
            // Enable no-execute: IA32_EFER (0xC000_0080) |= NXE (bit 11).
            "mov ecx, 0xc0000080",
            "rdmsr",
            "or eax, 0x800",
            "wrmsr",
            // CR0.WP (bit 16): supervisor writes honour read-only pages.
            "mov rax, cr0",
            "bts rax, 16",
            "mov cr0, rax",
            "mov cr3, r8",
            "mov rsp, r9",
            "xor ebp, ebp",
            // A zero return address: the entry sees the stack exactly as if
            // it had been called, and backtraces stop here.
            "push 0",
            "jmp r10",
            in("r8") root,
            in("r9") stack_top,
            in("r10") entry,
            in("rdi") info,
            options(noreturn),
        )
    }
}

fn halt() -> ! {
    loop {
        // SAFETY: stops the CPU until the next interrupt (masked or not).
        unsafe { core::arch::asm!("cli; hlt", options(nomem, nostack)) };
    }
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    println!("fluid loader panic: {info}");
    halt()
}
