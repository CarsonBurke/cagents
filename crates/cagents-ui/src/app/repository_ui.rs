//! Dispatch for a repository pane's own actions: editing, saving, review and
//! Git operations started from inside the pane.
use super::*;
use std::ops::ControlFlow;

/// What the workspace projection reads of one editor pane, captured on
/// either side of an action that confines itself to the pane: typing, caret
/// and selection moves, scrolling and the diff, preview and disk comparison
/// viewports.
///
/// The projection reads the pane's card, the file it shows (its chrome
/// title and caption, the source control's selected file, and the worktree
/// protections) and its worktree, and where a saved navigation shows a file
/// (the protections again). Each of those actions arrives once per key,
/// wheel notch or dragged pointer move, so when none of these changed it
/// leaves nothing to project, rather than walking every card the workspace
/// ever held.
#[derive(PartialEq)]
pub(super) struct EditorProjectionInputs {
    card: Option<CardState>,
    selected_path: Option<PathBuf>,
    worktree: PathBuf,
    shows_diff: bool,
    blocks_navigation: bool,
    navigation: Option<(PathBuf, bool)>,
    focused: Option<CardId>,
    cards: usize,
}

impl EditorProjectionInputs {
    /// The editor pane `action` confines itself to, if it is one such action.
    pub(super) fn pane(action: &RepositoryAction) -> Option<CardId> {
        matches!(
            action,
            RepositoryAction::EditorAction { .. }
                | RepositoryAction::EditLines { .. }
                | RepositoryAction::ContextMenuAt { .. }
                | RepositoryAction::ClipboardPasteRead { .. }
                | RepositoryAction::DiffViewport { .. }
                | RepositoryAction::MeasureDiffWrap { .. }
                | RepositoryAction::DiffWrapMeasured { .. }
                | RepositoryAction::DiskComparisonViewport { .. }
                | RepositoryAction::EditorFocus { .. }
        )
        .then(|| action.card())
    }

    /// The inputs for the editor pane `card`; `None` for any other pane.
    pub(super) fn capture(app: &Cagents, card: CardId) -> Option<Self> {
        let Some(CardRuntime::Repository(runtime)) = app.cards.get(&card) else {
            return None;
        };
        Some(Self {
            card: app.card_state(card).cloned(),
            selected_path: runtime.selected_path().map(Path::to_path_buf),
            worktree: runtime.descriptor.worktree.clone(),
            shows_diff: runtime.shows_diff(),
            blocks_navigation: runtime.blocks_navigation(),
            navigation: app
                .durable
                .repository_navigation
                .get(&card)
                .map(|navigation| {
                    (
                        navigation.worktree.clone(),
                        navigation.selected_file.is_some(),
                    )
                }),
            focused: app.workspace.focused(),
            cards: app.durable.cards.len(),
        })
    }
}

impl Cagents {
    /// Gives every open diff the saved choice of whether whitespace counts.
    pub(super) fn update_diff_ignore_whitespace(&mut self) -> Vec<Task<Message>> {
        let ignore = self.settings.diff_ignore_whitespace;
        self.cards
            .iter_mut()
            .filter_map(|(&card, runtime)| {
                let runtime = match runtime {
                    CardRuntime::Repository(runtime) => runtime,
                    CardRuntime::PullRequests(pane) => &mut pane.runtime,
                    _ => return None,
                };
                Some(repository_task(
                    runtime.update_diff_ignore_whitespace(card, ignore),
                ))
            })
            .collect()
    }

