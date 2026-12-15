// SPDX-License-Identifier: MPL-2.0
//! Files (stage D3): browse and manage the user's documents: folders,
//! new folder, rename, delete.
//!
//! Managing all documents is authority no other app has: the manifest
//! declares it (`documents=yes`), the supervisor tells the documents
//! service so, and Settings will show it (D5). It still reaches nothing
//! outside the documents: not the rest of the disk, not devices.

#![no_std]
#![no_main]

use cells::ui::{self, Button, LIGHT, List, Rect, SANS, SANS_BOLD, TextField};
use cells::window::{Event, Window};
use interfaces::{FS_NAME, Files, FilesClient, files};
use rt::cell::{self, HEAP_FRAMES, heap};
use rt::sys;

rt::manifest!(
    b"name=files\napp=yes\ndocuments=yes\nuses=display,files\nheap=248\ngrow=707\nstart=demand\nnotify=yes\n"
);
rt::cell_main!(main);

const W: i32 = 600;
const H: i32 = 420;
/// Heap page 0, before the window's surface: the frame shared with the
/// documents service.
const FRAME_PAGE: u64 = 0;
// The window's surface starts at heap page 1 and grows from `heap=`.
const _: () = assert!(1 + cells::window::pages_for(W as u32, H as u32) == 248);
const _: () = assert!(1 + cells::window::MAX_PAGES == 707);
const PATH_MAX: usize = files::PATH_MAX;
const MAX: usize = 64;

const BAR: i32 = 48;
const UP: Button = Button::new(Rect::new(10, 9, 52, 30), "Up");
const NEW: Button = Button::new(Rect::new(70, 9, 100, 30), "New folder");
/// The toolbar's width: Files stays at least this wide.
const MIN_W: u32 = 340;
const RENAME: Button = Button::new(Rect::new(178, 9, 76, 30), "Rename");
const DELETE: Button = Button::new(Rect::new(262, 9, 70, 30), "Delete");
/// The list, the name field and the OK and Cancel buttons, for a
/// window of `w` x `h`.
fn layout(w: i32, h: i32) -> (Rect, Rect, Button, Button) {
    (
        Rect::new(0, BAR + 28, w, h - BAR - 28 - 48),
        Rect::new(12, h - 40, w - 216, 30),
        Button { r: Rect::new(w - 196, h - 40, 88, 30), label: "OK", primary: true },
        Button::new(Rect::new(w - 100, h - 40, 88, 30), "Cancel"),
    )
}

#[derive(Clone, Copy)]
struct Item {
    path: [u8; PATH_MAX],
    n: usize,
    size: u32,
}

impl Item {
    fn path(&self) -> &str {
        core::str::from_utf8(&self.path[..self.n]).unwrap_or("?")
    }
    fn folder(&self) -> bool {
        self.path().ends_with('/')
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Prompt {
    None,
    NewFolder,
    Rename,
}

struct App {
    win: Window,
    docs: FilesClient,
    dir: Item,
    items: [Item; MAX],
    list: List,
    prompt: Prompt,
    field: TextField<PATH_MAX>,
    pointer: (i32, i32),
    last: Option<(usize, u64)>,
    /// Where the left button went down.
    press: (i32, i32),
    status: &'static str,
}

fn frame() -> &'static mut [u8; 4096] {
    // SAFETY: heap page FRAME_PAGE is this cell's own, mapped read-write
    // for its life; the documents service reads it only during a call.
    unsafe { &mut *(heap(FRAME_PAGE) as *mut [u8; 4096]) }
}

fn put_path(p: &[u8]) -> u64 {
    frame()[FS_NAME as usize..FS_NAME as usize + p.len()].copy_from_slice(p);
    p.len() as u64
}

impl App {
    fn reload(&mut self) {
        let mut n = 0;
        while n < MAX {
            let d = put_path(&self.dir.path[..self.dir.n]);
            let Ok(r) = self.docs.list(d, n as u64) else { break };
            let len = ((r & 0xffff_ffff) as usize).min(PATH_MAX);
            let mut it = Item { path: [0; PATH_MAX], n: len, size: (r >> 32) as u32 };
            it.path[..len].copy_from_slice(&frame()[FS_NAME as usize..FS_NAME as usize + len]);
            self.items[n] = it;
            n += 1;
        }
        self.list.count = n;
        self.list.selected = self.list.selected.filter(|&s| s < n);
        self.list.show_selected();
    }

