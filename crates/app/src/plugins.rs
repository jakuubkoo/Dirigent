//! Plugins: folders in `plugins/` next to settings.json, each with a `dirigent-plugin.json`. A plugin adds themes
//! (theme JSON files, as in `themes/`), file icons (SVGs by extension or file name), commands (a shell command line,
//! any language, run from the Command Center), hooks (command lines run on a session's events) and prompts (text
//! typed into Claude). Each can be switched off in
//! Settings → Plugins (`plugins.disabled`); one with commands, hooks or prompts runs nothing until trusted
//! (`plugins.trusted`: a SHA-256 of its files, checked again before each run, so a changed plugin asks again).
//! Blocking IO: call off the UI thread.
//!
//! ```json
//! { "id": "acme.dusk", "name": "Dusk", "version": "1.0.0", "description": "A dusky theme and icons",
//!   "themes": ["themes/dusk.json"], "icons": { "rs": "icons/rust.svg", "Dockerfile": "icons/docker.svg" },
//!   "commands": [{ "title": "Run the tests", "run": "cargo test", "terminal": true }],
//!   "prompts": [{ "title": "Review my changes", "text": "Review the uncommitted changes for bugs." }] }
//! ```

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use serde::Deserialize;

/// The manifest's file name.
pub const MANIFEST: &str = "dirigent-plugin.json";

#[derive(Deserialize, Default)]
#[serde(default)]
struct Manifest {
    id: String,
    name: String,
    version: String,
    description: String,
    themes: Vec<String>,
    icons: HashMap<String, String>,
    commands: Vec<Command>,
    prompts: Vec<Prompt>,
    hooks: Vec<Hook>,
    status: Vec<Status>,
    /// Pictures for its card: a square icon (SVG or PNG) and screenshots (PNG or JPEG).
    icon: String,
    screenshots: Vec<String>,
}

/// A status bar item: `run` (a command line, as a command runs) in the active session, again every `every` seconds
/// (at least 10) and when another session becomes active; the bar shows `<title>: <its first output line>`.
#[derive(Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Status {
    pub title: String,
    pub run: String,
    pub run_windows: String,
    pub every: u64,
}

impl Status {
    pub fn line(&self, t: &Target) -> &str {
        pick(t, &self.run, &self.run_windows)
    }

    pub fn every(&self) -> std::time::Duration {
        std::time::Duration::from_secs(if self.every == 0 { 60 } else { self.every.max(10) })
    }
}

/// The events a hook runs on.
pub const EVENTS: [&str; 3] = ["session_new", "claude_done", "claude_needs_you"];

/// A command line run in the background when `on` happens in a session (one of `EVENTS`), as a command runs: in that
/// session's directory and shell. `DIRIGENT_EVENT`, `DIRIGENT_SESSION` (its name) and `DIRIGENT_NOTE` (Claude's
/// message, when it has one) say what happened.
#[derive(Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Hook {
    pub on: String,
    pub run: String,
    pub run_windows: String,
}

impl Hook {
    pub fn line(&self, t: &Target) -> &str {
        pick(t, &self.run, &self.run_windows)
    }
}

fn pick<'a>(t: &Target, run: &'a str, run_windows: &'a str) -> &'a str {
    if matches!(t, Target::PowerShell) && !run_windows.trim().is_empty() { run_windows } else { run }
}

/// A plugin command: a command line run where the active session's shell runs, in its directory: `sh` on Linux and
/// in a WSL session, PowerShell for a Windows session (`run_windows` when given). `DIRIGENT_PLUGIN_DIR` and
/// `DIRIGENT_CWD` hold the plugin's folder and that directory (as the shell sees them).
#[derive(Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Command {
    pub title: String,
    pub run: String,
    pub run_windows: String,
    /// In a new terminal of the session (its output stays there); otherwise in the background, its first output
    /// line shown in the status bar.
    pub terminal: bool,
}

/// Text typed into the active session's terminal (Claude's prompt), not sent: you read it and press Enter.
#[derive(Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Prompt {
    pub title: String,
    pub text: String,
}

impl Command {
    /// The line for a target.
    pub fn line(&self, t: &Target) -> &str {
        pick(t, &self.run, &self.run_windows)
    }
}

/// Where a command runs: as the session's shell does.
#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Posix,
    PowerShell,
    /// Inside this distro, in this Linux directory.
    Wsl {
        distro: String,
        linux: String,
    },
}

