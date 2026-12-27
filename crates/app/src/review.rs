//! Review comments on diff lines: kept per repo (and in the state file), sent to the session's Claude as one
//! prompt; they stay after that, for checking the fix, until resolved. A comment is pinned to a line (the last one of
//! a range) by its number and text; when the diff changes it moves to the nearest line with the same text, or
//! becomes outdated (still listed and sent, no line marker).

use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use git::LineKind;
use git::layout::{DLine, Layout};

use crate::changes::View;

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Comment {
    pub root: PathBuf,
    /// Repo-relative, as git prints it.
    pub path: String,
    /// The worktree line number; on a removed line (`old`), its line number in HEAD.
    pub line: u32,
    #[serde(default)]
    pub old: bool,
    /// The line's text when it was commented: re-anchors the comment and is quoted in the prompt.
    pub quote: String,
    pub text: String,
    #[serde(default)]
    pub outdated: bool,
    /// A range: its first line number (on the pinned line's side) and all its lines with their diff marker
    /// (`+`, `-`, space). Empty `code`: just `line`.
    #[serde(default)]
    pub start: u32,
    #[serde(default)]
    pub code: Vec<String>,
    /// It was in a batch already; open until resolved, so it goes out with the next one too.
    #[serde(default)]
    pub sent: bool,
}

/// Longest quoted line in the prompt, and the most lines quoted of a range.
const MAX_QUOTE: usize = 200;
const MAX_LINES: usize = 40;

impl Comment {
    /// An empty comment on the layout's lines `lines` (see `select`), pinned to the last one.
    pub fn new(root: &Path, path: &str, layout: &Layout, lines: RangeInclusive<usize>) -> Option<Self> {
        let last = layout.lines.get(*lines.end())?;
        let (old, line) = key(last.kind, last.old, last.new)?;
        let range = &layout.lines[lines];
        let start = range.iter().find_map(|l| number(l, old)).unwrap_or(line);
        let code = if range.len() > 1 { range.iter().filter_map(marked).collect() } else { Vec::new() };
        Some(Self {
            root: root.into(),
            path: path.into(),
            line,
            old,
            quote: last.text.to_string(),
            text: String::new(),
            outdated: false,
            start,
            code,
            sent: false,
        })
    }

    /// The same comment, whatever its text: a line holds one.
    pub fn same_place(&self, o: &Self) -> bool {
        (&self.root, &self.path, self.old, self.line, self.outdated, &self.quote)
            == (&o.root, &o.path, o.old, o.line, o.outdated, &o.quote)
    }

    /// "line 7", "lines 3-7 (removed)".
    pub fn place(&self) -> String {
        let side = if self.old { " (removed)" } else { "" };
        let n = self.numbers();
        format!("line{} {n}{side}", if n.contains('-') { "s" } else { "" })
    }

    /// "7" or "3-7".
    pub fn numbers(&self) -> String {
        if self.code.is_empty() || self.start >= self.line {
            self.line.to_string()
        } else {
            format!("{}-{}", self.start, self.line)
        }
    }

    /// Where it is in `layout.lines`.
    pub fn span(&self, layout: &Layout) -> Option<RangeInclusive<usize>> {
        let end = layout.lines.iter().position(|l| key(l.kind, l.old, l.new) == Some((self.old, self.line)))?;
        if self.code.is_empty() {
            return Some(end..=end);
        }
        let mut start = hunk_before(layout, end)
            .find(|&i| number(&layout.lines[i], self.old).is_some_and(|n| n <= self.start))
            .unwrap_or(end);
        // Lines of the other side the range began with have no number here: found by their text.
        let lead = self.code.iter().take_while(|c| c.starts_with(if self.old { '+' } else { '-' })).count();
        if start >= lead
            && layout.lines[start - lead..start].iter().zip(&self.code).all(|(l, c)| marked(l).as_ref() == Some(c))
        {
            start -= lead;
        }
        Some(start..=end)
    }
}

/// A line's number on one side of the diff.
fn number(l: &DLine, old: bool) -> Option<u32> {
    if old { l.old } else { l.new }
}

/// A line with its diff marker, as a range keeps it.
fn marked(l: &DLine) -> Option<String> {
    let marker = match l.kind {
        LineKind::Add => '+',
        LineKind::Del => '-',
        LineKind::Context => ' ',
        _ => return None,
    };
    Some(format!("{marker}{}", l.text))
}

/// Line indices from `ix` up to the top of its hunk.
fn hunk_before(layout: &Layout, ix: usize) -> impl Iterator<Item = usize> + '_ {
    (0..=ix).rev().take_while(|&i| !matches!(layout.lines[i].kind, LineKind::Hunk | LineKind::Header))
}

