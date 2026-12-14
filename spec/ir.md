# Cell IR, version 1

Status: **implemented in Phase 4.** The format, validator, reference
interpreter and the x86-64 compiler are in `crates/cellir`; the rustc
backend (`codegen/`) builds the cells' unchanged Rust source into IR; the
supervisor compiles IR at load time and runs it on the sandbox rung
(`spec/cells.md` §5).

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
| custom sections | named bytes the IR does not interpret, such as `fluid.manifest` |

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

`cellir::x64` compiles a valid module to x86-64. Since Phase 9 it does
so in three steps: an IR-to-IR optimiser (`cellir::opt`), register
allocation (`cellir::regalloc`) with a checker, and instruction
selection. The same module, options and CPU profile always give the same
bytes, and the code is position-independent.

**What is trusted (decided in Phase 9).** Only the validator (§4), the
register-allocation checker and instruction selection are trusted. The
rustc backend (§7) and the optimiser are not: their output is IR, which
is validated again before it is compiled, so a bug in them can make a
cell compute the wrong answer but cannot let it reach outside its own
memory, globals and imports. The register allocator is not trusted
either: every allocation goes through `regalloc::check`, which recomputes
liveness and rejects any assignment where two simultaneously live locals
share a register or slot, a callee-saved register is not saved, or a
local that may be read before it is written is not zeroed; on a
rejection the function is compiled with every local in memory instead.
This is translation validation for one pass, in the style of Rideau and
Leroy's validated register allocation for CompCert. Instruction
selection and the remaining lowering steps (compare-and-branch fusion,
fall-through jumps, constant operands, frame-relative addressing) are
covered by differential testing, not by a validator.

**Optimiser (`cellir::opt`).** Deterministic passes over the IR, driven
by a versioned `Profile` (inlining thresholds, an optional list of hot
functions): inlining of small callees and of functions with one call
site (exports, table entries and self-recursion excluded), constant
folding with the interpreter's own arithmetic, copy coalescing, small
constant-length `memory.copy` / `memory.fill` turned into loads and
stores, dead-code removal, CFG simplification (threading, merging,
unreachable blocks) and removal of unreachable functions. `Profile::NONE`
turns it off. Inlined calls do not count towards the call depth, so a
deep recursion traps `stack_exhausted` later than in the interpreter, or
not at all; that is the only behaviour the optimiser may change.

**Registers.** Locals live in `rbx`, `r12`, `r13` and `r8`–`r11`
(callee-saved in this convention), in frame slots, or are
rematerialised constants. Linear scan over live intervals, with spill
weights 8^loop depth; slots are reused. `rax`, `rcx`, `rdx`, `rsi`,
`rdi` are scratch.

**CPU profiles.** `Options { optimise, cpu }`. The CPU profile names the
extensions the compiler may use (`popcnt`, `lzcnt`, `bmi1`); the
baseline profile uses none. The supervisor uses what the CPU has unless
the build pins a profile (`FLUID_LOWER_CPU`, `FLUID_LOWER_OPT`).

**Bug reports.** When an IR cell traps, the supervisor prints the
report tuple: SHA-256 of the IR as shipped, the compiler digest (SHA-256
of `cellir`'s sources, the features it was built with and `rustc -vV`,
computed by xtask), the CPU profile, the optimisation profile (its
encoding, so the report alone can pin it), and the SHA-256 of the
compiled code, with the trap and the request. Built with the same
compiler and pinned to the tuple, any machine produces the same code
(`cargo xtask bugreport`).

