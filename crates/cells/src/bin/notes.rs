// SPDX-License-Identifier: MPL-2.0
//! Notes: a text editor in a window. Started on demand from the
//! launcher; sleeps until the compositor has an event for it, and exits
//! when its window is closed.
//!
//! It has no access to the user's documents of its own: Open and Save
//! ask the documents service to show its picker, and get back a handle
//! to the one file the user chose there (stage D3).

#![no_std]
#![no_main]

use cells::ui::{self, Button, Editor, LIGHT, Rect, SANS};
use cells::window::{Event, Window};
use interfaces::{FS_DATA, FS_MAX_DATA, FS_NAME, Files, FilesClient, files};
use rt::cell::{self, HEAP_FRAMES, heap};
use rt::idl::err;

rt::manifest!(b"name=notes\napp=yes\nuses=display,files\nheap=209\ngrow=707\nstart=demand\nnotify=yes\n");
rt::cell_main!(main);

const W: i32 = 560;
const H: i32 = 380;
const BAR: i32 = 44;
const STATUS: i32 = 26;
const CLEAR: Button = Button::new(Rect::new(10, 8, 72, 28), "Clear");
const OPEN: Button = Button::new(Rect::new(90, 8, 72, 28), "Open");
const SAVE: Button = Button::new(Rect::new(170, 8, 72, 28), "Save");
const BUTTONS: [Button; 3] = [CLEAR, OPEN, SAVE];

/// Heap page 0, before the window's surface: the frame shared with the
/// documents service.
const FRAME_PAGE: u64 = 0;
// The window's surface starts at heap page 1 and grows from `heap=`.
const _: () = assert!(1 + cells::window::pages_for(W as u32, H as u32) == 209);
const _: () = assert!(1 + cells::window::MAX_PAGES == 707);

fn frame() -> &'static mut [u8; 4096] {
    // SAFETY: heap page FRAME_PAGE is this cell's own, mapped read-write
    // for its life; the documents service reads it only during a call.
    unsafe { &mut *(heap(FRAME_PAGE) as *mut [u8; 4096]) }
}

struct Notes {
    win: Window,
    docs: Option<FilesClient>,
    /// The file the user chose, its path, and whether there are changes
    /// since it was opened or saved.
    file: Option<u64>,
    path: [u8; files::PATH_MAX],
    path_len: usize,
    dirty: bool,
    status: &'static str,
    ed: Editor<8192>,
    focused: bool,
    pointer: (i32, i32),
    down: bool,
    /// Where the left button went down.
    press: (i32, i32),
}

impl Notes {
    fn draw(&mut self) {
        let t = &LIGHT;
        let s = &mut self.win.surface;
        let (w, h) = (s.w as i32, s.h as i32);
        let edit = Rect::new(0, BAR, w, h - BAR - STATUS);
        s.fill(Rect::new(0, 0, w, BAR), t.panel);
        s.fill(Rect::new(0, BAR - 1, w, 1), t.border);
        let (px, py) = self.pointer;
        for b in BUTTONS {
            b.draw(s, t, b.hit(px, py), self.down && b.hit(px, py));
        }
        if self.docs.is_none() {
            s.shade(OPEN.r.union(SAVE.r), t.panel, 140);
        }
        self.ed.draw(s, t, edit, self.focused);
        let st = Rect::new(0, h - STATUS, w, STATUS);
        s.fill(st, t.panel);
        s.fill(Rect::new(0, st.y, w, 1), t.border);
        let text = self.ed.text.as_str();
        let lines = text.bytes().filter(|&b| b == b'\n').count() as u64 + 1;
        let y = st.y + (STATUS - i32::from(SANS.line)) / 2;
        let x = s.number(&SANS, 12, y, lines, t.muted);
        let x = s.text(&SANS, x, y, if lines == 1 { " line, " } else { " lines, " }, t.muted);
        let x = s.number(&SANS, x, y, text.chars().count() as u64, t.muted);
        let x = s.text(&SANS, x, y, " characters", t.muted);
        let name = core::str::from_utf8(&self.path[..self.path_len]).unwrap_or("?");
        let x = if self.file.is_some() {
            let x = s.text(&SANS, x, y, "  \u{2022}  ", t.muted);
            let x = s.text(&SANS, x, y, name, t.text);
            if self.dirty { s.text(&SANS, x, y, " (edited)", t.muted) } else { x }
        } else {
            x
        };
        if !self.status.is_empty() {
            let x = s.text(&SANS, x, y, "  \u{2022}  ", t.muted);
            s.text(&SANS, x, y, self.status, t.muted);
        }
        self.win.present_all();
    }

