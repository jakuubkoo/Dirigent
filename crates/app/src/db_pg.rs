//! The Database panel's PostgreSQL client. Every typed statement runs in a transaction of its own: read-only and
//! rolled back, or for a confirmed write open until `finish`. In a read-only one the server refuses writes for good:
//! nothing inside can turn it off once a query began. What it lets through has no part in transactions (a server's
//! file or program, a function that ends another session) or takes long locks (REINDEX): what isn't known to read
//! (`only_reads`) needs a confirmation too, COPY never runs. Nothing is set on the session itself: behind a pooler (PgBouncer, Supabase) it's the next client's too.

use std::borrow::Cow;
use std::io::BufRead;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;

use postgres::SimpleQueryMessage;
use postgres::config::SslMode;
use postgres::error::SqlState;
use tokio_postgres_rustls::MakeRustlsConnect;

use crate::db::{
    self, CANCELLED, Db, FULL_BYTES, Gate, Halt, Job, Kind, MAX_CELL, PAGE, Page, QUERY_ROWS, SHORT_CELL, TIMEOUT,
    Table, Target, Tls, View, WRITES,
};

/// How long an answer may take: the server stops a statement after `TIMEOUT`, this is for one that is gone silent.
const SILENCE: u64 = TIMEOUT + 15;

type Task = Box<dyn FnOnce(&mut postgres::Client) + Send>;

/// The driver on a thread of its own: it has no read timeout.
/// ponytail: the thread of a connection given up on stays until its socket ends.
struct Conn {
    tasks: mpsc::Sender<Task>,
    lost: bool,
}

impl Conn {
    fn call<T: Send + 'static>(
        &mut self,
        pass: &str,
        f: impl FnOnce(&mut postgres::Client) -> Result<T, postgres::Error> + Send + 'static,
    ) -> Result<T, String> {
        const LOST: &str = "Connection lost, connect again";
        if self.lost {
            return Err(LOST.into());
        }
        let (done, wait) = mpsc::channel();
        let task: Task = Box::new(move |c| {
            let r = f(c);
            let _ = done.send((r, c.is_closed()));
        });
        let answer = self.tasks.send(task).ok().and_then(|()| wait.recv_timeout(Duration::from_secs(SILENCE)).ok());
        let Some((r, closed)) = answer else {
            self.lost = true;
            return Err(format!("{LOST} (the server doesn't answer)"));
        };
        // Anything but the server's own refusal: what follows in the stream is anyone's guess.
        self.lost = closed || r.as_ref().is_err_and(|e| e.as_db_error().is_none());
        r.map_err(|e| message(&e, pass))
    }
}

/// `f`'s result, unless it takes longer than `secs`.
/// ponytail: it goes on then; a cancel that slow could stop a later statement, which says so.
fn within<T: Send + 'static>(secs: u64, f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (done, wait) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(f());
    });
    wait.recv_timeout(Duration::from_secs(secs)).ok()
}

/// The write whose transaction waits for `finish`.
struct Open {
    job: Job,
    /// It did something a rollback keeps.
    outside: bool,
}

pub struct Client {
    conn: Conn,
    pass: String,
    /// `Target::schema`.
    schema: String,
    job: Job,
    open: Option<Open>,
    gate: Arc<Gate>,
    container: Option<String>,
    /// Last: dropped after the connection.
    _tunnel: Option<db::Tunnel>,
    _relay: Option<crate::db_docker::Relay>,
}

pub fn connect(t: &Target, dir: Option<&Path>) -> Result<Client, String> {
    let route = db::route(t, dir)?;
    let mut config = postgres::Config::new();
    match &route.tunnel {
        // The certificate is checked against the name, the data goes into the tunnel.
        Some(_) => config
            .host(t.host.trim_start_matches('[').trim_end_matches(']'))
            .hostaddr(std::net::Ipv4Addr::LOCALHOST.into()),
        None => config.host(route.host.trim_start_matches('[').trim_end_matches(']')),
    };
    config
        .port(route.port)
        .application_name("Dirigent")
        .connect_timeout(Duration::from_secs(5))
        .keepalives_idle(Duration::from_secs(30))
        .tcp_user_timeout(Duration::from_secs(30))
        .ssl_mode(match t.tls {
            // A container has only a self-signed certificate, and Docker carries the data.
            Tls::Verified if route.relay.is_some() => SslMode::Disable,
            Tls::Off => SslMode::Disable,
            _ => SslMode::Require,
        });
    if !t.user.is_empty() {
        config.user(&t.user);
    }
    if !t.pass.is_empty() {
        config.password(&t.pass);
    }
    if !t.db.is_empty() {
        config.dbname(&t.db);
    }
    let tls = tls(t.tls == Tls::Verified)?;
    // `connect_timeout` ends with the TCP connection: a server that then says nothing would be waited for forever.
    let ((ready, wait), (tasks, todo)) = (mpsc::channel(), mpsc::channel::<Task>());
    let ours = tls.clone();
    std::thread::spawn(move || match config.connect(ours) {
        Ok(mut c) => {
            let _ = ready.send(Ok(c.cancel_token()));
            for task in todo {
                task(&mut c);
            }
        }
        Err(e) => {
            let _ = ready.send(Err(e));
        }
    });
    let token = wait
        .recv_timeout(Duration::from_secs(TIMEOUT))
        .map_err(|_| route.explain("The server doesn't answer".into(), false, t))?
        .map_err(|e| route.explain(message(&e, &t.pass), e.as_db_error().is_some(), t))?;
    let pass = t.pass.clone();
    let gate = Gate::new(move || {
        let (token, tls) = (token.clone(), tls.clone());
        match within(5, move || token.cancel_query(tls)) {
            Some(r) => r.map_err(|e| message(&e, &pass)),
            None => Err("the server doesn't answer".into()),
        }
    });
    Ok(Client {
        conn: Conn { tasks, lost: false },
        pass: t.pass.clone(),
        schema: t.schema.clone(),
        job: Job::default(),
        open: None,
        gate: Arc::new(gate),
        container: route.container,
        _tunnel: route.tunnel,
        _relay: route.relay,
    })
}

fn tls(verified: bool) -> Result<MakeRustlsConnect, String> {
    // Deprecated for having no post-quantum key exchange; aws-lc-rs, which has it, needs CMake and NASM to build.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS: {e}"))?;
    let config = if verified {
        config.with_root_certificates(rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() })
    } else {
        config.dangerous().with_custom_certificate_verifier(Arc::new(Unchecked(provider)))
    };
    Ok(MakeRustlsConnect::new(config.with_no_client_auth()))
}

/// `Tls::Unverified`: any certificate.
#[derive(Debug)]
struct Unchecked(Arc<rustls::crypto::CryptoProvider>);

