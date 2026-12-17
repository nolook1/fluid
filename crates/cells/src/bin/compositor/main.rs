// SPDX-License-Identifier: MPL-2.0
//! Compositor cell: drives the display (QEMU's virtio-vga, see
//! `display.rs`) and puts windows on it.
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
//!
//! Since 0.3.0 the screen has any size between `interfaces::display`'s
//! limits: the size of the window QEMU shows it in (the display's virtio
//! side reports it, see `display.rs`), or the one chosen in Settings.
//! Where windows go is not decided here but by the window manager's
//! policy (`wm`): the compositor feeds it what happens and moves windows
//! to the rectangles it computes. Key bindings for the window manager are
//! caught here, before the focused window sees them; the clipboard is
//! granted from here too, because only here are the user's keys known.

#![no_std]
#![no_main]

mod display;

use cells::Shared;
use cells::ui::{self, Rect, SANS, SANS_BOLD, Surface};
use display::{FRAMEBUFFER, Gpu, set_mode};
use interfaces::desktop::{self as dt, Action, Binding};
use interfaces::settings as st;
use interfaces::{
    Clipboard, ClipboardClient, Compositor, Settings, SettingsClient, clipboard, event, serve_compositor,
};
use rt::cell;
use rt::idl::err;
use rt::sys;

rt::manifest!(
    b"name=compositor\nprovides=display\nuses=settings?,clipboard?\npci=1af4:1050\nirq=msi\nlauncher=yes\nslots=12000\nheap=65\n"
);
rt::cell_main!(main);

/// Before `desktop` the display is in the plain shell's 800x600
/// ([`PLAIN`]), as the framebuffer cell had it. The desktop starts at the
/// size QEMU asks for (or the one chosen in Settings); without either,
/// at [`DEFAULT`].
const PLAIN: (u32, u32) = (800, 600);
const DEFAULT: (u32, u32) = (1024, 768);
/// Heap pages: the band buffer, then the frame shared with the settings
/// service, then the display's (`display::QUEUE_PAGE`..).
const BAND_PAGES: u64 = 60;
const SETTINGS_PAGE: u64 = 60;
const _: () = assert!(display::QUEUE_PAGE == SETTINGS_PAGE + 1 && display::QUEUE_PAGE + display::PAGES == 65);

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
/// Most surface pages per client: a window surface may fill the largest
/// screen below the top bar (about 8.3 MiB).
const MAX_PAGES: usize = cells::window::MAX_PAGES as usize;
const _: () = assert!(MAX_PAGES as u64 * 4096 <= REGION);
const MAX_CLIENTS: usize = 8;
const _: () = assert!(MAX_CLIENTS == wm::MAX);
const QUEUE: usize = 32;
/// Capability slots the compositor hands out to what clients attach:
/// `slots=` in the manifest. They come after the heap frames (`heap=65`).
const SLOT_FIRST: u64 = cell::HEAP_FRAMES + 65;
const SLOT_COUNT: usize = 12000;
/// How long a notification stays up once the user is active again.
const OVERLAY_MS: u64 = 6000;

/// Where each client's surface frames landed, in order: a table of its
/// own (34 KiB), not in `Client`, which is copied around.
static mut SLOTS: [[u16; MAX_PAGES]; MAX_CLIENTS] = [[0; MAX_PAGES]; MAX_CLIENTS];

fn slots(i: usize) -> &'static mut [u16; MAX_PAGES] {
    // SAFETY: the cell has one thread, and no caller keeps the reference
    // across another call of this function for the same client.
    unsafe { &mut *(&raw mut SLOTS).cast::<[u16; MAX_PAGES]>().add(i.min(MAX_CLIENTS - 1)) }
}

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
    /// A system cell's notification (`interfaces::OVERLAY`): no title
    /// bar, above every window, never focused.
    overlay: bool,
    /// When it opened (TSC), and whether it was told to go.
    since: u64,
    expired: bool,
    queue: [u64; QUEUE],
    head: usize,
    len: usize,
}

