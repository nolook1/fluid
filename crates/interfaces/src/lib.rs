// SPDX-License-Identifier: MPL-2.0
//! The interfaces between the Phase 2 cells.
//!
//! Bulk data (text, file names, block contents) travels in one shared 4 KiB
//! frame that the client hands to the server with `attach` before its
//! first call. Offsets and lengths below are byte positions in that frame.

#![no_std]

/// Size of the shared frame.
pub const SHARED: u64 = 4096;

rt::interface! {
    /// A text console (serial line).
    pub trait Console, client ConsoleClient, serve serve_console {
        /// Writes `len` bytes from the start of the shared frame.
        1 Irreversible fn write(len);
        /// Reads one line (without its newline) into the shared frame,
        /// echoing as the user types; returns its length.
        2 Irreversible fn read_line(max);
    }
}

rt::interface! {
    /// A block device with 4 KiB blocks.
    pub trait Block, client BlockClient, serve serve_block {
        /// Number of blocks.
        1 Idempotent fn capacity();
        /// Reads block `block` into the shared frame.
        2 Idempotent fn read(block);
        /// Writes the shared frame to block `block`.
        3 Replayable fn write(block);
    }
}

rt::interface! {
    /// An Ethernet device. Frames (without the FCS) travel in the shared
    /// frame.
    pub trait Net, client NetClient, serve serve_net {
        /// The MAC address, in the low 48 bits (first byte lowest).
        1 Idempotent fn mac();
        /// Sends the `len`-byte frame at the start of the shared frame.
        2 Irreversible fn send(len);
        /// Waits up to about `ms` milliseconds for a frame, copies it to the
        /// start of the shared frame and returns its length; `NOT_FOUND` if
        /// none arrived.
        3 Irreversible fn recv(ms);
    }
}

rt::interface! {
    /// A linear framebuffer, 32-bit pixels 0x00RRGGBB. Served by the
    /// compositor (Phase 10), whose own interface begins with these two
    /// operations, so a `DisplayClient` can call it.
    pub trait Display, client DisplayClient, serve serve_display {
        /// `width | height << 16 | bits_per_pixel << 32`.
        1 Idempotent fn info();
        /// Fills the rectangle at `x | y << 16`, size `w | h << 16`.
        2 Replayable fn fill(xy, wh, color);
    }
}

rt::interface! {
    /// Sound output (Phase 10): 16-bit stereo at [`audio::RATE`] frames
    /// per second.
    pub trait Audio, client AudioClient, serve serve_audio {
        /// The rate in frames per second, and the channels above bit 32.
        1 Idempotent fn info();
        /// Plays a square-wave tone of `hz` for `ms` milliseconds at
        /// volume `level` (0..=32767), and returns when the device has
        /// taken the last of it. Returns the frames played.
        2 Irreversible fn tone(hz, ms, level);
        /// Plays the `len` bytes of samples (16-bit little-endian, left
        /// then right) at the start of the shared frame.
        3 Irreversible fn play(len);
    }
}

/// Constants of the `Audio` interface.
pub mod audio {
    pub const RATE: u64 = 48_000;
    pub const CHANNELS: u64 = 2;
    /// Test flags in `tone`'s level word (the level is the low 15 bits):
    /// the sound cell crashes once the tone has played, before it
    /// replies, or halfway through playing it. Neither crash happens again
    /// when the request is replayed.
    pub const CRASH_AFTER: u64 = 1 << 32;
    pub const CRASH_DURING: u64 = 1 << 33;
}

