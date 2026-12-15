<!-- A copy of the project's design document ("Fluid-boundary kernel design overview"), kept with the code; the project file is the source of truth. This document holds the design only: planned work is in ROADMAP.md, and the record of how 0.1.0 was built is in docs/build-log-0.1.0.md. -->
# Fluid-boundary kernel: design overview

Dec 15, 2026 · @Sebastian

## Summary

The fluid-boundary kernel treats the isolation boundary between OS components as a runtime decision, not a fixed architecture. Monolithic, hybrid and microkernel designs each pick one boundary setting at design time; this design picks it per component, and changes it while the system runs, based on trust, traffic and behaviour.

The result aims to run like a monolithic kernel on hot paths, isolate like a microkernel wherever trust is low, recover from component crashes without a reboot, and idle at a few hundred MB of RAM. It is written in Rust on a tiny verified core, compiles itself to each machine from one shared intermediate representation, and structures its policy code as an entity-component system (ECS). The desktop follows the same rules: apps are cells with no ambient authority, window layout is policy, and the GPU is reached only through a cell that validates every command.

This document describes the design. What is planned and in which version is in the roadmap (`ROADMAP.md`); how version 0.1.0 was built and measured is in its build log.

## The problem

Every mainstream kernel trades speed against isolation once, for everything.

| Design | Examples | Strength | Weakness |
| --- | --- | --- | --- |
| Monolithic | Linux | Fast: components call each other directly | One buggy driver can crash or compromise the whole system |
| Hybrid | Windows NT, macOS XNU | Some isolation (user-mode drivers, DriverKit, VBS) | In practice mostly monolithic; isolation was traded away for speed |
| Microkernel | seL4, QNX, MINIX 3, Zircon | Crashing drivers restart; tiny verifiable core | Every request crosses process boundaries, which costs performance |

On top of the kernel, desktop OSes idle at roughly 2–4 GB of RAM. Much of that is cache (harmless), but much is always-on services, telemetry, web-engine UI and assistant features that run whether or not they are used. Install sizes are also inflated by drivers for hardware the machine will never have.

## Language: Rust, with minimal assembly

The OS is written in Rust, with a few hundred lines of assembly for boot entry, interrupt stubs and context switching.

- **No runtime or garbage collector.** Code compiles to bare metal with predictable memory use, like C.
- **Memory safety at compile time.** Memory-safety bugs make up roughly 70% of serious security flaws in large C/C++ codebases (Microsoft, Google Chrome). Rust's ownership model eliminates most of them at no runtime cost.
- **Explicit `unsafe`.** Page tables, MMIO and hardware access are fenced into small auditable blocks.
- **Not a security boundary on its own.** rustc has had soundness bugs, and Spectre ignores type safety. Rust makes trusted code reliable; isolation from code that may be hostile always comes from the sandbox IR or from hardware.
- **Our own code below the app layer.** The substrate, supervisor, drivers, IR compiler and system services are written for this project, with no third-party crates. Apps are the exception: the desktop toolkit (egui) and its accessibility library (AccessKit) are third-party crates that run inside app cells, outside the trusted base (see *Desktop and graphics*).

C was the alternative: simpler and more portable, but it offers no help with the bug class that matters most in a kernel.

## Kernel structure: substrate, cells and the isolation ladder

A tiny verified substrate enforces boundaries; everything else is a cell whose boundary is chosen at runtime.

&#91;embedded content: isolation ladder · 5 rungs over one verified substrate\]

Every cell runs on the same substrate; only the rung between cells changes, moving left as trust and traffic grow and right after faults or threats.

**Substrate.** The only privileged code: memory, capabilities, interrupts, boundary enforcement and fault recovery. Kept small enough (seL4 is about 10,000 lines) to be formally verified. It holds no drivers, file system or scheduling policy. Its interface is specified in `spec/substrate-interface.md`.

**Cells.** Every driver, file system, network stack, compositor and policy module is a cell: safe Rust shipped as a verified intermediate representation (IR), with a manifest of the capabilities it needs. Cells talk through typed interfaces, and their code does not know whether a call becomes a direct function call or a cross-boundary message. An interface is declared once; the declaration generates the client, the server loop and the replay marking of each operation.

**The isolation ladder.** For each pair of communicating cells the substrate picks a rung:

