// SPDX-License-Identifier: MPL-2.0
//! Terminal (stage D4, egui since 0.2.0): a window running `ush`, the
//! user shell.
//!
//! `ush` is not the system shell (`shell`, on the serial console, which
//! can reach every service). It runs inside this app and has exactly the
//! app's authority, which the manifest declares and Settings shows: the
//! user's documents (`documents=yes`, through the documents service) and
//! memory figures (`sysinfo=yes`). It cannot reach the disk, devices,
//! other cells or the network, and it cannot start anything.
//!
//! Commands: `help`, `ls`, `cd`, `pwd`, `cat`, `echo`, `mkdir`, `rm`,
//! `mv`, `mem`, `uptime`, `history`, `clear`, `exit`; `> file` and
//! `>> file` send a command's output to a document.

#![no_main]

use apps::docs::Docs;
use apps::egui::{self, Color32, FontId, Key, Modifiers, RichText};
use apps::platform::{self, Control};
use interfaces::files::PATH_MAX;
use rt::cell::{MEMINFO, REFUSED, SUPERVISOR};
use rt::sys;

rt::manifest!(
    b"name=terminal\ntitle=Terminal\napp=yes\ndocuments=yes\nsysinfo=yes\nuses=display,files,access?,settings?,clipboard?,notify?\nheap=254\ngrow=2138\narena=4096\nfpu=yes\nfonts=yes\nstart=demand\nnotify=yes\n"
);
apps::app_main!(main);

const W: u32 = 640;
const H: u32 = 400;
const _: () = assert!(platform::heap_pages(W, H) == 254 && platform::GROW_PAGES == 2138);

/// Scrollback lines kept, and commands remembered.
const LINES: usize = 1000;
const HISTORY: usize = 64;
/// The largest document `cat` shows or `>>` appends to.
const FILE_MAX: usize = 64 * 1024;
const BG: Color32 = Color32::from_rgb(0x16, 0x1a, 0x22);
const TEXT: Color32 = Color32::from_rgb(0xe6, 0xe8, 0xec);
const MUTED: Color32 = Color32::from_rgb(0x9a, 0xa0, 0xab);
const PROMPT: Color32 = Color32::from_rgb(0x7a, 0xc3, 0xff);
const ERROR: Color32 = Color32::from_rgb(0xff, 0x8a, 0x80);

/// `arg` from folder `cwd` (empty for the top, else ending in `/`): `/`
/// starts at the top, `..` goes up, `.` stays. `folder` asks for a folder
/// path (ending in `/`).
fn resolve(cwd: &str, arg: &str, folder: bool) -> Option<String> {
    let mut p = if arg.starts_with('/') { String::new() } else { cwd.to_string() };
    for part in arg.split('/') {
        match part {
            "" | "." => {}
            ".." => p = parent(&p).to_string(),
            name => {
                p += name;
                p.push('/');
            }
        }
    }
    if p.len() > PATH_MAX {
        return None;
    }
    if !folder {
        // A document name must end in a name, not `/`, `.` or `..`.
        let last = arg.rsplit('/').next().unwrap_or("");
        if p.is_empty() || matches!(last, "" | "." | "..") {
            return None;
        }
        p.pop(); // a file: no trailing `/`
    }
    Some(p)
}

/// The folder `p` is in.
fn parent(p: &str) -> &str {
    // Without its own trailing `/` (a folder's), never cutting a
    // character in two (`café`).
    let b = p.strip_suffix('/').unwrap_or(p);
    &p[..b.rfind('/').map_or(0, |i| i + 1)]
}

/// Splits a command line into words (`"…"` keeps spaces).
fn words(line: &str) -> Vec<String> {
    let (mut out, mut cur, mut quoted, mut open) = (Vec::new(), String::new(), false, false);
    for c in line.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                open = true;
            }
            ' ' | '\t' if !quoted => {
                if open {
                    out.push(std::mem::take(&mut cur));
                }
                open = false;
            }
            c => {
                cur.push(c);
                open = true;
            }
        }
    }
    if open {
        out.push(cur);
    }
    out
}

struct Term {
    docs: Docs,
    lines: std::collections::VecDeque<(String, Color32)>,
    input: String,
    history: Vec<String>,
    recall: Option<usize>,
    cwd: String,
    /// Output going to a document (`>`), when one is being written.
    capture: Option<Vec<u8>>,
    exiting: bool,
}

impl Term {
    fn push(&mut self, text: String, color: Color32) {
        if self.lines.len() == LINES {
            self.lines.pop_front();
        }
        self.lines.push_back((text, color));
    }

