// SPDX-License-Identifier: MPL-2.0
//! Compositor cell: drives the display (QEMU's Bochs display) and puts
//! windows on it.
//!
//! Clients attach their surface frames and a notification, then open a
//! window; the compositor copies what they `present` to the screen and
//! queues their input, signalling the notification. Input arrives from
//! the input driver cells. Nothing here runs unless a message arrives:
//! no timer, no polling, so an idle desktop costs no CPU.
//!
//! The compositor draws everything around a window itself: its frame,
//! title bar, minimise and close buttons, and the top bar with the
//! launcher and a button for each window. A window's own pixels are only
//! ever drawn inside its body, so an app cannot draw over another
//! window's title bar or over the top bar.
//!
//! Before `desktop` is called it behaves exactly like the framebuffer
//! cell (a background and `Display::fill`), so tests of the plain shell
//! see the same screen.

#![no_std]
#![no_main]

use cells::ui::{self, Rect, SANS, SANS_BOLD, Surface};
use core::ptr::write_volatile;
use interfaces::{Compositor, event, serve_compositor};
use rt::cell::{self, BAR_MAX_PAGES, BAR_WINDOW, DEVICE_BASE};
use rt::idl::err;
use rt::sys;

rt::manifest!(b"name=compositor\nprovides=display\npci=1234:1111\nlauncher=yes\nslots=2880\nheap=32\n");
rt::cell_main!(main);

/// The desktop's mode. Before `desktop` the display is in the plain
/// shell's 800x600 ([`PLAIN`]), as the framebuffer cell had it.
const W: u32 = 1024;
const H: u32 = 768;
const PLAIN: (u32, u32) = (800, 600);
const _: () = assert!(W as u64 * H as u64 * 4 <= BAR_MAX_PAGES * 4096, "mode larger than the mapped framebuffer");
const FRAMEBUFFER: u64 = DEVICE_BASE;
const DISPI: u64 = DEVICE_BASE + 2 * BAR_WINDOW + 0x500;

/// Before the desktop starts (the plain shell's framebuffer).
const BACKGROUND: u32 = 0x0010_1830;
/// The desktop: a vertical gradient between these.
const DESK_TOP: u32 = 0x0034_5a85;
const DESK_BOTTOM: u32 = 0x0016_2638;
const BAR: u32 = 0x001b_1f27;
const BAR_BUTTON: u32 = 0x002c_323d;
const BAR_HOVER: u32 = 0x003b_4350;
const BAR_TEXT: u32 = 0x00e8_ebf0;
const BAR_MUTED: u32 = 0x0091_98a6;
const BAR_H: i32 = 32;
const TITLE_H: i32 = 30;
/// The stripe and label on a system window's title bar.
const SYSTEM_ACCENT: u32 = 0x0020_6fd6;
const TITLE_FOCUSED: u32 = 0x00ff_ffff;
const TITLE_UNFOCUSED: u32 = 0x00e6_e8ec;
const TITLE_TEXT: u32 = 0x001d_2129;
const TITLE_MUTED: u32 = 0x0080_8794;
const BORDER: u32 = 0x007f_8794;
const CLOSE_RED: u32 = 0x00e0_4848;
/// Shadow reach in pixels.
const SHADOW: i32 = 8;

/// Where client `c`'s surface pages are mapped (one region per client).
const SURFACES: u64 = 0x0000_5000_0000_0000;
const REGION: u64 = 0x100_0000;
/// Most surface pages per client: 1 MiB, e.g. 640x400 pixels.
/// A window surface may fill the screen below the top bar (3 MiB).
const MAX_PAGES: usize = cells::window::MAX_PAGES as usize;
const MAX_CLIENTS: usize = 8;
const QUEUE: usize = 32;
/// Capability slots the compositor hands out to what clients attach:
/// `slots=1024` in the manifest, plus the table's base pages.
/// Slots for clients' frames: after the heap frames (`heap=32`).
const SLOT_FIRST: u64 = cell::HEAP_FRAMES + 32;
const SLOT_COUNT: usize = 2880;

/// Most apps the launcher offers (the supervisor's list, `APPS`).
const MAX_APPS: usize = 8;
/// Cells whose kind the compositor has asked the supervisor about.
const MAX_KNOWN: usize = 32;

/// A cell name (up to 16 bytes) as shown: its first letter in capitals.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Name([u8; 16]);

impl Name {
    fn from_words(a: u64, b: u64) -> Name {
        let mut n = [0u8; 16];
        n[..8].copy_from_slice(&a.to_le_bytes());
        n[8..].copy_from_slice(&b.to_le_bytes());
        n[0] = n[0].to_ascii_uppercase();
        Name(n)
    }
    fn as_str(&self) -> &str {
        let n = self.0.iter().position(|&b| b == 0).unwrap_or(16);
        core::str::from_utf8(&self.0[..n]).unwrap_or("?")
    }
    /// The cell's own name, lower case, as the supervisor knows it.
    fn cell(&self) -> [u8; 8] {
        let mut w = [0u8; 8];
        w.copy_from_slice(&self.0[..8]);
        w[0] = w[0].to_ascii_lowercase();
        w
    }
}

#[derive(Clone, Copy)]
struct Client {
    badge: u64,
    pages: u64,
    /// Where its surface frames landed, in order.
    slots: [u16; MAX_PAGES],
    note: u64,
    open: bool,
    minimized: bool,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    /// The title the app asked for, and who it really is (the
    /// supervisor's name for its cell), which the title bar leads with.
    title: [u8; 16],
    name: Name,
    /// A system cell's window (not an app's), such as the file picker:
    /// marked so, so that no app can pass for one.
    system: bool,
    /// The user may resize it (it asked to, in `open`).
    resizable: bool,
    /// A size it was asked to take and has not drawn yet: its surface
    /// may be half redrawn, so its body shows plain until it has.
    asked: Option<(i32, i32)>,
    /// Where it was before it was maximised.
    restore: Option<Rect>,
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
    minimized: false,
    x: 0,
    y: 0,
    w: 0,
    h: 0,
    title: [0; 16],
    name: Name([0; 16]),
    system: false,
    resizable: false,
    asked: None,
    restore: None,
    queue: [0; QUEUE],
    head: 0,
    len: 0,
};

impl Client {
    /// What the app asked to be called, if it is not just its own name.
    fn subtitle(&self) -> Option<&str> {
        let t = self.title();
        (!t.is_empty() && !t.eq_ignore_ascii_case(self.name.as_str())).then_some(t)
    }
    fn title(&self) -> &str {
        let n = self.title.iter().position(|&b| b == 0).unwrap_or(16);
        core::str::from_utf8(&self.title[..n]).unwrap_or("?")
    }
    fn body(&self) -> Rect {
        Rect::new(self.x, self.y, self.w, self.h)
    }
    fn title_bar(&self) -> Rect {
        Rect::new(self.x, self.y - TITLE_H, self.w, TITLE_H)
    }
    /// Frame: title bar, body and the one-pixel border.
    fn frame(&self) -> Rect {
        Rect::new(self.x - 1, self.y - TITLE_H - 1, self.w + 2, self.h + TITLE_H + 2)
    }
    /// Everything it covers on screen, its shadow included.
    fn extent(&self) -> Rect {
        let f = self.frame();
        // The shadow is the frame grown by SHADOW, 3 pixels lower.
        Rect::new(f.x - SHADOW, f.y + 3 - SHADOW, f.w + 2 * SHADOW, f.h + 2 * SHADOW)
    }
    fn close_button(&self) -> Rect {
        Rect::new(self.x + self.w - 28, self.y - TITLE_H + 5, 22, 20)
    }
    fn max_button(&self) -> Rect {
        Rect::new(self.x + self.w - 54, self.y - TITLE_H + 5, 22, 20)
    }
    fn min_button(&self) -> Rect {
        let k = if self.resizable { 80 } else { 54 };
        Rect::new(self.x + self.w - k, self.y - TITLE_H + 5, 22, 20)
    }
}

