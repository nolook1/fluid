// SPDX-License-Identifier: MPL-2.0
//! The binary format (spec/ir.md §6): magic, version, then each section
//! as a count followed by its items. Integers are unsigned LEB128.

use alloc::vec::Vec;

use crate::*;

pub const MAGIC: &[u8; 4] = b"\0fir";
pub const VERSION: u8 = 1;

pub const UN_OPS: [UnOp; 10] = [
    UnOp::Eqz,
    UnOp::Clz,
    UnOp::Ctz,
    UnOp::Popcnt,
    UnOp::Wrap,
    UnOp::ExtendS,
    UnOp::ExtendU,
    UnOp::Extend8,
    UnOp::Extend16,
    UnOp::Extend32,
];

pub const BIN_OPS: [BinOp; 25] = [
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

pub const WIDTHS: [Width; 4] = [Width::W8, Width::W16, Width::W32, Width::W64];

struct Out(Vec<u8>);

impl Out {
    fn u(&mut self, mut v: u64) {
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                self.0.push(b);
                return;
            }
            self.0.push(b | 0x80);
        }
    }
    fn n(&mut self, v: usize) {
        self.u(v as u64)
    }
    fn b(&mut self, v: u8) {
        self.0.push(v)
    }
    fn bytes(&mut self, v: &[u8]) {
        self.n(v.len());
        self.0.extend_from_slice(v);
    }
    fn ty(&mut self, t: Ty) {
        self.b(t as u8)
    }
    fn opt(&mut self, v: Option<u32>) {
        match v {
            None => self.b(0),
            Some(v) => {
                self.b(1);
                self.u(v as u64)
            }
        }
    }
    fn locals(&mut self, v: &[Local]) {
        self.n(v.len());
        for l in v {
            self.u(*l as u64);
        }
    }
}

pub fn encode(m: &Module) -> Vec<u8> {
    let mut o = Out(Vec::new());
    o.0.extend_from_slice(MAGIC);
    o.b(VERSION);
    o.n(m.sigs.len());
    for s in &m.sigs {
        o.n(s.params.len());
        for p in &s.params {
            o.ty(*p);
        }
        o.b(match s.result {
            None => 0,
            Some(t) => t as u8 + 1,
        });
    }
    o.n(m.imports.len());
    for i in &m.imports {
        o.bytes(&i.name);
        o.u(i.sig as u64);
    }
    o.n(m.globals.len());
    for g in &m.globals {
        o.ty(g.ty);
        o.b(g.mutable as u8);
        o.u(g.init);
    }
    o.u(m.mem_min as u64);
    o.u(m.mem_max as u64);
    o.n(m.data.len());
    for d in &m.data {
        o.u(d.offset as u64);
        o.bytes(&d.bytes);
    }
    o.n(m.table.len());
    for t in &m.table {
        o.u(t.map_or(0, |f| f as u64 + 1));
    }
    o.n(m.exports.len());
    for e in &m.exports {
        o.bytes(&e.name);
        o.u(e.func as u64);
    }
    o.n(m.funcs.len());
    for f in &m.funcs {
        o.u(f.sig as u64);
        o.n(f.locals.len());
        for t in &f.locals {
            o.ty(*t);
        }
        o.n(f.blocks.len());
        for b in &f.blocks {
            o.n(b.insts.len());
            for i in &b.insts {
                inst(&mut o, i);
            }
            term(&mut o, &b.term);
        }
    }
    o.n(m.custom.len());
    for c in &m.custom {
        o.bytes(&c.name);
        o.bytes(&c.bytes);
    }
    o.0
}

fn inst(o: &mut Out, i: &Inst) {
    let l = |o: &mut Out, v: &[u32]| {
        for x in v {
            o.u(*x as u64)
        }
    };
    match i {
        Inst::Const { dst, value } => {
            o.b(0);
            o.u(*dst as u64);
            o.u(*value);
        }
        Inst::Copy { dst, src } => {
            o.b(1);
            l(o, &[*dst, *src]);
        }
        Inst::Un { op, dst, src } => {
            o.b(2);
            o.b(UN_OPS.iter().position(|x| x == op).unwrap_or(0) as u8);
            l(o, &[*dst, *src]);
        }
        Inst::Bin { op, dst, a, b } => {
            o.b(3);
            o.b(*op as u8);
            l(o, &[*dst, *a, *b]);
        }
        Inst::Select { dst, cond, a, b } => {
            o.b(4);
            l(o, &[*dst, *cond, *a, *b]);
        }
        Inst::Load { dst, addr, offset, width, signed } => {
            o.b(5);
            l(o, &[*dst, *addr, *offset]);
            o.b(*width as u8 | (*signed as u8) << 4);
        }
        Inst::Store { src, addr, offset, width } => {
            o.b(6);
            l(o, &[*src, *addr, *offset]);
            o.b(*width as u8);
        }
        Inst::GlobalGet { dst, global } => {
            o.b(7);
            l(o, &[*dst, *global]);
        }
        Inst::GlobalSet { global, src } => {
            o.b(8);
            l(o, &[*global, *src]);
        }
        Inst::MemSize { dst } => {
            o.b(9);
            l(o, &[*dst]);
        }
        Inst::MemGrow { dst, delta } => {
            o.b(10);
            l(o, &[*dst, *delta]);
        }
        Inst::MemCopy { dst, src, len } => {
            o.b(11);
            l(o, &[*dst, *src, *len]);
        }
        Inst::MemFill { dst, value, len } => {
            o.b(12);
            l(o, &[*dst, *value, *len]);
        }
        Inst::Call { func, args, ret } => {
            o.b(13);
            o.u(*func as u64);
            o.locals(args);
            o.opt(*ret);
        }
        Inst::CallIndirect { sig, index, args, ret } => {
            o.b(14);
            l(o, &[*sig, *index]);
            o.locals(args);
            o.opt(*ret);
        }
    }
}

fn term(o: &mut Out, t: &Term) {
    match t {
        Term::Jump(b) => {
            o.b(0);
            o.u(*b as u64);
        }
        Term::Branch { cond, then, other } => {
            o.b(1);
            o.u(*cond as u64);
            o.u(*then as u64);
            o.u(*other as u64);
        }
        Term::Switch { index, targets, default } => {
            o.b(2);
            o.u(*index as u64);
            o.locals(targets);
            o.u(*default as u64);
        }
        Term::Return(r) => {
            o.b(3);
            o.opt(*r);
        }
        Term::Trap => o.b(4),
    }
}
