//! Read-only git UI: the repo store (one watcher per repo, shared by its tabs), the right-side changes panel and
//! the diff view shown over the terminal. Both views are separate entities rendered with `.cached(..)` and only
//! virtualized lists (`uniform_list`): a 10k-line diff shapes only the rows on screen.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use async_channel::{Receiver, Sender};
use git::layout::{DLine, Engine, Layout, SplitRow};
use git::{FileChange, LineKind, Status};
use gpui::{
    ClickEvent, Context, FocusHandle, Focusable, HighlightStyle, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, StyledText, UniformListScrollHandle, WeakEntity, Window, div, prelude::*,
    uniform_list,
};

use crate::review::Comment;
use crate::scrollbar::{self, scrollbar};
use crate::settings::{DiffEngine, DiffMode, SplitStyle};
use crate::theme::{self, MONO_FONT, height, radius, space, text_size, z};
use crate::ui::{self, icon, line_counts, tip};
use crate::workspace::Workspace;
use syntax::structural::Fail;

/// One watcher per repo root, refcounted by the tabs whose cwd is in it. The last tab leaving drops it (and its
/// inotify watches).
pub struct Repos {
    map: HashMap<PathBuf, Entry>,
    news: Arc<News>,
    /// Gets every status (per-agent changed files), on the watcher threads.
    tracker: Arc<crate::changes::Tracker>,
    watched: Watched,
}

/// What the watchers tell one window.
struct News {
    /// Pinged (bounded(1), coalescing) after any watcher's refresh.
    ping: Sender<()>,
    /// Directories whose listing changed (from all repo watchers and the window's `DirWatcher`), for file trees.
    dirty: Mutex<HashSet<PathBuf>>,
    /// Repos where any listing may have changed (`git::Update::relist`).
    relist: Mutex<HashSet<PathBuf>>,
}

impl News {
    fn report(&self, dirs: Vec<PathBuf>) {
        if !dirs.is_empty() {
            self.dirty.lock().unwrap().extend(dirs);
        }
        let _ = self.ping.try_send(());
    }
}

struct Entry {
    watch: Rc<Watch>,
    tabs: usize,
}

/// The watched repos of all windows: one watcher per repo, however many windows show it (the tracker counts a
/// repo's file events against one watcher).
pub type Watched = Rc<RefCell<HashMap<PathBuf, std::rc::Weak<Watch>>>>;

pub struct Watch {
    repo: git::Repo,
    watcher: git::Watcher,
    /// The repo's file list (quick open, content search): built on first use, then patched on the watcher thread
    /// from each update's changed directories.
    index: IndexSlot,
    windows: Arc<Mutex<Vec<std::sync::Weak<News>>>>,
    /// Last: dropped after the watcher.
    _untrack: Untrack,
}

struct Untrack(Arc<crate::changes::Tracker>, PathBuf);

impl Drop for Untrack {
    fn drop(&mut self) {
        self.0.remove_repo(&self.1);
    }
}

/// None until first used.
pub type IndexSlot = Arc<Mutex<Option<git::index::Index>>>;

impl Repos {
    pub fn new(tracker: Arc<crate::changes::Tracker>, watched: Watched) -> (Self, Receiver<()>) {
        let (ping, rx) = async_channel::bounded(1);
        let news = Arc::new(News { ping, dirty: Default::default(), relist: Default::default() });
        (Self { map: HashMap::new(), news, tracker, watched }, rx)
    }

    pub fn acquire(&mut self, repo: git::Repo) {
        if let Some(e) = self.map.get_mut(&repo.root) {
            e.tabs += 1;
            return;
        }
        // Another window watches it already.
        let had = self.watched.borrow().get(&repo.root).and_then(|w| w.upgrade());
        if let Some(watch) = had {
            watch.windows.lock().unwrap().push(Arc::downgrade(&self.news));
            self.map.insert(repo.root, Entry { watch, tabs: 1 });
            self.news.report(Vec::new());
            return;
        }
        let windows = Arc::new(Mutex::new(vec![Arc::downgrade(&self.news)]));
        let (tracker, root, told) = (self.tracker.clone(), repo.root.clone(), windows.clone());
        let index: IndexSlot = Default::default();
        let ix = index.clone();
        let on_update = move |u: git::Update| {
            tracker.status(&root, u.status, u.settled);
            if !u.dirs.is_empty()
                && let Some(ix) = ix.lock().unwrap().as_mut()
            {
                ix.refresh(&u.dirs);
            }
            // Batches of only ignored paths are reported for the tracker; the UI has nothing to do then.
            if !(u.refreshed || u.relist || !u.dirs.is_empty()) {
                return;
            }
            for w in told.lock().unwrap().iter().filter_map(|w| w.upgrade()) {
                if u.relist {
                    w.relist.lock().unwrap().insert(root.clone());
                }
                w.report(u.dirs.clone());
            }
        };
        match git::Watcher::start(repo.clone(), on_update) {
            Ok(watcher) => {
                self.tracker.add_repo(&repo.root, watcher.received());
                if git::wsl::of(&repo.root).is_some() {
                    self.tracker.set_toucher(&repo.root, watcher.toucher());
                }
                let root = repo.root.clone();
                let _untrack = Untrack(self.tracker.clone(), root.clone());
                let watch = Rc::new(Watch { repo, watcher, index, windows, _untrack });
                let mut watched = self.watched.borrow_mut();
                watched.retain(|_, w| w.strong_count() > 0);
                watched.insert(root.clone(), Rc::downgrade(&watch));
                self.map.insert(root, Entry { watch, tabs: 1 });
            }
            Err(e) => eprintln!("dirigent: can't watch {}: {e}", repo.root.display()),
        }
    }

    pub fn release(&mut self, root: &Path) {
        if let Some(e) = self.map.get_mut(root) {
            e.tabs -= 1;
            if e.tabs == 0 {
                let mine = Arc::as_ptr(&self.news);
                e.watch.windows.lock().unwrap().retain(|w| !std::ptr::eq(w.as_ptr(), mine));
                self.map.remove(root);
            }
        }
    }

    /// Keeps `root` watched while a session on it moves to another window.
    pub fn hold(&self, root: &Path) -> Option<Rc<Watch>> {
        self.map.get(root).map(|e| e.watch.clone())
    }

    /// A callback that records changed directories and pings the UI (for watcher threads).
    pub fn reporter(&self) -> impl Fn(Vec<PathBuf>) + Send + 'static {
        let news = self.news.clone();
        move |dirs| news.report(dirs)
    }

    pub fn take_dirty_dirs(&self) -> HashSet<PathBuf> {
        std::mem::take(&mut *self.news.dirty.lock().unwrap())
    }

    /// Repos whose shown directories all need listing again.
    pub fn take_relist(&self) -> Vec<PathBuf> {
        self.news.relist.lock().unwrap().drain().collect()
    }

    pub fn status(&self, root: &Path) -> Option<Arc<Status>> {
        self.map.get(root)?.watch.watcher.latest()
    }

    /// The repo's file index slot (None: no watcher for that root).
    pub fn index(&self, root: &Path) -> Option<IndexSlot> {
        self.map.get(root).map(|e| e.watch.index.clone())
    }

    pub fn repo(&self, root: &Path) -> Option<&git::Repo> {
        self.map.get(root).map(|e| &e.watch.repo)
    }

    /// Changes whenever the repo's `git status` ran again (an open diff re-reads then).
    pub fn refreshes(&self, root: &Path) -> u64 {
        self.map.get(root).map_or(0, |e| e.watch.watcher.refreshes())
    }

    pub fn roots(&self) -> impl Iterator<Item = &PathBuf> {
        self.map.keys()
    }

    /// Refreshes `root` from other threads; only for repos without watches (inside WSL).
    pub fn toucher(&self, root: &Path) -> Option<git::Toucher> {
        self.map.get(root).filter(|_| git::wsl::of(root).is_some()).map(|e| e.watch.watcher.toucher())
    }

    pub fn refresh(&self, root: &Path) {
        if let Some(e) = self.map.get(root) {
            e.watch.watcher.refresh();
        }
    }

    #[cfg(test)]
    fn watched(&self) -> Vec<(PathBuf, usize)> {
        let mut v: Vec<_> = self.map.iter().map(|(k, e)| (k.clone(), e.tabs)).collect();
        v.sort();
        v
    }
}

/// What the panel shows for the active tab.
#[derive(Clone)]
pub enum PanelView {
    NoSession,
    /// Repo discovery still running (or the tab isn't spawned).
    Pending,
    NotRepo,
    GitMissing,
    /// `agent`: the tab's agent ran (its changed files and the This agent / All choice).
    Repo {
        root: PathBuf,
        status: Option<Arc<Status>>,
        agent: Option<AgentFiles>,
        /// Git writes: running / failed (with retry).
        ops: Box<crate::git_ops::OpsView>,
        commit: Option<gpui::Entity<crate::commit_box::CommitBox>>,
        /// The branch's PR/MR strip (None until looked up).
        pr: Option<Box<crate::pr::View>>,
        /// Open review comments in the repo.
        comments: usize,
    },
}

#[derive(Clone)]
pub struct AgentFiles {
    pub view: Arc<crate::changes::View>,
    /// "This agent" selected (else All).
    pub only: bool,
}

impl PanelView {
    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Repo { root: a, status: sa, agent: ga, ops: oa, commit: ca, pr: pa, comments: na },
                Self::Repo { root: b, status: sb, agent: gb, ops: ob, commit: cb, pr: pb, comments: nb },
            ) => {
                a == b
                    && oa == ob
                    && na == nb
                    && pa == pb
                    && ca.as_ref().map(|c| c.entity_id()) == cb.as_ref().map(|c| c.entity_id())
                    && match (sa, sb) {
                        (Some(x), Some(y)) => Arc::ptr_eq(x, y),
                        (None, None) => true,
                        _ => false,
                    }
                    && match (ga, gb) {
                        (Some(x), Some(y)) => Arc::ptr_eq(&x.view, &y.view) && x.only == y.only,
                        (None, None) => true,
                        _ => false,
                    }
            }
            _ => std::mem::discriminant(self) == std::mem::discriminant(other),
        }
    }
}

pub struct GitPanel {
    view: PanelView,
    /// Path of the file whose diff is open.
    selected: Option<String>,
    scroll: UniformListScrollHandle,
    drag: scrollbar::Drag,
    workspace: WeakEntity<Workspace>,
}

/// The panel can't be dragged narrower than this.
pub const MIN_WIDTH: f32 = 240.;

/// Flex shrink weight: within a row the directory gives up its width long before the file name does.
pub fn shrink<E: Styled>(mut e: E, weight: f32) -> E {
    e.style().flex_shrink = Some(weight);
    e
}

impl GitPanel {
    pub fn new(workspace: WeakEntity<Workspace>) -> Self {
        Self {
            view: PanelView::Pending,
            selected: None,
            scroll: UniformListScrollHandle::new(),
            drag: Default::default(),
            workspace,
        }
    }

    /// Re-renders only if something it shows changed.
    pub fn set(&mut self, view: PanelView, selected: Option<String>, cx: &mut Context<Self>) {
        if !view.same(&self.view) || selected != self.selected {
            self.view = view;
            self.selected = selected;
            cx.notify();
        }
    }

    /// "3 open review comments": opens a diff with them. It's the way to them once no file has changes.
    fn comments_line(&self, root: &Path, n: usize) -> impl IntoElement + use<> {
        let t = theme::get();
        let (ws, root) = (self.workspace.clone(), root.to_path_buf());
        div()
            .id("open-comments")
            .flex_none()
            .mx(z(space::MD))
            .mb(z(space::SM))
            .px(z(space::SM))
            .py(z(space::XS))
            .flex()
            .items_center()
            .gap(z(space::SM))
            .rounded(z(radius::MD))
            .text_size(z(text_size::XS))
            .text_color(t.text.muted)
            .cursor_pointer()
            .hover(|s| s.bg(t.bg.hover).text_color(t.text.primary))
            .child(ui::icon(icon::COMMENT, 12., t.accent))
            .child(format!("{n} open review comment{}", if n == 1 { "" } else { "s" }))
            .tooltip(tip("Show them in the diff, a file with each click: send or resolve"))
            .on_click(move |_: &ClickEvent, window, cx| {
                let _ = ws.update(cx, |w, cx| w.show_comments(root.clone(), window, cx));
            })
    }