/// What the pointer is over, for hover highlights.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hover {
    None,
    Launch(usize),
    Task(usize),
    Close(usize),
    Min(usize),
    Max(usize),
}

/// The smallest size a window can be resized to.
const MIN_W: i32 = 240;
const MIN_H: i32 = 140;
/// How far from a window's right or bottom edge a press resizes it.
const GRIP: i32 = 5;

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
    /// Open windows, bottom to top (client indices), minimised ones too.
    z: [usize; MAX_CLIENTS],
    nz: usize,
    pointer: (i32, i32),
    /// The window a press went to: it gets the release and the motion
    /// in between, wherever the pointer goes.
    pressed: Option<usize>,
    /// Dragging window `.0`, grabbed at offset `.1`.
    drag: Option<(usize, i32, i32)>,
    /// Resizing window `.0` by its right (`.1`) and/or bottom (`.2`)
    /// edge.
    sizing: Option<(usize, bool, bool)>,
    /// The last press on a title bar (window, TSC), for double clicks.
    title_press: (usize, u64),
    /// The window the pointer is over (gets `MOTION`, then `LEAVE`).
    under: Option<usize>,
    hover: Hover,
    /// Windows opened so far (where the next one cascades to).
    opened: u32,
    /// Keyboard focus as last told to the windows.
    told_focus: Option<usize>,
    mods: u64,
    redraws: u64,
    /// While a window is dragged or resized: pointer moves, composes,
    /// time stamp ticks spent composing and pixels composed (logged
    /// when the button goes up, to measure frame times).
    meter: Meter,
    /// Tablet coordinates reported and not yet acted on (see `input`).
    moved: (Option<i32>, Option<i32>),
    events: u64,
    /// When the supervisor last heard of input, and the TSC rate.
    told: u64,
    khz: u64,
    /// Capability slots holding clients' frames and notifications.
    used: [u64; SLOT_COUNT / 64],
    /// The launcher's apps, from the supervisor when the desktop starts.
    apps: [Name; MAX_APPS],
    /// What the launcher calls them (their manifests' `title=`, or their
    /// names).
    titles: [Name; MAX_APPS],
    napps: usize,
    /// What the supervisor said about cells that called: badge, kind.
    known: [(u64, u64, Name); MAX_KNOWN],
}

fn dispi(reg: u64, v: u16) {
    // SAFETY: BAR 2 is mapped uncached for this cell by the supervisor.
    unsafe { write_volatile((DISPI + reg * 2) as *mut u16, v) }
}

const SCREEN: Rect = Rect::new(0, 0, W as i32, H as i32);

/// The screen in mode `(w, h)` as a surface, drawing only inside `clip`.
fn screen_in((w, h): (u32, u32), clip: Rect) -> Surface {
    // SAFETY: the framebuffer holds w x h pixels (at most W x H) in the
    // mapped BAR 0.
    let mut s = unsafe { Surface::new(FRAMEBUFFER as *mut u32, w, h) };
    s.clip_to(clip);
    s
}

/// The parts of `a` outside `b`: up to four rectangles (above, below,
/// left and right of `b`).
fn minus(a: Rect, b: Rect) -> [Option<Rect>; 4] {
    let Some(i) = a.and(b) else { return [Some(a), None, None, None] };
    let keep = |r: Rect| (r.w > 0 && r.h > 0).then_some(r);
    [
        keep(Rect::new(a.x, a.y, a.w, i.y - a.y)),
        keep(Rect::new(a.x, i.y + i.h, a.w, a.y + a.h - (i.y + i.h))),
        keep(Rect::new(a.x, i.y, i.x - a.x, i.h)),
        keep(Rect::new(i.x + i.w, i.y, a.x + a.w - (i.x + i.w), i.h)),
    ]
}

/// Frame-time figures for one drag or resize (see `Desktop::meter`).
#[derive(Default)]
struct Meter {
    start: u64,
    moves: u64,
    composes: u64,
    ticks: u64,
    pixels: u64,
}

/// Rows composed off-screen at a time, in this cell's heap, before they
/// are copied to the screen: the display shows only finished pixels, so
/// a window being dragged never shows half-drawn.
const BAND: i32 = 32;
const _: () = assert!((W as u64 * BAND as u64 * 4).div_ceil(4096) <= 32);

/// A surface for strip `r` of the screen, drawn into the band buffer.
fn band(r: Rect) -> Surface {
    let buf = rt::cell::heap(0) as *mut u32;
    // SAFETY: the clip is `r`, whose rows (at most BAND, from r.y) map to
    // the band buffer's W * BAND pixels: pixel (x, y) is at
    // buf + (y - r.y) * W + x.
    let mut s = unsafe { Surface::new(buf.wrapping_sub((r.y as u32 * W) as usize), W, H) };
    s.clip_to(r);
    s
}

/// Parts of a strip already copied straight to the screen (window
/// bodies nothing is drawn over), which `blit` leaves alone.
#[derive(Default)]
struct Direct {
    r: [Rect; 8],
    n: usize,
}

/// Copies strip `r` from the band buffer to the screen, but for the parts
/// in `direct`.
fn blit(r: Rect, direct: &Direct) {
    let buf = rt::cell::heap(0);
    for y in r.y..r.y + r.h {
        // The row's spans, left to right, between the direct parts.
        let mut x = r.x;
        while x < r.x + r.w {
            let skip = direct.r[..direct.n].iter().find(|d| d.has(x, y));
            if let Some(d) = skip {
                x = d.x + d.w;
                continue;
            }
            let end = direct.r[..direct.n]
                .iter()
                .filter(|d| y >= d.y && y < d.y + d.h && d.x > x)
                .map(|d| d.x)
                .min()
                .unwrap_or(r.x + r.w)
                .min(r.x + r.w);
            let from = buf + (((y - r.y) as u32 * W + x as u32) * 4) as u64;
            let to = FRAMEBUFFER + ((y as u32 * W + x as u32) * 4) as u64;
            // SAFETY: a span inside the band buffer and inside the screen
            // (plain framebuffer memory), which do not overlap.
            unsafe { core::ptr::copy_nonoverlapping(from as *const u32, to as *mut u32, (end - x) as usize) };
            x = end;
        }
    }
}

/// Sets the display mode.
fn set_mode(w: u32, h: u32) {
    dispi(4, 0); // disable
    dispi(1, w as u16);
    dispi(2, h as u16);
    dispi(3, 32);
    dispi(4, 0x41); // enabled, linear
    dispi(6, w as u16);
    dispi(7, h as u16);
    dispi(8, 0);
    dispi(9, 0);
}

fn desk_color(y: i32) -> u32 {
    let t = (y.clamp(0, H as i32) as u32 * 255) / H;
    ui::mix(DESK_TOP, DESK_BOTTOM, t)
}

