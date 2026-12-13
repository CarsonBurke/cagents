use super::*;
use cagents::repository::ChangeArea;
const HISTORY_LIMIT: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Back,
    Forward,
}

#[derive(Clone)]
pub(super) struct Location {
    card: CardId,
    path: Option<PathBuf>,
    editor: Option<EditorNavigation>,
    change: Option<ChangeArea>,
}

impl Tab {
    pub(super) fn show_folder(&mut self) {
        self.title = self
            .runtime
            .descriptor
            .worktree
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        self.owned_file = None;
        self.pending_file = None;
        self.pending_fragment = None;
        self.sync_file_selection();
    }

    pub(super) fn sync_file_selection(&mut self) {
        if let Some(key) = self.navigation.active_worktree().cloned() {
            let basis = self
                .runtime
                .shows_diff()
                .then(|| self.runtime.selected_diff_basis());
            self.navigation
                .select_file(&key, self.runtime.selected_path().map(|path| (path, basis)));
        }
    }

    fn has_change(&self, path: &Path, area: ChangeArea) -> bool {
        self.sidebar
            .source_control
            .as_ref()
            .and_then(|source| source.group(area))
            .is_some_and(|group| {
                group
                    .rows()
                    .iter()
                    .any(|row| row.entry.path.as_path() == path)
            })
    }

    fn working_change(&self) -> Option<ChangeArea> {
        if !self.runtime.shows_diff() {
            return None;
        }
        let path = self.runtime.selected_path()?;
        match self.runtime.selected_diff_basis() {
            DiffBasis::HeadToIndex => Some(ChangeArea::Staged),
            DiffBasis::IndexToWorktree => [
                ChangeArea::Unstaged,
                ChangeArea::Untracked,
                ChangeArea::Conflict,
            ]
            .into_iter()
            .find(|&area| self.has_change(path, area)),
            _ => None,
        }
    }

    pub(super) fn location(&self) -> Location {
        let navigation = self.runtime.navigation();
        Location {
            card: self.id,
            change: self.working_change(),
            editor: navigation.as_ref().and_then(|nav| nav.editor),
            path: navigation.and_then(|nav| nav.selected_file).or_else(|| {
                self.pending_file
                    .as_ref()
                    .filter(|file| matches!(file.origin, OpenOrigin::Initial(_)))
                    .map(|file| file.path.clone())
            }),
        }
    }
}

/// Chronological visits are independent of the MRU order frozen by Ctrl+Tab.
#[derive(Default)]
pub(super) struct History {
    back: Vec<Location>,
    forward: Vec<Location>,
}

impl History {
    fn stack(&self, direction: Direction) -> &Vec<Location> {
        match direction {
            Direction::Back => &self.back,
            Direction::Forward => &self.forward,
        }
    }

    /// The files Back would return to, most recent first.
    pub(super) fn visited(&self) -> impl Iterator<Item = (CardId, &Path)> {
        self.back
            .iter()
            .rev()
            .filter_map(|place| Some((place.card, place.path.as_deref()?)))
    }

    pub(super) fn forget(&mut self, card: CardId) {
        for stack in [&mut self.back, &mut self.forward] {
            stack.retain(|place| place.card != card);
            stack.dedup_by(|a, b| a.card == b.card && a.path == b.path);
        }
    }

    pub(super) fn depart(
        &mut self,
        from: Location,
        travel: Option<Direction>,
    ) -> Option<EditorNavigation> {
        let (destination, stack) = match travel {
            Some(Direction::Back) => (self.back.pop(), &mut self.forward),
            Some(Direction::Forward) => (self.forward.pop(), &mut self.back),
            None => {
                self.forward.clear();
                (None, &mut self.back)
            }
        };
        if stack.len() == HISTORY_LIMIT {
            stack.remove(0);
        }
        stack.push(from);
        destination.and_then(|place| place.editor)
    }

    pub(super) fn discard(&mut self, direction: Direction) {
        match direction {
            Direction::Back => self.back.pop(),
            Direction::Forward => self.forward.pop(),
        };
    }

    pub(super) fn prune_current(&mut self, tab: &Tab) {
        let current = tab.location();
        for stack in [&mut self.back, &mut self.forward] {
            while stack
                .last()
                .is_some_and(|place| place.card == current.card && place.path == current.path)
            {
                stack.pop();
            }
        }
    }
}

impl Editor {
    pub(super) fn activate(&mut self, id: CardId) {
        if self.active != Some(id)
            && !self.restoring_session
            && let Some(tab) = self.current()
        {
            self.history.depart(tab.location(), None);
        }
        self.active = Some(id);
    }

    pub(super) fn navigation_button(&self, direction: Direction) -> Element<'_, Message> {
        let (icon, title, shortcut) = match direction {
            Direction::Back => (Icon::ChevronLeft, "Go back", EditorShortcut::Back),
            Direction::Forward => (Icon::ChevronRight, "Go forward", EditorShortcut::Forward),
        };
        icon_button(icon, title)
            .chord(self.shortcuts.chord(shortcut))
            .on_press_maybe(
                (!self.modal_open() && !self.history.stack(direction).is_empty())
                    .then_some(Message::Navigate(direction)),
            )
            .into()
    }

    pub(super) fn navigate(&mut self, direction: Direction) -> Task<Message> {
        let Some(target) = self.history.stack(direction).last().cloned() else {
            return Task::none();
        };
        let Some(tab) = self.tab(target.card) else {
            return Task::none();
        };
        let id = tab.id;
        let current = tab.location();
        if current.path != target.path {
            if tab.pending_file.is_some() {
                return Task::none();
            }
            if tab.runtime.blocks_navigation() && !tab.runtime.save_releases_navigation() {
                self.notice = Some(format!(
                    "Save or discard changes in {} before navigating.",
                    tab.title
                ));
                return Task::none();
            }
            if let Some(path) = target.path {
                // A deleted change has no file to canonicalize. Reuse the live
                // change row, including its comparison and rename metadata.
                if let Some(area) = target.change
                    && tab.has_change(&path, area)
                    && let Ok(path) = RepoPath::parse(&path)
                {
                    return self.open_working_change(
                        id,
                        &path,
                        area,
                        OpenOrigin::History(direction, self.selection_epoch),
                    );
                }
                let task = self.request_file(id, path);
                let epoch = self.selection_epoch;
                if let Some(pending) = self.tab_mut(id).and_then(|tab| tab.pending_file.as_mut()) {
                    pending.origin = OpenOrigin::History(direction, epoch);
                }
                return task;
            }
        }
        let Some(from) = self.current().map(Tab::location) else {
            return Task::none();
        };
        self.history.depart(from, Some(direction));
        // The visit already moved between stacks. Skip recording it again.
        self.active = Some(id);
        let select = self.select_tab(id);
        if current.path != target.path {
            let tab = self.tab_mut(id).unwrap();
            let task = tab
                .runtime
                .update(RepositoryAction::BackToFiles { card: id });
            tab.show_folder();
            return Task::batch([select, repository_task(task), self.drain(id)]);
        }
        Task::batch([select, self.focus_active_editor()])
    }
}
