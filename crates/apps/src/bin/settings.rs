// SPDX-License-Identifier: MPL-2.0
//! Settings (stage D5, 0.2.0): the system's appearance, and what the
//! system is. Appearance (light or dark, text size) goes to the system's
//! settings in the settings service, which only an app declaring
//! `syssettings=yes` may change; apps read it when they start. Which
//! page was open last is this app's own setting, in its own store.

#![no_main]

use apps::egui::{self, RichText};
use apps::platform::{self, Appearance, Control};
use apps::prefs::{OWN, Prefs, SYSTEM, system};
use rt::cell::{MEMINFO, SUPERVISOR};
use rt::sys;

rt::manifest!(
    b"name=settings\ntitle=Settings\napp=yes\nsysinfo=yes\nsyssettings=yes\nuses=display,settings,access?\nheap=135\ngrow=709\narena=2048\nfpu=yes\nfonts=yes\nstart=demand\nnotify=yes\n"
);
apps::app_main!(main);

const W: u32 = 420;
const H: u32 = 320;
const _: () = assert!(platform::heap_pages(W, H) == 135 && platform::GROW_PAGES == 709);

/// Text sizes offered, in points.
const SIZES: [(&str, f32); 4] = [("Small", 12.0), ("Normal", 13.0), ("Large", 15.0), ("Larger", 17.0)];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Appearance,
    About,
}

struct Settings {
    prefs: Option<Prefs>,
    page: Page,
    look: Appearance,
    status: String,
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

    fn ui(&mut self, ui: &mut egui::Ui, _: &mut Control) {
        egui::Panel::top("pages").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                for (p, name) in [(Page::Appearance, "Appearance"), (Page::About, "About")] {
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
        _ => Page::Appearance,
    };
    let mut s = Settings { prefs, page, look, status: String::new() };
    platform::run(b"Settings", W, H, move |ui: &mut egui::Ui, ctl: &mut Control| s.ui(ui, ctl))
}
