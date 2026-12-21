//! Remote mode's UI (`crate::remote`): the Connect… dialog, the host's sessions as a REMOTE group in the Sessions
//! panel, and the attached one's terminal in the main area under a REMOTE header. A click on a local session shows
//! it again.

use gpui::{ClickEvent, FontWeight, StyleRefinement, div};

use super::*;
use crate::remote::{AgentState, Client, Event, Info, Msg};
use crate::theme::{height, radius, space, text_size, z};
use crate::ui::{self, icon};

pub(super) struct Remote {
    pub dest: String,
    /// None once the connection ended (`status` says why).
    pub client: Option<Arc<Client>>,
    pub sessions: Vec<Info>,
    /// The host's Claude usage limits (5 hours, week): the status bar shows them when there are none here.
    pub limits: crate::remote::Limits,
    /// The attached session's changed files (the Changes panel while this host is shown), and the diff picked there.
    pub changes: Option<crate::remote::Changes>,
    pub diff: Option<crate::remote::FileDiff>,
    /// The Files panel's directory there, and the file opened from it (shown over the terminal like a diff).
    pub dir: Option<crate::remote::DirList>,
    pub file: Option<crate::remote::FileText>,
    /// A commit or push there: running (None) or what git said (worked, text).
    pub git: Option<Option<(bool, String)>>,
    /// The attached session and its terminal.
    pub view: Option<(u64, Entity<TerminalView>)>,
    /// Asked for, snapshot not here yet.
    want: Option<u64>,
    /// Connecting…, or why the connection ended.
    pub status: Option<String>,
    /// In the main area (else a local session is).
    pub shown: bool,
    /// The Sessions panel lists the host's sessions (its server tab) instead of the local ones.
    pub list: bool,
    /// A session whose x was clicked once while an agent runs in it: the next click closes it.
    pub confirm_close: Option<u64>,
    /// The session last shown: attached again after a reconnect.
    last: Option<u64>,
    /// Reconnects since the last working connection (the next one waits longer), and the timer for the next one.
    retries: u32,
    _retry: Option<Task<()>>,
    _task: Task<()>,
}

/// Set in a notification's tab id for a session on the connected host (its id in the low bits).
pub(super) const REMOTE_NOTICE: u32 = 1 << 31;

/// `Remote::want` while a new session is starting on the host: whichever arrives is it.
const NEW: u64 = u64::MAX;

impl Remote {
    /// The session shown or being attached.
    pub fn attached(&self) -> Option<u64> {
        self.view.as_ref().map(|(t, _)| *t).or(self.want)
    }
}

impl Workspace {
    /// The Sessions panel's server tab (true) or its own tab.
    pub(super) fn show_remote_list(&mut self, on: bool, cx: &mut Context<Self>) {
        if let Some(r) = &mut self.remote {
            r.list = on;
        }
        if on {
            self.show_panel(crate::layout::Panel::Sessions, cx);
        }
        cx.notify();
    }

    /// Remote: Connect… (Command Center): asks for the host.
    pub(super) fn open_connect(&mut self, cx: &mut Context<Self>) {
        self.menu = None;
        let last = self.remote.as_ref().map(|r| r.dest.clone()).unwrap_or_default();
        self.modal = Some(Modal::Connect { edit: LineEdit::new(&last) });
        cx.notify();
    }

    /// ssh to `dest` running the attach helper, its events coming to `remote_event`.
    fn start_client(
        dest: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Option<Arc<Client>>, Option<String>, Task<()>) {
        match Client::connect(dest) {
            Ok((client, events)) => {
                let task = cx.spawn_in(window, async move |this, cx| {
                    while let Ok(ev) = events.recv().await {
                        if this.update_in(cx, |w, window, cx| w.remote_event(ev, window, cx)).is_err() {
                            return;
                        }
                    }
                });
                (Some(Arc::new(client)), Some(format!("Connecting to {dest}…")), task)
            }
            Err(e) => (None, Some(e), Task::ready(())),
        }
    }

    pub(super) fn connect_remote(&mut self, dest: String, window: &mut Window, cx: &mut Context<Self>) {
        self.remote = None;
        let (client, status, task) = Self::start_client(&dest, window, cx);
        self.remote = Some(Remote {
            dest,
            client,
            sessions: Vec::new(),
            limits: (None, None),
            changes: None,
            diff: None,
            dir: None,
            file: None,
            git: None,
            view: None,
            want: None,
            status,
            shown: true,
            list: true,
            confirm_close: None,
            last: None,
            retries: 0,
            _retry: None,
            _task: task,
        });
        self.drop_overlay();
        self.mark_dirty(cx);
        cx.notify();
    }

