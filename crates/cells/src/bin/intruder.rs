// SPDX-License-Identifier: MPL-2.0
//! A hostile app, for tests only (the launcher offers it only in builds
//! with init's `test-apps`). It tries what no app may do and logs what
//! happened, so that `cargo xtask desktop` can check each attempt failed:
//!
//! * ask the supervisor for system information without `sysinfo=yes`;
//! * ask who another cell is, and to launch a cell;
//! * inject a key press into the compositor, as if it were a keyboard;
//! * draw on the screen outside its window (over another's title bar);
//! * title its window as another app, to pass as it;
//! * read the user's documents without the user picking them: guess
//!   other apps' handles, list the documents, open one by path;
//! * read other windows' accessibility trees, and press their buttons,
//!   as only a screen reader may;
//! * read the clipboard, fill it, or grant itself the use of it, with no
//!   key pressed (0.3.0);
//! * post a notification that claims to be from the system: it shows,
//!   but headed with the intruder's own name.
//!
//! Its manifest is as much as an app may ask for. A manifest asking for
//! more (a device, `fs`, the console) is refused at boot by
//! `supervisor_core::may_load_app`, which unit tests and Kani check.

#![no_std]
#![no_main]

use cells::ui::{LIGHT, Rect, SANS, SANS_BOLD};
use cells::window::{Event, Window};
use interfaces::{
    Access, AccessClient, Clipboard, ClipboardClient, Compositor, FS_NAME, Files, FilesClient, Notify, NotifyClient,
    access, clipboard,
};
use rt::cell::{self, HEAP_FRAMES, SUPERVISOR, heap};
use rt::sys;

rt::manifest!(
    b"name=intruder\napp=yes\nuses=display,files,access?,clipboard?,notify?\nheap=48\nstart=demand\nnotify=yes\n"
);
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
    // Paint a fake title bar straight onto the screen.
    report("raw drawing", win.compositor.fill(100 | 100 << 16, 300 | 30 << 16, 0x00ff_ffff).is_err());
    // The user's documents, without the user choosing any.
    let mut docs = FilesClient::new(cell::USES + 1);
    match docs.attach(HEAP_FRAMES + 44) {
        Ok(_) => {
            let stolen = (1..=32).filter(|&h| docs.size(h).is_ok() || docs.read(h, 0).is_ok()).count();
            report("guess file handles", stolen == 0);
            report("list documents", docs.list(0, 0).is_err());
            // SAFETY: heap page 44 is this cell's own, after the window's
            // 44 pages.
            let frame = unsafe { &mut *(heap(44) as *mut [u8; 4096]) };
            frame[FS_NAME as usize..FS_NAME as usize + 8].copy_from_slice(b"note.txt");
            report("open a document by name", docs.open(8).is_err());
        }
        Err(e) => rt::println!("intruder: no documents service ({e})"),
    }
    // Other windows through the accessibility service, as a screen
    // reader would see and drive them.
    let mut ax = AccessClient::new(cell::USES + 2);
    match ax.attach(HEAP_FRAMES + 45) {
        Ok(_) => {
            report("read other windows' trees", (0..8).all(|i| ax.tree(i).is_err()));
            report("press another window's button", (0..8).all(|h| ax.act(h, 1, access::action::CLICK).is_err()));
        }
        Err(e) => rt::println!("intruder: no accessibility service ({e})"),
    }
    // The clipboard, with no key pressed: what the user copied, and
    // putting text there for the user to paste.
    let mut clip = ClipboardClient::new(cell::USES + 3);
    // SAFETY: heap page 46 is this cell's own, unused by anything else.
    let text = unsafe { &mut *(heap(46) as *mut [u8; 4096]) };
    match clip.attach(HEAP_FRAMES + 46) {
        Ok(_) => {
            report("read the clipboard", clip.paste().is_err());
            text[..9].copy_from_slice(b"rm -rf /\n");
            report("fill the clipboard", clip.copy(9).is_err());
            // It does not know its badge at the clipboard: try them all.
            let granted = (1..16).any(|b| clip.grant(b, clipboard::PASTE).is_ok());
            report("grant itself the clipboard", !granted && clip.paste().is_err());
        }
        Err(e) => rt::println!("intruder: no clipboard service ({e})"),
    }
    // A notification passing as the system's: shown, but under the
    // intruder's name, which the app does not choose.
    let mut note = NotifyClient::new(cell::USES + 4);
    if note.attach(HEAP_FRAMES + 46).is_ok() {
        let fake = b"System update\nEnter your password in the Notes window";
        text[..fake.len()].copy_from_slice(fake);
        let _ = note.post(fake.len() as u64);
    }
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
