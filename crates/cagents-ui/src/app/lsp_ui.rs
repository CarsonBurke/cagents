//! Language-server document lifecycle, jump routing, completion acceptance,
//! and inspector actions for [`Cagents`].

use super::*;

pub(super) fn lsp_event_stream(
    source: &LspEventSource,
) -> Pin<Box<dyn cosmic::iced::futures::Stream<Item = LspEvent> + Send + 'static>> {
    Box::pin(cosmic::iced::futures::stream::unfold(
        source.0.clone(),
        |receiver| async move { receiver.recv().await.ok().map(|event| (event, receiver)) },
    ))
}

/// Which position-addressed request the editor asked for.
#[derive(Debug, Clone, Copy)]
pub(super) enum LspRequestKind {
    Completion,
    References,
}

/// What an event leaves for the application to do.
#[derive(Debug)]
pub(super) enum LspEffect {
    /// Go to where a symbol is defined.
    Definition(CardId, Vec<crate::lsp::LspLocation>),
    /// Send on the edits made to the card's buffer.
    Edited(CardId),
    /// Make a rename's or a fix's edits, here and in other files.
    WorkspaceEdit(
        CardId,
        crate::lsp::LspWorkspaceEdit,
        repository_widget::RefactorPurpose,
    ),
}

/// A caret jump waiting for its target file to be the card's open buffer.
#[derive(Debug, Clone)]
pub(super) struct PendingLspJump {
    pub(super) path: PathBuf,
    pub(super) at: LspPosition,
    pub(super) coordinates: LspCoordinates,
}

/// ADE policy and presentation around one buffer's attachment.
#[derive(Debug, Default)]
pub(super) struct LspInspectorState {
    pub(super) context: inspector::LspInspectorContext,
    /// Independent editor buffers cannot share one language-server URI.
    /// Keep the refused buffer editable and let Restart retry after its owner
    /// closes, without registering its text over the other pane's snapshot.
    pub(super) blocked_by_other_buffer: bool,
    /// Absolute path of the card's open buffer, recorded even when no server
    /// claims it. A jump target arrives absolute while the card's file list is
    /// worktree-relative, so this is the only side both can be compared on.
    pub(super) path: Option<PathBuf>,
    /// A failure the user has not dismissed. Outranks `progress`, because an
    /// indexing report arriving a second later must not erase the one message
    /// saying their hover and completions were thrown away.
    pub(super) failure: Option<String>,
    /// The server's current progress report, if it is still working.
    pub(super) progress: Option<String>,
    /// The pane is hibernated and its document is closed at the boundary
    /// while its buffer stays here, so the server can idle out. Hydrating
    /// the pane reopens the buffer as it is then.
    pub(super) dormant: bool,
}

impl LspInspectorState {
    /// Recomputes the single notice the surface renders from the two
    /// independent things that can want it.
    pub(super) fn refresh_notice(&mut self) {
        self.context.notice = self
            .failure
            .clone()
            .map(inspector::LspNotice::Failure)
            .or_else(|| self.progress.clone().map(inspector::LspNotice::Progress));
    }
}

/// Window-wide language-server manager, document-to-card ownership map,
/// per-card inspector state, and parked cross-file jumps.
///
/// Keeping these together guarantees that closing a card, clearing removed
/// worktree documents, or rebuilding the manager on settings changes updates
/// the manager and all three per-card maps atomically.
pub(super) struct State {
    /// The shared language-server client. One manager serves every card; a
    /// session is per project root, not per card, so two cards in one worktree
    /// share the server rather than starting a second copy of it.
    pub(super) manager: LspManager,
    /// Which card owns each open LSP document, so an event that names only a
    /// document reaches the surface that asked for it.
    pub(super) documents: HashMap<LspDocumentId, CardId>,
    /// Results the inspector renders. Owned here rather than by the widget
    /// because they arrive on the manager's channel, not from widget state.
    pub(super) contexts: HashMap<CardId, LspInspectorState>,
    /// A jump whose target file is not the card's open buffer, held until that
    /// file is open. A location's column is only placeable against the text it
    /// indexes, and for a `Utf16` location the text is not even loaded yet, so
    /// the jump waits for the open rather than landing on the wrong column.
    pub(super) pending_jumps: HashMap<CardId, PendingLspJump>,
    pub(super) next_document: u64,
}

impl State {
    pub(super) fn new(manager: LspManager) -> Self {
        Self {
            manager,
            documents: HashMap::new(),
            contexts: HashMap::new(),
            pending_jumps: HashMap::new(),
            next_document: 0,
        }
    }

    pub(super) fn allocate_document(&mut self) -> LspDocumentId {
        let doc = LspDocumentId(self.next_document);
        self.next_document += 1;
        doc
    }

    pub(super) fn document(&self, card: CardId) -> Option<LspDocumentId> {
        self.contexts.get(&card)?.context.attachment.document
    }

    pub(super) fn has_other_buffer(&self, card: CardId, path: &Path) -> bool {
        self.contexts.iter().any(|(other, state)| {
            *other != card
                && state.context.attachment.document.is_some()
                && state.path.as_deref() == Some(path)
        })
    }

    #[cfg(test)]
    pub(super) fn replace_manager(&mut self, manager: LspManager) {
        self.manager = manager;
        self.contexts.clear();
        self.documents.clear();
        self.pending_jumps.clear();
    }

