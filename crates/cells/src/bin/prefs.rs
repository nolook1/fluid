// SPDX-License-Identifier: MPL-2.0
//! The settings service (stage D5, 0.2.0), cell `prefs`: per-app
//! settings, and the system's. (The Settings app is the cell called
//! `settings`.)
//!
//! Each store is one small file of `key=value` lines in the file system,
//! `settings/<cell name>` for an app's own and `settings/system` for the
//! system's, outside the user's documents (`home/`), so no app reaches
//! them through the documents service. An app is known by the badge on
//! its messages, which the supervisor turns into its name (`CELLINFO`):
//! it reads and writes only its own store. Every app may read the
//! system's store (appearance); only an app whose manifest declares
//! `syssettings=yes` (the Settings app) may change it.

#![no_std]
#![no_main]

use cells::Shared;
use interfaces::settings::{self as st, KEY, VALUE, lookup, update, valid_key, valid_value};
use interfaces::{FS_DATA, FS_MAX_DATA, FS_NAME, Fs, FsClient, Settings, serve_settings};
use rt::cell::{self, HEAP_FRAMES, SUPERVISOR, heap};
use rt::idl::err;
use rt::sys;

rt::manifest!(b"name=prefs\nprovides=settings\nuses=fs\nheap=2\n");
rt::cell_main!(main);

const MAX_CLIENTS: usize = 8;
const _: () = assert!(st::STORE_MAX as u64 <= FS_MAX_DATA);

struct Client {
    badge: u64,
    /// Where its frame was received, and where it is mapped.
    slot: u64,
    frame: Shared,
    name: [u8; 16],
    system: bool,
}

struct Service {
    fs: FsClient,
    /// Heap page 0, shared with the file system.
    buf: Shared,
    clients: [Option<Client>; MAX_CLIENTS],
}

impl Service {
    fn client(&self) -> Result<&Client, u64> {
        let b = rt::idl::badge();
        self.clients.iter().flatten().find(|c| c.badge == b).ok_or(err::NOT_ATTACHED)
    }

    /// Puts the store's file name in the file system's frame; its length.
    fn store_name(&mut self, scope: u64) -> Result<u64, u64> {
        let c = self.client()?;
        let mut n = [0u8; 32];
        n[..9].copy_from_slice(b"settings/");
        let own = match scope {
            st::OWN => &c.name[..c.name.iter().position(|&b| b == 0).unwrap_or(16)],
            st::SYSTEM => &b"system"[..],
            _ => return Err(err::INVALID),
        };
        n[9..9 + own.len()].copy_from_slice(own);
        let len = 9 + own.len();
        self.buf.bytes()[FS_NAME as usize..FS_NAME as usize + len].copy_from_slice(&n[..len]);
        Ok(len as u64)
    }

    /// Reads the store into the file system's data area; its length.
    fn load(&mut self, scope: u64) -> Result<usize, u64> {
        let n = self.store_name(scope)?;
        match self.fs.read_at(n, 0) {
            Ok(len) => Ok((len as usize).min(st::STORE_MAX)),
            Err(err::NOT_FOUND) => Ok(0),
            Err(e) => Err(e),
        }
    }

    fn key(&self, key_len: u64) -> Result<([u8; st::KEY_MAX], usize), u64> {
        let f = self.client()?.frame.bytes();
        let n = key_len as usize;
        if n > st::KEY_MAX || !valid_key(&f[KEY..KEY + n]) {
            return Err(err::INVALID);
        }
        let mut k = [0u8; st::KEY_MAX];
        k[..n].copy_from_slice(&f[KEY..KEY + n]);
        Ok((k, n))
    }

    /// Changes one key and writes the store back.
    fn change(&mut self, scope: u64, key_len: u64, value: Option<usize>) -> Result<u64, u64> {
        let c = self.client()?;
        if scope == st::SYSTEM && !c.system {
            return Err(err::DENIED);
        }
        let frame = c.frame.bytes();
        let (k, kn) = self.key(key_len)?;
        if let Some(v) = value
            && (v > st::VALUE_MAX || !valid_value(&frame[VALUE..VALUE + v]))
        {
            return Err(err::INVALID);
        }
        let len = self.load(scope)?;
        let out = Shared(heap(1)).bytes();
        let store = &self.buf.bytes()[FS_DATA as usize..FS_DATA as usize + len];
        let n = update(store, &k[..kn], value.map(|v| &frame[VALUE..VALUE + v]), &mut out[..]).ok_or(err::NO_SPACE)?;
        self.buf.bytes()[FS_DATA as usize..FS_DATA as usize + n].copy_from_slice(&out[..n]);
        let name = self.store_name(scope)?;
        self.fs.write(name, n as u64)?;
        Ok(0)
    }
}

