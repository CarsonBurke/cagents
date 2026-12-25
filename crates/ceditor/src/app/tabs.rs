//! Moving between tabs and files from the keyboard, as other editors do:
//! reopening closed tabs, stepping through the strip, jumping to a place in
//! it, and leaving a file whose edits are still being saved.
use super::*;
use crate::preferences::TabView;
use cagents::repository::ChangeArea;

/// Closed tabs a window remembers for reopening.
const CLOSED_TAB_LIMIT: usize = 32;

/// Where an open lands in the tab strip, and what it shows once its files
/// have loaded.
#[derive(Debug, Clone)]
pub struct Placement {
    /// The tab this one opens beside, when it was opened from one.
    after: Option<CardId>,
    /// Where it goes otherwise, or when that tab has closed meanwhile.
    index: usize,
    /// A changed file to open as its working diff, rather than the file.
    change: Option<(PathBuf, ChangeArea)>,
    /// Where to put the caret once the file opens, as `path:line` names it.
    line: Option<LineTarget>,
    /// Sidebar entry to focus (and fallback opener) once this tab's Files panel
    /// lists it, used when New File opens beside a tab holding unsaved edits.
    focus_sidebar: Option<(RepoPath, file_operations::FileDialogOpener)>,
    /// How its file was left, when this reopens a closed tab.
    view: TabView,
}

/// A tab as it was when closed: its folder, the file it showed and how it
/// was left, and its place in the strip.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ClosedTab {
    root: PathBuf,
    file: Option<PathBuf>,
    language: Option<DocumentLanguage>,
    view: TabView,
    index: usize,
}

#[derive(Default)]
pub(super) struct ClosedTabs(Vec<ClosedTab>);

