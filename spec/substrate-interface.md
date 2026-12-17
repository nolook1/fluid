# Substrate interface specification v0

Status: **v0.5, implemented through Phase 4, with Phase 5 passports**, except where §13 says otherwise.
§13 also lists every place where the implementation narrowed this
document; where they differ, §13 describes what the code does today.

## 1. Purpose and form

The substrate is the only privileged code. This spec describes it as an
abstract state machine: a set of **objects**, the **capabilities** that name
them, **invariants** that hold in every reachable state, and **operations**
with preconditions and postconditions. Each operation is written so it can be
transcribed directly into a verification tool (Verus `requires`/`ensures`, or
TLA+ actions) without reinterpretation. Where wording and pseudocode disagree,
the pseudocode wins.

Scope: what user-mode code can observe and do. Internal data structures,
locking and the boot path (see `boot-protocol.md`) are out of scope.

Prior art, stated plainly: the object model (retyping untyped memory, a
capability derivation tree, endpoints and notifications) follows seL4 closely,
because seL4 has shown that exactly this shape can be fully verified. What is
specific to fluid is what the model reserves room for: request passports,
fault delivery for kernel undo, and the isolation invariants of the ladder.

## 2. Design rules

These follow from the design doc and are the test for every future addition.

1. **Mechanism only.** The substrate never decides *what* should happen
   (placement, scheduling order beyond priority, memory policy, restart
   policy). It enforces what user-mode policy decided, and refuses what would
   break an invariant.
2. **No ambient authority.** Every operation names its target by capability.
   There is no global namespace, no "root" check, no implicit rights.
3. **No substrate heap.** All kernel objects live in memory that user mode
   provided by retyping a `Memory` capability. The substrate can never run
   out of memory on behalf of a caller; the caller runs out of its own.
4. **Bounded operations.** Every system call completes in bounded time or
   reaches a preemption point with consistent state.
5. **Placement can slow things, never make them unsafe.** No operation that a
   placement policy uses can weaken I1–I7 below.

## 3. Objects

| Type | What it is | Created from |
| --- | --- | --- |
| `Memory` | a range of physical RAM, untyped | boot (the initial grant) or by splitting a `Memory` |
| `Frame` | a 4 KiB or 2 MiB page that can be mapped | retyping `Memory` |
| `AddressSpace` | a page-table hierarchy (opaque to user mode) | retyping `Memory` |
| `CapTable` | an array of 2^k capability slots | retyping `Memory` |
| `Thread` | registers, state, priority, bound `AddressSpace`, `CapTable`, fault endpoint, IPC buffer | retyping `Memory` |
| `Endpoint` | rendezvous point for synchronous calls | retyping `Memory` |
| `Notification` | a word of signal bits, for interrupts and ring-buffer doorbells | retyping `Memory` |
| `Interrupt` | the right to receive one hardware interrupt line | `InterruptControl` |
| `InterruptControl` | the right to create `Interrupt` capabilities | boot only |
| `IoPorts` | a range of x86 I/O ports | boot (all ports the substrate does not keep), or by splitting |
| `DeviceMemory` | physical address space that is not RAM; makes device `Frame`s | boot only |
| `IoSpace` | a DMA address space for one PCI device (an IOMMU domain) | retyping `Memory` |
| `DmaControl` | the right to bind devices to `IoSpace`s | boot only |

The roadmap lists address space, thread, endpoint, memory region and
interrupt; `Frame`, `CapTable` and `Notification` are added here because
mappings, capability storage and asynchronous signals need them. Shared-memory
ring buffers are not a substrate object: they are `Frame`s mapped into two
address spaces plus a `Notification` doorbell.

## 4. Capabilities

```
Cap      = { object: ObjRef, rights: Rights, badge: u64 }
Rights   ⊆ { Read, Write, Execute, Grant, Revoke }
Slot     = (CapTable, index)
CDT      : partial map Slot → Slot      // derivation parent
```

