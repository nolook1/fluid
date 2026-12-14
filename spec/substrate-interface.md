# Substrate interface specification v0

Status: **v0.1, implemented in Phase 1** except where §13 says otherwise.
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
```

### 7.3 Threads and scheduling

The substrate's scheduler is a mechanism: strict priority, round-robin within
a priority, fixed time slice. Deadlines from passports (Phase 5) will select
among ready threads; *which* deadlines to honour is user-mode policy.

```
thread_configure(t: CapIdx, space: CapIdx, cspace: CapIdx, ipc_buffer: CapIdx, fault_ep: CapIdx?, prio: u8)
  requires  prio ≤ the caller's own maximum controlled priority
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
```

```
Message = {
  label:     u32,            // operation id, chosen by the interface (IDL)
  words:     [u64; ≤ 64],    // first 4 in registers, rest in the IPC buffer
  caps:      [CapIdx; ≤ 4],  // each transferred as `derive`; requires Grant on ep
  passport:  Passport,       // copied unchanged from caller to callee
}

Passport = { deadline_ns: u64, energy_budget: u64, trace_id: u128, flags: u32 }
```

The substrate copies the passport from caller to callee on every `call` and
`send` and never lets a callee widen it (a server can tighten the deadline
for downstream work; it cannot relax it). In Phase 1 the passport is carried
but not interpreted, so that adding deadline scheduling later is not an ABI
break. *Open: O3.*

`call` creates a one-shot reply right held by the callee. Using it twice, or
after the caller was destroyed, returns `NoReply`.

### 7.5 Faults and kernel undo

When a thread faults (page fault, invalid instruction, divide error, failed
bounds check in a sandbox-rung cell), the substrate:

1. sets the thread to `Faulted`;
2. sends a fault message (fault kind, faulting address, instruction pointer,
   the passport of the request in flight) to the thread's fault endpoint;
3. does nothing else. Rollback, replay and demotion are the supervisor's job,
   using `protect` (copy-on-write checkpoints), `thread_write_registers` and
   `map`/`unmap`.

If the thread has no fault endpoint, it stays `Faulted` forever; the system
continues. A fault in the substrate itself is a substrate bug and halts the
machine (this is what the verification effort exists to rule out).

### 7.6 Interrupts

```
interrupt_create(ctl: CapIdx, line: u32, dest: CapIdx, dest_index: u32)   // needs InterruptControl
interrupt_bind(irq: CapIdx, n: CapIdx)        // delivery = signal(n) with the irq cap's badge
interrupt_ack(irq: CapIdx)                     // unmask the line after the driver handled it
```

## 8. Errors

`InvalidCap`, `InsufficientRights`, `InvalidArgument`, `NotEnoughMemory`,
`SlotOccupied`, `AlreadyMapped`, `NotMapped`, `WouldViolateWX`,
`WouldViolateIsolation`, `NoReply`,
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
once released), `InterruptControl`, capabilities to its own `Thread`,
`AddressSpace` and `CapTable`, read-only `Frame`s holding ACPI tables, and
the boot `BootInfo`-derived description of them. Nothing else exists.

## 11. Size budget

Target for Phases 1–5: **under 10,000 lines of Rust** in `crates/substrate`
(excluding tests), and under 400 lines of assembly. `xtask` will report the
count in CI and fail if the budget is exceeded. seL4's C kernel is about
10,000 lines for comparison.

## 12. Open questions

- **O1 Who may vouch for code.** Decided: the substrate enforces I7 itself.
  Mechanism: a `Trusted` bit on `Frame` capabilities, which rights-only-shrink
  derivation can clear but never set, and a `Secret` mark on address spaces.
  Still open: which capability may set `Trusted` in the first place. The
  likely answer is the IR verifier/compiler cell, holding a boot-granted
  `CodeSigning` capability, which ties the sandbox and fused rungs' safety to
  that compiler (as the design doc's risks section already says).
- **O2 Verification tool.** Kani now model-checks the frame allocator (I2)
  and the capability derivation tree (I3) in `substrate-core`, in CI.
  Verus for full proofs once the interface stabilises after Phase 5, as the
  roadmap's verification track says.
- **O3 Passport semantics.** Whether the substrate enforces "deadline can only
  tighten" or leaves it to IDL stubs. Enforcing is cheap and keeps a
  compromised server from inflating priority downstream; it does put a
  policy-shaped rule in the substrate.
- **O4 Multicore.** v0 assumes one CPU. TLB shootdown (I4) and per-CPU ready
  queues need a v1 of this spec before SMP.
- **O5 Fused-group recovery.** Fused cells share a thread and address space;
  the substrate sees one faulting thread. Whether it needs any extra support
  (for example a transaction-boundary marker in the passport) is open until
  Phase 8.

## 13. Implementation status (v0.1, end of Phase 1)

| Area | Status in code |
| --- | --- |
| Objects | `Memory`, `Frame`, `AddressSpace`, `CapTable`, `Thread`, `Endpoint`, `Notification` implemented. `Interrupt` and `InterruptControl` **moved to Phase 2**: delivering a device interrupt to user mode needs IOAPIC routing (ACPI MADT) and device-access capabilities, which arrive with the first driver cells, and could only be tested there. |
| Object memory | Every object lives in pages retyped from `Memory`; the substrate has no heap. Objects are page-granular. An `AddressSpace` of *n* pages holds its header, PML4 and *n − 2* page-table pages, so a process pays for its own page tables. |
| Stale references | The substrate stores long-lived references as (address, unique id) and checks them before use, so reused memory is never mistaken for the old object. Dead objects are finalised from a work list, not by recursion. |
| `retype` | `retype(mem, kind, size, dest_table, dest_index)`, one object per call. |
| `derive` | `derive(src, dest_table, dest_index, rights, badge)` as specified. `Memory` capabilities cannot be derived in v0 (a copy would share the retype watermark); revoking a `Memory` capability destroys everything carved from it and resets it. |
| `map` / `unmap` | One mapping per `Frame` capability; map a frame twice by deriving a second capability. `unmap(frame)` takes the frame capability (as in seL4) instead of `(space, vaddr)`. Deleting or revoking a frame capability removes its mapping (I4). `protect` is **not yet implemented**; it is needed for copy-on-write checkpoints in Phase 3. |
| I5, I6 | Enforced: user mappings only below `USER_TOP`; writable+executable is refused. |
| I7 | v0 approximation, with "cell" read as "thread": an address space holding executable code from a frame without `Trusted` may have at most one thread bound, and a space with two or more threads refuses such mappings. Only the substrate sets `Trusted`, for init's boot-loaded image. The `Secret` mark is **not yet implemented**. |
| Threads | `thread_configure(t, space, cspace, fault_ep, prio)`, `thread_start(t, rip, rsp, arg)`, `thread_suspend(t)`. Register read/write calls are not yet implemented. A thread cannot give another thread a priority above its own. 32 priorities, round-robin within a priority, 10 ms time slice. |
| IPC | `call`, `send`, `recv`, `reply_recv`, `signal`, `wait` implemented. Messages are a label plus four words in registers. The IPC buffer (longer messages), capability transfer and the passport are **not yet implemented**; they are the first IPC work in Phase 2. A notification has at most one waiter. |
| Shared-memory rings | Working as specified: frames mapped into two address spaces plus a notification doorbell (user test `shared_memory_ring_with_doorbell`). |
| Faults | As §7.5. Fault messages have label `FAULT | vector` and words (address, rip, error code, 0). A reply resumes the thread unchanged. |
| Extra calls | `DEBUG_PRINT` (serial output), `DEBUG_EXIT` (QEMU test builds only), `IDENTIFY` (kind, rights and badge of a slot) are debugging aids, not part of the long-term interface. |
| Boot state (§10) | init receives its own thread, space and table, one 8 MiB `Memory` block, and frame capabilities for its image and stack. Giving init all free memory and the boot-reclaimable regions is Phase 2 work. |
| Multicore | One CPU (O4 unchanged). |
| Size (§11) | 2,459 lines counted by `cargo xtask size`, which CI fails above 10,000. |
| Verification | Kani harnesses for the frame allocator and the derivation tree pass, and are shown to catch a seeded bug (removing the rights check). |
