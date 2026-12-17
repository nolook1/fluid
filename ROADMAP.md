# fluid roadmap

Planned work, by version. The design itself is in [`docs/design-overview.md`](docs/design-overview.md); this file says only what gets built and in which release.

**How versions work.** Before 1.0, a minor version (0.x.0) adds features and a patch version (0.x.y) fixes and hardens what is there without new features. Every release ends with tests that show it works, in CI under QEMU, and on real hardware once the drivers allow. Items group related work so it ships together; the order of versions follows the project's goals (security and stability first, then performance, then efficiency). Versions after the next two or three are rough and will move.

Numbers in brackets are item numbers, the same as in the roadmap spreadsheet.

## Released

### 0.1.0 (Dec 15, 2026)

The first version: everything built through Phases 0–10 and desktop stages D1–D4. How it was built and measured is in [`docs/build-log-0.1.0.md`](docs/build-log-0.1.0.md).

- UEFI loader and substrate: capabilities, IPC, preemptive scheduler, tickless idle, IOMMU (VT-d) confinement, MSI/MSI-X.
- Cells, the supervisor and interface stubs with replay markings; virtio console, block, network, sound and input drivers; a flat file system and a shell.
- Kernel undo: per-cell heaps, copy-on-write checkpoints, replay, an outbox for calls between cells and logged device effects, capped replays with per-client quarantine.
- The cell IR, its rustc backend, interpreter and optimising compiler with a checked register allocator; the sandbox, memory-key and fused rungs; live moves between rungs under a placement policy cell.
- Passports with deadlines, trace IDs and energy budgets; the ECS policy layer with page reclaim and placement as systems, and deterministic replay.
- Per-machine builds: CPU profiles, the bug-report tuple, a TPM-signed native-code cache on disk.
- First real-hardware boot: the boot log on a 2017 MacBook Pro's display.
- Desktop: compositor, anti-aliased fonts rasterised at build time, an in-house toolkit, apps with no ambient authority, documents service and trusted file picker, Notes, Files, Monitor, Terminal with `ush`, resizable windows that grow memory on demand, tear-free compositing and faster dragging.

### 0.1.1: Recovery fixes (Dec 15, 2026)

Fixes to kernel undo and recovery in what 0.1.0 already has. No new features. How each was fixed and tested is in [`docs/build-log-0.1.1.md`](docs/build-log-0.1.1.md).

- [1] Quarantine across clients: a request that crashes a cell deterministically is refused whichever client sends it, and the cell is demoted.
- [2] A fault in the sandbox host's own code recovers only the affected cell where possible, instead of restarting the whole sandbox.
- [3] Timeout while the native-code cache loads at boot, so a file system that never answers cannot stop the sandbox from starting.
- [4] Outbox log overflow: a request that makes more irreversible calls than the log holds fails cleanly instead of losing the oldest answers.
- [5] Capabilities a cell receives in a reply to its own call are dropped on rollback, like those received in the server loop.
- [6] Bug reports for a trap of a cell's own thread include the request, and a panic is reported with its message.
- [7] Fault-injection tests for each fix, added to CI.

### 0.2.0: App platform (Dec 15, 2026)

Apps move to egui. The apps from 0.1.0 are ported, and Settings joins them. How it was built and measured is in [`docs/build-log-0.2.0.md`](docs/build-log-0.2.0.md).

- [8] A `std` port for app cells (allocation, time, threads as far as egui needs them), or a patched toolkit if the port proves too large.
- [9] egui in app cells, with the event-driven repaint the idle target needs.
- [10] AccessKit: our platform adapter and an accessibility service cell.
- [11] Port Notes, Files, Monitor and Terminal to egui. System UI (compositor chrome, picker, prompts) keeps the in-house toolkit, which exports its own accessibility tree to the same service and takes actions from it. Test: a screen-reader client opens and saves a file through the picker.
- [12] Settings app (stage D5), with a settings service and per-app storage.
- [13] Launcher entries: apps registered by manifest instead of hard-coded buttons.
- [14] Measure what egui costs per app (code size, RAM, start time) against the 0.1.0 apps.
- [15] Update the README: egui and AccessKit are the first third-party crates, confined to app cells.

