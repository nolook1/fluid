// SPDX-License-Identifier: MPL-2.0
//! The non-optimising compiler from cell IR to x86-64.
//!
//! Every local lives in a stack slot, and every instruction loads its
//! operands into scratch registers, computes, and stores the result. The
//! output is position-independent and the same module always gives the
//! same bytes. Memory accesses are bounds-checked in the code (no guard
//! regions yet), so the compiled code depends on nothing but its context.
//!
//! Registers: `r15` points at the [`Ctx`], `r14` holds the memory base,
//! `rbp` is the frame pointer; `rax`, `rcx`, `rdx`, `rsi`, `rdi` and
//! `rbx` are scratch.
//!
//! Calling convention between compiled functions: the caller pushes the
//! arguments last to first and calls; the result comes back in `rax`;
//! the caller pops the arguments. Imports get a stub with the same
//! convention that calls [`Ctx::host`] with the System V ABI.
//!
//! The entry trampoline is at offset 0:
//! `extern "sysv64" fn(ctx: *mut Ctx, args: *const u64, n: u64, code: u64) -> u32`,
//! returning 0 with the result in [`Ctx::result`], or a trap code.

use alloc::vec;
use alloc::vec::Vec;

use crate::*;

/// What compiled code sees of its instance. The embedder fills it in.
#[repr(C)]
#[derive(Debug, Default)]
pub struct Ctx {
    /// Start of the memory; `mem_max` pages must be reserved there, and
    /// everything past `mem_size` must be zero, because growing only
    /// moves `mem_size`.
    pub mem_base: u64,
    /// Current memory size in bytes.
    pub mem_size: u64,
    /// One u64 per global.
    pub globals: u64,
    /// One [`Entry`] per table slot.
    pub table: u64,
    /// `extern "sysv64" fn(ctx: *mut Ctx, import: u32, args: *const u64,
    /// n: u32) -> u32`: 0 with the result in `result`, or a trap code.
    pub host: u64,
    pub saved_rsp: u64,
    pub result: u64,
    pub depth: u64,
    /// The lowest address the stack may reach; a frame below it traps.
    pub stack_limit: u64,
    pub mem_max_pages: u64,
    /// Fused rung (Phase 8): the address of this cell's compiled
    /// `fluid_op` export, which fused callers call directly (0: none).
    pub fused_op: u64,
    /// Written and read by the intrinsics `fluid_aux_set` and
    /// `fluid_aux_get`: the status word of a fused call.
    pub aux: u64,
    /// While a fused caller runs this cell's code on its own thread: the
    /// caller's context (0 otherwise).
    pub fused_in: u64,
}

/// A fused callee, for [`compile_fused`]: calls the module makes through
/// `fluid_fused(ep, label, w0, w1, w2, w3)` with this `ep` go straight to
/// the callee's `fluid_op(badge, label, w0, w1, w2, w3)`, compiled code to
/// compiled code, with the callee's context at `ctx`.
#[derive(Clone, Copy, Debug)]
pub struct Link {
    pub ep: u64,
    pub ctx: u64,
    pub badge: u64,
}

const MEM_BASE: i32 = 0;
const MEM_SIZE: i32 = 8;
const GLOBALS: i32 = 16;
const TABLE: i32 = 24;
const HOST: i32 = 32;
const SAVED_RSP: i32 = 40;
const RESULT: i32 = 48;
const DEPTH: i32 = 56;
const STACK_LIMIT: i32 = 64;
const MEM_MAX_PAGES: i32 = 72;
const FUSED_OP: i32 = 80;
const AUX: i32 = 88;
const FUSED_IN: i32 = 96;

/// A table slot as compiled code reads it: the code address (0 = empty)
/// and the canonical signature number.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Entry {
    pub code: u64,
    pub sig: u64,
}

/// Trap codes the trampoline returns. `HOST` means the host's own code is
/// in [`Ctx::result`].
pub mod code {
    pub const UNREACHABLE: u32 = 1;
    pub const OUT_OF_BOUNDS: u32 = 2;
    pub const DIV_BY_ZERO: u32 = 3;
    pub const OVERFLOW: u32 = 4;
    pub const BAD_INDIRECT: u32 = 5;
    pub const SIG_MISMATCH: u32 = 6;
    pub const STACK_EXHAUSTED: u32 = 7;
    pub const HOST: u32 = 8;
}

pub fn trap_of(status: u32, result: u64) -> Option<Trap> {
    Some(match status {
        0 => return None,
        code::UNREACHABLE => Trap::Unreachable,
        code::OUT_OF_BOUNDS => Trap::OutOfBounds,
        code::DIV_BY_ZERO => Trap::DivByZero,
        code::OVERFLOW => Trap::Overflow,
        code::BAD_INDIRECT => Trap::BadIndirect,
        code::SIG_MISMATCH => Trap::SigMismatch,
        code::STACK_EXHAUSTED => Trap::StackExhausted,
        _ => Trap::Host(result as u32),
    })
}

pub struct Compiled {
    pub code: Vec<u8>,
    /// Offset of each function (function index space, imports first).
    pub funcs: Vec<u32>,
    /// Canonical signature of each function: equal signatures get the
    /// same number, so an indirect call compares one integer.
    pub sigs: Vec<u64>,
    /// Offset of the entry trampoline's exit path: with the trap code in
    /// `eax` and `r15` at the context, jumping here returns from the
    /// entry as a trap would (how the memory-key rung stops code that a
    /// protection key faulted).
    pub exit: u32,
}

impl Compiled {
    /// The table the embedder points [`Ctx::table`] at, for code loaded
    /// at `base`.
    pub fn table(&self, m: &Module, base: u64) -> Vec<Entry> {
        m.table
            .iter()
            .map(|e| match e {
                Some(f) => Entry { code: base + self.funcs[*f as usize] as u64, sig: self.sigs[*f as usize] },
                None => Entry { code: 0, sig: u64::MAX },
            })
            .collect()
    }
}

