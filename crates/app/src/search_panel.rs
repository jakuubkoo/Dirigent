//! The "Search" tab of the right panel: text search in the active project's files (plain / regex, case, whole
//! word). Results stream in per file from worker threads (`git::search`); a new query cancels the running one.
//! Handlers that call into the workspace are plain closures with a weak handle (the workspace updates this view).

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use git::search::{FileHits, Query};
use gpui::{
    ClickEvent, Context, FocusHandle, Focusable, HighlightStyle, KeyDownEvent, Pixels, ScrollStrategy, SharedString,
    StyledText, Task, UniformListScrollHandle, WeakEntity, Window, div, prelude::*, uniform_list,
};

use crate::line_edit::{Edit, LineEdit};
use crate::scrollbar::{self, scrollbar};
use crate::theme::{self, height, radius, space, text_size, z};
use crate::ui;
use crate::workspace::Workspace;

/// Typing pause before a search starts.
const DEBOUNCE: Duration = Duration::from_millis(150);

pub struct SearchPanel {
    pub query: Query,
    edit: LineEdit,
    root: Option<PathBuf>,
    /// The results came from the host's session (remote mode): open there.
    remote: bool,
    results: Vec<FileHits>,
    /// Flattened list: (file, None) = its header, (file, Some(hit)).
    rows: Vec<(usize, Option<usize>)>,
    hits: usize,
    running: bool,
    capped: bool,
    error: Option<String>,
    cancel: Arc<AtomicBool>,
    sel: usize,
    scroll: UniformListScrollHandle,
    drag: scrollbar::Drag,
    focus: FocusHandle,
    workspace: WeakEntity<Workspace>,
    line_height: Pixels,
    font_size: Pixels,
    _task: Option<Task<()>>,
}

impl SearchPanel {
    pub fn new(workspace: WeakEntity<Workspace>, m: &crate::terminal_element::Metrics, cx: &mut Context<Self>) -> Self {
        Self {
            query: Query::default(),
            edit: LineEdit::new(""),
            root: None,
            remote: false,
            results: Vec::new(),
            rows: Vec::new(),
            hits: 0,
            running: false,
            capped: false,
            error: None,
            cancel: Default::default(),
            sel: 0,
            scroll: UniformListScrollHandle::new(),
            drag: Default::default(),
            focus: cx.focus_handle(),
            workspace,
            line_height: m.line_height,
            font_size: m.font_size - z(1.),
            _task: None,
        }
    }

    pub fn set_metrics(&mut self, m: &crate::terminal_element::Metrics, cx: &mut Context<Self>) {
        (self.line_height, self.font_size) = (m.line_height, m.font_size - z(1.));
        cx.notify();
    }

    /// The Command Center's `#` text: replaces the query and searches again.
    pub fn set_text(&mut self, text: &str, cx: &mut Context<Self>) {
        if self.edit.text != text {
            self.edit = LineEdit::new(text);
            self.restart(cx);
        }
    }

    /// Another host is in front: what was found on the one before would open there. `ready`: it can be searched.
    pub fn host_changed(&mut self, ready: bool, cx: &mut Context<Self>) {
        if !self.remote {
            return;
        }
        if !ready {
            self.edit = LineEdit::default(); // a search now would be this machine's
        }
        self.restart(cx);
    }