### 0.3.0: Desktop workflow (Dec 17, 2026)

The window manager and the desktop services an everyday desktop needs. How it was built and measured is in [`docs/build-log-0.3.0.md`](docs/build-log-0.3.0.md).

- [16] Hybrid window manager: per-workspace tiling or floating mode, dwm-style master-stack tiling, floating windows inside tiling workspaces, snap by dragging onto a tile.
- [17] Layout as ECS data in the policy layer; the compositor only takes rectangles. Shadow-policy test of a second layout against a recorded session.
- [18] Keyboard and mouse bindings with defaults in Settings; the "does not fit its tile" choice (float or refuse) as a setting.
- [19] Workspaces and switching between them.
- [20] Clipboard service: copy and paste between apps, granted by the user's action, never readable in the background.
- [21] Notifications service, drawn by the system with the sending app's name.
- [22] Stage D6, in part: RAM with every app open and idle wakeups measured in CI. Crash injection for every desktop cell moved to 0.3.1 ([95]).
- [94] The screen follows the size of QEMU's window (virtio-vga display events), or a resolution chosen in Settings; windows lay out again on a new size.

## Next

### 0.3.1: Desktop recovery

- [95] Stage D6, the rest: every desktop cell (compositor, documents, prefs, clipboard, notify, access, the input drivers) recovers from injected crashes, with a test for each in CI. The compositor's windows survive its restart.

### 0.4.0: Launcher and existing apps

Bringing a Rust app built elsewhere onto fluid as a standard app, and a launcher that scales to many apps. egui already runs in app cells with our CPU renderer (0.2.0), so this release is about what an existing app needs beyond that, not a new toolkit backend.

- [96] Launcher: the top bar shows only running apps; every app is in a launcher menu with a search box, opened from the top bar or by a keyboard shortcut (a binding in Settings, as in [18]). Search matches manifest titles. The menu is system UI in the in-house toolkit and exports its accessibility tree.
- [97] An eframe-compatible entry point (`eframe::App` and a `run_native`-style start), so an existing egui app builds for `fluid-app` with few changes. Window title, size and close come from the manifest and the compositor.
- [98] Timer service: an app can ask to be woken later, so egui's delayed repaints, animations and the blinking caret work without polling. Notifications ([21]) use it to time out.
- [99] More of `std` for app cells, mapped onto capabilities rather than ambient access: `SystemTime`, threads within the cell, and `std::fs` over the documents service, reaching only files and folders the user granted through the picker. Sockets come with the network stack in 0.5.0 ([104]).
- [100] Out-of-tree apps: build an app from its own repository against the `fluid-app` target and an SDK crate, and add it to an image with its manifest. Installing at runtime waits for local code signing ([81]).
- [101] Porting guide (`docs/porting-apps.md`): what moves unchanged, what changes (files, network, threads, `unsafe` and C dependencies), and a worked port of one existing egui app, kept as a CI test.
- [105] Bundled read-only app files: an app ships its assets (icons, fonts, themes, data) beside its code and reads them without a grant; they are mapped read-only and shared between instances.

### 0.5.0: Networking, file system and developer tools

Moved before graphics so ported apps can use the network and real folders, and so an IDE can run its tools. Everything here runs in QEMU (virtio-net and virtio-blk are there since 0.1.0).

