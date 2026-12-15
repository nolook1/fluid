// SPDX-License-Identifier: MPL-2.0
//! A software renderer for egui's output: textured, vertex-coloured
//! triangles with premultiplied alpha, drawn scanline by scanline into a
//! 0x00RRGGBB buffer. There is no GPU cell yet (0.5.0), so this is how
//! egui reaches the screen.
//!
//! egui anti-aliases by feathering: it adds thin triangles whose outer
//! vertices are transparent, so sampling each pixel at its centre is
//! enough. Every attribute is affine over a triangle, so each one steps
//! by a constant per pixel along a span. Triangles of one colour and one
//! texel (most of a UI: panels, frames, buttons) skip the interpolation.

use egui::epaint::{ClippedPrimitive, Primitive, Vertex};
use egui::{Color32, TextureId, TexturesDelta};
use std::collections::HashMap;

struct Texture {
    w: usize,
    h: usize,
    /// Premultiplied RGBA.
    px: Vec<Color32>,
}

#[derive(Default)]
pub struct Renderer {
    textures: HashMap<TextureId, Texture>,
}

/// A buffer of `w * h` pixels, 0x00RRGGBB.
pub struct Target<'a> {
    pub px: &'a mut [u32],
    pub w: usize,
    pub h: usize,
}

impl Renderer {
    pub fn update_textures(&mut self, delta: &TexturesDelta) {
        for (id, patches) in &delta.set {
            for d in patches {
                let egui::ImageData::Color(img) = &d.image;
                let [w, h] = img.resolution();
                match d.pos {
                    None => {
                        self.textures.insert(*id, Texture { w, h, px: img.pixels().to_vec() });
                    }
                    Some([x0, y0]) => {
                        let Some(t) = self.textures.get_mut(id) else { continue };
                        for y in 0..h.min(t.h.saturating_sub(y0)) {
                            let n = w.min(t.w.saturating_sub(x0));
                            let dst = (y0 + y) * t.w + x0;
                            t.px[dst..dst + n].copy_from_slice(&img.pixels()[y * w..y * w + n]);
                        }
                    }
                }
            }
        }
    }

    pub fn free_textures(&mut self, delta: &TexturesDelta) {
        for id in &delta.free {
            self.textures.remove(id);
        }
    }

    /// Draws `prims` (in pixels: the app runs at one pixel per point).
    pub fn paint(&self, t: &mut Target, prims: &[ClippedPrimitive]) {
        for p in prims {
            let c = p.clip_rect;
            let x0 = (c.min.x.round().max(0.0) as usize).min(t.w);
            let y0 = (c.min.y.round().max(0.0) as usize).min(t.h);
            let x1 = (c.max.x.round().max(0.0) as usize).min(t.w);
            let y1 = (c.max.y.round().max(0.0) as usize).min(t.h);
            if x0 >= x1 || y0 >= y1 {
                continue;
            }
            let clip = Clip { x0: x0 as f32, y0, x1: x1 as f32, y1 };
            match &p.primitive {
                Primitive::Mesh(m) => {
                    let Some(tex) = self.textures.get(&m.texture_id) else { continue };
                    for tri in m.indices.chunks_exact(3) {
                        let v = |i: u32| m.vertices.get(i as usize);
                        if let (Some(a), Some(b), Some(c)) = (v(tri[0]), v(tri[1]), v(tri[2])) {
                            triangle(t, &clip, tex, a, b, c);
                        }
                    }
                }
                Primitive::Clear(r) => {
                    let (rx0, ry0) = ((r.min.x.max(x0 as f32)) as usize, (r.min.y.max(y0 as f32)) as usize);
                    let (rx1, ry1) = ((r.max.x.min(x1 as f32)) as usize, (r.max.y.min(y1 as f32)) as usize);
                    for y in ry0..ry1 {
                        t.px[y * t.w + rx0..y * t.w + rx1.max(rx0)].fill(0);
                    }
                }
                Primitive::Callback(_) => {}
            }
        }
    }
}

struct Clip {
    x0: f32,
    y0: usize,
    x1: f32,
    y1: usize,
}

/// An attribute's plane over the triangle: value = a * x + b * y + c.
#[derive(Clone, Copy)]
struct Plane {
    a: f32,
    b: f32,
    c: f32,
}

impl Plane {
    fn new(p: [(f32, f32); 3], v: [f32; 3], inv_area: f32) -> Plane {
        let [(x0, y0), (x1, y1), (x2, y2)] = p;
        let a = ((v[1] - v[0]) * (y2 - y0) - (v[2] - v[0]) * (y1 - y0)) * inv_area;
        let b = ((v[2] - v[0]) * (x1 - x0) - (v[1] - v[0]) * (x2 - x0)) * inv_area;
        Plane { a, b, c: v[0] - a * x0 - b * y0 }
    }
    #[inline]
    fn at(&self, x: f32, y: f32) -> f32 {
        self.a * x + self.b * y + self.c
    }
}

