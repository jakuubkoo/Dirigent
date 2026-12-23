//! Update check: the newest release's version from github.com's `releases/latest` redirect (no API call, no rate
//! limit; drafts and prereleases are never "latest"), through the system curl (`curl.exe` ships with Windows 10+).
//! Where this build can replace itself (`self_updates`: the Windows installer's copy, the Linux user-local install):
//! download that release's installer or tarball and SHA256SUMS, check the hash, install it and restart. Elsewhere:
//! a link to the release.
//! All of it blocking: call off the UI thread.

use std::path::{Path, PathBuf};

const REPO: &str = "https://github.com/jakuubkoo/Dirigent";

/// The release site; `DIRIGENT_UPDATE_URL` points the check at another one (tests: a local server).
fn base() -> String {
    std::env::var("DIRIGENT_UPDATE_URL").ok().filter(|u| !u.is_empty()).unwrap_or_else(|| REPO.into())
}

pub type Version = (u64, u64, u64);

/// The status bar's update item.
#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    Available,
    Downloading,
    /// Held back by unsaved edits: the checked download to install (None: installed, only the restart is left).
    Ready(Option<PathBuf>),
    /// Download or check failed (why): a click tries again.
    Failed(String),
}

pub fn current() -> Version {
    parse(env!("CARGO_PKG_VERSION")).expect("a X.Y.Z package version")
}

pub fn show(v: Version) -> String {
    format!("{}.{}.{}", v.0, v.1, v.2)
}

pub fn release_page(v: Version) -> String {
    format!("{}/releases/tag/v{}", base(), show(v))
}

/// `X.Y.Z`, nothing else (a prerelease suffix is not a release).
fn parse(s: &str) -> Option<Version> {
    let mut it = s.split('.').map(|p| p.parse::<u64>().ok().filter(|_| !p.is_empty() && p.len() < 10));
    let v = (it.next()??, it.next()??, it.next()??);
    it.next().is_none().then_some(v)
}

/// The version in `releases/latest`'s redirect target (`…/releases/tag/vX.Y.Z`).
fn from_redirect(location: &str) -> Option<Version> {
    parse(location.trim().rsplit_once("/releases/tag/v")?.1)
}

pub(crate) fn curl() -> std::process::Command {
    let mut c = git::cmd(if cfg!(windows) { "curl.exe" } else { "curl" });
    c.args(["--silent", "--show-error", "--fail", "--max-time", "60"]);
    c.args(["--user-agent", concat!("Dirigent/", env!("CARGO_PKG_VERSION"))]);
    c
}

/// The newest release's version. None: no curl, offline, or an unexpected answer (said on stderr, once per check).
pub fn latest() -> Option<Version> {
    let out = curl()
        .args(["--output", if cfg!(windows) { "NUL" } else { "/dev/null" }, "--write-out", "%{redirect_url}"])
        .arg(format!("{}/releases/latest", base()))
        .output()
        .map_err(|e| eprintln!("dirigent: update check: no curl ({e})"))
        .ok()?;
    let location = String::from_utf8_lossy(&out.stdout);
    let v = from_redirect(&location);
    if v.is_none() {
        let err = String::from_utf8_lossy(&out.stderr);
        eprintln!("dirigent: update check: no release in {:?} {}", location.trim(), err.trim());
    }
    v
}

/// This build can replace itself: Windows, the installer's copy (`%LOCALAPPDATA%\Programs\Dirigent`); Linux, the
/// user-local install (`~/.local/lib/dirigent`, scripts/install.sh). A zip unpacked anywhere else, the apt package
/// (root's, `apt upgrade` updates it) and a dev build only get the link.
pub fn self_updates() -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").is_some_and(|local| {
            let dir = Path::new(&local).join("Programs").join("Dirigent");
            exe.parent().is_some_and(|p| p.to_string_lossy().eq_ignore_ascii_case(&dir.to_string_lossy()))
        })
    } else {
        cfg!(target_os = "linux") && std::env::home_dir().is_some_and(|home| exe == crate::cli::local_exe(&home))
    }
}

