// SPDX-License-Identifier: MPL-2.0
//! Notes: a text editor in a window (egui since 0.2.0). Started on
//! demand from the launcher; sleeps until the compositor has an event for
//! it, and exits when its window is closed.
//!
//! It has no access to the user's documents of its own: Open and Save
//! ask the documents service to show its picker, and get back a handle
//! to the one file the user chose there (stage D3).

#![no_main]

use apps::docs::Docs;
use apps::egui::{self, Key, Modifiers};
use apps::platform::{self, Control};
use interfaces::files;

rt::manifest!(
    b"name=notes\ntitle=Notes\napp=yes\nuses=display,files,access?,settings?,clipboard?,notify?\nheap=212\ngrow=2138\narena=4096\nfpu=yes\nfonts=yes\nstart=demand\nnotify=yes\n"
);
apps::app_main!(main);

const W: u32 = 560;
const H: u32 = 380;
const _: () = assert!(platform::heap_pages(W, H) == 212 && platform::GROW_PAGES == 2138);
/// The longest document Notes opens whole.
const MAX: usize = 256 * 1024;

struct Notes {
    docs: Option<Docs>,
    /// The file the user chose (handle and path), and whether there are
    /// changes since it was opened or saved.
    file: Option<(u64, String)>,
    dirty: bool,
    status: &'static str,
    text: String,
    focus: bool,
}

impl Notes {
    /// Remembers the file a pick answered with.
    fn chose(&mut self, f: (u64, String)) {
        // The same file picked again comes back with the same handle.
        if let (Some(d), Some((old, _))) = (self.docs.as_mut(), self.file.take())
            && old != f.0
        {
            d.close(old);
        }
        self.file = Some(f);
    }

    fn open(&mut self) -> &'static str {
        let Some(docs) = self.docs.as_mut() else { return "No documents service" };
        let f = match docs.pick(files::OPEN, "") {
            Ok(Some(f)) => f,
            Ok(None) => return "",
            Err(_) => return "Could not open",
        };
        let h = f.0;
        self.chose(f);
        let Some(docs) = self.docs.as_mut() else { return "" };
        let Ok((bytes, more)) = docs.read(h, MAX) else { return "Could not read the file" };
        // Keep only whole UTF-8 text.
        let len = core::str::from_utf8(&bytes).map_or_else(|e| e.valid_up_to(), str::len);
        self.text = String::from_utf8_lossy(&bytes[..len]).into_owned();
        self.dirty = false;
        rt::println!("notes: opened {} ({} bytes)", self.file.as_ref().map_or("?", |f| &f.1), len);
        if more { "Too long: showing the start" } else { "Opened" }
    }

    fn save(&mut self) -> &'static str {
        let Some(docs) = self.docs.as_mut() else { return "No documents service" };
        if self.file.is_none() {
            match docs.pick(files::SAVE, "note.txt") {
                Ok(Some(f)) => self.chose(f),
                Ok(None) => return "",
                Err(_) => return "Could not save",
            }
        }
        let (Some(docs), Some((h, path))) = (self.docs.as_mut(), self.file.as_ref()) else { return "" };
        if docs.write(*h, self.text.as_bytes()).is_err() {
            return "Could not save";
        }
        self.dirty = false;
        rt::println!("notes: saved {path} ({} bytes)", self.text.len());
        "Saved"
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctl: &mut Control) {
        if ctl.close_requested() {
            rt::println!("notes: closing");
            return;
        }
        if ui.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::O)) {
            self.status = self.open();
        }
        if ui.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::S)) {
            self.status = self.save();
        }
        let has_docs = self.docs.is_some();
        egui::Panel::top("bar").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui.button("Clear").clicked() {
                    self.text.clear();
                    self.dirty = true;
                }
                if ui.add_enabled(has_docs, egui::Button::new("Open")).clicked() {
                    self.status = self.open();
                }
                if ui.add_enabled(has_docs, egui::Button::new("Save")).clicked() {
                    self.status = self.save();
                }
            });
            ui.add_space(4.0);
        });
        egui::Panel::bottom("status").show(ui, |ui| {
            let lines = self.text.bytes().filter(|&b| b == b'\n').count() + 1;
            let mut s = format!(
                "{lines} {}, {} characters",
                if lines == 1 { "line" } else { "lines" },
                self.text.chars().count()
            );
            if let Some((_, path)) = &self.file {
                s += &format!("  \u{2022}  {path}{}", if self.dirty { " (edited)" } else { "" });
            }
            if !self.status.is_empty() {
                s += &format!("  \u{2022}  {}", self.status);
            }
            ui.weak(s);
        });
        egui::CentralPanel::default().show(ui, |ui| {
            let enter = ui.input(|i| i.key_pressed(Key::Enter));
            let out = egui::ScrollArea::vertical()
                .show(ui, |ui| {
                    egui::TextEdit::multiline(&mut self.text)
                        .desired_width(f32::INFINITY)
                        .desired_rows(16)
                        .frame(egui::Frame::NONE)
                        .show(ui)
                })
                .inner;
            if std::mem::take(&mut self.focus) {
                out.response.request_focus();
            }
            if out.response.changed() {
                self.dirty = true;
                if enter && let Some(c) = out.cursor_range {
                    // The line just finished, for whoever reads the log.
                    let at = self.text.char_indices().nth(c.primary.index.into()).map_or(self.text.len(), |(i, _)| i);
                    let done = self.text[..at].strip_suffix('\n').unwrap_or(&self.text[..at]);
                    let start = done.rfind('\n').map_or(0, |i| i + 1);
                    rt::println!("notes: line {:?}", &done[start..]);
                }
            }
        });
    }
}

fn main() -> ! {
    // Without the documents service Notes still edits; Open and Save
    // say so.
    let docs = match Docs::connect() {
        Ok(d) => Some(d),
        Err(e) => {
            rt::println!("notes: no documents service ({e})");
            None
        }
    };
    let mut n = Notes { docs, file: None, dirty: false, status: "", text: String::new(), focus: true };
    platform::run(b"Notes", W, H, move |ui: &mut egui::Ui, ctl: &mut Control| n.ui(ui, ctl))
}
