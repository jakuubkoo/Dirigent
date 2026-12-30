//! The Sessions list's groups: one per project, made from its sessions, and the user's own ones (`OwnGroup`): a second
//! group for a project, or one for sessions of any project. `Tab::group` says which own group a session was put in.

use super::*;
use crate::projects::OwnGroup;

/// Which group of the Sessions list.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum GroupKey {
    /// A project's own group: its root.
    Project(PathBuf),
    /// `OwnGroup::id`.
    Own(u64),
    /// Sessions outside any project.
    Other,
}

impl GroupKey {
    pub fn own(&self) -> Option<u64> {
        match self {
            GroupKey::Own(id) => Some(*id),
            _ => None,
        }
    }

    /// For element ids.
    pub fn uid(&self) -> String {
        match self {
            GroupKey::Project(root) => root.display().to_string(),
            GroupKey::Own(id) => format!("own-{id}"),
            GroupKey::Other => String::new(),
        }
    }
}

/// The group a group is listed with: its project's for a second group of a project, else itself.
fn family(key: &GroupKey, own: &[OwnGroup]) -> GroupKey {
    let project = key.own().and_then(|id| own.iter().find(|g| g.id == id)).and_then(|g| g.project.clone());
    project.map_or_else(|| key.clone(), GroupKey::Project)
}

/// The group of a session in `project` that was put in `own`. One that went to another project leaves a group that is
/// for one project only, and is back in it when it returns. `unsure`: its project isn't known yet, it stays put.
fn settle(own: Option<&OwnGroup>, project: Option<PathBuf>, unsure: bool) -> GroupKey {
    match own {
        Some(g) if g.project.is_none() || unsure || g.project == project => GroupKey::Own(g.id),
        _ => project.map_or(GroupKey::Other, GroupKey::Project),
    }
}

/// A new group's id: never one used before, as a worktree still being made may name a removed group.
fn new_id(own: &[OwnGroup], now: u64) -> u64 {
    own.iter().map(|g| g.id + 1).max().unwrap_or(0).max(now)
}

/// The list's groups with their tab indices (`keys`: each tab's group). A project's groups stand together, its own
/// one first; projects and free groups come in the order of their first session, then the empty ones (pinned
/// projects, own groups), "Other" last. Sessions keep their order within a group.
fn arrange(keys: &[GroupKey], pinned: &[PathBuf], own: &[OwnGroup]) -> Vec<(GroupKey, Vec<usize>)> {
    let mut families: Vec<GroupKey> = Vec::new();
    let empty = pinned.iter().cloned().map(GroupKey::Project).chain(own.iter().map(|g| GroupKey::Own(g.id)));
    for key in keys.iter().cloned().chain(empty) {
        let f = family(&key, own);
        if !families.contains(&f) {
            families.push(f);
        }
    }
    families.sort_by_key(|f| *f == GroupKey::Other); // stable: keeps first-appearance order otherwise
    let members = |k: &GroupKey| (0..keys.len()).filter(|&i| keys[i] == *k).collect::<Vec<_>>();
    let mut out = Vec::new();
    for f in families {
        let mine = members(&f);
        let project = if let GroupKey::Project(p) = &f { Some(p.clone()) } else { None };
        // A project's own group without sessions shows only when pinned.
        if !mine.is_empty() || project.as_ref().is_none_or(|p| pinned.contains(p)) {
            out.push((f, mine));
        }
        for g in own.iter().filter(|g| project.is_some() && g.project == project) {
            let key = GroupKey::Own(g.id);
            let mine = members(&key);
            out.push((key, mine));
        }
    }
    out
}

/// The new tab order after `from` leaves for another group: next to a tab there (true: behind it), or to the end.
/// `family` are the tabs of all groups `from`'s is listed with, ascending: their first slot stays theirs, so taking
/// their first session away doesn't move them down the list.
fn regroup(n: usize, family: &[usize], from: usize, beside: Option<(usize, bool)>) -> Vec<usize> {
    let mut order = match family.iter().position(|&i| i == from) {
        Some(at) => reorder(n, family, at, family.len() - 1),
        None => (0..n).collect(),
    };
    order.retain(|&i| i != from);
    let at = beside.and_then(|(b, behind)| Some(order.iter().position(|&i| i == b)? + behind as usize));
    order.insert(at.unwrap_or(order.len()), from);
    order
}

