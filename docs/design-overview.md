<!-- A copy of the project's design document ("Fluid-boundary kernel design overview"), kept with the code; the project file is the source of truth. -->
# Fluid-boundary kernel: design overview

Dec 14, 2026 · @Sebastian

## Summary

The fluid-boundary kernel treats the isolation boundary between OS components as a runtime decision, not a fixed architecture. Monolithic, hybrid and microkernel designs each pick one boundary setting at design time; this design picks it per component, and changes it while the system runs, based on trust, traffic and behaviour.

The result aims to run like a monolithic kernel on hot paths, isolate like a microkernel wherever trust is low, recover from component crashes without a reboot, and idle at a few hundred MB of RAM. It is written in Rust on a tiny verified core, compiles itself to each machine from one shared intermediate representation, and structures its policy code as an entity-component system (ECS).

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

C was the alternative: simpler and more portable, but it offers no help with the bug class that matters most in a kernel.

## Kernel structure: substrate, cells and the isolation ladder

A tiny verified substrate enforces boundaries; everything else is a cell whose boundary is chosen at runtime.

&#91;embedded content: isolation ladder · 5 rungs over one verified substrate\]

Every cell runs on the same substrate; only the rung between cells changes, moving left as trust and traffic grow and right after faults or threats.

**Substrate.** The only privileged code: memory, capabilities, interrupts, boundary enforcement and fault recovery. Kept small enough (seL4 is about 10,000 lines) to be formally verified. It holds no drivers, file system or scheduling policy.

**Cells.** Every driver, file system, network stack, compositor and policy module is a cell: safe Rust shipped as a verified intermediate representation (IR), with a manifest of the capabilities it needs. Cells talk through typed interfaces, and their code does not know whether a call becomes a direct function call or a cross-boundary message.

**The isolation ladder.** For each pair of communicating cells the substrate picks a rung:

| Rung | Mechanism | Relative cost per call | Who gets it |
| --- | --- | --- | --- |
| Fused | Compiled and inlined together; recovered as one group | \~0, monolithic speed | Trusted, replayable, secret-free cells on hot paths |
| Sandbox | Shared address space; isolation enforced by the cell IR (bounds-checked, memory-safe by construction) | A few ns | First-party, audited, secret-free cells |
| Memory-key isolated | Hardware protection keys (Intel PKS, ARM POE) | Tens of cycles | Cells with some unsafe code; the minimum for third-party code |
| Address-space isolated | Separate process + IOMMU | Hundreds of cycles | Unverified, faulting or secret-holding cells |
| VM isolated | Tiny VM, possibly its own core | Highest | Closed-source vendor and legacy drivers |

**Why runtime placement.** The right boundary depends on facts only known at runtime:

- **Trust:** verified cells may fuse; unverified binaries never go above the address-space rung.
- **Traffic:** hot paths between trusted cells (NVMe → block layer → file system) are fused.
- **Faults:** a cell that crashes or misbehaves is demoted to stronger isolation.
- **Threat context:** an unknown USB device or untrusted network pushes exposed cells to stronger isolation.
- **Secrets:** cells holding keys stay isolated with cache flushes, to resist Spectre-style side channels.

Policy (where to place cells) is separate from mechanism (enforcing it). Two invariants hold whatever the policy does: code that may be hostile is always behind a hardware boundary, and secret-holding cells never share an address space with other cells. Within those limits, the fused and sandbox rungs are performance features for trusted code. Large data moves between cells by handing over the frame that holds it (the sender's capability moves to the receiver, as in Singularity's exchange heap) rather than by copying it or by sharing a writable page, which would invite time-of-check-to-time-of-use bugs and make rollback harder (decided 2026-12-14). Their safety assumes the IR compiler is correct, which makes that compiler the most scrutinised component of the project. Since Phase 9 that means its back end only: the rustc frontend and the IR optimiser produce IR that is validated again, so a bug in them gives wrong answers inside a cell but cannot reach outside it. The trusted part is the validator, the register-allocation checker and instruction selection. Checks in compiled code are never relaxed because a cell is trusted: placement may only change speed, so a bounds check is dropped only where the compiler proves it cannot fail (decided 2026-12-14).

**Measured so far (Phase 4, QEMU TCG, so only the ratios matter).** A call between two native cells over IPC costs 30,000–49,000 cycles. A call between two IR cells on the sandbox rung costs 52,000–60,000 cycles today, because each sandboxed instance still blocks on its own substrate thread and the host's direct-call path is only about 3,000 of those cycles. The same call inside one IR cell costs 1,100–1,600 cycles, and inside one native cell about 10. So the "few ns" sandbox figure in the table is the target for a sandbox call that does not leave the host thread; it is not yet met, and the measured gap is mostly the unoptimised IR code (about 24,000 cycles for the server's handler).

## Reliability: kernel undo

A crashing component usually causes a hiccup of milliseconds, not a system crash. Recovery is invisible to applications for cells whose requests are replayable.

- Each cell keeps its state in its own heap, with cheap copy-on-write checkpoints and a log of in-flight requests.
- **The recovery unit is the fused group.** A panic inside fused code can leave the caller's state half-updated, so the whole group is rolled back together, from a transaction boundary at the group's entry.
- **External effects wait in an outbox.** Packets, DMA transfers and disk flushes are released only when a request commits, so replay happens before anything leaves the machine. Deferral is still not built: a driver carries out its effect while it serves the request. What is built for device effects (2026-12-15) is exactly-once replay around them. A driver wraps each effect in `rt::outbox::device`, which logs an in-flight record, runs the effect and logs its answer. A replay returns the logged answer without touching the device. If the driver crashed between the two records, nobody can know how much of the effect happened, so the operation says what to do: `Repeat::Safe` runs it again (console output, network frames sent and received), and `Repeat::Never` answers `UNCERTAIN` for sound and for console input, whose keys the crashed attempt already took. `UNCERTAIN` is a new error. Block writes need neither: `write(block)` is declared `Replayable`, because writing the same data to the same block twice leaves the disk as writing it once did, so virtio-blk simply runs it again. What is built (2026-12-14) is the outbox for effects on other cells: every irreversible request carries a request id, and a cell with an outbox (`outbox=yes`) logs the answer of every irreversible call it makes while serving a request in a page that survives its rollbacks and restarts. A replay of that request runs again, and its calls take their answers from the log instead of being sent a second time. Calls a cell makes downstream carry ids derived from its own request's id, so the next cell recognises the replay too.
- **Replayability is declared in the interface.** Each operation is marked replayable, idempotent (safe to repeat) or irreversible. Cells with irreversible operations never fuse. If a server crashes in an irreversible request, the client replays it with the same id: a server with an outbox runs it again exactly once, and any other server refuses the replay with an error (`RESTARTED`). Device effects inside a server carry a second, per-operation mark: whether the effect may be repeated when a crash leaves it half done (`Repeat::Safe` or `Repeat::Never`).
- After recovery, the cell or group is demoted one rung.
- **A request that keeps crashing is quarantined, not replayed until it gives up.** Replays are capped, and a request that crashes the same cell deterministically is refused from then on, with the cell demoted (decided 2026-12-14). Since Phase 10 the stub replays at most eight times and then quarantines the request in that client; quarantine across clients and demotion for it are not built.
- **Checkpoints copy only what changed.** A commit or rollback touches only pages dirtied since the last checkpoint, not the cell's whole state (decided 2026-12-14). This waits on the mixed-state fix: a blocked request can let a direct call run between its two halves, and a checkpoint taken then saves a mixture of both.

The same per-cell state model allows live updates: a driver or file system can be replaced without rebooting.

## Drivers and per-machine compilation

The OS installs only what the machine needs, without becoming a unique, untestable build.

