// SPDX-License-Identifier: MPL-2.0
//! The documents service (stage D3): the user's files, for apps, with no
//! ambient authority.
//!
//! It keeps the user's documents under `home/` in the file system and
//! serves `Files` to apps. An app holds no file until the user picks one
//! for it: `pick` opens this cell's own window, the file picker, and the
//! file the user chooses becomes a handle in a table keyed by the app's
//! badge, which the substrate stamps on every message and no app can
//! forge. Another app presenting the same number finds nothing. Only an
//! app that declares `documents=yes` (the Files app; the supervisor tells
//! this service, by `CELLINFO`) may list, open, rename and remove by path.
//!
//! The picker is trusted UI: it is drawn here, not by the app, and the
//! compositor marks it as a system window under this cell's own name.
//! While it is open, other requests wait (it is modal for now).
//!
//! The picker is drawn with the in-house toolkit, not egui (system UI
//! stays out of third-party code), and shows its own accessibility tree
//! to the accessibility service: a screen reader can read the list and
//! the name field, and choose, type and press as the user would (0.2.0).

#![no_std]
#![no_main]

use cells::Shared;
use cells::ui::{self, Button, LIGHT, List, Rect, SANS, SANS_BOLD, TextField};
use cells::window::{Event, Window};
use interfaces::access::{self as ax, Node, Writer, action, flag, role};
use interfaces::{Access, AccessClient, FS_DATA, FS_MAX_DATA, FS_NAME, Files, Fs, FsClient, files, serve_files};
use rt::cell::{self, HEAP_FRAMES, IRQ_NOTE, SUPERVISOR, heap};
use rt::idl::err;
use rt::sys;

rt::manifest!(b"name=documents\nprovides=files\nuses=fs,display,access?\nheap=181\nnotify=yes\n");
rt::cell_main!(main);

/// Endpoints, in `uses=` order.
const FS: u64 = cell::USES;
const DISPLAY: u64 = cell::USES + 1;
const ACCESS: u64 = cell::USES + 2;
/// The picker's window; the heap page after its surface is the frame
/// shared with the file system.
const W: i32 = 480;
const H: i32 = 380;
const FS_PAGE: u64 = 179;
/// The frame shared with the accessibility service.
const ACCESS_PAGE: u64 = 180;
const _: () = assert!((W * H * 4) as u64 <= FS_PAGE * 4096);

const PREFIX: &[u8] = b"home/";
const PATH_MAX: usize = files::PATH_MAX;
const MAX_CLIENTS: usize = 8;
const MAX_GRANTS: usize = 32;
/// Entries of the file system (FLUIDFS0 holds 64 files).
const MAX_ENTRIES: usize = 64;

#[derive(Clone, Copy)]
struct Path {
    b: [u8; PATH_MAX],
    n: usize,
}

impl Path {
    const EMPTY: Path = Path { b: [0; PATH_MAX], n: 0 };
    fn new(s: &[u8]) -> Option<Path> {
        if s.len() > PATH_MAX || s.contains(&0) || s.starts_with(b"/") || s.windows(2).any(|w| w == b"//") {
            return None;
        }
        let mut p = Path::EMPTY;
        p.b[..s.len()].copy_from_slice(s);
        p.n = s.len();
        Some(p)
    }
    fn bytes(&self) -> &[u8] {
        &self.b[..self.n]
    }
    fn as_str(&self) -> &str {
        core::str::from_utf8(self.bytes()).unwrap_or("?")
    }
    /// Its name in the file system: `home/` and the path.
    fn disk(&self) -> ([u8; 64], usize) {
        let mut d = [0u8; 64];
        d[..PREFIX.len()].copy_from_slice(PREFIX);
        d[PREFIX.len()..PREFIX.len() + self.n].copy_from_slice(self.bytes());
        (d, PREFIX.len() + self.n)
    }
    fn is_folder(&self) -> bool {
        self.bytes().ends_with(b"/")
    }
}

/// A file the user granted to an app.
#[derive(Clone, Copy)]
struct Grant {
    badge: u64,
    path: Path,
    write: bool,
}

