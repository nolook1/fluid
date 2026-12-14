# fluid

A from-scratch operating system built around a fluid-boundary kernel: a tiny
verified **substrate** enforces boundaries, and every driver, file system and
policy module is a **cell** whose isolation rung is chosen at runtime. The
design overview lives in the project's design doc; the interfaces the code
implements live in [`spec/`](spec/).

All code here is original. No code is copied or ported from other operating
systems or tutorials, and there are no third-party crates.

## Status

**Phase 0 (foundations): done.** The loader boots under UEFI in QEMU, loads
the substrate, and the substrate prints to serial, checks its boot contract
with ten in-kernel tests, and reports panics.

| Path | What |
| --- | --- |
| `crates/boot-abi` | boot contract: `BootInfo`, memory-map normalisation, ELF reader, page-table mapper (host-tested) |
| `crates/loader` | our UEFI loader with hand-written UEFI bindings (about 700 lines) |
| `crates/substrate` | the substrate: entry, serial console, GDT/TSS/IDT and exception reporting, frame allocator, in-kernel tests |
| `crates/substrate-core` | the substrate's pure data structures (frame bitmap so far), host-tested and ready for model checking |
| `xtask` | build / run / test / debug tool, standard library only |
| `spec/boot-protocol.md` | loader → substrate contract (implemented) |
| `spec/substrate-interface.md` | substrate interface v0 (draft, Phase 1 target) |

## Requirements

- Rust via rustup (the exact toolchain is pinned in `rust-toolchain.toml`)
- `qemu-system-x86_64` and OVMF (`apt install qemu-system-x86 ovmf`)
- `gdb` for debugging

## Commands

```sh
cargo xtask run           # boot in QEMU, serial console on stdio (quit: Ctrl-A X)
cargo xtask test          # host unit tests + in-kernel tests + panic-path test
cargo xtask gdb           # boot paused, attach GDB, stop at substrate::kmain
cargo xtask repro         # build from two directories, check byte-identical output
cargo xtask ci            # everything CI runs
```

## Licence

[Mozilla Public License 2.0](LICENSE). Changes to fluid's own files must stay
open under the MPL; the files can be combined with code under other licences,
including proprietary drivers and applications, in a larger work.