**Native-code cache.** Compiled code is cached under a key of the IR
hash, compiler digest, both profiles and the fused-call links, and each
entry is signed with an HMAC key held in the TPM (or, without one, a
per-boot key in init's memory, labelled as a fallback). An entry is used
only after its signature checks out. Entries live in init's memory for
now.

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
  `stack_exhausted` before depth 1024; that and inlining (above) are the
  places where compiled code may trap differently from the interpreter.
- **Indirect calls** check the index against the table length, that the
  entry is not empty, and that its signature equals the expected one.
  Equal signatures are numbered alike so this is one comparison.
- **Imports** get a stub with the same convention that calls the host
  through the context with the System V ABI.
- **Division** checks the divisor and MIN / −1 before the CPU would
  fault; `x rem_s −1` is computed as 0.
- **Clearing locals.** Locals start at zero, but a prologue clears only
  the ones some path may read before writing (`read_before_write`, a
  forward must-analysis over the blocks); the rest are always written
  first. The rustc backend's dispatch functions have up to ~960 locals,
  and clearing them all on every call was most of a fused call's cost.
- **Fused calls** (`compile_fused`, Phase 8). The import `fluid_fused(ep,
  label, w0..w3)` becomes a stub that, for an `ep` in the module's links,
  switches `r15`/`r14` to the callee's context on the same stack, hands
  the callee the caller's stack limit, depth and unwind point (so a trap
  in the callee unwinds the caller's whole request), calls the callee's
  `fluid_op` export directly and switches back. The status (0 not fused,
  1 ok, 2 error) travels in the context word `aux`, read and written by
  the inline intrinsics `fluid_aux_get` / `fluid_aux_set`. With no link,
  or a callee not serving yet, the host answers status 0 and the caller
  sends a message instead. `crates/cellir/tests/fused.rs` checks the
  value, both memories, the restored context, the fallback and a trap
  inside the callee.

Differential testing (`crates/cellir/tests/x64.rs`) runs the compiler
(unoptimised, optimised, and with this CPU's profile) and the
interpreter on random valid modules: forward-only blocks and calls to
earlier functions, so every program terminates, with every computed value
folded into a trace global. Results, traps, memory and globals must be
identical. A run covers about 4,500 executions, roughly a quarter
returning normally and the rest trapping. Planted miscompiles (an
off-by-one bounds check, a wrong shift, sign- or zero-extension swapped,
`clz` of zero, the select condition inverted, raw instead of canonical
signatures, the memmove direction, the growth limit) are all caught.
Every register allocation made in the run is checked, the optimised
module is compared with the original in the interpreter, and a planted
allocator bug (two live locals in one register) is rejected by the
checker.

## 7. Frontend: a rustc backend

`codegen/` is a rustc code-generation backend (`-Zcodegen-backend`)
built against a pinned nightly (`rustc_private`). Cells are built for
the `fluid-cell` target (`codegen/targets/fluid-cell.json`: 32-bit
pointers, no floating-point unit, panics abort) with `-Zbuild-std=core`,
so `core` and `compiler_builtins` go through the same backend.

**Lowering.** Monomorphised MIR is lowered one function at a time.
MIR locals whose address is never taken and that are scalars or scalar
pairs live in IR locals (Phase 9); the rest live in a frame on a shadow
stack in linear memory (global 0 is the stack pointer; the prologue
traps if the stack would wrap or reach the first 16 bytes), addressed
relative to the frame so loads and stores fold the offset. Integer values are
kept zero-extended to their size; signed operations sign-extend first.
128-bit integers live in memory and are lowered to 64-bit halves
(division calls `compiler_builtins`). A call passes each argument by its
layout: a scalar as one IR value, a scalar pair as two, anything else by
a pointer to a copy the caller made; results come back as one IR value or
through a pointer the caller passes first. Function pointers are table
indices. Intrinsics the backend does not implement use their fallback
bodies when rustc provides one.

**Objects and linking.** Each codegen unit becomes an IR object:
functions whose calls name symbols, data, and relocations (an address of
data, or a function's table index). Rlibs carry these objects. Linking a
cell merges the objects of the cell and of every crate it uses, keeps
what is reachable from its `#[no_mangle]` exports, lays out memory (the
stack at `[0, 64 KiB)`, then data, then the heap), assigns table slots
(slot 0 is the null function pointer), turns undefined functions into
imports, and validates the result.

If the manifest asks for `heap=N`, the linker reserves N pages after the
data, 4 KiB-aligned, at the symbol `__fluid_heap`, and records their
offset in a `fluid.heap` custom section (u32, little-endian).

Statics of the cell's own crate in a `.fluid_*` link section become
custom sections named `fluid.*` (this is how `rt::manifest!` reaches the
supervisor). Blocks that are unreachable once constants such as
`ub_checks()` are known are not lowered, as rustc's own collector skips
them. LLVM intrinsics behind `core::arch` are refused, except the
`pause` hint, which does nothing.

**Not supported yet** (such functions compile to a trap; the linker warns
when one is reachable from the cell's exports, and `FLUID_CG_VERBOSE=1`
lists them all): floating point, inline assembly,
coroutines, thread locals, 128-bit multiplication with overflow, enums
with niche layouts and explicit discriminants, and trait upcasting. A
failed assertion (bounds, overflow) traps instead of calling the panic
machinery, so its message is lost; with `panic=abort` a panic is a trap
either way.

**Testing.** `crates/cellir/tests/backend.rs` builds a fixture program
(sorting, trait objects, `core::fmt`, 128-bit arithmetic, recursion, a
panic) through the backend and runs the linked module in the
interpreter and as compiled code; both must match the same source
compiled natively, output bytes included.

**Prior art.** rustc's own alternative backends (Cranelift, GCC) use the
same `CodegenBackend` interface; this one shares no code with them.
Lowering MIR locals to a shadow stack in linear memory, and keeping
those whose address is never taken in registers, mirrors what compilers
targeting WebAssembly do.

## 8. Binary format

Magic `00 66 69 72` (`\0fir`), version byte `01`, then, each as a count
followed by its items: signatures, imports, globals, the memory limits
(two integers, no count), data, table (`0` = empty, `k+1` = function
`k`), exports, functions, custom sections (a name and bytes each). Integers are unsigned LEB128, at most 64 bits;
names and data are a length and bytes. Instruction and terminator opcodes
follow the order of §3 (see `encode.rs`). The decoder checks every count
against the bytes left before allocating, rejects trailing bytes, and
never panics; it checks form only, and validation checks meaning.

## 9. Running IR cells

The supervisor is the only component that turns IR into executable code
(decided 2026-12-14, with the rustc backend as the frontend). At load
time it decodes and validates each placed cell, optimises it, validates
the result again, compiles it (or takes it from the native-code cache),
and marks the code `Trusted` with `VOUCH` (spec I7, O1). On the host the
optimiser takes about 20–30 ms per cell and lowering 7–10 ms, peaking at
1.5–3.5 MiB of heap. Code is 155–223 KiB per cell after Phase 9 (it was
400–880 KiB unoptimised; their IR is about 110–130 KiB, mostly
`core::fmt`). The host interface an IR cell imports
is three functions: `fluid_syscall`, `fluid_rdtsc` and `fluid_abort`;
a module importing anything else is refused. A cell exports `_start`,
and, through `rt::cell_main!`, `fluid_dispatch` (direct calls) and
`fluid_resume` (re-entering the server loop after a rollback). See
`spec/cells.md` §5 for the sandbox host, direct calls and per-cell
recovery.

## 10. Prior art

The model is close to WebAssembly's (one bounds-checked linear memory,
typed signatures, checked indirect calls, 64 KiB pages) on purpose, so
that the two are easy to compare and reason about. It differs in using
three-address code over typed locals and unstructured blocks, like the
IRs of Cranelift and LLVM, rather than a stack machine with structured
control flow, which makes the validator and a simple compiler smaller.
Software fault isolation in a shared address space goes back to Wahbe et
al. (1993) and Google's Native Client; language-based isolation of OS
components to Singularity and Theseus.
