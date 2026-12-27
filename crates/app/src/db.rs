//! The Database panel's data side: where a project's MySQL / MariaDB lives (its `.env`), and a read-only client
//! for browsing it. The client is blocking: call it off the UI thread. TLS through rustls (`Tls`).

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use mysql::prelude::Queryable;
use serde::{Deserialize, Serialize};

use crate::db_docker::{self, Relay};

/// Where to connect. The password stays in memory: never in settings, state, the log or error text.
#[derive(Clone, Default, PartialEq)]
pub struct Target {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub pass: String,
    /// The database the project uses (expanded first); empty: none named.
    pub db: String,
    pub tls: Tls,
    /// An SSH destination (`user@bastion`, a `~/.ssh/config` host) to tunnel through; `host` / `port` are then as
    /// that server sees them. Empty: direct.
    pub ssh: String,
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
        write!(f, "{}@{}:{}/{}", self.user, self.host, self.port, self.db)?;
        if !self.ssh.is_empty() {
            write!(f, " via {}", self.ssh)?;
        }
        Ok(())
    }
}

pub const DEFAULT_PORT: u16 = 3306;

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
        text.len() <= Self::LONGEST
            && !["identified ", "set password", "password("].iter().any(|secret| lower.contains(secret))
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
    pub host: String,
    pub port: u16,
    pub user: String,
    #[serde(default)]
    pub db: String,
    #[serde(default)]
    pub tls: Tls,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ssh: String,
}

impl Saved {
    pub fn of(t: &Target) -> Self {
        Self {
            host: t.host.clone(),
            port: t.port,
            user: t.user.clone(),
            db: t.db.clone(),
            tls: t.tls,
            ssh: t.ssh.clone(),
        }
    }

    /// The keyring entry's name (with the SSH server: behind two of them, `127.0.0.1:3306` are two databases).
    pub fn key(&self) -> String {
        match self.ssh.as_str() {
            "" => format!("{}@{}:{}", self.user, self.host, self.port),
            ssh => format!("{}@{}:{} via {ssh}", self.user, self.host, self.port),
        }
    }
}

/// The project's database from `.env` (overridden by `.env.local`): `DATABASE_URL` (`mysql://` / `mariadb://`), else
/// Laravel-style `DB_HOST` / `DB_PORT` / `DB_DATABASE` / `DB_USERNAME` / `DB_PASSWORD`. None: no MySQL there.
pub fn from_project(dir: &Path) -> Option<Target> {
    let mut vars = HashMap::new();
    for name in [".env", ".env.local"] {
        if let Ok(text) = std::fs::read_to_string(dir.join(name)) {
            parse_env(&text, &mut vars);
        }
    }
    from_vars(&vars)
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
        return parse_url(url);
    }
    let get = |keys: &[&str]| keys.iter().find_map(|k| vars.get(*k)).cloned().unwrap_or_default();
    let kind = get(&["DB_CONNECTION"]);
    let host = get(&["DB_HOST"]);
    if host.is_empty() || !(kind.is_empty() || kind == "mysql" || kind == "mariadb") {
        return None;
    }
    Some(Target {
        tls: default_tls(&host),
        host,
        port: get(&["DB_PORT"]).parse().unwrap_or(DEFAULT_PORT),
        user: get(&["DB_USERNAME", "DB_USER"]),
        pass: get(&["DB_PASSWORD", "DB_PASS"]),
        db: get(&["DB_DATABASE", "DB_NAME"]),
        ssh: String::new(),
    })
}