- **Hardware-aware install.** The installer detects the hardware and installs only the matching driver cells, plus a small always-present fallback set: UEFI framebuffer display, NVMe/AHCI storage, USB HID input, USB/Bluetooth audio and USB networking.
- **Live detection.** Hardware changes are detected live, not only at reboot, covering docks, dongles, USB Wi-Fi and eGPUs. Generic class drivers keep a new device working immediately; the user is asked whether to download its vendor driver.
- **An in-house cell IR.** A small typed IR with formal semantics, memory-safe by construction. Its compiler starts non-optimising and gains each optimisation only together with translation validation for that pass.
- **Status after Phase 4.** Cells are written in ordinary Rust and lowered to the IR by our own rustc code-generation backend. The supervisor compiles IR to x86-64 at load time, then asks the substrate to mark the code executable (the VOUCH call, which only the holder of the code-signing capability can make). Console, ping and pinger already run either as native cells or as IR cells on the sandbox rung, chosen by a build switch, with no source changes. Compiled code is about 400–475 KiB per IR cell, because the compiler does no optimisation yet. Optimisation is deferred on purpose until placement, heaps and checkpoints work; each pass will arrive with its own translation validation.
- **One shared IR, compiled locally.** Everyone receives the same tested IR, so testing and security updates stay universal. The OS lowers only the needed cells to native code tuned for the exact CPU. Re-optimisation from usage profiles happens at defined, versioned points, and the unprofiled build is always available.
- **Status after Phase 9.** The compiler optimises: the rustc backend keeps scalars out of the shadow stack, an IR optimiser inlines, folds and removes dead code, and a register allocator (checked on every function) keeps locals in registers. Code shrank from 400–880 KiB to 155–223 KiB per cell, and the storage path runs in 44% fewer instructions in one cell. Lowering uses the CPU's own extensions (`popcnt`, `lzcnt`, `bmi1`) unless a build pins a profile. Compiled code is cached, each entry signed with an HMAC key held in the TPM.
- **Planned compiler work (decided 2026-12-14).** (1) ~~A fused group is lowered as one unit, so calls between its cells become direct calls or inlined code, with the transaction boundary only at the group's entry; when placement splits or re-forms the group, it is lowered again.~~ Tried and dropped on 2026-12-15 (1.6% fewer instructions; see Phase 10). (2) Bounds checks are hoisted out of loops or removed where range analysis proves the access in bounds. Guard pages that make checks unnecessary only work where a cell has an address space to itself, so they apply to the address-space rung, not the sandbox. (3) Capabilities and machine traits are resolved once at load, not in inner loops.
- **One machine profile, probed at boot.** CPU extensions, protection keys and the IOMMU are probed once; lowering uses the CPU profile (Phase 9) and rungs the hardware lacks are left out of placement, so hot paths never branch on missing features. Real-hardware measurements are still missing; every number so far comes from QEMU.
- **Reproducible.** Lowering is deterministic. A bug report carries the tuple (IR hash, compiler digest, CPU profile, optimisation profile), which reproduces exactly on another machine: built with the same compiler and pinned to the tuple, it produces byte-identical code (tested across two QEMU CPU models in Phase 9).
- **Legacy drivers.** Closed-source or existing Linux drivers run in a driver VM on the most isolated rung, behind the IOMMU. They work but cannot weaken the system, which gives vendors an incentive to ship verified cells.

This reduces install size and attack surface. It does not reduce RAM, since modern kernels already load only drivers for present hardware.

## Scheduling and idle cost

Work is scheduled by the deadline of the user action that caused it, and idle components cost almost nothing.

**Request passports.** Every request carries a passport: deadline, energy budget, capabilities and trace ID. It travels across every cell the work touches.

- A click's 8 ms frame deadline follows the work to the GPU, and every cell schedules by it.
- Background indexing carries a low-energy, no-deadline passport and runs only on efficiency cores when the system is idle.
- End-to-end tracing comes for free: a slow click shows exactly where its time went.
- Placement changes that are not urgent (moving or re-fusing cells, re-lowering code) wait until no frame or input deadline is close, so they never land inside a latency-critical window (decided 2026-12-14). Since Phase 10 input defers moves for 500 ms; frame deadlines do not yet, because nothing draws on a deadline.

**Idle means near zero.** Cells are event-driven, not threads: an idle cell has no stack and no running thread. Its code pages can be dropped (reloadable from the native-code cache) and its state compressed. Services start on demand, and the UI uses a native toolkit rather than embedded web engines. The target is a graphical desktop idling in roughly 200–400 MB.

Status after Phase 10: the substrate's timer runs only while a thread runs (tickless idle), and nothing in the desktop polls, so an untouched desktop in QEMU took one wakeup and no timer ticks in 10 seconds. Apps start on demand from the launcher. Energy budgets are CPU time charged across cells; a request that spends its budget becomes background work. Dropping idle cells' code pages and compressing their state are not built (measured: native code is about 0.5 MiB in all).

## Policy layer: ECS

Everything above the substrate is structured as an entity-component system, giving one uniform model for OS policy and real speedups where the OS manages millions of similar objects.

Entities include cells, tasks, physical pages, connections, files, devices and windows. Components hold their data in packed arrays; systems are policy functions that query and update them.

| Area | Entities → components | Benefit |
| --- | --- | --- |
| Memory management | Pages → access bits, age, dirty, refcount | Faster reclaim sweeps over millions of pages; less stutter under memory pressure |
| Networking | Packets, connections → headers, timers, congestion state | Batch processing per stage, as in FD.io VPP |
| File system | Files → type, tags, owner, hash, last opened | Built-in instant queries; no separate indexing service |
| Compositor | Windows, layers → transform, opacity, damage | Cache-friendly layout and hit-testing; smoother frames under load |
| Cell placement | Cells → rung, trust, traffic, fault history | Placement policy is one query-driven system |
| Scheduling, devices, power | Tasks, devices → passport, power state, IOMMU mappings | Uniform, extensible policy code |

The ECS model also gives:

- **Cheap snapshots** of packed component tables, powering kernel undo, fast hibernate and process migration.
- **Deterministic replay** of policy systems for debugging.
- **Automatic parallelism:** systems declare which components they read and write, so non-conflicting policy work runs across cores without hand-written locks (as Bevy does).
- **Hot-swappable policy:** a reclaim or scheduler system can be replaced at runtime.

ECS is kept out of single-object hot paths (syscall entry, interrupts, page faults, context switches) and out of the verified substrate, where its indirection and dynamic structure would cost speed and verifiability. Its systems should stay on bulk, uniform collections and avoid full scans as resident sets grow; they run serially until the substrate supports more than one CPU.

## Extensions

Eight additions reuse the core mechanisms (checkpoints, ECS, typed cells, passports, replay); none needs a new core mechanism.

| Extension | What it does | Builds on |
| --- | --- | --- |
| Transactional system | Installs, driver changes, settings and updates are atomic transactions, rolled back instantly while running | Cell checkpoints, ECS snapshots |
| Persistent resume | The OS snapshots itself to disk in the background; power-on restores the last snapshot in about a second, and power loss costs seconds of work | Snapshots, per-machine native-code cache |
| Accelerator and remote placement | The same IR is lowered to SmartNIC/DPU, GPU or NPU; a remote rung lets running apps migrate between devices or borrow a remote GPU | Fluid boundary, location-independent typed interfaces |
| Shadow policies | New scheduling or reclaim policies are replayed against recorded traces of the user's real workload and adopted only if they measurably win | Deterministic replay, hot-swappable ECS systems |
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
| Code and compilation | Rust everywhere; CHERI hardware capabilities where available as a second net under `unsafe`; a verified IR-to-native compiler (translation validation), with the native cache signed by a TPM-held device key | Memory corruption, tampered local binaries |
| Isolation | Fluid boundary with IOMMU on every device; untrusted and vendor code never above the address-space rung; USB and Thunderbolt devices untrusted until accepted | Driver exploits, BadUSB, malicious peripherals |
| Side channels | Secret-holding cells isolated with cache flushes; no SMT sharing across trust domains (core scheduling); cache partitioning; constant-time crypto cells | Spectre-class leaks between components |
| Authority | No ambient authority; expiring, revocable capabilities; user-action grants; per-app default-deny network | Overprivileged apps, lateral movement |
| Data | Full-disk encryption by default; per-app encrypted storage; information-flow labels (an ECS component) so data from Documents cannot leave over the network without a visible grant | Data theft and silent exfiltration |
| Secrets | Keys live only in isolated cells or the hardware enclave, never in general memory; evicted on lock | Credential theft after a compromise |
| Supply chain | Reproducible builds; every IR release and update in a public transparency log (as in Certificate Transparency / Sigstore); threshold signing so no single key can push an update | Compromised build servers or vendor keys |
| Detection and response | Per-cell behaviour baselines from ECS telemetry; anomalies demote cells and revoke capabilities automatically; transactions roll back post-compromise changes; hash-chained, append-only audit log from the replay record | Persistence, undetected intrusions, tampered logs |
| Patching | Live cell updates apply fixes without reboot | Long exposure windows between patch and reboot |
| Human interface | Trusted path: permission and password prompts drawn by the compositor in a region apps cannot draw over or imitate | Phishing prompts, UI spoofing |
| Remote rung | Mutual attestation of both devices before any cell migrates; end-to-end encryption | Rogue devices, interception |

Three design choices do most of the work:

1. **A verified, tiny substrate.** Everything else can fail without taking the whole system with it.
2. **Capabilities instead of ambient authority.** A compromised component can only reach what it was explicitly given.
3. **Recoverability.** Transactions, rollback and tamper-evident logs mean an attack that succeeds can be seen and undone.

