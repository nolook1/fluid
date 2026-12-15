// SPDX-License-Identifier: MPL-2.0
//! The desktop's fonts: coverage atlases made on the build machine by
//! `crates/fontgen` from the DejaVu fonts in `assets/fonts` (see
//! `build.rs`). Nothing here parses a font file; a face is fixed tables
//! of 8-bit coverage, one bitmap per character, blended by the toolkit.
//!
//! Characters: printable ASCII, Latin-1 (0xa0..=0xff) and a few extras
//! (`Face::extra`); anything else draws as `?`.

/// One character: advance in 1/64 pixel, bitmap offset from the pen and
/// baseline, its size, and where its coverage starts.
#[derive(Clone, Copy, Debug)]
pub struct Glyph {
    pub adv: u16,
    pub x: i8,
    pub y: i8,
    pub w: u8,
    pub h: u8,
    pub at: u32,
}

/// One font at one size.
pub struct Face {
    /// Pixels per em, ascent and descent from the baseline, line height.
    pub px: u8,
    pub ascent: u8,
    pub descent: u8,
    pub line: u8,
    pub extra: &'static [u32],
    pub coverage: &'static [u8],
    pub glyphs: &'static [Glyph],
}

/// Entries before the extras: 95 ASCII and 96 Latin-1.
const LATIN: usize = 95 + 96;

impl Face {
    /// The glyph for `c`, or `?`'s.
    pub fn glyph(&self, c: char) -> &Glyph {
        let c = c as u32;
        let i = match c {
            0x20..=0x7e => (c - 0x20) as usize,
            0xa0..=0xff => (c - 0xa0) as usize + 95,
            _ => match self.extra.iter().position(|&e| e == c) {
                Some(k) => LATIN + k,
                None => usize::from(b'?' - 0x20),
            },
        };
        &self.glyphs[i.min(self.glyphs.len() - 1)]
    }

    /// Coverage row `row` of glyph `g`.
    pub fn row(&self, g: &Glyph, row: u32) -> &[u8] {
        let at = g.at as usize + row as usize * usize::from(g.w);
        self.coverage.get(at..at + usize::from(g.w)).unwrap_or(&[])
    }

    /// Width of `t` in pixels.
    pub fn width(&self, t: &str) -> u32 {
        let adv: u32 = t.chars().map(|c| u32::from(self.glyph(c).adv)).sum();
        (adv + 32) >> 6
    }

    /// How many bytes of `t` fit in `w` pixels.
    pub fn fit(&self, t: &str, w: u32) -> usize {
        let mut pen = 0u32;
        for (i, c) in t.char_indices() {
            pen += u32::from(self.glyph(c).adv);
            if (pen + 32) >> 6 > w {
                return i;
            }
        }
        t.len()
    }

    /// Byte offset in `t` nearest to `x` pixels from its start.
    pub fn index_at(&self, t: &str, x: u32) -> usize {
        let x64 = x << 6;
        let mut pen = 0u32;
        for (i, c) in t.char_indices() {
            let a = u32::from(self.glyph(c).adv);
            if pen + a / 2 >= x64 {
                return i;
            }
            pen += a;
        }
        t.len()
    }
}

include!(concat!(env!("OUT_DIR"), "/fonts.rs"));
