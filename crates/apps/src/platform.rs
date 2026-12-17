// SPDX-License-Identifier: MPL-2.0
//! egui in an app cell's window.
//!
//! [`run`] opens the window and loops: it sleeps on the window's
//! notification until the compositor has an event, turns the events into
//! egui input, runs the app's UI, draws egui's output with
//! [`crate::render`] into a back buffer, and copies to the window (and
//! presents) only the rows and columns that changed. When egui asks for
//! another frame at once (a layout that needs a second pass, a widget
//! that changed under the pointer) it gets one; nothing repaints on a
//! timer, so an app nobody touches never runs. Animations and the
//! blinking caret are off for the same reason, and because there is no
//! timer service to wake an app later: a repaint egui wants after a delay
//! is deferred to the next event.
//!
//! Accessibility: when the manifest uses `access?` and the service is
//! there, egui's AccessKit output is turned into the service's tree
//! format (`interfaces::access`) after each frame and published when it
//! changed; actions a screen reader asks for wake the app like an event
//! and reach egui as AccessKit action requests, so widgets handle them
//! as their own (a click, a new text value).

use crate::render::{Renderer, Target};
use cells::Shared;
use cells::window::{Event, MAX_PAGES, Window, pages_for};
use egui::accesskit::{self, Role, Toggled};
use egui::{Context, Key, Modifiers, PointerButton, Pos2, RawInput, Rect, Vec2, ViewportId};
use interfaces::access::{self as ax, Writer, flag, role};
use interfaces::{Access, AccessClient, Clipboard, ClipboardClient, Notify, NotifyClient};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Heap page shared with the documents service ([`crate::docs`]).
pub const DOCS_PAGE: u64 = 0;
/// Heap page shared with the accessibility service.
pub const ACCESS_PAGE: u64 = 1;
/// Heap page shared with the settings service ([`crate::prefs`]).
pub const SETTINGS_PAGE: u64 = 2;
/// Heap page shared with the clipboard and notification services, for
/// the text of a copy, a paste or a notification. Both read and write it
/// only during a call, and the app makes one call at a time.
pub const TEXT_PAGE: u64 = 3;
/// Where the window's surface starts.
const SURFACE: u64 = 4;

/// Heap pages an app with a resizable `w` x `h` window asks for (`heap=`):
/// the pages it shares with services, and its surface.
pub const fn heap_pages(w: u32, h: u32) -> u64 {
    SURFACE + pages_for(w, h)
}
/// Its `grow=`: the surface at the largest window.
pub const GROW_PAGES: u64 = SURFACE + MAX_PAGES;

/// The endpoint slot of service `name` in the cell's `uses=`.
pub fn uses_slot(name: &str) -> Option<u64> {
    let m = std::str::from_utf8(rt::cell::manifest()).ok()?;
    let uses = m.lines().find_map(|l| l.strip_prefix("uses="))?;
    let k = uses.split(',').position(|u| u.trim_end_matches('?') == name)?;
    Some(rt::cell::USES + k as u64)
}

/// The text page, as bytes.
fn text_page() -> &'static mut [u8] {
    Shared(rt::cell::heap(TEXT_PAGE)).bytes()
}

/// Posts a notification: `title` and `body`, under this app's name (the
/// system adds the name; the app cannot choose it). Needs `notify?` in
/// the manifest's `uses=`. Errors are the interface's (`rt::idl::err`).
pub fn notify(title: &str, body: &str) -> Result<(), u64> {
    use std::sync::atomic::{AtomicBool, Ordering};
    static ATTACHED: AtomicBool = AtomicBool::new(false);
    let mut n = NotifyClient::new(uses_slot("notify").ok_or(rt::idl::err::DENIED)?);
    if !ATTACHED.load(Ordering::Relaxed) {
        n.attach(rt::cell::HEAP_FRAMES + TEXT_PAGE)?;
        ATTACHED.store(true, Ordering::Relaxed);
    }
    let text = format!("{}\n{}", title.replace('\n', " "), body);
    let mut len = text.len().min(interfaces::notify::MAX);
    while !text.is_char_boundary(len) {
        len -= 1;
    }
    text_page()[..len].copy_from_slice(&text.as_bytes()[..len]);
    n.post(len as u64).map(|_| ())
}

