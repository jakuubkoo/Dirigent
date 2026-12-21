//! The global shortcuts: one table that both binds them and lists them in Settings → Keyboard.

use gpui::{App, KeyBinding};

use crate::workspace::*;

macro_rules! shortcuts {
    ($(($keys:literal, $action:expr, $label:literal)),* $(,)?) => {
        /// (gpui keystroke, label); an empty label = not listed on its own (see `EXTRA`).
        pub const TABLE: &[(&str, &str)] = &[$(($keys, $label)),*];

        pub fn bind(cx: &mut App) {
            let ctx = Some("Workspace");
            cx.bind_keys([$(KeyBinding::new(platform($keys), $action, ctx)),*]);
        }

        /// The Command Center's `>` list: every labelled entry once (the first keys of a label), with its action.
        pub fn commands() -> Vec<(&'static str, &'static str, Box<dyn gpui::Action>)> {
            let mut all: Vec<(&'static str, &'static str, Box<dyn gpui::Action>)> = vec![$(($keys, $label, Box::new($action))),*];
            all.extend(command_only());
            let mut seen = std::collections::HashSet::new();
            all.into_iter().filter(|(_, l, _)| !l.is_empty() && seen.insert(*l)).collect()
        }
    };
}

shortcuts![
    ("ctrl-shift-t", NewSession, "New session (project picker)"),
    ("ctrl-shift-n", NewInProject, "New session in the current project"),
    // Takes Ctrl+T from the terminal (readline's transpose-chars, Claude Code's task list toggle) unless
    // `terminal.ctrl_t_new_terminal` is off: then the action types ^T itself (`Workspace::ctrl_t`).
    ("ctrl-t", NewTerminal, "New terminal in this session"),
    ("ctrl-shift-w", CloseSession, "Close session"),
    ("ctrl-tab", NextSession, "Next session"),
    ("ctrl-shift-tab", PrevSession, "Previous session"),
    ("ctrl-shift-j", NextNeedsYou, "Next session that needs you"),
    ("ctrl-shift-r", ResumeAll, "Resume all saved Claude sessions"),
    ("f2", Rename, "Rename session (or double click)"),
    ("ctrl-shift-b", ToggleSidebar, "Show / hide Sessions"),
    ("ctrl-shift-g", ShowChanges, "Show Changes"),
    ("ctrl-shift-e", ShowFiles, "Show Files"),
    ("ctrl-shift-d", ToggleDiffMode, "Unified / split diff"),
    ("ctrl-shift-o", SwitchBranch, "Switch or create a branch"),
    ("ctrl-,", OpenSettings, "Settings"),
    ("ctrl-p", QuickOpen, "Go to file (Command Center)"),
    ("ctrl-shift-p", CommandPalette, "Run a command (Command Center, >)"),
    ("ctrl-shift-f", FindInFiles, "Search in files (Command Center, #; results in the Search panel)"),
    // Not Ctrl+F: ^F is the shell's forward-char (zsh-autosuggestions accepts with it), Claude Code's cursor-right
    // and less/vim's page down. Ctrl+Alt+F is AltGr+F, a character on many layouts (Czech: `[`), which the terminal
    // then types instead: Ctrl+Shift+H works everywhere.
    ("ctrl-shift-h", FindInTerminal, "Find in terminal"),
    ("ctrl-alt-f", FindInTerminal, "Find in terminal"),
    ("shift-f10", SessionMenu, "Session menu (also the Menu key; or right click a session)"),
    ("menu", SessionMenu, ""),
    // Focus in a terminal: its font size; anywhere else: the UI zoom (the whole window). Bindings are matched before
    // any view's key handler, so the terminal (and claude in it) never sees these keys.
    ("ctrl-=", ZoomIn, "Zoom in (terminal font in a terminal, else whole UI)"),
    ("ctrl-+", ZoomIn, "Zoom in (terminal font in a terminal, else whole UI)"),
    ("ctrl--", ZoomOut, "Zoom out (terminal font in a terminal, else whole UI)"),
    ("ctrl-0", ZoomReset, "Reset zoom (terminal font in a terminal, else UI to 100 %)"),
    ("ctrl-1", Activate1, ""),
    ("ctrl-2", Activate2, ""),
    ("ctrl-3", Activate3, ""),
    ("ctrl-4", Activate4, ""),
    ("ctrl-5", Activate5, ""),
    ("ctrl-6", Activate6, ""),
    ("ctrl-7", Activate7, ""),
    ("ctrl-8", Activate8, ""),
    ("ctrl-9", Activate9, ""),
];

