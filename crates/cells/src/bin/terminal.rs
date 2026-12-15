// SPDX-License-Identifier: MPL-2.0
//! Terminal (stage D4): a window running `ush`, the user shell.
//!
//! `ush` is not the system shell (`shell`, on the serial console, which
//! can reach every service). It runs inside this app and has exactly the
//! app's authority, which the manifest declares and Settings will show:
//! the user's documents (`documents=yes`, through the documents service)
//! and memory figures (`sysinfo=yes`). It cannot reach the disk, devices,
//! other cells or the network, and it cannot start anything.
//!
//! Commands: `help`, `ls`, `cd`, `pwd`, `cat`, `echo`, `mkdir`, `rm`,
//! `mv`, `mem`, `uptime`, `history`, `clear`, `exit`; `> file` and
//! `>> file` send a command's output to a document.

#![no_std]
#![no_main]

use cells::ui::{self, DARK, MONO, Rect, Text};
use cells::window::{Event, Window};
use interfaces::{FS_DATA, FS_MAX_DATA, FS_NAME, Files, FilesClient, files};
use rt::cell::{self, HEAP_FRAMES, MEMINFO, SUPERVISOR, heap};
use rt::idl::err;
use rt::sys;

rt::manifest!(
    b"name=terminal\napp=yes\ndocuments=yes\nsysinfo=yes\nuses=display,files\nheap=251\ngrow=707\nstart=demand\nnotify=yes\n"
);
rt::cell_main!(main);

const W: i32 = 640;
const H: i32 = 400;
/// Heap page 0, before the window's surface: the frame shared with the
/// documents service.
const FRAME_PAGE: u64 = 0;
// The window's surface starts at heap page 1 and grows from `heap=`.
const _: () = assert!(1 + cells::window::pages_for(W as u32, H as u32) == 251);
const _: () = assert!(1 + cells::window::MAX_PAGES == 707);

const PAD: i32 = 8;
/// Scrollback: lines kept, and the longest line stored (longer lines
/// wrap at the window's width, which is less).
const LINES: usize = 256;
const COLS: usize = 120;
const INPUT: usize = 200;
const HISTORY: usize = 16;
const PATH_MAX: usize = files::PATH_MAX;
/// The largest document `cat` shows or `>>` appends to.
const FILE_MAX: usize = 16 * 1024;
const BG: u32 = 0x0016_1a22;
const PROMPT: u32 = 0x007a_c3ff;
const ERROR: u32 = 0x00ff_8a80;

fn frame() -> &'static mut [u8; 4096] {
    // SAFETY: heap page FRAME_PAGE is this cell's own, mapped read-write
    // for its life; the documents service reads it only during a call.
    unsafe { &mut *(heap(FRAME_PAGE) as *mut [u8; 4096]) }
}

/// A path in the documents: no leading `/`; a folder ends in `/`.
#[derive(Clone, Copy)]
struct Path {
    b: [u8; PATH_MAX],
    n: usize,
}

impl Path {
    const ROOT: Path = Path { b: [0; PATH_MAX], n: 0 };
    fn bytes(&self) -> &[u8] {
        &self.b[..self.n]
    }
    fn as_str(&self) -> &str {
        core::str::from_utf8(self.bytes()).unwrap_or("?")
    }
    fn is_folder(&self) -> bool {
        self.n == 0 || self.bytes().ends_with(b"/")
    }
    /// The folder it is in.
    fn parent(&self) -> Path {
        let b = &self.bytes()[..self.n.saturating_sub(1)];
        let mut p = *self;
        p.n = b.iter().rposition(|&c| c == b'/').map_or(0, |i| i + 1);
        p
    }
    /// Its last component, without a folder's `/`.
    fn name(&self) -> &str {
        let p = self.parent();
        self.as_str()[p.n..].trim_end_matches('/')
    }
    fn send(&self) -> u64 {
        frame()[FS_NAME as usize..FS_NAME as usize + self.n].copy_from_slice(self.bytes());
        self.n as u64
    }
}

