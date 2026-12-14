# Cells v0

Status: **implemented in Phases 2 and 3.** This describes what a cell is on disk,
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
| `irq` | `isa:N`: a legacy interrupt line |
| `pci` | `vendor:device` (hex): a PCI function to drive |
| `heap` | pages of zeroed, physically contiguous memory (at most 64) |
| `checkpoint` | `yes`: keep copy-on-write checkpoints of the cell's memory (§4) |

Phase 4 replaces native code with the verified IR; the manifest stays.

## 2. What the supervisor grants

Each cell gets a new address space, capability table and single thread
(so its untrusted code satisfies I7), a 64 KiB stack, an IPC buffer, and
exactly what its manifest names, in these slots:

| Slot | Contents |
| --- | --- |
| 1 | the endpoint it serves (`provides`), receive rights |
| 2–9 | endpoints of the services it uses, send and grant rights, badged with the cell's id |
| 10 | I/O ports (`ports`, or the device's I/O BAR) |
| 11, 12 | the interrupt and a notification to bind it to (`irq`) |
| 13 | its own address space (to map frames clients attach) |
| 14 | an `IoSpace` bound to its PCI device, when there is an IOMMU |
| 15 | send-only endpoint to the supervisor, for `READY` |
| 16 | the same, for `COMMIT`, only in cells with `checkpoint=yes` |
| 20–47 | free, for received capabilities |
| 48– | copies of its heap frames, to attach to servers |

For `pci=` it also maps a read-only copy of the device's configuration
space at `PCI_CONFIG` and each memory BAR (up to 4 MiB) uncached at
`DEVICE_BASE + n × BAR_WINDOW`. It never gives a cell untyped memory, a
thread or table capability, or configuration-space access.

Each cell's objects are carved from a `Memory` capability of its own, so
one `revoke` takes all of it back. Its service endpoint is made from the
supervisor's memory instead, and outlives restarts, so clients keep their
capabilities. Faults of every cell go to the supervisor's fault endpoint,
badged with the cell's id (§4).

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

The trait is placement-agnostic: in Phase 4 a fused or sandboxed placement
implements the same trait by a direct call.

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
operations (up to 16 times); an `Irreversible` operation fails with
`RESTARTED`, because the stub cannot tell whether its effect happened.

Not yet: the outbox (holding a request's external effects until it
commits, which would let irreversible operations be replayed too),
checkpoints of device state, and cells that keep crashing on the same
request (the stub gives up after 16 replays; the supervisor never demotes
or quarantines a cell yet).
