// SPDX-License-Identifier: MPL-2.0
//! The supervisor's decisions, as pure functions with tests and proofs.
//!
//! The supervisor (`crates/init/src/supervisor.rs`) is trusted: it loads
//! every cell, gives it its capabilities and memory, and places it on a
//! rung. What it decides from data is here, apart from the code that acts
//! on it, as `sandbox-core` does for the sandbox host:
//!
//! * [`parse`]: a cell's manifest, the only description of what it gets;
//!   anything unknown or out of range is refused.
//! * [`table_pages`] and [`cell_pages`]: the memory a cell is given, all
//!   of it carved from one region that its stop revokes.
//! * [`may_fuse`]: which two cells may share a recovery unit and a stack.
//! * [`may_move`]: which moves between rungs the mechanism may start (the
//!   trust and secrets invariants are `rt::placement::allowed`, checked
//!   before this).
//!
//! * [`quarantine`]: which requests a cell refuses from every client.
//!
//! The Kani proofs at the end check the safety-relevant ones for every
//! input (`cargo xtask verify`); the unit tests pin the rest.

#![no_std]

pub mod quarantine;

/// Most heap pages a manifest may ask for (`rt::cell::HEAP_MAX`; init
/// checks the two agree).
pub const HEAP_MAX: u64 = 2304;
/// Most pages a manifest's `arena=` may ask for (16 MiB).
pub const ARENA_MAX: u64 = 4096;
/// Most pages a manifest's `memory=` may ask for.
pub const MAX_MEMORY: u64 = 512;
/// Most extra slots a manifest's `slots=` may ask for: what a table of
/// 256 pages (the substrate's largest, 0.3.0) holds besides the base table.
pub const MAX_SLOTS: u64 = (MAX_TABLE_PAGES - TABLE_PAGES) * 48;
/// The largest capability table the substrate makes, in pages.
pub const MAX_TABLE_PAGES: u64 = 256;
/// `irq=msi` in a manifest.
pub const IRQ_MSI: u64 = u64::MAX;

/// A parsed manifest.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Manifest<'a> {
    pub name: &'a str,
    pub provides: Option<&'a str>,
    pub uses: &'a str,
    pub ports: Option<(u64, u64)>,
    /// An ISA line, or [`IRQ_MSI`] (`irq=msi`: a message-signalled
    /// interrupt the driver programs into its device).
    pub irq: Option<u64>,
    pub pci: Option<(u32, u32, u32)>,
    pub heap: u64,
    pub checkpoint: bool,
    /// It holds secrets: it never shares an address space.
    pub secrets: bool,
    /// It is the placement policy: it gets the board.
    pub placement: bool,
    /// `start=demand`: registered at boot, started only when a launcher
    /// asks (Phase 10, on-demand services).
    pub demand: bool,
    /// `launcher=yes`: may ask the supervisor to start `start=demand` cells.
    pub launcher: bool,
    /// `notify=yes`: gets a notification at `IRQ_NOTE` without an
    /// interrupt (to sleep on, e.g. for window events).
    pub notify: bool,
    /// `outbox=yes`: gets an outbox page that outlives its restarts, so
    /// that it can replay irreversible requests (`rt::outbox`). Needs
    /// `provides=`.
    pub outbox: bool,
    /// Pages of untyped memory it gets for its own objects (`memory=`),
    /// with its own table to make them in.
    pub memory: u64,
    /// Extra capability slots (`slots=`), for frames it is handed.
    pub slots: u64,
    /// The service its page faults go to (`pager=`), instead of the
    /// supervisor.
    pub pager: Option<&'a str>,
    /// `app=yes`: an app, held to [`may_load_app`]: a window and the
    /// app-facing services, nothing else.
    pub app: bool,
    /// `sysinfo=yes`: may ask the supervisor how the system is doing
    /// (`MEMINFO`). A permission the app declares, shown to the user.
    pub sysinfo: bool,
    /// `documents=yes`: an app the documents service lets manage all of
    /// the user's documents (the Files app), not only files picked for
    /// it. A permission the app declares, shown to the user.
    pub documents: bool,
    /// `grow=N`: the heap may grow to N pages while the cell runs (the
    /// supervisor's `GROW`), for a window the user makes larger. Memory
    /// is lent from a pool only when asked for, and goes back when the
    /// cell stops. 0: the heap stays at `heap=`.
    pub grow: u64,
    /// `fpu=yes`: its thread may use the x87/SSE registers, which the
    /// substrate then saves and restores for it (0.2.0, for app cells
    /// built with `std`). Other cells fault if they try.
    pub fpu: bool,
    /// `arena=N`: up to N pages at `rt::cell::ARENA_BASE` that the cell's
    /// memory allocator grows into while it runs (0.2.0, for app cells
    /// built with `std`): lent from the same pool as `grow=`, only when
    /// asked for, and given back when the cell stops.
    pub arena: u64,
    /// `fonts=yes`: the system's fonts, mapped read-only at
    /// `rt::fonts::BASE` (0.2.0, for app cells whose toolkit reads font
    /// files: egui). Public data, shared by every cell that asks.
    pub fonts: bool,
    /// `assistive=yes`: an assistive cell (a screen reader), which the
    /// accessibility service lets read every cell's tree and act on it.
    /// Never an app: that is authority over every window.
    pub assistive: bool,
    /// `title=`: what the launcher calls an app (up to 16 bytes); its
    /// name, capitalised, if none.
    pub title: Option<&'a str>,
    /// `syssettings=yes`: an app the settings service lets change the
    /// system's settings (the Settings app), not only its own. A
    /// permission the app declares, shown to the user.
    pub syssettings: bool,
}

