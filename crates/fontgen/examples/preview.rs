// SPDX-License-Identifier: MPL-2.0
//! Writes a PGM showing a line of text from an atlas, to look at what the
//! rasteriser makes: `cargo run -p fontgen --example preview FONT PX GAMMA OUT`.

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let data = std::fs::read(&a[1]).unwrap();
    let px: f32 = a[2].parse().unwrap();
    let gamma: f32 = a[3].parse().unwrap();
    let font = fontgen::Font::parse(&data).unwrap();
    let at = fontgen::atlas(&font, px, gamma).unwrap();
    let text = "The quick brown fox jumps over 13 lazy dogs. Files, Settings: café → ✓";
    let (w, h) = (900usize, at.line as usize + 8);
    let mut img = vec![255u8; w * h];
    let mut pen = 4 * 64u32;
    for c in text.chars() {
        let i = match c as u32 {
            c @ 0x20..=0x7e => (c - 0x20) as usize,
            c @ 0xa0..=0xff => (c - 0xa0) as usize + 95,
            c => fontgen::LATIN + at.extra.iter().position(|&e| e == c).unwrap_or(0),
        };
        let g = &at.glyphs[i];
        let ox = ((pen + 32) >> 6) as i32 + i32::from(g.x);
        let oy = 4 + at.ascent as i32 + i32::from(g.y);
        for y in 0..g.h as i32 {
            for x in 0..g.w as i32 {
                let (px, py) = (ox + x, oy + y);
                if px >= 0 && (px as usize) < w && py >= 0 && (py as usize) < h {
                    let c = at.coverage[g.at as usize + (y * g.w as i32 + x) as usize];
                    let p = &mut img[py as usize * w + px as usize];
                    *p = (*p as u32 * (255 - c as u32) / 255) as u8;
                }
            }
        }
        pen += u32::from(g.adv);
    }
    let mut out = format!("P5\n{w} {h}\n255\n").into_bytes();
    out.extend(img);
    std::fs::write(&a[4], out).unwrap();
}
