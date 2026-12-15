// SPDX-License-Identifier: MPL-2.0
//! Fonts for the desktop, made on the build machine.
//!
//! [`Font`] reads the parts of a TrueType file that outlines need (the
//! table directory, `head`, `hhea`, `maxp`, `hmtx`, `cmap` formats 4 and
//! 12, `loca` and `glyf`, simple and composite glyphs). [`raster`] turns
//! an outline into 8-bit coverage by exact signed-area accumulation, and
//! [`atlas`] does that for every character the desktop draws at one size,
//! for the toolkit to blend at run time.
//!
//! The point of doing this here is that no font parser runs inside
//! fluid: font files are a classic attack surface, and the running system
//! only ever sees fixed-size coverage tables built from fonts we ship.
//! Every read below is bounds-checked anyway and a malformed font is an
//! error, not a panic, so a bad file fails the build cleanly.
//!
//! Written for fluid from the TrueType specification; no code is taken
//! from other rasterisers.

use std::fmt::Write as _;

pub type Result<T> = std::result::Result<T, String>;

fn u16_at(d: &[u8], at: usize) -> Result<u16> {
    d.get(at..at + 2)
        .map(|b| u16::from_be_bytes([b[0], b[1]]))
        .ok_or_else(|| format!("font: read past the end at {at}"))
}
fn i16_at(d: &[u8], at: usize) -> Result<i16> {
    u16_at(d, at).map(|v| v as i16)
}
fn u32_at(d: &[u8], at: usize) -> Result<u32> {
    d.get(at..at + 4)
        .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or_else(|| format!("font: read past the end at {at}"))
}
fn u8_at(d: &[u8], at: usize) -> Result<u8> {
    d.get(at).copied().ok_or_else(|| format!("font: read past the end at {at}"))
}

/// A TrueType font, borrowed from its file's bytes.
pub struct Font<'a> {
    data: &'a [u8],
    pub units_per_em: u16,
    pub ascender: i16,
    pub descender: i16,
    pub line_gap: i16,
    long_loca: bool,
    glyphs: u16,
    hmetrics: u16,
    hmtx: usize,
    loca: usize,
    glyf: (usize, usize),
    cmap: (usize, u16),
}

/// One point of an outline, in font units, y up.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    pub x: f32,
    pub y: f32,
}

/// A closed contour: on-curve and off-curve points in order (TrueType's
/// quadratic B-splines, with implied on-curve midpoints).
#[derive(Clone, Debug, Default)]
pub struct Contour {
    pub points: Vec<(Point, bool)>,
}

