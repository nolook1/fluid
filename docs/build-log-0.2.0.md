# Build log: 0.2.0, app platform

Apps move to egui. The items and their numbers are the roadmap's ([`ROADMAP.md`](../ROADMAP.md)). The decisions behind them (egui with AccessKit, egui's own text instead of cosmic-text for now, a `std` port for app cells, only system fonts for apps, egui kept out of system UI) are in the design overview, *Desktop and graphics*. The new tests are `cargo xtask apps` and `cargo xtask access`, both part of `cargo xtask test`; `cargo xtask desktop` now drives the egui apps. Times are QEMU TCG on a cloud machine and are rough.

## [8] std for app cells

egui needs `std`. Rather than patch egui, fluid now has a small `std` port: `std-fluid/std.patch` adds `target_os = "fluid"` to the pinned toolchain's `std` (1.97.0), and `cargo xtask build` copies the `rust-src` sources, applies the patch and builds `std` with `-Zbuild-std` for a new target, `fluid-app` (`std-fluid/fluid-app.json`). The platform layer is about 150 lines. It calls seven functions the app runtime (`crates/apps`) provides: allocation (three), the log, a monotonic clock from the TSC, random bytes (not for secrets) and exit. Threads, files, sockets, environment variables and `SystemTime` return "unsupported": egui needs none of them. `thread_local!` uses the no-threads implementation.

Two things needed changes below the app layer:

- **SSE.** egui's glyph rasteriser (`vello_cpu`, through `epaint`) does not build for a soft-float target (LLVM cannot split its vector types), so app cells are built with SSE and the substrate now saves FPU state. A thread configured with `THREAD_FPU` gets a 512-byte FXSAVE area; on every switch to or from such a thread the substrate saves and restores it eagerly. Every other thread runs with clean registers and CR0.TS set, so an FPU instruction in a system cell faults instead of reading another thread's state (no lazy switching, so no LazyFP-style leak). Cells ask with `fpu=yes`. System cells stay soft-float.
- **Memory.** egui allocates as it goes, so an app gets an *arena* (`arena=N`, up to 4096 pages at `ARENA_BASE`): pages the supervisor lends from the same pool as `grow=` when the allocator asks, and takes back when the app stops. The allocator (`crates/apps/src/alloc.rs`) has size classes up to 1 KiB and first-fit page runs above, and grows the arena 16 pages at a time. The app's 256 KiB stack sits at the bottom of the arena (a native cell's own stack is 64 KiB; egui wants more). Apps still have no untyped memory: the arena is the supervisor's, mapped page by page.

Fonts are not compiled into each app: `fonts=yes` maps the system's three DejaVu fonts read-only from init's image into the app's address space, so every app shares one copy (it saved 2.4 MB per app).

## [9] egui in app cells

`crates/apps/src/platform.rs` runs egui in a window. It sleeps on the cell's notification until the compositor has an event (or the accessibility service an action), turns events into egui input, runs the app's UI, tessellates, draws with a software rasteriser of our own (`render.rs`: scanline triangles, premultiplied blending, nearest-texel sampling) into a back buffer, and copies to the window and presents only the rows and columns that changed. egui gets another frame at once only when it asks for one with no delay, and at most three in a row without input. Animations and the blinking caret are off, because there is no timer service to wake an app later: a repaint egui wants after a delay waits for the next event. Idle wakeups with the desktop and two apps open are unchanged: 1 in 10 seconds.

## [10] Accessibility

A new cell, `access`, serves the `Access` interface. A cell publishes a tree: nodes in depth-first order, each with an id, a role (window, button, text field, list, list item, label, check box, group), flags (focused, selected, disabled, checked, multiline), depth, bounds, a label and a value (`interfaces::access`, host-tested). It takes actions from the service: click, focus, set value. Only a cell whose manifest says `assistive=yes` may read the trees and act on them; the supervisor tells the service by a new `CELLINFO` bit and refuses `assistive=yes` in an app manifest (counted with `launcher=` in the rule Kani checks, since both are authority over other cells). Clients attach their notification, which the service signals when an action waits for an app or a tree changed for a screen reader, so neither polls.

egui apps: the platform turns on AccessKit in egui, converts the tree egui sends after each frame (text runs and unnamed containers left out) and publishes it when it changed. Actions become AccessKit action requests, which egui's widgets handle as their own: a click presses a button, a value replaces a text field's text.

## [11] The apps, and system UI

Notes, Files, Monitor and Terminal are rewritten on egui (`crates/apps/src/bin`), with the same features and log lines as before. The Terminal's `ush` became ordinary `std` Rust. Notes now keeps its handle when the user picks the same file again (it closed the handle the documents service had just returned, so reopening a file it had saved failed).

System UI keeps the in-house toolkit: the compositor's chrome and top bar and the documents service's file picker. The picker publishes its own tree (title, folder, list rows with sizes, the name field, its buttons) and takes actions from the service, waking on the same notification as its window events. There are no permission prompts yet, so there was nothing else to export.

