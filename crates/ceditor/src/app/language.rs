//! The editor's language-server actions: completion, symbol information,
//! go to definition and references, and the answers that come back.
//!
//! The shared [`AttachmentState`] correlates every answer with the request
//! the buffer is still waiting on, so a reply the user has moved past is
//! dropped here without a word; only the newest request of each kind can
//! change what is on screen.

use super::*;
use cagents_ui_kit::lsp::{LocationKind, LspCoordinates, LspLocation, LspStatus, LspTarget};
use cagents_ui_kit::repository_widget::EditorLspAction;

/// A definition or references answer, listed under the editor until it is
/// dismissed or replaced. It outlives the file it was asked from, so the
/// reader can open one location after another.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct LocationList {
    pub kind: LocationKind,
    pub items: Vec<LspLocation>,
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
                            self.notice = Some("No definition found".into());
                        }
                        Task::none()
                    }
                    _ => {
                        tab.locations = Some(LocationList { kind, items });
                        Task::none()
                    }
                };
            }
            RuntimeEventOutcome::CompletionsApplied | RuntimeEventOutcome::HoverApplied => {
                tab.lsp_error = None;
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
                if let Some((doc, caret)) = self.caret_request(card) {
                    let at = at.unwrap_or(caret);
                    if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == card) {
                        let _ = tab
                            .attachment
                            .request_definition_for(&mut self.lsp, doc, at);
                    }
                }
                Task::none()
            }
            Action::References => {
                if let Some((doc, at)) = self.caret_request(card)
                    && let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == card)
                {
                    let _ = tab
                        .attachment
                        .request_references_for(&mut self.lsp, doc, at);
                }
                Task::none()
            }
            Action::Diagnostics => {
                if let Some(tab) = self.tab_mut(card) {
                    tab.problems_shown = true;
                }
                Task::none()
            }
            Action::Choose { index, target } => self.choose_completion(card, index, &target),
            Action::Dismiss => {
                let Some(tab) = self.tab_mut(card) else {
                    return Task::none();
                };
                tab.attachment.invalidate_answers();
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
            .is_some_and(|tab| tab.mutation == Some(MutationKind::Discard))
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
                self.notice = Some("The completion list changed; nothing was applied".into());
                Task::none()
            }
            editor_assistance::CompletionApplyOutcome::Rejected => {
                self.notice = Some(format!(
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

    /// Opens `location` from `card`: in its buffer when it is the file
    /// `card` shows, in the tab that shows it, in `card` when it lies in
    /// `card`'s folder, and otherwise in a new tab beside it.
    pub(super) fn open_location(&mut self, card: CardId, location: LspLocation) -> Task<Message> {
        let path = match location.target {
            LspTarget::Workspace { path } | LspTarget::External { path } => path,
            LspTarget::Uri { uri } => {
                self.notice = Some(format!("{uri} isn't a file, so it can't be opened"));
                return Task::none();
            }
        };
        let at = location.range.start;
        // A later open or jump supersedes this one, and any still resolving.
        self.selection_epoch = self.selection_epoch.wrapping_add(1);
        // Within the file on screen, a definition moves the caret at once.
        if location.coordinates == LspCoordinates::Scalar
            && let Some(tab) = self.tab(card)
            && tab.lsp_path.as_deref() == Some(path.as_path())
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
                self.notice = Some(format!("Couldn't open the location: {error}"));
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
                .filter(|tab| tab.lsp_path.as_deref() == Some(resolved.canonical.as_path()))
                .and_then(|tab| tab.attachment.document)
                .and_then(|doc| self.lsp.scalar_position(doc, resolved.at).ok()),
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
            let select = if owner == card {
                Task::none()
            } else {
                self.select_tab(owner)
            };
            let go = self.go_to_line_when_open(owner, &resolved.canonical, target);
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
    let scalar = editor_assistance::scalar_position_in_text(
        &repository_widget::LspChangeText::from(line.as_ref()),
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

/// The rows of a definition or references list: each location's file and
/// line, opening it when chosen.
pub(super) fn location_rows(tab: &Tab) -> Vec<Element<'_, Message>> {
    let Some(list) = &tab.locations else {
        return Vec::new();
    };
    let worktree = &tab.runtime.descriptor.worktree;
    let count = list.items.len();
    let title = match (list.kind, count) {
        (LocationKind::References, 0) => "No references found".to_owned(),
        (LocationKind::References, 1) => "1 reference".to_owned(),
        (LocationKind::References, count) => format!("{count} references"),
        (LocationKind::Definition, 1) => "1 definition".to_owned(),
        (LocationKind::Definition, count) => format!("{count} definitions"),
    };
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
    let limit = cagents_ui_kit::inspector::LSP_ROW_LIMIT;
    for location in list.items.iter().take(limit) {
        let line = location.range.start.line + 1;
        let place = match &location.target {
            LspTarget::Workspace { path } | LspTarget::External { path } => {
                let shown = path.strip_prefix(worktree).unwrap_or(path);
                format!("{}:{line}", shown.display())
            }
            LspTarget::Uri { uri } => uri.clone(),
        };
        rows.push(
            widget::button::custom(design::body(place))
                .class(cosmic::theme::Button::Text)
                .width(Length::Fill)
                .on_press(Message::OpenLocation(tab.id, location.clone()))
                .into(),
        );
    }
    if count > limit {
        rows.push(design::caption(format!("{} more not shown", count - limit)).into());
    }
    rows
}
