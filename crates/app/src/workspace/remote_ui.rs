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

    pub(super) fn connect_remote(&mut self, dest: String, window: &mut Window, cx: &mut Context<Self>) {
        self.remote = None;
        let (client, status, task) = match Client::connect(&dest) {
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
        };
        self.remote = Some(Remote {
            dest,
            client,
            sessions: Vec::new(),
            limits: (None, None),
            view: None,
            want: None,
            status,
            shown: true,
            list: true,
            _task: task,
        });
        self.drop_overlay();
        cx.notify();
    }

    pub(super) fn disconnect_remote(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.remote = None;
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
            Event::Limits(l) => {
                r.limits = l;
                cx.notify();
            }
            Event::Sessions(list) => {
                r.status = None;
                if r.view.as_ref().is_some_and(|(t, _)| !list.iter().any(|i| i.id == *t)) {
                    r.view = None;
                }
                let first = (r.view.is_none() && r.want.is_none()).then(|| list.first().map(|i| i.id)).flatten();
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
                r.status = Some(if why.is_empty() { "Disconnected".into() } else { why });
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
                            if let Some(dest) = w.remote.as_ref().map(|r| r.dest.clone()) {
                                w.connect_remote(dest, window, cx);
                            }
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
                        if let Some(dest) = w.remote.as_ref().map(|r| r.dest.clone()) {
                            w.connect_remote(dest, window, cx);
                        }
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
    pub(super) fn remote_main(&self, r: &Remote) -> gpui::AnyElement {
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