rt::interface! {
    /// The desktop (Phase 10): windows over the display, and the input
    /// that goes to them. A client attaches its surface (frames, in order:
    /// `w * h` pixels of 0x00RRGGBB, rows packed) and then a notification,
    /// and opens a window over them; the compositor signals the
    /// notification when the window has events, so an idle client sleeps.
    pub trait Compositor, client CompositorClient, serve serve_compositor {
        /// As `Display::info`.
        1 Idempotent fn info();
        /// As `Display::fill`: draws on the desktop background.
        2 Replayable fn fill(xy, wh, color);
        /// From an input driver: one evdev event. Not replayed: a key
        /// pressed twice is not the same as once.
        3 Irreversible fn input(kind, code, value);
        /// Opens a window of `w | h << 16` pixels over the attached
        /// surface, titled by up to 16 bytes in `t0`, `t1`. With
        /// [`RESIZABLE`] set the user may resize it, up to what the
        /// attached surface holds. Returns its id.
        4 Irreversible fn open(wh, t0, t1);
        /// The client drew the rectangle `x | y << 16`, `w | h << 16` of its
        /// surface: show it.
        5 Idempotent fn present(xy, wh);
        /// The next event for the caller's window ([`event`]), or
        /// `NOT_FOUND`.
        6 Irreversible fn event();
        /// Starts the desktop: the top bar and the launcher.
        7 Idempotent fn desktop();
        /// How the compositor is doing: `redraws | events << 32`.
        8 Idempotent fn stats();
        /// Takes the caller's window down and gives its surface back (an
        /// app does this before it exits, so the compositor never reads
        /// frames that are about to go away).
        9 Irreversible fn close();
        /// The window has redrawn itself at `w | h << 16` (after a
        /// [`event::RESIZE`]): show it at that size.
        10 Idempotent fn resized(wh);
    }
}

/// In `Compositor::open`'s `wh`: the user may resize the window.
pub const RESIZABLE: u64 = 1 << 32;

/// Events from the compositor to a window: `kind << 56 | a << 32 | b`.
/// Points are in window pixels, `a = x | y << 12`.
pub mod event {
    /// A key went down (or repeats): `a` is its character (0 if it has
    /// none; 8 backspace, 9 tab, 10 enter), `b` its key code (Linux evdev
    /// numbering, as virtio input uses) with the modifiers above bit 16
    /// ([`SHIFT`], [`CTRL`], [`ALT`]).
    pub const KEY: u64 = 1;
    /// A pointer button went down (`b & 0xff` = 1) or up (0) at a point;
    /// `b >> 8` is the button (0 left, 1 right, 2 middle).
    pub const BUTTON: u64 = 2;
    /// The user asked the window to close (its close button).
    pub const CLOSE: u64 = 3;
    /// The pointer moved to a point over the window. Coalesced: a window
    /// that has not read its events yet gets only the latest position.
    pub const MOTION: u64 = 4;
    /// The wheel turned over the window: `b` is the steps as an `i32`,
    /// positive towards the user (scroll down).
    pub const WHEEL: u64 = 5;
    /// The window gained (`b` = 1) or lost (0) the keyboard.
    pub const FOCUS: u64 = 6;
    /// The pointer left the window.
    pub const LEAVE: u64 = 7;
    /// The user resized the window: `b` is the new `w | h << 16`. The
    /// window redraws at that size and calls `Compositor::resized`; until
    /// then the compositor shows the old size.
    pub const RESIZE: u64 = 8;

    pub const SHIFT: u64 = 1;
    pub const CTRL: u64 = 2;
    pub const ALT: u64 = 4;

    pub const fn pack(kind: u64, a: u64, b: u64) -> u64 {
        kind << 56 | (a & 0xff_ffff) << 32 | (b & 0xffff_ffff)
    }
    pub const fn kind(e: u64) -> u64 {
        e >> 56
    }
    pub const fn a(e: u64) -> u64 {
        e >> 32 & 0xff_ffff
    }
    pub const fn b(e: u64) -> u64 {
        e & 0xffff_ffff
    }
    pub const fn point(x: i32, y: i32) -> u64 {
        (x as u64 & 0xfff) | (y as u64 & 0xfff) << 12
    }
}

rt::interface! {
    /// An in-memory key-value table.
    pub trait Kv, client KvClient, serve serve_kv {
        /// Sets `key` to `value` (re-running it gives the same table).
        1 Replayable fn put(key, value);
        2 Idempotent fn get(key);
        3 Idempotent fn len();
        /// The sum of all values, kept alongside the table.
        4 Idempotent fn sum();
        /// Crashes the key-value cell (for kernel-undo and placement tests).
        5 Irreversible fn crash();
    }
}

