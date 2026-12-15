// SPDX-License-Identifier: MPL-2.0
//! The native UI toolkit: drawing into a window's surface, anti-aliased
//! text from the build-time font atlases (`crate::font`), a theme, and
//! widgets. Small on purpose: no allocation, no retained widget tree.
//! An app owns its widgets as plain values, draws them when something
//! changed, and passes them the events its window receives.

pub use crate::font::{Face, MONO, SANS, SANS_BOLD, SANS_LARGE};

/// A rectangle in pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect { x, y, w, h }
    }
    pub fn has(self, x: i32, y: i32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
    pub fn and(self, o: Rect) -> Option<Rect> {
        let (x0, y0) = (self.x.max(o.x), self.y.max(o.y));
        let (x1, y1) = ((self.x + self.w).min(o.x + o.w), (self.y + self.h).min(o.y + o.h));
        (x0 < x1 && y0 < y1).then_some(Rect { x: x0, y: y0, w: x1 - x0, h: y1 - y0 })
    }
    pub fn union(self, o: Rect) -> Rect {
        let (x0, y0) = (self.x.min(o.x), self.y.min(o.y));
        let (x1, y1) = ((self.x + self.w).max(o.x + o.w), (self.y + self.h).max(o.y + o.h));
        Rect { x: x0, y: y0, w: x1 - x0, h: y1 - y0 }
    }
    /// The rectangle shrunk by `d` on every side.
    pub fn inset(self, d: i32) -> Rect {
        Rect { x: self.x + d, y: self.y + d, w: (self.w - 2 * d).max(0), h: (self.h - 2 * d).max(0) }
    }
}

/// Colours of one look. Pixels are 0x00RRGGBB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Theme {
    /// Window background, and panels (toolbars, sidebars) on it.
    pub bg: u32,
    pub panel: u32,
    pub text: u32,
    pub muted: u32,
    pub accent: u32,
    /// Text on the accent colour.
    pub on_accent: u32,
    pub border: u32,
    /// Inside text fields and lists.
    pub field: u32,
    pub selection: u32,
    pub hover: u32,
    pub button: u32,
    pub pressed: u32,
}

pub const LIGHT: Theme = Theme {
    bg: 0x00f6_f6f8,
    panel: 0x00ec_edf1,
    text: 0x001d_2129,
    muted: 0x006b_7280,
    accent: 0x0030_63d9,
    on_accent: 0x00ff_ffff,
    border: 0x00cf_d3da,
    field: 0x00ff_ffff,
    selection: 0x00d4_e2fb,
    hover: 0x00e4_e8f0,
    button: 0x00ff_ffff,
    pressed: 0x00d5_dae3,
};

pub const DARK: Theme = Theme {
    bg: 0x0021_242b,
    panel: 0x0029_2d35,
    text: 0x00e6_e8ec,
    muted: 0x0096_9ca8,
    accent: 0x005b_8cf0,
    on_accent: 0x00ff_ffff,
    border: 0x003d_424d,
    field: 0x0018_1a1f,
    selection: 0x0034_4a75,
    hover: 0x0031_3640,
    button: 0x0030_343d,
    pressed: 0x003b_404b,
};

/// `src` over `dst` with coverage `a` (0..=255).
#[inline]
pub fn mix(dst: u32, src: u32, a: u32) -> u32 {
    if a >= 255 {
        return src;
    }
    let ch = |s: u32| {
        let (d, c) = ((dst >> s) & 0xff, (src >> s) & 0xff);
        ((c * a + d * (255 - a) + 127) / 255) << s
    };
    ch(16) | ch(8) | ch(0)
}

/// A rectangle of 32-bit pixels with rows `w` pixels apart, and a clip
/// rectangle that every drawing call stays inside.
pub struct Surface {
    pub px: *mut u32,
    pub w: u32,
    pub h: u32,
    pub clip: Rect,
}