/// What the app asks of the platform during a frame.
#[derive(Default)]
pub struct Control {
    exit: bool,
    close_requested: bool,
}

impl Control {
    /// Closes the window and ends the app after this frame.
    pub fn exit(&mut self) {
        self.exit = true;
    }
    /// The user pressed the window's close button (before this frame).
    /// Unless the app calls [`Control::keep_open`], it then exits.
    pub fn close_requested(&self) -> bool {
        self.close_requested
    }
    pub fn keep_open(&mut self) {
        self.close_requested = false;
    }
}

/// An app: its UI, built each frame.
pub trait App {
    fn ui(&mut self, ui: &mut egui::Ui, ctl: &mut Control);
}

impl<F: FnMut(&mut egui::Ui, &mut Control)> App for F {
    fn ui(&mut self, ui: &mut egui::Ui, ctl: &mut Control) {
        self(ui, ctl)
    }
}

/// The system's fonts, the only ones an app may use: DejaVu Sans (and
/// bold) and DejaVu Sans Mono from `assets/fonts`, the same files the
/// in-house toolkit rasterises at build time, mapped read-only from the
/// supervisor's one copy (`rt::fonts`, `fonts=yes`).
pub fn fonts() -> egui::FontDefinitions {
    let mut f = egui::FontDefinitions::empty();
    for (name, file) in ["sans", "sans-bold", "mono"].into_iter().zip(&rt::fonts::FILES) {
        f.font_data.insert(name.into(), Arc::new(egui::FontData::from_static(rt::fonts::get(file))));
    }
    f.families.insert(egui::FontFamily::Proportional, vec!["sans".into()]);
    f.families.insert(egui::FontFamily::Monospace, vec!["mono".into()]);
    f.families.insert(egui::FontFamily::Name("bold".into()), vec!["sans-bold".into()]);
    f
}

/// The look shared by every app: the system's light theme, no animation,
/// a steady caret.
/// The system's appearance, from the settings service when the app
/// starts (Settings changes it; apps open later follow).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Appearance {
    pub dark: bool,
    /// Body text size in points.
    pub text: f32,
}

impl Default for Appearance {
    fn default() -> Self {
        Appearance { dark: false, text: 13.0 }
    }
}

impl Appearance {
    pub fn load(p: &mut crate::prefs::Prefs) -> Appearance {
        use crate::prefs::{SYSTEM, system};
        let mut a =
            Appearance { dark: p.get(SYSTEM, system::THEME).as_deref() == Some("dark"), ..Appearance::default() };
        if let Some(t) = p.get(SYSTEM, system::TEXT_SIZE).and_then(|t| t.parse::<f32>().ok()) {
            a.text = t.clamp(11.0, 18.0);
        }
        a
    }

    /// Applies it to an egui context.
    pub fn apply(&self, ctx: &Context) {
        ctx.set_theme(if self.dark { egui::Theme::Dark } else { egui::Theme::Light });
        let t = self.text;
        ctx.all_styles_mut(|s| {
            use egui::{FontFamily::*, FontId, TextStyle};
            s.text_styles = [
                (TextStyle::Small, FontId::new(t - 2.0, Proportional)),
                (TextStyle::Body, FontId::new(t, Proportional)),
                (TextStyle::Button, FontId::new(t, Proportional)),
                (TextStyle::Heading, FontId::new(t + 7.0, Proportional)),
                (TextStyle::Monospace, FontId::new(t, Monospace)),
            ]
            .into();
        });
    }
}

fn style(ctx: &Context) {
    ctx.set_fonts(fonts());
    ctx.set_theme(egui::Theme::Light);
    ctx.all_styles_mut(|s| {
        s.animation_time = 0.0;
        s.visuals.text_cursor.blink = false;
        use egui::{FontFamily::*, FontId, TextStyle};
        s.text_styles = [
            (TextStyle::Small, FontId::new(11.0, Proportional)),
            (TextStyle::Body, FontId::new(13.0, Proportional)),
            (TextStyle::Button, FontId::new(13.0, Proportional)),
            (TextStyle::Heading, FontId::new(20.0, Proportional)),
            (TextStyle::Monospace, FontId::new(13.0, Monospace)),
        ]
        .into();
    });
    ctx.options_mut(|o| o.input_options.max_click_dist = 6.0);
}

