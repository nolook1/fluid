// SPDX-License-Identifier: MPL-2.0
//! Bounds checks the lowering can leave out, because an earlier check
//! already covers them on every path (Phase 10).
//!
//! The fact behind it: once `addr + end <= mem_size` held, it holds
//! until `addr` is written again, because memory never shrinks while
//! code runs (`MemGrow` only adds pages, and the host changes the size
//! only between entries). So an access at `addr + offset` of `n` bytes
//! needs no check where `offset + n <= end` for an `end` that was
//! checked on every path to it with no write to `addr` in between.
//!
//! Facts flow forward through the control-flow graph and meet as an
//! intersection (a fact holds at a block only if it holds at the end of
//! every predecessor), iterated to a fixed point. Two ways to learn a
//! fact besides an access:
//! - `dst = src` copies `src`'s fact.
//! - `dst = src + c` (`c` a constant from the same block) gives `dst`
//!   the fact `end - c` when `c <= end`. Then `src + c < 2^32` (memory is
//!   at most 4 GiB), so the 32-bit add does not wrap.
//!
//! The analysis looks only at the IR, not at the allocation or the
//! machine code, and its answer is one bit per access. A wrong bit
//! would be an out-of-bounds access, so it is kept small, and the
//! differential tests run every module with and without it.

use alloc::vec;
use alloc::vec::Vec;

use crate::x64::inst_def;
use crate::*;

/// Proven facts: `(local, end)`, sorted by local, at most one per local.
type Facts = Vec<(Local, u64)>;

fn get(f: &Facts, l: Local) -> Option<u64> {
    f.binary_search_by_key(&l, |x| x.0).ok().map(|i| f[i].1)
}

fn set(f: &mut Facts, l: Local, end: u64) {
    match f.binary_search_by_key(&l, |x| x.0) {
        Ok(i) => f[i].1 = end,
        Err(i) => f.insert(i, (l, end)),
    }
}

fn kill(f: &mut Facts, l: Local) {
    if let Ok(i) = f.binary_search_by_key(&l, |x| x.0) {
        f.remove(i);
    }
}

/// Facts that hold on both sides.
fn meet(a: &Facts, b: &Facts) -> Facts {
    a.iter().filter_map(|&(l, e)| get(b, l).map(|e2| (l, e.min(e2)))).collect()
}

/// Runs one block from `facts`. Calls `access(index, redundant)` for each
/// load and store.
fn block(b: &Block, mut facts: Facts, mut access: impl FnMut(usize, bool)) -> Facts {
    // Constants defined in this block so far (not carried across blocks).
    let mut consts: Vec<(Local, u64)> = Vec::new();
    for (i, inst) in b.insts.iter().enumerate() {
        let mut learned = None;
        match inst {
            Inst::Load { addr, offset, width, .. } | Inst::Store { addr, offset, width, .. } => {
                let end = u64::from(*offset) + u64::from(width.bytes());
                let have = get(&facts, *addr);
                access(i, have.is_some_and(|e| end <= e));
                set(&mut facts, *addr, have.map_or(end, |e| e.max(end)));
            }
            Inst::Copy { src, .. } => learned = get(&facts, *src),
            Inst::Bin { op: BinOp::Add, a, b, .. } => {
                let c = |l: Local| consts.iter().rev().find(|x| x.0 == l).map(|x| x.1);
                learned = match (get(&facts, *a), c(*b), get(&facts, *b), c(*a)) {
                    (Some(e), Some(k), _, _) | (_, _, Some(e), Some(k)) if k <= e => Some(e - k),
                    _ => None,
                };
            }
            _ => {}
        }
        if let Some(d) = inst_def(inst) {
            kill(&mut facts, d);
            consts.retain(|x| x.0 != d);
            if let Inst::Const { value, .. } = inst {
                consts.push((d, *value));
            }
            if let Some(e) = learned {
                set(&mut facts, d, e);
            }
        }
    }
    facts
}

fn successors(t: &Term, mut each: impl FnMut(BlockId)) {
    match t {
        Term::Jump(b) => each(*b),
        Term::Branch { then, other, .. } => {
            each(*then);
            each(*other);
        }
        Term::Switch { targets, default, .. } => {
            targets.iter().for_each(|b| each(*b));
            each(*default);
        }
        Term::Return(_) | Term::Trap => {}
    }
}