// Registers.
const RAX: u8 = 0;
const RCX: u8 = 1;
const RDX: u8 = 2;
const RBX: u8 = 3;
const RSP: u8 = 4;
const RBP: u8 = 5;
const RSI: u8 = 6;
const RDI: u8 = 7;
const R14: u8 = 14;
const R15: u8 = 15;

// Condition codes.
const CC_B: u8 = 2;
const CC_AE: u8 = 3;
const CC_E: u8 = 4;
const CC_NE: u8 = 5;
const CC_BE: u8 = 6;
const CC_A: u8 = 7;

#[derive(Clone, Copy)]
enum Rm {
    Reg(u8),
    /// `[base + index * (1 << scale) + disp]`
    Mem {
        base: u8,
        index: Option<(u8, u8)>,
        disp: i32,
    },
}

fn mem(base: u8, disp: i32) -> Rm {
    Rm::Mem { base, index: None, disp }
}

#[derive(Clone, Copy)]
enum Target {
    Block(u32),
    Func(u32),
    Trap(u32),
    Exit,
}

struct Asm {
    b: Vec<u8>,
    fixups: Vec<(usize, Target)>,
}

impl Asm {
    fn byte(&mut self, v: u8) {
        self.b.push(v)
    }
    fn bytes(&mut self, v: &[u8]) {
        self.b.extend_from_slice(v)
    }
    fn imm32(&mut self, v: u32) {
        self.bytes(&v.to_le_bytes())
    }

    /// One instruction: optional prefix, REX, opcode, ModRM (with SIB and
    /// displacement). `w` sets REX.W.
    fn op(&mut self, prefix: Option<u8>, w: bool, opcode: &[u8], reg: u8, rm: Rm) {
        if let Some(p) = prefix {
            self.byte(p);
        }
        let (rmb, idx) = match rm {
            Rm::Reg(r) => (r, 0),
            Rm::Mem { base, index, .. } => (base, index.map_or(0, |(i, _)| i)),
        };
        let rex = 0x40 | (w as u8) << 3 | (reg >> 3) << 2 | (idx >> 3) << 1 | (rmb >> 3);
        if rex != 0x40 {
            self.byte(rex);
        }
        self.bytes(opcode);
        let reg = (reg & 7) << 3;
        match rm {
            Rm::Reg(r) => self.byte(0xc0 | reg | (r & 7)),
            Rm::Mem { base, index, disp } => {
                let (md, d8) = if disp == 0 && base & 7 != 5 {
                    (0x00, false)
                } else if (-128..128).contains(&disp) {
                    (0x40, true)
                } else {
                    (0x80, false)
                };
                match index {
                    None if base & 7 != 4 => self.byte(md | reg | (base & 7)),
                    None => {
                        self.byte(md | reg | 4);
                        self.byte(0x24);
                    }
                    Some((i, scale)) => {
                        self.byte(md | reg | 4);
                        self.byte(scale << 6 | (i & 7) << 3 | (base & 7));
                    }
                }
                match md {
                    0x40 if d8 => self.byte(disp as i8 as u8),
                    0x80 => self.imm32(disp as u32),
                    _ => {}
                }
            }
        }
    }

    fn mov_load(&mut self, w: bool, dst: u8, src: Rm) {
        self.op(None, w, &[0x8b], dst, src)
    }
    fn mov_store(&mut self, w: bool, dst: Rm, src: u8) {
        self.op(None, w, &[0x89], src, dst)
    }
    /// `mov reg, imm` choosing the shortest exact form.
    fn mov_imm(&mut self, reg: u8, v: u64) {
        if v <= u32::MAX as u64 {
            if reg >= 8 {
                self.byte(0x41);
            }
            self.byte(0xb8 + (reg & 7));
            self.imm32(v as u32);
        } else {
            self.byte(0x48 | (reg >> 3));
            self.byte(0xb8 + (reg & 7));
            self.bytes(&v.to_le_bytes());
        }
    }
    /// ALU `dst op= src` with an "r/m, reg" opcode (add 01, sub 29, ...).
    fn alu(&mut self, w: bool, opcode: u8, dst: u8, src: u8) {
        self.op(None, w, &[opcode], src, Rm::Reg(dst))
    }
    /// `op r/m, imm32` (group 1: /0 add, /4 and, /5 sub, /7 cmp).
    fn alu_imm(&mut self, w: bool, ext: u8, rm: Rm, v: i32) {
        if (-128..128).contains(&v) {
            self.op(None, w, &[0x83], ext, rm);
            self.byte(v as i8 as u8);
        } else {
            self.op(None, w, &[0x81], ext, rm);
            self.imm32(v as u32);
        }
    }

    fn slot(l: Local) -> Rm {
        mem(RBP, -8 * (l as i32 + 1))
    }
    fn get(&mut self, reg: u8, l: Local) {
        self.mov_load(true, reg, Self::slot(l))
    }
    fn set(&mut self, l: Local, reg: u8) {
        self.mov_store(true, Self::slot(l), reg)
    }