struct Client {
    badge: u64,
    /// Where its frame was received, and where it is mapped.
    slot: u64,
    frame: Shared,
    /// Who it is, from the supervisor: its name, and whether it may
    /// manage all documents.
    name: [u8; 16],
    documents: bool,
}

/// One entry of the documents, from the last scan.
#[derive(Clone, Copy)]
struct Entry {
    path: Path,
    size: u32,
}

struct Service {
    fs: FsClient,
    buf: Shared,
    clients: [Option<Client>; MAX_CLIENTS],
    grants: [Option<Grant>; MAX_GRANTS],
    /// Whose staged write is in progress (badge, handle).
    staging: Option<(u64, u64)>,
    entries: [Entry; MAX_ENTRIES],
    nentries: usize,
    /// The accessibility service, if there is one.
    access: Option<AccessClient>,
}

impl Service {
    /// Reads every document's path and size from the file system.
    fn scan(&mut self) {
        self.nentries = 0;
        let mut k = 0;
        while let Ok(r) = self.fs.list(k) {
            k += 1;
            let n = (r & 0xffff_ffff) as usize;
            let name = &self.buf.bytes()[FS_NAME as usize..FS_NAME as usize + n.min(64)];
            if let Some(rest) = name.strip_prefix(PREFIX)
                && let Some(path) = Path::new(rest)
                && self.nentries < MAX_ENTRIES
                && path.n > 0
            {
                self.entries[self.nentries] = Entry { path, size: (r >> 32) as u32 };
                self.nentries += 1;
            }
        }
    }

    /// Entries directly inside folder `dir` (`""` or `a/b/`): folders
    /// first, then files, each by name.
    fn children(&self, dir: &[u8], out: &mut [usize; MAX_ENTRIES]) -> usize {
        let mut n = 0;
        for folders in [true, false] {
            let start = n;
            for (i, e) in self.entries[..self.nentries].iter().enumerate() {
                let Some(rest) = e.path.bytes().strip_prefix(dir) else { continue };
                let folder = rest.ends_with(b"/");
                let inside = rest.iter().filter(|&&b| b == b'/').count() == usize::from(folder);
                if !rest.is_empty() && inside && folder == folders {
                    out[n] = i;
                    n += 1;
                }
            }
            out[start..n].sort_unstable_by(|&a, &b| self.entries[a].path.bytes().cmp(self.entries[b].path.bytes()));
        }
        n
    }

    fn client(&self) -> Result<&Client, u64> {
        let b = rt::idl::badge();
        self.clients.iter().flatten().find(|c| c.badge == b).ok_or(err::NOT_ATTACHED)
    }

    /// The caller's grant `handle`.
    fn grant(&self, handle: u64) -> Result<Grant, u64> {
        let b = rt::idl::badge();
        let g = self.grants.get((handle as usize).wrapping_sub(1)).copied().flatten();
        g.filter(|g| g.badge == b).ok_or(err::NOT_FOUND)
    }

    fn new_grant(&mut self, badge: u64, path: Path, write: bool) -> Result<u64, u64> {
        // The same file again gets the same handle.
        if let Some(i) =
            self.grants.iter().position(|g| g.is_some_and(|g| g.badge == badge && g.path.bytes() == path.bytes()))
        {
            if let Some(g) = self.grants[i].as_mut() {
                g.write |= write;
            }
            return Ok(i as u64 + 1);
        }
        let i = self.grants.iter().position(Option::is_none).ok_or(err::NO_SPACE)?;
        self.grants[i] = Some(Grant { badge, path, write });
        Ok(i as u64 + 1)
    }

    /// The path at the start of the caller's frame, `n` bytes long.
    fn path_arg(&self, n: u64) -> Result<Path, u64> {
        let f = self.client()?.frame.bytes();
        let n = n as usize;
        if n > PATH_MAX {
            return Err(err::INVALID);
        }
        Path::new(&f[FS_NAME as usize..FS_NAME as usize + n]).ok_or(err::INVALID)
    }

    fn may_manage(&self) -> Result<(), u64> {
        if self.client()?.documents { Ok(()) } else { Err(err::DENIED) }
    }