impl Surface {
    /// # Safety
    /// Every pixel inside the clip (row `y`, column `x` at
    /// `px + y * w + x`) must be writable for as long as the surface
    /// lives: with the full clip, `px` points at `w * h` pixels. A
    /// surface may stand for a strip of a larger one (`px` then lies
    /// before its buffer), provided its clip stays inside the strip.
    pub const unsafe fn new(px: *mut u32, w: u32, h: u32) -> Surface {
        Surface { px, w, h, clip: Rect { x: 0, y: 0, w: w as i32, h: h as i32 } }
    }

    pub fn bounds(&self) -> Rect {
        Rect::new(0, 0, self.w as i32, self.h as i32)
    }

    /// Limits drawing to `r` (within the surface) until [`Surface::unclip`].
    pub fn clip_to(&mut self, r: Rect) {
        self.clip = r.and(self.bounds()).unwrap_or_default();
    }
    pub fn unclip(&mut self) {
        self.clip = self.bounds();
    }

    #[inline]
    fn at(&self, x: i32, y: i32) -> Option<*mut u32> {
        // SAFETY (for callers that dereference): inside the clip, which
        // lies inside the surface's w * h pixels.
        self.clip.has(x, y).then(|| self.px.wrapping_add((y as u32 * self.w + x as u32) as usize))
    }

    pub fn get(&self, x: i32, y: i32) -> u32 {
        // SAFETY: `at` returns only pixels inside the surface.
        self.at(x, y).map_or(0, |p| unsafe { core::ptr::read_volatile(p) })
    }

    #[inline]
    pub fn put(&mut self, x: i32, y: i32, rgb: u32) {
        if let Some(p) = self.at(x, y) {
            // SAFETY: inside the surface (see `at`).
            unsafe { core::ptr::write_volatile(p, rgb) }
        }
    }

    /// Blends `rgb` into one pixel with coverage `a`.
    #[inline]
    pub fn blend(&mut self, x: i32, y: i32, rgb: u32, a: u32) {
        if a == 0 {
            return;
        }
        if let Some(p) = self.at(x, y) {
            // SAFETY: inside the surface (see `at`).
            unsafe { core::ptr::write_volatile(p, mix(core::ptr::read_volatile(p), rgb, a)) }
        }
    }

    pub fn fill(&mut self, r: Rect, rgb: u32) {
        let Some(r) = r.and(self.clip) else { return };
        for y in r.y..r.y + r.h {
            let row = self.px.wrapping_add((y as u32 * self.w + r.x as u32) as usize);
            // SAFETY: the span lies inside the clip, inside the surface's
            // pixels, which only this cell writes; a plain fill (not
            // volatile) lets it run as wide stores. Whoever reads the
            // surface (the compositor) does so while this cell does not
            // run (see `Surface::new`).
            unsafe { core::slice::from_raw_parts_mut(row, r.w as usize) }.fill(rgb);
        }
    }

    /// Blends `rgb` over a rectangle with coverage `a`.
    pub fn shade(&mut self, r: Rect, rgb: u32, a: u32) {
        let Some(r) = r.and(self.clip) else { return };
        for y in r.y..r.y + r.h {
            for x in r.x..r.x + r.w {
                self.blend(x, y, rgb, a);
            }
        }
    }

    /// A one-pixel outline.
    pub fn frame(&mut self, r: Rect, rgb: u32) {
        self.fill(Rect::new(r.x, r.y, r.w, 1), rgb);
        self.fill(Rect::new(r.x, r.y + r.h - 1, r.w, 1), rgb);
        self.fill(Rect::new(r.x, r.y, 1, r.h), rgb);
        self.fill(Rect::new(r.x + r.w - 1, r.y, 1, r.h), rgb);
    }

