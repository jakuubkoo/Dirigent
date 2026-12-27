//! The Database panel for a session on another machine (#121): the database client (`db::open`) runs there, next to the
//! project's `.env`, its Docker and its SQLite files, and the panel here drives it over the remote connection
//! (`remote`): one `Ask` per call of `Db`, one `Answer` to each.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::db::{self, CANCELLED, Db, Gate, Halt, Job, Page, Table, Target, View, WRITES};
use crate::remote::Msg;

/// A request to the host; `id` pairs it with its `Answer`, `conn` is the connection it is for.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Ask {
    pub id: u64,
    pub conn: u64,
    #[serde(deserialize_with = "crate::remote::or_default")]
    pub op: Op,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub enum Op {
    /// One this version doesn't know, from a newer side.
    #[default]
    Unknown,
    /// What the `.env` in this directory says.
    Env(PathBuf),
    /// Opens `conn`, for the project in this directory.
    Open(Target, PathBuf),
    Database,
    Databases,
    Tables(String),
    Page {
        db: String,
        table: String,
        view: View,
        offset: usize,
    },
    Query(String, String),
    Write(String, String),
    /// Commits (true) the write that waits, or rolls it back.
    Finish(bool),
    /// Stops the statement that runs.
    Cancel,
    Close,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Answer {
    pub id: u64,
    /// The connection is of no more use.
    pub lost: bool,
    /// Its write waits for `Finish`.
    pub waits: bool,
    #[serde(deserialize_with = "crate::remote::or_default")]
    pub reply: Reply,
    pub error: Option<Fault>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub enum Reply {
    #[default]
    Done,
    Env(Option<Target>),
    /// The Docker container it goes through.
    Opened(Option<String>),
    Name(String),
    Names(Vec<String>),
    Tables(Vec<Table>),
    /// With the statement that ran.
    Page(Page, String),
}

/// An error; the two the panel acts on are told apart by more than their text, which may differ in another version.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Fault {
    pub text: String,
    pub writes: bool,
    pub cancelled: bool,
}

impl From<String> for Fault {
    fn from(text: String) -> Self {
        Self { writes: text == WRITES, cancelled: text == CANCELLED, text }
    }
}

impl Answer {
    fn new(id: u64, result: Result<Reply, String>) -> Self {
        let (reply, error) = match result {
            Ok(r) => (r, None),
            Err(e) => (Reply::Done, Some(e.into())),
        };
        Self { id, reply, error, ..Default::default() }
    }

    fn result(self) -> Result<Reply, String> {
        match self.error {
            None => Ok(self.reply),
            Some(f) if f.writes => Err(WRITES.into()),
            Some(f) if f.cancelled => Err(CANCELLED.into()),
            Some(f) => Err(f.text),
        }
    }
}

// The host's side.

/// The connections one client opened here. Dropped with it: what runs is stopped, what wasn't committed rolled back.
pub struct Host {
    conns: HashMap<u64, Conn>,
    /// How long a write waits for the client's `Finish`.
    patience: Duration,
    send: Arc<dyn Fn(&Msg) -> bool + Send + Sync>,
}

struct Conn {
    ops: mpsc::Sender<(u64, Op, Job)>,
    /// The last request's: the client sends one at a time.
    job: Job,
    /// Once it is open.
    halt: Arc<OnceLock<Arc<dyn Halt>>>,
}

impl Drop for Conn {
    fn drop(&mut self) {
        // Marks what didn't start yet, too.
        self.job.store(true, Ordering::Relaxed);
        if let Some(halt) = self.halt.get().cloned() {
            std::thread::spawn(move || halt.close());
        }
    }
}

impl Host {
    pub fn new(send: impl Fn(&Msg) -> bool + Send + Sync + 'static) -> Self {
        // The client rolls back after 60 s; for one that went silent (asleep, no network), whose locks would stay.
        Self { conns: HashMap::new(), patience: Duration::from_secs(90), send: Arc::new(send) }
    }

    /// Never blocks: this thread reads the client's typing.
    pub fn ask(&mut self, Ask { id, conn, op }: Ask) {
        let send = self.send.clone();
        let answer = move |r| {
            send(&Msg::DbAnswer(Box::new(Answer::new(id, r))));
        };
        match op {
            Op::Unknown => answer(Err("the host's Dirigent is too old for this: update it".into())),
            // Without a directory it would be the one Dirigent was started in.
            Op::Env(dir) if dir.as_os_str().is_empty() => answer(Ok(Reply::Env(None))),
            Op::Env(dir) => drop(std::thread::spawn(move || answer(Ok(Reply::Env(db::from_project(&dir)))))),
            Op::Open(target, dir) => {
                let (ops, todo) = mpsc::channel();
                let (halt, send, patience) = (Arc::new(OnceLock::new()), self.send.clone(), self.patience);
                self.conns.insert(conn, Conn { ops, job: Job::default(), halt: halt.clone() });
                std::thread::spawn(move || match guarded(|| db::open(&target, Some(&dir))) {
                    Ok(mut db) => {
                        let _ = halt.set(db.halt());
                        answer(Ok(Reply::Opened(db.container().map(String::from))));
                        work(&mut *db, todo, patience, &*send);
                    }
                    Err(e) => answer(Err(e)),
                });
            }
            Op::Cancel => match self.conns.get(&conn) {
                Some(c) => {
                    let (halt, job) = (c.halt.clone(), c.job.clone());
                    std::thread::spawn(move || {
                        answer(halt.get().map_or(Ok(()), |h| h.cancel(&job)).map(|()| Reply::Done))
                    });
                }
                None => answer(Ok(Reply::Done)),
            },
            Op::Close => drop(self.conns.remove(&conn)),
            op => {
                let job = Job::default();
                let sent = self.conns.get_mut(&conn).is_some_and(|c| {
                    c.job = job.clone();
                    c.ops.send((id, op, job)).is_ok()
                });
                if !sent {
                    let gone = Answer::new(id, Err("Disconnected".into()));
                    (self.send)(&Msg::DbAnswer(Box::new(Answer { lost: true, ..gone })));
                }
            }
        }
    }
}

/// A panic as an error: without an answer the client would wait for good.
fn guarded<T>(f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|_| Err(FAILED.into()))
}

