# fluid

A from-scratch operating system built around a fluid-boundary kernel: a tiny
verified **substrate** enforces boundaries, and every driver, file system and
policy module is a **cell** whose isolation rung is chosen at runtime. The
design overview lives in the project's design doc; the interfaces the code
implements live in [`spec/`](spec/).

All code here is original. No code is copied or ported from other operating
systems or tutorials. Since 0.2.0 the apps are the one exception to "no
third-party crates": they are built with egui and AccessKit (59 crates in
all, from `cargo tree -p apps`), which run only inside app cells, outside
the trusted base. An app cell has no authority beyond its window and the
app-facing services its manifest names, so a bug in that code costs only
that app. The substrate, supervisor, drivers, compiler, system services
and system UI (compositor, file picker) have no third-party crates. The
other third-party input is font data: the DejaVu fonts in `assets/fonts`,
rasterised by our own code at build time for system UI and shared
read-only with the apps, whose egui parses them.

## Status

The current release is **0.3.0**, the desktop workflow: a hybrid window manager (dwm-style master and stack tiling or floating, per workspace, four workspaces, key bindings and mouse moves that can be changed in Settings), a clipboard that apps may use only when the user presses the keys for it, notifications drawn by the system under the sending app's real name, and a screen that follows the size of QEMU's window or stays at a resolution chosen in Settings. How it was built and measured is in [`docs/build-log-0.3.0.md`](docs/build-log-0.3.0.md). 0.2.0 was the app platform: apps are built with Rust's `std` (a fluid port, `std-fluid/`) and egui; Notes, Files, Monitor and Terminal are ported to it and Settings joins them; an accessibility service lets a screen reader read and drive both egui apps (through AccessKit) and the file picker; launcher entries come from app manifests. What it costs per app (about 2.5 MB of code and 3–4 MB of RAM each, against 60–130 KB and 0.6–1.4 MB for the 0.1.0 apps) and how it was built are in [`docs/build-log-0.2.0.md`](docs/build-log-0.2.0.md). 0.1.1 brought the recovery fixes of [`docs/build-log-0.1.1.md`](docs/build-log-0.1.1.md) (quarantine across clients, per-cell recovery from sandbox host faults, a timeout on the native-code cache load, a bounded outbox, fuller bug reports). Planned work, by version, is in [`ROADMAP.md`](ROADMAP.md), and the design in [`docs/design-overview.md`](docs/design-overview.md). The phases named below are how 0.1.0 was built; [`docs/build-log-0.1.0.md`](docs/build-log-0.1.0.md) has the details and measurements.

**Phase 0 (foundations): done.** UEFI boot in QEMU through our own loader,
serial console, panic handler, GDB, reproducible builds, CI.

**Phase 1 (minimal substrate): done.** Descriptor and page tables, frame
allocator, APIC timer, capabilities with derive and revoke, kernel objects
carved from user-provided memory, system calls, a preemptive scheduler and
IPC, checked from user mode by init's test suite.

**Phase 2 (cells and the address-space rung): done.** fluid boots to a
shell. Every service is a cell in its own address space, loaded by the
supervisor (init) from code plus a capability manifest, and holding only
what its manifest names:

```
console  ─┐
          ├── shell ── fs ── virtio-blk ── disk
net? ─────┤                      (IOMMU)
display? ─┘
```

The shell reads and writes files through the file-system cell, which uses
the virtio block driver cell; data survives a reboot. Interfaces are
declared once with `rt::interface!`, which generates a trait, an IPC client,
a server loop and per-operation replay markings for kernel undo. With VT-d
the substrate confines each driver's DMA to its own I/O space; the block
driver checks this at boot. Also: a virtio network cell (the shell's `net`
does an ARP exchange) and a framebuffer cell (the shell's `fb` draws a test
pattern; the compositor serves it since Phase 10). Limits and narrowings are in `spec/substrate-interface.md` §13.

**Phase 3 (kernel undo v1): done**, without the outbox. A crashed cell is
restarted from its image behind the same endpoint, or, if it keeps state
in memory, rolled back to a copy-on-write checkpoint taken after its last
request. Requests in flight are replayed or cleanly failed by their IDL
marking. `cargo xtask undo` crashes the block driver at random points
during file I/O (and an in-memory key-value cell between two related
updates) and checks that the shell never sees a failure; it reports the
recovery times. See `spec/cells.md` §4.

