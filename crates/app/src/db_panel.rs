//! The "Database" dock tab: a MySQL / MariaDB, PostgreSQL or SQLite connection (prefilled from the project's `.env`, editable), its
//! databases and tables; a table opens over the terminal as a read-only, paged grid (`TableView`), a typed statement
//! that writes runs only once confirmed. Connects only on
//! a click. Queries run on the background executor, one at a time per connection.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use gpui::{
    ClickEvent, ClipboardItem, Context, FocusHandle, Focusable, KeyDownEvent, Pixels, SharedString, Task, TextLayout,
    UniformListScrollHandle, WeakEntity, Window, div, prelude::*,
};

use crate::db::{self, Kind, Place, Target};
use crate::files_panel::{Grid, MAX_COLUMN_CHARS, table_grid};
use crate::line_edit::{Edit, LineEdit};
use crate::scrollbar;
use crate::text_area::{Key, TextArea};
use crate::theme::{self, MONO_FONT, height, radius, space, text_size, z};
use crate::ui::{self, icon, tip};
use crate::workspace::Workspace;

/// The panel's connection, shared with the tables it opened: Disconnect empties `client`, so they stop too.
pub struct Link {
    client: Mutex<Option<Box<dyn db::Db>>>,
    /// Outside the lock, which a running statement holds.
    stop: Arc<dyn db::Halt>,
    /// The project it was opened for: its SQL draft and history.
    pub project: Option<Place>,
    /// The Docker container it goes through.
    container: Option<String>,
    /// The server, for the header and the confirmation of a write.
    label: String,
    pub kind: Kind,
}

pub type Shared = Arc<Link>;

/// Runs `f` on the connection (blocking: call it off the UI thread).
fn with<T>(c: &Shared, f: impl FnOnce(&mut dyn db::Db) -> Result<T, String>) -> Result<T, String> {
    let mut client = c.client.lock().map_err(|_| "Connection lost".to_string())?;
    let result = f(client.as_mut().ok_or("Disconnected")?.as_mut());
    if client.as_ref().is_some_and(|c| c.lost()) {
        *client = None;
    }
    result
}

/// A server's label; `here`: it's this machine's while a host's session is shown.
fn machine(label: &str, here: bool) -> String {
    if here { format!("{label} on this computer") } else { label.to_string() }
}

const FIELDS: [&str; 6] = ["Host", "Port", "User", "Password", "Database", "SSH tunnel"];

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

#[cfg(windows)]
const KEYRING_HINT: &str = "A connection you used in this project. Its password is in the Windows \
                            Credential Manager, never in Dirigent's files.";
#[cfg(not(windows))]
const KEYRING_HINT: &str =
    "A connection you used in this project. Its password is in your keyring, never in Dirigent's files.";

/// Where the form's connection comes from.
#[derive(Clone, PartialEq)]
enum Source {
    New,
    Env,
    /// Its password comes from the keyring.
    Saved(db::Saved),
}

pub struct DbPanel {
    pub project: Option<Place>,
    /// The last project that was known: a new session has none for a moment.
    form_of: Option<Place>,
    /// The project's machine by name, when it isn't this one: the connection is made there.
    host: Option<String>,
    source: Source,
    /// What `.env` says (None: no `.env` connection): a connection that differs gets saved.
    env: Option<Target>,
    /// The project's saved connections.
    saved: db::Connections,
    /// Typed into since the last prefill: a project switch keeps the form.
    edited: bool,
    /// Picked in the list (or just disconnected): the form stays until the project changes.
    picked: bool,
    kind: Kind,
    fields: [LineEdit; 6],
    /// `Target::schema`, of what filled the form. It has no field: the tree shows every schema.
    schema: String,
    tls: db::Tls,
    /// Picked by hand: a host edit no longer picks it.
    tls_set: bool,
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
            form_of: None,
            host: None,
            source: Source::New,
            env: None,
            saved: Default::default(),
            edited: false,
            picked: false,
            kind: Kind::MySql,
            fields: Default::default(),
            schema: String::new(),
            tls: db::Tls::Off,
            tls_set: false,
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

    /// The active session's project and its saved connections: while disconnected (and the form untouched), the last
    /// one or its `.env` prefills the form.
    pub fn set_project(
        &mut self,
        root: Option<Place>,
        host: Option<String>,
        saved: db::Connections,
        cx: &mut Context<Self>,
    ) {
        if host != self.host {
            self.host = host;
            cx.notify();
        }
        if root != self.project {
            (self.project, self.saved) = (root, saved);
            (self.env, self.picked) = (None, false);
            // Typed for the other project, where `db` is another database.
            if let Some(at) = &self.project
                && self.project != self.form_of
            {
                // On another machine every address is another server.
                let moved = self.form_of.as_ref().map_or("", |f| &f.on) != at.on;
                self.form_of = self.project.clone();
                let relative = self.kind == Kind::Sqlite && !Path::new(self.fields[4].text.trim()).is_absolute();
                if moved || relative || crate::db_docker::is_name(self.fields[0].text.trim()) {
                    self.edited = false;
                }
                if self.edited && matches!(self.conn, Conn::Off) {
                    self.source = Source::New; // no longer that project's
                }
            }
            if !self.edited && matches!(self.conn, Conn::Off) {
                self.fill(Source::New, cx); // until `prefill` has read this project's
            }
            self.prefill(None, cx);
        }
    }

    /// Reads the project's `.env` off the UI thread; then, unless the form is in use, shows `source` in it (None: the
    /// connection used last, else `.env`'s).
    fn prefill(&mut self, source: Option<Source>, cx: &mut Context<Self>) {
        let root = self.project.clone();
        self._prefill = Some(cx.spawn(async move |this, cx| {
            let at = root.clone();
            let host = at.as_ref().filter(|a| !a.on.is_empty()).map(|a| a.on.clone());
            let line = host.map(|on| this.update(cx, |p, cx| p.workspace.update(cx, |w, _| w.host_db(&on))));
            let read = move || match (at?, line) {
                (at, None) => db::from_project(&at.dir),
                (at, Some(line)) => {
                    let t = line.ok()?.ok()?.ok()?.env(&at.dir)?;
                    Some(Target { on: at.on, ..t })
                }
            };
            let t = cx.background_executor().spawn(async move { read() }).await;
            let _ = this.update(cx, |p, cx| {
                if p.project != root {
                    return;
                }
                p.env = t;
                cx.notify();
                if !matches!(p.conn, Conn::Off) || p.edited || p.picked {
                    return;
                }
                let source = source.unwrap_or_else(|| match (&p.saved.last, &p.env) {
                    (Some(s), _) => Source::Saved(s.clone()),
                    (None, Some(_)) => Source::Env,
                    // `.env` was used last and is gone.
                    (None, None) => p.saved.others.first().cloned().map_or(Source::New, Source::Saved),
                });
                p.fill(source, cx);
            });
        }));
    }

    /// The connection to host `on` ended, and the database connection made there with it.
    pub fn host_ended(&mut self, on: &str, cx: &mut Context<Self>) {
        if matches!(&self.conn, Conn::On(link) if link.project.as_ref().is_some_and(|at| at.on == on)) {
            self.disconnect(cx);
        }
    }

    /// Host `on` was forgotten, its projects' saved connections with it.
    pub fn host_forgotten(&mut self, on: &str, cx: &mut Context<Self>) {
        if self.project.as_ref().is_some_and(|at| at.on == on) {
            self.saved = Default::default();
            if matches!(self.source, Source::Saved(_)) {
                self.source = Source::New;
            }
            cx.notify();
        }
    }

    /// A click in the list.
    fn choose(&mut self, source: Source, cx: &mut Context<Self>) {
        if source == Source::Env {
            // Read again: it may have been corrected since.
            (self.edited, self.picked) = (false, false);
            self.prefill(Some(source), cx);
        } else {
            self.fill(source, cx);
            self.picked = true;
        }
    }

    /// Shows `source` in the form.
    fn fill(&mut self, source: Source, cx: &mut Context<Self>) {
        // A new one is of the kind shown so far.
        let kind = self.kind;
        let new = || Target { kind, host: "127.0.0.1".into(), port: kind.default_port(), ..Default::default() };
        let t = match &source {
            Source::Saved(s) => Target {
                kind: s.kind,
                host: s.host.clone(),
                port: s.port,
                user: s.user.clone(),
                pass: String::new(),
                db: s.db.clone(),
                schema: s.schema.clone(),
                tls: s.tls,
                ssh: s.ssh.clone(),
                on: s.on.clone(),
            },
            Source::Env => self.env.clone().unwrap_or_else(new),
            Source::New => new(),
        };
        let port = t.port.to_string();
        for (f, v) in self.fields.iter_mut().zip([&t.host, &port, &t.user, &t.pass, &t.db, &t.ssh]) {
            *f = LineEdit::new(v.as_str());
        }
        (self.kind, self.schema) = (t.kind, t.schema);
        if self.kind == Kind::Sqlite {
            self.field = 4;
        }
        (self.tls, self.tls_set, self.error) = (t.tls, matches!(source, Source::Saved(_)), None);
        (self.source, self.edited) = (source, false);
        cx.notify();
    }

