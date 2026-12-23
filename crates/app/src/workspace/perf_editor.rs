//! Editor harnesses (with `DIRIGENT_PERF=1` and `DIRIGENT_PERF_OPEN=<file>`; scratch copies only, files get written):
//! - `DIRIGENT_PERF_TYPE=<text>` (`\n` = Enter): types one char per 50 ms through the editor's key path into the
//!   opened file, then into `DIRIGENT_PERF_TYPE_ALSO=<file>` if set; logs renders per key, key → paint latency and
//!   renders in 2 s idle. Never saves.
//! - `DIRIGENT_PERF_CHECK=<file>`: type, Ctrl+S, an external write (silent reload + notice), Ctrl+Z (must not revert
//!   it), an external write over unsaved edits (banner), Ctrl+S (conflict), Overwrite. Logs `[check] ✓/✗ …`.
//! - `DIRIGENT_PERF_GUARD=<dir>` (needs 2+ sessions, e.g. `DIRIGENT_RUN=$':\n:'`; the dir holds `plain.txt`,
//!   `crlf.txt` (CRLF), `bin.dat` (binary), `huge.rs` (over the limit)): read-only files, a CRLF edit + save keeping
//!   CRLF, and the unsaved-edits dialog on Ctrl+Tab, closing another session, the window's x and an update (Cancel
//!   keeps the edits, Discard goes on).
//!
//! Remote mode, on its own (with `--connect` to a second instance whose shown session is in a scratch repo):
//! - `DIRIGENT_PERF_HOST_CHECK=<rel>;<file>;<other rel>`: the same for a host's file (`<file>`: where `<rel>` is on
//!   disk), then the unsaved-edits dialog and a dropped connection.

use crate::update::Phase;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui::{AsyncWindowContext, WeakEntity};

use super::{Modal, Overlay, TabRepo, Then, Workspace};
use crate::editor::ReadOnly;
use crate::files_panel::FileView;
use crate::line_edit::LineEdit;

async fn sleep(cx: &mut AsyncWindowContext, ms: u64) {
    cx.background_executor().timer(Duration::from_millis(ms)).await;
}

fn with_file<R>(
    this: &WeakEntity<Workspace>,
    cx: &mut AsyncWindowContext,
    f: impl FnOnce(&mut FileView, &mut gpui::Context<FileView>) -> R,
) -> Option<R> {
    let view = this.update(cx, |w, _| match &w.overlay {
        Some(Overlay::File(v)) => Some(v.clone()),
        None => w.remote.as_ref()?.shown_edit().cloned(),
        _ => None,
    });
    // Not inside the workspace's update: a key isn't either, and saving a host's file updates the workspace.
    Some(view.ok()??.update(cx, f))
}

/// Opens `path` in the editor (dropping the open one's edits) and waits for it.
async fn open(this: &WeakEntity<Workspace>, cx: &mut AsyncWindowContext, path: &Path) -> bool {
    let p = path.to_path_buf();
    let _ = this.update_in(cx, |w, window, cx| {
        if let Some(Overlay::File(f)) = &w.overlay {
            f.update(cx, |f, _| f.forget_edits());
        }
        w.open_file(p, false, window, cx);
    });
    for _ in 0..100 {
        sleep(cx, 50).await;
        if with_file(this, cx, |f, _| f.editable() && f.path == path) == Some(true) {
            sleep(cx, 1000).await; // colors, first frames
            return true;
        }
    }
    eprintln!("[perf] {} didn't open in the editor", path.display());
    false
}

async fn type_and_measure(this: &WeakEntity<Workspace>, cx: &mut AsyncWindowContext, text: &str, label: &str) {
    crate::perf::take_key_latencies();
    let renders = crate::perf::editor_renders();
    let n = text.chars().count();
    for ch in text.chars() {
        with_file(this, cx, |f, cx| f.perf_type(ch, cx));
        sleep(cx, 50).await;
    }
    let typed = crate::perf::editor_renders() - renders;
    let mut ms = crate::perf::take_key_latencies();
    ms.sort_by(f64::total_cmp);
    let at = |q: f64| ms.get(((ms.len() as f64 - 1.) * q).round() as usize).copied().unwrap_or(0.);
    eprintln!(
        "[perf] {label}: {n} keys, {typed} renders ({:.2}/key); key → paint median {:.2} ms, p95 {:.2} ms, max {:.2} ms ({} measured)",
        typed as f64 / n.max(1) as f64,
        at(0.5),
        at(0.95),
        at(1.),
        ms.len()
    );
    let idle = crate::perf::editor_renders();
    sleep(cx, 2000).await;
    eprintln!("[perf] {label}: idle 2 s after typing: {} renders", crate::perf::editor_renders() - idle);
}