/// What a release ships for this platform to update from (release.yml): Windows the installer
/// (packaging/windows/dirigent.iss), Linux the tarball with `install.sh --prebuilt`.
fn asset_name(v: Version) -> String {
    if cfg!(windows) {
        format!("dirigent-{}-x86_64-windows-setup.exe", show(v))
    } else {
        format!("dirigent-{}-x86_64-linux.tar.gz", show(v))
    }
}

/// `name`'s hash in a SHA256SUMS file (`<hex>  <name>`, `*<name>` in binary mode).
fn sum_for(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|l| {
        let (hash, file) = l.split_once(char::is_whitespace)?;
        (file.trim_start().trim_start_matches('*') == name && hash.len() == 64).then(|| hash.to_ascii_lowercase())
    })
}

/// The SHA-256 in `certutil -hashfile` (the one line of hex; older Windows put spaces between the bytes) or
/// `sha256sum` (`<hex>  <file>`) output.
fn hash_in(out: &str) -> Option<String> {
    let hex = |l: &str| l.len() == 64 && l.bytes().all(|b| b.is_ascii_hexdigit());
    out.lines()
        .map(|l| l.replace(' ', "").to_ascii_lowercase())
        .find(|l| hex(l))
        .or_else(|| out.split_whitespace().next().filter(|t| hex(t)).map(str::to_ascii_lowercase))
}

fn sha256(path: &Path) -> Result<String, String> {
    let mut c = if cfg!(windows) { git::cmd("certutil") } else { git::cmd("sha256sum") };
    if cfg!(windows) {
        c.arg("-hashfile").arg(path).arg("SHA256");
    } else {
        c.arg(path);
    }
    let out = c.output().map_err(|e| format!("hashing the download: {e}"))?;
    hash_in(&String::from_utf8_lossy(&out.stdout)).ok_or_else(|| "no hash for the download".into())
}

fn temp_dir() -> PathBuf {
    std::env::temp_dir().join("dirigent-update")
}

/// Downloads `v`'s update and SHA256SUMS into a temp folder and checks the hash. The sums come from the same
/// release: this proves the download is whole, not who built it.
pub fn download(v: Version) -> Result<PathBuf, String> {
    let dir = temp_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let name = asset_name(v);
    let url = |file: &str| format!("{}/releases/download/v{}/{file}", base(), show(v));
    let fetch = |file: &str| -> Result<PathBuf, String> {
        let to = dir.join(file);
        let out = curl()
            .args(["--location", "--output"])
            .arg(&to)
            .arg(url(file))
            .output()
            .map_err(|e| format!("curl: {e}"))?;
        if out.status.success() {
            Ok(to)
        } else {
            Err(format!("downloading {file} failed: {}", String::from_utf8_lossy(&out.stderr).trim()))
        }
    };
    let sums = std::fs::read_to_string(fetch("SHA256SUMS")?).map_err(|e| e.to_string())?;
    let want = sum_for(&sums, &name).ok_or_else(|| format!("{name} isn't in the release's SHA256SUMS"))?;
    let file = fetch(&name)?;
    if sha256(&file)? != want {
        let _ = std::fs::remove_file(&file);
        return Err(format!("{name}: the hash doesn't match SHA256SUMS (a broken download?)"));
    }
    Ok(file)
}

/// Installs the checked download and arranges the restart; quit right after.
/// Windows: starts the installer silently. It closes every Dirigent running from the install folder (this one too),
/// replaces the files and starts the new version (`/UPDATE=1`, packaging/windows/dirigent.iss).
pub fn install(file: &Path) -> Result<(), String> {
    if cfg!(windows) {
        return std::process::Command::new(file)
            .args(["/SILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/CLOSEAPPLICATIONS", "/UPDATE=1"])
            .spawn()
            .map(drop)
            .map_err(|e| format!("starting the installer: {e}"));
    }
    install_tarball(file)
}

