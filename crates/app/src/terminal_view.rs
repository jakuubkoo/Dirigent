use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui::{
    Bounds, ClickEvent, ClipboardItem, Context, EntityInputHandler, FocusHandle, Focusable, KeyDownEvent, Modifiers,
    ModifiersChangedEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, ScrollEvent, Task,
    UTF16Selection, WeakEntity, Window, div, prelude::*,
};
use session::alacritty_terminal::index::Side;
use session::alacritty_terminal::term::TermMode;
use session::find::{self, Found, Match, Query, RegexSearch};
use session::keys::{Mods, encode};
use session::links::{self, Link, Target};
use session::mouse::{self, Button, Kind};
use session::{Session, Size, select};

use crate::line_edit::{Edit, LineEdit};
use crate::terminal_element::{Metrics, TerminalElement};
use crate::theme::{self, MONO_FONT, radius, space, text_size, z};
use crate::ui::{self, icon};
use crate::workspace::Workspace;

pub struct TerminalView {
    pub session: Rc<Session>,
    focus: FocusHandle,
    metrics: Metrics,
    scroll_px: f32,
    workspace: WeakEntity<Workspace>,
    /// One-line prompt above the terminal; while shown it takes Enter and Esc only and the grid is one row
    /// shorter, so it never covers terminal content. Change it only through `set_banner`.
    banner: Option<Banner>,
    /// The grid size the workspace gives every session; this view's PTY gets one row less while a banner shows.
    grid: Size,
    /// Where the grid was last laid out (set by the element in prepaint).
    grid_bounds: Rc<Cell<Bounds<Pixels>>>,
    /// The link under the pointer (underlined; Ctrl+click opens it). Paths count only while Ctrl is held.
    hover: Option<Link>,
    /// Pointer position over the grid and whether Ctrl was down (to refresh `hover` on output and Ctrl changes).
    pointer: Option<(Point<Pixels>, bool)>,
    /// A button held in the grid: selecting, or reporting to the app.
    press: Option<Press>,
    /// Last cell (and side) a drag / motion was handled at: repeats in the same cell do nothing.
    last_cell: Option<(usize, usize, Side)>,
    /// Auto-scroll while a selection drag is past the top/bottom edge.
    scrolling: bool,
    _autoscroll: Option<Task<()>>,
    drag_at: Point<Pixels>,
    /// The find bar (Ctrl+Shift+H); None = closed, nothing extra runs.
    find: Option<FindBar>,
    /// A Unix shell runs here (always off Windows; inside WSL on Windows): Ctrl+Backspace sends ^W, the word
    /// rubout of readline, zsh, fish, vim and Claude Code (^H deletes one character there). A Windows shell keeps
    /// ^H, which ConPTY hands on as Ctrl+Backspace (PSReadLine deletes a word).
    pub(crate) unix: bool,
    /// The history scrollbar's drag.
    sdrag: crate::scrollbar::Drag,
    /// Shows a session on another machine: an image in the clipboard here is sent there.
    pub(crate) host: bool,
    /// The program in the terminal's foreground (`Session::foreground_name`), looked at on each wakeup: the name an
    /// extra terminal's tab shows.
    pub(crate) proc_name: Option<String>,
    /// One more look shortly after output: a program that starts silently (`sleep`) is in front only after the
    /// shell's echo of its command line.
    _name_check: Option<Task<()>>,
    _wakeups: Task<()>,
    /// Blinking cursor: phases count from here (a key press restarts it on); the task redraws at the next phase.
    blink_from: Instant,
    _blink: Option<Task<()>>,
}

/// After new output the whole scrollback is searched again once output was quiet this long, or at the latest
/// `RESCAN_MAX` after the first new output (Claude's spinner never goes quiet; a flood scans every 2 s), but never
/// sooner than `RESCAN_GAP` after the previous scan (spinner frames ~300 ms apart: 100k lines cost ~110 ms a scan).
const RESCAN_QUIET: Duration = Duration::from_millis(150);
const RESCAN_MAX: Duration = Duration::from_secs(2);
const RESCAN_GAP: Duration = Duration::from_secs(1);

struct FindBar {
    edit: LineEdit,
    focus: FocusHandle,
    case: bool,
    regex: bool,
    /// Built from the query; None = empty or invalid (`error`). The element matches the viewport with it each paint.
    re: Option<Rc<RefCell<RegexSearch>>>,
    error: Option<String>,
    /// The last whole-scrollback scan: the count and Enter / Shift+Enter targets.
    found: Found,
    current: Option<usize>,
    /// A scan is running (its `cancel` flag).
    scanning: bool,
    cancel: Arc<AtomicBool>,
    /// First new output since the last scan started (the `RESCAN_MAX` deadline).
    dirty_since: Option<Instant>,
    last_scan: Instant,
    _scan: Option<Task<()>>,
    _rescan: Option<Task<()>>,
}

