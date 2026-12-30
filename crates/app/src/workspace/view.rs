//! Rendering of the workspace: title bar, grouped session sidebar, slim header, main area, right panel, status
//! bar and modals. All styling comes from `theme` tokens. State changes live in the parent module.

use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui::{
    AnimationExt as _, ClickEvent, Context, DragMoveEvent, FontWeight, IntoElement, MouseButton, MouseDownEvent,
    Render, SharedString, StyleRefinement, Transformation, Window, canvas, div, percentage,
};

use super::*;
use crate::theme::{self, MONO_FONT, UI_FONT, height, radius, space, text_size, z};
use crate::ui::{self, icon, line_counts, tip};

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::perf::root_render();
        self.active_row.set(None); // set again while the active row paints
        self.flush_pending_open(window, cx);
        self.spinner_drawn.set(false);
        self.refresh_metrics(window, cx);
        let backdrop = crate::blur::appearance(self.settings.backdrop, self.auto_blur);
        if backdrop != self.backdrop {
            self.backdrop = backdrop;
            crate::blur::apply(window, backdrop);
        }
        let translucent = self.translucent();
        self.schedule_resize(window, cx);
        self.arm_minute_timer(cx);
        // Whatever changed what is shown. Deferred: not while drawing.
        if self.db_place() != self.db_panel.read(cx).project {
            let ws = cx.entity().downgrade();
            cx.defer(move |cx| drop(ws.update(cx, |w, cx| w.sync_db(cx))));
        }
        let t = theme::get();
        let chrome = Chrome::of(window);

        let main = match (&self.overlay, self.tabs.get(self.active)) {
            (None, _) if let Some(r) = self.remote.as_ref().filter(|r| r.shown) => self.remote_main(r),
            (Some(Overlay::Diff(v)), _) => v.clone().cached(StyleRefinement::default().size_full()).into_any_element(),
            (Some(Overlay::File(v)), _) => v.clone().cached(StyleRefinement::default().size_full()).into_any_element(),
            (Some(Overlay::Terminal(v, _)), _) => {
                v.clone().cached(StyleRefinement::default().size_full()).into_any_element()
            }
            (Some(Overlay::Settings(v)), _) => {
                v.clone().cached(StyleRefinement::default().size_full()).into_any_element()
            }
            (Some(Overlay::Table(v)), _) => v.clone().cached(StyleRefinement::default().size_full()).into_any_element(),
            (None, Some(_)) if let Some(split) = self.split_main(window, cx) => split,
            (None, Some(Tab { view: Some(view), .. })) => {
                view.clone().cached(StyleRefinement::default().size_full()).into_any_element()
            }
            _ => div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(z(space::MD))
                .child(ui::icon(icon::TERMINAL, 28., t.text.dim))
                .child(div().text_color(t.text.dim).child("No sessions"))
                .child(
                    div()
                        .text_size(z(text_size::SM))
                        .text_color(t.text.dim)
                        .child(crate::keys::sub("Ctrl+Shift+T to start one")),
                )
                .into_any_element(),
        };

        // Settings belongs to no session: the title says so instead of the active one.
        let mut title = match self.tabs.get(self.active) {
            _ if self.settings_open() => "Settings — Dirigent".to_string(),
            Some(_) => format!("{} — Dirigent", self.tab_title(self.active)),
            None => "Dirigent".to_string(),
        };
        match self.needs_you_count() {
            0 => {}
            1 => title.push_str(" · 1 needs you"),
            n => title.push_str(&format!(" · {n} need you")),
        }
        if title != self.window_title {
            window.set_window_title(&title);
            self.window_title = title;
        }

        // Beside the main card: the browser's.
        let browser = self.browser.clone().filter(|_| self.browser_open).map(|v| {
            div()
                .flex_none()
                .w(self.browser_taken(window))
                .h_full()
                .flex()
                .child(divider("browser-divider", super::BrowserDrag))
                .child(card(v.cached(StyleRefinement::default().size_full()).into_any_element()))
        });
        let left = self.dock(Dock::Left, z(0.), cx);
        let right = self.dock(Dock::Right, chrome.right_inset(), cx);

        let title_bar = self.title_bar(window, chrome.csd, cx);
        self.spin_tick(cx);

        div()
            .key_context("Workspace")
            .track_focus(&self.focus)
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .font_family(UI_FONT)
            .text_size(z(text_size::MD))
            .text_color(t.text.primary)
            // With blur the window is transparent where nothing paints: every region paints its own background.
            .when(!translucent, |d| d.bg(t.bg.base))
            .when(chrome.border > z(0.), |d| d.border(chrome.border).border_color(t.border.strong))
            // Capture phase: an open modal gets every key first, wherever focus ended up (a click can focus the diff).
            .capture_key_down(cx.listener(Self::modal_key))
            .child(self.drop_watch(cx))
            // A click outside the inline session rename field saves it (like Enter).
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|w, _, window, cx| {
                    if matches!(w.modal, Some(Modal::Rename { .. } | Modal::RemoteRename { .. })) {
                        w.commit_rename(window, cx);
                    }
                }),
            )
            .on_action(cx.listener(|w, _: &QuitApp, window, cx| {
                if !w.ask_before_quit(window, cx) {
                    cx.quit();
                }
            }))
            .on_action(cx.listener(|w, _: &NewSession, window, cx| w.open_new_session(window, cx)))
            .on_action(cx.listener(|w, _: &NewInProject, window, cx| w.new_in_project(window, cx)))
            .on_action(cx.listener(|w, _: &NewTerminal, window, cx| w.ctrl_t(window, cx)))
            .on_action(cx.listener(|w, _: &CloseSession, window, cx| w.close_active(window, cx)))
            .on_action(cx.listener(|w, _: &NextSession, window, cx| w.cycle(1, window, cx)))
            .on_action(cx.listener(|w, _: &PrevSession, window, cx| w.cycle(-1, window, cx)))
            .on_action(cx.listener(|w, _: &Rename, window, cx| {
                match w.remote.as_ref().filter(|r| r.shown).map(|r| (r.no, r.attached())) {
                    Some((no, Some(tab))) => w.remote_rename(no, tab, window, cx),
                    Some((_, None)) => {} // reconnecting: not the one behind it
                    None => w.start_rename(w.active, window, cx),
                }
            }))
            .on_action(cx.listener(|w, _: &ToggleSidebar, _, cx| w.toggle_sidebar(cx)))
            .on_action(cx.listener(|w, _: &NextNeedsYou, window, cx| w.next_needs_you(window, cx)))
            .on_action(cx.listener(|w, _: &ResumeAll, window, cx| w.resume_all(window, cx)))
            .on_action(cx.listener(|w, _: &ShowChanges, window, cx| w.show_panel_tab(Panel::Changes, window, cx)))
            .on_action(cx.listener(|w, _: &ShowFiles, window, cx| w.show_panel_tab(Panel::Files, window, cx)))
            .on_action(cx.listener(|w, _: &ToggleDiffMode, _, cx| w.toggle_diff_mode(cx)))
            .on_action(cx.listener(|w, _: &OpenSettings, window, cx| w.open_settings(window, cx)))
            .on_action(cx.listener(|w, _: &ToggleBrowser, window, cx| w.toggle_browser(window, cx)))
            .on_action(cx.listener(|w, _: &ConnectRemote, _, cx| w.open_connect(cx)))
            .on_action(cx.listener(|w, _: &DisconnectRemote, window, cx| w.disconnect_remote(window, cx)))
            .on_action(cx.listener(|w, _: &PairShowCode, window, cx| w.open_pair_code(window, cx)))
            .on_action(cx.listener(|w, _: &PairLetIn, window, cx| w.open_let_in(window, cx)))
            .on_action(cx.listener(|w, _: &ZoomIn, window, cx| w.zoom(Some(1), window, cx)))
            .on_action(cx.listener(|w, _: &ZoomOut, window, cx| w.zoom(Some(-1), window, cx)))
            .on_action(cx.listener(|w, _: &ZoomReset, window, cx| w.zoom(None, window, cx)))
            .on_action(cx.listener(|w, _: &SessionMenu, window, cx| w.open_session_menu(w.active, None, window, cx)))
            .on_action(cx.listener(|w, _: &QuickOpen, window, cx| w.open_cc("", window, cx)))
            .on_action(cx.listener(|w, _: &CommandPalette, window, cx| w.open_cc(">", window, cx)))
            .on_action(cx.listener(|w, _: &FindInFiles, window, cx| w.open_cc("#", window, cx)))
            .on_action(cx.listener(|w, _: &FindInTerminal, window, cx| w.find_in_terminal(None, window, cx)))
            .on_action(cx.listener(|w, _: &GitSync, _, cx| w.git_active(crate::git_ops::Job::Sync, cx)))
            .on_action(cx.listener(|w, _: &GitFetch, _, cx| w.git_active(crate::git_ops::Job::Fetch, cx)))
            .on_action(cx.listener(|w, _: &GitPull, _, cx| w.git_active(crate::git_ops::Job::Pull, cx)))
            .on_action(cx.listener(|w, _: &GitPush, _, cx| w.git_active(crate::git_ops::Job::Push, cx)))
            .on_action(cx.listener(|w, _: &SwitchBranch, window, cx| w.open_branches(window, cx)))
            .on_action(cx.listener(|w, _: &SessionHistory, window, cx| w.history_of_active(window, cx)))
            .on_action(cx.listener(|w, _: &Activate1, window, cx| w.activate_nth(0, window, cx)))
            .on_action(cx.listener(|w, _: &Activate2, window, cx| w.activate_nth(1, window, cx)))
            .on_action(cx.listener(|w, _: &Activate3, window, cx| w.activate_nth(2, window, cx)))
            .on_action(cx.listener(|w, _: &Activate4, window, cx| w.activate_nth(3, window, cx)))
            .on_action(cx.listener(|w, _: &Activate5, window, cx| w.activate_nth(4, window, cx)))
            .on_action(cx.listener(|w, _: &Activate6, window, cx| w.activate_nth(5, window, cx)))
            .on_action(cx.listener(|w, _: &Activate7, window, cx| w.activate_nth(6, window, cx)))
            .on_action(cx.listener(|w, _: &Activate8, window, cx| w.activate_nth(7, window, cx)))
            .on_action(cx.listener(|w, _: &Activate9, window, cx| w.activate_nth(8, window, cx)))
            .on_drag_move::<DockDrag>(cx.listener(|w, e: &DragMoveEvent<DockDrag>, window, cx| {
                let d = e.drag(cx).0;
                w.dragging = true;
                // Stored at 100 %: the pointer's distance from the window edge ÷ zoom.
                let zoom = theme::zoom();
                let min = w.settings.layout.min_width(d);
                let max = (f32::from(window.viewport_size().width) * 0.6 / zoom).max(min);
                let dist = match d {
                    Dock::Left => e.event.position.x - e.bounds.left(),
                    Dock::Right => e.bounds.right() - e.event.position.x,
                };
                w.docks[d.ix()].width = (f32::from(dist) / zoom).clamp(min, max);
                if w.settings.layout.changes == d {
                    w.sync_panel(cx);
                }
                cx.notify();
            }))
            .on_drop::<DockDrag>(cx.listener(|w, _, _, cx| w.end_drag(cx)))
            .on_drag_move::<super::BrowserDrag>(cx.listener(|w, e: &DragMoveEvent<super::BrowserDrag>, window, cx| {
                w.dragging = true; // the PTYs resize once, when the drag ends
                let right = e.bounds.right() - z(w.dock_taken(Dock::Right));
                let all = f32::from(w.cards_width(window)).max(1.);
                w.browser_share = (f32::from(right - e.event.position.x) / all).clamp(0.2, 0.8);
                cx.notify();
            }))
            .on_drop::<super::BrowserDrag>(cx.listener(|w, _, _, cx| w.end_drag(cx)))
            .on_mouse_up(MouseButton::Left, cx.listener(|w, _, _, cx| w.end_drag(cx)))
            .child(title_bar)
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .children(left)
                    .child(card(
                        div()
                            .size_full()
                            .flex()
                            .flex_col()
                            // Diff and preview belong to the session; Settings fills the main area from the top.
                            .when(!self.settings_open(), |d| match self.host_in_front() {
                                Some(r) => d.child(self.remote_header(r, cx)),
                                _ => d.child(self.session_header(cx)),
                            })
                            .child(self.drop_target(main, cx))
                            .into_any_element(),
                    ))
                    .children(browser)
                    .children(right),
            )
            .child(self.status_bar(cx))
            .children(self.modal_view(window, cx).map(|m| self.modal_layer(m)))
            .children(
                self.menu_view(cx)
                    .map(|m| ui::fade_in(div().absolute().size_full().child(m), "menu-in", ui::motion::FAST)),
            )
            .children(
                self.usage_view(cx)
                    .map(|m| ui::fade_in(div().absolute().size_full().child(m), "usage-in", ui::motion::FAST)),
            )
            .children(
                self.cc_view(window, cx)
                    .map(|m| ui::fade_in(div().absolute().size_full().child(m), "cc-in", ui::motion::FAST)),
            )
            .when(chrome.csd, |d| d.children(window_chrome::resize_handles(chrome.tiling)))
    }
}

/// Modern look: the main area (and the browser beside it) floats as a rounded card on the panels' background (no rules
/// between regions). `grid_size` counts its border and padding: keep the two in step.
fn card(inside: gpui::AnyElement) -> gpui::Div {
    let t = theme::get();
    let modern = theme::modern();
    div().flex_1().min_w_0().h_full().when(modern, |d| d.pb(z(space::XS)).bg(t.bg.panel)).child(
        div()
            .size_full()
            .bg(t.bg.base)
            .when(modern, |d| {
                d.rounded(z(radius::LG))
                    .border_1()
                    .border_color(t.border.subtle)
                    // Clear of the rounded bottom corners: views paint square backgrounds.
                    .pb(z(radius::LG))
            })
            .overflow_hidden()
            .child(inside),
    )
}

/// The brand's width (mark, name, +, gear).
const BRAND_W: f32 = 150.;