impl Workspace {
    pub(super) fn own_group(&self, id: u64) -> Option<&OwnGroup> {
        self.own_groups.iter().find(|g| g.id == id)
    }

    /// Tab `i`'s group: the own one it was put in, else its project's (see `settle`).
    pub(super) fn group_key(&self, i: usize) -> GroupKey {
        let t = &self.tabs[i];
        let unsure = matches!(t.repo, TabRepo::Unknown | TabRepo::Pending) && !t.hinted && t.main_root.is_none();
        settle(t.group.and_then(|id| self.own_group(id)), self.tab_project(i), unsure)
    }

    pub(super) fn groups(&self) -> Vec<(GroupKey, Vec<usize>)> {
        let keys: Vec<GroupKey> = (0..self.tabs.len()).map(|i| self.group_key(i)).collect();
        let sorted = self.projects.sorted().into_iter().map(|i| &self.projects.0[i]);
        let pinned: Vec<PathBuf> = sorted.filter(|p| p.pinned).map(|p| p.root.clone()).collect();
        arrange(&keys, &pinned, &self.own_groups)
    }

    pub(super) fn project_name(&self, root: &Path) -> String {
        self.projects.get(root).map(|p| p.display()).unwrap_or_else(|| {
            root.file_name().map_or(root.display().to_string(), |n| n.to_string_lossy().into_owned())
        })
    }

    /// A group's name and color ("Other" has none).
    pub(super) fn group_label(&self, key: &GroupKey) -> (String, Option<gpui::Rgba>) {
        match key {
            GroupKey::Project(root) => (self.project_name(root), Some(self.project_color(root))),
            GroupKey::Own(id) => self.own_group(*id).map_or_else(Default::default, |g| {
                (g.name.clone(), Some(crate::theme::project_color(g.color as usize)))
            }),
            GroupKey::Other => ("Other".into(), None),
        }
    }

    /// The directory a group's new sessions open in; None: "Other", or a group for any project.
    pub(super) fn group_root(&self, key: &GroupKey) -> Option<PathBuf> {
        match key {
            GroupKey::Project(root) => Some(root.clone()),
            GroupKey::Own(id) => self.own_group(*id)?.project.clone(),
            GroupKey::Other => None,
        }
    }

    /// The names of the projects `members` are from, for the rows of a group that holds more than one.
    pub(super) fn row_projects(&self, key: &GroupKey, members: &[usize]) -> Option<Vec<String>> {
        key.own()?;
        let roots: Vec<Option<PathBuf>> = members.iter().map(|&i| self.tab_project(i)).collect();
        roots.iter().any(|r| *r != roots[0]).then(|| {
            roots.iter().map(|r| r.as_ref().map_or_else(|| "Other".into(), |r| self.project_name(r))).collect()
        })
    }

    pub(super) fn is_collapsed(&self, key: &GroupKey) -> bool {
        match key {
            GroupKey::Own(id) => self.own_group(*id).is_some_and(|g| g.collapsed),
            GroupKey::Project(root) => self.collapsed.contains(root),
            GroupKey::Other => self.collapsed.contains(Path::new("")),
        }
    }

    /// Returns whether it changed.
    pub(super) fn set_collapsed(&mut self, key: &GroupKey, on: bool) -> bool {
        let root = match key {
            GroupKey::Own(id) => {
                let group = self.own_groups.iter_mut().find(|g| g.id == *id);
                return group.is_some_and(|g| std::mem::replace(&mut g.collapsed, on) != on);
            }
            GroupKey::Project(root) => root.clone(),
            GroupKey::Other => PathBuf::new(),
        };
        if on { self.collapsed.insert(root) } else { self.collapsed.remove(&root) }
    }