/// evdev key codes (as virtio input reports them) to egui's keys.
fn key(code: u16) -> Option<Key> {
    const LETTERS: [(u16, Key); 26] = [
        (30, Key::A),
        (48, Key::B),
        (46, Key::C),
        (32, Key::D),
        (18, Key::E),
        (33, Key::F),
        (34, Key::G),
        (35, Key::H),
        (23, Key::I),
        (36, Key::J),
        (37, Key::K),
        (38, Key::L),
        (50, Key::M),
        (49, Key::N),
        (24, Key::O),
        (25, Key::P),
        (16, Key::Q),
        (19, Key::R),
        (31, Key::S),
        (20, Key::T),
        (22, Key::U),
        (47, Key::V),
        (17, Key::W),
        (45, Key::X),
        (21, Key::Y),
        (44, Key::Z),
    ];
    const DIGITS: [Key; 10] =
        [Key::Num1, Key::Num2, Key::Num3, Key::Num4, Key::Num5, Key::Num6, Key::Num7, Key::Num8, Key::Num9, Key::Num0];
    Some(match code {
        1 => Key::Escape,
        2..=11 => DIGITS[code as usize - 2],
        12 => Key::Minus,
        13 => Key::Equals,
        14 => Key::Backspace,
        15 => Key::Tab,
        28 | 96 => Key::Enter,
        57 => Key::Space,
        102 => Key::Home,
        103 => Key::ArrowUp,
        104 => Key::PageUp,
        105 => Key::ArrowLeft,
        106 => Key::ArrowRight,
        107 => Key::End,
        108 => Key::ArrowDown,
        109 => Key::PageDown,
        110 => Key::Insert,
        111 => Key::Delete,
        59..=68 => [Key::F1, Key::F2, Key::F3, Key::F4, Key::F5, Key::F6, Key::F7, Key::F8, Key::F9, Key::F10]
            [code as usize - 59],
        _ => return LETTERS.iter().find(|(c, _)| *c == code).map(|(_, k)| *k),
    })
}

fn modifiers(mods: u16) -> Modifiers {
    let ctrl = mods & cells::ui::key::CTRL != 0;
    Modifiers {
        alt: mods & cells::ui::key::ALT != 0,
        ctrl,
        shift: mods & cells::ui::key::SHIFT != 0,
        mac_cmd: false,
        command: ctrl,
    }
}

/// egui and its window.
pub struct Platform {
    pub win: Window,
    pub ctx: Context,
    renderer: Renderer,
    back: Vec<u32>,
    events: Vec<egui::Event>,
    modifiers: Modifiers,
    focused: bool,
    start: Instant,
    /// Frames since the last input, to stop a UI that keeps asking.
    streak: u32,
    /// Draw and present the whole window on the next frame.
    full: bool,
    /// The accessibility service, and the tree last shown to it.
    access: Option<AccessClient>,
    shown: Vec<u8>,
    title: String,
    /// The clipboard service, used only right after the user pressed
    /// Ctrl+C, Ctrl+X or Ctrl+V (the compositor grants each one call).
    clipboard: Option<ClipboardClient>,
}

impl Platform {
    /// Opens a resizable `w` x `h` window titled `title`. The manifest
    /// needs `heap=` [`heap_pages`], `grow=` [`GROW_PAGES`], `notify=yes`,
    /// `fpu=yes`, `fonts=yes` and an `arena=`.
    pub fn open(title: &[u8], w: u32, h: u32) -> Result<Platform, u64> {
        let win = Window::open_resizable_at(SURFACE, w, h, title)?;
        let ctx = Context::default();
        style(&ctx);
        // The notification first, the frame last (see the access service).
        let access = uses_slot("access").map(AccessClient::new).and_then(|mut a| {
            let ok = a.attach(rt::cell::IRQ_NOTE).and_then(|_| a.attach(rt::cell::HEAP_FRAMES + ACCESS_PAGE));
            ok.is_ok().then_some(a)
        });
        if access.is_some() {
            ctx.enable_accesskit();
        }
        let clipboard = uses_slot("clipboard")
            .map(ClipboardClient::new)
            .and_then(|mut c| c.attach(rt::cell::HEAP_FRAMES + TEXT_PAGE).is_ok().then_some(c));
        if let Some(mut p) = crate::prefs::Prefs::connect() {
            let a = Appearance::load(&mut p);
            if a != Appearance::default() {
                rt::println!(
                    "{}: appearance {} {} pt",
                    rt::cell::name(),
                    if a.dark { "dark" } else { "light" },
                    a.text
                );
            }
            a.apply(&ctx);
        }
        Ok(Platform {
            win,
            ctx,
            renderer: Renderer::default(),
            back: Vec::new(),
            events: Vec::new(),
            modifiers: Modifiers::NONE,
            focused: true,
            start: Instant::now(),
            streak: 0,
            full: true,
            access,
            shown: Vec::new(),
            title: String::from_utf8_lossy(title).into_owned(),
            clipboard,
        })
    }