    /// The editor's box, below the buttons and above the status bar.
    fn edit(&self) -> Rect {
        let s = &self.win.surface;
        Rect::new(0, BAR, s.w as i32, s.h as i32 - BAR - STATUS)
    }

    /// Handles one event; returns whether to redraw.
    fn event(&mut self, e: Event) -> bool {
        let edit = self.edit();
        match e {
            // Ctrl+O and Ctrl+S.
            Event::Key { code: 24, mods, .. } if mods & ui::key::CTRL != 0 => {
                self.status = self.open();
                true
            }
            Event::Key { code: 31, mods, .. } if mods & ui::key::CTRL != 0 => {
                self.status = self.save();
                true
            }
            Event::Key { ch, code, .. } => {
                if code == ui::key::ENTER {
                    // The line just finished, for whoever reads the log.
                    let t = self.ed.text.as_str();
                    let at = self.ed.text.caret;
                    let start = t[..at].rfind('\n').map_or(0, |i| i + 1);
                    rt::println!("notes: line {:?}", &t[start..at]);
                }
                let changed = self.ed.key(edit, ch, code);
                self.dirty |= changed && (ch.is_some() || code == ui::key::BACKSPACE || code == ui::key::DELETE);
                changed
            }
            Event::Button { x, y, down, button: 0 } => {
                self.down = down;
                if down {
                    self.press = (x, y);
                }
                let p = self.press;
                if down && edit.has(x, y) {
                    self.ed.click(edit, x, y);
                } else if !down && CLEAR.clicked(p, x, y) {
                    self.ed.text.clear();
                    self.ed.top = 0;
                    self.dirty = true;
                } else if !down && OPEN.clicked(p, x, y) {
                    self.status = self.open();
                } else if !down && SAVE.clicked(p, x, y) {
                    self.status = self.save();
                }
                true
            }
            Event::Motion { x, y } => {
                let (ox, oy) = self.pointer;
                self.pointer = (x, y);
                BUTTONS.iter().any(|b| b.hit(ox, oy) != b.hit(x, y))
            }
            Event::Leave => {
                self.pointer = (-1, -1);
                true
            }
            Event::Wheel(d) => self.ed.scroll(edit, d * 3),
            Event::Focus(f) => {
                self.focused = f;
                true
            }
            Event::Resize { w, h } => {
                self.win.set_size(w, h);
                // Keep the caret in view in the new box.
                let edit = self.edit();
                self.ed.scroll_to_caret(edit);
                true
            }
            _ => false,
        }
    }

    /// Remembers the handle and path a pick answered with.
    fn chose(&mut self, r: u64) {
        if let (Some(d), Some(old)) = (self.docs.as_mut(), self.file) {
            let _ = d.close(old);
        }
        let len = ((r >> 32) as usize).min(files::PATH_MAX);
        self.path[..len].copy_from_slice(&frame()[FS_NAME as usize..FS_NAME as usize + len]);
        self.path_len = len;
        self.file = Some(r & 0xffff_ffff);
    }

