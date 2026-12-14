# Cells v0

Status: **implemented in Phase 2.** This describes what a cell is on disk,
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

Phase 4 replaces native code with the verified IR; the manifest stays.

## 2. What the supervisor grants

Each cell gets a new address space, capability table and single thread
(so its untrusted code satisfies I7), a 64 KiB stack, an IPC buffer, and
exactly what its manifest names, in these slots:

| Slot | Contents |
| --- | --- |
| 1 | the endpoint it serves (`provides`), receive rights |
| 2–5 | endpoints of the services it uses, send and grant rights, badged with the cell's id |
| 8 | I/O ports (`ports`, or the device's I/O BAR) |
| 9, 10 | the interrupt and a notification to bind it to (`irq`) |
| 13 | its own address space (to map frames clients attach) |
| 14 | an `IoSpace` bound to its PCI device, when there is an IOMMU |
| 16–47 | free, for received capabilities |
| 48– | copies of its heap frames, to attach to servers |

For `pci=` it also maps a read-only copy of the device's configuration
space at `PCI_CONFIG` and each memory BAR (up to 4 MiB) uncached at
`DEVICE_BASE + n × BAR_WINDOW`. It never gives a cell untyped memory, a
thread or table capability, or configuration-space access.

Faults of every cell go to the supervisor's fault endpoint, badged with the
cell's id. In Phase 2 a faulted cell is reported and stays stopped; restart
and replay are Phase 3.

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