/// Word 0 of a frame attached to the key-value cell: it crashes after
/// taking the frame (and mapping it), before its checkpoint. Any other
/// word is returned. Tests that a rollback drops the frame (`kv attach`).
pub const KV_CRASH_ON_ATTACH: u64 = 0xdead_a77a;

/// File-name area of the shared frame for [`Fs`] calls.
pub const FS_NAME: u64 = 0;
/// File-data area of the shared frame for [`Fs`] calls.
pub const FS_DATA: u64 = 256;
/// The most file data one call moves.
pub const FS_MAX_DATA: u64 = SHARED - FS_DATA;

rt::interface! {
    /// A flat file system. The file name is at [`FS_NAME`], data at
    /// [`FS_DATA`].
    pub trait Fs, client FsClient, serve serve_fs {
        /// Name of the `index`th file into the name area; returns
        /// `name_len | size << 32`, or `NOT_FOUND` past the last file.
        1 Idempotent fn list(index);
        /// Reads the whole file into the data area; returns its size.
        2 Idempotent fn read(name_len);
        /// Creates or replaces the file with `len` bytes from the data area.
        3 Replayable fn write(name_len, len);
        /// Removes the file.
        4 Replayable fn remove(name_len);
        /// Starts writing a file of `size` bytes (up to 1 MiB) in pieces,
        /// dropping any unfinished one.
        5 Replayable fn stage(size);
        /// Writes `len` bytes from the data area at `offset` of the file
        /// being written.
        6 Replayable fn put(offset, len);
        /// Finishes the file being written as the named file, replacing
        /// any file of that name.
        7 Replayable fn commit(name_len);
        /// Reads up to [`FS_MAX_DATA`] bytes from `offset` into the data
        /// area; returns how many (0 past the end).
        8 Idempotent fn read_at(name_len, offset);
    }
}

rt::interface! {
    /// The user's documents, for apps (stage D3). An app holds no file
    /// until the user picks one for it: `pick` shows the documents
    /// service's own window (the file picker), and the file the user
    /// chooses becomes a handle that only this app (by its badge) can
    /// use. Paths are relative to the user's documents, `/` between
    /// folders, at most [`files::PATH_MAX`] bytes; a folder ends in `/`.
    /// Bulk data travels in the client's attached frame: a path at
    /// [`FS_NAME`], data at [`FS_DATA`].
    pub trait Files, client FilesClient, serve serve_files {
        /// Shows the picker to open a file ([`files::OPEN`]) or to save
        /// one ([`files::SAVE`]; a suggested name may be at [`FS_NAME`],
        /// `name_len` long). Returns `handle | path_len << 32` with the
        /// path at [`FS_NAME`], or `NOT_FOUND` if the user cancelled.
        1 Irreversible fn pick(mode, name_len);
        /// The handle's file size (0 for a file being created).
        2 Idempotent fn size(handle);
        /// Reads up to [`FS_MAX_DATA`] bytes from `offset` into the data
        /// area; returns how many.
        3 Idempotent fn read(handle, offset);
        /// Starts replacing the file with `size` bytes (written with
        /// `put`; the old contents stay until `commit`). Needs a handle
        /// with write access.
        4 Replayable fn stage(handle, size);
        /// Writes `len` bytes from the data area at `offset`.
        5 Replayable fn put(handle, offset, len);
        /// Makes the staged contents the file's, all at once.
        6 Replayable fn commit(handle);
        /// Gives the handle back.
        7 Replayable fn close(handle);
        /// Only for an app the user let manage all documents
        /// (`documents=yes`, the Files app): the `index`th entry under
        /// the folder at [`FS_NAME`] (`dir_len` bytes, empty for the
        /// top), its path written back at [`FS_NAME`]; returns
        /// `path_len | size << 32`, or `NOT_FOUND` past the last.
        8 Idempotent fn list(dir_len, index);
        /// Documents apps only: a handle to the file or folder at
        /// [`FS_NAME`], with write access. A path ending in `/` makes the
        /// folder if it is not there.
        9 Replayable fn open(path_len);
        /// Documents apps only: removes the file, or the empty folder.
        10 Replayable fn remove(path_len);
        /// Documents apps only: renames the handle's file to the path at
        /// [`FS_NAME`].
        11 Replayable fn rename(handle, path_len);
    }
}

