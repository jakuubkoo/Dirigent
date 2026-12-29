//! Root view: session list, sidebar, the active terminal (cached view), modal, resize policy.

use crate::theme::{self as theme, radius, space, text_size, z};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use gpui::{
    Context, Entity, EntityId, FocusHandle, Focusable, KeyDownEvent, Render, SharedString, Task, Window, actions, div,
    prelude::*,
};
use session::{Session, Size};

use crate::agent::{self, Hub};
use crate::diff_syntax::{self, syntax_off};
use crate::file_tree::{self, Marks, Row};
use crate::files_panel::{Content, FileView, FilesPanel, Loaded, TreeData};
use crate::git_panel::{self, DiffView, GitPanel, PanelView, Repos};
use crate::layout::{self, Dock, Panel};
use crate::line_edit::{Edit, LineEdit};
use crate::notify;
use crate::persist::{self, State as Saved, TabState, WindowMode, WindowState};
use crate::settings::{self, Settings};
use crate::terminal_element::Metrics;
use crate::terminal_view::{Banner, PADDING, TerminalView};
use crate::window_chrome::{self, Chrome};

actions!(
    dirigent,
    [
        /// Cmd+Q on macOS (asks first while the editor has unsaved edits).
        QuitApp,
        NewSession,
        NewInProject,
        NewTerminal,
        CloseSession,
        NextSession,
        PrevSession,
        Rename,
        ToggleSidebar,
        NextNeedsYou,
        ResumeAll,
        ShowChanges,
        ShowFiles,
        ToggleDiffMode,
        OpenSettings,
        ToggleBrowser,
        ZoomIn,
        ZoomOut,
        ZoomReset,
        SessionMenu,
        QuickOpen,
        CommandPalette,
        FindInFiles,
        FindInTerminal,
        GitSync,
        GitFetch,
        GitPull,
        GitPush,
        SwitchBranch,
        SessionHistory,
        ConnectRemote,
        DisconnectRemote,
        PairShowCode,
        PairLetIn,
        Activate1,
        Activate2,
        Activate3,
        Activate4,
        Activate5,
        Activate6,
        Activate7,
        Activate8,
        Activate9
    ]
);

const DIVIDER: f32 = 4.;
const COLLAPSED: f32 = 14.;
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(100);
const SAVE_DEBOUNCE: Duration = Duration::from_millis(500);
/// The second option of claude's folder trust dialog (2.1.318), answered when we start claude in a new session.
const TRUST_PROMPT: &str = "Yes, I trust this folder";

struct Tab {
    id: usize,
    /// How its shell reads typed lines (set when the shell starts).
    syntax: crate::projects::Syntax,
    /// A name the user set (rename, setup dialog): always shown, never replaced.
    custom: Option<String>,
    /// The automatic name (Claude's title or the first prompt); `Workspace::tab_title` resolves what is shown.
    auto: Option<agent::Auto>,
    /// Directory the tab belongs to (kept even if it no longer exists; the shell then starts in $HOME).
    cwd: PathBuf,
    dir_missing: bool,
    /// None until the tab is first viewed (restored tabs spawn lazily).
    view: Option<Entity<TerminalView>>,
    /// The file tabs above the preview, in order (the shown one is the overlay). Leaving one with unsaved
    /// edits asks first; only showing a host's session keeps them, behind it.
    files: Vec<Entity<FileView>>,
    /// More shells in the session (Ctrl+T), tabs after the session's own in the header row. Plain shells: no
    /// Claude hooks, their `cd` doesn't move the session. A restart starts as many again, in the session's
    /// directory (ponytail: not each shell's own; plain shells report no cwd).
    terms: Vec<Entity<TerminalView>>,
    /// Restored extra shells not started yet: they start with the session's own shell (`ensure_spawned`).
    pending_terms: usize,
    claude_session: Option<String>,
    claude_args: Vec<String>,
    /// The git repo `cwd` is in (resolved off-thread when the tab spawns and on every cwd change).
    repo: TabRepo,
    /// Bumped per resolve: only the newest one applies (`cd a; cd b` in quick succession).
    repo_gen: u64,
    /// Bumped per Esc/Ctrl-C typed while its agent works: only the newest interrupt check runs.
    interrupt_gen: u64,
    /// Claude Code's cwd from its last hook, as last applied (so each change is applied once).
    hook_cwd: Option<PathBuf>,
    /// File tree: expanded directories (persisted) and the selection.
    tree: file_tree::TreeState,
    /// Sidebar group of a tab that isn't spawned yet (nearest ancestor with `.git`; no git call, no watcher).
    group_hint: Option<PathBuf>,
    /// The agent's `notice_seq` last considered for a desktop notification.
    notified_seq: u64,
    /// The agent's `exits` last seen: a new exit offers the resume banner.
    exits_seen: u64,
    /// Changes panel: This agent (Some(true)) / All; None = the default (This agent when an agent ran).
    agent_only: Option<bool>,
    /// Opened as a new session (picker, `+`, CLI): its project is remembered once its repo is resolved.
    remember: bool,
    /// A linked worktree's main checkout (its sidebar group, its project); also the hint for unspawned tabs.
    main_root: Option<PathBuf>,
    /// Windows: the WSL distro its shell runs in (a tab started in `\\wsl.localhost\<distro>\…`); its cwd reports
    /// and hooks name Linux paths, mapped into the distro.
    wsl: Option<String>,
    /// Keeps `wsl`'s git server up while the tab is open.
    _wsl_server: Option<git::wsl::Hold>,
    /// Refreshes the tab's repo when it has no watches (inside WSL): the shell's prompt reports call it.
    #[cfg_attr(not(windows), allow(dead_code))]
    touch: Arc<std::sync::Mutex<Option<git::Toucher>>>,
}

/// Project defaults dialog: start claude, its flags, the setup command for new worktrees, where worktrees go.
pub(super) struct Defaults {
    pub root: PathBuf,
    pub auto: bool,
    pub flags: LineEdit,
    pub setup: LineEdit,
    pub wt_dir: LineEdit,
    /// 0 the checkbox, 1 flags, 2 setup, 3 worktree dir.
    pub focus: u8,
}

/// How `new_session_with` opens a session.
#[derive(Default)]
pub(super) struct SessionOpts {
    pub name: Option<String>,
    /// None: the project's default.
    pub claude: Option<bool>,
    pub prompt: Option<String>,
    /// Run the project's setup command first (a fresh worktree).
    pub setup: bool,
    /// The project whose defaults apply (None: the one containing the directory).
    pub project: Option<PathBuf>,
    /// `claude --resume <id>` with the project's flags instead of a fresh claude (History).
    pub resume: Option<String>,
    /// Flags after the project's (a review session's read-only tools).
    pub args: Vec<String>,
}

/// What covers the terminal area: a diff, a file preview or Settings. The active session is hidden meanwhile.
#[derive(Clone)]
enum Overlay {
    Diff(Entity<DiffView>),
    File(Entity<FileView>),
    Settings(Entity<crate::settings_view::SettingsView>),
    /// A database table (Database panel).
    Table(Entity<crate::db_panel::TableView>),
    /// One of the session's extra shells (`Tab::terms`); its session goes invisible when it is dropped.
    Terminal(Entity<TerminalView>, std::rc::Rc<Session>),
}

#[derive(Clone, PartialEq)]
enum TabRepo {
    /// Not spawned yet: no discovery, no watcher.
    Unknown,
    Pending,
    NotRepo,
    GitMissing,
    /// Holds one reference on that root's watcher in `Workspace::repos`.
    Repo(PathBuf),
}

enum Modal {
    /// New session: the project picker (Ctrl+Shift+T, the title-bar `+`).
    Picker(Box<projects_ui::Picker>),
    Rename {
        tab: usize,
        edit: LineEdit,
        /// The name the field opened with: an automatic name may change meanwhile.
        was: String,
    },
    /// A host session's name, edited in its row; empty: the automatic name.
    RemoteRename {
        /// Its host (`Remote::no`).
        host: u32,
        tab: u64,
        edit: LineEdit,
        was: String,
    },
    ProjectRename {
        root: PathBuf,
        edit: LineEdit,
    },
    /// Remote: Connect…: the host to ssh into.
    Connect {
        edit: LineEdit,
    },
    /// Remote: a pairing code to type on the host; `Err` when it didn't work out.
    PairCode(Result<crate::pair::Offer, String>),
    /// Remote: another machine's pairing code typed here.
    LetIn(remote_ui::LetIn),
    /// A saved host's name (Settings → Remote).
    HostRename {
        host: String,
        edit: LineEdit,
    },
    /// Remote: the commit message for the changes in a host session's repo: the picked files, or all
    /// (None).
    RemoteCommit {
        tab: u64,
        root: String,
        files: Option<Vec<String>>,
        edit: LineEdit,
    },
    /// A review comment on a diff line (new, or editing the one there; empty deletes it).
    Comment {
        at: Box<crate::review::Comment>,
        /// The saved comment it edits.
        was: Option<Box<crate::review::Comment>>,
        edit: LineEdit,
    },
    /// Per-project defaults: start claude in new sessions, its flags (typed; filtered on save).
    ProjectDefaults(Box<Defaults>),
    /// New session setup: name, shared directory or a new worktree, claude + first prompt.
    Setup(Box<setup::Setup>),
    /// Closing the last session in a linked worktree / Remove… from the list: keep or remove it.
    CloseWorktree(Box<setup::CloseWt>),
    Worktrees(Box<setup::WtList>),
    /// The title bar's search dropdown (quick open, commands, search in files, go to line).
    CommandCenter(Box<command_center::Cc>),
    /// Switch / create a branch in the active session's repo.
    Branches(Box<branches_ui::Branches>),
    /// A project's past Claude sessions.
    History(Box<history_ui::History>),
    /// "Discard …?" / "Commit … files of this agent?" before a git write; `ok` is the action button's label.
    Confirm {
        title: String,
        body: String,
        files: Vec<(String, crate::changes::Mark)>,
        ok: &'static str,
        danger: bool,
        then: Then,
    },
}

/// Closing the window (title-bar x, the compositor) drops the workspace before `on_app_quit` runs, and with it the
/// throttled save task: a change from the last 500 ms would be lost. Save it here.
impl Drop for Workspace {
    fn drop(&mut self) {
        if self.save_pending
            && let Err(e) = persist::save(&self.state_path, &self.snapshot())
        {
            eprintln!("dirigent: saving state failed: {e}");
        }
    }
}

/// A project's file list and whether it hit the index cap.
pub type ProjectFiles = (Arc<Vec<git::index::Entry>>, bool);

/// The Changes panel's dropdowns (`MenuKind::Git`).
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum GitMenu {
    /// The repo bar's ⋯.
    More,
    /// The commit button's ▾.
    Commit,
    /// The diff header's view menu: unified/split, split style, structural/word.
    DiffView,
    /// The repo bar's Review…: what a review session looks at.
    Review,
    /// The diff header's Send ▾: which session gets the review comments.
    SendTo,
}

/// A repo's PR strip: for which branch, the last answer, a lookup running.
#[derive(Default)]
struct PrSlot {
    branch: String,
    view: Option<crate::pr::View>,
    loading: bool,
}

/// What a confirm dialog's action button does.
enum Then {
    Git(PathBuf, crate::git_ops::Job),
    /// Switch the branch of this host session's repo (`remote::Msg::Switch`).
    RemoteSwitch(u64, u8, String),
    /// Discard changes of a host session's repo.
    RemoteDiscard(crate::remote::Discard),
    /// Discard the open editor's unsaved edits, then do this.
    Leave(Leave),
    /// Close / restart the tab with this id (claude runs in it).
    Close(usize),
    Restart(usize),
    /// Close the session's own shell of the tab with this id (claude runs in it); an extra one takes its place.
    CloseShell(usize),
    /// History: resume this session in a new tab (it may run elsewhere).
    Resume {
        dir: PathBuf,
        id: String,
        project: PathBuf,
    },
    /// Take this paired machine's ssh key out.
    ShutOut(crate::pair::Machine),
    /// Forget this saved host, with what its projects saved.
    ForgetHost(String),
    /// Download and run this release's installer, then quit.
    Update(crate::update::Version),
    /// A review session for this repo (Changes panel → Review…).
    Review(PathBuf, crate::review::Scope),
    /// Trust a plugin, then run what was asked of it.
    TrustPlugin(plugin_run::TrustPlugin),
}

/// What was about to replace or close the open editor when it asked about its unsaved edits.
enum Leave {
    CloseOverlay,
    Show(Overlay),
    /// Tab ids (indices move meanwhile).
    Activate(usize),
    CloseTab(usize),
    /// A file tab (its view's entity id).
    CloseFile(EntityId),
    FindInTerminal(Option<String>),
    /// What drops the connected host's open file (another one opened there, a disconnect).
    Host(Box<HostThen>),
    Quit,
    /// An update that waited for the unsaved edits (`Phase::Ready`).
    Update(crate::update::Version, Option<PathBuf>),
}

type HostThen = dyn FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>);

/// A session row being dragged: its tab id, sidebar group and vector index when the drag began.
#[derive(Clone)]
pub(super) struct SessionDrag {
    id: usize,
    group: Option<PathBuf>,
    pos: usize,
    name: SharedString,
}

/// Where a session dropped on the terminal goes: beside the shown one on that side.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Zone {
    Left,
    Right,
    Top,
    Bottom,
}

impl Zone {
    /// The side of `bounds` nearest to `at`.
    fn of(at: gpui::Point<gpui::Pixels>, bounds: gpui::Bounds<gpui::Pixels>) -> Zone {
        let fx = f32::from(at.x - bounds.left()) / f32::from(bounds.size.width).max(1.);
        let fy = f32::from(at.y - bounds.top()) / f32::from(bounds.size.height).max(1.);
        [(fx, Zone::Left), (1. - fx, Zone::Right), (fy, Zone::Top), (1. - fy, Zone::Bottom)]
            .into_iter()
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map_or(Zone::Right, |(_, z)| z)
    }
}

/// A terminal in a split: a session's own shell (by tab id) or one of its extra shells (by view id).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Pane {
    Session(usize),
    Term(EntityId),
}

/// Terminals on screen together (sessions or extra shells dropped on the terminal), split again and again like
/// Windows Terminal's panes: a leaf is one terminal, a split two parts side by side or stacked.
#[derive(Clone, PartialEq, Debug)]
pub(super) enum Panes {
    Leaf(Pane),
    Split { stacked: bool, ratio: f32, a: Box<Panes>, b: Box<Panes> },
}

/// What pane sizes are measured in (px at the current zoom): the cell, the line, the terminal's own padding (left
/// and top) and the bar between two panes.
#[derive(Clone, Copy)]
struct PaneGeo {
    cell: f32,
    line: f32,
    pad: f32,
    bar: f32,
}

impl Panes {
    pub(super) fn leaves(&self) -> Vec<Pane> {
        match self {
            Panes::Leaf(p) => vec![*p],
            Panes::Split { a, b, .. } => [a.leaves(), b.leaves()].concat(),
        }
    }

    /// `new` beside `at` on `zone`'s side (`at`'s room halved); false when `at` isn't here.
    fn insert(&mut self, at: Pane, new: Pane, zone: Zone) -> bool {
        match self {
            Panes::Leaf(p) if *p == at => {
                let (old, new) = (Box::new(Panes::Leaf(at)), Box::new(Panes::Leaf(new)));
                let (a, b) = if matches!(zone, Zone::Left | Zone::Top) { (new, old) } else { (old, new) };
                *self = Panes::Split { stacked: matches!(zone, Zone::Top | Zone::Bottom), ratio: 0.5, a, b };
                true
            }
            Panes::Leaf(_) => false,
            Panes::Split { a, b, .. } => a.insert(at, new, zone) || b.insert(at, new, zone),
        }
    }

    /// Without `p`: its sibling takes the room. None when nothing is left.
    fn remove(self, p: Pane) -> Option<Panes> {
        match self {
            Panes::Leaf(x) => (x != p).then_some(Panes::Leaf(x)),
            Panes::Split { stacked, ratio, a, b } => match (a.remove(p), b.remove(p)) {
                (Some(a), Some(b)) => Some(Panes::Split { stacked, ratio, a: Box::new(a), b: Box::new(b) }),
                (one, None) | (None, one) => one,
            },
        }
    }

    /// The split at `path` (false: first part, true: second, from the top).
    fn split_at(&mut self, path: &[bool]) -> Option<(&mut f32, bool)> {
        match (self, path.split_first()) {
            (Panes::Split { ratio, stacked, .. }, None) => Some((ratio, *stacked)),
            (Panes::Split { a, b, .. }, Some((second, rest))) => if *second { b } else { a }.split_at(rest),
            _ => None,
        }
    }

    /// Each pane's grid in an area of `w` × `h` px.
    fn sizes(&self, w: f32, h: f32, g: PaneGeo, size: Size, out: &mut Vec<(Pane, Size)>) {
        match self {
            Panes::Leaf(p) => out.push((
                *p,
                Size {
                    cols: (((w - g.pad) / g.cell.max(1.)).floor().max(2.)) as u16,
                    rows: (((h - g.pad) / g.line.max(1.)).floor().max(1.)) as u16,
                    ..size
                },
            )),
            Panes::Split { stacked, ratio, a, b } => {
                if *stacked {
                    let room = h - g.bar;
                    a.sizes(w, room * ratio, g, size, out);
                    b.sizes(w, room * (1. - ratio), g, size, out);
                } else {
                    let room = w - g.bar;
                    a.sizes(room * ratio, h, g, size, out);
                    b.sizes(room * (1. - ratio), h, g, size, out);
                }
            }
        }
    }
}

/// The bar between split panes, 4 px at 100 %: dragged to share the room differently.
pub(super) const SPLIT_BAR: f32 = 4.;

/// The bar of the split at this path being dragged.
#[derive(Clone)]
pub(super) struct SplitDrag(pub Vec<bool>);

/// An extra shell's tab in the session header being dragged (onto the terminal: into a split).
#[derive(Clone)]
pub(super) struct TermDrag(pub EntityId);

/// The card under the pointer while a session row is dragged.
struct RowGhost(SharedString);
impl Render for RowGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let t = theme::get();
        div()
            .px(z(space::MD))
            .py(z(space::XS))
            .rounded(z(radius::MD))
            .bg(t.bg.elevated)
            .border_1()
            .border_color(t.border.strong)
            .text_size(z(text_size::SM))
            .text_color(t.text.primary)
            .child(self.0.clone())
    }
}

/// The new tab order after moving group member `from` to position `to` (both positions in `slots`, the vector
/// indices the group holds, ascending). Only those slots change, so the group's first slot (and with it the order of
/// the groups) stays where it was.
fn reorder(n: usize, slots: &[usize], from: usize, to: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..n).collect();
    let mut members = slots.to_vec();
    let moved = members.remove(from);
    members.insert(to, moved);
    for (&slot, &m) in slots.iter().zip(&members) {
        order[slot] = m;
    }
    order
}

/// A dock's divider being dragged.
#[derive(Clone)]
struct DockDrag(Dock);

/// A dock's panel tab being dragged to the other dock.
#[derive(Clone)]
struct PanelDrag(Panel);

/// One dock's live state: open, the panel it shows, its width at 100 % (settings.json's value; follows the
/// pointer during a divider drag, written back on release).
#[derive(Clone, Copy)]
struct DockUi {
    open: bool,
    active: Panel,
    width: f32,
}

struct DragGhost;
/// The divider between the main card and the browser's.
#[derive(Clone)]
struct BrowserDrag;
impl Render for DragGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

pub struct Workspace {
    /// The window this workspace fills (for work that needs it after an await: a shell exiting).
    pub(crate) window: gpui::AnyWindowHandle,
    tabs: Vec<Tab>,
    active: usize,
    next_id: usize,
    metrics: Metrics,
    focus: FocusHandle,
    /// Left and right dock (`Dock::ix`). Widths at 100 % zoom (drawn ×zoom, so docks scale with everything else).
    docks: [DockUi; 2],
    /// A panel tab is being dragged: empty or collapsed docks show a drop strip.
    panel_drag: bool,
    /// Terminals on screen together (sessions or extra shells dropped on the terminal); never a lone leaf.
    panes: Option<Panes>,
    /// While a session row or a terminal tab is dragged over the terminal: the pane and side it would land on.
    pane_drop: Option<(Pane, Zone)>,
    dragging: bool,
    flush_resize: bool,
    applied: Size,
    pending: Option<Size>,
    _resize_task: Option<Task<()>>,
    last_dir: PathBuf,
    modal: Option<Modal>,
    _cycle: Option<Task<()>>,
    /// Left button went down on the title bar; the first move with it held starts a compositor move.
    title_pressed: bool,
    window_title: String,
    /// Claude Code hooks/statusLine receiver; None if the runtime dir/socket couldn't be set up.
    agents: Option<Hub>,
    _agent_task: Option<Task<()>>,
    /// Re-renders the limits countdown at the next minute boundary; only while limits are known and the window is
    /// visible.
    _minute: Option<Task<()>>,
    window_visible: bool,
    /// Runs without a window (`--headless`), for other machines only.
    headless: bool,
    /// The window has keyboard focus (desktop notifications skip what you're looking at).
    window_active: bool,
    notifier: Box<dyn notify::Notifier>,
    /// Files each tab's agent changed (sidebar summary, Changes filter, tree marks).
    tracker: Arc<crate::changes::Tracker>,
    /// Transcripts read for History (per file version, for the app's lifetime).
    history: Arc<crate::history::Cache>,
    _changes_task: Option<Task<()>>,
    /// Git writes per repo (lock, running/failed) and the commit boxes (drafts per repo).
    git_ops: HashMap<PathBuf, crate::git_ops::RepoOps>,
    commit_boxes: HashMap<PathBuf, Entity<crate::commit_box::CommitBox>>,
    /// The PR/MR strip per repo: looked up when its branch changes or after a push, never polled.
    prs: HashMap<PathBuf, PrSlot>,
    /// The one-time "install gh/glab" note was shown (saved).
    pr_hint_shown: bool,
    /// Hosts connected to before, the latest first.
    pub(crate) remote_hosts: Vec<String>,
    /// Names the user gave to some of them.
    remote_names: std::collections::BTreeMap<String, String>,
    /// Settings → Remote: whether other machines may attach (the attach endpoint reads it).
    remote_gate: Arc<crate::remote::Gate>,
    /// The machines let in here by pairing; None: not read yet (Settings → Remote reads them), or being read.
    pub(crate) paired: Option<Result<Vec<crate::pair::Machine>, String>>,
    paired_reading: bool,
    /// Whether each answers, as last looked when the Connect… dialog opened.
    pub(crate) host_status: HashMap<String, crate::remote::HostStatus>,
    /// Review comments on diff lines, all repos (saved); sent to the active session's Claude from a diff.
    comments: Vec<crate::review::Comment>,
    /// Background fetch (Settings → Git), only while `fetch_minutes` > 0.
    fetch_task: Option<Task<()>>,
    /// Refreshes the active repo's PR every 30 s while its checks run and the Changes panel shows (pr_poll_check).
    pr_poll: Option<Task<()>>,
    /// Preferences (settings.json), and what's wrong with the file (shown on the Settings page and the status bar).
    pub(crate) settings: Settings,
    pub(crate) settings_notes: Vec<String>,
    /// `<settings dir>/themes/*.json`, read at startup and with every settings.json reload.
    pub(crate) user_themes: Vec<crate::theme::User>,
    /// `themes/`'s files alone (`user_themes` adds the enabled plugins' themes).
    theme_files: Vec<crate::theme::User>,
    /// Installed plugins (`plugins/` next to settings.json), switched on or off by `settings.plugins_disabled`.
    pub(crate) plugins: Vec<crate::plugins::Plugin>,
    /// Plugins already told their hooks don't run (untrusted): once each.
    plugin_warned: HashSet<String>,
    /// The plugins' status bar items.
    plugin_bar: Vec<plugin_run::BarItem>,
    /// The last plugin install's outcome, for Settings → Plugins.
    pub(crate) plugin_status: Option<Result<String, String>>,
    /// The website's plugin catalog: None until Settings → Plugins first asks (then while it loads).
    pub(crate) plugin_catalog: Option<Result<Vec<crate::plugins::Entry>, String>>,
    catalog_loading: bool,
    /// The file isn't valid JSON: the next UI change keeps it as `.bad-<time>` before writing.
    settings_broken: bool,
    pub(crate) settings_path: PathBuf,
    /// The file's text as we last wrote or read it: a watcher ping with the same text is our own write.
    settings_text: Option<String>,
    settings_save_pending: bool,
    _settings_save: Option<Task<()>>,
    _settings_watch: Option<::notify::RecommendedWatcher>,
    _settings_task: Option<Task<()>>,
    /// The font size or UI zoom changed: metrics are rebuilt at the next render (needs the window).
    metrics_stale: bool,
    /// The UI zoom just changed: the status bar shows it until this timer ends.
    /// A short status-bar message ("Zoom 120%", "Not a file: …") and the timer that clears it.
    pub(crate) flash: Option<(String, Task<()>)>,
    _click_task: Option<Task<()>>,
    /// `dirigent <path>` requests from other processes.
    _cli_task: Option<Task<()>>,
    /// Answers other machines' Dirigents attached to this one (`crate::remote`).
    _attach_task: Option<Task<()>>,
    /// Connected to another machine's Dirigent (remote mode).
    remote: Option<remote_ui::Remote>,
    /// Connected hosts besides `remote`, the one the main area and the panels show; empty while that is None.
    parked: Vec<remote_ui::Remote>,
    /// Counts them, for `Remote::no`.
    hosts_made: u32,
    /// Remembered projects (picker, sidebar groups, per-project defaults).
    pub(crate) projects: crate::projects::Projects,
    /// `State::remote_projects`.
    remote_projects: std::collections::BTreeMap<String, crate::projects::Projects>,
    /// The state file had no project list yet: fill it from the restored tabs' groups (`hint_groups`).
    seed_projects: bool,
    /// An open dropdown (sidebar group header).
    menu: Option<Menu>,
    /// The Claude usage popover over the status bar's limits is open.
    usage_open: bool,
    /// A file `dirigent <file>` asked for in a new tab: shown once that tab's repo is resolved (tab id, file).
    pending_open: Option<(usize, PathBuf)>,
    _subscriptions: Vec<gpui::Subscription>,
    state_path: PathBuf,
    _save_task: Option<Task<()>>,
    save_pending: bool,
    window_state: Option<WindowState>,
    repos: Repos,
    _repos_task: Task<()>,
    /// Status Arc pointer per repo as of the last re-render: a refresh with an unchanged status re-renders nothing.
    repos_seen: HashMap<PathBuf, usize>,
    git_panel: Entity<GitPanel>,
    overlay: Option<Overlay>,
    /// The built-in browser, a card beside the main area: hidden, its page stays.
    browser: Option<Entity<crate::browser::BrowserView>>,
    /// The browser downloaded for it, if any.
    pub own_browser: crate::browser_own::State,
    browser_open: bool,
    /// Its part of the two cards' width.
    browser_share: f32,
    _overlay_task: Option<Task<()>>,
    /// Bumped per overlay read: a stale read sees it changed (a `git diff` is killed) and is dropped.
    overlay_gen: Arc<AtomicU64>,
    /// The overlay's repo refresh count when it was last read.
    overlay_seen: u64,
    /// Set (non-zero) to abort the in-flight syntax parse of the overlay; replaced per load.
    overlay_cancel: Arc<AtomicUsize>,
    /// Highlighted files by content hash (with their parse trees), shared by diff and preview loads.
    syntax_cache: Arc<syntax::Cache>,
    /// Structural diffs by both versions' content hashes.
    structural_cache: Arc<syntax::StructuralCache>,
    files_panel: Entity<FilesPanel>,
    search_panel: Entity<crate::search_panel::SearchPanel>,
    db_panel: Entity<crate::db_panel::DbPanel>,
    /// Where the Command Center box was last drawn (its dropdown hangs under it).
    cc_anchor: command_center::Anchor,
    show_ignored: bool,
    /// Directory listings shown by any spawned tab's tree.
    tree_cache: file_tree::Cache,
    /// Listing requests in flight: directory → request id (only the newest applies).
    tree_pending: HashMap<PathBuf, u64>,
    tree_req: u64,
    /// Repos being listed again as a whole (`relist_tree`); true: something changed meanwhile, once more.
    tree_relists: HashMap<PathBuf, bool>,
    /// Expand all, reading the tree off the UI thread (dropped: cancelled, by collapse all or another tab).
    _expand_all: Option<Task<()>>,
    /// The active tab's flattened rows for that root; None = rebuild on the next sync.
    tree_rows: Option<(PathBuf, Arc<Vec<Row>>)>,
    /// Status marks for (root, status Arc pointer).
    tree_marks: Option<((PathBuf, usize), Arc<Marks>)>,
    /// Watches the shown directories no repo watcher covers: outside any repo, and ignored ones.
    dir_watcher: Option<git::DirWatcher>,
    /// What it watches; true: with everything below.
    dir_watched: HashMap<PathBuf, bool>,
    /// Collapsed sidebar groups (repo roots; `""` = "Other"), persisted.
    collapsed: HashSet<PathBuf>,
    /// What `appearance.backdrop = auto` means here (`blur::decide`).
    auto_blur: bool,
    /// The window background last applied; render applies a changed setting (it needs the window).
    backdrop: gpui::WindowBackgroundAppearance,
    /// The last render drew a "working" spinner (set during render, read by the spin tick).
    spinner_drawn: std::cell::Cell<bool>,
    /// The active session row's bottom-left as last painted (the anchor of Shift+F10's menu); None when not drawn.
    active_row: std::rc::Rc<std::cell::Cell<Option<gpui::Point<gpui::Pixels>>>>,
    /// The plan last copied from a session header: its button says "Copied" until another plan comes.
    copied_plan: Option<Arc<str>>,
    /// A newer release than this build (the check every 3 hours, `update.rs`), and whether it is being downloaded.
    update: Option<(crate::update::Version, crate::update::Phase)>,
    _update_task: Option<Task<()>>,
    /// Every 30 s: terminals with history on disk give back alacritty's spare rows (`Session::compact`).
    _compact_task: Option<Task<()>>,
    _spin: Option<Task<()>>,
}

