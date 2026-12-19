//! One editor buffer's language-server attachment and result transitions.
//!
//! The shell supplies manager versions and editor intent/caret snapshots, then
//! runs the returned cancellation or presentation effect. Each shell decides
//! which buffers to open and how to present server state.

use std::path::Path;

use crate::{
    lsp::{
        LocationKind, LspCompletionItem, LspDiagnostic, LspDocumentId, LspError, LspEvent,
        LspLanguage, LspLocation, LspManager, LspPosition, LspRequestId, LspStatus, LspTextEdit,
        shift_diagnostics,
    },
    model::CardId,
    repository_widget::{CompletionTarget, LspChangeText, LspIntent, RepositoryRuntime},
};

/// Outcome of attempting to apply a completion item chosen from [`Results::completions`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionApplyOutcome {
    /// The completion was applied to the buffer and standing completions cleared.
    Applied,
    /// No completion existed at the requested index.
    Missing,
    /// The standing completion list changed before the action arrived.
    ListChanged,
    /// The editable surface was hidden (Preview/Diff) or refused the edit.
    Rejected,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Results {
    pub diagnostics: Vec<LspDiagnostic>,
    pub locations: Option<(LocationKind, Vec<LspLocation>)>,
    pub completions: Vec<CompletionTarget>,
}

/// Collect the edits after the buffer publishes the intents they describe.
pub fn take_updates(runtime: &mut RepositoryRuntime) -> (Vec<LspIntent>, Vec<LspTextEdit>) {
    let intents = runtime.take_lsp_intents();
    (intents, runtime.take_lsp_edits())
}

/// Pending LSP intents, incremental edits, and background repository follow-up
/// tasks drained together from a [`RepositoryRuntime`].
pub struct RuntimeUpdates {
    pub intents: Vec<LspIntent>,
    pub edits: Vec<LspTextEdit>,
    pub auto_save: cosmic::iced::Task<crate::repository_widget::RepositoryAction>,
    pub working_diff: cosmic::iced::Task<crate::repository_widget::RepositoryAction>,
}

/// Collects pending LSP intents, incremental edits, and the runtime's
/// `auto_save` and `working_diff` follow-up tasks in one call so every editor
/// host drains all four together.
pub fn take_runtime_updates(card: CardId, runtime: &mut RepositoryRuntime) -> RuntimeUpdates {
    let (intents, edits) = take_updates(runtime);
    RuntimeUpdates {
        intents,
        edits,
        auto_save: runtime.auto_save_task(card),
        working_diff: runtime.working_diff_task(card),
    }
}

/// Maps `F3` / `Shift+F3` (with no primary/alt modifiers) onto the repository
/// widget's `FindNext` / `FindPrevious` action.
pub fn find_next_key_action(
    card: CardId,
    event: &cosmic::iced::keyboard::Event,
) -> Option<crate::repository_widget::RepositoryAction> {
    use cosmic::iced::keyboard;
    let keyboard::Event::KeyPressed {
        key: keyboard::Key::Named(keyboard::key::Named::F3),
        modifiers,
        ..
    } = event
    else {
        return None;
    };
    if modifiers.control() || modifiers.alt() || modifiers.logo() {
        return None;
    }
    Some(if modifiers.shift() {
        crate::repository_widget::RepositoryAction::FindPrevious { card }
    } else {
        crate::repository_widget::RepositoryAction::FindNext { card }
    })
}

/// Maps non-input Find navigation keys (`Escape` when uncaptured, `F3`, and
/// `Shift+F3`) onto the matching [`crate::repository_widget::RepositoryAction`].
pub fn find_key_action(
    card: CardId,
    event: &cosmic::iced::keyboard::Event,
    captured: bool,
) -> Option<crate::repository_widget::RepositoryAction> {
    if let Some(action) = find_next_key_action(card, event) {
        return Some(action);
    }
    use cosmic::iced::keyboard;
    let keyboard::Event::KeyPressed {
        key: keyboard::Key::Named(keyboard::key::Named::Escape),
        modifiers,
        ..
    } = event
    else {
        return None;
    };
    if captured || modifiers.control() || modifiers.alt() || modifiers.logo() {
        return None;
    }
    Some(crate::repository_widget::RepositoryAction::CloseFind { card })
}