/// Constants of the `Files` interface.
pub mod files {
    pub const OPEN: u64 = 0;
    pub const SAVE: u64 = 1;
    /// Longest path inside the documents (the disk's names hold 47 bytes,
    /// five of which are the documents' own prefix).
    pub const PATH_MAX: usize = 42;
}

rt::interface! {
    /// The smallest possible service, for measuring what a call between
    /// two cells costs on each rung of the isolation ladder.
    pub trait Ping, client PingClient, serve serve_ping {
        /// Returns `x + 1`.
        1 Idempotent fn ping(x);
        /// Crashes the ping cell (for kernel-undo tests).
        2 Irreversible fn crash();
        /// Checks the compiled code's bit counting on `x` (leading and
        /// trailing zeros, ones) against plain loops, and panics if they
        /// disagree: the bug-report test (Phase 9). Returns the leading
        /// zeros. A request that crashes the cell every time is replayed
        /// eight times and then quarantined (Phase 10).
        3 Idempotent fn check(x);
        /// Adds one to a counter and returns it: an effect that must
        /// happen once per request (the outbox test).
        4 Irreversible fn bump();
        /// Returns `x`, but panics on 13: a request that crashes the cell
        /// every time, whoever sends it (the quarantine test, 0.1.1).
        5 Idempotent fn poison(x);
    }
}

rt::interface! {
    /// Runs `pinger`'s measurement on request (from the shell's `bench`),
    /// so that it happens while the rest of the system is idle.
    pub trait Bench, client BenchClient, serve serve_bench {
        /// Makes `calls` calls to the ping cell; returns cycles per call.
        1 Idempotent fn remote(calls);
        /// The same calls to a `Ping` inside the measuring cell.
        2 Idempotent fn local(calls);
        /// Crashes the measuring cell (for kernel-undo tests).
        3 Irreversible fn crash();
        /// Asks the ping cell to crash; returns the error the call got
        /// (`err::RESTARTED` if the ping cell crashed and was recovered).
        4 Irreversible fn crash_server();
        /// Asks the ping cell to check its bit counting on `x`
        /// (`Ping::check`); returns what it returned, or the error the
        /// call got (`err::QUARANTINED` if it crashed the ping cell on
        /// every try).
        5 Irreversible fn check(x);
        /// Calls `Ping::bump`, then crashes the measuring cell unless this
        /// is a replay; returns what `bump` returned. With the pinger's
        /// outbox the replay does not bump again (`rt::outbox`).
        6 Irreversible fn logged();
        /// Calls `Ping::bump` `n` times, then crashes the measuring cell
        /// unless this is a replay; returns the last count. More calls
        /// than the outbox log holds fail with `err::OUTBOX_FULL` at the
        /// first that does not fit, which is not sent (0.1.1).
        7 Irreversible fn logged_many(n);
        /// Calls `Ping::poison(x)`; returns what it returned, or the
        /// error the call got.
        8 Idempotent fn poison(x);
    }
}

rt::interface! {
    /// The pager (Phase 7): backs a client's paged window
    /// (`rt::cell::PAGED_BASE`) with a few resident frames and a store,
    /// mapping pages in as the client faults on them and reclaiming frames
    /// when they run out. The client first attaches its address space.
    pub trait Pager, client PagerClient, serve serve_pager {
        /// Empties the window, makes it `pages` long and reclaims with
        /// `policy` ([`pager::FIFO`] or [`pager::ECS`]) from now on.
        1 Irreversible fn reset(policy, pages);
        /// One counter since the last reset (`pager::FAULTS`, …).
        2 Idempotent fn stat(which);
    }
}

/// Constants of the `Pager` interface.
pub mod pager {
    /// First in, first out, without looking at page use: the baseline.
    pub const FIFO: u64 = 0;
    /// The ECS reclaim systems: age pages by their accessed bits, evict
    /// the oldest, prefer clean ones, write back only dirty ones.
    pub const ECS: u64 = 1;
    pub const FAULTS: u64 = 0;
    pub const WRITEBACKS: u64 = 1;
    /// Cycles the pager spent handling faults.
    pub const CYCLES: u64 = 2;
    /// Faults that evicted a page.
    pub const EVICTIONS: u64 = 3;
    /// Frames the pager keeps resident, and the longest window it backs.
    pub const RESIDENT: u64 = 32;
    pub const MAX_PAGES: u64 = 128;