/// A US keyboard: evdev key code to (plain, shifted) character.
fn ascii(code: u16, shift: bool) -> Option<u8> {
    const ROW1: &[u8; 12] = b"1234567890-=";
    const ROW1S: &[u8; 12] = b"!@#$%^&*()_+";
    const ROW2: &[u8; 12] = b"qwertyuiop[]";
    const ROW2S: &[u8; 12] = b"QWERTYUIOP{}";
    const ROW3: &[u8; 12] = b"asdfghjkl;'`";
    const ROW3S: &[u8; 12] = b"ASDFGHJKL:\"~";
    const ROW4: &[u8; 10] = b"zxcvbnm,./";
    const ROW4S: &[u8; 10] = b"ZXCVBNM<>?";
    let pick = |a: &[u8], b: &[u8], i: usize| Some(if shift { b[i] } else { a[i] });
    match code {
        2..=13 => pick(ROW1, ROW1S, usize::from(code - 2)),
        14 => Some(8),
        15 => Some(9),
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
    /// The launcher's buttons.
    fn launcher_buttons(&self) -> impl Iterator<Item = (usize, Rect)> + '_ {
        let mut x = 76;
        self.titles[..self.napps].iter().enumerate().map(move |(k, a)| {
            let w = SANS.width(a.as_str()) as i32 + 24;
            let r = Rect::new(x, 4, w, BAR_H - 8);
            x += w + 6;
            (k, r)
        })
    }

    /// Where the window buttons on the top bar start.
    fn tasks_x(&self) -> i32 {
        self.launcher_buttons().last().map_or(76, |(_, r)| r.x + r.w) + 24
    }

    /// Who the cell with `badge` is (its kind and name), from the
    /// supervisor; remembered, since badges never change hands.
    fn who(&mut self, badge: u64) -> (u64, Name) {
        if let Some(k) = self.known.iter().find(|k| k.0 == badge && badge != 0) {
            return (k.1, k.2);
        }
        let ask = |part| {
            sys::call(cell::SUPERVISOR, cell::CELLINFO, [badge, part, 0, 0]).map_or(cell::REFUSED, |m| m.words[0])
        };
        let kind = ask(0);
        let name = Name::from_words(ask(1), ask(2));
        if kind == cell::REFUSED {
            return (0, Name::default());
        }
        if let Some(slot) = self.known.iter_mut().find(|k| k.0 == 0) {
            *slot = (badge, kind, name);
        }
        (kind, name)
    }

    fn client(&mut self, badge: u64) -> Option<usize> {
        if let Some(i) = self.clients.iter().position(|c| c.badge == badge) {
            return Some(i);
        }
        let i = self.clients.iter().position(|c| c.badge == 0)?;
        self.clients[i] = Client { badge, ..NONE };
        Some(i)
    }

    /// Windows that are shown, bottom to top.
    fn shown(&self) -> impl DoubleEndedIterator<Item = usize> + '_ {
        self.z[..self.nz].iter().copied().filter(|&i| !self.clients[i].minimized)
    }

    fn focused(&self) -> Option<usize> {
        self.shown().next_back()
    }

    /// The window whose frame is at a point, topmost first.
    fn window_at(&self, x: i32, y: i32) -> Option<usize> {
        self.shown().rev().find(|&i| self.clients[i].frame().has(x, y))
    }

    /// Redraws everything inside `r`, bottom to top.
    fn compose(&mut self, r: Rect) {
        let t0 = sys::rdtsc();
        self.compose_untimed(r);
        let m = &mut self.meter;
        m.composes += 1;
        m.ticks += sys::rdtsc().wrapping_sub(t0);
        m.pixels += r.and(SCREEN).map_or(0, |r| (r.w * r.h) as u64);
    }

    fn compose_untimed(&mut self, r: Rect) {
        self.redraws += 1;
        if !self.on {
            let plain = Rect::new(0, 0, PLAIN.0 as i32, PLAIN.1 as i32);
            if let Some(r) = r.and(plain) {
                screen_in(PLAIN, r).fill(r, BACKGROUND);
            }
            return;
        }
        let Some(r) = r.and(SCREEN) else { return };
        // A window whose app was stopped (it crashed, and its memory went
        // back) has lost its frames: drop it before reading them. Its
        // frames cannot go away during the reading, because no app runs
        // while the compositor does (it has the higher priority).
        if let Some(dead) = (0..MAX_CLIENTS).find(|&i| {
            let c = &self.clients[i];
            c.open && c.pages > 0 && sys::identify(u64::from(c.slots[c.pages as usize - 1])).is_err()
        }) {
            rt::println!("compositor: the app behind window {} went away", self.clients[dead].name.as_str());
            self.drop_client(dead);
            return self.compose_untimed(r);
        }
        let mut y = r.y;
        while y < r.y + r.h {
            let strip = Rect::new(r.x, y, r.w, BAND.min(r.y + r.h - y));
            let direct = self.compose_band(strip);
            blit(strip, &direct);
            y += BAND;
        }
    }

    /// Draws strip `r` (at most [`BAND`] rows) into the band buffer.
    fn compose_band(&mut self, r: Rect) -> Direct {
        // Only what no window frame above covers is drawn: the desktop
        // under a window, and a window under another, are skipped.
        let mut direct = Direct::default();
        let mut s = band(r);
        let (spans, n) = self.uncovered(r, 0);
        for &sp in &spans[..n] {
            for y in sp.y..sp.y + sp.h {
                s.fill(Rect::new(sp.x, y, sp.w, 1), desk_color(y));
            }
        }
        let focused = self.focused();
        for zi in 0..self.nz {
            let i = self.z[zi];
            let c = self.clients[i];
            let Some(e) = c.extent().and(r).filter(|_| !c.minimized) else { continue };
            let (spans, n) = self.uncovered(e, zi + 1);
            for &sp in &spans[..n] {
                s.clip_to(sp);
                self.draw_client(&mut s, zi, focused, r, sp, &mut direct);
            }
        }
        s.clip_to(r);
        self.draw_top(&mut s, r);
        direct
    }

    /// The parts of `r` (up to 16 spans across it) that no frame of the
    /// windows from `z[from]` up covers. A frame counts only where it
    /// covers all of `r`'s rows, which a band mostly is; what is left
    /// over is drawn, so an approximation only costs time.
    fn uncovered(&self, r: Rect, from: usize) -> ([Rect; 16], usize) {
        let mut out = [Rect::default(); 16];
        out[0] = r;
        let mut n = 1;
        for &j in &self.z[from.min(self.nz)..self.nz] {
            let c = &self.clients[j];
            let f = c.frame();
            if c.minimized || f.y > r.y || f.y + f.h < r.y + r.h {
                continue;
            }
            let mut k = 0;
            while k < n {
                let sp = out[k];
                let (a, b) = (sp.x, sp.x + sp.w);
                let (fa, fb) = (f.x.max(a), (f.x + f.w).min(b));
                if fa >= fb {
                    k += 1;
                    continue;
                }
                let left = Rect::new(a, r.y, fa - a, r.h);
                let right = Rect::new(fb, r.y, b - fb, r.h);
                match (left.w > 0, right.w > 0) {
                    (false, false) => {
                        out[k] = out[n - 1];
                        n -= 1;
                        continue;
                    }
                    (true, false) => out[k] = left,
                    (false, true) => out[k] = right,
                    (true, true) if n < out.len() => {
                        out[k] = left;
                        out[n] = right;
                        n += 1;
                    }
                    (true, true) => {} // no room: keep the whole span
                }
                k += 1;
            }
            if n == 0 {
                break;
            }
        }
        (out, n)
    }

    /// Draws window `i` inside span `sp` of strip `r` (the surface is
    /// clipped to `sp`).
    fn draw_client(&self, s: &mut Surface, zi: usize, focused: Option<usize>, r: Rect, sp: Rect, direct: &mut Direct) {
        let i = self.z[zi];
        let c = self.clients[i];
        {
            self.shadow(s, c.frame());
            let f = c.frame();
            s.frame(f, BORDER);
            // Title bar, its text and buttons.
            let tb = c.title_bar();
            if tb.and(sp).is_some() {
                let on = Some(i) == focused;
                s.fill(tb, if on { TITLE_FOCUSED } else { TITLE_UNFOCUSED });
                s.fill(Rect::new(tb.x, tb.y + tb.h - 1, tb.w, 1), 0x00d5_d9e0);
                if c.system {
                    s.fill(Rect::new(tb.x, tb.y, tb.w, 3), SYSTEM_ACCENT);
                }
                // Who the window belongs to, from the supervisor, then what
                // the app calls it: an app cannot pass as another.
                let right = c.min_button().x - 8;
                let ty = tb.y + (TITLE_H - i32::from(SANS_BOLD.line)) / 2;
                let ink = if on { TITLE_TEXT } else { TITLE_MUTED };
                let x = s.text_fit(&SANS_BOLD, tb.x + 12, ty, c.name.as_str(), right - tb.x - 12, ink);
                let x = if c.system { s.text(&SANS, x, ty, " (system)", SYSTEM_ACCENT) } else { x };
                if let Some(sub) = c.subtitle() {
                    let x = s.text(&SANS, x, ty, " \u{2014} ", TITLE_MUTED);
                    s.text_fit(&SANS, x, ty, sub, right - x, TITLE_MUTED);
                }
                self.chrome_buttons(s, i, on);
            }
            // The client's surface; plain while it redraws at a new size.
            if c.asked.is_some() {
                if let Some(b) = c.body().and(sp) {
                    s.fill(b, 0x00f4_f5f7);
                }
            } else if let Some(b) = c.body().and(sp) {
                let base = SURFACES + i as u64 * REGION;
                // Nothing drawn over it (no shadow of a window above, not
                // the pointer): it goes straight to the screen, which
                // then changes only from old pixels to finished ones,
                // and it is copied once, not twice.
                let (px, py) = self.pointer;
                let over = Rect::new(px, py, 11, 16).and(b).is_some()
                    || self.z[zi + 1..self.nz].iter().any(|&j| {
                        let o = &self.clients[j];
                        !o.minimized && o.extent().and(b).is_some()
                    });
                if !over && direct.n < direct.r.len() {
                    direct.r[direct.n] = b;
                    direct.n += 1;
                    for y in b.y..b.y + b.h {
                        let row = base + ((y - c.y) as u64 * c.w as u64 + (b.x - c.x) as u64) * 4;
                        let out = FRAMEBUFFER + ((y as u32 * W + b.x as u32) * 4) as u64;
                        // SAFETY: inside the client's surface (as below)
                        // and inside the screen.
                        unsafe { core::ptr::copy_nonoverlapping(row as *const u32, out as *mut u32, b.w as usize) };
                    }
                    return;
                }
                for y in b.y..b.y + b.h {
                    let row = base + ((y - c.y) as u64 * c.w as u64 + (b.x - c.x) as u64) * 4;
                    let out = rt::cell::heap(0) + ((y - r.y) as u64 * W as u64 + b.x as u64) * 4;
                    // SAFETY: inside the client's surface (w * h pixels,
                    // checked against its attached pages in `open`) and
                    // inside the band buffer (`b` lies inside span `sp`, inside strip `r`).
                    // The app does not run while this copies (one
                    // processor, and the compositor has the higher
                    // priority), so a plain copy reads a settled surface.
                    unsafe { core::ptr::copy_nonoverlapping(row as *const u32, out as *mut u32, b.w as usize) };
                }
            }
        }
    }

    /// The top bar and the pointer, above everything, in strip `r`.
    fn draw_top(&self, s: &mut Surface, r: Rect) {
        // The top bar, always above the windows.
        let bar = Rect::new(0, 0, W as i32, BAR_H);
        if bar.and(r).is_some() {
            self.draw_bar(s);
        }
        // The pointer, on top.
        let (px, py) = self.pointer;
        if let Some(a) = Rect::new(px, py, 11, 16).and(r) {
            for y in a.y..a.y + a.h {
                for x in a.x..a.x + a.w {
                    match ARROW[(y - py) as usize][(x - px) as usize] {
                        1 => s.put(x, y, 0),
                        2 => s.put(x, y, 0x00ff_ffff),
                        _ => {}
                    }
                }
            }
        }
    }

    /// A soft shadow around frame `f`, a little lower than it, blended
    /// over what is already drawn.
    fn shadow(&self, s: &mut Surface, f: Rect) {
        let sh = Rect::new(f.x, f.y + 3, f.w, f.h);
        let outer = Rect::new(sh.x - SHADOW, sh.y - SHADOW, sh.w + 2 * SHADOW, sh.h + 2 * SHADOW);
        let Some(area) = outer.and(s.clip) else { return };
        for y in area.y..area.y + area.h {
            let dy = (sh.y - y).max(y - (sh.y + sh.h - 1)).max(0);
            // Rows the frame crosses: only the parts left and right of it.
            let (a, b) = (area.x, area.x + area.w);
            let crosses = y >= f.y && y < f.y + f.h;
            let left = if crosses { a..f.x.clamp(a, b) } else { a..b };
            let right = if crosses { (f.x + f.w).clamp(a, b)..b } else { b..b };
            for x in left.chain(right) {
                let dx = (sh.x - x).max(x - (sh.x + sh.w - 1)).max(0);
                let d = dx.max(dy) + dx.min(dy) / 2;
                if d < SHADOW {
                    let k = (SHADOW - d) as u32;
                    s.blend(x, y, 0, k * k * 70 / (SHADOW * SHADOW) as u32);
                }
            }
        }
    }

    fn chrome_buttons(&self, s: &mut Surface, i: usize, on: bool) {
        let c = &self.clients[i];
        let ink = if on { TITLE_TEXT } else { TITLE_MUTED };
        let cb = c.close_button();
        let hover_close = self.hover == Hover::Close(i);
        if hover_close {
            s.round(cb, 5, CLOSE_RED);
        }
        let xc = if hover_close { 0x00ff_ffff } else { ink };
        // An x: two anti-aliased diagonals, 8 pixels across.
        let (cx, cy) = (cb.x + cb.w / 2 - 4, cb.y + cb.h / 2 - 4);
        for k in 0..8 {
            for (dx, a) in [(0, 255), (-1, 90), (1, 90)] {
                s.blend(cx + k + dx, cy + k, xc, a);
                s.blend(cx + 7 - k + dx, cy + k, xc, a);
            }
        }
        let mb = c.min_button();
        if self.hover == Hover::Min(i) {
            s.round(mb, 5, 0x00dd_e1e8);
        }
        s.fill(Rect::new(mb.x + mb.w / 2 - 5, mb.y + mb.h / 2 + 3, 10, 2), ink);
        if c.resizable {
            let xb = c.max_button();
            if self.hover == Hover::Max(i) {
                s.round(xb, 5, 0x00dd_e1e8);
            }
            // A square; two overlapping ones when maximised.
            let sq = Rect::new(xb.x + xb.w / 2 - 5, xb.y + xb.h / 2 - 5, 10, 10);
            if c.restore.is_some() {
                s.frame(Rect::new(sq.x + 2, sq.y - 2, 9, 9), ink);
                s.fill(Rect::new(sq.x, sq.y, 9, 9), if on { TITLE_FOCUSED } else { TITLE_UNFOCUSED });
                s.frame(Rect::new(sq.x, sq.y, 9, 9), ink);
            } else {
                s.frame(sq, ink);
            }
        }
    }

    fn draw_bar(&self, s: &mut Surface) {
        s.fill(Rect::new(0, 0, W as i32, BAR_H), BAR);
        let ty = (BAR_H - i32::from(SANS_BOLD.line)) / 2;
        s.text(&SANS_BOLD, 16, ty, "fluid", BAR_TEXT);
        for (k, b) in self.launcher_buttons() {
            let fill = if self.hover == Hover::Launch(k) { BAR_HOVER } else { BAR_BUTTON };
            s.round(b, 6, fill);
            s.text_center(&SANS, b, self.titles[k].as_str(), BAR_TEXT);
        }
        let x0 = self.tasks_x();
        s.fill(Rect::new(x0 - 12, 8, 1, BAR_H - 16), BAR_HOVER);
        let focused = self.focused();
        for (k, r) in self.task_buttons() {
            let i = self.z_order_of_task(k);
            let c = &self.clients[i];
            let fill = if Some(i) == focused {
                0x0030_4a78
            } else if self.hover == Hover::Task(i) {
                BAR_HOVER
            } else {
                BAR
            };
            s.round(r, 6, fill);
            let ink = if c.minimized { BAR_MUTED } else { BAR_TEXT };
            s.text_fit(&SANS, r.x + 12, r.y + (r.h - i32::from(SANS.line)) / 2, c.name.as_str(), r.w - 20, ink);
        }
    }

    /// Windows in the order of their top-bar buttons: by client slot, so
    /// that raising a window does not reorder the bar.
    fn z_order_of_task(&self, k: usize) -> usize {
        self.clients.iter().enumerate().filter(|(_, c)| c.open).nth(k).map_or(0, |(i, _)| i)
    }

    fn task_buttons(&self) -> impl Iterator<Item = (usize, Rect)> + '_ {
        let n = self.clients.iter().filter(|c| c.open).count();
        let x0 = self.tasks_x();
        let w = (((W as i32 - x0 - 12) / n.max(1) as i32) - 6).min(150);
        (0..n).map(move |k| (k, Rect::new(x0 + k as i32 * (w + 6), 4, w, BAR_H - 8)))
    }

    fn push(&mut self, i: usize, e: u64) {
        let c = &mut self.clients[i];
        if !c.open {
            return;
        }
        // Motion is coalesced: the newest position replaces one not yet read.
        if event::kind(e) == event::MOTION && c.len > 0 {
            let last = (c.head + c.len - 1) % QUEUE;
            if event::kind(c.queue[last]) == event::MOTION {
                c.queue[last] = e;
                return;
            }
        }
        if c.len == QUEUE {
            // A client that does not read its events loses new ones, but
            // never a size request: the compositor waits for its answer.
            if event::kind(e) != event::RESIZE {
                return;
            }
            c.queue[(c.head + c.len - 1) % QUEUE] = e;
        } else {
            c.queue[(c.head + c.len) % QUEUE] = e;
            c.len += 1;
        }
        self.events += 1;
        if c.note != 0 {
            let _ = sys::signal(c.note);
        }
    }

    /// Tells windows that gained or lost the keyboard.
    fn refocus(&mut self) {
        let now = self.focused();
        if now != self.told_focus {
            if let Some(o) = self.told_focus {
                self.push(o, event::pack(event::FOCUS, 0, 0));
            }
            if let Some(n) = now {
                self.push(n, event::pack(event::FOCUS, 0, 1));
            }
            self.told_focus = now;
            self.compose(Rect::new(0, 0, W as i32, BAR_H));
        }
    }

    fn raise(&mut self, i: usize) {
        let Some(at) = self.z[..self.nz].iter().position(|&x| x == i) else { return };
        let old = self.focused();
        self.z.copy_within(at + 1..self.nz, at);
        self.z[self.nz - 1] = i;
        let was_min = self.clients[i].minimized;
        self.clients[i].minimized = false;
        if old != Some(i) || was_min {
            self.compose(self.clients[i].extent());
            if let Some(o) = old {
                self.compose(self.clients[o].title_bar());
            }
        }
        self.refocus();
    }

    fn minimize(&mut self, i: usize) {
        self.clients[i].minimized = true;
        if self.drag.is_some_and(|d| d.0 == i) {
            self.drag = None;
        }
        self.compose(self.clients[i].extent());
        if let Some(f) = self.focused() {
            self.compose(self.clients[f].title_bar());
        }
        self.refocus();
    }

    /// The resizable window whose right or bottom edge is at the point
    /// (just inside or outside it), unless a window above covers it.
    fn grip_at(&self, x: i32, y: i32) -> Option<(usize, bool, bool)> {
        for i in self.shown().rev() {
            let c = &self.clients[i];
            let f = c.frame();
            let (r, b) = (f.x + f.w, f.y + f.h);
            let right = (r - GRIP..r + GRIP).contains(&x) && (c.y..b + GRIP).contains(&y);
            let bottom = (b - GRIP..b + GRIP).contains(&y) && (f.x..r + GRIP).contains(&x);
            if c.resizable && (right || bottom) {
                return Some((i, right, bottom));
            }
            if f.has(x, y) {
                return None;
            }
        }
        None
    }

    /// Asks window `i` to take size `w` x `h` (within the screen and its
    /// surface); it shows the new size once it has redrawn
    /// (`Compositor::resized`).
    fn ask_size(&mut self, i: usize, w: i32, h: i32) {
        let c = self.clients[i];
        // The app grows its surface to fit (or answers with a smaller
        // size if it cannot); the screen fits in `MAX_PAGES`.
        let (w, h) = (w.clamp(MIN_W, W as i32 - 2), h.clamp(MIN_H, H as i32 - BAR_H - TITLE_H - 2));
        if c.asked.unwrap_or((c.w, c.h)) == (w, h) {
            return;
        }
        // A newer size replaces one not yet read.
        let cl = &mut self.clients[i];
        if cl.len > 0 && event::kind(cl.queue[(cl.head + cl.len - 1) % QUEUE]) == event::RESIZE {
            cl.len -= 1;
        }
        cl.asked = Some((w, h));
        self.push(i, event::pack(event::RESIZE, 0, w as u64 | (h as u64) << 16));
    }

    /// Maximises window `i`, or puts it back where it was.
    fn toggle_max(&mut self, i: usize) {
        let c = self.clients[i];
        if !c.resizable {
            return;
        }
        let before = c.extent();
        let (to, restore) = match c.restore {
            Some(r) => (r, None),
            None => (
                Rect::new(1, BAR_H + TITLE_H + 1, W as i32 - 2, H as i32 - BAR_H - TITLE_H - 2),
                Some(Rect::new(c.x, c.y, c.w, c.h)),
            ),
        };
        let cl = &mut self.clients[i];
        cl.x = to.x;
        cl.y = to.y;
        cl.restore = restore;
        self.compose(before.union(self.clients[i].extent()));
        self.ask_size(i, to.w, to.h);
    }

    /// What chrome the pointer is over.
    fn hover_at(&self, x: i32, y: i32) -> Hover {
        if y < BAR_H {
            if let Some((k, _)) = self.launcher_buttons().find(|(_, b)| b.has(x, y)) {
                return Hover::Launch(k);
            }
            if let Some((k, _)) = self.task_buttons().find(|(_, r)| r.has(x, y)) {
                return Hover::Task(self.z_order_of_task(k));
            }
            return Hover::None;
        }
        match self.window_at(x, y) {
            Some(i) if self.clients[i].close_button().has(x, y) => Hover::Close(i),
            Some(i) if self.clients[i].min_button().has(x, y) => Hover::Min(i),
            Some(i) if self.clients[i].resizable && self.clients[i].max_button().has(x, y) => Hover::Max(i),
            _ => Hover::None,
        }
    }

    fn hover_rect(&self, h: Hover) -> Option<Rect> {
        match h {
            Hover::None => None,
            Hover::Launch(_) | Hover::Task(_) => Some(Rect::new(0, 0, W as i32, BAR_H)),
            Hover::Close(i) => Some(self.clients[i].close_button()),
            Hover::Min(i) => Some(self.clients[i].min_button()),
            Hover::Max(i) => Some(self.clients[i].max_button()),
        }
    }

    fn launch(&mut self, k: usize) {
        let app = self.apps[k];
        let r = sys::call(cell::SUPERVISOR, cell::LAUNCH, [u64::from_le_bytes(app.cell()), 0, 0, 0]);
        rt::println!(
            "compositor: launcher asked for {}: {}",
            app.as_str(),
            match r.map(|m| m.words[0]) {
                Ok(0) => "started",
                Ok(1) => "already running",
                _ => "refused",
            }
        );
        // Already running: bring its window up.
        if let Ok(1) = r.map(|m| m.words[0])
            && let Some(i) = self.clients.iter().position(|c| c.open && c.name == app)
        {
            self.raise(i);
        }
    }

    fn click(&mut self, down: bool, button: u64) {
        let (x, y) = self.pointer;
        if !down {
            if self.drag.is_some() || self.sizing.is_some() {
                let m = core::mem::take(&mut self.meter);
                let us = |t: u64| t * 1000 / self.khz;
                let total = sys::rdtsc().wrapping_sub(m.start);
                rt::println!(
                    "compositor: {}: {} pointer moves, {} composes in {} ms, {} us per pointer move composing, {} kpixels per move",
                    if self.drag.is_some() { "drag" } else { "resize" },
                    m.moves,
                    m.composes,
                    us(total) / 1000,
                    us(m.ticks) / m.moves.max(1),
                    m.pixels / m.moves.max(1) / 1000
                );
            }
            self.drag = None;
            self.sizing = None;
            if let Some(i) = self.pressed.take() {
                let c = self.clients[i];
                let (wx, wy) = ((x - c.x).clamp(0, c.w - 1), (y - c.y).clamp(0, c.h - 1));
                self.push(i, event::pack(event::BUTTON, event::point(wx, wy), button << 8));
            }
            return;
        }
        rt::println!("compositor: click at ({x}, {y})");
        match self.hover_at(x, y) {
            Hover::Launch(k) => return self.launch(k),
            Hover::Task(i) => {
                if self.focused() == Some(i) {
                    self.minimize(i);
                } else {
                    self.raise(i);
                }
                return;
            }
            Hover::Close(i) => {
                rt::println!("compositor: close asked for {}", self.clients[i].name.as_str());
                self.push(i, event::pack(event::CLOSE, 0, 0));
                return;
            }
            Hover::Min(i) => return self.minimize(i),
            Hover::Max(i) => return self.toggle_max(i),
            Hover::None => {}
        }
        if let Some((i, right, bottom)) = self.grip_at(x, y) {
            self.raise(i);
            self.sizing = Some((i, right, bottom));
            return;
        }
        let Some(i) = self.window_at(x, y) else { return };
        let c = self.clients[i];
        self.raise(i);
        if c.title_bar().has(x, y) {
            // A double click on the title bar maximises or restores.
            let now = sys::rdtsc();
            let (last, at) = self.title_press;
            self.title_press = (i, now);
            if c.resizable && last == i && now.wrapping_sub(at) < self.khz * 400 {
                self.title_press = (usize::MAX, 0);
                return self.toggle_max(i);
            }
            self.drag = Some((i, x - c.x, y - c.y));
        } else if c.body().has(x, y) {
            self.pressed = Some(i);
            self.push(i, event::pack(event::BUTTON, event::point(x - c.x, y - c.y), 1 | button << 8));
        }
    }

    /// Moves the pointer to the position reported since the last SYN.
    fn flush_pointer(&mut self) {
        if let (None, None) = self.moved {
            return;
        }
        let (x, y) = (self.moved.0.unwrap_or(self.pointer.0), self.moved.1.unwrap_or(self.pointer.1));
        self.moved = (None, None);
        self.pointer_to(x, y);
    }

    fn pointer_to(&mut self, x: i32, y: i32) {
        if self.drag.is_some() || self.sizing.is_some() {
            if self.meter.moves == 0 {
                self.meter = Meter { start: sys::rdtsc(), ..Meter::default() };
            }
            self.meter.moves += 1;
        }
        let old = Rect::new(self.pointer.0, self.pointer.1, 11, 16);
        self.pointer = (x.clamp(0, W as i32 - 1), y.clamp(0, H as i32 - 1));
        let (x, y) = self.pointer;
        if let Some((i, right, bottom)) = self.sizing {
            let c = self.clients[i];
            let w = if right { x - c.x } else { c.w };
            let h = if bottom { y - c.y } else { c.h };
            self.compose(old);
            self.compose(Rect::new(x, y, 11, 16));
            return self.ask_size(i, w, h);
        }
        if let Some((i, dx, dy)) = self.drag {
            let before = self.clients[i].extent();
            let c = &mut self.clients[i];
            c.x = (x - dx).clamp(-c.w + 60, W as i32 - 60);
            c.y = (y - dy).clamp(BAR_H + TITLE_H, H as i32 - 20);
            let after = self.clients[i].extent();
            // The window at its new place, and what it uncovered: not the
            // box around both, which for a small move is twice the window.
            self.compose(after);
            for r in minus(before, after).into_iter().flatten() {
                self.compose(r);
            }
            if after.and(old) != Some(old) {
                self.compose(old);
            }
            return;
        }
        self.compose(old);
        self.compose(Rect::new(x, y, 11, 16));
        // Hover highlights on the chrome.
        let h = self.hover_at(x, y);
        if h != self.hover {
            let (a, b) = (self.hover_rect(self.hover), self.hover_rect(h));
            self.hover = h;
            for r in [a, b].into_iter().flatten() {
                self.compose(r);
            }
        }
        // Motion to the window under the pointer, or the one pressed.
        let target = self.pressed.or_else(|| self.window_at(x, y).filter(|&i| self.clients[i].body().has(x, y)));
        if target != self.under {
            if let Some(o) = self.under {
                self.push(o, event::pack(event::LEAVE, 0, 0));
            }
            self.under = target;
        }
        if let Some(i) = target {
            let c = self.clients[i];
            self.push(i, event::pack(event::MOTION, event::point((x - c.x).max(0), (y - c.y).max(0)), 0));
        }
    }

    /// Alt+Tab: the bottom shown window comes to the top.
    fn cycle(&mut self) {
        let bottom = self.shown().next();
        if let Some(i) = bottom {
            self.raise(i);
        }
    }
}