impl Manifest<'_> {
    /// Whether it lists `service` in `uses=` (optional or not).
    pub fn uses(&self, service: &str) -> bool {
        self.uses.split(',').any(|u| u.trim_end_matches('?') == service)
    }
}

fn number(s: &str) -> Result<u64, &'static str> {
    let r = match s.strip_prefix("0x") {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => s.parse(),
    };
    r.map_err(|_| "bad number in manifest")
}

/// Parses a manifest: `key=value` lines. Unknown keys, malformed values
/// and requests past the limits are refused, so a cell cannot get more
/// than the supervisor was written to give.
pub fn parse(text: &str) -> Result<Manifest<'_>, &'static str> {
    let mut m = Manifest::default();
    for line in text.lines().filter(|l| !l.is_empty()) {
        let (k, v) = line.split_once('=').ok_or("manifest line without '='")?;
        match k {
            "name" => m.name = v,
            "provides" => m.provides = Some(v),
            "uses" => m.uses = v,
            "ports" => {
                let (first, count) = v.split_once('+').ok_or("ports= wants first+count")?;
                m.ports = Some((number(first)?, number(count)?));
            }
            "irq" if v == "msi" => m.irq = Some(IRQ_MSI),
            "irq" => m.irq = Some(number(v.strip_prefix("isa:").ok_or("irq= supports isa:N or msi")?)?),
            "pci" => {
                // `vendor:device`, or `vendor:device#n` for the n-th such
                // function (two virtio input devices share an id).
                let (id, nth) = match v.split_once('#') {
                    Some((id, n)) => (id, u32::try_from(number(n)?).map_err(|_| "bad pci index")?),
                    None => (v, 0),
                };
                let (ven, dev) = id.split_once(':').ok_or("pci= wants vendor:device")?;
                let hex = |s| u32::from_str_radix(s, 16).map_err(|_| "bad pci id");
                m.pci = Some((hex(ven)?, hex(dev)?, nth));
            }
            "heap" => m.heap = number(v)?,
            "checkpoint" => m.checkpoint = v == "yes",
            "secrets" => m.secrets = v == "yes",
            "placement" => m.placement = v == "yes",
            "start" => m.demand = v == "demand",
            "launcher" => m.launcher = v == "yes",
            "notify" => m.notify = v == "yes",
            "outbox" => m.outbox = v == "yes",
            "memory" => m.memory = number(v)?,
            "slots" => m.slots = number(v)?,
            "pager" => m.pager = Some(v),
            "app" => m.app = v == "yes",
            "sysinfo" => m.sysinfo = v == "yes",
            "documents" => m.documents = v == "yes",
            "grow" => m.grow = number(v)?,
            "fpu" => m.fpu = v == "yes",
            "arena" => m.arena = number(v)?,
            "fonts" => m.fonts = v == "yes",
            "assistive" => m.assistive = v == "yes",
            "title" if v.is_empty() || v.len() > 16 => return Err("title= takes 1 to 16 bytes"),
            "title" => m.title = Some(v),
            "syssettings" => m.syssettings = v == "yes",
            _ => return Err("unknown manifest key"),
        }
    }
    if m.name.is_empty() || m.heap > HEAP_MAX {
        return Err("manifest needs a name and at most HEAP_MAX heap pages");
    }
    if m.grow > HEAP_MAX || (m.grow != 0 && m.grow < m.heap) {
        return Err("grow= must lie between heap= and HEAP_MAX");
    }
    if m.arena > ARENA_MAX {
        return Err("arena= may be at most ARENA_MAX pages");
    }
    if m.arena != 0 && m.checkpoint {
        return Err("arena= and checkpoint=yes do not go together");
    }
    if m.fpu && m.checkpoint {
        // Checkpoints cover memory and general registers, not the
        // x87/SSE registers.
        return Err("fpu=yes and checkpoint=yes do not go together");
    }
    if m.grow != 0 && m.checkpoint {
        // Checkpoints cover the pages a cell starts with, not lent ones.
        return Err("grow= and checkpoint=yes do not go together");
    }
    if m.memory > MAX_MEMORY || m.slots > MAX_SLOTS {
        return Err("manifest asks for more memory= or slots= than a cell may have");
    }
    if table_pages(&m) > MAX_TABLE_PAGES {
        // memory=, slots= and heap= share one capability table.
        return Err("manifest's memory=, slots= and heap= together need too large a table");
    }
    if m.outbox && m.provides.is_none() {
        return Err("outbox=yes needs provides=");
    }
    may_load_app(&AppFacts::new(&m))?;
    Ok(m)
}

