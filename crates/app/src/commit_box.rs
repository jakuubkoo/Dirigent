//! The commit box at the bottom of the Changes panel: a multi-line message (`text_area`) with Generate, Amend,
//! and one split button whose main action follows the panel's scope (This agent → the agent's files, with a
//! confirmation; All → the staged changes); its ▾ adds Commit & push / Commit, push & create PR. One per repo (the draft survives tab switches); the git work happens in the
//! workspace (`run_git`), off the UI thread.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use gpui::{
    ClickEvent, ClipboardItem, Context, FocusHandle, KeyDownEvent, TextLayout, WeakEntity, Window, div, prelude::*,
};

use crate::text_area::{Key, TextArea};
use crate::theme::{self, radius, space, text_size, z};
use crate::ui::{self, icon, tip};
use crate::workspace::Workspace;

const MIN_LINES: usize = 3;
const MAX_LINES: usize = 10;

pub struct CommitBox {
    pub root: PathBuf,
    pub area: TextArea,
    pub amend: bool,
    pub generating: bool,
    focus: FocusHandle,
    /// This frame's line layouts (for clicks and the cursor).
    layouts: Rc<RefCell<Vec<TextLayout>>>,
    workspace: WeakEntity<Workspace>,
    /// Pushed by the workspace with each panel sync.
    pub props: Props,
}

#[derive(Clone, Default, PartialEq)]
pub struct Props {
    pub staged: usize,
    /// The active tab's agent has changed files here (count).
    pub agent_files: Option<usize>,
    /// The main button commits the agent's files (This agent shown and it has some).
    pub scope_agent: bool,
    pub busy: bool,
}

/// `text` without `message`, its first or last paragraphs; None: it isn't there.
fn without<'a>(text: &'a str, message: &str) -> Option<&'a str> {
    if text == message {
        return Some("");
    }
    let first = text.strip_prefix(message).and_then(|t| t.strip_prefix("\n\n"));
    first.or_else(|| text.strip_suffix(message).and_then(|t| t.strip_suffix("\n\n")))
}

impl CommitBox {
    /// Its message goes on in another window.
    pub fn set_workspace(&mut self, workspace: WeakEntity<Workspace>) {
        self.workspace = workspace;
    }

    pub fn new(root: PathBuf, workspace: WeakEntity<Workspace>, cx: &mut Context<Self>) -> Self {
        Self {
            root,
            area: TextArea::default(),
            amend: false,
            generating: false,
            focus: cx.focus_handle(),
            layouts: Default::default(),
            workspace,
            props: Props::default(),
        }
    }

    pub fn set_props(&mut self, props: Props, cx: &mut Context<Self>) {
        if props != self.props {
            self.props = props;
            cx.notify();
        }
    }

    /// The message to commit (trimmed; None when empty).
    pub fn message(&self) -> Option<String> {
        let m = self.area.text.trim();
        (!m.is_empty()).then(|| m.to_string())
    }

    /// `message` is committed: leaves only another window's text joined with it (`take_commit_boxes`).
    pub fn committed(&mut self, message: &str, cx: &mut Context<Self>) {
        let rest = without(self.area.text.trim(), message).unwrap_or_default().to_string();
        self.area = TextArea::default();
        if !rest.is_empty() {
            self.area.set_text(&rest);
        }
        self.amend = false;
        cx.notify();
    }

    /// Whether `message` is all or a joined part of the text.
    pub fn holds(&self, message: &str) -> bool {
        without(self.area.text.trim(), message).is_some()
    }

    pub fn set_message(&mut self, text: &str, cx: &mut Context<Self>) {
        self.area.set_text(text);
        cx.notify();
    }

    /// Whether the main button / Ctrl+Enter can run.
    fn can_commit(&self) -> bool {
        let p = &self.props;
        let what = if p.scope_agent { p.agent_files.is_some_and(|n| n > 0) } else { p.staged > 0 || self.amend };
        self.message().is_some() && !p.busy && what
    }