    /// Turns one window event into egui input. Returns false for a close.
    fn event(&mut self, e: Event) -> bool {
        let m = self.modifiers;
        match e {
            Event::Key { ch, code, mods } => {
                if modifiers(mods) != self.modifiers {
                    self.modifiers = modifiers(mods);
                    self.events.push(egui::Event::ModifiersChanged(self.modifiers));
                }
                let m = self.modifiers;
                if let Some(k) = key(code) {
                    for pressed in [true, false] {
                        self.events.push(egui::Event::Key {
                            key: k,
                            physical_key: Some(k),
                            pressed,
                            repeat: false,
                            modifiers: m,
                        });
                    }
                }
                // Copy, cut and paste (Ctrl+Shift too, as terminals use):
                // egui asks for these as events. A paste takes the text
                // now, while the grant the compositor gave for this key
                // press is fresh.
                if m.ctrl && !m.alt {
                    match code {
                        46 => self.events.push(egui::Event::Copy),
                        45 => self.events.push(egui::Event::Cut),
                        47 => {
                            if let Some(t) = self.paste() {
                                self.events.push(egui::Event::Paste(t));
                            }
                        }
                        _ => {}
                    }
                }
                if let Some(c) = ch
                    && !c.is_control()
                    && !m.ctrl
                    && !m.alt
                {
                    self.events.push(egui::Event::Text(c.to_string()));
                }
            }
            Event::Button { x, y, down, button } => {
                let button = match button {
                    0 => PointerButton::Primary,
                    1 => PointerButton::Secondary,
                    _ => PointerButton::Middle,
                };
                let pos = Pos2::new(x as f32, y as f32);
                self.events.push(egui::Event::PointerMoved(pos));
                self.events.push(egui::Event::PointerButton { pos, button, pressed: down, modifiers: m });
            }
            Event::Motion { x, y } => self.events.push(egui::Event::PointerMoved(Pos2::new(x as f32, y as f32))),
            Event::Wheel(steps) => self.events.push(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Line,
                delta: Vec2::new(0.0, -(steps as f32)),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Wheel,
                modifiers: m,
            }),
            Event::Leave => self.events.push(egui::Event::PointerGone),
            Event::Focus(f) => {
                self.focused = f;
                self.events.push(egui::Event::WindowFocused(f));
            }
            Event::Resize { w, h } => {
                self.win.set_size(w, h);
                self.full = true;
            }
            Event::Close => return false,
            Event::Other => {}
        }
        true
    }

    /// Runs one frame of `app` with the input gathered so far, and shows
    /// what changed. Returns whether egui wants another frame at once.
    pub fn frame(&mut self, app: &mut impl App, ctl: &mut Control) -> bool {
        let (w, h) = (self.win.surface.w as usize, self.win.surface.h as usize);
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(w as f32, h as f32))),
            time: Some(self.start.elapsed().as_secs_f64()),
            events: std::mem::take(&mut self.events),
            focused: self.focused,
            ..Default::default()
        };
        let had_input = !input.events.is_empty();
        let mut out = self.ctx.run_ui(input, |ui| app.ui(ui, ctl));
        for c in &out.platform_output.commands {
            if let egui::OutputCommand::CopyText(t) = c {
                self.copy(t);
            }
        }
        if let Some(u) = out.platform_output.accesskit_update.take() {
            self.publish(&u);
        }
        self.renderer.update_textures(&out.textures_delta);
        let prims = self.ctx.tessellate(out.shapes, out.pixels_per_point);
        if self.back.len() != w * h {
            self.back = vec![0; w * h];
            self.full = true;
        }
        let fill = self.ctx.global_style().visuals.panel_fill;
        self.back.fill(u32::from(fill.r()) << 16 | u32::from(fill.g()) << 8 | u32::from(fill.b()));
        self.renderer.paint(&mut Target { px: &mut self.back, w, h }, &prims);
        self.renderer.free_textures(&out.textures_delta);
        self.show(w, h);
        let delay = out.viewport_output.get(&ViewportId::ROOT).map_or(Duration::MAX, |v| v.repaint_delay);
        self.streak = if had_input { 0 } else { self.streak + 1 };
        delay.is_zero() && self.streak < 3
    }

    /// Copies the back buffer to the window where it differs, and
    /// presents that rectangle.
    fn show(&mut self, w: usize, h: usize) {
        // SAFETY: the surface holds w * h pixels (Window::set_size keeps
        // them mapped), and only this cell writes them.
        let front = unsafe { std::slice::from_raw_parts_mut(self.win.surface.px, w * h) };
        let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0, 0);
        for y in 0..h {
            let (f, b) = (&mut front[y * w..(y + 1) * w], &self.back[y * w..(y + 1) * w]);
            if !self.full && f == b {
                continue;
            }
            let first = f.iter().zip(b).position(|(a, b)| a != b).unwrap_or(0);
            let last = f.iter().zip(b).rposition(|(a, b)| a != b).map_or(w, |l| l + 1);
            f[first..last].copy_from_slice(&b[first..last]);
            (x0, y0, x1, y1) = (x0.min(first), y0.min(y), x1.max(last), y1.max(y + 1));
        }
        if self.full {
            self.full = false;
            self.win.present_all();
        } else if x0 < x1 {
            let r = cells::ui::Rect::new(x0 as i32, y0 as i32, (x1 - x0) as i32, (y1 - y0) as i32);
            self.win.present(r);
        }
    }

    /// Waits for input (or not, when `now`), gathers every event that is
    /// waiting, and returns false if the user closed the window. Window
    /// events and a screen reader's actions wake the same notification.
    pub fn input(&mut self, now: bool) -> bool {
        let mut open = true;
        loop {
            // Any window event wakes a frame, even one egui does not
            // see (a resize).
            let mut any = false;
            while let Some(e) = self.win.poll() {
                open &= self.event(e);
                any = true;
            }
            self.actions();
            if now || any || !self.events.is_empty() || !open {
                return open;
            }
            let _ = rt::sys::wait(rt::cell::IRQ_NOTE);
        }
    }

    /// The clipboard's text, if the service is there and lets this app
    /// paste now.
    fn paste(&mut self) -> Option<String> {
        let n = self.clipboard.as_mut()?.paste().ok()? as usize;
        let t = String::from_utf8_lossy(&text_page()[..n.min(interfaces::clipboard::MAX)]).into_owned();
        (!t.is_empty()).then_some(t)
    }

    /// Puts `t` on the clipboard (cut at the service's limit, on a
    /// character boundary).
    fn copy(&mut self, t: &str) {
        let Some(c) = self.clipboard.as_mut() else { return };
        let mut n = t.len().min(interfaces::clipboard::MAX);
        while !t.is_char_boundary(n) {
            n -= 1;
        }
        text_page()[..n].copy_from_slice(&t.as_bytes()[..n]);
        let _ = c.copy(n as u64);
    }

    /// Takes the actions a screen reader asked for, as egui input.
    fn actions(&mut self) {
        let Some(a) = self.access.as_mut() else { return };
        while let Ok(kind) = a.action() {
            let (node, value) = ax::get_action(Shared(rt::cell::heap(ACCESS_PAGE)).bytes());
            let (action, data) = match kind {
                ax::action::CLICK => (accesskit::Action::Click, None),
                ax::action::FOCUS => (accesskit::Action::Focus, None),
                ax::action::SET_VALUE => {
                    (accesskit::Action::SetValue, Some(accesskit::ActionData::Value(value.into())))
                }
                _ => continue,
            };
            self.events.push(egui::Event::AccessKitActionRequest(accesskit::ActionRequest {
                action,
                target_tree: accesskit::TreeId::ROOT,
                target_node: accesskit::NodeId(node),
                data,
            }));
        }
    }

    /// Shows the accessibility service egui's tree, if it changed.
    fn publish(&mut self, u: &accesskit::TreeUpdate) {
        let Some(a) = self.access.as_mut() else { return };
        let frame = Shared(rt::cell::heap(ACCESS_PAGE)).bytes();
        let len = encode(u, &self.title, &mut frame[..]);
        if frame[..len] != self.shown[..] {
            self.shown = frame[..len].to_vec();
            let _ = a.publish(len as u64);
        }
    }
}