| Rung | Mechanism | Relative cost per call | Who gets it |
| --- | --- | --- | --- |
| Fused | Compiled together into direct calls; recovered as one group | \~0, monolithic speed (target) | Trusted, replayable, secret-free cells on hot paths |
| Sandbox | Shared address space; isolation enforced by the cell IR (bounds-checked, memory-safe by construction) | A few ns (target) | First-party, audited, secret-free cells |
| Memory-key isolated | Hardware protection keys (Intel PKU/PKS, ARM POE) on top of the IR's checks | Tens of cycles | Cells with some unsafe code; the minimum for third-party code |
| Address-space isolated | Separate process + IOMMU | Hundreds of cycles | Unverified, faulting or secret-holding cells |
| VM isolated | Tiny VM, possibly its own core | Highest | Closed-source vendor and legacy drivers |

**Why runtime placement.** The right boundary depends on facts only known at runtime:

- **Trust:** verified cells may fuse; unverified binaries never go above the address-space rung. Trust comes from how a cell was built and signed, never from its own manifest; a manifest can only ask for more isolation (for example by declaring that it holds secrets).
- **Traffic:** hot paths between trusted cells (NVMe → block layer → file system) are fused.
- **Faults:** a cell that crashes or misbehaves is demoted to stronger isolation.
- **Threat context:** an unknown USB device or untrusted network pushes exposed cells to stronger isolation.
- **Secrets:** cells holding keys stay isolated with cache flushes, to resist Spectre-style side channels.

**Policy and mechanism.** A placement policy is an ordinary cell. It reads a board the supervisor keeps (each cell's rung, trust, secrets, load and faults) and asks for moves; the supervisor checks every move against two invariants before carrying it out, so a bad policy costs speed, never safety:

1. Code that may be hostile is always behind a hardware boundary.
2. Secret-holding cells never share an address space with other cells.

A cell may fuse only if it is first-party, secret-free and checkpointed, and only with a server that has exactly one client. Inside a fused call the server may make no system call except debug output, so every external effect goes through the group's entry under the normal replay rules.

**Moving a cell.** A cell changes rung while it runs: its server loop saves its state between two requests, the supervisor tears down the old placement and starts the new one from that state, and requests that arrive meanwhile wait on the cell's endpoint (state transfer in the manner of MINIX 3's live update, applied to a change of boundary rather than of code).

**Bulk data.** Large data moves between cells by handing over the frame that holds it: the sender's capability moves to the receiver, as in Singularity's exchange heap. Data is not shared through a writable page, which would invite time-of-check-to-time-of-use bugs and make rollback harder. Handover pays only where data would otherwise be copied at a cell boundary, so it is applied where measurements show the copy matters.

**The compiler is trusted, and only its back end.** The safety of the fused and sandbox rungs assumes the IR compiler is correct, which makes it the most scrutinised component of the project. The rustc frontend and the IR optimiser produce IR that is validated again before lowering, so a bug in them gives wrong answers inside one cell but cannot reach outside it. The trusted part is the IR validator, the register-allocation checker and instruction selection. Checks in compiled code are never relaxed because a cell is trusted: placement may only change speed, so a bounds check is left out only where the compiler proves it cannot fail.

**The sandbox host and the memory-key rung.** IR cells on the sandbox rung run inside one host cell. The substrate, not the host, confines each sandboxed cell's capability slots to its own window, and the host's decisions (which calls a cell may make, how its pointers are confined) are pure functions with machine-checked proofs. On CPUs with protection keys each sandboxed cell gets its own key, so a miscompiled data access faults and rolls back only that cell. Compiled code is scanned so that it holds no instruction that changes keys or enters the kernel (`wrpkru`, `xrstor`, `syscall`, `sysenter`, `wr{fs,gs}base`) at any byte offset; the compiler pads such sequences away, and every key change in the host checks the value it wrote (as in ERIM). The rung is relied on against hostile code only once control-flow hijacks through the host's gates are closed as well (see *Risks*).

## Reliability: kernel undo

A crashing component usually causes a hiccup of milliseconds, not a system crash. Recovery is invisible to applications for cells whose requests are replayable.

