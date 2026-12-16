// SPDX-License-Identifier: MPL-2.0
//! A scripted screen reader, for tests only (the supervisor starts it in
//! builds with init's `test-apps`; `cargo xtask access`).
//!
//! It is an assistive cell (`assistive=yes`): it reads the trees every
//! cell shows the accessibility service and asks for actions on them,
//! without the pointer or the keyboard. It sleeps until a tree changes.
//! When Notes shows text with "reader test" in it, it saves that text
//! through the file picker and opens it again, the way a blind user
//! would with a screen reader: press Notes' Save, read the picker, type
//! a name into its field, press its Save; clear the note; press Open,
//! choose the file in the picker's list, press its Open; and check that
//! the text is back. It logs what it reads and does.

#![no_std]
#![no_main]

use cells::Shared;
use interfaces::access::{self, Node, action, flag, role};
use interfaces::{Access, AccessClient};
use rt::cell::{self, HEAP_FRAMES, IRQ_NOTE, heap};
use rt::sys;

rt::manifest!(b"name=reader\nuses=access\nheap=1\nassistive=yes\nnotify=yes\n");
rt::cell_main!(main);

const FILE: &str = "reader.txt";
const MARK: &str = "reader test";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// Waiting for Notes to show the marked text.
    Watch,
    /// Pressed Notes' Save; waiting for the picker.
    SavePicker,
    /// Typed the name; waiting to see it in the field.
    Named,
    /// Pressed the picker's Save; waiting for Notes to say Saved.
    Saving,
    /// Pressed Clear; waiting for an empty note.
    Cleared,
    /// Pressed Open; waiting for the picker and its list.
    OpenPicker,
    /// Chose the file; waiting to see it selected.
    Chosen,
    /// Pressed the picker's Open; waiting for the text to come back.
    Opening,
    Done,
}

/// A tree shown by one cell.
struct Tree {
    name: [u8; 16],
    handle: u64,
    buf: [u8; access::TREE_MAX],
    len: usize,
}

impl Tree {
    fn name(&self) -> &str {
        core::str::from_utf8(&self.name).unwrap_or("?").trim_end_matches('\0')
    }
    fn nodes(&self) -> access::Nodes<'_> {
        access::nodes(&self.buf[..self.len])
    }
    fn find(&self, f: impl Fn(&Node) -> bool) -> Option<Node<'_>> {
        self.nodes().find(|n| f(n))
    }
    fn button(&self, label: &str) -> Option<Node<'_>> {
        self.find(|n| n.role == role::BUTTON && n.label == label && n.flags & flag::DISABLED == 0)
    }
    fn text_field(&self) -> Option<Node<'_>> {
        self.find(|n| n.role == role::TEXT_INPUT)
    }
    fn says(&self, text: &str) -> bool {
        self.nodes().any(|n| n.role == role::LABEL && (n.label.contains(text) || n.value.contains(text)))
    }
    fn title(&self) -> &str {
        self.nodes().next().map_or("", |n| n.label)
    }
}

struct Reader {
    access: AccessClient,
    frame: Shared,
    step: Step,
}

impl Reader {
    /// The tree of the cell called `name` (an app, or a system cell), if
    /// it shows one.
    fn tree(&mut self, name: &str, system: bool, out: &mut Tree) -> bool {
        let mut i = 0;
        while let Ok(r) = self.access.tree(i) {
            i += 1;
            let f = self.frame.bytes();
            let len = (r & 0xffff) as usize;
            let mut n = [0u8; 16];
            n.copy_from_slice(&f[access::NAME..access::NAME + 16]);
            let sys = r >> 24 & 1 == 1;
            if core::str::from_utf8(&n).unwrap_or("").trim_end_matches('\0') == name && sys == system {
                out.name = n;
                out.handle = r >> 16 & 0xff;
                out.len = len.min(access::TREE_MAX);
                out.buf[..out.len].copy_from_slice(&f[..out.len]);
                return true;
            }
        }
        false
    }

    fn act(&mut self, t: &Tree, n: &Node, kind: u64, value: &str) {
        access::put_action(self.frame.bytes(), n.id, value);
        let what = match kind {
            action::CLICK => "press",
            action::SET_VALUE => "type into",
            _ => "focus",
        };
        match self.access.act(t.handle, n.id, kind) {
            Ok(_) => rt::println!("reader: {what} {} {:?} in {}", n.role_name(), n.label, t.name()),
            Err(e) => rt::println!("reader: could not {what} {:?} in {} ({e:#x})", n.label, t.name()),
        }
    }

