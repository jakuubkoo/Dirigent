//! Running a plugin's command or typing its prompt (from the Command Center) and its hooks (on a session's events),
//! only while the plugin is trusted: its files' fingerprint, taken again before every run, must match
//! `plugins.trusted`. A command or prompt asks with a dialog listing what the plugin runs; a hook is skipped (and
//! says so once), as it would fire without a click.

use std::path::PathBuf;
use std::time::Instant;

use super::*;
use crate::plugins::{self, Launch, Plugin, Target};

/// The trust dialog's answer: record `fp` for `id`, then do `ask` with the plugin in `dir`.
pub(super) struct TrustPlugin {
    dir: PathBuf,
    id: String,
    fp: String,
    /// None: trusted from Settings → Plugins, nothing to run now.
    ask: Option<Ask>,
}

/// What was asked of a plugin.
#[derive(Clone, Copy)]
pub(super) enum Ask {
    Command(usize),
    Prompt(usize),
}

impl Workspace {
    /// Checks the plugin in `dir` off the UI thread, then runs `ask` or asks to trust it first.
    pub(super) fn plugin_ask(&mut self, dir: PathBuf, ask: Ask, window: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = self.plugins.iter().find(|p| p.dir == dir).cloned() else { return };
        cx.spawn_in(window, async move |this, cx| {
            let d = dir.clone();
            let fp = cx.background_executor().spawn(async move { plugins::fingerprint(&d) }).await;
            let _ = this.update_in(cx, |w, window, cx| {
                if w.settings.plugins_trusted.get(&p.id) == Some(&fp) {
                    w.plugin_do(&p, ask, window, cx);
                } else {
                    w.plugin_trust_dialog(&p, fp, Some(ask), cx);
                }
            });
        })
        .detach();
    }

    /// Settings → Plugins → Trust…: the dialog, without running anything.
    pub(crate) fn plugin_trust(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        let Some(p) = self.plugins.iter().find(|p| p.dir == dir).cloned() else { return };
        cx.spawn(async move |this, cx| {
            let fp = cx.background_executor().spawn(async move { plugins::fingerprint(&dir) }).await;
            let _ = this.update(cx, |w, cx| w.plugin_trust_dialog(&p, fp, None, cx));
        })
        .detach();
    }

    fn plugin_trust_dialog(&mut self, p: &Plugin, fp: String, ask: Option<Ask>, cx: &mut Context<Self>) {
        let target = self.plugin_target(self.active).map(|(t, _)| t).unwrap_or(Target::Posix);
        let mut body = String::from(
            "A plugin's commands run on this computer with your rights, as if you typed them, and so do the scripts in \
             its folder they call. Trust it only if you trust its author. A change to its files asks again.",
        );
        if !p.commands.is_empty() {
            body.push_str("\n\nIt runs:");
            for c in &p.commands {
                body.push_str(&format!("\n• {}: {}", c.title, c.line(&target)));
            }
        }
        if !(p.hooks.is_empty() && p.status.is_empty()) {
            body.push_str("\n\nIt runs by itself, in the background:");
            for h in &p.hooks {
                body.push_str(&format!("\n• on {}: {}", h.on, h.line(&target)));
            }
            for st in &p.status {
                let secs = st.every().as_secs();
                body.push_str(&format!("\n• every {secs} s, for the status bar: {}", st.line(&target)));
            }
        }
        if !p.prompts.is_empty() {
            body.push_str("\n\nIt types into Claude:");
            for pr in &p.prompts {
                body.push_str(&format!("\n• {}: {}", pr.title, plugins::prompt_text(&pr.text)));
            }
        }
        self.modal = Some(Modal::Confirm {
            title: format!("Trust the plugin {}?", p.name),
            body,
            files: Vec::new(),
            ok: if ask.is_some() { "Trust and run" } else { "Trust" },
            danger: false,
            then: Then::TrustPlugin(TrustPlugin { dir: p.dir.clone(), id: p.id.clone(), fp, ask }),
        });
        cx.notify();
    }