    /// A filled rectangle with anti-aliased corners of radius `rad`.
    pub fn round(&mut self, r: Rect, rad: i32, rgb: u32) {
        let rad = rad.min(r.w / 2).min(r.h / 2).max(0);
        if rad == 0 {
            return self.fill(r, rgb);
        }
        self.fill(Rect::new(r.x, r.y + rad, r.w, r.h - 2 * rad), rgb);
        for dy in 0..rad {
            // Distance from the corner's centre, at this row's middle.
            let fy = rad as f32 - dy as f32 - 0.5;
            let mut inner = 0;
            for dx in 0..rad {
                let fx = rad as f32 - dx as f32 - 0.5;
                let d = sqrt(fx * fx + fy * fy);
                let a = ((rad as f32 - d + 0.5).clamp(0.0, 1.0) * 255.0) as u32;
                if a == 255 {
                    inner = dx;
                    break;
                }
                for (x, y) in [
                    (r.x + dx, r.y + dy),
                    (r.x + r.w - 1 - dx, r.y + dy),
                    (r.x + dx, r.y + r.h - 1 - dy),
                    (r.x + r.w - 1 - dx, r.y + r.h - 1 - dy),
                ] {
                    self.blend(x, y, rgb, a);
                }
                inner = dx + 1;
            }
            self.fill(Rect::new(r.x + inner, r.y + dy, r.w - 2 * inner, 1), rgb);
            self.fill(Rect::new(r.x + inner, r.y + r.h - 1 - dy, r.w - 2 * inner, 1), rgb);
        }
    }

    /// A rounded rectangle with a one-pixel border.
    pub fn round_border(&mut self, r: Rect, rad: i32, border: u32, fill: u32) {
        self.round(r, rad, border);
        self.round(r.inset(1), (rad - 1).max(0), fill);
    }

    /// Draws `t` with its line box's top at `y`; returns the x after it.
    pub fn text(&mut self, f: &Face, x: i32, y: i32, t: &str, rgb: u32) -> i32 {
        let base = y + i32::from(f.ascent);
        // In 1/64 pixels, signed: text may start left of the surface.
        let mut pen = x.saturating_mul(64);
        for c in t.chars() {
            let g = f.glyph(c);
            let gx = (pen + 32) >> 6;
            let gx = gx + i32::from(g.x);
            let gy = base + i32::from(g.y);
            if gx < self.clip.x + self.clip.w && gx + i32::from(g.w) > self.clip.x {
                for row in 0..u32::from(g.h) {
                    for (col, &a) in f.row(g, row).iter().enumerate() {
                        self.blend(gx + col as i32, gy + row as i32, rgb, u32::from(a));
                    }
                }
            }
            pen = pen.saturating_add(i32::from(g.adv));
        }
        (pen + 32) >> 6
    }

    /// Draws `t` cut to `w` pixels, with an ellipsis if it was cut.
    pub fn text_fit(&mut self, f: &Face, x: i32, y: i32, t: &str, w: i32, rgb: u32) -> i32 {
        if f.width(t) as i32 <= w {
            return self.text(f, x, y, t, rgb);
        }
        let dots = f.width("\u{2026}") as i32;
        let n = f.fit(t, (w - dots).max(0) as u32);
        let x = self.text(f, x, y, &t[..n], rgb);
        self.text(f, x, y, "\u{2026}", rgb)
    }

    /// Draws `t` centred in `r`.
    pub fn text_center(&mut self, f: &Face, r: Rect, t: &str, rgb: u32) {
        let w = f.width(t) as i32;
        self.text(f, r.x + (r.w - w) / 2, r.y + (r.h - i32::from(f.line)) / 2, t, rgb);
    }

    /// Draws a number in decimal; returns the x after it.
    pub fn number(&mut self, f: &Face, x: i32, y: i32, n: u64, rgb: u32) -> i32 {
        let mut b = [0u8; 20];
        self.text(f, x, y, fmt_u64(n, &mut b), rgb)
    }
}

/// `n` in decimal, in `buf`.
pub fn fmt_u64(mut n: u64, buf: &mut [u8; 20]) -> &str {
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    core::str::from_utf8(&buf[i..]).unwrap_or("?")
}