- [68] TCP/IP stack cell and DNS, with per-app default-deny network access.
- [69] A real file system: directories, larger files and more entries than the flat FLUIDFS0.
- [104] Sockets and DNS in `std` for app cells, through the network stack's capabilities: an app reaches only the hosts or ports its grant allows, so a ported app's `std::net` code works without ambient network access.
- [106] TLS: rustls with a pure-Rust crypto provider and a system set of root certificates, so an app gets HTTPS without C code in its cell.
- [107] Child cells with I/O channels: `std::process::Command` launches another fluid program as a cell connected to its parent by stdin, stdout and stderr channels. The child gets only the capabilities the parent passes on, never more than the parent holds. This is what an IDE's terminal, tools, language server and plugins need. Only fluid programs can be launched; Linux binaries need [109].
- [108] Native git through gitoxide (`gix`, pure Rust, in process): clone, fetch, status, diff and commit, over the network stack and TLS. gitoxide does not yet push or merge; until it does, those go through [109], and we follow or contribute to upstream.
- [109] Remote toolchain: cargo, rustc and git push run on a build host the user names, reached over TLS, with sources synced and results returned. A local Linux dev VM follows in 0.13.0 ([111]). A native rustc needs LLVM (C++) or a rustc built for fluid, which is after 1.0.

### 0.6.0: Graphics and gpui

The GPU cell and the graphics API, with software and virtual backends, and gpui apps on top of it.

- [33] GPU cell with a wgpu/WebGPU-semantics API, exposed through capabilities; command validation in the cell.
- [34] CPU rasteriser backend.
- [35] Compositor as a GPU client with the scanout capability.
- [36] egui apps drawing through the GPU cell.
- [37] virtio-gpu with Venus in QEMU.
- [38] Hostile-client tests: an app sending malformed or out-of-bounds commands is refused and cannot reach another app's buffers.
- [102] A fluid platform layer for gpui (windows, input, text, clipboard, timers, its task dispatcher), against a pinned gpui revision, since gpui's platform API is not stable outside Zed.
- [103] gpui's renderer on the GPU cell. gpui's Linux renderer now uses wgpu, so the work is a wgpu backend for the GPU cell; with the CPU rasteriser ([34]) gpui apps run without a GPU, slowly.
- [110] A Bevy platform plugin: windows, input with mouse capture and relative motion, and rendering through the GPU cell's wgpu backend, so Bevy games run under QEMU with virtio-gpu. Sound waits for audio mixing ([71]).

### 0.7.0: Isolation hardening

Closing the gaps that keep the memory-key rung from holding against hostile code, and shrinking what is trusted.

- [39] A separate host stack per thread on its own key, so a cell cannot corrupt host return addresses.
- [40] A trusted per-thread identity (an FS base set by the substrate), so a closing gate opens only the running cell's key.
- [41] Context pointers on a read-only key.
- [42] More cells than 15 keys allow (key sharing or virtualisation, as libmpk does).
- [43] Native cells sharing an address space (relocatable native cells and call gates), and Intel PKS for kernel mode.
- [44] Move the last slot translation (direct calls, attach-window bookkeeping) out of the sandbox host.
- [45] Tests and proofs for the supervisor's mechanism (loading, granting, restarts, rollbacks, the mover), not only its decisions.
- [46] Interrupt remapping, and AMD-Vi.

### 0.8.0: Kernel undo v2

The full outbox and recovery for everything that can crash.

- [47] Deferred device effects: packets, DMA and flushes released at commit, so `UNCERTAIN` becomes rare.
- [48] The outbox on the sandbox rung.
- [49] Checkpoints of device state.
- [50] Dirty-only checkpoints.
- [51] Generated migration serialisers (or whole-heap moves); capabilities move with a cell; several moves at once; drivers and cells without an endpoint can move.
- [52] Paged cells: a capability to only the paged window, and crashes back to kernel undo instead of the pager.
- [53] Withdraw debug output from rolled-back fused requests.

### 0.9.0: Multicore and memory

- [54] More than one CPU in the substrate (O4), with core scheduling across trust domains.
- [55] The ECS batch plan running across cores.
- [56] A substrate call that reads a frame or fails, so the compositor stays safe on multicore.
- [57] init receives every free run of RAM and the ACPI tables; boot memory is reclaimed.
- [58] The `Secret` mark (I7).
- [59] Compile on demand from the cache instead of dormant sandbox instances; stacks that grow on demand; dropping idle cells' code.
- [60] Energy budgets from energy counters (RAPL) instead of CPU time.