- Each cell keeps its state in its own heap, with cheap copy-on-write checkpoints and a log of in-flight requests. A crashed cell is rolled back to its last checkpoint, or restarted from its initial state, and the requests in flight are replayed.
- **The recovery unit is the fused group.** A panic inside fused code can leave the caller's state half-updated, so the whole group is rolled back together, from a transaction boundary at the group's entry.
- **Replayability is declared in the interface.** Each operation is marked replayable, idempotent (safe to repeat) or irreversible. Cells with irreversible operations never fuse.
- **Exactly-once replay for irreversible requests.** Every irreversible request carries a request id. A cell with an outbox logs the answer of every irreversible call it makes while serving a request, in a page that survives its rollbacks and restarts, and a replay takes its answers from the log instead of sending them again. Calls a cell makes downstream carry ids derived from its own request's id, so the next cell recognises the replay too. A server without an outbox refuses a replayed irreversible request (`RESTARTED`).
- **Device effects.** A driver wraps each effect on its device in a logged operation: it records that the effect is in flight, runs it, and records its answer; a replay returns the logged answer without touching the device. If the driver crashed between the two records, nobody can know how much of the effect happened, so each operation declares what to do: repeat it when that is harmless (console output, network frames), or answer `UNCERTAIN` when it is not (sound, consumed input). Writing the same data to the same block twice leaves the disk as one write did, so block writes are simply replayable.
- **External effects wait in an outbox.** The goal is that packets, DMA transfers and disk flushes are released only when a request commits, so replay happens before anything leaves the machine and `UNCERTAIN` becomes rare. Logging around effects is the first step; deferring them is the full design.
- After recovery, the cell or group is demoted one rung.
- **A request that keeps crashing is quarantined, not replayed until it gives up.** Replays are capped, and a request that crashes the same cell deterministically is refused from then on (`QUARANTINED`), with the cell demoted.
- **Capabilities follow the checkpoint.** Capabilities and frames a cell received after its last commit are dropped when it is rolled back, so a rollback never leaves the cell holding something its restored state does not know about.
- **Checkpoints copy only what changed.** A commit or rollback touches only pages dirtied since the last checkpoint, not the cell's whole state. This requires that two requests never interleave inside one cell, so a call into a cell that is blocked halfway through a request waits for that request to finish.

The same per-cell state model allows live updates: a driver or file system can be replaced without rebooting.

## Drivers and per-machine compilation

The OS installs only what the machine needs, without becoming a unique, untestable build.

- **Hardware-aware install.** The installer detects the hardware and installs only the matching driver cells, plus a small always-present fallback set: UEFI framebuffer display, NVMe/AHCI storage, USB HID input, USB/Bluetooth audio and USB networking.
- **Live detection.** Hardware changes are detected live, not only at reboot, covering docks, dongles, USB Wi-Fi and eGPUs. Generic class drivers keep a new device working immediately; the user is asked whether to download its vendor driver.
- **Every driver behind the IOMMU.** Each driver cell's DMA is confined to its own I/O space. On a machine whose firmware publishes no IOMMU, the system says so loudly and runs in a degraded mode: only first-party drivers may use DMA, and nothing third-party that does DMA is loaded, because the invariant that hostile code stays behind a hardware boundary cannot hold for DMA.
- **An in-house cell IR.** A small typed IR with formal semantics (`spec/ir.md`), memory-safe by construction, with a reference interpreter as its executable specification. Cells are written in ordinary Rust and lowered to the IR by our own rustc code-generation backend. Each optimisation joins the trusted back end only together with translation validation for it; optimisations at the IR level stay outside the trusted base because their output is validated again.
- **Code becomes executable only through the supervisor.** Only the holder of the code-signing capability can ask the substrate to turn a read-only frame of compiled code into an executable one, and the substrate refuses writable frames.
- **One shared IR, compiled locally.** Everyone receives the same tested IR, so testing and security updates stay universal. The OS lowers only the needed cells to native code tuned for the exact CPU. Re-optimisation from usage profiles happens at defined, versioned points, and the unprofiled build is always available.
- **A signed native-code cache.** Compiled code is cached on disk, each entry signed with a key the TPM holds and never releases. The disk is outside what the supervisor trusts: an entry is parsed with checked lengths and used only if its signature checks out, so a forged or torn entry costs a compile, not wrong code. Without a TPM the key lives only for one boot and entries are not reused.
- **One machine profile, probed at boot.** CPU extensions, protection keys and the IOMMU are probed once; lowering uses the CPU profile, and rungs the hardware lacks are left out of placement, so hot paths never branch on missing features.
- **Reproducible.** Lowering is deterministic. A bug report carries the tuple (IR hash, compiler digest, CPU profile, optimisation profile), and built with the same compiler and pinned to the tuple, another machine produces byte-identical code and the same bug.
- **Legacy drivers.** Closed-source or existing Linux drivers run in a driver VM on the most isolated rung, behind the IOMMU. They work but cannot weaken the system, which gives vendors an incentive to ship verified cells. GPU drivers are the largest case; see *Desktop and graphics*.

