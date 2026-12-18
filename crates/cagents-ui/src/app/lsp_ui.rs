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

impl Cagents {
    pub(super) fn reconcile_completion_intent(&mut self, card: CardId) {
        let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card) else {
            return;
        };
        if let Some(state) = self.lsp_contexts.get_mut(&card) {
            state
                .context
                .attachment
                .reconcile_runtime_completion(&mut self.lsp, runtime);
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
                let (intents, edits) = editor_assistance::take_updates(runtime);
                (
                    intents,
                    edits,
                    Task::batch([
                        repository_task(runtime.auto_save_task(card)),
                        repository_task(runtime.working_diff_task(card)),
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
                    self.lsp_contexts.entry(card).or_default().dormant = true;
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
                        .lsp_contexts
                        .get_mut(&card)
                        .filter(|state| state.context.attachment.document.is_some())
                    else {
                        continue;
                    };
                    let attachment = &mut state.context.attachment;
                    if let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card) {
                        attachment.synchronize_runtime_change(
                            &mut self.lsp,
                            runtime,
                            version,
                            &edits,
                            text,
                        );
                        runtime.dismiss_editor_results();
                    } else if let Some(pending) =
                        attachment.synchronize_change(&mut self.lsp, version, &edits, text)
                    {
                        self.lsp.cancel(pending);
                    }
                }
                LspIntent::Save { text } => {
                    if let Some(state) = self.lsp_contexts.get(&card) {
                        state.context.attachment.save_document(&mut self.lsp, &text);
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
        self.close_lsp_document(card);
        self.lsp_contexts.remove(&card);
        self.lsp_pending_jumps.remove(&card);
    }

    pub(super) fn lsp_document(&self, card: CardId) -> Option<LspDocumentId> {
        self.lsp_contexts.get(&card)?.context.attachment.document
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
        let state = self.lsp_contexts.get_mut(&card)?;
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
        let state = self.lsp_contexts.entry(card).or_default();
        // The reopened document is analysed afresh, so nothing the old one
        // reported still applies to it.
        state.failure = None;
        state.progress = None;
        state.refresh_notice();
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
                self.lsp_contexts.get(card).is_some_and(|state| {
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
        let Some(state) = self.lsp_contexts.get_mut(&card) else {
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
        let state = self.lsp_contexts.entry(card).or_default();
        state.dormant = false;
        state.path = Some(path.to_path_buf());
        let Some(language) = self.lsp.language_for(path) else {
            // No configured server claims this extension. That is a supported
            // configuration, not a failure, so the surface says the file has
            // no server rather than reporting one that is broken.
            let state = self.lsp_contexts.entry(card).or_default();
            state.context.set_status(LspStatus::Disabled);
            return self.flush_pending_lsp_jump_with_source(card, path, Some(text));
        };
        if self.lsp_contexts.iter().any(|(other, state)| {
            *other != card
                && state.context.attachment.document.is_some()
                && state.path.as_deref() == Some(path)
        }) {
            let state = self.lsp_contexts.entry(card).or_default();
            state.blocked_by_other_buffer = true;
            state.context.set_status(LspStatus::Unavailable {
                reason: "This file is already open for language tools in another pane. Close it there, then choose Retry here.".into(),
            });
            return self.flush_pending_lsp_jump_with_source(card, path, Some(text));
        }
        let doc = LspDocumentId(self.next_lsp_document);
        self.next_lsp_document += 1;
        let state = self.lsp_contexts.entry(card).or_default();
        let status = state.context.attachment.open_document(
            &mut self.lsp,
            OpenDocument {
                id: doc,
                path,
                worktree,
                language,
                version,
                text,
            },
        );
        state.context.set_status(status);
        if let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card) {
            runtime.set_lsp_document(Some(doc));
        }
        self.lsp_documents.insert(doc, card);
        self.flush_pending_lsp_jump(card, path)
    }

    /// Apply only exact original IDs the manager actually closed. A retained
    /// buffer or replacement attachment at the same path is never recaptured.
    pub(super) fn clear_removed_lsp_documents(&mut self, closed: &[LspDocumentId]) {
        for &doc in closed {
            let Some(card) = self.lsp_documents.remove(&doc) else {
                continue;
            };
            if let Some(state) = self.lsp_contexts.get_mut(&card)
                && state.context.attachment.document == Some(doc)
            {
                *state = LspInspectorState::default();
                self.lsp_pending_jumps.remove(&card);
            }
            if let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card)
                && runtime.lsp_document() == Some(doc)
            {
                runtime.set_lsp_document(None);
            }
        }
    }

    pub(super) fn close_lsp_document(&mut self, card: CardId) {
        if let Some(state) = self.lsp_contexts.get_mut(&card) {
            if let Some(doc) = state.context.attachment.close_document(&mut self.lsp) {
                self.lsp_documents.remove(&doc);
            }
            state.context.clear_server_status();
            state.path = None;
            state.blocked_by_other_buffer = false;
        }
        if let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card) {
            runtime.set_lsp_document(None);
        }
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
        let Some(jump) = self.lsp_pending_jumps.remove(&card) else {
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
                    self.lsp
                        .scalar_position(doc, jump.at)
                        .map_err(|error| error.to_string())
                };
                match converted {
                    Ok(at) => at,
                    Err(error) => {
                        self.status = Some(TransientNotice::warning(format!(
                            "opened the file, but could not place the caret: {error}"
                        )));
                        return Task::none();
                    }
                }
            }
        };
        self.move_lsp_caret(card, at)
    }

    /// Convert only the destination buffer's text, without acquiring an LSP
    /// attachment or serializing a normal native snapshot's other lines.
    pub(super) fn loaded_lsp_scalar_position(
        source: &repository_widget::LspChangeText,
        at: LspPosition,
    ) -> Result<LspPosition, String> {
        let outside = || {
            format!(
                "line {} UTF-16 character {} is outside this buffer",
                at.line, at.character
            )
        };
        let convert = |line: &str| {
            let line = line.strip_suffix('\r').unwrap_or(line);
            let mut units = 0;
            let mut scalars = 0;
            for character in line.chars() {
                if units == at.character {
                    return Ok(LspPosition::new(at.line, scalars));
                }
                let width = character.len_utf16() as u32;
                if at.character > units && at.character < units + width {
                    return Err(format!(
                        "UTF-16 offset {} on line {} splits a surrogate pair",
                        at.character, at.line
                    ));
                }
                units += width;
                scalars += 1;
            }
            if units == at.character {
                Ok(LspPosition::new(at.line, scalars))
            } else {
                Err(outside())
            }
        };
        let from_text = |text: &str| {
            text.split('\n')
                .nth(at.line as usize)
                .ok_or_else(outside)
                .and_then(convert)
        };
        match source {
            repository_widget::LspChangeText::Text(text) => from_text(text),
            repository_widget::LspChangeText::Snapshot(source)
                if source.protocol_compatible_lines() =>
            {
                source
                    .line(at.line as usize)
                    .ok_or_else(outside)
                    .and_then(|line| convert(&line.text))
            }
            repository_widget::LspChangeText::Snapshot(source) => from_text(&source.text()),
        }
    }

    /// Places the caret and gives the editor the keyboard.
    ///
    /// Moving the caret alone is invisible: an unfocused `text_editor` draws
    /// no caret at all, so a jump into a result would answer the user with a
    /// frame that looks exactly like the one they clicked in.
    pub(super) fn move_lsp_caret(&mut self, card: CardId, at: LspPosition) -> Task<Message> {
        // From Preview or Diff, the buffer comes on screen first: the reader
        // asked to see the line.
        let revealed = match self.cards.get_mut(&card) {
            Some(CardRuntime::Repository(runtime)) => runtime.reveal_position(card, at),
            _ => Err(repository_widget::RevealRefusal::NotInBuffer),
        };
        self.reconcile_completion_intent(card);
        match revealed {
            Ok(task) => repository_task(task),
            Err(refusal) => {
                self.status = Some(TransientNotice::warning(match refusal {
                    repository_widget::RevealRefusal::NotInBuffer => format!(
                        "line {} is not in this file any more",
                        at.line.saturating_add(1)
                    ),
                    repository_widget::RevealRefusal::Busy => format!(
                        "line {} can be shown once the file finishes saving or comparing",
                        at.line.saturating_add(1)
                    ),
                }));
                Task::none()
            }
        }
    }

    /// Routes one language-server event onto the card whose document it names.
    pub(super) fn apply_lsp_event(
        &mut self,
        event: LspEvent,
    ) -> Option<(CardId, Vec<crate::lsp::LspLocation>)> {
        let event = match editor_assistance::route_event(&mut self.lsp, event)? {
            RoutedEvent::Document(event) => event,
            RoutedEvent::Discovery { document, status } => {
                if let Some(card) = self.lsp_documents.get(&document)
                    && let Some(state) = self.lsp_contexts.get_mut(card)
                {
                    state.context.set_status(status);
                }
                return None;
            }
        };
        if matches!(event, LspEvent::Resources { .. } | LspEvent::Status { .. }) {
            for state in self.lsp_contexts.values_mut() {
                if matches!(event, LspEvent::Resources { .. })
                    && let Some(doc) = state.context.attachment.document
                {
                    // A shared session can retire after its last routing document
                    // closed. Refresh every attachment before resolving that identity.
                    let status = self.lsp.status(doc);
                    // Admission can retain a document without a backend (for
                    // example at the session cap). Resource telemetry cannot
                    // replace that actionable refusal with "not configured".
                    let retained_refusal = matches!(status, LspStatus::Disabled)
                        && matches!(
                            state.context.status.as_ref(),
                            Some(LspStatus::Unavailable { .. })
                        )
                        && self.lsp.document_version(doc).is_some();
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
        let &card = self.lsp_documents.get(&doc)?;
        self.reconcile_completion_intent(card);
        let state = self.lsp_contexts.get_mut(&card)?;
        let update = state.context.attachment.apply_event(&self.lsp, event, || {
            match self.cards.get(&card) {
                Some(CardRuntime::Repository(runtime)) => runtime.cursor_position(),
                _ => None,
            }
        });
        let event = match update? {
            DocumentUpdate::Diagnostics => {
                if let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card) {
                    runtime.set_editor_diagnostics(
                        state.context.attachment.results.diagnostics.clone(),
                    );
                }
                return None;
            }
            DocumentUpdate::Completions(items) => {
                if let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card) {
                    state
                        .context
                        .attachment
                        .apply_completions_for_runtime(card, items, true, runtime);
                }
                return None;
            }
            DocumentUpdate::Other(event) => event,
        };
        match event {
            LspEvent::RootDiscovered { .. }
            | LspEvent::Diagnostics { .. }
            | LspEvent::Completion { .. } => unreachable!("handled by editor assistance"),
            LspEvent::Resources { .. } => {}
            LspEvent::Hover {
                request, markdown, ..
            } => {
                if let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card) {
                    state.context.attachment.apply_hover_for_runtime(
                        request,
                        markdown.as_deref(),
                        false,
                        runtime,
                    );
                }
            }
            LspEvent::Locations {
                kind,
                items,
                request,
                ..
            } => {
                let navigation = (kind == crate::lsp::LocationKind::Definition
                    && state.context.attachment.accept_navigation(request))
                .then(|| (card, items.clone()));
                state.context.attachment.results.locations = Some((kind, items));
                return navigation;
            }
            LspEvent::Status { status, .. } => state.context.set_status(status),
            LspEvent::Progress { progress, .. } => {
                // Progress is transient by definition, so it is shown in the
                // notice slot the surface already has and cleared on `done`
                // rather than accumulating a log nobody dismisses.
                state.progress = (!progress.done).then(|| {
                    let detail = progress
                        .title
                        .or(progress.message)
                        .unwrap_or_else(|| progress.token.clone());
                    match progress.percentage {
                        Some(percent) => format!("{detail} ({percent}%)"),
                        None => detail,
                    }
                });
                state.refresh_notice();
            }
            LspEvent::RequestFailed { error, .. } => {
                // A superseded request is the ordinary result of typing while
                // one is in flight, and reporting it would put a warning on
                // screen for every keystroke.
                if !matches!(error, LspError::Cancelled) {
                    state.failure = Some(error.to_string());
                    state.refresh_notice();
                }
            }
            LspEvent::DocumentDesynced { error, .. } => {
                // The buffer is intact and the manager has already resent it;
                // what is gone is every answer and diagnostic computed against
                // the text the two sides disagreed about.
                if let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card) {
                    state.context.attachment.apply_desync_for_runtime(runtime);
                } else {
                    state.context.attachment.invalidate_answers();
                    state.context.attachment.clear_diagnostics();
                }
                state.failure = Some(format!(
                    "resynchronised with the language server after {error}"
                ));
                state.refresh_notice();
            }
        }
        None
    }

