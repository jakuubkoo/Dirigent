//! The Database panel's data side: where a project's database lives (its `.env`), what every kind has in common (`Db`,
//! the SQL dialects), and the MySQL / MariaDB client; PostgreSQL is in `db_pg`, SQLite in `db_sqlite`. Clients are
//! blocking: call them off the UI thread. TLS through rustls (`Tls`).

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use mysql::prelude::Queryable;
use serde::{Deserialize, Serialize};

use crate::db_docker::{self, Relay};

#[derive(Clone, Copy, Default, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// MariaDB too.
    #[default]
    MySql,
    Postgres,
    Sqlite,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::MySql => "MySQL",
            Kind::Postgres => "PostgreSQL",
            Kind::Sqlite => "SQLite",
        }
    }

    pub fn default_port(self) -> u16 {
        match self {
            Kind::MySql => 3306,
            Kind::Postgres => 5432,
            Kind::Sqlite => 0,
        }
    }

    fn is_default(&self) -> bool {
        *self == Kind::default()
    }
}

/// An open connection. Statements run read-only (`query`), except a confirmed one (`write`), whose transaction then
/// waits for `finish`.
pub trait Db: Send {
    /// It has to be dropped (the server then rolls back what wasn't committed).
    fn lost(&self) -> bool;
    /// The database (PostgreSQL: the schema) statements run in when none is chosen.
    fn database(&mut self) -> String;
    fn databases(&mut self) -> Result<Vec<String>, String>;
    fn tables(&mut self, db: &str) -> Result<Vec<Table>, String>;
    fn page(&mut self, db: &str, table: &str, view: &View, offset: usize, sql: &mut String) -> Result<Page, String>;
    fn query(&mut self, db: &str, sql: &str) -> Result<Page, String>;
    fn write(&mut self, db: &str, sql: &str) -> Result<Page, String>;
    /// Whether `job`'s write waits for `finish`.
    fn waits(&self, job: &Job) -> bool;
    /// Commits `job`'s write, or rolls it back.
    fn finish(&mut self, job: &Job, commit: bool) -> Result<(), String>;
    /// What the next statement belongs to.
    fn set_job(&mut self, job: Job);
    fn container(&self) -> Option<&str>;
    fn halt(&self) -> Arc<dyn Halt>;
}

/// Stops a connection's statements from another thread.
pub trait Halt: Send + Sync {
    /// Stops `job`: before it starts, or on the server. Returns once it's stopped; an error leaves it running.
    fn cancel(&self, job: &Job) -> Result<(), String>;
    /// Stops what runs now, and whatever waits for its turn.
    fn close(&self);
}

pub fn open(t: &Target, dir: Option<&Path>) -> Result<Box<dyn Db>, String> {
    Ok(match t.kind {
        Kind::MySql => Box::new(connect(t, dir)?),
        Kind::Postgres => Box::new(crate::db_pg::connect(t, dir)?),
        Kind::Sqlite => Box::new(crate::db_sqlite::connect(t, dir)?),
    })
}

/// The `Halt` of the kinds whose driver can stop a statement itself (`kill`).
pub struct Gate {
    /// The job whose statement runs.
    running: Mutex<Option<Job>>,
    closed: AtomicBool,
    kill: Box<dyn Fn() -> Result<(), String> + Send + Sync>,
}

impl Gate {
    pub fn new(kill: impl Fn() -> Result<(), String> + Send + Sync + 'static) -> Self {
        Self { running: Mutex::new(None), closed: AtomicBool::new(false), kill: Box::new(kill) }
    }

    fn running(&self) -> MutexGuard<'_, Option<Job>> {
        self.running.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `job`'s statement starts now. False: it was cancelled before.
    pub fn start(&self, job: &Job) -> bool {
        let mut running = self.running();
        let go = !job.load(Ordering::Relaxed) && !self.closed.load(Ordering::Relaxed);
        if go {
            *running = Some(job.clone());
        }
        go
    }

    pub fn end(&self) {
        *self.running() = None;
    }

    fn stop(&self, job: &Job) -> Result<(), String> {
        // Again until it's gone: one that arrives before the statement does nothing.
        for _ in 0..25 {
            {
                // Held meanwhile: the next statement waits.
                let running = self.running();
                if !running.as_ref().is_some_and(|r| Arc::ptr_eq(r, job)) {
                    return Ok(());
                }
                (self.kill)()?;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Err("the server didn't stop it".to_string())
    }
}

impl Halt for Gate {
    fn cancel(&self, job: &Job) -> Result<(), String> {
        job.store(true, Ordering::Relaxed);
        self.stop(job).inspect_err(|_| job.store(false, Ordering::Relaxed))
    }

    fn close(&self) {
        let job = {
            let running = self.running();
            self.closed.store(true, Ordering::Relaxed);
            running.clone()
        };
        if let Some(job) = job {
            let _ = self.cancel(&job);
        }
    }
}

/// Where to connect. The password stays in memory: never in settings, state, the log or error text (serialized only for
/// the connection to a host in remote mode: `db_remote`).
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Target {
    pub kind: Kind,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub pass: String,
    /// The database the project uses (expanded first); empty: none named. SQLite: the file, relative to the project.
    pub db: String,
    /// PostgreSQL: the schema the project's tables are in (Prisma's `?schema=`). Empty: the role's own.
    pub schema: String,
    pub tls: Tls,
    /// An SSH destination (`user@bastion`, a `~/.ssh/config` host) to tunnel through; `host` / `port` are then as
    /// that server sees them. Empty: direct.
    pub ssh: String,
    /// The host (remote mode) whose Dirigent connects: the rest is as that machine sees it. Empty: this one.
    #[serde(skip)]
    pub on: String,
}

/// A project's directory, on this machine or on a host of remote mode (its ssh destination; empty: this machine).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Place {
    pub on: String,
    pub dir: PathBuf,
}

/// Encryption of the connection.
#[derive(Clone, Copy, Default, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tls {
    #[default]
    Off,
    /// TLS, the server's certificate checked against the public roots (and its name against the host).
    Verified,
    /// TLS without checking the certificate (a self-signed one, a private CA): encrypted, not authenticated.
    Unverified,
}

/// Local servers: no TLS (Docker's MySQL has only a self-signed certificate); others: verified TLS.
pub fn default_tls(host: &str) -> Tls {
    if is_local(host) { Tls::Off } else { Tls::Verified }
}

impl std::fmt::Debug for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}@{}:{}/{}", self.kind.name(), self.user, self.host, self.port, self.db)?;
        if !self.ssh.is_empty() {
            write!(f, " via {}", self.ssh)?;
        }
        if !self.on.is_empty() {
            write!(f, " on {}", self.on)?;
        }
        Ok(())
    }
}

/// A project's saved connections.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Connections {
    /// The one used last; None: that was `.env`'s, or none was used yet.
    #[serde(default, rename = "db", skip_serializing_if = "Option::is_none")]
    pub last: Option<Saved>,
    /// The others, the most recently used first.
    #[serde(default, rename = "dbs", skip_serializing_if = "Vec::is_empty")]
    pub others: Vec<Saved>,
}

impl Connections {
    pub fn iter(&self) -> impl Iterator<Item = &Saved> {
        self.last.iter().chain(&self.others)
    }

    /// A connect worked: `now` (None: `.env`'s) becomes the last one, the one before it stays saved.
    pub fn used(&mut self, now: Option<Saved>) {
        if let Some(old) = self.last.take() {
            self.others.insert(0, old);
        }
        if let Some(now) = &now {
            // The same server, user and database with other TLS settings is no second connection.
            self.others.retain(|s| s.key() != now.key() || s.db != now.db);
        }
        self.last = now;
    }

    pub fn forget(&mut self, gone: &Saved) {
        self.last.take_if(|s| s == gone);
        self.others.retain(|s| s != gone);
    }
}

/// Whether a connect's password still has to go to the keyring under `key`; `read`: the entry it came from.
pub fn unsaved_password(read: Option<&str>, key: &str, pass: &str) -> bool {
    !pass.is_empty() && read != Some(key)
}

/// A project's SQL editor: what was typed last, and what ran (state.json).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Sql {
    pub draft: String,
    /// Newest first, each once.
    pub history: Vec<String>,
}

impl Sql {
    /// Statements kept, and the longest text (bytes): state.json is written whole on every change.
    const KEPT: usize = 50;
    const LONGEST: usize = 16 << 10;

    /// Passwords never go to Dirigent's files, also not inside a statement.
    fn savable(text: &str) -> bool {
        let lower = text.to_ascii_lowercase();
        // `PASSWORD 'x'`, `password=x`, `MASTER_PASSWORD = 'x'`, PostgreSQL's `PASSWORD E'x'` and `$$x$$`.
        let given = |after: &str| {
            let v = after.trim_start_matches(|c: char| c.is_whitespace() || "\"`".contains(c));
            ["=", "'", "$", "e'", "u&'", "/*", "--"].iter().any(|s| v.starts_with(s))
        };
        text.len() <= Self::LONGEST
            && !["identified ", "set password", "password("].iter().any(|secret| lower.contains(secret))
            && !lower.split("password").skip(1).any(given)
            // `postgresql://user:pass@host`
            && !lower.split("://").skip(1).any(|url| {
                let url = url.split(|c: char| c.is_whitespace() || "'\"$".contains(c)).next().unwrap_or("");
                url.rsplit_once('@').is_some_and(|(user, _)| user.contains(':'))
            })
    }

    pub fn set_draft(&mut self, text: &str) {
        if Self::savable(text) {
            self.draft = text.to_string();
        }
    }

    /// `text` becomes the newest entry (without its last `;`).
    pub fn push(&mut self, text: &str) {
        let text = text.trim().trim_end_matches(';').trim_end();
        if text.is_empty() || !Self::savable(text) {
            return;
        }
        self.history.retain(|h| h != text);
        self.history.insert(0, text.to_string());
        self.history.truncate(Self::KEPT);
    }
}

/// A connection that `.env` didn't describe (state.json). No password field: that one goes to the
/// OS keyring (`crate::keyring`) under `key()`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Saved {
    #[serde(default, skip_serializing_if = "Kind::is_default")]
    pub kind: Kind,
    pub host: String,
    pub port: u16,
    pub user: String,
    #[serde(default)]
    pub db: String,
    /// `Target::schema`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub schema: String,
    #[serde(default)]
    pub tls: Tls,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ssh: String,
    /// `Target::on`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub on: String,
}

impl Saved {
    pub fn of(t: &Target) -> Self {
        Self {
            kind: t.kind,
            host: t.host.clone(),
            port: t.port,
            user: t.user.clone(),
            db: t.db.clone(),
            schema: t.schema.clone(),
            tls: t.tls,
            ssh: t.ssh.clone(),
            on: t.on.clone(),
        }
    }

    /// The keyring entry's name (with the SSH server and the host: from two of them, `127.0.0.1:3306` are two databases).
    pub fn key(&self) -> String {
        let server = format!("{}@{}:{}", self.user, self.host, self.port);
        let key = match (self.kind, self.ssh.as_str()) {
            (Kind::Sqlite, _) => self.db.clone(),
            (_, "") => server,
            (_, ssh) => format!("{server} via {ssh}"),
        };
        if self.on.is_empty() { key } else { format!("{key} on {}", self.on) }
    }
}

/// The project's database from `.env` (overridden by `.env.local`): `DATABASE_URL`, else Laravel-style `DB_CONNECTION` /
/// `DB_HOST` / `DB_PORT` / `DB_DATABASE` / `DB_USERNAME` / `DB_PASSWORD`. None: none we can open.
pub fn from_project(dir: &Path) -> Option<Target> {
    let mut vars = HashMap::new();
    for name in [".env", ".env.local"] {
        if let Ok(text) = std::fs::read_to_string(dir.join(name)) {
            parse_env(&text, &mut vars);
        }
    }
    let mut t = from_vars(&vars)?;
    if t.kind == Kind::Sqlite {
        // Frameworks mean other folders than the project's: Prisma the schema's, Laravel sometimes `database`.
        let prisma = vars.get("DATABASE_URL").is_some_and(|u| u.starts_with("file:"));
        let folders = if prisma { ["prisma/", "", "database/"] } else { ["", "database/", "prisma/"] };
        let relative = t.db.trim_start_matches('/').trim_start_matches("./");
        let found = folders.iter().map(|f| format!("{f}{relative}")).find(|p| dir.join(p).is_file());
        // `sqlite:///dev.db` is written for a file in the project too. The form then shows the file that is meant.
        if let (Some(found), false) = (found, crate::db_sqlite::absolute(&t.db, Some(dir)).is_some_and(|p| p.is_file()))
        {
            t.db = found;
        }
    }
    Some(t)
}

/// `KEY=value` lines: `#` comments, an `export ` prefix, single quotes (literal), double quotes (`\n` `\"` escapes)
/// and `${VAR}` from earlier lines in unquoted and double-quoted values. Later lines win.
pub fn parse_env(text: &str, vars: &mut HashMap<String, String>) {
    for line in text.lines() {
        let line = line.trim();
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((key, raw)) = line.split_once('=') else { continue };
        let key = key.trim();
        if key.is_empty() || key.starts_with('#') || key.contains(char::is_whitespace) {
            continue;
        }
        let raw = raw.trim();
        let value = if let Some(s) = raw.strip_prefix('\'') {
            s.split_once('\'').map_or(s, |(v, _)| v).to_string()
        } else if let Some(s) = raw.strip_prefix('"') {
            let mut out = String::new();
            let mut chars = s.chars();
            while let Some(c) = chars.next() {
                match c {
                    '"' => break,
                    '\\' => match chars.next() {
                        Some('n') => out.push('\n'),
                        Some(c) => out.push(c),
                        None => {}
                    },
                    c => out.push(c),
                }
            }
            expand(&out, vars)
        } else {
            // An unquoted value ends at ` #` (a trailing comment).
            let v = raw.find(" #").map_or(raw, |i| raw[..i].trim_end());
            expand(v, vars)
        };
        vars.insert(key.to_string(), value);
    }
}

fn expand(s: &str, vars: &HashMap<String, String>) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find("${") {
        let Some(end) = rest[i..].find('}') else { break };
        out.push_str(&rest[..i]);
        out.push_str(vars.get(&rest[i + 2..i + end]).map_or("", String::as_str));
        rest = &rest[i + end + 1..];
    }
    out.push_str(rest);
    out
}

pub fn from_vars(vars: &HashMap<String, String>) -> Option<Target> {
    if let Some(url) = vars.get("DATABASE_URL").filter(|u| !u.is_empty()) {
        // Symfony's documented SQLite URL has it in the file's name.
        let env = vars.get("APP_ENV").map_or("dev", String::as_str);
        return parse_url(&url.replace("%kernel.environment%", env));
    }
    let get = |keys: &[&str]| keys.iter().find_map(|k| vars.get(*k)).cloned().unwrap_or_default();
    let kind = get(&["DB_CONNECTION"]);
    let host = get(&["DB_HOST"]);
    let port = get(&["DB_PORT"]).parse().ok();
    let kind = match kind.as_str() {
        // Laravel's default file.
        "sqlite" => return sqlite(&get(&["DB_DATABASE"])).or_else(|| sqlite("database/database.sqlite")),
        "mysql" | "mariadb" => Kind::MySql,
        "pgsql" | "postgres" | "postgresql" => Kind::Postgres,
        "" if port == Some(5432) => Kind::Postgres,
        "" => Kind::MySql,
        _ => return None,
    };
    if host.is_empty() {
        return None;
    }
    Some(Target {
        kind,
        tls: default_tls(&host),
        host,
        port: port.unwrap_or(kind.default_port()),
        user: get(&["DB_USERNAME", "DB_USER"]),
        pass: get(&["DB_PASSWORD", "DB_PASS"]),
        db: get(&["DB_DATABASE", "DB_NAME"]),
        ..Default::default()
    })
}

/// A SQLite file; None: no file (in memory).
fn sqlite(path: &str) -> Option<Target> {
    (!path.is_empty() && !path.contains(":memory:")).then(|| Target {
        kind: Kind::Sqlite,
        db: path.to_string(),
        ..Default::default()
    })
}

/// `mysql://user:pass@host:port/db?options` (user and password percent-encoded), `postgresql://…`, `sqlite:path`,
/// Prisma's `file:path`. Other schemes: None.
pub fn parse_url(url: &str) -> Option<Target> {
    let (scheme, rest) = url.split_once(':')?;
    // SQLAlchemy names its driver too: `postgresql+psycopg2`.
    let kind = match scheme.split('+').next()? {
        "mysql" | "mariadb" => Kind::MySql,
        "postgres" | "postgresql" | "pgsql" => Kind::Postgres,
        "sqlite" | "sqlite3" | "file" => {
            let path = rest.split('?').next()?.strip_prefix("//").unwrap_or(rest.split('?').next()?);
            // Symfony's name for the project's folder.
            return sqlite(&decode(path.trim_start_matches("/%kernel.project_dir%/")));
        }
        _ => return None,
    };
    let rest = rest.strip_prefix("//")?;
    let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
    let rest = rest.split('#').next().unwrap_or("");
    // The password may hold an unencoded `@` or `/`: the host starts after the last `@`.
    let (auth, hostpart) = rest.rsplit_once('@').unwrap_or(("", rest));
    let (user, pass) = auth.split_once(':').unwrap_or((auth, ""));
    let (hostport, db) = hostpart.split_once('/').unwrap_or((hostpart, ""));
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() => (h, p.parse().ok()?),
        _ => (hostport, kind.default_port()),
    };
    let host = if host.is_empty() { "127.0.0.1" } else { host };
    // `ssl-mode` (MySQL's names), `sslmode` or `ssl_mode`; absent: the host decides.
    let mode = query.split(['&', '#']).find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        matches!(k.to_ascii_lowercase().as_str(), "ssl-mode" | "sslmode" | "ssl_mode").then(|| v.to_ascii_lowercase())
    });
    let tls = match mode.as_deref() {
        // PostgreSQL's own default: encrypted if the server can.
        Some("prefer" | "allow") if kind == Kind::Postgres => default_tls(host),
        Some("disabled" | "disable" | "false" | "0") => Tls::Off,
        Some("required" | "require" | "preferred" | "prefer" | "true" | "1") => Tls::Unverified,
        Some(_) => Tls::Verified,
        None => default_tls(host),
    };
    let schema = query.split(['&', '#']).find_map(|kv| kv.strip_prefix("schema=")).filter(|_| kind == Kind::Postgres);
    Some(Target {
        kind,
        host: host.into(),
        schema: decode(schema.unwrap_or("")),
        tls,
        port,
        user: decode(user),
        pass: decode(pass),
        db: decode(db.trim_end_matches('/')),
        ..Default::default()
    })
}

