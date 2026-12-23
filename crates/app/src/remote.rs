//! Remote mode (#121): this app shows and drives the sessions of a Dirigent running on another machine. The client
//! runs `ssh <host> <ATTACH>`, which starts `dirigent-hook attach` there (`hook::attach::bridge`), joined to that
//! app's attach endpoint; SSH does the auth and the encryption, no port is opened.
//!
//! Frames both ways: `u32 LE len | u8 kind | payload`, `len` counting from the kind. Both sides open with `Hello`
//! (the version). The host sends its session list whenever it changes. The client attaches to one session at a time:
//! the host answers with a snapshot of its terminal (`session::snapshot`), then its output bytes and size changes as
//! they happen; the client's own terminal parses the same bytes and stays identical. Typing goes the other way.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use session::{Feed, Viewer};

/// Bumped when the frames change: each side refuses another.
pub const VERSION: u32 = 5;
const MAX_FRAME: usize = 64 << 20;

/// Run on the host by the client's ssh: the first helper found (Windows' through WSL, then a Linux install).
/// `sh -c`: the login shell may be zsh, where an unmatched glob is an error.
pub const ATTACH: &str = "sh -c 'for f in /mnt/*/Users/*/AppData/Local/Programs/Dirigent/dirigent-hook.exe \
    \"$(command -v dirigent)\" \"$HOME/.local/bin/dirigent\" /usr/bin/dirigent; do \
    [ -x \"$f\" ] && [ -f \"$f\" ] && exec \"$f\" attach; done; \
    echo \"dirigent: not installed on this machine\" >&2; exit 127'";

/// A session on the host as the client lists it: what its row in the host's Sessions panel shows, in that order.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Info {
    pub id: u64,
    pub title: String,
    pub cwd: String,
    /// Its project group's name ("Other" outside projects), directory (new sessions there; None: "Other") and
    /// color (0xRRGGBB).
    #[serde(default)]
    pub group: String,
    #[serde(default)]
    pub root: Option<String>,
    #[serde(default)]
    pub color: Option<u32>,
    /// The second line: the branch (`branch`), else the short path.
    #[serde(default)]
    pub second: String,
    #[serde(default)]
    pub branch: bool,
    #[serde(default)]
    pub state: AgentState,
    /// Finished while nobody looked.
    #[serde(default)]
    pub unseen: bool,
    /// "5m": since the agent's last activity.
    #[serde(default)]
    pub ago: Option<String>,
    /// "<1m": how long it's been in `state` (the session header's "Working · <1m").
    #[serde(default)]
    pub since: Option<String>,
    /// Changed files (when its agent ran), lines added, removed.
    #[serde(default)]
    pub changes: Option<(Option<u64>, u64, u64)>,
    /// The bar above its terminal ("Resume Claude session?").
    #[serde(default)]
    pub banner: Option<crate::terminal_view::Banner>,
}

/// The attached session's repo as the host's Changes panel has it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Changes {
    pub tab: u64,
    pub branch: String,
    pub files: Vec<ChangedFile>,
    /// Changed files beyond those listed.
    pub more: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChangedFile {
    pub path: String,
    /// git's status letter: M, A, D, R, C, T, U, ? (untracked).
    pub kind: char,
    pub lines: Option<(u32, u32)>,
}

/// One file's diff against HEAD on the host: each line's kind (`h` header, `m` meta, `@` hunk, `+`, `-`, ` `) and
/// text.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FileDiff {
    pub tab: u64,
    pub path: String,
    pub lines: Vec<(char, String)>,
    pub truncated: bool,
}

/// What a git action there did: `Commit` / `Push` answered with what git said.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GitDone {
    pub tab: u64,
    pub ok: bool,
    pub text: String,
}

/// A branch of a session's repo there (`git::write::Branch` without upstream details).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BranchInfo {
    pub name: String,
    pub remote: bool,
    pub current: bool,
    pub ab: Option<(u32, u32)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BranchList {
    pub tab: u64,
    pub list: Result<Vec<BranchInfo>, String>,
}

/// A content search over a session's project there; `id` pairs it with its `Found`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SearchReq {
    pub id: u64,
    pub text: String,
    pub regex: bool,
    pub case: bool,
    pub word: bool,
}

/// A matching line: its number, text, and the match's start and end in it.
pub type FoundLine = (u32, String, usize, usize);

/// Matching files: path, then its lines.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Found {
    pub id: u64,
    pub files: Vec<(String, Vec<FoundLine>)>,
    pub capped: bool,
    pub error: Option<String>,
}

fn search(root: &Path, q: SearchReq, cancel: &AtomicBool) -> Found {
    let query = git::search::Query { text: q.text, regex: q.regex, case: q.case, word: q.word };
    let re = match query.compile() {
        Ok(re) => re,
        Err(e) => return Found { id: q.id, error: Some(e), ..Default::default() },
    };
    let ix = git::index::Index::build(root, false, git::index::CAP);
    let files = Mutex::new(Vec::new());
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get().saturating_sub(1)).clamp(1, 8);
    let capped = git::search::search(root, &ix.files, &re, threads, cancel, &|f| {
        let hits = f.hits.into_iter().map(|h| (h.line, h.text, h.range.start, h.range.end)).collect();
        files.lock().unwrap().push((f.rel, hits));
    });
    let mut files = files.into_inner().unwrap();
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Found { id: q.id, files, capped, error: None }
}

/// A directory under a session's directory on the host (`rel` from it, `/`-separated; "" is the directory).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DirList {
    pub tab: u64,
    pub rel: String,
    /// Name, is a directory, ignored by git.
    pub entries: Vec<(String, bool, bool)>,
    pub error: Option<String>,
}

/// A file's text on the host, or why there is none to show.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FileText {
    pub tab: u64,
    pub rel: String,
    pub text: Option<String>,
    pub error: Option<String>,
}

/// What the New session dialog needs to know about a project there (`Msg::Project`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProjectInfo {
    pub dir: String,
    /// Its current branch and all of them (none: not a git repo).
    pub current: String,
    pub branches: Vec<String>,
    /// The project's defaults: claude starts, the branch prefix.
    pub claude: bool,
    pub prefix: Option<String>,
}

/// The New session dialog's choices for a session in project `dir` there.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NewReq {
    pub dir: String,
    pub name: Option<String>,
    pub claude: bool,
    pub prompt: Option<String>,
    /// In a new worktree (where that project puts them): the branch to create and its base.
    pub worktree: Option<(String, String)>,
}

