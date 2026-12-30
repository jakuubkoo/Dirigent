//! The app's windows: one `Workspace` each, with what must exist only once beside them (the Claude Code hooks, desktop
//! notifications, requests from other processes and machines, the state file) and the moving of sessions between them.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    AnyWindowHandle, App, Bounds, Entity, Global, Pixels, Point, Window, WindowBounds, WindowDecorations, WindowId,
    WindowOptions, point, prelude::*, px, size,
};

use crate::agent::Hub;
use crate::persist::{self, State};
use crate::remote::HostReq;
use crate::settings::{self, Settings};
use crate::workspace::{Start, Workspace};

const SAVE_DEBOUNCE: Duration = Duration::from_millis(500);
/// Wayland: how long after a drop outside a window the pointer may take to show up in another one.
const DROP_WAIT: Duration = Duration::from_millis(150);

/// What the windows share.
#[derive(Clone)]
pub struct Shared {
    /// Claude Code hooks/statusLine receiver; None if the runtime dir/socket couldn't be set up.
    pub agents: Option<Rc<Hub>>,
    pub notifier: Rc<dyn crate::notify::Notifier>,
    /// Files each tab's agent changed (sidebar summary, Changes filter, tree marks).
    pub tracker: Arc<crate::changes::Tracker>,
    /// Settings → Remote: whether other machines may attach (the attach endpoint reads it).
    pub remote_gate: Arc<crate::remote::Gate>,
    /// Transcripts read for History (per file version, for the app's lifetime).
    pub history: Arc<crate::history::Cache>,
    pub watched: crate::git_panel::Watched,
    /// The next session's id: hooks and notifications name a session by it, whichever window has it.
    pub next_tab: Rc<Cell<usize>>,
    /// Connected hosts so far (`Remote::no`).
    pub hosts_made: Rc<Cell<u32>>,
    /// What `appearance.backdrop = auto` means here (`blur::decide`).
    pub auto_blur: bool,
    /// Runs without a window (`--headless`), for other machines only.
    pub headless: bool,
}

#[derive(Clone)]
struct Open {
    handle: AnyWindowHandle,
    ws: Entity<Workspace>,
    /// Grows with each activation: the largest is the window used last.
    used: u64,
}

struct Windows {
    /// In the order they were opened.
    open: Vec<Open>,
    shared: Shared,
    state_path: PathBuf,
    save_pending: bool,
    /// Wayland: a session dropped outside its window (`dropped_out`), until it's known where.
    dropped: Option<(WindowId, usize)>,
}

impl Global for Windows {}

