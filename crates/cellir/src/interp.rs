// SPDX-License-Identifier: MPL-2.0
//! The reference interpreter: the executable form of spec/ir.md. It is
//! written for clarity, not speed; the compiler must agree with it on
//! every result, every trap and every byte of memory.

use alloc::vec;
use alloc::vec::Vec;

use crate::*;

/// What an import does is up to the embedder. `mem` is the instance's
/// memory, so a host call can read and write buffers the cell passes.
pub trait Host {
    fn call(&mut self, import: u32, name: &[u8], args: &[u64], mem: &mut [u8]) -> Result<Option<u64>, Trap>;
}

/// A host with no imports: any import call traps.
pub struct NoHost;

impl Host for NoHost {
    fn call(&mut self, import: u32, _: &[u8], _: &[u64], _: &mut [u8]) -> Result<Option<u64>, Trap> {
        Err(Trap::Host(import))
    }
}

pub struct Instance<'m> {
    pub module: &'m Module,
    pub mem: Vec<u8>,
    pub globals: Vec<u64>,
}

struct Frame {
    func: usize,
    block: usize,
    pc: usize,
    base: usize,
    ret: Option<Local>,
}

impl<'m> Instance<'m> {
    /// Validates the module, then sets up memory (zeroed, then the data
    /// segments) and globals.
    pub fn new(module: &'m Module) -> Result<Self, validate::Error> {
        validate(module)?;
        let mut mem = vec![0; (module.mem_min as u64 * PAGE) as usize];
        for d in &module.data {
            mem[d.offset as usize..][..d.bytes.len()].copy_from_slice(&d.bytes);
        }
        let globals = module.globals.iter().map(|g| g.init).collect();
        Ok(Self { module, mem, globals })
    }