    fn rel32(&mut self, t: Target) {
        self.fixups.push((self.b.len(), t));
        self.imm32(0);
    }
    fn jmp(&mut self, t: Target) {
        self.byte(0xe9);
        self.rel32(t);
    }
    fn jcc(&mut self, cc: u8, t: Target) {
        self.bytes(&[0x0f, 0x80 + cc]);
        self.rel32(t);
    }
    fn trap_if(&mut self, cc: u8, code: u32) {
        self.jcc(cc, Target::Trap(code))
    }
    /// Short forward jump, patched by [`Asm::here8`].
    fn jcc8(&mut self, cc: u8) -> usize {
        self.bytes(&[0x70 + cc, 0]);
        self.b.len()
    }
    fn jmp8(&mut self) -> usize {
        self.bytes(&[0xeb, 0]);
        self.b.len()
    }
    fn here8(&mut self, after: usize) {
        let d = self.b.len() - after;
        assert!(d < 128, "short jump too long");
        self.b[after - 1] = d as u8;
    }
    fn setcc(&mut self, cc: u8) {
        // setcc al; movzx eax, al
        self.bytes(&[0x0f, 0x90 + cc, 0xc0, 0x0f, 0xb6, 0xc0]);
    }
    /// Bounds check: traps unless `rax + n <= mem_size`, with `rax` the
    /// address (an unsigned value below 2^33) and `n` in `rcx` or an
    /// immediate.
    fn check_imm(&mut self, n: u32) {
        // lea rdx, [rax + n]; cmp rdx, [r15 + MEM_SIZE]; ja trap
        self.op(None, true, &[0x8d], RDX, mem(RAX, n as i32));
        self.op(None, true, &[0x3b], RDX, mem(R15, MEM_SIZE));
        self.trap_if(CC_A, code::OUT_OF_BOUNDS);
    }
    fn check_reg(&mut self, addr: u8, len: u8) {
        // lea rdx, [addr + len]; cmp rdx, [r15 + MEM_SIZE]; ja trap
        self.op(None, true, &[0x8d], RDX, Rm::Mem { base: addr, index: Some((len, 0)), disp: 0 });
        self.op(None, true, &[0x3b], RDX, mem(R15, MEM_SIZE));
        self.trap_if(CC_A, code::OUT_OF_BOUNDS);
    }
}

/// Signature numbers where equal signatures share the first index.
fn canonical(m: &Module) -> Vec<u64> {
    (0..m.sigs.len()).map(|i| m.sigs.iter().position(|s| *s == m.sigs[i]).unwrap_or(i) as u64).collect()
}

/// Compiles a valid module. The caller must have run [`validate`]; the
/// compiler relies on it for every index and type.
pub fn compile(m: &Module) -> Compiled {
    compile_fused(m, &[])
}

/// Compiles a valid module whose `fluid_fused` calls on the endpoints in
/// `links` go directly to fused callees (the fused rung). Two imports are
/// intrinsics, compiled inline whatever `links` says: `fluid_aux_set(v)`
/// and `fluid_aux_get() -> v` write and read [`Ctx::aux`].
pub fn compile_fused(m: &Module, links: &[Link]) -> Compiled {
    let canon = canonical(m);
    let mut a = Asm { b: Vec::new(), fixups: Vec::new() };
    let exit = trampoline(&mut a);
    let mut funcs = Vec::new();
    let mut sigs = Vec::new();
    for (i, imp) in m.imports.iter().enumerate() {
        funcs.push(a.b.len() as u32);
        sigs.push(canon[imp.sig as usize]);
        let sig = &m.sigs[imp.sig as usize];
        match imp.name.as_slice() {
            b"fluid_aux_set" if sig.params == [Ty::I64] && sig.result.is_none() => aux_set(&mut a),
            b"fluid_aux_get" if sig.params.is_empty() && sig.result == Some(Ty::I64) => aux_get(&mut a),
            b"fluid_fused" if sig.params == [Ty::I64; 6] && sig.result == Some(Ty::I64) => {
                fused_stub(&mut a, i as u32, links)
            }
            #[cfg(feature = "planted-bug")]
            b"fluid_poke" if sig.params == [Ty::I64; 2] && sig.result.is_none() => poke(&mut a),
            _ => import_stub(&mut a, i as u32, sig),
        }
    }
    for f in &m.funcs {
        funcs.push(a.b.len() as u32);
        sigs.push(canon[f.sig as usize]);
        function(&mut a, m, &canon, f);
    }
    // Trap stubs: eax = code, then the trampoline's exit path.
    let mut traps = [0usize; 8];
    for (c, t) in traps.iter_mut().enumerate().skip(1) {
        *t = a.b.len();
        a.mov_imm(RAX, c as u64);
        a.jmp(Target::Exit);
    }
    let fixups = core::mem::take(&mut a.fixups);
    for (at, t) in fixups {
        let to = match t {
            Target::Func(f) => funcs[f as usize] as usize,
            Target::Trap(c) => traps[c as usize],
            Target::Exit => exit,
            Target::Block(_) => unreachable!("block fixups are resolved per function"),
        };
        let rel = to as i64 - (at as i64 + 4);
        a.b[at..at + 4].copy_from_slice(&(rel as i32).to_le_bytes());
    }
    Compiled { code: a.b, funcs, sigs, exit: exit as u32 }
}

/// Emits the entry trampoline; returns the offset of its exit path.
fn trampoline(a: &mut Asm) -> usize {
    for r in [RBX, RBP, 12, 13, R14, R15] {
        if r >= 8 {
            a.byte(0x41);
        }
        a.byte(0x50 + (r & 7));
    }
    a.alu_imm(true, 5, Rm::Reg(RSP), 8); // sub rsp, 8 (re-align)
    a.op(None, true, &[0x89], RDI, Rm::Reg(R15)); // mov r15, rdi
    a.mov_load(true, R14, mem(R15, MEM_BASE));
    a.mov_store(true, mem(R15, SAVED_RSP), RSP);
    a.op(None, true, &[0xc7], 0, mem(R15, DEPTH)); // mov qword [r15+DEPTH], 0
    a.imm32(0);
    a.op(None, true, &[0x89], RCX, Rm::Reg(RAX)); // mov rax, rcx
    // Push the arguments last to first.
    a.op(None, true, &[0x85], RDX, Rm::Reg(RDX)); // test rdx, rdx
    let skip = a.jcc8(CC_E);
    let top = a.b.len();
    a.op(None, false, &[0xff], 6, Rm::Mem { base: RSI, index: Some((RDX, 3)), disp: -8 }); // push [rsi+rdx*8-8]
    a.op(None, true, &[0xff], 1, Rm::Reg(RDX)); // dec rdx
    let back = top as isize - (a.b.len() as isize + 2);
    a.bytes(&[0x75, back as i8 as u8]); // jnz top
    a.here8(skip);
    a.bytes(&[0xff, 0xd0]); // call rax
    a.mov_store(true, mem(R15, RESULT), RAX);
    a.bytes(&[0x31, 0xc0]); // xor eax, eax
    let exit = a.b.len();
    a.mov_load(true, RSP, mem(R15, SAVED_RSP));
    a.alu_imm(true, 0, Rm::Reg(RSP), 8); // add rsp, 8
    for r in [R15, R14, 13, 12, RBP, RBX] {
        if r >= 8 {
            a.byte(0x41);
        }
        a.byte(0x58 + (r & 7));
    }
    a.byte(0xc3);
    exit
}

