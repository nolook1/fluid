// SPDX-License-Identifier: MPL-2.0
//! The IR optimiser (Phase 9): module in, module out.
//!
//! Passes: inlining (bottom-up over the call graph, by size, by single
//! call site, and by a usage profile's hot list), then per function
//! constant folding with the interpreter's own arithmetic, copy
//! propagation, folding of single-use temporaries into the local they are
//! copied to, removal of redundant global writes, dead-code removal, and
//! control-flow clean-up (constant branches, jump threading, block
//! merging, unreachable blocks); finally functions nothing reaches any
//! more are dropped.
//!
//! **Not trusted.** The supervisor validates the optimiser's output like
//! any IR (spec/ir.md §4), so a bug here can make a cell compute the
//! wrong thing, but cannot let it reach outside its memory. Its
//! correctness is checked by differential tests (the optimised module
//! against the original, in the interpreter), not by translation
//! validation. One difference is allowed, as for the compiler: an inlined
//! call no longer counts towards the call depth of 1024, so a deep
//! recursion may trap later (or not at all) than in the original.
//!
//! Everything here is deterministic: a module and a [`Profile`] always
//! give the same output, which the bug-report tuple relies on.

use alloc::vec;
use alloc::vec::Vec;

use crate::interp;
use crate::regalloc::{Set, succs, term_use};
use crate::x64::{inst_def, inst_uses};
use crate::*;

/// An optimisation profile: what the optimiser may do. Versioned and
/// hashed into the bug-report tuple; [`Profile::NONE`] is the unprofiled,
/// unoptimised build, which is always available.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Profile {
    /// Format version of this structure (bumped when a field is added).
    pub version: u32,
    /// Run the optimiser at all.
    pub enabled: bool,
    /// Inline callees of at most this many instructions.
    pub inline_small: u32,
    /// Inline a callee that has exactly one call site (and is neither
    /// exported nor in the table) up to this many instructions.
    pub inline_single: u32,
    /// Stop inlining into a function once it has this many instructions.
    pub max_size: u32,
    /// From a usage profile: functions worth inlining up to
    /// `inline_hot` instructions, by index in the function index space.
    pub hot: Vec<FuncId>,
    pub inline_hot: u32,
}

impl Profile {
    pub const VERSION: u32 = 1;
    /// The unoptimised build.
    pub const NONE: Profile = Profile {
        version: Profile::VERSION,
        enabled: false,
        inline_small: 0,
        inline_single: 0,
        max_size: 0,
        hot: Vec::new(),
        inline_hot: 0,
    };
    /// The default profile, with no usage data.
    pub const DEFAULT: Profile = Profile {
        version: Profile::VERSION,
        enabled: true,
        inline_small: 40,
        inline_single: 400,
        max_size: 4000,
        hot: Vec::new(),
        inline_hot: 0,
    };

    /// A canonical byte form (little-endian words), for hashing and for
    /// carrying a profile in a bug report.
    pub fn encode(&self) -> Vec<u8> {
        let mut v = Vec::new();
        for w in [
            self.version,
            self.enabled as u32,
            self.inline_small,
            self.inline_single,
            self.max_size,
            self.inline_hot,
            self.hot.len() as u32,
        ] {
            v.extend_from_slice(&w.to_le_bytes());
        }
        for h in &self.hot {
            v.extend_from_slice(&h.to_le_bytes());
        }
        v
    }

    pub fn decode(b: &[u8]) -> Option<Profile> {
        let word = |i: usize| -> Option<u32> { Some(u32::from_le_bytes(b.get(i * 4..i * 4 + 4)?.try_into().ok()?)) };
        let n = word(6)? as usize;
        if b.len() != 4 * (7 + n) || word(0)? != Profile::VERSION {
            return None;
        }
        Some(Profile {
            version: word(0)?,
            enabled: word(1)? != 0,
            inline_small: word(2)?,
            inline_single: word(3)?,
            max_size: word(4)?,
            inline_hot: word(5)?,
            hot: (0..n).map(|i| word(7 + i)).collect::<Option<Vec<_>>>()?,
        })
    }
}

/// What one run did, for reports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub inlined: u32,
    pub insts_before: u32,
    pub insts_after: u32,
    pub funcs_removed: u32,
}

fn size(f: &Func) -> u32 {
    f.blocks.iter().map(|b| b.insts.len() as u32 + 1).sum()
}