/// For each block, for each instruction: whether it is a load or store
/// whose bounds check is redundant.
pub fn redundant(f: &Func) -> Vec<Vec<bool>> {
    let n = f.blocks.len();
    // Facts at the start of each block; `None`: not reached yet (the top
    // of the lattice).
    let mut entry: Vec<Option<Facts>> = vec![None; n];
    if n == 0 {
        return Vec::new();
    }
    entry[0] = Some(Vec::new());
    let mut changed = true;
    while changed {
        changed = false;
        for i in 0..n {
            let Some(start) = entry[i].clone() else { continue };
            let out = block(&f.blocks[i], start, |_, _| {});
            successors(&f.blocks[i].term, |s| {
                let s = s as usize;
                // The entry block has no facts at its start, whatever its
                // predecessors (it is entered with none).
                if s == 0 || s >= n {
                    return;
                }
                let new = match &entry[s] {
                    None => out.clone(),
                    Some(old) => meet(old, &out),
                };
                if entry[s].as_ref() != Some(&new) {
                    entry[s] = Some(new);
                    changed = true;
                }
            });
        }
    }
    let mut result: Vec<Vec<bool>> = f.blocks.iter().map(|b| vec![false; b.insts.len()]).collect();
    for i in 0..n {
        if let Some(start) = entry[i].clone() {
            block(&f.blocks[i], start, |k, r| result[i][k] = r);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Inst::*;

    fn load(dst: Local, addr: Local, offset: u32) -> Inst {
        Load { dst, addr, offset, width: Width::W32, signed: false }
    }

    fn func(blocks: Vec<Block>) -> Func {
        Func { sig: 0, locals: vec![Ty::I32; 8], blocks }
    }

    #[test]
    fn covered_accesses_are_found() {
        let f = func(vec![Block {
            insts: vec![
                load(1, 0, 8),                              // checks [0+8, 0+12)
                load(2, 0, 4),                              // covered
                load(2, 0, 12),                             // not covered: ends at 16
                Const { dst: 3, value: 4 },                 //
                Bin { op: BinOp::Add, dst: 4, a: 0, b: 3 }, // 4 = 0 + 4: fact 16 - 4
                load(5, 4, 8),                              // ends at 12 <= 12: covered
                load(5, 4, 9),                              // ends at 13: not covered
                Copy { dst: 6, src: 0 },                    //
                load(7, 6, 0),                              // covered through the copy
                Const { dst: 0, value: 99 },                // 0 written
                load(7, 0, 0),                              // not covered
            ],
            term: Term::Return(None),
        }]);
        let r = redundant(&f);
        assert_eq!(r[0], [false, true, false, false, false, true, false, false, true, false, false]);
    }

    #[test]
    fn facts_meet_at_joins_and_loops() {
        // 0: load [a+0..4]; branch to 1 or 2. 1: load [a+0..8]; jump 3.
        // 2: jump 3. 3: load [a+4..8] is not covered (only on one path),
        // load [a+0..4] is. 4 (a loop): `a = a + 4` walks past what was
        // checked, one step per round, so the load at its head is not
        // covered. 6 (another loop): a is loaded from memory.
        let f = func(vec![
            Block { insts: vec![load(1, 0, 0)], term: Term::Branch { cond: 1, then: 1, other: 2 } },
            Block { insts: vec![load(1, 0, 4)], term: Term::Jump(3) },
            Block { insts: vec![], term: Term::Jump(3) },
            Block { insts: vec![load(1, 0, 4), load(1, 0, 0)], term: Term::Jump(4) },
            Block {
                insts: vec![load(1, 0, 0), Const { dst: 2, value: 4 }, Bin { op: BinOp::Add, dst: 0, a: 0, b: 2 }],
                term: Term::Branch { cond: 1, then: 4, other: 5 },
            },
            Block { insts: vec![], term: Term::Jump(6) },
            Block { insts: vec![load(1, 0, 0), load(0, 1, 0)], term: Term::Branch { cond: 1, then: 6, other: 7 } },
            Block { insts: vec![], term: Term::Return(None) },
        ]);
        let r = redundant(&f);
        assert_eq!(r[1], [false]);
        assert_eq!(r[3], [false, true]);
        assert!(!r[4][0], "a grows past what was checked");
        assert!(!r[6][0], "the loop loads the address from memory");
    }

    #[test]
    fn a_large_constant_teaches_nothing() {
        let f = func(vec![Block {
            insts: vec![
                load(1, 0, 0),
                Const { dst: 3, value: 0xffff_fffc },
                Bin { op: BinOp::Add, dst: 4, a: 0, b: 3 }, // may wrap
                load(5, 4, 0),
            ],
            term: Term::Return(None),
        }]);
        assert_eq!(redundant(&f)[0], [false, false, false, false]);
    }
}
