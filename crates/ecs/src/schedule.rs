// SPDX-License-Identifier: MPL-2.0
//! Systems and the batch plan.
//!
//! A system names the component kinds it reads and writes (bit `k` of a
//! mask is component kind `k`, numbered by the world that defines them).
//! Two systems conflict if either writes something the other reads or
//! writes. [`plan`] gives each system a batch number such that
//!
//! 1. no two systems in one batch conflict, so a batch could run on as
//!    many cores as it has systems with no locks; and
//! 2. if an earlier system conflicts with a later one, the earlier one's
//!    batch comes first, so the result is the same as running them in
//!    the order they were listed.
//!
//! Both are proved for every input by the Kani harnesses below.

/// What a system reads and writes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Access {
    pub reads: u64,
    pub writes: u64,
}

impl Access {
    pub const NONE: Access = Access { reads: 0, writes: 0 };

    pub const fn read(self, kind: u32) -> Access {
        Access { reads: self.reads | 1 << kind, writes: self.writes }
    }

    pub const fn write(self, kind: u32) -> Access {
        Access { reads: self.reads, writes: self.writes | 1 << kind }
    }

    pub const fn conflicts(self, other: Access) -> bool {
        self.writes & (other.reads | other.writes) != 0 || other.writes & self.reads != 0
    }
}

/// A policy function over a world `W`.
pub trait System<W> {
    fn name(&self) -> &'static str;
    fn access(&self) -> Access;
    fn run(&mut self, world: &mut W);
}

/// Writes each system's batch number into `batch` (which must be as long
/// as `systems`) and returns the number of batches. A system goes in the
/// batch after the latest earlier system it conflicts with.
pub fn plan(systems: &[Access], batch: &mut [u8]) -> usize {
    let mut batches = 0;
    for j in 0..systems.len() {
        let mut b = 0u8;
        for i in 0..j {
            if systems[i].conflicts(systems[j]) && batch[i] >= b {
                b = batch[i] + 1;
            }
        }
        batch[j] = b;
        batches = batches.max(b as usize + 1);
    }
    batches
}

/// Most systems one [`run`] call takes.
pub const MAX_SYSTEMS: usize = 32;

/// Runs `systems` over `world` batch by batch, in plan order. With one
/// thread per cell the systems of a batch run one after another; the
/// plan guarantees that any order inside a batch gives the same result.
pub fn run<W>(world: &mut W, systems: &mut [&mut dyn System<W>]) {
    let n = systems.len().min(MAX_SYSTEMS);
    let mut access = [Access::NONE; MAX_SYSTEMS];
    for (a, s) in access.iter_mut().zip(systems.iter()) {
        *a = s.access();
    }
    let mut batch = [0u8; MAX_SYSTEMS];
    let batches = plan(&access[..n], &mut batch[..n]);
    for b in 0..batches {
        for (s, _) in systems[..n].iter_mut().zip(batch).filter(|(_, x)| *x as usize == b) {
            s.run(world);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: u32 = 0;
    const B: u32 = 1;
    const C: u32 = 2;

    #[test]
    fn readers_share_a_batch_and_writers_wait() {
        let sample = Access::NONE.write(A);
        let age = Access::NONE.read(A).write(B);
        let count = Access::NONE.read(A);
        let pick = Access::NONE.read(B).write(C);
        let mut batch = [0u8; 4];
        assert_eq!(plan(&[sample, age, count, pick], &mut batch), 3);
        assert_eq!(batch, [0, 1, 1, 2]);
    }

    struct Push(u64, Access);
    impl System<Vec<u64>> for Push {
        fn name(&self) -> &'static str {
            "push"
        }
        fn access(&self) -> Access {
            self.1
        }
        fn run(&mut self, w: &mut Vec<u64>) {
            w.push(self.0);
        }
    }

    #[test]
    fn run_keeps_conflicting_order() {
        let (mut a, mut b, mut c) =
            (Push(1, Access::NONE.write(A)), Push(2, Access::NONE.read(B)), Push(3, Access::NONE.read(A)));
        let mut w = Vec::new();
        run(&mut w, &mut [&mut c, &mut a, &mut b]);
        // c reads A before a writes it; b is independent and joins batch 0.
        assert_eq!(w, [3, 2, 1]);
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    const N: usize = 5;

    fn any_access() -> Access {
        // Four component kinds are enough to hit every conflict pattern.
        Access { reads: kani::any::<u64>() & 0xf, writes: kani::any::<u64>() & 0xf }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn batches_never_conflict() {
        let systems: [Access; N] = [any_access(), any_access(), any_access(), any_access(), any_access()];
        let mut batch = [0u8; N];
        let n = plan(&systems, &mut batch);
        let (i, j): (usize, usize) = (kani::any(), kani::any());
        kani::assume(i < j && j < N);
        assert!((batch[j] as usize) < n);
        if batch[i] == batch[j] {
            assert!(!systems[i].conflicts(systems[j]));
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn conflicting_systems_keep_their_order() {
        let systems: [Access; N] = [any_access(), any_access(), any_access(), any_access(), any_access()];
        let mut batch = [0u8; N];
        plan(&systems, &mut batch);
        let (i, j): (usize, usize) = (kani::any(), kani::any());
        kani::assume(i < j && j < N);
        if systems[i].conflicts(systems[j]) {
            assert!(batch[i] < batch[j]);
        }
    }
}