    /// The trust dialog's button: records the fingerprint, then asks again (which checks the files once more).
    pub(super) fn plugin_trusted(&mut self, t: TrustPlugin, window: &mut Window, cx: &mut Context<Self>) {
        let TrustPlugin { dir, id, fp, ask } = t;
        self.change_settings(|s| drop(s.plugins_trusted.insert(id, fp)), cx);
        if let Some(ask) = ask {
            self.plugin_ask(dir, ask, window, cx);
        }
    }

    /// Where tab `i`'s shell runs, and its directory.
    fn plugin_target(&self, i: usize) -> Option<(Target, PathBuf)> {
        let t = self.tabs.get(i)?;
        let dir = if t.dir_missing { home() } else { t.cwd.clone() };
        if let Some(distro) = &t.wsl {
            let linux = git::wsl::to_linux(&dir.to_string_lossy()).unwrap_or_else(|| "~".into());
            return Some((Target::Wsl { distro: distro.clone(), linux }, dir));
        }
        Some((if cfg!(windows) { Target::PowerShell } else { Target::Posix }, dir))
    }

    fn plugin_do(&mut self, p: &Plugin, ask: Ask, window: &mut Window, cx: &mut Context<Self>) {
        let Some((target, dir)) = self.plugin_target(self.active) else {
            return self.flash("Plugins run in a session: open one first".into(), cx);
        };
        match ask {
            Ask::Prompt(n) => {
                let Some(pr) = p.prompts.get(n) else { return };
                let text = plugins::prompt_text(&pr.text);
                let Some(view) = self.tabs[self.active].view.clone() else { return };
                // Only into a program that asked for bracketed paste (Claude's prompt): in a bare shell a line break
                // would run what came before it.
                if !view.update(cx, |v, cx| v.paste_bracketed(&text, cx)) {
                    self.flash(format!("{}: Claude isn't at its prompt in this session", pr.title), cx);
                }
            }
            Ask::Command(n) => {
                let Some(c) = p.commands.get(n) else { return };
                let l = plugins::launch(&target, c.line(&target), &p.dir, &dir, c.terminal);
                if c.terminal {
                    self.plugin_terminal(l, matches!(target, Target::Wsl { .. }), window, cx);
                } else {
                    let title = c.title.clone();
                    self.flash(format!("{title}: running…"), cx);
                    cx.spawn(async move |this, cx| {
                        let out = cx.background_executor().spawn(async move { plugins::run(&l) }).await;
                        let _ = this.update(cx, |w, cx| {
                            let text = match out {
                                Ok(line) if line.is_empty() => format!("{title}: done"),
                                Ok(line) => format!("{title}: {line}"),
                                Err(e) => format!("{title} failed: {e}"),
                            };
                            w.flash(text, cx);
                        });
                    })
                    .detach();
                }
            }
        }
    }

    /// The command in a new terminal of the active session, shown.
    fn plugin_terminal(&mut self, l: Launch, wsl: bool, window: &mut Window, cx: &mut Context<Self>) {
        let i = self.active;
        let mut cmd = session::CommandBuilder::new(&l.program);
        cmd.args(&l.args);
        cmd.env_remove("WSL_UTF8");
        for (k, v) in &l.env {
            cmd.env(k, v);
        }
        let opts = session::Opts { any_host: wsl, on_prompt: None };
        let session = match Session::spawn_command_with(cmd, &l.cwd, self.applied, opts) {
            Ok(s) => s,
            Err(e) => return self.flash(format!("Couldn't start {}: {e}", l.program), cx),
        };
        let (metrics, ws) = (self.metrics.clone(), cx.entity().downgrade());
        let unix = !cfg!(windows) || wsl;
        let view = cx.new(|cx| {
            let mut v = TerminalView::new(session, metrics, ws, cx);
            v.unix = unix;
            v
        });
        self.tabs[i].terms.push(view.clone());
        self.show_term(view, window, cx);
        self.mark_dirty(cx);
    }