/// Linux: unpacks the tarball and runs its `install.sh --prebuilt` (it replaces the binaries by rename: this
/// process keeps running its old copy), then leaves a shell that starts the new app once this one has exited (a new
/// instance started earlier would hand its window over to this one, which is about to quit).
#[cfg(unix)]
fn install_tarball(tarball: &Path) -> Result<(), String> {
    use std::os::unix::process::CommandExt as _;
    let dir = temp_dir().join("unpacked");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let run = |c: &mut std::process::Command, what: &str| -> Result<(), String> {
        let out = c.output().map_err(|e| format!("{what}: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            let err = String::from_utf8_lossy(&out.stderr);
            Err(format!("{what} failed: {}", err.trim().lines().last().unwrap_or("no output")))
        }
    };
    run(git::cmd("tar").arg("-xzf").arg(tarball).arg("-C").arg(&dir), "unpacking")?;
    let top = std::fs::read_dir(&dir)
        .map_err(|e| e.to_string())?
        .flatten()
        .map(|e| e.path())
        .find(|p| p.join("install.sh").is_file())
        .ok_or("no install.sh in the release tarball")?;
    run(git::cmd("bash").arg(top.join("install.sh")).arg("--prebuilt"), "install.sh --prebuilt")?;
    let home = std::env::home_dir().ok_or("no home directory")?;
    std::process::Command::new("/bin/sh")
        .args(["-c", r#"while kill -0 "$1" 2>/dev/null; do sleep 0.2; done; exec "$2""#, "sh"])
        .arg(std::process::id().to_string())
        .arg(crate::cli::local_exe(&home))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()
        .map(drop)
        .map_err(|e| format!("scheduling the restart: {e}"))
}

#[cfg(not(unix))]
fn install_tarball(_: &Path) -> Result<(), String> {
    Err("no tarball install here".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        // github.com/jakuubkoo/Dirigent/releases/latest, 2026-12-17: `302`, this Location.
        assert_eq!(from_redirect("https://github.com/jakuubkoo/Dirigent/releases/tag/v0.4.0\n"), Some((0, 4, 0)));
        assert_eq!(from_redirect("https://github.com/jakuubkoo/Dirigent/releases/tag/v0.10.2"), Some((0, 10, 2)));
        // No release yet (curl prints nothing), a prerelease tag, junk.
        assert_eq!(from_redirect(""), None);
        assert_eq!(from_redirect("https://github.com/x/releases/tag/v1.0.0-rc.1"), None);
        assert_eq!(from_redirect("https://github.com/x/releases"), None);
        assert_eq!(parse("1.2"), None);
        assert_eq!(parse("1.2.3.4"), None);
        assert!((0, 10, 0) > (0, 9, 9), "numeric, not text");
        assert_eq!(show(current()), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn hashes() {
        let h = "a".repeat(64);
        let sums = format!(
            "{h}  dirigent-0.5.0-x86_64-windows.zip\n{}  dirigent-0.5.0-x86_64-windows-setup.exe\n",
            "B".repeat(64)
        );
        assert_eq!(sum_for(&sums, "dirigent-0.5.0-x86_64-windows-setup.exe"), Some("b".repeat(64)));
        assert_eq!(sum_for(&sums, "dirigent-0.5.0-x86_64-windows.zip"), Some(h.clone()));
        assert_eq!(sum_for(&sums, "other"), None);
        // certutil, Windows 11 and older (spaced bytes).
        let new = format!("SHA256 hash of C:\\x.exe:\n{h}\nCertUtil: -hashfile command completed successfully.\n");
        assert_eq!(hash_in(&new), Some(h.clone()));
        let spaced = h.as_bytes().chunks(2).map(|c| std::str::from_utf8(c).unwrap()).collect::<Vec<_>>().join(" ");
        assert_eq!(hash_in(&format!("SHA256 hash of file x:\r\n{spaced}\r\nCertUtil: done\r\n")), Some(h.clone()));
        // sha256sum (Linux).
        assert_eq!(hash_in(&format!("{}  /tmp/dirigent-update/x.tar.gz\n", h.to_ascii_uppercase())), Some(h));
    }
}