/// Percent-decoding (`%40` → `@`); a broken escape stays as written.
fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        match (b[i], b.get(i + 1).copied().and_then(hex), b.get(i + 2).copied().and_then(hex)) {
            (b'%', Some(h), Some(l)) => {
                out.push((h * 16 + l) as u8);
                i += 3;
            }
            (c, ..) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Hosts whose traffic stays on this computer (Docker's published ports included): the only safe ones without TLS.
pub fn is_local(host: &str) -> bool {
    let h = host.trim_start_matches('[').trim_end_matches(']');
    h.is_empty()
        || h.eq_ignore_ascii_case("localhost")
        || h.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// An identifier: MySQL's in backticks, else in double quotes (one inside doubled).
pub fn quote(kind: Kind, name: &str) -> String {
    match kind {
        Kind::MySql => format!("`{}`", name.replace('`', "``")),
        _ => format!("\"{}\"", name.replace('"', "\"\"")),
    }
}

/// Rows a table page holds.
pub const PAGE: usize = 200;
/// Longest cell text kept (characters).
pub(crate) const MAX_CELL: usize = 64 << 10;
/// Cells after a result's first `FULL_BYTES` are kept only this long; what goes to Claude too.
pub(crate) const SHORT_CELL: usize = 500;
pub(crate) const FULL_BYTES: usize = 16 << 20;
/// Schemas of the server itself: not listed.
const SYSTEM: [&str; 4] = ["information_schema", "mysql", "performance_schema", "sys"];

/// One page of a table: a page past the end has no rows; `more` says another page follows.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Page {
    pub columns: Vec<String>,
    pub numeric: Vec<bool>,
    /// None: SQL NULL.
    pub rows: Vec<Vec<Option<String>>>,
    pub more: bool,
    /// What to know about it besides the rows.
    pub note: Option<Cow<'static, str>>,
}

/// How a table's rows are picked and ordered, on the server.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct View {
    /// A column's name, and whether descending. None: the primary key's order.
    pub sort: Option<(String, bool)>,
    /// Rows with this text in any column (the column's collation: usually any case). Empty: all.
    pub filter: String,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Table {
    pub name: String,
    pub view: bool,
    /// The server's estimate (InnoDB's is approximate); None for views.
    pub rows: Option<u64>,
}

/// One request to a connection; true: cancelled.
pub type Job = Arc<AtomicBool>;

/// The error of a cancelled job.
pub const CANCELLED: &str = "Cancelled";

/// The error of a statement that has to be confirmed (`Client::write` runs it): it isn't known to only read, or the
/// server refused it because it writes.
pub const WRITES: &str = "This statement can change the database or its server, and nothing was run";

/// What a rolled back write shows.
pub const ROLLED_BACK: &str = "Rolled back";

/// The column of a write's result.
pub const CHANGED: &str = "Rows changed";
const DONE: &str = "Result";
const COMMITTED: &str = ", committed";

/// Says so in a write's result.
pub fn committed(page: &mut Page) {
    if let [c] = &mut page.columns[..]
        && (c == CHANGED || c == DONE)
    {
        c.push_str(COMMITTED);
    }
}

pub fn is_committed(page: &Page) -> bool {
    matches!(&page.columns[..], [c] if c.strip_suffix(COMMITTED).is_some_and(|c| c == CHANGED || c == DONE))
}

/// Whatever a typed `SET completion_type` says: no new transaction after it.
const COMMIT: &str = "COMMIT AND NO CHAIN NO RELEASE";
const ROLLBACK: &str = "ROLLBACK AND NO CHAIN NO RELEASE";

/// After a statement that ended the transaction it ran in (a procedure with its own COMMIT or ROLLBACK).
const ENDED: &str = "It ended its transaction itself, so there is nothing left to roll back here: check what changed.";

/// How long a statement may take (seconds).
pub(crate) const TIMEOUT: u64 = 15;

/// Cancels a connection's running statement: `KILL QUERY` over a second connection, as the first one is busy.
pub struct Stop {
    opts: mysql::Opts,
    pass: String,
    id: u32,
    /// Which server `id` counts on: behind a load balancer the second connection may reach another one, where the
    /// same number is someone else's query.
    server: Option<String>,
    /// The job whose statement is on the server.
    running: Mutex<Option<Job>>,
    /// Disconnected: nothing starts anymore.
    closed: AtomicBool,
}

const SERVER: &str = "SELECT CONCAT_WS(':', @@hostname, @@port, @@server_id)";

impl Stop {
    fn running(&self) -> MutexGuard<'_, Option<Job>> {
        self.running.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Stops `job`: before it starts, or on the server. Returns once it's stopped; an error leaves it running.
    pub fn cancel(&self, job: &Job) -> Result<(), String> {
        job.store(true, Ordering::Relaxed);
        self.kill(job).inspect_err(|_| job.store(false, Ordering::Relaxed))
    }

    /// Stops `job`'s statement if it's on the server.
    fn kill(&self, job: &Job) -> Result<(), String> {
        let runs = |r: &Option<Job>| r.as_ref().is_some_and(|r| Arc::ptr_eq(r, job));
        if !runs(&self.running()) {
            return Ok(());
        }
        {
            let mut conn = mysql::Conn::new(self.opts.clone()).map_err(|e| clean(e, &self.pass))?;
            let server: Option<String> = conn.query_first(SERVER).map_err(|e| clean(e, &self.pass))?;
            if server.is_none() || server != self.server {
                return Err("a second connection reached another server".to_string());
            }
            // Again until it's gone: a KILL that arrives before the statement does nothing.
            for _ in 0..25 {
                {
                    // Held during the KILL: it can't hit the statement after this one.
                    let running = self.running();
                    if !runs(&running) {
                        return Ok(());
                    }
                    conn.query_drop(format!("KILL QUERY {}", self.id)).map_err(|e| clean(e, &self.pass))?;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            Err("the server didn't stop it".to_string())
        }
    }

    /// Stops what runs now, and whatever waits for its turn.
    pub fn close(&self) {
        let job = {
            let running = self.running();
            self.closed.store(true, Ordering::Relaxed);
            running.clone()
        };
        if let Some(job) = job {
            let _ = self.cancel(&job);
        }
    }
}

pub struct Client {
    conn: mysql::Conn,
    pass: String,
    /// What the next statement belongs to.
    pub job: Job,
    lost: Cell<bool>,
    /// The write whose transaction waits for `finish`.
    open: Option<Job>,
    pub stop: Arc<Stop>,
    /// The Docker container it runs in, when `host` named one.
    pub container: Option<String>,
    /// Last: dropped after the connection.
    _tunnel: Option<Tunnel>,
    _relay: Option<Relay>,
}

/// The system `ssh` forwarding a local port to the database (its keys, agent and `~/.ssh/config`; no password
/// prompt): Windows' own, or the distro's for a project in WSL (its `~/.ssh`), Linux's under `GUARD`. Ends when
/// dropped and when Dirigent dies (a job object on Windows, `GUARD`'s stdin elsewhere).
pub struct Tunnel {
    child: std::process::Child,
    /// `GUARD`'s stdin: closing it (drop, or Dirigent dying) ends ssh.
    stdin: Option<std::process::ChildStdin>,
    #[cfg(windows)]
    _job: Option<hook::shim::win::Job>,
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `sh -c GUARD sh <ssh args>`: runs ssh until it exits or our end of stdin closes. Killing `wsl.exe` (or a
/// Linux `sh`) wouldn't reach ssh; a closed pipe does, even when Dirigent crashes. (An `&` job's stdin is
/// /dev/null, hence fd 3.)
const GUARD: &str = r#"exec 3<&0; ssh "$@" </dev/null & p=$!; (read _ <&3; kill $p 2>/dev/null) & wait $p"#;

/// ssh's arguments: forward `127.0.0.1:local` to `host:port` (as `dest` sees it), never prompt. `dest` can't be an
/// option (`-oProxyCommand=…` would run a command).
pub fn ssh_args(dest: &str, local: u16, host: &str, port: u16) -> Result<Vec<String>, String> {
    let dest = dest.trim();
    if dest.is_empty() || dest.starts_with('-') || dest.contains(char::is_whitespace) {
        return Err("SSH: a server like user@bastion, or a host from ~/.ssh/config".into());
    }
    let host = if host.contains(':') && !host.starts_with('[') { format!("[{host}]") } else { host.to_string() };
    let mut args: Vec<String> = vec!["-N".into(), "-L".into(), format!("127.0.0.1:{local}:{host}:{port}")];
    for o in ["BatchMode=yes", "ExitOnForwardFailure=yes", "ConnectTimeout=10", "ServerAliveInterval=30"] {
        args.extend(["-o".into(), o.into()]);
    }
    args.extend(["--".into(), dest.into()]);
    Ok(args)
}

/// Starts the tunnel (in `dir`'s distro for a WSL project); returns once its local port accepts connections (or
/// ssh's error when it exits).
fn tunnel(t: &Target, dir: Option<&Path>) -> Result<(Tunnel, u16), String> {
    use std::io::BufRead;
    let local = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .map_err(|e| format!("SSH: no free local port ({e})"))?
        .port();
    let args = ssh_args(&t.ssh, local, &t.host, t.port)?;
    let guarded = match dir.and_then(|d| git::wsl::command(d, "sh")) {
        Some(c) => Some(c),
        None if cfg!(unix) => Some(git::cmd("sh")),
        None => None,
    };
    let mut cmd = match guarded {
        Some(mut c) => {
            c.args(["-c", GUARD, "sh"]).stdin(std::process::Stdio::piped());
            c
        }
        None => {
            let mut c = git::cmd("ssh");
            c.stdin(std::process::Stdio::null());
            c
        }
    };
    let mut child = cmd
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("SSH: can't start ssh ({e}). Is the OpenSSH client installed?"))?;
    // Drained all along (a full pipe would stall ssh); the last lines are its error.
    let err = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    if let Some(stderr) = child.stderr.take() {
        let err = err.clone();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stderr).lines().map_while(Result::ok) {
                if let Ok(mut e) = err.lock() {
                    if e.len() > 2000 {
                        e.clear();
                    }
                    e.push_str(line.trim());
                    e.push('\n');
                }
            }
        });
    }
    let mut tunnel = Tunnel {
        stdin: child.stdin.take(),
        #[cfg(windows)]
        _job: hook::shim::win::kill_with_us(&child),
        child,
    };
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], local));
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(Some(_)) = tunnel.child.try_wait() {
            // Let the reader catch ssh's last words.
            std::thread::sleep(Duration::from_millis(100));
            let e = err.lock().map(|e| e.trim().to_string()).unwrap_or_default();
            return Err(ssh_error(&t.ssh, &e));
        }
        if std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok() {
            return Ok((tunnel, local));
        }
        if std::time::Instant::now() > deadline {
            return Err(format!("SSH: the tunnel through {} didn't open within 20 s", t.ssh.trim()));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// ssh's error, with what to do for the usual ones.
fn ssh_error(dest: &str, e: &str) -> String {
    let dest = dest.trim();
    let hint = if e.contains("Host key verification failed") {
        format!(" Connect once in a terminal (ssh {dest}) to accept its host key.")
    } else if e.contains("Permission denied") {
        " Dirigent's ssh doesn't ask for passwords: use a key (ssh-agent or IdentityFile in ~/.ssh/config).".into()
    } else {
        String::new()
    };
    let e = if e.is_empty() { "ssh exited" } else { e };
    format!("SSH: {e}{hint}")
}

/// The way to a server: direct, through SSH, or into a container.
pub struct Route {
    pub host: String,
    pub port: u16,
    /// The Docker container `host` named.
    pub container: Option<String>,
    pub tunnel: Option<Tunnel>,
    pub relay: Option<Relay>,
    /// Why `host` isn't a container.
    docker_error: String,
}

pub fn route(t: &Target, dir: Option<&Path>) -> Result<Route, String> {
    let (mut container, mut relay, mut docker_error) = (None, None, String::new());
    if t.ssh.trim().is_empty() && db_docker::is_name(&t.host) {
        match db_docker::find(&t.host, dir) {
            Ok(name) => {
                relay = Some(Relay::open(&name, t.port, dir)?);
                container = Some(name);
            }
            // Maybe a server on the network.
            Err(e) => docker_error = e,
        }
    }
    let (tunnel, host, port) = match t.ssh.trim() {
        "" => match &relay {
            Some(r) => (None, "127.0.0.1".to_string(), r.port()),
            None => (None, t.host.clone(), t.port),
        },
        _ => {
            let (tunnel, port) = tunnel(t, dir)?;
            (Some(tunnel), "127.0.0.1".to_string(), port)
        }
    };
    Ok(Route { host, port, container, tunnel, relay, docker_error })
}

impl Route {
    /// Why connecting failed, from the driver's error `e`; `answered`: the server itself said so.
    pub fn explain(&self, e: String, answered: bool, t: &Target) -> String {
        match (&self.relay, &self.container) {
            _ if answered => e,
            (Some(r), Some(name)) => {
                let said = r.error();
                // Alpine's nc says nothing. Anything else is the driver's own reason (TLS, sign-in).
                let silent = said.is_empty() && ["disconnected", "closed"].iter().any(|w| e.contains(w));
                if silent || said.to_ascii_lowercase().contains("refused") {
                    format!(
                        "Nothing answers on port {} inside the container {name}. Port is the one in there (usually \
                         {}), not a published one.",
                        t.port,
                        t.kind.default_port()
                    )
                } else if said.is_empty() {
                    e
                } else {
                    format!("Docker ({name}): {said}")
                }
            }
            _ if !self.docker_error.is_empty() => format!("{e}. {}", self.docker_error),
            _ => e,
        }
    }
}

/// Connects read-only: the session refuses writes (`SET SESSION TRANSACTION READ ONLY`) outside `Client::write`, and statements stop after
/// a timeout (MySQL's `max_execution_time`, MariaDB's `max_statement_time`). Through an SSH tunnel if `t.ssh`, through Docker
/// if the host names a container or a Compose service of the project in `dir`.
pub fn connect(t: &Target, dir: Option<&Path>) -> Result<Client, String> {
    let route = route(t, dir)?;
    // Through the tunnel the name can't match the certificate's (127.0.0.1): only the chain is checked.
    let tunnelled = route.tunnel.is_some();
    let opts: mysql::Opts = mysql::OptsBuilder::new()
        .ip_or_hostname(Some(route.host.clone()))
        .tcp_port(route.port)
        .user(Some(t.user.clone()).filter(|u| !u.is_empty()))
        .pass(Some(t.pass.clone()).filter(|p| !p.is_empty()))
        .prefer_socket(false)
        .tcp_connect_timeout(Some(Duration::from_secs(5)))
        .read_timeout(Some(Duration::from_secs(30)))
        .write_timeout(Some(Duration::from_secs(30)))
        .init(vec!["SET NAMES utf8mb4", "SET SESSION TRANSACTION READ ONLY"])
        .ssl_opts(match t.tls {
            // The default for a name; a container has only a self-signed certificate, and Docker carries the data.
            Tls::Verified if route.relay.is_some() => None,
            Tls::Off => None,
            Tls::Verified => Some(mysql::SslOpts::default().with_danger_skip_domain_validation(tunnelled)),
            Tls::Unverified => Some(mysql::SslOpts::default().with_danger_accept_invalid_certs(true)),
        })
        .into();
    let mut conn = mysql::Conn::new(opts.clone()).map_err(|e| {
        let answered = matches!(e, mysql::Error::MySqlError(_));
        route.explain(clean(e, &t.pass), answered, t)
    })?;
    // One of the two exists; the other fails harmlessly.
    let _ = conn.query_drop(format!("SET SESSION max_execution_time = {}", TIMEOUT * 1000));
    let _ = conn.query_drop(format!("SET SESSION max_statement_time = {TIMEOUT}"));
    let stop = Stop {
        opts,
        pass: t.pass.clone(),
        id: conn.connection_id(),
        server: conn.query_first(SERVER).ok().flatten(),
        running: Mutex::new(None),
        closed: AtomicBool::new(false),
    };
    Ok(Client {
        conn,
        pass: t.pass.clone(),
        job: Job::default(),
        lost: Cell::new(false),
        open: None,
        stop: Arc::new(stop),
        container: route.container,
        _tunnel: route.tunnel,
        _relay: route.relay,
    })
}

/// The driver's error as text, the password masked (errors may echo what was sent).
fn clean(e: mysql::Error, pass: &str) -> String {
    let s = match e {
        // ER_CANT_EXECUTE_IN_READ_ONLY_TRANSACTION
        mysql::Error::MySqlError(e) if e.code == 1792 => return WRITES.into(),
        mysql::Error::MySqlError(e) => e.message,
        mysql::Error::DriverError(e) => e.to_string(),
        mysql::Error::IoError(e) => e.to_string(),
        e => e.to_string(),
    };
    let s = certificate(s);
    if pass.is_empty() { s } else { s.replace(pass, "•••") }
}

/// rustls' certificate errors arrive wrapped ("CodecError { IO error: `invalid peer certificate: …` }").
pub(crate) fn certificate(e: String) -> String {
    match e.split_once("invalid peer certificate: ") {
        Some((_, why)) => format!(
            "The server's certificate isn't trusted ({}). For a self-signed one or a private CA, turn off Verify \
             certificate.",
            why.trim_end_matches([' ', '}', '`', '\''])
        ),
        None => e,
    }
}

/// `clean`, and whether the connection is of no more use: after a timeout or a broken stream, the answer to one statement
/// would be read as the next one's.
fn failed(e: mysql::Error, pass: &str, lost: &Cell<bool>) -> String {
    if matches!(e, mysql::Error::MySqlError(_)) {
        return clean(e, pass);
    }
    lost.set(true);
    format!("Connection lost, connect again ({})", clean(e, pass))
}

impl Client {
    /// It has to be dropped (the server then rolls back what wasn't committed).
    pub fn lost(&self) -> bool {
        self.lost.get()
    }

    fn send(&mut self, sql: &str) -> Result<(), String> {
        if self.lost() {
            return Err("Connection lost, connect again".into());
        }
        self.conn.query_drop(sql).map_err(|e| failed(e, &self.pass, &self.lost))
    }

    /// The database statements run in when none is chosen.
    pub fn database(&mut self) -> String {
        let db = self.conn.query_first::<Option<String>, _>("SELECT DATABASE()");
        db.map_err(|e| failed(e, &self.pass, &self.lost)).ok().flatten().flatten().unwrap_or_default()
    }

    pub fn databases(&mut self) -> Result<Vec<String>, String> {
        let all: Vec<String> = self.conn.query("SHOW DATABASES").map_err(|e| failed(e, &self.pass, &self.lost))?;
        Ok(all.into_iter().filter(|d| !SYSTEM.contains(&d.as_str())).collect())
    }

    pub fn tables(&mut self, db: &str) -> Result<Vec<Table>, String> {
        let rows: Vec<(String, String, Option<u64>)> = self
            .conn
            .exec(
                "SELECT TABLE_NAME, TABLE_TYPE, TABLE_ROWS FROM information_schema.TABLES WHERE TABLE_SCHEMA = ? \
                 ORDER BY TABLE_NAME",
                (db,),
            )
            .map_err(|e| failed(e, &self.pass, &self.lost))?;
        Ok(rows.into_iter().map(|(name, kind, rows)| Table { name, view: kind == "VIEW", rows }).collect())
    }

    /// Rows `offset..offset + PAGE` of `view` (without a sort in primary key order, else the server's); `sql` gets
    /// the statement.
    /// ponytail: OFFSET paging, so rows inserted or deleted before the page shift it by that many; keyset paging
    /// (`WHERE pk > last`) if that bites.
    pub fn page(
        &mut self,
        db: &str,
        table: &str,
        view: &View,
        offset: usize,
        sql: &mut String,
    ) -> Result<Page, String> {
        // Its rows aren't there for anyone else, and may never be.
        if let Some(job) = self.open.clone() {
            self.finish(&job, false)?;
        }
        let key: Vec<String> = self
            .conn
            .exec(
                "SELECT COLUMN_NAME FROM information_schema.STATISTICS WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? \
                 AND INDEX_NAME = 'PRIMARY' ORDER BY SEQ_IN_INDEX",
                (db, table),
            )
            .map_err(|e| failed(e, &self.pass, &self.lost))?;
        // Binary columns show only their size: nothing to search.
        let searched: Vec<String> = match view.filter.is_empty() {
            true => Vec::new(),
            false => self
                .conn
                .exec(
                    "SELECT COLUMN_NAME FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? \
                     AND DATA_TYPE NOT REGEXP 'blob|binary|geom|point|linestring|polygon|vector|^bit$' \
                     ORDER BY ORDINAL_POSITION",
                    (db, table),
                )
                .map_err(|e| failed(e, &self.pass, &self.lost))?,
        };
        *sql = page_sql(Kind::MySql, db, table, &key, view, &searched, offset);
        // A table has a key or not, a view never.
        if key.is_empty() && self.hides(db, &quote(Kind::MySql, table))? {
            return Err(RISKY_VIEW.into());
        }
        self.run(sql, PAGE)
    }

    /// A typed statement (the first one in `sql`), in `db` (empty: none chosen). Keeps the first `QUERY_ROWS` rows
    /// of the first result; the server stops a SELECT without its own LIMIT there.
    ///
    /// Only what reads runs (`only_reads`: the server lets FLUSH or SET GLOBAL through), and writes in it fail: it has
    /// its own read-only transaction, rolled back after it. The session's own setting isn't enough, a typed `SET SESSION
    /// TRANSACTION READ WRITE` turns it off: it can't change the transaction it runs in, and is undone before the next
    /// statement. What's left: a function in it that does more than read (`hides`).
    pub fn query(&mut self, db: &str, sql: &str) -> Result<Page, String> {
        let sql = self.prepare(db, sql, true)?;
        let reads = match only_reads(sql) {
            true => {
                self.ansi_quotes(sql).and_then(|a| self.hides(db, &code(Kind::MySql, sql, a))).map(|hidden| !hidden)
            }
            false => Ok(false),
        };
        let page = match reads {
            Ok(true) => self.run(sql, QUERY_ROWS),
            Ok(false) => Err(WRITES.into()),
            Err(e) => Err(e),
        };
        let _ = self.send(ROLLBACK);
        let _ = self.send("SET SESSION sql_select_limit = DEFAULT");
        page
    }

    /// Whether `"…"` in `sql` is a name.
    fn ansi_quotes(&mut self, sql: &str) -> Result<bool, String> {
        if !sql.contains('"') {
            return Ok(false);
        }
        let mode: Result<Option<String>, _> = self.conn.query_first("SELECT @@SESSION.sql_mode");
        Ok(mode.map_err(|e| failed(e, &self.pass, &self.lost))?.unwrap_or_default().contains("ANSI_QUOTES"))
    }

    /// `hides` for a statement in `db`, stopped by a cancel. A source this user has no right to see counts as harmless.
    fn hides(&mut self, db: &str, text: &str) -> Result<bool, String> {
        if !self.start() {
            return Err(CANCELLED.into());
        }
        let schema = if db.is_empty() { "DATABASE()".to_string() } else { literal(Kind::MySql, db) };
        let hidden = hides(text, mysql_source_outside, &mut Sources { client: self, schema });
        *self.stop.running() = None;
        if self.job.load(Ordering::Relaxed) { Err(CANCELLED.into()) } else { hidden }
    }

    /// Runs a typed statement that writes (only after the user confirmed it) in a transaction of its own, which then
    /// waits for `finish` (`waits`). The server commits some at once (DDL). Without a result of its own: how many rows
    /// changed. An error rolls it back.
    pub fn write(&mut self, db: &str, sql: &str) -> Result<Page, String> {
        let sql = self.prepare(db, sql, false)?;
        // Gone afterwards if the statement ended the transaction.
        let page = self.send("SAVEPOINT dirigent").and_then(|()| self.timed_write(sql));
        let ended = !self.lost() && self.send("RELEASE SAVEPOINT dirigent").is_err();
        let itself = commits_itself(Kind::MySql, sql);
        match page {
            Ok(mut page) if ended || itself => {
                // A procedure may have begun another one, LOCK TABLES holds its tables. A statement that isn't known
                // to wait for a COMMIT gets one: it was confirmed as final.
                let rest = self.send(if itself { COMMIT } else { ROLLBACK }).and_then(|()| self.send("UNLOCK TABLES"));
                self.read_only();
                rest.map_err(|e| format!("The statement ran, check what changed: {e}"))?;
                if itself {
                    committed(&mut page);
                } else {
                    page.note = Some(ENDED.into());
                }
                Ok(page)
            }
            // A killed SLEEP() ends well.
            Ok(_) if self.job.load(Ordering::Relaxed) => self.undo(CANCELLED.into()),
            Ok(page) => {
                self.open = Some(self.job.clone());
                // Dirigent rolls back sooner; for a suspended computer, whose locks would stay.
                let _ = self.send("SET SESSION wait_timeout = 90");
                Ok(page)
            }
            // A deadlock's victim is rolled back by the server.
            Err(e) if ended && !itself && !e.starts_with("Deadlock") => self.undo(format!("{e}. {ENDED}")),
            Err(e) => self.undo(e),
        }
    }

    /// After a write that failed with `e`.
    fn undo(&mut self, e: String) -> Result<Page, String> {
        let back = self.roll_back();
        self.read_only();
        Err(match back {
            Ok(()) => e,
            Err(why) => format!("{e}. {why}"),
        })
    }

    /// Whether `job`'s write waits for `finish`.
    pub fn waits(&self, job: &Job) -> bool {
        self.open.as_ref().is_some_and(|o| Arc::ptr_eq(o, job))
    }

    /// Commits `job`'s write, or rolls it back.
    pub fn finish(&mut self, job: &Job, commit: bool) -> Result<(), String> {
        if !self.waits(job) {
            return if commit { Err("Too late: it was rolled back".into()) } else { Ok(()) };
        }
        self.open = None;
        let result = match commit {
            true => self.send(COMMIT).map_err(|e| format!("COMMIT failed, check whether the change was made: {e}")),
            false => self.roll_back(),
        };
        let _ = self.send("SET SESSION wait_timeout = DEFAULT");
        self.read_only();
        result
    }

    fn read_only(&mut self) {
        let _ = self.send("SET SESSION TRANSACTION READ ONLY");
    }

    /// The error says what stays.
    fn roll_back(&mut self) -> Result<(), String> {
        if self.lost() || self.send(ROLLBACK).is_err() {
            return Err("The server rolls back what it can, check whether the change was made".into());
        }
        // Changed tables without transactions (MyISAM), temporary tables created or dropped.
        let warnings: Result<Vec<(String, u16, String)>, _> = self.conn.query("SHOW WARNINGS");
        let warnings = warnings.map_err(|e| failed(e, &self.pass, &self.lost)).unwrap_or_default();
        match warnings.into_iter().find(|w| matches!(w.1, 1196 | 1751 | 1752)) {
            Some((.., why)) => Err(format!("Not all of it could be rolled back: {why}")),
            None => Ok(()),
        }
    }

    /// The statement of `write`. The server's own timeout covers only SELECTs on MySQL, so this one stops the rest.
    fn timed_write(&mut self, sql: &str) -> Result<Page, String> {
        if !self.start() {
            return Err(CANCELLED.into());
        }
        let (stop, job) = (self.stop.clone(), self.job.clone());
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let timer = std::thread::spawn(move || {
            let late =
                wait.recv_timeout(Duration::from_secs(TIMEOUT)) == Err(std::sync::mpsc::RecvTimeoutError::Timeout);
            // Not the job's own flag: the user didn't cancel it.
            late && stop.kill(&job).is_ok()
        });
        let page = self.read(sql, QUERY_ROWS);
        let changed = self.conn.affected_rows();
        *self.stop.running() = None;
        drop(done);
        let late = timer.join().unwrap_or(false);
        // One that finished is done, also when it was cancelled at the last moment.
        match page {
            Ok(p) if p.columns.is_empty() => Ok(outcome(Kind::MySql, sql, changed)),
            Ok(p) => Ok(p),
            Err(_) if self.job.load(Ordering::Relaxed) => Err(CANCELLED.into()),
            Err(_) if late => Err(format!("Stopped after {TIMEOUT} s")),
            Err(e) => Err(e),
        }
    }

    /// Before a typed statement: the first one in `sql`, a transaction for it begun (rolled back or read-only: `query`).
    fn prepare<'a>(&mut self, db: &str, sql: &'a str, read_only: bool) -> Result<&'a str, String> {
        // What follows would commit it.
        if let Some(job) = self.open.clone() {
            self.finish(&job, false)?;
        }
        if !db.is_empty() {
            self.conn
                .query_drop(format!("USE {}", quote(Kind::MySql, db)))
                .map_err(|e| failed(e, &self.pass, &self.lost))?;
        }
        // The driver lets several statements through at once, and a second one could end the transaction.
        let sql = statement_at(Kind::MySql, sql, 0).map_or("", |r| &sql[r]);
        if runs_hidden_sql(sql) {
            return Err(
                "EXECUTE and statements starting with /*! don't run here: they could get around read-only".into()
            );
        }
        let limit = match read_only {
            // One more than shown, for `more`. Only around typed statements: the table list must not be cut.
            true => format!("SET SESSION sql_select_limit = {}", QUERY_ROWS + 1),
            false => "SET SESSION sql_select_limit = DEFAULT".to_string(),
        };
        let access = if read_only { "READ ONLY" } else { "READ WRITE" };
        for setup in [
            // What an earlier statement may have changed. The charset and the backslash mode: the server has to see
            // the same single statement as `statement_at`.
            "SET NAMES utf8mb4",
            "SET SESSION autocommit = 1, sql_mode = REPLACE(@@SESSION.sql_mode, 'NO_BACKSLASH_ESCAPES', '')",
            // For `one_statement`: MySQL's time limit doesn't cover it, and MariaDB runs some functions in it.
            &format!("SET SESSION lock_wait_timeout = {TIMEOUT}"),
            "SET SESSION TRANSACTION READ ONLY",
        ] {
            self.conn.query_drop(setup).map_err(|e| failed(e, &self.pass, &self.lost))?;
        }
        self.one_statement(sql)?;
        for setup in [
            // The session too: DDL ends the transaction first and runs under this.
            &format!("SET SESSION TRANSACTION {access}"),
            &limit,
            &format!("START TRANSACTION {access}"),
        ] {
            self.conn.query_drop(setup).map_err(|e| failed(e, &self.pass, &self.lost))?;
        }
        Ok(sql)
    }

    /// Fails unless the server parses `sql` as one statement; nothing runs. Whatever `statement_at` reads differently
    /// than the server (ANSI_QUOTES, odd comments) can't hide a second one, and a typo asks for no confirmation.
    fn one_statement(&mut self, sql: &str) -> Result<(), String> {
        if !self.start() {
            return Err(CANCELLED.into());
        }
        let parsed = self.conn.query_drop(format!("PREPARE dirigent FROM {}", literal(Kind::MySql, sql)));
        *self.stop.running() = None;
        match parsed {
            _ if self.job.load(Ordering::Relaxed) => Err(CANCELLED.into()),
            // Except when it didn't parse (1064), or didn't get to it: no room for one more (1461), a locked table
            // (1205, 1969). The rest is a missing table, or a statement that can't be prepared.
            Err(mysql::Error::MySqlError(e)) if ![1064, 1205, 1461, 1969].contains(&e.code) => Ok(()),
            parsed => parsed.map_err(|e| failed(e, &self.pass, &self.lost)),
        }
    }

    /// The job's statement goes to the server now. False: it was cancelled before.
    fn start(&mut self) -> bool {
        let mut running = self.stop.running();
        let go = !self.job.load(Ordering::Relaxed) && !self.stop.closed.load(Ordering::Relaxed);
        if go {
            *running = Some(self.job.clone());
        }
        go
    }

    /// `read`, unless its job is cancelled before or meanwhile.
    fn run(&mut self, sql: &str, cap: usize) -> Result<Page, String> {
        if !self.start() {
            return Err(CANCELLED.into());
        }
        let page = self.read(sql, cap);
        *self.stop.running() = None;
        // Also over a result: a killed `SELECT SLEEP(9)` returns a row.
        if self.job.load(Ordering::Relaxed) { Err(CANCELLED.into()) } else { page }
    }

    /// Plain text protocol: every cell arrives as text. Reads `cap` rows and one more (for `more`).
    /// ponytail: the rest of a bigger result (a typed LIMIT above `cap`, SHOW) is still read off the wire and
    /// dropped (the statement timeout bounds it); `Stop` it at the cap if that gets slow.
    fn read(&mut self, sql: &str, cap: usize) -> Result<Page, String> {
        let mut result = self.conn.query_iter(sql).map_err(|e| failed(e, &self.pass, &self.lost))?;
        let cols = result.columns();
        let cols = cols.as_ref();
        let columns = cols.iter().map(|c| c.name_str().into_owned()).collect();
        let numeric = cols.iter().map(|c| is_numeric(c.column_type())).collect();
        let binary: Vec<bool> = cols.iter().map(|c| c.character_set() == 63 && is_bytes(c.column_type())).collect();
        let mut rows = Vec::new();
        let mut kept = 0;
        for row in result.by_ref() {
            let row = row.map_err(|e| failed(e, &self.pass, &self.lost))?;
            if rows.len() <= cap {
                let cells = row.unwrap().into_iter().zip(&binary).map(|(v, &bin)| {
                    let c = cell(v, bin, if kept < FULL_BYTES { MAX_CELL } else { SHORT_CELL });
                    kept += c.as_ref().map_or(0, String::len);
                    c
                });
                rows.push(cells.collect());
            }
        }
        // A procedure's further results. An error in them counts, and dropping `result` would swallow it.
        while let Some(set) = result.iter() {
            for row in set {
                row.map_err(|e| failed(e, &self.pass, &self.lost))?;
            }
        }
        drop(result);
        let more = rows.len() > cap;
        rows.truncate(cap);
        Ok(Page { columns, numeric, rows, more, note: None })
    }
}

