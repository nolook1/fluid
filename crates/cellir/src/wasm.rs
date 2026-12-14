// SPDX-License-Identifier: MPL-2.0
//! Translation from WebAssembly (the integer subset Rust's `wasm32`
//! target emits) to the cell IR.
//!
//! Each position of Wasm's operand stack becomes an IR local, one per
//! position and type, so values flow through locals and every branch to a
//! label copies its operands to the positions the label expects. Wasm
//! locals become the first IR locals. Structured control flow becomes
//! basic blocks: `block` and `if` get an end block, `loop` a header block.
//! Code after an unconditional branch goes into a fresh block nothing
//! jumps to, with Wasm's polymorphic stack modelled by fresh locals.
//!
//! Not supported, and rejected: floating point, SIMD, reference values,
//! imported memories, tables or globals, passive segments, the start
//! function, more than one function result. Whatever is accepted is then
//! checked again by the IR validator, so a translation bug can produce a
//! wrong module but not an unsafe one.

use alloc::vec;
use alloc::vec::Vec;

use crate::*;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Error {
    pub at: usize,
    pub what: &'static str,
}

struct R<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> R<'a> {
    fn err(&self, what: &'static str) -> Error {
        Error { at: self.at, what }
    }
    fn byte(&mut self) -> Result<u8, Error> {
        let v = *self.b.get(self.at).ok_or(self.err("unexpected end"))?;
        self.at += 1;
        Ok(v)
    }
    fn uleb(&mut self, bits: u32) -> Result<u64, Error> {
        let mut v = 0u64;
        let mut shift = 0;
        loop {
            let b = self.byte()?;
            if shift >= bits || (shift + 7 > bits && (b & 0x7f) >> (bits - shift) != 0) {
                return Err(self.err("integer too large"));
            }
            v |= ((b & 0x7f) as u64) << shift;
            shift += 7;
            if b & 0x80 == 0 {
                return Ok(v);
            }
        }
    }
    fn u32(&mut self) -> Result<u32, Error> {
        Ok(self.uleb(32)? as u32)
    }
    /// Signed LEB128 of at most `bits` bits, as a sign-extended i64.
    fn sleb(&mut self, bits: u32) -> Result<i64, Error> {
        let mut v: i128 = 0;
        let mut shift = 0;
        loop {
            if shift >= 7 * bits.div_ceil(7) {
                return Err(self.err("integer too long"));
            }
            let b = self.byte()?;
            v |= ((b & 0x7f) as i128) << shift;
            shift += 7;
            if b & 0x80 == 0 {
                if b & 0x40 != 0 {
                    v -= 1i128 << shift;
                }
                let lim = 1i128 << (bits - 1);
                if v < -lim || v >= lim {
                    return Err(self.err("integer too large"));
                }
                return Ok(v as i64);
            }
        }
    }
    fn count(&mut self) -> Result<usize, Error> {
        let n = self.u32()? as usize;
        if n > self.b.len() - self.at {
            return Err(self.err("count larger than the input"));
        }
        Ok(n)
    }
    fn bytes(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let end = self.at.checked_add(n).filter(|e| *e <= self.b.len()).ok_or(self.err("unexpected end"))?;
        let v = &self.b[self.at..end];
        self.at = end;
        Ok(v)
    }
    fn name(&mut self) -> Result<&'a [u8], Error> {
        let n = self.count()?;
        self.bytes(n)
    }
    fn ty(&mut self) -> Result<Ty, Error> {
        match self.byte()? {
            0x7f => Ok(Ty::I32),
            0x7e => Ok(Ty::I64),
            0x7d | 0x7c => Err(self.err("floating point is not supported")),
            _ => Err(self.err("unsupported value type")),
        }
    }
    fn limits(&mut self) -> Result<(u32, Option<u32>), Error> {
        match self.byte()? {
            0 => Ok((self.u32()?, None)),
            1 => Ok((self.u32()?, Some(self.u32()?))),
            _ => Err(self.err("unsupported limits (shared or 64-bit)")),
        }
    }
    /// A constant expression: `i32.const`, `i64.const`, then `end`.
    fn const_expr(&mut self) -> Result<u64, Error> {
        let v = match self.byte()? {
            0x41 => self.sleb(32)? as u32 as u64,
            0x42 => self.sleb(64)? as u64,
            _ => return Err(self.err("unsupported constant expression")),
        };
        if self.byte()? != 0x0b {
            return Err(self.err("constant expression too long"));
        }
        Ok(v)
    }
}