/// The services an app may use: its window, (from stage D3) files the
/// user picks for it and its settings, and (0.2.0) the accessibility
/// service, to show its own tree. Each one hands out authority per app,
/// by the badge on the app's messages, never all of it.
pub const APP_SERVICES: [&str; 6] = ["display", "files", "settings", "access", "clipboard", "notify"];

/// What an app's manifest asks for, reduced to facts (strings are matched
/// in [`AppFacts::new`], so the rule itself is checked by Kani without
/// them).
#[derive(Clone, Copy, Debug, Default)]
pub struct AppFacts {
    pub app: bool,
    /// Ports, an interrupt line or MSI, or a PCI device.
    pub hardware: bool,
    /// Untyped memory, a pager, the placement board, extra slots.
    pub objects: bool,
    /// It may start other cells, or (`assistive=yes`) read and drive
    /// every cell's accessibility tree.
    pub launcher: bool,
    /// It serves an endpoint of its own.
    pub provides: bool,
    /// Every service in `uses=` is in [`APP_SERVICES`].
    pub app_services_only: bool,
}

impl AppFacts {
    pub fn new(m: &Manifest) -> AppFacts {
        AppFacts {
            app: m.app,
            hardware: m.ports.is_some() || m.irq.is_some() || m.pci.is_some(),
            objects: m.memory > 0 || m.pager.is_some() || m.placement || m.slots > 0,
            launcher: m.launcher || m.assistive,
            provides: m.provides.is_some(),
            app_services_only: m
                .uses
                .split(',')
                .filter(|u| !u.is_empty())
                .all(|u| APP_SERVICES.contains(&u.trim_end_matches('?'))),
        }
    }
}

