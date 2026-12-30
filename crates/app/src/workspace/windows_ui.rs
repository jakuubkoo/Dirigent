//! A session's way to another window and what closing a window asks (`crate::windows` moves them).

use super::*;
use crate::settings::ClosingWindow;
use crate::windows::{self, To};

/// What every window holds a copy of; a change in one goes to the others (`windows::share`).
#[derive(Clone, PartialEq)]
pub struct Common {
    projects: crate::projects::Projects,
    own_groups: Vec<crate::projects::OwnGroup>,
    collapsed: HashSet<PathBuf>,
    comments: Vec<crate::review::Comment>,
    pr_hint_shown: bool,
    last_dir: PathBuf,
    remote_hosts: Vec<String>,
    remote_names: std::collections::BTreeMap<String, String>,
    remote_projects: std::collections::BTreeMap<String, crate::projects::Projects>,
    update: Option<(crate::update::Version, crate::update::Phase)>,
    browser: Option<crate::browser_own::Version>,
}

/// What the settings' theme and icons are looked up in.
#[derive(Clone)]
pub struct Look {
    plugins: Vec<crate::plugins::Plugin>,
    theme_files: Vec<crate::theme::User>,
}

/// A session between two windows.
pub struct Moved {
    tab: Tab,
    /// Its repo, still watched.
    repo: Option<(git::Repo, std::rc::Rc<crate::git_panel::Watch>)>,
    /// The file it showed over its terminal, with any unsaved edits.
    file: Option<Entity<FileView>>,
}

impl Moved {
    pub fn id(&self) -> usize {
        self.tab.id
    }

    fn root(&self) -> Option<&PathBuf> {
        if let TabRepo::Repo(root) = &self.tab.repo { Some(root) } else { None }
    }
}

pub type CommitBoxes = Vec<(PathBuf, Entity<crate::commit_box::CommitBox>)>;

impl Workspace {
    pub(crate) fn window_id(&self) -> gpui::WindowId {
        self.window.window_id()
    }

    pub fn has_session(&self, id: usize) -> bool {
        self.tab_idx(id).is_some()
    }

    pub fn has_repo(&self, root: &Path) -> bool {
        self.sessions_here(root) > 0
    }

    fn sessions_here(&self, root: &Path) -> usize {
        self.tabs.iter().filter(|t| matches!(&t.repo, TabRepo::Repo(r) if r == root)).count()
    }

    /// Sessions in the worktree at `root`, in any window.
    pub(super) fn sessions_in(&self, root: &Path, cx: &gpui::App) -> usize {
        self.sessions_here(root)
            + windows::in_others(self.window_id(), cx, |w| vec![w.sessions_here(root)]).iter().sum::<usize>()
    }

    pub fn shown_session(&self) -> Option<usize> {
        self.tabs.get(self.active).map(|t| t.id)
    }

    pub fn visible(&self) -> bool {
        self.window_visible
    }

    /// Nothing here that closing the window would lose.
    pub fn idle(&self) -> bool {
        self.tabs.is_empty()
            && self.remote.is_none()
            && self.browser.is_none()
            && self.modal.is_none()
            && self.own_browser.running.is_none()
    }

    pub fn checks_updates(&self) -> bool {
        self.settings.check_updates
    }

    /// A newer release was found.
    pub fn newer_release(&mut self, v: crate::update::Version, cx: &mut Context<Self>) {
        use crate::update::Phase;
        let had = self.update.as_ref();
        if had.is_none_or(|(had, p)| *had != v && matches!(p, Phase::Available | Phase::Failed(_))) {
            self.update = Some((v, Phase::Available));
            cx.notify();
        }
    }

    pub fn common(&self) -> Common {
        Common {
            projects: self.projects.clone(),
            own_groups: self.own_groups.clone(),
            collapsed: self.collapsed.clone(),
            comments: self.comments.clone(),
            pr_hint_shown: self.pr_hint_shown,
            last_dir: self.last_dir.clone(),
            remote_hosts: self.remote_hosts.clone(),
            remote_names: self.remote_names.clone(),
            remote_projects: self.remote_projects.clone(),
            update: self.update.clone(),
            browser: self.own_browser.installed,
        }
    }

