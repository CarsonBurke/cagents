//! Creating, renaming, duplicating and deleting files and folders from the
//! sidebar, and what each does to the tabs showing them.

use super::*;

/// What a file dialog from the sidebar does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FileOperationKind {
    Rename { directory: bool },
    Duplicate,
    NewFile,
    NewFolder,
    Delete { directory: bool },
}

impl FileOperationKind {
    fn title(self) -> &'static str {
        match self {
            Self::Rename { directory: false } => "Rename file",
            Self::Rename { directory: true } => "Rename folder",
            Self::Duplicate => "Duplicate file",
            Self::NewFile => "New file",
            Self::NewFolder => "New folder",
            Self::Delete { directory: false } => "Delete file?",
            Self::Delete { directory: true } => "Delete folder?",
        }
    }

    /// Whether it moves or removes the entry, which an open tab or a running
    /// operation can stand in the way of.
    fn changes_source(self) -> bool {
        matches!(self, Self::Rename { .. } | Self::Delete { .. })
    }
}

/// Where the user opened a file dialog from, so focus returns there on cancel
/// (or when a created entry isn't listed, such as an empty folder in Git).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum FileDialogOpener {
    Row(RepoPath),
    HeaderNewEntry { directory: bool },
}

/// Which sidebar entry keyboard focus should land on once an async tree
/// refresh reflects a completed file operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SidebarFocusTarget {
    Appear {
        path: RepoPath,
        excluded_fallback: Option<RepoPath>,
    },
    AfterDelete {
        deleted: RepoPath,
        candidates: Vec<RepoPath>,
    },
}

/// Deferred sidebar focus restoration scheduled when a file operation succeeds
/// and waits for `FilesLoaded`/`DirectoryListed` (plain folder) or `Snapshot`
/// (Git worktree) to update the sidebar rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PendingSidebarFocus {
    pub(super) key: ActiveWorktreeKey,
    pub(super) target: SidebarFocusTarget,
    pub(super) fallback: FileDialogOpener,
    /// True until the post-mutation root listing or Git snapshot arrives.
    pub(super) awaiting_refresh: bool,
    /// True until a plain-folder filtered search finishes after the mutation.
    pub(super) awaiting_search: bool,
    /// Expanded plain-folder ancestor directories whose listing is expected
    /// after the mutation before declaring a missing target settled.
    pub(super) pending_directories: std::collections::BTreeSet<RepoPath>,
}

impl PendingSidebarFocus {
    pub(super) fn for_appear(
        key: ActiveWorktreeKey,
        path: RepoPath,
        excluded_fallback: Option<RepoPath>,
        fallback: FileDialogOpener,
        navigation: &SidebarState,
        git: bool,
        awaiting_refresh: bool,
        awaiting_search: bool,
    ) -> Self {
        let pending_directories = if git || awaiting_search {
            std::collections::BTreeSet::new()
        } else {
            expanded_ancestor_directories(&path, navigation)
        };
        Self {
            key,
            target: SidebarFocusTarget::Appear {
                path,
                excluded_fallback,
            },
            fallback,
            awaiting_refresh,
            awaiting_search,
            pending_directories,
        }
    }

    pub(super) fn for_delete(
        key: ActiveWorktreeKey,
        deleted: RepoPath,
        candidates: Vec<RepoPath>,
        navigation: &SidebarState,
        git: bool,
        awaiting_search: bool,
    ) -> Self {
        let pending_directories = if git || awaiting_search {
            std::collections::BTreeSet::new()
        } else {
            expanded_ancestor_directories(&deleted, navigation)
        };
        Self {
            key,
            target: SidebarFocusTarget::AfterDelete {
                deleted: deleted.clone(),
                candidates,
            },
            fallback: FileDialogOpener::Row(deleted),
            awaiting_refresh: true,
            awaiting_search,
            pending_directories,
        }
    }
}

fn expanded_ancestor_directories(
    path: &RepoPath,
    navigation: &SidebarState,
) -> std::collections::BTreeSet<RepoPath> {
    path.as_path()
        .ancestors()
        .skip(1)
        .filter_map(|ancestor| RepoPath::parse(ancestor).ok())
        .filter(|ancestor| navigation.directory_is_expanded(ancestor))
        .collect()
}

pub(super) struct FileOperationDialog {
    pub(super) card: CardId,
    pub(super) key: ActiveWorktreeKey,
    pub(super) opener: FileDialogOpener,
    pub(super) delete_candidates: Vec<RepoPath>,
    pub(super) root: PathBuf,
    /// The entry renamed, duplicated or deleted, or the folder a new entry
    /// goes in, relative to `root`; empty for `root` itself.
    pub(super) source: PathBuf,
    pub(super) name: String,
    pub(super) kind: FileOperationKind,
    /// Moving the entry to the trash failed, so confirming deletes it for
    /// good.
    pub(super) permanent: bool,
    /// A tab holds unsaved edits to the entry, or to a file in it.
    pub(super) unsaved: bool,
    pub(super) busy: bool,
    pub(super) error: Option<String>,
}

const NAME_ID: &str = "ceditor.file.name";
const CANCEL_ID: &str = "ceditor.file.cancel";
const SUBMIT_ID: &str = "ceditor.file.submit";
/// How long moving an entry to the trash may take before the dialog offers
/// to delete it permanently instead.
const TRASH_TIMEOUT: Duration = Duration::from_secs(15);

/// Where renaming or duplicating `source` as `name` puts it: beside it.
pub(super) fn file_operation_destination(source: &Path, name: &str) -> Result<PathBuf, String> {
    let mut components = Path::new(name).components();
    if !matches!(components.next(), Some(std::path::Component::Normal(leaf)) if leaf == name)
        || components.next().is_some()
    {
        return Err("Enter a name, not a path.".into());
    }
    let destination = source.parent().unwrap_or(Path::new("")).join(name);
    if destination == source {
        return Err("Choose a different name.".into());
    }
    Ok(destination)
}

/// Where a new entry named `name` goes in `parent`. The name may lead
/// through folders, as `src/lib.rs`, which are created where missing; only
/// a new folder's name may end in `/`.
pub(super) fn new_entry_destination(
    parent: &Path,
    name: &str,
    directory: bool,
) -> Result<PathBuf, String> {
    if !directory && name.ends_with('/') {
        return Err("Enter a file name after the last /.".into());
    }
    let name = name.trim_end_matches('/');
    if name.trim().is_empty() {
        return Err("Enter a name.".into());
    }
    if !Path::new(name)
        .components()
        .all(|component| matches!(component, std::path::Component::Normal(_)))
    {
        return Err("Enter a name inside this folder.".into());
    }
    Ok(parent.join(name))
}

