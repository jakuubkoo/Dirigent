//! Settings page over the main area (Ctrl+, / the gear): search on top, categories on the left, rows on the right.
//! Each row shows its default and a reset button. Changes go through `Workspace::change_settings` (live + written to
//! settings.json); project defaults through `Workspace::set_project_defaults` (state file).
//!
//! Handlers are plain closures over weak handles, never `cx.listener`: applying a change updates the workspace,
//! which notifies this view back (re-entrant entity updates panic).

use std::path::PathBuf;

use gpui::{
    ClickEvent, Context, FocusHandle, Focusable, FontWeight, KeyDownEvent, MouseButton, Render, ScrollHandle,
    WeakEntity, Window, div, prelude::*,
};

use crate::git_panel::{segment, segmented};
use crate::layout::{self, Dock, Layout, Panel};
use crate::line_edit::{Edit, LineEdit};
use crate::projects::{Project, Typed};
use crate::settings::{
    Backdrop, ClosingWindow, CommentStyle, Cursor, Density, DiffEngine, DiffMode, FETCH_MINUTES, FONT_SIZE,
    LINE_HEIGHT, PlusOpens, SCROLLBACK, Settings, SplitStyle, UI_ZOOM,
};
use crate::theme::{self, height, radius, space, text_size, z};
use crate::ui::{self, icon, tip};
use crate::workspace::{Workspace, home, tilde};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Cat {
    General,
    Appearance,
    Plugins,
    Terminal,
    Performance,
    Layout,
    Notifications,
    Remote,
    Browser,
    Diff,
    Git,
    Projects,
    Keyboard,
}

