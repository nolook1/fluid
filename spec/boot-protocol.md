# Boot protocol v1

Status: implemented (Phase 0). Source of truth for `crates/boot-abi`.

This is the contract between the fluid UEFI loader and the substrate. It is
deliberately small: everything the substrate needs to take over the machine,
nothing it could come to depend on by accident.

## Boot volume layout

| Path | Contents |
| --- | --- |
| `\EFI\BOOT\BOOTX64.EFI` | the loader (PE32+, UEFI application) |
| `\fluid\substrate.elf` | the substrate (ELF64, x86-64, `ET_EXEC`) |

The loader reads the substrate from the same volume it was started from.
Keeping the substrate a separate file (not embedded in the loader) is what
will let a later phase replace the substrate without rebuilding the loader.

## Substrate image requirements

- ELF64, little-endian, x86-64, `ET_EXEC`, statically linked, no relocations.
- Every `PT_LOAD` segment lies at or above `KERNEL_BASE = 0xffff_ffff_8000_0000`.
- `p_vaddr ≡ p_offset (mod 4096)`, `p_filesz ≤ p_memsz`.
- No two segments share a page (the loader maps each page once and refuses
  overlaps).
- Permissions come from `p_flags`: `W` → writable, no `X` → no-execute. A
  segment must not be both `W` and `X` (checked by the in-kernel test
  `image_is_write_xor_execute`).

## Machine state at substrate entry

| Item | State |
| --- | --- |
| Mode | 64-bit long mode, CPL 0 |
| Interrupts | masked (`cli`); IDT and GDT still the firmware's, and **no longer mapped** |
| `rdi` | virtual address of `BootInfo` (inside the direct map) |
| `rsp` | `BOOT_STACK_TOP - 8`, holding a zero return address |
| `rbp` | 0 |
| `CR3` | loader-built PML4 (`BootInfo.page_table_root`) |
| `EFER.NXE` | set |
| `CR0.WP` | set |
| Boot services | exited; runtime services not set up (no `SetVirtualAddressMap`) |

Consequence of the GDT/IDT row: until the substrate installs its own GDT and
IDT, it must not reload segment registers, enable interrupts, or fault. Any
exception before then is a triple fault (QEMU resets; with `-no-reboot` it
exits). The substrate installs its own GDT, TSS and IDT right after the serial
console, so this window is a few hundred instructions long.

## Virtual address space at entry

| Range | Maps | Permissions | Page size |
| --- | --- | --- | --- |
| `DIRECT_MAP_BASE` + `[0, direct_map_size)` | physical `[0, direct_map_size)` | R W NX | 2 MiB |
| substrate segments (≥ `KERNEL_BASE`) | the image block | per segment | 4 KiB |
| `[BOOT_STACK_TOP - 64 KiB, BOOT_STACK_TOP)` | boot stack | R W NX | 4 KiB |
| `BOOT_STACK_TOP - 68 KiB` | nothing (guard page) | — | — |
| loader image, identity-mapped | the loader | R X | 4 KiB |
| everything else | unmapped | — | — |

`DIRECT_MAP_BASE = 0xffff_8000_0000_0000`, `BOOT_STACK_TOP = KERNEL_BASE - 1 MiB`.
No page is user-accessible.

`direct_map_size` is the end of the highest RAM-like region (anything except
`Mmio`, `Reserved`, `Unusable`), rounded up to 1 GiB, and at least 4 GiB so the
legacy MMIO hole is covered. Reserved or MMIO ranges above that are not
mapped; drivers will map device memory explicitly with the right cache type.

The loader identity mapping exists only so the final jump survives the
`CR3` switch. The substrate drops it (Phase 1).

## `BootInfo` (version 2)

All fields are little-endian, `repr(C)`; see `crates/boot-abi/src/lib.rs`.

| Field | Meaning |
| --- | --- |
| `magic` | `"FLUIDBT0"` as a little-endian `u64` |
| `version` | `2` (version 1 had no `framebuffer`) |
| `size` | `size_of::<BootInfo>()`; the substrate rejects mismatches |
| `direct_map_base`, `direct_map_size` | as above |
| `page_table_root` | physical address of the PML4 |
| `kernel_phys_base`, `kernel_virt_base`, `kernel_size` | the image block: one physically contiguous, page-aligned allocation mapped at the lowest segment page |
| `memory_map`, `memory_map_len` | direct-map pointer to the normalised memory map |
| `acpi_rsdp` | physical address of the ACPI 2.0 RSDP (1.0 as fallback), or 0 |
| `framebuffer` | the firmware's linear framebuffer (UEFI GOP): physical address, size in bytes, width, height, stride in pixels, and pixel format (1: red byte first, 2: blue byte first); all zero if there is none the substrate can use. The substrate draws its boot log there (`fbcon`) until a driver cell is given the display |

The loader finds the framebuffer on the console's handle first, then on
any handle with the graphics output protocol. On Apple firmware it first
switches Apple's ConsoleControl protocol to text mode, without which Mac
firmware shows no text output.

The substrate validates `magic`, `version` and `size` before reading anything
else, and panics on mismatch.

## Memory map

Each entry is `{ base: u64, pages: u64, kind: u32, reserved: u32 }` (24 bytes).
The map is normalised by `boot_abi::memmap::normalise`, which guarantees:

1. sorted by `base`, entries non-empty and page-aligned;
2. entries do not overlap;
3. touching entries of the same kind are merged;
4. exactly the pages some firmware entry described are covered;
5. where firmware entries overlap, the stricter kind wins, so reserved memory
   never becomes usable (strictness: `Usable` < `LoaderReclaimable` < all others).

These properties are tested exhaustively for small layouts on the host and
re-checked on the real map at boot.

| Kind | Value | May the substrate reuse it? |
| --- | --- | --- |
| `Usable` | 1 | yes |
| `LoaderReclaimable` | 2 | after it has its own GDT, IDT and stack, and dropped the identity map |
| `BootData` | 3 | after it has replaced the page tables and stack and copied what it needs from `BootInfo` |
| `KernelImage` | 4 | never |
| `AcpiReclaimable` | 5 | after ACPI tables are parsed |
| `AcpiNvs` | 6 | never |
| `RuntimeServices` | 7 | never |
| `Mmio` | 8 | never (device memory) |
| `Persistent` | 9 | not by the substrate's allocator |
| `Unusable` | 10 | never |
| `Reserved` | 11 | never; also the decoding of any unknown value |

The loader tags its own allocations with OS-defined UEFI memory types
`0x8000_0001` (substrate image) and `0x8000_0002` (page tables, boot info,
boot stack), which is how they appear as `KernelImage` and `BootData`.

## Versioning

Any change to the layout of `BootInfo` or `MemoryRegion`, or to the machine
state above, bumps `BOOT_ABI_VERSION`. The loader and substrate are built from
the same tree, so a mismatch means a stale file on the boot volume.
