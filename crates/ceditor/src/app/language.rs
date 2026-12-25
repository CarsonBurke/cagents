//! The editor's language-server actions: completion, symbol information,
//! go to definition and references, and the answers that come back.
//!
//! The shared [`AttachmentState`] correlates every answer with the request
//! the buffer is still waiting on, so a reply the user has moved past is
//! dropped here without a word; only the newest request of each kind can
//! change what is on screen.

use super::*;
use cagents_ui_kit::lsp::{
    LocationKind, LspCoordinates, LspLocation, LspStatus, LspTarget, LspTextEdit, shift_range,
};
use cagents_ui_kit::repository_widget::{EditorLspAction, RefactorAction};
use std::collections::BTreeMap;

/// Maximum Unicode scalars kept in a single-line location preview.
const MAX_PREVIEW_CHARS: usize = 160;
/// Maximum raw bytes buffered for a single preview line while scanning a file on disk.
const MAX_PREVIEW_LINE_BYTES: usize = 4096;
/// Maximum raw bytes scanned in one file when collecting disk line previews.
const MAX_PREVIEW_SCAN_BYTES: usize = 4 * 1024 * 1024;

/// One row of a definition or references list, carrying its tracked position,
/// optional line preview, and whether edits may have invalidated it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct LocationItem {
    pub location: LspLocation,
    /// Canonicalized file path once known, used to match edits across symlinks.
    pub canonical: Option<PathBuf>,
    /// Trimmed single-line preview of the referenced line, if available.
    pub preview: Option<String>,
    /// Set when an edit overlapped this location, touched a UTF-16 location's
    /// line, or an inexact change/reload/delete prevented exact tracking.
    pub stale: bool,
}

/// A definition or references answer, listed under the editor until it is
/// dismissed or replaced. It outlives the file it was asked from, so the
/// reader can open one location after another.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct LocationList {
    pub generation: u64,
    pub created_edit_epoch: u64,
    pub kind: LocationKind,
    pub items: Vec<LocationItem>,
}

/// One line preview loaded off the UI thread for an open [`LocationList`].
#[derive(Debug, Clone)]
pub struct LoadedLocationPreview {
    index: usize,
    canonical: Option<PathBuf>,
    preview: Option<String>,
}

/// Where a chosen location turned out to be on disk, and its column in the
/// scalar values the editor places carets by.
#[derive(Debug, Clone)]
pub struct ResolvedLocation {
    canonical: PathBuf,
    at: LspPosition,
    coordinates: LspCoordinates,
    /// `at` converted against the file on disk, for a location whose column
    /// is still in protocol code units.
    on_disk: Result<LspPosition, String>,
}

