// SPDX-License-Identifier: MPL-2.0
//! Decoder for the binary format. It never panics and never allocates
//! more than the input can describe: every count is checked against the
//! bytes left before anything is reserved. Decoding checks the format
//! only; [`crate::validate`] checks the meaning.

use alloc::vec::Vec;

use crate::encode::{BIN_OPS, MAGIC, UN_OPS, VERSION, WIDTHS};
use crate::*;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Error {
    /// Byte offset where decoding stopped.
    pub at: usize,
    pub what: &'static str,
}

struct In<'a> {
    b: &'a [u8],
    at: usize,
}

impl In<'_> {
    fn err(&self, what: &'static str) -> Error {
        Error { at: self.at, what }
    }
    fn byte(&mut self) -> Result<u8, Error> {
        let v = *self.b.get(self.at).ok_or(self.err("unexpected end"))?;
        self.at += 1;
        Ok(v)
    }
    fn u64(&mut self) -> Result<u64, Error> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let b = self.byte()?;
            let bits = (b & 0x7f) as u64;
            if shift == 63 && bits > 1 {
                return Err(self.err("integer too large"));
            }
            v |= bits << shift;
            if b & 0x80 == 0 {
                return Ok(v);
            }
        }
        Err(self.err("integer too long"))
    }
    fn u32(&mut self) -> Result<u32, Error> {
        u32::try_from(self.u64()?).map_err(|_| self.err("integer too large"))
    }
    /// A count of items each at least `min` bytes long.
    fn count(&mut self, min: usize) -> Result<usize, Error> {
        let n = self.u32()? as usize;
        if n.saturating_mul(min) > self.b.len() - self.at {
            return Err(self.err("count larger than the input"));
        }
        Ok(n)
    }
    fn bytes(&mut self) -> Result<Vec<u8>, Error> {
        let n = self.count(1)?;
        let v = self.b[self.at..self.at + n].to_vec();
        self.at += n;
        Ok(v)
    }
    fn ty(&mut self) -> Result<Ty, Error> {
        match self.byte()? {
            0 => Ok(Ty::I32),
            1 => Ok(Ty::I64),
            _ => Err(self.err("bad type")),
        }
    }
    fn opt(&mut self) -> Result<Option<u32>, Error> {
        match self.byte()? {
            0 => Ok(None),
            1 => Ok(Some(self.u32()?)),
            _ => Err(self.err("bad option")),
        }
    }
    fn list(&mut self) -> Result<Vec<u32>, Error> {
        let n = self.count(1)?;
        (0..n).map(|_| self.u32()).collect()
    }
}

pub fn decode(bytes: &[u8]) -> Result<Module, Error> {
    let mut i = In { b: bytes, at: 0 };
    if bytes.len() < 5 || &bytes[..4] != MAGIC {
        return Err(i.err("not a cell IR module"));
    }
    i.at = 4;
    if i.byte()? != VERSION {
        return Err(i.err("unsupported version"));
    }
    let mut m = Module::default();
    for _ in 0..i.count(2)? {
        let n = i.count(1)?;
        let params = (0..n).map(|_| i.ty()).collect::<Result<_, _>>()?;
        let result = match i.byte()? {
            0 => None,
            1 => Some(Ty::I32),
            2 => Some(Ty::I64),
            _ => return Err(i.err("bad result type")),
        };
        m.sigs.push(Sig { params, result });
    }
    for _ in 0..i.count(2)? {
        let name = i.bytes()?;
        let sig = i.u32()?;
        m.imports.push(Import { name, sig });
    }
    for _ in 0..i.count(3)? {
        let ty = i.ty()?;
        let mutable = match i.byte()? {
            0 => false,
            1 => true,
            _ => return Err(i.err("bad mutability")),
        };
        let init = i.u64()?;
        m.globals.push(Global { ty, mutable, init });
    }
    m.mem_min = i.u32()?;
    m.mem_max = i.u32()?;
    for _ in 0..i.count(2)? {
        let offset = i.u32()?;
        let bytes = i.bytes()?;
        m.data.push(Data { offset, bytes });
    }
    for _ in 0..i.count(1)? {
        let v = i.u32()?;
        m.table.push(v.checked_sub(1));
    }
    for _ in 0..i.count(2)? {
        let name = i.bytes()?;
        let func = i.u32()?;
        m.exports.push(Export { name, func });
    }
    for _ in 0..i.count(3)? {
        let sig = i.u32()?;
        let n = i.count(1)?;
        let locals = (0..n).map(|_| i.ty()).collect::<Result<_, _>>()?;
        let mut blocks = Vec::new();
        for _ in 0..i.count(2)? {
            let mut insts = Vec::new();
            for _ in 0..i.count(2)? {
                insts.push(inst(&mut i)?);
            }
            let term = term(&mut i)?;
            blocks.push(Block { insts, term });
        }
        m.funcs.push(Func { sig, locals, blocks });
    }
    for _ in 0..i.count(2)? {
        let name = i.bytes()?;
        let bytes = i.bytes()?;
        m.custom.push(Custom { name, bytes });
    }
    if i.at != bytes.len() {
        return Err(i.err("trailing bytes"));
    }
    Ok(m)
}

