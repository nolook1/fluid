// SPDX-License-Identifier: MPL-2.0
//! Shell cell: a line-oriented command interpreter on `Console` and `Fs`.

#![no_std]
#![no_main]

use cells::Shared;
use interfaces::{Console, ConsoleClient, FS_DATA, FS_MAX_DATA, FS_NAME, Fs, FsClient};
use rt::cell::{HEAP_FRAMES, USES, heap};
use rt::idl::err;

rt::manifest!(b"name=shell\nuses=console,fs\nheap=2\n");
rt::cell_main!(main);

struct Shell {
    con: ConsoleClient,
    con_buf: Shared,
    fs: FsClient,
    fs_buf: Shared,
}

impl Shell {
    fn out(&mut self, s: &[u8]) {
        for chunk in s.chunks(4096) {
            self.con_buf.bytes()[..chunk.len()].copy_from_slice(chunk);
            let _ = self.con.write(chunk.len() as u64);
        }
    }

    fn outs(&mut self, parts: &[&[u8]]) {
        for p in parts {
            self.out(p);
        }
    }

    fn number(&mut self, mut n: u64) {
        let mut digits = [0u8; 20];
        let mut i = digits.len();
        loop {
            i -= 1;
            digits[i] = b'0' + (n % 10) as u8;
            n /= 10;
            if n == 0 {
                break;
            }
        }
        self.out(&digits[i..]);
    }

    fn error(&mut self, what: &[u8], code: u64) {
        let reason: &[u8] = match code {
            err::NOT_FOUND => b"not found",
            err::NO_SPACE => b"no space",
            err::INVALID => b"invalid name or size",
            err::IO => b"I/O error",
            _ => b"failed",
        };
        self.outs(&[what, b": ", reason, b"\n"]);
    }

    /// Puts a file name in the fs frame; returns its length.
    fn name(&mut self, name: &[u8]) -> u64 {
        let n = name.len().min(64);
        self.fs_buf.bytes()[FS_NAME as usize..FS_NAME as usize + n].copy_from_slice(&name[..n]);
        n as u64
    }

    fn run(&mut self, line: &[u8]) -> bool {
        let line = trim(line);
        let (cmd, rest) = split(line);
        match cmd {
            b"" => {}
            b"help" => self.out(b"commands: help, ls, cat NAME, write NAME TEXT, rm NAME, echo TEXT, halt\n"),
            b"echo" => self.outs(&[rest, b"\n"]),
            b"ls" => {
                let mut i = 0;
                while let Ok(v) = self.fs.list(i) {
                    let mut name = [0u8; 64];
                    let n = (v & 0xffff_ffff).min(64) as usize;
                    name[..n].copy_from_slice(&self.fs_buf.bytes()[..n]);
                    self.outs(&[&name[..n], b"  "]);
                    self.number(v >> 32);
                    self.out(b" bytes\n");
                    i += 1;
                }
                if i == 0 {
                    self.out(b"(no files)\n");
                }
            }
            b"cat" => {
                let n = self.name(rest);
                match self.fs.read(n) {
                    Ok(size) => {
                        let mut data = [0u8; 4096];
                        let size = size.min(FS_MAX_DATA) as usize;
                        data[..size].copy_from_slice(&self.fs_buf.bytes()[FS_DATA as usize..][..size]);
                        self.out(&data[..size]);
                        if size > 0 && data[size - 1] != b'\n' {
                            self.out(b"\n");
                        }
                    }
                    Err(e) => self.error(rest, e),
                }
            }
            b"write" => {
                let (name, text) = split(rest);
                let n = self.name(name);
                let len = (text.len() as u64).min(FS_MAX_DATA);
                self.fs_buf.bytes()[FS_DATA as usize..][..len as usize].copy_from_slice(&text[..len as usize]);
                match self.fs.write(n, len) {
                    Ok(_) => {
                        self.out(b"wrote ");
                        self.number(len);
                        self.outs(&[b" bytes to ", name, b"\n"]);
                    }
                    Err(e) => self.error(name, e),
                }
            }
            b"rm" => {
                let n = self.name(rest);
                if let Err(e) = self.fs.remove(n) {
                    self.error(rest, e);
                }
            }
            b"halt" => {
                self.out(b"halting\n");
                return false;
            }
            _ => self.outs(&[cmd, b": unknown command (try help)\n"]),
        }
        true
    }
}

fn trim(s: &[u8]) -> &[u8] {
    let start = s.iter().position(|b| *b != b' ').unwrap_or(s.len());
    let end = s.iter().rposition(|b| *b != b' ').map_or(start, |e| e + 1);
    &s[start..end]
}

fn split(s: &[u8]) -> (&[u8], &[u8]) {
    match s.iter().position(|b| *b == b' ') {
        Some(i) => (&s[..i], trim(&s[i + 1..])),
        None => (s, &[]),
    }
}

fn main(_: u64) -> ! {
    let mut con = ConsoleClient { ep: USES };
    let mut fs = FsClient { ep: USES + 1 };
    con.attach(HEAP_FRAMES).expect("attach console buffer");
    fs.attach(HEAP_FRAMES + 1).expect("attach fs buffer");
    let mut sh = Shell { con, con_buf: Shared(heap(0)), fs, fs_buf: Shared(heap(1)) };
    sh.out(b"\nfluid shell. Type help for commands.\n");
    let mut line = [0u8; 256];
    loop {
        sh.out(b"fluid> ");
        let n = match sh.con.read_line(line.len() as u64) {
            Ok(n) => n as usize,
            Err(_) => continue,
        };
        line[..n].copy_from_slice(&sh.con_buf.bytes()[..n]);
        if !sh.run(&line[..n]) {
            break;
        }
    }
    rt::sys::debug_exit(0);
    loop {
        rt::sys::yield_now();
    }
}