/// Square root by Newton's method (no `std`, and IR cells have no
/// floating-point square-root instruction to rely on).
pub fn sqrt(v: f32) -> f32 {
    if v <= 0.0 {
        return 0.0;
    }
    let mut x = if v > 1.0 { v / 2.0 } else { 1.0 };
    for _ in 0..12 {
        x = 0.5 * (x + v / x);
    }
    x
}

/// A push button.
#[derive(Clone, Copy, Debug)]
pub struct Button {
    pub r: Rect,
    pub label: &'static str,
    /// Drawn in the accent colour (the default action).
    pub primary: bool,
}

impl Button {
    pub const fn new(r: Rect, label: &'static str) -> Button {
        Button { r, label, primary: false }
    }
    pub fn draw(&self, s: &mut Surface, t: &Theme, hover: bool, pressed: bool) {
        let (fill, text, border) = match (self.primary, pressed, hover) {
            (true, true, _) => (mix(t.accent, 0, 40), t.on_accent, t.accent),
            (true, false, true) => (mix(t.accent, 0x00ff_ffff, 30), t.on_accent, t.accent),
            (true, false, false) => (t.accent, t.on_accent, t.accent),
            (false, true, _) => (t.pressed, t.text, t.border),
            (false, false, true) => (t.hover, t.text, t.border),
            (false, false, false) => (t.button, t.text, t.border),
        };
        s.round_border(self.r, 6, border, fill);
        s.text_center(&SANS, self.r, self.label, text);
    }
    pub fn hit(&self, x: i32, y: i32) -> bool {
        self.r.has(x, y)
    }
    /// Whether a release at (`x`, `y`) clicks it: the press that started
    /// at `press` must have started on it too, so dragging onto a button
    /// does not press it.
    pub fn clicked(&self, press: (i32, i32), x: i32, y: i32) -> bool {
        self.hit(press.0, press.1) && self.hit(x, y)
    }
}

/// An on/off switch.
pub fn toggle(s: &mut Surface, t: &Theme, r: Rect, on: bool) {
    let track = Rect::new(r.x, r.y + (r.h - 20) / 2, 36, 20);
    s.round(track, 10, if on { t.accent } else { t.border });
    let knob = Rect::new(if on { track.x + 18 } else { track.x + 2 }, track.y + 2, 16, 16);
    s.round(knob, 8, 0x00ff_ffff);
}

/// Key codes of [`crate::window::Event::Key`] (Linux evdev codes, which
/// virtio input uses too).
pub mod key {
    pub const ESC: u16 = 1;
    pub const BACKSPACE: u16 = 14;
    pub const TAB: u16 = 15;
    pub const ENTER: u16 = 28;
    pub const HOME: u16 = 102;
    pub const UP: u16 = 103;
    pub const PAGE_UP: u16 = 104;
    pub const LEFT: u16 = 105;
    pub const RIGHT: u16 = 106;
    pub const END: u16 = 107;
    pub const DOWN: u16 = 108;
    pub const PAGE_DOWN: u16 = 109;
    pub const DELETE: u16 = 111;
    /// Modifier bits.
    pub const SHIFT: u16 = 1;
    pub const CTRL: u16 = 2;
    pub const ALT: u16 = 4;
}

/// The start of the character before byte `i` of `t`.
fn prev_char(t: &[u8], i: usize) -> usize {
    let mut j = i.saturating_sub(1);
    while j > 0 && t[j] & 0xc0 == 0x80 {
        j -= 1;
    }
    j
}

/// The start of the character after byte `i` of `t`.
fn next_char(t: &[u8], i: usize) -> usize {
    let mut j = (i + 1).min(t.len());
    while j < t.len() && t[j] & 0xc0 == 0x80 {
        j += 1;
    }
    j
}

/// Editable UTF-8 text of at most `N` bytes, with a caret: the buffer
/// behind [`TextField`] and [`Editor`].
pub struct Text<const N: usize> {
    pub buf: [u8; N],
    pub len: usize,
    /// Byte offset of the caret, always on a character boundary.
    pub caret: usize,
}

