//! The Database panel's SQLite client. Each query opens the file, read-only, and closes it again: nothing it set stays,
//! and a file replaced meanwhile (a fresh migration) is the one read. A confirmed write's connection stays open until
//! `finish`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use rusqlite::types::ValueRef;
use rusqlite::{Connection, ErrorCode, OpenFlags};

use crate::db::{
    self, CANCELLED, Db, FULL_BYTES, Gate, Halt, Job, Kind, MAX_CELL, PAGE, Page, QUERY_ROWS, SHORT_CELL, TIMEOUT,
    Table, Target, View, WRITES,
};

pub struct Client {
    path: PathBuf,
    /// The write that waits for `finish`, and its connection.
    open: Option<(Job, Connection)>,
    job: Job,
    gate: Arc<Gate>,
}

/// An absolute path as this computer opens it: a WSL project's `/home/…` on Windows. None: a relative one.
pub fn absolute(path: &str, dir: Option<&Path>) -> Option<PathBuf> {
    match dir.and_then(|d| git::wsl::parse(&d.to_string_lossy())) {
        Some((distro, _)) if path.starts_with('/') => Some(git::wsl::to_windows(&distro, path)),
        _ => Path::new(path).is_absolute().then(|| path.into()),
    }
}

pub fn connect(t: &Target, dir: Option<&Path>) -> Result<Client, String> {
    let name = t.db.trim();
    let path = absolute(name, dir)
        .or_else(|| dir.map(|d| d.join(name)))
        .filter(|p| p.is_file())
        .ok_or_else(|| format!("No such file: {name}"))?;
    // Opening reads nothing yet.
    open(&path, false)?.query_row("SELECT count(*) FROM sqlite_schema", [], |_| Ok(())).map_err(|e| message(&e))?;
    // The progress handler stops the statement.
    let gate = Arc::new(Gate::new(|| Ok(())));
    Ok(Client { path, open: None, job: Job::default(), gate })
}

fn open(path: &Path, writable: bool) -> Result<Connection, String> {
    let access = if writable { OpenFlags::SQLITE_OPEN_READ_WRITE } else { OpenFlags::SQLITE_OPEN_READ_ONLY };
    let conn = Connection::open_with_flags(path, access | OpenFlags::SQLITE_OPEN_NO_MUTEX).map_err(|e| message(&e))?;
    conn.busy_timeout(Duration::from_secs(5)).map_err(|e| message(&e))?;
    if writable {
        // Off by default, on in most frameworks: a delete would leave rows pointing nowhere.
        conn.execute_batch("PRAGMA foreign_keys = ON").map_err(|e| message(&e))?;
    }
    Ok(conn)
}

fn message(e: &rusqlite::Error) -> String {
    // SQLITE_READONLY itself; its extended codes mean the file, not the statement.
    let plain = e.sqlite_error().is_some_and(|e| e.extended_code.get() == rusqlite::ffi::SQLITE_READONLY);
    match e.sqlite_error_code() {
        Some(ErrorCode::ReadOnly) if !plain => {
            "A program that crashed left the file unfinished: open it once with a program that can write".into()
        }
        Some(ErrorCode::ReadOnly) => WRITES.into(),
        Some(ErrorCode::OperationInterrupted) => format!("Stopped after {TIMEOUT} s"),
        Some(ErrorCode::DatabaseBusy) => "The file is locked: another program is using it".into(),
        _ => e.to_string(),
    }
}