/// Which locals a prologue clears.
enum Zero<'a> {
    All,
    Only(&'a [Local]),
}

fn prologue(a: &mut Asm, nlocals: usize, nparams: usize, count_depth: bool, zero: Zero) {
    a.byte(0x55); // push rbp
    a.op(None, true, &[0x89], RSP, Rm::Reg(RBP)); // mov rbp, rsp
    if count_depth {
        a.op(None, true, &[0xff], 0, mem(R15, DEPTH)); // inc qword [r15+DEPTH]
        a.alu_imm(true, 7, mem(R15, DEPTH), MAX_DEPTH as i32);
        a.trap_if(CC_A, code::STACK_EXHAUSTED);
    }
    let frame = (nlocals * 8).next_multiple_of(16);
    if frame > 0 {
        a.op(None, true, &[0x81], 5, Rm::Reg(RSP)); // sub rsp, frame
        a.imm32(frame as u32);
    }
    a.op(None, true, &[0x3b], RSP, mem(R15, STACK_LIMIT)); // cmp rsp, [r15+STACK_LIMIT]
    a.trap_if(CC_B, code::STACK_EXHAUSTED);
    match zero {
        Zero::All if frame > 0 => {
            // rdi = rsp; ecx = frame / 8; eax = 0; rep stosq
            a.op(None, true, &[0x89], RSP, Rm::Reg(RDI));
            a.mov_imm(RCX, frame as u64 / 8);
            a.bytes(&[0x31, 0xc0, 0xf3, 0x48, 0xab]);
        }
        Zero::Only(ls) if !ls.is_empty() => {
            a.bytes(&[0x31, 0xc0]); // xor eax, eax
            for &l in ls {
                a.set(l, RAX);
            }
        }
        _ => {}
    }
    for i in 0..nparams {
        a.mov_load(true, RAX, mem(RBP, 16 + 8 * i as i32));
        a.set(i as u32, RAX);
    }
}

fn epilogue(a: &mut Asm, count_depth: bool) {
    if count_depth {
        a.op(None, true, &[0xff], 1, mem(R15, DEPTH)); // dec qword [r15+DEPTH]
    }
    a.op(None, true, &[0x89], RBP, Rm::Reg(RSP)); // mov rsp, rbp
    a.byte(0x5d); // pop rbp
    a.byte(0xc3);
}

/// A compiled-convention function that forwards to the host.
fn import_stub(a: &mut Asm, import: u32, sig: &Sig) {
    let n = sig.params.len();
    prologue(a, n, n, false, Zero::All);
    host_call(a, import, &(0..n as u32).collect::<Vec<_>>());
    if sig.result == Some(Ty::I32) {
        a.bytes(&[0x89, 0xc0]); // mov eax, eax
    }
    epilogue(a, false);
}

fn aux_set(a: &mut Asm) {
    prologue(a, 1, 1, false, Zero::All);
    a.get(RAX, 0);
    a.mov_store(true, mem(R15, AUX), RAX);
    epilogue(a, false);
}

/// The planted bug: a store to an absolute address, unchecked.
#[cfg(feature = "planted-bug")]
fn poke(a: &mut Asm) {
    prologue(a, 2, 2, false, Zero::All);
    a.get(RAX, 0);
    a.get(RCX, 1);
    a.mov_store(true, mem(RAX, 0), RCX);
    epilogue(a, false);
}

fn aux_get(a: &mut Asm) {
    a.mov_load(true, RAX, mem(R15, AUX));
    a.byte(0xc3);
}

/// `fluid_fused(ep, label, w0, w1, w2, w3) -> value`, status in `aux`
/// (0: not fused, 1: ok, 2: error). For an `ep` in `links` whose callee is
/// ready, it switches to the callee's context on this same stack (the
/// callee's stack limit, depth and unwind point become the caller's, so a
/// trap in the callee unwinds the caller's whole request: the fused group
/// fails as one), calls its `fluid_op`, and switches back. Otherwise it
/// asks the host, which answers "not fused".
fn fused_stub(a: &mut Asm, import: u32, links: &[Link]) {
    prologue(a, 6, 6, false, Zero::All);
    for l in links {
        let mut skips = Vec::new();
        a.get(RAX, 0);
        a.mov_imm(RCX, l.ep);
        a.alu(true, 0x39, RAX, RCX); // cmp rax, rcx
        a.bytes(&[0x0f, 0x85]); // jne next
        skips.push(a.b.len());
        a.imm32(0);
        a.mov_imm(RDX, l.ctx);
        a.alu_imm(true, 7, mem(RDX, FUSED_OP), 0); // cmp qword [rdx+FUSED_OP], 0
        a.bytes(&[0x0f, 0x84]); // je next
        skips.push(a.b.len());
        a.imm32(0);
        a.bytes(&[0x41, 0x56, 0x41, 0x57]); // push r14; push r15
        a.mov_load(true, RAX, mem(R15, SAVED_RSP));
        a.mov_load(true, RCX, mem(R15, STACK_LIMIT));
        a.mov_load(true, RSI, mem(R15, DEPTH));
        a.op(None, true, &[0x89], R15, Rm::Reg(RDI)); // mov rdi, r15 (the caller)
        a.op(None, true, &[0x89], RDX, Rm::Reg(R15)); // mov r15, rdx
        for f in [SAVED_RSP, STACK_LIMIT, DEPTH, FUSED_IN] {
            a.op(None, false, &[0xff], 6, mem(R15, f)); // push [r15+f]
        }
        a.mov_store(true, mem(R15, SAVED_RSP), RAX);
        a.mov_store(true, mem(R15, STACK_LIMIT), RCX);
        a.mov_store(true, mem(R15, DEPTH), RSI);
        a.mov_store(true, mem(R15, FUSED_IN), RDI);
        a.mov_load(true, R14, mem(R15, MEM_BASE));
        for local in (1..6).rev() {
            a.get(RAX, local);
            a.byte(0x50); // push rax
        }
        a.mov_imm(RAX, l.badge);
        a.byte(0x50);
        a.op(None, false, &[0xff], 2, mem(R15, FUSED_OP)); // call [r15+FUSED_OP]
        a.alu_imm(true, 0, Rm::Reg(RSP), 48);
        a.mov_load(true, RCX, mem(R15, AUX));
        for f in [FUSED_IN, DEPTH, STACK_LIMIT, SAVED_RSP] {
            a.op(None, false, &[0x8f], 0, mem(R15, f)); // pop [r15+f]
        }
        a.bytes(&[0x41, 0x5f, 0x41, 0x5e]); // pop r15; pop r14
        a.mov_store(true, mem(R15, AUX), RCX);
        epilogue(a, false);
        let next = a.b.len();
        for at in skips {
            let rel = (next - (at + 4)) as u32;
            a.b[at..at + 4].copy_from_slice(&rel.to_le_bytes());
        }
    }
    host_call(a, import, &[0, 1, 2, 3, 4, 5]);
    epilogue(a, false);
}