const CATS: [(Cat, &str); 13] = [
    (Cat::General, "General"),
    (Cat::Appearance, "Appearance"),
    (Cat::Plugins, "Plugins"),
    (Cat::Terminal, "Terminal"),
    (Cat::Performance, "Performance"),
    (Cat::Layout, "Layout"),
    (Cat::Notifications, "Notifications"),
    (Cat::Remote, "Remote"),
    (Cat::Browser, "Browser"),
    (Cat::Diff, "Diff"),
    (Cat::Git, "Git"),
    (Cat::Projects, "Projects"),
    (Cat::Keyboard, "Keyboard"),
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Key {
    Trust,
    NameWithClaude,
    CheckUpdates,
    LimitsRemaining,
    Zoom,
    Plus,
    ClosingWindow,
    FontSize,
    Scrollback,
    #[cfg(windows)]
    Shell,
    CtrlT,
    OptionMeta,
    Cursor,
    CursorBlink,
    LineHeight,
    NeedsYou,
    Done,
    Sound,
    DiffMode,
    SplitStyle,
    Engine,
    Comments,
    Dock(Panel),
    LeftWidth,
    RightWidth,
    FetchMinutes,
    CustomTitleBar,
    UiFont,
    MonoFont,
    Accent,
    ModernLook,
    Backdrop,
    Density,
    Ansi,
    DiskHistory,
    RemoteFit,
    RemoteStart,
    RemoteNotify,
    RemoteAccept,
}

enum Ctl {
    Toggle,
    /// Labels, in the order `get`/`set` index them.
    Choice(&'static [&'static str]),
    Number,
    /// Typed text; the placeholder shows the default.
    Text(&'static str),
}

struct Item {
    key: Key,
    cat: Cat,
    label: &'static str,
    desc: &'static str,
    ctl: Ctl,
}

const ITEMS: &[Item] = &[
    Item {
        key: Key::Trust,
        cat: Cat::General,
        label: "Answer Claude's folder trust dialog",
        desc: "When Dirigent starts claude in a folder it hasn't seen, pick \"Yes, I trust this folder\" for you.",
        ctl: Ctl::Toggle,
    },
    Item {
        key: Key::NameWithClaude,
        cat: Cat::General,
        label: "Name new sessions with Claude",
        desc: "The New session dialog names the session and its branch from the first prompt with a small claude -p call on a cheap model (Haiku), once per new session. Off: no call; a branch written in the prompt and its first words still work.",
        ctl: Ctl::Toggle,
    },
    Item {
        key: Key::CheckUpdates,
        cat: Cat::General,
        label: "Check for updates",
        desc: "At start and every 3 hours, ask github.com for the newest release; nothing else is sent. A newer version shows in the status bar: with the Windows installer a click installs it, otherwise it opens the release. Also keeps a downloaded browser up to date (Browser).",
        ctl: Ctl::Toggle,
    },
    Item {
        key: Key::LimitsRemaining,
        cat: Cat::General,
        label: "Claude limits show",
        desc: "The status bar's 5h and Week meters: how much of each window is used, or how much is left.",
        ctl: Ctl::Choice(&["Used", "Remaining"]),
    },
    Item {
        key: Key::Plus,
        cat: Cat::General,
        label: "Plain + opens",
        desc: "What a click on a sidebar group's + does. Setup dialog: name, worktree, prompt (Shift+click: a session right away). Otherwise Shift+click starts the other claude choice.",
        ctl: Ctl::Choice(&["Setup dialog", "Project default", "Shell", "Claude"]),
    },
    Item {
        key: Key::ClosingWindow,
        cat: Cat::General,
        label: "Closing a window",
        desc: "Its sessions, while another Dirigent window is open: ask, move them to the window used last, or close them. Closing the last window quits and keeps them.",
        ctl: Ctl::Choice(&["Ask", "Move sessions", "Close sessions"]),
    },
    Item {
        key: Key::Zoom,
        cat: Cat::General,
        label: "UI zoom (%)",
        desc: "Scales the whole window, terminal font included (50–200). Ctrl+= / Ctrl+- step by 10, Ctrl+0 resets.",
        ctl: Ctl::Number,
    },
    Item {
        key: Key::FontSize,
        cat: Cat::Terminal,
        label: "Font size",
        desc: "Terminal text in px at 100 % zoom (8–32); diffs and previews use one less.",
        ctl: Ctl::Number,
    },
    Item {
        key: Key::Scrollback,
        cat: Cat::Terminal,
        label: "Scrollback lines",
        desc: "History kept per session (0–100000). Lowering it drops the oldest lines right away.",
        ctl: Ctl::Number,
    },
    // The same setting again where memory is the question; a search shows only the Terminal one.
    Item {
        key: Key::Scrollback,
        cat: Cat::Performance,
        label: "Scrollback lines",
        desc: "History kept per session (0–100000), also under Terminal. In memory a full line costs ~3 KB, so 10000 lines are ~30 MB per session; with history on disk only the last 200 stay in memory.",
        ctl: Ctl::Number,
    },
    Item {
        key: Key::DiskHistory,
        cat: Cat::Performance,
        label: "Keep old terminal history on disk",
        desc: "Lines beyond the last 200 go to a file for each session, readable by your account only and deleted when the session closes. Scrolling up reads them back; find and copy work there too. Off: all of it stays in memory, and turning it off drops what is on disk.",
        ctl: Ctl::Toggle,
    },
    #[cfg(windows)]
    Item {
        key: Key::Shell,
        cat: Cat::Terminal,
        label: "Shell",
        desc: "What new sessions run. Automatic: PowerShell 7 when installed, else Windows PowerShell. Git Bash comes with Git for Windows.",
        ctl: Ctl::Choice(&["Automatic", "PowerShell 7", "Windows PowerShell", "Command Prompt", "Git Bash"]),
    },
    Item {
        key: Key::CtrlT,
        cat: Cat::Terminal,
        label: "Ctrl+T opens a new terminal",
        desc: "Another shell in the session, as a tab in its header. Off: Ctrl+T reaches the terminal as before (Claude Code's task list, the shell's transpose); the + in the session header still opens one.",
        ctl: Ctl::Toggle,
    },
    Item {
        key: Key::OptionMeta,
        cat: Cat::Terminal,
        label: "Option as Meta",
        desc: "Option+key sends Meta to the terminal (Alt+B / Alt+F in the shell, Claude Code's Meta shortcuts). Off: Option types the character it makes on your layout (@, [, { on Czech).",
        ctl: Ctl::Toggle,
    },
    Item {
        key: Key::Cursor,
        cat: Cat::Terminal,
        label: "Cursor",
        desc: "The cursor's shape when the program in the terminal doesn't pick one; vim and Claude Code may change it.",
        ctl: Ctl::Choice(&["Block", "Bar", "Underline"]),
    },
    Item {
        key: Key::CursorBlink,
        cat: Cat::Terminal,
        label: "Blinking cursor",
        desc: "In the terminal that has the keys; typing shows it steady again.",
        ctl: Ctl::Toggle,
    },
    Item {
        key: Key::LineHeight,
        cat: Cat::Terminal,
        label: "Line height",
        desc: "A multiple of the font size (1–2) for the terminal, editor and diffs. 1.2 is the default.",
        ctl: Ctl::Number,
    },
    Item {
        key: Key::Ansi,
        cat: Cat::Terminal,
        label: "ANSI colors",
        desc: "The 16 colors programs print in, replacing the theme's: black, red, green, yellow, blue, magenta, cyan, white, then the bright ones, as #rrggbb separated by spaces. Empty: the theme's.",
        ctl: Ctl::Text("The theme's"),
    },
    Item {
        key: Key::NeedsYou,
        cat: Cat::Notifications,
        label: "A session needs you",
        desc: "Desktop notification for a permission prompt or a question (not for the session in front of you).",
        ctl: Ctl::Toggle,
    },
    Item {
        key: Key::Done,
        cat: Cat::Notifications,
        label: "A session is done",
        desc: "Desktop notification when an agent finishes its turn while the window isn't focused.",
        ctl: Ctl::Toggle,
    },
    Item {
        key: Key::Sound,
        cat: Cat::Notifications,
        label: "Sound",
        desc: "Play the desktop's message sound with them.",
        ctl: Ctl::Toggle,
    },
    Item {
        key: Key::RemoteStart,
        cat: Cat::Remote,
        label: "Connect at start",
        desc: "The host that was connected when Dirigent was closed, or none. For always the same one, tick At start on it above.",
        ctl: Ctl::Choice(&["Last one", "Never"]),
    },
    Item {
        key: Key::RemoteNotify,
        cat: Cat::Remote,
        label: "Notifications from the host",
        desc: "Its sessions notify here when they need you or finish, as chosen under Notifications.",
        ctl: Ctl::Toggle,
    },
    Item {
        key: Key::RemoteAccept,
        cat: Cat::Remote,
        label: "Other machines can connect here",
        desc: "Your Dirigent on another machine may show and drive the sessions here, over ssh. Off: none gets in, and one that is connected is disconnected; the sessions keep running.",
        ctl: Ctl::Toggle,
    },
    Item {
        key: Key::RemoteFit,
        cat: Cat::Remote,
        label: "Fit both screens",
        desc: "A session open here and on another machine (Remote: Connect…) gets the smaller screen's size, so both show all of it and the larger one has empty space around it. Off: it gets the size of the screen typed or clicked in last, and the other one shows it cut off or with empty space.",
        ctl: Ctl::Toggle,
    },
    Item {
        key: Key::DiffMode,
        cat: Cat::Diff,
        label: "Default mode",
        desc: "Unified or side by side (Ctrl+Shift+D switches; split needs a wide enough area).",
        ctl: Ctl::Choice(&["Unified", "Split"]),
    },
    Item {
        key: Key::SplitStyle,
        cat: Cat::Diff,
        label: "Split style",
        desc: "Classic: line backgrounds and +/- markers. Clean: plain code, only the changed tokens colored.",
        ctl: Ctl::Choice(&["Classic", "Clean"]),
    },
    Item {
        key: Key::Engine,
        cat: Cat::Diff,
        label: "Engine",
        desc: "Structural: syntax-aware (moved code, reformatting ignored), word diff where it can't. Word: always the word diff.",
        ctl: Ctl::Choice(&["Structural", "Word"]),
    },
    Item {
        key: Key::Comments,
        cat: Cat::Diff,
        label: "Review comments",
        desc: "Card: a box under the line with its title, actions and text. Row: one compact row under the line.",
        ctl: Ctl::Choice(&["Card", "Row"]),
    },
    Item {
        key: Key::FetchMinutes,
        cat: Cat::Git,
        label: "Fetch in the background (minutes)",
        desc: "Fetches every open repo this often, so ahead/behind and PR status stay current. 0 = off (fetch with Sync or … → Fetch).",
        ctl: Ctl::Number,
    },
    Item {
        key: Key::Dock(Panel::Sessions),
        cat: Cat::Layout,
        label: "Sessions",
        desc: "Which side of the terminal the session list docks on. Also: drag its tab, or right click it.",
        ctl: DOCKS,
    },
    Item { key: Key::Dock(Panel::Files), cat: Cat::Layout, label: "Files", desc: "The file tree's dock.", ctl: DOCKS },
    Item {
        key: Key::Dock(Panel::Changes),
        cat: Cat::Layout,
        label: "Changes",
        desc: "The git changes' dock.",
        ctl: DOCKS,
    },
    Item {
        key: Key::Dock(Panel::Search),
        cat: Cat::Layout,
        label: "Search",
        desc: "The search results' dock.",
        ctl: DOCKS,
    },
    Item {
        key: Key::Dock(Panel::Database),
        cat: Cat::Layout,
        label: "Database",
        desc: "The database browser's dock.",
        ctl: DOCKS,
    },
    Item {
        key: Key::LeftWidth,
        cat: Cat::Layout,
        label: "Left dock width",
        desc: "In px at 100 % zoom (100–2000; never narrower than its panels need). Dragging the divider sets it too.",
        ctl: Ctl::Number,
    },
    Item {
        key: Key::RightWidth,
        cat: Cat::Layout,
        label: "Right dock width",
        desc: "In px at 100 % zoom (100–2000; never narrower than its panels need). Dragging the divider sets it too.",
        ctl: Ctl::Number,
    },
    Item {
        key: Key::CustomTitleBar,
        cat: Cat::Layout,
        label: "Custom title bar",
        desc: "Dirigent's own bar replaces the system title bar, with the window buttons at its right. Takes effect after a restart.",
        ctl: Ctl::Toggle,
    },
    Item {
        key: Key::ModernLook,
        cat: Cat::Appearance,
        label: "Modern look",
        desc: "The main area as a floating card with pill tabs and quieter rules. Off: the flat layout with ruled panels and accent-lined tabs, and the earlier palette with the default theme.",
        ctl: Ctl::Toggle,
    },
    Item {
        key: Key::Backdrop,
        cat: Cat::Appearance,
        label: "Window background",
        desc: "Behind the sidebar and panels. Blur shows the desktop blurred through them; Mica is Windows 11's tinted material (blur elsewhere). Automatic: blur on Wayland desktops that offer it, otherwise opaque.",
        ctl: Ctl::Choice(&["Automatic", "Opaque", "Blur", "Mica"]),
    },
    Item {
        key: Key::Density,
        cat: Cat::Appearance,
        label: "Density",
        desc: "Row heights in the sidebar and the files, changes and search panels.",
        ctl: Ctl::Choice(&["Compact", "Normal", "Comfortable"]),
    },
    Item {
        key: Key::Accent,
        cat: Cat::Appearance,
        label: "Accent color",
        desc: "Replaces the theme's accent: buttons, selection, focus rings, links. A color like #3b82f6; empty: the theme's own.",
        ctl: Ctl::Text("The theme's"),
    },
    Item {
        key: Key::UiFont,
        cat: Cat::Appearance,
        label: "Interface font",
        desc: "An installed font's family name for menus, lists and dialogs, such as Segoe UI. Empty: Inter.",
        ctl: Ctl::Text("Inter"),
    },
    Item {
        key: Key::MonoFont,
        cat: Cat::Appearance,
        label: "Code font",
        desc: "For terminals, the editor and diffs; a monospaced one, such as Cascadia Code. Empty: JetBrains Mono.",
        ctl: Ctl::Text("JetBrains Mono"),
    },
];

const DOCKS: Ctl = Ctl::Choice(&["Left", "Right"]);

/// In the order of the Shell item's labels.
#[cfg(windows)]
const SHELLS: [crate::settings::Shell; 5] = {
    use crate::settings::Shell::*;
    [Auto, Pwsh, Powershell, Cmd, GitBash]
};

#[derive(Clone, PartialEq, Debug)]
enum Val {
    Bool(bool),
    Choice(usize),
    Num(f64),
    Text(gpui::SharedString),
}

fn get(s: &Settings, k: Key) -> Val {
    let n = &s.notifications;
    match k {
        Key::Trust => Val::Bool(s.trust_auto_accept),
        Key::NameWithClaude => Val::Bool(s.name_with_claude),
        Key::CheckUpdates => Val::Bool(s.check_updates),
        Key::LimitsRemaining => Val::Choice(s.limits_remaining as usize),
        Key::Plus => Val::Choice(match s.plus_opens {
            PlusOpens::Dialog => 0,
            PlusOpens::Project => 1,
            PlusOpens::Shell => 2,
            PlusOpens::Claude => 3,
        }),
        Key::ClosingWindow => Val::Choice(s.closing_window as usize),
        Key::Zoom => Val::Num(s.ui_zoom as f64),
        Key::FontSize => Val::Num(s.font_size as f64),
        Key::Scrollback => Val::Num(s.scrollback as f64),
        #[cfg(windows)]
        Key::Shell => Val::Choice(SHELLS.iter().position(|&x| x == s.shell).unwrap_or(0)),
        Key::CtrlT => Val::Bool(s.ctrl_t_new_terminal),
        Key::OptionMeta => Val::Bool(s.option_as_meta),
        Key::Cursor => Val::Choice(s.cursor as usize),
        Key::CursorBlink => Val::Bool(s.cursor_blink),
        Key::LineHeight => Val::Num(s.line_height as f64),
        Key::NeedsYou => Val::Bool(n.needs_you),
        Key::Done => Val::Bool(n.done),
        Key::Sound => Val::Bool(n.sound),
        Key::DiffMode => Val::Choice((s.diff_mode == DiffMode::Split) as usize),
        Key::SplitStyle => Val::Choice((s.split_style == SplitStyle::Clean) as usize),
        Key::Engine => Val::Choice((s.diff_engine == DiffEngine::Word) as usize),
        Key::Comments => Val::Choice((s.comment_style == CommentStyle::Row) as usize),
        Key::Dock(p) => Val::Choice(s.layout.dock_of(p).ix()),
        Key::LeftWidth => Val::Num(s.layout.left_width as f64),
        Key::RightWidth => Val::Num(s.layout.right_width as f64),
        Key::FetchMinutes => Val::Num(s.fetch_minutes as f64),
        Key::CustomTitleBar => Val::Bool(s.custom_title_bar),
        Key::ModernLook => Val::Bool(s.modern_look),
        Key::Backdrop => Val::Choice(s.backdrop as usize),
        Key::Density => Val::Choice(s.density as usize),
        Key::UiFont => Val::Text(s.ui_font.clone().into()),
        Key::MonoFont => Val::Text(s.mono_font.clone().into()),
        Key::Accent => Val::Text(s.accent.clone().into()),
        Key::Ansi => Val::Text(s.ansi.clone().into()),
        Key::DiskHistory => Val::Bool(s.history_on_disk),
        Key::RemoteFit => Val::Bool(s.remote_fit_both),
        // A host picked in the list: neither.
        Key::RemoteStart => Val::Choice(["last", "never"].iter().position(|v| *v == s.remote_start).unwrap_or(2)),
        Key::RemoteNotify => Val::Bool(s.remote_notify),
        Key::RemoteAccept => Val::Bool(s.remote_accept),
    }
}

fn set(s: &mut Settings, k: Key, v: Val) {
    match (k, v) {
        (Key::Trust, Val::Bool(b)) => s.trust_auto_accept = b,
        (Key::NameWithClaude, Val::Bool(b)) => s.name_with_claude = b,
        (Key::CheckUpdates, Val::Bool(b)) => s.check_updates = b,
        (Key::LimitsRemaining, Val::Choice(i)) => s.limits_remaining = i == 1,
        (Key::Plus, Val::Choice(i)) => {
            s.plus_opens = [PlusOpens::Dialog, PlusOpens::Project, PlusOpens::Shell, PlusOpens::Claude][i.min(3)]
        }
        (Key::ClosingWindow, Val::Choice(i)) => {
            s.closing_window = [ClosingWindow::Ask, ClosingWindow::Move, ClosingWindow::Close][i.min(2)]
        }
        (Key::Zoom, Val::Num(n)) => s.ui_zoom = n as u32,
        (Key::FontSize, Val::Num(n)) => s.font_size = n as f32,
        (Key::Scrollback, Val::Num(n)) => s.scrollback = n as usize,
        #[cfg(windows)]
        (Key::Shell, Val::Choice(i)) => s.shell = SHELLS[i.min(SHELLS.len() - 1)],
        (Key::CtrlT, Val::Bool(b)) => s.ctrl_t_new_terminal = b,
        (Key::OptionMeta, Val::Bool(b)) => s.option_as_meta = b,
        (Key::Cursor, Val::Choice(i)) => s.cursor = [Cursor::Block, Cursor::Bar, Cursor::Underline][i.min(2)],
        (Key::CursorBlink, Val::Bool(b)) => s.cursor_blink = b,
        (Key::LineHeight, Val::Num(n)) => s.line_height = n as f32,
        (Key::NeedsYou, Val::Bool(b)) => s.notifications.needs_you = b,
        (Key::Done, Val::Bool(b)) => s.notifications.done = b,
        (Key::Sound, Val::Bool(b)) => s.notifications.sound = b,
        (Key::DiffMode, Val::Choice(i)) => s.diff_mode = if i == 1 { DiffMode::Split } else { DiffMode::Unified },
        (Key::SplitStyle, Val::Choice(i)) => {
            s.split_style = if i == 1 { SplitStyle::Clean } else { SplitStyle::Classic }
        }
        (Key::Engine, Val::Choice(i)) => s.diff_engine = if i == 1 { DiffEngine::Word } else { DiffEngine::Auto },
        (Key::Comments, Val::Choice(i)) => {
            s.comment_style = if i == 1 { CommentStyle::Row } else { CommentStyle::Card }
        }
        (Key::Dock(p), Val::Choice(i)) => s.layout.set_dock(p, if i == 1 { Dock::Right } else { Dock::Left }),
        (Key::LeftWidth, Val::Num(n)) => s.layout.set_width(Dock::Left, n as u32),
        (Key::RightWidth, Val::Num(n)) => s.layout.set_width(Dock::Right, n as u32),
        (Key::FetchMinutes, Val::Num(n)) => s.fetch_minutes = n as u32,
        (Key::CustomTitleBar, Val::Bool(b)) => s.custom_title_bar = b,
        (Key::ModernLook, Val::Bool(b)) => s.modern_look = b,
        (Key::Density, Val::Choice(i)) => {
            s.density = [Density::Compact, Density::Normal, Density::Comfortable][i.min(2)]
        }
        (Key::Backdrop, Val::Choice(i)) => {
            s.backdrop = [Backdrop::Auto, Backdrop::Opaque, Backdrop::Blur, Backdrop::Mica][i.min(3)]
        }
        (Key::UiFont, Val::Text(t)) => s.ui_font = t.into(),
        (Key::MonoFont, Val::Text(t)) => s.mono_font = t.into(),
        (Key::Accent, Val::Text(t)) => s.accent = t.into(),
        (Key::Ansi, Val::Text(t)) => s.ansi = t.into(),
        (Key::DiskHistory, Val::Bool(b)) => s.history_on_disk = b,
        (Key::RemoteFit, Val::Bool(b)) => s.remote_fit_both = b,
        (Key::RemoteStart, Val::Choice(i)) => s.remote_start = ["last", "never"][i.min(1)].into(),
        (Key::RemoteNotify, Val::Bool(b)) => s.remote_notify = b,
        (Key::RemoteAccept, Val::Bool(b)) => s.remote_accept = b,
        _ => {}
    }
}

fn show(item: &Item, v: Val) -> String {
    match (v, &item.ctl) {
        (Val::Bool(b), _) => if b { "on" } else { "off" }.into(),
        (Val::Choice(i), Ctl::Choice(labels)) => labels.get(i).copied().unwrap_or_default().into(),
        // Through f32 (font size is one): 13.52 shows as typed, not 13.520000457763672. Every number fits exactly.
        (Val::Num(n), _) => format!("{}", n as f32),
        (Val::Text(t), _) => t.to_string(),
        _ => String::new(),
    }
}

/// Whether `k` is edited by typing: every number field (a key list here once missed the dock widths).
fn typed(k: Key) -> bool {
    ITEMS.iter().any(|i| i.key == k && matches!(i.ctl, Ctl::Number | Ctl::Text(_)))
}

/// A typed text for `k` (`fonts`: the installed families; `mono`: the monospaced ones, empty while still being
/// measured), or what's wrong with it. Empty = the default.
fn parse_text(k: Key, text: &str, fonts: &[String], mono: &[String]) -> Result<String, String> {
    let t = text.trim();
    if t.is_empty() {
        return Ok(String::new());
    }
    if k == Key::Ansi {
        return match crate::theme::parse_ansi(t) {
            Some(_) => Ok(t
                .split(|c: char| c.is_whitespace() || c == ',')
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
                .to_ascii_lowercase()),
            None => Err("Needs 16 colors like #3b82f6, separated by spaces (empty: the theme's)".into()),
        };
    }
    if k == Key::Accent {
        return match crate::theme::parse_accent(t) {
            Some(_) => Ok(t.to_ascii_lowercase()),
            None => Err("Needs a color like #3b82f6 (empty: the theme's)".into()),
        };
    }
    if let Some(f) = fonts.iter().find(|f| f.eq_ignore_ascii_case(t)) {
        if k == Key::MonoFont && !mono.is_empty() && !mono.contains(f) {
            return Err(format!("\"{f}\" isn't monospaced, so terminal and diff columns wouldn't line up"));
        }
        return Ok(f.clone());
    }
    let lower = t.to_lowercase();
    let near: Vec<&str> =
        fonts.iter().filter(|f| f.to_lowercase().contains(&lower)).take(3).map(|f| f.as_str()).collect();
    Err(if near.is_empty() {
        format!("No installed font \"{t}\"")
    } else {
        format!("No installed font \"{t}\" (did you mean {}?)", near.join(", "))
    })
}

/// A typed number for `k`, or what's wrong with it.
fn parse_num(k: Key, text: &str) -> Result<f64, String> {
    let t = text.trim();
    match k {
        Key::FontSize => t
            .parse::<f32>()
            .ok()
            .filter(|n| (FONT_SIZE.0..=FONT_SIZE.1).contains(n))
            .map(|n| n as f64)
            .ok_or_else(|| format!("Needs a number from {} to {}", FONT_SIZE.0, FONT_SIZE.1)),
        Key::LineHeight => t
            .parse::<f32>()
            .ok()
            .filter(|n| (LINE_HEIGHT.0..=LINE_HEIGHT.1).contains(n))
            .map(|n| n as f64)
            .ok_or_else(|| format!("Needs a number from {} to {}", LINE_HEIGHT.0, LINE_HEIGHT.1)),
        Key::Zoom => t
            .trim_end_matches('%')
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|n| (UI_ZOOM.0..=UI_ZOOM.1).contains(n))
            .map(|n| n as f64)
            .ok_or_else(|| format!("Needs a whole number from {} to {}", UI_ZOOM.0, UI_ZOOM.1)),
        Key::FetchMinutes => t
            .trim_end_matches("min")
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|n| (FETCH_MINUTES.0..=FETCH_MINUTES.1).contains(n))
            .map(|n| n as f64)
            .ok_or_else(|| format!("Needs a whole number from {} to {} (0 = off)", FETCH_MINUTES.0, FETCH_MINUTES.1)),
        Key::LeftWidth | Key::RightWidth => t
            .trim_end_matches("px")
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|n| (layout::WIDTH.0..=layout::WIDTH.1).contains(n))
            .map(|n| n as f64)
            .ok_or_else(|| format!("Needs a whole number from {} to {}", layout::WIDTH.0, layout::WIDTH.1)),
        _ => t
            .parse::<usize>()
            .ok()
            .filter(|n| (SCROLLBACK.0..=SCROLLBACK.1).contains(n))
            .map(|n| n as f64)
            .ok_or_else(|| format!("Needs a whole number from {} to {}", SCROLLBACK.0, SCROLLBACK.1)),
    }
}