/// Starts what the windows share, then opens the saved ones.
pub fn start(
    saved: State,
    state_path: PathBuf,
    settings: (PathBuf, settings::Loaded),
    auto_blur: bool,
    launch: crate::cli::Launch,
    cx: &mut App,
) {
    let crate::cli::Launch { req, listener, sock, headless } = launch;
    let (tracker, tracker_wake) = crate::changes::Tracker::new();
    let agents = Hub::start(tracker.clone())
        .map_err(|e| eprintln!("dirigent: Claude Code integration disabled: {e}"))
        .ok()
        .map(Rc::new);
    let (notifier, clicks) = crate::notify::start(crate::agent::runtime_dir().join("icon.svg"), cx);
    let shared = Shared {
        agents: agents.clone(),
        notifier: notifier.into(),
        tracker,
        remote_gate: crate::remote::Gate::new(settings.1.parsed.settings.remote_accept),
        history: Default::default(),
        watched: Default::default(),
        next_tab: Rc::new(Cell::new(1)),
        hosts_made: Default::default(),
        auto_blur,
        headless,
    };
    let gate = shared.remote_gate.clone();
    cx.set_global(Windows { open: Vec::new(), shared, state_path, save_pending: false, dropped: None });

    cx.spawn(async move |cx| {
        while tracker_wake.recv().await.is_ok() {
            crate::perf::event("agent changes");
            cx.update(|cx| each(None, cx, |w, cx| w.changes_changed(cx)));
        }
    })
    .detach();
    cx.spawn(async move |cx| {
        loop {
            if cx.update(|cx| last_used(None, cx).is_some_and(|o| o.ws.read(cx).checks_updates())) {
                let latest = cx.background_executor().spawn(async { crate::update::latest() }).await;
                if let Some(v) = latest.filter(|v| *v > crate::update::current()) {
                    cx.update(|cx| each(None, cx, |w, cx| w.newer_release(v, cx)));
                }
            }
            cx.background_executor().timer(Duration::from_secs(3 * 3600)).await;
        }
    })
    .detach();
    let mut files = vec![];
    if let Some(hub) = agents {
        let (rx, dir) = (hub.changes.clone(), hub.dir.clone());
        cx.spawn(async move |cx| {
            while rx.recv().await.is_ok() {
                crate::perf::event("agent state change");
                cx.update(|cx| each(None, cx, |w, cx| w.agents_changed(cx)));
            }
        })
        .detach();
        cx.on_app_quit(move |_| {
            let _ = std::fs::remove_dir_all(&dir);
            async {}
        })
        .detach();
    }
    cx.spawn(async move |cx| {
        while let Ok(click) = clicks.recv().await {
            cx.update(|cx| {
                let to = find(cx, |w| w.has_notice(click.tab)).or_else(|| last_used(None, cx));
                if let Some(o) = to {
                    o.update(cx, |w, window, cx| w.open_from_notification(click, window, cx));
                }
            });
        }
    })
    .detach();
    if let Some(listener) = listener {
        let requests = crate::cli::serve(listener);
        cx.spawn(async move |cx| {
            while let Ok(inc) = requests.recv().await {
                let req = inc.req.clone();
                let done = cx.update(|cx| {
                    // The window with a session there, else the one used last.
                    let to = find(cx, |w| w.picked(&req).is_some()).or_else(|| last_used(None, cx))?;
                    to.update(cx, |w, window, cx| w.open_request(req, window, cx))
                });
                match done {
                    Some(r) => inc.reply(r),
                    None => return,
                }
            }
        })
        .detach();
        // Only the instance holding the single-instance socket serves attaches (another one would be a test run).
        let attach = hook::attach::bind(&sock).and_then(|l| {
            let file = l.path().map(std::path::Path::to_path_buf);
            Ok((crate::remote::serve(l, gate)?, file))
        });
        match attach {
            Ok((reqs, file)) => {
                cx.spawn(async move |cx| {
                    while let Ok(req) = reqs.recv().await {
                        cx.update(|cx| attach_request(req, cx));
                    }
                })
                .detach();
                files.extend(file);
            }
            Err(e) => eprintln!("dirigent: no attach endpoint (remote mode): {e}"),
        }
        files.push(sock);
    }
    cx.on_app_quit(move |cx| {
        for f in &files {
            let _ = std::fs::remove_file(f);
        }
        save_now(cx); // synchronous: the process is about to exit
        async {}
    })
    .detach();
    cx.on_window_closed(|cx, id| {
        let last = cx.global::<Windows>().open.len() < 2;
        if last {
            save_now(cx); // with its sessions: they come back
        }
        cx.global_mut::<Windows>().open.retain(|o| o.handle.window_id() != id);
        if last { cx.quit() } else { save_soon(cx) }
    })
    .detach();

    let mut more = saved.windows.clone();
    if std::env::var_os("DIRIGENT_RUN").is_some() {
        more.clear();
    }
    let (path, loaded) = settings;
    let first = Start { req: Some(req), restore: true };
    let main = open(saved.clone(), (path, loaded), first, None, cx).expect("open window");
    for w in more {
        let settings = main.ws.read(cx).loaded();
        if let Err(e) = open(saved.with_window(w), settings, Start { req: None, restore: true }, None, cx) {
            eprintln!("dirigent: couldn't open a saved window: {e}");
        }
    }
    main.update(cx, |_, window, _| window.activate_window());
}