pub struct OpenDocument<'a> {
    pub id: LspDocumentId,
    pub path: &'a Path,
    pub worktree: &'a Path,
    pub language: LspLanguage,
    pub version: i32,
    pub text: &'a LspChangeText,
}

pub enum RoutedEvent {
    Discovery {
        document: LspDocumentId,
        status: LspStatus,
    },
    Document(LspEvent),
}

/// Resolve manager-scoped delivery before a shell looks up the owning buffer.
pub fn route_event(manager: &mut LspManager, event: LspEvent) -> Option<RoutedEvent> {
    if !manager.event_is_current(&event) {
        return None;
    }
    match event {
        LspEvent::RootDiscovered { doc, ticket, root } => manager
            .finish_discovery(doc, ticket, root)
            .map(|status| RoutedEvent::Discovery {
                document: doc,
                status,
            }),
        event => Some(RoutedEvent::Document(event)),
    }
}

pub enum DocumentUpdate {
    Diagnostics,
    Completions(Vec<LspCompletionItem>),
    Other(LspEvent),
}

/// Shell-specific presentation policy passed into
/// [`AttachmentState::apply_runtime_event`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeEventPolicy {
    /// Whether received completions open an inline popup (`cagents-ui`) or
    /// populate the standalone completion list (`ceditor`).
    pub inline_completion_popup: bool,
    /// Whether hover requires the editor caret to still match the request
    /// position when the response arrives.
    pub hover_requires_caret_match: bool,
    /// Whether `DocumentDesynced` clears standing diagnostics (`ceditor`) or
    /// preserves them to be refused by version at point of use (`cagents-ui`).
    pub clear_diagnostics_on_desync: bool,
}

/// Outcome of routing one document-scoped [`LspEvent`] through
/// [`AttachmentState::apply_runtime_event`].
#[derive(Debug, Clone, PartialEq)]
pub enum RuntimeEventOutcome {
    /// Diagnostics were accepted and applied to `runtime` (when supplied).
    DiagnosticsUpdated { has_diagnostics: bool },
    /// Completions were accepted and published to `runtime` (when supplied).
    CompletionsApplied,
    /// Hover arrived and was evaluated against `runtime` (when supplied).
    HoverApplied,
    /// Locations arrived and were stored in [`Results::locations`].
    /// `definition_jump` is `Some` when an active go-to-definition navigation
    /// request matched.
    Locations {
        kind: LocationKind,
        definition_jump: Option<Vec<LspLocation>>,
    },
    /// Server status changed for this document.
    Status(LspStatus),
    /// Server progress changed (`Some(label)` while active, `None` when done).
    Progress(Option<String>),
    /// A non-cancelled request failed.
    RequestFailed(LspError),
    /// The buffer desynchronized; standing answers and runtime overlays (plus
    /// diagnostics when `clear_diagnostics_on_desync` is set) have already
    /// been cleared.
    Desynced(LspError),
    /// No shell action needed (unmatched document, stale response, cancelled
    /// request, or resource telemetry).
    Ignored,
}

/// One buffer's language-server results, with the buffer version each describes.
///
/// A server answers the text it was given. Keeping the version beside the
/// answer is what lets a stale one be refused instead of applied to text that
/// has since moved: a caret jump to a line that no longer exists, or a
/// completion whose edit range describes characters the user has already
/// replaced, are both silent corruptions, and neither is recoverable by
/// looking at the answer alone.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AttachmentState {
    pub results: Results,
    /// The document, once opened. `None` while no file is open, or when no
    /// configured server claims this file's extension, or another independent
    /// buffer already owns its language-server attachment.
    pub document: Option<LspDocumentId>,
    /// The version the diagnostics were computed for, as the manager stamped
    /// them. Compared against the manager's document version and never against
    /// a count of this side's own: the manager re-opens a document on a
    /// restart, a crash-respawn, or a second buffer opening the same file, and
    /// none of those are edits this side made.
    diagnostics_version: Option<i32>,
    completion_request: Option<(LspRequestId, LspPosition)>,
    /// Last observed runtime intent; a request is captured against this value.
    completion_intent: u64,
    hover_request: Option<(LspRequestId, LspPosition)>,
    navigation_request: Option<LspRequestId>,
}

