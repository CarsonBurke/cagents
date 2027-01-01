//! The changed files picked in the Changes list, for one command on them all.
//!
//! Opening a file is another thing: it shows one diff and picks nothing. The
//! files picked are of one side, what is staged or what isn't, as a key or a
//! button does one thing to them all. Conflicts are settled one at a time, so
//! they are never picked.
//!
//! Only what the list shows is ever acted on: a picked file in a folded folder
//! or on another page is left alone, and one that has left the list, or that
//! became another kind of change, such as a deletion, is no longer picked.

use super::worktree_panel::{focus_change_row, takes_group_command, visible_change_rows};
use super::*;

/// What a click or a key on a changed file's row does to the files picked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeGesture {
    /// A plain click: picks nothing, and a later range starts here.
    Anchor,
    /// Adds the file, or takes it out.
    Toggle,
    /// The same with the pointer. The first file picked takes along the one
    /// that was drawn as open, which looks picked already, as in any list of
    /// files.
    Join,
    /// From where the last gesture began to this file, in place of what was
    /// picked or, to `extend`, beside it.
    Range { extend: bool },
    /// The same, to the file before or after this one.
    Step { down: bool },
    /// Every file listed in this one's group.
    Group,
}

/// The files picked in one worktree's Changes list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeSelection {
    key: ActiveWorktreeKey,
    /// Each with the change it showed when it was picked.
    files: BTreeMap<ChangeArea, BTreeMap<RepoPath, ChangeKind>>,
    anchor: Option<(ChangeArea, RepoPath)>,
}

impl ChangeSelection {
    pub(super) fn is_in(&self, key: &ActiveWorktreeKey) -> bool {
        self.key == *key
    }

    fn holds(&self, area: ChangeArea, row: &ChangeRow) -> bool {
        self.files
            .get(&area)
            .and_then(|files| files.get(&row.entry.path))
            .is_some_and(|kind| *kind == row.entry.kind)
    }

    fn insert(&mut self, area: ChangeArea, row: &ChangeRow) {
        self.files
            .entry(area)
            .or_default()
            .insert(row.entry.path.clone(), row.entry.kind);
    }

    fn remove(&mut self, area: ChangeArea, path: &RepoPath) {
        if let Some(files) = self.files.get_mut(&area) {
            files.remove(path);
            if files.is_empty() {
                self.files.remove(&area);
            }
        }
    }
}

/// How many of the picked files each command would take, for the texts that
/// say so.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct PickedChanges {
    /// Staging them, or unstaging those that are staged.
    pub(super) index: usize,
    pub(super) discard: usize,
}

/// The areas whose files can be picked together with one in `area`.
fn side(area: ChangeArea) -> &'static [ChangeArea] {
    match area {
        ChangeArea::Staged => &[ChangeArea::Staged],
        ChangeArea::Unstaged | ChangeArea::Untracked => {
            &[ChangeArea::Unstaged, ChangeArea::Untracked]
        }
        ChangeArea::Conflict => &[],
    }
}