    fn row(
        &self,
        ix: usize,
        root: &Path,
        st: &Status,
        marks: Option<&crate::changes::View>,
        agent_dot: bool,
    ) -> gpui::AnyElement {
        use crate::git_ops::Job;
        let t = theme::get();
        let Some(f) = st.files.get(ix) else {
            return ui::note(format!("+{} more files not listed", st.more)).h(z(height::list_row())).into_any_element();
        };
        let (name, dir) = match f.path.rsplit_once('/') {
            Some((d, n)) => (n.to_string(), format!("{d}/")),
            None => (f.path.clone(), String::new()),
        };
        let dir = match &f.orig {
            Some(o) => format!("{dir} ← {o}"),
            None => dir,
        };
        let selected = self.selected.as_deref() == Some(f.path.as_str());
        let (file, root, ws) = (f.clone(), root.to_path_buf(), self.workspace.clone());
        // The checkbox is the index: checked = staged, a dash = partly staged. Click: stage the rest / unstage.
        let check = {
            let (ws, root, f) = (self.workspace.clone(), root.clone(), f.clone());
            let state = match (f.staged, f.unstaged) {
                (true, false) => ui::Check::On,
                (true, true) => ui::Check::Partial,
                _ => ui::Check::Off,
            };
            div()
                .id(("stage", ix))
                .flex_none()
                .p(z(2.))
                .cursor_pointer()
                // An empty box shows on hover only (and on the open file): a column of them is noise.
                .when(state == ui::Check::Off && !selected, |d| d.invisible().group_hover("git-row", |s| s.visible()))
                .child(ui::checkbox(state))
                .tooltip(tip(match state {
                    ui::Check::On => "Staged · click to unstage",
                    ui::Check::Partial => "Partly staged · click to stage the rest",
                    ui::Check::Off => "Click to stage",
                }))
                .on_click(move |_: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    let job = if state == ui::Check::On {
                        Job::Unstage(vec![f.clone()])
                    } else {
                        Job::Stage(vec![f.clone()])
                    };
                    let _ = ws.update(cx, |w, cx| w.run_git(root.clone(), job, cx));
                })
        };
        let discard = {
            let (ws, root, f) = (self.workspace.clone(), root.to_path_buf(), f.clone());
            div()
                .id(("discard", ix))
                .flex_none()
                .invisible()
                .group_hover("git-row", |s| s.visible())
                .p(z(2.))
                .rounded(z(radius::SM))
                .cursor_pointer()
                .hover(|s| s.bg(t.bg.elevated))
                .child(ui::icon(icon::TRASH, 12., t.text.muted))
                .tooltip(tip("Discard changes…"))
                .on_click(move |_: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    let job = Job::Discard(f.clone());
                    let _ = ws.update(cx, |w, cx| w.confirm_discard(root.clone(), job, window, cx));
                })
        };
        let kind_color = theme::git_kind(f.kind);
        let mark = marks.and_then(|m| m.files.get(&f.path));
        // The row's highlight is an inset rounded pill (like the session rows), not a bar from edge to edge.
        let body = div()
            .size_full()
            .min_w_0()
            .overflow_hidden()
            .pl(z(space::MD - space::XS))
            .pr(z(space::XS))
            .flex()
            .items_center()
            .gap(z(space::SM))
            .rounded(z(radius::MD))
            .when(selected, |d| d.bg(t.bg.selected))
            .when(!selected, |d| d.group_hover("git-row", |s| s.bg(t.bg.hover)))
            .child(check)
            .child(ui::file_glyph(&name, 14., ui::icon(ui::file_icon(&name), 14., kind_color)))
            // Name and directory share what's left; counts never shrink. The directory truncates first.
            .child(shrink(div().min_w_0().truncate().text_color(t.text.primary), 1.).child(name))
            .child(
                shrink(
                    div().flex_grow(1.).min_w_0().truncate().text_size(z(text_size::XS)).text_color(t.text.dim),
                    10_000.,
                )
                .child(dir),
            )
            .children(mark.map(|m| {
                let mark = |id: &'static str, path: &'static str, hint: &'static str| {
                    div().id((id, ix)).flex_none().child(ui::icon(path, 12., t.text.dim)).tooltip(tip(hint))
                };
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(z(space::XS))
                    .when(m.shared, |d| d.child(mark("mark-shared", icon::SHARED, "Also changed by another session")))
                    .when(m.via_command, |d| {
                        d.child(mark("mark-cmd", icon::VIA_COMMAND, "Changed by a shell command (best effort)"))
                    })
                    .when(agent_dot, |d| {
                        d.child(
                            div()
                                .id(("mark-agent", ix))
                                .size(z(5.))
                                .rounded_full()
                                .bg(t.accent)
                                .tooltip(tip("Changed by this session's agent")),
                        )
                    })
            }))
            .child(discard)
            .child(div().flex_none().text_size(z(text_size::XS)).child(line_counts(f.lines)));
        div()
            .id(("git-file", ix))
            .group("git-row")
            .w_full() // a uniform_list row is laid out as a root: without this it takes its min-content width
            .h(z(height::list_row()))
            .pl(z(space::XS))
            .pr(z(crate::scrollbar::WIDTH + 2.)) // room for the scrollbar
            .cursor_pointer()
            .text_size(z(text_size::MD))
            // Not `cx.listener`: the workspace updates this panel in response, which must not happen while the
            // panel itself is being updated (gpui panics on re-entrant updates).
            .on_click(move |_: &ClickEvent, window, cx| {
                let (root, file) = (root.clone(), file.clone());
                let _ = ws.update(cx, |w, cx| w.toggle_diff(root, file, window, cx));
            })
            .child(body)
            .into_any_element()
    }
}

/// A small bordered button for the panel's bars.
/// `strong`: the accent look (the next step to take). Sets the hover itself: gpui allows one hover style.
pub fn bar_button(id: &'static str, strong: bool) -> gpui::Stateful<gpui::Div> {
    let t = theme::get();
    div()
        .id(id)
        .relative()
        .flex_none()
        .flex()
        .items_center()
        .gap(z(space::XS))
        .h(z(24.))
        .px(z(space::SM))
        .rounded(z(radius::MD))
        .bg(t.bg.elevated)
        .border_1()
        .border_color(t.border.subtle)
        .text_size(z(text_size::SM))
        .text_color(t.text.primary)
        .cursor_pointer()
        .map(|d| match strong {
            true => d.bg(t.accent).border_color(t.accent).text_color(t.text.on_accent).hover(|s| s.opacity(0.85)),
            false => d.hover(|s| s.bg(t.bg.hover)),
        })
}

impl GitPanel {
    /// Branch (opens the switcher), the Sync button (its label is the safe next step) and the ⋯ menu.
    /// `unwatched`: a repo inside WSL (no file watching): a refresh button with the reason as its tooltip.
    fn repo_bar(&self, root: &Path, st: &Status, busy: bool, unwatched: bool) -> impl IntoElement + use<> {
        use crate::git_ops::Job;
        let t = theme::get();
        let detached = st.branch.starts_with("(detached");
        // An upstream without ahead/behind: its remote branch was deleted (usually merged) and pruned.
        let gone = st.upstream.is_some() && st.ab.is_none();
        // (label, counts, hint, emphasized)
        let (label, counts, hint, strong): (&'static str, String, &'static str, bool) = match (&st.upstream, st.ab) {
            _ if detached => ("Detached", String::new(), "Not on a branch: switch to one to sync", false),
            (Some(_), None) => (
                "Remote deleted",
                String::new(),
                "Remote branch deleted (merged?): it's gone from the remote, usually after its pull/merge request \
                 was merged. Nothing is pushed by itself. Click for: switch to the default branch and pull, or \
                 publish again (asks first).",
                false,
            ),
            (None, _) => ("Publish", String::new(), "Push this branch to the remote and track it (push -u)", true),
            (Some(_), Some((0, 0))) => ("Up to date", String::new(), "Nothing to push or pull · click to fetch", false),
            (Some(_), Some((a, 0))) => ("Push", format!("↑{a}"), "Fetch, then push your commits", true),
            (Some(_), Some((0, b))) => ("Pull", format!("↓{b}"), "Fetch, then fast-forward to the upstream", true),
            (Some(_), Some((a, b))) => (
                "Diverged",
                format!("↑{a} ↓{b}"),
                "Both sides have new commits: Sync fetches and explains; merge or rebase in a terminal",
                false,
            ),
        };
        let enabled = !detached && !busy;
        let (ws5, r4) = (self.workspace.clone(), root.to_path_buf());
        let (ws, ws2, ws3, ws4, r, r2, r3) = (
            self.workspace.clone(),
            self.workspace.clone(),
            self.workspace.clone(),
            self.workspace.clone(),
            root.to_path_buf(),
            root.to_path_buf(),
            root.to_path_buf(),
        );
        let ((sync_at, sync_probe), (review_at, review_probe), (more_at, more_probe)) =
            (ui::bounds_probe(), ui::bounds_probe(), ui::bounds_probe());
        let sync = bar_button("git-sync", strong && enabled)
            .child(sync_probe)
            .when(!enabled, |d| d.text_color(t.text.faint).cursor_not_allowed())
            .when(label == "Diverged" || gone, |d| d.text_color(t.state.needs_you))
            .child(label)
            .when(!counts.is_empty(), |d| d.child(div().text_size(z(text_size::XS)).opacity(0.8).child(counts)))
            .tooltip(tip(hint))
            .on_click(move |ev: &ClickEvent, _, cx| {
                let at = ev.position();
                if gone {
                    // Nothing is pushed by itself: the choices are in the ⋯ menu.
                    let below = sync_at.get();
                    let _ = ws
                        .update(cx, |w, cx| w.open_git_menu(r.clone(), crate::workspace::GitMenu::More, at, below, cx));
                } else if enabled {
                    let _ = ws.update(cx, |w, cx| w.run_git(r.clone(), Job::Sync, cx));
                }
            });
        div()
            .flex()
            .items_center()
            .gap(z(space::SM))
            .px(z(space::MD))
            .py(z(space::SM))
            .child(
                bar_button("git-branch", false)
                    .flex_1()
                    .min_w_0()
                    .child(ui::icon(icon::BRANCH, 13., t.accent))
                    .child(div().flex_1().min_w_0().truncate().child(st.branch.clone()))
                    .child(ui::icon(icon::CHEVRON_DOWN, 12., t.text.dim))
                    .tooltip(tip(crate::keys::sub("Switch or create a branch (Ctrl+Shift+O)")))
                    .on_click(move |_: &ClickEvent, window, cx| {
                        let _ = ws2.update(cx, |w, cx| w.open_branches(window, cx));
                    }),
            )
            .child(sync)
            .when(unwatched, |d| {
                d.child(
                    bar_button("git-refresh", false)
                        .px(z(space::XS))
                        .child(ui::icon(icon::REFRESH, 13., t.text.muted))
                        .tooltip(tip(git::UNWATCHED))
                        .on_click(move |_: &ClickEvent, _, cx| {
                            let _ = ws4.update(cx, |w, _| w.refresh_repo(&r3));
                        }),
                )
            })
            .child(
                // Icon only: the branch name and the sync button get the room in a narrow dock.
                bar_button("git-review", false)
                    .px(z(space::XS))
                    .child(review_probe)
                    .child(ui::icon(icon::SHOW, 14., t.text.muted))
                    .tooltip(tip(
                        "Review…: a new session in which Claude reviews the staged changes, this agent's files or \
                         the whole branch (read-only)",
                    ))
                    .on_click(move |ev: &ClickEvent, _, cx| {
                        let (at, below) = (ev.position(), review_at.get());
                        let _ = ws5.update(cx, |w, cx| {
                            w.open_git_menu(r4.clone(), crate::workspace::GitMenu::Review, at, below, cx)
                        });
                    }),
            )
            .child(
                bar_button("git-more", false)
                    .px(z(space::XS))
                    .child(more_probe)
                    .child(ui::icon(icon::MORE, 14., t.text.muted))
                    .tooltip(tip("Fetch, pull, push, PR status, forget the agent's files"))
                    .on_click(move |ev: &ClickEvent, _, cx| {
                        let (at, below) = (ev.position(), more_at.get());
                        let _ = ws3.update(cx, |w, cx| {
                            w.open_git_menu(r2.clone(), crate::workspace::GitMenu::More, at, below, cx)
                        });
                    }),
            )
    }

    /// The running job (with Cancel for network jobs), else the last note (click to dismiss).
    fn status_line(&self, root: &Path, ops: &crate::git_ops::OpsView) -> Option<gpui::AnyElement> {
        let t = theme::get();
        let (ws, r) = (self.workspace.clone(), root.to_path_buf());
        let line = || {
            div().flex().items_center().gap(z(space::SM)).px(z(space::LG)).pb(z(space::SM)).text_size(z(text_size::XS))
        };
        if let Some(label) = &ops.running {
            return Some(
                line()
                    .text_color(t.text.muted)
                    .child(ui::icon(icon::REFRESH, 11., t.text.muted))
                    .child(div().flex_1().min_w_0().truncate().child(label.clone()))
                    .when(ops.cancellable, |d| {
                        d.child(
                            div()
                                .id("git-cancel")
                                .flex_none()
                                .cursor_pointer()
                                .text_color(t.accent)
                                .hover(|s| s.text_color(t.text.primary))
                                .child("Cancel")
                                .tooltip(tip("Stop it (git and its ssh are killed; nothing is half-written)"))
                                .on_click(move |_: &ClickEvent, _, cx| {
                                    let _ = ws.update(cx, |w, cx| w.cancel_git(r.clone(), cx));
                                }),
                        )
                    })
                    .into_any_element(),
            );
        }
        let note = ops.note.clone()?;
        Some(
            line()
                .text_color(t.text.muted)
                .child(div().flex_1().min_w_0().child(note))
                .child(
                    div()
                        .id("git-note-x")
                        .flex_none()
                        .cursor_pointer()
                        .child(ui::icon(icon::CLOSE, 11., t.text.dim))
                        .tooltip(tip("Dismiss"))
                        .on_click(move |_: &ClickEvent, _, cx| {
                            let _ = ws.update(cx, |w, cx| w.dismiss_git_note(r.clone(), cx));
                        }),
                )
                .into_any_element(),
        )
    }

