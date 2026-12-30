//! Projects in the UI: the New session picker (fuzzy over remembered projects, or path mode with directory
//! completion), the group-header dropdowns and the project rename/defaults dialogs. The model is `projects.rs`.

use gpui::{
    AnyElement, ClickEvent, FontWeight, HighlightStyle, MouseMoveEvent, Pixels, Point, SharedString, StyledText,
    UniformListScrollHandle, anchored, deferred, div, uniform_list,
};

use super::*;
use crate::projects;
use crate::theme::{self, MONO_FONT, radius, space, text_size, z};
use crate::ui::{self, icon};

pub(super) struct Picker {
    pub edit: LineEdit,
    /// "Start claude" toggle.
    pub claude: bool,
    pub rows: Vec<PickRow>,
    pub sel: usize,
    pub scroll: UniformListScrollHandle,
    /// Path mode: the listed directory and its subdirectory names (read off-thread, once per directory).
    listing: Option<(PathBuf, Vec<String>)>,
    pub error: Option<String>,
    /// The own group the session opens in.
    group: Option<u64>,
    /// Picking a project for History (the Command Center with no session open), not a new session.
    for_history: bool,
    /// Windows: the installed WSL distros (listed off-thread when the picker opens), offered as rows.
    distros: Vec<String>,
    /// Each project's newest past Claude sessions (read off-thread when the picker opens), listed under it.
    history: HashMap<PathBuf, Recent>,
}

/// A project's newest past sessions, with what History needs to resume one safely.
pub(super) struct Recent {
    entries: Vec<crate::history::Entry>,
    running: crate::history::Running,
    /// A claude outside this app runs in the project.
    busy: bool,
}

/// Past sessions listed under each project in the picker.
const RECENT_PER_PROJECT: usize = 3;
/// Projects whose history the picker reads (the most recently used).
const RECENT_PROJECTS: usize = 20;

pub(super) enum PickRow {
    Project {
        root: PathBuf,
        name: String,
        /// Matched chars of `name`.
        hl: Vec<usize>,
        path: String,
        branch: Option<String>,
        last_used: i64,
        pinned: bool,
        auto: bool,
    },
    Dir {
        path: PathBuf,
        label: String,
    },
    /// A WSL distro: picking it starts path mode at its root (`\\wsl.localhost\<distro>\`).
    Distro(String),
    /// A past Claude session of the project above: picking resumes it (or switches to the tab that has it).
    Session {
        root: PathBuf,
        entry: crate::history::Entry,
        /// A tab here has it.
        open: bool,
    },
}

/// An open dropdown: under a group header button, or a session row's context menu.
pub(super) struct Menu {
    /// The project (group menus) or the session's directory.
    pub root: PathBuf,
    pub kind: MenuKind,
    pub at: Point<Pixels>,
    /// A button's bounds: the menu hangs below it, right edges aligned (above when there's no room), instead of
    /// at the pointer, where it covered its own button.
    pub target: Option<gpui::Bounds<Pixels>>,
    /// The keyboard selection (index into `menu_items`); the mouse only hovers.
    pub sel: Option<usize>,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum MenuKind {
    /// ▾: New session / with claude; in this own group.
    New(Option<u64>),
    /// ⋯: pin, rename, color, defaults, remove.
    Project,
    /// ⋯ → Color…: the theme's project palette.
    ProjectColor,
    /// An own group's ⋯ (root = its project, empty: for any).
    Group(u64),
    GroupColor(u64),
    /// A session's "Move to group…": the tab id.
    MoveTo(usize),
    /// Right click / Shift+F10 on a session row: the tab id.
    Session(usize),
    /// A terminal's context menu: its view (the session's own shell or an extra one).
    Terminal(EntityId),
    /// Right click on a dock's panel tab.
    Panel(crate::layout::Panel),
    /// The Changes panel's ⋯ and Commit ▾ (root = the repo).
    Git(GitMenu),
}

/// Project palette entries (`Theme::project` order; every theme keeps these hues): (menu action, name).
const COLORS: [(&str, &str); crate::projects::COLORS as usize] = [
    ("color0", "Green"),
    ("color1", "Amber"),
    ("color2", "Rose"),
    ("color3", "Teal"),
    ("color4", "Violet"),
    ("color5", "Orange"),
    ("color6", "Pink"),
    ("color7", "Blue"),
];

/// (action, label, one-line explanation)
/// (action, label, one-line explanation); the label can be built ("Switch to main and pull").
pub(super) type Item = (&'static str, SharedString, &'static str);

/// Up/Down over `n` items from `sel`, wrapping; nothing selected yet: Down takes the first, Up the last.
fn menu_step(sel: Option<usize>, n: usize, down: bool) -> Option<usize> {
    if n == 0 {
        return None;
    }
    Some(match (sel, down) {
        (None, true) => 0,
        (None, false) => n - 1,
        (Some(s), true) => (s + 1) % n,
        (Some(s), false) => (s + n - 1) % n,
    })
}

const PAGE: usize = 10;

const DUPLICATE_GROUP: Item = (
    "duplicate",
    SharedString::new_static("Duplicate group…"),
    "Another group for this project's sessions, to keep different work apart",
);

impl Workspace {
    /// Ctrl+Shift+T / the title-bar `+`: the picker, listing projects at once (no IO: all in memory).
    pub(super) fn open_new_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_picker(false, None, window, cx);
    }