/// Wasm function types: parameters and results.
#[derive(Clone, PartialEq, Eq, Debug)]
struct FnType {
    params: Vec<Ty>,
    results: Vec<Ty>,
}

/// Translates a Wasm module. `default_max` is the memory maximum in pages
/// when the module does not declare one (Rust's output does not).
pub fn translate(bytes: &[u8], default_max: u32) -> Result<Module, Error> {
    let mut r = R { b: bytes, at: 0 };
    if r.bytes(8).ok() != Some(b"\0asm\x01\0\0\0") {
        return Err(Error { at: 0, what: "not a WebAssembly 1.0 module" });
    }
    let mut types: Vec<FnType> = Vec::new();
    let mut m = Module::default();
    let mut func_types: Vec<u32> = Vec::new();
    let mut table_size = 0u32;
    let mut has_memory = false;
    let mut last = 0u8;
    while r.at < bytes.len() {
        let id = r.byte()?;
        let len = r.count()?;
        let body = r.bytes(len)?;
        let mut s = R { b: bytes, at: r.at - len };
        let end = r.at;
        let _ = body;
        if id != 0 {
            // Sections in order (12, data count, goes before code).
            let rank = |i: u8| {
                if i == 12 {
                    9
                } else if i >= 10 {
                    i + 1
                } else {
                    i
                }
            };
            if rank(id) <= rank(last) {
                return Err(s.err("section out of order"));
            }
            last = id;
        }
        match id {
            0 => {}
            1 => {
                for _ in 0..s.count()? {
                    if s.byte()? != 0x60 {
                        return Err(s.err("bad function type"));
                    }
                    let params = (0..s.count()?).map(|_| s.ty()).collect::<Result<Vec<_>, _>>()?;
                    let results = (0..s.count()?).map(|_| s.ty()).collect::<Result<Vec<_>, _>>()?;
                    types.push(FnType { params, results });
                }
            }
            2 => {
                for _ in 0..s.count()? {
                    let module = s.name()?;
                    let field = s.name()?;
                    if s.byte()? != 0 {
                        return Err(s.err("only function imports are supported"));
                    }
                    let t = s.u32()?;
                    let mut name = module.to_vec();
                    name.push(b'.');
                    name.extend_from_slice(field);
                    func_types.push(t);
                    m.imports.push(Import { name, sig: t });
                }
            }
            3 => {
                for _ in 0..s.count()? {
                    func_types.push(s.u32()?);
                }
            }
            4 => {
                let n = s.count()?;
                if n > 1 {
                    return Err(s.err("more than one table"));
                }
                if n == 1 {
                    if s.byte()? != 0x70 {
                        return Err(s.err("only funcref tables are supported"));
                    }
                    table_size = s.limits()?.0;
                    if table_size > MAX_ITEMS {
                        return Err(s.err("table too large"));
                    }
                    m.table = vec![None; table_size as usize];
                }
            }
            5 => {
                let n = s.count()?;
                if n > 1 {
                    return Err(s.err("more than one memory"));
                }
                if n == 1 {
                    let (min, max) = s.limits()?;
                    m.mem_min = min;
                    m.mem_max = max.unwrap_or(default_max.max(min)).min(MAX_PAGES);
                    has_memory = true;
                }
            }
            6 => {
                for _ in 0..s.count()? {
                    let ty = s.ty()?;
                    let mutable = match s.byte()? {
                        0 => false,
                        1 => true,
                        _ => return Err(s.err("bad mutability")),
                    };
                    let init = s.const_expr()? & ty.mask();
                    m.globals.push(Global { ty, mutable, init });
                }
            }
            7 => {
                for _ in 0..s.count()? {
                    let name = s.name()?.to_vec();
                    let kind = s.byte()?;
                    let idx = s.u32()?;
                    if kind == 0 {
                        m.exports.push(Export { name, func: idx });
                    }
                }
            }
            8 => return Err(s.err("start functions are not supported")),
            9 => {
                for _ in 0..s.count()? {
                    let offset = match s.u32()? {
                        0 => s.const_expr()?,
                        2 => {
                            if s.u32()? != 0 {
                                return Err(s.err("table index"));
                            }
                            let o = s.const_expr()?;
                            if s.byte()? != 0 {
                                return Err(s.err("element kind"));
                            }
                            o
                        }
                        _ => return Err(s.err("unsupported element segment")),
                    };
                    let n = s.count()?;
                    for k in 0..n {
                        let f = s.u32()?;
                        let at = offset + k as u64;
                        let slot = m.table.get_mut(at as usize).ok_or(s.err("element segment outside the table"))?;
                        *slot = Some(f);
                    }
                }
            }
            10 => {
                let n = s.count()?;
                let first = m.imports.len();
                if first + n != func_types.len() {
                    return Err(s.err("function and code counts differ"));
                }
                // Signatures first: IR signatures are the Wasm types
                // (single result).
                for t in &types {
                    if t.results.len() > 1 {
                        m.sigs.push(Sig { params: t.params.clone(), result: None });
                    } else {
                        m.sigs.push(Sig { params: t.params.clone(), result: t.results.first().copied() });
                    }
                }
                for i in 0..n {
                    let size = s.count()?;
                    let body_end = s.at + size;
                    let t = *func_types.get(first + i).ok_or(s.err("function type"))?;
                    let ft = types.get(t as usize).ok_or(s.err("function type"))?;
                    if ft.results.len() > 1 {
                        return Err(s.err("more than one result"));
                    }
                    let f = function(&mut s, &types, &func_types, ft, t, body_end, &m)?;
                    if s.at != body_end {
                        return Err(s.err("function body size"));
                    }
                    m.funcs.push(f);
                }
            }
            11 => {
                for _ in 0..s.count()? {
                    let offset = match s.u32()? {
                        0 => s.const_expr()?,
                        2 => {
                            if s.u32()? != 0 {
                                return Err(s.err("memory index"));
                            }
                            s.const_expr()?
                        }
                        _ => return Err(s.err("passive data segments are not supported")),
                    };
                    let n = s.count()?;
                    let bytes = s.bytes(n)?.to_vec();
                    m.data.push(Data { offset: offset as u32, bytes });
                }
            }
            12 => {
                s.u32()?;
            }
            _ => return Err(s.err("unknown section")),
        }
        if id != 0 && s.at != end {
            return Err(s.err("section size"));
        }
    }
    if m.sigs.is_empty() {
        for t in &types {
            m.sigs.push(Sig { params: t.params.clone(), result: t.results.first().copied() });
        }
    }
    for t in &func_types {
        if *t as usize >= types.len() {
            return Err(Error { at: bytes.len(), what: "function type" });
        }
    }
    if func_types.len() != m.imports.len() + m.funcs.len() {
        return Err(Error { at: bytes.len(), what: "functions without code" });
    }
    if !has_memory {
        m.mem_min = 0;
        m.mem_max = 0;
    }
    let _ = table_size;
    Ok(m)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Block,
    Loop,
    If,
    Else,
}

