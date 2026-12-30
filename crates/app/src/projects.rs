//! Remembered projects (directories you opened sessions in: a repo root, or the directory itself), the picker's
//! fuzzy matching and its path-mode completion. Pure (no gpui, no IO except `list_dirs`), unit-tested.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Unpinned projects beyond this are forgotten, oldest first.
const MAX_PROJECTS: usize = 500;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub root: PathBuf,
    /// Display name; None: the directory's name.
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub pinned: bool,
    /// Unix seconds.
    #[serde(default)]
    pub last_used: i64,
    /// Last branch seen while a session was in it (the picker shows it without touching the disk).
    #[serde(default)]
    pub branch: Option<String>,
    /// New sessions here start claude.
    #[serde(default)]
    pub auto_claude: bool,
    /// Flags for that claude (already filtered through `hook::resume_args`).
    #[serde(default)]
    pub claude_args: Vec<String>,
    /// Where new worktrees go (None: `<repo parent>/<repo>-worktrees`).
    #[serde(default)]
    pub worktrees_dir: Option<PathBuf>,
    /// The branch prefix last picked in the New session dialog (`""`: none; None: never picked → `feat/`).
    #[serde(default)]
    pub branch_prefix: Option<String>,
    /// Run in a new worktree before claude starts (e.g. `pnpm install`).
    #[serde(default)]
    pub setup_cmd: Option<String>,
    /// Files last opened through the Command Center (relative paths, newest first; quick open lists them first).
    #[serde(default)]
    pub recent: Vec<String>,
    /// Index into the theme's project palette (group header dot, branch icons); picked when first remembered.
    #[serde(default)]
    pub color: Option<u8>,
    /// The Database panel's connections that `.env` doesn't describe (their passwords are in the OS keyring).
    #[serde(flatten)]
    pub dbs: crate::db::Connections,
    /// The SQL editor's text and the statements it ran.
    #[serde(default, skip_serializing_if = "is_default")]
    pub sql: crate::db::Sql,
}

fn is_default(sql: &crate::db::Sql) -> bool {
    *sql == Default::default()
}

/// Colors in a theme's project palette (`Theme::project`).
pub const COLORS: u8 = 8;

/// Project defaults as typed in the dialog or on the Settings page.
pub struct Typed<'a> {
    pub auto: bool,
    pub flags: &'a str,
    pub setup: &'a str,
    pub wt_dir: &'a str,
}

impl Project {
    /// Flags only as `hook::resume_args` keeps them (never a permission bypass); empty setup/dir = none; a worktree
    /// dir with `~` is under `home`, a relative one under the project.
    pub fn apply_defaults(&mut self, t: &Typed, home: &Path) {
        self.auto_claude = t.auto;
        self.claude_args = hook::resume_args(&hook::split_words(t.flags));
        self.setup_cmd = Some(t.setup.trim().to_string()).filter(|c| !c.is_empty());
        let dir = t.wt_dir.trim();
        self.worktrees_dir = (!dir.is_empty()).then(|| match dir.strip_prefix('~') {
            Some(rest) => home.join(rest.trim_start_matches('/')),
            None => self.root.join(dir), // absolute stays absolute
        });
    }

    pub fn display(&self) -> String {
        self.name.clone().unwrap_or_else(|| {
            self.root.file_name().map_or_else(|| self.root.display().to_string(), |n| n.to_string_lossy().into_owned())
        })
    }
}

/// A group the user added to the Sessions list, besides the ones its projects have.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OwnGroup {
    pub id: u64,
    pub name: String,
    /// A second group for this project (only its sessions); None: for sessions of any project.
    #[serde(default)]
    pub project: Option<PathBuf>,
    /// Index into the theme's project palette.
    #[serde(default)]
    pub color: u8,
    #[serde(default)]
    pub collapsed: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Projects(pub Vec<Project>);

impl Projects {
    pub fn get(&self, root: &Path) -> Option<&Project> {
        self.0.iter().find(|p| p.root == root)
    }

    pub fn get_mut(&mut self, root: &Path) -> Option<&mut Project> {
        self.0.iter_mut().find(|p| p.root == root)
    }

    /// Remembers `root` (or bumps its last use).
    pub fn touch(&mut self, root: &Path, now: i64) {
        match self.get_mut(root) {
            Some(p) => p.last_used = p.last_used.max(now),
            None => {
                let color = Some(self.next_color(&[]));
                self.0.push(Project { root: root.to_path_buf(), last_used: now, color, ..Default::default() });
                if self.0.len() > MAX_PROJECTS
                    && let Some(oldest) = self
                        .0
                        .iter()
                        .enumerate()
                        .filter(|(_, p)| !p.pinned)
                        .min_by_key(|(_, p)| p.last_used)
                        .map(|(i, _)| i)
                {
                    self.0.remove(oldest);
                }
            }
        }
    }