impl Workspace {
    pub fn new(
        saved: Saved,
        state_path: PathBuf,
        (settings_path, loaded): (PathBuf, settings::Loaded),
        auto_blur: bool,
        launch: crate::cli::Launch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        crate::theme::set_zoom(loaded.parsed.settings.ui_zoom as f32 / 100.);
        let backdrop = crate::blur::appearance(loaded.parsed.settings.backdrop, auto_blur);
        window.set_rem_size(gpui::px(16. * crate::theme::zoom())); // unscaled: this is the scaling
        let metrics = Metrics::new(window, loaded.parsed.settings.font_size, loaded.parsed.settings.line_height);
        let last_dir =
            saved.last_dir.clone().filter(|d| d.is_dir()).or_else(|| std::env::current_dir().ok()).unwrap_or_else(home);
        let (tracker, tracker_wake) = crate::changes::Tracker::new();
        let (repos, repo_pings) = Repos::new(tracker.clone());
        let repos_task = cx.spawn(async move |this, cx| {
            while repo_pings.recv().await.is_ok() {
                if this.update(cx, |w, cx| w.repos_changed(cx)).is_err() {
                    return;
                }
            }
        });
        let git_panel = {
            let ws = cx.entity().downgrade();
            cx.new(|_| GitPanel::new(ws))
        };
        let files_panel = {
            let ws = cx.entity().downgrade();
            cx.new(|cx| FilesPanel::new(ws, cx))
        };
        let search_panel = {
            let (ws, m) = (cx.entity().downgrade(), metrics.clone());
            cx.new(|cx| crate::search_panel::SearchPanel::new(ws, &m, cx))
        };
        let db_panel = {
            let ws = cx.entity().downgrade();
            cx.new(|cx| crate::db_panel::DbPanel::new(ws, cx))
        };
        let dir_watcher = git::DirWatcher::start(repos.reporter())
            .map_err(|e| eprintln!("dirigent: no directory watcher for file trees: {e}"))
            .ok();
        let (notifier, clicks) = notify::start(agent::runtime_dir().join("icon.svg"), cx);
        let mut this = Self {
            window: window.window_handle(),
            tabs: Vec::new(),
            active: 0,
            next_id: 1,
            focus: cx.focus_handle(),
            docks: {
                let l = loaded.parsed.settings.layout;
                [
                    DockUi { open: saved.sidebar.open, active: saved.sidebar.tab, width: l.left_width as f32 },
                    DockUi { open: saved.git_panel.open, active: saved.git_panel.tab, width: l.right_width as f32 },
                ]
            },
            panel_drag: false,
            panes: None,
            pane_drop: None,
            dragging: false,
            flush_resize: false,
            applied: Size { cols: 80, rows: 24, cell_width: 8, cell_height: 16 },
            pending: None,
            _resize_task: None,
            last_dir,
            modal: None,
            _cycle: None,
            title_pressed: false,
            window_title: String::new(),
            agents: None,
            _agent_task: None,
            _minute: None,
            window_visible: true,
            headless: false,
            window_active: window.is_window_active(),
            notifier,
            tracker,
            history: Default::default(),
            _changes_task: None,
            git_ops: HashMap::new(),
            commit_boxes: HashMap::new(),
            prs: HashMap::new(),
            pr_hint_shown: saved.pr_hint_shown,
            remote_hosts: saved.remote_hosts.clone(),
            remote_names: saved.remote_names.clone(),
            remote_projects: saved.remote_projects.clone(),
            remote_gate: crate::remote::Gate::new(loaded.parsed.settings.remote_accept),
            paired: None,
            paired_reading: false,
            host_status: HashMap::new(),
            comments: saved.comments.clone(),
            fetch_task: None,
            pr_poll: None,
            settings: loaded.parsed.settings,
            settings_notes: loaded.parsed.notes,
            theme_files: loaded.themes.iter().filter(|u| !u.id.contains('/')).cloned().collect(),
            user_themes: loaded.themes,
            plugins: loaded.plugins,
            plugin_warned: Default::default(),
            plugin_bar: Vec::new(),
            plugin_status: None,
            plugin_catalog: None,
            catalog_loading: false,
            settings_broken: loaded.parsed.broken,
            settings_path,
            settings_text: loaded.text,
            settings_save_pending: false,
            _settings_save: None,
            _settings_watch: None,
            _settings_task: None,
            metrics_stale: false,
            flash: None,
            _click_task: None,
            _cli_task: None,
            _attach_task: None,
            remote: None,
            parked: Vec::new(),
            hosts_made: 0,
            projects: {
                let mut p = crate::projects::Projects(saved.projects.clone().unwrap_or_default());
                p.fill_colors();
                p
            },
            seed_projects: saved.projects.is_none(),
            menu: None,
            usage_open: false,
            pending_open: None,
            _subscriptions: Vec::new(),
            state_path,
            _save_task: None,
            save_pending: false,
            window_state: window_state(window),
            metrics,
            repos,
            _repos_task: repos_task,
            repos_seen: HashMap::new(),
            git_panel,
            overlay: None,
            browser: None,
            own_browser: crate::browser_own::State {
                installed: crate::browser_own::installed(&crate::browser_own::base()).map(|(v, _)| v),
                ..Default::default()
            },
            browser_open: false,
            browser_share: 0.5,
            _overlay_task: None,
            overlay_gen: Arc::new(AtomicU64::new(0)),
            overlay_seen: 0,
            overlay_cancel: Default::default(),
            syntax_cache: Default::default(),
            structural_cache: Default::default(),
            files_panel,
            search_panel,
            db_panel,
            cc_anchor: Default::default(),
            show_ignored: saved.git_panel.show_ignored,
            tree_cache: Default::default(),
            tree_pending: HashMap::new(),
            tree_req: 0,
            tree_relists: HashMap::new(),
            _expand_all: None,
            tree_rows: None,
            tree_marks: None,
            dir_watcher,
            dir_watched: HashMap::new(),
            collapsed: saved.collapsed_groups.iter().cloned().collect(),
            auto_blur,
            backdrop,
            spinner_drawn: Default::default(),
            active_row: Default::default(),
            copied_plan: None,
            update: None,
            _update_task: None,
            _compact_task: None,
            _spin: None,
        };
        this._compact_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(30)).await;
                let Ok(()) = this.update(cx, |w, cx| {
                    for v in w.terminals() {
                        v.read(cx).session.compact();
                    }
                }) else {
                    return;
                };
            }
        }));
        this._update_task = Some(cx.spawn(async move |this, cx| {
            loop {
                let Ok(on) = this.update(cx, |w, _| w.settings.check_updates) else { return };
                if on {
                    let latest = cx.background_executor().spawn(async { crate::update::latest() }).await;
                    if let Some(v) = latest.filter(|v| *v > crate::update::current()) {
                        use crate::update::Phase;
                        let _ = this.update(cx, |w, cx| {
                            if w.update
                                .as_ref()
                                .is_none_or(|(had, p)| *had != v && matches!(p, Phase::Available | Phase::Failed(_)))
                            {
                                w.update = Some((v, Phase::Available));
                                cx.notify();
                            }
                        });
                    }
                }
                cx.background_executor().timer(Duration::from_secs(3 * 3600)).await;
            }
        }));
        this._changes_task = Some(cx.spawn(async move |this, cx| {
            while tracker_wake.recv().await.is_ok() {
                crate::perf::event("agent changes");
                if this.update(cx, |w, cx| w.changes_changed(cx)).is_err() {
                    return;
                }
            }
        }));
        match Hub::start(this.tracker.clone()) {
            Ok(hub) => {
                let rx = hub.changes.clone();
                this._agent_task = Some(cx.spawn(async move |this, cx| {
                    while rx.recv().await.is_ok() {
                        crate::perf::event("agent state change");
                        if this.update(cx, |w, cx| w.agents_changed(cx)).is_err() {
                            return;
                        }
                    }
                }));
                let dir = hub.dir.clone();
                this._subscriptions.push(cx.on_app_quit(move |_, _| {
                    let _ = std::fs::remove_dir_all(&dir);
                    async {}
                }));
                this.agents = Some(hub);
            }
            Err(e) => eprintln!("dirigent: Claude Code integration disabled: {e}"),
        }
        this._subscriptions.push(cx.observe_window_activation(window, |w, window, cx| {
            w.window_active = window.is_window_active();
            crate::perf::event_with(|| format!("window active: {}", w.window_active));
            // Looking at the session now: its notification is done.
            if let (true, Some(tab)) = (w.window_active, w.tabs.get(w.active)) {
                w.notifier.close(tab.id as u32, cx);
            }
        }));
        this._click_task = Some(cx.spawn_in(window, async move |this, cx| {
            while let Ok(click) = clicks.recv().await {
                if this.update_in(cx, |w, window, cx| w.open_from_notification(click, window, cx)).is_err() {
                    return;
                }
            }
        }));
        let crate::cli::Launch { req: launch_req, listener, sock, headless } = launch;
        this.headless = headless;
        let start_remote = match this.settings.remote_start.as_str() {
            _ if headless => None, // nobody to show it to
            "last" => saved.remote.clone(),
            "never" => None,
            host => Some(host.to_string()),
        };
        let more = if this.settings.remote_start == "last" && !headless { saved.remote_more } else { Vec::new() };
        if let Some(listener) = listener {
            let requests = crate::cli::serve(listener);
            this._cli_task = Some(cx.spawn_in(window, async move |this, cx| {
                while let Ok(inc) = requests.recv().await {
                    let req = inc.req.clone();
                    match this.update_in(cx, |w, window, cx| w.open_request(req, window, cx)) {
                        Ok(r) => inc.reply(r),
                        Err(_) => return,
                    }
                }
            }));
            // Only the instance holding the single-instance socket serves attaches (another one would be a test run).
            let gate = this.remote_gate.clone();
            let attach = hook::attach::bind(&sock).and_then(|l| {
                let file = l.path().map(Path::to_path_buf);
                Ok((crate::remote::serve(l, gate)?, file))
            });
            let attach_file = match attach {
                Ok((reqs, file)) => {
                    this._attach_task = Some(cx.spawn(async move |this, cx| {
                        while let Ok(req) = reqs.recv().await {
                            if this.update_in(cx, |w, window, cx| w.attach_request(req, window, cx)).is_err() {
                                return;
                            }
                        }
                    }));
                    file
                }
                Err(e) => {
                    eprintln!("dirigent: no attach endpoint (remote mode): {e}");
                    None
                }
            };
            this._subscriptions.push(cx.on_app_quit(move |_, _| {
                let _ = std::fs::remove_file(&sock);
                if let Some(f) = &attach_file {
                    let _ = std::fs::remove_file(f);
                }
                async {}
            }));
        }
        this._subscriptions.push(cx.observe_window_visibility(window, |w, visibility, _, cx| {
            w.window_visible = visibility == gpui::WindowVisibility::Visible;
            if !w.window_visible {
                w._minute = None; // no countdown ticks while nobody can see them
            }
            cx.notify();
        }));
        this._subscriptions.push(cx.observe_window_bounds(window, |w, window, cx| {
            // A minimized window reports no size: keep the last real one.
            let ws = window_state(window);
            if ws.is_some() && ws != w.window_state {
                w.window_state = ws;
                w.mark_dirty(cx);
            }
        }));
        this._subscriptions.push(cx.on_app_quit(|w, _| {
            // Final save, synchronous: the process is about to exit.
            w._save_task = None;
            w.save_pending = false;
            if let Err(e) = persist::save(&w.state_path, &w.snapshot()) {
                eprintln!("dirigent: saving state failed: {e}");
            }
            async {}
        }));
        // Closing the window with unsaved edits in the editor asks first.
        let ws = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            ws.update(cx, |w, cx| !w.unsaved(Leave::Quit, window, cx)).unwrap_or(true)
        });
        this.applied = this.grid_size(window);
        this.watch_settings(window, cx);
        this.restart_fetch_timer(cx);
        git::remote::set_host_rules(this.settings.hosts.clone());

        if let Ok(script) = std::env::var("DIRIGENT_RUN") {
            // Perf harness: one (eagerly spawned) session per line, the line typed into it; saved tabs are ignored.
            for line in script.split('\n') {
                let dir = this.last_dir.clone();
                let i = this.add_tab(None, dir, None, Vec::new(), Vec::new());
                let view = this.ensure_spawned(i, window, cx);
                if !line.is_empty() {
                    view.read(cx).session.write(format!("{line}\r").as_bytes());
                }
            }
            this.activate(0, window, cx);
        } else if saved.tabs.is_empty() {
            // `dirigent <dir>` on a fresh start: that session only, not also one in the last directory.
            if launch_req.dir.is_none() {
                let dir = this.last_dir.clone();
                this.add_tab(None, dir, None, Vec::new(), Vec::new());
                this.activate(0, window, cx);
            }
            let _ = this.open_request(launch_req, window, cx);
        } else {
            // Restore: rows for every tab, a shell only for the active one (the rest spawn on first view).
            for t in saved.tabs {
                let custom = match t.custom {
                    Some(c) => c.then_some(t.name),
                    None => (!is_default_name(&t.name)).then_some(t.name), // a file from before automatic names
                };
                let i = this.add_tab(custom, t.cwd, t.claude_session, t.claude_args, t.expanded);
                this.tabs[i].auto = t.auto;
                this.tabs[i].pending_terms = t.terms;
                if let Some(d) = &t.wsl {
                    this.tabs[i]._wsl_server = Some(git::wsl::Hold::new(d));
                    this.tabs[i].wsl = t.wsl;
                    this.tabs[i].dir_missing = false;
                }
                if let Some(c) = t.changes {
                    this.tracker.restore(this.tabs[i].id as u32, c);
                }
            }
            let active = saved.active.min(this.tabs.len() - 1);
            this.activate(active, window, cx);
            this.check_resumable(cx);
            this.hint_groups(cx);
            let _ = this.open_request(launch_req, window, cx);
        }

        if let Ok(spec) = std::env::var("DIRIGENT_PERF_HOST_CHECK") {
            cx.spawn_in(window, async move |this, cx| perf_editor::host_check(this, cx, &spec).await).detach();
        }
        // Connected when it was closed: again, or as Settings → Remote says (`--connect` already did).
        if this.remote.is_none()
            && let Some(dest) = start_remote
        {
            this.connect_remote(dest, window, cx);
            for dest in more {
                this.connect_parked(dest, window, cx);
            }
        }

        if let Ok(path) = std::env::var("DIRIGENT_PERF_DIFF") {
            // Perf harness: open that file's diff in the active tab's repo, then jump 40 rows every 50 ms
            // (DIRIGENT_PERF_STEPS times, default 100).
            cx.spawn_in(window, async move |this, cx| {
                let bg = cx.background_executor().clone();
                let timer = |ms| bg.timer(Duration::from_millis(ms));
                for _ in 0..100 {
                    timer(100).await;
                    let opened = this.update_in(cx, |w, window, cx| {
                        let TabRepo::Repo(root) = w.tabs.get(w.active)?.repo.clone() else { return None };
                        let file = w.repos.status(&root)?.files.iter().find(|f| f.path == path)?.clone();
                        w.toggle_diff(root, file, window, cx);
                        Some(())
                    });
                    if matches!(opened, Ok(Some(()))) {
                        break;
                    }
                }
                let started = Instant::now();
                loop {
                    timer(20).await;
                    let rows = this
                        .update(cx, |w, cx| match &w.overlay {
                            Some(Overlay::Diff(d)) => d.read(cx).loaded_rows(),
                            _ => 0,
                        })
                        .unwrap_or(0);
                    if rows > 0 || started.elapsed() > Duration::from_secs(10) {
                        eprintln!(
                            "[perf] diff open → rows ready {:.0} ms ({} rows)",
                            started.elapsed().as_secs_f64() * 1e3,
                            rows
                        );
                        break;
                    }
                }
                if !syntax_off() {
                    while started.elapsed() < Duration::from_secs(5) {
                        let colored = this
                            .update(cx, |w, cx| matches!(&w.overlay, Some(Overlay::Diff(d)) if d.read(cx).colored()))
                            .unwrap_or(false);
                        if colored {
                            eprintln!("[perf] diff colored {:.0} ms", started.elapsed().as_secs_f64() * 1e3);
                            break;
                        }
                        timer(5).await;
                    }
                    while started.elapsed() < Duration::from_secs(5) {
                        let done = this
                            .update(
                                cx,
                                |w, cx| matches!(&w.overlay, Some(Overlay::Diff(d)) if d.read(cx).structure_settled()),
                            )
                            .unwrap_or(false);
                        if done {
                            eprintln!("[perf] diff structural settled {:.0} ms", started.elapsed().as_secs_f64() * 1e3);
                            break;
                        }
                        timer(5).await;
                    }
                }
                eprintln!("[perf] diff scroll start");
                let steps = std::env::var("DIRIGENT_PERF_STEPS").ok().and_then(|n| n.parse().ok()).unwrap_or(100);
                for step in 1..=steps {
                    timer(50).await;
                    let _ = this.update(cx, |w, cx| {
                        if let Some(Overlay::Diff(d)) = &w.overlay {
                            d.update(cx, |d, cx| d.scroll_to(step * 40, cx));
                        }
                    });
                }
                eprintln!("[perf] diff scroll end");
            })
            .detach();
        }

        if let Some(ms) = std::env::var("DIRIGENT_PERF_MODAL").ok().and_then(|v| v.parse().ok()) {
            // Screenshot harness: open the new-session modal after `ms` milliseconds.
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(ms)).await;
                let _ = this.update_in(cx, |w, window, cx| w.open_new_session(window, cx));
            })
            .detach();
        }

        if let Ok(spec) = std::env::var("DIRIGENT_PERF_SETUP") {
            // Screenshot harness: `<ms>|<project>|<first prompt, \n = new line>` opens the New session dialog in
            // worktree mode with that prompt (naming runs as when typed); the prefix list opens 6 s later.
            let mut parts = spec.splitn(3, '|');
            let ms = parts.next().and_then(|v| v.parse().ok()).unwrap_or(500);
            let project = PathBuf::from(parts.next().unwrap_or("."));
            let prompt = parts.next().unwrap_or("").replace("\\n", "\n");
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(ms)).await;
                let _ = this.update_in(cx, |w, window, cx| w.perf_setup(project, &prompt, window, cx));
                cx.background_executor().timer(Duration::from_secs(6)).await;
                let _ = this.update(cx, |w, cx| {
                    if let Some(Modal::Setup(s)) = &mut w.modal {
                        s.prefix_open = true;
                        cx.notify();
                    }
                });
            })
            .detach();
        }

        if let Some(ms) = std::env::var("DIRIGENT_PERF_REORDER").ok().and_then(|v| v.parse().ok()) {
            // Test harness: after 1 s the active group's last session moves to its top (as a drop would), then the
            // window closes `ms` later (before the save throttle fires when short).
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let _ = this.update_in(cx, |w, _, cx| {
                    let Some((group, slots)) = w.groups().into_iter().find(|(_, m)| m.contains(&w.active)) else {
                        return;
                    };
                    let (Some(&first), Some(&last)) = (slots.first(), slots.last()) else { return };
                    let drag = SessionDrag { id: w.tabs[last].id, group, pos: last, name: SharedString::default() };
                    w.drop_session(&drag, first, cx);
                });
                cx.background_executor().timer(Duration::from_millis(ms)).await;
                let _ = this.update_in(cx, |_, window, _| window.remove_window());
            })
            .detach();
        }

        if let Ok(spec) = std::env::var("DIRIGENT_PERF_CC") {
            // Screenshot / perf harness: `<ms>:<input>` opens the Command Center with that input typed; a trailing
            // `!` then presses Enter.
            let (ms, input) = spec.split_once(':').unwrap_or((&spec, ""));
            let (ms, input) = (ms.parse().unwrap_or(1000), input.to_string());
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(ms)).await;
                let enter = input.ends_with('!');
                let _ = this.update_in(cx, |w, window, cx| {
                    crate::perf::event("cc open");
                    w.open_cc(input.trim_end_matches('!'), window, cx);
                });
                if enter {
                    cx.background_executor().timer(Duration::from_millis(300)).await;
                    let _ = this.update_in(cx, |w, window, cx| w.cc_enter(window, cx));
                }
            })
            .detach();
        }

        // The plugins' status bar items: due ones run (most ticks do nothing).
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                if this.update(cx, |w, cx| w.plugin_bar_tick(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();

        if let Ok(spec) = std::env::var("DIRIGENT_PERF_EVENT") {
            // Screenshot / test harness: `<ms>:<event>` fires a plugin hook event in the active session.
            let (ms, on) = spec.split_once(':').unwrap_or(("1000", &spec));
            let ms = ms.parse().unwrap_or(1000);
            let on = crate::plugins::EVENTS.into_iter().find(|e| *e == on);
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(ms)).await;
                let _ = this.update(cx, |w, cx| {
                    if let Some(on) = on {
                        w.plugin_event(w.active, on, Some("harness".into()), cx);
                    }
                });
            })
            .detach();
        }

        if let Ok(spec) = std::env::var("DIRIGENT_PERF_USAGE") {
            // Screenshot harness: `<ms>:<file>` applies a statusLine input (JSON file) to the active session, as the
            // hook would, and opens the usage popover.
            let (ms, file) = spec.split_once(':').unwrap_or(("1000", &spec));
            let (ms, file) = (ms.parse().unwrap_or(1000), file.to_string());
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(ms)).await;
                let _ = this.update(cx, |w, cx| {
                    let kind = std::fs::read_to_string(&file).ok().and_then(|j| hook::parse("status", &j));
                    if let (Some(kind), Some(h), Some(t)) = (kind, &w.agents, w.tabs.get(w.active)) {
                        h.board.lock().unwrap().apply(hook::Msg { tab: t.id as u32, kind, seq: None });
                    }
                    w.usage_open = true;
                    cx.notify();
                });
            })
            .detach();
        }

        if let Ok(spec) = std::env::var("DIRIGENT_PERF_FIND") {
            // Perf / screenshot harness: `<ms>:<query>` opens the active session's find bar with that query, a
            // `re:` prefix with the regex toggle on (`find start` / `find done N matches X ms` with DIRIGENT_PERF=2).
            let (ms, query) = spec.split_once(':').unwrap_or((&spec, ""));
            let (ms, query) = (ms.parse().unwrap_or(1000), query.to_string());
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(ms)).await;
                let _ = this.update_in(cx, |w, window, cx| {
                    let (regex, query) = match query.strip_prefix("re:") {
                        Some(q) => (true, q.to_string()),
                        None => (false, query),
                    };
                    w.find_in_terminal(Some(query), window, cx);
                    if let (true, Some(view)) = (regex, w.tabs.get(w.active).and_then(|t| t.view.clone())) {
                        view.update(cx, |v, cx| v.toggle_find('r', cx));
                    }
                });
            })
            .detach();
        }

        if let Ok(spec) = std::env::var("DIRIGENT_PERF_SEARCH") {
            // Screenshot harness: `<ms>:<query>` shows the Search panel with that query after `ms` milliseconds.
            let (ms, query) = spec.split_once(':').unwrap_or((&spec, ""));
            let (ms, query) = (ms.parse().unwrap_or(1000), query.to_string());
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(ms)).await;
                let _ = this.update_in(cx, |w, _, cx| {
                    w.set_panel_tab(Panel::Search, cx);
                    w.search_panel.update(cx, |p, cx| p.set_text(&query, cx));
                });
            })
            .detach();
        }

        if let Ok(spec) = std::env::var("DIRIGENT_PERF_SPLIT") {
            // Screenshot harness: `<ms>:<side>[,<side>…]` (side: left, right, top or bottom) drops the next session
            // onto the active one's side, the one after onto that new pane's side, and so on.
            let (ms, sides) = spec.split_once(':').unwrap_or((&spec, "right"));
            let ms = ms.parse().unwrap_or(1000);
            let zones: Vec<Zone> = sides
                .split(',')
                .map(|s| match s {
                    "left" => Zone::Left,
                    "top" => Zone::Top,
                    "bottom" => Zone::Bottom,
                    _ => Zone::Right,
                })
                .collect();
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(ms)).await;
                let _ = this.update_in(cx, |w, window, cx| {
                    let n = w.tabs.len().max(1);
                    for (k, zone) in zones.into_iter().enumerate() {
                        let id = |o: usize| w.tabs.get((w.active + o) % n).map(|t| t.id);
                        if let (Some(at), Some(new)) = (id(k), id(k + 1)) {
                            w.drop_pane(Pane::Session(new), Pane::Session(at), zone, window, cx);
                        }
                    }
                });
            })
            .detach();
        }

        if let Ok(spec) = std::env::var("DIRIGENT_PERF_HISTORY") {
            // Screenshot harness: `<ms>[:enter|:picker][,…]` (ms since start) opens History of the active session's
            // project, presses Enter in it (or in the picker), or opens the picker for History.
            for step in spec.split(',') {
                let (ms, what) = step.split_once(':').unwrap_or((step, ""));
                let Ok(ms) = ms.parse() else { continue };
                let what = what.to_string();
                cx.spawn_in(window, async move |this, cx| {
                    cx.background_executor().timer(Duration::from_millis(ms)).await;
                    let _ = this.update_in(cx, |w, window, cx| match what.as_str() {
                        "enter" if matches!(w.modal, Some(Modal::Picker(_))) => {
                            w.picker_open(None, false, false, window, cx)
                        }
                        "enter" => w.history_open(None, window, cx),
                        "picker" => w.open_picker(true, window, cx),
                        _ => w.history_of_active(window, cx),
                    });
                })
                .detach();
            }
        }

        if let Some(ms) = std::env::var("DIRIGENT_PERF_MENU").ok().and_then(|v| v.parse().ok()) {
            // Screenshot harness: the active session's context menu (as Shift+F10) after `ms` milliseconds.
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(ms)).await;
                let _ = this.update_in(cx, |w, window, cx| w.open_session_menu(w.active, None, window, cx));
            })
            .detach();
        }

        if let Ok(spec) = std::env::var("DIRIGENT_PERF_GIT") {
            // Screenshot harness: `<ms>:<branches|more|commit|view|switch:<branch>>` opens the branch switcher, a Changes
            // panel menu, or the switch (confirm when dirty)
            // after `ms` milliseconds.
            let (ms, what) = spec.split_once(':').unwrap_or(("1000", &spec));
            let (ms, what) = (ms.parse().unwrap_or(1000), what.to_string());
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(ms)).await;
                let _ = this.update_in(cx, |w, window, cx| {
                    let Some(root) = w.active_root() else { return };
                    let at = gpui::point(window.viewport_size().width - z(280.), z(110.));
                    match what.as_str() {
                        "branches" => w.open_branches(window, cx),
                        "more" => w.open_git_menu(root, GitMenu::More, at, None, cx),
                        "commit" => w.open_git_menu(
                            root,
                            GitMenu::Commit,
                            gpui::point(at.x, window.viewport_size().height - z(140.)),
                            None,
                            cx,
                        ),
                        s if s.starts_with("switch:") => {
                            let b = s["switch:".len()..].to_string();
                            w.switch_branch(root, crate::git_ops::Job::Switch(b.clone()), b, window, cx)
                        }
                        "view" => w.open_git_menu(
                            root,
                            GitMenu::DiffView,
                            gpui::point(window.viewport_size().width - z(620.), z(90.)),
                            None,
                            cx,
                        ),
                        _ => {}
                    }
                });
            })
            .detach();
        }

        if let Ok(spec) = std::env::var("DIRIGENT_PERF_LAYOUT") {
            // Perf/screenshot harness: `<ms>:<panel>:<dock>[,<panel>:<dock>…]` moves panels (as a tab drop), the
            // first after `ms` milliseconds, then one per second.
            let (ms, moves) = spec.split_once(':').unwrap_or(("500", &spec));
            let ms = ms.parse().unwrap_or(500);
            fn word<T: serde::de::DeserializeOwned>(w: &str) -> Option<T> {
                serde_json::from_value(serde_json::Value::String(w.trim().to_string())).ok()
            }
            let moves: Vec<(Panel, Dock)> = moves
                .split(',')
                .filter_map(|m| m.split_once(':').and_then(|(p, d)| Some((word(p)?, word(d)?))))
                .collect();
            cx.spawn_in(window, async move |this, cx| {
                let mut wait = ms;
                for (p, d) in moves {
                    cx.background_executor().timer(Duration::from_millis(wait)).await;
                    wait = 1000;
                    eprintln!("[perf] layout move {p:?} → {d:?}");
                    if this.update(cx, |w, cx| w.move_panel(p, d, cx)).is_err() {
                        return;
                    }
                }
            })
            .detach();
        }

        if let Ok(spec) = std::env::var("DIRIGENT_PERF_SETTINGS") {
            // Screenshot harness: `<ms>[:<category or search>]` opens Settings there after `ms` milliseconds.
            let (ms, what) = spec.split_once(':').unwrap_or((&spec, ""));
            let (ms, what) = (ms.parse().unwrap_or(500), what.to_string());
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(ms)).await;
                let _ = this.update_in(cx, |w, window, cx| {
                    w.open_settings(window, cx);
                    if let Some(Overlay::Settings(v)) = &w.overlay {
                        v.update(cx, |v, cx| v.harness(&what, cx));
                    }
                });
            })
            .detach();
        }

        if let Ok(path) = std::env::var("DIRIGENT_PERF_OPEN") {
            // Perf/screenshot harness: open that file's preview (or, for `history`, the session history) once the
            // active tab's repo is resolved.
            cx.spawn_in(window, async move |this, cx| {
                for _ in 0..100 {
                    cx.background_executor().timer(Duration::from_millis(50)).await;
                    let done = this.update_in(cx, |w, window, cx| {
                        let ready = w.tabs.get(w.active).and_then(Self::tree_root).is_some();
                        if ready && path == "history" {
                            w.history_of_active(window, cx);
                        } else if ready {
                            w.open_file(PathBuf::from(&path), false, window, cx);
                        }
                        ready
                    });
                    if !matches!(done, Ok(false)) {
                        break;
                    }
                }
                if let Some(steps) = std::env::var("DIRIGENT_PERF_STEPS").ok().and_then(|n| n.parse::<usize>().ok()) {
                    // Scroll harness: wait for the rows and the colors, then jump 40 rows every 50 ms.
                    let started = Instant::now();
                    let (mut rows_at, mut colored_at) = (None, None);
                    while started.elapsed() < Duration::from_secs(5) && colored_at.is_none() {
                        cx.background_executor().timer(Duration::from_millis(5)).await;
                        let (rows, colored) = this
                            .update(cx, |w, cx| match &w.overlay {
                                Some(Overlay::File(f)) => (f.read(cx).loaded_rows(), f.read(cx).colored()),
                                _ => (0, false),
                            })
                            .unwrap_or((0, false));
                        if rows > 0 && rows_at.is_none() {
                            rows_at = Some(started.elapsed());
                        }
                        if colored {
                            colored_at = Some(started.elapsed());
                        }
                    }
                    let ms = |d: Option<Duration>| d.map_or("-".into(), |d| format!("{:.0} ms", d.as_secs_f64() * 1e3));
                    eprintln!("[perf] preview rows ready {}, colored {}", ms(rows_at), ms(colored_at));
                    eprintln!("[perf] preview scroll start");
                    for step in 1..=steps {
                        cx.background_executor().timer(Duration::from_millis(50)).await;
                        let _ = this.update(cx, |w, cx| {
                            if let Some(Overlay::File(f)) = &w.overlay {
                                f.update(cx, |f, cx| f.scroll_to(step * 40, cx));
                            }
                        });
                    }
                    eprintln!("[perf] preview scroll end");
                }
                if std::env::var_os("DIRIGENT_PERF_OPEN_END").is_some() {
                    for _ in 0..100 {
                        cx.background_executor().timer(Duration::from_millis(50)).await;
                        let done = this.update(cx, |w, cx| match &w.overlay {
                            Some(Overlay::File(f)) => f.update(cx, |f, cx| f.scroll_to_end(cx)),
                            _ => false,
                        });
                        if !matches!(done, Ok(false)) {
                            break;
                        }
                    }
                }
                perf_editor::run(this.clone(), cx).await;
                eprintln!("[perf] opened");
            })
            .detach();
        }

        if let Ok(dir) = std::env::var("DIRIGENT_PERF_TREE") {
            // Perf harness: show Files, expand that directory (and its parents) in the active tab, then jump 40 rows
            // every 50 ms (DIRIGENT_PERF_STEPS times, default 100).
            let dir = PathBuf::from(dir);
            cx.spawn_in(window, async move |this, cx| {
                let bg = cx.background_executor().clone();
                let timer = |ms| bg.timer(Duration::from_millis(ms));
                let mut started = None;
                for _ in 0..200 {
                    timer(20).await;
                    let state = this.update_in(cx, |w, window, cx| {
                        let root = w.tabs.get(w.active).and_then(Self::tree_root)?;
                        if !w.tree_cache.contains_key(&root) {
                            return None;
                        }
                        if started.is_none() {
                            w.show_panel(Panel::Files, cx);
                            let dirs: Vec<PathBuf> = dir
                                .ancestors()
                                .take_while(|a| a.starts_with(&root) && *a != root)
                                .map(Path::to_path_buf)
                                .collect();
                            started = Some(Instant::now());
                            for d in dirs.into_iter().rev() {
                                w.tree_action(file_tree::Action::Expand(d), window, cx);
                            }
                        }
                        let rows = w.tree_rows.as_ref().map_or(0, |(_, r)| r.len());
                        w.tree_cache.contains_key(&dir).then_some(rows)
                    });
                    if let Ok(Some(rows)) = state
                        && let Some(t) = started
                    {
                        eprintln!(
                            "[perf] tree expand → rows ready {:.1} ms ({rows} rows)",
                            t.elapsed().as_secs_f64() * 1e3
                        );
                        break;
                    }
                }
                let steps = std::env::var("DIRIGENT_PERF_STEPS").ok().and_then(|n| n.parse().ok()).unwrap_or(100);
                eprintln!("[perf] tree scroll start");
                for step in 1..=steps {
                    timer(50).await;
                    let _ = this.update(cx, |w, cx| w.files_panel.update(cx, |p, cx| p.scroll_to(step * 40, cx)));
                }
                eprintln!("[perf] tree scroll end");
            })
            .detach();
        }

        if let Some(n) = std::env::var("DIRIGENT_PERF_CYCLE").ok().and_then(|n| n.parse::<usize>().ok()) {
            this._cycle = Some(cx.spawn_in(window, async move |this, cx| {
                for _ in 0..n {
                    cx.background_executor().timer(Duration::from_millis(300)).await;
                    if this.update_in(cx, |w, window, cx| w.cycle(1, window, cx)).is_err() {
                        return;
                    }
                }
            }));
        }
        this
    }

    /// The width between the docks: the main card and the browser's.
    fn cards_width(&self, window: &Window) -> gpui::Pixels {
        let docks = z(self.dock_taken(Dock::Left)) + z(self.dock_taken(Dock::Right));
        window.viewport_size().width - docks - Chrome::of(window).horizontal()
    }

    /// Of it the browser's, with its divider.
    fn browser_taken(&self, window: &Window) -> gpui::Pixels {
        if !self.browser_open {
            return z(0.);
        }
        let all = self.cards_width(window).max(z(0.));
        let min = z(320.).min(all / 2.);
        (all * self.browser_share).clamp(min, all - min).round()
    }

    /// Terminal grid size for the current window and sidebar width.
    fn grid_size(&self, window: &Window) -> Size {
        let vp = window.viewport_size();
        let side = z(self.dock_taken(Dock::Left));
        let right = z(self.dock_taken(Dock::Right));
        let m = &self.metrics;
        let chrome = Chrome::of(window);
        // The main card: a 1 px border all round, a gap below it and its bottom padding (see `view.rs`).
        let (card_w, card_h) = if crate::theme::modern() { (2., 2. + space::XS + radius::LG) } else { (0., 0.) };
        let w = vp.width - side - right - z(PADDING + card_w) - chrome.horizontal() - self.browser_taken(window);
        // Session header above the terminal and the status bar below everything.
        let bars = z(crate::theme::height::session_header() + card_h + crate::theme::height::STATUS_BAR);
        // Server-side decorations: the Command Center's slim bar sits above the main area.
        let bars = if chrome.csd { bars } else { bars + z(crate::theme::height::TITLE_BAR) };
        let h = vp.height - z(PADDING) - chrome.vertical() - bars;
        Size {
            cols: (w / m.cell_width).floor().max(2.) as u16,
            rows: (h / m.line_height).floor().max(1.) as u16,
            cell_width: f32::from(m.cell_width) as u16,
            cell_height: f32::from(m.line_height) as u16,
        }
    }

    /// Resizes every session (visible or not), so switching never triggers a resize + TUI redraw.
    fn apply_size(&mut self, size: Size, cx: &mut Context<Self>) {
        self.applied = size;
        self.pending = None;
        self._resize_task = None;
        let mut n = 0;
        // Split panes get their share; every other terminal the whole area.
        let mut panes: Vec<(EntityId, Size)> = Vec::new();
        if let Some(tree) = &self.panes {
            let g = PaneGeo {
                cell: f32::from(self.metrics.cell_width),
                line: f32::from(self.metrics.line_height),
                pad: f32::from(z(PADDING)),
                bar: f32::from(z(SPLIT_BAR)),
            };
            let mut out = Vec::new();
            tree.sizes(size.cols as f32 * g.cell + g.pad, size.rows as f32 * g.line + g.pad, g, size, &mut out);
            panes.extend(out.into_iter().filter_map(|(p, sz)| Some((self.pane_view(p)?.entity_id(), sz))));
        }
        for view in self.terminals() {
            let s = panes.iter().find(|(id, _)| *id == view.entity_id()).map_or(size, |p| p.1);
            n += view.update(cx, |v, _| v.resize_to(s)) as u64;
        }
        crate::perf::pty_resizes(n);
        self.sync_diff_mode(cx);
        if let Some(view) = self.tabs.get(self.active).and_then(|t| t.view.as_ref()) {
            view.update(cx, |_, cx| cx.notify());
        }
    }

    /// Live layout, deferred PTY resize: immediately after a divider drag ends, 100 ms after the last
    /// window size change otherwise, never during a drag.
    fn schedule_resize(&mut self, window: &Window, cx: &mut Context<Self>) {
        let size = self.grid_size(window);
        if self.dragging || (size == self.applied && self.pending.is_none()) {
            return;
        }
        if self.flush_resize || size == self.applied {
            self.flush_resize = false;
            self.apply_size(size, cx);
        } else if self.pending != Some(size) {
            self.pending = Some(size);
            self._resize_task = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(RESIZE_DEBOUNCE).await;
                let _ = this.update(cx, |w, cx| w.apply_size(size, cx));
            }));
        }
    }

    /// Adds a tab row without starting its shell; returns its index.
    fn add_tab(
        &mut self,
        name: Option<String>,
        cwd: PathBuf,
        claude_session: Option<String>,
        claude_args: Vec<String>,
        expanded: Vec<PathBuf>,
    ) -> usize {
        let id = self.next_id;
        self.next_id += 1;
        // Inside WSL: never probed here (a stopped distro takes seconds to start; the UI must not wait).
        let wsl = git::wsl::of(&cwd).map(|(d, _)| d);
        let dir_missing = wsl.is_none() && !cwd.is_dir();
        self.tabs.push(Tab {
            id,
            custom: name,
            auto: None,
            cwd,
            dir_missing,
            view: None,
            files: Vec::new(),
            terms: Vec::new(),
            pending_terms: 0,
            claude_session,
            claude_args,
            repo: TabRepo::Unknown,
            repo_gen: 0,
            interrupt_gen: 0,
            hook_cwd: None,
            tree: file_tree::TreeState { expanded: expanded.into_iter().collect(), selected: None },
            group_hint: None,
            notified_seq: 0,
            exits_seen: 0,
            agent_only: None,
            remember: false,
            syntax: Default::default(),
            main_root: None,
            _wsl_server: wsl.as_deref().map(git::wsl::Hold::new),
            wsl,
            touch: Default::default(),
        });
        self.tabs.len() - 1
    }

    /// Starts the tab's shell if it hasn't been yet; a tab with a saved Claude session gets the resume banner.
    fn ensure_spawned(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) -> Entity<TerminalView> {
        if let Some(view) = &self.tabs[i].view {
            return view.clone();
        }
        let tab = &self.tabs[i];
        let (id, dir) = (tab.id, if tab.dir_missing { home() } else { tab.cwd.clone() });
        // After the spawn: the resume command is typed in the shell that started (`Tab.syntax`).
        let view = self.new_view(id, &dir, window, cx);
        if let Some(cmd) = resume_banner(&self.tabs[i]) {
            view.update(cx, |v, cx| v.set_banner(Some(Banner::Resume(cmd)), cx));
        }
        self.tabs[i].view = Some(view.clone());
        for _ in 0..std::mem::take(&mut self.tabs[i].pending_terms) {
            if let Some(term) = self.spawn_term(i, cx) {
                self.tabs[i].terms.push(term);
            }
        }
        self.resolve_repo(i, cx);
        view
    }

    fn new_view(&mut self, id: usize, dir: &Path, _: &mut Window, cx: &mut Context<Self>) -> Entity<TerminalView> {
        #[cfg(windows)]
        if let Some(session) = self.spawn_wsl(id, dir) {
            session.set_options(self.settings.scrollback, self.settings.cursor_style(), self.history_dir().as_deref());
            let (metrics, ws) = (self.metrics.clone(), cx.entity().downgrade());
            return cx.new(|cx| {
                let mut v = TerminalView::new(session, metrics, ws, cx);
                v.unix = true;
                v
            });
        }
        let env = match &self.agents {
            Some(hub) => hub.session_env(id as u32).unwrap_or_else(|e| {
                eprintln!("dirigent: no Claude Code hooks for session {id}: {e}");
                Vec::new()
            }),
            None => Vec::new(),
        };
        #[cfg(unix)]
        let session = Session::spawn(dir, self.applied, &env).expect("spawn shell");
        #[cfg(windows)]
        let session = {
            let spawn = |shell| {
                let mut cmd = crate::shell::command(shell);
                for (k, v) in &env {
                    cmd.env(k, v);
                }
                Session::spawn_command(cmd, dir, self.applied)
            };
            let shell = self.settings.shell;
            let (session, started) = match spawn(shell) {
                Ok(s) => (s, shell),
                Err(e) => {
                    eprintln!("dirigent: couldn't start {shell:?} ({e}), using Windows PowerShell");
                    (
                        spawn(crate::settings::Shell::Powershell).expect("spawn shell"),
                        crate::settings::Shell::Powershell,
                    )
                }
            };
            if let Some(t) = self.tabs.iter_mut().find(|t| t.id == id) {
                t.syntax = crate::shell::syntax(started);
            }
            session
        };
        session.set_options(self.settings.scrollback, self.settings.cursor_style(), self.history_dir().as_deref());
        let (metrics, ws) = (self.metrics.clone(), cx.entity().downgrade());
        cx.new(|cx| TerminalView::new(session, metrics, ws, cx))
    }

    /// A WSL tab's shell: `wsl.exe -d <distro> --cd <dir> -e sh <start script>` (`agent::WSL_START`), started in
    /// the runtime dir (a UNC cwd isn't one Windows starts processes in). None: not a WSL tab, or wsl.exe failed
    /// (then the tab gets the Windows shell).
    #[cfg(windows)]
    fn spawn_wsl(&mut self, id: usize, dir: &Path) -> Option<Session> {
        let t = self.tabs.iter_mut().find(|t| t.id == id)?;
        let distro = t.wsl.clone()?;
        let linux = git::wsl::to_linux(&dir.to_string_lossy()).unwrap_or_else(|| "~".into());
        let mut cmd = session::CommandBuilder::new("wsl.exe");
        cmd.args(["-d", &distro, "--cd", &linux]);
        cmd.env_remove("WSL_UTF8");
        match self.agents.as_ref().map(|hub| (hub.wsl_env(id as u32, &distro), hub.wsl_start())) {
            Some((Ok(env), Some(start))) => {
                cmd.args(["-e", "sh", &start]);
                for (k, v) in &env {
                    cmd.env(k, v);
                }
            }
            Some((Err(e), _)) => eprintln!("dirigent: no Claude Code hooks for WSL session {id}: {e}"),
            _ => eprintln!("dirigent: WSL session {id} starts without Dirigent's shell integration"),
        }
        t.syntax = crate::projects::Syntax::Posix;
        let touch = t.touch.clone();
        let opts = session::Opts {
            any_host: true,
            on_prompt: Some(Box::new(move || {
                if let Some(t) = touch.lock().unwrap().as_ref() {
                    t.touch(Vec::new());
                }
            })),
        };
        Session::spawn_command_with(cmd, &agent::runtime_dir(), self.applied, opts)
            .map_err(|e| eprintln!("dirigent: couldn't start WSL ({distro}): {e}"))
            .ok()
    }

    fn activate(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        if idx >= self.tabs.len() || self.unsaved(Leave::Activate(self.tabs[idx].id), window, cx) {
            return;
        }
        crate::perf::switch_started();
        if let Some(r) = &mut self.remote {
            r.shown = false; // a local session again; the status bar's Remote item goes back
        }
        if let Some(g) = self.tab_group(idx)
            && let Some(p) = self.projects.get_mut(&g)
        {
            p.last_used = now_secs(); // saved with the next change
        }
        self.drop_overlay();
        self.tree_rows = None;
        let before = self.screen_terminals();
        let view = self.ensure_spawned(idx, window, cx);
        // Showing a session reveals its group.
        let group = match &self.tabs[idx].repo {
            TabRepo::Repo(root) => root.clone(),
            _ => PathBuf::new(),
        };
        if self.collapsed.remove(&group) {
            self.mark_dirty(cx);
        }
        if self.active != idx {
            self.active = idx;
            self.mark_dirty(cx);
        }
        // Off screen now: wake only for the unread flip. A split partner stays on.
        let after = self.screen_terminals();
        for v in before.iter().filter(|v| !after.contains(v)) {
            v.read(cx).session.set_visible(false);
        }
        for v in &after {
            v.read(cx).session.set_visible(true);
        }
        let new = &self.tabs[idx];
        if let Some(hub) = &self.agents {
            hub.board.lock().unwrap().mark_seen(new.id as u32);
        }
        self.notifier.close(new.id as u32, cx);
        // It may have output since its cached frame was recorded.
        view.update(cx, |_, cx| cx.notify());
        if self.modal.is_none() {
            window.focus(&view.read(cx).focus_handle(cx), cx);
        }
        self.sync_panel(cx);
        cx.notify();
    }

    /// Ctrl+Tab / Ctrl+Shift+Tab, in the sidebar's (grouped) order.
    fn cycle(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let order = self.visual_order();
        let Some(pos) = order.iter().position(|&i| i == self.active) else { return };
        let next = order[(pos as isize + step).rem_euclid(order.len() as isize) as usize];
        self.activate(next, window, cx);
    }

    /// Ctrl+1..9: the n-th session as the sidebar lists it.
    fn activate_nth(&mut self, n: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(&i) = self.visual_order().get(n) {
            self.activate(i, window, cx);
        }
    }

    /// Restored tabs that aren't spawned get their sidebar group from the nearest ancestor holding `.git` (stat
    /// calls off the UI thread), so groups are right before each tab's shell (and real repo lookup) starts.
    fn hint_groups(&mut self, cx: &mut Context<Self>) {
        let dirs: Vec<(usize, PathBuf)> = self.tabs.iter().map(|t| (t.id, t.cwd.clone())).collect();
        cx.spawn(async move |this, cx| {
            let hints: Vec<(usize, Option<PathBuf>)> = cx
                .background_executor()
                .spawn(async move {
                    dirs.into_iter()
                        .map(|(id, d)| {
                            (
                                id,
                                d.ancestors()
                                    .find(|a| a.join(".git").exists())
                                    .map(|a| main_checkout(a).unwrap_or_else(|| a.to_path_buf())),
                            )
                        })
                        .collect()
                })
                .await;
            let _ = this.update(cx, |w, cx| {
                let seed = std::mem::take(&mut w.seed_projects);
                let now = now_secs();
                for (n, (id, hint)) in hints.into_iter().enumerate() {
                    if let Some(t) = w.tabs.iter_mut().find(|t| t.id == id) {
                        if seed {
                            // First start with projects: the existing tabs' repos / directories, in tab order.
                            w.projects.touch(hint.as_deref().unwrap_or(&t.cwd), now - n as i64);
                        }
                        t.group_hint = hint;
                    }
                }
                if seed {
                    w.mark_dirty(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Sidebar groups: (repo root or None for "Other", tab indices), see `group_order`.
    fn groups(&self) -> Vec<(Option<PathBuf>, Vec<usize>)> {
        let keys: Vec<Option<PathBuf>> = (0..self.tabs.len()).map(|i| self.tab_group(i)).collect();
        let pinned: Vec<PathBuf> = self
            .projects
            .sorted()
            .into_iter()
            .map(|i| &self.projects.0[i])
            .filter(|p| p.pinned)
            .map(|p| p.root.clone())
            .collect();
        with_pinned(group_order(&keys), &pinned)
    }

    /// A group's color: its project's pick, else (a repo never opened as a project) one from its path.
    pub(crate) fn project_color(&self, root: &Path) -> gpui::Rgba {
        let ix = self.projects.get(root).and_then(|p| p.color).map_or_else(
            || root.as_os_str().as_encoded_bytes().iter().fold(5381usize, |h, &b| h.wrapping_mul(33) ^ b as usize),
            usize::from,
        );
        crate::theme::project_color(ix)
    }

    /// A tab's sidebar group: its repo root; outside repos the known project its directory is in, else "Other".
    fn tab_group(&self, i: usize) -> Option<PathBuf> {
        let t = &self.tabs[i];
        if let Some(main) = &t.main_root {
            return Some(main.clone()); // worktrees sit in their project's group
        }
        match &t.repo {
            TabRepo::Repo(root) => Some(root.clone()),
            TabRepo::Unknown | TabRepo::Pending if t.group_hint.is_some() => t.group_hint.clone(),
            _ => self.projects.of_dir(&t.cwd).map(|p| p.root.clone()),
        }
    }

    /// Opens a session in `dir` (picker, group `+`, Ctrl+Shift+N, `dirigent <path>`): its project is remembered;
    /// claude starts when asked, else per the project's default, with the project's flags.
    pub(super) fn new_session(
        &mut self,
        dir: PathBuf,
        claude: Option<bool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        self.new_session_with(dir, SessionOpts { claude, ..Default::default() }, window, cx)
    }

    /// `new_session` with the setup dialog's choices: name, first prompt, the project (a worktree lies outside its
    /// project's directory) and its setup command (fresh worktrees).
    pub(super) fn new_session_with(
        &mut self,
        dir: PathBuf,
        opts: SessionOpts,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        let project = match &opts.project {
            Some(root) => self.projects.get(root).cloned(),
            None => self.projects.of_dir(&dir).cloned(),
        }
        .unwrap_or_default();
        self.last_dir = dir.clone();
        let i = self.add_tab(opts.name.filter(|n| !n.trim().is_empty()), dir, None, Vec::new(), Vec::new());
        self.tabs[i].remember = true;
        self.activate(i, window, cx);
        self.mark_dirty(cx);
        self.plugin_event(i, "session_new", None, cx);
        if let Some(id) = &opts.resume {
            // Set after `activate`: a restored-looking tab would get the resume banner instead of the command.
            self.tabs[i].claude_session = Some(id.clone());
            self.tabs[i].claude_args = project.claude_args.clone();
        }
        let claude = opts.resume.is_some() || opts.claude.unwrap_or(project.auto_claude);
        let setup = project.setup_cmd.as_deref().filter(|_| opts.setup);
        let prompt = opts.prompt.filter(|p| claude && !p.trim().is_empty());
        let prompt = prompt.map(|p| (agent::prompt_file(self.tabs[i].id), p));
        let typed = match opts.resume {
            Some(_) => resume_command(&self.tabs[i]),
            None => {
                let args: Vec<String> = project.claude_args.iter().chain(&opts.args).cloned().collect();
                claude_typed(&self.tabs[i], setup, claude, &args, prompt)
            }
        };
        if let (Some(typed), Some(v)) = (typed, &self.tabs[i].view) {
            // Our shim is first on the session's PATH: claude starts with our hooks. The PTY holds the line until the
            // shell has read its rc files.
            let session = v.read(cx).session.clone();
            type_into(session.clone(), typed, cx);
            // A folder claude hasn't seen asks "Do you trust the files in this folder?" with "No, exit" selected:
            // Down + Enter picks "Yes, I trust this folder". Only for this start, within 30 s; a trusted folder never
            // shows it and the watch expires. Off in Settings → General.
            if claude && self.settings.trust_auto_accept {
                // Setup may run a while first: a longer watch then.
                let within = Duration::from_secs(if setup.is_some() { 600 } else { 30 });
                session.answer_once(TRUST_PROMPT, vec![b"\x1b[B".to_vec(), b"\r".to_vec()], within);
            }
        }
        i
    }

    /// Ctrl+Shift+N: a new session in the active session's project (its group), no dialog; with a host session shown,
    /// one in its project there.
    fn new_in_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A host session on screen: a new one in its project there.
        if let Some(r) = self.remote.as_ref().filter(|r| r.shown && r.client.is_some()) {
            let root = r.attached().and_then(|a| r.sessions.iter().find(|s| s.id == a)).and_then(|s| s.root.clone());
            return self.remote_new(root.unwrap_or_default(), window, cx);
        }
        let Some(t) = self.tabs.get(self.active) else { return self.open_new_session(window, cx) };
        let dir = self.tab_group(self.active).unwrap_or_else(|| t.cwd.clone());
        self.new_session(dir, None, window, cx);
    }

    fn visual_order(&self) -> Vec<usize> {
        self.groups().into_iter().flat_map(|(_, members)| members).collect()
    }

    fn toggle_group(&mut self, id: PathBuf, cx: &mut Context<Self>) {
        if !self.collapsed.remove(&id) {
            self.collapsed.insert(id);
        }
        self.mark_dirty(cx);
        cx.notify();
    }

    /// The agent state shown for tab `i` (default when the integration is off).
    fn agent(&self, i: usize) -> agent::Agent {
        match (&self.agents, self.tabs.get(i)) {
            (Some(h), Some(t)) => h.board.lock().unwrap().get(t.id as u32),
            _ => agent::Agent::default(),
        }
    }

    fn tab_idx(&self, id: usize) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    /// Whether claude runs in tab `i` (closing or restarting it would stop it).
    fn agent_running(&self, i: usize, cx: &gpui::App) -> bool {
        let exited = self.tabs[i].view.as_ref().is_some_and(|v| v.read(cx).session.is_exited());
        !exited && self.agent(i).state != agent::State::NoAgent
    }

    /// Close (Ctrl+Shift+W, the row's x, middle click, the menu) or restart (the menu) tab `i`: asks first when claude
    /// runs in it (Enter confirms, Esc cancels).
    pub(super) fn close_session(&mut self, i: usize, restart: bool, window: &mut Window, cx: &mut Context<Self>) {
        if i >= self.tabs.len() {
            return;
        }
        if !self.agent_running(i, cx) {
            return if restart { self.restart_tab(i, window, cx) } else { self.close_now(i, window, cx) };
        }
        let (id, name) = (self.tabs[i].id, self.tab_title(i));
        self.menu = None;
        self.modal = Some(Modal::Confirm {
            title: if restart { "Restart shell?" } else { "Close session?" }.to_string(),
            body: format!("claude is running in {name}; it will be stopped."),
            files: Vec::new(),
            ok: if restart { "Restart shell" } else { "Close session" },
            danger: true,
            then: if restart { Then::Restart(id) } else { Then::Close(id) },
        });
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// A new session in tab `i`'s directory and project (its defaults apply), listed right after it.
    pub(super) fn duplicate(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(t) = self.tabs.get(i) else { return };
        let (dir, id) = (t.cwd.clone(), t.id);
        let project = t.main_root.clone().or_else(|| self.tab_group(i));
        let new = self.new_session_with(dir, SessionOpts { project, ..Default::default() }, window, cx);
        // Pushed last: move it behind the original (everything else keeps its relative order, groups too).
        let tab = self.tabs.remove(new);
        let at = self.tab_idx(id).map_or(self.tabs.len(), |o| o + 1);
        self.tabs.insert(at, tab);
        self.active = at;
        self.mark_dirty(cx);
    }

    /// Resume the saved claude session of tab `i` (a fresh shell first when it exited), and show it.
    pub(super) fn resume_one(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        let exited = self.tabs[i].view.as_ref().is_some_and(|v| v.read(cx).session.is_exited());
        if exited {
            self.restart_tab(i, window, cx);
        }
        self.activate(i, window, cx);
        if let Some(v) = self.tabs[i].view.clone() {
            v.update(cx, |v, cx| {
                v.set_banner(None, cx);
                cx.notify();
            });
        }
        self.resume_tabs(vec![i], cx);
    }

    /// Whether tab `i` shows unread output or an unseen "done".
    fn has_unread(&self, i: usize, cx: &gpui::App) -> bool {
        let unread = i != self.active && self.tabs[i].view.as_ref().is_some_and(|v| v.read(cx).session.is_unread());
        unread || self.agent(i).unseen
    }

    pub(super) fn mark_read(&mut self, i: usize, cx: &mut Context<Self>) {
        let t = &self.tabs[i];
        if let Some(v) = &t.view {
            v.read(cx).session.clear_unread();
        }
        if let Some(hub) = &self.agents {
            hub.board.lock().unwrap().mark_seen(t.id as u32);
        }
        self.notifier.close(t.id as u32, cx);
        cx.notify();
    }

    /// Drop of a dragged session row on row `target`: within its group only (another group is refused).
    pub(super) fn drop_session(&mut self, drag: &SessionDrag, target: usize, cx: &mut Context<Self>) {
        let Some(from) = self.tab_idx(drag.id) else { return };
        let group = self.tab_group(from);
        if group != drag.group || target >= self.tabs.len() || self.tab_group(target) != group {
            return;
        }
        let Some((_, slots)) = self.groups().into_iter().find(|(k, _)| *k == group) else { return };
        let (Some(a), Some(b)) = (slots.iter().position(|&s| s == from), slots.iter().position(|&s| s == target))
        else {
            return;
        };
        if a == b {
            return;
        }
        let order = reorder(self.tabs.len(), &slots, a, b);
        let mut old: Vec<Option<Tab>> = std::mem::take(&mut self.tabs).into_iter().map(Some).collect();
        self.tabs = order.iter().map(|&j| old[j].take().expect("a permutation")).collect();
        let new_pos = |i: usize| order.iter().position(|&j| j == i).unwrap_or(i);
        self.active = new_pos(self.active);
        if let Some(Modal::Rename { tab, .. }) = &mut self.modal {
            *tab = new_pos(*tab);
        }
        self.mark_dirty(cx);
        cx.notify();
    }

    fn close_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A host session on screen: that one, not the local one behind it.
        if let Some((no, tab)) = self.remote.as_ref().filter(|r| r.shown).map(|r| (r.no, r.attached())) {
            let Some(tab) = tab else { return }; // reconnecting
            self.show_remote_list(true, cx); // its row asks when an agent runs in it
            return self.remote_close(no, tab, cx);
        }
        self.close_session(self.active, false, window, cx);
    }

    /// Closes tab `i`, unless it is the last session in a linked worktree: then asks whether to keep the worktree.
    fn close_now(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        // Before the worktree's dialog: its Remove must not run while this one is still open.
        if i >= self.tabs.len() || self.unsaved(Leave::CloseTab(self.tabs[i].id), window, cx) {
            return;
        }
        let t = &self.tabs[i];
        // The last session in a linked worktree: ask whether to keep or remove the worktree.
        if let (Some(main), TabRepo::Repo(root)) = (t.main_root.clone(), t.repo.clone())
            && !self.tabs.iter().any(|o| o.id != t.id && o.repo == t.repo)
        {
            let branch = self.repos.status(&root).map(|s| s.branch.clone()).filter(|b| !b.starts_with('('));
            self.ask_close_worktree(root, main, branch, Some(t.id), window, cx);
            return;
        }
        self.modal = None;
        self.close_tab(i, window, cx);
    }

    /// Closes tab `idx` now (its shell and whatever runs in it are killed off-thread).
    pub(super) fn close_tab(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        // Any tab: the overlay is the window's, dropped below whichever tab closes.
        if idx >= self.tabs.len() || self.unsaved(Leave::CloseTab(self.tabs[idx].id), window, cx) {
            return;
        }
        let was_active = idx == self.active;
        let gone: Vec<Pane> = std::iter::once(Pane::Session(self.tabs[idx].id))
            .chain(self.tabs[idx].terms.iter().map(|v| Pane::Term(v.entity_id())))
            .collect();
        for p in gone {
            self.remove_pane(p, cx);
        }
        // Dropping the view drops the Session, which kills + reaps the shell on its own thread.
        let tab = self.tabs.remove(idx);
        if let Some(hub) = &self.agents {
            hub.remove_tab(tab.id as u32);
        }
        self.notifier.close(tab.id as u32, cx);
        self.tracker.remove_tab(tab.id as u32);
        if let TabRepo::Repo(root) = &tab.repo {
            self.repos.release(root);
        }
        self.drop_overlay();
        self.tree_rows = None;
        self.mark_dirty(cx);
        if self.tabs.is_empty() {
            self.active = 0;
            window.focus(&self.focus, cx);
            self.sync_panel(cx);
            cx.notify();
        } else if was_active {
            let idx = idx.min(self.tabs.len() - 1);
            self.active = usize::MAX; // old one is gone; nothing to hide
            self.activate(idx, window, cx);
        } else {
            if idx < self.active {
                self.active -= 1;
            }
            cx.notify();
        }
    }

    pub fn restart(&mut self, view_id: EntityId, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(i) = self.tab_of_view(view_id) {
            self.restart_tab(i, window, cx);
        } else {
            self.close_term(view_id, window, cx); // an extra shell that exited: its tab goes
        }
    }

    /// "Close session" on an exited terminal: its session closes (an extra shell's tab only, if it is one).
    pub fn close_exited(&mut self, view_id: EntityId, window: &mut Window, cx: &mut Context<Self>) {
        match self.tab_of_view(view_id) {
            Some(i) => self.close_session(i, false, window, cx),
            None => self.close_term(view_id, window, cx),
        }
    }

    /// A new shell in tab `i` (the old one, and whatever runs in it, is killed off-thread).
    fn restart_tab(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(hub) = &self.agents {
            hub.board.lock().unwrap().reset_live(self.tabs[i].id as u32);
        }
        self.tabs[i].view = None;
        self.ensure_spawned(i, window, cx);
        if i == self.active {
            self.active = usize::MAX;
            self.activate(i, window, cx);
        }
        cx.notify();
    }

    /// The name a session shows: the user's own, else the automatic one, else a linked worktree's branch, else
    /// its directory's name.
    pub(crate) fn tab_title(&self, i: usize) -> String {
        let t = &self.tabs[i];
        if let Some(name) = t.custom.as_ref().or(t.auto.as_ref().map(|a| &a.text)) {
            return name.clone();
        }
        if t.main_root.is_some()
            && let TabRepo::Repo(root) = &t.repo
            && let Some(s) = self.repos.status(root)
            && !s.branch.is_empty()
        {
            return s.branch.clone();
        }
        t.cwd.file_name().map_or_else(|| t.cwd.display().to_string(), |n| n.to_string_lossy().into_owned())
    }

    /// Drops the user's own name: the automatic one shows again.
    pub(crate) fn reset_name(&mut self, i: usize, cx: &mut Context<Self>) {
        if let Some(t) = self.tabs.get_mut(i)
            && t.custom.take().is_some()
        {
            self.mark_dirty(cx);
            cx.notify();
        }
    }

    fn start_rename(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        if idx >= self.tabs.len() {
            return;
        }
        let was = self.tab_title(idx);
        self.modal = Some(Modal::Rename { tab: idx, edit: LineEdit::new(was.clone()), was });
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// Session rename (Enter, or a click anywhere outside the field): a typed name that differs from the one shown
    /// becomes the session's own name (automatic names no longer replace it); an empty one is ignored.
    fn commit_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(Modal::RemoteRename { .. }) = self.modal {
            return self.remote_renamed(window, cx);
        }
        if let Some(Modal::Rename { tab, edit, was }) = self.modal.take() {
            let name = edit.text.trim();
            if tab < self.tabs.len() && !name.is_empty() && name != was.trim() {
                self.tabs[tab].custom = Some(name.to_string());
                self.mark_dirty(cx);
            }
            self.close_modal(window, cx);
        }
    }

    fn close_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let comment = matches!(self.modal, Some(Modal::Comment { .. }));
        self.modal = None;
        if comment {
            self.push_comments(cx); // the diff's inline field goes
        }
        // Back to what's shown: an open diff/preview hides the terminal (focusing it would leave no key target).
        self.focus_main(window, cx);
        cx.notify();
    }

    fn modal_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        #[cfg(target_os = "macos")]
        {
            // Option as Meta: Option+key is a shortcut, never an accent.
            let m = &ks.modifiers;
            let typing = !m.control && !m.platform && !(m.alt && self.settings.option_as_meta);
            if !crate::keys::press(ks, window.capslock().on, typing && crate::keys::dead_key()) {
                return cx.stop_propagation();
            }
        }
        if self.usage_open && ks.key == "escape" {
            self.usage_open = false;
            cx.stop_propagation();
            return cx.notify();
        }
        if self.menu.is_some() {
            self.menu_key(&ks.key, window, cx);
            cx.stop_propagation(); // a dropdown is open: keys go nowhere else
            return;
        }
        let Some(modal) = self.modal.as_mut() else { return };
        let edit = match modal {
            Modal::Picker(_) => return self.picker_key(ev, window, cx),
            Modal::Setup(_) => return self.setup_key(ev, window, cx),
            Modal::CloseWorktree(_) => return self.close_wt_key(ev, window, cx),
            Modal::Worktrees(_) => return self.worktrees_key(ev, window, cx),
            Modal::CommandCenter(_) => return self.cc_key(ev, window, cx),
            Modal::Branches(_) => return self.branches_key(ev, window, cx),
            Modal::History(_) => return self.history_key(ev, window, cx),
            // Up / Down: the saved hosts, into the field.
            Modal::Connect { edit } if matches!(ks.key.as_str(), "up" | "down") && !self.remote_hosts.is_empty() => {
                let (at, n) = (self.remote_hosts.iter().position(|h| *h == edit.text), self.remote_hosts.len());
                let next = match (at, ks.key == "down") {
                    (Some(i), true) => (i + 1) % n,
                    (Some(i), false) => (i + n - 1) % n,
                    (None, true) => 0,
                    (None, false) => n - 1,
                };
                *edit = LineEdit::new(self.remote_hosts[next].clone());
                cx.stop_propagation();
                cx.notify();
                return;
            }
            Modal::PairCode(_) => {
                if ks.key == "escape" {
                    self.close_modal(window, cx);
                }
                cx.stop_propagation();
                return;
            }
            Modal::LetIn(l) => {
                if ks.key == "tab" {
                    l.on_code = !l.on_code;
                    cx.stop_propagation();
                    return cx.notify();
                }
                if l.on_code { &mut l.code } else { &mut l.addr }
            }
            Modal::ProjectDefaults(d) if ks.key == "tab" || (d.focus == 0 && ks.key == "space") => {
                if ks.key == "tab" {
                    d.focus = (d.focus + if ks.modifiers.shift { 3 } else { 1 }) % 4;
                } else {
                    d.auto = !d.auto;
                }
                cx.stop_propagation();
                cx.notify();
                return;
            }
            Modal::ProjectDefaults(d) => match d.focus {
                1 => &mut d.flags,
                2 => &mut d.setup,
                3 => &mut d.wt_dir,
                _ if matches!(ks.key.as_str(), "enter" | "escape") => &mut d.flags,
                _ => {
                    cx.stop_propagation();
                    return;
                }
            },
            Modal::Rename { edit, .. }
            | Modal::RemoteRename { edit, .. }
            | Modal::ProjectRename { edit, .. }
            | Modal::Comment { edit, .. }
            | Modal::Connect { edit }
            | Modal::HostRename { edit, .. }
            | Modal::RemoteCommit { edit, .. } => edit,
            Modal::Confirm { .. } => {
                match ks.key.as_str() {
                    "enter" => self.confirm_ok(window, cx),
                    "escape" => self.close_modal(window, cx),
                    _ => {}
                }
                cx.stop_propagation();
                return;
            }
        };
        match edit.key(ks, cx) {
            Edit::Ignored => return,
            Edit::Changed | Edit::Moved => {
                if matches!(self.modal, Some(Modal::Comment { .. })) {
                    self.push_comments(cx);
                }
            }
            Edit::Cancel => self.close_modal(window, cx),
            Edit::Submit => match self.modal.take() {
                rename @ Some(Modal::Rename { .. } | Modal::RemoteRename { .. }) => {
                    self.modal = rename;
                    self.commit_rename(window, cx);
                }
                Some(Modal::Connect { edit }) => {
                    self.modal = None;
                    self.connect_remote(edit.text.trim().to_string(), window, cx);
                }
                Some(Modal::HostRename { host, edit }) => {
                    self.name_host(host, edit.text.trim(), cx);
                    self.close_modal(window, cx);
                }
                let_in @ Some(Modal::LetIn(_)) => {
                    self.modal = let_in;
                    self.let_in(cx);
                }
                commit @ Some(Modal::RemoteCommit { .. }) => {
                    self.modal = commit;
                    self.remote_commit(window, cx);
                }
                Some(Modal::ProjectRename { root, edit }) => {
                    let name = edit.text.trim();
                    let folder = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    if self.projects.get(&root).is_none() {
                        self.projects.touch(&root, now_secs());
                    }
                    if let Some(p) = self.projects.get_mut(&root) {
                        // Empty or the folder name: no custom name.
                        p.name = (!name.is_empty() && name != folder).then(|| name.to_string());
                        self.mark_dirty(cx);
                    }
                    self.close_modal(window, cx);
                }
                Some(Modal::Comment { mut at, was, edit }) => {
                    at.text = edit.text.trim().to_string();
                    crate::review::save(&mut self.comments, was.as_deref(), *at);
                    self.mark_dirty(cx);
                    self.sync_panel(cx);
                    self.close_modal(window, cx);
                }
                Some(Modal::ProjectDefaults(d)) => {
                    if self.projects.get(&d.root).is_none() {
                        self.projects.touch(&d.root, now_secs()); // a group that wasn't remembered yet
                    }
                    if let Some(p) = self.projects.get_mut(&d.root) {
                        let typed = crate::projects::Typed {
                            auto: d.auto,
                            flags: &d.flags.text,
                            setup: &d.setup.text,
                            wt_dir: &d.wt_dir.text,
                        };
                        p.apply_defaults(&typed, &home());
                        self.mark_dirty(cx);
                    }
                    self.close_modal(window, cx);
                }
                other => self.modal = other,
            },
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// Agent states/limits changed (listener thread). The tab being looked at is never "unseen".
    fn agents_changed(&mut self, cx: &mut Context<Self>) {
        let Some(hub) = &self.agents else { return };
        let mut dirty = false;
        let mut moves = Vec::new();
        // (tab, true): its claude just exited, offer to resume it; (tab, false): a claude runs, no offer.
        let mut offers = Vec::new();
        {
            let mut board = hub.board.lock().unwrap();
            if let Some(tab) = self.tabs.get(self.active) {
                board.mark_seen(tab.id as u32);
            }
            for (i, tab) in self.tabs.iter_mut().enumerate() {
                let a = board.get(tab.id as u32);
                let exited = a.exits != tab.exits_seen;
                tab.exits_seen = a.exits;
                if exited && a.state == agent::State::NoAgent {
                    offers.push((i, true));
                } else if a.state != agent::State::NoAgent {
                    offers.push((i, false));
                }
                if a.cwd != tab.hook_cwd {
                    tab.hook_cwd = a.cwd.clone();
                    moves.extend(a.cwd.clone().map(|d| (i, d)));
                }
                if a.resume_failed.is_some() && a.resume_failed == tab.claude_session {
                    // `claude --resume` said the session doesn't exist: drop it and the badge.
                    board.forget_session(tab.id as u32);
                    tab.claude_session = None;
                    dirty = true;
                } else if a.session_id.is_some() && a.session_id != tab.claude_session {
                    tab.claude_session = a.session_id;
                    dirty = true;
                }
                if let Some(args) = a.args
                    && args != tab.claude_args
                {
                    tab.claude_args = args;
                    dirty = true;
                }
                // Kept under a custom name too: "Reset to automatic name" shows it at once.
                if let Some(title) = a.title
                    && agent::offer(tab.auto.as_ref(), &title)
                {
                    tab.auto = Some(title);
                    dirty = true;
                }
            }
        }
        if dirty {
            self.mark_dirty(cx);
        }
        for (i, dir) in moves {
            self.set_cwd(i, dir, cx);
        }
        for (i, offer) in offers {
            let Some(view) = self.tabs[i].view.clone() else { continue };
            if !offer {
                if matches!(view.read(cx).banner(), Some(Banner::Resume(_))) {
                    view.update(cx, |v, cx| v.set_banner(None, cx));
                }
                continue;
            }
            let t = &self.tabs[i];
            let (Some(cmd), Some(sid)) = (resume_banner(t), t.claude_session.clone()) else { continue };
            if view.read(cx).session.is_exited() {
                continue;
            }
            let (wsl, view) = (t.wsl.clone(), view.downgrade());
            cx.spawn(async move |_, cx| {
                // A claude quit before its first prompt saved no transcript: nothing to resume.
                let exists = cx
                    .background_executor()
                    .spawn(async move { persist::transcript_exists(&sid, wsl.as_deref()) })
                    .await;
                if exists {
                    let _ = view.update(cx, |v, cx| v.set_banner(Some(Banner::Resume(cmd)), cx));
                }
            })
            .detach();
        }
        for (i, on, note) in self.notify_changes(cx) {
            self.plugin_event(i, on, note, cx);
        }
        self.push_comments(cx); // Send follows the agent's state
        cx.notify();
    }

    /// One desktop notification per agent state change into "needs you"/"done", unless it's the session you're
    /// looking at (see `notify::should_notify`).
    /// Returns the tabs whose state changed into "needs you"/"done" (plugins' hooks), with Claude's note.
    fn notify_changes(&mut self, cx: &gpui::App) -> Vec<(usize, &'static str, Option<String>)> {
        let mut events = Vec::new();
        let Some(hub) = &self.agents else { return events };
        // Titles only for the tabs with a new notice (this runs on every hook).
        let titles: Vec<Option<String>> = {
            let board = hub.board.lock().unwrap();
            let fresh = |i: usize| board.get(self.tabs[i].id as u32).notice_seq != self.tabs[i].notified_seq;
            (0..self.tabs.len()).map(|i| fresh(i).then(|| self.tab_title(i))).collect()
        };
        let board = hub.board.lock().unwrap();
        for (i, tab) in self.tabs.iter_mut().enumerate() {
            let a = board.get(tab.id as u32);
            if a.notice_seq == tab.notified_seq {
                continue;
            }
            tab.notified_seq = a.notice_seq;
            match a.state {
                agent::State::NeedsYou => events.push((i, "claude_needs_you", a.note.clone())),
                agent::State::Done => events.push((i, "claude_done", a.note.clone())),
                _ => {}
            }
            // Without a window nobody sits here: the connected machines notify.
            if self.headless
                || !notify::should_notify(a.state, self.window_active, i == self.active, self.settings.notifications)
            {
                continue;
            }
            let project = match &tab.repo {
                TabRepo::Repo(root) => root.file_name(),
                _ => tab.cwd.file_name(),
            }
            .map(|n| n.to_string_lossy().into_owned());
            let name: String = titles[i].as_deref().unwrap_or_default().chars().take(60).collect();
            let title = match project {
                Some(p) if p != name => format!("{name} · {p}"),
                _ => name,
            };
            let urgent = a.state == agent::State::NeedsYou;
            let body = a.note.clone().unwrap_or_else(|| if urgent { "Needs your input" } else { "Finished" }.into());
            crate::perf::event_with(|| format!("notify tab {}: {body}", tab.id));
            self.notifier.show(
                notify::Notice { tab: tab.id as u32, title, body, urgent, sound: self.settings.notifications.sound },
                cx,
            );
        }
        events
    }

    /// An agent's changed files (or how they look in git) changed: sidebar, panel, tree.
    fn changes_changed(&mut self, cx: &mut Context<Self>) {
        if self.tracker.take_sets_dirty() {
            self.mark_dirty(cx);
        }
        self.sync_panel(cx);
        cx.notify();
    }

    /// A notification was clicked: show its session and bring the window up.
    /// `dirigent [--new] [--claude] [PATH]` (from another process, or the one that started us): focus the session
    /// in that directory or make one, start claude, show the file, bring the window up. `--connect HOST`: remote mode.
    fn open_request(
        &mut self,
        req: crate::cli::Request,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        crate::perf::event_with(|| {
            format!("cli request: {:?} new={} claude={} open={}", req.dir, req.new, req.claude, req.open.is_some())
        });
        if self.headless && (req.dir.is_none() || req.connect.is_some()) {
            // A second `dirigent` to bring the window up: there is none, and it must not look like nothing happened.
            return Err("Dirigent runs here without a window (--headless). To open one, stop that one first \
                        (systemctl --user stop dirigent, or end its process); its sessions come back"
                .into());
        }
        if let Some(host) = req.connect.clone() {
            if self.modal.is_some() {
                self.close_modal(window, cx);
            }
            self.connect_remote(host, window, cx);
        }
        if let Some(dir) = req.dir.clone() {
            if self.modal.is_some() {
                self.close_modal(window, cx);
            }
            let rows: Vec<(&Path, bool)> = {
                let board = self.agents.as_ref().map(|h| h.board.lock().unwrap());
                self.tabs
                    .iter()
                    .map(|t| {
                        let agent =
                            board.as_ref().is_some_and(|b| b.get(t.id as u32).state != crate::agent::State::NoAgent);
                        (t.cwd.as_path(), agent && t.view.is_some())
                    })
                    .collect()
            };
            let picked = crate::cli::pick(&req, &rows, self.active, &self.visual_order());
            let i = match picked {
                Some(i) => {
                    self.activate(i, window, cx);
                    i
                }
                None => {
                    if !dir.is_dir() {
                        return Err(format!("no such directory: {}", dir.display()));
                    }
                    // `--claude` forces claude; otherwise the project's default decides.
                    self.new_session(dir, req.claude.then_some(true), window, cx)
                }
            };
            if let Some(file) = req.open {
                if matches!(self.tabs[i].repo, TabRepo::Unknown | TabRepo::Pending) {
                    self.pending_open = Some((self.tabs[i].id, file)); // shown by `render` once resolved
                } else {
                    self.open_file(file, false, window, cx);
                }
            }
        }
        notify::raise(window, req.token.as_deref());
        cx.notify();
        Ok(())
    }

    /// `pending_open`, once its tab's repo is known (called from render; the tab must still be the active one).
    pub(super) fn flush_pending_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((id, _)) = &self.pending_open else { return };
        let Some(t) = self.tabs.get(self.active).filter(|t| t.id == *id) else {
            self.pending_open = None; // closed or switched away meanwhile
            return;
        };
        if matches!(t.repo, TabRepo::Unknown | TabRepo::Pending) {
            return;
        }
        if let Some((_, file)) = self.pending_open.take() {
            cx.defer_in(window, move |w, window, cx| w.open_file(file, false, window, cx));
        }
    }

    fn open_from_notification(&mut self, click: notify::Click, window: &mut Window, cx: &mut Context<Self>) {
        crate::perf::event_with(|| format!("notification click: tab {} (token: {})", click.tab, click.token.is_some()));
        if click.tab & remote_ui::REMOTE_NOTICE != 0 {
            // A session on a connected host.
            let hit = self
                .hosts()
                .into_iter()
                .find_map(|r| r.sessions.iter().find(|s| r.notice(s.id) == click.tab).map(|s| (r.no, s.id)));
            if let Some((no, tab)) = hit {
                self.show_remote_list(true, cx);
                self.show_host_session(no, tab, window, cx);
            }
        } else if let Some(i) = self.tabs.iter().position(|t| t.id as u32 == click.tab) {
            self.activate(i, window, cx);
        }
        notify::raise(window, click.token.as_deref());
    }

    fn tab_of_view(&self, view_id: EntityId) -> Option<usize> {
        self.tabs.iter().position(|t| t.view.as_ref().is_some_and(|v| v.entity_id() == view_id))
    }

    /// A pane's terminal view.
    pub(super) fn pane_view(&self, p: Pane) -> Option<Entity<TerminalView>> {
        match p {
            Pane::Session(id) => self.tabs.iter().find(|t| t.id == id)?.view.clone(),
            Pane::Term(v) => self.tabs.iter().flat_map(|t| &t.terms).find(|t| t.entity_id() == v).cloned(),
        }
    }

    /// The session a pane belongs to (tab id).
    fn pane_owner(&self, p: Pane) -> Option<usize> {
        match p {
            Pane::Session(id) => Some(id),
            Pane::Term(v) => self.tabs.iter().find(|t| t.terms.iter().any(|x| x.entity_id() == v)).map(|t| t.id),
        }
    }

    /// The split panes on screen: the active session has a pane in them.
    pub(super) fn shown_panes(&self) -> Option<&Panes> {
        let id = self.tabs.get(self.active)?.id;
        self.panes.as_ref().filter(|t| t.leaves().iter().any(|p| self.pane_owner(*p) == Some(id)))
    }

    /// The terminals on screen (overlays aside): the active session's own, or every split pane.
    fn screen_terminals(&self) -> Vec<Entity<TerminalView>> {
        let Some(active) = self.tabs.get(self.active) else { return Vec::new() };
        match self.shown_panes() {
            Some(t) => t.leaves().into_iter().filter_map(|p| self.pane_view(p)).collect(),
            None => active.view.iter().cloned().collect(),
        }
    }

    /// A session row or terminal tab dropped on pane `at`'s `zone` side (`at`: the active session's own terminal
    /// when nothing is split yet): it opens there, taking half of that pane's room. Dropped again elsewhere it
    /// moves; onto itself it stays.
    pub(super) fn drop_pane(&mut self, new: Pane, at: Pane, zone: Zone, window: &mut Window, cx: &mut Context<Self>) {
        if new == at {
            return;
        }
        if let Pane::Session(id) = new
            && let Some(i) = self.tabs.iter().position(|t| t.id == id)
        {
            self.ensure_spawned(i, window, cx);
        }
        if self.pane_view(new).is_none() || self.pane_view(at).is_none() {
            return;
        }
        if self.overlay.is_some() {
            self.close_overlay(window, cx);
        }
        let before = self.screen_terminals();
        // Only the split on screen grows; otherwise a new one starts from `at`.
        let mut tree = match self.shown_panes() {
            Some(t) if t.leaves().contains(&at) => {
                self.panes.take().and_then(|t| t.remove(new)).unwrap_or(Panes::Leaf(at))
            }
            _ => Panes::Leaf(at),
        };
        if !tree.insert(at, new, zone) {
            return;
        }
        self.panes = Some(tree);
        self.sync_screen(before, cx);
    }

    /// `p` leaves the split (its shell keeps running); one pane left: no split.
    pub(super) fn remove_pane(&mut self, p: Pane, cx: &mut Context<Self>) {
        let Some(tree) = self.panes.take() else { return };
        if !tree.leaves().contains(&p) {
            self.panes = Some(tree);
            return;
        }
        let before = self.screen_terminals();
        self.panes = tree.remove(p).filter(|t| matches!(t, Panes::Split { .. }));
        self.sync_screen(before, cx);
    }

    /// Back to one terminal on screen.
    pub(super) fn unsplit(&mut self, cx: &mut Context<Self>) {
        let before = self.screen_terminals();
        if self.panes.take().is_some() {
            self.sync_screen(before, cx);
        }
    }

    /// After the panes changed: terminals off screen stop waking the UI, those on it start; every grid is resized.
    fn sync_screen(&mut self, before: Vec<Entity<TerminalView>>, cx: &mut Context<Self>) {
        let after = self.screen_terminals();
        for v in before.iter().filter(|v| !after.contains(v)) {
            v.read(cx).session.set_visible(false);
        }
        for v in &after {
            v.read(cx).session.set_visible(true);
        }
        self.apply_size(self.applied, cx);
        cx.notify();
    }

    /// A click in a split pane: its session becomes the active one and its terminal takes the keys.
    pub(super) fn focus_pane(&mut self, p: Pane, window: &mut Window, cx: &mut Context<Self>) {
        let Some(owner) = self.pane_owner(p) else { return };
        if self.tabs.get(self.active).map(|t| t.id) != Some(owner)
            && let Some(i) = self.tabs.iter().position(|t| t.id == owner)
        {
            self.activate(i, window, cx);
        }
        if let Some(v) = self.pane_view(p) {
            window.focus(&v.focus_handle(cx), cx);
        }
    }

    /// Every spawned terminal: the sessions' own shells and their extra ones.
    /// Where sessions put history beyond the rows kept in memory; None: `terminal.history_on_disk` is off.
    fn history_dir(&self) -> Option<PathBuf> {
        self.settings.history_on_disk.then(crate::persist::scrollback_dir)
    }

    fn terminals(&self) -> Vec<Entity<TerminalView>> {
        let remote = self.remote.iter().chain(&self.parked).filter_map(|r| r.view.as_ref().map(|(_, v)| v));
        self.tabs.iter().flat_map(|t| t.view.iter().chain(&t.terms)).chain(remote).cloned().collect()
    }

    /// A request from another machine's Dirigent attached to this one (`crate::remote`).
    fn attach_request(&mut self, req: crate::remote::HostReq, window: &mut Window, cx: &mut Context<Self>) {
        use crate::remote::HostReq;
        let view = |w: &Self, id: u64| w.tabs.iter().find(|t| t.id as u64 == id).and_then(|t| t.view.clone());
        match req {
            // A new session in a group's directory ("": where the last one opened), as its `+` does here.
            HostReq::New(dir, tx) => {
                let dir = if dir.is_empty() { self.last_dir.clone() } else { PathBuf::from(dir) };
                let id = dir.is_dir().then(|| {
                    let i = self.new_session(dir, None, window, cx);
                    self.tabs[i].id as u64
                });
                let _ = tx.send(id);
            }
            HostReq::Defaults(root, tx) => {
                let _ = tx.send(self.projects.get(&root).cloned().unwrap_or_default());
            }
            HostReq::Create(q, worktree, tx) => {
                let project = PathBuf::from(q.dir);
                let setup = worktree.is_some();
                let dir = worktree.unwrap_or_else(|| project.clone());
                let id = dir.is_dir().then(|| {
                    let opts = SessionOpts {
                        name: q.name,
                        claude: Some(q.claude),
                        prompt: q.prompt,
                        setup,
                        project: Some(project),
                        ..Default::default()
                    };
                    let i = self.new_session_with(dir, opts, window, cx);
                    self.tabs[i].id as u64
                });
                let _ = tx.send(id);
            }
            HostReq::Root(id, tx) => {
                let root = self.tabs.iter().find(|t| t.id as u64 == id).map(|t| match &t.repo {
                    TabRepo::Repo(root) => root.clone(),
                    _ => t.cwd.clone(),
                });
                let _ = tx.send(root);
            }
            HostReq::Rename(id, name) => {
                if let Some(i) = self.tabs.iter().position(|t| t.id as u64 == id) {
                    // As typed here: one line, not a page of text.
                    let name: String = name.trim().chars().filter(|c| !c.is_control()).take(200).collect();
                    self.tabs[i].custom = (!name.is_empty()).then_some(name);
                    self.mark_dirty(cx);
                    cx.notify();
                }
            }
            HostReq::PasteFile(id, path) => {
                let Some(t) = self.tabs.iter().find(|t| t.id as u64 == id) else { return };
                let Some(v) = &t.view else { return };
                // A session inside WSL has another name for the file.
                let linux = t.wsl.as_ref().and_then(|_| agent::linux_path(&path));
                let path = linux.unwrap_or_else(|| path.to_string_lossy().into_owned());
                v.update(cx, |v, cx| v.set_banner(None, cx));
                let s = &v.read(cx).session;
                let bracketed =
                    s.term.lock().mode().contains(session::alacritty_terminal::term::TermMode::BRACKETED_PASTE);
                // Not `paste`: typing here would take the size back from the client.
                s.viewer().write(&session::mouse::paste(&path, bracketed));
            }
            HostReq::Close(id) => {
                if let Some(i) = self.tabs.iter().position(|t| t.id as u64 == id) {
                    self.close_tab(i, window, cx);
                }
            }
            HostReq::Banner(id, resume) => {
                let Some(v) = view(self, id).filter(|v| v.read(cx).banner().is_some()) else { return };
                let resume = resume && matches!(v.read(cx).banner(), Some(Banner::Resume(_)));
                v.update(cx, |v, cx| v.set_banner(None, cx));
                if resume {
                    self.resume(v.entity_id(), cx);
                }
            }
            HostReq::Changes(id, tx) => {
                let repo = self.tabs.iter().find(|t| t.id as u64 == id).and_then(|t| match &t.repo {
                    TabRepo::Repo(root) => Some((self.repos.repo(root)?.clone(), self.repos.status(root)?)),
                    _ => None,
                });
                let _ = tx.send(repo);
            }
            HostReq::Limits(tx) => {
                let _ = tx.send(self.agents.as_ref().map_or((None, None), |h| {
                    let b = h.board.lock().unwrap();
                    (b.five_hour, b.seven_day)
                }));
            }
            HostReq::List(tx) => {
                let _ = tx.send(self.remote_rows(cx));
            }
            HostReq::Viewer(id, tx) => {
                // One not opened since the start gets its shell now, as a click on it there would.
                let i = self.tabs.iter().position(|t| t.id as u64 == id);
                let v = i.map(|i| self.ensure_spawned(i, window, cx));
                let _ = tx.send(v.map(|v| v.read(cx).session.viewer()));
            }
            HostReq::Resize(id, cols, rows) => {
                let fit = self.settings.remote_fit_both;
                if let Some(v) = view(self, id) {
                    v.update(cx, |v, cx| {
                        if v.session.resize_for_viewer((cols > 0).then_some((cols, rows)), fit) {
                            cx.notify();
                        }
                    });
                }
            }
        }
    }

    /// A terminal by its view id, the session's own shell or an extra one (the terminal's context menu).
    pub(super) fn terminal(&self, view_id: EntityId) -> Option<Entity<TerminalView>> {
        self.terminals().into_iter().find(|v| v.entity_id() == view_id)
    }

    /// Ctrl+T: a new terminal, or (`terminal.ctrl_t_new_terminal` off) ^T to the terminal on screen, as if unbound.
    pub fn ctrl_t(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // macOS: Cmd+T, which no terminal app needs.
        if self.settings.ctrl_t_new_terminal || cfg!(target_os = "macos") {
            return self.new_terminal(window, cx);
        }
        let shown = match &self.overlay {
            Some(Overlay::Terminal(v, _)) => Some(v.clone()),
            None => self.tabs.get(self.active).and_then(|t| t.view.clone()),
            _ => None,
        };
        if let Some(v) = shown.filter(|v| v.focus_handle(cx).is_focused(window)) {
            v.update(cx, |v, cx| v.type_bytes(b"\x14", cx));
        }
    }

    /// One more shell in the active session (its directory; inside WSL, its distro), shown at once.
    pub fn new_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let i = self.active;
        if i >= self.tabs.len() {
            return;
        }
        let Some(view) = self.spawn_term(i, cx) else { return };
        self.tabs[i].terms.push(view.clone());
        self.show_term(view, window, cx);
        self.mark_dirty(cx);
    }

    /// An extra shell's view for tab `i` (not added to its terms, not shown).
    fn spawn_term(&self, i: usize, cx: &mut Context<Self>) -> Option<Entity<TerminalView>> {
        let session = self.spawn_plain(i)?;
        session.set_options(self.settings.scrollback, self.settings.cursor_style(), self.history_dir().as_deref());
        let (metrics, ws) = (self.metrics.clone(), cx.entity().downgrade());
        let unix = cfg!(unix) || self.tabs[i].wsl.is_some();
        Some(cx.new(|cx| {
            let mut v = TerminalView::new(session, metrics, ws, cx);
            v.unix = unix;
            v
        }))
    }

    /// A terminal tab clicked: an extra shell is shown over the session's own.
    pub(super) fn show_term(&mut self, view: Entity<TerminalView>, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(&self.overlay, Some(Overlay::Terminal(v, _)) if *v == view) {
            return;
        }
        let session = view.read(cx).session.clone();
        self.show_overlay(Overlay::Terminal(view, session), window, cx);
    }

    /// An extra shell's x, a middle click or its exit: the shell is killed (off-thread, on drop); when shown, the
    /// session's own shell comes back.
    pub(super) fn close_term(&mut self, view_id: EntityId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.iter_mut().find(|t| t.terms.iter().any(|v| v.entity_id() == view_id)) else {
            return;
        };
        tab.terms.retain(|v| v.entity_id() != view_id);
        self.remove_pane(Pane::Term(view_id), cx);
        if matches!(&self.overlay, Some(Overlay::Terminal(v, _)) if v.entity_id() == view_id) {
            self.close_overlay(window, cx);
        }
        self.mark_dirty(cx);
        cx.notify();
    }

    /// A shell exited (Ctrl+D, `exit`). An extra one: its tab closes. The session's own, with extra ones open: the
    /// first of them takes its place. The session's own, alone: it stays, offering a restart (Enter).
    pub(crate) fn shell_exited(&mut self, view_id: EntityId, window: &mut Window, cx: &mut Context<Self>) {
        if self.tabs.iter().any(|t| t.terms.iter().any(|v| v.entity_id() == view_id)) {
            return self.close_term(view_id, window, cx);
        }
        if let Some(i) = self.tab_of_view(view_id)
            && !self.tabs[i].terms.is_empty()
        {
            self.close_own_shell(i, window, cx);
        }
    }

    /// The session tab's x in the terminal tab row (shown with extra terminals open): asks first when claude runs
    /// in the session's own shell.
    pub(super) fn ask_close_own_shell(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        if i >= self.tabs.len() || self.tabs[i].terms.is_empty() {
            return;
        }
        if !self.agent_running(i, cx) {
            return self.close_own_shell(i, window, cx);
        }
        let (id, name) = (self.tabs[i].id, self.tab_title(i));
        self.menu = None;
        self.modal = Some(Modal::Confirm {
            title: "Close terminal?".to_string(),
            body: format!("claude is running in {name}; it will be stopped."),
            files: Vec::new(),
            ok: "Close terminal",
            danger: true,
            then: Then::CloseShell(id),
        });
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// Ends the session's own shell (killed off-thread, on drop); the first extra one becomes the session's
    /// terminal (the session itself stays: its name, its directory, its Claude session to resume after a restart).
    pub(super) fn close_own_shell(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        if i >= self.tabs.len() || self.tabs[i].terms.is_empty() {
            return;
        }
        let next = self.tabs[i].terms.remove(0);
        // It is the session's pane now, no longer one of its own; shown over the terminal: the terminal it is.
        self.remove_pane(Pane::Term(next.entity_id()), cx);
        if matches!(&self.overlay, Some(Overlay::Terminal(v, _)) if *v == next) {
            self.drop_overlay();
        }
        if let Some(hub) = &self.agents {
            hub.board.lock().unwrap().reset_live(self.tabs[i].id as u32);
        }
        next.update(cx, |v, cx| v.set_banner(None, cx));
        let before = self.screen_terminals();
        if let Some(old) = self.tabs[i].view.replace(next) {
            old.read(cx).session.set_visible(false);
        }
        if i == self.active {
            self.active = usize::MAX; // its old terminal is gone; nothing to hide
            self.activate(i, window, cx);
        } else {
            self.sync_screen(before, cx);
        }
        self.mark_dirty(cx);
        cx.notify();
    }

    /// A plain shell for tab `i`'s extra terminal: its directory and, inside WSL, its distro; no Claude hooks.
    fn spawn_plain(&self, i: usize) -> Option<Session> {
        let tab = &self.tabs[i];
        let dir = if tab.dir_missing { home() } else { tab.cwd.clone() };
        #[cfg(windows)]
        if let Some(distro) = &tab.wsl {
            let linux = git::wsl::to_linux(&dir.to_string_lossy()).unwrap_or_else(|| "~".into());
            let mut cmd = session::CommandBuilder::new("wsl.exe");
            cmd.args(["-d", distro, "--cd", &linux]);
            cmd.env_remove("WSL_UTF8");
            let opts = session::Opts { any_host: true, on_prompt: None };
            return Session::spawn_command_with(cmd, &agent::runtime_dir(), self.applied, opts)
                .map_err(|e| eprintln!("dirigent: couldn't start WSL ({distro}): {e}"))
                .ok();
        }
        #[cfg(unix)]
        let session = Session::spawn(&dir, self.applied, &[]);
        #[cfg(windows)]
        let session = Session::spawn_command(crate::shell::command(self.settings.shell), &dir, self.applied);
        session.map_err(|e| eprintln!("dirigent: couldn't start a shell: {e}")).ok()
    }

    /// Saves at most 500 ms after the first unsaved change (not re-armed by later ones, so a steady stream of
    /// changes can't postpone it forever); the snapshot is taken when it fires and written off the UI thread.
    fn mark_dirty(&mut self, cx: &mut Context<Self>) {
        if self.save_pending {
            return;
        }
        self.save_pending = true;
        self._save_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SAVE_DEBOUNCE).await;
            let Ok((path, snapshot)) = this.update(cx, |w, _| {
                w.save_pending = false;
                (w.state_path.clone(), w.snapshot())
            }) else {
                return;
            };
            let result = cx.background_executor().spawn(async move { persist::save(&path, &snapshot) }).await;
            match result {
                Ok(()) => crate::perf::event("state saved"),
                Err(e) => eprintln!("dirigent: saving state failed: {e}"),
            }
        }));
    }

    fn snapshot(&self) -> Saved {
        Saved {
            tabs: self
                .tabs
                .iter()
                .enumerate()
                .map(|(i, t)| TabState {
                    name: self.tab_title(i),
                    custom: Some(t.custom.is_some()),
                    auto: t.auto.clone(),
                    cwd: t.cwd.clone(),
                    claude_session: t.claude_session.clone(),
                    claude_args: t.claude_args.clone(),
                    expanded: t.tree.expanded.iter().cloned().collect(),
                    changes: self.tracker.saved(t.id as u32),
                    wsl: t.wsl.clone(),
                    terms: t.terms.len() + t.pending_terms,
                })
                .collect(),
            active: self.active.min(self.tabs.len().saturating_sub(1)),
            sidebar: persist::SidebarState {
                width: self.docks[0].width,
                open: self.docks[0].open,
                tab: self.docks[0].active,
            },
            window: self.window_state,
            last_dir: Some(self.last_dir.clone()),
            collapsed_groups: self.collapsed.iter().cloned().collect(),
            git_panel: persist::PanelState {
                width: self.docks[1].width,
                open: self.docks[1].open,
                tab: self.docks[1].active,
                show_ignored: self.show_ignored,
            },
            projects: Some(self.projects.0.clone()),
            pr_hint_shown: self.pr_hint_shown,
            remote_hosts: self.remote_hosts.clone(),
            remote_names: self.remote_names.clone(),
            remote_projects: self.remote_projects.clone(),
            comments: self.comments.clone(),
            remote: self.remote.as_ref().map(|r| r.dest.clone()),
            remote_more: self.parked.iter().map(|r| r.dest.clone()).collect(),
            ..Saved::default()
        }
    }

    /// Startup: drop saved Claude sessions whose transcript is gone (checked off the UI thread, once).
    fn check_resumable(&mut self, cx: &mut Context<Self>) {
        let ids: Vec<(usize, String, Option<String>)> =
            self.tabs.iter().filter_map(|t| Some((t.id, t.claude_session.clone()?, t.wsl.clone()))).collect();
        if ids.is_empty() {
            return;
        }
        cx.spawn(async move |this, cx| {
            let gone: Vec<usize> = cx
                .background_executor()
                .spawn(async move {
                    ids.into_iter()
                        .filter(|(_, s, wsl)| !persist::transcript_exists(s, wsl.as_deref()))
                        .map(|(id, _, _)| id)
                        .collect()
                })
                .await;
            if gone.is_empty() {
                return;
            }
            let _ = this.update(cx, |w, cx| {
                for t in w.tabs.iter_mut().filter(|t| gone.contains(&t.id)) {
                    t.claude_session = None;
                    if let Some(view) = &t.view {
                        view.update(cx, |v, cx| {
                            if matches!(v.banner(), Some(Banner::Resume(_))) {
                                v.set_banner(None, cx);
                                cx.notify();
                            }
                        });
                    }
                }
                w.mark_dirty(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Esc / Ctrl-C was typed into a tab whose Claude is working or asking. Claude sends no hook for an interrupt, so
    /// for up to `WATCH` (no timers otherwise) look for either its transcript marker (an interrupt mid-turn) or, when it
    /// stopped before any output (no marker then; the prompt goes back to the input), the TUI going quiet: the
    /// spinner draws every ≤ 250 ms while working (2.1.319). Esc closing a menu or switching vim mode does neither.
    pub fn key_interrupt(&mut self, view_id: EntityId, session: std::rc::Rc<Session>, cx: &mut Context<Self>) {
        const TICK: Duration = Duration::from_millis(250);
        const QUIET: Duration = Duration::from_millis(1250);
        const WATCH: Duration = Duration::from_secs(4);
        let (Some(hub), Some(i)) = (&self.agents, self.tab_of_view(view_id)) else { return };
        let tab = &mut self.tabs[i];
        let a = hub.board.lock().unwrap().get(tab.id as u32);
        let (state @ (agent::State::Working | agent::State::NeedsYou), Some(sid)) = (a.state, a.session_id) else {
            return;
        };
        // A permission prompt is quiet already: only the marker (`… for tool use`, also after Ctrl+C on a plan) counts.
        let asking = state == agent::State::NeedsYou;
        tab.interrupt_gen += 1;
        let (id, generation, prompts, board) = (tab.id, tab.interrupt_gen, a.prompts, hub.board.clone());
        let wsl = tab.wsl.clone();
        cx.spawn(async move |this, cx| {
            let path =
                cx.background_executor().spawn(async move { persist::transcript_path(&sid, wsl.as_deref()) }).await;
            let start = Instant::now();
            let (mut seq, mut quiet_since) = (session.output_seq(), start);
            while start.elapsed() < WATCH {
                cx.background_executor().timer(TICK).await;
                let newest = this.update(cx, |w, _| w.tabs.iter().any(|t| t.id == id && t.interrupt_gen == generation));
                if !newest.unwrap_or(false) || board.lock().unwrap().get(id as u32).state != state {
                    return;
                }
                if session.output_seq() != seq {
                    (seq, quiet_since) = (session.output_seq(), Instant::now());
                }
                let marker = match path.clone() {
                    Some(p) => {
                        cx.background_executor()
                            .spawn(async move { agent::interrupted(&agent::transcript_tail(&p)) })
                            .await
                    }
                    None => false,
                };
                if marker || (!asking && quiet_since.elapsed() >= QUIET) {
                    if board.lock().unwrap().interrupt(id as u32, prompts) {
                        let _ = this.update(cx, |w, cx| w.agents_changed(cx));
                    }
                    return;
                }
            }
        })
        .detach();
    }

    /// The bar above a terminal is gone: Enter on "Resume Claude session?" (`resume`) or put away. A host session's is
    /// answered there.
    pub fn banner_answered(&mut self, view_id: EntityId, resume: bool, cx: &mut Context<Self>) {
        if let Some(r) = &self.remote
            && let (Some((tab, v)), Some(c)) = (&r.view, &r.client)
            && v.entity_id() == view_id
        {
            return c.send(&crate::remote::Msg::Banner(*tab, resume));
        }
        if resume {
            self.resume(view_id, cx);
        }
    }

    /// Enter on the resume banner: re-check the transcript off-thread, then type `claude --resume <id> <flags>`.
    pub fn resume(&mut self, view_id: EntityId, cx: &mut Context<Self>) {
        let Some(i) = self.tab_of_view(view_id) else { return };
        self.resume_tabs(vec![i], cx);
    }

    /// Ctrl+Shift+R: resume every tab with a saved session whose claude isn't running (spawning hidden ones).
    fn resume_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let board = self.agents.as_ref().map(|h| h.board.lock().unwrap());
        let idle = |t: &Tab| board.as_ref().is_none_or(|b| b.get(t.id as u32).state == agent::State::NoAgent);
        let targets: Vec<usize> =
            (0..self.tabs.len()).filter(|&i| self.tabs[i].claude_session.is_some() && idle(&self.tabs[i])).collect();
        drop(board);
        for &i in &targets {
            let view = self.ensure_spawned(i, window, cx);
            view.update(cx, |v, cx| {
                v.set_banner(None, cx);
                cx.notify();
            });
        }
        self.resume_tabs(targets, cx);
    }

    fn resume_tabs(&mut self, tabs: Vec<usize>, cx: &mut Context<Self>) {
        let jobs: Vec<(usize, String, Typed, Option<String>)> = tabs
            .into_iter()
            .filter_map(|i| {
                let t = &self.tabs[i];
                Some((t.id, t.claude_session.clone()?, resume_command(t)?, t.wsl.clone()))
            })
            .collect();
        cx.spawn(async move |this, cx| {
            let checked: Vec<(usize, String, Typed, bool)> = cx
                .background_executor()
                .spawn(async move {
                    jobs.into_iter()
                        .map(|(id, s, a, wsl)| {
                            let ok = persist::transcript_exists(&s, wsl.as_deref());
                            (id, s, a, ok)
                        })
                        .collect()
                })
                .await;
            let _ = this.update(cx, |w, cx| {
                for (id, _session, cmd, exists) in checked {
                    let Some(t) = w.tabs.iter_mut().find(|t| t.id == id) else { continue };
                    let Some(view) = t.view.clone() else { continue };
                    if exists {
                        type_into(view.read(cx).session.clone(), cmd, cx);
                    } else {
                        t.claude_session = None;
                        view.update(cx, |v, cx| {
                            v.set_banner(Some(Banner::Gone), cx);
                            cx.notify();
                        });
                        w.mark_dirty(cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn needs_you_count(&self) -> usize {
        let Some(hub) = &self.agents else { return 0 };
        let board = hub.board.lock().unwrap();
        self.tabs.iter().filter(|t| board.get(t.id as u32).state == agent::State::NeedsYou).count()
    }

    /// Jumps to the next session that needs you; if none, the next finished one you haven't seen.
    fn next_needs_you(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(hub) = &self.agents else { return };
        let n = self.tabs.len();
        let target = {
            let board = hub.board.lock().unwrap();
            let order = (1..=n).map(|k| (self.active + k) % n);
            let find = |pred: &dyn Fn(&agent::Agent) -> bool| {
                order.clone().find(|&i| pred(&board.get(self.tabs[i].id as u32)))
            };
            find(&|a| a.state == agent::State::NeedsYou).or_else(|| find(&|a| a.unseen))
        };
        if let Some(i) = target {
            self.activate(i, window, cx);
        }
    }

    /// Keeps the limits countdown fresh: one wakeup per minute boundary, only while it's shown and visible.
    fn arm_minute_timer(&mut self, cx: &mut Context<Self>) {
        // Limits countdowns, "2m ago" and "Working · 3m" all have minute granularity.
        let shown = self.agents.as_ref().is_some_and(|h| {
            let b = h.board.lock().unwrap();
            b.five_hour.is_some()
                || b.seven_day.is_some()
                || b.tabs.values().any(|a| a.last_activity.is_some() || a.state_since.is_some())
        });
        if !shown || !self.window_visible || self._minute.is_some() {
            return;
        }
        let wait = 60 - now_secs().rem_euclid(60) as u64;
        self._minute = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(wait)).await;
            let _ = this.update(cx, |w, cx| {
                w._minute = None;
                cx.notify();
            });
        }));
    }

    /// Ctrl+Shift+B / the brand's collapse button: Sessions shown → its dock collapses; else it is shown.
    fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        if self.panel_visible(Panel::Sessions) {
            self.set_dock_open(self.settings.layout.sessions, false, cx);
        } else {
            self.show_panel(Panel::Sessions, cx);
        }
    }
}

mod branches_ui;
mod command_center;
mod git_write;
mod history_ui;
mod perf_editor;
mod plugin_run;
mod projects_ui;
mod remote_code;
mod remote_ui;
pub(crate) use projects_ui::open_folder;
pub(crate) use remote_ui::host_status;
mod setup;
mod view;

use projects_ui::Menu;

/// Git: repo resolution per tab, cwd following, the panel and the diff view.
impl Workspace {
    /// Finds the repo the tab's cwd is in (off the UI thread) and moves its watcher reference there.
    fn resolve_repo(&mut self, i: usize, cx: &mut Context<Self>) {
        let t = &mut self.tabs[i];
        t.repo_gen += 1;
        if t.repo == TabRepo::Unknown {
            t.repo = TabRepo::Pending;
        }
        let (id, generation) = (t.id, t.repo_gen);
        let dir = if t.dir_missing { home() } else { t.cwd.clone() };
        cx.spawn(async move |this, cx| {
            let found = cx.background_executor().spawn(async move { git::discover(&dir) }).await;
            let _ = this.update(cx, |w, cx| w.repo_resolved(id, generation, found, cx));
        })
        .detach();
    }

    fn repo_resolved(&mut self, id: usize, generation: u64, found: git::Discovery, cx: &mut Context<Self>) {
        // Tab closed meanwhile, or a newer resolve is running: nothing to do (nothing was acquired yet).
        let Some(t) = self.tabs.iter_mut().find(|t| t.id == id && t.repo_gen == generation) else { return };
        let touch = t.touch.clone();
        let new = match &found {
            git::Discovery::Repo(r) => TabRepo::Repo(r.root.clone()),
            git::Discovery::NotRepo => TabRepo::NotRepo,
            git::Discovery::GitMissing => TabRepo::GitMissing,
        };
        let main_root = match &found {
            git::Discovery::Repo(r) => r.main_root().map(Path::to_path_buf),
            _ => None,
        };
        if new == t.repo && main_root == t.main_root {
            return;
        }
        t.main_root = main_root;
        crate::perf::event_with(|| {
            format!(
                "tab {id} repo → {}",
                match &new {
                    TabRepo::Repo(r) => r.display().to_string(),
                    _ => "none".into(),
                }
            )
        });
        self.tracker.set_repo(
            id as u32,
            match &new {
                TabRepo::Repo(r) => Some(r.clone()),
                _ => None,
            },
        );
        if let TabRepo::Repo(old) = std::mem::replace(&mut t.repo, new) {
            self.repos.release(&old);
        }
        if std::mem::take(&mut t.remember) {
            let root = match (&t.main_root, &t.repo) {
                (Some(main), _) => main.clone(), // a worktree belongs to its main checkout's project
                (None, TabRepo::Repo(r)) => r.clone(),
                _ => t.cwd.clone(),
            };
            self.projects.touch(&root, now_secs());
            self.mark_dirty(cx);
        }
        if let git::Discovery::Repo(r) = found {
            let root = r.root.clone();
            self.repos.acquire(r);
            *touch.lock().unwrap() = self.repos.toucher(&root);
        } else {
            *touch.lock().unwrap() = None;
        }
        self.sync_panel(cx);
        cx.notify();
    }

    /// The shell (OSC 7) or Claude Code (hook payload) is in a new directory: it becomes the tab's directory
    /// (saved), and its repo is resolved again.
    fn set_cwd(&mut self, i: usize, dir: PathBuf, cx: &mut Context<Self>) {
        let Some(t) = self.tabs.get_mut(i) else { return };
        if t.cwd == dir && !t.dir_missing {
            return;
        }
        crate::perf::event_with(|| format!("tab {} cwd → {}", t.id, dir.display()));
        t.cwd = dir;
        t.dir_missing = false;
        self.mark_dirty(cx);
        self.resolve_repo(i, cx);
        cx.notify();
    }

    pub fn shell_cwd_changed(&mut self, view_id: EntityId, dir: PathBuf, cx: &mut Context<Self>) {
        if let Some(i) = self.tab_of_view(view_id) {
            let dir = match &self.tabs[i].wsl {
                Some(distro) => from_wsl_shell(distro, dir),
                None => dir,
            };
            self.set_cwd(i, dir, cx);
        }
    }

    /// A watcher ran `git status`. Re-renders the sidebar only if a status changed; re-reads an open diff
    /// whenever its repo refreshed (same +/- counts can still be different content).
    fn repos_changed(&mut self, cx: &mut Context<Self>) {
        let mut changed = false;
        let roots: Vec<PathBuf> = self.repos.roots().cloned().collect();
        for root in &roots {
            let ptr = self.repos.status(root).map_or(0, |s| Arc::as_ptr(&s) as usize);
            changed |= self.repos_seen.insert(root.clone(), ptr) != Some(ptr);
        }
        self.repos_seen.retain(|r, _| roots.contains(r));
        for root in &roots {
            if let (Some(st), Some(p)) = (self.repos.status(root), self.projects.get_mut(root))
                && p.branch.as_deref() != Some(st.branch.as_str())
            {
                p.branch = Some(st.branch.clone()); // saved with the next change (the picker shows it)
            }
        }
        crate::perf::event(if changed { "git refresh (changed)" } else { "git refresh (same)" });
        if changed {
            cx.notify();
        }
        self.sync_panel(cx);
        if let Some(root) = self.overlay_repo(cx) {
            let n = self.repos.refreshes(&root);
            if n != self.overlay_seen {
                self.overlay_seen = n;
                self.load_overlay(cx);
            }
        }
        self.tree_dirs_changed(cx);
    }

    /// Pushes the active tab's repo state into the panel (it re-renders only if that differs).
    fn sync_panel(&mut self, cx: &mut Context<Self>) {
        let commit = match self.tabs.get(self.active).map(|t| t.repo.clone()) {
            Some(TabRepo::Repo(root)) => {
                // The strip follows the branch: a new branch (switch, first status) → one lookup.
                let branch = self.repos.status(&root).map(|s| s.branch.clone());
                if branch.is_some_and(|b| self.prs.get(&root).is_none_or(|p| p.branch != b)) {
                    self.pr_lookup(root.clone(), false, cx);
                }
                Some(self.sync_commit_box(&root, cx))
            }
            _ => None,
        };
        let view = match self.tabs.get(self.active) {
            None => PanelView::NoSession,
            Some(t) => match &t.repo {
                TabRepo::Unknown | TabRepo::Pending => PanelView::Pending,
                TabRepo::NotRepo => PanelView::NotRepo,
                TabRepo::GitMissing => PanelView::GitMissing,
                TabRepo::Repo(root) => {
                    let view = self.tracker.view(t.id as u32);
                    let ran = t.claude_session.is_some() || !view.touched.is_empty();
                    let agent = ran.then(|| git_panel::AgentFiles { view, only: t.agent_only.unwrap_or(true) });
                    let ops = Box::new(self.git_ops.get(root).map(|o| o.view.clone()).unwrap_or_default());
                    let status = self.repos.status(root);
                    let pr = self.prs.get(root).filter(|p| status.as_ref().is_some_and(|s| s.branch == p.branch));
                    let pr = pr.and_then(|p| p.view.clone()).map(Box::new);
                    let comments = self.comments.iter().filter(|c| c.root == *root).count();
                    PanelView::Repo { root: root.clone(), status, agent, ops, commit, pr, comments }
                }
            },
        };
        let selected = match &self.overlay {
            Some(Overlay::Diff(d)) => Some(d.read(cx).file.path.clone()),
            _ => None,
        };
        self.git_panel.update(cx, |p, cx| p.set(view, selected, cx));
        self.sync_files(false, cx);
        self.pr_poll_check(cx);
        self.push_comments(cx);
    }

    /// Changes panel: This agent / All for the active tab.
    pub fn set_agent_filter(&mut self, only: bool, cx: &mut Context<Self>) {
        if let Some(t) = self.tabs.get_mut(self.active) {
            t.agent_only = Some(only);
            self.sync_panel(cx);
        }
    }

    /// Changes panel "Clear": forgets the active tab's agent files (the tracker wakes the UI).
    pub fn clear_agent_changes(&mut self, _: &mut Context<Self>) {
        if let Some(t) = self.tabs.get(self.active) {
            self.tracker.clear(t.id as u32);
        }
    }

    pub fn refresh_repo(&self, root: &Path) {
        self.repos.refresh(root);
    }

    /// Clicking a file in Changes (or "Show diff"): opens its diff over the terminal; the open one again closes it.
    pub fn toggle_diff(&mut self, root: PathBuf, file: git::FileChange, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(Overlay::Diff(d)) = &self.overlay {
            let d = d.read(cx);
            if d.root == root && d.file.path == file.path {
                self.close_overlay(window, cx);
                return;
            }
        }
        let ws = cx.entity().downgrade();
        let m = self.metrics.clone();
        let mode =
            (self.settings.diff_mode, self.settings.split_style, self.settings.diff_engine, self.diff_narrow(window));
        let view = cx.new(|cx| DiffView::new(root, file, &m, mode, ws, cx));
        self.show_overlay(Overlay::Diff(view), window, cx);
        self.push_comments(cx);
    }

    /// The sessions in `root` with a running Claude, in the order Send prefers them (`review::rank`).
    pub(super) fn send_targets(&self, root: &Path, cx: &gpui::App) -> Vec<usize> {
        let paths: HashSet<&str> = self.comments.iter().filter(|c| c.root == root).map(|c| c.path.as_str()).collect();
        let sessions: Vec<_> = (0..self.tabs.len())
            .filter(|&i| matches!(&self.tabs[i].repo, TabRepo::Repo(r) if r == root) && self.agent_running(i, cx))
            .map(|i| (i, self.tracker.view(self.tabs[i].id as u32)))
            .collect();
        crate::review::rank(root, &paths.into_iter().collect::<Vec<_>>(), &sessions, self.active)
    }

    /// The open diff's repo comments, and where Send takes them or why it's off (no Claude here, or it is asking
    /// something).
    fn push_comments(&self, cx: &mut Context<Self>) {
        let Some(Overlay::Diff(d)) = &self.overlay else { return };
        let (root, file) = (d.read(cx).root.clone(), d.read(cx).file.path.clone());
        let comments: Vec<_> = self.comments.iter().filter(|c| c.root == root).cloned().collect();
        // A file without changes (committed, reverted) has no diff to open: its comments show here.
        let status = self.repos.status(&root).filter(|s| s.more == 0);
        let changed = |p: &str| status.as_ref().is_none_or(|s| s.files.iter().any(|f| f.path == p));
        let gone = |c: &&crate::review::Comment| if c.path == file { c.outdated } else { !changed(&c.path) };
        let gone = comments.iter().filter(gone).cloned().collect();
        let targets = self.send_targets(&root, cx);
        let asking = |i: usize| self.agent(i).state == agent::State::NeedsYou;
        let review = git_panel::Review {
            gone,
            target: targets.first().filter(|&&i| i != self.active).map(|&i| self.tab_title(i)),
            blocked: match targets.first() {
                None => Some("No Claude runs in this repo's sessions: start it first"),
                Some(&i) if asking(i) => Some("Claude is asking you something: answer it first"),
                _ => None,
            },
            style: self.settings.comment_style,
            comments,
        };
        let draft = match &self.modal {
            Some(Modal::Comment { at, was, edit }) if at.root == root => {
                Some(git_panel::Draft { at: (**at).clone(), was: was.as_deref().cloned(), edit: edit.clone() })
            }
            _ => None,
        };
        d.update(cx, |v, cx| v.set_comments(review, draft, cx));
    }

    /// "+" on a diff line (or lines), or its comment clicked: the comment field, prefilled when the line has one.
    /// `extend`: the field that's open gets this range and keeps its text.
    pub fn open_comment(
        &mut self,
        mut at: crate::review::Comment,
        extend: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match &mut self.modal {
            Some(Modal::Comment { at: open, was, .. }) if extend => {
                // Not onto another comment's line: this one would take its place.
                if self.comments.iter().all(|c| !c.same_place(&at) || Some(c) == was.as_deref()) {
                    **open = at;
                } else {
                    self.flash("That line has its own comment".into(), cx);
                }
            }
            _ => {
                self.keep_draft(cx);
                // Two can share a line (their lines became one): the very one, if it was clicked.
                let was = self.comments.iter().find(|c| **c == at);
                let was = was.or_else(|| self.comments.iter().find(|c| c.same_place(&at))).cloned();
                let text = was.as_ref().map_or_else(String::new, |c| c.text.clone());
                if let Some(c) = was.clone().filter(|_| at.code.is_empty()) {
                    at = c; // the line alone: its comment as it is, range included
                }
                self.modal =
                    Some(Modal::Comment { at: Box::new(at), was: was.map(Box::new), edit: LineEdit::new(text) });
            }
        }
        window.focus(&self.focus, cx);
        self.sync_panel(cx); // the field is drawn in the diff, under its line; the one before it may be saved now
        cx.notify();
    }

    /// Saves the comment being written, if it has a text: another one is opened, or all are sent.
    fn keep_draft(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.modal, Some(Modal::Comment { .. })) {
            return;
        }
        let Some(Modal::Comment { mut at, was, edit }) = self.modal.take() else { return };
        at.text = edit.text.trim().to_string();
        if !at.text.is_empty() {
            crate::review::save(&mut self.comments, was.as_deref(), *at);
            self.mark_dirty(cx);
        }
    }

    /// Deletes a comment, or resolves a sent one.
    pub fn delete_comment(&mut self, c: crate::review::Comment, cx: &mut Context<Self>) {
        self.comments.retain(|x| *x != c);
        self.mark_dirty(cx);
        self.sync_panel(cx);
    }

    /// The Changes panel's "N open review comments": the diff of a commented file with changes, the next one with each
    /// click; without any, the first commented file's (empty, with all of them listed above it).
    pub fn show_comments(&mut self, root: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let status = self.repos.status(&root);
        let commented = |p: &str| self.comments.iter().any(|c| c.root == root && c.path == p);
        let files: Vec<_> = status.iter().flat_map(|s| &s.files).filter(|f| commented(&f.path)).collect();
        let shown = match &self.overlay {
            Some(Overlay::Diff(d)) if d.read(cx).root == root => Some(d.read(cx).file.path.clone()),
            _ => None,
        };
        let at = files.iter().position(|f| Some(&f.path) == shown.as_ref());
        let Some(first) = self.comments.iter().find(|c| c.root == root) else { return };
        let file = match files.get(at.map_or(0, |i| (i + 1) % files.len())) {
            Some(f) => (*f).clone(),
            None => git::FileChange {
                path: first.path.clone(),
                orig: None,
                kind: 'M',
                staged: false,
                unstaged: false,
                lines: Some((0, 0)),
            },
        };
        if shown.as_ref() == Some(&file.path) {
            return; // the only one, open already (`toggle_diff` would close it)
        }
        self.toggle_diff(root, file, window, cx);
    }

    /// The diff header's Send: every open comment in the repo, as one prompt, pasted into the Claude of tab `to` (by
    /// default the best of `send_targets`), which is shown: Enter is the user's. The comments stay, marked sent,
    /// until they are resolved.
    pub fn send_comments(&mut self, root: PathBuf, to: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(i) = to.or_else(|| self.send_targets(&root, cx).first().copied()) else { return };
        if !self.agent_running(i, cx) || self.agent(i).state == agent::State::NeedsYou {
            return;
        }
        self.keep_draft(cx); // after the target is picked (as the button says), before the diff closes
        if i != self.active {
            self.activate(i, window, cx);
            if i != self.active {
                return; // it asked about unsaved edits first
            }
        }
        let view = self.ensure_spawned(i, window, cx);
        let Some(text) = self.comment_batch(&root, cx) else { return };
        view.update(cx, |v, cx| v.paste(&text, cx));
        self.close_overlay(window, cx);
    }

    /// The prompt with every open comment of the repo, which are marked sent.
    pub(super) fn comment_batch(&mut self, root: &Path, cx: &mut Context<Self>) -> Option<String> {
        self.keep_draft(cx);
        let open: Vec<&crate::review::Comment> = self.comments.iter().filter(|c| c.root == root).collect();
        let text = (!open.is_empty()).then(|| crate::review::prompt(&open))?;
        for c in self.comments.iter_mut().filter(|c| c.root == root) {
            c.sent = true;
        }
        self.mark_dirty(cx);
        Some(text)
    }

    /// A diff was read: its comments move with their lines.
    fn reanchor(&mut self, root: &Path, path: &str, layout: &git::layout::Layout, cx: &mut Context<Self>) {
        let before = self.comments.clone();
        crate::review::anchor(&mut self.comments, root, path, layout);
        let mut moved = false;
        if let Some(Modal::Comment { at, was, .. }) = &mut self.modal {
            // The one being written, and the one it replaces.
            let old = at.clone();
            crate::review::anchor(std::slice::from_mut(&mut **at), root, path, layout);
            moved = *at != old;
            if let Some(was) = was {
                crate::review::anchor(std::slice::from_mut(&mut **was), root, path, layout);
            }
        }
        if moved {
            self.push_comments(cx);
        }
        if self.comments != before {
            self.mark_dirty(cx);
            self.push_comments(cx);
        }
    }

    fn diff_narrow(&self, window: &Window) -> bool {
        self.grid_size(window).cols < git_panel::MIN_SPLIT_COLS
    }

    /// Ctrl+Shift+D (only while a diff is open) and the diff header's switch.
    pub fn toggle_diff_mode(&mut self, cx: &mut Context<Self>) {
        if matches!(self.overlay, Some(Overlay::Diff(_))) {
            let mode = match self.settings.diff_mode {
                settings::DiffMode::Unified => settings::DiffMode::Split,
                settings::DiffMode::Split => settings::DiffMode::Unified,
            };
            self.set_diff_mode(mode, cx);
        }
    }

    pub fn set_diff_mode(&mut self, mode: settings::DiffMode, cx: &mut Context<Self>) {
        self.change_settings(|s| s.diff_mode = mode, cx);
    }

    pub fn set_split_style(&mut self, style: settings::SplitStyle, cx: &mut Context<Self>) {
        self.change_settings(|s| s.split_style = style, cx);
    }

    pub fn set_diff_engine(&mut self, engine: settings::DiffEngine, cx: &mut Context<Self>) {
        self.change_settings(|s| s.diff_engine = engine, cx);
    }

    /// A change from the Settings page or a diff header switch: applied now, written to settings.json.
    pub fn change_settings(&mut self, f: impl FnOnce(&mut Settings), cx: &mut Context<Self>) {
        let mut new = self.settings.clone();
        f(&mut new);
        if new != self.settings {
            self.apply_settings(new, cx);
            self.save_settings(cx);
        }
    }

    /// Shows `text` in the status bar for a moment; a new one replaces it (and its timer).
    /// The status bar's update item: installed by the installer, ask, then download and install; else the release.
    pub(crate) fn update_clicked(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use crate::update::{self, Phase};
        let Some((v, phase)) = &self.update else { return };
        if *phase == Phase::Downloading {
            return;
        }
        let v = *v;
        if let Phase::Ready(file) = phase {
            let file = file.clone();
            if !self.unsaved(Leave::Update(v, file.clone()), window, cx) {
                self.finish_update(v, file, cx);
            }
            return;
        }
        if !update::self_updates() {
            cx.open_url(&update::release_page(v));
            return;
        }
        self.modal = Some(Modal::Confirm {
            title: format!("Update Dirigent to {}?", update::show(v)),
            body: "Dirigent downloads the update, installs it, closes and starts the new version. Your sessions come back, but what runs in them stops: Claude offers to resume, a command running in a terminal ends."
                .into(),
            files: Vec::new(),
            ok: "Update and restart",
            danger: false,
            then: Then::Update(v),
        });
        cx.notify();
    }

    /// Downloads and checks `v`'s installer off the UI thread, then installs it.
    pub(super) fn install_update(&mut self, v: crate::update::Version, cx: &mut Context<Self>) {
        self.update = Some((v, crate::update::Phase::Downloading));
        cx.notify();
        cx.spawn(async move |this, cx| {
            let ran = cx.background_executor().spawn(async move { crate::update::download(v) }).await;
            let _ = this.update(cx, |w, cx| w.update_step(v, ran.map(Some), cx));
        })
        .detach();
    }

    /// Downloaded (the file) or installed (None): goes on, unless that would lose unsaved edits. Then the status
    /// bar's item waits for a click: a dialog popping up while typing would take an Enter as "discard".
    pub(super) fn update_step(
        &mut self,
        v: crate::update::Version,
        ran: Result<Option<PathBuf>, String>,
        cx: &mut Context<Self>,
    ) {
        use crate::update::Phase;
        match ran {
            Ok(file) if self.unsaved_files(&Leave::Quit, cx).is_empty() => return self.finish_update(v, file, cx),
            Ok(file) => self.update = Some((v, Phase::Ready(file))),
            Err(e) => {
                eprintln!("dirigent: update: {e}");
                self.update = Some((v, Phase::Failed(e)));
            }
        }
        cx.notify();
    }

    /// Installs the download (it starts the new version once this one is gone) and quits; None: only quits.
    fn finish_update(&mut self, v: crate::update::Version, file: Option<PathBuf>, cx: &mut Context<Self>) {
        let Some(file) = file else { return cx.quit() };
        // Only starts the installer, which then closes this app whatever is typed meanwhile: no key in between.
        if cfg!(windows) {
            return match crate::update::install(&file) {
                Ok(()) => cx.quit(),
                Err(e) => self.update_step(v, Err(e), cx),
            };
        }
        self.update = Some((v, crate::update::Phase::Downloading));
        cx.notify();
        cx.spawn(async move |this, cx| {
            let ran = cx.background_executor().spawn(async move { crate::update::install(&file) }).await;
            let _ = this.update(cx, |w, cx| w.update_step(v, ran.map(|()| None), cx));
        })
        .detach();
    }

    /// The remembered projects of `on` (a host's destination; empty: this machine).
    fn projects_on(&self, on: &str) -> Option<&crate::projects::Projects> {
        if on.is_empty() { Some(&self.projects) } else { self.remote_projects.get(on) }
    }

    /// The project holding `at`, remembered from now on.
    fn project_at(&mut self, at: &crate::db::Place) -> Option<&mut crate::projects::Project> {
        let projects = match at.on.as_str() {
            "" => &mut self.projects,
            on => self.remote_projects.entry(on.to_string()).or_default(),
        };
        let root = projects.of_dir(&at.dir).map_or_else(|| at.dir.clone(), |p| p.root.clone());
        if projects.get(&root).is_none() {
            projects.touch(&root, now_secs());
        }
        projects.get_mut(&root)
    }

    /// Whether a saved database connection of any project, here or on a host, has its password under `key`.
    pub(crate) fn db_key_used(&self, key: &str) -> bool {
        self.projects.db_key_used(key) || self.remote_projects.values().any(|p| p.db_key_used(key))
    }

    /// The way to the databases of `on`, a connected host.
    pub(crate) fn host_db(&self, on: &str) -> Result<crate::db_remote::Line, String> {
        let name = self.host_name(on);
        let host = self.remote.iter().chain(&self.parked).find(|r| r.dest == on);
        let client = host.and_then(|r| r.client.as_ref()).ok_or_else(|| format!("Not connected to {name}"))?;
        client.db().ok_or_else(|| format!("{name} has an older Dirigent, update it to use its databases from here"))
    }

    /// The project the Database panel is for: the shown session's, on its machine.
    fn db_place(&self) -> Option<crate::db::Place> {
        match self.remote.as_ref().filter(|r| r.shown) {
            Some(r) => {
                // Also without a directory (not known yet, an older host): never this machine meanwhile.
                let session = r.attached().and_then(|tab| r.sessions.iter().find(|s| s.id == tab));
                let dir = session.map(|s| s.dir.as_str().into()).unwrap_or_default();
                Some(crate::db::Place { on: r.dest.clone(), dir })
            }
            None => {
                let dir = self.tabs.get(self.active).and_then(Self::tree_root)?;
                Some(crate::db::Place { on: String::new(), dir })
            }
        }
    }

    fn sync_db(&mut self, cx: &mut Context<Self>) {
        let at = self.db_place();
        let project = at.as_ref().and_then(|a| self.projects_on(&a.on)?.of_dir(&a.dir));
        let dbs = project.map(|p| p.dbs.clone()).unwrap_or_default();
        let host = at.as_ref().filter(|a| !a.on.is_empty()).map(|a| self.host_name(&a.on));
        self.db_panel.update(cx, |p, cx| p.set_project(at, host, dbs, cx));
    }

    /// Changes the saved connections of the project holding `at`; what they are then.
    pub(crate) fn change_dbs(
        &mut self,
        at: &crate::db::Place,
        f: impl FnOnce(&mut crate::db::Connections),
        cx: &mut Context<Self>,
    ) -> crate::db::Connections {
        let project = self.projects_on(&at.on).and_then(|p| p.of_dir(&at.dir));
        let mut dbs = project.map(|p| p.dbs.clone()).unwrap_or_default();
        let before = dbs.clone();
        f(&mut dbs);
        if dbs != before {
            if let Some(p) = self.project_at(at) {
                p.dbs = dbs.clone();
            }
            self.mark_dirty(cx);
        }
        dbs
    }

    /// The SQL editor's text and history of the project holding `at`.
    pub(crate) fn sql(&self, at: &crate::db::Place) -> crate::db::Sql {
        self.projects_on(&at.on).and_then(|p| p.of_dir(&at.dir)).map(|p| p.sql.clone()).unwrap_or_default()
    }

    pub(crate) fn change_sql(
        &mut self,
        at: &crate::db::Place,
        f: impl FnOnce(&mut crate::db::Sql),
        cx: &mut Context<Self>,
    ) {
        if let Some(p) = self.project_at(at) {
            f(&mut p.sql);
            self.mark_dirty(cx);
        }
    }

    pub(crate) fn flash(&mut self, text: String, cx: &mut Context<Self>) {
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(1500)).await;
            let _ = this.update(cx, |w, cx| {
                w.flash = None;
                cx.notify();
            });
        });
        self.flash = Some((text, task));
        cx.notify();
    }

    /// Ctrl+click on a path printed in a session: resolved against that session's directory (`~/` from home),
    /// checked off-thread, then shown in the preview at `line`. Not a file: a status-bar note.
    pub fn open_path_from(
        &mut self,
        view_id: EntityId,
        raw: String,
        line: Option<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // An extra shell's paths resolve against its session's directory too.
        let term_tab = || self.tabs.iter().position(|t| t.terms.iter().any(|v| v.entity_id() == view_id));
        let Some(i) = self.tab_of_view(view_id).or_else(term_tab) else { return };
        let joined = match raw.strip_prefix("~/") {
            Some(rest) => home().join(rest),
            None => self.tabs[i].cwd.join(&raw),
        };
        let path: PathBuf = joined.components().filter(|c| !matches!(c, std::path::Component::CurDir)).collect();
        cx.spawn_in(window, async move |this, cx| {
            let p = path.clone();
            let is_file = cx.background_executor().spawn(async move { p.is_file() }).await;
            let _ = this.update_in(cx, |w, window, cx| {
                if !is_file {
                    return w.flash(format!("Not a file: {}", tilde(&path)), cx);
                }
                w.open_file(path, false, window, cx);
                if let (Some(line), Some(Overlay::File(f))) = (line, &w.overlay) {
                    f.update(cx, |f, cx| f.go_to_line(line as usize, cx));
                }
            });
        })
        .detach();
    }

    /// The active session's project for quick open / content search: its repo root (else its directory), and its
    /// file list. Everything that may block (the walk, the slot's lock: the watcher thread holds it while patching)
    /// happens off the UI thread. A repo's list is built once and kept live; other directories and the "include
    /// ignored" list are walked again on each call.
    pub fn project_files(&self, ignored: bool, cx: &mut Context<Self>) -> Option<(PathBuf, Task<ProjectFiles>)> {
        let tab = self.tabs.get(self.active)?;
        let root = Self::tree_root(tab)?;
        let slot = (!ignored).then(|| self.repos.index(&root)).flatten();
        let r = root.clone();
        let task = cx.background_executor().spawn(async move {
            match slot {
                Some(slot) => {
                    let mut g = slot.lock().unwrap();
                    let ix = g.get_or_insert_with(|| git::index::Index::build(&r, false, git::index::CAP));
                    (ix.files.clone(), ix.capped)
                }
                None => {
                    let ix = git::index::Index::build(&r, ignored, git::index::CAP);
                    (ix.files, ix.capped)
                }
            }
        });
        Some((root, task))
    }

    /// Makes `new` the live settings, touching only what changed.
    fn apply_settings(&mut self, new: Settings, cx: &mut Context<Self>) {
        crate::terminal_view::OPTION_AS_META.store(new.option_as_meta, std::sync::atomic::Ordering::Relaxed);
        self.remote_gate.set(new.remote_accept);
        let old = std::mem::replace(&mut self.settings, new.clone());
        if old.plugins_disabled != new.plugins_disabled {
            self.sync_plugins();
            self.repaint_all(cx); // file icons
        }
        // Also after a reload of the theme files (new theme, same name).
        let (theme, _) = crate::theme::resolve(crate::theme::theme_id(&new.theme, new.modern_look), &self.user_themes);
        let theme = crate::theme::with_ansi(crate::theme::with_accent(theme, &new.accent), &new.ansi);
        let translucent =
            crate::blur::appearance(new.backdrop, self.auto_blur) != gpui::WindowBackgroundAppearance::Opaque;
        let theme = crate::theme::with_backdrop(theme, translucent);
        if (&old.ui_font, &old.mono_font) != (&new.ui_font, &new.mono_font) {
            crate::theme::set_fonts(&new.ui_font, &new.mono_font);
            self.metrics_stale = true;
            self.repaint_all(cx);
        }
        if old.density != new.density {
            crate::theme::set_density(new.density);
            self.repaint_all(cx);
        }
        if old.modern_look != new.modern_look {
            crate::theme::set_modern(new.modern_look);
            self.metrics_stale = true; // the main card's border and padding change the terminal grid
            self.repaint_all(cx);
        }
        if !std::ptr::eq(theme, crate::theme::get()) {
            crate::theme::set(theme);
            self.repaint_all(cx);
        }
        if old.font_size != new.font_size || old.ui_zoom != new.ui_zoom || old.line_height != new.line_height {
            self.metrics_stale = true; // rebuilt in render (needs the window)
        }
        if old.ui_zoom != new.ui_zoom {
            crate::theme::set_zoom(new.ui_zoom as f32 / 100.);
            self.flash(format!("Zoom {}%", new.ui_zoom), cx);
        }
        if old.font_size != new.font_size {
            self.flash(format!("Terminal font {} px", new.font_size), cx);
        }
        if (old.scrollback, old.cursor_style(), old.history_on_disk)
            != (new.scrollback, new.cursor_style(), new.history_on_disk)
        {
            let dir = self.history_dir();
            for view in self.terminals() {
                view.update(cx, |v, cx| {
                    v.session.set_options(new.scrollback, new.cursor_style(), dir.as_deref());
                    cx.notify();
                });
            }
        }
        if (old.diff_mode, old.split_style, old.diff_engine) != (new.diff_mode, new.split_style, new.diff_engine) {
            self.sync_diff_mode(cx);
        }
        if old.comment_style != new.comment_style {
            self.push_comments(cx);
        }
        if old.fetch_minutes != new.fetch_minutes {
            self.restart_fetch_timer(cx);
        }
        if old.name_with_claude != new.name_with_claude {
            self.setup_naming_setting(new.name_with_claude, cx);
        }
        if old.hosts != new.hosts {
            // Forge detection and every browser URL follow the rules: look the strips up again.
            git::remote::set_host_rules(new.hosts.clone());
            self.prs.clear();
            self.sync_panel(cx);
        }
        if old.layout != new.layout {
            for d in [Dock::Left, Dock::Right] {
                self.docks[d.ix()].width = new.layout.width(d) as f32;
            }
            self.flush_resize = true; // one PTY resize at the next render
            self.sync_panel(cx); // the Changes legend follows its dock's width
        }
        self.sync_settings_view(cx);
        cx.notify();
    }

    /// The open Settings page re-renders (it's a cached view).
    pub(crate) fn sync_settings_view(&self, cx: &mut Context<Self>) {
        if let Some(Overlay::Settings(v)) = &self.overlay {
            v.update(cx, |_, cx| cx.notify());
        }
    }

    fn theme_notes(&self) -> Vec<String> {
        crate::theme::notes(&self.user_themes, &self.settings.theme)
    }

    /// `user_themes` and the file icons from `theme_files`, `plugins` and `settings.plugins_disabled`.
    fn sync_plugins(&mut self) {
        let off = &self.settings.plugins_disabled;
        self.user_themes = crate::plugins::themes(&self.theme_files, &self.plugins, off);
        crate::plugins::set_icons(&self.plugins, off);
    }

    /// Clones a plugin into `plugins/` and loads it, off the UI thread.
    pub(crate) fn install_plugin(&mut self, url: String, cx: &mut Context<Self>) {
        let dir = crate::plugins::dir(&self.settings_path);
        self.plugin_status = Some(Ok(format!("Installing {url}…")));
        self.sync_settings_view(cx);
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move { crate::plugins::install(&dir, &url) }).await;
            let _ = this.update(cx, |w, cx| {
                w.plugin_status = Some(result.map(|name| format!("Installed plugins/{name}")));
                w.reload_plugins(cx);
            });
        })
        .detach();
    }

    /// Downloads the website's catalog (once at a time), off the UI thread.
    pub(crate) fn fetch_catalog(&mut self, cx: &mut Context<Self>) {
        if self.catalog_loading {
            return;
        }
        self.catalog_loading = true;
        let cache = crate::plugins::catalog_cache(&crate::plugins::dir(&self.settings_path));
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move { crate::plugins::fetch_catalog(&cache) }).await;
            let _ = this.update(cx, |w, cx| {
                w.catalog_loading = false;
                w.plugin_catalog = Some(result);
                w.sync_settings_view(cx);
            });
        })
        .detach();
    }

    /// Installs (or updates) a catalog plugin, off the UI thread.
    pub(crate) fn install_from_catalog(&mut self, e: crate::plugins::Entry, cx: &mut Context<Self>) {
        let dir = crate::plugins::dir(&self.settings_path);
        self.plugin_status = Some(Ok(format!("Installing {}…", e.name)));
        self.sync_settings_view(cx);
        cx.spawn(async move |this, cx| {
            let name = e.name.clone();
            let result = cx.background_executor().spawn(async move { crate::plugins::install_entry(&dir, &e) }).await;
            let _ = this.update(cx, |w, cx| {
                w.plugin_status = Some(result.map(|_| format!("Installed {name}")));
                w.reload_plugins(cx);
            });
        })
        .detach();
    }

    /// Reads `plugins/` again (after an install, or Settings → Plugins' Reload), off the UI thread.
    pub(crate) fn reload_plugins(&mut self, cx: &mut Context<Self>) {
        let dir = crate::plugins::dir(&self.settings_path);
        cx.spawn(async move |this, cx| {
            let plugins = cx.background_executor().spawn(async move { crate::plugins::load(&dir) }).await;
            let _ = this.update(cx, |w, cx| w.set_plugins(plugins, cx));
        })
        .detach();
    }

    fn set_plugins(&mut self, plugins: Vec<crate::plugins::Plugin>, cx: &mut Context<Self>) {
        self.plugins = plugins;
        self.sync_plugins();
        self.apply_settings(self.settings.clone(), cx); // the theme may come from a plugin
        self.repaint_all(cx);
        self.sync_settings_view(cx);
    }

    /// Writes settings.json shortly after a change (the latest values; one write at a time), off the UI thread.
    fn save_settings(&mut self, cx: &mut Context<Self>) {
        // What we write is the whole truth now: the old file's problems are gone with it.
        self.settings_notes = if self.settings_broken {
            vec!["settings.json wasn't valid JSON: kept as settings.json.bad-<time>, written fresh".into()]
        } else {
            Vec::new()
        };
        self.settings_notes.extend(self.theme_notes()); // the theme files' problems are still there
        if self.settings_save_pending {
            return;
        }
        self.settings_save_pending = true;
        self._settings_save = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(50)).await;
            let Ok((path, text, broken)) = this.update(cx, |w, _| {
                w.settings_save_pending = false;
                let text = w.settings.to_json();
                w.settings_text = Some(text.clone());
                (w.settings_path.clone(), text, std::mem::take(&mut w.settings_broken))
            }) else {
                return;
            };
            let result = cx.background_executor().spawn(async move { settings::save(&path, &text, broken) }).await;
            if let Err(e) = result {
                eprintln!("dirigent: saving settings failed: {e}");
                let _ = this.update(cx, |w, cx| {
                    w.settings_notes = vec![format!("Couldn't write settings.json: {e}")];
                    w.sync_settings_view(cx);
                    cx.notify();
                });
            }
        }));
    }

    /// Hand edits of settings.json apply live: the watcher pings, the file is read off the UI thread.
    fn watch_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (watcher, pings) = match settings::watch(&self.settings_path) {
            Ok(w) => w,
            Err(e) => return eprintln!("dirigent: settings.json is not watched (edits apply after a restart): {e}"),
        };
        self._settings_watch = Some(watcher);
        let path = self.settings_path.clone();
        self._settings_task = Some(cx.spawn_in(window, async move |this, cx| {
            while pings.recv().await.is_ok() {
                let p = path.clone();
                let (text, (themes, plugins)) = cx
                    .background_executor()
                    .spawn(async move {
                        let themes = crate::theme::load_user(&settings::themes_dir(&p));
                        let plugins = crate::plugins::load(&crate::plugins::dir(&p));
                        (std::fs::read_to_string(p), (themes, plugins))
                    })
                    .await;
                let applied = this.update(cx, |w, cx| {
                    let text = match text {
                        Ok(t) => Some(t),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                        Err(e) => {
                            w.settings_notes = vec![format!("settings.json: {e}")];
                            return cx.notify();
                        }
                    };
                    if text == w.settings_text {
                        return; // our own write
                    }
                    let parsed = match &text {
                        Some(t) => settings::parse(t, &w.settings),
                        None => settings::Parsed { settings: Settings::default(), notes: Vec::new(), broken: false },
                    };
                    crate::perf::event("settings reloaded");
                    w.settings_text = text;
                    w.theme_files = themes;
                    w.plugins = plugins;
                    w.user_themes =
                        crate::plugins::themes(&w.theme_files, &w.plugins, &parsed.settings.plugins_disabled);
                    crate::plugins::set_icons(&w.plugins, &parsed.settings.plugins_disabled);
                    w.settings_notes = parsed.notes;
                    w.settings_notes.extend(crate::theme::notes(&w.user_themes, &parsed.settings.theme));
                    w.settings_broken = parsed.broken;
                    w.apply_settings(parsed.settings, cx);
                });
                if applied.is_err() {
                    return;
                }
            }
        }));
    }

    /// Settings → Projects: a project's defaults as typed there (state file, not settings.json).
    pub(crate) fn set_project_defaults(&mut self, root: &Path, typed: &crate::projects::Typed, cx: &mut Context<Self>) {
        if let Some(p) = self.projects.get_mut(root) {
            p.apply_defaults(typed, &home());
            self.mark_dirty(cx);
            self.sync_settings_view(cx);
        }
    }

    /// Ctrl+= / Ctrl++ (Some(1)), Ctrl+- (Some(-1)), Ctrl+0 (None). Focus in a terminal: its font size setting
    /// (1 px steps, 8–32, Ctrl+0 the default). Anywhere else: the UI zoom, 10 % steps, 50–200 %.
    pub(crate) fn zoom(&mut self, dir: Option<i32>, window: &Window, cx: &mut Context<Self>) {
        crate::perf::event_with(|| format!("zoom {dir:?}"));
        // A shown image zooms itself.
        if let Some(Overlay::File(v)) = &self.overlay
            && v.read(cx).focus_handle(cx).contains_focused(window, cx)
            && v.update(cx, |v, cx| v.zoom_image(dir, cx))
        {
            return;
        }
        if self.terminals().iter().any(|v| v.read(cx).focus_handle(cx).contains_focused(window, cx)) {
            return self.change_settings(|s| s.font_size = s.font_step(dir), cx);
        }
        self.change_settings(|s| s.ui_zoom = s.zoom_step(dir), cx);
    }

    pub(crate) fn settings_open(&self) -> bool {
        matches!(self.overlay, Some(Overlay::Settings(_)))
    }

    /// The Database panel: a table's rows (`table`) or a query editor over the main area.
    pub fn open_db_view(
        &mut self,
        client: crate::db_panel::Shared,
        db: String,
        table: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (m, ws) = (self.metrics.clone(), cx.entity().downgrade());
        let draft = client.project.as_ref().map(|p| self.sql(p).draft).unwrap_or_default();
        // A connection from before a host's session was shown: a write must not look like one there.
        let shown = self.remote.as_ref().filter(|r| r.shown).map_or("", |r| &r.dest);
        let here = client.project.as_ref().is_some_and(|p| p.on.is_empty()) && !shown.is_empty();
        let view = cx.new(|cx| crate::db_panel::TableView::new(client, here, ws, db, table, &draft, &m, cx));
        self.show_overlay(Overlay::Table(view), window, cx);
    }

    /// The Database view's Send to Claude: `text` into the session's Claude prompt, then back to the terminal.
    /// False: it couldn't take it (the status bar says why). `foreign`: a web page wrote some of it, so only into a
    /// program that asked for bracketed paste: in a shell Claude left behind each line would run.
    pub fn send_to_claude(&mut self, text: String, foreign: bool, window: &mut Window, cx: &mut Context<Self>) -> bool {
        // The session behind the view is a host's.
        let host = self.remote.as_ref().filter(|r| r.shown);
        let theirs = host.map(|r| {
            let (tab, view) = r.view.as_ref()?;
            Some((r.sessions.iter().find(|s| s.id == *tab)?.state, view.clone()))
        });
        let state = match &theirs {
            None => self.agent(self.active).state,
            Some(None) => agent::State::NoAgent,
            Some(Some((state, _))) => match state {
                crate::remote::AgentState::None | crate::remote::AgentState::Resumable => agent::State::NoAgent,
                crate::remote::AgentState::NeedsYou => agent::State::NeedsYou,
                _ => agent::State::Ready,
            },
        };
        let why_not = match state {
            agent::State::NoAgent => Some("Start Claude in this session first"),
            agent::State::NeedsYou => Some("Claude is waiting for an answer: reply first"),
            _ => None,
        };
        if let Some(why) = why_not {
            self.flash(why.into(), cx);
            return false;
        }
        let view = match theirs {
            Some(Some((_, view))) => view,
            _ if self.active >= self.tabs.len() => return false,
            _ => self.ensure_spawned(self.active, window, cx),
        };
        if !foreign {
            view.update(cx, |v, cx| v.paste(&text, cx));
        } else if !view.update(cx, |v, cx| v.paste_bracketed(&text, cx)) {
            self.flash("Claude isn't at its prompt in this session".into(), cx);
            return false;
        }
        self.close_overlay(window, cx);
        if self.modal.is_none() {
            self.focus_main(window, cx); // from the browser beside it: Enter is next
        }
        true
    }

    /// Ctrl+Shift+L and the globe: the built-in browser beside the main area (again: hides it, the page stays).
    pub fn toggle_browser(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ws = cx.entity().downgrade();
        let view = self.browser.get_or_insert_with(|| cx.new(|cx| crate::browser::BrowserView::new(ws, cx))).clone();
        let open = !self.browser_open;
        self.browser_open = open;
        self.flush_resize = true; // one relayout, one PTY resize
        if open {
            window.focus(&view.focus_handle(cx), cx);
        } else {
            self.focus_main(window, cx);
        }
        // Deferred: it may be what asked for this.
        cx.defer(move |cx| view.update(cx, |v, cx| v.set_shown(open, cx)));
        self.sync_settings_view(cx); // no Remove while there is a browser
        cx.notify();
    }

    /// The browser's x: its page ends too.
    pub fn close_browser(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.browser_open {
            self.toggle_browser(window, cx);
        }
        self.own_browser.said = None; // it may be about the one that ends
        if let Some(view) = self.browser.take() {
            self.sync_settings_view(cx); // Remove is allowed now
            // Deferred: it asked for this.
            window.defer(cx, move |window, cx| view.update(cx, |v, _| v.forget_pictures(window)));
        }
    }

    /// Its program runs, or may any moment.
    pub fn browser_running(&self) -> bool {
        self.browser.is_some()
    }

    /// Downloads the browser's own program, or a newer one. `quiet`: nobody asked, so a failure isn't shown.
    pub fn download_browser(&mut self, quiet: bool, cx: &mut Context<Self>) {
        use crate::browser_own as own;
        if self.own_browser.running.is_some() || self.own_browser.removing {
            return;
        }
        let progress = Arc::<own::Progress>::default();
        self.own_browser.running = Some(progress.clone());
        self.own_browser.said = None;
        self.own_browser_changed(cx);
        let done = cx.background_executor().spawn({
            let progress = progress.clone();
            async move { (own::download(&own::base(), quiet, &progress), own::installed(&own::base())) }
        });
        // Shows how far it is.
        cx.spawn(async move |this, cx| {
            let running = |w: &mut Self, cx: &mut Context<Self>| {
                w.own_browser_changed(cx);
                w.own_browser.running.is_some()
            };
            while this.update(cx, running).unwrap_or(false) {
                cx.background_executor().timer(Duration::from_millis(250)).await;
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            let (result, installed) = done.await;
            let _ = this.update(cx, |w, cx| {
                w.own_browser.running = None;
                w.own_browser.installed = installed.map(|(v, _)| v);
                w.own_browser.said = match result {
                    Err(e) if quiet => {
                        eprintln!("dirigent: the browser's update: {e}");
                        None
                    }
                    Err(e) => Some((format!("Couldn't download it. {e}"), true)),
                    Ok(Some(v)) if w.browser.as_ref().is_some_and(|b| b.read(cx).running()) => {
                        Some((format!("{} is used from the browser's next start.", own::show(v)), false))
                    }
                    Ok(None) if !quiet && !progress.stop.load(std::sync::atomic::Ordering::Relaxed) => {
                        Some(("This is the newest version.".into(), false))
                    }
                    Ok(_) => None,
                };
                if let Some(view) = &w.browser {
                    view.update(cx, |v, cx| v.downloaded(cx));
                }
                w.own_browser_changed(cx);
            });
        })
        .detach();
    }

    pub fn stop_browser_download(&self) {
        if let Some(p) = &self.own_browser.running {
            p.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    pub fn remove_browser(&mut self, cx: &mut Context<Self>) {
        use crate::browser_own as own;
        if self.browser_running() || self.own_browser.running.is_some() || self.own_browser.removing {
            return;
        }
        self.own_browser.said = None;
        self.own_browser.removing = true;
        self.own_browser_changed(cx);
        let done = cx.background_executor().spawn(async { (own::remove(&own::base()), own::installed(&own::base())) });
        cx.spawn(async move |this, cx| {
            let (result, installed) = done.await;
            let _ = this.update(cx, |w, cx| {
                w.own_browser.installed = installed.map(|(v, _)| v);
                w.own_browser.said = result.err().map(|e| (e, true));
                w.own_browser.removing = false;
                w.own_browser_changed(cx);
            });
        })
        .detach();
    }

    /// `browser_own::controls` are in views of their own, drawn anew only when told.
    fn own_browser_changed(&self, cx: &mut Context<Self>) {
        self.sync_settings_view(cx);
        if let Some(view) = &self.browser {
            view.update(cx, |_, cx| cx.notify());
        }
    }

    /// The browser's notes, into the session's Claude prompt; there they leave the browser's list.
    pub fn send_notes(
        &mut self,
        notes: Vec<crate::browser::Note>,
        details: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ids: Vec<usize> = notes.iter().map(|n| n.id).collect();
        let sent = move |w: &mut Self, cx: &mut Context<Self>| {
            if let Some(view) = &w.browser {
                view.update(cx, |v, cx| v.notes_sent(&ids, cx));
            }
        };
        // A host's Claude can't read a file here: the pictures are sent there, their paths follow the text.
        if let Some(r) = self.remote.as_ref().filter(|r| r.shown) {
            let takes = r.client.as_ref().is_some_and(|c| c.takes_images());
            let with: Vec<String> =
                (1..).zip(&notes).filter(|(_, n)| n.shot.is_some()).map(|(i, _)| i.to_string()).collect();
            let mut text = crate::browser::prompt(&notes, &[], details);
            if takes && !with.is_empty() {
                text.push_str(&format!(
                    "\nScreenshots of {} follow, in this order (if one doesn't fit its element, go by the sizes):\n",
                    with.join(", ")
                ));
            }
            if self.send_to_claude(text, true, window, cx) {
                if takes && !with.is_empty() {
                    self.remote_paste_images(notes.into_iter().filter_map(|n| n.shot).collect(), cx);
                }
                sent(self, cx);
            }
            return;
        }
        let wsl = self.tabs.get(self.active).is_some_and(|t| t.wsl.is_some());
        let saved = cx.background_executor().spawn(async move {
            let nanos = std::time::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_nanos());
            let save = |n: &crate::browser::Note| {
                let path = agent::runtime_dir().join(format!("element-{nanos}-{}.png", n.id));
                agent::write_private(&path, n.shot.as_ref()?).ok()?;
                if wsl { agent::linux_path(&path) } else { Some(path.display().to_string()) }
            };
            let shots: Vec<Option<String>> = notes.iter().map(save).collect();
            crate::browser::prompt(&notes, &shots, details)
        });
        cx.spawn_in(window, async move |this, cx| {
            let text = saved.await;
            let _ = this.update_in(cx, |w, window, cx| {
                if w.send_to_claude(text, true, window, cx) {
                    sent(w, cx);
                }
            });
        })
        .detach();
    }

    /// Ctrl+, and the gear: the Settings page over the main area (again: closes it).
    pub fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.overlay, Some(Overlay::Settings(_))) {
            return self.close_overlay(window, cx);
        }
        let ws = cx.entity().downgrade();
        let view = cx.new(|cx| crate::settings_view::SettingsView::new(ws, cx));
        self.show_overlay(Overlay::Settings(view), window, cx);
    }

    /// After a font size change: new metrics for every terminal and the open diff/preview, then the PTY resize.
    pub(crate) fn refresh_metrics(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.metrics_stale) {
            return;
        }
        // The PTYs follow in this same frame (`schedule_resize` runs right after): one layout and one resize per step,
        // not a second one when the debounce ends.
        self.flush_resize = true;
        // gpui's own rem-based helpers (`.px_2()` …) follow the zoom too.
        window.set_rem_size(gpui::px(16. * crate::theme::zoom())); // unscaled: this is the scaling
        self.metrics = Metrics::new(window, self.settings.font_size, self.settings.line_height);
        let m = self.metrics.clone();
        for view in self.terminals() {
            let m = m.clone();
            view.update(cx, |v, cx| v.set_metrics(m, cx));
        }
        match &self.overlay {
            Some(Overlay::Diff(v)) => v.update(cx, |v, cx| v.set_metrics(&m, cx)),
            Some(Overlay::File(v)) => v.update(cx, |v, cx| v.set_metrics(&m, cx)),
            Some(Overlay::Table(v)) => v.update(cx, |v, cx| v.set_metrics(&m, cx)),
            Some(Overlay::Settings(v)) => v.update(cx, |_, cx| cx.notify()),
            Some(Overlay::Terminal(..)) | None => {} // terminals: above
        }
        if let Some(v) = &self.browser {
            v.update(cx, |_, cx| cx.notify());
        }
        for e in self.remote.iter().chain(&self.parked).filter_map(|r| r.edit.clone()) {
            e.update(cx, |v, cx| v.set_metrics(&m, cx));
        }
        // Cached views replay their last frame until notified: every one of them lays out again, once.
        self.git_panel.update(cx, |_, cx| cx.notify());
        self.files_panel.update(cx, |_, cx| cx.notify());
        self.search_panel.update(cx, |p, cx| p.set_metrics(&m, cx));
        self.db_panel.update(cx, |_, cx| cx.notify());
        for b in self.commit_boxes.values() {
            b.update(cx, |_, cx| cx.notify());
        }
    }

    /// A theme switch: every cached view (they replay their last frame until notified) renders once more.
    fn repaint_all(&mut self, cx: &mut Context<Self>) {
        for view in self.terminals() {
            view.update(cx, |_, cx| cx.notify());
        }
        match &self.overlay {
            Some(Overlay::Diff(v)) => v.update(cx, |_, cx| cx.notify()),
            Some(Overlay::File(v)) => v.update(cx, |_, cx| cx.notify()),
            Some(Overlay::Table(v)) => v.update(cx, |_, cx| cx.notify()),
            Some(Overlay::Settings(v)) => v.update(cx, |_, cx| cx.notify()),
            Some(Overlay::Terminal(..)) | None => {}
        }
        if let Some(v) = &self.browser {
            v.update(cx, |_, cx| cx.notify());
        }
        for e in self.remote.iter().chain(&self.parked).filter_map(|r| r.edit.clone()) {
            e.update(cx, |_, cx| cx.notify());
        }
        self.git_panel.update(cx, |_, cx| cx.notify());
        self.files_panel.update(cx, |_, cx| cx.notify());
        self.search_panel.update(cx, |_, cx| cx.notify());
        self.db_panel.update(cx, |_, cx| cx.notify());
        for b in self.commit_boxes.values() {
            b.update(cx, |_, cx| cx.notify());
        }
        cx.notify();
    }

    /// Hands the mode, split style, engine and the (settled) main-area width to the open diff; it re-renders only if
    /// one of them changed.
    fn sync_diff_mode(&self, cx: &mut Context<Self>) {
        if let Some(Overlay::Diff(v)) = &self.overlay {
            let narrow = self.applied.cols < git_panel::MIN_SPLIT_COLS;
            let (mode, style, engine) = (self.settings.diff_mode, self.settings.split_style, self.settings.diff_engine);
            v.update(cx, |v, cx| v.set_mode(mode, style, engine, narrow, cx));
        }
    }

    /// Opens a file's preview over the terminal; with `toggle`, the open one closes instead.
    pub(crate) fn open_file(&mut self, path: PathBuf, toggle: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(Overlay::File(f)) = &self.overlay
            && f.read(cx).path == path
        {
            if toggle {
                self.close_overlay(window, cx);
            }
            return;
        }
        let tab = self.tabs.get(self.active);
        let repo = match tab.map(|t| &t.repo) {
            Some(TabRepo::Repo(root)) if git::path_under(&path, root) => Some(root.clone()),
            _ => None,
        };
        let base = tab.and_then(Self::tree_root).filter(|r| git::path_under(&path, r));
        // Already in a tab: show that one (its scroll position and cursor kept).
        if let Some(view) = tab.and_then(|t| t.files.iter().find(|f| f.read(cx).path == path)).cloned() {
            self.show_overlay(Overlay::File(view), window, cx);
            return;
        }
        // Its tab is added once the preview really switches (the unsaved-edits dialog may be cancelled).
        let view = self.new_file_view(path, repo, base, cx);
        self.show_overlay(Overlay::File(view), window, cx);
    }

    fn new_file_view(
        &self,
        path: PathBuf,
        repo: Option<PathBuf>,
        base: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) -> Entity<FileView> {
        let ws = cx.entity().downgrade();
        let m = self.metrics.clone();
        cx.new(|cx| FileView::new(path, repo, base, &m, ws, cx))
    }

    /// Puts a file view about to be shown into the active session's tabs, right after the shown one (else last).
    fn add_file_tab(&mut self, view: &Entity<FileView>, after: Option<EntityId>) {
        let Some(tab) = self.tabs.get_mut(self.active) else { return };
        if tab.files.iter().any(|f| f == view) {
            return;
        }
        let at =
            after.and_then(|id| tab.files.iter().position(|f| f.entity_id() == id)).map_or(tab.files.len(), |i| i + 1);
        tab.files.insert(at, view.clone());
    }

    /// The file tabs of the active session (the bar above the preview).
    pub(super) fn file_tabs(&self) -> &[Entity<FileView>] {
        self.tabs.get(self.active).map_or(&[], |t| &t.files)
    }

    /// A file tab clicked: show it.
    pub(super) fn show_file_tab(&mut self, view: Entity<FileView>, window: &mut Window, cx: &mut Context<Self>) {
        // Not after its x closed it (that click may reach the tab too).
        if matches!(&self.overlay, Some(Overlay::File(f)) if *f == view) || !self.file_tabs().contains(&view) {
            return;
        }
        self.show_overlay(Overlay::File(view), window, cx);
    }

    /// Ctrl+W, the tab's x or a middle click: closes a file tab (asking first while it has unsaved edits). The
    /// shown one gives way to its right neighbour (else its left one); the last one closes the preview.
    pub fn close_file(&mut self, id: EntityId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(i) = self.tabs.get(self.active).and_then(|t| t.files.iter().position(|f| f.entity_id() == id)) else {
            return;
        };
        let shown = matches!(&self.overlay, Some(Overlay::File(f)) if f.entity_id() == id);
        if self.unsaved(Leave::CloseFile(id), window, cx) {
            return;
        }
        let files = &mut self.tabs[self.active].files;
        files.remove(i);
        if !shown {
            cx.notify();
            return;
        }
        match files.get(i).or_else(|| i.checked_sub(1).and_then(|j| files.get(j))).cloned() {
            Some(next) => self.show_overlay(Overlay::File(next), window, cx),
            None => self.close_overlay(window, cx),
        }
    }

    fn show_overlay(&mut self, overlay: Overlay, window: &mut Window, cx: &mut Context<Self>) {
        if self.unsaved(Leave::Show(overlay.clone()), window, cx) {
            return;
        }
        if self.overlay.is_none() {
            for term in self.screen_terminals() {
                term.read(cx).session.set_visible(false); // not on screen: wakes only for the unread flip
            }
        }
        let before = match &self.overlay {
            Some(Overlay::File(f)) => Some(f.entity_id()),
            _ => None,
        };
        if let Overlay::File(f) = &overlay {
            self.add_file_tab(f, before);
        }
        self.drop_overlay();
        let focus = match &overlay {
            Overlay::Diff(v) => v.focus_handle(cx),
            Overlay::File(v) => v.focus_handle(cx),
            Overlay::Table(v) => v.focus_handle(cx),
            Overlay::Settings(v) => v.focus_handle(cx),
            Overlay::Terminal(v, session) => {
                session.set_visible(true);
                v.update(cx, |_, cx| cx.notify());
                v.focus_handle(cx)
            }
        };
        self.overlay = Some(overlay);
        self.overlay_seen = self.overlay_repo(cx).map_or(0, |r| self.repos.refreshes(&r));
        self.load_overlay(cx);
        window.focus(&focus, cx);
        self.sync_panel(cx);
        cx.notify();
    }

    /// The repo whose refreshes re-read the open overlay.
    fn overlay_repo(&self, cx: &gpui::App) -> Option<PathBuf> {
        match self.overlay.as_ref()? {
            Overlay::Diff(d) => Some(d.read(cx).root.clone()),
            Overlay::File(f) => f.read(cx).repo.clone(),
            Overlay::Settings(_) | Overlay::Table(_) | Overlay::Terminal(..) => None,
        }
    }

    /// Ctrl+Shift+H: the find bar of the active session (a diff, preview or Settings over it closes first).
    pub fn find_in_terminal(&mut self, query: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        if self.unsaved(Leave::FindInTerminal(query.clone()), window, cx) {
            return;
        }
        if self.overlay.is_some() {
            self.close_overlay(window, cx);
        }
        if let Some(view) = self.tabs.get(self.active).and_then(|t| t.view.clone()) {
            view.update(cx, |v, cx| v.open_find(query, window, cx));
        }
    }

    /// Esc in a diff or preview: back to the terminal.
    pub fn close_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.unsaved(Leave::CloseOverlay, window, cx) || !self.drop_overlay() {
            return;
        }
        for term in self.screen_terminals() {
            term.read(cx).session.set_visible(true);
            term.update(cx, |_, cx| cx.notify());
        }
        if self.modal.is_none()
            && let Some(view) = self.tabs.get(self.active).and_then(|t| t.view.clone())
        {
            window.focus(&view.read(cx).focus_handle(cx), cx);
        }
        self.sync_panel(cx);
        cx.notify();
    }

    /// The title bar's close button: asks first while the editor has unsaved edits (true: asked, don't close).
    pub fn ask_before_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.unsaved(Leave::Quit, window, cx)
    }

    /// The editors whose unsaved edits `leave` would lose. A host's file stays open behind the local ones.
    fn unsaved_files(&self, leave: &Leave, cx: &gpui::App) -> Vec<Entity<FileView>> {
        let here = match &self.overlay {
            Some(Overlay::File(f)) => match leave {
                Leave::Host(_) => None,
                Leave::CloseFile(id) if *id != f.entity_id() => None,
                _ => Some(f),
            },
            _ => None,
        };
        let (front, parked) = match leave {
            Leave::Quit | Leave::Update(..) => (self.remote.as_ref(), &self.parked[..]),
            Leave::Host(_) => (self.remote.as_ref(), &[][..]),
            _ => (None, &[][..]),
        };
        let there = front.into_iter().chain(parked).filter_map(|r| r.edit.as_ref());
        // File tabs behind a host's session keep their edits, with no overlay.
        let hidden = self.tabs.iter().flat_map(|t| t.files.iter().map(move |f| (t.id, f))).filter(|(tab, f)| {
            Some(*f) != here
                && match leave {
                    Leave::Quit | Leave::Update(..) => true,
                    Leave::CloseTab(id) => id == tab,
                    Leave::CloseFile(id) => *id == f.entity_id(),
                    _ => false,
                }
        });
        let all = here.into_iter().chain(hidden.map(|(_, f)| f)).chain(there);
        all.filter(|f| f.read(cx).dirty()).cloned().collect()
    }

    /// The open editor has unsaved edits: asks whether to discard them (then does `leave`) and returns true.
    fn unsaved(&mut self, leave: Leave, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let files = self.unsaved_files(&leave, cx);
        if files.is_empty() {
            return false;
        }
        let name = |f: &Entity<FileView>| {
            f.read(cx).path.file_name().map_or(String::new(), |n| n.to_string_lossy().into_owned())
        };
        let name = files.iter().map(name).collect::<Vec<_>>().join(" and ");
        self.modal = Some(Modal::Confirm {
            title: format!("Discard unsaved changes to {name}?"),
            body: crate::keys::sub("Your edits aren't saved. Cancel, then Ctrl+S in the editor keeps them.").into(),
            files: Vec::new(),
            ok: "Discard changes",
            danger: true,
            then: Then::Leave(leave),
        });
        window.focus(&self.focus, cx);
        window.activate_window();
        cx.notify();
        true
    }

    /// The confirm dialog said discard: drop the editor's edits and do what was asked.
    fn leave(&mut self, leave: Leave, window: &mut Window, cx: &mut Context<Self>) {
        let discarded = self.unsaved_files(&leave, cx);
        for f in &discarded {
            f.update(cx, |f, _| f.forget_edits());
        }
        // Their buffers hold the discarded text.
        if let (Leave::Host(_) | Leave::Update(..), Some(r)) = (&leave, &mut self.remote) {
            r.close_file();
        }
        if let Leave::Update(..) = leave {
            self.parked.iter_mut().for_each(|r| r.close_file());
        }
        match leave {
            Leave::CloseOverlay => self.close_overlay(window, cx),
            Leave::Show(o) => self.show_overlay(o, window, cx),
            Leave::Activate(id) => {
                if let Some(i) = self.tab_idx(id) {
                    self.activate(i, window, cx);
                }
            }
            Leave::CloseTab(id) => {
                if let Some(i) = self.tab_idx(id) {
                    self.close_overlay(window, cx); // the worktree's dialog can still be cancelled
                    self.close_now(i, window, cx);
                }
            }
            Leave::CloseFile(id) => self.close_file(id, window, cx),
            Leave::FindInTerminal(q) => self.find_in_terminal(q, window, cx),
            Leave::Host(then) => then(self, window, cx),
            Leave::Quit => cx.quit(),
            Leave::Update(v, file) => {
                self.close_overlay(window, cx); // still here if installing fails
                self.focus_main(window, cx);
                self.finish_update(v, file, cx);
            }
        }
        // Its buffer still holds the discarded text: a tab still open gets a fresh view, read again when shown.
        for f in discarded.iter().filter(|f| f.read(cx).host.is_none()).collect::<Vec<_>>() {
            self.renew_file_tab(f, cx);
        }
    }

    /// Replaces a file tab's view with a new one of the same file (in whichever session has it).
    fn renew_file_tab(&mut self, old: &Entity<FileView>, cx: &mut Context<Self>) {
        let (path, repo, base) = old.read(cx).origin();
        let fresh = self.new_file_view(path, repo, base, cx);
        for t in &mut self.tabs {
            if let Some(slot) = t.files.iter_mut().find(|f| *f == old) {
                *slot = fresh;
                return;
            }
        }
    }

    /// Forgets the overlay and cancels its read; returns whether one was open.
    fn drop_overlay(&mut self) -> bool {
        self.overlay_gen.fetch_add(1, Ordering::Relaxed);
        self.overlay_cancel.store(1, Ordering::Relaxed);
        self._overlay_task = None;
        if let Some(Overlay::Terminal(_, session)) = &self.overlay {
            session.set_visible(false); // not on screen: wakes only for the unread flip
        }
        if matches!(self.modal, Some(Modal::Comment { .. })) {
            self.modal = None; // its field was in this diff (unsaved text goes, like Esc)
        }
        self.overlay.take().is_some()
    }

    /// (Re-)reads the open diff or file off the UI thread.
    pub(crate) fn load_overlay(&mut self, cx: &mut Context<Self>) {
        let generation = self.overlay_gen.fetch_add(1, Ordering::Relaxed) + 1;
        let (current, current2) = (self.overlay_gen.clone(), self.overlay_gen.clone());
        self.overlay_cancel.store(1, Ordering::Relaxed);
        self.overlay_cancel = Default::default();
        let (cancel, cache) = (self.overlay_cancel.clone(), self.syntax_cache.clone());
        match self.overlay.clone() {
            None | Some(Overlay::Settings(_) | Overlay::Table(_) | Overlay::Terminal(..)) => {}
            Some(Overlay::Diff(view)) => {
                let (root, old, prev, settled) = {
                    let v = view.read(cx);
                    (v.root.clone(), v.file.clone(), v.layout(), v.structure_settled())
                };
                let Some(repo) = self.repos.repo(&root).cloned() else { return };
                let file = self
                    .repos
                    .status(&root)
                    .and_then(|s| s.files.iter().find(|f| f.path == old.path).cloned())
                    .unwrap_or(old);
                // An image: its two versions instead of a text diff.
                if crate::files_panel::image_format(Path::new(&file.path)).is_some() {
                    self._overlay_task = Some(cx.spawn(async move |_, cx| {
                        let f = file.clone();
                        let (before, after) = cx
                            .background_executor()
                            .spawn(async move { crate::git_panel::image_versions(&repo, &f) })
                            .await;
                        if current2.load(Ordering::Relaxed) != generation {
                            return;
                        }
                        view.update(cx, |v, cx| v.set_images(before, after, file, cx));
                    }));
                    return;
                }
                let read_file = file.clone();
                let syn_file = file.clone();
                let syn_repo = repo.clone();
                let structural_cache = self.structural_cache.clone();
                let cancel2 = cancel.clone();
                let anchor_root = root.clone();
                self._overlay_task = Some(cx.spawn(async move |this, cx| {
                    let started = Instant::now();
                    let lines = cx
                        .background_executor()
                        .spawn(async move {
                            let diff = git::diff(&repo, &read_file, || current.load(Ordering::Relaxed) != generation)?;
                            // Same diff as shown: keep its layout (no work, and the view sees no change).
                            let hash = git::layout::hash(&diff);
                            let (layout, took) = match prev.filter(|p| p.hash == hash) {
                                Some(prev) => (prev, None),
                                None => {
                                    let t = Instant::now();
                                    (Arc::new(git::layout::layout(&diff)), Some(t.elapsed()))
                                }
                            };
                            // What each hunk has staged/unstaged (re-read every time: staging doesn't change the
                            // HEAD→worktree diff itself).
                            let rows: Vec<(u32, git::write::Span)> = layout
                                .lines
                                .iter()
                                .enumerate()
                                .filter_map(|(i, l)| Some((i as u32, l.span?)))
                                .collect();
                            let spans: Vec<_> = rows.iter().map(|r| r.1).collect();
                            let states = git::write::hunk_state(&repo, &read_file, &spans);
                            let hunks: HashMap<u32, (bool, bool)> = rows.iter().map(|r| r.0).zip(states).collect();
                            Some((layout, took, Arc::new(hunks)))
                        })
                        .await;
                    if current2.load(Ordering::Relaxed) != generation {
                        return; // a newer read or a close happened meanwhile
                    }
                    crate::perf::event_with(|| match &lines {
                        Some((l, Some(took), _)) => format!(
                            "diff read: {} lines in {:.1} ms (layout {:.1} ms)",
                            l.lines.len(),
                            started.elapsed().as_secs_f64() * 1e3,
                            took.as_secs_f64() * 1e3
                        ),
                        Some((_, None, _)) => "diff read: unchanged, layout reused".into(),
                        None => "diff read failed".into(),
                    });
                    let reused = matches!(lines, Some((_, None, _)));
                    let base = lines.as_ref().map(|(l, _, _)| l.clone());
                    let hunks = lines.as_ref().map(|(_, _, h)| h.clone()).unwrap_or_default();
                    view.update(cx, |v, cx| {
                        v.set_hunks(hunks, cx);
                        v.set_layout(base.clone(), file.clone(), cx)
                    });
                    if let Some(l) = &base {
                        let _ = this.update(cx, |w, cx| w.reanchor(&anchor_root, &file.path, l, cx));
                    }
                    let Some(base) = base.filter(|_| !syntax_off()) else { return };
                    if reused && settled && base.colored {
                        return; // colors and the structural diff of this exact diff are shown already
                    }
                    // Second pass: syntax colors (both sides parsed as whole files), then one more publish.
                    let started = Instant::now();
                    let (base, colored, sides) = cx
                        .background_executor()
                        .spawn(async move {
                            match diff_syntax::color_diff(&base, &syn_repo, &syn_file, &cache, &cancel) {
                                Some((colored, sides)) => {
                                    let colored = colored.filter(|_| !base.colored).map(Arc::new);
                                    (base, colored, Some(sides))
                                }
                                None => (base, None, None),
                            }
                        })
                        .await;
                    if current2.load(Ordering::Relaxed) != generation {
                        return;
                    }
                    if let Some(colored) = &colored {
                        crate::perf::event_with(|| {
                            format!("diff syntax: colored in {:.1} ms", started.elapsed().as_secs_f64() * 1e3)
                        });
                        view.update(cx, |v, cx| v.set_layout(Some(colored.clone()), file.clone(), cx));
                    }
                    // Third pass: the structural diff from the same trees.
                    let base = colored.unwrap_or(base);
                    let started = Instant::now();
                    let structural = cx
                        .background_executor()
                        .spawn(async move {
                            let sides = sides.ok_or(syntax::structural::Fail::Unsupported)?;
                            diff_syntax::structure(&base, &sides, &structural_cache, &cancel2).map(Arc::new)
                        })
                        .await;
                    if current2.load(Ordering::Relaxed) != generation
                        || structural.as_ref().err() == Some(&syntax::structural::Fail::Cancelled)
                    {
                        return;
                    }
                    crate::perf::event_with(|| {
                        let what = match &structural {
                            Ok(_) => "ok".to_string(),
                            Err(e) => format!("{e:?}"),
                        };
                        format!("diff structural: {what} in {:.1} ms", started.elapsed().as_secs_f64() * 1e3)
                    });
                    view.update(cx, |v, cx| v.set_structural(structural, cx));
                }));
            }
            Some(Overlay::File(view)) => {
                let (path, repo, editing, source) = {
                    let v = view.read(cx);
                    (v.path.clone(), v.repo.clone(), v.editable(), v.source)
                };
                let change = repo.as_ref().and_then(|root| {
                    let rel = path.strip_prefix(root).ok()?.to_str()?.to_string();
                    self.repos.status(root)?.files.iter().find(|f| f.path == rel).cloned()
                });
                if editing {
                    // The editor watches its file itself; a repo refresh only brings the git status.
                    view.update(cx, |v, cx| v.set_change(change, cx));
                    return;
                }
                self._overlay_task = Some(cx.spawn(async move |_, cx| {
                    let started = Instant::now();
                    let lang = syntax::detect(&path);
                    let read = cx.background_executor().spawn(async move { Loaded::read(&path, source).ok() }).await;
                    if current2.load(Ordering::Relaxed) != generation {
                        return;
                    }
                    crate::perf::event_with(|| format!("file read in {:.1} ms", started.elapsed().as_secs_f64() * 1e3));
                    let raw = match read {
                        Some(Loaded::Edit { rope, format, hash }) => {
                            view.update(cx, |v, cx| v.open_editor(rope, format, hash, change, cx));
                            return;
                        }
                        Some(Loaded::View { content, raw, why }) => {
                            view.update(cx, |v, cx| v.set_content(Some(content), Some(why), change, cx));
                            raw
                        }
                        None => {
                            view.update(cx, |v, cx| v.set_content(None, None, change, cx));
                            None
                        }
                    };
                    let (Some(lang), Some(raw), false) = (lang, raw, syntax_off()) else { return };
                    let started = Instant::now();
                    let colors = cx
                        .background_executor()
                        .spawn(async move { cache.get(lang, &raw, &cancel).ok().map(|h| Content::colors(&raw, &h)) })
                        .await;
                    if current2.load(Ordering::Relaxed) != generation {
                        return;
                    }
                    crate::perf::event_with(|| {
                        format!(
                            "file syntax: {} in {:.1} ms",
                            if colors.is_some() { "colored" } else { "plain" },
                            started.elapsed().as_secs_f64() * 1e3
                        )
                    });
                    if let Some(colors) = colors {
                        view.update(cx, |v, cx| v.set_colors(colors, cx));
                    }
                }));
            }
        }
    }
}