impl<'a> Font<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Font<'a>> {
        let tables = u16_at(data, 4)? as usize;
        let find = |tag: &[u8; 4]| -> Result<(usize, usize)> {
            for i in 0..tables {
                let e = 12 + 16 * i;
                if data.get(e..e + 4) == Some(&tag[..]) {
                    let (off, len) = (u32_at(data, e + 8)? as usize, u32_at(data, e + 12)? as usize);
                    if off.checked_add(len).is_none_or(|end| end > data.len()) {
                        return Err(format!("font: table {} out of the file", String::from_utf8_lossy(tag)));
                    }
                    return Ok((off, len));
                }
            }
            Err(format!("font: no {} table", String::from_utf8_lossy(tag)))
        };
        let head = find(b"head")?.0;
        let hhea = find(b"hhea")?.0;
        let maxp = find(b"maxp")?.0;
        let font = Font {
            data,
            units_per_em: u16_at(data, head + 18)?,
            long_loca: i16_at(data, head + 50)? == 1,
            ascender: i16_at(data, hhea + 4)?,
            descender: i16_at(data, hhea + 6)?,
            line_gap: i16_at(data, hhea + 8)?,
            hmetrics: u16_at(data, hhea + 34)?,
            glyphs: u16_at(data, maxp + 4)?,
            hmtx: find(b"hmtx")?.0,
            loca: find(b"loca")?.0,
            glyf: find(b"glyf")?,
            cmap: Self::pick_cmap(data, find(b"cmap")?.0)?,
        };
        if font.units_per_em == 0 || font.hmetrics == 0 {
            return Err("font: bad head or hhea".into());
        }
        Ok(font)
    }

    /// The best Unicode subtable: format 12 (full repertoire), else 4.
    fn pick_cmap(d: &[u8], cmap: usize) -> Result<(usize, u16)> {
        let n = u16_at(d, cmap + 2)? as usize;
        let mut best: Option<(usize, u16)> = None;
        for i in 0..n {
            let rec = cmap + 4 + 8 * i;
            let (platform, encoding) = (u16_at(d, rec)?, u16_at(d, rec + 2)?);
            let at = cmap + u32_at(d, rec + 4)? as usize;
            let format = u16_at(d, at)?;
            let unicode = platform == 0 || (platform == 3 && (encoding == 1 || encoding == 10));
            if unicode && (format == 12 || (format == 4 && best.is_none())) {
                best = Some((at, format));
            }
        }
        best.ok_or_else(|| "font: no Unicode cmap".into())
    }

    /// The glyph for character `c`, or 0 (the missing glyph).
    pub fn glyph_index(&self, c: u32) -> Result<u16> {
        let d = self.data;
        let (at, format) = self.cmap;
        if format == 12 {
            let groups = u32_at(d, at + 12)? as usize;
            for g in 0..groups {
                let e = at + 16 + 12 * g;
                let (start, end, first) = (u32_at(d, e)?, u32_at(d, e + 4)?, u32_at(d, e + 8)?);
                if (start..=end).contains(&c) {
                    return Ok((first + (c - start)) as u16);
                }
            }
            return Ok(0);
        }
        if c > 0xffff {
            return Ok(0);
        }
        let segs = u16_at(d, at + 6)? as usize / 2;
        let ends = at + 14;
        let starts = ends + 2 * segs + 2;
        let deltas = starts + 2 * segs;
        let ranges = deltas + 2 * segs;
        for s in 0..segs {
            let end = u32::from(u16_at(d, ends + 2 * s)?);
            if c > end {
                continue;
            }
            let start = u32::from(u16_at(d, starts + 2 * s)?);
            if c < start {
                return Ok(0);
            }
            let delta = u16_at(d, deltas + 2 * s)?;
            let range = u16_at(d, ranges + 2 * s)? as usize;
            if range == 0 {
                return Ok((c as u16).wrapping_add(delta));
            }
            let g = u16_at(d, ranges + 2 * s + range + 2 * (c - start) as usize)?;
            return Ok(if g == 0 { 0 } else { g.wrapping_add(delta) });
        }
        Ok(0)
    }

    /// Advance width of glyph `g`, in font units.
    pub fn advance(&self, g: u16) -> Result<u16> {
        let i = g.min(self.hmetrics - 1) as usize;
        u16_at(self.data, self.hmtx + 4 * i)
    }

    fn glyph_range(&self, g: u16) -> Result<(usize, usize)> {
        if g >= self.glyphs {
            return Err(format!("font: glyph {g} out of range"));
        }
        let g = g as usize;
        let (a, b) = if self.long_loca {
            (u32_at(self.data, self.loca + 4 * g)? as usize, u32_at(self.data, self.loca + 4 * g + 4)? as usize)
        } else {
            (2 * u16_at(self.data, self.loca + 2 * g)? as usize, 2 * u16_at(self.data, self.loca + 2 * g + 2)? as usize)
        };
        if a > b || b > self.glyf.1 {
            return Err(format!("font: glyph {g} outside glyf"));
        }
        Ok((self.glyf.0 + a, self.glyf.0 + b))
    }

    /// Glyph `g`'s contours, in font units.
    pub fn outline(&self, g: u16) -> Result<Vec<Contour>> {
        let mut out = Vec::new();
        self.outline_into(g, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0], 0, &mut out)?;
        Ok(out)
    }

    /// Appends glyph `g`'s contours, transformed by `m` (a, b, c, d, e, f:
    /// x' = a x + c y + e, y' = b x + d y + f).
    fn outline_into(&self, g: u16, m: [f32; 6], depth: u32, out: &mut Vec<Contour>) -> Result<()> {
        if depth > 8 {
            return Err("font: composite glyphs nested too deep".into());
        }
        let d = self.data;
        let (at, end) = self.glyph_range(g)?;
        if at == end {
            return Ok(()); // empty, e.g. the space
        }
        let contours = i16_at(d, at)?;
        let tf = |x: f32, y: f32| Point { x: m[0] * x + m[2] * y + m[4], y: m[1] * x + m[3] * y + m[5] };
        if contours >= 0 {
            let n = contours as usize;
            let mut ends = Vec::with_capacity(n);
            for i in 0..n {
                ends.push(u16_at(d, at + 10 + 2 * i)? as usize);
            }
            let points = ends.last().map_or(0, |e| e + 1);
            let ins = u16_at(d, at + 10 + 2 * n)? as usize;
            let mut p = at + 12 + 2 * n + ins;
            let mut flags = Vec::with_capacity(points);
            while flags.len() < points {
                let f = u8_at(d, p)?;
                p += 1;
                flags.push(f);
                if f & 8 != 0 {
                    let r = u8_at(d, p)?;
                    p += 1;
                    for _ in 0..r {
                        flags.push(f);
                    }
                }
            }
            flags.truncate(points);
            let mut coord = |short: u8, same: u8| -> Result<Vec<i32>> {
                let mut v = 0i32;
                let mut cs = Vec::with_capacity(points);
                for &f in &flags {
                    if f & short != 0 {
                        let dv = i32::from(u8_at(d, p)?);
                        p += 1;
                        v += if f & same != 0 { dv } else { -dv };
                    } else if f & same == 0 {
                        v += i32::from(i16_at(d, p)?);
                        p += 2;
                    }
                    cs.push(v);
                }
                Ok(cs)
            };
            let xs = coord(2, 16)?;
            let ys = coord(4, 32)?;
            let mut first = 0;
            for &e in &ends {
                if e < first || e >= points {
                    return Err("font: bad contour end".into());
                }
                let c = Contour {
                    points: (first..=e).map(|i| (tf(xs[i] as f32, ys[i] as f32), flags[i] & 1 != 0)).collect(),
                };
                out.push(c);
                first = e + 1;
            }
            return Ok(());
        }
        // A composite: components, each a glyph with an offset and maybe a
        // scale.
        let mut p = at + 10;
        loop {
            let flags = u16_at(d, p)?;
            let child = u16_at(d, p + 2)?;
            p += 4;
            let (dx, dy) = if flags & 1 != 0 {
                let v = (f32::from(i16_at(d, p)?), f32::from(i16_at(d, p + 2)?));
                p += 4;
                v
            } else {
                let v = (f32::from(u8_at(d, p)? as i8), f32::from(u8_at(d, p + 1)? as i8));
                p += 2;
                v
            };
            if flags & 2 == 0 {
                return Err("font: composite glyphs that match points are not supported".into());
            }
            let f2 = |at: usize| -> Result<f32> { Ok(f32::from(i16_at(d, at)?) / 16384.0) };
            let (a, b, c, dd) = if flags & 8 != 0 {
                let s = f2(p)?;
                p += 2;
                (s, 0.0, 0.0, s)
            } else if flags & 0x40 != 0 {
                let v = (f2(p)?, 0.0, 0.0, f2(p + 2)?);
                p += 4;
                v
            } else if flags & 0x80 != 0 {
                let v = (f2(p)?, f2(p + 2)?, f2(p + 4)?, f2(p + 6)?);
                p += 8;
                v
            } else {
                (1.0, 0.0, 0.0, 1.0)
            };
            // Child transform, then ours.
            let cm = [
                m[0] * a + m[2] * b,
                m[1] * a + m[3] * b,
                m[0] * c + m[2] * dd,
                m[1] * c + m[3] * dd,
                m[0] * dx + m[2] * dy + m[4],
                m[1] * dx + m[3] * dy + m[5],
            ];
            self.outline_into(child, cm, depth + 1, out)?;
            if flags & 0x20 == 0 {
                return Ok(());
            }
        }
    }
}