**Status after Phase 9.** The trusted part of the IR compiler is now its back end only (validator, register-allocation checker, instruction selection); the frontend and the optimiser are outside it because their output is validated again. Only register allocation has translation validation; instruction selection relies on differential testing. Compiled code is cached with an HMAC signature from a key the TPM holds and never releases (swtpm in QEMU; on machines without a TPM, a per-boot key in init's memory, labelled as a fallback). The cache does not leave init's memory yet, so the signature starts to matter in Phase 10, when entries go to disk. The TPM driver (about 250 lines) lives in init, which grew the trusted base.

**Status after Phase 8.** On CPUs with protection keys, sandboxed IR cells sit behind a hardware key as well as the compiler's checks: a miscompiled data access into another cell or into the host faults and rolls back only the offending cell. Control-flow hijacks are not yet covered (see *Still to fix after Phase 9*). Hostile code is still never placed on the sandbox rung.

**Status after Phase 4.** Only the supervisor holds the code-signing capability, so no cell can make memory executable on its own: the substrate's VOUCH call copies a read-only, executable frame into a trusted one, and refuses writable frames. IR cells on the sandbox rung run inside one host cell, which translates their addresses and IPC buffers; since 2026-12-14 the substrate confines their capability slots to each cell's window. That host is currently a fully trusted, unverified component (see Risks). Hostile code is still never placed on the sandbox rung.

Shadow policies and placement are limited to performance: they can never grant capabilities or lower a cell's isolation below what its trust level requires.

No system is perfectly secure. Hardware flaws, social engineering and bugs in the unverified policy layer remain; the goal is that each one stays contained, visible and reversible.

## Roadmap

Everything is built from scratch, starting from a booting kernel and adding one idea at a time. Phases 0–5 are the MVP: a working OS that already proves the core idea, a cell that changes rung at runtime and recovers from crashes. Each phase ends with a test that shows it works.

### Phase 0: Foundations

- Rust `no_std` toolchain, one target: x86-64 in QEMU.
- UEFI boot, serial output, panic handler, GDB debugging.
- Reproducible builds and CI that boots the OS in QEMU and runs tests on every change.
- A written specification of the substrate's interface, kept in a form that can later be verified.

**Done when:** the kernel boots in QEMU, prints to serial, and the CI test suite passes.

### Phase 1: Minimal substrate

- Physical memory allocator, page tables, virtual address spaces.
- Interrupts, exceptions, timer.
- Capabilities: kernel objects (address space, thread, endpoint, memory region, interrupt), capability tables, grant and revoke.
- IPC: synchronous calls plus shared-memory ring buffers.
- A simple round-robin scheduler (mechanism only) and the first user-mode process.
- Code-size budget for the substrate, and key invariants checked with Rust verification tools (Kani, Verus or Prusti) from the start.

**Done when:** two user processes exchange messages through capabilities, and tests show a process cannot touch memory it holds no capability for.

### Phase 2: Cells and the address-space rung

- Cell format v0: native code plus a manifest of required capabilities.
- Interface definition language (IDL) and a generator for placement-agnostic call stubs, with each operation marked replayable, idempotent or irreversible.
- Cell supervisor (user space) that loads and starts cells.
- IOMMU setup, then the first driver cells: virtio console, block, network and framebuffer.
- A simple file-system cell and a minimal shell.

**Done when:** the OS boots to a shell and reads and writes files through a file-system cell and a block-driver cell, each in its own address space.

### Phase 3: Kernel undo v1

- Per-cell heaps with copy-on-write checkpoints.
- Request log in the IPC layer, and the outbox for external effects.
- Supervisor restores, replays or cleanly fails requests according to the IDL markings.
- Fault-injection tests that crash cells at random points.

**Done when:** the block driver can be crashed during file I/O with no application-visible failure, and recovery time is measured.

### Phase 4: Cell IR and the sandbox rung

- Design the IR: small, typed, memory-safe by construction, with a written formal semantics.
- A reference interpreter that serves as the executable specification.
- Rust-to-IR frontend through a custom rustc code-generation backend.
- A simple non-optimising IR-to-x86-64 compiler, checked against the interpreter with differential testing.
- Sandbox rung: IR cells sharing an address space, with the same IDL stubs becoming direct calls.

**Done when:** the same driver cell runs on the sandbox or address-space rung without code changes, and the crossing cost of each rung is benchmarked.

**Status: done.** The console driver, ping and pinger run on either rung without code changes, and the crossing costs are in *Kernel structure*. Follow-up work done before Phase 5: a crashing IR cell is now recovered on its own while the rest of the sandbox keeps running (rolled back to its copy-on-write checkpoint in 60–110 µs under QEMU, or restarted from its initial state in about 1.4 ms), and IR cells have heap pages and checkpoints, which live migration needs. A fault in the sandbox host itself still restarts the whole sandbox. Compiler optimisation is deferred.

### Phase 5: Dynamic placement v1 (MVP complete)

- Placement policy in user space with trust levels: first-party audited, third-party, untrusted.
- Demote on fault; promote trusted cells on traffic; enforce both invariants (hostile code behind hardware, secrets never shared).
- Live migration of a cell between the two rungs.
- Request passports v1: deadline and trace ID, used by the scheduler.

**Done when:** the system moves a cell between rungs under load without errors, and a trace shows one request across every cell it touched.

**Status: done.** A placement policy cell (an ordinary user-space cell) reads a board the supervisor keeps (each cell's rung, trust, secrets, load and crashes) and asks for moves; the supervisor checks every move against both invariants, so a bad policy costs speed, never safety. Trust comes from the build, never from a cell's own manifest; a manifest can only add `secrets=yes`. Policy v1 promotes a first-party cell to the sandbox after 100 requests without a crash and demotes it after 2 crashes there. Live migration: the cell's server loop saves its state into a page between two requests, the supervisor tears down the old placement and starts the new one with that state, and requests that arrive meanwhile wait on the cell's endpoint. This state transfer is close to MINIX 3's live update (Giuffrida et al.), applied to a change of isolation boundary rather than of code. In the Phase 5 test (QEMU TCG) the key-value cell moves to the sandbox in the middle of a load test of about 380 requests in 1.5–2.5 ms and back after two crashes in 30–35 ms, every request succeeds, and its table arrives intact both ways; a cell built as third-party is refused a place in the sandbox. Passports v1 carry a deadline and a trace ID; the scheduler runs the earliest deadline first within a priority, and the shell's `trace` prints one line for every cell a request touched. Limits: state is one hand-serialised page, capabilities do not move with a cell, one move at a time, and every IR cell that may move is compiled at boot and kept dormant in the sandbox, which costs memory.

### Phase 6: Real hardware and the driver model

- One real x86-64 machine with an IOMMU.
- Drivers: NVMe, AHCI, xHCI USB with HID class, one wired NIC, UEFI framebuffer.
- Hardware-aware install, the generic fallback set, live hotplug.

**Done when:** the OS installs only the drivers its machine needs and runs on real hardware, including hot-plugging a USB device.

**Revised for the first target machine (decided 2026-12-14).** The first real machine is a 2017 MacBook Pro (Intel Kaby Lake, no T2 chip), which already boots macOS and Arch Linux through UEFI. Its hardware changes the driver list:

- **Storage: NVMe only.** The internal SSD is Apple's own NVMe controller (PCI vendor 0x106b). Linux treats it as standard NVMe with quirks; the confirmed one for these models is that it works with a single interrupt vector. fluid's NVMe driver starts read-only and never writes this disk, because it holds macOS and Arch. AHCI stays in the generic fallback set but is tested only in QEMU, since the Mac has no SATA.
- **USB: xHCI behind Thunderbolt 3.** The USB-C ports are served by xHCI controllers inside the Thunderbolt 3 controllers. Apple's firmware powers those down when nothing is plugged in, so devices plugged in at boot are the first target, and hotplug through a sleeping controller comes after.
- **Input: external first.** On the 2016–17 models the built-in keyboard and trackpad are on SPI, not USB, so USB HID covers only external devices. An SPI driver for the built-in ones (Intel LPSS SPI plus Apple's protocol) is optional for this phase.
- **Network: a USB Ethernet adapter.** There is no wired NIC. A USB class driver (CDC-ECM/NCM) replaces "one wired NIC". The built-in Broadcom Wi-Fi needs a closed firmware blob and a large driver, so it waits for driver VMs.
- **Display: the UEFI framebuffer (GOP)**, which also becomes the boot console. A laptop has no serial port, so today's serial-only boot log would show nothing.
- **Timer calibration without the PIT.** The substrate calibrates against the legacy PIT, which a modern laptop may not provide or may gate. The TSC frequency comes from CPUID (leaves 0x15/0x16) instead, with the PIT as a fallback that gives up after a timeout.
- **IOMMU.** Kaby Lake has VT-d, and Macs of this era normally publish a DMAR table. This is to be confirmed from Arch: `/sys/firmware/acpi/tables/DMAR` and the kernel log. Without a DMAR table, DMA cannot be confined. fluid then boots in a degraded mode that it reports loudly: only first-party drivers may use DMA, and nothing third-party that does DMA is loaded, because the invariant that hostile code stays behind a hardware boundary cannot hold for DMA.
- **Install target: the USB stick, not the internal disk.** "Installs only the drivers its machine needs" is shown by installing to the stick fluid boots from.

Order of work: shrink the trusted sandbox host first (as agreed in Risks), then the framebuffer console, CPUID timing and a hardware report (boot from USB, print the PCI devices and ACPI tables on screen, halt), then xHCI and USB HID, then NVMe (read-only), then USB Ethernet and hotplug. Progress: the sandbox host's rules are now proven (see Risks); the substrate draws its boot log on the UEFI framebuffer with its own font, takes the TSC frequency from CPUID before trying the PIT, and the boot log lists the ACPI tables, the VT-d unit (including firmware-reserved regions, which are not yet honoured) and every PCI function. The loader switches Apple's console to text mode. All of this is tested in QEMU only so far; the first real boot is next.

**Revised done when:** fluid boots from a USB stick on the 2017 MacBook Pro and shows its log on the built-in display. It confines DMA with VT-d (or reports clearly that it cannot), takes input from a USB keyboard, reads the internal NVMe read-only, reaches the network through a USB Ethernet adapter, and detects a USB device plugged in while it runs. Its USB install holds only the drivers this machine needs plus the fallback set.

**Status (2026-12-14): parked, not done.** fluid boots from the USB stick on the MacBook Pro and shows its boot log on the built-in display. Phase 7 started next at Sebastian's request; these remain open and come back after it: xHCI with USB HID keyboards (devices plugged in at boot first), NVMe read-only (single interrupt vector for Apple's controller), USB Ethernet (CDC-ECM/NCM), hotplug through the sleeping Thunderbolt xHCI, honouring the DMAR's reserved regions (RMRRs), the optional SPI keyboard and trackpad, and the install to the stick with only the needed drivers. Confirming DMAR/VT-d from Arch (`/sys/firmware/acpi/tables/DMAR`, the kernel log) is also still open.

### Phase 7: ECS policy layer

- ECS runtime in user space.
- First system: page reclaim, using page metadata exposed through a capability; compared against a simple baseline.
- Then cell placement and device management as ECS systems, with deterministic replay.

**Done when:** ECS-based reclaim measurably reduces stalls under memory pressure compared with the baseline.

**Status: done (2026-12-14).** What was built, and what it showed:

- **ECS runtime** (`crates/ecs`, no allocation, usable in any cell): entities with generations, one packed sparse-set column per component kind (the layout EnTT and Bevy use), systems that declare what they read and write, and a batch plan that never puts two conflicting systems in one batch and keeps conflicting systems in their declared order. Kani proves both properties for every input. Each cell still has one thread, so batches run one after another; the plan is what lets them spread over cores later. Digests of component state and a replay function provide deterministic replay.
- **Page metadata through a capability.** A new substrate call, `page_bits`, reads the accessed and dirty bits of up to 64 mappings and clears the accessed bits, addressed by the frame capabilities the caller holds. There is no global page table to read, so a pager sees only pages it backs (about 40 lines in the substrate).
- **Reclaim.** A pager cell (`memory=` gives it untyped memory and its own table) handles a client cell's page faults (`pager=` in the client's manifest), with 32 resident frames for a 128-page window and a store in memory. The ECS policy has one entity per resident page and three systems (sample the bits with one call, age, pick the oldest and clean ones first) and writes back only dirty pages; the baseline is FIFO, which looks at nothing and writes every evicted page back. A fixed workload (a hot set plus a cyclic scan, 21,600 touches, every page's contents checked) gives in QEMU: FIFO 6,279 faults and 6,247 write-backs, ECS 4,062 faults (35% fewer) and 1,156 write-backs (81% fewer); time stalled fell 30–55% across runs (TCG timing is noisy, the counts are exact). The store is memory, so each stall is a fault round trip and a page copy; with a disk the gap would be wider. Aging is the classic approximation of LRU (Tanenbaum's textbooks; Linux's MGLRU is a modern refinement), and user-level pagers go back to Mach and L4: the policy is not new; running it as ECS systems in a cell, fed through capabilities, is the point.
- **Placement as ECS systems, with replay.** The placement policy's rules (unchanged from Phase 5) are now three systems over one entity per cell. Each step is a pure function of the policy's state and a copy of the board, so the placement cell journals every board with the digest after it and replays each 16 steps from a snapshot, live; the placement test fails if a replay diverges.
- **Not done:** device management as ECS systems waits for the parked Phase 6 drivers and hotplug. Snapshots of component tables are plain copies, but kernel undo does not use them yet.

### Phase 8: Memory-key and fused rungs

- Memory-key rung using PKS/MPK.
- Fused rung: cross-cell inlining in the IR compiler, group-level transactions, outbox enforcement.
- Only trusted, replayable, secret-free cells may fuse.

**Done when:** a fused storage path runs close to monolithic speed, and fault injection shows fused groups recover correctly.

**Status: done (2026-12-14).** Both rungs work; "close to monolithic" is deferred to Phase 9 by decision.

- **Fused rung.** A `store` cell over a `ramdisk` cell, both IR in the sandbox, can be fused: the client's calls become direct calls in compiled code that switch to the server's context on the same stack, and the two commit and roll back as one recovery unit. Only first-party, secret-free, checkpointed cells may fuse, and only when the server has exactly one user. The outbox rule is strict: inside a fused call the server may make no system call except debug output, so every external effect goes through the group's entry under the normal replay rules. Measured on the storage path: fused costs 1.63× the same code in one cell (exact instruction counts under emulation) and is 3.5–5× faster than the sandbox rung (cycles). Fault injection: 8–20 crashes per run (13 in the final CI run) halfway through ramdisk writes inside fused calls each rolled back the whole group, and all 300 keys were correct. "Close to monolithic" is not met: the switch is a few dozen instructions, but an empty fused call costs about 6,000, spread over ten layers of unoptimised Rust (client stub, dispatch, `RefCell`, `Result`). Sebastian accepted this on 2026-12-14 as a Phase 9 item, together with the cross-cell inlining this phase listed.
- **Memory-key rung.** On CPUs with protection keys (QEMU `+pku` here; the MacBook Pro has none, so this rung is absent there), each sandboxed cell's memory and context get their own key and each host thread's stack another, and PKRU is switched on every entry to and exit from compiled code. The host's trusted part of each cell record moved to key-0 pages, and the host no longer takes addresses from anything a cell can write. A key fault in a cell's code is turned into a trap of that cell, so kernel undo rolls back that cell alone. Test: a planted compiler bug made four stray stores (host data, three other cells); all four were stopped, only the offending cell was rolled back, and the rest kept working. Cost: 11% more instructions on the sandbox path; cycles on real hardware are unmeasured. Not covered yet: control-flow hijacks through the cell's own writable context, table or stack, and native cells (see the list below).

### Still to fix after Phase 9 (2026-12-14)

Everything known to be open from Phases 3–9, in one place. Items marked **(P10)** belong to Phase 10; the rest need a home.

**Parked hardware work (Phase 6)**
- xHCI with USB HID keyboards (boot-time devices first), then hotplug through the sleeping Thunderbolt xHCI.
- NVMe, read-only (single interrupt vector for Apple's controller). The internal disk must never be written.
- USB Ethernet (CDC-ECM/NCM), the optional SPI keyboard and trackpad, and installing to the stick with only the needed drivers.
- Honour the DMAR's reserved regions (RMRRs), and confirm DMAR/VT-d from Arch on the MacBook Pro.
- Device management as ECS systems (Phase 7) waits for these drivers and hotplug.

**Kernel undo and recovery (Phases 3–5)**
- ~~No general outbox: irreversible operations fail with `RESTARTED` instead of replaying~~ **Fixed for effects on other cells (2026-12-14).** Irreversible requests carry a request id and an attempt number. A cell with `outbox=yes` gets a page from the supervisor that outlives its restarts and rollbacks; it logs the answers of the irreversible calls it makes while serving, and a replay takes them from the log instead of sending them again. Finished requests' answers are kept in checkpointed memory, so they commit with the state. Test: `cargo xtask restart` makes the pinger call ping's counter and then crash, twice; ping counts 1 then 2. **Device effects fixed too (2026-12-15):** the sound, console and network drivers have outboxes and wrap their effects in `rt::outbox::device` (above). Test: `cargo xtask audio` crashes the sound cell once after a tone and once halfway through one; the shell reports both, and the host-side WAV holds 14,378 frames of the first tone (one tone is 14,400, so it played once, not twice) and 4,032 of the second (the part heard before the crash, not repeated). With `device` forced to always run the effect, the test fails. Adding the outbox to the network driver exposed a bug: the outbox page had a region of its own, which took three of the 24 page-table pages a cell's address space has, and the driver could no longer map the frame its client attached. The page now sits just past the largest heap and shares its tables. Still open: effects are logged, not deferred, so a crash in the middle of one is reported (`UNCERTAIN`) rather than prevented; the outbox is offered on the address-space rung only (not in the sandbox), and the log holds about 100 calls, so a request that makes more could lose the oldest.
- ~~Mixed-state checkpoints~~ **Fixed (2026-12-14):** a direct call into a cell whose own thread is halfway through a request (blocked in a call it makes) now goes through the cell's endpoint and waits for that request to finish, so two requests never interleave in one cell and a checkpoint never holds half of one. Fixed by construction in the sandbox host; no test reproduces the old interleaving yet (no cell in the system has two clients and blocks mid-request). This unblocks dirty-only checkpoints.
- ~~Capabilities received and frames attached after the last commit survive a rollback~~ **Fixed (2026-12-14).** After a rollback the server loop learns it was rolled back (the supervisor marks the COMMIT reply; the sandbox host re-enters the loop) and drops whatever arrived in the slots it is about to offer again, with their mappings. Before, a cell that crashed while taking a frame could never take another. Test: `kv attach` (restart and sandbox tests) makes kv crash while taking a frame, then attaches again; it fails without the fix. Capabilities a cell receives in a reply to its own call, outside the server loop's slots, are not covered (no cell does that yet).
- ~~A cell restarted from scratch cannot attach its shared frames again~~ **Fixed (2026-12-14).** The cause was not old mappings: in the sandbox, an attach that arrives as a direct call lands in the slot the server named at its last receive, so the second attach collided with the first (`SlotOccupied`) and the shell crash-looped. The server loop now names the next slot as soon as it takes one. Test: `cargo xtask restart` crashes the shell natively and in the sandbox, and it comes back both times.
- Quarantine is per client since Phase 10: after a crash and eight replays the stub fails the request with `QUARANTINED` and refuses to send it again (the bug-report test's request now crashes ping 9 times instead of 17). Three replays were too few: the sandbox test's injected crashes, which hit about one request in ten, sometimes crashed the same request four times in a row. Another client can still send the same request, and a quarantine does not demote the server.
- No checkpoints of device state.
- Paged cells trust their pager with their whole address space, and their crashes stop at the pager instead of going to kernel undo.
- A fault in the sandbox host's own code still restarts the whole sandbox.

**Placement and migration (Phase 5)**
- Migration state is one hand-written page per interface. Capabilities do not move, one move happens at a time, and drivers and cells without an endpoint cannot move.
- Every IR cell that may move is compiled at boot and kept dormant (155–223 KiB of code each since Phase 9). Compile on demand and cache **(P10)**.
- Splitting fused cells while they run is not built.

**Sandbox host and trusted computing base (Phases 4, 8)**
- The sandbox host (about 600 lines) is trusted and unverified. ~~The planned cut: the substrate enforces each cell's slot window~~ **Done (2026-12-14).** A host thread now has one slot window per IR cell (`THREAD_WINDOW`, set by the supervisor), and the host makes a cell's system calls as windowed calls: the substrate resolves every slot the call names, sends or receives into inside that cell's window, and refuses the rest. The host no longer translates slots for passed calls, IPC, waits or deletes; a Kani proof shows a windowed slot always lies strictly inside its window, and the host checks at start that slots outside the window and windows it lacks are refused. What it does not do: the host still picks the window (one index per call, not per slot), and still translates slots itself for direct calls, which move capabilities from one cell's window to another's, and for its attach-window bookkeeping. The host's line count did not shrink (the start-up check added about 30 lines); the trusted translation it does is smaller, and the substrate grew by about 40 lines.
- ~~The supervisor is trusted and should shrink and be tested like the host~~ **Started (2026-12-14).** Its decisions are now pure functions in `supervisor-core`, as the host's are in `sandbox-core`: manifest parsing (unknown keys and out-of-range requests refused, 13 malformed cases tested), the memory each cell is carved from, and the mechanism's rules for fusing and moving cells. Kani proofs show a fused pair is always two first-party, checkpointed cells without secrets whose server has one client; that a move the mechanism starts never splits a fused group or overlaps another move; and that a cell's memory sum cannot overflow. The supervisor file went from 1,799 to about 1,680 lines. Still trusted and untested: the code that acts on these decisions (loading ELF images, granting capabilities, restarts, rollbacks, the mover), about 1,700 lines with the sandbox set-up.
- Memory-key rung gaps. **Partly fixed (2026-12-14):**
  - Compiled cell code is scanned byte by byte. It must hold no `wrpkru`, `xrstor`, `syscall`, `sysenter` or `wr{fs,gs}base`, even hidden inside other instructions. The supervisor refuses a cell whose code does.
  - The compiler pads such sequences away. They did turn up: a `ja` and a `jmp` whose displacement was 0x50f, which contains `syscall`. The compiler inserts a `nop` at a function or block boundary and compiles again, so the code stays deterministic.
  - Every `wrpkru` in the sandbox host is followed by a check of the value it wrote. Opening must write 0. Closing must keep the host's key 0 shut. The memory-key test checks the host binary for this.
  - So a hijacked cell can no longer find `wrpkru` or `syscall` in its own code, and jumping into a host gate cannot open the host's memory.

  Still open:
  - A jump into a closing gate can still open other cells' keys. The check knows only that key 0 must stay shut, not which cell is running, because there is no trusted thread identity in user mode. A per-thread FS base set by the substrate would give one.
  - Host frames and cell frames share one stack, which the cell can write. Code that corrupts a return address there can make the host return into it after a gate has opened every key. Fixing this needs a separate host stack per thread on key 0.
  - The context's pointers are not yet on a read-only key.

  Until these are fixed, the rung must not be relied on against hostile code.
- The memory-key rung covers IR cells only. Native cells cannot share an address space yet (relocatable native cells and call gates), and Intel PKS for kernel-mode use is not used.
- Only 7 sandboxed cells fit in the 15 keys.
- `wrpkru` cost on real hardware is unmeasured (no PKU machine at hand).

**Compiler and performance (after Phase 9)**
- Translation validation covers register allocation only. Instruction selection and the other lowering steps rely on differential testing; the optimiser and the rustc frontend are outside the trusted base because their output is validated again, which bounds their bugs to wrong answers inside a cell.
- Fused calls are still 1.31× one cell (1.40× before the trim below), not "close to monolithic". A profile of one fused block read, taken before the trim, (2026-12-15, QEMU `-icount`, timestamps placed by hand, about 270 instructions of it from the timestamps themselves) puts about 3,500 instructions around the 4 KiB copy that does the work:
  - the client library: about 370 before the call and 350 after;
  - the switch into the callee and its `fluid_op` entry: about 710 in and 530 back. The stub itself is about 60; the rest is function entry and exit;
  - the generic dispatcher, from `fluid_op` to the operation and back: about 1,040 and 480.

  The copy itself counts as about 4,300 instructions, so QEMU probably counts each iteration of a `rep` instruction. Clearing stack frames on function entry uses `rep stosq`, so instruction counts likely overstate what entry and exit cost on real hardware. The cheaper fix was taken first (2026-12-15, see Phase 10). **Tried and dropped (2026-12-15).** A fused client and its server were merged into one module, the server as a second unit whose loads, stores, globals and indirect calls act on its own instance (multi-memory IR, as in WebAssembly's multi-memory proposal), so the optimiser could inline across them. It worked (interpreter, compiled code and the QEMU fused test, crashes included) but saved 1.6%: 16,229 instructions per operation instead of 16,497, against 12,350 in one cell. The operation reaches the server's dispatch as a run-time value through a function pointer, so inlining removes call boundaries but folds nothing; the remaining cost is in the runtime's layers (`RefCell`, `Result` in memory, shadow-stack frames). It would have added about 150 lines to the trusted validator and compiler and raised init's heap cap from 8 to 12 MiB, so Sebastian dropped it. The merged code did expose a compiler bug, now fixed: trap stubs sat after the functions, and in code over 331 KiB every forward trap jump in a 256-byte span had a displacement of 0x50fxx, which holds `0f 05` (`syscall`), more than the padding loop could move away. The stubs now come first, so trap jumps are backwards.
- IR code is still about 10× slower than native in cycles on the storage path (QEMU TCG). Since Phase 10, checks that an earlier check covers are left out (about half of them by count), but that saved only 5–8% of instructions: the checks that remain are the ones in loops and on addresses loaded from memory. Guard regions (a 4 GiB reservation per cell, as WebAssembly engines use) would remove the rest on the address-space rung but not inside the shared sandbox. Trust never relaxes checks. The analysis is unverified code in the trusted lowering: a wrong answer is an out-of-bounds access. It is small (about 150 lines), and the differential tests catch a planted error in it.
- Usage profiles: the profile format has a hot-function list, but nothing collects one.
- The native-code cache is stored on disk only with a TPM. The fallback key changes every boot, so without a TPM (the MacBook Pro) entries cannot be reused after a reboot and are not stored. A key that firmware hands over only before `ExitBootServices` (a boot-services-only UEFI variable) would be a weaker middle ground, not built. On disk the cache skips only lowering: the optimiser still runs, because its output (function numbering, exports) shapes how the host loads a cell. Caching that too would cut boot-time setup further.
- While the cache loads at boot, the cells on the sandbox rung have no host. Their clients wait on the endpoints. A crash of `fs` during the load is recovered like any other, but if `fs` never answers, the sandbox never starts: there is no timeout yet.
- The TPM driver lives in init (about 250 lines of trusted code). The key is symmetric (HMAC), which suits a per-machine cache but cannot prove anything to another machine. Without a TPM the key is per boot, from `rdrand` or, without that, the time stamp counter.
- The compiler digest covers `cellir`'s sources, features and toolchain. It does not cover the rustc backend, whose output the IR hash covers instead.
- Bug reports for a trap of the cell's own thread (not a direct call) do not include the request, and a panic is reported as a host trap without its message.
- Benchmark noise: cycle counts under QEMU TCG vary up to 2× with host load. Instruction counts (`-icount`) are exact but ignore kernel-transition costs, so rung comparisons use both. Real-hardware numbers are still missing.
- CI had been failing since Phase 8 because QEMU's monitor socket path was too long on GitHub's runners (the fused test). Fixed in Phase 9.

**Substrate and verification**
- One CPU only (O4). The ECS batch plan is proved but runs serially.
- Interrupt remapping is off and AMD-Vi is missing. MSI works since Phase 10 (16 vectors, MSI-X entry 0 per device), but without remapping a device can send any vector it is programmed with.
- init receives the largest free run of RAM since Phase 10, but not other runs or the ACPI tables, and the 52 MiB of boot memory (QEMU) is never reclaimed. The `Secret` mark (I7) is not implemented.
- Full proofs of the substrate have not started (Kani harnesses only), and the IR semantics are not mechanised.

### Phase 9: Optimising compiler and per-machine builds

- Optimisation passes added one at a time, each with translation validation.
- Deterministic per-CPU lowering, versioned optimisation profiles, the full bug-report tuple.
- Native-code cache signed with a TPM-held device key.

**Done when:** a bug captured on one machine reproduces exactly on another from its report tuple.

**Status: done (2026-12-14), measured in QEMU (TCG) only.**

- **Values out of memory.** The rustc backend keeps every MIR local that is a scalar or scalar pair and whose address is never taken in IR locals instead of the shadow stack, and addresses the rest relative to the frame.
- **Register allocation, validated.** Linear scan over seven callee-saved registers, with spill weights by loop depth and rematerialised constants. Every allocation is checked before use (liveness recomputed; no two live locals share a home; saved and zeroed registers); a rejected one falls back to memory. This is the only pass with translation validation.
- **IR optimiser, outside the trusted base.** Inlining (small callees and single call sites), constant folding with the interpreter's arithmetic, copy coalescing, small copies and fills turned into loads and stores, dead code, CFG clean-up, unreachable functions. The supervisor validates its output again. Profiles are versioned (`v1`); the hot-function list exists in the format, but nothing collects usage profiles yet. One semantic difference: inlined calls do not count towards the call depth, so deep recursion traps later than in the interpreter.
- **Numbers (QEMU TCG; instruction counts exact, cycles noisy).** Storage path in one cell: 23,829 → 13,240 instructions per operation. Fused: 36,984 → 18,979, so the fused rung went from 1.63× to 1.43× one cell, and is 7–8× faster than the sandbox rung in cycles. Code: 600–880 KiB → 155–223 KiB per cell. IR code is still about 10× slower than the same cell built natively (39,000 vs 3,650 cycles per operation). Compile cost per cell on the host: optimiser 20–30 ms, lowering 7–10 ms.
- **Bug-report tuple.** An IR cell's trap prints the IR hash, compiler digest (SHA-256 of the compiler's sources, features and toolchain), CPU profile, optimisation profile (encoded, so the report alone pins it), the code hash, the trap and the request. Test (`cargo xtask bugreport`): a planted miscompilation reachable only without `lzcnt` crashes a cell on QEMU's `qemu64`; on QEMU's `Haswell` it does not happen; built pinned to the tuple, the `Haswell` machine produces the same code hash and the same crash. Both "machines" are QEMU CPU models on one host, with the same compiler binary.
- **Native-code cache, signed by the TPM.** init drives a TPM 2.0 (TIS) itself: `TPM2_CreatePrimary` derives an HMAC key in the owner hierarchy (the same key every boot, never released), `TPM2_HMAC` signs each entry, and an entry is used only if its signature checks out. Test (`cargo xtask cache`): a planted bug crashes the sandbox host, and its four cells come back from the cache with signatures checked by the TPM (swtpm); setting up the sandbox took 716 ms instead of 1,315 ms (only lowering is skipped, the optimiser still runs). Without a TPM, the fallback key is used and labelled, and a tampered entry is refused and compiled again. The MacBook Pro has no TPM 2.0 that we know of, so it gets the fallback.
- **Not done:** translation validation for instruction selection and the optimiser's passes (the optimiser is outside the trusted base instead); cross-cell inlining of fused calls (the call goes through a function pointer and a message built in memory, about 3,800 instructions per fused call remain); usage-profile collection.

### Phase 10: Desktop and idle efficiency

- Compositor cell, native UI toolkit, input stack, audio.
- Event-driven idle, dropping code pages of idle cells, on-demand services.
- Energy budgets in passports.
- From the optimisation review (2026-12-14), in this order: placement changes deferred away from frame and input deadlines; quarantine of requests that crash a cell deterministically, with capped replays; frames handed over between cells instead of copied (compositor buffers first, then the file system, block and pager paths); lowering a fused group as one unit; bounds checks removed where proven. Dirty-only checkpoints follow once the mixed-state checkpoint bug is fixed.

**Done when:** a graphical desktop idles below 400 MB of RAM.

**Status: done-when met (2026-12-14), in QEMU (TCG) only; the rest of the phase is in progress.**

- **Desktop.** A compositor cell owns the display and draws windows with title bars, a pointer and a top bar with a launcher; windows are raised by clicking and moved by dragging. Two input driver cells (virtio keyboard and tablet, behind the IOMMU) use MSI-X, which the substrate now supports. Two apps, Notes (a text area) and Monitor (RAM in use and cells running), are cells that start on demand when their launcher button is clicked (about 0.6 ms each to start under QEMU). An app's window is its own heap pages, attached to the compositor; the compositor signals the app's notification when it has an event, so an idle app sleeps. The toolkit is about 230 lines: surfaces, a 5×7 font scaled by two, buttons and a text area.
- **Idle.** The substrate's timer runs only while a thread runs. Test (`cargo xtask desktop`): the launcher is clicked through QMP, text typed with the virtio keyboard and checked, both apps open, then nothing for 10 seconds: 1 wakeup from idle and 0 timer ticks (the wakeup is the serial line delivering the next shell command).
- **Memory.** With the desktop and both apps open, 22 MiB of usable RAM is in use (33 MiB before the two fixes below). Counting the substrate's image (7 MiB) and boot memory the substrate never reclaims (52 MiB), 81 MiB. `mem` in the shell prints where init's memory went, cell by cell. Two fixes came out of it: each cell's memory block is now sized to what it is given (it was a fixed 768 KiB, of which cells used about a third), and init's compiler heap grows on demand instead of taking 8 MiB up front. What is left: 15 MiB in cells' blocks (an 8 MiB block for the sandbox host and its IR cells, half of it used; 200–500 KiB per native cell, mostly its 64 KiB stack and 96 KiB of page tables) and about 5 MiB in init's heap. This is far below the 400 MB target, but the comparison is not like-for-like: there is no font rendering beyond a bitmap font, no images, no GPU and two tiny apps, and five IR cells sit compiled and dormant in the sandbox. Init now gets the largest free run of RAM (159 MiB of a 256 MiB guest) instead of a fixed 32 MiB.
- **From the review, done:** placement changes wait for input to settle (the compositor reports input; a move asked for within 500 ms of it is deferred, and the test sees kv's promotion deferred during input and done afterwards), and capped replays with per-client quarantine (above, under kernel undo).
- **Energy budgets.** A passport's energy budget is CPU time in nanoseconds, a stand-in until the substrate reads energy counters (RAPL on Intel). The substrate charges each thread's time in user mode to its current passport, and a reply hands what is left back to the caller, so one budget covers a request across cells. A request that has spent its budget is marked exhausted and keeps running, but only when nothing of its priority with budget left is ready. Test (`energy MS` in the shell, in the cells test): the same ping benchmark spent 17 ms of a 10 s budget, and ran out of a 1 ms budget and finished as background work. The thread that starts a budgeted request is not charged itself, because its current passport is the one it received, not the one it sends.
- **Dropping idle code pages: measured, not built.** Native cells' code is 10–40 KiB each, about 0.5 MiB for all of them, so dropping it would save little. The memory that matters for idle cells is IR code compiled for cells that may move into the sandbox (about 1 MiB here) and each cell's 64 KiB stack. Compiling on demand from the cache, and stacks that grow on demand, are the better fixes.
- **Audio.** A sound cell drives virtio-sound (virtio 1.2 §5.14) behind the IOMMU and serves an `Audio` interface: 16-bit stereo at 48 kHz, a generated tone or a buffer from an attached frame. It starts on demand, so an idle desktop does not pay for it (about 2.8 ms to start under QEMU), and it releases the stream after each sound. Its requests that play sound are irreversible, so a crash mid-sound is not replayed into a second sound. Test (`cargo xtask audio`, QEMU 8.2 or later): `beep 440 500` in the shell, QEMU's WAV backend records the output, and the test measures 440.4 Hz from zero crossings over 23,696 non-silent frames (the cell asked for 24,000; 440.4 is the nearest square wave with a whole number of samples per period). Not done: mixing several clients, input (microphone), latency targets, and the real-time partition the Extensions section describes. `cargo xtask run` uses the host's audio (CoreAudio on macOS). The MacBook Pro's own audio is HDA, which has no driver cell.
- **Native-code cache on disk.** With a TPM-backed key, cache entries are files (`code-<key>`) in the file system, so the cells on the sandbox rung boot without being compiled again. The disk is outside what init trusts: an entry is parsed with checked lengths and used only if its TPM signature checks out, so a forged or torn file costs a compile, not wrong code. The supervisor never calls a cell itself (it could deadlock), so a second thread in init does the file-system calls and reports back like any event. The host starts after the native cells, once the entries are read. FLUIDFS0 now holds files of up to 1 MiB (was 64 KiB). Files are written in pieces as staged writes, which reach the directory only when committed, so a crash leaves the old file or the whole new one. `fs` now serves several clients, each with its own frame. Test (`cargo xtask cache`, QEMU TCG, swtpm): the first boot compiles and stores four entries (860 KiB). The second boot has one byte of one stored entry flipped on the disk image. It reads the four files in 76–78 ms, loads three, refuses the flipped one and compiles it again. Sandbox setup fell from 1,060 ms to 719–758 ms; the optimiser still runs (see Risks).
- **Bounds checks left out where an earlier one covers them.** Once `addr + end <= mem_size` has been checked, it holds until `addr` is written again, because memory never shrinks while code runs. A forward analysis over each function's control-flow graph (`cellir::bounds`) tracks these facts through copies and through `addr + constant`, intersecting them where paths join. The lowering then leaves out every check that a fact covers. Results:
  - In the four sandboxed cells, 55% of the bounds checks are left out (12,342 of 22,559), and code is 20–22% smaller (store: 223 → 177 KiB).
  - On the storage path (QEMU, exact instruction counts), one cell went from 13,244 to 12,552 instructions per operation (−5%), and the fused rung from 18,992 to 17,529 (−8%, now 1.40× one cell).
  - The differential test generates repeated and derived accesses near the end of memory. It leaves out 861 of 23,050 checks and agrees with the interpreter. With the analysis deliberately broken (ignoring the offset), the test fails at once.
- **Frame handover: measured, not built.** Handing frames between cells pays only where data is copied at a cell boundary. In this system that happens in only one place, the file system. There, `fs` copies each block from the block driver's frame into the client's. Compositor surfaces are already shared, the block driver already DMAs into a shared frame, and the pager's copies go to and from its own store (they are the paging itself). Measured with `bench fs` in the shell (cells test, QEMU TCG): a read of 3,840 bytes through `fs` and the block driver takes about 244,000 cycles, and the copy takes about 2,300 (0.9%). On real hardware the IPC and device costs drop, but so does the copy. A rough estimate (not measured) is that the copy matters only for large sequential reads near the disk's bandwidth (several GB/s on NVMe), where copying would take a real share of a core. Handover is deferred until requests are larger than a page, or until a networking path moves bulk data.
- **Fused calls trimmed.** The profile above (Risks) showed that the overhead was plumbing, not the switch between cells. The callee now takes the call's words as plain values and goes straight to the operation. Before, it built a message and decoded it again, copied the words as an array through memory, made an atomic store that the IR compiles as a call into `core`, and went through an extra closure. The caller now gets the value back with the status in the context word, with no `Option` or `Result` built in memory. Storage path on the fused rung (QEMU, exact instruction counts): 17,529 → 16,497 instructions per operation (−6%). That is 1.31× the same code in one cell, down from 1.40×. No change to the IR or the compiler.
- **Not done yet in this phase:** nothing on the fused rung: lowering a fused group as one unit was tried and dropped (2026-12-15, see above). The desktop runs only in QEMU: the MacBook Pro needs the parked USB HID work first.

### Desktop and user space (stages D1–D6, after Phase 10)

A usable desktop on the Phase 10 compositor, in six stages, each ending with a QEMU test: D1 text and toolkit, D2 the app model, D3 files and a file picker, D4 a terminal, D5 settings, D6 measuring and hardening. Goal 1 sets the order: the app rules (D2) come before any app that touches files.

**Done when:** an app can open and save a user-picked file, a terminal and a settings app work, every new cell recovers from injected crashes, and the desktop with every app open stays far below 400 MB and near zero idle wakeups.

**Status: D1 to D4 done (2026-12-15), in QEMU (TCG) only.**

- **Fonts, rasterised at build time (decided 2026-12-15).** DejaVu Sans, Sans Bold and Sans Mono (free Bitstream Vera licence) ship as font data; our own TrueType reader and rasteriser (`crates/fontgen`, written from the specification, exact signed-area coverage) turns them into 8-bit coverage atlases on the build machine. No font parser runs inside the OS, which keeps a classic attack surface (FreeType and Windows font-parser CVEs) out entirely. User-installed fonts would need a sandboxed rasteriser cell later. The code stays original; the fonts are the one third-party input.
- **Toolkit and chrome.** The toolkit gained a light and dark theme, anti-aliased shapes, buttons with hover and pressed states, text fields, a wrapping editor, lists and toggles, still without allocation. The compositor draws title bars with minimise and close buttons, shadows and a top bar with the launcher and a button per window, at 1024x768. Events carry key codes, modifiers, motion, the wheel and focus. A closed app exits and its memory goes back; the compositor reuses freed slots. Heaps may be 1 MiB (window surfaces); IR cells stay at 256 KiB.
- **Apps have no ambient authority.** An app is a cell marked `app=yes`. The supervisor refuses an app manifest that asks for hardware, objects of its own, launching, an endpoint or any service beyond `display`, `files` and `settings`; the rule is a pure function with unit tests and a Kani proof. System information needs a declared `sysinfo=yes`. Files reach apps as handles the user grants through a picker, held server-side per app badge, because the substrate's replies cannot carry capabilities (the Capsicum and xdg-desktop-portal model; see D3 below).
- **Who a window belongs to.** Title bars lead with the supervisor's name for the cell, so an app titled "Notes" shows as "Intruder — Notes". Only driver cells may send input, so an app cannot type into other windows. This is a first step towards the trusted path, not the trusted path itself.
- **An app crash costs only its window.** The compositor runs one priority above other cells and checks that a window's frames still exist before reading them. This holds on one processor; multicore needs a read-or-fail substrate call or frame handover.
- **Documents and the picker (D3).** A `documents` service cell keeps the user's files under `home/` and is the only way apps reach them; no app may use the file system itself. `pick` shows a modal picker that the service draws in its own window, which the compositor marks as a system window (a blue stripe and "(system)" on any non-app cell's title bar), and answers with a handle to the one file the user chose, readable, and writable when saving. Saves are staged and committed whole. Browsing, making folders, renaming and deleting need a declared `documents=yes` (the Files app), which the service learns from the supervisor, not from the app. Folders are empty entries named with a trailing `/` on the flat file system (64 entries, 42-byte paths): enough for a demo, not for real use. Init's capability table doubled to 1 MiB, because large app windows take one slot per page.
- **Terminal and ush (D4).** The Terminal app runs `ush`, a user shell, inside its own cell. It is not the system shell on the serial console: it has exactly the terminal's declared authority (`documents=yes` and `sysinfo=yes`), so it can manage the user's documents and read memory figures, and cannot reach the disk outside `home/`, devices, other cells or the network, or start anything. With no ambient authority there is nothing like `sudo` to escalate to. Commands run in-process, so a crashing command costs the terminal's window and kernel undo restarts it. Running each command as its own cell, with capabilities passed explicitly (the Unix model done the Fuchsia way), needs several instances of one cell and a byte-stream interface, and is deferred until a command needs authority the terminal lacks. The supervisor's cell table grew from 24 to 32 entries.
- **Resizable windows (D4 follow-up).** Notes, Files and Terminal windows can be resized from a corner grip and maximised. Memory follows the window instead of being reserved for the largest size: a manifest's `heap=` covers the opening size and `grow=` the limit, and the supervisor's `GROW` call lends frames from a pool it carves lazily (at most 16 MiB). When the cell stops, the supervisor revokes the lent frames, which destroys every copy (the compositor's view included), zeroes them and lends them again later; a substrate memory is a watermark, so pooling is how frames are reused without a free list in the verified substrate. A heap does not shrink while the app runs. The compositor now composes into an off-screen band buffer and copies finished bands, which removes the half-drawn frames seen while dragging. Address-space objects are sized from the manifest (page tables for the heap and received frames). Trade-off: an app can hold up to 2.8 MiB more while running, and the pool's frames stay with init once carved (they are reused, not returned).
- **Test.** `cargo xtask desktop` closes and reopens Notes, types wrapped text, saves it through the picker, has the Files app list it and make a folder (both checked on the disk image from the host), and launches a hostile test app (only in test builds) whose system-information, cell-information, launch, key-injection and document attempts (guessing 32 handles, listing, opening by name) are all refused; crashing it leaves the desktop running. It also types five `ush` commands into the terminal and checks their output and the document written with `>`. 26 MiB of usable RAM with five apps and the documents service open (25 after D3), 1 wakeup in 10 idle seconds.

### Phase 11: Security hardening

- Measured boot, full-disk encryption, trusted path for prompts.
- App capabilities granted by user actions (file picker), default-deny networking, information-flow labels.
- Side-channel policies, transparency log and threshold signing for updates, hash-chained audit log.

**Done when:** an external security review and red-team exercise find no path from an untrusted cell to the substrate or to another cell's secrets.

### Phase 12: Extensions

In order of value and dependency: transactional system state, shadow policies, persistent resume, real-time partitions, queryable system, then accelerator and remote placement.

### Parallel tracks

- **Verification:** model-check substrate invariants from Phase 1; start full proofs once the substrate interface stops changing (after Phase 5); verify the IR semantics alongside Phase 4 onward.
- **Testing:** fuzzers generated from the IDL, fault injection and differential testing in CI throughout.
- **Security:** threat modelling at every phase, not only in Phase 11.
- **Real hardware:** measure on real machines alongside QEMU as soon as the drivers allow, so optimisation targets real bottlenecks.
- **Documentation:** keep this doc and the substrate specification current at the end of each phase.

## Risks and open problems

- **The IR compiler is the trusted core of the fast rungs.** A bug in it weakens the fused and sandbox rungs, and translation validation for an optimising compiler is still research. Phase 9 narrowed what is trusted to the validator, the register-allocation checker and instruction selection; instruction selection has no validator yet.
- **The sandbox host is trusted and unverified.** It translates slots, addresses and IPC buffers for every IR cell on the sandbox rung, so a bug in it breaks isolation between those cells. It must be shrunk (ideally moving slot and address translation into the IR compiler's generated code or the substrate) and covered by tests and proofs before Phase 6 puts real drivers on it. Done at the start of Phase 6: every decision the host makes (which system calls a cell may make, how its slots and pointers are confined, which message words are copied) is now a pure function in a small crate, with Kani proofs that only listed calls pass, slot windows never overlap, accepted pointers lie inside the cell's memory and copies stay inside the IPC buffer. The host itself is still about 570 lines of trusted mechanism (copying, locks, direct calls), so its size did not really shrink. The bigger cut, having the substrate enforce each cell's slot window, was made on 2026-12-14 for every call except direct calls (see *Still to fix*).
- **Compiled IR is still slower than native.** After Phase 9 code is about 10× slower than native Rust on the storage path (QEMU TCG cycles) and 155–223 KiB per cell. Further optimisation inside the trusted back end raises the verification burden of the first point; optimisations at the IR level do not.
- **Migration state is written by hand.** Each interface serialises its own state (one page at most) for a move, and a mistake there silently loses state. Capabilities a cell holds do not move yet. A generated serialiser, or moving the cell's whole heap, is needed before the fused rung.
- **The supervisor is the placement mechanism and is trusted.** It enforces the invariants, so a bug in it (or in the mover thread) can put hostile code next to trusted code. Since 2026-12-14 its decisions (manifests, memory, fusing, moves) are pure functions with tests and Kani proofs (`supervisor-core`); the mechanism that acts on them is still trusted and covered only by the QEMU tests.
- **Dormant sandbox instances cost memory.** Every cell that may move into the sandbox is compiled at boot and kept ready, about 155–223 KiB of code per cell after Phase 9. Compiling on demand (and caching) is the fix, at the price of a slower first move.
- **Paged cells trust their pager, and lose kernel undo.** A cell with a pager hands it its whole address space (as an L4 task trusts its pager), and its crashes go to the pager, which reports them and leaves the cell stopped. A capability to only the paged window, and passing crashes back to the supervisor, are needed before ordinary cells are paged.
- **The ECS gives no parallelism yet.** The batch plan is proved, but every cell has one thread, so systems run one after another. Multicore (O4) comes first.
- **Memory keys stop data accesses, not all control-flow hijacks.** Compiled code is scanned (and padded) so it holds no `wrpkru` or `syscall` at any byte offset, and every host `wrpkru` checks the value it wrote (ERIM-style, since 2026-12-14). A hijack can still open other cells' keys through a closing gate, or reach a host return address on the shared stack. A separate host stack and a trusted per-thread identity are needed before the rung is relied on against hostile code, and there are only 15 keys.
- **Fused cells share fate and an unoptimised call path.** A trap in a fused server rolls back its client's whole request, and debug output from a rolled-back request is not withdrawn. After the Phase 9 optimiser a fused call still costs about 3,800 instructions of plumbing, so the fused rung is about 1.4× one cell, not "close to monolithic".
- **Splitting fused cells live** requires strict per-cell heaps and no cross-cell pointers. Theseus shows parts of this work; it is the riskiest runtime feature. Lowering a fused group as one unit would make it harder (code inlined across the cells must be de-optimised, as HotSpot does, before the group can split), which is one more reason it was dropped; a split in the middle of a request still needs a safe point.
- **The compositor sees every window.** It reads every app's surface and decides what is on screen, so it is trusted with what the user sees and types; a compromised compositor can spoof any window. Keeping it small, and a trusted path for prompts that does not go through it (Phase 11), are the mitigations. Since D1 it also draws all window chrome and the top bar, which grew it to about 900 lines; the file picker (D3) lives in the documents service, not in the compositor. The system-window mark is only as trustworthy as the compositor; it is not a trusted path.
- **Reading other cells' frames relies on one processor.** An app that crashes has its memory revoked while the compositor may still map its window. The compositor's higher priority and a check before each read make this safe on one processor only (D2); multicore needs a substrate call that reads a frame or fails, or frames handed over.
- **Handing frames over instead of copying** needs every interface that moves bulk data to transfer ownership, and kernel undo must know who owns a frame at each checkpoint.
- **Irreversible side effects limit undo.** The outbox replays calls between cells and device effects exactly once, but device effects are logged around, not deferred: when a driver crashes in the middle of one, the replay can only repeat it (where that is harmless) or report `UNCERTAIN`.
- **Timing nondeterminism:** moving boundaries changes timing and can expose races. Request logs and deterministic replay mitigate this.
- **Verification effort:** the substrate must stay tiny, and full proofs should start only once its interface is stable. seL4's proofs took on the order of 20 person-years.
- **Uneven hardware:** memory-protection keys and IOMMU quality vary across CPUs, so some rungs will be missing on some machines.
- **Debugging on real hardware is blind at first.** The first target (a 2017 MacBook Pro) has no serial port, so a crash before the framebuffer console is up shows nothing. Mitigations: bring up the framebuffer console first, test every step in QEMU with the same firmware path, and later add a debug channel (USB debug or a log kept in memory and read after reboot).
- **Chicken-and-egg hardware swaps:** replacing a boot-critical component depends on the generic fallback drivers being good enough to boot and fetch the right driver.
- **Scope:** building the substrate, IR and drivers from scratch is a multi-year effort. The roadmap keeps every phase small, testable and usable on its own.
- **Ecosystem:** drivers and applications are the real cost of any new OS. Driver VMs and a narrow initial hardware target are the practical path.

## Prior art and what is new

The individual ingredients exist; their combination, centred on runtime-chosen boundaries, does not as far as we know.

| Idea | Existing work |
| --- | --- |
| Isolation by language safety | Singularity (Microsoft Research), Theseus |
| Verified microkernel | seL4 |
| Driver crash recovery | Nooks / shadow drivers, MINIX 3 |
| Exactly-once replay with request ids and completion records | RIFL (Lee et al., SOSP 2015), idempotency keys in web APIs, the transactional-outbox pattern |
| Hardware protection-key isolation | Intel PKS / MPK; ERIM, Hodor, libmpk; Wasmtime's MPK-packed instances |
| User-space drivers | Windows UMDF, macOS DriverKit, Fuchsia, Redox |
| Profile-guided recompilation | Android ART |
| Batch packet processing | FD.io VPP |
| Queryable file metadata | BeOS BFS |
| Transactional system state | NixOS, OSTree (on disk only) |
| Persistent single-level store | EROS, KeyKOS |
| Location-transparent resources | Plan 9 |
| File access granted by a user's pick (powerbox) | Capsicum, the E language's powerbox, macOS sandbox open panels, xdg-desktop-portal |
| Window labels apps cannot forge | EROS Trusted Window System, Qubes OS window borders |
| Native toolkits without a web engine | Haiku's Interface Kit, Redox's Orbital |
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
5. A uniform ECS policy layer spanning pages, connections, files, cells and windows.

The extensions add three more firsts: live, running-state transactions for the whole system; policies proven on the user's own recorded workload before adoption; and one placement mechanism spanning isolation, accelerators and other devices.