const NONE: Client = Client {
    badge: 0,
    pages: 0,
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
    overlay: false,
    since: 0,
    expired: false,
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
    fn title_h(&self) -> i32 {
        if self.overlay { 0 } else { TITLE_H }
    }
    fn title_bar(&self) -> Rect {
        Rect::new(self.x, self.y - self.title_h(), self.w, self.title_h())
    }
    /// Frame: title bar, body and the one-pixel border.
    fn frame(&self) -> Rect {
        Rect::new(self.x - 1, self.y - self.title_h() - 1, self.w + 2, self.h + self.title_h() + 2)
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
    Workspace(usize),
    /// The gap between the master column and the stack.
    Split,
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
    /// The screen's size (the plain shell's until the desktop starts).
    sw: i32,
    sh: i32,
    /// Follow QEMU's window (`None`), or this size from Settings.
    fixed: Option<(u32, u32)>,
    /// The size QEMU's window had when the compositor started, before the
    /// plain console's mode: a window that resizes itself to the guest's
    /// mode (QEMU's Cocoa and GTK windows do) reports 800x600 by the time
    /// the desktop starts, which is only the plain console's size.
    initial: Option<(u32, u32)>,
    /// The display's virtio side, for QEMU's window size; absent on a
    /// display without one.
    gpu: Option<Gpu>,
    clients: [Client; MAX_CLIENTS],
    /// Open windows, bottom to top (client indices), minimised ones too.
    /// Overlays are always above the rest.
    z: [usize; MAX_CLIENTS],
    nz: usize,
    pointer: (i32, i32),
    /// The window a press went to: it gets the release and the motion
    /// in between, wherever the pointer goes.
    pressed: Option<usize>,
    /// Dragging window `.0`, grabbed at offset `.1`; `.3`: with the
    /// bindings' modifier (it floats where it is let go).
    drag: Option<(usize, i32, i32, bool)>,
    /// Resizing window `.0` by its right (`.1`) and/or bottom (`.2`)
    /// edge.
    sizing: Option<(usize, bool, bool)>,
    /// Dragging the split between the master column and the stack.
    splitting: bool,
    /// The tile a dragged window would snap into if let go now.
    snap: Option<Rect>,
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
    used: [u64; SLOT_COUNT.div_ceil(64)],
    /// The launcher's apps, from the supervisor when the desktop starts.
    apps: [Name; MAX_APPS],
    /// What the launcher calls them (their manifests' `title=`, or their
    /// names).
    titles: [Name; MAX_APPS],
    napps: usize,
    /// What the supervisor said about cells that called: badge, kind.
    known: [(u64, u64, Name); MAX_KNOWN],
    /// The window manager's policy: where windows go.
    wm: wm::World,
    /// The bindings' modifier (`event::ALT` or `event::SUPER`), and the
    /// bindings.
    modkey: u64,
    binds: [(Binding, Action); dt::ACTIONS.len()],
    /// The settings service (with a frame attached) and the clipboard.
    settings: Option<SettingsClient>,
    clipboard: Option<ClipboardClient>,
    /// What the shadow layout would have done differently, and how often
    /// it was compared (logged at `stats`).
    shadow: (u64, u64),
}

/// The screen in mode `(w, h)` as a surface, drawing only inside `clip`.
fn screen_in((w, h): (u32, u32), clip: Rect) -> Surface {
    // SAFETY: the framebuffer holds w x h pixels (at most the largest
    // screen) in the mapped BAR 0.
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
/// a window being dragged never shows half-drawn. As many rows of the
/// screen's width as [`BAND_PAGES`] hold, at most 64.
fn band_rows(sw: i32) -> i32 {
    ((BAND_PAGES * 4096 / 4) as i32 / sw.max(1)).min(64)
}
const _: () = assert!(BAND_PAGES * 4096 / 4 >= interfaces::display::MAX_W as u64 * 32);

/// A surface for strip `r` of a screen `sw` wide, drawn into the band
/// buffer.
fn band(r: Rect, sw: i32, sh: i32) -> Surface {
    let buf = rt::cell::heap(0) as *mut u32;
    // SAFETY: the clip is `r`, whose rows (at most `band_rows`, from r.y)
    // map to the band buffer's pixels: pixel (x, y) is at
    // buf + (y - r.y) * sw + x.
    let mut s = unsafe { Surface::new(buf.wrapping_sub((r.y * sw) as usize), sw as u32, sh as u32) };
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

/// Copies strip `r` from the band buffer to the screen (`sw` wide), but
/// for the parts in `direct`.
fn blit(r: Rect, direct: &Direct, sw: i32) {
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
            let from = buf + (((y - r.y) * sw + x) * 4) as u64;
            let to = FRAMEBUFFER + ((y * sw + x) * 4) as u64;
            // SAFETY: a span inside the band buffer and inside the screen
            // (plain framebuffer memory), which do not overlap.
            unsafe { core::ptr::copy_nonoverlapping(from as *const u32, to as *mut u32, (end - x) as usize) };
            x = end;
        }
    }
}

fn desk_color(y: i32, sh: i32) -> u32 {
    let t = (y.clamp(0, sh) as u32 * 255) / sh.max(1) as u32;
    ui::mix(DESK_TOP, DESK_BOTTOM, t)
}

/// The bindings as the defaults say.
fn default_binds() -> [(Binding, Action); dt::ACTIONS.len()] {
    let mut b = [(Binding::default(), Action::Zoom); dt::ACTIONS.len()];
    for (k, (_, action, default, _)) in dt::ACTIONS.iter().enumerate() {
        b[k] = (dt::parse(default.as_bytes()).unwrap_or_default(), *action);
    }
    b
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
    fn screen(&self) -> Rect {
        Rect::new(0, 0, self.sw, self.sh)
    }

    /// Where windows go: the screen below the top bar.
    fn area(&self) -> wm::Rect {
        wm::Rect::new(0, BAR_H, self.sw, self.sh - BAR_H)
    }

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

    /// The workspace buttons, at the right end of the top bar.
    fn workspace_buttons(&self) -> impl Iterator<Item = (usize, Rect)> + '_ {
        let x0 = self.sw - 12 - wm::WORKSPACES as i32 * 28;
        (0..wm::WORKSPACES).map(move |k| (k, Rect::new(x0 + k as i32 * 28, 5, 24, BAR_H - 10)))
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

    /// Whether window `i` is on screen now: open, not minimised, and on
    /// the workspace shown (as the window manager says), or an overlay.
    fn visible(&self, i: usize) -> bool {
        let c = &self.clients[i];
        c.open && !c.minimized && (c.overlay || self.wm.body(i as u8).is_some())
    }

    /// Windows that are shown, bottom to top.
    fn shown(&self) -> impl DoubleEndedIterator<Item = usize> + '_ {
        self.z[..self.nz].iter().copied().filter(|&i| self.visible(i))
    }

    /// The window with the keyboard: the topmost shown, overlays aside.
    fn focused(&self) -> Option<usize> {
        self.shown().rev().find(|&i| !self.clients[i].overlay)
    }

    /// The window whose frame is at a point, topmost first.
    fn window_at(&self, x: i32, y: i32) -> Option<usize> {
        self.shown().rev().find(|&i| self.clients[i].frame().has(x, y))
    }

    /// Redraws everything inside `r`, bottom to top.
    fn compose(&mut self, r: Rect) {
        let t0 = sys::rdtsc();
        self.compose_untimed(r);
        let screen = self.screen();
        let m = &mut self.meter;
        m.composes += 1;
        m.ticks += sys::rdtsc().wrapping_sub(t0);
        m.pixels += r.and(screen).map_or(0, |r| (r.w * r.h) as u64);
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
        let Some(r) = r.and(self.screen()) else { return };
        // A window whose app was stopped (it crashed, and its memory went
        // back) has lost its frames: drop it before reading them. Its
        // frames cannot go away during the reading, because no app runs
        // while the compositor does (it has the higher priority).
        if let Some(dead) = (0..MAX_CLIENTS).find(|&i| {
            let c = &self.clients[i];
            c.open && c.pages > 0 && sys::identify(u64::from(slots(i)[c.pages as usize - 1])).is_err()
        }) {
            rt::println!("compositor: the app behind window {} went away", self.clients[dead].name.as_str());
            self.drop_client(dead);
            return self.compose_untimed(r);
        }
        let rows = band_rows(self.sw);
        let mut y = r.y;
        while y < r.y + r.h {
            let strip = Rect::new(r.x, y, r.w, rows.min(r.y + r.h - y));
            let direct = self.compose_band(strip);
            blit(strip, &direct, self.sw);
            y += rows;
        }
    }

    /// Draws strip `r` (at most `band_rows`) into the band buffer.
    fn compose_band(&mut self, r: Rect) -> Direct {
        // Only what no window frame above covers is drawn: the desktop
        // under a window, and a window under another, are skipped.
        let mut direct = Direct::default();
        let mut s = band(r, self.sw, self.sh);
        let (spans, n) = self.uncovered(r, 0);
        for &sp in &spans[..n] {
            for y in sp.y..sp.y + sp.h {
                s.fill(Rect::new(sp.x, y, sp.w, 1), desk_color(y, self.sh));
            }
        }
        let focused = self.focused();
        for zi in 0..self.nz {
            let i = self.z[zi];
            let c = self.clients[i];
            let Some(e) = c.extent().and(r).filter(|_| self.visible(i)) else { continue };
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
            if !self.visible(j) || f.y > r.y || f.y + f.h < r.y + r.h {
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
        self.shadow(s, c.frame());
        let f = c.frame();
        s.frame(f, if c.overlay { SYSTEM_ACCENT } else { BORDER });
        // Title bar, its text and buttons.
        let tb = c.title_bar();
        if !c.overlay && tb.and(sp).is_some() {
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
        let Some(b) = c.body().and(sp) else { return };
        if c.asked.is_some() {
            s.fill(b, 0x00f4_f5f7);
            return;
        }
        let base = SURFACES + i as u64 * REGION;
        let sw = self.sw as u64;
        // Nothing drawn over it (no shadow of a window above, not the
        // pointer, no snap outline): it goes straight to the screen, which
        // then changes only from old pixels to finished ones, and it is
        // copied once, not twice.
        let (px, py) = self.pointer;
        let over = Rect::new(px, py, 11, 16).and(b).is_some()
            || self.snap.is_some_and(|t| t.and(b).is_some())
            || self.z[zi + 1..self.nz].iter().any(|&j| self.visible(j) && self.clients[j].extent().and(b).is_some());
        if !over && direct.n < direct.r.len() {
            direct.r[direct.n] = b;
            direct.n += 1;
            for y in b.y..b.y + b.h {
                let row = base + ((y - c.y) as u64 * c.w as u64 + (b.x - c.x) as u64) * 4;
                let out = FRAMEBUFFER + (y as u64 * sw + b.x as u64) * 4;
                // SAFETY: inside the client's surface (as below) and
                // inside the screen.
                unsafe { core::ptr::copy_nonoverlapping(row as *const u32, out as *mut u32, b.w as usize) };
            }
            return;
        }
        for y in b.y..b.y + b.h {
            let row = base + ((y - c.y) as u64 * c.w as u64 + (b.x - c.x) as u64) * 4;
            let out = rt::cell::heap(0) + ((y - r.y) as u64 * sw + b.x as u64) * 4;
            // SAFETY: inside the client's surface (w * h pixels, checked
            // against its attached pages in `open`) and inside the band
            // buffer (`b` lies inside span `sp`, inside strip `r`). The
            // app does not run while this copies (one processor, and the
            // compositor has the higher priority), so a plain copy reads
            // a settled surface.
            unsafe { core::ptr::copy_nonoverlapping(row as *const u32, out as *mut u32, b.w as usize) };
        }
    }

    /// The top bar, the snap outline and the pointer, above everything,
    /// in strip `r`.
    fn draw_top(&self, s: &mut Surface, r: Rect) {
        let bar = Rect::new(0, 0, self.sw, BAR_H);
        if bar.and(r).is_some() {
            self.draw_bar(s);
        }
        // Where a dragged window would snap to.
        if let Some(t) = self.snap.filter(|t| t.and(r).is_some()) {
            for k in 0..3 {
                s.frame(t.inset(k), SYSTEM_ACCENT);
            }
            s.shade(t.inset(3), SYSTEM_ACCENT, 40);
        }
        // While the split is dragged: a line where it will go.
        if self.splitting {
            let a = self.area();
            s.fill(Rect::new(self.pointer.0 - 1, a.y, 3, a.h), SYSTEM_ACCENT);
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
        s.fill(Rect::new(0, 0, self.sw, BAR_H), BAR);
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
            let i = self.task(k);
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
        // The workspaces, and how the one shown lays windows out: tiles
        // (as dwm's `[]=`) or floating (`><>`).
        let cur = self.wm.current as usize;
        let mode = if self.wm.ws[cur].tiling { "[]=" } else { "><>" };
        let first = self.workspace_buttons().next().map_or(self.sw, |(_, r)| r.x);
        s.text(&SANS, first - 8 - SANS.width(mode) as i32, (BAR_H - i32::from(SANS.line)) / 2, mode, BAR_MUTED);
        for (k, r) in self.workspace_buttons() {
            let used =
                self.clients.iter().enumerate().any(|(i, c)| c.open && self.wm.workspace_of(i as u8) == Some(k as u8));
            let fill = if k == cur {
                0x0030_4a78
            } else if self.hover == Hover::Workspace(k) {
                BAR_HOVER
            } else {
                BAR_BUTTON
            };
            s.round(r, 5, fill);
            let label = [b'1' + k as u8];
            let t = core::str::from_utf8(&label[..]).unwrap_or("?");
            s.text_center(&SANS, r, t, if used || k == cur { BAR_TEXT } else { BAR_MUTED });
            if used {
                s.fill(Rect::new(r.x + r.w / 2 - 3, r.y + r.h - 3, 6, 2), BAR_TEXT);
            }
        }
    }

    /// The windows on the top bar: those of the workspace shown (and
    /// sticky ones), in client order, so that raising a window does not
    /// reorder the bar.
    fn tasks(&self) -> impl Iterator<Item = usize> + '_ {
        (0..MAX_CLIENTS).filter(|&i| {
            let c = &self.clients[i];
            let ws = self.wm.workspace_of(i as u8);
            c.open && !c.overlay && (ws == Some(self.wm.current) || ws == Some(wm::STICKY))
        })
    }

    fn task(&self, k: usize) -> usize {
        self.tasks().nth(k).unwrap_or(0)
    }

    fn task_buttons(&self) -> impl Iterator<Item = (usize, Rect)> + '_ {
        let n = self.tasks().count();
        let x0 = self.tasks_x();
        let end = self.workspace_buttons().next().map_or(self.sw, |(_, r)| r.x) - 40;
        let w = (((end - x0 - 12) / n.max(1) as i32) - 6).min(150);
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
            self.compose(Rect::new(0, 0, self.sw, BAR_H));
        }
    }

    /// Puts window `i` on top of the z-order, below any overlays.
    fn lift(&mut self, i: usize) {
        let Some(at) = self.z[..self.nz].iter().position(|&x| x == i) else { return };
        self.z.copy_within(at + 1..self.nz, at);
        self.z[self.nz - 1] = i;
        self.restack();
    }

    /// Keeps the z-order in layers, each in its own order: tiles at the
    /// bottom, floating windows (and system windows such as the picker)
    /// above them, overlays on top.
    fn restack(&mut self) {
        let layer = |d: &Desktop, i: usize| {
            let c = &d.clients[i];
            if c.overlay {
                2
            } else if c.system || d.wm.is_floating(i as u8) {
                1
            } else {
                0
            }
        };
        // Insertion sort: stable, and the list is short.
        for k in 1..self.nz {
            let mut j = k;
            while j > 0 && layer(self, self.z[j - 1]) > layer(self, self.z[j]) {
                self.z.swap(j - 1, j);
                j -= 1;
            }
        }
    }

    fn raise(&mut self, i: usize) {
        if !self.z[..self.nz].contains(&i) {
            return;
        }
        // A window on another workspace: show that workspace.
        if let Some(ws) = self.wm.workspace_of(i as u8).filter(|&w| w != self.wm.current && w != wm::STICKY) {
            self.wm.apply(wm::Input::Show(ws));
            self.sync();
        }
        let old = self.focused();
        self.lift(i);
        let was_min = self.clients[i].minimized;
        self.clients[i].minimized = false;
        if was_min {
            self.wm.apply(wm::Input::Hide { client: i as u8, hidden: false });
            self.sync();
        }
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
        self.wm.apply(wm::Input::Hide { client: i as u8, hidden: true });
        self.sync();
        self.refocus();
    }

    /// The floating window whose right or bottom edge is at the point
    /// (just inside or outside it), unless a window above covers it.
    /// Tiled windows are sized by the layout, not by their edges.
    fn grip_at(&self, x: i32, y: i32) -> Option<(usize, bool, bool)> {
        for i in self.shown().rev() {
            let c = &self.clients[i];
            let f = c.frame();
            let (r, b) = (f.x + f.w, f.y + f.h);
            let right = (r - GRIP..r + GRIP).contains(&x) && (c.y..b + GRIP).contains(&y);
            let bottom = (b - GRIP..b + GRIP).contains(&y) && (f.x..r + GRIP).contains(&x);
            if c.resizable && !c.overlay && self.wm.is_floating(i as u8) && (right || bottom) {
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
        let (w, h) = (w.clamp(MIN_W, self.sw - 2), h.clamp(MIN_H, self.sh - BAR_H - TITLE_H - 2));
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

    /// Tells the window manager where floating window `i` is now.
    fn floated(&mut self, i: usize) {
        let c = self.clients[i];
        let (w, h) = c.asked.unwrap_or((c.w, c.h));
        self.wm.apply(wm::Input::Floated { client: i as u8, body: wm::Rect::new(c.x, c.y, w, h) });
    }

    /// Moves every window to where the window manager says, asks the
    /// ones whose size changed to redraw at it, and redraws the screen.
    fn sync(&mut self) {
        for i in 0..MAX_CLIENTS {
            let c = self.clients[i];
            if !c.open || c.overlay || self.drag.is_some_and(|d| d.0 == i) || self.sizing.is_some_and(|d| d.0 == i) {
                continue;
            }
            let Some(b) = self.wm.body(i as u8) else { continue };
            let cl = &mut self.clients[i];
            cl.x = b.x;
            cl.y = b.y;
            if !self.wm.is_floating(i as u8) {
                cl.restore = None;
            }
            if c.resizable && (b.w, b.h) != c.asked.unwrap_or((c.w, c.h)) {
                self.ask_size(i, b.w, b.h);
            }
        }
        self.compose(self.screen());
        self.refocus();
    }

    /// Feeds the window manager an input and applies what it decided.
    fn manage(&mut self, input: wm::Input) -> wm::Outcome {
        let r = self.wm.apply(input);
        if r != wm::Outcome::Ignored {
            // The shadow layout, compared on a copy (roadmap [17]): never
            // shown, only counted.
            let real = self.wm.summary();
            let other = self.wm.shadow(wm::Layout::Columns);
            self.shadow.1 += 1;
            if other.too_small != real.too_small {
                self.shadow.0 += 1;
            }
            rt::println!("wm: {:?} -> {:?}", input, r);
            self.restack();
            self.sync();
        }
        r
    }

    /// Maximises window `i` (floating it first), or puts it back where it
    /// was.
    fn toggle_max(&mut self, i: usize) {
        let c = self.clients[i];
        if !c.resizable || c.overlay {
            return;
        }
        if !self.wm.is_floating(i as u8) {
            self.floated(i);
            self.wm.apply(wm::Input::ToggleFloating { client: i as u8 });
        }
        let c = self.clients[i];
        let before = c.extent();
        let (to, restore) = match c.restore {
            Some(r) => (r, None),
            None => (
                Rect::new(1, BAR_H + TITLE_H + 1, self.sw - 2, self.sh - BAR_H - TITLE_H - 2),
                Some(Rect::new(c.x, c.y, c.w, c.h)),
            ),
        };
        let cl = &mut self.clients[i];
        cl.x = to.x;
        cl.y = to.y;
        cl.restore = restore;
        self.ask_size(i, to.w, to.h);
        self.wm.apply(wm::Input::Floated { client: i as u8, body: wm::Rect::new(to.x, to.y, to.w, to.h) });
        self.compose(before.union(self.clients[i].extent()));
        self.sync();
    }

    /// The split between the master column and the stack of the
    /// workspace shown, if it has both.
    fn split(&self) -> Option<Rect> {
        let ws = self.wm.ws[self.wm.current as usize];
        let (_, n) = self.wm.tiled(self.wm.current);
        if !ws.tiling || ws.nmaster == 0 || n <= ws.nmaster as usize {
            return None;
        }
        let m = wm::tile(wm::Layout::MasterStack, self.area(), n, ws.nmaster as usize, ws.mfact.into(), 0);
        Some(Rect::new(m.x + m.w, m.y, wm::GAP, m.h))
    }

    /// What chrome the pointer is over.
    fn hover_at(&self, x: i32, y: i32) -> Hover {
        if y < BAR_H {
            if let Some((k, _)) = self.launcher_buttons().find(|(_, b)| b.has(x, y)) {
                return Hover::Launch(k);
            }
            if let Some((k, _)) = self.task_buttons().find(|(_, r)| r.has(x, y)) {
                return Hover::Task(self.task(k));
            }
            if let Some((k, _)) = self.workspace_buttons().find(|(_, r)| r.has(x, y)) {
                return Hover::Workspace(k);
            }
            return Hover::None;
        }
        match self.window_at(x, y) {
            Some(i) if self.clients[i].overlay => Hover::None,
            Some(i) if self.clients[i].close_button().has(x, y) => Hover::Close(i),
            Some(i) if self.clients[i].min_button().has(x, y) => Hover::Min(i),
            Some(i) if self.clients[i].resizable && self.clients[i].max_button().has(x, y) => Hover::Max(i),
            None if self.split().is_some_and(|r| r.inset(-2).has(x, y)) => Hover::Split,
            _ => Hover::None,
        }
    }

    fn hover_rect(&self, h: Hover) -> Option<Rect> {
        match h {
            Hover::None | Hover::Split => None,
            Hover::Launch(_) | Hover::Task(_) | Hover::Workspace(_) => Some(Rect::new(0, 0, self.sw, BAR_H)),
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
        // Already running: bring its window up (on its workspace).
        if let Ok(1) = r.map(|m| m.words[0])
            && let Some(i) = self.clients.iter().position(|c| c.open && c.name == app)
        {
            self.raise(i);
        }
    }

    /// A drag of window `i` by its title bar (or with the modifier)
    /// ended with the pointer at `(x, y)`.
    fn dropped(&mut self, i: usize, x: i32, y: i32, with_mod: bool) {
        let c = self.clients[i];
        let tiling = self.wm.ws[self.wm.current as usize].tiling;
        let keep_floating = with_mod || self.mods & event::SHIFT != 0;
        if tiling && !c.system && !keep_floating {
            match self.manage(wm::Input::Drop { client: i as u8, x, y }) {
                wm::Outcome::Done => return,
                wm::Outcome::Floated => return self.floated(i),
                _ => {}
            }
        }
        if self.wm.is_floating(i as u8) {
            self.floated(i);
            self.sync();
        } else if keep_floating {
            // A tiled window moved with the modifier (or Shift) floats
            // where it was let go.
            self.floated(i);
            self.manage(wm::Input::ToggleFloating { client: i as u8 });
        } else {
            // Not over a tile: back to its own.
            self.sync();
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
            if self.splitting {
                self.splitting = false;
                let a = self.area();
                let inner_w = (a.w - 3 * wm::GAP).max(1);
                let want = ((x - a.x - wm::GAP) * 1000 / inner_w).clamp(100, 900);
                let have = i32::from(self.wm.ws[self.wm.current as usize].mfact);
                if self.manage(wm::Input::Mfact((want - have) as i16)) == wm::Outcome::Ignored {
                    self.compose(self.screen());
                }
                return;
            }
            if let Some(snap) = self.snap.take() {
                self.compose(snap);
            }
            if let Some((i, _, _, with_mod)) = self.drag.take() {
                self.dropped(i, x, y, with_mod);
            }
            if let Some((i, _, _)) = self.sizing.take() {
                self.floated(i);
            }
            if let Some(i) = self.pressed.take() {
                let c = self.clients[i];
                let (wx, wy) = ((x - c.x).clamp(0, c.w - 1), (y - c.y).clamp(0, c.h - 1));
                self.push(i, event::pack(event::BUTTON, event::point(wx, wy), button << 8));
            }
            return;
        }
        rt::println!("compositor: click at ({x}, {y})");
        // With the bindings' modifier: left moves a window (it floats),
        // right resizes a floating one, wherever on it the press is.
        if self.mods & self.modkey != 0
            && let Some(i) = self.window_at(x, y).filter(|&i| !self.clients[i].overlay && !self.clients[i].system)
        {
            self.raise(i);
            let c = self.clients[i];
            if button == 1 && c.resizable {
                if !self.wm.is_floating(i as u8) {
                    self.floated(i);
                    self.manage(wm::Input::ToggleFloating { client: i as u8 });
                }
                self.sizing = Some((i, true, true));
            } else if button == 0 {
                self.drag = Some((i, x - c.x, y - c.y, true));
            }
            return;
        }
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
            Hover::Workspace(k) => {
                self.manage(wm::Input::Show(k as u8));
                return;
            }
            Hover::Close(i) => {
                rt::println!("compositor: close asked for {}", self.clients[i].name.as_str());
                self.push(i, event::pack(event::CLOSE, 0, 0));
                return;
            }
            Hover::Min(i) => return self.minimize(i),
            Hover::Max(i) => return self.toggle_max(i),
            Hover::Split => {
                self.splitting = true;
                return;
            }
            Hover::None => {}
        }
        if let Some((i, right, bottom)) = self.grip_at(x, y) {
            self.raise(i);
            self.sizing = Some((i, right, bottom));
            return;
        }
        let Some(i) = self.window_at(x, y) else { return };
        let c = self.clients[i];
        if !c.overlay {
            self.raise(i);
        }
        if !c.overlay && c.title_bar().has(x, y) {
            // A double click on the title bar maximises or restores.
            let now = sys::rdtsc();
            let (last, at) = self.title_press;
            self.title_press = (i, now);
            if c.resizable && last == i && now.wrapping_sub(at) < self.khz * 400 {
                self.title_press = (usize::MAX, 0);
                return self.toggle_max(i);
            }
            self.drag = Some((i, x - c.x, y - c.y, false));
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

    /// The tile a window dragged by its title bar would snap into, with
    /// the pointer at `(x, y)`.
    fn snap_at(&self, i: usize, x: i32, y: i32) -> Option<Rect> {
        let tiling = self.wm.ws[self.wm.current as usize].tiling;
        if !tiling || self.clients[i].system || self.mods & event::SHIFT != 0 {
            return None;
        }
        let (tiled, n) = self.wm.tiled(self.wm.current);
        tiled[..n].iter().filter_map(|e| self.wm.out.get(*e).copied().zip(self.wm.win.get(*e).copied())).find_map(
            |(b, w)| {
                let f = wm::frame_of(b);
                (usize::from(w.client) != i && f.has(x, y)).then(|| Rect::new(f.x, f.y, f.w, f.h))
            },
        )
    }

    fn pointer_to(&mut self, x: i32, y: i32) {
        if self.drag.is_some() || self.sizing.is_some() {
            if self.meter.moves == 0 {
                self.meter = Meter { start: sys::rdtsc(), ..Meter::default() };
            }
            self.meter.moves += 1;
        }
        let old = Rect::new(self.pointer.0, self.pointer.1, 11, 16);
        self.pointer = (x.clamp(0, self.sw - 1), y.clamp(0, self.sh - 1));
        let (x, y) = self.pointer;
        if self.splitting {
            let a = self.area();
            self.compose(Rect::new(old.x - 1, a.y, 3, a.h));
            self.compose(old);
            self.compose(Rect::new(x - 1, a.y, 3, a.h));
            self.compose(Rect::new(x, y, 11, 16));
            return;
        }
        if let Some((i, right, bottom)) = self.sizing {
            let c = self.clients[i];
            let w = if right { x - c.x } else { c.w };
            let h = if bottom { y - c.y } else { c.h };
            self.compose(old);
            self.compose(Rect::new(x, y, 11, 16));
            return self.ask_size(i, w, h);
        }
        if let Some((i, dx, dy, with_mod)) = self.drag {
            let before = self.clients[i].extent();
            let (sw, sh) = (self.sw, self.sh);
            let c = &mut self.clients[i];
            c.x = (x - dx).clamp(-c.w + 60, sw - 60);
            c.y = (y - dy).clamp(BAR_H + TITLE_H, sh - 20);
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
            let snap = if with_mod { None } else { self.snap_at(i, x, y) };
            if snap != self.snap {
                let was = core::mem::replace(&mut self.snap, snap);
                for r in [was, snap].into_iter().flatten() {
                    self.compose(r);
                }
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

    /// The windows of the workspace shown, in the window manager's
    /// order, and where the focused one is among them.
    fn ring(&self) -> ([u8; wm::MAX], usize, Option<usize>) {
        let (list, n) = self.wm.clients(self.wm.current);
        let at = self.focused().and_then(|f| list[..n].iter().position(|&c| usize::from(c) == f));
        (list, n, at)
    }

    /// Does what a key binding says.
    fn act(&mut self, action: Action) {
        let focused = self.focused().filter(|&i| !self.clients[i].system);
        let f = focused.map(|i| i as u8);
        rt::println!("compositor: binding {:?}", action);
        match action {
            Action::FocusNext | Action::FocusPrev => {
                let (list, n, at) = self.ring();
                if n > 0 {
                    let k = match (at, action) {
                        (Some(k), Action::FocusNext) => (k + 1) % n,
                        (Some(k), _) => (k + n - 1) % n,
                        (None, _) => 0,
                    };
                    self.raise(usize::from(list[k]));
                }
            }
            Action::Zoom => {
                if let Some(c) = f {
                    self.manage(wm::Input::Zoom { client: c });
                }
            }
            Action::MoveDown | Action::MoveUp => {
                if let Some(c) = f {
                    self.manage(wm::Input::Shift { client: c, down: action == Action::MoveDown });
                }
            }
            Action::Shrink => {
                self.manage(wm::Input::Mfact(-50));
            }
            Action::Grow => {
                self.manage(wm::Input::Mfact(50));
            }
            Action::MoreMasters => {
                self.manage(wm::Input::Masters(1));
            }
            Action::FewerMasters => {
                self.manage(wm::Input::Masters(-1));
            }
            Action::ToggleMode => {
                self.manage(wm::Input::ToggleMode);
            }
            Action::ToggleFloating => {
                if let Some(c) = f {
                    self.floated(c.into());
                    self.manage(wm::Input::ToggleFloating { client: c });
                }
            }
            Action::Close => {
                if let Some(i) = focused {
                    rt::println!("compositor: close asked for {}", self.clients[i].name.as_str());
                    self.push(i, event::pack(event::CLOSE, 0, 0));
                }
            }
            Action::Maximize => {
                if let Some(i) = focused {
                    self.toggle_max(i);
                }
            }
            Action::Workspace(n) => {
                self.manage(wm::Input::Show(n));
            }
            Action::SendTo(n) => {
                if let Some(c) = f {
                    self.manage(wm::Input::MoveTo { client: c, workspace: n });
                }
            }
        }
    }

    /// A key went down: a binding of the window manager's, the
    /// clipboard's keys, or the focused window's.
    fn key(&mut self, code: u64) {
        let mods = self.mods;
        if let Some(&(_, action)) = self.binds.iter().find(|(b, _)| b.matches(code as u16, mods, self.modkey)) {
            return self.act(action);
        }
        let Some(f) = self.focused() else { return };
        // Copy, cut and paste (with Shift too, as terminals use): the
        // focused window's cell may make that one call, now that the user
        // asked for it.
        const C: u64 = 46;
        const X: u64 = 45;
        const V: u64 = 47;
        if mods & (event::CTRL | event::ALT | event::SUPER) == event::CTRL
            && matches!(code, C | X | V)
            && let Some(clip) = self.clipboard.as_mut()
        {
            let kind = if code == V { clipboard::PASTE } else { clipboard::COPY };
            let _ = clip.grant(self.clients[f].badge, kind);
        }
        let ch = match ascii(code as u16, mods & event::SHIFT != 0) {
            Some(ch) if mods & (event::CTRL | event::ALT | event::SUPER) == 0 => u64::from(ch),
            _ => 0,
        };
        self.push(f, event::pack(event::KEY, ch, code & 0xffff | mods << 16));
    }

    /// Reads a key of the system's settings; its value's length in the
    /// settings frame.
    fn setting(&mut self, key: &str) -> Option<&'static [u8]> {
        let s = self.settings.as_mut()?;
        let f = Shared(cell::heap(SETTINGS_PAGE)).bytes();
        f[st::KEY..st::KEY + key.len()].copy_from_slice(key.as_bytes());
        let n = s.get(st::SYSTEM, key.len() as u64).ok()? as usize;
        Some(&f[st::VALUE..st::VALUE + n.min(st::VALUE_MAX)])
    }

    /// Takes the system's display and desktop settings.
    fn load_settings(&mut self) {
        let display = self.setting(dt::DISPLAY).and_then(interfaces::display::parse);
        self.fixed = display.map(|(w, h)| interfaces::display::clamp_to(w, h, crate::display::pixels()));
        self.modkey = match self.setting(dt::MOD) {
            Some(b"super") => event::SUPER,
            _ => event::ALT,
        };
        let nofit = match self.setting(dt::NOFIT) {
            Some(b"refuse") => wm::NoFit::Refuse,
            _ => wm::NoFit::Float,
        };
        self.wm.apply(wm::Input::NoFit(nofit));
        // Workspaces with no windows yet start as the setting says.
        let tiling = self.setting(dt::MODE) != Some(b"floating");
        for ws in 0..wm::WORKSPACES {
            let empty = !(0..MAX_CLIENTS).any(|i| self.wm.workspace_of(i as u8) == Some(ws as u8));
            if empty {
                self.wm.ws[ws].tiling = tiling;
            }
        }
        self.binds = default_binds();
        let mut changed = 0;
        for (k, (name, _, _, _)) in dt::ACTIONS.iter().enumerate() {
            let mut key = [0u8; st::KEY_MAX];
            let n = dt::BIND.len() + name.len();
            key[..dt::BIND.len()].copy_from_slice(dt::BIND.as_bytes());
            key[dt::BIND.len()..n].copy_from_slice(name.as_bytes());
            let key = core::str::from_utf8(&key[..n]).unwrap_or("");
            if let Some(b) = self.setting(key).and_then(dt::parse) {
                self.binds[k].0 = b;
                changed += 1;
            }
        }
        rt::println!(
            "compositor: settings: display {}, modifier {}, what does not fit {}, {} bindings changed",
            match self.fixed {
                Some(_) => "fixed",
                None => "follows the window",
            },
            if self.modkey == event::SUPER { "super" } else { "alt" },
            if nofit == wm::NoFit::Refuse { "is refused" } else { "floats" },
            changed
        );
    }

    /// The size the screen should have now.
    fn wanted_size(&mut self) -> (u32, u32) {
        if let Some(s) = self.fixed {
            return s;
        }
        let mut size = self.gpu.as_mut().and_then(Gpu::preferred);
        // The first time (the desktop starting), a window that only
        // mirrors the plain console's mode gets its own size back.
        let initial = self.initial.take();
        if size == Some(PLAIN) && initial.is_some() {
            size = initial;
        }
        let (w, h) = size.unwrap_or(DEFAULT);
        interfaces::display::clamp_to(w, h, crate::display::pixels())
    }

    /// Gives the screen a new size: the mode, the window manager's area,
    /// overlays and windows that no longer fit, and a full redraw.
    fn resize_screen(&mut self, (w, h): (u32, u32)) {
        if (w as i32, h as i32) == (self.sw, self.sh) {
            return;
        }
        set_mode(w, h);
        self.sw = w as i32;
        self.sh = h as i32;
        self.pointer = (self.pointer.0.min(self.sw - 1), self.pointer.1.min(self.sh - 1));
        self.drag = None;
        self.sizing = None;
        self.snap = None;
        self.splitting = false;
        // Overlays keep to the top right; maximised windows fill the new
        // screen; floating windows larger than it shrink.
        let mut oy = BAR_H + 12;
        for zi in 0..self.nz {
            let i = self.z[zi];
            let c = self.clients[i];
            if c.overlay {
                self.clients[i].x = self.sw - c.w - 12;
                self.clients[i].y = oy;
                oy += c.h + 10;
            } else if c.restore.is_some() {
                self.clients[i].restore = None;
                self.toggle_max(i);
            } else if c.resizable
                && self.wm.is_floating(i as u8)
                && (c.w > self.sw - 2 || c.h > self.sh - BAR_H - TITLE_H - 2)
            {
                self.ask_size(i, c.w, c.h);
                self.floated(i);
            }
        }
        rt::println!("compositor: screen is now {w}x{h}");
        self.manage(wm::Input::Area(self.area()));
        self.compose(self.screen());
    }
}

impl Compositor for Desktop {
    fn info(&mut self) -> Result<u64, u64> {
        let (w, h) = if self.on { (self.sw as u32, self.sh as u32) } else { PLAIN };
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
        let mode = PLAIN;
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
            // Notifications that have been up long enough go, now that
            // the user is active again (there is no timer to wake the
            // compositor while nobody is).
            for i in 0..MAX_CLIENTS {
                let c = self.clients[i];
                if c.open && c.overlay && !c.expired && now.wrapping_sub(c.since) > self.khz * OVERLAY_MS {
                    self.clients[i].expired = true;
                    self.push(i, event::pack(event::CLOSE, 0, 0));
                }
            }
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
            125 | 126 => event::SUPER,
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
            (EV_KEY, c) if value != 0 => self.key(c),
            (EV_REL, REL_WHEEL) => wheel(self, -(value as u32 as i32)),
            (EV_ABS, 0) => self.moved.0 = Some((value.min(0x7fff) * self.sw as u64 / 0x8000) as i32),
            (EV_ABS, 1) => self.moved.1 = Some((value.min(0x7fff) * self.sh as u64 / 0x8000) as i32),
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
        let overlay = wh & interfaces::OVERLAY != 0;
        if overlay && !system {
            rt::println!("compositor: refused an overlay from {}, which is not a system cell", name.as_str());
            return Err(err::DENIED);
        }
        let (sw, sh) = (self.sw, self.sh);
        let c = &mut self.clients[i];
        if w <= 0 || h <= 0 || (w as u64) * (h as u64) * 4 > c.pages * 4096 || w > sw || h > sh - BAR_H {
            return Err(err::INVALID);
        }
        let mut title = [0u8; 16];
        title[..8].copy_from_slice(&t0.to_le_bytes());
        title[8..].copy_from_slice(&t1.to_le_bytes());
        // Cascade new windows from the upper left, within the screen (where
        // they go when floating). A system window (the picker) opens in
        // the middle; an overlay at the top right, below the others.
        let (x, y) = if overlay {
            let below = self.z[..self.nz]
                .iter()
                .filter(|&&j| j != i && self.clients[j].overlay && self.clients[j].open)
                .map(|&j| self.clients[j].y + self.clients[j].h + 10)
                .max()
                .unwrap_or(BAR_H + 12);
            (sw - w - 12, below)
        } else if system {
            ((sw - w) / 2, (BAR_H + TITLE_H).max((sh + BAR_H + TITLE_H - h) / 2))
        } else {
            let x = (80 + 36 * n).min(sw - w - 20).max(10);
            (x, (BAR_H + TITLE_H + 28 + 30 * n).min(sh - h - 20).max(BAR_H + TITLE_H))
        };
        let resizable = wh & interfaces::RESIZABLE != 0;
        let c = &mut self.clients[i];
        *c = Client {
            w,
            h,
            title,
            name,
            system,
            resizable,
            overlay,
            since: sys::rdtsc(),
            expired: false,
            open: true,
            minimized: false,
            x,
            y,
            ..*c
        };
        if !self.z[..self.nz].contains(&i) {
            self.z[self.nz] = i;
            self.nz += 1;
        }
        if !overlay {
            let body = wm::Rect::new(x, y, w, h);
            let r = self.manage(wm::Input::Open { client: i as u8, body, resizable, system });
            if r == wm::Outcome::Refused {
                rt::println!("compositor: refused a window of {}: it does not fit a tile", name.as_str());
                self.clients[i].open = false;
                if let Some(at) = self.z[..self.nz].iter().position(|&x| x == i) {
                    self.z.copy_within(at + 1..self.nz, at);
                    self.nz -= 1;
                }
                return Err(err::NO_SPACE);
            }
        }
        // On top of its layer, once the window manager knows whether it
        // floats.
        self.lift(i);
        self.opened += 1;
        if let Some(o) = self.nz.checked_sub(2).map(|t| self.z[t]) {
            self.compose(self.clients[o].title_bar());
        }
        self.compose(self.clients[i].extent());
        self.compose(Rect::new(0, 0, self.sw, BAR_H));
        self.refocus();
        let c = &self.clients[i];
        rt::println!(
            "compositor: window of {} titled {:?} opened ({w}x{h}){}",
            c.name.as_str(),
            c.title(),
            if overlay {
                ", an overlay"
            } else if self.wm.is_floating(i as u8) {
                ", floating"
            } else {
                ", tiled"
            }
        );
        Ok(i as u64)
    }

    fn present(&mut self, xy: u64, wh: u64) -> Result<u64, u64> {
        let i = self.clients.iter().position(|c| c.badge == rt::idl::badge() && c.open).ok_or(err::INVALID)?;
        let c = self.clients[i];
        if !self.visible(i) {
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
            self.load_settings();
            let (w, h) = self.wanted_size();
            set_mode(w, h);
            self.sw = w as i32;
            self.sh = h as i32;
            self.wm.apply(wm::Input::Area(self.area()));
            self.pointer = (self.sw / 2, self.sh / 2);
            self.compose(self.screen());
            rt::println!(
                "compositor: desktop started ({w}x{h}, {}); launcher has {} apps",
                if self.fixed.is_some() { "as set in Settings" } else { "the size of QEMU's window" },
                self.napps
            );
        }
        Ok(0)
    }

    fn stats(&mut self) -> Result<u64, u64> {
        rt::println!(
            "compositor: shadow layout (equal columns) differed in {} of {} layouts",
            self.shadow.0,
            self.shadow.1
        );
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
        if self.visible(i) {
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

    fn reload(&mut self) -> Result<u64, u64> {
        let kind = self.who(rt::idl::badge()).0;
        if kind & cell::cellinfo::APP != 0 && kind & cell::cellinfo::SYSSETTINGS == 0 {
            return Err(err::DENIED);
        }
        if !self.on {
            return Ok(0);
        }
        self.load_settings();
        let size = self.wanted_size();
        self.resize_screen(size);
        self.manage(wm::Input::Area(self.area()));
        Ok(0)
    }

    /// The display's interrupt: QEMU's window changed size.
    fn notified(&mut self, _bits: u64) {
        let Some(gpu) = self.gpu.as_mut() else { return };
        if gpu.events() & display::EVENT_DISPLAY == 0 {
            return;
        }
        let want = gpu.preferred();
        match want {
            Some((w, h)) => rt::println!("compositor: QEMU's window is now {w}x{h}"),
            None => rt::println!("compositor: QEMU's window is hidden"),
        }
        if self.on
            && self.fixed.is_none()
            && let Some((w, h)) = want
        {
            self.resize_screen(interfaces::display::clamp(w, h));
        }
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
            let alive = c.pages > 0 && sys::identify(u64::from(slots(i)[c.pages as usize - 1])).is_ok();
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
        slots(i)[c.pages as usize] = slot as u16;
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
        for &s in &slots(i)[..c.pages as usize] {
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
            self.snap = None;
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
            if !c.overlay {
                self.manage(wm::Input::Close { client: i as u8 });
            }
            self.compose(ext);
            self.compose(Rect::new(0, 0, self.sw, BAR_H));
            if let Some(f) = self.focused() {
                self.compose(self.clients[f].title_bar());
            }
            self.refocus();
        }
    }
}

fn main() -> ! {
    let mut gpu = match Gpu::start() {
        Ok(g) => Some(g),
        Err(why) => {
            rt::println!("compositor: no display size from QEMU ({why}); the desktop keeps the size set");
            None
        }
    };
    // The window's size before the plain console changes the mode.
    let initial = gpu.as_mut().and_then(Gpu::preferred).filter(|&s| s != PLAIN);
    set_mode(PLAIN.0, PLAIN.1);
    let mut settings = SettingsClient::new(cell::USES);
    let settings = settings.attach(cell::HEAP_FRAMES + SETTINGS_PAGE).ok().map(|_| settings);
    let clipboard = Some(ClipboardClient::new(cell::USES + 1)).filter(|c| sys::identify(c.ep).is_ok());
    let mut d = Desktop {
        on: false,
        sw: PLAIN.0 as i32,
        sh: PLAIN.1 as i32,
        fixed: None,
        initial,
        gpu,
        clients: [NONE; MAX_CLIENTS],
        z: [0; MAX_CLIENTS],
        nz: 0,
        pointer: (0, 0),
        pressed: None,
        drag: None,
        sizing: None,
        splitting: false,
        snap: None,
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
        used: [0; SLOT_COUNT.div_ceil(64)],
        apps: [Name::default(); MAX_APPS],
        titles: [Name::default(); MAX_APPS],
        napps: 0,
        known: [(0, 0, Name::default()); MAX_KNOWN],
        wm: wm::World::new(wm::Rect::new(0, BAR_H, DEFAULT.0 as i32, DEFAULT.1 as i32 - BAR_H)),
        modkey: event::ALT,
        binds: default_binds(),
        settings,
        clipboard,
        shadow: (0, 0),
    };
    d.compose(d.screen());
    rt::println!("compositor: {}x{}, 32 bits per pixel", PLAIN.0, PLAIN.1);
    serve_compositor(&mut d, cell::SERVE, cell::FIRST_FREE)
}