This reduces install size and attack surface. It does not reduce RAM, since modern kernels already load only drivers for present hardware.

## Scheduling and idle cost

Work is scheduled by the deadline of the user action that caused it, and idle components cost almost nothing.

**Request passports.** Every request carries a passport: deadline, energy budget, capabilities and trace ID. It travels across every cell the work touches.

- A click's 8 ms frame deadline follows the work to the GPU, and every cell schedules by it. The scheduler runs the earliest deadline first within a priority.
- Background indexing carries a low-energy, no-deadline passport and runs only on efficiency cores when the system is idle.
- **Energy budgets travel with the request.** The substrate charges each thread's time to its current passport, and a reply hands what is left back to the caller, so one budget covers a request across cells. A request that has spent its budget keeps running as background work. Budgets are CPU time until the substrate reads energy counters (such as RAPL).
- End-to-end tracing comes for free: a slow click shows exactly where its time went.
- Placement changes that are not urgent (moving or re-fusing cells, re-lowering code) wait until no frame or input deadline is close, so they never land inside a latency-critical window.

**Idle means near zero.** Cells are event-driven, not threads: an idle cell has no running thread and wakes only when it is sent something. The substrate's timer runs only while a thread runs (tickless idle), and nothing on an idle desktop polls. Services and apps start on demand. Idle cells' code can be dropped and reloaded from the native-code cache, their stacks grow on demand, and their state can be compressed. The UI uses a native toolkit rather than embedded web engines. The target is a graphical desktop idling in roughly 200–400 MB.

## Policy layer: ECS

Everything above the substrate is structured as an entity-component system, giving one uniform model for OS policy and real speedups where the OS manages millions of similar objects.

Entities include cells, tasks, physical pages, connections, files, devices and windows. Components hold their data in packed arrays; systems are policy functions that query and update them.

| Area | Entities → components | Benefit |
| --- | --- | --- |
| Memory management | Pages → access bits, age, dirty, refcount | Faster reclaim sweeps over millions of pages; less stutter under memory pressure |
| Networking | Packets, connections → headers, timers, congestion state | Batch processing per stage, as in FD.io VPP |
| File system | Files → type, tags, owner, hash, last opened | Built-in instant queries; no separate indexing service |
| Compositor and window layout | Windows, workspaces, tiles → rectangle, mode, stacking, damage | Layout is swappable policy; cache-friendly hit-testing; smoother frames under load |
| Cell placement | Cells → rung, trust, traffic, fault history | Placement policy is one query-driven system |
| Scheduling, devices, power | Tasks, devices → passport, power state, IOMMU mappings | Uniform, extensible policy code |

A policy reaches the data it needs through capabilities, never through global tables. A pager, for example, reads the accessed and dirty bits only of the pages it backs, through a substrate call addressed by the frame capabilities it holds.

The ECS model also gives:

- **Cheap snapshots** of packed component tables, powering kernel undo, fast hibernate and process migration.
- **Deterministic replay** of policy systems for debugging: a policy step is a pure function of its state and its inputs, so a journal of inputs replays it exactly.
- **Automatic parallelism:** systems declare which components they read and write, so non-conflicting policy work runs across cores without hand-written locks (as Bevy does). The batch plan never puts two conflicting systems in one batch and keeps conflicting systems in their declared order.
- **Hot-swappable policy:** a reclaim, scheduling or window-layout system can be replaced at runtime.

ECS is kept out of single-object hot paths (syscall entry, interrupts, page faults, context switches) and out of the verified substrate, where its indirection and dynamic structure would cost speed and verifiability. Its systems should stay on bulk, uniform collections and avoid full scans as resident sets grow.

## Desktop and graphics

The desktop is built from the same parts as the rest of the system: apps are cells, layout is ECS policy, and the hardware sits behind driver cells.