/// Width of the drop strip a collapsed or empty dock shows while a panel tab is dragged.
const DROP_STRIP: f32 = 28.;

/// A draggable 4 px divider with a 1 px hairline.
fn divider<D: Clone + 'static>(id: &'static str, drag: D) -> impl IntoElement {
    let t = theme::get();
    div()
        .id(id)
        .flex_none()
        .w(z(DIVIDER))
        .h_full()
        .flex()
        .justify_center()
        .cursor_col_resize()
        .bg(t.bg.panel)
        .hover(|s| s.bg(t.bg.hover))
        .when(!theme::modern(), |d| d.child(div().w(z(1.)).h_full().bg(t.border.subtle)))
        .on_drag(drag, |_, _, _, cx| cx.new(|_| DragGhost))
}

impl Workspace {
    /// The split panes on screen, nested as dropped; a click in a pane makes it the active one, which an accent
    /// line over it shows.
    fn split_main(&self, window: &Window, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let tree = self.shown_panes()?.clone();
        Some(self.pane_node(&tree, Vec::new(), window, cx))
    }

    fn pane_node(&self, node: &Panes, path: Vec<bool>, window: &Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let t = theme::get();
        let (stacked, ratio, a, b) = match node {
            Panes::Leaf(p) => return self.pane_leaf(*p, window, cx),
            Panes::Split { stacked, ratio, a, b } => (*stacked, *ratio, a, b),
        };
        let part = |el: gpui::AnyElement, share: f32| {
            div().flex().flex_basis(z(0.)).min_w_0().min_h_0().overflow_hidden().child(el).map(|mut d| {
                d.style().flex_grow = Some(share);
                d
            })
        };
        let (pa, pb) = ([path.clone(), vec![false]].concat(), [path.clone(), vec![true]].concat());
        let bar = div()
            .id(gpui::ElementId::Name(format!("split-bar-{path:?}").into()))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .when(!stacked, |d| d.w(z(SPLIT_BAR)).h_full().cursor_col_resize())
            .when(stacked, |d| d.h(z(SPLIT_BAR)).w_full().cursor_row_resize())
            .hover(|st| st.bg(t.bg.hover))
            .child(
                div()
                    .when(!stacked, |d| d.w(z(1.)).h_full())
                    .when(stacked, |d| d.h(z(1.)).w_full())
                    .bg(t.border.strong),
            )
            .on_drag(SplitDrag(path.clone()), |_, _, _, cx| cx.new(|_| DragGhost));
        let here = path.clone();
        div()
            .size_full()
            .flex()
            .when(stacked, |d| d.flex_col())
            .child(part(self.pane_node(a, pa, window, cx), ratio))
            .child(bar)
            .child(part(self.pane_node(b, pb, window, cx), 1. - ratio))
            .on_drag_move::<SplitDrag>(cx.listener(move |w, e: &DragMoveEvent<SplitDrag>, _, cx| {
                if e.drag(cx).0 != here {
                    return; // another split's bar
                }
                let Some((ratio, stacked)) = w.panes.as_mut().and_then(|t| t.split_at(&here)) else { return };
                let (at, from, len) = if stacked {
                    (e.event.position.y, e.bounds.top(), e.bounds.size.height)
                } else {
                    (e.event.position.x, e.bounds.left(), e.bounds.size.width)
                };
                *ratio = (f32::from(at - from) / f32::from(len).max(1.)).clamp(0.15, 0.85);
                w.dragging = true; // the PTYs resize once, when the drag ends
                cx.notify();
            }))
            .on_drop(cx.listener(|w, _: &SplitDrag, _, cx| w.end_drag(cx)))
            .into_any_element()
    }

    /// One pane: its terminal, the accent line when it has the keys, an x (on hover) that takes it out of the
    /// split, and the drop sides for another session or terminal.
    fn pane_leaf(&self, p: Pane, window: &Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let t = theme::get();
        let Some(view) = self.pane_view(p) else { return div().into_any_element() };
        let focused = view.focus_handle(cx).contains_focused(window, cx);
        let key = match p {
            Pane::Session(id) => format!("s{id}"),
            Pane::Term(v) => format!("t{}", v.as_u64()),
        };
        let group: SharedString = format!("pane-{key}").into();
        // On hover: whose terminal this is, and an x that takes it out of the split.
        let owner = self.pane_owner(p).and_then(|id| self.tabs.iter().position(|t| t.id == id));
        let name = match (p, owner) {
            (Pane::Session(_), Some(i)) => self.tab_title(i),
            (Pane::Term(_), Some(i)) => format!("{} · terminal", self.tab_title(i)),
            _ => String::new(),
        };
        let close = div()
            .id(gpui::ElementId::Name(format!("pane-x-{key}").into()))
            .flex_none()
            .p(z(space::XXS))
            .rounded(z(radius::SM))
            .cursor_pointer()
            .hover(|s| s.bg(t.bg.hover))
            .tooltip(tip("Take out of the split (keeps running)"))
            .child(ui::icon(icon::CLOSE, 11., t.text.muted))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |w, _: &ClickEvent, _, cx| w.remove_pane(p, cx)));
        let close = div()
            .absolute()
            .top(z(space::XS))
            .right(z(space::XS))
            .flex()
            .items_center()
            .gap(z(space::XS))
            .pl(z(space::SM))
            .rounded(z(radius::MD))
            .bg(t.bg.elevated)
            .border_1()
            .border_color(t.border.subtle)
            .text_size(z(text_size::XS))
            .text_color(t.text.muted)
            .invisible()
            .group_hover(group.clone(), |s| s.visible())
            .child(div().max_w(z(200.)).truncate().child(name))
            .child(close);
        div()
            .relative()
            .size_full()
            .group(group)
            .child(view.cached(StyleRefinement::default().size_full()))
            .when(focused, |d| d.child(div().absolute().top_0().left_0().right_0().h(z(2.)).bg(t.accent)))
            .child(close)
            .children(self.drop_zone(p))
            .on_mouse_down(MouseButton::Left, cx.listener(move |w, _, window, cx| w.focus_pane(p, window, cx)))
            .map(|d| self.drop_listeners(d, p, cx))
            .into_any_element()
    }

    /// The lit side of pane `p` while something would land there.
    fn drop_zone(&self, p: Pane) -> Option<gpui::Div> {
        let t = theme::get();
        let (at, side) = self.pane_drop?;
        (at == p).then(|| {
            let half = div()
                .absolute()
                .bg(gpui::Rgba { a: 0.14, ..t.accent })
                .border_2()
                .border_color(t.accent)
                .rounded(z(radius::MD));
            match side {
                Zone::Left => half.top_0().bottom_0().left_0().w(gpui::relative(0.5)),
                Zone::Right => half.top_0().bottom_0().right_0().w(gpui::relative(0.5)),
                Zone::Top => half.left_0().right_0().top_0().h(gpui::relative(0.5)),
                Zone::Bottom => half.left_0().right_0().bottom_0().h(gpui::relative(0.5)),
            }
        })
    }

    /// A session row or a terminal tab dragged over pane `p`: the nearest side lights up; dropped, it opens there.
    fn drop_listeners<E: InteractiveElement>(&self, el: E, p: Pane, cx: &mut Context<Self>) -> E {
        let hover = move |w: &mut Workspace,
                          new: Pane,
                          e_at,
                          bounds: gpui::Bounds<gpui::Pixels>,
                          cx: &mut Context<Workspace>| {
            let inside = bounds.contains(&e_at);
            let zone = (inside && new != p).then(|| (p, Zone::of(e_at, bounds)));
            if inside && zone != w.pane_drop {
                w.pane_drop = zone;
                cx.notify();
            } else if !inside && w.pane_drop.is_some_and(|(q, _)| q == p) {
                w.pane_drop = None;
                cx.notify();
            }
        };
        let drop = move |w: &mut Workspace, new: Pane, window: &mut Window, cx: &mut Context<Workspace>| {
            if let Some((at, zone)) = w.pane_drop.take() {
                w.drop_pane(new, at, zone, window, cx);
            }
        };
        el.on_drag_move::<SessionDrag>(cx.listener(move |w, e: &DragMoveEvent<SessionDrag>, _, cx| {
            let new = Pane::Session(e.drag(cx).id);
            hover(w, new, e.event.position, e.bounds, cx)
        }))
        .on_drag_move::<TermDrag>(cx.listener(move |w, e: &DragMoveEvent<TermDrag>, _, cx| {
            let new = Pane::Term(e.drag(cx).0);
            hover(w, new, e.event.position, e.bounds, cx)
        }))
        .on_drop(cx.listener(move |w, d: &SessionDrag, window, cx| drop(w, Pane::Session(d.id), window, cx)))
        .on_drop(cx.listener(move |w, d: &TermDrag, window, cx| drop(w, Pane::Term(d.0), window, cx)))
    }

    /// The main area. With one terminal on screen, a session row or terminal tab dropped on it splits it (the
    /// panes of a split take drops themselves).
    fn drop_target(&self, main: gpui::AnyElement, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let host = (self.overlay.is_none() && self.shown_panes().is_none())
            .then(|| self.tabs.get(self.active).map(|t| Pane::Session(t.id)))
            .flatten();
        let el = div().relative().flex_1().min_h_0().overflow_hidden().child(main);
        match host {
            Some(p) => self.drop_listeners(el.children(self.drop_zone(p)), p, cx).into_any_element(),
            None => el.into_any_element(),
        }
    }
}

/// A header tab as a pill: the shown one filled, the others plain until hovered.
pub(super) fn tab_pill(d: gpui::Stateful<gpui::Div>, active: bool) -> gpui::Stateful<gpui::Div> {
    let t = theme::get();
    if !theme::modern() {
        // Classic: like VS Code, the shown tab joins the view below, an accent line on top.
        return d
            .h_full()
            .border_t_2()
            .when(active, |d| d.bg(t.bg.base).border_color(t.accent).text_color(t.text.primary))
            .when(!active, |d| {
                d.text_color(t.text.muted)
                    .border_color(gpui::transparent_black())
                    .cursor_pointer()
                    .hover(|s| s.bg(t.bg.hover))
            });
    }
    d.h(z(height::HEADER - 2. * space::XS))
        .rounded(z(radius::MD))
        .when(active, |d| d.bg(t.bg.selected).text_color(t.text.primary))
        .when(!active, |d| d.text_color(t.text.muted).cursor_pointer().hover(|s| s.bg(t.bg.hover)))
}

/// A square icon button in the title bar: never starts a window move.
fn icon_button(id: impl Into<gpui::ElementId>, glyph: &'static str, active: bool) -> gpui::Stateful<gpui::Div> {
    square_button(id, glyph, active).on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
}

