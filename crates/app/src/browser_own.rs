//! The built-in browser's own program, so none has to be installed: Chrome without a window (chrome-headless-shell),
//! which Google publishes for every stable Chrome. Downloaded on a click, into `chrome/<version>` beside the state
//! file, and preferred to an installed browser. Nothing updates it but us (`stale`).
//! The functions are blocking: call them off the UI thread.

use std::path::{Path, PathBuf};
use std::process::{Child, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use gpui::{App, ClickEvent, Context, Div, WeakEntity, Window, div, prelude::*};

use crate::theme::{self, space, text_size, z};
use crate::ui::{self, tip};
use crate::workspace::Workspace;

/// Which versions there are, and where.
const LIST: &str = "https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions-with-downloads.json";
/// The only place a download may come from.
const FROM: &str = "https://storage.googleapis.com/chrome-for-testing-public/";
const PRODUCT: &str = "chrome-headless-shell";
/// Google's name of this platform. Windows on ARM runs the x64 one.
const PLATFORM: &str = if cfg!(windows) {
    "win64"
} else if cfg!(target_os = "macos") {
    if cfg!(target_arch = "aarch64") { "mac-arm64" } else { "mac-x64" }
} else if cfg!(target_arch = "aarch64") {
    "linux-arm64"
} else {
    "linux64"
};
const HOUR: Duration = Duration::from_secs(3600);
/// What is being deleted, out of the way.
const REMOVED: &str = "chrome-removed";

/// A Chrome version, `159.0.8154.112`.
pub type Version = [u32; 4];

fn parse(s: &str) -> Option<Version> {
    let parts: Vec<u32> = s.split('.').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    parts.try_into().ok()
}

pub fn show(v: Version) -> String {
    v.map(|n| n.to_string()).join(".")
}

/// How far a download is, and the way to stop it.
#[derive(Default)]
pub struct Progress {
    pub got: AtomicU64,
    /// 0: not known (yet).
    pub total: AtomicU64,
    pub stop: AtomicBool,
}

/// What Settings and the browser's empty page show.
#[derive(Default)]
pub struct State {
    pub installed: Option<Version>,
    pub running: Option<std::sync::Arc<Progress>>,
    pub removing: bool,
    /// How the last click ended: what to say, and whether it failed.
    pub said: Option<(String, bool)>,
}

/// The state file's folder.
pub fn base() -> PathBuf {
    crate::persist::path().parent().map(Path::to_path_buf).unwrap_or_default()
}

/// Held while it starts and while it is deleted: not both at once.
pub fn in_use() -> MutexGuard<'static, ()> {
    static USE: Mutex<()> = Mutex::new(());
    USE.lock().unwrap_or_else(|e| e.into_inner())
}

/// What a download or a removal cut off by the end of Dirigent left. Only for the one instance of a state file.
pub fn tidy(base: &Path) {
    let _use = in_use();
    let _ = std::fs::remove_file(dir(base).join("download.zip"));
    for left in [dir(base).join("new"), dir(base).join("check"), base.join(REMOVED)] {
        let _ = std::fs::remove_dir_all(left);
    }
}

/// Where the versions are: beside the state file in `base`.
fn dir(base: &Path) -> PathBuf {
    base.join("chrome")
}

fn exe_in(version: &Path) -> PathBuf {
    let name = if cfg!(windows) { "chrome-headless-shell.exe" } else { PRODUCT };
    version.join(format!("{PRODUCT}-{PLATFORM}")).join(name)
}

/// The newest one downloaded, and its program.
pub fn installed(base: &Path) -> Option<(Version, PathBuf)> {
    let found = std::fs::read_dir(dir(base)).ok()?.flatten().filter_map(|e| {
        let v = parse(e.file_name().to_str()?)?;
        Some((v, exe_in(&e.path()))).filter(|(_, exe)| exe.is_file())
    });
    found.max()
}