impl Compositor for Desktop {
    fn info(&mut self) -> Result<u64, u64> {
        let (w, h) = if self.on { (W, H) } else { PLAIN };
        Ok(u64::from(w) | u64::from(h) << 16 | 32 << 32)
    }

    fn fill(&mut self, xy: u64, wh: u64, color: u64) -> Result<u64, u64> {
        // Raw screen access, for the plain console before the desktop:
        // never for an app, and for no one once windows are on screen
        // (it could paint over another window's title bar).
        let (kind, name) = self.who(rt::idl::badge());
        if self.on || kind & cell::cellinfo::APP != 0 {
            rt::println!("compositor: refused raw drawing from {}", name.as_str());
            return Err(err::DENIED);
        }
        let (x, y, w, h) = (xy & 0xffff, xy >> 16 & 0xffff, wh & 0xffff, wh >> 16 & 0xffff);
        let mode = if self.on { (W, H) } else { PLAIN };
        if x + w > u64::from(mode.0) || y + h > u64::from(mode.1) {
            return Err(err::INVALID);
        }
        let r = Rect::new(x as i32, y as i32, w as i32, h as i32);
        screen_in(mode, r).fill(r, color as u32);
        Ok(w * h)
    }

    fn input(&mut self, kind: u64, code: u64, value: u64) -> Result<u64, u64> {
        const EV_SYN: u64 = 0;
        const EV_KEY: u64 = 1;
        const EV_REL: u64 = 2;
        const EV_ABS: u64 = 3;
        const REL_WHEEL: u64 = 8;
        const BTN_LEFT: u64 = 0x110;
        const BTN_RIGHT: u64 = 0x111;
        const BTN_MIDDLE: u64 = 0x112;
        const BTN_GEAR_DOWN: u64 = 0x150;
        const BTN_GEAR_UP: u64 = 0x151;
        // Only device drivers speak for the user: an app that calls this
        // is refused, so it cannot type into or click on other windows.
        let (kind_of, name) = self.who(rt::idl::badge());
        if kind_of & cell::cellinfo::DRIVER == 0 {
            rt::println!("compositor: refused input from {}, which is not a driver", name.as_str());
            return Err(err::DENIED);
        }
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
        let wheel = |d: &mut Desktop, steps: i32| {
            let (x, y) = d.pointer;
            if let Some(i) = d.window_at(x, y).filter(|&i| d.clients[i].body().has(x, y)) {
                d.push(i, event::pack(event::WHEEL, 0, steps as u32 as u64));
            }
        };
        let modifier = |code: u64| match code {
            42 | 54 => event::SHIFT,
            29 | 97 => event::CTRL,
            56 | 100 => event::ALT,
            _ => 0,
        };
        // A position takes effect at the end of its report (SYN), so one
        // move is one frame, not one for x and another for y.
        if kind == EV_KEY || kind == EV_SYN {
            self.flush_pointer();
        }
        match (kind, code) {
            (EV_KEY, BTN_LEFT) => self.click(value != 0, 0),
            (EV_KEY, BTN_RIGHT) => self.click(value != 0, 1),
            (EV_KEY, BTN_MIDDLE) => self.click(value != 0, 2),
            (EV_KEY, BTN_GEAR_DOWN) if value != 0 => wheel(self, 1),
            (EV_KEY, BTN_GEAR_UP) if value != 0 => wheel(self, -1),
            (EV_KEY, c) if modifier(c) != 0 => {
                if value != 0 {
                    self.mods |= modifier(c);
                } else {
                    self.mods &= !modifier(c);
                }
            }
            (EV_KEY, 15) if value == 1 && self.mods & event::ALT != 0 => self.cycle(),
            (EV_KEY, c) if value != 0 => {
                if let Some(f) = self.focused() {
                    let ch = match ascii(c as u16, self.mods & event::SHIFT != 0) {
                        Some(ch) if self.mods & (event::CTRL | event::ALT) == 0 => u64::from(ch),
                        _ => 0,
                    };
                    self.push(f, event::pack(event::KEY, ch, c & 0xffff | self.mods << 16));
                }
            }
            (EV_REL, REL_WHEEL) => wheel(self, -(value as u32 as i32)),
            (EV_ABS, 0) => self.moved.0 = Some((value.min(0x7fff) * u64::from(W) / 0x8000) as i32),
            (EV_ABS, 1) => self.moved.1 = Some((value.min(0x7fff) * u64::from(H) / 0x8000) as i32),
            _ => {}
        }
        Ok(0)
    }