/// What has keyboard focus on the page.
#[derive(Clone, PartialEq, Debug, Default)]
enum Field {
    #[default]
    Search,
    Item(Key),
    /// A project's 0 auto claude, 1 flags, 2 setup command, 3 worktree dir.
    Proj(PathBuf, u8),
    /// The theme picker (←/→ switch).
    Theme,
    /// Settings → Plugins' git URL field.
    PluginUrl,
}

/// A change to hand to the workspace once this view's update is over.
enum Apply {
    Settings(Key, Val),
    Theme(String),
    Project(PathBuf, Defaults),
    ResetLayout,
    Close,
    InstallPlugin(String),
    InstallFromCatalog(Box<crate::plugins::Entry>),
    /// Switches the plugin with this id on or off.
    TogglePlugin(String),
    /// Trust the plugin in this folder (a dialog first).
    TrustPlugin(PathBuf),
    ReloadPlugins,
    Host(HostAct),
}

/// Settings → Remote's buttons.
enum HostAct {
    Connect(String),
    /// Connect to it at every start, or no longer.
    AtStart(String),
    Rename(String),
    Forget(String),
    /// The Connect… dialog.
    Add,
    Check,
    LetIn,
    /// The paired machine with this `authorized_keys` line.
    ShutOut(String),
}

/// A project's defaults as text (what `Project::apply_defaults` takes).
#[derive(Clone, Default)]
struct Defaults {
    auto: bool,
    flags: String,
    setup: String,
    wt_dir: String,
}

impl Defaults {
    fn of(p: &Project) -> Self {
        Self {
            auto: p.auto_claude,
            flags: p.claude_args.iter().map(|a| crate::projects::flag_word(a)).collect::<Vec<_>>().join(" "),
            setup: p.setup_cmd.clone().unwrap_or_default(),
            wt_dir: p.worktrees_dir.as_deref().map(tilde).unwrap_or_default(),
        }
    }

    fn field(&mut self, i: u8) -> &mut String {
        match i {
            1 => &mut self.flags,
            2 => &mut self.setup,
            _ => &mut self.wt_dir,
        }
    }
}

pub struct SettingsView {
    workspace: WeakEntity<Workspace>,
    focus: FocusHandle,
    search: LineEdit,
    cat: Cat,
    form: Form,
    /// Built-in then user themes (id, theme), refreshed every render.
    themes: Vec<(String, &'static theme::Theme)>,
    /// The font list under a focused font field.
    font_scroll: ScrollHandle,
    mono_started: bool,
    /// Settings → Plugins' git URL being typed.
    plugin_url: LineEdit,
}

/// Which row has keyboard focus and the value being typed there (no gpui: unit-tested).
#[derive(Default)]
struct Form {
    field: Field,
    /// The text field being edited (number or project field): its buffer.
    edit: Option<LineEdit>,
    /// A typed value that was refused, shown under its row until the next edit.
    error: Option<(Field, String)>,
    /// Installed font families (read on the first render): what a font field accepts.
    fonts: Vec<String>,
    /// The monospaced ones among them (measured in the background once Settings opens): the code font's list.
    mono: Vec<String>,
    /// A font field's list: filtered by the typed text once something was typed, and its highlighted row.
    typed: bool,
    pick: usize,
}

/// The default family each font field falls back to when empty.
fn default_font(k: Key) -> &'static str {
    if k == Key::MonoFont { "JetBrains Mono" } else { "Inter" }
}

/// Whether `family` draws every character the same width: `i`, `m` and `W` advance alike.
fn is_monospaced(ts: &gpui::TextSystem, family: &str) -> bool {
    let id = ts.resolve_font(&gpui::font(family.to_string()));
    let size = gpui::px(16.); // unscaled: measured, never drawn
    let w = |c| ts.advance(id, size, c).map(|s| s.width);
    match (w('i'), w('m'), w('W')) {
        (Ok(i), Ok(m), Ok(big)) => {
            let same = |a: gpui::Pixels, b: gpui::Pixels| f32::from((a - b).abs()) < 0.01;
            same(i, m) && same(i, big)
        }
        _ => false,
    }
}

impl Focusable for SettingsView {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl SettingsView {
    pub fn new(workspace: WeakEntity<Workspace>, cx: &mut Context<Self>) -> Self {
        Self {
            workspace,
            focus: cx.focus_handle(),
            search: LineEdit::new(""),
            cat: Cat::General,
            form: Form::default(),
            themes: Vec::new(),
            font_scroll: ScrollHandle::new(),
            mono_started: false,
            plugin_url: LineEdit::new(""),
        }
    }

    /// Screenshot harness (`DIRIGENT_PERF_SETTINGS`): a category name selects it, `code font` / `interface font`
    /// also opens that field's font list, anything else is searched.
    pub fn harness(&mut self, what: &str, cx: &mut Context<Self>) {
        let k = match what {
            "code font" => Some(Key::MonoFont),
            "interface font" => Some(Key::UiFont),
            _ => None,
        };
        if let Some(k) = k {
            let _ = self.form.focus_field(Field::Item(k), &Settings::default(), &[]);
        }
        match CATS.iter().find(|(_, n)| n.eq_ignore_ascii_case(what)) {
            Some((c, _)) => self.cat = *c,
            None => self.search = LineEdit::new(what),
        }
        cx.notify();
    }

    fn query(&self) -> String {
        self.search.text.trim().to_lowercase()
    }

    fn hit(q: &str, texts: &[&str]) -> bool {
        q.is_empty() || q.split_whitespace().all(|w| texts.iter().any(|t| t.to_lowercase().contains(w)))
    }

    fn items_of(&self, cat: Cat, q: &str) -> Vec<&'static Item> {
        let name = CATS.iter().find(|(c, _)| *c == cat).map_or("", |(_, n)| *n);
        ITEMS
            .iter()
            .filter(|i| i.cat == cat && shown(i.key) && Self::hit(q, &[i.label, i.desc, name]))
            // A setting listed in two categories shows once in search results (one row has its keys): its first
            // matching row.
            .filter(|i| {
                q.is_empty()
                    || !ITEMS.iter().take_while(|f| !std::ptr::eq(*f, *i)).any(|f| {
                        let cat = CATS.iter().find(|(c, _)| *c == f.cat).map_or("", |(_, n)| *n);
                        f.key == i.key && shown(f.key) && Self::hit(q, &[f.label, f.desc, cat])
                    })
            })
            .collect()
    }

    fn projects_of(&self, projects: &[Project], q: &str) -> Vec<Project> {
        let mut v: Vec<Project> = projects
            .iter()
            .filter(|p| {
                Self::hit(q, &[&p.display(), &p.root.to_string_lossy(), "projects claude flags worktree setup"])
            })
            .cloned()
            .collect();
        v.sort_by(|a, b| b.pinned.cmp(&a.pinned).then(b.last_used.cmp(&a.last_used)));
        v
    }

    fn keys_of(q: &str) -> Vec<(String, &'static str)> {
        crate::keys::listed().filter(|(k, l)| Self::hit(q, &[k, l, "keyboard shortcuts keys"])).collect()
    }

    /// Categories shown: the selected one, or every one with hits while searching.
    fn shown(&self, projects: &[Project]) -> Vec<Cat> {
        let q = self.query();
        if q.is_empty() {
            return vec![self.cat];
        }
        CATS.iter().map(|(c, _)| *c).filter(|&c| self.has_hits(c, &q, projects)).collect()
    }

    fn has_hits(&self, c: Cat, q: &str, projects: &[Project]) -> bool {
        match c {
            Cat::Plugins => Self::hit(q, &["plugins extensions install themes file icons commands prompts scripts"]),
            Cat::Projects => !self.projects_of(projects, q).is_empty(),
            Cat::Remote => {
                Self::hit(q, &["remote hosts machines ssh pair pairing code connect"])
                    || !self.items_of(c, q).is_empty()
            }
            Cat::Browser => Self::hit(q, &["browser download chrome edge chromium web page own update remove"]),
            Cat::Keyboard => !Self::keys_of(q).is_empty(),
            Cat::Appearance => {
                Self::hit(q, &["appearance theme themes colors dark light contrast"])
                    || self.themes.iter().any(|(_, t)| Self::hit(q, &[&t.name]))
                    || !self.items_of(c, q).is_empty()
            }
            c => !self.items_of(c, q).is_empty(),
        }
    }

    /// Tab order: search, then every focusable row shown.
    fn fields(&self, projects: &[Project]) -> Vec<Field> {
        let q = self.query();
        let mut v = vec![Field::Search];
        for c in self.shown(projects) {
            match c {
                Cat::Plugins => v.push(Field::PluginUrl),
                Cat::Projects => {
                    for p in self.projects_of(projects, &q) {
                        v.extend((0..4).map(|i| Field::Proj(p.root.clone(), i)));
                    }
                }
                Cat::Keyboard => {}
                Cat::Appearance => {
                    v.push(Field::Theme);
                    v.extend(self.items_of(c, &q).iter().map(|i| Field::Item(i.key)));
                }
                c => v.extend(self.items_of(c, &q).iter().map(|i| Field::Item(i.key))),
            }
        }
        v
    }

    fn focus_field(&mut self, f: Field, s: &Settings, projects: &[Project]) -> Option<Apply> {
        self.form.focus_field(f, s, projects)
    }

    fn key(&mut self, ev: &KeyDownEvent, s: &Settings, projects: &[Project], cx: &mut Context<Self>) -> Option<Apply> {
        let ks = &ev.keystroke;
        let m = &ks.modifiers;
        let key = ks.key.as_str();
        cx.notify();
        if key == "tab"
            || (matches!(key, "down" | "up") && self.form.edit.is_none() && self.form.field != Field::Search)
            || (key == "down" && self.form.field == Field::Search)
        {
            let fields = self.fields(projects);
            let at = fields.iter().position(|f| *f == self.form.field).unwrap_or(0);
            let back = (key == "tab" && m.shift) || key == "up";
            let next = if back { (at + fields.len() - 1) % fields.len() } else { (at + 1) % fields.len() };
            return self.focus_field(fields[next].clone(), s, projects);
        }
        if key == "escape" {
            if self.form.edit.is_some() {
                self.form.edit = None; // drop the typed value
                self.form.error = None;
                return None;
            }
            if self.form.field == Field::Search && !self.search.text.is_empty() {
                self.search = LineEdit::new("");
                return None;
            }
            return Some(Apply::Close);
        }
        // A font field's list: arrows move through it, Enter takes the highlighted family.
        if let Some(list) = self.form.font_list().filter(|l| !l.is_empty()) {
            match key {
                "down" | "up" => {
                    let n = list.len();
                    self.form.pick =
                        if key == "down" { (self.form.pick + 1) % n } else { (self.form.pick + n - 1) % n };
                    self.font_scroll.scroll_to_item(self.form.pick);
                    return None;
                }
                "enter" => {
                    let value = list[self.form.pick.min(list.len() - 1)].1.clone();
                    return self.form.choose(value, s, projects);
                }
                _ => {}
            }
        }
        // Text: the search field or an edited value.
        let target = match self.form.field {
            Field::Search => Some(&mut self.search),
            Field::PluginUrl => Some(&mut self.plugin_url),
            _ => self.form.edit.as_mut(),
        };
        if let Some(edit) = target {
            return match edit.key(ks, cx) {
                Edit::Submit if self.form.field == Field::PluginUrl => self.install(),
                Edit::Submit if self.form.field != Field::Search => self.form.submit(s, projects),
                Edit::Changed => {
                    self.form.error = None;
                    (self.form.typed, self.form.pick) = (true, 0);
                    if self.form.field == Field::Search {
                        self.cat = self.shown(projects).first().copied().unwrap_or(self.cat);
                    }
                    None
                }
                _ => None,
            };
        }
        // Toggles and choices.
        match self.form.field.clone() {
            Field::Item(k) => {
                let next = match (get(s, k), &ITEMS.iter().find(|i| i.key == k)?.ctl) {
                    (Val::Bool(b), _) if matches!(key, "space" | "enter") => Val::Bool(!b),
                    (Val::Choice(i), Ctl::Choice(l)) if matches!(key, "right" | "space" | "enter") => {
                        Val::Choice((i + 1) % l.len())
                    }
                    (Val::Choice(i), Ctl::Choice(l)) if key == "left" => Val::Choice((i + l.len() - 1) % l.len()),
                    _ => return None,
                };
                Some(Apply::Settings(k, next))
            }
            Field::Proj(root, 0) if matches!(key, "space" | "enter") => {
                let p = projects.iter().find(|p| p.root == root)?;
                Some(Apply::Project(root, Defaults { auto: !p.auto_claude, ..Defaults::of(p) }))
            }
            Field::Theme if matches!(key, "left" | "right") => {
                let n = self.themes.len();
                let at = self.themes.iter().position(|(id, _)| *id == s.theme).unwrap_or(0);
                let next = if key == "left" { (at + n - 1) % n } else { (at + 1) % n };
                Some(Apply::Theme(self.themes.get(next)?.0.clone()))
            }
            _ => None,
        }
    }
}

