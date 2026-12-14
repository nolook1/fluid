/* SPDX-License-Identifier: MPL-2.0 */
/* Layout of a user program (init and every cell): three page-aligned
 * segments (text R+X, rodata R, data R+W), linked at 4 MiB. A cell's
 * manifest (.fluid_manifest, see rt::manifest!) is loaded with the rodata
 * and also covered by a PT_NOTE header so the supervisor can find it
 * without section headers. */
ENTRY(_start)

PHDRS
{
    text   PT_LOAD FLAGS(5);  /* R X */
    rodata PT_LOAD FLAGS(4);  /* R   */
    data   PT_LOAD FLAGS(6);  /* R W */
    manifest PT_NOTE FLAGS(4);
}

SECTIONS
{
    . = 0x400000;
    __image_start = .;

    .text : ALIGN(4K) {
        __text_start = .;
        *(.text.entry)
        *(.text .text.*)
        __text_end = .;
    } :text

    . = ALIGN(4K);
    .fluid_manifest : { KEEP(*(.fluid_manifest)) } :rodata :manifest
    .rodata : {
        __rodata_start = .;
        *(.rodata .rodata.*)
    } :rodata
    .eh_frame_hdr : { *(.eh_frame_hdr) } :rodata
    .eh_frame : { *(.eh_frame) } :rodata
    __rodata_end = .;

    . = ALIGN(4K);
    .data : {
        __data_start = .;
        *(.data .data.*)
        *(.got .got.*)
    } :data
    .bss : {
        *(.bss .bss.*)
        *(COMMON)
        __data_end = .;
    } :data

    . = ALIGN(4K);
    __image_end = .;

    /DISCARD/ : { *(.comment) *(.note .note.*) }
    /* Debug sections are not loaded; listed so orphan checking accepts them. */
    .debug_loc 0 : { *(.debug_loc) }
    .debug_abbrev 0 : { *(.debug_abbrev) }
    .debug_info 0 : { *(.debug_info) }
    .debug_aranges 0 : { *(.debug_aranges) }
    .debug_ranges 0 : { *(.debug_ranges) }
    .debug_str 0 : { *(.debug_str) }
    .debug_frame 0 : { *(.debug_frame) }
    .debug_line 0 : { *(.debug_line) }
    .debug_line_str 0 : { *(.debug_line_str) }
    .debug_rnglists 0 : { *(.debug_rnglists) }
    .debug_loclists 0 : { *(.debug_loclists) }
    .debug_addr 0 : { *(.debug_addr) }
    .debug_str_offsets 0 : { *(.debug_str_offsets) }
    .debug_pubnames 0 : { *(.debug_pubnames) }
    .debug_pubtypes 0 : { *(.debug_pubtypes) }
    .debug_gdb_scripts 0 : { *(.debug_gdb_scripts) }
    .symtab 0 : { *(.symtab) }
    .strtab 0 : { *(.strtab) }
    .shstrtab 0 : { *(.shstrtab) }
}