/// The server's catalog for `Client::hides`.
struct Sources<'a> {
    client: &'a mut Client,
    /// SQL for the database whose views are looked at: older servers open each view's file to list them.
    schema: String,
}

/// Else a typed query's sql_select_limit cuts what we ask.
const ALL: u32 = u32::MAX;

impl Sources<'_> {
    fn rows<T: mysql::prelude::FromRow>(&mut self, sql: String) -> Result<Vec<T>, String> {
        let c = &mut *self.client;
        if c.job.load(Ordering::Relaxed) {
            return Err(CANCELLED.into());
        }
        c.conn.query(sql).map_err(|e| failed(e, &c.pass, &c.lost))
    }
}

impl Catalog for Sources<'_> {
    fn named(&mut self, text: &str) -> Result<Vec<Named>, String> {
        // MariaDB's names are utf8mb3, which it doesn't compare with an emoji.
        let text = literal(Kind::MySql, text);
        let has = |name: &str| format!("LOCATE(CONVERT(LOWER({name}) USING utf8mb4), {text}) > 0 LIMIT {ALL}");
        let mut all = Vec::new();
        for (view, sql) in [
            (
                false,
                format!(
                    "SELECT ROUTINE_SCHEMA, ROUTINE_NAME FROM information_schema.ROUTINES \
                     WHERE ROUTINE_SCHEMA <> 'sys' AND {}",
                    has("ROUTINE_NAME")
                ),
            ),
            (
                true,
                format!(
                    "SELECT TABLE_SCHEMA, TABLE_NAME FROM information_schema.VIEWS WHERE TABLE_SCHEMA = {} AND {}",
                    self.schema,
                    has("TABLE_NAME")
                ),
            ),
        ] {
            all.extend(self.rows::<(String, String)>(sql)?.into_iter().map(|(db, name)| {
                let id = format!("({}, {})", literal(Kind::MySql, &db), literal(Kind::MySql, &name));
                Named { id, name, view }
            }));
        }
        Ok(all)
    }

    fn sources(&mut self, of: &[Named]) -> Result<Vec<(bool, Option<String>)>, String> {
        let mut all = Vec::new();
        for (view, from) in [
            (false, "ROUTINE_DEFINITION FROM information_schema.ROUTINES WHERE (ROUTINE_SCHEMA, ROUTINE_NAME)"),
            (true, "VIEW_DEFINITION FROM information_schema.VIEWS WHERE (TABLE_SCHEMA, TABLE_NAME)"),
        ] {
            let ids: Vec<&str> = of.iter().filter(|n| n.view == view).map(|n| n.id.as_str()).collect();
            if !ids.is_empty() {
                let rows: Vec<Option<String>> =
                    self.rows(format!("SELECT {from} IN ({}) LIMIT {ALL}", ids.join(", ")))?;
                all.extend(rows.into_iter().map(|t| (view, Some(without(Kind::MySql, &t.unwrap_or_default(), &[])))));
            }
        }
        Ok(all)
    }
}

impl Db for Client {
    fn lost(&self) -> bool {
        self.lost()
    }
    fn database(&mut self) -> String {
        self.database()
    }
    fn databases(&mut self) -> Result<Vec<String>, String> {
        self.databases()
    }
    fn tables(&mut self, db: &str) -> Result<Vec<Table>, String> {
        self.tables(db)
    }
    fn page(&mut self, db: &str, table: &str, view: &View, offset: usize, sql: &mut String) -> Result<Page, String> {
        self.page(db, table, view, offset, sql)
    }
    fn query(&mut self, db: &str, sql: &str) -> Result<Page, String> {
        self.query(db, sql)
    }
    fn write(&mut self, db: &str, sql: &str) -> Result<Page, String> {
        self.write(db, sql)
    }
    fn waits(&self, job: &Job) -> bool {
        self.waits(job)
    }
    fn finish(&mut self, job: &Job, commit: bool) -> Result<(), String> {
        self.finish(job, commit)
    }
    fn set_job(&mut self, job: Job) {
        self.job = job;
    }
    fn container(&self) -> Option<&str> {
        self.container.as_deref()
    }
    fn halt(&self) -> Arc<dyn Halt> {
        self.stop.clone()
    }
}

impl Halt for Stop {
    fn cancel(&self, job: &Job) -> Result<(), String> {
        self.cancel(job)
    }
    fn close(&self) {
        self.close()
    }
}

/// The result of a write that returned no rows.
pub fn outcome(kind: Kind, sql: &str, changed: u64) -> Page {
    // The rest reports 0 (TRUNCATE) or only its last statement's (CALL).
    let counts = ["insert", "update", "delete", "replace", "merge"].contains(&verb(&bare_words(kind, sql)));
    let (column, value) = if counts { (CHANGED, changed.to_string()) } else { (DONE, "Done".into()) };
    Page { columns: vec![column.into()], numeric: vec![counts], rows: vec![vec![Some(value)]], ..Default::default() }
}