/// `mysql://user:pass@host:port/db?options` (user and password percent-encoded). Other schemes: None.
pub fn parse_url(url: &str) -> Option<Target> {
    let (scheme, rest) = url.split_once("://")?;
    if !matches!(scheme, "mysql" | "mariadb") {
        return None;
    }
    let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
    let rest = rest.split('#').next().unwrap_or("");
    // The password may hold an unencoded `@` or `/`: the host starts after the last `@`.
    let (auth, hostpart) = rest.rsplit_once('@').unwrap_or(("", rest));
    let (user, pass) = auth.split_once(':').unwrap_or((auth, ""));
    let (hostport, db) = hostpart.split_once('/').unwrap_or((hostpart, ""));
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() => (h, p.parse().ok()?),
        _ => (hostport, DEFAULT_PORT),
    };
    let host = if host.is_empty() { "127.0.0.1" } else { host };
    // `ssl-mode` (MySQL's names), `sslmode` or `ssl_mode`; absent: the host decides.
    let mode = query.split(['&', '#']).find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        matches!(k.to_ascii_lowercase().as_str(), "ssl-mode" | "sslmode" | "ssl_mode").then(|| v.to_ascii_lowercase())
    });
    let tls = match mode.as_deref() {
        Some("disabled" | "disable" | "false" | "0") => Tls::Off,
        Some("required" | "require" | "preferred" | "prefer" | "true" | "1") => Tls::Unverified,
        Some(_) => Tls::Verified,
        None => default_tls(host),
    };
    Some(Target {
        host: host.into(),
        tls,
        port,
        user: decode(user),
        pass: decode(pass),
        db: decode(db.trim_end_matches('/')),
        ssh: String::new(),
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

/// A MySQL identifier in backticks (a backtick inside doubled).
pub fn quote(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

/// Rows a table page holds.
pub const PAGE: usize = 200;
/// Longest cell text kept (characters).
const MAX_CELL: usize = 64 << 10;
/// Cells after a result's first `FULL_BYTES` are kept only this long; what goes to Claude too.
const SHORT_CELL: usize = 500;
const FULL_BYTES: usize = 16 << 20;
/// Schemas of the server itself: not listed.
const SYSTEM: [&str; 4] = ["information_schema", "mysql", "performance_schema", "sys"];

/// One page of a table: a page past the end has no rows; `more` says another page follows.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Page {
    pub columns: Vec<String>,
    pub numeric: Vec<bool>,
    /// None: SQL NULL.
    pub rows: Vec<Vec<Option<String>>>,
    pub more: bool,
}

/// How a table's rows are picked and ordered, on the server.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct View {
    /// A column's name, and whether descending. None: the primary key's order.
    pub sort: Option<(String, bool)>,
    /// Rows with this text in any column (the column's collation: usually any case). Empty: all.
    pub filter: String,
}

#[derive(Debug, Clone, PartialEq)]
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
}

const SERVER: &str = "SELECT CONCAT_WS(':', @@hostname, @@port, @@server_id)";

impl Stop {
    fn running(&self) -> MutexGuard<'_, Option<Job>> {
        self.running.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Stops `job`: before it starts, or on the server. Returns once it's stopped; an error leaves it running.
    pub fn cancel(&self, job: &Job) -> Result<(), String> {
        job.store(true, Ordering::Relaxed);
        let runs = |r: &Option<Job>| r.as_ref().is_some_and(|r| Arc::ptr_eq(r, job));
        if !runs(&self.running()) {
            return Ok(());
        }
        let kill = || {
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
        };
        kill().inspect_err(|_| job.store(false, Ordering::Relaxed))
    }