**Phase 4 (cell IR and the sandbox rung): done.** Cells can ship as our
own IR (`spec/ir.md`): a typed, bounds-checked format with a written
semantics, a reference interpreter, and a non-optimising x86-64 compiler
tested against it. A rustc backend of our own builds the cells' unchanged
Rust source (and `core`) into IR. At load time the supervisor compiles
it, vouches for the code with a `CodeSigning` capability (the substrate
only lets vouched code share an address space), and runs the cells
together in one sandbox host. Calls between IR cells there become direct
calls; calls to other cells still use IPC. See `spec/cells.md` §5.

**Before Phase 5: per-cell recovery in the sandbox.** A crashing IR cell
no longer takes the sandbox down: the supervisor rolls that cell alone
back to its copy-on-write checkpoint (or its initial state) and restarts
its thread, and a client whose direct call was interrupted replays or
fails the request as it would over IPC. IR cells can have heap pages.
`cargo xtask sandbox` runs the shell, console driver, key-value store,
ping and pinger as IR cells, crashes the key-value store at random
points during `kvtest`, crashes pinger, and crashes ping inside a direct
call, then checks the shell kept working and measures the crossing cost
of each rung.

**Phase 5 (placement and passports): done.** Requests carry a passport
(deadline and trace ID) that follows the work from cell to cell; the
scheduler runs the earliest deadline first within a priority, and
`trace COMMAND` in the shell prints every cell one request touched. A
placement policy cell moves cells between the address-space rung and the
sandbox while they run, by load and by crashes; the supervisor enforces
that third-party code stays behind a hardware boundary and cells with
secrets never share an address space. `cargo xtask placement` promotes
the key-value cell to the sandbox in the middle of a load test, demotes
it after two crashes, and checks that its table and every request
survived both moves. See `spec/cells.md` §6.

**Phase 6 (real hardware): in progress, parked.** fluid boots from a USB
stick on a 2017 MacBook Pro and shows its log on the built-in display
(see `docs/real-hardware.md`). The drivers for that machine (xHCI and USB
keyboards, NVMe read-only, USB Ethernet, hotplug) are still to do.

**Phase 7 (ECS policy layer): done.** `crates/ecs` is the policy layer's
entity-component system. A pager cell backs a workload's memory on
demand and reclaims frames with ECS systems that read the hardware's
accessed and dirty bits through frame capabilities (a new `page_bits`
call); `reclaim` in the shell (and `cargo xtask reclaim`) compares it with
a FIFO baseline under memory pressure: 35% fewer stalls, 81% fewer
write-backs, no page contents lost. The placement policy is now ECS
systems too, and replays its own journal to check its decisions are
deterministic. See `spec/cells.md` §7.

**Phase 8 (fused and memory-key rungs): done.** The fused rung: two IR
cells in the sandbox (`store` over `ramdisk`) are compiled so the client
calls the server directly, and they commit and roll back as one. `cargo
xtask fused` measures the storage path on each rung (fused is 1.63× one
cell in instructions, 3.5× faster than the sandbox rung; the rest waits on
the Phase 9 optimiser) and crashes the ramdisk inside fused calls (every
crash rolls back the group, no key is lost). The memory-key rung: on CPUs
with protection keys each sandboxed cell gets its own key, and `cargo
xtask keys` shows a planted compiler bug's stray stores into the host and
other cells being stopped, with only the offending cell rolled back (11%
more instructions on the sandbox path). See `spec/cells.md` §8 and §9.

**Phase 9 (optimising compiler and per-machine builds): done.** IR cells
are optimised (inlining, folding, dead code) and register-allocated, with
every allocation checked; only the validator, that checker and
instruction selection are trusted, because the optimiser's output is
validated again. Code is 155–223 KiB per cell (from 600–880) and the
fused rung is 1.43× one cell (from 1.63×). Lowering uses the CPU's own
extensions unless pinned. When an IR cell traps, the supervisor prints a
bug-report tuple; `cargo xtask bugreport` captures a planted
miscompilation on one QEMU CPU model and reproduces it, byte-identical
code included, on another from the tuple. Compiled code is cached and
signed with an HMAC key held in the TPM (`cargo xtask cache`, with
swtpm; a labelled per-boot fallback without a TPM). See `spec/ir.md` §6.