/// A new session as `q` asks, its worktree first (git runs a while: not on the UI thread).
fn create(ui: &async_channel::Sender<HostReq>, q: NewReq) -> Result<u64, String> {
    let gone = || "the host is closing".to_string();
    let root = PathBuf::from(&q.dir);
    let path = match &q.worktree {
        Some((branch, base)) => {
            let d = ask(ui, |tx| HostReq::Defaults(root.clone(), tx)).ok_or_else(gone)?;
            let path = crate::projects::worktree_path(&root, d.worktrees_dir.as_deref(), branch);
            crate::git_ops::add_worktree(&root, branch, &path, base)?;
            Some(path)
        }
        None => None,
    };
    let dir = q.dir.clone();
    ask(ui, |tx| HostReq::Create(q, path, tx)).ok_or_else(gone)?.ok_or(format!("no such directory on the host: {dir}"))
}

/// The largest file sent whole.
const MAX_FILE: u64 = 2 << 20;

/// `rel` under `root` when it stays there (no `..`, not absolute).
fn under(root: &Path, rel: &str) -> Option<PathBuf> {
    let mut p = root.to_path_buf();
    for part in rel.split('/').filter(|s| !s.is_empty()) {
        if part == ".." || part == "." || part.contains(['\\', ':']) {
            return None;
        }
        p.push(part);
    }
    Some(p)
}

fn list(tab: u64, root: &Path, rel: String) -> DirList {
    let Some(dir) = under(root, &rel) else {
        return DirList { tab, rel, error: Some("not under the session's directory".into()), ..Default::default() };
    };
    match git::list_dir(&dir) {
        Ok(l) => DirList {
            tab,
            rel,
            entries: l.entries.into_iter().map(|e| (e.name, e.is_dir, e.ignored)).collect(),
            error: None,
        },
        Err(e) => DirList { tab, rel, error: Some(e.to_string()), ..Default::default() },
    }
}

fn read_text(tab: u64, root: &Path, rel: String) -> FileText {
    let err = |rel: String, e: String| FileText { tab, rel, text: None, error: Some(e) };
    let Some(path) = under(root, &rel) else { return err(rel, "not under the session's directory".into()) };
    match std::fs::metadata(&path) {
        Ok(m) if m.len() > MAX_FILE => return err(rel, format!("too big to show here ({} KB)", m.len() / 1024)),
        Err(e) => return err(rel, e.to_string()),
        Ok(_) => {}
    }
    match std::fs::read(&path) {
        Ok(b) if b.contains(&0) => err(rel, "binary file".into()),
        Ok(b) => FileText { tab, rel, text: Some(String::from_utf8_lossy(&b).into_owned()), error: None },
        Err(e) => err(rel, e.to_string()),
    }
}

/// Claude's 5-hour and weekly usage limits as the host's status bar has them.
pub type Limits = (Option<hook::Limit>, Option<hook::Limit>);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentState {
    #[default]
    None,
    Resumable,
    Ready,
    Working,
    NeedsYou,
    Done,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Msg {
    Hello(u32),
    // Client → host.
    Attach(u64),
    Input(u64, Vec<u8>),
    Resize(u64, u16, u16),
    /// A new session in this directory on the host ("": where its last one opened); the client gets it attached.
    New(String),
    /// The New session dialog for a project's directory there (`ProjectInfo` answers), and its Create (`Created`
    /// answers: the new session's id, or why there is none).
    Project(String),
    Create(NewReq),
    /// A changed file's diff in a session's repo (`Changes`): answered with `Diff`.
    DiffOf(u64, String),
    /// A directory's entries / a file's text under a session's directory (`DirList`, `FileText`).
    ListDir(u64, String),
    ReadFile(u64, String),
    /// Every change in a session's repo committed with this message; its branch pushed (`GitDone` answers).
    Commit(u64, String),
    Push(u64),
    /// The repo's branches (`BranchList` answers); switch to one: b'l' local, b'r' a remote one (tracking), b'c' a new
    /// one from the current (`GitDone` answers).
    Branches(u64),
    Switch(u64, u8, String),
    Search(u64, SearchReq),
    /// The bar above a session's terminal answered: resume its Claude session (true) or only put the bar away.
    Banner(u64, bool),
    /// Close a session on the host, as its x there does (the client asked first when an agent runs in it).
    Close(u64),
    // Host → client.
    Sessions(Vec<Info>),
    /// Claude's usage limits there (5 hours, week), for the status bar.
    Limits(Limits),
    /// The attached session's changed files, sent when they change.
    Changes(Changes),
    Diff(FileDiff),
    Dir(DirList),
    File(FileText),
    GitDone(GitDone),
    BranchList(BranchList),
    Found(Found),
    ProjectInfo(ProjectInfo),
    Created(Result<u64, String>),
    Snapshot(u64, u16, u16, Vec<u8>),
    Out(u64, Vec<u8>),
    Size(u64, u16, u16),
    /// The screen drawn again over what the client shows (`Feed::Redraw`).
    Redraw(u64, Vec<u8>),
    /// The session ended, or the client fell too far behind its output (attach again for a new snapshot).
    Ended(u64),
    Error(String),
}

fn bad(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("remote: bad {what}"))
}