    /// The branch's PR/MR: number, state and checks with View, or Create, or a link when gh/glab aren't there.
    /// `enabled`: no job running (Create is shown but inactive meanwhile, so the strip doesn't flicker).
    /// `gone`: the remote branch was deleted: no Create (it would publish the branch again).
    fn pr_strip(&self, root: &Path, pr: &crate::pr::View, enabled: bool, gone: bool) -> Option<gpui::AnyElement> {
        use crate::pr::{Info, State};
        let t = theme::get();
        let noun = pr.noun();
        // A known PR gets a card; "no PR" / a link is a plain line (less weight than the list below).
        let strip = || {
            div()
                .mx(z(space::MD))
                .mb(z(space::SM))
                .px(z(space::SM))
                .h(z(28.))
                .flex()
                .items_center()
                .gap(z(space::SM))
                .rounded(z(radius::MD))
                .bg(t.bg.input)
                .text_size(z(text_size::XS))
        };
        let line = || {
            div()
                .mx(z(space::MD))
                .mb(z(space::SM))
                .h(z(24.))
                .flex()
                .items_center()
                .gap(z(space::SM))
                .text_size(z(text_size::XS))
        };
        let link = |id: &'static str, label: String, url: String| {
            div()
                .id(id)
                .flex_none()
                .flex()
                .items_center()
                .gap(z(space::XXS))
                .cursor_pointer()
                .text_color(t.accent)
                .hover(|s| s.text_color(t.text.primary))
                .child(label)
                .child(ui::icon(icon::EXTERNAL, 11., t.accent))
                .on_click(move |_: &ClickEvent, _, cx| cx.open_url(&url))
        };
        let (ws, r) = (self.workspace.clone(), root.to_path_buf());
        let create = move || {
            bar_button("pr-create", false)
                .h(z(22.))
                .text_size(z(text_size::XS))
                .when(!enabled, |d| d.text_color(t.text.faint).cursor_not_allowed())
                .child(ui::icon(icon::PULL_REQUEST, 12., t.text.muted))
                .child(if noun == "MR" { "Create MR…" } else { "Create PR…" })
                .tooltip(tip(
                    "Push if needed, then open the new request (gh, GitLab push options, or the browser form)",
                ))
                .on_click(move |_: &ClickEvent, _, cx| {
                    if enabled {
                        let _ = ws.update(cx, |w, cx| w.run_git(r.clone(), crate::git_ops::Job::CreatePr, cx));
                    }
                })
        };
        match &pr.info {
            Info::Hidden => None,
            Info::Known(Some(p)) => {
                let (state, color) = match p.state {
                    State::Open => ("Open", t.state.done),
                    State::Draft => ("Draft", t.text.muted),
                    State::Merged => ("Merged", t.git.renamed),
                    State::Closed => ("Closed", t.state.error),
                };
                // "checks 3/5 · 1 failing" / "all 5 passed": each check in the tooltip, click → the checks page.
                let checks = crate::pr::summary(&p.checks).filter(|_| matches!(p.state, State::Open | State::Draft));
                let checks = checks.map(|(text, failing)| {
                    let col = if crate::pr::running(&p.checks) { t.state.working } else { t.text.dim };
                    let (list, url) = (p.checks.clone(), p.checks_url.clone());
                    div()
                        .id("pr-checks")
                        .min_w_0()
                        .flex()
                        .gap(z(space::XS))
                        .cursor_pointer()
                        .hover(|s| s.underline())
                        .child(div().flex_none().text_color(col).child(text))
                        .children(failing.map(|f| div().min_w_0().truncate().text_color(t.state.error).child(f)))
                        .tooltip(move |w, cx| {
                            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
                            tip(crate::pr::check_lines(&list, now.map_or(0, |d| d.as_secs() as i64)))(w, cx)
                        })
                        .on_click(move |_: &ClickEvent, _, cx| cx.open_url(&url))
                });
                let closed = matches!(p.state, State::Merged | State::Closed);
                Some(
                    strip()
                        .child(ui::icon(icon::PULL_REQUEST, 13., color))
                        .child(div().flex_none().text_color(t.text.primary).child(format!("#{}", p.number)))
                        .child(div().flex_none().text_color(color).child(state))
                        .children(checks)
                        .child(div().flex_1())
                        .when(closed && !gone, |d| d.child(create()))
                        .child(link("pr-view", "View".into(), p.url.clone()))
                        .into_any_element(),
                )
            }
            Info::Known(None) if gone => None,
            Info::Known(None) => Some(
                line()
                    .child(ui::icon(icon::PULL_REQUEST, 12., t.text.faint))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(t.text.dim)
                            .child(format!("No {noun} for this branch")),
                    )
                    .child(create())
                    .into_any_element(),
            ),
            Info::Link(url) => Some(
                line()
                    .child(div().flex_1())
                    .when(!gone, |d| d.child(create()))
                    .child(link(
                        "pr-list",
                        if noun == "MR" { "View merge requests".into() } else { "View pull requests".into() },
                        url.clone(),
                    ))
                    .into_any_element(),
            ),
        }
    }

    /// A failed git write: its message (hook output scrolls), Retry when it can help, dismiss.
    fn error_banner(&self, root: &Path, e: crate::git_ops::OpError) -> impl IntoElement + use<> {
        let t = theme::get();
        let (ws, ws2, r, r2) = (self.workspace.clone(), self.workspace.clone(), root.to_path_buf(), root.to_path_buf());
        div()
            .mx(z(space::MD))
            .mb(z(space::SM))
            .p(z(space::SM))
            .flex()
            .flex_col()
            .gap(z(space::XS))
            .rounded(z(radius::MD))
            .bg(t.bg.elevated)
            .border_1()
            .border_color(t.state.error)
            .text_size(z(text_size::XS))
            .child(
                div()
                    .id("git-error-text")
                    .max_h(z(160.))
                    .overflow_y_scroll()
                    .font_family(MONO_FONT)
                    .text_color(t.text.primary)
                    .children(e.message.lines().map(|l| div().child(l.to_string()))),
            )
            .child(
                div()
                    .flex()
                    .gap(z(space::MD))
                    .children(e.retry.is_some().then(|| {
                        div()
                            .id("git-retry")
                            .cursor_pointer()
                            .text_color(t.accent)
                            .hover(|s| s.text_color(t.text.primary))
                            .child("Retry")
                            .on_click(move |_: &ClickEvent, _, cx| {
                                let _ = ws.update(cx, |w, cx| w.retry_git(r.clone(), cx));
                            })
                    }))
                    .child(
                        div()
                            .id("git-dismiss")
                            .cursor_pointer()
                            .text_color(t.text.muted)
                            .hover(|s| s.text_color(t.text.primary))
                            .child("Dismiss")
                            .on_click(move |_: &ClickEvent, _, cx| {
                                let _ = ws2.update(cx, |w, cx| w.dismiss_git_error(r2.clone(), cx));
                            }),
                    ),
            )
    }

    /// This agent / All with their file counts, in a tab whose agent ran.
    fn scope_switch(&self, only: bool, agent_n: usize, all_n: usize) -> impl IntoElement + use<> {
        let (ws, ws2) = (self.workspace.clone(), self.workspace.clone());
        div().flex_none().flex().child(
            segmented()
                .child(
                    segment("agent-only", format!("This agent  {agent_n}"), only, true)
                        .tooltip(tip("Files this session's agent changed"))
                        .on_click(move |_: &ClickEvent, _, cx| {
                            let _ = ws.update(cx, |w, cx| w.set_agent_filter(true, cx));
                        }),
                )
                .child(
                    segment("agent-all", format!("All  {all_n}"), !only, true)
                        .tooltip(tip("Every change in the repo"))
                        .on_click(move |_: &ClickEvent, _, cx| {
                            let _ = ws2.update(cx, |w, cx| w.set_agent_filter(false, cx));
                        }),
                ),
        )
    }

    /// The list's header: a checkbox for every listed file (stage the rest / unstage all), counts, staged count.
    /// `whole`: the list is the whole repo (All), so staging is `git add -A` (also files past the list cap).
    /// `only`: the listed files' indices (This agent); None = every file (All).
    fn list_header(
        &self,
        root: &Path,
        st: Arc<Status>,
        only: Option<Arc<Vec<usize>>>,
        add: u64,
        del: u64,
        scope: Option<gpui::AnyElement>,
    ) -> impl IntoElement + use<> {
        use crate::git_ops::Job;
        let t = theme::get();
        let whole = only.is_none();
        let files = || -> Box<dyn Iterator<Item = &FileChange> + '_> {
            match &only {
                Some(ix) => Box::new(ix.iter().filter_map(|&i| st.files.get(i))),
                None => Box::new(st.files.iter()),
            }
        };
        // Counted here without cloning; the click clones what it stages.
        let staged = files().filter(|f| f.staged).count();
        let state = if staged == 0 {
            ui::Check::Off
        } else if files().all(|f| f.staged && !f.unstaged) {
            ui::Check::On
        } else {
            ui::Check::Partial
        };
        let n = files().count();
        // The click works out its files from the same Arcs (nothing is cloned per render).
        let listed = move || -> Vec<FileChange> {
            match &only {
                Some(ix) => ix.iter().filter_map(|&i| st.files.get(i).cloned()).collect(),
                None => st.files.clone(),
            }
        };
        let (ws, r) = (self.workspace.clone(), root.to_path_buf());
        let clamp = |v: u64| v.min(u32::MAX as u64) as u32;
        div()
            .flex()
            .items_center()
            .gap(z(space::SM))
            .px(z(space::MD))
            .pb(z(space::SM))
            .text_size(z(text_size::XS))
            .text_color(t.text.muted)
            .when(n > 0, |d| {
                d.child(
                    div()
                        .id("stage-listed")
                        .flex_none()
                        .p(z(2.))
                        .when(n > 0, |d| d.cursor_pointer())
                        .child(ui::checkbox(state))
                        .tooltip(tip(if state == ui::Check::On {
                            "Unstage all listed files"
                        } else {
                            "Stage all listed files"
                        }))
                        .on_click(move |_: &ClickEvent, _, cx| {
                            if n == 0 {
                                return;
                            }
                            let job = if state == ui::Check::On {
                                Job::Unstage(listed())
                            } else if whole {
                                Job::StageAll
                            } else {
                                Job::Stage(listed().into_iter().filter(|f| f.unstaged).collect())
                            };
                            let _ = ws.update(cx, |w, cx| w.run_git(r.clone(), job, cx));
                        }),
                )
            })
            // The scope switch shows the counts; without one (no agent here) the count stands alone.
            .map(|d| match scope {
                Some(s) => d.child(s),
                None => d.child(div().flex_none().child(format!("{n} file{}", if n == 1 { "" } else { "s" }))),
            })
            .when(n > 0, |d| d.child(line_counts(Some((clamp(add), clamp(del))))))
            .child(div().flex_1())
            .when(staged > 0, |d| d.child(div().flex_none().text_color(t.text.dim).child(format!("{staged} staged"))))
    }
}