/// Optimises a valid module. The result is valid too (the caller should
/// still validate it: this code is not trusted).
pub fn optimise(mut m: Module, p: &Profile) -> (Module, Stats) {
    let mut st = Stats { insts_before: m.funcs.iter().map(size).sum(), ..Stats::default() };
    if p.enabled {
        st.inlined = inline(&mut m, p);
        for i in 0..m.funcs.len() {
            let nparams = m.sigs[m.funcs[i].sig as usize].params.len();
            simplify(&mut m.funcs[i], nparams);
        }
        st.funcs_removed = remove_unreachable_funcs(&mut m);
    }
    st.insts_after = m.funcs.iter().map(size).sum();
    (m, st)
}

// --- inlining ----------------------------------------------------------

fn calls_of(f: &Func) -> impl Iterator<Item = FuncId> + '_ {
    f.blocks.iter().flat_map(|b| b.insts.iter()).filter_map(|i| match i {
        Inst::Call { func, .. } => Some(*func),
        _ => None,
    })
}

/// Functions in bottom-up order: callees before callers (cycles broken
/// by the depth-first search, deterministically).
fn bottom_up(m: &Module) -> Vec<usize> {
    let nimp = m.imports.len();
    let n = m.funcs.len();
    let mut state = vec![0u8; n]; // 0 new, 1 on the stack, 2 done
    let mut order = Vec::with_capacity(n);
    for root in 0..n {
        if state[root] != 0 {
            continue;
        }
        // Iterative DFS: (function, its callees, next callee index).
        let mut stack: Vec<(usize, Vec<usize>, usize)> = Vec::new();
        state[root] = 1;
        let cs = calls_of(&m.funcs[root]).filter(|&c| c as usize >= nimp).map(|c| c as usize - nimp).collect();
        stack.push((root, cs, 0));
        while let Some((f, cs, i)) = stack.last_mut() {
            if *i < cs.len() {
                let c = cs[*i];
                *i += 1;
                if state[c] == 0 {
                    state[c] = 1;
                    let ccs =
                        calls_of(&m.funcs[c]).filter(|&x| x as usize >= nimp).map(|x| x as usize - nimp).collect();
                    stack.push((c, ccs, 0));
                }
            } else {
                state[*f] = 2;
                order.push(*f);
                stack.pop();
            }
        }
    }
    order
}

/// Inlines calls by the profile's rules; returns how many.
fn inline(m: &mut Module, p: &Profile) -> u32 {
    let nimp = m.imports.len();
    let n = m.funcs.len();
    let mut sites = vec![0u32; n];
    for f in &m.funcs {
        for c in calls_of(f) {
            if c as usize >= nimp {
                sites[c as usize - nimp] += 1;
            }
        }
    }
    let mut pinned = vec![false; n];
    for e in &m.exports {
        if e.func as usize >= nimp {
            pinned[e.func as usize - nimp] = true;
        }
    }
    for f in m.table.iter().flatten() {
        if *f as usize >= nimp {
            pinned[*f as usize - nimp] = true;
        }
    }
    let self_recursive: Vec<bool> = (0..n).map(|i| calls_of(&m.funcs[i]).any(|c| c as usize == i + nimp)).collect();
    let mut count = 0;
    for caller in bottom_up(m) {
        let mut b = 0;
        // Blocks that came from an inlined body are not scanned again:
        // their calls were already considered when the callee was
        // optimised.
        let mut skip_from = usize::MAX;
        let mut skip_to = usize::MAX;
        while b < m.funcs[caller].blocks.len() {
            if (skip_from..skip_to).contains(&b) {
                b = skip_to;
                continue;
            }
            let mut found = None;
            for (i, inst) in m.funcs[caller].blocks[b].insts.iter().enumerate() {
                let Inst::Call { func, .. } = inst else { continue };
                let Some(c) = (*func as usize).checked_sub(nimp) else { continue };
                if c == caller || self_recursive[c] {
                    continue;
                }
                let cs = size(&m.funcs[c]);
                let ok = cs <= p.inline_small
                    || (sites[c] == 1 && !pinned[c] && cs <= p.inline_single)
                    || (p.hot.contains(func) && cs <= p.inline_hot);
                if ok && size(&m.funcs[caller]) + cs <= p.max_size {
                    found = Some((i, c));
                    break;
                }
            }
            match found {
                Some((i, c)) => {
                    let callee = m.funcs[c].clone();
                    let nparams = m.sigs[callee.sig as usize].params.len();
                    let (from, to) = inline_at(&mut m.funcs[caller], b, i, &callee, nparams);
                    skip_from = from;
                    skip_to = to;
                    count += 1;
                    // Continue in the same block (now ending in the jump
                    // into the inlined body); then the continuation block.
                    b = to;
                }
                None => b += 1,
            }
        }
    }
    count
}

