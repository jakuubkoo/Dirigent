//! Remote mode (#121): this app shows and drives the sessions of a Dirigent running on another machine. The client
//! runs `ssh <host> <ATTACH>`, which starts `dirigent-hook attach` there (`hook::attach::bridge`), joined to that
//! app's attach endpoint; SSH does the auth and the encryption, no port is opened.
//!
//! Frames both ways: `u32 LE len | u8 kind | payload`, `len` counting from the kind. Both sides open with `Hello`
//! (the version and the kinds that side reads: `Caps`). The host sends its session list whenever it changes. The
//! client attaches to one session at a time: the host answers with a snapshot of its terminal (`session::snapshot`),
//! then its output bytes and size changes as they happen; the client's own terminal parses the same bytes and stays
//! identical. Typing goes the other way.
//!
//! The two Dirigents may be of different ages. To change the frames without breaking the other side:
//! - Something new is a new kind, added to `READS`. It is never sent to a side that doesn't read it; the client tells
//!   the user which machine to update (`Event::HostLacks`).
//! - A known kind only gains JSON fields, with `#[serde(default)]` (unknown fields are ignored).
//!   Tuples and binary payloads stay as they are, and so do enums inside JSON: a `V5` side can't read a new variant.
//! - Anything else bumps `VERSION`, and both machines have to be updated together.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use session::{Feed, Viewer};

use crate::db_remote;

/// Bumped only for a change that can't be bridged (see above): each side refuses another.
pub const VERSION: u32 = 5;
/// The kinds read by the Dirigents whose `Hello` doesn't list them (the first ones with version 5). Never changes.
const V5: &[u8] = &[
    1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 30, 31, 32, 33, 34,
    35, 36, 37,
];
/// The kinds `read` knows here. A new one makes this its own list.
const READS: &[u8] = &[
    1,
    2,
    3,
    4,
    5,
    6,
    7,
    8,
    9,
    10,
    11,
    12,
    13,
    14,
    15,
    16,
    17,
    18,
    19,
    20,
    21,
    22,
    23,
    24,
    25,
    26,
    30,
    31,
    32,
    33,
    34,
    35,
    36,
    37,
    SAVE,
    SAVED,
    COMMIT_FILES,
    DISCARD,
    RENAME,
    IMAGE,
    NOTE,
    DB,
    DB_ANSWER,
    NEW_IN,
];
const SAVE: u8 = 38;
const SAVED: u8 = 27;
const COMMIT_FILES: u8 = 39;
const DISCARD: u8 = 40;
const RENAME: u8 = 41;
const IMAGE: u8 = 42;
const NOTE: u8 = 28;
const DB: u8 = 43;
const DB_ANSWER: u8 = 29;
const NEW_IN: u8 = 44;
const MAX_FRAME: usize = 64 << 20;

/// In what a host says that doesn't take clients (Settings → Remote).
const NOT_ACCEPTING: &str = "doesn't let other machines in";

/// Whether a connection that ended for this reason isn't worth trying again by itself.
pub fn is_final(why: &str) -> bool {
    why.contains("update both") || why.contains(NOT_ACCEPTING) || why.starts_with("can't run ssh")
}

/// Run on the host by the client's ssh: the first helper found (Windows' through WSL, then a Linux install). When an
/// app inside WSL has its endpoint there, the first one whose app runs: each is asked first, with an empty stdin,
/// as a Windows program started from WSL could swallow the client's hello.
/// `sh -c`: the login shell may be zsh, where an unmatched glob is an error.
/// Pairing writes it into the host's `authorized_keys`: machines paired before a change here keep the old one.
pub const ATTACH: &str = "sh -c 'for f in /mnt/*/Users/*/AppData/Local/Programs/Dirigent/dirigent-hook.exe \
    \"$(command -v dirigent)\" \"$HOME/.local/bin/dirigent\" /usr/bin/dirigent; do \
    [ -x \"$f\" ] && [ -f \"$f\" ] || continue; \
    [ -S \"${XDG_RUNTIME_DIR:-${TMPDIR:-/tmp}}/dirigent.sock.attach\" ] && \
    ! \"$f\" attach </dev/null >/dev/null 2>&1 && off=1 && continue; \
    exec \"$f\" attach; done; \
    [ \"$off\" ] && echo \"dirigent: no Dirigent is running on this machine\" >&2 && exit 1; \
    echo \"dirigent: not installed on this machine\" >&2; exit 127'";

/// What a side can do, in its `Hello` after the version (a `V5` side ignores it).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Caps {
    /// The frame kinds it reads.
    reads: Vec<u8>,
}

impl Default for Caps {
    fn default() -> Self {
        Self { reads: V5.to_vec() }
    }
}

impl Caps {
    fn here() -> Self {
        Self { reads: READS.to_vec() }
    }
}

/// A value this version can't read (a newer side's enum variant) is the default one, not an error.
pub fn or_default<'de, D: serde::Deserializer<'de>, T: serde::de::DeserializeOwned + Default>(
    d: D,
) -> Result<T, D::Error> {
    Ok(serde_json::from_value(serde_json::Value::deserialize(d)?).unwrap_or_default())
}

/// A session on the host as the client lists it: what its row in the host's Sessions panel shows, in that order.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Info {
    pub id: u64,
    pub title: String,
    pub cwd: String,
    /// What its Files panel shows there, the repo's root or `cwd`: the Database panel's project. Empty: not known (yet).
    pub dir: String,
    /// Its project group's name ("Other" outside projects), directory (new sessions there; None: "Other") and
    /// color (0xRRGGBB).
    pub group: String,
    pub root: Option<String>,
    pub color: Option<u32>,
    /// The host user's own group it is in (`OwnGroup::id`): new sessions from its row or header go there, too.
    pub own_group: Option<u64>,
    /// The second line: the branch (`branch`), else the short path.
    pub second: String,
    pub branch: bool,
    #[serde(deserialize_with = "or_default")]
    pub state: AgentState,
    /// Finished while nobody looked.
    pub unseen: bool,
    /// "5m": since the agent's last activity.
    pub ago: Option<String>,
    /// "<1m": how long it's been in `state` (the session header's "Working · <1m").
    pub since: Option<String>,
    /// Changed files (when its agent ran), lines added, removed.
    pub changes: Option<(Option<u64>, u64, u64)>,
    /// The bar above its terminal ("Resume Claude session?").
    #[serde(deserialize_with = "or_default")]
    pub banner: Option<crate::terminal_view::Banner>,
}

/// The attached session's repo as the host's Changes panel has it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Changes {
    pub tab: u64,
    /// The repo there ("" from an older host).
    pub root: String,
    pub branch: String,
    pub files: Vec<ChangedFile>,
    /// Changed files beyond those listed.
    pub more: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChangedFile {
    pub path: String,
    /// git's status letter: M, A, D, R, C, T, U, ? (untracked).
    pub kind: char,
    pub lines: Option<(u32, u32)>,
}

/// One file's diff against HEAD on the host: each line's kind (`h` header, `m` meta, `@` hunk, `+`, `-`, ` `) and
/// text.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FileDiff {
    pub tab: u64,
    pub path: String,
    pub lines: Vec<(char, String)>,
    pub truncated: bool,
}

/// The changed files committed: the picked ones, whole and nothing else, or all (`GitDone` answers).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CommitFiles {
    pub tab: u64,
    /// `Changes::root` they were picked in: the session may be in another repo by now.
    pub root: String,
    pub message: String,
    /// None: every change, as `Commit`, which older hosts get.
    pub paths: Option<Vec<String>>,
}

/// Changed files put back to the last commit; those it doesn't have go to the host's trash (`GitDone` answers).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Discard {
    pub tab: u64,
    /// As `CommitFiles::root`.
    pub root: String,
    pub paths: Vec<String>,
}