pub fn write(w: &mut dyn Write, m: &Msg) -> io::Result<()> {
    let mut b = vec![0u8; 4];
    let tab = |b: &mut Vec<u8>, kind: u8, t: u64| {
        b.push(kind);
        b.extend(t.to_le_bytes());
    };
    match m {
        Msg::Hello(v) => {
            b.push(1);
            b.extend(v.to_le_bytes());
        }
        Msg::Attach(t) => tab(&mut b, 2, *t),
        Msg::Input(t, bytes) => {
            tab(&mut b, 3, *t);
            b.extend(bytes);
        }
        Msg::Resize(t, c, r) => {
            tab(&mut b, 4, *t);
            b.extend(c.to_le_bytes());
            b.extend(r.to_le_bytes());
        }
        Msg::New(dir) => {
            b.push(5);
            b.extend(dir.as_bytes());
        }
        Msg::Project(dir) => {
            b.push(35);
            b.extend(dir.as_bytes());
        }
        Msg::Create(q) => {
            b.push(36);
            b.extend(serde_json::to_vec(q).map_err(io::Error::other)?);
        }
        Msg::ProjectInfo(p) => {
            b.push(25);
            b.extend(serde_json::to_vec(p).map_err(io::Error::other)?);
        }
        Msg::Created(r) => {
            b.push(26);
            b.extend(serde_json::to_vec(r).map_err(io::Error::other)?);
        }
        Msg::Banner(t, resume) => {
            tab(&mut b, 37, *t);
            b.push(*resume as u8);
        }
        Msg::Close(t) => tab(&mut b, 7, *t),
        Msg::Commit(t, m) => {
            tab(&mut b, 30, *t);
            b.extend(m.as_bytes());
        }
        Msg::Push(t) => tab(&mut b, 31, *t),
        Msg::Branches(t) => tab(&mut b, 32, *t),
        Msg::Switch(t, how, name) => {
            tab(&mut b, 33, *t);
            b.push(*how);
            b.extend(name.as_bytes());
        }
        Msg::Search(t, q) => {
            tab(&mut b, 34, *t);
            b.extend(serde_json::to_vec(q).map_err(io::Error::other)?);
        }
        Msg::BranchList(l) => {
            b.push(23);
            b.extend(serde_json::to_vec(l).map_err(io::Error::other)?);
        }
        Msg::Found(f) => {
            b.push(24);
            b.extend(serde_json::to_vec(f).map_err(io::Error::other)?);
        }
        Msg::GitDone(g) => {
            b.push(22);
            b.extend(serde_json::to_vec(g).map_err(io::Error::other)?);
        }
        Msg::ListDir(t, rel) => {
            tab(&mut b, 8, *t);
            b.extend(rel.as_bytes());
        }
        Msg::ReadFile(t, rel) => {
            tab(&mut b, 9, *t);
            b.extend(rel.as_bytes());
        }
        Msg::Dir(d) => {
            b.push(20);
            b.extend(serde_json::to_vec(d).map_err(io::Error::other)?);
        }
        Msg::File(f) => {
            b.push(21);
            b.extend(serde_json::to_vec(f).map_err(io::Error::other)?);
        }
        Msg::DiffOf(t, path) => {
            tab(&mut b, 6, *t);
            b.extend(path.as_bytes());
        }
        Msg::Changes(c) => {
            b.push(18);
            b.extend(serde_json::to_vec(c).map_err(io::Error::other)?);
        }
        Msg::Diff(d) => {
            b.push(19);
            b.extend(serde_json::to_vec(d).map_err(io::Error::other)?);
        }
        Msg::Sessions(list) => {
            b.push(10);
            b.extend(serde_json::to_vec(list).map_err(io::Error::other)?);
        }
        Msg::Limits(l) => {
            b.push(16);
            b.extend(serde_json::to_vec(l).map_err(io::Error::other)?);
        }
        Msg::Snapshot(t, c, r, bytes) => {
            tab(&mut b, 11, *t);
            b.extend(c.to_le_bytes());
            b.extend(r.to_le_bytes());
            b.extend(bytes);
        }
        Msg::Out(t, bytes) => {
            tab(&mut b, 12, *t);
            b.extend(bytes);
        }
        Msg::Size(t, c, r) => {
            tab(&mut b, 13, *t);
            b.extend(c.to_le_bytes());
            b.extend(r.to_le_bytes());
        }
        Msg::Ended(t) => tab(&mut b, 14, *t),
        Msg::Redraw(t, bytes) => {
            tab(&mut b, 17, *t);
            b.extend(bytes);
        }
        Msg::Error(e) => {
            b.push(15);
            b.extend(e.as_bytes());
        }
    }
    let len = (b.len() - 4) as u32;
    b[..4].copy_from_slice(&len.to_le_bytes());
    w.write_all(&b)?;
    w.flush()
}

pub fn read(r: &mut dyn Read) -> io::Result<Msg> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len == 0 || len > MAX_FRAME {
        return Err(bad("frame length"));
    }
    let mut b = vec![0u8; len];
    r.read_exact(&mut b)?;
    let (kind, p) = (b[0], &b[1..]);
    let u64_at =
        |i: usize| p.get(i..i + 8).map(|s| u64::from_le_bytes(s.try_into().unwrap())).ok_or_else(|| bad("frame"));
    let u16_at =
        |i: usize| p.get(i..i + 2).map(|s| u16::from_le_bytes(s.try_into().unwrap())).ok_or_else(|| bad("frame"));
    let rest = |i: usize| p.get(i..).map(<[u8]>::to_vec).ok_or_else(|| bad("frame"));
    Ok(match kind {
        1 => Msg::Hello(p.get(..4).map(|s| u32::from_le_bytes(s.try_into().unwrap())).ok_or_else(|| bad("hello"))?),
        2 => Msg::Attach(u64_at(0)?),
        3 => Msg::Input(u64_at(0)?, rest(8)?),
        4 => Msg::Resize(u64_at(0)?, u16_at(8)?, u16_at(10)?),
        5 => Msg::New(String::from_utf8_lossy(p).into_owned()),
        7 => Msg::Close(u64_at(0)?),
        37 => Msg::Banner(u64_at(0)?, rest(8)?.first() == Some(&1)),
        35 => Msg::Project(String::from_utf8_lossy(p).into_owned()),
        36 => Msg::Create(serde_json::from_slice(p).map_err(|_| bad("new session"))?),
        25 => Msg::ProjectInfo(serde_json::from_slice(p).map_err(|_| bad("project"))?),
        26 => Msg::Created(serde_json::from_slice(p).map_err(|_| bad("new session"))?),
        30 => Msg::Commit(u64_at(0)?, String::from_utf8_lossy(&rest(8)?).into_owned()),
        31 => Msg::Push(u64_at(0)?),
        32 => Msg::Branches(u64_at(0)?),
        33 => {
            let r = rest(8)?;
            let (&how, name) = r.split_first().ok_or_else(|| bad("switch"))?;
            Msg::Switch(u64_at(0)?, how, String::from_utf8_lossy(name).into_owned())
        }
        34 => Msg::Search(u64_at(0)?, serde_json::from_slice(&rest(8)?).map_err(|_| bad("search"))?),
        23 => Msg::BranchList(serde_json::from_slice(p).map_err(|_| bad("branches"))?),
        24 => Msg::Found(serde_json::from_slice(p).map_err(|_| bad("search results"))?),
        22 => Msg::GitDone(serde_json::from_slice(p).map_err(|_| bad("git result"))?),
        8 => Msg::ListDir(u64_at(0)?, String::from_utf8_lossy(&rest(8)?).into_owned()),
        9 => Msg::ReadFile(u64_at(0)?, String::from_utf8_lossy(&rest(8)?).into_owned()),
        20 => Msg::Dir(serde_json::from_slice(p).map_err(|_| bad("directory"))?),
        21 => Msg::File(serde_json::from_slice(p).map_err(|_| bad("file"))?),
        6 => Msg::DiffOf(u64_at(0)?, String::from_utf8_lossy(&rest(8)?).into_owned()),
        18 => Msg::Changes(serde_json::from_slice(p).map_err(|_| bad("changes"))?),
        19 => Msg::Diff(serde_json::from_slice(p).map_err(|_| bad("diff"))?),
        10 => Msg::Sessions(serde_json::from_slice(p).map_err(|_| bad("session list"))?),
        11 => Msg::Snapshot(u64_at(0)?, u16_at(8)?, u16_at(10)?, rest(12)?),
        12 => Msg::Out(u64_at(0)?, rest(8)?),
        13 => Msg::Size(u64_at(0)?, u16_at(8)?, u16_at(10)?),
        14 => Msg::Ended(u64_at(0)?),
        15 => Msg::Error(String::from_utf8_lossy(p).into_owned()),
        17 => Msg::Redraw(u64_at(0)?, rest(8)?),
        16 => Msg::Limits(serde_json::from_slice(p).map_err(|_| bad("limits"))?),
        _ => return Err(bad("frame kind")),
    })
}

