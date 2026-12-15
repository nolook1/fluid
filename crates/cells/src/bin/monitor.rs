// SPDX-License-Identifier: MPL-2.0
//! System monitor: RAM in use and cells running, from the supervisor. It
//! has no timer: it reads the numbers when it opens and when Refresh is
//! pressed, so an idle monitor costs nothing.

#![no_std]
#![no_main]

use cells::ui::{Button, LIGHT, Rect, SANS, SANS_BOLD, SANS_LARGE};
use cells::window::{Event, Window};
use rt::cell::{MEMINFO, SUPERVISOR};
use rt::sys;

rt::manifest!(b"name=monitor\napp=yes\nsysinfo=yes\nuses=display\nheap=88\nstart=demand\nnotify=yes\n");
rt::cell_main!(main);

const W: i32 = 360;
const H: i32 = 240;
const REFRESH: Button = Button { r: Rect::new(W - 102, H - 42, 90, 30), label: "Refresh", primary: true };

fn info(what: u64) -> u64 {
    sys::call(SUPERVISOR, MEMINFO, [what, 0, 0, 0]).map(|m| m.words[0]).unwrap_or(0)
}

fn draw(win: &mut Window, hover: bool, down: bool) {
    let (used, total, cells) = (info(0), info(1), info(2));
    let t = &LIGHT;
    let s = &mut win.surface;
    s.fill(s.bounds(), t.bg);
    s.text(&SANS_BOLD, 16, 14, "Memory", t.muted);
    let x = s.number(&SANS_LARGE, 16, 34, used >> 20, t.text);
    let x = s.text(&SANS_LARGE, x, 34, " MiB", t.text);
    let x = s.text(&SANS, x + 8, 40, "of ", t.muted);
    let x = s.number(&SANS, x, 40, total >> 20, t.muted);
    s.text(&SANS, x, 40, " MiB in use", t.muted);
    let bar = Rect::new(16, 66, W - 32, 10);
    s.round(bar, 5, t.panel);
    let filled = ((bar.w as u64 * used) / total.max(1)).max(10) as i32;
    s.round(Rect::new(bar.x, bar.y, filled.min(bar.w), bar.h), 5, t.accent);
    s.text(&SANS_BOLD, 16, 98, "Cells running", t.muted);
    let x = s.number(&SANS_LARGE, 16, 118, cells, t.text);
    s.text(&SANS, x + 8, 124, "each in its own boundary", t.muted);
    REFRESH.draw(s, t, hover, down);
    win.present_all();
    rt::println!(
        "monitor: RAM in use {} KiB of {} MiB ({} KiB handed out by init, the rest substrate and init itself), \
         {cells} cells running",
        used >> 10,
        total >> 20,
        info(3) >> 10
    );
}

fn main() -> ! {
    let mut win = match Window::open(W as u32, H as u32, b"Monitor") {
        Ok(w) => w,
        Err(e) => panic!("monitor: no window ({e})"),
    };
    let (mut hover, mut down) = (false, false);
    draw(&mut win, hover, down);
    loop {
        match win.wait() {
            Event::Close => win.close_and_exit(),
            Event::Button { x, y, down: d, button: 0 } => {
                down = d && REFRESH.hit(x, y);
                draw(&mut win, REFRESH.hit(x, y), down);
            }
            Event::Motion { x, y } if REFRESH.hit(x, y) != hover => {
                hover = !hover;
                draw(&mut win, hover, down);
            }
            Event::Leave if hover => {
                hover = false;
                draw(&mut win, hover, down);
            }
            _ => {}
        }
    }
}
