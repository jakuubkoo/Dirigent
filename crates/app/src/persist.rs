//! App state across restarts: `$XDG_STATE_HOME/dirigent/state.json` (versioned, atomic writes).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const VERSION: u32 = 1;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct State {
    pub version: u32,
    pub tabs: Vec<TabState>,
    pub active: usize,
    pub sidebar: SidebarState,
    pub window: Option<WindowState>,
    pub last_dir: Option<PathBuf>,
    /// Collapsed sidebar groups: repo roots, `""` for "Other".
    #[serde(default)]
    pub collapsed_groups: Vec<PathBuf>,
    /// The user's own groups in the Sessions list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<crate::projects::OwnGroup>,
    /// Right-side git panel (added after version 1 shipped: missing in older files).
    #[serde(default)]
    pub git_panel: PanelState,
    /// Remembered projects (added later: missing in older files → seeded from the tabs).
    #[serde(default)]
    pub projects: Option<Vec<crate::projects::Project>>,
    /// The one-time "install gh/glab for PR status" note was shown.
    #[serde(default)]
    pub pr_hint_shown: bool,
    /// Review comments on diff lines, until they are sent or deleted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub comments: Vec<crate::review::Comment>,
    /// Connected to another machine's Dirigent when closed (remote mode): connected again at start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,
    /// The other hosts connected at the same time.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remote_more: Vec<String>,
    /// The other windows that were open; the fields above are the one used last (older builds open only that one).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub windows: Vec<WindowTabs>,
    /// Hosts connected to before, the latest first (Remote: Connect… offers them).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remote_hosts: Vec<String>,
    /// Names given to some of them (Settings → Remote), by host.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub remote_names: std::collections::BTreeMap<String, String>,
    /// Their projects as far as they are remembered here (database connections, SQL history), by host.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub remote_projects: std::collections::BTreeMap<String, crate::projects::Projects>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            version: VERSION,
            tabs: Vec::new(),
            active: 0,
            sidebar: SidebarState { width: 220., open: true, tab: PanelTab::Sessions },
            window: None,
            last_dir: None,
            git_panel: PanelState::default(),
            collapsed_groups: Vec::new(),
            groups: Vec::new(),
            projects: None,
            pr_hint_shown: false,
            comments: Vec::new(),
            remote: None,
            remote_more: Vec::new(),
            windows: Vec::new(),
            remote_hosts: Vec::new(),
            remote_names: Default::default(),
            remote_projects: Default::default(),
        }
    }
}

/// What of `State` each window has for itself.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct WindowTabs {
    pub tabs: Vec<TabState>,
    #[serde(default)]
    pub active: usize,
    pub sidebar: SidebarState,
    #[serde(default)]
    pub git_panel: PanelState,
    #[serde(default)]
    pub window: Option<WindowState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remote_more: Vec<String>,
}

impl State {
    pub fn into_window(self) -> WindowTabs {
        let State { tabs, active, sidebar, git_panel, window, remote, remote_more, .. } = self;
        WindowTabs { tabs, active, sidebar, git_panel, window, remote, remote_more }
    }