/// File tree: listings (shared cache), per-tab expanded state, watching, the Files tab.
impl Workspace {
    /// The tree's root for a tab: its repo root, else its cwd (None while the repo is being resolved).
    fn tree_root(t: &Tab) -> Option<PathBuf> {
        match &t.repo {
            TabRepo::Repo(root) => Some(root.clone()),
            TabRepo::NotRepo | TabRepo::GitMissing => Some(if t.dir_missing { home() } else { t.cwd.clone() }),
            TabRepo::Unknown | TabRepo::Pending => None,
        }
    }

    /// Brings listings and watches in line with what the spawned tabs' trees show: lists missing directories,
    /// evicts unused ones, and watches the shown directories no repo watcher covers (outside repos, ignored ones).
    fn sync_tree_wants(&mut self, cx: &mut Context<Self>) {
        let mut wanted: HashSet<PathBuf> = HashSet::new();
        let mut watch: HashMap<PathBuf, bool> = HashMap::new();
        for t in self.tabs.iter().filter(|t| t.view.is_some()) {
            let Some(root) = Self::tree_root(t) else { continue };
            let dirs = file_tree::wanted(&root, &t.tree, &self.tree_cache);
            if !matches!(t.repo, TabRepo::Repo(_)) {
                for d in &dirs {
                    watch.entry(d.clone()).or_insert(false);
                }
            } else if git::wsl::of(&root).is_none() {
                let ignored = file_tree::ignored_dirs(&dirs, &self.tree_cache);
                for d in &ignored {
                    if !cfg!(windows) {
                        watch.entry(d.clone()).or_insert(false);
                    } else if d.parent().is_none_or(|p| !ignored.contains(p)) {
                        watch.insert(d.clone(), true); // one watch, on the topmost (`DirWatcher::watch_all`)
                    }
                }
            }
            wanted.extend(dirs);
        }
        let before = self.tree_cache.len();
        self.tree_cache.retain(|d, _| wanted.contains(d));
        if self.tree_cache.len() != before {
            self.tree_rows = None;
        }
        self.tree_pending.retain(|d, _| wanted.contains(d));
        let missing: Vec<PathBuf> = wanted
            .into_iter()
            .filter(|d| !self.tree_cache.contains_key(d) && !self.tree_pending.contains_key(d))
            .collect();
        for d in missing {
            self.request_listing(d, cx);
        }
        if let Some(dw) = &self.dir_watcher {
            for (d, _) in self.dir_watched.iter().filter(|(d, all)| watch.get(*d) != Some(all)) {
                dw.unwatch(d);
            }
            for (d, all) in watch.iter().filter(|(d, all)| self.dir_watched.get(*d) != Some(all)) {
                if *all {
                    dw.watch_all(d);
                } else {
                    dw.watch(d);
                }
            }
        }
        self.dir_watched = watch;
    }