**Apps have no ambient authority.** An app is a cell marked as an app. The supervisor refuses an app manifest that asks for hardware, kernel objects of its own, the right to launch cells, or any service beyond display, documents and settings; system information needs an explicit declaration. Files reach an app only as handles the user grants through a picker that a system service draws (the powerbox model of Capsicum and xdg-desktop-portal), held by the service per app. Managing the user's documents (browsing, renaming, deleting) needs its own declaration, which the service learns from the supervisor, not from the app. Only driver cells may send input events, so an app cannot type into another window. A window's title bar leads with the supervisor's name for the cell that owns it, and windows of system cells carry a mark apps cannot draw; this is a step towards the trusted path, not the trusted path itself. An app crash costs only its window. The terminal runs a user shell with exactly the terminal's own authority, so there is nothing like `sudo` to escalate to.

**Toolkit: egui, with AccessKit.** Apps draw with egui, an immediate-mode Rust toolkit, and expose an accessibility tree through AccessKit. egui repaints only when it has an event or asks for a frame, so an idle app stays asleep. AccessKit needs a platform adapter; ours carries each app's tree updates to an accessibility service cell over a typed interface, which a screen reader or other assistive tool reads with its own capability. egui and AccessKit are third-party crates and run inside each app's cell, outside the trusted base: a bug in them costs that app's window. Trusted system UI (the compositor's chrome and top bar, the file picker, permission prompts) keeps the small in-house toolkit, so the trusted base does not grow with egui. That toolkit exports its own accessibility tree to the same accessibility service, in the same tree format, and takes actions (focus, press, set text) back from it, so the picker and prompts are as readable to a screen reader as any app, without AccessKit in the trusted base.

**Text.** egui renders text with its own stack, which parses and rasterises fonts inside the app's cell (in safe Rust). Only fonts shipped with the system are given to apps, and a parser bug can crash only the app that hit it. Trusted system cells keep fonts rasterised at build time, so no font parser runs in the trusted base. User-installed fonts would be parsed in a sandboxed cell of their own. cosmic-text is the chosen text engine for full shaping, bidirectional text and font fallback across scripts, but its text stack replaces egui's own layout and glyph atlas, so integrating the two is deferred.

**Window management: hybrid tiling and floating.** Each workspace is in tiling or floating mode. Tiling is dwm-style master-stack: one master area and a stack beside it. Floating windows are allowed inside a tiling workspace, and dragging a window onto a tile snaps it in. The layout is ECS data in the policy layer, so it is swappable and testable as a shadow policy; the compositor only receives rectangles and never decides layout. Keyboard and mouse are both first-class, with default bindings in Settings. A window that cannot fit its tile (because of a minimum size) either floats or is refused, as a user setting; there is no overflow mode.

**Graphics: a GPU cell with WebGPU semantics.** Apps reach the GPU through an API with wgpu/WebGPU semantics, exposed by a GPU cell through capabilities. The GPU cell owns the hardware and validates every command before it reaches a driver, as a browser's GPU process does with WebGPU, so an app can never hand the GPU an unchecked command buffer or address. The compositor is an ordinary client with one extra capability: scanout. Backends come in this order:

1. A CPU rasteriser behind the same API, so every machine has a working path and the API is tested before any hardware driver exists.
2. virtio-gpu with Venus (Vulkan forwarded to the host) in QEMU.
3. Real hardware.

**GPU drivers.** Native vendor drivers first run in a driver VM on the most isolated rung, behind the IOMMU, with the GPU cell forwarding validated work to it. Drivers written as cells follow where the hardware is documented. For NVIDIA, the target is only GPUs that run GSP firmware (Turing and newer), where the kernel driver mostly talks to the firmware rather than programming the hardware directly. We follow Nova (NVIDIA's Rust kernel driver in Linux) and NVK (Mesa's Vulkan driver for NVIDIA) as the documented path, and use a Linux driver VM in the meantime. Older NVIDIA GPUs are not supported beyond the framebuffer.

## Extensions

Eight additions reuse the core mechanisms (checkpoints, ECS, typed cells, passports, replay); none needs a new core mechanism.

