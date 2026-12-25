//! Auto-save scheduling, file/device save writers, disk comparison, and in-place reload for [`RepositoryRuntime`].

use super::*;
use crate::editor::unsaved::{Edits, Place, Saving, UnsavedCopy, Unwritten};

impl RepositoryRuntime {
    /// Whether typing an opening bracket or quote also puts in its closer.
    pub fn set_auto_close(&mut self, enabled: bool) {
        self.auto_close = enabled;
    }

    pub fn set_auto_save(&mut self, enabled: bool) {
        if self.auto_save != enabled {
            self.auto_save = enabled;
            self.auto_save_pending = None;
            self.next_auto_save_ticket = self.next_auto_save_ticket.wrapping_add(1);
        }
    }

    /// Diff rows are editor lines: they follow the editor's family, size and
    /// line height, keeping the reader's logical position.
    ///
    /// A size change scales the measured line widths. Another family has
    /// other advances, so its comparisons are dropped like a palette change
    /// and measured again; [`Self::refresh_diff_presentation`] requests them.
    pub fn set_editor_font(&mut self, font: Font, size: f32) {
        if self.editor_font == font && self.editor_font_size == size {
            return;
        }
        let family_changed = self.editor_font.family != font.family;
        self.editor_font = font;
        self.editor_font_size = size;
        if family_changed {
            self.discard_rendered_diffs();
        }
        self.update_diff_typography();
    }

    /// Requests the comparisons a presentation change dropped, the live
    /// buffer's or else the Git one on screen, and moves the mounted surface
    /// to its retained position.
    pub fn refresh_diff_presentation(&mut self, card: CardId) -> Task<RepositoryAction> {
        Task::batch([
            self.ensure_current_diff(card),
            self.working_diff_task(card),
            self.restore_visible_scroll(),
        ])
    }

    pub(super) fn diff_typography(&self) -> DiffTypography {
        DiffTypography {
            font: self.editor_font,
            size: self.editor_font_size,
            line_height: self.editor_font_size * self.line_height,
        }
    }

    /// Re-lays every retained comparison at the current row height, keeping
    /// the logical row the reader is on.
    pub(super) fn update_diff_typography(&mut self) {
        let anchor = self.current_diff_viewport();
        let height = self.diff_typography().line_height;
        for (_, state) in &mut self.diffs {
            if let DiffState::Ready(_, layout) = state {
                layout.set_row_height(height);
            }
        }
        if let Some(RetainedDiff {
            state: DiffState::Ready(_, layout),
            ..
        }) = &mut self.stale_diff
        {
            layout.set_row_height(height);
        }
        self.diff_layout_revision = self.diff_layout_revision.wrapping_add(1);
        self.apply_diff_viewport(anchor);
    }

    pub(super) fn auto_save_revision(&self) -> Option<u64> {
        if self.has_editor_recovery() || self.refactor_running() {
            return None;
        }
        match &self.document {
            DocumentState::Editable(document)
                if self.auto_save
                    && document.dirty
                    && document.active_save.is_none()
                    && !document.conflict
                    && document.error.is_none()
                    && document.durability_warning().is_none() =>
            {
                Some(document.revision)
            }
            _ => None,
        }
    }

    /// Called after buffer changes (including LSP completions) and save results.
    /// Unchanged revisions do not create timers; stale timers cannot write.
    pub fn auto_save_task(&mut self, card: CardId) -> Task<RepositoryAction> {
        match (self.unsaved_copy_task(), self.timed_save_task(card)) {
            (Some(copy), save) => Task::batch([copy, save]),
            (None, save) => save,
        }
    }

    /// Keeps a copy of the edits no file holds yet, on this computer, also of
    /// a device's file. A save waits for typing to pause and can take long
    /// over a bad connection, or fail, so one that is due or running is no
    /// reason to go without. A saved text the disk didn't confirm is kept as
    /// well.
    fn unsaved_copy_task(&self) -> Option<Task<RepositoryAction>> {
        let writes = self.unsaved_copy()?.write_soon()?;
        Some(Task::future(writes).discard())
    }

    /// Whatever of the unsaved text isn't in its copy yet, for a process
    /// about to be replaced. None without unsaved text.
    pub fn unwritten_edits(&self) -> Option<Unwritten> {
        self.unsaved_copy().map(UnsavedCopy::unwritten)
    }