pub(super) async fn run(this: WeakEntity<Workspace>, cx: &mut AsyncWindowContext) {
    if let Ok(text) = std::env::var("DIRIGENT_PERF_TYPE") {
        let text = text.replace("\\n", "\n");
        let first = with_file(&this, cx, |f, _| f.path.clone());
        let also = std::env::var("DIRIGENT_PERF_TYPE_ALSO").ok().map(PathBuf::from);
        for path in first.into_iter().chain(also) {
            if open(&this, cx, &path).await {
                let lines = with_file(&this, cx, |f, _| f.loaded_rows()).unwrap_or(0);
                let label = format!("{} ({lines} lines)", path.file_name().unwrap_or_default().to_string_lossy());
                type_and_measure(&this, cx, &text, &label).await;
            }
        }
    }
    if let Some(path) = std::env::var_os("DIRIGENT_PERF_CHECK").map(PathBuf::from) {
        check(&this, cx, &path).await;
    }
    if let Some(dir) = std::env::var_os("DIRIGENT_PERF_GUARD").map(PathBuf::from) {
        guard(&this, cx, &dir).await;
    }
}

fn ok(cond: bool, what: &str) {
    eprintln!("[check] {} {what}", if cond { "✓" } else { "✗" });
}

/// Opens a file that must stay read-only (`open` waits for an editor, so this waits for the content instead).
async fn read_only(this: &WeakEntity<Workspace>, cx: &mut AsyncWindowContext, path: &Path) -> Option<ReadOnly> {
    let p = path.to_path_buf();
    let _ = this.update_in(cx, |w, window, cx| w.open_file(p, false, window, cx));
    sleep(cx, 1500).await;
    with_file(this, cx, |f, _| (!f.editable() && f.path == path).then(|| f.perf_read_only()).flatten()).flatten()
}

/// The unsaved-edits dialog is up, the editor and the session didn't change.
fn asked(w: &Workspace, cx: &gpui::App, active: usize, tabs: usize) -> bool {
    matches!(w.modal, Some(Modal::Confirm { then: Then::Leave(_), .. }))
        && matches!(&w.overlay, Some(Overlay::File(f)) if f.read(cx).dirty())
        && w.active == active
        && w.tabs.len() == tabs
}