/// A line segment in pixel space (y down).
#[derive(Clone, Copy, Debug)]
pub struct Line {
    pub a: Point,
    pub b: Point,
}

/// Turns contours (font units, y up) into line segments in pixel space
/// (y down), scaled by `s` and shifted by (`dx`, `dy`). Curves are split
/// until each piece is within about a twentieth of a pixel.
pub fn flatten(contours: &[Contour], s: f32, dx: f32, dy: f32) -> Vec<Line> {
    let px = |p: Point| Point { x: p.x * s + dx, y: -p.y * s + dy };
    let mid = |a: Point, b: Point| Point { x: (a.x + b.x) / 2.0, y: (a.y + b.y) / 2.0 };
    let mut lines = Vec::new();
    for c in contours {
        let n = c.points.len();
        if n < 2 {
            continue;
        }
        // Start at an on-curve point (or the midpoint of two off-curve ones).
        let start = c.points.iter().position(|p| p.1);
        let (first, rot) = match start {
            Some(i) => (px(c.points[i].0), i),
            None => (mid(px(c.points[0].0), px(c.points[1].0)), 0),
        };
        let mut cur = first;
        let mut ctrl: Option<Point> = None;
        let emit_quad = |from: Point, ctl: Point, to: Point, lines: &mut Vec<Line>| {
            let dd = ((from.x - 2.0 * ctl.x + to.x).powi(2) + (from.y - 2.0 * ctl.y + to.y).powi(2)).sqrt();
            let steps = ((dd * 5.0).sqrt().ceil() as usize).clamp(1, 64);
            let mut prev = from;
            for k in 1..=steps {
                let t = k as f32 / steps as f32;
                let u = 1.0 - t;
                let p = Point {
                    x: u * u * from.x + 2.0 * u * t * ctl.x + t * t * to.x,
                    y: u * u * from.y + 2.0 * u * t * ctl.y + t * t * to.y,
                };
                lines.push(Line { a: prev, b: p });
                prev = p;
            }
        };
        let skip = if start.is_some() { 1 } else { 0 };
        for k in skip..=n {
            let (p, on) =
                if k == n { (first, true) } else { (px(c.points[(rot + k) % n].0), c.points[(rot + k) % n].1) };
            match (ctrl, on) {
                (None, true) => {
                    lines.push(Line { a: cur, b: p });
                    cur = p;
                }
                (None, false) => ctrl = Some(p),
                (Some(q), true) => {
                    emit_quad(cur, q, p, &mut lines);
                    cur = p;
                    ctrl = None;
                }
                (Some(q), false) => {
                    let m = mid(q, p);
                    emit_quad(cur, q, m, &mut lines);
                    cur = m;
                    ctrl = Some(p);
                }
            }
        }
        if let Some(q) = ctrl {
            emit_quad(cur, q, first, &mut lines);
        }
    }
    lines
}