impl FindBar {
    fn current_match(&self) -> Option<Match> {
        self.current.and_then(|i| self.found.matches.get(i).cloned())
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Press {
    Select,
    Report(Button),
}

/// macOS: `terminal.option_as_meta` (set by the workspace whenever settings apply).
pub static OPTION_AS_META: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Held over a link to make it clickable: Ctrl, Cmd on macOS (where Ctrl+click is a right click).
fn link_mod(m: &Modifiers) -> bool {
    if cfg!(target_os = "macos") { m.platform } else { m.control }
}

fn mods(m: Modifiers) -> Mods {
    Mods { ctrl: m.control, alt: m.alt, shift: m.shift }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Banner {
    /// The tab had a Claude session before the restart; holds the exact command Enter will type.
    Resume(String),
    /// Its transcript is gone (deleted, cleaned up after cleanupPeriodDays).
    Gone,
}

impl TerminalView {
    /// Settings → Terminal font size: the next paint uses it (the workspace resizes the PTY after).
    pub fn set_metrics(&mut self, metrics: Metrics, cx: &mut Context<Self>) {
        self.metrics = metrics;
        cx.notify();
    }

    /// It moved to another window.
    pub fn set_workspace(&mut self, workspace: WeakEntity<Workspace>) {
        self.workspace = workspace;
        (self.pointer, self.hover, self.press) = (None, None, None);
    }

    pub fn new(session: Session, metrics: Metrics, workspace: WeakEntity<Workspace>, cx: &mut Context<Self>) -> Self {
        let session = Rc::new(session);
        let rx = session.wakeups.clone();
        // Visible: repaint the terminal (gpui coalesces to ≤1 frame). Hidden: the reader thread sends only the
        // unread flip, which repaints just the sidebar. Channel closed = shell exited.
        let wakeups = cx.spawn(async move |this, cx| {
            while rx.recv().await.is_ok() {
                let Ok((visible, moved, id, renamed, ws)) = this.update(cx, |this, cx| {
                    let visible = this.session.is_visible();
                    crate::perf::event(if visible { "wakeup (visible)" } else { "wakeup (unread flip)" });
                    let copied = this.session.clipboard.lock().unwrap().take();
                    if let Some(text) = copied {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                    }
                    if visible {
                        // The text under the pointer may have changed: look again (no extra frame, this one paints).
                        if let Some((pos, ctrl)) = this.pointer {
                            this.hover = this.link_at(pos, ctrl);
                        }
                        if this.find.is_some() {
                            this.output_changed(cx);
                        }
                        cx.notify();
                    }
                    let renamed = this.refresh_proc_name();
                    this.check_name_soon(cx);
                    (visible, this.session.take_cwd_change(), cx.entity_id(), renamed, this.workspace.clone())
                }) else {
                    return;
                };
                if let Some(dir) = moved {
                    let _ = ws.update(cx, |w, cx| w.shell_cwd_changed(id, dir, cx));
                } else if !visible || renamed {
                    let _ = ws.update(cx, |_, cx| cx.notify());
                }
            }
            let Ok((id, ws)) = this.update(cx, |this, cx| {
                this.proc_name = None;
                cx.notify();
                (cx.entity_id(), this.workspace.clone())
            }) else {
                return;
            };
            // The shell exited (Ctrl+D, `exit`): the workspace closes its tab.
            let Ok(window) = ws.update(cx, |w, cx| {
                cx.notify();
                w.window
            }) else {
                return;
            };
            let _ = cx.update_window(window, |_, window, cx| {
                let _ = ws.update(cx, |w, cx| w.shell_exited(id, window, cx));
            });
        });
        let grid = session.size();
        let proc_name = session.foreground_name();
        Self {
            unix: cfg!(unix),
            host: false,
            session,
            focus: cx.focus_handle(),
            metrics,
            scroll_px: 0.,
            workspace,
            banner: None,
            grid,
            grid_bounds: Default::default(),
            hover: None,
            pointer: None,
            press: None,
            last_cell: None,
            scrolling: false,
            _autoscroll: None,
            drag_at: Point::default(),
            find: None,
            sdrag: Default::default(),
            proc_name,
            _name_check: None,
            _wakeups: wakeups,
            blink_from: Instant::now(),
            _blink: None,
        }
    }

    fn check_name_soon(&mut self, cx: &mut Context<Self>) {
        let ws = self.workspace.clone();
        self._name_check = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(300)).await;
            if this.update(cx, |this, _| this.refresh_proc_name()).unwrap_or(false) {
                let _ = ws.update(cx, |_, cx| cx.notify());
            }
        }));
    }

    /// Looks at the foreground program again; true when its name changed.
    fn refresh_proc_name(&mut self) -> bool {
        let name = self.session.foreground_name();
        if name == self.proc_name {
            return false;
        }
        self.proc_name = name;
        true
    }

    pub fn banner(&self) -> Option<&Banner> {
        self.banner.as_ref()
    }

    pub fn set_banner(&mut self, banner: Option<Banner>, cx: &mut Context<Self>) {
        if banner != self.banner {
            self.banner = banner;
            self.apply_grid();
            cx.notify();
        }
    }

    /// Workspace-wide grid size; returns whether the PTY was resized.
    pub fn resize_to(&mut self, grid: Size) -> bool {
        self.grid = grid;
        self.apply_grid()
    }

    fn apply_grid(&self) -> bool {
        let reserved = (self.banner.is_some() && self.grid.rows > 1) as u16;
        self.session.resize(Size { rows: self.grid.rows - reserved, ..self.grid })
    }

    /// A blinking cursor (the setting, or the program asked) in the focused terminal: whether it's in its off phase
    /// now. Schedules one redraw at the next phase change; any other terminal draws it steady and schedules nothing.
    fn blink(&mut self, window: &Window, cx: &mut Context<Self>) -> bool {
        const PHASE: u128 = 530;
        if !(window.is_window_active()
            && self.focus.is_focused(window)
            && self.session.term.lock().cursor_style().blinking)
        {
            self._blink = None;
            return false;
        }
        let t = self.blink_from.elapsed().as_millis();
        let wait = Duration::from_millis((PHASE - t % PHASE) as u64);
        self._blink = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |_, cx| cx.notify());
        }));
        (t / PHASE) % 2 == 1
    }

    fn key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.blink_from = Instant::now();
        let ks = &ev.keystroke;
        let m = ks.modifiers;
        // macOS: Cmd+C copies the selection, Cmd+V pastes text (Ctrl+V stays ^V for Claude Code's image paste); with
        // Shift too, as Ctrl+Shift+C / V elsewhere.
        #[cfg(target_os = "macos")]
        if m.platform && !m.control && !m.alt && (ks.key.eq_ignore_ascii_case("c") || ks.key.eq_ignore_ascii_case("v"))
        {
            if ks.key.eq_ignore_ascii_case("c") {
                self.copy(cx);
            } else {
                self.paste_clipboard(cx);
            }
            cx.stop_propagation();
            return;
        }
        if m.platform {
            return;
        }
        // Exited: Enter opens a new terminal; nothing goes to the dead shell, other shortcuts still work.
        // Before the banner: the screen covers it.
        if self.session.is_exited() {
            if ks.key == "enter" && !m.control && !m.alt && !m.shift {
                let id = cx.entity_id();
                let _ = self.workspace.update(cx, |w, cx| w.restart(id, window, cx));
                cx.stop_propagation();
            }
            return;
        }
        if let Some(banner) = self.banner.clone()
            && matches!(ks.key.as_str(), "enter" | "escape")
            && !m.control
            && !m.alt
            && !m.shift
        {
            self.set_banner(None, cx);
            let (id, resume) = (cx.entity_id(), matches!(banner, Banner::Resume(_)) && ks.key == "enter");
            let _ = self.workspace.update(cx, |w, cx| w.banner_answered(id, resume, cx));
            cx.notify();
            cx.stop_propagation();
            return;
        }
        // Ctrl+Shift+C / V: our copy and text paste (plain Ctrl+V stays ^V: Claude Code pastes images with it).
        if m.shift && m.control && !m.alt && (ks.key.eq_ignore_ascii_case("c") || ks.key.eq_ignore_ascii_case("v")) {
            if ks.key.eq_ignore_ascii_case("c") {
                self.copy(cx);
            } else {
                self.paste_clipboard(cx);
            }
            cx.stop_propagation();
            return;
        }
        // A host's session: Claude there would look for the image in that machine's clipboard.
        if m.control && !m.shift && !m.alt && ks.key.eq_ignore_ascii_case("v") && self.paste_image(cx) {
            cx.stop_propagation();
            return;
        }
        // Windows Terminal's keys too: Ctrl+C copies a selection (none: ^C), Ctrl+V pastes text (an image: ^V, so
        // Claude Code reads it from the clipboard itself).
        #[cfg(windows)]
        if m.control && !m.shift && !m.alt {
            if ks.key == "c" && self.has_selection() {
                self.copy(cx);
                self.session.shown().lock().selection = None;
                cx.notify();
                cx.stop_propagation();
                return;
            }
            if ks.key == "v" && cx.read_from_clipboard().and_then(|c| c.text()).is_some() {
                self.paste_clipboard(cx);
                cx.stop_propagation();
                return;
            }
        }
        if m.shift && !m.control && !m.alt && matches!(ks.key.as_str(), "pageup" | "pagedown") {
            let page = self.session.size().rows as i32 - 1;
            self.session.scroll(if ks.key == "pageup" { page } else { -page });
            cx.notify();
            cx.stop_propagation();
            return;
        }
        // Windows: text keys go unhandled so the OS turns them into characters (dead keys: ˇ + d = ď, AltGr, IME),
        // which arrive through the input handler (`replace_text_in_range`). Handling the key here would skip that.
        if cfg!(windows) && ks.key_char.is_some() && (ev.prefer_character_input || !(m.control || m.alt)) {
            return;
        }
        let mode = *self.session.term.lock().mode(); // keys go to the program: its modes
        // macOS: Option makes characters (Czech `@`, `[`, `{`, `~`; `∫` for Option+B): one it made is typed as it is,
        // not sent as Alt+key (ESC + it). Option still is Alt where it changes nothing (arrows, Enter, Backspace).
        // With `terminal.option_as_meta` it is Meta instead: ESC + the key itself.
        let composed = cfg!(target_os = "macos")
            && m.alt
            && ks.key.chars().count() == 1
            && ks.key_char.as_deref().is_some_and(|t| !t.eq_ignore_ascii_case(&ks.key));
        let meta = composed && OPTION_AS_META.load(std::sync::atomic::Ordering::Relaxed);
        let plain_key = if m.shift { ks.key.to_uppercase() } else { ks.key.clone() };
        let typed = crate::keys::text(ks);
        let text = if meta { Some(plain_key.as_str()) } else { typed.as_deref() };
        let mods = Mods { ctrl: m.control, alt: m.alt && (meta || !composed), shift: m.shift };
        if let Some(mut bytes) = encode(&ks.key, text, mods, mode.contains(TermMode::APP_CURSOR)) {
            if self.unix && bytes == [0x08] && ks.key == "backspace" {
                bytes = vec![0x17];
            }
            self.type_bytes(&bytes, cx);
            cx.stop_propagation();
            self.maybe_interrupt(&bytes, cx);
        }
    }

    /// Bare Esc / Ctrl-C may interrupt a working Claude or reject what it asked (it sends no hook for that): let the
    /// workspace check. Both input paths call it: on Windows they can arrive as characters (`replace_text_in_range`).
    fn maybe_interrupt(&self, bytes: &[u8], cx: &mut Context<Self>) {
        if matches!(bytes, [0x1b] | [0x03]) {
            let (id, session) = (cx.entity_id(), self.session.clone());
            let _ = self.workspace.update(cx, |w, cx| w.key_interrupt(id, session, cx));
        }
    }

    /// Typed or pasted input to the shell: the view jumps back to the bottom and a banner gives way (Enter must not
    /// type its command after a line typed meanwhile).
    pub(crate) fn type_bytes(&mut self, bytes: &[u8], cx: &mut Context<Self>) {
        self.set_banner(None, cx);
        if self.session.shown().lock().grid().display_offset() != 0 {
            self.session.scroll_to_bottom();
            cx.notify();
        }
        self.session.write(bytes);
    }

    fn scroll(&mut self, ev: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let line_h: Pixels = self.metrics.line_height;
        self.scroll_px += f32::from(ev.delta.pixel_delta(line_h).y);
        let lines = (self.scroll_px / f32::from(line_h)) as i32;
        if lines == 0 {
            return;
        }
        self.scroll_px -= lines as f32 * f32::from(line_h);
        let mode = *self.session.shown().lock().mode();
        if mode.intersects(TermMode::MOUSE_MODE) && !ev.modifiers.shift {
            // The app takes the wheel: one report per line.
            let (col, row, ..) = self.cell_at(ev.position);
            let button = if lines > 0 { Button::WheelUp } else { Button::WheelDown };
            if let Some(bytes) = mouse::report(button, Kind::Press, col, row, mods(ev.modifiers), mode) {
                self.session.write(&bytes.repeat(lines.unsigned_abs() as usize));
            }
            return;
        }
        if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
            // Full-screen apps without mouse reporting get arrow keys (like xterm's alternateScroll).
            let key: &[u8] = match (lines > 0, mode.contains(TermMode::APP_CURSOR)) {
                (true, true) => b"\x1bOA",
                (true, false) => b"\x1b[A",
                (false, true) => b"\x1bOB",
                (false, false) => b"\x1b[B",
            };
            self.session.write(&key.repeat(lines.unsigned_abs() as usize));
        } else {
            self.session.scroll(lines);
            cx.notify();
        }
    }
}