impl Render for GitPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::perf::event("git panel render");
        let t = theme::get();
        let body = match &self.view {
            PanelView::NoSession => ui::note("No session").into_any_element(),
            PanelView::Pending => ui::note("…").into_any_element(),
            PanelView::NotRepo => ui::note("Not a git repository").into_any_element(),
            PanelView::GitMissing => ui::note("git not found on PATH").into_any_element(),
            PanelView::Repo { status: None, .. } => ui::note("Reading status…").into_any_element(),
            PanelView::Repo { root, status: Some(st), agent, ops, commit, pr, comments } => {
                let (root, st) = (root.clone(), st.clone());
                let busy = ops.running.is_some();
                let error = ops.error.clone().map(|e| self.error_banner(&root, e));
                // This agent: only its files (indices into the status); All: everything.
                let agent_ix: Option<Vec<usize>> = agent.as_ref().map(|a| {
                    st.files
                        .iter()
                        .enumerate()
                        .filter(|(_, f)| a.view.files.contains_key(&f.path))
                        .map(|(i, _)| i)
                        .collect()
                });
                let only: Option<Arc<Vec<usize>>> =
                    agent.as_ref().filter(|a| a.only).and_then(|_| agent_ix.clone()).map(Arc::new);
                let (_, add, del) = match (&only, agent) {
                    (Some(_), Some(a)) => a.view.summary.unwrap_or_default(),
                    _ => st.totals(),
                };
                let marks = agent.as_ref().map(|a| a.view.clone());
                // In All, the agent's files get a dot (in This agent every row is one).
                let dot = only.is_none();
                let unwatched = st.watch_error.as_deref() == Some(git::UNWATCHED);
                let warning = st.watch_error.clone().filter(|_| !unwatched).map(|e| {
                    let (root, ws) = (root.clone(), self.workspace.clone());
                    div()
                        .id("git-refresh")
                        .mx(z(space::MD))
                        .mb(z(space::SM))
                        .px(z(space::MD))
                        .py(z(space::XS))
                        .flex()
                        .gap(z(space::SM))
                        .rounded(z(radius::MD))
                        .bg(t.bg.elevated)
                        .text_size(z(text_size::XS))
                        .text_color(t.state.needs_you)
                        .cursor_pointer()
                        .hover(|s| s.bg(t.bg.hover))
                        .child(ui::icon(icon::REFRESH, 12., t.state.needs_you))
                        .child(div().flex_1().min_w_0().child(format!("{e}. Click to refresh.")))
                        .on_click(move |_: &ClickEvent, _, cx| {
                            let _ = ws.update(cx, |w, _| w.refresh_repo(&root));
                        })
                });
                let detached = st.branch.starts_with("(detached");
                let gone = st.upstream.is_some() && st.ab.is_none();
                let pr_strip = pr.as_ref().filter(|_| !detached).and_then(|p| self.pr_strip(&root, p, !busy, gone));
                let scope = agent.as_ref().map(|a| {
                    self.scope_switch(a.only, agent_ix.as_ref().map_or(0, Vec::len), st.files.len() + st.more)
                        .into_any_element()
                });
                let count = only.as_ref().map_or(st.files.len() + (st.more > 0) as usize, |o| o.len());
                let header = self.list_header(&root, st.clone(), only.clone(), add, del, scope);
                let bar = self.repo_bar(&root, &st, busy, unwatched);
                let list = if count == 0 {
                    ui::note(if only.is_some() { "No changes by this agent" } else { "No changes" }).into_any_element()
                } else {
                    let root = root.clone();
                    let rows = uniform_list(
                        "git-files",
                        count,
                        cx.processor(move |p, range: std::ops::Range<usize>, _, _| {
                            let file = |ix: usize| only.as_ref().map_or(ix, |o| o[ix]);
                            range.map(|ix| p.row(file(ix), &root, &st, marks.as_deref(), dot)).collect::<Vec<_>>()
                        }),
                    )
                    .track_scroll(&self.scroll)
                    .size_full();
                    div()
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .child(rows)
                        .child(scrollbar(self.scroll.clone(), self.drag.clone(), cx.entity_id()))
                        .into_any_element()
                };
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .child(bar)
                    .children(self.status_line(&root, ops))
                    .children(error)
                    .children(warning)
                    .children(pr_strip)
                    .child(div().mx(z(space::MD)).mb(z(space::SM)).h(z(1.)).bg(t.border.subtle))
                    .children((*comments > 0).then(|| self.comments_line(&root, *comments)))
                    .child(header)
                    .child(list)
                    .children(
                        commit.clone().map(|c| div().flex_none().border_t_1().border_color(t.border.subtle).child(c)),
                    )
                    .into_any_element()
            }
        };
        // The dock paints the panel background (twice would stack a translucent one).
        div().flex().flex_col().size_full().child(body)
    }
}

/// Stage / Unstage / Discard… on a hunk header row (git's hunks, whatever the engine or style).
#[derive(Clone)]
struct HunkActions {
    hunks: Arc<HashMap<u32, (bool, bool)>>,
    root: PathBuf,
    file: FileChange,
    ws: WeakEntity<Workspace>,
}

impl HunkActions {
    fn buttons(&self, row: u32, span: git::write::Span) -> gpui::Div {
        use crate::git_ops::Job;
        let t = theme::get();
        let (staged, unstaged) = self.hunks.get(&row).copied().unwrap_or_default();
        let button = |id: &'static str, label: &'static str, hint: &'static str, job: Job, confirm: bool| {
            let (ws, root) = (self.ws.clone(), self.root.clone());
            div()
                .id((id, row as usize))
                .flex_none()
                .px(z(space::SM))
                .rounded(z(radius::SM))
                .font_family(theme::UI_FONT)
                .text_size(z(text_size::XS))
                .text_color(t.text.muted)
                .cursor_pointer()
                .hover(|s| s.bg(t.bg.hover).text_color(t.text.primary))
                .child(label)
                .tooltip(tip(hint))
                .on_click(move |_: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    let (root, job) = (root.clone(), job.clone());
                    let _ = ws.update(cx, |w, cx| {
                        if confirm { w.confirm_discard(root, job, window, cx) } else { w.run_git(root, job, cx) }
                    });
                })
        };
        let f = &self.file;
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(z(space::XS))
            .when(unstaged, |d| {
                d.child(button("hunk-stage", "Stage", "Stage this hunk", Job::StageHunk(f.clone(), span), false))
            })
            .when(staged, |d| {
                d.child(button(
                    "hunk-unstage",
                    "Unstage",
                    "Unstage this hunk",
                    Job::UnstageHunk(f.clone(), span),
                    false,
                ))
            })
            .when(staged || unstaged, |d| {
                d.child(button(
                    "hunk-discard",
                    "Discard…",
                    "Put this hunk back to the last commit",
                    Job::DiscardHunk(f.clone(), span),
                    true,
                ))
            })
    }
}

/// Review comments in the diff list: a "+" on the hovered line, and under a line its comment (or the field for
/// the one being written), like a code review on a forge.
#[derive(Clone)]
struct Commenter {
    ws: WeakEntity<Workspace>,
    /// Spaces that put a comment row's text under the code (the line number gutter).
    indent: gpui::SharedString,
    lh: gpui::Pixels,
    draft: Option<crate::line_edit::LineEdit>,
    view: WeakEntity<DiffView>,
    /// The lines (layout indices) being commented or dragged over, and those of saved range comments.
    picked: Option<RangeInclusive<usize>>,
    ranges: Vec<RangeInclusive<usize>>,
}

impl Commenter {
    fn edit(&self, c: &Comment) -> impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static {
        let (ws, c) = (self.ws.clone(), c.clone());
        move |_, window, cx| {
            cx.stop_propagation();
            let _ = ws.update(cx, |w, cx| w.open_comment(c.clone(), false, window, cx));
        }
    }

    fn remove(&self, c: &Comment) -> impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static {
        let (ws, c) = (self.ws.clone(), c.clone());
        move |_, _, cx| {
            cx.stop_propagation();
            let _ = ws.update(cx, |w, cx| w.delete_comment(c.clone(), cx));
        }
    }

    /// A diff row with its "+" (a press starts the selection; `DiffView` follows the drag and opens the field on
    /// release) and the mark of a commented range. `line`: the row's line in the layout.
    fn wrap(&self, row: gpui::Div, l: &Layout, line: Option<usize>, ix: usize) -> gpui::Div {
        let t = theme::get();
        let Some(line) =
            line.filter(|&i| crate::review::key(l.lines[i].kind, l.lines[i].old, l.lines[i].new).is_some())
        else {
            return row;
        };
        let picked = self.picked.as_ref().is_some_and(|r| r.contains(&line));
        let marked = picked || self.ranges.iter().any(|r| r.contains(&line));
        let view = self.view.clone();
        row.relative()
            .group("diff-row")
            .when(picked, |d| d.child(div().absolute().inset_0().bg(gpui::Rgba { a: 0.14, ..t.accent })))
            .when(marked, |d| d.child(div().absolute().left_0().top_0().w(z(2.)).h_full().bg(t.accent)))
            .child(
                div()
                    .id(("review-add", ix))
                    .absolute()
                    .left(z(2.))
                    .top_0()
                    .size(self.lh)
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(z(radius::SM))
                    .bg(t.accent)
                    .opacity(0.)
                    .group_hover("diff-row", |s| s.opacity(1.))
                    .cursor_pointer()
                    .child(ui::icon(icon::PLUS, 11., t.text.on_accent))
                    .tooltip(tip("Comment on this line (C). Drag, or Shift+click a second line, for a range"))
                    .on_mouse_down(MouseButton::Left, move |ev: &MouseDownEvent, window, cx| {
                        // The field keeps the focus (Shift+click extends its range).
                        window.prevent_default();
                        cx.stop_propagation();
                        let _ = view.update(cx, |v, cx| v.start_selection(line, ev.modifiers.shift, cx));
                    }),
            )
    }

    /// The row under a commented line: the comment with Edit / Delete, or the field being typed in.
    fn extra(&self, extra: &Extra, ix: usize) -> gpui::Div {
        let t = theme::get();
        let row = div()
            .h(self.lh)
            .w_full()
            .flex()
            .items_center()
            .gap(z(space::SM))
            .pr(z(space::LG))
            .bg(t.bg.elevated)
            .border_l_2()
            .border_color(t.accent)
            .child(div().flex_none().child(self.indent.clone()));
        let action = |id: &'static str, label: &'static str| {
            div()
                .id((id, ix))
                .flex_none()
                .px(z(space::SM))
                .rounded(z(radius::SM))
                .font_family(theme::UI_FONT)
                .text_size(z(text_size::XS))
                .text_color(t.text.muted)
                .cursor_pointer()
                .hover(|s| s.bg(t.bg.hover).text_color(t.text.primary))
                .child(label)
        };
        match (extra, &self.draft) {
            (Extra::Draft, Some(edit)) => row
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .flex()
                        .items_center()
                        .px(z(space::SM))
                        .bg(t.bg.input)
                        .font_family(theme::UI_FONT)
                        .child(ui::line_text(edit, true, "Comment on this line…")),
                )
                .child(
                    div()
                        .flex_none()
                        .font_family(theme::UI_FONT)
                        .text_size(z(text_size::XS))
                        .text_color(t.text.dim)
                        .child("Enter saves · empty deletes · Esc cancels"),
                ),
            (Extra::Comment(c), _) => row
                .child(ui::icon(icon::COMMENT, 12., t.accent))
                .child(
                    div()
                        .id(("review-text", ix))
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_family(theme::UI_FONT)
                        .text_color(t.text.primary)
                        .cursor_pointer()
                        .child(c.text.clone())
                        .tooltip(tip(format!("{}\n\nClick to edit", c.text)))
                        .on_click(self.edit(c)),
                )
                .when(c.sent, |d| {
                    d.child(
                        div()
                            .flex_none()
                            .font_family(theme::UI_FONT)
                            .text_size(z(text_size::XS))
                            .text_color(t.text.dim)
                            .child("Sent"),
                    )
                })
                .child(action("review-edit", "Edit").on_click(self.edit(c)))
                .child(action("review-delete", if c.sent { "Resolve" } else { "Delete" }).on_click(self.remove(c))),
            (Extra::Draft, None) => row,
            (card, _) => self.card_slice(card, ix),
        }
    }

    /// One line-high slice of a card under its line: its slices draw one padded box, with a line of
    /// space above and below it.
    fn card_slice(&self, part: &Extra, ix: usize) -> gpui::Div {
        let t = theme::get();
        let row = div().h(self.lh).w_full().flex().child(div().flex_none().child(self.indent.clone()));
        if matches!(part, Extra::Gap) {
            return row;
        }
        let (first, last) = (matches!(part, Extra::Top), matches!(part, Extra::Bottom));
        let slice = div()
            .flex_1()
            .min_w_0()
            .max_w(z(640.))
            .h_full()
            .flex()
            .items_center()
            .gap(z(space::SM))
            .px(z(space::XL))
            .bg(t.bg.elevated)
            .border_color(t.border.subtle)
            .border_l_1()
            .border_r_1()
            .when(first, |d| d.border_t_1().rounded_t(z(radius::LG)))
            .when(last, |d| d.border_b_1().rounded_b(z(radius::LG)))
            .font_family(theme::UI_FONT)
            .text_size(z(text_size::MD))
            .text_color(t.text.primary);
        let icon_button = |id: &'static str, path: &'static str, hint: &'static str| {
            div()
                .id((id, ix))
                .flex_none()
                .px(z(space::SM))
                .h_full()
                .flex()
                .items_center()
                .cursor_pointer()
                .hover(|s| s.bg(t.bg.hover))
                .child(ui::icon(path, 13., t.text.muted))
                .tooltip(tip(hint))
        };
        let slice = match part {
            Extra::Head(c, saved) => {
                let title = match (saved, c.sent) {
                    (true, true) => format!("Note {} · sent", c.place()),
                    (true, false) => format!("Note {}", c.place()),
                    (false, _) => format!("Comment on {}", c.place()),
                };
                let slice = slice
                    .child(div().flex_1().min_w_0().truncate().font_weight(gpui::FontWeight::SEMIBOLD).child(title));
                match saved {
                    true => {
                        let (path, hint) = if c.sent {
                            (icon::CHECK, "Resolve: it's done, remove the comment")
                        } else {
                            (icon::TRASH, "Delete")
                        };
                        slice.child(
                            div()
                                .flex_none()
                                .h_full()
                                .flex()
                                .rounded(z(radius::MD))
                                .border_1()
                                .border_color(t.border.subtle)
                                .overflow_hidden()
                                .child(icon_button("review-edit", icon::EDIT, "Edit").on_click(self.edit(c)))
                                .child(div().w(z(1.)).h_full().bg(t.border.subtle))
                                .child(icon_button("review-delete", path, hint).on_click(self.remove(c))),
                        )
                    }
                    false => slice.child(
                        div()
                            .flex_none()
                            .text_size(z(text_size::XS))
                            .text_color(t.text.dim)
                            .child("Enter saves · empty deletes · Esc cancels"),
                    ),
                }
            }
            Extra::Text(c) => slice.child(
                div()
                    .id(("review-text", ix))
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .cursor_pointer()
                    .child(c.text.clone())
                    .tooltip(tip(format!("{}\n\nClick to edit", c.text)))
                    .on_click(self.edit(c)),
            ),
            Extra::Field => slice.children(self.draft.as_ref().map(|edit| {
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .items_center()
                    .px(z(space::SM))
                    .rounded(z(radius::MD))
                    .bg(t.bg.input)
                    .border_1()
                    .border_color(t.accent)
                    .child(ui::line_text(edit, true, "Comment on this line…"))
            })),
            _ => slice,
        };
        row.child(slice)
    }
}

