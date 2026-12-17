// SPDX-License-Identifier: MPL-2.0
//! Shell cell: a line-oriented command interpreter on `Console` and `Fs`.

#![no_std]
#![no_main]

use cells::Shared;
use interfaces::{
    Audio, AudioClient, Bench, BenchClient, Compositor, CompositorClient, Console, ConsoleClient, Display,
    DisplayClient, FS_DATA, FS_MAX_DATA, FS_NAME, Fs, FsClient, Kv, KvClient, Net, NetClient, Pressure, PressureClient,
    Store, StoreClient, pager,
};
use rt::cell::{HEAP_FRAMES, USES, heap};
use rt::idl::err;

rt::manifest!(b"name=shell\nuses=console,fs,net?,display?,kv?,bench?,pressure?,store?,audio?\nheap=3\nlauncher=yes\n");
rt::cell_main!(main);

struct Shell {
    con: ConsoleClient,
    con_buf: Shared,
    fs: FsClient,
    fs_buf: Shared,
    net: Option<(NetClient, Shared)>,
    display: DisplayClient,
    kv: KvClient,
}

/// QEMU's user-mode network: our address and the gateway's.
const OUR_IP: [u8; 4] = [10, 0, 2, 15];
const GATEWAY_IP: [u8; 4] = [10, 0, 2, 2];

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

    /// Plays a tone through the sound cell, starting it first (it starts
    /// on demand).
    fn beep(&mut self, hz: u64, ms: u64, flags: u64) {
        let name = u64::from_le_bytes(*b"audio\0\0\0");
        match rt::sys::call(rt::cell::SUPERVISOR, rt::cell::LAUNCH, [name, 0, 0, 0]).map(|m| m.words[0]) {
            Ok(0 | 1) => {}
            _ => return self.out(b"beep: no sound device\n"),
        }
        let replayed = rt::idl::replayed();
        match AudioClient::new(USES + 8).tone(hz, ms, 8000 | flags) {
            Ok(frames) => {
                self.out(b"beep: played ");
                self.number(frames);
                self.out(b" frames of a ");
                self.number(hz);
                self.out(b" Hz tone\n");
                if rt::idl::replayed() > replayed {
                    self.out(b"beep: the sound cell crashed after playing it and was restarted; not played again\n");
                }
            }
            Err(err::UNCERTAIN) => self.out(
                b"beep: the sound cell crashed while playing and was restarted; part of the tone may have been heard, \
                  so it was not played again\n",
            ),
            Err(_) => self.out(b"beep: the sound cell failed\n"),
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

    fn hex(&mut self, bytes: &[u8], sep: u8) {
        const DIGITS: &[u8; 16] = b"0123456789abcdef";
        for (i, b) in bytes.iter().enumerate() {
            if i > 0 {
                self.out(&[sep]);
            }
            self.out(&[DIGITS[usize::from(b >> 4)], DIGITS[usize::from(b & 15)]]);
        }
    }

    /// Asks for the gateway's MAC address with ARP and prints the answer.
    fn arp(&mut self) {
        let Some((mut net, buf)) = self.net.take() else {
            self.out(b"net: no network service\n");
            return;
        };
        let mac = net.mac().unwrap_or(0).to_le_bytes();
        let mac = [mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]];
        self.out(b"net: our MAC ");
        self.hex(&mac, b':');
        self.out(b", asking who has 10.0.2.2\n");
        let f = buf.bytes();
        f[..42].fill(0);
        f[0..6].fill(0xff);
        f[6..12].copy_from_slice(&mac);
        f[12..14].copy_from_slice(&[0x08, 0x06]);
        f[14..22].copy_from_slice(&[0, 1, 8, 0, 6, 4, 0, 1]); // Ethernet, IPv4, request
        f[22..28].copy_from_slice(&mac);
        f[28..32].copy_from_slice(&OUR_IP);
        f[38..42].copy_from_slice(&GATEWAY_IP);
        if net.send(42).is_err() {
            self.out(b"net: send failed\n");
        }
        let mut answered = false;
        for _ in 0..20 {
            let Ok(n) = net.recv(100) else { continue };
            let f = buf.bytes();
            let reply = n >= 42 && f[12..14] == [0x08, 0x06] && f[20..22] == [0, 2] && f[28..32] == GATEWAY_IP;
            if reply {
                let mut who = [0u8; 6];
                who.copy_from_slice(&f[22..28]);
                self.out(b"net: 10.0.2.2 is at ");
                self.hex(&who, b':');
                self.out(b"\n");
                answered = true;
                break;
            }
        }
        if !answered {
            self.out(b"net: no answer\n");
        }
        self.net = Some((net, buf));
    }

    /// Draws a test pattern: red, green and blue bars on the background.
    fn fb(&mut self) {
        let Ok(info) = self.display.info() else {
            self.out(b"fb: no display service\n");
            return;
        };
        let (w, h) = (info & 0xffff, info >> 16 & 0xffff);
        let bar = w / 4;
        for (i, color) in [0x00ff_0000u64, 0x0000_ff00, 0x0000_00ff].iter().enumerate() {
            let x = bar / 4 + i as u64 * (bar + bar / 4);
            let _ = self.display.fill(x | (h / 4) << 16, bar | (h / 2) << 16, *color);
        }
        self.out(b"fb: drew the test pattern on a ");
        self.number(w);
        self.out(b"x");
        self.number(h);
        self.out(b" display\n");
    }

    /// Timer ticks and wakeups from idle since boot, with the time, so
    /// two readings give the idle wakeup rate.
    fn wakeups(&mut self) {
        let (ticks, woke) = rt::sys::idle_counters();
        let ms = rt::sys::rdtsc() / rt::sys::tsc_khz().max(1);
        self.out(b"wakeups: ");
        self.number(ticks);
        self.out(b" timer ticks, ");
        self.number(woke);
        self.out(b" wakeups from idle, at ");
        self.number(ms);
        self.out(b" ms\n");
    }

    /// Runs a ping benchmark (through pinger and ping) as a request with
    /// an energy budget of `ms` milliseconds of CPU time, and reports what
    /// the request spent across both cells (Phase 10).
    fn energy(&mut self, ms: u64) {
        let budget = ms * 1_000_000;
        rt::ipc::set_passport(rt::abi::Passport { energy_budget: budget, ..Default::default() });
        let t0 = rt::sys::rdtsc();
        let r = BenchClient::new(USES + 5).remote(2000);
        let wall_us = (rt::sys::rdtsc() - t0) * 1000 / rt::sys::tsc_khz().max(1);
        rt::ipc::set_passport(rt::abi::Passport::default());
        let (left, flags) = rt::sys::last_reply_budget();
        if r.is_err() {
            self.out(b"energy: the benchmark failed\n");
            return;
        }
        self.out(b"energy: budget ");
        self.number(ms * 1000);
        self.out(b" us; ");
        if flags & rt::trace::EXHAUSTED != 0 {
            self.out(b"spent, the rest ran as background work; ");
        } else {
            self.number((budget - left) / 1000);
            self.out(b" us spent; ");
        }
        self.number(wall_us);
        self.out(b" us wall-clock\n");
    }

    /// Starts the graphical desktop, if the display is a compositor.
    fn desktop(&mut self) {
        let mut c = CompositorClient::new(self.display.ep);
        match c.desktop() {
            Ok(_) => self.out(b"desktop: started; the launcher is on the top bar\n"),
            Err(_) => self.out(b"desktop: the display has no desktop\n"),
        }
    }

    /// Writes `n` files of different sizes, reads each back and checks it,
    /// then removes them. Any failure the file system reports, or any
    /// wrong byte, is printed; a clean run prints one summary line.
    fn stress(&mut self, n: u64) {
        let byte = |i: u64, j: u64| b'a' + ((i * 7 + j) % 26) as u8;
        let size = |i: u64| 100 + (i * 397) % (FS_MAX_DATA - 100);
        let mut name = *b"stress-000";
        let set_name = |name: &mut [u8; 10], i: u64| {
            name[7] = b'0' + (i / 100 % 10) as u8;
            name[8] = b'0' + (i / 10 % 10) as u8;
            name[9] = b'0' + (i % 10) as u8;
        };
        let mut failures = 0;
        for i in 0..n {
            set_name(&mut name, i);
            let len = size(i);
            let nl = self.name(&name);
            for j in 0..len {
                self.fs_buf.bytes()[(FS_DATA + j) as usize] = byte(i, j);
            }
            if let Err(e) = self.fs.write(nl, len) {
                self.error(&name, e);
                failures += 1;
            }
        }
        for i in 0..n {
            set_name(&mut name, i);
            let nl = self.name(&name);
            match self.fs.read(nl) {
                Ok(got) if got == size(i) => {
                    let data = &self.fs_buf.bytes()[FS_DATA as usize..];
                    if (0..got).any(|j| data[j as usize] != byte(i, j)) {
                        self.outs(&[&name, b": wrong contents\n"]);
                        failures += 1;
                    }
                }
                Ok(_) => {
                    self.outs(&[&name, b": wrong size\n"]);
                    failures += 1;
                }
                Err(e) => {
                    self.error(&name, e);
                    failures += 1;
                }
            }
            if let Err(e) = self.fs.remove(nl) {
                self.error(&name, e);
                failures += 1;
            }
        }
        self.out(b"stress: ");
        self.number(n);
        if failures == 0 {
            self.out(b" files written, read back and removed; all correct\n");
        } else {
            self.out(b" files: ");
            self.number(failures);
            self.out(b" FAILURES\n");
        }
    }

    /// Puts `n` keys into the key-value cell, then checks every value, the
    /// count and the running sum.
    fn kvtest(&mut self, n: u64) {
        let value = |k: u64| k * k + 7;
        let mut failures = 0;
        let before = self.kv.len().unwrap_or(0);
        let t0 = rt::sys::rdtsc();
        for k in 0..n {
            if self.kv.put(1000 + k, value(k)).is_err() {
                failures += 1;
            }
        }
        let per_put_ns = (rt::sys::rdtsc() - t0) * 1_000_000 / rt::sys::tsc_khz().max(1) / n.max(1);
        // Overwrite half of them, so updates are covered too.
        for k in (0..n).step_by(2) {
            if self.kv.put(1000 + k, value(k) + 1).is_err() {
                failures += 1;
            }
        }
        let mut sum = 0u64;
        for k in 0..n {
            let want = value(k) + u64::from(k % 2 == 0);
            sum += want;
            if self.kv.get(1000 + k) != Ok(want) {
                failures += 1;
            }
        }
        // On a fresh table the running sum must match exactly.
        let sum_ok = self.kv.sum().is_ok_and(|s| if before == 0 { s == sum } else { s >= sum });
        if self.kv.len() != Ok(before.max(n)) || !sum_ok {
            failures += 1;
        }
        self.out(b"kvtest: ");
        self.number(n);
        if failures == 0 {
            self.out(b" keys stored, updated and checked; all correct (");
            self.number(per_put_ns / 1000);
            self.out(b" us per put)\n");
        } else {
            self.out(b" keys: ");
            self.number(failures);
            self.out(b" FAILURES\n");
        }
    }

    /// Asks the pinger cell to time `n` calls to the ping cell, and the
    /// same calls inside itself.
    /// Has the ping cell check its compiled bit counting on a few values
    /// (`Ping::check`, through the pinger).
    fn check(&mut self) {
        let mut b = BenchClient::new(USES + 5);
        for x in [1, 0x80, 1 << 40, u64::MAX, 0xdead_beef, 0] {
            match b.check(x) {
                Ok(_) => {}
                Err(e) => {
                    self.out(b"bench check: the ping cell failed on ");
                    self.number(x);
                    self.out(match e {
                        err::RESTARTED => b" and was restarted\n",
                        err::QUARANTINED => b" on every try; the request is quarantined\n",
                        _ => b"\n",
                    });
                    return;
                }
            }
        }
        self.out(b"bench check: 6 values; the compiled bit counting agrees with the loops\n");
    }

    /// What frame handover could save on the file path: cycles per read
    /// of one block's worth through fs and the block driver, against the
    /// one copy of it that fs makes (from the block driver's frame into
    /// the client's).
    fn bench_fs(&mut self) {
        const ROUNDS: u64 = 200;
        let len = FS_MAX_DATA;
        let nl = self.name(b"bench.tmp");
        self.fs_buf.bytes()[FS_DATA as usize..].fill(0x5a);
        if self.fs.write(nl, len).is_err() {
            return self.out(b"bench fs: could not write the file\n");
        }
        let t0 = rt::sys::rdtsc();
        for _ in 0..ROUNDS {
            if self.fs.read(nl) != Ok(len) {
                return self.out(b"bench fs: a read failed\n");
            }
        }
        let read = (rt::sys::rdtsc() - t0) / ROUNDS;
        let mut copy = [0u8; 4096];
        let t0 = rt::sys::rdtsc();
        for _ in 0..ROUNDS {
            let from = core::hint::black_box(&self.fs_buf.bytes()[FS_DATA as usize..]);
            copy[..from.len()].copy_from_slice(from);
            core::hint::black_box(&mut copy);
        }
        let copied = (rt::sys::rdtsc() - t0) / ROUNDS;
        let _ = self.fs.remove(nl);
        self.out(b"bench fs: ");
        self.number(read);
        self.out(b" cycles per read of 3840 bytes through fs and the block driver; the copy fs makes takes ");
        self.number(copied);
        self.out(b" (");
        self.number(copied * 1000 / read.max(1) / 10);
        self.out(b".");
        self.number(copied * 1000 / read.max(1) % 10);
        self.out(b"%)\n");
    }

    fn bench(&mut self, n: u64) {
        let mut b = BenchClient::new(USES + 5);
        match (b.remote(n), b.local(n)) {
            (Ok(remote), Ok(local)) => {
                self.out(b"bench: ");
                self.number(n);
                self.out(b" calls to the ping cell: ");
                self.number(remote);
                self.out(b" cycles per call (inside one cell: ");
                self.number(local);
                self.out(b")\n");
            }
            _ => self.out(b"bench: no pinger cell, or it failed\n"),
        }
    }

    /// Runs the memory-pressure workload under each reclaim policy (the
    /// pressure cell prints the details) and compares the stalls.
    fn reclaim(&mut self, rounds: u64) {
        let mut p = PressureClient::new(USES + 6);
        let mut faults = [0u64; 2];
        for (policy, f) in [pager::FIFO, pager::ECS].into_iter().zip(faults.iter_mut()) {
            match p.run(policy, rounds) {
                Ok(n) => *f = n,
                Err(_) => return self.out(b"reclaim: no pressure or pager cell, or the run failed\n"),
            }
        }
        self.out(b"reclaim: ");
        self.number(rounds);
        self.out(b" rounds: fifo ");
        self.number(faults[0]);
        self.out(b" stalls, ecs ");
        self.number(faults[1]);
        if faults[1] < faults[0] {
            self.out(b" stalls (");
            self.number((faults[0] - faults[1]) * 100 / faults[0].max(1));
            self.out(b"% fewer)\n");
        } else {
            self.out(b" stalls (no fewer)\n");
        }
    }

    /// The storage path (shell → store → ramdisk): `bench` times it
    /// through the ramdisk cell and inside the store cell alone (best of
    /// five rounds); `test`
    /// puts and checks `n` keys, one request each.
    fn store(&mut self, what: &[u8], n: u64) {
        let mut st = StoreClient::new(USES + 7);
        match what {
            // Five rounds, each path right after the other, keeping the
            // fastest of each: load on the machine slows both alike.
            b"bench" => match (0..5)
                .try_fold((u64::MAX, u64::MAX), |(r, l), _| Ok::<_, u64>((r.min(st.bench(n)?), l.min(st.local(n)?))))
            {
                Ok((remote, local)) => {
                    self.out(b"store: ");
                    self.number(2 * n);
                    self.out(b" operations through the ramdisk cell: ");
                    self.number(remote);
                    self.out(b" cycles each (inside one cell: ");
                    self.number(local);
                    self.out(b")\n");
                }
                Err(_) => self.out(b"store: no store cell, or it failed\n"),
            },
            b"test" => {
                let mut bad = 0;
                for k in 0..n {
                    if st.put(k, k * 7 + 1).is_err() {
                        bad += 1;
                    }
                }
                for k in 0..n {
                    if st.get(k) != Ok(k * 7 + 1) {
                        bad += 1;
                    }
                }
                self.out(b"store: ");
                self.number(n);
                if bad == 0 {
                    self.out(b" keys put and read back; all correct\n");
                } else {
                    self.out(b" keys: ");
                    self.number(bad);
                    self.out(b" FAILURES\n");
                }
            }
            b"poison" => {
                let r = st.poison(n);
                self.poisoned(b"store", n, r);
            }
            _ => self.out(b"store: bench N, test N or poison N\n"),
        }
    }

    /// What a `poison` request through `who` (a client of the ping cell)
    /// came back with.
    fn poisoned(&mut self, who: &[u8], n: u64, r: Result<u64, u64>) {
        self.out(who);
        self.out(b" poison ");
        self.number(n);
        match r {
            Ok(v) if v == err::QUARANTINED => self.out(b": refused, the request is quarantined\n"),
            Ok(v) => {
                self.out(b": ping answered ");
                self.number(v);
                self.out(b"\n");
            }
            Err(_) => self.out(b": failed\n"),
        }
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
            b"help" => self
                .out(b"commands: help, ls, cat NAME, write NAME TEXT, rm NAME, echo TEXT, crash, net, fb, desktop, layout, wakeups, mem, energy MS, beep [HZ] [MS] [crash-after|crash-during], stress N, kvtest N, bench N|check|crash|crash-ping|outbox [N]|poison N|fs, kv stats|crash, reclaim [ROUNDS], store bench|test|poison N, hostfault [sticky], trace COMMAND, halt\n"),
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
            b"net" => self.arp(),
            b"fb" => self.fb(),
            b"desktop" => self.desktop(),
            // The compositor logs how its shadow layout compares.
            b"layout" => {
                if CompositorClient::new(self.display.ep).stats().is_err() {
                    self.out(b"layout: the display has no desktop\n");
                }
            }
            b"wakeups" => self.wakeups(),
            b"energy" => {
                let n = rest.iter().take_while(|c| c.is_ascii_digit()).fold(0u64, |a, c| a * 10 + u64::from(c - b'0'));
                self.energy(n.clamp(1, 60_000));
            }
            b"beep" => {
                let num = |s: &[u8], d: u64| match s.iter().take_while(|c| c.is_ascii_digit()).count() {
                    0 => d,
                    n => s[..n].iter().fold(0u64, |a, c| a * 10 + u64::from(c - b'0')),
                };
                let (hz, rest) = split(rest);
                let (ms, test) = split(rest);
                let flags = match test {
                    b"crash-after" => interfaces::audio::CRASH_AFTER,
                    b"crash-during" => interfaces::audio::CRASH_DURING,
                    _ => 0,
                };
                self.beep(num(hz, 440).clamp(20, 20_000), num(ms, 500).clamp(1, 5000), flags);
            }
            b"mem" => {
                let _ = rt::sys::call(rt::cell::SUPERVISOR, rt::cell::MEMINFO, [4, 0, 0, 0]);
            }
            b"kvtest" => {
                let n = rest.iter().take_while(|c| c.is_ascii_digit()).fold(0u64, |a, c| a * 10 + u64::from(c - b'0'));
                self.kvtest(n.clamp(1, 200));
            }
            b"stress" => {
                let n = rest.iter().take_while(|c| c.is_ascii_digit()).fold(0u64, |a, c| a * 10 + u64::from(c - b'0'));
                self.stress(n.clamp(1, 60));
            }
            b"trace" if !rest.is_empty() => {
                // Every request the command makes, and every request those
                // make in turn, carries this trace and a 50 ms deadline.
                let id = rt::trace::begin(50_000_000);
                let t0 = rt::sys::rdtsc();
                let go_on = self.run(rest);
                let us = (rt::sys::rdtsc() - t0) * 1000 / rt::sys::tsc_khz().max(1);
                rt::trace::end();
                rt::println!("trace {id:08x}: shell ran the command in {us} us");
                return go_on;
            }
            b"kv" if rest == b"stats" => match (self.kv.len(), self.kv.sum()) {
                (Ok(len), Ok(sum)) => {
                    self.out(b"kv: ");
                    self.number(len);
                    self.out(b" keys, sum ");
                    self.number(sum);
                    self.out(b"\n");
                }
                _ => self.out(b"kv: no key-value cell\n"),
            },
            // Crashes the shell itself: it restarts from scratch and
            // attaches its frames to its servers again.
            b"crash" => panic!("crash requested"),
            b"kv" if rest == b"attach" => {
                // A frame whose first word makes kv crash while taking
                // it, then the same frame with an ordinary word: the
                // rollback must have dropped the first copy, or the second
                // lands on it.
                let mut k = KvClient::new(self.kv.ep);
                let word = |w: u64| {
                    self.fs_buf.bytes()[..8].copy_from_slice(&w.to_le_bytes());
                };
                word(interfaces::KV_CRASH_ON_ATTACH);
                let first = k.attach(HEAP_FRAMES + 1);
                word(7);
                let second = k.attach(HEAP_FRAMES + 1);
                self.fs_buf.bytes()[..8].fill(0);
                self.out(match (first, second) {
                    (Err(_), Ok(7)) => b"kv attach: kv crashed taking a frame, rolled back, and took the next one\n",
                    (Ok(_), _) => b"kv attach: kv did not crash\n",
                    _ => b"kv attach: kv could not take a frame after its rollback\n",
                });
            }
            b"kv" if rest == b"crash" => {
                let r = self.kv.crash();
                self.out(if r == Err(err::RESTARTED) {
                    b"kv: the key-value cell crashed and was recovered\n"
                } else {
                    b"kv: the key-value cell did not crash\n"
                });
            }
            b"bench" if rest == b"crash-ping" => {
                let r = BenchClient::new(USES + 5).crash_server();
                self.out(if r == Ok(err::RESTARTED) {
                    b"bench: the ping cell crashed in the pinger's call and was restarted\n"
                } else {
                    b"bench: the ping cell did not crash\n"
                });
            }
            b"bench" if rest == b"check" => self.check(),
            b"bench" if rest == b"fs" => self.bench_fs(),
            b"bench" if rest == b"outbox" => {
                // Each request bumps ping's counter, then crashes the
                // pinger; the replay must not bump it again.
                let mut b = BenchClient::new(USES + 5);
                match (b.logged(), b.logged()) {
                    (Ok(x), Ok(y)) => {
                        self.out(b"bench outbox: the pinger crashed after each bump; ping counted ");
                        self.number(x);
                        self.out(b" then ");
                        self.number(y);
                        self.out(if y == x + 1 {
                            b"; the replays did not bump again\n"
                        } else {
                            b"; a replay bumped again\n"
                        });
                    }
                    _ => self.out(b"bench outbox: failed\n"),
                }
            }
            b"bench" if rest.starts_with(b"outbox ") => {
                // One request that makes N irreversible calls, then
                // crashes the pinger (0.1.1: outbox overflow).
                let n = number(&rest[7..]);
                // ping's counter before and after, each read with one more
                // logged bump.
                let before = BenchClient::new(USES + 5).logged();
                let r = BenchClient::new(USES + 5).logged_many(n);
                let after = BenchClient::new(USES + 5).logged().map(|c| c - 1);
                self.out(b"bench outbox ");
                self.number(n);
                match (before, r, after) {
                    (Ok(a), Ok(_), Ok(b)) => {
                        self.out(b": the pinger crashed after its calls and replayed; ping counted ");
                        self.number(b - a);
                        self.out(b"\n");
                    }
                    (Ok(a), Err(e), Ok(b)) if e == err::OUTBOX_FULL => {
                        self.out(b": refused cleanly (outbox full) after ");
                        self.number(b - a);
                        self.out(b" calls; nothing lost\n");
                    }
                    _ => self.out(b": failed\n"),
                }
            }
            b"bench" if rest.starts_with(b"poison ") => {
                let n = number(&rest[7..]);
                let r = BenchClient::new(USES + 5).poison(n);
                self.poisoned(b"bench", n, r);
            }
            b"hostfault" => {
                // Test builds only (`host-fault`): the sandbox host faults
                // in its own code while it serves the store cell.
                let sticky = rest == b"sticky";
                let r = StoreClient::new(USES + 7).stray(if sticky { 2 } else { 1 });
                self.out(match r {
                    Ok(_) => b"hostfault: the host did not fault\n",
                    Err(e) if e == err::UNSUPPORTED => b"hostfault: not in this build\n",
                    Err(_) => b"hostfault: the call failed; the store cell was recovered\n",
                });
            }
            b"bench" if rest == b"crash" => {
                let r = BenchClient::new(USES + 5).crash();
                self.out(if r == Err(err::RESTARTED) {
                    b"bench: the pinger cell crashed and was restarted\n"
                } else {
                    b"bench: the pinger cell did not crash\n"
                });
            }
            b"bench" => {
                let n = rest.iter().take_while(|c| c.is_ascii_digit()).fold(0u64, |a, c| a * 10 + u64::from(c - b'0'));
                self.bench(n.clamp(1, 100_000));
            }
            b"store" => {
                let (what, n) = split(rest);
                let n = n.iter().take_while(|c| c.is_ascii_digit()).fold(0u64, |a, c| a * 10 + u64::from(c - b'0'));
                self.store(what, n.clamp(1, 2000));
            }
            b"reclaim" => {
                let n = rest.iter().take_while(|c| c.is_ascii_digit()).fold(0u64, |a, c| a * 10 + u64::from(c - b'0'));
                self.reclaim(if n == 0 { 200 } else { n.min(10_000) });
            }
            b"keytest" => keytest(self, trim(rest)),
            b"halt" => {
                self.out(b"halting\n");
                return false;
            }
            _ => self.outs(&[cmd, b": unknown command (try help)\n"]),
        }
        true
    }
}