/// Calls the host with the locals `args`; the result is left in `rax`.
fn host_call(a: &mut Asm, import: u32, args: &[Local]) {
    a.op(None, true, &[0x89], RSP, Rm::Reg(RBX)); // mov rbx, rsp
    a.alu_imm(true, 4, Rm::Reg(RSP), -16); // and rsp, -16
    let room = (args.len() * 8).next_multiple_of(16);
    if room > 0 {
        a.alu_imm(true, 5, Rm::Reg(RSP), room as i32);
    }
    for (i, l) in args.iter().enumerate() {
        a.get(RAX, *l);
        a.mov_store(true, mem(RSP, 8 * i as i32), RAX);
    }
    a.op(None, true, &[0x89], R15, Rm::Reg(RDI)); // mov rdi, r15
    a.mov_imm(RSI, import as u64);
    a.op(None, true, &[0x89], RSP, Rm::Reg(RDX)); // mov rdx, rsp
    a.mov_imm(RCX, args.len() as u64);
    a.op(None, false, &[0xff], 2, mem(R15, HOST)); // call [r15+HOST]
    a.op(None, true, &[0x89], RBX, Rm::Reg(RSP)); // mov rsp, rbx
    a.bytes(&[0x85, 0xc0]); // test eax, eax
    a.jcc(CC_NE, Target::Exit);
    a.mov_load(true, RAX, mem(R15, RESULT));
}

/// The locals that some path may read before writing, and so must start
/// at zero. The other locals need no clearing: a forward must-analysis
/// shows every read of them comes after a write on every path. Clearing
/// only these is what makes a call into a big function (a dispatcher with
/// hundreds of locals) cheap.
pub fn read_before_write(f: &Func, nparams: usize) -> Vec<Local> {
    let n = f.locals.len();
    let words = n.div_ceil(64).max(1);
    let full = vec![!0u64; words];
    // Assigned on entry to each block; unreachable blocks stay "all".
    let mut entry = vec![full.clone(); f.blocks.len()];
    if f.blocks.is_empty() {
        return Vec::new();
    }
    entry[0] = vec![0u64; words];
    for p in 0..nparams {
        entry[0][p / 64] |= 1 << (p % 64);
    }
    let def = |set: &mut [u64], l: Local| set[l as usize / 64] |= 1 << (l % 64);
    let succs = |t: &Term| -> Vec<BlockId> {
        match t {
            Term::Jump(b) => vec![*b],
            Term::Branch { then, other, .. } => vec![*then, *other],
            Term::Switch { targets, default, .. } => {
                let mut v = targets.clone();
                v.push(*default);
                v
            }
            Term::Return(_) | Term::Trap => Vec::new(),
        }
    };
    let mut reachable = vec![false; f.blocks.len()];
    reachable[0] = true;
    let mut changed = true;
    while changed {
        changed = false;
        for (i, b) in f.blocks.iter().enumerate() {
            if !reachable[i] {
                continue;
            }
            let mut set = entry[i].clone();
            for inst in &b.insts {
                if let Some(d) = inst_def(inst) {
                    def(&mut set, d);
                }
            }
            for s in succs(&b.term) {
                let s = s as usize;
                let mut next: Vec<u64> = entry[s].iter().zip(&set).map(|(x, y)| x & y).collect();
                if s == 0 {
                    // The entry block also starts with only the parameters.
                    next.iter_mut().zip(&entry[0]).for_each(|(x, y)| *x &= y);
                }
                if !reachable[s] || next != entry[s] {
                    reachable[s] = true;
                    entry[s] = next;
                    changed = true;
                }
            }
        }
    }
    let mut need = vec![0u64; words];
    for (i, b) in f.blocks.iter().enumerate() {
        if !reachable[i] {
            continue;
        }
        let mut set = entry[i].clone();
        let mut uses = |set: &[u64], l: Local| {
            if set[l as usize / 64] & (1 << (l % 64)) == 0 {
                need[l as usize / 64] |= 1 << (l % 64);
            }
        };
        for inst in &b.insts {
            inst_uses(inst, |l| uses(&set, l));
            if let Some(d) = inst_def(inst) {
                def(&mut set, d);
            }
        }
        match &b.term {
            Term::Branch { cond: l, .. } | Term::Switch { index: l, .. } => uses(&set, *l),
            Term::Return(Some(l)) => uses(&set, *l),
            _ => {}
        }
    }
    (0..n as Local).filter(|l| need[*l as usize / 64] & (1 << (l % 64)) != 0).collect()
}

