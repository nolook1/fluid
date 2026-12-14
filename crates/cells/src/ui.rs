// SPDX-License-Identifier: MPL-2.0
//! The native UI toolkit (Phase 10): drawing into a window's surface, a
//! font, and a few widgets. Small on purpose; no allocation.
//!
//! The font is the substrate boot console's own 5x7 font (drawn for
//! fluid by hand), scaled by two: a glyph cell is 12x18 pixels.

/// Glyphs for ASCII 0x20..=0x7e: seven rows of five bits, top row first,
/// the high bit on the left.
#[rustfmt::skip]
pub const FONT: [[u8; 7]; 95] = [
    [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000],
    [0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00000, 0b00100],
    [0b01010, 0b01010, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000],
    [0b01010, 0b11111, 0b01010, 0b01010, 0b11111, 0b01010, 0b00000],
    [0b00100, 0b01111, 0b10100, 0b01110, 0b00101, 0b11110, 0b00100],
    [0b11001, 0b11010, 0b00010, 0b00100, 0b01000, 0b01011, 0b10011],
    [0b01100, 0b10010, 0b10100, 0b01000, 0b10101, 0b10010, 0b01101],
    [0b00100, 0b00100, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000],
    [0b00010, 0b00100, 0b01000, 0b01000, 0b01000, 0b00100, 0b00010],
    [0b01000, 0b00100, 0b00010, 0b00010, 0b00010, 0b00100, 0b01000],
    [0b00000, 0b00100, 0b10101, 0b01110, 0b10101, 0b00100, 0b00000],
    [0b00000, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00000],
    [0b00000, 0b00000, 0b00000, 0b00000, 0b00110, 0b00010, 0b00100],
    [0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000],
    [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b01100, 0b01100],
    [0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000],
    [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
    [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
    [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b01000, 0b11111],
    [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
    [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
    [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
    [0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
    [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
    [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
    [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100],
    [0b00000, 0b01100, 0b01100, 0b00000, 0b01100, 0b01100, 0b00000],
    [0b00000, 0b01100, 0b01100, 0b00000, 0b01100, 0b00100, 0b01000],
    [0b00010, 0b00100, 0b01000, 0b10000, 0b01000, 0b00100, 0b00010],
    [0b00000, 0b00000, 0b11111, 0b00000, 0b11111, 0b00000, 0b00000],
    [0b01000, 0b00100, 0b00010, 0b00001, 0b00010, 0b00100, 0b01000],
    [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b00000, 0b00100],
    [0b01110, 0b10001, 0b10111, 0b10101, 0b10111, 0b10000, 0b01110],
    [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
    [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
    [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110],
    [0b11110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11110],
    [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
    [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
    [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01111],
    [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
    [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
    [0b00111, 0b00010, 0b00010, 0b00010, 0b00010, 0b10010, 0b01100],
    [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
    [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
    [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
    [0b10001, 0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001],
    [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
    [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
    [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
    [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
    [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
    [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
    [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
    [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
    [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b10101, 0b01010],
    [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
    [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
    [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111],
    [0b01110, 0b01000, 0b01000, 0b01000, 0b01000, 0b01000, 0b01110],
    [0b10000, 0b01000, 0b01000, 0b00100, 0b00010, 0b00010, 0b00001],
    [0b01110, 0b00010, 0b00010, 0b00010, 0b00010, 0b00010, 0b01110],
    [0b00100, 0b01010, 0b10001, 0b00000, 0b00000, 0b00000, 0b00000],
    [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b11111],
    [0b01000, 0b00100, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000],
    [0b00000, 0b00000, 0b01110, 0b00001, 0b01111, 0b10001, 0b01111],
    [0b10000, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b11110],
    [0b00000, 0b00000, 0b01110, 0b10000, 0b10000, 0b10001, 0b01110],
    [0b00001, 0b00001, 0b01111, 0b10001, 0b10001, 0b10001, 0b01111],
    [0b00000, 0b00000, 0b01110, 0b10001, 0b11111, 0b10000, 0b01110],
    [0b00110, 0b01001, 0b01000, 0b11100, 0b01000, 0b01000, 0b01000],
    [0b00000, 0b01111, 0b10001, 0b10001, 0b01111, 0b00001, 0b01110],
    [0b10000, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b10001],
    [0b00100, 0b00000, 0b01100, 0b00100, 0b00100, 0b00100, 0b01110],
    [0b00010, 0b00000, 0b00110, 0b00010, 0b00010, 0b10010, 0b01100],
    [0b10000, 0b10000, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010],
    [0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
    [0b00000, 0b00000, 0b11010, 0b10101, 0b10101, 0b10101, 0b10101],
    [0b00000, 0b00000, 0b11110, 0b10001, 0b10001, 0b10001, 0b10001],
    [0b00000, 0b00000, 0b01110, 0b10001, 0b10001, 0b10001, 0b01110],
    [0b00000, 0b00000, 0b11110, 0b10001, 0b11110, 0b10000, 0b10000],
    [0b00000, 0b00000, 0b01111, 0b10001, 0b01111, 0b00001, 0b00001],
    [0b00000, 0b00000, 0b10110, 0b11001, 0b10000, 0b10000, 0b10000],
    [0b00000, 0b00000, 0b01111, 0b10000, 0b01110, 0b00001, 0b11110],
    [0b01000, 0b01000, 0b11100, 0b01000, 0b01000, 0b01001, 0b00110],
    [0b00000, 0b00000, 0b10001, 0b10001, 0b10001, 0b10011, 0b01101],
    [0b00000, 0b00000, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
    [0b00000, 0b00000, 0b10001, 0b10001, 0b10101, 0b10101, 0b01010],
    [0b00000, 0b00000, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001],
    [0b00000, 0b00000, 0b10001, 0b10001, 0b01111, 0b00001, 0b01110],
    [0b00000, 0b00000, 0b11111, 0b00010, 0b00100, 0b01000, 0b11111],
    [0b00011, 0b00100, 0b00100, 0b01000, 0b00100, 0b00100, 0b00011],
    [0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
    [0b11000, 0b00100, 0b00100, 0b00010, 0b00100, 0b00100, 0b11000],
    [0b00000, 0b00000, 0b01000, 0b10101, 0b00010, 0b00000, 0b00000]
];

/// Glyph cell at scale 2, with spacing.
pub const CHAR_W: u32 = 12;
pub const CHAR_H: u32 = 18;

pub const BG: u32 = 0x00f4_f1ea;
pub const FG: u32 = 0x0022_2630;
pub const ACCENT: u32 = 0x0035_6ad8;
pub const MUTED: u32 = 0x0080_8890;
pub const BUTTON: u32 = 0x00dd_e3ec;

/// A rectangle of 32-bit pixels with rows `w` pixels apart.
pub struct Surface {
    pub px: *mut u32,
    pub w: u32,
    pub h: u32,
}

impl Surface {
    /// # Safety
    /// `px` must point at `w * h` writable pixels that live as long as
    /// the surface.
    pub const unsafe fn new(px: *mut u32, w: u32, h: u32) -> Surface {
        Surface { px, w, h }
    }

    pub fn fill(&mut self, x: u32, y: u32, w: u32, h: u32, rgb: u32) {
        for yy in y..(y.saturating_add(h)).min(self.h) {
            for xx in x..(x.saturating_add(w)).min(self.w) {
                // SAFETY: inside the surface (bounds above).
                unsafe { *self.px.add((yy * self.w + xx) as usize) = rgb };
            }
        }
    }

    pub fn frame(&mut self, x: u32, y: u32, w: u32, h: u32, rgb: u32) {
        self.fill(x, y, w, 1, rgb);
        self.fill(x, y + h - 1, w, 1, rgb);
        self.fill(x, y, 1, h, rgb);
        self.fill(x + w - 1, y, 1, h, rgb);
    }

    /// Draws one glyph at scale `s` (glyph cell `6s x 9s`).
    pub fn glyph(&mut self, x: u32, y: u32, b: u8, rgb: u32, s: u32) {
        let g = match b {
            0x20..=0x7e => &FONT[usize::from(b - 0x20)],
            _ => &FONT[usize::from(b'?' - 0x20)],
        };
        for (row, bits) in g.iter().enumerate() {
            for col in 0..5 {
                if bits & (0x10 >> col) != 0 {
                    self.fill(x + col * s, y + row as u32 * s, s, s, rgb);
                }
            }
        }
    }

    /// Draws text at scale 2; returns the x after it.
    pub fn text(&mut self, x: u32, y: u32, t: &[u8], rgb: u32) -> u32 {
        let mut x = x;
        for &b in t {
            self.glyph(x, y + 2, b, rgb, 2);
            x += CHAR_W;
        }
        x
    }

    /// Draws a number in decimal; returns the x after it.
    pub fn number(&mut self, x: u32, y: u32, mut n: u64, rgb: u32) -> u32 {
        let mut d = [0u8; 20];
        let mut i = d.len();
        loop {
            i -= 1;
            d[i] = b'0' + (n % 10) as u8;
            n /= 10;
            if n == 0 {
                break;
            }
        }
        self.text(x, y, &d[i..], rgb)
    }
}

/// A push button.
pub struct Button {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub label: &'static [u8],
}

impl Button {
    pub fn draw(&self, s: &mut Surface) {
        s.fill(self.x, self.y, self.w, self.h, BUTTON);
        s.frame(self.x, self.y, self.w, self.h, MUTED);
        let tw = self.label.len() as u32 * CHAR_W;
        s.text(self.x + self.w.saturating_sub(tw) / 2, self.y + self.h.saturating_sub(CHAR_H) / 2, self.label, FG);
    }

    pub fn hit(&self, x: u32, y: u32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

/// Editable text, wrapped to a box. `N` bytes at most.
pub struct TextArea<const N: usize> {
    pub buf: [u8; N],
    pub len: usize,
}

impl<const N: usize> Default for TextArea<N> {
    fn default() -> Self {
        TextArea { buf: [0; N], len: 0 }
    }
}

impl<const N: usize> TextArea<N> {
    /// Applies a key (a character, 8 backspace, 10 enter). Returns
    /// whether the text changed.
    pub fn key(&mut self, c: u8) -> bool {
        match c {
            8 if self.len > 0 => {
                self.len -= 1;
                true
            }
            10 | 0x20..=0x7e if self.len < N => {
                self.buf[self.len] = c;
                self.len += 1;
                true
            }
            _ => false,
        }
    }

    pub fn text(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    /// Draws the text in the box, wrapped by characters, with a caret.
    pub fn draw(&self, s: &mut Surface, x: u32, y: u32, w: u32, h: u32) {
        s.fill(x, y, w, h, 0x00ff_ffff);
        s.frame(x, y, w, h, MUTED);
        let cols = ((w.saturating_sub(8)) / CHAR_W).max(1);
        let rows = (h.saturating_sub(8)) / CHAR_H;
        let (mut col, mut row) = (0u32, 0u32);
        for &c in self.text() {
            if c == 10 || col == cols {
                col = 0;
                row += 1;
                if c == 10 {
                    continue;
                }
            }
            if row >= rows {
                break;
            }
            s.glyph(x + 4 + col * CHAR_W, y + 4 + row * CHAR_H + 2, c, FG, 2);
            col += 1;
        }
        if row < rows {
            s.fill(x + 4 + col * CHAR_W, y + 4 + row * CHAR_H, 2, CHAR_H - 2, ACCENT);
        }
    }
}