async fn guard(this: &WeakEntity<Workspace>, cx: &mut AsyncWindowContext, dir: &Path) {
    // Read-only files.
    ok(read_only(this, cx, &dir.join("bin.dat")).await == Some(ReadOnly::Binary), "binary file opens read-only");
    ok(
        read_only(this, cx, &dir.join("huge.rs")).await == Some(ReadOnly::TooLarge),
        "file over the limit opens read-only",
    );

    // CRLF: edit + Ctrl+S keeps CRLF everywhere.
    let crlf = dir.join("crlf.txt");
    std::fs::write(&crlf, "one\r\ntwo\r\nthree\r\n").unwrap();
    if open(this, cx, &crlf).await {
        with_file(this, cx, |f, cx| {
            f.perf_key("end", true, cx);
            for ch in "four\n".chars() {
                f.perf_type(ch, cx);
            }
            f.perf_key("s", true, cx);
        });
        sleep(cx, 500).await;
        let bytes = std::fs::read(&crlf).unwrap_or_default();
        ok(bytes == b"one\r\ntwo\r\nthree\r\nfour\r\n", "CRLF file: edit + Ctrl+S keeps CRLF line endings");
    }

    // The unsaved-edits dialog on every other way out.
    if !open(this, cx, &dir.join("plain.txt")).await {
        return;
    }
    with_file(this, cx, |f, cx| f.perf_type('z', cx));
    let Ok((active, tabs)) = this.update(cx, |w, _| (w.active, w.tabs.len())) else { return };
    if tabs < 2 {
        return eprintln!("[check] ✗ needs 2+ sessions (DIRIGENT_RUN)");
    }
    let other = (active + 1) % tabs;
    let cancel = |w: &mut Workspace, window: &mut gpui::Window, cx: &mut gpui::Context<Workspace>| {
        w.close_modal(window, cx);
        matches!(&w.overlay, Some(Overlay::File(f)) if f.read(cx).dirty())
    };
    let r = this.update_in(cx, |w, window, cx| {
        w.cycle(1, window, cx); // Ctrl+Tab
        let a = asked(w, cx, active, tabs);
        (a, cancel(w, window, cx))
    });
    ok(r.ok() == Some((true, true)), "Ctrl+Tab with unsaved edits asks; Cancel keeps the edits");
    let r = this.update_in(cx, |w, window, cx| {
        w.close_session(other, false, window, cx); // middle click / x on another session
        let a = asked(w, cx, active, tabs);
        (a, cancel(w, window, cx))
    });
    ok(r.ok() == Some((true, true)), "closing another session with unsaved edits asks; Cancel keeps both");
    let r = this.update_in(cx, |w, window, cx| {
        let held = w.ask_before_quit(window, cx); // the title-bar x and the compositor's close
        let a = held && asked(w, cx, active, tabs);
        (a, cancel(w, window, cx))
    });
    ok(r.ok() == Some((true, true)), "the window's x with unsaved edits asks; Cancel keeps the window");
    // An update downloaded meanwhile (no such file: a run that went on would fail, not install).
    let v = (99, 0, 0);
    let file = Some(dir.join("no-such-installer"));
    let ready = Some((v, Phase::Ready(file.clone())));
    let r = this.update_in(cx, |w, window, cx| {
        w.update_step(v, Ok(file), cx);
        let waits = w.update == ready && w.modal.is_none();
        w.update_clicked(window, cx);
        let a = asked(w, cx, active, tabs);
        (waits, a, cancel(w, window, cx) && w.update == ready)
    });
    ok(r.ok() == Some((true, true, true)), "an update waits for unsaved edits; a click asks, Cancel keeps them");
    let r = this.update_in(cx, |w, window, cx| {
        w.cycle(1, window, cx);
        w.confirm_ok(window, cx); // Discard changes
        w.overlay.is_none() && w.active != active && w.modal.is_none()
    });
    ok(r.ok() == Some(true), "Discard changes: the session switch goes on, the editor closes");
    let r = this.update_in(cx, |w, window, cx| !w.ask_before_quit(window, cx) && w.modal.is_none());
    ok(r.ok() == Some(true), "nothing unsaved: the window's x closes without asking");
    let _ = this.update_in(cx, |w, window, cx| w.update_clicked(window, cx));
    sleep(cx, 1000).await;
    let r = this.update(cx, |w, _| w.modal.is_none() && matches!(w.update.take(), Some((_, Phase::Failed(_)))));
    ok(r.ok() == Some(true), "nothing unsaved: the waiting update goes on");
    if !open(this, cx, &dir.join("plain.txt")).await {
        return;
    }
    with_file(this, cx, |f, cx| f.perf_type('z', cx));
    // Behind a host's session: the tab keeps the edits without an overlay.
    let r = this.update_in(cx, |w, window, cx| {
        let hidden = w.overlay.take();
        let quit = w.ask_before_quit(window, cx) && w.modal.take().is_some();
        w.close_session(w.active, false, window, cx);
        let close = w.modal.take().is_some() && w.tabs.len() == tabs;
        let file = match &hidden {
            Some(Overlay::File(f)) => f.entity_id(),
            _ => return (quit, close, false),
        };
        w.close_file(file, window, cx);
        let tab = w.modal.take().is_some() && w.tabs[w.active].files.iter().any(|f| f.entity_id() == file);
        w.overlay = hidden;
        (quit, close, tab)
    });
    ok(r.ok() == Some((true, true, true)), "edits behind a host's session: quitting, closing their session or tab ask");
    let _ = this.update_in(cx, |w, window, cx| {
        w.update_step(v, Ok(Some(dir.join("no-such-installer"))), cx);
        w.update_clicked(window, cx);
        w.confirm_ok(window, cx); // Discard changes
    });
    sleep(cx, 1000).await;
    let r = this.update(cx, |w, _| w.overlay.is_none() && matches!(w.update.take(), Some((_, Phase::Failed(_)))));
    ok(r.ok() == Some(true), "Discard changes: the update goes on, the editor closes");
    ok(!std::fs::read_to_string(dir.join("plain.txt")).unwrap_or_default().contains('z'), "nothing was saved");
    // The last session of a linked worktree (as if): the edits first, then keep or remove.
    if !open(this, cx, &dir.join("plain.txt")).await {
        return;
    }
    with_file(this, cx, |f, cx| f.perf_type('z', cx));
    let r = this.update_in(cx, |w, window, cx| {
        let i = w.active;
        let gone = dir.join("no-such-worktree");
        let had =
            (w.tabs[i].main_root.replace(gone.clone()), std::mem::replace(&mut w.tabs[i].repo, TabRepo::Repo(gone)));
        w.close_session(i, false, window, cx);
        let first = matches!(w.modal, Some(Modal::Confirm { then: Then::Leave(_), .. }));
        w.confirm_ok(window, cx); // Discard changes
        let then = matches!(w.modal, Some(Modal::CloseWorktree(_))) && w.tabs.len() == tabs && w.overlay.is_none();
        w.close_modal(window, cx);
        (w.tabs[i].main_root, w.tabs[i].repo) = had;
        (first, then)
    });
    ok(r.ok() == Some((true, true)), "a worktree's last session: asks about the edits, then about the worktree");
    eprintln!("[check] guard done");
}