/// A process to start: program, args, env, working directory. The line goes in `DIRIGENT_RUN` and the shell
/// evaluates it, so nothing is spliced into the command (paths with quotes or `$` stay data).
pub struct Launch {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: PathBuf,
}

impl Launch {
    /// One more variable (it crosses into WSL too).
    pub fn with(mut self, k: &str, v: &str) -> Self {
        if let Some((_, names)) = self.env.iter_mut().find(|(n, _)| n == "WSLENV") {
            names.push(':');
            names.push_str(k);
        }
        self.env.push((k.to_string(), v.to_string()));
        self
    }
}

/// `line` for `target` in `cwd` (a Windows path for a WSL target: the process starts in `plugin` then). `terminal`:
/// after the line the shell stays, interactive (its output stays readable), instead of ending.
pub fn launch(target: &Target, line: &str, plugin: &Path, cwd: &Path, terminal: bool) -> Launch {
    let sh = if terminal { r#"eval "$DIRIGENT_RUN"; exec "${SHELL:-sh}""# } else { r#"eval "$DIRIGENT_RUN""# };
    let mut env = vec![("DIRIGENT_RUN".to_string(), line.to_string())];
    let s = |x: &str| x.to_string();
    match target {
        Target::Posix => {
            env.push((s("DIRIGENT_PLUGIN_DIR"), plugin.to_string_lossy().into_owned()));
            env.push((s("DIRIGENT_CWD"), cwd.to_string_lossy().into_owned()));
            Launch { program: s("sh"), args: vec![s("-c"), s(sh)], env, cwd: cwd.to_path_buf() }
        }
        Target::PowerShell => {
            env.push((s("DIRIGENT_PLUGIN_DIR"), plugin.to_string_lossy().into_owned()));
            env.push((s("DIRIGENT_CWD"), cwd.to_string_lossy().into_owned()));
            let mut args = vec![s("-NoProfile")];
            if terminal {
                args.push(s("-NoExit"));
            } else {
                args.push(s("-NonInteractive"));
            }
            args.extend([s("-Command"), s("Invoke-Expression $env:DIRIGENT_RUN")]);
            Launch { program: s("powershell.exe"), args, env, cwd: cwd.to_path_buf() }
        }
        Target::Wsl { distro, linux } => {
            env.push((s("DIRIGENT_PLUGIN_DIR"), plugin.to_string_lossy().into_owned()));
            env.push((s("DIRIGENT_CWD"), linux.clone()));
            // `/p`: WSL turns the Windows path into its own (/mnt/c/…).
            env.push((s("WSLENV"), s("DIRIGENT_RUN:DIRIGENT_CWD:DIRIGENT_PLUGIN_DIR/p")));
            let args = [s("-d"), distro.clone(), s("--cd"), linux.clone(), s("-e"), s("sh"), s("-c"), s(sh)];
            Launch { program: s("wsl.exe"), args: args.to_vec(), env, cwd: plugin.to_path_buf() }
        }
    }
}

/// Runs `l` in the background (no window): the first line it printed, or what went wrong. Blocking.
pub fn run(l: &Launch) -> Result<String, String> {
    let mut c = git::cmd(&l.program);
    c.args(&l.args).current_dir(&l.cwd).stdin(std::process::Stdio::null()).env_remove("WSL_UTF8");
    for (k, v) in &l.env {
        c.env(k, v);
    }
    let out = c.output().map_err(|e| format!("{}: {e}", l.program))?;
    let first = |b: &[u8]| {
        String::from_utf8_lossy(b).lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default().to_string()
    };
    if out.status.success() {
        Ok(first(&out.stdout))
    } else {
        let why = first(&out.stderr);
        Err(if why.is_empty() { format!("exited with {}", out.status) } else { why })
    }
}

/// A prompt's text as typed: control characters (ESC included) dropped, line breaks kept.
pub fn prompt_text(text: &str) -> String {
    text.chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\t')).collect()
}

/// One installed plugin, as read.
#[derive(Clone)]
pub struct Plugin {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    /// Its themes; a theme's id is `<plugin id>/<file name without .json>`.
    pub themes: Vec<crate::theme::User>,
    /// Lowercase extension or file name → the SVG's path.
    pub icons: HashMap<String, PathBuf>,
    pub commands: Vec<Command>,
    pub prompts: Vec<Prompt>,
    pub hooks: Vec<Hook>,
    pub status: Vec<Status>,
    pub icon: Option<PathBuf>,
    pub screenshots: Vec<PathBuf>,
    /// Its folder.
    pub dir: PathBuf,
    /// When it runs anything (commands, hooks, prompts): its files' fingerprint as read, else empty. Running checks a
    /// fresh one; this one is for showing whether it is trusted.
    pub fingerprint: String,

    /// What was wrong (unreadable manifest, missing files).
    pub notes: Vec<String>,
}

/// `plugins/` next to settings.json.
pub fn dir(settings_path: &Path) -> PathBuf {
    settings_path.parent().unwrap_or(Path::new(".")).join("plugins")
}

/// Every folder in `dir` with a manifest, sorted by name. A broken one is still listed, with its notes.
pub fn load(dir: &Path) -> Vec<Plugin> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out: Vec<Plugin> =
        entries.flatten().map(|e| e.path()).filter(|p| p.join(MANIFEST).is_file()).map(|p| read(&p)).collect();
    out.sort_by_key(|p| p.name.to_lowercase());
    out
}