/// A square icon button (dock tabs: draggable, so the press must reach the drag).
fn square_button(id: impl Into<gpui::ElementId>, glyph: &'static str, active: bool) -> gpui::Stateful<gpui::Div> {
    let t = theme::get();
    div()
        .id(id)
        .flex_none()
        .size(z(26.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(z(radius::MD))
        .cursor_pointer()
        .when(active, |d| d.bg(t.bg.selected))
        .hover(|s| s.bg(t.bg.hover))
        .child(ui::icon(glyph, 15., if active { t.accent } else { t.text.muted }))
}

/// `~/Code/project/crates/app/src` → `~/Code/…/app/src` (keeps the first two and the last two components).
pub(super) fn short_path(p: &Path) -> String {
    let (full, sep) = (tilde(p), std::path::MAIN_SEPARATOR);
    let parts: Vec<&str> = full.split(sep).collect();
    if parts.len() <= 5 {
        return full;
    }
    let n = parts.len();
    format!("{}{sep}{}{sep}…{sep}{}{sep}{}", parts[0], parts[1], parts[n - 2], parts[n - 1])
}

/// "<1m", "4m", "2h", "3d".
static SPIN_EPOCH: std::sync::LazyLock<std::time::Instant> = std::sync::LazyLock::new(std::time::Instant::now);
const SPIN_FRAME: Duration = Duration::from_millis(100);

fn fmt_for(secs: i64) -> String {
    if secs < 60 { "<1m".into() } else { ui::fmt_ago(secs) }
}

impl Workspace {
    /// One 10 fps re-render while a spinner is on screen and the window is visible; stops by itself otherwise.
    fn spin_tick(&mut self, cx: &mut Context<Self>) {
        if !(self.spinner_drawn.get() && self.window_visible) {
            self._spin = None;
            return;
        }
        if self._spin.is_none() {
            self._spin = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(SPIN_FRAME).await;
                    let alive = this.update(cx, |w, cx| {
                        let on = w.spinner_drawn.get() && w.window_visible;
                        if on {
                            cx.notify();
                        }
                        on
                    });
                    if !matches!(alive, Ok(true)) {
                        break;
                    }
                }
            }));
        }
    }

    /// Something shows behind the window (blur or Mica): only what paints its own background covers it (the theme's
    /// panels are then translucent, `theme::with_backdrop`).
    fn translucent(&self) -> bool {
        self.backdrop != gpui::WindowBackgroundAppearance::Opaque
    }

    /// App mark, name, new session and settings: always at the left of the title bar, wherever the panels live.
    fn brand(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let t = theme::get();
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(z(space::SM))
            .w(z(BRAND_W))
            .h_full()
            .px(z(space::MD))
            .child(ui::icon(icon::TERMINAL, 15., t.accent))
            .child(div().flex_1().text_size(z(text_size::SM)).font_weight(FontWeight::MEDIUM).child("Dirigent"))
            .child(
                icon_button("new", icon::PLUS, false)
                    .occlude() // not a window drag area (Windows custom title bar)
                    .tooltip(tip(crate::keys::sub("New session  Ctrl+Shift+T")))
                    .on_click(cx.listener(|w, _: &ClickEvent, window, cx| w.open_new_session(window, cx))),
            )
            .child(
                icon_button("settings", icon::SETTINGS, self.settings_open())
                    .occlude()
                    .tooltip(tip(crate::keys::sub("Settings  Ctrl+,")))
                    .on_click(cx.listener(|w, _: &ClickEvent, window, cx| w.open_settings(window, cx))),
            )
    }

    /// The top bar: the brand at the left, the Command Center box centred in the window. Client-side decorations
    /// (and the Windows custom title bar) add the window controls and the move / maximize / window-menu handling;
    /// server-side ones get the same bar without them (the window manager draws its own title above).
    fn title_bar(&self, window: &Window, csd: bool, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let t = theme::get();
        // The box is centred in the whole bar, kept clear of both sides (its own layer has no hitbox, so the bar
        // still drags everywhere else).
        let controls_w = if csd { 3. * window_chrome::CONTROL_W } else { 0. };
        let reserve = BRAND_W.max(controls_w) + space::SM;
        div()
            .id("title-bar")
            .relative()
            .flex()
            .flex_none()
            .items_center()
            .w_full()
            .h(z(height::TITLE_BAR))
            .bg(t.bg.panel)
            .when(!theme::modern(), |d| d.border_b_1().border_color(t.border.strong))
            .child(self.brand(cx))
            .child(div().flex_1())
            .when(csd, |d| d.child(window_chrome::window_controls(window)))
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .px(z(reserve))
                    .child(self.cc_box(cx)),
            )
            // Windows: the OS moves, snaps, maximizes on double click and shows the window menu.
            .when(csd && window_chrome::windows_custom(), |d| d.window_control_area(gpui::WindowControlArea::Drag))
            .when(csd && !window_chrome::windows_custom(), |d| {
                d.on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|w, e: &gpui::MouseDownEvent, window, _| {
                        if e.click_count == 2 {
                            w.title_pressed = false;
                            window.zoom_window();
                        } else {
                            w.title_pressed = true;
                        }
                    }),
                )
                .on_mouse_move(cx.listener(|w, e: &gpui::MouseMoveEvent, window, _| {
                    if w.title_pressed && e.pressed_button == Some(MouseButton::Left) {
                        w.title_pressed = false;
                        window.start_window_move();
                    }
                }))
                .on_mouse_up(MouseButton::Left, cx.listener(|w, _, _, _| w.title_pressed = false))
                .on_click(|e, window, _| {
                    if e.is_right_click() {
                        window.show_window_menu(e.position());
                    }
                })
            })
    }

    /// For an attached Dirigent (`crate::remote`): the sessions as this Sessions panel shows them, in its order.
    pub fn remote_rows(&self, cx: &gpui::App) -> Vec<crate::remote::Info> {
        use crate::remote::{AgentState, Info};
        let now = now_secs();
        let mut out = Vec::new();
        for (key, members) in self.groups() {
            let (group, color) = self.group_label(&key);
            let projects = self.row_projects(&key, &members);
            for (n, &i) in members.iter().enumerate() {
                let tab = &self.tabs[i];
                let view = tab.view.as_ref().map(|v| v.read(cx));
                let exited = view.is_some_and(|v| v.session.is_exited());
                let agent = if exited { agent::Agent::default() } else { self.agent(i) };
                let state = match agent.state {
                    agent::State::Working => AgentState::Working,
                    agent::State::NeedsYou => AgentState::NeedsYou,
                    agent::State::Done => AgentState::Done,
                    agent::State::Ready => AgentState::Ready,
                    agent::State::NoAgent if tab.claude_session.is_some() => AgentState::Resumable,
                    agent::State::NoAgent => AgentState::None,
                };
                let (totals, branch) = match &tab.repo {
                    TabRepo::Repo(root) => {
                        let st = self.repos.status(root);
                        (st.as_ref().map(|s| s.totals()).filter(|t| t.0 > 0), st.map(|s| s.branch.clone()))
                    }
                    _ => (None, None),
                };
                let changes = self.tracker.view(tab.id as u32);
                let agent_ran = tab.claude_session.is_some() || !changes.touched.is_empty();
                let changes = if agent_ran {
                    changes.summary.map(|(n, a, d)| (Some(n as u64), a, d))
                } else {
                    totals.map(|(_, a, d)| (None, a, d))
                };
                out.push(Info {
                    id: tab.id as u64,
                    title: self.tab_title(i),
                    cwd: tab.cwd.display().to_string(),
                    dir: Self::tree_root(tab).map(|d| d.display().to_string()).unwrap_or_default(),
                    group: group.clone(),
                    root: self.group_root(&key).or_else(|| self.tab_project(i)).map(|r| r.display().to_string()),
                    color: color.map(theme::pack),
                    own_group: key.own(),
                    branch: branch.is_some(),
                    second: of_project(
                        projects.as_ref().map(|p| p[n].as_str()),
                        branch.unwrap_or_else(|| short_path(&tab.cwd)),
                    ),
                    state,
                    unseen: agent.unseen,
                    ago: agent.last_activity.map(|a| ui::fmt_ago(now - a)),
                    since: agent.state_since.map(|s| fmt_for(now - s)),
                    changes,
                    banner: view.and_then(|v| v.banner().cloned()),
                });
            }
        }
        out
    }

    /// The Sessions panel showing a connected host (the server tab next to Sessions): the host, then its groups and
    /// rows as its own Sessions panel shows them.
    fn remote_list(&self, r: &super::remote_ui::Remote, items: &mut Vec<gpui::AnyElement>, cx: &mut Context<Self>) {
        let t = theme::get();
        let modern = theme::modern();
        let (attached, no) = (r.attached(), r.no);
        // Ids across hosts: the host above the row's or session's own.
        let uid = |i: usize| (no as usize) << 32 | i;
        let mut i = 0;
        while i < r.sessions.len() {
            let group = &r.sessions[i].group;
            let own = r.sessions[i].own_group;
            let n = r.sessions[i..].iter().take_while(|s| (&s.group, s.own_group) == (group, own)).count();
            let members = &r.sessions[i..i + n];
            let needs = members.iter().filter(|s| s.state == crate::remote::AgentState::NeedsYou).count();
            let root = members[0].root.clone();
            let gname = SharedString::from(format!("remote-group-{no}-{i}"));
            items.push(
                div()
                    .id(("remote-group", uid(i)))
                    .relative()
                    .group(gname.clone())
                    .flex()
                    .items_center()
                    .gap(z(space::SM))
                    .h(z(height::group_header()))
                    .mt(z(if modern { space::XL } else { space::MD }))
                    .px(z(space::MD))
                    .mx(z(space::SM))
                    .text_size(z(if modern { text_size::SM } else { text_size::MD }))
                    .children(
                        members[0].color.map(|c| div().flex_none().size(z(8.)).rounded_full().bg(theme::unpack(c))),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .max_w(gpui::relative(0.6))
                            .truncate()
                            .font_weight(if modern { FontWeight::MEDIUM } else { FontWeight::SEMIBOLD })
                            .text_color(if modern { t.text.muted } else { t.text.primary })
                            .child(group.clone()),
                    )
                    .child(div().flex_none().text_size(z(text_size::XS)).text_color(t.text.dim).child(n.to_string()))
                    .when(needs > 0, |d| {
                        d.child(
                            div()
                                .ml_auto()
                                .min_w_0()
                                .truncate()
                                .text_size(z(text_size::XS))
                                .text_color(t.state.needs_you)
                                .child(format!("{needs} need{} you", if needs == 1 { "s" } else { "" })),
                        )
                    })
                    // A new session there on the host, shown here as it starts.
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .right(z(space::XS))
                            .pl(z(space::XS))
                            .flex()
                            .items_center()
                            .bg(t.bg.hover)
                            .opacity(0.)
                            .group_hover(gname, |s| s.opacity(1.))
                            .child(
                                div()
                                    .id(("remote-plus", uid(i)))
                                    .size(z(20.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(z(radius::SM))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(t.bg.selected))
                                    .child(ui::icon(icon::PLUS, 13., t.text.muted))
                                    .tooltip(tip(match self.settings.plus_opens {
                                        crate::settings::PlusOpens::Dialog if members[0].root.is_some() => {
                                            format!("New session in {group} on {}… (Shift: right away)", r.name)
                                        }
                                        _ => format!("New session in {group} on {}", r.name),
                                    }))
                                    .on_click(cx.listener(move |w, ev: &ClickEvent, window, cx| {
                                        cx.stop_propagation();
                                        w.front_host(no, window, cx);
                                        w.remote_plus(root.clone(), own, ev.modifiers().shift, window, cx);
                                    })),
                            ),
                    )
                    .into_any_element(),
            );
            for s in members {
                let active = attached == Some(s.id) && self.host_in_front().is_some_and(|f| f.no == r.no);
                items.push(self.remote_row(r, s, active, cx));
            }
            i += n;
        }
    }

    /// One host session in the Sessions panel, drawn like `session_row`.
    fn remote_row(
        &self,
        r: &super::remote_ui::Remote,
        s: &crate::remote::Info,
        active: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        use crate::remote::AgentState;
        let t = theme::get();
        let (no, uid) = (r.no, (r.no as usize) << 32 | s.id as usize);
        if let Some(Modal::RemoteRename { host, tab, edit, .. }) = &self.modal
            && (*host, *tab) == (no, s.id)
        {
            return div()
                .id(("remote-row", uid))
                .px(z(space::MD))
                .py(z(space::XS))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation()) // inside: keep editing
                .child(text_field(edit))
                .into_any_element();
        }
        let bold = s.unseen;
        let dot = |size: f32, fill: Option<gpui::Rgba>| {
            div()
                .flex_none()
                .size(z(14.))
                .flex()
                .items_center()
                .justify_center()
                .child(div().size(z(size)).rounded_full().map(|d| match fill {
                    Some(c) => d.bg(c),
                    None => d.border_1().border_color(t.text.dim),
                }))
                .into_any_element()
        };
        let state_icon: gpui::AnyElement = match s.state {
            AgentState::Working => {
                self.spinner_drawn.set(true);
                let phase = (SPIN_EPOCH.elapsed().as_millis() % 1000) as f32 / 1000.;
                ui::icon(icon::SPINNER, 14., t.state.working)
                    .with_transformation(Transformation::rotate(percentage(phase)))
                    .into_any_element()
            }
            AgentState::NeedsYou => dot(8., Some(t.state.needs_you)),
            AgentState::Done => {
                ui::icon(icon::DONE, 14., if s.unseen { t.state.done } else { t.state.done_seen }).into_any_element()
            }
            AgentState::Ready => dot(7., None),
            AgentState::Resumable => ui::icon(icon::RESUMABLE, 13., t.text.dim).into_any_element(),
            AgentState::None => div().flex_none().size(z(14.)).into_any_element(),
        };
        let bar = if s.state == AgentState::NeedsYou {
            Some(t.state.needs_you)
        } else if active && !theme::modern() {
            Some(t.accent)
        } else {
            None
        };
        let color = s.color.map_or(t.text.dim, theme::unpack);
        let id = s.id;
        let asking = r.confirm_close == Some(id);
        let gname = SharedString::from(format!("remote-row-{uid}"));
        // Its x: closes the session there; with an agent in it, a second click confirms.
        let close = div()
            .id(("remote-close", uid))
            .flex()
            .items_center()
            .gap(z(space::XS))
            .px(z(space::XS))
            .cursor_pointer()
            .when(asking, |d| {
                d.child(div().text_size(z(text_size::XS)).text_color(t.state.needs_you).child("Close? Click again"))
            })
            .child(ui::icon(icon::CLOSE, 12., if asking { t.state.needs_you } else { t.text.muted }))
            .tooltip(tip("Close this session there"))
            .on_click(cx.listener(move |w, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                w.remote_close(no, id, cx);
            }));
        let renames = r.client.as_ref().is_some_and(|c| c.manages());
        let buttons = div()
            .absolute()
            .top(z(space::XS))
            .right(z(space::XS))
            .flex()
            .items_center()
            .rounded(z(radius::SM))
            .bg(t.bg.hover)
            .when(!asking, |d| d.opacity(0.).group_hover(gname.clone(), |s| s.opacity(1.)))
            .when(renames && !asking, |d| {
                d.child(
                    div()
                        .id(("remote-rename", uid))
                        .px(z(space::XS))
                        .cursor_pointer()
                        .child(ui::icon(icon::EDIT, 12., t.text.muted))
                        .tooltip(tip(crate::keys::sub("Rename this session there (F2). Empty: its automatic name")))
                        .on_click(cx.listener(move |w, _: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            w.remote_rename(no, id, window, cx);
                        })),
                )
            })
            .child(close);
        div()
            .id(("remote-row", uid))
            .group(gname)
            .child(buttons)
            .relative()
            .h(z(height::session_row()))
            .mx(z(space::SM))
            .px(z(space::MD))
            .flex()
            .flex_col()
            .justify_center()
            .gap(z(space::XXS))
            .rounded(z(radius::MD))
            .cursor_pointer()
            .border_1()
            .border_color(gpui::transparent_black())
            .when(active, |d| d.bg(t.bg.selected).border_color(t.border.subtle))
            .when(!active, |d| d.hover(|s| s.bg(t.bg.hover)))
            .when(r.client.is_none(), |d| d.opacity(0.5))
            .children(bar.map(|c| div().absolute().left_0().top(z(6.)).bottom(z(6.)).w(z(3.)).rounded_full().bg(c)))
            .on_click(cx.listener(move |w, _: &ClickEvent, window, cx| {
                w.show_host_session(no, id, window, cx);
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(z(space::SM))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(z(text_size::MD))
                            .font_weight(if bold { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                            .text_color(if active || bold { t.text.primary } else { t.text.muted })
                            .child(s.title.clone()),
                    )
                    .children(
                        s.ago
                            .clone()
                            .map(|a| div().flex_none().text_size(z(text_size::XS)).text_color(t.text.dim).child(a)),
                    )
                    .child(div().flex_none().child(state_icon)),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(z(space::XS))
                    .text_size(z(text_size::XS))
                    .text_color(t.text.dim)
                    .when(s.branch, |d| d.child(ui::icon(icon::BRANCH, 11., color)))
                    .child(div().min_w_0().truncate().child(s.second.clone()))
                    .children(s.changes.map(|(files, add, del)| {
                        let clamp = |v: u64| v.min(u32::MAX as u64) as u32;
                        div()
                            .ml_auto()
                            .flex_none()
                            .flex()
                            .gap(z(space::XS))
                            .children(
                                files.map(|n| {
                                    div().child(if n == 1 { "1 file".to_string() } else { format!("{n} files") })
                                }),
                            )
                            .child(line_counts(Some((clamp(add), clamp(del)))))
                    })),
            )
            .into_any_element()
    }

    /// The Sessions panel: project groups and their session rows.
    fn sessions_list(&mut self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let t = theme::get();
        let now = now_secs();
        let mut items: Vec<gpui::AnyElement> = Vec::new();
        if self.remote.as_ref().is_some_and(|r| r.list) {
            for r in self.hosts() {
                self.remote_group(r, &mut items, cx);
                self.remote_list(r, &mut items, cx);
            }
            items.push(
                div()
                    .id("remote-another")
                    .flex()
                    .items_center()
                    .gap(z(space::SM))
                    .h(z(height::group_header()))
                    .mt(z(space::MD))
                    .px(z(space::MD))
                    .mx(z(space::SM))
                    .rounded(z(radius::MD))
                    .cursor_pointer()
                    .hover(|s| s.bg(t.bg.hover))
                    .text_size(z(text_size::SM))
                    .text_color(t.text.dim)
                    .child(ui::icon(icon::PLUS, 13., t.text.dim))
                    .child("Connect another machine…")
                    .on_click(cx.listener(|w, _: &ClickEvent, window, cx| {
                        w.open_connect(cx);
                        window.focus(&w.focus, cx);
                    }))
                    .into_any_element(),
            );
            return div().id("sessions").size_full().overflow_y_scroll().pb(z(space::MD)).children(items);
        }
        for (gi, (key, members)) in self.groups().into_iter().enumerate() {
            let collapsed = self.is_collapsed(&key);
            let needs = members.iter().filter(|&&i| self.agent(i).state == agent::State::NeedsYou).count();
            let root = self.group_root(&key);
            let pinned = matches!(&key, GroupKey::Project(r) if self.projects.get(r).is_some_and(|p| p.pinned));
            let (name, color) = self.group_label(&key);
            let gname = SharedString::from(format!("gh-{}", key.uid()));
            let menu_here = self.menu.as_ref().is_some_and(|m| match m.kind {
                projects_ui::MenuKind::Group(id)
                | projects_ui::MenuKind::GroupColor(id)
                | projects_ui::MenuKind::New(Some(id)) => key == GroupKey::Own(id),
                projects_ui::MenuKind::Project
                | projects_ui::MenuKind::ProjectColor
                | projects_ui::MenuKind::New(None) => matches!(&key, GroupKey::Project(r) if *r == m.root),
                _ => false,
            });
            // Hover buttons: + (per `plus_opens`, by default the setup dialog), ▾ (with/without claude),
            // ⋯ (pin, rename, defaults, remove). Never toggle the group.
            let plus_hint = match self.settings.plus_opens {
                _ if root.is_none() => "New session… (picks the project first)",
                crate::settings::PlusOpens::Dialog => "New session… (Shift: start one right away)",
                _ => "New session here (Shift: the other claude choice)",
            };
            let buttons = (key != GroupKey::Other).then(|| {
                let b = |id: &'static str, glyph: &'static str, hint: &'static str| {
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
                        .tooltip(tip(hint))
                };
                let (k1, group) = (key.clone(), key.own());
                let (r2, r3) = (root.clone(), root.clone().unwrap_or_default());
                let (more, more_hint) = match group {
                    Some(id) => (projects_ui::MenuKind::Group(id), "Group: rename, color, remove"),
                    None => (projects_ui::MenuKind::Project, "Project: pin, rename, color, defaults"),
                };
                // Over the header's right end (no room reserved), on the header's hover background.
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .right(z(space::XS))
                    .pl(z(space::XS))
                    .flex()
                    .items_center()
                    .bg(t.bg.hover)
                    .when(!menu_here, |d| d.opacity(0.).group_hover(gname.clone(), |s| s.opacity(1.)))
                    .child(b("g-plus", icon::PLUS, plus_hint).on_click(cx.listener(
                        move |w, ev: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            w.group_plus(&k1, ev.modifiers().shift, window, cx);
                        },
                    )))
                    .children(r2.map(|root| {
                        b("g-new", icon::CHEVRON_DOWN, "New session…").on_click(cx.listener(
                            move |w, ev: &ClickEvent, _, cx| {
                                cx.stop_propagation();
                                w.open_menu(root.clone(), projects_ui::MenuKind::New(group), ev.position(), cx);
                            },
                        ))
                    }))
                    .child(b("g-more", icon::MORE, more_hint).on_click(cx.listener(
                        move |w, ev: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            w.open_menu(r3.clone(), more, ev.position(), cx);
                        },
                    )))
            });
            // Modern: groups are separated by space; classic: by a hairline. The header carries the project's color.
            let modern = theme::modern();
            if gi > 0 && !modern {
                items.push(div().h(z(1.)).mx(z(space::MD)).mt(z(space::MD)).bg(t.border.strong).into_any_element());
            }
            let dot = color.map(|c| div().flex_none().size(z(8.)).rounded_full().bg(c));
            let projects = self.row_projects(&key, &members);
            let (takes, k1, k2, k3) = (self.group_takes(&key), key.clone(), key.clone(), key.clone());
            items.push(
                div()
                    .id(SharedString::from(format!("group-{}", key.uid())))
                    .relative()
                    .when(menu_here, |d| d.bg(t.bg.hover)) // its buttons stay shown on the hover background
                    .flex()
                    .items_center()
                    .gap(z(space::SM))
                    .h(z(height::group_header()))
                    .mt(z(if gi > 0 && modern { space::XL } else { space::MD }))
                    .px(z(space::MD))
                    .mx(z(space::SM))
                    .rounded(z(radius::MD))
                    .cursor_pointer()
                    .hover(|s| s.bg(t.bg.hover))
                    // Modern: a section label, a step smaller and quieter than the sessions under it.
                    .text_size(z(if modern { text_size::SM } else { text_size::MD }))
                    .child(ui::icon(if collapsed { icon::CHEVRON_RIGHT } else { icon::CHEVRON_DOWN }, 12., t.text.dim))
                    .group(gname.clone())
                    .children(dot)
                    .child(
                        // The name keeps its room (up to 60 %); "N need you" gives way first.
                        div()
                            .flex_shrink_0()
                            .max_w(gpui::relative(0.6))
                            .truncate()
                            .font_weight(if modern { FontWeight::MEDIUM } else { FontWeight::SEMIBOLD })
                            .text_color(if modern { t.text.muted } else { t.text.primary })
                            .child(name),
                    )
                    .when(pinned, |d| d.child(div().flex_none().child(ui::icon(icon::PIN, 10., t.text.dim))))
                    .child(
                        div()
                            .flex_none()
                            .text_size(z(text_size::XS))
                            .text_color(t.text.dim)
                            .child(members.len().to_string()),
                    )
                    .when(needs > 0, |d| {
                        d.child(
                            div()
                                .ml_auto()
                                .min_w_0()
                                .truncate()
                                .text_size(z(text_size::XS))
                                .text_color(t.state.needs_you)
                                .child(format!("{needs} need{} you", if needs == 1 { "s" } else { "" })),
                        )
                    })
                    .children(buttons)
                    // A session dropped on the header goes to the group's end (also collapsed or empty).
                    .drag_over::<SessionDrag>(move |s, d, _, _| {
                        if d.group != k1 && takes.as_ref().is_none_or(|p| *p == d.project) {
                            s.bg(t.bg.selected)
                        } else {
                            s
                        }
                    })
                    .on_drop(cx.listener(move |w, d: &SessionDrag, _, cx| {
                        if let Some(from) = w.tab_idx(d.id) {
                            w.move_session(from, &k2, None, cx);
                        }
                    }))
                    .on_click(cx.listener(move |w, _: &ClickEvent, _, cx| w.toggle_group(&k3, cx)))
                    .into_any_element(),
            );
            if !collapsed {
                for (n, i) in members.into_iter().enumerate() {
                    items.push(self.session_row(i, projects.as_ref().map(|p| p[n].as_str()), now, cx));
                }
            }
        }
        items.push(
            div()
                .id("new-group")
                .flex()
                .items_center()
                .gap(z(space::SM))
                .h(z(height::group_header()))
                .mt(z(space::MD))
                .px(z(space::MD))
                .mx(z(space::SM))
                .rounded(z(radius::MD))
                .cursor_pointer()
                .hover(|s| s.bg(t.bg.hover))
                .text_size(z(text_size::SM))
                .text_color(t.text.dim)
                .child(ui::icon(icon::PLUS, 13., t.text.dim))
                .child("New group…")
                .tooltip(tip("A group of your own, for sessions of any project"))
                .on_click(cx.listener(|w, _: &ClickEvent, window, cx| w.ask_new_group(None, window, cx)))
                .into_any_element(),
        );
        div().id("sessions").size_full().overflow_y_scroll().pb(z(space::MD)).children(items)
    }

    /// One dock: its tabs and the panel it shows, the divider on the terminal's side. Collapsed: a 14 px strip with a
    /// chevron that reopens it; empty: nothing, except a drop strip while a tab is dragged.
    /// `inset`: right padding that keeps the content clear of the window's resize strip.
    fn dock(&mut self, d: Dock, inset: gpui::Pixels, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let t = theme::get();
        let lay = self.settings.layout;
        let shown = self.dock_shown(d);
        let target = move |el: gpui::Stateful<gpui::Div>, cx: &mut Context<Self>| {
            el.drag_over::<PanelDrag>(
                move |s, p: &PanelDrag, _, _| {
                    if lay.dock_of(p.0) != d { s.bg(t.bg.hover) } else { s }
                },
            )
            .on_drop(cx.listener(move |w, p: &PanelDrag, _, cx| w.move_panel(p.0, d, cx)))
        };
        let Some(shown) = shown.filter(|_| self.docks[d.ix()].open) else {
            let strip = shown.is_some();
            if !strip && !self.panel_drag {
                return None;
            }
            let el = div()
                .id(if d == Dock::Left { "dock-strip-left" } else { "dock-strip-right" })
                .flex_none()
                .w(z(if self.panel_drag { DROP_STRIP } else { COLLAPSED }))
                .h_full()
                .bg(t.bg.panel)
                .border_color(t.border.subtle)
                .map(|e| if d == Dock::Left { e.border_r_1() } else { e.border_l_1() })
                // Collapsed: a chevron in the middle pointing the way the dock opens.
                .when(strip && !self.panel_drag, |e| {
                    let (glyph, hint) = match d {
                        Dock::Left => (icon::CHEVRON_RIGHT, "Show the left sidebar"),
                        Dock::Right => (icon::CHEVRON_LEFT, "Show the right sidebar"),
                    };
                    let group = if d == Dock::Left { "dock-strip-left" } else { "dock-strip-right" };
                    e.group(group)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(ui::icon(glyph, 12., t.text.dim).group_hover(group, |s| s.text_color(t.text.primary)))
                        .tooltip(tip(hint))
                })
                .when(strip, |e| {
                    e.cursor_pointer()
                        .hover(|s| s.bg(t.bg.hover))
                        .on_click(cx.listener(move |w, _: &ClickEvent, _, cx| w.set_dock_open(d, true, cx)))
                });
            return Some(target(el, cx).into_any_element());
        };
        let body = match shown {
            Panel::Sessions => self.sessions_list(cx).into_any_element(),
            Panel::Changes => match self.host_in_front() {
                Some(r) => self.remote_changes(r, cx),
                None => self.git_panel.clone().cached(StyleRefinement::default().size_full()).into_any_element(),
            },
            Panel::Files => match self.host_in_front() {
                Some(r) => self.remote_files(r, cx),
                None => self.files_panel.clone().cached(StyleRefinement::default().size_full()).into_any_element(),
            },
            Panel::Search => {
                self.search_panel.clone().cached(StyleRefinement::default().size_full()).into_any_element()
            }
            Panel::Database => self.db_panel.clone().cached(StyleRefinement::default().size_full()).into_any_element(),
        };
        let content = div()
            .id(if d == Dock::Left { "dock-left" } else { "dock-right" })
            .w(z(self.dock_width(d)))
            .h_full()
            .pr(inset)
            .flex()
            .flex_col()
            .bg(t.bg.panel)
            .child(self.panel_tabs(d, shown, cx))
            .child(div().flex_1().min_h_0().child(body));
        let content = target(content, cx);
        let divider = divider(if d == Dock::Left { "divider" } else { "git-divider" }, DockDrag(d));
        let row = div().flex().flex_none().h_full();
        Some(
            match d {
                Dock::Left => row.child(content).child(divider),
                Dock::Right => row.child(divider).child(content),
            }
            .into_any_element(),
        )
    }

    /// `project`: named in the row, in a group that holds several.
    fn session_row(&self, i: usize, project: Option<&str>, now: i64, cx: &mut Context<Self>) -> gpui::AnyElement {
        let t = theme::get();
        let tab = &self.tabs[i];
        let session = tab.view.as_ref().map(|v| v.read(cx).session.clone());
        let (unread, exited) = session.as_ref().map_or((false, false), |s| (s.is_unread(), s.is_exited()));
        // While Settings is open no session is shown, so none is marked active; a click closes Settings.
        let active = i == self.active && !self.settings_open();
        let agent = if exited { agent::Agent::default() } else { self.agent(i) };
        let needs_you = agent.state == agent::State::NeedsYou;
        if let Some(Modal::Rename { tab: r, edit, .. }) = &self.modal
            && *r == i
        {
            return div()
                .id(("tab", tab.id))
                .px(z(space::MD))
                .py(z(space::XS))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation()) // inside: keep editing
                .child(text_field(edit))
                .into_any_element();
        }
        let bold = agent.unseen || (unread && !active);
        let state_icon: gpui::AnyElement = match agent.state {
            _ if exited => div()
                .id(("restart", tab.id))
                .flex_none()
                .rounded(z(radius::SM))
                .cursor_pointer()
                .hover(|s| s.bg(t.bg.hover))
                .child(ui::icon(icon::RESTART, 14., t.state.error))
                .tooltip(tip("Exited: click to restart"))
                .on_click(cx.listener(move |w, _: &ClickEvent, window, cx| {
                    if let Some(id) = w.tabs.get(i).and_then(|t| t.view.as_ref()).map(|v| v.entity_id()) {
                        w.restart(id, window, cx);
                    }
                    cx.stop_propagation();
                }))
                .into_any_element(),
            agent::State::Working => {
                // All spinners share one 10 fps tick (`spin_tick`), whatever their number; the angle comes from a
                // common clock, so they turn in step.
                self.spinner_drawn.set(true);
                let phase = (SPIN_EPOCH.elapsed().as_millis() % 1000) as f32 / 1000.;
                ui::icon(icon::SPINNER, 14., t.state.working)
                    .with_transformation(Transformation::rotate(percentage(phase)))
                    .into_any_element()
            }
            agent::State::NeedsYou => div()
                .flex_none()
                .size(z(14.))
                .flex()
                .items_center()
                .justify_center()
                .child(div().size(z(8.)).rounded_full().bg(t.state.needs_you))
                .into_any_element(),
            agent::State::Done => {
                ui::icon(icon::DONE, 14., if agent.unseen { t.state.done } else { t.state.done_seen })
                    .into_any_element()
            }
            agent::State::Ready => div()
                .flex_none()
                .size(z(14.))
                .flex()
                .items_center()
                .justify_center()
                .child(div().size(z(7.)).rounded_full().border_1().border_color(t.text.dim))
                .into_any_element(),
            agent::State::NoAgent if tab.claude_session.is_some() => {
                ui::icon(icon::RESUMABLE, 13., t.text.dim).into_any_element()
            }
            agent::State::NoAgent if unread && !active => div()
                .flex_none()
                .size(z(14.))
                .flex()
                .items_center()
                .justify_center()
                .child(div().size(z(6.)).rounded_full().bg(t.accent))
                .into_any_element(),
            agent::State::NoAgent => div().flex_none().size(z(14.)).into_any_element(),
        };
        let ago = agent.last_activity.map(|a| ui::fmt_ago(now - a));
        let (repo_totals, branch) = match &tab.repo {
            TabRepo::Repo(root) => {
                let st = self.repos.status(root);
                (st.as_ref().map(|s| s.totals()).filter(|t| t.0 > 0), st.map(|s| s.branch.clone()))
            }
            _ => (None, None),
        };
        // A tab whose agent ran shows that agent's files; the repo's totals only where no agent ran.
        let changes = self.tracker.view(tab.id as u32);
        let agent_ran = tab.claude_session.is_some() || !changes.touched.is_empty();
        let status = if agent_ran {
            changes.summary.map(|(n, a, d)| (Some(n), a, d))
        } else {
            repo_totals.map(|(_, a, d)| (None, a, d))
        };
        let second: gpui::AnyElement = if tab.dir_missing {
            div()
                .flex()
                .items_center()
                .gap(z(space::XS))
                .text_color(t.state.needs_you)
                .child(ui::icon(icon::WARNING, 11., t.state.needs_you))
                .child(div().min_w_0().truncate().child(format!("missing · {}", tilde(&tab.cwd))))
                .into_any_element()
        } else {
            let label = of_project(project, branch.unwrap_or_else(|| short_path(&tab.cwd)));
            div()
                .flex()
                .items_center()
                .gap(z(space::XS))
                // A linked worktree's branch: accent icon (its own checkout; it groups under the main project).
                .when(matches!(tab.repo, TabRepo::Repo(_)), |d| {
                    let plain = self.tab_project(i).map_or(t.text.dim, |r| self.project_color(&r));
                    d.child(ui::icon(icon::BRANCH, 11., if tab.main_root.is_some() { t.accent } else { plain }))
                })
                .child(div().min_w_0().truncate().child(label))
                .children(status.map(|(files, add, del)| {
                    let clamp = |v: u64| v.min(u32::MAX as u64) as u32;
                    div()
                        .ml_auto()
                        .flex_none()
                        .flex()
                        .gap(z(space::XS))
                        .children(
                            files
                                .map(|n| div().child(if n == 1 { "1 file".to_string() } else { format!("{n} files") })),
                        )
                        .child(line_counts(Some((clamp(add), clamp(del)))))
                }))
                .into_any_element()
        };
        // A session waiting on you gets a bar; classic also marks the active one with the accent.
        let bar = if needs_you {
            Some(t.state.needs_you)
        } else if active && !theme::modern() {
            Some(t.accent)
        } else {
            None
        };
        let row = SharedString::from(format!("row-{}", tab.id));
        // Hover: an x in the row's right corner, over the state icon (centered on it: 20 px over 14), on the row's
        // own background. Exited: left of the icon, which is the restart button then. Paint-time only.
        let close = div()
            .id(("close", tab.id))
            .absolute()
            .right(z(if exited { 18. } else { -3. }))
            .top(z(-3.))
            .size(z(20.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(z(radius::SM))
            .bg(if active { t.bg.selected } else { t.bg.hover })
            .cursor_pointer()
            .opacity(0.)
            .group_hover(row.clone(), |s| s.opacity(1.))
            .child(ui::icon(icon::CLOSE, 13., t.text.muted))
            .tooltip(tip("Close session (or middle click)"))
            .on_click(cx.listener(move |w, _: &ClickEvent, window, cx| {
                cx.stop_propagation();
                w.close_session(i, false, window, cx);
            }));
        let (group, project) = (self.group_key(i), self.tab_project(i));
        let takes = self.group_takes(&group);
        let name: SharedString = self.tab_title(i).into();
        let drag = SessionDrag { id: tab.id, group: group.clone(), project, pos: i, name: name.clone() };
        let (tab_id, accent, anchor, dragged) = (tab.id, t.accent, self.active_row.clone(), self.row_drag.clone());
        div()
            .id(("tab", tab.id))
            .group(row)
            .relative()
            .h(z(height::session_row()))
            .mx(z(space::SM))
            .px(z(space::MD))
            .flex()
            .flex_col()
            .justify_center()
            .gap(z(space::XXS))
            .rounded(z(radius::MD))
            .cursor_pointer()
            // A hairline on every row (transparent unless active): selecting one never shifts its text.
            .border_1()
            .border_color(gpui::transparent_black())
            .when(active, |d| d.bg(t.bg.selected).border_color(t.border.subtle))
            .when(!active, |d| d.hover(|s| s.bg(t.bg.hover)))
            .when(!active && crate::perf::forced_hover() == Some(i), |d| d.bg(t.bg.hover))
            .children(bar.map(|c| div().absolute().left_0().top(z(6.)).bottom(z(6.)).w(z(3.)).rounded_full().bg(c)))
            // Shift+F10 opens the active row's menu just below it: its bottom-left, as painted.
            .when(active, |d| {
                d.child(
                    canvas(move |b, _, _| anchor.set(Some(b.bottom_left())), |_, _, _, _| {}).absolute().size_full(),
                )
            })
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |w, e: &MouseDownEvent, window, cx| {
                    w.open_session_menu(i, Some(e.position), window, cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(move |w, _, window, cx| w.close_session(i, false, window, cx)),
            )
            // A line where it will land: within the group above when moving up, below when moving down; in another
            // group that takes the session, above.
            // Outside the window: into a new one, or into the one it is dropped on (`drop_watch`).
            .on_drag(drag, move |d: &SessionDrag, _, _, cx| {
                dragged.set(Some(d.id));
                cx.new(|_| RowGhost(d.name.clone()))
            })
            .drag_over::<SessionDrag>(move |s, d, _, _| match () {
                _ if d.id == tab_id => s,
                _ if d.group != group && takes.as_ref().is_some_and(|p| *p != d.project) => s,
                _ if d.group != group => s.border_t_2().border_color(accent),
                _ if d.pos > i => s.border_t_2().border_color(accent),
                _ => s.border_b_2().border_color(accent),
            })
            .on_drop(cx.listener(move |w, d: &SessionDrag, _, cx| w.drop_session(d, i, cx)))
            .on_click(cx.listener(move |w, e: &ClickEvent, window, cx| {
                if e.click_count() == 2 {
                    w.start_rename(i, window, cx);
                } else {
                    w.activate(i, window, cx);
                }
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(z(space::SM))
                    .child(
                        div()
                            .id(("tab-name", tab.id))
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(z(text_size::MD))
                            .font_weight(if bold { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                            .text_color(if active || bold { t.text.primary } else { t.text.muted })
                            .tooltip(tip(name.clone()))
                            .child(name),
                    )
                    .children(
                        ago.map(|a| div().flex_none().text_size(z(text_size::XS)).text_color(t.text.dim).child(a)),
                    )
                    .child(div().relative().flex_none().child(state_icon).child(close)),
            )
            .child(div().text_size(z(text_size::XS)).text_color(t.text.dim).child(second))
            .into_any_element()
    }

    /// Sees a dragged session row let go outside the window (the window a drag began in gets the pointer until then),
    /// and the pointer coming in, which on Wayland tells where such a row landed.
    fn drop_watch(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let (dragged, ws) = (self.row_drag.clone(), cx.entity().downgrade());
        canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                window.on_mouse_event(move |e: &gpui::MouseUpEvent, phase, window, cx| {
                    if phase != gpui::DispatchPhase::Capture || e.button != MouseButton::Left {
                        return;
                    }
                    let inside = gpui::Bounds::new(Default::default(), window.viewport_size()).contains(&e.position);
                    if let Some(id) = dragged.take()
                        && !inside
                        && cx.has_active_drag()
                        && let Ok(only) = ws.read_with(cx, |w, _| w.tabs.len() == 1)
                    {
                        crate::windows::dropped_out(id, e.position, only, window, cx);
                    }
                });
                window.on_mouse_event(|_: &gpui::MouseMoveEvent, phase, window, cx| {
                    if phase == gpui::DispatchPhase::Capture {
                        crate::windows::pointer_in(window.window_handle().window_id(), cx);
                    }
                });
            },
        )
        .absolute()
        .size_0()
    }

    /// Above the terminal: the session (name, short path) and the agent state with how long it's been in it. With
    /// files open it is also the tab row: the session tab shows the terminal, then one tab per file (click shows
    /// it, its x or a middle click closes it, also Ctrl+W). One row either way, so the terminal keeps its size.
    fn session_header(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let t = theme::get();
        let Some(tab) = self.tabs.get(self.active) else {
            return div().h(z(height::session_header())).flex_none().when(!theme::modern(), |d| d.bg(t.bg.elevated));
        };
        let name: SharedString = self.tab_title(self.active).into();
        let agent = self.agent(self.active);
        let since = agent.state_since.map(|s| fmt_for(now_secs() - s));
        // An extra shell (Ctrl+T) runs no tracked Claude: the session's state and plan belong to its own terminal.
        let in_shell = matches!(self.overlay, Some(Overlay::Terminal(..)));
        let state = match agent.state {
            _ if in_shell => None,
            agent::State::Working => Some(("Working", t.state.working)),
            agent::State::NeedsYou => Some(("Needs you", t.state.needs_you)),
            agent::State::Done => Some(("Done", t.state.done)),
            agent::State::Ready => Some(("Claude ready", t.text.muted)),
            agent::State::NoAgent => None,
        };
        let shown = match &self.overlay {
            Some(Overlay::File(f)) => Some(f.entity_id()),
            Some(Overlay::Terminal(v, _)) => Some(v.entity_id()),
            _ => None,
        };
        let has_files = !tab.files.is_empty() || !tab.terms.is_empty();
        let on_terminal = self.overlay.is_none();
        let session = div()
            .id("session-name")
            .flex()
            .items_center()
            .gap(z(space::MD))
            .min_w_0()
            .h_full()
            .child(ui::icon(icon::TERMINAL, 13., t.text.dim))
            .child(div().min_w_0().truncate().font_weight(FontWeight::MEDIUM).child(name.clone()))
            // The path gives up its width long before the name does.
            .child(crate::git_panel::shrink(
                div().min_w_0().truncate().text_color(t.text.dim).child(short_path(&tab.cwd)),
                1000.,
            ))
            .tooltip(tip(name))
            .when(has_files, |d| {
                tab_pill(d.px(z(space::MD)).ml(z(space::XS)), on_terminal).when(!on_terminal, |d| {
                    d.on_click(cx.listener(|w, _: &ClickEvent, window, cx| w.close_overlay(window, cx)))
                })
            })
            // With extra terminals open the session's own is one terminal tab among them: it closes too (the
            // first extra one takes its place; the session stays).
            .when(!tab.terms.is_empty(), |d| {
                let i = self.active;
                d.group("session-tab").pr(z(space::SM)).child(
                    div()
                        .id("session-tab-close")
                        .flex_none()
                        .p(z(space::XXS))
                        .rounded(z(radius::SM))
                        .cursor_pointer()
                        .hover(|s| s.bg(t.bg.selected))
                        .when(!on_terminal, |d| d.invisible().group_hover("session-tab", |s| s.visible()))
                        .tooltip(tip("Close this terminal (ends the shell; the next one takes its place)"))
                        .child(ui::icon(icon::CLOSE, 11., t.text.muted))
                        .on_click(cx.listener(move |w, _: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            w.ask_close_own_shell(i, window, cx);
                        })),
                )
            });
        let mut files = self.term_tab_list(shown, cx);
        files.extend(self.file_tab_list(shown, cx));
        // On a split: back to this session alone. (Splitting: drag a session from the sidebar onto the terminal.)
        let unsplit = self.shown_panes().map(|_| {
            icon_button("unsplit", icon::SPLIT, true)
                .occlude()
                .flex_none()
                .tooltip(tip("Close the split: one terminal again (the others keep running)"))
                .on_click(cx.listener(|w, _: &ClickEvent, _, cx| w.unsplit(cx)))
        });
        let plus = icon_button("new-terminal", icon::PLUS, false)
            .occlude()
            .flex_none()
            .tooltip(tip(crate::keys::sub("New terminal  Ctrl+T")))
            .on_click(cx.listener(|w, _: &ClickEvent, window, cx| w.new_terminal(window, cx)));
        ui::overlay_header()
            .h(z(height::session_header()))
            .when(has_files, |d| d.pl(z(0.)).gap(z(0.)))
            .child(session)
            .when(has_files, |d| {
                d.child(
                    div()
                        .id("file-tabs")
                        .flex()
                        .items_center()
                        .gap(z(space::XXS))
                        .pl(z(space::XXS))
                        .h_full()
                        .min_w_0()
                        .overflow_x_scroll()
                        .children(files),
                )
            })
            .child(
                div().flex_none().flex().px(z(space::XS)).child(plus).child(self.browser_button(cx)).children(unsplit),
            )
            .children(state.map(|(label, color)| {
                div()
                    .ml_auto()
                    .pl(z(space::MD))
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(z(space::SM))
                    .text_size(z(text_size::XS))
                    .children(agent.plan.clone().map(|plan| self.copy_plan_button(plan, cx)))
                    .child(div().size(z(6.)).rounded_full().bg(color))
                    .child(div().text_color(t.text.muted).child(match &since {
                        Some(s) => format!("{label} · {s}"),
                        None => label.to_string(),
                    }))
            }))
    }

    /// The globe in the session's header (a host's too).
    pub(super) fn browser_button(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        icon_button("browser", icon::GLOBE, self.browser_open)
            .occlude()
            .flex_none()
            .tooltip(tip(crate::keys::sub("Browser beside Claude: open your app, note what to change  Ctrl+Shift+L")))
            .on_click(cx.listener(|w, _: &ClickEvent, window, cx| w.toggle_browser(window, cx)))
    }

    /// Copies the plan Claude put up for approval (ExitPlanMode), whole, as Markdown.
    fn copy_plan_button(&self, plan: Arc<str>, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let t = theme::get();
        let copied = self.copied_plan.as_ref().is_some_and(|c| Arc::ptr_eq(c, &plan));
        div()
            .id("copy-plan")
            .occlude()
            .flex()
            .items_center()
            .gap(z(space::XS))
            .mr(z(space::SM))
            .px(z(space::SM))
            .py(z(2.))
            .rounded(z(radius::SM))
            .border_1()
            .border_color(t.accent)
            .cursor_pointer()
            .text_color(t.accent)
            .hover(|s| s.bg(t.bg.hover))
            .child(ui::icon(if copied { icon::CHECK } else { icon::COPY }, 12., t.accent))
            .child(if copied { "Copied" } else { "Copy plan" })
            .tooltip(tip("Copy Claude's whole plan as Markdown"))
            .on_click(cx.listener(move |w, _: &ClickEvent, _, cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(plan.to_string()));
                w.copied_plan = Some(plan.clone());
                cx.notify();
            }))
    }

    /// The active session's extra shells (Ctrl+T) for the header row, each named after the program in front in it
    /// (`bash`, `vim`, ...; "Terminal 2" on where that can't be read: the session's own is 1).
    fn term_tab_list(&self, shown: Option<gpui::EntityId>, cx: &mut Context<Self>) -> Vec<gpui::Stateful<gpui::Div>> {
        let t = theme::get();
        let Some(tab) = self.tabs.get(self.active) else { return Vec::new() };
        tab.terms
            .iter()
            .enumerate()
            .map(|(n, v)| {
                let id = v.entity_id();
                let active = Some(id) == shown;
                let view = v.clone();
                let label: SharedString = match &v.read(cx).proc_name {
                    Some(p) => p.clone().into(),
                    None => format!("Terminal {}", n + 2).into(),
                };
                let ghost = label.clone();
                div()
                    .id(gpui::ElementId::NamedInteger("term-tab".into(), id.as_u64()))
                    .group("term-tab")
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(z(space::SM))
                    .pl(z(space::MD))
                    .pr(z(space::SM))
                    .map(|d| tab_pill(d, active))
                    .child(ui::icon(icon::TERMINAL, 13., t.text.dim))
                    .child(div().max_w(z(200.)).truncate().child(label))
                    .child(
                        div()
                            .id(gpui::ElementId::NamedInteger("term-tab-close".into(), id.as_u64()))
                            .flex_none()
                            .p(z(space::XXS))
                            .rounded(z(radius::SM))
                            .cursor_pointer()
                            .hover(|s| s.bg(t.bg.selected))
                            .when(!active, |d| d.invisible().group_hover("term-tab", |s| s.visible()))
                            .tooltip(tip("Close (ends the shell)"))
                            .child(ui::icon(icon::CLOSE, 11., t.text.muted))
                            .on_click(cx.listener(move |w, _: &ClickEvent, window, cx| {
                                cx.stop_propagation();
                                w.close_term(id, window, cx);
                            })),
                    )
                    .on_click(cx.listener(move |w, _: &ClickEvent, window, cx| w.show_term(view.clone(), window, cx)))
                    // Dragged onto the terminal: into a split.
                    .on_drag(TermDrag(id), move |_, _, _, cx| cx.new(|_| RowGhost(ghost.clone())))
                    .on_mouse_down(
                        MouseButton::Middle,
                        cx.listener(move |w, _: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            w.close_term(id, window, cx);
                        }),
                    )
            })
            .collect()
    }

    /// The active session's file tabs for the header row; `shown` is the one over the terminal.
    fn file_tab_list(&self, shown: Option<gpui::EntityId>, cx: &mut Context<Self>) -> Vec<gpui::Stateful<gpui::Div>> {
        let t = theme::get();
        self.file_tabs()
            .iter()
            .map(|f| {
                let id = f.entity_id();
                let active = Some(id) == shown;
                let name = f.read(cx).path.file_name().map_or(String::new(), |n| n.to_string_lossy().into_owned());
                let (glyph, glyph_color) = (ui::file_icon(&name), ui::file_color(&name));
                let view = f.clone();
                div()
                    .id(gpui::ElementId::NamedInteger("file-tab".into(), id.as_u64()))
                    .group("file-tab")
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(z(space::SM))
                    .pl(z(space::MD))
                    .pr(z(space::SM))
                    .map(|d| tab_pill(d, active))
                    .child(ui::file_glyph(&name, 13., ui::icon(glyph, 13., glyph_color)))
                    .child(div().max_w(z(200.)).truncate().child(name))
                    .child(
                        div()
                            .id(gpui::ElementId::NamedInteger("file-tab-close".into(), id.as_u64()))
                            .flex_none()
                            .p(z(space::XXS))
                            .rounded(z(radius::SM))
                            .cursor_pointer()
                            .hover(|s| s.bg(t.bg.selected))
                            .when(!active, |d| d.invisible().group_hover("file-tab", |s| s.visible()))
                            .tooltip(tip(crate::keys::sub("Close  Ctrl+W")))
                            .child(ui::icon(icon::CLOSE, 11., t.text.muted))
                            .on_click(cx.listener(move |w, _: &ClickEvent, window, cx| {
                                cx.stop_propagation();
                                w.close_file(id, window, cx);
                            })),
                    )
                    .on_click(
                        cx.listener(move |w, _: &ClickEvent, window, cx| w.show_file_tab(view.clone(), window, cx)),
                    )
                    .on_mouse_down(
                        MouseButton::Middle,
                        cx.listener(move |w, _: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            w.close_file(id, window, cx);
                        }),
                    )
            })
            .collect()
    }

    /// A dock's tabs: one icon per panel living there (always shown, even alone: drag it or right click it to move
    /// the panel to the other dock).
    fn panel_tabs(&self, d: Dock, shown: Panel, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let t = theme::get();
        let lay = self.settings.layout;
        let changes = match self.tabs.get(self.active).map(|t| &t.repo) {
            Some(TabRepo::Repo(root)) if lay.changes == d => self.repos.status(root).map_or(0, |s| s.totals().0),
            _ => 0,
        };
        let ws = cx.entity().downgrade();
        let tabs: Vec<_> = lay
            .panels(d)
            .map(|p| {
                let remote_list = p == Panel::Sessions && self.remote.as_ref().is_some_and(|r| r.list);
                let here = p == shown;
                let active = here && !remote_list;
                let (glyph, hint) = match p {
                    Panel::Sessions => (icon::SESSIONS, crate::keys::sub("Sessions  Ctrl+Shift+B")),
                    Panel::Files => (icon::FILES, crate::keys::sub("Files  Ctrl+Shift+E")),
                    Panel::Changes => (icon::CHANGES, crate::keys::sub("Changes  Ctrl+Shift+G")),
                    Panel::Search => (icon::SEARCH, crate::keys::sub("Search in files  Ctrl+Shift+F")),
                    Panel::Database => (icon::DATABASE, "Database"),
                };
                let ws = ws.clone();
                div()
                    .flex()
                    .items_center()
                    .gap(z(space::XXS))
                    .h_full()
                    // Classic: the shown panel's icon is underlined with the accent.
                    .when(!theme::modern(), |d| {
                        d.border_b_2().border_color(if active { t.accent } else { gpui::transparent_black().into() })
                    })
                    .child(
                        square_button(SharedString::from(hint), glyph, active)
                            .tooltip(tip(hint))
                            .on_click(cx.listener(move |w, _: &ClickEvent, _, cx| {
                                if p == Panel::Sessions {
                                    w.show_remote_list(false, cx);
                                }
                                w.set_panel_tab(p, cx)
                            }))
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(move |w, e: &MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    w.open_menu(PathBuf::new(), projects_ui::MenuKind::Panel(p), e.position, cx);
                                }),
                            )
                            .on_drag(PanelDrag(p), move |drag, _, _, cx| {
                                // Not inside a workspace update here: flag the drag so empty / collapsed docks
                                // offer a drop strip.
                                let _ = ws.update(cx, |w, cx| {
                                    w.panel_drag = true;
                                    cx.notify();
                                });
                                let label = drag.0.label();
                                cx.new(|_| RowGhost(label.into()))
                            }),
                    )
                    // Not connected, but a host was before: the way back to it.
                    .when(p == Panel::Sessions && self.remote.is_none() && !self.remote_hosts.is_empty(), |d| {
                        d.child(
                            square_button(SharedString::from("remote-saved"), icon::SERVER, false)
                                .tooltip(tip("Connect to another machine's Dirigent…"))
                                .on_click(cx.listener(|w, _: &ClickEvent, window, cx| {
                                    w.open_connect(cx);
                                    window.focus(&w.focus, cx);
                                })),
                        )
                    })
                    // Connected to another machine: its sessions, one click away from these.
                    .when(p == Panel::Sessions && self.remote.is_some(), |d| {
                        let on = remote_list && here;
                        let names: Vec<_> = self.hosts().iter().map(|r| r.name.clone()).collect();
                        let hint = format!("Sessions on {}", names.join(", "));
                        // A dot while one of them needs you and they aren't on screen.
                        let needs = !on
                            && self
                                .hosts()
                                .iter()
                                .any(|r| r.sessions.iter().any(|s| s.state == crate::remote::AgentState::NeedsYou));
                        d.child(
                            square_button(SharedString::from("remote-list"), icon::SERVER, on)
                                .relative()
                                .when(needs, |b| {
                                    b.child(
                                        div()
                                            .absolute()
                                            .top(z(3.))
                                            .right(z(3.))
                                            .size(z(6.))
                                            .rounded_full()
                                            .bg(theme::get().state.needs_you),
                                    )
                                })
                                .tooltip(tip(hint))
                                .on_click(cx.listener(|w, _: &ClickEvent, _, cx| w.show_remote_list(true, cx))),
                        )
                    })
                    // The changed-file count belongs to the Changes icon, not the end of the row.
                    .when(p == Panel::Changes && changes > 0, |d| {
                        d.child(
                            div()
                                .pr(z(space::XS))
                                .text_size(z(text_size::XS))
                                .text_color(t.text.dim)
                                .child(changes.to_string()),
                        )
                    })
            })
            .collect();
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(z(space::XS))
            .h(z(height::TAB_BAR))
            .px(z(space::MD))
            .border_b_1()
            .map(|d| {
                if theme::modern() {
                    d.border_color(t.border.subtle)
                } else {
                    d.bg(t.bg.elevated).border_color(t.border.strong)
                }
            })
            .children(tabs)
            .child(div().flex_1())
            .child(
                square_button(
                    if d == Dock::Left { "collapse-left" } else { "collapse-right" },
                    if d == Dock::Left { icon::SIDEBAR_CLOSE } else { icon::DOCK_RIGHT_CLOSE },
                    false,
                )
                .tooltip(tip(if lay.sessions == d { crate::keys::sub("Hide dock  Ctrl+Shift+B") } else { "Hide dock" }))
                .on_click(cx.listener(move |w, _: &ClickEvent, _, cx| w.set_dock_open(d, false, cx))),
            )
    }

    /// Bottom bar: Claude usage limits, session counts, the active branch.
    fn status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let t = theme::get();
        let now = now_secs();
        let (five, seven) = self.agents.as_ref().map_or((None, None), |h| {
            let b = h.board.lock().unwrap();
            (b.five_hour, b.seven_day)
        });
        // Nothing here (no Claude ran on this machine): the connected host's.
        let (five, seven) = match &self.remote {
            Some(r) if five.is_none() && seven.is_none() => r.limits,
            _ => (five, seven),
        };
        let left = self.settings.limits_remaining;
        let limit = |label: &'static str, l: Option<hook::Limit>| {
            l.map(|l| {
                let pct = limit_pct(l, now);
                let detail = if l.resets_at > now {
                    format!("{} · {}", pct_text(pct, left), fmt_remaining(l.resets_at - now))
                } else {
                    "reset".to_string()
                };
                div()
                    .flex()
                    .items_center()
                    .gap(z(space::SM))
                    .child(div().text_color(t.text.dim).child(label))
                    .child(ui::meter(pct, left, 56.))
                    .child(div().text_color(t.text.muted).child(detail))
            })
        };
        let limits = (five.is_some() || seven.is_some()).then(|| {
            div()
                .id("limits")
                .flex()
                .items_center()
                .gap(z(space::XL))
                .cursor_pointer()
                .children(limit("5h", five))
                .children(limit("Week", seven))
                .tooltip(tip("Claude usage by window and session"))
                .on_click(cx.listener(|w, _: &ClickEvent, _, cx| {
                    w.usage_open = !w.usage_open;
                    cx.notify();
                }))
        });
        let needs = self.needs_you_count();
        let branch = match self.tabs.get(self.active).map(|t| &t.repo) {
            Some(TabRepo::Repo(root)) => self.repos.status(root).map(|s| (s.branch.clone(), s.ab)),
            _ => None,
        };
        let n = self.tabs.len();
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(z(space::XL))
            .h(z(height::STATUS_BAR))
            .px(z(space::LG))
            .bg(t.bg.panel)
            .when(!theme::modern(), |d| d.border_t_1().border_color(t.border.strong))
            .text_size(z(text_size::XS))
            .children(limits)
            .child(div().flex_1())
            .children(self.plugin_bar.iter().enumerate().filter_map(|(i, b)| {
                let (text, color, why) = match b.text.as_ref()? {
                    Ok(line) if line.is_empty() => return None,
                    Ok(line) => (line.chars().take(60).collect::<String>(), t.text.dim, None),
                    Err(e) => ("failed".to_string(), t.state.needs_you, Some(e.clone())),
                };
                let tip_text = match why {
                    Some(e) => format!("{} (plugin {}): {e}", b.title, b.from),
                    None => format!("{}, from the plugin {}", b.title, b.from),
                };
                Some(
                    div()
                        .id(("plugin-bar", i))
                        .text_color(color)
                        .child(format!("{}: {text}", b.title))
                        .tooltip(ui::tip(tip_text)),
                )
            }))
            .children(self.flash.as_ref().map(|(text, _)| {
                // Keyed by the text: a new message fades in again.
                let id = gpui::ElementId::Name(format!("flash-{text}").into());
                ui::fade_in(div().text_color(t.text.primary).child(text.clone()), id, ui::motion::FAST)
            }))
            .when(!self.settings_notes.is_empty(), |d| {
                let n = self.settings_notes.len();
                d.child(
                    div()
                        .id("settings-notes")
                        .flex()
                        .items_center()
                        .gap(z(space::XS))
                        .cursor_pointer()
                        .text_color(t.state.needs_you)
                        .child(ui::icon(icon::WARNING, 11., t.state.needs_you))
                        .child(format!("Settings: {n} problem{}", if n == 1 { "" } else { "s" }))
                        .on_click(cx.listener(|w, _: &ClickEvent, window, cx| {
                            if !w.settings_open() {
                                w.open_settings(window, cx);
                            }
                        })),
                )
            })
            .children(self.update.as_ref().filter(|_| self.settings.check_updates).map(|(v, phase)| {
                use crate::update::{self, Phase};
                let v = update::show(*v);
                let installs = update::self_updates();
                let (label, hint, color) = match phase {
                    Phase::Available if installs => {
                        (format!("Update to {v}…"), format!("Install Dirigent {v} and restart"), t.accent)
                    }
                    Phase::Available => (format!("Dirigent {v} available"), "Open the release page".into(), t.accent),
                    Phase::Downloading => (format!("Downloading {v}…"), "Then Dirigent restarts".into(), t.text.muted),
                    Phase::Ready(_) => (
                        format!("Update to {v} ready"),
                        "Waits for your unsaved edits. Save them, then click to restart.".into(),
                        t.state.needs_you,
                    ),
                    Phase::Failed(e) => {
                        (format!("Update to {v} failed"), format!("{e}. Click to try again."), t.state.error)
                    }
                };
                let busy = *phase == Phase::Downloading;
                div()
                    .id("status-update")
                    .flex()
                    .items_center()
                    .gap(z(space::XS))
                    .text_color(color)
                    .when(!busy, |d| d.cursor_pointer().hover(|s| s.text_color(t.text.primary)))
                    .child(ui::icon(
                        if installs || busy || matches!(phase, Phase::Ready(_)) {
                            icon::REFRESH
                        } else {
                            icon::EXTERNAL
                        },
                        11.,
                        color,
                    ))
                    .child(label)
                    .tooltip(tip(hint))
                    .on_click(cx.listener(|w, _: &ClickEvent, window, cx| w.update_clicked(window, cx)))
            }))
            .children(self.hosts().into_iter().map(|r| {
                let (on, no) = (r.client.is_some(), r.no);
                div()
                    .id(("status-remote", no as usize))
                    .flex()
                    .items_center()
                    .gap(z(space::XS))
                    .text_color(if on { t.accent } else { t.text.muted })
                    .cursor_pointer()
                    .hover(|s| s.text_color(t.text.primary))
                    .child(ui::icon(icon::SERVER, 11., if on { t.accent } else { t.text.dim }))
                    .child(r.name.clone())
                    .tooltip(tip("Show this host's sessions"))
                    .on_click(cx.listener(move |w, _: &ClickEvent, window, cx| {
                        w.front_host(no, window, cx);
                        w.show_remote(true, window, cx)
                    }))
            }))
            .children(branch.map(|(b, ab)| {
                div()
                    .id("status-branch")
                    .flex()
                    .items_center()
                    .gap(z(space::XS))
                    .text_color(t.text.muted)
                    .cursor_pointer()
                    .hover(|s| s.text_color(t.text.primary))
                    .child(ui::icon(icon::BRANCH, 11., t.text.dim))
                    .child(b)
                    .children(ab.map(ui::ahead_behind).filter(|s| !s.is_empty()))
                    .tooltip(tip(crate::keys::sub("Switch or create a branch (Ctrl+Shift+O)")))
                    .on_click(cx.listener(|w, _: &ClickEvent, window, cx| w.open_branches(window, cx)))
            }))
            .child(div().text_color(t.text.dim).child(format!("{n} session{}", if n == 1 { "" } else { "s" })))
            .when(needs > 0, |d| {
                d.child(
                    div()
                        .text_color(t.state.needs_you)
                        .child(format!("{needs} need{} you", if needs == 1 { "s" } else { "" })),
                )
            })
    }

    /// An open modal over the window: the dimming fades in and the dialog rises 6 px into place (one-shot, so
    /// the window is idle again after `motion::BASE`). Keyed by the modal's kind: a different dialog animates again.
    fn modal_layer(&self, modal: gpui::AnyElement) -> impl IntoElement + use<> {
        let t = theme::get();
        let kind = self.modal.as_ref().map(std::mem::discriminant);
        let id = |part: &str| gpui::ElementId::Name(format!("modal-{part}-{kind:?}").into());
        div()
            .absolute()
            .size_full()
            .child(ui::fade_in(div().absolute().size_full().bg(t.bg.scrim), id("scrim"), ui::motion::BASE))
            .child(div().absolute().size_full().child(modal).with_animation(
                id("card"),
                gpui::Animation::new(ui::motion::BASE).with_easing(gpui::ease_out_quint()),
                |d, v| d.opacity(v).top(z(6. * (1. - v))),
            ))
    }

    fn modal_view(&self, window: &Window, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let t = theme::get();
        let card = || {
            div()
                .w(z(520.))
                .h_auto()
                .p(z(space::XL))
                .flex()
                .flex_col()
                .gap(z(space::MD))
                .occlude()
                .rounded(z(radius::XL))
                .bg(t.bg.elevated)
                .border_1()
                .border_color(t.border.strong)
                .shadow_lg()
        };
        // `occlude`: clicks never reach (and focus) what is under the modal. The dimming is drawn by `render`
        // (`modal_layer`), so it can fade while the card rises.
        // A press on the dimming (outside the card, which occludes it) closes the dialog, like Esc.
        let scrim = || {
            div()
                .absolute()
                .size_full()
                .occlude()
                .flex()
                .justify_center()
                .items_start()
                .pt(z(120.))
                .on_mouse_down(MouseButton::Left, cx.listener(|w, _, window, cx| w.close_modal(window, cx)))
        };
        if let Some(Modal::Confirm { title, body, files, ok, danger, then }) = &self.modal {
            let (ok, danger) = (*ok, *danger);
            let glyph = if danger {
                ui::icon(icon::WARNING, 15., t.state.error)
            } else if matches!(then, Then::Update(_)) {
                ui::icon(icon::REFRESH, 15., t.accent)
            } else if matches!(then, Then::TrustPlugin(_)) {
                ui::icon(icon::WARNING, 15., t.state.needs_you)
            } else {
                ui::icon(icon::BRANCH, 15., t.accent)
            };
            // Commit-confirm list: shared / via-command files stand out (they may hold other work).
            let list = (!files.is_empty()).then(|| {
                div()
                    .id("confirm-files")
                    .max_h(z(240.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(z(space::XXS))
                    .p(z(space::SM))
                    .rounded(z(radius::MD))
                    .bg(t.bg.input)
                    .font_family(MONO_FONT)
                    .text_size(z(text_size::XS))
                    .children(files.iter().map(|(path, m)| {
                        let flagged = m.shared || m.via_command;
                        let tag = |icon_path: &'static str, label: &'static str| {
                            div()
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap(z(space::XXS))
                                .child(ui::icon(icon_path, 11., t.state.needs_you))
                                .child(label)
                        };
                        div()
                            .flex()
                            .items_center()
                            .gap(z(space::SM))
                            .text_color(if flagged { t.state.needs_you } else { t.text.primary })
                            .child(div().min_w_0().flex_1().truncate().child(path.clone()))
                            .when(m.shared, |d| d.child(tag(icon::SHARED, "shared")))
                            .when(m.via_command, |d| d.child(tag(icon::VIA_COMMAND, "via command")))
                    }))
            });
            let flagged = files.iter().any(|(_, m)| m.shared || m.via_command);
            let button = |id: &'static str, label: &'static str, danger: bool| {
                div()
                    .id(id)
                    .px(z(space::MD))
                    .py(z(space::XS))
                    .rounded(z(radius::MD))
                    .text_size(z(text_size::SM))
                    .cursor_pointer()
                    .when(danger, |d| d.bg(t.state.error).text_color(t.text.on_accent))
                    .when(!danger && label != "Cancel", |d| d.bg(t.accent).text_color(t.text.on_accent))
                    .when(label == "Cancel", |d| d.border_1().border_color(t.border.strong).text_color(t.text.primary))
                    .hover(|s| s.opacity(0.85))
                    .child(label)
            };
            return Some(
                scrim()
                    .child(
                        card()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(z(space::SM))
                                    .child(glyph)
                                    .child(div().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(title.clone())),
                            )
                            .child(div().text_size(z(text_size::SM)).text_color(t.text.muted).child(body.clone()))
                            .children(list)
                            .when(flagged, |d| {
                                d.child(div().text_size(z(text_size::XS)).text_color(t.state.needs_you).child(
                                    "Highlighted: shared with another session or changed by a shell command (best effort): check they hold only this agent's work.",
                                ))
                            })
                            .child(
                                div()
                                    .flex()
                                    .justify_end()
                                    .gap(z(space::SM))
                                    .child(button("confirm-cancel", "Cancel", false).on_click(cx.listener(|w, _: &ClickEvent, window, cx| {
                                        w.close_modal(window, cx)
                                    })))
                                    .child(button("confirm-ok", ok, danger).on_click(cx.listener(|w, _: &ClickEvent, window, cx| {
                                        w.confirm_ok(window, cx)
                                    }))),
                            )
                            .child(div().text_size(z(text_size::XS)).text_color(t.text.dim).child(format!("Enter to {} · Esc to cancel", ok.to_lowercase()))),
                    )
                    .into_any_element(),
            );
        }
        if let Some(Modal::CloseWindow { remember }) = &self.modal {
            let n = self.tabs.len();
            let sessions = if n == 1 { "its session".to_string() } else { format!("its {n} sessions") };
            let button = |id: &'static str, label: &'static str| {
                div()
                    .id(id)
                    .px(z(space::MD))
                    .py(z(space::XS))
                    .rounded(z(radius::MD))
                    .text_size(z(text_size::SM))
                    .cursor_pointer()
                    .hover(|s| s.opacity(0.85))
                    .child(label)
            };
            return Some(
                scrim()
                    .child(
                        card()
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(format!("Close this window and {sessions}?")),
                            )
                            .child(div().text_size(z(text_size::SM)).text_color(t.text.muted).child(
                                "Moving keeps everything running, in the other window. Closing stops what runs there.",
                            ))
                            .child(
                                div()
                                    .id("close-window-remember")
                                    .flex()
                                    .items_center()
                                    .gap(z(space::SM))
                                    .text_size(z(text_size::SM))
                                    .cursor_pointer()
                                    .child(ui::checkbox(if *remember { ui::Check::On } else { ui::Check::Off }))
                                    .child("Don't ask again")
                                    .child(
                                        div()
                                            .text_size(z(text_size::XS))
                                            .text_color(t.text.dim)
                                            .child("Settings → General changes it back"),
                                    )
                                    .on_click(cx.listener(|w, _: &ClickEvent, _, cx| {
                                        if let Some(Modal::CloseWindow { remember }) = &mut w.modal {
                                            *remember = !*remember;
                                            cx.notify();
                                        }
                                    })),
                            )
                            .child(
                                div()
                                    .flex()
                                    .justify_end()
                                    .gap(z(space::SM))
                                    .child(
                                        button("close-window-cancel", "Cancel")
                                            .border_1()
                                            .border_color(t.border.strong)
                                            .on_click(
                                                cx.listener(|w, _: &ClickEvent, window, cx| w.close_modal(window, cx)),
                                            ),
                                    )
                                    .child(
                                        button(
                                            "close-window-end",
                                            if n == 1 { "Close session" } else { "Close sessions" },
                                        )
                                        .bg(t.state.error)
                                        .text_color(t.text.on_accent)
                                        .on_click(cx.listener(
                                            |w, _: &ClickEvent, window, cx| w.close_window_as(false, window, cx),
                                        )),
                                    )
                                    .child(
                                        button("close-window-move", "Move to the other window")
                                            .bg(t.accent)
                                            .text_color(t.text.on_accent)
                                            .on_click(cx.listener(|w, _: &ClickEvent, window, cx| {
                                                w.close_window_as(true, window, cx)
                                            })),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(z(text_size::XS))
                                    .text_color(t.text.dim)
                                    .child("Enter to move · Space: don't ask again · Esc to cancel"),
                            ),
                    )
                    .into_any_element(),
            );
        }
        match &self.modal {
            Some(Modal::Picker(p)) => Some(
                div()
                    .absolute()
                    .size_full()
                    .occlude()
                    .flex()
                    .justify_center()
                    // Top-anchored: the card grows and shrinks with its rows while typing, its top stays put.
                    .items_start()
                    .pt(z(96.))
                    .on_mouse_down(MouseButton::Left, cx.listener(|w, _, window, cx| w.close_modal(window, cx)))
                    .child(self.picker_view(p, window, cx))
                    .into_any_element(),
            ),
            Some(Modal::ProjectRename { root, edit }) => Some(
                scrim()
                    .child(
                        card()
                            .child(
                                div().font_weight(FontWeight::SEMIBOLD).child(format!("Rename {}", short_path(root))),
                            )
                            .child(
                                div()
                                    .text_size(z(text_size::SM))
                                    .text_color(t.text.muted)
                                    .child("Shown in the sidebar and the picker. Empty: the folder name."),
                            )
                            .child(text_field(edit))
                            .child(
                                div()
                                    .text_size(z(text_size::XS))
                                    .text_color(t.text.dim)
                                    .child("Enter to save · Esc to cancel"),
                            ),
                    )
                    .into_any_element(),
            ),
            Some(Modal::GroupName { group, project, edit }) => {
                let (title, hint) = match (group, project) {
                    (Some(id), _) => {
                        (format!("Rename {}", self.group_label(&GroupKey::Own(*id)).0), "Shown in the sidebar.")
                    }
                    (None, Some(root)) => (
                        format!("New group for {}", self.project_name(root)),
                        "Holds this project's sessions only. Drag them here, or open new ones with its +.",
                    ),
                    (None, None) => (
                        "New group".to_string(),
                        "Holds sessions of any project. Drag them here, or open new ones with its +.",
                    ),
                };
                let enter = if group.is_some() { "Enter to save" } else { "Enter to create" };
                let line = |s| div().text_size(z(s));
                Some(
                    scrim()
                        .child(
                            card()
                                .child(div().font_weight(FontWeight::SEMIBOLD).child(title))
                                .child(line(text_size::SM).text_color(t.text.muted).child(hint))
                                .child(text_field(edit))
                                .child(
                                    line(text_size::XS)
                                        .text_color(t.text.dim)
                                        .child(format!("{enter} · Esc to cancel")),
                                ),
                        )
                        .into_any_element(),
                )
            }
            Some(Modal::Connect { edit }) => {
                Some(scrim().child(self.connect_view(card(), edit, cx)).into_any_element())
            }
            Some(Modal::PairCode(offer)) => {
                Some(scrim().child(self.pair_code_view(card(), offer, cx)).into_any_element())
            }
            Some(Modal::LetIn(l)) => Some(scrim().child(self.let_in_view(card(), l, cx)).into_any_element()),
            Some(Modal::HostRename { host, edit }) => Some(
                scrim()
                    .child(
                        card()
                            .child(div().font_weight(FontWeight::SEMIBOLD).child(format!("Rename {host}")))
                            .child(
                                div()
                                    .text_size(z(text_size::SM))
                                    .text_color(t.text.muted)
                                    .child("Shown instead of the address. Empty: the address."),
                            )
                            .child(text_field(edit))
                            .child(
                                div()
                                    .text_size(z(text_size::XS))
                                    .text_color(t.text.dim)
                                    .child("Enter to save · Esc to cancel"),
                            ),
                    )
                    .into_any_element(),
            ),
            Some(Modal::RemoteCommit { files, edit, .. }) => {
                Some(scrim().child(self.remote_commit_view(card(), files.as_deref(), edit, cx)).into_any_element())
            }
            // Drawn in the diff, under its line (`git_panel::Draft`).
            Some(Modal::Comment { .. }) => None,
            Some(Modal::ProjectDefaults(d)) => {
                let words = hook::split_words(&d.flags.text);
                let kept = hook::resume_args(&words);
                let dropped = dropped_words(&words, &kept);
                let auto = d.auto;
                let label = |text: &'static str| div().text_size(z(text_size::SM)).text_color(t.text.muted).child(text);
                Some(
                    scrim()
                        .child(
                            card()
                                .w(z(600.))
                                .child(div().font_weight(FontWeight::SEMIBOLD).child(format!("Defaults for {}", short_path(&d.root))))
                                .child(
                                    div()
                                        .id("defaults-auto")
                                        .flex()
                                        .items_center()
                                        .gap(z(space::SM))
                                        .p(z(2.))
                                        .cursor_pointer()
                                        .text_size(z(text_size::SM))
                                        .text_color(if d.focus == 0 { t.text.primary } else { t.text.muted })
                                        .child(ui::check_box(auto))
                                        .child("Start claude in new sessions")
                                        .on_click(cx.listener(|w, _: &ClickEvent, _, cx| {
                                            if let Some(Modal::ProjectDefaults(d)) = &mut w.modal {
                                                d.auto = !d.auto;
                                                d.focus = 0;
                                                cx.notify();
                                            }
                                        })),
                                )
                                .child(label("Claude flags (e.g. --model opus --effort high). Only flags safe to replay are kept; permission bypasses never."))
                                .child(defaults_field(setup::text_input(&d.flags, d.focus == 1, "--model opus"), 1, cx))
                                .when(!dropped.is_empty(), |e| {
                                    e.child(div().text_size(z(text_size::XS)).text_color(t.state.needs_you).child(format!("Will be dropped (not allowed, or missing its value): {}", dropped.join(" "))))
                                })
                                .child(label("Setup command for new worktrees (runs in the session before claude)"))
                                .child(defaults_field(setup::text_input(&d.setup, d.focus == 2, "e.g. pnpm install"), 2, cx))
                                .child(label("Where new worktrees go (empty: <repo>-worktrees next to the repo)"))
                                .child(defaults_field(setup::text_input(&d.wt_dir, d.focus == 3, "~/worktrees/project"), 3, cx))
                                .child(div().text_size(z(text_size::XS)).text_color(t.text.dim).child("Tab next field · Space toggles · Enter save · Esc cancel")),
                        )
                        .into_any_element(),
                )
            }
            Some(Modal::Setup(s)) => Some(scrim().child(self.setup_view(s, window, cx)).into_any_element()),
            Some(Modal::CloseWorktree(c)) => Some(scrim().child(self.close_wt_view(c, cx)).into_any_element()),
            Some(Modal::Worktrees(l)) => Some(scrim().child(self.worktrees_view(l, cx)).into_any_element()),
            // Top-anchored like the picker: the palettes sit in one place.
            Some(Modal::Branches(b)) => {
                Some(scrim().items_start().pt(z(96.)).child(self.branches_view(b, window, cx)).into_any_element())
            }
            Some(Modal::History(h)) => Some(scrim().child(self.history_view(h, window, cx)).into_any_element()),
            _ => None,
        }
    }
}