/// Mouse, selection, clipboard, links.
impl TerminalView {
    /// The cell under `pos` (clamped into the grid), which half of it, and whether `pos` is above (-1) / below (1)
    /// the grid.
    fn cell_at(&self, pos: Point<Pixels>) -> (usize, usize, Side, i32) {
        let b = self.grid_bounds.get();
        let size = self.session.size();
        let (cols, rows) = (size.cols.max(1) as usize, size.rows.max(1) as usize);
        let x = f32::from(pos.x - b.origin.x).max(0.) / f32::from(self.metrics.cell_width);
        let y = f32::from(pos.y - b.origin.y) / f32::from(self.metrics.line_height);
        let col = (x as usize).min(cols - 1);
        let side = if x as usize >= cols || x.fract() >= 0.5 { Side::Right } else { Side::Left };
        let edge = if y < 0. {
            -1
        } else if y >= rows as f32 {
            1
        } else {
            0
        };
        (col, (y.max(0.) as usize).min(rows - 1), side, edge)
    }

    fn link_at(&self, pos: Point<Pixels>, ctrl: bool) -> Option<Link> {
        let (col, row, _, edge) = self.cell_at(pos);
        if edge != 0 {
            return None;
        }
        let shown = self.session.shown();
        let term = shown.lock();
        links::at(&term, select::grid_point(&term, col, row), ctrl)
    }

