// SPDX-License-Identifier: MPL-2.0
//! Files (stage D3, egui since 0.2.0): browse and manage the user's
//! documents: folders, new folder, rename, delete.
//!
//! Managing all documents is authority no other app has: the manifest
//! declares it (`documents=yes`), the supervisor tells the documents
//! service so, and Settings shows it. It still reaches nothing outside
//! the documents: not the rest of the disk, not devices.

#![no_main]

use apps::docs::{Docs, Entry};
use apps::egui::{self, Key, Modifiers, RichText};
use apps::platform::{self, Control};
use interfaces::files::PATH_MAX;

rt::manifest!(
    b"name=files\ntitle=Files\napp=yes\ndocuments=yes\nuses=display,files,access?,settings?,clipboard?,notify?\nheap=251\ngrow=2138\narena=4096\nfpu=yes\nfonts=yes\nstart=demand\nnotify=yes\n"
);
apps::app_main!(main);

const W: u32 = 600;
const H: u32 = 420;
const _: () = assert!(platform::heap_pages(W, H) == 251 && platform::GROW_PAGES == 2138);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Prompt {
    None,
    NewFolder,
    Rename,
}

struct Files {
    docs: Docs,
    /// The folder shown: empty for the top, else ending in `/`.
    dir: String,
    items: Vec<Entry>,
    selected: Option<usize>,
    prompt: Prompt,
    name: String,
    status: &'static str,
}

impl Files {
    fn reload(&mut self) {
        self.items = self.docs.list(&self.dir).unwrap_or_default();
        self.selected = self.selected.filter(|&s| s < self.items.len());
    }

    fn enter(&mut self, dir: String) {
        self.dir = dir;
        self.selected = None;
        self.reload();
    }

    fn up(&mut self) {
        let p = self.dir.trim_end_matches('/');
        let cut = p.rfind('/').map_or(0, |i| i + 1);
        let up = self.dir[..cut].to_string();
        self.enter(up);
    }

    /// The path of `name` in the current folder, with `suffix`.
    fn child(&self, name: &str, suffix: &str) -> Option<String> {
        let p = format!("{}{name}{suffix}", self.dir);
        (!name.is_empty() && !name.contains('/') && p.len() <= PATH_MAX).then_some(p)
    }

    fn confirm(&mut self) {
        let name = self.name.trim().to_string();
        self.status = match self.prompt {
            Prompt::NewFolder => match self.child(&name, "/") {
                Some(p) => match self.docs.open(&p) {
                    Ok(h) => {
                        self.docs.close(h);
                        rt::println!("files: made folder {p}");
                        "Folder made"
                    }
                    Err(_) => "Could not make the folder",
                },
                None => "Not a valid name",
            },
            Prompt::Rename => match (self.selected.and_then(|i| self.items.get(i)).cloned(), self.child(&name, "")) {
                (Some(from), Some(to)) if !from.is_folder() => match self.docs.rename(&from.path, &to) {
                    Ok(()) => {
                        rt::println!("files: renamed {} to {to}", from.path);
                        "Renamed"
                    }
                    Err(_) => "Could not rename it",
                },
                _ => "Only files can be renamed, to a valid name",
            },
            Prompt::None => "",
        };
        self.prompt = Prompt::None;
        self.reload();
    }

    fn delete(&mut self) {
        let Some(it) = self.selected.and_then(|i| self.items.get(i)).cloned() else { return };
        self.status = match self.docs.remove(&it.path) {
            Ok(()) => {
                rt::println!("files: deleted {}", it.path);
                "Deleted"
            }
            Err(rt::idl::err::EXISTS) => "Empty the folder first",
            Err(_) => "Could not delete it",
        };
        self.reload();
    }

    fn ui(&mut self, ui: &mut egui::Ui) {
        let sel = self.selected.is_some();
        egui::Panel::top("bar").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui.add_enabled(!self.dir.is_empty(), egui::Button::new("Up")).clicked() {
                    self.up();
                }
                if ui.button("New folder").clicked() {
                    self.prompt = Prompt::NewFolder;
                    self.name.clear();
                }
                if ui.add_enabled(sel, egui::Button::new("Rename")).clicked() {
                    self.prompt = Prompt::Rename;
                    self.name =
                        self.selected.and_then(|i| self.items.get(i)).map_or(String::new(), |e| e.name().into());
                }
                if ui.add_enabled(sel, egui::Button::new("Delete")).clicked() {
                    self.delete();
                }
            });
            ui.add_space(4.0);
        });
        egui::Panel::bottom("prompt").show(ui, |ui| {
            ui.add_space(4.0);
            if self.prompt == Prompt::None {
                ui.weak(format!("{} items  {}", self.items.len(), self.status));
            } else {
                let enter = ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter));
                ui.horizontal(|ui| {
                    ui.label(if self.prompt == Prompt::NewFolder { "Folder name:" } else { "New name:" });
                    let r =
                        ui.add(egui::TextEdit::singleline(&mut self.name).desired_width(ui.available_width() - 140.0));
                    r.request_focus();
                    if ui.button("OK").clicked() || enter {
                        self.confirm();
                    }
                    if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                        self.prompt = Prompt::None;
                    }
                });
            }
            ui.add_space(4.0);
        });
        egui::CentralPanel::default().show(ui, |ui| {
            ui.label(RichText::new(format!("Documents/{}", self.dir)).strong());
            ui.separator();
            let mut open = None;
            egui::ScrollArea::vertical().show(ui, |ui| {
                for (i, e) in self.items.iter().enumerate() {
                    let icon = if e.is_folder() { "\u{25b8} " } else { "  " };
                    let size = if e.is_folder() { "folder".to_string() } else { format!("{} bytes", e.size) };
                    ui.horizontal(|ui| {
                        let r = ui.selectable_label(self.selected == Some(i), format!("{icon}{}", e.name()));
                        if r.clicked() {
                            self.selected = Some(i);
                        }
                        if r.double_clicked() && e.is_folder() {
                            open = Some(e.path.clone());
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| ui.weak(size));
                    });
                }
                if self.items.is_empty() {
                    ui.weak("This folder is empty.");
                }
            });
            if let Some(dir) = open {
                self.enter(dir);
            }
        });
    }
}

fn main() -> ! {
    let docs = match Docs::connect() {
        Ok(d) => d,
        Err(e) => panic!("files: the documents service refused a frame ({e})"),
    };
    let mut app = Files {
        docs,
        dir: String::new(),
        items: Vec::new(),
        selected: None,
        prompt: Prompt::None,
        name: String::new(),
        status: "",
    };
    app.reload();
    rt::println!("files: window open, {} items", app.items.len());
    platform::run(b"Files", W, H, move |ui: &mut egui::Ui, _: &mut Control| app.ui(ui))
}
