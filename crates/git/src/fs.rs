//! Directory listings for the file tree, and a watcher for expanded directories no repo watcher covers.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::Instant;

use notify::{Config, Event, EventKindMask, RecursiveMode, Watcher as _};

use crate::watch::{MAX_WAIT, QUIET, changes_listing};

/// The gitignore rules used everywhere (watching and listing): nested .gitignore files, `.git/info/exclude` and
/// the global excludes file; hidden files are not special; `.git` itself is skipped.
pub(crate) fn walker(dir: &Path) -> ignore::WalkBuilder {
    let mut b = ignore::WalkBuilder::new(dir);
    b.hidden(false)
        .ignore(false)
        .git_ignore(true)
        .git_exclude(true)
        .git_global(true)
        .filter_entry(|e| e.file_name() != ".git");
    b
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub name: String,
    pub path: PathBuf,
    /// Directories and symlinks to directories.
    pub is_dir: bool,
    /// Matched by a gitignore rule (only inside a git repo).
    pub ignored: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Listing {
    /// Directories first, then files; case-insensitive by name. No `.git`.
    pub entries: Vec<Entry>,
}

/// One directory's entries. Blocking (readdir + gitignore matching, no `git` calls): run off the UI thread.
pub fn list_dir(dir: &Path) -> std::io::Result<Listing> {
    let kept: HashSet<PathBuf> =
        walker(dir).max_depth(Some(1)).build().flatten().filter(|e| e.depth() == 1).map(|e| e.into_path()).collect();
    let mut entries = Vec::new();
    for e in std::fs::read_dir(dir)?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name == ".git" {
            continue;
        }
        let path = e.path();
        let is_dir = e.file_type().is_ok_and(|t| t.is_dir() || (t.is_symlink() && path.is_dir()));
        let ignored = !kept.contains(&path);
        entries.push(Entry { name, path, is_dir, ignored });
    }
    entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| natural_cmp(&a.name, &b.name)));
    Ok(Listing { entries })
}

/// `list_dir` of many directories, on a few threads: inside WSL each takes ~30 ms, nearly all of it waiting for 9P.
pub fn list_dirs(dirs: &[PathBuf]) -> Vec<(PathBuf, std::io::Result<Listing>)> {
    const THREADS: usize = 8;
    std::thread::scope(|s| {
        let list = |part: &[PathBuf]| part.iter().map(|d| (d.clone(), list_dir(d))).collect::<Vec<_>>();
        let parts: Vec<_> =
            dirs.chunks(dirs.len().div_ceil(THREADS).max(1)).map(|part| s.spawn(move || list(part))).collect();
        parts.into_iter().flat_map(|p| p.join().unwrap()).collect()
    })
}

/// Case-insensitive with numbers compared by value: `file_2` < `file_10`. Ties (only case or leading zeros differ)
/// fall back to plain byte order so the result is stable.
pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (mut x, mut y) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(c), Some(d)) if c.is_ascii_digit() && d.is_ascii_digit() => {
                let take = |it: &mut std::iter::Peekable<std::str::Chars>| {
                    let mut n = String::new();
                    while let Some(c) = it.next_if(char::is_ascii_digit) {
                        n.push(c);
                    }
                    n
                };
                let (m, n) = (take(&mut x), take(&mut y));
                let (m, n) = (m.trim_start_matches('0'), n.trim_start_matches('0'));
                let ord = m.len().cmp(&n.len()).then_with(|| m.cmp(n)); // by value, any length
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some(c), Some(d)) => {
                let ord = c.to_lowercase().cmp(d.to_lowercase());
                if ord != Ordering::Equal {
                    return ord;
                }
                x.next();
                y.next();
            }
        }
    }
}

enum Msg {
    Watch(PathBuf, RecursiveMode),
    Rewatch(PathBuf),
    /// Events were lost (a full queue): anything may have changed.
    Lost,
    Unwatch(PathBuf),
    Changed(Vec<PathBuf>),
    Stop,
}

/// Watches individual directories (refcounted) for entries appearing, disappearing or being renamed: the expanded
/// directories of file trees outside repos, and ignored ones (a repo's `Watcher` covers the rest). One notify
/// instance and thread for the whole app; watch/unwatch never block the caller.
pub struct DirWatcher {
    tx: Sender<Msg>,
    watched: Arc<AtomicUsize>,
}

