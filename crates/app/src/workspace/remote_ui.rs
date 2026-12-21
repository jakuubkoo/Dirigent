//! Remote mode's UI (`crate::remote`): the Connect… dialog, the host's sessions as tabs in the session header row,
//! and the attached one's terminal in the main area. A click on a local session shows it again; the status bar's
//! Remote item goes back.

use gpui::{ClickEvent, FontWeight, StyleRefinement, div};

use super::*;
use crate::remote::{Client, Event, Info, Msg};
use crate::theme::{height, radius, space, text_size, z};
use crate::ui::{self, icon};

pub(super) struct Remote {
    pub dest: String,
    /// None once the connection ended (`status` says why).
    pub client: Option<Arc<Client>>,
    pub sessions: Vec<Info>,
    /// The attached session and its terminal.
    pub view: Option<(u64, Entity<TerminalView>)>,
    /// Asked for, snapshot not here yet.
    want: Option<u64>,
    /// Connecting…, or why the connection ended.
    pub status: Option<String>,
    /// In the main area (else a local session is).
    pub shown: bool,
    _task: Task<()>,
}

impl Workspace {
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
            view: None,
            want: None,
            status,
            shown: true,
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
            Event::Sessions(list) => {
                r.status = None;
                if r.view.as_ref().is_some_and(|(t, _)| !list.iter().any(|i| i.id == *t)) {
                    r.view = None;
                }
                let first = (r.view.is_none() && r.want.is_none()).then(|| list.first().map(|i| i.id)).flatten();
                r.sessions = list;
                if let Some(tab) = first {
                    self.remote_attach(tab, cx);
                }
            }
            Event::Attached(tab, cols, rows, feed) => {
                if r.want != Some(tab) {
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
                // Showing it here makes this side the active one: the host's terminal takes this size.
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

    /// The session header row in remote mode: the host, its sessions as tabs, Disconnect.
    pub(super) fn remote_header(&self, r: &Remote, cx: &mut Context<Self>) -> gpui::AnyElement {
        let t = theme::get();
        let attached = r.view.as_ref().map(|(t, _)| *t).or(r.want);
        div()
            .id("remote-header")
            .h(z(height::session_header()))
            .flex_none()
            .flex()
            .items_center()
            .gap(z(space::XS))
            .px(z(space::MD))
            .when(!theme::modern(), |d| d.bg(t.bg.elevated))
            .border_b_1()
            .border_color(t.border.subtle)
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(z(space::XS))
                    .pr(z(space::SM))
                    .text_size(z(text_size::SM))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(if r.client.is_some() { t.accent } else { t.text.dim })
                    .child(ui::icon(icon::TERMINAL, 14., if r.client.is_some() { t.accent } else { t.text.dim }))
                    .child(r.dest.clone()),
            )
            .child(
                div()
                    .id("remote-tabs")
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(z(space::XXS))
                    .overflow_x_scroll()
                    .children(r.sessions.iter().map(|s| {
                        let (id, on) = (s.id, attached == Some(s.id));
                        div()
                            .id(("remote-tab", id as usize))
                            .flex_none()
                            .max_w(z(220.))
                            .truncate()
                            .px(z(space::SM))
                            .py(z(space::XXS))
                            .rounded(z(radius::MD))
                            .text_size(z(text_size::SM))
                            .cursor_pointer()
                            .when(on, |d| d.bg(t.bg.selected).text_color(t.text.primary))
                            .when(!on, |d| d.text_color(t.text.muted).hover(|s| s.bg(t.bg.hover)))
                            .child(s.title.clone())
                            .on_click(cx.listener(move |w, _: &ClickEvent, _, cx| w.remote_attach(id, cx)))
                    }))
                    .when_some(r.status.clone(), |d, s| {
                        d.child(
                            div()
                                .pl(z(space::SM))
                                .truncate()
                                .text_size(z(text_size::SM))
                                .text_color(t.text.dim)
                                .child(s),
                        )
                    }),
            )
            .when(r.client.is_none(), |d| {
                d.child(ui::button("remote-reconnect", "Reconnect", true, true).on_click(cx.listener(
                    |w, _: &ClickEvent, window, cx| {
                        if let Some(dest) = w.remote.as_ref().map(|r| r.dest.clone()) {
                            w.connect_remote(dest, window, cx);
                        }
                    },
                )))
            })
            .child(
                ui::button("remote-disconnect", "Disconnect", false, true)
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
            (Some(_), Some(s)) => (s.clone(), "ssh runs Dirigent's helper on the host; its sessions show up above."),
            _ if r.sessions.is_empty() => ("No sessions on the host".into(), "Start one there; it shows up above."),
            _ => ("Pick a session above".into(), ""),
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