/// The commentable line of a diff row (split: its new side, the old one when there is none).
fn side_line(l: &Layout, split: bool, ix: usize) -> Option<usize> {
    if !split {
        return (ix < l.lines.len()).then_some(ix);
    }
    match *l.split.get(ix)? {
        SplitRow::Full(_) => None,
        // ponytail: a split row comments its new side (old only when there is none).
        SplitRow::Pair(a, b) => b.or(a).map(|i| i as usize),
    }
}

/// The lines a drag from `from` to `to` covers. Split: both sides of every row between them, as they are shown.
fn selection(l: &Layout, split: bool, from: usize, to: usize) -> RangeInclusive<usize> {
    let row = |line: usize| {
        l.split.iter().position(|r| match *r {
            SplitRow::Full(_) => false,
            SplitRow::Pair(a, b) => a == Some(line as u32) || b == Some(line as u32),
        })
    };
    if split
        && from != to
        && let (Some(a), Some(b)) = (row(from), row(to))
    {
        let lines = l.split[a.min(b)..=a.max(b)].iter().flat_map(|r| match *r {
            SplitRow::Full(_) => [None, None],
            SplitRow::Pair(x, y) => [x, y],
        });
        let (lo, hi) = lines.flatten().fold((from, from), |(lo, hi), i| (lo.min(i as usize), hi.max(i as usize)));
        return if a <= b { crate::review::select(l, lo, hi) } else { crate::review::select(l, hi, lo) };
    }
    crate::review::select(l, from, to)
}

/// A list item → its diff row; the rows under a line (`after`: the row each follows, ascending) count as that line.
fn item_to_row(after: &[usize], ix: usize) -> usize {
    ix - after.iter().enumerate().take_while(|&(k, &r)| r + 1 + k <= ix).count()
}

/// Below this many terminal columns in the main area, split falls back to unified (each side needs ~50 columns
/// of code plus its gutter).
pub const MIN_SPLIT_COLS: u16 = 120;

/// The diff of one file, over the terminal area. Esc closes it.
/// An image's HEAD and working-tree versions (None where there is none).
pub type Versions = (Option<Arc<gpui::Image>>, Option<Arc<gpui::Image>>);
/// An image file's HEAD and working-tree versions (None where it has none, or it can't be read). Blocking.
pub fn image_versions(repo: &git::Repo, f: &git::FileChange) -> Versions {
    use crate::files_panel::{MAX_IMAGE_BYTES, image_format};
    let max = MAX_IMAGE_BYTES as usize;
    let old = f.orig.as_deref().unwrap_or(&f.path);
    let image = |path: &str, bytes: Vec<u8>| {
        let format = image_format(Path::new(path)).or_else(|| image_format(Path::new(&f.path)))?;
        Some(Arc::new(gpui::Image::from_bytes(format, bytes)))
    };
    let before = (!matches!(f.kind, 'A' | '?')).then(|| git::head_blob(repo, old, max)).flatten();
    let after =
        (f.kind != 'D').then(|| std::fs::read(repo.root.join(&f.path)).ok()).flatten().filter(|b| b.len() <= max);
    (before.and_then(|b| image(old, b)), after.and_then(|b| image(&f.path, b)))
}

pub struct DiffView {
    pub root: PathBuf,
    pub file: FileChange,
    /// The word-diff layout (plain, then colored). None while the first read is running; later reads keep showing
    /// the previous diff until they finish.
    layout: Option<Arc<Layout>>,
    /// The structural diff of the same diff (third publish), or why there is none. Both None while it's computed.
    structural: Option<Arc<Layout>>,
    fallback: Option<Fail>,
    failed: bool,
    /// The saved preference; `narrow` forces unified without changing it.
    mode: DiffMode,
    narrow: bool,
    split_style: SplitStyle,
    engine: DiffEngine,
    /// Hunk rows (line index) → (has staged parts, has unstaged parts): which hunk buttons to show.
    hunks: Arc<HashMap<u32, (bool, bool)>>,
    scroll: UniformListScrollHandle,
    drag: scrollbar::Drag,
    focus: FocusHandle,
    workspace: WeakEntity<Workspace>,
    line_height: gpui::Pixels,
    /// One px under the terminal's font size (Settings → Terminal).
    font_size: gpui::Pixels,
    review: Review,
    /// A press on a line's "+" until its release: the line it started on, the one under the pointer, and whether
    /// it extends the comment being written (Shift).
    selecting: Option<(usize, usize, bool)>,
    /// The comment being written (the workspace owns it and its keys).
    draft: Option<Draft>,
    /// The diff rows a comment row follows, ascending (this render's list), for scroll positions.
    extra_after: Arc<Vec<usize>>,
    /// An image's two versions (HEAD, working tree; None where it doesn't exist), shown instead of a text diff, and
    /// their panes' sizes for fitting.
    images: Option<Versions>,
    panes: [std::rc::Rc<std::cell::Cell<gpui::Size<gpui::Pixels>>>; 2],
}

/// The repo's review comments and where Send takes them (pushed by the workspace).
#[derive(Clone, Default, PartialEq)]
pub struct Review {
    pub comments: Vec<Comment>,
    /// Those without a line to show: this file's outdated ones, and the ones in files with no changes any more.
    pub gone: Vec<Comment>,
    /// The session Send goes to when it isn't the one shown.
    pub target: Option<String>,
    /// Why Send is off.
    pub blocked: Option<&'static str>,
    pub style: crate::settings::CommentStyle,
}

/// A comment being written, drawn as a field under its line.
pub struct Draft {
    pub at: Comment,
    /// The saved comment it edits (not drawn meanwhile).
    pub was: Option<Comment>,
    pub edit: crate::line_edit::LineEdit,
}

/// A list row under a diff line: its comment or the field for the one being written, as one compact row or as
/// the slices of a card (the list's rows all have the line height, so a card is several of them).
enum Extra {
    Comment(Comment),
    Draft,
    /// Card: the space around it, its top and bottom padding, the space between title and text.
    Gap,
    Top,
    Blank,
    Bottom,
    /// Card: title and actions of a saved comment (true), or of the one being written (with the keys hint).
    Head(Comment, bool),
    Text(Comment),
    Field,
}