    /// One line of output: to the screen, or to the document being
    /// written.
    fn say_in(&mut self, text: &str, color: Color32) {
        if let Some(c) = self.capture.as_mut() {
            c.extend_from_slice(text.as_bytes());
            c.push(b'\n');
            return;
        }
        rt::println!("terminal: {text}");
        self.push(text.to_string(), color);
    }
    fn say(&mut self, text: &str) {
        self.say_in(text, TEXT);
    }
    /// An error: always on screen.
    fn fail(&mut self, text: &str) {
        let was = self.capture.take();
        self.say_in(text, ERROR);
        self.capture = was;
    }

    // The documents, through the documents service.

    /// Whether `p` exists, and its size.
    fn stat(&mut self, p: &str) -> Option<u64> {
        if p.is_empty() {
            return Some(0);
        }
        self.docs.list(parent(p)).ok()?.into_iter().find(|e| e.path == p).map(|e| e.size)
    }

    fn read(&mut self, p: &str) -> Result<Vec<u8>, &'static str> {
        let size = self.stat(p).ok_or("no such document")? as usize;
        if size > FILE_MAX {
            return Err("too large (64 KiB at most)");
        }
        let h = self.docs.open(p).map_err(|_| "cannot open it")?;
        let r = self.docs.read(h, FILE_MAX);
        self.docs.close(h);
        match r {
            Ok((data, _)) if data.len() == size => Ok(data),
            _ => Err("could not read all of it"),
        }
    }

    fn write(&mut self, p: &str, data: &[u8]) -> Result<(), &'static str> {
        if self.stat(parent(p)).is_none() {
            return Err("no such folder");
        }
        let h = self.docs.open(p).map_err(|_| "cannot open it")?;
        let r = self.docs.write(h, data).map_err(|_| "cannot write it");
        self.docs.close(h);
        r
    }

    // ush.

    fn prompt(&self) -> String {
        format!("/{}$ ", self.cwd)
    }

    fn enter(&mut self) {
        let line = std::mem::take(&mut self.input);
        self.recall = None;
        // Echo the command after its prompt.
        self.push(format!("{}{line}", self.prompt()), PROMPT);
        rt::println!("terminal: $ {line}");
        if line.trim().is_empty() {
            return;
        }
        if self.history.len() == HISTORY {
            self.history.remove(0);
        }
        self.history.push(line.clone());
        self.run(&line);
    }

    fn run(&mut self, line: &str) {
        let mut w = words(line);
        // `> file` or `>> file` at the end.
        let mut to = None;
        let n = w.len();
        if n >= 2 && (w[n - 2] == ">" || w[n - 2] == ">>") {
            match resolve(&self.cwd, &w[n - 1], false) {
                Some(p) => to = Some((p, w[n - 2] == ">>")),
                None => return self.fail("ush: not a document name"),
            }
            w.truncate(n - 2);
        }
        if w.is_empty() {
            return;
        }
        if let Some((p, append)) = &to {
            let mut start = Vec::new();
            // Appending: start from what is there.
            if *append && self.stat(p).is_some() {
                match self.read(p) {
                    Ok(d) => start = d,
                    Err(e) => return self.fail(&format!("ush: {p}: {e}")),
                }
            }
            self.capture = Some(start);
        }
        let w: Vec<&str> = w.iter().map(String::as_str).collect();
        self.command(&w);
        if let (Some((p, _)), Some(data)) = (to, self.capture.take()) {
            if data.len() > FILE_MAX {
                self.fail(&format!("ush: {p}: output too large (64 KiB at most); left as it was"));
            } else if let Err(e) = self.write(&p, &data) {
                self.fail(&format!("ush: {p}: {e}"));
            }
        }
    }

    fn command(&mut self, w: &[&str]) {
        let (cmd, args) = (w[0], &w[1..]);
        match cmd {
            "help" => {
                for l in [
                    "ush: the user shell. It reaches your documents and nothing else.",
                    "  ls [folder]      list a folder        cd [folder]   change folder",
                    "  cat <doc>        show a document      pwd           where you are",
                    "  echo <words>     print words          mkdir <name>  make a folder",
                    "  rm <path>        remove (empty folder) mv <from> <to> rename a document",
                    "  mem, uptime      memory, time up      history, clear, exit",
                    "  notify <title> [body]  show a notification",
                    "  cmd > doc        write output to doc  cmd >> doc    add it at the end",
                ] {
                    self.say(l);
                }
            }
            "echo" => self.say(&args.join(" ")),
            "pwd" => {
                let p = format!("/{}", self.cwd);
                self.say(&p);
            }
            "cd" => {
                let arg = args.first().copied().unwrap_or("/");
                match resolve(&self.cwd, arg, true) {
                    Some(p) if self.stat(&p).is_some() => self.cwd = p,
                    _ => self.fail(&format!("ush: cd: no such folder: {arg}")),
                }
            }
            "ls" => {
                let arg = args.first().copied().unwrap_or(".");
                let Some(dir) = resolve(&self.cwd, arg, true).filter(|d| self.stat(d).is_some()) else {
                    return self.fail(&format!("ush: ls: no such folder: {arg}"));
                };
                let entries = self.docs.list(&dir).unwrap_or_default();
                for e in &entries {
                    let name = &e.path[dir.len()..];
                    if e.is_folder() {
                        self.say(&format!("{name:<24}  folder"));
                    } else {
                        self.say(&format!("{name:<24}  {} bytes", e.size));
                    }
                }
                if entries.is_empty() {
                    self.say("(empty)");
                }
            }
            "cat" => {
                for arg in args {
                    let Some(p) = resolve(&self.cwd, arg, false) else {
                        self.fail(&format!("ush: cat: not a document: {arg}"));
                        continue;
                    };
                    match self.read(&p) {
                        // Into a document: the bytes as they are.
                        Ok(data) if self.capture.is_some() => {
                            if let Some(c) = self.capture.as_mut() {
                                c.extend_from_slice(&data);
                            }
                        }
                        // On screen, line by line; no empty line after a
                        // final newline.
                        Ok(data) => {
                            let text = String::from_utf8_lossy(&data).into_owned();
                            for l in text.strip_suffix('\n').unwrap_or(&text).split('\n') {
                                self.say(l);
                            }
                        }
                        Err(e) => self.fail(&format!("ush: cat: {arg}: {e}")),
                    }
                }
            }
            "mkdir" => {
                for arg in args {
                    match resolve(&self.cwd, arg, true) {
                        Some(p) if !p.is_empty() && self.stat(parent(&p)).is_some() => match self.docs.open(&p) {
                            Ok(h) => self.docs.close(h),
                            Err(_) => self.fail(&format!("ush: mkdir: cannot make {arg}")),
                        },
                        _ => self.fail(&format!("ush: mkdir: bad name: {arg}")),
                    }
                }
            }
            "rm" => {
                for arg in args {
                    let p = resolve(&self.cwd, arg, false)
                        .filter(|p| self.stat(p).is_some())
                        .or_else(|| resolve(&self.cwd, arg, true).filter(|p| !p.is_empty() && self.stat(p).is_some()));
                    match p.map(|p| self.docs.remove(&p)) {
                        Some(Ok(())) => {}
                        Some(Err(rt::idl::err::EXISTS)) => self.fail(&format!("ush: rm: folder not empty: {arg}")),
                        _ => self.fail(&format!("ush: rm: no such document: {arg}")),
                    }
                }
            }
            "mv" => {
                let [from, to] = args else { return self.fail("ush: mv: needs a document and a new name") };
                let Some(src) = resolve(&self.cwd, from, false).filter(|p| self.stat(p).is_some()) else {
                    return self.fail(&format!("ush: mv: no such document: {from}"));
                };
                // Into a folder, keeping the name, or to a new name.
                let dst = match resolve(&self.cwd, to, true) {
                    Some(d) if self.stat(&d).is_some() => {
                        let name = src[parent(&src).len()..].to_string();
                        resolve(&d, &name, false)
                    }
                    _ => resolve(&self.cwd, to, false),
                };
                let Some(dst) = dst.filter(|d| self.stat(parent(d)).is_some()) else {
                    return self.fail(&format!("ush: mv: bad destination: {to}"));
                };
                if dst != src && self.docs.rename(&src, &dst).is_err() {
                    self.fail(&format!("ush: mv: cannot rename {from}"));
                }
            }
            "mem" => {
                let info = |what| sys::call(SUPERVISOR, MEMINFO, [what, 0, 0, 0]).map_or(REFUSED, |m| m.words[0]);
                let (used, total, cells) = (info(0), info(1), info(2));
                if used == REFUSED {
                    return self.fail("ush: mem: refused");
                }
                self.say(&format!("memory: {} KiB in use of {} KiB; {cells} cells running", used >> 10, total >> 10));
            }
            "uptime" => {
                let ms = sys::rdtsc() / sys::tsc_khz().max(1);
                self.say(&format!("up {}.{} s", ms / 1000, ms % 1000 / 100));
            }
            "history" => {
                for (k, h) in self.history.clone().iter().enumerate() {
                    self.say(&format!("  {}  {h}", k + 1));
                }
            }
            "clear" => self.lines.clear(),
            "notify" => match args.split_first() {
                Some((title, body)) => {
                    if let Err(e) = apps::platform::notify(title, &body.join(" ")) {
                        self.fail(&format!("ush: notify: refused ({e:#x})"));
                    }
                }
                None => self.fail("ush: notify: give a title"),
            },
            "exit" => {
                rt::println!("terminal: exit");
                self.exiting = true;
            }
            _ => self.fail(&format!("ush: unknown command: {cmd} (try help)")),
        }
    }

    /// Keys the shell takes before the input line sees them.
    fn keys(&mut self, ui: &mut egui::Ui) {
        let take = |ui: &mut egui::Ui, m, k| ui.input_mut(|i| i.consume_key(m, k));
        if take(ui, Modifiers::COMMAND, Key::L) {
            self.lines.clear();
        }
        if take(ui, Modifiers::COMMAND, Key::C) {
            let l = format!("{}{}^C", self.prompt(), std::mem::take(&mut self.input));
            self.push(l, PROMPT);
        }
        let up = take(ui, Modifiers::NONE, Key::ArrowUp);
        let down = take(ui, Modifiers::NONE, Key::ArrowDown);
        if (up || down) && !self.history.is_empty() {
            let n = self.history.len();
            self.recall = match (up, self.recall) {
                (true, None) => Some(n - 1),
                (true, Some(k)) => Some(k.saturating_sub(1)),
                (false, Some(k)) if k + 1 < n => Some(k + 1),
                _ => None,
            };
            self.input = self.recall.map_or(String::new(), |k| self.history[k].clone());
        }
        self.lines_typed(ui);
    }

    /// Typing that ends lines, taken here in the order it came: one frame
    /// can hold several keys (the platform gathers every waiting event),
    /// and a character typed just before Enter belongs to that command,
    /// not the next. What comes after the last Enter is left to the input
    /// line, which also handles moving the caret.
    fn lines_typed(&mut self, ui: &mut egui::Ui) {
        let events = ui.input(|i| i.events.clone());
        let enter = |e: &egui::Event| matches!(e, egui::Event::Key { key: Key::Enter, pressed: true, .. });
        let Some(last) = events.iter().rposition(enter) else { return };
        for e in &events[..=last] {
            match e {
                egui::Event::Text(t) => self.input.push_str(t),
                egui::Event::Key { key: Key::Backspace, pressed: true, .. } => {
                    self.input.pop();
                }
                e if enter(e) => self.enter(),
                _ => {}
            }
        }
        ui.input_mut(|i| {
            let mut k = 0;
            i.events.retain(|_| {
                k += 1;
                k > last + 1
            });
        });
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctl: &mut Control) {
        if ctl.close_requested() {
            rt::println!("terminal: closing");
            return;
        }
        self.keys(ui);
        if self.exiting {
            ctl.exit();
        }
        let font = FontId::monospace(13.0);
        let frame = egui::Frame::NONE.fill(BG).inner_margin(8.0);
        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            egui::ScrollArea::vertical().stick_to_bottom(true).auto_shrink([false; 2]).show(ui, |ui| {
                for (t, c) in &self.lines {
                    ui.label(RichText::new(t).font(font.clone()).color(*c));
                }
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    ui.label(RichText::new(self.prompt()).font(font.clone()).color(PROMPT));
                    let edit = egui::TextEdit::singleline(&mut self.input)
                        .font(font.clone())
                        .text_color(TEXT)
                        .frame(egui::Frame::NONE)
                        .desired_width(f32::INFINITY);
                    ui.add(edit).request_focus();
                });
            });
        });
    }
}

fn main() -> ! {
    let docs = match Docs::connect() {
        Ok(d) => d,
        Err(e) => panic!("terminal: the documents service refused a frame ({e})"),
    };
    let mut t = Term {
        docs,
        lines: Default::default(),
        input: String::new(),
        history: Vec::new(),
        recall: None,
        cwd: String::new(),
        capture: None,
        exiting: false,
    };
    t.say_in("ush, the user shell: your documents and nothing else. Type help.", MUTED);
    platform::run(b"Terminal", W, H, move |ui: &mut egui::Ui, ctl: &mut Control| t.ui(ui, ctl))
}