    pub(super) fn replace_from_settings(&mut self, settings: &AppSettings) {
        self.manager.replace_from_settings(settings);
        self.contexts.clear();
        self.documents.clear();
        self.pending_jumps.clear();
    }

    pub(super) fn close_document(
        &mut self,
        card: CardId,
        runtime: Option<&mut repository_widget::RepositoryRuntime>,
    ) {
        if let Some(state) = self.contexts.get_mut(&card) {
            if let Some(doc) = state
                .context
                .attachment
                .close_runtime_document(&mut self.manager, runtime)
            {
                self.documents.remove(&doc);
            }
            // Nothing a document's server reported applies to the next one.
            state.context.clear_server_status();
            state.failure = None;
            state.progress = None;
            state.path = None;
            state.blocked_by_other_buffer = false;
        } else if let Some(runtime) = runtime {
            runtime.set_lsp_document(None);
        }
    }

    pub(super) fn retire_card(
        &mut self,
        card: CardId,
        runtime: Option<&mut repository_widget::RepositoryRuntime>,
    ) {
        self.close_document(card, runtime);
        self.contexts.remove(&card);
        self.pending_jumps.remove(&card);
    }

    /// Apply only exact original IDs the manager actually closed. Returns the
    /// `(card, doc)` pairs whose matching runtime should be detached.
    pub(super) fn clear_removed_documents(
        &mut self,
        closed: &[LspDocumentId],
    ) -> Vec<(CardId, LspDocumentId)> {
        let mut detached = Vec::new();
        for &doc in closed {
            let Some(card) = self.documents.remove(&doc) else {
                continue;
            };
            if let Some(state) = self.contexts.get_mut(&card)
                && state.context.attachment.document == Some(doc)
            {
                *state = LspInspectorState::default();
                self.pending_jumps.remove(&card);
            }
            detached.push((card, doc));
        }
        detached
    }

    pub(super) fn shutdown(&mut self) {
        self.manager.shutdown();
        self.manager.kill_retired_now();
    }
}