    /// The palette index fewest projects and `groups` use (the lowest on a tie).
    pub fn next_color(&self, groups: &[OwnGroup]) -> u8 {
        let used =
            |c| self.0.iter().filter(|p| p.color == Some(c)).count() + groups.iter().filter(|g| g.color == c).count();
        (0..COLORS).min_by_key(|&c| used(c)).unwrap_or(0)
    }

    /// Projects from older state files get a color, in list order.
    pub fn fill_colors(&mut self) {
        for i in 0..self.0.len() {
            if self.0[i].color.is_none() {
                self.0[i].color = Some(self.next_color(&[]));
            }
        }
    }

    /// Whether a saved database connection of any project has its password under `key`.
    pub fn db_key_used(&self, key: &str) -> bool {
        self.0.iter().any(|p| p.dbs.iter().any(|s| s.key() == key))
    }

    /// Forgets it (never touches files).
    pub fn remove(&mut self, root: &Path) {
        self.0.retain(|p| p.root != root);
    }

    /// The deepest known project containing `dir`.
    pub fn of_dir(&self, dir: &Path) -> Option<&Project> {
        self.0.iter().filter(|p| git::path_under(dir, &p.root)).max_by_key(|p| p.root.components().count())
    }

    /// Indices: pinned first, then most recently used.
    pub fn sorted(&self) -> Vec<usize> {
        let mut ix: Vec<usize> = (0..self.0.len()).collect();
        ix.sort_by_key(|&i| (!self.0[i].pinned, std::cmp::Reverse(self.0[i].last_used)));
        ix
    }
}

/// A branch name from a session name: `Fix login bug!` → `fix-login-bug` (lowercase ASCII words joined by `-`,
/// `/` kept for `feat/x`, at most 60 chars).
pub fn slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() || c == '.' || c == '_' {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let mut s: String = out.trim_matches(|c| c == '-' || c == '.').chars().take(60).collect();
    while s.ends_with(['-', '.']) {
        s.pop();
    }
    s
}

/// The New session dialog's branch prefixes; `""` is "none".
pub const PREFIXES: [&str; 5] = ["feat/", "fix/", "chore/", "docs/", ""];

/// The remembered prefix's index (never picked: `feat/`; an unknown one: none).
pub fn prefix_index(saved: Option<&str>) -> usize {
    let p = saved.unwrap_or(PREFIXES[0]);
    PREFIXES.iter().position(|x| *x == p).unwrap_or(PREFIXES.len() - 1)
}

/// An explicit branch in a prompt, as written (without quotes/backticks/bold or a trailing `.`/`,`): a `Branch: x`
/// line (first word), or the first line of a `## Branch` section (`Create feat/x from main`: the first word with a
/// `/`, else the first that isn't a verb like "create"). Split by `split_branch`.
pub fn branch_line(prompt: &str) -> Option<(usize, String)> {
    let mut section = false;
    let word = prompt.lines().find_map(|l| {
        let l = l.trim().trim_start_matches(['-', '*', ' ']);
        if let Some(h) = l.strip_prefix('#') {
            section = is_branch_heading(h);
            return None;
        }
        if l.is_empty() {
            return None;
        }
        if std::mem::take(&mut section) {
            let ws: Vec<&str> = words(l).collect();
            const FILLER: [&str; 10] = ["create", "use", "new", "branch", "switch", "to", "on", "checkout", "a", "the"];
            return ws
                .iter()
                .find(|w| w.contains('/'))
                .or_else(|| ws.iter().find(|w| !FILLER.contains(&w.to_ascii_lowercase().as_str())))
                .map(|w| w.to_string());
        }
        let rest = l.get(..7).filter(|h| h.eq_ignore_ascii_case("branch:")).map(|_| &l[7..])?;
        words(rest).next().map(str::to_string)
    })?;
    Some(split_branch(&word))
}

fn is_branch_heading(h: &str) -> bool {
    h.trim_start_matches('#').trim().trim_end_matches(':').eq_ignore_ascii_case("branch")
}

fn words(s: &str) -> impl Iterator<Item = &str> {
    s.split_whitespace().map(|w| w.trim_matches(['`', '"', '\'', '.', ',', ';', '*'])).filter(|w| !w.is_empty())
}