    /// Puts a path in the file system's frame and returns its length.
    fn disk_name(&mut self, p: &Path) -> u64 {
        let (d, n) = p.disk();
        self.buf.bytes()[FS_NAME as usize..FS_NAME as usize + n].copy_from_slice(&d[..n]);
        n as u64
    }

    fn size_of(&mut self, p: &Path) -> u64 {
        self.scan();
        self.entries[..self.nentries].iter().find(|e| e.path.bytes() == p.bytes()).map_or(0, |e| u64::from(e.size))
    }
}

/// The picker: a modal window of this cell's own.
struct Picker<'a> {
    svc: &'a mut Service,
    win: Window,
    save: bool,
    app: [u8; 16],
    dir: Path,
    shown: [usize; MAX_ENTRIES],
    list: List,
    name: TextField<PATH_MAX>,
    pointer: (i32, i32),
    /// Last click: row and when, for double clicks.
    last: Option<(usize, u64)>,
    /// Where the left button went down: a button acts only if the press
    /// started on it, so dragging onto Save does not save.
    press: (i32, i32),
}

const LIST: Rect = Rect::new(12, 62, W - 24, H - 62 - 96);
const NAME: Rect = Rect::new(70, H - 84, W - 82, 30);
const CANCEL: Button = Button::new(Rect::new(W - 196, H - 44, 88, 32), "Cancel");
const OPEN: Button = Button { r: Rect::new(W - 100, H - 44, 88, 32), label: "Open", primary: true };
const SAVE: Button = Button { r: Rect::new(W - 100, H - 44, 88, 32), label: "Save", primary: true };
const UP: Button = Button::new(Rect::new(W - 72, 28, 60, 28), "Up");

enum Outcome {
    Picked(Path),
    Cancelled,
}

/// What woke the picker: the user, or a screen reader acting for them.
enum Input {
    Window(Event),
    /// An action from the accessibility service: kind and node (any
    /// value stays in the shared frame's action area).
    Access(u64, u64),
}

/// Node ids of the picker's tree.
mod id {
    pub const WINDOW: u64 = 1;
    pub const PLACE: u64 = 2;
    pub const UP: u64 = 3;
    pub const LIST: u64 = 4;
    pub const NAME: u64 = 5;
    pub const CANCEL: u64 = 6;
    pub const OK: u64 = 7;
    /// List rows: `ROW + row`.
    pub const ROW: u64 = 100;
}

