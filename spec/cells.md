# Cells v0

Status: **implemented in Phases 2 to 4.** This describes what a cell is on disk,
what the supervisor gives it, and how cells talk. The substrate knows none
of this; it is convention between the supervisor (`crates/init`), the
runtime (`crates/rt`) and the cells.

## 1. Format

A cell is an x86-64 ELF executable linked with `crates/rt/user.ld`: text
(read + execute), read-only data and read-write data, at 4 MiB. Its
**manifest** is text in the section `.fluid_manifest`, written with
`rt::manifest!`, inside the read-only segment and also covered by a
`PT_NOTE` program header so it can be found without section headers.

The manifest is `key=value` lines:

| Key | Meaning |
| --- | --- |
| `name` | the cell's name (required) |
| `provides` | the service it serves on its endpoint |
| `uses` | services it calls, comma-separated, in slot order; `name?` is optional |
| `ports` | `first+count`: an I/O port range |
| `irq` | `isa:N`: a legacy interrupt line; `msi`: a message-signalled interrupt (MSI-X entry 0 of its PCI device, Phase 10) |
| `pci` | `vendor:device` (hex): a PCI function to drive; `vendor:device#n` for the n-th such function |
| `heap` | pages of zeroed, physically contiguous memory (at most 2304 since 0.3.0; at most 64 for an IR cell in the sandbox) |
| `checkpoint` | `yes`: keep copy-on-write checkpoints of the cell's memory (§4) |
| `secrets` | `yes`: the cell holds secrets, so it never shares an address space (§6) |
| `placement` | `yes`: the cell is the placement policy and gets the board (§6) |
| `memory` | `N`: pages of untyped memory and its own table, to make frames itself (at most 512; the pager, §7) |
| `pager` | `SERVICE`: its page faults go to that service instead of the supervisor (§7) |
| `start` | `demand`: registered at boot but started only when a launcher asks (§10) |
| `launcher` | `yes`: may ask the supervisor to start `start=demand` cells (§10) |
| `notify` | `yes`: gets a notification in slot 12 without an interrupt, to sleep on (§10) |
| `slots` | `N`: extra capability slots for frames it is handed (at most 12,096 since 0.3.0, a table of 256 pages; the compositor, §10) |
| `app` | `yes`: an app, held to the app rules (§11): a window and app-facing services, nothing else |
| `sysinfo` | `yes`: an app that may ask the supervisor for `MEMINFO` (a permission it declares, §11) |
| `documents` | `yes`: an app that may manage all the user's documents, not only those the user picks for it (the Files app, §12) |
| `grow` | `N`: the heap may grow to N pages while the cell runs, for a larger window (§13) |
| `fpu` | `yes`: its thread may use x87/SSE, saved by the substrate (`THREAD_FPU`; std app cells, §14) |
| `arena` | `N`: up to N pages at `ARENA_BASE`, lent on demand for its allocator and stack (at most 4096; std app cells, §14) |
| `fonts` | `yes`: the system's fonts mapped read-only at `rt::fonts::BASE` (§14) |
| `title` | the launcher's name for an app, 1 to 16 bytes; its name, capitalised, if none (§14) |
| `assistive` | `yes`: an assistive cell (a screen reader), which reads and drives every cell's accessibility tree; never an app (§14) |
| `syssettings` | `yes`: an app that may change the system's settings, not only its own (the Settings app, §14) |

A manifest cannot declare its own trust: that comes from how the cell was
built (§6).

The same source can also be built to cell IR (Phase 4, `spec/ir.md`)
through the rustc backend; then the manifest is the module's
`fluid.manifest` custom section. The supervisor decides at load time
which build runs, which is the rung (§5).

## 2. What the supervisor grants

Each cell gets a new address space, capability table and single thread
(so its untrusted code satisfies I7), a 64 KiB stack, an IPC buffer, and
exactly what its manifest names, in these slots:

| Slot | Contents |
| --- | --- |
| 1 | the endpoint it serves (`provides`), receive rights |
| 2–9 | endpoints of the services it uses, send and grant rights, badged with the cell's id |
| 10 | I/O ports (`ports`, or the device's I/O BAR) |
| 11, 12 | the interrupt and a notification to bind it to (`irq`); slot 12 alone with `notify=yes` |
| 13 | its own address space (to map frames clients attach) |
| 14 | an `IoSpace` bound to its PCI device, when there is an IOMMU |
| 15 | send-only endpoint to the supervisor, for `READY` |
| 16 | the same, for `COMMIT`, only in cells with `checkpoint=yes` |
| 17 | a frame holding the state it moved in with, only after a move (§6); the server loop deletes it |
| 18, 19 | the placement board (read-only frame) and its notification, only in the policy cell (§6) |
| 20, 21 | its own capability table and `N` pages of untyped memory, only with `memory=N` (§7) |
| 22–47 | free, for received capabilities |
| 48– | copies of its heap frames, to attach to servers |

For `pci=` it also maps a read-only copy of the device's configuration
space at `PCI_CONFIG` and each memory BAR (up to 4 MiB) uncached at
`DEVICE_BASE + n × BAR_WINDOW`. It never gives a cell a thread
capability or configuration-space access, and gives untyped memory and
a table capability only to a cell whose manifest says `memory=` (carved
from the cell's own memory, so revoking that still takes everything).

Each cell's objects are carved from a `Memory` capability of its own, so
one `revoke` takes all of it back. Its service endpoint is made from the
supervisor's memory instead, and outlives restarts, so clients keep their
capabilities. Faults of every cell go to the supervisor's fault endpoint,
badged with the cell's id (§4), except those of a cell with `pager=`,
which go to its pager's endpoint with the same badge (§7).

## 3. Interfaces (IDL)

`rt::interface!` declares an interface once:

```rust
rt::interface! {
    pub trait Block, client BlockClient, serve serve_block {
        1 Idempotent fn capacity();
        2 Idempotent fn read(block);
        3 Replayable fn write(block);
    }
}
```

It generates the trait, an IPC client implementing it, a server loop, and
`BlockClient::OPS` with each operation's replay marking:

- **Idempotent**: no lasting effect; may be re-sent freely.
- **Replayable**: has an effect, but re-running it against the restored
  checkpoint gives the same state.
- **Irreversible**: an effect outside the cell (bytes on a wire, input
  consumed); never re-sent.

Wire format: the label is the operation number and the words are the
arguments (`u64` each). The reply label is 0 (ok) or 1 (error) and word 0
is the value or error code. Label `0xa77a` is the built-in `attach`, which
hands the server one frame capability for bulk data; servers map it, and
drivers make it reachable by their device through their `IoSpace`.

The trait is placement-agnostic. On the sandbox rung (§5) the client's
code is unchanged: its call still names the endpoint, and the sandbox host
turns it into a direct call of the server's request handler. A stub that
gets `NOT_ATTACHED` from a server that was restarted between requests
attaches its frame again and retries.

## 4. Kernel undo (v1)

When a cell crashes (any fault it does not handle), the supervisor puts it
back into a known state and the request it was serving is resolved by its
IDL marking.

**Restart (every cell).** The supervisor revokes the cell's memory, which
destroys its thread; the substrate fails the in-flight `call` with
`NoReply`. The cell is loaded again from its image, behind the same
endpoint, and resets its device as part of starting. Its server loop sends
`READY`; the supervisor reports the time from the first crash to `READY`.
The image is the checkpoint, which is right for drivers (device state is
reset anyway) and for the file system (its state is on disk, and FLUIDFS0
never overwrites live data, so a write cut short leaves at worst leaked
blocks).

**Copy-on-write checkpoint (`checkpoint=yes`).** For cells whose state
lives only in memory. After each request, before replying, the server loop
calls `COMMIT`; the supervisor saves the cell's registers and makes its
writable pages (data, stack, heap) read-only. The first write to a page
faults to the supervisor, which copies it to a shadow page and makes it
writable. On a crash the supervisor copies the shadows back, restores the
registers, abandons the in-flight request (`NoReply`) and resumes the cell
at the end of its last completed request. Costs: an IPC round trip per
request, a fault and a 4 KiB copy per page written, and a shadow page per
writable page. Measured under QEMU (TCG), a `put` to the key-value cell
takes about 75 µs with checkpoints and 15–25 µs without; a rollback takes
about 0.2 ms.

**Replay.** The client stub holds its request until answered. On `NoReply`
it re-attaches its shared frame and re-sends `Idempotent` and `Replayable`
operations (up to 8 times); an `Irreversible` operation fails with
`RESTARTED`, because the stub cannot tell whether its effect happened.
A request that crashed its server on the first try and on every replay
is treated as the cause (Phase 10): the stub fails it with
`QUARANTINED`, prints that it did, and from then on fails the same
request (same endpoint, operation and arguments; the last 8 such) without
sending it.

Since 0.1.1 quarantine also holds across clients. The supervisor learns
which request a cell was serving when it crashed (a native cell's request
note at the top of its stack, `rt::cell::REQUEST_NOTE`; the sandbox host's
`CRASHED` message for an IR cell) and counts crashes in a row on the same
request (its operation and first four words). After 9, with no request
finished in between, the request goes on the cell's quarantine list, which
the supervisor keeps across restarts and moves. The server loop reads the
list (`QUARANTINE`) when it starts and after every rollback, and refuses
those requests from every client with `QUARANTINED` without running them.
The placement policy demotes a sandboxed cell with a quarantined request
and never promotes it again.

Not yet: deferring external effects until a request commits (the outbox
logs them, `rt::outbox`), and checkpoints of device state.

## 5. Placement and the sandbox rung (Phase 4)

A cell's source builds two ways: native x86-64 (the address-space rung:
its own address space, as above) and cell IR (`spec/ir.md`). Where each
cell starts is a build-time list (`FLUID_SANDBOX`); since Phase 5 a policy
cell can move cells between the rungs while they run (§6). Placement
never changes a cell's
source: `rt` has an IR mode, selected by the `fluid-cell` target, in which
system calls, the IPC buffer, `map_attached` and the clock go through
imports.

**Loading.** For every cell placed in the sandbox the supervisor decodes
and validates the IR, compiles it (`cellir::x64`), copies the code into
fresh frames, vouches for them (`VOUCH`, spec I7/O1) and deletes its
writable capabilities to them. All the cells share one address space with
the sandbox host (`crates/cells/src/bin/sandbox.rs`), each with its own
memory region, code, record (`rt::sandbox::Instance`), capability window
and host thread. Layout and slot windows are in `crates/rt/src/sandbox.rs`.

**What an IR cell gets.** The same slots as §2, in a window of the host's
table, except PCI devices (refused for now) and its own address space
(the host maps attached frames for it, into a 64 KiB attach window at the
end of its memory). Its memory is fixed at load (no growth yet). Heap
pages (`heap=`) are part of its memory: the IR linker reserves them,
page-aligned, at `__fluid_heap` (which `rt::cell::heap` returns in IR
mode) and records their offset in the `fluid.heap` custom section; the
supervisor backs them with consecutive frames and puts copies at slots
48– as for a native cell, so the cell can attach them to servers. The
shell runs this way in the sandbox test, with its three heap pages
attached to the console driver and the file system.

**The host** is trusted code, like the supervisor: it shares the address
space with every IR cell. It translates each system call: slot numbers
through the cell's window (anything outside is `InvalidCap`), addresses
through the cell's memory (out of range stops the cell), and the IPC
buffer to and from the thread's real one. Calls that could change the host
(retype, derive, threads, spaces, ports or interrupts beyond the
manifest) are refused. These rules are pure functions in `crates/sandbox-core`
(the allowlist of system calls and which arguments are slots, the slot
windows, the pointer check, the words copied between IPC buffers),
unit-tested and model-checked with Kani: only the listed calls pass,
every slot argument lands in the cell's own window, windows never
overlap, an accepted pointer range lies wholly inside the cell's memory,
and copies stay inside the IPC buffer. The host keeps the mechanism:
copying, locks, the attach window and direct calls.

**Direct calls.** A `call` on a `uses` endpoint whose provider is another
IR cell in the same sandbox runs the provider's request handler (the
`fluid_dispatch` export, `rt::idl::dispatch_direct`) on the caller's
thread. The host still checks the caller's capability (`IDENTIFY`: badge,
and `Grant` for capabilities), copies words, passport and capabilities as
IPC would, and saves and restores the provider's context around the call.
Each cell has a lock held while its code runs; a blocking system call
releases it unless a direct call into that cell is in progress. A
direct call into a cell whose own thread is inside a request (it has
received one and not yet gone back to its receive) goes through the
cell's endpoint instead and waits there, so one request never
interleaves with another (since 2026-12-14). Calls from other rungs reach the
same cell through its endpoint as before.