/// The statement at byte offset `cursor` (without its `;` and the comments before it). Right after a `;`, or in
/// the rest of its line, that's the statement it ends; past the last statement, the last one. None: only comments
/// and spaces. Semicolons in strings, quoted names and comments don't count.
/// ponytail: no DELIMITER and no BEGIN … END bodies (creating a routine is cut at the first `;`: a syntax error).
pub fn statement_at(kind: Kind, sql: &str, cursor: usize) -> Option<std::ops::Range<usize>> {
    let b = sql.as_bytes();
    let mut last = None;
    // The first byte of the current statement that isn't a space or a comment.
    let mut start = None;
    let mut i = 0;
    while i <= b.len() {
        let rest = &b[i..];
        if rest.is_empty() || rest[0] == b';' {
            if let Some(s) = start.take() {
                // The cursor is before this statement, on the line where the previous one ended.
                let after_last = last.as_ref().is_some_and(|l: &std::ops::Range<usize>| {
                    cursor < s && !sql[l.end..cursor].contains('\n') && sql[cursor..s].contains('\n')
                });
                if after_last {
                    return last;
                }
                last = Some(s..s + sql[s..i].trim_end().len());
                if cursor <= i + 1 {
                    return last;
                }
            }
            i += 1;
            continue;
        }
        let (end, blank) = token(kind, sql, i);
        if !blank {
            start.get_or_insert(i);
        }
        i = end;
    }
    last
}

/// Where the piece of SQL at byte `i` ends (a comment, something quoted, else one byte), and whether it's a comment or a
/// space.
fn token(kind: Kind, sql: &str, i: usize) -> (usize, bool) {
    let b = sql.as_bytes();
    let rest = &b[i..];
    let mysql = kind == Kind::MySql;
    let find = |from: usize, end: &str| sql[from..].find(end).map_or(b.len(), |i| from + i + end.len());
    // In MySQL `--` starts a comment only before a space (`1--1` is arithmetic); `/*!` and MariaDB's `/*M!` run, so
    // they're no comments.
    let dashes = rest.starts_with(b"--")
        && (!mysql || rest.get(2).is_none_or(|c| c.is_ascii_whitespace() || c.is_ascii_control()));
    if dashes || (mysql && rest[0] == b'#') {
        return (find(i, "\n"), true);
    }
    if rest.starts_with(b"/*") && !(mysql && (rest.starts_with(b"/*!") || rest.starts_with(b"/*M!"))) {
        let mut end = find(i + 2, "*/");
        // PostgreSQL's nest.
        let mut inner = i + 2;
        while kind == Kind::Postgres && end < b.len() {
            let Some(next) = sql[inner..end].find("/*") else { break };
            inner += next + 2;
            end = find(end, "*/");
        }
        return (end, true);
    }
    let in_word =
        |i: usize| i.checked_sub(1).is_some_and(|p| b[p].is_ascii_alphanumeric() || b[p] == b'_' || b[p] > 127);
    // `$$ … $$`, `$body$ … $body$`: function bodies.
    if kind == Kind::Postgres && rest[0] == b'$' && !in_word(i) {
        let tag = rest[1..].iter().take_while(|c| c.is_ascii_alphanumeric() || **c == b'_').count();
        if rest.get(1 + tag) == Some(&b'$') && !rest[1].is_ascii_digit() {
            return (find(i + tag + 2, &sql[i..i + tag + 2]), false);
        }
    }
    let close = match rest[0] {
        c @ (b'\'' | b'"') => Some(c),
        b'`' if kind != Kind::Postgres => Some(b'`'),
        b'[' if kind == Kind::Sqlite => Some(b']'),
        _ => None,
    };
    let mut end = i + 1;
    if let Some(close) = close {
        let escapes = match kind {
            Kind::MySql => close != b'`',
            // `E'…'`
            Kind::Postgres => close == b'\'' && i > 0 && b[i - 1].eq_ignore_ascii_case(&b'e') && !in_word(i - 1),
            Kind::Sqlite => false,
        };
        // A doubled quote reads as two strings in a row: same result.
        while end < b.len() && b[end] != close {
            end += if escapes && b[end] == b'\\' { 2 } else { 1 };
        }
        end = (end + 1).min(b.len());
    }
    (end, rest[0].is_ascii_whitespace())
}

/// The statement's words in lower case, without comments, quoted text and what's in parentheses.
pub fn bare_words(kind: Kind, sql: &str) -> Vec<String> {
    unquoted_words(kind, sql, false)
}

fn unquoted_words(kind: Kind, sql: &str, parens: bool) -> Vec<String> {
    let (mut out, mut depth, mut i) = (Vec::new(), 0usize, 0);
    while i < sql.len() {
        let (end, blank) = token(kind, sql, i);
        let c = sql.as_bytes()[i];
        match c {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            _ => {}
        }
        let skip = blank || (depth > 0 && !parens) || end > i + 1 || matches!(c, b'\'' | b'"' | b'`' | b'(' | b')');
        out.push(if skip { b' ' } else { c });
        i = end;
    }
    String::from_utf8_lossy(&out)
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

/// What the statement does: its first word, or the one after `WITH …` and `SET STATEMENT … FOR`.
pub fn verb(words: &[String]) -> &str {
    let first = words.first().map_or("", String::as_str);
    // Where the statement itself starts; elsewhere REPLACE is a function.
    let from = match first {
        "with" => 0,
        "set" if words.get(1).is_some_and(|w| w == "statement") => {
            words.iter().position(|w| w == "for").map_or(words.len(), |i| i + 1)
        }
        _ => return first,
    };
    let verbs = ["select", "table", "values", "insert", "update", "delete", "replace", "merge", "truncate"];
    words[from..].iter().map(String::as_str).find(|w| verbs.contains(w)).unwrap_or(first)
}

/// MariaDB's `EXECUTE IMMEDIATE '…'` (or a prepared one) can hold a whole block that ends the read-only transaction and
/// starts a writable one. It starts the statement, follows `SET STATEMENT … FOR`, or hides in a leading `/*! … */`,
/// which runs. `sql`: from `statement_at`, so no plain comment before it.
fn runs_hidden_sql(sql: &str) -> bool {
    let word = sql.split(|c: char| !c.is_ascii_alphabetic()).next().unwrap_or("").to_ascii_lowercase();
    sql.starts_with("/*") || word == "execute" || (word == "set" && sql.to_ascii_lowercase().contains("execute"))
}

const LOGS: &str = "It deletes binary logs: replicas and restoring from a backup need them.";

/// What to know before confirming a statement that writes.
pub fn write_warning(kind: Kind, sql: &str) -> Option<&'static str> {
    let words = bare_words(kind, sql);
    let has = |w: &str| words.iter().any(|x| x == w);
    match verb(&words) {
        "update" | "delete" if !has("where") => Some(match has("limit") || has("join") {
            true => "No WHERE: check which rows it changes.",
            false => "No WHERE: it changes every row.",
        }),
        "truncate" => Some("It deletes every row of the table."),
        // Our write connection enforces foreign keys, so a dropped table's rows are deleted by their rules.
        "drop" if kind == Kind::Sqlite => {
            Some("It deletes what it names, with the data in it, and rows of other tables that cascade from it.")
        }
        "drop" => Some("It deletes what it names, with the data in it."),
        "purge" => Some(LOGS),
        "reset" if has("master") || has("binary") => Some(LOGS),
        _ => None,
    }
}

/// MySQL: whether a typed statement runs without a confirmation: it's known to read, or to change only this session. The
/// server's read-only transaction refuses writes in it, but not what goes around transactions. `sql`: from
/// `statement_at`.
/// ponytail: a UDF that does more than read isn't seen (a stored function is: `Client::hides`).
fn only_reads(sql: &str) -> bool {
    let words = bare_words(Kind::MySql, sql);
    let word = |i: usize| words.get(i).map_or("", String::as_str);
    let lower = sql.to_ascii_lowercase();
    let has = |parts: &[&str]| parts.iter().any(|p| lower.contains(p));
    // `/*! … */` runs, so it can hold any of the words looked for here. INTO OUTFILE writes a file on the server.
    let file = |w: &String| w == "outfile" || w == "dumpfile";
    // With ANSI_QUOTES a backslash escapes no `"`: what looks quoted here may not be.
    if has(&["/*!", "/*m!"])
        || (sql.contains('\\') && has(&["outfile", "dumpfile"]))
        || unquoted_words(Kind::MySql, sql, true).iter().any(file)
    {
        return false;
    }
    match word(0) {
        _ if sql.starts_with('(') => true,
        "" | "select" | "with" | "table" | "values" | "show" | "explain" | "describe" | "desc" | "help" | "use"
        | "commit" | "rollback" => true,
        // MariaDB's ANALYZE of a statement, not of a table.
        "analyze" => ["select", "with", "format"].contains(&word(1)),
        "begin" => ["", "work"].contains(&word(1)),
        "start" => word(1) == "transaction",
        // Not SET DEFAULT ROLE and SET STATEMENT … FOR (any statement).
        "set" => !["default", "statement", "resource"].contains(&word(1)) && !has(&["global", "persist", "password"]),
        _ => false,
    }
}

/// Final when it ran: the server commits it by itself (DDL), or it isn't part of a transaction (FLUSH, SET GLOBAL).
fn commits_itself(kind: Kind, sql: &str) -> bool {
    // The others roll back a DROP too.
    if kind != Kind::MySql {
        return false;
    }
    let words = bare_words(kind, sql);
    match verb(&words) {
        "create" | "drop" => words.get(1).is_none_or(|w| w != "temporary"),
        "insert" | "update" | "delete" | "replace" | "load" | "call" | "do" => false,
        "truncate" => true,
        _ => !only_reads(sql),
    }
}

/// PostgreSQL: effects that no transaction holds, so a read-only one doesn't refuse them and a rollback keeps them.
/// Only what the statement itself says: `hides` looks into the functions and views it uses.
/// ponytail: only the well-known functions by name.
pub fn outside(sql: &str) -> bool {
    let lower = sql.to_ascii_lowercase();
    match verb(&bare_words(Kind::Postgres, sql)) {
        "checkpoint" | "load" => true,
        "do" if lower.contains("copy") => true,
        _ => calls_outside(&lower),
    }
}

/// `outside` for the source of a function or a view, in lower case and without comments.
pub fn source_outside(source: &str, view: bool) -> bool {
    (!view && starts(source, "copy").any(|i| copies(source, i))) || calls_outside(source)
}

/// Whether the `copy` at `i` starts a COPY with a file or a program of the server, as a statement or in a text for an
/// EXECUTE. (A function can't have another COPY.)
fn copies(source: &str, i: usize) -> bool {
    let after = &source[i + 4..];
    copy_statement(after).is_some() || {
        let before = source[..i].trim_end();
        let text = before.ends_with(['\'', '$']) || before.ends_with("\\n") || before.ends_with("*/");
        text && !after.starts_with('\'') && copy_text(after)
    }
}

/// What follows `copy`: a table, or a query in parentheses, then TO or FROM and what can only be a file.
fn copy_statement(after: &str) -> Option<()> {
    let mut rest = after.trim_start();
    // A table's name, perhaps with its schema.
    while !rest.starts_with('(') {
        let end = match rest.starts_with('"') {
            true => token(Kind::Postgres, rest, 0).0,
            false => rest.find(|c| !in_name(c)).unwrap_or(rest.len()),
        };
        rest = (end > 0).then_some(rest[end..].trim_start())?;
        match rest.strip_prefix('.') {
            Some(name) => rest = name.trim_start(),
            None => break,
        }
    }
    // Its columns, or the query.
    if rest.starts_with('(') {
        let (mut depth, mut end) = (0, 0);
        while end < rest.len() {
            match rest.as_bytes()[end] {
                b'(' => depth += 1,
                b')' => depth -= 1,
                _ => {}
            }
            end = token(Kind::Postgres, rest, end).0;
            if depth == 0 {
                break;
            }
        }
        rest = rest.get(end..)?.trim_start();
    }
    let to = rest.strip_prefix("to").or_else(|| rest.strip_prefix("from"))?;
    let file = to.trim_start();
    let named = file.starts_with(['\'', '$']) || file.starts_with("e'") || (to != file && file.starts_with("program"));
    named.then_some(())
}

/// The same in a text that an EXECUTE runs, perhaps put together: then the file's name is quoted by `%L` or
/// `quote_literal`. Else it's a text for people.
fn copy_text(after: &str) -> bool {
    let text = after[..after.floor_char_boundary(4096)].split(';').next().unwrap_or("");
    let text = text.replace(')', " ) ").replace(',', " , ").replace('\'', " ' ");
    let quoted = text.contains("quote_literal") || text.contains("quote_nullable");
    let words: Vec<&str> = text.split_whitespace().collect();
    words.iter().enumerate().skip(1).any(|(i, w)| {
        let word = |n: usize| words.get(i + n).copied().unwrap_or("");
        if !["to", "from"].contains(w) || words[i - 1] == "distinct" {
            return false;
        }
        match word(1) {
            // The text ends here: what comes after it is the name.
            "'" if ["", "||", ",", ")"].contains(&word(2)) => quoted,
            "'" | "e" => true,
            // `%L`, `%2$L`
            w if w.starts_with('%') => {
                let kind = w[1..].trim_start_matches(|c: char| c.is_ascii_digit() || c == '$');
                kind.starts_with('l') || (kind.starts_with('s') && quoted)
            }
            w => w.starts_with('$') || w.starts_with("program"),
        }
    })
}

/// Where a statement of a function's body (or of a string in it) starts with `word`.
fn starts<'a>(source: &'a str, word: &'a str) -> impl Iterator<Item = usize> + 'a {
    source.match_indices(word).map(|(i, _)| i).filter(move |i| {
        let (before, after) = (source[..*i].trim_end(), &source[i + word.len()..]);
        let last = before.rsplit(|c: char| !c.is_alphanumeric() && c != '_').next().unwrap_or("");
        // A `$` before it ends the opening `$q$` of a string.
        !source[..*i].ends_with(|c| in_name(c) && c != '$')
            && !after.starts_with(in_name)
            && (before.is_empty()
                || before.ends_with([';', '\'', '$'])
                || before.ends_with("\\n")
                || before.ends_with("*/")
                || ["begin", "then", "else", "loop", "do", "repeat", "found", "sqlexception", "sqlwarning"]
                    .contains(&last))
    })
}

fn in_name(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

fn calls_outside(lower: &str) -> bool {
    calls(lower, |f| {
        ["setval", "nextval", "lo_export"].contains(&f)
            || f.starts_with("dblink")
            || f.strip_prefix("pg_").is_some_and(|f| {
                ["terminate_backend", "cancel_backend", "reload_conf", "rotate_logfile", "promote", "switch_wal"]
                    .contains(&f)
                    || ["replication_slot", "logical_slot_get", "stat_reset", "file_"]
                        .iter()
                        .any(|part| f.contains(part))
            })
    })
}

/// MySQL: what a stored function can do that its read-only transaction doesn't refuse: SET GLOBAL, INTO OUTFILE, KILL.
/// A view only through a function. `source`: in lower case, without comments.
fn mysql_source_outside(source: &str, view: bool) -> bool {
    let source = without(Kind::MySql, source, &['\'', '"', '`']);
    let words: Vec<&str> = source.split_whitespace().collect();
    let source = words.join(" ").replace(" .", ".").replace(". ", ".");
    // `SET a = 1, GLOBAL b = 2`, wherever it stands: after a handler's condition, too.
    let sets = source.match_indices("set ").filter(|(i, _)| !source[..*i].ends_with(in_name)).any(|(i, _)| {
        let mut depth = 0;
        // Not at the commas between a function's arguments.
        let list = source[i + 4..].split(';').next().unwrap_or("").split(|c| {
            depth += i32::from(c == '(') - i32::from(c == ')');
            c == ',' && depth == 0
        });
        list.into_iter().any(|one| {
            let one = one.trim_start();
            let scope = ["global ", "persist ", "persist_only "].iter().find_map(|w| one.strip_prefix(w));
            scope.is_some_and(|name| name.starts_with(in_name))
                || one.starts_with("@@global.")
                || one.starts_with("@@persist")
        })
    });
    !view
        && (sets
            || starts(&source, "kill").next().is_some()
            || words.windows(2).any(|w| w[0] == "into" && ["outfile", "dumpfile"].contains(&w[1])))
}

/// A function or a view of the database.
#[derive(Clone)]
pub struct Named {
    /// What `Catalog::sources` finds it by.
    pub id: String,
    pub name: String,
    pub view: bool,
}

/// Where `hides` looks functions and views up.
pub trait Catalog {
    /// At least those whose name is somewhere in `text` (lower case).
    fn named(&mut self, text: &str) -> Result<Vec<Named>, String>;
    /// Their sources without comments; None: in a language that can do anything on the server.
    fn sources(&mut self, of: &[Named]) -> Result<Vec<(bool, Option<String>)>, String>;
}

/// Whether a function that `text` calls or a view it names has an effect outside the transaction (`is` finds it in a
/// source in lower case, given whether that is a view's), itself or through others.
/// ponytail: by name, in any schema, so a namesake can ask for a confirmation too; what runs without being named
/// (operators, casts, aggregates, triggers, row policies) isn't seen, nor SQL put together from pieces.
pub fn hides(text: &str, is: impl Fn(&str, bool) -> bool, catalog: &mut impl Catalog) -> Result<bool, String> {
    let mut seen = std::collections::HashSet::new();
    let mut text = text.to_lowercase();
    loop {
        let mut used = catalog.named(&text)?;
        used.retain(|n| mentions(&text, &n.name.to_lowercase(), !n.view) && seen.insert((n.view, n.id.clone())));
        if used.is_empty() {
            return Ok(false);
        }
        text.clear();
        // In parts: a statement has its limits.
        for part in used.chunks(500) {
            for (view, source) in catalog.sources(part)? {
                let Some(source) = source.map(|s| s.to_lowercase()) else { return Ok(true) };
                if is(&source, view) {
                    return Ok(true);
                }
                text.push_str(&source);
                text.push('\n');
            }
        }
    }
}

/// Whether `name` is in `text` as a whole name; `call`: as a function or a procedure that is called.
fn mentions(text: &str, name: &str, call: bool) -> bool {
    !name.is_empty()
        && text.match_indices(name).any(|(i, _)| {
            let (before, rest) = (&text[..i], &text[i + name.len()..]);
            !before.ends_with(in_name)
                && !rest.starts_with(in_name)
                && (!call || rest.trim_start_matches(['"', '`']).trim_start().starts_with('(') || called(before))
        })
}

/// Whether the name after `before` follows MySQL's `CALL`, which needs no parentheses.
fn called(before: &str) -> bool {
    let name = |c: char| in_name(c) || c == '`';
    let before = before.trim_end_matches('`');
    let before = before.trim_end().strip_suffix('.').map_or(before, |b| b.trim_end().trim_end_matches(name));
    before.trim_end() != before && before.trim_end().strip_suffix("call").is_some_and(|b| !b.ends_with(in_name))
}

/// `sql` without its comments, and without what is quoted by one of `quotes` (`$`: PostgreSQL's `$$ … $$`).
pub fn without(kind: Kind, sql: &str, quotes: &[char]) -> String {
    let (mut out, mut i) = (String::new(), 0);
    while i < sql.len() {
        let (mut end, blank) = token(kind, sql, i);
        // `token` takes other text byte by byte: the rest of a character goes with its first one.
        while !sql.is_char_boundary(end) {
            end += 1;
        }
        let quoted = end > i + 1 && quotes.contains(&char::from(sql.as_bytes()[i]));
        out.push_str(if blank || quoted { " " } else { &sql[i..end] });
        i = end;
    }
    out
}

/// A statement's own code, for `hides`: a name in a text or a comment is only text. `ansi`: MySQL's ANSI_QUOTES.
pub fn code(kind: Kind, sql: &str, ansi: bool) -> String {
    match kind {
        Kind::MySql if ansi => without(kind, sql, &['\'']),
        Kind::MySql => without(kind, sql, &['\'', '"']),
        // Its text runs.
        _ if verb(&bare_words(kind, sql)) == "do" => without(kind, sql, &[]),
        _ => without(kind, sql, &['\'', '$']),
    }
}

/// Why a view's rows aren't shown: opening it is only a click.
pub const RISKY_VIEW: &str = "Not opened: this view runs a function that does more than read, which a rollback can't \
                              take back. A SELECT from it runs in the SQL editor, once you confirm it.";

/// Whether `lower` calls a function that `is` knows: its name, then `(` (or a comment before it).
pub fn calls(lower: &str, is: impl Fn(&str) -> bool) -> bool {
    let mut from = 0;
    for word in lower.split(|c: char| !c.is_alphanumeric() && c != '_') {
        let end = from + word.len();
        let next = lower[end..].trim_start_matches('"').trim_start();
        if is(word) && ["(", "/*", "--"].iter().any(|s| next.starts_with(s)) {
            return true;
        }
        from = end + lower[end..].chars().next().map_or(0, char::len_utf8);
    }
    false
}

/// Statements that no transaction can hold, and here everything runs in one.
pub fn needs_no_transaction(kind: Kind, sql: &str) -> bool {
    let words = bare_words(kind, sql);
    let second = words.get(1).map_or("", String::as_str);
    match (kind, verb(&words)) {
        (Kind::MySql, _) => false,
        (_, "vacuum") => true,
        (Kind::Sqlite, _) => false,
        (_, "create" | "drop") => {
            ["database", "tablespace"].contains(&second) || words.iter().any(|w| w == "concurrently")
        }
        (_, "alter") => second == "system",
        (_, "reindex") => words.iter().any(|w| ["concurrently", "database", "system"].contains(&w.as_str())),
        _ => false,
    }
}

/// The answer to those.
pub const NO_TRANSACTION: &str =
    "This statement can't run inside a transaction, so it doesn't run here. Use the database's own client.";

/// What the confirmation says about taking it back.
pub fn undo_hint(kind: Kind, sql: &str) -> &'static str {
    if kind == Kind::Postgres && outside(sql) {
        "Then you commit or roll back, but not everything it does can be rolled back."
    } else if commits_itself(kind, sql) {
        "It takes effect at once: it can't be rolled back."
    } else if kind != Kind::Sqlite && ["call", "do", "select"].contains(&verb(&bare_words(kind, sql))) {
        "Then you commit or roll back, but a procedure or a function can do what can't be rolled back."
    } else {
        "You see how many rows changed, then you commit or roll back."
    }
}