/// Opens a window showing `state`. `display`: the screen its position is on (None: the primary one).
fn open(
    state: State,
    settings: (PathBuf, settings::Loaded),
    start: Start,
    display: Option<gpui::DisplayId>,
    cx: &mut App,
) -> Result<Open, String> {
    let shared = cx.global::<Windows>().shared.clone();
    let mut options = options(&state, &settings.1.parsed.settings, shared.auto_blur, cx);
    options.display_id = display;
    let mut opened = None;
    let out = &mut opened;
    cx.open_window(options, move |window, cx| {
        let ws = cx.new(|cx| Workspace::new(&state, settings, shared, window, cx));
        let open = Open { handle: window.window_handle(), ws: ws.clone(), used: next_use(cx) };
        cx.global_mut::<Windows>().open.push(open.clone());
        *out = Some(open);
        ws.update(cx, |w, cx| w.start(state, start, window, cx));
        ws
    })
    .map_err(|e| e.to_string())?;
    Ok(opened.expect("the window was built"))
}

fn options(state: &State, s: &Settings, auto_blur: bool, cx: &App) -> WindowOptions {
    // Wayland doesn't let clients place windows: only size + maximized/fullscreen take effect there.
    let window_bounds = match state.window {
        // A size saved while minimized (older builds) opens at the default instead of the minimum.
        Some(w) if w.w >= persist::MIN_WINDOW.0 && w.h >= persist::MIN_WINDOW.1 => {
            let b = Bounds { origin: point(px(w.x), px(w.y)), size: size(px(w.w), px(w.h)) }; // unscaled: the compositor's window size
            match w.mode {
                persist::WindowMode::Windowed => WindowBounds::Windowed(b),
                persist::WindowMode::Maximized => WindowBounds::Maximized(b),
                persist::WindowMode::Fullscreen => WindowBounds::Fullscreen(b),
            }
        }
        _ => WindowBounds::Windowed(Bounds::centered(None, size(px(1200.), px(750.)), cx)), // unscaled: window size
    };
    // As the app started: the setting applies after a restart.
    let custom = if cfg!(windows) {
        crate::window_chrome::WINDOWS_CUSTOM.load(std::sync::atomic::Ordering::Relaxed)
    } else {
        s.custom_title_bar
    };
    WindowOptions {
        window_bounds: Some(window_bounds),
        titlebar: Some(gpui::TitlebarOptions { appears_transparent: cfg!(windows) && custom, ..Default::default() }),
        window_decorations: Some(if custom && !cfg!(windows) {
            WindowDecorations::Client
        } else {
            WindowDecorations::Server
        }),
        window_background: crate::blur::appearance(s.backdrop, auto_blur),
        app_id: Some("dirigent".into()),
        // X11 only; on Wayland the dock takes the icon from dirigent.desktop (`--install-desktop`).
        icon: image::load_from_memory(crate::assets::APP_ICON_PNG).ok().map(|i| Arc::new(i.into_rgba8())),
        ..Default::default()
    }
}

impl Open {
    fn id(&self) -> WindowId {
        self.handle.window_id()
    }

    fn update<R>(
        &self,
        cx: &mut App,
        f: impl FnOnce(&mut Workspace, &mut Window, &mut gpui::Context<Workspace>) -> R,
    ) -> Option<R> {
        self.handle.update(cx, |_, window, cx| self.ws.update(cx, |w, cx| f(w, window, cx))).ok()
    }
}

fn next_use(cx: &App) -> u64 {
    cx.global::<Windows>().open.iter().map(|o| o.used).max().unwrap_or(0) + 1
}

/// The windows, the one used last first. `but`: without this one (its workspace may be in use by the caller).
fn by_use(but: Option<WindowId>, cx: &App) -> Vec<Open> {
    let mut v: Vec<Open> = cx.global::<Windows>().open.iter().filter(|o| Some(o.id()) != but).cloned().collect();
    v.sort_by_key(|o| std::cmp::Reverse(o.used));
    v
}

fn last_used(but: Option<WindowId>, cx: &App) -> Option<Open> {
    by_use(but, cx).into_iter().next()
}

fn find(cx: &App, f: impl Fn(&Workspace) -> bool) -> Option<Open> {
    by_use(None, cx).into_iter().find(|o| f(o.ws.read(cx)))
}

fn by_id(id: WindowId, cx: &App) -> Option<Open> {
    cx.global::<Windows>().open.iter().find(|o| o.id() == id).cloned()
}

fn each(but: Option<WindowId>, cx: &mut App, mut f: impl FnMut(&mut Workspace, &mut gpui::Context<Workspace>)) {
    for o in cx.global::<Windows>().open.clone() {
        if Some(o.id()) != but {
            o.ws.update(cx, |w, cx| f(w, cx));
        }
    }
}

