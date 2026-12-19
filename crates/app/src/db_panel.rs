//! The "Database" dock tab: a MySQL / MariaDB connection (prefilled from the project's `.env`, editable), its
//! databases and tables; a table opens over the terminal as a read-only, paged grid (`TableView`). Connects only on
//! a click. Queries run on the background executor, one at a time per connection.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use gpui::{
    ClickEvent, Context, FocusHandle, Focusable, KeyDownEvent, Pixels, SharedString, Task, UniformListScrollHandle,
    WeakEntity, Window, div, prelude::*,
};

use crate::db::{self, Target};
use crate::files_panel::{Grid, MAX_COLUMN_CHARS, table_grid};
use crate::line_edit::{Edit, LineEdit};
use crate::scrollbar;
use crate::theme::{self, height, radius, space, text_size, z};
use crate::ui::{self, icon, tip};
use crate::workspace::Workspace;

/// The panel's connection, shared with the tables it opened: Disconnect empties it, so they stop too.
pub type Shared = Arc<Mutex<Option<db::Client>>>;

/// Runs `f` on the connection (blocking: call it off the UI thread).
fn with<T>(c: &Shared, f: impl FnOnce(&mut db::Client) -> Result<T, String>) -> Result<T, String> {
    f(c.lock().map_err(|_| "Connection lost".to_string())?.as_mut().ok_or("Disconnected")?)
}

const FIELDS: [&str; 5] = ["Host", "Port", "User", "Password", "Database"];

enum Conn {
    Off,
    Connecting,
    On(Shared),
}

struct Schema {
    name: String,
    open: bool,
    /// None: not loaded yet (or loading).
    tables: Option<Result<Vec<db::Table>, String>>,
}

pub struct DbPanel {
    project: Option<PathBuf>,
    /// The project's `.env` named this target (the form shows where it came from).
    from_env: bool,
    /// Typed into since the last prefill: a project switch keeps the form.
    edited: bool,
    fields: [LineEdit; 5],
    field: usize,
    conn: Conn,
    error: Option<String>,
    schemas: Vec<Schema>,
    focus: FocusHandle,
    workspace: WeakEntity<Workspace>,
    _task: Option<Task<()>>,
    _prefill: Option<Task<()>>,
}

impl DbPanel {
    pub fn new(workspace: WeakEntity<Workspace>, cx: &mut Context<Self>) -> Self {
        Self {
            project: None,
            from_env: false,
            edited: false,
            fields: Default::default(),
            field: 0,
            conn: Conn::Off,
            error: None,
            schemas: Vec::new(),
            focus: cx.focus_handle(),
            workspace,
            _task: None,
            _prefill: None,
        }
    }

    /// The active session's project: while disconnected (and the form untouched), its `.env` prefills the form.
    pub fn set_project(&mut self, root: Option<PathBuf>, cx: &mut Context<Self>) {
        if root != self.project {
            self.project = root;
            self.prefill(cx);
        }
    }