    /// `on` happened in tab `i`: the enabled plugins' hooks for it run in the background. An untrusted plugin's are
    /// skipped (said once per plugin); a failing one says so.
    pub(super) fn plugin_event(&mut self, i: usize, on: &'static str, note: Option<String>, cx: &mut Context<Self>) {
        let Some((target, dir)) = self.plugin_target(i) else { return };
        let name = self.tab_title(i);
        let runs: Vec<Plugin> = self
            .plugins
            .iter()
            .filter(|p| !self.settings.plugins_disabled.contains(&p.id) && p.hooks.iter().any(|h| h.on == on))
            .cloned()
            .collect();
        for p in runs {
            let Some(want) = self.settings.plugins_trusted.get(&p.id).cloned() else {
                if self.plugin_warned.insert(p.id.clone()) {
                    self.flash(format!("{}'s hooks don't run until you trust it: Settings → Plugins", p.name), cx);
                }
                continue;
            };
            let launches: Vec<Launch> = p
                .hooks
                .iter()
                .filter(|h| h.on == on)
                .map(|h| {
                    plugins::launch(&target, h.line(&target), &p.dir, &dir, false)
                        .with("DIRIGENT_EVENT", on)
                        .with("DIRIGENT_SESSION", &name)
                        .with("DIRIGENT_NOTE", note.as_deref().unwrap_or_default())
                })
                .collect();
            let (pdir, pname) = (p.dir.clone(), p.name.clone());
            cx.spawn(async move |this, cx| {
                let out = cx
                    .background_executor()
                    .spawn(async move {
                        // Checked again here: a changed plugin is no longer the one trusted.
                        if plugins::fingerprint(&pdir) != want {
                            return Err(
                                "its files changed since you trusted it: trust it again in Settings → Plugins".into()
                            );
                        }
                        launches.iter().map(plugins::run).collect::<Result<Vec<_>, String>>()
                    })
                    .await;
                if let Err(e) = out {
                    let _ = this.update(cx, |w, cx| w.flash(format!("{pname} ({on}): {e}"), cx));
                }
            })
            .detach();
        }
    }

    /// Every second: the trusted plugins' status items that are due (their interval passed, or another session is
    /// active) run in the active session, off the UI thread. Trust is as loaded (the card's): a plugin edited since
    /// shows nothing until reloaded and trusted again.
    pub(super) fn plugin_bar_tick(&mut self, cx: &mut Context<Self>) {
        let Some((target, dir)) = self.plugin_target(self.active) else { return };
        let active = self.tabs[self.active].id;
        let mut live = Vec::new();
        for p in &self.plugins {
            let on = !self.settings.plugins_disabled.contains(&p.id)
                && self.settings.plugins_trusted.get(&p.id) == Some(&p.fingerprint);
            for (n, st) in p.status.iter().enumerate().filter(|_| on) {
                let key = (p.dir.clone(), n);
                live.push(key.clone());
                let slot = match self.plugin_bar.iter_mut().find(|s| s.key == key) {
                    Some(s) => s,
                    None => {
                        self.plugin_bar.push(BarItem {
                            key: key.clone(),
                            title: st.title.clone(),
                            from: p.name.clone(),
                            tab: usize::MAX,
                            at: Instant::now(),
                            running: false,
                            text: None,
                        });
                        self.plugin_bar.last_mut().expect("pushed")
                    }
                };
                if slot.running || (slot.tab == active && slot.at.elapsed() < st.every()) {
                    continue;
                }
                if slot.tab != active {
                    slot.text = None; // another session's answer
                }
                (slot.running, slot.tab, slot.at) = (true, active, Instant::now());
                let l = plugins::launch(&target, st.line(&target), &p.dir, &dir, false);
                cx.spawn(async move |this, cx| {
                    let out = cx.background_executor().spawn(async move { plugins::run(&l) }).await;
                    let _ = this.update(cx, |w, cx| {
                        if let Some(s) = w.plugin_bar.iter_mut().find(|s| s.key == key) {
                            s.running = false;
                            if s.tab == active {
                                s.text = Some(out);
                            }
                            cx.notify();
                        }
                    });
                })
                .detach();
            }
        }
        let before = self.plugin_bar.len();
        self.plugin_bar.retain(|s| live.contains(&s.key));
        if before != self.plugin_bar.len() {
            cx.notify();
        }
    }
}

/// A plugin's status bar item and its last answer.
pub(super) struct BarItem {
    key: (PathBuf, usize),
    pub title: String,
    /// The plugin's name.
    pub from: String,
    /// The tab id it last ran for.
    tab: usize,
    at: Instant,
    running: bool,
    pub text: Option<Result<String, String>>,
}
