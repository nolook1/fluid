// SPDX-License-Identifier: MPL-2.0
//! Where each local of a function lives in compiled code (Phase 9), and
//! the check that makes the choice safe to trust.
//!
//! The allocator ([`allocate`]) is a heuristic: liveness, intervals in
//! block order, and a linear scan that gives the most-used locals (uses in
//! loops count more) one of seven callee-saved registers and the rest
//! shared stack slots. Locals defined once by a constant, and never read
//! before that definition, get no home at all: each use rematerialises
//! the value. Nothing in the allocator is trusted.
//!
//! [`check`] is the translation validation of this pass (in the manner of
//! Rideau and Leroy's validator for CompCert's register allocation): from
//! its own liveness analysis, written separately from the allocator's, it
//! checks that no two locals that are live at the same point share a
//! register or a slot, that locals read before any write (which must start
//! at zero) are zeroed by the prologue, that a rematerialised local really
//! has one constant definition that comes before every use, and that only
//! allocatable registers are used. If the check fails, the compiler uses
//! the unoptimised layout (one slot per local) for that function, so a
//! bug in the allocator costs speed, never correctness.
//!
//! Registers are callee-saved in the compiled convention: a function
//! saves the ones it uses, and import stubs save the ones the host's
//! System V convention may clobber.

use alloc::vec;
use alloc::vec::Vec;

use crate::*;

/// The registers locals may live in. `rax`, `rcx`, `rdx`, `rsi` and `rdi`
/// are the instruction templates' scratch registers; `r14`, `r15`, `rbp`
/// and `rsp` are reserved.
pub const REGS: [u8; 7] = [3, 12, 13, 8, 9, 10, 11];

/// The home of a local in compiled code.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Loc {
    /// A callee-saved register.
    Reg(u8),
    /// The n-th stack slot below the saved registers.
    Slot(u32),
    /// A parameter's own incoming stack slot.
    Param(u32),
    /// No home: a constant, rematerialised at each use.
    Const(u64),
}

/// A function's allocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alloc {
    pub locs: Vec<Loc>,
    /// Stack slots in the frame.
    pub slots: u32,
    /// Registers the function uses, in [`REGS`] order (saved by its
    /// prologue).
    pub saved: Vec<u8>,
    /// Locals the prologue sets to zero: those some path reads before any
    /// write.
    pub zero: Vec<Local>,
}

impl Alloc {
    /// The unoptimised layout: parameters in their incoming slots, every
    /// other local in its own slot, zeroed if read before written.
    pub fn plain(f: &Func, nparams: usize) -> Alloc {
        let live = Liveness::of(f);
        let locs = (0..f.locals.len())
            .map(|l| if l < nparams { Loc::Param(l as u32) } else { Loc::Slot((l - nparams) as u32) })
            .collect();
        Alloc {
            locs,
            slots: (f.locals.len() - nparams.min(f.locals.len())) as u32,
            saved: Vec::new(),
            zero: live.entry_reads(nparams),
        }
    }
}

/// A set of locals.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Set(Vec<u64>);

impl Set {
    pub(crate) fn new(n: usize) -> Set {
        Set(vec![0; n.div_ceil(64).max(1)])
    }
    pub(crate) fn has(&self, l: Local) -> bool {
        self.0[l as usize / 64] & (1 << (l % 64)) != 0
    }
    pub(crate) fn add(&mut self, l: Local) {
        self.0[l as usize / 64] |= 1 << (l % 64);
    }
    pub(crate) fn del(&mut self, l: Local) {
        self.0[l as usize / 64] &= !(1 << (l % 64));
    }
    pub(crate) fn union(&mut self, o: &Set) -> bool {
        let mut changed = false;
        for (x, y) in self.0.iter_mut().zip(&o.0) {
            let n = *x | y;
            changed |= n != *x;
            *x = n;
        }
        changed
    }
    fn iter(&self) -> impl Iterator<Item = Local> + '_ {
        self.0
            .iter()
            .enumerate()
            .flat_map(|(w, &bits)| (0..64).filter(move |b| bits & (1 << b) != 0).map(move |b| (w * 64 + b) as Local))
    }
}

pub(crate) fn succs(t: &Term) -> Vec<BlockId> {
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
}

pub(crate) fn term_use(t: &Term) -> Option<Local> {
    match t {
        Term::Branch { cond: l, .. } | Term::Switch { index: l, .. } | Term::Return(Some(l)) => Some(*l),
        _ => None,
    }
}

