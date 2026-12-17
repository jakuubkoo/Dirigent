//! Review comments on diff lines: kept per repo (and in the state file), sent to the session's Claude as one
//! prompt. A comment is pinned to a line by its number and text; when the diff changes it moves to the nearest
//! line with the same text, or becomes outdated (still listed and sent, no line marker).

use std::path::PathBuf;

use git::LineKind;
use git::layout::Layout;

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
}

/// Longest quoted line in the prompt.
const MAX_QUOTE: usize = 200;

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
pub fn anchor(comments: &mut [Comment], root: &std::path::Path, path: &str, layout: &Layout) {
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
            Some(&n) => (c.line, c.outdated) = (n, false),
            None => c.outdated = true,
        }
    }
}

/// One prompt for every comment: file:line, the quoted line, the comment.
pub fn prompt(comments: &[&Comment]) -> String {
    let mut s = String::from("Review comments on your changes. Please address each one:\n");
    for c in comments {
        let quote: String = c.quote.trim().chars().take(MAX_QUOTE).collect();
        let side = if c.old { " (removed line)" } else { "" };
        s.push_str(&format!("\n{}:{}{side}\n> {quote}\n{}\n", c.path, c.line, c.text.trim()));
    }
    s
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
        }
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