impl DiffView {
    pub fn new(
        root: PathBuf,
        file: FileChange,
        m: &crate::terminal_element::Metrics,
        (mode, split_style, engine, narrow): (DiffMode, SplitStyle, DiffEngine, bool),
        workspace: WeakEntity<Workspace>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            split_style,
            engine,
            root,
            file,
            layout: None,
            structural: None,
            fallback: None,
            hunks: Default::default(),
            failed: false,
            mode,
            narrow,
            scroll: UniformListScrollHandle::new(),
            drag: Default::default(),
            focus: cx.focus_handle(),
            workspace,
            line_height: m.line_height,
            font_size: m.font_size - z(1.),
            review: Default::default(),
            selecting: None,
            draft: None,
            extra_after: Default::default(),
            images: None,
            panes: Default::default(),
        }
    }

    /// An image file: its HEAD and working-tree versions, shown side by side.
    pub fn set_images(
        &mut self,
        before: Option<Arc<gpui::Image>>,
        after: Option<Arc<gpui::Image>>,
        file: FileChange,
        cx: &mut Context<Self>,
    ) {
        let id = |i: &Option<Arc<gpui::Image>>| i.as_ref().map(|i| i.id());
        let same = self.images.as_ref().is_some_and(|(b, a)| id(b) == id(&before) && id(a) == id(&after));
        if !same {
            // Free the replaced pictures' decoded frames (gpui keeps them until asked).
            if let Some((b, a)) = self.images.take() {
                for old in [b, a].into_iter().flatten() {
                    old.remove_asset(cx);
                }
            }
            self.images = Some((before, after));
        }
        self.file = file;
        cx.notify();
    }

    /// The two versions of an image, each fitted into half the width, with its label, pixel size and file size.
    fn images_body(&self, window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let t = theme::get();
        let Some((before, after)) = self.images.clone() else { return div().into_any_element() };
        let owner = cx.entity_id();
        let side = |ix: usize,
                    label: &'static str,
                    image: Option<Arc<gpui::Image>>,
                    missing: &'static str,
                    window: &mut Window,
                    cx: &mut Context<Self>| {
            let (area, info) = match image {
                Some(image) => {
                    let bytes = image.bytes().len();
                    let id = if ix == 0 { "image-before" } else { "image-after" };
                    let p = crate::files_panel::picture(id, image, false, &self.panes[ix], None, owner, window, cx);
                    let size = p.natural.map(|(w, h)| format!("{w} × {h} · ")).unwrap_or_default();
                    (p.area.into_any_element(), format!("{size}{}", crate::files_panel::fmt_bytes(bytes)))
                }
                None => (
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(t.bg.panel)
                        .child(ui::note(missing))
                        .into_any_element(),
                    String::new(),
                ),
            };
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(z(space::MD))
                        .px(z(space::LG))
                        .py(z(space::XS))
                        .text_size(z(text_size::XS))
                        .child(div().text_color(t.text.primary).child(label))
                        .child(div().text_color(t.text.dim).child(info)),
                )
                .child(area)
        };
        let added = matches!(self.file.kind, 'A' | '?');
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .child(side(0, "HEAD", before, if added { "New file" } else { "Not in HEAD" }, window, cx))
            .child(div().flex_none().w(z(1.)).h_full().bg(t.border.subtle))
            .child(side(1, "Working tree", after, "Deleted", window, cx))
            .into_any_element()
    }

    pub fn set_comments(&mut self, review: Review, draft: Option<Draft>, cx: &mut Context<Self>) {
        let draft = draft.filter(|d| d.at.path == self.file.path);
        if review != self.review || draft.is_some() || self.draft.is_some() {
            (self.review, self.draft) = (review, draft);
            cx.notify();
        }
    }

    /// The diff line (layout index) at a window position; a comment under a line counts as that line.
    fn line_at(&self, p: gpui::Point<gpui::Pixels>) -> Option<usize> {
        let l = self.shown()?;
        let (bounds, offset) = {
            let s = self.scroll.0.borrow();
            (s.base_handle.bounds(), s.base_handle.offset())
        };
        if !bounds.contains(&p) {
            return None;
        }
        let item = ((p.y - bounds.top() - offset.y) / self.line_height).floor().max(0.) as usize;
        side_line(l, self.split(), self.item_row(item))
    }

    /// "+" pressed on `line`. With a comment being written here, Shift takes its range to `line`, and a press on one
    /// of its own lines starts the range again; it keeps its text.
    fn start_selection(&mut self, line: usize, shift: bool, cx: &mut Context<Self>) {
        let draft = self.draft.as_ref().and_then(|d| d.at.span(self.shown()?));
        self.selecting = Some(match draft {
            Some(r) if shift && line < *r.start() => (*r.end(), line, true),
            Some(r) if shift => (*r.start(), line, true),
            Some(r) => (line, line, r.contains(&line)),
            None => (line, line, false),
        });
        cx.notify();
    }

    fn drag_selection(&mut self, ev: &MouseMoveEvent, cx: &mut Context<Self>) {
        let Some((from, to, extend)) = self.selecting else { return };
        if ev.pressed_button != Some(MouseButton::Left) {
            self.selecting = None; // released outside the window
            return cx.notify();
        }
        if let Some(line) = self.line_at(ev.position).filter(|&i| i != to) {
            self.selecting = Some((from, line, extend));
            cx.notify();
        }
    }

    /// The comment for a selection of the shown lines.
    fn comment_on(&self, from: usize, to: usize) -> Option<Comment> {
        let l = self.shown()?;
        Comment::new(&self.root, &self.file.path, l, selection(l, self.split(), from, to))
    }

    fn item_row(&self, ix: usize) -> usize {
        item_to_row(&self.extra_after, ix)
    }

    /// A diff row → its list item (comment rows above push it down).
    fn row_item(&self, row: usize) -> usize {
        row + self.extra_after.iter().filter(|&&r| r < row).count()
    }

    pub fn set_metrics(&mut self, m: &crate::terminal_element::Metrics, cx: &mut Context<Self>) {
        (self.line_height, self.font_size) = (m.line_height, m.font_size - z(1.));
        cx.notify();
    }

    /// The current layout, handed to the next read so an unchanged diff isn't laid out again.
    pub fn layout(&self) -> Option<Arc<Layout>> {
        self.layout.clone()
    }

    pub fn set_layout(&mut self, layout: Option<Arc<Layout>>, file: FileChange, cx: &mut Context<Self>) {
        match layout {
            Some(l) => {
                if self.layout.as_ref().is_some_and(|old| Arc::ptr_eq(old, &l)) && file == self.file && !self.failed {
                    return;
                }
                // A different diff: its structural result is computed again (colors alone keep it).
                if self.layout.as_ref().is_none_or(|old| old.hash != l.hash) {
                    self.structural = None;
                    self.fallback = None;
                    self.selecting = None; // its line indices are the old diff's
                }
                self.layout = Some(l);
                self.failed = false;
            }
            None => self.failed = true,
        }
        self.file = file;
        cx.notify();
    }

    pub fn set_hunks(&mut self, hunks: Arc<HashMap<u32, (bool, bool)>>, cx: &mut Context<Self>) {
        if *hunks != *self.hunks {
            self.hunks = hunks;
            cx.notify();
        }
    }

    /// The structural pass finished: its layout, or why the word diff stays.
    pub fn set_structural(&mut self, result: Result<Arc<Layout>, Fail>, cx: &mut Context<Self>) {
        let top = self.top_line();
        match result {
            Ok(l) => (self.structural, self.fallback) = (Some(l), None),
            Err(e) => (self.structural, self.fallback) = (None, Some(e)),
        }
        self.restore_top(top);
        cx.notify();
    }

    /// The structural pass ran for the current diff (ok or fell back): a refresh of the same diff skips it.
    pub fn structure_settled(&self) -> bool {
        self.structural.is_some() || self.fallback.is_some()
    }

    /// What's drawn: the structural layout when it's preferred and available, else the word one.
    fn shown(&self) -> Option<&Arc<Layout>> {
        match (&self.structural, self.engine) {
            (Some(s), DiffEngine::Auto) => Some(s),
            _ => self.layout.as_ref(),
        }
    }

    /// The unified line at the top of the view (rows differ between split layouts).
    fn top_line(&self) -> Option<usize> {
        let l = self.shown()?;
        let top = self.item_row(self.scroll.0.borrow().base_handle.logical_scroll_top().0);
        Some(if self.split() { split_to_line(l, top) } else { top })
    }

    fn restore_top(&self, line: Option<usize>) {
        if let (Some(line), Some(l), true) = (line, self.shown(), self.split()) {
            self.scroll.scroll_to_item_strict(self.row_item(line_to_split(l, line)), gpui::ScrollStrategy::Top);
        }
    }

    fn split(&self) -> bool {
        self.mode == DiffMode::Split && !self.narrow
    }

    /// Mode, split style or width changed: keep the line at the top in view across a mode switch.
    pub fn set_mode(
        &mut self,
        mode: DiffMode,
        split_style: SplitStyle,
        engine: DiffEngine,
        narrow: bool,
        cx: &mut Context<Self>,
    ) {
        if (mode, split_style, engine, narrow) == (self.mode, self.split_style, self.engine, self.narrow) {
            return;
        }
        self.split_style = split_style;
        if engine != self.engine {
            let top = self.top_line();
            self.engine = engine;
            self.restore_top(top);
        }
        let was_split = self.split();
        (self.mode, self.narrow) = (mode, narrow);
        if was_split != self.split()
            && let Some(l) = &self.layout
        {
            let top = self.item_row(self.scroll.0.borrow().base_handle.logical_scroll_top().0);
            let row = if was_split { split_to_line(l, top) } else { line_to_split(l, top) };
            self.scroll.scroll_to_item_strict(self.row_item(row), gpui::ScrollStrategy::Top);
        }
        cx.notify();
    }

    /// Perf harness: syntax colors arrived.
    pub fn colored(&self) -> bool {
        self.layout.as_ref().is_some_and(|l| l.colored)
    }

    /// Perf harness: how many rows are loaded, and jump to one.
    pub fn loaded_rows(&self) -> usize {
        self.shown().map_or(0, |l| if self.split() { l.split.len() } else { l.lines.len() })
    }

    pub fn scroll_to(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.scroll.scroll_to_item(ix, gpui::ScrollStrategy::Top);
        cx.notify();
    }

    /// File-level Stage / Unstage and Discard…, the view menu (mode, style, engine) and ×.
    fn header_actions(&self) -> impl IntoElement + use<> {
        use crate::git_ops::Job;
        let t = theme::get();
        let f = self.file.clone();
        let (split, _, style, structural, _) = self.view_state();
        let mut view = vec![if split { "Split" } else { "Unified" }];
        if split {
            view.push(if style == SplitStyle::Clean { "Clean" } else { "Classic" });
        }
        view.push(if structural { "Structural" } else { "Word" });
        let plain = |id: &'static str| {
            div()
                .id(id)
                .flex_none()
                .flex()
                .items_center()
                .gap(z(space::XXS))
                .h(z(22.))
                .px(z(space::SM))
                .rounded(z(radius::SM))
                .text_size(z(text_size::XS))
                .text_color(t.text.muted)
                .cursor_pointer()
        };
        let small = |id: &'static str| plain(id).hover(|s| s.bg(t.bg.hover).text_color(t.text.primary));
        let stage = if f.unstaged {
            Some(("Stage", "Stage the whole file", Job::Stage(vec![f.clone()])))
        } else if f.staged {
            Some(("Unstage", "Unstage the whole file", Job::Unstage(vec![f.clone()])))
        } else {
            None
        };
        let (ws, ws2, ws3, ws4) =
            (self.workspace.clone(), self.workspace.clone(), self.workspace.clone(), self.workspace.clone());
        let (r, r2, r3) = (self.root.clone(), self.root.clone(), self.root.clone());
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(z(space::XS))
            .children(stage.map(|(label, hint, job)| {
                small("diff-stage").border_1().border_color(t.border.subtle).child(label).tooltip(tip(hint)).on_click(
                    move |_: &ClickEvent, _, cx| {
                        let _ = ws.update(cx, |w, cx| w.run_git(r.clone(), job.clone(), cx));
                    },
                )
            }))
            .when(f.staged || f.unstaged, |d| {
                d.child(
                    small("diff-discard")
                        .border_1()
                        .border_color(t.border.subtle)
                        .child("Discard…")
                        .tooltip(tip("Back to the last commit (asks first)"))
                        .on_click(move |_: &ClickEvent, window, cx| {
                            let job = Job::Discard(f.clone());
                            let _ = ws2.update(cx, |w, cx| w.confirm_discard(r2.clone(), job, window, cx));
                        }),
                )
            })
            .when(!self.review.comments.is_empty(), |d| {
                let n = self.review.comments.len();
                let again = self.review.comments.iter().all(|c| c.sent);
                let blocked = self.review.blocked;
                let (ws, root) = (self.workspace.clone(), self.root.clone());
                let (ws5, r5) = (self.workspace.clone(), self.root.clone());
                // Accent while there's something new to send; plain once all of it was.
                let fg = if again { t.text.muted } else { t.text.on_accent };
                let look = |d: gpui::Stateful<gpui::Div>| {
                    if again {
                        d.border_1()
                            .border_color(t.border.subtle)
                            .hover(|s| s.bg(t.bg.hover).text_color(t.text.primary))
                    } else {
                        d.bg(t.accent).text_color(fg).hover(|s| s.bg(t.accent).text_color(fg).opacity(0.85))
                    }
                };
                let to = self.review.target.as_deref().unwrap_or("Claude");
                let hint = blocked.map_or_else(
                    || {
                        let whose = match &self.review.target {
                            Some(s) => format!("the Claude in \u{201c}{s}\u{201d}"),
                            None => "this session's Claude".into(),
                        };
                        format!(
                            "Pastes every open comment in this repo into {whose} as one prompt; you press Enter. They \
                             stay until you resolve them"
                        )
                    },
                    str::to_string,
                );
                d.child(
                    look(plain("diff-send"))
                        .when(blocked.is_some(), |d| d.opacity(0.5).cursor_not_allowed())
                        .child(ui::icon(icon::COMMENT, 12., fg))
                        .child(div().max_w(z(260.)).truncate().child(format!(
                            "Send {n} comment{}{} to {to}",
                            if n == 1 { "" } else { "s" },
                            if again { " again" } else { "" }
                        )))
                        .tooltip(tip(hint))
                        .on_click(move |_: &ClickEvent, window, cx| {
                            if blocked.is_none() {
                                let _ = ws.update(cx, |w, cx| w.send_comments(root.clone(), None, window, cx));
                            }
                        }),
                )
                .map(|d| {
                    let (at, probe) = ui::bounds_probe();
                    d.child(
                        look(plain("diff-send-to"))
                            .relative()
                            .px(z(space::XS))
                            .child(probe)
                            .child(ui::icon(icon::CHEVRON_DOWN, 11., fg))
                            .tooltip(tip("Send to another session, or a new one\u{2026}"))
                            .on_click(move |ev: &ClickEvent, _, cx| {
                                let (pos, below) = (ev.position(), at.get());
                                let _ = ws5.update(cx, |w, cx| {
                                    w.open_git_menu(r5.clone(), crate::workspace::GitMenu::SendTo, pos, below, cx)
                                });
                            }),
                    )
                })
            })
            .child({
                let (view_at, probe) = ui::bounds_probe();
                small("diff-view")
                    .relative()
                    .child(probe)
                    .child(view.join(" · "))
                    .child(ui::icon(icon::CHEVRON_DOWN, 11., t.text.dim))
                    .tooltip(tip(crate::keys::sub("Unified / split (Ctrl+Shift+D), split style, structural / word")))
                    .on_click(move |ev: &ClickEvent, _, cx| {
                        let (at, below) = (ev.position(), view_at.get());
                        let _ = ws3.update(cx, |w, cx| {
                            w.open_git_menu(r3.clone(), crate::workspace::GitMenu::DiffView, at, below, cx)
                        });
                    })
            })
            .child(
                small("diff-close")
                    .px(z(space::XS))
                    .child(ui::icon(icon::CLOSE, 13., t.text.muted))
                    .tooltip(tip("Close (Esc)"))
                    .on_click(move |_: &ClickEvent, window, cx| {
                        let _ = ws4.update(cx, |w, cx| w.close_overlay(window, cx));
                    }),
            )
    }

    /// The comments with no line to show (`Review::gone`): listed under the header (still sent), × deletes, ✓
    /// resolves.
    fn outdated_strip(&self) -> Option<gpui::Stateful<gpui::Div>> {
        let t = theme::get();
        let gone = self.review.gone.clone();
        if gone.is_empty() {
            return None;
        }
        Some(
            div()
                .id("review-gone-list")
                .max_h(z(160.))
                .overflow_y_scroll()
                .flex_none()
                .flex()
                .flex_col()
                .gap(z(space::XXS))
                .px(z(space::LG))
                .py(z(space::SM))
                .border_b_1()
                .border_color(t.border.subtle)
                .text_size(z(text_size::XS))
                .text_color(t.text.muted)
                .child("Comments on lines no longer in the diff (still sent):")
                .children(gone.into_iter().enumerate().map(|(i, c)| {
                    let ws = self.workspace.clone();
                    let sent = if c.sent { "sent · " } else { "" };
                    let label = if c.path == self.file.path {
                        format!("L{} · {sent}{}", c.numbers(), c.text)
                    } else {
                        format!("{}:{} · {sent}{}", c.path, c.numbers(), c.text)
                    };
                    let (path, hint) = if c.sent {
                        (icon::CHECK, "Resolve: it's done, remove the comment")
                    } else {
                        (icon::CLOSE, "Delete this comment")
                    };
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(z(space::SM))
                        .child(ui::icon(icon::COMMENT, 11., t.text.dim))
                        .child(div().flex_1().min_w_0().truncate().text_color(t.text.primary).child(label))
                        .child(
                            div()
                                .id(("review-gone", i))
                                .flex_none()
                                .cursor_pointer()
                                .child(ui::icon(path, 11., t.text.dim))
                                .tooltip(tip(hint))
                                .on_click(move |_: &ClickEvent, _, cx| {
                                    let _ = ws.update(cx, |w, cx| w.delete_comment(c.clone(), cx));
                                }),
                        )
                })),
        )
    }

    /// What the view menu shows: (split shown, too narrow for split, style, structural shown, why structural is
    /// off).
    pub fn view_state(&self) -> (bool, bool, SplitStyle, bool, Option<&'static str>) {
        let structural = self.shown().is_some_and(|l| l.engine == Engine::Structural);
        let why = match (self.engine, self.fallback, &self.structural) {
            (DiffEngine::Word, ..) => None,
            (_, Some(f), _) => Some(f.reason()),
            (_, None, None) => Some("Computing the syntax-aware diff…"),
            _ => None,
        };
        (self.split(), self.narrow, self.split_style, structural, why)
    }
}