/// `arg` from folder `cwd`: `/` starts at the top, `..` goes up, `.`
/// stays. `folder` asks for a folder path (ending in `/`).
fn resolve(cwd: &Path, arg: &str, folder: bool) -> Option<Path> {
    let mut p = if arg.starts_with('/') { Path::ROOT } else { *cwd };
    for part in arg.split('/') {
        match part {
            "" | "." => {}
            ".." => p = p.parent(),
            name => {
                let end = p.n + name.len() + 1;
                if end > PATH_MAX {
                    return None;
                }
                p.b[p.n..p.n + name.len()].copy_from_slice(name.as_bytes());
                p.b[end - 1] = b'/';
                p.n = end;
            }
        }
    }
    if !folder {
        // A document name must end in a name, not `/`, `.` or `..`.
        let last = arg.rsplit('/').next().unwrap_or("");
        if p.n == 0 || matches!(last, "" | "." | "..") {
            return None;
        }
        p.n -= 1; // a file: no trailing `/`
    }
    Some(p)
}

/// Splits a command line into words (`"…"` keeps spaces) in `buf`.
/// `None` if there are more than 16.
fn words<'a>(line: &str, buf: &'a mut [u8; INPUT], out: &mut [&'a str; 16]) -> Option<usize> {
    let mut spans = [(0usize, 0usize); 16];
    let (mut n, mut at, mut quoted, mut open) = (0, 0, false, false);
    for c in line.bytes() {
        match c {
            b'"' => {
                quoted = !quoted;
                if !open {
                    if n == 16 {
                        return None;
                    }
                    open = true;
                    spans[n] = (at, at);
                }
            }
            b' ' | b'\t' if !quoted => {
                if open {
                    spans[n].1 = at;
                    n += 1;
                }
                open = false;
            }
            _ => {
                if !open {
                    if n == 16 {
                        return None;
                    }
                    open = true;
                    spans[n] = (at, at);
                }
                buf[at] = c;
                at += 1;
            }
        }
    }
    if open {
        spans[n].1 = at;
        n += 1;
    }
    let buf: &'a [u8] = buf;
    for (k, &(s, e)) in spans[..n].iter().enumerate() {
        out[k] = core::str::from_utf8(&buf[s..e]).unwrap_or("");
    }
    Some(n)
}

/// Where to cut `t` for one screen line: at most `cols` characters and
/// [`COLS`] bytes, on a character boundary (at least one character).
fn line_cut(t: &str, cols: usize) -> usize {
    let mut end = 0;
    for (k, (i, c)) in t.char_indices().enumerate() {
        if k == cols || i + c.len_utf8() > COLS {
            return end.max(if k == 0 { c.len_utf8() } else { 0 });
        }
        end = i + c.len_utf8();
    }
    end
}

struct Term {
    win: Window,
    docs: FilesClient,
    lines: [[u8; COLS]; LINES],
    lens: [u8; LINES],
    colors: [u32; LINES],
    /// Lines in use; the newest is at `(first + count - 1) % LINES`.
    first: usize,
    count: usize,
    /// Lines scrolled back from the newest.
    back: usize,
    input: Text<INPUT>,
    history: [([u8; INPUT], usize); HISTORY],
    nhistory: usize,
    recall: Option<usize>,
    cwd: Path,
    /// Output going to a document (`>`), and its length.
    capture: Option<usize>,
    /// The captured output did not fit: the document is left alone.
    overflow: bool,
    cap: [u8; FILE_MAX],
    file: [u8; FILE_MAX],
    focused: bool,
    exiting: bool,
}

impl Term {
    fn cols(&self) -> usize {
        (((self.win.surface.w as i32 - 2 * PAD).max(8) as u32 / MONO.width("M").max(1)) as usize).clamp(1, COLS)
    }
    fn rows(&self) -> usize {
        ((self.win.surface.h as i32 - 2 * PAD) / i32::from(MONO.line)).max(2) as usize
    }