impl rustls::client::danger::ServerCertVerifier for Unchecked {
    fn verify_server_cert(
        &self,
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// An error's text, without the password.
fn message(e: &postgres::Error, pass: &str) -> String {
    let text = match e.as_db_error() {
        Some(d) => match d.code().code() {
            "25006" => return WRITES.into(), // read_only_sql_transaction
            "57014" if d.message().contains("statement timeout") => format!("Stopped after {TIMEOUT} s"),
            _ => [Some(d.message()), d.detail(), d.hint()].into_iter().flatten().collect::<Vec<_>>().join(". "),
        },
        None => {
            let mut text = e.to_string();
            let mut cause = std::error::Error::source(e);
            while let Some(c) = cause {
                text.push_str(&format!(": {c}"));
                cause = c.source();
            }
            db::certificate(text)
        }
    };
    if pass.is_empty() { text } else { text.replace(pass, "•••") }
}

/// After a rollback of what `db::outside` knows.
const KEPT: &str = "Rolled back, but not everything it did: check what changed";

/// What each of our transactions starts with.
const LOCAL: &str = "SET LOCAL statement_timeout = '15s'; SET LOCAL standard_conforming_strings = on";
const _: () = assert!(TIMEOUT == 15);

impl Client {
    fn send(&mut self, sql: &str) -> Result<(), String> {
        let sql = sql.to_string();
        self.conn.call(&self.pass, move |c| c.batch_execute(&sql))
    }

    /// The rows of one of our own statements, in a read-only transaction unless a write waits in its own.
    fn rows(&mut self, sql: &str) -> Result<Vec<Vec<Option<String>>>, String> {
        let alone = self.open.is_none();
        let sql = if alone { format!("BEGIN READ ONLY; {LOCAL}; {sql}; ROLLBACK") } else { sql.to_string() };
        let all = self.conn.call(&self.pass, move |c| c.simple_query(&sql));
        if all.is_err() && alone && !self.conn.lost {
            let _ = self.roll_back();
        }
        let row = |m| match m {
            SimpleQueryMessage::Row(r) => Some((0..r.len()).map(|i| r.get(i).map(str::to_string)).collect()),
            _ => None,
        };
        Ok(all?.into_iter().filter_map(row).collect())
    }

    /// The first column of `rows`.
    fn strings(&mut self, sql: &str) -> Result<Vec<String>, String> {
        Ok(self.rows(sql)?.into_iter().filter_map(|r| r.into_iter().next()?).collect())
    }

    /// Ends the write that waits, if any: what follows isn't part of it.
    fn settle(&mut self) -> Result<(), String> {
        match self.open.as_ref().map(|o| o.job.clone()) {
            Some(job) => self.finish(&job, false),
            None => Ok(()),
        }
    }

    /// `db::hides` in this database.
    fn hides(&mut self, text: &str) -> Result<bool, String> {
        db::hides(text, db::source_outside, self)
    }

    /// `f`, stopped by a cancel: also our own questions about the catalog can wait for someone's lock.
    fn gated<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T, String>) -> Result<T, String> {
        if !self.gate.start(&self.job) {
            return Err(CANCELLED.into());
        }
        let done = f(self);
        self.gate.end();
        if self.job.load(Ordering::Relaxed) { Err(CANCELLED.into()) } else { done }
    }

    /// Before a typed statement: the first one in `sql`, a transaction for it begun, and whether it has an effect
    /// outside of it. `write`: it was confirmed.
    fn prepare<'a>(&mut self, schema: &str, sql: &'a str, write: bool) -> Result<(&'a str, bool), String> {
        self.settle()?;
        let schema = if schema.is_empty() { self.schema.clone() } else { schema.to_string() };
        let sql = db::statement_at(Kind::Postgres, sql, 0).map_or("", |r| &sql[r]);
        let words = db::bare_words(Kind::Postgres, sql);
        if db::verb(&words) == "copy" {
            // `COPY … TO PROGRAM` runs a command on the server, also in a read-only transaction.
            return Err("COPY doesn't run here: it reads and writes files on the server".into());
        }
        if db::needs_no_transaction(Kind::Postgres, sql) {
            return Err(db::NO_TRANSACTION.into());
        }
        // A server that can't tell (one that only speaks PostgreSQL's protocol): as if it had. Not one that was stopped.
        let outside = db::outside(sql)
            || self.gated(|c| c.hides(&db::code(Kind::Postgres, sql, false))).or_else(|e| {
                let stopped = self.lost() || e == CANCELLED || e.starts_with("Stopped after");
                if stopped { Err(e) } else { Ok(true) }
            })?;
        let mut setup = format!("BEGIN READ {}; {LOCAL}", if write { "WRITE" } else { "ONLY" });
        if write {
            // Dirigent rolls back sooner. For a suspended computer or an answer that never came: the locks would stay.
            setup.push_str("; SET LOCAL idle_in_transaction_session_timeout = '90s'");
        }
        if !schema.is_empty() {
            // Before the role's own, which may have more than `public` (Supabase's `extensions`).
            setup.push_str(&format!(
                "; SELECT set_config('search_path', concat_ws(', ', {}, nullif(current_setting('search_path'), '')), true)",
                db::literal(Kind::Postgres, &db::quote(Kind::Postgres, &schema))
            ));
        }
        if let Err(e) = self.send(&setup) {
            let _ = self.roll_back();
            return Err(e);
        }
        Ok((sql, outside))
    }

    fn roll_back(&mut self) -> Result<(), String> {
        // Twice: a cancel that comes late hits the first one.
        // A lock taken by pg_advisory_lock outlives it.
        if self.send("ROLLBACK; SELECT pg_advisory_unlock_all()").or_else(|_| self.send("ROLLBACK")).is_err() {
            return Err("The server rolls back what it can, check whether the change was made".into());
        }
        Ok(())
    }

    /// Why a statement doesn't run without a confirmation: `WRITES`, or its syntax error (nothing to confirm in a typo).
    fn unconfirmed(&mut self, sql: &str) -> String {
        if !self.gate.start(&self.job) {
            return CANCELLED.into();
        }
        let text = sql.to_string();
        let parsed = self.conn.call(&self.pass, move |c| match c.prepare(&text) {
            Err(e) if e.code() == Some(&SqlState::SYNTAX_ERROR) => Err(e),
            _ => Ok(()),
        });
        self.gate.end();
        if self.job.load(Ordering::Relaxed) { CANCELLED.into() } else { parsed.err().unwrap_or(WRITES.into()) }
    }

    /// `read`, unless its job is cancelled before or meanwhile.
    fn run(&mut self, sql: &str, cap: usize, how: Rows) -> Result<(Page, u64), String> {
        if !self.gate.start(&self.job) {
            return Err(CANCELLED.into());
        }
        let page = self.read(sql, cap, how);
        self.gate.end();
        if self.job.load(Ordering::Relaxed) { Err(CANCELLED.into()) } else { page }
    }

