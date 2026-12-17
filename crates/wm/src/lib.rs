// SPDX-License-Identifier: MPL-2.0
//! The window manager's policy (0.3.0, roadmap [16]–[19]): where windows
//! go, as ECS data in the policy layer.
//!
//! The compositor draws and routes input; it does not decide where a
//! window goes. It feeds this crate [`Input`]s (a window opened or
//! closed, a key binding, a drag that ended, a new screen size) and
//! applies the rectangles in the `out` column: each shown window's body.
//!
//! * Windows are entities. Their components are [`Win`] (what the
//!   compositor knows: client, resizable, system), [`Place`] (workspace,
//!   stack order, floating or tiled), the floating geometry and the
//!   output rectangle, each a packed [`ecs::Column`].
//! * Two systems compute the output: [`Arrange`] tiles the current
//!   workspace (dwm's master-stack: `nmaster` windows in a master column
//!   `mfact` wide, the rest stacked beside it) and [`Floaters`] places
//!   floating windows. They declare what they read and write, and
//!   `ecs::schedule` orders them.
//! * Each workspace is tiling or floating. In a tiling workspace a window
//!   can still float (toggled, or because it cannot fit), and dragging a
//!   window onto a tile snaps it into the stack there.
//! * The fit rule: a window that cannot take a tile (it is not
//!   resizable, or the tiles would be smaller than [`MIN_W`] x [`MIN_H`])
//!   floats or is refused, as the [`NoFit`] setting says. A window that
//!   is already open is never refused: it floats.
//! * [`tile`] is a pure function of the area, the window count and the
//!   workspace's parameters; the Kani proofs at the end show that the
//!   tiles it returns stay inside the area and never overlap, for every
//!   input in their bounds (`cargo xtask verify`).
//! * The world is a plain `Copy` struct, so a *shadow* layout runs on a
//!   copy and is compared without touching what is shown
//!   ([`World::shadow`]), and a recorded session replays exactly
//!   (`ecs::digest`).
//!
//! Prior art: dwm's tile layout and its mfact/nmaster parameters, i3 and
//! sway for per-workspace modes and floating windows in a tiling
//! workspace. What is ours is where it sits: a policy that a shadow
//! policy can be compared with, outside the code that draws.

#![cfg_attr(not(test), no_std)]

use ecs::digest::{Digest, Record};
use ecs::schedule::{self, Access, System};
use ecs::{Column, Entities, Entity};

/// Most windows (the compositor's clients).
pub const MAX: usize = 8;
/// Workspaces.
pub const WORKSPACES: usize = 4;
/// A window on every workspace: system windows (the file picker).
pub const STICKY: u8 = 0xff;
/// What the compositor draws around a body: a title bar above it and a
/// one-pixel border around both.
pub const TITLE: i32 = 30;
pub const BORDER: i32 = 1;
/// Space between tiles and around them.
pub const GAP: i32 = 6;
/// The smallest body a tiled window may be given (the compositor's
/// smallest window).
pub const MIN_W: i32 = 240;
pub const MIN_H: i32 = 140;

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
    pub const fn has(&self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }
    pub const fn is_empty(&self) -> bool {
        self.w <= 0 || self.h <= 0
    }
    /// Whether the two share no pixel.
    pub const fn disjoint(&self, o: &Rect) -> bool {
        self.is_empty()
            || o.is_empty()
            || self.x + self.w <= o.x
            || o.x + o.w <= self.x
            || self.y + self.h <= o.y
            || o.y + o.h <= self.y
    }
    pub const fn inside(&self, o: &Rect) -> bool {
        self.x >= o.x && self.y >= o.y && self.x + self.w <= o.x + o.w && self.y + self.h <= o.y + o.h
    }
}

/// The body of a window whose frame (title bar and border included) is
/// `f`.
pub const fn body_of(f: Rect) -> Rect {
    Rect::new(f.x + BORDER, f.y + BORDER + TITLE, f.w - 2 * BORDER, f.h - 2 * BORDER - TITLE)
}

/// The frame around body `b`.
pub const fn frame_of(b: Rect) -> Rect {
    Rect::new(b.x - BORDER, b.y - BORDER - TITLE, b.w + 2 * BORDER, b.h + 2 * BORDER + TITLE)
}

/// A tiling layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// dwm's: a master column and a stack beside it.
    MasterStack,
    /// Equal columns side by side (the shadow layout in the tests).
    Columns,
}