impl Picker<'_> {
    fn ok(&self) -> Button {
        if self.save { SAVE } else { OPEN }
    }

    fn reload(&mut self) {
        self.svc.scan();
        let n = self.svc.children(self.dir.bytes(), &mut self.shown);
        self.list.count = n;
        self.list.top = 0;
        self.list.selected = None;
    }

    fn entry(&self, row: usize) -> Entry {
        self.svc.entries[self.shown[row]]
    }

    fn draw(&mut self) {
        let t = &LIGHT;
        let ok = self.ok();
        let s = &mut self.win.surface;
        s.fill(s.bounds(), t.bg);
        let app = core::str::from_utf8(&self.app).unwrap_or("?").trim_end_matches('\0');
        let x =
            s.text(&SANS_BOLD, 12, 8, if self.save { "Save a document from " } else { "Open a document in " }, t.text);
        s.text(&SANS_BOLD, x, 8, app, t.accent);
        let x = s.text(&SANS, 12, 34, "Documents", t.muted);
        if self.dir.n > 0 {
            let x = s.text(&SANS, x, 34, " / ", t.muted);
            s.text_fit(&SANS, x, 34, self.dir.as_str().trim_end_matches('/'), UP.r.x - x - 8, t.text);
        }
        let (px, py) = self.pointer;
        if self.dir.n > 0 {
            UP.draw(s, t, UP.hit(px, py), false);
        }
        s.frame(LIST.inset(-1), t.border);
        let entries = &self.svc.entries;
        let shown = &self.shown;
        let dir_n = self.dir.n;
        self.list.draw(s, t, self.list.hit(px, py), |s, i, r, _| {
            let e = entries[shown[i]];
            let name = &e.path.as_str()[dir_n..];
            let y = r.y + (r.h - i32::from(SANS.line)) / 2;
            if name.ends_with('/') {
                s.round(Rect::new(r.x + 10, r.y + 8, 16, 12), 2, 0x00e0_b050);
                s.text(&SANS, r.x + 34, y, name.trim_end_matches('/'), t.text);
            } else {
                s.round_border(Rect::new(r.x + 12, r.y + 6, 12, 16), 2, t.muted, t.field);
                s.text_fit(&SANS, r.x + 34, y, name, r.w - 120, t.text);
                let mut b = [0u8; 20];
                let size = ui::fmt_u64(u64::from(e.size), &mut b);
                let w = SANS.width(size) as i32 + SANS.width(" bytes") as i32;
                let x = s.text(&SANS, r.x + r.w - 14 - w, y, size, t.muted);
                s.text(&SANS, x, y, " bytes", t.muted);
            }
        });
        if self.list.count == 0 {
            s.text(&SANS, LIST.x + 12, LIST.y + 12, "No documents here yet.", t.muted);
        }
        if self.save {
            s.text(&SANS, 12, NAME.y + 7, "Name", t.text);
            self.name.draw(s, t, NAME, true, "file name");
        }
        CANCEL.draw(s, t, CANCEL.hit(px, py), false);
        ok.draw(s, t, ok.hit(px, py), false);
        self.win.present_all();
        self.publish();
    }

    /// Shows the accessibility service what is on the screen.
    fn publish(&mut self) {
        let Some(mut a) = self.svc.access else { return };
        let frame = Shared(heap(ACCESS_PAGE)).bytes();
        let mut w = Writer::new(&mut frame[..]);
        let app = core::str::from_utf8(&self.app).unwrap_or("?").trim_end_matches('\0');
        let mut title = [0u8; 64];
        let head: &[u8] = if self.save { b"Save a document from " } else { b"Open a document in " };
        let n = (head.len() + app.len()).min(64);
        title[..head.len()].copy_from_slice(head);
        title[head.len()..n].copy_from_slice(&app.as_bytes()[..n - head.len()]);
        fn node(id: u64, role: u8, depth: u8, r: Rect, label: &str) -> Node<'_> {
            Node { id, role, depth, bounds: [r.x as i16, r.y as i16, r.w as i16, r.h as i16], label, ..Node::default() }
        }
        let all = Rect::new(0, 0, W, H);
        w.push(&node(id::WINDOW, role::WINDOW, 0, all, core::str::from_utf8(&title[..n]).unwrap_or("")));
        let place = if self.dir.n > 0 { self.dir.as_str().trim_end_matches('/') } else { "Documents" };
        w.push(&Node { value: place, ..node(id::PLACE, role::LABEL, 1, Rect::new(12, 34, W - 24, 20), "Folder") });
        if self.dir.n > 0 {
            w.push(&node(id::UP, role::BUTTON, 1, UP.r, "Up"));
        }
        w.push(&node(id::LIST, role::LIST, 1, LIST, "Documents"));
        let mut size = [0u8; 20];
        for row in 0..self.list.count {
            let e = self.entry(row);
            let name = &e.path.as_str()[self.dir.n..];
            let folder = name.ends_with('/');
            let y = LIST.y + (row as i32 - self.list.top as i32) * self.list.row_h;
            let value = if folder { "folder" } else { ui::fmt_u64(u64::from(e.size), &mut size) };
            w.push(&Node {
                value,
                flags: if self.list.selected == Some(row) { flag::SELECTED } else { 0 },
                ..node(id::ROW + row as u64, role::LIST_ITEM, 2, Rect::new(LIST.x, y, LIST.w, self.list.row_h), name)
            });
        }
        if self.save {
            w.push(&Node {
                value: self.name.text.as_str(),
                flags: flag::FOCUSED,
                ..node(id::NAME, role::TEXT_INPUT, 1, NAME, "Name")
            });
        }
        w.push(&node(id::CANCEL, role::BUTTON, 1, CANCEL.r, "Cancel"));
        w.push(&node(id::OK, role::BUTTON, 1, self.ok().r, self.ok().label));
        let _ = a.publish(w.len() as u64);
    }

    /// The next input: a window event, or an action a screen reader asks
    /// for, sleeping until there is one. Both wake the same notification.
    fn next(&mut self) -> Input {
        loop {
            if let Some(e) = self.win.poll() {
                return Input::Window(e);
            }
            if let Some(a) = self.svc.access.as_mut()
                && let Ok(kind) = a.action()
            {
                let (node, _) = ax::get_action(Shared(heap(ACCESS_PAGE)).bytes());
                return Input::Access(kind, node);
            }
            let _ = sys::wait(IRQ_NOTE);
        }
    }

    /// Does what a screen reader asked, as the user would.
    fn act(&mut self, kind: u64, node: u64) -> Option<Outcome> {
        match (kind, node) {
            (action::CLICK, id::CANCEL) => Some(Outcome::Cancelled),
            (action::CLICK, id::OK) => self.activate(),
            (action::CLICK, id::UP) if self.dir.n > 0 => {
                self.up();
                None
            }
            (action::CLICK, n) if n >= id::ROW && ((n - id::ROW) as usize) < self.list.count => {
                let row = (n - id::ROW) as usize;
                self.list.selected = Some(row);
                self.select_into_name();
                // Choosing a folder opens it, as a double click does.
                if self.entry(row).path.is_folder() { self.activate() } else { None }
            }
            (action::SET_VALUE, id::NAME) if self.save => {
                self.name.text.set(ax::get_action(Shared(heap(ACCESS_PAGE)).bytes()).1);
                None
            }
            _ => None,
        }
    }

    /// The path to answer with, if the current choice is one.
    fn choice(&self) -> Option<Path> {
        if self.save {
            let name = self.name.text.bytes();
            if name.is_empty() || name.contains(&b'/') {
                return None;
            }
            let mut p = self.dir;
            if p.n + name.len() > PATH_MAX {
                return None;
            }
            p.b[p.n..p.n + name.len()].copy_from_slice(name);
            p.n += name.len();
            return Some(p);
        }
        let e = self.entry(self.list.selected?);
        (!e.path.is_folder()).then_some(e.path)
    }

    /// Enters the selected folder, or confirms; returns the outcome when
    /// the picker is done.
    fn activate(&mut self) -> Option<Outcome> {
        if let Some(row) = self.list.selected {
            let e = self.entry(row);
            if e.path.is_folder() {
                self.dir = e.path;
                self.reload();
                return None;
            }
        }
        self.choice().map(Outcome::Picked)
    }

    fn up(&mut self) {
        let b = self.dir.bytes();
        let cut = b[..b.len().saturating_sub(1)].iter().rposition(|&c| c == b'/').map_or(0, |i| i + 1);
        self.dir.n = cut;
        self.reload();
    }

    fn run(&mut self) -> Outcome {
        self.reload();
        self.draw();
        loop {
            let e = match self.next() {
                Input::Window(e) => e,
                Input::Access(kind, node) => {
                    if let Some(o) = self.act(kind, node) {
                        return o;
                    }
                    self.draw();
                    continue;
                }
            };
            let done = match e {
                Event::Close => Some(Outcome::Cancelled),
                Event::Key { code: ui::key::ESC, .. } => Some(Outcome::Cancelled),
                Event::Key { code: ui::key::ENTER, .. } => self.activate(),
                Event::Key { code, .. } if self.list.key(code) => {
                    self.select_into_name();
                    None
                }
                Event::Key { ch, code, .. } if self.save => {
                    self.name.key(ch, code);
                    None
                }
                Event::Button { x, y, down: true, button: 0 } => {
                    self.press = (x, y);
                    if let Some(row) = self.list.hit(x, y) {
                        let now = sys::rdtsc();
                        let double = self.last.is_some_and(|(r, t)| r == row && now - t < sys::tsc_khz() * 400);
                        self.last = Some((row, now));
                        self.list.selected = Some(row);
                        self.select_into_name();
                        if double { self.activate() } else { None }
                    } else if self.save && NAME.has(x, y) {
                        self.name.click(NAME, x);
                        None
                    } else {
                        None
                    }
                }
                Event::Button { x, y, down: false, button: 0 } => {
                    let p = self.press;
                    if CANCEL.clicked(p, x, y) {
                        Some(Outcome::Cancelled)
                    } else if self.ok().clicked(p, x, y) {
                        self.activate()
                    } else {
                        if self.dir.n > 0 && UP.clicked(p, x, y) {
                            self.up();
                        }
                        None
                    }
                }
                Event::Motion { x, y } => {
                    let before = self.hover_key();
                    self.pointer = (x, y);
                    if before == self.hover_key() {
                        continue;
                    }
                    None
                }
                Event::Wheel(d) => {
                    self.list.scroll(d * 2);
                    None
                }
                _ => None,
            };
            if let Some(o) = done {
                return o;
            }
            self.draw();
        }
    }

    /// What the pointer is over, for hover highlights.
    fn hover_key(&self) -> (Option<usize>, bool, bool, bool) {
        let (x, y) = self.pointer;
        (self.list.hit(x, y), CANCEL.hit(x, y), self.ok().hit(x, y), UP.hit(x, y))
    }

    /// Saving: picking a file puts its name in the name field.
    fn select_into_name(&mut self) {
        if let Some(row) = self.list.selected
            && self.save
        {
            let e = self.entry(row);
            if !e.path.is_folder() {
                self.name.text.set(&e.path.as_str()[self.dir.n..]);
            }
        }
    }
}