    /// Which file the copy of `document`'s unsaved text belongs to, unless
    /// none can be kept.
    fn copy_place(&self, document: &EditorDocument) -> Option<Place> {
        self.host
            .place(self.descriptor.worktree.join(&document.source))
    }

    /// Whether unsaved text would not be there again in another process: no
    /// copy of it can be kept, or opening its file again wouldn't find it, as
    /// that goes by the file that is read then.
    pub(super) fn edits_end_with_process(&self) -> bool {
        let DocumentState::Editable(document) = &self.document else {
            return false;
        };
        let found_again = match &document.disk_problem {
            // Opening the link again leads elsewhere, or nowhere.
            None => !document.left_link,
            Some(DiskProblem::Deleted) => document.source == document.path,
            Some(DiskProblem::Unreadable { .. }) => {
                !self.host.is_local() && document.source == document.path
            }
            Some(DiskProblem::Relinked { .. } | DiskProblem::NotText { .. }) => false,
        };
        document.dirty && !(found_again && self.copy_place(document).is_some())
    }

    /// The copy of the unsaved text, which has been given all of it. None
    /// without unsaved text, or where it can't be kept.
    fn unsaved_copy(&self) -> Option<&UnsavedCopy> {
        let DocumentState::Editable(document) = &self.document else {
            return None;
        };
        if !document.dirty && document.durability_warning().is_none() {
            return None;
        }
        let place = self.copy_place(document)?;
        document
            .unsaved_copy
            .take(place, document.edited_version(), document.revision, || {
                Edits {
                    text: document.content.text_snapshot().into(),
                    saving: match &document.active_save {
                        Some(save) => Some(Saving::Text(save.snapshot_source.clone().into())),
                        // One whose answer was lost may still have landed.
                        None => document
                            .device_unconfirmed
                            .last()
                            .map(|(_, text)| Saving::Version(*text)),
                    },
                }
            });
        Some(&document.unsaved_copy)
    }

    fn timed_save_task(&mut self, card: CardId) -> Task<RepositoryAction> {
        let Some(revision) = self.auto_save_revision() else {
            self.auto_save_pending = None;
            return Task::none();
        };
        if self.auto_save_pending == Some((self.generation, revision)) {
            return Task::none();
        }
        let Some(due) = self.schedule_auto_save(card, revision) else {
            return Task::none();
        };
        cosmic::task::future(async move {
            tokio::time::sleep(Duration::from_millis(800)).await;
            due
        })
    }

    /// Makes the automatic save of the current edits due now rather than
    /// after the idle delay, as leaving the file does. The save goes through
    /// the host as a timed one would, as [`RepositoryAction::AutoSaveDue`],
    /// and the timer already waiting is retired.
    pub fn auto_save_now(&mut self, card: CardId) -> Task<RepositoryAction> {
        self.auto_save_revision()
            .and_then(|revision| self.schedule_auto_save(card, revision))
            .map_or_else(Task::none, Task::done)
    }

    pub(super) fn schedule_auto_save(
        &mut self,
        card: CardId,
        revision: u64,
    ) -> Option<RepositoryAction> {
        let selected = self.selected.as_ref()?;
        let identity = self.current_identity(card, selected.path.clone());
        self.auto_save_pending = Some((self.generation, revision));
        self.next_auto_save_ticket = self.next_auto_save_ticket.wrapping_add(1);
        Some(RepositoryAction::AutoSaveDue {
            identity,
            revision,
            ticket: self.next_auto_save_ticket,
        })
    }

    /// Holds an open asked for while this buffer blocks navigation. When its
    /// save alone stands in the way, the save is started now and the open
    /// follows it; anything that needs the reader refuses the open, as before.
    pub(super) fn defer_open(&mut self, open: RepositoryAction) -> Task<RepositoryAction> {
        if !self.save_releases_navigation() {
            return Task::none();
        }
        let card = open.card();
        self.deferred_open = Some((self.generation, open));
        self.auto_save_now(card)
    }

