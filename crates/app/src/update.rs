//! Update check: the newest release's version from github.com's `releases/latest` redirect (no API call, no rate
//! limit; drafts and prereleases are never "latest"), through the system curl (`curl.exe` ships with Windows 10+).
//! Windows, run from where the installer puts it: download that release's installer and SHA256SUMS, check the hash
//! and run it silently (it closes Dirigent and starts the new version). Elsewhere: a link to the release.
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

fn curl() -> std::process::Command {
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

/// Windows: this exe is the installer's (`%LOCALAPPDATA%\Programs\Dirigent`), so the installer can replace it. A zip
/// unpacked anywhere else, and every other platform, only gets the link.
pub fn self_updates() -> bool {
    cfg!(windows)
        && std::env::var_os("LOCALAPPDATA").zip(std::env::current_exe().ok()).is_some_and(|(local, exe)| {
            let dir = Path::new(&local).join("Programs").join("Dirigent");
            exe.parent().is_some_and(|p| p.to_string_lossy().eq_ignore_ascii_case(&dir.to_string_lossy()))
        })
}

/// The installer's file name in a release (release.yml, packaging/windows/dirigent.iss).
fn setup_name(v: Version) -> String {
    format!("dirigent-{}-x86_64-windows-setup.exe", show(v))
}

/// `name`'s hash in a SHA256SUMS file (`<hex>  <name>`, `*<name>` in binary mode).
fn sum_for(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|l| {
        let (hash, file) = l.split_once(char::is_whitespace)?;
        (file.trim_start().trim_start_matches('*') == name && hash.len() == 64).then(|| hash.to_ascii_lowercase())
    })
}

/// `certutil -hashfile` output: the hash is the one line of hex (older Windows put spaces between the bytes).
fn certutil_hash(out: &str) -> Option<String> {
    out.lines()
        .map(|l| l.replace(' ', "").to_ascii_lowercase())
        .find(|l| l.len() == 64 && l.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Downloads `v`'s installer and SHA256SUMS into a temp folder and checks the hash. The sums come from the same
/// release: this proves the download is whole, not who built it.
pub fn download(v: Version) -> Result<PathBuf, String> {
    let dir = std::env::temp_dir().join("dirigent-update");
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let name = setup_name(v);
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
    let setup = fetch(&name)?;
    let out = git::cmd("certutil").arg("-hashfile").arg(&setup).arg("SHA256").output().map_err(|e| e.to_string())?;
    let got = certutil_hash(&String::from_utf8_lossy(&out.stdout)).ok_or("certutil gave no hash")?;
    if got != want {
        let _ = std::fs::remove_file(&setup);
        return Err(format!("{name}: the hash doesn't match SHA256SUMS (a broken download?)"));
    }
    Ok(setup)
}

/// Starts the installer silently: it closes every Dirigent running from the install folder (this one too), replaces
/// the files and starts the new version (`/UPDATE=1`, packaging/windows/dirigent.iss). Quit right after.
pub fn run_installer(setup: &Path) -> Result<(), String> {
    std::process::Command::new(setup)
        .args(["/SILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/CLOSEAPPLICATIONS", "/UPDATE=1"])
        .spawn()
        .map(drop)
        .map_err(|e| format!("starting the installer: {e}"))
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
        assert_eq!(sum_for(&sums, &setup_name((0, 5, 0))), Some("b".repeat(64)));
        assert_eq!(sum_for(&sums, "dirigent-0.5.0-x86_64-windows.zip"), Some(h.clone()));
        assert_eq!(sum_for(&sums, "other"), None);
        // certutil, Windows 11 and older (spaced bytes).
        let new = format!("SHA256 hash of C:\\x.exe:\n{h}\nCertUtil: -hashfile command completed successfully.\n");
        assert_eq!(certutil_hash(&new), Some(h.clone()));
        let spaced = h.as_bytes().chunks(2).map(|c| std::str::from_utf8(c).unwrap()).collect::<Vec<_>>().join(" ");
        assert_eq!(certutil_hash(&format!("SHA256 hash of file x:\r\n{spaced}\r\nCertUtil: done\r\n")), Some(h));
    }
}