impl Files for Service {
    fn pick(&mut self, mode: u64, name_len: u64) -> Result<u64, u64> {
        let badge = rt::idl::badge();
        let c = self.client()?;
        let app = c.name;
        let suggested = self.path_arg(name_len.min(PATH_MAX as u64)).unwrap_or(Path::EMPTY);
        let win = Window::open_on(DISPLAY, W as u32, H as u32, if mode == files::SAVE { b"Save" } else { b"Open" })?;
        rt::println!(
            "documents: picker open for {} ({})",
            core::str::from_utf8(&app).unwrap_or("?").trim_end_matches('\0'),
            if mode == files::SAVE { "save" } else { "open" }
        );
        let mut name = TextField::default();
        name.text.set(suggested.as_str().rsplit('/').next().unwrap_or(""));
        let mut p = Picker {
            svc: self,
            win,
            save: mode == files::SAVE,
            app,
            dir: Path::EMPTY,
            shown: [0; MAX_ENTRIES],
            list: List::new(LIST, 28),
            name,
            pointer: (-1, -1),
            last: None,
            press: (-1, -1),
        };
        let outcome = p.run();
        p.win.close();
        if let Some(a) = self.access.as_mut() {
            let _ = a.publish(0);
        }
        let appname = core::str::from_utf8(&app).unwrap_or("?").trim_end_matches('\0');
        match outcome {
            Outcome::Cancelled => {
                rt::println!("documents: {appname} was given nothing (cancelled)");
                Err(err::NOT_FOUND)
            }
            Outcome::Picked(path) => {
                let write = mode == files::SAVE;
                let h = self.new_grant(badge, path, write)?;
                rt::println!(
                    "documents: the user gave {appname} {} for {}",
                    path.as_str(),
                    if write { "writing" } else { "reading" }
                );
                let f = self.client()?.frame.bytes();
                f[FS_NAME as usize..FS_NAME as usize + path.n].copy_from_slice(path.bytes());
                Ok(h | (path.n as u64) << 32)
            }
        }
    }