impl AttachmentState {
    #[cfg(test)]
    pub(crate) fn with_results(results: Results) -> Self {
        Self {
            results,
            ..Self::default()
        }
    }

    pub fn open_document(
        &mut self,
        manager: &mut LspManager,
        request: OpenDocument<'_>,
    ) -> LspStatus {
        let OpenDocument {
            id,
            path,
            worktree,
            language,
            version,
            text,
        } = request;
        let status = match text {
            LspChangeText::Text(text) => manager.open(id, path, worktree, language, version, text),
            LspChangeText::Snapshot(source) => {
                manager.open_snapshot(id, path, worktree, language, version, source.clone())
            }
        };
        self.document = Some(id);
        status
    }

    /// Opens `request` in `manager` and attaches the resulting document ID to
    /// `runtime` when supplied.
    pub fn open_runtime_document(
        &mut self,
        manager: &mut LspManager,
        request: OpenDocument<'_>,
        runtime: Option<&mut RepositoryRuntime>,
    ) -> LspStatus {
        let id = request.id;
        let status = self.open_document(manager, request);
        if let Some(rt) = runtime {
            rt.set_lsp_document(Some(id));
        }
        status
    }

    pub fn save_document(&self, manager: &mut LspManager, text: &str) {
        if let Some(doc) = self.document {
            manager.save(doc, text);
        }
    }

    /// Retire the manager document and return its former routing identity.
    pub fn close_document(&mut self, manager: &mut LspManager) -> Option<LspDocumentId> {
        let document = self.document.take();
        if let Some(doc) = document {
            manager.close(doc);
        }
        self.clear_results();
        document
    }

    /// Retires the manager document, drops pending answers, and detaches
    /// `runtime` (clearing its document ID, diagnostics, and hover) when
    /// supplied.
    pub fn close_runtime_document(
        &mut self,
        manager: &mut LspManager,
        runtime: Option<&mut RepositoryRuntime>,
    ) -> Option<LspDocumentId> {
        let document = self.close_document(manager);
        self.invalidate_answers();
        if let Some(rt) = runtime {
            rt.set_lsp_document(None);
            rt.set_editor_diagnostics(Vec::new());
            rt.set_editor_hover(None, None);
        }
        document
    }

    /// Accept result events only for this attachment. The shell places them
    /// in its editor, and handles events that have application-specific effects.
    pub fn apply_event(
        &mut self,
        manager: &LspManager,
        event: LspEvent,
        caret: impl FnOnce() -> Option<LspPosition>,
    ) -> Option<DocumentUpdate> {
        if self.document != Some(event.document()) {
            return None;
        }
        match event {
            LspEvent::Diagnostics {
                doc,
                items,
                version,
            } => self
                .accept_diagnostics(items, version, manager.document_version(doc))
                .then_some(DocumentUpdate::Diagnostics),
            LspEvent::Completion { request, items, .. } => self
                .accept_completion(request, caret())
                .then_some(DocumentUpdate::Completions(items)),
            event => Some(DocumentUpdate::Other(event)),
        }
    }

    /// Retire a request even when a new intent leaves the text/caret unchanged.
    /// The shell cancels the returned request at the manager boundary.
    pub fn reconcile_completion_intent(&mut self, intent: u64) -> Option<LspRequestId> {
        if self.completion_intent == intent {
            return None;
        }
        self.completion_intent = intent;
        self.results.completions.clear();
        self.completion_request.take().map(|(request, _)| request)
    }

    /// Reconcile the editor's current completion intent and cancel any
    /// superseded request at the manager boundary.
    pub fn reconcile_runtime_completion(
        &mut self,
        manager: &mut LspManager,
        runtime: &RepositoryRuntime,
    ) {
        if let Some(request) = self.reconcile_completion_intent(runtime.editor_completion_intent())
        {
            manager.cancel(request);
        }
    }