/// What a client's connection thread needs from the UI thread (which owns the sessions).
pub enum HostReq {
    List(std::sync::mpsc::Sender<Vec<Info>>),
    Limits(std::sync::mpsc::Sender<Limits>),
    /// A session's repo and its latest status (None: not in a repo, or no such session).
    Changes(u64, std::sync::mpsc::Sender<Option<(git::Repo, Arc<git::Status>)>>),
    Close(u64),
    /// `Msg::Banner`; also (false) when the client types into the session.
    Banner(u64, bool),
    /// A session's directory: its repo's root, else where it runs.
    Root(u64, std::sync::mpsc::Sender<Option<PathBuf>>),
    /// A new session in a directory: its id, None when the directory isn't there.
    New(String, std::sync::mpsc::Sender<Option<u64>>),
    /// A project's defaults (the default ones when it isn't remembered).
    Defaults(PathBuf, std::sync::mpsc::Sender<crate::projects::Project>),
    /// The dialog's session, in this new worktree if any: its id, None when the directory isn't there.
    Create(NewReq, Option<PathBuf>, std::sync::mpsc::Sender<Option<u64>>),
    Viewer(u64, std::sync::mpsc::Sender<Option<Viewer>>),
    /// The client's columns and rows for a session (0, 0: it detached).
    Resize(u64, u16, u16),
}

/// Serves clients on the attach endpoint; their requests come out of the returned channel for the UI to answer.
pub fn serve(l: hook::attach::Listener) -> io::Result<async_channel::Receiver<HostReq>> {
    let (tx, rx) = async_channel::unbounded();
    hook::attach::serve(l, move |r, w| host_client(r, w, &tx))?;
    Ok(rx)
}

/// Asks the UI; None once it is gone.
fn ask<T>(ui: &async_channel::Sender<HostReq>, req: impl FnOnce(std::sync::mpsc::Sender<T>) -> HostReq) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    ui.send_blocking(req(tx)).ok()?;
    rx.recv().ok()
}