/// A small segmented control (the diff header's switches).
pub(crate) fn segmented() -> gpui::Div {
    let t = theme::get();
    div()
        .flex()
        .flex_none()
        .p(z(space::XXS))
        .gap(z(space::XXS))
        .rounded(z(radius::MD))
        .bg(t.bg.input)
        .border_1()
        .border_color(t.border.subtle)
}

pub(crate) fn segment(
    id: &'static str,
    label: impl Into<gpui::SharedString>,
    on: bool,
    enabled: bool,
) -> gpui::Stateful<gpui::Div> {
    let t = theme::get();
    div()
        .id(id)
        .px(z(space::SM))
        .rounded(z(radius::SM))
        .text_size(z(text_size::XS))
        .when(on, |d| d.bg(t.bg.selected).shadow_sm().text_color(t.text.primary))
        .when(!on && enabled, |d| d.text_color(t.text.muted).cursor_pointer().hover(|s| s.bg(t.bg.hover)))
        .when(!enabled, |d| d.text_color(t.text.faint).cursor_not_allowed())
        .child(label.into())
}

/// First split row showing unified line `ix` (on either side).
fn line_to_split(l: &Layout, ix: usize) -> usize {
    let ix = ix as u32;
    l.split
        .iter()
        .position(|r| match *r {
            SplitRow::Full(i) => i >= ix,
            SplitRow::Pair(a, b) => a.is_some_and(|i| i >= ix) || b.is_some_and(|i| i >= ix),
        })
        .unwrap_or(0)
}

/// The unified line at split row `ix`.
fn split_to_line(l: &Layout, ix: usize) -> usize {
    match l.split.get(ix) {
        Some(SplitRow::Full(i)) => *i as usize,
        Some(SplitRow::Pair(a, b)) => a.or(*b).unwrap_or(0) as usize,
        None => 0,
    }
}

impl Focusable for DiffView {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

/// Digit columns of the old/new line-number gutters.
#[derive(Clone, Copy)]
struct Geom {
    lh: gpui::Pixels,
    old: usize,
    new: usize,
}

fn digits(n: u32) -> usize {
    n.max(1).ilog10() as usize + 1
}

fn line_colors(kind: LineKind) -> (Option<gpui::Rgba>, gpui::Rgba, Option<gpui::Rgba>, char) {
    let t = theme::get();
    let d = &t.diff;
    match kind {
        LineKind::Add => (Some(d.add_bg), d.add_fg, Some(d.add_word_bg), '+'),
        LineKind::Del => (Some(d.del_bg), d.del_fg, Some(d.del_word_bg), '-'),
        LineKind::Hunk => (None, d.hunk, None, ' '),
        LineKind::Header | LineKind::Meta => (None, t.text.dim, None, ' '),
        LineKind::Context => (None, d.context, None, ' '),
    }
}

/// How a line is drawn. Clean (split only): no line background or marker; a paired changed line shows syntax
/// colors with only its changed tokens in red/green (bold, faint background); an unpaired one is all red/green.
/// Structural layouts add Quiet (a removed/added line with nothing changed on it: reformatting) and Moved (only
/// moved code on it): syntax colors, no line background.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Look {
    Classic,
    CleanPaired,
    CleanWhole,
    Quiet,
    Moved,
}

/// Clean style colors of a changed line: (text/number color, token background); None for other kinds.
fn clean_tone(kind: LineKind) -> Option<(gpui::Rgba, gpui::Rgba)> {
    let d = &theme::get().diff;
    match kind {
        LineKind::Del => Some((d.clean_del, d.clean_del_bg)),
        LineKind::Add => Some((d.clean_add, d.clean_add_bg)),
        _ => None,
    }
}

/// One line as a single text run: right-aligned line numbers (`nums`: number, width), marker, text; gutter
/// color, syntax colors and word highlights as highlight ranges. One shaped line per row keeps scrolling cheap.
/// `clean`: the Clean split style (no +/- markers).
fn line_text(l: &DLine, nums: &[(Option<u32>, usize)], look: Look, clean: bool) -> gpui::Div {
    use std::fmt::Write;
    let t = theme::get();
    let (_, mut fg, word_bg, marker) = line_colors(l.kind);
    let tone = clean_tone(l.kind);
    let (marker, gutter_color) = match look {
        Look::Classic => (marker, t.diff.gutter),
        Look::CleanPaired | Look::CleanWhole => (' ', tone.map_or(t.diff.gutter, |(c, _)| c)),
        Look::Quiet => (if clean || tone.is_none() { ' ' } else { '~' }, t.diff.gutter),
        Look::Moved => (if clean { ' ' } else { marker }, t.diff.moved),
    };
    let mut s = String::with_capacity(l.text.len() + 16);
    for &(n, w) in nums {
        match n {
            Some(n) => write!(s, "{n:>w$} ").unwrap(),
            None => write!(s, "{:w$} ", "").unwrap(),
        }
    }
    let gutter = s.len();
    write!(s, " {marker} ").unwrap();
    let start = s.len();
    s.push_str(&l.text);
    let mut hl = vec![(0..gutter, HighlightStyle { color: Some(gutter_color.into()), ..Default::default() })];
    let range = |r: &git::layout::Run| start + r.range.start as usize..start + r.range.end as usize;
    let syntax = |r: &git::layout::Run| r.class.and_then(|c| t.syntax.color(c)).map(Into::into);
    let moved_bg = |r: &git::layout::Run| r.moved.then(|| t.diff.moved_bg.into());
    match (look, tone) {
        // Whole added/removed line: all of it in the tone, nothing else.
        (Look::CleanWhole, Some((c, _))) => fg = c,
        // Code colors; changed tokens in the tone (bold, faint background), moved ones on the moved background.
        (Look::CleanPaired | Look::Quiet | Look::Moved, _) => {
            fg = t.diff.context;
            hl.extend(l.runs.iter().map(|r| {
                let style = match tone {
                    Some((c, bg)) if r.word => HighlightStyle {
                        color: Some(c.into()),
                        background_color: Some(bg.into()),
                        font_weight: Some(gpui::FontWeight::BOLD),
                        ..Default::default()
                    },
                    _ => HighlightStyle { color: syntax(r), background_color: moved_bg(r), ..Default::default() },
                };
                (range(r), style)
            }));
        }
        // Classic (and context lines): syntax sets the text color; the word-diff background sits on top.
        _ => hl.extend(l.runs.iter().map(|r| {
            let style = HighlightStyle {
                color: syntax(r),
                background_color: word_bg.filter(|_| r.word).map(Into::into).or_else(|| moved_bg(r)),
                ..Default::default()
            };
            (range(r), style)
        })),
    }
    div()
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .whitespace_nowrap()
        .text_color(fg)
        .child(StyledText::new(s).with_highlights(hl))
}

/// "moved to L12" (old side) / "moved from L40" (new side) at the end of a moved block's first line.
fn moved_hint(l: &DLine) -> Option<gpui::Div> {
    let n = l.moved?;
    let what = if l.kind == LineKind::Del { "moved to" } else { "moved from" };
    Some(
        div()
            .flex_none()
            .pl(z(space::SM))
            .text_size(z(text_size::XS))
            .text_color(theme::get().diff.moved)
            .child(format!("{what} L{n}")),
    )
}

/// A structural layout's look for one line (per side: alignment by matched nodes can put a changed line next to
/// a reformatted one).
fn structural_look(l: &DLine, clean: bool) -> Look {
    if !matches!(l.kind, LineKind::Del | LineKind::Add) {
        return if clean { Look::CleanWhole } else { Look::Classic };
    }
    if l.same {
        Look::Quiet
    } else if l.words.is_empty() {
        Look::Moved
    } else if !clean {
        Look::Classic
    } else if whole(l) {
        Look::CleanWhole
    } else {
        Look::CleanPaired
    }
}

/// All of the line's non-blank text is changed (a new or deleted line): drawn as a whole line, not token-wise.
fn whole(l: &DLine) -> bool {
    let changed: usize = l
        .words
        .iter()
        .map(|r| l.text[r.start as usize..r.end as usize].chars().filter(|c| !c.is_whitespace()).count())
        .sum();
    changed >= l.text.chars().filter(|c| !c.is_whitespace()).count()
}

fn unified_row(l: &DLine, g: Geom, structural: bool) -> gpui::Div {
    let look = if structural { structural_look(l, false) } else { Look::Classic };
    let (bg, ..) = line_colors(l.kind);
    div()
        .flex()
        .w_full()
        .h(g.lh)
        .pr(z(14.))
        .when_some(bg.filter(|_| look == Look::Classic), |r, bg| r.bg(bg))
        .child(line_text(l, &[(l.old, g.old), (l.new, g.new)], look, false))
        .children(moved_hint(l))
}

fn split_half(l: Option<&DLine>, old_side: bool, g: Geom, look: Look, clean: bool) -> gpui::Div {
    let half = div().flex().flex_1().flex_basis(z(0.)).min_w_0().h_full().overflow_hidden();
    let Some(l) = l else {
        return half.when(!clean, |h| h.bg(theme::get().diff.filler));
    };
    let num = if old_side { (l.old, g.old) } else { (l.new, g.new) };
    if !clean {
        let (bg, ..) = line_colors(l.kind);
        return half
            .when_some(bg.filter(|_| look == Look::Classic), |h, bg| h.bg(bg))
            .child(line_text(l, &[num], look, false))
            .children(moved_hint(l));
    }
    // Clean: a thin bar by the number marks a whole added/removed line, or moved code (same width everywhere, so
    // text aligns).
    let bar = match look {
        Look::CleanWhole => clean_tone(l.kind).map(|(c, _)| c),
        Look::Moved => Some(theme::get().diff.moved),
        _ => None,
    };
    half.child(div().flex_none().w(z(2.)).h_full().when_some(bar, |b, c| b.bg(c)))
        .child(line_text(l, &[num], look, true))
        .children(moved_hint(l))
}

/// Clean style of a split row: a removed/added pair with changed tokens to show is drawn token-wise; anything else
/// (one-sided, too different, nothing token-level changed) as whole lines.
fn clean_look(left: Option<&DLine>, right: Option<&DLine>) -> Look {
    match (left, right) {
        (Some(x), Some(y))
            if x.kind == LineKind::Del && y.kind == LineKind::Add && !(x.words.is_empty() && y.words.is_empty()) =>
        {
            Look::CleanPaired
        }
        _ => Look::CleanWhole,
    }
}

fn split_row(l: &Layout, r: SplitRow, g: Geom, style: SplitStyle) -> gpui::Div {
    match r {
        SplitRow::Full(i) => {
            div().flex().w_full().h(g.lh).child(line_text(&l.lines[i as usize], &[(None, g.old)], Look::Classic, false))
        }
        SplitRow::Pair(a, b) => {
            let get = |i: Option<u32>| i.map(|i| &l.lines[i as usize]);
            let (left, right) = (get(a), get(b));
            let clean = style == SplitStyle::Clean;
            let (ll, rl) = if l.engine == Engine::Structural {
                let look = |x: Option<&DLine>| x.map_or(Look::CleanWhole, |x| structural_look(x, clean));
                (look(left), look(right))
            } else {
                let look = if clean { clean_look(left, right) } else { Look::Classic };
                (look, look)
            };
            div()
                .flex()
                .w_full()
                .h(g.lh)
                .pr(z(14.))
                .child(split_half(left, true, g, ll, clean))
                .child(div().flex_none().w(z(1.)).h_full().bg(theme::get().border.subtle))
                .child(split_half(right, false, g, rl, clean))
        }
    }
}