    /// Lists one directory off the UI thread; only the newest request per directory applies.
    fn request_listing(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        self.tree_req += 1;
        let id = self.tree_req;
        self.tree_pending.insert(dir.clone(), id);
        cx.spawn(async move |this, cx| {
            let started = Instant::now();
            let d = dir.clone();
            let result = cx.background_executor().spawn(async move { git::list_dir(&d) }).await;
            let _ = this.update(cx, |w, cx| {
                if w.tree_pending.get(&dir) != Some(&id) {
                    return; // superseded, or no longer shown
                }
                crate::perf::event_with(|| {
                    format!(
                        "listed {} ({} entries) in {:.1} ms",
                        dir.display(),
                        result.as_ref().map_or(0, |l| l.entries.len()),
                        started.elapsed().as_secs_f64() * 1e3
                    )
                });
                if w.apply_listing(dir, result, cx) {
                    w.tree_rows = None;
                    w.sync_files(false, cx);
                }
            });
        })
        .detach();
    }

    /// Stores what the newest request for `dir` read; true when the tree changed.
    fn apply_listing(&mut self, dir: PathBuf, result: std::io::Result<git::Listing>, cx: &mut Context<Self>) -> bool {
        self.tree_pending.remove(&dir);
        match result {
            Ok(listing) => {
                if self.tree_cache.get(&dir).is_some_and(|l| **l == listing) {
                    return false;
                }
                self.tree_cache.insert(dir, Arc::new(listing));
            }
            // Deleted: gone from the tree, but open again if it comes back (a build recreating `dist/`).
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound && file_tree::remove_gone(&dir, &mut self.tree_cache) =>
            {
                self.tree_cache.remove(&dir);
            }
            Err(_) => {
                // Unreadable, or a saved expanded dir that no longer exists: forget it everywhere.
                let had = self.tree_cache.remove(&dir).is_some();
                let mut forgot = false;
                for t in &mut self.tabs {
                    forgot |= t.tree.expanded.remove(&dir);
                }
                if forgot {
                    self.mark_dirty(cx);
                }
                // Nothing new: a deleted root would be asked for again forever.
                return had || forgot;
            }
        }
        true
    }