impl Editor {
    /// Why the entry at `absolute` can't be renamed or deleted now, if
    /// anything stands in the way. Unsaved edits don't: a rename carries
    /// them to the new name, and a deletion leaves them in their tab.
    pub(super) fn file_operation_blocked(&self, absolute: &Path) -> Option<&'static str> {
        self.tabs.iter().find_map(|tab| {
            let root = &tab.runtime.descriptor.worktree;
            if root.starts_with(absolute) {
                return Some("Another tab has this folder open. Close that tab first.");
            }
            let affects_open_buffer = tab
                .shown_file()
                .is_some_and(|file| file.starts_with(absolute))
                || tab.reopens_for_path(absolute);
            let affects_pending = tab.pending_file.as_ref().is_some_and(|pending| {
                pending
                    .canonical
                    .as_deref()
                    .unwrap_or(&root.join(&pending.path))
                    .starts_with(absolute)
                    || root.join(&pending.path).starts_with(absolute)
                    || pending
                        .symlinks
                        .iter()
                        .any(|link| link.starts_with(absolute))
            });
            if !absolute.starts_with(root) && !affects_open_buffer && !affects_pending {
                return None;
            }
            if tab.mutation.is_some() || tab.pending_file.is_some() || tab.carried_text.is_some() {
                return Some("Wait for pending file or Git operations to finish first.");
            }
            (affects_open_buffer
                && tab.runtime.blocks_navigation()
                && !tab.runtime.can_abandon_unsaved_changes())
            .then_some("Wait for its save to finish, or resolve the problem saving it, first.")
        })
    }

    /// Whether a tab holds unsaved edits to the entry at `absolute`, or to a
    /// file inside it.
    fn holds_unsaved_edits(&self, absolute: &Path) -> bool {
        self.tabs.iter().any(|tab| {
            tab.shown_file()
                .is_some_and(|file| file.starts_with(absolute))
                && tab.runtime.blocks_navigation()
        })
    }

    /// Whether tab `id`'s saves wait: its file was deleted, so only Save as
    /// keeps its edits, or a rename or deletion of it is under way, which a
    /// save would undo by writing the old name back.
    pub(super) fn saves_held(&self, id: CardId) -> bool {
        let Some(tab) = self.tab(id) else {
            return false;
        };
        tab.deleted
            || self.file_dialog.as_ref().is_some_and(|dialog| {
                let source = dialog.root.join(&dialog.source);
                dialog.busy
                    && dialog.kind.changes_source()
                    && (tab
                        .owned_file
                        .as_deref()
                        .is_some_and(|file| file.starts_with(&source))
                        || tab.reopens_for_path(&source))
            })
    }

    /// Opens the dialog that does `kind` to `source`, a path in tab `id`'s
    /// folder: the entry itself, or the folder a new one goes in.
    pub(super) fn begin_file_operation(
        &mut self,
        id: CardId,
        source: PathBuf,
        kind: FileOperationKind,
        opener: FileDialogOpener,
    ) -> Task<Message> {
        if self.modal_open() {
            return Task::none();
        }
        let Some(tab) = self.tab(id) else {
            return Task::none();
        };
        let Some(key) = tab.navigation.active_worktree().cloned() else {
            return Task::none();
        };
        let root = tab.runtime.descriptor.worktree.clone();
        let absolute = root.join(&source);
        if kind.changes_source()
            && let Some(reason) = self.file_operation_blocked(&absolute)
        {
            self.push_notice(reason.into());
            return Task::none();
        }
        let delete_candidates = if matches!(kind, FileOperationKind::Delete { .. })
            && let Ok(deleted) = RepoPath::parse(&source)
            && let Some(source_control) = tab.sidebar.source_control.as_ref()
        {
            sidebar::delete_focus_candidates(&tab.navigation, source_control, &deleted)
        } else {
            Vec::new()
        };
        let name = match kind {
            FileOperationKind::Rename { .. } | FileOperationKind::Duplicate => source
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            _ => String::new(),
        };
        let unsaved = kind.changes_source() && self.holds_unsaved_edits(&absolute);
        if let Some(tab) = self.tab_mut(id) {
            tab.pending_sidebar_focus = None;
        }
        self.file_dialog = Some(FileOperationDialog {
            card: id,
            key,
            opener,
            delete_candidates,
            root,
            source,
            name,
            kind,
            permanent: false,
            unsaved,
            busy: false,
            error: None,
        });
        self.selection_epoch = self.selection_epoch.wrapping_add(1);
        let focus = if matches!(kind, FileOperationKind::Delete { .. }) {
            SUBMIT_ID
        } else {
            NAME_ID
        };
        iced::widget::operation::focus(widget::Id::new(focus)).map(cosmic::Action::App)
    }

    /// The sidebar's file menu or row key, `command` on `path` in tab `id`.
    pub(super) fn begin_file_command(
        &mut self,
        id: CardId,
        path: &Path,
        command: FileCommand,
    ) -> Task<Message> {
        let Some(tab) = self.tab(id) else {
            return Task::none();
        };
        let Ok(row_path) = RepoPath::parse(path) else {
            return Task::none();
        };
        // The row knows the path, not what is at it now.
        let directory = std::fs::symlink_metadata(tab.runtime.descriptor.worktree.join(path))
            .is_ok_and(|metadata| metadata.is_dir());
        let kind = match command {
            FileCommand::Rename => FileOperationKind::Rename { directory },
            FileCommand::CopyFile if !directory => FileOperationKind::Duplicate,
            FileCommand::Delete => FileOperationKind::Delete { directory },
            _ => return Task::none(),
        };
        self.begin_file_operation(
            id,
            path.to_path_buf(),
            kind,
            FileDialogOpener::Row(row_path),
        )
    }

    /// A new file or folder in `parent`, or at the top of tab `id`'s folder.
    pub(super) fn begin_new_entry(
        &mut self,
        id: CardId,
        parent: Option<&RepoPath>,
        directory: bool,
    ) -> Task<Message> {
        let opener = match parent {
            Some(parent) => FileDialogOpener::Row(parent.clone()),
            None => FileDialogOpener::HeaderNewEntry { directory },
        };
        let parent = parent.map_or_else(PathBuf::new, |parent| parent.as_path().to_path_buf());
        let kind = if directory {
            FileOperationKind::NewFolder
        } else {
            FileOperationKind::NewFile
        };
        self.begin_file_operation(id, parent, kind, opener)
    }

    pub(super) fn submit_file_operation(&mut self) -> Task<Message> {
        let Some(dialog) = self.file_dialog.as_ref().filter(|dialog| !dialog.busy) else {
            return Task::none();
        };
        let kind = dialog.kind;
        let destination = match kind {
            FileOperationKind::Rename { .. } | FileOperationKind::Duplicate => {
                file_operation_destination(&dialog.source, &dialog.name)
            }
            FileOperationKind::NewFile | FileOperationKind::NewFolder => new_entry_destination(
                &dialog.source,
                &dialog.name,
                kind == FileOperationKind::NewFolder,
            ),
            FileOperationKind::Delete { .. } => Ok(dialog.source.clone()),
        };
        let destination = match destination {
            Ok(destination) => destination,
            Err(error) => {
                self.file_dialog.as_mut().unwrap().error = Some(error);
                return Task::none();
            }
        };
        if kind.changes_source()
            && let Some(reason) = self.file_operation_blocked(&dialog.root.join(&dialog.source))
        {
            self.file_dialog.as_mut().unwrap().error = Some(reason.into());
            return Task::none();
        }
        let dialog = self.file_dialog.as_mut().unwrap();
        dialog.busy = true;
        dialog.error = None;
        let root = dialog.root.clone();
        let source = dialog.source.clone();
        let permanent = dialog.permanent;
        let moved_links = if matches!(kind, FileOperationKind::Rename { .. }) {
            let abs_source = root.join(&source);
            let abs_destination = root.join(&destination);
            let rewrite = |path: &Path| {
                let rest = path.strip_prefix(&abs_source).ok()?;
                Some(if rest.as_os_str().is_empty() {
                    abs_destination.clone()
                } else {
                    abs_destination.join(rest)
                })
            };
            let mut candidates = Vec::new();
            let mut push = |path: PathBuf| {
                if !candidates.contains(&path) {
                    candidates.push(path);
                }
            };
            for tab in &self.tabs {
                let tab_root = &tab.runtime.descriptor.worktree;
                if let Some(pending) = tab.pending_file.as_ref()
                    && let Some(moved) = rewrite(&tab_root.join(&pending.path))
                {
                    push(moved);
                }
                if let Some(canonical) = tab.shown_file()
                    && let Some(selected_abs) = tab.selected_absolute()
                    && selected_abs != canonical
                    && let Some(moved) = rewrite(&selected_abs)
                {
                    push(moved);
                }
            }
            candidates
        } else {
            Vec::new()
        };
        cosmic::task::future(async move {
            use cagents_ui_kit::editor;
            let result = if matches!(kind, FileOperationKind::Delete { .. }) && !permanent {
                // A desktop that never answers must not hold the dialog.
                tokio::time::timeout(TRASH_TIMEOUT, editor::trash_entry(&root, &source))
                    .await
                    .unwrap_or_else(|_| {
                        Err(editor::FileIoError::Io(
                            "the desktop's trash didn't answer, and may still take it".into(),
                        ))
                    })
                    .map(|()| FileOperationOutcome::new(destination))
            } else {
                let destination = destination.clone();
                tokio::task::spawn_blocking(move || {
                    let op = match kind {
                        FileOperationKind::Rename { directory: false } => {
                            editor::rename_file(&root, &source, &destination)
                        }
                        FileOperationKind::Rename { directory: true } => {
                            editor::rename_directory(&root, &source, &destination)
                        }
                        FileOperationKind::Duplicate => {
                            editor::copy_file(&root, &source, &destination)
                        }
                        FileOperationKind::NewFile => editor::create_file(&root, &destination),
                        FileOperationKind::NewFolder => {
                            editor::create_directory(&root, &destination)
                        }
                        FileOperationKind::Delete { .. } => editor::delete_entry(&root, &source),
                    };
                    op.map(|()| {
                        let resolved_links = moved_links
                            .into_iter()
                            .map(|link| {
                                let resolved =
                                    (link.canonicalize().ok(), traversed_symlinks(&link));
                                (link, resolved)
                            })
                            .collect();
                        FileOperationOutcome {
                            destination,
                            resolved_links,
                        }
                    })
                })
                .await
                .unwrap_or_else(|error| Err(editor::FileIoError::Io(error.to_string())))
            };
            Message::FileOperationFinished(result.map_err(|error| error.to_string()))
        })
    }

    pub(super) fn finish_file_operation(
        &mut self,
        result: Result<FileOperationOutcome, String>,
    ) -> Task<Message> {
        if !self.file_dialog.as_ref().is_some_and(|dialog| dialog.busy) {
            return Task::none();
        }
        let Some(mut dialog) = self.file_dialog.take() else {
            return Task::none();
        };
        let FileOperationOutcome {
            destination,
            resolved_links,
        } = match result {
            Ok(outcome) => outcome,
            Err(error) => {
                dialog.busy = false;
                let untrashed =
                    matches!(dialog.kind, FileOperationKind::Delete { .. }) && !dialog.permanent;
                dialog.error = Some(if untrashed {
                    // Nothing was trashed, or the trash hasn't answered.
                    // Deleting it for good is the reader's call, so a second
                    // press of the key that trashed it must not make it.
                    dialog.permanent = true;
                    format!("It couldn't be moved to the trash: {error}")
                } else {
                    error
                });
                self.file_dialog = Some(dialog);
                let deferred = self.cancel_exit();
                return if untrashed {
                    Task::batch([
                        deferred,
                        iced::widget::operation::focus(widget::Id::new(CANCEL_ID))
                            .map(cosmic::Action::App),
                    ])
                } else {
                    deferred
                };
            }
        };
        let mut tasks = match dialog.kind {
            FileOperationKind::Rename { .. } | FileOperationKind::Duplicate => {
                self.finish_move(&dialog, &destination, &resolved_links)
            }
            FileOperationKind::NewFile | FileOperationKind::NewFolder => {
                self.finish_new_entry(&dialog, &destination)
            }
            FileOperationKind::Delete { .. } => self.finish_delete(&dialog),
        };
        if self.exiting {
            tasks.push(self.continue_exit());
        } else {
            tasks.push(self.resume_pending_files());
        }
        Task::batch(tasks)
    }

    /// Reopens `tab` on `path` (relative to its worktree), reading in the
    /// language the reader chose for it, and carrying any unsaved edits over
    /// to the reopened file once it loads.
    fn reopen_tab_at(
        tab: &mut Tab,
        path: PathBuf,
        canonical: PathBuf,
        symlinks: Vec<PathBuf>,
        focus_editor: bool,
    ) -> Task<Message> {
        let editor = tab
            .runtime
            .navigation()
            .and_then(|navigation| navigation.editor);
        if let Some(language) = Self::tab_language(tab) {
            tab.runtime.restore_language_choice(&path, language);
        }
        let current_path = tab
            .pending_file
            .as_ref()
            .map(|pending| pending.path.clone())
            .or_else(|| tab.runtime.selected_path().map(Path::to_path_buf));
        let taken = tab.runtime.take_unsaved_text();
        tab.carried_text = match (taken, tab.carried_text.take()) {
            (Some(unsaved), _) => Some((path.clone(), unsaved)),
            (None, Some((carried_path, unsaved)))
                if current_path.as_deref() == Some(carried_path.as_path()) =>
            {
                Some((path.clone(), unsaved))
            }
            (None, other) => other,
        };
        let task = repository_task(
            tab.runtime
                .update(RepositoryAction::BackToFiles { card: tab.id }),
        );
        tab.owned_file = None;
        tab.opened_symlinks.clear();
        tab.deleted = false;
        tab.title = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        tab.pending_file = Some(PendingFile {
            origin: OpenOrigin::Initial(editor),
            path,
            canonical: Some(canonical),
            symlinks,
            request: tab.next_open,
            line: None,
            change: None,
            awaits_save: false,
            focus_editor,
        });
        tab.next_open = tab.next_open.wrapping_add(1);
        tab.files_loaded = false;
        task
    }

    /// Reopens every tab showing the renamed entry, or a file inside the
    /// renamed folder, at its new name, its unsaved edits carried with it.
    fn finish_move(
        &mut self,
        dialog: &FileOperationDialog,
        destination: &Path,
        resolved_links: &HashMap<PathBuf, (Option<PathBuf>, Vec<PathBuf>)>,
    ) -> Vec<Task<Message>> {
        let duplicate = dialog.kind == FileOperationKind::Duplicate;
        let focus_target = RepoPath::parse(destination).ok();
        let source = dialog.root.join(&dialog.source);
        if !duplicate {
            self.mark_locations_stale_under(&source);
        }
        let destination = dialog.root.join(destination);
        let moved = |path: &Path| {
            let rest = path.strip_prefix(&source).ok()?;
            Some(if rest.as_os_str().is_empty() {
                destination.clone()
            } else {
                destination.join(rest)
            })
        };
        let rewrite_paths = |paths: &mut [PathBuf]| {
            let mut changed = false;
            for path in paths {
                if let Some(renamed) = moved(path) {
                    *path = renamed;
                    changed = true;
                }
            }
            changed
        };
        let mut tasks = Vec::new();
        let mut refresh = Vec::new();
        let mut drain_only = Vec::new();
        let mut close = Vec::new();
        for tab in &mut self.tabs {
            let root = tab.runtime.descriptor.worktree.clone();
            let opened_symlinks_moved = !duplicate && rewrite_paths(&mut tab.opened_symlinks);
            if !duplicate {
                let _ = rewrite_paths(&mut tab.root_symlinks);
            }
            let pending_symlinks_moved = !duplicate
                && tab
                    .pending_file
                    .as_mut()
                    .is_some_and(|pending| rewrite_paths(&mut pending.symlinks));
            let in_worktree = source.strip_prefix(&root).ok().map(Path::to_path_buf);
            if let Some(relative_source) = &in_worktree {
                let relative_destination = destination
                    .strip_prefix(&root)
                    .expect("a same-directory rename stays in every containing root");
                if !duplicate {
                    tab.runtime.invalidate_file_history(relative_source);
                    // A renamed folder stays open as it was, with the folders
                    // open inside it, rather than collapsing.
                    if let Some(key) = tab.navigation.active_worktree().cloned() {
                        let reopened: Vec<_> = tab
                            .navigation
                            .expanded_directory_paths()
                            .filter_map(|path| {
                                let rest = path.as_path().strip_prefix(relative_source).ok()?;
                                let renamed = RepoPath::parse(if rest.as_os_str().is_empty() {
                                    relative_destination.to_path_buf()
                                } else {
                                    relative_destination.join(rest)
                                })
                                .ok()?;
                                Some((path.clone(), renamed))
                            })
                            .collect();
                        for (old, renamed) in reopened {
                            let open_renamed = !tab.navigation.directory_is_expanded(&renamed);
                            for path in std::iter::once(old).chain(open_renamed.then_some(renamed))
                            {
                                tab.navigation.apply(&SidebarAction::ToggleDirectory {
                                    key: key.clone(),
                                    path,
                                });
                            }
                        }
                    }
                }
                tab.runtime.invalidate_file_history(relative_destination);
            }
            if duplicate {
                if in_worktree.is_some() {
                    refresh.push((tab.id, false));
                }
                continue;
            }
            // Case 1: the target file itself moved (or a pending file's target moved).
            let target_moved = tab.shown_file().and_then(&moved).or_else(|| {
                tab.pending_file.as_ref().and_then(|pending| {
                    moved(
                        pending
                            .canonical
                            .as_deref()
                            .unwrap_or(&root.join(&pending.path)),
                    )
                })
            });
            if let Some(file) = target_moved
                && let Ok(path) = file.strip_prefix(&root).map(Path::to_path_buf)
            {
                if let Some(old) = tab
                    .shown_file()
                    .and_then(|old| old.strip_prefix(&root).ok())
                    .map(Path::to_path_buf)
                {
                    tab.runtime.invalidate_file_history(&old);
                }
                if let Some(old) = tab.runtime.selected_path().map(Path::to_path_buf) {
                    tab.runtime.invalidate_file_history(&old);
                }
                tasks.push(Self::reopen_tab_at(
                    tab,
                    path,
                    file,
                    Vec::new(),
                    tab.id != dialog.card,
                ));
                if in_worktree.is_some() {
                    refresh.push((tab.id, true));
                } else {
                    drain_only.push(tab.id);
                }
                continue;
            }
            // Case 2: a pending open through a symlink whose path moved (e.g.
            // a parent folder holding the symlink was renamed).
            let mut clear_pending = false;
            if let Some(pending) = tab.pending_file.as_mut() {
                if let Some(moved_link) = moved(&root.join(&pending.path))
                    && let Ok(relative) = moved_link.strip_prefix(&root).map(Path::to_path_buf)
                {
                    let resolved = resolved_links.get(&moved_link);
                    let still_resolves =
                        resolved.is_some_and(|(canon, _)| match pending.canonical.as_deref() {
                            Some(canonical) => canon.as_deref() == Some(canonical),
                            None => canon.is_some(),
                        });
                    if still_resolves {
                        pending.path = relative;
                        pending.symlinks =
                            resolved.map(|(_, links)| links.clone()).unwrap_or_default();
                    } else if let Some(canonical) = pending.canonical.as_deref() {
                        if let Ok(target) = canonical.strip_prefix(&root).map(Path::to_path_buf) {
                            pending.path = target;
                            pending.symlinks.clear();
                        } else {
                            clear_pending = true;
                        }
                    } else {
                        clear_pending = true;
                    }
                } else if pending_symlinks_moved
                    && let Some(canonical) = pending.canonical.as_deref()
                    && root.join(&pending.path) != canonical
                {
                    if let Ok(relative) = canonical.strip_prefix(&root).map(Path::to_path_buf) {
                        pending.path = relative;
                        pending.symlinks.clear();
                    } else {
                        clear_pending = true;
                    }
                }
            }
            if clear_pending {
                tab.pending_file = None;
                tab.clear_pending_view();
            }
            // Case 3: an open tab mounted on a symlink whose path moved (or
            // whose intermediate symlink moved, breaking the link).
            if let Some(canonical) = tab.shown_file().map(Path::to_path_buf)
                && let Some(selected_abs) = tab.selected_absolute()
                && selected_abs != canonical
            {
                let moved_link = moved(&selected_abs);
                if let Some(moved_link) = moved_link.as_ref()
                    && let Ok(path) = moved_link.strip_prefix(&root).map(Path::to_path_buf)
                    && let Some((Some(resolved_canon), symlinks)) = resolved_links.get(moved_link)
                    && resolved_canon == &canonical
                {
                    if let Some(old) = tab.runtime.selected_path().map(Path::to_path_buf) {
                        tab.runtime.invalidate_file_history(&old);
                    }
                    tasks.push(Self::reopen_tab_at(
                        tab,
                        path,
                        canonical,
                        symlinks.clone(),
                        tab.id != dialog.card,
                    ));
                    if in_worktree.is_some() {
                        refresh.push((tab.id, true));
                    } else {
                        drain_only.push(tab.id);
                    }
                    continue;
                }
                if moved_link.is_some() || opened_symlinks_moved {
                    if let Ok(path) = canonical.strip_prefix(&root).map(Path::to_path_buf) {
                        if let Some(old) = tab.runtime.selected_path().map(Path::to_path_buf) {
                            tab.runtime.invalidate_file_history(&old);
                        }
                        tasks.push(Self::reopen_tab_at(
                            tab,
                            path,
                            canonical,
                            Vec::new(),
                            tab.id != dialog.card,
                        ));
                        if in_worktree.is_some() {
                            refresh.push((tab.id, true));
                        } else {
                            drain_only.push(tab.id);
                        }
                    } else {
                        // The renamed folder broke a refused link whose target
                        // lies outside this folder, so it can no longer stay
                        // mounted on the pre-rename path.
                        tab.opened_symlinks.clear();
                        if tab.runtime.blocks_navigation() {
                            tab.deleted = true;
                            if in_worktree.is_some() {
                                refresh.push((tab.id, false));
                            }
                        } else if self.active == Some(tab.id) {
                            tasks.push(repository_task(
                                tab.runtime
                                    .update(RepositoryAction::BackToFiles { card: tab.id }),
                            ));
                            tab.show_folder();
                            if in_worktree.is_some() {
                                refresh.push((tab.id, true));
                            } else {
                                drain_only.push(tab.id);
                            }
                        } else {
                            close.push(tab.id);
                        }
                    }
                    continue;
                }
            }
            if in_worktree.is_some() {
                refresh.push((tab.id, false));
            }
        }
        for id in close {
            self.close_and_remember(id);
            refresh.retain(|&(tab, _)| tab != id);
            drain_only.retain(|&tab| tab != id);
        }
        if !self.exiting
            && let Some(target) = focus_target
            && let Some(tab) = self.tab_mut(dialog.card)
            && tab.runtime.descriptor.worktree == dialog.root
        {
            let awaiting_search = !tab.git && !tab.navigation.files_query().trim().is_empty();
            // After a rename, the original path no longer exists, so exclude it
            // from Row fallback (falling back to the filter or header control).
            let excluded_fallback = (!duplicate)
                .then(|| RepoPath::parse(&dialog.source).ok())
                .flatten();
            tab.pending_sidebar_focus = Some(PendingSidebarFocus::for_appear(
                dialog.key.clone(),
                target,
                excluded_fallback,
                dialog.opener.clone(),
                &tab.navigation,
                tab.git,
                true,
                awaiting_search,
            ));
        }
        for id in drain_only {
            tasks.push(self.drain(id));
        }
        for (id, reopened) in refresh {
            tasks.push(self.drain(id));
            tasks.push(if reopened {
                Task::batch([
                    self.refresh_snapshot(id, true),
                    self.refresh_folder_search(id),
                ])
            } else {
                self.refresh(id)
            });
        }
        tasks
    }

    /// Shows the new entry in the folder it went in and, for a file, opens
    /// it in the tab it was made from.
    fn finish_new_entry(
        &mut self,
        dialog: &FileOperationDialog,
        destination: &Path,
    ) -> Vec<Task<Message>> {
        let created = dialog.root.join(destination);
        let mut tasks = Vec::new();
        let mut refresh = Vec::new();
        for tab in &mut self.tabs {
            let root = &tab.runtime.descriptor.worktree;
            let Ok(relative) = created.strip_prefix(root) else {
                continue;
            };
            tab.runtime.invalidate_file_history(relative);
            // Every folder above the new entry opens to show it.
            if let Some(key) = tab.navigation.active_worktree().cloned() {
                for folder in relative.ancestors().skip(1) {
                    if let Ok(path) = RepoPath::parse(folder)
                        && !tab.navigation.directory_is_expanded(&path)
                    {
                        tab.navigation.apply(&SidebarAction::ToggleDirectory {
                            key: key.clone(),
                            path,
                        });
                    }
                }
            }
            refresh.push(tab.id);
        }
        for id in refresh {
            tasks.push(self.refresh(id));
        }
        let target = RepoPath::parse(destination).ok();
        let opener = self.active.filter(|&id| {
            id == dialog.card
                && self
                    .tab(id)
                    .is_some_and(|tab| tab.runtime.descriptor.worktree == dialog.root)
        });
        if dialog.kind == FileOperationKind::NewFile
            && let Some(id) = opener
        {
            if !self.exiting
                && let Some(target) = target
            {
                tasks.push(self.request_file_for_new_entry(
                    id,
                    destination.to_path_buf(),
                    dialog.key.clone(),
                    target,
                    dialog.opener.clone(),
                ));
            } else {
                tasks.push(self.request_file(id, destination.to_path_buf()));
            }
        } else if !self.exiting
            && let Some(target) = target
            && let Some(tab) = self.tab_mut(dialog.card)
            && tab.runtime.descriptor.worktree == dialog.root
        {
            let awaiting_search = !tab.git && !tab.navigation.files_query().trim().is_empty();
            tab.pending_sidebar_focus = Some(PendingSidebarFocus::for_appear(
                dialog.key.clone(),
                target,
                None,
                dialog.opener.clone(),
                &tab.navigation,
                tab.git,
                true,
                awaiting_search,
            ));
        }
        tasks
    }

    /// Lets go of what showed the deleted entry: a tab on a file in it
    /// closes, or shows its folder when it is the tab the reader is in, and
    /// one with unsaved edits stays, asking whether to save them as a new
    /// file. A tab opened through a deleted symlink whose target still exists
    /// stays open on that target (re-resolving onto it when mounted on the
    /// link path) and notifies the reader.
    fn finish_delete(&mut self, dialog: &FileOperationDialog) -> Vec<Task<Message>> {
        let deleted = dialog.root.join(&dialog.source);
        self.mark_locations_stale_under(&deleted);
        let symlink_notice = |matched_link: &Path, target: &Path| {
            let link = matched_link
                .strip_prefix(&dialog.root)
                .unwrap_or(matched_link);
            format!(
                "{} was deleted; {} still exists and stays open.",
                link.display(),
                target.display()
            )
        };
        let mut tasks = Vec::new();
        let mut refresh = Vec::new();
        let mut drain_only = Vec::new();
        let mut close = Vec::new();
        let mut unsaved = Vec::new();
        let mut notices = Vec::new();
        for tab in &mut self.tabs {
            let root = tab.runtime.descriptor.worktree.clone();
            let in_worktree = deleted.strip_prefix(&root).ok().map(Path::to_path_buf);
            if let Some(relative) = &in_worktree {
                tab.runtime.invalidate_file_history(relative);
            }
            if let Some(pending) = tab.pending_file.as_mut() {
                let target_deleted = pending
                    .canonical
                    .as_deref()
                    .unwrap_or(&root.join(&pending.path))
                    .starts_with(&deleted);
                if target_deleted {
                    tab.pending_file = None;
                    tab.clear_pending_view();
                } else {
                    let pending_abs = root.join(&pending.path);
                    let matched_link = pending
                        .symlinks
                        .iter()
                        .find(|link| link.starts_with(&deleted))
                        .cloned()
                        .or_else(|| {
                            pending_abs
                                .starts_with(&deleted)
                                .then_some(pending_abs.clone())
                        });
                    if let Some(matched_link) = matched_link
                        && let Some(canonical) = pending.canonical.clone()
                    {
                        if pending_abs != canonical {
                            if let Ok(target_relative) =
                                canonical.strip_prefix(&root).map(Path::to_path_buf)
                            {
                                if tab.owned_file.is_none() {
                                    tab.title = target_relative
                                        .file_name()
                                        .unwrap_or_default()
                                        .to_string_lossy()
                                        .into_owned();
                                }
                                pending.path = target_relative.clone();
                                pending.symlinks.clear();
                                notices.push(symlink_notice(&matched_link, &target_relative));
                            } else {
                                tab.pending_file = None;
                                tab.clear_pending_view();
                            }
                        } else {
                            pending.symlinks.clear();
                            let target_label = canonical.strip_prefix(&root).unwrap_or(&canonical);
                            notices.push(symlink_notice(&matched_link, target_label));
                        }
                    }
                }
            }
            if let Some(file) = tab
                .shown_file()
                .filter(|file| file.starts_with(&deleted))
                .map(Path::to_path_buf)
            {
                tab.opened_symlinks.clear();
                if let Ok(relative) = file.strip_prefix(&root) {
                    tab.runtime.invalidate_file_history(relative);
                }
                if tab.runtime.blocks_navigation() {
                    tab.deleted = true;
                    unsaved.push(tab.id);
                    if in_worktree.is_some() {
                        refresh.push((tab.id, false));
                    }
                } else if self.active == Some(tab.id) {
                    tasks.push(repository_task(
                        tab.runtime
                            .update(RepositoryAction::BackToFiles { card: tab.id }),
                    ));
                    tab.show_folder();
                    // BackToFiles already triggered initial_load; avoid a duplicate
                    // file-list generation bump on plain folders.
                    if in_worktree.is_some() {
                        refresh.push((tab.id, true));
                    } else {
                        drain_only.push(tab.id);
                    }
                } else {
                    close.push(tab.id);
                }
                continue;
            }
            let mut handled_file_symlink = false;
            if let Some(canonical) = tab.shown_file().map(Path::to_path_buf) {
                let selected_abs = tab.selected_absolute();
                let matched_link = tab
                    .opened_symlinks
                    .iter()
                    .find(|link| link.starts_with(&deleted))
                    .cloned()
                    .or_else(|| {
                        selected_abs
                            .as_ref()
                            .filter(|selected| selected.starts_with(&deleted))
                            .cloned()
                    });
                if let Some(matched_link) = matched_link {
                    handled_file_symlink = true;
                    if selected_abs
                        .as_deref()
                        .is_some_and(|selected| selected != canonical.as_path())
                    {
                        if let Ok(target_relative) =
                            canonical.strip_prefix(&root).map(Path::to_path_buf)
                        {
                            if let Some(old) = tab.runtime.selected_path().map(Path::to_path_buf) {
                                tab.runtime.invalidate_file_history(&old);
                            }
                            tasks.push(Self::reopen_tab_at(
                                tab,
                                target_relative.clone(),
                                canonical,
                                Vec::new(),
                                tab.id != dialog.card,
                            ));
                            notices.push(symlink_notice(&matched_link, &target_relative));
                            if in_worktree.is_some() {
                                refresh.push((tab.id, true));
                            } else {
                                drain_only.push(tab.id);
                            }
                        } else {
                            // The tab was showing a refused link whose target
                            // lies outside this folder, not the target itself.
                            tab.opened_symlinks.clear();
                            if tab.runtime.blocks_navigation() {
                                tab.deleted = true;
                                unsaved.push(tab.id);
                                if in_worktree.is_some() {
                                    refresh.push((tab.id, false));
                                }
                            } else if self.active == Some(tab.id) {
                                tasks.push(repository_task(
                                    tab.runtime
                                        .update(RepositoryAction::BackToFiles { card: tab.id }),
                                ));
                                tab.show_folder();
                                if in_worktree.is_some() {
                                    refresh.push((tab.id, true));
                                } else {
                                    drain_only.push(tab.id);
                                }
                            } else {
                                close.push(tab.id);
                            }
                        }
                    } else {
                        tab.opened_symlinks.clear();
                        let target_label = canonical.strip_prefix(&root).unwrap_or(&canonical);
                        notices.push(symlink_notice(&matched_link, target_label));
                        if in_worktree.is_some() {
                            refresh.push((tab.id, false));
                        }
                    }
                }
            }
            if let Some(matched_link) = tab
                .root_symlinks
                .iter()
                .find(|link| link.starts_with(&deleted))
                .cloned()
            {
                tab.root_symlinks.clear();
                if !handled_file_symlink {
                    let target_label = root.file_name().map(Path::new).unwrap_or(&root);
                    notices.push(symlink_notice(&matched_link, target_label));
                }
            }
            if !handled_file_symlink && in_worktree.is_some() {
                refresh.push((tab.id, false));
            }
        }
        let mut seen_notices = Vec::new();
        for notice in notices {
            if !seen_notices.contains(&notice) {
                self.push_notice(notice.clone());
                seen_notices.push(notice);
            }
        }
        for id in close {
            self.close_and_remember(id);
            refresh.retain(|&(tab, _)| tab != id);
            drain_only.retain(|&tab| tab != id);
        }
        for id in drain_only {
            tasks.push(self.drain(id));
        }
        for (id, backed_to_files) in refresh {
            tasks.push(self.drain(id));
            tasks.push(if backed_to_files {
                Task::batch([
                    self.refresh_snapshot(id, true),
                    self.refresh_folder_search(id),
                ])
            } else {
                self.refresh(id)
            });
        }
        if !self.exiting
            && let Some(&id) = unsaved.first()
        {
            tasks.push(self.close_or_prompt(id));
        } else if !self.exiting
            && let Ok(deleted) = RepoPath::parse(&dialog.source)
            && let Some(tab) = self.tab_mut(dialog.card)
            && tab.runtime.descriptor.worktree == dialog.root
        {
            let awaiting_search = !tab.git && !tab.navigation.files_query().trim().is_empty();
            tab.pending_sidebar_focus = Some(PendingSidebarFocus::for_delete(
                dialog.key.clone(),
                deleted,
                dialog.delete_candidates.clone(),
                &tab.navigation,
                tab.git,
                awaiting_search,
            ));
        }
        tasks
    }

    /// Whether tab `id`'s Files panel is currently visible and able to take
    /// keyboard focus without stealing it from a modal or another surface.
    fn can_focus_files_sidebar(&self, id: CardId) -> bool {
        if self.exiting || self.modal_open() || !self.sidebar_open || self.active != Some(id) {
            return false;
        }
        let Some(tab) = self.tab(id) else {
            return false;
        };
        !tab.git || self.sidebar_panel == WorktreePanel::Files
    }

    /// The header or filter fallback control for tab `id`'s Files panel.
    fn sidebar_fallback_control(
        tab: &Tab,
        key: &ActiveWorktreeKey,
        opener: &FileDialogOpener,
    ) -> widget::Id {
        if tab.navigation.files_filter_open() && !tab.navigation.files_query().trim().is_empty() {
            return sidebar::files_filter_focus_id(key);
        }
        let directory = match opener {
            FileDialogOpener::HeaderNewEntry { directory } => *directory,
            FileDialogOpener::Row(_) => false,
        };
        sidebar::new_entry_control_id(key, directory)
    }

    /// Returns keyboard focus to `opener` after a file dialog is cancelled.
    /// A pointer dismissal (backdrop or Cancel click) avoids painting a bright
    /// keyboard focus ring on sidebar rows or header buttons.
    pub(super) fn focus_sidebar_after_cancel(
        &mut self,
        dialog: &FileOperationDialog,
    ) -> Task<Message> {
        if !self.can_focus_files_sidebar(dialog.card) {
            return Task::none();
        }
        self.focus_sidebar_opener(dialog.card, &dialog.key, &dialog.opener, true, None)
    }

    /// Focuses `opener` (its file row if currently visible and not `excluded`,
    /// otherwise the filter input or header new-entry control).
    fn focus_sidebar_opener(
        &mut self,
        id: CardId,
        key: &ActiveWorktreeKey,
        opener: &FileDialogOpener,
        from_cancel: bool,
        excluded: Option<&RepoPath>,
    ) -> Task<Message> {
        let Some(tab) = self.tab_mut(id) else {
            return Task::none();
        };
        let fallback = Self::sidebar_fallback_control(tab, key, opener);
        let focus_control = |control: widget::Id| {
            if from_cancel {
                cagents_ui_kit::ui_controls::return_focus(control).map(cosmic::Action::App)
            } else {
                iced::widget::operation::focus(control).map(cosmic::Action::App)
            }
        };
        match opener {
            FileDialogOpener::Row(path) => {
                if from_cancel && cagents_ui_kit::interaction::pointer_pressed_last() {
                    return Task::none();
                }
                if excluded != Some(path)
                    && let Some(source) = tab.sidebar.source_control.as_ref()
                    && let Some(page) = sidebar::file_row_page_for(&tab.navigation, source, path)
                {
                    tab.navigation.apply(&SidebarAction::FilesPage {
                        key: key.clone(),
                        page,
                    });
                    return sidebar::focus_and_reveal_file_row(key, path.clone(), Some(fallback))
                        .map(cosmic::Action::App);
                }
                focus_control(fallback)
            }
            FileDialogOpener::HeaderNewEntry { directory } => {
                focus_control(sidebar::new_entry_control_id(key, *directory))
            }
        }
    }

    /// Settles any deferred sidebar focus for tab `id` after a root listing,
    /// directory listing, plain-folder search, or Git snapshot arrives (or fails).
    pub(super) fn settle_pending_sidebar_focus(
        &mut self,
        id: CardId,
        finished_root: bool,
        listed_directory: Option<&Path>,
        finished_search: bool,
        failed: bool,
    ) -> Task<Message> {
        if self
            .tab(id)
            .and_then(|tab| tab.pending_sidebar_focus.as_ref())
            .is_none()
        {
            return Task::none();
        }
        if !self.can_focus_files_sidebar(id) {
            if let Some(tab) = self.tab_mut(id) {
                tab.pending_sidebar_focus = None;
            }
            return Task::none();
        }
        let Some(tab) = self.tab_mut(id) else {
            return Task::none();
        };
        let Some(pending) = tab.pending_sidebar_focus.as_mut() else {
            return Task::none();
        };
        if finished_root || failed {
            pending.awaiting_refresh = false;
        }
        if finished_search || failed {
            pending.awaiting_search = false;
        }
        if failed {
            pending.pending_directories.clear();
        } else if let Some(directory) = listed_directory
            && let Ok(directory) = RepoPath::parse(directory)
        {
            pending.pending_directories.remove(&directory);
        }
        let key = pending.key.clone();
        let fallback = pending.fallback.clone();
        let settled = !pending.awaiting_refresh
            && !pending.awaiting_search
            && pending.pending_directories.is_empty();
        if !settled {
            return Task::none();
        }
        let target = pending.target.clone();
        let fallback_control = Self::sidebar_fallback_control(tab, &key, &fallback);
        let (chosen, excluded) = match &target {
            SidebarFocusTarget::Appear {
                path,
                excluded_fallback,
            } => {
                let found = tab
                    .sidebar
                    .source_control
                    .as_ref()
                    .and_then(|source| sidebar::file_row_page_for(&tab.navigation, source, path))
                    .map(|page| (path.clone(), page));
                (found, excluded_fallback.as_ref())
            }
            SidebarFocusTarget::AfterDelete {
                deleted,
                candidates,
            } => {
                let next = tab.sidebar.source_control.as_ref().and_then(|source| {
                    candidates.iter().find_map(|candidate| {
                        (candidate != deleted)
                            .then(|| {
                                sidebar::file_row_page_for(&tab.navigation, source, candidate)
                                    .map(|page| (candidate.clone(), page))
                            })
                            .flatten()
                    })
                });
                (next, Some(deleted))
            }
        };
        tab.pending_sidebar_focus = None;
        if let Some((path, page)) = chosen {
            tab.navigation.apply(&SidebarAction::FilesPage {
                key: key.clone(),
                page,
            });
            sidebar::focus_and_reveal_file_row(&key, path, Some(fallback_control))
                .map(cosmic::Action::App)
        } else {
            self.focus_sidebar_opener(id, &key, &fallback, false, excluded)
        }
    }

    /// Clears deferred sidebar focus on all tabs when the user moves focus
    /// somewhere else (tab switch, panel switch, sidebar close, or modal).
    pub(super) fn clear_pending_sidebar_focus(&mut self) {
        for tab in &mut self.tabs {
            tab.pending_sidebar_focus = None;
        }
    }

    /// Puts the edits carried from a renamed file over it, once it has
    /// opened under its new name. Edits that can't go there, because
    /// another file opened first, the file no longer opens as text, or the
    /// reader typed into it already, are kept in a new note instead.
    pub(super) fn apply_carried_text(&mut self, id: CardId) -> Task<Message> {
        let Some(tab) = self.tab_mut(id) else {
            return Task::none();
        };
        let Some((path, _)) = &tab.carried_text else {
            return Task::none();
        };
        // Still on its way.
        if tab.pending_file.is_some() {
            return Task::none();
        }
        if tab.runtime.selected_path() == Some(path.as_path()) {
            // The selected file is still being read (for example, a watcher
            // event arrived during the initial read and queued a re-read).
            if tab.runtime.document_opening() {
                return Task::none();
            }
            let (path, unsaved) = tab.carried_text.take().expect("checked above");
            if tab.runtime.carry_unsaved_text(&path, &unsaved) {
                return Task::none();
            }
            tab.carried_text = Some((path, unsaved));
        }
        self.keep_carried_text(id)
            .map_or_else(Task::none, |opened| self.add(opened, false))
    }

    /// Writes tab `id`'s carried edits to a new untitled note, answering the
    /// note to open, and tells the reader where they went.
    pub(super) fn keep_carried_text(&mut self, id: CardId) -> Option<Opened> {
        let (path, unsaved) = self.tab_mut(id)?.carried_text.take()?;
        let name = path.display().to_string();
        let kept = self
            .untitled_root()
            .ok_or_else(|| "ceditor configuration directory is unavailable".to_owned())
            .and_then(|directory| {
                let note = allocate_untitled_path(&directory)?;
                std::fs::write(&note, &unsaved.text).map_err(|error| error.to_string())?;
                Ok((directory, note))
            });
        match kept {
            Ok((root, note)) => {
                let file = note.file_name().map(PathBuf::from);
                if !self.owns_session {
                    self.notes_created.insert(note);
                }
                self.push_notice(format!(
                    "Your unsaved edits to {name} couldn't be put back while reopening it, so they are kept in the note {}.",
                    file.as_deref().unwrap_or(Path::new("")).display()
                ));
                Some(Opened {
                    root,
                    file,
                    snapshot: None,
                    language: None,
                    symlinks: Vec::new(),
                })
            }
            Err(error) => {
                self.push_notice(format!(
                    "Your unsaved edits to {name} were lost while reopening it: {error}"
                ));
                None
            }
        }
    }

    pub(super) fn file_dialog_view<'a>(
        &'a self,
        dialog: &'a FileOperationDialog,
    ) -> Element<'a, Message> {
        let kind = dialog.kind;
        let delete = matches!(kind, FileOperationKind::Delete { .. });
        let mut content: Vec<Element<'a, Message>> =
            vec![widget::text::title3(kind.title()).into()];
        let place = match kind {
            FileOperationKind::NewFile | FileOperationKind::NewFolder => {
                let folder = if dialog.source.as_os_str().is_empty() {
                    dialog
                        .root
                        .file_name()
                        .map(Path::new)
                        .unwrap_or(&dialog.root)
                } else {
                    &dialog.source
                };
                format!("In {}", folder.display())
            }
            _ => dialog.source.display().to_string(),
        };
        content.push(widget::text::body(place).into());
        let caption = match kind {
            FileOperationKind::Rename { .. } if dialog.unsaved => {
                "Rename in the same folder. Unsaved edits move with it. Existing files are never replaced."
            }
            FileOperationKind::Rename { .. } => {
                "Rename in the same folder. Existing files are never replaced."
            }
            FileOperationKind::Duplicate => {
                "Copies the saved file on disk, not unsaved editor changes. Existing files are never replaced."
            }
            FileOperationKind::NewFile | FileOperationKind::NewFolder => {
                "A name like docs/notes.md creates the folders it names. Existing files are never replaced."
            }
            FileOperationKind::Delete { directory } => match (dialog.permanent, directory) {
                (true, false) => "Delete it permanently instead? This can't be undone.",
                (true, true) => {
                    "Delete it and everything in it permanently instead? This can't be undone."
                }
                (false, false) => "It moves to the trash, where you can restore it.",
                (false, true) => {
                    "It and everything in it move to the trash, where you can restore them."
                }
            },
        };
        content.push(design::caption(caption).into());
        if delete && dialog.unsaved {
            content.push(
                design::caption(
                    "An open tab has unsaved edits to it. They stay in the tab, and you can save them as a new file.",
                )
                .into(),
            );
        }
        if !delete {
            let placeholder = if kind == FileOperationKind::NewFolder
                || kind == (FileOperationKind::Rename { directory: true })
            {
                "Folder name"
            } else {
                "File name"
            };
            let mut name =
                widget::text_input(placeholder, &dialog.name).id(widget::Id::new(NAME_ID));
            if !dialog.busy {
                name = name
                    .on_input(Message::FileNameChanged)
                    .on_submit(|_| Message::SubmitFileOperation);
            }
            content.push(name.into());
        }
        if let Some(error) = &dialog.error {
            content.push(widget::text::body(error).into());
        }
        let label = if dialog.busy {
            "Working…"
        } else {
            match kind {
                FileOperationKind::Rename { .. } => "Rename",
                FileOperationKind::Duplicate => "Duplicate",
                FileOperationKind::NewFile | FileOperationKind::NewFolder => "Create",
                FileOperationKind::Delete { .. } if dialog.permanent => "Delete permanently",
                FileOperationKind::Delete { .. } => "Move to trash",
            }
        };
        let submit = if delete {
            widget::button::destructive(label)
        } else {
            widget::button::suggested(label)
        };
        content.push(
            widget::row::with_children(vec![
                widget::button::standard("Cancel")
                    .id(widget::Id::new(CANCEL_ID))
                    .on_press_maybe((!dialog.busy).then_some(Message::CancelFileOperation))
                    .into(),
                submit
                    .id(widget::Id::new(SUBMIT_ID))
                    .on_press_maybe((!dialog.busy).then_some(Message::SubmitFileOperation))
                    .into(),
            ])
            .spacing(8)
            .into(),
        );
        dialog_overlay(
            dialog_surface(widget::column::with_children(content).spacing(12), 480.0),
            Message::CancelFileOperation,
        )
    }
}