    /// Calls function `func` (function index space) with `args`, running
    /// at most `fuel` steps (instructions and terminators); `fuel` is
    /// decreased by the steps taken.
    pub fn invoke(
        &mut self,
        func: FuncId,
        args: &[u64],
        host: &mut dyn Host,
        fuel: &mut u64,
    ) -> Result<Option<u64>, Trap> {
        let m = self.module;
        let sig = m.sig_of(func).ok_or(Trap::BadIndirect)?;
        if args.len() != sig.params.len() || args.iter().zip(&sig.params).any(|(a, t)| a & !t.mask() != 0) {
            return Err(Trap::SigMismatch);
        }
        let nimports = m.imports.len();
        if (func as usize) < nimports {
            return host.call(func, &m.imports[func as usize].name, args, &mut self.mem);
        }
        let mut locals: Vec<u64> = Vec::new();
        let mut frames: Vec<Frame> = Vec::new();
        push(m, &mut frames, &mut locals, func as usize - nimports, args, None)?;
        loop {
            let fr = frames.last_mut().expect("a frame is running");
            let f = &m.funcs[fr.func];
            let block = &f.blocks[fr.block];
            let base = fr.base;
            *fuel = fuel.checked_sub(1).ok_or(Trap::Fuel)?;
            if let Some(inst) = block.insts.get(fr.pc) {
                fr.pc += 1;
                let l = &mut locals[base..base + f.locals.len()];
                let ty = |x: Local| f.locals[x as usize];
                match inst {
                    Inst::Const { dst, value } => l[*dst as usize] = *value,
                    Inst::Copy { dst, src } => l[*dst as usize] = l[*src as usize],
                    Inst::Un { op, dst, src } => l[*dst as usize] = unary(*op, ty(*src), l[*src as usize]),
                    Inst::Bin { op, dst, a, b } => {
                        l[*dst as usize] = binary(*op, ty(*a), l[*a as usize], l[*b as usize])?
                    }
                    Inst::Select { dst, cond, a, b } => {
                        l[*dst as usize] = if l[*cond as usize] != 0 { l[*a as usize] } else { l[*b as usize] }
                    }
                    Inst::Load { dst, addr, offset, width, signed } => {
                        let n = width.bytes();
                        let at = effective(l[*addr as usize], *offset, n, self.mem.len() as u64)?;
                        let mut raw = [0u8; 8];
                        raw[..n as usize].copy_from_slice(&self.mem[at..at + n as usize]);
                        let v = u64::from_le_bytes(raw);
                        let v = if *signed { sign_extend(v, n * 8) } else { v };
                        l[*dst as usize] = v & ty(*dst).mask();
                    }
                    Inst::Store { src, addr, offset, width } => {
                        let n = width.bytes() as usize;
                        let at = effective(l[*addr as usize], *offset, n as u32, self.mem.len() as u64)?;
                        self.mem[at..at + n].copy_from_slice(&l[*src as usize].to_le_bytes()[..n]);
                    }
                    Inst::GlobalGet { dst, global } => l[*dst as usize] = self.globals[*global as usize],
                    Inst::GlobalSet { global, src } => self.globals[*global as usize] = l[*src as usize],
                    Inst::MemSize { dst } => l[*dst as usize] = self.mem.len() as u64 / PAGE,
                    Inst::MemGrow { dst, delta } => {
                        let old = self.mem.len() as u64 / PAGE;
                        let new = old + l[*delta as usize];
                        l[*dst as usize] = if new > m.mem_max as u64 {
                            u32::MAX as u64
                        } else {
                            self.mem.resize((new * PAGE) as usize, 0);
                            old
                        };
                    }
                    Inst::MemCopy { dst, src, len } => {
                        let n = l[*len as usize];
                        let size = self.mem.len() as u64;
                        let d = range(l[*dst as usize], n, size)?;
                        let s = range(l[*src as usize], n, size)?;
                        self.mem.copy_within(s..s + n as usize, d);
                    }
                    Inst::MemFill { dst, value, len } => {
                        let n = l[*len as usize];
                        let d = range(l[*dst as usize], n, self.mem.len() as u64)?;
                        self.mem[d..d + n as usize].fill(l[*value as usize] as u8);
                    }
                    Inst::Call { func, args, ret } => {
                        let vals: Vec<u64> = args.iter().map(|a| l[*a as usize]).collect();
                        self.call(*func, &vals, *ret, host, &mut frames, &mut locals)?;
                    }
                    Inst::CallIndirect { sig, index, args, ret } => {
                        let entry =
                            m.table.get(l[*index as usize] as usize).copied().flatten().ok_or(Trap::BadIndirect)?;
                        if m.sig_of(entry) != m.sigs.get(*sig as usize) {
                            return Err(Trap::SigMismatch);
                        }
                        let vals: Vec<u64> = args.iter().map(|a| l[*a as usize]).collect();
                        self.call(entry, &vals, *ret, host, &mut frames, &mut locals)?;
                    }
                }
                continue;
            }
            let l = &locals[base..base + f.locals.len()];
            let next = match &block.term {
                Term::Jump(b) => *b,
                Term::Branch { cond, then, other } => {
                    if l[*cond as usize] != 0 {
                        *then
                    } else {
                        *other
                    }
                }
                Term::Switch { index, targets, default } => {
                    *targets.get(l[*index as usize] as usize).unwrap_or(default)
                }
                Term::Trap => return Err(Trap::Unreachable),
                Term::Return(r) => {
                    let v = r.map(|r| l[r as usize]);
                    let done = frames.pop().expect("a frame is running");
                    locals.truncate(done.base);
                    match frames.last() {
                        None => return Ok(v),
                        Some(caller) => {
                            if let (Some(dst), Some(v)) = (done.ret, v) {
                                locals[caller.base + dst as usize] = v;
                            }
                        }
                    }
                    continue;
                }
            };
            fr.block = next as usize;
            fr.pc = 0;
        }
    }

    fn call(
        &mut self,
        func: FuncId,
        args: &[u64],
        ret: Option<Local>,
        host: &mut dyn Host,
        frames: &mut Vec<Frame>,
        locals: &mut Vec<u64>,
    ) -> Result<(), Trap> {
        let m = self.module;
        let nimports = m.imports.len();
        if (func as usize) < nimports {
            let v = host.call(func, &m.imports[func as usize].name, args, &mut self.mem)?;
            let base = frames.last().expect("a frame is running").base;
            if let (Some(dst), Some(v)) = (ret, v) {
                let t = m.sig_of(func).and_then(|s| s.result).unwrap_or(Ty::I64);
                locals[base + dst as usize] = v & t.mask();
            }
            Ok(())
        } else {
            push(m, frames, locals, func as usize - nimports, args, ret)
        }
    }
}