/// Whether another window than `this` is open.
pub fn others(this: WindowId, cx: &App) -> bool {
    cx.global::<Windows>().open.iter().any(|o| o.id() != this)
}

/// Whether `f` holds for a workspace of another window than `this`.
pub fn any_other(this: WindowId, cx: &App, f: impl Fn(&Workspace) -> bool) -> bool {
    cx.global::<Windows>().open.iter().any(|o| o.id() != this && f(o.ws.read(cx)))
}

/// What `f` finds in the other windows than `this`.
pub fn in_others<T>(this: WindowId, cx: &App, f: impl Fn(&Workspace) -> Vec<T>) -> Vec<T> {
    cx.global::<Windows>().open.iter().filter(|o| o.id() != this).flat_map(|o| f(o.ws.read(cx))).collect()
}

/// The windows' commit boxes for the repo at `root`.
pub fn boxes(root: &std::path::Path, cx: &App) -> Vec<Entity<crate::commit_box::CommitBox>> {
    cx.global::<Windows>().open.iter().filter_map(|o| o.ws.read(cx).commit_box_of(root)).collect()
}

/// The end of a job `from` started: told in the window it is `wanted` in, `from` before another one (no longer there: its
/// sessions moved, or it closed), else in `from`.
pub fn deliver(
    from: WindowId,
    wanted: impl Fn(&Workspace) -> bool,
    cx: &mut App,
    f: impl FnOnce(&mut Workspace, &mut gpui::Context<Workspace>),
) {
    let from = by_id(from, cx);
    let here = from.clone().filter(|o| wanted(o.ws.read(cx)));
    if let Some(o) = here.or_else(|| find(cx, wanted)).or(from) {
        o.ws.update(cx, f);
    }
}

/// Does `f` later in the first other window it is `wanted` in; false: in none.
pub fn ask_other(
    this: WindowId,
    wanted: impl Fn(&Workspace, &App) -> bool,
    f: impl FnOnce(&mut Workspace, &mut Window, &mut gpui::Context<Workspace>) + 'static,
    cx: &mut App,
) -> bool {
    let Some(o) = by_use(Some(this), cx).into_iter().find(|o| wanted(o.ws.read(cx), cx)) else { return false };
    cx.defer(move |cx| {
        o.update(cx, f);
    });
    true
}

/// The window has the keyboard now.
pub fn used(this: WindowId, cx: &mut App) {
    let n = next_use(cx);
    if let Some(o) = cx.global_mut::<Windows>().open.iter_mut().find(|o| o.id() == this) {
        o.used = n;
    }
}

/// What all windows hold a copy of (projects, groups, review comments, …) changed in `this`: the others take it over.
pub fn share(this: WindowId, cx: &mut App) {
    if !others(this, cx) {
        return;
    }
    // Deferred: its workspace is in use now.
    cx.defer(move |cx| {
        let Some(from) = by_id(this, cx) else { return };
        let common = from.ws.read(cx).common();
        each(Some(this), cx, |w, cx| w.set_common(&common, cx));
    });
}

/// Settings (or the plugins and themes they name) changed in `this` window: the others apply them too.
pub fn share_settings(this: WindowId, new: Settings, cx: &mut App) {
    if others(this, cx) {
        cx.defer(move |cx| {
            let Some(from) = by_id(this, cx) else { return };
            let look = from.ws.read(cx).look();
            each(Some(this), cx, |w, cx| w.take_settings(new.clone(), Some(look.clone()), cx));
        });
    }
}

fn state(cx: &App) -> Option<State> {
    let mut all = by_use(None, cx).into_iter().map(|o| o.ws.read(cx).snapshot());
    let mut state = all.next()?;
    state.windows = all.map(State::into_window).collect();
    Some(state)
}

/// Saves the state a moment later (many changes: once).
pub fn save_soon(cx: &mut App) {
    if std::mem::replace(&mut cx.global_mut::<Windows>().save_pending, true) {
        return;
    }
    cx.spawn(async move |cx| {
        cx.background_executor().timer(SAVE_DEBOUNCE).await;
        let (path, state) = cx.update(|cx| {
            cx.global_mut::<Windows>().save_pending = false;
            (cx.global::<Windows>().state_path.clone(), state(cx))
        });
        let Some(state) = state else { return };
        match cx.background_executor().spawn(async move { persist::save(&path, &state) }).await {
            Ok(()) => crate::perf::event("state saved"),
            Err(e) => eprintln!("dirigent: saving state failed: {e}"),
        }
    })
    .detach();
}