    /// Drops every answer that describes text the buffer no longer holds.
    ///
    /// Diagnostics are kept and re-dated instead of dropped: the server
    /// replaces them wholesale on its own schedule, and blanking them on each
    /// keystroke would make the list flicker empty while the user typed. They
    /// are refused at the point of use by version rather than erased here.
    pub fn invalidate_answers(&mut self) {
        self.results.locations = None;
        self.results.completions.clear();
        self.completion_request = None;
        self.hover_request = None;
        self.navigation_request = None;
    }

    /// Synchronize the manager before rebasing the standing diagnostics.
    /// Returns the obsolete completion for the shell to cancel if it owns it.
    pub fn synchronize_change(
        &mut self,
        manager: &mut LspManager,
        version: i32,
        edits: &[LspTextEdit],
        text: LspChangeText,
    ) -> Option<LspRequestId> {
        let previous = self.document.and_then(|doc| manager.document_version(doc));
        if let Some(doc) = self.document {
            match text {
                LspChangeText::Text(text) => manager.change(doc, version, edits, &text),
                LspChangeText::Snapshot(source) => {
                    manager.change_snapshot(doc, version, edits, source)
                }
            }
        }
        let synchronized = self.document.and_then(|doc| manager.document_version(doc));
        self.document_changed(previous, synchronized, edits)
    }

    /// Synchronize a buffer edit with the manager, cancel any obsolete
    /// completion request, and update the runtime's diagnostics.
    pub fn synchronize_runtime_change(
        &mut self,
        manager: &mut LspManager,
        runtime: &mut RepositoryRuntime,
        version: i32,
        edits: &[LspTextEdit],
        text: LspChangeText,
    ) {
        if let Some(request) = self.synchronize_change(manager, version, edits, text) {
            manager.cancel(request);
        }
        runtime.set_editor_diagnostics(self.results.diagnostics.clone());
    }

    /// Applies one `LspIntent::Change` against `manager` and `runtime` (when
    /// mounted), cancelling any superseded completion and clearing transient
    /// editor overlays (`dismiss_editor_results` when `dismiss_results` is
    /// `true`, otherwise clearing hover).
    pub fn apply_runtime_change(
        &mut self,
        manager: &mut LspManager,
        runtime: Option<&mut RepositoryRuntime>,
        version: i32,
        edits: &[LspTextEdit],
        text: LspChangeText,
        dismiss_results: bool,
    ) {
        if let Some(rt) = runtime {
            self.synchronize_runtime_change(manager, rt, version, edits, text);
            if dismiss_results {
                rt.dismiss_editor_results();
            } else {
                rt.set_editor_hover(None, None);
            }
        } else if let Some(pending) = self.synchronize_change(manager, version, edits, text) {
            manager.cancel(pending);
        }
    }

    /// Rebase only a current standing set through exact edits. An inexact
    /// transition has no safe coordinate mapping, including for native marks.
    /// Returns the completion request invalidated by the edit.
    pub fn document_changed(
        &mut self,
        previous_version: Option<i32>,
        synchronized_version: Option<i32>,
        edits: &[LspTextEdit],
    ) -> Option<LspRequestId> {
        let completion = self.completion_request.map(|(request, _)| request);
        self.invalidate_answers();
        if !edits.is_empty() && self.diagnostics_are_current(previous_version) {
            shift_diagnostics(&mut self.results.diagnostics, edits);
            self.diagnostics_version = synchronized_version;
        } else {
            self.clear_diagnostics();
        }
        completion
    }

    /// Forget the standing diagnostics, for a buffer whose server will
    /// republish from scratch or whose coordinates can no longer be mapped.
    pub fn clear_diagnostics(&mut self) {
        self.results.diagnostics.clear();
        self.diagnostics_version = None;
    }

    /// Forget everything shown for a closed document. Outstanding request
    /// identities stay; their responses no longer route to this buffer.
    pub fn clear_results(&mut self) {
        self.results = Results::default();
        self.diagnostics_version = None;
    }