/// What a git action there did: `Commit` / `Push` answered with what git said.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GitDone {
    pub tab: u64,
    pub ok: bool,
    pub text: String,
}

/// A branch of a session's repo there (`git::write::Branch` without upstream details).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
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
#[serde(default)]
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
#[serde(default)]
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
#[serde(default)]
pub struct DirList {
    pub tab: u64,
    pub rel: String,
    /// Name, is a directory, ignored by git.
    pub entries: Vec<(String, bool, bool)>,
    pub error: Option<String>,
}

/// A file's text on the host, or why there is none to show.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FileText {
    pub tab: u64,
    pub rel: String,
    pub text: Option<String>,
    pub error: Option<String>,
    /// The version of the bytes `text` is, for `Save::base`. None: can't be edited (or the host can't save).
    pub version: Option<u64>,
    /// The directory `rel` is under there, for `Save::root`.
    pub root: String,
}

/// An edited file to write there.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Save {
    /// Pairs it with its `Saved`: one for a save given up meanwhile (the file closed and opened again) isn't taken.
    pub id: u64,
    pub tab: u64,
    pub rel: String,
    /// `FileText::root`: a session that is somewhere else by now (the host restarted) must not get the file.
    pub root: String,
    pub text: String,
    /// The version it was edited from: another one there now is a conflict, unless `force`.
    pub base: u64,
    pub force: bool,
}

/// What became of a `Save`: the new version, a conflict (then with the text there now), or an error.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Saved {
    pub id: u64,
    pub tab: u64,
    pub rel: String,
    pub version: Option<u64>,
    pub theirs: Option<String>,
    pub error: Option<String>,
}

/// What the New session dialog needs to know about a project there (`Msg::Project`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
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
#[serde(default)]
pub struct NewReq {
    pub dir: String,
    pub name: Option<String>,
    pub claude: bool,
    pub prompt: Option<String>,
    /// In a new worktree (where that project puts them): the branch to create and its base.
    pub worktree: Option<(String, String)>,
    /// `Info::own_group`.
    pub group: Option<u64>,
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
    let dir = root.to_string_lossy().into_owned();
    let err = |rel: String, e: String| FileText { tab, rel, root: dir.clone(), error: Some(e), ..Default::default() };
    let Some(path) = under(root, &rel) else { return err(rel, "not under the session's directory".into()) };
    match std::fs::metadata(&path) {
        Ok(m) if m.len() > MAX_FILE => return err(rel, format!("too big to show here ({} KB)", m.len() / 1024)),
        Err(e) => return err(rel, e.to_string()),
        Ok(_) => {}
    }
    match std::fs::read(&path) {
        Ok(b) if b.contains(&0) => err(rel, "binary file".into()),
        Ok(b) => FileText {
            tab,
            rel,
            version: crate::editor::load(&b).is_ok().then(|| crate::editor::hash(&b)),
            root: dir,
            text: Some(String::from_utf8_lossy(&b).into_owned()),
            error: None,
        },
        Err(e) => err(rel, e.to_string()),
    }
}

/// The picked files as git has them now; one without changes by now stops it all, and so does a session that moved
/// to another repo than `root`. `done`: "committed".
fn picked(repo: &git::Repo, root: &str, paths: &[String], done: &str) -> Result<Vec<git::FileChange>, String> {
    same_repo(repo, root, done)?;
    let status = git::status(repo).map_err(|e| e.to_string())?;
    let find = |p: &String| {
        let f = status.files.iter().find(|f| f.path == *p).cloned();
        f.ok_or_else(|| format!("{p} has no changes any more. Nothing was {done}."))
    };
    let files = paths.iter().map(find).collect::<Result<Vec<_>, _>>()?;
    if files.is_empty() { Err(format!("No files were picked. Nothing was {done}.")) } else { Ok(files) }
}

fn same_repo(repo: &git::Repo, root: &str, done: &str) -> Result<(), String> {
    match repo.root.to_string_lossy() == root {
        true => Ok(()),
        false => Err(format!("The session is in another repository by now. Nothing was {done}.")),
    }
}

/// Exactly the picked files, or every change.
fn commit_files(repo: &git::Repo, q: &CommitFiles) -> Result<(), String> {
    let Some(paths) = &q.paths else {
        same_repo(repo, &q.root, "committed")?;
        return commit_all(repo, &q.message);
    };
    let files = picked(repo, &q.root, paths, "committed")?;
    git::write::commit_only(repo, &q.message, &files, false).map_err(|e| e.to_string())
}

fn discard(repo: &git::Repo, q: &Discard) -> Result<(), String> {
    for f in picked(repo, &q.root, &q.paths, "discarded")? {
        git::write::discard(repo, &f).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// The largest pasted image, and the kinds Claude Code reads from a path.
pub const MAX_IMAGE: usize = 20 << 20;
const IMAGE_KINDS: [(image::ImageFormat, &str); 4] = [
    (image::ImageFormat::Png, "png"),
    (image::ImageFormat::Jpeg, "jpg"),
    (image::ImageFormat::WebP, "webp"),
    (image::ImageFormat::Gif, "gif"),
];

/// The image as the host takes it: other kinds (Windows' bitmaps, macOS' TIFF) become a PNG. Slow for a big one.
pub fn sendable_image(bytes: Vec<u8>) -> Result<Vec<u8>, String> {
    let kind = image::guess_format(&bytes).map_err(|_| "this kind of image can't be sent".to_string())?;
    let bytes = if IMAGE_KINDS.iter().any(|(k, _)| *k == kind) {
        bytes
    } else {
        let mut png = std::io::Cursor::new(Vec::new());
        image::load_from_memory_with_format(&bytes, kind)
            .and_then(|i| i.write_to(&mut png, image::ImageFormat::Png))
            .map_err(|e| format!("can't convert the image: {e}"))?;
        png.into_inner()
    };
    if bytes.len() > MAX_IMAGE {
        return Err(format!("the image is too big ({} MB)", bytes.len() >> 20));
    }
    Ok(bytes)
}

/// Pasted images kept: Claude has long read the older ones.
const KEPT_IMAGES: usize = 20;

/// Writes a pasted image into `dir` (this run's own: gone when Dirigent quits), readable by this user only.
/// The bytes decide what it is, never the client.
fn save_image(dir: &Path, tab: u64, bytes: &[u8]) -> Result<PathBuf, String> {
    let kind = image::guess_format(bytes).ok().and_then(|k| IMAGE_KINDS.iter().find(|(i, _)| *i == k));
    let Some((_, ext)) = kind.filter(|_| bytes.len() <= MAX_IMAGE) else {
        return Err("the host doesn't take this image".into());
    };
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let path = dir.join(format!("image-{tab}-{nanos}.{ext}"));
    // A headless host runs for months, and the directory is often a small RAM disk.
    if let Ok(entries) = std::fs::read_dir(dir) {
        let images = entries.flatten().filter(|e| e.file_name().to_string_lossy().starts_with("image-"));
        let mut old: Vec<_> = images.filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path()))).collect();
        old.sort();
        for (_, path) in old.iter().rev().skip(KEPT_IMAGES - 1) {
            let _ = std::fs::remove_file(path);
        }
    }
    crate::agent::write_private(&path, bytes).map_err(|e| format!("the host can't save the image: {e}"))?;
    Ok(path)
}

fn commit_all(repo: &git::Repo, message: &str) -> Result<(), String> {
    git::write::stage_all(repo).and_then(|_| git::write::commit(repo, message, false)).map_err(|e| e.to_string())
}