/// Whether an app's manifest stays inside what an app may have: no
/// hardware, no objects of its own beyond its heap, no launching, no
/// endpoint, and only app-facing services. There is no ambient
/// authority to fall back on: an app's only capabilities are the
/// endpoints of those services, which grant per app.
pub fn may_load_app(f: &AppFacts) -> Result<(), &'static str> {
    if !f.app {
        Ok(())
    } else if f.hardware {
        Err("an app may not drive hardware")
    } else if f.objects || f.launcher {
        Err("an app may not have memory, a pager, slots, the board, launch cells or be assistive")
    } else if f.provides {
        Err("an app may not serve an endpoint")
    } else if !f.app_services_only {
        Err("an app may use only app-facing services")
    } else {
        Ok(())
    }
}

/// Whether a manifest serves an app-facing service (so its clients are
/// apps, and it may ask who they are).
pub fn serves_apps(m: &Manifest) -> bool {
    m.provides.is_some_and(|p| APP_SERVICES.contains(&p))
}

/// Supervisor calls a cell may make, by what its manifest says (the
/// supervisor also checks `launcher=` for `LAUNCH`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Call {
    /// Memory use and cells running (`MEMINFO`).
    SysInfo,
    /// Name and kind of another cell by its badge (`CELLINFO`): for the
    /// launcher, and for servers of app-facing services (`serves`), which
    /// learn whether a client may manage all documents this way.
    CellInfo,
    /// Anything else (`READY`, `COMMIT`, `EXIT`, ...).
    Other,
}

/// Whether a cell may make a supervisor call: apps need `sysinfo=yes` for
/// `MEMINFO`, and only the launcher (the compositor) and servers of
/// app-facing services learn who other cells are; never an app.
pub fn may_call(app: bool, sysinfo: bool, launcher: bool, serves: bool, c: Call) -> bool {
    match c {
        Call::SysInfo => !app || sysinfo,
        Call::CellInfo => !app && (launcher || serves),
        Call::Other => true,
    }
}

/// Pages of a cell's capability table, besides the extra ones below.
pub const TABLE_PAGES: u64 = 4;
/// Pages of a cell's address-space object (its page tables), before
/// what [`space_pages`] adds for a large heap or many received frames.
pub const SPACE_PAGES: u64 = 24;
/// Pages of a native cell's stack.
pub const STACK_PAGES: u64 = 16;
/// Pages of a cell's address-space object: [`SPACE_PAGES`] covers a heap
/// of up to 512 pages; add a page table for each 512 heap pages beyond
/// (`grow=` included), and for each 512 frames it may receive and map
/// (`slots=`), and the tables of its `arena=`. The launcher (the compositor) maps each client's frames
/// in a region of its own, so each of its 8 clients may start a table.
pub fn space_pages(m: &Manifest) -> u64 {
    let heap = m.heap.max(m.grow).div_ceil(512).saturating_sub(1);
    let received = m.slots.div_ceil(512) + if m.launcher { 8 } else { 0 };
    // The arena is a region of its own: a directory-pointer table, a
    // directory and a page table for each 512 pages.
    let arena = if m.arena > 0 { 2 + m.arena.div_ceil(512) } else { 0 };
    // So are the fonts (under 2 MiB: one page table).
    let fonts = if m.fonts { 3 } else { 0 };
    // A device's BARs, up to 9 MiB each since 0.3.0 (a framebuffer for
    // the largest screen): page tables beyond the two `SPACE_PAGES` has
    // room for.
    let device = if m.pci.is_some() { 4 } else { 0 };
    SPACE_PAGES + heap + received + arena + fonts + device
}

/// Pages a cell's grants may take besides what [`cell_pages`] counts
/// (configuration-space copy, I/O space, notifications), with room to spare.
pub const GRANT_PAGES: u64 = 16;

/// Table pages for a cell: room for two slots per page of `memory=` (a
/// cell makes frames from it and may map each twice), and the extra
/// slots it asks for with `slots=` (a compositor receives every page of
/// its clients' surfaces).
pub fn table_pages(m: &Manifest) -> u64 {
    let heap = m.heap.max(m.grow);
    TABLE_PAGES + (2 * m.memory + m.slots + heap.saturating_sub(BASE_HEAP_SLOTS)).div_ceil(48)
}

