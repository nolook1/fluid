// SPDX-License-Identifier: MPL-2.0
//! IR objects: what the backend writes for each codegen unit, and what
//! the IR linker reads back.
//!
//! An object holds functions whose calls refer to function *symbols* by
//! index into `fn_syms`, data symbols, and relocations: places in code
//! (a `const` instruction) or data (4 bytes) that must receive the memory
//! address of a data symbol or the table index of a function. Format:
//! magic `\0fio`, version, then an encoded IR module holding the
//! signatures and function bodies, then the names and relocations.

use cellir::{Func, Module, Sig};

pub const MAGIC: &[u8; 4] = b"\0fio";
pub const VERSION: u8 = 2;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// The memory address of a data symbol, plus the addend.
    Addr,
    /// The table index of a function (the addend must be 0).
    Func,
}

#[derive(Clone, Debug)]
pub struct CodeReloc {
    pub func: u32,
    pub block: u32,
    pub inst: u32,
    pub kind: Kind,
    pub target: String,
    pub addend: i64,
}

#[derive(Clone, Debug)]
pub struct DataReloc {
    pub offset: u32,
    pub kind: Kind,
    pub target: String,
    pub addend: i64,
}

#[derive(Clone, Debug)]
pub struct DataSym {
    pub name: String,
    pub align: u32,
    pub bytes: Vec<u8>,
    pub relocs: Vec<DataReloc>,
    /// `#[link_section]`, if any (empty for none).
    pub section: String,
}

#[derive(Clone, Debug)]
pub struct FuncSym {
    pub name: String,
    /// Exported from the cell when it is linked (`#[no_mangle]` and
    /// similar).
    pub exported: bool,
    pub func: Func,
    /// Why the body could not be lowered (empty if it was): the function
    /// then traps when called, and the linker warns if it is reachable.
    pub unsupported: String,
}

#[derive(Clone, Debug, Default)]
pub struct Object {
    pub sigs: Vec<Sig>,
    pub funcs: Vec<FuncSym>,
    /// Call targets: `Inst::Call { func }` indexes this list.
    pub fn_syms: Vec<String>,
    /// Signatures of `fn_syms`, for symbols that end up as imports.
    pub fn_sym_sigs: Vec<u32>,
    pub code_relocs: Vec<CodeReloc>,
    pub data: Vec<DataSym>,
}

struct W(Vec<u8>);

impl W {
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
    fn i(&mut self, v: i64) {
        self.u(((v << 1) ^ (v >> 63)) as u64)
    }
    fn s(&mut self, v: &str) {
        self.bytes(v.as_bytes())
    }
    fn bytes(&mut self, v: &[u8]) {
        self.u(v.len() as u64);
        self.0.extend_from_slice(v);
    }
}

struct Rd<'a>(&'a [u8], usize);

impl Rd<'_> {
    fn u(&mut self) -> Result<u64, String> {
        let mut v = 0u64;
        let mut shift = 0;
        loop {
            let b = *self.0.get(self.1).ok_or("truncated object")?;
            self.1 += 1;
            v |= ((b & 0x7f) as u64) << shift;
            if b & 0x80 == 0 {
                return Ok(v);
            }
            shift += 7;
            if shift > 63 {
                return Err("bad integer".into());
            }
        }
    }
    fn i(&mut self) -> Result<i64, String> {
        let v = self.u()?;
        Ok(((v >> 1) as i64) ^ -((v & 1) as i64))
    }
    fn bytes(&mut self) -> Result<Vec<u8>, String> {
        let n = self.u()? as usize;
        let v = self.0.get(self.1..self.1 + n).ok_or("truncated object")?.to_vec();
        self.1 += n;
        Ok(v)
    }
    fn s(&mut self) -> Result<String, String> {
        String::from_utf8(self.bytes()?).map_err(|_| "bad name".into())
    }
    fn kind(&mut self) -> Result<Kind, String> {
        match self.u()? {
            0 => Ok(Kind::Addr),
            1 => Ok(Kind::Func),
            _ => Err("bad relocation kind".into()),
        }
    }
}

impl Object {
    pub fn write(&self) -> Vec<u8> {
        let module = Module {
            sigs: self.sigs.clone(),
            funcs: self.funcs.iter().map(|f| f.func.clone()).collect(),
            ..Default::default()
        };
        let mut w = W(MAGIC.to_vec());
        w.0.push(VERSION);
        w.bytes(&cellir::encode(&module));
        w.u(self.funcs.len() as u64);
        for f in &self.funcs {
            w.s(&f.name);
            w.u(f.exported as u64);
            w.s(&f.unsupported);
        }
        w.u(self.fn_syms.len() as u64);
        for (s, sig) in self.fn_syms.iter().zip(&self.fn_sym_sigs) {
            w.s(s);
            w.u(*sig as u64);
        }
        w.u(self.code_relocs.len() as u64);
        for r in &self.code_relocs {
            w.u(r.func as u64);
            w.u(r.block as u64);
            w.u(r.inst as u64);
            w.u(r.kind as u64);
            w.s(&r.target);
            w.i(r.addend);
        }
        w.u(self.data.len() as u64);
        for d in &self.data {
            w.s(&d.name);
            w.s(&d.section);
            w.u(d.align as u64);
            w.bytes(&d.bytes);
            w.u(d.relocs.len() as u64);
            for r in &d.relocs {
                w.u(r.offset as u64);
                w.u(r.kind as u64);
                w.s(&r.target);
                w.i(r.addend);
            }
        }
        w.0
    }

    pub fn read(b: &[u8]) -> Result<Object, String> {
        if b.len() < 5 || &b[..4] != MAGIC || b[4] != VERSION {
            return Err("not an IR object".into());
        }
        let mut r = Rd(b, 5);
        let module = cellir::decode(&r.bytes()?).map_err(|e| format!("object module: {e:?}"))?;
        let mut o = Object { sigs: module.sigs, ..Default::default() };
        let n = r.u()? as usize;
        if n != module.funcs.len() {
            return Err("function count".into());
        }
        for func in module.funcs {
            let name = r.s()?;
            let exported = r.u()? != 0;
            let unsupported = r.s()?;
            o.funcs.push(FuncSym { name, exported, func, unsupported });
        }
        for _ in 0..r.u()? {
            o.fn_syms.push(r.s()?);
            o.fn_sym_sigs.push(r.u()? as u32);
        }
        for _ in 0..r.u()? {
            let (func, block, inst) = (r.u()? as u32, r.u()? as u32, r.u()? as u32);
            let kind = r.kind()?;
            let target = r.s()?;
            let addend = r.i()?;
            o.code_relocs.push(CodeReloc { func, block, inst, kind, target, addend });
        }
        for _ in 0..r.u()? {
            let name = r.s()?;
            let section = r.s()?;
            let align = r.u()? as u32;
            let bytes = r.bytes()?;
            let mut relocs = Vec::new();
            for _ in 0..r.u()? {
                let offset = r.u()? as u32;
                let kind = r.kind()?;
                let target = r.s()?;
                let addend = r.i()?;
                relocs.push(DataReloc { offset, kind, target, addend });
            }
            o.data.push(DataSym { name, align, bytes, relocs, section });
        }
        Ok(o)
    }
}