    /// This state with `w`'s sessions and layout.
    pub fn with_window(&self, w: WindowTabs) -> State {
        let WindowTabs { tabs, active, sidebar, git_panel, window, remote, remote_more } = w;
        let windows = Vec::new();
        State { tabs, active, sidebar, git_panel, window, remote, remote_more, windows, ..self.clone() }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct TabState {
    /// The name shown (older builds read only this).
    pub name: String,
    /// `name` is one the user set (rename, setup dialog); None = a file from before automatic names.
    #[serde(default)]
    pub custom: Option<bool>,
    /// The automatic name and its source (see `agent::offer`).
    #[serde(default)]
    pub auto: Option<crate::agent::Auto>,
    pub cwd: PathBuf,
    /// Claude Code session id of the last agent that ran in this tab.
    #[serde(default)]
    pub claude_session: Option<String>,
    /// Arguments claude was started with there (filtered again when resuming).
    #[serde(default)]
    pub claude_args: Vec<String>,
    /// Expanded directories of the tab's file tree (absolute paths).
    #[serde(default)]
    pub expanded: Vec<PathBuf>,
    /// Files this tab's agent changed (its Claude session's set).
    #[serde(default)]
    pub changes: Option<crate::changes::Saved>,
    /// Windows: the WSL distro its shell runs in (also after `cd /mnt/c/…`). Never written elsewhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wsl: Option<String>,
    /// How many extra shells (Ctrl+T) the session had: started again in its directory when it is first shown.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub terms: usize,
    /// The own group it was put in (`State::groups`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<u64>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub struct SidebarState {
    /// Still written for older builds; the width now lives in settings.json (`layout.left_width`).
    pub width: f32,
    pub open: bool,
    /// The left dock's shown panel (added later).
    #[serde(default = "sessions")]
    pub tab: PanelTab,
}

fn sessions() -> PanelTab {
    PanelTab::Sessions
}

/// The right dock (was the right panel; its width now lives in settings.json). Fields added later default individually, so older files keep their width/open.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
#[serde(default)]
pub struct PanelState {
    pub width: f32,
    pub open: bool,
    pub tab: PanelTab,
    /// File tree: show gitignored entries (dimmed) or hide them.
    pub show_ignored: bool,
}

impl Default for PanelState {
    fn default() -> Self {
        Self { width: 340., open: true, tab: PanelTab::Changes, show_ignored: true }
    }
}

/// The panel a dock shows (the old right panel's tab names, + `sessions`).
pub use crate::layout::Panel as PanelTab;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum WindowMode {
    Windowed,
    Maximized,
    Fullscreen,
}

/// Smallest window size (logical px) restored or saved; anything smaller was saved while minimized.
pub const MIN_WINDOW: (f32, f32) = (400., 300.);

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub struct WindowState {
    pub mode: WindowMode,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// `DIRIGENT_STATE` (tests/perf runs), else `$XDG_STATE_HOME/dirigent/state.json`, else `~/.local/state/…`
/// (Windows: `%LOCALAPPDATA%\dirigent\state.json`).
pub fn path() -> PathBuf {
    if let Some(p) = std::env::var_os("DIRIGENT_STATE") {
        return p.into();
    }
    state_base().join("dirigent/state.json")
}

/// Where sessions keep terminal history beyond what stays in memory (`terminal.history_on_disk`): next to the state
/// file, so a test instance (`DIRIGENT_STATE`) never touches the real app's files.
pub fn scrollback_dir() -> PathBuf {
    path().with_file_name("scrollback")
}

/// Startup: the files a crashed or killed run left behind. Only names `session::spill` writes (`<pid>-<n>.<0|1>`),
/// never anything else someone keeps there.
pub fn sweep_scrollback() {
    let Ok(entries) = std::fs::read_dir(scrollback_dir()) else { return };
    for e in entries.flatten() {
        let name = e.file_name();
        let ours = name.to_str().and_then(|n| n.rsplit_once('.')).is_some_and(|(stem, ext)| {
            matches!(ext, "0" | "1")
                && stem
                    .split_once('-')
                    .is_some_and(|(a, b)| [a, b].iter().all(|p| !p.is_empty() && p.bytes().all(|c| c.is_ascii_digit())))
        });
        if ours {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

#[cfg(windows)]
fn state_base() -> PathBuf {
    std::env::var_os("LOCALAPPDATA").filter(|p| !p.is_empty()).map(PathBuf::from).unwrap_or_else(std::env::temp_dir)
}

#[cfg(unix)]
fn state_base() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/state"))
}

/// The app was called agent-ide: its state dir moves to the new name on the first start (not for test runs with
/// `DIRIGENT_STATE`). Says what it did on stderr.
pub fn migrate_old_state() {
    if std::env::var_os("DIRIGENT_STATE").is_some() {
        return;
    }
    let base = state_base();
    match migrate(&base.join("agent-ide"), &base.join("dirigent")) {
        Some(Ok(how)) => eprintln!("dirigent: {how} the state from {}", base.join("agent-ide").display()),
        Some(Err(e)) => eprintln!("dirigent: couldn't take over the old agent-ide state: {e}"),
        None => {}
    }
}

/// Moves `old` to `new` when only `old` exists (None: nothing to do). Across filesystems, where a rename can't work,
/// only `state.json` is copied and `old` stays.
pub fn migrate(old: &Path, new: &Path) -> Option<std::io::Result<&'static str>> {
    if !old.is_dir() || new.exists() {
        return None;
    }
    Some(std::fs::rename(old, new).map(|_| "moved").or_else(|_| {
        std::fs::create_dir_all(new)?;
        std::fs::copy(old.join("state.json"), new.join("state.json")).map(|_| "copied")
    }))
}

/// Missing file → defaults. Unreadable, corrupted or unknown-version file → moved aside to `<file>.bad-<unix time>`
/// and defaults; never panics.
pub fn load(path: &Path) -> State {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return State::default(),
        Err(e) => return backup(path, &e.to_string()),
    };
    let parsed = serde_json::from_str::<serde_json::Value>(&text).map_err(|e| e.to_string()).and_then(|v| {
        match v["version"].as_u64() {
            Some(n) if n == VERSION as u64 => serde_json::from_value::<State>(v).map_err(|e| e.to_string()),
            other => Err(format!("unsupported version {other:?}")),
        }
    });
    parsed.unwrap_or_else(|e| backup(path, &e))
}

fn backup(path: &Path, why: &str) -> State {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let mut bad = path.as_os_str().to_owned();
    bad.push(format!(".bad-{secs}"));
    let moved = std::fs::rename(path, &bad).is_ok();
    eprintln!(
        "dirigent: ignoring state file {} ({why}){}; starting fresh",
        path.display(),
        if moved { format!(", kept as {}", PathBuf::from(&bad).display()) } else { String::new() }
    );
    State::default()
}

/// Atomic: write `<file>.tmp`, fsync, rename over the old file. A crash leaves either the old or the new state. Only
/// its owner can read it: typed SQL is in there.
pub fn save(path: &Path, state: &State) -> std::io::Result<()> {
    write_atomic(path, &serde_json::to_vec_pretty(state).map_err(std::io::Error::other)?, true)
}

/// `<file>.tmp`, fsync, rename over `path` (creating its directory). `private`: mode 0600 (on Windows the user's
/// profile already keeps others out).
pub fn write_atomic(path: &Path, bytes: &[u8], private: bool) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let mut f = std::fs::File::create(&tmp)?;
    #[cfg(unix)]
    if private {
        // Before the content: also over a leftover .tmp with other rights.
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    let _ = private;
    f.write_all(bytes)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)
}

/// Whether Claude Code still has a transcript for this session. Blocking IO: call off the UI thread.
pub fn transcript_exists(session_id: &str, wsl: Option<&str>) -> bool {
    transcript_path(session_id, wsl).is_some()
}

/// This session's transcript (`~/.claude/projects/*/<id>.jsonl`, the same cross-project lookup
/// `claude --resume <id>` does). `wsl`: a session of claude inside that WSL distro (its Linux home's `.claude`).
/// Blocking IO: call off the UI thread.
pub fn transcript_path(session_id: &str, wsl: Option<&str>) -> Option<PathBuf> {
    if session_id.is_empty() || !session_id.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        return None;
    }
    let home = match wsl {
        Some(d) => git::wsl::to_windows(d, &git::wsl::home(d)?),
        None => std::env::home_dir().unwrap_or_default(),
    };
    let projects = home.join(".claude").join("projects");
    let dirs = std::fs::read_dir(projects).ok()?;
    dirs.flatten().map(|d| d.path().join(format!("{session_id}.jsonl"))).find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_state_dir_moves_once() {
        let d = std::env::temp_dir().join(format!("dirigent-migrate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let (old, new) = (d.join("agent-ide"), d.join("dirigent"));
        assert!(migrate(&old, &new).is_none(), "nothing to move");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("state.json"), "{}").unwrap();
        assert_eq!(migrate(&old, &new).unwrap().unwrap(), "moved");
        assert!(!old.exists() && new.join("state.json").exists());
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("state.json"), "old").unwrap();
        assert!(migrate(&old, &new).is_none(), "the new one exists: untouched");
        assert_eq!(std::fs::read_to_string(new.join("state.json")).unwrap(), "{}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn only_the_owner_reads_the_state() {
        use std::os::unix::fs::PermissionsExt;
        let p = tmp("mode");
        std::fs::write(&p, "{}").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        save(&p, &State::default()).unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        let _ = std::fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn projects_missing_in_old_files_and_round_trip() {
        let old =
            r#"{"version":1,"tabs":[],"active":0,"sidebar":{"width":220.0,"open":true},"window":null,"last_dir":null}"#;
        let st: State = serde_json::from_str(old).unwrap();
        assert_eq!(st.projects, None, "None = seed from the tabs on first load");
        let mut st = st;
        st.projects = Some(vec![crate::projects::Project {
            root: "/p".into(),
            pinned: true,
            auto_claude: true,
            claude_args: vec!["--model".into(), "opus".into()],
            ..Default::default()
        }]);
        let back: State = serde_json::from_str(&serde_json::to_string(&st).unwrap()).unwrap();
        assert_eq!(back, st);
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("dirigent-persist-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.join("state.json")
    }

    fn sample() -> State {
        State {
            tabs: vec![TabState {
                name: "api".into(),
                custom: Some(false),
                auto: Some(crate::agent::Auto {
                    text: "api".into(),
                    source: crate::agent::Source::Claude,
                    session: Some("00000000-0000-4000-8000-000000000005".into()),
                }),
                cwd: "/home/x/api".into(),
                claude_session: Some("00000000-0000-4000-8000-000000000005".into()),
                claude_args: vec!["--model".into(), "haiku".into()],
                expanded: vec!["/home/x/api/src".into()],
                changes: Some(crate::changes::Saved {
                    session: Some("00000000-0000-4000-8000-000000000005".into()),
                    files: vec![("/home/x/api/src/a.rs".into(), crate::changes::Touch { via_command: true })],
                }),
                wsl: None,
                terms: 2,
                group: Some(3),
            }],
            active: 0,
            window: Some(WindowState { mode: WindowMode::Maximized, x: 10., y: 20., w: 1200., h: 750. }),
            last_dir: Some("/home/x".into()),
            groups: vec![crate::projects::OwnGroup {
                id: 3,
                name: "api docs".into(),
                project: Some("/home/x/api".into()),
                color: 4,
                collapsed: true,
            }],
            git_panel: PanelState { width: 400., open: false, tab: PanelTab::Files, show_ignored: false },
            comments: vec![crate::review::Comment {
                root: "/home/x/api".into(),
                path: "src/a.rs".into(),
                line: 12,
                old: false,
                quote: "let x = 1;".into(),
                text: "why 1?".into(),
                outdated: false,
                start: 11,
                code: vec!["-let y = 1;".into(), "+let x = 1;".into()],
                sent: true,
            }],
            ..State::default()
        }
    }

    #[test]
    fn roundtrip_and_atomic_save() {
        let p = tmp("roundtrip");
        assert_eq!(load(&p), State::default(), "missing file = defaults");
        save(&p, &sample()).unwrap();
        assert!(!p.with_extension("json.tmp").exists(), "temp file renamed away");
        assert_eq!(load(&p), sample());
        // Old files without the optional tab fields still load.
        std::fs::write(
            &p,
            r#"{"version":1,"tabs":[{"name":"a","cwd":"/"}],"active":0,
            "sidebar":{"width":200,"open":false},"window":null,"last_dir":null}"#,
        )
        .unwrap();
        let old = load(&p);
        assert_eq!(old.tabs[0].claude_session, None);
        assert_eq!((old.tabs[0].group, old.groups.len()), (None, 0), "before own groups");
        assert_eq!((old.tabs[0].custom, &old.tabs[0].auto), (None, &None), "before automatic names");
        assert_eq!(old.git_panel, PanelState::default(), "files from before the git panel load with its defaults");
        assert!(old.tabs[0].expanded.is_empty());
        assert_eq!(old.sidebar.tab, PanelTab::Sessions, "files from before the docks: the left dock shows Sessions");
        // Preferences an older file still holds (now in settings.json) are ignored, and the next save drops them.
        std::fs::write(
            &p,
            r#"{"version":1,"tabs":[],"active":0,"sidebar":{"width":200,"open":false},"window":null,
            "last_dir":null,"diff_mode":"split","notifications":{"done":false}}"#,
        )
        .unwrap();
        let st = load(&p);
        save(&p, &st).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(!text.contains("diff_mode") && !text.contains("notifications"), "{text}");
        // A git panel saved before the file tree existed keeps its width/open.
        std::fs::write(
            &p,
            r#"{"version":1,"tabs":[],"active":0,"sidebar":{"width":200,"open":false},"window":null,
            "last_dir":null,"git_panel":{"width":280,"open":false}}"#,
        )
        .unwrap();
        assert_eq!(load(&p).git_panel, PanelState { width: 280., open: false, ..PanelState::default() });
    }

    #[test]
    fn other_windows_are_saved_beside_the_last_used_one() {
        let (main, mut second) = (sample(), sample());
        second.tabs[0].name = "second".into();
        second.sidebar.open = !main.sidebar.open;
        let saved = State { windows: vec![second.clone().into_window()], ..main.clone() };
        let p = std::env::temp_dir().join(format!("dirigent-windows-{}.json", std::process::id()));
        save(&p, &saved).unwrap();
        let mut back = load(&p);
        let _ = std::fs::remove_file(&p);
        assert_eq!(back, saved);
        let w = back.windows.remove(0);
        assert_eq!(back, main, "an older build sees the window used last");
        assert_eq!(back.with_window(w), second, "projects, groups and the like are the app's");
    }

    #[test]
    fn corrupted_or_unknown_version_is_backed_up() {
        for (i, bad) in
            ["not json", r#"{"version":1,"tabs":"#, r#"{"version":99,"tabs":[]}"#, r#"{"tabs":[]}"#].iter().enumerate()
        {
            let p = tmp(&format!("bad{i}"));
            std::fs::write(&p, bad).unwrap();
            assert_eq!(load(&p), State::default(), "{bad}");
            assert!(!p.exists(), "bad file moved aside");
            let backups: Vec<_> = std::fs::read_dir(p.parent().unwrap())
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("state.json.bad-"))
                .collect();
            assert_eq!(backups.len(), 1, "{bad}");
            assert_eq!(std::fs::read_to_string(backups[0].path()).unwrap(), *bad);
        }
    }

    #[test]
    fn transcript_lookup_rejects_odd_ids() {
        assert!(!transcript_exists("../../etc/passwd", None));
        assert!(!transcript_exists("", None));
        assert!(!transcript_exists("00000000-0000-4000-8000-000000000000", None));
    }
}