    fn size(&mut self, handle: u64) -> Result<u64, u64> {
        let g = self.grant(handle)?;
        Ok(self.size_of(&g.path))
    }

    fn read(&mut self, handle: u64, offset: u64) -> Result<u64, u64> {
        let g = self.grant(handle)?;
        let n = self.disk_name(&g.path);
        let got = match self.fs.read_at(n, offset) {
            Ok(got) => got,
            Err(err::NOT_FOUND) => 0, // picked to save, not written yet
            Err(e) => return Err(e),
        };
        let from = &self.buf.bytes()[FS_DATA as usize..(FS_DATA + got) as usize];
        self.client()?.frame.bytes()[FS_DATA as usize..(FS_DATA + got) as usize].copy_from_slice(from);
        Ok(got)
    }

    fn stage(&mut self, handle: u64, size: u64) -> Result<u64, u64> {
        let g = self.grant(handle)?;
        if !g.write || g.path.is_folder() {
            return Err(err::DENIED);
        }
        self.fs.stage(size)?;
        self.staging = Some((rt::idl::badge(), handle));
        Ok(0)
    }

    fn put(&mut self, handle: u64, offset: u64, len: u64) -> Result<u64, u64> {
        if self.staging != Some((rt::idl::badge(), handle)) || len > FS_MAX_DATA {
            return Err(err::NOT_FOUND);
        }
        let src = &self.client()?.frame.bytes()[FS_DATA as usize..(FS_DATA + len) as usize];
        self.buf.bytes()[FS_DATA as usize..(FS_DATA + len) as usize].copy_from_slice(src);
        self.fs.put(offset, len)
    }