    /// Cancels the running search and starts the current query after a short pause (typing restarts the pause).
    fn restart(&mut self, cx: &mut Context<Self>) {
        self.cancel.store(true, Ordering::Relaxed);
        self.cancel = Arc::new(AtomicBool::new(false));
        self.query.text = self.edit.text.clone();
        (self.results, self.rows, self.hits, self.sel) = (Vec::new(), Vec::new(), 0, 0);
        (self.capped, self.error) = (false, None);
        self.running = !self.query.text.is_empty();
        cx.notify();
        if !self.running {
            self._task = None;
            return;
        }
        let re = match self.query.compile() {
            Ok(re) => re,
            Err(e) => {
                (self.error, self.running) = (Some(e), false);
                return;
            }
        };
        let (ws, cancel) = (self.workspace.clone(), self.cancel.clone());
        self._task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DEBOUNCE).await;
            let query = this.update(cx, |p, _| p.query.clone()).ok();
            let remote = query.and_then(|q| ws.update(cx, |w, _| w.remote_search(&q)).ok().flatten());
            let _ = this.update(cx, |p, _| p.remote = remote.is_some());
            if let Some(rx) = remote {
                let found = rx.recv().await.ok();
                let _ = this.update(cx, |p, cx| {
                    p.running = false;
                    if let Some(f) = found {
                        (p.capped, p.error) = (f.capped, f.error);
                        let batch = f
                            .files
                            .into_iter()
                            .map(|(rel, hits)| FileHits {
                                rel,
                                hits: hits
                                    .into_iter()
                                    .map(|(line, text, a, b)| git::search::Hit { line, text, range: a..b })
                                    .collect(),
                            })
                            .collect();
                        p.add(batch, cx);
                    }
                    cx.notify();
                });
                return;
            }
            let Ok(Some((root, files))) = ws.update(cx, |w, cx| w.project_files(false, cx)) else {
                let _ = this.update(cx, |p, cx| {
                    (p.running, p.error) = (false, Some("No project: open a session first".into()));
                    cx.notify();
                });
                return;
            };
            let (files, _) = files.await;
            let _ = this.update(cx, |p, _| p.root = Some(root.clone()));
            let (tx, rx) = async_channel::unbounded::<FileHits>();
            let threads = std::thread::available_parallelism().map_or(4, |n| n.get().saturating_sub(1)).clamp(1, 8);
            let c = cancel.clone();
            let done = std::thread::Builder::new().name("search".into()).spawn(move || {
                git::search::search(&root, &files, &re, threads, &c, &|f| {
                    let _ = tx.send_blocking(f);
                })
            });
            // Everything that arrived since the last frame goes in at once: one render per batch.
            while let Ok(first) = rx.recv().await {
                let mut batch = vec![first];
                while let Ok(more) = rx.try_recv() {
                    batch.push(more);
                }
                if this.update(cx, |p, cx| p.add(batch, cx)).is_err() {
                    cancel.store(true, Ordering::Relaxed);
                    return;
                }
            }
            let capped = done.ok().and_then(|h| h.join().ok()).unwrap_or(false);
            let _ = this.update(cx, |p, cx| {
                (p.running, p.capped) = (false, capped);
                cx.notify();
            });
        }));
    }

    fn add(&mut self, batch: Vec<FileHits>, cx: &mut Context<Self>) {
        for f in batch {
            let i = self.results.len();
            self.hits += f.hits.len();
            self.rows.push((i, None));
            self.rows.extend((0..f.hits.len()).map(|h| (i, Some(h))));
            self.results.push(f);
        }
        cx.notify();
    }

    fn toggle(&mut self, which: char, cx: &mut Context<Self>) {
        match which {
            'r' => self.query.regex = !self.query.regex,
            'c' => self.query.case = !self.query.case,
            _ => self.query.word = !self.query.word,
        }
        self.restart(cx);
    }

    /// Opens row `ix` (a header opens the file, a hit the file at its line with the match marked).
    fn open(&self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.remote {
            let Some(&(f, hit)) = self.rows.get(ix) else { return };
            let line = hit.map(|h| self.results[f].hits[h].line);
            let (rel, ws) = (self.results[f].rel.clone(), self.workspace.clone());
            window.defer(cx, move |window, cx| {
                let _ = ws.update(cx, |w, cx| w.remote_open(Some(rel), line, window, cx));
            });
            return;
        }
        let (Some(root), Some(&(f, hit))) = (&self.root, self.rows.get(ix)) else { return };
        let file = &self.results[f];
        let path = root.join(&file.rel);
        let target = hit.map(|h| {
            let h = &file.hits[h];
            (h.line, h.text[h.range.clone()].to_string())
        });
        let ws = self.workspace.clone();
        // Deferred: the workspace updates this panel while opening.
        window.defer(cx, move |window, cx| {
            let _ = ws.update(cx, |w, cx| w.open_search_hit(path, target, window, cx));
        });
    }

    fn key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let m = ks.modifiers;
        match ks.key.as_str() {
            "up" | "down" if !self.rows.is_empty() => {
                let last = self.rows.len() - 1;
                self.sel = if ks.key == "up" { self.sel.saturating_sub(1) } else { (self.sel + 1).min(last) };
                self.scroll.scroll_to_item(self.sel, ScrollStrategy::Nearest);
                cx.notify();
            }
            "enter" => self.open(self.sel, window, cx),
            "escape" => {
                let ws = self.workspace.clone();
                window.defer(cx, move |window, cx| {
                    let _ = ws.update(cx, |w, cx| w.focus_main(window, cx));
                });
            }
            "r" | "c" | "w" if m.alt && !m.control => self.toggle(ks.key.chars().next().unwrap_or('w'), cx),
            _ => match self.edit.key(ks, cx) {
                Edit::Changed => self.restart(cx),
                Edit::Moved => cx.notify(),
                Edit::Submit => self.open(self.sel, window, cx),
                Edit::Ignored | Edit::Cancel => return,
            },
        }
        cx.stop_propagation();
    }

    pub fn focus_results(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        cx.notify();
    }
}