**Phase 10 (desktop and idle efficiency): desktop done, rest in
progress.** A compositor cell draws windows, a pointer and a launcher;
virtio keyboard and tablet driver cells use MSI-X; Notes and Monitor are
app cells started on demand from the launcher. The substrate's timer
stops when the processor is idle. `cargo xtask desktop` clicks the
launcher, types into Notes, and measures: 22 MiB of usable RAM in use
(81 MiB counting the substrate image and unreclaimed boot memory) and one
wakeup in 10 idle seconds, in QEMU. Passports carry energy budgets (CPU
time, charged across cells; `energy MS` in the shell). `desktop` in the shell starts it
(`cargo xtask run --window` shows it in a QEMU window). See `spec/cells.md` §10.

**Desktop and user space (stages D1–D6): D1 to D4 done.** Text is
anti-aliased, from DejaVu fonts that our own rasteriser
(`crates/fontgen`) turns into coverage atlases on the build machine, so
no font parser runs in the OS. The toolkit has a theme, buttons, text
fields, a wrapping editor, lists and toggles; windows have minimise and
close buttons and the top bar has a button per window. Apps are cells
marked `app=yes`: the supervisor refuses an app manifest that asks for
more than a window and app-facing services (checked by Kani), the
compositor labels each window with its cell's real name and takes input
only from drivers, and a closed app exits and gives its memory back.
`cargo xtask desktop` also runs a hostile test app and checks that
everything it tries is refused. Apps reach the user's files only
through the documents service: Notes opens and saves through a picker
that the service draws itself (marked as a system window), and gets a
handle to just the file the user chose; the Files app, which declares
`documents=yes`, can browse, make folders, rename and delete. The
Terminal runs `ush`, a user shell that has only the terminal app's
declared authority (the documents and memory figures), with `ls`, `cat`,
`echo`, `>` and `>>` and the rest. Windows of Notes, Files and Terminal
can be resized and maximised; an app takes memory for a larger window
only when it grows (the supervisor lends pages and takes them back when
the app stops), and the compositor draws each frame off-screen in bands,
so dragging no longer shows half-drawn windows. D5 (0.2.0): a Settings
app, a settings service with per-app storage, and apps on egui with an
accessibility service. 0.3.0: tiling and workspaces, the clipboard and
notifications services, and a screen sized to QEMU's window. See
`spec/cells.md` §10–15.

