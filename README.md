# fluid

A from-scratch operating system built around a fluid-boundary kernel: a tiny
verified **substrate** enforces boundaries, and every driver, file system and
policy module is a **cell** whose isolation rung is chosen at runtime. The
design overview lives in the project's design doc; the interfaces the code
implements live in [`spec/`](spec/).

All code here is original. No code is copied or ported from other operating
systems or tutorials, and there are no third-party crates.

## Status

**Phase 0 (foundations): done.** UEFI boot in QEMU through our own loader,
serial console, panic handler, GDB, reproducible builds, CI.

**Phase 1 (minimal substrate): done**, with interrupt objects moved to
Phase 2 (see `spec/substrate-interface.md` §13). The substrate has its own
descriptor tables and page tables, a frame allocator, an APIC timer,
capabilities with derive and revoke, kernel objects carved from
user-provided memory, system calls, a preemptive round-robin scheduler and
IPC. The first user process, init, runs the user-mode test suite: a second
process talks to it through a badged endpoint, cannot use capabilities it
was not given, and faults when it touches memory it has no capability for.

| Path | What |
| --- | --- |
| `crates/boot-abi` | boot contract: `BootInfo`, memory-map normalisation, ELF reader, page-table mapper (host-tested) |
| `crates/loader` | our UEFI loader with hand-written UEFI bindings |
| `crates/substrate` | the substrate (privileged code) |
| `crates/substrate-core` | the substrate's pure data structures (frame bitmap, capability derivation tree) and the system-call ABI; host-tested and model-checked with Kani |
| `crates/init` | the first user process; for now the user-mode test suite |
| `xtask` | build / run / test / debug / verify tool, standard library only |
| `spec/boot-protocol.md` | loader → substrate contract |
| `spec/substrate-interface.md` | substrate interface v0.1 and its implementation status |

## Requirements

- Rust via rustup (the exact toolchain is pinned in `rust-toolchain.toml`)
- `qemu-system-x86_64` and OVMF (`apt install qemu-system-x86 ovmf`)
- `gdb` for debugging
- optional: Kani for `cargo xtask verify`

## Commands

```sh
cargo xtask run           # boot in QEMU, serial console on stdio (quit: Ctrl-A X)
cargo xtask test          # host unit tests + in-kernel tests + panic-path test
cargo xtask gdb           # boot paused, attach GDB, stop at substrate::kmain
cargo xtask repro         # build from two directories, check byte-identical output
cargo xtask size          # substrate line count against the 10,000-line budget
cargo xtask verify        # Kani model checks (needs `cargo install kani-verifier`)
cargo xtask ci            # everything CI runs
```

## Licence

[Mozilla Public License 2.0](LICENSE). Changes to fluid's own files must stay
open under the MPL; the files can be combined with code under other licences,
including proprietary drivers and applications, in a larger work.