/// Row `j` of `k` equal rows, `GAP` apart, in `col` (the last takes what
/// division leaves over).
fn row(col: Rect, k: i64, j: i64) -> Rect {
    let gap = GAP as i64;
    let each = (col.h as i64 - (k - 1) * gap) / k;
    let y = col.y as i64 + j * (each + gap);
    let h = if j == k - 1 { col.y as i64 + col.h as i64 - y } else { each };
    Rect::new(col.x, y as i32, col.w, h as i32)
}

/// Column `j` of `k` equal columns, `GAP` apart, in `area`.
fn column(area: Rect, k: i64, j: i64) -> Rect {
    let gap = GAP as i64;
    let each = (area.w as i64 - (k - 1) * gap) / k;
    let x = area.x as i64 + j * (each + gap);
    let w = if j == k - 1 { area.x as i64 + area.w as i64 - x } else { each };
    Rect::new(x as i32, area.y, w as i32, area.h)
}

/// The frame of window `i` of `n` tiled windows (in stack order) in
/// `area`, `GAP` from its edges: `nmaster` windows in the master column,
/// which takes `mfact` thousandths of the width (100 to 900). Pure, and
/// proved: the tiles lie inside `area` and do not overlap.
pub fn tile(layout: Layout, area: Rect, n: usize, nmaster: usize, mfact: u32, i: usize) -> Rect {
    if i >= n || n == 0 {
        return Rect::default();
    }
    let gap = GAP;
    let inner = Rect::new(area.x + gap, area.y + gap, area.w - 2 * gap, area.h - 2 * gap);
    let (n, i) = (n as i64, i as i64);
    match layout {
        Layout::Columns => column(inner, n, i),
        Layout::MasterStack => {
            let m = (nmaster as i64).min(n);
            if m == 0 || m == n {
                return row(inner, n, i);
            }
            let mfact = mfact.clamp(100, 900) as i64;
            let mw = (inner.w as i64 - gap as i64) * mfact / 1000;
            let master = Rect::new(inner.x, inner.y, mw as i32, inner.h);
            let stack = Rect::new(inner.x + mw as i32 + gap, inner.y, inner.w - mw as i32 - gap, inner.h);
            if i < m { row(master, m, i) } else { row(stack, n - m, i - m) }
        }
    }
}

/// What to do with a window that cannot take a tile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoFit {
    /// It floats above the tiles.
    Float,
    /// A window opening is refused (one already open floats).
    Refuse,
}

/// Component: what the compositor knows about a window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Win {
    /// The compositor's client index.
    pub client: u8,
    /// The app may be given any size (it asked for a resizable window).
    pub resizable: bool,
    /// A system window (the file picker): always floating, on every
    /// workspace.
    pub system: bool,
}

/// Component: where it lives.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Place {
    /// Its workspace, or [`STICKY`].
    pub workspace: u8,
    /// Its rank in the workspace's stack: the lowest is the master.
    pub order: u16,
    pub floating: bool,
    /// Minimised: neither tiled nor shown.
    pub hidden: bool,
}

/// A workspace's own settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Workspace {
    pub tiling: bool,
    pub nmaster: u8,
    /// The master column's width, in thousandths.
    pub mfact: u16,
}

impl Workspace {
    pub const DEFAULT: Workspace = Workspace { tiling: true, nmaster: 1, mfact: 550 };
}

// Component kinds, for the systems' declared access.
const WIN: u32 = 0;
const PLACE: u32 = 1;
const FLOAT: u32 = 2;
const OUT: u32 = 3;
/// The workspaces and the area (resources, not per window).
const WS: u32 = 4;

/// The window manager's world.
#[derive(Clone)]
pub struct World {
    pub entities: Entities<MAX>,
    pub win: Column<Win, MAX>,
    pub place: Column<Place, MAX>,
    /// Its body while it floats (kept while it is tiled, for when it
    /// floats again).
    pub float: Column<Rect, MAX>,
    /// Output: the body of each window shown now.
    pub out: Column<Rect, MAX>,
    pub ws: [Workspace; WORKSPACES],
    pub current: u8,
    /// Where windows go: the screen below the top bar.
    pub area: Rect,
    pub layout: Layout,
    pub nofit: NoFit,
    next_order: u16,
}