fn read(dir: &Path) -> Plugin {
    let folder = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut notes = Vec::new();
    let m: Manifest = match std::fs::read_to_string(dir.join(MANIFEST)).map(|t| serde_json::from_str(&t)) {
        Ok(Ok(m)) => m,
        Ok(Err(e)) => {
            notes.push(format!("{MANIFEST}: {e}"));
            Manifest::default()
        }
        Err(e) => {
            notes.push(format!("{MANIFEST}: {e}"));
            Manifest::default()
        }
    };
    let id = if m.id.trim().is_empty() { folder.clone() } else { m.id.trim().to_string() };
    let themes = m
        .themes
        .iter()
        .filter_map(|rel| {
            let p = dir.join(rel);
            let stem = p.file_stem()?.to_string_lossy().into_owned();
            let text = match std::fs::read_to_string(&p) {
                Ok(t) => t,
                Err(e) => {
                    notes.push(format!("{rel}: {e}"));
                    return None;
                }
            };
            let tid = format!("{id}/{stem}");
            let (theme, n) = crate::theme::parse_user(&tid, &text);
            // Its notes name `themes/<id>.json`: here the file is the plugin's.
            notes.extend(n.into_iter().map(|n| n.replace(&format!("themes/{tid}.json"), rel)));
            Some(crate::theme::User { id: tid, theme: Box::leak(Box::new(theme)), notes: Vec::new() })
        })
        .collect();
    let icons = m
        .icons
        .iter()
        .filter_map(|(k, rel)| {
            let p = dir.join(rel);
            if !p.is_file() {
                notes.push(format!("icon {k}: no file {rel}"));
                return None;
            }
            Some((k.to_lowercase(), p))
        })
        .collect();
    let commands: Vec<Command> =
        m.commands.into_iter().filter(|c| !c.title.trim().is_empty() && !c.run.trim().is_empty()).collect();
    let prompts: Vec<Prompt> =
        m.prompts.into_iter().filter(|p| !p.title.trim().is_empty() && !p.text.trim().is_empty()).collect();
    let mut hooks = Vec::new();
    for h in m.hooks {
        if !EVENTS.contains(&h.on.as_str()) {
            notes.push(format!("hook on {:?}: not an event (one of {})", h.on, EVENTS.join(", ")));
        } else if !h.run.trim().is_empty() {
            hooks.push(h);
        }
    }
    let status: Vec<Status> =
        m.status.into_iter().filter(|s| !s.title.trim().is_empty() && !s.run.trim().is_empty()).collect();
    let mut picture = |rel: &str| {
        let p = dir.join(rel);
        let ok = plain(rel) && p.is_file();
        if !ok {
            notes.push(format!("picture {rel}: no such file in the plugin"));
        }
        ok.then_some(p)
    };
    let icon = (!m.icon.trim().is_empty()).then(|| picture(&m.icon)).flatten();
    let screenshots = m.screenshots.iter().filter_map(|rel| picture(rel)).collect();
    let runs = !(commands.is_empty() && prompts.is_empty() && hooks.is_empty() && status.is_empty());
    Plugin {
        name: if m.name.trim().is_empty() { id.clone() } else { m.name },
        id,
        version: m.version,
        description: m.description,
        themes,
        icons,
        commands,
        prompts,
        hooks,
        status,
        icon,
        screenshots,
        fingerprint: if runs { fingerprint(dir) } else { String::new() },
        dir: dir.to_path_buf(),
        notes,
    }
}