    fn open(&mut self) -> &'static str {
        let Some(docs) = self.docs.as_mut() else { return "No documents service" };
        let r = match docs.pick(files::OPEN, 0) {
            Ok(r) => r,
            Err(err::NOT_FOUND) => return "",
            Err(_) => return "Could not open",
        };
        self.chose(r);
        let (Some(docs), Some(h)) = (self.docs.as_mut(), self.file) else { return "" };
        let size = docs.size(h).unwrap_or(0) as usize;
        let buf = &mut self.ed.text.buf;
        let mut at = 0;
        while at < size.min(buf.len()) {
            let Ok(n) = docs.read(h, at as u64) else { return "Could not read the file" };
            let n = (n as usize).min(FS_MAX_DATA as usize).min(buf.len() - at);
            if n == 0 {
                break;
            }
            buf[at..at + n].copy_from_slice(&frame()[FS_DATA as usize..FS_DATA as usize + n]);
            at += n;
        }
        // Keep only whole UTF-8 text.
        let len = core::str::from_utf8(&buf[..at]).map_or_else(|e| e.valid_up_to(), str::len);
        self.ed.text.len = len;
        self.ed.text.caret = 0;
        self.ed.top = 0;
        self.dirty = false;
        rt::println!(
            "notes: opened {} ({} bytes)",
            core::str::from_utf8(&self.path[..self.path_len]).unwrap_or("?"),
            len
        );
        if size > buf.len() { "Too long: showing the start" } else { "Opened" }
    }

    fn save(&mut self) -> &'static str {
        if self.docs.is_none() {
            return "No documents service";
        }
        if self.file.is_none() {
            let name = b"note.txt";
            frame()[FS_NAME as usize..FS_NAME as usize + name.len()].copy_from_slice(name);
            let Some(docs) = self.docs.as_mut() else { return "" };
            match docs.pick(files::SAVE, name.len() as u64) {
                Ok(r) => self.chose(r),
                Err(err::NOT_FOUND) => return "",
                Err(_) => return "Could not save",
            }
        }
        let (Some(docs), Some(h)) = (self.docs.as_mut(), self.file) else { return "" };
        let text = self.ed.text.bytes();
        if docs.stage(h, text.len() as u64).is_err() {
            return "Could not save";
        }
        for (i, chunk) in text.chunks(FS_MAX_DATA as usize).enumerate() {
            frame()[FS_DATA as usize..FS_DATA as usize + chunk.len()].copy_from_slice(chunk);
            if docs.put(h, (i * FS_MAX_DATA as usize) as u64, chunk.len() as u64).is_err() {
                return "Could not save";
            }
        }
        if docs.commit(h).is_err() {
            return "Could not save";
        }
        self.dirty = false;
        rt::println!(
            "notes: saved {} ({} bytes)",
            core::str::from_utf8(&self.path[..self.path_len]).unwrap_or("?"),
            text.len()
        );
        "Saved"
    }
}

fn main() -> ! {
    let win = match Window::open_resizable(W as u32, H as u32, b"Notes") {
        Ok(w) => w,
        Err(e) => panic!("notes: no window ({e})"),
    };
    // Without the documents service Notes still edits; Open and Save
    // say so.
    let mut docs = FilesClient::new(cell::USES + 1);
    let docs = match docs.attach(HEAP_FRAMES + FRAME_PAGE) {
        Ok(_) => Some(docs),
        Err(e) => {
            rt::println!("notes: no documents service ({e})");
            None
        }
    };
    let mut n = Notes {
        win,
        docs,
        file: None,
        path: [0; files::PATH_MAX],
        path_len: 0,
        dirty: false,
        status: "",
        ed: Editor::default(),
        focused: true,
        pointer: (-1, -1),
        down: false,
        press: (-1, -1),
    };
    n.draw();
    rt::println!("notes: window open");
    loop {
        let mut e = n.win.wait();
        let mut redraw = false;
        // Take everything already queued before drawing once.
        loop {
            if e == Event::Close {
                rt::println!("notes: closing");
                n.win.close_and_exit();
            }
            redraw |= n.event(e);
            match n.win.poll() {
                Some(next) => e = next,
                None => break,
            }
        }
        if redraw {
            n.draw();
        }
    }
}