    /// The LSP results to render beside `card`, if it is showing any.
    pub(super) fn lsp_context(&self, card: CardId) -> Option<&inspector::LspInspectorContext> {
        self.lsp_contexts.get(&card).map(|state| &state.context)
    }

    /// Handles the inspector's language-server actions.
    pub(super) fn update_lsp(&mut self, action: InspectorAction) -> Task<Message> {
        match action {
            InspectorAction::JumpToLspDiagnostic { card, at } => {
                let Some(state) = self.lsp_contexts.get(&card) else {
                    return Task::none();
                };
                // Diagnostics are unsolicited and replace each other wholesale,
                // so the list on screen can describe text the buffer has moved
                // past. Jumping into it would land the caret on a line the
                // diagnostic never named.
                let current = state
                    .context
                    .attachment
                    .document
                    .and_then(|doc| self.lsp.document_version(doc));
                if !state.context.attachment.diagnostics_are_current(current) {
                    self.status = Some(TransientNotice::warning(
                        "these diagnostics describe an earlier version of the file",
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
                        .lsp_contexts
                        .get(&card)
                        .is_some_and(|state| state.blocked_by_other_buffer)
                    {
                        return self.resync_lsp_document(card);
                    }
                    return Task::none();
                };
                self.lsp.restart(doc);
                if let Some(state) = self.lsp_contexts.get_mut(&card) {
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
                    state.context.set_status(self.lsp.status(doc));
                }
                if let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card) {
                    runtime.dismiss_editor_results();
                    runtime.set_editor_diagnostics(Vec::new());
                }
                Task::none()
            }
            InspectorAction::ToggleLanguageServerDetails(card) => {
                if let Some(state) = self.lsp_contexts.get_mut(&card) {
                    state.context.details_open = !state.context.details_open;
                }
                Task::none()
            }
            InspectorAction::DismissLspResults(card) => {
                if let Some(state) = self.lsp_contexts.get_mut(&card) {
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
            .lsp_contexts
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
                    match self.lsp.scalar_position(doc, at) {
                        Ok(at) => return self.move_lsp_caret(card, at),
                        Err(error) => {
                            self.status = Some(TransientNotice::warning(format!(
                                "could not place the caret: {error}"
                            )));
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
                "that definition is outside this worktree",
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
            self.status = Some(TransientNotice::warning(format!(
                "{} is not in this worktree's file list",
                relative.display()
            )));
            return Task::none();
        }
        self.lsp_pending_jumps.insert(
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
        let Some(state) = self.lsp_contexts.get_mut(&card) else {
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
                    "the completion list changed; nothing was applied",
                ));
                Task::none()
            }
            editor_assistance::CompletionApplyOutcome::Rejected => {
                self.status = Some(TransientNotice::warning(format!(
                    "`{}` could not be applied to this buffer",
                    target.item().label
                )));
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
                .lsp_contexts
                .entry(card)
                .or_default()
                .context
                .attachment
                .request_completion_for(&mut self.lsp, doc, at),
            LspRequestKind::References => self.lsp.request_references(doc, at),
        };
        Task::none()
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
                if self.lsp_document(card) == Some(doc)
                    && self.lsp.document_version(doc) == Some(version)
                    && matches!(self.cards.get(&card), Some(CardRuntime::Repository(runtime)) if runtime.cursor_position() == Some(at)) =>
            {
                self.request_lsp(card, LspRequestKind::Completion)
            }
            Action::Hover(at) => {
                if let Some(state) = self.lsp_contexts.get_mut(&card) {
                    state.context.attachment.cancel_hover(&mut self.lsp);
                }
                if let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card) {
                    runtime.set_editor_hover(None, at);
                }
                if let Some(at) = at
                    && let Some(doc) = self.lsp_document(card)
                {
                    let _ = self
                        .lsp_contexts
                        .entry(card)
                        .or_default()
                        .context
                        .attachment
                        .request_hover_for(&mut self.lsp, doc, at);
                }
                Task::none()
            }
            Action::Definition(at) => {
                let Some(doc) = self.lsp_document(card) else {
                    return Task::none();
                };
                let at = at.or_else(|| match self.cards.get(&card) {
                    Some(CardRuntime::Repository(runtime)) => runtime.cursor_position(),
                    _ => None,
                });
                if let Some(at) = at {
                    let request = self.lsp.request_definition(doc, at);
                    self.lsp_contexts
                        .entry(card)
                        .or_default()
                        .context
                        .attachment
                        .navigation_requested(request);
                }
                Task::none()
            }
            Action::Diagnostics => {
                self.reveal_context_section(card, context_sections::Section::Problems)
            }
            Action::References => {
                let reveal =
                    self.reveal_context_section(card, context_sections::Section::Locations);
                Task::batch([reveal, self.request_lsp(card, LspRequestKind::References)])
            }
            Action::Choose { index, target } => self.apply_lsp_completion(card, index, &target),
            Action::Next(_) | Action::Diagnostic(_) | Action::Dismiss => {
                if matches!(action, Action::Dismiss)
                    && let Some(state) = self.lsp_contexts.get_mut(&card)
                {
                    state.context.attachment.invalidate_answers();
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