    pub(super) fn toggle_group(&mut self, key: &GroupKey, cx: &mut Context<Self>) {
        self.set_collapsed(key, !self.is_collapsed(key));
        self.mark_dirty(cx);
        cx.notify();
    }

    /// Whose sessions a group takes: any (None), or only that project's (`Some(None)`: those of no project).
    pub(super) fn group_takes(&self, key: &GroupKey) -> Option<Option<PathBuf>> {
        match key {
            GroupKey::Project(root) => Some(Some(root.clone())),
            GroupKey::Own(id) => self.own_group(*id)?.project.clone().map(Some),
            GroupKey::Other => Some(None),
        }
    }

    /// The groups tab `i` can be in: its project's own one first, then the user's.
    pub(super) fn move_targets(&self, i: usize) -> Vec<GroupKey> {
        let project = self.tab_project(i);
        let own = self.own_groups.iter().filter(|g| g.project.is_none() || g.project == project);
        let own = own.map(|g| GroupKey::Own(g.id));
        std::iter::once(project.clone().map_or(GroupKey::Other, GroupKey::Project)).chain(own).collect()
    }

    /// Moves tab `from` into another group: before tab `before` there, else to its end.
    pub(super) fn move_session(&mut self, from: usize, to: &GroupKey, before: Option<usize>, cx: &mut Context<Self>) {
        let old = self.group_key(from);
        if old == *to || self.group_takes(to).is_some_and(|p| p != self.tab_project(from)) {
            return;
        }
        let last = self.groups().into_iter().find(|(k, _)| k == to).and_then(|(_, m)| m.last().copied());
        let beside = before.map(|b| (b, false)).or(last.map(|l| (l, true)));
        let home = family(&old, &self.own_groups);
        let same = home == family(to, &self.own_groups);
        let kin: Vec<usize> =
            (0..self.tabs.len()).filter(|&i| family(&self.group_key(i), &self.own_groups) == home).collect();
        self.tabs[from].group = to.own();
        // Into an empty group of the same project: nothing to stand beside, and the project stays where it is.
        if beside.is_some() || !same {
            self.reorder_tabs(&regroup(self.tabs.len(), &kin, from, beside));
        }
        self.mark_dirty(cx);
        cx.notify();
    }

