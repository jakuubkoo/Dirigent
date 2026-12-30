//! Remote mode's UI (`crate::remote`): the Connect… dialog, the host's sessions in the Sessions panel, and
//! the attached one's terminal in the main area under a header naming the host. A click on a local session shows
//! it again.

use gpui::{ClickEvent, FontWeight, StyleRefinement, UniformListScrollHandle, div, uniform_list};

use super::remote_code::{self, Code};
use super::*;
use crate::git_panel::{bar_button, shrink};
use crate::remote::{AgentState, Client, Event, HostStatus, Info, Msg};
use crate::theme::{height, radius, space, text_size, z};
use crate::ui::{self, icon};

/// The dialog where another machine's pairing code is typed.
pub(super) struct LetIn {
    pub addr: LineEdit,
    pub code: LineEdit,
    pub on_code: bool,
    busy: bool,
    /// The machine let in, or why not.
    result: Option<Result<String, String>>,
}

pub(super) struct Remote {
    /// This connection's own number: session ids are only unique on their host.
    pub no: u32,
    /// Another host is in front (`Workspace::parked`): nothing of this one is on screen but its sessions' rows.
    parked: bool,
    pub dest: String,
    /// The host as shown: the name the user gave it, else `dest`.
    pub name: String,
    /// None once the connection ended (`status` says why).
    pub client: Option<Arc<Client>>,
    pub sessions: Vec<Info>,
    /// The host's Claude usage limits (5 hours, week): the status bar shows them when there are none here.
    pub limits: crate::remote::Limits,
    /// The attached session's changed files (the Changes panel while this host is shown), and the diff picked there.
    pub changes: Option<crate::remote::Changes>,
    /// The files ticked in it, by path (none: the button commits all).
    pub picked: HashSet<String>,
    pub diff: Option<crate::remote::FileDiff>,
    /// The Files panel's tree there: the session it is of, its directories read so far by path, the expanded ones.
    pub tree_of: Option<u64>,
    pub dirs: HashMap<String, crate::remote::DirList>,
    pub expanded: HashSet<String>,
    tree_scroll: UniformListScrollHandle,
    /// The file opened there (shown over the terminal like a diff), and the line to show first.
    pub file: Option<crate::remote::FileText>,
    /// `file` in the editor, when it can be edited and the host can save it.
    pub edit: Option<Entity<FileView>>,
    /// Reads of `edit`'s file not answered yet, and how many of them are from before its last save.
    reads: u32,
    stale: u32,
    goto: Option<u32>,
    /// `file`'s or `diff`'s lines once they are here.
    code: Option<Arc<Code>>,
    code_scroll: UniformListScrollHandle,
    /// A commit or push there: running (None) or what git said (worked, text).
    pub git: Option<Option<(bool, String)>>,
    /// The Search panel's query running there: its id, and where its results go.
    pub search: Option<(u64, async_channel::Sender<crate::remote::Found>)>,
    pub search_id: u64,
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

/// Set in a notification's tab id for a session on a connected host (`Remote::notice`).
pub(super) const REMOTE_NOTICE: u32 = 1 << 31;

/// `Remote::want` while a new session is starting on the host: whichever arrives is it.
const NEW: u64 = u64::MAX;

/// `dest` first among the saved hosts, once; ten at most.
fn remember(hosts: &mut Vec<String>, dest: String) {
    hosts.retain(|h| *h != dest);
    hosts.insert(0, dest);
    hosts.truncate(10);
}

/// Whether a saved host answers: a dot and a word.
pub(crate) fn host_status(s: Option<&HostStatus>) -> gpui::Div {
    let t = theme::get();
    let (dot, status) = match s {
        Some(HostStatus::Running) => (Some(t.state.done), "active"),
        Some(HostStatus::NoDirigent) => (Some(t.state.needs_you), "on, Dirigent isn't running"),
        Some(HostStatus::Refused) => (Some(t.state.error), "on, ssh refused the key"),
        Some(HostStatus::Offline) => (None, "offline"),
        Some(HostStatus::Checking) | None => (None, "checking…"),
    };
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap(z(space::SM))
        .child(div().flex_none().size(z(7.)).rounded_full().map(|d| match dot {
            Some(c) => d.bg(c),
            None => d.border_1().border_color(t.text.dim),
        }))
        .child(div().text_size(z(text_size::XS)).text_color(t.text.muted).child(status))
}

fn files_n(n: usize) -> String {
    format!("{n} file{}", if n == 1 { "" } else { "s" })
}

impl Remote {
    /// The notification id of a session there: the host in 7 bits, the session in 24.
    pub fn notice(&self, tab: u64) -> u32 {
        REMOTE_NOTICE | (self.no & 0x7f) << 24 | (tab as u32 & 0xff_ffff)
    }

    /// The session shown or being attached.
    pub fn attached(&self) -> Option<u64> {
        self.view.as_ref().map(|(t, _)| *t).or(self.want)
    }

    /// The session to show: the one before a reconnect, else the first.
    fn first(&self) -> Option<u64> {
        self.last.filter(|l| self.sessions.iter().any(|s| s.id == *l)).or(self.sessions.first().map(|s| s.id))
    }

    /// What is open over the terminal: a file or a diff of the shown session (its path, whether a diff).
    fn open(&self) -> Option<(&str, bool)> {
        // Disconnected, or its session is gone there: an open editor stays (its edits).
        let on = match (&self.edit, &self.file) {
            (Some(_), Some(f))
                if self.client.is_none()
                    || self.attached().is_none()
                    || !self.sessions.iter().any(|s| s.id == f.tab) =>
            {
                Some(f.tab)
            }
            _ => self.attached(),
        };
        let diff = self.diff.as_ref().filter(|d| Some(d.tab) == on).map(|d| (d.path.as_str(), true));
        diff.or(self.file.as_ref().filter(|f| Some(f.tab) == on).map(|f| (f.rel.as_str(), false)))
    }

    /// The editor, when it is what the main area shows.
    pub fn shown_edit(&self) -> Option<&Entity<FileView>> {
        self.edit.as_ref().filter(|_| matches!(self.open(), Some((_, false))))
    }

    /// Reads the edited file again (it may have changed there).
    fn read_edit(&mut self) {
        if let (Some(_), Some(f), Some(c)) = (&self.edit, &self.file, &self.client) {
            c.send(&Msg::ReadFile(f.tab, f.rel.clone()));
            self.reads += 1;
        }
    }

    pub fn close_file(&mut self) {
        (self.file, self.edit, self.reads, self.stale) = (None, None, 0, 0);
    }

    fn set_code(&mut self, code: Option<Code>) {
        if code.is_none() {
            self.code_scroll = UniformListScrollHandle::new();
        }
        self.code = code.map(Arc::new);
    }

    /// The Files panel's rows: (depth, path, name, is a directory, ignored).
    fn tree(&self) -> Vec<(usize, String, String, bool, bool)> {
        fn add(r: &Remote, rel: &str, depth: usize, out: &mut Vec<(usize, String, String, bool, bool)>) {
            let Some(d) = r.dirs.get(rel) else { return };
            for (name, is_dir, ignored) in &d.entries {
                let path = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
                let open = *is_dir && r.expanded.contains(&path);
                out.push((depth, path.clone(), name.clone(), *is_dir, *ignored));
                if open {
                    add(r, &path, depth + 1, out);
                }
            }
        }
        let mut out = Vec::new();
        add(self, "", 0, &mut out);
        out
    }