fn save_now(cx: &mut App) {
    // None: the last window is closed, saved then.
    if let Some(state) = state(cx)
        && let Err(e) = persist::save(&cx.global::<Windows>().state_path, &state)
    {
        eprintln!("dirigent: saving state failed: {e}");
    }
}

/// A request from another machine's Dirigent attached to this one: for the window with that session; a new session
/// opens in the one used last.
fn attach_request(req: HostReq, cx: &mut App) {
    if let HostReq::List(tx) = req {
        let open = cx.global::<Windows>().open.clone();
        let rows = open.iter().flat_map(|o| o.ws.read(cx).remote_rows(cx)).collect();
        let _ = tx.send(together(rows, |r: &crate::remote::Info| (r.own_group, r.root.clone(), r.group.clone())));
        return;
    }
    let to = req.session().and_then(|id| find(cx, |w| w.has_session(id as usize))).or_else(|| last_used(None, cx));
    if let Some(o) = to {
        o.update(cx, |w, window, cx| w.attach_request(req, window, cx));
    }
}

/// Rows of one group next to each other, where its first one is (each window lists a group's sessions it has).
fn together<T, K: PartialEq>(rows: Vec<T>, key: impl Fn(&T) -> K) -> Vec<T> {
    let mut groups: Vec<(K, Vec<T>)> = Vec::new();
    for r in rows {
        let k = key(&r);
        match groups.iter_mut().find(|(g, _)| *g == k) {
            Some((_, v)) => v.push(r),
            None => groups.push((k, vec![r])),
        }
    }
    groups.into_iter().flat_map(|(_, v)| v).collect()
}

/// Where sessions move to.
#[derive(Clone, Copy)]
pub enum To {
    /// A new window, its corner near this point of the screen (None: beside the old one).
    New(Option<Point<Pixels>>),
    Window(WindowId),
    /// The window used last of the others.
    Other,
}

/// Moves sessions (tab ids) out of `from`, with what runs in them. `close`: `from` closes then, which it also does when
/// its last session went back to another window.
pub fn move_sessions(from: WindowId, ids: Vec<usize>, to: To, close: bool, cx: &mut App) {
    let Some(src) = by_id(from, cx) else { return };
    let dest = match to {
        To::New(at) => {
            let (state, settings) = {
                let w = src.ws.read(cx);
                (w.for_new_window(at), w.loaded())
            };
            // macOS: positions count from the window's own screen.
            let display = src.handle.update(cx, |_, w, cx| w.display(cx).map(|d| d.id())).ok().flatten();
            let display = display.filter(|_| cfg!(target_os = "macos"));
            open(state, settings, Start { req: None, restore: false }, display, cx)
                .map_err(|e| eprintln!("dirigent: couldn't open a window: {e}"))
                .ok()
        }
        To::Window(id) => by_id(id, cx),
        To::Other => last_used(Some(from), cx),
    };
    let Some(dest) = dest.filter(|d| d.id() != from) else { return };
    let Some((moved, boxes, show)) = src.update(cx, |w, window, cx| {
        let active = w.shown_session();
        let mut moved: Vec<_> = give_order(&ids, active).into_iter().filter_map(|id| w.give(id, window, cx)).collect();
        moved.sort_by_key(|m| ids.iter().position(|id| *id == m.id()));
        let show = active.filter(|id| ids.contains(id)).or(ids.last().copied());
        let boxes = w.give_commit_boxes(&moved, close || !matches!(to, To::New(_)) && w.idle());
        (moved, boxes, show)
    }) else {
        return;
    };
    dest.update(cx, |w, window, cx| {
        w.take_commit_boxes(boxes, cx);
        w.take(moved, show, window, cx);
        window.activate_window();
    });
    let empty = !matches!(to, To::New(_)) && src.ws.read(cx).idle();
    if close || empty {
        src.update(cx, |_, window, _| window.remove_window());
    }
}

