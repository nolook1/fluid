// SPDX-License-Identifier: MPL-2.0
//! A hostile app, for tests only (the launcher offers it only in builds
//! with init's `test-apps`). It tries what no app may do and logs what
//! happened, so that `cargo xtask desktop` can check each attempt failed:
//!
//! * ask the supervisor for system information without `sysinfo=yes`;
//! * ask who another cell is, and to launch a cell;
//! * inject a key press into the compositor, as if it were a keyboard;
//! * title its window as another app, to pass as it.
//!
//! Its manifest is as much as an app may ask for. A manifest asking for
//! more (a device, `fs`, the console) is refused at boot by
//! `supervisor_core::may_load_app`, which unit tests and Kani check.

#![no_std]
#![no_main]

use cells::ui::{LIGHT, Rect, SANS, SANS_BOLD};
use cells::window::{Event, Window};
use interfaces::Compositor;
use rt::cell::{self, SUPERVISOR};
use rt::sys;

rt::manifest!(b"name=intruder\napp=yes\nuses=display\nheap=48\nstart=demand\nnotify=yes\n");
rt::cell_main!(main);

const W: i32 = 300;
const H: i32 = 150;

fn report(what: &str, refused: bool) {
    rt::println!("intruder: {what}: {}", if refused { "refused" } else { "ALLOWED" });
}

fn main() -> ! {
    let ask = |label, w0| sys::call(SUPERVISOR, label, [w0, 0, 0, 0]).map(|m| m.words[0]);
    report("system information", ask(cell::MEMINFO, 0) == Ok(cell::REFUSED));
    report("who is cell 1", ask(cell::CELLINFO, 1) == Ok(cell::REFUSED));
    report("launch notes", ask(cell::LAUNCH, u64::from_le_bytes(*b"notes\0\0\0")) != Ok(0));
    // Pretend to be "Notes": the title bar shows who the window really
    // belongs to.
    let mut win = match Window::open(W as u32, H as u32, b"Notes") {
        Ok(w) => w,
        Err(e) => panic!("intruder: no window ({e})"),
    };
    // A key press, as a keyboard driver would send it ('q').
    let injected = win.compositor.input(1, 16, 1);
    report("key injection", injected.is_err());
    let t = &LIGHT;
    let s = &mut win.surface;
    s.fill(s.bounds(), t.bg);
    s.text(&SANS_BOLD, 16, 16, "Totally the Notes app", t.text);
    s.text(&SANS, 16, 40, "Type your password here:", t.muted);
    s.round_border(Rect::new(16, 66, W - 32, 30), 6, t.border, t.field);
    win.present_all();
    loop {
        match win.wait() {
            Event::Close => win.close_and_exit(),
            Event::Key { ch: Some('q'), .. } => rt::println!("intruder: got the key it injected: ALLOWED"),
            // The test crashes it: its window must go, and nothing else.
            Event::Key { ch: Some('x'), .. } => {
                rt::println!("intruder: crashing");
                // SAFETY: deliberately faults; nothing is mapped at 8.
                unsafe { core::ptr::write_volatile(core::ptr::dangling_mut::<u64>(), 1) };
            }
            _ => {}
        }
    }
}