    /// Lists every shown directory of a repo again, one run per repo at a time (in WSL this happens after each agent
    /// step: slow listings must not pile up).
    fn relist_tree(&mut self, root: PathBuf, cx: &mut Context<Self>) {
        if let Some(again) = self.tree_relists.get_mut(&root) {
            *again = true;
            return;
        }
        // A first listing still on its way may have read the state before the change.
        let first: Vec<PathBuf> = self
            .tree_pending
            .keys()
            .filter(|d| d.starts_with(&root) && !self.tree_cache.contains_key(*d))
            .cloned()
            .collect();
        for d in first {
            self.request_listing(d, cx);
        }
        let dirs: Vec<PathBuf> = self.tree_cache.keys().filter(|d| d.starts_with(&root)).cloned().collect();
        if dirs.is_empty() {
            return;
        }
        self.tree_relists.insert(root.clone(), false);
        self.tree_req += 1;
        let id = self.tree_req;
        self.tree_pending.extend(dirs.iter().map(|d| (d.clone(), id)));
        cx.spawn(async move |this, cx| {
            let started = Instant::now();
            let mut listed = cx.background_executor().spawn(async move { git::list_dirs(&dirs) }).await;
            // Children first: a deleted one is taken out of its parent's listing, which must still be there.
            listed.sort_by(|a, b| b.0.cmp(&a.0));
            let _ = this.update(cx, |w, cx| {
                crate::perf::event_with(|| {
                    format!(
                        "listed {} again ({} dirs) in {:.1} ms",
                        root.display(),
                        listed.len(),
                        started.elapsed().as_secs_f64() * 1e3
                    )
                });
                // The whole repo unreadable (its distro is shutting down): keep the tree and what's expanded.
                let unreadable = listed.iter().any(|(d, l)| *d == root && l.is_err());
                let mut changed = false;
                for (dir, result) in listed {
                    // A newer request (the directory was opened meanwhile) wins.
                    if w.tree_pending.get(&dir) != Some(&id) {
                        continue;
                    }
                    if unreadable {
                        w.tree_pending.remove(&dir);
                    } else {
                        changed |= w.apply_listing(dir, result, cx);
                    }
                }
                if changed {
                    w.tree_rows = None;
                    w.sync_files(false, cx);
                }
                if w.tree_relists.remove(&root) == Some(true) {
                    w.relist_tree(root, cx);
                }
            });
        })
        .detach();
    }