/// The lines from `from` to `to` (either order), cut at the end of `from`'s hunk.
pub fn select(layout: &Layout, from: usize, to: usize) -> RangeInclusive<usize> {
    let ok = |i: usize| layout.lines.get(i).is_some_and(|l| !matches!(l.kind, LineKind::Hunk | LineKind::Header));
    let can = |i: &usize| layout.lines.get(*i).is_some_and(|l| key(l.kind, l.old, l.new).is_some());
    if to < from {
        let start = (to..=from).rev().take_while(|&i| ok(i)).filter(can).last().unwrap_or(from);
        start..=from
    } else {
        from..=(from..=to).take_while(|&i| ok(i)).filter(can).last().unwrap_or(from)
    }
}

/// The commentable side of a diff line: (old side, line number); None for hunk headers and meta lines.
pub fn key(kind: LineKind, old: Option<u32>, new: Option<u32>) -> Option<(bool, u32)> {
    match kind {
        LineKind::Del => Some((true, old?)),
        LineKind::Add | LineKind::Context => Some((false, new?)),
        _ => None,
    }
}

/// Moves `path`'s comments to where their line is in `layout`: same number and text stays; else the line with
/// the same text and side nearest to the old number; else outdated. ponytail: matches whole lines only, so a
/// commented line the agent edited goes outdated (the comment is still sent, without a marker).
pub fn anchor(comments: &mut [Comment], root: &Path, path: &str, layout: &Layout) {
    for c in comments.iter_mut().filter(|c| c.root == root && c.path == path) {
        let same: Vec<u32> = layout
            .lines
            .iter()
            .filter(|l| *l.text == *c.quote)
            .filter_map(|l| key(l.kind, l.old, l.new))
            .filter(|&(old, _)| old == c.old)
            .map(|(_, n)| n)
            .collect();
        match same.iter().min_by_key(|&&n| n.abs_diff(c.line)) {
            Some(&n) => {
                let was = c.line.saturating_sub(c.start);
                (c.line, c.outdated) = (n, false);
                if !c.code.is_empty() {
                    c.start = range_start(c, layout, was);
                }
            }
            None => c.outdated = true,
        }
    }
}

/// Saves the comment that was written (`at`) in the place of the one that was opened (`was`, None: a new one). An
/// empty text deletes that one. A changed comment counts as not sent: Claude hasn't seen it.
pub fn save(comments: &mut Vec<Comment>, was: Option<&Comment>, mut at: Comment) {
    let i = was.and_then(|w| comments.iter().position(|c| c == w));
    match (i, at.text.is_empty()) {
        (Some(i), true) => drop(comments.remove(i)),
        (Some(i), false) => {
            let old = &comments[i];
            at.sent = old.sent && old.text == at.text && old.code == at.code && old.same_place(&at);
            comments[i] = at;
        }
        (None, true) => {}
        (None, false) => {
            at.sent = false;
            comments.push(at);
        }
    }
}

/// Sessions (index, what their agent touched) in the order Send prefers them: whose agent changed the most of the
/// commented files (`paths` in `root`, also when they are committed by now), then the `active` one.
pub fn rank(root: &Path, paths: &[&str], sessions: &[(usize, Arc<View>)], active: usize) -> Vec<usize> {
    let changed = |v: &View| paths.iter().filter(|p| v.touched.contains(&root.join(p))).count();
    let mut v: Vec<(usize, usize)> = sessions.iter().map(|(i, view)| (*i, changed(view))).collect();
    v.sort_by_key(|&(i, n)| (std::cmp::Reverse(n), i != active));
    v.into_iter().map(|(i, _)| i).collect()
}

/// A moved range's first line: the one with its text, in the pinned line's hunk, nearest to where it would be;
/// without one, as many lines (`len`) above the pinned line as before.
fn range_start(c: &Comment, layout: &Layout, len: u32) -> u32 {
    let expected = c.line.saturating_sub(len).max(1);
    let first = c.code.iter().find(|l| !l.starts_with(if c.old { '+' } else { '-' })).map(|l| &l[1..]);
    let Some(end) = layout.lines.iter().position(|l| key(l.kind, l.old, l.new) == Some((c.old, c.line))) else {
        return expected;
    };
    hunk_before(layout, end)
        .map(|i| &layout.lines[i])
        .filter(|l| Some(&*l.text) == first)
        .filter_map(|l| number(l, c.old))
        .min_by_key(|n| n.abs_diff(expected))
        .unwrap_or(expected)
}