    /// Writes `card`'s current editor place to
    /// [`WorkspaceState::repository_navigation`] when it moved, and schedules
    /// a snapshot save so the next [`Self::carry_changes`] carries it at once.
    pub(super) fn note_editor_place(&mut self, card: CardId) -> Task<Message> {
        let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card) else {
            return Task::none();
        };
        let navigation = runtime.navigation();
        if self.durable.repository_navigation.get(&card) == navigation.as_ref() {
            return Task::none();
        }
        let saved = &mut Arc::make_mut(&mut self.durable).repository_navigation;
        if let Some(navigation) = navigation {
            saved.insert(card, navigation);
        } else {
            saved.remove(&card);
        }
        // No view reads where an editor is.
        self.save_snapshot_soon()
    }

    pub(super) fn update_repository(&mut self, action: RepositoryAction) -> Handled {
        // An update takes the window with its unsaved text kept, and would
        // have to wait for a save. This one is due again after it, if the
        // window is still there.
        if self.window_exit.update_prepared
            && matches!(action, RepositoryAction::AutoSaveDue { .. })
        {
            return ControlFlow::Break(cosmic::task::future(async move {
                tokio::time::sleep(Duration::from_secs(1)).await;
                Message::Repository(action)
            }));
        }
        self.retain_repository_operation(&action);
        if matches!(
            &action,
            RepositoryAction::Save { .. } | RepositoryAction::AutoSaveDue { .. }
        ) && !self.prepare_editor_save(action.card())
        {
            if let RepositoryAction::AutoSaveDue {
                identity,
                revision,
                ticket,
            } = &action
                && let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&identity.card)
            {
                runtime.retire_auto_save_due(identity, *revision, *ticket);
            }
            return ControlFlow::Break(Task::none());
        }
        if matches!(
            &action,
            RepositoryAction::Clipboard {
                op: repository_widget::ClipboardOp::Copy | repository_widget::ClipboardOp::Cut,
                ..
            }
        ) {
            chat_ui::invalidate_copy_intent();
        }
        if let RepositoryAction::DiffAnnotations {
            identity,
            review_revision,
            ..
        } = &action
            && !matches!(self.cards.get(&identity.card), Some(CardRuntime::PullRequests(pane)) if pane.review.annotation_revision() == *review_revision)
        {
            return ControlFlow::Break(Task::none());
        }
        if self.modal_is_open() && !action.allowed_while_modal() {
            return ControlFlow::Break(Task::none());
        }
        if let RepositoryAction::CopyDiagnostic { diagnostic, .. } = &action {
            return ControlFlow::Break(chat_ui::copy_saying(
                diagnostic.copy_text(),
                "Copied diagnostic",
            ));
        }
        let card = action.card();
        // Past a file's last change is the next file.
        if let RepositoryAction::NextChange { .. } | RepositoryAction::PreviousChange { .. } =
            &action
        {
            let forward = matches!(action, RepositoryAction::NextChange { .. });
            if let Some(step) = self.step_past_changes(card, forward) {
                return ControlFlow::Continue(step);
            }
        }
        let find_preferences_changed = matches!(
            &action,
            RepositoryAction::FindOptionsChanged { .. }
                | RepositoryAction::PreserveCaseChanged { .. }
        );
        let ignore_whitespace = match &action {
            RepositoryAction::SetDiffIgnoreWhitespace { ignore, .. } => Some(*ignore),
            _ => None,
        };
        let completion_character = match &action {
            RepositoryAction::EditorAction {
                action:
                    repository_widget::EditorAction::Edit(repository_widget::EditorEdit::Insert(
                        character,
                    )),
                ..
            } => Some(*character),
            _ => None,
        };
        let basis_resolved = matches!(action, RepositoryAction::DiffBasisResolved { .. });
        let searched = matches!(action, RepositoryAction::DiffBasisRefreshed { .. });
        let save_finished = matches!(
            action,
            RepositoryAction::SaveFinished { .. }
                | RepositoryAction::DeviceSaveFinished { .. }
                | RepositoryAction::RetainedSaveFinished { .. }
        );
        let saved = matches!(
            &action,
            RepositoryAction::SaveFinished { result: Ok(_), .. }
                | RepositoryAction::DeviceSaveFinished { result: Ok(_), .. }
                | RepositoryAction::RetainedSaveFinished { result: Ok(_), .. }
                | RepositoryAction::WorkspaceEditWritten { result: Ok(()), .. }
        );
        let files_written = matches!(action, RepositoryAction::WorkspaceEditWritten { .. });
        // A refused save is answered too: the file holds what someone else
        // wrote.
        let landed = match &action {
            RepositoryAction::SaveFinished {
                result: Ok(outcome),
                ..
            }
            | RepositoryAction::DeviceSaveFinished {
                result: Ok(outcome),
                ..
            } => matches!(outcome, crate::editor::SaveOutcome::Saved { .. }),
            RepositoryAction::RetainedSaveFinished {
                result: Ok(outcome),
                ..
            } => matches!(outcome.outcome(), crate::editor::SaveOutcome::Saved { .. }),
            _ => false,
        };
        // A parked source-control navigation is answered by the very
        // file list it is waiting on, and only after the card has taken
        // that list.
        let files_loaded = match &action {
            RepositoryAction::FilesLoaded { identity, .. } => Some(identity.clone()),
            _ => None,
        };
        let copy_image = if matches!(action, RepositoryAction::CopyImage { .. }) {
            self.copy_pane_image(card)
        } else {
            Task::none()
        };
        let closing_card = self
            .dialogs
            .dirty_repository_close
            .as_ref()
            .map(|close| close.card);
        let holds_keyboard = self.card_holds_keyboard(card);
        let measures = action.measures_comments();
        let task = match self.cards.get_mut(&card) {
            Some(CardRuntime::Repository(runtime)) => runtime
                .update(action)
                .map(move |action| match action {
                    RepositoryAction::ApplyDiffBasis { card, basis } if basis_resolved => {
                        Message::ResolvedDiffBasis { card, basis }
                    }
                    action => Message::Repository(action),
                })
                .map(cosmic::Action::App),
            // The pane's runtime only ever shows committed content
            // from a fetched range, so the working-tree bookkeeping
            // below (source-control reloads, dirty closes) has
            // nothing to do for it.
            Some(CardRuntime::PullRequests(pane)) => {
                let updated = repository_task(pane.runtime.update(action));
                let read = pane
                    .review
                    .changes_read(card, &pane.runtime)
                    .map(move |action| Message::PullRequestReview { card, action })
                    .map(cosmic::Action::App);
                // Someone typing in another pane, a web page included, goes
                // on there.
                match (holds_keyboard, measures) {
                    (true, true) => updated.chain(read),
                    (true, false) => Task::batch([updated, read]),
                    (false, _) => updated,
                }
            }
            _ => Task::none(),
        };
        if searched {
            self.expedite_device_search();
        }
        if let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card)
            && let Some(reverted) = runtime.take_reverted()
        {
            self.status = Some(TransientNotice::success(
                Raised::Asked,
                format!("Reverted {reverted}"),
            ));
        }
        // Every buffer transition the action caused is recorded on the
        // runtime and has so far reached nothing. Draining here rather
        // than at the individual actions is what makes that true of all
        // of them, including the ones a later action adds.
        let mut tasks = vec![task, copy_image, self.drain_lsp_intents(card)];
        if find_preferences_changed {
            let preferences = match self.cards.get(&card) {
                Some(CardRuntime::Repository(runtime)) => Some(runtime.find_preferences()),
                Some(CardRuntime::PullRequests(pane)) => Some(pane.runtime.find_preferences()),
                _ => None,
            };
            if let Some((options, preserve)) = preferences {
                self.settings.editor_find_options = options;
                self.settings.editor_replace_preserve_case = preserve;
                for (target, runtime) in &mut self.cards {
                    let task = match runtime {
                        CardRuntime::Repository(runtime) => {
                            runtime.update_find_preferences(*target, options, preserve)
                        }
                        CardRuntime::PullRequests(pane) => pane
                            .runtime
                            .update_find_preferences(*target, options, preserve),
                        _ => iced::Task::none(),
                    };
                    tasks.push(repository_task(task));
                }
                tasks.push(self.save_settings_task(false));
            }
        }
        if let Some(ignore) = ignore_whitespace {
            self.settings.diff_ignore_whitespace = ignore;
            // Settings, if open, shows the choice too.
            self.settings_ui
                .draft
                .set(SettingsField::DiffIgnoreWhitespace, ignore.to_string());
            tasks.extend(self.update_diff_ignore_whitespace());
            tasks.push(self.save_settings_task(false));
        }
        tasks.push(self.restore_repository_editor_focus());
        if let Some(character) = completion_character
            && let Some(state) = self.lsp_ui.contexts.get(&card)
            && let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card)
            && let Some(action) =
                state
                    .context
                    .attachment
                    .typed_completion(&self.lsp_ui.manager, runtime, character)
        {
            tasks.push(cosmic::task::future(async move {
                tokio::time::sleep(editor_assistance::COMPLETION_TRIGGER_DELAY).await;
                Message::Repository(RepositoryAction::Language { card, action })
            }));
        }
        let selected_view = match self.cards.get(&card) {
            Some(CardRuntime::Repository(runtime))
                if runtime.descriptor.selected_file.is_some() =>
            {
                Some(runtime.descriptor.clone())
            }
            _ => None,
        };
        let file_name = selected_view
            .as_ref()
            .and_then(|view| view.selected_file.as_deref()?.file_name())
            .map(|name| name.to_string_lossy().into_owned());
        if let Some(view) = selected_view
            && let Some(state) = self.card_state_mut(card)
            && state.kind != CardKind::Repository(view.clone())
        {
            let next = CardKind::Repository(view);
            let file_changed = !crate::workspace_model::views::same_editor_file(&state.kind, &next);
            state.kind = next;
            if file_changed {
                // The pane is called by its file, as one a link opens is.
                let name = file_name.and_then(|name| normalize_card_name(&name));
                if let Some(name) = name {
                    state.title = name.clone();
                    let _ = self.workspace.rename_card(card, name);
                }
                self.shared_views.pending_reveals.remove(&card);
            }
            // Saved now, though it is browsing: unlike where the editor is,
            // the file is part of the pane a shared view holds, and an
            // update to that view arriving before a deferred save would put
            // the previous file back.
            self.persist();
        }
        tasks.push(self.note_editor_place(card));
        if matches!(
            self.cards.get(&card),
            Some(CardRuntime::Repository(runtime)) if !runtime.blocks_navigation()
        ) {
            tasks.push(self.reconcile_released_editor_placement(card));
        }
        self.refresh_retained_editor_change(card);
        // A queued refresh discards this result and advances the list
        // generation. Keep navigation parked until its replacement
        // lands, rather than opening a file without its Git status.
        if files_loaded.as_ref().is_some_and(|identity| {
            identity.path == Path::new(".")
                && matches!(self.cards.get(&card), Some(CardRuntime::Repository(runtime)) if runtime.accepts_file_list(identity))
        }) {
            tasks.push(self.flush_pending_panel_open(card));
        }
        if saved
            && let Some(worktree) = self
                .card_state(card)
                .filter(|state| matches!(state.kind, CardKind::Repository(_)))
                .and_then(|_| self.inspected_directory(card).map(Path::to_path_buf))
        {
            let mut keys = Vec::new();
            if let Some(key) = self
                .sidebar_state
                .active_worktree()
                .filter(|key| key.canonical_path == worktree)
            {
                keys.push(key.clone());
            }
            for key in self.inspector_sources.entries.keys() {
                if key.canonical_path == worktree && !keys.contains(key) {
                    keys.push(key.clone());
                }
            }
            for key in keys {
                tasks.push(self.reload_source_control(&key));
            }
        }
        if save_finished {
            tasks.push(self.stage_after_save_finished(card, landed));
        }
        if (save_finished || files_written) && closing_card == Some(card) {
            tasks.push(self.advance_dirty_close());
        }
        tasks.extend(self.resume_project_channel_deletions());
        if !self.project_ui.closing.is_empty() {
            tasks.push(self.complete_closed_projects());
        }
        ControlFlow::Continue(Task::batch(tasks))
    }
}