| Extension | What it does | Builds on |
| --- | --- | --- |
| Transactional system | Installs, driver changes, settings and updates are atomic transactions, rolled back instantly while running | Cell checkpoints, ECS snapshots |
| Persistent resume | The OS snapshots itself to disk in the background; power-on restores the last snapshot in about a second, and power loss costs seconds of work | Snapshots, per-machine native-code cache |
| Accelerator and remote placement | The same IR is lowered to SmartNIC/DPU, GPU or NPU; a remote rung lets running apps migrate between devices or borrow a remote GPU | Fluid boundary, location-independent typed interfaces |
| Shadow policies | New scheduling, reclaim or window-layout policies are replayed against recorded traces of the user's real workload and adopted only if they measurably win | Deterministic replay, hot-swappable ECS systems |
| No ambient authority | Apps start with zero access; permissions are expiring, revocable capabilities granted by user actions (a file picker grants one file) | Capabilities as ECS components, threat-context placement |
| Real-time partitions | Guaranteed CPU time and memory bandwidth for audio, VR, input or control loops, unaffected by background load | Passport deadlines, verified substrate |
| Energy budgets | Each app and service has a visible, cappable battery budget; placement prefers efficiency cores or offload on battery | Passport energy budgets, ECS accounting |
| Queryable system | One query language answers questions such as which cell used most energy today, or what made a click slow | ECS tables, passport trace IDs |