/// Commands without a shortcut (Command Center `>` only).
fn command_only() -> Vec<(&'static str, &'static str, Box<dyn gpui::Action>)> {
    vec![
        ("", "Git: Sync (fetch, then fast-forward, push or publish)", Box::new(GitSync)),
        ("", "Git: Fetch", Box::new(GitFetch)),
        ("", "Git: Pull (fast-forward only)", Box::new(GitPull)),
        ("", "Git: Push (publish a new branch)", Box::new(GitPush)),
        ("", "Claude: Session history of this project…", Box::new(SessionHistory)),
        ("", "Remote: Connect to another machine's Dirigent…", Box::new(ConnectRemote)),
        ("", "Remote: Disconnect", Box::new(DisconnectRemote)),
    ]
}

/// Keys that only work in one place (handled by that view), shown after the table.
pub const EXTRA: &[(&str, &str)] = &[
    ("Ctrl+1..9", "Jump to session"),
    ("Esc", "Close a diff, preview, Settings, menu, dialog or the terminal's find bar"),
    ("Enter / Shift+Enter", "Terminal find bar: next (newer) / previous (older) match"),
    ("Alt+C / Alt+R", "Terminal find bar: match case / regular expression"),
    ("Up / Down, Enter", "Menus: choose an item, run it"),
    (
        "Ctrl+Shift+C / Ctrl+Shift+V",
        "Terminal: copy the selection / paste text (Ctrl+V stays the app's: images in Claude Code)",
    ),
    (
        "Drag, double / triple click",
        "Terminal: select text, a word, a line (Shift+click extends; Shift also while an app takes the mouse)",
    ),
    ("Middle click", "Terminal: paste the selection (Linux primary selection)"),
    ("Ctrl+click", "Terminal: open a link in the browser, or a file path (src/main.rs:42) in the preview"),
    ("Middle click on a session", "Close it (or its x on hover)"),
    ("Ctrl+Enter", "Commit (in the commit box)"),
    ("Enter", "Picker: open the setup dialog · exited session: restart it"),
    ("Ctrl+Enter / Shift+Enter", "Picker: open a session at once (Shift: the other claude choice)"),
    ("Tab", "Picker: complete a path"),
    ("Ctrl+W", "File preview: close the file's tab (or middle click it)"),
    ("Ctrl+S", "Editor: save the file (asks before overwriting a change made on disk)"),
    ("Ctrl+Z / Ctrl+Y, Ctrl+Shift+Z", "Editor: undo / redo"),
    ("Tab / Shift+Tab", "Editor: indent / outdent (every selected line)"),
    ("Home", "Editor: first non-blank character, again: line start"),
    ("Double / triple click", "Editor: select a word / a line"),
];

/// Ctrl (Cmd on macOS) held as a shortcut. AltGr arrives as Ctrl+Alt on Windows: with a character typed (Czech `>`,
/// `@`, `[`), that's typing, not Ctrl.
pub fn ctrl(ks: &gpui::Keystroke) -> bool {
    let m = &ks.modifiers;
    m.platform || (m.control && !(m.alt && ks.key_char.is_some()))
}

/// Caps Lock is on (macOS only, set on every key press before anything reads it).
pub static CAPS_LOCK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The text a key types. gpui's macOS `key_char` knows Shift and Option but not Caps Lock (elsewhere the OS has
/// applied it already).
pub fn text(ks: &gpui::Keystroke) -> Option<String> {
    let on = CAPS_LOCK.load(std::sync::atomic::Ordering::Relaxed) && !ks.modifiers.alt;
    ks.key_char.as_deref().map(|t| if on { caps(t) } else { t.to_string() })
}

/// `t` as Caps Lock types it on macOS: one letter in upper case (Shift doesn't turn it back), the rest as is.
fn caps(t: &str) -> String {
    let up = t.to_uppercase();
    if t.chars().count() == 1 && up.chars().count() == 1 { up } else { t.to_string() }
}

/// The shortcut modifier held: Cmd on macOS (Ctrl still works there), Ctrl elsewhere.
pub fn primary(m: &gpui::Modifiers) -> bool {
    m.control || (cfg!(target_os = "macos") && m.platform)
}

type Memo = std::sync::Mutex<Option<std::collections::HashMap<&'static str, &'static str>>>;

/// `f(text)`, computed once per literal and kept for good (a bounded set: the table and the UI's texts).
fn once(memo: &'static Memo, text: &'static str, f: fn(&str) -> String) -> &'static str {
    let mut done = memo.lock().unwrap();
    done.get_or_insert_default().entry(text).or_insert_with(|| Box::leak(f(text).into_boxed_str()))
}