    /// Sets the hovered link; repaints only when it changed.
    fn set_hover(&mut self, link: Option<Link>, cx: &mut Context<Self>) {
        let key = |l: &Option<Link>| l.as_ref().map(|l| (l.start, l.end));
        if key(&link) != key(&self.hover) {
            self.hover = link;
            cx.notify();
        }
    }

    pub fn has_selection(&self) -> bool {
        self.session.shown().lock().selection.is_some()
    }

    pub fn copy(&mut self, cx: &mut Context<Self>) {
        let text = select::text(&self.session.shown().lock());
        if let Some(text) = text {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    pub fn paste_clipboard(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) {
            self.paste(&text, cx);
        } else {
            self.paste_image(cx);
        }
    }

    /// A clipboard with an image and no text, in a host's session: the image goes there.
    fn paste_image(&mut self, cx: &mut Context<Self>) -> bool {
        let clip = self.host.then(|| cx.read_from_clipboard()).flatten().filter(|c| c.text().is_none());
        let image = clip.into_iter().flat_map(|c| c.into_entries()).find_map(|e| match e {
            gpui::ClipboardEntry::Image(i) => Some(i.bytes),
            _ => None,
        });
        let Some(bytes) = image else { return false };
        // Deferred: the terminal's menu pastes from inside the workspace.
        let ws = self.workspace.clone();
        cx.defer(move |cx| drop(ws.update(cx, |w, cx| w.remote_paste_images(vec![bytes], cx))));
        true
    }

    fn paste_primary(&mut self, cx: &mut Context<Self>) {
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        if let Some(text) = cx.read_from_primary().and_then(|c| c.text()) {
            self.paste(&text, cx);
        }
        #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
        let _ = cx; // no primary selection
    }

    pub(crate) fn paste(&mut self, text: &str, cx: &mut Context<Self>) {
        if text.is_empty() || self.session.is_exited() {
            return;
        }
        let bracketed = self.session.term.lock().mode().contains(TermMode::BRACKETED_PASTE);
        self.type_bytes(&mouse::paste(text, bracketed), cx);
    }

    /// `text` pasted only when the program asked for bracketed paste (Claude's prompt): false otherwise, as in a
    /// bare shell a line break would run what came before it.
    pub(crate) fn paste_bracketed(&mut self, text: &str, cx: &mut Context<Self>) -> bool {
        if self.session.is_exited() || !self.session.term.lock().mode().contains(TermMode::BRACKETED_PASTE) {
            return false;
        }
        self.type_bytes(&mouse::paste(text, true), cx);
        true
    }

    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        self.session.show_history(); // all of it, the lines on disk too
        select::select_all(&mut self.session.search_target().lock());
        cx.notify();
    }

    fn open_link(&mut self, target: Target, window: &mut Window, cx: &mut Context<Self>) {
        let (path, line) = match target {
            Target::Url(url) => match url.strip_prefix("file://") {
                // file://host/path: the path starts at the first '/'.
                Some(rest) => (rest.find('/').map(|i| rest[i..].to_string()).unwrap_or_default(), None),
                None if ["http://", "https://", "mailto:"].iter().any(|s| url.starts_with(s)) => {
                    return cx.open_url(&url);
                }
                None => return,
            },
            Target::Path { path, line, .. } => (path, line),
        };
        if path.is_empty() {
            return;
        }
        let id = cx.entity_id();
        let _ = self.workspace.update(cx, |w, cx| w.open_path_from(id, path, line, window, cx));
    }