    fn push(&mut self, line: &[u8], color: u32) {
        let at = if self.count < LINES {
            self.count += 1;
            (self.first + self.count - 1) % LINES
        } else {
            let at = self.first;
            self.first = (self.first + 1) % LINES;
            at
        };
        let n = line.len().min(COLS);
        self.lines[at][..n].copy_from_slice(&line[..n]);
        self.lens[at] = n as u8;
        self.colors[at] = color;
    }

    /// One line of output: to the screen (wrapped), or to the document
    /// being written.
    fn say_in(&mut self, text: &str, color: u32) {
        if self.capture.is_some() {
            self.capture_bytes(text.as_bytes());
            self.capture_bytes(b"\n");
            return;
        }
        rt::println!("terminal: {text}");
        self.show(text, color);
    }
    /// Adds `b` to the captured output, or marks it too large.
    fn capture_bytes(&mut self, b: &[u8]) {
        let Some(n) = self.capture else { return };
        if self.overflow || n + b.len() > FILE_MAX {
            self.overflow = true;
            return;
        }
        self.cap[n..n + b.len()].copy_from_slice(b);
        self.capture = Some(n + b.len());
    }
    /// Shows `text` on screen, wrapped at the window's width.
    fn show(&mut self, text: &str, color: u32) {
        let cols = self.cols();
        let mut rest = text;
        loop {
            let cut = line_cut(rest, cols);
            self.push(&rest.as_bytes()[..cut], color);
            rest = &rest[cut..];
            if rest.is_empty() {
                break;
            }
        }
    }
    fn say(&mut self, text: &str) {
        self.say_in(text, DARK.text);
    }
    fn fail(&mut self, text: &str) {
        let was = self.capture.take();
        self.say_in(text, ERROR);
        self.capture = was;
    }
    fn say_parts(&mut self, parts: &[&str]) {
        let mut b = [0u8; 256];
        let mut n = 0;
        for p in parts {
            let m = p.len().min(b.len() - n);
            b[n..n + m].copy_from_slice(&p.as_bytes()[..m]);
            n += m;
        }
        let mut n2 = n;
        while core::str::from_utf8(&b[..n2]).is_err() {
            n2 -= 1;
        }
        self.say(core::str::from_utf8(&b[..n2]).unwrap_or(""));
    }

    // The documents, through the documents service.

    /// Whether `p` exists, and its size.
    fn stat(&mut self, p: &Path) -> Option<u64> {
        if p.n == 0 {
            return Some(0);
        }
        let dir = p.parent();
        for i in 0.. {
            let r = self.docs.list(dir.send(), i).ok()?;
            let len = (r & 0xffff_ffff) as usize;
            if &frame()[FS_NAME as usize..FS_NAME as usize + len] == p.bytes() {
                return Some(r >> 32);
            }
        }
        None
    }