impl<const N: usize> Default for Text<N> {
    fn default() -> Self {
        Text { buf: [0; N], len: 0, caret: 0 }
    }
}

impl<const N: usize> Text<N> {
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
    pub fn bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
    pub fn clear(&mut self) {
        self.len = 0;
        self.caret = 0;
    }
    /// Replaces the text with `t` (cut at a character boundary if it does
    /// not fit), caret at the end.
    pub fn set(&mut self, t: &str) {
        let mut n = t.len().min(N);
        while !t.is_char_boundary(n) {
            n -= 1;
        }
        self.buf[..n].copy_from_slice(&t.as_bytes()[..n]);
        self.len = n;
        self.caret = n;
    }
    /// Inserts `c` at the caret; false if it does not fit.
    pub fn insert(&mut self, c: char) -> bool {
        let mut b = [0u8; 4];
        let s = c.encode_utf8(&mut b).as_bytes();
        if self.len + s.len() > N {
            return false;
        }
        self.buf.copy_within(self.caret..self.len, self.caret + s.len());
        self.buf[self.caret..self.caret + s.len()].copy_from_slice(s);
        self.len += s.len();
        self.caret += s.len();
        true
    }
    pub fn backspace(&mut self) -> bool {
        if self.caret == 0 {
            return false;
        }
        let p = prev_char(self.bytes(), self.caret);
        self.buf.copy_within(self.caret..self.len, p);
        self.len -= self.caret - p;
        self.caret = p;
        true
    }
    pub fn delete(&mut self) -> bool {
        if self.caret >= self.len {
            return false;
        }
        let n = next_char(self.bytes(), self.caret);
        self.buf.copy_within(n..self.len, self.caret);
        self.len -= n - self.caret;
        true
    }
    pub fn left(&mut self) -> bool {
        let p = prev_char(self.bytes(), self.caret);
        let moved = p != self.caret;
        self.caret = p;
        moved
    }
    pub fn right(&mut self) -> bool {
        let n = next_char(self.bytes(), self.caret);
        let moved = n != self.caret;
        self.caret = n;
        moved
    }
    /// Start and end of the logical line the caret is on.
    fn line_bounds(&self) -> (usize, usize) {
        let b = self.bytes();
        let start = b[..self.caret].iter().rposition(|&c| c == b'\n').map_or(0, |i| i + 1);
        let end = b[self.caret..].iter().position(|&c| c == b'\n').map_or(self.len, |i| self.caret + i);
        (start, end)
    }
    /// The editing keys common to one-line and multi-line text.
    pub fn edit_key(&mut self, ch: Option<char>, code: u16) -> bool {
        match code {
            key::BACKSPACE => self.backspace(),
            key::DELETE => self.delete(),
            key::LEFT => self.left(),
            key::RIGHT => self.right(),
            key::HOME => {
                self.caret = self.line_bounds().0;
                true
            }
            key::END => {
                self.caret = self.line_bounds().1;
                true
            }
            _ => match ch {
                Some(c) if c >= ' ' && c != '\u{7f}' => self.insert(c),
                _ => false,
            },
        }
    }
}

/// A one-line text field.
pub struct TextField<const N: usize> {
    pub text: Text<N>,
    /// Pixels scrolled off to the left, to keep the caret in view.
    scroll: i32,
}

impl<const N: usize> Default for TextField<N> {
    fn default() -> Self {
        TextField { text: Text::default(), scroll: 0 }
    }
}

impl<const N: usize> TextField<N> {
    /// Applies a key; returns whether anything changed.
    pub fn key(&mut self, ch: Option<char>, code: u16) -> bool {
        if code == key::ENTER || code == key::TAB {
            return false;
        }
        self.text.edit_key(ch, code)
    }

    /// Places the caret at a click `x` pixels into the field `r`.
    pub fn click(&mut self, r: Rect, x: i32) {
        let into = (x - r.x - 8 + self.scroll).max(0) as u32;
        self.text.caret = SANS.index_at(self.text.as_str(), into);
    }