impl Render for DiffView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::perf::event("diff view render");
        let t = theme::get();
        let f = &self.file;
        let name = f.path.rsplit_once('/').map_or(f.path.as_str(), |(_, n)| n);
        let header = ui::overlay_header()
            .child(ui::file_glyph(name, 14., ui::icon(ui::file_icon(name), 14., theme::git_kind(f.kind))))
            // The file name first, its directory after it in dim: the directory gives up its width first.
            .child(shrink(div().min_w_0().truncate().text_color(t.text.primary), 1.).child(match &f.orig {
                Some(o) => format!("{o} → {name}"),
                None => name.to_string(),
            }))
            .children(f.path.rsplit_once('/').map(|(dir, _)| {
                shrink(div().min_w_0().truncate().text_size(z(text_size::XS)).text_color(t.text.dim), 10_000.)
                    .child(format!("{dir}/"))
            }))
            .child(div().text_size(z(text_size::XS)).child(line_counts(f.lines)))
            // Only staging gets a chip: unstaged is the usual state, and untracked shows in the icon's colour.
            .children(match (f.staged, f.unstaged) {
                (true, true) => Some(ui::pill("staged + unstaged")),
                (true, false) => Some(ui::pill("staged")),
                _ => None,
            })
            .child(div().flex_1())
            .child(self.header_actions());
        let body = match (self.shown(), self.failed) {
            _ if self.images.is_some() => self.images_body(window, cx),
            (_, true) => ui::note("Couldn't read the diff").text_color(t.state.error).into_any_element(),
            (None, _) => ui::note("Loading…").into_any_element(),
            (Some(l), _) if l.lines.is_empty() => {
                // The second: opened for its comments (the Changes panel's line).
                let changed = self.file.staged || self.file.unstaged;
                ui::note(if changed { "No textual changes (mode change or binary)" } else { "No changes in this file" })
                    .into_any_element()
            }
            (Some(l), _) => {
                let (l, split, style) = (l.clone(), self.split(), self.split_style);
                let structural = l.engine == Engine::Structural;
                let actions = HunkActions {
                    hunks: self.hunks.clone(),
                    root: self.root.clone(),
                    file: self.file.clone(),
                    ws: self.workspace.clone(),
                };
                let g = Geom { lh: self.line_height, old: digits(l.max_old), new: digits(l.max_new) };
                let rows = if split { l.split.len() } else { l.lines.len() };
                // Rows under commented lines (and the one being written): (diff row above, what).
                let editing = self.draft.as_ref().and_then(|d| d.was.as_ref());
                let here = self.review.comments.iter().filter(|c| c.path == self.file.path && !c.outdated);
                let here: Vec<_> = here.filter(|c| Some(*c) != editing).collect();
                let draft = self.draft.as_ref().map(|d| &d.at);
                let picked = match self.selecting {
                    Some((from, to, _)) => Some(selection(&l, split, from, to)),
                    None => draft.and_then(|d| d.span(&l)),
                };
                let ranges = here.iter().filter(|c| !c.code.is_empty()).filter_map(|c| c.span(&l)).collect();
                let mut extras: Vec<(usize, Extra)> = Vec::new();
                if !here.is_empty() || draft.is_some() {
                    for ix in 0..rows {
                        let Some(key) = side_line(&l, split, ix)
                            .map(|i| &l.lines[i])
                            .and_then(|d| crate::review::key(d.kind, d.old, d.new))
                        else {
                            continue;
                        };
                        let card = self.review.style == crate::settings::CommentStyle::Card;
                        let mut parts = Vec::new();
                        for c in here.iter().filter(|c| (c.old, c.line) == key).map(|c| (*c).clone()) {
                            use Extra::*;
                            if card {
                                parts.extend([Gap, Top, Head(c.clone(), true), Blank, Text(c), Bottom, Gap]);
                            } else {
                                parts.push(Comment(c));
                            }
                        }
                        if let Some(d) = draft.filter(|d| (d.old, d.line) == key) {
                            use Extra::*;
                            if card {
                                parts.extend([Gap, Top, Head(d.clone(), false), Blank, Field, Bottom, Gap]);
                            } else {
                                parts.push(Draft);
                            }
                        }
                        extras.extend(parts.into_iter().map(|p| (ix, p)));
                    }
                }
                self.extra_after = Arc::new(extras.iter().map(|e| e.0).collect());
                // The list item each extra row is (below its line, after the extras above it).
                let at: Vec<usize> = extras.iter().enumerate().map(|(k, e)| e.0 + 1 + k).collect();
                let gutter = if split { g.old.max(g.new) + 4 } else { g.old + g.new + 5 };
                let commenter = Commenter {
                    view: cx.entity().downgrade(),
                    picked,
                    ranges,
                    ws: self.workspace.clone(),
                    indent: " ".repeat(gutter).into(),
                    lh: g.lh,
                    draft: self.draft.as_ref().map(|d| d.edit.clone()),
                };
                let count = rows + extras.len() + l.truncated as usize;
                let list = uniform_list("diff-lines", count, move |range, _, _| {
                    range
                        .map(|ix| {
                            let k = at.partition_point(|&p| p < ix);
                            if at.get(k) == Some(&ix) {
                                return commenter.extra(&extras[k].1, ix);
                            }
                            let ix = ix - k;
                            if ix >= rows {
                                return div()
                                    .h(g.lh)
                                    .pl(z(space::LG))
                                    .text_color(theme::get().state.needs_you)
                                    .child("… diff truncated (too large to show)");
                            }
                            let (row, line) = if split {
                                let line = match l.split[ix] {
                                    SplitRow::Full(i) => Some(i),
                                    SplitRow::Pair(..) => None,
                                };
                                (
                                    commenter.wrap(
                                        split_row(&l, l.split[ix], g, style),
                                        &l,
                                        side_line(&l, true, ix),
                                        ix,
                                    ),
                                    line,
                                )
                            } else {
                                let dl = &l.lines[ix];
                                (commenter.wrap(unified_row(dl, g, structural), &l, Some(ix), ix), Some(ix as u32))
                            };
                            match line.and_then(|i| Some((i, l.lines[i as usize].span?))) {
                                Some((i, span)) => row.child(actions.buttons(i, span)),
                                None => row,
                            }
                        })
                        .collect::<Vec<_>>()
                })
                .track_scroll(&self.scroll)
                .font_family(MONO_FONT)
                // One glyph per character: a ligature (`>=` → `≥`) would split under a word highlight.
                .font_features(gpui::FontFeatures::disable_ligatures())
                .text_size(self.font_size)
                .line_height(self.line_height);
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(list.size_full())
                    .child(scrollbar(self.scroll.clone(), self.drag.clone(), cx.entity_id()))
                    .into_any_element()
            }
        };
        // Plain closures for what opens a comment, not `cx.listener`: the workspace updates this view then.
        let release = {
            let (view, ws) = (cx.entity().downgrade(), self.workspace.clone());
            move |_: &MouseUpEvent, window: &mut Window, cx: &mut gpui::App| {
                let picked = view.update(cx, |v, cx| {
                    let (from, to, extend) = v.selecting.take()?;
                    cx.notify();
                    Some((v.comment_on(from, to)?, extend))
                });
                if let Ok(Some((c, extend))) = picked {
                    let _ = ws.update(cx, |w, cx| w.open_comment(c, extend, window, cx));
                }
            }
        };
        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(t.bg.base)
            .on_mouse_move(cx.listener(|v, ev: &MouseMoveEvent, _, cx| v.drag_selection(ev, cx)))
            // Always there: a quick click is released before the frame that shows the press.
            .on_mouse_up(MouseButton::Left, release.clone())
            .on_mouse_up_out(MouseButton::Left, release)
            .track_focus(&self.focus)
            .on_key_down({
                // Plain closure, not `cx.listener`: closing re-enters the workspace, which reads this view.
                let (ws, view) = (self.workspace.clone(), cx.entity().downgrade());
                move |ev: &KeyDownEvent, window, cx| {
                    let ks = &ev.keystroke;
                    // C: comment on the line under the pointer.
                    if ks.key == "c" && !ks.modifiers.modified() {
                        let at = window.mouse_position();
                        let c = view.read_with(cx, |v, _| {
                            let line = v.line_at(at).filter(|_| v.draft.is_none())?;
                            v.comment_on(line, line)
                        });
                        if let Ok(Some(c)) = c {
                            cx.stop_propagation();
                            let _ = ws.update(cx, |w, cx| w.open_comment(c, false, window, cx));
                        }
                    }
                    if ks.key == "escape" && !ks.modifiers.modified() {
                        let _ = ws.update(cx, |w, cx| w.close_overlay(window, cx));
                        cx.stop_propagation();
                    }
                }
            })
            .child(header)
            .children(self.outdated_strip())
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_past_the_end_and_comment_rows_find_their_line() {
        // `-a -b -c +x`, then `y`: split rows (a,x) (b,) (c,) (y,y) in some pairing.
        let diff = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,4 +1,2 @@\n-a one\n-b two\n-c three\n+zzz\n y\n";
        let l = git::layout::layout(&git::parse_diff(diff.as_bytes()));
        for split in [false, true] {
            let rows = if split { l.split.len() } else { l.lines.len() };
            assert!(side_line(&l, split, rows - 1).is_some());
            assert_eq!(side_line(&l, split, rows), None, "the space under the last line");
            assert_eq!(side_line(&l, split, rows + 50), None);
        }
        // A drag over all split rows takes every line in them.
        let (first, last) = (side_line(&l, true, 1).unwrap(), side_line(&l, true, l.split.len() - 1).unwrap());
        assert_eq!(selection(&l, true, first, last), 1..=5);
        assert_eq!(selection(&l, true, last, first), 1..=5);
        assert_eq!(selection(&l, true, first, first), first..=first, "one row: its own line");

        // Rows 0-3; a two-row comment under row 1, a one-row one under row 2.
        let rows: Vec<usize> = (0..7).map(|i| item_to_row(&[1, 1, 2], i)).collect();
        assert_eq!(rows, [0, 1, 1, 1, 2, 2, 3]);
    }

    #[test]
    fn clean_style_pairs_only_rows_with_token_changes() {
        let line = |kind, words: Vec<std::ops::Range<u32>>| DLine {
            kind,
            old: None,
            new: None,
            text: "x".into(),
            words,
            moves: Vec::new(),
            moved: None,
            same: false,
            span: None,
            runs: Vec::new(),
        };
        let (del, add) = (line(LineKind::Del, vec![]), line(LineKind::Add, std::iter::once(0..1).collect()));
        assert!(clean_look(Some(&del), Some(&add)) == Look::CleanPaired, "one side's change is enough");
        let plain_add = line(LineKind::Add, vec![]);
        assert!(clean_look(Some(&del), Some(&plain_add)) == Look::CleanWhole, "zipped/too different: whole lines");
        assert!(clean_look(None, Some(&add)) == Look::CleanWhole);
        let ctx = line(LineKind::Context, vec![]);
        assert!(clean_look(Some(&ctx), Some(&ctx)) == Look::CleanWhole, "context has no tone anyway");
    }

    fn repo(name: &str) -> git::Repo {
        let d = std::env::temp_dir().join(format!("dirigent-repos-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        assert!(std::process::Command::new("git").args(["init", "-q"]).current_dir(&d).status().unwrap().success());
        match git::discover(&d) {
            git::Discovery::Repo(r) => r,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn two_windows_share_a_repos_watcher() {
        let (a, tracker, watched) = (repo("shared"), crate::changes::Tracker::new().0, Watched::default());
        let (mut one, _rx) = Repos::new(tracker.clone(), watched.clone());
        let (mut two, rx) = Repos::new(tracker, watched.clone());
        one.acquire(a.clone());
        two.acquire(a.clone());
        assert!(Rc::ptr_eq(&one.hold(&a.root).unwrap(), &two.hold(&a.root).unwrap()));
        assert!(rx.try_recv().is_ok(), "the second window shows the status there is");
        // The session moved: the first window lets go, the second is still told.
        one.release(&a.root);
        assert_eq!(two.hold(&a.root).unwrap().windows.lock().unwrap().len(), 1);
        std::fs::write(a.root.join("new"), "x").unwrap();
        let start = std::time::Instant::now();
        while rx.try_recv().is_err() {
            assert!(start.elapsed().as_secs() < 10, "no news in the second window");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        two.release(&a.root);
        assert!(watched.borrow().values().all(|w| w.upgrade().is_none()), "nobody watches it");
        let _ = std::fs::remove_dir_all(a.root);
    }

    #[test]
    fn watchers_are_shared_and_dropped_with_the_last_tab() {
        let (a, b) = (repo("a"), repo("b"));
        let (mut repos, _rx) = Repos::new(crate::changes::Tracker::new().0, Default::default());
        repos.acquire(a.clone());
        repos.acquire(a.clone()); // second tab in the same repo
        assert_eq!(repos.watched(), vec![(a.root.clone(), 2)]);
        // One tab cd's into repo B: A's watcher stays for the other tab.
        repos.release(&a.root);
        repos.acquire(b.clone());
        assert_eq!(repos.watched(), vec![(a.root.clone(), 1), (b.root.clone(), 1)]);
        // The other one follows: A is unused and dropped.
        repos.release(&a.root);
        repos.acquire(b.clone());
        assert_eq!(repos.watched(), vec![(b.root.clone(), 2)]);
        repos.release(&b.root);
        repos.release(&b.root);
        assert!(repos.watched().is_empty());
        for r in [a, b] {
            let _ = std::fs::remove_dir_all(r.root);
        }
    }
}