/// The shown session leaves last: each time it goes, the next one is shown, which starts its shell and marks it as seen.
fn give_order(ids: &[usize], shown: Option<usize>) -> Vec<usize> {
    let mut order = ids.to_vec();
    order.sort_by_key(|id| Some(*id) == shown);
    order
}

/// A session row was dropped outside its window, at `at` in the window's coordinates: into the window there, else into a
/// new one.
pub fn dropped_out(tab: usize, at: Point<Pixels>, only: bool, window: &Window, cx: &mut App) {
    let from = window.window_handle().window_id();
    let display = window.display(cx);
    let at_home = window.bounds().origin + at;
    // macOS counts each window's position from its own screen: another screen's windows can't be told apart by it.
    let off_screen = cfg!(target_os = "macos") && display.as_ref().is_none_or(|d| !d.bounds().contains(&at_home));
    if on_wayland(window) || off_screen {
        // Clients don't know where their windows are. When the drop was over another one, the pointer moves there right
        // after it (`pointer_in`).
        cx.global_mut::<Windows>().dropped = Some((from, tab));
        cx.spawn(async move |cx| {
            cx.background_executor().timer(DROP_WAIT).await;
            cx.update(|cx| {
                if cx.global_mut::<Windows>().dropped.take_if(|d| *d == (from, tab)).is_some() && !only {
                    move_sessions(from, vec![tab], To::New(None), false, cx);
                }
            });
        })
        .detach();
        return;
    }
    let at = on_desktop(at_home, window);
    let display = display.map(|d| d.id());
    let mut open = by_use(Some(from), cx);
    // Overlapping windows: the frontmost.
    if let Some(stack) = cx.window_stack() {
        open.sort_by_key(|o| stack.iter().position(|h| h.window_id() == o.id()));
    }
    let over = |w: &Window, cx: &App| {
        let b = w.bounds();
        let same_screen = !cfg!(target_os = "macos") || w.display(cx).map(|d| d.id()) == display;
        same_screen && Bounds::from_corners(on_desktop(b.origin, w), on_desktop(b.bottom_right(), w)).contains(&at)
    };
    let hit = open
        .into_iter()
        .find(|o| o.ws.read(cx).visible() && o.handle.update(cx, |_, w, cx| over(w, cx)).unwrap_or(false));
    let to = match hit {
        Some(o) => To::Window(o.id()),
        None if only => return, // the same window again, only elsewhere
        None => To::New(Some(at_home)),
    };
    cx.defer(move |cx| move_sessions(from, vec![tab], to, false, cx));
}

/// The pointer moved in `this` window: a session dropped outside another one a moment ago was dropped here.
pub fn pointer_in(this: WindowId, cx: &mut App) {
    if cx.global::<Windows>().dropped.is_some_and(|(from, _)| from != this)
        && let Some((from, tab)) = cx.global_mut::<Windows>().dropped.take()
    {
        cx.defer(move |cx| move_sessions(from, vec![tab], To::Window(this), false, cx));
    }
}

/// Windows: a window's coordinates are divided by its screen's scaling, so two windows compare only in real pixels.
fn on_desktop(p: Point<Pixels>, w: &Window) -> Point<Pixels> {
    if cfg!(windows) { p * w.scale_factor() } else { p }
}

#[cfg(target_os = "linux")]
fn on_wayland(window: &Window) -> bool {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    HasWindowHandle::window_handle(window).is_ok_and(|h| matches!(h.as_raw(), RawWindowHandle::Wayland(_)))
}

#[cfg(not(target_os = "linux"))]
fn on_wayland(_: &Window) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::{give_order, together};

    #[test]
    fn the_shown_session_leaves_last() {
        assert_eq!(give_order(&[1, 2, 3], Some(2)), [1, 3, 2]);
        assert_eq!(give_order(&[1, 3], Some(2)), [1, 3]); // stays
    }

    #[test]
    fn a_group_in_two_windows_is_one_group_for_a_client() {
        let rows = vec![("a", 1), ("b", 2), ("a", 3), ("c", 4), ("b", 5)];
        assert_eq!(together(rows, |r| r.0), [("a", 1), ("a", 3), ("b", 2), ("b", 5), ("c", 4)]);
    }
}