/// What the compositor tells the window manager. A session is a list of
/// these, which is what the shadow-policy test replays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input {
    /// The area for windows (the screen changed size).
    Area(Rect),
    /// A window opened with body `body` (its floating place) .
    Open {
        client: u8,
        body: Rect,
        resizable: bool,
        system: bool,
    },
    Close {
        client: u8,
    },
    /// Show workspace `n`.
    Show(u8),
    /// Move the window to workspace `n`.
    MoveTo {
        client: u8,
        workspace: u8,
    },
    ToggleFloating {
        client: u8,
    },
    /// The current workspace switches between tiling and floating.
    ToggleMode,
    /// The window becomes the master (the master swaps with the next).
    Zoom {
        client: u8,
    },
    /// The window moves one place down (`true`) or up the stack.
    Shift {
        client: u8,
        down: bool,
    },
    /// One window more or fewer in the master column.
    Masters(i8),
    /// The master column grows or shrinks by this many thousandths.
    Mfact(i16),
    /// The user moved or resized a floating window to `body`.
    Floated {
        client: u8,
        body: Rect,
    },
    /// The user dropped the window it dragged with the pointer at
    /// `(x, y)`: onto a tile, it snaps into the stack there.
    Drop {
        client: u8,
        x: i32,
        y: i32,
    },
    NoFit(NoFit),
    /// The window was minimised (`true`) or shown again.
    Hide {
        client: u8,
        hidden: bool,
    },
}

/// What became of an input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Done,
    /// The window opened floating, because it could not take a tile.
    Floated,
    /// The window was refused: it could not take a tile and the setting
    /// says refuse.
    Refused,
    /// Nothing to do (no such window, or no change).
    Ignored,
}

/// Tiles the current workspace (or nothing, if it is floating).
pub struct Arrange;

impl System<World> for Arrange {
    fn name(&self) -> &'static str {
        "arrange"
    }
    fn access(&self) -> Access {
        Access::NONE.read(WIN).read(PLACE).read(WS).write(OUT)
    }
    fn run(&mut self, w: &mut World) {
        w.out.clear();
        let ws = w.ws[w.current as usize];
        if !ws.tiling {
            return;
        }
        let (tiled, n) = w.tiled(w.current);
        for (i, e) in tiled[..n].iter().enumerate() {
            let f = tile(w.layout, w.area, n, ws.nmaster as usize, ws.mfact as u32, i);
            let _ = w.out.insert(*e, body_of(f));
        }
    }
}

/// Places the floating windows of the current workspace (every window,
/// if it is floating), within the area.
pub struct Floaters;

impl System<World> for Floaters {
    fn name(&self) -> &'static str {
        "floaters"
    }
    fn access(&self) -> Access {
        Access::NONE.read(PLACE).read(FLOAT).read(WS).write(OUT)
    }
    fn run(&mut self, w: &mut World) {
        let tiling = w.ws[w.current as usize].tiling;
        let area = w.area;
        for k in 0..w.place.len() {
            let (e, p) = (w.place.owners()[k], w.place.values()[k]);
            let here = (p.workspace == w.current || p.workspace == STICKY) && !p.hidden;
            if !here || (tiling && !p.floating) {
                continue;
            }
            let Some(&b) = w.float.get(e) else { continue };
            let _ = w.out.insert(e, keep_reachable(b, area));
        }
    }
}

/// A floating body moved so its title bar stays where the pointer can
/// reach it: below the top of the area and at least 60 pixels of it on
/// screen.
pub fn keep_reachable(b: Rect, area: Rect) -> Rect {
    let min_y = area.y + BORDER + TITLE;
    let x = b.x.clamp(area.x - b.w + 60, (area.x + area.w - 60).max(area.x));
    let y = b.y.clamp(min_y, (area.y + area.h - 20).max(min_y));
    Rect::new(x, y, b.w, b.h)
}

impl Default for World {
    fn default() -> Self {
        Self::new(Rect::new(0, 32, 1024, 736))
    }
}

impl World {
    pub fn new(area: Rect) -> World {
        World {
            entities: Entities::new(),
            win: Column::new(Win { client: 0, resizable: false, system: false }),
            place: Column::new(Place { workspace: 0, order: 0, floating: false, hidden: false }),
            float: Column::new(Rect::default()),
            out: Column::new(Rect::default()),
            ws: [Workspace::DEFAULT; WORKSPACES],
            current: 0,
            area,
            layout: Layout::MasterStack,
            nofit: NoFit::Float,
            next_order: 0,
        }
    }