### 0.10.0: Compiler and performance

- [61] Translation validation for instruction selection.
- [62] Guard regions on the address-space rung to remove most bounds checks there.
- [63] Usage-profile collection, and re-optimisation at versioned points.
- [64] Cache the optimiser's output too, not only lowering.
- [65] Cut the fused call path's runtime layers towards "close to monolithic".
- [66] Frame handover on paths where measurements show copying matters (large file reads, networking).
- [67] A cache key that survives reboots on machines without a TPM (weaker, labelled).

### 0.11.0: Real hardware

The work parked in Phase 6. Target: the 2017 MacBook Pro. Moved after the QEMU-only releases, because development and testing happen in QEMU for now; the 0.1.0 boot on the MacBook Pro stays as it is.

- [23] Confirm the DMAR/VT-d table from Arch, and honour the firmware's reserved regions (RMRRs).
- [24] xHCI with USB HID keyboards and mice, devices plugged in at boot first.
- [25] Hotplug through the Thunderbolt xHCI controllers that firmware powers down.
- [26] NVMe, read-only (Apple's controller, one interrupt vector). The internal disk is never written.
- [27] USB Ethernet (CDC-ECM/NCM).
- [28] Optional: the built-in SPI keyboard and trackpad.
- [29] Device management as ECS systems.
- [30] Hardware-aware install to the USB stick with only the drivers this machine needs plus the fallback set.
- [31] The desktop running on the MacBook Pro, and the first real-hardware benchmarks (rung costs, `wrpkru` where a machine has keys, idle power).
- [32] A debug channel for real hardware (a log kept in memory across reboot, or USB debug).

### 0.12.0: Disks and audio

The hardware half of the old networking and storage release, after real hardware.

- [70] Writable NVMe on disks fluid owns, and an installer to an internal disk.
- [71] Audio: mixing several clients, microphone input, an HDA driver for the MacBook Pro.

### 0.13.0: Text and GPU drivers

- [72] cosmic-text integrated with egui (shaping, bidirectional text, font fallback).
- [73] A sandboxed font cell for user-installed fonts.
- [74] Real GPU drivers in a Linux driver VM behind the IOMMU, starting with the MacBook Pro's Intel and AMD GPUs.
- [75] NVIDIA (Turing and newer, GSP firmware only) through the driver VM; follow Nova and NVK for a native path.
- [76] Wi-Fi through a driver VM (the MacBook Pro's Broadcom chip).
- [111] A local Linux dev VM on the same VM host as the driver VMs, for cargo, rustc and full git, with the project folder shared through a capability rather than the whole disk.

### 0.14.0: Security hardening

- [77] Measured boot and full-disk encryption.
- [78] Trusted path for permission and password prompts.
- [79] Information-flow labels, expiring capabilities, per-app encrypted storage.
- [80] Side-channel policies (cache flushes for secret-holding cells, cache partitioning).
- [81] Local code signing, a transparency log and threshold signing for updates.
- [82] Hash-chained audit log from the replay record; behaviour baselines that demote cells.

### 1.0.0

Done when: fluid runs as a daily desktop on its first machine, the substrate interface is frozen, and an external security review and red-team exercise find no path from an untrusted cell to the substrate or to another cell's secrets.

## After 1.0

In order of value and dependency, one or two per minor version:

- [83] Transactional system state.
- [84] Shadow policies for scheduling, reclaim and layout.
- [85] Persistent resume.
- [86] Real-time partitions.
- [87] Queryable system.
- [88] Accelerator and remote placement.

## Throughout

These run alongside every version rather than in one.

- [89] Verification: model-check substrate invariants with every change; start full proofs of the substrate once its interface is frozen; mechanise the IR semantics.
- [90] Testing: fuzzers generated from interfaces, fault injection and differential testing in CI.
- [91] Security: threat modelling for every version.
- [92] Real hardware: measure on real machines alongside QEMU once drivers allow.
- [93] Documentation: keep the design overview, `spec/` and this roadmap current with each release.