impl ClosedTabs {
    fn remember(&mut self, closed: ClosedTab) {
        if self.0.len() == CLOSED_TAB_LIMIT {
            self.0.remove(0);
        }
        self.0.push(closed);
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Editor {
    /// What reopening `id` needs, or nothing for an untitled note: closing
    /// one deletes its scratch file, so there is nothing left to reopen.
    fn closed_tab(&self, id: CardId) -> Option<ClosedTab> {
        let tab = self.tab(id)?;
        if self.tab_is_untitled(tab) {
            return None;
        }
        let root = tab.runtime.descriptor.worktree.clone();
        let file = tab
            .pending_file
            .as_ref()
            .map(|pending| {
                pending
                    .canonical
                    .clone()
                    .unwrap_or_else(|| root.join(&pending.path))
            })
            .or_else(|| tab.owned_file.clone());
        Some(ClosedTab {
            language: Self::tab_language(tab),
            view: Self::saved_view(tab).unwrap_or_default(),
            index: self.tabs.iter().position(|tab| tab.id == id)?,
            root,
            file,
        })
    }

    /// Closes `id`, remembering it for [`Message::ReopenClosedTab`].
    pub(super) fn close_and_remember(&mut self, id: CardId) {
        if let Some(closed) = self.closed_tab(id) {
            self.closed_tabs.remember(closed);
        }
        self.remove_tab(id);
    }

    /// Reopens the tab closed last, where it was in the strip, showing the
    /// file it showed, or its folder when that file has gone since.
    pub(super) fn reopen_closed_tab(&mut self) -> Task<Message> {
        if self.modal_open() || self.exiting {
            return Task::none();
        }
        let Some(mut closed) = self.closed_tabs.0.pop() else {
            return Task::none();
        };
        self.selection_epoch = self.selection_epoch.wrapping_add(1);
        self.typed_since_asking = false;
        let epoch = self.selection_epoch;
        let placement = Placement {
            after: None,
            index: closed.index,
            change: None,
            line: None,
            focus_sidebar: None,
            view: std::mem::take(&mut closed.view),
        };
        cosmic::task::future(async move {
            let ClosedTab {
                root,
                file,
                language,
                ..
            } = closed;
            let result = tokio::task::spawn_blocking(move || match file {
                Some(file) => Self::resolve_in(root.clone(), Some(file))
                    .map(|opened| Opened { language, ..opened })
                    .or_else(|_| Self::resolve_in(root, None)),
                None => Self::resolve_in(root, None),
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            Message::OpenedAt(epoch, placement, result)
        })
    }

    /// Opens `root` as a tab showing `file`, which must lie inside it. A
    /// plain folder stays the root it was, rather than the file's directory.
    fn resolve_in(root: PathBuf, file: Option<PathBuf>) -> Result<Opened, String> {
        let mut opened = Self::resolve_open(root)?;
        if let Some(file) = file {
            let original = file.clone();
            let file = file
                .canonicalize()
                .map_err(|error| format!("{}: {error}", file.display()))?;
            if !file.is_file() {
                return Err(format!("{} is not a regular file", file.display()));
            }
            opened.file = Some(
                file.strip_prefix(&opened.root)
                    .map_err(|_| format!("{} has moved out of its folder", file.display()))?
                    .to_path_buf(),
            );
            opened.symlinks = traversed_symlinks(&original);
        }
        Ok(opened)
    }

    /// Adds an opened tab at its place in the strip.
    pub(super) fn add_placed(
        &mut self,
        epoch: u64,
        placement: Placement,
        opened: Opened,
    ) -> Task<Message> {
        if self.exiting {
            return Task::none();
        }
        let count = self.tabs.len();
        // Reopened on its folder, a tab has no file for the view to be of.
        let view = if opened.file.is_some() {
            placement.view
        } else {
            TabView::default()
        };
        let task = self.add_restored(opened, epoch == self.selection_epoch, view);
        if self.tabs.len() == count {
            // Another tab already showed the file and was focused instead.
            return task;
        }
        let mut tab = self.tabs.pop().expect("a tab was just added");
        let added_id = tab.id;
        if let Some((path, area)) = placement.change {
            tab.pending_file = Some(PendingFile {
                origin: OpenOrigin::Initial(None),
                canonical: Some(tab.runtime.descriptor.worktree.join(&path)),
                symlinks: Vec::new(),
                path,
                request: 0,
                line: None,
                change: Some(area),
                awaits_save: false,
                focus_editor: true,
            });
        }
        if let Some(line) = placement.line
            && let Some(pending) = tab.pending_file.as_mut()
        {
            pending.line = Some(line);
        }
        let mut settle_git_focus = false;
        if let Some((target, fallback)) = placement.focus_sidebar {
            if let Some(pending) = tab.pending_file.as_mut() {
                pending.focus_editor = false;
            }
            if let Some(key) = tab.navigation.active_worktree().cloned() {
                for folder in target.as_path().ancestors().skip(1) {
                    if let Ok(path) = RepoPath::parse(folder)
                        && !tab.navigation.directory_is_expanded(&path)
                    {
                        tab.navigation.apply(&SidebarAction::ToggleDirectory {
                            key: key.clone(),
                            path,
                        });
                    }
                }
                let git = tab.git;
                tab.pending_sidebar_focus = Some(file_operations::PendingSidebarFocus::for_appear(
                    key,
                    target,
                    None,
                    fallback,
                    &tab.navigation,
                    git,
                    !git,
                    false,
                ));
                settle_git_focus = git;
            }
        }
        let index = placement
            .after
            .and_then(|after| self.tabs.iter().position(|tab| tab.id == after))
            .map_or(placement.index, |index| index + 1);
        self.tabs.insert(index.min(self.tabs.len()), tab);
        if settle_git_focus {
            let focus = self.settle_pending_sidebar_focus(added_id, true, None, true, false);
            return Task::batch([task, focus]);
        }
        task
    }

    /// Opens `path` of `id`'s folder in a new tab beside it, leaving `id` and
    /// its unsaved buffer as they are. The file's own tab is focused instead
    /// when one already shows it.
    pub(super) fn open_beside(
        &mut self,
        id: CardId,
        path: PathBuf,
        change: Option<ChangeArea>,
        line: Option<LineTarget>,
    ) -> Task<Message> {
        self.open_beside_with_focus(id, path, change, line, None)
    }

    pub(super) fn open_beside_with_focus(
        &mut self,
        id: CardId,
        path: PathBuf,
        change: Option<ChangeArea>,
        line: Option<LineTarget>,
        focus_sidebar: Option<(RepoPath, file_operations::FileDialogOpener)>,
    ) -> Task<Message> {
        let Some(index) = self.tabs.iter().position(|tab| tab.id == id) else {
            return Task::none();
        };
        let root = self.tabs[index].runtime.descriptor.worktree.clone();
        let absolute = root.join(&path);
        if let Some(owner) = self.file_owner(&absolute) {
            let go = line.map_or_else(Task::none, |line| {
                self.go_to_line_when_open(owner, &absolute, line)
            });
            return Task::batch([self.select_tab(owner), go, self.focus_active_editor()]);
        }
        let name = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy()
            .into_owned();
        // Otherwise nothing says why a tab appeared.
        self.push_notice(format!(
            "Opened {name} in a new tab; {} has unsaved edits.",
            self.tabs[index].title
        ));
        self.selection_epoch = self.selection_epoch.wrapping_add(1);
        self.typed_since_asking = false;
        let epoch = self.selection_epoch;
        let placement = Placement {
            after: Some(id),
            index: index + 1,
            change: change.map(|area| (path, area)),
            line,
            focus_sidebar,
            view: TabView::default(),
        };
        // A change opens on its folder; the file may be gone from disk.
        let file = placement.change.is_none().then_some(absolute);
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || Self::resolve_in(root, file))
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
            Message::OpenedAt(epoch, placement, result)
        })
    }

    /// Opens `file`, which lies outside `id`'s folder, in a new tab beside
    /// `id` with the caret at `line`, as a definition in a library does.
    pub(super) fn open_file_beside(
        &mut self,
        id: CardId,
        file: PathBuf,
        line: LineTarget,
    ) -> Task<Message> {
        let Some(index) = self.tabs.iter().position(|tab| tab.id == id) else {
            return Task::none();
        };
        self.selection_epoch = self.selection_epoch.wrapping_add(1);
        self.typed_since_asking = false;
        let epoch = self.selection_epoch;
        let placement = Placement {
            after: Some(id),
            index: index + 1,
            change: None,
            line: Some(line),
            focus_sidebar: None,
            view: TabView::default(),
        };
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || Self::resolve_open(file))
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
            Message::OpenedAt(epoch, placement, result)
        })
    }

    /// Whether `id` can leave the file it shows: at once, or once the save
    /// this starts lands, when saving alone stands in the way. `None` when
    /// something needs the reader first, such as a conflict, a failed save,
    /// or edits that autosave is off for.
    pub(super) fn leave_file(&mut self, id: CardId) -> Option<Task<Message>> {
        let tab = self.tab(id)?;
        if !tab.runtime.blocks_navigation() {
            return Some(Task::none());
        }
        if !tab.runtime.save_releases_navigation() {
            return None;
        }
        Some(self.save_now(id))
    }

    /// Starts the save autosave would make after its idle delay, through the
    /// same path, so a switch or close that waits on it is not kept waiting.
    pub(super) fn save_now(&mut self, id: CardId) -> Task<Message> {
        self.tab_mut(id).map_or_else(Task::none, |tab| {
            repository_task(tab.runtime.auto_save_now(id))
        })
    }

    /// Closes `id` once the save autosave owes it lands, rather than asking
    /// to save or discard edits that are already being saved. Untitled notes
    /// and anything that needs the reader still ask.
    pub(super) fn close_after_save(&mut self, id: CardId) -> Option<Task<Message>> {
        let tab = self.tab(id)?;
        if self.saves_as(tab)
            || tab.mutation.is_some()
            || !tab.runtime.blocks_navigation()
            || !tab.runtime.save_releases_navigation()
        {
            return None;
        }
        let tab = self.tab_mut(id)?;
        tab.close_when_saved = true;
        // Anything else waiting on the same save would come before the close.
        tab.leaving_for_folder = None;
        if tab
            .pending_file
            .as_ref()
            .is_some_and(|pending| pending.awaits_save)
        {
            tab.pending_file = None;
        }
        Some(self.save_now(id))
    }

    /// Finishes the close, open or step to the folder that waited on `id`'s
    /// save, once that save has landed or could not start (`refused`). Edits
    /// typed while it ran are saved straight away. A save error or conflict
    /// keeps the reader on the file, told why; edits left unsaved otherwise
    /// stay in their tab and the file opens beside it. An unblocked open or
    /// step is left to [`Editor::resume_pending_files`].
    pub(super) fn settle_awaited_save(&mut self, id: CardId, refused: bool) -> Task<Message> {
        let Some(tab) = self.tab(id) else {
            return Task::none();
        };
        let opening = tab
            .pending_file
            .as_ref()
            .is_some_and(|pending| pending.awaits_save);
        let leaving = self.leaves_for_folder(tab);
        if tab.runtime.is_saving() || !(tab.close_when_saved || opening || leaving) {
            return Task::none();
        }
        let blocked = tab.runtime.blocks_navigation();
        if !refused && blocked && tab.runtime.save_releases_navigation() {
            return self.save_now(id);
        }
        if tab.close_when_saved {
            self.tab_mut(id).unwrap().close_when_saved = false;
            // Closes, or asks about edits the save did not keep.
            return self.close_or_prompt(id);
        }
        if !blocked {
            return Task::none();
        }
        let failed = tab.runtime.has_save_conflict() || tab.runtime.save_error().is_some();
        let title = tab.title.clone();
        if !opening {
            let tab = self.tab_mut(id).unwrap();
            tab.leaving_for_folder = None;
            let root = &tab.runtime.descriptor.worktree;
            let folder = root
                .file_name()
                .unwrap_or(root.as_os_str())
                .to_string_lossy()
                .into_owned();
            self.push_notice(if failed {
                format!("{folder} wasn't opened because {title} couldn't be saved.")
            } else {
                format!("Save or discard changes in {title} before navigating.")
            });
            return Task::none();
        }
        let pending = self
            .tab_mut(id)
            .and_then(|tab| tab.pending_file.take())
            .expect("checked above");
        let focus_sidebar = (!pending.focus_editor)
            .then(|| {
                self.tab_mut(id)
                    .and_then(|tab| tab.pending_sidebar_focus.take())
                    .and_then(|pending_focus| match pending_focus.target {
                        file_operations::SidebarFocusTarget::Appear { path, .. } => {
                            Some((path, pending_focus.fallback))
                        }
                        _ => None,
                    })
            })
            .flatten();
        if !failed {
            // History has no "beside": Back and Forward refuse, as they do
            // over edits autosave is off for.
            if matches!(pending.origin, OpenOrigin::History(..)) {
                self.push_notice(format!(
                    "Save or discard changes in {title} before navigating."
                ));
                return Task::none();
            }
            return self.open_beside_with_focus(
                id,
                pending.path,
                pending.change,
                pending.line,
                focus_sidebar,
            );
        }
        let name = pending
            .path
            .file_name()
            .unwrap_or(pending.path.as_os_str())
            .to_string_lossy()
            .into_owned();
        self.push_notice(format!(
            "{name} wasn't opened because {title} couldn't be saved."
        ));
        Task::none()
    }

    pub(super) fn push_notice(&mut self, notice: String) {
        add_notice(&mut self.notice, notice);
    }

    /// [`Self::push_notice`] for the answer to something the person just did
    /// here: it also opens the list, since a warning icon in the corner reads
    /// as nothing having happened. Behind a dialog, or while the person has
    /// gone on typing, it waits under that icon like any other notice.
    pub(super) fn push_answer(&mut self, answer: String) -> Task<Message> {
        self.push_notice(answer);
        self.show_answer()
    }

    /// Opens the notices on an answer that was just put there, unless the
    /// person went on typing meanwhile.
    pub(super) fn show_answer(&mut self) -> Task<Message> {
        if self.typed_since_asking || self.exiting {
            return Task::none();
        }
        let was_open = self.notices_open;
        let open = self.open_notices();
        if !was_open {
            self.notices_answer = self.notices_open;
        }
        open
    }

    /// Notices typing, in the text or in any field. A chord is a command, and
    /// Enter or Space on a control asks for something rather than types it.
    pub(super) fn note_typing(&mut self, message: &Message) {
        let typed = match message {
            Message::Key(
                keyboard::Event::KeyPressed {
                    key: keyboard::Key::Character(_),
                    modifiers,
                    ..
                },
                _,
            ) => !modifiers.control() && !modifiers.alt() && !modifiers.logo(),
            // Text an input method composes arrives without a key.
            Message::Repository(RepositoryAction::EditorAction {
                action: cagents_ui_kit::repository_widget::EditorAction::Edit(_),
                ..
            }) => true,
            _ => false,
        };
        self.typed_since_asking |= typed;
    }

    /// Says that what was asked for is in tab `id` already, when the tab stays
    /// behind the one in front. A tab opened behind shows in the strip;
    /// otherwise nothing would.
    pub(super) fn tell_open_behind(&mut self, id: CardId) {
        if self.active != Some(id)
            && let Some(tab) = self.tab(id)
        {
            let notice = format!("{} is already open in another tab.", tab.title);
            self.push_notice(notice);
        }
    }

    /// Shows what `source` has to say now in place of its last notice, or
    /// takes that back with `None`.
    pub(super) fn set_notice(&mut self, source: NoticeSource, notice: Option<String>) {
        match notice {
            Some(text) => {
                let dismissed = false;
                self.sourced_notices
                    .insert(source, SourcedNotice { text, dismissed });
            }
            None => {
                self.sourced_notices.remove(&source);
            }
        }
    }

    /// [`Self::set_notice`] for a condition reported again for as long as it
    /// lasts: told once, and not again after being dismissed.
    pub(super) fn announce(&mut self, source: NoticeSource, text: String) {
        if self
            .sourced_notices
            .get(&source)
            .is_none_or(|told| told.text != text)
        {
            self.set_notice(source, Some(text));
        }
    }

    /// Every notice still to be read, as the notices list shows them.
    pub(super) fn notices_text(&self) -> Option<String> {
        let mut shown = self.notice.clone();
        for notice in self.sourced_notices.values() {
            if !notice.dismissed {
                add_notice(&mut shown, notice.text.clone());
            }
        }
        shown
    }

    /// Focuses the next tab in the strip, or the previous one, wrapping at
    /// either end.
    pub(super) fn step_tab(&mut self, backwards: bool) -> Task<Message> {
        let count = self.tabs.len();
        let Some(current) = self.tabs.iter().position(|tab| Some(tab.id) == self.active) else {
            return Task::none();
        };
        if count < 2 {
            return Task::none();
        }
        let next = if backwards {
            (current + count - 1) % count
        } else {
            (current + 1) % count
        };
        self.focus_tab_at(next)
    }

    /// Focuses the tab at `index`, or the last tab when there are fewer.
    pub(super) fn go_to_tab(&mut self, index: usize) -> Task<Message> {
        let Some(last) = self.tabs.len().checked_sub(1) else {
            return Task::none();
        };
        self.focus_tab_at(index.min(last))
    }

    fn focus_tab_at(&mut self, index: usize) -> Task<Message> {
        let id = self.tabs[index].id;
        if self.active == Some(id) {
            return Task::none();
        }
        Task::batch([self.select_tab(id), self.focus_active_editor()])
    }
}

/// The place in the strip Alt and a digit jumps to: 1 to 8 the tab at that
/// place, 9 the last tab, as browsers and editors on Linux have it.
pub(super) fn tab_digit(event: &keyboard::Event) -> Option<usize> {
    let keyboard::Event::KeyPressed {
        key,
        physical_key,
        modifiers,
        ..
    } = event
    else {
        return None;
    };
    match cagents_ui_kit::repository_widget::text_editor::alt_digit(key, *physical_key, *modifiers)?
    {
        digit @ 1..=8 => Some(digit as usize - 1),
        9 => Some(usize::MAX),
        _ => None,
    }
}