    pub fn draw(&mut self, s: &mut Surface, t: &Theme, r: Rect, focused: bool, placeholder: &str) {
        s.round_border(r, 6, if focused { t.accent } else { t.border }, t.field);
        let inner = Rect::new(r.x + 8, r.y, r.w - 16, r.h);
        let y = r.y + (r.h - i32::from(SANS.line)) / 2;
        let at = SANS.width(&self.text.as_str()[..self.text.caret]) as i32;
        if at - self.scroll > inner.w - 2 {
            self.scroll = at - inner.w + 2;
        }
        if at < self.scroll {
            self.scroll = at;
        }
        s.clip_to(inner);
        if self.text.len == 0 && !focused {
            s.text(&SANS, inner.x, y, placeholder, t.muted);
        }
        s.text(&SANS, inner.x - self.scroll, y, self.text.as_str(), t.text);
        if focused {
            s.fill(Rect::new(inner.x + at - self.scroll, y + 1, 1, i32::from(SANS.line) - 2), t.accent);
        }
        s.unclip();
    }
}

/// Lines of `t` wrapped to `w` pixels in face `f`: calls `line(start,
/// end)` for each visual line (byte offsets; `end` excludes the newline).
/// Wraps after the last space that fits, or inside a word longer than
/// the line.
pub fn wrap(f: &Face, t: &str, w: u32, mut line: impl FnMut(usize, usize) -> bool) {
    let b = t.as_bytes();
    let mut start = 0;
    loop {
        let end = b[start..].iter().position(|&c| c == b'\n').map_or(b.len(), |i| start + i);
        let mut s = start;
        // One logical line, perhaps several visual ones.
        loop {
            let fit = s + f.fit(&t[s..end], w);
            if fit >= end {
                if !line(s, end) {
                    return;
                }
                break;
            }
            let cut = match b[s..fit].iter().rposition(|&c| c == b' ') {
                Some(i) if i > 0 => s + i + 1,
                _ if fit > s => fit,
                _ => next_char(b, s),
            };
            if !line(s, cut) {
                return;
            }
            s = cut;
        }
        if end >= b.len() {
            return;
        }
        start = end + 1;
    }
}

/// Multi-line text with a caret, wrapped to its box and scrolled to keep
/// the caret in view.
pub struct Editor<const N: usize> {
    pub text: Text<N>,
    /// First visual line shown.
    pub top: usize,
    pub face: &'static Face,
    /// Pixel x the caret keeps when moving up and down.
    want_x: Option<i32>,
}

impl<const N: usize> Default for Editor<N> {
    fn default() -> Self {
        Editor { text: Text::default(), top: 0, face: &SANS, want_x: None }
    }
}

const PAD: i32 = 8;

impl<const N: usize> Editor<N> {
    /// (visual line of the caret, its x in pixels, visual lines in all).
    fn caret_pos(&self, w: u32) -> (usize, i32, usize) {
        let t = self.text.as_str();
        let (mut n, mut at, mut x) = (0, 0, 0);
        let caret = self.text.caret;
        wrap(self.face, t, w, |s, e| {
            // The caret belongs to this line if it is inside it, or at its
            // end and the line ends in a newline or the text ends there.
            if caret >= s && (caret < e || (caret == e && (e == t.len() || t.as_bytes()[e] == b'\n'))) {
                at = n;
                x = self.face.width(&t[s..caret]) as i32;
            }
            n += 1;
            true
        });
        (at, x, n.max(1))
    }

    /// The byte offset nearest to pixel `x` on visual line `line`.
    fn offset_at(&self, w: u32, line: usize, x: i32) -> usize {
        let t = self.text.as_str();
        let (mut n, mut found) = (0, None);
        wrap(self.face, t, w, |s, e| {
            if n == line {
                let mut at = s + self.face.index_at(&t[s..e], x.max(0) as u32);
                // The end of a line that wraps is the start of the next
                // one: stay on this line, before its last character.
                if at == e && e > s && e < t.len() && t.as_bytes()[e] != b'\n' {
                    at -= 1;
                    while !t.is_char_boundary(at) {
                        at -= 1;
                    }
                }
                found = Some(at);
                return false;
            }
            n += 1;
            true
        });
        found.unwrap_or(t.len())
    }

