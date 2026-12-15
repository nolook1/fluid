// SPDX-License-Identifier: MPL-2.0
//! The cell IR (spec/ir.md).
//!
//! A module is a set of functions over typed locals, one bounds-checked
//! linear memory, globals, a table for indirect calls, imports (the only
//! way out of the module) and exports. Function bodies are basic blocks
//! of three-address instructions ending in a terminator.
//!
//! Safety does not depend on where the module came from: [`validate`]
//! checks every type and index, and every memory access and indirect call
//! is checked when it runs. A valid module can trap, but cannot touch
//! anything outside its own memory, globals and locals except through its
//! imports.
//!
//! [`interp`] is the reference interpreter. The compiler (Phase 4) is
//! tested against it.
#![no_std]

extern crate alloc;

use alloc::vec::Vec;

pub mod bounds;
pub mod decode;
pub mod encode;
pub mod interp;
pub mod opt;
pub mod regalloc;
pub mod sha256;
pub mod validate;
pub mod x64;

pub use decode::decode;
pub use encode::encode;
pub use validate::validate;

/// Size of a memory page, as in WebAssembly, so the two map one to one.
pub const PAGE: u64 = 0x1_0000;
/// Largest memory: 65536 pages = 4 GiB, so every address is a u32.
pub const MAX_PAGES: u32 = 0x1_0000;
/// Limits that keep a module's size and the interpreter's state bounded.
pub const MAX_LOCALS: u32 = 0x1_0000;
pub const MAX_BLOCKS: u32 = 0x1_0000;
pub const MAX_PARAMS: u32 = 32;
pub const MAX_ITEMS: u32 = 0x10_0000;
/// Call depth at which a call traps with [`Trap::StackExhausted`].
pub const MAX_DEPTH: usize = 1024;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Ty {
    I32,
    I64,
}

impl Ty {
    pub const fn bytes(self) -> u32 {
        match self {
            Ty::I32 => 4,
            Ty::I64 => 8,
        }
    }
    pub const fn mask(self) -> u64 {
        match self {
            Ty::I32 => u32::MAX as u64,
            Ty::I64 => u64::MAX,
        }
    }
}