    /// The window of compositor client `client`.
    pub fn entity(&self, client: u8) -> Option<Entity> {
        self.win.iter().find(|(_, w)| w.client == client).map(|(e, _)| e)
    }

    /// The tiled windows of workspace `ws` in stack order.
    pub fn tiled(&self, ws: u8) -> ([Entity; MAX], usize) {
        let mut out = [Entity::default(); MAX];
        let mut n = 0;
        for (e, p) in self.place.iter() {
            if p.workspace == ws && !p.floating && !p.hidden && n < MAX {
                out[n] = e;
                n += 1;
            }
        }
        let order = |e: &Entity| self.place.get(*e).map_or(u16::MAX, |p| p.order);
        out[..n].sort_unstable_by_key(order);
        (out, n)
    }

    /// The clients of workspace `ws` (sticky windows too) in focus order:
    /// the tiled ones by stack order, then the floating ones.
    pub fn clients(&self, ws: u8) -> ([u8; MAX], usize) {
        let mut out = [0u8; MAX];
        let (tiled, n) = self.tiled(ws);
        let mut k = 0;
        for e in &tiled[..n] {
            if let Some(w) = self.win.get(*e) {
                out[k] = w.client;
                k += 1;
            }
        }
        let tiling = self.ws.get(ws as usize).is_some_and(|w| w.tiling);
        for (e, p) in self.place.iter() {
            let here = (p.workspace == ws || p.workspace == STICKY) && !p.hidden;
            if here
                && (p.floating || !tiling || !tiled[..n].contains(&e))
                && let Some(w) = self.win.get(e)
                && !out[..k].contains(&w.client)
            {
                out[k] = w.client;
                k += 1;
            }
        }
        (out, k)
    }

    /// The workspace of a client's window.
    pub fn workspace_of(&self, client: u8) -> Option<u8> {
        self.entity(client).and_then(|e| self.place.get(e)).map(|p| p.workspace)
    }

    pub fn is_floating(&self, client: u8) -> bool {
        let tiling = self.ws[self.current as usize].tiling;
        self.entity(client).and_then(|e| self.place.get(e)).is_some_and(|p| p.floating || !tiling)
    }

    /// Runs the systems: fills `out`.
    pub fn layout(&mut self) {
        schedule::run(self, &mut [&mut Arrange, &mut Floaters]);
    }

    /// Whether every tiled window of workspace `ws` gets at least the
    /// smallest body.
    pub fn fits(&self, ws: u8) -> bool {
        let w = self.ws[ws as usize];
        if !w.tiling {
            return true;
        }
        let (_, n) = self.tiled(ws);
        (0..n).all(|i| {
            let b = body_of(tile(self.layout, self.area, n, w.nmaster as usize, w.mfact as u32, i));
            b.w >= MIN_W && b.h >= MIN_H
        })
    }

    /// Floats the newest tiled windows of `ws` until the rest fit.
    fn settle(&mut self, ws: u8) {
        while !self.fits(ws) {
            let (tiled, n) = self.tiled(ws);
            let newest = tiled[..n].iter().copied().max_by_key(|e| self.win.get(*e).map_or(0, |w| w.client as u16 + 1));
            // The one most recently put in the stack: the master (new
            // windows attach there), so take the stack's last instead,
            // which keeps what the user was looking at.
            let victim = if n > 1 { Some(tiled[n - 1]) } else { newest };
            match victim.and_then(|e| self.place.get_mut(e)) {
                Some(p) => p.floating = true,
                None => break,
            }
        }
    }

    fn first_order(&mut self) -> u16 {
        // New windows attach at the head of the stack, as in dwm: below
        // every order in use.
        let lowest = self.place.values().iter().map(|p| p.order).min().unwrap_or(u16::MAX / 2);
        lowest.saturating_sub(1)
    }

    /// Applies an input and lays the windows out again.
    pub fn apply(&mut self, input: Input) -> Outcome {
        let r = self.step(input);
        self.layout();
        r
    }

