// SPDX-License-Identifier: MPL-2.0
//! Settings (stage D5, 0.2.0): the system's appearance, and what the
//! system is. Appearance (light or dark, text size) goes to the system's
//! settings in the settings service, which only an app declaring
//! `syssettings=yes` may change; apps read it when they start. Which
//! page was open last is this app's own setting, in its own store.
//!
//! Display and Desktop (0.3.0) are the system's too, but the compositor
//! takes them at once: after saving one, Settings asks it to `reload`
//! (which only a `syssettings=yes` app may). Display is the screen size:
//! the size of QEMU's window (the compositor follows it as the user
//! resizes it), or a fixed one. Desktop is the window manager: its
//! modifier key, what happens to a window that cannot take a tile, how
//! workspaces start, and every key binding.

#![no_main]

use apps::egui::{self, RichText};
use apps::platform::{self, Appearance, Control};
use apps::prefs::{OWN, Prefs, SYSTEM, system};
use interfaces::desktop::{self as dt, ACTIONS};
use interfaces::{Compositor, CompositorClient};
use rt::cell::{MEMINFO, SUPERVISOR};
use rt::sys;

rt::manifest!(
    b"name=settings\ntitle=Settings\napp=yes\nsysinfo=yes\nsyssettings=yes\nuses=display,settings,access?,clipboard?,notify?\nheap=136\ngrow=2138\narena=4096\nfpu=yes\nfonts=yes\nstart=demand\nnotify=yes\n"
);
apps::app_main!(main);

const W: u32 = 420;
const H: u32 = 320;
const _: () = assert!(platform::heap_pages(W, H) == 136 && platform::GROW_PAGES == 2138);

/// Text sizes offered, in points.
const SIZES: [(&str, f32); 4] = [("Small", 12.0), ("Normal", 13.0), ("Large", 15.0), ("Larger", 17.0)];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Appearance,
    Display,
    Desktop,
    About,
}

const PAGES: [(Page, &str); 4] =
    [(Page::Appearance, "Appearance"), (Page::Display, "Display"), (Page::Desktop, "Desktop"), (Page::About, "About")];

struct Settings {
    prefs: Option<Prefs>,
    page: Page,
    look: Appearance,
    status: String,
    /// `window` or `WxH`.
    display: String,
    modkey: String,
    nofit: String,
    mode: String,
    /// Each action's binding as typed, and whether it parses.
    binds: Vec<String>,
}

fn info(what: u64) -> u64 {
    sys::call(SUPERVISOR, MEMINFO, [what, 0, 0, 0]).map(|m| m.words[0]).unwrap_or(0)
}

impl Settings {
    fn save(&mut self, key: &str, value: &str) {
        let Some(p) = self.prefs.as_mut() else { return };
        self.status = match p.set(SYSTEM, key, value) {
            Ok(()) => "Saved. Apps opened from now on use it.".into(),
            Err(e) => format!("Could not save ({e:#x})"),
        };
    }

    /// Saves a desktop setting, and has the compositor take it now.
    fn apply(&mut self, key: &str, value: &str) {
        self.save(key, value);
        if self.status.starts_with("Saved") {
            let c = platform::uses_slot("display").map(CompositorClient::new);
            self.status = match c.map(|mut c| c.reload()) {
                Some(Ok(_)) => "Saved and applied.".into(),
                _ => "Saved. It applies when the desktop starts again.".into(),
            };
        }
    }

    fn get(&mut self, key: &str) -> Option<String> {
        self.prefs.as_mut()?.get(SYSTEM, key).filter(|v| !v.is_empty())
    }

    fn load_desktop(&mut self) {
        self.display = self.get(dt::DISPLAY).unwrap_or_else(|| dt::FOLLOW.into());
        self.modkey = self.get(dt::MOD).unwrap_or_else(|| "alt".into());
        self.nofit = self.get(dt::NOFIT).unwrap_or_else(|| "float".into());
        self.mode = self.get(dt::MODE).unwrap_or_else(|| "tiling".into());
        self.binds = ACTIONS
            .iter()
            .map(|(name, _, default, _)| self.get(&format!("{}{name}", dt::BIND)).unwrap_or_else(|| (*default).into()))
            .collect();
    }

    fn ui(&mut self, ui: &mut egui::Ui, _: &mut Control) {
        egui::Panel::top("pages").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                for (p, name) in PAGES {
                    if ui.selectable_label(self.page == p, name).clicked() && self.page != p {
                        self.page = p;
                        if let Some(pr) = self.prefs.as_mut() {
                            let _ = pr.set(OWN, "page", name);
                        }
                    }
                }
            });
            ui.add_space(4.0);
        });
        egui::Panel::bottom("status").show(ui, |ui| {
            ui.weak(if self.prefs.is_none() { "No settings service: changes are not kept" } else { &self.status });
        });
        egui::CentralPanel::default().show(ui, |ui| match self.page {
            Page::Appearance => self.appearance(ui),
            Page::Display => self.display(ui),
            Page::Desktop => {
                egui::ScrollArea::vertical().show(ui, |ui| self.desktop(ui));
            }
            Page::About => about(ui),
        });
    }

    fn appearance(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("Theme").strong());
        ui.horizontal(|ui| {
            for (dark, name) in [(false, "Light"), (true, "Dark")] {
                if ui.radio(self.look.dark == dark, name).clicked() && self.look.dark != dark {
                    self.look.dark = dark;
                    self.look.apply(ui.ctx());
                    self.save(system::THEME, if dark { "dark" } else { "light" });
                }
            }
        });
        ui.add_space(8.0);
        ui.label(RichText::new("Text size").strong());
        ui.horizontal(|ui| {
            for (name, pt) in SIZES {
                if ui.radio(self.look.text == pt, name).clicked() && self.look.text != pt {
                    self.look.text = pt;
                    self.look.apply(ui.ctx());
                    self.save(system::TEXT_SIZE, &pt.to_string());
                }
            }
        });
    }
}