/// Rasterises `lines` into a `w` x `h` coverage map (0.0 to 1.0 per
/// pixel, nonzero winding approximated by the absolute accumulated area,
/// as fonts need).
///
/// Each segment is cut at every pixel row and column it crosses; each
/// piece adds its signed height to the pixel it lies in, weighted by how
/// much of that pixel lies to its right, and the rest to the next pixel.
/// A running sum along each row then gives the exact area covered.
pub fn raster(lines: &[Line], w: usize, h: usize) -> Vec<f32> {
    let mut acc = vec![0f32; (w + 2) * h];
    for l in lines {
        let (mut a, mut b) = (l.a, l.b);
        if a.y == b.y {
            continue;
        }
        let dir = if a.y < b.y { 1.0 } else { -1.0 };
        if a.y > b.y {
            core::mem::swap(&mut a, &mut b);
        }
        let dxdy = (b.x - a.x) / (b.y - a.y);
        let y0 = a.y.max(0.0);
        let y1 = b.y.min(h as f32);
        let mut row = y0.floor() as usize;
        while (row as f32) < y1 && row < h {
            let ya = y0.max(row as f32);
            let yb = y1.min(row as f32 + 1.0);
            if yb > ya {
                let xa = a.x + (ya - a.y) * dxdy;
                let xb = a.x + (yb - a.y) * dxdy;
                cell_piece(&mut acc[row * (w + 2)..(row + 1) * (w + 2)], xa, xb, (yb - ya) * dir);
            }
            row += 1;
        }
    }
    let mut out = vec![0f32; w * h];
    for y in 0..h {
        let mut sum = 0.0;
        for x in 0..w {
            sum += acc[y * (w + 2) + x];
            out[y * w + x] = sum.abs().min(1.0);
        }
    }
    out
}