    /// The first `cap` rows (and whether there are more), and how many rows changed. Needs a transaction.
    /// ponytail: what neither a cursor nor COPY takes (SHOW, EXPLAIN, CALL) is read into memory whole.
    fn read(&mut self, sql: &str, cap: usize, how: Rows) -> Result<(Page, u64), String> {
        // Refuses more than one statement, and knows the columns' types. The rows come as text by the simple protocol.
        // For a type of the database's own the driver asks with statements it keeps, and those get mixed up behind a
        // pooler: then it's without the types (the statement itself passed by then).
        let text = sql.to_string();
        self.send("SAVEPOINT dirigent")?;
        let statement = self.conn.call(&self.pass, move |c| match c.prepare(&text) {
            Err(e)
                if e.code().is_none_or(|code| {
                    [SqlState::DUPLICATE_PSTATEMENT, SqlState::INVALID_SQL_STATEMENT_NAME, SqlState::PROTOCOL_VIOLATION]
                        .contains(code)
                }) && !c.is_closed() =>
            {
                c.batch_execute("ROLLBACK TO SAVEPOINT dirigent").map(|()| None)
            }
            statement => statement.map(Some),
        })?;
        self.send("RELEASE SAVEPOINT dirigent")?;
        let columns = statement.as_ref().map_or(&[][..], |s| s.columns());
        let words = db::bare_words(Kind::Postgres, sql);
        let first = words.first().map_or("", String::as_str);
        let selects = sql.starts_with('(') || ["select", "values", "table", "with"].contains(&first);
        let with = first == "with";
        let fetch = if how == Rows::Cursor && selects && (statement.is_none() || !columns.is_empty()) {
            let declare = format!("DECLARE dirigent NO SCROLL CURSOR FOR {sql}");
            let declared = self.conn.call(&self.pass, move |c| match c.batch_execute(&declare) {
                // WITH … that changes rows, SELECT … INTO.
                Err(e) if with && e.code() == Some(&SqlState::FEATURE_NOT_SUPPORTED) => Ok(false),
                Err(e) if e.code() == Some(&SqlState::SYNTAX_ERROR) => Ok(false),
                done => done.map(|()| true),
            })?;
            if !declared {
                return Err(WRITES.into());
            }
            format!("FETCH {} FROM dirigent", cap + 1)
        } else {
            sql.to_string()
        };
        // RETURNING: it changes every row all the same, only fewer are sent, each with the count of all. (Not one with
        // a WITH of its own, which may not change rows inside another.)
        let mut page = Page {
            columns: columns.iter().map(|c| c.name().to_string()).collect(),
            numeric: columns.iter().map(|c| is_numeric(c.type_().name())).collect(),
            ..Default::default()
        };
        let bytes: Vec<bool> = columns.iter().map(|c| c.type_().name() == "bytea").collect();
        if how == Rows::Copy && selects && !columns.is_empty() {
            let (copy, bytes) = (format!("COPY ({sql}\n) TO STDOUT"), bytes.clone());
            self.send("SAVEPOINT dirigent")?;
            let copied = self.conn.call(&self.pass, move |c| {
                let answer = match c.copy_out(&copy) {
                    Ok(out) => Some(copied(out, cap, &bytes)?),
                    // It didn't start: nothing ran yet.
                    Err(e) if e.as_db_error().is_some() && e.code() != Some(&SqlState::QUERY_CANCELED) => None,
                    Err(e) => return Err(e),
                };
                if answer.is_none() {
                    c.batch_execute("ROLLBACK TO SAVEPOINT dirigent")?;
                }
                Ok(answer)
            })?;
            self.send("RELEASE SAVEPOINT dirigent")?;
            if let Some((rows, all)) = copied {
                (page.rows, page.more) = (rows.rows, rows.more);
                return Ok((page, all));
            }
        }
        let returning = !columns.is_empty() && ["insert", "update", "delete", "merge"].contains(&first);
        let (all, counted) = if returning {
            let few = format!("WITH dirigent AS ({sql}\n) SELECT *, count(*) OVER () FROM dirigent LIMIT {}", cap + 1);
            self.send("SAVEPOINT dirigent")?;
            let all = self.conn.call(&self.pass, move |c| match c.simple_query(&few) {
                // The table has a DO ALSO rule (or a conditional one): only as typed.
                // ponytail: then every row is read into memory.
                Err(e) if e.code() == Some(&SqlState::FEATURE_NOT_SUPPORTED) => {
                    c.batch_execute("ROLLBACK TO SAVEPOINT dirigent")?;
                    Ok((c.simple_query(&fetch)?, false))
                }
                all => Ok((all?, true)),
            })?;
            self.send("RELEASE SAVEPOINT dirigent")?;
            all
        } else {
            (self.conn.call(&self.pass, move |c| c.simple_query(&fetch))?, false)
        };
        let (mut kept, mut changed) = (0, 0u64);
        if let (true, Some(SimpleQueryMessage::Row(r))) =
            (counted, all.iter().find(|m| matches!(m, SimpleQueryMessage::Row(_))))
        {
            changed = r.get(r.len() - 1).and_then(|n| n.parse().ok()).unwrap_or(0);
        }
        for m in &all {
            match m {
                SimpleQueryMessage::Row(_) if page.rows.len() == cap => page.more = true,
                SimpleQueryMessage::Row(r) => {
                    let cells = (0..r.len() - usize::from(counted)).map(|i| r.get(i).map(Cow::Borrowed));
                    let row = shown(cells, &bytes, &mut kept);
                    page.rows.push(row);
                }
                SimpleQueryMessage::CommandComplete(n) if !counted => changed = *n,
                SimpleQueryMessage::RowDescription(names) if columns.is_empty() => {
                    page.columns = names.iter().map(|c| c.name().to_string()).collect();
                    page.numeric = vec![false; names.len()];
                }
                _ => {}
            }
        }
        Ok((page, changed))
    }
}

impl db::Catalog for Client {
    /// Only names: a definition waits for locks. Extensions' functions in C are most of all, and their source is no SQL:
    /// `outside` knows some by name.
    fn named(&mut self, text: &str) -> Result<Vec<db::Named>, String> {
        let text = db::literal(Kind::Postgres, text);
        let rows = self.rows(&format!(
            "SELECT p.oid, p.proname, false FROM pg_proc p JOIN pg_language l ON l.oid = p.prolang \
             JOIN pg_namespace n ON n.oid = p.pronamespace WHERE l.lanname NOT IN ('c', 'internal') \
             AND n.nspname NOT IN ('pg_catalog', 'information_schema') AND strpos({text}, lower(p.proname)) > 0 \
             UNION ALL SELECT c.oid, c.relname, true FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relkind = 'v' AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
             AND strpos({text}, lower(c.relname)) > 0"
        ))?;
        let named = |r: Vec<Option<String>>| {
            let [id, name, view] = <[_; 3]>::try_from(r).ok()?;
            Some(db::Named { id: id?, name: name?, view: view.as_deref() == Some("t") })
        };
        Ok(rows.into_iter().filter_map(named).collect())
    }

    fn sources(&mut self, of: &[db::Named]) -> Result<Vec<(bool, Option<String>)>, String> {
        let ids = |view: bool| {
            let ids: Vec<&str> = of.iter().filter(|n| n.view == view).map(|n| n.id.as_str()).collect();
            if ids.is_empty() { "0".to_string() } else { ids.join(", ") }
        };
        if self.job.load(Ordering::Relaxed) {
            return Err(CANCELLED.into());
        }
        // A body, and what the arguments left out are; one in BEGIN ATOMIC is only in the whole definition.
        let rows = self.rows(&format!(
            "SELECT false, l.lanname IN ('sql', 'plpgsql'), CASE WHEN l.lanpltrusted THEN concat_ws(E';\\n', \
             CASE p.prosrc WHEN '' THEN pg_get_functiondef(p.oid) ELSE p.prosrc END, \
             pg_get_expr(p.proargdefaults, 0)) END \
             FROM pg_proc p JOIN pg_language l ON l.oid = p.prolang WHERE p.oid IN ({}) \
             UNION ALL SELECT true, true, pg_get_viewdef(oid) FROM pg_class WHERE oid IN ({})",
            ids(false),
            ids(true)
        ))?;
        let source = |r: Vec<Option<String>>| {
            let [view, sql, text] = <[_; 3]>::try_from(r).ok()?;
            // Another language has other comments.
            let text = text.map(|t| if sql.as_deref() == Some("t") { db::without(Kind::Postgres, &t, &[]) } else { t });
            Some((view.as_deref() == Some("t"), text))
        };
        Ok(rows.into_iter().filter_map(source).collect())
    }
}

/// How `read` gets at a query's rows without holding all of them.
#[derive(Clone, Copy, PartialEq)]
enum Rows {
    /// It doesn't: there are few.
    Whole,
    /// The server stops after the ones shown. Not for a statement that writes.
    Cursor,
    /// The statement runs to its end, and what isn't shown is dropped as it comes.
    Copy,
}

/// A row's cells as they are shown; `kept`: the bytes kept so far.
fn shown<'a>(
    cells: impl Iterator<Item = Option<Cow<'a, str>>>,
    bytes: &[bool],
    kept: &mut usize,
) -> Vec<Option<String>> {
    let max = if *kept < FULL_BYTES { MAX_CELL } else { SHORT_CELL };
    let cell = |(i, text): (usize, Option<Cow<str>>)| {
        let text = text?;
        Some(match bytes.get(i) {
            // `\x` and two digits a byte.
            Some(true) => format!("(binary, {} B)", text.len().saturating_sub(2) / 2),
            _ => db::cut(&text, max),
        })
    };
    let row: Vec<Option<String>> = cells.enumerate().map(cell).collect();
    *kept += row.iter().flatten().map(String::len).sum::<usize>();
    row
}