/// A branch → a known prefix's index and the rest; an unknown prefix stays in the rest (prefix none).
pub fn split_branch(word: &str) -> (usize, String) {
    let none = PREFIXES.len() - 1;
    match PREFIXES[..none].iter().position(|p| word.starts_with(p) && word.len() > p.len()) {
        Some(i) => (i, word[PREFIXES[i].len()..].to_string()),
        None => (none, word.to_string()),
    }
}

/// A session name when claude can't make one: the first words of the prompt's first line that says what the task
/// is (not a heading, a branch line or a `## Branch` section's line, nor one opening with plan mode).
pub fn fallback_name(prompt: &str) -> String {
    let mut section = false;
    let line = prompt
        .lines()
        .map(str::trim)
        .find(|l| {
            if let Some(h) = l.strip_prefix('#') {
                section = is_branch_heading(h);
                return false;
            }
            !l.is_empty() && !std::mem::take(&mut section) && branch_line(l).is_none() && !opens_with_plan_mode(l)
        })
        .unwrap_or("");
    let words: Vec<&str> = line.split_whitespace().take(5).collect();
    words.join(" ").trim_end_matches(|c: char| !c.is_alphanumeric()).to_string()
}

/// "Switch to plan mode first…", "No plan mode needed": plan mode within the first five words (a line that only
/// quotes it later still names the task).
fn opens_with_plan_mode(line: &str) -> bool {
    let w: Vec<String> = line.split_whitespace().take(5).map(|w| w.to_ascii_lowercase()).collect();
    w.windows(2).any(|p| p[0].trim_matches('"') == "plan" && p[1].trim_matches(['"', ',', '.', ':', ';']) == "mode")
}

/// Default directory for a new worktree: `<worktrees_dir or <parent>/<repo>-worktrees>/<branch with / → ->`.
pub fn worktree_path(repo_root: &Path, worktrees_dir: Option<&Path>, branch: &str) -> PathBuf {
    worktrees_base(repo_root, worktrees_dir).join(branch.replace('/', "-"))
}

/// Where a project's new worktrees go: its `worktrees_dir`, else `<repo>-worktrees` next to the repo.
pub fn worktrees_base(repo_root: &Path, worktrees_dir: Option<&Path>) -> PathBuf {
    worktrees_dir.map(Path::to_path_buf).unwrap_or_else(|| {
        let name = repo_root.file_name().map_or_else(|| "repo".into(), |n| n.to_string_lossy().into_owned());
        repo_root.parent().unwrap_or(repo_root).join(format!("{name}-worktrees"))
    })
}

/// A worktree location inside the repo itself would be watched and walked as part of the main checkout.
pub fn inside_repo(repo_root: &Path, path: &Path) -> bool {
    path.starts_with(repo_root)
}

/// How the session's shell reads a typed line: sh/zsh/bash (Linux, Git Bash), PowerShell, or cmd.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))] // PowerShell / cmd come from `shell::syntax` (Windows)
pub enum Syntax {
    #[default]
    Posix,
    PowerShell,
    Cmd,
}

impl Syntax {
    /// One word, quoted for this shell when it has anything beyond plain characters.
    pub fn word(self, s: &str) -> String {
        let plain = |extra: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || extra.contains(c));
        match self {
            Syntax::Posix => crate::workspace::sh_word(s),
            // No `,` or `@`: PowerShell reads them as an array / a splat.
            Syntax::PowerShell if plain("-_./=:\\") => s.to_string(),
            Syntax::PowerShell => format!("'{}'", s.replace('\'', "''")),
            Syntax::Cmd if plain("-_./=:\\,+@") => s.to_string(),
            Syntax::Cmd => msvc_quote(s),
        }
    }

    /// `VAR=value` for the next command only (PowerShell / cmd: set in the shell, which the shim tolerates: it
    /// ignores a prompt file that no longer exists).
    fn with_env(self, var: &str, value: &str, then: &str) -> String {
        match self {
            Syntax::Posix => format!("{var}={} {then}", self.word(value)),
            Syntax::PowerShell => format!("$env:{var}={}; {then}", Syntax::PowerShell.quoted(value)),
            Syntax::Cmd => format!("set \"{var}={value}\" && {then}"),
        }
    }

    /// PowerShell: always quoted (an assignment's value, not a command argument).
    fn quoted(self, s: &str) -> String {
        format!("'{}'", s.replace('\'', "''"))
    }

    /// `first`, then `then` only if it succeeded. Windows PowerShell 5.1 has no `&&`.
    fn and_then(self, first: &str, then: &str) -> String {
        match self {
            Syntax::PowerShell => format!("{first}; if ($?) {{ {then} }}"),
            _ => format!("{first} && {then}"),
        }
    }
}