    pub const fn policy_name(p: u64) -> &'static str {
        match p {
            FIFO => "fifo",
            ECS => "ecs",
            _ => "?",
        }
    }
}

rt::interface! {
    /// A workload under memory pressure (Phase 7), run by the shell's
    /// `reclaim`: it touches more pages than the pager keeps resident.
    pub trait Pressure, client PressureClient, serve serve_pressure {
        /// Runs the access pattern for `rounds` rounds with the pager on
        /// `policy`; returns the page faults (stalls) it suffered.
        1 Irreversible fn run(policy, rounds);
    }
}

rt::interface! {
    /// A small key-value store kept in blocks of a `Block` device (Phase
    /// 8's storage path: shell → store → ramdisk).
    pub trait Store, client StoreClient, serve serve_store {
        /// Stores `value` under `key` (a read and a write of one block).
        1 Replayable fn put(key, value);
        /// The value under `key`, or `err::NOT_FOUND`.
        2 Idempotent fn get(key);
        /// Puts and gets `ops` keys through the block device cell; returns
        /// cycles per operation.
        3 Idempotent fn bench(ops);
        /// The same with a block device inside this cell (the same code,
        /// compiled as one cell: the monolithic reference).
        4 Idempotent fn local(ops);
        /// Test builds only (`planted-bug`): a store at `addr` that the
        /// compiler does not bounds-check, as a miscompiled access would
        /// be. Otherwise `err::UNSUPPORTED`.
        5 Irreversible fn stray(addr);
        /// Calls `Ping::poison(x)`, if this cell uses a ping cell: a
        /// second client for the quarantine test. Returns what it
        /// returned, or the error the call got.
        6 Idempotent fn poison(x);
    }
}

rt::interface! {
    /// Accessibility (0.2.0): cells show what is on their screen as a
    /// tree of nodes ([`access`]), and an assistive cell (a screen
    /// reader, `assistive=yes`) reads every tree and asks for actions on
    /// it. Trees and actions travel in the caller's attached frame; a
    /// caller may also attach its notification, which the service
    /// signals when there is something for it: an action for a cell that
    /// shows a tree, a changed tree for an assistive cell.
    pub trait Access, client AccessClient, serve serve_access {
        /// Shows the caller's tree: `len` bytes of nodes from the start
        /// of the frame (at most [`access::TREE_MAX`]). 0 takes it down.
        1 Replayable fn publish(len);
        /// The next action asked of the caller: its node id and any value
        /// go to the action area; returns the kind ([`access::action`]),
        /// or `NOT_FOUND`.
        2 Replayable fn action();
        /// Assistive cells only: the `index`th tree shown (from 0) into
        /// the frame, its cell's name at [`access::NAME`]. Returns
        /// `len | handle << 16 | system << 24` (`system`: 1 unless the
        /// cell is an app), or `NOT_FOUND` past the last.
        3 Idempotent fn tree(index);
        /// Assistive cells only: asks the cell whose tree has `handle` to
        /// do `kind` on node `node`; a value for it is in the action
        /// area.
        4 Replayable fn act(handle, node, kind);
    }
}

/// The wire format of the [`Access`] interface: a tree is a list of
/// nodes in depth-first order, each a 22-byte header (id, role, flags,
/// depth, label and value lengths, bounds in window pixels) followed by
/// its label and value (UTF-8, cut to [`access::LABEL_MAX`] and
/// [`access::VALUE_MAX`] bytes). There are no child lists: a node's
/// children are the nodes after it one level deeper.
pub mod access {
    /// Bytes of the frame a tree may take.
    pub const TREE_MAX: usize = 3584;
    /// Where an action's node id (8 bytes), value length (2) and value
    /// go: after the tree.
    pub const ACTION: usize = TREE_MAX;
    /// Where `tree` puts the name of the cell (16 bytes).
    pub const NAME: usize = TREE_MAX;
    pub const LABEL_MAX: usize = 255;
    /// The most value bytes in a node (longer text is cut), or in an
    /// action.
    pub const VALUE_MAX: usize = 480;
    const HEADER: usize = 22;