/// One prompt for every comment: file:line, the quoted code, the comment.
pub fn prompt(comments: &[&Comment]) -> String {
    let mut s = String::from("Review comments on your changes. Please address each one:\n");
    for c in comments {
        let cut = |l: &str| l.chars().take(MAX_QUOTE).collect::<String>();
        let quote = if c.code.is_empty() {
            format!("> {}\n", cut(c.quote.trim()))
        } else {
            let mut q: String = c.code.iter().take(MAX_LINES).map(|l| format!("> {}\n", cut(l.trim_end()))).collect();
            if c.code.len() > MAX_LINES {
                q.push_str(&format!("> … ({} more lines)\n", c.code.len() - MAX_LINES));
            }
            q
        };
        let n = c.numbers();
        let side = match (c.old, n.contains('-')) {
            (true, true) => " (removed lines)",
            (true, false) => " (removed line)",
            _ => "",
        };
        let again = if c.sent { " (sent before, still open)" } else { "" };
        s.push_str(&format!("\n{}:{n}{side}{again}\n{quote}{}\n", c.path, c.text.trim()));
    }
    s
}

/// What a review session looks at (Changes panel → Review…).
pub enum Scope {
    Staged,
    /// Uncommitted changes in these repo-relative files (This agent's files).
    Files(Vec<String>),
    /// The branch's commits against `base` (`origin/main`).
    Branch(String),
}

/// Claude Code tools a review session may not use: it reads and reports, the working agent fixes.
pub const READ_ONLY_ARGS: &[&str] = &["--disallowedTools", "Edit", "Write", "NotebookEdit"];