    fn rows(&self, r: Rect) -> usize {
        ((r.h - 2 * PAD) / i32::from(self.face.line)).max(1) as usize
    }

    fn width(r: Rect) -> u32 {
        (r.w - 2 * PAD - 10).max(8) as u32
    }

    /// Applies a key in the editor's box `r`; returns whether to redraw.
    pub fn key(&mut self, r: Rect, ch: Option<char>, code: u16) -> bool {
        let w = Self::width(r);
        let changed = match code {
            key::UP | key::DOWN | key::PAGE_UP | key::PAGE_DOWN => {
                let (line, x, lines) = self.caret_pos(w);
                let x = *self.want_x.get_or_insert(x);
                let rows = self.rows(r);
                let to = match code {
                    key::UP => line.checked_sub(1),
                    key::DOWN => (line + 1 < lines).then_some(line + 1),
                    key::PAGE_UP => Some(line.saturating_sub(rows)),
                    _ => Some((line + rows).min(lines - 1)),
                };
                if let Some(to) = to {
                    self.text.caret = self.offset_at(w, to, x);
                }
                self.scroll_to_caret(r);
                return true;
            }
            key::ENTER => self.text.insert('\n'),
            key::TAB => {
                let mut changed = false;
                for _ in 0..4 {
                    changed |= self.text.insert(' ');
                }
                changed
            }
            _ => self.text.edit_key(ch, code),
        };
        self.want_x = None;
        self.scroll_to_caret(r);
        changed
    }

    /// Scrolls by `lines` (the wheel); returns whether it moved.
    pub fn scroll(&mut self, r: Rect, lines: i32) -> bool {
        let (_, _, total) = self.caret_pos(Self::width(r));
        let max = total.saturating_sub(self.rows(r));
        let to = (self.top as i32 + lines).clamp(0, max as i32) as usize;
        let moved = to != self.top;
        self.top = to;
        moved
    }

    pub fn scroll_to_caret(&mut self, r: Rect) {
        let (line, _, _) = self.caret_pos(Self::width(r));
        let rows = self.rows(r);
        if line < self.top {
            self.top = line;
        } else if line >= self.top + rows {
            self.top = line + 1 - rows;
        }
    }

    /// Places the caret at a click in the box `r`.
    pub fn click(&mut self, r: Rect, x: i32, y: i32) {
        let line = self.top + ((y - r.y - PAD).max(0) / i32::from(self.face.line)) as usize;
        self.text.caret = self.offset_at(Self::width(r), line, x - r.x - PAD);
        self.want_x = None;
    }

    pub fn draw(&self, s: &mut Surface, t: &Theme, r: Rect, focused: bool) {
        s.fill(r, t.field);
        let w = Self::width(r);
        let rows = self.rows(r);
        let lh = i32::from(self.face.line);
        let text = self.text.as_str();
        let (caret_line, caret_x, total) = self.caret_pos(w);
        let inner = Rect::new(r.x + PAD, r.y + PAD, w as i32 + 2, r.h - 2 * PAD);
        s.clip_to(inner);
        let mut n = 0;
        wrap(self.face, text, w, |a, b| {
            if n >= self.top + rows {
                return false;
            }
            if n >= self.top {
                let y = inner.y + (n - self.top) as i32 * lh;
                s.text(self.face, inner.x, y, &text[a..b], t.text);
            }
            n += 1;
            true
        });
        if focused && caret_line >= self.top && caret_line < self.top + rows {
            let y = inner.y + (caret_line - self.top) as i32 * lh;
            s.fill(Rect::new(inner.x + caret_x, y + 1, 1, lh - 2), t.accent);
        }
        s.unclip();
        scrollbar(s, t, Rect::new(r.x + r.w - 8, r.y + 4, 4, r.h - 8), self.top, rows, total);
    }
}

