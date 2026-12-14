// SPDX-License-Identifier: MPL-2.0
//! Digests of component state and deterministic replay.
//!
//! A policy cell records each step's input and the digest of its world
//! after the step. [`replay`] starts from a snapshot (a copy of the world),
//! feeds the same inputs through the same step function and compares
//! digests, so a policy decision can be reproduced and checked offline.
//! The digest is FNV-1a over 64-bit words: fast and good enough to spot a
//! divergence, not a cryptographic hash.

use crate::{Column, Entity};

#[derive(Clone, Copy, Debug)]
pub struct Digest(u64);

impl Default for Digest {
    fn default() -> Self {
        Self::new()
    }
}

impl Digest {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    pub const fn new() -> Self {
        Digest(Self::OFFSET)
    }

    pub fn word(&mut self, w: u64) -> &mut Self {
        for b in w.to_le_bytes() {
            self.0 = (self.0 ^ b as u64).wrapping_mul(Self::PRIME);
        }
        self
    }

    pub const fn finish(&self) -> u64 {
        self.0
    }
}

/// State that can be folded into a digest.
pub trait Record {
    fn record(&self, d: &mut Digest);
}

macro_rules! record_int {
    ($($t:ty),*) => {$(
        impl Record for $t {
            fn record(&self, d: &mut Digest) {
                d.word(*self as u64);
            }
        }
    )*};
}
record_int!(u8, u16, u32, u64, usize, bool);

impl Record for Entity {
    fn record(&self, d: &mut Digest) {
        d.word((self.generation() as u64) << 32 | self.index() as u64);
    }
}

impl<T: Copy + Record, const N: usize> Record for Column<T, N> {
    /// Length, then each (owner, value) in storage order.
    fn record(&self, d: &mut Digest) {
        d.word(self.len() as u64);
        for (e, v) in self.iter() {
            e.record(d);
            v.record(d);
        }
    }
}

/// Runs `step` over `inputs` from a copy of `start` and checks the world's
/// digest after each step against `expected`. Returns the final world, or
/// the index of the first step that differs.
pub fn replay<W: Clone, I>(
    start: &W,
    inputs: &[I],
    expected: &[u64],
    mut step: impl FnMut(&mut W, &I),
    digest: impl Fn(&W) -> u64,
) -> Result<W, usize> {
    let mut w = start.clone();
    for (k, input) in inputs.iter().enumerate() {
        step(&mut w, input);
        if expected.get(k) != Some(&digest(&w)) {
            return Err(k);
        }
    }
    Ok(w)
}

/// A bounded record of (input, digest after) pairs. When full it keeps the
/// first `N`: replay needs a prefix from the snapshot, not the newest steps.
pub struct Journal<I: Copy, const N: usize> {
    inputs: [I; N],
    digests: [u64; N],
    len: usize,
    dropped: u64,
}

impl<I: Copy, const N: usize> Journal<I, N> {
    pub const fn new(fill: I) -> Self {
        Journal { inputs: [fill; N], digests: [0; N], len: 0, dropped: 0 }
    }

    pub fn record(&mut self, input: I, digest: u64) {
        if self.len < N {
            self.inputs[self.len] = input;
            self.digests[self.len] = digest;
            self.len += 1;
        } else {
            self.dropped += 1;
        }
    }

    pub fn inputs(&self) -> &[I] {
        &self.inputs[..self.len]
    }

    pub fn digests(&self) -> &[u64] {
        &self.digests[..self.len]
    }

    pub fn is_full(&self) -> bool {
        self.len == N
    }

    /// Starts over (after taking a new snapshot).
    pub fn clear(&mut self) {
        self.len = 0;
        self.dropped = 0;
    }

    /// Steps not recorded because the journal was full.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone)]
    struct W(Column<u64, 4>, crate::Entities<4>);

    fn step(w: &mut W, x: &u64) {
        let e = w.1.spawn().unwrap_or_else(|| {
            let first = w.1.iter().next().unwrap();
            w.0.remove(first);
            w.1.despawn(first);
            w.1.spawn().unwrap()
        });
        w.0.insert(e, *x).unwrap();
    }

    fn digest(w: &W) -> u64 {
        let mut d = Digest::new();
        w.0.record(&mut d);
        d.finish()
    }

    #[test]
    fn replay_reproduces_and_spots_divergence() {
        let start = W(Column::new(0), crate::Entities::new());
        let mut live = start.clone();
        let mut j = Journal::<u64, 8>::new(0);
        for x in [5, 6, 7, 8, 9, 10] {
            step(&mut live, &x);
            j.record(x, digest(&live));
        }
        let end = replay(&start, j.inputs(), j.digests(), step, digest).ok().unwrap();
        assert_eq!(digest(&end), digest(&live));
        // A different step function diverges at the first differing step.
        let r = replay(&start, j.inputs(), j.digests(), |w, x| step(w, &(x + (*x == 7) as u64)), digest);
        assert_eq!(r.err(), Some(2));
    }
}
