//! Plugins: folders in `plugins/` next to settings.json, each with a `dirigent-plugin.json`. Data only, no code:
//! a plugin adds themes (theme JSON files, as in `themes/`) and file icons (SVGs by extension or file name). Each
//! can be switched off in Settings → Plugins (`plugins.disabled`). Blocking IO: call off the UI thread.
//!
//! ```json
//! { "id": "acme.dusk", "name": "Dusk", "version": "1.0.0", "description": "A dusky theme and icons",
//!   "themes": ["themes/dusk.json"], "icons": { "rs": "icons/rust.svg", "Dockerfile": "icons/docker.svg" } }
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
    Plugin {
        name: if m.name.trim().is_empty() { id.clone() } else { m.name },
        id,
        version: m.version,
        description: m.description,
        themes,
        icons,
        notes,
    }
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
}

#[derive(Deserialize)]
struct Catalog {
    plugins: Vec<Entry>,
}

/// A plugin as the website serves it: its files as text, by path in its folder.
#[derive(Deserialize)]
struct Bundle {
    files: HashMap<String, String>,
}

fn get(url: &str) -> Result<Vec<u8>, String> {
    let out = crate::update::curl().arg("--compressed").arg(url).output().map_err(|e| format!("curl: {e}"))?;
    if out.status.success() { Ok(out.stdout) } else { Err(String::from_utf8_lossy(&out.stderr).trim().to_string()) }
}

/// The catalog's plugins. Blocking (curl): off the UI thread.
pub fn fetch_catalog() -> Result<Vec<Entry>, String> {
    let body = get(&catalog_url())?;
    serde_json::from_slice::<Catalog>(&body).map(|c| c.plugins).map_err(|e| format!("catalog.json: {e}"))
}

/// Downloads `e`'s bundle into `dir/<folder>`, replacing an older version of the same plugin. Blocking.
pub fn install_entry(dir: &Path, e: &Entry) -> Result<String, String> {
    let url = catalog_url();
    let base = url.rsplit_once('/').map_or("", |(b, _)| b);
    let bundle: Bundle =
        serde_json::from_slice(&get(&format!("{base}/{}", e.bundle))?).map_err(|err| format!("{}: {err}", e.bundle))?;
    write_bundle(dir, &e.folder, &e.id, &bundle.files)?;
    Ok(e.folder.clone())
}

/// One plain name or relative path inside the plugin: no `..`, no root, no drive.
fn plain(rel: &str) -> bool {
    !rel.is_empty() && Path::new(rel).components().all(|c| matches!(c, std::path::Component::Normal(_)))
}

fn write_bundle(dir: &Path, folder: &str, id: &str, files: &HashMap<String, String>) -> Result<(), String> {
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
                (MANIFEST.to_string(), r#"{"id": "acme.dusk"}"#.to_string()),
                (extra.to_string(), "<svg/>".to_string()),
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
    fn install_refuses_odd_urls() {
        let d = std::env::temp_dir();
        assert!(install(&d, "").is_err());
        assert!(install(&d, "--upload-pack=x").is_err());
    }
}