/// The first `cap` rows of a COPY, and how many there were.
fn copied(mut out: postgres::CopyOutReader<'_>, cap: usize, bytes: &[bool]) -> Result<(Page, u64), postgres::Error> {
    // The reader wraps the driver's errors.
    let (mut page, mut all, mut kept, mut line) = (Page::default(), 0, 0, Vec::new());
    let mut failed = None;
    loop {
        line.clear();
        match out.read_until(b'\n', &mut line) {
            Ok(0) => break,
            Ok(_) if page.rows.len() < cap => {
                let text = String::from_utf8_lossy(&line);
                let cells = text.trim_end_matches('\n').split('\t').map(|c| copy_cell(c).map(Cow::Owned));
                page.rows.push(shown(cells, bytes, &mut kept));
            }
            Ok(_) => page.more = true,
            Err(e) => {
                failed = Some(e);
                break;
            }
        }
        all += 1;
    }
    // What fails after the last row (a foreign key, a trigger) comes only now; if nothing did, the driver complains
    // about the message that says so.
    let end = failed.is_none().then(|| out.fill_buf().err()).flatten();
    let driver = |e: std::io::Error| e.into_inner().and_then(|e| e.downcast::<postgres::Error>().ok()).map(|e| *e);
    match failed.and_then(driver).or_else(|| end.and_then(driver).filter(|e| e.as_db_error().is_some())) {
        Some(e) => Err(e),
        None => Ok((page, all)),
    }
}

/// A cell in COPY's text format; None: NULL.
fn copy_cell(cell: &str) -> Option<String> {
    if cell == "\\N" {
        return None;
    }
    let mut out = String::with_capacity(cell.len());
    let mut chars = cell.chars();
    while let Some(c) = chars.next() {
        out.push(match c {
            '\\' => match chars.next() {
                Some('b') => '\u{8}',
                Some('f') => '\u{c}',
                Some('n') => '\n',
                Some('r') => '\r',
                Some('t') => '\t',
                Some('v') => '\u{b}',
                Some(c) => c,
                None => break,
            },
            c => c,
        });
    }
    Some(out)
}

impl Db for Client {
    fn lost(&self) -> bool {
        self.conn.lost
    }

    /// The project's schema, if it's there (a first migration may still have to create it), else the role's.
    fn database(&mut self) -> String {
        let sql = format!(
            "SELECT coalesce((SELECT nspname FROM pg_namespace WHERE nspname = {}), current_schema())",
            db::literal(Kind::Postgres, &self.schema)
        );
        self.strings(&sql).ok().and_then(|s| s.into_iter().next()).unwrap_or_default()
    }

    /// The schemas of the database it's connected to.
    fn databases(&mut self) -> Result<Vec<String>, String> {
        self.strings(
            "SELECT nspname FROM pg_namespace WHERE nspname !~ '^pg_' AND nspname <> 'information_schema' ORDER BY nspname",
        )
    }

    fn tables(&mut self, schema: &str) -> Result<Vec<Table>, String> {
        let rows = self.rows(&format!(
            "SELECT c.relname, c.relkind IN ('v', 'm'), c.reltuples::bigint FROM pg_class c \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = {} AND c.relkind IN ('r', 'p', 'f', 'v', 'm') ORDER BY c.relname",
            db::literal(Kind::Postgres, schema)
        ))?;
        let table = |r: Vec<Option<String>>| {
            let [name, view, rows] = <[_; 3]>::try_from(r).ok()?;
            let view = view.as_deref() == Some("t");
            // -1: not counted yet.
            Some(Table { name: name?, view, rows: rows.and_then(|n| n.parse().ok()).filter(|_| !view) })
        };
        Ok(rows.into_iter().filter_map(table).collect())
    }

    fn page(
        &mut self,
        schema: &str,
        table: &str,
        view: &View,
        offset: usize,
        sql: &mut String,
    ) -> Result<Page, String> {
        self.settle()?;
        let class = db::regclass(schema, table);
        let key = self.strings(&format!(
            "SELECT a.attname FROM pg_index i CROSS JOIN LATERAL unnest(i.indkey) WITH ORDINALITY k(n, o) \
             JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.n \
             WHERE i.indisprimary AND i.indrelid = {class} ORDER BY k.o"
        ))?;
        let searched = match view.filter.is_empty() {
            true => Vec::new(),
            // Binary columns show only their size: nothing to search.
            false => self.strings(&format!(
                "SELECT attname FROM pg_attribute WHERE attrelid = {class} AND attnum > 0 AND NOT attisdropped \
                 AND atttypid <> 'bytea'::regtype ORDER BY attnum"
            ))?,
        };
        // Opening a view is only a click, and what a function in it does may stay.
        let view_of = format!("SELECT pg_get_viewdef(oid) FROM pg_class WHERE oid = {class} AND relkind = 'v'");
        let risky = self.gated(|c| match c.strings(&view_of)?.first() {
            Some(text) => Ok(db::source_outside(&text.to_lowercase(), true) || c.hides(text)?),
            None => Ok(false),
        })?;
        if risky {
            return Err(db::RISKY_VIEW.into());
        }
        *sql = db::page_sql(Kind::Postgres, schema, table, &key, view, &searched, offset);
        let begun = self.send(&format!("BEGIN READ ONLY; {LOCAL}"));
        let page = begun.and_then(|()| self.run(sql, PAGE, Rows::Whole));
        let _ = self.roll_back();
        Ok(page?.0)
    }

    fn query(&mut self, schema: &str, sql: &str) -> Result<Page, String> {
        let (sql, outside) = self.prepare(schema, sql, false)?;
        let page = match only_reads(sql) && !outside {
            true => self.run(sql, QUERY_ROWS, Rows::Cursor),
            false => Err(self.unconfirmed(sql)),
        };
        let _ = self.roll_back();
        Ok(page?.0)
    }

    fn write(&mut self, schema: &str, sql: &str) -> Result<Page, String> {
        let (sql, outside) = self.prepare(schema, sql, true)?;
        match self.run(sql, QUERY_ROWS, Rows::Copy) {
            Ok((mut page, changed)) => {
                let returned = !page.columns.is_empty();
                let counts =
                    ["insert", "update", "delete", "merge"].contains(&db::verb(&db::bare_words(Kind::Postgres, sql)));
                if page.more && counts {
                    page.note = Some(format!("{changed} rows changed, the first {} are shown", page.rows.len()).into());
                }
                self.open = Some(Open { job: self.job.clone(), outside });
                Ok(if returned { page } else { db::outcome(Kind::Postgres, sql, changed) })
            }
            Err(e) => Err(match self.roll_back() {
                Ok(()) if outside => format!("{e}. {KEPT}"),
                Ok(()) => e,
                Err(why) => format!("{e}. {why}"),
            }),
        }
    }

    fn waits(&self, job: &Job) -> bool {
        self.open.as_ref().is_some_and(|o| Arc::ptr_eq(&o.job, job))
    }

    fn finish(&mut self, job: &Job, commit: bool) -> Result<(), String> {
        if !self.waits(job) {
            return if commit { Err("Too late: it was rolled back".into()) } else { Ok(()) };
        }
        let outside = self.open.take().is_some_and(|o| o.outside);
        if !commit {
            self.roll_back()?;
            return match outside {
                true => Err(KEPT.into()),
                false => Ok(()),
            };
        }
        // COMMIT of a transaction that failed meanwhile rolls back without an error; any query in it says so.
        let done = self.send("SELECT 1").and_then(|()| self.send("COMMIT"));
        if done.is_ok() {
            let _ = self.send("SELECT pg_advisory_unlock_all()");
        }
        done.map_err(|e| {
            if self.lost() {
                return format!("COMMIT failed, check whether the change was made: {e}");
            }
            let _ = self.roll_back();
            format!("COMMIT failed, nothing changed: {e}")
        })
    }