/// One row's piece of a segment, from x `xa` to `xb`, `dy` high (signed),
/// split at pixel columns.
fn cell_piece(row: &mut [f32], xa: f32, xb: f32, dy: f32) {
    let w = row.len() - 2;
    let clampx = |x: f32| x.clamp(0.0, w as f32);
    let (xa, xb) = (clampx(xa), clampx(xb));
    let (lo, hi) = if xa < xb { (xa, xb) } else { (xb, xa) };
    if hi - lo < 1e-6 || lo.floor() == hi.floor() || hi == lo.floor() + 1.0 {
        let c = lo.floor() as usize;
        let xm = (xa + xb) / 2.0 - c as f32;
        row[c] += dy * (1.0 - xm);
        row[c + 1] += dy * xm;
        return;
    }
    // Split at each column boundary between lo and hi, in proportion of dy.
    let total = hi - lo;
    let mut x = lo;
    while x < hi {
        let next = (x.floor() + 1.0).min(hi);
        let part = dy * (next - x) / total;
        let c = x.floor() as usize;
        let xm = (x + next) / 2.0 - c as f32;
        row[c] += part * (1.0 - xm);
        row[(c + 1).min(w + 1)] += part * xm;
        x = next;
    }
}

/// One rasterised character.
#[derive(Clone, Debug, PartialEq)]
pub struct Glyph {
    /// Advance in 1/64 pixel.
    pub adv: u16,
    /// Left edge of the bitmap from the pen, and its top from the
    /// baseline (negative: above), in pixels.
    pub x: i8,
    pub y: i8,
    pub w: u8,
    pub h: u8,
    /// Offset of its coverage bytes in the atlas.
    pub at: u32,
}

/// Every character the desktop draws at one size.
pub struct Atlas {
    pub px: u8,
    pub ascent: u8,
    pub descent: u8,
    pub line: u8,
    /// Characters beyond Latin-1, in [`Atlas::glyphs`] order after the
    /// first [`LATIN`] entries.
    pub extra: Vec<u32>,
    pub glyphs: Vec<Glyph>,
    pub coverage: Vec<u8>,
}

/// Printable ASCII (0x20..=0x7e), then 0xa0..=0xff.
pub const LATIN: usize = 95 + 96;

/// The characters an atlas holds beyond Latin-1: bullet, ellipsis, the
/// four arrows, check mark, ballot x, en and em dash, curly quotes.
pub const EXTRA: [u32; 13] =
    [0x2013, 0x2014, 0x2018, 0x2019, 0x201c, 0x201d, 0x2022, 0x2026, 0x2190, 0x2191, 0x2192, 0x2193, 0x2713];