    fn commit(&mut self, handle: u64) -> Result<u64, u64> {
        if self.staging != Some((rt::idl::badge(), handle)) {
            return Err(err::NOT_FOUND);
        }
        let g = self.grant(handle)?;
        self.staging = None;
        let n = self.disk_name(&g.path);
        self.fs.commit(n)?;
        let size = self.size_of(&g.path);
        let name = self.client().map(|c| c.name).unwrap_or([0; 16]);
        rt::println!(
            "documents: {} saved {} ({size} bytes)",
            core::str::from_utf8(&name).unwrap_or("?").trim_end_matches('\0'),
            g.path.as_str()
        );
        Ok(size)
    }

    fn close(&mut self, handle: u64) -> Result<u64, u64> {
        self.grant(handle)?;
        self.grants[handle as usize - 1] = None;
        Ok(0)
    }

    fn list(&mut self, dir_len: u64, index: u64) -> Result<u64, u64> {
        self.may_manage()?;
        let dir = if dir_len == 0 { Path::EMPTY } else { self.path_arg(dir_len)? };
        if !dir.bytes().is_empty() && !dir.is_folder() {
            return Err(err::INVALID);
        }
        if index == 0 {
            self.scan();
        }
        let mut shown = [0; MAX_ENTRIES];
        let n = self.children(dir.bytes(), &mut shown);
        let e = self.entries[*shown[..n].get(index as usize).ok_or(err::NOT_FOUND)?];
        let f = self.client()?.frame.bytes();
        f[FS_NAME as usize..FS_NAME as usize + e.path.n].copy_from_slice(e.path.bytes());
        Ok(e.path.n as u64 | u64::from(e.size) << 32)
    }

    fn open(&mut self, path_len: u64) -> Result<u64, u64> {
        self.may_manage()?;
        let p = self.path_arg(path_len)?;
        if p.n == 0 {
            return Err(err::INVALID);
        }
        if p.is_folder() {
            // A folder is an empty entry whose name ends in `/`.
            // Scanning uses the shared frame, so before the name goes in.
            self.scan();
            if !self.entries[..self.nentries].iter().any(|e| e.path.bytes() == p.bytes()) {
                let n = self.disk_name(&p);
                self.fs.write(n, 0)?;
            }
        }
        self.new_grant(rt::idl::badge(), p, true)
    }

    fn remove(&mut self, path_len: u64) -> Result<u64, u64> {
        self.may_manage()?;
        let p = self.path_arg(path_len)?;
        self.scan();
        if p.is_folder()
            && self.entries[..self.nentries].iter().any(|e| e.path.n > p.n && e.path.bytes().starts_with(p.bytes()))
        {
            return Err(err::EXISTS); // not empty
        }
        let n = self.disk_name(&p);
        self.fs.remove(n)?;
        // Handles to it, anyone's, go with it.
        for g in self.grants.iter_mut() {
            if g.is_some_and(|g| g.path.bytes() == p.bytes()) {
                *g = None;
            }
        }
        Ok(0)
    }