/// The first `cap` rows, whether there are more, and how many rows changed. A write's statement runs to its end.
fn read(conn: &Connection, sql: &str, cap: usize, writes: bool) -> Result<(Page, u64), String> {
    let mut statement = conn.prepare(sql).map_err(|e| message(&e))?;
    // Also what a read-only connection would let through (VACUUM INTO another file).
    if !writes && !statement.readonly() && statement.is_explain() == 0 {
        return Err(WRITES.into());
    }
    let columns: Vec<String> = statement.column_names().map(str::to_string).collect();
    let n = columns.len();
    // SQLite's columns hold any type: numbers only if no value shown is something else.
    let (mut numbers, mut others) = (vec![false; n], vec![false; n]);
    let mut page = Page { columns, ..Default::default() };
    let mut kept = 0;
    let mut rows = statement.query([]).map_err(|e| message(&e))?;
    while let Some(row) = rows.next().map_err(|e| message(&e))? {
        if page.rows.len() == cap {
            page.more = true;
            if writes {
                continue;
            }
            break;
        }
        let max = if kept < FULL_BYTES { MAX_CELL } else { SHORT_CELL };
        let mut cells = Vec::with_capacity(n);
        for i in 0..n {
            let value = row.get_ref(i).map_err(|e| message(&e))?;
            match value {
                ValueRef::Null => {}
                ValueRef::Integer(_) | ValueRef::Real(_) => numbers[i] = true,
                _ => others[i] = true,
            }
            let cell = match value {
                ValueRef::Null => None,
                ValueRef::Integer(v) => Some(v.to_string()),
                ValueRef::Real(v) => Some(format!("{v:?}")),
                ValueRef::Text(b) => Some(db::cut(&String::from_utf8_lossy(b), max)),
                ValueRef::Blob(b) => Some(format!("(binary, {} B)", b.len())),
            };
            kept += cell.as_ref().map_or(0, String::len);
            cells.push(cell);
        }
        page.rows.push(cells);
    }
    drop(rows);
    page.numeric = numbers.iter().zip(&others).map(|(n, o)| *n && !o).collect();
    Ok((page, conn.changes()))
}

/// `read`, stopped by `job`, by a disconnect or after `TIMEOUT`.
fn run(
    conn: &mut Connection,
    gate: &Gate,
    job: &Job,
    sql: &str,
    cap: usize,
    writes: bool,
) -> Result<(Page, u64), String> {
    if !gate.start(job) {
        return Err(CANCELLED.into());
    }
    let (stop, started) = (job.clone(), Instant::now());
    let late = move || stop.load(Ordering::Relaxed) || started.elapsed() > Duration::from_secs(TIMEOUT);
    let page = conn.progress_handler(10_000, Some(late)).map_err(|e| message(&e)).and_then(|()| {
        let page = read(conn, sql, cap, writes);
        let _ = conn.progress_handler(0, None::<fn() -> bool>);
        page
    });
    gate.end();
    if job.load(Ordering::Relaxed) { Err(CANCELLED.into()) } else { page }
}

/// The typed statement: the first one in `sql`.
fn statement(sql: &str) -> Result<&str, String> {
    let sql = db::statement_at(Kind::Sqlite, sql, 0).map_or("", |r| &sql[r]);
    if db::needs_no_transaction(Kind::Sqlite, sql) {
        return Err(db::NO_TRANSACTION.into());
    }
    let lower = sql.to_ascii_lowercase();
    let shared = ["soft_heap_limit", "hard_heap_limit", "temp_store_directory", "data_store_directory"];
    // EXPLAIN too: SQLite applies them while it prepares the statement.
    if ["pragma", "explain"].iter().any(|w| lower.starts_with(w)) && shared.iter().any(|p| lower.contains(p)) {
        return Err("This PRAGMA doesn't run here: it would change every SQLite file open in Dirigent".into());
    }
    Ok(sql)
}

impl Client {
    fn settle(&mut self) -> Result<(), String> {
        match self.open.as_ref().map(|(job, _)| job.clone()) {
            Some(job) => self.finish(&job, false),
            None => Ok(()),
        }
    }

    fn strings(&self, sql: &str) -> Result<Vec<String>, String> {
        let conn = open(&self.path, false)?;
        let mut statement = conn.prepare(sql).map_err(|e| message(&e))?;
        let rows = statement.query_map([], |r| r.get(0)).map_err(|e| message(&e))?;
        rows.collect::<Result<_, _>>().map_err(|e| message(&e))
    }
}

impl Db for Client {
    fn lost(&self) -> bool {
        false
    }

    fn database(&mut self) -> String {
        "main".into()
    }

    fn databases(&mut self) -> Result<Vec<String>, String> {
        Ok(vec!["main".into()])
    }