/// Backward liveness: the locals live at the end of each block.
pub(crate) struct Liveness {
    pub(crate) out: Vec<Set>,
    input: Vec<Set>,
    entry: Set,
}

impl Liveness {
    pub(crate) fn of(f: &Func) -> Liveness {
        let n = f.locals.len();
        let nb = f.blocks.len();
        let mut input = vec![Set::new(n); nb];
        let mut out = vec![Set::new(n); nb];
        let succ: Vec<Vec<BlockId>> = f.blocks.iter().map(|b| succs(&b.term)).collect();
        let mut changed = true;
        while changed {
            changed = false;
            for b in (0..nb).rev() {
                let mut o = Set::new(n);
                for &s in &succ[b] {
                    o.union(&input[s as usize]);
                }
                let mut live = o.clone();
                if let Some(l) = term_use(&f.blocks[b].term) {
                    live.add(l);
                }
                for inst in f.blocks[b].insts.iter().rev() {
                    if let Some(d) = x64::inst_def(inst) {
                        live.del(d);
                    }
                    x64::inst_uses(inst, |u| live.add(u));
                }
                out[b] = o;
                if input[b] != live {
                    input[b] = live;
                    changed = true;
                }
            }
        }
        let entry = input.first().cloned().unwrap_or_else(|| Set::new(n));
        Liveness { out, input, entry }
    }

    /// Locals live on entry other than parameters: read before written on
    /// some path, so they must start at zero.
    fn entry_reads(&self, nparams: usize) -> Vec<Local> {
        self.entry.iter().filter(|&l| l as usize >= nparams).collect()
    }
}

/// Weights for choosing registers: each use or definition counts, eight
/// times more inside a loop (a block between a back edge's target and
/// source, in block order: an approximation, which is fine for a
/// heuristic).
fn weights(f: &Func) -> Vec<u64> {
    let nb = f.blocks.len();
    let mut depth = vec![0u32; nb];
    for (j, b) in f.blocks.iter().enumerate() {
        for s in succs(&b.term) {
            let i = s as usize;
            if i <= j {
                depth[i..=j].iter_mut().for_each(|d| *d += 1);
            }
        }
    }
    let mut w = vec![0u64; f.locals.len()];
    for (b, blk) in f.blocks.iter().enumerate() {
        let k = 8u64.saturating_pow(depth[b].min(5));
        for inst in &blk.insts {
            if let Some(d) = x64::inst_def(inst) {
                w[d as usize] += k;
            }
            x64::inst_uses(inst, |u| w[u as usize] += k);
        }
        if let Some(l) = term_use(&blk.term) {
            w[l as usize] += k;
        }
    }
    w
}

/// Locals that can be rematerialised: exactly one definition, a `const`,
/// not a parameter, and not live on entry (so that definition comes
/// before every use on every path).
fn constants(f: &Func, nparams: usize, live: &Liveness) -> Vec<Option<u64>> {
    let mut defs = vec![0u32; f.locals.len()];
    let mut value = vec![None; f.locals.len()];
    for b in &f.blocks {
        for inst in &b.insts {
            if let Some(d) = x64::inst_def(inst) {
                defs[d as usize] += 1;
                value[d as usize] = match inst {
                    Inst::Const { value, .. } => Some(*value),
                    _ => None,
                };
            }
        }
    }
    (0..f.locals.len())
        .map(|l| {
            let ok = l >= nparams && defs[l] == 1 && !live.entry.has(l as Local);
            if ok { value[l] } else { None }
        })
        .collect()
}