    /// Watchers reported changed directories: re-list the ones some tree shows.
    fn tree_dirs_changed(&mut self, cx: &mut Context<Self>) {
        // In this order: watchers store a relist before its directories.
        let dirty = self.repos.take_dirty_dirs();
        let relist = self.repos.take_relist();
        let relisted = |d: &Path| relist.iter().any(|r| d.starts_with(r));
        // A directory deleted and created again has lost its watch; only its parent's listing tells.
        if let Some(dw) = &self.dir_watcher {
            let lost = |d: &&PathBuf| relisted(d) || d.parent().is_some_and(|p| dirty.contains(p));
            self.dir_watched.keys().filter(lost).for_each(|d| dw.rewatch(d));
        }
        let mut list: HashSet<PathBuf> = HashSet::new();
        for d in dirty.iter().filter(|d| !relisted(d)) {
            if self.dir_watched.get(d) == Some(&true) {
                // One watch for everything below: it was recreated, or its events were lost.
                list.extend(self.tree_cache.keys().filter(|c| c.starts_with(d)).cloned());
            } else if self.tree_cache.contains_key(d) {
                list.insert(d.clone());
            }
        }
        for d in list {
            self.request_listing(d, cx);
        }
        for root in relist {
            self.relist_tree(root, cx);
        }
    }