    fn tables(&mut self, _: &str) -> Result<Vec<Table>, String> {
        let names = |kind: &str| {
            self.strings(&format!(
                "SELECT name FROM sqlite_schema WHERE type = '{kind}' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'"
            ))
        };
        let table = |view: bool| move |name: String| Table { name, view, rows: None };
        let mut all: Vec<Table> = names("table")?.into_iter().map(table(false)).collect();
        all.extend(names("view")?.into_iter().map(table(true)));
        all.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(all)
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
        let name = db::literal(Kind::Sqlite, table);
        let key = self.strings(&format!("SELECT name FROM pragma_table_info({name}) WHERE pk > 0 ORDER BY pk"))?;
        let searched = match view.filter.is_empty() {
            true => Vec::new(),
            false => self.strings(&format!("SELECT name FROM pragma_table_info({name}) ORDER BY cid"))?,
        };
        *sql = db::page_sql(Kind::Sqlite, schema, table, &key, view, &searched, offset);
        Ok(run(&mut open(&self.path, false)?, &self.gate, &self.job, sql, PAGE, false)?.0)
    }

    fn query(&mut self, _: &str, sql: &str) -> Result<Page, String> {
        self.settle()?;
        let sql = statement(sql)?;
        Ok(run(&mut open(&self.path, false)?, &self.gate, &self.job, sql, QUERY_ROWS, false)?.0)
    }

    fn write(&mut self, _: &str, sql: &str) -> Result<Page, String> {
        self.settle()?;
        let sql = statement(sql)?;
        let mut conn = open(&self.path, true)?;
        conn.execute_batch("BEGIN IMMEDIATE").map_err(|e| match message(&e) {
            e if e == WRITES => "The file is read-only".to_string(),
            e => e,
        })?;
        // On an error the connection closes, which rolls back.
        let (page, changed) = run(&mut conn, &self.gate, &self.job, sql, QUERY_ROWS, true)?;
        self.open = Some((self.job.clone(), conn));
        Ok(if page.columns.is_empty() { db::outcome(Kind::Sqlite, sql, changed) } else { page })
    }

    fn waits(&self, job: &Job) -> bool {
        self.open.as_ref().is_some_and(|(o, _)| Arc::ptr_eq(o, job))
    }

    fn finish(&mut self, job: &Job, commit: bool) -> Result<(), String> {
        let Some((_, conn)) = self.open.take_if(|(o, _)| Arc::ptr_eq(o, job)) else {
            return if commit { Err("Too late: it was rolled back".into()) } else { Ok(()) };
        };
        // Closing the connection rolls back what a failed COMMIT leaves.
        conn.execute_batch(if commit { "COMMIT" } else { "ROLLBACK" }).map_err(|e| {
            format!("{} failed, nothing changed: {}", if commit { "COMMIT" } else { "ROLLBACK" }, message(&e))
        })
    }

    fn set_job(&mut self, job: Job) {
        self.job = job;
    }

    fn container(&self) -> Option<&str> {
        None
    }