- A capability can only be created by `derive` (copy with equal or fewer
  rights, optional badge), `retype` (new object), or delivery in IPC (which is
  a `derive` into the receiver's slot).
- Rights only shrink along a derivation path:
  `CDT(s) = p ⇒ rights(s) ⊆ rights(p)`.
- A **badge** is set once, when deriving from an unbadged endpoint or
  notification capability, and is delivered to the receiver with every
  message. It is how a server tells clients apart without trusting them.
- Holding `Grant` on an endpoint capability is required to send capabilities
  through it.

## 5. State

```
objects  : ObjRef → Object
slots    : Slot → Option<Cap>
cdt      : Slot → Option<Slot>
frames   : PhysFrame → Owner          // Owner = Substrate | Free(MemRef) | Object(ObjRef) | Frame(ObjRef)
mappings : (AddressSpace, VirtPage) → (Frame, Perms)
threads  : ThreadRef → { state: Running | Ready | Blocked(on) | Inactive | Faulted,
                         prio: u8, space: AddressSpace, cspace: CapTable,
                         fault_ep: Option<Slot>, ipc_buffer: Frame, passport: Passport }
current  : CPU → ThreadRef
```

## 6. Invariants

Each holds in every reachable state. Phase 1 checks I1–I4 with Kani or
Verus harnesses on the pure data structures, and all of them in in-kernel
tests.

- **I1 Authority.** A thread can change or observe an object only through a
  capability in its own `CapTable`. (No operation reads any other source of
  authority.)
- **I2 Memory exclusivity.** Every physical frame has exactly one owner in
  `frames`. Kernel objects never overlap each other, a `Frame`, or substrate
  memory.
- **I3 Derivation.** Every capability except those created at boot has a CDT
  parent, rights never grow along the tree, and after `revoke(s)` no
  descendant of `s` exists.
- **I4 Mapping soundness.** `mappings(as, v) = (f, p)` implies a capability
  to `f` with rights ⊇ `p` exists, and that capability's revocation removes the
  mapping (and flushes the TLB) before `revoke` returns.
- **I5 Substrate integrity.** No user mapping refers to a frame owned by the
  substrate or by a kernel object (page tables, thread state, cap tables).
- **I6 W^X.** No mapping is both writable and executable.
- **I7 Isolation floor.** Code that may be hostile is never executable in an
  address space that another cell's code also executes in, and secret-holding
  cells never share an address space. The substrate enforces this itself
  (decided 2026-12-14), so no placement policy can break it. Mechanism in 7.2;
  who may vouch for code is still open (O1).

## 7. Operations

Notation: `cap(t, c)` is the capability in thread `t`'s `CapTable` at index
`c`. Every operation first resolves its capability arguments; an empty slot
or a wrong object type returns `InvalidCap`, missing rights return
`InsufficientRights`, and **no state changes on any error** (operations are
atomic).

### 7.1 Memory and objects

```
retype(mem: CapIdx, kind: ObjKind, size_bits: u8, count: u16, dest: CapIdx, dest_index: u32)
  requires  cap(mem).object is Memory with free space ≥ count · size(kind, size_bits)
            dest slots [dest_index, dest_index+count) are empty
  ensures   count new objects of `kind`, zero-initialised, carved from the
            lowest free part of mem; caps with full rights in the dest slots,
            each a CDT child of `mem`; frames move Free(mem) → Object/Frame
  errors    InvalidCap, NotEnoughMemory, SlotOccupied, InvalidArgument

derive(src: CapIdx, dest_table: CapIdx, dest_index: u32, rights: Rights, badge: Option<u64>)
  requires  rights ⊆ rights(src); badge only if src is an unbadged Endpoint/Notification
  ensures   new cap in dest, CDT parent = src
  
delete(slot: CapIdx)
  ensures   slot empty; if it was the last cap to an object, the object is
            destroyed (thread stopped, mappings removed, frames back to
            Free(parent Memory))

revoke(slot: CapIdx)
  requires  rights(slot) ∋ Revoke
  ensures   every CDT descendant of slot is deleted (as `delete`); slot itself remains
  note      may take a preemption point; progress is monotone and the
            operation is restartable
```

### 7.2 Address spaces

```
map(space: CapIdx, frame: CapIdx, vaddr: u64, perms: Perms)
  requires  perms ⊆ rights(frame) ∩ {Read, Write, Execute}
            ¬(Write ∈ perms ∧ Execute ∈ perms)                 // I6
            vaddr in the user half, aligned to the frame size, unmapped
  ensures   mappings(space, vaddr) = (frame, perms)
            if Execute ∈ perms and executable code of another cell already runs
            in `space`: frame cap carries `Trusted`                 // I7
            if `space` is marked `Secret`: no other cell's code is mapped in it,
            and it cannot be shared                                 // I7
  errors    …, AlreadyMapped, WouldViolateWX, WouldViolateIsolation

unmap(space: CapIdx, vaddr: u64)
  ensures   no mapping at vaddr; TLB flushed on every CPU running `space`

protect(space: CapIdx, vaddr: u64, perms: Perms)          // copy-on-write checkpoints use this
  requires  as for map, against the existing frame's capability
  ensures   permissions narrowed or restored; never wider than the frame cap allows

map(…, perms | key(k))                                     // Phase 8, memory keys
  requires  protection keys on (CR4.PKE), else NotSupported (for k ≠ 0)
  ensures   the user page carries protection key k (0..=15); each thread's
            PKRU decides which keys it may read and write

page_bits(first: CapIdx, count: 1..=64) -> (accessed: u64, dirty: u64)   // Phase 7
  requires  slots first..first+count hold Frame caps with Read
  ensures   bit i of each mask: the mapping recorded in cap first+i was
            accessed / written; accessed bits cleared (TLB entry flushed);
            unmapped frames read as neither
```

### 7.3 Threads and scheduling

The substrate's scheduler is a mechanism: strict priority, fixed time slice.
Within a priority, the ready thread whose current passport (§7.4) has the
earliest deadline runs first; threads without a deadline follow,
round-robin. *Which* deadlines requests carry is user-mode policy.

```
thread_configure(t: CapIdx, space: CapIdx, cspace: CapIdx, ipc_buffer: CapIdx, fault_ep: CapIdx?, prio: u8 | flags)
  requires  prio ≤ the caller's own maximum controlled priority
  flags     THREAD_FPU (1 << 8, 0.2.0): the thread may use x87/SSE; the
            substrate saves and restores its FXSAVE area on every switch
            to and from it. Any other thread runs with CR0.TS set and
            clean registers, so its first FPU instruction faults (#NM)
            and no FPU state leaks between threads.
thread_write_registers(t, regs) / thread_read_registers(t) -> regs
thread_resume(t) / thread_suspend(t)
yield()
```

### 7.4 IPC

```
call(ep: CapIdx, msg: Message) -> Message        // send and wait for the reply
reply_recv(ep: CapIdx, reply: Message) -> (badge, Message)
recv(ep: CapIdx) -> (badge, Message)
send(ep: CapIdx, msg: Message)                    // blocks until received
signal(n: CapIdx)                                 // notification: bits |= badge, never blocks
wait(n: CapIdx) -> bits                           // blocks until bits ≠ 0, then clears them
note_bind(n: CapIdx | 0)                          // bind n to the calling thread (0: unbind)
```

A *bound notification* (0.3.0, as seL4's): once a thread has bound
notification `n`, a `recv` (or `reply_recv`) it makes also ends when `n` is
signalled. It then returns badge 0 and label `NOTIFIED` with the bits in
the first word, and clears them, as `wait` would. A server that also
drives a device or a window can so sleep on one call for both requests and
events. A thread binds at most one notification and a notification is
bound to at most one thread; binding again replaces the binding. Bits that
are set when the thread binds, or that arrive while it is not in `recv`,
are delivered by its next `recv`. Destroying either side unbinds.

```
Message = {
  label:     u32,            // operation id, chosen by the interface (IDL)
  words:     [u64; ≤ 64],    // first 4 in registers, rest in the IPC buffer
  caps:      [CapIdx; ≤ 4],  // each transferred as `derive`; requires Grant on ep
  passport:  Passport,       // copied unchanged from caller to callee
}

Passport = { deadline_ns: u64, energy_budget: u64, trace_id: u128, flags: u32 }
```

Every thread has a *current passport*: the one of the last `call` or
`send` it received, cleared when it replies. On `call` and `send` the
receiver gets the passport the sender put in its IPC buffer, limited by the
sender's current passport (`substrate_core::passport::outgoing`): a deadline
or energy budget can only tighten downstream, never relax, and a trace id
cannot be dropped or replaced. Replies leave the caller's passport as it
was. The rule is model-checked (Kani). *Decided (O3), Phase 5.*

`call` creates a one-shot reply right held by the callee. Using it twice, or
after the caller was destroyed, returns `NoReply`. Conversely, if the callee
is destroyed while it holds the reply right, or its supervisor calls
`thread_abandon_reply` on it, the caller's `call` returns `NoReply`: the
request was not answered and may or may not have taken effect. This is
the signal the IDL client stub uses to replay or fail a request.

### 7.5 Faults and kernel undo

When a thread faults (page fault, invalid instruction, divide error, failed
bounds check in a sandbox-rung cell), the substrate:

1. sets the thread to `Faulted`;
2. sends a fault message (fault kind, faulting address, instruction pointer,
   the passport of the request in flight) to the thread's fault endpoint;
3. does nothing else. Rollback, replay and demotion are the supervisor's job,
   using `protect` (copy-on-write checkpoints), `thread_read_registers` /
   `thread_write_registers`, `thread_abandon_reply` and `revoke` (restart).
   See `spec/cells.md` §4 for how the Phase 3 supervisor uses them.

If the thread has no fault endpoint, it stays `Faulted` forever; the system
continues. A fault in the substrate itself is a substrate bug and halts the
machine (this is what the verification effort exists to rule out).

### 7.6 Interrupts

```
interrupt_create(ctl: CapIdx, line: u32, dest: CapIdx, dest_index: u32)   // needs InterruptControl
interrupt_bind(irq: CapIdx, n: CapIdx)        // delivery = signal(n) with the irq cap's badge
interrupt_ack(irq: CapIdx)                     // unmask the line after the driver handled it
```

### 7.7 Devices and DMA

```
port_in(ports: CapIdx, port: u16, width) -> u32     // port must lie in the capability's range
port_out(ports: CapIdx, port: u16, width, value)
ports_split(ports: CapIdx, first, count, dest, dest_index)   // a sub-range, as a child capability
device_frame(dm: CapIdx, phys, dest, dest_index)    // a Frame over non-RAM; mapped uncached, never executable
frame_phys(frame: CapIdx) -> phys                   // for DMA where there is no IOMMU
iospace_bind(io: CapIdx, ctl: CapIdx, bdf: u16)     // needs DmaControl; one device per IoSpace
iospace_map(io: CapIdx, frame: CapIdx, iova, perms) // perms ⊆ {Read, Write}; RAM frames only
```

With an IOMMU, translation is on from boot: a device that is not bound to
an `IoSpace` can reach no memory, and a bound device can reach only frames
mapped into its `IoSpace`. An I/O mapping is recorded in the frame
capability exactly like a CPU mapping, so **I4 covers DMA**: `unmap`,
`delete` and `revoke` of the frame capability remove the mapping and
invalidate the IOMMU's caches before returning. The substrate refuses
device frames over RAM, its own APIC registers and the IOMMU's registers
(I2, I5). Without an IOMMU, `iospace_bind` fails with `NotSupported` and
DMA is not confined; the supervisor reports this, and under O1 such a
driver must be treated as trusted.

## 8. Errors

`InvalidCap`, `InsufficientRights`, `InvalidArgument`, `NotEnoughMemory`,
`SlotOccupied`, `AlreadyMapped`, `NotMapped`, `WouldViolateWX`,
`WouldViolateIsolation`, `NoReply`, `NotSupported` (the hardware a call
needs is absent),
`Preempted` (operation made progress; retry to continue).

## 9. System-call ABI (x86-64)

`syscall` instruction. `rax` = operation number, `rdi` = capability index,
`rsi` = message info (label, word count, cap count), `rdx`, `r10`, `r8`, `r9`
= first four message words; the rest of the message and the passport live in
the thread's IPC buffer frame. Return: `rax` = error code (0 = success), same
registers for the reply. `rcx` and `r11` are clobbered by the instruction.

## 10. Boot state handed to the first user process

The first process (the supervisor, Phase 2) receives in its `CapTable`:
`Memory` capabilities for every `Usable` region (and reclaimed boot memory
once released), `InterruptControl`, `IoPorts`, `DeviceMemory`,
`DmaControl`, capabilities to its own `Thread`, `AddressSpace` and
`CapTable`, read-only `Frame`s holding ACPI tables, and the boot
`BootInfo`-derived description of them. Nothing else exists.

## 11. Size budget

Target for Phases 1–5: **under 10,000 lines of Rust** in `crates/substrate`
(excluding tests), and under 400 lines of assembly. `xtask` will report the
count in CI and fail if the budget is exceeded. seL4's C kernel is about
10,000 lines for comparison.

## 12. Open questions

- **O1 Who may vouch for code.** Decided: the substrate enforces I7 itself.
  Mechanism: a `Trusted` bit on `Frame` capabilities, which rights-only-shrink
  derivation can clear but never set, and a `Secret` mark on address spaces.
  Decided in Phase 4 (2026-12-14): only the holder of the boot-granted
  `CodeSigning` capability may set `Trusted`, through `vouch`, and init's
  supervisor holds it because it is the component that compiles IR at load
  time. This ties the sandbox (and later fused) rungs' safety to the
  supervisor and the IR compiler, as the design doc's risks section
  already says. Still open: moving the compiler and the capability into a
  separate, smaller cell so the supervisor no longer needs it, and code
  signing for IR delivered from outside the boot image.
- **O2 Verification tool.** Kani now model-checks the frame allocator (I2)
  and the capability derivation tree (I3) in `substrate-core`, in CI.
  Verus for full proofs once the interface stabilises after Phase 5, as the
  roadmap's verification track says.
- **O3 Passport semantics.** *Decided in Phase 5:* the substrate enforces
  "only tighten" (§7.4). It costs a few comparisons per message and keeps a
  compromised server from inflating priority downstream; the rule is a
  pure function in `substrate-core` with a Kani proof. IR cells calling
  each other directly in the sandbox bypass the substrate, so there the
  sandbox host copies the caller's passport as is (they are first-party
  code).
- **O4 Multicore.** v0 assumes one CPU. TLB shootdown (I4) and per-CPU ready
  queues need a v1 of this spec before SMP.
- **O5 Fused-group recovery.** Fused cells share a thread and address space;
  the substrate sees one faulting thread. Whether it needs any extra support
  (for example a transaction-boundary marker in the passport) is open until
  Phase 8.

## 13. Implementation status (v0.5, Phase 5)

| Area | Status in code |
| --- | --- |
| Objects | All of §3 is implemented. |
| Object memory | Every object lives in pages retyped from `Memory`. Objects are page-granular. An `AddressSpace` of *n* pages holds its header, PML4 and *n − 2* page-table pages, and an `IoSpace` likewise holds its own I/O page tables, so a process pays for its own tables. Exceptions, both bounded: the IOMMU root table (one page) and one context table per PCI bus with a bound device. |
| Stale references | Long-lived references are (address, unique id), checked before use. Dead objects are finalised from a work list, not by recursion. |
| `retype` | `retype(mem, kind, size, dest_table, dest_index)`, one object per call. |
| `derive` | As specified. `Memory` and `Interrupt` capabilities cannot be derived in v0; revoking a `Memory` capability destroys everything carved from it and resets it. |
| `map` / `unmap` / `protect` | One mapping (CPU or I/O) per `Frame` capability; map a frame twice by deriving a second capability. `unmap(frame)` and `protect(frame, perms)` take the frame capability instead of `(space, vaddr)`. `protect` switches a data mapping between read-only and read-write only; code and I/O mappings cannot be changed. Deleting or revoking a frame capability removes its mapping (I4), including I/O mappings. |
| Protection keys (Phase 8) | If the CPU has PKU (CPUID 7.ECX[3]) the substrate sets CR4.PKE at boot and says so (`pku: protection keys on`); user code sees it as OSPKE. `map` takes a key in perms bits 8..=11 (`perm::key`), written to PTE bits 59..=62. Each thread's PKRU is saved with its registers on every entry and restored when it runs; `thread_start` resets it to 0 (every key allowed). User code changes its own PKRU with `wrpkru`, which the substrate does not police: which code may execute `wrpkru` is the sandbox host's business (§ memory-key rung in `cells.md`). A key violation is an ordinary page fault with error-code bit 5 set. Kernel pages are supervisor pages, which keys do not affect, and the substrate reaches user memory only through its direct map. |
| I5, I6 | Enforced. |
| I7 | v0 approximation, with "cell" read as "thread": an address space holding executable code from a frame without `Trusted` may have at most one thread bound. The substrate sets `Trusted` for init's boot-loaded image; `vouch(code_signing, frame, table, index)` (Phase 4) sets it on a read+execute copy of a frame that is not writable, for whoever holds `CodeSigning` (init's supervisor, for the code its IR compiler writes and for the sandbox host built into init). The supervisor then deletes its own writable capability to the frame, so nothing can write vouched code; the substrate does not check that last step itself (it cannot see whether another, writable capability to the same frame survives). Native cells loaded by the supervisor stay untrusted and single-threaded. The `Secret` mark is **not yet implemented**. |
| Threads | `thread_configure`, `thread_start`, `thread_suspend`, `set_ipc_buffer`, `thread_read_registers` / `thread_write_registers` (general registers, rip, rsp and the status flags, through the caller's IPC buffer; segments and IF/IOPL cannot be changed), `thread_abandon_reply`. `thread_start` gives the thread fresh registers and drops any fault of its still waiting for a reply (0.1.1: a thread restarted while its fault waited sent the fault message as its next call). 32 priorities, 10 ms time slice; within a priority, earliest passport deadline first, then round-robin (Phase 5; the scan is linear in the threads ready at that priority). The timer runs only while a thread runs and stops when the processor goes idle (Phase 10, tickless idle), since nothing in the substrate sleeps on time. Energy budgets (Phase 10): a thread's time in user mode is charged to its current passport's budget (CPU nanoseconds), a reply returns what is left to the caller, and a thread whose request has spent its budget runs after the others of its priority (`substrate_core::passport`). |
| IPC | As §7.4: up to 64 words (4 in registers, the rest in the IPC buffer), up to 4 capabilities (each a `derive` into a receiver-chosen slot; needs `Grant`), and the passport, limited by the sender's current passport as §7.4 says (Phase 5). Replies carry words, never capabilities, and leave the caller's passport alone. A notification has at most one waiter. |
| Faults | As §7.5. Fault messages have label `FAULT | vector` and words (address, rip, error code, 0). |
| Interrupts | As §7.6, through the IOAPIC found in the ACPI MADT, with ISA overrides. Lines are masked on delivery and unmasked by `interrupt_ack`. MSI (Phase 10): `interrupt_create` with flags bit 1 takes one of 16 message vectors (72–87) instead of a line; `IDENTIFY` on that capability returns the message address and data to program into the device (the supervisor enables MSI-X, the driver writes its table). Message interrupts are edge-triggered and need no unmasking. Without interrupt remapping, a device can still send any vector it is programmed with. |
| Devices and DMA | As §7.7, on Intel VT-d: one remapping unit (the DRHD on segment 0 that covers all devices, or else the first one, whose directly attached endpoints are honoured; devices behind bridges in a scoped unit cannot be bound yet), legacy translation mode, global register-based invalidation, no interrupt remapping (a device can still send any MSI it is programmed with). AMD-Vi is not implemented. |
| Extra calls | `DEBUG_PRINT`, `DEBUG_EXIT` (QEMU test builds only), `IDENTIFY` are debugging aids, not part of the long-term interface. `TSC_KHZ` returns the time-stamp counter frequency calibrated at boot, for timing in user mode; with argument 1 it returns the timer ticks and the wakeups from idle since boot instead (Phase 10, for measuring idle), and with 2 the energy budget left and the flags of the request the last reply to the caller answered. `IDENTIFY` on a `Memory` capability also returns its size, the bytes carved from it, and the total and free frames (Phase 10, for memory accounting). `VOUCH` (Phase 4) is described under I7. `PAGE_BITS` (Phase 7) is as §7.2: a pager cell learns which of its pages were used through the frame capabilities it holds; there is no global page table to read. |
| Boot state (§10) | init receives its own thread, space and table (128 pages since Phase 4, 256 since stage D3, 512 since 0.2.0: egui apps take a slot per page of their image and arena; 1024 since 0.3.0, for windows up to 1920x1200), one `Memory` block holding the largest free run of RAM less 4 MiB kept for the substrate (Phase 10; 159 MiB of a 256 MiB QEMU guest), `IoPorts`, `InterruptControl`, `DeviceMemory` (below 64 TiB), `DmaControl`, `CodeSigning` (Phase 4), an IPC buffer and frame capabilities for its image and stack (since 0.2.0 the image's frames are made before the `Memory` block, which a larger image no longer runs out of room for). Free memory outside that run, and the ACPI tables, are not handed over yet. |
| Multicore | One CPU (O4 unchanged). |
| Bound notifications | `NOTE_BIND` (system call 38) as §7.4, since 0.3.0. Delivered as label `NOTIFIED` (`0xb07e_0000`), badge 0, bits in word 0. |
| Size (§11) | 3,893 lines counted by `cargo xtask size`, which CI fails above 10,000. |
| Verification | Kani harnesses for the frame allocator and the derivation tree. The IOMMU code is covered only by tests so far (a boot self-check that fails when an IOTLB flush is removed). |