impl Editor {
    /// Routes one document-scoped language-server event to the tab whose
    /// buffer it answers.
    pub(super) fn apply_lsp_event(&mut self, event: LspEvent) -> Task<Message> {
        let document = event.document();
        // A jump moves the caret and may change tabs, so it lands only where
        // the reader is still looking: otherwise it waits in the tab's list.
        let (active, modal) = (self.active, self.modal_open());
        let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|tab| tab.attachment.document == Some(document))
        else {
            return Task::none();
        };
        let id = tab.id;
        let may_jump = active == Some(id) && !modal;
        let outcome = tab.attachment.apply_runtime_event(
            id,
            &mut self.lsp,
            event,
            RuntimeEventPolicy {
                clear_diagnostics_on_desync: true,
            },
            Some(&mut tab.runtime),
        );
        match outcome {
            RuntimeEventOutcome::DiagnosticsUpdated { has_diagnostics } => {
                tab.problems_shown |= has_diagnostics;
            }
            RuntimeEventOutcome::Status(status) => {
                if let Some(error) = language_server_failure(status.clone()) {
                    tab.lsp_error = Some(error);
                } else if status == LspStatus::Ready {
                    // The server that failed is answering again.
                    tab.lsp_error = None;
                }
            }
            RuntimeEventOutcome::ServerMessage(text) => {
                tab.lsp_error = Some(text);
            }
            RuntimeEventOutcome::RequestFailed(error) | RuntimeEventOutcome::Desynced(error) => {
                tab.lsp_error = Some(error.to_string());
            }
            RuntimeEventOutcome::Locations {
                kind,
                definition_jump,
            } => {
                // An answer means the server is serving this buffer again.
                tab.lsp_error = None;
                // Held by the tab rather than the buffer's answers, which the
                // next edit or file clears.
                let items = tab
                    .attachment
                    .results
                    .locations
                    .take()
                    .map(|(_, items)| items)
                    .unwrap_or_default();
                return match definition_jump {
                    Some(mut targets) if targets.len() == 1 && may_jump => {
                        self.open_location(id, targets.pop().unwrap())
                    }
                    // Said only to the reader still looking at the tab.
                    Some(targets) if targets.is_empty() => {
                        if may_jump {
                            self.push_notice("No definition found".into());
                        }
                        Task::none()
                    }
                    _ => {
                        return self.set_locations(id, kind, items);
                    }
                };
            }
            RuntimeEventOutcome::WorkspaceEdit { edit, purpose } => {
                tab.lsp_error = None;
                // Git is rewriting the files the answer was about.
                let rewritten = tab.mutation.is_some_and(MutationKind::rewrites_files);
                if rewritten || self.saves_held(id) {
                    let Some(tab) = self.tab_mut(id) else {
                        return Task::none();
                    };
                    tab.runtime.dismiss_editor_results();
                    tab.runtime.say_refactor(
                        purpose.failed(),
                        "Something else is changing these files. Try again when it's done.",
                    );
                    return Task::none();
                }
                if !self.prepare_editor_save(id) {
                    if let Some(tab) = self.tab_mut(id) {
                        tab.runtime.dismiss_editor_results();
                    }
                    return Task::none();
                }
                let unsaved = self.unsaved_elsewhere(id);
                let Some(tab) = self.tab_mut(id) else {
                    return Task::none();
                };
                let task = tab.runtime.apply_workspace_edit(id, edit, purpose, unsaved);
                return Task::batch([repository_task(task), self.drain(id)]);
            }
            RuntimeEventOutcome::CompletionsApplied
            | RuntimeEventOutcome::HoverApplied
            | RuntimeEventOutcome::FixesListed => {
                tab.lsp_error = None;
            }
            RuntimeEventOutcome::Formatted => {
                tab.lsp_error = None;
                return self.drain(id);
            }
            RuntimeEventOutcome::Progress(_) | RuntimeEventOutcome::Ignored => {}
        }
        Task::none()
    }

    /// Handles a language action from the editor widget: its key bindings,
    /// pointer dwell and Ctrl+click, and the completion popup.
    pub(super) fn editor_language(
        &mut self,
        card: CardId,
        action: EditorLspAction,
    ) -> Task<Message> {
        use EditorLspAction as Action;
        if self.active != Some(card) || self.modal_open() {
            return Task::none();
        }
        match action {
            Action::Complete => self.request_completion(card),
            Action::CompleteAt { doc, version, at } => {
                let wanted = self.tab(card).is_some_and(|tab| {
                    tab.attachment
                        .wants_completion_at(&self.lsp, &tab.runtime, doc, version, at)
                });
                if wanted {
                    self.request_completion(card)
                } else {
                    Task::none()
                }
            }
            Action::Hover(at) => {
                let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == card) else {
                    return Task::none();
                };
                tab.attachment.cancel_hover(&mut self.lsp);
                tab.runtime.set_editor_hover(None, at);
                if let Some(at) = at
                    && let Some(doc) = tab.attachment.document
                    && tab.runtime.editable_surface_visible()
                {
                    let _ = tab.attachment.request_hover_for(&mut self.lsp, doc, at);
                }
                Task::none()
            }
            Action::Definition(at) => {
                if let Some(tab) = self.tab_mut(card) {
                    tab.runtime.clear_context_menu_at();
                }
                self.explain_no_language_server(card);
                if let Some((doc, caret)) = self.caret_request(card) {
                    self.reconcile_completion_intent(card);
                    let at = at.unwrap_or(caret);
                    if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == card) {
                        let _ = tab
                            .attachment
                            .request_definition_for(&mut self.lsp, doc, at);
                    }
                }
                Task::none()
            }
            Action::References(at) => {
                if let Some(tab) = self.tab_mut(card) {
                    tab.runtime.clear_context_menu_at();
                }
                self.explain_no_language_server(card);
                if let Some((doc, caret)) = self.caret_request(card) {
                    self.reconcile_completion_intent(card);
                    let at = at.unwrap_or(caret);
                    if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == card) {
                        let _ = tab
                            .attachment
                            .request_references_for(&mut self.lsp, doc, at);
                    }
                }
                Task::none()
            }
            Action::Format => {
                self.reconcile_completion_intent(card);
                if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == card) {
                    tab.runtime.clear_context_menu_at();
                    tab.attachment
                        .request_formatting_for(&mut self.lsp, &mut tab.runtime);
                }
                Task::none()
            }
            Action::Refactor(step) => {
                if matches!(step, RefactorAction::Undo)
                    && (self.saves_held(card) || !self.prepare_editor_save(card))
                {
                    return Task::none();
                }
                let unsaved = self.unsaved_elsewhere(card);
                let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == card) else {
                    return Task::none();
                };
                let task =
                    tab.attachment
                        .refactor(card, &mut self.lsp, &mut tab.runtime, step, unsaved);
                Task::batch([repository_task(task), self.drain(card)])
            }
            Action::Diagnostics => {
                if let Some(tab) = self.tab_mut(card) {
                    tab.problems_shown = true;
                }
                Task::none()
            }
            Action::Choose { index, target } => self.choose_completion(card, index, &target),
            Action::Dismiss => {
                let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == card) else {
                    return Task::none();
                };
                tab.attachment.dismiss_editor_popups(&mut self.lsp);
                repository_task(
                    tab.runtime
                        .update(RepositoryAction::Language { card, action }),
                )
            }
            Action::Next(_) | Action::Diagnostic(_) => {
                self.tab_mut(card).map_or_else(Task::none, |tab| {
                    repository_task(
                        tab.runtime
                            .update(RepositoryAction::Language { card, action }),
                    )
                })
            }
        }
    }

    /// The files tabs other than `card`'s hold unsaved edits of.
    fn unsaved_elsewhere(&self, card: CardId) -> Vec<PathBuf> {
        self.tabs
            .iter()
            .filter(|tab| tab.id != card)
            .filter_map(|tab| tab.runtime.unsaved_file())
            .collect()
    }

    /// The document and caret a caret-anchored request asks about. Only Edit
    /// shows the caret: in Preview or Diff the answer would describe a place
    /// the reader cannot see, and a completion would edit it.
    fn caret_request(&self, card: CardId) -> Option<(LspDocumentId, LspPosition)> {
        let tab = self.tab(card)?;
        let doc = tab.attachment.document?;
        if !tab.runtime.editable_surface_visible() {
            return None;
        }
        Some((doc, tab.runtime.cursor_position()?))
    }

    /// Says why a definition or references request goes nowhere when no
    /// server has the file, and takes that back once one does. Only for what
    /// the reader asked for by hand; completion while typing stays silent. A
    /// server that couldn't start is already named in the notices.
    fn explain_no_language_server(&mut self, card: CardId) {
        let Some(tab) = self
            .tab(card)
            .filter(|tab| tab.runtime.editable_surface_visible())
        else {
            return;
        };
        let notice = if tab.attachment.document.is_some() {
            None
        } else if self.language_server_assistance {
            Some(format!("No language server is set up for {}.", tab.title))
        } else {
            Some("Language servers are off. Turn them on in Settings.".to_owned())
        };
        self.set_notice(NoticeSource::LanguageServer, notice);
    }

    /// Opens completions shortly after the reader types one of the server's
    /// trigger characters, unless they type on or move the caret first.
    pub(super) fn typed_completion(&self, card: CardId, character: char) -> Task<Message> {
        let Some(action) = self.tab(card).and_then(|tab| {
            tab.attachment
                .typed_completion(&self.lsp, &tab.runtime, character)
        }) else {
            return Task::none();
        };
        cosmic::task::future(async move {
            tokio::time::sleep(editor_assistance::COMPLETION_TRIGGER_DELAY).await;
            Message::Repository(RepositoryAction::Language { card, action })
        })
    }

    /// Asks for completions at `card`'s caret; they open in a popup there.
    pub(super) fn request_completion(&mut self, card: CardId) -> Task<Message> {
        let Some((doc, at)) = self.caret_request(card) else {
            return Task::none();
        };
        self.reconcile_completion_intent(card);
        let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == card) else {
            return Task::none();
        };
        let _ = tab
            .attachment
            .request_completion_for(&mut self.lsp, doc, at);
        Task::none()
    }

    /// Asks about the symbol at `card`'s caret, as the toolbar's Show symbol
    /// information does. The answer opens beside the caret, and only while
    /// the caret is still there.
    pub(super) fn request_caret_hover(&mut self, card: CardId) -> Task<Message> {
        let Some((doc, at)) = self.caret_request(card) else {
            return Task::none();
        };
        self.reconcile_completion_intent(card);
        let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == card) else {
            return Task::none();
        };
        let _ = tab
            .attachment
            .request_caret_hover_for(&mut self.lsp, doc, at);
        // The information replaces the completion popup.
        tab.attachment.results.completions.clear();
        tab.runtime.dismiss_editor_results();
        Task::none()
    }

    /// Applies the completion the reader chose from the popup, if the popup
    /// still offers it.
    fn choose_completion(
        &mut self,
        card: CardId,
        index: usize,
        target: &CompletionTarget,
    ) -> Task<Message> {
        if self
            .tab(card)
            .and_then(|tab| tab.mutation)
            .is_some_and(MutationKind::rewrites_files)
        {
            return Task::none();
        }
        let Some(tab) = self.tab_mut(card) else {
            return Task::none();
        };
        let outcome = tab.attachment.apply_completion_for_runtime(
            card,
            index,
            target,
            true,
            &mut tab.runtime,
        );
        match outcome {
            editor_assistance::CompletionApplyOutcome::Applied => {
                let focus = tab.runtime.focus_editor(card).map(cosmic::Action::App);
                // The edit produces a change the server must see before the
                // next request is answered against it.
                Task::batch([self.drain(card), focus])
            }
            editor_assistance::CompletionApplyOutcome::ListChanged => {
                self.push_notice("The completion list changed; nothing was applied".into());
                Task::none()
            }
            editor_assistance::CompletionApplyOutcome::Rejected => {
                self.push_notice(format!(
                    "`{}` couldn't be applied to this file",
                    target.item().label
                ));
                Task::none()
            }
            editor_assistance::CompletionApplyOutcome::Missing => Task::none(),
        }
    }

    /// Closes the definition or references list under `card`'s editor.
    pub(super) fn close_locations(&mut self, card: CardId) -> Task<Message> {
        let Some(tab) = self.tab_mut(card) else {
            return Task::none();
        };
        tab.locations = None;
        tab.runtime.focus_content(card).map(cosmic::Action::App)
    }

    /// Populates `card`'s locations list, filling line previews immediately
    /// from any open buffer and loading remaining displayed rows off the UI
    /// thread.
    fn set_locations(
        &mut self,
        card: CardId,
        kind: LocationKind,
        raw_items: Vec<LspLocation>,
    ) -> Task<Message> {
        self.next_location_generation = self.next_location_generation.wrapping_add(1);
        let generation = self.next_location_generation;
        let created_edit_epoch = self.location_edit_epoch;
        let limit = cagents_ui_kit::inspector::LSP_ROW_LIMIT;
        let mut items = Vec::with_capacity(raw_items.len());
        let mut pending: BTreeMap<PathBuf, Vec<(usize, usize)>> = BTreeMap::new();
        for (index, location) in raw_items.into_iter().enumerate() {
            let mut canonical = None;
            let mut preview = None;
            if let Some(path) = location_path(&location.target) {
                if let Some(owner) = self
                    .tabs
                    .iter()
                    .find(|tab| tab.open_buffer_path.as_deref() == Some(path))
                {
                    canonical = Some(path.to_path_buf());
                    if index < limit {
                        preview = owner
                            .runtime
                            .line_text(location.range.start.line as usize)
                            .and_then(|line| format_line_preview(&line));
                    }
                } else if index < limit {
                    pending
                        .entry(path.to_path_buf())
                        .or_default()
                        .push((index, location.range.start.line as usize));
                }
            }
            items.push(LocationItem {
                location,
                canonical,
                preview,
                stale: false,
            });
        }
        let Some(tab) = self.tab_mut(card) else {
            return Task::none();
        };
        tab.locations = Some(LocationList {
            generation,
            created_edit_epoch,
            kind,
            items,
        });
        if pending.is_empty() {
            return Task::none();
        }
        cosmic::task::future(async move {
            let loaded = tokio::task::spawn_blocking(move || load_disk_location_previews(pending))
                .await
                .unwrap_or_default();
            Message::LocationPreviews(card, generation, loaded)
        })
    }

    /// Applies disk line previews to `card`'s locations list if it is still
    /// the same generation, preferring live open buffers over disk text.
    pub(super) fn apply_location_previews(
        &mut self,
        card: CardId,
        generation: u64,
        loaded: Vec<LoadedLocationPreview>,
    ) {
        let Some(tab_index) = self.tabs.iter().position(|tab| {
            tab.id == card
                && tab
                    .locations
                    .as_ref()
                    .is_some_and(|list| list.generation == generation)
        }) else {
            return;
        };
        let created_edit_epoch = self.tabs[tab_index]
            .locations
            .as_ref()
            .map_or(0, |list| list.created_edit_epoch);
        let mut resolved_updates = Vec::with_capacity(loaded.len());
        for entry in loaded {
            let current_item = self.tabs[tab_index]
                .locations
                .as_ref()
                .and_then(|list| list.items.get(entry.index));
            let current_line = current_item.map(|item| item.location.range.start.line as usize);
            let was_symlink_uncanonicalized = current_item.is_some_and(|item| {
                item.canonical.is_none()
                    && entry.canonical.as_deref() != location_path(&item.location.target)
            });
            let edited_since_created = was_symlink_uncanonicalized
                && entry.canonical.as_deref().is_some_and(|canonical| {
                    self.path_edit_epochs.iter().any(|(edited, &epoch)| {
                        epoch > created_edit_epoch && canonical.starts_with(edited)
                    })
                });
            let live_preview = entry.canonical.as_deref().and_then(|canonical| {
                let line = current_line?;
                self.tabs
                    .iter()
                    .find(|tab| tab.open_buffer_path.as_deref() == Some(canonical))
                    .map(|owner| {
                        owner
                            .runtime
                            .line_text(line)
                            .and_then(|raw| format_line_preview(&raw))
                    })
            });
            resolved_updates.push((
                entry.index,
                entry.canonical,
                edited_since_created,
                live_preview,
                entry.preview,
            ));
        }
        let Some(list) = self.tabs[tab_index].locations.as_mut() else {
            return;
        };
        for (index, canonical, edited_since_created, live_preview, disk_preview) in resolved_updates
        {
            let Some(item) = list.items.get_mut(index) else {
                continue;
            };
            if let Some(canonical) = canonical {
                item.canonical = Some(canonical);
            }
            if edited_since_created {
                item.stale = true;
            }
            if let Some(live) = live_preview {
                item.preview = live;
            } else if !item.stale {
                item.preview = disk_preview;
            }
        }
    }

    /// Keeps open definition/references lists aligned with edits made to
    /// `edited_path` in `edited_card`: shifts line numbers on exact edits,
    /// refreshes previews for visible rows from the live buffer, and marks
    /// affected rows stale when edits overlap or cannot be tracked exactly.
    pub(super) fn reconcile_locations_after_edit(
        &mut self,
        edited_card: CardId,
        edited_path: &Path,
        edits: &[LspTextEdit],
    ) {
        self.location_edit_epoch = self.location_edit_epoch.wrapping_add(1);
        self.path_edit_epochs
            .insert(edited_path.to_path_buf(), self.location_edit_epoch);
        let Some(edited_idx) = self.tabs.iter().position(|tab| tab.id == edited_card) else {
            return;
        };
        let limit = cagents_ui_kit::inspector::LSP_ROW_LIMIT;
        let mut to_refresh: Vec<(usize, usize, usize)> = Vec::new();
        for (tab_idx, tab) in self.tabs.iter_mut().enumerate() {
            let Some(list) = tab.locations.as_mut() else {
                continue;
            };
            for (item_idx, item) in list.items.iter_mut().enumerate() {
                if !item_matches_path(item, edited_path) {
                    continue;
                }
                if item.canonical.is_none() {
                    item.canonical = Some(edited_path.to_path_buf());
                }
                if edits.is_empty() {
                    item.stale = true;
                } else {
                    for edit in edits {
                        let touches_utf16_line = item.location.coordinates == LspCoordinates::Utf16
                            && edit.range.start.line <= item.location.range.end.line
                            && edit.range.end.line >= item.location.range.start.line;
                        let (mut shifted, overlapped) =
                            shift_range(item.location.range, std::slice::from_ref(edit));
                        if touches_utf16_line {
                            // Never mix scalar column deltas into a UTF-16
                            // location: keep the shifted line and clamp column
                            // to line start in scalar coordinates.
                            shifted.start.character = 0;
                            shifted.end.character = 0;
                            item.location.coordinates = LspCoordinates::Scalar;
                            item.stale = true;
                        } else if overlapped {
                            item.stale = true;
                        }
                        item.location.range = shifted;
                    }
                }
                if item_idx < limit {
                    to_refresh.push((tab_idx, item_idx, item.location.range.start.line as usize));
                }
            }
        }
        let previews: Vec<Option<String>> = to_refresh
            .iter()
            .map(|&(_, _, line)| {
                self.tabs[edited_idx]
                    .runtime
                    .line_text(line)
                    .and_then(|raw| format_line_preview(&raw))
            })
            .collect();
        for ((tab_idx, item_idx, _), preview) in to_refresh.into_iter().zip(previews) {
            if let Some(item) = self.tabs[tab_idx]
                .locations
                .as_mut()
                .and_then(|list| list.items.get_mut(item_idx))
            {
                item.preview = preview;
            }
        }
    }

    /// Marks open locations at or beneath `prefix` (deleted or renamed file or
    /// folder) as stale and drops their disk previews.
    pub(super) fn mark_locations_stale_under(&mut self, prefix: &Path) {
        self.location_edit_epoch = self.location_edit_epoch.wrapping_add(1);
        self.path_edit_epochs
            .insert(prefix.to_path_buf(), self.location_edit_epoch);
        for tab in &mut self.tabs {
            let Some(list) = tab.locations.as_mut() else {
                continue;
            };
            for item in &mut list.items {
                let matches = item
                    .canonical
                    .as_deref()
                    .is_some_and(|p| p.starts_with(prefix))
                    || location_path(&item.location.target).is_some_and(|p| p.starts_with(prefix));
                if matches {
                    item.stale = true;
                    item.preview = None;
                }
            }
        }
    }

    /// Opens `location` from `card`: in its buffer when it is the file
    /// `card` shows, in the tab that shows it, in `card` when it lies in
    /// `card`'s folder, and otherwise in a new tab beside it.
    pub(super) fn open_location(&mut self, card: CardId, location: LspLocation) -> Task<Message> {
        let path = match location.target {
            LspTarget::Workspace { path } | LspTarget::External { path } => path,
            LspTarget::Uri { uri } => {
                self.push_notice(format!("{uri} isn't a file, so it can't be opened"));
                return Task::none();
            }
        };
        let at = location.range.start;
        // A later open or jump supersedes this one, and any still resolving.
        self.selection_epoch = self.selection_epoch.wrapping_add(1);
        // Within the file on screen, a definition moves the caret at once.
        if location.coordinates == LspCoordinates::Scalar
            && let Some(tab) = self.tab(card)
            && tab.open_buffer_path.as_deref() == Some(path.as_path())
            && tab.runtime.line_count().is_some()
        {
            return self.go_to_line_here(card, line_target(at));
        }
        let epoch = self.selection_epoch;
        let coordinates = location.coordinates;
        cosmic::task::future(async move {
            let resolved = tokio::task::spawn_blocking(move || {
                let canonical = path
                    .canonicalize()
                    .map_err(|error| format!("{}: {error}", path.display()))?;
                let on_disk = match coordinates {
                    LspCoordinates::Scalar => Ok(at),
                    LspCoordinates::Utf16 => scalar_position_on_disk(&canonical, at),
                };
                Ok(ResolvedLocation {
                    canonical,
                    at,
                    coordinates,
                    on_disk,
                })
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            Message::LocationResolved(card, epoch, resolved)
        })
    }

    /// Finishes [`Self::open_location`] once the file is found.
    pub(super) fn location_resolved(
        &mut self,
        card: CardId,
        epoch: u64,
        resolved: Result<ResolvedLocation, String>,
    ) -> Task<Message> {
        if epoch != self.selection_epoch || self.modal_open() || self.tab(card).is_none() {
            return Task::none();
        }
        let resolved = match resolved {
            Ok(resolved) => resolved,
            Err(error) => {
                self.push_notice(format!("Couldn't open the location: {error}"));
                return Task::none();
            }
        };
        let owner = self.file_owner(&resolved.canonical);
        // An open buffer may hold unsaved edits the server has seen, so its
        // own text places the column when it has one; the disk otherwise.
        let buffered = match resolved.coordinates {
            LspCoordinates::Scalar => None,
            LspCoordinates::Utf16 => owner
                .and_then(|owner| self.tab(owner))
                // The buffer's path joins the canonical folder and its file;
                // a link inside the folder leaves the conversion to the disk.
                .filter(|tab| tab.open_buffer_path.as_deref() == Some(resolved.canonical.as_path()))
                .and_then(|tab| {
                    tab.attachment
                        .document
                        .and_then(|doc| self.lsp.scalar_position(doc, resolved.at).ok())
                        .or_else(|| {
                            let line = tab.runtime.line_text(resolved.at.line as usize)?;
                            let scalar = editor_assistance::scalar_position_in_text(
                                &repository_widget::LspChangeText::from(line.as_str()),
                                LspPosition::new(0, resolved.at.character),
                            )
                            .ok()?;
                            Some(LspPosition::new(resolved.at.line, scalar.character))
                        })
                }),
        };
        let target = match buffered.map_or(resolved.on_disk, Ok) {
            Ok(at) => line_target(at),
            // The line is the same in both units; only the column is
            // unknown, so the caret goes to the start of the line.
            Err(_) => LineTarget {
                line: resolved.at.line as usize + 1,
                column: None,
            },
        };
        if let Some(owner) = owner {
            let from = self.here();
            let select = if owner == card {
                Task::none()
            } else {
                self.select_tab(owner)
            };
            let go = self.go_to_line_when_open(owner, &resolved.canonical, target);
            self.left(from);
            return Task::batch([select, go, self.focus_active_editor()]);
        }
        let worktree = self
            .tab(card)
            .map(|tab| tab.runtime.descriptor.worktree.clone())
            .unwrap_or_default();
        match resolved.canonical.strip_prefix(&worktree) {
            Ok(relative) => self.request_file_at(card, relative.to_path_buf(), Some(target)),
            Err(_) => self.open_file_beside(card, resolved.canonical, target),
        }
    }
}

/// The editor's 1-based line and column for a scalar protocol position.
fn line_target(at: LspPosition) -> LineTarget {
    LineTarget {
        line: at.line as usize + 1,
        column: Some(at.character as usize + 1),
    }
}

/// Converts `at`, whose column counts UTF-16 code units, against `path`'s
/// text on disk, reading no further than its line.
fn scalar_position_on_disk(path: &Path, at: LspPosition) -> Result<LspPosition, String> {
    use std::io::BufRead;
    let file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    let line = std::io::BufReader::new(file)
        .split(b'\n')
        .nth(at.line as usize)
        .ok_or_else(|| format!("line {} is past the end of the file", at.line + 1))?
        .map_err(|error| error.to_string())?;
    let line = String::from_utf8_lossy(&line);
    // Only the first line can begin with the mark, which servers don't count.
    let line = if at.line == 0 {
        cagents_ui_kit::editor::without_byte_order_mark(&line)
    } else {
        &line
    };
    let scalar = editor_assistance::scalar_position_in_text(
        &repository_widget::LspChangeText::from(line),
        LspPosition::new(0, at.character),
    )?;
    Ok(LspPosition::new(at.line, scalar.character))
}

/// Where a text button's label sits, so a heading lines up with the rows
/// below it.
pub(super) const ROW_TEXT_INSET: iced::Padding = iced::Padding {
    top: 0.0,
    right: 0.0,
    bottom: 0.0,
    left: 5.0,
};

/// Extracts the filesystem path from a location target, if it names a file.
fn location_path(target: &LspTarget) -> Option<&Path> {
    match target {
        LspTarget::Workspace { path } | LspTarget::External { path } => Some(path.as_path()),
        LspTarget::Uri { .. } => None,
    }
}

fn item_matches_path(item: &LocationItem, canonical_path: &Path) -> bool {
    item.canonical.as_deref() == Some(canonical_path)
        || location_path(&item.location.target) == Some(canonical_path)
}

/// Normalizes a source line into a compact, bounded single-line preview.
pub(super) fn format_line_preview(raw: &str) -> Option<String> {
    format_line_preview_with_truncation(raw, false)
}

fn format_line_preview_with_truncation(raw: &str, raw_truncated: bool) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut out = String::new();
    let mut count = 0usize;
    let mut truncated = false;
    for ch in trimmed.chars() {
        let normalized = match ch {
            '\t' => ' ',
            '\r' | '\n' => continue,
            c if c.is_control() => continue,
            c => c,
        };
        if count >= MAX_PREVIEW_CHARS {
            truncated = true;
            break;
        }
        out.push(normalized);
        count += 1;
    }
    let cleaned = out.trim();
    if cleaned.is_empty() {
        return None;
    }
    let mut preview = cleaned.to_owned();
    if truncated || raw_truncated {
        preview.push('\u{2026}');
    }
    Some(preview)
}