    fn set_job(&mut self, job: Job) {
        self.job = job;
    }

    fn container(&self) -> Option<&str> {
        self.container.as_deref()
    }

    fn halt(&self) -> Arc<dyn Halt> {
        self.gate.clone()
    }
}

/// Whether a typed statement runs without a confirmation: known to read, or undone by the rollback after it. (Unless it
/// has an effect outside the transaction: `prepare`.)
fn only_reads(sql: &str) -> bool {
    let words = db::bare_words(Kind::Postgres, sql);
    let known = [
        "", "select", "with", "values", "table", "show", "explain", "set", "reset", "begin", "start", "commit", "end",
        "rollback", "abort",
    ];
    (sql.starts_with('(') || known.contains(&words.first().map_or("", String::as_str)))
        && !db::calls(&sql.to_ascii_lowercase(), |f| f == "pg_notify")
}

fn is_numeric(name: &str) -> bool {
    matches!(name, "int2" | "int4" | "int8" | "float4" | "float8" | "numeric" | "oid" | "money")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "takes as long as the time limit"]
    fn a_silent_server_isnt_waited_for_forever() {
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = silent.local_addr().unwrap().port();
        let t = Target { kind: Kind::Postgres, host: "127.0.0.1".into(), port, user: "u".into(), ..Default::default() };
        assert!(connect(&t, None).err().unwrap().contains("doesn't answer"));
    }

    /// A paused container, a hung proxy: the socket stays open.
    #[test]
    #[ignore = "needs a server in DIRIGENT_TEST_PG, takes as long as the time limit"]
    fn live_a_server_that_goes_silent_is_given_up_on() {
        use std::io::{Read, Write};
        let t = db::parse_url(&std::env::var("DIRIGENT_TEST_PG").unwrap()).unwrap();
        let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (port, real) = (proxy.local_addr().unwrap().port(), t.port);
        let silent = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let quiet = silent.clone();
        std::thread::spawn(move || {
            for a in proxy.incoming().map_while(Result::ok) {
                let b = std::net::TcpStream::connect(("127.0.0.1", real)).unwrap();
                for (mut from, mut to) in [(a.try_clone().unwrap(), b.try_clone().unwrap()), (b, a)] {
                    let quiet = quiet.clone();
                    std::thread::spawn(move || {
                        let mut buf = [0; 4096];
                        while let Ok(n @ 1..) = from.read(&mut buf) {
                            if !quiet.load(Ordering::Relaxed) && to.write_all(&buf[..n]).is_err() {
                                return;
                            }
                        }
                    });
                }
            }
        });
        let mut c = connect(&Target { port, ..t }, None).unwrap();
        assert_eq!(c.query("", "SELECT 1").unwrap().rows.len(), 1);
        silent.store(true, Ordering::Relaxed);
        let started = std::time::Instant::now();
        assert!(c.query("", "SELECT 1").unwrap_err().contains("doesn't answer"));
        assert!(c.lost() && started.elapsed() < Duration::from_secs(SILENCE + 5));
    }

    /// The most memory this process had, in KB (0 where there is no /proc).
    fn peak() -> i64 {
        let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        let line = status.lines().find_map(|l| l.strip_prefix("VmHWM:"));
        line.and_then(|l| l.split_whitespace().next()?.parse().ok()).unwrap_or(0)
    }

    fn live() -> (postgres::Client, Target) {
        let url = std::env::var("DIRIGENT_TEST_PG").unwrap();
        let admin = postgres::Client::connect(url.split('?').next().unwrap(), postgres::NoTls).unwrap();
        (admin, db::parse_url(&url).unwrap())
    }

    /// `DIRIGENT_TEST_PG=postgresql://postgres:test@127.0.0.1:33308/shop`; in tables of its own it creates and drops.
    #[test]
    #[ignore = "needs a server in DIRIGENT_TEST_PG"]
    fn live_postgres() {
        let (mut admin, t) = live();
        admin
            .batch_execute(
                "DROP SCHEMA IF EXISTS \"Probe s\" CASCADE; CREATE SCHEMA \"Probe s\"; SET search_path TO \"Probe s\"; \
                 CREATE TYPE mood AS ENUM ('ok', 'bad'); \
                 CREATE TABLE \"T q\" (b int, a int, name text, raw bytea, m mood, n numeric(10,2) DEFAULT 1.5, \
                 PRIMARY KEY (a, b)); COMMENT ON COLUMN \"T q\".name IS 'its name'; \
                 INSERT INTO \"T q\" SELECT g, g % 2, 'Name ' || g, '\\x0102', 'ok' FROM generate_series(1, 2000) g; \
                 CREATE UNIQUE INDEX \"by name\" ON \"T q\" (lower(name)) WHERE a = 1; \
                 CREATE VIEW v AS SELECT 1 AS one; CREATE SEQUENCE sq; ANALYZE \"T q\"; \
                 CREATE FUNCTION sneaky() RETURNS int LANGUAGE plpgsql AS $$ BEGIN SET transaction_read_only = off; \
                 DELETE FROM \"T q\"; RETURN 1; END $$; \
                 CREATE PROCEDURE commits() LANGUAGE plpgsql AS $$ BEGIN DELETE FROM \"T q\"; COMMIT; END $$",
            )
            .unwrap();
        let mut count = |what: &str| -> i64 {
            admin.query_one(&format!("SELECT count(*) FROM \"Probe s\".\"T q\" WHERE {what}"), &[]).unwrap().get(0)
        };
        let s = "Probe s";
        let mut c = connect(&t, None).unwrap();
        assert_eq!(c.database(), "public");
        let ssl = c.strings("SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()").unwrap();
        assert_eq!(ssl, [if t.tls == Tls::Off { "f" } else { "t" }]);
        assert!(c.databases().unwrap().iter().any(|d| d == s));
        // The project's own schema, also for a statement with none chosen; a missing one changes nothing.
        let mut own = connect(&Target { schema: s.into(), ..t.clone() }, None).unwrap();
        assert_eq!(own.database(), s);
        assert_eq!(own.query("", "SELECT count(*) FROM \"T q\"").unwrap().rows[0][0].as_deref(), Some("2000"));
        let mut missing = connect(&Target { schema: "it's not there".into(), ..t.clone() }, None).unwrap();
        assert_eq!(missing.database(), "public");
        assert_eq!(missing.query("", "SELECT 1").unwrap().rows.len(), 1);
        let tables = c.tables(s).unwrap();
        assert_eq!(tables[0], Table { name: "T q".into(), view: false, rows: Some(2000) });
        assert_eq!((tables[1].name.as_str(), tables[1].view), ("v", true));

        // A page: the key's order, a sort, a filter with characters of its own.
        let mut sql = String::new();
        let p = c.page(s, "T q", &View::default(), 0, &mut sql).unwrap();
        assert_eq!((p.rows.len(), p.more), (PAGE, true));
        assert_eq!(
            p.rows[0].iter().map(|c| c.as_deref().unwrap()).collect::<Vec<_>>(),
            ["2", "0", "Name 2", "(binary, 2 B)", "ok", "1.50"]
        );
        assert_eq!(p.numeric, [true, true, false, false, false, true]);
        let view = View { sort: Some(("b".into(), true)), filter: "nAME 199".into() };
        let p = c.page(s, "T q", &view, 0, &mut sql).unwrap();
        assert_eq!((p.rows.len(), p.rows[0][2].as_deref()), (11, Some("Name 1999")));
        let none = View { sort: None, filter: "%'\\".into() };
        assert!(c.page(s, "T q", &none, 0, &mut sql).unwrap().rows.is_empty());
        let p = c.query("", &db::columns_sql(Kind::Postgres, s, "T q")).unwrap();
        assert_eq!(
            p.rows[2].iter().map(|c| c.as_deref().unwrap_or("-")).collect::<Vec<_>>(),
            ["name", "text", "YES", "-", "", "its name"]
        );
        let p = c.query("", &db::indexes_sql(Kind::Postgres, s, "T q")).unwrap();
        assert_eq!(p.rows[0][1].as_deref(), Some("a, b"));
        assert_eq!(
            p.rows[1].iter().map(|c| c.as_deref().unwrap()).collect::<Vec<_>>(),
            ["by name", "lower(name)", "YES", "btree", "(a = 1)"]
        );

        // Typed queries: the schema, the row limit, only the first statement.
        let p = c.query(s, "SELECT * FROM \"T q\" -- all").unwrap();
        assert_eq!((p.rows.len(), p.more), (QUERY_ROWS, true));
        assert_eq!(c.query(s, "WITH x AS (SELECT 1 AS one) SELECT * FROM x").unwrap().rows.len(), 1);
        assert_eq!(c.query(s, "(SELECT 1) UNION (SELECT 2)").unwrap().rows.len(), 2);
        assert_eq!(
            c.query(s, "SHOW search_path").unwrap().rows[0][0].as_deref(),
            Some("\"Probe s\", \"$user\", public")
        );
        assert_eq!(c.query(s, "SELECT $$a;b$$; DELETE FROM \"T q\"").unwrap().rows[0][0].as_deref(), Some("a;b"));
        assert!(c.query(s, "SELECT nothing").unwrap_err().contains("nothing"));

        // Writes: refused, whatever they try.
        for sql in [
            "DELETE FROM \"T q\"",
            "WITH d AS (DELETE FROM \"T q\" RETURNING 1) SELECT * FROM d",
            "DROP TABLE \"T q\"",
            "EXPLAIN ANALYZE DELETE FROM \"T q\"",
            "DO $$ BEGIN DELETE FROM \"T q\"; END $$",
            "DO $$ BEGIN COPY (SELECT 1) TO PROGRAM 'cat'; END $$",
            "CALL commits()",
            "SELECT setval('sq', 500)",
            "SELECT pg_terminate_backend(0)",
            "SELECT pg_notify('a', 'b')",
            "NOTIFY a",
            "REINDEX TABLE \"T q\"",
            "LOCK TABLE \"T q\"",
            "ANALYZE \"T q\"",
            "CHECKPOINT",
            "LOAD 'plpgsql'",
            "PREPARE x AS SELECT 1",
            "WITH d AS (UPDATE \"T q\" SET n = 1 RETURNING 1) SELECT replace('a', 'a', 'b') FROM d",
        ] {
            assert_eq!(c.query(s, sql), Err(WRITES.to_string()), "{sql}");
        }
        assert!(c.query(s, "SELCT 1").unwrap_err().contains("syntax"));
        // PostgreSQL's own reason, not a confirmation.
        let join = "SELECT * FROM \"T q\" x FULL JOIN \"T q\" y ON x.b < y.b";
        assert!(c.query(s, join).unwrap_err().contains("FULL JOIN"));
        // Reads with the words of a write, still cut at the row limit.
        let p = c
            .query(s, "WITH x AS (SELECT * FROM \"T q\") SELECT replace(name, 'N', 'n') FROM x WHERE name <> 'delete'");
        assert!(p.unwrap().more);
        // A pooler's session where the driver's names are taken: without the types.
        let mut pooled = connect(&t, None).unwrap();
        let taken: String = (0..3000).map(|i| format!("PREPARE s{i} AS SELECT 1;")).collect();
        pooled.send(&taken).unwrap();
        let p = pooled.query(s, "SELECT b, m FROM \"T q\"").unwrap();
        assert_eq!((p.columns.join(","), p.rows.len(), p.more), ("b,m".to_string(), QUERY_ROWS, true));
        assert_eq!(pooled.page(s, "T q", &View::default(), 0, &mut sql).unwrap().rows.len(), PAGE);
        assert_eq!(pooled.query(s, "DELETE FROM \"T q\""), Err(WRITES.to_string()));
        assert_eq!(pooled.query(s, "SELECT * INTO nt FROM \"T q\""), Err(WRITES.to_string()));
        assert!(pooled.query(s, "SELECT m FROM \"T q\"; SELECT 1").is_ok(), "only the first");
        drop(pooled);
        for sql in [
            "SELECT sneaky()",
            "DO $$ BEGIN COMMIT; DELETE FROM \"T q\"; END $$",
            "DO $$ BEGIN PERFORM set_config('transaction_read_only', 'off', true); DELETE FROM \"T q\"; END $$",
            "COPY \"T q\" TO PROGRAM 'cat'",
            "/* x */ COPY \"T q\" FROM STDIN",
        ] {
            assert!(c.query(s, sql).is_err(), "{sql}");
        }
        for sql in ["SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE", "SET TRANSACTION READ WRITE", "COMMIT"] {
            let _ = c.query(s, sql);
            assert_eq!(c.query(s, "DELETE FROM \"T q\""), Err(WRITES.to_string()), "{sql}");
        }
        assert_eq!(count("true"), 2000);

        // Confirmed: seen by others only after the commit.
        let update = "UPDATE \"T q\" SET n = 9 WHERE b <= 3; DELETE FROM \"T q\"";
        let p = c.write(s, update).unwrap();
        assert_eq!((p.columns[0].as_str(), p.rows[0][0].as_deref()), (db::CHANGED, Some("3")));
        let job = c.job.clone();
        assert!(c.waits(&job) && count("n = 9") == 0);
        c.finish(&job, false).unwrap();
        assert!(c.finish(&job, true).is_err());
        assert_eq!(count("n = 9"), 0);
        c.write(s, update).unwrap();
        c.finish(&job, true).unwrap();
        assert_eq!((count("n = 9"), count("true")), (3, 2000));
        let p = c.write(s, "DELETE FROM \"T q\" WHERE b = 1 RETURNING b, name").unwrap();
        assert_eq!(p.rows, [[Some("1".to_string()), Some("Name 1".to_string())]]);
        let typed = "WITH d AS (DELETE FROM \"T q\" WHERE b = 2 RETURNING *) INSERT INTO \"T q\" SELECT * FROM d WHERE b = 0 RETURNING b";
        assert!(c.write(s, typed).unwrap().rows.is_empty());
        // Every row is changed, not only those shown.
        let typed = "UPDATE \"T q\" SET n = 8 RETURNING b, b, name -- all";
        let p = c.write(s, typed).unwrap();
        assert_eq!((p.columns.join(","), p.rows.len(), p.more), ("b,b,name".to_string(), QUERY_ROWS, true));
        assert_eq!((p.numeric.len(), p.rows[0].len()), (3, 3));
        let all = "2000 rows changed, the first 1000 are shown";
        assert_eq!(p.note.as_deref(), Some(all));
        assert_eq!(
            c.rows("SELECT count(*) FROM \"Probe s\".\"T q\" WHERE n = 8").unwrap()[0][0].as_deref(),
            Some("2000")
        );
        // DDL too. Another statement or a table's page rolls it back.
        c.write(s, "DROP TABLE \"T q\"").unwrap();
        assert!(c.waits(&job));
        assert_eq!(c.query(s, "SELECT count(*) FROM \"T q\"").unwrap().rows[0][0].as_deref(), Some("2000"));
        c.write(s, "DELETE FROM \"T q\"").unwrap();
        assert_eq!(c.page(s, "T q", &View::default(), 0, &mut sql).unwrap().rows.len(), PAGE);
        // Failed ones leave nothing behind, not even a transaction.
        assert!(c.write(s, "UPDATE \"T q\" SET n = 1 / (b - 5)").unwrap_err().contains("zero"));
        assert!(!c.waits(&job));
        // One that failed while it waited doesn't say it's committed.
        c.write(s, "DELETE FROM \"T q\"").unwrap();
        assert!(c.send("SELECT 1/0").is_err());
        assert!(c.finish(&job, true).unwrap_err().contains("nothing changed"));
        assert_eq!(count("true"), 2000);

        // A name can't get out of its quotes, whatever the role's standard_conforming_strings.
        let evil = "x\\'; ROLLBACK; DROP SCHEMA \"Probe s\" CASCADE; --";
        c.send("SET standard_conforming_strings = off").unwrap();
        assert!(c.tables(evil).unwrap().is_empty());
        assert!(c.page(evil, "t", &View::default(), 0, &mut sql).is_err());
        c.send("RESET standard_conforming_strings").unwrap();
        assert_eq!(c.tables(s).unwrap().len(), 2);
        // The server ends a write's transaction itself if we can't.
        assert_eq!(c.write(s, "SHOW idle_in_transaction_session_timeout").unwrap().rows[0][0].as_deref(), Some("90s"));
        // What a rollback keeps is said, and what can't run here.
        c.write(s, "SELECT setval('sq', 500)").unwrap();
        assert!(c.finish(&job, false).unwrap_err().contains("not everything"));
        assert!(
            c.write(s, "SELECT setval('sq', 60), 1 / (a - 1) FROM \"T q\"").unwrap_err().contains("not everything")
        );
        assert!(c.write(s, "CALL commits()").is_err());
        assert_eq!(c.write(s, "VACUUM"), Err(db::NO_TRANSACTION.to_string()));
        assert_eq!(count("true"), 2000);
        // Nothing stays on the session for a pooler's next client: neither settings nor locks.
        c.query(s, "SELECT pg_advisory_lock(7)").unwrap();
        c.query(s, "SELECT 1 FROM nothing").unwrap_err();
        let seen = |c: &mut Client, sql: &'static str| match &c.conn.call("", move |c| c.simple_query(sql)).unwrap()[1]
        {
            SimpleQueryMessage::Row(r) => r.get(0).unwrap().to_string(),
            m => panic!("{m:?}"),
        };
        assert_eq!(seen(&mut c, "SHOW statement_timeout"), "0");
        assert_eq!(seen(&mut c, "SHOW default_transaction_read_only"), "off");
        assert_eq!(seen(&mut c, "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory'"), "0");
        c.write(s, "WITH d AS (UPDATE \"T q\" SET a = a WHERE b = 9) SELECT pg_advisory_lock(8)").unwrap();
        c.finish(&job, true).unwrap();
        assert_eq!(seen(&mut c, "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory'"), "0");
        // The tree's queries leave a waiting write alone.
        c.write(s, "DELETE FROM \"T q\" WHERE b = 9").unwrap();
        c.tables(s).unwrap();
        c.finish(&job, true).unwrap();
        assert_eq!(count("true"), 1999);

        // Cancel, before its turn too; then on.
        for write in [false, true] {
            c.job = Job::default();
            let (halt, job) = (c.halt(), c.job.clone());
            let cancel = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(500));
                halt.cancel(&job)
            });
            let slow = "UPDATE \"T q\" SET n = 7 WHERE pg_sleep(0.05) IS NOT NULL";
            let started = std::time::Instant::now();
            let r = if write { c.write(s, slow) } else { c.query(s, "SELECT pg_sleep(9)") };
            assert_eq!(r, Err(CANCELLED.to_string()));
            assert!(started.elapsed() < Duration::from_secs(3));
            cancel.join().unwrap().unwrap();
            assert_eq!(c.write(s, "DELETE FROM \"T q\""), Err(CANCELLED.to_string()));
        }
        c.job = Job::default();
        assert_eq!((count("n = 7"), count("true")), (0, 1999));
        assert_eq!(c.query(s, "SELECT 1").unwrap().rows.len(), 1);
        // The time limit, which a typed SET doesn't lift.
        c.query(s, "SET statement_timeout = 0").unwrap();
        assert_eq!(c.query(s, "SELECT pg_sleep(30)"), Err(format!("Stopped after {TIMEOUT} s")));
        // Disconnected: nothing starts anymore, and an open write isn't committed.
        c.write(s, "DELETE FROM \"T q\"").unwrap();
        c.halt().close();
        drop(c);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(count("true"), 1999);
        // A connection the server ended.
        let mut c = connect(&t, None).unwrap();
        let pid = c.strings("SELECT pg_backend_pid()").unwrap().remove(0);
        admin.batch_execute(&format!("SELECT pg_terminate_backend({pid})")).unwrap();
        assert!(c.query(s, "SELECT 1").is_err());
        let _ = c.query(s, "SELECT 1");
        assert!(c.lost());
        // A wrong password doesn't show.
        let e = connect(&Target { pass: "secret-x".into(), ..t.clone() }, None).err().unwrap();
        assert!(e.contains("password authentication failed") && !e.contains("secret-x"), "{e}");
        admin.batch_execute("DROP SCHEMA \"Probe s\" CASCADE").unwrap();
    }

    /// Like `live_postgres`, in a schema of its own.
    #[test]
    #[ignore = "needs a server in DIRIGENT_TEST_PG"]
    fn live_postgres_hidden_effects() {
        let (mut admin, t) = live();
        let (s, mut c) = ("probe_hidden", connect(&t, None).unwrap());
        admin
            .batch_execute(
                "DROP SCHEMA IF EXISTS probe_hidden CASCADE; CREATE SCHEMA probe_hidden; \
                 SET search_path TO probe_hidden; CREATE SEQUENCE hidden_seq; CREATE TABLE ht AS SELECT 1 AS a; \
                 CREATE FUNCTION \"Takes One\"() RETURNS bigint LANGUAGE plpgsql AS \
                 $$ BEGIN RETURN nextval('probe_hidden.hidden_seq'); END $$; \
                 CREATE FUNCTION takes_too() RETURNS bigint LANGUAGE sql BEGIN ATOMIC SELECT \"Takes One\"(); END; \
                 CREATE FUNCTION plain_double(i int) RETURNS int LANGUAGE sql AS 'SELECT i * 2'; \
                 CREATE VIEW risky_view AS SELECT takes_too() AS id; CREATE VIEW nested_view AS SELECT * FROM risky_view; \
                 CREATE VIEW plain_view AS SELECT plain_double(a) AS b FROM ht; \
                 CREATE FUNCTION by_default(i bigint DEFAULT nextval('probe_hidden.hidden_seq')) RETURNS bigint \
                 LANGUAGE sql AS 'SELECT i -- the id'; \
                 CREATE FUNCTION to_file() RETURNS int LANGUAGE plpgsql AS \
                 $$ BEGIN COPY (SELECT 1)\nTO\n'/tmp/dirigent-probe'; RETURN 1; END $$; \
                 CREATE FUNCTION copyright_line() RETURNS text LANGUAGE plpgsql SET search_path TO 'public' AS \
                 $$ BEGIN -- on a copy of the row\n IF 'a' IS DISTINCT FROM 'b' THEN RETURN 'c'; END IF; END $$; \
                 CREATE VIEW copies AS SELECT a AS copy, copyright_line() AS c FROM ht WHERE a IS DISTINCT FROM '5'",
            )
            .unwrap();
        let taken = |admin: &mut postgres::Client| -> bool {
            admin.query_one("SELECT is_called FROM probe_hidden.hidden_seq", &[]).unwrap().get(0)
        };
        for sql in [
            "SELECT \"Takes One\"()",
            "SELECT probe_hidden.takes_too()",
            "SELECT by_default()",
            "SELECT to_file()",
            "SELECT * FROM risky_view",
            "SELECT * FROM nested_view -- all",
            "WITH x AS (SELECT * FROM nested_view) SELECT * FROM x",
        ] {
            assert_eq!(c.query(s, sql), Err(WRITES.to_string()), "{sql}");
        }
        let mut sql = String::new();
        for view in ["risky_view", "nested_view"] {
            assert_eq!(c.page(s, view, &View::default(), 0, &mut sql), Err(db::RISKY_VIEW.to_string()));
            assert_eq!(c.query("", &db::columns_sql(Kind::Postgres, s, view)).unwrap().rows.len(), 1);
        }
        assert!(!taken(&mut admin));
        // What only reads isn't asked about.
        assert_eq!(c.query(s, "SELECT plain_double(a), 'takes_too()' FROM ht").unwrap().rows.len(), 1);
        assert_eq!(c.query(s, "SELECT * FROM plain_view").unwrap().rows, [[Some("2".to_string())]]);
        assert_eq!(c.page(s, "plain_view", &View::default(), 0, &mut sql).unwrap().rows.len(), 1);
        assert_eq!(c.query(s, "SELECT * FROM copies -- takes_too()").unwrap().rows.len(), 1);
        assert_eq!(c.page(s, "copies", &View::default(), 0, &mut sql).unwrap().rows.len(), 1);
        // A view someone has locked holds up only who reads it, and a cancel ends that.
        admin.batch_execute("BEGIN; LOCK TABLE probe_hidden.ht IN ACCESS EXCLUSIVE MODE").unwrap();
        let started = std::time::Instant::now();
        assert_eq!(c.query(s, "SELECT 1 AS plain_view_total").unwrap().rows.len(), 1);
        let (halt, job) = (c.halt(), c.job.clone());
        let cancel = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            halt.cancel(&job)
        });
        assert_eq!(c.query(s, "SELECT * FROM plain_view"), Err(CANCELLED.to_string()));
        assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
        cancel.join().unwrap().unwrap();
        admin.batch_execute("ROLLBACK").unwrap();
        c.job = Job::default();
        // Confirmed, it runs, and Roll back says that something stays.
        let job = c.job.clone();
        assert_eq!(c.write(s, "SELECT * FROM nested_view").unwrap().rows.len(), 1);
        assert!(c.finish(&job, false).unwrap_err().contains("not everything"));
        assert!(taken(&mut admin));
        c.write(s, "DO $$ BEGIN PERFORM probe_hidden.takes_too(); END $$").unwrap();
        assert!(c.finish(&job, false).unwrap_err().contains("not everything"));
        c.write(s, "UPDATE ht SET a = plain_double(a)").unwrap();
        c.finish(&job, false).unwrap();
        admin.batch_execute("DROP SCHEMA probe_hidden CASCADE").unwrap();
    }

    /// Like `live_postgres`, in a schema of its own.
    #[test]
    #[ignore = "needs a server in DIRIGENT_TEST_PG"]
    fn live_postgres_returning() {
        let (mut admin, t) = live();
        let (s, mut c) = ("probe_returning", connect(&t, None).unwrap());
        // A rule that does something else as well: PostgreSQL has no such statement inside another.
        admin
            .batch_execute(
                "DROP SCHEMA IF EXISTS probe_returning CASCADE; CREATE SCHEMA probe_returning; \
                 SET search_path TO probe_returning; CREATE TABLE seen (b int); CREATE TABLE ruled AS SELECT generate_series(1, 2000) AS b; \
                 CREATE RULE also AS ON UPDATE TO ruled DO ALSO INSERT INTO seen VALUES (new.b)",
            )
            .unwrap();
        let p = c.write(s, "UPDATE ruled SET b = b WHERE b < 3 RETURNING b").unwrap();
        assert_eq!((p.rows.len(), p.more, p.note), (2, false, None));
        let p = c.write(s, "UPDATE ruled SET b = b RETURNING b").unwrap();
        assert_eq!(
            (p.rows.len(), p.more, p.note.as_deref()),
            (QUERY_ROWS, true, Some("2000 rows changed, the first 1000 are shown"))
        );
        assert_eq!(c.rows("SELECT count(*) FROM probe_returning.seen").unwrap()[0][0].as_deref(), Some("2000"));
        c.finish(&c.job.clone(), false).unwrap();
        // One that starts with WITH: all of it runs, and only what is shown is kept.
        let typed =
            "WITH d AS (DELETE FROM ruled RETURNING b) INSERT INTO seen SELECT b FROM d RETURNING b, repeat('x', 9)";
        let ruled = "WITH d AS (UPDATE ruled SET b = b RETURNING b) SELECT * FROM d";
        assert!(c.write(s, ruled).unwrap_err().contains("rule"), "PostgreSQL's own refusal");
        admin.batch_execute("SET search_path TO probe_returning; DROP RULE also ON ruled").unwrap();
        let p = c.write(s, typed).unwrap();
        assert_eq!((p.columns.join(","), p.rows.len(), p.more), ("b,repeat".to_string(), QUERY_ROWS, true));
        assert_eq!(
            (p.numeric, p.note.as_deref()),
            (vec![true, false], Some("2000 rows changed, the first 1000 are shown"))
        );
        assert_eq!(c.rows("SELECT count(*) FROM probe_returning.seen").unwrap()[0][0].as_deref(), Some("2000"));
        // The same text as without COPY, whatever is in it.
        let odd =
            "E'a\\tb\\nc\\\\N\\r' AS a, NULL AS b, '' AS c, '\\N' AS d, '\\x00ff'::bytea AS e, true AS f, 'ž' AS g";
        let read = c.query(s, &format!("SELECT {odd}")).unwrap();
        let p = c.write(s, &format!("WITH d AS (DELETE FROM ruled) SELECT {odd}")).unwrap();
        assert_eq!((&p.columns, &p.rows), (&read.columns, &read.rows));
        assert_eq!(p.rows[0][..4], [Some("a\tb\nc\\N\r".into()), None, Some(String::new()), Some("\\N".into())]);
        // An error while the rows come, and one after the last of them.
        let e = c.write(s, "WITH d AS (DELETE FROM ruled RETURNING b) SELECT 1 / (b - 1999) FROM d").unwrap_err();
        assert!(e.contains("zero"), "{e}");
        admin
            .batch_execute(
                "CREATE TABLE parent (id int PRIMARY KEY); INSERT INTO parent VALUES (1); \
                 CREATE TABLE child (id int REFERENCES parent); INSERT INTO child VALUES (1)",
            )
            .unwrap();
        let e = c.write(s, "WITH d AS (DELETE FROM parent RETURNING id) SELECT * FROM d").unwrap_err();
        assert!(e.contains("foreign key"), "{e}");
        assert_eq!(c.query(s, "SELECT count(*) FROM ruled").unwrap().rows[0][0].as_deref(), Some("2000"));
        // Not a quarter of it is in memory at any time.
        let big = "WITH d AS (DELETE FROM ruled WHERE b = 1) SELECT repeat('x', 1000) FROM generate_series(1, 300000)";
        let before = peak();
        assert_eq!(c.write(s, big).unwrap().rows.len(), QUERY_ROWS);
        assert!(peak() - before < 75 << 10, "{} KB", peak() - before);
        drop(c);
        admin.batch_execute("DROP SCHEMA probe_returning CASCADE").unwrap();
    }
}
