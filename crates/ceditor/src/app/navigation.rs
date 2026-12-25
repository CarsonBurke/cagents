use super::*;
use cagents::repository::ChangeArea;
use cagents_ui_kit::repository_widget::RevealRefusal;
const HISTORY_LIMIT: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Back,
    Forward,
}

#[derive(Clone, Debug)]
pub struct Location {
    card: CardId,
    path: Option<PathBuf>,
    editor: Option<EditorNavigation>,
    change: Option<ChangeArea>,
    /// How far down its Markdown preview, where that is what showed.
    preview: Option<f32>,
}

impl Location {
    fn same_file(&self, other: &Self) -> bool {
        self.card == other.card && self.path == other.path
    }

    /// Whether nothing lies between the two to go back over: the same line
    /// of the same file, the same part of its preview, or its changes.
    fn same_place(&self, other: &Self) -> bool {
        self.same_file(other)
            && self.change.is_some() == other.change.is_some()
            && match (self.preview, other.preview) {
                (Some(a), Some(b)) => (a - b).abs() < 1.0,
                (None, None) => {
                    let line = |place: &Self| place.editor.map(|editor| editor.caret.line);
                    self.change.is_some() || line(self) == line(other)
                }
                _ => false,
            }
    }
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
        self.opened_symlinks.clear();
        self.deleted = false;
        self.pending_file = None;
        self.leaving_for_folder = None;
        self.clear_pending_view();
        self.sync_file_selection();
    }

    /// What to compare for the change listed at `path` in `area`.
    pub(super) fn working_diff_target(
        &self,
        path: &RepoPath,
        area: ChangeArea,
    ) -> Option<(RepositoryFile, DiffBasis)> {
        self.sidebar
            .source_control
            .as_ref()?
            .working_diff_target(path, area)
    }

    /// Shows a change's diff in place of what the tab shows, which must have
    /// nothing left to save.
    pub(super) fn show_working_change(
        &mut self,
        file: RepositoryFile,
        basis: DiffBasis,
    ) -> Task<Message> {
        self.title = file
            .path
            .file_name()
            .unwrap_or(file.path.as_os_str())
            .to_string_lossy()
            .into_owned();
        // The row may not exist on disk. Record it anyway, so the session and
        // the language-server document follow this change rather than the
        // file that was open before the click.
        self.owned_file = Some(self.runtime.descriptor.worktree.join(&file.path));
        self.opened_symlinks.clear();
        self.deleted = false;
        self.pending_file = None;
        self.clear_pending_view();
        let task = repository_task(self.runtime.update(RepositoryAction::OpenWorkingDiff {
            card: self.id,
            file,
            basis,
        }));
        self.sync_file_selection();
        task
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
            .is_some_and(|source| source.has_change_path(path, area))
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
            preview: self
                .runtime
                .preview_surface_visible()
                .then(|| self.runtime.preview_scroll().unwrap_or(0.0)),
            editor: navigation.as_ref().and_then(|nav| nav.editor),
            path: navigation.and_then(|nav| nav.selected_file).or_else(|| {
                self.pending_file
                    .as_ref()
                    .filter(|file| matches!(file.origin, OpenOrigin::Initial(_)))
                    .map(|file| file.path.clone())
            }),
        }
    }

    /// Shows `place`, which is in the file already open here, leaving what
    /// was typed since as it is.
    fn return_to(&mut self, place: &Location) -> Result<Task<Message>, RevealRefusal> {
        let id = self.id;
        if let Some(scroll) = place.preview {
            return Ok(repository_task(self.runtime.return_to_preview(id, scroll)?));
        }
        let editor = place.editor.ok_or(RevealRefusal::NotInBuffer)?;
        let task = repository_task(self.runtime.return_to_editor(id, editor)?);
        if place.change.is_none() {
            return Ok(task);
        }
        // The changes are shown around the line the buffer is on.
        let changes = self.runtime.update(RepositoryAction::ApplySourceSurface {
            card: id,
            diff: true,
        });
        Ok(Task::batch([task, repository_task(changes)]))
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
            stack.dedup_by(|a, b| a.same_place(b));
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
        if !stack.last().is_some_and(|last| last.same_place(&from)) {
            if stack.len() == HISTORY_LIMIT {
                // Many jumps within one file leave the others reachable, here
                // and among Quick open's recent files.
                let repeated = (0..stack.len()).find(|&index| {
                    stack[index + 1..]
                        .iter()
                        .any(|later| later.same_file(&stack[index]))
                });
                stack.remove(repeated.unwrap_or(0));
            }
            stack.push(from);
        }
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
            while stack.last().is_some_and(|place| place.same_place(&current)) {
                stack.pop();
            }
        }
    }
}

impl Editor {
    pub(super) fn activate(&mut self, id: CardId) {
        if self.active != Some(id) {
            self.clear_pending_sidebar_focus();
            if !self.restoring_session
                && let Some(tab) = self.current()
            {
                self.history.depart(tab.location(), None);
            }
        }
        self.active = Some(id);
    }

    /// Where the reader is, for [`Self::left`] once a jump has moved them.
    pub(super) fn here(&self) -> Option<Location> {
        self.current().map(Tab::location)
    }