    /// The connection again, keeping what is shown (Reconnect, or on its own after the connection broke).
    pub(super) fn reconnect_remote(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dest) = self.remote.as_ref().filter(|r| r.client.is_none()).map(|r| r.dest.clone()) else { return };
        let (client, status, task) = Self::start_client(&dest, window, cx);
        if let Some(r) = &mut self.remote {
            (r.client, r.status, r._task, r._retry) = (client, status, task, None);
        }
        cx.notify();
    }

    pub(super) fn disconnect_remote(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.remote = None;
        self.mark_dirty(cx);
        self.focus_main(window, cx);
        cx.notify();
    }

    /// Shows the remote session (true) or the active local one.
    pub(super) fn show_remote(&mut self, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(r) = &mut self.remote else { return };
        r.shown = on;
        if on {
            self.drop_overlay();
        }
        self.focus_main(window, cx);
        cx.notify();
    }

    /// A new session on the host in `dir` ("": where its last one opened), attached as soon as it's there.
    pub(super) fn remote_new(&mut self, dir: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(c) = self.remote.as_ref().and_then(|r| r.client.clone()) else { return };
        if let Some(r) = &mut self.remote {
            r.want = Some(NEW);
        }
        c.send(&Msg::New(dir));
        self.show_remote(true, window, cx);
    }

    /// A changed file's diff from the host, over the terminal; `None` closes it.
    pub(super) fn remote_diff(&mut self, path: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(r) = &mut self.remote else { return };
        match (path, r.changes.as_ref().map(|c| c.tab), &r.client) {
            (Some(path), Some(tab), Some(c)) => {
                c.send(&Msg::DiffOf(tab, path.clone()));
                // Shown with its lines once they arrive.
                r.diff = Some(crate::remote::FileDiff { tab, path, ..Default::default() });
                r.file = None;
                r.shown = true;
            }
            _ => r.diff = None,
        }
        self.focus_main(window, cx);
        cx.notify();
    }

    /// Commit everything in the shown host session's repo with `message`, or push its branch (None).
    pub(super) fn remote_git(&mut self, message: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(r) = &mut self.remote else { return };
        if let (Some(tab), Some(c)) = (r.attached(), &r.client) {
            c.send(&match message {
                Some(m) => Msg::Commit(tab, m),
                None => Msg::Push(tab),
            });
            r.git = Some(None);
        }
        self.focus_main(window, cx);
        cx.notify();
    }

    /// The dialog behind Commit all….
    pub(super) fn remote_commit_view(&self, card: gpui::Div, edit: &LineEdit) -> gpui::AnyElement {
        let t = theme::get();
        let dest = self.remote.as_ref().map_or("", |r| r.dest.as_str());
        card.child(div().font_weight(FontWeight::SEMIBOLD).child(format!("Commit every change on {dest}")))
            .child(
                div().text_size(z(text_size::SM)).text_color(t.text.muted).child(
                    "All changed and new files in this session's repository there, as git add -A would take them.",
                ),
            )
            .child(super::view::text_field(edit))
            .child(div().text_size(z(text_size::XS)).text_color(t.text.dim).child("Enter to commit · Esc to cancel"))
            .into_any_element()
    }

    /// The Files panel's directory `rel` on the host (a click on a folder, or up).
    pub(super) fn remote_cd(&mut self, rel: String, cx: &mut Context<Self>) {
        let Some(r) = &self.remote else { return };
        if let (Some(tab), Some(c)) = (r.attached(), &r.client) {
            c.send(&Msg::ListDir(tab, rel));
        }
        cx.notify();
    }

    /// A file there over the terminal; `None` closes it.
    pub(super) fn remote_open(&mut self, rel: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(r) = &mut self.remote else { return };
        match (rel, r.attached(), &r.client) {
            (Some(rel), Some(tab), Some(c)) => {
                c.send(&Msg::ReadFile(tab, rel.clone()));
                r.file = Some(crate::remote::FileText { tab, rel, ..Default::default() });
                r.diff = None;
                r.shown = true;
            }
            _ => r.file = None,
        }
        self.focus_main(window, cx);
        cx.notify();
    }

    /// The Files panel while the host is shown: the attached session's directory there.
    pub(super) fn remote_files(&self, r: &Remote, cx: &mut Context<Self>) -> gpui::AnyElement {
        let t = theme::get();
        let Some(d) = r.dir.as_ref().filter(|d| Some(d.tab) == r.attached()) else {
            return div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(z(text_size::SM))
                .text_color(t.text.dim)
                .child("Pick a session on the host")
                .into_any_element();
        };
        let open = r.file.as_ref().map(|f| f.rel.as_str());
        let join = |name: &str| if d.rel.is_empty() { name.to_string() } else { format!("{}/{name}", d.rel) };
        let up = (!d.rel.is_empty()).then(|| d.rel.rsplit_once('/').map_or(String::new(), |(p, _)| p.to_string()));
        let rows = d.entries.iter().enumerate().map(|(i, (name, is_dir, ignored))| {
            let rel = join(name);
            let active = open == Some(rel.as_str());
            let is_dir = *is_dir;
            div()
                .id(("remote-entry", i))
                .flex()
                .items_center()
                .gap(z(space::SM))
                .h(z(24.))
                .mx(z(space::SM))
                .px(z(space::MD))
                .rounded(z(radius::MD))
                .cursor_pointer()
                .when(active, |d| d.bg(t.bg.selected))
                .when(!active, |d| d.hover(|s| s.bg(t.bg.hover)))
                .when(*ignored, |d| d.opacity(0.55))
                .on_click(cx.listener(move |w, _: &ClickEvent, window, cx| {
                    if is_dir {
                        w.remote_cd(rel.clone(), cx);
                    } else {
                        w.remote_open(Some(rel.clone()), window, cx);
                    }
                }))
                .child(ui::icon(if is_dir { icon::FOLDER } else { icon::FILE }, 13., t.text.muted))
                .child(div().min_w_0().truncate().text_color(t.text.primary).child(name.clone()))
        });
        div()
            .id("remote-files")
            .size_full()
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(z(space::SM))
                    .px(z(space::LG))
                    .py(z(space::MD))
                    .text_size(z(text_size::SM))
                    .child(Self::remote_badge())
                    .children(up.map(|up| {
                        div()
                            .id("remote-up")
                            .flex_none()
                            .p(z(space::XXS))
                            .rounded(z(radius::SM))
                            .cursor_pointer()
                            .hover(|s| s.bg(t.bg.hover))
                            .child(ui::icon(icon::CHEVRON_LEFT, 13., t.text.muted))
                            .tooltip(ui::tip("Up"))
                            .on_click(cx.listener(move |w, _: &ClickEvent, _, cx| w.remote_cd(up.clone(), cx)))
                    }))
                    .child(div().min_w_0().truncate().text_color(t.text.primary).child(if d.rel.is_empty() {
                        "/".to_string()
                    } else {
                        format!("/{}", d.rel)
                    })),
            )
            .children(
                d.error
                    .clone()
                    .map(|e| div().px(z(space::LG)).text_size(z(text_size::SM)).text_color(t.state.needs_you).child(e)),
            )
            .children(rows)
            .into_any_element()
    }

    /// A file opened from the Files panel, its text with line numbers.
    fn remote_file_view(&self, f: &crate::remote::FileText, cx: &mut Context<Self>) -> gpui::AnyElement {
        let t = theme::get();
        let body: Vec<gpui::AnyElement> = match (&f.text, &f.error) {
            (Some(text), _) => {
                let width = text.lines().count().max(1).to_string().len();
                text.lines()
                    .take(20_000)
                    .enumerate()
                    .map(|(i, l)| {
                        div()
                            .flex()
                            .whitespace_nowrap()
                            .child(
                                div()
                                    .flex_none()
                                    .pr(z(space::MD))
                                    .text_color(t.text.dim)
                                    .child(format!("{:>width$}", i + 1)),
                            )
                            .child(div().text_color(t.text.primary).child(if l.is_empty() {
                                " ".to_string()
                            } else {
                                l.replace('\t', "    ")
                            }))
                            .into_any_element()
                    })
                    .collect()
            }
            (None, Some(e)) => vec![div().text_color(t.text.muted).child(e.clone()).into_any_element()],
            (None, None) => vec![div().text_color(t.text.dim).child("loading…").into_any_element()],
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(z(space::SM))
                    .h(z(32.))
                    .flex_none()
                    .px(z(space::MD))
                    .border_b_1()
                    .border_color(t.border.subtle)
                    .child(ui::icon(icon::FILE, 13., t.text.muted))
                    .child(div().min_w_0().truncate().font_weight(FontWeight::MEDIUM).child(f.rel.clone()))
                    .child(
                        div()
                            .id("remote-file-close")
                            .ml_auto()
                            .flex_none()
                            .p(z(space::XXS))
                            .rounded(z(radius::SM))
                            .cursor_pointer()
                            .hover(|s| s.bg(t.bg.hover))
                            .child(ui::icon(icon::CLOSE, 13., t.text.muted))
                            .tooltip(ui::tip("Back to the terminal"))
                            .on_click(cx.listener(|w, _: &ClickEvent, window, cx| w.remote_open(None, window, cx))),
                    ),
            )
            .child(
                div()
                    .id("remote-file")
                    .flex_1()
                    .min_h_0()
                    .overflow_scroll()
                    .p(z(space::MD))
                    .font_family(theme::MONO_FONT)
                    .text_size(z(text_size::SM))
                    .children(body),
            )
            .into_any_element()
    }

    /// The Changes panel while the host is shown: the attached session's changed files there.
    pub(super) fn remote_changes(&self, r: &Remote, cx: &mut Context<Self>) -> gpui::AnyElement {
        let t = theme::get();
        let attached = r.attached();
        let Some(c) = r.changes.as_ref().filter(|c| Some(c.tab) == attached) else {
            return div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .px(z(space::XL))
                .text_size(z(text_size::SM))
                .text_color(t.text.dim)
                .child("No repository for this session on the host")
                .into_any_element();
        };
        let open = r.diff.as_ref().map(|d| d.path.as_str());
        let n = c.files.len() + c.more;
        let rows = c.files.iter().enumerate().map(|(i, f)| {
            let (dir, name) = match f.path.rsplit_once('/') {
                Some((d, n)) => (Some(d.to_string()), n.to_string()),
                None => (None, f.path.clone()),
            };
            let path = f.path.clone();
            let active = open == Some(f.path.as_str());
            div()
                .id(("remote-change", i))
                .flex()
                .items_center()
                .gap(z(space::SM))
                .h(z(26.))
                .mx(z(space::SM))
                .px(z(space::MD))
                .rounded(z(radius::MD))
                .cursor_pointer()
                .when(active, |d| d.bg(t.bg.selected))
                .when(!active, |d| d.hover(|s| s.bg(t.bg.hover)))
                .on_click(cx.listener(move |w, _: &ClickEvent, window, cx| {
                    w.remote_diff(Some(path.clone()), window, cx);
                }))
                .child(
                    div()
                        .flex_none()
                        .w(z(12.))
                        .text_size(z(text_size::XS))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::git_kind(f.kind))
                        .child(f.kind.to_string()),
                )
                .child(div().flex_none().max_w(gpui::relative(0.7)).truncate().text_color(t.text.primary).child(name))
                .children(dir.map(|d| {
                    div().flex_1().min_w_0().truncate().text_size(z(text_size::XS)).text_color(t.text.dim).child(d)
                }))
                .child(div().ml_auto().flex_none().text_size(z(text_size::XS)).child(ui::line_counts(f.lines)))
        });
        div()
            .id("remote-changes")
            .size_full()
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(z(space::SM))
                    .px(z(space::LG))
                    .py(z(space::MD))
                    .text_size(z(text_size::SM))
                    .child(Self::remote_badge())
                    .child(ui::icon(icon::BRANCH, 13., t.text.muted))
                    .child(div().min_w_0().truncate().text_color(t.text.primary).child(c.branch.clone()))
                    .child(div().ml_auto().flex_none().text_color(t.text.dim).child(match n {
                        0 => "No changes".to_string(),
                        1 => "1 file".to_string(),
                        n => format!("{n} files"),
                    })),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(z(space::SM))
                    .px(z(space::LG))
                    .pb(z(space::MD))
                    .child(ui::button("remote-commit", "Commit all…", true, n > 0 && r.git != Some(None)).when(
                        n > 0,
                        |b| {
                            b.on_click(cx.listener(|w, _: &ClickEvent, window, cx| {
                                w.modal = Some(Modal::RemoteCommit { edit: LineEdit::new("") });
                                window.focus(&w.focus, cx); // the dialog's keys, not the terminal's
                                cx.notify();
                            }))
                        },
                    ))
                    .child(
                        ui::button("remote-push", "Push", false, r.git != Some(None))
                            .on_click(cx.listener(|w, _: &ClickEvent, window, cx| w.remote_git(None, window, cx))),
                    )
                    .child(div().min_w_0().truncate().text_size(z(text_size::XS)).map(|d| {
                        match &r.git {
                            Some(None) => d.text_color(t.text.dim).child("running…"),
                            Some(Some((ok, text))) => d
                                .text_color(if *ok { t.text.muted } else { t.state.needs_you })
                                .child(text.lines().last().unwrap_or_default().to_string()),
                            None => d,
                        }
                    })),
            )
            .children(rows)
            .into_any_element()
    }

    /// The diff picked in the Changes panel, as git prints it, colored.
    fn remote_diff_view(&self, d: &crate::remote::FileDiff, cx: &mut Context<Self>) -> gpui::AnyElement {
        let t = theme::get();
        const MAX: usize = 5000;
        let lines = d.lines.iter().take(MAX).enumerate().map(|(i, (k, text))| {
            let (bg, fg) = match k {
                '+' => (Some(t.diff.add_bg), t.diff.add_fg),
                '-' => (Some(t.diff.del_bg), t.diff.del_fg),
                '@' => (None, t.diff.hunk),
                'h' | 'm' => (None, t.text.dim),
                _ => (None, t.diff.context),
            };
            div()
                .id(("remote-diff-line", i))
                .px(z(space::MD))
                .whitespace_nowrap()
                .text_color(fg)
                .when_some(bg, |d, bg| d.bg(bg))
                .child(if text.is_empty() { " ".to_string() } else { text.replace('\t', "    ") })
        });
        let cut = d.truncated || d.lines.len() > MAX;
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(z(space::SM))
                    .h(z(32.))
                    .flex_none()
                    .px(z(space::MD))
                    .border_b_1()
                    .border_color(t.border.subtle)
                    .child(ui::icon(icon::CHANGES, 13., t.text.muted))
                    .child(div().min_w_0().truncate().font_weight(FontWeight::MEDIUM).child(d.path.clone()))
                    .child(div().flex_none().text_size(z(text_size::XS)).text_color(t.text.dim).child(
                        if d.lines.is_empty() {
                            "loading…"
                        } else if cut {
                            "(cut short)"
                        } else {
                            ""
                        },
                    ))
                    .child(
                        div()
                            .id("remote-diff-close")
                            .ml_auto()
                            .flex_none()
                            .p(z(space::XXS))
                            .rounded(z(radius::SM))
                            .cursor_pointer()
                            .hover(|s| s.bg(t.bg.hover))
                            .child(ui::icon(icon::CLOSE, 13., t.text.muted))
                            .tooltip(ui::tip("Back to the terminal"))
                            .on_click(cx.listener(|w, _: &ClickEvent, window, cx| w.remote_diff(None, window, cx))),
                    ),
            )
            .child(
                div()
                    .id("remote-diff")
                    .flex_1()
                    .min_h_0()
                    .overflow_scroll()
                    .py(z(space::SM))
                    .font_family(theme::MONO_FONT)
                    .text_size(z(text_size::SM))
                    .children(lines),
            )
            .into_any_element()
    }

    /// A host session's x: closes it there; asks first (a second click) when an agent runs in it.
    pub(super) fn remote_close(&mut self, tab: u64, cx: &mut Context<Self>) {
        let Some(r) = &mut self.remote else { return };
        let agent = r
            .sessions
            .iter()
            .find(|s| s.id == tab)
            .is_some_and(|s| !matches!(s.state, AgentState::None | AgentState::Resumable));
        if agent && r.confirm_close != Some(tab) {
            r.confirm_close = Some(tab);
        } else if let Some(c) = &r.client {
            r.confirm_close = None;
            c.send(&Msg::Close(tab));
        }
        cx.notify();
    }

    pub(super) fn remote_attach(&mut self, tab: u64, cx: &mut Context<Self>) {
        let Some(r) = &mut self.remote else { return };
        if r.view.as_ref().is_some_and(|(t, _)| *t == tab) {
            return;
        }
        if let Some(c) = &r.client {
            r.want = Some(tab);
            c.send(&Msg::Attach(tab));
        }
        cx.notify();
    }

    fn remote_event(&mut self, ev: Event, window: &mut Window, cx: &mut Context<Self>) {
        let Some(r) = &mut self.remote else { return };
        match ev {
            Event::Changes(c) => {
                // A diff shown from it is read again: the file may have changed.
                if let (Some(d), Some(cl)) = (&r.diff, &r.client)
                    && d.tab == c.tab
                {
                    cl.send(&Msg::DiffOf(d.tab, d.path.clone()));
                }
                r.changes = Some(c);
                cx.notify();
            }
            Event::GitDone(g) => {
                if Some(g.tab) == r.attached() {
                    r.git = Some(Some((g.ok, g.text)));
                    cx.notify();
                }
            }
            Event::Dir(d) => {
                if Some(d.tab) == r.attached() {
                    r.dir = Some(d);
                    cx.notify();
                }
            }
            Event::File(f) => {
                if r.file.as_ref().is_some_and(|w| w.tab == f.tab && w.rel == f.rel) {
                    r.file = Some(f);
                    cx.notify();
                }
            }
            Event::Diff(d) => {
                if r.diff.as_ref().is_some_and(|w| w.tab == d.tab && w.path == d.path) {
                    r.diff = Some(d);
                    cx.notify();
                }
            }
            Event::Limits(l) => {
                r.limits = l;
                cx.notify();
            }
            Event::Sessions(list) => {
                r.status = None;
                if r.view.as_ref().is_some_and(|(t, _)| !list.iter().any(|i| i.id == *t)) {
                    r.view = None;
                }
                r.retries = 0;
                // The one shown before a reconnect, else the first.
                let pick = r.last.filter(|l| list.iter().any(|i| i.id == *l)).or(list.first().map(|i| i.id));
                let first = (r.view.is_none() && r.want.is_none()).then_some(pick).flatten();
                // Its agent now needs you or finished: notified as a local one would be.
                let mut notices = Vec::new();
                for s in &list {
                    let was = r.sessions.iter().find(|o| o.id == s.id).map(|o| o.state);
                    let state = match s.state {
                        AgentState::NeedsYou => crate::agent::State::NeedsYou,
                        AgentState::Done => crate::agent::State::Done,
                        _ => continue,
                    };
                    let looking = r.shown && r.attached() == Some(s.id);
                    if was.is_some_and(|w| w != s.state)
                        && crate::notify::should_notify(state, self.window_active, looking, self.settings.notifications)
                    {
                        let urgent = s.state == AgentState::NeedsYou;
                        notices.push(crate::notify::Notice {
                            tab: REMOTE_NOTICE | (s.id as u32 & !REMOTE_NOTICE),
                            title: format!("{} · {}", s.title.chars().take(60).collect::<String>(), r.dest),
                            body: if urgent { "Needs your input" } else { "Finished" }.into(),
                            urgent,
                            sound: self.settings.notifications.sound,
                        });
                    }
                }
                r.sessions = list;
                for n in notices {
                    self.notifier.show(n, cx);
                }
                if let Some(tab) = first {
                    self.remote_attach(tab, cx);
                }
            }
            Event::Attached(tab, cols, rows, feed) => {
                if r.want != Some(tab) && r.want != Some(NEW) {
                    return; // asked for another one since
                }
                r.want = None;
                let Some(client) = r.client.clone() else { return };
                let size = Size { cols, rows, ..self.applied };
                let session = match Session::remote(size, feed, client.input(tab), client.resizer(tab)) {
                    Ok(s) => s,
                    Err(e) => {
                        r.status = Some(format!("can't show the session: {e}"));
                        return cx.notify();
                    }
                };
                session.set_options(self.settings.scrollback, self.settings.cursor_style(), None);
                let (metrics, ws) = (self.metrics.clone(), cx.entity().downgrade());
                let view = cx.new(|cx| {
                    let mut v = TerminalView::new(session, metrics, ws, cx);
                    v.unix = true;
                    v
                });
                // The host fits its terminal to the smaller of its size and this one.
                view.update(cx, |v, _| {
                    v.session.set_visible(true);
                    v.resize_to(self.applied);
                });
                r.view = Some((tab, view));
                r.last = Some(tab);
                if r.dir.as_ref().is_none_or(|d| d.tab != tab) {
                    client.send(&Msg::ListDir(tab, String::new()));
                }
                if r.shown {
                    self.focus_main(window, cx);
                }
            }
            Event::Ended(tab) => {
                if r.want == Some(tab) {
                    r.want = None; // gone before it was shown
                } else if r.view.as_ref().is_some_and(|(t, _)| *t == tab) {
                    r.view = None;
                    // Still listed: this side fell behind its output; a new snapshot catches up.
                    if r.sessions.iter().any(|i| i.id == tab) {
                        self.remote_attach(tab, cx);
                    }
                }
            }
            Event::Closed(why) => {
                r.client = None;
                r.want = None;
                r.view = None; // its terminal would offer a restart
                let why = if why.is_empty() { "Disconnected".to_string() } else { why };
                // Tried again on its own (a laptop asleep, Wi-Fi gone), waiting longer each time; not when the two
                // Dirigents can't talk (versions) or ssh can't run.
                if why.contains("update both") || why.starts_with("can't run ssh") {
                    r.status = Some(why);
                } else {
                    let wait = [2, 5, 10, 30][r.retries.min(3) as usize];
                    r.retries += 1;
                    r.status = Some(format!("{why} · reconnecting in {wait} s"));
                    r._retry = Some(cx.spawn_in(window, async move |this, cx| {
                        cx.background_executor().timer(Duration::from_secs(wait)).await;
                        let _ = this.update_in(cx, |w, window, cx| w.reconnect_remote(window, cx));
                    }));
                }
            }
        }
        cx.notify();
    }

    /// "REMOTE": on everything that belongs to another machine.
    fn remote_badge() -> gpui::Div {
        let t = theme::get();
        div()
            .flex_none()
            .px(z(space::XS))
            .rounded(z(radius::SM))
            .bg(t.accent)
            .text_color(t.text.on_accent)
            .text_size(z(text_size::XS))
            .font_weight(FontWeight::SEMIBOLD)
            .child("REMOTE")
    }

    /// The top of the Sessions panel showing a host: the host, its state, Reconnect and Disconnect.
    pub(super) fn remote_group(&self, r: &Remote, items: &mut Vec<gpui::AnyElement>, cx: &mut Context<Self>) {
        let t = theme::get();
        let on = r.client.is_some();
        let action = |id: &'static str, glyph: &'static str, hint: &'static str| {
            div()
                .id(id)
                .flex_none()
                .size(z(20.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(z(radius::SM))
                .cursor_pointer()
                .hover(|s| s.bg(t.bg.selected))
                .child(ui::icon(glyph, 13., t.text.muted))
                .tooltip(ui::tip(hint))
        };
        items.push(
            div()
                .id("remote-group")
                .flex()
                .items_center()
                .gap(z(space::SM))
                .h(z(height::group_header()))
                .mt(z(space::MD))
                .px(z(space::MD))
                .mx(z(space::SM))
                .text_size(z(text_size::SM))
                .child(ui::icon(icon::SERVER, 13., if on { t.accent } else { t.text.dim }))
                .child(
                    div()
                        .flex_shrink_0()
                        .max_w(gpui::relative(0.5))
                        .truncate()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if on { t.text.primary } else { t.text.muted })
                        .child(r.dest.clone()),
                )
                .child(Self::remote_badge())
                .child(div().flex_1().min_w_0().truncate().text_size(z(text_size::XS)).text_color(t.text.dim).child(
                    match &r.status {
                        Some(s) => s.clone(),
                        None => r.sessions.len().to_string(),
                    },
                ))
                .when(!on, |d| {
                    d.child(action("remote-reconnect", icon::REFRESH, "Reconnect").on_click(cx.listener(
                        |w, _: &ClickEvent, window, cx| {
                            w.reconnect_remote(window, cx);
                        },
                    )))
                })
                .when(on, |d| {
                    d.child(
                        action("remote-new", icon::PLUS, "New session there (where its last one opened)").on_click(
                            cx.listener(|w, _: &ClickEvent, window, cx| w.remote_new(String::new(), window, cx)),
                        ),
                    )
                })
                .child(
                    action("remote-disconnect", icon::CLOSE, "Disconnect (the sessions keep running there)")
                        .on_click(cx.listener(|w, _: &ClickEvent, window, cx| w.disconnect_remote(window, cx))),
                )
                .into_any_element(),
        );
    }

    /// The session header row in remote mode: REMOTE, the host and the session shown, Disconnect.
    pub(super) fn remote_header(&self, r: &Remote, cx: &mut Context<Self>) -> gpui::AnyElement {
        let t = theme::get();
        let attached = r.view.as_ref().map(|(t, _)| *t).or(r.want);
        let info = attached.and_then(|a| r.sessions.iter().find(|s| s.id == a));
        let title = info.map(|s| s.title.clone());
        // Its agent's state, as the host's own header shows it.
        let state = info.and_then(|s| {
            use crate::remote::AgentState as A;
            let (label, color) = match s.state {
                A::Working => ("Working", t.state.working),
                A::NeedsYou => ("Needs you", t.state.needs_you),
                A::Done => ("Done", t.state.done),
                A::Ready => ("Claude ready", t.text.muted),
                A::None | A::Resumable => return None,
            };
            Some((color, s.since.as_ref().map_or(label.to_string(), |x| format!("{label} · {x}"))))
        });
        div()
            .id("remote-header")
            .h(z(height::session_header()))
            .flex_none()
            .flex()
            .items_center()
            .gap(z(space::SM))
            .px(z(space::MD))
            .when(!theme::modern(), |d| d.bg(t.bg.elevated))
            .border_b_1()
            .border_color(t.accent)
            .child(Self::remote_badge())
            .child(ui::icon(icon::SERVER, 14., if r.client.is_some() { t.accent } else { t.text.dim }))
            .child(div().flex_none().text_size(z(text_size::SM)).text_color(t.text.muted).child(r.dest.clone()))
            .children(title.map(|n| {
                div().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).text_color(t.text.primary).child(n)
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(z(text_size::SM))
                    .text_color(t.text.dim)
                    .children(r.status.clone()),
            )
            .children(state.map(|(color, text)| {
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(z(space::SM))
                    .text_size(z(text_size::XS))
                    .child(div().size(z(6.)).rounded_full().bg(color))
                    .child(div().text_color(t.text.muted).child(text))
            }))
            .when(r.client.is_none(), |d| {
                d.child(ui::button("remote-reconnect-h", "Reconnect", true, true).on_click(cx.listener(
                    |w, _: &ClickEvent, window, cx| {
                        w.reconnect_remote(window, cx);
                    },
                )))
            })
            .child(
                ui::button("remote-disconnect-h", "Disconnect", false, true)
                    .on_click(cx.listener(|w, _: &ClickEvent, window, cx| w.disconnect_remote(window, cx))),
            )
            .into_any_element()
    }

    /// The main area in remote mode: the attached terminal, else what's going on.
    pub(super) fn remote_main(&self, r: &Remote, cx: &mut Context<Self>) -> gpui::AnyElement {
        if let Some(d) = r.diff.as_ref().filter(|d| Some(d.tab) == r.attached()) {
            return self.remote_diff_view(d, cx);
        }
        if let Some(f) = r.file.as_ref().filter(|f| Some(f.tab) == r.attached()) {
            return self.remote_file_view(f, cx);
        }
        if let Some((_, v)) = &r.view {
            return v.clone().cached(StyleRefinement::default().size_full()).into_any_element();
        }
        let t = theme::get();
        let (line, hint) = match (&r.client, &r.status) {
            (None, Some(why)) => {
                (why.clone(), "Check that ssh reaches the host with your key and that Dirigent runs there.")
            }
            (Some(_), Some(s)) => {
                (s.clone(), "ssh runs Dirigent's helper on the host; its sessions show up in the sidebar.")
            }
            _ if r.sessions.is_empty() => {
                ("No sessions on the host".into(), "Start one there; it shows up in the sidebar.")
            }
            _ => ("Pick a session in the sidebar".into(), ""),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(z(space::MD))
            .px(z(space::XL))
            .child(ui::icon(icon::TERMINAL, 28., t.text.dim))
            .child(div().text_color(t.text.muted).child(line))
            .child(div().text_size(z(text_size::SM)).text_color(t.text.dim).child(hint))
            .into_any_element()
    }

    /// The Connect… dialog.
    pub(super) fn connect_view(&self, card: gpui::Div, edit: &LineEdit) -> gpui::AnyElement {
        let t = theme::get();
        card.child(div().font_weight(FontWeight::SEMIBOLD).child("Connect to another machine's Dirigent"))
            .child(
                div()
                    .text_size(z(text_size::SM))
                    .text_color(t.text.muted)
                    .child("user@server or a host from ~/.ssh/config. Dirigent must be running there; you see and type into its sessions, they keep running when you disconnect."),
            )
            .child(super::view::text_field(edit))
            .child(
                div()
                    .text_size(z(text_size::XS))
                    .text_color(t.text.dim)
                    .child("Uses your ssh keys and agent, never a password. A Windows host: ssh into its WSL."),
            )
            .child(div().text_size(z(text_size::XS)).text_color(t.text.dim).child("Enter to connect · Esc to cancel"))
            .into_any_element()
    }
}