/// Deletes the versions before `keep`. Only when none runs.
pub fn sweep(base: &Path, keep: Version) {
    for e in std::fs::read_dir(dir(base)).into_iter().flatten().flatten() {
        if e.file_name().to_str().and_then(parse).is_some_and(|v| v < keep) {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// Time to ask for a newer one: asked more than a day ago.
pub fn stale(base: &Path) -> bool {
    let asked = std::fs::metadata(dir(base).join("asked")).and_then(|m| m.modified());
    // A clock set back counts as long ago.
    asked.map_or(true, |t| t.elapsed().map_or(true, |d| d > 24 * HOUR))
}

/// The newest stable version and its download, from Google's list.
fn newest(list: &str) -> Option<(Version, String)> {
    let list: serde_json::Value = serde_json::from_str(list).ok()?;
    let stable = &list["channels"]["Stable"];
    let all = stable["downloads"][PRODUCT].as_array()?;
    let url = all.iter().find(|d| d["platform"] == PLATFORM)?["url"].as_str()?;
    Some((parse(stable["version"].as_str()?)?, url.to_string())).filter(|(_, u)| u.starts_with(FROM))
}

/// The size in a server's answer.
fn length(headers: &str) -> Option<u64> {
    let of =
        |l: &str| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("content-length"))?.1.trim().parse().ok();
    headers.lines().find_map(of)
}

/// Downloads the newest version unless it is there. None: it is, or `p.stop` was set. `quiet`: not one that didn't run
/// here before.
pub fn download(base: &Path, quiet: bool, p: &Progress) -> Result<Option<Version>, String> {
    drop(in_use()); // `tidy` may still be at it
    let dir = dir(base);
    let text = |e: std::io::Error| format!("{}: {e}", dir.display());
    std::fs::create_dir_all(&dir).map_err(text)?;
    let (zip, asked) = (dir.join("download.zip"), dir.join("asked"));
    let done = (|| {
        if !fetch(&[LIST], &zip, p, None)? {
            return Ok(None);
        }
        let list = std::fs::read_to_string(&zip).map_err(text)?;
        let (v, url) = newest(&list).ok_or("Google's list of versions has none for this computer.")?;
        let failed = std::fs::read_to_string(&asked).is_ok_and(|had| had == show(v));
        std::fs::write(&asked, if failed { show(v) } else { "-".into() }).map_err(text)?;
        if installed(base).is_some_and(|(had, _)| had >= v) || quiet && failed {
            return Ok(None);
        }
        if fetch(&["--head", &url], &zip, p, None).is_ok_and(|whole| whole) {
            let size = std::fs::read_to_string(&zip).ok().and_then(|h| length(&h));
            p.total.store(size.unwrap_or(0), Relaxed);
        }
        if p.stop.load(Relaxed) || !fetch(&[&url], &zip, p, Some(&p.got))? {
            return Ok(None);
        }
        let whole = unpack(&zip, &dir, v, p)?;
        Ok(whole.then_some(v))
    })();
    let _ = std::fs::remove_file(&zip);
    done
}

/// Waits for a program; None: `p.stop` was set. `each` is called meanwhile.
fn wait(mut child: Child, p: &Progress, limit: Duration, each: impl Fn()) -> Result<Option<Output>, String> {
    let end = Instant::now() + limit;
    loop {
        each();
        let (stop, late) = (p.stop.load(Relaxed), Instant::now() > end);
        if stop || late {
            let _ = child.kill();
            let _ = child.wait();
            return if stop { Ok(None) } else { Err("it hangs".into()) };
        }
        if child.try_wait().map_err(|e| e.to_string())?.is_some() {
            return child.wait_with_output().map(Some).map_err(|e| e.to_string());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// curl's output into `to`, its size so far into `got`; false: stopped. It comes through us, so curl ends with us.
fn fetch(args: &[&str], to: &Path, p: &Progress, got: Option<&AtomicU64>) -> Result<bool, String> {
    let mut file = std::fs::File::create(to).map_err(|e| format!("{}: {e}", to.display()))?;
    let mut child = crate::update::curl()
        // As long as it takes, but not hanging.
        .args(["--max-time", "0", "--connect-timeout", "30", "--speed-limit", "1000", "--speed-time", "30"])
        .args(["--proto", "=https"])
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("curl: {e}"))?;
    let mut from = child.stdout.take().ok_or("curl: no output")?;
    let copy = std::thread::spawn(move || std::io::copy(&mut from, &mut file));
    let size = || {
        if let Some(got) = got {
            got.store(std::fs::metadata(to).map_or(0, |m| m.len()), Relaxed);
        }
    };
    let out = wait(child, p, 24 * HOUR, size);
    let copied = copy.join().unwrap_or_else(|_| Err(std::io::Error::other("it failed")));
    size();
    let Some(out) = out? else { return Ok(false) };
    // First: curl only says that it couldn't write.
    copied.map_err(|e| format!("{}: {e}", to.display()))?;
    if out.status.success() {
        return Ok(true);
    }
    Err(String::from_utf8_lossy(&out.stderr).trim().trim_start_matches("curl: ").to_string())
}

/// `zip` into `dir`'s folder of the version, which is there only when it is whole and runs. False: stopped.
fn unpack(zip: &Path, dir: &Path, v: Version, p: &Progress) -> Result<bool, String> {
    let (new, profile) = (dir.join("new"), dir.join("check"));
    let _ = std::fs::remove_dir_all(&new);
    let done = (|| {
        let file = std::fs::File::open(zip).map_err(|e| e.to_string())?;
        let mut zip = zip::ZipArchive::new(std::io::BufReader::new(file)).map_err(|e| e.to_string())?;
        zip.extract(&new).map_err(|e| format!("Couldn't unpack it: {e}"))?;
        let ran = runs(&exe_in(&new), &profile, p);
        if ran.is_err() {
            let _ = std::fs::write(dir.join("asked"), show(v));
        }
        if !ran? {
            return Ok(false);
        }
        let to = dir.join(show(v));
        let _ = std::fs::remove_dir_all(&to); // without its program, or `download` had kept it
        rename(&new, &to).map_err(|e| e.to_string())?;
        Ok(true)
    })();
    let _ = std::fs::remove_dir_all(&profile);
    if !matches!(done, Ok(true)) {
        let _ = std::fs::remove_dir_all(&new);
    }
    done
}

/// Opens an empty page with it: whether it can is said now, while the one before is still there. A small Linux may lack
/// a library, a new Ubuntu refuses its sandbox, an old macOS is too old. False: stopped.
fn runs(exe: &Path, profile: &Path, p: &Progress) -> Result<bool, String> {
    if !exe.is_file() {
        return Err("The download has no browser in it.".into());
    }
    let mut c = git::cmd(exe);
    c.arg(format!("--user-data-dir={}", profile.display())).args(["--dump-dom", "about:blank"]);
    c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    let mut tries = 0;
    let child = loop {
        match c.spawn() {
            // A program started elsewhere at this moment still has it open for writing.
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 40 => tries += 1,
            done => break done.map_err(|e| format!("It doesn't run here: {e}"))?,
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    // A virus scanner may read all of it first.
    let out = wait(child, p, Duration::from_secs(90), || {}).map_err(|e| format!("It doesn't run here: {e}"))?;
    let Some(out) = out else { return Ok(false) };
    if out.status.success() {
        return Ok(true);
    }
    let why = String::from_utf8_lossy(&out.stderr);
    if why.contains("No usable sandbox") {
        return Err("This system doesn't let it run in its sandbox (Ubuntu 23.10 and newer don't). \
                    An installed Chrome works there."
            .into());
    }
    let why = why.trim().rsplit("error while loading shared libraries: ").next().unwrap_or_default();
    let why = why.lines().last().map_or_else(|| out.status.to_string(), str::to_string);
    Err(format!("It doesn't run here: {why}"))
}

/// Tries for 2 seconds: on Windows one that is just ending, or a virus scanner, still holds it.
fn rename(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut tries = 0;
    loop {
        match std::fs::rename(from, to) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound && tries < 8 => tries += 1,
            done => return done,
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Deletes all of it. Fails when it still runs (Windows), and then leaves it whole.
pub fn remove(base: &Path) -> Result<(), String> {
    let _use = in_use();
    let (dir, old) = (dir(base), base.join(REMOVED));
    let _ = std::fs::remove_dir_all(&old);
    if !dir.exists() {
        return Ok(());
    }
    rename(&dir, &old).map_err(|e| format!("Couldn't remove {}: {e}", dir.display()))?;
    std::fs::remove_dir_all(&old).map_err(|e| format!("Couldn't remove {}: {e}", old.display()))
}

/// Download, how far it is, or what is there: in Settings and on the browser's empty page.
pub fn controls(ws: &WeakEntity<Workspace>, cx: &App) -> Div {
    let t = theme::get();
    let Some(w) = ws.upgrade() else { return div() };
    let w = w.read(cx);
    let (state, open) = (&w.own_browser, w.browser_running());
    let on = |f: fn(&mut Workspace, &mut Context<Workspace>)| {
        let ws = ws.clone();
        move |_: &ClickEvent, _: &mut Window, cx: &mut App| drop(ws.update(cx, f))
    };
    let small = |text: String| div().text_size(z(text_size::XS)).text_color(t.text.dim).child(text);
    let row = div().flex().flex_wrap().items_center().gap(z(space::SM));
    let row = if let Some(p) = &state.running {
        let (got, total) = (p.got.load(Relaxed), p.total.load(Relaxed));
        let mb = |n: u64| n / 1_000_000;
        let text = match (got, total) {
            (0, _) => "Looking for the newest version…".to_string(),
            (_, 0) => format!("Downloading: {} MB", mb(got)),
            _ if got >= total => "Unpacking…".to_string(),
            _ => format!("Downloading: {} of {} MB", mb(got), mb(total)),
        };
        let part = if total == 0 { 0. } else { (got as f32 / total as f32).min(1.) };
        row.child(
            div()
                .w(z(160.))
                .h(z(4.))
                .rounded(z(2.))
                .bg(t.bg.selected)
                .child(div().h_full().w(gpui::relative(part)).rounded(z(2.)).bg(t.accent)),
        )
        .child(small(text))
        .child(ui::button("own-stop", "Cancel", false, true).on_click(on(|w, _| w.stop_browser_download())))
    } else if state.removing {
        row.child(small("Removing…".into()))
    } else if let Some(v) = state.installed {
        row.child(small(format!("Version {}", show(v))))
            .child(
                ui::button("own-update", "Check for update", false, true)
                    .on_click(on(|w, cx| w.download_browser(false, cx))),
            )
            .child(ui::button("own-remove", "Remove", false, !open).map(|b| {
                match open {
                    true => b.tooltip(tip("Close the browser first, with its x")),
                    false => b
                        .tooltip(tip(
                            "Then an installed Chrome or Edge is used again. Its sign-ins stay for the next download",
                        ))
                        .on_click(on(|w, cx| w.remove_browser(cx))),
                }
            }))
    } else {
        row.child(
            ui::button("own-download", "Download browser", true, true)
                .on_click(on(|w, cx| w.download_browser(false, cx))),
        )
        .child(small("About 130 MB from Google, 300 MB on the disk".into()))
    };
    div().flex().flex_col().gap(z(space::SM)).child(row).children(state.said.as_ref().map(|(text, failed)| {
        let color = if *failed { t.state.error } else { t.text.muted };
        div().text_size(z(text_size::XS)).text_color(color).child(text.clone())
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("dirigent-own-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// As `zip` packs it: the program in its platform's folder.
    fn packed(to: &Path, name: &str, script: &str) {
        use std::io::Write;
        let mut z = zip::ZipWriter::new(std::fs::File::create(to).unwrap());
        let how = zip::write::SimpleFileOptions::default().unix_permissions(0o755);
        z.start_file(name, how).unwrap();
        z.write_all(script.as_bytes()).unwrap();
        z.finish().unwrap();
    }

    #[test]
    fn the_list_names_a_version_and_its_download() {
        let list = |version: &str, url: &str| {
            serde_json::json!({ "channels": { "Stable": { "version": version, "downloads": {
                "chrome": [{ "platform": PLATFORM, "url": format!("{FROM}wrong.zip") }],
                PRODUCT: [{ "platform": "other", "url": format!("{FROM}wrong.zip") }, { "platform": PLATFORM, "url": url }],
            } } } })
            .to_string()
        };
        let url = format!("{FROM}159.0.8154.112/{PLATFORM}/x.zip");
        assert_eq!(newest(&list("159.0.8154.112", &url)), Some(([159, 0, 8154, 112], url.clone())));
        assert_eq!(newest(&list("../../x", &url)), None, "it becomes a folder's name");
        assert_eq!(newest(&list("159.0.8154.112", "https://example.com/x.zip")), None);
        assert_eq!(newest("<html>"), None);
        assert_eq!(length("HTTP/2 200\r\nContent-Length: 130\r\n"), Some(130));
        assert_eq!(length("HTTP/2 200\r\n"), None);
    }

    #[test]
    fn a_download_is_there_only_whole() {
        let base = temp("unpack");
        let (d, p) = (dir(&base), Progress::default());
        std::fs::create_dir_all(&d).unwrap();
        let (zip, inside) = (base.join("x.zip"), exe_in(Path::new("")).to_string_lossy().replace('\\', "/"));
        assert!(stale(&base), "never asked");
        std::fs::write(d.join("asked"), "-").unwrap();
        assert!(!stale(&base));
        // Cut off, or without the program.
        packed(&zip, &inside, "#!/bin/sh\nexit 0\n");
        let whole = std::fs::read(&zip).unwrap();
        std::fs::write(&zip, &whole[..whole.len() / 2]).unwrap();
        assert!(unpack(&zip, &d, [11, 0, 0, 0], &p).is_err());
        packed(&zip, "readme.txt", "");
        assert!(unpack(&zip, &d, [11, 0, 0, 0], &p).is_err());
        assert_eq!(installed(&base), None);
        assert!(!d.join("new").exists());
        remove(&base).unwrap();
        assert!(!d.exists());
        assert_eq!(remove(&base), Ok(()), "twice");
        // A removal that was cut off.
        std::fs::create_dir_all(base.join(REMOVED)).unwrap();
        tidy(&base);
        assert!(!base.join(REMOVED).exists());
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// With a script for the browser.
    #[cfg(unix)]
    #[test]
    fn a_version_is_kept_only_when_it_runs() {
        let base = temp("runs");
        let (d, p) = (dir(&base), Progress::default());
        std::fs::create_dir_all(&d).unwrap();
        let (zip, inside) = (base.join("x.zip"), exe_in(Path::new("")).to_string_lossy().into_owned());
        let put = |v: u32, script: &str, p: &Progress| {
            packed(&zip, &inside, &format!("#!/bin/sh\n{script}\n"));
            unpack(&zip, &d, [v, 0, 0, 0], p)
        };
        assert_eq!(put(9, "exit 0", &p), Ok(true));
        assert_eq!(put(10, "exit 0", &p), Ok(true));
        let (v, exe) = installed(&base).unwrap();
        assert_eq!(v, [10, 0, 0, 0], "by number, not by text");
        // It tells its version, but can't open a page.
        let sandbox = "case \"$*\" in *--version*) exit 0;; esac; echo 'FATAL: No usable sandbox! If' >&2; exit 1";
        assert!(put(11, sandbox, &p).unwrap_err().contains("sandbox"));
        let lib = "echo 'x: error while loading shared libraries: libnss3.so: not found' >&2; exit 127";
        assert_eq!(put(11, lib, &p), Err("It doesn't run here: libnss3.so: not found".into()));
        assert_eq!(std::fs::read_to_string(d.join("asked")).unwrap(), "11.0.0.0", "not fetched again unasked");
        // Cancel ends one that hangs.
        let stopped = Progress { stop: true.into(), ..Default::default() };
        assert_eq!(put(11, "exec sleep 60", &stopped), Ok(false));
        assert_eq!(installed(&base).unwrap().0, [10, 0, 0, 0]);
        assert!(!d.join("new").exists() && !d.join("check").exists());
        sweep(&base, v);
        assert!(!d.join("9.0.0.0").exists() && exe.is_file());
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// Needs the internet (130 MB): `cargo test -p dirigent browser_own -- --ignored`.
    #[test]
    #[ignore]
    fn googles_own_is_downloaded_and_opens_a_page() {
        let base = temp("real");
        let p = Progress::default();
        let v = download(&base, false, &p).unwrap().unwrap();
        assert_eq!(p.got.load(Relaxed), p.total.load(Relaxed));
        assert_eq!(installed(&base).unwrap().0, v);
        assert_eq!(download(&base, false, &p), Ok(None), "it is the newest");
        let (chrome, _events) = crate::chrome::Chrome::start(&base, 1.).unwrap();
        let ask = |m: &str, p| chrome.call(m, p).recv_blocking().unwrap().unwrap();
        let ran = ask("Browser.getVersion", serde_json::json!({}));
        assert!(ran["product"].as_str().unwrap().ends_with(&show(v)), "{ran}");
        let gl = serde_json::json!({ "expression": "!!document.createElement('canvas').getContext('webgl2')" });
        assert_eq!(ask("Runtime.evaluate", gl)["result"]["value"], true, "3D pages");
        drop(chrome);
        remove(&base).unwrap();
        std::thread::sleep(Duration::from_secs(1)); // it is still writing its profile
        let _ = std::fs::remove_dir_all(&base);
    }
}