    /// Runs the deferred open once its save has landed, or drops it when the
    /// save failed or met something the reader has to resolve.
    /// `save_finished` says whether a save has just ended.
    pub(super) fn resume_deferred_open(&mut self, save_finished: bool) -> Task<RepositoryAction> {
        let Some((generation, _)) = &self.deferred_open else {
            return Task::none();
        };
        if *generation != self.generation {
            self.deferred_open = None;
            return Task::none();
        }
        if !self.blocks_navigation() {
            let (_, open) = self.deferred_open.take().expect("checked above");
            return self.update_inner(open);
        }
        if !self.save_releases_navigation() {
            self.deferred_open = None;
            return Task::none();
        }
        if !save_finished || self.is_saving() {
            return Task::none();
        }
        // Edits made while the save ran are saved too, rather than after the
        // idle delay.
        let card = self.deferred_open.as_ref().expect("checked above").1.card();
        self.auto_save_now(card)
    }

    /// Whether saving alone stands between this buffer and leaving it: its
    /// edits are waiting only for autosave, or a save of them is running,
    /// and nothing needs the reader, such as a conflict, a failed save or a
    /// durability warning. Leaving can then wait for the save rather than
    /// refuse.
    pub fn save_releases_navigation(&self) -> bool {
        !self.has_editor_recovery()
            && matches!(&self.document, DocumentState::Editable(document)
                if !document.conflict
                    && document.error.is_none()
                    && document.durability_warning().is_none()
                    && (self.is_saving() || (self.auto_save && document.dirty)))
    }

    pub fn request_save(&mut self, card: CardId, overwrite: bool) -> Task<RepositoryAction> {
        let mut overwrite = overwrite;
        // Save is an editing boundary even when the current bytes are already
        // saved, or a background write currently prevents starting a new one.
        if let DocumentState::Editable(document) = &mut self.document {
            document.history.seal();
            // The reader was asked about the file's permissions, not about
            // newer text in it, which is still a conflict.
            if overwrite && document.write_protection == WriteProtection::Refused {
                document.write_protection = WriteProtection::Allowed;
                overwrite = document.conflict;
            }
        }
        self.request_save_inner(card, overwrite)
    }