/// Chooses a home for every local of `f`. Deterministic: the same
/// function always gives the same allocation.
pub fn allocate(f: &Func, nparams: usize) -> Alloc {
    let n = f.locals.len();
    let live = Liveness::of(f);
    let konst = constants(f, nparams, &live);
    let w = weights(f);
    // Intervals over program points in block order: two points per
    // instruction (use, then definition), plus the block's ends.
    let mut start = vec![u32::MAX; n];
    let mut end = vec![0u32; n];
    let mut touch = |l: Local, p: u32| {
        let l = l as usize;
        start[l] = start[l].min(p);
        end[l] = end[l].max(p);
    };
    let mut p = 0u32;
    for l in 0..nparams.min(n) {
        touch(l as Local, 0);
    }
    for l in live.entry.iter() {
        touch(l, 0);
    }
    for (b, blk) in f.blocks.iter().enumerate() {
        let first = p;
        p += 1;
        for inst in &blk.insts {
            x64::inst_uses(inst, |u| touch(u, p));
            if let Some(d) = x64::inst_def(inst) {
                touch(d, p + 1);
            }
            p += 2;
        }
        if let Some(l) = term_use(&blk.term) {
            touch(l, p);
        }
        p += 1;
        // Live across the whole block: from its first to its last point.
        for l in live.out[b].iter() {
            touch(l, first);
            touch(l, p);
        }
    }
    // Locals live into a block cover its first point too (even in a
    // block no path reaches, which the validator checks all the same).
    let mut q = 0u32;
    for (b, blk) in f.blocks.iter().enumerate() {
        for l in live.input[b].iter() {
            touch(l, q);
        }
        q += 2 + 2 * blk.insts.len() as u32;
    }

    let mut locs = vec![Loc::Slot(0); n];
    let mut order: Vec<usize> = (0..n).filter(|&l| konst[l].is_none() && start[l] != u32::MAX).collect();
    order.sort_by_key(|&l| (start[l], l));
    // Linear scan. Registers: each holds one interval at a time; when all
    // are busy, the interval with the lowest weight (the new one or an
    // active one) goes to a slot. Slots: unbounded, reused once free.
    let mut reg_until: [Option<(u32, usize)>; REGS.len()] = [None; REGS.len()];
    let mut slot_until: Vec<u32> = Vec::new();
    let mut in_slot = vec![false; n];
    let mut used = [false; REGS.len()];
    for &l in &order {
        for r in reg_until.iter_mut() {
            if r.is_some_and(|(e, _)| e < start[l]) {
                *r = None;
            }
        }
        let free = reg_until.iter().position(|r| r.is_none());
        let pick = match free {
            Some(i) => Some(i),
            None => {
                // The weakest active interval, if weaker than this one.
                let (i, &(_, other)) = reg_until
                    .iter()
                    .enumerate()
                    .filter_map(|(i, r)| r.as_ref().map(|x| (i, x)))
                    .min_by_key(|(_, (_, o))| (w[*o], *o))
                    .expect("all registers busy");
                if w[other] < w[l] {
                    in_slot[other] = true;
                    Some(i)
                } else {
                    None
                }
            }
        };
        match pick {
            Some(i) => {
                reg_until[i] = Some((end[l], l));
                locs[l] = Loc::Reg(REGS[i]);
                used[i] = true;
            }
            None => in_slot[l] = true,
        }
    }
    // Slots for the rest, in interval order.
    let mut spilled: Vec<usize> = order.iter().copied().filter(|&l| in_slot[l]).collect();
    spilled.sort_by_key(|&l| (start[l], l));
    for &l in &spilled {
        if l < nparams {
            locs[l] = Loc::Param(l as u32);
            continue;
        }
        let s = match slot_until.iter().position(|&e| e < start[l]) {
            Some(s) => s,
            None => {
                slot_until.push(0);
                slot_until.len() - 1
            }
        };
        slot_until[s] = end[l];
        locs[l] = Loc::Slot(s as u32);
    }
    for l in 0..n {
        if let Some(v) = konst[l] {
            locs[l] = Loc::Const(v);
        } else if start[l] == u32::MAX {
            // Never used or defined (or only defined by unreachable code):
            // any slot of its own will do.
            if l < nparams {
                locs[l] = Loc::Param(l as u32);
            } else {
                slot_until.push(u32::MAX);
                locs[l] = Loc::Slot(slot_until.len() as u32 - 1);
            }
        }
    }
    // A register taken back from a weaker interval stays in use.
    let saved = REGS.iter().enumerate().filter(|(i, _)| used[*i]).map(|(_, r)| *r).collect();
    let saved: Vec<u8> = {
        let mut s: Vec<u8> = saved;
        s.retain(|r| locs.contains(&Loc::Reg(*r)));
        s
    };
    Alloc { locs, slots: slot_until.len() as u32, saved, zero: live.entry_reads(nparams) }
}

/// Why an allocation was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reject {
    Shape,
    BadRegister,
    UnsavedRegister,
    BadSlot,
    BadParam,
    BadConstant,
    NotZeroed,
    Clash { local: Local, other: Local },
}

