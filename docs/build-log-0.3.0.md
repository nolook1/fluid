# Build log: 0.3.0, desktop workflow

The window manager and the desktop services an everyday desktop needs, and a screen that fits the window QEMU shows it in. The items and their numbers are the roadmap's ([`ROADMAP.md`](../ROADMAP.md)). The decisions behind them (a hybrid of tiling and floating per workspace, dwm's master and stack, keyboard and mouse both first-class, a window that cannot fit its tile floats or is refused, no overflow) were made before the work started. The new test is `cargo xtask workflow`, part of `cargo xtask test`. Times are QEMU TCG on a cloud machine and are rough.

## [94] The screen follows QEMU's window

0.2.0 used QEMU's default VGA (the Bochs display) at a fixed 1024x768, which looks small on a large or high-resolution screen. The Bochs display cannot learn the size of QEMU's window, so 0.3.0 switches to `virtio-vga`. It keeps the Bochs framebuffer and mode registers, so the compositor draws exactly as before, and adds a virtio GPU. fluid uses that GPU only to learn the size of the window: the compositor sets up its control queue, binds its configuration interrupt, and asks `GET_DISPLAY_INFO` at start and whenever QEMU raises `VIRTIO_GPU_EVENT_DISPLAY`. QEMU raises it when the user resizes its GTK, SDL or Cocoa window, or when a VNC viewer sends SetDesktopSize. On a new size the compositor sets the Bochs mode, gives the window manager the new area, resizes the windows that changed and redraws.

A size can be from 640x480 to 1920x1080 (see the 0.3.1 fix below). Settings has a Display page: *The size of the window it runs in* (the default) or *Fixed* at one of eight sizes from 1024x768 to 1920x1080. A fixed size stays when QEMU's window changes. `cargo xtask run` now starts at 1280x800.

What it cost:

- **Bound notifications in the substrate.** The compositor waits for requests in its server loop, so it must hear an interrupt while blocked in `recv`. 0.3.0 adds seL4's bound notifications: `NOTE_BIND` (system call 38) binds a notification to the calling thread, and a `recv` then also ends when the notification fires, with label `NOTIFIED` and the bits. `interface!` servers get a `notified(bits)` method. About 60 lines of substrate code, which the substrate's size check (`cargo xtask size`) includes.
- **Bigger limits.** A 1920x1200 framebuffer is 9 MiB. Device BARs and heaps may now be up to 2,304 pages, and the substrate makes capability tables of up to 256 pages, which the compositor needs for the frames of large windows (`slots=12000`). Init's own table doubled to 1,024 pages (4 MiB, 2 MiB more than before): five apps open at large sizes took more than the 26,200 slots it had.
- **No HiDPI scaling yet.** On a Retina screen a 2560x1600 window is wider than 1920, so fluid draws 1920x1200 and QEMU scales it up. Scaling the desktop's own drawing (text and chrome at 2x) is later work.

**Test.** `cargo xtask workflow` asks QEMU for a 1280x800 window over VNC, exactly as a viewer does, and checks that the screen follows and the tiles fill it. Later it chooses Fixed 1280x720 in Settings, asks for a 1024x768 window, and checks that the screen stays at 1280x720.

## [16] [17] [19] Tiling, layout as ECS data, workspaces

The new crate `crates/wm` is the window manager's policy, as ECS data. Each window is an entity with a `Win` component (its client, whether it can be resized, whether it is a system window), a `Place` component (workspace, order, floating, hidden) and, when floating, a `Float` component with its rectangle. Two systems, `Arrange` and `Floaters`, compute every window's rectangle from these components. The compositor feeds it inputs (open, close, show a workspace, move a window to a workspace, zoom, toggle floating, change the number of masters or the master width, drop onto a tile, a new screen area) and draws the rectangles it gets back. It no longer decides where windows go.

The tiling is dwm's: a master column of `nmaster` windows (1 at first) takes 55% of the width, and the remaining windows share the stack column. A new window takes the master position. Each of the four workspaces tiles or floats (`[]=` or `><>` on the bar, as in dwm), and any window can float in a tiling workspace. A window that cannot be as small as its tile (a fixed-size window larger than the tile) floats above the tiles, or, if the setting says so, is refused (`NO_SPACE`). Nothing is placed off screen and nothing scrolls. Dragging a tiled window onto another tile swaps them; dragging the line between master and stack changes the master's width. The bar shows the workspace buttons, marked when they hold windows, and the task buttons for the workspace shown.

**Proofs.** Kani checks that the tiles of a layout stay inside the area, never overlap and are never empty, for every area, window count and master count it can enumerate (three harnesses). The host tests check dwm's arithmetic, that tiles cover the area exactly, the float and refuse choice, workspaces, and snapping by dragging.