    fn target(&self) -> Result<Target, String> {
        let [host, port, user, pass, db, ssh] = &self.fields;
        let on = self.project.as_ref().map(|p| p.on.clone()).unwrap_or_default();
        if self.kind == Kind::Sqlite {
            return Ok(Target { kind: self.kind, db: db.text.trim().to_string(), on, ..Default::default() });
        }
        let port = port.text.trim();
        Ok(Target {
            kind: self.kind,
            host: host.text.trim().to_string(),
            port: if port.is_empty() {
                self.kind.default_port()
            } else {
                port.parse().map_err(|_| "Port: a number")?
            },
            user: user.text.clone(),
            pass: pass.text.clone(),
            db: db.text.trim().to_string(),
            schema: self.schema.clone(),
            tls: self.tls,
            ssh: ssh.text.trim().to_string(),
            on,
        })
    }

    /// The form's MySQL / PostgreSQL / SQLite.
    fn set_kind(&mut self, kind: Kind, cx: &mut Context<Self>) {
        if self.kind == kind {
            return;
        }
        if [String::new(), self.kind.default_port().to_string()].contains(&self.fields[1].text) {
            self.fields[1] = LineEdit::new(kind.default_port().to_string());
        }
        if self.fields[0].text.is_empty() {
            self.fields[0] = LineEdit::new("127.0.0.1");
        }
        if kind == Kind::Sqlite || self.kind == Kind::Sqlite {
            self.fields[4] = LineEdit::new(""); // a file is no database's name
        }
        self.field = if kind == Kind::Sqlite { 4 } else { 0 };
        (self.kind, self.source, self.edited, self.error) = (kind, Source::New, true, None);
        self.schema.clear();
        cx.notify();
    }

