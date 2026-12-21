//! A host file or diff over the remote terminal: its lines (numbers, syntax colors), drawn as one long list.

use std::ops::Range;

use gpui::{HighlightStyle, ListHorizontalSizingBehavior, StyledText, UniformListScrollHandle, div, uniform_list};

use super::*;
use crate::theme::{self, space, z};

#[derive(Debug, Default, PartialEq)]
pub(super) struct Line {
    /// Its number on the old and new side (a file has the new one only).
    old: Option<u32>,
    new: Option<u32>,
    /// `+`, `-`, `@` (hunk), `m` (git's note), else a plain line.
    kind: char,
    text: SharedString,
    spans: Vec<(Range<u32>, u8)>,
}

#[derive(Default)]
pub(super) struct Code {
    lines: Vec<Line>,
    /// The longest line: the list scrolls sideways to its end.
    widest: usize,
    diff: bool,
    /// The line a search result opened (0-based).
    pub mark: Option<usize>,
}

impl Code {
    fn new(lines: Vec<Line>, diff: bool) -> Self {
        let widest = (0..lines.len()).max_by_key(|&i| lines[i].text.len()).unwrap_or(0);
        Self { lines, widest, diff, mark: None }
    }

    /// A file's text, colored by its name. Slow on big files: run off the UI thread.
    pub fn file(rel: &str, text: &str) -> Self {
        let colors = syntax::detect(Path::new(rel))
            .filter(|_| !crate::diff_syntax::syntax_off())
            .and_then(|lang| syntax::highlight(lang, text, &Default::default()).ok());
        let lines = text.lines().enumerate().map(|(i, l)| Line {
            new: Some(i as u32 + 1),
            kind: ' ',
            text: git::text::display_line(l, 0).into(),
            spans: colors.as_ref().and_then(|h| h.lines.get(i)).map_or(Vec::new(), |s| {
                git::text::display_spans(l, s).into_iter().map(|(r, c)| (r, u8::from(c))).collect()
            }),
            old: None,
        });
        Self::new(lines.collect(), false)
    }

    /// A diff as git printed it (`FileDiff::lines`): numbered, without the file headers and the +/- column.
    pub fn diff(lines: &[(char, String)]) -> Self {
        let (mut old, mut new) = (0u32, 0u32);
        let mut out = Vec::new();
        for (kind, text) in lines {
            let mut line = Line { kind: *kind, ..Default::default() };
            match kind {
                'h' => continue,
                '@' => {
                    (old, new) = hunk_starts(text).unwrap_or((0, 0));
                    line.text = text.clone().into();
                }
                'm' => line.text = text.clone().into(),
                _ => {
                    if *kind != '+' {
                        line.old = Some(old);
                        old += 1;
                    }
                    if *kind != '-' {
                        line.new = Some(new);
                        new += 1;
                    }
                    line.text = text.get(1..).unwrap_or_default().to_string().into();
                }
            }
            out.push(line);
        }
        Self::new(out, true)
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }
}

/// `@@ -12,3 +14,5 @@ …`: (12, 14).
fn hunk_starts(text: &str) -> Option<(u32, u32)> {
    let mut parts = text.split_whitespace().skip(1);
    let mut start = |sign| parts.next()?.strip_prefix(sign)?.split(',').next()?.parse().ok();
    Some((start('-')?, start('+')?))
}

/// The lines, in the terminal's font size and line height.
pub(super) fn view(
    code: Arc<Code>,
    scroll: &UniformListScrollHandle,
    m: &crate::terminal_element::Metrics,
) -> gpui::AnyElement {
    let (lh, widest) = (m.line_height, code.widest);
    let digits = code.lines.iter().filter_map(|l| l.old.max(l.new)).max().unwrap_or(1).to_string().len();
    let gutter = m.cell_width * digits as f32 + z(space::MD);
    let list = uniform_list("remote-code", code.lines.len(), move |range, _, _| {
        let t = theme::get();
        range
            .map(|ix| {
                let l = &code.lines[ix];
                let (bg, fg) = match l.kind {
                    '+' => (Some(t.diff.add_bg), t.diff.add_fg),
                    '-' => (Some(t.diff.del_bg), t.diff.del_fg),
                    '@' => (None, t.diff.hunk),
                    'm' => (None, t.text.dim),
                    _ => (None, t.diff.context),
                };
                let bg = if code.mark == Some(ix) { Some(t.bg.selected) } else { bg };
                let number = |n: Option<u32>| {
                    div()
                        .flex_none()
                        .w(gutter)
                        .flex()
                        .justify_end()
                        .text_color(t.diff.gutter)
                        .children(n.map(|n| n.to_string()))
                };
                let colors = l.spans.iter().filter_map(|(r, c)| {
                    let color = Some(t.syntax.color(*c)?.into());
                    Some((r.start as usize..r.end as usize, HighlightStyle { color, ..Default::default() }))
                });
                div()
                    .h(lh)
                    .min_w_full()
                    .flex()
                    .whitespace_nowrap()
                    .when_some(bg, |d, bg| d.bg(bg))
                    .when(code.diff, |d| d.child(number(l.old)))
                    .child(number(l.new))
                    .child(div().flex_none().w(z(space::XL)).flex().justify_center().text_color(fg).children(
                        match l.kind {
                            '+' => Some("+"),
                            '-' => Some("−"),
                            _ => None,
                        },
                    ))
                    .child(
                        div()
                            .flex_none()
                            .pr(z(space::XL))
                            .text_color(fg)
                            .child(StyledText::new(l.text.clone()).with_highlights(colors)),
                    )
            })
            .collect::<Vec<_>>()
    })
    .with_width_from_item(Some(widest))
    .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
    .track_scroll(scroll)
    .size_full();
    div()
        .size_full()
        .py(z(space::SM))
        .font_family(theme::MONO_FONT)
        .text_size(m.font_size)
        .line_height(lh)
        .child(list)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_diff_is_numbered_on_both_sides() {
        let raw = [('h', "diff --git a/a b/a"), ('@', "@@ -3,2 +5,2 @@ fn x"), (' ', " a"), ('-', "-b"), ('+', "+c")];
        let c = Code::diff(&raw.map(|(k, t)| (k, t.to_string())));
        let got: Vec<_> = c.lines.iter().map(|l| (l.old, l.new, l.text.as_ref())).collect();
        assert_eq!(
            got,
            [(None, None, "@@ -3,2 +5,2 @@ fn x"), (Some(3), Some(5), "a"), (Some(4), None, "b"), (None, Some(6), "c")]
        );
    }
}