    fn key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let (ctrl, shift) = (crate::keys::ctrl(ks), ks.modifiers.shift);
        if ctrl && ks.key == "enter" {
            if self.can_commit() {
                let (root, ws) = (self.root.clone(), self.workspace.clone());
                // Later, and not `cx.defer_in` (it holds this box): the workspace reads the box back while committing.
                window.defer(cx, move |window, cx| {
                    let _ = ws.update(cx, |w, cx| w.commit_main(root, Vec::new(), window, cx));
                });
            }
            cx.stop_propagation();
            return;
        }
        if ks.key == "escape" {
            let ws = self.workspace.clone();
            cx.defer_in(window, move |_, window, cx| {
                let _ = ws.update(cx, |w, cx| w.focus_main(window, cx));
            });
            cx.stop_propagation();
            return;
        }
        let result = if ctrl && ks.key == "v" {
            match cx.read_from_clipboard().and_then(|c| c.text()) {
                Some(text) => {
                    self.area.insert(&text, false);
                    Key::Changed
                }
                None => Key::Ignored,
            }
        } else {
            self.area.key(&ks.key, crate::keys::text(ks).as_deref(), ctrl, shift)
        };
        match result {
            Key::Ignored => return,
            Key::Copy(text) => cx.write_to_clipboard(ClipboardItem::new_string(text)),
            Key::Changed | Key::Moved => {}
        }
        cx.stop_propagation();
        cx.notify();
    }
}