    fn mouse_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.session.reclaim(); // a click here, like typing, can take the size back from the other machine
        window.focus(&self.focus, cx);
        if self.session.is_exited() {
            return;
        }
        let (col, row, side, _) = self.cell_at(ev.position);
        let m = ev.modifiers;
        // Ctrl+click on a link is always ours, also while the app takes the mouse.
        if link_mod(&m)
            && ev.button == MouseButton::Left
            && let Some(link) = self.link_at(ev.position, true)
        {
            return self.open_link(link.target, window, cx);
        }
        let mode = *self.session.shown().lock().mode();
        if mode.intersects(TermMode::MOUSE_MODE) && !m.shift {
            let button = match ev.button {
                MouseButton::Left => Button::Left,
                MouseButton::Middle => Button::Middle,
                MouseButton::Right => Button::Right,
                _ => return,
            };
            if let Some(bytes) = mouse::report(button, Kind::Press, col, row, mods(m), mode) {
                self.session.write(&bytes);
            }
            self.press = Some(Press::Report(button));
            self.last_cell = Some((col, row, side));
            cx.notify(); // the next paint follows the drag past the grid's edge
            return;
        }
        match ev.button {
            MouseButton::Left => {
                {
                    let shown = self.session.shown();
                    let mut term = shown.lock();
                    let p = select::grid_point(&term, col, row);
                    if !(m.shift && select::extend(&mut term, p, side)) {
                        select::start(&mut term, ev.click_count, p, side);
                    }
                }
                self.press = Some(Press::Select);
                self.last_cell = Some((col, row, side));
                cx.notify();
            }
            MouseButton::Middle => self.paste_primary(cx),
            MouseButton::Right => {
                let (id, at) = (cx.entity_id(), ev.position);
                let _ = self.workspace.update(cx, |w, cx| w.open_terminal_menu(id, at, cx));
            }
            _ => {}
        }
    }

    /// A move anywhere in the window while a button is held in the grid (registered by the element).
    pub fn drag_to(&mut self, pos: Point<Pixels>, m: Modifiers, held: bool, cx: &mut Context<Self>) {
        let Some(press) = self.press else { return };
        if !held {
            // The release happened before a frame carried the window listener: end it here.
            return self.release(pos, m, cx);
        }
        let (col, row, side, edge) = self.cell_at(pos);
        self.drag_at = pos;
        match press {
            Press::Report(button) => {
                if self.last_cell.is_some_and(|(c, r, _)| (c, r) == (col, row)) {
                    return;
                }
                self.last_cell = Some((col, row, side));
                let mode = *self.session.shown().lock().mode();
                if let Some(bytes) = mouse::report(button, Kind::Motion, col, row, mods(m), mode) {
                    self.session.write(&bytes);
                }
            }
            Press::Select => {
                if edge != 0 {
                    self.start_autoscroll(cx);
                }
                if self.last_cell == Some((col, row, side)) {
                    return;
                }
                self.last_cell = Some((col, row, side));
                {
                    let shown = self.session.shown();
                    let mut term = shown.lock();
                    let p = select::grid_point(&term, col, row);
                    select::extend(&mut term, p, side);
                }
                cx.notify();
            }
        }
    }

    /// Past the top/bottom edge: scroll 1–3 lines every 50 ms (faster further out) and extend the selection.
    /// Ends when the pointer comes back, or on release.
    fn start_autoscroll(&mut self, cx: &mut Context<Self>) {
        if self.scrolling {
            return;
        }
        self.scrolling = true;
        self._autoscroll = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(50)).await;
                let Ok(true) = this.update(cx, |v, cx| v.autoscroll_step(cx)) else { break };
            }
        }));
    }

    fn autoscroll_step(&mut self, cx: &mut Context<Self>) -> bool {
        let (col, row, side, edge) = self.cell_at(self.drag_at);
        if self.press != Some(Press::Select) || edge == 0 {
            self.scrolling = false;
            return false;
        }
        let b = self.grid_bounds.get();
        let lh = f32::from(self.metrics.line_height);
        let out =
            if edge < 0 { f32::from(b.origin.y - self.drag_at.y) } else { f32::from(self.drag_at.y - b.bottom()) };
        let lines = 1 + ((out / lh) as i32).min(2);
        self.session.scroll(if edge < 0 { lines } else { -lines });
        {
            let shown = self.session.shown();
            let mut term = shown.lock();
            let p = select::grid_point(&term, col, row);
            select::extend(&mut term, p, side);
        }
        self.last_cell = None;
        cx.notify();
        true
    }

    /// The release of a button held in the grid, wherever it happens.
    pub fn mouse_up(&mut self, ev: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.release(ev.position, ev.modifiers, cx);
    }

    fn release(&mut self, pos: Point<Pixels>, m: Modifiers, cx: &mut Context<Self>) {
        let Some(press) = self.press.take() else { return };
        self.scrolling = false;
        self._autoscroll = None;
        self.last_cell = None;
        match press {
            Press::Report(button) => {
                let (col, row, ..) = self.cell_at(pos);
                let mode = *self.session.shown().lock().mode();
                if let Some(bytes) = mouse::report(button, Kind::Release, col, row, mods(m), mode) {
                    self.session.write(&bytes);
                }
            }
            Press::Select => {
                let text = {
                    let shown = self.session.shown();
                    let mut term = shown.lock();
                    if select::finish(&mut term) { select::text(&term) } else { None }
                };
                // Linux: a selection is the primary selection (middle click pastes it anywhere).
                #[cfg(any(target_os = "linux", target_os = "freebsd"))]
                if let Some(text) = text {
                    cx.write_to_primary(ClipboardItem::new_string(text));
                }
                #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
                let _ = text; // no primary selection
            }
        }
        cx.notify();
    }

    /// Hover over the grid (no button held): links, and motion reports for apps that want every move (1003).
    fn mouse_move(&mut self, ev: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.press.is_some() {
            return; // the element's window listener has it
        }
        self.pointer = Some((ev.position, link_mod(&ev.modifiers)));
        let mode = *self.session.shown().lock().mode();
        if mode.contains(TermMode::MOUSE_MOTION) && !ev.modifiers.shift {
            let (col, row, side, _) = self.cell_at(ev.position);
            if self.last_cell.is_none_or(|(c, r, _)| (c, r) != (col, row)) {
                self.last_cell = Some((col, row, side));
                if let Some(bytes) = mouse::report(Button::None, Kind::Motion, col, row, mods(ev.modifiers), mode) {
                    self.session.write(&bytes);
                }
            }
        }
        let link = self.link_at(ev.position, link_mod(&ev.modifiers));
        self.set_hover(link, cx);
    }

    /// Ctrl pressed / released over the grid: paths start / stop being links.
    fn modifiers_changed(&mut self, ev: &ModifiersChangedEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some((pos, ctrl)) = self.pointer else { return };
        if ctrl != link_mod(&ev.modifiers) {
            self.pointer = Some((pos, link_mod(&ev.modifiers)));
            let link = self.link_at(pos, link_mod(&ev.modifiers));
            self.set_hover(link, cx);
        }
    }

    fn hover_changed(&mut self, hovered: &bool, _: &mut Window, cx: &mut Context<Self>) {
        if !hovered {
            self.pointer = None;
            if self.press.is_none() {
                self.last_cell = None;
            }
            self.set_hover(None, cx);
        }
    }
}