impl DirWatcher {
    /// `on_change(dirs)`: directories whose listing changed, debounced like the repo watcher.
    pub fn start(on_change: impl Fn(Vec<PathBuf>) + Send + 'static) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let watched = Arc::new(AtomicUsize::new(0));
        let (tx2, watched2) = (tx.clone(), watched.clone());
        std::thread::Builder::new().name("dir-watch".into()).spawn(move || {
            let handler = move |res: notify::Result<Event>| {
                let Ok(ev) = res else { return };
                if ev.need_rescan() {
                    let _ = tx2.send(Msg::Lost);
                    return;
                }
                if changes_listing(&ev.kind) {
                    let dirs = ev.paths.iter().filter_map(|p| p.parent().map(Path::to_path_buf)).collect();
                    let _ = tx2.send(Msg::Changed(dirs));
                }
            };
            let config = Config::default().with_event_kinds(EventKindMask::CORE);
            let Ok(mut w) = notify::RecommendedWatcher::new(handler, config) else { return };
            let mut counts: HashMap<PathBuf, (usize, RecursiveMode)> = HashMap::new();
            let mut dirty: HashSet<PathBuf> = HashSet::new();
            let mut burst: Option<Instant> = None;
            loop {
                let msg = match burst {
                    None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
                    Some(_) => rx.recv_timeout(QUIET),
                };
                let timed_out = matches!(msg, Err(RecvTimeoutError::Timeout));
                match msg {
                    Ok(Msg::Watch(d, mode)) => {
                        let (n, _) = counts.entry(d.clone()).or_insert((0, mode));
                        *n += 1;
                        if *n == 1 {
                            let _ = w.watch(&d, mode);
                        }
                    }
                    Ok(Msg::Rewatch(d)) => {
                        if let Some((_, mode)) = counts.get(&d) {
                            // Dropped first: after a rename the old watch still follows the moved directory.
                            // macOS watches paths, not directories: nothing to renew.
                            let watching = cfg!(target_os = "macos") || {
                                let _ = w.unwatch(&d);
                                w.watch(&d, *mode).is_ok()
                            };
                            if watching {
                                dirty.insert(d); // what appeared in it before the watch did
                                burst.get_or_insert_with(Instant::now);
                            }
                        }
                    }
                    Ok(Msg::Lost) => {
                        dirty.extend(counts.keys().cloned());
                        burst.get_or_insert_with(Instant::now);
                    }
                    Ok(Msg::Unwatch(d)) => {
                        if let Some((n, _)) = counts.get_mut(&d) {
                            *n -= 1;
                            if *n == 0 {
                                counts.remove(&d);
                                let _ = w.unwatch(&d);
                            }
                        }
                    }
                    Ok(Msg::Changed(dirs)) => {
                        for d in dirs {
                            let all = |a: &&Path| matches!(counts.get(*a), Some((_, RecursiveMode::Recursive)));
                            if let Some(top) = d.ancestors().find(all) {
                                // Reported too: Windows drops events of a big burst without a word.
                                dirty.insert(top.to_path_buf());
                                dirty.insert(d);
                            } else if counts.contains_key(&d) {
                                dirty.insert(d);
                            }
                        }
                        burst.get_or_insert_with(Instant::now);
                    }
                    Ok(Msg::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                    Err(RecvTimeoutError::Timeout) => {}
                }
                watched2.store(counts.len(), Ordering::Relaxed);
                let due = burst.is_some_and(|t| t.elapsed() >= MAX_WAIT) || timed_out;
                if due {
                    burst = None;
                    if !dirty.is_empty() {
                        on_change(dirty.drain().collect());
                    }
                }
            }
        })?;
        Ok(Self { tx, watched })
    }

    pub fn watch(&self, dir: &Path) {
        let _ = self.tx.send(Msg::Watch(dir.to_path_buf(), RecursiveMode::NonRecursive));
    }

    /// Watches `dir` and everything below it; a change below reports `dir` too. For Windows: a watch holds its directory open, and nothing above an
    /// open directory can be renamed (`npm install` renames packages).
    pub fn watch_all(&self, dir: &Path) {
        let _ = self.tx.send(Msg::Watch(dir.to_path_buf(), RecursiveMode::Recursive));
    }

    /// Watches `dir` again if it's watched (a directory deleted and created again lost its watch) and reports it.
    pub fn rewatch(&self, dir: &Path) {
        let _ = self.tx.send(Msg::Rewatch(dir.to_path_buf()));
    }

    pub fn unwatch(&self, dir: &Path) {
        let _ = self.tx.send(Msg::Unwatch(dir.to_path_buf()));
    }

    /// Directories currently watched (tests/perf; updated by the watcher thread).
    pub fn watched(&self) -> usize {
        self.watched.load(Ordering::Relaxed)
    }
}

impl Drop for DirWatcher {
    fn drop(&mut self) {
        let _ = self.tx.send(Msg::Stop);
    }
}

/// Watches one file's content: by its directory, since a write by rename (most editors, agents' tools) replaces
/// the file's inode. One notify instance per open editor; dropping it stops the thread.
pub struct FileWatcher {
    _watcher: notify::RecommendedWatcher,
}

/// Quiet time after the last event before `on_change` runs (a write is often several events).
const FILE_QUIET: std::time::Duration = std::time::Duration::from_millis(100);

impl FileWatcher {
    /// `on_change()`: something touched `path` (written, replaced, removed, created), debounced. Compare the content
    /// to tell a real change from a touch or our own save.
    pub fn start(path: &Path, on_change: impl Fn() + Send + 'static) -> std::io::Result<Self> {
        let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new(".")).to_path_buf();
        let (tx, rx) = mpsc::channel::<()>();
        let target = path.to_path_buf();
        let handler = move |res: notify::Result<Event>| {
            if res.is_ok_and(|ev| ev.paths.iter().any(|p| p == &target)) {
                let _ = tx.send(());
            }
        };
        let config = Config::default().with_event_kinds(EventKindMask::CORE);
        let mut w = notify::RecommendedWatcher::new(handler, config).map_err(std::io::Error::other)?;
        w.watch(&dir, RecursiveMode::NonRecursive).map_err(std::io::Error::other)?;
        std::thread::Builder::new().name("file-watch".into()).spawn(move || {
            while rx.recv().is_ok() {
                loop {
                    match rx.recv_timeout(FILE_QUIET) {
                        Ok(()) => {}
                        Err(RecvTimeoutError::Timeout) => break,
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
                on_change();
            }
        })?;
        Ok(Self { _watcher: w })
    }
}

#[cfg(test)]
mod tests {
    use super::natural_cmp;

    #[test]
    fn natural_order() {
        let mut v = vec![
            "file_10.txt",
            "File_2.txt",
            "file_1.txt",
            "file_100.txt",
            "a",
            "B",
            "v1.10",
            "v1.9",
            "x007",
            "x7",
            "99999999999999999999999",
        ];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(
            v,
            vec![
                "99999999999999999999999",
                "a",
                "B",
                "file_1.txt",
                "File_2.txt",
                "file_10.txt",
                "file_100.txt",
                "v1.9",
                "v1.10",
                "x007",
                "x7"
            ]
        );
    }
}