/// One client, until it disconnects.
fn host_client(mut r: hook::attach::Reader, w: hook::attach::Writer, ui: &async_channel::Sender<HostReq>) {
    let w = Arc::new(Mutex::new(w));
    let send = {
        let w = w.clone();
        move |m: &Msg| write(&mut *w.lock().unwrap(), m).is_ok()
    };
    if !send(&Msg::Hello(VERSION)) {
        return;
    }
    match read(&mut r) {
        Ok(Msg::Hello(VERSION)) => {}
        Ok(Msg::Hello(v)) => {
            send(&Msg::Error(format!("this Dirigent speaks remote version {VERSION}, yours {v}: update both")));
            return;
        }
        _ => return,
    }
    // Bumped when the client detaches (attaches elsewhere or leaves): that attachment's forwarder stops.
    let generation = Arc::new(AtomicU64::new(0));
    // The attached session, and whether it put out anything since its last redraw.
    let current: Arc<Mutex<Option<(u64, Viewer)>>> = Arc::default();
    let dirty = Arc::new(AtomicBool::new(false));
    {
        // ponytail: the list is polled every second; push from the UI if that ever shows.
        let (ui, send, generation) = (ui.clone(), send.clone(), generation.clone());
        let (current, dirty) = (current.clone(), dirty.clone());
        let _ = std::thread::Builder::new().name("attach-list".into()).spawn(move || {
            let (mut last, mut last_limits) = (None, None);
            let mut last_status: Option<(u64, Arc<git::Status>)> = None;
            while generation.load(Ordering::Relaxed) != u64::MAX {
                let Some(limits) = ask(&ui, HostReq::Limits) else { return };
                if last_limits != Some(limits) {
                    if !send(&Msg::Limits(limits)) {
                        return;
                    }
                    last_limits = Some(limits);
                }
                let Some(list) = ask(&ui, HostReq::List) else { return };
                if last.as_ref() != Some(&list) {
                    if !send(&Msg::Sessions(list.clone())) {
                        return;
                    }
                    last = Some(list);
                }
                // Once a second while it changes: the screen again, so a client that drifted from it (whatever
                // made it) shows it right. ponytail: a whole screen a second; diff it if that ever shows.
                let now = current.lock().unwrap().clone();
                if dirty.swap(false, Ordering::Relaxed)
                    && let Some((_, v)) = &now
                {
                    v.redraw();
                }
                // Its changed files, when git's status of them is a new one.
                if let Some((tab, _)) = now
                    && let Some(Some((_, status))) = ask(&ui, |tx| HostReq::Changes(tab, tx))
                    && last_status.as_ref().is_none_or(|(t, s)| *t != tab || !Arc::ptr_eq(s, &status))
                {
                    let files = status
                        .files
                        .iter()
                        .map(|f| ChangedFile { path: f.path.clone(), kind: f.kind, lines: f.lines })
                        .collect();
                    let c = Changes { tab, branch: status.branch.clone(), files, more: status.more };
                    if !send(&Msg::Changes(c)) {
                        return;
                    }
                    last_status = Some((tab, status));
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        });
    }
    let mut attached: Option<(u64, Viewer, async_channel::Receiver<Feed>)> = None;
    let detach = |a: &mut Option<(u64, Viewer, async_channel::Receiver<Feed>)>| {
        *current.lock().unwrap() = None;
        if let Some((tab, _, feed)) = a.take() {
            feed.close();
            let _ = ui.send_blocking(HostReq::Resize(tab, 0, 0)); // gone: the host's own size again
        }
    };
    let mut searching = Arc::new(AtomicBool::new(false));
    loop {
        // A new session is attached right away.
        let m = match read(&mut r) {
            Ok(Msg::New(dir)) => match ask(ui, |tx| HostReq::New(dir.clone(), tx)).flatten() {
                Some(id) => Ok(Msg::Attach(id)),
                None => {
                    send(&Msg::Error(format!("no such directory on the host: {dir}")));
                    continue;
                }
            },
            m => m,
        };
        match m {
            Ok(Msg::Attach(tab)) => {
                // Bumped first: the old forwarder must not report its closed queue as an ended session.
                let my = generation.fetch_add(1, Ordering::Relaxed) + 1;
                detach(&mut attached);
                let Some(viewer) = ask(ui, |tx| HostReq::Viewer(tab, tx)).flatten() else {
                    send(&Msg::Ended(tab));
                    continue;
                };
                let (size, snap, feed) = viewer.subscribe();
                if !send(&Msg::Snapshot(tab, size.cols, size.rows, snap)) {
                    feed.close();
                    break;
                }
                *current.lock().unwrap() = Some((tab, viewer.clone()));
                let (f, send, generation, dirty) = (feed.clone(), send.clone(), generation.clone(), dirty.clone());
                let _ = std::thread::Builder::new().name("attach-out".into()).spawn(move || {
                    while let Ok(x) = f.recv_blocking() {
                        let ok = match x {
                            Feed::Out(b) => {
                                dirty.store(true, Ordering::Relaxed);
                                send(&Msg::Out(tab, b))
                            }
                            Feed::Resize(s) => send(&Msg::Size(tab, s.cols, s.rows)),
                            Feed::Redraw(b) => send(&Msg::Redraw(tab, b)),
                        };
                        if !ok {
                            return;
                        }
                    }
                    // Closed by the session (exit, or this client too far behind), not by a detach.
                    if generation.load(Ordering::Relaxed) == my {
                        send(&Msg::Ended(tab));
                    }
                });
                attached = Some((tab, viewer, feed));
            }
            Ok(Msg::DiffOf(tab, path)) => {
                let Some(Some((repo, status))) = ask(ui, |tx| HostReq::Changes(tab, tx)) else { continue };
                let send = send.clone();
                // git runs a while on big files: off this thread, which reads the client's input.
                let _ = std::thread::Builder::new().name("attach-diff".into()).spawn(move || {
                    let Some(file) = status.files.iter().find(|f| f.path == path) else { return };
                    let d = git::diff(&repo, file, || false).unwrap_or_default();
                    let lines = d
                        .lines
                        .into_iter()
                        .map(|l| {
                            let k = match l.kind {
                                git::LineKind::Header => 'h',
                                git::LineKind::Meta => 'm',
                                git::LineKind::Hunk => '@',
                                git::LineKind::Add => '+',
                                git::LineKind::Del => '-',
                                git::LineKind::Context => ' ',
                            };
                            (k, l.text)
                        })
                        .collect();
                    send(&Msg::Diff(FileDiff { tab, path, lines, truncated: d.truncated }));
                });
            }
            Ok(Msg::ListDir(tab, rel)) => {
                let Some(Some(root)) = ask(ui, |tx| HostReq::Root(tab, tx)) else { continue };
                let send = send.clone();
                let _ = std::thread::Builder::new()
                    .name("attach-files".into())
                    .spawn(move || send(&Msg::Dir(list(tab, &root, rel))));
            }
            Ok(Msg::ReadFile(tab, rel)) => {
                let Some(Some(root)) = ask(ui, |tx| HostReq::Root(tab, tx)) else { continue };
                let send = send.clone();
                let _ = std::thread::Builder::new()
                    .name("attach-files".into())
                    .spawn(move || send(&Msg::File(read_text(tab, &root, rel))));
            }
            Ok(m @ (Msg::Commit(..) | Msg::Push(_))) => {
                let tab = match &m {
                    Msg::Commit(t, _) | Msg::Push(t) => *t,
                    _ => unreachable!(),
                };
                let Some(Some((repo, _))) = ask(ui, |tx| HostReq::Changes(tab, tx)) else {
                    send(&Msg::GitDone(GitDone { tab, ok: false, text: "not in a repository".into() }));
                    continue;
                };
                let send = send.clone();
                let _ = std::thread::Builder::new().name("attach-git".into()).spawn(move || {
                    let r = match m {
                        Msg::Commit(_, message) => git::write::stage_all(&repo)
                            .and_then(|_| git::write::commit(&repo, &message, false))
                            .map(|_| "Committed".to_string()),
                        // Publishes a branch without an upstream, like the local panel.
                        _ => crate::git_ops::push(&repo.root, &Default::default())
                            .map(|d| d.note.unwrap_or_default().to_string()),
                    };
                    let g = match r {
                        Ok(text) => {
                            GitDone { tab, ok: true, text: if text.trim().is_empty() { "Done".into() } else { text } }
                        }
                        Err(e) => GitDone { tab, ok: false, text: e.to_string() },
                    };
                    send(&Msg::GitDone(g));
                });
            }
            Ok(Msg::Branches(tab)) => {
                let Some(Some(root)) = ask(ui, |tx| HostReq::Root(tab, tx)) else { continue };
                let send = send.clone();
                let _ = std::thread::Builder::new().name("attach-git".into()).spawn(move || {
                    let list = git::write::branches_full(&root)
                        .map(|v| {
                            v.into_iter()
                                .map(|b| BranchInfo { name: b.name, remote: b.remote, current: b.current, ab: b.ab })
                                .collect()
                        })
                        .map_err(|e| e.to_string());
                    send(&Msg::BranchList(BranchList { tab, list }));
                });
            }
            Ok(Msg::Switch(tab, how, name)) => {
                let Some(Some(root)) = ask(ui, |tx| HostReq::Root(tab, tx)) else { continue };
                let send = send.clone();
                let _ = std::thread::Builder::new().name("attach-git".into()).spawn(move || {
                    let r = match how {
                        b'r' => git::write::switch_remote(&root, &name),
                        b'c' => git::write::create_branch(&root, &name),
                        _ => git::write::switch(&root, &name),
                    };
                    let g = match r {
                        Ok(()) => GitDone {
                            tab,
                            ok: true,
                            text: format!(
                                "On {}",
                                name.split_once('/').filter(|_| how == b'r').map_or(&*name, |(_, n)| n)
                            ),
                        },
                        Err(e) => GitDone { tab, ok: false, text: e.to_string() },
                    };
                    send(&Msg::GitDone(g));
                });
            }
            Ok(Msg::Search(tab, q)) => {
                // The one still running is for an older query: stopped.
                searching.store(true, Ordering::Relaxed);
                searching = Arc::new(AtomicBool::new(false));
                let Some(Some(root)) = ask(ui, |tx| HostReq::Root(tab, tx)) else { continue };
                let (send, cancel) = (send.clone(), searching.clone());
                let _ = std::thread::Builder::new()
                    .name("attach-search".into())
                    .spawn(move || send(&Msg::Found(search(&root, q, &cancel))));
            }
            Ok(Msg::Project(dir)) => {
                let (ui, send) = (ui.clone(), send.clone());
                let _ = std::thread::Builder::new().name("attach-git".into()).spawn(move || {
                    let root = PathBuf::from(&dir);
                    let Some(d) = ask(&ui, |tx| HostReq::Defaults(root.clone(), tx)) else { return };
                    let (current, branches) = git::write::branches(&root).unwrap_or_default();
                    send(&Msg::ProjectInfo(ProjectInfo {
                        dir,
                        current,
                        branches,
                        claude: d.auto_claude,
                        prefix: d.branch_prefix,
                    }));
                });
            }
            Ok(Msg::Create(q)) => {
                let (ui, send) = (ui.clone(), send.clone());
                let _ = std::thread::Builder::new()
                    .name("attach-git".into())
                    .spawn(move || send(&Msg::Created(create(&ui, q))));
            }
            Ok(Msg::Close(tab)) => {
                if ui.send_blocking(HostReq::Close(tab)).is_err() {
                    break;
                }
            }
            Ok(Msg::Banner(tab, resume)) => {
                if ui.send_blocking(HostReq::Banner(tab, resume)).is_err() {
                    break;
                }
            }
            Ok(Msg::Input(tab, bytes)) => {
                if let Some((t, v, _)) = &attached
                    && *t == tab
                {
                    // Typing puts the bar away, as it does there (Enter must not resume after a typed line).
                    let _ = ui.send_blocking(HostReq::Banner(tab, false));
                    v.write(&bytes);
                }
            }
            Ok(Msg::Resize(tab, cols, rows)) => {
                if ui.send_blocking(HostReq::Resize(tab, cols, rows)).is_err() {
                    break;
                }
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    generation.store(u64::MAX, Ordering::Relaxed);
    detach(&mut attached);
}

/// What the client's connection brings to the UI.
pub enum Event {
    Sessions(Vec<Info>),
    Limits(Limits),
    Changes(Changes),
    Diff(FileDiff),
    Dir(DirList),
    File(FileText),
    GitDone(GitDone),
    BranchList(BranchList),
    Found(Found),
    ProjectInfo(ProjectInfo),
    Created(Result<u64, String>),
    /// The attached session's terminal: its host size and the queue its snapshot and output arrive on.
    Attached(u64, u16, u16, async_channel::Receiver<Feed>),
    Ended(u64),
    /// The connection is over: why.
    Closed(String),
}

/// How a saved host answers right now (the Connect… dialog).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostStatus {
    Checking,
    /// Its Dirigent answered.
    Running,
    /// ssh got in, but no Dirigent runs (or is installed) there.
    NoDirigent,
    /// ssh reached it and was refused (key, host key).
    Refused,
    Offline,
}

/// Knocks on `dest`: the same ssh as a connection, up to the host's Hello. Blocks up to 12 seconds.
pub fn probe(dest: &str) -> HostStatus {
    let Ok(mut child) = git::cmd("ssh")
        .args(["-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=6", "--", dest, ATTACH])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    else {
        return HostStatus::Offline;
    };
    let (stdin, mut stdout, stderr) = (child.stdin.take(), child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let hello = matches!(read(&mut stdout), Ok(Msg::Hello(_)));
        let mut said = String::new();
        if !hello {
            let _ = stderr.take(16 * 1024).read_to_string(&mut said);
        }
        let _ = tx.send((hello, said));
    });
    let answer = rx.recv_timeout(Duration::from_secs(12));
    drop(stdin); // the host sees the client leave
    let _ = child.kill();
    let _ = child.wait();
    match answer {
        Ok((true, _)) => HostStatus::Running,
        Ok((false, said)) => host_status(&said),
        Err(_) => HostStatus::Offline,
    }
}

/// What ssh's (or the host helper's) complaint says about the host.
fn host_status(said: &str) -> HostStatus {
    if said.contains("Permission denied") || said.contains("Host key verification failed") {
        HostStatus::Refused
    } else if said.contains("dirigent:") {
        HostStatus::NoDirigent
    } else {
        HostStatus::Offline
    }
}

/// The connection to a host: `ssh` running `ATTACH` there.
pub struct Client {
    child: Mutex<std::process::Child>,
    w: Arc<Mutex<std::process::ChildStdin>>,
}

impl Client {
    /// Starts ssh to `dest` (`user@host` or a `~/.ssh/config` host). Keys and agent only: it never asks for a
    /// password. Events come out of the returned channel; `Closed` is the last.
    pub fn connect(dest: &str) -> Result<(Self, async_channel::Receiver<Event>), String> {
        let dest = dest.trim();
        if dest.is_empty() || dest.starts_with('-') || dest.contains(char::is_whitespace) {
            return Err("type the host as user@server or a name from ~/.ssh/config".into());
        }
        let mut child = git::cmd("ssh")
            .args(["-T", "-o", "BatchMode=yes", "-o", "ServerAliveInterval=15", "--", dest, ATTACH])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| format!("can't run ssh: {e}"))?;
        let (mut stdin, mut stdout, stderr) =
            (child.stdin.take().unwrap(), child.stdout.take().unwrap(), child.stderr.take().unwrap());
        write(&mut stdin, &Msg::Hello(VERSION)).map_err(|e| format!("ssh: {e}"))?;
        let (tx, rx) = async_channel::unbounded();
        // ssh's own complaints (host key, auth, the remote command) are why it ended.
        let errors = Arc::new(Mutex::new(String::new()));
        let errors2 = errors.clone();
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = std::io::BufReader::new(stderr).take(16 * 1024).read_to_string(&mut text);
            *errors2.lock().unwrap() = text;
        });
        std::thread::Builder::new()
            .name("remote-client".into())
            .spawn(move || {
                let why = client_loop(&mut stdout, &tx);
                // stderr is complete once ssh exits; give it a moment.
                std::thread::sleep(Duration::from_millis(200));
                let said = errors.lock().unwrap().trim().to_string();
                let _ = tx.send_blocking(Event::Closed(if said.is_empty() { why } else { said }));
            })
            .map_err(|e| e.to_string())?;
        Ok((Self { child: Mutex::new(child), w: Arc::new(Mutex::new(stdin)) }, rx))
    }

    pub fn send(&self, m: &Msg) {
        let _ = write(&mut *self.w.lock().unwrap(), m);
    }

    /// Typing into `tab` (`Session::remote`'s input).
    pub fn input(&self, tab: u64) -> Box<dyn Write + Send> {
        Box::new(Input { w: self.w.clone(), tab })
    }

    /// Asking the host to resize `tab` (`Session::remote`'s resize).
    pub fn resizer(&self, tab: u64) -> Box<dyn Fn(session::Size) + Send + Sync> {
        let w = self.w.clone();
        Box::new(move |s| {
            let _ = write(&mut *w.lock().unwrap(), &Msg::Resize(tab, s.cols, s.rows));
        })
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let mut child = self.child.lock().unwrap();
        let _ = child.kill();
        let _ = child.wait();
    }
}