    fn step(&mut self, input: Input) -> Outcome {
        match input {
            Input::Area(a) => {
                self.area = a;
                for ws in 0..WORKSPACES as u8 {
                    self.settle(ws);
                }
                Outcome::Done
            }
            Input::Open { client, body, resizable, system } => {
                if self.entity(client).is_some() {
                    return Outcome::Ignored;
                }
                let Some(e) = self.entities.spawn() else { return Outcome::Refused };
                let ws = if system { STICKY } else { self.current };
                let tiling = !system && self.ws[self.current as usize].tiling;
                let order = self.first_order();
                self.next_order = self.next_order.wrapping_add(1);
                let _ = self.win.insert(e, Win { client, resizable, system });
                let _ = self.float.insert(e, body);
                // In a floating workspace the window floats with it, but
                // is not marked floating itself, so it tiles when the
                // workspace does; one that cannot be resized never could.
                let in_floating = !system && !tiling;
                let floating = system || (in_floating && !resizable);
                let _ = self.place.insert(e, Place { workspace: ws, order, floating, hidden: false });
                if !tiling {
                    return Outcome::Done;
                }
                if resizable && self.fits(ws) {
                    return Outcome::Done;
                }
                match self.nofit {
                    NoFit::Float => {
                        if let Some(p) = self.place.get_mut(e) {
                            p.floating = true;
                        }
                        Outcome::Floated
                    }
                    NoFit::Refuse => {
                        self.remove(e);
                        Outcome::Refused
                    }
                }
            }
            Input::Close { client } => match self.entity(client) {
                Some(e) => {
                    self.remove(e);
                    Outcome::Done
                }
                None => Outcome::Ignored,
            },
            Input::Show(n) if (n as usize) < WORKSPACES => {
                if self.current == n {
                    return Outcome::Ignored;
                }
                self.current = n;
                Outcome::Done
            }
            Input::MoveTo { client, workspace } if (workspace as usize) < WORKSPACES => {
                let Some(e) = self.entity(client) else { return Outcome::Ignored };
                let order = self.first_order();
                match self.place.get_mut(e) {
                    Some(p) if p.workspace != workspace && p.workspace != STICKY => {
                        p.workspace = workspace;
                        p.order = order;
                    }
                    _ => return Outcome::Ignored,
                }
                self.settle(workspace);
                Outcome::Done
            }
            Input::ToggleFloating { client } => {
                let Some(e) = self.entity(client) else { return Outcome::Ignored };
                let w = self.win.get(e).copied().unwrap_or_default();
                let Some(p) = self.place.get_mut(e) else { return Outcome::Ignored };
                if w.system || p.workspace == STICKY {
                    return Outcome::Ignored;
                }
                let ws = p.workspace;
                if p.floating {
                    if !w.resizable {
                        return Outcome::Ignored;
                    }
                    p.floating = false;
                    if !self.fits(ws) {
                        if let Some(p) = self.place.get_mut(e) {
                            p.floating = true;
                        }
                        return Outcome::Floated;
                    }
                } else {
                    p.floating = true;
                }
                Outcome::Done
            }
            Input::ToggleMode => {
                let ws = self.current;
                let w = &mut self.ws[ws as usize];
                w.tiling = !w.tiling;
                self.settle(ws);
                Outcome::Done
            }
            Input::Zoom { client } => {
                let Some(e) = self.entity(client) else { return Outcome::Ignored };
                let Some(ws) = self.place.get(e).filter(|p| !p.floating).map(|p| p.workspace) else {
                    return Outcome::Ignored;
                };
                let (tiled, n) = self.tiled(ws);
                let other = match tiled[..n].iter().position(|&t| t == e) {
                    Some(0) if n > 1 => tiled[1],
                    Some(k) if k > 0 => tiled[0],
                    _ => return Outcome::Ignored,
                };
                self.swap(e, other);
                Outcome::Done
            }
            Input::Shift { client, down } => {
                let Some(e) = self.entity(client) else { return Outcome::Ignored };
                let Some(ws) = self.place.get(e).filter(|p| !p.floating).map(|p| p.workspace) else {
                    return Outcome::Ignored;
                };
                let (tiled, n) = self.tiled(ws);
                let Some(k) = tiled[..n].iter().position(|&t| t == e) else { return Outcome::Ignored };
                let j = if down { (k + 1) % n } else { (k + n - 1) % n };
                if j == k {
                    return Outcome::Ignored;
                }
                self.swap(e, tiled[j]);
                Outcome::Done
            }
            Input::Masters(d) => {
                let ws = self.current;
                let old = self.ws[ws as usize].nmaster;
                self.ws[ws as usize].nmaster = (old as i16 + d as i16).clamp(0, MAX as i16) as u8;
                if !self.fits(ws) {
                    self.ws[ws as usize].nmaster = old;
                    return Outcome::Ignored;
                }
                Outcome::Done
            }
            Input::Mfact(d) => {
                let ws = self.current;
                let old = self.ws[ws as usize].mfact;
                self.ws[ws as usize].mfact = (old as i32 + d as i32).clamp(100, 900) as u16;
                if !self.fits(ws) {
                    self.ws[ws as usize].mfact = old;
                    return Outcome::Ignored;
                }
                Outcome::Done
            }
            Input::Floated { client, body } => {
                let Some(e) = self.entity(client) else { return Outcome::Ignored };
                let _ = self.float.insert(e, body);
                Outcome::Done
            }
            Input::Drop { client, x, y } => self.drop(client, x, y),
            Input::NoFit(n) => {
                self.nofit = n;
                Outcome::Done
            }
            Input::Hide { client, hidden } => {
                let Some(e) = self.entity(client) else { return Outcome::Ignored };
                let Some(p) = self.place.get_mut(e) else { return Outcome::Ignored };
                if p.hidden == hidden {
                    return Outcome::Ignored;
                }
                p.hidden = hidden;
                let ws = p.workspace;
                if !hidden && ws != STICKY {
                    self.settle(ws);
                }
                Outcome::Done
            }
            Input::Show(_) | Input::MoveTo { .. } => Outcome::Ignored,
        }
    }