    /// Reads the project's `.env` off the UI thread and fills the form from it (defaults without one).
    fn prefill(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.conn, Conn::Off) || self.edited {
            return;
        }
        let root = self.project.clone();
        self._prefill = Some(cx.spawn(async move |this, cx| {
            let r = root.clone();
            let t = cx.background_executor().spawn(async move { r.as_deref().and_then(db::from_project) }).await;
            let _ = this.update(cx, |p, cx| {
                if !matches!(p.conn, Conn::Off) || p.edited || p.project != root {
                    return;
                }
                p.from_env = t.is_some();
                let t = t.unwrap_or_else(|| Target {
                    host: "127.0.0.1".into(),
                    port: db::DEFAULT_PORT,
                    ..Default::default()
                });
                let port = t.port.to_string();
                for (f, v) in p.fields.iter_mut().zip([&t.host, &port, &t.user, &t.pass, &t.db]) {
                    *f = LineEdit::new(v.as_str());
                }
                p.error = None;
                cx.notify();
            });
        }));
    }

    fn target(&self) -> Result<Target, String> {
        let [host, port, user, pass, db] = &self.fields;
        let port = port.text.trim();
        Ok(Target {
            host: host.text.trim().to_string(),
            port: if port.is_empty() { db::DEFAULT_PORT } else { port.parse().map_err(|_| "Port: a number")? },
            user: user.text.clone(),
            pass: pass.text.clone(),
            db: db.text.trim().to_string(),
        })
    }

    fn connect(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.conn, Conn::Off) {
            return;
        }
        let t = match self.target() {
            Ok(t) if !t.host.is_empty() => t,
            Ok(_) => return self.fail("Host: required".into(), cx),
            Err(e) => return self.fail(e, cx),
        };
        (self.conn, self.error) = (Conn::Connecting, None);
        cx.notify();
        let wanted = t.db.clone();
        self._task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let mut c = db::connect(&t)?;
                    let dbs = c.databases()?;
                    Ok::<_, String>((c, dbs))
                })
                .await;
            let _ = this.update(cx, |p, cx| match result {
                Ok((c, dbs)) => {
                    p.conn = Conn::On(Arc::new(Mutex::new(Some(c))));
                    p.schemas = dbs.into_iter().map(|name| Schema { name, open: false, tables: None }).collect();
                    if let Some(i) = p.schemas.iter().position(|s| s.name == wanted) {
                        p.toggle(i, cx);
                    }
                    cx.notify();
                }
                Err(e) => {
                    p.conn = Conn::Off;
                    p.fail(e, cx);
                }
            });
        }));
    }

    fn fail(&mut self, e: String, cx: &mut Context<Self>) {
        self.error = Some(e);
        cx.notify();
    }

    fn disconnect(&mut self, cx: &mut Context<Self>) {
        if let Conn::On(c) = &self.conn
            && let Ok(mut c) = c.lock()
        {
            *c = None; // open tables say "Disconnected" from their next page on
        }
        (self.conn, self.schemas, self.error, self._task) = (Conn::Off, Vec::new(), None, None);
        // Another project may be active by now: its `.env`, unless the form was edited.
        self.prefill(cx);
        cx.notify();
    }

    /// Expands or collapses a database (its tables load on the first expand).
    fn toggle(&mut self, i: usize, cx: &mut Context<Self>) {
        let Conn::On(client) = &self.conn else { return };
        let Some(s) = self.schemas.get_mut(i) else { return };
        s.open = !s.open;
        cx.notify();
        if !s.open || s.tables.is_some() {
            return;
        }
        let (client, name) = (client.clone(), s.name.clone());
        cx.spawn(async move |this, cx| {
            let tables = cx.background_executor().spawn(async move { with(&client, |c| c.tables(&name)) }).await;
            let _ = this.update(cx, |p, cx| {
                if let Some(s) = p.schemas.get_mut(i) {
                    s.tables = Some(tables);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn open(&self, i: usize, table: String, window: &mut Window, cx: &mut Context<Self>) {
        let (Conn::On(client), Some(s)) = (&self.conn, self.schemas.get(i)) else { return };
        let (ws, client, db) = (self.workspace.clone(), client.clone(), s.name.clone());
        // Deferred: the workspace updates this panel while showing it.
        window.defer(cx, move |window, cx| {
            let _ = ws.update(cx, |w, cx| w.open_db_table(client, db, table, window, cx));
        });
    }

    fn key(&mut self, ev: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.conn, Conn::Off) {
            return;
        }
        let ks = &ev.keystroke;
        match ks.key.as_str() {
            "tab" => {
                let n = FIELDS.len();
                self.field = if ks.modifiers.shift { (self.field + n - 1) % n } else { (self.field + 1) % n };
                cx.notify();
            }
            _ => match self.fields[self.field].key(ks, cx) {
                Edit::Changed => {
                    self.edited = true;
                    cx.notify();
                }
                Edit::Moved => cx.notify(),
                Edit::Submit => self.connect(cx),
                Edit::Ignored | Edit::Cancel => return,
            },
        }
        cx.stop_propagation();
    }

    fn form(&self, focused: bool, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let t = theme::get();
        let connecting = matches!(self.conn, Conn::Connecting);
        let local = db::is_local(self.fields[0].text.trim());
        let source = match (&self.project, self.from_env) {
            (_, true) => Some((
                ".env",
                "Filled in from the project's .env. A Compose service name (like db) only resolves inside Docker: \
                 use 127.0.0.1 and the published port.",
            )),
            _ => None,
        };
        let field = |i: usize, cx: &mut Context<Self>| {
            let edit = &self.fields[i];
            // The password shows as dots (its caret sits at the end).
            let masked;
            let shown = if i == 3 {
                masked = LineEdit::new("•".repeat(edit.text.chars().count()));
                &masked
            } else {
                edit
            };
            div()
                .id(("db-field", i))
                .flex()
                .flex_col()
                .gap(z(space::XS))
                .on_click(cx.listener(move |p, _: &ClickEvent, window, cx| {
                    p.field = i;
                    window.focus(&p.focus, cx);
                    cx.notify();
                }))
                .child(div().text_size(z(text_size::XS)).text_color(t.text.muted).child(FIELDS[i]))
                .child(ui::text_input(shown, focused && self.field == i, ""))
        };
        // A tinted card: the remote-host warning, a connection error.
        let notice = |glyph: &'static str, color: gpui::Rgba, text: String| {
            div()
                .flex()
                .items_start()
                .gap(z(space::SM))
                .p(z(space::SM))
                .rounded(z(radius::MD))
                .bg(gpui::Rgba { a: 0.1, ..color })
                .border_1()
                .border_color(gpui::Rgba { a: 0.3, ..color })
                .text_size(z(text_size::XS))
                .text_color(t.text.primary)
                .child(div().flex_none().pt(z(1.)).child(ui::icon(glyph, 13., color)))
                .child(div().flex_1().min_w_0().child(text))
        };
        let title = div()
            .flex()
            .items_center()
            .gap(z(space::SM))
            .child(ui::icon(icon::DATABASE, 14., t.text.muted))
            .child(
                div()
                    .flex_1()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(t.text.primary)
                    .child("MySQL / MariaDB"),
            )
            .children(source.map(|(label, hint)| {
                div()
                    .id("db-source")
                    .px(z(space::SM))
                    .rounded_full()
                    .bg(t.bg.hover)
                    .text_size(z(text_size::XS))
                    .text_color(t.text.muted)
                    .child(label)
                    .tooltip(tip(hint))
            }));
        div()
            .flex()
            .flex_col()
            .gap(z(space::MD))
            .p(z(space::MD))
            .child(title)
            .child(
                div()
                    .flex()
                    .gap(z(space::SM))
                    .child(div().flex_1().child(field(0, cx)))
                    .child(div().w(z(80.)).child(field(1, cx))),
            )
            .child(field(2, cx))
            .child(field(3, cx))
            .child(field(4, cx))
            .when(!local, |d| {
                d.child(notice(
                    icon::WARNING,
                    t.state.needs_you,
                    "This server isn't on this computer. Without TLS (not supported yet) table data travels \
                     unencrypted."
                        .into(),
                ))
            })
            .children(self.error.clone().map(|e| notice(icon::WARNING, t.state.error, e)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(z(space::MD))
                    .child(
                        ui::button("db-connect", if connecting { "Connecting…" } else { "Connect" }, true, !connecting)
                            .when(!connecting, |b| b.on_click(cx.listener(|p, _: &ClickEvent, _, cx| p.connect(cx)))),
                    )
                    .child(
                        div()
                            .id("db-readonly")
                            .text_size(z(text_size::XS))
                            .text_color(t.text.dim)
                            .child("Read-only")
                            .tooltip(tip(
                                "The server refuses writes on this connection. The password stays in memory.",
                            )),
                    ),
            )
    }

    fn tree(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let t = theme::get();
        let row = |id: SharedString| {
            div()
                .id(id)
                .h(z(height::list_row()))
                .mx(z(space::XS))
                .px(z(space::SM))
                .flex()
                .items_center()
                .gap(z(space::SM))
                .rounded(z(radius::MD))
                .whitespace_nowrap()
                .overflow_hidden()
                .cursor_pointer()
                .hover(|s| s.bg(t.bg.hover))
        };
        let mut rows = Vec::new();
        for (i, s) in self.schemas.iter().enumerate() {
            rows.push(
                row(format!("db-{}", s.name).into())
                    .child(ui::icon(if s.open { icon::CHEVRON_DOWN } else { icon::CHEVRON_RIGHT }, 12., t.text.dim))
                    .child(ui::icon(icon::DATABASE, 14., t.text.muted))
                    .child(div().truncate().text_color(t.text.primary).child(s.name.clone()))
                    .on_click(cx.listener(move |p, _: &ClickEvent, _, cx| p.toggle(i, cx)))
                    .into_any_element(),
            );
            if !s.open {
                continue;
            }
            let indent = z(space::SM + 12. + space::SM);
            match &s.tables {
                None => rows.push(ui::note("Loading…").pl(indent).into_any_element()),
                Some(Err(e)) => rows.push(ui::note(e.clone()).pl(indent).text_color(t.state.error).into_any_element()),
                Some(Ok(tables)) if tables.is_empty() => rows.push(ui::note("No tables").pl(indent).into_any_element()),
                Some(Ok(tables)) => {
                    for tb in tables {
                        let name = tb.name.clone();
                        let count = tb.rows.map(|n| format!("~{n}")).unwrap_or_default();
                        rows.push(
                            row(format!("tb-{}-{}", s.name, tb.name).into())
                                .pl(indent)
                                .child(ui::icon(if tb.view { icon::SHOW } else { icon::TABLE }, 13., t.text.muted))
                                .child(div().flex_1().min_w_0().truncate().child(tb.name.clone()))
                                .child(
                                    div().flex_none().text_size(z(text_size::XS)).text_color(t.text.faint).child(count),
                                )
                                .when(tb.view, |d| d.tooltip(tip("View")))
                                .on_click(
                                    cx.listener(move |p, _: &ClickEvent, window, cx| {
                                        p.open(i, name.clone(), window, cx)
                                    }),
                                )
                                .into_any_element(),
                        );
                    }
                }
            }
        }
        div().id("db-tree").flex_1().min_h_0().overflow_y_scroll().py(z(space::XS)).children(rows)
    }
}

impl Focusable for DbPanel {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for DbPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme::get();
        let focused = self.focus.is_focused(window);
        let base = div()
            .flex()
            .flex_col()
            .size_full()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key))
            .text_size(z(text_size::SM));
        let Conn::On(_) = &self.conn else {
            return base.child(self.form(focused, cx)).into_any_element();
        };
        let Ok(target) = self.target() else { return base.into_any_element() };
        let header = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(z(space::SM))
            .px(z(space::MD))
            .py(z(space::SM))
            .border_b_1()
            .border_color(t.border.subtle)
            .child(div().size(z(7.)).rounded_full().bg(t.state.done))
            .when(!db::is_local(&target.host), |d| {
                d.child(
                    div()
                        .id("db-unencrypted")
                        .child(ui::icon(icon::WARNING, 13., t.state.needs_you))
                        .tooltip(tip("Unencrypted: no TLS yet, the table data crosses the network in the clear")),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(t.text.muted)
                    .child(format!("{}@{}:{}", target.user, target.host, target.port)),
            )
            .child(
                ui::button("db-disconnect", "Disconnect", false, true)
                    .on_click(cx.listener(|p, _: &ClickEvent, _, cx| p.disconnect(cx))),
            );
        base.child(header).child(self.tree(cx)).into_any_element()
    }
}

/// A table over the terminal: one page of rows at a time, Previous / Next.
pub struct TableView {
    client: Shared,
    workspace: WeakEntity<Workspace>,
    pub db: String,
    pub table: String,
    offset: usize,
    page: Option<Result<GridPage, String>>,
    loading: bool,
    x: Pixels,
    scroll: UniformListScrollHandle,
    drag: scrollbar::Drag,
    focus: FocusHandle,
    line_height: Pixels,
    cell_width: Pixels,
    font_size: Pixels,
    _task: Option<Task<()>>,
}

/// Grid rows (header first), column widths (characters, numeric), and whether another page follows.
type GridPage = (Arc<Vec<Vec<SharedString>>>, Arc<Vec<(usize, bool)>>, bool);

/// How the grid shows SQL NULL (drawn faint).
const NULL: &str = "NULL";

impl TableView {
    pub fn new(
        client: Shared,
        workspace: WeakEntity<Workspace>,
        db: String,
        table: String,
        m: &crate::terminal_element::Metrics,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut v = Self {
            client,
            workspace,
            db,
            table,
            offset: 0,
            page: None,
            loading: false,
            x: Pixels::ZERO,
            scroll: UniformListScrollHandle::new(),
            drag: Default::default(),
            focus: cx.focus_handle(),
            line_height: m.line_height,
            cell_width: m.cell_width,
            font_size: m.font_size - z(1.),
            _task: None,
        };
        v.load(0, cx);
        v
    }

    pub fn set_metrics(&mut self, m: &crate::terminal_element::Metrics, cx: &mut Context<Self>) {
        (self.line_height, self.cell_width, self.font_size) = (m.line_height, m.cell_width, m.font_size - z(1.));
        cx.notify();
    }

    /// Esc, Ctrl+W or the x: back to the terminal.
    fn close(&self, window: &mut Window, cx: &mut Context<Self>) {
        let ws = self.workspace.clone();
        window.defer(cx, move |window, cx| {
            let _ = ws.update(cx, |w, cx| w.close_overlay(window, cx));
        });
    }

    fn key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let m = ks.modifiers;
        let close = (ks.key == "escape" && !m.modified()) || (ks.key == "w" && m.control && !m.alt && !m.shift);
        if close {
            self.close(window, cx);
            cx.stop_propagation();
        }
    }

    fn load(&mut self, offset: usize, cx: &mut Context<Self>) {
        self.loading = true;
        cx.notify();
        let (client, db, table) = (self.client.clone(), self.db.clone(), self.table.clone());
        self._task = Some(cx.spawn(async move |this, cx| {
            let page =
                cx.background_executor().spawn(async move { with(&client, |c| c.page(&db, &table, offset)) }).await;
            let _ = this.update(cx, |v, cx| {
                v.loading = false;
                match page {
                    Ok(p) => {
                        v.offset = offset;
                        v.page = Some(Ok(grid_rows(p)));
                        v.scroll.scroll_to_item(0, gpui::ScrollStrategy::Top);
                    }
                    Err(e) => v.page = Some(Err(e)),
                }
                cx.notify();
            });
        }));
    }
}

/// A page as grid rows (header first) and column widths (characters, numeric).
fn grid_rows(p: db::Page) -> GridPage {
    let mut widths: Vec<(usize, bool)> =
        p.columns.iter().zip(&p.numeric).map(|(c, &n)| (c.chars().count().min(MAX_COLUMN_CHARS), n)).collect();
    let mut rows = vec![p.columns.into_iter().map(SharedString::from).collect::<Vec<_>>()];
    for r in p.rows {
        rows.push(
            r.into_iter()
                .enumerate()
                .map(|(i, c)| {
                    let c = c.unwrap_or_else(|| NULL.into());
                    if let Some(w) = widths.get_mut(i) {
                        w.0 = w.0.max(c.chars().count().min(MAX_COLUMN_CHARS));
                    }
                    SharedString::from(c)
                })
                .collect(),
        );
    }
    (Arc::new(rows), Arc::new(widths), p.more)
}

impl Focusable for TableView {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for TableView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme::get();
        let (shown, more) = match &self.page {
            Some(Ok((rows, _, more))) => (rows.len() - 1, *more),
            _ => (0, false),
        };
        let range = match shown {
            0 if self.offset == 0 => "No rows".to_string(),
            0 => format!("Past the last row ({})", self.offset),
            n => format!("Rows {}–{}", self.offset + 1, self.offset + n),
        };
        let (prev, next) = (self.offset > 0 && !self.loading, more && !self.loading);
        let offset = self.offset;
        let header = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(z(space::SM))
            .px(z(space::LG))
            .py(z(space::SM))
            .border_b_1()
            .border_color(t.border.subtle)
            .child(ui::icon(icon::TABLE, 14., t.text.muted))
            .child(div().text_color(t.text.dim).child(format!("{}.", self.db)))
            .child(div().text_color(t.text.primary).font_weight(gpui::FontWeight::SEMIBOLD).child(self.table.clone()))
            .child(div().flex_1())
            .child(div().text_size(z(text_size::XS)).text_color(t.text.muted).child(if self.loading {
                "Loading…".to_string()
            } else {
                range
            }))
            .child(ui::button("db-prev", "Previous", false, prev).when(prev, |b| {
                b.on_click(cx.listener(move |v, _: &ClickEvent, _, cx| v.load(offset.saturating_sub(db::PAGE), cx)))
            }))
            .child(
                ui::button("db-next", "Next", false, next).when(next, |b| {
                    b.on_click(cx.listener(move |v, _: &ClickEvent, _, cx| v.load(offset + db::PAGE, cx)))
                }),
            )
            .child(
                div()
                    .id("db-reload")
                    .p(z(space::XS))
                    .rounded(z(radius::SM))
                    .cursor_pointer()
                    .hover(|s| s.bg(t.bg.hover))
                    .tooltip(tip("Reload"))
                    .child(ui::icon(icon::REFRESH, 13., t.text.muted))
                    .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| v.load(offset, cx))),
            )
            .child(
                div()
                    .id("db-close")
                    .p(z(space::XS))
                    .rounded(z(radius::SM))
                    .cursor_pointer()
                    .hover(|s| s.bg(t.bg.hover))
                    .tooltip(tip("Close  Esc"))
                    .child(ui::icon(icon::CLOSE, 13., t.text.muted))
                    .on_click(cx.listener(|v, _: &ClickEvent, window, cx| v.close(window, cx))),
            );
        let body = match &self.page {
            None => ui::note("Loading…").into_any_element(),
            Some(Err(e)) => ui::note(e.clone()).text_color(t.state.error).into_any_element(),
            Some(Ok((rows, widths, more))) => table_grid(
                Grid {
                    rows: rows.clone(),
                    widths: widths.clone(),
                    footer: more.then_some("… more rows: Next"),
                    dim: Some(NULL),
                    line_height: self.line_height,
                    cell_width: self.cell_width,
                    font_size: self.font_size,
                    x: self.x,
                    scroll: self.scroll.clone(),
                    drag: self.drag.clone(),
                },
                cx,
                |v| &mut v.x,
            ),
        };
        div()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key))
            .size_full()
            .flex()
            .flex_col()
            .bg(t.bg.base)
            .text_size(z(text_size::SM))
            .child(header)
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_rows_mark_null_and_size_columns() {
        let p = db::Page {
            columns: vec!["id".into(), "name".into()],
            numeric: vec![true, false],
            rows: vec![vec![Some("1".into()), None], vec![Some("22".into()), Some("x".repeat(90))]],
            more: true,
        };
        let (rows, widths, more) = grid_rows(p);
        assert_eq!(rows[1][1].as_ref(), NULL);
        assert_eq!(*widths, vec![(2, true), (MAX_COLUMN_CHARS, false)]);
        assert!(more);
    }
}