    fn open(&mut self, wh: u64, t0: u64, t1: u64) -> Result<u64, u64> {
        let i = self.client(rt::idl::badge()).ok_or(err::INVALID)?;
        let (w, h) = ((wh & 0xffff) as i32, (wh >> 16 & 0xffff) as i32);
        let n = (self.opened % 6) as i32;
        let (kind, name) = self.who(rt::idl::badge());
        let system = kind != 0 && kind & cell::cellinfo::APP == 0;
        let c = &mut self.clients[i];
        if w <= 0 || h <= 0 || (w as u64) * (h as u64) * 4 > c.pages * 4096 || w > W as i32 || h > H as i32 - BAR_H {
            return Err(err::INVALID);
        }
        let mut title = [0u8; 16];
        title[..8].copy_from_slice(&t0.to_le_bytes());
        title[8..].copy_from_slice(&t1.to_le_bytes());
        // Cascade new windows from the upper left, within the screen.
        // A system window (the picker) opens in the middle instead.
        let (x, y) = if system {
            ((W as i32 - w) / 2, (BAR_H + TITLE_H).max((H as i32 + BAR_H + TITLE_H - h) / 2))
        } else {
            let x = (80 + 36 * n).min(W as i32 - w - 20).max(10);
            (x, (BAR_H + TITLE_H + 28 + 30 * n).min(H as i32 - h - 20).max(BAR_H + TITLE_H))
        };
        let resizable = wh & interfaces::RESIZABLE != 0;
        *c = Client { w, h, title, name, system, resizable, open: true, minimized: false, x, y, ..*c };
        self.opened += 1;
        if !self.z[..self.nz].contains(&i) {
            self.z[self.nz] = i;
            self.nz += 1;
        }
        if let Some(o) = self.nz.checked_sub(2).map(|t| self.z[t]) {
            self.compose(self.clients[o].title_bar());
        }
        self.compose(self.clients[i].extent());
        self.compose(Rect::new(0, 0, W as i32, BAR_H));
        self.refocus();
        let c = &self.clients[i];
        rt::println!("compositor: window of {} titled {:?} opened ({w}x{h})", c.name.as_str(), c.title());
        Ok(i as u64)
    }