async fn check(this: &WeakEntity<Workspace>, cx: &mut AsyncWindowContext, path: &Path) {
    if !open(this, cx, path).await {
        return;
    }
    let state = |cx: &mut AsyncWindowContext| with_file(this, cx, |f, _| f.perf_state()).flatten();
    let disk = || std::fs::read_to_string(path).unwrap_or_default();
    let key = |cx: &mut AsyncWindowContext, k: &str, ctrl: bool| with_file(this, cx, |f, cx| f.perf_key(k, ctrl, cx));
    let typed = |cx: &mut AsyncWindowContext, s: &str| {
        for ch in s.chars() {
            with_file(this, cx, |f, cx| f.perf_type(ch, cx));
        }
    };

    key(cx, "end", true);
    typed(cx, "mine\n");
    ok(state(cx).is_some_and(|s| s.1), "typing makes it dirty");
    key(cx, "s", true);
    sleep(cx, 400).await;
    let s = state(cx).unwrap_or_default();
    ok(!s.1 && s.0 == disk(), "Ctrl+S writes my text, clean again");

    let agent = format!("{}agent line\n", disk());
    std::fs::write(path, &agent).unwrap();
    sleep(cx, 700).await;
    let s = state(cx).unwrap_or_default();
    ok(s.0 == agent && !s.1, "external write, no unsaved edits: silently reloaded");
    ok(s.2 == "notice", "\"Reloaded\" notice shown");
    eprintln!("[check] notice on screen now");
    sleep(cx, 1500).await;
    key(cx, "z", true);
    sleep(cx, 100).await;
    let s = state(cx).unwrap_or_default();
    ok(s.0 == agent && !s.1, "Ctrl+Z doesn't revert the agent's change");
    sleep(cx, 3000).await;
    ok(state(cx).is_some_and(|s| s.2 == "none"), "notice gone by itself");

    typed(cx, "x");
    let agent2 = format!("{agent}agent again\n");
    std::fs::write(path, &agent2).unwrap();
    sleep(cx, 700).await;
    let s = state(cx).unwrap_or_default();
    ok(s.1 && s.0 != agent2 && s.2 == "changed", "external write over unsaved edits: banner, my text kept");
    key(cx, "s", true);
    sleep(cx, 400).await;
    let s = state(cx).unwrap_or_default();
    ok(s.2 == "conflict" && disk() == agent2, "Ctrl+S after the external write: conflict banner, nothing written");
    eprintln!("[check] conflict banner on screen now");
    sleep(cx, 2000).await;
    with_file(this, cx, |f, cx| f.perf_overwrite(cx));
    sleep(cx, 400).await;
    let s = state(cx).unwrap_or_default();
    ok(!s.1 && s.0 == disk() && s.2 == "none", "Overwrite writes my text");
    eprintln!("[check] done");
}

