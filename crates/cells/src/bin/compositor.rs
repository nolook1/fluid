// SPDX-License-Identifier: MPL-2.0
//! Compositor cell (Phase 10): drives the display (QEMU's Bochs display,
//! as the framebuffer cell did) and puts windows on it.
//!
//! Clients attach their surface frames and a notification, then open a
//! window; the compositor copies what they `present` to the screen and
//! queues their input, signalling the notification. Input arrives from
//! the input driver cells. Nothing here runs unless a message arrives:
//! no timer, no polling, so an idle desktop costs no CPU.
//!
//! Before `desktop` is called it behaves exactly like the framebuffer
//! cell (a background and `Display::fill`), so tests of the plain shell
//! see the same screen.

#![no_std]
#![no_main]

use cells::ui::{self, Button, Surface};
use core::ptr::write_volatile;
use interfaces::{Compositor, event, serve_compositor};
use rt::cell::{self, BAR_MAX_PAGES, BAR_WINDOW, DEVICE_BASE};
use rt::idl::err;
use rt::sys;

rt::manifest!(b"name=compositor\nprovides=display\npci=1234:1111\nlauncher=yes\nslots=512\n");
rt::cell_main!(main);

const W: u32 = 800;
const H: u32 = 600;
const _: () = assert!(W as u64 * H as u64 * 4 <= BAR_MAX_PAGES * 4096, "mode larger than the mapped framebuffer");
const FRAMEBUFFER: u64 = DEVICE_BASE;
const DISPI: u64 = DEVICE_BASE + 2 * BAR_WINDOW + 0x500;

const BACKGROUND: u32 = 0x0010_1830;
const DESK: u32 = 0x002d_4a6e;
const BAR: u32 = 0x0014_1c26;
const BAR_H: u32 = 30;
const TITLE_H: u32 = 24;
const BORDER: u32 = 0x0051_5a66;

/// Where client `c`'s surface pages are mapped (one region per client).
const SURFACES: u64 = 0x0000_5000_0000_0000;
const REGION: u64 = 0x100_0000;
/// Most surface pages per client: 512 KiB, e.g. 400x320 pixels.
const MAX_PAGES: usize = 128;
const MAX_CLIENTS: usize = 6;
const QUEUE: usize = 32;

/// The apps the launcher offers: (button label, cell name).
const APPS: [(&[u8], &[u8]); 2] = [(b"Notes", b"notes"), (b"Monitor", b"monitor")];

#[derive(Clone, Copy)]
struct Client {
    badge: u64,
    pages: u64,
    /// Where its surface frames landed, in order.
    slots: [u16; MAX_PAGES],
    note: u64,
    open: bool,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    title: [u8; 16],
    queue: [u64; QUEUE],
    head: usize,
    len: usize,
}

const NONE: Client = Client {
    badge: 0,
    pages: 0,
    slots: [0; MAX_PAGES],
    note: 0,
    open: false,
    x: 0,
    y: 0,
    w: 0,
    h: 0,
    title: [0; 16],
    queue: [0; QUEUE],
    head: 0,
    len: 0,
};

