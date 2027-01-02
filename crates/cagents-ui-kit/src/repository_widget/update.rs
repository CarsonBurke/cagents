use super::*;

/// How many reads in a row are dropped because the file changed meanwhile.
/// The next is shown, and the change it missed reads the file again.
const MAX_DOCUMENT_DISCARDS: u8 = 3;

impl RepositoryRuntime {
    pub fn update(&mut self, action: RepositoryAction) -> Task<RepositoryAction> {
        self.apply_action(action)
    }

    /// A buffer that stopped being Markdown, as a reload or a chosen language
    /// can make it, has no preview to stay in.
    fn leave_absent_preview(&mut self) {
        if self.markdown_mode == MarkdownMode::Preview
            && matches!(&self.document, DocumentState::Editable(document) if !document.has_preview())
        {
            self.set_surface_mode(self.source_surface, MarkdownMode::Edit);
        }
    }

    fn apply_action(&mut self, action: RepositoryAction) -> Task<RepositoryAction> {
        self.clear_resolved_operation_recovery();
        if let Some(authority) = action
            .recovery_authority()
            .filter(|authority| !authority.is_resolved())
        {
            self.editor_recovery = Some(
                match self.editor_recovery.take().filter(|old| !old.is_resolved()) {
                    Some(old) => old.combine(authority.clone()),
                    None => authority.clone(),
                },
            );
        }
        let card = action.card();
        // Another destination replaces an open still waiting on a save.
        if matches!(
            action,
            RepositoryAction::OpenWorkingDiff { .. }
                | RepositoryAction::OpenCommittedFile { .. }
                | RepositoryAction::BackToFiles { .. }
        ) {
            self.deferred_open = None;
        }
        let save_finished = matches!(
            action,
            RepositoryAction::SaveFinished { .. }
                | RepositoryAction::RetainedSaveFinished { .. }
                | RepositoryAction::WorkspaceEditWritten { .. }
        );
        let opens_comparison = matches!(
            action,
            RepositoryAction::OpenWorkingDiff { .. }
                | RepositoryAction::OpenCommittedFile { .. }
                | RepositoryAction::ApplyDiffBasis { .. }
        );
        let over_diff = self.find_open && self.diff_text_visible();
        let task = self.update_inner(action);
        self.leave_absent_preview();
        if opens_comparison {
            // One that was refused leaves nowhere to start for a later one.
            self.opens_at = None;
        }
        if over_diff
            && self.find_open
            && self.editable_surface_visible()
            && self.find_cache.as_ref() != self.wanted_find().as_ref()
        {
            // The search went on in the comparison. Back in the buffer it
            // counts from the caret, which may just have been put on a line.
            self.count_find_from_caret();
        }
        let task = Task::batch([task, self.resume_deferred_open(save_finished)]);
        if let Some(active) = &self.find_replacement
            && !self.replacement_is_current(active)
        {
            active.cancellation.cancel();
        }
        Task::batch([
            task,
            self.find_task(card),
            self.reload_changed_document(card),
            self.sync_preview_find(card),
            self.sync_diff_find(card),
        ])
    }

    /// Searches the rendered preview while Find is open over it. A new
    /// search lands on the first match from the top of the viewport; a step
    /// scrolls to the match it moved to.
    pub(super) fn sync_preview_find(&mut self, card: CardId) -> Task<RepositoryAction> {
        if !self.find_open || !self.preview_surface_visible() {
            return Task::none();
        }
        let DocumentState::Editable(document) = &self.document else {
            return Task::none();
        };
        // The view's own style, so the parsed text's cached spans survive.
        let style =
            crate::design::markdown_settings(&cosmic::theme::active(), self.editor_font_size).style;
        if self.preview_find.sync(
            document.preview_generation,
            &document.markdown_items,
            style,
            &self.find_query,
            self.find_options,
        ) {
            self.preview_find_reveal = preview_find::Reveal::FromView;
        }
        let reveal = std::mem::take(&mut self.preview_find_reveal);
        if self.preview_find.total() == 0 {
            return Task::none();
        }
        match reveal {
            preview_find::Reveal::Nothing => Task::none(),
            preview_find::Reveal::Current => preview_find::scroll_to_current(
                self.preview_scroll_id.clone(),
                self.preview_fence_scroll.clone(),
                self.preview_find_target.clone(),
            ),
            preview_find::Reveal::FromView => {
                let revision = self.preview_find.revision();
                preview_find::first_in_view(
                    self.preview_scroll_id.clone(),
                    self.preview_find_target.clone(),
                )
                .map(move |occurrence| RepositoryAction::PreviewFindAnchored {
                    card,
                    revision,
                    occurrence,
                })
            }
        }
    }

    /// Takes a reader in the source view to the comparison, the only place
    /// that shows discussions.
    fn show_diff_surface(&mut self, card: CardId) -> Task<RepositoryAction> {
        if self.source_surface == SourceSurface::Diff {
            return Task::none();
        }
        self.capture_native_viewport();
        self.set_source_surface(SourceSurface::Diff);
        self.restore_native_viewport();
        Task::batch([
            self.ensure_current_diff(card),
            self.trigger_diff_surface_working_diff(card),
        ])
    }

