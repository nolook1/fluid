// SPDX-License-Identifier: MPL-2.0
//! System monitor (Phase 10): RAM in use and cells running, from the
//! supervisor. It has no timer: it reads the numbers when it opens and
//! when Refresh is pressed, so an idle monitor costs nothing.

#![no_std]
#![no_main]

use cells::ui::{self, Button};
use cells::window::Window;
use interfaces::event;
use rt::cell::{MEMINFO, SUPERVISOR};
use rt::sys;

rt::manifest!(b"name=monitor\nuses=display\nheap=44\nstart=demand\nnotify=yes\n");
rt::cell_main!(main);

const W: u32 = 300;
const H: u32 = 150;
const REFRESH: Button = Button { x: 8, y: 112, w: 108, h: 28, label: b"Refresh" };

fn info(what: u64) -> u64 {
    sys::call(SUPERVISOR, MEMINFO, [what, 0, 0, 0]).map(|m| m.words[0]).unwrap_or(0)
}

fn draw(win: &mut Window) {
    let (used, total, cells) = (info(0), info(1), info(2));
    let s = &mut win.surface;
    s.fill(0, 0, W, H, ui::BG);
    let x = s.text(8, 10, b"RAM in use ", ui::FG);
    let x = s.number(x, 10, used >> 20, ui::ACCENT);
    s.text(x, 10, b" MiB", ui::FG);
    let x = s.text(8, 36, b"of ", ui::MUTED);
    let x = s.number(x, 36, total >> 20, ui::MUTED);
    s.text(x, 36, b" MiB", ui::MUTED);
    let x = s.text(8, 62, b"Cells running ", ui::FG);
    s.number(x, 62, cells, ui::ACCENT);
    REFRESH.draw(s);
    win.present_all();
    let cells_kib = info(3) >> 10;
    rt::println!(
        "monitor: RAM in use {} KiB of {} MiB ({cells_kib} KiB handed out by init, the rest substrate and init \
         itself), {cells} cells running",
        used >> 10,
        total >> 20
    );
}

fn main() -> ! {
    let mut win = match Window::open(W, H, b"Monitor") {
        Ok(w) => w,
        Err(e) => panic!("monitor: no window ({e})"),
    };
    draw(&mut win);
    loop {
        let e = win.next_event();
        if event::kind(e) == event::BUTTON && event::b(e) == 1 {
            let (x, y) = ((event::a(e) & 0xfff) as u32, (event::a(e) >> 12) as u32);
            if REFRESH.hit(x, y) {
                draw(&mut win);
            }
        }
    }
}