#[derive(Clone, Copy, PartialEq)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Rect {
    fn and(self, o: Rect) -> Option<Rect> {
        let (x0, y0) = (self.x.max(o.x), self.y.max(o.y));
        let (x1, y1) = ((self.x + self.w).min(o.x + o.w), (self.y + self.h).min(o.y + o.h));
        (x0 < x1 && y0 < y1).then_some(Rect { x: x0, y: y0, w: x1 - x0, h: y1 - y0 })
    }
    fn union(self, o: Rect) -> Rect {
        let (x0, y0) = (self.x.min(o.x), self.y.min(o.y));
        let (x1, y1) = ((self.x + self.w).max(o.x + o.w), (self.y + self.h).max(o.y + o.h));
        Rect { x: x0, y: y0, w: x1 - x0, h: y1 - y0 }
    }
    fn has(self, x: i32, y: i32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

const SCREEN: Rect = Rect { x: 0, y: 0, w: W as i32, h: H as i32 };

/// The pointer: 11x16, 1 = outline, 2 = fill. Drawn for fluid.
#[rustfmt::skip]
const ARROW: [[u8; 11]; 16] = [
    [1,0,0,0,0,0,0,0,0,0,0],
    [1,1,0,0,0,0,0,0,0,0,0],
    [1,2,1,0,0,0,0,0,0,0,0],
    [1,2,2,1,0,0,0,0,0,0,0],
    [1,2,2,2,1,0,0,0,0,0,0],
    [1,2,2,2,2,1,0,0,0,0,0],
    [1,2,2,2,2,2,1,0,0,0,0],
    [1,2,2,2,2,2,2,1,0,0,0],
    [1,2,2,2,2,2,2,2,1,0,0],
    [1,2,2,2,2,2,2,2,2,1,0],
    [1,2,2,2,2,2,1,1,1,1,1],
    [1,2,2,1,2,2,1,0,0,0,0],
    [1,2,1,0,1,2,2,1,0,0,0],
    [1,1,0,0,1,2,2,1,0,0,0],
    [1,0,0,0,0,1,2,2,1,0,0],
    [0,0,0,0,0,1,1,1,0,0,0],
];

struct Desktop {
    on: bool,
    clients: [Client; MAX_CLIENTS],
    /// Open windows, bottom to top (client indices).
    z: [usize; MAX_CLIENTS],
    nz: usize,
    /// The client a frame or notification attaches to next (by badge).
    pointer: (i32, i32),
    button: bool,
    /// Dragging window `.0`, grabbed at offset `.1`.
    drag: Option<(usize, i32, i32)>,
    shift: bool,
    moved: bool,
    redraws: u64,
    events: u64,
    /// When the supervisor last heard of input, and the TSC rate.
    told: u64,
    khz: u64,
}

fn dispi(reg: u64, v: u16) {
    // SAFETY: BAR 2 is mapped uncached for this cell by the supervisor.
    unsafe { write_volatile((DISPI + reg * 2) as *mut u16, v) }
}

fn put(x: i32, y: i32, rgb: u32) {
    // SAFETY: callers clip to SCREEN, which lies in the mapped BAR 0.
    unsafe { write_volatile((FRAMEBUFFER + (y as u64 * W as u64 + x as u64) * 4) as *mut u32, rgb) }
}

fn fill(r: Rect, rgb: u32) {
    if let Some(r) = r.and(SCREEN) {
        for y in r.y..r.y + r.h {
            for x in r.x..r.x + r.w {
                put(x, y, rgb);
            }
        }
    }
}

/// The screen as a surface, for the toolkit's text (the bar).
fn screen() -> Surface {
    // SAFETY: the framebuffer holds W x H pixels in the mapped BAR 0.
    unsafe { Surface::new(FRAMEBUFFER as *mut u32, W, H) }
}

fn launcher_buttons() -> [Button; APPS.len()] {
    let mut x = 120;
    core::array::from_fn(|i| {
        let label = APPS[i].0;
        let w = label.len() as u32 * ui::CHAR_W + 20;
        let b = Button { x, y: 3, w, h: BAR_H - 6, label };
        x += w + 8;
        b
    })
}

/// US keyboard layout: evdev key code to (plain, shifted) character.
fn ascii(code: u16, shift: bool) -> Option<u8> {
    const ROW1: &[u8; 13] = b"1234567890-=\x08";
    const ROW1S: &[u8; 13] = b"!@#$%^&*()_+\x08";
    const ROW2: &[u8; 12] = b"qwertyuiop[]";
    const ROW2S: &[u8; 12] = b"QWERTYUIOP{}";
    const ROW3: &[u8; 12] = b"asdfghjkl;'`";
    const ROW3S: &[u8; 12] = b"ASDFGHJKL:\"~";
    const ROW4: &[u8; 10] = b"zxcvbnm,./";
    const ROW4S: &[u8; 10] = b"ZXCVBNM<>?";
    let pick = |a: &[u8], b: &[u8], i: usize| Some(if shift { b[i] } else { a[i] });
    match code {
        2..=14 => pick(ROW1, ROW1S, usize::from(code - 2)),
        16..=27 => pick(ROW2, ROW2S, usize::from(code - 16)),
        28 => Some(10),
        30..=41 => pick(ROW3, ROW3S, usize::from(code - 30)),
        43 => Some(if shift { b'|' } else { b'\\' }),
        44..=53 => pick(ROW4, ROW4S, usize::from(code - 44)),
        57 => Some(b' '),
        _ => None,
    }
}

impl Desktop {
    fn client(&mut self, badge: u64) -> Option<usize> {
        if let Some(i) = self.clients.iter().position(|c| c.badge == badge) {
            return Some(i);
        }
        let i = self.clients.iter().position(|c| c.badge == 0)?;
        self.clients[i] = Client { badge, ..NONE };
        Some(i)
    }

    fn frame_of(&self, i: usize) -> Rect {
        let c = &self.clients[i];
        Rect { x: c.x - 1, y: c.y - TITLE_H as i32 - 1, w: c.w as i32 + 2, h: (c.h + TITLE_H) as i32 + 2 }
    }

    fn focused(&self) -> Option<usize> {
        self.nz.checked_sub(1).map(|t| self.z[t])
    }

    /// Redraws everything inside `r`, bottom to top.
    fn compose(&mut self, r: Rect) {
        let Some(r) = r.and(SCREEN) else { return };
        self.redraws += 1;
        if !self.on {
            fill(r, BACKGROUND);
            return;
        }
        fill(r, DESK);
        let focused = self.focused();
        for zi in 0..self.nz {
            let i = self.z[zi];
            let f = self.frame_of(i);
            let Some(part) = f.and(r) else { continue };
            let c = self.clients[i];
            // Border and title bar.
            fill(part, BORDER);
            let title = Rect { x: c.x, y: c.y - TITLE_H as i32, w: c.w as i32, h: TITLE_H as i32 };
            if let Some(t) = title.and(part) {
                fill(t, if Some(i) == focused { ui::ACCENT } else { ui::MUTED });
                let mut s = screen();
                let n = c.title.iter().position(|&b| b == 0).unwrap_or(16);
                let (tx, ty) = (c.x + 8, c.y - TITLE_H as i32 + 3);
                if tx >= 0 && ty >= 0 && tx + (n as i32) * ui::CHAR_W as i32 <= W as i32 && ty + 18 <= H as i32 {
                    s.text(tx as u32, ty as u32, &c.title[..n], 0x00ff_ffff);
                }
            }
            // The client's surface.
            let body = Rect { x: c.x, y: c.y, w: c.w as i32, h: c.h as i32 };
            if let Some(b) = body.and(part) {
                let base = SURFACES + i as u64 * REGION;
                for y in b.y..b.y + b.h {
                    for x in b.x..b.x + b.w {
                        let at = ((y - c.y) as u64 * c.w as u64 + (x - c.x) as u64) * 4;
                        // SAFETY: inside the client's surface (w * h pixels,
                        // checked against its attached pages in `open`).
                        let px = unsafe { core::ptr::read_volatile((base + at) as *const u32) };
                        put(x, y, px);
                    }
                }
            }
        }
        // The bar and the launcher.
        let bar = Rect { x: 0, y: 0, w: W as i32, h: BAR_H as i32 };
        if bar.and(r).is_some() {
            fill(bar, BAR);
            let mut s = screen();
            s.text(12, 6, b"fluid", 0x00ff_ffff);
            for b in launcher_buttons() {
                b.draw(&mut s);
            }
        }
        // The pointer, on top.
        let (px, py) = self.pointer;
        let arrow = Rect { x: px, y: py, w: 11, h: 16 };
        if let Some(a) = arrow.and(r) {
            for y in a.y..a.y + a.h {
                for x in a.x..a.x + a.w {
                    match ARROW[(y - py) as usize][(x - px) as usize] {
                        1 => put(x, y, 0),
                        2 => put(x, y, 0x00ff_ffff),
                        _ => {}
                    }
                }
            }
        }
    }

    fn push(&mut self, i: usize, e: u64) {
        let c = &mut self.clients[i];
        if c.len == QUEUE {
            return; // a client that does not read its events loses new ones
        }
        c.queue[(c.head + c.len) % QUEUE] = e;
        c.len += 1;
        self.events += 1;
        if c.note != 0 {
            let _ = sys::signal(c.note);
        }
    }

    fn raise(&mut self, i: usize) {
        let Some(at) = self.z[..self.nz].iter().position(|&x| x == i) else { return };
        let old = self.focused();
        self.z.copy_within(at + 1..self.nz, at);
        self.z[self.nz - 1] = i;
        if old != Some(i) {
            self.compose(self.frame_of(i));
            if let Some(o) = old {
                self.compose(self.frame_of(o));
            }
        }
    }

    fn click(&mut self, down: bool) {
        let (x, y) = self.pointer;
        self.button = down;
        if !down {
            self.drag = None;
            if let Some(f) = self.focused() {
                let c = self.clients[f];
                if (Rect { x: c.x, y: c.y, w: c.w as i32, h: c.h as i32 }).has(x, y) {
                    let at = (x - c.x) as u64 | ((y - c.y) as u64) << 12;
                    self.push(f, event::pack(event::BUTTON, at, 0));
                }
            }
            return;
        }
        rt::println!("compositor: click at ({x}, {y})");
        if y < BAR_H as i32 {
            for (b, app) in launcher_buttons().iter().zip(APPS) {
                if b.hit(x as u32, y as u32) {
                    let mut name = [0u8; 8];
                    name[..app.1.len()].copy_from_slice(app.1);
                    let r = sys::call(cell::SUPERVISOR, cell::LAUNCH, [u64::from_le_bytes(name), 0, 0, 0]);
                    rt::println!(
                        "compositor: launcher asked for {}: {}",
                        core::str::from_utf8(app.1).unwrap_or("?"),
                        match r.map(|m| m.words[0]) {
                            Ok(0) => "started",
                            Ok(1) => "already running",
                            _ => "refused",
                        }
                    );
                }
            }
            return;
        }
        for zi in (0..self.nz).rev() {
            let i = self.z[zi];
            let c = self.clients[i];
            let title = Rect { x: c.x, y: c.y - TITLE_H as i32, w: c.w as i32, h: TITLE_H as i32 };
            let body = Rect { x: c.x, y: c.y, w: c.w as i32, h: c.h as i32 };
            if title.has(x, y) {
                self.raise(i);
                self.drag = Some((i, x - c.x, y - c.y));
                return;
            }
            if body.has(x, y) {
                self.raise(i);
                let at = (x - c.x) as u64 | ((y - c.y) as u64) << 12;
                self.push(i, event::pack(event::BUTTON, at, 1));
                return;
            }
        }
    }

    fn pointer_to(&mut self, x: i32, y: i32) {
        let old = Rect { x: self.pointer.0, y: self.pointer.1, w: 11, h: 16 };
        self.pointer = (x.clamp(0, W as i32 - 1), y.clamp(0, H as i32 - 1));
        if let Some((i, dx, dy)) = self.drag {
            let before = self.frame_of(i);
            let c = &mut self.clients[i];
            c.x = (self.pointer.0 - dx).clamp(-(c.w as i32) + 40, W as i32 - 40);
            c.y = (self.pointer.1 - dy).clamp(BAR_H as i32 + TITLE_H as i32, H as i32 - 20);
            let after = self.frame_of(i);
            self.compose(before.union(after).union(old));
            return;
        }
        self.moved = true;
        self.compose(old);
        self.compose(Rect { x: self.pointer.0, y: self.pointer.1, w: 11, h: 16 });
    }
}

impl Compositor for Desktop {
    fn info(&mut self) -> Result<u64, u64> {
        Ok(u64::from(W) | u64::from(H) << 16 | 32 << 32)
    }

    fn fill(&mut self, xy: u64, wh: u64, color: u64) -> Result<u64, u64> {
        let (x, y, w, h) = (xy & 0xffff, xy >> 16 & 0xffff, wh & 0xffff, wh >> 16 & 0xffff);
        if x + w > u64::from(W) || y + h > u64::from(H) {
            return Err(err::INVALID);
        }
        fill(Rect { x: x as i32, y: y as i32, w: w as i32, h: h as i32 }, color as u32);
        Ok(w * h)
    }

    fn input(&mut self, kind: u64, code: u64, value: u64) -> Result<u64, u64> {
        const EV_KEY: u64 = 1;
        const EV_ABS: u64 = 3;
        const BTN_LEFT: u64 = 0x110;
        if !self.on {
            return Ok(0);
        }
        // Tell the supervisor the user is interacting, at most every
        // 100 ms, so placement changes wait (Phase 10).
        let now = sys::rdtsc();
        if now.wrapping_sub(self.told) > self.khz * 100 {
            self.told = now;
            let _ = sys::call(cell::SUPERVISOR, rt::placement::INTERACTIVE, [500, 0, 0, 0]);
        }
        match (kind, code) {
            (EV_KEY, BTN_LEFT) => self.click(value != 0),
            (EV_KEY, 42 | 54) => self.shift = value != 0,
            (EV_KEY, c) if value != 0 => {
                if let (Some(ch), Some(f)) = (ascii(c as u16, self.shift), self.focused()) {
                    self.push(f, event::pack(event::KEY, u64::from(ch), 1));
                }
            }
            (EV_ABS, 0) => {
                let x = (value * u64::from(W) / 0x8000) as i32;
                self.pointer_to(x, self.pointer.1);
            }
            (EV_ABS, 1) => {
                let y = (value * u64::from(H) / 0x8000) as i32;
                self.pointer_to(self.pointer.0, y);
            }
            _ => {}
        }
        Ok(0)
    }

    fn open(&mut self, wh: u64, t0: u64, t1: u64) -> Result<u64, u64> {
        let i = self.client(rt::idl::badge()).ok_or(err::INVALID)?;
        let (w, h) = ((wh & 0xffff) as u32, (wh >> 16 & 0xffff) as u32);
        let c = &mut self.clients[i];
        if w == 0 || h == 0 || u64::from(w) * u64::from(h) * 4 > c.pages * 4096 || w > W || h > H {
            return Err(err::INVALID);
        }
        let mut title = [0u8; 16];
        title[..8].copy_from_slice(&t0.to_le_bytes());
        title[8..].copy_from_slice(&t1.to_le_bytes());
        // Cascade new windows.
        let n = self.nz as i32;
        *c = Client { w, h, title, open: true, x: 60 + 40 * n, y: (BAR_H + TITLE_H) as i32 + 30 + 30 * n, ..*c };
        if !self.z[..self.nz].contains(&i) {
            self.z[self.nz] = i;
            self.nz += 1;
        }
        let f = self.frame_of(i);
        if let Some(o) = self.nz.checked_sub(2).map(|t| self.z[t]) {
            self.compose(self.frame_of(o));
        }
        self.compose(f);
        rt::println!(
            "compositor: window {} opened ({w}x{h})",
            core::str::from_utf8(&title).unwrap_or("?").trim_end_matches('\0')
        );
        Ok(i as u64)
    }

    fn present(&mut self, xy: u64, wh: u64) -> Result<u64, u64> {
        let i = self.clients.iter().position(|c| c.badge == rt::idl::badge() && c.open).ok_or(err::INVALID)?;
        let c = self.clients[i];
        let r = Rect {
            x: c.x + (xy & 0xffff) as i32,
            y: c.y + (xy >> 16 & 0xffff) as i32,
            w: (wh & 0xffff) as i32,
            h: (wh >> 16 & 0xffff) as i32,
        };
        // Only what is visible of the window: compose clips to its layers.
        self.compose(r);
        Ok(0)
    }

    fn event(&mut self) -> Result<u64, u64> {
        let i = self.clients.iter().position(|c| c.badge == rt::idl::badge()).ok_or(err::NOT_FOUND)?;
        let c = &mut self.clients[i];
        if c.len == 0 {
            return Err(err::NOT_FOUND);
        }
        let e = c.queue[c.head];
        c.head = (c.head + 1) % QUEUE;
        c.len -= 1;
        Ok(e)
    }

    fn desktop(&mut self) -> Result<u64, u64> {
        if !self.on {
            self.on = true;
            self.pointer = (W as i32 / 2, H as i32 / 2);
            self.compose(SCREEN);
            rt::println!("compositor: desktop started ({W}x{H}); launcher: Notes, Monitor");
        }
        Ok(0)
    }

    fn stats(&mut self) -> Result<u64, u64> {
        Ok(self.redraws & 0xffff_ffff | self.events << 32)
    }

    /// A client's surface frame (mapped into its region, in order) or its
    /// notification.
    fn attach(&mut self, slot: u64) -> Result<u64, u64> {
        let i = self.client(rt::idl::badge()).ok_or(err::INVALID)?;
        let (kind, _, _) = sys::identify(slot).map_err(|_| err::INVALID)?;
        if self.clients[i].open {
            // The client restarted and is attaching a new surface: drop
            // the old one and its window.
            self.close(i);
        }
        let c = &mut self.clients[i];
        match kind {
            7 => {
                c.note = slot;
                Ok(0)
            }
            2 if (c.pages as usize) < MAX_PAGES => {
                let at = SURFACES + i as u64 * REGION + c.pages * 4096;
                sys::map(cell::SELF_SPACE, slot, at, rt::abi::perm::READ).map_err(|_| err::INVALID)?;
                c.slots[c.pages as usize] = slot as u16;
                c.pages += 1;
                Ok(c.pages)
            }
            _ => Err(err::INVALID),
        }
    }
}

impl Desktop {
    /// Takes client `i`'s window down and gives back its surface.
    fn close(&mut self, i: usize) {
        let f = self.frame_of(i);
        if let Some(at) = self.z[..self.nz].iter().position(|&x| x == i) {
            self.z.copy_within(at + 1..self.nz, at);
            self.nz -= 1;
        }
        let c = &mut self.clients[i];
        for &s in &c.slots[..c.pages as usize] {
            let _ = sys::unmap(u64::from(s));
            let _ = sys::delete(u64::from(s));
        }
        if c.note != 0 {
            let _ = sys::delete(c.note);
        }
        *c = Client { badge: c.badge, ..NONE };
        if self.drag.is_some_and(|d| d.0 == i) {
            self.drag = None;
        }
        self.compose(f);
    }
}

fn main() -> ! {
    dispi(4, 0); // disable
    dispi(1, W as u16);
    dispi(2, H as u16);
    dispi(3, 32);
    dispi(4, 0x41); // enabled, linear
    dispi(6, W as u16);
    dispi(7, H as u16);
    dispi(8, 0);
    dispi(9, 0);
    let mut d = Desktop {
        on: false,
        clients: [NONE; MAX_CLIENTS],
        z: [0; MAX_CLIENTS],
        nz: 0,
        pointer: (0, 0),
        button: false,
        drag: None,
        shift: false,
        moved: false,
        redraws: 0,
        events: 0,
        told: 0,
        khz: sys::tsc_khz().max(1),
    };
    d.compose(SCREEN);
    rt::println!("compositor: {W}x{H}, 32 bits per pixel");
    serve_compositor(&mut d, cell::SERVE, cell::FIRST_FREE)
}