    pub(super) fn update_inner(&mut self, action: RepositoryAction) -> Task<RepositoryAction> {
        if matches!(
            &action,
            RepositoryAction::Save { .. }
                | RepositoryAction::DiscardEdits { .. }
                | RepositoryAction::StageSelected { .. }
                | RepositoryAction::StageHunk { .. }
                | RepositoryAction::StageLines { .. }
                | RepositoryAction::RevertLines { .. }
                | RepositoryAction::RevertHunk { .. }
                | RepositoryAction::ApplySourceSurface { .. }
                | RepositoryAction::ApplyMarkdownMode { .. }
                | RepositoryAction::ApplyDiffMode { .. }
                | RepositoryAction::ToggleDiffWrap { .. }
                | RepositoryAction::SetDiffIgnoreWhitespace { .. }
                | RepositoryAction::ApplyDiffBasis { .. }
                | RepositoryAction::SelectCommittedBasis { .. }
                | RepositoryAction::OpenExternal { .. }
                | RepositoryAction::OpenInSystemApp { .. }
                | RepositoryAction::CopyImage { .. }
        ) && std::mem::take(&mut self.toolbar_overflow_open)
        {
            // The control that was pressed goes with the overflow. An action
            // that moves the keyboard itself comes after, so it has it.
            return Task::batch([
                crate::ui_controls::return_focus(toolbar_overflow_id(action.card())),
                self.update_inner(action),
            ]);
        }
        match action {
            RepositoryAction::RefreshFiles { card } => self.initial_load(card),
            RepositoryAction::ListDirectory { card, path } => self.list_directory(card, path),
            RepositoryAction::SearchDirectory { card, query } => self.search_directory(card, query),
            RepositoryAction::DirectoryListed { identity, result } => {
                if identity.generation != self.file_list_generation {
                    return Task::none();
                }
                let FileListState::Ready(files) = &mut self.files else {
                    return Task::none();
                };
                let Ok(entries) = result else {
                    return Task::none();
                };
                let prefix = &identity.path;
                let kept_dirs: std::collections::HashSet<&Path> = entries
                    .iter()
                    .filter(|entry| entry.directory)
                    .map(|entry| entry.path.as_path())
                    .collect();
                files.retain(|file| {
                    let Ok(relative) = file.path.strip_prefix(prefix) else {
                        return true;
                    };
                    if relative.as_os_str().is_empty() {
                        return true;
                    }
                    // Replace direct children of `prefix` with `entries`, while
                    // preserving already-listed descendants under surviving
                    // child folders so out-of-order nested listings never wipe
                    // deeper entries.
                    let mut components = relative.components();
                    let Some(first) = components.next() else {
                        return false;
                    };
                    if components.next().is_none() {
                        return false;
                    }
                    kept_dirs.contains(prefix.join(first.as_os_str()).as_path())
                });
                files.extend(entries);
                files.sort_by(|left, right| left.path.cmp(&right.path));
                Task::none()
            }
            RepositoryAction::NewTerminal { .. }
            | RepositoryAction::AskAboutLines { .. }
            | RepositoryAction::OpenInDeviceFiles { .. }
            | RepositoryAction::OpenInSystemApp { .. }
            | RepositoryAction::CopyImage { .. }
            | RepositoryAction::DirectorySearchLoaded { .. } => Task::none(),
            RepositoryAction::Clipboard { card, op } => {
                self.language.context_menu_at = None;
                self.clipboard(card, op)
            }
            RepositoryAction::ClipboardPasteRead { identity, text } => {
                if !self.accepts_selected(&identity) {
                    return Task::none();
                }
                self.update_inner(RepositoryAction::EditorAction {
                    card: identity.card,
                    action: text_editor::Action::Edit(text_editor::Edit::Paste(text)),
                })
            }
            RepositoryAction::StageSelected { .. }
            | RepositoryAction::StageHunk { .. }
            | RepositoryAction::ResolveConflict { .. }
            | RepositoryAction::StageLines { .. }
            | RepositoryAction::LinesRefused { .. } => Task::none(),
            RepositoryAction::KeepLines {
                card,
                revision,
                conflict,
                keep,
            } => self.keep_lines(card, revision, conflict, keep),
            RepositoryAction::EditConflicts { card } => self.edit_conflicts(card),
            RepositoryAction::RevertLines { card, lines } => self.revert_lines(card, &lines),
            RepositoryAction::RevertHunk { card, hunk } => self.revert_hunk(card, &hunk),
            RepositoryAction::FileListUnchanged { identity } => {
                if !self.accepts_file_list(&identity) || identity.path != Path::new(".") {
                    return Task::none();
                }
                self.file_list_loading = false;
                self.file_list_started = None;
                self.background_file_refresh = false;
                if std::mem::take(&mut self.file_list_refresh_queued) {
                    return self.initial_load(identity.card);
                }
                // Nothing in the worktree moved, so nothing here moves
                // either: no rebuild, no assignment to `files`, no repaint.
                // A comparison that could not be named again last time, for
                // a save or a choice in progress, gets another chance.
                self.recheck_change(identity.card)
            }
            RepositoryAction::FilesLoaded { identity, result } => {
                if !self.accepts_file_list(&identity) || identity.path != Path::new(".") {
                    return Task::none();
                }
                self.file_list_loading = false;
                self.file_list_started = None;
                if std::mem::take(&mut self.file_list_refresh_queued) {
                    // A save or mutation happened after this read started.
                    // Discard its status and perform one authoritative follow-up.
                    return self.initial_load(identity.card);
                }
                // Committed only now: a digest recorded for a list this card
                // never installed would make the next refresh believe the
                // worktree it describes is already on screen.
                let deposited = self
                    .file_list_deposit
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone()
                    .filter(|deposit| deposit.generation == identity.generation);
                self.file_list_digest = deposited.as_ref().map(|deposit| deposit.digest);
                let head_moved = match deposited {
                    Some(deposit) => self
                        .list_head
                        .replace(deposit.head.clone())
                        .is_some_and(|previous| previous != deposit.head),
                    None => false,
                };
                let result = result.map(|files| self.merge_directory_listing(files));
                let changed = match (&result, &self.selected) {
                    (Ok(after), Some(selected)) => {
                        // A successful save already updates this snapshot.
                        // Comparing the older list would discard its current
                        // native diff after every first autosave.
                        after
                            .iter()
                            .find(|file| file.path == selected.path)
                            .map_or(selected.changed(), |file| status_moved(file, selected))
                    }
                    _ => false,
                };
                // A moved `HEAD` changes what the staged comparison is taken
                // against even when the file's own status reads the same, and
                // whichever read sees the move first is the only one that
                // will.
                let background_changed =
                    (std::mem::take(&mut self.background_file_refresh) && changed) || head_moved;
                if background_changed {
                    // The rows being read stay until Git's replace them.
                    self.retain_displayed_diff();
                    self.drop_mutable_diffs();
                }
                let refresh_selected =
                    (self.mutation_refresh_pending || background_changed || self.search_due())
                        && result.is_ok();
                self.files = result.map_or_else(FileListState::Failed, FileListState::Ready);
                let rebase = self.refresh_head_basis(identity.card);
                let relist = Task::batch([self.relist_expanded_directories(identity.card), rebase]);
                if refresh_selected {
                    self.mutation_refresh_pending = false;
                    Task::batch([relist, self.refresh_selected_status(identity.card)])
                } else {
                    relist
                }
            }
            RepositoryAction::OpenFile { .. }
            | RepositoryAction::OpenFileFromBrowser { .. }
            | RepositoryAction::OpenMatch { .. }
                if self.blocks_navigation()
                    && !matches!(
                        &action,
                        RepositoryAction::OpenMatch { path, .. } if self.has_open_file(path)
                    ) =>
            {
                self.defer_open(action)
            }
            RepositoryAction::OpenFile { card, path } => {
                self.deferred_open = None;
                self.open_file(card, path)
            }
            RepositoryAction::OpenFileFromBrowser { card, path } => {
                self.deferred_open = None;
                let path = path.as_path().to_path_buf();
                let file = self.file(&path).cloned().unwrap_or(RepositoryFile {
                    path,
                    ..RepositoryFile::default()
                });
                if file.directory {
                    return Task::none();
                }
                self.open_file_entry(card, file)
            }
            RepositoryAction::DocumentReloaded { identity, result } => {
                self.update_inner(RepositoryAction::FileLoadedAt { identity, result })
            }
            RepositoryAction::RetryDocumentWatch { .. } => {
                self.end_document_rest();
                self.document_reload_pending = self.document_watch.is_some();
                Task::none()
            }
            RepositoryAction::DocumentChanged { card: _, watch } => {
                if self
                    .document_watch
                    .as_ref()
                    .is_some_and(|current| current.id() == watch)
                {
                    self.document_reload_pending = true;
                }
                Task::none()
            }
            RepositoryAction::FileLoadedAt {
                mut identity,
                result,
            } => {
                let result = result.map(|read| *read);
                if !self.accepts_selected(&identity) {
                    return Task::none();
                }
                self.document_read_ends(result.is_ok());
                if self.document_read_outrun {
                    self.document_reload_pending = true;
                    return Task::none();
                }
                let watched = result.as_ref().ok().and_then(|read| read.watch_revision);
                if let (Some(revision), Some(watch)) = (watched, &self.document_watch)
                    && revision != watch.revision()
                {
                    // A device answers with one version of the file, and one
                    // that keeps being written may have moved on every time.
                    if !self.host.is_local() {
                        self.document_reload_pending = true;
                    } else if self.document_discards < MAX_DOCUMENT_DISCARDS {
                        self.document_discards += 1;
                        self.document_reload_pending = true;
                        return Task::none();
                    }
                }
                self.document_discards = 0;
                // A device that can't be watched is still read in the
                // background, to learn what a conflicting save found.
                let background = (self.document_watch.is_some() || !self.host.is_local())
                    && !matches!(self.document, DocumentState::Loading { .. });
                // The link went down under the read, which says nothing of
                // the file. The watch reads it once the device answers again.
                let mut line = None;
                let mut conflict_open = None;
                if let Some(watch) = &self.document_watch {
                    match &result {
                        Ok(_) => watch.arrived(),
                        Err(FileIoError::DeviceLost(_)) if watch.error().is_none() => {
                            watch.missed();
                            if background {
                                return Task::none();
                            }
                            // An open has nothing to show meanwhile and says
                            // so. Its line waits for the read that follows.
                            line = self.pending_line.clone();
                            conflict_open = self.pending_conflict_open.clone();
                        }
                        Err(_) => {}
                    }
                }
                // A save's events are reconciled against its final disk hash.
                if background && (self.is_saving() || self.has_editor_recovery()) {
                    self.document_reload_pending = true;
                    return Task::none();
                }
                let mut device_revision = None;
                let mut local_revision = None;
                let mut executable = 0;
                let mut unsaved = None;
                let mut outside = None;
                let mut editorconfig = crate::editor_indent::EditorConfig::default();
                let result = match result {
                    Ok(read) if read.worktree() == identity.worktree => {
                        local_revision = read.local_revision;
                        executable = read.executable;
                        unsaved = read.unsaved.clone();
                        outside = read.outside.clone();
                        editorconfig = read.editorconfig;
                        let (origin, result) = read.into_parts();
                        if let crate::editor::ReadOrigin::Device { revision } = origin {
                            device_revision = revision;
                        }
                        if let crate::editor::ReadOrigin::Local(root) = origin
                            && !self.set_original_editor_root(root)
                        {
                            Err(FileIoError::Io(
                                "The file read belongs to another physical root; reopen the pane"
                                    .into(),
                            ))
                        } else {
                            result
                        }
                    }
                    Ok(_) => Err(FileIoError::Io(
                        "The file read belongs to another worktree".into(),
                    )),
                    Err(error) => Err(error),
                };
                // Nothing of the file was shown before, also where an earlier
                // read of it failed.
                let opening = matches!(
                    self.document,
                    DocumentState::Loading { predecessor: None } | DocumentState::Failed { .. }
                );
                // This pane was opened for one file, not to browse its
                // directory, so a link out of that directory is followed the
                // way any editor follows one: the pane is the target's.
                if opening
                    && self.directory_only
                    && self.descriptor.selected_file.as_ref() == Some(&identity.path)
                    && let Some(target) = outside
                    && let Some((directory, name)) = target.parent().zip(target.file_name())
                {
                    let fragment = self.pending_fragment.take();
                    let view = RepositoryView {
                        repository: directory.to_path_buf(),
                        worktree: directory.to_path_buf(),
                        selected_file: Some(name.into()),
                        ..self.descriptor.clone()
                    };
                    let load = self.retarget_file(identity.card, view);
                    let shown = fragment.map_or_else(Task::none, |fragment| {
                        self.preview_fragment(identity.card, &fragment)
                    });
                    return Task::batch([load, shown]);
                }
                // A file that went away, or that its device can't read, before
                // its edits were saved: they are shown as they would be had
                // that happened while they were open.
                let problem = match &result {
                    _ if !opening || unsaved.is_none() => None,
                    Err(FileIoError::Missing(_)) => Some(DiskProblem::Deleted),
                    Err(error @ FileIoError::Device(_)) => Some(DiskProblem::Unreadable {
                        cause: error.to_string(),
                    }),
                    _ => None,
                };
                let result = if problem.is_some() {
                    Ok(LoadedFile {
                        source: identity.path.clone(),
                        content: FileContent::Editable {
                            text: String::new(),
                            content_hash: blake3::hash(b""),
                            markdown: language::markdown_by_name(&identity.path).unwrap_or(false),
                        },
                    })
                } else {
                    result
                };
                // A refused noneditable replacement does not attest the old
                // retained buffer merely because its read succeeded.
                let attested = result.is_ok() && !self.rejects_reload_replacement(&result);
                if !matches!(
                    &result,
                    Ok(LoadedFile {
                        content: FileContent::Editable { .. },
                        ..
                    })
                ) {
                    self.file_histories.invalidate(&identity.path);
                }
                if background {
                    let comparing = self.current_disk_comparison().is_some();
                    // The file moved and a link to its new place was left
                    // where it was: the buffer goes with it, and is saved
                    // there. A clean buffer opens it afresh below.
                    let moved = match (&self.document, &result) {
                        (
                            DocumentState::Editable(document),
                            Ok(LoadedFile {
                                source,
                                content: FileContent::Editable { .. },
                            }),
                        ) if (document.dirty || document.disk_problem.is_some())
                            && document.source == document.path
                            && *source != document.source =>
                        {
                            Some(source.clone())
                        }
                        _ => None,
                    };
                    if let Some(source) = moved {
                        self.push_lsp_close_notification();
                        if let DocumentState::Editable(document) = &mut self.document {
                            document.source = source;
                        }
                        self.push_lsp_open(&identity.worktree);
                    }
                    if let DocumentState::Editable(document) = &mut self.document {
                        if matches!(
                            &result,
                            Ok(LoadedFile { source, content: FileContent::Editable { .. } })
                                if *source == document.source
                        ) {
                            document.executable = executable;
                            document.left_link = false;
                        }
                        let unchanged = matches!(&result, Ok(LoadedFile { source, content: FileContent::Editable { content_hash, .. } })
                            if *content_hash == document.disk_hash && *source == document.source
                                && device_revision == document.device_revision);
                        if unchanged {
                            // The validated original-root read may recover a
                            // failed explicit Reload without replacing its
                            // retained buffer or clearing a newer Save error.
                            self.original_read_attested = attested;
                            document.clear_document_watch_error();
                            return Task::none();
                        }
                        // A missing or refused symlink target is classified
                        // as read-only rather than an I/O error. It still
                        // cannot replace the last readable editor buffer.
                        let unavailable = result.is_err()
                            || matches!(
                                &result,
                                Ok(LoadedFile {
                                    content: FileContent::ReadOnly(ReadOnlyReason::Symlink { .. }),
                                    ..
                                })
                            );
                        let held = document.dirty
                            || !document.device_unconfirmed.is_empty()
                            || document.durability_warning().is_some()
                            || (document.error.is_some() && !document.error_from_document_watch);
                        // Still the same file and still text, so the buffer
                        // can take the new contents as an edit of its own.
                        let in_place = matches!(&result, Ok(LoadedFile { source, content: FileContent::Editable { .. } }) if *source == document.source);
                        if in_place && !held {
                            let Ok(LoadedFile {
                                content:
                                    FileContent::Editable {
                                        text, content_hash, ..
                                    },
                                ..
                            }) = result
                            else {
                                unreachable!("an in-place reload reads editable text");
                            };
                            self.original_read_attested = attested;
                            // A change on disk is not a foreground navigation,
                            // and must not take the keyboard.
                            self.pending_editor_focus = None;
                            document.device_revision = device_revision;
                            return self.reload_in_place(identity.card, text, content_hash);
                        }
                        // Text whose file went away or stopped being text is
                        // nowhere else, so nothing but text replaces it.
                        if unavailable || held || document.disk_problem.is_some() {
                            if let Ok(LoadedFile {
                                content: FileContent::Editable { content_hash, .. },
                                ..
                            }) = &result
                                && in_place
                                && document.disk_version.as_ref().is_some_and(|version| {
                                    version.disk_hash == *content_hash
                                        && version.device_revision == device_revision
                                })
                            {
                                // Already the version the reader is deciding
                                // about.
                                return Task::none();
                            }
                            match result {
                                Ok(LoadedFile {
                                    content:
                                        FileContent::Editable {
                                            text, content_hash, ..
                                        },
                                    ..
                                }) if in_place => {
                                    document.observe_disk(text, content_hash, device_revision)
                                }
                                result => {
                                    let problem = DiskProblem::of(document, result);
                                    if document.left_link
                                        && problem == (DiskProblem::Relinked { opens: false })
                                    {
                                        return Task::none();
                                    }
                                    document.note_disk_problem(problem);
                                }
                            }
                            // A read of the buffer's own file through the
                            // original root attests it again after a Reload
                            // that couldn't.
                            if in_place {
                                self.original_read_attested = attested;
                            }
                            // An open comparison follows the file it compares
                            // against, or closes once there is none.
                            if comparing {
                                return self.compare_with_disk(identity.card);
                            }
                            self.disk_comparison = None;
                            return Task::none();
                        }
                    }
                    // A new buffer must not share revision-zero jobs or find
                    // caches with the old document, even at the same path.
                    identity = self.next_identity(identity.card, identity.path.clone());
                    self.capture_native_viewport();
                    if let Some(navigation) = self.navigation()
                        && let Some(editor) = navigation.editor
                    {
                        self.pending_editor_navigation = Some((identity.path.clone(), editor));
                    }
                    self.push_lsp_close_notification();
                    self.dismiss_editor_results();
                    self.drop_mutable_diffs();
                }
                let card = identity.card;
                // A Reload the buffer on screen takes as an edit: the read is
                // now the version on disk its device saves are held against.
                let kept = matches!(&self.document, DocumentState::Loading { predecessor: Some(document) }
                    if matches!(&result, Ok(LoadedFile { source, content: FileContent::Editable { .. } })
                        if *source == document.source));
                // Where the reader was in unsaved text is no place in the
                // file's own, and is gone to once that text is back. A place
                // asked for since comes before it.
                let place = self.pending_editor_navigation.clone().filter(|_| {
                    unsaved.is_some() && self.pending_line.is_none() && self.pending_match.is_none()
                });
                let task = self.update_inner(RepositoryAction::FileLoaded { identity, result });
                if matches!(self.document, DocumentState::Failed { .. }) {
                    self.pending_line = line;
                    self.pending_conflict_open = conflict_open;
                }
                self.original_read_attested = attested;
                if attested && let DocumentState::Editable(document) = &mut self.document {
                    document.device_revision = device_revision;
                    if kept {
                        document.settle_unconfirmed(device_revision);
                    }
                    document.local_history_revision = local_revision;
                    document.executable = executable;
                    document.set_editorconfig(editorconfig);
                    if opening
                        && let Some(retained) = self
                            .file_histories
                            .take(&document.path, &document.disk_revision())
                        && retained.line_layout == document.history_line_layout()
                    {
                        document.history = retained.history;
                        document.saved_history_revision = document.history.revision();
                        document.file_basis = retained.file_basis;
                    }
                    if opening && let Some(unsaved) = unsaved {
                        let edits = document.recover_unsaved(unsaved);
                        if let Some(problem) = problem {
                            document.note_disk_problem(problem);
                        }
                        self.push_lsp_edits(edits);
                        self.refresh_find_matches();
                        self.pending_editor_navigation = place;
                        if self.apply_pending_editor_navigation()
                            && let DocumentState::Editable(document) = &mut self.document
                        {
                            document
                                .content
                                .restore_scroll_position(self.viewports.editor);
                        }
                    }
                }
                if background {
                    // Restoring the caret is not a foreground navigation.
                    self.pending_editor_focus = None;
                    self.refresh_find_matches();
                    Task::batch([task, self.diagram_task(card)])
                } else {
                    task
                }
            }
            RepositoryAction::FileLoaded { identity, result } => {
                if !self.accepts_selected(&identity) {
                    return Task::none();
                }
                match &result {
                    Ok(_) => crate::ui_trace::arrived("file shown"),
                    Err(_) => crate::ui_trace::forget("file shown"),
                }
                if let Some(input) = self.reload_input.take() {
                    self.last_editor_input = input;
                }
                self.original_read_attested = false;
                if self.rejects_reload_replacement(&result) {
                    let DocumentState::Loading { predecessor } = &mut self.document else {
                        unreachable!("only a retained reload rejects its replacement");
                    };
                    let mut document = predecessor
                        .take()
                        .expect("the rejected reload retains its buffer");
                    // The read the reader asked for is newer than any earlier
                    // failure, and says the same as the watch would, which
                    // clears it once the file is back.
                    document.error = None;
                    let problem = DiskProblem::of(&document, result);
                    document.note_disk_problem(problem);
                    self.document = DocumentState::Editable(document);
                    // A location requested for the rejected disk read must not
                    // move the retained buffer's original caret or selection.
                    self.pending_editor_navigation = None;
                    self.pending_line = None;
                    self.pending_conflict_open = None;
                    self.pending_match = None;
                    // The accepted read can finish while another surface or
                    // dialog owns the keyboard. Let the shell restore focus
                    // only when this editor is mounted and owns input again.
                    self.pending_editor_focus = Some(identity.clone());
                    self.pending_fragment = None;
                    self.push_lsp_open(&identity.worktree);
                    self.refresh_find_matches();
                    // The kept comparison is asked for again, as on any
                    // landing.
                    return Task::batch([
                        self.restore_visible_scroll(),
                        self.ensure_current_diff(identity.card),
                    ]);
                }
                // A Reload of the buffer it kept on screen takes the file's
                // text as an edit of that buffer, as a change on disk is
                // taken: the caret, selection and view stay on their text,
                // and Undo brings the reader's own text back.
                if let DocumentState::Loading { predecessor } = &mut self.document
                    && let Some(document) = predecessor.take_if(|document| {
                        matches!(&result, Ok(LoadedFile {
                            source,
                            content: FileContent::Editable { .. },
                        }) if *source == document.source)
                    })
                {
                    let Ok(LoadedFile {
                        content:
                            FileContent::Editable {
                                text, content_hash, ..
                            },
                        ..
                    }) = result
                    else {
                        unreachable!("only an editable read of the same file reloads in place");
                    };
                    let mut document = document;
                    document.error = None;
                    document.error_from_document_watch = false;
                    // The protocol was closed for the read; it reopens on
                    // the reloaded text, so the edits themselves go unsaid.
                    let reload_edits = document.reload_from_disk(text, content_hash);
                    self.document = DocumentState::Editable(document);
                    self.pending_editor_focus = Some(identity.clone());
                    self.push_lsp_open(&identity.worktree);
                    for edit in reload_edits {
                        self.record_buffer_edit(edit);
                    }
                    self.dismiss_editor_results();
                    self.refresh_find_matches();
                    // The buffer already shows its place; a place asked for
                    // during the read, such as a visit from history, moves it.
                    if self.apply_pending_editor_navigation()
                        && let DocumentState::Editable(document) = &mut self.document
                    {
                        document
                            .content
                            .restore_scroll_position(self.viewports.editor);
                    }
                    let pending_conflict = self
                        .pending_conflict_open
                        .take()
                        .filter(|path| *path == identity.path);
                    let line = match self.pending_line.take() {
                        Some((path, line, column)) if path == identity.path => {
                            self.set_surface_mode(SourceSurface::Editor, MarkdownMode::Edit);
                            self.place_on_line(identity.card, line, column)
                        }
                        _ => None,
                    };
                    let line = line
                        .or_else(|| self.land_pending_match(identity.card))
                        .or_else(|| {
                            (pending_conflict.is_some() && self.pending_fragment.is_none())
                                .then(|| self.land_pending_conflict(identity.card))
                                .flatten()
                        });
                    let fragment = self
                        .pending_fragment
                        .take()
                        .map_or_else(Task::none, |fragment| {
                            self.show_fragment(identity.card, &fragment)
                        });
                    // The open asked Git again for the comparison it kept on
                    // screen, as the reader asked for a fresh read.
                    return Task::batch([
                        line.unwrap_or_else(Task::none),
                        self.restore_visible_scroll(),
                        self.ensure_current_diff(identity.card),
                        self.markdown_task(identity.card),
                        self.diagram_task(identity.card),
                        fragment,
                    ]);
                }
                // A kept buffer this read does not continue goes the way any
                // replaced buffer goes; nothing typed into it is waiting.
                if matches!(
                    self.document,
                    DocumentState::Loading {
                        predecessor: Some(_)
                    }
                ) {
                    self.pending_diff_source = None;
                    self.pending_reviewed_line = None;
                    self.clear_find();
                    // Nor is the comparison it kept on screen this file's.
                    self.stale_diff = None;
                }
                // Captured coordinates belong to the old buffer, even when
                // both documents have revision zero. Keep an active scope so
                // Find reports its existing stale-selection refusal until the
                // user deliberately captures a range in the replacement.
                self.find_selection_revision = None;
                self.find_selection_candidate = None;
                // Fresh navigation needs the same loading-to-editor handoff
                // as a restored caret. Background reads clear this request
                // before returning to the shell; they never claim input.
                let loaded_focus = (matches!(self.document, DocumentState::Loading { .. })
                    || self.restores_editor_navigation(&identity))
                .then(|| identity.clone());
                // The file the buffer this read replaces came from, when its
                // content read as Markdown. A fresh read of the same file
                // holds on to that the way an edit would.
                let read_as_markdown = match &self.document {
                    DocumentState::Editable(document)
                    | DocumentState::Loading {
                        predecessor: Some(document),
                    } if document.markdown
                        && matches!(document.language, LanguageSource::Content { .. }) =>
                    {
                        Some(document.source.clone())
                    }
                    _ => None,
                };
                self.document = match result {
                    Ok(LoadedFile {
                        source,
                        content:
                            FileContent::Editable {
                                text,
                                content_hash,
                                markdown,
                            },
                    }) => {
                        let mut document = EditorDocument::new(
                            identity.path,
                            source,
                            text,
                            content_hash,
                            markdown,
                        );
                        if let Some(language) = self.language_choice(&document.source) {
                            document.choose_language(Some(language));
                        } else if read_as_markdown.as_ref() == Some(&document.source) {
                            document.hold_markdown();
                        }
                        DocumentState::Editable(document)
                    }
                    Ok(LoadedFile {
                        source,
                        content:
                            FileContent::Image {
                                width,
                                height,
                                file_bytes,
                                has_transparency,
                                tiles,
                            },
                    }) => {
                        let zoom = match &self.document {
                            DocumentState::Image {
                                source: existing,
                                zoom,
                                ..
                            } if existing == &source => *zoom,
                            _ => crate::editor::ImageZoom::default_for(width, height),
                        };
                        DocumentState::Image {
                            source,
                            image: crate::image_surface::TiledImage::from_tiles(
                                width,
                                height,
                                has_transparency,
                                tiles,
                            ),
                            file_bytes,
                            zoom,
                        }
                    }
                    Ok(LoadedFile {
                        source,
                        content: FileContent::Pdf { pages, page, copy },
                    }) => DocumentState::Pdf {
                        handle: iced::widget::image::Handle::from_rgba(
                            page.width,
                            page.height,
                            page.rgba,
                        ),
                        width: page.width,
                        height: page.height,
                        points_wide: page.points_wide,
                        page: page.index,
                        // A freshly opened document is drawn at the pane's
                        // width, which is the zoom the load rendered it for.
                        zoom: crate::editor::PdfZoom::default(),
                        // The tone the load baked into these pixels, not the
                        // theme as it is now: the two differ when the reader
                        // changed their shell while the document rendered.
                        tone: self.document_tone,
                        // The same absolute path the load resolved, or the
                        // copy of a device's document, because every later
                        // page is read from the file again.
                        path: copy.unwrap_or_else(|| identity.worktree.join(&source)),
                        source,
                        pages,
                        rendering: None,
                        message: None,
                        // A freshly opened document follows the theme until
                        // the reader says otherwise.
                        chosen_tone: None,
                    },
                    // The notice is about the file that was classified: for
                    // a refused link the link that failed, which in a chain
                    // is not the row, and otherwise the file the row led to.
                    Ok(LoadedFile {
                        source,
                        content: FileContent::ReadOnly(reason),
                    }) => DocumentState::ReadOnly {
                        path: source,
                        reason,
                    },
                    Err(error) => {
                        let path = identity.worktree.join(&identity.path);
                        let message = local_file_error_detail(&path, &error);
                        DocumentState::Failed { path, message }
                    }
                };
                if matches!(self.document, DocumentState::Editable(_)) {
                    self.pending_editor_focus = loaded_focus;
                    self.apply_pending_editor_navigation();
                    if let DocumentState::Editable(document) = &mut self.document {
                        document
                            .content
                            .restore_scroll_position(self.viewports.editor);
                    }
                }
                let pending_conflict = self.pending_conflict_open.take().filter(|path| {
                    self.selected
                        .as_ref()
                        .is_some_and(|file| file.path == *path)
                });
                let mut line_task = Task::none();
                let mut landed_explicit = false;
                if let Some((path, line, column)) = self.pending_line.take()
                    && self.selected.as_ref().is_some_and(|file| file.path == path)
                    && matches!(self.document, DocumentState::Editable(_))
                {
                    // The reader asked for a line of the source, which a
                    // Markdown preview or a diff doesn't show. Nothing is
                    // mounted yet, so there is no viewport for the mode
                    // actions to capture or align: the surface is simply
                    // chosen, and the restore below shows it.
                    self.set_surface_mode(SourceSurface::Editor, MarkdownMode::Edit);
                    line_task = self
                        .place_on_line(identity.card, line, column)
                        .unwrap_or_else(Task::none);
                    landed_explicit = true;
                }
                if let Some(task) = self.land_pending_match(identity.card) {
                    line_task = task;
                    landed_explicit = true;
                }
                if !landed_explicit
                    && pending_conflict.is_some()
                    && self.pending_fragment.is_none()
                    && let Some(task) = self.land_pending_conflict(identity.card)
                {
                    line_task = task;
                }
                self.refresh_find_matches();
                // A read-only or unreadable file is not a document a language
                // server can serve, and `push_lsp_open` reports nothing for
                // either of them.
                self.push_lsp_open(&identity.worktree);
                // A theme change while the document was rendering had no page
                // to re-render, so the page reconciles with the shell as it is
                // now. Nothing to reconcile renders nothing.
                let retone = self.retone_document(identity.card, &cosmic::theme::active());
                // The row may already have asked Git about itself, which for a
                // symbolic link is the link. The buffer is the target, so that
                // comparison is discarded and read again from the target.
                if self.followed_source().is_some() {
                    self.drop_mutable_diffs();
                }
                // The comparison the shown buffer reads: Diff's rows, or the
                // index baseline Edit marks the uncommitted lines against.
                let reload = self.ensure_current_diff(identity.card);
                let fragment = self
                    .pending_fragment
                    .take()
                    .map_or_else(Task::none, |fragment| {
                        self.show_fragment(identity.card, &fragment)
                    });
                let preview = self
                    .trail
                    .opening_preview
                    .take()
                    .map_or_else(Task::none, |scroll| self.preview_at(identity.card, scroll));
                Task::batch([
                    retone,
                    self.restore_visible_scroll(),
                    reload,
                    fragment,
                    preview,
                    line_task,
                ])
            }
            RepositoryAction::PdfTone { card, tone } => {
                let DocumentState::Pdf {
                    page,
                    zoom,
                    chosen_tone,
                    ..
                } = &mut self.document
                else {
                    return Task::none();
                };
                *chosen_tone = Some(tone);
                let (page, zoom) = (*page, *zoom);
                self.update(RepositoryAction::PdfPage {
                    card,
                    page,
                    tone,
                    zoom,
                })
            }
            RepositoryAction::PdfZoom { card, zoom } => {
                let DocumentState::Pdf { page, tone, .. } = &self.document else {
                    return Task::none();
                };
                let (page, tone) = (*page, *tone);
                self.update(RepositoryAction::PdfPage {
                    card,
                    page,
                    tone,
                    zoom,
                })
            }
            RepositoryAction::ImageZoom { card: _, zoom } => {
                if let DocumentState::Image { zoom: current, .. } = &mut self.document {
                    *current = zoom;
                }
                Task::none()
            }
            RepositoryAction::PdfPage {
                card,
                page,
                tone,
                zoom,
            } => {
                let DocumentState::Pdf {
                    path,
                    pages,
                    page: current,
                    tone: current_tone,
                    zoom: current_zoom,
                    rendering,
                    message,
                    ..
                } = &mut self.document
                else {
                    return Task::none();
                };
                if page >= *pages {
                    return Task::none();
                }
                let wanted = PdfView { page, tone, zoom };
                // What is drawn right now, which is what the display fields
                // hold whenever no render is in flight.
                let drawn = PdfView {
                    page: *current,
                    tone: *current_tone,
                    zoom: *current_zoom,
                };
                if wanted == drawn && rendering.is_none() {
                    return Task::none();
                }
                // The page, tone and zoom move now so the controls reflect
                // where the reader is going, while the image keeps showing the
                // page they can still read until its replacement arrives.
                *current = page;
                *current_tone = tone;
                *current_zoom = zoom;
                *message = None;
                if let Some(active) = rendering {
                    // A render is already running. Starting a second one would
                    // reparse the document and rasterize a page nobody will
                    // see, so this turn waits, and replaces whichever turn was
                    // waiting before it. Asking again for what is already
                    // being rendered queues nothing.
                    active.pending = (active.requested != wanted).then_some(wanted);
                    return Task::none();
                }
                self.pdf_request = self.pdf_request.wrapping_add(1);
                let request = self.pdf_request;
                let path = path.clone();
                *rendering = Some(PdfRender {
                    request,
                    requested: wanted,
                    drawn,
                    pending: None,
                });
                pdf_page_task(card, path, wanted, request)
            }
            RepositoryAction::PdfPageRendered {
                card,
                request,
                result,
            } => {
                // Read before the document is borrowed, because the intent
                // lives beside it rather than in it.
                let intended = self.document_tone;
                let DocumentState::Pdf {
                    source: _,
                    path,
                    pages,
                    page,
                    tone,
                    zoom,
                    handle,
                    width,
                    height,
                    points_wide,
                    rendering,
                    message,
                    chosen_tone,
                } = &mut self.document
                else {
                    return Task::none();
                };
                // One fence: a page the reader has already turned away from
                // must not replace the one they are looking at now.
                let Some(active) = rendering.take_if(|active| active.request == request) else {
                    return Task::none();
                };
                // What the next render, if the reader queued one, will have to
                // put back should it fail.
                let drawn = match result {
                    Ok(rendered) => {
                        // The child re-read the file, so its page count is
                        // newer than the one the open reported and the counter
                        // follows it rather than a count from before.
                        *pages = rendered.pages;
                        let raster = rendered.page;
                        *width = raster.width;
                        *height = raster.height;
                        // A page's printed width can differ from the last
                        // one's, because a document may mix page sizes, and
                        // every zoom step is a fraction of it.
                        *points_wide = raster.points_wide;
                        *handle = iced::widget::image::Handle::from_rgba(
                            raster.width,
                            raster.height,
                            raster.rgba,
                        );
                        PdfView {
                            // The index the child rendered, not the one it was
                            // asked for, because the drawn page is what the
                            // counter has to name.
                            page: raster.index,
                            ..active.requested
                        }
                    }
                    Err(reason) => {
                        // The previously rendered page stays on screen, so
                        // everything that describes it goes back too: a
                        // counter, a tooltip, a tone toggle or a zoom control
                        // naming a page nobody drew would also make the next
                        // turn skip one. The message is only worth showing
                        // while the reader is still on the page it is about; a
                        // turn they have already made replaces it.
                        if active.pending.is_none() {
                            *message = Some(reason);
                        }
                        active.drawn
                    }
                };
                // A theme change and the raster it invalidates do not arrive
                // in a defined order, so a page can land rendered for the
                // theme that was on its way out. Comparing what was drawn
                // against the tone the application last asked for converges
                // without assuming either order, and without consulting a
                // global whose own update is a separate command.
                let pending = active.pending.or_else(|| {
                    (chosen_tone.is_none() && drawn.tone != intended)
                        .then_some(PdfView {
                            tone: intended,
                            ..drawn
                        })
                        // It just failed, and would again without end.
                        .filter(|next| *next != active.requested)
                });
                let Some(next) = pending else {
                    (*page, *tone, *zoom) = (drawn.page, drawn.tone, drawn.zoom);
                    return Task::none();
                };
                self.pdf_request = self.pdf_request.wrapping_add(1);
                let request = self.pdf_request;
                let path = path.clone();
                *rendering = Some(PdfRender {
                    request,
                    requested: next,
                    drawn,
                    pending: None,
                });
                pdf_page_task(card, path, next, request)
            }
            RepositoryAction::DiffLoaded {
                identity,
                basis,
                request,
                content,
            } => {
                let content = *content;
                // Three independent fences: the generation and path in the
                // identity, the per-basis slot the result is keyed by, and the
                // request counter within that slot. A result for a basis the
                // user has left lands in its own slot and is displayed by
                // nothing; a superseded result for the same basis is dropped.
                let current_request = matches!(
                    self.diff_state(&basis),
                    Some(DiffState::Loading { request: active, .. }) if *active == request
                );
                if self.accepts_selected(&identity) && current_request {
                    let current = basis == self.diff_basis;
                    self.set_diff_state(basis, DiffState::ready(content));
                    if current {
                        self.diff_change =
                            self.diff_change.min(self.change_count().saturating_sub(1));
                        // Edit reads the comparison only for its markers, so
                        // its buffer and scroll stay where the reader has them.
                        if self.source_surface == SourceSurface::Diff {
                            self.restore_native_viewport();
                            let scroll = self.restore_visible_scroll();
                            if self.followed().is_some() {
                                // Gone back to, a commit may have been
                                // rewritten since. Its rows tell what to look
                                // for.
                                let recheck = self.refresh_head_basis(identity.card);
                                return Task::batch([scroll, recheck]);
                            }
                            return scroll;
                        }
                    }
                }
                Task::none()
            }
            RepositoryAction::DiffColored {
                identity: _,
                basis,
                request,
                content,
            } => {
                if let Some((_, DiffState::Ready(RenderedDiff::Text { model, .. }, _))) = self
                    .diffs
                    .iter_mut()
                    .find(|(candidate, _)| *candidate == basis)
                    && model.awaits_colors_of(request)
                {
                    // The same rows: what is folded, selected or scrolled to
                    // stays as the reader has it meanwhile.
                    match content.map(|content| *content) {
                        Some(RenderedDiff::Text { model: colored, .. }) => *model = colored,
                        _ => Arc::make_mut(model).stop_awaiting_colors(),
                    }
                }
                Task::none()
            }
            RepositoryAction::EditLines { card, edit } => {
                if !self.editable_surface_visible() {
                    return Task::none();
                }
                let DocumentState::Editable(document) = &mut self.document else {
                    return Task::none();
                };
                let applied = document.edit_lines(edit);
                self.last_editor_input = EditorInput::Source;
                self.language.context_menu_at = None;
                self.dismiss_editor_results();
                match applied {
                    Applied::Changed(edit) => {
                        self.push_lsp_change(edit);
                        self.markdown_task(card)
                    }
                    Applied::Unchanged => Task::none(),
                }
            }
            RepositoryAction::EditorAction { card, action } => {
                // While a Reload reads the file, the buffer it keeps on screen
                // still scrolls and takes the caret and selection, which the
                // read then carries through as it lands as an edit. It takes
                // no typing meanwhile, and says so on screen.
                if let DocumentState::Loading {
                    predecessor: Some(document),
                } = &mut self.document
                {
                    if self.source_surface != SourceSurface::Editor
                        || self.markdown_mode == MarkdownMode::Preview
                    {
                        return Task::none();
                    }
                    // The text is about to change under any edit, so the
                    // buffer reads as read-only until the read lands.
                    self.language.context_menu_at = None;
                    if matches!(action, text_editor::Action::Edit(_)) {
                        return Task::none();
                    }
                    let moved = !matches!(action, text_editor::Action::Scroll { .. });
                    let cleared = matches!(action, text_editor::Action::ClearSelection);
                    let _ = document.apply(action);
                    if moved {
                        if !cleared {
                            // The read restores the input it began with;
                            // the reader has since come back to the buffer.
                            self.last_editor_input = EditorInput::Source;
                            self.reload_input = Some(EditorInput::Source);
                        }
                        self.dismiss_editor_results();
                        if self.find_open {
                            self.find_selection_candidate = self.current_selection_scope();
                        }
                    }
                    return Task::none();
                }
                // No buffer is mounted outside Edit, so an action arriving
                // from any other surface is a stale message about a surface
                // that has already been replaced.
                if !self.editable_surface_visible() {
                    return Task::none();
                }
                if !matches!(
                    action,
                    text_editor::Action::Scroll { .. } | text_editor::Action::ClearSelection
                ) {
                    self.last_editor_input = EditorInput::Source;
                }
                self.language.context_menu_at = None;
                // Giving the keyboard to the rename field clears the editor's
                // selection, which isn't the reader leaving the name.
                let naming = matches!(
                    self.language.refactor,
                    Some(RefactorPopup::Naming { .. } | RefactorPopup::Working { .. })
                );
                if !matches!(action, text_editor::Action::Scroll { .. })
                    && !(naming && matches!(action, text_editor::Action::ClearSelection))
                {
                    self.dismiss_editor_results();
                }
                let moved = !matches!(
                    action,
                    text_editor::Action::Edit(_) | text_editor::Action::Scroll { .. }
                );
                let applied = match &mut self.document {
                    DocumentState::Editable(document) => {
                        document.auto_close = self.auto_close;
                        document.apply(action)
                    }
                    _ => Applied::Unchanged,
                };
                // A caret movement is not a document change, and neither is
                // an edit that found nothing to change. Bumping the version
                // for one would leave every request the user makes next
                // quoting a version the server has never been sent.
                match applied {
                    Applied::Changed(edit) => {
                        self.push_lsp_change(edit);
                        self.markdown_task(card)
                    }
                    Applied::Unchanged => {
                        if self.find_open && moved {
                            self.find_selection_candidate = self.current_selection_scope();
                        }
                        Task::none()
                    }
                }
            }
            RepositoryAction::DiffText { card, command } => self.diff_text_command(card, command),
            RepositoryAction::ContextMenuAt { at, .. } => {
                self.language.context_menu_at = at;
                Task::none()
            }
            RepositoryAction::Language { card, action } => {
                let to_editor = match action {
                    EditorLspAction::Diagnostic(_) => true,
                    // The field that had the keyboard goes away.
                    EditorLspAction::Dismiss => {
                        matches!(self.language.refactor, Some(RefactorPopup::Naming { .. }))
                    }
                    _ => false,
                };
                match action {
                    EditorLspAction::Next(forward) if self.language.refactor.is_some() => {
                        self.next_fix(forward);
                    }
                    EditorLspAction::Next(forward) if !self.language.completions.is_empty() => {
                        let count = self.language.completions.len();
                        self.language.selected = if forward {
                            (self.language.selected + 1) % count
                        } else {
                            (self.language.selected + count - 1) % count
                        };
                    }
                    EditorLspAction::Diagnostic(forward) => self.navigate_diagnostic(forward),
                    EditorLspAction::Dismiss => self.dismiss_editor_results(),
                    _ => {}
                }
                if to_editor {
                    self.focus_editor(card)
                } else {
                    Task::none()
                }
            }
            RepositoryAction::WorkspaceEditRead { ticket, read, .. } => {
                self.workspace_edit_read(ticket, read);
                Task::none()
            }
            RepositoryAction::WorkspaceEditWritten {
                card,
                ticket,
                result,
            } => self.workspace_edit_written(card, ticket, result),
            RepositoryAction::Save { card, overwrite } => self.request_save(card, overwrite),
            RepositoryAction::ReadingDue { identity } => {
                if self.accepts_selected(&identity) && self.retains_reload_buffer() {
                    self.reading_shown = true;
                }
                Task::none()
            }
            RepositoryAction::AutoSaveDue {
                identity,
                revision,
                ticket,
            } => {
                if ticket != self.next_auto_save_ticket
                    || !self.accepts_selected(&identity)
                    || self.auto_save_pending != Some((identity.generation, revision))
                    || self.auto_save_revision() != Some(revision)
                {
                    return Task::none();
                }
                self.auto_save_pending = None;
                self.request_save_inner(identity.card, false)
            }
            RepositoryAction::RetainedSaveFinished {
                identity,
                ticket,
                revision,
                saved_text,
                result,
            } => {
                let write_protected = matches!(
                    result,
                    Err(crate::editor::retained_save::RetainedSaveError::WriteProtected)
                );
                let cleanup = result
                    .as_ref()
                    .ok()
                    .and_then(|outcome| outcome.recovery_authority())
                    .cloned();
                let owns_snapshot = matches!(&self.document, DocumentState::Editable(document)
                    if document.active_save.as_ref().is_some_and(|active| active.id == ticket && active.identity == identity && active.revision == revision && active.snapshot == saved_text));
                if owns_snapshot
                    && let Ok(outcome) = &result
                    && matches!(outcome.outcome(), SaveOutcome::Saved { .. })
                    && let DocumentState::Editable(document) = &mut self.document
                {
                    document.local_history_revision = outcome.published_revision;
                }
                let result = result
                    .map(|outcome| outcome.into_parts().0)
                    .map_err(|error| match error {
                        crate::editor::retained_save::RetainedSaveError::Missing(message) => {
                            FileIoError::Missing(message)
                        }
                        error => FileIoError::Io(error.to_string()),
                    });
                let task = self.update_inner(RepositoryAction::SaveFinished {
                    identity,
                    ticket,
                    revision,
                    saved_text,
                    result,
                });
                if owns_snapshot && let DocumentState::Editable(document) = &mut self.document {
                    document.cleanup_recovery = cleanup;
                    if write_protected {
                        document.write_protection = WriteProtection::Refused;
                    }
                }
                task
            }
            RepositoryAction::DeviceSaveFinished {
                identity,
                ticket,
                revision,
                saved_text,
                result,
                device_revision,
                earlier,
            } => {
                let mut write_protected = false;
                if let DocumentState::Editable(document) = &mut self.document
                    && document.active_save.as_ref().is_some_and(|active| {
                        active.id == ticket
                            && active.identity == identity
                            && active.revision == revision
                            && active.snapshot == saved_text
                    })
                {
                    write_protected = matches!(result, Err(FileIoError::WriteProtected));
                    match earlier {
                        EarlierSaves::Pending => {}
                        EarlierSaves::Settled { current } => document.settle_unconfirmed(current),
                        // Those held to versions the file has left can't
                        // land, but their texts still name versions this
                        // buffer wrote, until it reads or saves a newer one.
                        EarlierSaves::Joined { held_to } => {
                            let save = (held_to, blake3::hash(saved_text.as_bytes()));
                            if !document.device_unconfirmed.contains(&save) {
                                document.device_unconfirmed.push(save);
                            }
                        }
                    }
                    if matches!(result, Ok(SaveOutcome::Saved { .. })) {
                        document.device_revision = device_revision;
                    }
                }
                let task = self.update_inner(RepositoryAction::SaveFinished {
                    identity,
                    ticket,
                    revision,
                    saved_text,
                    result,
                });
                if write_protected && let DocumentState::Editable(document) = &mut self.document {
                    document.write_protection = WriteProtection::Refused;
                }
                task
            }
            RepositoryAction::SaveFinished {
                identity,
                ticket,
                revision,
                saved_text,
                result,
            } => {
                let active_matches = matches!(
                    &self.document,
                    DocumentState::Editable(document)
                        if document.active_save.as_ref().is_some_and(|active| {
                            active.id == ticket
                                && active.identity == identity
                                && active.revision == revision
                                && active.snapshot == saved_text
                        })
                );
                if !active_matches {
                    if let DocumentState::Editable(document) = &mut self.document
                        && document.active_save.is_some()
                    {
                        document.active_save = None;
                        document.dirty = true;
                        document.conflict = true;
                        document.error = Some(
                            "cagents can't tell whether this file was saved. Reload it or overwrite it before leaving."
                                .into(),
                        );
                        document.error_from_document_watch = false;
                    }
                    return Task::none();
                }
                let mut saved = false;
                self.document_read_outrun = self.document_reading && !self.host.is_local();
                if let DocumentState::Editable(document) = &mut self.document {
                    let ticket = document.active_save.take().expect("matched save ticket");
                    document.error_from_document_watch = false;
                    match result {
                        Ok(SaveOutcome::Saved {
                            content_hash,
                            durability,
                        }) => {
                            // These bytes were just written beneath the
                            // original root, which attests them as a read
                            // would.
                            self.original_read_attested = true;
                            // A read under way may hold the text from before
                            // this save, so it must not be the one let through.
                            self.document_discards = 0;
                            document.saved_text = saved_text;
                            document.disk_hash = content_hash;
                            document.saved_history_revision = ticket.history_revision;
                            document.saved_snapshot = ticket.snapshot_source;
                            if let Some(basis) = ticket.basis {
                                basis.choose_over(&document.file_basis);
                            }
                            document.durability_warning = match durability {
                                SaveDurability::Durable => None,
                                SaveDurability::Unconfirmed { error } => Some(error),
                            };
                            document.refresh_dirty();
                            // With the text safe where it came from, the
                            // reader's link is followed to where it leads.
                            if matches!(document.disk_problem, Some(DiskProblem::Relinked { .. })) {
                                self.document_reload_pending =
                                    self.document_watch.is_some() || !self.host.is_local();
                                document.left_link = true;
                            }
                            // The buffer now is the file, whichever version
                            // was waiting to be chosen.
                            document.resolve_disk_state();
                            self.disk_comparison = None;
                            // Stepped back past this save while it was
                            // written: the buffer is older text again, and
                            // must not be saved over the file unasked.
                            document.ask_if_older();
                            saved = true;
                        }
                        Ok(SaveOutcome::Conflict { .. }) => {
                            document.conflict = true;
                            document.error = Some(
                                if self.host.is_local() {
                                    SAVE_CONFLICT
                                } else {
                                    DEVICE_SAVE_CONFLICT
                                }
                                .into(),
                            );
                            // Read the newer file, so the reader can compare
                            // it or keep their edits over it.
                            self.end_document_rest();
                            self.document_reload_pending =
                                self.document_watch.is_some() || !self.host.is_local();
                        }
                        // Gone since it was last read: ask before creating
                        // it again, as when the watch sees it first.
                        Err(FileIoError::Missing(_))
                            if !document.deleted_on_disk()
                                && document.durability_warning.is_none() =>
                        {
                            let problem = if document.source == document.path {
                                DiskProblem::Deleted
                            } else {
                                DiskProblem::Relinked { opens: false }
                            };
                            document.note_disk_problem(problem);
                        }
                        Err(error) => {
                            let error = error.to_string();
                            document.error = Some(if document.durability_warning.is_some() {
                                let stop = if error.ends_with('.') { "" } else { "." };
                                format!("{error}{stop} {UNCONFIRMED_SAVE}")
                            } else {
                                error
                            });
                        }
                    }
                }
                if self.save_error().is_some() {
                    self.set_surface_mode(SourceSurface::Editor, MarkdownMode::Edit);
                }
                if saved {
                    // Only here: not when the write was submitted, not on a
                    // conflict, and not on a failure — in none of those does
                    // the file on disk match this buffer.
                    self.push_lsp_save();
                    if self.mutation_refresh_pending || self.saves_elsewhere() {
                        // Status may have been read before this save reached
                        // disk. Supersede that read rather than let it erase the
                        // newly saved worktree change. A save through a
                        // symbolic link changed a different row from the
                        // selected one, and only Git knows which state that
                        // row is in now.
                        return self.refresh_after_mutation(identity.card);
                    }
                    let Some(selected) = self.selected.as_mut() else {
                        return Task::none();
                    };
                    selected.status = Some(status_with_unstaged_change(
                        selected.status.as_deref(),
                        selected.unstaged,
                    ));
                    selected.unstaged = true;
                    if !selected.has_basis(&self.diff_basis) && self.basis_resolution.is_none() {
                        self.diff_basis = DiffBasis::IndexToWorktree;
                        self.viewports.retain_diff_for_basis(&self.diff_basis);
                    }
                    // A save changes the worktree, not its index baseline.
                    // Keep a live comparison and recompute from the buffer;
                    // a disk comparison is read again for whichever surface
                    // shows it, Edit's markers included.
                    if !self.editable_working_diff() {
                        self.diffs
                            .retain(|(basis, _)| *basis != DiffBasis::IndexToWorktree);
                    }
                    self.ensure_current_diff(identity.card)
                } else {
                    Task::none()
                }
            }
            RepositoryAction::Reload { card } => {
                if self.is_saving()
                    || matches!(
                        &self.document,
                        DocumentState::Loading {
                            predecessor: Some(_)
                        }
                    )
                {
                    return Task::none();
                }
                // The newer file is already read: taking it is an edit the
                // reader can undo to get their own text back.
                if !self.has_editor_recovery()
                    && let DocumentState::Editable(document) = &mut self.document
                    && let Some(DiskVersion {
                        text,
                        disk_hash,
                        device_revision,
                        ..
                    }) = document.disk_version.take()
                {
                    document.device_revision = device_revision;
                    document.settle_unconfirmed(device_revision);
                    let reload = self.reload_in_place(card, text, disk_hash);
                    // Find keeps the keyboard while it is open.
                    if self.search_mode {
                        return reload;
                    }
                    return Task::batch([reload, self.focus_editor(card)]);
                }
                let Some(path) = self.selected.as_ref().map(|file| file.path.clone()) else {
                    return Task::none();
                };
                self.open_file(card, path)
            }
            RepositoryAction::KeepBufferVersion { card } => {
                if self.is_saving() || self.has_editor_recovery() {
                    return Task::none();
                }
                let DocumentState::Editable(document) = &mut self.document else {
                    return Task::none();
                };
                if !document.keep_buffer() {
                    return Task::none();
                }
                self.disk_comparison = None;
                // Autosave, when on, writes the buffer from here; the shell
                // asks for it after every action.
                if self.search_mode {
                    return Task::none();
                }
                self.focus_editor(card)
            }
            RepositoryAction::CompareWithDisk { card } => {
                if self.current_disk_comparison().is_some() {
                    self.disk_comparison = None;
                    if self.search_mode {
                        return Task::none();
                    }
                    return self.focus_editor(card);
                }
                self.compare_with_disk(card)
            }
            RepositoryAction::DiskComparisonLoaded {
                identity,
                revision,
                disk_hash,
                result,
            } => {
                let row_height = self.diff_typography().line_height;
                let accepted = self.accepts_selected(&identity);
                let Some(comparison) = &mut self.disk_comparison else {
                    return Task::none();
                };
                if comparison.revision != revision || comparison.disk_hash != disk_hash || !accepted
                {
                    return Task::none();
                }
                comparison.state = DiffState::ready(match result {
                    Ok(Some(model)) => RenderedDiff::Text {
                        model: model.into(),
                        old_label: "On disk".into(),
                        new_label: "Your text".into(),
                    },
                    Ok(None) => return Task::none(),
                    Err(error) => RenderedDiff::Error(error),
                });
                if let DiffState::Ready(RenderedDiff::Text { model, .. }, layout) =
                    &mut comparison.state
                {
                    // The reader is deciding about every difference, so none
                    // is folded away.
                    layout.set_folding(model, false);
                    layout.set_row_height(row_height);
                }
                if comparison.viewport.offset > 0.0 || comparison.horizontal > 0.0 {
                    return iced::widget::scrollable::scroll_to(
                        comparison.scroll_id.clone(),
                        iced::widget::scrollable::AbsoluteOffset {
                            x: Some(comparison.horizontal),
                            y: Some(comparison.viewport.offset),
                        },
                    );
                }
                Task::none()
            }
            RepositoryAction::DiskComparisonViewport {
                offset,
                height,
                horizontal,
                ..
            } => {
                if let Some(comparison) = &mut self.disk_comparison {
                    comparison.viewport = ListViewport { offset, height };
                    comparison.horizontal = horizontal;
                    comparison.scroll_seen.set(None);
                }
                Task::none()
            }
            RepositoryAction::DiscardEdits { card } => {
                if !self.can_discard_edits() {
                    return Task::none();
                }
                let DocumentState::Editable(document) = &mut self.document else {
                    return Task::none();
                };
                // The file already holds a newer version than the one the
                // edits started from: discarding them means taking that, not
                // going back to text that is no longer on disk.
                if document.disk_version.is_some() {
                    return self.update_inner(RepositoryAction::Reload { card });
                }
                // `discard_edits` changes the buffer without going through
                // an editor action, so nothing else here would notice that
                // the server's copy just became wrong.
                let edits = document.discard_edits();
                self.push_lsp_edits(edits);
                // Find keeps the keyboard while it is open.
                if self.search_mode {
                    return self.markdown_task(card);
                }
                // The toolbar button took the keyboard; give it back so the
                // Ctrl+Z its tooltip promises reaches the buffer.
                Task::batch([self.markdown_task(card), self.focus_editor(card)])
            }
            RepositoryAction::ReadAgain { card } => {
                if self.document_watch.is_none() && self.host.is_local() {
                    return self.update_inner(RepositoryAction::Reload { card });
                }
                // In the background, so that failing again takes nothing
                // from the buffer: not its keyboard, nor its right to save.
                self.end_document_rest();
                self.document_reload_pending = true;
                Task::none()
            }
            RepositoryAction::OpenInstead { card } => {
                if self.is_saving() || self.has_editor_recovery() {
                    return Task::none();
                }
                let DocumentState::Editable(document) = &mut self.document else {
                    return Task::none();
                };
                if !matches!(
                    document.disk_problem,
                    Some(DiskProblem::Relinked { opens: true } | DiskProblem::NotText { .. })
                ) {
                    return Task::none();
                }
                document.durability_warning = None;
                document.discard_edits();
                document.resolve_disk_state();
                self.update_inner(RepositoryAction::Reload { card })
            }
            RepositoryAction::Undo { card } => {
                let task = self.step_history(card, false);
                self.note_refactor_stepped();
                task
            }
            RepositoryAction::Redo { card } => {
                let task = self.step_history(card, true);
                self.note_refactor_stepped();
                task
            }
            RepositoryAction::BackToFiles { card } => {
                if self.descriptor.selected_file.is_some() || self.blocks_navigation() {
                    return Task::none();
                }
                self.retain_viewports();
                self.preview_scroll_seen.set(None);
                self.preview_user_scrolled.set(false);
                self.pending_preview_scroll = None;
                self.diff_scroll_seen.set(None);
                self.retain_current_file_history();
                self.push_lsp_close();
                self.selected = None;
                self.leave_diff_text();
                self.committed_selection = None;
                self.last_commit = None;
                self.pending_basis_choice = None;
                self.document = DocumentState::None;
                self.document_watch = None;
                self.document_reading = false;
                self.document_reload_pending = false;
                self.diffs.clear();
                self.review_line_anchor = None;
                self.basis_resolution = None;
                self.source_surface = SourceSurface::Editor;
                self.initial_load(card)
            }
            RepositoryAction::ApplySourceSurface { card, diff } => {
                self.language.context_menu_at = None;
                let surface = if diff {
                    SourceSurface::Diff
                } else {
                    SourceSurface::Editor
                };
                if self.is_saving()
                    || self.selected.is_none()
                    || (surface == SourceSurface::Diff && !self.can_show_diff())
                    || (surface == SourceSurface::Editor
                        && matches!(self.document, DocumentState::None))
                {
                    return Task::none();
                }
                self.pending_conflict_open = None;
                self.capture_native_viewport();
                if surface == SourceSurface::Editor {
                    self.align_editor_to_diff();
                } else {
                    self.align_diff_to_editor();
                }
                self.set_source_surface(surface);
                self.restore_native_viewport();
                Task::batch([
                    self.ensure_current_diff(card),
                    self.trigger_diff_surface_working_diff(card),
                    self.restore_visible_scroll(),
                ])
            }
            RepositoryAction::ApplyMarkdownMode { card, preview } => {
                self.language.context_menu_at = None;
                if !self.can_apply_markdown_mode(preview) {
                    return Task::none();
                }
                let was_edit = self.source_surface == SourceSurface::Editor
                    && self.markdown_mode == MarkdownMode::Edit;
                let was_preview = self.source_surface == SourceSurface::Editor
                    && self.markdown_mode == MarkdownMode::Preview;
                self.pending_conflict_open = None;
                self.capture_native_viewport();
                // Returning to Edit follows whichever surface was on screen:
                // Diff aligns to the diff line, and a scrolled Preview aligns
                // to its top visible block (#7819).
                if !preview {
                    self.align_editor_to_diff();
                    if was_preview && !self.align_editor_to_preview() {
                        self.ensure_caret_on_screen();
                    }
                }
                let next_mode = if preview {
                    MarkdownMode::Preview
                } else {
                    MarkdownMode::Edit
                };
                self.set_surface_mode(SourceSurface::Editor, next_mode);
                if preview && let DocumentState::Editable(document) = &mut self.document {
                    // The only reader of the parsed items is about to be
                    // mounted, so this is the deadline the debounce was
                    // deferring to — and the one tick a shell may have
                    // filtered away while a modal was open.
                    document.sync_markdown(self.syntax_theme);
                }
                if self.find_open {
                    if preview {
                        // Find stays open over the preview, on its matches,
                        // from where the restored viewport shows.
                        self.preview_find_reveal = preview_find::Reveal::FromView;
                    } else {
                        // Back in the buffer, Find picks up from the caret,
                        // also once a long file's search finishes.
                        self.select_find_from_caret();
                    }
                }
                self.restore_native_viewport();
                // Switching Edit -> Preview aligns the preview to the editor's
                // top visible source line (#7819); entering Preview from Diff
                // keeps Preview's own retained viewport.
                let scroll = if preview && was_edit {
                    if let Some((aligned, at_top)) = self.align_preview_to_editor(card) {
                        if at_top {
                            // Aligning to the top (y = 0.0) produces no delta
                            // on a freshly mounted Preview; clear any stale
                            // pre-Edit offset so viewports.preview,
                            // restore_visible_scroll(), and preview_scroll()
                            // all agree on 0.0.
                            self.viewports.preview = 0.0;
                        }
                        aligned
                    } else {
                        self.restore_visible_scroll()
                    }
                } else {
                    self.restore_visible_scroll()
                };
                // The toolbar button that switched modes keeps the keyboard
                // otherwise: Preview needs it for Page Down, and Edit needs it
                // so typing goes straight into the note (#7819). When Find is
                // open in Edit, keep focus in Find.
                let focus = if preview || !self.find_open {
                    self.focus_content(card)
                } else {
                    Task::none()
                };
                Task::batch([
                    self.ensure_current_diff(card),
                    scroll,
                    self.diagram_task(card),
                    focus,
                ])
            }
            RepositoryAction::DiagramsRendered {
                identity,
                revision,
                tone_generation,
                result,
            } => {
                if !self.accepts_selected(&identity) {
                    return Task::none();
                }
                let DocumentState::Editable(document) = &mut self.document else {
                    return Task::none();
                };
                if document.diagram_pending != Some(revision)
                    || document.diagram_tone_generation != tone_generation
                {
                    return Task::none();
                }
                document.diagram_pending = None;
                document.diagram_cancel = None;
                if document.revision == revision {
                    document.diagrams.extend(result);
                    let next = self.diagram_task(identity.card);
                    let settled = matches!(
                        &self.document,
                        DocumentState::Editable(document) if document.diagram_pending.is_none()
                    );
                    if settled
                        && self.preview_surface_visible()
                        && let Some(target) = self.pending_preview_scroll.take()
                        && !self.preview_user_scrolled.get()
                    {
                        self.viewports.preview = target;
                        self.preview_scroll_seen.set(None);
                        return Task::batch([
                            next,
                            iced::widget::scrollable::scroll_to(
                                self.preview_scroll_id.clone(),
                                iced::widget::scrollable::AbsoluteOffset {
                                    x: None,
                                    y: Some(target),
                                },
                            ),
                        ]);
                    }
                    next
                } else {
                    // A superseded worker never bypasses the typing debounce.
                    self.markdown_task(identity.card)
                }
            }
            RepositoryAction::MarkdownDue { card, ticket } => self.finish_markdown(card, ticket),
            RepositoryAction::ChooseLanguage { card, language } => {
                let DocumentState::Editable(document) = &mut self.document else {
                    return Task::none();
                };
                if !document.choose_language(language) {
                    return Task::none();
                }
                let key = self.descriptor.worktree.join(&document.source);
                match language {
                    Some(language) => {
                        self.language_choices.insert(key, language);
                    }
                    None => {
                        self.language_choices.remove(&key);
                    }
                }
                if !document.markdown {
                    self.pending_preview_scroll = None;
                }
                if self.markdown_mode != MarkdownMode::Preview {
                    return Task::none();
                }
                document.sync_markdown(self.syntax_theme);
                self.diagram_task(card)
            }
            RepositoryAction::ApplyDiffMode { split, .. } => {
                if !self.can_change_diff_layout() {
                    return Task::none();
                }
                let mode = if split {
                    DiffMode::Split
                } else {
                    DiffMode::Inline
                };
                if mode == self.diff_mode {
                    return Task::none();
                }
                self.capture_native_viewport();
                self.capture_diff_viewport();
                self.relay_diff_selection(mode);
                let mut previous = self.current_diff_viewport();
                // On the first visit to the other layout, keep the same line
                // on screen: the layouts number their rows differently.
                // Subsequent visits restore that layout independently.
                if let Some(model) = self.diff_model()
                    && let Some(diff_layout::Anchor::Row { row, fraction }) = previous.row
                {
                    previous.row = Some(diff_layout::Anchor::Row {
                        row: corresponding_row((model, self.diff_mode), row, (model, mode)),
                        fraction,
                    });
                }
                self.diff_mode = mode;
                let anchor = self.viewports.diff[self.diff_mode_index()].unwrap_or(previous);
                self.apply_diff_viewport(anchor);
                self.restore_native_viewport();
                self.diff_change = self.diff_change.min(self.change_count().saturating_sub(1));
                self.restore_visible_scroll()
            }
            RepositoryAction::ToggleDiffWrap { .. } => self.toggle_diff_wrap(),
            RepositoryAction::SetDiffIgnoreWhitespace { card, ignore } => {
                self.update_diff_ignore_whitespace(card, ignore)
            }
            RepositoryAction::MeasureDiffWrap { card, available } => {
                self.measure_diff_wrap(card, available)
            }
            RepositoryAction::DiffWrapMeasured { measured, .. } => {
                self.install_diff_wrap(*measured)
            }
            RepositoryAction::OpenWorkingDiff { card, file, basis } => {
                if self.blocks_navigation()
                    || file.directory
                    || self.directory_only
                    || !matches!(basis, DiffBasis::HeadToIndex | DiffBasis::IndexToWorktree)
                    || RepoPath::parse(&file.path).is_err()
                {
                    return Task::none();
                }
                let open_conflict = !self.trail.travelling
                    && file.conflicted
                    && basis == DiffBasis::IndexToWorktree
                    && conflicts::is_text_conflict_status(file.status.as_deref());
                let path = file.path.clone();
                let task = self.open_comparison(card, file, basis, None);
                if open_conflict && matches!(self.document, DocumentState::Loading { .. }) {
                    self.pending_conflict_open = Some(path);
                }
                task
            }
            RepositoryAction::OpenCommittedFile {
                card,
                path,
                old_path,
                basis,
            } => self.open_committed_file(card, path, old_path, basis),
            RepositoryAction::SelectBranchBase { card, base_ref } => {
                let offered = matches!(&self.basis_resolution,
                    Some(BasisResolution::NeedsBase(candidates)) if candidates.contains(&base_ref));
                if !offered || self.is_saving() {
                    return Task::none();
                }
                let Some(selected) = &self.selected else {
                    return Task::none();
                };
                let identity = self.current_identity(card, selected.path.clone());
                self.pending_basis_choice = None;
                self.basis_resolution = Some(BasisResolution::Resolving(CommittedChoice::Branch));
                let host = self.host.clone();
                cosmic::task::future(async move {
                    let worktree = identity.worktree.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        host.resolved_branch_basis(&worktree, base_ref)
                    })
                    .await
                    .map_err(|error| format!("basis worker failed: {error}"))
                    .and_then(|result| result);
                    RepositoryAction::DiffBasisResolved {
                        identity,
                        choice: CommittedChoice::Branch,
                        result,
                    }
                })
            }
            RepositoryAction::SelectCommittedBasis { card, choice } => {
                if !self.can_select_committed_basis(choice) {
                    return Task::none();
                }
                let Some(selected) = self.selected.as_ref() else {
                    return Task::none();
                };
                let identity = self.current_identity(card, selected.path.clone());
                if self.is_saving() {
                    return Task::none();
                }
                self.capture_native_viewport();
                self.set_source_surface(SourceSurface::Diff);
                self.pending_basis_choice = None;
                self.basis_resolution = Some(BasisResolution::Resolving(choice));
                self.diffs
                    .retain(|(_, state)| !matches!(state, DiffState::Loading { .. }));
                basis_task(self.host.clone(), identity, choice)
            }
            RepositoryAction::DiffBasisResolved {
                identity,
                choice,
                result,
            } => {
                // A resolution nobody is waiting for must not install a basis:
                // the selection, or the choice, has moved on since it started.
                if !self.accepts_selected(&identity)
                    || self.basis_resolution != Some(BasisResolution::Resolving(choice))
                {
                    return Task::none();
                }
                match result {
                    Ok(ResolvedBasis::Ready(basis)) => {
                        self.basis_resolution = None;
                        self.pending_basis_choice = Some((choice, basis.clone()));
                        return cosmic::task::message(RepositoryAction::ApplyDiffBasis {
                            card: identity.card,
                            basis,
                        });
                    }
                    Ok(ResolvedBasis::NeedsBase { candidates }) => {
                        self.pending_basis_choice = None;
                        self.basis_resolution = Some(BasisResolution::NeedsBase(candidates));
                    }
                    Ok(ResolvedBasis::NoCommit) => {
                        self.pending_basis_choice = None;
                        self.basis_resolution = Some(BasisResolution::NoCommits);
                    }
                    Err(error) => {
                        self.pending_basis_choice = None;
                        self.basis_resolution = Some(BasisResolution::Unavailable(error));
                    }
                }
                Task::none()
            }
            RepositoryAction::DiffBasisRefreshed {
                identity,
                previous,
                result,
            } => {
                if !previous.is_immutable()
                    || (self.departed.as_ref()).is_some_and(|departed| departed.basis == previous)
                {
                    return self.settle_departed_change(&identity, &previous, result);
                }
                // A comparison that cannot be named for this `HEAD` is
                // remembered, so the next read does not ask again until
                // `HEAD` moves; one waiting only on the reader, who moved on
                // or started a save meanwhile, is forgotten so the next read
                // tries again.
                let unnamed = match &result {
                    Ok(ResolvedBasis::Ready(basis)) => !matches!(
                        self.diff_basis_refusal(basis),
                        None | Some(DiffBasisRefusal::Saving)
                    ),
                    _ => true,
                };
                if self
                    .head_refresh
                    .as_ref()
                    .is_some_and(|attempt| attempt.basis == previous)
                {
                    if unnamed {
                        if let Some(attempt) = &mut self.head_refresh {
                            attempt.running = false;
                        }
                    } else {
                        self.head_refresh = None;
                    }
                }
                // Only a comparison still on its old `HEAD`, with no choice
                // in progress, is replaced; anything else has moved on.
                if !self.accepts_selected(&identity)
                    || self.diff_basis != previous
                    || self.basis_resolution.is_some()
                {
                    return Task::none();
                }
                let Ok(ResolvedBasis::Ready(basis)) = result else {
                    // The old comparison stays readable; choosing again
                    // reports what went wrong.
                    return Task::none();
                };
                if basis == previous || !self.can_select_diff_basis(&basis) {
                    return Task::none();
                }
                self.capture_native_viewport();
                // The comparison it replaces names commits that no longer
                // describe the branch. Its rows stay until the new ones are
                // read, and the reader on their line.
                let follows = self.hand_over_rows(&basis);
                self.diffs.retain(|(candidate, _)| *candidate != previous);
                if self.last_commit.as_ref() == Some(&previous) {
                    self.last_commit = Some(basis.clone());
                }
                self.diff_basis = basis;
                self.review_line_anchor = None;
                if !follows {
                    self.reset_diff_viewports();
                }
                let load = self.ensure_current_diff(identity.card);
                self.restore_native_viewport();
                load
            }
            RepositoryAction::ApplyDiffBasis { card, basis } => {
                let resolved_choice = self
                    .pending_basis_choice
                    .take()
                    .and_then(|(choice, resolved)| (resolved == basis).then_some(choice));
                if !self.can_select_diff_basis(&basis) {
                    return Task::none();
                }
                self.pending_conflict_open = None;
                self.capture_native_viewport();
                self.basis_resolution = None;
                self.followed = None;
                self.departed = None;
                let keep_committed_selection = resolved_choice.is_none()
                    && self.source_surface == SourceSurface::Diff
                    && self.diff_basis == basis
                    && self
                        .committed_selection
                        .as_ref()
                        .is_some_and(|(selected, _)| *selected == basis);
                if !keep_committed_selection {
                    self.committed_selection = None;
                }
                self.last_commit =
                    (resolved_choice == Some(CommittedChoice::LastCommit)).then(|| basis.clone());
                self.set_source_surface(SourceSurface::Diff);
                self.diff_basis = basis;
                self.review_line_anchor = None;
                self.reset_diff_viewports();
                self.start_opened_comparison();
                let load = self.ensure_current_diff(card);
                let working = self.trigger_diff_surface_working_diff(card);
                self.restore_native_viewport();
                Task::batch([load, working, self.restore_visible_scroll()])
            }
            RepositoryAction::RetryDiff { card } => {
                if !self.can_retry_diff() {
                    return Task::none();
                }
                if self.editable_working_diff() && self.working_diff.error.is_some() {
                    self.working_diff.applied = None;
                    self.working_diff.gutter_applied = None;
                    self.working_diff.error = None;
                    return self.working_diff_task(card);
                }
                let Some(selected) = self.selected.as_ref() else {
                    return Task::none();
                };
                let Some(subject) = self.subject_file() else {
                    return Task::none();
                };
                if !self.file_has_basis(&subject, &self.diff_basis) {
                    return Task::none();
                }
                let previous_path = self.comparison_old_path();
                let identity = self.current_identity(card, selected.path.clone());
                let basis = self.diff_basis.clone();
                self.request_diff(identity, basis, previous_path)
            }
            RepositoryAction::BeginReviewLine { .. } => Task::none(),
            RepositoryAction::ReviewLine {
                identity,
                basis,
                fence,
                mut anchor,
                extend,
            } => {
                // Rows kept on screen until this comparison is read number the
                // lines of the one before it.
                if !self.accepts_selected(&identity)
                    || self.diff_basis != basis
                    || self.retained_diff().is_some_and(|kept| !kept.restyle)
                {
                    return Task::none();
                }
                if extend
                    && anchor.start_line == anchor.line
                    && let Some(previous) = &mut self.review_line_anchor
                    && previous.identity == identity
                    && previous.basis == basis
                    && previous.origin.path == anchor.path
                    && previous.origin.side == anchor.side
                {
                    let target = anchor.line;
                    let origin_start = previous.origin.start_line.min(previous.origin.line);
                    let origin_end = previous.origin.start_line.max(previous.origin.line);
                    if target < origin_start {
                        anchor.start_line = target;
                        anchor.line = origin_end;
                    } else {
                        anchor.start_line = origin_start;
                        anchor.line = target;
                    }
                    previous.active = anchor.clone();
                } else {
                    self.review_line_anchor = Some(ReviewLineAnchor {
                        identity: identity.clone(),
                        basis,
                        origin: anchor.clone(),
                        active: anchor.clone(),
                    });
                }
                Task::done(RepositoryAction::BeginReviewLine {
                    card: identity.card,
                    fence,
                    anchor,
                })
            }
            RepositoryAction::DiffAnnotations {
                identity,
                basis,
                mode,
                layout_revision,
                leading,
                rows,
                ..
            } => {
                if !self.accepts_selected(&identity)
                    || self.diff_basis != basis
                    || self.diff_mode != mode
                    || self.diff_layout_revision != layout_revision
                {
                    return Task::none();
                }
                self.set_diff_annotation_heights(mode, leading, &rows)
            }
            RepositoryAction::DiffViewport {
                offset,
                height,
                horizontal,
                user_initiated,
                ..
            } => {
                if user_initiated {
                    self.pending_diff_anchor = None;
                    self.pending_diff_source = None;
                    self.pending_reviewed_line = None;
                }
                self.diff_viewport = ListViewport { offset, height };
                self.diff_horizontal = horizontal;
                self.diff_scroll_seen.set(None);
                if user_initiated
                    && let (Some(model), Some(layout)) = (self.diff_model(), self.diff_layout())
                {
                    let rows = layout.rows(self.diff_mode);
                    self.diff_change = model
                        .change_starts(self.diff_mode)
                        .partition_point(|row| {
                            rows.offset(layout.folded(self.diff_mode).display(*row)) <= offset + 0.5
                        })
                        .saturating_sub(1);
                }
                Task::none()
            }
            RepositoryAction::PreviousChange { card } => {
                if let Some(stepped) = self.step_conflict(card, false) {
                    return stepped;
                }
                self.pending_diff_source = None;
                self.pending_reviewed_line = None;
                if !self.can_navigate_diff() {
                    return Task::none();
                }
                if !self.navigate_change(false) {
                    return Task::none();
                }
                self.realize_current_change();
                self.scroll_to_change()
            }
            RepositoryAction::NextChange { card } => {
                if let Some(stepped) = self.step_conflict(card, true) {
                    return stepped;
                }
                self.pending_diff_source = None;
                self.pending_reviewed_line = None;
                if !self.can_navigate_diff() {
                    return Task::none();
                }
                if !self.navigate_change(true) {
                    return Task::none();
                }
                self.realize_current_change();
                self.scroll_to_change()
            }
            RepositoryAction::RevealDiffLine { card, side, line } => {
                if self.selected.is_none()
                    || (self.source_surface != SourceSurface::Diff && !self.can_show_diff())
                {
                    return Task::none();
                }
                let surface = self.show_diff_surface(card);
                self.pending_reviewed_line = None;
                self.pending_diff_source = Some(SourceLineAnchor {
                    side,
                    line,
                    fraction: 0.0,
                    horizontal: self.live_diff_horizontal(),
                    exact: true,
                });
                // The number may name another line in the rows on screen.
                if !self.shows_earlier_rows() {
                    self.settle_pending_diff_source();
                }
                Task::batch([surface, self.restore_visible_scroll()])
            }
            RepositoryAction::RevealDiffTop { card } => {
                if self.is_saving() || self.selected.is_none() || !self.can_show_diff() {
                    return Task::none();
                }
                let surface = self.show_diff_surface(card);
                self.pending_diff_source = None;
                self.pending_reviewed_line = None;
                // The block being revealed is usually not measured yet. An
                // anchor at the top of the leading block holds the viewport
                // there when its height arrives, rather than preserving the
                // first code row and scrolling the new block out of view.
                self.apply_diff_viewport(DiffViewportAnchor {
                    offset: 0.0,
                    row: Some(diff_layout::Anchor::Leading(0.0)),
                    first_change: false,
                    horizontal: self.live_diff_horizontal(),
                    change: self.diff_change,
                });
                self.capture_diff_viewport();
                Task::batch([surface, self.restore_visible_scroll()])
            }
            RepositoryAction::ExpandDiffFold {
                identity,
                basis,
                mode,
                fold,
                run,
                expansion,
            } => {
                if !self.accepts_selected(&identity)
                    || self.diff_basis != basis
                    || !self.can_change_diff_layout()
                    || self
                        .diff_model()
                        .is_none_or(|model| model.unchanged_runs(mode).get(fold) != Some(&run))
                {
                    return Task::none();
                }
                self.expand_diff_fold(fold, expansion)
            }
            RepositoryAction::CopyDiagnostic { diagnostic, .. } => {
                iced::clipboard::write(diagnostic.copy_text())
            }
            RepositoryAction::MarkdownLink { .. } | RepositoryAction::OpenExternal { .. } => {
                Task::none()
            }
            RepositoryAction::WorkingDiffDue { card, ticket } => {
                self.start_working_diff(card, ticket)
            }
            RepositoryAction::WorkingDiffLoaded {
                identity,
                revision,
                ticket,
                before,
                result,
            } => self.finish_working_diff(identity, revision, ticket, before, result),
            RepositoryAction::OpenFind { card } => self.open_find(card),
            RepositoryAction::OpenReplace { card } => self.open_replace(card),
            RepositoryAction::CloseFind { card } => self.close_find(card),
            RepositoryAction::FindQueryChanged { query, .. } => {
                self.last_editor_input = EditorInput::Find;
                self.find_query = query;
                self.find_origin = None;
                // A new query knows nothing of where the last one had got
                // to, so it starts at its own first occurrence.
                self.find_index = 0;
                // The preview and a comparison are searched after the update;
                // selecting in the hidden buffer would move a caret the
                // reader cannot see.
                if self.editable_surface_visible() {
                    self.select_find_match(0);
                }
                Task::none()
            }
            RepositoryAction::FindOptionsChanged {
                option, enabled, ..
            } => {
                match option {
                    crate::ui_controls::FindOption::CaseSensitive => {
                        self.find_options.case_sensitive = enabled
                    }
                    crate::ui_controls::FindOption::Regex => self.find_options.regex = enabled,
                    crate::ui_controls::FindOption::WholeWord => {
                        self.find_options.whole_word = enabled
                    }
                }
                if self.editable_surface_visible() {
                    self.select_find_match(0);
                }
                Task::none()
            }
            // Replace and the selection scope belong to the buffer, and are
            // hidden over the preview and a comparison.
            RepositoryAction::ToggleReplace { .. }
            | RepositoryAction::FindSelectionChanged { .. }
                if !self.editable_surface_visible() =>
            {
                Task::none()
            }
            RepositoryAction::FindSelectionChanged { enabled, .. } => {
                self.find_selection = enabled
                    .then(|| {
                        self.find_selection_candidate
                            .or_else(|| self.current_selection_scope())
                    })
                    .flatten();
                self.find_selection_revision = self.find_selection.and(match &self.document {
                    DocumentState::Editable(document) => Some(document.revision),
                    _ => None,
                });
                // Recapturing the same coordinates after a change must also
                // replace a cached stale-scope refusal for this revision.
                self.find_cache = None;
                self.select_find_match(0);
                Task::none()
            }
            RepositoryAction::PreserveCaseChanged { enabled, .. } => {
                self.replace_preserve_case = enabled;
                Task::none()
            }
            RepositoryAction::FindNext { .. } => {
                self.step_find(true);
                Task::none()
            }
            RepositoryAction::FindPrevious { .. } => {
                self.step_find(false);
                Task::none()
            }
            RepositoryAction::FindInputFocus { focused, .. } => {
                self.find_input_focused = focused;
                if focused {
                    self.last_editor_input = EditorInput::Find;
                }
                Task::none()
            }
            RepositoryAction::ReplaceInputFocus { .. } => {
                self.last_editor_input = EditorInput::Replace;
                Task::none()
            }
            RepositoryAction::PreviewFindAnchored {
                revision,
                occurrence,
                ..
            } => {
                // Landing on a match already in view scrolls nothing; one
                // further down, or the first after wrapping, comes into view.
                if self.find_open
                    && self.preview_surface_visible()
                    && let Some(occurrence) = occurrence
                    && self.preview_find.select(revision, occurrence)
                {
                    self.preview_find_reveal = preview_find::Reveal::Current;
                }
                Task::none()
            }
            RepositoryAction::DiffFindLoaded { ticket, result, .. } => {
                self.finish_diff_find(ticket, result)
            }
            RepositoryAction::FindLoaded { ticket, result, .. } => {
                self.finish_find(ticket, result);
                Task::none()
            }
            RepositoryAction::ReplaceQueryChanged { query, .. } => {
                self.last_editor_input = EditorInput::Replace;
                self.replace_query = query;
                Task::none()
            }
            RepositoryAction::ToggleReplace { .. } => {
                self.replace_open = !self.replace_open;
                Task::none()
            }
            // The preview has no source text to replace in.
            RepositoryAction::ReplaceMatch { .. } if !self.editable_surface_visible() => {
                Task::none()
            }
            RepositoryAction::ReplaceMatch { card, all } => {
                self.replace_find_matches(card, all, None)
            }
            RepositoryAction::FindReplacementLoaded {
                card,
                ticket,
                result,
            } => self.finish_find_replacement(card, ticket, result),
            RepositoryAction::ToggleToolbarOverflow { card } => {
                self.toolbar_overflow_open = !self.toolbar_overflow_open;
                if !self.toolbar_overflow_open {
                    return Task::none();
                }
                crate::ui_controls::enter_popover(toolbar_overflow_content_id(card))
            }
            RepositoryAction::CloseToolbarOverflow { .. } => {
                self.toolbar_overflow_open = false;
                Task::none()
            }
            RepositoryAction::DismissToolbarOverflow { opener, .. } => {
                if !std::mem::take(&mut self.toolbar_overflow_open) {
                    return Task::none();
                }
                crate::ui_controls::return_focus(opener)
            }
            RepositoryAction::Travel { card, travel } => {
                self.deferred_open = None;
                self.travel(card, travel)
            }
            RepositoryAction::OpenMatch {
                card,
                path,
                target,
                focus,
            } => {
                self.deferred_open = None;
                self.open_match(card, path, target, focus)
            }
            RepositoryAction::MatchMissed { .. } => Task::none(),
            RepositoryAction::EditorFocus { change, .. } => {
                self.keyboard_focus = change == text_editor::FocusChange::Keyboard;
                if change != text_editor::FocusChange::Lost {
                    self.settle_on_match();
                }
                Task::none()
            }
            RepositoryAction::ZoomFont { .. } | RepositoryAction::ToggleTabFocus { .. } => {
                Task::none()
            }
        }
    }
}