impl Cagents {
    pub(super) fn reconcile_completion_intent(&mut self, card: CardId) {
        let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card) else {
            return;
        };
        if let Some(state) = self.lsp_ui.contexts.get_mut(&card) {
            state
                .context
                .attachment
                .reconcile_runtime_completion(&mut self.lsp_ui.manager, runtime);
        }
    }

    /// Hands the card's buffer lifecycle to the language-server manager.
    ///
    /// The widget records what happened to the buffer; nothing in it can talk
    /// to a process. Draining here is what turns those records into protocol
    /// traffic, and it must happen after *every* repository action, because an
    /// `Open` that is never drained leaves a document the server has not been
    /// told about while the application shows results for it.
    pub(super) fn drain_lsp_intents(&mut self, card: CardId) -> Task<Message> {
        self.reconcile_completion_intent(card);
        let (intents, edits, auto_save) = match self.cards.get_mut(&card) {
            Some(CardRuntime::Repository(runtime)) => {
                let updates = editor_assistance::take_runtime_updates(card, runtime);
                (
                    updates.intents,
                    updates.edits,
                    Task::batch([
                        repository_task(updates.auto_save),
                        repository_task(updates.working_diff),
                    ]),
                )
            }
            _ => return Task::none(),
        };
        if intents.is_empty() {
            return auto_save;
        }
        let mut tasks = vec![auto_save];
        for intent in intents {
            match intent {
                // A file that loads into a hibernated pane waits for the pane
                // to come back; hydrating reopens whatever the buffer is then.
                LspIntent::Open { .. } if self.lsp_dormant(card) => {
                    // The buffer the card had is gone, along with its path
                    // and status.
                    self.close_lsp_document(card);
                    self.lsp_ui.contexts.entry(card).or_default().dormant = true;
                }
                LspIntent::Open {
                    absolute_path,
                    worktree,
                    version,
                    text,
                } => tasks.push(self.open_lsp_document(
                    card,
                    &absolute_path,
                    &worktree,
                    version,
                    &text,
                )),
                LspIntent::Change { version, text } => {
                    let Some(state) = self
                        .lsp_ui
                        .contexts
                        .get_mut(&card)
                        .filter(|state| state.context.attachment.document.is_some())
                    else {
                        continue;
                    };
                    let runtime = match self.cards.get_mut(&card) {
                        Some(CardRuntime::Repository(runtime)) => Some(runtime.as_mut()),
                        _ => None,
                    };
                    state.context.attachment.apply_runtime_change(
                        &mut self.lsp_ui.manager,
                        runtime,
                        version,
                        &edits,
                        text,
                        true,
                    );
                }
                LspIntent::Save { text } => {
                    if let Some(state) = self.lsp_ui.contexts.get(&card) {
                        state
                            .context
                            .attachment
                            .save_document(&mut self.lsp_ui.manager, &text);
                    }
                }
                LspIntent::FilesChanged(paths) => self.lsp_ui.manager.files_changed(&paths),
                LspIntent::ConfirmRefactor { purpose, files } => {
                    if let Some(state) = self.lsp_ui.contexts.get_mut(&card)
                        && let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card)
                    {
                        state.context.attachment.confirm_refactor(
                            &mut self.lsp_ui.manager,
                            runtime,
                            purpose,
                            &files,
                        );
                    }
                }
                LspIntent::Close => self.close_lsp_document(card),
            }
        }
        Task::batch(tasks)
    }

    /// Retires everything a closed card held at the language-server boundary.
    ///
    /// Dropping the runtime alone leaves the server holding a document for a
    /// file nobody can see - still analysing it, still publishing diagnostics
    /// for it - and leaves this side's three maps growing for the life of the
    /// session. A card is closed far more often than a file is, so this is the
    /// path that decides whether a long session accumulates dead documents.
    pub(super) fn retire_lsp_card(&mut self, card: CardId) {
        let runtime = match self.cards.get_mut(&card) {
            Some(CardRuntime::Repository(runtime)) => Some(runtime.as_mut()),
            _ => None,
        };
        self.lsp_ui.retire_card(card, runtime);
    }

    pub(super) fn lsp_document(&self, card: CardId) -> Option<LspDocumentId> {
        self.lsp_ui.document(card)
    }

    /// Whether the lifecycle has released, or is releasing, the card.
    pub(super) fn lsp_dormant(&self, card: CardId) -> bool {
        matches!(
            self.lifecycle.state(card),
            Some((_, Residency::Hibernated | Residency::Evicting { .. }))
        )
    }

    /// Closes a hibernated pane's document at the boundary, keeping its buffer.
    ///
    /// A server idles out only once it holds no documents, and admission never
    /// evicts one that does, so a hidden pane left open would keep its server
    /// alive for the whole session and, one worktree at a time, fill the
    /// session cap. Only the protocol copy goes: unsaved edits stay in the
    /// buffer and are what [`Self::resume_lsp_document`] reopens.
    pub(super) fn suspend_lsp_document(&mut self, card: CardId) -> Option<PathBuf> {
        if !matches!(self.cards.get(&card), Some(CardRuntime::Repository(_))) {
            return None;
        }
        let state = self.lsp_ui.contexts.get_mut(&card)?;
        // A file no server claims holds nothing, and its status says so.
        if state.context.attachment.document.is_none() && !state.blocked_by_other_buffer {
            return None;
        }
        let released_path = state
            .context
            .attachment
            .document
            .and_then(|_| state.path.take());
        self.close_lsp_document(card);
        let state = self.lsp_ui.contexts.entry(card).or_default();
        state.dormant = true;
        released_path
    }

    pub(super) fn retry_visible_lsp_document(
        &mut self,
        path: &Path,
        visible: &HashSet<CardId>,
    ) -> Task<Message> {
        let focused = self.workspace.focused();
        let waiter = visible
            .iter()
            .copied()
            .filter(|card| {
                self.lsp_ui.contexts.get(card).is_some_and(|state| {
                    state.blocked_by_other_buffer && state.path.as_deref() == Some(path)
                })
            })
            .min_by_key(|&card| (Some(card) != focused, card));
        match waiter {
            Some(card) => self.resync_lsp_document(card),
            None => Task::none(),
        }
    }

    /// Reopens the document a hibernated pane closed, from the buffer as it
    /// is now.
    pub(super) fn resume_lsp_document(&mut self, card: CardId) -> Task<Message> {
        let Some(state) = self.lsp_ui.contexts.get_mut(&card) else {
            return Task::none();
        };
        if !std::mem::take(&mut state.dormant) {
            return Task::none();
        }
        self.resync_lsp_document(card)
    }

    pub(super) fn resync_lsp_document(&mut self, card: CardId) -> Task<Message> {
        let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card) else {
            return Task::none();
        };
        runtime.resync_lsp();
        self.drain_lsp_intents(card)
    }

    /// Opens `path` at the LSP boundary and answers any jump parked on it.
    pub(super) fn open_lsp_document(
        &mut self,
        card: CardId,
        path: &Path,
        worktree: &Path,
        version: i32,
        text: &repository_widget::LspChangeText,
    ) -> Task<Message> {
        // A previous buffer's document is closed first even without a `Close`
        // intent, because the two are one transition for the user: opening a
        // second file over the first leaves the server holding a document for
        // text nobody is editing, and its diagnostics would keep arriving for
        // a card that has moved on.
        self.close_lsp_document(card);
        let state = self.lsp_ui.contexts.entry(card).or_default();
        state.dormant = false;
        state.path = Some(path.to_path_buf());
        let Some(language) = self.lsp_ui.manager.language_for(path) else {
            // No configured server claims this extension. That is a supported
            // configuration, not a failure, so the surface says the file has
            // no server rather than reporting one that is broken.
            let state = self.lsp_ui.contexts.entry(card).or_default();
            state.context.set_status(LspStatus::Disabled);
            return self.flush_pending_lsp_jump_with_source(card, path, Some(text));
        };
        if self.lsp_ui.has_other_buffer(card, path) {
            let state = self.lsp_ui.contexts.entry(card).or_default();
            state.blocked_by_other_buffer = true;
            state.context.set_status(LspStatus::Unavailable {
                reason: "This file is already open for language tools in another pane. Close it there, then choose Retry here.".into(),
            });
            return self.flush_pending_lsp_jump_with_source(card, path, Some(text));
        }
        let doc = self.lsp_ui.allocate_document();
        let state = self.lsp_ui.contexts.entry(card).or_default();
        let runtime = match self.cards.get_mut(&card) {
            Some(CardRuntime::Repository(runtime)) => Some(runtime.as_mut()),
            _ => None,
        };
        let status = state.context.attachment.open_runtime_document(
            &mut self.lsp_ui.manager,
            OpenDocument {
                id: doc,
                path,
                worktree,
                language,
                version,
                text,
            },
            runtime,
        );
        state.context.set_status(status);
        self.lsp_ui.documents.insert(doc, card);
        self.flush_pending_lsp_jump(card, path)
    }

    /// Apply only exact original IDs the manager actually closed. A retained
    /// buffer or replacement attachment at the same path is never recaptured.
    pub(super) fn clear_removed_lsp_documents(&mut self, closed: &[LspDocumentId]) {
        for (card, doc) in self.lsp_ui.clear_removed_documents(closed) {
            if let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card)
                && runtime.lsp_document() == Some(doc)
            {
                runtime.set_lsp_document(None);
            }
        }
    }

    pub(super) fn close_lsp_document(&mut self, card: CardId) {
        let runtime = match self.cards.get_mut(&card) {
            Some(CardRuntime::Repository(runtime)) => Some(runtime.as_mut()),
            _ => None,
        };
        self.lsp_ui.close_document(card, runtime);
    }

    /// Applies a parked jump now that `path` is the card's open buffer.
    pub(super) fn flush_pending_lsp_jump(&mut self, card: CardId, path: &Path) -> Task<Message> {
        self.flush_pending_lsp_jump_with_source(card, path, None)
    }

    pub(super) fn flush_pending_lsp_jump_with_source(
        &mut self,
        card: CardId,
        path: &Path,
        source: Option<&repository_widget::LspChangeText>,
    ) -> Task<Message> {
        // Taken on *any* open, not only a matching one. A jump is answered by
        // the open it asked for or by nothing: leaving it parked would let the
        // caret be yanked minutes later, when the user opens that file
        // themselves, to a position from an answer they have forgotten asking
        // for and against text that has since changed.
        let Some(jump) = self.lsp_ui.pending_jumps.remove(&card) else {
            return Task::none();
        };
        if jump.path != path {
            return Task::none();
        }
        let at = match jump.coordinates {
            LspCoordinates::Scalar => jump.at,
            // The column arrived in protocol code units because the file was
            // not open when the server answered. It is open now, so the
            // loaded buffer can place it even when another independent pane
            // owns this path's language tools. Never borrow that pane's text.
            LspCoordinates::Utf16 => {
                let converted = if let Some(source) = source {
                    Self::loaded_lsp_scalar_position(source, jump.at)
                } else {
                    let Some(doc) = self.lsp_document(card) else {
                        return Task::none();
                    };
                    self.lsp_ui
                        .manager
                        .scalar_position(doc, jump.at)
                        .map_err(|error| error.to_string())
                };
                match converted {
                    Ok(at) => at,
                    Err(error) => {
                        self.status = Some(
                            TransientNotice::warning(
                                Raised::Asked,
                                "Opened the file, but couldn't move the cursor to the location.",
                            )
                            .with_cause(error),
                        );
                        return Task::none();
                    }
                }
            }
        };
        // Opening the file was the jump; this is where it lands.
        self.land_lsp_caret(card, at, RepositoryRuntime::arrive_at)
    }

    /// Convert only the destination buffer's text, without acquiring an LSP
    /// attachment or serializing a normal native snapshot's other lines.
    pub(super) fn loaded_lsp_scalar_position(
        source: &repository_widget::LspChangeText,
        at: LspPosition,
    ) -> Result<LspPosition, String> {
        editor_assistance::scalar_position_in_text(source, at)
    }

    /// Places the caret and gives the editor the keyboard.
    ///
    /// Moving the caret alone is invisible: an unfocused `text_editor` draws
    /// no caret at all, so a jump into a result would answer the user with a
    /// frame that looks exactly like the one they clicked in.
    pub(super) fn move_lsp_caret(&mut self, card: CardId, at: LspPosition) -> Task<Message> {
        self.land_lsp_caret(card, at, RepositoryRuntime::reveal_position)
    }

    fn land_lsp_caret(
        &mut self,
        card: CardId,
        at: LspPosition,
        land: fn(
            &mut RepositoryRuntime,
            CardId,
            LspPosition,
        ) -> Result<iced::Task<RepositoryAction>, repository_widget::RevealRefusal>,
    ) -> Task<Message> {
        // From Preview or Diff, the buffer comes on screen first: the reader
        // asked to see the line.
        let revealed = match self.cards.get_mut(&card) {
            Some(CardRuntime::Repository(runtime)) => land(runtime, card, at),
            _ => Err(repository_widget::RevealRefusal::NotInBuffer),
        };
        self.reconcile_completion_intent(card);
        match revealed {
            Ok(task) => repository_task(task),
            Err(refusal) => {
                let line = at.line.saturating_add(1);
                match refusal {
                    repository_widget::RevealRefusal::NotInBuffer => {
                        self.status = Some(TransientNotice::warning(
                            Raised::Asked,
                            format!("Line {line} isn't in this file any more."),
                        ));
                    }
                    repository_widget::RevealRefusal::Busy => self.report_wait(
                        Wait::Line(card),
                        TransientNotice::warning(
                            Raised::Asked,
                            format!(
                                "Line {line} can be shown once the file finishes saving or comparing."
                            ),
                        ),
                    ),
                }
                Task::none()
            }
        }
    }

    /// Routes one language-server event onto the card whose document it names.
    pub(super) fn apply_lsp_event(&mut self, event: LspEvent) -> Option<LspEffect> {
        let event = match editor_assistance::route_event(&mut self.lsp_ui.manager, event)? {
            RoutedEvent::Document(event) => event,
            RoutedEvent::Discovery { document, status } => {
                if let Some(card) = self.lsp_ui.documents.get(&document)
                    && let Some(state) = self.lsp_ui.contexts.get_mut(card)
                {
                    state.context.set_status(status);
                }
                return None;
            }
        };
        if matches!(event, LspEvent::Resources { .. } | LspEvent::Status { .. }) {
            for state in self.lsp_ui.contexts.values_mut() {
                if matches!(event, LspEvent::Resources { .. })
                    && let Some(doc) = state.context.attachment.document
                {
                    // A shared session can retire after its last routing document
                    // closed. Refresh every attachment before resolving that identity.
                    let status = self.lsp_ui.manager.status(doc);
                    // Admission can retain a document without a backend (for
                    // example at the session cap). Resource telemetry cannot
                    // replace that actionable refusal with "not configured".
                    let retained_refusal = matches!(status, LspStatus::Disabled)
                        && matches!(
                            state.context.status.as_ref(),
                            Some(LspStatus::Unavailable { .. })
                        )
                        && self.lsp_ui.manager.document_version(doc).is_some();
                    if !retained_refusal {
                        state.context.set_status(status);
                    }
                }
            }
        }
        let doc = event.document();
        // An event for a document that has since been closed has no surface to
        // land on, and diagnostics arrive on every recheck, so this is a map
        // rather than a scan of the open cards.
        let &card = self.lsp_ui.documents.get(&doc)?;
        let state = self.lsp_ui.contexts.get_mut(&card)?;
        let runtime = match self.cards.get_mut(&card) {
            Some(CardRuntime::Repository(runtime)) => Some(runtime.as_mut()),
            _ => None,
        };
        let outcome = state.context.attachment.apply_runtime_event(
            card,
            &mut self.lsp_ui.manager,
            event,
            RuntimeEventPolicy {
                clear_diagnostics_on_desync: false,
            },
            runtime,
        );
        match outcome {
            RuntimeEventOutcome::DiagnosticsUpdated { .. }
            | RuntimeEventOutcome::CompletionsApplied
            | RuntimeEventOutcome::HoverApplied
            | RuntimeEventOutcome::FixesListed
            | RuntimeEventOutcome::Ignored => None,
            RuntimeEventOutcome::Locations {
                definition_jump, ..
            } => definition_jump.map(|items| LspEffect::Definition(card, items)),
            RuntimeEventOutcome::Formatted => Some(LspEffect::Edited(card)),
            RuntimeEventOutcome::WorkspaceEdit { edit, purpose } => {
                Some(LspEffect::WorkspaceEdit(card, edit, purpose))
            }
            RuntimeEventOutcome::Status(status) => {
                // What the server is working on is told again after this, and
                // a server that stopped works on nothing.
                state.progress = None;
                state.refresh_notice();
                state.context.set_status(status);
                None
            }
            RuntimeEventOutcome::Progress(label) => {
                // Progress is transient by definition, so it is shown in the
                // notice slot the surface already has and cleared on `done`
                // rather than accumulating a log nobody dismisses.
                state.progress = label;
                state.refresh_notice();
                None
            }
            RuntimeEventOutcome::ServerMessage(text) => {
                state.failure = Some(text);
                state.refresh_notice();
                None
            }
            RuntimeEventOutcome::RequestFailed(error) => {
                state.failure = Some(error.to_string());
                state.refresh_notice();
                None
            }
            RuntimeEventOutcome::Desynced(error) => {
                // The buffer is intact and the manager has already resent it;
                // transient answers computed against the disagreed text are
                // dropped while standing diagnostics remain version-checked.
                state.failure = Some(format!(
                    "resynchronised with the language server after {error}"
                ));
                state.refresh_notice();
                None
            }
        }
    }

    /// The LSP results to render beside `card`, if it is showing any.
    pub(super) fn lsp_context(&self, card: CardId) -> Option<&inspector::LspInspectorContext> {
        self.lsp_ui.contexts.get(&card).map(|state| &state.context)
    }

    /// Handles the inspector's language-server actions.
    pub(super) fn update_lsp(&mut self, action: InspectorAction) -> Task<Message> {
        match action {
            InspectorAction::JumpToLspDiagnostic { card, at } => {
                let Some(state) = self.lsp_ui.contexts.get(&card) else {
                    return Task::none();
                };
                // Diagnostics are unsolicited and replace each other wholesale,
                // so the list on screen can describe text the buffer has moved
                // past. Jumping into it would land the caret on a line the
                // diagnostic never named.
                if !state
                    .context
                    .attachment
                    .diagnostics_are_current_in(&self.lsp_ui.manager)
                {
                    self.status = Some(TransientNotice::warning(
                        Raised::Asked,
                        "These problems are from an earlier version of the file. They update in a moment.",
                    ));
                    return Task::none();
                }
                self.move_lsp_caret(card, at)
            }
            InspectorAction::JumpToLspLocation {
                card,
                path,
                at,
                coordinates,
            } => self.jump_to_lsp_location(card, path, at, coordinates),
            InspectorAction::RestartLanguageServer(card) => {
                let Some(doc) = self.lsp_document(card) else {
                    if self
                        .lsp_ui
                        .contexts
                        .get(&card)
                        .is_some_and(|state| state.blocked_by_other_buffer)
                    {
                        return self.resync_lsp_document(card);
                    }
                    return Task::none();
                };
                self.lsp_ui.manager.restart(doc);
                if let Some(state) = self.lsp_ui.contexts.get_mut(&card) {
                    // The replacement process republishes from scratch. Keeping
                    // the dead session's diagnostics on screen would show the
                    // user results from a server that no longer exists.
                    state.context.attachment.invalidate_answers();
                    state.context.attachment.clear_diagnostics();
                    state.failure = None;
                    state.progress = None;
                    state.refresh_notice();
                    state.context.details_open = false;
                    state.context.restarting = true;
                    state.context.set_status(self.lsp_ui.manager.status(doc));
                }
                if let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card) {
                    runtime.dismiss_editor_results();
                    runtime.set_editor_diagnostics(Vec::new());
                }
                Task::none()
            }
            InspectorAction::ToggleLanguageServerDetails(card) => {
                if let Some(state) = self.lsp_ui.contexts.get_mut(&card) {
                    state.context.details_open = !state.context.details_open;
                }
                Task::none()
            }
            InspectorAction::DismissLspResults(card) => {
                if let Some(state) = self.lsp_ui.contexts.get_mut(&card) {
                    state.context.attachment.invalidate_answers();
                    state.context.details_open = false;
                    state.failure = None;
                    state.refresh_notice();
                }
                if let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card) {
                    runtime.dismiss_editor_results();
                }
                Task::none()
            }
            other => unreachable!("{other:?} is not a language-server action"),
        }
    }

    pub(super) fn jump_to_lsp_location(
        &mut self,
        card: CardId,
        path: PathBuf,
        at: LspPosition,
        coordinates: LspCoordinates,
    ) -> Task<Message> {
        let open_path = self
            .lsp_ui
            .contexts
            .get(&card)
            .and_then(|state| state.path.clone());
        if open_path.as_deref() == Some(path.as_path()) {
            // Already the open buffer, so the column is placeable now. A
            // `Utf16` location for the open file cannot occur - the manager
            // converts against every document it holds - but it is refused
            // rather than trusted, because placing protocol code units as
            // scalars silently lands the caret in the wrong column.
            return match coordinates {
                LspCoordinates::Scalar => self.move_lsp_caret(card, at),
                LspCoordinates::Utf16 => {
                    let Some(doc) = self.lsp_document(card) else {
                        return Task::none();
                    };
                    match self.lsp_ui.manager.scalar_position(doc, at) {
                        Ok(at) => return self.move_lsp_caret(card, at),
                        Err(error) => {
                            self.status = Some(
                                TransientNotice::warning(
                                    Raised::Asked,
                                    "Couldn't move the cursor to the location.",
                                )
                                .with_cause(error),
                            );
                        }
                    }
                    Task::none()
                }
            };
        }
        // The card's file list is worktree-relative and a location is absolute.
        // A target outside the worktree has no row to open, and the inspector
        // already renders those as inert, so this is a refusal rather than a
        // guess at which repository the path belongs to.
        let worktree = match self.cards.get(&card) {
            Some(CardRuntime::Repository(runtime)) => runtime.descriptor.worktree.clone(),
            _ => return Task::none(),
        };
        let Ok(relative) = path.strip_prefix(&worktree) else {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "That definition is outside this worktree.",
            ));
            return Task::none();
        };
        let relative = relative.to_path_buf();
        // `OpenFile` answers a path the card has no row for by doing nothing,
        // so parking on that open would wait for something that never happens
        // and leave the user with no answer at all. A generated or ignored
        // source inside the worktree is the ordinary way to reach this.
        let openable = match self.cards.get(&card) {
            Some(CardRuntime::Repository(runtime)) => runtime.can_open_file(&relative),
            _ => false,
        };
        if !openable {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                format!("{} isn't in this worktree's file list.", relative.display()),
            ));
            return Task::none();
        }
        self.lsp_ui.pending_jumps.insert(
            card,
            PendingLspJump {
                path,
                at,
                coordinates,
            },
        );
        cosmic::task::message(Message::Repository(RepositoryAction::OpenFile {
            card,
            path: relative,
        }))
    }

    pub(super) fn apply_lsp_completion(
        &mut self,
        card: CardId,
        index: usize,
        target: &repository_widget::CompletionTarget,
    ) -> Task<Message> {
        let Some(state) = self.lsp_ui.contexts.get_mut(&card) else {
            return Task::none();
        };
        let outcome = match self.cards.get_mut(&card) {
            Some(CardRuntime::Repository(runtime)) => state
                .context
                .attachment
                .apply_completion_for_runtime(card, index, target, true, runtime),
            _ => editor_assistance::CompletionApplyOutcome::Rejected,
        };
        match outcome {
            editor_assistance::CompletionApplyOutcome::Missing => Task::none(),
            editor_assistance::CompletionApplyOutcome::ListChanged => {
                // A queued action names the exact publication, document revision and
                // edits the user chose. A label can be reused with different edits.
                self.status = Some(TransientNotice::warning(
                    Raised::Asked,
                    "The suggestions changed, so nothing was inserted.",
                ));
                Task::none()
            }
            editor_assistance::CompletionApplyOutcome::Rejected => {
                self.status = Some(TransientNotice::warning(
                    Raised::Asked,
                    format!("“{}” couldn't be inserted here.", target.item().label),
                ));
                Task::none()
            }
            editor_assistance::CompletionApplyOutcome::Applied => {
                // Applying one candidate makes the rest describe text that no longer
                // exists, and the edit itself produces a `Change` intent that must
                // reach the server before the next request is answered against it.
                self.drain_lsp_intents(card)
            }
        }
    }

    pub(super) fn request_lsp(&mut self, card: CardId, kind: LspRequestKind) -> Task<Message> {
        self.reconcile_completion_intent(card);
        let Some(doc) = self.lsp_document(card) else {
            return Task::none();
        };
        // Both ask about the caret, which only Edit shows: in Preview or
        // Diff a completion would edit text the reader cannot see.
        let at = match self.cards.get(&card) {
            Some(CardRuntime::Repository(runtime)) if runtime.editable_surface_visible() => {
                runtime.cursor_position()
            }
            _ => None,
        };
        let Some(at) = at else {
            return Task::none();
        };
        match kind {
            LspRequestKind::Completion => self
                .lsp_ui
                .contexts
                .entry(card)
                .or_default()
                .context
                .attachment
                .request_completion_for(&mut self.lsp_ui.manager, doc, at),
            LspRequestKind::References => self
                .lsp_ui
                .contexts
                .entry(card)
                .or_default()
                .context
                .attachment
                .request_references_for(&mut self.lsp_ui.manager, doc, at),
        };
        Task::none()
    }

    /// Answers a definition or references request no server can: a server
    /// that is missing, refused or stopped is explained in Problems, and a
    /// file none is set up for in a line. `None` when the request can go
    /// ahead. Only for what the reader asked for by hand; completion while
    /// typing stays silent.
    fn explain_no_language_server(&mut self, card: CardId) -> Option<Task<Message>> {
        let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card) else {
            return None;
        };
        if !runtime.editable_surface_visible() {
            return None;
        }
        match self.lsp_context(card)?.status.as_ref()? {
            LspStatus::Missing { .. }
            | LspStatus::Unavailable { .. }
            | LspStatus::Failed { .. } => {
                Some(self.reveal_context_section(card, context_sections::Section::Problems))
            }
            LspStatus::Disabled if self.lsp_document(card).is_none() => {
                self.status = Some(TransientNotice::warning(
                    Raised::Asked,
                    "No language server is set up for this file.",
                ));
                Some(Task::none())
            }
            LspStatus::Disabled | LspStatus::Starting | LspStatus::Ready => None,
        }
    }

    /// The files editor panes other than `card` hold unsaved edits of.
    fn unsaved_editor_files(&self, card: CardId) -> Vec<PathBuf> {
        self.cards
            .iter()
            .filter(|(other, _)| **other != card)
            .filter_map(|(_, runtime)| match runtime {
                CardRuntime::Repository(runtime) => runtime.unsaved_file(),
                _ => None,
            })
            .collect()
    }

    /// Makes the edits a rename or a fix was answered with.
    pub(super) fn apply_lsp_workspace_edit(
        &mut self,
        card: CardId,
        edit: crate::lsp::LspWorkspaceEdit,
        purpose: repository_widget::RefactorPurpose,
    ) -> Task<Message> {
        if !self.prepare_editor_save(card) {
            if let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card) {
                runtime.dismiss_editor_results();
            }
            return Task::none();
        }
        let unsaved = self.unsaved_editor_files(card);
        let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card) else {
            return Task::none();
        };
        let task = runtime.apply_workspace_edit(card, edit, purpose, unsaved);
        Task::batch([repository_task(task), self.drain_lsp_intents(card)])
    }

    pub(super) fn update_editor_lsp(
        &mut self,
        card: CardId,
        action: repository_widget::EditorLspAction,
    ) -> Task<Message> {
        use repository_widget::EditorLspAction as Action;
        match action {
            Action::Complete => self.request_lsp(card, LspRequestKind::Completion),
            Action::CompleteAt { doc, version, at }
                if matches!(
                    (self.lsp_ui.contexts.get(&card), self.cards.get(&card)),
                    (Some(state), Some(CardRuntime::Repository(runtime)))
                        if state.context.attachment.wants_completion_at(
                            &self.lsp_ui.manager, runtime, doc, version, at,
                        )
                ) =>
            {
                self.request_lsp(card, LspRequestKind::Completion)
            }
            Action::Hover(at) => {
                if let Some(state) = self.lsp_ui.contexts.get_mut(&card) {
                    state
                        .context
                        .attachment
                        .cancel_hover(&mut self.lsp_ui.manager);
                }
                if let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card) {
                    runtime.set_editor_hover(None, at);
                }
                if let Some(at) = at
                    && let Some(doc) = self.lsp_document(card)
                {
                    let _ = self
                        .lsp_ui
                        .contexts
                        .entry(card)
                        .or_default()
                        .context
                        .attachment
                        .request_hover_for(&mut self.lsp_ui.manager, doc, at);
                }
                Task::none()
            }
            Action::Definition(at) => {
                if let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card) {
                    runtime.clear_context_menu_at();
                }
                self.reconcile_completion_intent(card);
                if let Some(explained) = self.explain_no_language_server(card) {
                    return explained;
                }
                let Some(doc) = self.lsp_document(card) else {
                    return Task::none();
                };
                let at = match self.cards.get(&card) {
                    Some(CardRuntime::Repository(runtime))
                        if runtime.editable_surface_visible() =>
                    {
                        at.or_else(|| runtime.cursor_position())
                    }
                    _ => None,
                };
                if let Some(at) = at {
                    let _ = self
                        .lsp_ui
                        .contexts
                        .entry(card)
                        .or_default()
                        .context
                        .attachment
                        .request_definition_for(&mut self.lsp_ui.manager, doc, at);
                }
                Task::none()
            }
            Action::Format => {
                self.reconcile_completion_intent(card);
                if let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card)
                    && let Some(state) = self.lsp_ui.contexts.get_mut(&card)
                {
                    runtime.clear_context_menu_at();
                    state
                        .context
                        .attachment
                        .request_formatting_for(&mut self.lsp_ui.manager, runtime);
                }
                Task::none()
            }
            Action::Refactor(step) => {
                if matches!(step, repository_widget::RefactorAction::Undo)
                    && !self.prepare_editor_save(card)
                {
                    return Task::none();
                }
                let unsaved = self.unsaved_editor_files(card);
                let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card) else {
                    return Task::none();
                };
                let task = self
                    .lsp_ui
                    .contexts
                    .entry(card)
                    .or_default()
                    .context
                    .attachment
                    .refactor(card, &mut self.lsp_ui.manager, runtime, step, unsaved);
                Task::batch([repository_task(task), self.drain_lsp_intents(card)])
            }
            Action::Diagnostics => {
                self.reveal_context_section(card, context_sections::Section::Problems)
            }
            Action::References(at) => {
                if let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card) {
                    runtime.clear_context_menu_at();
                }
                if let Some(explained) = self.explain_no_language_server(card) {
                    self.reconcile_completion_intent(card);
                    return explained;
                }
                let reveal =
                    self.reveal_context_section(card, context_sections::Section::Locations);
                let request = if let Some(at) = at {
                    self.reconcile_completion_intent(card);
                    if let Some(doc) = self.lsp_document(card)
                        && matches!(
                            self.cards.get(&card),
                            Some(CardRuntime::Repository(runtime)) if runtime.editable_surface_visible()
                        )
                    {
                        let _ = self
                            .lsp_ui
                            .contexts
                            .entry(card)
                            .or_default()
                            .context
                            .attachment
                            .request_references_for(&mut self.lsp_ui.manager, doc, at);
                    }
                    Task::none()
                } else {
                    self.request_lsp(card, LspRequestKind::References)
                };
                Task::batch([reveal, request])
            }
            Action::Choose { index, target } => self.apply_lsp_completion(card, index, &target),
            Action::Next(_) | Action::Diagnostic(_) | Action::Dismiss => {
                if matches!(action, Action::Dismiss)
                    && let Some(state) = self.lsp_ui.contexts.get_mut(&card)
                {
                    state
                        .context
                        .attachment
                        .dismiss_editor_popups(&mut self.lsp_ui.manager);
                }
                match self.cards.get_mut(&card) {
                    Some(CardRuntime::Repository(runtime)) => {
                        repository_task(runtime.update(RepositoryAction::Language { card, action }))
                    }
                    _ => Task::none(),
                }
            }
            Action::CompleteAt { .. } => Task::none(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lsp_ui_state_atomic_replace_and_retire_clear_all_tracking_maps() {
        let mut state = State::new(LspManager::new(Vec::new()));
        let card = CardId::new();
        let doc = state.allocate_document();
        assert_eq!(doc, LspDocumentId(0));
        state.documents.insert(doc, card);
        state
            .contexts
            .entry(card)
            .or_default()
            .context
            .attachment
            .document = Some(doc);
        state.pending_jumps.insert(
            card,
            PendingLspJump {
                path: PathBuf::from("/tmp/a.rs"),
                at: LspPosition::new(1, 0),
                coordinates: LspCoordinates::Scalar,
            },
        );

        state.retire_card(card, None);
        assert!(state.documents.is_empty());
        assert!(state.contexts.is_empty());
        assert!(state.pending_jumps.is_empty());

        let doc2 = state.allocate_document();
        assert_eq!(doc2, LspDocumentId(1));
        state.documents.insert(doc2, card);
        state.contexts.entry(card).or_default().path = Some(PathBuf::from("/tmp/b.rs"));
        state.pending_jumps.insert(
            card,
            PendingLspJump {
                path: PathBuf::from("/tmp/b.rs"),
                at: LspPosition::new(2, 0),
                coordinates: LspCoordinates::Scalar,
            },
        );
        state.replace_manager(LspManager::new(Vec::new()));
        assert!(state.documents.is_empty());
        assert!(state.contexts.is_empty());
        assert!(state.pending_jumps.is_empty());
        assert_eq!(state.allocate_document(), LspDocumentId(2));
    }
}