    /// A drag ended with the pointer at `(x, y)`.
    fn drop(&mut self, client: u8, x: i32, y: i32) -> Outcome {
        let Some(e) = self.entity(client) else { return Outcome::Ignored };
        let ws = self.current;
        let Some(p) = self.place.get(e).copied() else { return Outcome::Ignored };
        let w = self.win.get(e).copied().unwrap_or_default();
        if !self.ws[ws as usize].tiling || w.system || p.workspace != ws {
            return Outcome::Ignored;
        }
        // The tile under the pointer, other than the window's own.
        let (tiled, n) = self.tiled(ws);
        let target =
            tiled[..n].iter().copied().find(|&t| t != e && self.out.get(t).is_some_and(|b| frame_of(*b).has(x, y)));
        let Some(t) = target else { return Outcome::Ignored };
        if p.floating {
            if !w.resizable {
                return Outcome::Ignored;
            }
            // It takes the tile's place in the stack: the tile and every
            // later one move down.
            let at = self.place.get(t).map_or(0, |q| q.order);
            for q in self.place.values_mut() {
                if q.workspace == ws && !q.floating && q.order >= at {
                    q.order = q.order.saturating_add(1);
                }
            }
            if let Some(q) = self.place.get_mut(e) {
                q.floating = false;
                q.order = at;
            }
            if !self.fits(ws) {
                if let Some(q) = self.place.get_mut(e) {
                    q.floating = true;
                }
                return Outcome::Floated;
            }
        } else {
            self.swap(e, t);
        }
        Outcome::Done
    }

    fn swap(&mut self, a: Entity, b: Entity) {
        let (Some(pa), Some(pb)) = (self.place.get(a).copied(), self.place.get(b).copied()) else { return };
        if let Some(p) = self.place.get_mut(a) {
            p.order = pb.order;
        }
        if let Some(p) = self.place.get_mut(b) {
            p.order = pa.order;
        }
    }

    fn remove(&mut self, e: Entity) {
        self.win.remove(e);
        self.place.remove(e);
        self.float.remove(e);
        self.out.remove(e);
        self.entities.despawn(e);
    }

    /// The body client `client`'s window is shown at, if it is shown.
    pub fn body(&self, client: u8) -> Option<Rect> {
        self.entity(client).and_then(|e| self.out.get(e)).copied()
    }

    /// What layout `other` would do with the same windows, without
    /// changing what is shown: (windows it would tile that do not fit,
    /// smallest tiled body area), for the current workspace. The shadow
    /// policy (design doc, *Shadow policies*).
    pub fn shadow(&self, other: Layout) -> Summary {
        let mut w = self.clone();
        w.layout = other;
        w.layout();
        w.summary()
    }