impl Form {
    /// Moves keyboard focus; an edit in progress is committed first (or dropped with a note if refused).
    fn focus_field(&mut self, f: Field, s: &Settings, projects: &[Project]) -> Option<Apply> {
        let apply = self.commit(s, projects);
        (self.typed, self.pick) = (false, 0);
        self.edit = match &f {
            Field::Item(k) if typed(*k) => {
                let item = ITEMS.iter().find(|i| i.key == *k)?;
                Some(LineEdit::new(show(item, get(s, *k))))
            }
            Field::Proj(root, i @ 1..=3) => {
                let mut d = projects.iter().find(|p| &p.root == root).map(Defaults::of).unwrap_or_default();
                Some(LineEdit::new(std::mem::take(d.field(*i))))
            }
            _ => None,
        };
        self.field = f;
        apply
    }

    /// The edited field's value, if it changed and is valid.
    fn commit(&mut self, s: &Settings, projects: &[Project]) -> Option<Apply> {
        let edit = self.edit.take()?;
        match self.field.clone() {
            Field::Item(k) if matches!(k, Key::UiFont | Key::MonoFont | Key::Accent | Key::Ansi) => {
                match parse_text(k, &edit.text, &self.fonts, &self.mono) {
                    Ok(t) if Val::Text(t.clone().into()) != get(s, k) => Some(Apply::Settings(k, Val::Text(t.into()))),
                    Ok(_) => None,
                    Err(e) => {
                        let kept = show(ITEMS.iter().find(|i| i.key == k)?, get(s, k));
                        self.error = Some((
                            self.field.clone(),
                            format!("{e}: kept {}", if kept.is_empty() { "the default".into() } else { kept }),
                        ));
                        None
                    }
                }
            }
            Field::Item(k) => match parse_num(k, &edit.text) {
                Ok(n) if Val::Num(n) != get(s, k) => Some(Apply::Settings(k, Val::Num(n))),
                Ok(_) => None,
                Err(e) => {
                    self.error = Some((
                        self.field.clone(),
                        format!("{e}: kept {}", show(ITEMS.iter().find(|i| i.key == k)?, get(s, k))),
                    ));
                    None
                }
            },
            Field::Proj(root, i) => {
                let p = projects.iter().find(|p| p.root == root)?;
                let old = Defaults::of(p);
                let mut d = old.clone();
                *d.field(i) = edit.text.clone();
                (d.field(i) != old.clone().field(i)).then_some(Apply::Project(root, d))
            }
            Field::Search | Field::Theme | Field::PluginUrl => None,
        }
    }

    /// The focused font field's choices as (label, value): its default first (value empty), then the installed
    /// families (monospaced ones only for the code font), narrowed by the typed text once the user types.
    fn font_list(&self) -> Option<Vec<(String, String)>> {
        let Field::Item(k @ (Key::UiFont | Key::MonoFont)) = self.field else { return None };
        let edit = self.edit.as_ref()?;
        let q = if self.typed { edit.text.trim().to_lowercase() } else { String::new() };
        let fams = if k == Key::MonoFont && !self.mono.is_empty() { &self.mono } else { &self.fonts };
        let def = default_font(k);
        let first = (def.to_lowercase().contains(&q)).then(|| (format!("{def} (default)"), String::new()));
        Some(
            first
                .into_iter()
                .chain(
                    fams.iter()
                        .filter(|f| f.as_str() != def && f.to_lowercase().contains(&q))
                        .map(|f| (f.clone(), f.clone())),
                )
                .collect(),
        )
    }

    /// A family picked from the font list: applied like a typed one, the field stays focused.
    fn choose(&mut self, value: String, s: &Settings, projects: &[Project]) -> Option<Apply> {
        self.edit = Some(LineEdit::new(value));
        self.submit(s, projects)
    }

    /// Enter in a value, or a click anywhere on the page: the typed value is applied and the same field stays
    /// focused, showing the value as applied (not the one before it). Focus never moves by itself.
    fn submit(&mut self, s: &Settings, projects: &[Project]) -> Option<Apply> {
        let apply = self.commit(s, projects);
        let (mut s, mut projects) = (s.clone(), projects.to_vec());
        match &apply {
            Some(Apply::Settings(k, v)) => set(&mut s, *k, v.clone()),
            Some(Apply::Project(root, d)) => {
                if let Some(p) = projects.iter_mut().find(|p| &p.root == root) {
                    p.apply_defaults(
                        &Typed { auto: d.auto, flags: &d.flags, setup: &d.setup, wt_dir: &d.wt_dir },
                        &home(),
                    );
                }
            }
            _ => {}
        }
        self.focus_field(self.field.clone(), &s, &projects);
        apply
    }
}

/// Runs `f` on the view, then hands its change to the workspace (outside the view's update).
fn act(
    view: &WeakEntity<SettingsView>,
    ws: &WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut gpui::App,
    f: impl FnOnce(&mut SettingsView, &Settings, &[Project], &mut Context<SettingsView>) -> Option<Apply>,
) {
    let Some(w) = ws.upgrade() else { return };
    let (s, projects) = {
        let w = w.read(cx);
        (w.settings.clone(), w.projects.0.clone())
    };
    let Ok(apply) = view.update(cx, |v, cx| {
        cx.notify();
        f(v, &s, &projects, cx)
    }) else {
        return;
    };
    match apply {
        None => {}
        Some(Apply::InstallPlugin(url)) => w.update(cx, |w, cx| w.install_plugin(url, cx)),
        Some(Apply::InstallFromCatalog(e)) => w.update(cx, |w, cx| w.install_from_catalog(*e, cx)),
        Some(Apply::ReloadPlugins) => w.update(cx, |w, cx| {
            w.reload_plugins(cx);
            w.plugin_catalog = None;
            w.fetch_catalog(cx);
        }),
        Some(Apply::TrustPlugin(dir)) => w.update(cx, |w, cx| w.plugin_trust(dir, cx)),
        Some(Apply::TogglePlugin(id)) => w.update(cx, |w, cx| {
            w.change_settings(
                |s| match s.plugins_disabled.iter().position(|d| *d == id) {
                    Some(i) => drop(s.plugins_disabled.remove(i)),
                    None => s.plugins_disabled.push(id),
                },
                cx,
            )
        }),
        Some(Apply::Host(a)) => w.update(cx, |w, cx| match a {
            HostAct::Connect(h) => w.connect_remote(h, window, cx),
            HostAct::AtStart(h) => {
                w.change_settings(|s| s.remote_start = if s.remote_start == h { "last".into() } else { h }, cx)
            }
            HostAct::Rename(h) => w.open_host_rename(h, window, cx),
            HostAct::Forget(h) => w.ask_forget_host(&h, window, cx),
            HostAct::Add => {
                w.open_connect(cx);
                w.focus_dialog(window, cx);
            }
            HostAct::Check => {
                w.probe_hosts(cx);
                w.read_paired(cx);
            }
            HostAct::LetIn => w.open_let_in(window, cx),
            HostAct::ShutOut(line) => {
                let m = w.paired.iter().flatten().flatten().find(|m| m.line == line).cloned();
                if let Some(m) = m {
                    w.ask_shut_out(m, window, cx);
                }
            }
        }),
        Some(Apply::Close) => w.update(cx, |w, cx| w.close_overlay(window, cx)),
        Some(Apply::Settings(k, v)) => w.update(cx, |w, cx| w.change_settings(|s| set(s, k, v), cx)),
        Some(Apply::Theme(id)) => w.update(cx, |w, cx| w.change_settings(|s| s.theme = id, cx)),
        Some(Apply::ResetLayout) => w.update(cx, |w, cx| w.change_settings(|s| s.layout = Layout::default(), cx)),
        Some(Apply::Project(root, d)) => w.update(cx, |w, cx| {
            let typed = Typed { auto: d.auto, flags: &d.flags, setup: &d.setup, wt_dir: &d.wt_dir };
            w.set_project_defaults(&root, &typed, cx)
        }),
    }
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme::get();
        if self.form.fonts.is_empty() {
            self.form.fonts = window.text_system().all_font_names();
        }
        if !self.mono_started {
            // Resolving every family takes a moment: off the UI thread, the code font's list fills in after.
            self.mono_started = true;
            let (ts, fonts) = (cx.text_system().clone(), self.form.fonts.clone());
            cx.spawn(async move |this, cx| {
                let mono = cx
                    .background_spawn(
                        async move { fonts.into_iter().filter(|f| is_monospaced(&ts, f)).collect::<Vec<_>>() },
                    )
                    .await;
                let _ = this.update(cx, |v, cx| {
                    v.form.mono = mono;
                    cx.notify();
                });
            })
            .detach();
        }
        let Some(w) = self.workspace.upgrade() else { return div().into_any_element() };
        let (s, notes, file, projects) = {
            let w = w.read(cx);
            self.themes = theme::builtins()
                .iter()
                .map(|&(id, t)| (id.to_string(), t))
                .chain(w.user_themes.iter().map(|u| (u.id.clone(), u.theme)))
                .collect();
            (w.settings.clone(), w.settings_notes.clone(), w.settings_path.clone(), w.projects.0.clone())
        };
        let (view, ws) = (cx.entity().downgrade(), self.workspace.clone());
        let q = self.query();
        let shown = self.shown(&projects);

        let header = ui::overlay_header()
            .gap(z(space::SM))
            .px(z(space::LG))
            .child(ui::icon(icon::SETTINGS, 13., t.text.muted))
            .child(div().text_size(z(text_size::SM)).font_weight(FontWeight::MEDIUM).child("Settings"))
            .child(div().min_w_0().truncate().text_size(z(text_size::XS)).text_color(t.text.dim).child(tilde(&file)))
            .child(div().flex_1())
            .child(ui::hint("Esc to close"));

        let search = {
            let (view, ws) = (view.clone(), ws.clone());
            div()
                .id("settings-search")
                .flex()
                .items_center()
                .gap(z(space::SM))
                .px(z(space::LG))
                .py(z(space::MD))
                .border_b_1()
                .border_color(t.border.subtle)
                .child(ui::icon(icon::SEARCH, 13., t.text.dim))
                .child(div().flex_1().max_w(z(480.)).child(ui::text_input(
                    &self.search,
                    self.form.field == Field::Search,
                    "Search settings",
                )))
                .on_click(move |_: &ClickEvent, window, cx| {
                    act(&view, &ws, window, cx, |v, s, p, _| v.focus_field(Field::Search, s, p))
                })
        };

        let nav = div().flex_none().w(z(180.)).py(z(space::MD)).border_r_1().border_color(t.border.subtle).children(
            CATS.iter().map(|&(c, name)| {
                let selected = if q.is_empty() { c == self.cat } else { shown.first() == Some(&c) };
                let dim = !q.is_empty() && !shown.contains(&c);
                let (view, ws) = (view.clone(), ws.clone());
                div()
                    .id(name)
                    .mx(z(space::SM))
                    .px(z(space::MD))
                    .h(z(height::LIST_ROW + 4.))
                    .flex()
                    .items_center()
                    .rounded(z(radius::MD))
                    .cursor_pointer()
                    .text_size(z(text_size::SM))
                    .text_color(if dim {
                        t.text.faint
                    } else if selected {
                        t.text.primary
                    } else {
                        t.text.muted
                    })
                    .when(selected, |d| d.bg(t.bg.selected))
                    .when(!selected, |d| d.hover(|s| s.bg(t.bg.hover)))
                    .child(name)
                    .on_click(move |_: &ClickEvent, window, cx| {
                        act(&view, &ws, window, cx, |v, s, p, _| {
                            v.search = LineEdit::new("");
                            v.cat = c;
                            v.focus_field(Field::Search, s, p)
                        })
                    })
            }),
        );

        let mut rows: Vec<gpui::AnyElement> = Vec::new();
        if !notes.is_empty() {
            rows.push(
                div()
                    .mb(z(space::LG))
                    .p(z(space::MD))
                    .flex()
                    .gap(z(space::SM))
                    .rounded(z(radius::MD))
                    .border_1()
                    .border_color(t.state.needs_you)
                    .text_size(z(text_size::SM))
                    .child(ui::icon(icon::WARNING, 13., t.state.needs_you))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(z(space::XXS))
                            .children(notes.iter().map(|n| div().child(n.clone()))),
                    )
                    .into_any_element(),
            );
        }
        if shown.is_empty() {
            rows.push(ui::note("No setting matches.").into_any_element());
        }
        for &c in &shown {
            let name = CATS.iter().find(|(x, _)| *x == c).map_or("", |(_, n)| *n);
            rows.push(
                div()
                    .pt(z(space::MD))
                    .pb(z(space::XS))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(name)
                    .into_any_element(),
            );
            match c {
                Cat::Plugins => {
                    if w.read(cx).plugin_catalog.is_none() {
                        let ws = ws.clone();
                        cx.defer(move |cx| {
                            let _ = ws.update(cx, |w, cx| w.fetch_catalog(cx));
                        });
                    }
                    rows.extend(self.plugins_section(&w, &file, &s, &view, &ws, cx));
                    rows.extend(Self::catalog_section(&w, &view, &ws, cx));
                }
                Cat::Projects => {
                    let list = self.projects_of(&projects, &q);
                    if list.is_empty() {
                        rows.push(
                            ui::note(crate::keys::sub(
                                "No projects yet: open a session from the picker (Ctrl+Shift+T).",
                            ))
                            .into_any_element(),
                        );
                    }
                    for p in list {
                        rows.push(self.project_card(&p, &view, &ws));
                    }
                }
                Cat::Appearance => {
                    rows.push(
                        div()
                            .pb(z(space::SM))
                            .text_size(z(text_size::XS))
                            .text_color(t.text.dim)
                            .child(format!(
                                "Applies at once (←/→ when focused). Own themes: JSON files in {}, any token left out comes from Slate.",
                                tilde(&crate::settings::themes_dir(&file))
                            ))
                            .into_any_element(),
                    );
                    let focused = self.form.field == Field::Theme;
                    rows.push(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(z(space::LG))
                            .p(z(space::XS))
                            .rounded(z(radius::LG))
                            .border_1()
                            .border_color(if focused { t.accent } else { gpui::transparent_black().into() })
                            .children(
                                self.themes
                                    .iter()
                                    .filter(|(_, c)| Self::hit(&q, &[&c.name, "appearance theme"]))
                                    .map(|(id, c)| theme_card(id, c, *id == s.theme, &view, &ws)),
                            )
                            .into_any_element(),
                    );
                    for item in self.items_of(c, &q) {
                        rows.push(self.item_row(item, &s, &view, &ws));
                    }
                }
                Cat::Keyboard => {
                    rows.push(
                        div()
                            .pb(z(space::SM))
                            .text_size(z(text_size::XS))
                            .text_color(t.text.dim)
                            .child("Read-only for now: rebinding comes later.")
                            .into_any_element(),
                    );
                    for (k, l) in Self::keys_of(&q) {
                        rows.push(
                            div()
                                .flex()
                                .items_center()
                                .gap(z(space::LG))
                                .py(z(space::XS + 1.))
                                .border_b_1()
                                .border_color(t.border.subtle)
                                .text_size(z(text_size::SM))
                                .child(div().flex_1().text_color(t.text.muted).child(l))
                                .child(
                                    div()
                                        .flex_none()
                                        .px(z(space::SM))
                                        .rounded(z(radius::SM))
                                        .bg(t.bg.elevated)
                                        .text_size(z(text_size::XS))
                                        .child(k),
                                )
                                .into_any_element(),
                        );
                    }
                }
                Cat::Browser => rows.push(Self::browser_card(&ws, cx)),
                c => {
                    if c == Cat::Remote {
                        rows.extend(Self::hosts_section(&w, &s, &view, &ws, cx));
                    }
                    for item in self.items_of(c, &q) {
                        rows.push(self.item_row(item, &s, &view, &ws));
                    }
                    if c == Cat::Layout {
                        rows.push(Self::reset_layout(s.layout != Layout::default(), &view, &ws));
                    }
                }
            }
        }

        let (view2, ws2) = (view.clone(), ws.clone());
        let (view3, ws3) = (view.clone(), ws.clone());
        div()
            .id("settings")
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .bg(t.bg.base)
            .text_color(t.text.primary)
            .on_key_down(move |ev: &KeyDownEvent, window, cx| {
                act(&view2, &ws2, window, cx, |v, s, p, cx| v.key(ev, s, p, cx));
                cx.stop_propagation();
            })
            // A click anywhere commits a value being edited; focus stays (a control's own click then moves it).
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                act(&view3, &ws3, window, cx, |v, s, p, _| v.form.submit(s, p))
            })
            .child(header)
            .child(search)
            .child(
                div().flex().flex_1().min_h_0().child(nav).child(
                    div()
                        .id("settings-rows")
                        .flex_1()
                        .min_w_0()
                        .overflow_y_scroll()
                        .px(z(space::XL))
                        .py(z(space::MD))
                        .child(div().max_w(z(820.)).flex().flex_col().children(rows)),
                ),
            )
            .into_any_element()
    }
}

