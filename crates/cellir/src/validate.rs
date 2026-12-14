// SPDX-License-Identifier: MPL-2.0
//! The validator. A module that passes cannot go wrong in the type sense:
//! every local has one type, every instruction gets operands of the types
//! it needs, every index (local, block, function, signature, global,
//! table) is in range. What it cannot rule out statically, out-of-bounds
//! memory, empty table entries, division by zero, recursion depth, is
//! checked when it runs and traps.

use crate::*;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    /// What was wrong, where: function (in the function index space,
    /// or `u32::MAX` for module-level checks), block, instruction.
    At { func: u32, block: u32, inst: u32, what: &'static str },
}

fn module_err(what: &'static str) -> Error {
    Error::At { func: u32::MAX, block: 0, inst: 0, what }
}

pub fn validate(m: &Module) -> Result<(), Error> {
    for s in &m.sigs {
        if s.params.len() > MAX_PARAMS as usize {
            return Err(module_err("too many parameters"));
        }
    }
    for i in &m.imports {
        if i.sig as usize >= m.sigs.len() {
            return Err(module_err("import signature"));
        }
    }
    if m.mem_min > m.mem_max || m.mem_max > MAX_PAGES {
        return Err(module_err("memory limits"));
    }
    for g in &m.globals {
        if g.init & !g.ty.mask() != 0 {
            return Err(module_err("global initialiser does not fit"));
        }
    }
    let mem_len = m.mem_min as u64 * PAGE;
    for d in &m.data {
        if d.offset as u64 + d.bytes.len() as u64 > mem_len {
            return Err(module_err("data segment outside memory"));
        }
    }
    let nfuncs = (m.imports.len() + m.funcs.len()) as u64;
    if nfuncs > MAX_ITEMS as u64 || m.table.len() > MAX_ITEMS as usize {
        return Err(module_err("too many items"));
    }
    for t in m.table.iter().flatten() {
        if *t as u64 >= nfuncs {
            return Err(module_err("table entry"));
        }
    }
    for e in &m.exports {
        if e.func as u64 >= nfuncs {
            return Err(module_err("export"));
        }
    }
    for (i, f) in m.funcs.iter().enumerate() {
        func(m, (m.imports.len() + i) as u32, f)?;
    }
    Ok(())
}

struct Cx<'a> {
    m: &'a Module,
    f: &'a Func,
    id: u32,
    block: u32,
    inst: u32,
}

impl Cx<'_> {
    fn err(&self, what: &'static str) -> Error {
        Error::At { func: self.id, block: self.block, inst: self.inst, what }
    }
    fn local(&self, l: Local) -> Result<Ty, Error> {
        self.f.locals.get(l as usize).copied().ok_or(self.err("local out of range"))
    }
    fn is(&self, l: Local, ty: Ty) -> Result<(), Error> {
        if self.local(l)? == ty { Ok(()) } else { Err(self.err("operand type")) }
    }
    fn target(&self, b: BlockId) -> Result<(), Error> {
        if (b as usize) < self.f.blocks.len() { Ok(()) } else { Err(self.err("block out of range")) }
    }
    fn call(&self, sig: &Sig, args: &[Local], ret: Option<Local>) -> Result<(), Error> {
        if args.len() != sig.params.len() {
            return Err(self.err("argument count"));
        }
        for (a, p) in args.iter().zip(&sig.params) {
            self.is(*a, *p)?;
        }
        match (ret, sig.result) {
            (None, None) => Ok(()),
            (Some(r), Some(t)) => self.is(r, t),
            _ => Err(self.err("result does not match the signature")),
        }
    }
}