fn save_text(root: Option<&Path>, q: Save) -> Saved {
    let mut out = Saved { id: q.id, tab: q.tab, rel: q.rel, ..Default::default() };
    let path = match root {
        Some(r) if r.to_string_lossy() == q.root => under(r, &out.rel).filter(|p| p != r),
        _ => {
            out.error = Some("that session isn't there any more".into());
            return out;
        }
    };
    let Some(path) = path else {
        out.error = Some("not under the session's directory".into());
        return out;
    };
    match crate::editor::write_checked(&path, q.text.as_bytes(), q.base, q.force) {
        Ok(Some(v)) => out.version = Some(v),
        Ok(None) => {
            out.theirs = Some(std::fs::read(&path).map_or(String::new(), |b| String::from_utf8_lossy(&b).into()))
        }
        Err(e) => out.error = Some(e),
    }
    out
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
    Hello(u32, Caps),
    /// A kind this version doesn't know, from a newer side: skipped.
    Unknown(u8),
    // Client → host.
    Attach(u64),
    Input(u64, Vec<u8>),
    Resize(u64, u16, u16),
    /// A new session in this directory on the host ("": where its last one opened); the client gets it attached.
    New(String),
    /// The same, in this own group (`Info::own_group`).
    NewIn(u64, String),
    /// The New session dialog for a project's directory there (`ProjectInfo` answers), and its Create (`Created`
    /// answers: the new session's id, or why there is none).
    Project(String),
    Create(NewReq),
    /// A changed file's diff in a session's repo (`Changes`): answered with `Diff`.
    DiffOf(u64, String),
    /// A directory's entries / a file's text under a session's directory (`DirList`, `FileText`).
    ListDir(u64, String),
    ReadFile(u64, String),
    /// `Saved` answers.
    Save(Save),
    /// Every change in a session's repo committed with this message; its branch pushed (`GitDone` answers).
    Commit(u64, String),
    CommitFiles(CommitFiles),
    Discard(Discard),
    Push(u64),
    /// The session's own name from now on; empty: the automatic one again.
    Rename(u64, String),
    /// An image from this side's clipboard for a session: the host saves it and pastes its path there.
    Image(u64, Vec<u8>),
    /// The repo's branches (`BranchList` answers); switch to one: b'l' local, b'r' a remote one (tracking), b'c' a new
    /// one from the current (`GitDone` answers).
    Branches(u64),
    Switch(u64, u8, String),
    Search(u64, SearchReq),
    /// The bar above a session's terminal answered: resume its Claude session (true) or only put the bar away.
    Banner(u64, bool),
    /// The Database panel's requests about a project there (`DbAnswer` answers).
    Db(Box<db_remote::Ask>),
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
    Saved(Saved),
    /// Something to tell the user (why a pasted image didn't arrive).
    Note(String),
    DbAnswer(Box<db_remote::Answer>),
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

const KIND: usize = 4;

fn bad(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("remote: bad {what}"))
}