/// Heap pages whose frame copies fit in the base table (slots 48 to 191,
/// `rt::cell::HEAP_FRAMES` on); a larger heap gets more table pages.
pub const BASE_HEAP_SLOTS: u64 = TABLE_PAGES * 48 - 48;

/// Pages of memory a native cell's objects are carved from, for an image
/// with `code` read-only and `data` writable pages: exactly what the
/// supervisor's `start` retypes from it (Phase 10).
pub fn cell_pages(m: &Manifest, code: u64, data: u64) -> u64 {
    let writable = data + STACK_PAGES + m.heap;
    let shadows = if m.checkpoint { writable } else { 0 };
    // Table, space, thread, code, writable pages, IPC buffer, shadows,
    // its own memory, grants.
    table_pages(m) + space_pages(m) + 1 + code + writable + 1 + shadows + m.memory + GRANT_PAGES
}

/// What the supervisor knows about a pair asked to fuse (`client>server`).
/// Build it with [`FusePair::new`], which reads the manifests.
#[derive(Clone, Copy, Debug)]
pub struct FusePair<'a> {
    pub client: &'a Manifest<'a>,
    pub server: &'a Manifest<'a>,
    /// Both are first-party (built here; third-party code never shares a
    /// stack with other code).
    pub first_party: (bool, bool),
    /// Both start in the sandbox.
    pub active: (bool, bool),
    /// The client's manifest lists the server's service in `uses=`.
    pub client_uses_server: bool,
    /// Cells whose manifests use the server's service.
    pub users: usize,
    /// The server is already fused into a client.
    pub server_fused: bool,
}

impl<'a> FusePair<'a> {
    /// The pair, with what its manifests say about who uses whom: `all`
    /// is every cell's manifest.
    pub fn new<'m: 'a>(
        client: &'a Manifest<'m>,
        server: &'a Manifest<'m>,
        all: impl Iterator<Item = &'a Manifest<'m>>,
    ) -> FusePair<'a> {
        let provides = server.provides.unwrap_or("");
        FusePair {
            client,
            server,
            first_party: (false, false),
            active: (false, false),
            client_uses_server: !provides.is_empty() && client.uses(provides),
            users: if provides.is_empty() { 0 } else { all.filter(|m| m.uses(provides)).count() },
            server_fused: false,
        }
    }
}

/// Whether a pair may fuse: share one stack and one recovery unit. Both
/// must be first-party, keep checkpoints (the group rolls back as one),
/// hold no secrets, and the server must serve this client alone.
pub fn may_fuse(p: &FusePair) -> Result<(), &'static str> {
    if !(p.active.0 && p.active.1) {
        Err("both must start in the sandbox")
    } else if !(p.first_party.0 && p.first_party.1) {
        Err("only first-party cells fuse")
    } else if p.client.secrets || !p.client.checkpoint || p.server.secrets || !p.server.checkpoint {
        Err("both must keep checkpoints and hold no secrets")
    } else if p.server.provides.is_none() || !p.client_uses_server {
        Err("the client does not use the server")
    } else if p.users != 1 {
        Err("the server has other clients")
    } else if p.server_fused {
        Err("the server is already fused")
    } else {
        Ok(())
    }
}

/// What the supervisor knows about a requested move, besides the
/// invariants `rt::placement::allowed` checks first.
#[derive(Clone, Copy, Debug, Default)]
pub struct MoveFacts {
    /// Another move is in progress, or there is no mover thread.
    pub busy: bool,
    /// The cell is already on the target rung.
    pub same_rung: bool,
    /// It is part of a fused group (either half).
    pub fused: bool,
    /// It has an IR build (so it can run on any rung).
    pub has_ir: bool,
    /// The target is the sandbox.
    pub to_sandbox: bool,
    /// It has a slot in the sandbox, and the sandbox is running.
    pub sandbox_ready: bool,
    /// It serves an endpoint (requests can wait on it during the move).
    pub endpoint: bool,
}

/// Why the mechanism refuses a move (the supervisor maps these to
/// `rt::placement::refused` codes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    Busy,
    NoIr,
    Invalid,
}