/// Inlines the call at `blocks[b].insts[i]`; returns the range of blocks
/// that hold the callee's body. The continuation (the rest of block `b`)
/// is the block right after that range.
fn inline_at(f: &mut Func, b: usize, i: usize, callee: &Func, nparams: usize) -> (usize, usize) {
    let off = f.locals.len() as Local;
    f.locals.extend_from_slice(&callee.locals);
    let boff = f.blocks.len() as BlockId;
    let cont = boff + callee.blocks.len() as BlockId;
    let mut rest = f.blocks[b].insts.split_off(i);
    let call = rest.remove(0);
    let Inst::Call { args, ret, .. } = call else { unreachable!("inline_at on a call") };
    let term = core::mem::replace(&mut f.blocks[b].term, Term::Jump(boff));
    // Arguments into the callee's parameters; the callee's locals that
    // some path reads before writing start at zero, as on a real call.
    for (p, a) in args.iter().enumerate() {
        f.blocks[b].insts.push(Inst::Copy { dst: off + p as Local, src: *a });
    }
    for l in x64::read_before_write(callee, nparams) {
        f.blocks[b].insts.push(Inst::Const { dst: off + l, value: 0 });
    }
    for cb in &callee.blocks {
        let mut nb = cb.clone();
        for inst in &mut nb.insts {
            map_locals(inst, |l| *l += off);
        }
        nb.term = match &cb.term {
            Term::Jump(t) => Term::Jump(t + boff),
            Term::Branch { cond, then, other } => {
                Term::Branch { cond: cond + off, then: then + boff, other: other + boff }
            }
            Term::Switch { index, targets, default } => Term::Switch {
                index: index + off,
                targets: targets.iter().map(|t| t + boff).collect(),
                default: default + boff,
            },
            Term::Return(v) => {
                if let (Some(r), Some(v)) = (ret, v) {
                    nb.insts.push(Inst::Copy { dst: r, src: v + off });
                }
                Term::Jump(cont)
            }
            Term::Trap => Term::Trap,
        };
        f.blocks.push(nb);
    }
    f.blocks.push(Block { insts: rest, term });
    (boff as usize, cont as usize)
}

/// Applies `g` to every local an instruction names.
fn map_locals(i: &mut Inst, mut g: impl FnMut(&mut Local)) {
    match i {
        Inst::Const { dst, .. } | Inst::GlobalGet { dst, .. } | Inst::MemSize { dst } => g(dst),
        Inst::Copy { dst, src } | Inst::Un { dst, src, .. } => {
            g(dst);
            g(src)
        }
        Inst::Bin { dst, a, b, .. } => {
            g(dst);
            g(a);
            g(b)
        }
        Inst::Select { dst, cond, a, b } => {
            g(dst);
            g(cond);
            g(a);
            g(b)
        }
        Inst::Load { dst, addr, .. } => {
            g(dst);
            g(addr)
        }
        Inst::Store { src, addr, .. } => {
            g(src);
            g(addr)
        }
        Inst::GlobalSet { src, .. } => g(src),
        Inst::MemGrow { dst, delta } => {
            g(dst);
            g(delta)
        }
        Inst::MemCopy { dst, src, len } => {
            g(dst);
            g(src);
            g(len)
        }
        Inst::MemFill { dst, value, len } => {
            g(dst);
            g(value);
            g(len)
        }
        Inst::Call { args, ret, .. } => {
            args.iter_mut().for_each(&mut g);
            if let Some(r) = ret {
                g(r)
            }
        }
        Inst::CallIndirect { index, args, ret, .. } => {
            g(index);
            args.iter_mut().for_each(&mut g);
            if let Some(r) = ret {
                g(r)
            }
        }
    }
}

/// Applies `g` to every local an instruction reads (not its result).
fn map_uses(i: &mut Inst, mut g: impl FnMut(&mut Local)) {
    match i {
        Inst::Const { .. } | Inst::GlobalGet { .. } | Inst::MemSize { .. } => {}
        Inst::Copy { src, .. } | Inst::Un { src, .. } | Inst::GlobalSet { src, .. } => g(src),
        Inst::Bin { a, b, .. } => {
            g(a);
            g(b)
        }
        Inst::Select { cond, a, b, .. } => {
            g(cond);
            g(a);
            g(b)
        }
        Inst::Load { addr, .. } => g(addr),
        Inst::Store { src, addr, .. } => {
            g(src);
            g(addr)
        }
        Inst::MemGrow { delta, .. } => g(delta),
        Inst::MemCopy { dst, src, len } => {
            g(dst);
            g(src);
            g(len)
        }
        Inst::MemFill { dst, value, len } => {
            g(dst);
            g(value);
            g(len)
        }
        Inst::Call { args, .. } => args.iter_mut().for_each(&mut g),
        Inst::CallIndirect { index, args, .. } => {
            g(index);
            args.iter_mut().for_each(&mut g)
        }
    }
}

