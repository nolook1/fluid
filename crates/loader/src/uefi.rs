// SPDX-License-Identifier: MPL-2.0
//! The small slice of the UEFI 2.x interface the loader needs, declared by
//! hand from the specification. Unused table slots are kept as `usize` so
//! the layout matches without declaring every function type.

#![allow(dead_code)]

use core::ffi::c_void;

pub type Handle = *mut c_void;
pub type Status = usize;

const ERROR_BIT: usize = 1 << (usize::BITS - 1);
pub const SUCCESS: Status = 0;
pub const LOAD_ERROR: Status = ERROR_BIT | 1;
pub const INVALID_PARAMETER: Status = ERROR_BIT | 2;
pub const BUFFER_TOO_SMALL: Status = ERROR_BIT | 5;

/// `EFI_ALLOCATE_TYPE::AllocateAnyPages`.
pub const ALLOCATE_ANY_PAGES: u32 = 0;
/// `EFI_MEMORY_TYPE::EfiLoaderData`.
pub const LOADER_DATA: u32 = 2;

pub const FILE_MODE_READ: u64 = 1;

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Guid {
    pub a: u32,
    pub b: u16,
    pub c: u16,
    pub d: [u8; 8],
}

pub const LOADED_IMAGE_PROTOCOL: Guid =
    Guid { a: 0x5b1b_31a1, b: 0x9562, c: 0x11d2, d: [0x8e, 0x3f, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b] };
pub const SIMPLE_FILE_SYSTEM_PROTOCOL: Guid =
    Guid { a: 0x964e_5b22, b: 0x6459, c: 0x11d2, d: [0x8e, 0x39, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b] };
pub const ACPI_20_TABLE: Guid =
    Guid { a: 0x8868_e871, b: 0xe4f1, c: 0x11d3, d: [0xbc, 0xb2, 0x08, 0x00, 0x20, 0x0c, 0x9a, 0x66] };
pub const ACPI_10_TABLE: Guid =
    Guid { a: 0xeb9d_2d30, b: 0x2d88, c: 0x11d3, d: [0x9a, 0x16, 0x00, 0x90, 0x27, 0x3f, 0xc1, 0x4d] };

pub const GRAPHICS_OUTPUT_PROTOCOL: Guid =
    Guid { a: 0x9042_a9de, b: 0x23dc, c: 0x4a38, d: [0x96, 0xfb, 0x7a, 0xde, 0xd0, 0x80, 0x51, 0x6a] };
/// Apple's (and early Intel EFI's) console-control protocol: Mac firmware
/// shows text output only after it is switched to text mode. Not in the
/// UEFI specification; the GUID and layout are the ones Apple firmware
/// installs.
pub const CONSOLE_CONTROL_PROTOCOL: Guid =
    Guid { a: 0xf42f_7782, b: 0x012e, c: 0x4c12, d: [0x99, 0x56, 0x49, 0xf9, 0x43, 0x04, 0xf7, 0x21] };

/// `EFI_LOCATE_SEARCH_TYPE::ByProtocol`.
pub const BY_PROTOCOL: u32 = 2;

#[repr(C)]
pub struct GraphicsOutput {
    query_mode: usize,
    set_mode: usize,
    blt: usize,
    pub mode: *const GraphicsMode,
}

#[repr(C)]
pub struct GraphicsMode {
    pub max_mode: u32,
    pub mode: u32,
    pub info: *const GraphicsModeInfo,
    pub size_of_info: usize,
    pub frame_buffer_base: u64,
    pub frame_buffer_size: usize,
}

#[repr(C)]
pub struct GraphicsModeInfo {
    pub version: u32,
    pub horizontal_resolution: u32,
    pub vertical_resolution: u32,
    /// 0: red byte first, 1: blue byte first, 2: bit mask, 3: no
    /// framebuffer (Blt only).
    pub pixel_format: u32,
    pub pixel_information: [u32; 4],
    pub pixels_per_scan_line: u32,
}

#[repr(C)]
pub struct ConsoleControl {
    get_mode: usize,
    /// 0: text, 1: graphics.
    pub set_mode: unsafe extern "efiapi" fn(*mut ConsoleControl, u32) -> Status,
    lock_std_in: usize,
}

#[repr(C)]
pub struct TableHeader {
    pub signature: u64,
    pub revision: u32,
    pub header_size: u32,
    pub crc32: u32,
    pub reserved: u32,
}

#[repr(C)]
pub struct SystemTable {
    pub hdr: TableHeader,
    pub firmware_vendor: *const u16,
    pub firmware_revision: u32,
    pub console_in_handle: Handle,
    pub con_in: *mut c_void,
    pub console_out_handle: Handle,
    pub con_out: *mut SimpleTextOutput,
    pub standard_error_handle: Handle,
    pub std_err: *mut SimpleTextOutput,
    pub runtime_services: *mut c_void,
    pub boot_services: *mut BootServices,
    pub number_of_table_entries: usize,
    pub configuration_table: *const ConfigurationTable,
}