    fn layout(&self) -> (Rect, Rect, Button, Button) {
        layout(self.win.surface.w as i32, self.win.surface.h as i32)
    }

    fn draw(&mut self) {
        let t = &LIGHT;
        let (px, py) = self.pointer;
        let (_, field, ok, cancel) = self.layout();
        let s = &mut self.win.surface;
        let (w, h) = (s.w as i32, s.h as i32);
        s.fill(Rect::new(0, 0, w, BAR), t.panel);
        s.fill(Rect::new(0, BAR - 1, w, 1), t.border);
        let sel = self.list.selected.is_some();
        for b in [UP, NEW, RENAME, DELETE] {
            b.draw(s, t, b.hit(px, py), false);
        }
        if !sel {
            for b in [RENAME, DELETE] {
                s.shade(b.r, t.panel, 140);
            }
        }
        if self.dir.n == 0 {
            s.shade(UP.r, t.panel, 140);
        }
        s.fill(Rect::new(0, BAR, w, 28), t.bg);
        let x = s.text(&SANS_BOLD, 12, BAR + 6, "Documents", t.text);
        if self.dir.n > 0 {
            let x = s.text(&SANS, x, BAR + 6, " / ", t.muted);
            s.text(&SANS, x, BAR + 6, self.dir.path().trim_end_matches('/'), t.text);
        }
        let items = &self.items;
        let dn = self.dir.n;
        self.list.draw(s, t, self.list.hit(px, py), |s, i, r, _| {
            let it = items[i];
            let name = &it.path()[dn..];
            let y = r.y + (r.h - i32::from(SANS.line)) / 2;
            if it.folder() {
                s.round(Rect::new(r.x + 14, r.y + 8, 16, 12), 2, 0x00e0_b050);
                s.text(&SANS, r.x + 40, y, name.trim_end_matches('/'), t.text);
                s.text(&SANS, r.x + r.w - 80, y, "Folder", t.muted);
            } else {
                s.round_border(Rect::new(r.x + 16, r.y + 6, 12, 16), 2, t.muted, t.field);
                s.text_fit(&SANS, r.x + 40, y, name, r.w - 160, t.text);
                let mut b = [0u8; 20];
                let size = ui::fmt_u64(u64::from(it.size), &mut b);
                let x = s.text(&SANS, r.x + r.w - 110, y, size, t.muted);
                s.text(&SANS, x, y, " bytes", t.muted);
            }
        });
        if self.list.count == 0 {
            s.text(&SANS, 16, self.list.r.y + 14, "This folder is empty.", t.muted);
        }
        let foot = Rect::new(0, h - 48, w, 48);
        s.fill(foot, t.panel);
        s.fill(Rect::new(0, foot.y, w, 1), t.border);
        if self.prompt == Prompt::None {
            let y = foot.y + (48 - i32::from(SANS.line)) / 2;
            let x = s.number(&SANS, 12, y, self.list.count as u64, t.muted);
            let x = s.text(&SANS, x, y, if self.list.count == 1 { " item" } else { " items" }, t.muted);
            if !self.status.is_empty() {
                let x = s.text(&SANS, x, y, "  \u{2022}  ", t.muted);
                s.text(&SANS, x, y, self.status, t.text);
            }
        } else {
            let hint = if self.prompt == Prompt::NewFolder { "folder name" } else { "new name" };
            self.field.draw(s, t, field, true, hint);
            ok.draw(s, t, ok.hit(px, py), false);
            cancel.draw(s, t, cancel.hit(px, py), false);
        }
        self.win.present_all();
    }