impl SettingsView {
    /// The typed URL, handed to the workspace to clone (the field empties).
    fn install(&mut self) -> Option<Apply> {
        let url = self.plugin_url.text.trim().to_string();
        (!url.is_empty()).then(|| {
            self.plugin_url = LineEdit::new("");
            Apply::InstallPlugin(url)
        })
    }

    /// Settings → Plugins: the install row, the last install's outcome, a card per installed plugin.
    fn plugins_section(
        &self,
        w: &gpui::Entity<Workspace>,
        file: &std::path::Path,
        s: &Settings,
        view: &WeakEntity<SettingsView>,
        ws: &WeakEntity<Workspace>,
        cx: &gpui::App,
    ) -> Vec<gpui::AnyElement> {
        let t = theme::get();
        let (plugins, status) = {
            let w = w.read(cx);
            (w.plugins.clone(), w.plugin_status.clone())
        };
        let dir = crate::plugins::dir(file);
        let mut rows = vec![
            div()
                .pb(z(space::SM))
                .text_size(z(text_size::XS))
                .text_color(t.text.dim)
                .child(format!(
                    "Themes, file icons, commands, hooks and prompts from the folders in {}, each with a {}. Commands \
                     and prompts show in the Command Center (Ctrl+Shift+P); a plugin runs nothing until you trust it. \
                     Remove one by deleting its folder.",
                    tilde(&dir),
                    crate::plugins::MANIFEST
                ))
                .into_any_element(),
        ];
        let focused = self.form.field == Field::PluginUrl;
        let can_install = !self.plugin_url.text.trim().is_empty();
        let (view_f, ws_f) = (view.clone(), ws.clone());
        let (view_i, ws_i) = (view.clone(), ws.clone());
        let (view_r, ws_r) = (view.clone(), ws.clone());
        rows.push(
            div()
                .flex()
                .items_center()
                .gap(z(space::SM))
                .child(
                    div()
                        .id("plugin-url")
                        .flex_1()
                        .max_w(z(420.))
                        .cursor_text()
                        .child(ui::text_input(
                            &self.plugin_url,
                            focused,
                            "Git URL, such as https://github.com/you/dirigent-dusk",
                        ))
                        .on_click(move |_: &ClickEvent, window, cx| {
                            act(&view_f, &ws_f, window, cx, |v, s, p, _| v.focus_field(Field::PluginUrl, s, p))
                        }),
                )
                .child(ui::button("plugin-install", "Install", true, can_install).when(can_install, |d| {
                    d.on_click(move |_: &ClickEvent, window, cx| {
                        act(&view_i, &ws_i, window, cx, |v, _, _, _| v.install())
                    })
                }))
                .child(
                    ui::button("plugin-reload", "Reload", false, true)
                        .tooltip(tip("Read the plugins folder and the website's catalog again"))
                        .on_click(move |_: &ClickEvent, window, cx| {
                            act(&view_r, &ws_r, window, cx, |_, _, _, _| Some(Apply::ReloadPlugins))
                        }),
                )
                .child(ui::button("plugin-folder", "Open folder", false, true).on_click(move |_: &ClickEvent, _, _| {
                    let _ = std::fs::create_dir_all(&dir);
                    crate::workspace::open_folder(dir.clone());
                }))
                .into_any_element(),
        );
        if let Some(status) = status {
            let (text, color) = match status {
                Ok(m) => (m, t.text.dim),
                Err(e) => (e, t.state.error),
            };
            rows.push(
                div().pt(z(space::SM)).text_size(z(text_size::XS)).text_color(color).child(text).into_any_element(),
            );
        }
        if plugins.is_empty() {
            rows.push(ui::note("No plugins installed.").px_0().into_any_element());
        }
        for p in plugins {
            let on = !s.plugins_disabled.contains(&p.id);
            let chips = counts(&[
                (p.themes.len(), "theme", "themes"),
                (p.icons.len(), "file icon", "file icons"),
                (p.commands.len(), "command", "commands"),
                (p.prompts.len(), "prompt", "prompts"),
                (p.hooks.len(), "hook", "hooks"),
                (p.status.len(), "status bar item", "status bar items"),
            ]);
            let (view_t, ws_t, id) = (view.clone(), ws.clone(), p.id.clone());
            // None: runs nothing; Some(true): trusted as its files are now.
            let trusted = (!p.fingerprint.is_empty()).then(|| s.plugins_trusted.get(&p.id) == Some(&p.fingerprint));
            let (view_tr, ws_tr, pdir) = (view.clone(), ws.clone(), p.dir.clone());
            let actions = div()
                .flex()
                .flex_col()
                .items_end()
                .gap(z(space::SM))
                .child(
                    div()
                        .id(gpui::ElementId::Name(format!("plugin-on-{}", p.id).into()))
                        .flex()
                        .items_center()
                        .gap(z(space::SM))
                        .cursor_pointer()
                        .text_size(z(text_size::SM))
                        .text_color(if on { t.text.primary } else { t.text.muted })
                        .child(ui::check_box(on))
                        .child("Enabled")
                        .on_click(move |_: &ClickEvent, window, cx| {
                            let id = id.clone();
                            act(&view_t, &ws_t, window, cx, |_, _, _, _| Some(Apply::TogglePlugin(id)))
                        }),
                )
                .children(match trusted {
                    None => None,
                    Some(true) => Some(
                        div()
                            .flex()
                            .items_center()
                            .gap(z(space::XS))
                            .text_size(z(text_size::XS))
                            .text_color(t.text.dim)
                            .child(ui::icon(icon::CHECK, 12., t.text.dim))
                            .child("Trusted")
                            .into_any_element(),
                    ),
                    Some(false) => Some(
                        ui::button("plugin-trust", "Trust…", false, true)
                            .tooltip(tip("It runs commands on your computer: see which ones, then trust it"))
                            .on_click(move |_: &ClickEvent, window, cx| {
                                let dir = pdir.clone();
                                act(&view_tr, &ws_tr, window, cx, |_, _, _, _| Some(Apply::TrustPlugin(dir)))
                            })
                            .into_any_element(),
                    ),
                });
            let mut pics: Vec<gpui::AnyElement> = p.screenshots.iter().map(|s| shot(s.clone())).collect();
            pics.extend(p.themes.iter().map(|u| theme_preview(u.theme)));
            let mut icons: Vec<std::path::PathBuf> = p.icons.values().cloned().collect();
            icons.sort();
            icons.dedup();
            // No icon of its own: one of its file icons stands for it.
            let picture = p.icon.clone().or_else(|| icons.first().cloned());
            rows.push(card(
                &p.id,
                tile(picture, &p.name, if on { 1. } else { 0.5 }),
                (p.name, p.version, p.id.clone()),
                p.description,
                chips,
                p.notes,
                actions.into_any_element(),
                (pics, icons),
            ));
        }
        rows
    }

    /// Settings → Plugins → Available: the website's catalog, each with Install, Update or Installed.
    fn catalog_section(
        w: &gpui::Entity<Workspace>,
        view: &WeakEntity<SettingsView>,
        ws: &WeakEntity<Workspace>,
        cx: &gpui::App,
    ) -> Vec<gpui::AnyElement> {
        let t = theme::get();
        let (catalog, installed) = {
            let w = w.read(cx);
            let installed: Vec<(String, String)> =
                w.plugins.iter().map(|p| (p.id.clone(), p.version.clone())).collect();
            (w.plugin_catalog.clone(), installed)
        };
        let mut rows = vec![
            div()
                .pt(z(space::LG))
                .pb(z(space::XS))
                .text_size(z(text_size::SM))
                .font_weight(FontWeight::MEDIUM)
                .child("Available")
                .into_any_element(),
        ];
        let entries = match catalog {
            None => {
                rows.push(ui::note("Loading the catalog…").px_0().into_any_element());
                return rows;
            }
            Some(Err(e)) => {
                rows.push(
                    div()
                        .text_size(z(text_size::XS))
                        .text_color(t.state.error)
                        .child(format!("Couldn't load the catalog ({}): {e}", crate::plugins::catalog_url()))
                        .into_any_element(),
                );
                return rows;
            }
            Some(Ok(entries)) => entries,
        };
        if entries.is_empty() {
            rows.push(ui::note("The catalog is empty.").px_0().into_any_element());
        }
        let cache = {
            let w = w.read(cx);
            crate::plugins::catalog_cache(&crate::plugins::dir(&w.settings_path))
        };
        for e in entries {
            let have = installed.iter().find(|(id, _)| *id == e.id).map(|(_, v)| v.clone());
            let (label, enabled) = match &have {
                None => ("Install", true),
                Some(v) if *v != e.version => ("Update", true),
                Some(_) => ("Installed", false),
            };
            let mut chips = counts(&[
                (e.themes.len(), "theme", "themes"),
                (e.icons, "file icon", "file icons"),
                (e.commands.len(), "command", "commands"),
                (e.prompts.len(), "prompt", "prompts"),
                (e.hooks.len(), "hook", "hooks"),
                (e.status.len(), "status bar item", "status bar items"),
            ]);
            if !(e.commands.is_empty() && e.hooks.is_empty() && e.status.is_empty()) {
                chips.push("runs commands: asks first".into());
            }
            let pics: Vec<gpui::AnyElement> =
                e.screenshots.iter().filter_map(|r| e.cached(&cache, r)).map(shot).collect();
            let icons: Vec<std::path::PathBuf> = e.preview.iter().filter_map(|r| e.cached(&cache, r)).collect();
            let icon =
                (!e.icon.is_empty()).then(|| e.cached(&cache, &e.icon)).flatten().or_else(|| icons.first().cloned());
            let (view, ws, entry) = (view.clone(), ws.clone(), Box::new(e.clone()));
            let action = ui::button("catalog-get", label, enabled, enabled)
                .when(enabled, |d| {
                    d.on_click(move |_: &ClickEvent, window, cx| {
                        let entry = entry.clone();
                        act(&view, &ws, window, cx, |_, _, _, _| Some(Apply::InstallFromCatalog(entry)))
                    })
                })
                .into_any_element();
            let mut description = e.description.clone();
            if !e.themes.is_empty() {
                description.push_str(&format!(" · Themes: {}", e.themes.join(", ")));
            }
            rows.push(card(
                &format!("catalog-{}", e.id),
                tile(icon, &e.name, 1.),
                (e.name, e.version, e.id),
                description,
                chips,
                Vec::new(),
                action,
                (pics, icons),
            ));
        }
        rows
    }

    fn browser_card(ws: &WeakEntity<Workspace>, cx: &gpui::App) -> gpui::AnyElement {
        let t = theme::get();
        div()
            .flex()
            .flex_col()
            .gap(z(space::MD))
            .p(z(space::LG))
            .rounded(z(radius::LG))
            .border_1()
            .border_color(t.border.subtle)
            .bg(t.bg.elevated)
            .child(div().flex().items_center().gap(z(space::MD)).child(ui::icon(icon::GLOBE, 15., t.text.muted)).child(
                div().text_size(z(text_size::SM)).font_weight(FontWeight::MEDIUM).child("Dirigent's own browser"),
            ))
            .child(div().text_size(z(text_size::XS)).text_color(t.text.dim).child(
                "Chrome without a window, only for the built-in browser: with it you need no Chrome or Edge installed. \
                 Once downloaded it is used instead of an installed one, with sign-ins of its own. It is kept up to \
                 date while \"Check for updates\" in General is on.",
            ))
            .child(crate::browser_own::controls(ws, cx))
            .into_any_element()
    }