    /// Saves without changing what the pane shows: a reader saving from
    /// Preview stays in Preview. Only a failed or conflicting save reveals the
    /// editor, when its result arrives, so the reader can recover the buffer.
    pub(super) fn request_save_inner(
        &mut self,
        card: CardId,
        overwrite: bool,
    ) -> Task<RepositoryAction> {
        self.request_save_with_writer(card, overwrite, crate::editor::retained_save::save_file_at)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn request_save_with_sync_warning_for_test(
        &mut self,
        card: CardId,
    ) -> Task<RepositoryAction> {
        self.request_save_with_writer(card, false, |root, path, text, hash, overwrite, context| {
            crate::editor::retained_save::save_file_with_cleanup_warning_at(
                root,
                path,
                text,
                hash,
                overwrite,
                context,
                |_, _| Ok(()),
            )
        })
    }

    pub(super) fn request_save_with_writer(
        &mut self,
        card: CardId,
        overwrite: bool,
        write: impl FnOnce(
            &crate::fs_safety::Root,
            &Path,
            &str,
            blake3::Hash,
            bool,
            &crate::filesystem_recovery_context::FilesystemRecoveryContext,
        ) -> Result<
            crate::editor::retained_save::RetainedSaveOutcome,
            crate::editor::retained_save::RetainedSaveError,
        > + Send
        + 'static,
    ) -> Task<RepositoryAction> {
        self.clear_resolved_operation_recovery();
        if self.has_editor_recovery() || self.save_follows_refactor() {
            return Task::none();
        }
        if !overwrite
            && let DocumentState::Editable(document) = &mut self.document
            && document.older_than_file() == Some(DiskVersionOrigin::Recovered)
            && document.disk_problem != Some(DiskProblem::Deleted)
        {
            // The edits were made to an older file, so writing them takes a
            // choice, as for a file that changed while it was open.
            document.error = Some(match &document.disk_problem {
                Some(DiskProblem::Unreadable { cause }) => cause.clone(),
                _ => SAVE_CONFLICT.into(),
            });
            document.error_from_document_watch = false;
            return Task::none();
        }
        if let FileHost::Device(device) = &self.host {
            return self.request_device_save(card, overwrite, device.clone());
        }
        // A file created again replaces nothing, so it needs no attested
        // read of what is there, which a Reload that found nothing can't give.
        let recreate = matches!(&self.document, DocumentState::Editable(document)
            if document.deleted_on_disk());
        let attested = self.original_read_attested;
        let linked = self.saves_elsewhere();
        let Some(root) = self
            .original_editor_root
            .clone()
            .filter(|_| attested || recreate)
        else {
            if let DocumentState::Editable(document) = &mut self.document {
                document.error = Some(
                    "The original read root is unavailable; reopen this file before saving.".into(),
                );
                document.error_from_document_watch = false;
            }
            return Task::none();
        };
        let Some((window, known)) = self
            .save_recovery_window
            .clone()
            .zip(self.known_checkout_paths.clone())
        else {
            if let DocumentState::Editable(document) = &mut self.document {
                document.error = Some("File recovery custody is unavailable; the save was refused before changing files.".into());
                document.error_from_document_watch = false;
            }
            return Task::none();
        };
        let (ask_first, executable) = match &self.document {
            DocumentState::Editable(document) => (
                document.write_protection != WriteProtection::Allowed,
                document.executable,
            ),
            _ => (true, 0),
        };
        let (
            path,
            destination,
            text,
            disk_hash,
            revision,
            history_revision,
            basis,
            snapshot_source,
        ) = match &self.document {
            DocumentState::Editable(document)
                if (document.dirty || document.durability_warning().is_some() || recreate)
                    && document.active_save.is_none() =>
            {
                (
                    document.path.clone(),
                    document.source.clone(),
                    document.content.text(),
                    document.disk_hash,
                    document.revision,
                    document.history.revision(),
                    document.history.basis().cloned(),
                    document.content.text_snapshot(),
                )
            }
            _ => return Task::none(),
        };
        let operation = match crate::operation_recovery::begin_operation(
            &window,
            self.descriptor.worktree.clone(),
            root.clone(),
        ) {
            Ok(operation) => operation,
            Err(error) => {
                if let DocumentState::Editable(document) = &mut self.document {
                    document.error = Some(error);
                    document.error_from_document_watch = false;
                }
                return Task::none();
            }
        };

        // The ticket is about the selected row, which is what a result is
        // matched against; the bytes go where they were read from.
        let identity = self.current_identity(card, path);
        self.next_save_ticket = self.next_save_ticket.wrapping_add(1).max(1);
        let ticket = SaveTicket {
            id: self.next_save_ticket,
            identity: identity.clone(),
            revision,
            history_revision,
            basis,
            snapshot_source,
            snapshot: text.clone(),
        };
        if let DocumentState::Editable(document) = &mut self.document {
            // Background persistence is not a new editing gesture. Its
            // 800 ms debounce can expire inside a one-second typing group;
            // explicit Save seals that group at its public entry point.
            if document.write_protection == WriteProtection::Refused {
                document.write_protection = WriteProtection::Unasked;
            }
            document.active_save = Some(ticket.clone());
            document.error = None;
            document.error_from_document_watch = false;
        }
        let saved_text = text.clone();
        cosmic::task::future(async move {
            // Another file of this worktree may still be being written.
            let turn = operation.turn().await;
            let result = tokio::task::spawn_blocking(move || {
                turn.map_err(crate::editor::retained_save::RetainedSaveError::Io)?;
                operation.start();
                // The file may be there after all: come back, or never gone,
                // where only a link to it broke. An ordinary save takes it,
                // held to the text last read, and creating it anew refuses
                // to replace one nobody has been shown.
                if recreate
                    && (!attested
                        || (overwrite && !linked)
                        || crate::editor::retained_save::target_is_missing(&root, &destination))
                {
                    let result = crate::editor::retained_save::recreate_file_at(
                        &root,
                        &destination,
                        &text,
                        executable,
                    );
                    operation.finish(None);
                    return result;
                }
                if ask_first
                    && crate::editor::retained_save::write_protected(&root, &destination)
                {
                    operation.finish(None);
                    return Err(crate::editor::retained_save::RetainedSaveError::WriteProtected);
                }
                let result =
                    crate::filesystem_recovery_context::FilesystemRecoveryContext::acquire_for_save(
                        &root, &destination, &known,
                    )
                    .map_err(|error| {
                        #[cfg(any(test, feature = "test-support"))]
                        {
                            use std::io::Write as _;
                            let _ = writeln!(
                                std::io::stderr().lock(),
                                "[save-worker-diagnostic] stage=acquire_for_save boundary=Err fd_role=original_source source={:?} destination={:?} raw_errno=not_retained error={}",
                                root.path(),
                                destination,
                                error,
                            );
                        }
                        match error.authority {
                            Some(authority) => {
                                crate::editor::retained_save::RetainedSaveError::Recovery {
                                    message: error.message,
                                    authority,
                                }
                            }
                            None => crate::editor::retained_save::RetainedSaveError::Io(error.message),
                        }
                    })
                    .and_then(|context| {
                        let result = write(
                            &root,
                            &destination,
                            &text,
                            disk_hash,
                            overwrite,
                            &context,
                        );
                        #[cfg(any(test, feature = "test-support"))]
                        if let Err(error) = &result {
                            use std::io::Write as _;
                            let _ = writeln!(
                                std::io::stderr().lock(),
                                "[save-worker-diagnostic] stage=write boundary=Err fd_roles=original_source,recovery_placement source={:?} destination={:?} placement={:?} raw_errno=not_retained error={}",
                                root.path(),
                                destination,
                                context.placement().directory().path(),
                                error,
                            );
                        }
                        crate::editor::retained_save::finish_context(&context, result)
                    })
                    .map_err(|error| match error {
                        crate::editor::retained_save::RetainedSaveError::Io(message)
                            if crate::editor::retained_save::target_is_missing(
                                &root,
                                &destination,
                            ) =>
                        {
                            crate::editor::retained_save::RetainedSaveError::Missing(message)
                        }
                        error => error,
                    });
                let authority = match &result {
                    Ok(outcome) => outcome.recovery_authority(),
                    Err(error) => error.recovery_authority(),
                }
                .cloned();
                operation.finish(authority);
                result
            })
            .await
            .map_err(|error| {
                crate::editor::retained_save::RetainedSaveError::Io(format!(
                    "save worker failed: {error}"
                ))
            })
            .and_then(|result| result);
            RepositoryAction::RetainedSaveFinished {
                identity,
                ticket: ticket.id,
                revision,
                saved_text,
                result,
            }
        })
    }

    /// Saves a device pane's buffer on its device. The device holds the
    /// save to the file the buffer was read from, as a save here is held to
    /// this computer's; there is no crash-recovery copy to take custody of,
    /// because the file it replaces is on the device's disk.
    pub(super) fn request_device_save(
        &mut self,
        card: CardId,
        overwrite: bool,
        device: Arc<dyn DeviceFiles>,
    ) -> Task<RepositoryAction> {
        if !self.original_read_attested {
            if let DocumentState::Editable(document) = &mut self.document {
                document.error = Some("Reopen this file before saving it.".into());
                document.error_from_document_watch = false;
            }
            return Task::none();
        }
        let (
            path,
            destination,
            text,
            disk_hash,
            disk_revision,
            overwrite,
            unconfirmed,
            ask_if_read_only,
            revision,
            history_revision,
            basis,
            snapshot_source,
        ) = match &self.document {
            DocumentState::Editable(document)
                if (document.dirty
                    || document.durability_warning().is_some()
                    || !document.device_unconfirmed.is_empty())
                    && document.active_save.is_none() =>
            {
                // Overwrite replaces the version the reader was shown, so
                // a change made after they looked is a conflict again.
                let (disk_hash, disk_revision, overwrite_current) = match &document.disk_version {
                    Some(DiskVersion {
                        disk_hash,
                        device_revision: Some(revision),
                        ..
                    }) if overwrite => (*disk_hash, Some(*revision), false),
                    _ => (document.disk_hash, document.device_revision, overwrite),
                };
                (
                    document.path.clone(),
                    document.source.clone(),
                    document.content.text(),
                    disk_hash,
                    disk_revision,
                    overwrite_current,
                    document.device_unconfirmed.clone(),
                    document.write_protection != WriteProtection::Allowed,
                    document.revision,
                    document.history.revision(),
                    document.history.basis().cloned(),
                    document.content.text_snapshot(),
                )
            }
            _ => return Task::none(),
        };
        let identity = self.current_identity(card, path);
        self.next_save_ticket = self.next_save_ticket.wrapping_add(1).max(1);
        let ticket = SaveTicket {
            id: self.next_save_ticket,
            identity: identity.clone(),
            revision,
            history_revision,
            basis,
            snapshot_source,
            snapshot: text.clone(),
        };
        if let DocumentState::Editable(document) = &mut self.document {
            if document.write_protection == WriteProtection::Refused {
                document.write_protection = WriteProtection::Unasked;
            }
            document.active_save = Some(ticket.clone());
            document.error = None;
            document.error_from_document_watch = false;
        }
        let save = device_host::DeviceSave {
            worktree: identity.worktree.clone(),
            destination,
            text: text.clone(),
            disk_hash,
            disk_revision,
            unconfirmed,
            overwrite,
            ask_if_read_only,
        };
        cosmic::task::future(async move {
            let saved =
                tokio::task::spawn_blocking(move || device_host::save(device.as_ref(), save))
                    .await
                    .unwrap_or_else(|error| device_host::DeviceSaved {
                        result: Err(FileIoError::Io(format!("save worker failed: {error}"))),
                        revision: None,
                        // Whatever it sent, the file's version is unknown.
                        earlier: EarlierSaves::Pending,
                    });
            RepositoryAction::DeviceSaveFinished {
                identity,
                ticket: ticket.id,
                revision,
                saved_text: text,
                result: saved.result,
                device_revision: saved.revision,
                earlier: saved.earlier,
            }
        })
    }

    /// The shell owns this subscription for every open buffer, including
    /// background tabs. Its identity is the document lifetime, not its path.
    ///
    /// The first change is told at once and later ones at most every 200 ms,
    /// so a file written without pause starts a bounded number of reads. The
    /// channel holds one change, which stands for all that came meanwhile.
    pub fn document_subscription(&self, card: CardId) -> iced::Subscription<RepositoryAction> {
        let Some(watch) = &self.document_watch else {
            return iced::Subscription::none();
        };
        #[derive(Clone)]
        struct Source(CardId, FileWatch);
        impl std::hash::Hash for Source {
            fn hash<H: std::hash::Hasher>(&self, hasher: &mut H) {
                std::hash::Hash::hash(&self.0, hasher);
                std::hash::Hash::hash(&self.1.id(), hasher);
            }
        }
        iced::Subscription::run_with(Source(card, watch.clone()), |source| {
            let card = source.0;
            let watch = source.1.id();
            let receiver = source.1.receiver();
            iced::futures::stream::unfold((receiver, false), move |(receiver, told)| async move {
                if told {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
                receiver.recv().await.ok()?;
                let changed = RepositoryAction::DocumentChanged { card, watch };
                Some((changed, (receiver, true)))
            })
        })
    }

    /// Shows the file's new contents in the open buffer as one undoable edit,
    /// keeping the document, its caret, scroll position and comparisons.
    ///
    /// The working comparison follows the new text the way it follows typing;
    /// the index and committed sides it compares against are unchanged by a
    /// write to the worktree file.
    pub(super) fn reload_in_place(
        &mut self,
        card: CardId,
        text: String,
        disk_hash: blake3::Hash,
    ) -> Task<RepositoryAction> {
        let DocumentState::Editable(document) = &mut self.document else {
            return Task::none();
        };
        let edits = document.reload_from_disk(text, disk_hash);
        self.disk_comparison = None;
        self.push_lsp_edits(edits);
        // Completions and hover answered positions in the replaced text.
        let given_up = self.refactor_heading();
        self.dismiss_editor_results();
        if let Some(heading) = given_up {
            self.say_refactor(heading, "This file changed on disk meanwhile. Try again.");
        }
        self.refresh_find_matches();
        Task::batch([self.markdown_task(card), self.diagram_task(card)])
    }

    /// The comparison with the newer file on disk, while it still compares
    /// the buffer and the disk version the reader is deciding between.
    pub(super) fn current_disk_comparison(&self) -> Option<&DiskComparison> {
        let comparison = self.disk_comparison.as_ref()?;
        let DocumentState::Editable(document) = &self.document else {
            return None;
        };
        (self.accepts_selected(&comparison.identity)
            && comparison.revision == document.revision
            && document
                .disk_version
                .as_ref()
                .is_some_and(|version| version.disk_hash == comparison.disk_hash))
        .then_some(comparison)
    }

    /// Starts comparing the buffer with the newer file on disk, off the UI
    /// thread, and shows the comparison in the editor's place.
    pub(super) fn compare_with_disk(&mut self, card: CardId) -> Task<RepositoryAction> {
        let DocumentState::Editable(document) = &self.document else {
            return Task::none();
        };
        let Some(version) = &document.disk_version else {
            self.disk_comparison = None;
            return Task::none();
        };
        let identity = self.current_identity(card, document.path.clone());
        let (revision, disk_hash) = (document.revision, version.disk_hash);
        let cancellation = CancellationToken::new();
        // A comparison rebuilt for a newer file keeps the reader's place.
        let (viewport, horizontal, scroll_id) = self.disk_comparison.take().map_or_else(
            || (ListViewport::default(), 0.0, widget::Id::unique()),
            |previous| {
                (
                    previous.live_viewport(),
                    previous.live_horizontal(),
                    previous.scroll_id,
                )
            },
        );
        let comparison = |state| DiskComparison {
            identity: identity.clone(),
            revision,
            disk_hash,
            state,
            viewport,
            horizontal,
            scroll_id: scroll_id.clone(),
            scroll_seen: Cell::new(None),
        };
        let snapshot = document.content.text_snapshot();
        if snapshot.len() as u64 > MAX_DIFF_SIDE_BYTES
            || version.text.len() as u64 > MAX_DIFF_SIDE_BYTES
        {
            self.disk_comparison = Some(comparison(DiffState::ready(RenderedDiff::Error(
                "This file is too large to compare. Reload or keep your edits without a comparison."
                    .into(),
            ))));
            return Task::none();
        }
        let before: Arc<str> = Arc::from(version.text.as_str());
        let source = document.source.clone();
        let (syntax_theme, font) = (self.syntax_theme, self.editor_font);
        self.disk_comparison = Some(comparison(DiffState::Loading {
            request: 0,
            cancellation: cancellation.clone(),
        }));
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                let after = snapshot.without_cached_text().text();
                build_document_diff(before, after, &source, syntax_theme, font, &cancellation)
            })
            .await
            .map_err(|error| format!("Diff worker failed: {error}"));
            RepositoryAction::DiskComparisonLoaded {
                identity,
                revision,
                disk_hash,
                result: result.map(|model| model.map(Box::new)),
            }
        })
    }

    pub(super) fn document_read_starts(&mut self) {
        self.document_reading = true;
        self.document_read_outrun = false;
        self.document_read_began = (!self.host.is_local()).then(Instant::now);
    }

    /// Notes that a read of the open file is over. After one that `arrived`,
    /// a large file that keeps changing leaves its device's link to others
    /// for twice as long as that took. A lost device has a wait of its own.
    pub(super) fn document_read_ends(&mut self, arrived: bool) {
        self.document_reading = false;
        let now = Instant::now();
        self.document_rests_until = self
            .document_read_began
            .take()
            .filter(|_| arrived)
            .map(|began| now + now.saturating_duration_since(began) * 2);
    }

    /// Someone asked for the file, so it is read without waiting further.
    pub(super) fn end_document_rest(&mut self) {
        self.document_rests_until = None;
        self.document_rest = None;
    }

    /// Waits until the open file may be read again, once: what the wait ends
    /// with is the watch's word that the file changed.
    fn rest_document(&mut self, card: CardId, watch: uuid::Uuid) -> Option<Task<RepositoryAction>> {
        let left = self
            .document_rests_until?
            .saturating_duration_since(Instant::now());
        if left.is_zero() {
            self.end_document_rest();
            return None;
        }
        if self.document_rest.is_some() {
            return Some(Task::none());
        }
        let (rest, handle) = cosmic::task::future(async move {
            tokio::time::sleep(left).await;
            RepositoryAction::DocumentChanged { card, watch }
        })
        .abortable();
        self.document_rest = Some(handle.abort_on_drop());
        Some(rest)
    }

    pub(super) fn reload_changed_document(&mut self, card: CardId) -> Task<RepositoryAction> {
        if !self.document_reload_pending
            || self.document_reading
            || self.is_saving()
            || self.has_editor_recovery()
        {
            return Task::none();
        }
        let watch = self.document_watch.clone();
        if watch.is_none() && self.host.is_local() {
            return Task::none();
        }
        if let Some(watch) = watch.as_ref().map(FileWatch::id)
            && let Some(rest) = self.rest_document(card, watch)
        {
            return rest;
        }
        let Some(selected) = &self.selected else {
            return Task::none();
        };
        let path = selected.path.clone();
        self.document_reload_pending = false;
        self.document_read_starts();
        let identity = self.current_identity(card, path);
        let retained_source = match &self.document {
            DocumentState::Editable(document)
            | DocumentState::Loading {
                predecessor: Some(document),
            } => Some(document.source.clone()),
            _ => None,
        };
        file_task(
            self.host.clone(),
            identity,
            self.document_tone,
            self.original_editor_root.clone(),
            retained_source,
            watch,
            true,
        )
    }
}