/// Drops any incomplete trailing UTF-8 sequence when `bytes` was cut at a
/// fixed byte limit so valid multi-byte characters never turn into U+FFFD.
fn trim_incomplete_utf8_tail(bytes: &mut Vec<u8>) {
    if bytes.is_empty() {
        return;
    }
    let mut start = bytes.len() - 1;
    let floor = bytes.len().saturating_sub(4);
    while start > floor && (bytes[start] & 0b1100_0000) == 0b1000_0000 {
        start -= 1;
    }
    let lead = bytes[start];
    let expected = if lead & 0b1000_0000 == 0 {
        1
    } else if lead & 0b1110_0000 == 0b1100_0000 {
        2
    } else if lead & 0b1111_0000 == 0b1110_0000 {
        3
    } else if lead & 0b1111_1000 == 0b1111_0000 {
        4
    } else {
        // Invalid/stray continuation byte at the truncation boundary.
        bytes.truncate(start);
        return;
    };
    if bytes.len() - start < expected {
        bytes.truncate(start);
    }
}

fn load_disk_location_previews(
    pending: BTreeMap<PathBuf, Vec<(usize, usize)>>,
) -> Vec<LoadedLocationPreview> {
    let mut loaded = Vec::new();
    for (path, requests) in pending {
        let mut sorted_lines: Vec<usize> = requests.iter().map(|&(_, line)| line).collect();
        sorted_lines.sort_unstable();
        sorted_lines.dedup();
        let (canonical, previews) = read_file_line_previews(&path, &sorted_lines);
        for (index, line) in requests {
            loaded.push(LoadedLocationPreview {
                index,
                canonical: canonical.clone(),
                preview: previews.get(&line).cloned().flatten(),
            });
        }
    }
    loaded
}

