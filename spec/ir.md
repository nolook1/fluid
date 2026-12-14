# Cell IR, version 1

Status: **Phase 4, in progress.** The format, validator, reference
interpreter and the x86-64 compiler are implemented in `crates/cellir`;
the Wasm frontend translates real rustc output; the sandbox rung is not
built yet.

## 1. Purpose

Cells ship as IR, not machine code. The IR is what the substrate's
loader trusts: it is checked when it is installed (§4), and compiled
locally and deterministically. Because a valid module cannot reach memory
outside its own, several cells can share one address space (the sandbox
rung) and call each other directly, without a hardware boundary.

O1 still holds: the sandbox rung is software isolation, so only code the
placement policy trusts (Phase 5) may run there. Hostile code stays
behind a hardware boundary even though its IR is valid.

## 2. Model

A module has:

| Part | What |
| --- | --- |
| signatures | parameter types (at most 32) and an optional result type |
| imports | named functions the embedder provides, such as `block.read`; the only way out of the module |
| functions | a signature, typed locals (parameters first), basic blocks (block 0 is the entry) |
| globals | typed, mutable or not, with an initial value |
| memory | one linear memory of 64 KiB pages, with a minimum and maximum (at most 65536 pages = 4 GiB) |
| data | bytes copied into memory when the module is instantiated |
| table | function indices for indirect calls; an entry may be empty |
| exports | named functions |

Functions are numbered imports first, then the module's own functions.

There are two value types, `i32` and `i64`, held as unsigned bit
patterns; operations say whether they treat them as signed. There are no
floating-point types in version 1: no driver or service needs them yet.

Each block is a list of instructions over locals, then one terminator.
Instructions are three-address (`dst = a op b`). Locals start at zero.
There is no operand stack and no structured control flow: the types of
locals are fixed, so any control flow between blocks is safe.

## 3. Instructions and semantics

`i32` arithmetic is modulo 2^32, `i64` modulo 2^64.

| Instruction | Meaning |
| --- | --- |
| `const dst, v` | `v` must fit `dst`'s type |
| `copy dst, src` | same type |
| `un op dst, src` | `eqz` (→ i32), `clz`, `ctz`, `popcnt`, `wrap` (i64 → i32), `extend_s`/`extend_u` (i32 → i64), `extend8`/`16`/`32` (sign-extend the low bits in place) |
| `bin op dst, a, b` | `a`, `b` the same type. `add sub mul and or xor`; `div_s div_u rem_s rem_u` trap on a zero divisor, `div_s` traps on MIN / −1 (`rem_s` gives 0); `shl shr_s shr_u rotl rotr` take the count modulo the bit width. Comparisons `eq ne lt gt le ge` (signed and unsigned) give i32 0 or 1 |
| `select dst, c, a, b` | `c` ≠ 0 ? `a` : `b` |
| `load dst, addr, offset, width, signed` | read 1, 2, 4 or 8 bytes, little-endian, at `addr + offset`; zero- or sign-extend |
| `store src, addr, offset, width` | write the low bytes of `src` |
| `global.get`, `global.set` | `set` only on mutable globals |
| `mem.size dst` | pages |
| `mem.grow dst, delta` | grow by `delta` pages (new pages zero); old size, or `0xffffffff` if it would pass the maximum |
| `mem.copy dst, src, len`, `mem.fill dst, value, len` | ranges may overlap; `fill` uses the low byte of `value` |
| `call f, args, ret` | arguments and result must match `f`'s signature |
| `call_indirect sig, index, args, ret` | calls `table[index]` |

Terminators: `jump b`, `branch c, then, else` (on `c` ≠ 0), `switch i,
targets, default`, `return [v]`, `trap`.

**Memory accesses.** Addresses are i32. An access of `n` bytes at `addr +
offset` (computed without wrap-around, in 64 bits) is in bounds when it
ends at or before the memory size; otherwise it traps. `mem.copy` and
`mem.fill` check their whole ranges before writing anything.