/// The typed words `resume_args` didn't keep (kept is a subsequence of words).
fn dropped_words(words: &[String], kept: &[String]) -> Vec<String> {
    let mut k = kept.iter().peekable();
    words
        .iter()
        .filter(|w| {
            if k.peek() == Some(w) {
                k.next();
                false
            } else {
                true
            }
        })
        .cloned()
        .collect()
}

pub(super) fn text_field(edit: &LineEdit) -> impl IntoElement {
    let t = theme::get();
    div()
        .flex()
        .items_center()
        .px(z(space::MD))
        .py(z(space::SM))
        .rounded(z(radius::MD))
        .bg(t.bg.input)
        .border_1()
        .border_color(t.accent)
        .text_size(z(text_size::MD))
        .child(ui::line_text(edit, true, ""))
}

/// A Project defaults input that takes keyboard focus on click (`n`: its `Defaults::focus`).
fn defaults_field(input: gpui::AnyElement, n: u8, cx: &mut Context<Workspace>) -> impl IntoElement {
    div().id(("defaults-field", n as usize)).child(input).on_click(cx.listener(move |w, _: &ClickEvent, _, cx| {
        if let Some(Modal::ProjectDefaults(d)) = &mut w.modal {
            d.focus = n;
            cx.notify();
        }
    }))
}