    fn present(&mut self, xy: u64, wh: u64) -> Result<u64, u64> {
        let i = self.clients.iter().position(|c| c.badge == rt::idl::badge() && c.open).ok_or(err::INVALID)?;
        let c = self.clients[i];
        if c.minimized {
            return Ok(0);
        }
        let r = Rect::new(
            c.x + (xy & 0xffff) as i32,
            c.y + (xy >> 16 & 0xffff) as i32,
            (wh & 0xffff) as i32,
            (wh >> 16 & 0xffff) as i32,
        );
        // Only the body: an app never redraws its title bar or what is
        // outside its window.
        if let Some(r) = r.and(c.body()) {
            self.compose(r);
        }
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
        if self.who(rt::idl::badge()).0 & cell::cellinfo::APP != 0 {
            return Err(err::DENIED);
        }
        if !self.on {
            self.on = true;
            while self.napps < MAX_APPS {
                let r = sys::call(cell::SUPERVISOR, cell::APPS, [self.napps as u64, 0, 0, 0]);
                match r.map(|m| m.words[0]) {
                    Ok(w) if w != cell::REFUSED => {
                        let part = |p| sys::call(cell::SUPERVISOR, cell::APPS, [self.napps as u64, p, 0, 0]);
                        let t = (part(1).map_or(0, |m| m.words[0]), part(2).map_or(0, |m| m.words[0]));
                        self.apps[self.napps] = Name::from_words(w, 0);
                        self.titles[self.napps] = if t.0 == 0 || t.0 == cell::REFUSED {
                            self.apps[self.napps]
                        } else {
                            Name::from_words(t.0, t.1)
                        };
                        self.napps += 1;
                    }
                    _ => break,
                }
            }
            set_mode(W, H);
            self.pointer = (W as i32 / 2, H as i32 / 2);
            self.compose(SCREEN);
            rt::println!("compositor: desktop started ({W}x{H}); launcher has {} apps", self.napps);
        }
        Ok(0)
    }