**Test.** `cargo xtask access` builds with a test-only screen reader, `reader` (`assistive=yes`, started only in builds with init's `test-apps`). The user types "reader test" into Notes. The reader sees it in Notes' tree, presses Notes' Save, reads the picker's tree aloud (to the log), types `reader.txt` into its Name field, presses its Save, waits for Notes to say Saved, presses Clear, presses Open, chooses `reader.txt` in the picker's list, presses Open, and checks the text is back. The test checks the log and that `home/reader.txt` on the disk holds the text. The hostile test app now also tries to read other windows' trees and to press their buttons, and is refused.

## [12] Settings

A new service cell, `prefs`, serves `Settings`: small `key=value` stores, one file each in the file system. An app's own store is `settings/<its name>`, found by its badge; the system's (`settings/system`: theme and text size) any app may read and only an app declaring `syssettings=yes` may change (a new `CELLINFO` bit). The stores are outside `home/`, so no app reaches them through the documents service.

The Settings app (stage D5) sets the theme (light or dark) and the text size, and has an About page (version, memory in use, cells running). It remembers which page was open in its own store. Apps read the appearance when they start; an app already open keeps its look until it is opened again, since there is no change notification yet.

**Test.** `cargo xtask apps` opens Settings first, chooses Dark and the About page, then opens Notes, Monitor, Files and Terminal (each logs that it starts dark), and checks `settings/system` and `settings/settings` on the disk.

## [13] Launcher entries

The launcher already listed the `app=yes`, `start=demand` cells the supervisor reported, but labelled them by capitalising the cell's name. A manifest now gives its label with `title=` (up to 16 bytes), and `APPS` returns both the name (for `LAUNCH`) and the title. Settings appeared on the top bar with no change to the compositor beyond that.

## [14] What egui costs per app

Against the 0.1.1 apps (in-house toolkit, `no_std`), both measured in the same QEMU setup with `cargo xtask desktop` and `cargo xtask apps`:

| | 0.1.1 (in-house) | 0.2.0 (egui) |
| --- | --- | --- |
| Loaded code and data per app | 60–134 KB | 2.52–2.61 MB |
| Memory per open app (supervisor's count) | Notes 1140, Monitor 636, Files 1320, Terminal 1380 KiB | Notes 3680, Monitor 3092, Files 3840, Terminal 3844 KiB |
| Of that, egui's heap after the first frame | | 0.9–1.6 MiB (arena 1.8–2.5 MiB) |
| Start on demand (supervisor loads the cell) | 1.1–2.1 ms | 7.3–9.0 ms |
| First frame drawn, from `main` | not logged | 120–145 ms |
| Usable RAM in use, desktop test | 27 MiB | 52 MiB |
| Substrate boot image | 8960 KiB | 25896 KiB |
| Idle wakeups, desktop and two apps open | 0.1 per second | 0.1 per second |
| Composing per pointer move while dragging | 1.99 ms | 2.07 ms |

What these say:

- **Code size is the big cost.** Each app links its own copy of egui, epaint, AccessKit and the glyph rasteriser, about 2.5 MB, and there is no code sharing between cells yet. Five apps put about 13 MB in the boot image. Sharing read-only code between app cells, as the fonts are now shared, would bring this to one copy; it fits the design (code pages are read-only and the substrate already maps frames into several spaces), but loading would need position-independent code or a fixed address per library. Not done in this release.
- **RAM per open app is 2.5–3 times higher**, mostly the code above plus egui's heap. The design's estimate ("a few MB each, unmeasured") holds: 3–3.8 MiB.
- **The first frame is slow in QEMU TCG** (about 125 ms; about 1 ms on the host). It is egui's first layout, font atlas and tessellation, and our software rasteriser. Later frames were not timed separately.
- **Idle cost is unchanged**: egui repaints only on input.

## [15] README

The README says egui and AccessKit are the first third-party crates (59 crates with their dependencies), that they run only in app cells, and why that keeps them out of the trusted base. The design overview already said so; its risk entry now has the measured numbers.

## Fixes found along the way

- Init's capability table grew from 256 to 512 pages: with every egui app open, a slot per page of each app's image and arena ran it out, and apps failed to allocate.
- The substrate copied init's image byte by byte for every page of a segment, which is quadratic in the image's size; with the 22 MB image the boot appeared to hang. It now copies only each page's part.
- The substrate gave init its `Memory` block (the largest free run) before making the image's frames, which left the image only a 4 MiB reserve and the smaller runs; the 26 MB image ran out. The frames are now made first.
- An egui app that only got a resize (no input egui sees) went back to sleep without drawing, so the compositor never heard the new size.

## Still open after 0.2.0

- No code sharing between app cells (see [14]).
- `std` has no threads, files or sockets for apps; apps use the documents service for files.
- The accessibility service keeps one waiting action per cell, a newer one replacing it, and cuts long text to 480 bytes a node and trees to 3.5 KiB. If the service restarts, apps re-attach their frame but not their notification, so a screen reader's actions reach them only after their next event. The test reader logs what it reads; there is no speech output.
- Apps take the appearance when they start; Settings cannot yet tell open apps it changed.
- The settings service reads a store from disk on every `get`. Stores are at most 3 KiB.
- Every egui app parses the system fonts at runtime inside its own cell, as decided; a parser bug costs only that app.