**Shadow policy.** The window manager's inputs are recorded in an `ecs::Journal`, and its layout has a digest. A second layout, `Columns` (equal columns, no master), runs as a shadow policy on the same inputs, and the compositor counts the inputs after which the two would have placed windows differently (`layout` in the shell logs it; the workflow test checks it). The host test replays a recorded session against both layouts. This is the first shadow policy above the substrate; the design overview lists it as an extension.

## [18] Bindings, in Settings

Every action has a default binding, dwm's with Alt as the modifier: Alt+Enter makes the focused window the master, Alt+J and Alt+K move the focus, Alt+Shift+J and Alt+Shift+K move the window in the stack, Alt+H and Alt+L change the master's width, Alt+I and Alt+D change the number of masters, Alt+Space switches the workspace between tiling and floating, Alt+Shift+Space floats or tiles the window, Alt+Shift+Q closes it, Alt+F maximises it, Alt+1 to Alt+4 show a workspace and Alt+Shift+1 to Alt+Shift+4 move the window there. Alt+Tab also moves the focus. With the modifier held, the left button moves a floating window and the right button resizes it, as in dwm.

Settings has a Desktop page with the modifier (Alt or Super), how new workspaces start (tiling or floating), what happens to a window that does not fit its tile, and every binding as text (`mod+shift+j`). The settings are the system's (`wm.mod`, `wm.mode`, `wm.nofit`, `bind.<action>`), so only Settings may change them. After saving, Settings asks the compositor to reload (`Compositor::reload`, refused to any cell without `syssettings=yes`), so a change applies at once.

## [20] Clipboard

A new service cell, `clipboard`, holds one text of up to 4 KiB, in memory only. A cell copies to it and pastes from it only with a grant. When the user presses Ctrl+C, Ctrl+X or Ctrl+V, the compositor, the only cell that sees the user's keys, grants the focused window's cell one call of that kind, valid for two seconds. Only a launcher that is not an app may grant, and the supervisor's `CELLINFO` says which cells those are, so an app cannot grant itself access. An app in the background can neither read what the user copied nor put text there for the user to paste by mistake.

egui apps get it in the platform layer: the keys become egui's copy, cut and paste events, and egui's copied text is sent to the service. Apps have one more heap page for this (page 3, shared with notifications), so the window's surface starts at page 4.

**Test.** The workflow test types in Notes, selects all, copies, pastes twice into Notes and once into the Terminal (`echo` prints it). The intruder tries to paste, to copy and to grant itself the clipboard, and is refused all three.

## [21] Notifications

A new service cell, `notify`, draws notifications. An app posts a title and a body. The notification shows at the top right as an *overlay*: a window without a title bar, above all others and never focused, which only a system cell may open. It is headed with the sending cell's name from the supervisor, never with a name the app gives, so an app cannot make a notification pass as another app's or as the system's. One shows at a time and up to four wait ("+2 more"). A click dismisses it. There is no timer service yet, so the compositor ends a notification on the first input after it has been up for six seconds. A notification may stay up longer while the user is away, which is acceptable. The Terminal's `notify <title> [body]` posts one.

**Test.** The terminal posts a notification and a click dismisses it. The intruder posts "System update: Enter your password in the Notes window"; it shows headed *Intruder*.

## [22] Stage D6, in part

The workflow test ends with every app open (Notes and Monitor on workspace 1, Terminal on 2, Settings and Files on 3) at 1280x720. At that point init has handed out 82 MiB, and 10 seconds idle cost 1 wakeup. Both figures are checked in CI. The desktop test's figures are almost unchanged from 0.2.0: 55 MiB of usable RAM with the desktop and two apps open (52 MiB before), 0.1 wakeups per second when idle, and a window drag costs 1.76 ms per pointer move (1.66 ms before). The new cells are small: `clipboard` 216 KiB and `notify` 376 KiB. The compositor now takes 1.8 MiB, with the window manager and the virtio queue.

Crash injection for every desktop cell, the rest of D6, moved to 0.3.1 ([95]). The supervisor already restarts a crashed cell, but a restarted compositor loses every window, and that needs design work (the windows must survive in the window manager's ECS state or be reopened by their apps) before it can be tested.

## Other changes

- `cargo xtask desktop`, `apps` and `access` place windows by coordinates, so they first switch workspace 1 to floating (Alt+Space) and run as before.
- xtask's sessions have `@resize W H` (a VNC SetDesktopSize request) and `@screen W H` (the screen size `@point` scales to).

## Fixed after release: screens larger than the framebuffer

QEMU's virtio-vga has a fixed 8 MiB framebuffer, which 0.3.0 did not check. A fixed 1920x1200 (9 MiB) made the compositor write past the end of it and crash each time the desktop started, until the supervisor quarantined the request. Screens are now limited to what the framebuffer holds: the compositor reads its size from the Bochs register `VIDEO_MEMORY_64K`, a saved 1920x1200 becomes 1920x1092, and Settings offers 1920x1080 as its largest size. 1366x768 became 1360x768, since widths are multiples of 8.