/// Waits until the open file's (text, dirty, banner) are as `want` has them; what they are after 8 s otherwise.
async fn until(
    this: &WeakEntity<Workspace>,
    cx: &mut AsyncWindowContext,
    what: &str,
    want: impl Fn(&(String, bool, &'static str)) -> bool,
) {
    let mut last = None;
    for _ in 0..80 {
        last = with_file(this, cx, |f, _| f.perf_state()).flatten();
        if last.as_ref().is_some_and(&want) {
            return ok(true, what);
        }
        sleep(cx, 100).await;
    }
    ok(false, &format!("{what}: {last:?}"));
}

pub(super) async fn host_check(this: WeakEntity<Workspace>, cx: &mut AsyncWindowContext, spec: &str) {
    let this = &this;
    let mut parts = spec.split(';');
    let (Some(rel), Some(path), Some(other)) = (parts.next(), parts.next().map(Path::new), parts.next()) else {
        return eprintln!("[check] ✗ DIRIGENT_PERF_HOST_CHECK=<rel>;<file>;<other rel>");
    };
    let disk = || std::fs::read_to_string(path).unwrap_or_default();
    let key = |cx: &mut AsyncWindowContext, k: &str, ctrl: bool| with_file(this, cx, |f, cx| f.perf_key(k, ctrl, cx));
    let attached = |w: &Workspace| w.remote.as_ref().is_some_and(|r| r.view.is_some() && r.changes.is_some());
    for _ in 0..200 {
        if this.update(cx, |w, _| attached(w)).unwrap_or(false) {
            break;
        }
        sleep(cx, 100).await;
    }
    let open = |cx: &mut AsyncWindowContext, rel: &str| {
        let _ = this.update_in(cx, |w, window, cx| w.remote_open(Some(rel.into()), None, window, cx));
    };
    let first = disk();
    open(cx, rel);
    until(this, cx, "a host's file opens in the editor", |s| s.0.replace('\n', "\r\n") == first && !s.1).await;

    key(cx, "end", true);
    key(cx, "m", false);
    until(this, cx, "typing makes it dirty", |s| s.1).await;
    key(cx, "s", true);
    until(this, cx, "Ctrl+S: clean again", |s| !s.1 && s.2 == "none").await;
    ok(disk() == format!("{first}m"), "written on the host, CRLF kept");
    sleep(cx, 3000).await; // git's status of it arrives, the file is read again
    ok(with_file(this, cx, |f, _| f.perf_state()).flatten().is_some_and(|s| s.2 == "none"), "my own save isn't news");

    std::fs::write(path, "agent\r\n").unwrap();
    until(this, cx, "changed there, no unsaved edits: reloaded", |s| s.0 == "agent\n" && !s.1).await;
    key(cx, "x", false);
    std::fs::write(path, "agent again\r\n").unwrap();
    key(cx, "s", true);
    until(this, cx, "changed there under my edits, Ctrl+S: conflict", |s| s.1 && s.2 == "conflict").await;
    ok(disk() == "agent again\r\n", "nothing written");
    if let Some(dir) = path.parent() {
        std::fs::write(dir.join("noise.txt"), "x").unwrap(); // another change in the repo: the file is read again
    }
    sleep(cx, 4000).await;
    let s = with_file(this, cx, |f, _| f.perf_state()).flatten().unwrap_or_default();
    ok(s.2 == "conflict", "another file changing there leaves the conflict banner as it is");
    with_file(this, cx, |f, cx| f.perf_overwrite(cx));
    until(this, cx, "Overwrite", |s| !s.1 && s.2 == "none").await;
    ok(disk().contains('x'), "Overwrite writes my text");

    key(cx, "y", false);
    let kept = |w: &Workspace, cx: &gpui::App| {
        w.remote.as_ref().and_then(|r| r.shown_edit()).is_some_and(|e| e.read(cx).dirty())
    };
    let asks = |cx: &mut AsyncWindowContext,
                what: &str,
                go: &dyn Fn(&mut Workspace, &mut gpui::Window, &mut gpui::Context<Workspace>)| {
        let r = this.update_in(cx, |w, window, cx| {
            go(w, window, cx);
            let asked = matches!(w.modal, Some(Modal::Confirm { then: Then::Leave(_), .. }));
            w.close_modal(window, cx);
            asked && kept(w, cx)
        });
        ok(r.ok() == Some(true), &format!("{what} with unsaved edits asks; Cancel keeps them"));
    };
    asks(cx, "another file", &|w, window, cx| w.remote_open(Some(other.into()), None, window, cx));
    asks(cx, "a diff", &|w, window, cx| w.remote_diff(Some(rel.into()), window, cx));
    asks(cx, "Esc", &|w, window, cx| w.remote_open(None, None, window, cx));
    asks(cx, "Disconnect", &|w, window, cx| w.disconnect_remote(window, cx));
    asks(cx, "the window's x", &|w, window, cx| {
        w.ask_before_quit(window, cx);
    });

    let r = this.update_in(cx, |w, window, cx| {
        w.on_remote_event(crate::remote::Event::Closed("test".into()), window, cx);
        kept(w, cx)
    });
    ok(r.ok() == Some(true), "the connection drops: the editor stays with my edits");
    key(cx, "s", true);
    until(this, cx, "Ctrl+S without a connection says so", |s| s.1 && s.2 == "failed").await;
    // Connecting again, the host hasn't answered yet: refused too, not left waiting for an answer.
    for _ in 0..100 {
        if this.update(cx, |w, _| w.remote.as_ref().is_some_and(|r| r.client.is_some())).unwrap_or(false) {
            break;
        }
        sleep(cx, 20).await;
    }
    key(cx, "s", true);
    for _ in 0..150 {
        if this.update(cx, |w, _| w.remote.as_ref().is_some_and(|r| r.view.is_some())).unwrap_or(false) {
            break;
        }
        sleep(cx, 100).await;
    }
    key(cx, "s", true);
    until(this, cx, "connected again: Ctrl+S saves", |s| !s.1 && s.2 == "none").await;
    ok(disk().contains('y'), "written on the host");

    // Its session goes away there while edited.
    key(cx, "z", false);
    let r = this.update_in(cx, |w, window, cx| {
        let list = w.remote.as_ref().map(|r| r.sessions.clone()).unwrap_or_default();
        let mut others = list.clone();
        for s in &mut others {
            s.id += 1000;
        }
        w.on_remote_event(crate::remote::Event::Sessions(others), window, cx);
        let seen = kept(w, cx);
        let tab = w.remote.as_ref().and_then(|r| r.file.as_ref()).map_or(0, |f| f.tab);
        w.on_remote_event(crate::remote::Event::Sessions(list), window, cx);
        w.remote_attach(tab, cx);
        seen
    });
    ok(r.ok() == Some(true), "its session closed there: the edits stay on screen");
    sleep(cx, 1500).await;
    let _ = this.update_in(cx, |w, window, cx| {
        w.remote_open(Some(other.into()), None, window, cx);
        w.confirm_ok(window, cx); // Discard changes
    });
    until(this, cx, "Discard changes opens the other file", |s| !s.1 && !s.0.contains('y')).await;
    ok(!disk().contains('z'), "the discarded edit wasn't written");

    // Only the ticked file is committed there.
    std::fs::write(path.with_file_name("left.txt"), "x").unwrap();
    std::fs::write(path, format!("commit me {:?}", std::time::SystemTime::now())).unwrap();
    let changed = |w: &Workspace| -> Vec<String> {
        let c = w.remote.as_ref().and_then(|r| r.changes.as_ref());
        c.map_or(Vec::new(), |c| c.files.iter().map(|f| f.path.clone()).collect())
    };
    sleep(cx, 5000).await;
    let r = this.update_in(cx, |w, window, cx| {
        w.remote_pick(&[rel.to_string()], true, cx);
        w.ask_remote_commit(window, cx);
        let Some(Modal::RemoteCommit { files, edit, .. }) = &mut w.modal else { return false };
        *edit = LineEdit::new("Only the ticked one");
        files.as_ref().is_some_and(|p| *p == [rel])
    });
    ok(r.ok() == Some(true), "a ticked file: the commit dialog is for it alone");
    sleep(cx, 2000).await; // a screenshot
    let _ = this.update_in(cx, |w, window, cx| w.remote_commit(window, cx));
    for _ in 0..100 {
        if this.update(cx, |w, _| !changed(w).iter().any(|p| p == rel)).unwrap_or(false) {
            break;
        }
        sleep(cx, 100).await;
    }
    let r = this.update(cx, |w, _| {
        let r = w.remote.as_ref()?;
        let left = changed(w);
        let said = r.git == Some(Some((true, "Committed".into())));
        Some(said && r.picked.is_empty() && left.iter().any(|p| p == "left.txt") && !left.iter().any(|p| p == rel))
    });
    ok(r.ok().flatten() == Some(true), "committed there, the other file still waits");
    eprintln!("[check] host done");
}