    /// The name dialog of a new group for `project` (None: for sessions of any).
    pub(super) fn ask_new_group(&mut self, project: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        self.modal = Some(Modal::GroupName { group: None, project, edit: LineEdit::new("") });
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// The name dialog's Enter: renames `group`, or adds a new one.
    pub(super) fn name_group(&mut self, group: Option<u64>, project: Option<PathBuf>, name: &str) {
        match group {
            Some(id) => {
                if let Some(g) = self.own_groups.iter_mut().find(|g| g.id == id) {
                    g.name = name.into();
                }
            }
            None => {
                let id = new_id(&self.own_groups, now_secs() as u64);
                let color = self.projects.next_color(&self.own_groups);
                self.own_groups.push(OwnGroup { id, name: name.into(), project, color, collapsed: false });
            }
        }
    }

    /// Its sessions stay open and go back to their projects' groups.
    pub(super) fn remove_group(&mut self, id: u64, cx: &mut Context<Self>) {
        self.own_groups.retain(|g| g.id != id);
        for t in self.tabs.iter_mut().filter(|t| t.group == Some(id)) {
            t.group = None;
        }
        self.mark_dirty(cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(root: &str) -> GroupKey {
        GroupKey::Project(root.into())
    }

    fn own(id: u64, project: Option<&str>) -> OwnGroup {
        OwnGroup { id, name: format!("g{id}"), project: project.map(Into::into), color: 0, collapsed: false }
    }

    #[test]
    fn grouping_and_order() {
        let keys = [GroupKey::Other, p("/b"), p("/a"), p("/b"), GroupKey::Other];
        let groups = arrange(&keys, &[], &[]);
        assert_eq!(groups, [(p("/b"), vec![1, 3]), (p("/a"), vec![2]), (GroupKey::Other, vec![0, 4])]);
        let order: Vec<usize> = groups.into_iter().flat_map(|(_, m)| m).collect();
        assert_eq!(order, [1, 3, 2, 0, 4], "Ctrl+Tab / Ctrl+N follow this order");
    }

    #[test]
    fn pinned_projects_without_tabs_are_empty_groups_before_other() {
        let groups = arrange(&[GroupKey::Other, p("/a")], &["/a".into(), "/p".into()], &[]);
        assert_eq!(groups, [(p("/a"), vec![1]), (p("/p"), vec![]), (GroupKey::Other, vec![0])], "a has tabs: once");
        assert_eq!(arrange(&[], &["/p".into()], &[]), [(p("/p"), vec![])]);
    }

    #[test]
    fn own_groups_stay_when_empty_and_a_projects_stand_together() {
        let groups = [own(1, Some("/a")), own(2, None), own(3, Some("/a")), own(4, Some("/z"))];
        let keys = [p("/a"), GroupKey::Other, p("/b"), GroupKey::Own(3)];
        let k = GroupKey::Own;
        let want = [
            (p("/a"), vec![0]),
            (k(1), vec![]),
            (k(3), vec![3]),
            (p("/b"), vec![2]),
            (k(2), vec![]),
            (k(4), vec![]), // /z itself has no sessions and isn't pinned: only its second group
            (GroupKey::Other, vec![1]),
        ];
        assert_eq!(arrange(&keys, &[], &groups), want);
    }

    #[test]
    fn a_session_is_in_its_own_group_while_that_takes_it() {
        let (a, b) = (Some(PathBuf::from("/a")), Some(PathBuf::from("/b")));
        let (second, free) = (own(1, Some("/a")), own(2, None));
        assert_eq!(settle(Some(&second), a.clone(), false), GroupKey::Own(1));
        assert_eq!(settle(Some(&second), b.clone(), false), p("/b"), "went to another project");
        assert_eq!(settle(Some(&second), None, false), GroupKey::Other, "outside any project");
        assert_eq!(settle(Some(&second), None, true), GroupKey::Own(1), "not known yet");
        assert_eq!(settle(Some(&free), b, false), GroupKey::Own(2));
        assert_eq!(settle(None, a, true), p("/a"), "its group was removed");
    }

    #[test]
    fn a_removed_groups_id_is_not_used_again() {
        assert_eq!(new_id(&[], 100), 100);
        assert_eq!(new_id(&[own(100, None)], 100), 101, "two within a second");
        assert_eq!(new_id(&[own(7, None)], 100), 100);
    }

    #[test]
    fn moving_a_session_keeps_the_order_of_the_groups() {
        // 0 and 3 are /a's, 1 and 2 /b's, 4 is in own group 1.
        let groups = [own(1, None)];
        let mut keys = [p("/a"), p("/b"), p("/b"), p("/a"), GroupKey::Own(1)];
        let before: Vec<_> = arrange(&keys, &[], &groups).into_iter().map(|g| g.0).collect();
        let moved = |keys: &[GroupKey], order: &[usize]| {
            let keys: Vec<_> = order.iter().map(|&i| keys[i].clone()).collect();
            arrange(&keys, &[], &groups).into_iter().map(|g| g.0).collect::<Vec<_>>()
        };
        // /a's first session goes behind 4.
        let order = regroup(5, &[0, 3], 0, Some((4, true)));
        assert_eq!(order, [3, 1, 2, 4, 0]);
        keys[0] = GroupKey::Own(1);
        assert_eq!(moved(&keys, &order), before);
        // Or before it; or there is nothing beside it.
        assert_eq!(regroup(5, &[0, 3], 0, Some((4, false))), [3, 1, 2, 0, 4]);
        assert_eq!(regroup(5, &[0, 3], 0, None), [3, 1, 2, 4, 0]);
        // Within /a's groups.
        assert_eq!(regroup(5, &[0, 3], 3, Some((0, false))), [3, 0, 1, 2, 4]);
    }
}
