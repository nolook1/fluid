# Used by `cargo xtask gdb`. QEMU is paused at reset with a stub on :1234.
set pagination off
set disassembly-flavor intel
target remote localhost:1234
# Hardware breakpoint: the substrate is not in memory until the loader runs,
# so a software breakpoint written now would be overwritten.
hbreak substrate::kmain
continue