    fn stats(&mut self) -> Result<u64, u64> {
        Ok(self.redraws & 0xffff_ffff | self.events << 32)
    }

    /// A client's surface frame (mapped into its region, in order) or its
    /// notification.
    fn attach(&mut self, slot: u64) -> Result<u64, u64> {
        self.mark(slot, true);
        let r = self.attach_frame(slot);
        if r.is_err() {
            let _ = sys::delete(slot);
            self.mark(slot, false);
        }
        // The next capability goes to the lowest free slot.
        if let Some(k) = (0..SLOT_COUNT).find(|&k| self.used[k / 64] & 1 << (k % 64) == 0) {
            rt::idl::receive_next_into(SLOT_FIRST + k as u64);
        }
        r
    }

    fn resized(&mut self, wh: u64) -> Result<u64, u64> {
        let i = self.clients.iter().position(|c| c.badge == rt::idl::badge() && c.open).ok_or(err::INVALID)?;
        let (w, h) = ((wh & 0xffff) as i32, (wh >> 16 & 0xffff) as i32);
        let c = self.clients[i];
        if !c.resizable || w <= 0 || h <= 0 || (w as u64) * (h as u64) * 4 > c.pages * 4096 {
            return Err(err::INVALID);
        }
        let before = c.extent();
        let cl = &mut self.clients[i];
        cl.w = w;
        cl.h = h;
        // Done once it answered the last size asked: with that size, or
        // a smaller one if it could not grow.
        let pending = (0..cl.len).any(|k| event::kind(cl.queue[(cl.head + k) % QUEUE]) == event::RESIZE);
        if cl.asked.is_some() && !pending {
            cl.asked = None;
            rt::println!("compositor: {} is now {w}x{h}", cl.name.as_str());
        }
        let after = self.clients[i].extent();
        if !self.clients[i].minimized {
            self.compose(before.union(after));
        }
        Ok(0)
    }