struct Frame {
    kind: Kind,
    /// Where a branch to this label goes: the end block, or the loop header.
    label: BlockId,
    end: BlockId,
    /// The `else` block of an `if`, until the `else` is reached.
    other: Option<BlockId>,
    height: usize,
    params: Vec<Ty>,
    results: Vec<Ty>,
    /// The rest of the frame is unreachable (after a branch).
    dead: bool,
}

struct Fx<'m> {
    locals: Vec<Ty>,
    blocks: Vec<Block>,
    cur: BlockId,
    stack: Vec<Ty>,
    /// IR local for each (stack position, type).
    slots: Vec<[Option<Local>; 2]>,
    frames: Vec<Frame>,
    m: &'m Module,
}

impl Fx<'_> {
    fn new_local(&mut self, t: Ty) -> Local {
        self.locals.push(t);
        (self.locals.len() - 1) as Local
    }
    fn slot(&mut self, pos: usize, t: Ty) -> Local {
        if self.slots.len() <= pos {
            self.slots.resize(pos + 1, [None, None]);
        }
        let k = t as usize;
        if let Some(l) = self.slots[pos][k] {
            return l;
        }
        let l = self.new_local(t);
        self.slots[pos][k] = Some(l);
        l
    }
    fn new_block(&mut self) -> BlockId {
        self.blocks.push(Block { insts: Vec::new(), term: Term::Trap });
        (self.blocks.len() - 1) as BlockId
    }
    fn emit(&mut self, i: Inst) {
        self.blocks[self.cur as usize].insts.push(i);
    }
    fn end_with(&mut self, t: Term) {
        self.blocks[self.cur as usize].term = t;
    }
    /// Ends the current block with `t` and continues in an unreachable one.
    fn end_dead(&mut self, t: Term) {
        self.end_with(t);
        self.cur = self.new_block();
        let f = self.frames.last_mut().expect("a frame");
        self.stack.truncate(f.height);
        f.dead = true;
    }
    fn push(&mut self, t: Ty) -> Local {
        let pos = self.stack.len();
        self.stack.push(t);
        self.slot(pos, t)
    }
    /// Pops a value of type `want` (or of any type with `None`).
    fn pop(&mut self, r: &R, want: Option<Ty>) -> Result<(Local, Ty), Error> {
        let f = self.frames.last().expect("a frame");
        if self.stack.len() <= f.height {
            if f.dead {
                // Polymorphic stack in unreachable code.
                let t = want.unwrap_or(Ty::I32);
                return Ok((self.new_local(t), t));
            }
            return Err(r.err("operand stack underflow"));
        }
        let t = self.stack.pop().expect("checked");
        if want.is_some_and(|w| w != t) {
            return Err(r.err("operand type"));
        }
        let pos = self.stack.len();
        Ok((self.slot(pos, t), t))
    }
    fn pop_ty(&mut self, r: &R, t: Ty) -> Result<Local, Error> {
        Ok(self.pop(r, Some(t))?.0)
    }
    /// Copies the top `types.len()` values to positions `height..` and
    /// checks their types; returns whether any copy was needed.
    fn move_to(&mut self, r: &R, height: usize, types: &[Ty]) -> Result<(), Error> {
        let n = types.len();
        let mut vals = Vec::with_capacity(n);
        for t in types.iter().rev() {
            vals.push(self.pop(r, Some(*t))?.0);
        }
        vals.reverse();
        for (k, (v, t)) in vals.iter().zip(types).enumerate() {
            let dst = self.slot(height + k, *t);
            if dst != *v {
                self.emit(Inst::Copy { dst, src: *v });
            }
        }
        Ok(())
    }
    /// The arity types of a branch to frame `depth` (0 = innermost).
    fn label(&self, r: &R, depth: u32) -> Result<(BlockId, usize, Vec<Ty>), Error> {
        let i = self.frames.len().checked_sub(1 + depth as usize).ok_or(r.err("branch depth"))?;
        let f = &self.frames[i];
        let types = if f.kind == Kind::Loop { f.params.clone() } else { f.results.clone() };
        Ok((f.label, f.height, types))
    }
    /// Emits the moves for a branch to `depth` into a new block that jumps
    /// to the label; returns that block (the current block is unchanged).
    fn branch_block(&mut self, r: &R, depth: u32) -> Result<BlockId, Error> {
        let (label, height, types) = self.label(r, depth)?;
        let saved = (self.cur, self.stack.clone());
        let b = self.new_block();
        self.cur = b;
        self.move_to(r, height, &types)?;
        self.end_with(Term::Jump(label));
        self.cur = saved.0;
        self.stack = saved.1;
        Ok(b)
    }
}