/// Whether the supervisor may start a move: one at a time, never one half
/// of a fused group (fused calls bypass the host, so neither half can
/// leave while the other calls it), only cells with an IR build and an
/// endpoint, and into the sandbox only if it can take the cell.
pub fn may_move(f: &MoveFacts) -> Result<(), Refusal> {
    if f.busy || f.same_rung || f.fused {
        Err(Refusal::Busy)
    } else if !f.has_ir || (f.to_sandbox && !f.sandbox_ready) {
        Err(Refusal::NoIr)
    } else if !f.endpoint {
        Err(Refusal::Invalid)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn apps_get_a_window_and_nothing_else() {
        let ok = parse("name=notes\napp=yes\nuses=display,files?\nheap=200\nstart=demand\nnotify=yes\n").unwrap();
        assert!(ok.app && ok.demand && !ok.sysinfo);
        for bad in [
            "name=x\napp=yes\nuses=fs\n",
            "name=x\napp=yes\nuses=display,console\n",
            "name=x\napp=yes\nuses=display\npci=1af4:1042\n",
            "name=x\napp=yes\nports=0x3f8+8\n",
            "name=x\napp=yes\nirq=isa:4\n",
            "name=x\napp=yes\nmemory=8\n",
            "name=x\napp=yes\nslots=8\n",
            "name=x\napp=yes\nlauncher=yes\n",
            "name=x\napp=yes\nplacement=yes\n",
            "name=x\napp=yes\npager=pager\n",
            "name=x\napp=yes\nprovides=files\n",
            "name=x\napp=yes\nassistive=yes\n",
        ] {
            assert!(parse(bad).is_err(), "{bad:?} should be refused");
        }
        // Not an app: the same manifest is fine.
        assert!(parse("name=x\nuses=fs\n").is_ok());
        assert!(parse("name=reader\nuses=access\nassistive=yes\n").unwrap().assistive);
        assert_eq!(parse("name=x\ntitle=System Monitor\n").unwrap().title, Some("System Monitor"));
        assert!(parse("name=x\ntitle=A title much too long\n").is_err());
        // Apps may show their own accessibility tree.
        assert!(parse("name=x\napp=yes\nuses=display,access?\n").is_ok());
    }

    #[test]
    fn apps_need_sysinfo_for_meminfo() {
        assert!(!may_call(true, false, false, false, Call::SysInfo));
        assert!(may_call(true, true, false, false, Call::SysInfo));
        assert!(may_call(false, false, false, false, Call::SysInfo));
        assert!(!may_call(true, true, false, false, Call::CellInfo));
        assert!(may_call(false, false, true, false, Call::CellInfo));
        assert!(may_call(false, false, false, true, Call::CellInfo));
        assert!(!may_call(false, false, false, false, Call::CellInfo));
        let docs = parse("name=documents\nprovides=files\nuses=fs,display\n").unwrap();
        assert!(serves_apps(&docs) && !serves_apps(&parse("name=fs\nprovides=fs\n").unwrap()));
    }

    use super::*;

    #[test]
    fn grow_lies_between_heap_and_the_maximum() {
        let m = parse("name=notes\napp=yes\nuses=display\nheap=209\ngrow=707\n").unwrap();
        assert_eq!((m.heap, m.grow), (209, 707));
        assert!(table_pages(&m) > table_pages(&Manifest { grow: 0, ..m }));
        assert!(parse("name=x\nheap=4\ngrow=8\ncheckpoint=yes\n").is_err());
        // Every manifest parse accepts fits in one table.
        assert!(parse("name=x\nslots=12096\n").is_ok());
        assert!(parse("name=x\nslots=12096\nmemory=1\n").is_err());
        assert!(parse("name=x\nslots=12048\nheap=768\n").is_err());
        assert!(parse("name=x\nheap=10\ngrow=5\n").is_err());
        assert!(parse("name=x\nheap=10\ngrow=2305\n").is_err());
    }

    #[test]
    fn manifests() {
        let m = parse("name=kv\nprovides=kv\ncheckpoint=yes\nuses=console,net?\nheap=3\n").unwrap();
        assert_eq!((m.name, m.provides, m.heap, m.checkpoint), ("kv", Some("kv"), 3, true));
        assert!(m.uses("console") && m.uses("net") && !m.uses("fs"));
        let d = parse("name=d\nports=0x3f8+8\nirq=isa:4\npci=1af4:1052#1\n").unwrap();
        assert_eq!((d.ports, d.irq, d.pci), (Some((0x3f8, 8)), Some(4), Some((0x1af4, 0x1052, 1))));
        assert_eq!(parse("name=d\nirq=msi\n").unwrap().irq, Some(IRQ_MSI));
        assert!(parse("name=p\nprovides=p\noutbox=yes\n").unwrap().outbox);
    }

    #[test]
    fn bad_manifests_are_refused() {
        for bad in [
            "",
            "provides=x\n",
            "name=x\nheap=2305\n",
            "name=x\nmemory=513\n",
            "name=x\nslots=12097\n",
            "name=x\nwhat=1\n",
            "name=x\nnoequals\n",
            "name=x\nports=1\n",
            "name=x\nirq=7\n",
            "name=x\npci=zz:1\n",
            "name=x\npci=1:1#99999999999\n",
            "name=x\nheap=lots\n",
            "name=x\noutbox=yes\n",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn memory_of_a_cell() {
        let m = parse("name=x\nheap=2\n").unwrap();
        // 4 table + 24 space + 1 thread + 10 code + (5 + 16 + 2) writable
        // + 1 IPC buffer + 16 grants.
        assert_eq!(cell_pages(&m, 10, 5), 4 + 24 + 1 + 10 + 23 + 1 + 16);
        let c = parse("name=x\nheap=2\ncheckpoint=yes\nmemory=48\nslots=48\n").unwrap();
        assert_eq!(table_pages(&c), 4 + 3);
        // 1 more space page for the 48 frames it may receive.
        assert_eq!(cell_pages(&c, 10, 5), 7 + 25 + 1 + 10 + 23 + 1 + 23 + 48 + 16);
        let app = parse("name=x\napp=yes\nheap=209\ngrow=707\n").unwrap();
        assert_eq!(space_pages(&app), 25);
        let compositor = parse("name=c\nlauncher=yes\nslots=2880\n").unwrap();
        assert_eq!(space_pages(&compositor), 24 + 6 + 8);
    }

    #[test]
    fn fusing() {
        let client = parse("name=store\nprovides=store\nuses=ramdisk\ncheckpoint=yes\n").unwrap();
        let server = parse("name=ramdisk\nprovides=ramdisk\ncheckpoint=yes\n").unwrap();
        let all = [client, server];
        let pair =
            FusePair { first_party: (true, true), active: (true, true), ..FusePair::new(&client, &server, all.iter()) };
        assert_eq!((pair.users, pair.client_uses_server), (1, true));
        assert_eq!(may_fuse(&pair), Ok(()));
        assert!(may_fuse(&FusePair { users: 2, ..pair }).is_err());
        assert!(may_fuse(&FusePair { first_party: (true, false), ..pair }).is_err());
        assert!(may_fuse(&FusePair { server_fused: true, ..pair }).is_err());
        let secret = Manifest { secrets: true, ..server };
        assert!(may_fuse(&FusePair { server: &secret, ..pair }).is_err());
        let other = parse("name=x\nprovides=x\ncheckpoint=yes\n").unwrap();
        assert!(!FusePair::new(&client, &other, all.iter()).client_uses_server);
        assert!(may_fuse(&FusePair { client_uses_server: false, ..pair }).is_err());
    }

    #[test]
    fn moving() {
        let ok = MoveFacts { has_ir: true, endpoint: true, ..Default::default() };
        assert_eq!(may_move(&ok), Ok(()));
        assert_eq!(may_move(&MoveFacts { fused: true, ..ok }), Err(Refusal::Busy));
        assert_eq!(may_move(&MoveFacts { to_sandbox: true, ..ok }), Err(Refusal::NoIr));
        assert_eq!(may_move(&MoveFacts { to_sandbox: true, sandbox_ready: true, ..ok }), Ok(()));
        assert_eq!(may_move(&MoveFacts { endpoint: false, ..ok }), Err(Refusal::Invalid));
    }
}

/// Kani proofs (`cargo xtask verify`).
#[cfg(kani)]
mod proofs {
    use super::*;

    fn any_manifest(provides: Option<&'static str>) -> Manifest<'static> {
        Manifest { name: "x", provides, checkpoint: kani::any(), secrets: kani::any(), ..Default::default() }
    }

    /// A fused pair is always two first-party, checkpointed cells without
    /// secrets, and the server has exactly one client: so no secret and no
    /// third-party code ever shares a stack, and a rollback covers both.
    #[kani::proof]
    fn fused_pairs_are_safe() {
        // No strings: `FusePair::new` reads them (unit-tested); the rule
        // itself is checked here for every combination of facts.
        let client = any_manifest(None);
        let server = any_manifest(if kani::any() { Some("s") } else { None });
        let p = FusePair {
            client: &client,
            server: &server,
            first_party: (kani::any(), kani::any()),
            active: (kani::any(), kani::any()),
            client_uses_server: kani::any(),
            users: kani::any(),
            server_fused: kani::any(),
        };
        if may_fuse(&p).is_ok() {
            assert!(p.first_party.0 && p.first_party.1 && p.active.0 && p.active.1);
            assert!(client.checkpoint && server.checkpoint && !client.secrets && !server.secrets);
            assert!(p.users == 1 && !p.server_fused && server.provides.is_some() && p.client_uses_server);
        }
    }

    /// A move the mechanism starts is never one of two at once, never
    /// splits a fused group, and only moves a cell with an IR build and
    /// an endpoint, into a sandbox that can take it.
    #[kani::proof]
    fn moves_are_safe() {
        let f = MoveFacts {
            busy: kani::any(),
            same_rung: kani::any(),
            fused: kani::any(),
            has_ir: kani::any(),
            to_sandbox: kani::any(),
            sandbox_ready: kani::any(),
            endpoint: kani::any(),
        };
        if may_move(&f).is_ok() {
            assert!(!f.busy && !f.same_rung && !f.fused && f.has_ir && f.endpoint);
            assert!(!f.to_sandbox || f.sandbox_ready);
        }
    }

    /// An app accepted by the rule drives no hardware, has no objects of
    /// its own, launches nothing, serves nothing and uses only app-facing
    /// services; and only `sysinfo=yes` apps get system information.
    #[kani::proof]
    fn apps_have_no_ambient_authority() {
        let f = AppFacts {
            app: true,
            hardware: kani::any(),
            objects: kani::any(),
            launcher: kani::any(),
            provides: kani::any(),
            app_services_only: kani::any(),
        };
        if may_load_app(&f).is_ok() {
            assert!(!f.hardware && !f.objects && !f.launcher && !f.provides && f.app_services_only);
        }
        let (app, sysinfo, launcher, serves): (bool, bool, bool, bool) =
            (kani::any(), kani::any(), kani::any(), kani::any());
        if may_call(true, sysinfo, launcher, serves, Call::SysInfo) {
            assert!(sysinfo);
        }
        if may_call(app, kani::any(), launcher, serves, Call::CellInfo) {
            assert!(!app && (launcher || serves));
        }
    }

    /// The memory a cell is given never overflows for manifests `parse`
    /// accepts, whatever the image's page counts below 2^32.
    #[kani::proof]
    fn cell_memory_fits() {
        let m = Manifest {
            heap: kani::any(),
            memory: kani::any(),
            slots: kani::any(),
            checkpoint: kani::any(),
            ..Default::default()
        };
        kani::assume(m.heap <= HEAP_MAX && m.memory <= MAX_MEMORY && m.slots <= MAX_SLOTS);
        let (code, data): (u32, u32) = (kani::any(), kani::any());
        let pages = cell_pages(&m, code.into(), data.into());
        assert!(pages >= u64::from(code) + u64::from(data) + STACK_PAGES + m.memory);
    }
}