impl SidebarState {
    /// The rows the list shows in `area`, in its order: none of a folded
    /// section or folder.
    fn listed_changes<'a>(
        &self,
        source: &'a SourceControlModel,
        area: ChangeArea,
    ) -> Vec<(ChangeArea, &'a ChangeRow)> {
        if !self.section_expanded(PanelSection::for_area(area)) {
            return Vec::new();
        }
        let Some(group) = source.group(area) else {
            return Vec::new();
        };
        let scope = ChangeTreeScope::Area(area);
        visible_change_rows(
            &group.tree,
            self.worktree_view.collapsed_change_directories.get(&scope),
            self.change_list_mode() == FileListMode::Flat,
        )
        .0
        .into_iter()
        .filter(|file| !file.directory)
        .filter_map(|file| Some((area, group.visible_path(&file.path)?)))
        .collect()
    }

    /// Whether `path` in `area` is hidden inside a folded change folder.
    fn path_is_folded(&self, area: ChangeArea, path: &RepoPath) -> bool {
        if self.change_list_mode() == FileListMode::Flat {
            return false;
        }
        let Some(collapsed) = self
            .worktree_view
            .collapsed_change_directories
            .get(&ChangeTreeScope::Area(area))
            .filter(|paths| !paths.is_empty())
        else {
            return false;
        };
        path.as_path()
            .ancestors()
            .skip(1)
            .filter_map(|ancestor| RepoPath::parse(ancestor).ok())
            .any(|folder| collapsed.contains(&folder))
    }

    fn change_selection_in(&self, key: &ActiveWorktreeKey) -> Option<&ChangeSelection> {
        self.change_selection
            .as_ref()
            .filter(|selection| selection.key == *key && !selection.files.is_empty())
    }

    /// Whether any file of the worktree is picked, listed now or not.
    pub(super) fn has_picked_changes(&self, key: &ActiveWorktreeKey) -> bool {
        self.change_selection_in(key).is_some()
    }

    /// The file whose diff is on show, if that is of the same side as `area`.
    pub(super) fn open_change(&self, area: ChangeArea) -> Option<&RepoPath> {
        let selection = self.worktree_view.panel_selection.as_ref()?;
        let same_side = match selection.basis.as_ref()? {
            DiffBasis::HeadToIndex => area == ChangeArea::Staged,
            DiffBasis::IndexToWorktree => area != ChangeArea::Staged,
            _ => false,
        };
        same_side.then_some(&selection.path)
    }

    /// Whether `row`, which the list shows, is among those picked.
    pub(super) fn change_is_picked(
        &self,
        key: &ActiveWorktreeKey,
        area: ChangeArea,
        row: &ChangeRow,
    ) -> bool {
        self.change_selection_in(key)
            .is_some_and(|selection| selection.holds(area, row))
    }

    /// The picked files the list shows, in its order.
    pub(super) fn picked_changes<'a>(
        &self,
        source: &'a SourceControlModel,
    ) -> Vec<(ChangeArea, &'a ChangeRow)> {
        let Some(selection) = self.change_selection_in(&source.key) else {
            return Vec::new();
        };
        selection
            .files
            .keys()
            .flat_map(|area| self.listed_changes(source, *area))
            .filter(|(area, row)| selection.holds(*area, row))
            .collect()
    }

    pub(super) fn count_picked_changes(&self, source: &SourceControlModel) -> PickedChanges {
        let Some(selection) = self.change_selection_in(&source.key) else {
            return PickedChanges::default();
        };
        let mut counts = PickedChanges::default();
        for (&area, files) in &selection.files {
            if !self.section_expanded(PanelSection::for_area(area)) {
                continue;
            }
            let Some(group) = source.group(area) else {
                continue;
            };
            for (path, kind) in files {
                if self.path_is_folded(area, path) {
                    continue;
                }
                let Some(row) = group.visible_path(path) else {
                    continue;
                };
                if row.entry.kind != *kind {
                    continue;
                }
                if (ChangeGroupCommand::Stage.applies_to(area)
                    && takes_group_command(source, area, ChangeGroupCommand::Stage, row))
                    || (ChangeGroupCommand::Unstage.applies_to(area)
                        && takes_group_command(source, area, ChangeGroupCommand::Unstage, row))
                {
                    counts.index += 1;
                }
                if ChangeGroupCommand::Discard.applies_to(area)
                    && takes_group_command(source, area, ChangeGroupCommand::Discard, row)
                {
                    counts.discard += 1;
                }
            }
        }
        counts
    }

    /// What is picked once `gesture` is made on the file at `path`. `None`
    /// changes nothing: the row has gone, or is a conflict, which only a plain
    /// click answers. `open` is the file [`ChangeGesture::Join`] takes along.
    pub fn select_changes(
        &self,
        source: &SourceControlModel,
        area: ChangeArea,
        path: &RepoPath,
        gesture: ChangeGesture,
        open: Option<&RepoPath>,
    ) -> Option<ChangeSelection> {
        let mut next = ChangeSelection {
            key: source.key.clone(),
            files: BTreeMap::new(),
            anchor: Some((area, path.clone())),
        };
        if gesture == ChangeGesture::Anchor {
            return Some(next);
        }
        let listed: Vec<_> = side(area)
            .iter()
            .flat_map(|area| self.listed_changes(source, *area))
            .collect();
        let position = |wanted: ChangeArea, path: &RepoPath| {
            listed
                .iter()
                .position(|(area, row)| *area == wanted && row.entry.path == *path)
        };
        let at = position(area, path)?;
        let held = self
            .change_selection
            .as_ref()
            .filter(|held| held.key == source.key);
        let picked = |index: usize| {
            let (area, row) = listed[index];
            held.is_some_and(|held| held.holds(area, row))
        };
        // The other side's files, and those the list no longer shows, are let
        // go of rather than kept unseen.
        let keep = |next: &mut ChangeSelection| {
            for (index, (area, row)) in listed.iter().enumerate() {
                if picked(index) {
                    next.insert(*area, row);
                }
            }
        };
        let (anchor, end) = match gesture {
            ChangeGesture::Anchor => return Some(next),
            ChangeGesture::Toggle | ChangeGesture::Join => {
                keep(&mut next);
                if gesture == ChangeGesture::Join
                    && next.files.is_empty()
                    && let Some((area, row)) =
                        listed.iter().find(|(_, row)| open == Some(&row.entry.path))
                {
                    next.insert(*area, row);
                }
                let (area, row) = listed[at];
                if picked(at) {
                    next.remove(area, &row.entry.path);
                } else {
                    next.insert(area, row);
                }
                return Some(next);
            }
            ChangeGesture::Group => {
                for (row_area, row) in &listed {
                    if *row_area == area {
                        next.insert(*row_area, row);
                    }
                }
                return Some(next);
            }
            ChangeGesture::Range { extend } => {
                if extend {
                    keep(&mut next);
                }
                (held.and_then(|held| held.anchor.as_ref()), at)
            }
            ChangeGesture::Step { down } => {
                let end = if down {
                    (at + 1).min(listed.len() - 1)
                } else {
                    at.saturating_sub(1)
                };
                // From a file that isn't picked, a new range starts there.
                let anchor = held.and_then(|held| held.anchor.as_ref());
                (anchor.filter(|_| picked(at)), end)
            }
        };
        let start = anchor
            .and_then(|(area, path)| position(*area, path))
            .unwrap_or(at);
        for (area, row) in &listed[start.min(end)..=start.max(end)] {
            next.insert(*area, row);
        }
        let (area, row) = listed[start];
        next.anchor = Some((area, row.entry.path.clone()));
        Some(next)
    }

    /// Picks what [`Self::select_changes`] answered.
    pub fn pick_changes(&mut self, selection: ChangeSelection) {
        self.change_selection = Some(selection);
    }

    /// Lets go of the picked files a new read no longer lists as they were.
    pub fn retain_picked_changes(&mut self, source: &SourceControlModel) {
        if !matches!(source.data_state, SidebarDataState::Ready) {
            return;
        }
        if let Some(selection) = &mut self.change_selection
            && selection.key == source.key
        {
            selection.files.retain(|area, files| {
                let group = source.group(*area);
                files.retain(|path, kind| {
                    group
                        .and_then(|group| group.visible_path(path))
                        .is_some_and(|row| row.entry.kind == *kind)
                });
                !files.is_empty()
            });
        }
    }
}

/// Gives the keyboard to the row a click picked, so that the next key is for
/// the files picked and not for a row or a text box that had it before. Where
/// several panels list the worktree, `within` is the clicked one's scrollable.
pub fn focus_picked_row<T: Send + 'static>(
    within: Option<Id>,
    key: &ActiveWorktreeKey,
    area: ChangeArea,
    path: &RepoPath,
    gesture: ChangeGesture,
) -> cosmic::iced::Task<T> {
    match gesture {
        ChangeGesture::Toggle | ChangeGesture::Join | ChangeGesture::Range { .. } => {
            focus_change_row(within, key, area, path)
        }
        ChangeGesture::Anchor | ChangeGesture::Step { .. } | ChangeGesture::Group => {
            cosmic::iced::Task::none()
        }
    }
}

impl ChangeGroupCommand {
    /// Whether the panel offers it on files in `area`.
    pub(super) fn applies_to(self, area: ChangeArea) -> bool {
        match self {
            Self::Stage => area != ChangeArea::Staged,
            Self::Unstage => area == ChangeArea::Staged,
            Self::Discard => matches!(area, ChangeArea::Unstaged | ChangeArea::Untracked),
        }
    }
}