/// Translation validation for [`allocate`]: `Ok` if running `f` with its
/// locals at `a.locs` computes what it computes with every local in its
/// own slot. See the module documentation for what is checked.
pub fn check(f: &Func, nparams: usize, a: &Alloc) -> Result<(), Reject> {
    let n = f.locals.len();
    if a.locs.len() != n {
        return Err(Reject::Shape);
    }
    // Liveness again, computed here rather than taken from the
    // allocator, which works from intervals.
    let nb = f.blocks.len();
    let mut live_in: Vec<Set> = vec![Set::new(n); nb];
    let live_after = |b: usize, live_in: &[Set]| {
        let blk = &f.blocks[b];
        let mut live = Set::new(n);
        for s in succs(&blk.term) {
            live.union(&live_in[s as usize]);
        }
        if let Some(l) = term_use(&blk.term) {
            live.add(l);
        }
        live
    };
    let mut changed = true;
    while changed {
        changed = false;
        for b in (0..nb).rev() {
            let mut live = live_after(b, &live_in);
            for inst in f.blocks[b].insts.iter().rev() {
                if let Some(d) = x64::inst_def(inst) {
                    live.del(d);
                }
                x64::inst_uses(inst, |u| live.add(u));
            }
            if live != live_in[b] {
                live_in[b] = live;
                changed = true;
            }
        }
    }
    // Homes are well formed.
    let mut defs = vec![0u32; n];
    let mut const_def = vec![None; n];
    for blk in &f.blocks {
        for inst in &blk.insts {
            if let Some(d) = x64::inst_def(inst) {
                defs[d as usize] += 1;
                if let Inst::Const { value, .. } = inst {
                    const_def[d as usize] = Some(*value);
                }
            }
        }
    }
    let entry = live_in.first().cloned().unwrap_or_else(|| Set::new(n));
    let entry: Vec<bool> = (0..n).map(|l| entry.has(l as Local)).collect();
    for (l, loc) in a.locs.iter().enumerate() {
        match *loc {
            Loc::Reg(r) if !REGS.contains(&r) => return Err(Reject::BadRegister),
            Loc::Reg(r) if !a.saved.contains(&r) => return Err(Reject::UnsavedRegister),
            Loc::Slot(s) if s >= a.slots => return Err(Reject::BadSlot),
            Loc::Param(p) if p as usize != l || l >= nparams => return Err(Reject::BadParam),
            Loc::Const(v) => {
                let only = defs[l] == 1 && const_def[l] == Some(v) && l >= nparams && !entry[l];
                if !only {
                    return Err(Reject::BadConstant);
                }
            }
            _ => {}
        }
        if l < nparams && matches!(loc, Loc::Const(_)) {
            return Err(Reject::BadParam);
        }
    }
    // Locals read before written start at zero.
    if (nparams..n).any(|l| entry[l] && !a.zero.contains(&(l as Local))) {
        return Err(Reject::NotZeroed);
    }
    let shares = |x: usize, y: usize| x != y && a.locs[x] == a.locs[y] && !matches!(a.locs[x], Loc::Const(_));
    // On entry: parameters and the zeroed locals are all live at once.
    let at_entry: Vec<usize> = (0..n).filter(|&l| l < nparams || entry[l]).collect();
    for (i, &x) in at_entry.iter().enumerate() {
        for &y in &at_entry[i + 1..] {
            if shares(x, y) {
                return Err(Reject::Clash { local: x as Local, other: y as Local });
            }
        }
    }
    // At every definition: no other local live after it shares its home.
    // For each home, the set of locals that have it.
    let home_ix = |loc: Loc| match loc {
        Loc::Reg(r) => REGS.iter().position(|&x| x == r).unwrap_or(0),
        Loc::Slot(k) => REGS.len() + k as usize,
        Loc::Param(p) => REGS.len() + a.slots as usize + p as usize,
        Loc::Const(_) => usize::MAX,
    };
    let mut sharing: Vec<Set> = vec![Set::new(n); REGS.len() + a.slots as usize + nparams];
    for (l, &loc) in a.locs.iter().enumerate() {
        if let Some(set) = sharing.get_mut(home_ix(loc)) {
            set.add(l as Local);
        }
    }
    for b in 0..nb {
        let mut live = live_after(b, &live_in);
        for inst in f.blocks[b].insts.iter().rev() {
            if let Some(d) = x64::inst_def(inst) {
                if let Some(same) = sharing.get(home_ix(a.locs[d as usize])) {
                    for (w, (x, y)) in live.0.iter().zip(&same.0).enumerate() {
                        let mut both = x & y;
                        if w == d as usize / 64 {
                            both &= !(1 << (d % 64));
                        }
                        if both != 0 {
                            let other = (w * 64) as Local + both.trailing_zeros();
                            return Err(Reject::Clash { local: d, other });
                        }
                    }
                }
                live.del(d);
            }
            x64::inst_uses(inst, |u| live.add(u));
        }
    }
    Ok(())
}