    fn halt(&self) -> Arc<dyn Halt> {
        self.gate.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_reads_and_writes_only_when_confirmed() {
        let dir = std::env::temp_dir().join(format!("dirigent-sqlite-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("prisma")).unwrap();
        let file = dir.join("prisma/dev.db");
        let _ = std::fs::remove_file(&file);
        let admin = Connection::open(&file).unwrap();
        admin
            .execute_batch(
                "CREATE TABLE \"T q\" (a INT, b INT, name TEXT DEFAULT 'x', raw BLOB, r REAL, PRIMARY KEY (b, a)); \
                 WITH RECURSIVE g(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM g WHERE i < 2000) \
                 INSERT INTO \"T q\" SELECT i, i % 2, 'Name ' || i, x'0102', i FROM g; \
                 CREATE UNIQUE INDEX by_name ON \"T q\" (name); CREATE VIEW v AS SELECT 1 AS one; \
                 CREATE TABLE child (t INT REFERENCES by_id(id)); CREATE TABLE by_id (id INTEGER PRIMARY KEY); \
                 INSERT INTO by_id VALUES (1); INSERT INTO child VALUES (1)",
            )
            .unwrap();
        let count = |what: &str| -> i64 {
            admin.query_row(&format!("SELECT count(*) FROM \"T q\" WHERE {what}"), [], |r| r.get(0)).unwrap()
        };
        let t = |db: &str| Target { kind: Kind::Sqlite, db: db.into(), ..Default::default() };
        assert!(connect(&t("nope.db"), Some(&dir)).err().unwrap().contains("nope.db"));
        for path in ["prisma/dev.db", "./prisma/dev.db", file.to_str().unwrap()] {
            assert!(connect(&t(path), Some(&dir)).is_ok(), "{path}");
        }
        // The file `.env` means: Prisma's is next to its schema, even with one of that name in the project's folder.
        let env = |url: &str| {
            std::fs::write(dir.join(".env"), format!("DATABASE_URL=\"{url}\"")).unwrap();
            db::from_project(&dir).unwrap().db
        };
        assert_eq!(env("sqlite:///dev.db"), "prisma/dev.db");
        std::fs::write(dir.join("dev.db"), "").unwrap();
        assert_eq!((env("file:./dev.db"), env("sqlite:///dev.db")), ("prisma/dev.db".into(), "dev.db".into()));
        // An absolute one; in double quotes a backslash would escape, so it's written with slashes on Windows too.
        let path = file.display().to_string().replace('\\', "/");
        let shown = if cfg!(windows) { path.clone() } else { format!("/{path}") };
        assert_eq!(env(&format!("sqlite:///{path}")), shown);
        assert!(connect(&t(&shown), Some(&dir)).is_ok(), "{shown}");
        let mut c = connect(&t("prisma/dev.db"), Some(&dir)).unwrap();
        let names: Vec<_> = c.tables("main").unwrap().into_iter().map(|t| (t.name, t.view)).collect();
        assert_eq!(
            names,
            [("T q", false), ("by_id", false), ("child", false), ("v", true)].map(|(n, v)| (n.into(), v))
        );

        let mut sql = String::new();
        let p = c.page("main", "T q", &View::default(), 0, &mut sql).unwrap();
        assert_eq!((p.rows.len(), p.more), (PAGE, true));
        assert_eq!(
            p.rows[0].iter().map(|c| c.as_deref().unwrap()).collect::<Vec<_>>(),
            ["2", "0", "Name 2", "(binary, 2 B)", "2.0"]
        );
        assert_eq!(p.numeric, [true, true, false, false, true]);
        let view = View { sort: Some(("a".into(), true)), filter: "nAME 199".into() };
        let p = c.page("main", "T q", &view, 0, &mut sql).unwrap();
        assert_eq!((p.rows.len(), p.rows[0][2].as_deref()), (11, Some("Name 1999")));
        let p = c.query("", &db::columns_sql(Kind::Sqlite, "main", "T q")).unwrap();
        assert_eq!(
            p.rows[2].iter().map(|c| c.as_deref().unwrap()).collect::<Vec<_>>(),
            ["name", "TEXT", "YES", "'x'", ""]
        );
        let p = c.query("", &db::indexes_sql(Kind::Sqlite, "main", "T q")).unwrap();
        assert_eq!((p.rows[0][1].as_deref(), p.rows[1][1].as_deref()), (Some("b, a"), Some("name")));

        let p = c.query("", "SELECT * FROM \"T q\"; DELETE FROM \"T q\"").unwrap();
        assert_eq!((p.rows.len(), p.more), (QUERY_ROWS, true));
        let copy = dir.join("copy.db");
        let copy_sql = copy.display();
        for sql in [
            "DELETE FROM \"T q\"".to_string(),
            "WITH x AS (SELECT 1) DELETE FROM \"T q\"".into(),
            "DROP TABLE \"T q\"".into(),
        ] {
            assert_eq!(c.query("", &sql), Err(WRITES.to_string()), "{sql}");
        }
        assert!(!c.query("", "EXPLAIN DELETE FROM \"T q\"").unwrap().rows.is_empty(), "it only explains");
        for sql in [
            "PRAGMA hard_heap_limit = 20000",
            "EXPLAIN PRAGMA hard_heap_limit = 20000",
            "/* x */ pragma main.\"soft_heap_limit\" = 1",
        ] {
            assert!(c.query("", sql).unwrap_err().contains("every SQLite file"), "{sql}");
        }
        let vacuum = format!("VACUUM INTO '{copy_sql}'");
        assert_eq!(c.query("", &vacuum), Err(db::NO_TRANSACTION.to_string()));
        for sql in [
            format!("ATTACH '{copy_sql}' AS other"),
            format!("ATTACH 'file:{copy_sql}?mode=rwc' AS other"),
            format!("ATTACH '{}' AS other", file.display()),
            "PRAGMA query_only = off".into(),
            "PRAGMA journal_mode = WAL".into(),
            "BEGIN".into(),
        ] {
            let _ = c.query("", &sql);
            assert_eq!(c.query("", "DELETE FROM \"T q\""), Err(WRITES.to_string()), "{sql}");
            assert!(c.query("", "DELETE FROM other.\"T q\"").is_err(), "{sql}");
        }
        assert!(!copy.exists());
        assert_eq!(count("1"), 2000);

        // Confirmed: seen by others only after the commit; DDL too.
        let update = "UPDATE \"T q\" SET r = 9.5 WHERE a <= 3; DELETE FROM \"T q\"";
        let job = c.job.clone();
        let p = c.write("", update).unwrap();
        assert_eq!((p.columns[0].as_str(), p.rows[0][0].as_deref()), (db::CHANGED, Some("3")));
        assert!(c.waits(&job) && count("r = 9.5") == 0);
        c.finish(&job, false).unwrap();
        assert!(c.finish(&job, true).is_err());
        c.write("", update).unwrap();
        c.finish(&job, true).unwrap();
        assert_eq!((count("r = 9.5"), count("1")), (3, 2000));
        c.write("", "DROP TABLE \"T q\"").unwrap();
        assert_eq!(c.query("", "SELECT count(*) FROM \"T q\"").unwrap().rows[0][0].as_deref(), Some("2000"));
        assert_eq!(c.write("", "DELETE FROM \"T q\" RETURNING a").unwrap().rows.len(), QUERY_ROWS);
        c.finish(&job, false).unwrap();
        assert!(c.write("", "DELETE FROM by_id").unwrap_err().contains("FOREIGN KEY"));
        assert!(!c.waits(&job));
        drop(c.write("", "DELETE FROM \"T q\"").unwrap());
        drop(c);
        assert_eq!(count("1"), 2000);

        // Cancel, before its turn too; a disconnect.
        let mut c = connect(&t("prisma/dev.db"), Some(&dir)).unwrap();
        let endless = "WITH RECURSIVE g(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM g) SELECT count(*) FROM g";
        for write in [false, true] {
            c.job = Job::default();
            let (halt, job) = (c.halt(), c.job.clone());
            let cancel = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                halt.cancel(&job)
            });
            let sql = format!("UPDATE \"T q\" SET r = ({endless})");
            assert_eq!(if write { c.write("", &sql) } else { c.query("", endless) }, Err(CANCELLED.to_string()));
            cancel.join().unwrap().unwrap();
            assert_eq!(c.write("", "DELETE FROM \"T q\""), Err(CANCELLED.to_string()));
        }
        c.job = Job::default();
        c.halt().close();
        assert_eq!(c.write("", "DELETE FROM \"T q\""), Err(CANCELLED.to_string()));
        assert_eq!(count("1"), 2000);
        drop((c, admin));
        // A file replaced meanwhile is the one read.
        let mut c = connect(&t("prisma/dev.db"), Some(&dir)).unwrap();
        std::fs::remove_file(&file).unwrap();
        Connection::open(&file).unwrap().execute_batch("CREATE TABLE fresh (a INT)").unwrap();
        assert_eq!(c.tables("").unwrap()[0].name, "fresh");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