fn set_def(i: &mut Inst, to: Local) {
    match i {
        Inst::Const { dst, .. }
        | Inst::Copy { dst, .. }
        | Inst::Un { dst, .. }
        | Inst::Bin { dst, .. }
        | Inst::Select { dst, .. }
        | Inst::Load { dst, .. }
        | Inst::GlobalGet { dst, .. }
        | Inst::MemSize { dst }
        | Inst::MemGrow { dst, .. } => *dst = to,
        Inst::Call { ret: Some(r), .. } | Inst::CallIndirect { ret: Some(r), .. } => *r = to,
        _ => {}
    }
}

/// An instruction whose only effect is its result: no trap, no memory,
/// no global write, no call.
fn pure(i: &Inst) -> bool {
    match i {
        Inst::Const { .. }
        | Inst::Copy { .. }
        | Inst::Un { .. }
        | Inst::Select { .. }
        | Inst::GlobalGet { .. }
        | Inst::MemSize { .. } => true,
        Inst::Bin { op, .. } => !matches!(op, BinOp::DivS | BinOp::DivU | BinOp::RemS | BinOp::RemU),
        _ => false,
    }
}

// --- per-function simplification --------------------------------------

/// Runs the scalar passes and the control-flow clean-up to a fixed point
/// (at most a few rounds).
pub fn simplify(f: &mut Func, nparams: usize) {
    for round in 0..4 {
        if round == 1 {
            // Constants are known after the first round.
            small_copies(f, nparams);
        }
        let before = (size(f), f.blocks.len());
        fold(f, nparams);
        coalesce(f);
        dead_code(f);
        cfg(f);
        if (size(f), f.blocks.len()) == before {
            break;
        }
    }
}