    fn rename(&mut self, handle: u64, path_len: u64) -> Result<u64, u64> {
        self.may_manage()?;
        let g = self.grant(handle)?;
        let to = self.path_arg(path_len)?;
        if g.path.is_folder() || to.is_folder() || to.n == 0 {
            return Err(err::INVALID);
        }
        if to.bytes() == g.path.bytes() {
            return Ok(0); // copying onto itself, then removing it, would lose it
        }
        // Copy through a staged write, which lands all at once, then
        // remove the old name.
        let size = self.size_of(&g.path);
        self.fs.stage(size)?;
        let mut off = 0;
        while off < size {
            let n = self.disk_name(&g.path);
            let got = self.fs.read_at(n, off)?;
            if got == 0 {
                break;
            }
            self.fs.put(off, got)?;
            off += got;
        }
        let n = self.disk_name(&to);
        self.fs.commit(n)?;
        let n = self.disk_name(&g.path);
        self.fs.remove(n)?;
        for x in self.grants.iter_mut().flatten() {
            if x.path.bytes() == g.path.bytes() {
                x.path = to;
            }
        }
        Ok(0)
    }

    fn attach(&mut self, slot: u64) -> Result<u64, u64> {
        let badge = rt::idl::badge();
        let frame = Shared(cell::map_attached(slot).map_err(|e| e as u64)?);
        let ask =
            |part| sys::call(SUPERVISOR, cell::CELLINFO, [badge, part, 0, 0]).map_or(cell::REFUSED, |m| m.words[0]);
        let kind = ask(0);
        let mut name = [0u8; 16];
        name[..8].copy_from_slice(&ask(1).to_le_bytes());
        name[8..].copy_from_slice(&ask(2).to_le_bytes());
        name[0] = name[0].to_ascii_uppercase();
        let documents = kind != cell::REFUSED && kind & cell::cellinfo::DOCUMENTS != 0;
        let c = Client { badge, slot, frame, name, documents };
        // Its own entry (a restarted app), else a free one, else one whose
        // app stopped (its frame is gone), else the first. The frame it
        // replaces is given back, and the next one goes to the lowest slot
        // no client holds, so repeated app launches do not run out of
        // slots (0.2.0).
        let i = (self.clients.iter().position(|c| c.as_ref().is_some_and(|c| c.badge == badge)))
            .or_else(|| self.clients.iter().position(Option::is_none))
            .or_else(|| self.clients.iter().position(|c| c.as_ref().is_some_and(|c| sys::identify(c.slot).is_err())))
            .unwrap_or(0);
        if let Some(old) = self.clients[i].take().filter(|c| c.slot != slot) {
            let _ = sys::unmap(old.slot);
            let _ = sys::delete(old.slot);
        }
        self.clients[i] = Some(c);
        let held = |s: u64| self.clients.iter().flatten().any(|c| c.slot == s);
        if let Some(s) = (cell::FIRST_FREE..HEAP_FRAMES).find(|&s| !held(s)) {
            rt::idl::receive_next_into(s);
        }
        Ok(0)
    }
}

fn main() -> ! {
    let mut fs = FsClient::new(FS);
    fs.attach(HEAP_FRAMES + FS_PAGE).expect("documents: attach a frame to the file system");
    let mut svc = Service {
        fs,
        buf: Shared(heap(FS_PAGE)),
        clients: [const { None }; MAX_CLIENTS],
        grants: [None; MAX_GRANTS],
        staging: None,
        entries: [Entry { path: Path::EMPTY, size: 0 }; MAX_ENTRIES],
        nentries: 0,
        access: None,
    };
    // The notification first, the frame last (see the access service).
    let mut access = AccessClient::new(ACCESS);
    if access.attach(IRQ_NOTE).and_then(|_| access.attach(HEAP_FRAMES + ACCESS_PAGE)).is_ok() {
        svc.access = Some(access);
    }
    svc.scan();
    serve_files(&mut svc, cell::SERVE, cell::FIRST_FREE)
}