fn inst(i: &mut In) -> Result<Inst, Error> {
    Ok(match i.byte()? {
        0 => Inst::Const { dst: i.u32()?, value: i.u64()? },
        1 => Inst::Copy { dst: i.u32()?, src: i.u32()? },
        2 => {
            let op = *UN_OPS.get(i.byte()? as usize).ok_or(i.err("bad unary op"))?;
            Inst::Un { op, dst: i.u32()?, src: i.u32()? }
        }
        3 => {
            let op = *BIN_OPS.get(i.byte()? as usize).ok_or(i.err("bad binary op"))?;
            Inst::Bin { op, dst: i.u32()?, a: i.u32()?, b: i.u32()? }
        }
        4 => Inst::Select { dst: i.u32()?, cond: i.u32()?, a: i.u32()?, b: i.u32()? },
        5 => {
            let (dst, addr, offset) = (i.u32()?, i.u32()?, i.u32()?);
            let w = i.byte()?;
            let width = *WIDTHS.get((w & 0xf) as usize).ok_or(i.err("bad width"))?;
            if w >> 4 > 1 {
                return Err(i.err("bad width"));
            }
            Inst::Load { dst, addr, offset, width, signed: w >> 4 == 1 }
        }
        6 => {
            let (src, addr, offset) = (i.u32()?, i.u32()?, i.u32()?);
            let width = *WIDTHS.get(i.byte()? as usize).ok_or(i.err("bad width"))?;
            Inst::Store { src, addr, offset, width }
        }
        7 => Inst::GlobalGet { dst: i.u32()?, global: i.u32()? },
        8 => Inst::GlobalSet { global: i.u32()?, src: i.u32()? },
        9 => Inst::MemSize { dst: i.u32()? },
        10 => Inst::MemGrow { dst: i.u32()?, delta: i.u32()? },
        11 => Inst::MemCopy { dst: i.u32()?, src: i.u32()?, len: i.u32()? },
        12 => Inst::MemFill { dst: i.u32()?, value: i.u32()?, len: i.u32()? },
        13 => Inst::Call { func: i.u32()?, args: i.list()?, ret: i.opt()? },
        14 => Inst::CallIndirect { sig: i.u32()?, index: i.u32()?, args: i.list()?, ret: i.opt()? },
        _ => return Err(i.err("bad instruction")),
    })
}

fn term(i: &mut In) -> Result<Term, Error> {
    Ok(match i.byte()? {
        0 => Term::Jump(i.u32()?),
        1 => Term::Branch { cond: i.u32()?, then: i.u32()?, other: i.u32()? },
        2 => Term::Switch { index: i.u32()?, targets: i.list()?, default: i.u32()? },
        3 => Term::Return(i.opt()?),
        4 => Term::Trap,
        _ => return Err(i.err("bad terminator")),
    })
}