/// The review session's first prompt. ponytail: one built-in template; a Settings field (and per-project override)
/// when someone wants to change it.
pub fn review_prompt(scope: &Scope, branch: &str) -> String {
    let what = match scope {
        Scope::Staged => "the staged changes: `git diff --cached`".to_string(),
        Scope::Files(files) => {
            let list: String = files.iter().map(|f| format!("\n- {f}")).collect();
            format!(
                "the uncommitted changes in these files: `git diff HEAD -- <file>` (an untracked file is new: read \
                 it whole){list}"
            )
        }
        Scope::Branch(base) => format!(
            "the commits of this branch: `git log --oneline {base}..HEAD` and `git diff {base}...HEAD` \
             (uncommitted changes are not part of it)"
        ),
    };
    format!(
        "Review the changes on branch `{branch}`. You are the reviewer: don't change any file, report only.\n\n\
         Look at {what}\n\n\
         Read the code around the changes as needed, and run the tests if that confirms a finding.\n\n\
         Report, most severe first: real bugs, missed edge cases, broken behavior, missing tests, and anything the \
         project's CLAUDE.md or AGENTS.md forbids. For each: file:line, what goes wrong (a concrete case), and a \
         fix suggestion.\n\
         Don't report: style nits a formatter handles, praise, or a summary of the diff. Nothing found: say so in \
         one line."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn comment(line: u32, quote: &str) -> Comment {
        Comment {
            root: "/r".into(),
            path: "a.rs".into(),
            line,
            old: false,
            quote: quote.into(),
            text: "why?".into(),
            outdated: false,
            start: 0,
            code: Vec::new(),
            sent: false,
        }
    }

    fn layout(diff: &str) -> Layout {
        let head = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n";
        git::layout::layout(&git::parse_diff(format!("{head}{diff}").as_bytes()))
    }

    #[test]
    fn a_range_stays_in_its_hunk_and_follows_its_lines() {
        let l = layout("@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n@@ -10,2 +10,3 @@\n x\n+y\n z\n");
        let at = |t: &str| l.lines.iter().position(|d| &*d.text == t).unwrap();
        // Dragged into the next hunk, or up out of its own: cut at the hunk's edge.
        assert_eq!(select(&l, at("b"), at("y")), at("b")..=at("c"));
        assert_eq!(select(&l, at("y"), at("a")), at("x")..=at("y"));
        assert_eq!(select(&l, at("B"), at("B")), at("B")..=at("B"));

        let new = |r| Comment::new(Path::new("/r"), "a.rs", &l, r).unwrap();
        let mut c = new(at("b")..=at("c"));
        assert_eq!((c.old, c.numbers().as_str()), (false, "2-3"));
        assert_eq!(c.code, ["-b", "+B", " c"]);
        assert_eq!(c.span(&l), Some(at("b")..=at("c")), "the removed line it starts with too");
        c.text = "why?".into();
        c.sent = true;
        assert!(prompt(&[&c]).ends_with("\na.rs:2-3 (sent before, still open)\n> -b\n> +B\n>  c\nwhy?\n"));
        assert_eq!(new(at("a")..=at("b")).place(), "lines 1-2 (removed)");
        assert_eq!(new(at("y")..=at("y")).place(), "line 11");

        // Two lines added above and one inside the range: both ends follow.
        let l = layout("@@ -1,3 +1,6 @@\n+n1\n+n2\n a\n-b\n+B\n+mid\n c\n");
        let mut cs = [c];
        anchor(&mut cs, Path::new("/r"), "a.rs", &l);
        assert_eq!((cs[0].numbers().as_str(), cs[0].outdated), ("4-6", false));
    }

    #[test]
    fn saving_replaces_the_opened_comment_and_no_other() {
        let (five, eight) = (comment(5, "e"), comment(8, "h"));
        // Opened on line 5, its range extended to line 7: moved, not copied.
        let mut cs = vec![Comment { sent: true, ..five.clone() }, eight.clone()];
        let was = cs[0].clone();
        save(&mut cs, Some(&was), Comment { sent: true, ..comment(7, "g") });
        assert_eq!(cs, [comment(7, "g"), eight.clone()], "and not sent any more");
        // A new one leaves the others alone, also on the same line.
        save(&mut cs, None, eight.clone());
        assert_eq!(cs.len(), 3);
        // Unchanged stays sent; an empty text deletes; an empty new one is nothing.
        let sent = Comment { sent: true, ..five.clone() };
        let mut cs = vec![sent.clone()];
        save(&mut cs, Some(&sent), five.clone());
        assert!(cs[0].sent);
        save(&mut cs, None, Comment { text: String::new(), ..eight });
        assert_eq!(cs.len(), 1);
        save(&mut cs, Some(&sent), Comment { text: String::new(), ..five });
        assert!(cs.is_empty());
    }

    #[test]
    fn send_prefers_the_agent_that_changed_the_files() {
        let view = |files: &[&str]| {
            Arc::new(View { touched: files.iter().map(|f| Path::new("/r").join(f)).collect(), ..View::default() })
        };
        // `files` (changed now) is empty in all of them: the agent committed.
        let s = [(0, view(&[])), (1, view(&["a.rs"])), (2, view(&["a.rs", "d/b.rs"]))];
        assert_eq!(rank(Path::new("/r"), &["a.rs", "d/b.rs"], &s, 0), [2, 1, 0]);
        assert_eq!(rank(Path::new("/r"), &["c.rs"], &s, 1), [1, 0, 2], "nobody's: the one shown");
    }

    #[test]
    fn comments_saved_before_ranges_still_load() {
        let old = r#"{"root":"/r","path":"a.rs","line":3,"quote":"x","text":"why?"}"#;
        assert_eq!(serde_json::from_str::<Comment>(old).unwrap(), comment(3, "x"));
    }

    #[test]
    fn anchors_to_the_nearest_same_line_or_goes_outdated() {
        let diff = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1,2 +1,4 @@\n+x\n a\n+b\n b\n";
        let layout = git::layout::layout(&git::parse_diff(diff.as_bytes()));
        // a.rs now: 1 x, 2 a, 3 b, 4 b
        let mut cs = vec![comment(1, "a"), comment(4, "b"), comment(1, "b"), comment(2, "gone")];
        anchor(&mut cs, std::path::Path::new("/r"), "a.rs", &layout);
        let got: Vec<(u32, bool)> = cs.iter().map(|c| (c.line, c.outdated)).collect();
        assert_eq!(got, [(2, false), (4, false), (3, false), (2, true)]);
    }

    #[test]
    fn review_prompt_names_the_scope() {
        let p = review_prompt(&Scope::Files(vec!["a.rs".into(), "b c.rs".into()]), "feat/x");
        assert!(p.starts_with("Review the changes on branch `feat/x`."));
        assert!(p.contains("`git diff HEAD -- <file>`"));
        assert!(p.contains("\n- a.rs\n- b c.rs\n\n"));
        assert!(review_prompt(&Scope::Staged, "b").contains("`git diff --cached`"));
        let p = review_prompt(&Scope::Branch("origin/main".into()), "b");
        assert!(p.contains("`git log --oneline origin/main..HEAD` and `git diff origin/main...HEAD`"));
    }

    #[test]
    fn prompt_lists_each_comment_with_its_line() {
        let mut removed = comment(7, "  old();");
        removed.old = true;
        let p = prompt(&[&comment(3, "let x = 1;"), &removed]);
        assert_eq!(
            p,
            "Review comments on your changes. Please address each one:\n\na.rs:3\n> let x = 1;\nwhy?\n\n\
             a.rs:7 (removed line)\n> old();\nwhy?\n"
        );
    }
}
