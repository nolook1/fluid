// SPDX-License-Identifier: MPL-2.0
//! Notes: a text editor in a window. Started on demand from the
//! launcher; sleeps until the compositor has an event for it, and exits
//! when its window is closed.

#![no_std]
#![no_main]

use cells::ui::{self, Button, Editor, LIGHT, Rect, SANS};
use cells::window::{Event, Window};

rt::manifest!(b"name=notes\napp=yes\nuses=display\nheap=208\nstart=demand\nnotify=yes\n");
rt::cell_main!(main);

const W: i32 = 560;
const H: i32 = 380;
const BAR: i32 = 44;
const STATUS: i32 = 26;
const CLEAR: Button = Button::new(Rect::new(10, 8, 72, 28), "Clear");
const EDIT: Rect = Rect::new(0, BAR, W, H - BAR - STATUS);

struct Notes {
    win: Window,
    ed: Editor<8192>,
    focused: bool,
    pointer: (i32, i32),
    down: bool,
}

impl Notes {
    fn draw(&mut self) {
        let t = &LIGHT;
        let s = &mut self.win.surface;
        s.fill(Rect::new(0, 0, W, BAR), t.panel);
        s.fill(Rect::new(0, BAR - 1, W, 1), t.border);
        let (px, py) = self.pointer;
        CLEAR.draw(s, t, CLEAR.hit(px, py), self.down && CLEAR.hit(px, py));
        self.ed.draw(s, t, EDIT, self.focused);
        let st = Rect::new(0, H - STATUS, W, STATUS);
        s.fill(st, t.panel);
        s.fill(Rect::new(0, st.y, W, 1), t.border);
        let text = self.ed.text.as_str();
        let lines = text.bytes().filter(|&b| b == b'\n').count() as u64 + 1;
        let y = st.y + (STATUS - i32::from(SANS.line)) / 2;
        let x = s.number(&SANS, 12, y, lines, t.muted);
        let x = s.text(&SANS, x, y, if lines == 1 { " line, " } else { " lines, " }, t.muted);
        let x = s.number(&SANS, x, y, text.chars().count() as u64, t.muted);
        s.text(&SANS, x, y, " characters", t.muted);
        self.win.present_all();
    }

    /// Handles one event; returns whether to redraw.
    fn event(&mut self, e: Event) -> bool {
        match e {
            Event::Key { ch, code, .. } => {
                if code == ui::key::ENTER {
                    // The line just finished, for whoever reads the log.
                    let t = self.ed.text.as_str();
                    let at = self.ed.text.caret;
                    let start = t[..at].rfind('\n').map_or(0, |i| i + 1);
                    rt::println!("notes: line {:?}", &t[start..at]);
                }
                self.ed.key(EDIT, ch, code)
            }
            Event::Button { x, y, down, button: 0 } => {
                self.down = down;
                if down && EDIT.has(x, y) {
                    self.ed.click(EDIT, x, y);
                } else if !down && CLEAR.hit(x, y) {
                    self.ed.text.clear();
                    self.ed.top = 0;
                }
                true
            }
            Event::Motion { x, y } => {
                let was = CLEAR.hit(self.pointer.0, self.pointer.1);
                self.pointer = (x, y);
                was != CLEAR.hit(x, y)
            }
            Event::Leave => {
                self.pointer = (-1, -1);
                true
            }
            Event::Wheel(d) => self.ed.scroll(EDIT, d * 3),
            Event::Focus(f) => {
                self.focused = f;
                true
            }
            _ => false,
        }
    }
}

fn main() -> ! {
    let win = match Window::open(W as u32, H as u32, b"Notes") {
        Ok(w) => w,
        Err(e) => panic!("notes: no window ({e})"),
    };
    let mut n = Notes { win, ed: Editor::default(), focused: true, pointer: (-1, -1), down: false };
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