    /// The picker; `for_history`: Enter opens the chosen project's History instead of a session. `group`: the own
    /// group the session opens in.
    pub(super) fn open_picker(
        &mut self,
        for_history: bool,
        group: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.menu = None;
        let picker = Picker {
            edit: LineEdit::new(""),
            claude: false,
            rows: Vec::new(),
            sel: 0,
            scroll: UniformListScrollHandle::new(),
            listing: None,
            error: None,
            group,
            for_history,
            distros: Vec::new(),
            history: HashMap::new(),
        };
        self.modal = Some(Modal::Picker(Box::new(picker)));
        self.refilter(cx);
        if !for_history {
            let roots: Vec<(PathBuf, PathBuf)> = self
                .projects
                .sorted()
                .into_iter()
                .take(RECENT_PROJECTS)
                .map(|i| {
                    let pr = &self.projects.0[i];
                    (pr.root.clone(), projects::worktrees_base(&pr.root, pr.worktrees_dir.as_deref()))
                })
                .collect();
            let cache = self.history.clone();
            cx.spawn(async move |this, cx| {
                let history = cx
                    .background_executor()
                    .spawn(async move {
                        let mut out = HashMap::new();
                        for (root, wt) in roots {
                            let (mut entries, running) = super::history_ui::list_history(&root, wt.clone(), &cache);
                            entries.truncate(RECENT_PER_PROJECT);
                            let busy = running.in_project(&root, &wt);
                            if !entries.is_empty() {
                                out.insert(root, Recent { entries, running, busy });
                            }
                        }
                        out
                    })
                    .await;
                let _ = this.update(cx, |w, cx| {
                    if let Some(Modal::Picker(p)) = &mut w.modal {
                        p.history = history;
                        w.refilter(cx);
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        #[cfg(windows)]
        cx.spawn(async move |this, cx| {
            let distros = cx.background_executor().spawn(async { git::wsl::distros() }).await;
            let _ = this.update(cx, |w, cx| {
                if let Some(Modal::Picker(p)) = &mut w.modal {
                    p.distros = distros;
                    w.refilter(cx);
                    cx.notify();
                }
            });
        })
        .detach();
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// Where relative paths typed in the picker start: the active session's directory.
    fn picker_cwd(&self) -> PathBuf {
        self.tabs.get(self.active).map_or_else(|| self.last_dir.clone(), |t| t.cwd.clone())
    }

    /// Recomputes the rows for the query; path mode lists the typed parent off-thread when it isn't cached.
    fn refilter(&mut self, cx: &mut Context<Self>) {
        let cwd = self.picker_cwd();
        let Some(Modal::Picker(p)) = &mut self.modal else { return };
        let q = p.edit.text.clone();
        p.error = None;
        p.sel = 0;
        if projects::is_path_query(&q) {
            let (dir, seg) = projects::split_path_query(&q, &home(), &cwd);
            match &p.listing {
                Some((d, names)) if *d == dir => {
                    p.rows = projects::complete(names, &seg)
                        .into_iter()
                        .map(|n| PickRow::Dir { path: dir.join(n), label: n.to_string() })
                        .collect();
                }
                _ => {
                    p.rows.clear();
                    let d = dir.clone();
                    cx.spawn(async move |this, cx| {
                        let names = cx.background_executor().spawn({
                            let d = d.clone();
                            async move { projects::list_dirs(&d) }
                        });
                        let names = names.await;
                        let _ = this.update(cx, |w, cx| {
                            if let Some(Modal::Picker(p)) = &mut w.modal {
                                p.listing = Some((d, names));
                                w.refilter(cx);
                                cx.notify();
                            }
                        });
                    })
                    .detach();
                }
            }
        } else {
            let q = q.trim();
            let mut scored: Vec<(i32, PickRow)> = self
                .projects
                .sorted()
                .into_iter()
                .filter_map(|i| {
                    let pr = &self.projects.0[i];
                    let (name, path) = (pr.display(), tilde(&pr.root));
                    let (score, hl) = projects::match_project(q, &name, &path)?;
                    let row = PickRow::Project {
                        root: pr.root.clone(),
                        name,
                        hl,
                        path,
                        branch: pr.branch.clone(),
                        last_used: pr.last_used,
                        pinned: pr.pinned,
                        auto: pr.auto_claude,
                    };
                    Some((score, row))
                })
                .collect();
            if !q.is_empty() {
                scored.sort_by_key(|(s, _)| std::cmp::Reverse(*s)); // stable: pinned / recent order breaks ties
            }
            let ids = |w: &Self| w.tabs.iter().filter_map(|t| t.claude_session.clone()).collect::<Vec<_>>();
            let mut held = ids(self);
            held.extend(crate::windows::in_others(self.window_id(), cx, ids));
            let Some(Modal::Picker(p)) = &mut self.modal else { return };
            p.rows.clear();
            for (_, row) in scored {
                let mut sessions = Vec::new();
                if let PickRow::Project { root, .. } = &row
                    && let Some(r) = p.history.get(root)
                {
                    for e in &r.entries {
                        let open = held.contains(&e.id);
                        sessions.push(PickRow::Session { root: root.clone(), entry: e.clone(), open });
                    }
                }
                p.rows.push(row);
                p.rows.extend(sessions);
            }
            let ql = q.to_lowercase();
            p.rows.extend(
                p.distros
                    .iter()
                    .filter(|d| d.to_lowercase().contains(&ql) || "wsl".contains(&ql))
                    .map(|d| PickRow::Distro(d.clone())),
            );
        }
        if let Some(Modal::Picker(p)) = &self.modal {
            p.scroll.scroll_to_item(0, gpui::ScrollStrategy::Top);
        }
    }

    pub(super) fn picker_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        let Some(Modal::Picker(p)) = &mut self.modal else { return };
        let ks = &ev.keystroke;
        let m = ks.modifiers;
        let n = p.rows.len();
        let moved = |p: &mut Picker, to: usize| {
            p.sel = to.min(n.saturating_sub(1));
            p.scroll.scroll_to_item(p.sel, gpui::ScrollStrategy::Center);
        };
        match ks.key.as_str() {
            "escape" => return self.close_modal(window, cx),
            "up" => moved(p, p.sel.saturating_sub(1)),
            "down" => moved(p, p.sel + 1),
            "pageup" => moved(p, p.sel.saturating_sub(PAGE)),
            "pagedown" => moved(p, p.sel + PAGE),
            "enter" => return self.picker_open(None, m.shift, crate::keys::primary(&m), window, cx),
            "tab" => self.picker_complete(cx),
            "c" if crate::keys::primary(&m) && m.shift => p.claude = !p.claude,
            _ => {
                if p.edit.key(ks, cx) == Edit::Changed {
                    self.refilter(cx);
                }
            }
        }
        cx.notify();
    }

    /// Tab: a project row → its path (into path mode); path mode → the common prefix of the candidates, else the
    /// selected directory + `/`.
    fn picker_complete(&mut self, cx: &mut Context<Self>) {
        let Some(Modal::Picker(p)) = &mut self.modal else { return };
        let q = p.edit.text.clone();
        let base = &q[..q.rfind(['/', '\\']).map_or(0, |i| i + 1)];
        let seg = &q[base.len()..];
        let next = match p.rows.get(p.sel) {
            Some(PickRow::Project { root, .. }) => format!("{}/", tilde(root)),
            Some(PickRow::Dir { label, .. }) => {
                let labels: Vec<&str> = p
                    .rows
                    .iter()
                    .filter_map(|r| if let PickRow::Dir { label, .. } = r { Some(label.as_str()) } else { None })
                    .collect();
                let common = projects::common_prefix(&labels);
                if labels.len() > 1 && common.len() > seg.len() {
                    format!("{base}{common}")
                } else {
                    format!("{base}{label}/")
                }
            }
            Some(PickRow::Distro(d)) => wsl_root(d),
            Some(PickRow::Session { .. }) | None => return,
        };
        p.edit = LineEdit::new(next);
        self.refilter(cx);
    }

    /// Enter / a click: a session in the row's project or directory (`ix` None: the selection). With no rows in
    /// path mode the typed path itself, if it is a directory (checked off-thread).
    /// Plain Enter / click → the setup dialog; Ctrl → open at once; Shift → at once with claude.
    pub(super) fn picker_open(
        &mut self,
        ix: Option<usize>,
        shift: bool,
        direct: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let direct = direct || shift;
        let cwd = self.picker_cwd();
        let Some(Modal::Picker(p)) = &mut self.modal else { return };
        let claude = (p.claude || shift).then_some(true);
        let (for_history, group) = (p.for_history, p.group);
        let dir = match p.rows.get(ix.unwrap_or(p.sel)) {
            Some(PickRow::Project { root, .. }) => root.clone(),
            Some(PickRow::Dir { path, .. }) => path.clone(),
            Some(PickRow::Session { root, entry, .. }) => {
                let (root, entry) = (root.clone(), entry.clone());
                let (running, busy) =
                    p.history.get(&root).map_or_else(Default::default, |r| (r.running.clone(), r.busy));
                self.resume_entry(root, group, entry, &running, busy, window, cx);
                return;
            }
            Some(PickRow::Distro(d)) => {
                // Into the distro: its directories to pick from.
                p.edit = LineEdit::new(wsl_root(d));
                self.refilter(cx);
                cx.notify();
                return;
            }
            None if projects::is_path_query(&p.edit.text) => {
                let (dir, seg) = projects::split_path_query(&p.edit.text, &home(), &cwd);
                let typed = dir.join(seg);
                cx.spawn_in(window, async move |this, cx| {
                    let ok = cx.background_executor().spawn({
                        let t = typed.clone();
                        async move { t.is_dir() }
                    });
                    let ok = ok.await;
                    let _ = this.update_in(cx, |w, window, cx| {
                        if ok && for_history {
                            w.open_history(typed, None, window, cx);
                        } else if ok && !direct {
                            w.open_setup(typed, group, window, cx);
                        } else if ok {
                            w.modal = None;
                            w.new_session_with(typed, SessionOpts { claude, group, ..Default::default() }, window, cx);
                        } else if let Some(Modal::Picker(p)) = &mut w.modal {
                            p.error = Some(format!("Not a directory: {}", typed.display()));
                            cx.notify();
                        }
                    });
                })
                .detach();
                return;
            }
            None => return,
        };
        if for_history {
            return self.open_history(dir, None, window, cx);
        }
        if !direct {
            return self.open_setup(dir, group, window, cx);
        }
        self.modal = None;
        self.new_session_with(dir, SessionOpts { claude, group, ..Default::default() }, window, cx);
        cx.notify();
    }

    pub(super) fn open_menu(&mut self, root: PathBuf, kind: MenuKind, at: Point<Pixels>, cx: &mut Context<Self>) {
        self.menu = Some(Menu { root, kind, at, target: None, sel: None });
        cx.notify();
    }

    /// Tab `i`'s context menu at `at` (right click), or under its row with the first item selected (Shift+F10).
    pub(super) fn open_session_menu(
        &mut self,
        i: usize,
        at: Option<Point<Pixels>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(self.modal, Some(Modal::Rename { .. } | Modal::RemoteRename { .. })) {
            self.commit_rename(window, cx);
        }
        let Some(t) = self.tabs.get(i).filter(|_| self.modal.is_none()) else { return };
        let keyboard = at.is_none();
        // Sessions not shown: below the title bar, by the edge of its dock.
        let at = at.or(self.active_row.get()).unwrap_or_else(|| {
            let x = match self.settings.layout.sessions {
                crate::layout::Dock::Left => z(16.),
                crate::layout::Dock::Right => window.viewport_size().width - z(16. + 260.),
            };
            gpui::point(x, z(theme::height::TITLE_BAR + theme::height::HEADER))
        });
        // Focus stays where it is: the root's capture-phase `modal_key` gets the keys anyway, and Esc returns to the
        // terminal untouched (no cursor repaint).
        self.menu = Some(Menu {
            root: t.cwd.clone(),
            kind: MenuKind::Session(t.id),
            at,
            target: None,
            sel: keyboard.then_some(0),
        });
        cx.notify();
    }

    /// Right click in a terminal (Shift+right click while its app takes the mouse): Copy / Paste / Select all.
    pub fn open_terminal_menu(&mut self, view_id: EntityId, at: Point<Pixels>, cx: &mut Context<Self>) {
        self.menu = Some(Menu { root: PathBuf::new(), kind: MenuKind::Terminal(view_id), at, target: None, sel: None });
        cx.notify();
    }

    /// The open menu's items (the same list is drawn and walked by the keyboard).
    fn menu_items(&self, menu: &Menu, cx: &gpui::App) -> Vec<Item> {
        match menu.kind {
            MenuKind::New(_) => vec![
                ("setup", "New session…".into(), "Name it, or give it its own git worktree"),
                ("new", "New session".into(), ""),
                ("claude", "New session with claude".into(), ""),
            ],
            MenuKind::Project => {
                let pinned = self.projects.get(&menu.root).is_some_and(|p| p.pinned);
                let mut v = vec![
                    if pinned {
                        ("pin", "Unpin".into(), "The group disappears when its last session closes")
                    } else {
                        ("pin", "Pin to sidebar".into(), "Keep this group in the sidebar even with no sessions")
                    },
                    ("rename", "Rename…".into(), "The name shown in the sidebar and the picker"),
                    ("color", "Color…".into(), "The dot by its name and its sessions' branch icons"),
                    DUPLICATE_GROUP,
                    ("defaults", "Defaults…".into(), "Start claude, its flags, worktree setup command and location"),
                    ("worktrees", "Worktrees…".into(), "List, open or clean up this repo's git worktrees"),
                    ("history", "History…".into(), "Past Claude sessions started here: search, resume"),
                ];
                if self.projects.get(&menu.root).is_some() {
                    v.push((
                        "remove",
                        "Remove from recent projects".into(),
                        "Forget it in the picker; files and open sessions stay",
                    ));
                }
                v
            }
            MenuKind::Group(_) => {
                let mut v: Vec<Item> = vec![
                    ("rename", "Rename…".into(), "The name shown in the sidebar"),
                    ("color", "Color…".into(), "The dot by its name"),
                ];
                if menu.root != Path::new("") {
                    v.extend([
                        DUPLICATE_GROUP,
                        ("defaults", "Project defaults…".into(), "Shared by all groups of this project"),
                        ("worktrees", "Worktrees…".into(), "List, open or clean up this repo's git worktrees"),
                        ("history", "History…".into(), "Past Claude sessions started here: search, resume"),
                    ]);
                }
                v.push((
                    "remove",
                    "Remove group".into(),
                    "Its sessions stay open and go back to their projects' groups",
                ));
                v
            }
            MenuKind::MoveTo(id) => {
                let Some(i) = self.tab_idx(id) else { return Vec::new() };
                let cur = self.group_key(i);
                let hint = |k: &GroupKey| if *k == cur { "current" } else { "" };
                self.move_targets(i).iter().map(|k| ("move_to", self.group_label(k).0.into(), hint(k))).collect()
            }
            MenuKind::ProjectColor | MenuKind::GroupColor(_) => {
                let cur = match menu.kind {
                    MenuKind::GroupColor(id) => self.own_group(id).map(|g| g.color),
                    _ => self.projects.get(&menu.root).and_then(|p| p.color),
                };
                COLORS
                    .iter()
                    .enumerate()
                    .map(|(i, &(a, name))| (a, name.into(), if cur == Some(i as u8) { "current" } else { "" }))
                    .collect()
            }
            MenuKind::Terminal(id) => {
                let view = self.terminal(id);
                let mut v = Vec::new();
                if view.is_some_and(|v| v.read(cx).has_selection()) {
                    v.push(("copy", "Copy".into(), crate::keys::sub("Ctrl+Shift+C")));
                }
                v.push(("paste", "Paste".into(), crate::keys::sub("Ctrl+Shift+V")));
                v.push(("select_all", "Select all".into(), ""));
                v
            }
            MenuKind::Git(kind) => self.git_menu_items(&menu.root, kind, cx),
            MenuKind::Panel(p) => vec![match self.settings.layout.dock_of(p) {
                crate::layout::Dock::Left => ("move", "Move to right dock".into(), ""),
                crate::layout::Dock::Right => ("move", "Move to left dock".into(), ""),
            }],
            MenuKind::Session(id) => {
                let Some(i) = self.tab_idx(id) else { return Vec::new() };
                let t = &self.tabs[i];
                let exited = t.view.as_ref().is_some_and(|v| v.read(cx).session.is_exited());
                let resumable = t.claude_session.is_some() && (exited || self.agent(i).state == agent::State::NoAgent);
                let files = !self.tracker.view(id as u32).touched.is_empty();
                let mut v = vec![
                    ("rename", "Rename".into(), ""),
                    ("close", "Close session".into(), ""),
                    ("restart", "Restart shell".into(), ""),
                    (
                        "duplicate",
                        "Duplicate".into(),
                        "A new session in the same directory, with the project's defaults",
                    ),
                ];
                if t.custom.is_some() {
                    v.insert(
                        1,
                        ("auto-name", "Reset to automatic name".into(), "Use Claude's title or the first prompt"),
                    );
                }
                if self.move_targets(i).len() > 1 {
                    v.push(("move", "Move to group…".into(), ""));
                }
                // A window's only session would leave an empty one behind.
                if self.tabs.len() > 1 {
                    v.push(("new-window", "Move to new window".into(), "or drag it out of this one"));
                }
                if crate::windows::others(self.window_id(), cx) {
                    v.push(("other-window", "Move to other window".into(), "the one used last"));
                }
                if resumable {
                    v.push(("resume", "Resume Claude session".into(), ""));
                }
                if self.has_unread(i, cx) {
                    v.push(("read", "Mark as read".into(), ""));
                }
                v.push(("copy", "Copy path".into(), ""));
                v.push(("open", "Open folder in file manager".into(), ""));
                if files {
                    v.push((
                        "forget",
                        "Forget agent's files".into(),
                        "Clears this agent's file list; no file is touched",
                    ));
                }
                v
            }
        }
    }

    /// Keys while a menu is open (capture phase): arrows walk it, Enter runs the selection, Esc closes; nothing else
    /// gets through.
    pub(super) fn menu_key(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = &self.menu else { return };
        match key {
            "escape" => self.menu = None,
            "up" | "down" => {
                let n = self.menu_items(menu, cx).len();
                let sel = menu_step(menu.sel, n, key == "down");
                if let Some(m) = &mut self.menu {
                    m.sel = sel;
                }
            }
            "enter" => {
                let picked = menu.sel.and_then(|s| Some((s, self.menu_items(menu, cx).get(s)?.0)));
                if let Some((n, action)) = picked {
                    return self.menu_action(n, action, window, cx);
                }
            }
            _ => return,
        }
        cx.notify();
    }

    /// `n`: the item's place in the menu.
    fn menu_action(&mut self, n: usize, action: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.menu.take() else { return };
        let root = menu.root;
        if let MenuKind::Terminal(id) = menu.kind {
            if let Some(view) = self.terminal(id) {
                view.update(cx, |v, cx| match action {
                    "copy" => v.copy(cx),
                    "paste" => v.paste_clipboard(cx),
                    "select_all" => v.select_all(cx),
                    _ => {}
                });
            }
            return cx.notify();
        }
        if let MenuKind::Git(_) = menu.kind {
            self.git_menu_action(root, action, window, cx);
            return cx.notify();
        }
        if let MenuKind::Panel(p) = menu.kind {
            if action == "move" {
                self.move_panel(p, self.settings.layout.dock_of(p).other(), cx);
            }
            return cx.notify();
        }
        if let MenuKind::GroupColor(id) = menu.kind {
            let ix = COLORS.iter().position(|(a, _)| *a == action);
            if let (Some(ix), Some(g)) = (ix, self.own_groups.iter_mut().find(|g| g.id == id)) {
                g.color = ix as u8;
                self.mark_dirty(cx);
            }
            return cx.notify();
        }
        if let MenuKind::MoveTo(id) = menu.kind {
            if let Some(i) = self.tab_idx(id)
                && let Some(to) = self.move_targets(i).get(n)
            {
                self.move_session(i, to, None, cx);
            }
            return cx.notify();
        }
        if let MenuKind::ProjectColor = menu.kind {
            if let Some(ix) = COLORS.iter().position(|(a, _)| *a == action) {
                if self.projects.get(&root).is_none() {
                    self.projects.touch(&root, now_secs());
                }
                if let Some(p) = self.projects.get_mut(&root) {
                    p.color = Some(ix as u8);
                }
                self.mark_dirty(cx);
            }
            return cx.notify();
        }
        if let MenuKind::Session(id) = menu.kind {
            if action == "move" {
                // The groups open where the menu was; opened by keyboard, it stays there.
                let (kind, sel) = (MenuKind::MoveTo(id), menu.sel.map(|_| 0));
                self.menu = Some(Menu { root, kind, at: menu.at, target: menu.target, sel });
            } else if let Some(i) = self.tab_idx(id) {
                self.session_action(i, action, root, window, cx);
            }
            return cx.notify();
        }
        let group = match menu.kind {
            MenuKind::Group(id) => Some(id),
            MenuKind::New(group) => group,
            _ => None,
        };
        match action {
            // The palette opens where the menu was.
            "color" => {
                let kind = group.map_or(MenuKind::ProjectColor, MenuKind::GroupColor);
                self.menu = Some(Menu { root, kind, at: menu.at, target: menu.target, sel: None })
            }
            "duplicate" => self.ask_new_group(Some(root), window, cx),
            "setup" => self.open_setup(root, group, window, cx),
            "worktrees" => self.open_worktrees(root, group, window, cx),
            "history" => self.open_history(root, group, window, cx),
            "new" | "claude" => {
                let opts = SessionOpts { claude: Some(action == "claude"), group, ..Default::default() };
                self.new_session_with(root, opts, window, cx);
            }
            "pin" => {
                if self.projects.get(&root).is_none() {
                    self.projects.touch(&root, now_secs());
                }
                if let Some(p) = self.projects.get_mut(&root) {
                    p.pinned = !p.pinned;
                }
                self.mark_dirty(cx);
            }
            "rename" => {
                // Prefilled with what is shown now (fix a typo, or clear it for the folder name).
                self.modal = Some(match group {
                    Some(id) => {
                        let edit = LineEdit::new(self.group_label(&GroupKey::Own(id)).0);
                        Modal::GroupName { group, project: None, edit }
                    }
                    None => {
                        let edit = LineEdit::new(self.project_name(&root));
                        Modal::ProjectRename { root, edit }
                    }
                });
                window.focus(&self.focus, cx);
            }
            "defaults" => {
                let p = self.projects.get(&root).cloned().unwrap_or_default();
                let flags = p.claude_args.iter().map(|a| crate::projects::flag_word(a)).collect::<Vec<_>>().join(" ");
                self.modal = Some(Modal::ProjectDefaults(Box::new(Defaults {
                    root,
                    auto: p.auto_claude,
                    flags: LineEdit::new(flags),
                    setup: LineEdit::new(p.setup_cmd.clone().unwrap_or_default()),
                    wt_dir: LineEdit::new(p.worktrees_dir.as_deref().map(tilde).unwrap_or_default()),
                    focus: 1,
                })));
                window.focus(&self.focus, cx);
            }
            "remove" if group.is_some() => self.remove_group(group.unwrap_or_default(), cx),
            "remove" => {
                self.projects.remove(&root);
                self.mark_dirty(cx);
            }
            _ => {}
        }
        cx.notify();
    }

    fn session_action(&mut self, i: usize, action: &str, dir: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        match action {
            "rename" => self.start_rename(i, window, cx),
            "auto-name" => self.reset_name(i, cx),
            "close" => self.close_session(i, false, window, cx),
            "restart" => self.close_session(i, true, window, cx),
            "duplicate" => self.duplicate(i, window, cx),
            "resume" => self.resume_one(i, window, cx),
            "read" => self.mark_read(i, cx),
            "new-window" => self.move_to_window(i, crate::windows::To::New(None), cx),
            "other-window" => self.move_to_window(i, crate::windows::To::Other, cx),
            "copy" => cx.write_to_clipboard(gpui::ClipboardItem::new_string(dir.display().to_string())),
            "open" => open_folder(dir),
            "forget" => {
                self.tracker.clear(self.tabs[i].id as u32);
                self.sync_panel(cx);
            }
            _ => {}
        }
    }

    /// The group header's `+`: the setup dialog (Shift: a session right away per the project's default), or a
    /// session per the setting (Shift: the other claude choice). A group for any project asks for the project first.
    pub(super) fn group_plus(&mut self, key: &GroupKey, shift: bool, window: &mut Window, cx: &mut Context<Self>) {
        let group = key.own();
        let Some(root) = self.group_root(key) else { return self.open_picker(false, group, window, cx) };
        let project_default = self.projects.get(&root).is_some_and(|p| p.auto_claude);
        let Some(claude) = self.settings.plus_opens.claude(project_default, shift) else {
            return self.open_setup(root, group, window, cx);
        };
        self.new_session_with(root, SessionOpts { claude: Some(claude), group, ..Default::default() }, window, cx);
    }

    /// The dropdown (deferred: drawn above everything) and, below it, a full-window layer that closes it on any
    /// click outside.
    pub(super) fn menu_view(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.menu.as_ref()?;
        let t = theme::get();
        let (items, sel) = (self.menu_items(menu, cx), menu.sel);
        let swatch = |action: &str| {
            let ix = COLORS.iter().position(|(a, _)| *a == action);
            let ix = ix.filter(|_| matches!(menu.kind, MenuKind::ProjectColor | MenuKind::GroupColor(_)))?;
            Some(div().flex_none().size(z(10.)).rounded_full().bg(theme::project_color(ix)))
        };
        let card = div()
            .occlude()
            .min_w(z(200.))
            .py(z(space::XS))
            .rounded(z(radius::LG))
            .bg(t.bg.elevated)
            .border_1()
            .border_color(t.border.strong)
            .shadow_lg()
            .text_size(z(text_size::SM))
            .max_w(z(340.))
            // One line per item. The hint says what kind it is: a mark of the current choice is a tick, a shortcut
            // sits on the right, an explanation is the row's tooltip. An item without an action is a disabled note.
            .children(items.into_iter().enumerate().map(|(n, (action, label, hint))| {
                let current = matches!(hint, "current" | "Shown now");
                let shortcut = hint.starts_with("Ctrl");
                let disabled = action.is_empty();
                div()
                    .id(("menu-item", n))
                    .mx(z(space::XS))
                    .px(z(space::SM))
                    .h(z(26.))
                    .flex()
                    .items_center()
                    .gap(z(space::SM))
                    .rounded(z(radius::SM))
                    .when(sel == Some(n), |d| d.bg(t.bg.hover))
                    .when(disabled, |d| d.text_color(t.text.faint).cursor_not_allowed())
                    .when(!disabled, |d| {
                        d.cursor_pointer()
                            .text_color(if action == "remove" { t.state.error } else { t.text.primary })
                            .hover(|s| s.bg(t.bg.hover))
                            .on_click(
                                cx.listener(move |w, _: &ClickEvent, window, cx| w.menu_action(n, action, window, cx)),
                            )
                    })
                    .children(swatch(action))
                    .child(div().flex_1().min_w_0().truncate().child(label))
                    .when(current, |d| d.child(ui::icon(ui::icon::CHECK, 12., t.accent)))
                    .when(shortcut, |d| {
                        d.child(
                            div()
                                .flex_none()
                                .pl(z(space::LG))
                                .text_size(z(text_size::XS))
                                .text_color(t.text.dim)
                                .child(hint),
                        )
                    })
                    .when(!hint.is_empty() && !current && !shortcut, |d| d.tooltip(ui::tip(hint)))
            }));
        Some(
            div()
                .absolute()
                .size_full()
                .occlude()
                .on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(|w, _, _, cx| {
                        w.menu = None;
                        cx.notify();
                    }),
                )
                .on_mouse_down(
                    gpui::MouseButton::Right,
                    cx.listener(|w, _, _, cx| {
                        w.menu = None;
                        cx.notify();
                    }),
                )
                .on_mouse_down(
                    gpui::MouseButton::Middle,
                    cx.listener(|w, _, _, cx| {
                        w.menu = None;
                        cx.notify();
                    }),
                )
                .child(
                    deferred(match menu.target {
                        Some(b) => anchored()
                            .anchor(gpui::Anchor::TopRight)
                            .attach(b, gpui::Anchor::BottomRight)
                            .offset(gpui::point(z(0.), z(space::XS)))
                            .snap_to_window()
                            .child(card),
                        None => anchored().position(menu.at).snap_to_window().child(card),
                    })
                    .with_priority(1),
                )
                .into_any_element(),
        )
    }

    /// The picker card: search row, project/directory list, hints.
    pub(super) fn picker_view(&self, p: &Picker, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let t = theme::get();
        let path_mode = projects::is_path_query(&p.edit.text);
        let chrome = 2. * space::LG + 36. + 2. * space::MD + 32. + if p.error.is_some() { 24. } else { 0. };
        let h = palette_height(window, chrome, p.rows.len());
        let toggle = div()
            .id("picker-claude")
            .flex_none()
            .flex()
            .items_center()
            .gap(z(space::XS))
            .cursor_pointer()
            .text_size(z(text_size::XS))
            .text_color(if p.claude { t.text.primary } else { t.text.muted })
            .child(ui::check_box(p.claude))
            .child("Start claude")
            .tooltip(ui::tip(crate::keys::sub("Start claude in the new session (Ctrl+Shift+C; Shift+Enter for once)")))
            .on_click(cx.listener(|w, _: &ClickEvent, _, cx| {
                if let Some(Modal::Picker(p)) = &mut w.modal {
                    p.claude = !p.claude;
                    cx.notify();
                }
            }));
        let search = div()
            .flex()
            .items_center()
            .gap(z(space::SM))
            .px(z(space::MD))
            .py(z(space::SM))
            .rounded(z(radius::MD))
            .bg(t.bg.input)
            .border_1()
            .border_color(t.accent)
            .text_size(z(text_size::MD))
            .child(ui::icon(
                if path_mode {
                    icon::FOLDER
                } else if p.for_history {
                    icon::SEARCH
                } else {
                    icon::PLUS
                },
                14.,
                t.text.dim,
            ))
            .child(ui::line_text(
                &p.edit,
                true,
                if p.for_history {
                    "Whose Claude sessions? Search projects, or type a path (/ ~ .)"
                } else {
                    "Search projects, or type a path (/ ~ .)"
                },
            ))
            .when(!p.for_history, |d| d.child(toggle));
        let n = p.rows.len();
        let list = uniform_list(
            "picker-rows",
            n,
            cx.processor(|w: &mut Workspace, range: std::ops::Range<usize>, _window, cx| {
                let Some(Modal::Picker(p)) = &w.modal else { return Vec::new() };
                range.map(|i| picker_row(p, i, now_secs(), cx)).collect()
            }),
        )
        .track_scroll(&p.scroll)
        .flex_1();
        let empty = if n == 0 {
            Some(div().p(z(space::LG)).text_size(z(text_size::SM)).text_color(t.text.dim).child(if path_mode {
                if p.edit.text.ends_with(['/', '\\']) {
                    "No subdirectories. Enter opens this directory."
                } else {
                    "No match. Enter opens the typed path if it is a directory."
                }
            } else if self.projects.0.is_empty() {
                "No projects yet: type a path (/ ~ .) to open one."
            } else {
                "No project matches."
            }))
        } else {
            None
        };
        div()
            .w(z(720.))
            .h(h)
            .p(z(space::LG))
            .flex()
            .flex_col()
            .gap(z(space::MD))
            .occlude()
            .rounded(z(radius::XL))
            .bg(t.bg.elevated)
            .border_1()
            .border_color(t.border.strong)
            .shadow_lg()
            .child(search)
            .child(div().flex_1().min_h_0().flex().flex_col().child(list).children(empty))
            .children(p.error.clone().map(|e| div().text_size(z(text_size::SM)).text_color(t.state.error).child(e)))
            .child({
                // What Enter would open: a row, or a typed path (checked when clicked).
                let ready = n > 0 || path_mode;
                // A session row selected: one button, which switches to it.
                let on_session = matches!(p.rows.get(p.sel), Some(PickRow::Session { .. }));
                let open = |id, label, primary, shift: bool, direct: bool| {
                    ui::button(id, label, primary, ready).when(ready, |b| {
                        b.on_click(cx.listener(move |w, _: &ClickEvent, window, cx| {
                            w.picker_open(None, shift, direct, window, cx)
                        }))
                    })
                };
                div()
                    .flex()
                    .items_center()
                    .gap(z(space::SM))
                    .child(div().flex_1().min_w_0().text_size(z(text_size::XS)).text_color(t.text.dim).child(
                        if p.for_history {
                            "↑↓ select · Enter show its session history · Tab complete · Esc"
                        } else if on_session {
                            "↑↓ select · Enter resume this session · Esc"
                        } else {
                            crate::keys::sub(
                                "↑↓ select · Enter set up… · Ctrl+Enter open now · Shift+Enter with claude · Tab · Esc",
                            )
                        },
                    ))
                    .map(|d| {
                        if p.for_history {
                            d.child(open("pick-history", "Show history", true, false, false))
                        } else if on_session {
                            d.child(open("pick-resume", "Resume", true, false, false))
                        } else {
                            d.child(open("pick-open", "Open", false, false, true))
                                .child(open("pick-claude", "Open with claude", false, true, true))
                                .child(open("pick-setup", "Set up…", true, false, false))
                        }
                    })
            })
            .into_any_element()
    }
}

/// Path mode at a WSL distro's root.
fn wsl_root(distro: &str) -> String {
    format!(r"\\wsl.localhost\{distro}\")
}

/// One height for every picker row (a uniform list): a project on one line, its sessions below it. The branch
/// switcher's rows too: the palettes look and behave as one.
pub(super) const ROW_H: f32 = 32.;

/// A palette (the new session picker, the branch switcher) is as tall as its rows, a short list a short card, up to
/// 560 px or the window. `chrome`: everything but the rows.
pub(super) fn palette_height(window: &Window, chrome: f32, rows: usize) -> Pixels {
    let rows = (rows.max(2) as f32) * ROW_H;
    (window.viewport_size().height - z(160.)).min(z(560.)).min(z(chrome + rows)).max(z(160.))
}

fn picker_row(p: &Picker, i: usize, now: i64, cx: &mut Context<Workspace>) -> AnyElement {
    let t = theme::get();
    let selected = i == p.sel;
    let row = div()
        .id(("pick", i))
        .w_full()
        .flex()
        .items_center()
        .gap(z(space::MD))
        .h(z(ROW_H))
        .px(z(space::MD))
        .rounded(z(radius::MD))
        .cursor_pointer()
        .when(selected, |d| d.bg(t.bg.selected))
        .when(!selected, |d| d.hover(|s| s.bg(t.bg.hover)))
        .on_mouse_move(cx.listener(move |w, _: &MouseMoveEvent, _, cx| {
            if let Some(Modal::Picker(p)) = &mut w.modal
                && p.sel != i
            {
                p.sel = i;
                cx.notify();
            }
        }))
        .on_click(cx.listener(move |w, ev: &ClickEvent, window, cx| {
            w.picker_open(Some(i), ev.modifiers().shift, crate::keys::primary(&ev.modifiers()), window, cx)
        }));
    match &p.rows[i] {
        PickRow::Project { name, hl, path, branch, last_used, pinned, auto, .. } => {
            // Matched chars bold + accent.
            let hl: Vec<_> = hl
                .iter()
                .filter_map(|&c| name.char_indices().nth(c).map(|(b, ch)| b..b + ch.len_utf8()))
                .map(|r| {
                    (
                        r,
                        HighlightStyle {
                            color: Some(t.accent.into()),
                            font_weight: Some(FontWeight::BOLD),
                            ..Default::default()
                        },
                    )
                })
                .collect();
            row.child(ui::icon(
                if *pinned { icon::PIN } else { icon::FOLDER },
                14.,
                if *pinned { t.accent } else { t.text.dim },
            ))
            // A line between projects groups each with its sessions.
            .when(i > 0, |d| {
                d.relative()
                    .child(div().absolute().top_0().left(z(space::MD)).right(z(space::MD)).h(z(1.)).bg(t.border.subtle))
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_baseline()
                    .gap(z(space::MD))
                    .child(
                        div()
                            .flex_none()
                            .max_w(z(260.))
                            .truncate()
                            .text_size(z(text_size::MD))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(t.text.primary)
                            .child(StyledText::new(SharedString::from(name.clone())).with_highlights(hl)),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(z(text_size::XS))
                            .text_color(t.text.dim)
                            .child(path.clone()),
                    ),
            )
            .when(*auto, |d| d.child(div().flex_none().child(ui::icon(icon::GENERATE, 12., t.text.dim))))
            .children(branch.clone().map(|b| {
                div()
                    .flex_none()
                    .max_w(z(180.))
                    .flex()
                    .items_center()
                    .gap(z(space::XS))
                    .text_size(z(text_size::XS))
                    .text_color(t.text.muted)
                    .child(ui::icon(icon::BRANCH, 11., t.text.dim))
                    .child(div().truncate().font_family(MONO_FONT).child(b))
            }))
            .child(
                div()
                    .flex_none()
                    .w(z(36.))
                    .text_size(z(text_size::XS))
                    .text_color(t.text.dim)
                    .child(if *last_used > 0 { ui::fmt_ago(now - last_used) } else { String::new() }),
            )
            .into_any_element()
        }
        PickRow::Distro(d) => row
            .child(ui::icon(icon::TERMINAL, 14., t.text.dim))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(z(text_size::MD))
                    .text_color(t.text.primary)
                    .child(d.clone()),
            )
            .child(div().flex_none().text_size(z(text_size::XS)).text_color(t.text.dim).child("WSL"))
            .into_any_element(),
        PickRow::Session { entry, open, .. } => row
            // A tree guide under the project's icon, then the session in a quieter voice than its project.
            .child(
                div()
                    .flex_none()
                    .w(z(14.))
                    .h_full()
                    .flex()
                    .justify_center()
                    .child(div().w(z(1.)).h_full().bg(t.border.subtle)),
            )
            .child(ui::icon(if *open { icon::TERMINAL } else { icon::RESUMABLE }, 12., t.text.dim))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(z(text_size::SM))
                    .text_color(if selected { t.text.primary } else { t.text.muted })
                    .child(super::history_ui::label(entry).to_string()),
            )
            .when(*open, |d| {
                d.child(div().flex_none().text_size(z(text_size::XS)).text_color(t.text.dim).child("open"))
            })
            .child(
                div()
                    .flex_none()
                    .w(z(36.))
                    .text_size(z(text_size::XS))
                    .text_color(t.text.dim)
                    .child(ui::fmt_ago(now - entry.modified)),
            )
            .into_any_element(),
        PickRow::Dir { label, path } => row
            .child(ui::icon(icon::FOLDER, 14., t.text.dim))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(z(text_size::MD))
                    .text_color(t.text.primary)
                    .child(format!("{label}/")),
            )
            .child(
                div()
                    .flex_none()
                    .max_w(z(300.))
                    .truncate()
                    .text_size(z(text_size::XS))
                    .text_color(t.text.dim)
                    .child(tilde(path)),
            )
            .into_any_element(),
    }
}

/// Opens `dir` in the system's file manager. Waited on its own thread: no zombie, and a slow file manager never
/// holds the UI.
pub(crate) fn open_folder(dir: PathBuf) {
    std::thread::spawn(move || {
        // Explorer exits with 1 even when it opened the folder.
        let opener = if cfg!(windows) { "explorer.exe" } else { "xdg-open" };
        let status = git::cmd(opener)
            .arg(&dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        if !status.as_ref().is_ok_and(|s| s.success() || cfg!(windows)) {
            eprintln!("open folder {}: {status:?}", dir.display());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::menu_step;

    #[test]
    fn menu_keys_wrap() {
        assert_eq!(menu_step(None, 3, true), Some(0));
        assert_eq!(menu_step(None, 3, false), Some(2));
        assert_eq!(menu_step(Some(2), 3, true), Some(0));
        assert_eq!(menu_step(Some(0), 3, false), Some(2));
        assert_eq!(menu_step(Some(1), 3, true), Some(2));
        assert_eq!(menu_step(None, 0, true), None);
    }
}