    /// Record the completion request answering the caret at `at`.
    pub fn completion_requested(&mut self, request: LspRequestId, at: LspPosition) {
        self.completion_request = Some((request, at));
    }

    /// Issue a completion request at `at` and record it on this attachment.
    pub fn request_completion_for(
        &mut self,
        manager: &mut LspManager,
        doc: LspDocumentId,
        at: LspPosition,
    ) -> LspRequestId {
        let request = manager.request_completion(doc, at);
        self.completion_requested(request, at);
        request
    }

    /// Retire the pending hover so the shell can cancel it before asking again.
    pub fn take_hover_request(&mut self) -> Option<LspRequestId> {
        self.hover_request.take().map(|(request, _)| request)
    }

    /// Cancel any pending hover request at the manager boundary.
    pub fn cancel_hover(&mut self, manager: &mut LspManager) {
        if let Some(request) = self.take_hover_request() {
            manager.cancel(request);
        }
    }

    /// Record the hover request answering the pointer at `at`.
    pub fn hover_requested(&mut self, request: LspRequestId, at: LspPosition) {
        self.hover_request = Some((request, at));
    }

    /// Cancel any previous hover request, issue a new hover request at `at`,
    /// and record it on this attachment.
    pub fn request_hover_for(
        &mut self,
        manager: &mut LspManager,
        doc: LspDocumentId,
        at: LspPosition,
    ) -> LspRequestId {
        self.cancel_hover(manager);
        let request = manager.request_hover(doc, at);
        self.hover_requested(request, at);
        request
    }

    /// Record the definition request whose answer may move the caret.
    pub fn navigation_requested(&mut self, request: LspRequestId) {
        self.navigation_request = Some(request);
    }

    /// Refuse a delayed publication without erasing a newer standing set.
    /// On acceptance the shell copies the set into native editor marks.
    #[must_use]
    pub fn accept_diagnostics(
        &mut self,
        items: Vec<LspDiagnostic>,
        version: i32,
        document_version: Option<i32>,
    ) -> bool {
        if document_version != Some(version) {
            return false;
        }
        self.results.diagnostics = items;
        self.diagnostics_version = Some(version);
        true
    }

    /// The document version the standing diagnostics were published for,
    /// or `None` while the server has published none for this document.
    pub const fn diagnostics_version(&self) -> Option<i32> {
        self.diagnostics_version
    }

    #[cfg(any(test, feature = "test-support"))]
    pub const fn completion_request(&self) -> Option<(LspRequestId, LspPosition)> {
        self.completion_request
    }

    pub const fn diagnostics_are_current(&self, document_version: Option<i32>) -> bool {
        diagnostics_are_current(self.diagnostics_version, document_version)
    }

    /// Whether the standing diagnostics still match `manager`'s current
    /// version for this attachment's document.
    pub fn diagnostics_are_current_in(&self, manager: &LspManager) -> bool {
        let current = self.document.and_then(|doc| manager.document_version(doc));
        self.diagnostics_are_current(current)
    }

    /// Admit only the pending request at its original caret. The shell then
    /// publishes the candidates through the editor and records its targets.
    #[must_use]
    pub fn accept_completion(&mut self, request: LspRequestId, caret: Option<LspPosition>) -> bool {
        if let Some((expected, at)) = self.completion_request
            && request == expected
            && caret == Some(at)
        {
            self.completion_request = None;
            return true;
        }
        false
    }

    /// The shell places a matching hover at the request's captured position.
    pub fn hover_position(&self, request: LspRequestId) -> Option<LspPosition> {
        self.hover_request
            .filter(|(expected, _)| request == *expected)
            .map(|(_, at)| at)
    }

    /// Accepts a matching hover response and displays it on `runtime` if the
    /// editable surface is still visible (and, when `require_caret_match` is
    /// true for caret-triggered hover, the caret is still at the requested
    /// position). Always retires the matching hover request so a late answer
    /// cannot linger.
    pub fn apply_hover_for_runtime(
        &mut self,
        request: LspRequestId,
        markdown: Option<&str>,
        require_caret_match: bool,
        runtime: &mut RepositoryRuntime,
    ) -> bool {
        let Some(at) = self.hover_position(request) else {
            return false;
        };
        let _ = self.take_hover_request();
        if !runtime.editable_surface_visible() {
            return false;
        }
        if require_caret_match && runtime.cursor_position() != Some(at) {
            return false;
        }
        runtime.set_editor_hover(markdown, Some(at));
        true
    }