    /// The current workspace's layout in numbers.
    pub fn summary(&self) -> Summary {
        let (tiled, n) = self.tiled(self.current);
        let mut s = Summary { tiled: n as u32, too_small: 0, smallest: u32::MAX };
        if !self.ws[self.current as usize].tiling {
            s.tiled = 0;
            s.smallest = 0;
            return s;
        }
        for e in &tiled[..n] {
            if let Some(b) = self.out.get(*e) {
                if b.w < MIN_W || b.h < MIN_H {
                    s.too_small += 1;
                }
                s.smallest = s.smallest.min((b.w.max(0) * b.h.max(0)) as u32);
            }
        }
        if n == 0 {
            s.smallest = 0;
        }
        s
    }

    pub fn digest(&self) -> u64 {
        let mut d = Digest::new();
        self.record(&mut d);
        d.finish()
    }
}

/// A layout in numbers, to compare a shadow layout with the real one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Summary {
    pub tiled: u32,
    /// Tiled windows below the smallest body.
    pub too_small: u32,
    /// The smallest tiled body, in pixels.
    pub smallest: u32,
}

impl Record for Rect {
    fn record(&self, d: &mut Digest) {
        d.word(self.x as u32 as u64 | (self.y as u32 as u64) << 32);
        d.word(self.w as u32 as u64 | (self.h as u32 as u64) << 32);
    }
}

impl Record for Win {
    fn record(&self, d: &mut Digest) {
        d.word(self.client as u64 | (self.resizable as u64) << 8 | (self.system as u64) << 9);
    }
}

impl Record for Place {
    fn record(&self, d: &mut Digest) {
        d.word(
            self.workspace as u64
                | (self.order as u64) << 8
                | (self.floating as u64) << 24
                | (self.hidden as u64) << 25,
        );
    }
}

impl Record for World {
    fn record(&self, d: &mut Digest) {
        self.win.record(d);
        self.place.record(d);
        self.float.record(d);
        self.out.record(d);
        for w in &self.ws {
            d.word(w.tiling as u64 | (w.nmaster as u64) << 8 | (w.mfact as u64) << 16);
        }
        d.word(self.current as u64);
        self.area.record(d);
    }
}

#[cfg(test)]
mod tests;

#[cfg(kani)]
mod proofs {
    use super::*;

    /// Any area the compositor can have (screens from 640x480 to
    /// 1920x1200, less the top bar), anywhere.
    fn any_area() -> Rect {
        let a = Rect::new(kani::any(), kani::any(), kani::any(), kani::any());
        kani::assume(a.x >= -4096 && a.x <= 4096 && a.y >= -4096 && a.y <= 4096);
        kani::assume(a.w >= 640 && a.w <= 1920 && a.h >= 400 && a.h <= 1200);
        a
    }

    /// Every tile lies inside the area.
    #[kani::proof]
    fn tiles_stay_inside() {
        let area = any_area();
        let n: usize = kani::any();
        let nmaster: usize = kani::any();
        let mfact: u32 = kani::any();
        let i: usize = kani::any();
        kani::assume(n >= 1 && n <= MAX && nmaster <= 3 && i < n);
        let layout = if kani::any() { Layout::MasterStack } else { Layout::Columns };
        let t = tile(layout, area, n, nmaster, mfact, i);
        assert!(t.is_empty() || t.inside(&area));
    }

    /// No two tiles overlap.
    #[kani::proof]
    fn tiles_never_overlap() {
        let area = any_area();
        let n: usize = kani::any();
        let nmaster: usize = kani::any();
        let mfact: u32 = kani::any();
        let (i, j): (usize, usize) = (kani::any(), kani::any());
        kani::assume(n >= 2 && n <= MAX && nmaster <= 3 && i < j && j < n);
        let layout = if kani::any() { Layout::MasterStack } else { Layout::Columns };
        let (a, b) = (tile(layout, area, n, nmaster, mfact, i), tile(layout, area, n, nmaster, mfact, j));
        assert!(a.disjoint(&b));
    }

    /// With up to four windows on the smallest screen, every master-stack
    /// tile is a real rectangle (so no window is lost to rounding).
    #[kani::proof]
    fn tiles_are_not_empty() {
        let area = any_area();
        let n: usize = kani::any();
        let nmaster: usize = kani::any();
        let mfact: u32 = kani::any();
        let i: usize = kani::any();
        kani::assume(n >= 1 && n <= 4 && nmaster <= 3 && i < n && mfact >= 100 && mfact <= 900);
        let t = tile(Layout::MasterStack, area, n, nmaster, mfact, i);
        assert!(t.w > 0 && t.h > 0);
    }
}