    pub fn set_common(&mut self, new: &Common, cx: &mut Context<Self>) {
        let old = self.common();
        if old == *new {
            return;
        }
        let new = new.clone();
        self.projects = new.projects;
        self.own_groups = new.own_groups;
        self.collapsed = new.collapsed;
        self.comments = new.comments;
        self.pr_hint_shown = new.pr_hint_shown;
        self.last_dir = new.last_dir;
        self.remote_hosts = new.remote_hosts;
        self.remote_names = new.remote_names;
        self.remote_projects = new.remote_projects;
        self.update = new.update;
        self.own_browser.installed = new.browser;
        // A group removed there.
        let ids: Vec<u64> = self.own_groups.iter().map(|g| g.id).collect();
        for t in &mut self.tabs {
            t.group = t.group.filter(|id| ids.contains(id));
        }
        if old.comments != self.comments {
            self.push_comments(cx);
            self.sync_panel(cx);
        }
        self.sync_settings_view(cx);
        cx.notify();
    }

    pub fn look(&self) -> Look {
        Look { plugins: self.plugins.clone(), theme_files: self.theme_files.clone() }
    }

    /// Settings changed in another window (which writes the file), or in the file. `look`: that window's, whose theme
    /// may be from a plugin just installed.
    pub fn take_settings(&mut self, new: Settings, look: Option<Look>, cx: &mut Context<Self>) {
        if let Some(look) = look {
            (self.plugins, self.theme_files) = (look.plugins, look.theme_files);
            self.sync_plugins();
        }
        self.apply_settings(new, cx);
        self.repaint_all(cx); // the theme is the app's: set already, but not drawn here
    }

    /// The settings as another window starts with them.
    pub fn loaded(&self) -> (PathBuf, settings::Loaded) {
        let parsed = settings::Parsed {
            settings: self.settings.clone(),
            notes: self.settings_notes.clone(),
            broken: self.settings_broken,
        };
        let loaded = settings::Loaded {
            parsed,
            text: self.settings_text.clone(),
            themes: self.user_themes.clone(),
            plugins: self.plugins.clone(),
        };
        (self.settings_path.clone(), loaded)
    }

    /// The state of a new window: no sessions yet, its panels hidden.
    pub fn for_new_window(&self, at: Option<gpui::Point<gpui::Pixels>>) -> Saved {
        let mut s = self.snapshot();
        (s.tabs, s.active, s.remote, s.remote_more) = (Vec::new(), 0, None, Vec::new());
        (s.sidebar.open, s.git_panel.open) = (false, false);
        if let Some(w) = &mut s.window {
            w.mode = WindowMode::Windowed;
            // The pointer stays on its title bar.
            (w.x, w.y) = at.map_or((w.x + 40., w.y + 40.), |p| (f32::from(p.x) - 80., f32::from(p.y) - 16.));
        }
        s
    }

    /// Session `id` leaves for another window; what runs in it goes on.
    pub fn give(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) -> Option<Moved> {
        let i = self.tab_idx(id)?;
        let was_active = i == self.active;
        let file = match &self.overlay {
            Some(Overlay::File(f)) if self.tabs[i].files.contains(f) => Some(f.clone()),
            _ => None,
        };
        // Tabs by index, or a dialog about this one.
        self.modal = None;
        self.menu = None;
        self.remove_panes_of(i, cx);
        if was_active {
            self.drop_overlay();
        }
        for v in self.tabs[i].view.iter().chain(&self.tabs[i].terms) {
            v.read(cx).session.set_visible(false);
        }
        let tab = self.tabs.remove(i);
        let repo = match &tab.repo {
            TabRepo::Repo(root) => self.repos.repo(root).cloned().zip(self.repos.hold(root)),
            _ => None,
        };
        if let TabRepo::Repo(root) = &tab.repo {
            self.repos.release(root);
        }
        self.tab_gone(i, was_active, window, cx);
        Some(Moved { tab, repo, file })
    }

    /// Sessions from another window: listed last in their groups. `show`: the one shown then.
    pub fn take(&mut self, moved: Vec<Moved>, show: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let ws = cx.entity().downgrade();
        let mut shown = None;
        for m in moved {
            let Moved { mut tab, repo, file } = m;
            for v in tab.view.iter().chain(&tab.terms) {
                v.update(cx, |v, cx| {
                    v.set_workspace(ws.clone());
                    v.set_metrics(self.metrics.clone(), cx);
                    v.resize_to(self.applied);
                });
            }
            for f in &tab.files {
                f.update(cx, |f, _| f.set_workspace(ws.clone()));
            }
            match repo {
                Some((repo, _watched)) => self.repos.acquire(repo),
                // Its repo was still being looked for (or can't be watched): again, for this window.
                None if matches!(tab.repo, TabRepo::Pending | TabRepo::Repo(_)) => tab.repo = TabRepo::Unknown,
                None => {}
            }
            // Always: a `cd` a moment ago may still be looked up for the old window.
            let look = tab.view.is_some();
            if Some(tab.id) == show {
                shown = Some((tab.id, file));
            }
            self.tabs.push(tab);
            if look {
                self.resolve_repo(self.tabs.len() - 1, cx);
            }
        }
        let Some((id, file)) = shown else { return };
        self.hint_groups(cx);
        if let Some(i) = self.tab_idx(id) {
            self.activate(i, window, cx);
        }
        // Unless unsaved edits here keep their session in front.
        if let Some(f) = file.filter(|_| self.tabs.get(self.active).is_some_and(|t| t.id == id)) {
            self.show_overlay(Overlay::File(f), window, cx);
        }
        self.mark_dirty(cx);
        cx.notify();
    }