/// A whole frame; its kind is the byte at `KIND`.
pub fn encode(m: &Msg) -> io::Result<Vec<u8>> {
    let mut b = vec![0u8; 4];
    let tab = |b: &mut Vec<u8>, kind: u8, t: u64| {
        b.push(kind);
        b.extend(t.to_le_bytes());
    };
    match m {
        Msg::Hello(v, caps) => {
            b.push(1);
            b.extend(v.to_le_bytes());
            b.extend(serde_json::to_vec(caps).map_err(io::Error::other)?);
        }
        Msg::Unknown(kind) => b.push(*kind),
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
        Msg::NewIn(group, dir) => {
            tab(&mut b, NEW_IN, *group);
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
        Msg::CommitFiles(q) => {
            b.push(COMMIT_FILES);
            b.extend(serde_json::to_vec(q).map_err(io::Error::other)?);
        }
        Msg::Discard(q) => {
            b.push(DISCARD);
            b.extend(serde_json::to_vec(q).map_err(io::Error::other)?);
        }
        Msg::Rename(t, name) => {
            tab(&mut b, RENAME, *t);
            b.extend(name.as_bytes());
        }
        Msg::Image(t, bytes) => {
            tab(&mut b, IMAGE, *t);
            b.extend(bytes);
        }
        Msg::Note(s) => {
            b.push(NOTE);
            b.extend(s.as_bytes());
        }
        Msg::Db(q) => {
            b.push(DB);
            b.extend(serde_json::to_vec(q).map_err(io::Error::other)?);
        }
        Msg::DbAnswer(a) => {
            b.push(DB_ANSWER);
            b.extend(serde_json::to_vec(a).map_err(io::Error::other)?);
            // The other side would end the connection.
            if b.len() > MAX_FRAME {
                let error = Some("The result is too big to send: pick fewer columns".to_string().into());
                b.truncate(KIND + 1);
                let a = db_remote::Answer { error, reply: Default::default(), ..**a };
                b.extend(serde_json::to_vec(&a).map_err(io::Error::other)?);
            }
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
        Msg::Save(q) => {
            b.push(SAVE);
            b.extend(serde_json::to_vec(q).map_err(io::Error::other)?);
        }
        Msg::Saved(s) => {
            b.push(SAVED);
            b.extend(serde_json::to_vec(s).map_err(io::Error::other)?);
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
    Ok(b)
}

pub fn write(w: &mut dyn Write, m: &Msg) -> io::Result<()> {
    w.write_all(&encode(m)?)?;
    w.flush()
}

/// `m`'s frame for a side with `caps`; None when it doesn't read this kind.
fn frame_for(caps: &Caps, m: &Msg) -> io::Result<Option<Vec<u8>>> {
    Ok(Some(encode(m)?).filter(|b| caps.reads.contains(&b[KIND])))
}

/// `write` to a side with `caps`; false when it doesn't read this kind (nothing is sent).
fn write_to(w: &mut dyn Write, caps: &Caps, m: &Msg) -> io::Result<bool> {
    let Some(b) = frame_for(caps, m)? else { return Ok(false) };
    w.write_all(&b)?;
    w.flush()?;
    Ok(true)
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
        1 => {
            let v = p.get(..4).map(|s| u32::from_le_bytes(s.try_into().unwrap())).ok_or_else(|| bad("hello"))?;
            Msg::Hello(v, serde_json::from_slice(&p[4..]).unwrap_or_default())
        }
        2 => Msg::Attach(u64_at(0)?),
        3 => Msg::Input(u64_at(0)?, rest(8)?),
        4 => Msg::Resize(u64_at(0)?, u16_at(8)?, u16_at(10)?),
        5 => Msg::New(String::from_utf8_lossy(p).into_owned()),
        NEW_IN => Msg::NewIn(u64_at(0)?, String::from_utf8_lossy(&rest(8)?).into_owned()),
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
        SAVE => Msg::Save(serde_json::from_slice(p).map_err(|_| bad("save"))?),
        COMMIT_FILES => Msg::CommitFiles(serde_json::from_slice(p).map_err(|_| bad("commit"))?),
        DISCARD => Msg::Discard(serde_json::from_slice(p).map_err(|_| bad("discard"))?),
        RENAME => Msg::Rename(u64_at(0)?, String::from_utf8_lossy(&rest(8)?).into_owned()),
        IMAGE => Msg::Image(u64_at(0)?, rest(8)?),
        DB => Msg::Db(serde_json::from_slice(p).map_err(|_| bad("database request"))?),
        DB_ANSWER => Msg::DbAnswer(serde_json::from_slice(p).map_err(|_| bad("database answer"))?),
        NOTE => Msg::Note(String::from_utf8_lossy(p).into_owned()),
        SAVED => Msg::Saved(serde_json::from_slice(p).map_err(|_| bad("save result"))?),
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
        kind => Msg::Unknown(kind),
    })
}

/// What a client's connection thread needs from the UI thread (which owns the sessions).
pub enum HostReq {
    List(std::sync::mpsc::Sender<Vec<Info>>),
    Limits(std::sync::mpsc::Sender<Limits>),
    /// A session's repo and its latest status (None: not in a repo, or no such session).
    Changes(u64, std::sync::mpsc::Sender<Option<(git::Repo, Arc<git::Status>)>>),
    Close(u64),
    Rename(u64, String),
    /// This saved image's path into the session, as if pasted by the client.
    PasteFile(u64, PathBuf),
    /// `Msg::Banner`; also (false) when the client types into the session.
    Banner(u64, bool),
    /// A session's directory: its repo's root, else where it runs.
    Root(u64, std::sync::mpsc::Sender<Option<PathBuf>>),
    /// A new session in a directory and own group: its id, None when the directory isn't there.
    New(String, Option<u64>, std::sync::mpsc::Sender<Option<u64>>),
    /// A project's defaults (the default ones when it isn't remembered).
    Defaults(PathBuf, std::sync::mpsc::Sender<crate::projects::Project>),
    /// The dialog's session, in this new worktree if any: its id, None when the directory isn't there.
    Create(NewReq, Option<PathBuf>, std::sync::mpsc::Sender<Option<u64>>),
    Viewer(u64, std::sync::mpsc::Sender<Option<Viewer>>),
    /// The client's columns and rows for a session (0, 0: it detached).
    Resize(u64, u16, u16),
}

impl HostReq {
    /// The session it is about.
    pub fn session(&self) -> Option<u64> {
        use HostReq::*;
        match self {
            Changes(id, _) | Close(id) | Rename(id, _) | PasteFile(id, _) | Banner(id, _) => Some(*id),
            Root(id, _) | Viewer(id, _) | Resize(id, ..) => Some(*id),
            List(_) | Limits(_) | New(..) | Defaults(..) | Create(..) => None,
        }
    }
}

/// Whether other machines may attach (Settings → Remote).
pub struct Gate {
    open: AtomicBool,
    /// Bumped to end every connection there is; each belongs to the round it began in.
    round: AtomicU64,
}

impl Gate {
    pub fn new(open: bool) -> Arc<Self> {
        Arc::new(Self { open: AtomicBool::new(open), round: AtomicU64::new(0) })
    }

    pub fn set(&self, open: bool) {
        self.open.store(open, Ordering::Relaxed);
    }

    /// Ends every connection (one whose ssh key was removed must not go on); the others come back by themselves.
    pub fn end_all(&self) {
        self.round.fetch_add(1, Ordering::Relaxed);
    }
}

/// Serves clients on the attach endpoint; their requests come out of the returned channel for the UI to answer.
/// While `gate` is shut none gets in, and shutting it ends those connected.
pub fn serve(l: hook::attach::Listener, gate: Arc<Gate>) -> io::Result<async_channel::Receiver<HostReq>> {
    let (tx, rx) = async_channel::unbounded();
    hook::attach::serve(l, move |r, w| host_client(r, w, &tx, &gate))?;
    Ok(rx)
}

/// Asks the UI; None once it is gone.
fn ask<T>(ui: &async_channel::Sender<HostReq>, req: impl FnOnce(std::sync::mpsc::Sender<T>) -> HostReq) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    ui.send_blocking(req(tx)).ok()?;
    rx.recv().ok()
}

/// One client, until it disconnects.
fn host_client(
    mut r: hook::attach::Reader,
    mut w: hook::attach::Writer,
    ui: &async_channel::Sender<HostReq>,
    gate: &Arc<Gate>,
) {
    let allowed = {
        let (gate, round) = (gate.clone(), gate.round.load(Ordering::Relaxed));
        move || gate.open.load(Ordering::Relaxed) && gate.round.load(Ordering::Relaxed) == round
    };
    if write(&mut w, &Msg::Hello(VERSION, Caps::here())).is_err() {
        return;
    }
    let caps = match read(&mut r) {
        Ok(Msg::Hello(VERSION, caps)) => caps,
        Ok(Msg::Hello(v, _)) => {
            let e = format!("this Dirigent speaks remote version {VERSION}, yours {v}: update both");
            let _ = write(&mut w, &Msg::Error(e));
            return;
        }
        _ => return,
    };
    let w = Arc::new(Mutex::new(w));
    let refuse = {
        let (w, gate) = (w.clone(), gate.clone());
        move || {
            let e = match gate.open.load(Ordering::Relaxed) {
                true => "The host ended the connection".into(),
                false => format!("that machine {NOT_ACCEPTING}: turn it on there in Settings → Remote"),
            };
            let _ = write(&mut *w.lock().unwrap(), &Msg::Error(e));
        }
    };
    if !allowed() {
        return refuse();
    }
    // False once the client is gone or not let in any more; what it doesn't read is left out.
    let send = {
        let (caps, allowed) = (Arc::new(caps), allowed.clone());
        move |m: &Msg| allowed() && write_to(&mut *w.lock().unwrap(), &caps, m).is_ok()
    };
    // Bumped when the client detaches (attaches elsewhere or leaves): that attachment's forwarder stops.
    let generation = Arc::new(AtomicU64::new(0));
    // The attached session, and whether it put out anything since its last redraw.
    let current: Arc<Mutex<Option<(u64, Viewer)>>> = Arc::default();
    let dirty = Arc::new(AtomicBool::new(false));
    {
        // ponytail: the list is polled every second; push from the UI if that ever shows.
        let (ui, send, generation) = (ui.clone(), send.clone(), generation.clone());
        let (current, dirty, allowed) = (current.clone(), dirty.clone(), allowed.clone());
        let _ = std::thread::Builder::new().name("attach-list".into()).spawn(move || {
            let poll = || {
                let (mut last, mut last_limits) = (None, None);
                let mut last_status: Option<(u64, Arc<git::Status>)> = None;
                while generation.load(Ordering::Relaxed) != u64::MAX {
                    if !allowed() {
                        return;
                    }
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
                        && let Some(Some((repo, status))) = ask(&ui, |tx| HostReq::Changes(tab, tx))
                        && last_status.as_ref().is_none_or(|(t, s)| *t != tab || !Arc::ptr_eq(s, &status))
                    {
                        let files = status
                            .files
                            .iter()
                            .map(|f| ChangedFile { path: f.path.clone(), kind: f.kind, lines: f.lines })
                            .collect();
                        let root = repo.root.to_string_lossy().into_owned();
                        let c = Changes { tab, root, branch: status.branch.clone(), files, more: status.more };
                        if !send(&Msg::Changes(c)) {
                            return;
                        }
                        last_status = Some((tab, status));
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
            };
            poll();
            if !allowed() {
                refuse(); // the client leaves on it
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
    // One thread for all: a small image must not overtake a big one sent before it.
    let (images, to_save) = std::sync::mpsc::channel::<(u64, Vec<u8>)>();
    {
        let (send, ui) = (send.clone(), ui.clone());
        let _ = std::thread::Builder::new().name("attach-files".into()).spawn(move || {
            for (tab, bytes) in to_save {
                match save_image(&crate::agent::runtime_dir(), tab, &bytes) {
                    Ok(path) => drop(ui.send_blocking(HostReq::PasteFile(tab, path))),
                    Err(e) => drop(send(&Msg::Note(format!("Image not pasted: {e}")))),
                }
            }
        });
    }
    let mut dbs = db_remote::Host::new(send.clone());
    loop {
        // A new session is attached right away.
        let m = match read(&mut r) {
            Ok(Msg::New(dir)) => Ok((dir, None)),
            Ok(Msg::NewIn(group, dir)) => Ok((dir, Some(group))),
            m => Err(m),
        };
        let m = match m {
            Ok((dir, group)) => match ask(ui, |tx| HostReq::New(dir.clone(), group, tx)).flatten() {
                Some(id) => Ok(Msg::Attach(id)),
                None => {
                    send(&Msg::Error(format!("no such directory on the host: {dir}")));
                    continue;
                }
            },
            Err(m) => m,
        };
        if !allowed() {
            break;
        }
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
            Ok(Msg::Save(q)) => {
                let Some(root) = ask(ui, |tx| HostReq::Root(q.tab, tx)) else { continue };
                let send = send.clone();
                let _ = std::thread::Builder::new()
                    .name("attach-files".into())
                    .spawn(move || send(&Msg::Saved(save_text(root.as_deref(), q))));
            }
            Ok(m @ (Msg::Commit(..) | Msg::CommitFiles(_) | Msg::Discard(_) | Msg::Push(_))) => {
                let tab = match &m {
                    Msg::Commit(t, _)
                    | Msg::Push(t)
                    | Msg::CommitFiles(CommitFiles { tab: t, .. })
                    | Msg::Discard(Discard { tab: t, .. }) => *t,
                    _ => unreachable!(),
                };
                let Some(Some((repo, _))) = ask(ui, |tx| HostReq::Changes(tab, tx)) else {
                    send(&Msg::GitDone(GitDone { tab, ok: false, text: "not in a repository".into() }));
                    continue;
                };
                let send = send.clone();
                let _ = std::thread::Builder::new().name("attach-git".into()).spawn(move || {
                    let r = match m {
                        Msg::Commit(_, message) => commit_all(&repo, &message).map(|_| "Committed".to_string()),
                        Msg::CommitFiles(q) => commit_files(&repo, &q).map(|_| "Committed".to_string()),
                        Msg::Discard(q) => discard(&repo, &q).map(|_| "Discarded".to_string()),
                        // Publishes a branch without an upstream, like the local panel.
                        _ => crate::git_ops::push(&repo.root, &Default::default())
                            .map(|d| d.note.unwrap_or_default().to_string())
                            .map_err(|e| e.to_string()),
                    };
                    let g = match r {
                        Ok(text) => {
                            GitDone { tab, ok: true, text: if text.trim().is_empty() { "Done".into() } else { text } }
                        }
                        Err(text) => GitDone { tab, ok: false, text },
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
            Ok(Msg::Db(q)) => dbs.ask(*q),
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
            Ok(Msg::Rename(tab, name)) => {
                if ui.send_blocking(HostReq::Rename(tab, name)).is_err() {
                    break;
                }
            }
            Ok(Msg::Image(tab, bytes)) => {
                let _ = images.send((tab, bytes));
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
    Saved(Saved),
    /// Something to tell the user (why a pasted image didn't arrive).
    Note(String),
    GitDone(GitDone),
    BranchList(BranchList),
    Found(Found),
    ProjectInfo(ProjectInfo),
    Created(Result<u64, String>),
    /// The attached session's terminal: its host size and the queue its snapshot and output arrive on.
    Attached(u64, u16, u16, async_channel::Receiver<Feed>),
    Ended(u64),
    /// Asked for something the host's Dirigent is too old for: nothing was sent.
    HostLacks,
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
        let hello = matches!(read(&mut stdout), Ok(Msg::Hello(..)));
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
    /// Frames for the thread that writes them: a big save on a slow line must not hold up the UI thread.
    w: async_channel::Sender<Vec<u8>>,
    /// What the host can do, once its Hello is here.
    host: Arc<OnceLock<Caps>>,
    tx: async_channel::Sender<Event>,
    asks: Arc<db_remote::Asks>,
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
        write(&mut stdin, &Msg::Hello(VERSION, Caps::here())).map_err(|e| format!("ssh: {e}"))?;
        let (tx, rx) = async_channel::unbounded();
        // ssh's own complaints (host key, auth, the remote command) are why it ended.
        let errors = Arc::new(Mutex::new(String::new()));
        let errors2 = errors.clone();
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = std::io::BufReader::new(stderr).take(16 * 1024).read_to_string(&mut text);
            *errors2.lock().unwrap() = text;
        });
        let host = Arc::new(OnceLock::new());
        let (host2, tx2) = (host.clone(), tx.clone());
        let asks = Arc::new(db_remote::Asks::default());
        let asks2 = asks.clone();
        std::thread::Builder::new()
            .name("remote-client".into())
            .spawn(move || {
                let why = client_loop(&mut stdout, &host2, &asks2, &tx);
                asks2.end();
                // stderr is complete once ssh exits; give it a moment.
                std::thread::sleep(Duration::from_millis(200));
                let said = errors.lock().unwrap().trim().to_string();
                let _ = tx.send_blocking(Event::Closed(if said.is_empty() { why } else { said }));
            })
            .map_err(|e| e.to_string())?;
        let (w, frames) = async_channel::unbounded::<Vec<u8>>();
        std::thread::Builder::new()
            .name("remote-write".into())
            .spawn(move || {
                while let Ok(b) = frames.recv_blocking() {
                    if stdin.write_all(&b).and_then(|()| stdin.flush()).is_err() {
                        return; // ssh is gone: the reader says why
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        Ok((Self { child: Mutex::new(child), w, host, tx: tx2, asks }, rx))
    }

    /// To the host, or `Event::HostLacks` when it can't do this. Until its Hello is here it gets what every host reads.
    /// ponytail: a caller's "Running…" / "Loading…" isn't undone then; return whether it went once a kind needs that.
    pub fn send(&self, m: &Msg) {
        let v5 = Caps::default();
        match frame_for(self.host.get().unwrap_or(&v5), m) {
            Ok(Some(b)) => drop(self.w.try_send(b)), // refused once the connection broke
            Ok(None) => drop(self.tx.try_send(Event::HostLacks)),
            Err(_) => {}
        }
    }

    /// Whether the host can save files (an older one only shows them).
    pub fn saves(&self) -> bool {
        self.host.get().is_some_and(|c| c.reads.contains(&SAVE))
    }

    /// Whether the host can commit some of the files (an older one: all of them, whichever repo the session is in).
    pub fn commits_files(&self) -> bool {
        self.host.get().is_some_and(|c| c.reads.contains(&COMMIT_FILES))
    }

    /// Sends images for `tab`'s program, in their order, converted off the UI thread; the receiver says why one can't.
    pub fn paste_images(&self, tab: u64, images: Vec<Vec<u8>>) -> async_channel::Receiver<String> {
        let (tx, rx) = async_channel::unbounded();
        let to = self.w.clone();
        std::thread::spawn(move || {
            for bytes in images {
                let sent = sendable_image(bytes)
                    .and_then(|b| encode(&Msg::Image(tab, b)).map_err(|e| e.to_string()))
                    .and_then(|b| to.try_send(b).map_err(|_| "the connection is busy or gone".to_string()));
                if let Err(e) = sent {
                    let _ = tx.send_blocking(format!("Image not pasted: {e}"));
                }
            }
        });
        rx
    }

    pub fn takes_images(&self) -> bool {
        self.host.get().is_some_and(|c| c.reads.contains(&IMAGE))
    }

    /// The way to the databases there; None: an older host, which can't.
    pub fn db(&self) -> Option<db_remote::Line> {
        let can = self.host.get().is_some_and(|c| c.reads.contains(&DB));
        can.then(|| db_remote::Line { frames: self.w.clone(), asks: self.asks.clone() })
    }

    /// Whether the host can discard changes and rename sessions (an older one can do neither).
    pub fn manages(&self) -> bool {
        self.host.get().is_some_and(|c| c.reads.contains(&DISCARD) && c.reads.contains(&RENAME))
    }

    /// Typing into `tab` (`Session::remote`'s input).
    pub fn input(&self, tab: u64) -> Box<dyn Write + Send> {
        Box::new(Input { w: self.w.clone(), tab })
    }

    /// Asking the host to resize `tab` (`Session::remote`'s resize).
    pub fn resizer(&self, tab: u64) -> Box<dyn Fn(session::Size) + Send + Sync> {
        let w = self.w.clone();
        Box::new(move |s| {
            if let Ok(b) = encode(&Msg::Resize(tab, s.cols, s.rows)) {
                let _ = w.try_send(b);
            }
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
    /// Frames for the thread that writes them: a big save on a slow line must not hold up the UI thread.
    w: async_channel::Sender<Vec<u8>>,
    tab: u64,
}

impl Write for Input {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.w.try_send(encode(&Msg::Input(self.tab, b.to_vec()))?).map_err(|_| io::ErrorKind::BrokenPipe)?;
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Reads the host's frames until the connection ends; returns why it did.
fn client_loop(
    r: &mut dyn Read,
    host: &OnceLock<Caps>,
    asks: &db_remote::Asks,
    tx: &async_channel::Sender<Event>,
) -> String {
    match read(r) {
        Ok(Msg::Hello(VERSION, caps)) => drop(host.set(caps)),
        Ok(Msg::Hello(v, _)) => {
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
            Msg::Saved(s) => Event::Saved(s),
            Msg::Note(s) => Event::Note(s),
            Msg::Diff(d) => Event::Diff(d),
            Msg::Snapshot(tab, cols, rows, bytes) => {
                let (s, r) = async_channel::unbounded();
                let _ = s.send_blocking(Feed::Out(bytes));
                feed = Some((tab, s));
                Event::Attached(tab, cols, rows, r)
            }
            Msg::DbAnswer(a) => {
                asks.answered(*a);
                continue;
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
    fn only_the_picked_files_are_committed() {
        let dir = std::env::temp_dir().join(format!("dirigent-remote-commit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sh = |args: &[&str]| {
            let out = git::cmd("git").current_dir(&dir).args(args).output().unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        sh(&["init", "-q"]);
        for (k, v) in [("user.name", "t"), ("user.email", "t@example.com"), ("commit.gpgsign", "false")] {
            sh(&["config", k, v]);
        }
        for f in ["a.txt", "b.txt", "new.txt"] {
            std::fs::write(dir.join(f), "x\n").unwrap();
        }
        sh(&["add", "b.txt"]); // staged there by someone
        let git::Discovery::Repo(repo) = git::discover(&dir) else { panic!("no repo") };
        let q = CommitFiles {
            tab: 7,
            root: repo.root.to_string_lossy().into_owned(),
            message: "Two".into(),
            paths: Some(vec!["a.txt".into(), "new.txt".into()]),
        };
        // Another repo, a file without changes, none at all: nothing happens.
        for bad in [
            CommitFiles { root: "/elsewhere".into(), ..q.clone() },
            CommitFiles { root: "/elsewhere".into(), paths: None, ..q.clone() },
            CommitFiles { paths: Some(vec!["a.txt".into(), "gone.txt".into()]), ..q.clone() },
            CommitFiles { paths: Some(vec![]), ..q.clone() },
        ] {
            assert!(commit_files(&repo, &bad).is_err_and(|e| e.contains("Nothing was committed")));
        }
        assert_eq!(sh(&["status", "--porcelain"]), "A  b.txt\n?? a.txt\n?? new.txt\n");
        commit_files(&repo, &q).unwrap();
        assert_eq!(sh(&["show", "--name-only", "--format=%s"]), "Two\n\na.txt\nnew.txt\n");
        assert_eq!(sh(&["status", "--porcelain"]), "A  b.txt\n", "still staged, not committed");
        commit_files(&repo, &CommitFiles { paths: None, message: "Rest".into(), ..q }).unwrap();
        assert_eq!(sh(&["show", "--name-only", "--format=%s"]), "Rest\n\nb.txt\n");
        // Discard: the same checks, then only the named file is as committed.
        for f in ["a.txt", "b.txt"] {
            std::fs::write(dir.join(f), "changed\n").unwrap();
        }
        let d = Discard { tab: 7, root: repo.root.to_string_lossy().into_owned(), paths: vec!["a.txt".into()] };
        for bad in [
            Discard { root: "/elsewhere".into(), ..d.clone() },
            Discard { paths: vec!["a.txt".into(), "new.txt".into()], ..d.clone() },
            Discard { paths: vec![], ..d.clone() },
        ] {
            assert!(discard(&repo, &bad).is_err_and(|e| e.contains("Nothing was discarded")));
        }
        assert_eq!(sh(&["status", "--porcelain"]), " M a.txt\n M b.txt\n");
        discard(&repo, &d).unwrap();
        assert_eq!(sh(&["status", "--porcelain"]), " M b.txt\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A Windows machine with Dirigent installed in Windows and inside WSL: the one that runs is reached.
    #[test]
    #[cfg(unix)]
    fn the_helper_whose_app_runs_is_picked() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("dirigent-attach-pick-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let win = dir.join("mnt/c/Users/me/AppData/Local/Programs/Dirigent/dirigent-hook.exe");
        let linux = dir.join("home/.local/bin/dirigent");
        let run = dir.join("run");
        std::fs::create_dir_all(&run).unwrap();
        // Each says who it is and passes stdin on, or fails when its app isn't running (no `<name>-runs`).
        for (f, name) in [(&win, "windows"), (&linux, "linux")] {
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            let runs = dir.join(format!("{name}-runs"));
            let text = format!("#!/bin/sh\n[ -e '{}' ] || exit 1\necho {name}\ncat\n", runs.display());
            std::fs::write(f, text).unwrap();
            std::fs::set_permissions(f, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let attach = || {
            // Not this machine's own installs.
            let cmd = ATTACH.replace("/mnt/", &format!("{}/mnt/", dir.display())).replace(" /usr/bin/dirigent;", ";");
            let mut c = std::process::Command::new("sh")
                .args(["-c", &cmd])
                .env_clear()
                .envs([("PATH", "/usr/bin:/bin".into()), ("HOME", dir.join("home")), ("XDG_RUNTIME_DIR", run.clone())])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let _ = c.stdin.take().unwrap().write_all(b"hello");
            let out = c.wait_with_output().unwrap();
            String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned()
        };
        let on = |name: &str| std::fs::write(dir.join(format!("{name}-runs")), "").unwrap();
        on("windows");
        assert_eq!(attach(), "windows\nhello", "nothing in WSL: Windows' right away");
        let _socket = std::os::unix::net::UnixListener::bind(run.join("dirigent.sock.attach")).unwrap();
        on("linux");
        assert_eq!(attach(), "windows\nhello", "both run: Windows', as before");
        std::fs::remove_file(dir.join("windows-runs")).unwrap();
        assert_eq!(attach(), "linux\nhello", "only WSL's runs, and it gets all of the client's hello");
        std::fs::remove_file(dir.join("linux-runs")).unwrap();
        assert!(attach().contains("no Dirigent is running"), "a crashed one's socket");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pasted_images_are_saved_as_what_they_are() {
        let dir = std::env::temp_dir().join(format!("dirigent-image-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let picture = |kind| {
            let mut b = std::io::Cursor::new(Vec::new());
            image::DynamicImage::new_rgb8(3, 2).write_to(&mut b, kind).unwrap();
            b.into_inner()
        };
        let png = picture(image::ImageFormat::Png);
        assert_eq!(sendable_image(png.clone()).unwrap(), png, "as it is");
        // A Windows clipboard's bitmap, a macOS one's TIFF.
        for kind in [image::ImageFormat::Bmp, image::ImageFormat::Tiff] {
            assert!(save_image(&dir, 1, &picture(kind)).is_err(), "Claude doesn't read {kind:?}");
            let sent = sendable_image(picture(kind)).unwrap();
            assert_eq!(image::guess_format(&sent).unwrap(), image::ImageFormat::Png);
            let path = save_image(&dir, 1, &sent).unwrap();
            assert!(path.starts_with(&dir) && path.extension().is_some_and(|e| e == "png"));
            assert_eq!(std::fs::read(&path).unwrap(), sent);
        }
        assert!(sendable_image(b"plain text".to_vec()).is_err());
        std::fs::write(dir.join("hook.json"), "").unwrap();
        for _ in 0..KEPT_IMAGES + 3 {
            assert!(save_image(&dir, 1, &png).unwrap().is_file());
        }
        assert!(dir.join("hook.json").is_file());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), KEPT_IMAGES + 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_is_saved_only_over_the_version_it_was_edited_from() {
        let dir = std::env::temp_dir().join(format!("dirigent-remote-save-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.txt");
        std::fs::write(&file, "one\r\n").unwrap();
        let f = read_text(7, &dir, "a.txt".into());
        assert_eq!(f.text.as_deref(), Some("one\r\n"));
        let q = Save {
            id: 1,
            tab: 7,
            rel: "a.txt".into(),
            root: f.root,
            text: "two\r\n".into(),
            base: f.version.unwrap(),
            force: false,
        };
        let now = || std::fs::read_to_string(&file).unwrap();
        let saved = save_text(Some(&dir), q.clone());
        assert!(saved.version.is_some() && saved.error.is_none(), "{saved:?}");
        assert_eq!(now(), "two\r\n");
        // The same again (its answer got lost with the connection): saved, not a conflict.
        assert_eq!(save_text(Some(&dir), q.clone()).version, saved.version);
        // Someone else wrote it since: nothing is written until forced.
        std::fs::write(&file, "theirs").unwrap();
        let clash = save_text(Some(&dir), q.clone());
        assert_eq!((clash.version, clash.theirs.as_deref()), (None, Some("theirs")));
        assert_eq!(now(), "theirs");
        assert!(save_text(Some(&dir), Save { force: true, ..q.clone() }).version.is_some());
        assert_eq!(now(), "two\r\n");
        // Another session's directory, a path out of it, no such session: refused even when forced.
        for (root, q) in [
            (Some(dir.as_path()), Save { root: "/elsewhere".into(), force: true, ..q.clone() }),
            (Some(dir.as_path()), Save { rel: "../b.txt".into(), force: true, ..q.clone() }),
            (Some(dir.as_path()), Save { rel: String::new(), force: true, ..q.clone() }),
            (None, Save { force: true, ..q.clone() }),
        ] {
            let s = save_text(root, q);
            assert!(s.error.is_some() && s.version.is_none(), "{s:?}");
        }
        // Not UTF-8: shown, never edited (its bytes would be lost).
        std::fs::write(&file, b"caf\xe9").unwrap();
        let f = read_text(7, &dir, "a.txt".into());
        assert!(f.text.is_some() && f.version.is_none());
        std::fs::remove_dir_all(&dir).unwrap();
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
            Msg::Hello(VERSION, Caps { reads: vec![1, 2, 200] }),
            Msg::Unknown(99),
            Msg::Attach(7),
            Msg::Input(7, b"ls\r".to_vec()),
            Msg::Resize(7, 120, 40),
            Msg::New("/srv/api".into()),
            Msg::NewIn(3, "/srv/api".into()),
            Msg::Project("/srv/api".into()),
            Msg::Create(NewReq {
                dir: "/srv/api".into(),
                name: Some("Esc key".into()),
                claude: true,
                prompt: Some("Fix Esc\nplease".into()),
                worktree: Some(("fix/esc".into(), "main".into())),
                group: Some(3),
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
            Msg::File(FileText {
                tab: 7,
                rel: "src/a.rs".into(),
                text: Some("fn main() {}".into()),
                version: Some(u64::MAX),
                root: "/w".into(),
                error: None,
            }),
            Msg::Save(Save { tab: 7, rel: "src/a.rs".into(), text: "x".into(), base: u64::MAX, ..Default::default() }),
            Msg::Saved(Saved { tab: 7, rel: "src/a.rs".into(), theirs: Some("y".into()), ..Default::default() }),
            Msg::CommitFiles(CommitFiles {
                tab: 7,
                root: "/w".into(),
                message: "Fix\n\nBody".into(),
                paths: Some(vec!["a.rs".into()]),
            }),
            Msg::Discard(Discard { tab: 7, root: "/w".into(), paths: vec!["a.rs".into()] }),
            Msg::Rename(7, "Api · živě".into()),
            Msg::Image(7, vec![0x89, b'P', 0, 255]),
            Msg::Db(Box::new(db_remote::Ask {
                id: 1,
                conn: 2,
                op: db_remote::Op::Query("shop".into(), "SELECT 1".into()),
            })),
            Msg::DbAnswer(Box::new(db_remote::Answer { id: 1, waits: true, ..Default::default() })),
            Msg::Note("nope".into()),
            Msg::Changes(Changes {
                tab: 7,
                root: "/w".into(),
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
    }

    #[test]
    fn hello_lists_every_kind_read_here() {
        for kind in 0..=255u8 {
            let known = !matches!(read(&mut &[1u8, 0, 0, 0, kind][..]), Ok(Msg::Unknown(_)));
            assert_eq!(known, READS.contains(&kind), "{kind}");
        }
        assert!(V5.iter().all(|k| READS.contains(k)), "no kind is ever dropped");
    }

    /// The bytes of the Dirigents that sent only the version.
    const V5_HELLO: [u8; 9] = [5, 0, 0, 0, 1, 5, 0, 0, 0];

    /// What the client makes of a host sending these bytes: its events, why it ended, what the host can do.
    fn client_of(bytes: &[u8]) -> (Vec<Event>, String, Option<Caps>) {
        let (tx, rx) = async_channel::unbounded();
        let host = OnceLock::new();
        let why = client_loop(&mut &bytes[..], &host, &Default::default(), &tx);
        drop(tx);
        (std::iter::from_fn(|| rx.recv_blocking().ok()).collect(), why, host.into_inner())
    }

    #[test]
    fn an_older_host() {
        let mut b = V5_HELLO.to_vec();
        write(&mut b, &Msg::Ended(3)).unwrap();
        let (evs, why, caps) = client_of(&b);
        assert!(matches!(evs[..], [Event::Ended(3)]), "{why}");
        // What it doesn't read stays here, the rest goes out.
        let caps = caps.unwrap();
        assert_eq!(caps.reads, V5);
        let mut out = Vec::new();
        assert!(!write_to(&mut out, &caps, &Msg::Unknown(200)).unwrap());
        assert!(out.is_empty());
        assert!(write_to(&mut out, &caps, &Msg::Attach(3)).unwrap());
        assert_eq!(read(&mut &out[..]).unwrap(), Msg::Attach(3));
        // It takes our Hello for its own version: the version is still its first bytes.
        let hello = encode(&Msg::Hello(VERSION, Caps::here())).unwrap();
        assert_eq!(hello[4..9], V5_HELLO[4..]);
    }

    #[test]
    fn a_newer_host() {
        let hello = [&[1, 5, 0, 0, 0][..], br#"{"reads":[1,2,200],"later":{"x":1}}"#].concat();
        let list = [&[10][..], br#"[{"id":3,"state":"Dreaming","banner":{"New":[1]},"later":true}]"#].concat();
        let mut b = Vec::new();
        for f in [&hello[..], &[200, 1, 2, 3], &list] {
            b.extend((f.len() as u32).to_le_bytes());
            b.extend(f);
        }
        let (evs, why, caps) = client_of(&b);
        assert_eq!(caps.unwrap().reads, [1, 2, 200]);
        let [Event::Sessions(l)] = &evs[..] else { panic!("{why}") };
        assert_eq!(l[..], [Info { id: 3, ..Default::default() }]);
    }

    #[test]
    fn a_host_that_cant_be_bridged() {
        let (evs, why, _) = client_of(&encode(&Msg::Hello(VERSION + 1, Caps::here())).unwrap());
        assert!(evs.is_empty() && why.contains("update both"), "{why}");
    }

    /// The host's side of clients of other ages: a request it doesn't know is skipped, what the client doesn't
    /// read isn't sent.
    #[test]
    fn older_and_newer_clients() {
        use std::net::{TcpListener, TcpStream};
        let gate = Gate::new(true);
        let connect = |hello: &[u8]| {
            let (ui, reqs) = async_channel::unbounded();
            std::thread::spawn(move || {
                while let Ok(req) = reqs.recv_blocking() {
                    match req {
                        HostReq::List(tx) => drop(tx.send(vec![])),
                        HostReq::Limits(tx) => drop(tx.send((None, None))),
                        HostReq::Viewer(_, tx) => drop(tx.send(None)),
                        _ => {}
                    }
                }
            });
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let mut a = TcpStream::connect(l.local_addr().unwrap()).unwrap();
            let b = l.accept().unwrap().0;
            a.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let r = b.try_clone().unwrap();
            let gate = gate.clone();
            std::thread::spawn(move || host_client(Box::new(r), Box::new(b), &ui, &gate));
            a.write_all(hello).unwrap();
            assert_eq!(read(&mut a).unwrap(), Msg::Hello(VERSION, Caps::here()));
            a
        };
        let mut old = connect(&V5_HELLO);
        assert!(matches!(read(&mut old).unwrap(), Msg::Limits(_)));
        assert!(matches!(read(&mut old).unwrap(), Msg::Sessions(_)));

        let caps = Caps { reads: vec![1, 10, 14, 200] }; // no Limits
        let mut new = connect(&encode(&Msg::Hello(VERSION, caps)).unwrap());
        assert!(matches!(read(&mut new).unwrap(), Msg::Sessions(_)));
        write(&mut new, &Msg::Unknown(200)).unwrap();
        write(&mut new, &Msg::Attach(9)).unwrap();
        assert_eq!(read(&mut new).unwrap(), Msg::Ended(9), "still connected");

        let mut other = connect(&encode(&Msg::Hello(VERSION + 1, Caps::here())).unwrap());
        assert!(matches!(read(&mut other).unwrap(), Msg::Error(e) if e.contains("update both") && is_final(&e)));

        // A machine's key was removed: every connection ends, and may be tried again.
        let mut removed = connect(&V5_HELLO);
        assert!(matches!(read(&mut removed).unwrap(), Msg::Limits(_)));
        gate.end_all();
        let said = std::iter::from_fn(|| read(&mut removed).ok()).find(|m| matches!(m, Msg::Error(_)));
        assert!(matches!(said, Some(Msg::Error(e)) if !is_final(&e)));
        let mut new = connect(&V5_HELLO);
        assert!(matches!(read(&mut new).unwrap(), Msg::Limits(_)));
        assert!(matches!(read(&mut new).unwrap(), Msg::Sessions(_)));

        // Settings → Remote turned off: the connected one is told and let go, a new one doesn't get in.
        gate.set(false);
        assert!(matches!(read(&mut new).unwrap(), Msg::Error(e) if is_final(&e)));
        write(&mut new, &Msg::Attach(9)).unwrap();
        assert!(read(&mut new).is_err(), "gone");
        let mut late = connect(&V5_HELLO);
        assert!(matches!(read(&mut late).unwrap(), Msg::Error(e) if is_final(&e)));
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
        let (renamed_tx, renamed) = std::sync::mpsc::channel();
        let (pasted_tx, pasted) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            while let Ok(req) = reqs.recv_blocking() {
                match req {
                    HostReq::List(tx) => drop(tx.send(vec![Info { id: 1, title: "t".into(), ..Default::default() }])),
                    HostReq::Limits(tx) => drop(tx.send((None, Some(hook::Limit { used_pct: 39., resets_at: 1 })))),
                    HostReq::Changes(_, tx) => drop(tx.send(None)),
                    HostReq::Close(_) | HostReq::Banner(..) => {}
                    HostReq::Rename(id, name) => drop(renamed_tx.send((id, name))),
                    HostReq::PasteFile(_, path) => drop(pasted_tx.send(path)),
                    HostReq::Root(_, tx) => drop(tx.send(None)),
                    HostReq::New(dir, group, tx) => {
                        let _ = tx.send((dir == "/there" && group == Some(3)).then_some(1));
                    }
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
        std::thread::spawn(move || host_client(Box::new(hr), Box::new(hw), &ui, &Gate::new(true)));
        let (mut r, mut w) = (a.try_clone().unwrap(), a);
        write(&mut w, &Msg::Hello(VERSION, Caps::here())).unwrap();
        assert_eq!(read(&mut r).unwrap(), Msg::Hello(VERSION, Caps::here()));
        assert!(matches!(read(&mut r).unwrap(), Msg::Limits((None, Some(l))) if l.used_pct == 39.));
        assert!(matches!(read(&mut r).unwrap(), Msg::Sessions(l) if l.len() == 1));
        // The New session dialog: a made session answers its id, a missing directory why not.
        let q = |dir: &str| Msg::Create(NewReq { dir: dir.into(), name: Some("n".into()), ..Default::default() });
        write(&mut w, &q("/there")).unwrap();
        assert_eq!(read(&mut r).unwrap(), Msg::Created(Ok(1)));
        write(&mut w, &q("/gone")).unwrap();
        assert!(matches!(read(&mut r).unwrap(), Msg::Created(Err(e)) if e.contains("/gone")));
        write(&mut w, &Msg::Rename(1, "Api".into())).unwrap();
        assert_eq!(renamed.recv_timeout(Duration::from_secs(5)).unwrap(), (1, "Api".to_string()));
        // Not an image, whatever the client calls it.
        write(&mut w, &Msg::Image(1, b"#!/bin/sh".to_vec())).unwrap();
        assert!(matches!(read(&mut r).unwrap(), Msg::Note(_)));
        // Pasted in the order they came, a big one before the small ones after it.
        std::fs::create_dir_all(crate::agent::runtime_dir()).unwrap();
        let sizes = [6 << 20, 100, 1 << 20, 200, 300];
        for size in sizes {
            let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
            png.resize(size, 0);
            write(&mut w, &Msg::Image(1, png)).unwrap();
        }
        let saved = sizes.map(|_| {
            let path = pasted.recv_timeout(Duration::from_secs(5)).unwrap();
            let len = std::fs::metadata(&path).unwrap().len() as usize;
            std::fs::remove_file(path).unwrap();
            len
        });
        assert_eq!(saved, sizes);
        write(&mut w, &Msg::Attach(9)).unwrap();
        assert_eq!(read(&mut r).unwrap(), Msg::Ended(9), "no such session");
        // A new session is attached right away; its group goes along.
        write(&mut w, &Msg::New("/there".into())).unwrap();
        assert!(matches!(read(&mut r).unwrap(), Msg::Error(_)), "the group is missing");
        write(&mut w, &Msg::NewIn(3, "/there".into())).unwrap();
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