/// `keytest host` has the store cell make a stray store into the sandbox
/// host's part of a cell record; `keytest cells` into the memory of each
/// cell in the sandbox in turn (its own included, which is allowed). With
/// memory keys each stray store faults; the store cell alone is stopped and
/// rolled back, and the call fails. Without keys (or without the planted
/// bug) the stores are not stopped (or not made). `keytest crash` stores
/// to an unmapped address, which crashes the sandbox host itself.
fn keytest(sh: &mut Shell, what: &[u8]) {
    use rt::sandbox;
    let mut st = StoreClient::new(USES + 7);
    let targets: &[u64] = if what == b"host" {
        &[sandbox::info(0) + 4096]
    } else if what == b"crash" {
        // Unmapped: the host faults, and the whole sandbox restarts (the
        // native-code cache test).
        &[8]
    } else {
        &[sandbox::memory(0) + 16, sandbox::memory(1) + 16, sandbox::memory(2) + 16, sandbox::memory(3) + 16]
    };
    for &t in targets {
        sh.out(b"keytest: stray store at ");
        sh.number(t);
        sh.out(match st.stray(t) {
            Ok(_) => b": went through\n",
            Err(e) if e == rt::idl::err::UNSUPPORTED => b": no planted bug in this build\n",
            Err(_) => b": stopped, the store cell was recovered\n",
        });
    }
}

/// The decimal number at the start of `s` (0 if none).
fn number(s: &[u8]) -> u64 {
    s.iter()
        .take_while(|c| c.is_ascii_digit())
        .fold(0u64, |a, c| a.saturating_mul(10).saturating_add(u64::from(c - b'0')))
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

fn main() -> ! {
    let mut con = ConsoleClient::new(USES);
    let mut fs = FsClient::new(USES + 1);
    con.attach(HEAP_FRAMES).expect("attach console buffer");
    fs.attach(HEAP_FRAMES + 1).expect("attach fs buffer");
    let mut net = NetClient::new(USES + 2);
    let net = net.attach(HEAP_FRAMES + 2).ok().map(|_| (net, Shared(heap(2))));
    let display = DisplayClient::new(USES + 3);
    let kv = KvClient::new(USES + 4);
    let mut sh = Shell { con, con_buf: Shared(heap(0)), fs, fs_buf: Shared(heap(1)), net, display, kv };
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