    /// The commit messages being written in the `moved` sessions' repos, unless a session here is still in one: they go
    /// with the sessions. `all`: every one, the window closes.
    pub fn give_commit_boxes(&mut self, moved: &[Moved], all: bool) -> CommitBoxes {
        let here: HashSet<PathBuf> = self
            .tabs
            .iter()
            .filter_map(|t| if let TabRepo::Repo(root) = &t.repo { Some(root.clone()) } else { None })
            .collect();
        let gone = |root: &PathBuf| !here.contains(root) && moved.iter().any(|m| m.root() == Some(root));
        self.commit_boxes.extract_if(|root, _| all || gone(root)).collect()
    }

    pub fn commit_box_of(&self, root: &Path) -> Option<Entity<crate::commit_box::CommitBox>> {
        self.commit_boxes.get(root).cloned()
    }

    pub fn take_commit_boxes(&mut self, boxes: CommitBoxes, cx: &mut Context<Self>) {
        let ws = cx.entity().downgrade();
        for (root, b) in boxes {
            // Both windows have a message for the repo: nobody's is thrown away.
            let mine = self.commit_boxes.get(&root).and_then(|b| b.read(cx).message());
            b.update(cx, |b, cx| {
                b.set_workspace(ws.clone());
                if let Some(mine) = mine {
                    let text = b.message().map_or(mine.clone(), |m| format!("{mine}\n\n{m}"));
                    b.set_message(&text, cx);
                }
            });
            self.commit_boxes.insert(root, b);
        }
    }

    /// The session menu's "Move to new window" / "Move to other window".
    pub(super) fn move_to_window(&mut self, i: usize, to: To, cx: &mut Context<Self>) {
        let (from, id) = (self.window_id(), self.tabs[i].id);
        cx.defer(move |cx| windows::move_sessions(from, vec![id], to, false, cx));
    }

    /// The window's x: closes it, or asks first (unsaved edits; what to do with its sessions while another window is
    /// open). Returns whether it closes now.
    pub fn close_window(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !windows::others(self.window_id(), cx) {
            return !self.unsaved(Leave::Quit, window, cx); // the last one: quits
        }
        match self.settings.closing_window {
            _ if self.tabs.is_empty() => self.finish_close(false, window, cx),
            ClosingWindow::Ask => {
                self.menu = None;
                self.modal = Some(Modal::CloseWindow { remember: false });
                window.focus(&self.focus, cx);
                window.activate_window();
                cx.notify();
            }
            ClosingWindow::Move => self.finish_close(true, window, cx),
            ClosingWindow::Close => self.finish_close(false, window, cx),
        }
        false
    }

    /// The dialog's buttons.
    pub(super) fn close_window_as(&mut self, keep: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Modal::CloseWindow { remember }) = self.modal.take() else { return };
        if remember {
            let how = if keep { ClosingWindow::Move } else { ClosingWindow::Close };
            self.change_settings(|s| s.closing_window = how, cx);
        }
        self.finish_close(keep, window, cx);
    }

    /// Closes the window, its sessions moved to another one (`keep`) or ended.
    pub(super) fn finish_close(&mut self, keep: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.unsaved(Leave::Window { keep }, window, cx) {
            return;
        }
        self.flush_settings();
        self.stop_browser_download(); // no other window would know of it
        let from = self.window_id();
        if keep {
            let ids = self.tabs.iter().map(|t| t.id).collect();
            return cx.defer(move |cx| windows::move_sessions(from, ids, To::Other, true, cx));
        }
        self.drop_overlay();
        self.panes = None;
        for tab in std::mem::take(&mut self.tabs) {
            self.forget_tab(&tab, cx);
        }
        self.active = 0;
        window.defer(cx, |window, _| window.remove_window());
    }
}