impl Focusable for SearchPanel {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for SearchPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme::get();
        let focused = self.focus.is_focused(window);
        let toggle = |id, label, on, hint, which: char, cx: &mut Context<Self>| {
            ui::toggle(id, label, on, hint).on_click(cx.listener(move |p, _: &ClickEvent, _, cx| p.toggle(which, cx)))
        };
        let status = match (&self.error, self.running, self.hits) {
            (Some(e), ..) => e.clone(),
            (None, _, _) if self.query.text.is_empty() => {
                crate::keys::sub("Type to search the project's files (Ctrl+Shift+F)").into()
            }
            (None, true, 0) => "Searching…".into(),
            (None, running, n) => format!(
                "{n} result{} in {} file{}{}{}",
                if n == 1 { "" } else { "s" },
                self.results.len(),
                if self.results.len() == 1 { "" } else { "s" },
                if self.capped { " (more not shown)" } else { "" },
                if running { " …" } else { "" }
            ),
        };
        let header = div()
            .flex()
            .flex_col()
            .flex_none()
            .gap(z(space::XS))
            .p(z(space::MD))
            .border_b_1()
            .border_color(t.border.subtle)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(z(space::XS))
                    .child(div().flex_1().min_w_0().child(ui::text_input(&self.edit, focused, "Search in files")))
                    .child(toggle("s-regex", ".*", self.query.regex, "Regular expression  Alt+R", 'r', cx))
                    .child(toggle("s-case", "Aa", self.query.case, "Match case  Alt+C", 'c', cx))
                    .child(toggle("s-word", "ab", self.query.word, "Whole word  Alt+W", 'w', cx)),
            )
            .child(
                div()
                    .text_size(z(text_size::XS))
                    .text_color(if self.error.is_some() { t.state.error } else { t.text.dim })
                    .child(status),
            );
        let (lh, sel) = (self.line_height.max(z(height::list_row())), self.sel);
        let list = uniform_list(
            "search-rows",
            self.rows.len(),
            cx.processor(move |p: &mut SearchPanel, range: std::ops::Range<usize>, _, cx| {
                let t = theme::get();
                range
                    .map(|ix| {
                        let (f, hit) = p.rows[ix];
                        let file = &p.results[f];
                        // An inset rounded highlight (like the other lists); hits sit under the file name, not
                        // under its icon, so each file reads as one block.
                        let body = div()
                            .size_full()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(z(space::SM))
                            .px(z(space::SM))
                            .rounded(z(radius::MD))
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .when(ix == sel, |d| d.bg(t.bg.selected))
                            .when(ix != sel, |d| d.group_hover("search-row", |s| s.bg(t.bg.hover)));
                        let body = match hit {
                            None => {
                                let (dir, name) =
                                    file.rel.rsplit_once('/').map_or(("", file.rel.as_str()), |(d, n)| (d, n));
                                body.child(ui::icon(ui::file_icon(name), 14., ui::file_color(name)))
                                    .child(
                                        div()
                                            .flex_none()
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(t.text.primary)
                                            .child(name.to_string()),
                                    )
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_size(z(text_size::XS))
                                            .text_color(t.text.dim)
                                            .child(dir.to_string()),
                                    )
                                    .child(
                                        div()
                                            .ml_auto()
                                            .flex_none()
                                            .px(z(space::SM))
                                            .rounded_full()
                                            .bg(t.bg.hover)
                                            .text_size(z(text_size::XS))
                                            .text_color(t.text.muted)
                                            .child(file.hits.len().to_string()),
                                    )
                            }
                            Some(h) => {
                                let h = &file.hits[h];
                                let hl = HighlightStyle {
                                    background_color: Some(t.search_match.into()),
                                    color: Some(t.text.primary.into()),
                                    font_weight: Some(gpui::FontWeight::SEMIBOLD),
                                    ..Default::default()
                                };
                                let (text, range) = excerpt(&h.text, h.range.clone());
                                body.pl(z(space::SM + 14. + space::SM))
                                    .child(
                                        div()
                                            .flex_none()
                                            .min_w(z(28.))
                                            .text_size(z(text_size::XS))
                                            .text_color(t.text.faint)
                                            .child(h.line.to_string()),
                                    )
                                    .child(
                                        div().min_w_0().truncate().text_color(t.text.muted).child(
                                            StyledText::new(SharedString::from(text))
                                                .with_highlights(range.map(|r| (r, hl))),
                                        ),
                                    )
                            }
                        };
                        div()
                            .id(ix)
                            .group("search-row")
                            .w_full()
                            .h(lh)
                            .px(z(space::XS))
                            .cursor_pointer()
                            .on_click(cx.listener(move |p, _: &ClickEvent, window, cx| {
                                p.sel = ix;
                                p.open(ix, window, cx);
                            }))
                            .child(body)
                            .into_any_element()
                    })
                    .collect()
            }),
        )
        .track_scroll(&self.scroll)
        .text_size(self.font_size);
        div()
            .flex()
            .flex_col()
            .size_full()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key))
            .text_size(z(text_size::SM))
            .child(header)
            .child(div().relative().flex_1().min_h_0().child(list.size_full()).child(scrollbar(
                self.scroll.clone(),
                self.drag.clone(),
                cx.entity_id(),
            )))
    }
}