**Faults: per-cell recovery.** A trap in an IR cell (bounds, a bad
pointer passed to the host, a panic) ends that cell's code: the compiled
code unwinds to its entry. The host marks the cell broken, so no direct
call enters it, and reports it to the supervisor (`CRASHED`). Two cases:

- *On the cell's own thread* (a request that came through its endpoint):
  the thread waits for the supervisor.
- *In a direct call* (on a client's thread): the client's call fails with
  `NoReply`, exactly as if the server had crashed behind an endpoint, so
  its stub replays or fails the request by the operation's IDL marking.
  If the cell's own thread is itself busy in a direct call into another
  cell, the supervisor must not stop it there; the thread notices the
  mark when it returns and reports the crash itself.

The supervisor then recovers that cell alone: it stops the cell's thread,
fails the request the thread was serving (`THREAD_ABANDON_REPLY`), copies
its memory and globals back from their shadows, and starts the thread
again at the host's entry. Every IR cell has shadows: they start as its
initial state, so a cell without checkpoints is restarted from scratch
(attached frames are unmapped and received capabilities deleted first).
A `checkpoint=yes` cell commits after each request as in §4, with the
same copy-on-write page protection; only its pages are kept, not its
registers, because an IR cell's whole state is its memory and globals.
Rolling it back restores the pages written since the commit and
re-enters its server loop on a fresh stack (the `fluid_resume` export,
`rt::idl::resume`). The other cells of the sandbox keep running
throughout. A fault in the host's own code (a host bug) still stops the
whole sandbox, and the supervisor restarts all of it.

Measured in the sandbox test (QEMU TCG): a rollback of the IR key-value
cell takes 60–110 µs (5–6 pages), about the same as for the native cell;
restarting `ping` or `pinger` from scratch takes about 1.4 ms from crash
to ready (33 pages restored).

**Limitations.** Capabilities received and frames attached after the last
commit survive a rollback (as for native cells). Demoting a crashing cell to its own address
space is in §6.

**Measured** under QEMU TCG (one run; cycles are host TSC cycles, so only
the ratios mean much): a `Ping` call between two native cells over IPC
costs about 30,000–49,000 cycles; between two IR cells in the sandbox
about 52,000–60,000, of which about 3,000–4,000 is the host's crossing
and the rest is IR code on both sides (client stub and server handler),
because the Phase 4 compiler does not optimise: the same call inside one
cell costs about 1,100–1,600 cycles in IR against about 10 natively. The
crossing mechanism is thus roughly ten times cheaper than IPC here, and
the IR code quality, not the boundary, is now the cost to work on.

## 6. Placement policy and live migration (Phase 5)

Policy and mechanism are split as the design says: a **policy cell**
(`crates/cells/src/bin/placement.rs`, an ordinary native cell with
`placement=yes`) decides which rung each cell runs on; the supervisor
(mechanism) moves cells and enforces the two invariants whatever the
policy asks. A wrong or compromised policy can make the system slower,
never unsafe. The protocol is in `crates/rt/src/placement.rs`.

**Trust** comes from the build, never from the cell: `FLUID_THIRD_PARTY`
lists cells built from third-party code; the rest of what is built into
init is first-party. (Local code signing, a roadmap item, will replace
the list.) A manifest may only add `secrets=yes`.

**Invariants** (`placement::allowed`, checked by the supervisor at boot
and on every move): only first-party cells share the sandbox's address
space, so code that may be hostile stays behind a hardware boundary
(O1); and a cell with `secrets=yes` never shares an address space. A
cell also needs an IR build, a service endpoint and no PCI device to go
to the sandbox. A build that lists a third-party cell in `FLUID_SANDBOX`
gets "refused to place … in the sandbox" and the cell runs on its own.

**The board.** One page the supervisor writes and the policy cell maps
read-only (slot 18): for each cell its name, rung, trust, secrets,
whether it has an IR build, requests served, crashes, moves and whether a
move is in progress. Server loops report their load (`LOAD`, every 32
requests); crashes on either rung count. The supervisor signals the
policy's notification (slot 19) on every change and never waits for the
policy: it only answers its `MOVE` requests (0, or a `refused` code).

**Policy v1** (deliberately simple; Phase 7 rewrote it as ECS systems
with the same rules, §7): promote a cell on the address-space
rung to the sandbox once it has served 100 requests since its last move
without crashing (IR clients then call it directly); demote a cell in the
sandbox after 2 crashes since its last move, and never promote it again.

**Live migration.** With dynamic placement (`FLUID_PLACEMENT=policy`, the
default) the supervisor compiles every IR cell that may share the
sandbox at boot, and keeps those placed elsewhere dormant there (code,
memory and thread ready, thread not started). A move of cell C:

1. The supervisor marks C `MOVING` in its sandbox record if it is there,
   so no new direct call enters it, and hands a fresh frame to the
   **mover**, a second thread in init that sends `MIGRATE` with the frame
   on C's endpoint (unbadged: only the supervisor holds that capability).
   The supervisor cannot send it itself: the send waits until C takes
   it, and C may first need the supervisor (a checkpoint, a fault).
2. C's server loop takes `MIGRATE` between two requests, writes its state
   into the frame (`save_state`, an `interface!` built-in: a length word
   and at most 4,088 bytes), and calls `PARKED`. A cell whose state does
   not fit reports that, and the move is called off.
3. The supervisor tears the old placement down (native: revoke its
   memory; sandbox: stop its host thread and abandon the `PARKED` call)
   and starts the new one with the frame in slot 17: a native cell from
   its image, an IR cell from its initial memory (kept by the
   checkpoint, `Checkpoint::reset`). The server loop restores the state
   (`restore_state`) before anything else, commits it as its first
   checkpoint, then reports ready.

Requests that arrive during the move wait on C's endpoint and are served
by the new placement; IR clients fall back from direct calls to the
endpoint while C is `MOVING`. Clients never see the move.

Measured in `cargo xtask placement` (QEMU TCG): promoting the key-value
cell mid-`kvtest` takes 1.5–2.5 ms (its sandbox instance is already
compiled); demoting it takes 30–35 ms, most of it loading the native
image. Every `kvtest` check passes across both moves, and the table
(150 keys, 2,416 bytes) arrives intact.

**Limitations.** State is one page and is written by hand per interface
(`save_state`/`restore_state`; the default carries nothing, which is
right only for stateless servers). Capabilities a cell holds (attached
frames, received endpoints) do not move; clients re-attach. A cell that
never returns to its server loop cannot be moved. One move at a time.
Cells without an endpoint (the shell) cannot move, and neither can drivers: an interrupt, ports or a PCI function belong to one placement at a time and are not handed over yet, so a driver gets no dormant instance and stays on the rung it starts on. Dormant instances cost
their memory in the sandbox whether or not they are ever used. The
supervisor and mover are trusted: a bug in either can break the
invariants they enforce.

## 7. The ECS policy layer: paging and placement (Phase 7)

Policy cells are written as systems over components in packed columns
(`crates/ecs`): entities with generations, one sparse-set column per
component kind, systems that declare what they read and write, and a
batch plan that never puts conflicting systems in one batch and keeps
conflicting systems in order (both proved with Kani). Cells have one
thread, so batches run one after another today. Digests of component
state and a replay function give deterministic replay.

**Paging.** A cell with `pager=pager` has its faults sent to the pager
cell (`crates/cells/src/bin/pager.rs`), which has `memory=176`: 32
resident frames, each with a second capability mapped in the pager, and
a 128-page store. The client attaches its address space (`Pager`
interface, `attach`); a fault in its window at `PAGED_BASE` is answered
by copying the page in from the store, mapping a resident frame and
replying, which resumes the client. When no frame is free one is
reclaimed by the policy chosen with `reset`:

* `fifo`, the baseline: the page loaded longest ago, always written back;
* `ecs`: one entity per resident page with components home, use bits and
  age. Systems *sample* (the substrate's `page_bits` call reads and
  clears the accessed bits of all 32 mappings through the pager's frame
  capabilities, one call), *age* (shift right, accessed bit on top) and
  *pick* (oldest, clean first on ties). Only dirty pages are written back.

The pressure cell (`pressure.rs`) is the workload: 128 pages, a hot set of
16 + 12 pages and a cyclic scan over the other 100, from a fixed seed,
with every page's contents checked. `reclaim N` in the shell runs it
under both policies. `cargo xtask reclaim` (300 rounds, 21,600 touches,
QEMU TCG): fifo 6,279 faults and 6,247 write-backs, ecs 4,062 faults
(35% fewer) and 1,156 write-backs; time stalled fell by 30–55% across
runs (TCG timing is noisy; the fault counts are exact and repeatable).
The store is memory, so a stall is a fault round trip and a page copy;
with a disk behind it the gap would be wider.

Limits: the client trusts the pager with its whole address space (as an
L4 task trusts its pager; a capability to only the window is future
work). A crash of a paged cell reaches the pager, which reports it and
leaves the cell stopped: handing such faults back to the supervisor for
kernel undo is not done yet.

**Placement.** The policy cell's rules now live in
`rt::placement::policy` as three systems (*observe* the board, *track*
moves, *decide*), one entity per cell. A step is a pure function of the
policy's state and a copy of the board, so the cell journals every board
with the digest after the step, replays each 16 steps from the snapshot
taken before them, and reports a divergence (the placement test fails
on one). Host tests replay a scripted run, and show that a changed
policy diverges at a step replay can name.

**Not done in Phase 7:** device management as ECS systems waits for the
remaining Phase 6 drivers and hotplug, which give it devices to manage.

## 8. The fused rung (Phase 8)

Two IR cells in the sandbox can be **fused**: the client's calls to the
server become direct calls in compiled code (`spec/ir.md` §6, fused
calls), with no host and no message. `FLUID_FUSE=client>server` at build
time asks for it; the supervisor checks, and refuses with a reason, unless:

* both are active in the sandbox, first party and hold no secrets;
* both have `checkpoint=yes` (a fused group must be replayable);
* the client uses the server, the server has exactly one user, and
  neither is already fused.

**One recovery unit.** The group's entry (the client) runs every request;
the server's code runs inside it. When the entry commits a request, the
supervisor commits the server's pages too; when either traps, both roll
back to the last commit, and the request is replayed under the usual
replay rules (§4). `check_move` refuses to move a fused cell.

**Outbox.** Inside a fused call the server may make no system calls but
debug output: anything else traps (`fused_syscall`), and the whole group
rolls back. So every effect that leaves the group goes through the
entry, whose outgoing calls follow the same replay rules as an unfused
cell's. Debug output from a request that is later rolled back is not
withdrawn.

**Measured** (`cargo xtask fused`; `store` over `ramdisk`, 400 operations,
each a 4 KiB block read, and for puts a write):

| Path | Per operation | Same code in one cell |
| --- | --- | --- |
| address-space rung (IPC) | 244k cycles | 3.2k (native) |
| sandbox rung | 671k cycles | 77k (IR) |
| fused rung | 191k cycles; 50.3k instructions | 110k; 30.9k instructions |

Fused is 1.63× one cell in instructions and 3.5× faster than the sandbox
rung. Instruction counts come from `-icount` and are exact; cycles under
emulation vary up to 2× with the host's load. The gap to one cell is not
the switch, which is a few dozen instructions: an empty fused call costs
about 6,000, spread over some ten layers of Rust (client stub, `invoke`,
`fluid_op`, the interface's dispatch, `RefCell`, `Result`), each costing
300 to 1,000 instructions in IR that is not yet optimised. Closing it is
the optimising compiler's job (Phase 9). With `cells/inject-faults`, the
ramdisk crashes halfway through writes inside fused calls: in the test,
20 crashes, each rolling back the whole group, and all 300 keys correct.

Prior art: fusing protection domains has a long line: Lightweight RPC and
thread migration (Bershad et al. 1990; Ford and Lepreau 1994), Singularity
(software-isolated processes sharing an address space), Theseus (cells as
crates in one address space), and Wasm component linking. What is
specific here is that fusion is a runtime placement decision over the
same verified IR, and that the fused group shares kernel undo.


## 9. The memory-key rung (Phase 8)

On a CPU with protection keys (Intel from Skylake-SP servers and Tiger Lake
clients; QEMU's `+pku`), the sandbox rung gets a second, hardware boundary
under the compiler's bounds checks. Without keys (the first real target, a
Kaby Lake MacBook Pro) everything below is skipped and the sandbox is as in §5.

* **Keys.** Each cell's memory, attach window, context page and globals
  carry key `memory_key(k) = k + 1`; each host thread's stack carries
  `stack_key(t) = t + 8`. The host's code, data and the trusted part of each
  record keep key 0. Seven instances fit in the 15 keys; the supervisor
  refuses more.
* **PKRU.** While a cell's compiled code runs, its thread's PKRU allows only
  its own memory key, the keys of cells fused into it (one recovery unit, so
  no boundary between them), and the stack key of the thread it runs on (a
  direct call runs the server on the caller's thread). `run` sets it before
  entering the code and opens every key when the code returns. The code's
  imports go through a gate (`fluid_bridge_gate`) that opens every key,
  runs the host's handler and restores the running cell's PKRU, kept per
  thread in host memory.
* **The record split.** The compiled code writes its context, so the context
  is alone on the record's first page (with the cell's key) and the fields
  the host trusts (index, bounds, routes, imports, attachments, lock) are on
  the next page, key 0. The host takes a cell's memory bounds from there,
  never from the context, and only believes a `fused_in` pointer that names
  an instance's context.
* **A stray access** faults with the protection-key bit set. If it was in a
  cell's compiled code, the supervisor sends that code to its trap exit with
  trap `memory key` (`cellir::x64::Compiled::exit`), so the host recovers that
  cell alone, exactly as for a trap; a fault anywhere else is the host's own
  bug and restarts the whole sandbox, as before.

**Tested** (`cargo xtask keys`, QEMU with `+pku`): a planted compiler bug
(cellir's `planted-bug` feature compiles the import `fluid_poke` to an
unchecked store) lets the store cell's `stray` operation store anywhere. Each
of four stray stores (into the host's part of a record and into three other
cells' memory) was stopped by its key; the store cell alone was rolled back
and resumed, and `store test 50` afterwards was correct. Its store into its
own memory went through, as it should. **Cost**: the sandbox rung's storage
path takes 11% more instructions with keys (91.7k against 82.3k per
operation), for the two `wrpkru` and the gate on every host call. Cycle cost
on real hardware is not measured: the only machine at hand has no PKU.

**What keys do not stop yet.** They stop a miscompiled *data access* from
reaching another cell or the host. They do not stop a miscompile that hijacks
the cell's own control flow: its context (host-call pointer, table pointer),
its table and the return addresses on its stack are on pages it may write,
and code that jumps to an arbitrary place could reach a `wrpkru`. Closing that
needs ERIM-style gates (every `wrpkru` that opens followed by a check and a
fixed entry; thread identity from a trusted source), a scan of the compiled
code and the host for stray `wrpkru`/`xrstor` byte sequences, and the
context's pointers on a read-only key. Native cells do not use this rung yet:
it needs native code that can run in a shared address space.

Prior art: ERIM (Vahldiek-Oberwagner et al., 2019) and Hodor (Hedayati et al.,
2019) isolate components in one process with Intel MPK and binary scanning for
`wrpkru`; libmpk (Park et al., 2019) virtualises keys beyond 16; WebAssembly
runtimes such as Wasmtime use MPK to pack more instances into one address
space. What is specific here is that the key boundary is one rung of the
isolation ladder, under a verified IR's own checks, and that a key fault
recovers only the offending cell through kernel undo.

## 10. The desktop (Phase 10)

**Cells.** The compositor owns the display (it replaced the framebuffer
cell and still serves `Display`, so `fb` in the shell works) and serves
`Compositor`. Two input drivers, `virtio-keyboard` and `virtio-tablet`
(virtio 1.x, behind the IOMMU, one MSI-X vector each), turn device events
into `Compositor::input` calls with the raw evdev triple. Apps are cells
too: `notes` and `monitor` use `display` and say `start=demand`.

**Windows.** An app attaches its surface (heap frames, in order) and its
notification to the compositor, then calls `open(w | h << 16, title)`.
The compositor maps the frames read-only, composes windows bottom to top
into the damaged rectangle only (title bars, a focused window on top, a
pointer drawn last), and queues events per window: `KEY` (a character,
US layout), `BUTTON` (down or up at a window point), `CLOSE`. It signals
the app's notification when it queues one; `event()` returns the next
or `NOT_FOUND`. An app therefore sleeps in `wait` until something
happens to its window. `present(rect)` asks the compositor to copy what
the app drew. Dragging a title bar moves a window; clicking raises it.

**Launching.** The compositor is the only `launcher=yes` cell: a click
on the top bar sends `LAUNCH` with the app's name (8 bytes) to the
supervisor, which starts a `start=demand` cell in under a millisecond
under QEMU and replies 0 (started), 1 (already running) or 2 (refused).
`MEMINFO` (any cell) returns RAM in use, total RAM, cells running, or
the part init handed out.

**Input defers placement.** On input the compositor tells the supervisor
(`INTERACTIVE`, at most every 100 ms) to keep moves away for 500 ms; a
move asked for meanwhile is refused with `DEFERRED`, and the policy asks
again on its next decision.

**Memory.** A cell's memory block is sized to what `start` carves from
it: page tables, table, thread, image, stack, IPC buffer, heap,
checkpoint shadows, `memory=` and 16 pages for grants. `MEMINFO` 4 makes
the supervisor print every cell's block (`mem` in the shell).

**Energy budgets.** A passport's `energy_budget` is CPU time in
nanoseconds. The substrate charges a thread's time in user mode to its
current passport; a reply hands what is left back to the caller; a
request that has spent it carries `EXHAUSTED` and runs after every
other ready thread of its priority. `energy MS` in the shell runs the
ping benchmark on such a budget and reports what it spent.

**Idle.** Nothing in the desktop has a timer. The substrate stops its
own timer when the processor goes idle (tickless idle), so an untouched
desktop takes interrupts only from devices. `wakeups` in the shell
prints the timer ticks and wakeups from idle since boot.

**Limits.** A client that restarts and attaches a new surface replaces
its old window; one that crashes keeps its last frame on screen until it
does. The compositor's received-capability counter only grows, so
about 500 surface pages can be attached over its lifetime before it must
be restarted. The compositor is trusted with what every window shows,
and there is no trusted path for prompts yet (Phase 11). Surfaces are
shared frames that the app keeps writing while the compositor reads
them (no handover yet), so a fast app can tear its own window.

**Since stage D1 (2026-12-15).** The display is 800x600 until `desktop`
and 1024x768 after it. The compositor draws all window chrome itself:
a title bar with minimise and close buttons, a soft shadow, and a top
bar with the launcher and a button per window (click to raise, click
the focused one to minimise). Events gained key codes and modifiers
(`KEY`: character and evdev code), pointer motion (`MOTION`, coalesced),
the wheel (`WHEEL`), keyboard focus (`FOCUS`) and `LEAVE`; Alt+Tab
raises the bottom window. `close()` takes a window down; an app then
sends `EXIT` to the supervisor, which stops it and takes its memory
back (`supervisor: notes exited`), and the launcher can start it again.
The compositor reuses the slots of closed windows
(`rt::idl::receive_next_into`), so the old limit of about 500 surface
pages over its lifetime is gone. A surface may be up to 256 pages
(1 MiB, for example 640x400).

Text is anti-aliased: `crates/fontgen` reads DejaVu Sans, Sans Bold and
Sans Mono (`assets/fonts`) on the build machine and rasterises them into
8-bit coverage atlases (13 px, and 20 px for large text), which
`cells::font` embeds. No font parser runs inside fluid. The toolkit
(`cells::ui`) has a theme (light and dark), rounded rectangles, text
fitting with an ellipsis, buttons with hover and pressed states, a
one-line text field, a wrapping multi-line editor with a caret and
scrolling, a scrolling list and a toggle; it still allocates nothing.

## 11. Apps (stage D2)

An app is a cell whose manifest says `app=yes`. It starts with a window
and nothing else: `supervisor_core::may_load_app` refuses, at boot, an
app manifest that asks for hardware (`ports`, `irq`, `pci`), objects of
its own (`memory`, `pager`, `placement`, `slots`), `launcher`, an
endpoint (`provides`) or any service outside `APP_SERVICES` (`display`,
and from D3 `files` and `settings`). The rule is a pure function over
facts, unit-tested and checked by Kani for every input
(`apps_have_no_ambient_authority`).

| Supervisor call | Who may make it |
| --- | --- |
| `MEMINFO` | any cell that is not an app; an app only with `sysinfo=yes` |
| `CELLINFO` (who is badge N: kind, name) | the launcher (the compositor), and from D3 a service apps use (the documents service): never an app |
| `APPS` (the k-th app to offer) | the launcher only |
| `LAUNCH` | the launcher only; anyone else gets 2 (refused) |
| `EXIT` | a `start=demand` cell on the address-space rung |

A refused call is answered with `REFUSED` (`u64::MAX`) instead of being
left without a reply.

**Whose window is it.** The compositor leads every title bar with the
name the supervisor has for the cell behind it (`CELLINFO`), and shows
the title the app asked for only after it, in grey. An app titled
"Notes" that is not Notes shows as "Intruder — Notes".

**Input comes from drivers.** `Compositor::input` is accepted only from
cells that drive a device (by `CELLINFO`); anyone else gets `DENIED`, so
an app cannot type into or click on other windows. Raw drawing (`Compositor::fill`) is refused to apps, and to every
cell once the desktop is on, so an app draws only inside its window.
Buttons act only when the press started on them, so dragging onto
Clear, Delete or the picker's Save does nothing.

**An app that crashes costs its own window.** The supervisor restarts
it, which revokes its memory and with it the frames the compositor was
reading. The compositor runs one priority above every other cell, so on
one processor no app can run, crash and lose its memory while the
compositor is reading its window; before reading a window it checks
that its frames still exist, and drops the window if they do not. With
more than one processor this needs a stronger guarantee (a substrate
call that reads a frame or fails, or a handover of frames).

**The launcher** lists the apps the supervisor offers (`APPS`: every
`app=yes`, `start=demand` cell), not a list built into the compositor.
`intruder`, a hostile test app, is offered only in builds with init's
`test-apps`; `cargo xtask desktop` launches it and checks that its
`MEMINFO`, `CELLINFO`, `LAUNCH` and key injection are refused, that its
window is labelled with its real name, and that crashing it leaves the
rest of the desktop as it was.

## 12. Documents and the file picker (stage D3)

An app gets the user's files the way it gets the screen: through a
service, never the disk. The `documents` cell keeps the user's documents
under `home/` in the file system (`fs`, which no app may use) and
provides `files` (`interfaces::Files`), an app-facing service.

**The user picks, the app gets one handle.** `pick(OPEN | SAVE)` shows
a picker window drawn by the documents service itself, not by the app:
its title bar reads "Documents (system)" with a blue stripe, which the
compositor draws for any window of a cell that is not an app, so an app
cannot draw a convincing fake. The picker is modal for the calling app
(its call waits). What the user chooses becomes a handle kept on the
service's side, keyed by the app's badge; the substrate's replies carry
no capabilities, so this is a grant table, as in Capsicum's
`cap_rights` with a powerbox or xdg-desktop-portal's document portal.
Another app that guesses the number gets `NOT_FOUND`. A picked-to-open
handle reads; a picked-to-save handle also writes, through `stage`,
`put` and `commit`, so a save lands whole or not at all.

**Managing all documents is a declared permission.** `list`, `open` (by
path), `remove` and `rename` are for an app with `documents=yes` (the
Files app). The documents service asks the supervisor who an attaching
app is (`CELLINFO`, kind bit `DOCUMENTS`), so an app cannot claim it.
Folders are empty entries whose names end in `/` (the file system is
flat: 64 entries, names up to 47 bytes, so a path holds 42).

| Op | Who | What |
| --- | --- | --- |
| `pick(mode, name_len)` | any app | the picker; a handle and its path, or `NOT_FOUND` if cancelled |
| `size`, `read` | the handle's app | reading a granted file |
| `stage`, `put`, `commit` | the handle's app, write handles | replacing it, all at once |
| `close` | the handle's app | giving the handle back |
| `list`, `open`, `remove`, `rename` | `documents=yes` apps | managing documents |

`cargo xtask desktop` saves from Notes through the picker (Ctrl+S, then
Enter), has the Files app list the file and make a folder, checks both
on the disk image from the host, and has the hostile test app guess 32
handles, list the documents and open one by name: all refused.

**Limits.** One save is staged at a time; a second app's `stage` cancels
the first's, which then fails. The handles live in the documents cell's
memory, so its restart forgets them (apps see `NOT_FOUND` and pick
again). Init's capability table grew from 128 to 256 pages (1 MiB) for
the slots of the larger app windows.

## 13. The terminal and ush (stage D4)

`terminal` is an app (`app=yes`) whose window runs `ush`, the user
shell. `ush` is not the system shell: `shell` sits on the serial console
and can reach every service, while `ush` runs inside the terminal cell
and has exactly the terminal's declared authority:

| Manifest | What it lets `ush` do |
| --- | --- |
| `documents=yes` | list, read, write, rename and remove the user's documents, through the documents service (§12) |
| `sysinfo=yes` | `mem`: memory in use and cells running (`MEMINFO`) |

It cannot reach the disk outside `home/`, devices, other cells, the
network or the launcher, and it cannot start anything: the supervisor
refuses an app manifest that asks for more (§11). There is no ambient
authority to inherit, so there is no `sudo`.

Commands: `help`, `ls`, `cd`, `pwd`, `cat`, `echo`, `mkdir`, `rm`,
`mv`, `mem`, `uptime`, `history`, `clear`, `exit`. `cmd > doc` writes a
command's output to a document (staged and committed whole), and
`cmd >> doc` adds it at the end. Paths are relative to the current
folder; `/` is the top of the documents and `..` goes up. Up and Down
recall history, Page Up and Page Down and the wheel scroll back through
256 lines, Ctrl+L clears and Ctrl+C drops the line.

**Why in-process.** Commands run inside the terminal cell, so a crash in
a command costs the terminal's window, and kernel undo restarts the
cell; nothing else is affected. Running each command as its own cell
(the Unix model, with capabilities passed explicitly, as in Fuchsia's
component namespaces) needs the supervisor to start several instances of
one cell and a byte-stream interface between them. That is deferred:
none of today's commands needs more authority than the terminal has.

`cargo xtask desktop` types `ls`, `echo hi from ush > Work/hi.txt`,
`cat Work/hi.txt`, `mem` and `cat nope` into the terminal, checks each
output, and checks `home/Work/hi.txt` on the disk image from the host.

### Resizable windows and growing memory

Notes, Files and Terminal open resizable windows: a grip on the
bottom-right corner, a maximise button, and a double-click on the title
bar to maximise or put back. The compositor asks the app for a size
(`RESIZE` event, `w | h << 16`, a newer size replacing one not yet
read), and shows it once the app has redrawn and answered with
`Compositor::resized`; until then the body is filled plain, never torn.

An app does not reserve memory for the largest window up front. Its
manifest's `heap=` covers the opening size (plus page 0, its own page
for the frame it shares with services) and `grow=N` says how far the
heap may grow (707 pages: the whole screen below the top bar). When a
window gets larger, `Window::set_size` calls the supervisor's `GROW`
(`0x960e`, the heap size wanted) and attaches the new pages to the
compositor, which maps them after the ones it has (it tells growth from
a restart by whether the old frames still exist). If `GROW` is refused,
the window keeps its width and takes the height its pages hold.

The supervisor lends `GROW` frames from a pool it carves lazily from its
own memory, up to 4096 frames (16 MiB), maps each at the next heap page
and puts a copy in the app's table. A substrate memory is a watermark,
so a frame cannot go back to it; instead, when the cell stops (exits,
crashes or moves), the supervisor revokes each lent frame, which
destroys every copy, the compositor's included, unmaps it and marks it
free. A frame lent again is zeroed first. A heap never shrinks while the
cell runs. `grow=` needs `heap=` to be at most it, and does not go with
`checkpoint=yes` (checkpoints cover the starting pages only).

Address-space objects now grow with the manifest: one more page-table
page per 512 heap pages past the first 512 and per 512 received frames
(`slots=`), plus 8 for the compositor's client regions. A capability table is at most 64
pages, so `slots=` is at most 2880.

The compositor now composes in bands of 32 lines in a buffer of its own
and copies each finished band to the framebuffer, so a window being
dragged is never shown half drawn (QEMU's display reads the framebuffer
at any time; there is no page flip).

`cargo xtask desktop` drags Notes' corner from 560x380 to 708x499,
maximises it (1022x704), takes a screenshot, and puts it back.

### Drawing cost

A tablet report (x, y, SYN) moves the pointer once: the compositor acts
on the SYN, not on each coordinate, and the input driver sends only the
last position of each batch it takes from the device, so a pointer
moved faster than the screen redraws skips positions instead of falling
behind. A dragged window recomposes its new place and the strips it
uncovered, not the box around both. In each band, only what no window
frame above covers is drawn, and a window body nothing is drawn over
(no shadow above it, not the pointer) is copied straight from the app's
surface to the screen, once. Fills and copies are plain (not volatile)
row operations.

Measured by `cargo xtask desktop` (QEMU TCG, release build), dragging a
708x499 Notes window 48 steps: 10.4 ms of composing per pointer move
before (two frames per move), 2.4 ms after. `cargo xtask run --window`
now builds optimised; a debug build composes about 1.8 times slower.

## 14. The app platform (0.2.0)

Apps are built with Rust's `std` and egui (`crates/apps`); system cells
are not. egui, AccessKit and their dependencies (59 crates, from
`cargo tree`) are the project's first third-party code, and they run
only in app cells, which have no authority beyond their window and the
app-facing services their manifest names (§11).

### std for app cells

`std-fluid/std.patch` adds a `target_os = "fluid"` platform layer to the
pinned toolchain's `std` sources; `cargo xtask build` copies the sources,
applies the patch and builds `std` for the `fluid-app` target
(`std-fluid/fluid-app.json`: x86-64 with SSE, unlike the soft-float
system cells) with `-Zbuild-std`. The layer calls seven functions the
app runtime provides: `__fluid_alloc`, `__fluid_dealloc`,
`__fluid_realloc` (the arena allocator), `__fluid_write` (the log),
`__fluid_monotonic_ns` (the TSC), `__fluid_random` (not for secrets) and
`__fluid_exit`. Threads, files, the network and `SystemTime` are
unsupported: egui needs none of them.

An app's memory: heap pages 0, 1 and 2 are the frames it shares with the
documents, accessibility and settings services, and page 3 (since
0.3.0) the one it shares with the clipboard and notification services;
the window's surface starts at page 4 and grows with `grow=` (§13). Its stack (256 KiB) and
allocator live in its arena (`arena=`), pages the supervisor lends from
the same pool as `grow=` when the allocator asks (`GROW` with
`words[1] = 1`) and takes back when the app stops. The system's fonts
(DejaVu Sans, Sans Bold, Sans Mono) are mapped read-only from init's
image into every `fonts=yes` cell, so apps share one copy.

egui runs only when an event or an accessibility action arrives, or
when it asks for a frame at once (at most three in a row without
input). Animations and the caret blink are off: there is no timer
service to wake an app later.

### Accessibility

The `access` cell serves `Access`. A cell publishes its tree (nodes in
depth-first order with role, flags, depth, bounds, label and value;
`interfaces::access`) in its frame, and takes actions (click, focus,
set value) from it. egui apps publish egui's AccessKit tree after each
frame in which it changed, and turn actions into AccessKit action
requests; the file picker, drawn with the in-house toolkit, publishes
its own tree. Only a cell whose manifest says `assistive=yes` (never an
app) may read trees (`tree`) or act (`act`); the supervisor tells the
service by a new `CELLINFO` bit (`ASSISTIVE`, 16). Clients attach their
notification, which wakes an app for an action and a screen reader for
a changed tree.

`cargo xtask access` runs a test-only screen reader (`reader`, started
only in builds with init's `test-apps`): when Notes shows "reader test",
it saves the text through the picker (presses Save, types a name into
the picker's field, presses its Save), clears the note, opens the file
again by choosing it in the picker's list, and checks the text is back,
without the pointer or the keyboard.

### Settings

The `prefs` cell serves `Settings`: small `key=value` stores kept as
files `settings/<cell name>` (each app's own, by its badge) and
`settings/system` (appearance, which any app reads and only a
`syssettings=yes` app may change; `CELLINFO` bit `SYSSETTINGS`, 32).
The stores are outside the user's documents (`home/`), so the documents
service never shows them. The Settings app sets the theme and text
size; apps read them when they start.

### Launcher

The launcher's buttons come from the manifests of `app=yes`,
`start=demand` cells, in image order, labelled with their `title=`.
`APPS` (`words[1]`: 0 the name, 1 and 2 the title) gives the launcher
both.

## 15. The desktop workflow (0.3.0)

### The screen

QEMU's display is now `virtio-vga` instead of the default VGA. It keeps
the Bochs display's framebuffer (BAR 0) and mode registers (BAR 2 +
0x500), which the compositor drives as before, and adds a virtio GPU
whose only use here is the size of the window QEMU shows it in: the
compositor sets up its control queue, binds its configuration interrupt
(MSI-X) to its notification, and asks `GET_DISPLAY_INFO` at start and
whenever the device raises `VIRTIO_GPU_EVENT_DISPLAY` (QEMU does when
the user resizes its GTK or SDL window, or a VNC viewer sends
SetDesktopSize). The virtio GPU never gets a scanout of its own, so what
the user sees is still the Bochs framebuffer.

The system setting `display` chooses: `window` (default) follows that
size, clamped to 640x480–1920x1200, rounded down to a multiple of 8
wide, and to what the framebuffer holds (0.3.1: QEMU's virtio-vga has a
fixed 8 MiB, so 1920x1080 is the largest 16:9 size and 1920x1200 is cut
to 1920x1092; the compositor reads the size from the Bochs register
`VIDEO_MEMORY_64K`); `WxH` fixes it. On a new size the compositor sets the mode, lays
the windows out again (tiles are recomputed; floating windows are kept
on screen) and redraws. A screen of 1920x1200 needs a 9 MiB framebuffer,
which is why device BARs and heaps may now be up to 2,304 pages, and why
the compositor's capability table grew (`slots=12000`, a 256-page table
in the substrate). Without a virtio GPU the compositor falls back to a
fixed 1024x768 on the Bochs display.

The compositor learns of the event while it waits for requests through
the substrate's bound notifications (`NOTE_BIND`, substrate interface
§7.4): `interface!` servers get a `notified(bits)` call when their bound
notification fires, between requests.

### Tiling and workspaces

Window layout is the `wm` crate, policy data in the ECS: each window is
an entity with `Win` (client, resizable, system), `Place` (workspace,
order, floating, hidden) and, when floating, `Float` (its rectangle); a
schedule of systems (`Arrange`, `Floaters`) computes every window's
rectangle from them. The compositor feeds it inputs (`wm::Input`: open,
close, show workspace, move, zoom, toggle floating, master count and
ratio, drop onto a tile, the screen area) and draws what it says.
Inputs are recorded (`ecs::Journal`) and the layout's digest is
deterministic, so a second layout (`Layout::Columns`) runs as a shadow
policy against the same inputs and the compositor logs how often the two
would have placed windows differently (`stats`).

Tiling is dwm's master and stack: the master column holds `nmaster`
windows (1) and takes `mfact` (55%) of the width; the rest share the
stack column. New windows take the master position. Each of four
workspaces is tiling or floating (`[]=` or `><>` on the bar), and a
window can float in a tiling workspace. A window that cannot be as small
as its tile (a fixed-size window larger than it) floats above the tiles,
or, with the setting `wm.nofit=refuse`, is not opened
(`err::NO_SPACE`). Nothing scrolls off screen: there is no overflow.
Kani proves the tiles stay inside the area, never overlap and are never
empty.

Keyboard and mouse are both first-class. The bindings (and their
defaults: dwm's, with Alt as the modifier, or Super with `wm.mod=super`)
are in `interfaces::desktop::ACTIONS`; each can be changed in Settings
(`bind.<action>`). With the modifier held, the left button moves a
window and the right one resizes it (floating), as in dwm; dragging a
tiled window onto another tile swaps them, and the divider between
master and stack can be dragged.

### Clipboard

The `clipboard` cell holds one text (up to 4 KiB, in memory only). An
app copies into it and pastes from it through its text page, and only
with a grant: when the user presses Ctrl+C, Ctrl+X or Ctrl+V the
compositor, which alone sees the keys, grants the focused window's cell
one call of that kind for two seconds. A grant comes only from a
launcher that is not an app (`CELLINFO`), so an app cannot grant itself
one. No app can read the clipboard in the background or fill it behind
the user's back. The egui platform turns the keys into egui's copy, cut
and paste events, and egui's copied text into a `copy`.

### Notifications

The `notify` cell draws notifications as overlays: windows without a
title bar at the top right, above all others, never focused, which only
a system cell (not an app) may open (`interfaces::OVERLAY`). Each is
headed with the sender's cell name from the supervisor, never a name
the app gives, so an app cannot pass a notification off as another's or
the system's. One shows at a time, with up to four waiting. A click
dismisses it; since there is no timer service, the compositor closes an
overlay on the first input after it has been up six seconds.