    /// Reads document `p` into `self.file`; returns its length.
    fn read(&mut self, p: &Path) -> Result<usize, &'static str> {
        let size = self.stat(p).ok_or("no such document")? as usize;
        let h = self.docs.open(p.send()).map_err(|_| "cannot open it")?;
        if size > FILE_MAX {
            let _ = self.docs.close(h);
            return Err("too large (16 KiB at most)");
        }
        let mut at = 0;
        while at < size {
            let n = match self.docs.read(h, at as u64) {
                Ok(n) if n > 0 => (n as usize).min(size - at),
                _ => break,
            };
            self.file[at..at + n].copy_from_slice(&frame()[FS_DATA as usize..FS_DATA as usize + n]);
            at += n;
        }
        let _ = self.docs.close(h);
        if at < size {
            return Err("could not read all of it");
        }
        Ok(at)
    }

    /// Replaces document `p` with `data`.
    fn write(&mut self, p: &Path, data_in_cap: usize) -> Result<(), &'static str> {
        if self.stat(&p.parent()).is_none() {
            return Err("no such folder");
        }
        let h = self.docs.open(p.send()).map_err(|_| "cannot open it")?;
        let r = (|| {
            self.docs.stage(h, data_in_cap as u64).map_err(|_| "cannot write it")?;
            for (i, chunk) in self.cap[..data_in_cap].chunks(FS_MAX_DATA as usize).enumerate() {
                frame()[FS_DATA as usize..FS_DATA as usize + chunk.len()].copy_from_slice(chunk);
                self.docs
                    .put(h, (i * FS_MAX_DATA as usize) as u64, chunk.len() as u64)
                    .map_err(|_| "cannot write it")?;
            }
            self.docs.commit(h).map_err(|_| "cannot write it").map(|_| ())
        })();
        let _ = self.docs.close(h);
        r
    }

    // ush.

    fn prompt(&self, buf: &mut [u8; 64]) -> usize {
        let cwd = self.cwd.bytes();
        let mut n = 0;
        buf[0] = b'/';
        n += 1;
        let m = cwd.len().min(48);
        buf[n..n + m].copy_from_slice(&cwd[..m]);
        n += m;
        buf[n..n + 2].copy_from_slice(b"$ ");
        n + 2
    }

    fn enter(&mut self) {
        let mut line = [0u8; INPUT];
        let n = self.input.len;
        line[..n].copy_from_slice(self.input.bytes());
        self.input.clear();
        self.back = 0;
        self.recall = None;
        let line = core::str::from_utf8(&line[..n]).unwrap_or("");
        // Echo the command after its prompt.
        let mut p = [0u8; 64];
        let pn = self.prompt(&mut p);
        let mut echo = [0u8; 64 + INPUT];
        echo[..pn].copy_from_slice(&p[..pn]);
        echo[pn..pn + n].copy_from_slice(line.as_bytes());
        self.push(&echo[..(pn + n).min(COLS)], PROMPT);
        rt::println!("terminal: $ {line}");
        if line.trim().is_empty() {
            return;
        }
        if self.nhistory == HISTORY {
            self.history.copy_within(1.., 0);
            self.nhistory -= 1;
        }
        let mut h = [0u8; INPUT];
        h[..n].copy_from_slice(line.as_bytes());
        self.history[self.nhistory] = (h, n);
        self.nhistory += 1;
        self.run(line);
    }

    fn run(&mut self, line: &str) {
        let mut buf = [0u8; INPUT];
        let mut w = [""; 16];
        let Some(mut n) = words(line, &mut buf, &mut w) else {
            return self.fail("ush: too many words (16 at most)");
        };
        // `> file` or `>> file` at the end.
        let mut to = None;
        if n >= 2 && (w[n - 2] == ">" || w[n - 2] == ">>") {
            match resolve(&self.cwd, w[n - 1], false) {
                Some(p) => to = Some((p, w[n - 2] == ">>")),
                None => return self.fail("ush: not a document name"),
            }
            n -= 2;
        }
        if n == 0 {
            return;
        }
        let mut start = 0;
        if let Some((p, true)) = to {
            // Appending: start from what is there.
            if self.stat(&p).is_some() {
                match self.read(&p) {
                    Ok(len) => {
                        self.cap[..len].copy_from_slice(&self.file[..len]);
                        start = len;
                    }
                    Err(e) => return self.fail_parts(&["ush: ", p.as_str(), ": ", e]),
                }
            }
        }
        if to.is_some() {
            self.capture = Some(start);
            self.overflow = false;
        }
        self.command(&w[..n]);
        if let (Some((p, _)), Some(len)) = (to, self.capture.take()) {
            if self.overflow {
                self.fail_parts(&["ush: ", p.as_str(), ": output too large (16 KiB at most); left as it was"]);
            } else if let Err(e) = self.write(&p, len) {
                self.fail_parts(&["ush: ", p.as_str(), ": ", e]);
            }
        }
    }

    fn fail_parts(&mut self, parts: &[&str]) {
        let was = self.capture.take();
        let mut b = [0u8; 160];
        let mut n = 0;
        for p in parts {
            let m = p.len().min(b.len() - n);
            b[n..n + m].copy_from_slice(&p.as_bytes()[..m]);
            n += m;
        }
        self.say_in(core::str::from_utf8(&b[..n]).unwrap_or("ush: error"), ERROR);
        self.capture = was;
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
                    "  cmd > doc        write output to doc  cmd >> doc    add it at the end",
                ] {
                    self.say(l);
                }
            }
            "echo" => {
                let mut b = [0u8; INPUT];
                let mut n = 0;
                for (k, a) in args.iter().enumerate() {
                    if k > 0 && n < INPUT {
                        b[n] = b' ';
                        n += 1;
                    }
                    let m = a.len().min(INPUT - n);
                    b[n..n + m].copy_from_slice(&a.as_bytes()[..m]);
                    n += m;
                }
                self.say(core::str::from_utf8(&b[..n]).unwrap_or(""));
            }
            "pwd" => {
                let cwd = self.cwd;
                self.say_parts(&["/", cwd.as_str()]);
            }
            "cd" => {
                let arg = args.first().copied().unwrap_or("/");
                match resolve(&self.cwd, arg, true) {
                    Some(p) if self.stat(&p).is_some() => self.cwd = p,
                    _ => self.fail_parts(&["ush: cd: no such folder: ", arg]),
                }
            }
            "ls" => {
                let arg = args.first().copied().unwrap_or(".");
                let Some(dir) = resolve(&self.cwd, arg, true).filter(|d| self.stat(d).is_some()) else {
                    return self.fail_parts(&["ush: ls: no such folder: ", arg]);
                };
                let mut shown = 0;
                for i in 0.. {
                    let Ok(r) = self.docs.list(dir.send(), i) else { break };
                    let len = ((r & 0xffff_ffff) as usize).min(PATH_MAX);
                    let mut p = Path::ROOT;
                    p.b[..len].copy_from_slice(&frame()[FS_NAME as usize..FS_NAME as usize + len]);
                    p.n = len;
                    let mut size = [0u8; 20];
                    let size = ui::fmt_u64(r >> 32, &mut size);
                    let mut name = [b' '; 32];
                    let nm = &p.as_str().as_bytes()[dir.n..];
                    name[..nm.len().min(32)].copy_from_slice(&nm[..nm.len().min(32)]);
                    let name = core::str::from_utf8(&name[..nm.len().clamp(24, 32)]).unwrap_or("?");
                    if p.is_folder() {
                        self.say_parts(&[name, "  folder"]);
                    } else {
                        self.say_parts(&[name, "  ", size, " bytes"]);
                    }
                    shown += 1;
                }
                if shown == 0 {
                    self.say("(empty)");
                }
            }
            "cat" => {
                for arg in args {
                    let Some(p) = resolve(&self.cwd, arg, false) else {
                        self.fail_parts(&["ush: cat: not a document: ", arg]);
                        continue;
                    };
                    match self.read(&p) {
                        Ok(len) if self.capture.is_some() => {
                            // Into a document: the bytes as they are.
                            let mut at = 0;
                            while at < len {
                                let mut chunk = [0u8; 512];
                                let m = (len - at).min(chunk.len());
                                chunk[..m].copy_from_slice(&self.file[at..at + m]);
                                self.capture_bytes(&chunk[..m]);
                                at += m;
                            }
                        }
                        Ok(len) => {
                            // On screen, line by line, wrapped; no empty
                            // line after a final newline.
                            let body = if self.file[..len].ends_with(b"\n") { len - 1 } else { len };
                            let mut at = 0;
                            while at <= body {
                                let end = self.file[at..body].iter().position(|&c| c == b'\n').map_or(body, |i| at + i);
                                // Wrapped at the window's width, a piece
                                // at a time, each copied out of
                                // `self.file` before it is shown.
                                let mut from = at;
                                loop {
                                    let t = core::str::from_utf8(&self.file[from..end]).unwrap_or("(not text)");
                                    let c = line_cut(t, self.cols());
                                    let mut piece = [0u8; COLS];
                                    piece[..c].copy_from_slice(&t.as_bytes()[..c]);
                                    let done = c == t.len() || t == "(not text)";
                                    let p = core::str::from_utf8(&piece[..c]).unwrap_or("?");
                                    rt::println!("terminal: {p}");
                                    self.push(&piece[..c], DARK.text);
                                    from += c;
                                    if done {
                                        break;
                                    }
                                }
                                at = end + 1;
                            }
                        }
                        Err(e) => self.fail_parts(&["ush: cat: ", arg, ": ", e]),
                    }
                }
            }
            "mkdir" => {
                for arg in args {
                    match resolve(&self.cwd, arg, true) {
                        Some(p) if self.stat(&p.parent()).is_some() => match self.docs.open(p.send()) {
                            Ok(h) => {
                                let _ = self.docs.close(h);
                            }
                            Err(_) => self.fail_parts(&["ush: mkdir: cannot make ", arg]),
                        },
                        _ => self.fail_parts(&["ush: mkdir: bad name: ", arg]),
                    }
                }
            }
            "rm" => {
                for arg in args {
                    let p = resolve(&self.cwd, arg, false)
                        .filter(|p| self.stat(p).is_some())
                        .or_else(|| resolve(&self.cwd, arg, true).filter(|p| p.n > 0 && self.stat(p).is_some()));
                    match p.map(|p| self.docs.remove(p.send())) {
                        Some(Ok(_)) => {}
                        Some(Err(err::EXISTS)) => self.fail_parts(&["ush: rm: folder not empty: ", arg]),
                        _ => self.fail_parts(&["ush: rm: no such document: ", arg]),
                    }
                }
            }
            "mv" => {
                let [from, to] = args else { return self.fail("ush: mv: needs a document and a new name") };
                let Some(src) = resolve(&self.cwd, from, false).filter(|p| self.stat(p).is_some()) else {
                    return self.fail_parts(&["ush: mv: no such document: ", from]);
                };
                // Into a folder, keeping the name, or to a new name.
                let dst = match resolve(&self.cwd, to, true) {
                    Some(d) if self.stat(&d).is_some() => {
                        let mut name = [0u8; PATH_MAX];
                        let nm = src.name().as_bytes();
                        name[..nm.len()].copy_from_slice(nm);
                        resolve(&d, core::str::from_utf8(&name[..nm.len()]).unwrap_or(""), false)
                    }
                    _ => resolve(&self.cwd, to, false),
                };
                let Some(dst) = dst.filter(|d| self.stat(&d.parent()).is_some()) else {
                    return self.fail_parts(&["ush: mv: bad destination: ", to]);
                };
                if dst.bytes() == src.bytes() {
                    return; // already there
                }
                let r = self.docs.open(src.send()).and_then(|h| {
                    let r = self.docs.rename(h, dst.send());
                    let _ = self.docs.close(h);
                    r
                });
                if r.is_err() {
                    self.fail_parts(&["ush: mv: cannot rename ", from]);
                }
            }
            "mem" => {
                let info = |what| sys::call(SUPERVISOR, MEMINFO, [what, 0, 0, 0]).map_or(cell::REFUSED, |m| m.words[0]);
                let (used, total, cells) = (info(0), info(1), info(2));
                if used == cell::REFUSED {
                    return self.fail("ush: mem: refused");
                }
                let (mut a, mut b, mut c) = ([0u8; 20], [0u8; 20], [0u8; 20]);
                let (a, b, c) =
                    (ui::fmt_u64(used >> 10, &mut a), ui::fmt_u64(total >> 10, &mut b), ui::fmt_u64(cells, &mut c));
                self.say_parts(&["memory: ", a, " KiB in use of ", b, " KiB; ", c, " cells running"]);
            }
            "uptime" => {
                let ms = sys::rdtsc() / sys::tsc_khz().max(1);
                let (mut a, mut b) = ([0u8; 20], [0u8; 20]);
                let (s, frac) = (ui::fmt_u64(ms / 1000, &mut a), ui::fmt_u64(ms % 1000 / 100, &mut b));
                self.say_parts(&["up ", s, ".", frac, " s"]);
            }
            "history" => {
                for k in 0..self.nhistory {
                    let (h, n) = self.history[k];
                    let mut num = [0u8; 20];
                    let num = ui::fmt_u64(k as u64 + 1, &mut num);
                    self.say_parts(&["  ", num, "  ", core::str::from_utf8(&h[..n]).unwrap_or("")]);
                }
            }
            "clear" => {
                self.count = 0;
                self.first = 0;
            }
            "exit" => {
                rt::println!("terminal: exit");
                // The window goes with the cell (`close_and_exit`), from
                // the event loop.
                self.exiting = true;
            }
            _ => self.fail_parts(&["ush: unknown command: ", cmd, " (try help)"]),
        }
    }

    fn key(&mut self, ch: Option<char>, code: u16, mods: u16) -> bool {
        let ctrl = mods & ui::key::CTRL != 0;
        match code {
            ui::key::ENTER => self.enter(),
            // Ctrl+L clears, Ctrl+C drops the line.
            38 if ctrl => {
                self.count = 0;
                self.first = 0;
            }
            46 if ctrl => {
                let mut p = [0u8; 64];
                let pn = self.prompt(&mut p);
                let mut b = [0u8; 64 + INPUT + 2];
                b[..pn].copy_from_slice(&p[..pn]);
                let n = self.input.len;
                b[pn..pn + n].copy_from_slice(self.input.bytes());
                b[pn + n..pn + n + 2].copy_from_slice(b"^C");
                self.push(&b[..(pn + n + 2).min(COLS)], PROMPT);
                self.input.clear();
            }
            ui::key::UP | ui::key::DOWN => {
                if self.nhistory == 0 {
                    return false;
                }
                let at = match (code, self.recall) {
                    (ui::key::UP, None) => Some(self.nhistory - 1),
                    (ui::key::UP, Some(k)) => Some(k.saturating_sub(1)),
                    (_, Some(k)) if k + 1 < self.nhistory => Some(k + 1),
                    _ => None,
                };
                self.recall = at;
                match at {
                    Some(k) => {
                        let (h, n) = self.history[k];
                        self.input.set(core::str::from_utf8(&h[..n]).unwrap_or(""));
                    }
                    None => self.input.clear(),
                }
            }
            ui::key::PAGE_UP => self.back = (self.back + self.rows() / 2).min(self.count.saturating_sub(1)),
            ui::key::PAGE_DOWN => self.back = self.back.saturating_sub(self.rows() / 2),
            _ if ctrl => return false,
            _ => {
                if !self.input.edit_key(ch, code) {
                    return false;
                }
                self.back = 0;
            }
        }
        true
    }

    fn draw(&mut self) {
        let (rows, cols) = (self.rows(), self.cols());
        let s = &mut self.win.surface;
        s.fill(s.bounds(), BG);
        let line_h = i32::from(MONO.line);
        // The newest lines, then the prompt, at the bottom when not
        // scrolled back.
        let shown = rows - 1;
        let end = self.count.saturating_sub(self.back);
        let start = end.saturating_sub(shown);
        let mut y = PAD;
        for k in start..end {
            let at = (self.first + k) % LINES;
            let text = core::str::from_utf8(&self.lines[at][..usize::from(self.lens[at])]).unwrap_or("?");
            s.text(&MONO, PAD, y, text, self.colors[at]);
            y += line_h;
        }
        if self.back == 0 {
            // The prompt takes at most a third of the line (the end of a
            // long folder name), so the command always has room.
            let cwd = core::str::from_utf8(self.cwd.bytes()).unwrap_or("");
            let room = (cols / 3).max(6);
            let (lead, tail) = if cwd.chars().count() + 1 > room {
                let skip = cwd.chars().count() + 3 - room;
                ("..", cwd.char_indices().nth(skip).map_or("", |(k, _)| &cwd[k..]))
            } else {
                ("/", cwd)
            };
            let x = s.text(&MONO, PAD, y, lead, PROMPT);
            let x = s.text(&MONO, x, y, tail, PROMPT);
            let x = s.text(&MONO, x, y, "$ ", PROMPT);
            let input = self.input.as_str();
            // A long command scrolls left so the caret stays in view.
            let right = s.w as i32 - PAD - 2;
            let caret = x + MONO.width(&input[..self.input.caret]) as i32;
            let shift = (caret - right).max(0);
            s.clip_to(Rect::new(x, y, right + 2 - x, line_h));
            s.text(&MONO, x - shift, y, input, DARK.text);
            if self.focused {
                s.fill(Rect::new(caret - shift, y + 1, 2, line_h - 2), PROMPT);
            }
            s.unclip();
        } else {
            let mut b = [0u8; 20];
            let n = ui::fmt_u64(self.back as u64, &mut b);
            let x = s.text(&MONO, PAD, y, "-- ", DARK.muted);
            let x = s.text(&MONO, x, y, n, DARK.muted);
            s.text(&MONO, x, y, " lines back (Page Down) --", DARK.muted);
        }
        self.win.present_all();
    }
}