    /// Settings → Remote: the saved hosts, and letting a machine in.
    fn hosts_section(
        w: &gpui::Entity<Workspace>,
        s: &Settings,
        view: &WeakEntity<SettingsView>,
        ws: &WeakEntity<Workspace>,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::AnyElement> {
        let t = theme::get();
        let run = |a: fn(String) -> HostAct, h: &str| {
            let (view, ws, h) = (view.clone(), ws.clone(), h.to_string());
            move |_: &ClickEvent, window: &mut Window, cx: &mut gpui::App| {
                act(&view, &ws, window, cx, |_, _, _, _| Some(Apply::Host(a(h.clone()))))
            }
        };
        let hosts: Vec<_> = {
            let w = w.read(cx);
            let host = |h: &String| (h.clone(), w.host_name(h), w.host_status.get(h).copied(), w.forget_asks(h));
            w.remote_hosts.iter().map(host).collect()
        };
        // Asked once; after that Check again.
        if hosts.iter().any(|(_, _, s, _)| s.is_none()) {
            let ws = ws.clone();
            cx.defer(move |cx| drop(ws.update(cx, |w, cx| w.probe_hosts(cx))));
        }
        let mut rows = vec![
            div()
                .text_size(z(text_size::XS))
                .text_color(t.text.dim)
                .child(
                    "Machines whose Dirigent you connected to from here. A new one: connect to it once, by its ssh \
                     address or with a pairing code.",
                )
                .into_any_element(),
            div()
                .flex()
                .gap(z(space::SM))
                .py(z(space::MD))
                .child(ui::button("hosts-add", "Connect…", true, true).on_click(run(|_| HostAct::Add, "")))
                .child(ui::button("hosts-check", "Check again", false, true).on_click(run(|_| HostAct::Check, "")))
                .into_any_element(),
        ];
        for (host, name, status, asks) in hosts {
            let at_start = s.remote_start == host;
            let named = name != host;
            let top = div()
                .flex()
                .items_center()
                .gap(z(space::MD))
                .child(ui::icon(icon::SERVER, 15., t.text.muted))
                .child(
                    div().min_w_0().truncate().text_size(z(text_size::SM)).font_weight(FontWeight::MEDIUM).child(name),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(z(text_size::XS))
                        .text_color(t.text.dim)
                        .when(named, |d| d.child(host.clone())),
                )
                .child(crate::workspace::host_status(status.as_ref()));
            let bottom = div()
                .flex()
                .items_center()
                .gap(z(space::SM))
                .child(
                    div()
                        .id("at-start")
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(z(space::SM))
                        .cursor_pointer()
                        .text_size(z(text_size::SM))
                        .text_color(if at_start { t.text.primary } else { t.text.muted })
                        .child(ui::check_box(at_start))
                        .child("At start")
                        .tooltip(tip("Connect to it every time Dirigent starts"))
                        .on_click(run(HostAct::AtStart, &host)),
                )
                .child(div().flex_1())
                .child(
                    ui::button("forget", if asks { "Forget…" } else { "Forget" }, false, true)
                        .tooltip(tip("Take it off this list. Its ssh key stays as it is"))
                        .on_click(run(HostAct::Forget, &host)),
                )
                .child(ui::button("rename", "Rename…", false, true).on_click(run(HostAct::Rename, &host)))
                .child(ui::button("connect", "Connect", false, true).on_click(run(HostAct::Connect, &host)));
            rows.push(
                div()
                    // Its own id scope for the buttons.
                    .id(gpui::ElementId::Name(format!("host-{host}").into()))
                    .flex()
                    .flex_col()
                    .gap(z(space::MD))
                    .mb(z(space::SM))
                    .p(z(space::LG))
                    .rounded(z(radius::LG))
                    .border_1()
                    .border_color(t.border.subtle)
                    .bg(t.bg.elevated)
                    .child(top)
                    .child(bottom)
                    .into_any_element(),
            );
        }
        rows.push(
            div()
                .flex()
                .items_center()
                .gap(z(space::LG))
                .py(z(space::MD))
                .border_b_1()
                .border_color(t.border.subtle)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(z(space::XXS))
                        .child(
                            div()
                                .text_size(z(text_size::SM))
                                .font_weight(FontWeight::MEDIUM)
                                .child("Let a machine connect here"),
                        )
                        .child(div().text_size(z(text_size::XS)).text_color(t.text.dim).child(
                            "Type the pairing code it shows; it can then drive the sessions here, but gets no \
                             shell of its own over ssh.",
                        )),
                )
                .child(ui::button("let-in", "Let a machine in…", false, s.remote_accept).map(
                    |b| match s.remote_accept {
                        true => b.on_click(run(|_| HostAct::LetIn, "")),
                        false => b.tooltip(tip("Turn on \"Other machines can connect here\" first")),
                    },
                ))
                .into_any_element(),
        );
        match w.read(cx).paired.clone() {
            None => {
                let ws = ws.clone();
                cx.defer(move |cx| drop(ws.update(cx, |w, cx| w.read_paired(cx))));
            }
            Some(Err(e)) => rows.push(
                div()
                    .py(z(space::SM))
                    .text_size(z(text_size::XS))
                    .text_color(t.state.error)
                    .child(format!("Machines let in here: {e}"))
                    .into_any_element(),
            ),
            Some(Ok(machines)) => {
                if !machines.is_empty() {
                    rows.push(
                        div()
                            .pt(z(space::MD))
                            .text_size(z(text_size::XS))
                            .text_color(t.text.dim)
                            .child("Let in with a code:")
                            .into_any_element(),
                    );
                }
                rows.extend(machines.into_iter().map(|m| {
                    div()
                        .id(gpui::ElementId::Name(format!("paired-{}", m.line).into()))
                        .flex()
                        .items_center()
                        .gap(z(space::MD))
                        .mt(z(space::SM))
                        .px(z(space::LG))
                        .py(z(space::MD))
                        .rounded(z(radius::LG))
                        .border_1()
                        .border_color(t.border.subtle)
                        .bg(t.bg.elevated)
                        .child(ui::icon(icon::SERVER, 15., t.text.muted))
                        .child(div().flex_1().min_w_0().truncate().text_size(z(text_size::SM)).child(m.name))
                        .child(ui::button("shut-out", "Remove…", false, true).on_click(run(HostAct::ShutOut, &m.line)))
                        .into_any_element()
                }))
            }
        }
        rows
    }