impl Settings for Service {
    fn get(&mut self, scope: u64, key_len: u64) -> Result<u64, u64> {
        let (k, kn) = self.key(key_len)?;
        let len = self.load(scope)?;
        let store = &self.buf.bytes()[FS_DATA as usize..FS_DATA as usize + len];
        let v = lookup(store, &k[..kn]).ok_or(err::NOT_FOUND)?;
        self.client()?.frame.bytes()[VALUE..VALUE + v.len()].copy_from_slice(v);
        Ok(v.len() as u64)
    }

    fn set(&mut self, scope: u64, key_len: u64, value_len: u64) -> Result<u64, u64> {
        let r = self.change(scope, key_len, Some(value_len as usize));
        if r.is_ok() {
            let c = self.client()?;
            let f = c.frame.bytes();
            let key = core::str::from_utf8(&f[KEY..KEY + key_len as usize]).unwrap_or("?");
            let value = core::str::from_utf8(&f[VALUE..VALUE + value_len as usize]).unwrap_or("?");
            let who = core::str::from_utf8(&c.name).unwrap_or("?").trim_end_matches('\0');
            let whose = if scope == st::SYSTEM { "system" } else { who };
            rt::println!("prefs: {who} set {whose} {key}={value}");
        }
        r
    }

    fn remove(&mut self, scope: u64, key_len: u64) -> Result<u64, u64> {
        self.change(scope, key_len, None)
    }

    fn attach(&mut self, slot: u64) -> Result<u64, u64> {
        let r = self.take(slot);
        if r.is_err() {
            let _ = sys::unmap(slot);
            let _ = sys::delete(slot);
        }
        // The next frame goes to the lowest slot no client holds, so
        // repeated app launches do not run out of slots.
        let held = |s: u64| self.clients.iter().flatten().any(|c| c.slot == s);
        if let Some(s) = (cell::FIRST_FREE..HEAP_FRAMES).find(|&s| !held(s)) {
            rt::idl::receive_next_into(s);
        }
        r
    }
}

impl Service {
    fn take(&mut self, slot: u64) -> Result<u64, u64> {
        let badge = rt::idl::badge();
        let ask =
            |part| sys::call(SUPERVISOR, cell::CELLINFO, [badge, part, 0, 0]).map_or(cell::REFUSED, |m| m.words[0]);
        let kind = ask(0);
        if kind == cell::REFUSED {
            return Err(err::DENIED);
        }
        let frame = Shared(cell::map_attached(slot).map_err(|e| e as u64)?);
        let mut name = [0u8; 16];
        name[..8].copy_from_slice(&ask(1).to_le_bytes());
        name[8..].copy_from_slice(&ask(2).to_le_bytes());
        let system = kind & cell::cellinfo::SYSSETTINGS != 0;
        // Its own entry (a restarted cell), else a free one, else one
        // whose cell stopped (its frame is gone).
        let i = (self.clients.iter().position(|c| c.as_ref().is_some_and(|c| c.badge == badge)))
            .or_else(|| self.clients.iter().position(Option::is_none))
            .or_else(|| self.clients.iter().position(|c| c.as_ref().is_some_and(|c| sys::identify(c.slot).is_err())))
            .ok_or(err::NO_SPACE)?;
        if let Some(old) = self.clients[i].take().filter(|c| c.slot != slot) {
            let _ = sys::unmap(old.slot);
            let _ = sys::delete(old.slot);
        }
        self.clients[i] = Some(Client { badge, slot, frame, name, system });
        Ok(0)
    }
}

fn main() -> ! {
    let mut fs = FsClient::new(cell::USES);
    fs.attach(HEAP_FRAMES).expect("prefs: attach a frame to the file system");
    let mut svc = Service { fs, buf: Shared(heap(0)), clients: [const { None }; MAX_CLIENTS] };
    serve_settings(&mut svc, cell::SERVE, cell::FIRST_FREE)
}