    /// Reads the tree's shown directories (again).
    fn read_tree(&self) {
        let (Some(tab), Some(c)) = (self.tree_of, &self.client) else { return };
        c.send(&Msg::ListDir(tab, String::new()));
        for rel in &self.expanded {
            c.send(&Msg::ListDir(tab, rel.clone()));
        }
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
    pub(crate) fn open_connect(&mut self, cx: &mut Context<Self>) {
        self.menu = None;
        let last = self.remote.as_ref().map(|r| &r.dest).or(self.remote_hosts.first()).cloned().unwrap_or_default();
        self.modal = Some(Modal::Connect { edit: LineEdit::new(&last) });
        self.probe_hosts(cx);
        cx.notify();
    }

    /// Asks every saved host whether it answers (`host_status`).
    pub(crate) fn probe_hosts(&mut self, cx: &mut Context<Self>) {
        for host in self.remote_hosts.clone() {
            if self.host_status.get(&host) == Some(&HostStatus::Checking) {
                continue; // still being asked
            }
            self.host_status.insert(host.clone(), HostStatus::Checking);
            // A thread each: one that is off takes seconds and must not hold up the others (or the app's workers).
            let (tx, rx) = async_channel::bounded(1);
            let dest = host.clone();
            std::thread::spawn(move || tx.send_blocking(crate::remote::probe(&dest)));
            cx.spawn(async move |this, cx| {
                let status = rx.recv().await.unwrap_or(HostStatus::Offline);
                let _ = this.update(cx, |w, cx| {
                    w.host_status.insert(host, status);
                    w.sync_settings_view(cx);
                    cx.notify();
                });
            })
            .detach();
        }
        self.sync_settings_view(cx);
        cx.notify();
    }

    /// The name the user gave `host`, else `host`.
    pub(crate) fn host_name(&self, host: &str) -> String {
        self.remote_names.get(host).cloned().unwrap_or_else(|| host.to_string())
    }

    /// The keys to the open dialog (Settings keeps its own focus).
    pub(crate) fn focus_dialog(&self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
    }

    pub(crate) fn open_host_rename(&mut self, host: String, window: &mut Window, cx: &mut Context<Self>) {
        let edit = LineEdit::new(self.host_name(&host));
        self.modal = Some(Modal::HostRename { host, edit });
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// Empty, or the address itself: no name of its own.
    pub(super) fn name_host(&mut self, host: String, name: &str, cx: &mut Context<Self>) {
        if name.is_empty() || name == host {
            self.remote_names.remove(&host);
        } else {
            self.remote_names.insert(host.clone(), name.to_string());
        }
        let shown = self.host_name(&host);
        for r in self.remote.iter_mut().chain(&mut self.parked).filter(|r| r.dest == host) {
            r.name = shown.clone();
        }
        self.mark_dirty(cx);
        self.sync_settings_view(cx);
    }

    /// Remote: Show a pairing code…: connects to the host it is typed on.
    pub(crate) fn open_pair_code(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        self.modal = Some(Modal::PairCode(match crate::pair::offer() {
            Ok((offer, done)) => {
                let code = offer.code.clone();
                cx.spawn_in(window, async move |this, cx| {
                    let Ok(result) = done.recv().await else { return };
                    let _ = this.update_in(cx, |w, window, cx| {
                        // Closed meanwhile (or another code is shown): not wanted any more.
                        if !matches!(&w.modal, Some(Modal::PairCode(Ok(o))) if o.code == code) {
                            return;
                        }
                        match result {
                            Ok(dest) => {
                                w.modal = None;
                                w.connect_remote(dest, window, cx);
                            }
                            Err(e) => w.modal = Some(Modal::PairCode(Err(e))),
                        }
                        cx.notify();
                    });
                })
                .detach();
                Ok(offer)
            }
            Err(e) => Err(e),
        }));
        window.focus(&self.focus, cx);
        cx.notify();
    }

    pub(super) fn pair_code_view(
        &self,
        card: gpui::Div,
        offer: &Result<crate::pair::Offer, String>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let t = theme::get();
        let small = |s: String| div().text_size(z(text_size::SM)).text_color(t.text.muted).child(s);
        let field = |label: &'static str, value: String| {
            div()
                .flex()
                .items_center()
                .gap(z(space::MD))
                .child(div().w(z(64.)).flex_none().text_size(z(text_size::SM)).text_color(t.text.muted).child(label))
                .child(
                    div()
                        .font_family(theme::MONO_FONT)
                        .text_size(z(text_size::MD))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(value),
                )
        };
        let card = card.child(div().font_weight(FontWeight::SEMIBOLD).child("Pair with another machine"));
        match offer {
            Ok(o) => card
                .child(small(
                    "On the machine you want to connect to, open Settings → Remote → Let a machine in… and type:"
                        .into(),
                ))
                .child(field("Address", o.addr.clone()))
                .child(field("Code", o.code.clone()))
                .child(small("Waiting for it…".into()))
                .child(div().text_size(z(text_size::XS)).text_color(t.text.dim).child(format!(
                    "While this is open (5 minutes at most) this machine listens on port {}; a firewall here has to \
                     allow it. Only a machine that knows the code gets an answer, and the code works once. It adds \
                     your ssh key there; an address reachable from there works too (Tailscale, a host name).",
                    crate::pair::PORT
                )))
                .child(
                    div().flex().justify_end().child(
                        ui::button("pair-cancel", "Cancel", false, true)
                            .on_click(cx.listener(|w, _: &ClickEvent, window, cx| w.close_modal(window, cx))),
                    ),
                ),
            Err(e) => card.child(div().text_size(z(text_size::SM)).text_color(t.state.error).child(e.clone())).child(
                div()
                    .flex()
                    .justify_end()
                    .gap(z(space::SM))
                    .child(
                        ui::button("pair-close", "Close", false, true)
                            .on_click(cx.listener(|w, _: &ClickEvent, window, cx| w.close_modal(window, cx))),
                    )
                    .child(
                        ui::button("pair-again", "New code", true, true)
                            .on_click(cx.listener(|w, _: &ClickEvent, window, cx| w.open_pair_code(window, cx))),
                    ),
            ),
        }
        .into_any_element()
    }

    /// Remote: Let another machine in…
    pub(crate) fn open_let_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        let (addr, code) = (LineEdit::new(""), LineEdit::new(""));
        self.modal = Some(Modal::LetIn(LetIn { addr, code, on_code: false, busy: false, result: None }));
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// The dialog's Let in (Enter).
    pub(super) fn let_in(&mut self, cx: &mut Context<Self>) {
        let Some(Modal::LetIn(l)) = &mut self.modal else { return };
        if l.busy || l.addr.text.trim().is_empty() || l.code.text.trim().is_empty() {
            return;
        }
        (l.busy, l.result) = (true, None);
        let (addr, code) = (l.addr.text.clone(), l.code.text.clone());
        let (tx, rx) = async_channel::bounded(1);
        std::thread::spawn(move || tx.send_blocking(crate::pair::let_in(&addr, &code)));
        cx.spawn(async move |this, cx| {
            let Ok(result) = rx.recv().await else { return };
            let _ = this.update(cx, |w, cx| {
                w.read_paired(cx);
                match &mut w.modal {
                    Some(Modal::LetIn(l)) if l.busy => (l.busy, l.result) = (false, Some(result)),
                    // Closed meanwhile: a machine let in is still said.
                    _ => {
                        if let Ok(name) = result {
                            w.flash(format!("Let {name} in: it can connect now"), cx);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Reads which machines were let in here (WSL may take a second to start).
    pub(crate) fn read_paired(&mut self, cx: &mut Context<Self>) {
        self.change_paired(|| Ok(()), cx);
    }

    /// Settings → Remote → Remove…: asks first.
    pub(crate) fn ask_shut_out(&mut self, m: crate::pair::Machine, window: &mut Window, cx: &mut Context<Self>) {
        self.modal = Some(Modal::Confirm {
            title: format!("Remove {}?", m.name),
            body:
                "Its ssh key is taken out here, so it can't connect until it is paired again. Machines connected now \
                   are disconnected; the others reconnect by themselves. The sessions keep running."
                    .into(),
            files: Vec::new(),
            ok: "Remove",
            danger: true,
            then: Then::ShutOut(m),
        });
        window.focus(&self.focus, cx);
        cx.notify();
    }

    pub(super) fn shut_out(&mut self, m: crate::pair::Machine, cx: &mut Context<Self>) {
        let gate = self.remote_gate.clone();
        self.paired_reading = false;
        self.change_paired(
            move || {
                crate::pair::shut_out(&m)?;
                gate.end_all(); // after the key is gone: it can't come back
                Ok(())
            },
            cx,
        );
    }

    /// Runs `change` on the paired machines, then reads them.
    fn change_paired(&mut self, change: impl FnOnce() -> Result<(), String> + Send + 'static, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.paired_reading, true) {
            return;
        }
        let (tx, rx) = async_channel::bounded(1);
        std::thread::spawn(move || tx.send_blocking(change().and_then(|()| crate::pair::machines())));
        cx.spawn(async move |this, cx| {
            let Ok(result) = rx.recv().await else { return };
            let _ = this.update(cx, |w, cx| {
                (w.paired, w.paired_reading) = (Some(result), false);
                w.sync_settings_view(cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn let_in_view(&self, card: gpui::Div, l: &LetIn, cx: &mut Context<Self>) -> gpui::AnyElement {
        let t = theme::get();
        let card = card.child(div().font_weight(FontWeight::SEMIBOLD).child("Let another machine in"));
        if let Some(Ok(name)) = &l.result {
            return card
                .child(
                    div()
                        .text_size(z(text_size::SM))
                        .text_color(t.text.muted)
                        .child(format!("{name} can connect to this machine now; it does so by itself.")),
                )
                .child(
                    div().flex().justify_end().child(
                        ui::button("let-in-done", "Done", true, true)
                            .on_click(cx.listener(|w, _: &ClickEvent, window, cx| w.close_modal(window, cx))),
                    ),
                )
                .into_any_element();
        }
        let field = |id: &'static str, label: &'static str, edit: &LineEdit, code: bool, hint: &'static str| {
            div()
                .flex()
                .items_center()
                .gap(z(space::MD))
                .child(div().w(z(64.)).flex_none().text_size(z(text_size::SM)).text_color(t.text.muted).child(label))
                .child(
                    div()
                        .id(id)
                        .flex_1()
                        .min_w_0()
                        .cursor_text()
                        .child(ui::text_input(edit, l.on_code == code, hint))
                        .on_click(cx.listener(move |w, _: &ClickEvent, _, cx| {
                            if let Some(Modal::LetIn(l)) = &mut w.modal {
                                l.on_code = code;
                                cx.notify();
                            }
                        })),
                )
        };
        let ready = !l.busy && !l.addr.text.trim().is_empty() && !l.code.text.trim().is_empty();
        let key_in = if cfg!(windows) { "~/.ssh/authorized_keys in WSL" } else { "~/.ssh/authorized_keys" };
        card.child(div().text_size(z(text_size::SM)).text_color(t.text.muted).child(
            "On the other machine: Remote: Connect… → Pair with a code…, then type here what it shows. It can show and \
             drive the sessions here, typing into them as you do.",
        ))
        .child(field("let-in-addr", "Address", &l.addr, false, "192.168.0.5"))
        .child(field("let-in-code", "Code", &l.code, true, "XXXX-XXXX-XXXX-XXXX"))
        .children(match &l.result {
            Some(Err(e)) => Some(div().text_size(z(text_size::SM)).text_color(t.state.error).child(e.clone())),
            _ => None,
        })
        .child(div().text_size(z(text_size::XS)).text_color(t.text.dim).child(format!(
            "Adds its ssh key to {key_in}, for Dirigent only: no shell or port forwarding, and nothing at all while \
             Dirigent is closed. Take it out again in Settings → Remote. No port is opened here."
        )))
        .child(
            div()
                .flex()
                .justify_end()
                .gap(z(space::SM))
                .child(
                    ui::button("let-in-cancel", "Cancel", false, true)
                        .on_click(cx.listener(|w, _: &ClickEvent, window, cx| w.close_modal(window, cx))),
                )
                .child(
                    ui::button("let-in-ok", if l.busy { "Pairing…" } else { "Let in" }, true, ready)
                        .when(ready, |b| b.on_click(cx.listener(|w, _: &ClickEvent, _, cx| w.let_in(cx)))),
                ),
        )
        .into_any_element()
    }

    /// Every connected host, in the order they were connected.
    pub(super) fn hosts(&self) -> Vec<&Remote> {
        let mut all: Vec<&Remote> = self.remote.iter().chain(&self.parked).collect();
        all.sort_by_key(|r| r.no);
        all
    }

    /// The host whose session has the header and the panels: its terminal is in the main area, or a table over it.
    pub(super) fn host_in_front(&self) -> Option<&Remote> {
        self.remote.as_ref().filter(|r| r.shown && matches!(self.overlay, None | Some(super::Overlay::Table(_))))
    }

    fn host_mut(&mut self, no: u32) -> Option<&mut Remote> {
        self.remote.iter_mut().chain(&mut self.parked).find(|r| r.no == no)
    }

    /// Makes host `no` the one the main area and the panels show, keeping whether a host is shown at all.
    pub(super) fn front_host(&mut self, no: u32, window: &mut Window, cx: &mut Context<Self>) {
        let Some(i) = self.parked.iter().position(|r| r.no == no) else { return };
        let next = self.parked.remove(i);
        self.swap_front(next, window, cx);
    }

    /// A host that connected behind another one has no session attached yet: the one to show.
    fn attach_first(&mut self, cx: &mut Context<Self>) {
        let Some(r) = &self.remote else { return };
        if r.attached().is_none()
            && let Some(tab) = r.first()
        {
            self.remote_attach(tab, cx);
        }
    }

    /// Parks the host in front (it stays connected, its unsaved edits too) and puts `next` there.
    fn swap_front(&mut self, mut next: Remote, window: &mut Window, cx: &mut Context<Self>) {
        // A dialog about the other host would act on this one.
        if matches!(
            &self.modal,
            Some(Modal::RemoteCommit { .. } | Modal::RemoteRename { .. })
                | Some(Modal::Confirm {
                    then: Then::RemoteSwitch(..) | Then::RemoteDiscard(_) | Then::Leave(Leave::Host(_)),
                    ..
                })
        ) || matches!(&self.modal, Some(Modal::Branches(b)) if b.remote.is_some())
            || matches!(&self.modal, Some(Modal::Setup(s)) if s.host.is_some())
        {
            self.close_modal(window, cx);
        }
        next.parked = false;
        let shown = self.remote.as_ref().is_some_and(|r| r.shown);
        // Its session is attached right after this, once it has listed them.
        let listed = next.status.is_none() && !next.sessions.is_empty();
        let ready = next.client.is_some() && (next.attached().is_some() || listed);
        if let Some(mut old) = self.remote.take() {
            (next.shown, next.list) = (old.shown, old.list);
            (old.shown, old.parked, old.search, old.confirm_close) = (false, true, None, None);
            self.parked.push(old);
        }
        self.remote = Some(next);
        // They show the other host's.
        self.search_panel.update(cx, |p, cx| p.host_changed(ready, cx));
        // Over a local session it is that one's.
        if shown && matches!(self.overlay, Some(super::Overlay::Table(_))) {
            self.drop_overlay();
        }
        self.mark_dirty(cx);
        self.focus_main(window, cx);
        cx.notify();
    }

    /// A click on a host's session: its host in front, the session in the main area.
    pub(super) fn show_host_session(&mut self, no: u32, tab: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.front_host(no, window, cx);
        self.remote_attach(tab, cx);
        self.show_remote(true, window, cx);
    }

    /// ssh to `dest` running the attach helper, its events coming to `host_event` as host `no`'s.
    fn start_client(
        no: u32,
        dest: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Option<Arc<Client>>, Option<String>, Task<()>) {
        match Client::connect(dest) {
            Ok((client, events)) => {
                let task = cx.spawn_in(window, async move |this, cx| {
                    while let Ok(ev) = events.recv().await {
                        if this.update_in(cx, |w, window, cx| w.host_event(no, ev, window, cx)).is_err() {
                            return;
                        }
                    }
                });
                (Some(Arc::new(client)), Some(format!("Connecting to {dest}…")), task)
            }
            Err(e) => (None, Some(e), Task::ready(())),
        }
    }

    /// Shows `dest`'s sessions: connects to it, or brings the connection there is to the front.
    pub(crate) fn connect_remote(&mut self, dest: String, window: &mut Window, cx: &mut Context<Self>) {
        match self.hosts().iter().find(|r| r.dest == dest).map(|r| r.no) {
            Some(no) => {
                self.front_host(no, window, cx);
                self.reconnect_host(no, window, cx);
            }
            None => {
                let new = self.new_host(dest, window, cx);
                self.swap_front(new, window, cx);
            }
        }
        if let Some(r) = &mut self.remote {
            (r.shown, r.list) = (true, true);
        }
        self.attach_first(cx);
        self.drop_overlay();
        self.mark_dirty(cx);
        cx.notify();
    }

    /// Connects behind the host in front (at start, to those that were connected).
    pub(super) fn connect_parked(&mut self, dest: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.remote.is_some() && !self.hosts().iter().any(|r| r.dest == dest) {
            let new = self.new_host(dest, window, cx);
            self.parked.push(new);
        }
    }

    fn new_host(&mut self, dest: String, window: &mut Window, cx: &mut Context<Self>) -> Remote {
        let no = self.hosts_made.get();
        self.hosts_made.set(no + 1);
        let (client, status, task) = Self::start_client(no, &dest, window, cx);
        Remote {
            no,
            parked: true,
            name: self.host_name(&dest),
            dest,
            client,
            sessions: Vec::new(),
            limits: (None, None),
            changes: None,
            picked: HashSet::new(),
            diff: None,
            tree_of: None,
            dirs: HashMap::new(),
            expanded: HashSet::new(),
            tree_scroll: UniformListScrollHandle::new(),
            file: None,
            edit: None,
            reads: 0,
            stale: 0,
            goto: None,
            code: None,
            code_scroll: UniformListScrollHandle::new(),
            git: None,
            search: None,
            search_id: 0,
            view: None,
            want: None,
            status,
            shown: false,
            list: false,
            confirm_close: None,
            last: None,
            retries: 0,
            _retry: None,
            _task: task,
        }
    }

    /// The connection again, keeping what is shown (Reconnect, or on its own after the connection broke).
    pub(super) fn reconnect_host(&mut self, no: u32, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dest) = self.host_mut(no).filter(|r| r.client.is_none()).map(|r| r.dest.clone()) else { return };
        let (client, status, task) = Self::start_client(no, &dest, window, cx);
        if let Some(r) = self.host_mut(no) {
            (r.client, r.status, r._task, r._retry) = (client, status, task, None);
        }
        cx.notify();
    }

    /// Disconnects the host in front; another connected one takes its place, this machine's sessions the screen.
    pub(super) fn disconnect_remote(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.unsaved(Leave::Host(Box::new(Self::disconnect_remote)), window, cx) {
            return;
        }
        let gone = self.remote.take();
        let list = gone.as_ref().is_some_and(|r| r.list);
        if let Some(r) = gone {
            self.db_panel.update(cx, |p, cx| p.host_ended(&r.dest, cx));
        }
        if let Some(mut next) = self.parked.pop() {
            (next.parked, next.list) = (false, list);
            self.remote = Some(next);
        }
        self.mark_dirty(cx);
        self.focus_main(window, cx);
        cx.notify();
    }

    /// A host's x in the Sessions panel.
    fn disconnect_host(&mut self, no: u32, window: &mut Window, cx: &mut Context<Self>) {
        match self.parked.iter().position(|r| r.no == no) {
            // Nothing of it to lose: what's on screen stays.
            Some(i) if !self.parked[i].edit.as_ref().is_some_and(|e| e.read(cx).dirty()) => {
                let r = self.parked.remove(i);
                self.db_panel.update(cx, |p, cx| p.host_ended(&r.dest, cx));
                self.mark_dirty(cx);
                cx.notify();
            }
            _ => {
                self.front_host(no, window, cx);
                self.disconnect_remote(window, cx);
            }
        }
    }

    /// Shows the remote session (true) or the active local one.
    pub(super) fn show_remote(&mut self, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(r) = &mut self.remote else { return };
        r.shown = on;
        if on {
            self.attach_first(cx);
            self.drop_overlay();
        }
        self.focus_main(window, cx);
        cx.notify();
    }

    /// The `+` of a project there: the setup dialog or a session right away, as `plus_opens` has it for the ones here.
    pub(super) fn remote_plus(
        &mut self,
        root: Option<String>,
        group: Option<u64>,
        shift: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match root {
            Some(dir) if self.settings.plus_opens.claude(false, shift).is_none() => {
                self.attach_first(cx); // what the dialog leaves on screen when it is cancelled
                self.open_remote_setup(dir, group, window, cx)
            }
            root => self.remote_new(root.unwrap_or_default(), group, window, cx),
        }
    }

    /// Whether forgetting the host asks first: it has something saved that can't be had back.
    pub(crate) fn forget_asks(&self, host: &str) -> bool {
        self.remote_projects.get(host).is_some_and(|p| forgets(p).is_some())
    }

    /// Forget, in the settings or the Connect… dialog.
    pub(crate) fn ask_forget_host(&mut self, host: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(body) = self.remote_projects.get(host).and_then(forgets) else {
            return self.forget_host(host, cx);
        };
        self.modal = Some(Modal::Confirm {
            title: format!("Forget {}?", self.host_name(host)),
            body,
            files: Vec::new(),
            ok: "Forget",
            danger: true,
            then: Then::ForgetHost(host.to_string()),
        });
        window.focus(&self.focus, cx);
        cx.notify();
    }

    pub(super) fn forget_host(&mut self, host: &str, cx: &mut Context<Self>) {
        self.remote_hosts.retain(|h| h != host);
        self.remote_names.remove(host);
        // Its database connections, their passwords, and the SQL history.
        let projects = self.remote_projects.remove(host).unwrap_or_default();
        let saved = projects.0.iter().flat_map(|p| p.dbs.iter()).filter(|s| s.kind != crate::db::Kind::Sqlite);
        let keys: HashSet<String> = saved.map(|s| s.key()).filter(|k| !self.db_key_used(k)).collect();
        if !keys.is_empty() {
            let gone = cx.background_executor().spawn(async move {
                let mut result = Ok(());
                for key in keys {
                    result = result.and(crate::keyring::delete(&key).await);
                }
                result
            });
            cx.spawn(async move |this, cx| {
                if let Err(e) = gone.await {
                    let _ = this.update(cx, |w, cx| w.flash(format!("The passwords weren't deleted: {e}"), cx));
                }
            })
            .detach();
        }
        self.db_panel.update(cx, |p, cx| p.host_forgotten(host, cx));
        if self.settings.remote_start == host {
            self.change_settings(|s| s.remote_start = "last".into(), cx);
        }
        self.sync_settings_view(cx);
        self.mark_dirty(cx);
        cx.notify();
    }

    /// A new session on the host in `dir` ("": where its last one opened), attached as soon as it's there.
    pub(super) fn remote_new(&mut self, dir: String, group: Option<u64>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(c) = self.remote.as_ref().and_then(|r| r.client.clone()) else { return };
        if let Some(r) = &mut self.remote {
            r.want = Some(NEW);
        }
        c.send(&match group {
            Some(group) => Msg::NewIn(group, dir),
            None => Msg::New(dir),
        });
        self.show_remote(true, window, cx);
    }

    /// A changed file's diff from the host, over the terminal; `None` closes it.
    pub(super) fn remote_diff(&mut self, path: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let to = path.clone();
        if path.is_some()
            && self.unsaved(Leave::Host(Box::new(move |w, window, cx| w.remote_diff(to, window, cx))), window, cx)
        {
            return;
        }
        let Some(r) = &mut self.remote else { return };
        match (path, r.changes.as_ref().map(|c| c.tab), &r.client) {
            (Some(path), Some(tab), Some(c)) => {
                c.send(&Msg::DiffOf(tab, path.clone()));
                // Shown with its lines once they arrive.
                r.diff = Some(crate::remote::FileDiff { tab, path, ..Default::default() });
                r.close_file();
                r.set_code(None);
                r.shown = true;
            }
            _ => r.diff = None,
        }
        self.focus_main(window, cx);
        cx.notify();
    }

    /// A commit or push in the host session `tab`'s repo, unless another one is shown by now.
    pub(super) fn remote_git(&mut self, tab: u64, m: Msg, window: &mut Window, cx: &mut Context<Self>) {
        let Some(r) = &mut self.remote else { return };
        r.git = Some(match &r.client {
            Some(c) if r.attached() == Some(tab) => {
                c.send(&m);
                None
            }
            _ => Some((false, "Nothing was done: the connection or the shown session changed.".into())),
        });
        self.focus_main(window, cx);
        cx.notify();
    }

    /// The branch picker's choice on the host: b'l' local, b'r' remote (tracking), b'c' new.
    pub(super) fn remote_switch(
        &mut self,
        tab: u64,
        how: u8,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_modal(window, cx);
        let Some(r) = &mut self.remote else { return };
        if let Some(c) = &r.client {
            c.send(&Msg::Switch(tab, how, name));
            r.git = Some(None);
        }
        cx.notify();
    }

    /// A host session's name, edited in its row (its pencil, F2).
    pub(super) fn remote_rename(&mut self, host: u32, tab: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(r) = self.host_mut(host) else { return };
        let Some(was) = r.sessions.iter().find(|s| s.id == tab).map(|s| s.title.clone()) else { return };
        if !r.client.as_ref().is_some_and(|c| c.manages()) {
            let text = format!("The Dirigent on {} is too old for this: update it there", r.name);
            return self.flash(text, cx);
        }
        self.show_remote_list(true, cx);
        self.modal = Some(Modal::RemoteRename { host, tab, edit: LineEdit::new(was.clone()), was });
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// The row's field is done (Enter, or a click outside it).
    pub(super) fn remote_renamed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Modal::RemoteRename { host, tab, edit, was }) = self.modal.take() else { return };
        let name = edit.text.trim();
        if name != was.trim()
            && let Some(r) = self.host_mut(host)
            && let Some(c) = &r.client
        {
            c.send(&Msg::Rename(tab, name.to_string()));
            // Shown at once; the host's list says the same within a second (and the automatic name).
            if let Some(s) = r.sessions.iter_mut().find(|s| s.id == tab && !name.is_empty()) {
                s.title = name.to_string();
            }
        }
        self.close_modal(window, cx);
    }

    /// Images pasted into the host session on screen, one after the other.
    pub(crate) fn remote_paste_images(&mut self, images: Vec<Vec<u8>>, cx: &mut Context<Self>) {
        let Some(r) = &self.remote else { return };
        let (Some((tab, _)), Some(c)) = (&r.view, &r.client) else { return };
        if !c.takes_images() {
            let text = format!("The Dirigent on {} is too old for this: update it there", r.name);
            return self.flash(text, cx);
        }
        let one = images.len() == 1;
        let failed = c.paste_images(*tab, images);
        self.flash(format!("Sending {} to {}…", if one { "the image" } else { "the screenshots" }, r.name), cx);
        cx.spawn(async move |this, cx| {
            while let Ok(why) = failed.recv().await {
                let _ = this.update(cx, |w, cx| w.flash(why, cx));
            }
        })
        .detach();
    }

    /// A changed file's trash button there: asks first.
    fn ask_remote_discard(&mut self, path: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(r) = &self.remote else { return };
        let Some(c) = &r.changes else { return };
        let Some(f) = c.files.iter().find(|f| f.path == path) else { return };
        let (what, body) = match f.kind {
            '?' => ("", "The untracked file goes to the trash there."),
            _ => (
                "all changes in ",
                "Staged and unstaged changes go back to the last commit (HEAD). Files the last commit doesn't have go to the trash there.",
            ),
        };
        self.modal = Some(Modal::Confirm {
            title: format!("Discard {what}{path} on {}?", r.name),
            body: body.into(),
            files: Vec::new(),
            ok: "Discard",
            danger: true,
            then: Then::RemoteDiscard(crate::remote::Discard { tab: c.tab, root: c.root.clone(), paths: vec![path] }),
        });
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// The Search panel's query on the host while a host session is shown: None when it isn't (search here).
    pub fn remote_search(&mut self, q: &git::search::Query) -> Option<async_channel::Receiver<crate::remote::Found>> {
        let r = self.remote.as_mut().filter(|r| r.shown)?;
        let (tab, c) = (r.attached()?, r.client.as_ref()?);
        r.search_id += 1;
        let req = crate::remote::SearchReq {
            id: r.search_id,
            text: q.text.clone(),
            regex: q.regex,
            case: q.case,
            word: q.word,
        };
        c.send(&Msg::Search(tab, req));
        let (tx, rx) = async_channel::bounded(1);
        r.search = Some((r.search_id, tx));
        Some(rx)
    }

    /// The Commit all… dialog's Commit (Enter); without a message it stays open.
    pub(super) fn remote_commit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Modal::RemoteCommit { tab, root, files, edit }) = &self.modal else { return };
        let (tab, message) = (*tab, edit.text.trim().to_string());
        if !message.is_empty() {
            let new = self.remote.as_ref().and_then(|r| r.client.as_ref()).is_some_and(|c| c.commits_files());
            let m = if files.is_some() || new {
                let (root, paths) = (root.clone(), files.clone());
                Msg::CommitFiles(crate::remote::CommitFiles { tab, root, message, paths })
            } else {
                Msg::Commit(tab, message)
            };
            self.modal = None;
            self.remote_git(tab, m, window, cx);
        }
    }

    /// Opens it for the ticked files, or for every change.
    pub(super) fn ask_remote_commit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(c) = self.remote.as_ref().and_then(|r| r.changes.as_ref()) else { return };
        let paths = self.remote_picked();
        let files = (!paths.is_empty()).then_some(paths);
        self.modal = Some(Modal::RemoteCommit { tab: c.tab, root: c.root.clone(), files, edit: LineEdit::new("") });
        window.focus(&self.focus, cx); // the dialog's keys, not the terminal's
        cx.notify();
    }

    /// The ticked files, in the list's order; none when the host can only commit all.
    fn remote_picked(&self) -> Vec<String> {
        let Some(r) = self.remote.as_ref().filter(|r| r.client.as_ref().is_some_and(|c| c.commits_files())) else {
            return Vec::new();
        };
        let listed = r.changes.iter().flat_map(|c| &c.files).map(|f| &f.path);
        listed.filter(|p| r.picked.contains(*p)).cloned().collect()
    }

    /// The dialog behind Commit all… / Commit 2 files….
    pub(super) fn remote_commit_view(
        &self,
        card: gpui::Div,
        picked: Option<&[String]>,
        edit: &LineEdit,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let t = theme::get();
        let ready = !edit.text.trim().is_empty();
        let dest = self.remote.as_ref().map_or("", |r| r.name.as_str());
        let (what, note) = match picked {
            Some(p) => (
                files_n(p.len()),
                "Only these, with all their changes. Anything else staged there stays staged, not committed.",
            ),
            None => (
                "every change".to_string(),
                "All changed and new files in this session's repository there, as git add -A would take them.",
            ),
        };
        card.child(div().font_weight(FontWeight::SEMIBOLD).child(format!("Commit {what} on {dest}")))
            .child(div().text_size(z(text_size::SM)).text_color(t.text.muted).child(note))
            .children(picked.map(|p| {
                div()
                    .id("remote-commit-files")
                    .max_h(z(240.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(z(space::XXS))
                    .text_size(z(text_size::SM))
                    .children(p.iter().map(|p| div().flex_none().truncate().child(p.clone())))
            }))
            .child(super::view::text_field(edit))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap(z(space::SM))
                    .child(
                        ui::button("remote-commit-cancel", "Cancel", false, true)
                            .on_click(cx.listener(|w, _: &ClickEvent, window, cx| w.close_modal(window, cx))),
                    )
                    .child(ui::button("remote-commit-ok", "Commit", true, ready).when(ready, |b| {
                        b.on_click(cx.listener(|w, _: &ClickEvent, window, cx| w.remote_commit(window, cx)))
                    })),
            )
            .into_any_element()
    }

    /// A click on a folder in the Files panel: opens or closes it.
    fn remote_toggle_dir(&mut self, rel: String, cx: &mut Context<Self>) {
        let Some(r) = &mut self.remote else { return };
        if !r.expanded.remove(&rel) {
            if let (Some(tab), Some(c)) = (r.tree_of, &r.client) {
                c.send(&Msg::ListDir(tab, rel.clone()));
            }
            r.expanded.insert(rel);
        }
        cx.notify();
    }

    /// A file there over the terminal (at a line, 1-based); `None` closes it.
    pub fn remote_open(&mut self, rel: Option<String>, line: Option<u32>, window: &mut Window, cx: &mut Context<Self>) {
        // Open already: only the line.
        if let Some(r) = &mut self.remote
            && let (Some(e), Some(f)) = (r.edit.clone(), &r.file)
            && rel.as_ref() == Some(&f.rel)
            && r.attached() == Some(f.tab)
            && !e.read(cx).host.as_ref().is_some_and(|h| h.moved)
        {
            r.shown = true;
            if let Some(l) = line {
                e.update(cx, |v, cx| v.go_to_line(l as usize, cx));
            }
            self.focus_main(window, cx);
            return cx.notify();
        }
        let to = rel.clone();
        if self.unsaved(Leave::Host(Box::new(move |w, window, cx| w.remote_open(to, line, window, cx))), window, cx) {
            return;
        }
        let Some(r) = &mut self.remote else { return };
        match (rel, r.attached(), &r.client) {
            (Some(rel), Some(tab), Some(c)) => {
                c.send(&Msg::ReadFile(tab, rel.clone()));
                r.close_file();
                r.file = Some(crate::remote::FileText { tab, rel, ..Default::default() });
                r.diff = None;
                r.goto = line;
                r.set_code(None);
                r.shown = true;
            }
            _ => r.close_file(),
        }
        self.focus_main(window, cx);
        cx.notify();
    }

    /// Ctrl+S in a host's file: sent to the host (`Event::Saved` answers); false when there is no connection.
    pub fn remote_save(&mut self, q: crate::remote::Save) -> bool {
        // Not while still connecting: the host hasn't said that it saves.
        let Some(c) = self.remote.as_ref().and_then(|r| r.client.as_ref()).filter(|c| c.saves()) else { return false };
        c.send(&Msg::Save(q));
        true
    }

    /// The Files panel while the host is shown: the attached session's directory there, as the local tree looks.
    pub(super) fn remote_files(&self, r: &Remote, cx: &mut Context<Self>) -> gpui::AnyElement {
        let t = theme::get();
        let Some(root) = r.dirs.get("").filter(|_| r.tree_of.is_some() && r.tree_of == r.attached()) else {
            return ui::note(match (&r.client, r.attached()) {
                (None, _) => "Not connected",
                (_, Some(_)) => "Loading…",
                _ => "Pick a session on the host",
            })
            .into_any_element();
        };
        let info = r.sessions.iter().find(|s| Some(s.id) == r.tree_of);
        let name = info.map(|s| s.root.as_deref().unwrap_or(&s.cwd)).unwrap_or_default();
        let name = name.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or_default().to_string();
        let rows = r.tree();
        let open = r.open().map(|(p, _)| p.to_string());
        let expanded = r.expanded.clone();
        let list = uniform_list(
            "remote-tree",
            rows.len(),
            cx.processor(move |_, range: std::ops::Range<usize>, _, cx| {
                let t = theme::get();
                range
                    .map(|ix| {
                        let (depth, rel, name, is_dir, ignored) = rows[ix].clone();
                        let (chevron, glyph) = match (is_dir, expanded.contains(&rel)) {
                            (true, true) => (Some(icon::CHEVRON_DOWN), icon::FOLDER_OPEN),
                            (true, false) => (Some(icon::CHEVRON_RIGHT), icon::FOLDER),
                            (false, _) => (None, ui::file_icon(&name)),
                        };
                        let color = match (ignored, is_dir) {
                            (true, _) => t.text.faint,
                            (_, true) => t.file.folder,
                            _ => ui::file_color(&name),
                        };
                        let active = open.as_deref() == Some(rel.as_str());
                        div()
                            .id(("remote-entry", ix))
                            .w_full()
                            .overflow_hidden()
                            .h(z(height::list_row()))
                            .pl(z(space::MD + 14. * depth as f32))
                            .pr(z(space::MD))
                            .flex()
                            .items_center()
                            .gap(z(space::XS))
                            .cursor_pointer()
                            .text_size(z(text_size::MD))
                            .when(active, |d| d.bg(t.bg.selected))
                            .when(!active, |d| d.hover(|s| s.bg(t.bg.hover)))
                            .child(match chevron {
                                Some(c) => ui::icon(c, 12., t.text.dim).into_any_element(),
                                None => div().flex_none().w(z(12.)).into_any_element(),
                            })
                            .child(ui::file_glyph(if is_dir { "" } else { &name }, 14., ui::icon(glyph, 14., color)))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(if ignored { t.text.faint } else { t.text.primary })
                                    .child(name),
                            )
                            .on_click(cx.listener(move |w, _: &ClickEvent, window, cx| {
                                if is_dir {
                                    w.remote_toggle_dir(rel.clone(), cx);
                                } else {
                                    w.remote_open(Some(rel.clone()), None, window, cx);
                                }
                            }))
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&r.tree_scroll)
        .size_full();
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(z(space::SM))
                    .h(z(height::list_row()))
                    .px(z(space::LG))
                    .text_size(z(text_size::XS))
                    .text_color(t.text.muted)
                    .child(ui::icon(icon::FOLDER_OPEN, 12., t.text.dim))
                    .child(div().flex_1().min_w_0().truncate().child(name)),
            )
            .child(match &root.error {
                Some(e) => ui::note(e.clone()).into_any_element(),
                None if root.entries.is_empty() => ui::note("Empty directory").into_any_element(),
                None => div().flex_1().min_h_0().child(list).into_any_element(),
            })
            .into_any_element()
    }

    /// The Changes panel while the host is shown: the attached session's changed files there, laid out as the local
    /// panel: branch and Push, the files, Commit all… at the bottom.
    pub(super) fn remote_changes(&self, r: &Remote, cx: &mut Context<Self>) -> gpui::AnyElement {
        let t = theme::get();
        let attached = r.attached();
        let Some(c) = r.changes.as_ref().filter(|c| Some(c.tab) == attached) else {
            let why = match &r.client {
                Some(_) => "No repository for this session on the host",
                None => "Not connected",
            };
            return ui::note(why).into_any_element();
        };
        let open = r.diff.as_ref().map(|d| d.path.as_str());
        let n = c.files.len() + c.more;
        let busy = r.git == Some(None);
        let tab = c.tab;
        // An older host only commits all.
        let picks = r.client.as_ref().is_some_and(|c| c.commits_files());
        let picked = self.remote_picked().len();
        let discards = !busy && r.client.as_ref().is_some_and(|c| c.manages());
        let rows = c.files.iter().enumerate().map(|(i, f)| {
            let (dir, name) = match f.path.rsplit_once('/') {
                Some((d, n)) => (format!("{d}/"), n.to_string()),
                None => (String::new(), f.path.clone()),
            };
            let path = f.path.clone();
            let active = open == Some(f.path.as_str());
            div()
                .id(("remote-change", i))
                .group("remote-change")
                .flex()
                .flex_none()
                .items_center()
                .gap(z(space::SM))
                .h(z(height::list_row()))
                .mx(z(space::XS))
                .px(z(space::MD))
                .rounded(z(radius::MD))
                .cursor_pointer()
                .when(active, |d| d.bg(t.bg.selected))
                .when(!active, |d| d.hover(|s| s.bg(t.bg.hover)))
                .on_click(cx.listener(move |w, _: &ClickEvent, window, cx| {
                    w.remote_diff(Some(path.clone()), window, cx);
                }))
                .when(picks, |d| {
                    let (on, path) = (r.picked.contains(&f.path), f.path.clone());
                    d.child(
                        div()
                            .id(("remote-pick", i))
                            .flex_none()
                            .p(z(2.))
                            .cursor_pointer()
                            // As in the local panel: an empty box shows on hover (and on the open file).
                            .when(!on && !active, |d| d.invisible().group_hover("remote-change", |s| s.visible()))
                            .child(ui::checkbox(if on { ui::Check::On } else { ui::Check::Off }))
                            .tooltip(ui::tip(if on {
                                "Click to leave it out"
                            } else {
                                "Click to commit only ticked files"
                            }))
                            .on_click(cx.listener(move |w, _: &ClickEvent, _, cx| {
                                cx.stop_propagation();
                                w.remote_pick(std::slice::from_ref(&path), !on, cx);
                            })),
                    )
                })
                .child(ui::file_glyph(&name, 14., ui::icon(ui::file_icon(&name), 14., theme::git_kind(f.kind))))
                .child(shrink(div().min_w_0().truncate().text_color(t.text.primary), 1.).child(name))
                .child(
                    shrink(
                        div().flex_grow(1.).min_w_0().truncate().text_size(z(text_size::XS)).text_color(t.text.dim),
                        10_000.,
                    )
                    .child(dir),
                )
                .when(discards, |d| {
                    let path = f.path.clone();
                    d.child(
                        div()
                            .id(("remote-discard", i))
                            .flex_none()
                            .invisible()
                            .group_hover("remote-change", |s| s.visible())
                            .p(z(2.))
                            .rounded(z(radius::SM))
                            .cursor_pointer()
                            .hover(|s| s.bg(t.bg.elevated))
                            .child(ui::icon(icon::TRASH, 12., t.text.muted))
                            .tooltip(ui::tip("Discard changes…"))
                            .on_click(cx.listener(move |w, _: &ClickEvent, window, cx| {
                                cx.stop_propagation();
                                w.ask_remote_discard(path.clone(), window, cx);
                            })),
                    )
                })
                .child(div().flex_none().text_size(z(text_size::XS)).child(ui::line_counts(f.lines)))
        });
        let sum = c.files.iter().filter_map(|f| f.lines).fold((0, 0), |a, l| (a.0 + l.0, a.1 + l.1));
        let result = match &r.git {
            Some(None) => Some((t.text.muted, "Running…".to_string())),
            Some(Some((ok, text))) => {
                // The line that says why, not the hints git prints after it.
                let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
                let why = lines.clone().find(|l| l.starts_with("fatal:") || l.starts_with("error:"));
                let line = why.or(lines.next()).unwrap_or_default().to_string();
                Some((if *ok { t.text.muted } else { t.state.needs_you }, line))
            }
            None => None,
        };
        let can = n > 0 && !busy;
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(z(space::SM))
                    .px(z(space::MD))
                    .py(z(space::SM))
                    .child(
                        bar_button("remote-branch", false)
                            .flex_1()
                            .min_w_0()
                            .child(ui::icon(icon::BRANCH, 13., t.accent))
                            .child(div().flex_1().min_w_0().truncate().child(c.branch.clone()))
                            .child(ui::icon(icon::CHEVRON_DOWN, 12., t.text.dim))
                            .tooltip(ui::tip(crate::keys::sub("Switch or create a branch there (Ctrl+Shift+O)")))
                            .on_click(cx.listener(|w, _: &ClickEvent, window, cx| w.open_branches(window, cx))),
                    )
                    .child(
                        bar_button("remote-push", false)
                            .child("Push")
                            .tooltip(ui::tip(format!("git push on {}", r.name)))
                            .map(|b| match busy {
                                true => b.text_color(t.text.faint).cursor_not_allowed(),
                                false => b.on_click(cx.listener(move |w, _: &ClickEvent, window, cx| {
                                    w.remote_git(tab, Msg::Push(tab), window, cx)
                                })),
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(z(space::SM))
                    .h(z(height::list_row()))
                    .px(z(space::LG))
                    .text_size(z(text_size::XS))
                    .text_color(t.text.muted)
                    .when(picks && n > 0, |d| {
                        let all = picked == c.files.len();
                        let state = match picked {
                            0 => ui::Check::Off,
                            _ if all => ui::Check::On,
                            _ => ui::Check::Partial,
                        };
                        d.child(
                            div()
                                .id("remote-pick-all")
                                .flex_none()
                                .p(z(2.))
                                .cursor_pointer()
                                .child(ui::checkbox(state))
                                .tooltip(ui::tip(if all { "Untick all files" } else { "Tick all listed files" }))
                                .on_click(cx.listener(move |w, _: &ClickEvent, _, cx| {
                                    let listed = w.remote.iter().filter_map(|r| r.changes.as_ref());
                                    let paths: Vec<_> = listed.flat_map(|c| &c.files).map(|f| f.path.clone()).collect();
                                    w.remote_pick(&paths, !all, cx);
                                })),
                        )
                    })
                    .child(if n == 0 { "No changes".to_string() } else { files_n(n) })
                    .when(n > 0, |d| d.child(ui::line_counts(Some(sum)))),
            )
            .child(
                div()
                    .id("remote-changes")
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .overflow_y_scroll()
                    .children(rows)
                    .when(c.more > 0, |d| d.child(ui::note(format!("+{} more files not listed", c.more)))),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_none()
                    .gap(z(space::SM))
                    .p(z(space::MD))
                    .border_t_1()
                    .border_color(t.border.subtle)
                    .child(div().flex_1().min_w_0().children(result.map(|(color, text)| {
                        div()
                            .id("remote-git-result")
                            .truncate()
                            .text_size(z(text_size::XS))
                            .text_color(color)
                            .tooltip(ui::tip(text.clone()))
                            .child(text)
                    })))
                    .child(
                        bar_button("remote-commit", can)
                            .child(match picked {
                                0 => "Commit all…".to_string(),
                                n => format!("Commit {}…", files_n(n)),
                            })
                            .map(|b| match can {
                                false => b.text_color(t.text.faint).cursor_not_allowed(),
                                true => b.on_click(
                                    cx.listener(|w, _: &ClickEvent, window, cx| w.ask_remote_commit(window, cx)),
                                ),
                            }),
                    ),
            )
            .into_any_element()
    }

    /// Ticks or unticks changed files for the next commit there.
    pub(super) fn remote_pick(&mut self, paths: &[String], on: bool, cx: &mut Context<Self>) {
        let Some(r) = &mut self.remote else { return };
        for p in paths {
            match on {
                true => drop(r.picked.insert(p.clone())),
                false => drop(r.picked.remove(p)),
            }
        }
        cx.notify();
    }

    /// A host session's x: closes it there; asks first (a second click) when an agent runs in it.
    pub(super) fn remote_close(&mut self, no: u32, tab: u64, cx: &mut Context<Self>) {
        let Some(r) = self.host_mut(no) else { return };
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

    /// The host's bar over the shown session ("Resume Claude session?") here too.
    fn remote_banner(&self, cx: &mut Context<Self>) {
        let Some(r) = &self.remote else { return };
        if let Some((tab, view)) = &r.view
            && let Some(s) = r.sessions.iter().find(|s| s.id == *tab)
        {
            view.update(cx, |v, cx| v.set_banner(s.banner.clone(), cx));
        }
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

    /// An event of host `no`'s connection. One behind the front host is handled in its place for the moment.
    fn host_event(&mut self, no: u32, ev: Event, window: &mut Window, cx: &mut Context<Self>) {
        let Some(i) = self.parked.iter().position(|r| r.no == no) else {
            return self.on_remote_event(ev, window, cx);
        };
        // Answers for a dialog that was closed when it went behind.
        if matches!(ev, Event::BranchList(_) | Event::ProjectInfo(_) | Event::Created(_)) {
            return;
        }
        let it = self.parked.remove(i);
        let front = self.remote.replace(it);
        self.remote_event(ev, window, cx);
        if let Some(it) = std::mem::replace(&mut self.remote, front) {
            self.parked.insert(i, it);
        }
    }

    /// `remote_event`, and the keys to the editor when that brought it on screen (or took it away).
    pub(super) fn on_remote_event(&mut self, ev: Event, window: &mut Window, cx: &mut Context<Self>) {
        let edit = |w: &Self| w.remote.as_ref().filter(|r| r.shown).and_then(|r| r.shown_edit()).map(|e| e.entity_id());
        let before = edit(self);
        // Not while something else has the keys (a panel's field).
        let held = window.focused(cx).is_none_or(|f| self.main_focus(cx) == Some(f));
        self.remote_event(ev, window, cx);
        if held && edit(self) != before && self.overlay.is_none() && self.modal.is_none() {
            self.focus_main(window, cx);
        }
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
                // Ticks stay on files still changed in that repo.
                let same = r.changes.as_ref().is_some_and(|o| (o.tab, &o.root) == (c.tab, &c.root));
                let now: HashSet<&str> = c.files.iter().filter(|_| same).map(|f| f.path.as_str()).collect();
                r.picked.retain(|p| now.contains(p.as_str()));
                r.changes = Some(c);
                r.read_tree(); // files may have come or gone
                r.read_edit();
                cx.notify();
            }
            Event::BranchList(l) => {
                if let Some(Modal::Branches(b)) = &mut self.modal
                    && b.remote == Some(l.tab)
                {
                    b.all = Some(l.list.map(|v| {
                        v.into_iter()
                            .map(|b| git::write::Branch {
                                name: b.name,
                                remote: b.remote,
                                current: b.current,
                                upstream: None,
                                ab: b.ab,
                            })
                            .collect()
                    }));
                    self.branches_refilter(cx);
                }
            }
            Event::ProjectInfo(p) => self.remote_project(p, cx),
            Event::Created(made) => self.remote_created(made, window, cx),
            Event::Found(f) => {
                if let Some((id, tx)) = r.search.take() {
                    if id == f.id {
                        let _ = tx.try_send(f);
                    } else {
                        r.search = Some((id, tx));
                    }
                }
            }
            Event::Note(s) => self.flash(s, cx),
            Event::GitDone(g) => {
                if Some(g.tab) == r.attached() {
                    r.git = Some(Some((g.ok, g.text)));
                    cx.notify();
                }
            }
            Event::Dir(d) => {
                if Some(d.tab) == r.tree_of {
                    r.dirs.insert(d.rel.clone(), d);
                    cx.notify();
                }
            }
            Event::File(f)
                if let Some(e) = r.edit.clone()
                    && r.file.as_ref().is_some_and(|w| w.tab == f.tab && w.rel == f.rel) =>
            {
                r.reads = r.reads.saturating_sub(1);
                if r.stale == 0 {
                    e.update(cx, |v, cx| v.host_read(f, cx));
                } else {
                    // Read before the last save, maybe the old text.
                    r.stale -= 1;
                    if r.stale == 0 {
                        r.read_edit();
                    }
                }
            }
            Event::Saved(s) => {
                if let Some(e) = r.edit.clone()
                    && r.file.as_ref().is_some_and(|w| w.tab == s.tab && w.rel == s.rel)
                {
                    if s.version.is_some() {
                        r.stale = r.reads;
                    }
                    e.update(cx, |v, cx| v.host_saved(s, cx));
                }
            }
            Event::File(f) => {
                if r.client.as_ref().is_some_and(|c| c.saves())
                    && r.file.as_ref().is_some_and(|w| w.tab == f.tab && w.rel == f.rel)
                    && let Some(text) = crate::files_panel::HostFile::new(&f)
                {
                    let (ws, m, line) = (cx.entity().downgrade(), &self.metrics, r.goto.take());
                    let edit = cx.new(|cx| FileView::of_host(&f, text, m, ws, cx));
                    if let Some(l) = line {
                        edit.update(cx, |v, cx| v.go_to_line(l as usize, cx));
                    }
                    (r.edit, r.file) = (Some(edit), Some(f));
                    return cx.notify();
                }
                if r.file.as_ref().is_some_and(|w| w.tab == f.tab && w.rel == f.rel) {
                    if let Some(text) = f.text.clone() {
                        // Coloring a big file takes a while: off the UI thread.
                        let rel = f.rel.clone();
                        let code = cx.background_executor().spawn(async move { Code::file(&rel, &text) });
                        let (no, tab, rel) = (r.no, f.tab, f.rel.clone());
                        cx.spawn(async move |this, cx| {
                            let mut code = code.await;
                            let _ = this.update(cx, |w, cx| {
                                let Some(r) = w.host_mut(no) else { return };
                                if r.file.as_ref().is_some_and(|f| f.tab == tab && f.rel == rel) {
                                    code.mark = r.goto.take().map(|l| l.saturating_sub(1) as usize);
                                    if let Some(ix) = code.mark {
                                        r.code_scroll.scroll_to_item(ix, gpui::ScrollStrategy::Center);
                                    }
                                    r.set_code(Some(code));
                                    cx.notify();
                                }
                            });
                        })
                        .detach();
                    }
                    r.file = Some(f);
                    cx.notify();
                }
            }
            Event::Diff(d) => {
                if r.diff.as_ref().is_some_and(|w| w.tab == d.tab && w.path == d.path) {
                    r.set_code(Some(Code::diff(&d.lines)));
                    r.diff = Some(d);
                    cx.notify();
                }
            }
            Event::Limits(l) => {
                r.limits = l;
                cx.notify();
            }
            Event::Sessions(list) => {
                let connected = r.status.take().is_some();
                if r.view.as_ref().is_some_and(|(t, _)| !list.iter().any(|i| i.id == *t)) {
                    r.view = None;
                }
                r.retries = 0;
                // Its agent now needs you or finished: notified as a local one would be.
                let mut notices = Vec::new();
                for s in &list {
                    let was = r.sessions.iter().find(|o| o.id == s.id).map(|o| o.state);
                    let state = match s.state {
                        AgentState::NeedsYou => crate::agent::State::NeedsYou,
                        AgentState::Done => crate::agent::State::Done,
                        _ => continue,
                    };
                    let on = self.settings.remote_notify;
                    let looking = r.shown && r.attached() == Some(s.id);
                    if on
                        && was.is_some_and(|w| w != s.state)
                        && crate::notify::should_notify(state, self.window_active, looking, self.settings.notifications)
                    {
                        let urgent = s.state == AgentState::NeedsYou;
                        notices.push(crate::notify::Notice {
                            tab: r.notice(s.id),
                            title: format!("{} · {}", s.title.chars().take(60).collect::<String>(), r.name),
                            body: if urgent { "Needs your input" } else { "Finished" }.into(),
                            urgent,
                            sound: self.settings.notifications.sound,
                        });
                    }
                }
                r.sessions = list;
                // Not behind another host: attaching takes the session's size there, for nobody.
                let first = (r.attached().is_none() && !r.parked).then(|| r.first()).flatten();
                // Its session is gone: unsaved edits stay on screen, else back to the terminal.
                if let (Some(e), Some(f)) = (&r.edit, &r.file)
                    && !r.sessions.iter().any(|s| s.id == f.tab)
                    && !e.read(cx).dirty()
                {
                    r.close_file();
                }
                // It answered: remembered for Connect… (a mistyped one never gets here).
                let dest = r.dest.clone();
                if connected && self.remote_hosts.first() != Some(&dest) {
                    remember(&mut self.remote_hosts, dest);
                    self.mark_dirty(cx);
                }
                self.remote_banner(cx);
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
                    (v.unix, v.host) = (true, true);
                    v
                });
                // The host fits its terminal to the smaller of its size and this one.
                view.update(cx, |v, _| {
                    v.session.set_visible(true);
                    v.resize_to(self.applied);
                });
                r.view = Some((tab, view));
                if r.last != Some(tab) {
                    r.git = None; // the other session's: its answer isn't shown here
                }
                r.last = Some(tab);
                if r.tree_of != Some(tab) {
                    r.tree_of = Some(tab);
                    r.dirs.clear();
                    r.expanded.clear();
                    r.tree_scroll = UniformListScrollHandle::new();
                }
                r.read_tree();
                if r.file.as_ref().is_some_and(|f| f.tab == tab) {
                    r.read_edit(); // it may have changed while the connection was gone
                }
                let shown = r.shown;
                self.remote_banner(cx);
                if shown {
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
            Event::HostLacks => {
                let text = format!("The Dirigent on {} is too old for this: update it there", r.name);
                self.flash(text, cx);
            }
            Event::Closed(why) => {
                r.client = None;
                r.want = None;
                r.search = None; // its panel stops waiting
                r.git = None;
                r.view = None; // its terminal would offer a restart
                let dest = r.dest.clone();
                self.db_panel.update(cx, |p, cx| p.host_ended(&dest, cx));
                (r.reads, r.stale) = (0, 0);
                if let Some(e) = r.edit.clone() {
                    e.update(cx, |v, cx| v.host_lost(cx));
                }
                if let Some(Modal::Setup(s)) = &mut self.modal
                    && s.host.is_some()
                    && !r.parked
                {
                    s.busy = false;
                    s.error = Some((None, "The connection to the host was lost".into()));
                }
                let why = if why.is_empty() { "Disconnected".to_string() } else { why };
                // Tried again on its own (a laptop asleep, Wi-Fi gone), waiting longer each time; not when the two
                // Dirigents can't talk (versions), the host lets nobody in, or ssh can't run.
                if crate::remote::is_final(&why) {
                    r.status = Some(why);
                } else {
                    let wait = [2, 5, 10, 30][r.retries.min(3) as usize];
                    r.retries += 1;
                    r.status = Some(format!("{why} · reconnecting in {wait} s"));
                    let no = r.no;
                    r._retry = Some(cx.spawn_in(window, async move |this, cx| {
                        cx.background_executor().timer(Duration::from_secs(wait)).await;
                        let _ = this.update_in(cx, |w, window, cx| w.reconnect_host(no, window, cx));
                    }));
                }
            }
        }
        cx.notify();
    }

    /// The host on a tinted chip: the one mark that this is another machine.
    fn host_chip(r: &Remote) -> gpui::Div {
        let t = theme::get();
        let color = if r.client.is_some() { t.accent } else { t.text.muted };
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(z(space::SM))
            .h(z(20.))
            .px(z(space::SM))
            .rounded(z(radius::MD))
            .bg(gpui::Rgba { a: 0.14, ..color })
            .text_size(z(text_size::XS))
            .text_color(color)
            .child(ui::icon(icon::SERVER, 12., color))
            .child(div().max_w(z(200.)).truncate().child(r.name.clone()))
    }

    /// The top of the Sessions panel showing a host: the host, New session, Reconnect and Disconnect; what the
    /// connection is doing on a line below.
    pub(super) fn remote_group(&self, r: &Remote, items: &mut Vec<gpui::AnyElement>, cx: &mut Context<Self>) {
        let t = theme::get();
        let (on, no) = (r.client.is_some(), r.no);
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
                .id(("remote-host", no as usize))
                .flex()
                .items_center()
                .gap(z(space::XS))
                .h(z(height::group_header()))
                // A line between machines, more room than between one's projects.
                .mt(z(if items.is_empty() { space::MD } else { space::XL }))
                .when(!items.is_empty(), |d| d.border_t_1().border_color(t.border.subtle))
                .pl(z(space::MD))
                .pr(z(space::XS))
                .mx(z(space::SM))
                .text_size(z(text_size::SM))
                .child(ui::icon(icon::SERVER, 13., if on { t.accent } else { t.text.dim }))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .pl(z(space::XS))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if on { t.text.primary } else { t.text.muted })
                        .child(r.name.clone()),
                )
                .child(match on {
                    true => action("remote-new", icon::PLUS, "New session there (where its last one opened)").on_click(
                        cx.listener(move |w, _: &ClickEvent, window, cx| {
                            w.front_host(no, window, cx);
                            w.remote_new(String::new(), None, window, cx)
                        }),
                    ),
                    false => action("remote-reconnect", icon::REFRESH, "Reconnect")
                        .on_click(cx.listener(move |w, _: &ClickEvent, window, cx| w.reconnect_host(no, window, cx))),
                })
                .child(
                    action("remote-disconnect", icon::CLOSE, "Disconnect (the sessions keep running there)")
                        .on_click(cx.listener(move |w, _: &ClickEvent, window, cx| w.disconnect_host(no, window, cx))),
                )
                .into_any_element(),
        );
        if let Some(s) = &r.status {
            items.push(
                div()
                    .mx(z(space::SM))
                    .px(z(space::MD))
                    .text_size(z(text_size::XS))
                    .text_color(t.text.dim)
                    .child(s.clone())
                    .into_any_element(),
            );
        }
    }

    /// The session header row in remote mode: the host, the session (a tab while a file or diff is open over it) and
    /// its agent's state, as a local session's header.
    pub(super) fn remote_header(&self, r: &Remote, cx: &mut Context<Self>) -> gpui::AnyElement {
        let (t, no) = (theme::get(), r.no);
        let info = r.attached().and_then(|a| r.sessions.iter().find(|s| s.id == a));
        let open = r.open().map(|(p, diff)| (p.to_string(), diff));
        let state = info.and_then(|s| {
            let (label, color) = match s.state {
                AgentState::Working => ("Working", t.state.working),
                AgentState::NeedsYou => ("Needs you", t.state.needs_you),
                AgentState::Done => ("Done", t.state.done),
                AgentState::Ready => ("Claude ready", t.text.muted),
                AgentState::None | AgentState::Resumable => return None,
            };
            Some((color, s.since.as_ref().map_or(label.to_string(), |x| format!("{label} · {x}"))))
        });
        let session = info.map(|s| {
            let row = div()
                .id("remote-session")
                .flex()
                .items_center()
                .gap(z(space::MD))
                .min_w_0()
                .child(ui::icon(icon::TERMINAL, 13., t.text.dim))
                .child(div().min_w_0().truncate().font_weight(FontWeight::MEDIUM).child(s.title.clone()));
            match open.is_some() {
                true => super::view::tab_pill(row.px(z(space::MD)), false).on_click(cx.listener(
                    |w, _: &ClickEvent, window, cx| {
                        if let Some(r) = &mut w.remote {
                            r.diff = None;
                        }
                        w.remote_open(None, None, window, cx);
                    },
                )),
                false => {
                    row.child(shrink(div().min_w_0().truncate().text_color(t.text.dim).child(s.cwd.clone()), 1000.))
                }
            }
        });
        let file = open.map(|(path, diff)| {
            let name = path.rsplit('/').next().unwrap_or_default().to_string();
            let glyph = match diff {
                true => ui::icon(icon::CHANGES, 13., t.text.muted).into_any_element(),
                false => ui::file_glyph(&name, 13., ui::icon(ui::file_icon(&name), 13., ui::file_color(&name)))
                    .into_any_element(),
            };
            let tab = div()
                .id("remote-open-file")
                .flex()
                .items_center()
                .min_w_0()
                .gap(z(space::SM))
                .pl(z(space::MD))
                .pr(z(space::SM))
                .child(glyph)
                .child(div().min_w_0().truncate().child(name))
                .child(
                    div()
                        .id("remote-file-close")
                        .flex_none()
                        .p(z(space::XXS))
                        .rounded(z(radius::SM))
                        .cursor_pointer()
                        .hover(|s| s.bg(t.bg.hover))
                        .child(ui::icon(icon::CLOSE, 11., t.text.muted))
                        .tooltip(ui::tip("Back to the terminal"))
                        .on_click(cx.listener(move |w, _: &ClickEvent, window, cx| match diff {
                            true => w.remote_diff(None, window, cx),
                            false => w.remote_open(None, None, window, cx),
                        })),
                );
            super::view::tab_pill(tab, true).tooltip(ui::tip(path))
        });
        ui::overlay_header()
            .h(z(height::session_header()))
            .pl(z(space::MD))
            .gap(z(space::SM))
            .child(Self::host_chip(r))
            .children(session)
            .children(file)
            .child(self.browser_button(cx))
            .child(div().flex_1())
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
                d.child(
                    bar_button("remote-reconnect-h", true)
                        .child("Reconnect")
                        .on_click(cx.listener(move |w, _: &ClickEvent, window, cx| w.reconnect_host(no, window, cx))),
                )
            })
            .into_any_element()
    }

    /// The file or diff open over the terminal.
    fn remote_open_view(&self, r: &Remote) -> gpui::AnyElement {
        if let Some(e) = r.shown_edit() {
            return e.clone().cached(StyleRefinement::default().size_full()).into_any_element();
        }
        let failed = r.file.as_ref().and_then(|f| f.error.clone());
        let old = r.diff.is_none() && r.client.as_ref().is_some_and(|c| !c.saves());
        match (&r.code, failed) {
            (_, Some(e)) => ui::note(e).into_any_element(),
            (None, _) => ui::note("Loading…").into_any_element(),
            (Some(c), _) if c.is_empty() => {
                ui::note(if r.diff.is_some() { "No changes to show" } else { "Empty file" }).into_any_element()
            }
            (Some(c), _) => {
                let cut = r.diff.as_ref().is_some_and(|d| d.truncated);
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .child(div().flex_1().min_h_0().child(remote_code::view(c.clone(), &r.code_scroll, &self.metrics)))
                    .when(old, |d| {
                        d.child(ui::note(format!("Read-only: update Dirigent on {} to edit its files here", r.name)))
                    })
                    .when(cut, |d| d.child(ui::note("The diff is cut short: too large to show whole")))
                    .into_any_element()
            }
        }
    }

    /// The main area in remote mode: the attached terminal, else what's going on.
    pub(super) fn remote_main(&self, r: &Remote) -> gpui::AnyElement {
        if r.open().is_some() {
            return self.remote_open_view(r);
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
            .child(ui::icon(icon::SERVER, 28., t.text.dim))
            .child(div().text_color(t.text.muted).child(line))
            .child(div().text_size(z(text_size::SM)).text_color(t.text.dim).child(hint))
            .into_any_element()
    }

    /// The Connect… dialog.
    pub(super) fn connect_view(&self, card: gpui::Div, edit: &LineEdit, cx: &mut Context<Self>) -> gpui::AnyElement {
        let t = theme::get();
        let hosts = self.remote_hosts.iter().enumerate().map(|(i, h)| {
            let (to, gone) = (h.clone(), h.clone());
            let gname = SharedString::from(format!("saved-host-{i}"));
            div()
                .id(("saved-host", i))
                .group(gname.clone())
                .flex()
                .items_center()
                .gap(z(space::SM))
                .px(z(space::SM))
                .py(z(space::XS))
                .rounded(z(radius::MD))
                .cursor_pointer()
                .when(*h == edit.text, |d| d.bg(t.bg.selected))
                .hover(|s| s.bg(t.bg.hover))
                .text_size(z(text_size::SM))
                .child(ui::icon(icon::SERVER, 13., t.text.muted))
                .child(div().flex_1().min_w_0().truncate().child(match self.remote_names.get(h) {
                    Some(name) => format!("{name} · {h}"),
                    None => h.clone(),
                }))
                .child(host_status(self.host_status.get(h)))
                .child(
                    div()
                        .id(("forget-host", i))
                        .flex_none()
                        .size(z(20.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(z(radius::SM))
                        .cursor_pointer()
                        .opacity(0.)
                        .group_hover(gname, |s| s.opacity(1.))
                        .hover(|s| s.bg(t.bg.selected))
                        .child(ui::icon(icon::CLOSE, 12., t.text.muted))
                        .tooltip(ui::tip(if self.forget_asks(h) { "Forget this host…" } else { "Forget this host" }))
                        .on_click(cx.listener(move |w, _: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            w.ask_forget_host(&gone, window, cx);
                        })),
                )
                .on_click(cx.listener(move |w, _: &ClickEvent, window, cx| {
                    w.modal = None;
                    w.connect_remote(to.clone(), window, cx);
                }))
        });
        let saved = (!self.remote_hosts.is_empty()).then(|| {
            div()
                .flex()
                .flex_col()
                .child(
                    div().pb(z(space::XS)).text_size(z(text_size::XS)).text_color(t.text.dim).child("Connected before"),
                )
                .children(hosts)
        });
        card.child(div().font_weight(FontWeight::SEMIBOLD).child("Connect to another machine's Dirigent"))
            .child(
                div()
                    .text_size(z(text_size::SM))
                    .text_color(t.text.muted)
                    .child("user@server or a host from ~/.ssh/config. Dirigent must be running there; you see and type into its sessions, they keep running when you disconnect."),
            )
            .child(super::view::text_field(edit))
            .children(saved)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(z(space::MD))
                    .child(
                        ui::button("connect-pair", "Pair with a code…", false, true)
                            .on_click(cx.listener(|w, _: &ClickEvent, window, cx| w.open_pair_code(window, cx))),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(z(text_size::XS))
                            .text_color(t.text.dim)
                            .child("The first time: sets up the ssh key for you, with a code typed on that machine."),
                    ),
            )
            .child(
                div()
                    .text_size(z(text_size::XS))
                    .text_color(t.text.dim)
                    .child("Uses your ssh keys and agent, never a password. A Windows host: ssh into its WSL."),
            )
            .child(div().text_size(z(text_size::XS)).text_color(t.text.dim).child(if self.remote_hosts.is_empty() {
                "Enter to connect · Esc to cancel"
            } else {
                "↑↓ saved hosts · Enter to connect · Esc to cancel"
            }))
            .into_any_element()
    }
}

/// What is deleted for good with a host whose projects are `p`. None: nothing.
fn forgets(p: &crate::projects::Projects) -> Option<String> {
    let dbs = match p.0.iter().map(|p| p.dbs.iter().count()).sum() {
        0 => None,
        1 => Some("1 saved database connection and its password".to_string()),
        n => Some(format!("{n} saved database connections and their passwords")),
    };
    let sql = p.0.iter().any(|p| p.sql != Default::default()).then(|| "the SQL history".to_string());
    let what: Vec<String> = dbs.into_iter().chain(sql).collect();
    (!what.is_empty()).then(|| {
        format!("This also deletes what is saved for its projects: {}. It can't be undone.", what.join(", and "))
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn forgetting_a_host_says_what_goes_with_it() {
        use crate::projects::{Project, Projects};
        let says = |p: Vec<Project>| super::forgets(&Projects(p));
        assert_eq!(says(vec![Project::default()]), None);
        let mut db = Project::default();
        db.dbs.used(Some(crate::db::Saved { host: "a".into(), ..Default::default() }));
        assert!(says(vec![db.clone()]).unwrap().contains("1 saved database connection and its password."));
        db.dbs.used(Some(crate::db::Saved { host: "b".into(), ..Default::default() }));
        let mut sql = Project::default();
        sql.sql.push("SELECT 1");
        assert!(says(vec![sql.clone()]).unwrap().contains(": the SQL history."));
        assert!(says(vec![db, sql]).unwrap().contains("2 saved database connections and their passwords, and the SQL"));
    }

    #[test]
    fn saved_hosts_are_latest_first_and_once() {
        let mut h = Vec::new();
        for d in ["a", "b", "a"] {
            super::remember(&mut h, d.into());
        }
        assert_eq!(h, ["a", "b"]);
        (0..20).for_each(|i| super::remember(&mut h, i.to_string()));
        assert_eq!((h.len(), h[0].as_str()), (10, "19"));
    }
}