    /// Records that a jump within the tab on screen left `from`, unless it
    /// went nowhere. One that changed tabs was recorded by the change.
    pub(super) fn left(&mut self, from: Option<Location>) {
        if let Some(from) = from
            && self
                .here()
                .is_some_and(|now| now.card == from.card && !now.same_place(&from))
        {
            self.history.depart(from, None);
        }
    }

    /// Whether there is a place to go that way other than the one on screen,
    /// which [`Self::navigate`] passes over.
    fn can_navigate(&self, direction: Direction) -> bool {
        let here = self.here();
        self.history
            .stack(direction)
            .iter()
            .any(|place| !here.as_ref().is_some_and(|here| here.same_place(place)))
    }

    pub(super) fn navigation_button(&self, direction: Direction) -> Element<'_, Message> {
        let (icon, title, shortcut) = match direction {
            Direction::Back => (Icon::ChevronLeft, "Go back", EditorShortcut::Back),
            Direction::Forward => (Icon::ChevronRight, "Go forward", EditorShortcut::Forward),
        };
        icon_button(icon, title)
            .chord(self.shortcuts.chord(shortcut))
            .on_press_maybe(
                (!self.modal_open() && self.can_navigate(direction))
                    .then_some(Message::Navigate(direction)),
            )
            .into()
    }

    pub(super) fn navigate(&mut self, direction: Direction) -> Task<Message> {
        let here = self.here();
        // The place on screen gives way to the one beyond it.
        while let (Some(here), Some(place)) = (&here, self.history.stack(direction).last())
            && here.same_place(place)
        {
            self.history.discard(direction);
        }
        let Some(target) = self.history.stack(direction).last().cloned() else {
            return Task::none();
        };
        let Some(tab) = self.tab(target.card) else {
            return Task::none();
        };
        let id = tab.id;
        let current = tab.location();
        if current.path != target.path {
            if tab.pending_file.is_some() || self.leaves_for_folder(tab) {
                return Task::none();
            }
            if tab.runtime.blocks_navigation() && !tab.runtime.save_releases_navigation() {
                self.push_notice(format!(
                    "Save or discard changes in {} before navigating.",
                    tab.title
                ));
                return Task::none();
            }
            let Some(path) = target.path else {
                return self.travel_to_folder(id, direction);
            };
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
        let Some(from) = here else {
            return Task::none();
        };
        let shown = self.active == Some(id);
        let mut moved = Task::none();
        if !current.same_place(&target) {
            // Another file, or this one's text, is on the way. The place
            // waits for it, as one passed over by a held key would be lost.
            if shown && (tab.pending_file.is_some() || tab.runtime.document_opening()) {
                return Task::none();
            }
            match self.tab_mut(id).unwrap().return_to(&target) {
                Ok(task) => moved = task,
                // A tab still comes forward, as it was left.
                Err(_) if !shown => {}
                // A save or a comparison with the disk holds the view.
                Err(RevealRefusal::Busy) => return Task::none(),
                Err(RevealRefusal::NotInBuffer) => {
                    self.history.discard(direction);
                    return self.navigate(direction);
                }
            }
            self.reconcile_completion_intent(id);
        }
        self.history.depart(from, Some(direction));
        // The visit already moved between stacks. Skip recording it again.
        self.active = Some(id);
        let select = self.select_tab(id);
        Task::batch([select, moved, self.focus_active_editor()])
    }

    /// Whether a step to `tab`'s folder still waits for its file's save.
    pub(super) fn leaves_for_folder(&self, tab: &Tab) -> bool {
        tab.leaving_for_folder
            .is_some_and(|(_, epoch)| epoch == self.selection_epoch)
    }

    /// Takes the step `direction` leads to, `id`'s folder. The file there
    /// must be left with nothing to save, so a save still owed starts now
    /// and [`Editor::resume_pending_files`] takes the step once it lands.
    pub(super) fn travel_to_folder(&mut self, id: CardId, direction: Direction) -> Task<Message> {
        if self
            .tab(id)
            .is_some_and(|tab| tab.runtime.blocks_navigation())
        {
            // Supersedes an open already in flight, as choosing a file does.
            self.selection_epoch = self.selection_epoch.wrapping_add(1);
            let epoch = self.selection_epoch;
            if let Some(tab) = self.tab_mut(id) {
                tab.leaving_for_folder = Some((direction, epoch));
            }
            return self.save_now(id);
        }
        // Closing a tab in the meantime can take the place with it.
        if !self
            .history
            .stack(direction)
            .last()
            .is_some_and(|place| place.card == id && place.path.is_none())
        {
            return Task::none();
        }
        let Some(from) = self.current().map(Tab::location) else {
            return Task::none();
        };
        self.history.depart(from, Some(direction));
        // The visit already moved between stacks. Skip recording it again.
        self.active = Some(id);
        let select = self.select_tab(id);
        let tab = self.tab_mut(id).unwrap();
        let task = tab
            .runtime
            .update(RepositoryAction::BackToFiles { card: id });
        tab.show_folder();
        Task::batch([select, repository_task(task), self.drain(id)])
    }
}
