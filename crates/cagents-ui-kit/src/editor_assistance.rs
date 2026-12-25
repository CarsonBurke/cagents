//! One editor buffer's language-server attachment and result transitions.
//!
//! The shell supplies manager versions and editor intent/caret snapshots, then
//! runs the returned cancellation or presentation effect. Each shell decides
//! which buffers to open and how to present server state.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::{
    lsp::{
        LocationKind, LspCompletionItem, LspDiagnostic, LspDocumentId, LspError, LspEvent,
        LspFileText, LspLanguage, LspLocation, LspManager, LspPosition, LspRange, LspRequestId,
        LspStatus, LspTextEdit, LspWorkspaceEdit, shift_diagnostics,
    },
    model::CardId,
    repository_widget::{
        CompletionTarget, EditorLspAction, LspChangeText, LspIntent, RefactorAction,
        RefactorPurpose, RepositoryAction, RepositoryRuntime, TakenFix,
    },
};

/// How long a typed trigger character waits before asking for completions,
/// so a burst of typing asks once, about the text it ends on.
pub const COMPLETION_TRIGGER_DELAY: Duration = Duration::from_millis(150);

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
    /// Completions were accepted and published to `runtime`'s inline popup
    /// (when supplied).
    CompletionsApplied,
    /// Hover arrived and was evaluated against `runtime` (when supplied).
    HoverApplied,
    /// The answer to this buffer's pending definition or references request
    /// arrived and was stored in [`Results::locations`]. `definition_jump` is
    /// `Some` for a definition answer, which the shell navigates to.
    Locations {
        kind: LocationKind,
        definition_jump: Option<Vec<LspLocation>>,
    },
    /// The server's layout was applied to `runtime`: the shell sends the
    /// edits on, as after any other.
    Formatted,
    /// The server offered fixes, which `runtime` shows.
    FixesListed,
    /// The server answered with the edits of a rename or a fix. The shell
    /// hands them to [`RepositoryRuntime::apply_workspace_edit`] with the
    /// files its other panes hold unsaved edits of.
    WorkspaceEdit {
        edit: LspWorkspaceEdit,
        purpose: RefactorPurpose,
    },
    /// Server status changed for this document.
    Status(LspStatus),
    /// Server progress changed (`Some(label)` while active, `None` when done).
    Progress(Option<String>),
    /// The server had an error to show the person.
    ServerMessage(String),
    /// A request this buffer is still waiting on failed for a reason the
    /// user should see. Failures of superseded requests, and the routine
    /// failures [`LspError::is_superseded`] names, are [`Self::Ignored`].
    RequestFailed(LspError),
    /// The buffer desynchronized; standing answers and runtime overlays (plus
    /// diagnostics when `clear_diagnostics_on_desync` is set) have already
    /// been cleared.
    Desynced(LspError),
    /// No shell action needed (unmatched document, a reply to a request
    /// this buffer no longer waits on, a stale or cancelled request, or
    /// resource telemetry).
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
    hover_request: Option<HoverRequest>,
    navigation_request: Option<LspRequestId>,
    references_request: Option<LspRequestId>,
    formatting_request: Option<LspRequestId>,
    refactor_request: Option<(LspRequestId, RefactorRequest)>,
    /// What the rename or fix in hand is about, for as long as the text
    /// stands as it was asked about.
    refactor_about: Option<RefactorAbout>,
    /// The server was shown files for the pending step, to be closed after it.
    files_shown: bool,
}

#[derive(Debug, Clone, PartialEq)]
enum RefactorAbout {
    Symbol(LspPosition),
    Text {
        range: LspRange,
        problems: Vec<LspDiagnostic>,
        /// The fix taken from those offered for it.
        taken: Option<TakenFix>,
    },
}

/// What the pending step of a rename or a fix asked the server.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RefactorRequest {
    Fixes,
    Edit(RefactorPurpose),
    /// The fixes offered now, to take the same one from.
    Again(RefactorPurpose),
}