    /// The reset button: off (faint) when the value already is the default.
    fn reset(id: gpui::ElementId, enabled: bool) -> gpui::Stateful<gpui::Div> {
        let t = theme::get();
        div()
            .id(id)
            .flex_none()
            .size(z(24.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(z(radius::MD))
            .child(ui::icon(icon::RESTART, 13., if enabled { t.text.muted } else { t.text.faint }))
            .when(enabled, |d| d.cursor_pointer().hover(|s| s.bg(t.bg.hover)).tooltip(tip("Reset to default")))
            .when(!enabled, |d| d.cursor_not_allowed())
    }

    /// "Reset layout": every panel back to its default dock, both widths to their defaults.
    fn reset_layout(enabled: bool, view: &WeakEntity<SettingsView>, ws: &WeakEntity<Workspace>) -> gpui::AnyElement {
        let t = theme::get();
        let (view, ws) = (view.clone(), ws.clone());
        div()
            .pt(z(space::MD))
            .flex()
            .child(
                div()
                    .id("reset-layout")
                    .flex()
                    .items_center()
                    .gap(z(space::SM))
                    .px(z(space::MD))
                    .h(z(height::LIST_ROW + space::XS))
                    .rounded(z(radius::MD))
                    .border_1()
                    .border_color(t.border.subtle)
                    .text_size(z(text_size::SM))
                    .text_color(if enabled { t.text.primary } else { t.text.faint })
                    .child(ui::icon(icon::RESTART, 13., if enabled { t.text.muted } else { t.text.faint }))
                    .child("Reset layout")
                    .when(!enabled, |d| d.cursor_not_allowed())
                    .when(enabled, |d| {
                        d.cursor_pointer()
                            .hover(|s| s.bg(t.bg.hover))
                            .tooltip(tip("Sessions left, the other panels right, default widths"))
                            .on_click(move |_: &ClickEvent, window, cx| {
                                act(&view, &ws, window, cx, |_, _, _, _| Some(Apply::ResetLayout))
                            })
                    }),
            )
            .into_any_element()
    }

    fn row_text(label: String, desc: &str, default: String, error: Option<&String>, focused: bool) -> gpui::Div {
        let t = theme::get();
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(z(space::XXS))
            .child(
                div()
                    .text_size(z(text_size::SM))
                    .text_color(if focused { t.accent } else { t.text.primary })
                    .font_weight(FontWeight::MEDIUM)
                    .child(label),
            )
            .child(div().text_size(z(text_size::XS)).text_color(t.text.dim).child(desc.to_string()))
            .child(div().text_size(z(text_size::XS)).text_color(t.text.dim).child(default))
            .children(error.map(|e| div().text_size(z(text_size::XS)).text_color(t.state.error).child(e.clone())))
    }

    fn item_row(
        &self,
        item: &'static Item,
        s: &Settings,
        view: &WeakEntity<SettingsView>,
        ws: &WeakEntity<Workspace>,
    ) -> gpui::AnyElement {
        let t = theme::get();
        let (val, def) = (get(s, item.key), get(&Settings::default(), item.key));
        let field = Field::Item(item.key);
        let focused = self.form.field == field;
        let error = self.form.error.as_ref().filter(|(f, _)| *f == field).map(|(_, e)| e);
        let focus_click = |view: WeakEntity<SettingsView>, ws: WeakEntity<Workspace>, f: Field| {
            move |_: &ClickEvent, window: &mut Window, cx: &mut gpui::App| {
                act(&view, &ws, window, cx, |v, s, p, _| v.focus_field(f.clone(), s, p))
            }
        };
        let control: gpui::AnyElement = match &item.ctl {
            Ctl::Toggle => {
                let on = val == Val::Bool(true);
                let (view, ws) = (view.clone(), ws.clone());
                div()
                    .id(item.label)
                    .p(z(space::XS))
                    .rounded(z(radius::SM))
                    .cursor_pointer()
                    .when(focused, |d| d.border_1().border_color(t.accent))
                    .child(ui::switch("switch", on))
                    .on_click(move |_: &ClickEvent, window, cx| {
                        let k = item.key;
                        act(&view, &ws, window, cx, |v, s, p, _| {
                            v.focus_field(Field::Item(k), s, p);
                            Some(Apply::Settings(k, Val::Bool(!on)))
                        })
                    })
                    .into_any_element()
            }
            Ctl::Choice(labels) => {
                let Val::Choice(cur) = val else { return div().into_any_element() };
                segmented()
                    .when(focused, |d| d.border_color(t.accent))
                    .children(labels.iter().enumerate().map(|(i, l)| {
                        let (view, ws, k) = (view.clone(), ws.clone(), item.key);
                        segment(l, *l, i == cur, true).on_click(move |_: &ClickEvent, window, cx| {
                            act(&view, &ws, window, cx, |v, s, p, _| {
                                v.focus_field(Field::Item(k), s, p);
                                Some(Apply::Settings(k, Val::Choice(i)))
                            })
                        })
                    }))
                    .into_any_element()
            }
            Ctl::Number | Ctl::Text(_) => {
                let hint = if let Ctl::Text(h) = item.ctl { h } else { "" };
                let shown = match (&self.form.edit, focused) {
                    (Some(e), true) => ui::text_input(e, true, hint),
                    _ => ui::text_input(&LineEdit::new(show(item, val.clone())), false, hint),
                };
                // The accent in use: the theme's own while the field is empty.
                let swatch = (item.key == Key::Accent).then(|| {
                    let own = val == Val::Text("".into());
                    div()
                        .id("accent-swatch")
                        .tooltip(tip(if own { "The theme's own accent" } else { "Your accent" }))
                        .flex_none()
                        .size(z(14.))
                        .rounded(z(radius::SM))
                        .border_1()
                        .border_color(t.border.strong)
                        .bg(t.accent)
                });
                // The 16 colors in use, normal over bright.
                let palette = (item.key == Key::Ansi).then(|| {
                    let own = val == Val::Text("".into());
                    div()
                        .id("ansi-swatches")
                        .tooltip(tip(if own { "The theme's ANSI colors" } else { "Your ANSI colors" }))
                        .flex_none()
                        .flex()
                        .flex_col()
                        .children(
                            t.terminal
                                .ansi
                                .chunks(8)
                                .map(|row| div().flex().children(row.iter().map(|c| div().size(z(7.)).bg(*c)))),
                        )
                        .rounded(z(radius::SM))
                        .overflow_hidden()
                        .border_1()
                        .border_color(t.border.strong)
                });
                let list = focused.then(|| self.font_list(item.key, &val, view, ws)).flatten();
                div()
                    .id(item.label)
                    .relative()
                    .flex()
                    .items_center()
                    .gap(z(space::SM))
                    .w(z(if item.key == Key::Ansi {
                        320.
                    } else if hint.is_empty() {
                        110.
                    } else {
                        220.
                    }))
                    .children(swatch)
                    .children(palette)
                    .cursor_text()
                    .child(div().flex_1().min_w_0().child(shown))
                    .on_click(focus_click(view.clone(), ws.clone(), field.clone()))
                    // Hangs below the field, over the rows under it.
                    .children(list.map(|l| div().absolute().left_0().top(gpui::relative(1.)).child(l)))
                    .into_any_element()
            }
        };
        let (view, ws, k) = (view.clone(), ws.clone(), item.key);
        div()
            .flex()
            .items_center()
            .gap(z(space::LG))
            .py(z(space::MD))
            .border_b_1()
            .border_color(t.border.subtle)
            .child(Self::row_text(
                crate::keys::sub(item.label).into(),
                crate::keys::sub(item.desc),
                format!(
                    "Default: {}",
                    match (show(item, def.clone()), &item.ctl) {
                        (d, Ctl::Text(h)) if d.is_empty() => h.to_string(),
                        (d, _) => d,
                    }
                ),
                error,
                focused,
            ))
            // Its own id scope: the four dock rows share segment ids ("Left", "Right"), and gpui keeps a click's
            // pending mouse down per global id, so without it only the first row's segments took clicks.
            .child(div().id(gpui::ElementId::Name(format!("ctl-{}", item.label).into())).flex_none().child(control))
            .child(Self::reset(gpui::ElementId::Name(format!("reset-{}", item.label).into()), val != def).on_click(
                move |_: &ClickEvent, window, cx| {
                    if val != def {
                        act(&view, &ws, window, cx, |v, s, p, _| {
                            v.focus_field(Field::Item(k), s, p);
                            v.form.edit = None;
                            Some(Apply::Settings(k, def.clone()))
                        })
                    }
                },
            ))
            .into_any_element()
    }

    /// The installed fonts under a focused font field, each with a sample in its own face; a click applies it.
    fn font_list(
        &self,
        k: Key,
        current: &Val,
        view: &WeakEntity<SettingsView>,
        ws: &WeakEntity<Workspace>,
    ) -> Option<gpui::AnyElement> {
        let t = theme::get();
        let list = self.form.font_list()?;
        let pick = self.form.pick.min(list.len().saturating_sub(1));
        let rows = list.into_iter().enumerate().map(|(i, (label, value))| {
            let shown = *current == Val::Text(value.clone().into());
            let face = if value.is_empty() { default_font(k).to_string() } else { value.clone() };
            let (view, ws) = (view.clone(), ws.clone());
            div()
                .id(("font", i))
                .flex()
                .items_center()
                .gap(z(space::SM))
                .h(z(28.))
                .px(z(space::SM))
                .rounded(z(radius::MD))
                .cursor_pointer()
                .text_size(z(text_size::SM))
                .text_color(t.text.primary)
                .when(i == pick, |d| d.bg(t.bg.selected))
                .when(i != pick, |d| d.hover(|s| s.bg(t.bg.hover)))
                // The name stays readable (symbol fonts draw letters as pictures); a sample shows the face.
                .child(div().flex_1().min_w_0().truncate().child(label))
                .child(div().flex_none().text_color(t.text.muted).font_family(face).child("Ag 0O il"))
                .child(div().flex_none().w(z(12.)).when(shown, |d| d.child(ui::icon(icon::CHECK, 12., t.accent))))
                .on_click(move |_: &ClickEvent, window, cx| {
                    let value = value.clone();
                    act(&view, &ws, window, cx, move |v, s, p, _| v.form.choose(value, s, p))
                })
        });
        let measuring = k == Key::MonoFont && self.form.mono.is_empty();
        let body = div()
            .id("font-list")
            .occlude()
            .mt(z(space::XS))
            .w(z(320.))
            .max_h(z(300.))
            .overflow_y_scroll()
            .track_scroll(&self.font_scroll)
            .p(z(space::XS))
            .bg(t.bg.elevated)
            .border_1()
            .border_color(t.border.strong)
            .rounded(z(radius::LG))
            .shadow_lg()
            .children(rows)
            .when(measuring, |d| d.child(ui::hint("Finding the monospaced fonts…").px(z(space::SM)).py(z(space::XS))))
            .when(self.form.font_list().is_some_and(|l| l.is_empty()), |d| {
                d.child(ui::hint("No installed font matches").px(z(space::SM)).py(z(space::XS)))
            });
        Some(gpui::deferred(gpui::anchored().snap_to_window().child(body)).with_priority(1).into_any_element())
    }

    fn project_card(
        &self,
        p: &Project,
        view: &WeakEntity<SettingsView>,
        ws: &WeakEntity<Workspace>,
    ) -> gpui::AnyElement {
        let t = theme::get();
        let d = Defaults::of(p);
        let root = p.root.clone();
        let is_default = !d.auto && d.flags.is_empty() && d.setup.is_empty() && d.wt_dir.is_empty();
        let id = |s: &str| gpui::ElementId::Name(format!("{s}-{}", root.display()).into());
        let focused = |i: u8| self.form.field == Field::Proj(root.clone(), i);
        let input = |i: u8, value: &str, placeholder: &'static str| -> gpui::AnyElement {
            let el = match (&self.form.edit, focused(i)) {
                (Some(e), true) => ui::text_input(e, true, placeholder),
                _ => ui::text_input(&LineEdit::new(value), false, placeholder),
            };
            let (view, ws, f) = (view.clone(), ws.clone(), Field::Proj(root.clone(), i));
            div()
                .id(id(&format!("p{i}")))
                .cursor_text()
                .child(el)
                .on_click(move |_: &ClickEvent, window, cx| {
                    act(&view, &ws, window, cx, |v, s, p, _| v.focus_field(f.clone(), s, p))
                })
                .into_any_element()
        };
        let label = |text: &'static str| div().text_size(z(text_size::XS)).text_color(t.text.muted).child(text);
        // Live like the defaults dialog: what the allowlist would drop from the flags being typed.
        let typed_flags = match (&self.form.edit, focused(1)) {
            (Some(e), true) => e.text.clone(),
            _ => d.flags.clone(),
        };
        let words = hook::split_words(&typed_flags);
        let kept = hook::resume_args(&words);
        let dropped: Vec<&String> = {
            let mut k = kept.iter().peekable();
            words
                .iter()
                .filter(|w| {
                    if k.peek() == Some(w) {
                        k.next();
                        false
                    } else {
                        true
                    }
                })
                .collect()
        };
        let auto = d.auto;
        let (view_a, ws_a, root_a, d_a) = (view.clone(), ws.clone(), root.clone(), d.clone());
        let (view_r, ws_r, root_r) = (view.clone(), ws.clone(), root.clone());
        div()
            .my(z(space::SM))
            .p(z(space::LG))
            .flex()
            .flex_col()
            .gap(z(space::SM))
            .rounded(z(radius::LG))
            .border_1()
            .border_color(t.border.subtle)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(z(space::SM))
                    .when(p.pinned, |d| d.child(ui::icon(icon::PIN, 11., t.text.dim)))
                    .child(div().text_size(z(text_size::SM)).font_weight(FontWeight::MEDIUM).child(p.display()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(z(text_size::XS))
                            .text_color(t.text.dim)
                            .child(tilde(&p.root)),
                    )
                    .child(Self::reset(id("reset"), !is_default).on_click(move |_: &ClickEvent, window, cx| {
                        if !is_default {
                            let root = root_r.clone();
                            act(&view_r, &ws_r, window, cx, |v, _, _, _| {
                                v.form.edit = None;
                                Some(Apply::Project(root, Defaults::default()))
                            })
                        }
                    })),
            )
            .child(
                div()
                    .text_size(z(text_size::XS))
                    .text_color(t.text.dim)
                    .child("Default: shell, no flags, no setup command, worktrees in <repo>-worktrees"),
            )
            .child(
                div()
                    .id(id("auto"))
                    .flex()
                    .items_center()
                    .gap(z(space::SM))
                    .cursor_pointer()
                    .text_size(z(text_size::SM))
                    .text_color(if focused(0) { t.text.primary } else { t.text.muted })
                    .child(
                        div()
                            .p(z(2.))
                            .rounded(z(radius::SM))
                            .when(focused(0), |d| d.border_1().border_color(t.accent))
                            .child(ui::check_box(auto)),
                    )
                    .child("Start claude in new sessions")
                    .on_click(move |_: &ClickEvent, window, cx| {
                        let (root, d) = (root_a.clone(), d_a.clone());
                        act(&view_a, &ws_a, window, cx, |v, s, p, _| {
                            v.focus_field(Field::Proj(root.clone(), 0), s, p);
                            Some(Apply::Project(root, Defaults { auto: !d.auto, ..d }))
                        })
                    }),
            )
            .child(label("Claude flags (only flags safe to replay are kept; permission bypasses never)"))
            .child(input(1, &d.flags, "--model opus"))
            .when(!dropped.is_empty(), |e| {
                e.child(div().text_size(z(text_size::XS)).text_color(t.state.needs_you).child(format!(
                    "Will be dropped (not allowed, or missing its value): {}",
                    dropped.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(" ")
                )))
            })
            .child(label("Setup command for new worktrees (runs before claude)"))
            .child(input(2, &d.setup, "e.g. pnpm install"))
            .child(label("Where new worktrees go (empty: <repo>-worktrees next to the repo)"))
            .child(input(3, &d.wt_dir, "~/worktrees/project"))
            .into_any_element()
    }
}

/// A theme to pick: a small preview drawn with that theme's own tokens (sidebar with a selected row, a header, code),
/// its name; the live one has an accent border and a check.
fn theme_card(
    id: &str,
    c: &'static theme::Theme,
    live: bool,
    view: &WeakEntity<SettingsView>,
    ws: &WeakEntity<Workspace>,
) -> gpui::AnyElement {
    let t = theme::get();
    let bar = |w: f32, color| div().h(z(4.)).w(z(w)).rounded_full().bg(color);
    let row = |w: f32, color| div().h(z(12.)).px(z(space::XS)).flex().items_center().child(bar(w, color));
    let sidebar = div()
        .w(z(64.))
        .h_full()
        .flex_none()
        .flex()
        .flex_col()
        .gap(z(space::XXS))
        .py(z(space::XS))
        .bg(c.bg.panel)
        .border_r_1()
        .border_color(c.border.strong)
        .child(
            div()
                .h(z(12.))
                .px(z(space::XS))
                .flex()
                .items_center()
                .gap(z(space::XXS))
                .child(div().size(z(5.)).rounded_full().bg(c.project[0]))
                .child(bar(26., c.text.primary)),
        )
        .child(
            div()
                .relative()
                .mx(z(space::XXS))
                .rounded(z(radius::SM))
                .bg(c.bg.selected)
                .child(div().absolute().left_0().top(z(2.)).bottom(z(2.)).w(z(2.)).rounded_full().bg(c.accent))
                .child(row(34., c.text.primary)),
        )
        .child(div().mx(z(space::XXS)).rounded(z(radius::SM)).bg(c.bg.hover).child(row(30., c.text.muted)))
        .child(row(22., c.text.dim))
        .child(row(28., c.text.muted));
    let code = |parts: &[(f32, gpui::Rgba)]| {
        div().h(z(9.)).flex().items_center().gap(z(3.)).children(parts.iter().map(|&(w, col)| bar(w, col)))
    };
    let s = &c.syntax;
    let main = div()
        .flex_1()
        .h_full()
        .flex()
        .flex_col()
        .bg(c.bg.base)
        .child(
            div()
                .h(z(12.))
                .flex_none()
                .px(z(space::XS))
                .flex()
                .items_center()
                .bg(c.bg.elevated)
                .border_b_1()
                .border_color(c.border.strong)
                .child(bar(30., c.text.primary)),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .py(z(space::XXS))
                .child(div().px(z(space::XS)).child(code(&[(12., s.keyword), (22., s.function), (8., s.punctuation)])))
                .child(div().px(z(space::XS)).bg(c.diff.add_bg).child(code(&[(16., s.r#type), (26., s.string)])))
                .child(div().px(z(space::XS)).child(code(&[(8., s.keyword), (14., s.variable), (10., s.number)])))
                .child(div().px(z(space::XS)).child(code(&[(40., s.comment)]))),
        );
    let (view, ws, id) = (view.clone(), ws.clone(), id.to_string());
    div()
        .id(gpui::ElementId::Name(format!("theme-{id}").into()))
        .w(z(196.))
        .flex()
        .flex_col()
        .gap(z(space::SM))
        .p(z(space::SM))
        .rounded(z(radius::LG))
        .border_2()
        .border_color(if live { t.accent } else { t.border.subtle })
        .cursor_pointer()
        .when(!live, |d| d.hover(|s| s.border_color(t.border.strong)))
        .child(
            div()
                .h(z(76.))
                .flex()
                .overflow_hidden()
                .rounded(z(radius::MD))
                .border_1()
                .border_color(c.border.strong)
                .child(sidebar)
                .child(main),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(z(space::XS))
                .text_size(z(text_size::SM))
                .child(div().flex_1().min_w_0().truncate().child(c.name.clone()))
                .when(id == theme::DEFAULT, |d| {
                    d.child(div().text_size(z(text_size::XS)).text_color(t.text.dim).child("default"))
                })
                .when(live, |d| d.child(ui::icon(icon::CHECK, 13., t.accent))),
        )
        .on_click(move |_: &ClickEvent, window, cx| {
            let id = id.clone();
            // Focus first (commits a value being typed elsewhere), then the theme.
            act(&view, &ws, window, cx, |v, s, p, _| v.focus_field(Field::Theme, s, p));
            act(&view, &ws, window, cx, move |_, _, _, _| Some(Apply::Theme(id)));
        })
        .into_any_element()
}

/// Settings that do nothing on this OS stay out of the list: Windows toasts are always silent (gpui), so Sound.
fn shown(k: Key) -> bool {
    // macOS: Cmd+T always opens a terminal (it never was a terminal key there).
    // Windows and macOS notifications are silent (gpui).
    let silent = cfg!(any(windows, target_os = "macos"));
    let mac = cfg!(target_os = "macos");
    !(silent && k == Key::Sound) && !(mac && k == Key::CtrlT) && (mac || k != Key::OptionMeta)
}

/// "3 commands", "1 theme": the non-zero counts.
fn counts(what: &[(usize, &str, &str)]) -> Vec<String> {
    what.iter()
        .filter(|(n, ..)| *n > 0)
        .map(|&(n, one, many)| format!("{n} {}", if n == 1 { one } else { many }))
        .collect()
}

/// A plugin's picture: its icon on a soft tile, or its first letter.
fn tile(icon: Option<std::path::PathBuf>, name: &str, opacity: f32) -> gpui::AnyElement {
    let t = theme::get();
    let base = div()
        .flex_none()
        .size(z(48.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(z(radius::LG))
        .border_1()
        .border_color(t.border.subtle)
        .opacity(opacity);
    match icon {
        Some(p) => base.bg(t.bg.elevated).child(gpui::img(p).size(z(32.))).into_any_element(),
        None => {
            let mut tint = t.accent;
            tint.a = 0.16;
            base.bg(tint)
                .text_size(z(20.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(t.accent)
                .child(name.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default())
                .into_any_element()
        }
    }
}

/// A screenshot thumbnail.
fn shot(p: std::path::PathBuf) -> gpui::AnyElement {
    let t = theme::get();
    div()
        .flex_none()
        .w(z(320.))
        .h(z(180.))
        .p(z(space::SM))
        .rounded(z(radius::MD))
        .border_1()
        .border_color(t.border.subtle)
        .bg(t.bg.base)
        .overflow_hidden()
        .child(gpui::img(p).size_full().object_fit(gpui::ObjectFit::Contain))
        .into_any_element()
}

/// A theme drawn small, from its own colours: sidebar, a title bar, text lines, an accent button.
fn theme_preview(th: &'static theme::Theme) -> gpui::AnyElement {
    let t = theme::get();
    let line = |w: f32, c| div().h(z(4.)).w(z(w)).rounded(z(2.)).bg(c);
    div()
        .flex_none()
        .flex()
        .flex_col()
        .gap(z(space::XS))
        .child(
            div()
                .w(z(200.))
                .h(z(124.))
                .flex()
                .rounded(z(radius::MD))
                .border_1()
                .border_color(th.border.subtle)
                .overflow_hidden()
                .bg(th.bg.base)
                .child(
                    div()
                        .w(z(52.))
                        .h_full()
                        .bg(th.bg.panel)
                        .flex()
                        .flex_col()
                        .gap(z(6.))
                        .p(z(8.))
                        .child(line(30., th.text.primary))
                        .child(div().h(z(12.)).rounded(z(3.)).bg(th.bg.selected))
                        .child(line(24., th.text.dim))
                        .child(line(28., th.text.dim)),
                )
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap(z(7.))
                        .p(z(10.))
                        .child(line(70., th.text.primary))
                        .child(
                            div().flex().gap(z(4.)).child(line(26., th.syntax.keyword)).child(line(40., th.text.muted)),
                        )
                        .child(
                            div()
                                .flex()
                                .gap(z(4.))
                                .child(line(18., th.syntax.function))
                                .child(line(54., th.syntax.string)),
                        )
                        .child(line(46., th.text.dim))
                        .child(div().flex_1())
                        .child(div().h(z(14.)).w(z(52.)).rounded(z(3.)).bg(th.accent)),
                ),
        )
        .child(div().text_size(z(text_size::XS)).text_color(t.text.dim).child(th.name.clone()))
        .into_any_element()
}

/// A plugin's card: picture, name line, description, what it adds, problems, its actions on the right, and its
/// gallery (screenshots, theme previews, then a strip of file icons) underneath.
#[allow(clippy::too_many_arguments)]
fn card(
    id: &str,
    tile: gpui::AnyElement,
    (name, version, pid): (String, String, String),
    description: String,
    chips: Vec<String>,
    notes: Vec<String>,
    actions: gpui::AnyElement,
    (pics, icons): (Vec<gpui::AnyElement>, Vec<std::path::PathBuf>),
) -> gpui::AnyElement {
    let t = theme::get();
    let gallery = !(pics.is_empty() && icons.is_empty());
    div()
        .id(gpui::ElementId::Name(format!("plugin-card-{id}").into()))
        .my(z(space::SM))
        .p(z(space::LG))
        .flex()
        .flex_col()
        .gap(z(space::LG))
        .rounded(z(radius::LG))
        .border_1()
        .border_color(t.border.subtle)
        .bg(t.bg.panel)
        .child(
            div()
                .flex()
                .items_start()
                .gap(z(space::LG))
                .child(tile)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(z(space::XS))
                        .child(
                            div()
                                .flex()
                                .items_baseline()
                                .gap(z(space::SM))
                                .child(div().text_size(z(text_size::MD)).font_weight(FontWeight::SEMIBOLD).child(name))
                                .when(!version.is_empty(), |d| {
                                    d.child(div().text_size(z(text_size::XS)).text_color(t.text.dim).child(version))
                                })
                                .child(div().text_size(z(text_size::XS)).text_color(t.text.faint).child(pid)),
                        )
                        .when(!description.is_empty(), |d| {
                            d.child(div().text_size(z(text_size::SM)).text_color(t.text.muted).child(description))
                        })
                        .child(div().flex().flex_wrap().gap(z(space::XS)).pt(z(space::XXS)).children(
                            if chips.is_empty() {
                                vec![chip("Adds nothing yet".into())]
                            } else {
                                chips.into_iter().map(chip).collect()
                            },
                        ))
                        .children(
                            notes
                                .into_iter()
                                .map(|n| div().text_size(z(text_size::XS)).text_color(t.state.needs_you).child(n)),
                        ),
                )
                .child(div().flex_none().child(actions)),
        )
        .when(gallery, |d| {
            d.child(
                div()
                    .id(gpui::ElementId::Name(format!("plugin-gallery-{id}").into()))
                    .flex()
                    .items_start()
                    .gap(z(space::MD))
                    .overflow_x_scroll()
                    .children(pics)
                    .when(!icons.is_empty(), |d| {
                        d.child(
                            div()
                                .flex_none()
                                .w(z(236.))
                                .p(z(space::MD))
                                .flex()
                                .flex_wrap()
                                .gap(z(space::SM))
                                .rounded(z(radius::MD))
                                .bg(t.bg.base)
                                .children(icons.into_iter().take(24).map(|p| gpui::img(p).size(z(22.)))),
                        )
                    }),
            )
        })
        .into_any_element()
}

fn chip(text: String) -> gpui::AnyElement {
    let t = theme::get();
    div()
        .px(z(space::SM))
        .py(z(1.))
        .rounded(z(radius::SM))
        .bg(t.bg.selected)
        .text_size(z(text_size::XS))
        .text_color(t.text.muted)
        .child(text)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sound_is_hidden_where_toasts_are_silent() {
        assert_eq!(shown(Key::Sound), !cfg!(any(windows, target_os = "macos")));
        assert_eq!(shown(Key::CtrlT), !cfg!(target_os = "macos"));
        assert_eq!(shown(Key::OptionMeta), cfg!(target_os = "macos"));
        assert!(
            ITEMS.iter().filter(|i| ![Key::Sound, Key::CtrlT, Key::OptionMeta].contains(&i.key)).all(|i| shown(i.key))
        );
    }

    #[test]
    fn every_item_round_trips_and_resets() {
        let d = Settings::default();
        let mut s = d.clone();
        for item in ITEMS {
            let v = get(&d, item.key);
            let other = match (v.clone(), &item.ctl) {
                (Val::Bool(b), _) => Val::Bool(!b),
                (Val::Choice(i), Ctl::Choice(l)) => Val::Choice((i + 1) % l.len()),
                (Val::Num(_), _) => Val::Num(match item.key {
                    Key::FontSize => 16.,
                    Key::LineHeight => 1.5,
                    Key::Zoom => 150.,
                    Key::LeftWidth | Key::RightWidth => 300.,
                    Key::FetchMinutes => 15.,
                    _ => 500.,
                }),
                (Val::Text(_), _) => Val::Text(if item.key == Key::Accent { "#ff8800" } else { "Arial" }.into()),
                _ => panic!("{} has a mismatched control", item.label),
            };
            set(&mut s, item.key, other.clone());
            assert_eq!(get(&s, item.key), other, "{}", item.label);
            set(&mut s, item.key, v);
        }
        assert_eq!(s, d, "set back to every default");
        for i in 0..4 {
            set(&mut s, Key::Plus, Val::Choice(i));
            assert_eq!(get(&s, Key::Plus), Val::Choice(i), "Plain + opens, choice {i}");
        }
    }

    #[test]
    fn typed_numbers_are_checked() {
        for k in [Key::Zoom, Key::FontSize, Key::Scrollback, Key::LeftWidth, Key::RightWidth, Key::FetchMinutes] {
            assert!(typed(k), "{k:?} can't be typed into");
        }
        assert!(!typed(Key::Trust));
        let fonts = ["Cascadia Code".to_string(), "Cascadia Mono".to_string(), "Segoe UI".to_string()];
        let mono = fonts[..2].to_vec();
        assert_eq!(parse_text(Key::MonoFont, " cascadia code ", &fonts, &mono), Ok("Cascadia Code".into()));
        assert_eq!(parse_text(Key::UiFont, "  ", &fonts, &mono), Ok(String::new()));
        let near = parse_text(Key::MonoFont, "cascadia", &fonts, &mono).unwrap_err();
        assert!(near.contains("Cascadia Code, Cascadia Mono"), "{near}");
        let prop = parse_text(Key::MonoFont, "segoe ui", &fonts, &mono).unwrap_err();
        assert!(prop.contains("isn't monospaced"), "{prop}");
        assert_eq!(parse_text(Key::MonoFont, "Segoe UI", &fonts, &[]), Ok("Segoe UI".into()), "not measured yet");
        assert_eq!(parse_text(Key::UiFont, "Segoe UI", &fonts, &mono), Ok("Segoe UI".into()));
        assert_eq!(parse_text(Key::Accent, "#FF8800", &fonts, &mono), Ok("#ff8800".into()));
        assert!(parse_text(Key::Accent, "orange", &fonts, &mono).is_err());
        let ansi = parse_text(Key::Ansi, &format!("#FFF,{}", " #000".repeat(15)), &fonts, &mono);
        assert_eq!(ansi, Ok(format!("#fff{}", " #000".repeat(15))), "commas or spaces, one space kept");
        assert!(parse_text(Key::Ansi, "#000 #fff", &fonts, &mono).is_err(), "not 16");
        // The font list: default first, code font only monospaced, narrowed once typed.
        let mut form = Form { fonts: fonts.to_vec(), mono, ..Form::default() };
        let _ = form.focus_field(Field::Item(Key::MonoFont), &Settings::default(), &[]);
        let labels = |f: &Form| f.font_list().unwrap().into_iter().map(|(l, _)| l).collect::<Vec<_>>();
        assert_eq!(labels(&form), ["JetBrains Mono (default)", "Cascadia Code", "Cascadia Mono"]);
        (form.edit, form.typed) = (Some(LineEdit::new("mono")), true);
        assert_eq!(labels(&form), ["JetBrains Mono (default)", "Cascadia Mono"]);
        let _ = form.focus_field(Field::Item(Key::UiFont), &Settings::default(), &[]);
        assert_eq!(labels(&form), ["Inter (default)", "Cascadia Code", "Cascadia Mono", "Segoe UI"]);
        assert_eq!(parse_num(Key::FontSize, " 15.5 "), Ok(15.5));
        assert!(parse_num(Key::FontSize, "40").is_err());
        assert!(parse_num(Key::Scrollback, "1.5").is_err());
        assert_eq!(parse_num(Key::Scrollback, "0"), Ok(0.));
        assert_eq!(parse_num(Key::Zoom, "120 %"), Ok(120.));
        assert!(parse_num(Key::Zoom, "40").is_err());
        assert_eq!(parse_num(Key::LeftWidth, "260 px"), Ok(260.));
        assert!(parse_num(Key::RightWidth, "50").is_err());
    }

    /// Enter, then a click anywhere (also on empty space): focus stays on the edited field, never back to the
    /// search box, and the field shows the value just applied, not the one before it.
    #[test]
    fn typing_a_value_and_applying_it_keeps_focus_on_the_field() {
        let mut s = Settings::default();
        let mut f = Form::default();
        assert!(f.focus_field(Field::Item(Key::FontSize), &s, &[]).is_none());
        for (typed, want) in [("20", 20f32), ("13.52", 13.52)] {
            f.edit = Some(LineEdit::new(typed));
            let applied = f.submit(&s, &[]); // Enter
            assert!(
                matches!(applied, Some(Apply::Settings(Key::FontSize, Val::Num(n))) if n as f32 == want),
                "{typed} applied"
            );
            set(&mut s, Key::FontSize, Val::Num(want as f64)); // what the workspace does with it
            assert_eq!(f.field, Field::Item(Key::FontSize), "Enter on {typed}");
            assert_eq!(f.edit.as_ref().map(|e| e.text.as_str()), Some(typed), "shown after Enter");
            assert!(f.submit(&s, &[]).is_none(), "a click with nothing new typed applies nothing");
            assert_eq!(f.field, Field::Item(Key::FontSize), "a click on the page after {typed}");
            assert_eq!(f.edit.as_ref().map(|e| e.text.as_str()), Some(typed), "shown after the click");
        }
        // A refused value keeps the field and the old value, with the note.
        f.edit = Some(LineEdit::new("99"));
        assert!(f.submit(&s, &[]).is_none());
        assert_eq!(f.field, Field::Item(Key::FontSize));
        assert_eq!(f.edit.as_ref().map(|e| e.text.as_str()), Some("13.52"));
        assert!(f.error.is_some());
    }

    #[test]
    fn search_matches_all_words_anywhere() {
        assert!(SettingsView::hit("font size", &["Font size", "Terminal text"]));
        assert!(SettingsView::hit("trust", &["Answer Claude's folder trust dialog"]));
        assert!(!SettingsView::hit("font color", &["Font size"]));
        assert!(SettingsView::hit("", &[]));
    }
}
