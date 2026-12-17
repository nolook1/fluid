// SPDX-License-Identifier: MPL-2.0
//! System monitor: RAM in use and cells running, from the supervisor. It
//! has no timer: it reads the numbers when it opens and when Refresh is
//! pressed, so an idle monitor costs nothing.

#![no_main]

use apps::egui::{self, RichText};
use apps::platform::{self, Control};
use rt::cell::{MEMINFO, SUPERVISOR};
use rt::sys;

rt::manifest!(b"name=monitor\ntitle=Monitor\napp=yes\nsysinfo=yes\nuses=display,access?,settings?,clipboard?,notify?\nheap=89\ngrow=2138\narena=4096\nfpu=yes\nfonts=yes\nstart=demand\nnotify=yes\n");
apps::app_main!(main);

const W: u32 = 360;
const H: u32 = 240;
const _: () = assert!(platform::heap_pages(W, H) == 89 && platform::GROW_PAGES == 2138);

fn info(what: u64) -> u64 {
    sys::call(SUPERVISOR, MEMINFO, [what, 0, 0, 0]).map(|m| m.words[0]).unwrap_or(0)
}

struct Reading {
    used: u64,
    total: u64,
    cells: u64,
}

fn read() -> Reading {
    let r = Reading { used: info(0), total: info(1), cells: info(2) };
    rt::println!(
        "monitor: RAM in use {} KiB of {} MiB ({} KiB handed out by init, the rest substrate and init itself), \
         {} cells running",
        r.used >> 10,
        r.total >> 20,
        info(3) >> 10,
        r.cells
    );
    r
}

fn main() -> ! {
    let mut r = read();
    platform::run(b"Monitor", W, H, move |ui: &mut egui::Ui, _: &mut Control| {
        egui::CentralPanel::default().show(ui, |ui| {
            ui.label(RichText::new("Memory").strong());
            ui.horizontal(|ui| {
                ui.heading(format!("{} MiB", r.used >> 20));
                ui.label(format!("of {} MiB in use", r.total >> 20));
            });
            ui.add(egui::ProgressBar::new(r.used as f32 / r.total.max(1) as f32));
            ui.add_space(8.0);
            ui.label(RichText::new("Cells running").strong());
            ui.horizontal(|ui| {
                ui.heading(r.cells.to_string());
                ui.label("each in its own boundary");
            });
            ui.with_layout(egui::Layout::bottom_up(egui::Align::Max), |ui| {
                if ui.button("Refresh").clicked() {
                    r = read();
                }
            });
        });
    })
}