    /// Publishes received completion items into `runtime` (with or without an
    /// inline popup) and captures their verifiable targets on this attachment.
    pub fn apply_completions_for_runtime(
        &mut self,
        card: CardId,
        items: Vec<LspCompletionItem>,
        inline_popup: bool,
        runtime: &mut RepositoryRuntime,
    ) {
        if inline_popup {
            runtime.set_editor_completions(items);
        } else {
            runtime.set_editor_completion_list(items);
        }
        self.results.completions = runtime.editor_completion_targets(card);
    }

    /// Applies one chosen completion candidate against `runtime`, verifying
    /// that the editable surface is visible and the candidate still matches the
    /// standing completion list.
    pub fn apply_completion_for_runtime(
        &mut self,
        card: CardId,
        index: usize,
        target: &CompletionTarget,
        dismiss_results: bool,
        runtime: &mut RepositoryRuntime,
    ) -> CompletionApplyOutcome {
        let Some(current) = self.results.completions.get(index) else {
            return CompletionApplyOutcome::Missing;
        };
        if current != target {
            return CompletionApplyOutcome::ListChanged;
        }
        if !runtime.editable_surface_visible() || !runtime.apply_completion_target(card, target) {
            return CompletionApplyOutcome::Rejected;
        }
        if dismiss_results {
            runtime.dismiss_editor_results();
        }
        self.results.completions.clear();
        CompletionApplyOutcome::Applied
    }

    /// Clears standing answers, hover, and editor overlays after a
    /// `DocumentDesynced` recovery event, and also clears standing diagnostics
    /// when `clear_diagnostics` is `true`.
    pub fn apply_desync_for_runtime(
        &mut self,
        clear_diagnostics: bool,
        runtime: &mut RepositoryRuntime,
    ) {
        self.invalidate_answers();
        if clear_diagnostics {
            self.clear_diagnostics();
            runtime.set_editor_diagnostics(Vec::new());
        }
        runtime.set_editor_hover(None, None);
        runtime.dismiss_editor_results();
    }