/// Writes egui's tree in the access service's format: the window first,
/// then the widgets in order. Text runs (per-glyph detail) and unnamed
/// containers are left out; their children move up a level.
fn encode(u: &accesskit::TreeUpdate, title: &str, out: &mut [u8]) -> usize {
    let nodes: HashMap<accesskit::NodeId, &accesskit::Node> = u.nodes.iter().map(|(id, n)| (*id, n)).collect();
    let Some(root) = u.tree.as_ref().map(|t| t.root) else { return 0 };
    let mut w = Writer::new(out);
    w.push(&ax::Node { id: root.0, role: role::WINDOW, label: title, ..ax::Node::default() });
    let mut stack: Vec<(accesskit::NodeId, u8)> =
        nodes.get(&root).map_or(Vec::new(), |n| n.children().iter().rev().map(|c| (*c, 1)).collect());
    while let Some((id, depth)) = stack.pop() {
        let Some(n) = nodes.get(&id) else { continue };
        if n.role() == Role::TextRun {
            continue;
        }
        let r = match n.role() {
            Role::Window => role::WINDOW,
            Role::Button | Role::DefaultButton => role::BUTTON,
            Role::TextInput | Role::MultilineTextInput | Role::PasswordInput | Role::SearchInput => role::TEXT_INPUT,
            Role::List | Role::ListBox => role::LIST,
            Role::ListItem | Role::ListBoxOption => role::LIST_ITEM,
            Role::Label | Role::Paragraph => role::LABEL,
            Role::CheckBox => role::CHECK_BOX,
            _ if n.label().is_some() => role::GROUP,
            _ => role::OTHER,
        };
        let shown = r != role::OTHER;
        if shown {
            let mut flags = 0;
            if u.focus == id {
                flags |= flag::FOCUSED;
            }
            if n.is_selected() == Some(true) {
                flags |= flag::SELECTED;
            }
            if n.is_disabled() {
                flags |= flag::DISABLED;
            }
            if n.toggled() == Some(Toggled::True) {
                flags |= flag::CHECKED;
            }
            if n.role() == Role::MultilineTextInput {
                flags |= flag::MULTILINE;
            }
            let b = n.bounds().unwrap_or_default();
            let c = |v: f64| v.clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
            w.push(&ax::Node {
                id: id.0,
                role: r,
                flags,
                depth,
                bounds: [c(b.x0), c(b.y0), c(b.x1 - b.x0), c(b.y1 - b.y0)],
                label: n.label().unwrap_or(""),
                value: n.value().unwrap_or(""),
            });
        }
        let d = if shown { depth.saturating_add(1) } else { depth };
        stack.extend(n.children().iter().rev().map(|c| (*c, d)));
    }
    w.len()
}

/// Opens a window and runs `app` in it until it exits.
pub fn run(title: &[u8], w: u32, h: u32, mut app: impl App) -> ! {
    let name = rt::cell::name();
    let mut p = match Platform::open(title, w, h) {
        Ok(p) => p,
        Err(e) => panic!("{name}: no window ({e})"),
    };
    let mut ctl = Control::default();
    let t = Instant::now();
    let mut again = p.frame(&mut app, &mut ctl);
    let (used, _, arena) = crate::alloc::stats();
    rt::println!(
        "{name}: window open, first frame in {} ms, {} KiB allocated, arena {} KiB",
        t.elapsed().as_millis(),
        used >> 10,
        arena >> 10
    );
    loop {
        if !p.input(again) {
            ctl.close_requested = true;
        }
        again = p.frame(&mut app, &mut ctl);
        if ctl.exit || ctl.close_requested {
            p.win.close_and_exit();
        }
    }
}