fn block_type(r: &mut R, types: &[FnType]) -> Result<(Vec<Ty>, Vec<Ty>), Error> {
    let b = *r.b.get(r.at).ok_or(r.err("unexpected end"))?;
    match b {
        0x40 => {
            r.at += 1;
            Ok((vec![], vec![]))
        }
        0x7f | 0x7e | 0x7d | 0x7c | 0x7b | 0x70 | 0x6f => Ok((vec![], vec![r.ty()?])),
        _ => {
            let i = r.sleb(33)?;
            let t = usize::try_from(i).ok().and_then(|i| types.get(i)).ok_or(r.err("block type"))?;
            Ok((t.params.clone(), t.results.clone()))
        }
    }
}

fn function(
    r: &mut R,
    types: &[FnType],
    func_types: &[u32],
    ft: &FnType,
    sig: u32,
    end: usize,
    m: &Module,
) -> Result<Func, Error> {
    let mut locals = ft.params.clone();
    for _ in 0..r.count()? {
        let n = r.u32()?;
        let t = r.ty()?;
        if locals.len() + n as usize > MAX_LOCALS as usize {
            return Err(r.err("too many locals"));
        }
        locals.extend(core::iter::repeat_n(t, n as usize));
    }
    let mut fx = Fx { locals, blocks: Vec::new(), cur: 0, stack: Vec::new(), slots: Vec::new(), frames: Vec::new(), m };
    fx.cur = fx.new_block();
    let ret = fx.new_block();
    fx.frames.push(Frame {
        kind: Kind::Block,
        label: ret,
        end: ret,
        other: None,
        height: 0,
        params: vec![],
        results: ft.results.clone(),
        dead: false,
    });
    while !fx.frames.is_empty() {
        if r.at >= end {
            return Err(r.err("function body ends inside a block"));
        }
        op(&mut fx, r, types, func_types)?;
    }
    // The outermost frame's end block returns the result.
    fx.cur = ret;
    let result = ft.results.first().map(|t| fx.slot(0, *t));
    fx.end_with(Term::Return(result));
    Ok(Func { sig, locals: fx.locals, blocks: fx.blocks })
}