/// Find in the terminal: the bar's state, scans off the UI thread, stepping through matches.
impl TerminalView {
    /// Ctrl+Shift+H: opens the bar (prefilled with `query`, else a one-line selection) or focuses it again.
    pub fn open_find(&mut self, query: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        if self.find.is_none() {
            let prefill = query
                .or_else(|| select::text(&self.session.shown().lock()).filter(|s| !s.contains('\n') && s.len() <= 200));
            // Searches the lines on disk too: a replay stays open for it until the bar closes (at the bottom the live
            // terminal still shows; new output is replayed in before each scan).
            self.session.show_history();
            self.session.pin_history(true);
            self.find = Some(FindBar {
                edit: LineEdit::new(prefill.unwrap_or_default()),
                focus: cx.focus_handle(),
                case: false,
                regex: false,
                re: None,
                error: None,
                found: Found::default(),
                current: None,
                scanning: false,
                cancel: Default::default(),
                dirty_since: None,
                last_scan: Instant::now(),
                _scan: None,
                _rescan: None,
            });
            self.requery(cx);
        }
        if let Some(f) = &self.find {
            window.focus(&f.focus, cx);
        }
        cx.notify();
    }

    fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(f) = self.find.take() {
            f.cancel.store(true, Ordering::Relaxed);
        }
        self.session.pin_history(false);
        if self.session.shown().lock().grid().display_offset() == 0 {
            self.session.scroll_to_bottom(); // at the bottom: back to the live terminal
        }
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// The text or an option changed: new regex, new scan, the current match chosen afresh.
    fn requery(&mut self, cx: &mut Context<Self>) {
        let Some(f) = self.find.as_mut() else { return };
        let q = Query { text: f.edit.text.clone(), case: f.case, regex: f.regex };
        (f.re, f.error) = match q.build() {
            Ok(re) => (re.map(|r| Rc::new(RefCell::new(r))), None),
            Err(e) => (None, Some(e)),
        };
        f.found = Found::default();
        f.current = None;
        self.scan(false, cx);
    }