#[repr(C)]
pub struct ConfigurationTable {
    pub vendor_guid: Guid,
    pub vendor_table: *mut c_void,
}

#[repr(C)]
pub struct SimpleTextOutput {
    pub reset: usize,
    pub output_string: unsafe extern "efiapi" fn(*mut SimpleTextOutput, *const u16) -> Status,
    // Remaining members are not used.
}

#[repr(C)]
pub struct BootServices {
    pub hdr: TableHeader,
    raise_tpl: usize,
    restore_tpl: usize,
    pub allocate_pages: unsafe extern "efiapi" fn(u32, u32, usize, *mut u64) -> Status,
    pub free_pages: unsafe extern "efiapi" fn(u64, usize) -> Status,
    pub get_memory_map: unsafe extern "efiapi" fn(*mut usize, *mut u8, *mut usize, *mut usize, *mut u32) -> Status,
    pub allocate_pool: unsafe extern "efiapi" fn(u32, usize, *mut *mut u8) -> Status,
    pub free_pool: unsafe extern "efiapi" fn(*mut u8) -> Status,
    create_event: usize,
    set_timer: usize,
    wait_for_event: usize,
    signal_event: usize,
    close_event: usize,
    check_event: usize,
    install_protocol_interface: usize,
    reinstall_protocol_interface: usize,
    uninstall_protocol_interface: usize,
    pub handle_protocol: unsafe extern "efiapi" fn(Handle, *const Guid, *mut *mut c_void) -> Status,
    reserved: usize,
    register_protocol_notify: usize,
    pub locate_handle: unsafe extern "efiapi" fn(u32, *const Guid, *const c_void, *mut usize, *mut Handle) -> Status,
    locate_device_path: usize,
    install_configuration_table: usize,
    load_image: usize,
    start_image: usize,
    exit: usize,
    unload_image: usize,
    pub exit_boot_services: unsafe extern "efiapi" fn(Handle, usize) -> Status,
    get_next_monotonic_count: usize,
    pub stall: unsafe extern "efiapi" fn(usize) -> Status,
    pub set_watchdog_timer: unsafe extern "efiapi" fn(usize, u64, usize, *const u16) -> Status,
    // Remaining members are not used.
}

#[repr(C)]
pub struct LoadedImage {
    pub revision: u32,
    pub parent_handle: Handle,
    pub system_table: *mut SystemTable,
    pub device_handle: Handle,
    pub file_path: *mut c_void,
    pub reserved: *mut c_void,
    pub load_options_size: u32,
    pub load_options: *mut c_void,
    pub image_base: *mut c_void,
    pub image_size: u64,
    pub image_code_type: u32,
    pub image_data_type: u32,
    pub unload: usize,
}

#[repr(C)]
pub struct SimpleFileSystem {
    pub revision: u64,
    pub open_volume: unsafe extern "efiapi" fn(*mut SimpleFileSystem, *mut *mut File) -> Status,
}

#[repr(C)]
pub struct File {
    pub revision: u64,
    pub open: unsafe extern "efiapi" fn(*mut File, *mut *mut File, *const u16, u64, u64) -> Status,
    pub close: unsafe extern "efiapi" fn(*mut File) -> Status,
    delete: usize,
    pub read: unsafe extern "efiapi" fn(*mut File, *mut usize, *mut u8) -> Status,
    write: usize,
    pub get_position: unsafe extern "efiapi" fn(*mut File, *mut u64) -> Status,
    pub set_position: unsafe extern "efiapi" fn(*mut File, u64) -> Status,
    // Remaining members are not used.
}

/// Layout of one `EFI_MEMORY_DESCRIPTOR`. The firmware may use a larger
/// stride than `size_of::<MemoryDescriptor>()`; always step by the
/// descriptor size `GetMemoryMap` returns.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MemoryDescriptor {
    pub memory_type: u32,
    pub physical_start: u64,
    pub virtual_start: u64,
    pub number_of_pages: u64,
    pub attribute: u64,
}

/// Converts an ASCII string literal to a NUL-terminated UTF-16 array at
/// compile time.
pub const fn ascii_to_utf16<const N: usize>(s: &str) -> [u16; N] {
    let bytes = s.as_bytes();
    assert!(bytes.len() + 1 == N, "length mismatch");
    let mut out = [0u16; N];
    let mut i = 0;
    while i < bytes.len() {
        assert!(bytes[i] < 0x80, "ASCII only");
        out[i] = bytes[i] as u16;
        i += 1;
    }
    out
}

/// `w!("text")` is a `&'static [u16]` holding "text" as NUL-terminated UTF-16.
macro_rules! w {
    ($s:literal) => {{
        const S: &str = $s;
        const A: [u16; S.len() + 1] = $crate::uefi::ascii_to_utf16(S);
        &A
    }};
}
pub(crate) use w;