impl Settings {
    fn display(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("Screen size").strong());
        let follow = self.display == dt::FOLLOW;
        if ui.radio(follow, "The size of the window it runs in").clicked() && !follow {
            self.display = dt::FOLLOW.into();
            self.apply(dt::DISPLAY, dt::FOLLOW);
        }
        ui.weak("Resize QEMU's window and the desktop follows.");
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if ui.radio(!follow, "Fixed:").clicked() && follow {
                let (w, h) = interfaces::display::MODES[1];
                self.display = format!("{w}x{h}");
                let v = self.display.clone();
                self.apply(dt::DISPLAY, &v);
            }
            let shown = if follow { "Choose".to_string() } else { self.display.replace('x', " \u{d7} ") };
            egui::ComboBox::from_id_salt("mode").selected_text(shown).show_ui(ui, |ui| {
                for (w, h) in interfaces::display::MODES {
                    let v = format!("{w}x{h}");
                    if ui.selectable_label(self.display == v, format!("{w} \u{d7} {h}")).clicked() && self.display != v
                    {
                        self.display = v.clone();
                        self.apply(dt::DISPLAY, &v);
                    }
                }
            });
        });
    }

    fn choice(&mut self, ui: &mut egui::Ui, key: &str, options: &[(&str, &str)], which: fn(&mut Self) -> &mut String) {
        ui.horizontal(|ui| {
            for (value, name) in options {
                if ui.radio(which(self) == value, *name).clicked() && which(self) != value {
                    *which(self) = (*value).into();
                    self.apply(key, value);
                }
            }
        });
    }

    fn desktop(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("Window manager key").strong());
        self.choice(ui, dt::MOD, &[("alt", "Alt"), ("super", "Super (Windows key)")], |s| &mut s.modkey);
        ui.add_space(6.0);
        ui.label(RichText::new("New workspaces").strong());
        self.choice(ui, dt::MODE, &[("tiling", "Tile windows"), ("floating", "Float windows")], |s| &mut s.mode);
        ui.add_space(6.0);
        ui.label(RichText::new("A window too big for its tile").strong());
        self.choice(ui, dt::NOFIT, &[("float", "Floats above"), ("refuse", "Does not open")], |s| &mut s.nofit);
        ui.add_space(6.0);
        ui.label(RichText::new("Keys").strong());
        ui.weak("\"mod\" is the key chosen above. Press Enter to save one.");
        egui::Grid::new("binds").num_columns(2).spacing([8.0, 2.0]).show(ui, |ui| {
            for k in 0..ACTIONS.len() {
                let (name, _, default, what) = ACTIONS[k];
                ui.label(what);
                let ok = dt::parse(self.binds[k].as_bytes()).is_some();
                let edit = egui::TextEdit::singleline(&mut self.binds[k]).desired_width(140.0);
                let edit = if ok { edit } else { edit.text_color(egui::Color32::from_rgb(0xc0, 0x30, 0x30)) };
                let r = ui.add(edit);
                if r.lost_focus() && ok {
                    let v = self.binds[k].trim().to_ascii_lowercase();
                    let v = if v == default { String::new() } else { v };
                    self.apply(&format!("{}{name}", dt::BIND), &v);
                    if v.is_empty() {
                        self.binds[k] = default.into();
                    }
                }
                ui.end_row();
            }
        });
    }
}

fn about(ui: &mut egui::Ui) {
    ui.label(RichText::new("fluid").heading());
    ui.label(format!("Version {}", env!("CARGO_PKG_VERSION")));
    ui.add_space(8.0);
    ui.label(format!("{} MiB of {} MiB in use, {} cells running", info(0) >> 20, info(1) >> 20, info(2)));
    ui.add_space(8.0);
    ui.label("Apps are built with egui and AccessKit, the system's first third-party code. They run only in app cells, with no authority beyond their window and the services their manifest names.");
}

fn main() -> ! {
    let mut prefs = Prefs::connect();
    let look = prefs.as_mut().map(Appearance::load).unwrap_or_default();
    let page = match prefs.as_mut().and_then(|p| p.get(OWN, "page")).as_deref() {
        Some("About") => Page::About,
        Some("Display") => Page::Display,
        Some("Desktop") => Page::Desktop,
        _ => Page::Appearance,
    };
    let mut s = Settings {
        prefs,
        page,
        look,
        status: String::new(),
        display: String::new(),
        modkey: String::new(),
        nofit: String::new(),
        mode: String::new(),
        binds: Vec::new(),
    };
    s.load_desktop();
    platform::run(b"Settings", W, H, move |ui: &mut egui::Ui, ctl: &mut Control| s.ui(ui, ctl))
}