fn inst_def(i: &Inst) -> Option<Local> {
    match i {
        Inst::Const { dst, .. }
        | Inst::Copy { dst, .. }
        | Inst::Un { dst, .. }
        | Inst::Bin { dst, .. }
        | Inst::Select { dst, .. }
        | Inst::Load { dst, .. }
        | Inst::GlobalGet { dst, .. }
        | Inst::MemSize { dst }
        | Inst::MemGrow { dst, .. } => Some(*dst),
        Inst::Call { ret, .. } | Inst::CallIndirect { ret, .. } => *ret,
        Inst::Store { .. } | Inst::GlobalSet { .. } | Inst::MemCopy { .. } | Inst::MemFill { .. } => None,
    }
}

fn inst_uses(i: &Inst, mut u: impl FnMut(Local)) {
    match i {
        Inst::Const { .. } | Inst::GlobalGet { .. } | Inst::MemSize { .. } => {}
        Inst::Copy { src, .. } | Inst::Un { src, .. } | Inst::GlobalSet { src, .. } => u(*src),
        Inst::Bin { a, b, .. } => {
            u(*a);
            u(*b);
        }
        Inst::Select { cond, a, b, .. } => {
            u(*cond);
            u(*a);
            u(*b);
        }
        Inst::Load { addr, .. } => u(*addr),
        Inst::Store { src, addr, .. } => {
            u(*src);
            u(*addr);
        }
        Inst::MemGrow { delta, .. } => u(*delta),
        Inst::MemCopy { dst, src, len } => {
            u(*dst);
            u(*src);
            u(*len);
        }
        Inst::MemFill { dst, value, len } => {
            u(*dst);
            u(*value);
            u(*len);
        }
        Inst::Call { args, .. } => args.iter().for_each(|l| u(*l)),
        Inst::CallIndirect { index, args, .. } => {
            u(*index);
            args.iter().for_each(|l| u(*l));
        }
    }
}

fn function(a: &mut Asm, m: &Module, canon: &[u64], f: &Func) {
    let nparams = m.sigs[f.sig as usize].params.len();
    let unset = read_before_write(f, nparams);
    let zero = if unset.len() * 2 > f.locals.len() { Zero::All } else { Zero::Only(&unset) };
    prologue(a, f.locals.len(), nparams, true, zero);
    let start = a.fixups.len();
    let mut blocks = vec![0usize; f.blocks.len()];
    for (i, b) in f.blocks.iter().enumerate() {
        blocks[i] = a.b.len();
        for inst in &b.insts {
            instruction(a, m, canon, f, inst);
        }
        let l = |a: &mut Asm, x: Local| a.get(RAX, x);
        match &b.term {
            Term::Jump(t) => a.jmp(Target::Block(*t)),
            Term::Branch { cond, then, other } => {
                l(a, *cond);
                a.alu(true, 0x85, RAX, RAX);
                a.jcc(CC_NE, Target::Block(*then));
                a.jmp(Target::Block(*other));
            }
            Term::Switch { index, targets, default } => {
                l(a, *index);
                for (k, t) in targets.iter().enumerate() {
                    a.alu_imm(true, 7, Rm::Reg(RAX), k as i32);
                    a.jcc(CC_E, Target::Block(*t));
                }
                a.jmp(Target::Block(*default));
            }
            Term::Return(r) => {
                if let Some(r) = r {
                    l(a, *r);
                }
                epilogue(a, true);
            }
            Term::Trap => a.jmp(Target::Trap(code::UNREACHABLE)),
        }
    }
    // Resolve this function's block jumps; keep the rest for later.
    let mine = a.fixups.split_off(start);
    for (at, t) in mine {
        if let Target::Block(b) = t {
            let rel = blocks[b as usize] as i64 - (at as i64 + 4);
            a.b[at..at + 4].copy_from_slice(&(rel as i32).to_le_bytes());
        } else {
            a.fixups.push((at, t));
        }
    }
}