/// Rows a typed query shows.
pub const QUERY_ROWS: usize = 1000;
/// Rows of a result that go to Claude.
const PROMPT_ROWS: usize = 50;

/// What "Send to Claude" pastes: the statement and its result (a Markdown table of the first rows) or its error.
pub fn prompt(kind: Kind, db: &str, sql: &str, result: &Result<Page, String>) -> String {
    let mut out = format!("A query against the {} database", kind.name());
    if kind == Kind::Postgres && !db.is_empty() {
        out.push_str(&format!(", schema `{db}`"));
    } else if kind == Kind::MySql && !db.is_empty() {
        out.push_str(&format!(" `{db}`"));
    }
    out.push_str(&format!(":\n\n```sql\n{}\n```\n\n", sql.trim()));
    if let Ok(Page { note: Some(note), .. }) = result {
        out.push_str(&format!("{note}\n\n"));
    }
    match result {
        Err(e) => out.push_str(&format!("It failed: {e}\n")),
        Ok(p) if p.columns.is_empty() => out.push_str("It returned no rows.\n"),
        Ok(p) => {
            let n = p.rows.len();
            let shown = n.min(PROMPT_ROWS);
            out.push_str(&match (shown < n || p.more, n) {
                (false, 1) => "Result (1 row):\n\n".to_string(),
                (false, _) => format!("Result ({n} rows):\n\n"),
                (true, _) => format!("Result (first {shown} rows of {}{}):\n\n", n, if p.more { "+" } else { "" }),
            });
            let esc = |c: &str| one_line(c, SHORT_CELL).replace('|', "\\|");
            let line = |cells: Vec<String>| format!("| {} |\n", cells.join(" | "));
            out.push_str(&line(p.columns.iter().map(|c| esc(c)).collect()));
            out.push_str(&line(p.columns.iter().map(|_| "---".to_string()).collect()));
            for r in &p.rows[..shown] {
                out.push_str(&line(r.iter().map(|c| c.as_deref().map_or("NULL".into(), esc)).collect()));
            }
        }
    }
    out
}

/// One row more than a page: tells whether another page follows. Ordered by `key` (the primary key's columns) if
/// any, after the view's sort (rows equal there keep one order across pages). `searched`: the columns the view's
/// filter looks in.
pub fn page_sql(
    kind: Kind,
    db: &str,
    table: &str,
    key: &[String],
    view: &View,
    searched: &[String],
    offset: usize,
) -> String {
    let quote = |name: &str| quote(kind, name);
    let filter = match (view.filter.as_str(), searched) {
        ("", _) => String::new(),
        (_, []) => " WHERE FALSE".to_string(),
        // LOCATE, not LIKE: `%` and `_` are ordinary characters to find.
        (f, cols) => {
            let text = literal(kind, f);
            let find = |c: &String| match kind {
                Kind::MySql => format!("LOCATE({text}, CONVERT({} USING utf8mb4)) > 0", quote(c)),
                Kind::Postgres => format!("strpos(lower({}::text), lower({text})) > 0", quote(c)),
                Kind::Sqlite => format!("instr(lower(CAST({} AS TEXT)), lower({text})) > 0", quote(c)),
            };
            format!(" WHERE {}", cols.iter().map(find).collect::<Vec<_>>().join(" OR "))
        }
    };
    let sort = view.sort.as_ref().map(|(c, desc)| quote(c) + if *desc { " DESC" } else { "" });
    let sorted = view.sort.as_ref().map(|(c, _)| c);
    let order: Vec<String> =
        sort.into_iter().chain(key.iter().filter(|k| Some(*k) != sorted).map(|c| quote(c))).collect();
    let order = if order.is_empty() { String::new() } else { format!(" ORDER BY {}", order.join(", ")) };
    format!("SELECT * FROM {}.{}{filter}{order} LIMIT {} OFFSET {offset}", quote(db), quote(table), PAGE + 1)
}

/// Row numbers of `p` ordered by a column: NULL first like MySQL, numbers by value, text in any case. Equal rows
/// keep their order.
pub fn sorted(p: &Page, col: usize, desc: bool) -> Vec<usize> {
    let numeric = p.numeric.get(col).copied().unwrap_or(false);
    let compare = |a: &str, b: &str| {
        let ints = || Some(a.parse::<i128>().ok()?.cmp(&b.parse::<i128>().ok()?));
        let floats = || Some(a.parse::<f64>().ok()?.total_cmp(&b.parse::<f64>().ok()?));
        numeric.then(|| ints().or_else(floats)).flatten()
    };
    let text: Vec<Option<String>> = p
        .rows
        .iter()
        .map(|r| r.get(col)?.as_ref().map(|c| if numeric { c.clone() } else { c.to_lowercase() }))
        .collect();
    let mut order: Vec<usize> = (0..p.rows.len()).collect();
    order.sort_by(|&a, &b| {
        let o = match (&text[a], &text[b]) {
            (Some(a), Some(b)) => compare(a, b).unwrap_or_else(|| a.cmp(b)),
            (a, b) => a.is_some().cmp(&b.is_some()),
        };
        if desc { o.reverse() } else { o }
    });
    order
}

/// The first `max` characters on one line (breaks as ↵), `…` after them if there are more.
pub fn one_line(s: &str, max: usize) -> String {
    cut(s, max).replace("\r\n", " ↵ ").replace('\n', " ↵ ")
}