/// SHA-256 over every file's path and bytes (sorted, each length-prefixed; `.git` left out): any change to what the
/// plugin runs changes it.
pub fn fingerprint(dir: &Path) -> String {
    use sha2::{Digest, Sha256};
    fn walk(root: &Path, at: &Path, out: &mut Vec<(String, PathBuf)>) {
        let Ok(rd) = std::fs::read_dir(at) else { return };
        for e in rd.flatten() {
            let p = e.path();
            if e.file_name() == ".git" {
                continue;
            }
            if p.is_dir() {
                walk(root, &p, out);
            } else if let Ok(rel) = p.strip_prefix(root) {
                out.push((rel.to_string_lossy().replace('\\', "/"), p));
            }
        }
    }
    let mut files = Vec::new();
    walk(dir, dir, &mut files);
    files.sort();
    let mut h = Sha256::new();
    for (rel, p) in files {
        let bytes = std::fs::read(p).unwrap_or_default();
        h.update((rel.len() as u64).to_le_bytes());
        h.update(rel.as_bytes());
        h.update((bytes.len() as u64).to_le_bytes());
        h.update(&bytes);
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// `user` (the `themes/` folder's) followed by the enabled plugins' themes.
pub fn themes(user: &[crate::theme::User], plugins: &[Plugin], disabled: &[String]) -> Vec<crate::theme::User> {
    let on = plugins.iter().filter(|p| !disabled.contains(&p.id));
    user.iter().cloned().chain(on.flat_map(|p| p.themes.iter().cloned())).collect()
}

/// The live file icons of the enabled plugins (an earlier plugin wins a clash).
static ICONS: RwLock<Option<Arc<HashMap<String, PathBuf>>>> = RwLock::new(None);

pub fn set_icons(plugins: &[Plugin], disabled: &[String]) {
    let mut all = HashMap::new();
    for p in plugins.iter().filter(|p| !disabled.contains(&p.id)) {
        for (k, v) in &p.icons {
            all.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
    *ICONS.write().unwrap() = (!all.is_empty()).then(|| Arc::new(all));
}

/// A plugin's SVG for a file name: by the whole name first (`Dockerfile`, `Cargo.toml`), then by what follows the
/// last dot (`rs`; `gitignore` for `.gitignore`).
pub fn icon(name: &str) -> Option<PathBuf> {
    let map = ICONS.read().unwrap().clone()?;
    let lower = name.to_lowercase();
    map.get(&lower).or_else(|| map.get(lower.rsplit_once('.')?.1)).cloned()
}

/// `git clone --depth 1 <url>` into `dir/<repo name>`; the folder's name, or git's error.
pub fn install(dir: &Path, url: &str) -> Result<String, String> {
    let url = url.trim();
    let name = url.trim_end_matches('/').trim_end_matches(".git").rsplit(['/', ':']).next().unwrap_or_default();
    if name.is_empty() || name.starts_with('.') || url.starts_with('-') {
        return Err("Needs a git URL, such as https://github.com/you/dirigent-dusk".into());
    }
    let to = dir.join(name);
    if to.exists() {
        return Err(format!("plugins/{name} already exists"));
    }
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let out =
        git::cmd("git").args(["clone", "--depth", "1", "--", url]).arg(&to).output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        let _ = std::fs::remove_dir_all(&to);
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    if !to.join(MANIFEST).is_file() {
        return Err(format!("Cloned into plugins/{name}, but it has no {MANIFEST}"));
    }
    Ok(name.to_string())
}

/// Where the catalog's pictures are kept: `plugins/.catalog/` (not a plugin: no manifest).
pub fn catalog_cache(plugins: &Path) -> PathBuf {
    plugins.join(".catalog")
}

/// The website's catalog (built by `scripts/build-plugin-site.py`); `DIRIGENT_PLUGIN_CATALOG` points elsewhere (a
/// `file://` URL for a local build).
pub fn catalog_url() -> String {
    std::env::var("DIRIGENT_PLUGIN_CATALOG")
        .unwrap_or_else(|_| "https://jakuubkoo.github.io/Dirigent/plugins/catalog.json".into())
}

/// A plugin the catalog offers.
#[derive(Deserialize, Clone)]
pub struct Entry {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub description: String,
    /// Its folder in `plugins/`.
    pub folder: String,
    /// Its bundle, relative to the catalog.
    pub bundle: String,
    #[serde(default)]
    pub themes: Vec<String>,
    #[serde(default)]
    pub icons: usize,
    /// Its commands' and prompts' titles, its hooks' events.
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub hooks: Vec<String>,
    #[serde(default)]
    pub status: Vec<String>,
    #[serde(default)]
    pub prompts: Vec<String>,
    /// Its pictures, relative to the catalog (as `bundle`): downloaded into the cache with the catalog.
    #[serde(default)]
    pub icon: String,
    #[serde(default)]
    pub screenshots: Vec<String>,
    /// Some of its file icons.
    #[serde(default)]
    pub preview: Vec<String>,
}

impl Entry {
    fn pictures(&self) -> impl Iterator<Item = &String> {
        std::iter::once(&self.icon).filter(|i| !i.is_empty()).chain(&self.screenshots).chain(&self.preview)
    }

    /// Where `rel` (one of its pictures) is cached, by version: an update brings new ones.
    pub fn cached(&self, cache: &Path, rel: &str) -> Option<PathBuf> {
        if !plain(rel) || !(self.version.is_empty() || plain(&self.version)) {
            return None;
        }
        let p = cache.join(&self.folder).join(&self.version).join(rel);
        p.is_file().then_some(p)
    }
}

#[derive(Deserialize)]
struct Catalog {
    plugins: Vec<Entry>,
}

/// A plugin as the website serves it: its files by path in its folder, as text or (pictures) base64.
#[derive(Deserialize)]
struct Bundle {
    files: HashMap<String, String>,
    #[serde(default)]
    binary: HashMap<String, String>,
}

fn get(url: &str) -> Result<Vec<u8>, String> {
    let out = crate::update::curl().arg("--compressed").arg(url).output().map_err(|e| format!("curl: {e}"))?;
    if out.status.success() { Ok(out.stdout) } else { Err(String::from_utf8_lossy(&out.stderr).trim().to_string()) }
}

/// The catalog's plugins, their pictures downloaded into `cache` (those not there yet). Blocking (curl): off the UI
/// thread. A picture that fails to download is left out.
pub fn fetch_catalog(cache: &Path) -> Result<Vec<Entry>, String> {
    let url = catalog_url();
    let body = get(&url)?;
    let entries =
        serde_json::from_slice::<Catalog>(&body).map(|c| c.plugins).map_err(|e| format!("catalog.json: {e}"))?;
    let base = url.rsplit_once('/').map_or("", |(b, _)| b);
    let mut c = crate::update::curl();
    let mut any = false;
    for e in &entries {
        if !plain(&e.folder) || e.folder.contains(['/', '\\']) || !(e.version.is_empty() || plain(&e.version)) {
            continue;
        }
        for rel in e.pictures().filter(|r| plain(r)) {
            let to = cache.join(&e.folder).join(&e.version).join(rel);
            if !to.is_file() {
                c.arg("--create-dirs").arg("-o").arg(to).arg(format!("{base}/{rel}"));
                any = true;
            }
        }
    }
    if any {
        let _ = c.output();
    }
    Ok(entries)
}

/// Downloads `e`'s bundle into `dir/<folder>`, replacing an older version of the same plugin. Blocking.
pub fn install_entry(dir: &Path, e: &Entry) -> Result<String, String> {
    let url = catalog_url();
    let base = url.rsplit_once('/').map_or("", |(b, _)| b);
    let bundle: Bundle =
        serde_json::from_slice(&get(&format!("{base}/{}", e.bundle))?).map_err(|err| format!("{}: {err}", e.bundle))?;
    let mut files: HashMap<String, Vec<u8>> = bundle.files.into_iter().map(|(k, v)| (k, v.into_bytes())).collect();
    for (k, v) in bundle.binary {
        use base64::Engine as _;
        let bytes =
            base64::engine::general_purpose::STANDARD.decode(v.as_bytes()).map_err(|err| format!("{k}: {err}"))?;
        files.insert(k, bytes);
    }
    write_bundle(dir, &e.folder, &e.id, &files)?;
    Ok(e.folder.clone())
}

/// One plain name or relative path inside the plugin: no `..`, no root, no drive.
fn plain(rel: &str) -> bool {
    !rel.is_empty() && Path::new(rel).components().all(|c| matches!(c, std::path::Component::Normal(_)))
}

fn write_bundle(dir: &Path, folder: &str, id: &str, files: &HashMap<String, Vec<u8>>) -> Result<(), String> {
    if !plain(folder) || folder.contains(['/', '\\']) || folder.starts_with('.') {
        return Err(format!("odd folder name {folder:?}"));
    }
    if let Some(bad) = files.keys().find(|k| !plain(k)) {
        return Err(format!("odd file path {bad:?}"));
    }
    if !files.contains_key(MANIFEST) {
        return Err(format!("the bundle has no {MANIFEST}"));
    }
    let to = dir.join(folder);
    if to.join(MANIFEST).is_file() && read(&to).id != id {
        return Err(format!("plugins/{folder} holds another plugin: rename it first"));
    }
    // Written beside it, then swapped in: a failed download leaves the old version whole.
    let tmp = dir.join(format!(".{folder}.new"));
    let _ = std::fs::remove_dir_all(&tmp);
    for (rel, text) in files {
        let p = tmp.join(rel);
        std::fs::create_dir_all(p.parent().unwrap_or(&tmp)).map_err(|e| e.to_string())?;
        std::fs::write(&p, text).map_err(|e| format!("{rel}: {e}"))?;
    }
    if to.exists() {
        std::fs::remove_dir_all(&to).map_err(|e| format!("plugins/{folder}: {e}"))?;
    }
    std::fs::rename(&tmp, &to).map_err(|e| format!("plugins/{folder}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_themes_icons_and_notes() {
        let d = std::env::temp_dir().join(format!("dirigent-plugins-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let p = d.join("dusk");
        std::fs::create_dir_all(p.join("icons")).unwrap();
        std::fs::write(p.join("dusk.json"), r##"{"accent": "#ff8800"}"##).unwrap();
        std::fs::write(p.join("icons/rust.svg"), "<svg/>").unwrap();
        std::fs::write(
            p.join(MANIFEST),
            r#"{"id": "acme.dusk", "name": "Dusk", "themes": ["dusk.json", "gone.json"],
                "icons": {"RS": "icons/rust.svg", "Dockerfile": "icons/none.svg"}}"#,
        )
        .unwrap();
        std::fs::create_dir_all(d.join("broken")).unwrap();
        std::fs::write(d.join("broken").join(MANIFEST), "{oops").unwrap();
        std::fs::create_dir_all(d.join("not-a-plugin")).unwrap();

        let all = load(&d);
        assert_eq!(all.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["broken", "acme.dusk"]);
        let dusk = &all[1];
        assert_eq!(dusk.themes.len(), 1);
        assert_eq!(dusk.themes[0].id, "acme.dusk/dusk");
        assert_eq!(dusk.themes[0].theme.accent, gpui::Rgba::try_from("#ff8800").unwrap());
        assert_eq!(dusk.icons.keys().collect::<Vec<_>>(), ["rs"]);
        // dusk.json's missing tokens (by its own name), gone.json, none.svg.
        assert_eq!(dusk.notes.len(), 3, "{:?}", dusk.notes);
        assert!(dusk.notes[0].starts_with("dusk.json: "), "{}", dusk.notes[0]);
        assert_eq!(all[0].notes.len(), 1);

        assert_eq!(themes(&[], &all, &[]).len(), 1);
        assert!(themes(&[], &all, &["acme.dusk".into()]).is_empty());
        set_icons(&all, &[]);
        assert_eq!(icon("main.RS"), Some(p.join("icons/rust.svg")));
        assert_eq!(icon("main.py"), None);
        assert_eq!(icon(".rs"), Some(p.join("icons/rust.svg")), "a dot file: the name after the dot");
        set_icons(&all, &["acme.dusk".into()]);
        assert_eq!(icon("main.rs"), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn bundles_write_inside_their_folder() {
        let d = std::env::temp_dir().join(format!("dirigent-bundles-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let files = |extra: &str| {
            HashMap::from([
                (MANIFEST.to_string(), br#"{"id": "acme.dusk"}"#.to_vec()),
                (extra.to_string(), b"<svg/>".to_vec()),
            ])
        };
        write_bundle(&d, "dusk", "acme.dusk", &files("icons/a.svg")).unwrap();
        assert!(d.join("dusk/icons/a.svg").is_file());
        write_bundle(&d, "dusk", "acme.dusk", &files("icons/b.svg")).unwrap();
        assert!(!d.join("dusk/icons/a.svg").exists(), "an update replaces the folder");
        assert!(d.join("dusk/icons/b.svg").is_file());
        for (folder, rel) in
            [("dusk", "../x.svg"), ("dusk", "/x.svg"), ("..", "a.svg"), ("a/b", "a.svg"), (".x", "a.svg")]
        {
            assert!(write_bundle(&d, folder, "acme.dusk", &files(rel)).is_err(), "{folder} {rel}");
        }
        assert!(!d.join("x.svg").exists());
        assert!(write_bundle(&d, "dusk", "someone.else", &files("a.svg")).is_err(), "another plugin's folder");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn commands_prompts_and_fingerprints() {
        let d = std::env::temp_dir().join(format!("dirigent-plugin-cmds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("run")).unwrap();
        let manifest = r#"{"id": "acme.run",
            "commands": [{"title": "Test", "run": "cargo test", "run_windows": "cargo test --workspace", "terminal": true},
                         {"title": "", "run": "x"}, {"title": "No line", "run": " "}],
            "prompts": [{"title": "Review", "text": "Review it\u001b[201~\nplease"}, {"title": "Empty", "text": ""}],
            "hooks": [{"on": "claude_done", "run": "notify-send done"}, {"on": "lunch", "run": "x"}],
            "status": [{"title": "Branch", "run": "git branch --show-current", "every": 3}, {"title": "", "run": "x"}]}"#;
        std::fs::write(d.join("run").join(MANIFEST), manifest).unwrap();
        let p = read(&d.join("run"));
        assert_eq!(p.commands.len(), 1, "untitled and empty commands are left out");
        assert_eq!(p.prompts.len(), 1);
        assert_eq!(p.hooks.len(), 1);
        assert_eq!(p.status.len(), 1);
        assert_eq!(p.status[0].every(), std::time::Duration::from_secs(10), "at least 10 s");
        assert!(p.notes.iter().any(|n| n.contains("lunch")), "{:?}", p.notes);
        assert_eq!(p.fingerprint.len(), 64, "it runs things: fingerprinted");
        assert_eq!(p.commands[0].line(&Target::Posix), "cargo test");
        assert_eq!(p.commands[0].line(&Target::PowerShell), "cargo test --workspace");
        let wsl = Target::Wsl { distro: "Ubuntu".into(), linux: "/home/x".into() };
        assert_eq!(p.commands[0].line(&wsl), "cargo test", "a WSL session runs the Linux line");
        assert_eq!(prompt_text(&p.prompts[0].text), "Review it[201~\nplease", "ESC can't end the paste");

        let fp = fingerprint(&d.join("run"));
        assert_eq!(fp.len(), 64);
        assert_eq!(fingerprint(&d.join("run")), fp, "stable");
        std::fs::write(d.join("run/tool.sh"), "echo hi").unwrap();
        assert_ne!(fingerprint(&d.join("run")), fp, "a new script changes it");

        // The line goes by env, never into the command.
        let odd = Path::new("/tmp/a $(rm) \"b");
        let l = launch(&Target::Posix, "echo \"$DIRIGENT_CWD\"", Path::new("/p"), odd, false);
        assert_eq!((l.program.as_str(), l.args[0].as_str()), ("sh", "-c"));
        assert!(!l.args.iter().any(|a| a.contains("rm")));
        assert!(l.env.contains(&("DIRIGENT_RUN".into(), "echo \"$DIRIGENT_CWD\"".into())));
        let l = launch(&wsl, "make", Path::new(r"C:\p"), Path::new(r"\\wsl.localhost\Ubuntu\home\x"), true);
        assert_eq!(l.program, "wsl.exe");
        assert_eq!(&l.args[..4], ["-d", "Ubuntu", "--cd", "/home/x"]);
        assert!(l.args.last().unwrap().contains("exec"), "a terminal keeps a shell after the line");
        assert!(l.env.iter().any(|(k, v)| k == "WSLENV" && v.contains("DIRIGENT_PLUGIN_DIR/p")));
        assert!(l.env.contains(&("DIRIGENT_CWD".into(), "/home/x".into())));
        let l = l.with("DIRIGENT_EVENT", "claude_done");
        assert!(l.env.iter().any(|(k, v)| k == "WSLENV" && v.ends_with(":DIRIGENT_EVENT")));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn install_refuses_odd_urls() {
        let d = std::env::temp_dir();
        assert!(install(&d, "").is_err());
        assert!(install(&d, "--upload-pack=x").is_err());
    }
}