    /// SQLite's file, from the system's dialog.
    fn browse(&mut self, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Select".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(mut paths))) = picked.await else { return };
            let Some(path) = paths.pop() else { return };
            let _ = this.update(cx, |p, cx| {
                if p.kind == Kind::Sqlite && matches!(p.conn, Conn::Off) {
                    let short = p.project.as_ref().and_then(|at| path.strip_prefix(&at.dir).ok()).unwrap_or(&path);
                    p.fields[4] = LineEdit::new(short.to_string_lossy());
                    p.edited = true;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn set_tls(&mut self, tls: db::Tls, cx: &mut Context<Self>) {
        (self.tls, self.tls_set, self.edited) = (tls, true, true);
        cx.notify();
    }

    fn connect(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.conn, Conn::Off) {
            return;
        }
        let t = match self.target() {
            Ok(t) if t.kind == Kind::Sqlite && t.db.is_empty() => return self.fail("File: required".into(), cx),
            Ok(t) if t.kind == Kind::Sqlite || !t.host.is_empty() => t,
            Ok(_) => return self.fail("Host: required".into(), cx),
            Err(e) => return self.fail(e, cx),
        };
        let line = match t.on.as_str() {
            "" => None,
            on => match self.workspace.update(cx, |w, _| w.host_db(on)) {
                Ok(Ok(_)) if self.project.as_ref().is_none_or(|at| at.dir.as_os_str().is_empty()) => {
                    return self.fail("Open a session there first: its project's folder isn't known yet".into(), cx);
                }
                Ok(Ok(line)) => Some(line),
                Ok(Err(e)) => return self.fail(e, cx),
                Err(_) => return,
            },
        };
        (self.conn, self.error) = (Conn::Connecting, None);
        cx.notify();
        // The saved connection's password, unless one was typed over it.
        let key = (matches!(self.source, Source::Saved(_)) && t.pass.is_empty() && t.kind != Kind::Sqlite)
            .then(|| db::Saved::of(&t).key());
        // A WSL project tunnels with the distro's ssh (its keys and config).
        let root = self.project.clone();
        let dir = root.as_ref().map(|at| at.dir.clone());
        // `.env` names a file that may not have been there when it was read (a first migration): looked for again.
        let find = self.source == Source::Env && !self.edited && t.kind == Kind::Sqlite;
        // Another project may be active once it's connected.
        let (mut env, read) = (self.env.clone(), key.clone());
        self._task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let mut t = t;
                    if let (true, Some(dir)) = (find, &dir) {
                        let now = match &line {
                            None => db::from_project(dir),
                            Some(line) => line.env(dir),
                        };
                        if let Some(now) = now.filter(|n| n.kind == Kind::Sqlite) {
                            t.db = now.db;
                        }
                    }
                    if let Some(key) = key {
                        t.pass = crate::keyring::read(&key).await?.unwrap_or_default();
                    }
                    let mut c = match &line {
                        None => db::open(&t, dir.as_deref())?,
                        Some(line) => line.open(&t, dir.as_deref().ok_or("No project")?)?,
                    };
                    let dbs = c.databases()?;
                    // PostgreSQL's tree lists the schemas of the one database it's connected to.
                    let wanted = if t.kind == Kind::MySql { t.db.clone() } else { c.database() };
                    Ok::<_, String>((c, dbs, wanted, t))
                })
                .await;
            let _ = this.update(cx, |p, cx| match result {
                Ok((c, dbs, wanted, t)) => {
                    if find {
                        env = Some(t.clone());
                        if p.project == root && !p.edited {
                            p.env = env.clone();
                            p.fields[4] = LineEdit::new(t.db.as_str());
                        }
                    }
                    p.remember(root.as_ref(), env.as_ref(), read.as_deref(), &t, c.container(), cx);
                    let (stop, container) = (c.halt(), c.container().map(String::from));
                    let label = match &container {
                        Some(name) if t.on.is_empty() => format!("{} in Docker ({name})", t.user),
                        Some(name) => format!("{} in Docker ({name}) on {}", t.user, t.on),
                        None => db::Saved::of(&t).key(),
                    };
                    // PostgreSQL's tree and editor name only the schema.
                    let label = match t.kind {
                        Kind::Postgres if !t.db.is_empty() => format!("{label} {}", t.db),
                        _ => label,
                    };
                    let client = Mutex::new(Some(c));
                    p.conn = Conn::On(Arc::new(Link { client, stop, project: root, container, label, kind: t.kind }));
                    p.schemas = dbs.into_iter().map(|name| Schema { name, open: false, tables: None }).collect();
                    if let Some(i) = p.schemas.iter().position(|s| s.name == wanted) {
                        p.toggle(i, cx);
                    }
                    cx.notify();
                }
                Err(e) => {
                    p.conn = Conn::Off;
                    if p.project == root {
                        return p.fail(e, cx);
                    }
                    // The form is another project's by now.
                    if !p.edited {
                        p.fill(Source::New, cx);
                    } else if p.project.is_some() {
                        p.source = Source::New;
                    }
                    p.prefill(None, cx);
                    cx.notify();
                    let _ = p.workspace.update(cx, |w, cx| w.flash(format!("Database: {e}"), cx));
                }
            });
        }));
    }

    /// After a connect: a connection the project's `env` doesn't describe is saved for the project in `root`, a
    /// password that wasn't `read` from the keyring under its key goes there.
    /// `container`: saved as the host, since each project may call its own one `db`.
    fn remember(
        &mut self,
        root: Option<&Place>,
        env: Option<&Target>,
        read: Option<&str>,
        t: &Target,
        container: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let Some(root) = root else { return };
        let new = (env != Some(t)).then(|| {
            let saved = db::Saved::of(t);
            db::Saved { host: container.map_or(saved.host, String::from), ..saved }
        });
        let used = new.clone();
        if let Ok(dbs) = self.workspace.update(cx, |w, cx| w.change_dbs(root, |d| d.used(used), cx))
            && self.project.as_ref() == Some(root)
        {
            self.saved = dbs;
        }
        if let Some(new) = new.as_ref().filter(|n| db::unsaved_password(read, &n.key(), &t.pass)) {
            let (key, pass) = (new.key(), t.pass.clone());
            self.keyring("The password wasn't saved", async move { crate::keyring::write(&key, &pass).await }, cx);
        }
        self.source = new.map_or(Source::Env, Source::Saved);
    }

    /// Drops a saved connection, and its password unless another one signs in with it.
    fn forget(&mut self, gone: &db::Saved, cx: &mut Context<Self>) {
        let Some(root) = self.project.clone() else { return };
        let key = gone.key();
        let Ok((dbs, used)) = self.workspace.update(cx, |w, cx| {
            let dbs = w.change_dbs(&root, |d| d.forget(gone), cx);
            (dbs, w.db_key_used(&key))
        }) else {
            return;
        };
        self.saved = dbs;
        if !used && gone.kind != Kind::Sqlite {
            self.keyring("The password wasn't deleted", async move { crate::keyring::delete(&key).await }, cx);
        }
        if self.source == Source::Saved(gone.clone()) {
            (self.edited, self.picked) = (false, false);
            self.prefill(None, cx);
        }
        cx.notify();
    }

    /// Runs `job` off the UI thread; its error shows in the status bar after `what`.
    fn keyring(
        &self,
        what: &'static str,
        job: impl Future<Output = Result<(), String>> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let ws = self.workspace.clone();
        cx.spawn(async move |_, cx| {
            if let Err(e) = cx.background_executor().spawn(job).await {
                let _ = ws.update(cx, |w, cx| w.flash(format!("{what}: {e}"), cx));
            }
        })
        .detach();
    }

    fn fail(&mut self, e: String, cx: &mut Context<Self>) {
        self.error = Some(e);
        cx.notify();
    }

    fn disconnect(&mut self, cx: &mut Context<Self>) {
        if let Conn::On(link) = &self.conn {
            // A form typed here stays (a typed password may not have reached the keyring), but only for this project.
            self.picked = self.edited && link.project == self.project;
            self.edited = false;
            let link = link.clone();
            // Off the UI thread: a running statement holds the lock until it's cancelled.
            cx.background_executor()
                .spawn(async move {
                    link.stop.close();
                    if let Ok(mut c) = link.client.lock() {
                        *c = None; // open tables say "Disconnected" from their next page on
                    }
                })
                .detach();
        }
        (self.conn, self.schemas, self.error, self._task) = (Conn::Off, Vec::new(), None, None);
        // Another project may be active by now.
        if !self.picked {
            self.fill(Source::New, cx);
        }
        self.prefill(None, cx);
        cx.notify();
    }

    /// Lists the databases again, and the tables of the expanded ones (they stay expanded).
    fn refresh(&mut self, cx: &mut Context<Self>) {
        let Conn::On(client) = &self.conn else { return };
        let client = client.clone();
        let open: Vec<String> = self.schemas.iter().filter(|s| s.open).map(|s| s.name.clone()).collect();
        self._task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    with(&client, |c| {
                        let dbs = c.databases()?;
                        let tables: Vec<_> =
                            open.into_iter().filter(|d| dbs.contains(d)).map(|d| (c.tables(&d), d)).collect();
                        Ok::<_, String>((dbs, tables))
                    })
                })
                .await;
            let _ = this.update(cx, |p, cx| {
                match result {
                    Ok((dbs, mut tables)) => {
                        p.error = None;
                        p.schemas = dbs
                            .into_iter()
                            .map(|name| {
                                let loaded = tables.iter().position(|(_, d)| *d == name).map(|i| tables.remove(i).0);
                                Schema { open: loaded.is_some(), tables: loaded, name }
                            })
                            .collect();
                    }
                    Err(e) => p.error = Some(e),
                }
                cx.notify();
            });
        }));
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
            let n = name.clone();
            let tables = cx.background_executor().spawn(async move { with(&client, |c| c.tables(&n)) }).await;
            let _ = this.update(cx, |p, cx| {
                // By name: a refresh meanwhile may have moved it.
                if let Some(s) = p.schemas.iter_mut().find(|s| s.name == name) {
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
            let _ = ws.update(cx, |w, cx| w.open_db_view(client, db, Some(table), window, cx));
        });
    }

    /// The header's Query: the editor, as it was left, in the expanded database (else the project's).
    fn new_query(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Conn::On(client) = &self.conn else { return };
        let db = self.schemas.iter().find(|s| s.open).map(|s| s.name.clone()).unwrap_or_else(|| match client.kind {
            Kind::MySql => self.fields[4].text.trim().to_string(),
            _ => String::new(),
        });
        let (ws, client) = (self.workspace.clone(), client.clone());
        window.defer(cx, move |window, cx| {
            let _ = ws.update(cx, |w, cx| w.open_db_view(client, db, None, window, cx));
        });
    }

    fn key(&mut self, ev: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.conn, Conn::Off) {
            return;
        }
        let ks = &ev.keystroke;
        match ks.key.as_str() {
            "tab" if self.kind == Kind::Sqlite => {} // one field
            "tab" => {
                let n = FIELDS.len();
                self.field = if ks.modifiers.shift { (self.field + n - 1) % n } else { (self.field + 1) % n };
                cx.notify();
            }
            _ => match self.fields[self.field].key(ks, cx) {
                Edit::Changed => {
                    self.edited = true;
                    if (self.field == 0 || self.field == 5) && !self.tls_set {
                        self.tls = match self.fields[5].text.trim() {
                            "" => db::default_tls(self.fields[0].text.trim()),
                            _ => db::Tls::Off, // SSH encrypts it
                        };
                    }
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
        // Through SSH the data is encrypted on the way too.
        let sqlite = self.kind == Kind::Sqlite;
        let local = sqlite || db::is_local(self.fields[0].text.trim()) || !self.fields[5].text.trim().is_empty();
        let from_saved = matches!(self.source, Source::Saved(_));
        let source = match self.source {
            Source::Saved(_) => Some(("Saved", KEYRING_HINT)),
            Source::Env => Some((
                ".env",
                if self.kind == Kind::Sqlite {
                    "Filled in from the project's .env."
                } else {
                    "Filled in from the project's .env. A Compose service name (like db) connects through Docker, its \
                     port needn't be published."
                },
            )),
            Source::New => None,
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
                .child(
                    div()
                        .text_size(z(text_size::XS))
                        .text_color(t.text.muted)
                        .child(if i == 4 && self.kind == Kind::Sqlite { "File" } else { FIELDS[i] }),
                )
                .child(ui::text_input(
                    shown,
                    focused && self.field == i,
                    if i == 3 && from_saved { "Saved" } else { "" },
                ))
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
            .child(div().flex_1().font_weight(gpui::FontWeight::SEMIBOLD).text_color(t.text.primary).child("Database"))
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
        // Where the addresses and paths below are meant.
        let machine = self.host.as_ref().map(|name| {
            div()
                .flex()
                .items_start()
                .gap(z(space::SM))
                .text_size(z(text_size::XS))
                .text_color(t.text.muted)
                .child(div().flex_none().pt(z(1.)).child(ui::icon(icon::SERVER, 13., t.accent)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(format!("Connects from {name}: 127.0.0.1, Docker and files are the ones there.")),
                )
        });
        div()
            .id("db-form")
            .size_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(z(space::MD))
            .p(z(space::MD))
            .child(title)
            .children(machine)
            .children(self.connections(!connecting, cx))
            .child(self.kinds(!connecting, cx))
            .when(sqlite, |d| {
                d.child(
                    div()
                        .flex()
                        .items_end()
                        .gap(z(space::SM))
                        .child(div().flex_1().min_w_0().child(field(4, cx)))
                        // The dialog shows this machine's files.
                        .children(self.host.is_none().then(|| {
                            ui::button("db-browse", "Browse…", false, !connecting)
                                .when(!connecting, |b| b.on_click(cx.listener(|p, _: &ClickEvent, _, cx| p.browse(cx))))
                        })),
                )
                .child(
                    div()
                        .text_size(z(text_size::XS))
                        .text_color(t.text.dim)
                        .child("A path in the project, like database/database.sqlite, or an absolute one."),
                )
            })
            .when(!sqlite, |d| {
                d.child(
                    div()
                        .flex()
                        .gap(z(space::SM))
                        .child(div().flex_1().child(field(0, cx)))
                        .child(div().w(z(80.)).child(field(1, cx))),
                )
                .child(field(2, cx))
                .child(field(3, cx))
                .child(field(4, cx))
                .child(div().flex().flex_col().gap(z(space::XS)).child(field(5, cx)).child(
                    div().text_size(z(text_size::XS)).text_color(t.text.dim).child(
                        "Optional: user@server or a ~/.ssh/config host. Host and Port above are then as that server \
                         sees them. Key or ssh-agent sign-in only.",
                    ),
                ))
                .child(self.tls_row(cx))
            })
            .when(!local && self.tls == db::Tls::Off, |d| {
                d.child(notice(
                    icon::WARNING,
                    t.state.needs_you,
                    format!(
                        "This server isn't on {} and TLS is off: the table data travels unencrypted.",
                        self.host.as_deref().unwrap_or("this computer")
                    ),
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
                            .tooltip(tip("The server refuses statements that write data, until you confirm one.")),
                    ),
            )
    }

    /// The project's connections (`.env`'s, the saved ones, a new one): a click fills the form. None: only a new one.
    fn connections(&self, enabled: bool, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let t = theme::get();
        let saved = self.saved.iter().map(|s| {
            // A file's name says it all.
            let note = if s.kind == Kind::Sqlite { String::new() } else { s.db.clone() };
            (Source::Saved(s.clone()), s.key(), note)
        });
        let env = self.env.as_ref().map(|e| (Source::Env, db::Saved::of(e).key(), ".env".to_string()));
        let mut rows: Vec<_> = env.into_iter().chain(saved).collect();
        if rows.is_empty() {
            return None;
        }
        rows.push((Source::New, "New connection".into(), String::new()));
        let rows = rows.into_iter().enumerate().map(|(i, (source, name, note))| {
            let on = source == self.source;
            let gone = match &source {
                Source::Saved(s) => Some(s.clone()),
                _ => None,
            };
            let glyph = if source == Source::New { icon::PLUS } else { icon::DATABASE };
            div()
                .id(("db-conn", i))
                .h(z(height::list_row()))
                .flex()
                .items_center()
                .gap(z(space::SM))
                .px(z(space::SM))
                .rounded(z(radius::MD))
                .when(on, |d| d.bg(t.bg.selected))
                .when(enabled && !on, |d| d.hover(|s| s.bg(t.bg.hover)))
                .when(enabled, |d| d.cursor_pointer())
                .when(!enabled, |d| d.cursor_not_allowed())
                .child(ui::icon(glyph, 13., t.text.muted))
                .child(div().flex_1().min_w_0().truncate().text_color(t.text.primary).child(name.clone()))
                .child(
                    div()
                        .flex_none()
                        .max_w(z(110.))
                        .truncate()
                        .text_size(z(text_size::XS))
                        .text_color(t.text.dim)
                        .child(note.clone()),
                )
                .when(source != Source::New, |d| d.tooltip(tip(format!("{name}  {note}"))))
                .when(enabled, |d| {
                    d.on_click(cx.listener(move |p, _: &ClickEvent, _, cx| p.choose(source.clone(), cx)))
                })
                .children(gone.filter(|_| enabled).map(|gone| {
                    div()
                        .id(("db-forget", i))
                        .p(z(space::XS))
                        .rounded(z(radius::SM))
                        .cursor_pointer()
                        .hover(|s| s.bg(t.border.strong))
                        .tooltip(tip("Forget this connection, and its password unless another one signs in with it"))
                        .child(ui::icon(icon::CLOSE, 12., t.text.dim))
                        .on_click(cx.listener(move |p, _: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            p.forget(&gone, cx);
                        }))
                }))
        });
        Some(div().flex().flex_col().children(rows))
    }

    fn kinds(&self, enabled: bool, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let t = theme::get();
        let kinds = [
            (Kind::MySql, "MySQL", "MySQL or MariaDB"),
            (Kind::Postgres, "PostgreSQL", "PostgreSQL"),
            (Kind::Sqlite, "SQLite", "A SQLite file"),
        ];
        div().flex().p(z(2.)).rounded(z(radius::MD)).bg(t.bg.hover).children(kinds.into_iter().enumerate().map(
            |(i, (kind, label, hint))| {
                let on = kind == self.kind;
                div()
                    .id(("db-kind", i))
                    .flex_1()
                    .flex()
                    .justify_center()
                    .py(z(space::XS))
                    .rounded(z(radius::SM))
                    .text_size(z(text_size::XS))
                    .text_color(if on { t.text.primary } else { t.text.muted })
                    .when(on, |d| d.bg(t.bg.selected))
                    .when(enabled, |d| d.cursor_pointer())
                    .when(!enabled, |d| d.cursor_not_allowed())
                    .tooltip(tip(hint))
                    .child(label)
                    .when(enabled, |d| d.on_click(cx.listener(move |p, _: &ClickEvent, _, cx| p.set_kind(kind, cx))))
            },
        ))
    }

    /// Encrypt (TLS) and, with it, Verify certificate: two checkboxes.
    fn tls_row(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let t = theme::get();
        let on = self.tls != db::Tls::Off;
        let check = |id: &'static str, label: &'static str, checked: bool, enabled: bool, hint: &'static str| {
            div()
                .id(id)
                .flex()
                .items_center()
                .gap(z(space::SM))
                .text_size(z(text_size::XS))
                .text_color(if enabled { t.text.primary } else { t.text.faint })
                .when(enabled, |d| d.cursor_pointer())
                .when(!enabled, |d| d.cursor_not_allowed())
                .tooltip(tip(hint))
                .child(ui::check_box(checked))
                .child(label)
        };
        div()
            .flex()
            .items_center()
            .gap(z(space::LG))
            .child(
                check("db-tls", "Encrypt (TLS)", on, true, "Off for local and Docker servers; on for anything else")
                    .on_click(cx.listener(move |p, _: &ClickEvent, _, cx| {
                        p.set_tls(if on { db::Tls::Off } else { db::Tls::Verified }, cx)
                    })),
            )
            .child(
                check(
                    "db-verify",
                    "Verify certificate",
                    self.tls == db::Tls::Verified,
                    on,
                    "Off for a self-signed certificate or a private CA: still encrypted, but the server isn't checked",
                )
                .when(on, |d| {
                    let verified = self.tls == db::Tls::Verified;
                    d.on_click(cx.listener(move |p, _: &ClickEvent, _, cx| {
                        p.set_tls(if verified { db::Tls::Unverified } else { db::Tls::Verified }, cx)
                    }))
                }),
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
        if let Some(e) = &self.error {
            rows.push(ui::note(e.clone()).text_color(t.state.error).into_any_element());
        }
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
        let Conn::On(link) = &self.conn else {
            return base.child(self.form(focused, cx)).into_any_element();
        };
        let Ok(target) = self.target() else { return base.into_any_element() };
        let container = link.container.clone();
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
            .when(
                target.kind != Kind::Sqlite
                    && !db::is_local(&target.host)
                    && container.is_none()
                    && target.ssh.is_empty()
                    && target.tls == db::Tls::Off,
                |d| {
                    d.child(
                        div()
                            .id("db-unencrypted")
                            .child(ui::icon(icon::WARNING, 13., t.state.needs_you))
                            .tooltip(tip("Unencrypted: TLS is off, the table data crosses the network in the clear")),
                    )
                },
            )
            .child({
                let here = self.host.is_some() && link.project.as_ref().is_some_and(|p| p.on.is_empty());
                let label = machine(&link.label, here);
                div()
                    .id("db-target")
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(t.text.muted)
                    .tooltip(tip(match &container {
                        Some(_) if target.tls != db::Tls::Unverified => {
                            format!("{label}: TLS isn't used, Docker carries the data")
                        }
                        _ => label.clone(),
                    }))
                    .child(label)
            })
            .child(
                icon_button("db-refresh", icon::REFRESH, "Refresh the list of tables")
                    .on_click(cx.listener(|p, _: &ClickEvent, _, cx| p.refresh(cx))),
            )
            .child(
                ui::button("db-new-query", "Query", false, true)
                    .tooltip(tip("A SQL editor over the terminal; it asks before a statement that writes"))
                    .on_click(cx.listener(|p, _: &ClickEvent, window, cx| p.new_query(window, cx))),
            )
            .child(
                ui::button("db-disconnect", "Disconnect", false, true)
                    .on_click(cx.listener(|p, _: &ClickEvent, _, cx| p.disconnect(cx))),
            );
        base.child(header).child(self.tree(cx)).into_any_element()
    }
}

/// Over the terminal: a table (one page at a time, Previous / Next), or a query editor and its result.
pub struct TableView {
    client: Shared,
    /// The server, as the confirmation of a write names it.
    label: String,
    workspace: WeakEntity<Workspace>,
    pub db: String,
    /// The table being paged; None: a query.
    pub table: Option<String>,
    /// What a table shows: its rows, columns or indexes.
    mode: Mode,
    /// Query mode: the statement being edited.
    query: Option<TextArea>,
    /// The statement text these syntax colors belong to (`recolor`).
    colored: String,
    colors: Vec<crate::editor::Spans>,
    /// This frame's editor line layouts (clicks, cursor).
    layouts: Rc<RefCell<Vec<TextLayout>>>,
    /// The statement behind `raw` (what Send to Claude sends with it).
    ran: String,
    raw: Option<Result<db::Page, String>>,
    /// The table's sort and filter, done by the server.
    view: db::View,
    /// What `raw` shows of the table: a cancelled load goes back to it.
    shown: (Mode, db::View),
    /// The filter field; it applies on Enter.
    filter: LineEdit,
    /// Keys go to the filter field.
    filtering: bool,
    /// Any other result (a query's, columns, indexes): the column its loaded rows are sorted by, descending or not.
    sort: Option<(usize, bool)>,
    /// `raw`'s rows in the order shown.
    order: Vec<usize>,
    /// The picked cell: shown row, column.
    selected: Option<(usize, usize)>,
    offset: usize,
    page: Option<Result<GridPage, String>>,
    loading: bool,
    /// The load running (or the last one).
    job: db::Job,
    cancelling: bool,
    /// A statement that writes, waiting for the user's yes, and the database it runs in.
    confirm: Option<(String, String)>,
    /// A write that ran and waits for Commit or Roll back, and the seconds left for it.
    pending: Option<(db::Job, u32)>,
    /// Its Commit or Roll back is on the way.
    settling: bool,
    _countdown: Option<Task<()>>,
    /// The history list, over the result (None: closed).
    history: Option<Vec<String>>,
    x: Pixels,
    scroll: UniformListScrollHandle,
    drag: scrollbar::Drag,
    focus: FocusHandle,
    line_height: Pixels,
    cell_width: Pixels,
    font_size: Pixels,
    _task: Option<Task<()>>,
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Rows,
    Columns,
    Indexes,
}

/// Grid rows (header first), column widths (characters, numeric), and whether another page follows.
type GridPage = (Arc<Vec<Vec<SharedString>>>, Arc<Vec<(usize, bool)>>, bool);

/// How the grid shows SQL NULL (drawn faint).
const NULL: &str = "NULL";

/// How long a write waits for Commit before it's rolled back.
const PENDING_SECONDS: u32 = 60;

impl TableView {
    /// `table`: page through it; None: a query editor in `db` with `draft`. `here`: the connection is this machine's,
    /// the session behind it a host's.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        client: Shared,
        here: bool,
        workspace: WeakEntity<Workspace>,
        db: String,
        table: Option<String>,
        draft: &str,
        m: &crate::terminal_element::Metrics,
        cx: &mut Context<Self>,
    ) -> Self {
        // Closed (or replaced) while it loads: nobody waits for that statement any more, the next one would.
        cx.on_release(|v, cx| {
            v.stop_job(cx);
            v.drop_pending(cx);
        })
        .detach();
        let mut v = Self {
            label: machine(&client.label, here),
            client,
            workspace,
            db,
            query: table.is_none().then(|| area(draft)),
            table,
            mode: Mode::Rows,
            colored: String::new(),
            colors: Vec::new(),
            layouts: Default::default(),
            ran: String::new(),
            raw: None,
            view: Default::default(),
            shown: (Mode::Rows, Default::default()),
            filter: LineEdit::default(),
            filtering: false,
            sort: None,
            order: Vec::new(),
            selected: None,
            offset: 0,
            page: None,
            loading: false,
            job: Default::default(),
            cancelling: false,
            confirm: None,
            pending: None,
            settling: false,
            _countdown: None,
            history: None,
            x: Pixels::ZERO,
            scroll: UniformListScrollHandle::new(),
            drag: Default::default(),
            focus: cx.focus_handle(),
            line_height: m.line_height,
            cell_width: m.cell_width,
            font_size: m.font_size - z(1.),
            _task: None,
        };
        if v.table.is_some() {
            v.load(0, cx);
        }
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

    /// The table's Query button: an editor with a SELECT of it, run at once.
    fn open_query(&mut self, cx: &mut Context<Self>) {
        let Some(table) = self.table.take() else { return };
        self.mode = Mode::Rows;
        self.filtering = false;
        let sql = format!("SELECT * FROM {} LIMIT 100", db::quote(self.client.kind, &table));
        self.query = Some(area(&sql));
        // Typing here replaces the draft.
        self.change_sql(|s| s.push(&s.draft.clone()), cx);
        self.fetch(sql, cx, |c, db, sql| c.query(db, sql), 0);
    }

    /// Changes the project's draft or history. Deferred: the workspace may be showing this view right now.
    fn change_sql(&self, f: impl FnOnce(&mut db::Sql) + 'static, cx: &mut Context<Self>) {
        let (ws, link) = (self.workspace.clone(), self.client.clone());
        cx.defer(move |cx| {
            let Some(dir) = &link.project else { return };
            let _ = ws.update(cx, |w, cx| w.change_sql(dir, f, cx));
        });
    }

    /// The editor's text is what the next Query opens with.
    fn keep_draft(&self, cx: &mut Context<Self>) {
        let Some(text) = self.query.as_ref().map(|q| q.text.clone()) else { return };
        self.change_sql(move |s| s.set_draft(&text), cx);
    }

    /// Opens or closes the history list.
    fn toggle_history(&mut self, cx: &mut Context<Self>) {
        self.history = match self.history {
            Some(_) => None,
            None => {
                let dir = self.client.project.as_ref();
                Some(dir.and_then(|d| Some(self.workspace.upgrade()?.read(cx).sql(d).history)).unwrap_or_default())
            }
        };
        cx.notify();
    }

    /// A history row: its statement replaces the editor's text, which goes into the history.
    fn recall(&mut self, sql: &str, window: &mut Window, cx: &mut Context<Self>) {
        (self.history, self.confirm) = (None, None);
        window.focus(&self.focus, cx);
        if let Some(q) = &mut self.query {
            let old = q.text.clone();
            q.set_text(sql);
            self.change_sql(move |s| s.push(&old), cx);
            self.keep_draft(cx);
        }
        cx.notify();
    }

    /// Cancels the load, without waiting for it.
    fn stop_job(&self, cx: &gpui::App) {
        if self.loading {
            let (link, job) = (self.client.clone(), self.job.clone());
            cx.background_executor()
                .spawn(async move {
                    let _ = link.stop.cancel(&job);
                    // It may have finished right before, and nobody is left to decide.
                    let _ = with(&link, |c| c.finish(&job, false));
                })
                .detach();
        }
    }

    /// The Cancel button, Esc: stops the statement on the server (`fetch` then shows that it did).
    fn cancel(&mut self, cx: &mut Context<Self>) {
        if !self.loading || self.cancelling || self.settling {
            return;
        }
        self.cancelling = true;
        cx.notify();
        let (link, job, ws) = (self.client.clone(), self.job.clone(), self.workspace.clone());
        cx.spawn(async move |this, cx| {
            let j = job.clone();
            let r = cx.background_executor().spawn(async move { link.stop.cancel(&j) }).await;
            let _ = this.update(cx, |v, cx| {
                if let Err(e) = r
                    && v.loading
                    && Arc::ptr_eq(&v.job, &job)
                {
                    v.cancelling = false;
                    cx.notify();
                    let _ = ws.update(cx, |w, cx| w.flash(format!("Not cancelled: {e}"), cx));
                }
            });
        })
        .detach();
    }

    /// Runs the statement at the cursor.
    fn run(&mut self, cx: &mut Context<Self>) {
        let Some(area) = &self.query else { return };
        let Some(range) = db::statement_at(self.client.kind, &area.text, area.cursor()) else { return };
        let sql = area.text[range].to_string();
        if self.settling {
            return;
        }
        if self.pending.is_some() {
            let ws = self.workspace.clone();
            return cx.defer(move |cx| {
                let _ = ws.update(cx, |w, cx| w.flash("Commit or roll back the change first".into(), cx));
            });
        }
        self.history = None;
        let ran = sql.clone();
        self.change_sql(move |s| s.push(&ran), cx);
        self.fetch(sql, cx, |c, db, sql| c.query(db, sql), 0);
    }

    /// The confirmation's button: runs exactly the statement it shows.
    fn write(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((sql, db)) = self.confirm.take() else { return };
        window.focus(&self.focus, cx);
        self.raw = None; // it says that nothing was run
        self.arrange();
        self.fetch(sql, cx, move |c, _, sql| c.write(&db, sql), 0);
    }

    /// Commit or Roll back for the write that ran; nothing chosen in time rolls back.
    fn settle(&mut self, commit: bool, cx: &mut Context<Self>) {
        let Some((job, _)) = self.pending.take() else { return };
        (self.loading, self.cancelling, self.settling, self.job) = (true, false, true, Default::default());
        cx.notify();
        let (link, ws) = (self.client.clone(), self.workspace.clone());
        // Detached: it has to run, and its result be told, also when the view closes right now.
        cx.spawn(async move |this, cx| {
            let done = cx.background_executor().spawn(async move { with(&link, |c| c.finish(&job, commit)) }).await;
            let text = match &done {
                Ok(()) if commit => "Committed".to_string(),
                Ok(()) => db::ROLLED_BACK.to_string(),
                Err(e) if e == "Disconnected" => format!("{e}. The server rolls back what it can"),
                Err(e) => e.clone(),
            };
            let shown = this.update(cx, |v, cx| {
                (v.loading, v.settling) = (false, false);
                match (&done, &mut v.raw) {
                    (Ok(()), Some(Ok(p))) if commit => db::committed(p),
                    _ => v.raw = Some(Err(text.clone())),
                }
                v.arrange();
                cx.notify();
            });
            if shown.is_err() || (commit && done.is_ok()) {
                let _ = ws.update(cx, |w, cx| w.flash(text, cx));
            }
        })
        .detach();
    }

    /// The view closes: a write nobody committed is rolled back.
    fn drop_pending(&mut self, cx: &mut gpui::App) {
        let Some((job, _)) = self.pending.take() else { return };
        let link = self.client.clone();
        let ws = self.workspace.clone();
        let done = cx.background_executor().spawn(async move { with(&link, |c| c.finish(&job, false)) });
        cx.spawn(async move |cx| {
            let text = match done.await {
                Err(e) if e != "Disconnected" => format!("Database: {e}"),
                _ => "The uncommitted change was rolled back".into(),
            };
            let _ = ws.update(cx, |w, cx| w.flash(text, cx));
        })
        .detach();
    }

    /// Its rows stay locked for everyone else until then.
    fn count_down(&mut self, cx: &mut Context<Self>) {
        self._countdown = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(std::time::Duration::from_secs(1)).await;
                let more = this.update(cx, |v, cx| {
                    let Some((_, left)) = &mut v.pending else { return false };
                    *left = left.saturating_sub(1);
                    // Disconnected meanwhile: it's rolled back already, `settle` says so.
                    let gone = v.client.client.try_lock().is_ok_and(|c| c.is_none());
                    if gone || *left == 0 {
                        v.settle(false, cx);
                    }
                    cx.notify();
                    v.pending.is_some()
                });
                if !more.unwrap_or(false) {
                    return;
                }
            }
        }));
    }

    /// Colors the editor's text if it changed since the last frame.
    /// ponytail: on the UI thread, so only up to `MAX_COLORED` bytes; the file editor's background recolor if
    /// longer scripts matter.
    fn recolor(&mut self) {
        const MAX_COLORED: usize = 16 << 10;
        let Some(area) = self.query.as_ref().filter(|a| a.text != self.colored) else { return };
        self.colored = area.text.clone();
        self.colors = (area.text.len() <= MAX_COLORED && !crate::diff_syntax::syntax_off())
            .then(|| syntax::highlight(syntax::Lang::Sql, &area.text, &Default::default()).ok())
            .flatten()
            .map(|h| h.lines.into_iter().map(|l| l.into_iter().map(|(r, c)| (r, u8::from(c))).collect()).collect())
            .unwrap_or_default();
    }

    /// Rows from `offset`, or the table's columns / indexes (the row page kept for going back).
    fn load(&mut self, offset: usize, cx: &mut Context<Self>) {
        let Some(table) = &self.table else { return };
        let table = table.clone();
        match self.mode {
            Mode::Rows => {
                let view = self.view.clone();
                let sql = db::page_sql(self.client.kind, &self.db, &table, &[], &view, &[], offset);
                self.fetch(sql, cx, move |c, db, sql| c.page(db, &table, &view, offset, sql), offset)
            }
            Mode::Columns | Mode::Indexes => {
                let sql = match self.mode {
                    Mode::Columns => db::columns_sql(self.client.kind, &self.db, &table),
                    _ => db::indexes_sql(self.client.kind, &self.db, &table),
                };
                self.fetch(sql, cx, |c, _, sql| c.query("", sql), self.offset)
            }
        }
    }

    fn set_mode(&mut self, mode: Mode, cx: &mut Context<Self>) {
        if self.mode != mode {
            self.mode = mode;
            self.filtering = false;
            self.load(self.offset, cx);
        }
    }

    /// The table's rows are shown: sorted and filtered by the server.
    fn paged(&self) -> bool {
        self.table.is_some() && self.mode == Mode::Rows
    }

    /// `raw` as the grid shows it.
    fn arrange(&mut self) {
        self.selected = None;
        self.page = self.raw.as_ref().map(|r| match r {
            Ok(p) => {
                self.order = match self.sort {
                    Some((col, desc)) => db::sorted(p, col, desc),
                    None => (0..p.rows.len()).collect(),
                };
                Ok(grid_rows(p, &self.order))
            }
            Err(e) => Err(e.clone()),
        });
    }

    /// A press in the grid: a cell is picked, a header sorts (ascending, descending, back to the first order).
    fn pick(&mut self, row: Option<usize>, col: usize, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        self.filtering = false;
        cx.notify();
        let Some(Ok(p)) = &self.raw else { return };
        if let Some(row) = row {
            self.selected = Some((row, col));
            // Ctrl+C is now for the cell, not for text selected in the editor.
            if let Some(q) = &mut self.query {
                q.click(q.cursor(), false);
            }
            return;
        }
        if self.loading {
            return;
        }
        let next = |on: Option<bool>| match on {
            None => Some(false),
            Some(false) => Some(true),
            Some(true) => None,
        };
        if self.paged() {
            let Some(name) = p.columns.get(col).cloned() else { return };
            let on = self.view.sort.as_ref().filter(|s| s.0 == name).map(|s| s.1);
            self.view.sort = next(on).map(|desc| (name, desc));
            self.load(0, cx);
        } else {
            let on = self.sort.filter(|s| s.0 == col).map(|s| s.1);
            self.sort = next(on).map(|desc| (col, desc));
            self.arrange();
        }
    }

    /// Enter in the filter field (or its x): the table's rows with that text, from the first page.
    fn apply_filter(&mut self, cx: &mut Context<Self>) {
        let text = self.filter.text.trim().to_string();
        if text != self.view.filter {
            self.view.filter = text;
            self.load(0, cx);
        }
        cx.notify();
    }

    fn clear_filter(&mut self, cx: &mut Context<Self>) {
        self.filter = LineEdit::default();
        self.filtering = false;
        self.apply_filter(cx);
    }

    /// The picked cell: its column's name and its value (None: NULL).
    fn picked(&self) -> Option<(&str, Option<&str>)> {
        let (row, col) = self.selected?;
        let Some(Ok(p)) = &self.raw else { return None };
        Some((p.columns.get(col)?, p.rows.get(*self.order.get(row)?)?.get(col)?.as_deref()))
    }

    fn copy_cell(&self, cx: &mut Context<Self>) {
        let Some((_, value)) = self.picked() else { return };
        cx.write_to_clipboard(ClipboardItem::new_string(value.unwrap_or(NULL).to_string()));
        let ws = self.workspace.clone();
        cx.defer(move |cx| {
            let _ = ws.update(cx, |w, cx| w.flash("Cell copied".into(), cx));
        });
    }

    /// Runs `f` off the UI thread and shows what it returns (`f` may replace the statement `sql` it ran).
    fn fetch(
        &mut self,
        sql: String,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut dyn db::Db, &str, &mut String) -> Result<db::Page, String> + Send + 'static,
        offset: usize,
    ) {
        self.stop_job(cx); // replaced by this one
        self.confirm = None;
        (self.loading, self.cancelling, self.job) = (true, false, Default::default());
        cx.notify();
        let (client, db, job) = (self.client.clone(), self.db.clone(), self.job.clone());
        self._task = Some(cx.spawn(async move |this, cx| {
            let (page, sql, waits, writes_in) = cx
                .background_executor()
                .spawn(async move {
                    let mut sql = sql;
                    let (mut waits, mut writes_in) = (false, String::new());
                    let page = with(&client, |c| {
                        c.set_job(job.clone());
                        let page = f(c, &db, &mut sql);
                        waits = c.waits(&job);
                        if page.as_ref().is_err_and(|e| e == db::WRITES) {
                            writes_in = if db.is_empty() { c.database() } else { db.clone() };
                        }
                        page
                    });
                    (page, sql, waits.then_some(job), writes_in)
                })
                .await;
            let _ = this.update(cx, |v, cx| {
                (v.loading, v.cancelling) = (false, false);
                cx.notify();
                if let Some(job) = waits {
                    v.pending = Some((job, PENDING_SECONDS));
                    v.count_down(cx);
                }
                if v.table.is_some() {
                    // A cancelled load leaves the table as it was.
                    if page.as_ref().is_err_and(|e| e == db::CANCELLED) && matches!(v.raw, Some(Ok(_))) {
                        (v.mode, v.view) = v.shown.clone();
                        let ws = v.workspace.clone();
                        let _ = ws.update(cx, |w, cx| w.flash(db::CANCELLED.into(), cx));
                        return;
                    }
                    // A sort that failed (too slow) has no header left to turn it off.
                    if page.is_err() {
                        v.view.sort = None;
                    }
                    v.shown = (v.mode, v.view.clone());
                }
                if v.query.is_some() && page.as_ref().is_err_and(|e| e == db::WRITES) {
                    v.confirm = Some((sql.clone(), writes_in));
                }
                v.ran = sql;
                v.sort = None;
                if page.is_ok() {
                    v.offset = offset;
                    v.scroll.scroll_to_item(0, gpui::ScrollStrategy::Top);
                }
                v.raw = Some(page);
                v.arrange();
            });
        }));
    }

    /// The statement and its result (or error) into the session's Claude prompt.
    fn send(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(raw) = &self.raw else { return };
        let text = db::prompt(self.client.kind, &self.db, &self.ran, raw);
        let ws = self.workspace.clone();
        window.defer(cx, move |window, cx| {
            let _ = ws.update(cx, |w, cx| w.send_to_claude(text, false, window, cx));
        });
    }

    fn key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let (ctrl, shift) = (crate::keys::ctrl(ks), ks.modifiers.shift);
        if self.filtering {
            match self.filter.key(ks, cx) {
                Edit::Changed | Edit::Moved => cx.notify(),
                Edit::Submit => self.apply_filter(cx),
                Edit::Cancel => self.clear_filter(cx),
                Edit::Ignored => {}
            }
            // Ctrl+W still closes.
            if !(ks.key == "w" && ctrl && !shift) {
                return cx.stop_propagation();
            }
        }
        let escape = ks.key == "escape" && !ks.modifiers.modified();
        if escape && self.history.is_some() {
            self.history = None;
            cx.notify();
        } else if escape && self.loading {
            self.cancel(cx);
        } else if escape && self.pending.is_some() {
            self.settle(false, cx);
        } else if escape && self.confirm.is_some() {
            self.confirm = None;
            cx.notify();
        } else if escape && self.selected.is_some() {
            self.selected = None;
            cx.notify();
        } else if ks.key == "c"
            && ctrl
            && !shift
            && self.selected.is_some()
            && self.query.as_ref().is_none_or(|q| q.selection().is_empty())
        {
            self.copy_cell(cx);
        } else if ks.key == "f" && ctrl && !shift && self.paged() {
            self.filtering = true;
            cx.notify();
        } else if escape || (ks.key == "w" && ctrl && !shift) {
            self.close(window, cx);
        } else if ks.key == "enter" && ctrl {
            self.run(cx);
        } else if let Some(area) = &mut self.query {
            let result = if ctrl && ks.key == "v" {
                match cx.read_from_clipboard().and_then(|c| c.text()) {
                    Some(text) => {
                        area.insert(&text, false);
                        Key::Changed
                    }
                    None => Key::Ignored,
                }
            } else {
                area.key(&ks.key, crate::keys::text(ks).as_deref(), ctrl, shift)
            };
            match result {
                Key::Ignored => return,
                Key::Copy(text) => cx.write_to_clipboard(ClipboardItem::new_string(text)),
                Key::Changed => {
                    self.confirm = None; // it was for the text before
                    self.keep_draft(cx)
                }
                Key::Moved => {}
            }
            cx.notify();
        } else {
            return;
        }
        cx.stop_propagation();
    }
}