    /// What a node is.
    pub mod role {
        pub const OTHER: u8 = 0;
        pub const WINDOW: u8 = 1;
        pub const BUTTON: u8 = 2;
        pub const TEXT_INPUT: u8 = 3;
        pub const LIST: u8 = 4;
        pub const LIST_ITEM: u8 = 5;
        pub const LABEL: u8 = 6;
        pub const CHECK_BOX: u8 = 7;
        pub const GROUP: u8 = 8;
    }

    pub mod flag {
        pub const FOCUSED: u8 = 1;
        pub const SELECTED: u8 = 2;
        pub const DISABLED: u8 = 4;
        pub const CHECKED: u8 = 8;
        pub const MULTILINE: u8 = 16;
    }

    /// What an assistive cell asks for.
    pub mod action {
        /// Press it (a button), choose it (a list item).
        pub const CLICK: u64 = 1;
        pub const FOCUS: u64 = 2;
        /// Replace its text with the value.
        pub const SET_VALUE: u64 = 3;
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Node<'a> {
        pub id: u64,
        pub role: u8,
        pub flags: u8,
        pub depth: u8,
        /// x, y, width, height.
        pub bounds: [i16; 4],
        pub label: &'a str,
        pub value: &'a str,
    }

    impl Node<'_> {
        pub fn role_name(&self) -> &'static str {
            match self.role {
                role::WINDOW => "window",
                role::BUTTON => "button",
                role::TEXT_INPUT => "text field",
                role::LIST => "list",
                role::LIST_ITEM => "list item",
                role::LABEL => "label",
                role::CHECK_BOX => "check box",
                role::GROUP => "group",
                _ => "other",
            }
        }
    }

    /// The longest prefix of `s` that is at most `max` bytes and whole
    /// characters.
    pub fn cut(s: &str, max: usize) -> &str {
        if s.len() <= max {
            return s;
        }
        let mut n = max;
        while !s.is_char_boundary(n) {
            n -= 1;
        }
        &s[..n]
    }

    /// Writes nodes into a buffer, dropping those that do not fit.
    pub struct Writer<'a> {
        buf: &'a mut [u8],
        len: usize,
        /// Nodes dropped for want of room.
        pub dropped: usize,
    }

    impl<'a> Writer<'a> {
        pub fn new(buf: &'a mut [u8]) -> Self {
            let n = buf.len().min(TREE_MAX);
            Writer { buf: &mut buf[..n], len: 0, dropped: 0 }
        }

        pub fn push(&mut self, n: &Node) {
            let label = cut(n.label, LABEL_MAX);
            let value = cut(n.value, VALUE_MAX);
            let end = self.len + HEADER + label.len() + value.len();
            if end > self.buf.len() {
                self.dropped += 1;
                return;
            }
            let b = &mut self.buf[self.len..end];
            b[0..8].copy_from_slice(&n.id.to_le_bytes());
            b[8] = n.role;
            b[9] = n.flags;
            b[10] = n.depth;
            b[11] = label.len() as u8;
            b[12..14].copy_from_slice(&(value.len() as u16).to_le_bytes());
            for (k, v) in n.bounds.iter().enumerate() {
                b[14 + 2 * k..16 + 2 * k].copy_from_slice(&v.to_le_bytes());
            }
            b[HEADER..HEADER + label.len()].copy_from_slice(label.as_bytes());
            b[HEADER + label.len()..].copy_from_slice(value.as_bytes());
            self.len = end;
        }

        /// Bytes written.
        pub fn len(&self) -> usize {
            self.len
        }

        pub fn is_empty(&self) -> bool {
            self.len == 0
        }
    }

    /// The nodes of a tree, in order; stops at the first malformed one.
    pub fn nodes(buf: &[u8]) -> Nodes<'_> {
        Nodes { buf, at: 0 }
    }

    pub struct Nodes<'a> {
        buf: &'a [u8],
        at: usize,
    }

    impl<'a> Iterator for Nodes<'a> {
        type Item = Node<'a>;
        fn next(&mut self) -> Option<Node<'a>> {
            let b = self.buf.get(self.at..)?;
            let h = b.get(..HEADER)?;
            let ll = usize::from(h[11]);
            let vl = usize::from(u16::from_le_bytes([h[12], h[13]]));
            let text = b.get(HEADER..HEADER + ll + vl)?;
            let label = core::str::from_utf8(&text[..ll]).ok()?;
            let value = core::str::from_utf8(&text[ll..]).ok()?;
            let mut bounds = [0i16; 4];
            for (k, v) in bounds.iter_mut().enumerate() {
                *v = i16::from_le_bytes([h[14 + 2 * k], h[15 + 2 * k]]);
            }
            let id = u64::from_le_bytes(h[0..8].try_into().ok()?);
            self.at += HEADER + ll + vl;
            Some(Node { id, role: h[8], flags: h[9], depth: h[10], bounds, label, value })
        }
    }

    /// Writes an action's node and value into the action area of `frame`.
    pub fn put_action(frame: &mut [u8], node: u64, value: &str) {
        let v = cut(value, VALUE_MAX);
        frame[ACTION..ACTION + 8].copy_from_slice(&node.to_le_bytes());
        frame[ACTION + 8..ACTION + 10].copy_from_slice(&(v.len() as u16).to_le_bytes());
        frame[ACTION + 10..ACTION + 10 + v.len()].copy_from_slice(v.as_bytes());
    }

    /// An action's node and value, from the action area of `frame`.
    pub fn get_action(frame: &[u8]) -> (u64, &str) {
        let node = u64::from_le_bytes(frame[ACTION..ACTION + 8].try_into().unwrap_or([0; 8]));
        let n = usize::from(u16::from_le_bytes([frame[ACTION + 8], frame[ACTION + 9]])).min(VALUE_MAX);
        (node, core::str::from_utf8(&frame[ACTION + 10..ACTION + 10 + n]).unwrap_or(""))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn round_trip() {
            let mut buf = [0u8; 4096];
            let mut w = Writer::new(&mut buf);
            let a = Node { id: 7, role: role::WINDOW, depth: 0, label: "Notes", ..Node::default() };
            let b = Node {
                id: u64::MAX,
                role: role::TEXT_INPUT,
                flags: flag::FOCUSED,
                depth: 1,
                bounds: [1, -2, 300, 40],
                label: "",
                value: "héllo",
            };
            w.push(&a);
            w.push(&b);
            let n = w.len();
            let got: [Node; 2] = {
                let mut it = nodes(&buf[..n]);
                [it.next().unwrap(), it.next().unwrap()]
            };
            assert_eq!(got, [a, b]);
            assert!(nodes(&buf[..n]).nth(2).is_none());
            // A cut in the middle of a node ends the list.
            assert_eq!(nodes(&buf[..n - 1]).count(), 1);
        }

        #[test]
        fn long_text_is_cut_and_full_trees_drop_nodes() {
            let long = "é".repeat(400); // 800 bytes
            assert_eq!(cut(&long, 5), "éé");
            let mut buf = [0u8; 4096];
            let mut w = Writer::new(&mut buf);
            for i in 0..20 {
                w.push(&Node { id: i, value: &long, ..Node::default() });
            }
            assert!(w.len() <= TREE_MAX && w.dropped > 0);
            let n = w.len();
            assert!(nodes(&buf[..n]).all(|x| x.value.len() == VALUE_MAX));
        }

        #[test]
        fn actions() {
            let mut f = [0u8; 4096];
            put_action(&mut f, 42, "reader.txt");
            assert_eq!(get_action(&f), (42, "reader.txt"));
        }
    }
}