    /// Routes one document-scoped [`LspEvent`] through completion-intent
    /// reconciliation, version/request guards, and runtime presentation updates,
    /// returning the remaining shell-level outcome.
    pub fn apply_runtime_event(
        &mut self,
        card: CardId,
        manager: &mut LspManager,
        event: LspEvent,
        policy: RuntimeEventPolicy,
        runtime: Option<&mut RepositoryRuntime>,
    ) -> RuntimeEventOutcome {
        if self.document != Some(event.document()) {
            return RuntimeEventOutcome::Ignored;
        }
        if let Some(rt) = runtime.as_deref() {
            self.reconcile_runtime_completion(manager, rt);
        }
        let update = self.apply_event(manager, event, || {
            runtime
                .as_deref()
                .and_then(RepositoryRuntime::cursor_position)
        });
        match update {
            None => RuntimeEventOutcome::Ignored,
            Some(DocumentUpdate::Diagnostics) => {
                if let Some(rt) = runtime {
                    rt.set_editor_diagnostics(self.results.diagnostics.clone());
                }
                RuntimeEventOutcome::DiagnosticsUpdated {
                    has_diagnostics: !self.results.diagnostics.is_empty(),
                }
            }
            Some(DocumentUpdate::Completions(items)) => {
                if let Some(rt) = runtime {
                    self.apply_completions_for_runtime(
                        card,
                        items,
                        policy.inline_completion_popup,
                        rt,
                    );
                }
                RuntimeEventOutcome::CompletionsApplied
            }
            Some(DocumentUpdate::Other(event)) => match event {
                LspEvent::RootDiscovered { .. }
                | LspEvent::Diagnostics { .. }
                | LspEvent::Completion { .. }
                | LspEvent::Resources { .. } => RuntimeEventOutcome::Ignored,
                LspEvent::Hover {
                    request, markdown, ..
                } => {
                    if let Some(rt) = runtime {
                        self.apply_hover_for_runtime(
                            request,
                            markdown.as_deref(),
                            policy.hover_requires_caret_match,
                            rt,
                        );
                    }
                    RuntimeEventOutcome::HoverApplied
                }
                LspEvent::Locations {
                    kind,
                    items,
                    request,
                    ..
                } => {
                    let definition_jump = (kind == LocationKind::Definition
                        && self.accept_navigation(request))
                    .then(|| items.clone());
                    self.results.locations = Some((kind, items));
                    RuntimeEventOutcome::Locations {
                        kind,
                        definition_jump,
                    }
                }
                LspEvent::Status { status, .. } => RuntimeEventOutcome::Status(status),
                LspEvent::Progress { progress, .. } => {
                    let label = (!progress.done).then(|| {
                        let detail = progress
                            .title
                            .or(progress.message)
                            .unwrap_or_else(|| progress.token.clone());
                        match progress.percentage {
                            Some(percent) => format!("{detail} ({percent}%)"),
                            None => detail,
                        }
                    });
                    RuntimeEventOutcome::Progress(label)
                }
                LspEvent::RequestFailed { error, .. } => {
                    if matches!(error, LspError::Cancelled) {
                        RuntimeEventOutcome::Ignored
                    } else {
                        RuntimeEventOutcome::RequestFailed(error)
                    }
                }
                LspEvent::DocumentDesynced { error, .. } => {
                    if let Some(rt) = runtime {
                        self.apply_desync_for_runtime(policy.clear_diagnostics_on_desync, rt);
                    } else {
                        self.invalidate_answers();
                        if policy.clear_diagnostics_on_desync {
                            self.clear_diagnostics();
                        }
                    }
                    RuntimeEventOutcome::Desynced(error)
                }
            },
        }
    }

    /// A definition response can trigger navigation only once, for its request.
    #[must_use]
    pub fn accept_navigation(&mut self, request: LspRequestId) -> bool {
        if self.navigation_request != Some(request) {
            return false;
        }
        self.navigation_request = None;
        true
    }
}

/// Formats a failed or unavailable [`LspStatus`] into a user-facing diagnostic
/// message (preserving full server stderr when present), or `None` for healthy
/// or idle states.
pub fn language_server_failure(status: LspStatus) -> Option<String> {
    match status {
        LspStatus::Missing { program, .. } => Some(format!("`{program}` was not found on PATH")),
        LspStatus::Unavailable { reason } => Some(reason),
        LspStatus::Failed {
            reason,
            stderr_tail,
            ..
        } => {
            if stderr_tail.is_empty() {
                Some(reason)
            } else {
                Some(format!(
                    "{reason}\n\nServer stderr:\n{}",
                    stderr_tail.join("\n")
                ))
            }
        }
        LspStatus::Disabled | LspStatus::Starting | LspStatus::Ready => None,
    }
}

/// Converts a UTF-16 protocol position against `source` into scalar column
/// coordinates without acquiring an LSP attachment or serializing unrelated
/// lines of a native snapshot.
pub fn scalar_position_in_text(
    source: &LspChangeText,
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
        LspChangeText::Text(text) => from_text(text),
        LspChangeText::Snapshot(source) if source.protocol_compatible_lines() => source
            .line(at.line as usize)
            .ok_or_else(outside)
            .and_then(|line| convert(&line.text)),
        LspChangeText::Snapshot(source) => from_text(&source.text()),
    }
}

/// Whether a published diagnostics list still describes the buffer on screen.
///
/// `published` is the version the manager stamped the list with; `document` is
/// the version its snapshot holds now. Both must be known and equal: an
/// unknown document has no diagnostics worth jumping into, and an unstamped
/// list is one this side never received.
const fn diagnostics_are_current(published: Option<i32>, document: Option<i32>) -> bool {
    match (published, document) {
        (Some(published), Some(document)) => published == document,
        _ => false,
    }
}

#[cfg(test)]
mod tests;