/// One argument as a Windows program's command line parser (MSVC rules) reads it back: in `"…"`, a `"` as `\"`,
/// and backslashes doubled only where they precede a `"` (also the closing one).
fn msvc_quote(s: &str) -> String {
    let mut out = String::from("\"");
    let mut slashes = 0; // the run of `\` just written
    for c in s.chars() {
        if c == '"' {
            // The run doubled, plus one to escape the quote.
            out.extend(std::iter::repeat_n('\\', slashes + 1));
        }
        slashes = if c == '\\' { slashes + 1 } else { 0 };
        out.push(c);
    }
    out.extend(std::iter::repeat_n('\\', slashes));
    out.push('"');
    out
}

/// What a new session types: `<setup> && [DIRIGENT_PROMPT_FILE=<file>] claude <flags>` (each part optional; None:
/// nothing), in the session shell's `syntax`. The first prompt never goes through your shell: it waits in
/// `prompt_file` and our `claude` shim passes it on as one argument, newlines and quotes intact (`hook::shim`). An
/// env var, not an argument: an alias that adds flags (`alias claude='claude --model opus'`) still expands after the
/// assignment and can't move it. Flags are shell-quoted; the setup command is typed as you wrote it. With
/// `args_file` (Windows) the flags aren't typed at all: the caller writes them there and the shim reads them.
pub fn start_line(
    syntax: Syntax,
    setup: Option<&str>,
    claude: bool,
    args: &[String],
    prompt_file: Option<&Path>,
    args_file: Option<&Path>,
) -> Option<String> {
    let claude = claude.then(|| {
        let typed = if args_file.is_some() { &[][..] } else { args };
        let words: Vec<String> =
            std::iter::once("claude".to_string()).chain(typed.iter().map(|a| syntax.word(a))).collect();
        let mut run = words.join(" ");
        for (var, file) in [(crate::agent::PROMPT_ENV, prompt_file), (crate::agent::ARGS_ENV, args_file)] {
            if let Some(f) = file {
                run = syntax.with_env(var, &f.to_string_lossy(), &run);
            }
        }
        run
    });
    match (setup.map(str::trim).filter(|s| !s.is_empty()), claude) {
        (Some(s), Some(c)) => Some(syntax.and_then(s, &c)),
        (s, c) => s.map(str::to_string).or(c),
    }
}

/// A stored flag as shown in the flags fields (read back with `hook::split_words`, where `\` is a plain character on
/// Windows).
pub fn flag_word(s: &str) -> String {
    if cfg!(windows) {
        if s.is_empty() || s.contains(char::is_whitespace) { format!("\"{s}\"") } else { s.to_string() }
    } else {
        crate::workspace::sh_word(s)
    }
}

/// A fuzzy match: score (higher is better) and the matched char indices in `text`.
#[derive(Debug, PartialEq)]
pub struct Match {
    pub score: i32,
    pub chars: Vec<usize>,
}

/// Case-insensitive subsequence match of `query` in `text`. Rewards consecutive chars, word starts (after
/// `/ - _ . space` or a lower→upper case change) and a match at the very start. Greedy with one look-ahead per char:
/// it prefers the next word-start occurrence over an earlier mid-word one. Cheap enough for hundreds of rows per
/// keystroke.
pub fn fuzzy(query: &str, text: &str) -> Option<Match> {
    if query.is_empty() {
        return Some(Match { score: 0, chars: Vec::new() });
    }
    let t: Vec<char> = text.chars().collect();
    let lower: Vec<char> = t.iter().map(|c| c.to_lowercase().next().unwrap_or(*c)).collect();
    let q: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    let starts = |i: usize| {
        i == 0 || matches!(t[i - 1], '/' | '-' | '_' | '.' | ' ') || (t[i - 1].is_lowercase() && t[i].is_uppercase())
    };
    fuzzy_core(&q, &lower, starts)
}

/// `fuzzy` over already lowercased units (chars, or ASCII bytes for file paths); `starts(i)` = a word starts at `i`.
/// Indices in the result are unit indices.
pub fn fuzzy_core<T: Copy + PartialEq>(query: &[T], lower: &[T], starts: impl Fn(usize) -> bool) -> Option<Match> {
    let mut chars = Vec::with_capacity(query.len());
    let mut score = 0;
    let mut from = 0;
    for &q in query {
        let first = (from..lower.len()).find(|&i| lower[i] == q)?;
        // Continue a run if possible; else prefer a word start a bit further on.
        let at = if chars.last().is_some_and(|&l| l + 1 == first) {
            first
        } else {
            (first..lower.len()).find(|&i| lower[i] == q && starts(i)).unwrap_or(first)
        };
        score += 1;
        if chars.last().is_some_and(|&l| l + 1 == at) {
            score += 5;
        }
        if starts(at) {
            score += 8;
        }
        if at == 0 {
            score += 6;
        }
        chars.push(at);
        from = at + 1;
    }
    score -= (lower.len() / 8) as i32; // shorter texts win ties
    Some(Match { score, chars })
}