The three with the largest effect are the transactional system (instant rollback), shadow policies (tuning proven on the user's own workload, never unsafe) and no ambient authority (minimal, honest app permissions).

## Security

Security is layered so that each layer assumes the one above it has already failed: a bug in any single component should never become a full-system compromise.

| Layer | Measures | What it stops |
| --- | --- | --- |
| Hardware root of trust | Measured and verified boot from TPM / Pluton / Secure Enclave; total memory encryption; DMA ports disabled while locked | Boot-time rootkits, cold-boot and DMA attacks |
| Substrate | Formally verified for functional correctness, integrity and confidentiality (seL4-level proofs); syscall surface reduced to capability invocation and IPC | Kernel exploits, privilege escalation |
| Code and compilation | Rust everywhere; CHERI hardware capabilities where available as a second net under `unsafe`; a verified IR-to-native compiler (translation validation) whose trusted part is its back end only; only the supervisor can make code executable; the native cache signed by a TPM-held device key | Memory corruption, tampered local binaries |
| Isolation | Fluid boundary with IOMMU on every device; untrusted and vendor code never above the address-space rung; USB and Thunderbolt devices untrusted until accepted; compiled code scanned for key-changing and kernel-entry instructions | Driver exploits, BadUSB, malicious peripherals |
| Graphics | Apps never touch GPU hardware; every command validated by the GPU cell; vendor GPU drivers in a driver VM behind the IOMMU | GPU-driver exploits, reading other apps' GPU memory |
| Side channels | Secret-holding cells isolated with cache flushes; no SMT sharing across trust domains (core scheduling); cache partitioning; constant-time crypto cells | Spectre-class leaks between components |
| Authority | No ambient authority; expiring, revocable capabilities; user-action grants; per-app default-deny network | Overprivileged apps, lateral movement |
| Data | Full-disk encryption by default; per-app encrypted storage; information-flow labels (an ECS component) so data from Documents cannot leave over the network without a visible grant | Data theft and silent exfiltration |
| Secrets | Keys live only in isolated cells or the hardware enclave, never in general memory; evicted on lock | Credential theft after a compromise |
| Supply chain | Reproducible builds; every IR release and update in a public transparency log (as in Certificate Transparency / Sigstore); threshold signing so no single key can push an update; third-party crates confined to app cells | Compromised build servers, vendor keys or dependencies |
| Detection and response | Per-cell behaviour baselines from ECS telemetry; anomalies demote cells and revoke capabilities automatically; transactions roll back post-compromise changes; hash-chained, append-only audit log from the replay record | Persistence, undetected intrusions, tampered logs |
| Patching | Live cell updates apply fixes without reboot | Long exposure windows between patch and reboot |
| Human interface | Trusted path: permission and password prompts drawn in a region apps cannot draw over or imitate; title bars name the owning cell; only drivers send input | Phishing prompts, UI spoofing, injected keystrokes |
| Remote rung | Mutual attestation of both devices before any cell migrates; end-to-end encryption | Rogue devices, interception |

Three design choices do most of the work:

1. **A verified, tiny substrate.** Everything else can fail without taking the whole system with it.
2. **Capabilities instead of ambient authority.** A compromised component can only reach what it was explicitly given.
3. **Recoverability.** Transactions, rollback and tamper-evident logs mean an attack that succeeds can be seen and undone.

Shadow policies and placement are limited to performance: they can never grant capabilities or lower a cell's isolation below what its trust level requires. Hostile code is never placed on the sandbox rung.

No system is perfectly secure. Hardware flaws, social engineering and bugs in the unverified policy layer remain; the goal is that each one stays contained, visible and reversible.

## Risks and open problems

- **The IR compiler is the trusted core of the fast rungs.** A bug in it weakens the fused and sandbox rungs, and translation validation for an optimising compiler is still research. What is trusted is narrowed to the validator, the register-allocation checker and instruction selection, and instruction selection has only differential testing so far. Every optimisation in the trusted back end adds to the verification burden; optimisations at the IR level do not.
- **The sandbox host and the supervisor are trusted and unverified.** The host still moves capabilities between cells for direct calls, and the supervisor carries out placement (loading, granting, restarts, rollbacks, moves). Their decisions are pure functions with proofs; the code that acts on them is covered only by system tests. A bug there can put hostile code next to trusted code.
- **Memory keys stop data accesses, not all control-flow hijacks.** A hijacked cell can still jump into a closing gate and open other cells' keys, or corrupt a host return address on the shared stack. A separate host stack on its own key and a trusted per-thread identity are needed before the rung holds against hostile code. There are only 15 keys, so few cells fit, and key-switch costs on real hardware are unmeasured.
- **Compiled IR is slower than native,** about 10× on the storage path in early measurements, and the fused rung is not yet "close to monolithic". The remaining cost is in the runtime's layers, not the switch between cells. Guard regions would remove most bounds checks on the address-space rung, but not inside the shared sandbox.
- **Migration state is written by hand.** Each interface serialises its own state for a move, and a mistake there silently loses state. Capabilities a cell holds do not move yet. A generated serialiser, or moving the cell's whole heap, is needed.
- **Dormant sandbox instances cost memory.** Cells that may move into the sandbox are compiled ahead and kept ready. Compiling on demand from the cache is the fix, at the price of a slower first move.
- **Paged cells trust their pager, and lose kernel undo.** A cell with a pager hands it its whole address space (as an L4 task trusts its pager), and its crashes go to the pager instead of to kernel undo.
- **Fused cells share fate.** A trap in a fused server rolls back its client's whole request, and debug output from a rolled-back request is not withdrawn.
- **Splitting fused cells live** requires strict per-cell heaps and no cross-cell pointers. Theseus shows parts of this work; it is the riskiest runtime feature, and a split in the middle of a request needs a safe point. Lowering a fused group as one unit would make splits harder (inlined code must be de-optimised first, as HotSpot does) and measured little gain, so it is not part of the design.
- **Irreversible side effects limit undo.** Device effects are logged around, not yet deferred: when a driver crashes in the middle of one, the replay can only repeat it (where that is harmless) or report `UNCERTAIN`.
- **The compositor sees every window.** It reads every app's surface and decides what is on screen, so a compromised compositor can spoof any window. Keeping it small, keeping egui out of it, and a trusted path for prompts that does not depend on it are the mitigations. The system-window mark is only as trustworthy as the compositor.
- **Reading other cells' frames relies on one processor.** The compositor's priority and a check before each read make reading an app's window safe while the app may be crashing, on one processor only. Multicore needs a substrate call that reads a frame or fails, or frames handed over.
- **The GPU cell is a large trusted component.** WebGPU validation is thousands of lines in every browser, and a validation bug can let one app read or corrupt another's GPU memory. Per-client GPU address spaces, where the hardware has them, are a second net. The GPU cell is the reason the trusted base will grow most after the substrate.
- **GPU drivers are the biggest ecosystem gap.** A driver VM costs memory (a Linux guest of a few hundred MB, an estimate) and latency on every submission, which works against the idle-RAM target and the frame deadline; batching submissions limits the latency. Passing a GPU to a VM needs a clean IOMMU group, and scanout from a VM-owned GPU back to our compositor needs its own path. NVIDIA's GSP firmware is closed, Nova is still being built in Linux, and GPUs older than Turing get no acceleration. The first real machine (a 2017 MacBook Pro) has Intel and, on the 15-inch model, AMD graphics, so NVIDIA support is not on the early path.
- **egui brings the std library and third-party code into app cells.** egui needs Rust's `std`, so app cells need a `std` port for fluid (as Redox has) or a patched toolkit. Each app links its own copy, which costs install size and RAM per open app until code can be shared between cells: measured in 0.2.0, about 2.5 MB of code per app and 3–3.8 MiB of RAM per open app, against 60–134 KB and 0.6–1.4 MiB for the in-house apps. Its text stack parses fonts at runtime, which the trusted base avoids.
- **Timing nondeterminism:** moving boundaries changes timing and can expose races. Request logs and deterministic replay mitigate this.
- **Verification effort:** the substrate must stay tiny, and full proofs should start only once its interface is stable. seL4's proofs took on the order of 20 person-years.
- **Uneven hardware:** memory-protection keys and IOMMU quality vary across CPUs, so some rungs will be missing on some machines. Interrupt remapping and AMD's IOMMU are needed before devices are fully confined.
- **Debugging on real hardware is blind at first.** Laptops have no serial port, so a crash before the framebuffer console is up shows nothing. The framebuffer console comes first, every step is tested in QEMU with the same firmware path, and a debug channel (USB debug or a log kept in memory across reboot) is needed later.
- **Chicken-and-egg hardware swaps:** replacing a boot-critical component depends on the generic fallback drivers being good enough to boot and fetch the right driver.
- **Scope:** building the substrate, IR and drivers from scratch is a multi-year effort. The roadmap keeps every version small, testable and usable on its own.
- **Ecosystem:** drivers and applications are the real cost of any new OS. Driver VMs and a narrow initial hardware target are the practical path.

## Prior art and what is new

The individual ingredients exist; their combination, centred on runtime-chosen boundaries, does not as far as we know.

| Idea | Existing work |
| --- | --- |
| Isolation by language safety | Singularity (Microsoft Research), Theseus |
| Verified microkernel | seL4 |
| Driver crash recovery | Nooks / shadow drivers, MINIX 3 |
| Live state transfer between versions of a component | MINIX 3 live update (Giuffrida et al.) |
| Exactly-once replay with request ids and completion records | RIFL (Lee et al., SOSP 2015), idempotency keys in web APIs, the transactional-outbox pattern |
| Hardware protection-key isolation | Intel PKS / MPK; ERIM, Hodor, libmpk; Wasmtime's MPK-packed instances |
| User-space drivers | Windows UMDF, macOS DriverKit, Fuchsia, Redox |
| User-level pagers | Mach, L4 |
| Profile-guided recompilation | Android ART |
| Batch packet processing | FD.io VPP |
| Queryable file metadata | BeOS BFS |
| Transactional system state | NixOS, OSTree (on disk only) |
| Persistent single-level store | EROS, KeyKOS |
| Location-transparent resources | Plan 9 |
| File access granted by a user's pick (powerbox) | Capsicum, the E language's powerbox, macOS sandbox open panels, xdg-desktop-portal |
| Window labels apps cannot forge | EROS Trusted Window System, Qubes OS window borders |
| Native toolkits without a web engine | Haiku's Interface Kit, Redox's Orbital, egui |
| Master-stack tiling, and hybrid tiling with floating windows | dwm, xmonad; i3 and Sway (floating inside tiling); COSMIC's auto-tiling |
| Validated GPU command streams in an isolated process | Chrome's GPU process with Dawn (WebGPU), Firefox with wgpu |
| GPU drivers split between a system service and client libraries | Fuchsia's Magma |
| GPU access from a VM | virtio-gpu with Venus, crosvm, Qubes GPU isolation |
| Information-flow control | HiStar, Flume, Asbestos |
| Hardware capability pointers | CHERI, ARM Morello |
| Verified compilation | CompCert, translation validation |
| Checked register allocation | CompCert's validated register allocation (Rideau and Leroy), Cranelift's regalloc2 checker |
| Ownership transfer instead of copying between isolated components | Singularity's exchange heap, seL4 and L4 grant/map |
| De-optimising inlined code | HotSpot, V8 |
| Per-machine native-code caches | Android ART ahead-of-time compilation on the device, .NET NGen |
| Many isolated modules in one address space | Software fault isolation (Wahbe et al.), Native Client, WebAssembly runtimes such as Wasmtime and Lucet, RLBox |

New in this design:

1. The protection boundary itself as an optimisation target, chosen per component pair and changed while running.
2. Crash rollback and replay that works even for fused components.
3. Per-machine native compilation from one universally tested IR.
4. Deadline and energy passports that follow requests across every component.
5. A uniform ECS policy layer spanning pages, connections, files, cells and windows, including window layout as swappable, shadow-testable policy.

The extensions add three more firsts: live, running-state transactions for the whole system; policies proven on the user's own recorded workload before adoption; and one placement mechanism spanning isolation, accelerators and other devices.