/// A thin scroll bar in `r` for `shown` of `total` rows from `top`;
/// nothing if everything is shown.
pub fn scrollbar(s: &mut Surface, t: &Theme, r: Rect, top: usize, shown: usize, total: usize) {
    if total <= shown || r.h <= 0 {
        return;
    }
    let h = (r.h as usize * shown / total).max(16) as i32;
    let y = r.y + ((r.h - h) as usize * top / (total - shown).max(1)) as i32;
    s.round(Rect::new(r.x, y.min(r.y + r.h - h), r.w, h), r.w / 2, t.border);
}

/// A scrolling list of rows; the app draws each row.
#[derive(Clone, Copy, Debug)]
pub struct List {
    pub r: Rect,
    pub count: usize,
    pub selected: Option<usize>,
    pub top: usize,
    pub row_h: i32,
}

impl List {
    pub const fn new(r: Rect, row_h: i32) -> List {
        List { r, count: 0, selected: None, top: 0, row_h }
    }

    pub fn rows(&self) -> usize {
        (self.r.h / self.row_h).max(1) as usize
    }

    /// The row at a point, if any.
    pub fn hit(&self, x: i32, y: i32) -> Option<usize> {
        if !self.r.has(x, y) {
            return None;
        }
        let i = self.top + ((y - self.r.y) / self.row_h) as usize;
        (i < self.count).then_some(i)
    }

    pub fn scroll(&mut self, lines: i32) -> bool {
        let max = self.count.saturating_sub(self.rows());
        let to = (self.top as i32 + lines).clamp(0, max as i32) as usize;
        let moved = to != self.top;
        self.top = to;
        moved
    }

    /// Keeps the selection in view.
    pub fn show_selected(&mut self) {
        if let Some(i) = self.selected {
            if i < self.top {
                self.top = i;
            } else if i >= self.top + self.rows() {
                self.top = i + 1 - self.rows();
            }
        }
        self.top = self.top.min(self.count.saturating_sub(self.rows()));
    }

    /// Up, down, home, end, page keys move the selection; returns whether
    /// it moved.
    pub fn key(&mut self, code: u16) -> bool {
        if self.count == 0 {
            return false;
        }
        let last = self.count - 1;
        let cur = self.selected;
        let to = match (code, cur) {
            (key::UP, Some(i)) => i.saturating_sub(1),
            (key::DOWN, Some(i)) => (i + 1).min(last),
            (key::UP | key::DOWN, None) => 0,
            (key::HOME, _) => 0,
            (key::END, _) => last,
            (key::PAGE_UP, c) => c.unwrap_or(0).saturating_sub(self.rows()),
            (key::PAGE_DOWN, c) => (c.unwrap_or(0) + self.rows()).min(last),
            _ => return false,
        };
        self.selected = Some(to);
        self.show_selected();
        cur != self.selected
    }

    /// Draws the background, then `row(surface, index, rect, selected)`
    /// for each visible row, then the scroll bar.
    pub fn draw(
        &self,
        s: &mut Surface,
        t: &Theme,
        hover: Option<usize>,
        mut row: impl FnMut(&mut Surface, usize, Rect, bool),
    ) {
        s.fill(self.r, t.field);
        s.clip_to(self.r);
        for k in 0..self.rows() {
            let i = self.top + k;
            if i >= self.count {
                break;
            }
            let rr = Rect::new(self.r.x, self.r.y + k as i32 * self.row_h, self.r.w, self.row_h);
            let sel = self.selected == Some(i);
            if sel {
                s.fill(rr, t.selection);
            } else if hover == Some(i) {
                s.fill(rr, t.hover);
            }
            row(s, i, rr, sel);
        }
        s.unclip();
        let sb = Rect::new(self.r.x + self.r.w - 7, self.r.y + 3, 4, self.r.h - 6);
        scrollbar(s, t, sb, self.top, self.rows(), self.count);
    }
}