/// Index of a local in the current function. Parameters are the first
/// locals.
pub type Local = u32;
/// Index of a block in the current function; block 0 is the entry.
pub type BlockId = u32;
/// Index in the function index space: imports first, then functions.
pub type FuncId = u32;

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct Sig {
    pub params: Vec<Ty>,
    pub result: Option<Ty>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Width {
    W8,
    W16,
    W32,
    W64,
}

impl Width {
    pub const fn bytes(self) -> u32 {
        match self {
            Width::W8 => 1,
            Width::W16 => 2,
            Width::W32 => 4,
            Width::W64 => 8,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum UnOp {
    /// `x == 0`, result i32.
    Eqz,
    Clz,
    Ctz,
    Popcnt,
    /// i64 to i32, keeping the low bits.
    Wrap,
    /// i32 to i64, sign-extending.
    ExtendS,
    /// i32 to i64, zero-extending.
    ExtendU,
    /// Sign-extend the low 8, 16 or 32 bits in place (32 is i64 only).
    Extend8,
    Extend16,
    Extend32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    DivS,
    DivU,
    RemS,
    RemU,
    And,
    Or,
    Xor,
    Shl,
    ShrS,
    ShrU,
    Rotl,
    Rotr,
    // Comparisons: result i32, 0 or 1.
    Eq,
    Ne,
    LtS,
    LtU,
    GtS,
    GtU,
    LeS,
    LeU,
    GeS,
    GeU,
}

impl BinOp {
    pub const fn is_compare(self) -> bool {
        (self as u8) >= (BinOp::Eq as u8)
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Inst {
    Const {
        dst: Local,
        value: u64,
    },
    Copy {
        dst: Local,
        src: Local,
    },
    Un {
        op: UnOp,
        dst: Local,
        src: Local,
    },
    Bin {
        op: BinOp,
        dst: Local,
        a: Local,
        b: Local,
    },
    /// `dst = cond != 0 ? a : b`.
    Select {
        dst: Local,
        cond: Local,
        a: Local,
        b: Local,
    },
    /// Load `width` bytes at `addr + offset`; extend to `dst`'s type.
    Load {
        dst: Local,
        addr: Local,
        offset: u32,
        width: Width,
        signed: bool,
    },
    /// Store the low `width` bytes of `src` at `addr + offset`.
    Store {
        src: Local,
        addr: Local,
        offset: u32,
        width: Width,
    },
    GlobalGet {
        dst: Local,
        global: u32,
    },
    GlobalSet {
        global: u32,
        src: Local,
    },
    /// Current memory size in pages.
    MemSize {
        dst: Local,
    },
    /// Grow by `delta` pages; old size in pages, or `u32::MAX` if it cannot.
    MemGrow {
        dst: Local,
        delta: Local,
    },
    /// Copy `len` bytes (overlap allowed); traps if either range is out of bounds.
    MemCopy {
        dst: Local,
        src: Local,
        len: Local,
    },
    MemFill {
        dst: Local,
        value: Local,
        len: Local,
    },
    Call {
        func: FuncId,
        args: Vec<Local>,
        ret: Option<Local>,
    },
    /// Call `table[index]`, which must have signature `sig`.
    CallIndirect {
        sig: u32,
        index: Local,
        args: Vec<Local>,
        ret: Option<Local>,
    },
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Term {
    Jump(BlockId),
    Branch {
        cond: Local,
        then: BlockId,
        other: BlockId,
    },
    /// `targets[index]`, or `default` when `index` is out of range.
    Switch {
        index: Local,
        targets: Vec<BlockId>,
        default: BlockId,
    },
    Return(Option<Local>),
    Trap,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Block {
    pub insts: Vec<Inst>,
    pub term: Term,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Func {
    pub sig: u32,
    /// Types of every local, parameters first.
    pub locals: Vec<Ty>,
    pub blocks: Vec<Block>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Import {
    /// Interface and operation, such as `block.read`; the host decides
    /// what a name means.
    pub name: Vec<u8>,
    pub sig: u32,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Global {
    pub ty: Ty,
    pub mutable: bool,
    pub init: u64,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Data {
    pub offset: u32,
    pub bytes: Vec<u8>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Export {
    pub name: Vec<u8>,
    pub func: FuncId,
}

/// Named bytes the IR does not interpret, such as the cell's manifest
/// (`fluid.manifest`). They cannot affect what the code does.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Custom {
    pub name: Vec<u8>,
    pub bytes: Vec<u8>,
}

#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Module {
    pub sigs: Vec<Sig>,
    pub imports: Vec<Import>,
    pub funcs: Vec<Func>,
    pub globals: Vec<Global>,
    /// Initial and maximum memory, in pages.
    pub mem_min: u32,
    pub mem_max: u32,
    pub data: Vec<Data>,
    /// Function indices for indirect calls; `None` traps when called.
    pub table: Vec<Option<FuncId>>,
    pub exports: Vec<Export>,
    pub custom: Vec<Custom>,
}

impl Module {
    /// Signature of a function in the function index space.
    pub fn sig_of(&self, f: FuncId) -> Option<&Sig> {
        let f = f as usize;
        let s = if f < self.imports.len() { self.imports[f].sig } else { self.funcs.get(f - self.imports.len())?.sig };
        self.sigs.get(s as usize)
    }

    pub fn export(&self, name: &[u8]) -> Option<FuncId> {
        self.exports.iter().find(|e| e.name == name).map(|e| e.func)
    }

    pub fn custom(&self, name: &[u8]) -> Option<&[u8]> {
        self.custom.iter().find(|c| c.name == name).map(|c| c.bytes.as_slice())
    }
}

/// Why execution stopped. In a cell, every trap is a crash: the
/// supervisor handles it like any other fault (kernel undo).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Trap {
    Unreachable,
    OutOfBounds,
    DivByZero,
    Overflow,
    /// Table index out of range or an empty entry.
    BadIndirect,
    /// The table entry has a different signature.
    SigMismatch,
    StackExhausted,
    /// The interpreter ran out of its step budget.
    Fuel,
    /// An import failed; the code is the host's.
    Host(u32),
}

/// Effective address of an access, or `OutOfBounds`. Computed in u64, so
/// `addr + offset + width` cannot wrap.
#[inline]
pub fn effective(addr: u64, offset: u32, width: u32, mem_len: u64) -> Result<usize, Trap> {
    let start = (addr & 0xffff_ffff) + offset as u64;
    if start + width as u64 > mem_len { Err(Trap::OutOfBounds) } else { Ok(start as usize) }
}