/// What a hit row shows: the line without its indentation and, when the match sits far in, cut to start a little
/// before it ("…" in front), so the match is on screen in a narrow panel. Returns the text and the match's range in
/// it.
fn excerpt(text: &str, r: std::ops::Range<usize>) -> (String, Option<std::ops::Range<usize>>) {
    const LEAD: usize = 16;
    let indent = text.len() - text.trim_start().len();
    let mut cut = indent.min(r.start);
    let before = text[cut..r.start.min(text.len())].chars().count();
    if before > LEAD {
        // Keep LEAD characters before the match.
        cut = text[..r.start].char_indices().rev().nth(LEAD - 1).map_or(cut, |(i, _)| i);
    }
    let prefix = if cut > indent { "…" } else { "" };
    let shown = format!("{prefix}{}", &text[cut..]);
    let range =
        (r.start >= cut && r.end <= text.len()).then(|| r.start - cut + prefix.len()..r.end - cut + prefix.len());
    (shown, range)
}

#[cfg(test)]
mod tests {
    use super::excerpt;

    #[test]
    fn excerpt_keeps_the_match_in_view() {
        assert_eq!(excerpt("    let gp = 1;", 8..10), ("let gp = 1;".into(), Some(4..6)));
        let line = "Signed-By: /etc/apt/keyrings/dirigent.gpg";
        let (shown, r) = excerpt(line, 38..41);
        assert!(shown.starts_with('…') && shown.ends_with("dirigent.gpg"));
        assert_eq!(&shown[r.unwrap()], "gpg");
        // Multi-byte text before the match: cut on a character boundary.
        let (shown, r) = excerpt("ěščřžýáíéůúěščřžýáíé match", 41..46);
        assert_eq!(&shown[r.unwrap()], "match");
    }
}