/// A table key as bound on this platform: macOS takes Cmd for Ctrl, except Ctrl+Tab (Cmd+Tab is the app switcher).
pub fn platform(keys: &'static str) -> &'static str {
    static DONE: Memo = std::sync::Mutex::new(None);
    if !cfg!(target_os = "macos") || keys.ends_with("-tab") || !keys.contains("ctrl-") {
        return keys;
    }
    once(&DONE, keys, |k| k.replace("ctrl-", "cmd-"))
}

/// A UI text naming shortcuts ("New session  Ctrl+Shift+T"), as they are on this platform: Cmd on macOS, except
/// Ctrl+Tab and Ctrl+V (Claude Code's image paste).
pub fn sub(text: &'static str) -> &'static str {
    static DONE: Memo = std::sync::Mutex::new(None);
    if !cfg!(target_os = "macos") || !text.contains("Ctrl+") {
        return text;
    }
    once(&DONE, text, mac_text)
}

fn mac_text(text: &str) -> String {
    let (mut out, mut rest) = (String::new(), text);
    while let Some(i) = rest.find("Ctrl+") {
        let after = &rest[i + "Ctrl+".len()..];
        let keep = ["Tab", "Shift+Tab", "V stays"].iter().any(|k| after.starts_with(k));
        out.push_str(&rest[..i]);
        out.push_str(if keep { "Ctrl+" } else { "Cmd+" });
        rest = after;
    }
    out + rest
}

/// `ctrl-shift-t` → `Ctrl+Shift+T` (macOS: `Cmd+Shift+T`).
pub fn pretty(keys: &'static str) -> String {
    let mut rest = platform(keys);
    let mut out = String::new();
    // Modifiers are prefixes; what's left is the key itself (which may be "-").
    while let Some((m, r)) = [("ctrl-", "Ctrl+"), ("cmd-", "Cmd+"), ("shift-", "Shift+"), ("alt-", "Alt+")]
        .iter()
        .find_map(|(p, m)| rest.strip_prefix(p).map(|r| (*m, r)))
    {
        out.push_str(m);
        rest = r;
    }
    out + &if rest == "tab" { "Tab".to_string() } else { rest.to_uppercase() }
}

/// Every listed shortcut: (keys as shown, label).
pub fn listed() -> impl Iterator<Item = (String, &'static str)> {
    TABLE
        .iter()
        .filter(|(_, l)| !l.is_empty())
        .map(|(k, l)| (pretty(k), *l))
        .chain(EXTRA.iter().map(|(k, l)| (sub(k).to_string(), sub(l))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_lock_types_capitals() {
        for (t, want) in [("a", "A"), ("A", "A"), ("ě", "Ě"), ("1", "1"), ("@", "@"), ("ß", "ß"), ("\n", "\n")] {
            assert_eq!(caps(t), want);
        }
    }

    #[test]
    fn keys_are_unique_and_shown_readably() {
        let mut keys: Vec<_> = TABLE.iter().map(|(k, _)| *k).collect();
        keys.sort();
        keys.dedup();
        assert_eq!(keys.len(), TABLE.len(), "a key bound twice");
        assert_eq!(pretty("ctrl-shift-t"), sub("Ctrl+Shift+T"));
        assert_eq!(pretty("ctrl-,"), sub("Ctrl+,"));
        assert_eq!(pretty("f2"), "F2");
        assert_eq!(pretty("ctrl--"), sub("Ctrl+-"));
        assert_eq!(pretty("ctrl-+"), sub("Ctrl++"));
        assert_eq!(pretty("ctrl-shift-tab"), sub("Ctrl+Shift+Tab"));
        // gpui parses every key in the table the way it's shown.
        for (k, _) in TABLE {
            let ks = gpui::Keystroke::parse(k).unwrap_or_else(|e| panic!("{k}: {e:?}"));
            gpui::Keystroke::parse(platform(k)).unwrap_or_else(|e| panic!("{k} on this platform: {e:?}"));
            // Without Ctrl only keys no terminal app relies on.
            assert!(ks.modifiers.control || ["f2", "shift-f10", "menu"].contains(k), "{k}");
        }
        assert_eq!(gpui::Keystroke::parse("ctrl--").unwrap().key, "-");
        assert_eq!(mac_text("New session  Ctrl+Shift+T"), "New session  Cmd+Shift+T");
        assert_eq!(mac_text("Ctrl+Tab / Ctrl+Shift+Tab / Ctrl+1..9"), "Ctrl+Tab / Ctrl+Shift+Tab / Cmd+1..9");
        assert_eq!(mac_text("paste text (Ctrl+V stays the app's)"), "paste text (Ctrl+V stays the app's)");
        assert!(listed().any(|(k, l)| k == sub("Ctrl+,") && l == "Settings"));
        assert_eq!(pretty("shift-f10"), "Shift+F10");
        // The command list: every labelled entry once, with its action.
        let cmds = commands();
        let labels: std::collections::HashSet<_> =
            TABLE.iter().filter(|(_, l)| !l.is_empty()).map(|(_, l)| *l).collect();
        assert_eq!(cmds.len(), labels.len() + command_only().len());
        assert!(
            cmds.iter().any(|(k, l, a)| *k == "ctrl-=" && l.starts_with("Zoom in") && a.name().ends_with("ZoomIn"))
        );
    }
}