/// Locals with exactly one definition, a constant, that are not
/// parameters and not read before that definition on any path: their
/// value is that constant at every use.
fn single_constants(f: &Func, nparams: usize) -> Vec<Option<u64>> {
    let n = f.locals.len();
    let mut defs = vec![0u32; n];
    let mut val = vec![None; n];
    for b in &f.blocks {
        for i in &b.insts {
            if let Some(d) = inst_def(i) {
                defs[d as usize] += 1;
                val[d as usize] = match i {
                    Inst::Const { value, .. } => Some(*value),
                    _ => None,
                };
            }
        }
    }
    let early = x64::read_before_write(f, nparams);
    (0..n).map(|l| if l >= nparams && defs[l] == 1 && !early.contains(&(l as Local)) { val[l] } else { None }).collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fact {
    None,
    Const(u64),
    /// A copy of a local, valid while that local's generation is unchanged.
    Copy(Local, u32),
}

/// Block-local constant folding and copy propagation, using global
/// single-definition constants too.
fn fold(f: &mut Func, nparams: usize) {
    let n = f.locals.len();
    let gconst = single_constants(f, nparams);
    let types = f.locals.clone();
    let mut fact = vec![Fact::None; n];
    let mut gen_ = vec![0u32; n];
    let mut touched: Vec<Local> = Vec::new();
    for blk in &mut f.blocks {
        for l in touched.drain(..) {
            fact[l as usize] = Fact::None;
        }
        for inst in &mut blk.insts {
            // Rewrite reads of copies to their sources.
            map_uses(inst, |u| {
                if let Fact::Copy(s, g) = fact[*u as usize]
                    && gen_[s as usize] == g
                {
                    *u = s;
                }
            });
            let k = |l: Local| match fact[l as usize] {
                Fact::Const(v) => Some(v),
                _ => gconst[l as usize],
            };
            let replace = match *inst {
                Inst::Un { op, dst, src } => {
                    k(src).map(|v| Inst::Const { dst, value: interp::unary(op, types[src as usize], v) })
                }
                Inst::Bin { op, dst, a, b } => {
                    let t = types[a as usize];
                    match (k(a), k(b)) {
                        (Some(x), Some(y)) => interp::binary(op, t, x, y).ok().map(|value| Inst::Const { dst, value }),
                        (_, Some(y)) => identity(op, t, dst, a, y),
                        (Some(x), _) => identity_left(op, t, dst, b, x),
                        _ if a == b => same_operands(op, t, dst, a),
                        _ => None,
                    }
                }
                Inst::Select { dst, cond, a, b } => match k(cond) {
                    Some(c) => Some(Inst::Copy { dst, src: if c != 0 { a } else { b } }),
                    None if a == b => Some(Inst::Copy { dst, src: a }),
                    None => None,
                },
                Inst::Copy { dst, src } if dst == src => None,
                _ => None,
            };
            if let Some(r) = replace {
                *inst = r;
            }
            if let Some(d) = inst_def(inst) {
                gen_[d as usize] += 1;
                touched.push(d);
                fact[d as usize] = match *inst {
                    Inst::Const { value, .. } => Fact::Const(value),
                    Inst::Copy { src, .. } if src != d => match fact[src as usize] {
                        Fact::Const(v) => Fact::Const(v),
                        _ => Fact::Copy(src, gen_[src as usize]),
                    },
                    _ => Fact::None,
                };
            }
        }
        let k = |l: Local| match fact[l as usize] {
            Fact::Const(v) => Some(v),
            _ => gconst[l as usize],
        };
        let resolve = |l: Local| match fact[l as usize] {
            Fact::Copy(s, g) if gen_[s as usize] == g => s,
            _ => l,
        };
        blk.term = match core::mem::replace(&mut blk.term, Term::Trap) {
            Term::Branch { cond, then, other } => match k(cond) {
                Some(c) => Term::Jump(if c != 0 { then } else { other }),
                None if then == other => Term::Jump(then),
                None => Term::Branch { cond: resolve(cond), then, other },
            },
            Term::Switch { index, targets, default } => match k(index) {
                Some(i) => Term::Jump(*targets.get(i as usize).unwrap_or(&default)),
                None => Term::Switch { index: resolve(index), targets, default },
            },
            Term::Return(Some(v)) => Term::Return(Some(resolve(v))),
            t => t,
        };
    }
}

/// `a op y` with `y` known.
fn identity(op: BinOp, t: Ty, dst: Local, a: Local, y: u64) -> Option<Inst> {
    let all = t.mask();
    match op {
        BinOp::Add | BinOp::Sub | BinOp::Or | BinOp::Xor | BinOp::Shl | BinOp::ShrS | BinOp::ShrU if y == 0 => {
            Some(Inst::Copy { dst, src: a })
        }
        BinOp::Rotl | BinOp::Rotr if y & (t.bytes() as u64 * 8 - 1) == 0 => Some(Inst::Copy { dst, src: a }),
        BinOp::Mul | BinOp::DivU | BinOp::DivS if y == 1 => Some(Inst::Copy { dst, src: a }),
        BinOp::And if y == all => Some(Inst::Copy { dst, src: a }),
        BinOp::Mul | BinOp::And if y == 0 => Some(Inst::Const { dst, value: 0 }),
        BinOp::Or if y == all => Some(Inst::Const { dst, value: all }),
        BinOp::RemU if y == 1 => Some(Inst::Const { dst, value: 0 }),
        _ => None,
    }
}

/// `x op b` with `x` known.
fn identity_left(op: BinOp, t: Ty, dst: Local, b: Local, x: u64) -> Option<Inst> {
    let all = t.mask();
    match op {
        BinOp::Add | BinOp::Or | BinOp::Xor if x == 0 => Some(Inst::Copy { dst, src: b }),
        BinOp::Mul if x == 1 => Some(Inst::Copy { dst, src: b }),
        BinOp::And if x == all => Some(Inst::Copy { dst, src: b }),
        BinOp::Mul | BinOp::And | BinOp::Shl | BinOp::ShrU if x == 0 => Some(Inst::Const { dst, value: 0 }),
        _ => None,
    }
}

/// `a op a`.
fn same_operands(op: BinOp, _t: Ty, dst: Local, a: Local) -> Option<Inst> {
    match op {
        BinOp::Sub | BinOp::Xor => Some(Inst::Const { dst, value: 0 }),
        BinOp::And | BinOp::Or => Some(Inst::Copy { dst, src: a }),
        BinOp::Eq | BinOp::LeS | BinOp::LeU | BinOp::GeS | BinOp::GeU => Some(Inst::Const { dst, value: 1 }),
        BinOp::Ne | BinOp::LtS | BinOp::LtU | BinOp::GtS | BinOp::GtU => Some(Inst::Const { dst, value: 0 }),
        _ => None,
    }
}

/// `mem.copy` and `mem.fill` of a small constant length become loads and
/// stores (a block move is slow to start, and these are mostly Rust
/// moving a struct). The exact semantics are kept: the copy reads its
/// whole source first, then a load of the destination's last byte range
/// checks the destination before anything is written, as `mem.copy`
/// checks both ranges before writing.
fn small_copies(f: &mut Func, nparams: usize) {
    const MAX: u64 = 64;
    let gconst = single_constants(f, nparams);
    for b in 0..f.blocks.len() {
        let old = core::mem::take(&mut f.blocks[b].insts);
        let mut out = Vec::with_capacity(old.len());
        for inst in old {
            let len = match inst {
                Inst::MemCopy { len, .. } | Inst::MemFill { len, .. } => gconst[len as usize],
                _ => None,
            };
            let Some(k) = len.filter(|&k| (1..=MAX).contains(&k)) else {
                out.push(inst);
                continue;
            };
            // Pieces: as many 8-byte words as fit, then 4, 2, 1.
            let mut pieces = Vec::new();
            let mut at = 0u64;
            for w in [Width::W64, Width::W32, Width::W16, Width::W8] {
                while k - at >= w.bytes() as u64 {
                    pieces.push((at as u32, w));
                    at += w.bytes() as u64;
                }
            }
            let ty = |w: Width| if w == Width::W64 { Ty::I64 } else { Ty::I32 };
            match inst {
                Inst::MemCopy { dst, src, .. } => {
                    let mut vals = Vec::new();
                    for &(off, w) in &pieces {
                        let v = f.locals.len() as Local;
                        f.locals.push(ty(w));
                        out.push(Inst::Load { dst: v, addr: src, offset: off, width: w, signed: false });
                        vals.push(v);
                    }
                    let (off, w) = *pieces.last().expect("k >= 1");
                    let probe = f.locals.len() as Local;
                    f.locals.push(ty(w));
                    out.push(Inst::Load { dst: probe, addr: dst, offset: off, width: w, signed: false });
                    for (&(off, w), v) in pieces.iter().zip(vals) {
                        out.push(Inst::Store { src: v, addr: dst, offset: off, width: w });
                    }
                }
                Inst::MemFill { dst, value, .. } => {
                    // The low byte of `value`, repeated.
                    let byte = f.locals.len() as Local;
                    f.locals.push(Ty::I64);
                    let (mask, mul) = (f.locals.len() as Local, f.locals.len() as Local + 1);
                    f.locals.extend([Ty::I64, Ty::I64]);
                    let wide = if f.locals[value as usize] == Ty::I32 {
                        let w = f.locals.len() as Local;
                        f.locals.push(Ty::I64);
                        out.push(Inst::Un { op: UnOp::ExtendU, dst: w, src: value });
                        w
                    } else {
                        value
                    };
                    out.push(Inst::Const { dst: mask, value: 0xff });
                    out.push(Inst::Bin { op: BinOp::And, dst: byte, a: wide, b: mask });
                    out.push(Inst::Const { dst: mul, value: 0x0101_0101_0101_0101 });
                    out.push(Inst::Bin { op: BinOp::Mul, dst: byte, a: byte, b: mul });
                    let narrow = f.locals.len() as Local;
                    f.locals.push(Ty::I32);
                    out.push(Inst::Un { op: UnOp::Wrap, dst: narrow, src: byte });
                    let (off, w) = *pieces.last().expect("k >= 1");
                    let probe = f.locals.len() as Local;
                    f.locals.push(ty(w));
                    out.push(Inst::Load { dst: probe, addr: dst, offset: off, width: w, signed: false });
                    for &(off, w) in &pieces {
                        let src = if w == Width::W64 { byte } else { narrow };
                        out.push(Inst::Store { src, addr: dst, offset: off, width: w });
                    }
                }
                _ => unreachable!(),
            }
        }
        f.blocks[b].insts = out;
    }
}

/// Use and definition counts of every local in the function.
fn counts(f: &Func) -> (Vec<u32>, Vec<u32>) {
    let n = f.locals.len();
    let (mut uses, mut defs) = (vec![0u32; n], vec![0u32; n]);
    for b in &f.blocks {
        for i in &b.insts {
            inst_uses(i, |u| uses[u as usize] += 1);
            if let Some(d) = inst_def(i) {
                defs[d as usize] += 1;
            }
        }
        if let Some(l) = term_use(&b.term) {
            uses[l as usize] += 1;
        }
    }
    (uses, defs)
}

/// `t = ...; ...; r = copy t` where `t` is defined and used once, both in
/// this block, and `r` is not touched in between: compute straight into
/// `r` and drop the copy.
fn coalesce(f: &mut Func) {
    let (uses, defs) = counts(f);
    for blk in &mut f.blocks {
        let mut def_at: Vec<(Local, usize)> = Vec::new();
        let mut j = 0;
        while j < blk.insts.len() {
            if let Inst::Copy { dst: r, src: t } = blk.insts[j]
                && r != t
                && uses[t as usize] == 1
                && defs[t as usize] == 1
                && let Some(&(_, k)) = def_at.iter().rev().find(|(l, _)| *l == t)
            {
                let mut touched = false;
                for inst in &blk.insts[k + 1..j] {
                    inst_uses(inst, |u| touched |= u == r);
                    touched |= inst_def(inst) == Some(r);
                }
                // The defining instruction must not read `r` after
                // writing... all instructions read before they write, so
                // `r = r op x` is fine.
                if !touched {
                    set_def(&mut blk.insts[k], r);
                    blk.insts.remove(j);
                    def_at.retain(|(l, _)| *l != t);
                    continue;
                }
            }
            if let Some(d) = inst_def(&blk.insts[j]) {
                def_at.push((d, j));
            }
            j += 1;
        }
    }
}

/// Removes pure instructions whose result is never read, and global
/// writes of the value just read from the same global.
fn dead_code(f: &mut Func) {
    let n = f.locals.len();
    // Liveness at block ends, to a fixed point (bit sets: functions can
    // have thousands of locals and blocks).
    let nb = f.blocks.len();
    let mut live_in = vec![Set::new(n); nb];
    let after = |b: usize, live_in: &[Set]| {
        let mut live = Set::new(n);
        for s in succs(&f.blocks[b].term) {
            live.union(&live_in[s as usize]);
        }
        if let Some(l) = term_use(&f.blocks[b].term) {
            live.add(l);
        }
        live
    };
    let mut changed = true;
    while changed {
        changed = false;
        for b in (0..nb).rev() {
            let mut live = after(b, &live_in);
            for i in f.blocks[b].insts.iter().rev() {
                if let Some(d) = inst_def(i) {
                    live.del(d);
                }
                inst_uses(i, |u| live.add(u));
            }
            if live != live_in[b] {
                live_in[b] = live;
                changed = true;
            }
        }
    }
    let outs: Vec<Set> = (0..nb).map(|b| after(b, &live_in)).collect();
    drop(live_in);
    for (b, mut live) in outs.into_iter().enumerate() {
        let blk = &mut f.blocks[b];
        let mut keep = vec![true; blk.insts.len()];
        for (j, i) in blk.insts.iter().enumerate().rev() {
            if let Some(d) = inst_def(i)
                && !live.has(d)
                && pure(i)
            {
                keep[j] = false;
                continue;
            }
            if let Some(d) = inst_def(i) {
                live.del(d);
            }
            inst_uses(i, |u| live.add(u));
        }
        let mut j = 0;
        blk.insts.retain(|_| {
            j += 1;
            keep[j - 1]
        });
        // `x = global.get g; ...; global.set g, x` with nothing between
        // that writes g or x or calls out: the write changes nothing.
        let mut got: Vec<(u32, Local)> = Vec::new();
        let mut drop = vec![false; blk.insts.len()];
        for (j, i) in blk.insts.iter().enumerate() {
            match *i {
                Inst::GlobalGet { dst, global } => {
                    got.retain(|(_, l)| *l != dst);
                    got.retain(|(g, _)| *g != global);
                    got.push((global, dst));
                }
                Inst::GlobalSet { global, src } => {
                    if got.contains(&(global, src)) {
                        drop[j] = true;
                    } else {
                        got.retain(|(g, _)| *g != global);
                        got.push((global, src));
                    }
                }
                Inst::Call { .. } | Inst::CallIndirect { .. } => {
                    got.clear();
                    if let Some(d) = inst_def(i) {
                        got.retain(|(_, l)| *l != d);
                    }
                }
                _ => {
                    if let Some(d) = inst_def(i) {
                        got.retain(|(_, l)| *l != d);
                    }
                }
            }
        }
        let mut j = 0;
        blk.insts.retain(|_| {
            j += 1;
            !drop[j - 1]
        });
    }
}

/// Control-flow clean-up: jumps to empty blocks go straight through, a
/// block reached only by a jump from one other block is merged into it,
/// and unreachable blocks are removed (block 0 stays the entry).
fn cfg(f: &mut Func) {
    let nb = f.blocks.len();
    // Thread jumps through empty blocks that only jump.
    let target = |f: &Func, mut b: BlockId| {
        for _ in 0..8 {
            let blk = &f.blocks[b as usize];
            match blk.term {
                Term::Jump(t) if blk.insts.is_empty() && t != b && b != 0 => b = t,
                _ => break,
            }
        }
        b
    };
    for b in 0..nb {
        let t = match &f.blocks[b].term {
            Term::Jump(x) => Term::Jump(target(f, *x)),
            Term::Branch { cond, then, other } => {
                let (x, y) = (target(f, *then), target(f, *other));
                if x == y { Term::Jump(x) } else { Term::Branch { cond: *cond, then: x, other: y } }
            }
            Term::Switch { index, targets, default } => Term::Switch {
                index: *index,
                targets: targets.iter().map(|t| target(f, *t)).collect(),
                default: target(f, *default),
            },
            t => t.clone(),
        };
        f.blocks[b].term = t;
    }
    // Merge single-predecessor jump targets into their predecessor.
    let mut preds = vec![0u32; nb];
    for b in &f.blocks {
        for s in succs(&b.term) {
            preds[s as usize] += 1;
        }
    }
    for b in 0..nb {
        while let Term::Jump(t) = f.blocks[b].term {
            let t = t as usize;
            if t == b || t == 0 || preds[t] != 1 {
                break;
            }
            let moved = core::mem::replace(&mut f.blocks[t], Block { insts: Vec::new(), term: Term::Trap });
            preds[t] = 0;
            f.blocks[b].insts.extend(moved.insts);
            f.blocks[b].term = moved.term;
        }
    }
    // Drop unreachable blocks and renumber.
    let mut reach = vec![false; nb];
    let mut work = vec![0usize];
    reach[0] = true;
    while let Some(b) = work.pop() {
        for s in succs(&f.blocks[b].term) {
            if !reach[s as usize] {
                reach[s as usize] = true;
                work.push(s as usize);
            }
        }
    }
    let mut new_ix = vec![0 as BlockId; nb];
    let mut k = 0;
    for b in 0..nb {
        if reach[b] {
            new_ix[b] = k;
            k += 1;
        }
    }
    if k as usize == nb {
        return;
    }
    let old = core::mem::take(&mut f.blocks);
    for (b, mut blk) in old.into_iter().enumerate() {
        if !reach[b] {
            continue;
        }
        blk.term = match blk.term {
            Term::Jump(t) => Term::Jump(new_ix[t as usize]),
            Term::Branch { cond, then, other } => {
                Term::Branch { cond, then: new_ix[then as usize], other: new_ix[other as usize] }
            }
            Term::Switch { index, targets, default } => Term::Switch {
                index,
                targets: targets.iter().map(|t| new_ix[*t as usize]).collect(),
                default: new_ix[default as usize],
            },
            t => t,
        };
        f.blocks.push(blk);
    }
}

/// Drops functions that no export, table entry or remaining call
/// reaches, and renumbers the rest.
fn remove_unreachable_funcs(m: &mut Module) -> u32 {
    let nimp = m.imports.len();
    let n = m.funcs.len();
    let mut reach = vec![false; n];
    let mut work: Vec<usize> = Vec::new();
    let roots = m.exports.iter().map(|e| e.func).chain(m.table.iter().flatten().copied());
    for f in roots {
        if let Some(i) = (f as usize).checked_sub(nimp)
            && !reach[i]
        {
            reach[i] = true;
            work.push(i);
        }
    }
    while let Some(i) = work.pop() {
        for c in calls_of(&m.funcs[i]).collect::<Vec<_>>() {
            if let Some(j) = (c as usize).checked_sub(nimp)
                && !reach[j]
            {
                reach[j] = true;
                work.push(j);
            }
        }
    }
    let removed = reach.iter().filter(|r| !**r).count() as u32;
    if removed == 0 {
        return 0;
    }
    let mut new_ix = vec![0 as FuncId; n];
    let mut k = nimp as FuncId;
    for i in 0..n {
        if reach[i] {
            new_ix[i] = k;
            k += 1;
        }
    }
    let map = |f: FuncId| if (f as usize) < nimp { f } else { new_ix[f as usize - nimp] };
    let old = core::mem::take(&mut m.funcs);
    for (i, mut func) in old.into_iter().enumerate() {
        if !reach[i] {
            continue;
        }
        for b in &mut func.blocks {
            for inst in &mut b.insts {
                if let Inst::Call { func, .. } = inst {
                    *func = map(*func);
                }
            }
        }
        m.funcs.push(func);
    }
    for e in &mut m.exports {
        e.func = map(e.func);
    }
    for t in m.table.iter_mut().flatten() {
        *t = map(*t);
    }
    removed
}

/// Inlining alone, for tests.
#[doc(hidden)]
pub fn inline_only(m: &Module, p: &Profile) -> Module {
    let mut m = m.clone();
    inline(&mut m, p);
    m
}