/// A picker row's match: the display name counts more than the path.
pub fn match_project(query: &str, name: &str, path: &str) -> Option<(i32, Vec<usize>)> {
    let on_name = fuzzy(query, name).map(|m| (m.score + 10, m.chars));
    let on_path = fuzzy(query, path).map(|m| (m.score, Vec::new()));
    match (on_name, on_path) {
        (Some(a), Some(b)) => Some(if a.0 >= b.0 { a } else { b }),
        (a, b) => a.or(b),
    }
}

/// Path mode: the query starts like a path (Windows also a WSL distro's: `\\wsl.localhost\…`, `wsl://…`).
pub fn is_path_query(q: &str) -> bool {
    q.starts_with('/') || q.starts_with('~') || q.starts_with('.') || wsl_query(q)
}

fn wsl_query(q: &str) -> bool {
    cfg!(windows) && (q.starts_with(r"\\") || q.starts_with("//") || q.starts_with("wsl://"))
}

/// Splits a typed path into (directory to list, last segment to match): `~/Code/ag` → (`$HOME/Code`, `ag`).
pub fn split_path_query(q: &str, home: &Path, cwd: &Path) -> (PathBuf, String) {
    if wsl_query(q) {
        let i = q.rfind(['/', '\\']).unwrap_or(0);
        let dir = &q[..=i];
        let dir = git::wsl::parse(dir).map_or_else(|| PathBuf::from(dir), |(d, l)| git::wsl::to_windows(&d, &l));
        return (dir, q[i + 1..].to_string());
    }
    let (dir, seg) = match q.rfind('/') {
        Some(i) => (&q[..=i], &q[i + 1..]),
        None if q == "~" => ("~/", ""),
        None => ("", q),
    };
    let dir = match dir.strip_prefix('~') {
        Some(rest) => home.join(rest.trim_start_matches('/')),
        None if dir.is_empty() => cwd.to_path_buf(),
        None if dir.starts_with('/') => PathBuf::from(dir),
        None => cwd.join(dir),
    };
    (dir, seg.to_string())
}

/// Subdirectory names of `dir` (sorted, capped). Blocking: run off the UI thread.
pub fn list_dirs(dir: &Path) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out: Vec<String> = rd
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()) || e.path().is_dir())
        .filter_map(|e| e.file_name().into_string().ok())
        .take(2000)
        .collect();
    out.sort_by_key(|n| n.to_lowercase());
    out
}

/// The listed names that complete `seg` (case-insensitive prefix; hidden ones only when `seg` starts with `.`).
pub fn complete<'a>(names: &'a [String], seg: &str) -> Vec<&'a str> {
    let seg_l = seg.to_lowercase();
    names
        .iter()
        .filter(|n| (seg.starts_with('.') || !n.starts_with('.')) && n.to_lowercase().starts_with(&seg_l))
        .map(String::as_str)
        .collect()
}