/// A row's second line, after its project's name when the group holds several.
fn of_project(project: Option<&str>, label: String) -> String {
    project.map_or(label.clone(), |p| format!("{p} · {label}"))
}

/// A window's used percent; a window past its reset time counts as empty until Claude reports it again.
fn limit_pct(l: hook::Limit, now: i64) -> f32 {
    if l.resets_at > now { l.used_pct } else { 0. }
}

/// "62% used" or "38% left".
fn pct_text(used: f32, left: bool) -> String {
    if left { format!("{:.0}% left", 100. - used) } else { format!("{:.0}% used", used) }
}

impl Workspace {
    /// The popover over the status bar's limits: each window with its reset, then every session Claude reported on
    /// (model, context, cost by Claude Code's own count). Click outside or Esc closes it; a session row opens it.
    pub(super) fn usage_view(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if !self.usage_open {
            return None;
        }
        let t = theme::get();
        let now = now_secs();
        let left = self.settings.limits_remaining;
        let board = self.agents.as_ref()?.board.lock().unwrap();
        let window = |label: &'static str, l: Option<hook::Limit>| {
            l.map(|l| {
                let pct = limit_pct(l, now);
                let reset = if l.resets_at > now {
                    format!("Resets in {}", fmt_remaining(l.resets_at - now))
                } else {
                    "Reset; the new numbers come with Claude's next reply".to_string()
                };
                div()
                    .flex()
                    .flex_col()
                    .gap(z(space::XS))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(z(space::SM))
                            .child(div().flex_1().text_color(t.text.primary).child(label))
                            .child(div().text_color(t.text.muted).child(pct_text(pct, left))),
                    )
                    .child(ui::meter(pct, left, 268.))
                    .child(div().text_size(z(text_size::XS)).text_color(t.text.dim).child(reset))
            })
        };
        let sessions: Vec<_> = (0..self.tabs.len())
            .filter_map(|i| {
                let a = board.get(self.tabs[i].id as u32);
                (a.model.is_some() || a.cost_usd.is_some()).then_some((i, a))
            })
            .collect();
        let rows = sessions.into_iter().map(|(i, a)| {
            let facts: Vec<String> = [
                a.model.clone(),
                a.context_pct.map(|p| format!("{p}% context")),
                a.cost_usd.map(|c| format!("≈ ${c:.2}")),
            ]
            .into_iter()
            .flatten()
            .collect();
            div()
                .id(("usage-session", i))
                .flex()
                .items_center()
                .gap(z(space::MD))
                .mx(z(-space::SM))
                .px(z(space::SM))
                .h(z(26.))
                .rounded(z(radius::SM))
                .cursor_pointer()
                .hover(|s| s.bg(t.bg.hover))
                .child(div().flex_1().min_w_0().truncate().text_color(t.text.primary).child(self.tab_title(i)))
                .child(div().flex_none().text_size(z(text_size::XS)).text_color(t.text.dim).child(facts.join(" · ")))
                .on_click(cx.listener(move |w, _: &ClickEvent, window, cx| {
                    w.usage_open = false;
                    w.activate(i, window, cx);
                }))
        });
        let rows: Vec<_> = rows.collect();
        let has_rows = !rows.is_empty();
        let heading = |text: &'static str| {
            div().text_size(z(text_size::XS)).font_weight(FontWeight::MEDIUM).text_color(t.text.dim).child(text)
        };
        let card = div()
            .id("usage-card")
            .occlude()
            .absolute()
            .left(z(space::SM))
            .bottom(z(height::STATUS_BAR + space::XS))
            .w(z(300.))
            .flex()
            .flex_col()
            .gap(z(space::LG))
            .p(z(space::LG))
            .rounded(z(radius::LG))
            .bg(t.bg.elevated)
            .border_1()
            .border_color(t.border.strong)
            .shadow_lg()
            .text_size(z(text_size::SM))
            .child(heading("Claude plan"))
            .children(window("5-hour window", board.five_hour))
            .children(window("Weekly window", board.seven_day))
            .when(has_rows, |d| {
                d.child(div().h(z(1.)).bg(t.border.subtle))
                    .child(heading("Sessions"))
                    .child(div().flex().flex_col().children(rows))
                    .child(
                        div()
                            .text_size(z(text_size::XS))
                            .text_color(t.text.faint)
                            .child("Costs are Claude Code's estimate at API prices; a plan doesn't bill per token."),
                    )
            });
        let close = |w: &mut Self, _: &gpui::MouseDownEvent, _: &mut Window, cx: &mut Context<Self>| {
            w.usage_open = false;
            cx.notify();
        };
        Some(
            div()
                .absolute()
                .size_full()
                .occlude()
                .on_mouse_down(MouseButton::Left, cx.listener(close))
                .on_mouse_down(MouseButton::Right, cx.listener(close))
                .child(card)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_paths() {
        let native = |s: &str| s.replace('/', std::path::MAIN_SEPARATOR_STR);
        assert_eq!(short_path(Path::new(&native("/a/b"))), native("/a/b"));
        let home = home();
        assert_eq!(short_path(&home.join(native("Code/x"))), native("~/Code/x"));
        assert_eq!(short_path(&home.join(native("Code/proj/crates/app/src"))), native("~/Code/…/app/src"));
        assert_eq!(fmt_for(5), "<1m");
        assert_eq!(fmt_for(125), "2m");
    }
}