rt::interface! {
    /// Settings (stage D5, 0.2.0): small `key=value` stores kept by the
    /// settings service. Each app has its own (`settings::OWN`), found by
    /// the badge on its messages, which no other app can read; the
    /// system's (`settings::SYSTEM`: appearance, read by every app's
    /// platform layer when it starts) anyone may read and only an app
    /// that declares `syssettings=yes` (the Settings app) may change. The
    /// key is at [`settings::KEY`], the value at [`settings::VALUE`] of
    /// the caller's frame.
    pub trait Settings, client SettingsClient, serve serve_settings {
        /// The value of the key (`key_len` bytes) into the value area;
        /// returns its length, or `NOT_FOUND`.
        1 Idempotent fn get(scope, key_len);
        /// Sets the key to `value_len` bytes from the value area, and
        /// writes the store to disk.
        2 Replayable fn set(scope, key_len, value_len);
        /// Removes the key (no error if it is not there).
        3 Replayable fn remove(scope, key_len);
    }
}

/// Constants of the `Settings` interface.
pub mod settings {
    /// The caller's own settings.
    pub const OWN: u64 = 0;
    /// The system's settings (appearance).
    pub const SYSTEM: u64 = 1;
    /// Where the key goes in the frame, and its longest length: ASCII
    /// letters, digits, `-`, `_` and `.`.
    pub const KEY: usize = 0;
    pub const KEY_MAX: usize = 64;
    /// Where the value goes, and its longest length (any UTF-8 without a
    /// line break).
    pub const VALUE: usize = 64;
    pub const VALUE_MAX: usize = 1024;
    /// Most bytes one store holds on disk.
    pub const STORE_MAX: usize = 3072;