/// The longest common prefix (case-sensitive) of the candidates, for Tab with several matches.
pub fn common_prefix(c: &[&str]) -> String {
    let Some(first) = c.first() else { return String::new() };
    let mut end = first.len();
    for s in &c[1..] {
        end = end.min(first.bytes().zip(s.bytes()).take_while(|(a, b)| a == b).count());
    }
    while !first.is_char_boundary(end) {
        end -= 1;
    }
    first[..end].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_defaults_keep_only_safe_flags_and_resolve_dirs() {
        let mut p = Project { root: "/r/app".into(), ..Default::default() };
        let t = Typed {
            auto: true,
            flags: "--model opus --dangerously-skip-permissions --permission-mode bypassPermissions hi",
            setup: "  ",
            wt_dir: "~/wt",
        };
        p.apply_defaults(&t, Path::new("/home/u"));
        assert!(p.auto_claude);
        assert_eq!(p.claude_args, vec!["--model", "opus"], "bypasses and the prompt never stored");
        assert_eq!(p.setup_cmd, None);
        assert_eq!(p.worktrees_dir, Some(PathBuf::from("/home/u/wt")));
        p.apply_defaults(&Typed { auto: false, flags: "", setup: "pnpm i", wt_dir: "../trees" }, Path::new("/home/u"));
        assert_eq!((p.claude_args.len(), p.setup_cmd.as_deref()), (0, Some("pnpm i")));
        assert_eq!(p.worktrees_dir, Some(PathBuf::from("/r/app/../trees")));
    }

    #[test]
    fn colors_spread_over_the_palette() {
        let mut ps = Projects::default();
        for i in 0..9 {
            ps.touch(Path::new(&format!("/r/{i}")), i);
        }
        let colors: Vec<u8> = ps.0.iter().map(|p| p.color.unwrap()).collect();
        assert_eq!(colors, [0, 1, 2, 3, 4, 5, 6, 7, 0]);
        ps.0[1].color = Some(0); // picked by hand: 1 is free again
        ps.touch(Path::new("/r/new"), 10);
        assert_eq!(ps.0.last().unwrap().color, Some(1));
        let group = OwnGroup { id: 1, name: "g".into(), project: None, color: 1, collapsed: false };
        assert_eq!((ps.next_color(&[]), ps.next_color(&[group])), (1, 2), "own groups count, too");
        let mut old = Projects(vec![p("/a", 0, false), p("/b", 0, false)]);
        old.fill_colors();
        assert_eq!((old.0[0].color, old.0[1].color), (Some(0), Some(1)));
    }

    fn p(root: &str, last_used: i64, pinned: bool) -> Project {
        Project { root: root.into(), last_used, pinned, ..Default::default() }
    }

    #[test]
    fn touch_order_remove_and_of_dir() {
        let mut ps = Projects::default();
        ps.touch(Path::new("/c/a"), 10);
        ps.touch(Path::new("/c/b"), 20);
        ps.touch(Path::new("/c/a"), 5); // never goes back in time
        assert_eq!(ps.get(Path::new("/c/a")).unwrap().last_used, 10);
        ps.get_mut(Path::new("/c/a")).unwrap().pinned = true;
        ps.touch(Path::new("/c/d"), 30);
        let order: Vec<_> = ps.sorted().into_iter().map(|i| ps.0[i].root.clone()).collect();
        assert_eq!(order, [PathBuf::from("/c/a"), "/c/d".into(), "/c/b".into()], "pinned, then recent");
        ps.touch(Path::new("/c/a/sub"), 40);
        assert_eq!(ps.of_dir(Path::new("/c/a/sub/x")).unwrap().root, Path::new("/c/a/sub"), "deepest");
        assert_eq!(ps.of_dir(Path::new("/c/a/other")).unwrap().root, Path::new("/c/a"));
        assert!(ps.of_dir(Path::new("/c/ab")).is_none(), "path components, not string prefix");
        ps.remove(Path::new("/c/b"));
        assert!(ps.get(Path::new("/c/b")).is_none());
        assert_eq!(p("/x/name", 0, false).display(), "name");
    }

    #[test]
    fn capped_dropping_the_oldest_unpinned() {
        let mut ps = Projects(vec![p("/old-pinned", 0, true)]);
        for i in 1..=MAX_PROJECTS as i64 {
            ps.touch(Path::new(&format!("/p{i}")), i);
        }
        assert_eq!(ps.0.len(), MAX_PROJECTS);
        assert!(ps.get(Path::new("/old-pinned")).is_some(), "pinned stay");
        assert!(ps.get(Path::new("/p1")).is_none(), "the oldest unpinned went");
    }

    #[test]
    fn start_lines() {
        let args = vec!["--model".to_string(), "opus".to_string()];
        let file = Path::new("/run/user/1/dirigent-9/prompt-3-1.txt");
        let sh = Syntax::Posix;
        assert_eq!(start_line(sh, None, false, &args, Some(file), None), None);
        assert_eq!(start_line(sh, None, true, &args, None, None).unwrap(), "claude --model opus");
        assert_eq!(
            start_line(sh, Some(" pnpm install "), true, &args, Some(file), None).unwrap(),
            "pnpm install && DIRIGENT_PROMPT_FILE=/run/user/1/dirigent-9/prompt-3-1.txt claude --model opus"
        );
        assert_eq!(
            start_line(sh, None, true, &[], Some(Path::new("/tmp/it's here/p.txt")), None).unwrap(),
            "DIRIGENT_PROMPT_FILE='/tmp/it'\\''s here/p.txt' claude"
        );
        assert_eq!(start_line(sh, Some("cargo fetch"), false, &[], None, None).unwrap(), "cargo fetch");
        assert_eq!(start_line(sh, Some("  "), true, &[], None, None).unwrap(), "claude");
    }

    #[test]
    fn start_lines_for_powershell_and_cmd() {
        let args = vec!["--model".to_string(), "opus".to_string(), "--add-dir".into(), r"C:\it's here".into()];
        let file = Path::new(r"C:\Users\J O\AppData\Local\Temp\dirigent-9\prompt-3-1.txt");
        assert_eq!(
            start_line(Syntax::PowerShell, Some("pnpm install"), true, &args, Some(file), None).unwrap(),
            r"pnpm install; if ($?) { $env:DIRIGENT_PROMPT_FILE='C:\Users\J O\AppData\Local\Temp\dirigent-9\prompt-3-1.txt'; claude --model opus --add-dir 'C:\it''s here' }"
        );
        assert_eq!(
            start_line(Syntax::Cmd, Some("pnpm install"), true, &args, Some(file), None).unwrap(),
            r#"pnpm install && set "DIRIGENT_PROMPT_FILE=C:\Users\J O\AppData\Local\Temp\dirigent-9\prompt-3-1.txt" && claude --model opus --add-dir "C:\it's here""#
        );
        assert_eq!(start_line(Syntax::PowerShell, None, true, &[], None, None).unwrap(), "claude");
        assert_eq!(Syntax::PowerShell.word("--tools=Read,Edit"), "'--tools=Read,Edit'", "a comma makes an array");
        // Windows: the flags go through a file, the line only names it (and the prompt's).
        let flags = Path::new(r"C:\T\args-3-1.json");
        assert_eq!(
            start_line(Syntax::PowerShell, None, true, &args, Some(file), Some(flags)).unwrap(),
            r"$env:DIRIGENT_ARGS_FILE='C:\T\args-3-1.json'; $env:DIRIGENT_PROMPT_FILE='C:\Users\J O\AppData\Local\Temp\dirigent-9\prompt-3-1.txt'; claude"
        );
        assert_eq!(
            start_line(Syntax::Cmd, Some("x"), true, &args, None, Some(flags)).unwrap(),
            r#"x && set "DIRIGENT_ARGS_FILE=C:\T\args-3-1.json" && claude"#
        );
        assert_eq!(
            start_line(Syntax::Posix, None, true, &args, None, Some(Path::new("C:/T/a.json"))).unwrap(),
            "DIRIGENT_ARGS_FILE=C:/T/a.json claude",
            "Git Bash"
        );
        assert_eq!(Syntax::Cmd.word(r#"say "hi" & go"#), r#""say \"hi\" & go""#);
        assert_eq!(Syntax::Cmd.word(r"C:\my dir\"), r#""C:\my dir\\""#, "a trailing \\ doesn't escape the quote");
        assert_eq!(Syntax::Cmd.word(r#"a\"b c"#), r#""a\\\"b c""#);
    }

    #[test]
    fn slugs_and_worktree_paths() {
        assert_eq!(slug("Fix login bug!"), "fix-login-bug");
        assert_eq!(slug("  feat/Login: OAuth 2.0  "), "feat-login-oauth-2.0", "a / from the name never nests");
        assert_eq!(slug("Esc/Ctrl-C"), "esc-ctrl-c");
        assert_eq!(slug("Příliš žluťoučký"), "p-li-lu-ou-k");
        assert_eq!(slug("---"), "");
        assert_eq!(slug(&"a".repeat(80)).len(), 60);
        let root = Path::new("/c/app");
        assert_eq!(worktree_path(root, None, "feat/x"), Path::new("/c/app-worktrees/feat-x"));
        assert_eq!(worktree_path(root, Some(Path::new("/w")), "b"), Path::new("/w/b"));
        assert!(inside_repo(root, Path::new("/c/app/wt/b")) && !inside_repo(root, Path::new("/c/app-worktrees/b")));
    }

    #[test]
    fn prefixes_branch_lines_and_fallback_names() {
        assert_eq!(prefix_index(None), 0, "never picked: feat/");
        assert_eq!(PREFIXES[prefix_index(Some(""))], "", "none is remembered");
        assert_eq!(PREFIXES[prefix_index(Some("docs/"))], "docs/");
        assert_eq!(PREFIXES[prefix_index(Some("wip/"))], "", "unknown: none");
        let p = "Branch: feat/branch-prefix from main. Small change, no plan mode needed.\nAdd a prefix.";
        assert_eq!(branch_line(p), Some((0, "branch-prefix".into())));
        assert_eq!(branch_line("x\n- branch: `fix/esc-key`."), Some((1, "esc-key".into())));
        assert_eq!(branch_line("Branch: jakub/try-this"), Some((4, "jakub/try-this".into())), "unknown prefix kept");
        assert_eq!(branch_line("Branch: feat/"), Some((4, "feat/".into())));
        assert_eq!(branch_line("Branch:"), None);
        assert_eq!(branch_line("The branch: is wrong"), None, "only at a line start");
        assert_eq!(fallback_name(p), "Add a prefix");
        assert_eq!(
            fallback_name("\n  Fix the Esc/Ctrl+C interrupt in the terminal now"),
            "Fix the Esc/Ctrl+C interrupt in"
        );
        assert_eq!(fallback_name("Why?"), "Why");
        // The user's real formats: a Branch line with boilerplate, a plan-mode opener with a ## Branch section.
        let p = "Branch: fix/setup-naming from main. Small fix, no plan mode needed.\nThe setup dialog names sessions \
                 from boilerplate: my prompts start with \"Switch to plan mode first...\"";
        assert_eq!(
            (branch_line(p), fallback_name(p).as_str()),
            (Some((1, "setup-naming".into())), "The setup dialog names sessions")
        );
        let p = "Switch to plan mode first and show me the plan before editing anything.\n\n## Branch\n\n\
                 Create feat/windows from main\n\n## Goal\nPort the app to Windows 11.";
        assert_eq!(
            (branch_line(p), fallback_name(p).as_str()),
            (Some((0, "windows".into())), "Port the app to Windows")
        );
        assert_eq!(branch_line("## Branch:\nCreate `windows-port` from main"), Some((4, "windows-port".into())));
        assert_eq!(branch_line("**Branch:** `fix/x`"), Some((1, "x".into())), "bold label");
        assert_eq!(branch_line("## Branch\n"), None, "empty section");
        assert_eq!(branch_line("## Branching strategy\nUse trunk"), None, "another heading");
        assert_eq!(fallback_name(""), "");
    }

    #[test]
    fn fuzzy_ranks_word_starts_and_runs() {
        let s = |q, t| fuzzy(q, t).map(|m| m.score);
        assert!(s("ai", "agent-ide") > s("ai", "tracemytask"), "word starts beat mid-word");
        assert!(s("agent", "agent-ide") > s("agent", "my-big-agent-ide"), "at the start beats later");
        assert_eq!(s("xyz", "agent-ide"), None);
        assert_eq!(fuzzy("AI", "agent-ide").unwrap().chars, [0, 6], "case-insensitive, word start for `i`");
        assert_eq!(fuzzy("tmt", "TraceMyTask").unwrap().chars, [0, 5, 7], "camelCase starts");
        assert_eq!(fuzzy("", "x").unwrap().score, 0);
        // Name matches outrank path-only matches.
        let by_name = match_project("ide", "agent-ide", "~/Code/agent-ide").unwrap();
        let by_path = match_project("code", "agent-ide", "~/Code/agent-ide").unwrap();
        assert!(by_name.0 > by_path.0);
        assert!(by_path.1.is_empty(), "no name highlight for a path match");
    }

    #[test]
    fn path_queries_split_complete_and_prefix() {
        let (home, cwd) = (Path::new("/home/u"), Path::new("/w"));
        assert!(is_path_query("~/x") && is_path_query("./a") && is_path_query("/") && !is_path_query("agent"));
        assert_eq!(split_path_query("~/Code/ag", home, cwd), ("/home/u/Code".into(), "ag".into()));
        assert_eq!(split_path_query("~", home, cwd), ("/home/u".into(), "".into()));
        assert_eq!(split_path_query("/usr/", home, cwd), ("/usr/".into(), "".into()));
        assert_eq!(split_path_query("./src/m", home, cwd), ("/w/./src/".into(), "m".into()));
        let names: Vec<String> = ["Code", "code-old", ".config", "Docs"].map(String::from).into();
        assert_eq!(complete(&names, "co"), ["Code", "code-old"]);
        assert_eq!(complete(&names, ""), ["Code", "code-old", "Docs"], "hidden only when asked");
        assert_eq!(complete(&names, ".c"), [".config"]);
        assert_eq!(common_prefix(&["code-old", "code-new"]), "code-");
        assert_eq!(common_prefix(&["Code", "code-old"]), "");
        assert_eq!(common_prefix(&[]), "");
        if cfg!(windows) {
            let ub = |p: &str| PathBuf::from(format!(r"\\wsl.localhost\Ubuntu{p}"));
            for q in [r"\\wsl.localhost\Ubuntu\home\ag", r"\\wsl$\Ubuntu\home/ag", "wsl://Ubuntu/home/ag"] {
                assert!(is_path_query(q));
                assert_eq!(split_path_query(q, home, cwd), (ub(r"\home"), "ag".into()), "{q}");
            }
        } else {
            assert!(!is_path_query("wsl://Ubuntu/home"), "Linux: a project name");
        }
    }
}