    /// Whatever runs now.
    pub fn cancel_running(&self) {
        let job = self.running().clone();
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
struct Tunnel {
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

/// Connects read-only: the session refuses writes (`SET SESSION TRANSACTION READ ONLY`), and statements stop after
/// a timeout (MySQL's `max_execution_time`, MariaDB's `max_statement_time`). Through an SSH tunnel if `t.ssh`, through Docker
/// if the host names a container or a Compose service of the project in `dir`.
pub fn connect(t: &Target, dir: Option<&Path>) -> Result<Client, String> {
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
    // Through the tunnel the name can't match the certificate's (127.0.0.1): only the chain is checked.
    let tunnelled = tunnel.is_some();
    let opts: mysql::Opts = mysql::OptsBuilder::new()
        .ip_or_hostname(Some(host))
        .tcp_port(port)
        .user(Some(t.user.clone()).filter(|u| !u.is_empty()))
        .pass(Some(t.pass.clone()).filter(|p| !p.is_empty()))
        .prefer_socket(false)
        .tcp_connect_timeout(Some(Duration::from_secs(5)))
        .read_timeout(Some(Duration::from_secs(30)))
        .write_timeout(Some(Duration::from_secs(30)))
        .init(vec!["SET NAMES utf8mb4", "SET SESSION TRANSACTION READ ONLY"])
        .ssl_opts(match t.tls {
            // The default for a name; a container has only a self-signed certificate, and Docker carries the data.
            Tls::Verified if relay.is_some() => None,
            Tls::Off => None,
            Tls::Verified => Some(mysql::SslOpts::default().with_danger_skip_domain_validation(tunnelled)),
            Tls::Unverified => Some(mysql::SslOpts::default().with_danger_accept_invalid_certs(true)),
        })
        .into();
    let mut conn = mysql::Conn::new(opts.clone()).map_err(|e| {
        let answered = matches!(e, mysql::Error::MySqlError(_));
        let e = clean(e, &t.pass);
        match (&relay, &container) {
            _ if answered => e,
            (Some(r), Some(name)) => {
                let said = r.error();
                // Alpine's nc says nothing. Anything else is the driver's own reason (TLS, sign-in).
                let silent = said.is_empty() && e.contains("disconnected");
                if silent || said.to_ascii_lowercase().contains("refused") {
                    format!(
                        "Nothing answers on port {} inside the container {name}. Port is the one in there (usually \
                         3306), not a published one.",
                        t.port
                    )
                } else if said.is_empty() {
                    e
                } else {
                    format!("Docker ({name}): {said}")
                }
            }
            _ if !docker_error.is_empty() => format!("{e}. {docker_error}"),
            _ => e,
        }
    })?;
    // One of the two exists; the other fails harmlessly.
    let _ = conn.query_drop("SET SESSION max_execution_time = 15000");
    let _ = conn.query_drop("SET SESSION max_statement_time = 15");
    let stop = Stop {
        opts,
        pass: t.pass.clone(),
        id: conn.connection_id(),
        server: conn.query_first(SERVER).ok().flatten(),
        running: Mutex::new(None),
    };
    Ok(Client {
        conn,
        pass: t.pass.clone(),
        job: Job::default(),
        stop: Arc::new(stop),
        container,
        _tunnel: tunnel,
        _relay: relay,
    })
}

/// The driver's error as text, the password masked (errors may echo what was sent).
fn clean(e: mysql::Error, pass: &str) -> String {
    let s = match e {
        mysql::Error::MySqlError(e) => e.message,
        mysql::Error::DriverError(e) => e.to_string(),
        mysql::Error::IoError(e) => e.to_string(),
        e => e.to_string(),
    };
    // rustls' certificate errors arrive wrapped ("CodecError { IO error: `invalid peer certificate: …` }").
    let s = match s.split_once("invalid peer certificate: ") {
        Some((_, why)) => format!(
            "The server's certificate isn't trusted ({}). For a self-signed one or a private CA, turn off Verify \
             certificate.",
            why.trim_end_matches([' ', '}', '`', '\''])
        ),
        None => s,
    };
    if pass.is_empty() { s } else { s.replace(pass, "•••") }
}

impl Client {
    pub fn databases(&mut self) -> Result<Vec<String>, String> {
        let all: Vec<String> = self.conn.query("SHOW DATABASES").map_err(|e| clean(e, &self.pass))?;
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
            .map_err(|e| clean(e, &self.pass))?;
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
        let key: Vec<String> = self
            .conn
            .exec(
                "SELECT COLUMN_NAME FROM information_schema.STATISTICS WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? \
                 AND INDEX_NAME = 'PRIMARY' ORDER BY SEQ_IN_INDEX",
                (db, table),
            )
            .map_err(|e| clean(e, &self.pass))?;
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
                .map_err(|e| clean(e, &self.pass))?,
        };
        *sql = page_sql(db, table, &key, view, &searched, offset);
        self.run(sql, PAGE)
    }

    /// A typed statement (the first one in `sql`), in `db` (empty: none chosen). Keeps the first `QUERY_ROWS` rows
    /// of the first result; the server stops a SELECT without its own LIMIT there.
    ///
    /// Writes fail: it runs in its own read-only transaction, rolled back after it. The session's own setting isn't
    /// enough, a typed `SET SESSION TRANSACTION READ WRITE` turns it off: it can't change the transaction it runs in,
    /// and is undone before the next statement. What's left: a CALL of a procedure that itself commits and starts a
    /// `READ WRITE` transaction (only a user without write rights stops that).
    pub fn query(&mut self, db: &str, sql: &str) -> Result<Page, String> {
        if !db.is_empty() {
            self.conn.query_drop(format!("USE {}", quote(db))).map_err(|e| clean(e, &self.pass))?;
        }
        // The driver lets several statements through at once, and a second one could end the transaction.
        let sql = statement_at(sql, 0).map_or("", |r| &sql[r]);
        if runs_hidden_sql(sql) {
            return Err(
                "EXECUTE and statements starting with /*! don't run here: they could get around read-only".into()
            );
        }
        let limit = format!("SET SESSION sql_select_limit = {}", QUERY_ROWS + 1);
        for setup in [
            // What an earlier statement may have changed. The charset and the backslash mode: the server has to see
            // the same single statement as `statement_at`.
            "SET NAMES utf8mb4",
            "SET SESSION autocommit = 1, sql_mode = REPLACE(@@SESSION.sql_mode, 'NO_BACKSLASH_ESCAPES', '')",
            "SET SESSION TRANSACTION READ ONLY",
            // One more than shown, for `more`. Only around typed statements: the table list must not be cut.
            &limit,
            "START TRANSACTION READ ONLY",
        ] {
            self.conn.query_drop(setup).map_err(|e| clean(e, &self.pass))?;
        }
        let page = self.run(sql, QUERY_ROWS);
        let _ = self.conn.query_drop("ROLLBACK");
        let _ = self.conn.query_drop("SET SESSION sql_select_limit = DEFAULT");
        page
    }

    /// `read`, unless its job is cancelled before or meanwhile.
    fn run(&mut self, sql: &str, cap: usize) -> Result<Page, String> {
        let job = self.job.clone();
        {
            let mut running = self.stop.running();
            if job.load(Ordering::Relaxed) {
                return Err(CANCELLED.into());
            }
            *running = Some(job.clone());
        }
        let page = self.read(sql, cap);
        *self.stop.running() = None;
        // Also over a result: a killed `SELECT SLEEP(9)` returns a row.
        if job.load(Ordering::Relaxed) { Err(CANCELLED.into()) } else { page }
    }

    /// Plain text protocol: every cell arrives as text. Reads `cap` rows and one more (for `more`).
    /// ponytail: the rest of a bigger result (a typed LIMIT above `cap`, SHOW) is still read off the wire and
    /// dropped (the statement timeout bounds it); `Stop` it at the cap if that gets slow.
    fn read(&mut self, sql: &str, cap: usize) -> Result<Page, String> {
        let mut result = self.conn.query_iter(sql).map_err(|e| clean(e, &self.pass))?;
        let cols = result.columns();
        let cols = cols.as_ref();
        let columns = cols.iter().map(|c| c.name_str().into_owned()).collect();
        let numeric = cols.iter().map(|c| is_numeric(c.column_type())).collect();
        let binary: Vec<bool> = cols.iter().map(|c| c.character_set() == 63 && is_bytes(c.column_type())).collect();
        let mut rows = Vec::new();
        let mut kept = 0;
        for row in result.by_ref() {
            let row = row.map_err(|e| clean(e, &self.pass))?;
            if rows.len() <= cap {
                let cells = row.unwrap().into_iter().zip(&binary).map(|(v, &bin)| {
                    let c = cell(v, bin, if kept < FULL_BYTES { MAX_CELL } else { SHORT_CELL });
                    kept += c.as_ref().map_or(0, String::len);
                    c
                });
                rows.push(cells.collect());
            }
        }
        drop(result);
        let more = rows.len() > cap;
        rows.truncate(cap);
        Ok(Page { columns, numeric, rows, more })
    }
}

/// The statement at byte offset `cursor` (without its `;` and the comments before it). Right after a `;`, or in
/// the rest of its line, that's the statement it ends; past the last statement, the last one. None: only comments
/// and spaces. Semicolons in strings, quoted names and comments don't count.
/// ponytail: no DELIMITER and no BEGIN … END bodies (creating routines is a write, refused here anyway).
pub fn statement_at(sql: &str, cursor: usize) -> Option<std::ops::Range<usize>> {
    let b = sql.as_bytes();
    let find = |from: usize, end: &str| sql[from..].find(end).map_or(b.len(), |i| from + i + end.len());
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
        // `--` starts a comment only before a space (`1--1` is arithmetic); `/*!` and MariaDB's `/*M!` run, so
        // they're no comments.
        let dashes = rest.starts_with(b"--") && rest.get(2).is_none_or(|c| c.is_ascii_whitespace());
        if dashes || rest[0] == b'#' {
            i = find(i, "\n");
        } else if rest.starts_with(b"/*") && !rest.starts_with(b"/*!") && !rest.starts_with(b"/*M!") {
            i = find(i + 2, "*/");
        } else if rest[0].is_ascii_whitespace() {
            i += 1;
        } else {
            start.get_or_insert(i);
            let quote = rest[0];
            i += 1;
            if matches!(quote, b'\'' | b'"' | b'`') {
                // A doubled quote reads as two strings in a row: same result.
                while i < b.len() && b[i] != quote {
                    i += if b[i] == b'\\' && quote != b'`' { 2 } else { 1 };
                }
                i = (i + 1).min(b.len());
            }
        }
    }
    last
}

/// MariaDB's `EXECUTE IMMEDIATE '…'` (or a prepared one) can hold a whole block that ends the read-only transaction and
/// starts a writable one. It starts the statement, follows `SET STATEMENT … FOR`, or hides in a leading `/*! … */`,
/// which runs. `sql`: from `statement_at`, so no plain comment before it.
fn runs_hidden_sql(sql: &str) -> bool {
    let word = sql.split(|c: char| !c.is_ascii_alphabetic()).next().unwrap_or("").to_ascii_lowercase();
    sql.starts_with("/*") || word == "execute" || (word == "set" && sql.to_ascii_lowercase().contains("execute"))
}

/// Rows a typed query shows.
pub const QUERY_ROWS: usize = 1000;
/// Rows of a result that go to Claude.
const PROMPT_ROWS: usize = 50;

/// What "Send to Claude" pastes: the statement and its result (a Markdown table of the first rows) or its error.
pub fn prompt(db: &str, sql: &str, result: &Result<Page, String>) -> String {
    let mut out = String::from("A query against the MySQL database");
    if !db.is_empty() {
        out.push_str(&format!(" `{db}`"));
    }
    out.push_str(&format!(":\n\n```sql\n{}\n```\n\n", sql.trim()));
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
pub fn page_sql(db: &str, table: &str, key: &[String], view: &View, searched: &[String], offset: usize) -> String {
    let filter = match (view.filter.as_str(), searched) {
        ("", _) => String::new(),
        (_, []) => " WHERE FALSE".to_string(),
        // LOCATE, not LIKE: `%` and `_` are ordinary characters to find.
        (f, cols) => {
            let find = |c: &String| format!("LOCATE({}, CONVERT({} USING utf8mb4)) > 0", literal(f), quote(c));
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

fn cut(s: &str, max: usize) -> String {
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

/// A string literal: quotes doubled, backslashes too (the server's default mode reads `\` as an escape).
pub fn literal(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "''"))
}

/// A table's columns in order: type, nullability, default, key, extra, comment.
pub fn columns_sql(db: &str, table: &str) -> String {
    format!(
        "SELECT COLUMN_NAME AS `Column`, COLUMN_TYPE AS `Type`, IS_NULLABLE AS `Null`, COLUMN_DEFAULT AS `Default`, \
         COLUMN_KEY AS `Key`, EXTRA AS `Extra`, COLUMN_COMMENT AS `Comment` FROM information_schema.COLUMNS \
         WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {} ORDER BY ORDINAL_POSITION",
        literal(db),
        literal(table)
    )
}

/// A table's indexes, one row each (the primary key first): columns in order, a prefix length as `name(10)`.
pub fn indexes_sql(db: &str, table: &str) -> String {
    format!(
        "SELECT INDEX_NAME AS `Index`, GROUP_CONCAT(COALESCE(CONCAT(COLUMN_NAME, IF(SUB_PART IS NULL, '', \
         CONCAT('(', SUB_PART, ')'))), '(expression)') ORDER BY SEQ_IN_INDEX SEPARATOR ', ') AS `Columns`, \
         IF(NON_UNIQUE = 0, 'YES', 'NO') AS `Unique`, INDEX_TYPE AS `Type` FROM information_schema.STATISTICS \
         WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {} GROUP BY INDEX_NAME, NON_UNIQUE, INDEX_TYPE \
         ORDER BY INDEX_NAME <> 'PRIMARY', INDEX_NAME",
        literal(db),
        literal(table)
    )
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
        assert!(parse_url("postgresql://u:p@h/db").is_none());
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
        assert!(from_vars(&env("DB_CONNECTION=pgsql\nDB_HOST=h")).is_none());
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
        };
        let text = prompt("shop", " SELECT 1 ", &Ok(p));
        assert!(text.starts_with("A query against the MySQL database `shop`:\n\n```sql\nSELECT 1\n```"));
        assert!(text.contains("Result (2 rows):\n\n| id | note |\n| --- | --- |\n| 1 | a\\|b |\n| 2 | NULL |\n"));
        assert!(prompt("", "x", &Err("boom".into())).ends_with("It failed: boom\n"));
    }

    #[test]
    fn the_statement_at_the_cursor() {
        // `|` marks the cursor.
        let at = |s: &str| {
            let cursor = s.find('|').unwrap();
            let sql = s.replacen('|', "", 1);
            statement_at(&sql, cursor).map(|r| sql[r].to_string())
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
            page_sql("s", "t", &key, &v, &["id".into(), "name".into()], 0),
            "SELECT * FROM `s`.`t` WHERE LOCATE('it''s 5%\\\\', CONVERT(`id` USING utf8mb4)) > 0 OR \
             LOCATE('it''s 5%\\\\', CONVERT(`name` USING utf8mb4)) > 0 ORDER BY `b``c` DESC, `id` LIMIT 201 OFFSET 0"
        );
        assert!(page_sql("s", "t", &[], &v, &[], 0).contains(" WHERE FALSE ORDER BY `b``c` DESC LIMIT"));
    }

    #[test]
    fn rows_sort_by_value() {
        let page = |numeric, cells: &[Option<&str>]| Page {
            columns: vec!["c".into()],
            numeric: vec![numeric],
            rows: cells.iter().map(|c| vec![c.map(String::from)]).collect(),
            more: false,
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
        for q in ["CREATE USER a IDENTIFIED BY 'x'", "set password = 'x'", "SELECT PASSWORD('x')"] {
            s.push(q);
            s.set_draft(q);
        }
        assert_eq!((s.history.len(), s.draft.as_str()), (2, ""), "no passwords in the state file");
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
        let block = format!("'BEGIN NOT ATOMIC COMMIT; START TRANSACTION READ WRITE; {DELETE}; COMMIT; END'");
        let scripts: &[&[&str]] = &[
            &[DELETE],
            &["SET SESSION TRANSACTION READ WRITE", DELETE],
            &["SET TRANSACTION READ WRITE", DELETE],
            &["START TRANSACTION READ WRITE", DELETE, "COMMIT"],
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
        admin.query_drop("DROP TABLE dirigent_ro_probe").unwrap();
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
    fn identifiers_are_quoted() {
        assert_eq!(quote("odd`name"), "`odd``name`");
        assert_eq!(
            page_sql("shop", "a`b", &[], &View::default(), &[], 400),
            "SELECT * FROM `shop`.`a``b` LIMIT 201 OFFSET 400"
        );
        assert_eq!(
            page_sql("shop", "t", &["a".into(), "b`c".into()], &View::default(), &[], 0),
            "SELECT * FROM `shop`.`t` ORDER BY `a`, `b``c` LIMIT 201 OFFSET 0"
        );
        assert_eq!(literal(r"it's a\b"), r"'it''s a\\b'");
        assert!(columns_sql("shop", "o'k").contains("TABLE_SCHEMA = 'shop' AND TABLE_NAME = 'o''k'"));
        assert!(indexes_sql("sh\\op", "t").contains("TABLE_SCHEMA = 'sh\\\\op' AND TABLE_NAME = 't'"));
    }
}