/// Reads bounded single-line previews for sorted, deduplicated 0-based `lines`
/// from `path`, stopping once the highest requested line has been read or the
/// scan cap is reached, and skipping non-regular or binary files.
pub(super) fn read_file_line_previews(
    path: &Path,
    sorted_lines: &[usize],
) -> (Option<PathBuf>, BTreeMap<usize, Option<String>>) {
    use std::io::Read;
    let canonical = std::fs::canonicalize(path).ok();
    let mut result = BTreeMap::new();
    if sorted_lines.is_empty() {
        return (canonical, result);
    }
    let open_path = canonical.as_deref().unwrap_or(path);
    if !std::fs::metadata(open_path).is_ok_and(|meta| meta.is_file()) {
        return (canonical, result);
    }
    let Ok(mut file) = std::fs::File::open(open_path) else {
        return (canonical, result);
    };
    let mut buf = [0u8; 8192];
    let mut scanned = 0usize;
    let mut current_line = 0usize;
    let mut target_idx = 0usize;
    let mut line_buf = Vec::new();
    let mut line_truncated = false;
    while target_idx < sorted_lines.len() && scanned < MAX_PREVIEW_SCAN_BYTES {
        let to_read = buf.len().min(MAX_PREVIEW_SCAN_BYTES - scanned);
        let read = match file.read(&mut buf[..to_read]) {
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        if read == 0 {
            break;
        }
        scanned += read;
        let chunk = &buf[..read];
        if chunk.contains(&0) {
            result.clear();
            return (canonical, result);
        }
        let mark = cagents_ui_kit::editor::BYTE_ORDER_MARK.as_bytes();
        // Only the file's first bytes can be the mark.
        let mut start = if scanned == read && chunk.starts_with(mark) {
            mark.len()
        } else {
            0
        };
        while start < chunk.len() && target_idx < sorted_lines.len() {
            let nl = chunk[start..].iter().position(|&b| b == b'\n');
            let end = nl.map_or(chunk.len(), |offset| start + offset);
            if current_line == sorted_lines[target_idx] {
                let mut slice = &chunk[start..end];
                if line_buf.is_empty() {
                    let first_non_ws = slice
                        .iter()
                        .position(|&b| !matches!(b, b' ' | b'\t' | b'\r'));
                    slice = match first_non_ws {
                        Some(offset) => &slice[offset..],
                        None => &[],
                    };
                }
                if !slice.is_empty() {
                    let remaining = MAX_PREVIEW_LINE_BYTES.saturating_sub(line_buf.len());
                    if remaining > 0 {
                        let take = slice.len().min(remaining);
                        line_buf.extend_from_slice(&slice[..take]);
                        if slice.len() > take {
                            line_truncated = true;
                        }
                    } else {
                        line_truncated = true;
                    }
                }
            }
            if nl.is_some() {
                if current_line == sorted_lines[target_idx] {
                    if line_truncated {
                        trim_incomplete_utf8_tail(&mut line_buf);
                    }
                    let preview = format_line_preview_with_truncation(
                        &String::from_utf8_lossy(&line_buf),
                        line_truncated,
                    );
                    result.insert(current_line, preview);
                    line_buf.clear();
                    line_truncated = false;
                    target_idx += 1;
                }
                current_line += 1;
                start = end + 1;
            } else {
                break;
            }
        }
    }
    if target_idx < sorted_lines.len()
        && current_line == sorted_lines[target_idx]
        && !line_buf.is_empty()
    {
        let eof_truncated = line_truncated || scanned >= MAX_PREVIEW_SCAN_BYTES;
        if eof_truncated {
            trim_incomplete_utf8_tail(&mut line_buf);
        }
        let preview =
            format_line_preview_with_truncation(&String::from_utf8_lossy(&line_buf), eof_truncated);
        result.insert(current_line, preview);
    }
    (canonical, result)
}

/// The rows of a definition or references list: each location's file, line,
/// and line preview, opening it when chosen.
pub(super) fn location_rows(tab: &Tab) -> Vec<Element<'_, Message>> {
    let Some(list) = &tab.locations else {
        return Vec::new();
    };
    let worktree = &tab.runtime.descriptor.worktree;
    let count = list.items.len();
    let limit = cagents_ui_kit::inspector::LSP_ROW_LIMIT;
    let any_stale = list.items.iter().take(limit).any(|item| item.stale);
    let mut title = match (list.kind, count) {
        (LocationKind::References, 0) => "No references found".to_owned(),
        (LocationKind::References, 1) => "1 reference".to_owned(),
        (LocationKind::References, count) => format!("{count} references"),
        (LocationKind::Definition, 1) => "1 definition".to_owned(),
        (LocationKind::Definition, count) => format!("{count} definitions"),
    };
    if any_stale {
        title.push_str(" \u{00b7} may be outdated");
    }
    let mut rows: Vec<Element<'_, Message>> = vec![
        widget::row::with_children(vec![
            widget::container(design::caption(title))
                .padding(ROW_TEXT_INSET)
                .width(Length::Fill)
                .into(),
            icon_button(Icon::Close, "Close the list")
                .compact()
                .on_press(Message::CloseLocations(tab.id))
                .into(),
        ])
        .align_y(iced::Alignment::Center)
        .into(),
    ];
    for item in list.items.iter().take(limit) {
        let line = item.location.range.start.line + 1;
        let mut place = match &item.location.target {
            LspTarget::Workspace { path } | LspTarget::External { path } => {
                let shown = path.strip_prefix(worktree).unwrap_or(path);
                format!("{}:{line}", shown.display())
            }
            LspTarget::Uri { uri } => uri.clone(),
        };
        if item.stale {
            place.push_str(" (outdated)");
        }
        let mut row_items: Vec<Element<'_, Message>> = vec![design::caption(place).into()];
        if let Some(preview) = &item.preview {
            row_items.push(
                cagents_ui_kit::ui_controls::fade_text(preview.clone())
                    .width(Length::Fill)
                    .into(),
            );
        }
        let content: Element<'_, Message> =
            widget::column::with_children(row_items).spacing(2).into();
        rows.push(
            widget::button::custom(content)
                .class(cosmic::theme::Button::Text)
                .width(Length::Fill)
                .on_press(Message::OpenLocation(tab.id, item.location.clone()))
                .into(),
        );
    }
    if count > limit {
        rows.push(design::caption(format!("{} more not shown", count - limit)).into());
    }
    rows
}