    /// Keys of the system's settings.
    pub mod system {
        /// `light` or `dark`.
        pub const THEME: &str = "theme";
        /// Body text size in points, `11` to `18`.
        pub const TEXT_SIZE: &str = "text-size";
    }

    pub fn valid_key(k: &[u8]) -> bool {
        !k.is_empty() && k.len() <= KEY_MAX && k.iter().all(|&c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
    }

    pub fn valid_value(v: &[u8]) -> bool {
        v.len() <= VALUE_MAX && !v.contains(&b'\n') && core::str::from_utf8(v).is_ok()
    }

    /// The value of `key` in a store (`key=value` lines).
    pub fn lookup<'a>(store: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
        store.split(|&b| b == b'\n').find_map(|l| l.strip_prefix(key)?.strip_prefix(b"="))
    }

    /// Rewrites a store with `key` set to `value` (or removed, for
    /// `None`) into `out`; the new length, or `None` if it does not fit.
    pub fn update(store: &[u8], key: &[u8], value: Option<&[u8]>, out: &mut [u8]) -> Option<usize> {
        let mut n = 0;
        let mut put = |b: &[u8], n: &mut usize| -> Option<()> {
            out.get_mut(*n..*n + b.len())?.copy_from_slice(b);
            *n += b.len();
            Some(())
        };
        for l in store.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
            if l.strip_prefix(key).is_some_and(|r| r.starts_with(b"=")) {
                continue;
            }
            put(l, &mut n)?;
            put(b"\n", &mut n)?;
        }
        if let Some(v) = value {
            put(key, &mut n)?;
            put(b"=", &mut n)?;
            put(v, &mut n)?;
            put(b"\n", &mut n)?;
        }
        (n <= STORE_MAX).then_some(n)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn stores() {
            let mut a = [0u8; 4096];
            let n = update(b"", b"theme", Some(b"dark"), &mut a).unwrap();
            assert_eq!(&a[..n], b"theme=dark\n");
            let mut b = [0u8; 4096];
            let m = update(&a[..n], b"text-size", Some(b"15"), &mut b).unwrap();
            assert_eq!(lookup(&b[..m], b"theme"), Some(&b"dark"[..]));
            assert_eq!(lookup(&b[..m], b"text-size"), Some(&b"15"[..]));
            assert_eq!(lookup(&b[..m], b"text"), None);
            let n = update(&b[..m], b"theme", None, &mut a).unwrap();
            assert_eq!(&a[..n], b"text-size=15\n");
            assert!(valid_key(b"a.b-c_1") && !valid_key(b"a=b") && !valid_key(b""));
            assert!(valid_value("é".as_bytes()) && !valid_value(b"a\nb"));
        }
    }
}