fn memarg(r: &mut R) -> Result<u32, Error> {
    let align = r.u32()?;
    if align >= 64 {
        return Err(r.err("multiple memories are not supported"));
    }
    r.u32()
}

fn op(fx: &mut Fx, r: &mut R, types: &[FnType], func_types: &[u32]) -> Result<(), Error> {
    use Ty::*;
    let code = r.byte()?;
    let bin = |fx: &mut Fx, r: &R, op: BinOp, t: Ty| -> Result<(), Error> {
        let b = fx.pop_ty(r, t)?;
        let a = fx.pop_ty(r, t)?;
        let dst = fx.push(if op.is_compare() { I32 } else { t });
        fx.emit(Inst::Bin { op, dst, a, b });
        Ok(())
    };
    let un = |fx: &mut Fx, r: &R, op: UnOp, s: Ty, d: Ty| -> Result<(), Error> {
        let src = fx.pop_ty(r, s)?;
        let dst = fx.push(d);
        fx.emit(Inst::Un { op, dst, src });
        Ok(())
    };
    let load = |fx: &mut Fx, r: &mut R, t: Ty, width: Width, signed: bool| -> Result<(), Error> {
        let offset = memarg(r)?;
        let addr = fx.pop_ty(r, I32)?;
        let dst = fx.push(t);
        fx.emit(Inst::Load { dst, addr, offset, width, signed });
        Ok(())
    };
    let store = |fx: &mut Fx, r: &mut R, t: Ty, width: Width| -> Result<(), Error> {
        let offset = memarg(r)?;
        let src = fx.pop_ty(r, t)?;
        let addr = fx.pop_ty(r, I32)?;
        fx.emit(Inst::Store { src, addr, offset, width });
        Ok(())
    };
    const BIN: [BinOp; 15] = [
        BinOp::Add,
        BinOp::Sub,
        BinOp::Mul,
        BinOp::DivS,
        BinOp::DivU,
        BinOp::RemS,
        BinOp::RemU,
        BinOp::And,
        BinOp::Or,
        BinOp::Xor,
        BinOp::Shl,
        BinOp::ShrS,
        BinOp::ShrU,
        BinOp::Rotl,
        BinOp::Rotr,
    ];
    const CMP: [BinOp; 10] = [
        BinOp::Eq,
        BinOp::Ne,
        BinOp::LtS,
        BinOp::LtU,
        BinOp::GtS,
        BinOp::GtU,
        BinOp::LeS,
        BinOp::LeU,
        BinOp::GeS,
        BinOp::GeU,
    ];
    match code {
        0x00 => fx.end_dead(Term::Trap),
        0x01 => {}
        0x02..=0x04 => {
            let (params, results) = block_type(r, types)?;
            let cond = if code == 0x04 { Some(fx.pop_ty(r, I32)?) } else { None };
            // Block parameters stay where they are.
            let height = fx.stack.len().checked_sub(params.len()).ok_or(r.err("block parameters"))?;
            for (k, t) in params.iter().enumerate() {
                if fx.stack.get(height + k) != Some(t) {
                    let dead = fx.frames.last().is_some_and(|f| f.dead);
                    if !dead {
                        return Err(r.err("block parameter types"));
                    }
                }
            }
            let end = fx.new_block();
            let (kind, label, other) = match code {
                0x02 => (Kind::Block, end, None),
                0x03 => {
                    let header = fx.new_block();
                    fx.end_with(Term::Jump(header));
                    fx.cur = header;
                    (Kind::Loop, header, None)
                }
                _ => {
                    let then = fx.new_block();
                    let other = fx.new_block();
                    fx.end_with(Term::Branch { cond: cond.expect("if"), then, other });
                    fx.cur = then;
                    (Kind::If, end, Some(other))
                }
            };
            fx.frames.push(Frame { kind, label, end, other, height, params, results, dead: false });
        }
        0x05 => {
            let f = fx.frames.last().ok_or(r.err("else outside if"))?;
            if f.kind != Kind::If {
                return Err(r.err("else outside if"));
            }
            let (height, results, end) = (f.height, f.results.clone(), f.end);
            fx.move_to(r, height, &results)?;
            fx.end_with(Term::Jump(end));
            let f = fx.frames.last_mut().expect("checked");
            let other = f.other.take().expect("if has an else block");
            f.kind = Kind::Else;
            f.dead = false;
            let params = f.params.clone();
            fx.cur = other;
            fx.stack.truncate(height);
            fx.stack.extend(params);
        }
        0x0b => {
            let f = fx.frames.last().ok_or(r.err("unbalanced end"))?;
            let (height, results, end, other, params) = (f.height, f.results.clone(), f.end, f.other, f.params.clone());
            fx.move_to(r, height, &results)?;
            if fx.stack.len() != height && !fx.frames.last().is_some_and(|f| f.dead) {
                return Err(r.err("values left on the stack"));
            }
            fx.end_with(Term::Jump(end));
            if let Some(other) = other {
                // `if` without `else`: the else path passes its parameters through.
                if params != results {
                    return Err(r.err("if without else must not change the stack"));
                }
                fx.blocks[other as usize].term = Term::Jump(end);
            }
            fx.frames.pop();
            fx.cur = end;
            fx.stack.truncate(height);
            fx.stack.extend(results);
        }
        0x0c => {
            let depth = r.u32()?;
            let (label, height, ts) = fx.label(r, depth)?;
            fx.move_to(r, height, &ts)?;
            fx.end_dead(Term::Jump(label));
        }
        0x0d => {
            let depth = r.u32()?;
            let cond = fx.pop_ty(r, I32)?;
            let taken = fx.branch_block(r, depth)?;
            let next = fx.new_block();
            fx.end_with(Term::Branch { cond, then: taken, other: next });
            fx.cur = next;
        }
        0x0e => {
            let n = r.count()?;
            let depths = (0..n).map(|_| r.u32()).collect::<Result<Vec<_>, _>>()?;
            let default = r.u32()?;
            let index = fx.pop_ty(r, I32)?;
            let targets = depths.iter().map(|d| fx.branch_block(r, *d)).collect::<Result<Vec<_>, _>>()?;
            let default = fx.branch_block(r, default)?;
            fx.end_dead(Term::Switch { index, targets, default });
        }
        0x0f => {
            let results = fx.frames[0].results.clone();
            let v = match results.first() {
                Some(t) => Some(fx.pop_ty(r, *t)?),
                None => None,
            };
            fx.end_dead(Term::Return(v));
        }
        0x10 | 0x11 => {
            let (t, func, index) = if code == 0x10 {
                let f = r.u32()?;
                (*func_types.get(f as usize).ok_or(r.err("function index"))?, Some(f), None)
            } else {
                let t = r.u32()?;
                if r.u32()? != 0 {
                    return Err(r.err("table index"));
                }
                (t, None, Some(fx.pop_ty(r, I32)?))
            };
            let ft = types.get(t as usize).ok_or(r.err("type index"))?.clone();
            if ft.results.len() > 1 {
                return Err(r.err("more than one result"));
            }
            let mut args = Vec::new();
            for p in ft.params.iter().rev() {
                args.push(fx.pop_ty(r, *p)?);
            }
            args.reverse();
            let ret = ft.results.first().map(|t| fx.push(*t));
            match (func, index) {
                (Some(func), _) => fx.emit(Inst::Call { func, args, ret }),
                (_, Some(index)) => fx.emit(Inst::CallIndirect { sig: t, index, args, ret }),
                _ => unreachable!(),
            }
        }
        0x1a => {
            fx.pop(r, None)?;
        }
        0x1b | 0x1c => {
            let want = if code == 0x1c {
                if r.count()? != 1 {
                    return Err(r.err("select type"));
                }
                Some(r.ty()?)
            } else {
                None
            };
            let cond = fx.pop_ty(r, I32)?;
            let (b, t) = fx.pop(r, want)?;
            let a = fx.pop_ty(r, t)?;
            let dst = fx.push(t);
            fx.emit(Inst::Select { dst, cond, a, b });
        }
        0x20..=0x22 => {
            let x = r.u32()?;
            let t = *fx.locals.get(x as usize).ok_or(r.err("local index"))?;
            match code {
                0x20 => {
                    let dst = fx.push(t);
                    fx.emit(Inst::Copy { dst, src: x });
                }
                0x21 => {
                    let src = fx.pop_ty(r, t)?;
                    fx.emit(Inst::Copy { dst: x, src });
                }
                _ => {
                    let src = fx.pop_ty(r, t)?;
                    fx.emit(Inst::Copy { dst: x, src });
                    let dst = fx.push(t);
                    if dst != src {
                        fx.emit(Inst::Copy { dst, src });
                    }
                }
            }
        }
        0x23 | 0x24 => {
            let g = r.u32()?;
            let t = fx.m.globals.get(g as usize).ok_or(r.err("global index"))?.ty;
            if code == 0x23 {
                let dst = fx.push(t);
                fx.emit(Inst::GlobalGet { dst, global: g });
            } else {
                let src = fx.pop_ty(r, t)?;
                fx.emit(Inst::GlobalSet { global: g, src });
            }
        }
        0x28 => load(fx, r, I32, Width::W32, false)?,
        0x29 => load(fx, r, I64, Width::W64, false)?,
        0x2c => load(fx, r, I32, Width::W8, true)?,
        0x2d => load(fx, r, I32, Width::W8, false)?,
        0x2e => load(fx, r, I32, Width::W16, true)?,
        0x2f => load(fx, r, I32, Width::W16, false)?,
        0x30 => load(fx, r, I64, Width::W8, true)?,
        0x31 => load(fx, r, I64, Width::W8, false)?,
        0x32 => load(fx, r, I64, Width::W16, true)?,
        0x33 => load(fx, r, I64, Width::W16, false)?,
        0x34 => load(fx, r, I64, Width::W32, true)?,
        0x35 => load(fx, r, I64, Width::W32, false)?,
        0x36 => store(fx, r, I32, Width::W32)?,
        0x37 => store(fx, r, I64, Width::W64)?,
        0x3a => store(fx, r, I32, Width::W8)?,
        0x3b => store(fx, r, I32, Width::W16)?,
        0x3c => store(fx, r, I64, Width::W8)?,
        0x3d => store(fx, r, I64, Width::W16)?,
        0x3e => store(fx, r, I64, Width::W32)?,
        0x3f | 0x40 => {
            if r.byte()? != 0 {
                return Err(r.err("memory index"));
            }
            if code == 0x3f {
                let dst = fx.push(I32);
                fx.emit(Inst::MemSize { dst });
            } else {
                let delta = fx.pop_ty(r, I32)?;
                let dst = fx.push(I32);
                fx.emit(Inst::MemGrow { dst, delta });
            }
        }
        0x41 => {
            let v = r.sleb(32)? as u32 as u64;
            let dst = fx.push(I32);
            fx.emit(Inst::Const { dst, value: v });
        }
        0x42 => {
            let v = r.sleb(64)? as u64;
            let dst = fx.push(I64);
            fx.emit(Inst::Const { dst, value: v });
        }
        0x45 => un(fx, r, UnOp::Eqz, I32, I32)?,
        0x46..=0x4f => bin(fx, r, CMP[(code - 0x46) as usize], I32)?,
        0x50 => un(fx, r, UnOp::Eqz, I64, I32)?,
        0x51..=0x5a => bin(fx, r, CMP[(code - 0x51) as usize], I64)?,
        0x67 => un(fx, r, UnOp::Clz, I32, I32)?,
        0x68 => un(fx, r, UnOp::Ctz, I32, I32)?,
        0x69 => un(fx, r, UnOp::Popcnt, I32, I32)?,
        0x6a..=0x78 => bin(fx, r, BIN[(code - 0x6a) as usize], I32)?,
        0x79 => un(fx, r, UnOp::Clz, I64, I64)?,
        0x7a => un(fx, r, UnOp::Ctz, I64, I64)?,
        0x7b => un(fx, r, UnOp::Popcnt, I64, I64)?,
        0x7c..=0x8a => bin(fx, r, BIN[(code - 0x7c) as usize], I64)?,
        0xa7 => un(fx, r, UnOp::Wrap, I64, I32)?,
        0xac => un(fx, r, UnOp::ExtendS, I32, I64)?,
        0xad => un(fx, r, UnOp::ExtendU, I32, I64)?,
        0xc0 => un(fx, r, UnOp::Extend8, I32, I32)?,
        0xc1 => un(fx, r, UnOp::Extend16, I32, I32)?,
        0xc2 => un(fx, r, UnOp::Extend8, I64, I64)?,
        0xc3 => un(fx, r, UnOp::Extend16, I64, I64)?,
        0xc4 => un(fx, r, UnOp::Extend32, I64, I64)?,
        0xfc => match r.u32()? {
            10 => {
                if r.byte()? != 0 || r.byte()? != 0 {
                    return Err(r.err("memory index"));
                }
                let len = fx.pop_ty(r, I32)?;
                let src = fx.pop_ty(r, I32)?;
                let dst = fx.pop_ty(r, I32)?;
                fx.emit(Inst::MemCopy { dst, src, len });
            }
            11 => {
                if r.byte()? != 0 {
                    return Err(r.err("memory index"));
                }
                let len = fx.pop_ty(r, I32)?;
                let value = fx.pop_ty(r, I32)?;
                let dst = fx.pop_ty(r, I32)?;
                fx.emit(Inst::MemFill { dst, value, len });
            }
            _ => return Err(r.err("unsupported instruction (0xfc prefix)")),
        },
        0x2a | 0x2b | 0x38 | 0x39 | 0x43 | 0x44 | 0x5b..=0x66 | 0x8b..=0xa6 | 0xa8..=0xab | 0xae..=0xbf => {
            return Err(r.err("floating point is not supported"));
        }
        _ => return Err(r.err("unsupported instruction")),
    }
    Ok(())
}