/// Every character in atlas order.
pub fn charset() -> impl Iterator<Item = u32> {
    (0x20..=0x7e).chain(0xa0..=0xff).chain(EXTRA)
}

/// Coverage to the byte stored: a mild gamma that darkens thin stems,
/// since nothing here hints the outlines.
fn shade(c: f32, gamma: f32) -> u8 {
    (c.clamp(0.0, 1.0).powf(gamma) * 255.0 + 0.5) as u8
}

/// Rasterises every character of [`charset`] at `px` pixels per em.
pub fn atlas(font: &Font, px: f32, gamma: f32) -> Result<Atlas> {
    let s = px / f32::from(font.units_per_em);
    let ascent = (f32::from(font.ascender) * s).ceil();
    let descent = (-f32::from(font.descender) * s).ceil();
    let line = (f32::from(font.ascender - font.descender + font.line_gap) * s).ceil();
    let mut glyphs = Vec::new();
    let mut coverage = Vec::new();
    for c in charset() {
        let mut g = font.glyph_index(c)?;
        if g == 0 && c >= 0xa0 {
            g = font.glyph_index(u32::from(b'?'))?;
        }
        let adv = (f32::from(font.advance(g)?) * s * 64.0).round() as u16;
        let outline = font.outline(g)?;
        let pts = outline.iter().flat_map(|c| c.points.iter());
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for (p, _) in pts {
            x0 = x0.min(p.x * s);
            x1 = x1.max(p.x * s);
            y0 = y0.min(-p.y * s);
            y1 = y1.max(-p.y * s);
        }
        if outline.is_empty() || x0 > x1 {
            glyphs.push(Glyph { adv, x: 0, y: 0, w: 0, h: 0, at: coverage.len() as u32 });
            continue;
        }
        let (bx, by) = (x0.floor(), y0.floor());
        let w = (x1.ceil() - bx) as usize;
        let h = (y1.ceil() - by) as usize;
        if w > 255 || h > 255 || !(-128.0..128.0).contains(&bx) || !(-128.0..128.0).contains(&by) {
            return Err(format!("font: glyph for U+{c:04X} too large at {px} px"));
        }
        let lines = flatten(&outline, s, -bx, -by);
        let cov = raster(&lines, w, h);
        let at = coverage.len() as u32;
        coverage.extend(cov.iter().map(|&v| shade(v, gamma)));
        glyphs.push(Glyph { adv, x: bx as i8, y: by as i8, w: w as u8, h: h as u8, at });
    }
    Ok(Atlas {
        px: px as u8,
        ascent: ascent as u8,
        descent: descent as u8,
        line: line as u8,
        extra: EXTRA.to_vec(),
        glyphs,
        coverage,
    })
}