**Traps.** `unreachable` (the `trap` terminator), `out_of_bounds`,
`div_by_zero`, `overflow`, `bad_indirect` (index past the table, or an
empty entry), `sig_mismatch` (the entry's signature differs),
`stack_exhausted` (call depth 1024), a host error from an import, and in
the interpreter `fuel`. A trap ends the cell's current request; the
supervisor treats it as a crash (kernel undo, `cells.md` §4).

## 4. Validation

A module is valid when:

- every index (signature, function, local, block, global, table entry,
  export) is in range;
- each function's first locals are its parameters, with the signature's
  types; it has at least one block;
- every instruction's operands have the types §3 requires, constants fit
  their local, and loads and stores are no wider than their value type;
- calls and returns match their signatures;
- memory limits satisfy min ≤ max ≤ 65536, and data segments lie inside
  the initial memory; globals' initial values fit their type.

What validation does not decide is checked when the code runs: memory
bounds, table entries, division, and call depth.

Safety argument (informal; the mechanised version is later work, see the
design doc's verification plan): validation fixes the type of every
local, so every instruction reads and writes values of known width. The
only instructions that address memory are checked against the memory's
size; the only ways to transfer control are to a validated block, a
validated function, a table entry whose signature is checked, or an
import. So a valid module's code reads and writes only its locals,
globals and memory, and leaves the module only through its imports.

## 5. Reference interpreter

`cellir::interp` is the executable form of this document. It keeps an
explicit frame stack (no host recursion) and counts steps against a fuel
budget so tests always terminate. The compiler is correct when it agrees
with the interpreter on every result, trap and byte of memory, for every
program the differential tests generate.

## 6. Compiler

`cellir::x64` compiles a valid module to x86-64 without optimising:
every local has a stack slot, and each instruction loads its operands
into scratch registers, computes, and stores its result. The same module
always gives the same bytes, and the code is position-independent.

- **Context.** `r15` points at a `Ctx` (memory base and size, globals,
  table, host entry, depth, stack limit); `r14` caches the memory base.
  The code reaches nothing else.
- **Memory.** Every access computes `addr + offset` in 64 bits and
  compares the end against the current size before touching memory.
  Memory is reserved at its maximum size, so growing only moves the size
  and the base never changes. Guard regions that would let the checks be
  dropped are later work.
- **Calls.** Arguments are pushed, results come back in `rax`. Every
  function counts its depth and checks the stack pointer against the
  stack limit, so a deep recursion traps instead of running off its
  stack. A deployment with a small stack can therefore trap
  `stack_exhausted` before depth 1024; that is the one place the
  compiler may trap where the interpreter does not.
- **Indirect calls** check the index against the table length, that the
  entry is not empty, and that its signature equals the expected one.
  Equal signatures are numbered alike so this is one comparison.
- **Imports** get a stub with the same convention that calls the host
  through the context with the System V ABI.
- **Division** checks the divisor and MIN / −1 before the CPU would
  fault; `x rem_s −1` is computed as 0.

Differential testing (`crates/cellir/tests/x64.rs`) runs the compiler and
the interpreter on random valid modules: forward-only blocks and calls to
earlier functions, so every program terminates, with every computed value
folded into a trace global. Results, traps, memory and globals must be
identical. A run covers about 4,500 executions, roughly a quarter
returning normally and the rest trapping. Planted miscompiles (an
off-by-one bounds check, a wrong shift, sign- or zero-extension swapped,
`clz` of zero, the select condition inverted, raw instead of canonical
signatures, the memmove direction, the growth limit) are all caught.

## 7. Frontend: Rust through WebAssembly

Cells are built with stable rustc for `wasm32-unknown-unknown`, and
`cellir::wasm::translate` turns the module into IR (pending Sebastian's
choice between this route and a custom rustc backend; see the design
doc's Phase 4). Each position of Wasm's operand stack becomes an IR local
per type; `block`, `loop` and `if` become basic blocks; a branch copies
its operands to the positions its label expects. Floating point, SIMD,
reference values, imported memories, tables or globals, passive segments
and start functions are rejected. Everything accepted is validated again
as IR, so a translator bug can make a module wrong but not unsafe.

`tests/wasm.rs` builds a fixture program (sorting, trait objects,
128-bit arithmetic, recursion, `core::fmt`, a panic) for wasm32,
translates it, and runs it in the interpreter and as compiled code; both
must match the same source compiled natively, output bytes included.

## 8. Binary format

Magic `00 66 69 72` (`\0fir`), version byte `01`, then, each as a count
followed by its items: signatures, imports, globals, the memory limits
(two integers, no count), data, table (`0` = empty, `k+1` = function
`k`), exports, functions. Integers are unsigned LEB128, at most 64 bits;
names and data are a length and bytes. Instruction and terminator opcodes
follow the order of §3 (see `encode.rs`). The decoder checks every count
against the bytes left before allocating, rejects trailing bytes, and
never panics; it checks form only, and validation checks meaning.

## 9. Prior art

The model is close to WebAssembly's (one bounds-checked linear memory,
typed signatures, checked indirect calls, 64 KiB pages) on purpose, so
that a Wasm module translates one to one. It differs in using
three-address code over typed locals and unstructured blocks, like the
IRs of Cranelift and LLVM, rather than a stack machine with structured
control flow, which makes the validator and a simple compiler smaller.
Software fault isolation in a shared address space goes back to Wahbe et
al. (1993) and Google's Native Client; language-based isolation of OS
components to Singularity and Theseus.