fn func(m: &Module, id: u32, f: &Func) -> Result<(), Error> {
    let mut cx = Cx { m, f, id, block: 0, inst: 0 };
    let sig = m.sigs.get(f.sig as usize).ok_or(cx.err("function signature"))?;
    if f.locals.len() > MAX_LOCALS as usize || f.blocks.len() > MAX_BLOCKS as usize {
        return Err(cx.err("too many locals or blocks"));
    }
    if f.blocks.is_empty() {
        return Err(cx.err("no blocks"));
    }
    if f.locals.len() < sig.params.len() || f.locals[..sig.params.len()] != sig.params[..] {
        return Err(cx.err("parameters do not match the signature"));
    }
    for (b, block) in f.blocks.iter().enumerate() {
        cx.block = b as u32;
        for (i, inst) in block.insts.iter().enumerate() {
            cx.inst = i as u32;
            instruction(&cx, inst)?;
        }
        cx.inst = block.insts.len() as u32;
        match &block.term {
            Term::Jump(t) => cx.target(*t)?,
            Term::Branch { cond, then, other } => {
                cx.is(*cond, Ty::I32)?;
                cx.target(*then)?;
                cx.target(*other)?;
            }
            Term::Switch { index, targets, default } => {
                cx.is(*index, Ty::I32)?;
                if targets.len() > MAX_BLOCKS as usize {
                    return Err(cx.err("switch too large"));
                }
                for t in targets {
                    cx.target(*t)?;
                }
                cx.target(*default)?;
            }
            Term::Return(r) => match (r, sig.result) {
                (None, None) => {}
                (Some(r), Some(t)) => cx.is(*r, t)?,
                _ => return Err(cx.err("return does not match the signature")),
            },
            Term::Trap => {}
        }
    }
    Ok(())
}

fn instruction(cx: &Cx, inst: &Inst) -> Result<(), Error> {
    use Ty::*;
    match inst {
        Inst::Const { dst, value } => {
            if value & !cx.local(*dst)?.mask() != 0 {
                return Err(cx.err("constant does not fit"));
            }
        }
        Inst::Copy { dst, src } => {
            if cx.local(*dst)? != cx.local(*src)? {
                return Err(cx.err("operand type"));
            }
        }
        Inst::Un { op, dst, src } => {
            let s = cx.local(*src)?;
            let d = cx.local(*dst)?;
            let ok = match op {
                UnOp::Eqz => d == I32,
                UnOp::Clz | UnOp::Ctz | UnOp::Popcnt | UnOp::Extend8 | UnOp::Extend16 => d == s,
                UnOp::Extend32 => s == I64 && d == I64,
                UnOp::Wrap => s == I64 && d == I32,
                UnOp::ExtendS | UnOp::ExtendU => s == I32 && d == I64,
            };
            if !ok {
                return Err(cx.err("operand type"));
            }
        }
        Inst::Bin { op, dst, a, b } => {
            let t = cx.local(*a)?;
            cx.is(*b, t)?;
            cx.is(*dst, if op.is_compare() { I32 } else { t })?;
        }
        Inst::Select { dst, cond, a, b } => {
            cx.is(*cond, I32)?;
            let t = cx.local(*dst)?;
            cx.is(*a, t)?;
            cx.is(*b, t)?;
        }
        Inst::Load { dst, addr, width, signed, .. } => {
            cx.is(*addr, I32)?;
            let t = cx.local(*dst)?;
            if width.bytes() > t.bytes() || (*signed && width.bytes() == t.bytes()) {
                return Err(cx.err("load width"));
            }
        }
        Inst::Store { src, addr, width, .. } => {
            cx.is(*addr, I32)?;
            if width.bytes() > cx.local(*src)?.bytes() {
                return Err(cx.err("store width"));
            }
        }
        Inst::GlobalGet { dst, global } => {
            let g = cx.m.globals.get(*global as usize).ok_or(cx.err("global out of range"))?;
            cx.is(*dst, g.ty)?;
        }
        Inst::GlobalSet { global, src } => {
            let g = cx.m.globals.get(*global as usize).ok_or(cx.err("global out of range"))?;
            if !g.mutable {
                return Err(cx.err("global is immutable"));
            }
            cx.is(*src, g.ty)?;
        }
        Inst::MemSize { dst } => cx.is(*dst, I32)?,
        Inst::MemGrow { dst, delta } => {
            cx.is(*dst, I32)?;
            cx.is(*delta, I32)?;
        }
        Inst::MemCopy { dst, src: value, len } | Inst::MemFill { dst, value, len } => {
            cx.is(*dst, I32)?;
            cx.is(*value, I32)?;
            cx.is(*len, I32)?;
        }
        Inst::Call { func, args, ret } => {
            let sig = cx.m.sig_of(*func).ok_or(cx.err("function out of range"))?;
            cx.call(sig, args, *ret)?;
        }
        Inst::CallIndirect { sig, index, args, ret } => {
            cx.is(*index, I32)?;
            let s = cx.m.sigs.get(*sig as usize).ok_or(cx.err("signature out of range"))?;
            cx.call(s, args, *ret)?;
        }
    }
    Ok(())
}