impl RefactorRequest {
    fn failed(&self) -> String {
        match self {
            Self::Fixes => "Couldn't look for fixes".to_owned(),
            Self::Edit(purpose) | Self::Again(purpose) => purpose.failed(),
        }
    }
}

/// The one hover this buffer is waiting on, and what it was asked about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HoverRequest {
    request: LspRequestId,
    at: LspPosition,
    anchor: HoverAnchor,
}

/// What a hover request describes, which decides whether its answer still
/// applies when it arrives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HoverAnchor {
    /// The symbol under a resting pointer: shown where it was asked about.
    Pointer,
    /// The symbol at the caret: shown only while the caret is still there.
    Caret,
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
            // Closes the files shown for it as well.
            manager.close(doc);
            self.files_shown = false;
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
            rt.close_refactor_popup();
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
        if self.completion_intent != runtime.editor_completion_intent() {
            self.cancel_refactor(manager);
        }
        if let Some(request) = self.reconcile_completion_intent(runtime.editor_completion_intent())
        {
            manager.cancel(request);
        }
        self.hide_files(manager);
    }

    /// Drops every answer that describes text the buffer no longer holds.
    ///
    /// Every pending request is forgotten with it, so a reply that was
    /// already on its way is answered by nothing rather than applied.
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
        self.references_request = None;
        self.formatting_request = None;
        self.refactor_request = None;
        self.refactor_about = None;
    }

    /// Dismisses transient editor popups (hover and completion) and cancels
    /// their in-flight requests without discarding an open locations list or
    /// navigation request.
    pub fn dismiss_editor_popups(&mut self, manager: &mut LspManager) {
        self.cancel_hover(manager);
        self.cancel_refactor(manager);
        if let Some((request, _)) = self.completion_request.take() {
            manager.cancel(request);
        }
        self.results.completions.clear();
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
        let refactor = self.refactor_request.take();
        self.refactor_about = None;
        if let Some(request) = self.synchronize_change(manager, version, edits, text) {
            manager.cancel(request);
        }
        if let Some((request, asked)) = refactor {
            manager.cancel(request);
            runtime.refactor_failed(asked.failed(), &LspError::ContentModified);
        }
        self.hide_files(manager);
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
            // First, so that what a rename or a fix ends with is said under
            // the editor rather than in a popup that goes with it.
            if dismiss_results {
                rt.dismiss_editor_results();
            }
            self.synchronize_runtime_change(manager, rt, version, edits, text);
            if !dismiss_results {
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
        self.hover_request.take().map(|hover| hover.request)
    }

    /// Cancel any pending hover request at the manager boundary.
    pub fn cancel_hover(&mut self, manager: &mut LspManager) {
        if let Some(request) = self.take_hover_request() {
            manager.cancel(request);
        }
    }

    /// Record the hover request answering the pointer at `at`.
    pub fn hover_requested(&mut self, request: LspRequestId, at: LspPosition) {
        self.hover_request = Some(HoverRequest {
            request,
            at,
            anchor: HoverAnchor::Pointer,
        });
    }

    /// Record the hover request answering the caret at `at`; its answer is
    /// shown only while the caret is still there.
    pub fn caret_hover_requested(&mut self, request: LspRequestId, at: LspPosition) {
        self.hover_request = Some(HoverRequest {
            request,
            at,
            anchor: HoverAnchor::Caret,
        });
    }

    /// Cancel any previous hover request, ask about the symbol under the
    /// resting pointer at `at`, and record it on this attachment.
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

    /// As [`Self::request_hover_for`], for the symbol at the caret.
    pub fn request_caret_hover_for(
        &mut self,
        manager: &mut LspManager,
        doc: LspDocumentId,
        at: LspPosition,
    ) -> LspRequestId {
        self.cancel_hover(manager);
        let request = manager.request_hover(doc, at);
        self.caret_hover_requested(request, at);
        request
    }

    /// Record the definition request whose answer may move the caret.
    pub fn navigation_requested(&mut self, request: LspRequestId) {
        self.navigation_request = Some(request);
    }

    /// Ask where the symbol at `at` is defined. Only the newest such request
    /// may navigate; an older one's answer is dropped when it arrives.
    pub fn request_definition_for(
        &mut self,
        manager: &mut LspManager,
        doc: LspDocumentId,
        at: LspPosition,
    ) -> LspRequestId {
        let request = manager.request_definition(doc, at);
        self.navigation_requested(request);
        request
    }

    /// Record the references request whose answer replaces the standing
    /// location list.
    pub fn references_requested(&mut self, request: LspRequestId) {
        self.references_request = Some(request);
    }

    /// Ask for every reference to the symbol at `at`. Only the newest such
    /// request's answer is listed.
    pub fn request_references_for(
        &mut self,
        manager: &mut LspManager,
        doc: LspDocumentId,
        at: LspPosition,
    ) -> LspRequestId {
        let request = manager.request_references(doc, at);
        self.references_requested(request);
        request
    }

    /// Asks for `runtime`'s buffer laid out by its language server.
    pub fn request_formatting_for(
        &mut self,
        manager: &mut LspManager,
        runtime: &mut RepositoryRuntime,
    ) {
        if let Some(doc) = self.document
            && let Some(indentation) = runtime.editor_indentation()
        {
            self.formatting_request = Some(manager.request_formatting(doc, indentation));
        }
    }

    fn cancel_refactor(&mut self, manager: &mut LspManager) {
        if let Some((request, _)) = self.refactor_request.take() {
            manager.cancel(request);
        }
        self.hide_files(manager);
    }

    /// Closes the files the server was shown, unless a step still needs them.
    fn hide_files(&mut self, manager: &LspManager) {
        if self.refactor_request.is_none()
            && std::mem::take(&mut self.files_shown)
            && let Some(doc) = self.document
        {
            manager.hide_files(doc);
        }
    }

    /// Takes a step of renaming a symbol or taking a fix. `unsaved` names the
    /// files other panes hold unsaved edits of.
    pub fn refactor(
        &mut self,
        card: CardId,
        manager: &mut LspManager,
        runtime: &mut RepositoryRuntime,
        action: RefactorAction,
        unsaved: Vec<PathBuf>,
    ) -> cosmic::iced::Task<RepositoryAction> {
        use cosmic::iced::Task;
        runtime.clear_context_menu_at();
        let doc = match action {
            RefactorAction::Undo => return runtime.undo_workspace_edit(card, unsaved),
            RefactorAction::CloseNotice => {
                runtime.close_refactor_notice();
                return runtime.focus_editor(card);
            }
            _ => self.document,
        };
        let Some(doc) = doc else {
            runtime.say_refactor(
                "No language server for this file",
                "Renaming and fixes come from the file's language server.",
            );
            return Task::none();
        };
        match action {
            RefactorAction::StartRename(at) => {
                self.cancel_refactor(manager);
                runtime.start_rename(card, at)
            }
            RefactorAction::RenameInput(name) => {
                self.cancel_refactor(manager);
                runtime.set_rename_input(name);
                Task::none()
            }
            RefactorAction::Rename if runtime.rename_is_unchanged() => {
                runtime.dismiss_editor_results();
                runtime.focus_editor(card)
            }
            RefactorAction::Rename => {
                self.reconcile_runtime_completion(manager, runtime);
                if let Some((at, old, new)) = runtime.take_rename_request() {
                    let request = manager.request_rename(doc, at, new.clone());
                    self.refactor_about = Some(RefactorAbout::Symbol(at));
                    self.refactor_request = Some((
                        request,
                        RefactorRequest::Edit(RefactorPurpose::Rename { old, new }),
                    ));
                }
                Task::none()
            }
            RefactorAction::ListFixes(at) => {
                if let Some((range, problems)) = runtime.fix_request(at) {
                    self.reconcile_runtime_completion(manager, runtime);
                    self.cancel_refactor(manager);
                    let request = manager.request_code_actions(doc, range, &problems);
                    self.refactor_request = Some((request, RefactorRequest::Fixes));
                    self.refactor_about = Some(RefactorAbout::Text {
                        range,
                        problems,
                        taken: None,
                    });
                    runtime.wait_for_refactor(
                        "Looking for fixes\u{2026}",
                        RefactorRequest::Fixes.failed(),
                    );
                }
                Task::none()
            }
            RefactorAction::TakeFix { index, list } => {
                self.reconcile_runtime_completion(manager, runtime);
                if let Some(fix) = runtime.take_fix(index, list) {
                    let purpose = fix.purpose.clone();
                    if let Some(RefactorAbout::Text { taken, .. }) = &mut self.refactor_about {
                        let request = manager.request_code_action_edit(doc, &fix.fix);
                        self.refactor_request = Some((request, RefactorRequest::Edit(purpose)));
                        *taken = Some(fix);
                    } else {
                        // The file changed under the list.
                        runtime.refactor_failed(purpose.failed(), &LspError::ContentModified);
                    }
                }
                runtime.focus_editor(card)
            }
            RefactorAction::Undo | RefactorAction::CloseNotice => Task::none(),
        }
    }

    /// Asks again for the edits `purpose` is for, as
    /// [`LspIntent::ConfirmRefactor`] has it.
    pub fn confirm_refactor(
        &mut self,
        manager: &mut LspManager,
        runtime: &mut RepositoryRuntime,
        purpose: RefactorPurpose,
        files: &[LspFileText],
    ) {
        if let Err(error) = self.ask_again(manager, &purpose, files) {
            runtime.refactor_failed(purpose.failed(), &error);
        }
    }

    fn ask_again(
        &mut self,
        manager: &mut LspManager,
        purpose: &RefactorPurpose,
        files: &[LspFileText],
    ) -> Result<(), LspError> {
        let doc = self.document.ok_or(LspError::NoServer)?;
        match (&self.refactor_about, purpose) {
            (Some(RefactorAbout::Symbol(at)), RefactorPurpose::Rename { new, .. }) => {
                manager.show_files(doc, files)?;
                let request = manager.request_rename(doc, *at, new.clone());
                self.refactor_request = Some((request, RefactorRequest::Edit(purpose.clone())));
            }
            (
                Some(RefactorAbout::Text {
                    range,
                    problems,
                    taken: Some(taken),
                }),
                RefactorPurpose::Fix { .. },
            ) => {
                if !taken.distinct {
                    return Err(LspError::AmbiguousFix);
                }
                manager.show_files(doc, files)?;
                let request = manager.request_code_actions(doc, *range, problems);
                self.refactor_request = Some((request, RefactorRequest::Again(purpose.clone())));
            }
            _ => return Err(LspError::ContentModified),
        }
        self.files_shown = true;
        Ok(())
    }

    /// The completion request a typed `character` asks for, deferred by
    /// [`COMPLETION_TRIGGER_DELAY`] and re-checked by
    /// [`Self::wants_completion_at`] when it is due. `None` when the
    /// server does not complete on that character, or the buffer has no
    /// caret or document to ask about.
    #[must_use]
    pub fn typed_completion(
        &self,
        manager: &LspManager,
        runtime: &RepositoryRuntime,
        character: char,
    ) -> Option<EditorLspAction> {
        let doc = self.document?;
        if !manager.completion_trigger(doc, character) {
            return None;
        }
        Some(EditorLspAction::CompleteAt {
            doc,
            version: manager.document_version(doc)?,
            at: runtime.cursor_position()?,
        })
    }

    /// Whether a deferred [`EditorLspAction::CompleteAt`] still describes
    /// this buffer: the same document, unedited since, with the caret where
    /// it was. Typing on, or moving away, makes the request answer nothing
    /// the user is looking at.
    #[must_use]
    pub fn wants_completion_at(
        &self,
        manager: &LspManager,
        runtime: &RepositoryRuntime,
        doc: LspDocumentId,
        version: i32,
        at: LspPosition,
    ) -> bool {
        self.document == Some(doc)
            && manager.document_version(doc) == Some(version)
            && runtime.editable_surface_visible()
            && runtime.cursor_position() == Some(at)
    }

    /// Forget `request` if this buffer is waiting on it, reporting whether
    /// it was. A request the buffer has already moved past (superseded by a
    /// newer one of its kind, or dropped by an edit) is not.
    fn retire_request(&mut self, request: LspRequestId) -> bool {
        if self
            .completion_request
            .is_some_and(|(pending, _)| pending == request)
        {
            self.completion_request = None;
        } else if self
            .hover_request
            .is_some_and(|hover| hover.request == request)
        {
            self.hover_request = None;
        } else if self.navigation_request == Some(request) {
            self.navigation_request = None;
        } else if self.references_request == Some(request) {
            self.references_request = None;
        } else if self.formatting_request == Some(request) {
            self.formatting_request = None;
        } else {
            return false;
        }
        true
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

    /// The definition, references and hover requests this buffer waits on.
    #[cfg(any(test, feature = "test-support"))]
    pub fn pending_requests(
        &self,
    ) -> (
        Option<LspRequestId>,
        Option<LspRequestId>,
        Option<(LspRequestId, LspPosition)>,
    ) {
        (
            self.navigation_request,
            self.references_request,
            self.hover_request.map(|hover| (hover.request, hover.at)),
        )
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
            .filter(|hover| hover.request == request)
            .map(|hover| hover.at)
    }

    /// Accepts a matching hover response and displays it on `runtime` if the
    /// editable surface is still visible (and, for a caret hover, the caret
    /// is still at the requested position). Always retires the matching
    /// hover request so a late answer cannot linger.
    pub fn apply_hover_for_runtime(
        &mut self,
        request: LspRequestId,
        markdown: Option<&str>,
        runtime: &mut RepositoryRuntime,
    ) -> bool {
        let Some(HoverRequest { at, anchor, .. }) =
            self.hover_request.filter(|hover| hover.request == request)
        else {
            return false;
        };
        self.hover_request = None;
        if !runtime.editable_surface_visible() {
            return false;
        }
        if anchor == HoverAnchor::Caret && runtime.cursor_position() != Some(at) {
            return false;
        }
        runtime.set_editor_hover(markdown, Some(at));
        true
    }

    /// Publishes received completion items into `runtime`'s inline popup
    /// and captures their verifiable targets on this attachment.
    pub fn apply_completions_for_runtime(
        &mut self,
        card: CardId,
        items: Vec<LspCompletionItem>,
        runtime: &mut RepositoryRuntime,
    ) {
        runtime.set_editor_completions(items);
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
                    self.apply_completions_for_runtime(card, items, rt);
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
                    if self.hover_position(request).is_none() {
                        return RuntimeEventOutcome::Ignored;
                    }
                    match runtime {
                        Some(rt) => {
                            self.apply_hover_for_runtime(request, markdown.as_deref(), rt);
                        }
                        None => self.hover_request = None,
                    }
                    RuntimeEventOutcome::HoverApplied
                }
                LspEvent::Locations {
                    kind,
                    items,
                    request,
                    ..
                } => {
                    let current = match kind {
                        LocationKind::Definition => self.accept_navigation(request),
                        LocationKind::References => {
                            self.references_request == Some(request)
                                && self.references_request.take().is_some()
                        }
                    };
                    if !current {
                        return RuntimeEventOutcome::Ignored;
                    }
                    let definition_jump = (kind == LocationKind::Definition).then(|| items.clone());
                    self.results.locations = Some((kind, items));
                    RuntimeEventOutcome::Locations {
                        kind,
                        definition_jump,
                    }
                }
                LspEvent::Formatting { request, edits, .. } => {
                    if self.formatting_request != Some(request) {
                        return RuntimeEventOutcome::Ignored;
                    }
                    self.formatting_request = None;
                    if runtime.is_some_and(|runtime| runtime.apply_formatting(&edits)) {
                        RuntimeEventOutcome::Formatted
                    } else {
                        RuntimeEventOutcome::Ignored
                    }
                }
                LspEvent::CodeActions { request, items, .. } => {
                    let Some((_, asked)) = self
                        .refactor_request
                        .take_if(|(pending, _)| *pending == request)
                    else {
                        return RuntimeEventOutcome::Ignored;
                    };
                    if let RefactorRequest::Again(purpose) = asked {
                        let fix = match &self.refactor_about {
                            Some(RefactorAbout::Text {
                                taken: Some(taken), ..
                            }) => taken.fix.again_in(&items),
                            _ => Err(LspError::ContentModified),
                        };
                        match (fix, self.document) {
                            (Ok(fix), Some(doc)) => {
                                let request = manager.request_code_action_edit(doc, fix);
                                self.refactor_request =
                                    Some((request, RefactorRequest::Edit(purpose)));
                            }
                            (fix, _) => {
                                let error = fix.err().unwrap_or(LspError::NoServer);
                                if let Some(rt) = runtime {
                                    rt.refactor_failed(purpose.failed(), &error);
                                }
                                self.hide_files(manager);
                            }
                        }
                        return RuntimeEventOutcome::Ignored;
                    }
                    if let Some(rt) = runtime {
                        if rt.editable_surface_visible() {
                            rt.show_fixes(items);
                        } else {
                            rt.dismiss_editor_results();
                        }
                    }
                    RuntimeEventOutcome::FixesListed
                }
                LspEvent::WorkspaceEdit { request, edit, .. } => {
                    let asked = self
                        .refactor_request
                        .take_if(|(pending, _)| *pending == request);
                    self.hide_files(manager);
                    match asked {
                        Some((_, RefactorRequest::Edit(purpose))) => {
                            RuntimeEventOutcome::WorkspaceEdit { edit, purpose }
                        }
                        _ => RuntimeEventOutcome::Ignored,
                    }
                }
                LspEvent::Status { status, .. } => RuntimeEventOutcome::Status(status),
                LspEvent::Progress { progress, .. } => {
                    let label = (!progress.done).then(|| {
                        let detail = match progress.message {
                            Some(message) => format!("{}: {message}", progress.title),
                            None => progress.title,
                        };
                        match progress.percentage {
                            Some(percent) => format!("{detail} ({percent}%)"),
                            None => detail,
                        }
                    });
                    RuntimeEventOutcome::Progress(label)
                }
                LspEvent::ServerMessage { text, .. } => RuntimeEventOutcome::ServerMessage(text),
                LspEvent::RequestFailed { request, error, .. } => {
                    // Said where the reader asked, rather than as something
                    // wrong with the server.
                    if let Some((_, asked)) = self
                        .refactor_request
                        .take_if(|(pending, _)| *pending == request)
                    {
                        if let Some(rt) = runtime {
                            rt.refactor_failed(asked.failed(), &error);
                        }
                        self.hide_files(manager);
                        return RuntimeEventOutcome::Ignored;
                    }
                    // Correlated by request identity first: a failure of a
                    // request this buffer has moved past says nothing about
                    // what is on screen, whatever its reason.
                    if self.retire_request(request) && !error.is_superseded() {
                        RuntimeEventOutcome::RequestFailed(error)
                    } else {
                        RuntimeEventOutcome::Ignored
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