    /// New output while the bar is open: the viewport highlights follow by themselves (matched each paint); the
    /// whole-scrollback scan (count, Enter targets) re-runs after `RESCAN_QUIET` of quiet, at most `RESCAN_MAX`
    /// late. A running scan finishes (a few lines of drift beat a scan that never ends).
    fn output_changed(&mut self, cx: &mut Context<Self>) {
        let Some(f) = self.find.as_mut() else { return };
        if f.re.is_none() {
            return;
        }
        let now = Instant::now();
        let since = *f.dirty_since.get_or_insert(now);
        let gap = (f.last_scan + RESCAN_GAP).saturating_duration_since(now);
        let wait = RESCAN_QUIET.max(gap).min((since + RESCAN_MAX).saturating_duration_since(now));
        f._rescan = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |v, cx| v.scan(true, cx));
        }));
    }

    /// Scans the screen and scrollback on the background executor. `keep`: stay on the match nearest the current
    /// one (re-scan after output); else pick the first current match and scroll to it.
    fn scan(&mut self, keep: bool, cx: &mut Context<Self>) {
        let Some(f) = self.find.as_mut() else { return };
        f.cancel.store(true, Ordering::Relaxed);
        f._rescan = None;
        f.dirty_since = None;
        f.last_scan = Instant::now();
        let Some(re) = f.re.as_ref() else {
            f.scanning = false;
            f._scan = None;
            return cx.notify();
        };
        let mut re = re.borrow().clone();
        let cancel = Arc::new(AtomicBool::new(false));
        f.cancel = cancel.clone();
        f.scanning = true;
        let term = self.session.search_target();
        let started = Instant::now();
        crate::perf::event("find start");
        let scan = cx.background_spawn(async move { find::search(&term, &mut re, &cancel) });
        f._scan = Some(cx.spawn(async move |this, cx| {
            let Some(found) = scan.await else { return };
            let _ = this.update(cx, |v, cx| {
                crate::perf::event_with(|| {
                    format!("find done {} matches {} ms", found.matches.len(), started.elapsed().as_millis())
                });
                let Some(f) = v.find.as_mut() else { return };
                let old = f.current_match();
                f.current = match old {
                    Some(m) if keep => find::nearest(&found.matches, *m.start()),
                    _ => find::initial(&v.session.search_target().lock(), &found.matches),
                };
                f.found = found;
                f.scanning = false;
                if !keep {
                    v.reveal_current();
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn reveal_current(&mut self) {
        if let Some(m) = self.find.as_ref().and_then(FindBar::current_match) {
            find::scroll_to(&mut self.session.search_target().lock(), &m);
        }
    }

    /// Enter (+1, newer) / Shift+Enter (-1, older), wrapping around.
    fn step(&mut self, dir: isize, cx: &mut Context<Self>) {
        let Some(f) = self.find.as_mut() else { return };
        let n = f.found.matches.len();
        if n == 0 {
            return;
        }
        f.current = Some(match f.current {
            Some(i) => (i as isize + dir).rem_euclid(n as isize) as usize,
            None => find::initial(&self.session.search_target().lock(), &f.found.matches).unwrap_or(0),
        });
        self.reveal_current();
        cx.notify();
    }

    pub fn toggle_find(&mut self, which: char, cx: &mut Context<Self>) {
        let Some(f) = self.find.as_mut() else { return };
        match which {
            'c' => f.case = !f.case,
            _ => f.regex = !f.regex,
        }
        self.requery(cx);
    }

    fn find_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let m = ks.modifiers;
        let Some(f) = self.find.as_mut() else { return };
        match ks.key.as_str() {
            "enter" if !m.control && !m.alt => self.step(if m.shift { -1 } else { 1 }, cx),
            "escape" => self.close_find(window, cx),
            "c" | "r" if m.alt && !m.control => self.toggle_find(ks.key.chars().next().unwrap_or('r'), cx),
            _ => {
                let before = f.edit.text.clone();
                match f.edit.key(ks, cx) {
                    Edit::Changed if f.edit.text != before => self.requery(cx),
                    Edit::Changed | Edit::Moved => cx.notify(), // the caret moved
                    // Unhandled keys stay in the bar (bound shortcuts were matched before this handler).
                    Edit::Ignored | Edit::Cancel | Edit::Submit => {}
                }
            }
        }
        cx.stop_propagation();
    }

    fn find_bar(&self, f: &FindBar, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme::get();
        let focused = f.focus.is_focused(window);
        let n = f.found.matches.len();
        let count = match (&f.error, f.re.is_some(), n, f.current) {
            (Some(_), ..) => "Invalid regex".to_string(),
            (_, false, ..) => String::new(),
            (_, _, 0, _) if f.scanning => "…".into(),
            (_, _, 0, _) => "No results".into(),
            (_, _, n, cur) => format!(
                "{} / {n}{}",
                cur.map_or("?".into(), |i| (i + 1).to_string()),
                if f.found.capped { "+" } else { "" }
            ),
        };
        let button = |id: &'static str, glyph: &'static str, hint: &'static str| {
            div()
                .id(id)
                .flex_none()
                .size(z(22.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(z(radius::SM))
                .cursor_pointer()
                .hover(|s| s.bg(t.bg.hover))
                .child(ui::icon(glyph, 14., t.text.muted))
                .tooltip(ui::tip(hint))
        };
        let input = div()
            .id("find-input")
            .flex_1()
            .min_w_0()
            .child(ui::text_input(&f.edit, focused, "Find in terminal"))
            .when_some(f.error.clone(), |d, e| d.tooltip(ui::tip(e)));
        div()
            .absolute()
            .top(z(space::MD))
            .right(z(space::XL))
            .w(z(420.))
            .flex()
            .items_center()
            .gap(z(space::XS))
            .p(z(space::XS))
            .rounded(z(radius::LG))
            .bg(t.bg.elevated)
            .border_1()
            .border_color(if f.error.is_some() { t.state.error } else { t.border.strong })
            .text_size(z(text_size::SM))
            .text_color(t.text.primary)
            .cursor_default()
            .track_focus(&f.focus)
            .on_key_down(cx.listener(Self::find_key))
            // Clicks on the bar stay on the bar (the grid below would take focus and start a selection).
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|v, _, window, cx| {
                    if let Some(f) = &v.find {
                        window.focus(&f.focus, cx);
                    }
                    cx.stop_propagation();
                }),
            )
            .child(input)
            .child(
                div()
                    .flex_none()
                    .min_w(z(64.))
                    .text_size(z(text_size::XS))
                    .text_color(if f.error.is_some() { t.state.error } else { t.text.dim })
                    .child(count),
            )
            .child(
                ui::toggle("find-case", "Aa", f.case, "Match case  Alt+C")
                    .on_click(cx.listener(|v, _: &ClickEvent, _, cx| v.toggle_find('c', cx))),
            )
            .child(
                ui::toggle("find-regex", ".*", f.regex, "Regular expression  Alt+R")
                    .on_click(cx.listener(|v, _: &ClickEvent, _, cx| v.toggle_find('r', cx))),
            )
            .child(
                button("find-prev", icon::CHEVRON_UP, "Previous (older)  Shift+Enter")
                    .on_click(cx.listener(|v, _: &ClickEvent, _, cx| v.step(-1, cx))),
            )
            .child(
                button("find-next", icon::CHEVRON_DOWN, "Next (newer)  Enter")
                    .on_click(cx.listener(|v, _: &ClickEvent, _, cx| v.step(1, cx))),
            )
            .child(
                button("find-close", icon::CLOSE, "Close  Esc")
                    .on_click(cx.listener(|v, _: &ClickEvent, window, cx| v.close_find(window, cx))),
            )
    }
}

/// Text the OS composed (Windows: WM_CHAR, IME results) goes to the shell as typed. Registered on Windows only: on
/// Linux `key_char` is already composed and gpui would hand the same text to an input handler too.
// ponytail: no IME preedit shown (marked text is ignored until committed); add `bounds_for_range` and marked text
// if CJK input needs the candidate window at the cursor.
impl EntityInputHandler for TerminalView {
    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        None
    }

    fn selected_text_range(&mut self, _: bool, _: &mut Window, _: &mut Context<Self>) -> Option<UTF16Selection> {
        None
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        None
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {}

    fn replace_text_in_range(&mut self, _: Option<Range<usize>>, text: &str, _: &mut Window, cx: &mut Context<Self>) {
        if !text.is_empty() && !self.session.is_exited() {
            self.type_bytes(text.as_bytes(), cx);
            self.maybe_interrupt(text.as_bytes(), cx);
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        _: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        None
    }

    fn character_index_for_point(&mut self, _: Point<Pixels>, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        None
    }
}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::perf::event("term view render");
        let t = theme::get();
        let cursor_off = self.blink(window, cx);
        let banner = self.banner.as_ref().map(|b| {
            let (glyph, label, cmd, hint) = match b {
                Banner::Resume(cmd) => {
                    (icon::RESUMABLE, "Resume Claude session?", Some(cmd.clone()), "Enter resume · Esc plain shell")
                }
                Banner::Gone => (icon::WARNING, "That Claude session no longer exists.", None, "Esc to dismiss"),
            };
            div()
                .flex()
                .gap(z(space::MD))
                .child(ui::icon(glyph, 14., t.accent))
                .child(div().flex_none().child(label))
                .children(cmd.map(|c| {
                    div().flex_1().min_w_0().truncate().font_family(MONO_FONT).text_color(t.text.muted).child(c)
                }))
                .child(ui::hint(hint))
                // Exactly one terminal row tall: the grid is one row shorter while it's shown.
                .flex_none()
                .items_center()
                .overflow_hidden()
                .h(self.metrics.line_height)
                .line_height(self.metrics.line_height)
                .px(z(space::LG))
                .bg(t.bg.elevated)
                .border_b_1()
                .border_color(t.border.subtle)
                .text_color(t.text.primary)
                .text_size(z(text_size::SM))
        });
        // The shell exited (Ctrl+D, `exit`): its terminal is gone. A screen over it offers a new one (Enter) or
        // closing the session.
        let exited = self.session.is_exited().then(|| {
            let id = cx.entity_id();
            let ws = self.workspace.clone();
            let detail: gpui::SharedString = match self.session.exit_code() {
                Some(0) | None => "The shell exited.".into(),
                Some(c) => format!("The shell exited with code {c}.").into(),
            };
            let failed = self.session.exit_code().is_some_and(|c| c != 0);
            div()
                .absolute()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(z(space::LG))
                .bg(t.terminal.bg)
                .cursor_default()
                .child(
                    div()
                        .size(z(48.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(z(radius::LG))
                        .bg(t.bg.elevated)
                        .border_1()
                        .border_color(t.border.subtle)
                        .child(ui::icon(icon::TERMINAL, 22., if failed { t.state.error } else { t.text.dim })),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(z(space::XS))
                        .child(
                            div()
                                .text_size(z(15.))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(t.text.primary)
                                .child("Terminal closed"),
                        )
                        .child(div().text_size(z(text_size::SM)).text_color(t.text.muted).child(detail)),
                )
                .child(
                    div()
                        .flex()
                        .gap(z(space::MD))
                        .child(ui::button("exited-new", "Open new terminal", true, true).on_click(cx.listener(
                            move |v, _: &gpui::ClickEvent, window, cx| {
                                let _ = v.workspace.update(cx, |w, cx| w.restart(id, window, cx));
                            },
                        )))
                        .child(ui::button("exited-close", "Close session", false, true).on_click(
                            // Not `cx.listener`: closing reads this view, which a listener holds (gpui panics).
                            move |_, window, cx| {
                                let _ = ws.update(cx, |w, cx| w.close_exited(id, window, cx));
                            },
                        )),
                )
                .child(div().text_size(z(text_size::XS)).text_color(t.text.dim).child("Enter opens a new terminal"))
        });
        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(t.terminal.bg)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .when(cfg!(windows), |d| {
                let (focus, view) = (self.focus.clone(), cx.entity());
                d.child(
                    gpui::canvas(
                        |_, _, _| {},
                        move |bounds, _, window, cx| {
                            window.handle_input(&focus, gpui::ElementInputHandler::new(bounds, view), cx)
                        },
                    )
                    .absolute()
                    .size_full(),
                )
            })
            .on_scroll(cx.listener(Self::scroll))
            .children(banner)
            // Not under the exited screen: a click there must reach this div (focus) and the pane around it.
            .children((!self.session.is_exited()).then(|| {
                div()
                    .id("grid")
                    .flex_1()
                    .min_h_0()
                    .pl(z(PADDING))
                    .pt(z(PADDING))
                    .map(|d| if self.hover.is_some() { d.cursor_pointer() } else { d.cursor_text() })
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
                    .on_mouse_down(MouseButton::Middle, cx.listener(Self::mouse_down))
                    .on_mouse_down(MouseButton::Right, cx.listener(Self::mouse_down))
                    .on_mouse_move(cx.listener(Self::mouse_move))
                    .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
                    .on_mouse_up(MouseButton::Middle, cx.listener(Self::mouse_up))
                    .on_mouse_up(MouseButton::Right, cx.listener(Self::mouse_up))
                    .on_modifiers_changed(cx.listener(Self::modifiers_changed))
                    .on_hover(cx.listener(Self::hover_changed))
                    .child(TerminalElement::new(
                        self.session.clone(),
                        self.metrics.clone(),
                        self.grid_bounds.clone(),
                        self.hover.as_ref().map(|l| (l.start, l.end)),
                        self.press.is_some().then(|| cx.entity().downgrade()),
                        self.find.as_ref().and_then(|f| Some((f.re.clone()?, f.current_match()))),
                        cursor_off,
                    ))
            }))
            .children(self.history_scrollbar(cx))
            .children(exited)
            .children(self.find.as_ref().map(|f| self.find_bar(f, window, cx)))
    }
}

impl TerminalView {
    /// The scrollback's scrollbar on the right edge (the workspace keeps its room beside the grid): where the view
    /// is in the history, dragged to scroll through it. None without history (a fresh shell, a full-screen app).
    fn history_scrollbar(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let (history, offset) = self.session.scroll_pos();
        if history == 0 {
            return None;
        }
        let lh = self.metrics.line_height;
        let (session, me) = (self.session.clone(), cx.entity().downgrade());
        let set: crate::scrollbar::SetOffset = Rc::new(move |px: Pixels, cx: &mut gpui::App| {
            // The thumb's top as rows from the history's top; history may have grown since the paint.
            let (history, _) = session.scroll_pos();
            let top = ((px / lh).round().max(0.) as usize).min(history);
            session.scroll_to(history - top);
            let _ = me.update(cx, |_, cx| cx.notify());
        });
        Some(crate::scrollbar::vscrollbar(lh * (history - offset) as f32, lh * history as f32, self.sdrag.clone(), set))
    }
}

/// Left/top inset of the grid; the workspace subtracts it when computing cols/rows.
pub const PADDING: f32 = 12.; // space::LG: the prompt lines up with the session header above it