impl Render for CommitBox {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme::get();
        let focused = self.focus.is_focused(window);
        let line_h = window.line_height();
        let empty = self.area.text.is_empty();
        // Nothing to commit and nothing typed: one line until it's clicked (the panel's list gets the room).
        let p = &self.props;
        let idle =
            empty && !focused && !self.amend && !self.generating && p.staged == 0 && p.agent_files.unwrap_or(0) == 0;
        let placeholder = if self.amend { "Amended message" } else { crate::keys::sub("Message (Ctrl+Enter commits)") };
        let editor = ui::text_area_box(
            "commit-message",
            &self.area,
            &[],
            &self.layouts,
            focused,
            (if idle { 1 } else { MIN_LINES }, MAX_LINES),
            false,
            line_h,
            |b: &mut Self| Some(&mut b.area),
            |b, window, cx| window.focus(&b.focus, cx),
            cx,
        )
        .track_focus(&self.focus)
        .key_context("CommitBox")
        .on_key_down(cx.listener(Self::key))
        .when(empty && !focused, |d| {
            d.child(div().absolute().top(z(space::SM)).left(z(space::MD)).text_color(t.text.faint).child(placeholder))
        });
        let p = &self.props;
        let ws = self.workspace.clone();
        let can = self.can_commit();
        let root = self.root.clone();
        let generating = self.generating;
        let scope_agent = p.scope_agent;
        // ✦ next to Amend (it sat over the text in the box): a message for exactly what the main button commits.
        let generate = {
            let (root, ws) = (root.clone(), ws.clone());
            div()
                .id("generate")
                .flex_none()
                .p(z(space::XS))
                .rounded(z(radius::SM))
                .when(!generating, |d| d.cursor_pointer().hover(|s| s.bg(t.bg.hover)))
                .when(generating, |d| d.cursor_not_allowed())
                .child(ui::icon(icon::GENERATE, 13., if generating { t.text.faint } else { t.accent }))
                .tooltip(tip(match (generating, scope_agent) {
                    (true, _) => "Generating…",
                    (false, true) => "Write a message for the agent's files (whole contents vs HEAD; claude -p, Haiku)",
                    (false, false) => "Write a message for the staged diff (claude -p, Haiku)",
                }))
                .on_click(move |_: &ClickEvent, _, cx| {
                    if !generating {
                        let _ = ws.update(cx, |w, cx| w.generate_message(root.clone(), scope_agent, cx));
                    }
                })
        };
        let label = match (scope_agent, self.amend) {
            (true, false) => {
                format!("Commit agent's {} file{}…", p.agent_files.unwrap_or(0), plural(p.agent_files.unwrap_or(0)))
            }
            (true, true) => {
                format!("Amend with agent's {} file{}…", p.agent_files.unwrap_or(0), plural(p.agent_files.unwrap_or(0)))
            }
            (false, true) => "Amend".to_string(),
            (false, false) if p.staged == 0 => "Nothing staged".to_string(),
            (false, false) => format!("Commit {} staged", p.staged),
        };
        let more_ok = self.message().is_some() && !p.busy;
        let (r1, r2, r3) = (root.clone(), root.clone(), root);
        let (w1, w2, w3) = (ws.clone(), ws.clone(), ws);
        // The ▾ menu hangs from the whole split button (it flips above when the panel's bottom is near).
        let (split_at, split_probe) = ui::bounds_probe();
        let split = div()
            .relative()
            .child(split_probe)
            .flex_none()
            .flex()
            .h(z(26.))
            .rounded(z(radius::MD))
            .overflow_hidden()
            .text_size(z(text_size::SM))
            .when(can, |d| d.bg(t.accent).text_color(t.text.on_accent))
            .when(!can, |d| d.border_1().border_color(t.border.subtle).text_color(t.text.faint))
            .child(
                div()
                    .id("commit-go")
                    .flex()
                    .items_center()
                    .px(z(space::MD))
                    .when(can, |d| d.cursor_pointer().hover(|s| s.opacity(0.85)))
                    .when(!can, |d| d.cursor_not_allowed())
                    .child(label)
                    .tooltip(tip(if scope_agent {
                        crate::keys::sub(
                            "Commit only this session's agent files (asks first; Ctrl+Enter). All shows every change.",
                        )
                    } else {
                        crate::keys::sub("Commit the staged changes (Ctrl+Enter)")
                    }))
                    .on_click(move |_: &ClickEvent, window, cx| {
                        if can {
                            let _ = w1.update(cx, |w, cx| w.commit_main(r1.clone(), Vec::new(), window, cx));
                        }
                    }),
            )
            .child(div().w(z(1.)).my(z(4.)).bg(if can { t.text.on_accent } else { t.border.subtle }).opacity(0.5))
            .child(
                div()
                    .id("commit-more")
                    .flex()
                    .items_center()
                    .px(z(space::XS))
                    .when(more_ok, |d| d.cursor_pointer().hover(|s| s.bg(t.bg.hover)))
                    .when(!more_ok, |d| d.cursor_not_allowed())
                    .child(ui::icon(icon::CHEVRON_DOWN, 12., if can { t.text.on_accent } else { t.text.dim }))
                    .tooltip(tip("Commit & push, commit, push & create PR, commit the agent's files"))
                    .on_click(move |ev: &ClickEvent, _, cx| {
                        if more_ok {
                            let (at, below) = (ev.position(), split_at.get());
                            let _ = w2.update(cx, |w, cx| {
                                w.open_git_menu(r2.clone(), crate::workspace::GitMenu::Commit, at, below, cx)
                            });
                        }
                    }),
            );
        let row = div()
            .flex()
            .items_center()
            .gap(z(space::SM))
            .text_size(z(text_size::SM))
            .text_color(t.text.muted)
            .child(
                div()
                    .id("commit-amend")
                    .flex()
                    .items_center()
                    .gap(z(space::XS))
                    .cursor_pointer()
                    .child(ui::checkbox(if self.amend { ui::Check::On } else { ui::Check::Off }))
                    .child("Amend")
                    .tooltip(tip("Rewrite the last commit (prefills its message)"))
                    .on_click(move |_: &ClickEvent, _, cx| {
                        let _ = w3.update(cx, |w, cx| w.toggle_amend(r3.clone(), cx));
                    }),
            )
            .child(generate)
            .child(div().flex_1())
            .child(split);
        div().flex().flex_col().gap(z(space::SM)).px(z(space::MD)).py(z(space::MD)).child(editor).child(row)
    }
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

#[cfg(test)]
mod tests {
    use super::without;

    #[test]
    fn a_commit_leaves_the_text_joined_from_another_window() {
        assert_eq!(without("Fix a\n\nWhy", "Fix a\n\nWhy"), Some(""));
        assert_eq!(without("Mine\n\nFix a", "Fix a"), Some("Mine"));
        assert_eq!(without("Fix a\n\nTheirs", "Fix a"), Some("Theirs"));
        assert_eq!(without("Fix ab", "Fix a"), None);
    }
}