fn push(
    m: &Module,
    frames: &mut Vec<Frame>,
    locals: &mut Vec<u64>,
    func: usize,
    args: &[u64],
    ret: Option<Local>,
) -> Result<(), Trap> {
    if frames.len() >= MAX_DEPTH {
        return Err(Trap::StackExhausted);
    }
    let base = locals.len();
    locals.resize(base + m.funcs[func].locals.len(), 0);
    locals[base..base + args.len()].copy_from_slice(args);
    frames.push(Frame { func, block: 0, pc: 0, base, ret });
    Ok(())
}

fn range(addr: u64, len: u64, size: u64) -> Result<usize, Trap> {
    let start = addr & 0xffff_ffff;
    if start + (len & 0xffff_ffff) > size { Err(Trap::OutOfBounds) } else { Ok(start as usize) }
}

pub fn sign_extend(v: u64, bits: u32) -> u64 {
    if bits >= 64 { v } else { (((v << (64 - bits)) as i64) >> (64 - bits)) as u64 }
}

/// Result of a unary operation on a value of type `ty` (the source type).
pub fn unary(op: UnOp, ty: Ty, v: u64) -> u64 {
    let bits = ty.bytes() * 8;
    let r = match op {
        UnOp::Eqz => return (v == 0) as u64,
        UnOp::Clz => (v.leading_zeros() - (64 - bits)) as u64,
        UnOp::Ctz => (v.trailing_zeros().min(bits)) as u64,
        UnOp::Popcnt => v.count_ones() as u64,
        UnOp::Wrap => return v & 0xffff_ffff,
        UnOp::ExtendS => return sign_extend(v, 32),
        UnOp::ExtendU => return v,
        UnOp::Extend8 => sign_extend(v, 8),
        UnOp::Extend16 => sign_extend(v, 16),
        UnOp::Extend32 => sign_extend(v, 32),
    };
    r & ty.mask()
}

/// Result of a binary operation on two values of type `ty`.
pub fn binary(op: BinOp, ty: Ty, a: u64, b: u64) -> Result<u64, Trap> {
    let bits = ty.bytes() * 8;
    let mask = ty.mask();
    let sa = sign_extend(a, bits) as i64;
    let sb = sign_extend(b, bits) as i64;
    let sh = (b as u32) & (bits - 1);
    let r = match op {
        BinOp::Add => a.wrapping_add(b),
        BinOp::Sub => a.wrapping_sub(b),
        BinOp::Mul => a.wrapping_mul(b),
        BinOp::DivS => {
            if b == 0 {
                return Err(Trap::DivByZero);
            }
            if sb == -1 && sa == sign_extend(1 << (bits - 1), bits) as i64 {
                return Err(Trap::Overflow);
            }
            (sa / sb) as u64
        }
        BinOp::DivU => a.checked_div(b).ok_or(Trap::DivByZero)?,
        BinOp::RemS => {
            if b == 0 {
                return Err(Trap::DivByZero);
            }
            sa.wrapping_rem(sb) as u64
        }
        BinOp::RemU => a.checked_rem(b).ok_or(Trap::DivByZero)?,
        BinOp::And => a & b,
        BinOp::Or => a | b,
        BinOp::Xor => a ^ b,
        BinOp::Shl => a << sh,
        BinOp::ShrS => (sa >> sh) as u64,
        BinOp::ShrU => a >> sh,
        BinOp::Rotl => match ty {
            Ty::I32 => (a as u32).rotate_left(sh) as u64,
            Ty::I64 => a.rotate_left(sh),
        },
        BinOp::Rotr => match ty {
            Ty::I32 => (a as u32).rotate_right(sh) as u64,
            Ty::I64 => a.rotate_right(sh),
        },
        BinOp::Eq => return Ok((a == b) as u64),
        BinOp::Ne => return Ok((a != b) as u64),
        BinOp::LtS => return Ok((sa < sb) as u64),
        BinOp::LtU => return Ok((a < b) as u64),
        BinOp::GtS => return Ok((sa > sb) as u64),
        BinOp::GtU => return Ok((a > b) as u64),
        BinOp::LeS => return Ok((sa <= sb) as u64),
        BinOp::LeU => return Ok((a <= b) as u64),
        BinOp::GeS => return Ok((sa >= sb) as u64),
        BinOp::GeU => return Ok((a >= b) as u64),
    };
    Ok(r & mask)
}