/// An editor holding `text`, the cursor at its end.
fn area(text: &str) -> TextArea {
    let mut a = TextArea::default();
    a.set_text(text);
    a
}

/// A page as grid rows (header first, then the rows of `order`) and column widths (characters, numeric).
fn grid_rows(p: &db::Page, order: &[usize]) -> GridPage {
    // Two more for the header's sort arrow.
    let mut widths: Vec<(usize, bool)> =
        p.columns.iter().zip(&p.numeric).map(|(c, &n)| ((c.chars().count() + 2).min(MAX_COLUMN_CHARS), n)).collect();
    let mut rows = vec![p.columns.iter().map(SharedString::from).collect::<Vec<_>>()];
    for r in order.iter().filter_map(|&i| p.rows.get(i)) {
        rows.push(
            r.iter()
                .enumerate()
                .map(|(i, c)| {
                    let c = c.as_ref().map_or_else(|| NULL.into(), |c| db::one_line(c, MAX_COLUMN_CHARS));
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

impl TableView {
    /// Commit or Roll back, over the result of the write that waits.
    fn decision(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let (_, left) = self.pending.as_ref()?;
        let t = theme::get();
        let color = t.state.needs_you;
        let rows = match &self.raw {
            Some(Ok(p)) if p.columns == [db::CHANGED] => p.rows.first().and_then(|r| r.first()?.clone()),
            _ => None,
        };
        let title = match rows.as_deref() {
            Some("1") => "1 row changed, not committed yet".to_string(),
            Some(n) => format!("{n} rows changed, not committed yet"),
            None => "The statement ran, not committed yet".to_string(),
        };
        let hint = format!(
            "Rolled back by itself in {left} s, or when this closes. Until then {}.",
            match self.client.kind {
                Kind::Sqlite => "no other program can write to the file",
                _ => "the rows stay locked",
            }
        );
        Some(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(z(space::SM))
                .px(z(space::LG))
                .py(z(space::MD))
                .bg(gpui::Rgba { a: 0.08, ..color })
                .border_b_1()
                .border_color(gpui::Rgba { a: 0.35, ..color })
                .child(ui::icon(icon::WARNING, 14., color))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(div().text_color(t.text.primary).font_weight(gpui::FontWeight::SEMIBOLD).child(title))
                        .child(div().text_size(z(text_size::XS)).text_color(t.text.muted).child(hint)),
                )
                .child(ui::button("db-commit", "Commit", true, true).on_click(cx.listener(
                    |v, ev: &ClickEvent, window, cx| {
                        // Not a double click's second half: the first one was on Run.
                        if ev.click_count() == 1 {
                            window.focus(&v.focus, cx);
                            v.settle(true, cx);
                        }
                    },
                )))
                .child(ui::button("db-rollback", "Roll back", false, true).tooltip(tip("Esc")).on_click(cx.listener(
                    |v, _: &ClickEvent, window, cx| {
                        window.focus(&v.focus, cx);
                        v.settle(false, cx);
                    },
                ))),
        )
    }

    /// Asks before the statement in `confirm` runs. Only a click says yes: Ctrl+Enter pressed twice must not.
    fn confirmation(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let (sql, db) = self.confirm.as_ref()?;
        let t = theme::get();
        let color = t.state.needs_you;
        let word = sql.split(|c: char| !c.is_ascii_alphabetic()).next().unwrap_or("").to_ascii_lowercase();
        let action = match word.as_str() {
            "update" => "Run UPDATE",
            "delete" => "Run DELETE",
            "insert" => "Run INSERT",
            "replace" => "Run REPLACE",
            "truncate" => "Run TRUNCATE",
            "drop" => "Run DROP",
            "alter" => "Run ALTER",
            "create" => "Run CREATE",
            _ => "Run it",
        };
        let place = match db.as_str() {
            _ if self.client.kind == Kind::Sqlite => self.label.clone(),
            "" => self.label.clone(),
            db => format!("{db} on {}", self.label),
        };
        let card = div()
            .flex()
            .flex_col()
            .gap(z(space::MD))
            .p(z(space::LG))
            .rounded(z(radius::MD))
            .bg(gpui::Rgba { a: 0.08, ..color })
            .border_1()
            .border_color(gpui::Rgba { a: 0.35, ..color })
            .child(
                div().flex().items_center().gap(z(space::SM)).child(ui::icon(icon::WARNING, 14., color)).child(
                    div()
                        .min_w_0()
                        .text_color(t.text.primary)
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(format!("This changes {place}")),
                ),
            )
            .child(
                div()
                    .id("db-confirm-sql")
                    .max_h(z(220.))
                    .overflow_y_scroll()
                    .p(z(space::SM))
                    .rounded(z(radius::SM))
                    .bg(t.bg.base)
                    .font_family(MONO_FONT)
                    .text_size(self.font_size)
                    .line_height(self.line_height)
                    .text_color(t.text.primary)
                    .child(sql.clone()),
            )
            .children(
                db::write_warning(self.client.kind, sql)
                    .map(|w| div().text_color(color).font_weight(gpui::FontWeight::SEMIBOLD).child(w)),
            )
            .child(
                div().text_size(z(text_size::XS)).text_color(t.text.muted).child(db::undo_hint(self.client.kind, sql)),
            )
            .child(
                div()
                    .flex()
                    .gap(z(space::SM))
                    .child(
                        ui::button("db-confirm-run", action, true, true)
                            .on_click(cx.listener(|v, _: &ClickEvent, window, cx| v.write(window, cx))),
                    )
                    .child(ui::button("db-confirm-no", "Don't run", false, true).tooltip(tip("Esc")).on_click(
                        cx.listener(|v, _: &ClickEvent, window, cx| {
                            v.confirm = None;
                            window.focus(&v.focus, cx);
                            cx.notify();
                        }),
                    )),
            );
        Some(div().id("db-confirm").flex_1().min_h_0().overflow_y_scroll().p(z(space::LG)).child(card))
    }
}

impl Focusable for TableView {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

/// A small square icon button with a tooltip.
fn icon_button(id: &'static str, glyph: &'static str, hint: &'static str) -> gpui::Stateful<gpui::Div> {
    let t = theme::get();
    div()
        .id(id)
        .p(z(space::XS))
        .rounded(z(radius::SM))
        .cursor_pointer()
        .hover(|s| s.bg(t.bg.hover))
        .tooltip(tip(hint))
        .child(ui::icon(glyph, 13., t.text.muted))
}

impl Render for TableView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.recolor();
        let t = theme::get();
        let (shown, more) = match &self.page {
            Some(Ok((rows, _, more))) => (rows.len() - 1, *more),
            _ => (0, false),
        };
        let querying = self.query.is_some();
        let status = match (self.loading, &self.page) {
            (true, _) if self.cancelling => "Cancelling…".to_string(),
            (true, _) => "Running…".to_string(),
            (false, None) => crate::keys::sub("Ctrl+Enter runs").to_string(),
            (false, _) if self.pending.is_some() => "Not committed yet".to_string(),
            (false, _) if matches!(&self.raw, Some(Ok(p)) if db::is_committed(p)) => "Committed".to_string(),
            (false, _) if self.confirm.is_some() => "Not run yet".to_string(),
            (false, Some(Err(e))) if e == db::CANCELLED => e.clone(),
            (false, Some(Err(e))) if e == db::WRITES => "Not run".to_string(),
            (false, Some(Err(e))) if e == db::ROLLED_BACK => "Rolled back".to_string(),
            (false, Some(Err(_))) => "Failed".to_string(),
            (false, Some(Ok(_))) if self.mode == Mode::Columns => match shown {
                1 => "1 column".to_string(),
                n => format!("{n} columns"),
            },
            (false, Some(Ok(_))) if self.mode == Mode::Indexes => match shown {
                0 => "No indexes".to_string(),
                1 => "1 index".to_string(),
                n => format!("{n} indexes"),
            },
            (false, Some(Ok(_))) if querying => match (shown, more) {
                (0, _) => "No rows".to_string(),
                (1, _) => "1 row".to_string(),
                (n, false) => format!("{n} rows"),
                (n, true) => format!("First {n} rows"),
            },
            (false, Some(Ok(_))) => match shown {
                0 if self.offset == 0 && !self.view.filter.is_empty() => "No rows match".to_string(),
                0 if self.offset == 0 => "No rows".to_string(),
                n if !self.view.filter.is_empty() => {
                    format!("Matching rows {}–{}", self.offset + 1, self.offset + n)
                }
                0 => format!("Past the last row ({})", self.offset),
                n => format!("Rows {}–{}", self.offset + 1, self.offset + n),
            },
        };
        let rows_mode = !querying && self.mode == Mode::Rows;
        let (prev, next) = (self.offset > 0 && !self.loading, more && !self.loading);
        let offset = self.offset;
        // Sending closes the view, which would roll back.
        let can_send = self.raw.is_some() && !self.loading && self.pending.is_none();
        let title = match &self.table {
            Some(table) => div()
                .flex()
                .items_center()
                .gap(z(space::SM))
                .child(ui::icon(icon::TABLE, 14., t.text.muted))
                .child(div().text_color(t.text.dim).child(format!("{}.", self.db)))
                .child(div().text_color(t.text.primary).font_weight(gpui::FontWeight::SEMIBOLD).child(table.clone())),
            None => div()
                .flex()
                .items_center()
                .gap(z(space::SM))
                .child(ui::icon(icon::DATABASE, 14., t.text.muted))
                .child(div().text_color(t.text.primary).font_weight(gpui::FontWeight::SEMIBOLD).child("Query"))
                .when(!self.db.is_empty(), |d| d.child(div().text_color(t.text.dim).child(format!("in {}", self.db)))),
        };
        let header = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(z(space::SM))
            .px(z(space::LG))
            .py(z(space::SM))
            .border_b_1()
            .border_color(t.border.subtle)
            .child(title)
            .when(!querying, |d| {
                let mode = self.mode;
                let seg = |id, label, m: Mode| {
                    crate::git_panel::segment(id, label, mode == m, true)
                        .when(mode != m, |s| s.on_click(cx.listener(move |v, _: &ClickEvent, _, cx| v.set_mode(m, cx))))
                };
                d.child(
                    crate::git_panel::segmented()
                        .ml(z(space::MD))
                        .child(seg("db-rows", "Rows", Mode::Rows))
                        .child(seg("db-columns", "Columns", Mode::Columns))
                        .child(seg("db-indexes", "Indexes", Mode::Indexes)),
                )
            })
            .child(div().flex_1())
            .child(div().text_size(z(text_size::XS)).text_color(t.text.muted).child(status))
            .when(rows_mode, |d| {
                d.child(ui::button("db-prev", "Previous", false, prev).when(prev, |b| {
                    b.on_click(cx.listener(move |v, _: &ClickEvent, _, cx| v.load(offset.saturating_sub(db::PAGE), cx)))
                }))
                .child(ui::button("db-next", "Next", false, next).when(next, |b| {
                    b.on_click(cx.listener(move |v, _: &ClickEvent, _, cx| v.load(offset + db::PAGE, cx)))
                }))
            })
            .when(!querying, |d| {
                d.child(if self.loading {
                    icon_button("db-stop", icon::MAXIMIZE, "Cancel  Esc")
                        .on_click(cx.listener(|v, _: &ClickEvent, _, cx| v.cancel(cx)))
                } else {
                    icon_button("db-reload", icon::REFRESH, "Reload")
                        .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| v.load(offset, cx)))
                })
                .child(
                    ui::button("db-query", "Query", false, true)
                        .on_click(cx.listener(|v, _: &ClickEvent, _, cx| v.open_query(cx))),
                )
            })
            .when(querying, |d| {
                d.child(
                    ui::button("db-history", "History", false, true)
                        .when(self.history.is_some(), |b| b.bg(t.bg.selected))
                        .tooltip(tip("Earlier statements in this project"))
                        .on_click(cx.listener(|v, _: &ClickEvent, _, cx| v.toggle_history(cx))),
                )
                .child(if self.loading {
                    ui::button("db-cancel", "Cancel", false, !self.cancelling)
                        .tooltip(tip("Stop the statement on the server  Esc"))
                        // Not a double click's second half: the first one was on Run.
                        .on_click(cx.listener(|v, ev: &ClickEvent, _, cx| {
                            if ev.click_count() == 1 {
                                v.cancel(cx)
                            }
                        }))
                } else {
                    ui::button("db-run", "Run", false, true)
                        .on_click(cx.listener(|v, _: &ClickEvent, _, cx| v.run(cx)))
                        .tooltip(tip(crate::keys::sub("Run the statement at the cursor  Ctrl+Enter")))
                })
            })
            .child(ui::button("db-send", "Send to Claude", true, can_send).when(can_send, |b| {
                b.on_click(cx.listener(|v, _: &ClickEvent, window, cx| v.send(window, cx)))
                    .tooltip(tip("Paste the statement and up to 50 result rows into Claude's prompt"))
            }))
            .child(
                icon_button("db-close", icon::CLOSE, "Close  Esc")
                    .on_click(cx.listener(|v, _: &ClickEvent, window, cx| v.close(window, cx))),
            );
        let filter = self.paged().then(|| {
            let clear = !self.filter.text.is_empty() || !self.view.filter.is_empty();
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(z(space::SM))
                .px(z(space::LG))
                .py(z(space::SM))
                .border_b_1()
                .border_color(t.border.subtle)
                .child(ui::icon(icon::SEARCH, 13., t.text.muted))
                .child(
                    div()
                        .w(z(320.))
                        .child(ui::text_input(
                            &self.filter,
                            self.filtering && self.focus.is_focused(window),
                            "Filter: text in any column, Enter",
                        ))
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(|v, _, window, cx| {
                                window.focus(&v.focus, cx);
                                v.filtering = true;
                                cx.notify();
                            }),
                        ),
                )
                .when(clear, |d| {
                    d.child(
                        icon_button("db-filter-clear", icon::CLOSE, "Show all rows  Esc")
                            .on_click(cx.listener(|v, _: &ClickEvent, _, cx| v.clear_filter(cx))),
                    )
                })
        });
        let cell = self.picked().map(|(column, value)| {
            let cut = value.and_then(db::cut_at);
            div()
                .flex()
                .flex_col()
                .flex_none()
                .max_h(gpui::relative(0.4))
                .border_t_1()
                .border_color(t.border.strong)
                .bg(t.bg.elevated)
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(z(space::SM))
                        .px(z(space::LG))
                        .py(z(space::XS))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_color(t.text.primary)
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(column.to_string()),
                        )
                        .children(cut.map(|n| {
                            div()
                                .text_size(z(text_size::XS))
                                .text_color(t.state.needs_you)
                                .child(format!("Too long: the first {n} characters"))
                        }))
                        .child(div().flex_1())
                        .child(
                            icon_button("db-cell-copy", icon::COPY, crate::keys::sub("Copy the value  Ctrl+C"))
                                .on_click(cx.listener(|v, _: &ClickEvent, _, cx| v.copy_cell(cx))),
                        )
                        .child(icon_button("db-cell-close", icon::CLOSE, "Close  Esc").on_click(cx.listener(
                            |v, _: &ClickEvent, _, cx| {
                                v.selected = None;
                                cx.notify();
                            },
                        ))),
                )
                .child(
                    div()
                        .id("db-cell")
                        .min_h_0()
                        .overflow_y_scroll()
                        .px(z(space::LG))
                        .pb(z(space::SM))
                        .font_family(MONO_FONT)
                        .text_size(self.font_size)
                        .line_height(self.line_height)
                        .text_color(if value.is_some() { t.text.primary } else { t.text.faint })
                        .child(value.unwrap_or(NULL).to_string()),
                )
        });
        let sort = match self.paged() {
            true => self.view.sort.as_ref().and_then(|(name, desc)| {
                let Some(Ok(p)) = &self.raw else { return None };
                Some((p.columns.iter().position(|c| c == name)?, *desc))
            }),
            false => self.sort,
        };
        let editor = self.query.as_ref().map(|area| {
            let focused = self.focus.is_focused(window);
            div()
                .flex_none()
                .p(z(space::MD))
                .border_b_1()
                .border_color(t.border.subtle)
                .font_family(MONO_FONT)
                .text_size(self.font_size)
                .child(
                    ui::text_area_box(
                        "db-sql",
                        area,
                        &self.colors,
                        &self.layouts,
                        focused,
                        (4, 12),
                        true,
                        self.line_height,
                        |v: &mut Self| v.query.as_mut(),
                        |v, window, cx| window.focus(&v.focus, cx),
                        cx,
                    )
                    .when(area.text.is_empty(), |d| {
                        d.child(div().absolute().top(z(space::SM)).left(z(space::MD)).text_color(t.text.faint).child(
                            crate::keys::sub(
                                "SELECT …  (Ctrl+Enter runs the statement at the cursor; writes ask first)",
                            ),
                        ))
                    }),
                )
        });
        let history = self.history.as_ref().map(|list| {
            let rows = list.iter().enumerate().map(|(i, sql)| {
                let text = sql.clone();
                div()
                    .id(("db-ran", i))
                    .h(z(height::list_row()))
                    .flex_none()
                    .flex()
                    .items_center()
                    .mx(z(space::SM))
                    .px(z(space::SM))
                    .rounded(z(radius::MD))
                    .cursor_pointer()
                    .hover(|s| s.bg(t.bg.hover))
                    .font_family(MONO_FONT)
                    .text_size(self.font_size)
                    .child(div().min_w_0().truncate().child(db::one_line(sql, 300)))
                    .on_click(cx.listener(move |v, _: &ClickEvent, window, cx| v.recall(&text, window, cx)))
            });
            div()
                .id("db-history-list")
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .py(z(space::SM))
                .overflow_y_scroll()
                .when(list.is_empty(), |d| d.child(ui::note("Nothing run in this project yet")))
                .children(rows)
                .when(!list.is_empty(), |d| {
                    d.child(div().flex().p(z(space::MD)).child(
                        ui::button("db-history-clear", "Clear history", false, true).on_click(cx.listener(
                            |v, _: &ClickEvent, _, cx| {
                                v.history = Some(Vec::new());
                                v.change_sql(|s| s.history.clear(), cx);
                                cx.notify();
                            },
                        )),
                    ))
                })
        });
        let body = match &self.page {
            None if querying => div().into_any_element(),
            None => ui::note("Loading…").into_any_element(),
            Some(Err(e)) if [db::CANCELLED, db::WRITES, db::ROLLED_BACK].contains(&e.as_str()) => {
                ui::note(e.clone()).into_any_element()
            }
            Some(Err(e)) => ui::note(e.clone()).text_color(t.state.error).into_any_element(),
            Some(Ok((rows, _, _))) if rows[0].is_empty() => ui::note("Done: no rows returned").into_any_element(),
            Some(Ok((rows, widths, more))) => table_grid(
                Grid {
                    rows: rows.clone(),
                    widths: widths.clone(),
                    footer: more.then_some(if querying {
                        "… more rows: add a LIMIT or a WHERE to see others"
                    } else {
                        "… more rows: Next"
                    }),
                    dim: Some(NULL),
                    line_height: self.line_height,
                    cell_width: self.cell_width,
                    font_size: self.font_size,
                    x: self.x,
                    scroll: self.scroll.clone(),
                    drag: self.drag.clone(),
                    selected: self.selected,
                    sort,
                },
                cx,
                |v| &mut v.x,
                Some(Self::pick),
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
            .children(editor)
            .children(filter)
            .children(self.decision(cx))
            .children(match &self.raw {
                Some(Ok(p)) => p.note.clone().map(|n| ui::note(n).flex_none()),
                _ => None,
            })
            .child(match (history, self.confirmation(cx)) {
                (Some(h), _) => h.into_any_element(),
                (None, Some(c)) => c.into_any_element(),
                (None, None) => body,
            })
            .children(cell.filter(|_| self.history.is_none()))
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
            note: None,
        };
        let (rows, widths, more) = grid_rows(&p, &[1, 0]);
        assert_eq!(rows[2][1].as_ref(), NULL);
        assert_eq!(rows[1][0].as_ref(), "22", "in the given order");
        assert_eq!(*widths, vec![(4, true), (MAX_COLUMN_CHARS, false)]);
        assert!(more);
    }
}