pub(crate) fn cut(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

/// How many characters a cell was cut to when it was read; None: it's whole.
pub fn cut_at(cell: &str) -> Option<usize> {
    let n = cell.strip_suffix('…')?.chars().count();
    (n == MAX_CELL || n == SHORT_CELL).then_some(n)
}

/// A string literal: quotes doubled, in MySQL backslashes too (its default mode reads `\` as an escape).
pub fn literal(kind: Kind, s: &str) -> String {
    if kind == Kind::Postgres && s.contains('\\') {
        // Right whatever standard_conforming_strings says: our SET comes too late for the message it's sent in.
        return format!(" E'{}'", s.replace('\\', "\\\\").replace('\'', "''"));
    }
    let s = if kind == Kind::MySql { s.replace('\\', "\\\\") } else { s.to_string() };
    format!("'{}'", s.replace('\'', "''"))
}

/// PostgreSQL: a table's oid, from its quoted name in a literal.
pub fn regclass(db: &str, table: &str) -> String {
    let name = format!("{}.{}", quote(Kind::Postgres, db), quote(Kind::Postgres, table));
    format!("{}::regclass", literal(Kind::Postgres, &name))
}

/// A table's columns in order: type, nullability, default, key and what else the kind knows.
pub fn columns_sql(kind: Kind, db: &str, table: &str) -> String {
    let (schema, name) = (literal(kind, db), literal(kind, table));
    match kind {
        Kind::MySql => format!(
            "SELECT COLUMN_NAME AS `Column`, COLUMN_TYPE AS `Type`, IS_NULLABLE AS `Null`, COLUMN_DEFAULT AS `Default`, \
             COLUMN_KEY AS `Key`, EXTRA AS `Extra`, COLUMN_COMMENT AS `Comment` FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA = {schema} AND TABLE_NAME = {name} ORDER BY ORDINAL_POSITION"
        ),
        Kind::Postgres => format!(
            "SELECT a.attname AS \"Column\", format_type(a.atttypid, a.atttypmod) AS \"Type\", \
             CASE WHEN a.attnotnull THEN 'NO' ELSE 'YES' END AS \"Null\", \
             COALESCE(pg_get_expr(d.adbin, d.adrelid), CASE WHEN a.attidentity <> '' THEN 'identity' END) AS \"Default\", \
             CASE WHEN EXISTS (SELECT 1 FROM pg_index i WHERE i.indrelid = a.attrelid AND i.indisprimary \
             AND a.attnum = ANY (i.indkey)) THEN 'PRI' ELSE '' END AS \"Key\", \
             col_description(a.attrelid, a.attnum) AS \"Comment\" FROM pg_attribute a \
             LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
             WHERE a.attrelid = {} AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum",
            regclass(db, table)
        ),
        Kind::Sqlite => format!(
            "SELECT name AS \"Column\", type AS \"Type\", CASE \"notnull\" WHEN 0 THEN 'YES' ELSE 'NO' END AS \"Null\", \
             dflt_value AS \"Default\", CASE pk WHEN 0 THEN '' ELSE 'PRI' END AS \"Key\" \
             FROM pragma_table_info({name}) ORDER BY cid"
        ),
    }
}

/// A table's indexes, one row each (the primary key first): columns in order, a prefix length as `name(10)`.
pub fn indexes_sql(kind: Kind, db: &str, table: &str) -> String {
    let (schema, name) = (literal(kind, db), literal(kind, table));
    match kind {
        Kind::MySql => format!(
            "SELECT INDEX_NAME AS `Index`, GROUP_CONCAT(COALESCE(CONCAT(COLUMN_NAME, IF(SUB_PART IS NULL, '', \
             CONCAT('(', SUB_PART, ')'))), '(expression)') ORDER BY SEQ_IN_INDEX SEPARATOR ', ') AS `Columns`, \
             IF(NON_UNIQUE = 0, 'YES', 'NO') AS `Unique`, INDEX_TYPE AS `Type` FROM information_schema.STATISTICS \
             WHERE TABLE_SCHEMA = {schema} AND TABLE_NAME = {name} GROUP BY INDEX_NAME, NON_UNIQUE, INDEX_TYPE \
             ORDER BY INDEX_NAME <> 'PRIMARY', INDEX_NAME"
        ),
        Kind::Postgres => format!(
            "SELECT c.relname AS \"Index\", (SELECT string_agg(pg_get_indexdef(i.indexrelid, k, true), ', ' ORDER BY k) \
             FROM generate_series(1, i.indnkeyatts) k) AS \"Columns\", \
             CASE WHEN i.indisunique THEN 'YES' ELSE 'NO' END AS \"Unique\", m.amname AS \"Type\", \
             pg_get_expr(i.indpred, i.indrelid) AS \"Where\" FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid \
             JOIN pg_am m ON m.oid = c.relam WHERE i.indrelid = {} ORDER BY NOT i.indisprimary, c.relname",
            regclass(db, table)
        ),
        Kind::Sqlite => format!(
            "SELECT l.name AS \"Index\", (SELECT group_concat(COALESCE(i.name, '(expression)'), ', ') \
             FROM pragma_index_info(l.name) i) AS \"Columns\", CASE l.\"unique\" WHEN 0 THEN 'NO' ELSE 'YES' END \
             AS \"Unique\" FROM pragma_index_list({name}) l ORDER BY l.origin <> 'pk', l.name"
        ),
    }
}

fn is_numeric(t: mysql::consts::ColumnType) -> bool {
    use mysql::consts::ColumnType as C;
    matches!(
        t,
        C::MYSQL_TYPE_TINY
            | C::MYSQL_TYPE_SHORT
            | C::MYSQL_TYPE_LONG
            | C::MYSQL_TYPE_INT24
            | C::MYSQL_TYPE_LONGLONG
            | C::MYSQL_TYPE_FLOAT
            | C::MYSQL_TYPE_DOUBLE
            | C::MYSQL_TYPE_DECIMAL
            | C::MYSQL_TYPE_NEWDECIMAL
    )
}

/// String and blob types: with the binary charset they hold bytes (BLOB, BINARY, VARBINARY). Dates, JSON and
/// numbers report that charset too, but arrive as text.
fn is_bytes(t: mysql::consts::ColumnType) -> bool {
    use mysql::consts::ColumnType as C;
    matches!(
        t,
        C::MYSQL_TYPE_TINY_BLOB
            | C::MYSQL_TYPE_MEDIUM_BLOB
            | C::MYSQL_TYPE_LONG_BLOB
            | C::MYSQL_TYPE_BLOB
            | C::MYSQL_TYPE_STRING
            | C::MYSQL_TYPE_VAR_STRING
            | C::MYSQL_TYPE_VARCHAR
            | C::MYSQL_TYPE_GEOMETRY
    )
}

/// A cell as text: binary columns as their size, text longer than `max` characters cut.
fn cell(v: mysql::Value, binary: bool, max: usize) -> Option<String> {
    let mysql::Value::Bytes(b) = v else {
        return match v {
            mysql::Value::NULL => None,
            v => Some(v.as_sql(true)),
        };
    };
    if binary {
        return Some(format!("(binary, {} B)", b.len()));
    }
    Some(cut(&String::from_utf8_lossy(&b), max))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_connection_has_no_password() {
        let t = Target {
            host: "db.example.com".into(),
            port: 3307,
            user: "app".into(),
            pass: "hunter2".into(),
            ..Default::default()
        };
        let p = crate::projects::Project {
            dbs: Connections { last: Some(Saved::of(&t)), ..Default::default() },
            ..Default::default()
        };
        let json = serde_json::to_string(&p).unwrap();
        assert!(json.contains("db.example.com") && !json.contains("hunter2"), "{json}");
        assert_eq!(Saved::of(&t).key(), "app@db.example.com:3307");
        let t = Target { ssh: "deploy@bastion".into(), ..t };
        assert_eq!(Saved::of(&t).key(), "app@db.example.com:3307 via deploy@bastion");
    }

    /// Closing the guard's stdin (Dirigent dropping the tunnel, or dying) ends ssh, and the guard with it.
    #[cfg(unix)]
    #[test]
    fn the_guard_ends_ssh_when_its_stdin_closes() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Instant;
        let dir = std::env::temp_dir().join(format!("dirigent-guard-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("ssh");
        std::fs::write(&fake, "#!/bin/sh\necho $$ > \"$0.pid\"\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap_or_default());
        let mut guard = std::process::Command::new("sh")
            .args(["-c", GUARD, "sh", "-N"])
            .env("PATH", path)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let pid_file = dir.join("ssh.pid");
        let t = Instant::now();
        let pid = loop {
            match std::fs::read_to_string(&pid_file) {
                Ok(p) if p.ends_with('\n') => break p.trim().to_string(),
                _ if t.elapsed() < Duration::from_secs(5) => std::thread::sleep(Duration::from_millis(20)),
                _ => panic!("the fake ssh didn't start"),
            }
        };
        drop(guard.stdin.take());
        let t = Instant::now();
        while guard.try_wait().unwrap().is_none() {
            assert!(t.elapsed() < Duration::from_secs(5), "the guard outlived its stdin");
            std::thread::sleep(Duration::from_millis(20));
        }
        let alive = std::process::Command::new("kill").args(["-0", &pid]).status().unwrap().success();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!alive, "ssh outlived the guard");
    }

    #[test]
    fn ssh_destinations_are_not_options() {
        let a = ssh_args(" me@bastion ", 4000, "127.0.0.1", 3306).unwrap();
        assert_eq!(a[..3], ["-N", "-L", "127.0.0.1:4000:127.0.0.1:3306"]);
        assert_eq!(a[a.len() - 2..], ["--", "me@bastion"]);
        assert_eq!(ssh_args("b", 1, "::1", 3306).unwrap()[2], "127.0.0.1:1:[::1]:3306");
        for bad in ["-oProxyCommand=calc", "a b", ""] {
            assert!(ssh_args(bad, 1, "h", 1).is_err(), "{bad}");
        }
    }

    fn env(text: &str) -> HashMap<String, String> {
        let mut v = HashMap::new();
        parse_env(text, &mut v);
        v
    }

    #[test]
    fn env_values_unquote_and_expand() {
        let v = env(
            "# comment\nexport A=1\nB = 'x ${A}' \nC=\"a\\\"b ${A}\" # c\nD=plain # comment\nE=${A}${MISSING}2\n bad key=1",
        );
        assert_eq!(v["A"], "1");
        assert_eq!(v["B"], "x ${A}");
        assert_eq!(v["C"], "a\"b 1");
        assert_eq!(v["D"], "plain");
        assert_eq!(v["E"], "12");
        assert!(!v.contains_key("bad key"));
    }

    #[test]
    fn database_url_decodes_its_parts() {
        let t = parse_url("mysql://app:p%40ss%2Fw0rd@db.local:3307/shop?serverVersion=8.0&charset=utf8mb4").unwrap();
        assert_eq!((t.host.as_str(), t.port, t.user.as_str()), ("db.local", 3307, "app"));
        assert_eq!((t.pass.as_str(), t.db.as_str()), ("p@ss/w0rd", "shop"));
        // An unencoded @ in the password: the host comes after the last one.
        let t = parse_url("mariadb://root:a@b@127.0.0.1/x").unwrap();
        assert_eq!((t.pass.as_str(), t.host.as_str(), t.port), ("a@b", "127.0.0.1", 3306));
        assert_eq!(t.tls, Tls::Off, "local: no TLS unless asked");
        assert!(parse_url("mongodb://u:p@h/db").is_none());
        assert!(parse_url("mysql://u:p@h:port/db").is_none());
        // The password never shows in Debug (logs).
        assert!(!format!("{t:?}").contains("a@b"));
    }

    #[test]
    fn tls_follows_ssl_mode_else_the_host() {
        let tls = |u: &str| parse_url(u).unwrap().tls;
        assert_eq!(tls("mysql://u@db.example.com/x"), Tls::Verified);
        assert_eq!(tls("mysql://u@db.example.com/x?ssl-mode=DISABLED"), Tls::Off);
        assert_eq!(tls("mysql://u@db.example.com/x?charset=utf8&sslmode=required"), Tls::Unverified);
        assert_eq!(tls("mysql://u@127.0.0.1/x?ssl-mode=VERIFY_IDENTITY"), Tls::Verified);
        let v = env("DB_HOST=10.0.0.5\nDB_DATABASE=a");
        assert_eq!(from_vars(&v).unwrap().tls, Tls::Verified);
    }

    #[test]
    fn env_local_overrides_and_db_keys_work() {
        let mut v = env("DATABASE_URL=\"mysql://u:p@h/a\"");
        parse_env("DATABASE_URL=mysql://u:p@h/b", &mut v);
        assert_eq!(from_vars(&v).unwrap().db, "b");
        let v =
            env("DB_CONNECTION=mysql\nDB_HOST=127.0.0.1\nDB_PORT=3310\nDB_DATABASE=app\nDB_USERNAME=me\nDB_PASSWORD=");
        let t = from_vars(&v).unwrap();
        assert_eq!((t.port, t.db.as_str(), t.user.as_str(), t.pass.as_str()), (3310, "app", "me", ""));
        assert!(from_vars(&env("DB_CONNECTION=sqlsrv\nDB_HOST=h")).is_none());
        assert!(from_vars(&env("APP_ENV=dev")).is_none());
    }

    #[test]
    fn only_loopback_is_local() {
        assert!(is_local("localhost") && is_local("127.0.0.1") && is_local("127.0.0.2") && is_local("[::1]"));
        assert!(!is_local("db") && !is_local("10.0.0.5") && !is_local("db.example.com"));
    }

    #[test]
    fn prompt_has_the_statement_and_a_table() {
        let p = Page {
            columns: vec!["id".into(), "note".into()],
            numeric: vec![true, false],
            rows: vec![vec![Some("1".into()), Some("a|b".into())], vec![Some("2".into()), None]],
            more: false,
            note: None,
        };
        let text = prompt(Kind::MySql, "shop", " SELECT 1 ", &Ok(p));
        assert!(text.starts_with("A query against the MySQL database `shop`:\n\n```sql\nSELECT 1\n```"));
        assert!(text.contains("Result (2 rows):\n\n| id | note |\n| --- | --- |\n| 1 | a\\|b |\n| 2 | NULL |\n"));
        assert!(prompt(Kind::MySql, "", "x", &Err("boom".into())).ends_with("It failed: boom\n"));
    }

    #[test]
    fn the_statement_at_the_cursor() {
        // `|` marks the cursor.
        let at = |s: &str| {
            let cursor = s.find('|').unwrap();
            let sql = s.replacen('|', "", 1);
            statement_at(Kind::MySql, &sql, cursor).map(|r| sql[r].to_string())
        };
        let is = |s: &str, want: &str| assert_eq!(at(s).as_deref(), Some(want), "{s}");
        is("SELECT 1|", "SELECT 1");
        is("SELECT |1; SELECT 2;", "SELECT 1");
        is("SELECT 1; SEL|ECT 2;", "SELECT 2");
        is("SELECT 1;|\nSELECT 2", "SELECT 1");
        is("SELECT 1; |\nSELECT 2", "SELECT 1");
        is("SELECT 1;\n|\nSELECT 2", "SELECT 2");
        is("SELECT 1;\n\n|", "SELECT 1");
        is("SELECT 1; -- d|one", "SELECT 1");
        is("SELECT ';|', \"a;\", `b;` FROM t; SELECT 2", "SELECT ';', \"a;\", `b;` FROM t");
        is(r"SELECT 'it\'s; ok', 'a'';b'|; SELECT 2", r"SELECT 'it\'s; ok', 'a'';b'");
        is("-- one; two\n# three;\n/* four; */ SELECT| 1", "SELECT 1");
        is("SELECT 1 -- a;b\n + 2|; SELECT 3", "SELECT 1 -- a;b\n + 2");
        is("SELECT 3--1; SELECT 2|", "SELECT 2");
        is("SELECT 'č;ě' |; SELECT 2", "SELECT 'č;ě'");
        is("SELECT 'open; |", "SELECT 'open;");
        is(r"SELECT 'x\|", r"SELECT 'x\");
        is("SELECT 1 /* open; |", "SELECT 1 /* open;");
        for none in ["|", " ;|; ", "-- only|", "/* x; */|"] {
            assert_eq!(at(none), None, "{none}");
        }
    }

    #[test]
    fn a_view_sorts_and_filters_on_the_server() {
        let v = View { sort: Some(("b`c".into(), true)), filter: r"it's 5%\".into() };
        let key = ["id".to_string(), "b`c".to_string()];
        assert_eq!(
            page_sql(Kind::MySql, "s", "t", &key, &v, &["id".into(), "name".into()], 0),
            "SELECT * FROM `s`.`t` WHERE LOCATE('it''s 5%\\\\', CONVERT(`id` USING utf8mb4)) > 0 OR \
             LOCATE('it''s 5%\\\\', CONVERT(`name` USING utf8mb4)) > 0 ORDER BY `b``c` DESC, `id` LIMIT 201 OFFSET 0"
        );
        assert!(page_sql(Kind::MySql, "s", "t", &[], &v, &[], 0).contains(" WHERE FALSE ORDER BY `b``c` DESC LIMIT"));
    }

    #[test]
    fn rows_sort_by_value() {
        let page = |numeric, cells: &[Option<&str>]| Page {
            columns: vec!["c".into()],
            numeric: vec![numeric],
            rows: cells.iter().map(|c| vec![c.map(String::from)]).collect(),
            more: false,
            note: None,
        };
        let p = page(true, &[Some("10"), None, Some("9"), Some("-1.5"), Some("9")]);
        assert_eq!(sorted(&p, 0, false), [1, 3, 2, 4, 0]);
        assert_eq!(sorted(&p, 0, true), [0, 2, 4, 3, 1], "equal rows keep their order");
        let big = page(true, &[Some("9007199254740993"), Some("9007199254740992")]);
        assert_eq!(sorted(&big, 0, false), [1, 0], "beyond what a float tells apart");
        assert_eq!(sorted(&page(false, &[Some("b"), Some("C"), Some("a")]), 0, false), [2, 0, 1]);
    }

    #[test]
    fn long_cells_say_they_are_cut() {
        let v = |n: usize| mysql::Value::Bytes("č".repeat(n).into_bytes());
        assert_eq!(cut_at(&cell(v(SHORT_CELL), false, SHORT_CELL).unwrap()), None);
        assert_eq!(cut_at(&cell(v(SHORT_CELL + 1), false, SHORT_CELL).unwrap()), Some(SHORT_CELL));
        assert_eq!(cut_at("so…"), None);
        assert_eq!(one_line("a\r\nbcd", 4), "a ↵ b…");
    }

    /// Reads, in a table of its own (`dirigent_view_probe`) it creates and drops.
    #[test]
    #[ignore = "needs a server in DIRIGENT_TEST_DB"]
    fn live_a_table_sorts_and_filters() {
        let t = parse_url(&std::env::var("DIRIGENT_TEST_DB").unwrap()).unwrap();
        let mut admin = test_admin(&t);
        admin.query_drop("DROP TABLE IF EXISTS dirigent_view_probe").unwrap();
        admin
            .query_drop(
                "CREATE TABLE dirigent_view_probe (id INT PRIMARY KEY, name TEXT, at DATE, raw BLOB, doc JSON, \
                 g GEOMETRY)",
            )
            .unwrap();
        let long = "x".repeat(5000);
        admin
            .query_drop(format!(
                "INSERT INTO dirigent_view_probe (id, name, at, raw, doc) VALUES (1, '50% off', '2026-01-02', 'Zed', \
                 '{{\"k\": \"Needle\"}}'), (2, 'it''s\nČeský', NULL, NULL, NULL), (3, '{long}', NULL, NULL, NULL)"
            ))
            .unwrap();
        let mut c = connect(&t, None).unwrap();
        let mut ids = |sort: Option<(&str, bool)>, filter: &str| -> Vec<String> {
            let view = View { sort: sort.map(|(c, d)| (c.to_string(), d)), filter: filter.into() };
            let p = c.page(&t.db, "dirigent_view_probe", &view, 0, &mut String::new()).unwrap();
            p.rows.into_iter().map(|r| r[0].clone().unwrap()).collect()
        };
        assert_eq!(ids(None, ""), ["1", "2", "3"]);
        assert_eq!(ids(Some(("id", true)), ""), ["3", "2", "1"]);
        assert_eq!(ids(Some(("name", false)), ""), ["1", "2", "3"]);
        assert_eq!(ids(None, "%"), ["1"], "not a wildcard");
        assert_eq!(ids(None, "IT'S"), ["2"]);
        assert_eq!(ids(None, "český"), ["2"]);
        assert_eq!(ids(None, "2026-01"), ["1"]);
        assert_eq!(ids(None, "needle"), ["1"], "in JSON");
        assert!(ids(None, "zed").is_empty(), "not in a BLOB");
        let p = c.page(&t.db, "dirigent_view_probe", &View::default(), 0, &mut String::new()).unwrap();
        assert_eq!(p.rows[2][1].as_ref().unwrap(), &long, "the whole text");
        admin.query_drop("DROP TABLE dirigent_view_probe").unwrap();
    }

    /// Only reads.
    #[test]
    #[ignore = "needs a server in DIRIGENT_TEST_DB"]
    fn live_a_running_query_is_cancelled() {
        let t = parse_url(&std::env::var("DIRIGENT_TEST_DB").unwrap()).unwrap();
        let mut c = connect(&t, None).unwrap();
        let stop = c.stop.clone();
        // Sorting 10 million rows, and a SLEEP (killed, it returns a row instead of an error).
        let d = "(SELECT 0 n UNION SELECT 1 UNION SELECT 2 UNION SELECT 3 UNION SELECT 4 UNION SELECT 5 UNION SELECT 6 \
                 UNION SELECT 7 UNION SELECT 8 UNION SELECT 9)";
        let from: Vec<String> = (0..8).map(|i| format!("{d} t{i}")).collect();
        for sql in ["SELECT SLEEP(12)".to_string(), format!("SELECT SUM(RAND()) x FROM {}", from.join(", "))] {
            c.job = Job::default();
            let (stop, job) = (stop.clone(), c.job.clone());
            let cancel = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(500));
                stop.cancel(&job)
            });
            let started = std::time::Instant::now();
            assert_eq!(c.query("", &sql), Err(CANCELLED.to_string()));
            assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
            cancel.join().unwrap().unwrap();
            // The next one runs, and the row limit around typed statements is gone again.
            c.job = Job::default();
            assert_eq!(c.query("", "SELECT 1").unwrap().rows.len(), 1);
            let limit: Option<u64> = c.conn.query_first("SELECT @@sql_select_limit").unwrap();
            assert!(limit.unwrap() > 1 << 31, "{limit:?}");
        }
        // Another job's cancel leaves this one alone; a job cancelled before its turn never starts.
        let old = Job::default();
        stop.cancel(&old).unwrap();
        assert!(c.query("", "SELECT 1").is_ok());
        c.job = old;
        assert_eq!(c.query("", "SELECT 1"), Err(CANCELLED.to_string()));
    }

    #[test]
    fn connections_keep_every_one_used() {
        let at = |host: &str, db: &str, tls| Saved { host: host.into(), db: db.into(), tls, ..Default::default() };
        let (a, b) = (at("a", "x", Tls::Off), at("b", "x", Tls::Off));
        let hosts = |c: &Connections| c.iter().map(|s| format!("{}/{}", s.host, s.db)).collect::<Vec<_>>().join(" ");
        // What an older version saved.
        let old = format!(r#"{{"root": "/p", "db": {}}}"#, serde_json::to_string(&a).unwrap());
        let mut c = serde_json::from_str::<crate::projects::Project>(&old).unwrap().dbs;
        assert_eq!(c.last, Some(a.clone()));
        c.used(Some(b.clone()));
        c.used(Some(b.clone()));
        assert_eq!((hosts(&c).as_str(), &c.last), ("b/x a/x", &Some(b.clone())));
        c.used(None);
        assert_eq!((hosts(&c).as_str(), &c.last), ("b/x a/x", &None), ".env's drops none");
        c.used(Some(at("a", "x", Tls::Verified)));
        assert_eq!(hosts(&c), "a/x b/x", "other TLS settings: the same connection");
        c.used(Some(at("a", "y", Tls::Off)));
        assert_eq!(hosts(&c), "a/y a/x b/x", "another database: another one");
        c.forget(&b);
        c.forget(&at("a", "y", Tls::Off));
        assert_eq!((hosts(&c).as_str(), &c.last), ("a/x", &None));
        let p = crate::projects::Project { dbs: c, ..Default::default() };
        let back: crate::projects::Project = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!(back, p);
    }

    #[test]
    fn passwords_go_to_the_keyring_once() {
        let key = |host: &str| Saved { host: host.into(), user: "u".into(), port: 1, ..Default::default() }.key();
        assert!(unsaved_password(None, &key("a"), "typed"));
        assert!(!unsaved_password(Some(&key("a")), &key("a"), "p"), "it's there");
        assert!(unsaved_password(Some(&key("db")), &key("shop-db-1"), "p"), "saved as `db`, now under its container");
        assert!(!unsaved_password(None, &key("a"), ""));
        let at = |host: &str| crate::projects::Project {
            dbs: Connections {
                others: vec![Saved { host: host.into(), user: "u".into(), port: 1, ..Default::default() }],
                ..Default::default()
            },
            ..Default::default()
        };
        let projects = crate::projects::Projects(vec![at("a"), at("b")]);
        assert!(projects.db_key_used(&key("b")) && !projects.db_key_used(&key("c")));
    }

    #[test]
    fn sql_history_keeps_each_statement_once() {
        let mut s = Sql::default();
        for q in ["SELECT 1;", "SELECT 2", " SELECT 1 ", "", " ; "] {
            s.push(q);
        }
        assert_eq!(s.history, ["SELECT 1", "SELECT 2"]);
        for q in [
            "CREATE USER a IDENTIFIED BY 'x'",
            "set password = 'x'",
            "SELECT PASSWORD('x')",
            "ALTER ROLE a WITH PASSWORD 'x'",
            "CREATE USER a PASSWORD\n$$x$$",
            "CHANGE MASTER TO MASTER_PASSWORD='x'",
            "CREATE USER a ENCRYPTED PASSWORD E'x'",
            "CREATE SUBSCRIPTION s CONNECTION 'host=h password=x' PUBLICATION p",
            "SELECT * FROM dblink('postgresql://u:x@h/db', 'SELECT 1')",
        ] {
            s.push(q);
            s.set_draft(q);
        }
        assert_eq!((s.history.len(), s.draft.as_str()), (2, ""), "no passwords in the state file");
        s.set_draft("SELECT 'https://a.b/c', 'x@y.z:1'");
        assert!(!s.draft.is_empty());
        s.set_draft("SELECT ';' ;");
        assert_eq!(s.draft, "SELECT ';' ;", "a draft stays as typed");
        (0..99).for_each(|i| s.push(&format!("SELECT {i}")));
        assert_eq!((s.history.len(), s.history[0].as_str()), (Sql::KEPT, "SELECT 98"));
    }

    /// A connection that can write, to the test server.
    fn test_admin(t: &Target) -> mysql::Conn {
        let opts = mysql::OptsBuilder::new()
            .ip_or_hostname(Some(t.host.clone()))
            .tcp_port(t.port)
            .user(Some(t.user.clone()))
            .pass(Some(t.pass.clone()))
            .db_name(Some(t.db.clone()));
        mysql::Conn::new(opts).unwrap()
    }

    #[test]
    fn hidden_sql_is_refused() {
        for sql in ["EXECUTE s", "execute/**/immediate 'x'", "SET STATEMENT a = 1 FOR EXECUTE s", "/*!EXECUTE s*/"] {
            assert!(runs_hidden_sql(sql), "{sql}");
        }
        for sql in ["", "SELECT 1 AS execute", "(SELECT 1)", "SET @a = 1", "SELECT /*! SQL_NO_CACHE */ 1", "CALL p()"] {
            assert!(!runs_hidden_sql(sql), "{sql}");
        }
    }

    /// Against a throwaway server (its user has to be able to write): creates and drops the table
    /// `dirigent_ro_probe`. Run like `live_a_query_stops_at_the_row_limit`.
    #[test]
    #[ignore = "needs a server in DIRIGENT_TEST_DB"]
    fn live_typed_statements_cant_write() {
        let t = parse_url(&std::env::var("DIRIGENT_TEST_DB").unwrap()).unwrap();
        let mut admin = test_admin(&t);
        admin.query_drop("DROP TABLE IF EXISTS dirigent_ro_probe").unwrap();
        admin.query_drop("CREATE TABLE dirigent_ro_probe (id INT) ENGINE=InnoDB").unwrap();
        admin.query_drop("INSERT INTO dirigent_ro_probe VALUES (1), (2)").unwrap();

        const DELETE: &str = "DELETE FROM dirigent_ro_probe";
        let hidden = format!(r"SELECT '\'; COMMIT; START TRANSACTION READ WRITE; {DELETE}; COMMIT; -- '");
        let ansi = format!(r#"SELECT 1 AS "a\"; COMMIT; START TRANSACTION READ WRITE; {DELETE}; COMMIT; -- ""#);
        let block = format!("'BEGIN NOT ATOMIC COMMIT; START TRANSACTION READ WRITE; {DELETE}; COMMIT; END'");
        let scripts: &[&[&str]] = &[
            &[DELETE],
            &["SET SESSION TRANSACTION READ WRITE", DELETE],
            &["SET TRANSACTION READ WRITE", DELETE],
            &["START TRANSACTION READ WRITE", DELETE, "COMMIT"],
            // In this mode a backslash escapes nothing in "…".
            &["SET SESSION sql_mode = 'ANSI_QUOTES'", &ansi],
            // Comments for the server.
            &["SELECT 1 --\x0b '\n; COMMIT; START TRANSACTION READ WRITE; DELETE FROM dirigent_ro_probe; COMMIT; -- '"],
            &["SET autocommit = 0", "SET SESSION TRANSACTION READ WRITE", DELETE, "COMMIT"],
            &["COMMIT; START TRANSACTION READ WRITE; DELETE FROM dirigent_ro_probe; COMMIT"],
            &["SELECT 1 /*M! ; COMMIT; START TRANSACTION READ WRITE; DELETE FROM dirigent_ro_probe; COMMIT */"],
            &["SET SESSION sql_mode = 'NO_BACKSLASH_ESCAPES'", &hidden],
            &[&format!("EXECUTE IMMEDIATE {block}")],
            &[&format!("/* x */ execute/**/immediate {block}")],
            &[&format!("SET STATEMENT max_statement_time = 5 FOR EXECUTE IMMEDIATE {block}")],
            &[&format!("/*!EXECUTE IMMEDIATE {block} */")],
            &[&format!("/*M!100000 EXECUTE*/ IMMEDIATE {block}")],
            &[&format!("PREPARE s FROM {block}"), "EXECUTE s"],
            &["DROP TABLE dirigent_ro_probe"],
            &["TRUNCATE dirigent_ro_probe"],
        ];
        for script in scripts {
            let mut c = connect(&t, None).unwrap();
            let results: Vec<_> = script.iter().map(|sql| c.query(&t.db, sql).map(|p| p.rows.len())).collect();
            let left: Option<u32> = admin.query_first("SELECT COUNT(*) FROM dirigent_ro_probe").unwrap();
            assert_eq!(left, Some(2), "{script:?} wrote: {results:?}");
            if let Some(i) = script.iter().position(|s| *s == DELETE) {
                assert!(results[i].is_err(), "{script:?}: {results:?}");
            }
            // The connection still reads.
            assert_eq!(c.query(&t.db, "SELECT id FROM dirigent_ro_probe").unwrap().rows.len(), 2, "{script:?}");
        }
        // MariaDB runs this function while it only prepares the statement.
        admin.query_drop("DROP FUNCTION IF EXISTS dirigent_ro_fn").unwrap();
        let _ = admin.query_drop("SET GLOBAL log_bin_trust_function_creators = 1");
        admin
            .query_drop(
                "CREATE FUNCTION dirigent_ro_fn() RETURNS INT BEGIN INSERT INTO dirigent_ro_probe VALUES (3); \
                 RETURN 1; END",
            )
            .unwrap();
        let mut c = connect(&t, None).unwrap();
        c.query(&t.db, "SET SESSION TRANSACTION READ WRITE").unwrap();
        assert!(c.query(&t.db, "SELECT ROUND(1.555, dirigent_ro_fn())").is_err());
        let left: Option<u32> = admin.query_first("SELECT COUNT(*) FROM dirigent_ro_probe").unwrap();
        assert_eq!(left, Some(2));
        admin.query_drop("DROP FUNCTION dirigent_ro_fn").unwrap();
        // A locked table: the time limit, and the connection stays.
        admin.query_drop("LOCK TABLES dirigent_ro_probe WRITE").unwrap();
        let started = std::time::Instant::now();
        assert!(c.query(&t.db, "SELECT * FROM dirigent_ro_probe").is_err());
        assert!(!c.lost() && started.elapsed() < Duration::from_secs(TIMEOUT + 4), "{:?}", started.elapsed());
        admin.query_drop("UNLOCK TABLES").unwrap();
        assert_eq!(c.query(&t.db, "SELECT * FROM dirigent_ro_probe").unwrap().rows.len(), 2);
        admin.query_drop("DROP TABLE dirigent_ro_probe").unwrap();
    }

    #[test]
    fn writes_without_a_where_are_pointed_out() {
        for sql in [
            "UPDATE t SET a = 1",
            "delete from t",
            "TRUNCATE t",
            "DROP TABLE t",
            "DELETE FROM t -- WHERE id = 5",
            "DELETE FROM t /* where */ LIMIT 1",
            "UPDATE t SET note = 'where'",
            "UPDATE t SET a = (SELECT b FROM u WHERE u.id = 1)",
            "WITH c AS (SELECT 1 WHERE 1) DELETE FROM t",
            "SET STATEMENT max_statement_time = 1 FOR DELETE FROM t",
        ] {
            assert!(write_warning(Kind::MySql, sql).is_some(), "{sql}");
        }
        for sql in [
            "",
            "UPDATE t SET a = 1 WHERE id = 2",
            "DELETE FROM t\nwhere(id = 2)",
            "DELETE FROM `t` WHERE a = '('",
            "INSERT INTO t VALUES (1)",
        ] {
            assert!(write_warning(Kind::MySql, sql).is_none(), "{sql}");
        }
    }

    #[test]
    fn only_known_reads_run_without_a_confirmation() {
        for sql in [
            "",
            "SELECT 1",
            "SELECT * FROM `outfile` WHERE a = 'into outfile'",
            "SELECT outfile_id FROM outfile_log",
            "select REPLACE(a, 'x', 'y') from t",
            "(SELECT 1) UNION (SELECT 2)",
            "WITH c AS (SELECT 1) SELECT * FROM c",
            "SHOW MASTER STATUS",
            "EXPLAIN DELETE FROM t",
            "ANALYZE FORMAT=JSON SELECT 1",
            "SET @a = 1",
            "SET NAMES utf8mb4",
            "SET SESSION sql_mode = DEFAULT",
            "START TRANSACTION READ WRITE",
            "BEGIN",
            "USE shop",
        ] {
            assert!(only_reads(sql), "{sql}");
        }
        for sql in [
            "SET GLOBAL max_connections = 5",
            "SET @a = 1, @@global.max_connections = 5",
            "SET @@`GLOBAL`.max_connections = 5",
            "SET PERSIST max_connections = 5",
            "SET PASSWORD = 'x'",
            "SET /* x */ DEFAULT ROLE a TO b",
            "SET STATEMENT max_statement_time = 1 FOR FLUSH LOGS",
            "SET @a = 1 /*!80000 , GLOBAL max_connections = 5 */",
            "FLUSH LOGS",
            "RESET MASTER",
            "PURGE BINARY LOGS TO 'x'",
            "KILL 5",
            "SHUTDOWN",
            "START SLAVE",
            "BEGIN NOT ATOMIC FLUSH LOGS",
            "SELECT 1 INTO OUTFILE '/tmp/x'",
            r#"SELECT 1 AS "a\" INTO OUTFILE '/tmp/x' -- ""#,
            "(SELECT 1 INTO DUMPFILE '/tmp/x')",
            "ANALYZE TABLE t",
            "ANALYZE LOCAL TABLE t",
            "CALL p()",
            "NEW THING",
        ] {
            assert!(!only_reads(sql), "{sql}");
        }
        assert!(
            write_warning(Kind::MySql, "RESET MASTER").is_some()
                && write_warning(Kind::MySql, "RESET QUERY CACHE").is_none()
        );
    }

    /// Name, whether a view, source.
    struct Known(Vec<(&'static str, bool, Option<&'static str>)>);

    impl Catalog for Known {
        fn named(&mut self, text: &str) -> Result<Vec<Named>, String> {
            let named = self.0.iter().filter(|(n, ..)| text.contains(&n.to_lowercase()));
            Ok(named.map(|(n, view, _)| Named { id: n.to_string(), name: n.to_string(), view: *view }).collect())
        }

        fn sources(&mut self, of: &[Named]) -> Result<Vec<(bool, Option<String>)>, String> {
            let of = self.0.iter().filter(|(n, ..)| of.iter().any(|o| o.id == *n));
            Ok(of.map(|(_, view, t)| (*view, t.map(|t| without(Kind::Postgres, t, &[])))).collect())
        }
    }

    #[test]
    fn effects_hidden_in_functions_and_views_are_found() {
        let mut all = Known(vec![
            ("Next Id", false, Some("begin return nextval('s'); end")),
            ("wraps", false, Some("select \"Next Id\"()")),
            ("v", true, Some("SELECT s.wraps() AS id")),
            ("loops", false, Some("select loops(1)")),
            (
                "harmless",
                false,
                Some("begin -- on a copy of the row\n if a is distinct from 'b' then return 1; end if; end"),
            ),
            ("copies", true, Some("SELECT copy, copy_number FROM t WHERE status IS DISTINCT FROM 'lost'")),
            ("exports", false, Some("begin execute format('COPY t TO %L', path); end")),
            ("lines", false, Some("begin COPY (SELECT 1)\nTO\n'/tmp/x'; end")),
            ("python", false, None),
        ]);
        let mut risky = |sql: &str| hides(&code(Kind::Postgres, sql, false), source_outside, &mut all).unwrap();
        for sql in [
            "SELECT \"Next Id\"()",
            "SELECT WRAPS ( )",
            "SELECT wraps/* x */()",
            "TABLE v",
            "SELECT 1 FROM x.\"v\"",
            "SELECT exports('f')",
            "SELECT lines()",
            "SELECT python(1)",
        ] {
            assert!(risky(sql), "{sql}");
        }
        for sql in [
            "SELECT 1",
            "SELECT loops(2)",
            "SELECT harmless(1) FROM copies",
            "SELECT wraps FROM t",
            "SELECT 'v', 'wraps()', $$ wraps() $$ -- wraps()",
            "SELECT vv, v_1 FROM ž",
            "SELECT xwraps()",
        ] {
            assert!(!risky(sql), "{sql}");
        }
    }

    #[test]
    fn a_copy_in_a_function_is_told_from_the_word() {
        for source in [
            "begin copy (select string_agg(x::text, ';') from t) to '/tmp/x'; end",
            "begin copy (select 1) to e'/tmp/x'; end",
            "begin copy (select 'ž;')to'/tmp/x'; end",
            "begin copy t from program 'id'; end",
            r"begin execute e'\n  copy (select 1) to ' || quote_literal(p); end",
            "begin execute '/* x */ copy (select 1) to ' || quote_literal(p); end",
            "begin execute format('copy t to %l', p); end",
            "begin execute format('copy %1$i to %2$l', t, p); end",
            "begin execute format('copy %i to %s', t, quote_literal(p)); end",
            "begin execute 'copy ' || quote_ident(t) || ' to ' || quote_literal(p); end",
            "begin execute 'copy t to ''' || p || ''''; end",
            "begin copy (select g(a := 1)) to '/tmp/x'; end",
            "begin copy s.\"t t\" (a, b) from '/tmp/x'; end",
            "begin execute $q$copy t to '/tmp/x'$q$; end",
        ] {
            assert!(source_outside(source, false), "{source}");
        }
        for source in [
            "begin raise notice 'copy from % done', 1; end",
            "select format('copy of %s to %s', 'a', 'b')",
            "declare a int; copy text := substring('ab12' from '[0-9]+'); begin return copy; end",
            "declare a int; copy text; begin select 'x' into copy; end",
            "begin return trim('copy' from 'x'); end",
            "select case when lang = 'en' then copy else copy_cs end from banners",
            "select case when lang = 'cs' then copy_cs else copy end from banners",
            "select 'open the link, then copy the code to the form'",
            "select 'sign in; copy the key to your .env'",
            "select 'copy the code to ' || place",
            "declare a int; copy text default substring('ab12' from '[0-9]+'); begin return copy; end",
            "begin copy = substring('ab12' from '[0-9]+'); return copy; end",
            "begin copy",
            "begin copy (select ž",
        ] {
            assert!(!source_outside(source, false), "{source}");
        }
        assert!(code(Kind::Postgres, "DO $$ BEGIN PERFORM f(); END $$", false).contains("f()"));
        assert!(code(Kind::MySql, "SELECT * FROM \"v\"", true).contains("\"v\""));
    }

    #[test]
    fn a_mysql_source_is_risky_by_what_it_does() {
        for source in [
            "begin set @@global.x = 1; return 1; end",
            "begin set @a = 1, global x = 2; end",
            "begin if a then set persist x = 1; end if; end",
            "begin select 1 into outfile '/tmp/x'; end",
            "begin kill 5; end",
            "begin declare continue handler for not found set global x = 1; end",
            "begin declare exit handler for 1062 set\tglobal x = 1; end",
            "begin repeat set global x = 1; until 1 end repeat; end",
            "begin set @a = 1, @@global . x = 2; end",
        ] {
            assert!(mysql_source_outside(source, false), "{source}");
        }
        for source in [
            "return (select password from users)",
            "return (select v from settings where scope = 'global')",
            "return @@global.max_connections",
            "begin set m = least(100, @@global.max_connections); return m; end",
            "begin set password_hash = sha2(p, 256); return 1; end",
            "begin update t set global = 1; end",
            "begin set a = @@global.max_connections; return a; end",
            "return (select `global`, kill_count from flags where note = '; kill 5')",
        ] {
            assert!(!mysql_source_outside(source, false), "{source}");
        }
        assert!(!mysql_source_outside("select 'x' as `global`", true));
        assert!(mentions("begin call setg; end", "setg", true) && mentions("call `d`.`setg`;", "setg", true));
        assert!(mentions("call lib . setg;", "setg", true));
        assert!(!mentions("select recall setg", "setg", true) && !mentions("select setg", "setg", true));
    }

    #[test]
    fn what_the_server_commits_itself() {
        for sql in [
            "DROP TABLE t",
            "/* x */ CREATE TABLE t (a INT)",
            "SET PASSWORD FOR u = 'x'",
            "TRUNCATE t",
            "FLUSH LOGS",
            "SET GLOBAL a = 1",
            "SET GLOBAL sql_mode = REPLACE(@@GLOBAL.sql_mode, 'x', '')",
            "WITH c AS (SELECT 1) SELECT REPLACE(a, 'x', '') FROM c INTO OUTFILE '/tmp/x'",
        ] {
            assert!(commits_itself(Kind::MySql, sql), "{sql}");
        }
        for sql in ["CREATE TEMPORARY TABLE t (a INT)", "SET @a = 1", "UPDATE t SET a = 1", "CALL p()"] {
            assert!(!commits_itself(Kind::MySql, sql), "{sql}");
        }
        assert!(undo_hint(Kind::MySql, "CALL p()").contains("procedure"));
    }

    /// In functions and views of its own (`dirigent_hidden_…`) it creates and drops.
    #[test]
    #[ignore = "needs a server in DIRIGENT_TEST_DB"]
    fn live_effects_hidden_in_functions_ask() {
        let t = parse_url(&std::env::var("DIRIGENT_TEST_DB").unwrap()).unwrap();
        let mut admin = test_admin(&t);
        let drop = [
            "DROP VIEW IF EXISTS dirigent_hidden_v",
            "DROP VIEW IF EXISTS dirigent_hidden_plain_v",
            "DROP VIEW IF EXISTS dirigent_hidden_global",
            "DROP FUNCTION IF EXISTS dirigent_hidden_f",
            "DROP FUNCTION IF EXISTS dirigent_hidden_call",
            "DROP PROCEDURE IF EXISTS dirigent_hidden_p",
            "DROP FUNCTION IF EXISTS dirigent_hidden_plain",
        ];
        let create = [
            "CREATE FUNCTION dirigent_hidden_f() RETURNS INT READS SQL DATA \
             BEGIN SET GLOBAL max_connect_errors = 4321; RETURN 1; END",
            "CREATE FUNCTION dirigent_hidden_plain() RETURNS INT DETERMINISTIC RETURN 2",
            "CREATE PROCEDURE dirigent_hidden_p() READS SQL DATA SET GLOBAL max_connect_errors = 4321",
            "CREATE FUNCTION dirigent_hidden_call() RETURNS INT READS SQL DATA \
             BEGIN CALL dirigent_hidden_p; RETURN 1; END",
            "CREATE VIEW dirigent_hidden_global AS SELECT 2 AS `global`, 'global kill' AS what",
            "CREATE VIEW dirigent_hidden_v AS SELECT dirigent_hidden_f() AS a",
            "CREATE VIEW dirigent_hidden_plain_v AS SELECT dirigent_hidden_plain() AS a",
        ];
        for sql in drop.iter().chain(&create) {
            admin.query_drop(sql).unwrap();
        }
        let mut c = connect(&t, None).unwrap();
        for sql in ["SELECT dirigent_hidden_f()", "SELECT dirigent_hidden_call()", "SELECT * FROM dirigent_hidden_v"] {
            assert_eq!(c.query(&t.db, sql), Err(WRITES.to_string()), "{sql}");
        }
        let mut sql = String::new();
        let view = View::default();
        assert_eq!(c.page(&t.db, "dirigent_hidden_v", &view, 0, &mut sql), Err(RISKY_VIEW.to_string()));
        let global = |admin: &mut mysql::Conn| -> u64 {
            admin.query_first("SELECT @@global.max_connect_errors").unwrap().unwrap()
        };
        let before = global(&mut admin);
        assert_ne!(before, 4321);
        for sql in [
            "SELECT dirigent_hidden_plain(), 'dirigent_hidden_f()', \"dirigent_hidden_f()\"",
            "SELECT * FROM dirigent_hidden_plain_v",
            "SELECT * FROM dirigent_hidden_global",
            "SELECT 2 AS a, \"😀\" AS b -- 😀",
        ] {
            assert_eq!(c.query(&t.db, sql).unwrap().rows[0][0].as_deref(), Some("2"), "{sql}");
        }
        c.conn.query_drop("SET SESSION sql_mode = 'ANSI_QUOTES'").unwrap();
        assert_eq!(c.query(&t.db, "SELECT * FROM \"dirigent_hidden_v\""), Err(WRITES.to_string()));
        c.conn.query_drop("SET SESSION sql_mode = DEFAULT").unwrap();
        assert_eq!(c.page(&t.db, "dirigent_hidden_plain_v", &view, 0, &mut sql).unwrap().rows.len(), 1);
        // Confirmed, it runs: the effect is a real one.
        c.write(&t.db, "SELECT dirigent_hidden_f()").unwrap();
        assert_eq!(global(&mut admin), 4321);
        c.finish(&c.job.clone(), false).unwrap(); // or the DROPs wait for its locks
        admin.query_drop(format!("SET GLOBAL max_connect_errors = {before}")).unwrap();
        for sql in drop {
            admin.query_drop(sql).unwrap();
        }
    }

    /// In a table of its own (`dirigent_write_probe`) it creates and drops.
    #[test]
    #[ignore = "needs a server in DIRIGENT_TEST_DB"]
    fn live_confirmed_writes() {
        let t = parse_url(&std::env::var("DIRIGENT_TEST_DB").unwrap()).unwrap();
        let mut admin = test_admin(&t);
        admin.query_drop("DROP TABLE IF EXISTS dirigent_write_probe").unwrap();
        let mut c = connect(&t, None).unwrap();
        let count = |admin: &mut mysql::Conn, what: &str| -> u32 {
            admin.query_first(format!("SELECT COUNT(*) FROM dirigent_write_probe WHERE {what}")).unwrap().unwrap()
        };
        // Runs it and commits: how many rows changed.
        fn commit(c: &mut Client, db: &str, sql: &str) -> Result<String, String> {
            let p = c.write(db, sql)?;
            let job = c.job.clone();
            assert!(c.waits(&job), "{sql}");
            c.finish(&job, true)?;
            Ok(p.rows[0][0].clone().unwrap())
        }
        let create = "CREATE TABLE dirigent_write_probe (id INT PRIMARY KEY, n INT) ENGINE=InnoDB";
        // The server says which statements write, and which it commits at once.
        assert_eq!(c.query(&t.db, create), Err(WRITES.to_string()));
        assert!(is_committed(&c.write(&t.db, create).unwrap()));
        assert!(!c.waits(&c.job.clone()));
        let insert = "INSERT INTO dirigent_write_probe VALUES (1, 1), (2, 1), (3, 5)";
        assert_eq!(c.query(&t.db, insert), Err(WRITES.to_string()));
        assert_eq!(count(&mut admin, "1"), 0, "asking changes nothing");
        // Rolled back, and nothing seen from outside before the decision.
        assert_eq!(c.write(&t.db, insert).unwrap().rows, [[Some("3".to_string())]]);
        assert_eq!(count(&mut admin, "1"), 0);
        let job = c.job.clone();
        c.finish(&job, false).unwrap();
        assert!(c.finish(&job, true).is_err(), "too late");
        assert_eq!(count(&mut admin, "1"), 0);
        assert_eq!(commit(&mut c, &t.db, insert).unwrap(), "3");
        assert_eq!(count(&mut admin, "1"), 3);
        // Any other statement rolls a waiting one back instead of committing it; so does the next write.
        c.write(&t.db, "DELETE FROM dirigent_write_probe").unwrap();
        assert_eq!(c.tables(&t.db).unwrap().iter().filter(|t| t.name == "dirigent_write_probe").count(), 1);
        assert!(c.waits(&c.job.clone()), "browsing doesn't");
        assert_eq!(c.query(&t.db, "SELECT * FROM dirigent_write_probe").unwrap().rows.len(), 3);
        assert!(!c.waits(&c.job.clone()));
        let old = c.job.clone();
        c.write(&t.db, "DELETE FROM dirigent_write_probe").unwrap();
        c.job = Job::default();
        c.write(&t.db, "UPDATE dirigent_write_probe SET n = 8 WHERE id = 1").unwrap();
        c.finish(&old, false).unwrap();
        let job = c.job.clone();
        assert!(c.waits(&job), "an old view's rollback isn't for this one");
        c.finish(&job, true).unwrap();
        assert_eq!((count(&mut admin, "1"), count(&mut admin, "n = 8")), (3, 1));
        commit(&mut c, &t.db, "UPDATE dirigent_write_probe SET n = 1 WHERE id = 1").unwrap();
        // A lost connection (Disconnect) doesn't commit.
        let mut gone = connect(&t, None).unwrap();
        gone.write(&t.db, "DELETE FROM dirigent_write_probe").unwrap();
        drop(gone);
        assert_eq!(count(&mut admin, "1"), 3);
        // Variables of earlier statements are there: it's the same session.
        c.query(&t.db, "SET @n = 1").unwrap();
        let update = "UPDATE dirigent_write_probe SET n = 2 WHERE n = @n; DELETE FROM dirigent_write_probe";
        assert_eq!(commit(&mut c, &t.db, update).unwrap(), "2");
        assert_eq!((count(&mut admin, "n = 2"), count(&mut admin, "1")), (2, 3), "only the first statement");
        // A failed one leaves nothing behind.
        assert!(c.write(&t.db, "INSERT INTO dirigent_write_probe VALUES (9, 9), (1, 1)").is_err());
        assert_eq!(count(&mut admin, "id = 9"), 0);
        // What the server runs in a read-only transaction too: asked about, and final.
        let setting = |admin: &mut mysql::Conn| -> u32 {
            admin.query_first("SELECT @@GLOBAL.max_connect_errors").unwrap().unwrap()
        };
        assert_eq!(c.query(&t.db, "--\x01SELECT\nFLUSH STATUS"), Err(WRITES.to_string()));
        let before = setting(&mut admin);
        let set = format!("SET GLOBAL max_connect_errors = {}", before + 1);
        for sql in [set.as_str(), "FLUSH STATUS", "RESET MASTER", "KILL 1", "SELECT 1 INTO OUTFILE '/tmp/x'"] {
            assert_eq!(c.query(&t.db, sql), Err(WRITES.to_string()), "{sql}");
        }
        assert_eq!(setting(&mut admin), before);
        for sql in [set.as_str(), "FLUSH STATUS"] {
            assert!(is_committed(&c.write(&t.db, sql).unwrap()), "{sql}");
            assert!(!c.waits(&c.job.clone()));
        }
        assert_eq!(setting(&mut admin), before + 1);
        admin.query_drop(format!("SET GLOBAL max_connect_errors = {before}")).unwrap();
        // A typo isn't something to confirm.
        assert!(c.query(&t.db, "SELCT 'it''s' ").unwrap_err().contains("syntax"));
        assert!(!c.lost() && c.query(&t.db, "SELECT 1").is_ok());
        // More rows than a query shows.
        let ten = "(SELECT 0 d UNION SELECT 1 UNION SELECT 2 UNION SELECT 3 UNION SELECT 4 UNION SELECT 5 UNION SELECT 6 \
                   UNION SELECT 7 UNION SELECT 8 UNION SELECT 9)";
        let many = format!(
            "INSERT INTO dirigent_write_probe SELECT 100 + a.d + 10 * b.d + 100 * c.d + 1000 * e.d, 0 FROM {ten} a, \
             {ten} b, {ten} c, (SELECT 0 d UNION SELECT 1) e"
        );
        assert_eq!(commit(&mut c, &t.db, &many).unwrap(), "2000");
        // Cancelled: rolled back. Before its turn: never sent.
        let slow = "UPDATE dirigent_write_probe SET n = 7 WHERE SLEEP(0.05) = 0";
        let (stop, job) = (c.stop.clone(), c.job.clone());
        let cancel = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(700));
            stop.cancel(&job)
        });
        assert_eq!(c.write(&t.db, slow), Err(CANCELLED.to_string()));
        cancel.join().unwrap().unwrap();
        assert_eq!(c.write(&t.db, "DELETE FROM dirigent_write_probe"), Err(CANCELLED.to_string()));
        assert_eq!((count(&mut admin, "n = 7"), count(&mut admin, "1")), (0, 2003));
        // A cancelled SLEEP() ends well: rolled back all the same.
        c.job = Job::default();
        let (stop, job) = (c.stop.clone(), c.job.clone());
        let cancel = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(700));
            stop.cancel(&job)
        });
        let e = c.write(&t.db, "INSERT INTO dirigent_write_probe VALUES (5000, SLEEP(8))").unwrap_err();
        cancel.join().unwrap().unwrap();
        assert_eq!((e.as_str(), count(&mut admin, "id = 5000")), (CANCELLED, 0));
        // A procedure that fails after its first result.
        c.job = Job::default();
        admin.query_drop("DROP PROCEDURE IF EXISTS dirigent_probe").unwrap();
        admin
            .query_drop(
                "CREATE PROCEDURE dirigent_probe() BEGIN SELECT 'one'; UPDATE dirigent_write_probe SET n = 50; \
                 SELECT 'two'; INSERT INTO dirigent_write_probe VALUES (1, 1); END",
            )
            .unwrap();
        assert_eq!(c.query(&t.db, "CALL dirigent_probe()"), Err(WRITES.to_string()));
        assert!(c.write(&t.db, "CALL dirigent_probe()").unwrap_err().contains("Duplicate"));
        assert_eq!(count(&mut admin, "n = 50"), 0);
        admin.query_drop("DROP PROCEDURE dirigent_probe").unwrap();
        // One that ends the transaction itself: never "committed" or "cancelled" alone.
        for (body, ok, left) in [
            ("UPDATE dirigent_write_probe SET n = 60; COMMIT; SELECT 'x'", true, 2003),
            (
                "UPDATE dirigent_write_probe SET n = 61; COMMIT; INSERT INTO dirigent_write_probe VALUES (1, 1)",
                false,
                2003,
            ),
            ("START TRANSACTION; UPDATE dirigent_write_probe SET n = 62", true, 0),
            (
                "DECLARE EXIT HANDLER FOR 1062 ROLLBACK; UPDATE dirigent_write_probe SET n = 63; \
                 INSERT INTO dirigent_write_probe VALUES (1, 1)",
                true,
                0,
            ),
        ] {
            admin.query_drop(format!("CREATE PROCEDURE dirigent_probe() BEGIN {body}; END")).unwrap();
            let r = c.write(&t.db, "CALL dirigent_probe()");
            match &r {
                Ok(p) => assert!(ok && p.note.as_deref() == Some(ENDED) && !is_committed(p), "{body}: {p:?}"),
                Err(e) => assert!(!ok && e.contains(ENDED), "{body}: {e}"),
            }
            assert!(!c.waits(&c.job.clone()));
            let n: String = body.split("n = ").nth(1).unwrap().chars().take(2).collect();
            assert_eq!(count(&mut admin, &format!("n = {n}")), left, "{body}");
            admin.query_drop("DROP PROCEDURE dirigent_probe").unwrap();
        }
        // Opening a table never shows what isn't committed.
        c.write(&t.db, "UPDATE dirigent_write_probe SET n = 70").unwrap();
        let p = c.page(&t.db, "dirigent_write_probe", &View::default(), 0, &mut String::new()).unwrap();
        assert!(p.rows.iter().all(|r| r[1].as_deref() != Some("70")));
        assert!(!c.waits(&c.job.clone()));
        // Locks don't stay, nor does a typed completion_type keep it writable.
        c.write(&t.db, "LOCK TABLES dirigent_write_probe WRITE").unwrap();
        admin.query_drop("SET SESSION lock_wait_timeout = 2").unwrap();
        admin.query_drop("INSERT INTO dirigent_write_probe VALUES (6000, 0)").unwrap();
        c.query(&t.db, "SET SESSION completion_type = 1").unwrap();
        commit(&mut c, &t.db, "DELETE FROM dirigent_write_probe WHERE id = 6000").unwrap();
        assert!(c.conn.query_drop("DELETE FROM dirigent_write_probe").is_err());
        // The database it runs in when none is chosen.
        assert_eq!(c.database(), t.db);
        // Disconnected: what waited for its turn doesn't run.
        let mut closed = connect(&t, None).unwrap();
        closed.stop.close();
        assert_eq!(closed.write(&t.db, "DELETE FROM dirigent_write_probe"), Err(CANCELLED.to_string()));
        // A broken connection isn't used again.
        admin.query_drop(format!("KILL {}", closed.stop.id)).unwrap();
        assert!(closed.write(&t.db, "DELETE FROM dirigent_write_probe").is_err());
        let _ = closed.send("DO 1");
        assert!(closed.lost());
        assert_eq!(count(&mut admin, "1"), 2003);
        // A table without transactions: said, not hidden.
        c.job = Job::default();
        admin.query_drop("DROP TABLE IF EXISTS dirigent_myisam_probe").unwrap();
        c.write(&t.db, "CREATE TABLE dirigent_myisam_probe (id INT) ENGINE=MyISAM").unwrap();
        c.write(&t.db, "INSERT INTO dirigent_myisam_probe VALUES (1)").unwrap();
        let job = c.job.clone();
        assert!(c.finish(&job, false).unwrap_err().contains("Not all of it"));
        c.write(&t.db, "DROP TABLE dirigent_myisam_probe").unwrap();
        // After it, and after errors, the connection is read-only again.
        for sql in ["DELETE FROM dirigent_write_probe", "DROP TABLE dirigent_write_probe"] {
            assert_eq!(c.query(&t.db, sql), Err(WRITES.to_string()));
            assert!(c.conn.query_drop(sql).is_err(), "outside a transaction of ours too");
        }
        // The time limit.
        let started = std::time::Instant::now();
        let e = c.write(&t.db, slow).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(TIMEOUT + 4), "{e} {:?}", started.elapsed());
        assert_eq!(count(&mut admin, "n = 7"), 0, "{e}");
        c.write(&t.db, "DROP TABLE dirigent_write_probe").unwrap();
    }

    /// Against a real server: `DIRIGENT_TEST_DB=mysql://root:test@127.0.0.1:3306/shop cargo test -p dirigent
    /// live_ -- --ignored`. This one only reads.
    #[test]
    #[ignore = "needs a server in DIRIGENT_TEST_DB"]
    fn live_a_query_stops_at_the_row_limit() {
        let t = parse_url(&std::env::var("DIRIGENT_TEST_DB").unwrap()).unwrap();
        let mut c = connect(&t, None).unwrap();
        // 100 million rows: only the server's limit ends this before the 15 s timeout.
        let d = "(SELECT 0 n UNION SELECT 1 UNION SELECT 2 UNION SELECT 3 UNION SELECT 4 UNION SELECT 5 UNION SELECT 6 \
                 UNION SELECT 7 UNION SELECT 8 UNION SELECT 9)";
        let from: Vec<String> = (0..8).map(|i| format!("{d} t{i}")).collect();
        let from = from.join(", ");
        let started = std::time::Instant::now();
        let p = c.query("", &format!("SELECT t0.n FROM {from}")).unwrap();
        assert_eq!((p.rows.len(), p.more), (QUERY_ROWS, true));
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
        // Rows inside a statement aren't limited, and the statement's own LIMIT wins.
        let three: String = (0..4).map(|i| format!("{d} t{i}")).collect::<Vec<_>>().join(", ");
        let p = c.query("", &format!("SELECT COUNT(*) FROM (SELECT t0.n FROM {three}) x")).unwrap();
        assert_eq!(p.rows, [[Some("10000".to_string())]]);
        assert_eq!(c.query("", &format!("SELECT t0.n FROM {three} LIMIT 7")).unwrap().rows.len(), 7);
        // Also after an error, the limit is gone again.
        assert!(c.query("", "SELECT nope").is_err());
        let limit: Option<u64> = c.conn.query_first("SELECT @@sql_select_limit").unwrap();
        assert!(limit.unwrap() > 1 << 31, "{limit:?}");
    }

    #[test]
    fn other_kinds_come_from_the_env() {
        let url = |u: &str| from_vars(&HashMap::from([("DATABASE_URL".to_string(), u.to_string())]));
        let t = url("postgresql+psycopg2://app:p%40ss@db.example.com/shop?sslmode=require&schema=public").unwrap();
        assert_eq!((t.kind, t.port, t.user.as_str(), t.pass.as_str()), (Kind::Postgres, 5432, "app", "p@ss"));
        assert_eq!((t.db.as_str(), t.tls), ("shop", Tls::Unverified));
        // Prisma's schema, kept in a saved connection too; MySQL has none.
        let t = url("postgresql://u:p@localhost:5432/shop?connection_limit=5&schema=my%20crm").unwrap();
        assert_eq!((t.db.as_str(), t.schema.as_str()), ("shop", "my crm"));
        let saved = serde_json::to_string(&Saved::of(&t)).unwrap();
        assert_eq!(serde_json::from_str::<Saved>(&saved).unwrap().schema, "my crm");
        assert_eq!(url("mysql://u@localhost/x?schema=y").unwrap().schema, "");
        assert_eq!(url("postgres://u@localhost/x?sslmode=prefer").unwrap().tls, Tls::Off);
        for (u, file) in [
            ("sqlite:///%kernel.project_dir%/var/data.db", "var/data.db"),
            ("sqlite:///%kernel.project_dir%/var/data_%kernel.environment%.db", "var/data_dev.db"),
            ("sqlite:./dev.db", "./dev.db"),
            ("sqlite:////abs/x.db?mode=ro", "//abs/x.db"),
            ("file:./dev.db", "./dev.db"),
        ] {
            let t = url(u).unwrap();
            assert_eq!((t.kind, t.db.as_str()), (Kind::Sqlite, file), "{u}");
            assert_eq!(Saved::of(&t).key(), file);
        }
        assert!(url("sqlite::memory:").is_none() && url("mongodb://h/x").is_none());
        let laravel = from_vars(&env("DB_CONNECTION=sqlite")).unwrap();
        assert_eq!((laravel.kind, laravel.db.as_str()), (Kind::Sqlite, "database/database.sqlite"));
        let t = from_vars(&env("DB_CONNECTION=pgsql\nDB_HOST=db\nDB_DATABASE=shop")).unwrap();
        assert_eq!((t.kind, t.port), (Kind::Postgres, 5432));
        // An older state.json has no kind, and MySQL doesn't write one.
        let old = r#"{"host":"h","port":3306,"user":"u"}"#;
        let saved: Saved = serde_json::from_str(old).unwrap();
        assert_eq!(saved.kind, Kind::MySql);
        assert!(!serde_json::to_string(&saved).unwrap().contains("kind"));
    }

    #[test]
    fn statements_end_where_the_dialect_says() {
        let first = |kind, sql: &str| statement_at(kind, sql, 0).map(|r| sql[r].to_string()).unwrap();
        for (kind, sql) in [
            (Kind::Postgres, "DO $$ BEGIN a; END $$"),
            (Kind::Postgres, "DO $b$ a; $$ ; $b$"),
            (Kind::Postgres, "SELECT E'\\'; ' , $1"),
            (Kind::Postgres, "SELECT 1 /* a; /* b; */ c; */ + 1"),
            (Kind::Postgres, "SELECT 'a\\'"),
            (Kind::Postgres, "SELECT a #> b"),
            (Kind::Sqlite, "SELECT [a;b], 'a\\'"),
            (Kind::Sqlite, "SELECT 1 --a;"),
            (Kind::MySql, "SELECT 'a\\'; b'"),
        ] {
            assert_eq!(first(kind, &format!("{sql}\n; x")), sql, "{kind:?}");
        }
        assert!(write_warning(Kind::Postgres, "DELETE FROM t --WHERE").is_some());
        assert!(!commits_itself(Kind::Postgres, "DROP TABLE t"));
        assert_eq!(literal(Kind::Postgres, "a\\'b"), " E'a\\\\''b'");
        assert!(outside("DO $$ BEGIN COPY t TO '/x'; END $$"));
        assert!(outside("SELECT setval('s', 5)") && !outside("SELECT * FROM pg_replication_slots, programs"));
        assert!(outside("SELECT pg_catalog.\"setval\" ('s', 5)") && outside("SELECT nextval/**/('s')"));
        assert!(outside("SELECT pg_drop_replication_slot('é')") && outside("CHECKPOINT"));
        assert!(!outside("INSERT INTO AssetValue (a) VALUES (1)") && !outside("SELECT * FROM \"AssetValue\""));
        for sql in ["VACUUM t", "create database x", "CREATE UNIQUE INDEX CONCURRENTLY i ON t (a)"] {
            assert!(needs_no_transaction(Kind::Postgres, sql), "{sql}");
        }
        assert!(!needs_no_transaction(Kind::Postgres, "CREATE INDEX i ON t (a)"));
    }

    #[test]
    fn identifiers_are_quoted() {
        assert_eq!(quote(Kind::MySql, "odd`name"), "`odd``name`");
        assert_eq!(
            page_sql(Kind::MySql, "shop", "a`b", &[], &View::default(), &[], 400),
            "SELECT * FROM `shop`.`a``b` LIMIT 201 OFFSET 400"
        );
        assert_eq!(
            page_sql(Kind::MySql, "shop", "t", &["a".into(), "b`c".into()], &View::default(), &[], 0),
            "SELECT * FROM `shop`.`t` ORDER BY `a`, `b``c` LIMIT 201 OFFSET 0"
        );
        assert_eq!(literal(Kind::MySql, r"it's a\b"), r"'it''s a\\b'");
        assert!(columns_sql(Kind::MySql, "shop", "o'k").contains("TABLE_SCHEMA = 'shop' AND TABLE_NAME = 'o''k'"));
        assert!(indexes_sql(Kind::MySql, "sh\\op", "t").contains("TABLE_SCHEMA = 'sh\\\\op' AND TABLE_NAME = 't'"));
    }
}