struct Input {
    w: Arc<Mutex<std::process::ChildStdin>>,
    tab: u64,
}

impl Write for Input {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        write(&mut *self.w.lock().unwrap(), &Msg::Input(self.tab, b.to_vec()))?;
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Reads the host's frames until the connection ends; returns why it did.
fn client_loop(r: &mut dyn Read, tx: &async_channel::Sender<Event>) -> String {
    match read(r) {
        Ok(Msg::Hello(VERSION)) => {}
        Ok(Msg::Hello(v)) => {
            return format!("the host's Dirigent speaks remote version {v}, this one {VERSION}: update both");
        }
        Ok(Msg::Error(e)) => return e,
        Ok(_) => return "the host answered something else than Dirigent".into(),
        Err(e) => return format!("the connection closed ({e})"),
    }
    let mut feed: Option<(u64, async_channel::Sender<Feed>)> = None;
    loop {
        let m = match read(r) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return "The host closed the connection".into(),
            Err(e) => return format!("the connection broke ({e})"),
        };
        let to_feed = |feed: &Option<(u64, async_channel::Sender<Feed>)>, tab: u64, f: Feed| {
            if let Some((t, s)) = feed
                && *t == tab
            {
                let _ = s.send_blocking(f);
            }
        };
        let ev = match m {
            Msg::Sessions(list) => Event::Sessions(list),
            Msg::Limits(l) => Event::Limits(l),
            Msg::Changes(c) => Event::Changes(c),
            Msg::Dir(d) => Event::Dir(d),
            Msg::GitDone(g) => Event::GitDone(g),
            Msg::BranchList(l) => Event::BranchList(l),
            Msg::Found(f) => Event::Found(f),
            Msg::ProjectInfo(p) => Event::ProjectInfo(p),
            Msg::Created(r) => Event::Created(r),
            Msg::File(f) => Event::File(f),
            Msg::Diff(d) => Event::Diff(d),
            Msg::Snapshot(tab, cols, rows, bytes) => {
                let (s, r) = async_channel::unbounded();
                let _ = s.send_blocking(Feed::Out(bytes));
                feed = Some((tab, s));
                Event::Attached(tab, cols, rows, r)
            }
            Msg::Out(tab, bytes) => {
                to_feed(&feed, tab, Feed::Out(bytes));
                continue;
            }
            Msg::Redraw(tab, bytes) => {
                to_feed(&feed, tab, Feed::Redraw(bytes));
                continue;
            }
            Msg::Size(tab, cols, rows) => {
                to_feed(&feed, tab, Feed::Resize(session::Size { cols, rows, cell_width: 0, cell_height: 0 }));
                continue;
            }
            Msg::Ended(tab) => {
                if feed.as_ref().is_some_and(|(t, _)| *t == tab) {
                    feed = None;
                }
                Event::Ended(tab)
            }
            Msg::Error(e) => return e,
            _ => continue,
        };
        if tx.send_blocking(ev).is_err() {
            return String::new();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_stay_under_the_session() {
        let root = Path::new("/srv/api");
        assert_eq!(under(root, ""), Some(root.to_path_buf()));
        assert_eq!(under(root, "src/a.rs"), Some(root.join("src").join("a.rs")));
        for bad in ["..", "src/../../etc", "./x", "a\\..\\b", "C:x"] {
            assert_eq!(under(root, bad), None, "{bad}");
        }
    }

    #[test]
    fn a_failed_knock_says_why() {
        for (said, want) in [
            ("me@pc: Permission denied (publickey,password).", HostStatus::Refused),
            ("Host key verification failed.", HostStatus::Refused),
            ("dirigent: no Dirigent is running on this machine", HostStatus::NoDirigent),
            ("dirigent: not installed on this machine", HostStatus::NoDirigent),
            ("ssh: connect to host pc port 22: Connection timed out", HostStatus::Offline),
            ("", HostStatus::Offline),
        ] {
            assert_eq!(host_status(said), want, "{said}");
        }
    }

    #[test]
    fn frames_round_trip() {
        let all = [
            Msg::Hello(VERSION),
            Msg::Attach(7),
            Msg::Input(7, b"ls\r".to_vec()),
            Msg::Resize(7, 120, 40),
            Msg::New("/srv/api".into()),
            Msg::Project("/srv/api".into()),
            Msg::Create(NewReq {
                dir: "/srv/api".into(),
                name: Some("Esc key".into()),
                claude: true,
                prompt: Some("Fix Esc\nplease".into()),
                worktree: Some(("fix/esc".into(), "main".into())),
            }),
            Msg::ProjectInfo(ProjectInfo {
                dir: "/srv/api".into(),
                current: "main".into(),
                branches: vec!["main".into(), "dev".into()],
                claude: true,
                prefix: Some("fix/".into()),
            }),
            Msg::Created(Ok(9)),
            Msg::Created(Err("already exists".into())),
            Msg::DiffOf(7, "src/a b.rs".into()),
            Msg::Close(7),
            Msg::Banner(7, true),
            Msg::Banner(7, false),
            Msg::Commit(7, "Fix the thing\n\nBody".into()),
            Msg::Push(7),
            Msg::GitDone(GitDone { tab: 7, ok: true, text: "Committed".into() }),
            Msg::Branches(7),
            Msg::Switch(7, b'r', "origin/feat/x".into()),
            Msg::Search(7, SearchReq { id: 3, text: "fn main".into(), word: true, ..Default::default() }),
            Msg::BranchList(BranchList {
                tab: 7,
                list: Ok(vec![BranchInfo { name: "main".into(), current: true, ..Default::default() }]),
            }),
            Msg::Found(Found {
                id: 3,
                files: vec![("src/a.rs".into(), vec![(1, "fn main() {}".into(), 0, 7)])],
                capped: false,
                error: None,
            }),
            Msg::ListDir(7, "src".into()),
            Msg::ReadFile(7, "src/a.rs".into()),
            Msg::Dir(DirList { tab: 7, rel: "src".into(), entries: vec![("a.rs".into(), false, false)], error: None }),
            Msg::File(FileText { tab: 7, rel: "src/a.rs".into(), text: Some("fn main() {}".into()), error: None }),
            Msg::Changes(Changes {
                tab: 7,
                branch: "main".into(),
                files: vec![ChangedFile { path: "a.rs".into(), kind: 'M', lines: Some((3, 1)) }],
                more: 0,
            }),
            Msg::Diff(FileDiff { tab: 7, path: "a.rs".into(), lines: vec![('+', "x".into())], truncated: false }),
            Msg::Sessions(vec![Info {
                id: 3,
                title: "api".into(),
                state: AgentState::Working,
                banner: Some(crate::terminal_view::Banner::Resume("claude --resume x".into())),
                ..Default::default()
            }]),
            Msg::Limits((Some(hook::Limit { used_pct: 32., resets_at: 1_800_000_000 }), None)),
            Msg::Snapshot(7, 80, 24, b"\x1b[0mhi".to_vec()),
            Msg::Out(7, Vec::new()),
            Msg::Size(7, 100, 30),
            Msg::Ended(7),
            Msg::Redraw(7, b"\x1b[1;1Hx".to_vec()),
            Msg::Error("nope".into()),
        ];
        let mut buf = Vec::new();
        for m in &all {
            write(&mut buf, m).unwrap();
        }
        let mut r = &buf[..];
        for m in &all {
            assert_eq!(&read(&mut r).unwrap(), m);
        }
        assert!(read(&mut &[0u8, 0, 0, 0][..]).is_err(), "an empty frame");
        assert!(read(&mut &[1u8, 0, 0, 0, 99][..]).is_err(), "an unknown kind");
    }

    /// The host's side of one client, against a fake UI with one real session: list, attach, snapshot, output,
    /// input, resize, and the end of the session.
    #[test]
    #[cfg(unix)]
    fn a_client_attaches_types_and_follows_a_session() {
        use session::{CommandBuilder, Session, Size};
        let mut cmd = CommandBuilder::new("sh");
        cmd.args(["-c", "printf ready; read x; printf \"got $x\"; sleep 1"]);
        let size = Size { cols: 40, rows: 5, cell_width: 8, cell_height: 16 };
        let s = Session::spawn_command(cmd, &std::env::temp_dir(), size).unwrap();
        while !s.term.lock().renderable_content().display_iter.map(|c| c.c).collect::<String>().contains("ready") {
            std::thread::sleep(Duration::from_millis(20));
        }
        let (ui, reqs) = async_channel::unbounded();
        let viewer = s.viewer();
        let (resized_tx, resized) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            while let Ok(req) = reqs.recv_blocking() {
                match req {
                    HostReq::List(tx) => drop(tx.send(vec![Info { id: 1, title: "t".into(), ..Default::default() }])),
                    HostReq::Limits(tx) => drop(tx.send((None, Some(hook::Limit { used_pct: 39., resets_at: 1 })))),
                    HostReq::Changes(_, tx) => drop(tx.send(None)),
                    HostReq::Close(_) | HostReq::Banner(..) => {}
                    HostReq::Root(_, tx) => drop(tx.send(None)),
                    HostReq::New(_, tx) => drop(tx.send(None)),
                    HostReq::Defaults(_, tx) => drop(tx.send(Default::default())),
                    HostReq::Create(q, path, tx) => {
                        let made = q.dir == "/there" && path.is_none() && q.name.is_some();
                        let _ = tx.send(made.then_some(1));
                    }
                    HostReq::Viewer(id, tx) => drop(tx.send((id == 1).then(|| viewer.clone()))),
                    HostReq::Resize(id, c, r) => drop(resized_tx.send((id, c, r))),
                }
            }
        });
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let (hr, hw) = (b.try_clone().unwrap(), b);
        std::thread::spawn(move || host_client(Box::new(hr), Box::new(hw), &ui));
        let (mut r, mut w) = (a.try_clone().unwrap(), a);
        write(&mut w, &Msg::Hello(VERSION)).unwrap();
        assert_eq!(read(&mut r).unwrap(), Msg::Hello(VERSION));
        assert!(matches!(read(&mut r).unwrap(), Msg::Limits((None, Some(l))) if l.used_pct == 39.));
        assert!(matches!(read(&mut r).unwrap(), Msg::Sessions(l) if l.len() == 1));
        // The New session dialog: a made session answers its id, a missing directory why not.
        let q = |dir: &str| Msg::Create(NewReq { dir: dir.into(), name: Some("n".into()), ..Default::default() });
        write(&mut w, &q("/there")).unwrap();
        assert_eq!(read(&mut r).unwrap(), Msg::Created(Ok(1)));
        write(&mut w, &q("/gone")).unwrap();
        assert!(matches!(read(&mut r).unwrap(), Msg::Created(Err(e)) if e.contains("/gone")));
        write(&mut w, &Msg::Attach(9)).unwrap();
        assert_eq!(read(&mut r).unwrap(), Msg::Ended(9), "no such session");
        write(&mut w, &Msg::Attach(1)).unwrap();
        let Msg::Snapshot(1, 40, 5, snap) = read(&mut r).unwrap() else { panic!("a snapshot") };
        assert!(String::from_utf8_lossy(&snap).contains("ready"));
        write(&mut w, &Msg::Input(1, b"yes\r".to_vec())).unwrap();
        write(&mut w, &Msg::Resize(1, 30, 4)).unwrap();
        assert_eq!(resized.recv_timeout(Duration::from_secs(5)).unwrap(), (1, 30, 4));
        let mut out = Vec::new();
        loop {
            match read(&mut r).unwrap() {
                Msg::Out(1, b) => out.extend(b),
                Msg::Redraw(1, _) | Msg::Limits(_) => {}
                Msg::Ended(1) => break,
                m => panic!("{m:?}"),
            }
        }
        assert!(String::from_utf8_lossy(&out).contains("got yes"), "{}", String::from_utf8_lossy(&out));
    }
}