    /// Reads a tree aloud (to the log), indented by depth.
    fn speak(t: &Tree) {
        rt::println!("reader: {} shows {:?}", t.name(), t.title());
        for n in t.nodes().skip(1) {
            let pad = "                "; // 16
            let d = (usize::from(n.depth) * 2).min(pad.len());
            let sel = if n.flags & flag::SELECTED != 0 { ", selected" } else { "" };
            if n.value.is_empty() {
                rt::println!("reader: {}{} {:?}{sel}", &pad[..d], n.role_name(), n.label);
            } else {
                rt::println!("reader: {}{} {:?}: {:?}{sel}", &pad[..d], n.role_name(), n.label, n.value);
            }
        }
    }

    /// One look at the screen: moves the script on if what it waits for
    /// is there.
    fn look(&mut self, notes: &mut Tree, picker: &mut Tree) {
        let has_notes = self.tree("notes", false, notes);
        let has_picker = self.tree("documents", true, picker);
        let text = |t: &Tree| t.text_field().map_or("", |n| n.value).len();
        match self.step {
            Step::Watch if has_notes => {
                let Some(field) = notes.text_field() else { return };
                if !field.value.contains(MARK) {
                    return;
                }
                rt::println!("reader: Notes says {:?}", field.value);
                if let Some(b) = notes.button("Save") {
                    self.act(notes, &b, action::CLICK, "");
                    self.step = Step::SavePicker;
                }
            }
            Step::SavePicker if has_picker && picker.title().starts_with("Save") => {
                Self::speak(picker);
                if let Some(f) = picker.text_field() {
                    self.act(picker, &f, action::SET_VALUE, FILE);
                    self.step = Step::Named;
                }
            }
            Step::Named if has_picker && picker.text_field().is_some_and(|f| f.value == FILE) => {
                if let Some(b) = picker.button("Save") {
                    self.act(picker, &b, action::CLICK, "");
                    self.step = Step::Saving;
                }
            }
            Step::Saving if has_notes && !has_picker && notes.says("Saved") => {
                rt::println!("reader: Notes says it saved {FILE}");
                if let Some(b) = notes.button("Clear") {
                    self.act(notes, &b, action::CLICK, "");
                    self.step = Step::Cleared;
                }
            }
            Step::Cleared if has_notes && text(notes) == 0 => {
                if let Some(b) = notes.button("Open") {
                    self.act(notes, &b, action::CLICK, "");
                    self.step = Step::OpenPicker;
                }
            }
            Step::OpenPicker if has_picker && picker.title().starts_with("Open") => {
                Self::speak(picker);
                if let Some(item) = picker.find(|n| n.role == role::LIST_ITEM && n.label == FILE) {
                    self.act(picker, &item, action::CLICK, "");
                    self.step = Step::Chosen;
                }
            }
            Step::Chosen
                if has_picker
                    && picker
                        .find(|n| n.role == role::LIST_ITEM && n.label == FILE && n.flags & flag::SELECTED != 0)
                        .is_some() =>
            {
                if let Some(b) = picker.button("Open") {
                    self.act(picker, &b, action::CLICK, "");
                    self.step = Step::Opening;
                }
            }
            Step::Opening if has_notes && !has_picker && notes.says("Opened") => {
                let back = notes.text_field().is_some_and(|f| f.value.contains(MARK));
                rt::println!(
                    "reader: {}",
                    if back { "done: Notes shows the saved text again" } else { "FAILED: the text did not come back" }
                );
                self.step = Step::Done;
            }
            _ => {}
        }
    }
}

fn main() -> ! {
    let mut access = AccessClient::new(cell::USES);
    // The notification first, the frame last (see the access service).
    if let Err(e) = access.attach(IRQ_NOTE).and_then(|_| access.attach(HEAP_FRAMES)) {
        rt::println!("reader: no accessibility service ({e:#x})");
        loop {
            let _ = sys::wait(IRQ_NOTE);
        }
    }
    rt::println!("reader: listening");
    let mut r = Reader { access, frame: Shared(heap(0)), step: Step::Watch };
    let empty = || Tree { name: [0; 16], handle: 0, buf: [0; access::TREE_MAX], len: 0 };
    let (mut notes, mut picker) = (empty(), empty());
    loop {
        if r.step != Step::Done {
            r.look(&mut notes, &mut picker);
        }
        let _ = sys::wait(IRQ_NOTE);
    }
}