#[inline]
fn texel(tex: &Texture, u: f32, v: f32) -> Color32 {
    let x = ((u * tex.w as f32) as isize).clamp(0, tex.w as isize - 1) as usize;
    let y = ((v * tex.h as f32) as isize).clamp(0, tex.h as isize - 1) as usize;
    tex.px[y * tex.w + x]
}

/// `src` (premultiplied RGBA) over `dst` (0x00RRGGBB).
#[inline]
fn over(dst: u32, [r, g, b, a]: [u8; 4]) -> u32 {
    if a == 255 {
        return u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b);
    }
    let k = 255 - u32::from(a);
    let mul = |d: u32, s: u8| (u32::from(s) + (d * k + 127) / 255).min(255);
    mul(dst >> 16 & 0xff, r) << 16 | mul(dst >> 8 & 0xff, g) << 8 | mul(dst & 0xff, b)
}

/// Premultiplied `t` tinted by premultiplied `c`.
#[inline]
fn tint(t: Color32, c: [u8; 4]) -> [u8; 4] {
    let m = |a: u8, b: u8| ((u16::from(a) * u16::from(b) + 127) / 255) as u8;
    [m(t.r(), c[0]), m(t.g(), c[1]), m(t.b(), c[2]), m(t.a(), c[3])]
}

fn triangle(t: &mut Target, clip: &Clip, tex: &Texture, a: &Vertex, b: &Vertex, c: &Vertex) {
    let p = [(a.pos.x, a.pos.y), (b.pos.x, b.pos.y), (c.pos.x, c.pos.y)];
    let area = (p[1].0 - p[0].0) * (p[2].1 - p[0].1) - (p[2].0 - p[0].0) * (p[1].1 - p[0].1);
    if area.abs() < 1e-6 || !area.is_finite() {
        return;
    }
    // Rows whose centres lie inside the triangle's height.
    let ymin = p[0].1.min(p[1].1).min(p[2].1);
    let ymax = p[0].1.max(p[1].1).max(p[2].1);
    let ys = ((ymin - 0.5).ceil().max(clip.y0 as f32)) as usize;
    let ye = ((ymax - 0.5).ceil().min(clip.y1 as f32)).max(0.0) as usize;
    if ys >= ye {
        return;
    }
    let flat = a.color == b.color && b.color == c.color;
    let solid = a.uv == b.uv && b.uv == c.uv;
    let constant = (flat && solid).then(|| tint(texel(tex, a.uv.x, a.uv.y), a.color.to_array()));
    if constant.is_some_and(|k| k[3] == 0) {
        return;
    }
    let inv = 1.0 / area;
    let plane = |f: fn(&Vertex) -> f32| Plane::new(p, [f(a), f(b), f(c)], inv);
    let (pu, pv) = (plane(|v| v.uv.x), plane(|v| v.uv.y));
    let col = [
        plane(|v| f32::from(v.color.r())),
        plane(|v| f32::from(v.color.g())),
        plane(|v| f32::from(v.color.b())),
        plane(|v| f32::from(v.color.a())),
    ];
    // The three edges, each as x = x(y) where it crosses a row.
    let edges = [(p[0], p[1]), (p[1], p[2]), (p[2], p[0])];
    for y in ys..ye {
        let yc = y as f32 + 0.5;
        let (mut xl, mut xr) = (f32::INFINITY, f32::NEG_INFINITY);
        for &((xa, ya), (xb, yb)) in &edges {
            if (ya <= yc && yc < yb) || (yb <= yc && yc < ya) {
                let x = xa + (yc - ya) * (xb - xa) / (yb - ya);
                xl = xl.min(x);
                xr = xr.max(x);
            }
        }
        if xl >= xr {
            continue;
        }
        // Pixels whose centres lie in [xl, xr).
        let xs = (xl - 0.5).ceil().max(clip.x0) as usize;
        let xe = (xr - 0.5).ceil().min(clip.x1).max(0.0) as usize;
        if xs >= xe {
            continue;
        }
        let row = &mut t.px[y * t.w + xs..y * t.w + xe];
        if let Some(k) = constant {
            if k[3] == 255 {
                row.fill(u32::from(k[0]) << 16 | u32::from(k[1]) << 8 | u32::from(k[2]));
            } else {
                for d in row {
                    *d = over(*d, k);
                }
            }
            continue;
        }
        let x = xs as f32 + 0.5;
        let (mut u, mut v) = (pu.at(x, yc), pv.at(x, yc));
        let mut k = [col[0].at(x, yc), col[1].at(x, yc), col[2].at(x, yc), col[3].at(x, yc)];
        let fixed = flat.then(|| a.color.to_array());
        let fixed_texel = solid.then(|| texel(tex, a.uv.x, a.uv.y));
        for d in row {
            let c = fixed.unwrap_or_else(|| k.map(|c| c.clamp(0.0, 255.0) as u8));
            let s = tint(fixed_texel.unwrap_or_else(|| texel(tex, u, v)), c);
            if s[3] != 0 {
                *d = over(*d, s);
            }
            u += pu.a;
            v += pv.a;
            for i in 0..4 {
                k[i] += col[i].a;
            }
        }
    }
}