fn instruction(a: &mut Asm, m: &Module, canon: &[u64], f: &Func, inst: &Inst) {
    let ty = |l: Local| f.locals[l as usize];
    match inst {
        Inst::Const { dst, value } => {
            a.mov_imm(RAX, *value);
            a.set(*dst, RAX);
        }
        Inst::Copy { dst, src } => {
            a.get(RAX, *src);
            a.set(*dst, RAX);
        }
        Inst::Un { op, dst, src } => {
            a.get(RAX, *src);
            unary(a, *op, ty(*src));
            a.set(*dst, RAX);
        }
        Inst::Bin { op, dst, a: x, b: y } => {
            a.get(RAX, *x);
            a.get(RCX, *y);
            binary(a, *op, ty(*x));
            a.set(*dst, RAX);
        }
        Inst::Select { dst, cond, a: x, b: y } => {
            a.get(RAX, *x);
            a.get(RCX, *y);
            a.get(RDX, *cond);
            a.alu(true, 0x85, RDX, RDX);
            a.op(None, true, &[0x0f, 0x44], RAX, Rm::Reg(RCX)); // cmovz rax, rcx
            a.set(*dst, RAX);
        }
        Inst::Load { dst, addr, offset, width, signed } => {
            address(a, *addr, *offset);
            a.check_imm(width.bytes());
            let at = Rm::Mem { base: R14, index: Some((RAX, 0)), disp: 0 };
            let w64 = ty(*dst) == Ty::I64;
            match (width, signed) {
                (Width::W8, false) => a.op(None, false, &[0x0f, 0xb6], RAX, at),
                (Width::W8, true) => a.op(None, w64, &[0x0f, 0xbe], RAX, at),
                (Width::W16, false) => a.op(None, false, &[0x0f, 0xb7], RAX, at),
                (Width::W16, true) => a.op(None, w64, &[0x0f, 0xbf], RAX, at),
                (Width::W32, false) => a.mov_load(false, RAX, at),
                (Width::W32, true) => a.op(None, true, &[0x63], RAX, at),
                (Width::W64, _) => a.mov_load(true, RAX, at),
            }
            a.set(*dst, RAX);
        }
        Inst::Store { src, addr, offset, width } => {
            address(a, *addr, *offset);
            a.check_imm(width.bytes());
            a.get(RCX, *src);
            let at = Rm::Mem { base: R14, index: Some((RAX, 0)), disp: 0 };
            match width {
                Width::W8 => a.op(None, false, &[0x88], RCX, at),
                Width::W16 => a.op(Some(0x66), false, &[0x89], RCX, at),
                Width::W32 => a.mov_store(false, at, RCX),
                Width::W64 => a.mov_store(true, at, RCX),
            }
        }
        Inst::GlobalGet { dst, global } => {
            a.mov_load(true, RCX, mem(R15, GLOBALS));
            a.mov_load(true, RAX, mem(RCX, 8 * *global as i32));
            a.set(*dst, RAX);
        }
        Inst::GlobalSet { global, src } => {
            a.mov_load(true, RCX, mem(R15, GLOBALS));
            a.get(RAX, *src);
            a.mov_store(true, mem(RCX, 8 * *global as i32), RAX);
        }
        Inst::MemSize { dst } => {
            a.mov_load(true, RAX, mem(R15, MEM_SIZE));
            a.op(None, true, &[0xc1], 5, Rm::Reg(RAX)); // shr rax, 16
            a.byte(16);
            a.set(*dst, RAX);
        }
        Inst::MemGrow { dst, delta } => {
            a.get(RAX, *delta);
            a.mov_load(true, RCX, mem(R15, MEM_SIZE));
            a.op(None, true, &[0xc1], 5, Rm::Reg(RCX)); // shr rcx, 16
            a.byte(16);
            a.op(None, true, &[0x8d], RDX, Rm::Mem { base: RCX, index: Some((RAX, 0)), disp: 0 }); // lea rdx, [rcx+rax]
            a.op(None, true, &[0x3b], RDX, mem(R15, MEM_MAX_PAGES)); // cmp rdx, [max]
            let fail = a.jcc8(CC_A);
            a.op(None, true, &[0xc1], 4, Rm::Reg(RDX)); // shl rdx, 16
            a.byte(16);
            a.mov_store(true, mem(R15, MEM_SIZE), RDX);
            a.op(None, true, &[0x89], RCX, Rm::Reg(RAX)); // mov rax, rcx
            let done = a.jmp8();
            a.here8(fail);
            a.mov_imm(RAX, u32::MAX as u64);
            a.here8(done);
            a.set(*dst, RAX);
        }
        Inst::MemCopy { dst, src, len } => {
            a.get(RDI, *dst);
            a.get(RSI, *src);
            a.get(RCX, *len);
            a.check_reg(RDI, RCX);
            a.check_reg(RSI, RCX);
            a.alu(true, 0x01, RDI, R14);
            a.alu(true, 0x01, RSI, R14);
            a.alu(true, 0x39, RDI, RSI); // cmp rdi, rsi
            let backward = a.jcc8(CC_A);
            a.bytes(&[0xf3, 0xa4]); // rep movsb
            let done = a.jmp8();
            a.here8(backward);
            // Point at the last byte of each range and copy downwards.
            a.alu(true, 0x01, RDI, RCX);
            a.alu(true, 0x01, RSI, RCX);
            a.op(None, true, &[0xff], 1, Rm::Reg(RDI));
            a.op(None, true, &[0xff], 1, Rm::Reg(RSI));
            a.bytes(&[0xfd, 0xf3, 0xa4, 0xfc]); // std; rep movsb; cld
            a.here8(done);
        }
        Inst::MemFill { dst, value, len } => {
            a.get(RDI, *dst);
            a.get(RCX, *len);
            a.check_reg(RDI, RCX);
            a.get(RAX, *value);
            a.alu(true, 0x01, RDI, R14);
            a.bytes(&[0xf3, 0xaa]); // rep stosb
        }
        Inst::Call { func, args, ret } => {
            push_args(a, args);
            a.byte(0xe8);
            a.rel32(Target::Func(*func));
            pop_args(a, args.len());
            if let Some(r) = ret {
                a.set(*r, RAX);
            }
        }
        Inst::CallIndirect { sig, index, args, ret } => {
            // rax = &table[index], checked; then the signature.
            a.get(RAX, *index);
            a.alu_imm(true, 7, Rm::Reg(RAX), m.table.len() as i32);
            a.trap_if(CC_AE, code::BAD_INDIRECT);
            a.op(None, true, &[0xc1], 4, Rm::Reg(RAX)); // shl rax, 4
            a.byte(4);
            a.op(None, true, &[0x03], RAX, mem(R15, TABLE)); // add rax, [r15+TABLE]
            a.alu_imm(true, 7, mem(RAX, 0), 0); // cmp qword [rax], 0
            a.trap_if(CC_E, code::BAD_INDIRECT);
            a.alu_imm(true, 7, mem(RAX, 8), canon[*sig as usize] as i32);
            a.trap_if(CC_NE, code::SIG_MISMATCH);
            a.mov_load(true, RAX, mem(RAX, 0));
            push_args(a, args);
            a.bytes(&[0xff, 0xd0]); // call rax
            pop_args(a, args.len());
            if let Some(r) = ret {
                a.set(*r, RAX);
            }
        }
    }
}

fn push_args(a: &mut Asm, args: &[Local]) {
    for l in args.iter().rev() {
        a.op(None, false, &[0xff], 6, Asm::slot(*l)); // push qword [slot]
    }
}

fn pop_args(a: &mut Asm, n: usize) {
    if n > 0 {
        a.alu_imm(true, 0, Rm::Reg(RSP), 8 * n as i32);
    }
}

/// rax = addr (a u32) + offset (a u32), as a 64-bit sum.
fn address(a: &mut Asm, addr: Local, offset: u32) {
    a.get(RAX, addr);
    if offset != 0 {
        a.mov_imm(RCX, offset as u64);
        a.alu(true, 0x01, RAX, RCX);
    }
}