fn main() -> ! {
    let win = match Window::open_resizable(W as u32, H as u32, b"Terminal") {
        Ok(w) => w,
        Err(e) => panic!("terminal: no window ({e})"),
    };
    let mut docs = FilesClient::new(cell::USES + 1);
    if let Err(e) = docs.attach(HEAP_FRAMES + FRAME_PAGE) {
        panic!("terminal: the documents service refused a frame ({e})");
    }
    // Big buffers: build the state in place, not on the stack.
    static mut TERM: core::mem::MaybeUninit<Term> = core::mem::MaybeUninit::uninit();
    // SAFETY: one thread, initialised once here before any use; every
    // field is plain data or set just below.
    let t: &mut Term = unsafe {
        let p = (&raw mut TERM).cast::<Term>();
        core::ptr::write_bytes(p, 0, 1);
        core::ptr::addr_of_mut!((*p).win).write(win);
        core::ptr::addr_of_mut!((*p).docs).write(docs);
        &mut *p
    };
    t.capture = None;
    t.recall = None;
    t.focused = true;
    t.say_in("ush, the user shell: your documents and nothing else. Type help.", DARK.muted);
    t.draw();
    rt::println!("terminal: window open");
    loop {
        let mut e = t.win.wait();
        let mut redraw = false;
        loop {
            match e {
                Event::Close => {
                    rt::println!("terminal: closing");
                    t.exiting = true;
                }
                Event::Key { ch, code, mods } => redraw |= t.key(ch, code, mods),
                Event::Wheel(d) => {
                    let to = (t.back as i32 - d * 3).clamp(0, t.count.saturating_sub(1) as i32) as usize;
                    redraw |= to != t.back;
                    t.back = to;
                }
                Event::Focus(f) => {
                    t.focused = f;
                    redraw = true;
                }
                Event::Resize { w, h } => {
                    t.win.set_size(w, h);
                    redraw = true;
                }
                _ => {}
            }
            if t.exiting {
                // SAFETY: the window is moved out once, and the cell exits
                // without returning, so `t.win` is never used again.
                let w = unsafe { core::ptr::read(&t.win) };
                w.close_and_exit();
            }
            match t.win.poll() {
                Some(n) => e = n,
                None => break,
            }
        }
        if redraw {
            t.draw();
        }
    }
}