| Path | What |
| --- | --- |
| `crates/boot-abi` | boot contract: `BootInfo`, memory-map normalisation, ELF reader, page-table mapper (host-tested) |
| `crates/loader` | our UEFI loader with hand-written UEFI bindings |
| `crates/substrate` | the substrate (privileged code), including the VT-d IOMMU driver |
| `crates/substrate-core` | the substrate's pure data structures (frame bitmap, capability derivation tree) and the system-call ABI; host-tested and model-checked with Kani |
| `crates/sandbox-core` | the sandbox host's rules (allowed system calls, slot windows, pointer checks) as pure functions; host-tested and model-checked with Kani |
| `crates/wm` | the window manager's layout as ECS data: master-stack tiling, workspaces, floating windows, a shadow layout; host-tested and model-checked with Kani (0.3.0) |
| `crates/ecs` | the policy layer's entity-component system: packed columns, a conflict-free batch plan (model-checked with Kani), digests and deterministic replay; no allocation |
| `crates/rt` | user-mode runtime: system calls, messages, the cell ABI, `interface!`, the sandbox layout; an IR mode for cells built to IR |
| `crates/interfaces` | Console, Block, Fs, Net, Display, Kv, Ping, Bench, Pager, Pressure, Files, Access (with its tree format), Settings, Clipboard and Notify interfaces, and the desktop's key bindings |
| `crates/fontgen` | reads TrueType fonts and rasterises them into coverage atlases, on the build machine (host-tested) |
| `assets/fonts` | DejaVu Sans, Sans Bold and Sans Mono 2.37 (Bitstream Vera licence), font data only |
| `crates/fluidfs` | FLUIDFS0, the file-system format (host-tested; also used by xtask's mkfs) |
| `crates/cellir` | the cell IR: format, validator, reference interpreter, optimiser, checked register allocator, x86-64 compiler, SHA-256 (spec/ir.md) |
| `codegen` | the rustc backend that builds cells into cell IR (pinned nightly) |
| `crates/cells` | the system cells (`no_std`, no third-party crates): console, virtio-blk, virtio-net, compositor, virtio-keyboard, virtio-tablet, audio, kv, fs, documents (with the file picker), access, prefs (settings), clipboard, notify, ping, pinger, shell, the sandbox host, the placement policy, the pager, a memory-pressure workload, and the test-only intruder and reader |
| `crates/apps` | the app cells, built with `std` and egui (0.2.0): Notes, Monitor, Files, Terminal, Settings, and their platform layer (allocator, software renderer, input, AccessKit adapter) |
| `std-fluid` | the patch that adds fluid to the pinned toolchain's `std`, and the `fluid-app` target |
| `crates/init` | the first user process: the supervisor (loading, restart, checkpoints, compiling IR cells for the sandbox, the native-code cache and its TPM key), and the user-mode test suite in test builds |
| `xtask` | build / run / test / debug / verify tool; no third-party crates |
| `spec/boot-protocol.md` | loader → substrate contract |
| `spec/substrate-interface.md` | substrate interface v0.4 and its implementation status |
| `spec/cells.md` | cell format v0, the supervisor's grants, the IDL wire format, kernel undo, placement and the sandbox rung |
| `spec/ir.md` | the cell IR, its compiler and the rustc backend |
| `docs/real-hardware.md` | booting fluid from a USB stick on real hardware (first target: a 2017 MacBook Pro) |

## Requirements

- Rust via rustup (the exact toolchain is pinned in `rust-toolchain.toml`), and the
  rustc backend's pinned nightly: `cd codegen && rustup toolchain install`
- `qemu-system-x86_64` (8.2 or later, with `intel-iommu`) and OVMF (`apt install qemu-system-x86 ovmf`)
  on Linux; on macOS, QEMU from MacPorts (`sudo port install qemu`) or Homebrew (`brew install qemu`), whose
  bundled EDK2 firmware is found automatically (or set `OVMF_CODE` and `OVMF_VARS`)
- `patch`, to apply `std-fluid/std.patch` to the toolchain's `std` sources (the `rust-src` component, pinned in `rust-toolchain.toml`)
- `gdb` for debugging
- optional: Kani for `cargo xtask verify`
- optional: `swtpm` (`apt install swtpm`) for the TPM half of `cargo xtask cache`; without it that half is skipped

## Commands

```sh
cargo xtask run           # boot to the shell in QEMU, serial console on stdio (quit: Ctrl-A X); --window for the desktop (built optimised; add --debug for a debug build); the desktop takes the size of QEMU's window, so resize it to taste
cargo xtask test          # host unit tests, kernel and user tests, panic paths, cells, sandbox and undo tests
cargo xtask cells         # just the cells test: shell session, reboot, disk check, screenshot
cargo xtask sandbox       # just the sandbox test: five IR cells, per-cell recovery, crossing costs
cargo xtask placement     # just the Phase 5 test: live moves between rungs under load
cargo xtask undo          # just the kernel-undo test: crash injection during file I/O
cargo xtask bugreport     # Phase 9: a bug captured on one QEMU CPU model reproduces on another
cargo xtask cache         # Phase 9: the TPM-signed native-code cache (uses swtpm if installed); 0.1.1: load timeout
cargo xtask recovery      # 0.1.1: quarantine across clients, bug reports, outbox overflow, sandbox host faults
cargo xtask desktop       # Phase 10: the desktop, launcher, input, RAM in use and idle wakeups
cargo xtask apps          # 0.2.0: each egui app and Settings, first-frame times, settings on disk
cargo xtask access        # 0.2.0: a test screen reader saves and opens a file through the picker
cargo xtask workflow      # 0.3.0: tiling, bindings, clipboard, notifications, resizing QEMU's window, a fixed resolution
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