const FAILED: &str = "The database client on the host failed, connect again";

/// Runs a connection's requests until the client closes it.
fn work(db: &mut dyn Db, todo: mpsc::Receiver<(u64, Op, Job)>, patience: Duration, send: &dyn Fn(&Msg) -> bool) {
    // The write that waits for `Finish`.
    let mut open: Option<Job> = None;
    // What came of rolling it back without the client.
    let mut late = Ok(());
    loop {
        let next = match &open {
            None => todo.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
            Some(_) => todo.recv_timeout(patience),
        };
        let (id, op, job) = match next {
            Ok(next) => next,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Some(job) = open.take() {
                    late = guarded(|| db.finish(&job, false));
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        };
        if !matches!(op, Op::Finish(_)) {
            db.set_job(job.clone());
        }
        let mut sql = String::new();
        let result = guarded(|| match op {
            Op::Database => Ok(Reply::Name(db.database())),
            Op::Databases => db.databases().map(Reply::Names),
            Op::Tables(d) => db.tables(&d).map(Reply::Tables),
            Op::Page { db: d, table, view, offset } => {
                db.page(&d, &table, &view, offset, &mut sql).map(|p| Reply::Page(p, sql))
            }
            Op::Query(d, s) => db.query(&d, &s).map(|p| Reply::Page(p, s)),
            Op::Write(d, s) => {
                late = Ok(());
                let page = db.write(&d, &s);
                open = Some(job);
                page.map(|p| Reply::Page(p, s))
            }
            Op::Finish(commit) => match open.take() {
                Some(job) => db.finish(&job, commit).map(|()| Reply::Done),
                None if commit => Err(match std::mem::replace(&mut late, Ok(())) {
                    Ok(()) => "Too late: it was rolled back".into(),
                    Err(e) => format!("Too late: it was rolled back. {e}"),
                }),
                None => std::mem::replace(&mut late, Ok(())).map(|()| Reply::Done),
            },
            _ => Err("not a request to a connection".into()),
        });
        let failed = result.as_ref().is_err_and(|e| e == FAILED);
        open = open.filter(|j| !failed && db.waits(j));
        let answer = Answer { lost: failed || db.lost(), waits: open.is_some(), ..Answer::new(id, result) };
        if !send(&Msg::DbAnswer(Box::new(answer))) || failed {
            return;
        }
    }
}

// The client's side.

/// The requests sent and not answered yet. None: the connection to the host ended.
pub struct Asks {
    waiting: Mutex<Option<HashMap<u64, mpsc::Sender<Answer>>>>,
    next: AtomicU64,
}

impl Default for Asks {
    fn default() -> Self {
        Self { waiting: Mutex::new(Some(HashMap::new())), next: AtomicU64::new(1) }
    }
}

impl Asks {
    pub fn answered(&self, a: Answer) {
        if let Some(tx) = self.waiting.lock().unwrap().as_mut().and_then(|w| w.remove(&a.id)) {
            let _ = tx.send(a);
        }
    }

    /// Whoever waits is told, and nobody waits from now on.
    pub fn end(&self) {
        *self.waiting.lock().unwrap() = None;
    }

    fn number(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }
}

/// The way to a host's databases (`remote::Client::db`). Doesn't keep the connection to the host alive.
#[derive(Clone)]
pub struct Line {
    pub frames: async_channel::Sender<Vec<u8>>,
    pub asks: Arc<Asks>,
}

const GONE: &str = "The connection to the host ended";

impl Line {
    fn tell(&self, ask: Ask) -> Result<(), String> {
        let frame = crate::remote::encode(&Msg::Db(Box::new(ask))).map_err(|e| e.to_string())?;
        self.frames.try_send(frame).map_err(|_| GONE.to_string())
    }

    /// Waits for the answer: not on the UI thread. An error: the connection to the host ended (ssh notices a dead one).
    fn ask(&self, conn: u64, op: Op) -> Result<Answer, String> {
        self.send(conn, op)?.1.recv().map_err(|_| GONE.to_string())
    }

    fn send(&self, conn: u64, op: Op) -> Result<(u64, mpsc::Receiver<Answer>), String> {
        let (id, (tx, rx)) = (self.asks.number(), mpsc::channel());
        self.asks.waiting.lock().unwrap().as_mut().ok_or(GONE)?.insert(id, tx);
        self.tell(Ask { id, conn, op })?;
        Ok((id, rx))
    }

    /// `db::from_project` there.
    pub fn env(&self, dir: &Path) -> Option<Target> {
        if dir.as_os_str().is_empty() {
            return None;
        }
        let (id, answer) = self.send(0, Op::Env(dir.to_path_buf())).ok()?;
        // Asked at every switch of the session: on a dead line they'd pile up.
        let Ok(answer) = answer.recv_timeout(Duration::from_secs(10)) else {
            self.asks.waiting.lock().unwrap().as_mut()?.remove(&id);
            return None;
        };
        match answer.result() {
            Ok(Reply::Env(t)) => t,
            _ => None,
        }
    }

    /// `db::open` there.
    pub fn open(&self, t: &Target, dir: &Path) -> Result<Box<dyn Db>, String> {
        let conn = self.asks.number();
        match self.ask(conn, Op::Open(t.clone(), dir.to_path_buf()))?.result()? {
            Reply::Opened(container) => {
                let line = self.clone();
                let gate = Gate::new(move || line.ask(conn, Op::Cancel)?.result().map(drop));
                let halt = Arc::new(Stop { gate, line: self.clone(), conn });
                Ok(Box::new(Client { container, lost: false, job: Job::default(), open: None, halt }))
            }
            _ => Err(ODD.into()),
        }
    }
}

const ODD: &str = "The host's Dirigent answered something else";

struct Stop {
    gate: Gate,
    line: Line,
    conn: u64,
}

impl Halt for Stop {
    fn cancel(&self, job: &Job) -> Result<(), String> {
        self.gate.cancel(job)
    }

    fn close(&self) {
        let _ = self.line.tell(Ask { id: 0, conn: self.conn, op: Op::Close });
    }
}

struct Client {
    container: Option<String>,
    lost: bool,
    job: Job,
    /// The write that waits for `finish`.
    open: Option<Job>,
    halt: Arc<Stop>,
}

impl Drop for Client {
    fn drop(&mut self) {
        self.halt.close();
    }
}

impl Client {
    fn call(&mut self, op: Op) -> Result<Reply, String> {
        let answer = self.halt.line.ask(self.halt.conn, op).inspect_err(|_| {
            self.lost = true;
            self.open = None;
        })?;
        self.lost |= answer.lost;
        if !answer.waits {
            self.open = None;
        }
        answer.result()
    }

    /// A statement `cancel` can stop.
    fn statement(&mut self, op: Op) -> Result<(Page, String), String> {
        if !self.halt.gate.start(&self.job) {
            return Err(CANCELLED.into());
        }
        let reply = self.call(op);
        self.halt.gate.end();
        match reply? {
            Reply::Page(p, sql) => Ok((p, sql)),
            _ => Err(ODD.into()),
        }
    }
}

impl Db for Client {
    fn lost(&self) -> bool {
        self.lost
    }

    fn database(&mut self) -> String {
        match self.call(Op::Database) {
            Ok(Reply::Name(n)) => n,
            _ => String::new(),
        }
    }

    fn databases(&mut self) -> Result<Vec<String>, String> {
        match self.call(Op::Databases)? {
            Reply::Names(n) => Ok(n),
            _ => Err(ODD.into()),
        }
    }

    fn tables(&mut self, db: &str) -> Result<Vec<Table>, String> {
        match self.call(Op::Tables(db.into()))? {
            Reply::Tables(t) => Ok(t),
            _ => Err(ODD.into()),
        }
    }

    fn page(&mut self, db: &str, table: &str, view: &View, offset: usize, sql: &mut String) -> Result<Page, String> {
        let op = Op::Page { db: db.into(), table: table.into(), view: view.clone(), offset };
        let (page, ran) = self.statement(op)?;
        *sql = ran;
        Ok(page)
    }

    fn query(&mut self, db: &str, sql: &str) -> Result<Page, String> {
        Ok(self.statement(Op::Query(db.into(), sql.into()))?.0)
    }

    fn write(&mut self, db: &str, sql: &str) -> Result<Page, String> {
        self.open = Some(self.job.clone()); // `call` takes it back when it doesn't wait
        let page = self.statement(Op::Write(db.into(), sql.into())).inspect_err(|e| {
            // Cancelled before it was sent.
            self.open.take_if(|_| e == CANCELLED);
        })?;
        // The cancel crossed with the answer: it has to hold.
        let job = self.job.clone();
        if job.load(Ordering::Relaxed) && self.waits(&job) {
            self.finish(&job, false)?;
            return Err(CANCELLED.into());
        }
        Ok(page.0)
    }

    fn waits(&self, job: &Job) -> bool {
        self.open.as_ref().is_some_and(|o| Arc::ptr_eq(o, job))
    }

    fn finish(&mut self, job: &Job, commit: bool) -> Result<(), String> {
        if !self.waits(job) {
            return if commit { Err("Too late: it was rolled back".into()) } else { Ok(()) };
        }
        self.open = None;
        self.call(Op::Finish(commit)).map(drop).map_err(|e| match commit && e == GONE {
            true => format!("COMMIT failed, check whether the change was made: {e}"),
            false => e,
        })
    }

    fn set_job(&mut self, job: Job) {
        self.job = job;
    }

    fn container(&self) -> Option<&str> {
        self.container.as_deref()
    }

    fn halt(&self) -> Arc<dyn Halt> {
        self.halt.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Kind;
    use std::time::Instant;

    /// Both sides, their frames going through memory; and what ends the connection.
    fn pair() -> (Line, impl FnOnce()) {
        let (frames, sent) = async_channel::unbounded::<Vec<u8>>();
        let asks = Arc::new(Asks::default());
        let answers = asks.clone();
        let over = sent.clone();
        let done = asks.clone();
        std::thread::spawn(move || {
            let mut host = Host::new(move |m| {
                let frame = crate::remote::encode(m).unwrap();
                let Msg::DbAnswer(a) = crate::remote::read(&mut &frame[..]).unwrap() else { panic!() };
                answers.answered(*a);
                true
            });
            while let Ok(b) = sent.recv_blocking() {
                let Msg::Db(ask) = crate::remote::read(&mut &b[..]).unwrap() else { panic!() };
                host.ask(*ask);
            }
        });
        (Line { frames, asks }, move || {
            over.close();
            done.end();
        })
    }

    fn project(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dirigent-dbremote-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".env"), "DATABASE_URL=sqlite:///app.db\n").unwrap();
        let c = rusqlite::Connection::open(dir.join("app.db")).unwrap();
        c.execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t VALUES (1,'a'),(2,NULL)")
            .unwrap();
        dir
    }

    const ENDLESS: &str = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT max(i) FROM n";

    #[test]
    fn the_host_opens_reads_and_writes_its_own_file() {
        let dir = project("file");
        let (line, end) = pair();
        let t = line.env(&dir).unwrap();
        assert_eq!((t.kind, t.db.as_str()), (Kind::Sqlite, "app.db"));
        let mut c = line.open(&t, &dir).unwrap();
        let main = c.databases().unwrap().remove(0);
        assert_eq!(c.tables(&main).unwrap()[0].name, "t");
        let mut sql = String::new();
        let page = c.page(&main, "t", &View::default(), 0, &mut sql).unwrap();
        assert_eq!(page.rows, [[Some("1".into()), Some("a".into())], [Some("2".to_string()), None]]);
        assert!(sql.contains("SELECT"), "{sql}");

        // A write has to be confirmed, then waits.
        assert_eq!(c.query(&main, "DELETE FROM t").unwrap_err(), WRITES);
        let count = |c: &mut dyn Db| c.query(&main, "SELECT count(*) FROM t").unwrap().rows[0][0].clone().unwrap();
        for (commit, left) in [(false, "2"), (true, "0")] {
            let job = Job::default();
            c.set_job(job.clone());
            c.write(&main, "DELETE FROM t").unwrap();
            assert!(c.waits(&job) && !c.waits(&Job::default()));
            c.finish(&job, commit).unwrap();
            assert!(!c.waits(&job));
            assert!(c.finish(&job, true).unwrap_err().contains("Too late"));
            c.set_job(Job::default());
            assert_eq!(count(&mut *c), left);
        }
        assert!(line.open(&Target { db: "gone.db".into(), ..t }, &dir).err().unwrap().contains("gone.db"));

        // The connection to the host breaks.
        end();
        assert_eq!(c.databases().unwrap_err(), GONE);
        assert!(c.lost());
        remove(&dir);
    }

    /// The host closes a file on its own thread, and Windows deletes only a closed one.
    fn remove(dir: &Path) {
        let start = Instant::now();
        while let Err(e) = std::fs::remove_dir_all(dir) {
            assert!(start.elapsed() < Duration::from_secs(5), "still open: {e}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn cancel_and_disconnect_stop_what_runs_there() {
        let dir = project("cancel");
        let (line, end) = pair();
        let t = line.env(&dir).unwrap();
        for close in [false, true] {
            let mut c = line.open(&t, &dir).unwrap();
            let (halt, job, started) = (c.halt(), Job::default(), Instant::now());
            c.set_job(job.clone());
            let runs = std::thread::spawn(move || (c.query("", ENDLESS).unwrap_err(), c));
            std::thread::sleep(Duration::from_millis(300));
            match close {
                true => halt.close(),
                false => halt.cancel(&job).unwrap(),
            }
            let (e, mut c) = runs.join().unwrap();
            assert_eq!(e, CANCELLED);
            assert!(started.elapsed() < Duration::from_secs(8), "not its own timeout");
            c.set_job(Job::default());
            assert_eq!(c.query("", "SELECT 1").is_err(), close, "closed for good, cancelled only once");
        }
        // The client is gone with a write waiting: the host rolls it back.
        let mut c = line.open(&t, &dir).unwrap();
        c.write("", "DELETE FROM t").unwrap();
        end();
        let rows = || {
            let c = rusqlite::Connection::open(dir.join("app.db")).unwrap();
            c.busy_timeout(Duration::from_secs(5)).unwrap();
            c.execute("UPDATE t SET name = 'b'", []).unwrap()
        };
        assert_eq!(rows(), 2, "and the file isn't locked");
        remove(&dir);
    }

    /// `DIRIGENT_TEST_DB` (MySQL, MariaDB) and `DIRIGENT_TEST_PG`: URLs of throwaway databases.
    #[test]
    #[ignore = "needs servers in DIRIGENT_TEST_DB and DIRIGENT_TEST_PG"]
    fn live_servers_through_a_host() {
        for (var, sleep) in [("DIRIGENT_TEST_DB", "SELECT SLEEP(12)"), ("DIRIGENT_TEST_PG", "SELECT pg_sleep(12)")] {
            let dir = project(var);
            std::fs::write(dir.join(".env"), format!("DATABASE_URL={}\n", std::env::var(var).unwrap())).unwrap();
            let (line, end) = pair();
            let t = line.env(&dir).unwrap();
            let mut c = line.open(&t, &dir).unwrap();
            let db = if t.kind == Kind::MySql { t.db.clone() } else { c.database() };
            let run = |c: &mut dyn Db, sql: &str, commit| {
                let job = Job::default();
                c.set_job(job.clone());
                c.write(&db, sql).unwrap();
                // MySQL commits CREATE and DROP itself.
                if c.waits(&job) {
                    c.finish(&job, commit).unwrap();
                }
            };
            run(&mut *c, "DROP TABLE IF EXISTS over_line", true);
            run(&mut *c, "CREATE TABLE over_line (id INT PRIMARY KEY, name VARCHAR(20))", true);
            run(&mut *c, "INSERT INTO over_line VALUES (1, 'žluť'), (2, NULL)", true);
            run(&mut *c, "DELETE FROM over_line", false);
            assert!(c.tables(&db).unwrap().iter().any(|t| t.name == "over_line"));
            let page = c.page(&db, "over_line", &View::default(), 0, &mut String::new()).unwrap();
            assert_eq!(page.rows, [[Some("1".into()), Some("žluť".into())], [Some("2".to_string()), None]], "{var}");
            assert_eq!(c.query(&db, "DELETE FROM over_line").unwrap_err(), WRITES);

            let (halt, job, started) = (c.halt(), Job::default(), Instant::now());
            c.set_job(job.clone());
            let d = db.clone();
            let runs = std::thread::spawn(move || (c.query(&d, sleep), c));
            std::thread::sleep(Duration::from_millis(500));
            halt.cancel(&job).unwrap();
            let (_, mut c) = runs.join().unwrap();
            assert!(started.elapsed() < Duration::from_secs(8), "{var}: stopped on the server");
            c.set_job(Job::default());
            assert_eq!(c.query(&db, "SELECT 1").unwrap().rows[0][0].as_deref(), Some("1"), "and usable after it");

            let e = line.open(&Target { pass: "secret-x".into(), ..t.clone() }, &dir).err().unwrap();
            assert!(!e.contains("secret-x"), "{e}");
            // The client goes with a write waiting: another connection isn't blocked by it.
            c.write(&db, "DELETE FROM over_line").unwrap();
            end();
            let mut c = db::open(&t, Some(&dir)).unwrap();
            run(&mut *c, "UPDATE over_line SET name = 'b' WHERE id = 1", true);
            run(&mut *c, "DROP TABLE over_line", true);
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn a_silent_client_doesnt_keep_the_file_locked() {
        let dir = project("silent");
        let (tx, rx) = mpsc::channel();
        let mut host = Host::new(move |m| tx.send(m.clone()).is_ok());
        host.patience = Duration::from_millis(300);
        let mut ask = |id, op| {
            host.ask(Ask { id, conn: 1, op });
            let Msg::DbAnswer(a) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else { panic!() };
            *a
        };
        let t = Target { kind: Kind::Sqlite, db: "app.db".into(), ..Default::default() };
        assert_eq!(ask(1, Op::Open(t, dir.clone())).error, None);
        assert!(ask(2, Op::Write(String::new(), "DELETE FROM t".into())).waits);
        let c = rusqlite::Connection::open(dir.join("app.db")).unwrap();
        c.busy_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(c.execute("UPDATE t SET name = 'b'", []).unwrap(), 2, "rolled back, and not locked");
        assert!(ask(3, Op::Finish(true)).error.unwrap().text.contains("Too late"));
        drop((host, c));
        remove(&dir);
    }

    /// The whole connection to the host would end on an answer that can't be read.
    #[test]
    fn a_newer_host_is_understood_as_far_as_possible() {
        for reply in [r#"{"Env":{"kind":"mssql","host":"x"}}"#, r#"{"Env":{"tls":"new"}}"#, r#""Later""#] {
            let a: Answer = serde_json::from_str(&format!(r#"{{"id":7,"waits":true,"reply":{reply}}}"#)).unwrap();
            assert_eq!((a.id, a.waits, a.reply), (7, true, Reply::Done));
        }
    }

    #[test]
    fn a_failing_client_is_answered() {
        assert_eq!(guarded(|| -> Result<(), String> { panic!("on purpose") }).unwrap_err(), FAILED);
    }

    #[test]
    fn no_directory_no_env() {
        let (tx, rx) = mpsc::channel();
        Host::new(move |m| tx.send(m.clone()).is_ok()).ask(Ask { id: 1, conn: 0, op: Op::Env(PathBuf::new()) });
        assert!(matches!(rx.recv().unwrap(), Msg::DbAnswer(a) if a.reply == Reply::Env(None)));
    }

    #[test]
    fn a_newer_client_is_told() {
        let ask: Ask = serde_json::from_str(r#"{"id":7,"conn":1,"op":{"Explain":"x"},"later":1}"#).unwrap();
        assert_eq!(ask, Ask { id: 7, conn: 1, op: Op::Unknown });
        let (tx, rx) = mpsc::channel();
        Host::new(move |m| tx.send(m.clone()).is_ok()).ask(ask);
        assert!(matches!(rx.recv().unwrap(), Msg::DbAnswer(a) if a.id == 7 && a.error.is_some()));
    }
}
