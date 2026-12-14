// SPDX-License-Identifier: MPL-2.0
//! Physical frame allocator: one bit per 4 KiB frame, 1 = in use.
//!
//! Invariants (checked by the tests below):
//! * `free_count` equals the number of clear bits for covered frames;
//! * `alloc` never returns a frame that is in use, and marks it in use;
//! * `free` of a frame that is not in use is refused (double free), so a
//!   bug cannot hand the same frame to two owners (spec invariant I2).

/// Index of a 4 KiB physical frame (physical address / 4096).
pub type FrameNumber = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    /// The frame lies outside the range this allocator covers.
    OutOfRange,
    /// The frame was already free.
    DoubleFree,
}

pub struct FrameBitmap<'a> {
    words: &'a mut [u64],
    /// Number of frames covered, starting at frame 0.
    frames: u64,
    free: u64,
    /// Word index to start the next search at.
    hint: usize,
}

impl<'a> FrameBitmap<'a> {
    /// Words of storage needed to cover `frames` frames.
    pub const fn words_needed(frames: u64) -> usize {
        frames.div_ceil(64) as usize
    }

    /// Creates an allocator covering frames `[0, frames)`, all in use.
    /// `storage` must hold at least `words_needed(frames)` words.
    pub fn new(storage: &'a mut [u64], frames: u64) -> FrameBitmap<'a> {
        let words = &mut storage[..Self::words_needed(frames)];
        words.fill(u64::MAX);
        FrameBitmap { words, frames, free: 0, hint: 0 }
    }

    pub fn frames(&self) -> u64 {
        self.frames
    }

    pub fn free_count(&self) -> u64 {
        self.free
    }

    pub fn is_free(&self, f: FrameNumber) -> bool {
        f < self.frames && self.words[(f / 64) as usize] & (1 << (f % 64)) == 0
    }

    /// Marks `[start, start + count)` free. Frames beyond the covered range
    /// are ignored; frames already free stay free.
    pub fn release_range(&mut self, start: FrameNumber, count: u64) {
        let end = start.saturating_add(count).min(self.frames);
        for f in start..end {
            let (w, b) = ((f / 64) as usize, f % 64);
            if self.words[w] & (1 << b) != 0 {
                self.words[w] &= !(1 << b);
                self.free += 1;
            }
        }
        self.hint = 0;
    }

    /// Marks `[start, start + count)` in use, whatever its state.
    pub fn reserve_range(&mut self, start: FrameNumber, count: u64) {
        let end = start.saturating_add(count).min(self.frames);
        for f in start..end {
            let (w, b) = ((f / 64) as usize, f % 64);
            if self.words[w] & (1 << b) == 0 {
                self.words[w] |= 1 << b;
                self.free -= 1;
            }
        }
    }

    /// Takes one free frame, lowest-addressed after the search hint.
    pub fn alloc(&mut self) -> Option<FrameNumber> {
        if self.free == 0 {
            return None;
        }
        let n = self.words.len();
        for i in 0..n {
            let w = (self.hint + i) % n;
            let word = self.words[w];
            if word != u64::MAX {
                let b = (!word).trailing_zeros() as u64;
                let f = w as u64 * 64 + b;
                if f >= self.frames {
                    continue; // padding bits in the last word stay set
                }
                self.words[w] |= 1 << b;
                self.free -= 1;
                self.hint = w;
                return Some(f);
            }
        }
        None
    }

    /// Length of the longest run of free frames.
    pub fn largest_run(&self) -> u64 {
        let (mut best, mut run) = (0, 0);
        for f in 0..self.frames {
            if self.is_free(f) {
                run += 1;
                best = best.max(run);
            } else {
                run = 0;
            }
        }
        best
    }

    /// Takes `count` consecutive free frames, lowest address first.
    pub fn alloc_range(&mut self, count: u64) -> Option<FrameNumber> {
        if count == 0 || count > self.free {
            return None;
        }
        let mut run = 0;
        for f in 0..self.frames {
            if self.is_free(f) {
                run += 1;
                if run == count {
                    let start = f + 1 - count;
                    self.reserve_range(start, count);
                    return Some(start);
                }
            } else {
                run = 0;
            }
        }
        None
    }

    /// Returns a frame to the pool.
    pub fn free(&mut self, f: FrameNumber) -> Result<(), FrameError> {
        if f >= self.frames {
            return Err(FrameError::OutOfRange);
        }
        let (w, b) = ((f / 64) as usize, f % 64);
        if self.words[w] & (1 << b) == 0 {
            return Err(FrameError::DoubleFree);
        }
        self.words[w] &= !(1 << b);
        self.free += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count_free(b: &FrameBitmap) -> u64 {
        (0..b.frames()).filter(|&f| b.is_free(f)).count() as u64
    }

    #[test]
    fn starts_full_and_releases() {
        let mut s = [0u64; 4];
        let mut b = FrameBitmap::new(&mut s, 200);
        assert_eq!(b.free_count(), 0);
        assert_eq!(b.alloc(), None);
        b.release_range(10, 5);
        b.release_range(12, 10); // overlaps: counted once
        assert_eq!(b.free_count(), 12);
        assert_eq!(count_free(&b), 12);
        b.release_range(190, 100); // clipped to the covered range
        assert_eq!(b.free_count(), 22);
    }

    #[test]
    fn alloc_is_unique_until_exhausted() {
        let mut s = [0u64; 2];
        let mut b = FrameBitmap::new(&mut s, 100);
        b.release_range(0, 100);
        let mut seen = [false; 100];
        for _ in 0..100 {
            let f = b.alloc().unwrap() as usize;
            assert!(!seen[f], "frame {f} handed out twice");
            seen[f] = true;
        }
        assert_eq!(b.alloc(), None, "padding bits must never be allocated");
        assert_eq!(b.free_count(), 0);
    }

    #[test]
    fn free_and_double_free() {
        let mut s = [0u64; 1];
        let mut b = FrameBitmap::new(&mut s, 64);
        b.release_range(5, 1);
        let f = b.alloc().unwrap();
        assert_eq!(f, 5);
        assert_eq!(b.free(f), Ok(()));
        assert_eq!(b.free(f), Err(FrameError::DoubleFree));
        assert_eq!(b.free(64), Err(FrameError::OutOfRange));
        assert_eq!(b.free_count(), 1);
    }

    #[test]
    fn alloc_range_finds_runs() {
        let mut s = [0u64; 2];
        let mut b = FrameBitmap::new(&mut s, 128);
        b.release_range(3, 2);
        b.release_range(10, 6);
        assert_eq!(b.alloc_range(3), Some(10));
        assert_eq!(b.alloc_range(3), Some(13));
        assert_eq!(b.alloc_range(3), None);
        assert_eq!(b.alloc_range(2), Some(3));
        assert_eq!(b.free_count(), 0);
    }

    #[test]
    fn reserve_takes_frames_out() {
        let mut s = [0u64; 2];
        let mut b = FrameBitmap::new(&mut s, 128);
        b.release_range(0, 128);
        b.reserve_range(0, 127);
        assert_eq!(b.alloc(), Some(127));
        assert_eq!(b.alloc(), None);
        assert_eq!(count_free(&b), b.free_count());
    }

    #[test]
    fn random_sequence_matches_model() {
        // Deterministic pseudo-random walk, checked against a plain array
        // model of "in use" after every step.
        let mut s = [0u64; 3];
        let mut b = FrameBitmap::new(&mut s, 150);
        let mut used = [true; 150];
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        for _ in 0..20_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let f = x % 150;
            match (x >> 32) % 4 {
                0 => match b.alloc() {
                    Some(a) => {
                        assert!(!used[a as usize], "allocated a used frame");
                        used[a as usize] = true;
                    }
                    None => assert!(used.iter().all(|&u| u)),
                },
                1 => {
                    assert_eq!(b.free(f).is_ok(), used[f as usize]);
                    used[f as usize] = false;
                }
                2 => {
                    b.release_range(f, 3);
                    for g in f..(f + 3).min(150) {
                        used[g as usize] = false;
                    }
                }
                _ => {
                    b.reserve_range(f, 2);
                    for g in f..(f + 2).min(150) {
                        used[g as usize] = true;
                    }
                }
            }
            for g in 0..150 {
                assert_eq!(b.is_free(g), !used[g as usize]);
            }
            assert_eq!(count_free(&b), b.free_count());
        }
    }
}

/// Bounded model checks (`cargo kani`): for every bitmap of up to 16
/// frames and every released range, allocation and freeing behave.
#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    #[kani::unwind(18)]
    fn alloc_free_are_exact() {
        let mut storage = [0u64; 1];
        let frames: u64 = kani::any();
        kani::assume(frames > 0 && frames <= 16);
        let mut b = FrameBitmap::new(&mut storage, frames);
        let start: u64 = kani::any();
        let count: u64 = kani::any();
        kani::assume(start < 16 && count <= 16);
        b.release_range(start, count);
        let before = b.free_count();
        assert!(before <= frames);
        match b.alloc() {
            Some(f) => {
                assert!(f < frames, "allocated beyond the covered range");
                assert!(!b.is_free(f));
                assert!(b.free_count() == before - 1);
                assert!(b.free(f) == Ok(()));
                assert!(b.free(f) == Err(FrameError::DoubleFree));
                assert!(b.free_count() == before);
            }
            None => assert!(before == 0, "alloc failed with free frames"),
        }
    }
}