fn unary(a: &mut Asm, op: UnOp, ty: Ty) {
    let w = ty == Ty::I64;
    let bits = ty.bytes() * 8;
    match op {
        UnOp::Eqz => {
            a.alu(true, 0x85, RAX, RAX);
            a.setcc(CC_E);
        }
        UnOp::Clz => {
            // bsr gives the top bit's index; clz = index ^ (bits - 1),
            // and for zero use 2*bits - 1 so the xor gives bits.
            a.op(None, w, &[0x0f, 0xbd], RAX, Rm::Reg(RAX));
            let nz = a.jcc8(CC_NE);
            a.mov_imm(RAX, 2 * bits as u64 - 1);
            a.here8(nz);
            a.alu_imm(false, 6, Rm::Reg(RAX), bits as i32 - 1); // xor eax, bits-1
        }
        UnOp::Ctz => {
            a.op(None, w, &[0x0f, 0xbc], RAX, Rm::Reg(RAX));
            let nz = a.jcc8(CC_NE);
            a.mov_imm(RAX, bits as u64);
            a.here8(nz);
        }
        UnOp::Popcnt => {
            // ecx = 0; while rax != 0 { rax &= rax - 1; ecx++ }
            a.bytes(&[0x31, 0xc9]);
            a.alu(true, 0x85, RAX, RAX);
            let done = a.jcc8(CC_E);
            let top = a.b.len();
            a.op(None, true, &[0x8d], RDX, mem(RAX, -1));
            a.alu(true, 0x21, RAX, RDX);
            a.bytes(&[0xff, 0xc1]); // inc ecx
            a.alu(true, 0x85, RAX, RAX);
            let back = top as isize - (a.b.len() as isize + 2);
            a.bytes(&[0x75, back as i8 as u8]);
            a.here8(done);
            a.bytes(&[0x89, 0xc8]); // mov eax, ecx
        }
        UnOp::Wrap => a.bytes(&[0x89, 0xc0]),
        UnOp::ExtendS | UnOp::Extend32 => a.op(None, true, &[0x63], RAX, Rm::Reg(RAX)),
        UnOp::ExtendU => {}
        UnOp::Extend8 => a.op(None, w, &[0x0f, 0xbe], RAX, Rm::Reg(RAX)),
        UnOp::Extend16 => a.op(None, w, &[0x0f, 0xbf], RAX, Rm::Reg(RAX)),
    }
}

/// rax = rax op rcx, for values of type `ty`.
fn binary(a: &mut Asm, op: BinOp, ty: Ty) {
    let w = ty == Ty::I64;
    let simple = |a: &mut Asm, opcode: u8| a.alu(w, opcode, RAX, RCX);
    let shift = |a: &mut Asm, ext: u8| a.op(None, w, &[0xd3], ext, Rm::Reg(RAX));
    let compare = |a: &mut Asm, cc: u8| {
        a.alu(w, 0x39, RAX, RCX);
        a.setcc(cc);
    };
    match op {
        BinOp::Add => simple(a, 0x01),
        BinOp::Sub => simple(a, 0x29),
        BinOp::And => simple(a, 0x21),
        BinOp::Or => simple(a, 0x09),
        BinOp::Xor => simple(a, 0x31),
        BinOp::Mul => a.op(None, w, &[0x0f, 0xaf], RAX, Rm::Reg(RCX)),
        BinOp::DivU | BinOp::RemU => {
            a.alu(w, 0x85, RCX, RCX);
            a.trap_if(CC_E, code::DIV_BY_ZERO);
            a.bytes(&[0x31, 0xd2]); // xor edx, edx
            a.op(None, w, &[0xf7], 6, Rm::Reg(RCX)); // div
            if op == BinOp::RemU {
                a.alu(w, 0x89, RAX, RDX); // mov rax, rdx
            }
        }
        BinOp::DivS => {
            a.alu(w, 0x85, RCX, RCX);
            a.trap_if(CC_E, code::DIV_BY_ZERO);
            // MIN / -1 overflows: trap before the CPU faults.
            a.alu_imm(w, 7, Rm::Reg(RCX), -1);
            let ok = a.jcc8(CC_NE);
            a.mov_imm(RDX, if w { 1 << 63 } else { 1 << 31 });
            a.alu(w, 0x39, RAX, RDX);
            a.trap_if(CC_E, code::OVERFLOW);
            a.here8(ok);
            cdq(a, w);
            a.op(None, w, &[0xf7], 7, Rm::Reg(RCX)); // idiv
        }
        BinOp::RemS => {
            a.alu(w, 0x85, RCX, RCX);
            a.trap_if(CC_E, code::DIV_BY_ZERO);
            // x % -1 is 0, and MIN % -1 would fault, so do it here.
            a.alu_imm(w, 7, Rm::Reg(RCX), -1);
            let general = a.jcc8(CC_NE);
            a.bytes(&[0x31, 0xc0]); // xor eax, eax
            let done = a.jmp8();
            a.here8(general);
            cdq(a, w);
            a.op(None, w, &[0xf7], 7, Rm::Reg(RCX));
            a.alu(w, 0x89, RAX, RDX);
            a.here8(done);
        }
        BinOp::Shl => shift(a, 4),
        BinOp::ShrS => shift(a, 7),
        BinOp::ShrU => shift(a, 5),
        BinOp::Rotl => shift(a, 0),
        BinOp::Rotr => shift(a, 1),
        BinOp::Eq => compare(a, CC_E),
        BinOp::Ne => compare(a, CC_NE),
        BinOp::LtS => compare(a, 0xc),
        BinOp::LtU => compare(a, CC_B),
        BinOp::GtS => compare(a, 0xf),
        BinOp::GtU => compare(a, CC_A),
        BinOp::LeS => compare(a, 0xe),
        BinOp::LeU => compare(a, CC_BE),
        BinOp::GeS => compare(a, 0xd),
        BinOp::GeU => compare(a, CC_AE),
    }
}

/// Sign-extend rax into rdx (cqo or cdq).
fn cdq(a: &mut Asm, w: bool) {
    if w {
        a.byte(0x48);
    }
    a.byte(0x99);
}