    fn selected(&self) -> Option<Item> {
        self.list.selected.map(|i| self.items[i])
    }

    fn enter(&mut self, it: Item) {
        self.dir = it;
        self.list.selected = None;
        self.list.top = 0;
        self.reload();
    }

    fn up(&mut self) {
        let p = &self.dir.path[..self.dir.n];
        let cut = p[..p.len().saturating_sub(1)].iter().rposition(|&c| c == b'/').map_or(0, |i| i + 1);
        self.dir.n = cut;
        self.list.selected = None;
        self.reload();
    }

    /// The path of `name` in the current folder, with `suffix`.
    fn child(&self, name: &[u8], suffix: &[u8]) -> Option<Item> {
        let n = self.dir.n + name.len() + suffix.len();
        if name.is_empty() || name.contains(&b'/') || n > PATH_MAX {
            return None;
        }
        let mut it = self.dir;
        it.path[self.dir.n..self.dir.n + name.len()].copy_from_slice(name);
        it.path[self.dir.n + name.len()..n].copy_from_slice(suffix);
        it.n = n;
        Some(it)
    }

    fn confirm(&mut self) {
        let name = self.field.text.bytes();
        let mut name_buf = [0u8; PATH_MAX];
        name_buf[..name.len()].copy_from_slice(name);
        let name = &name_buf[..name.len()];
        self.status = match self.prompt {
            Prompt::NewFolder => match self.child(name, b"/") {
                Some(p) => match self.docs.open(put_path(&p.path[..p.n])) {
                    Ok(h) => {
                        let _ = self.docs.close(h);
                        rt::println!("files: made folder {}", p.path());
                        "Folder made"
                    }
                    Err(_) => "Could not make the folder",
                },
                None => "Not a valid name",
            },
            Prompt::Rename => match (self.selected(), self.child(name, b"")) {
                (Some(from), Some(to)) if !from.folder() => {
                    let r = self.docs.open(put_path(&from.path[..from.n])).and_then(|h| {
                        let r = self.docs.rename(h, put_path(&to.path[..to.n]));
                        let _ = self.docs.close(h);
                        r
                    });
                    match r {
                        Ok(_) => {
                            rt::println!("files: renamed {} to {}", from.path(), to.path());
                            "Renamed"
                        }
                        Err(_) => "Could not rename it",
                    }
                }
                _ => "Only files can be renamed, to a valid name",
            },
            Prompt::None => "",
        };
        self.prompt = Prompt::None;
        self.reload();
    }

    fn delete(&mut self) {
        let Some(it) = self.selected() else { return };
        self.status = match self.docs.remove(put_path(&it.path[..it.n])) {
            Ok(_) => {
                rt::println!("files: deleted {}", it.path());
                "Deleted"
            }
            Err(rt::idl::err::EXISTS) => "Empty the folder first",
            Err(_) => "Could not delete it",
        };
        self.reload();
    }