    fn close(&mut self) -> Result<u64, u64> {
        let i = self.clients.iter().position(|c| c.badge == rt::idl::badge()).ok_or(err::NOT_FOUND)?;
        rt::println!("compositor: window of {} closed", self.clients[i].name.as_str());
        self.drop_client(i);
        Ok(0)
    }
}

impl Desktop {
    fn mark(&mut self, slot: u64, used: bool) {
        let Some(k) = slot.checked_sub(SLOT_FIRST).map(|k| k as usize).filter(|&k| k < SLOT_COUNT) else { return };
        if used {
            self.used[k / 64] |= 1 << (k % 64);
        } else {
            self.used[k / 64] &= !(1 << (k % 64));
        }
    }

    fn attach_frame(&mut self, slot: u64) -> Result<u64, u64> {
        let i = self.client(rt::idl::badge()).ok_or(err::INVALID)?;
        let (kind, _, _) = sys::identify(slot).map_err(|_| err::INVALID)?;
        if self.clients[i].open {
            let c = &self.clients[i];
            // Its surface still exists: a resizable window growing (its
            // app was lent more pages, see `Window::set_size`).
            let alive = c.pages > 0 && sys::identify(u64::from(c.slots[c.pages as usize - 1])).is_ok();
            if alive && kind == 2 && c.resizable {
                return self.add_page(i, slot);
            }
            if alive {
                return Err(err::INVALID);
            }
            // The client restarted (its old frames are gone) and is
            // attaching a new surface: drop the old one and its window.
            self.drop_client(i);
            self.clients[i].badge = rt::idl::badge();
        }
        if kind == 7 {
            let old = self.clients[i].note;
            if old != 0 {
                let _ = sys::delete(old);
                self.mark(old, false);
            }
            self.clients[i].note = slot;
            return Ok(0);
        }
        match kind {
            2 => self.add_page(i, slot),
            _ => Err(err::INVALID),
        }
    }

    /// Maps the next page of client `i`'s surface, read-only, after the
    /// ones it has.
    fn add_page(&mut self, i: usize, slot: u64) -> Result<u64, u64> {
        let c = &mut self.clients[i];
        if c.pages as usize >= MAX_PAGES {
            return Err(err::INVALID);
        }
        let at = SURFACES + i as u64 * REGION + c.pages * 4096;
        sys::map(cell::SELF_SPACE, slot, at, rt::abi::perm::READ).map_err(|_| err::INVALID)?;
        c.slots[c.pages as usize] = slot as u16;
        c.pages += 1;
        Ok(c.pages)
    }

    /// Takes client `i`'s window down and gives back its surface.
    fn drop_client(&mut self, i: usize) {
        let ext = self.clients[i].extent();
        let was_open = self.clients[i].open;
        if let Some(at) = self.z[..self.nz].iter().position(|&x| x == i) {
            self.z.copy_within(at + 1..self.nz, at);
            self.nz -= 1;
        }
        let c = self.clients[i];
        for &s in &c.slots[..c.pages as usize] {
            let _ = sys::unmap(u64::from(s));
            let _ = sys::delete(u64::from(s));
            self.mark(u64::from(s), false);
        }
        if c.note != 0 {
            let _ = sys::delete(c.note);
            self.mark(c.note, false);
        }
        self.clients[i] = NONE;
        if self.drag.is_some_and(|d| d.0 == i) {
            self.drag = None;
        }
        if self.sizing.is_some_and(|d| d.0 == i) {
            self.sizing = None;
        }
        if self.pressed == Some(i) {
            self.pressed = None;
        }
        if self.under == Some(i) {
            self.under = None;
        }
        if self.told_focus == Some(i) {
            self.told_focus = None;
        }
        self.hover = Hover::None;
        if was_open {
            self.compose(ext);
            self.compose(Rect::new(0, 0, W as i32, BAR_H));
            if let Some(f) = self.focused() {
                self.compose(self.clients[f].title_bar());
            }
            self.refocus();
        }
    }
}

fn main() -> ! {
    set_mode(PLAIN.0, PLAIN.1);
    let mut d = Desktop {
        on: false,
        clients: [NONE; MAX_CLIENTS],
        z: [0; MAX_CLIENTS],
        nz: 0,
        pointer: (0, 0),
        pressed: None,
        drag: None,
        sizing: None,
        title_press: (usize::MAX, 0),
        under: None,
        hover: Hover::None,
        opened: 0,
        told_focus: None,
        mods: 0,
        redraws: 0,
        meter: Meter::default(),
        moved: (None, None),
        events: 0,
        told: 0,
        khz: sys::tsc_khz().max(1),
        used: [0; SLOT_COUNT / 64],
        apps: [Name::default(); MAX_APPS],
        titles: [Name::default(); MAX_APPS],
        napps: 0,
        known: [(0, 0, Name::default()); MAX_KNOWN],
    };
    d.compose(SCREEN);
    rt::println!("compositor: {}x{}, 32 bits per pixel", PLAIN.0, PLAIN.1);
    serve_compositor(&mut d, cell::SERVE, cell::FIRST_FREE)
}