    /// Pushes the active tab's tree into the Files panel; rows are rebuilt only after something invalidated them.
    fn sync_files(&mut self, reveal: bool, cx: &mut Context<Self>) {
        self.sync_tree_wants(cx);
        let Some(t) = self.tabs.get(self.active) else {
            self.files_panel.update(cx, |p, cx| p.set(TreeData::default(), false, cx));
            return;
        };
        let root = Self::tree_root(t);
        let rows = match (&root, &self.tree_rows) {
            (Some(r), Some((rr, rows))) if rr == r => rows.clone(),
            (Some(r), _) => {
                let started = Instant::now();
                let rows = Arc::new(file_tree::flatten(r, &t.tree, &self.tree_cache, self.show_ignored));
                crate::perf::event_with(|| {
                    format!("tree flatten: {} rows in {:.2} ms", rows.len(), started.elapsed().as_secs_f64() * 1e3)
                });
                self.tree_rows = Some((r.clone(), rows.clone()));
                rows
            }
            (None, _) => Arc::default(),
        };
        let marks = match &t.repo {
            TabRepo::Repo(r) => match self.repos.status(r) {
                Some(st) => {
                    let key = (r.clone(), Arc::as_ptr(&st) as usize);
                    match &self.tree_marks {
                        Some((k, m)) if *k == key => m.clone(),
                        _ => {
                            let m = Arc::new(file_tree::marks(r, &st));
                            self.tree_marks = Some((key, m.clone()));
                            m
                        }
                    }
                }
                None => Arc::default(),
            },
            _ => Arc::default(),
        };
        let open = match &self.overlay {
            Some(Overlay::File(f)) => Some(f.read(cx).path.clone()),
            _ => None,
        };
        let data = TreeData {
            loading: root.as_ref().is_some_and(|r| !self.tree_cache.contains_key(r)),
            root,
            rows,
            marks,
            agent: self.tracker.view(t.id as u32),
            selected: t.tree.selected.clone(),
            open,
            show_ignored: self.show_ignored,
        };
        self.files_panel.update(cx, |p, cx| p.set(data, reveal, cx));
        self.sync_db(cx);
    }