/// Rust source for an atlas as a `static NAME: Face`, its coverage in the
/// file `bin` (next to the generated source, read with `include_bytes!`).
pub fn emit(name: &str, a: &Atlas, bin: &str) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "pub static {name}: Face = Face {{");
    let _ = writeln!(s, "    px: {}, ascent: {}, descent: {}, line: {},", a.px, a.ascent, a.descent, a.line);
    let _ = writeln!(s, "    extra: &{:?},", a.extra);
    let _ = writeln!(s, "    coverage: include_bytes!(concat!(env!(\"OUT_DIR\"), \"/{bin}\")),");
    let _ = writeln!(s, "    glyphs: &[");
    for g in &a.glyphs {
        let _ = writeln!(
            s,
            "        Glyph {{ adv: {}, x: {}, y: {}, w: {}, h: {}, at: {} }},",
            g.adv, g.x, g.y, g.w, g.h, g.at
        );
    }
    let _ = writeln!(s, "    ],\n}};");
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn square(x0: f32, y0: f32, x1: f32, y1: f32) -> Vec<Line> {
        let p = |x, y| Point { x, y };
        vec![
            Line { a: p(x0, y0), b: p(x1, y0) },
            Line { a: p(x1, y0), b: p(x1, y1) },
            Line { a: p(x1, y1), b: p(x0, y1) },
            Line { a: p(x0, y1), b: p(x0, y0) },
        ]
    }

    #[test]
    fn coverage_of_a_square_is_its_area() {
        let cov = raster(&square(1.25, 1.5, 4.75, 3.5), 6, 5);
        let total: f32 = cov.iter().sum();
        assert!((total - 3.5 * 2.0).abs() < 1e-3, "{total}");
        // An inside pixel is fully covered; edge pixels in part.
        assert!((cov[2 * 6 + 2] - 1.0).abs() < 1e-4);
        assert!((cov[2 * 6 + 1] - 0.75).abs() < 1e-4);
        assert!((cov[6 + 2] - 0.5).abs() < 1e-4);
        assert!((cov[6 + 1] - 0.375).abs() < 1e-4);
    }

    #[test]
    fn coverage_of_a_slanted_triangle_is_its_area() {
        let p = |x, y| Point { x, y };
        let tri = [p(0.3, 0.2), p(7.6, 3.1), p(2.2, 6.9)];
        let lines: Vec<Line> = (0..3).map(|i| Line { a: tri[i], b: tri[(i + 1) % 3] }).collect();
        let cov = raster(&lines, 8, 8);
        let area =
            ((tri[1].x - tri[0].x) * (tri[2].y - tri[0].y) - (tri[2].x - tri[0].x) * (tri[1].y - tri[0].y)).abs() / 2.0;
        let total: f32 = cov.iter().sum();
        assert!((total - area).abs() < 1e-3, "{total} vs {area}");
        // Winding direction does not matter.
        let rev: Vec<Line> = lines.iter().map(|l| Line { a: l.b, b: l.a }).collect();
        assert_eq!(
            raster(&rev, 8, 8).iter().map(|v| (v * 1e4) as i32).collect::<Vec<_>>(),
            cov.iter().map(|v| (v * 1e4) as i32).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_malformed_font_is_an_error() {
        assert!(Font::parse(&[0; 8]).is_err());
        let mut f = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets/fonts/DejaVuSans.ttf")).unwrap();
        f.truncate(f.len() / 2);
        // Truncated: parsing or reading glyphs fails, never panics.
        if let Ok(font) = Font::parse(&f) {
            let _ = atlas(&font, 14.0, 1.0);
        }
    }

    #[test]
    fn dejavu_sans_reads_and_rasterises() {
        let data = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets/fonts/DejaVuSans.ttf")).unwrap();
        let f = Font::parse(&data).unwrap();
        assert_eq!(f.units_per_em, 2048);
        let a = f.glyph_index('A' as u32).unwrap();
        assert!(a != 0);
        assert_eq!(f.advance(a).unwrap(), 1401);
        // A composite (A with grave) lands where A does, plus an accent.
        let agrave = f.outline(f.glyph_index(0xc0).unwrap()).unwrap();
        assert!(agrave.len() > f.outline(a).unwrap().len());
        let at = atlas(&f, 14.0, 1.0).unwrap();
        assert_eq!(at.glyphs.len(), LATIN + EXTRA.len());
        let g = &at.glyphs[usize::from(b'H' - 0x20)];
        // H at 14 px: about 10 px tall, its top above the baseline.
        assert!(g.h >= 10 && g.h <= 12 && g.y < -9, "{g:?}");
        // Ink in the middle of the left stem.
        let row = g.h as usize / 2;
        let stem = (0..g.w as usize).map(|x| at.coverage[g.at as usize + row * g.w as usize + x]).max().unwrap();
        assert!(stem > 200);
    }
}
