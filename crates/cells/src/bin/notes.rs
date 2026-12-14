// SPDX-License-Identifier: MPL-2.0
//! Notes (Phase 10): a window to type into. Started on demand from the
//! launcher; sleeps until the compositor has an event for it.

#![no_std]
#![no_main]

use cells::ui::{self, Button, TextArea};
use cells::window::Window;
use interfaces::event;

rt::manifest!(b"name=notes\nuses=display\nheap=62\nstart=demand\nnotify=yes\n");
rt::cell_main!(main);

const W: u32 = 320;
const H: u32 = 196;
const CLEAR: Button = Button { x: 8, y: 160, w: 84, h: 28, label: b"Clear" };

fn draw(win: &mut Window, text: &TextArea<512>) {
    let s = &mut win.surface;
    s.fill(0, 0, W, H, ui::BG);
    text.draw(s, 8, 8, W - 16, 144);
    CLEAR.draw(s);
    let x = s.number(110, 165, text.len as u64, ui::MUTED);
    s.text(x, 165, b" chars", ui::MUTED);
    win.present_all();
}

fn main() -> ! {
    let mut win = match Window::open(W, H, b"Notes") {
        Ok(w) => w,
        Err(e) => panic!("notes: no window ({e})"),
    };
    let mut text = TextArea::<512>::default();
    draw(&mut win, &text);
    rt::println!("notes: window open");
    loop {
        let e = win.next_event();
        let changed = match event::kind(e) {
            event::KEY => {
                let c = event::a(e) as u8;
                if c == 10 {
                    // The line just finished, for whoever reads the log.
                    let t = text.text();
                    let start = t.iter().rposition(|&b| b == 10).map_or(0, |i| i + 1);
                    rt::println!("notes: line {:?}", core::str::from_utf8(&t[start..]).unwrap_or("?"));
                }
                text.key(c)
            }
            event::BUTTON if event::b(e) == 1 => {
                let (x, y) = ((event::a(e) & 0xfff) as u32, (event::a(e) >> 12) as u32);
                if CLEAR.hit(x, y) {
                    text.len = 0;
                    true
                } else {
                    false
                }
            }
            _ => false,
        };
        if changed {
            draw(&mut win, &text);
        }
    }
}