    fn change_tree(&mut self, f: impl FnOnce(&mut file_tree::TreeState), cx: &mut Context<Self>) {
        let Some(t) = self.tabs.get_mut(self.active) else { return };
        let before = t.tree.expanded.len();
        f(&mut t.tree);
        if t.tree.expanded.len() != before {
            self.tree_rows = None;
            self.mark_dirty(cx);
        }
    }

    /// Keyboard in the Files panel.
    pub fn tree_key(&mut self, key: file_tree::Key, window: &mut Window, cx: &mut Context<Self>) {
        let action = {
            let Some(t) = self.tabs.get(self.active) else { return };
            let rows = self.tree_rows.as_ref().map(|(_, r)| r.clone()).unwrap_or_default();
            file_tree::key(&rows, t.tree.selected.as_deref(), key)
        };
        self.tree_action(action, window, cx);
    }

    fn tree_action(&mut self, action: file_tree::Action, window: &mut Window, cx: &mut Context<Self>) {
        use file_tree::Action;
        match action {
            Action::None => return,
            Action::Select(p) => self.change_tree(|t| t.selected = Some(p), cx),
            Action::Expand(p) => {
                self.change_tree(
                    |t| {
                        t.expanded.insert(p.clone());
                    },
                    cx,
                );
                self.request_listing(p, cx); // fresh on every expand (one inside WSL is never watched)
            }
            Action::Collapse(p) => self.change_tree(
                |t| {
                    t.expanded.remove(&p);
                },
                cx,
            ),
            Action::Open(p) => {
                let focus = self.files_panel.focus_handle(cx);
                self.open_file(p, false, window, cx);
                window.focus(&focus, cx); // keep navigating the tree; Esc there goes to the preview's terminal
            }
        }
        self.sync_files(true, cx);
    }

    /// Mouse in the Files panel: select; a directory toggles, a file opens (the open one closes).
    pub fn tree_click(&mut self, path: PathBuf, is_dir: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.change_tree(|t| t.selected = Some(path.clone()), cx);
        let expanded = self.tabs.get(self.active).is_some_and(|t| t.tree.expanded.contains(&path));
        match (is_dir, expanded) {
            (true, true) => self.tree_action(file_tree::Action::Collapse(path), window, cx),
            (true, false) => self.tree_action(file_tree::Action::Expand(path), window, cx),
            (false, _) => {
                self.open_file(path, true, window, cx);
                self.sync_files(false, cx);
            }
        }
    }

    /// The Files header's chevron, like VS Code's collapse all: with any folder open, every folder closes; with
    /// none open, every folder that isn't ignored opens (listed off the UI thread, up to `EXPAND_ALL_MAX`).
    pub fn toggle_tree_all(&mut self, cx: &mut Context<Self>) {
        let Some(t) = self.tabs.get_mut(self.active) else { return };
        let Some(root) = Self::tree_root(t) else { return };
        let any_open = self.tree_rows.as_ref().is_some_and(|(r, rows)| *r == root && rows.iter().any(|r| r.expanded));
        if any_open {
            self._expand_all = None;
            if file_tree::collapse_all(&root, &mut t.tree) {
                self.tree_rows = None;
                self.mark_dirty(cx);
            }
            self.sync_files(false, cx);
            return;
        }
        let tab_id = t.id;
        self._expand_all = Some(cx.spawn(async move |this, cx| {
            let r = root.clone();
            let found = cx
                .background_executor()
                .spawn(async move {
                    file_tree::expand_all(&r, file_tree::EXPAND_ALL_MAX, |d| git::list_dir(d).ok(), |p| p.is_symlink())
                })
                .await;
            let _ = this.update(cx, |w, cx| {
                let Some(t) = w.tabs.get_mut(w.active).filter(|t| t.id == tab_id) else { return };
                if Self::tree_root(t).as_ref() != Some(&root) {
                    return; // the session moved meanwhile
                }
                for (dir, listing) in found {
                    if dir != root {
                        t.tree.expanded.insert(dir.clone());
                    }
                    w.tree_pending.remove(&dir);
                    w.tree_cache.insert(dir, Arc::new(listing));
                }
                w._expand_all = None;
                w.tree_rows = None;
                w.mark_dirty(cx);
                w.sync_files(false, cx);
            });
        }));
    }

    pub fn toggle_show_ignored(&mut self, cx: &mut Context<Self>) {
        self.show_ignored = !self.show_ignored;
        self.tree_rows = None;
        self.mark_dirty(cx);
        self.sync_files(false, cx);
    }

    /// Esc in the tree: back to whatever the main area shows.
    pub fn focus_main(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(f) = self.main_focus(cx) {
            window.focus(&f, cx);
        }
    }

    /// The focus of what the main area shows.
    fn main_focus(&self, cx: &gpui::App) -> Option<FocusHandle> {
        match &self.overlay {
            Some(Overlay::Diff(v)) => Some(v.focus_handle(cx)),
            Some(Overlay::File(v)) => Some(v.focus_handle(cx)),
            Some(Overlay::Settings(v)) => Some(v.focus_handle(cx)),
            Some(Overlay::Table(v)) => Some(v.focus_handle(cx)),
            Some(Overlay::Terminal(v, _)) => Some(v.focus_handle(cx)),
            None => match self.remote.as_ref().filter(|r| r.shown) {
                Some(r) => match r.shown_edit() {
                    Some(e) => Some(e.focus_handle(cx)),
                    None => r.view.as_ref().map(|(_, v)| v.focus_handle(cx)),
                },
                None => self.tabs.get(self.active).and_then(|t| t.view.as_ref()).map(|v| v.focus_handle(cx)),
            },
        }
    }

    /// Ctrl+Shift+G / Ctrl+Shift+E: show that panel in whichever dock holds it (Files also takes focus); again
    /// collapses that dock.
    fn show_panel_tab(&mut self, tab: Panel, window: &mut Window, cx: &mut Context<Self>) {
        let files_focused = self.files_panel.focus_handle(cx).is_focused(window);
        if self.panel_visible(tab) && (tab != Panel::Files || files_focused) {
            self.set_dock_open(self.settings.layout.dock_of(tab), false, cx);
            self.focus_main(window, cx);
        } else {
            self.show_panel(tab, cx);
            if tab == Panel::Files {
                let f = self.files_panel.focus_handle(cx);
                window.focus(&f, cx);
            }
        }
    }

    /// Shows `tab` in its dock (never hides it).
    fn reveal_panel_tab(&mut self, tab: Panel, cx: &mut Context<Self>) {
        self.show_panel(tab, cx);
    }

    /// Opens `p`'s dock on it.
    fn show_panel(&mut self, p: Panel, cx: &mut Context<Self>) {
        let d = self.settings.layout.dock_of(p);
        self.set_dock_open(d, true, cx);
        self.set_panel_tab(p, cx);
    }

    fn set_dock_open(&mut self, d: Dock, open: bool, cx: &mut Context<Self>) {
        if self.docks[d.ix()].open != open {
            self.docks[d.ix()].open = open;
            self.pr_poll_check(cx);
            self.flush_resize = true;
            self.mark_dirty(cx);
            cx.notify();
        }
    }

    /// The panel's dock is open and shows it.
    fn panel_visible(&self, p: Panel) -> bool {
        let d = self.settings.layout.dock_of(p);
        self.docks[d.ix()].open && self.dock_shown(d) == Some(p)
    }

    /// What dock `d` shows (None: no panel lives there).
    fn dock_shown(&self, d: Dock) -> Option<Panel> {
        self.settings.layout.shown(d, self.docks[d.ix()].active)
    }

    /// Drawn width at 100 %: the live width, never under its panels' minimum.
    fn dock_width(&self, d: Dock) -> f32 {
        self.docks[d.ix()].width.max(self.settings.layout.min_width(d))
    }

    /// Width the dock takes beside the terminal (at 100 %).
    fn dock_taken(&self, d: Dock) -> f32 {
        let u = self.docks[d.ix()];
        self.settings.layout.taken(d, u.open, u.width, DIVIDER, COLLAPSED)
    }

    /// A tab dragged (or "Move to … dock") to `to`: saved in settings.json, shown there. One relayout, one PTY resize.
    pub(super) fn move_panel(&mut self, p: Panel, to: Dock, cx: &mut Context<Self>) {
        self.panel_drag = false;
        if self.settings.layout.dock_of(p) != to {
            self.change_settings(|s| s.layout.set_dock(p, to), cx);
        }
        self.show_panel(p, cx);
        cx.notify();
    }

    /// A Search panel result: the file in the preview, at the hit's line with the matched text marked.
    pub fn open_search_hit(
        &mut self,
        path: PathBuf,
        hit: Option<(u32, String)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_file(path, false, window, cx);
        if let (Some((line, text)), Some(Overlay::File(f))) = (hit, &self.overlay) {
            f.update(cx, |f, cx| f.go_to_match(line as usize, text, cx));
        }
    }

    fn set_panel_tab(&mut self, tab: Panel, cx: &mut Context<Self>) {
        let d = self.settings.layout.dock_of(tab);
        if self.docks[d.ix()].active != tab {
            self.docks[d.ix()].active = tab;
            self.pr_poll_check(cx);
            self.mark_dirty(cx);
            cx.notify();
        }
    }
}

impl Workspace {
    /// Mouse up: a divider drag ends (one PTY resize, the width saved), a panel drag that hit no dock is dropped.
    fn end_drag(&mut self, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.panel_drag) {
            cx.notify();
        }
        if self.pane_drop.take().is_some() {
            cx.notify();
        }
        if self.dragging {
            self.dragging = false;
            self.flush_resize = true;
            if self.panes.is_some() {
                self.apply_size(self.applied, cx); // the panes' share may have moved
            }
            let widths = self.docks.map(|d| d.width.round() as u32);
            self.change_settings(
                |s| {
                    s.layout.left_width = widths[0].clamp(layout::WIDTH.0, layout::WIDTH.1);
                    s.layout.right_width = widths[1].clamp(layout::WIDTH.0, layout::WIDTH.1);
                },
                cx,
            );
            self.mark_dirty(cx);
            cx.notify();
        }
    }
}

/// Groups in order of their first session; "Other" (None) last. Sessions keep their order within a group.
fn group_order(keys: &[Option<PathBuf>]) -> Vec<(Option<PathBuf>, Vec<usize>)> {
    let mut groups: Vec<(Option<PathBuf>, Vec<usize>)> = Vec::new();
    for (i, k) in keys.iter().enumerate() {
        match groups.iter_mut().find(|(g, _)| g == k) {
            Some((_, members)) => members.push(i),
            None => groups.push((k.clone(), vec![i])),
        }
    }
    groups.sort_by_key(|(k, _)| k.is_none()); // stable: keeps first-appearance order otherwise
    groups
}

/// `dir/.git` is a file (a linked worktree): its main checkout, from `gitdir: <main>/.git/worktrees/<name>`.
fn main_checkout(dir: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(dir.join(".git")).ok()?;
    let gitdir = PathBuf::from(text.trim().strip_prefix("gitdir:")?.trim());
    let gitdir = if gitdir.is_absolute() { gitdir } else { dir.join(gitdir) };
    let common = gitdir.parent()?.parent()?; // <main>/.git
    (gitdir.parent()?.file_name()? == "worktrees" && common.file_name()? == ".git")
        .then(|| common.parent().map(Path::to_path_buf))
        .flatten()
}

/// Pinned projects without tabs become empty groups after the tab groups (before "Other").
fn with_pinned(
    mut groups: Vec<(Option<PathBuf>, Vec<usize>)>,
    pinned: &[PathBuf],
) -> Vec<(Option<PathBuf>, Vec<usize>)> {
    let at = groups.iter().position(|(k, _)| k.is_none()).unwrap_or(groups.len());
    let empty: Vec<_> = pinned
        .iter()
        .filter(|p| !groups.iter().any(|(k, _)| k.as_ref() == Some(*p)))
        .map(|p| (Some(p.clone()), Vec::new()))
        .collect();
    groups.splice(at..at, empty);
    groups
}

/// A cwd a WSL shell reported (`\home\x`, a Linux path: `session` doesn't know the distro) as the app's path in
/// `distro`; `/mnt/c/x` becomes `C:\x`.
fn from_wsl_shell(distro: &str, dir: PathBuf) -> PathBuf {
    let s = dir.to_string_lossy();
    if s.starts_with('\\') && !s.starts_with(r"\\") { git::wsl::to_windows(distro, &s.replace('\\', "/")) } else { dir }
}

pub(crate) fn home() -> PathBuf {
    std::env::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}

pub(crate) fn tilde(p: &Path) -> String {
    match p.strip_prefix(home()) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~{}{}", std::path::MAIN_SEPARATOR, rest.display()),
        Err(_) => p.display().to_string(),
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// "2 h 14 m", "3 d 4 h", "14 m"; minute granularity (the countdown re-renders once a minute).
fn fmt_remaining(secs: i64) -> String {
    let m = (secs.max(0) + 59) / 60;
    let (d, h, m) = (m / 1440, m / 60 % 24, m % 60);
    match (d, h) {
        (0, 0) => format!("{m} m"),
        (0, _) => format!("{h} h {m} m"),
        _ => format!("{d} d {h} h"),
    }
}

/// None while the window has no real size (minimized on Windows: an empty rect minus its frame, `-16 × -8`).
fn window_state(window: &Window) -> Option<WindowState> {
    let (mode, b) = match window.window_bounds() {
        gpui::WindowBounds::Windowed(b) => (WindowMode::Windowed, b),
        gpui::WindowBounds::Maximized(b) => (WindowMode::Maximized, b),
        gpui::WindowBounds::Fullscreen(b) => (WindowMode::Fullscreen, b),
    };
    let f = f32::from;
    if f(b.size.width) < persist::MIN_WINDOW.0 || f(b.size.height) < persist::MIN_WINDOW.1 {
        return None;
    }
    Some(WindowState { mode, x: f(b.origin.x), y: f(b.origin.y), w: f(b.size.width), h: f(b.size.height) })
}

/// What resuming a tab types (also shown in its banner): saved flags minus prompt, session-starting and
/// permission-bypassing ones (`hook::resume_args`).
/// A line to type into a session and the files the shim reads, which must exist first (the first prompt; the flags
/// on Windows).
struct Typed {
    line: String,
    files: Vec<(PathBuf, String)>,
}

/// Writes the files (off the UI thread), then types the line. A file that can't be written is left out: the shim
/// then starts claude without it.
fn type_into(session: std::rc::Rc<Session>, t: Typed, cx: &mut Context<Workspace>) {
    let line = format!("{}\r", t.line);
    if t.files.is_empty() {
        return session.write(line.as_bytes());
    }
    cx.spawn(async move |_, cx| {
        let files = t.files;
        let failed = cx
            .background_executor()
            .spawn(async move {
                files
                    .iter()
                    .filter_map(|(p, text)| agent::write_private(p, text.as_bytes()).err().map(|e| (p.clone(), e)))
                    .collect::<Vec<_>>()
            })
            .await;
        for (p, e) in failed {
            eprintln!("dirigent: couldn't write {}: {e}", p.display());
        }
        session.write(line.as_bytes());
    })
    .detach();
}

/// What tab `t` types to start claude with `args` after `setup`; `prompt` = (file, text). Windows: the flags go
/// through a file too (Windows PowerShell 5.1 mangles native arguments ending in `\` or holding `"`), the same way
/// in all its shells.
fn claude_typed(
    t: &Tab,
    setup: Option<&str>,
    claude: bool,
    args: &[String],
    prompt: Option<(PathBuf, String)>,
) -> Option<Typed> {
    // A WSL shell gets the flags typed (bash quoting reaches Linux claude intact) and the prompt file's Linux path.
    let args_file = (cfg!(windows) && t.wsl.is_none() && claude && !args.is_empty()).then(|| agent::args_file(t.id));
    let prompt_file = prompt.as_ref().map(|(p, _)| match t.wsl {
        Some(_) => agent::linux_path(p).map_or_else(|| p.clone(), PathBuf::from),
        None => p.clone(),
    });
    let line =
        crate::projects::start_line(t.syntax, setup, claude, args, prompt_file.as_deref(), args_file.as_deref())?;
    let mut files: Vec<(PathBuf, String)> = prompt.into_iter().collect();
    files.extend(args_file.map(|f| (f, serde_json::to_string(args).unwrap_or_default())));
    Some(Typed { line, files })
}

/// `--resume <id>` and the flags worth replaying (`hook::resume_args`).
fn resume_flags(t: &Tab) -> Option<Vec<String>> {
    let id = t.claude_session.clone()?;
    Some(["--resume".to_string(), id].into_iter().chain(hook::resume_args(&t.claude_args)).collect())
}

fn resume_command(t: &Tab) -> Option<Typed> {
    claude_typed(t, None, true, &resume_flags(t)?, None)
}

/// The resume banner's command, as you would type it (Linux: exactly what Enter types).
fn resume_banner(t: &Tab) -> Option<String> {
    let flags = resume_flags(t)?;
    let words = std::iter::once("claude".to_string()).chain(flags.iter().map(|a| sh_word(a)));
    Some(words.collect::<Vec<_>>().join(" "))
}

/// Quotes one shell word for typing into zsh/sh.
pub(crate) fn sh_word(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:,+@%".contains(c)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// The "Session N" every tab got before automatic names: not a name the user chose.
fn is_default_name(name: &str) -> bool {
    name.strip_prefix("Session ").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::{fmt_remaining, from_wsl_shell, group_order, is_default_name, reorder, sh_word, with_pinned};
    use std::path::PathBuf;

    #[test]
    fn split_panes_nest_and_share_the_room() {
        use super::{Pane, PaneGeo, Panes, Size, Zone};
        let (a, b, c) = (Pane::Session(1), Pane::Session(2), Pane::Session(3));
        // a | b, then c dropped under b: a | (b / c).
        let mut t = Panes::Leaf(a);
        assert!(t.insert(a, b, Zone::Right));
        assert!(t.insert(b, c, Zone::Bottom));
        assert!(!t.insert(Pane::Session(9), c, Zone::Left), "no such pane");
        assert_eq!(t.leaves(), [a, b, c]);
        let size = Size { cols: 100, rows: 40, cell_width: 8, cell_height: 16 };
        let g = PaneGeo { cell: 8., line: 16., pad: 12., bar: 4. };
        let mut out = Vec::new();
        // 812 × 652 px: a and b/c share the width (404 px each), b and c the height (324 px each).
        t.sizes(812., 652., g, size, &mut out);
        let grid = |p| out.iter().find(|(q, _)| *q == p).map(|(_, s)| (s.cols, s.rows)).unwrap();
        assert_eq!((grid(a), grid(b), grid(c)), ((49, 40), (49, 19), (49, 19)));
        // The bar under b moves; c leaves and b takes its room back.
        *t.split_at(&[true]).unwrap().0 = 0.25;
        let t = t.remove(c).unwrap();
        assert_eq!(t.leaves(), [a, b]);
        assert!(matches!(t.clone().remove(a), Some(Panes::Leaf(p)) if p == b), "one left: a lone leaf");
        let bounds =
            gpui::Bounds::new(gpui::point(gpui::px(0.), gpui::px(0.)), gpui::size(gpui::px(800.), gpui::px(400.))); // unscaled: test geometry
        let at = |x: f32, y: f32| Zone::of(gpui::point(gpui::px(x), gpui::px(y)), bounds); // unscaled: test geometry
        assert_eq!(
            (at(50., 200.), at(780., 200.), at(400., 20.), at(400., 390.)),
            (Zone::Left, Zone::Right, Zone::Top, Zone::Bottom)
        );
    }

    #[test]
    fn wsl_shell_cwds_land_in_the_distro() {
        assert_eq!(
            from_wsl_shell("Ubuntu", r"\home\x\a b".into()),
            PathBuf::from(r"\\wsl.localhost\Ubuntu\home\x\a b")
        );
        assert_eq!(from_wsl_shell("Ubuntu", r"\mnt\c\Code".into()), PathBuf::from(r"C:\Code"));
        assert_eq!(from_wsl_shell("Ubuntu", r"C:\x".into()), PathBuf::from(r"C:\x"), "already a Windows path");
    }

    #[test]
    fn old_default_names_become_automatic() {
        assert!(is_default_name("Session 1") && is_default_name("Session 42"));
        for n in ["Session", "Session ", "Session 1a", "session 1", "API refactor", "Session 1 fix"] {
            assert!(!is_default_name(n), "{n}");
        }
    }

    #[test]
    fn reorder_moves_only_within_the_group_slots() {
        // Tabs 0..6; the group holds slots 1, 3, 4 (the others belong to other groups).
        let slots = [1, 3, 4];
        // Down: the first member to the end; its slot (the group's first) is taken by the next member.
        assert_eq!(reorder(6, &slots, 0, 2), vec![0, 3, 2, 4, 1, 5]);
        // Up: the last member to the top.
        assert_eq!(reorder(6, &slots, 2, 0), vec![0, 4, 2, 1, 3, 5]);
        // No move.
        assert_eq!(reorder(6, &slots, 1, 1), (0..6).collect::<Vec<_>>());
        // Other groups' slots never change, and the group's first slot stays its own: group order is kept.
        let order = reorder(6, &slots, 0, 2);
        for k in [0, 2, 5] {
            assert_eq!(order[k], k);
        }
        assert!(slots.contains(&order[1]));
        // Group order survives: first-occurrence order of the keys is the same before and after.
        let keys = [
            Some(PathBuf::from("/b")),
            Some(PathBuf::from("/a")),
            None,
            Some(PathBuf::from("/a")),
            Some(PathBuf::from("/a")),
            Some(PathBuf::from("/b")),
        ];
        let after: Vec<_> = order.iter().map(|&j| keys[j].clone()).collect();
        let firsts = |k: &[Option<PathBuf>]| group_order(k).into_iter().map(|(g, _)| g).collect::<Vec<_>>();
        assert_eq!(firsts(&keys), firsts(&after));
    }

    #[test]
    fn grouping_and_order() {
        let a = Some(PathBuf::from("/a"));
        let b = Some(PathBuf::from("/b"));
        let groups = group_order(&[None, b.clone(), a.clone(), b.clone(), None]);
        assert_eq!(groups, vec![(b, vec![1, 3]), (a, vec![2]), (None, vec![0, 4])]);
        let order: Vec<usize> = groups.into_iter().flat_map(|(_, m)| m).collect();
        assert_eq!(order, vec![1, 3, 2, 0, 4], "Ctrl+Tab / Ctrl+N follow this order");
    }

    #[test]
    fn pinned_projects_without_tabs_are_empty_groups_before_other() {
        let (a, p) = (PathBuf::from("/a"), PathBuf::from("/p"));
        let groups = with_pinned(group_order(&[None, Some(a.clone())]), &[a.clone(), p.clone()]);
        assert_eq!(groups, vec![(Some(a), vec![1]), (Some(p.clone()), vec![]), (None, vec![0])], "a has tabs: once");
        assert_eq!(with_pinned(Vec::new(), std::slice::from_ref(&p)), vec![(Some(p), vec![])]);
    }

    #[test]
    fn shell_words() {
        assert_eq!(sh_word("--model"), "--model");
        assert_eq!(sh_word("my session"), "'my session'");
        assert_eq!(sh_word("it's"), r"'it'\''s'");
        assert_eq!(sh_word(""), "''");
    }

    #[test]
    fn remaining() {
        assert_eq!(fmt_remaining(0), "0 m");
        assert_eq!(fmt_remaining(61), "2 m");
        assert_eq!(fmt_remaining(2 * 3600 + 14 * 60), "2 h 14 m");
        assert_eq!(fmt_remaining(3 * 86400 + 4 * 3600), "3 d 4 h");
    }
}