    /// Handles one event; returns whether to redraw.
    fn event(&mut self, e: Event) -> bool {
        let (_, field, ok, cancel) = self.layout();
        match e {
            Event::Key { ch, code, .. } if self.prompt != Prompt::None => {
                match code {
                    ui::key::ENTER => self.confirm(),
                    ui::key::ESC => self.prompt = Prompt::None,
                    _ => {
                        self.field.key(ch, code);
                    }
                }
                true
            }
            Event::Key { code: ui::key::ENTER, .. } => {
                if let Some(it) = self.selected().filter(Item::folder) {
                    self.enter(it);
                }
                true
            }
            Event::Key { code: ui::key::BACKSPACE, .. } if self.dir.n > 0 => {
                self.up();
                true
            }
            Event::Key { code: ui::key::DELETE, .. } => {
                self.delete();
                true
            }
            Event::Key { code, .. } => self.list.key(code),
            Event::Button { x, y, down: true, button: 0 } => {
                self.press = (x, y);
                if let Some(row) = self.list.hit(x, y) {
                    let now = sys::rdtsc();
                    let double = self.last.is_some_and(|(r, t)| r == row && now - t < sys::tsc_khz() * 400);
                    self.last = Some((row, now));
                    self.list.selected = Some(row);
                    if double && self.items[row].folder() {
                        self.enter(self.items[row]);
                    }
                } else if self.prompt != Prompt::None && field.has(x, y) {
                    self.field.click(field, x);
                }
                true
            }
            Event::Button { x, y, down: false, button: 0 } => {
                let p = self.press;
                if self.prompt != Prompt::None {
                    if ok.clicked(p, x, y) {
                        self.confirm();
                    } else if cancel.clicked(p, x, y) {
                        self.prompt = Prompt::None;
                    }
                } else if UP.clicked(p, x, y) && self.dir.n > 0 {
                    self.up();
                } else if NEW.clicked(p, x, y) {
                    self.prompt = Prompt::NewFolder;
                    self.field.text.clear();
                } else if RENAME.clicked(p, x, y) && self.selected().is_some_and(|i| !i.folder()) {
                    self.prompt = Prompt::Rename;
                    let it = self.selected().unwrap_or(self.dir);
                    let name = &it.path()[self.dir.n..];
                    let mut b = [0u8; PATH_MAX];
                    b[..name.len()].copy_from_slice(name.as_bytes());
                    self.field.text.set(core::str::from_utf8(&b[..name.len()]).unwrap_or(""));
                } else if DELETE.clicked(p, x, y) {
                    self.delete();
                }
                true
            }
            Event::Motion { x, y } => {
                let key = |p: (i32, i32)| {
                    let (x, y) = p;
                    (self.list.hit(x, y), [UP, NEW, RENAME, DELETE, ok, cancel].map(|b| b.hit(x, y)))
                };
                let before = key(self.pointer);
                self.pointer = (x, y);
                before != key(self.pointer)
            }
            Event::Leave => {
                self.pointer = (-1, -1);
                true
            }
            Event::Wheel(d) => self.list.scroll(d * 2),
            Event::Resize { w, h } => {
                // Never narrower than the toolbar; the compositor shows
                // the size the app answers with.
                self.win.set_size(w.max(MIN_W), h);
                self.list.r = self.layout().0;
                self.list.show_selected();
                true
            }
            _ => false,
        }
    }
}

fn main() -> ! {
    let win = match Window::open_resizable(W as u32, H as u32, b"Files") {
        Ok(w) => w,
        Err(e) => panic!("files: no window ({e})"),
    };
    let mut docs = FilesClient::new(cell::USES + 1);
    if let Err(e) = docs.attach(HEAP_FRAMES + FRAME_PAGE) {
        panic!("files: the documents service refused a frame ({e})");
    }
    let mut app = App {
        win,
        docs,
        dir: Item { path: [0; PATH_MAX], n: 0, size: 0 },
        items: [Item { path: [0; PATH_MAX], n: 0, size: 0 }; MAX],
        list: List::new(layout(W, H).0, 30),
        prompt: Prompt::None,
        field: TextField::default(),
        pointer: (-1, -1),
        last: None,
        press: (-1, -1),
        status: "",
    };
    app.reload();
    app.draw();
    rt::println!("files: window open, {} items", app.list.count);
    loop {
        let mut e = app.win.wait();
        let mut redraw = false;
        loop {
            if e == Event::Close {
                app.win.close_and_exit();
            }
            redraw |= app.event(e);
            match app.win.poll() {
                Some(n) => e = n,
                None => break,
            }
        }
        if redraw {
            app.draw();
        }
    }
}
