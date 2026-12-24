//! What a language server changes for the reader beyond the caret: a symbol's
//! name wherever it is used, or a fix it offers. Either may reach into other
//! files, and then it happens in all of them or in none.

use super::view::rename_focus_id;
use super::*;
use crate::lsp::{LspCodeAction, LspCoordinates, LspDiagnostic, LspError, LspWorkspaceEdit};

/// A step of renaming a symbol or taking a fix.
#[derive(Debug, Clone)]
pub enum RefactorAction {
    /// Asks for a new name for the symbol at the position, or at the caret.
    StartRename(Option<LspPosition>),
    RenameInput(String),
    Rename,
    /// Asks what can be done about the position, or the caret or selection.
    ListFixes(Option<LspPosition>),
    TakeFix {
        index: usize,
        list: CompletionEpoch,
    },
    /// Puts back what the change on screen did, in every file.
    Undo,
    CloseNotice,
}

/// What an edit across files is for, in the words that name it afterwards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefactorPurpose {
    Rename { old: String, new: String },
    Fix { title: String },
}

impl RefactorPurpose {
    pub fn failed(&self) -> String {
        match self {
            Self::Rename { old, .. } => format!("Couldn't rename \u{201c}{old}\u{201d}"),
            Self::Fix { title } => format!("Couldn't apply \u{201c}{title}\u{201d}"),
        }
    }

    pub(super) fn done(&self, files: usize) -> String {
        let files = counted_files(files);
        match self {
            Self::Rename { old, new } => {
                format!("Renamed \u{201c}{old}\u{201d} to \u{201c}{new}\u{201d} in {files}.")
            }
            Self::Fix { title } => format!("Applied \u{201c}{title}\u{201d} in {files}."),
        }
    }
}

fn counted_files(files: usize) -> String {
    format!("{files} {}", if files == 1 { "file" } else { "files" })
}

/// What stands over the text while the reader decides.
pub(super) enum RefactorPopup {
    Naming {
        old: String,
        new: String,
        /// The server is working on it.
        asked: bool,
        problem: Option<String>,
    },
    Fixes {
        list: CompletionEpoch,
        items: Vec<LspCodeAction>,
        selected: usize,
    },
}

/// One file before and after a change, by its path in the worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    path: PathBuf,
    before: String,
    after: String,
}

/// The open buffer's part of a change, which goes through the buffer: it may
/// hold unsaved edits, and undo steps over it like any other edit.
#[derive(Debug, Clone)]
struct OwnChange {
    change: FileChange,
    /// The buffer had nothing unsaved, so its file is written with the rest.
    save: bool,
}

/// A change across files, kept for as long as it can be taken back.
#[derive(Debug, Clone)]
pub(super) struct WorkspaceChange {
    pub(super) purpose: RefactorPurpose,
    /// The row that was open, whose pane says what happened.
    path: Option<PathBuf>,
    own: Option<OwnChange>,
    others: Arc<[FileChange]>,
}

impl WorkspaceChange {
    pub(super) fn files(&self) -> usize {
        self.others.len() + usize::from(self.own.is_some())
    }
}

pub(super) enum RefactorNotice {
    /// Why nothing happened, until the caret next moves.
    Said {
        heading: String,
        detail: String,
        caret: Option<LspPosition>,
    },
    /// What was changed, until the reader closes it or takes it back.
    Done {
        change: WorkspaceChange,
        problem: Option<String>,
    },
}

/// The change being written, or undone, by a worker.
struct Running {
    ticket: u64,
    change: WorkspaceChange,
    back: bool,
}

/// This pane's changes across files.
#[derive(Default)]
pub(super) struct Refactors {
    notice: Option<RefactorNotice>,
    running: Option<Running>,
    next_ticket: u64,
}

impl RepositoryRuntime {
    /// What to say under the editor about the last change, if anything.
    pub(super) fn refactor_notice(&self) -> Option<&RefactorNotice> {
        self.refactors
            .notice
            .as_ref()
            .filter(|notice| match notice {
                RefactorNotice::Said { caret, .. } => *caret == self.cursor_position(),
                RefactorNotice::Done { change, .. } => {
                    change.path.as_deref() == self.selected_path()
                }
            })
    }

    pub(super) const fn refactor_running(&self) -> bool {
        self.refactors.running.is_some()
    }

    /// Says something that stands until the caret moves.
    pub fn say_refactor(&mut self, heading: impl Into<String>, detail: impl Into<String>) {
        self.refactors.notice = Some(RefactorNotice::Said {
            heading: heading.into(),
            detail: detail.into(),
            caret: self.cursor_position(),
        });
    }

    pub fn close_refactor_notice(&mut self) {
        self.refactors.notice = None;
    }

    /// Opens the field for a new name over the symbol at `at` or the caret.
    pub fn start_rename(
        &mut self,
        card: CardId,
        at: Option<LspPosition>,
    ) -> Task<RepositoryAction> {
        if !self.editable_surface_visible() {
            return Task::none();
        }
        let Some(at) = at.or_else(|| self.cursor_position()) else {
            return Task::none();
        };
        self.dismiss_editor_results();
        let Some(old) = self.name_at(at) else {
            self.say_refactor(
                "Nothing to rename here",
                "Put the cursor on a name, then rename it.",
            );
            return Task::none();
        };
        // Also drops a selection, which the field would otherwise take the
        // highlight from.
        self.move_cursor_to(at);
        self.close_refactor_notice();
        self.language.refactor = Some(RefactorPopup::Naming {
            new: old.clone(),
            old,
            asked: false,
            problem: None,
        });
        let field = rename_focus_id(card);
        iced::widget::operation::focus(field.clone())
            .chain(iced::widget::operation::select_all(field))
    }

    /// The name `at` is in or beside, as languages spell one.
    fn name_at(&self, at: LspPosition) -> Option<String> {
        let DocumentState::Editable(document) = &self.document else {
            return None;
        };
        let caret = caret_for_position(&document.content, at)?;
        document
            .content
            .with_line(caret.line, |line, _| {
                let named = |character: &char| {
                    character.is_alphanumeric() || matches!(character, '_' | '$')
                };
                let column = char_boundary(line, caret.column);
                let before: usize = line[..column]
                    .chars()
                    .rev()
                    .take_while(named)
                    .map(char::len_utf8)
                    .sum();
                let after: usize = line[column..]
                    .chars()
                    .take_while(named)
                    .map(char::len_utf8)
                    .sum();
                line[column - before..column + after].to_owned()
            })
            .filter(|name| {
                name.chars()
                    .next()
                    .is_some_and(|first| !first.is_ascii_digit())
            })
    }

    pub fn set_rename_input(&mut self, value: String) {
        if let Some(RefactorPopup::Naming {
            new,
            asked,
            problem,
            ..
        }) = &mut self.language.refactor
        {
            *new = value;
            *asked = false;
            *problem = None;
        }
    }

    /// The old name and the new one the reader asks for, and where the symbol
    /// is. `None` while there is nothing to ask: no field, an empty name, or
    /// the one it has.
    pub fn take_rename_request(&mut self) -> Option<(LspPosition, String, String)> {
        let at = self.cursor_position()?;
        let Some(RefactorPopup::Naming {
            old,
            new,
            asked,
            problem,
        }) = &mut self.language.refactor
        else {
            return None;
        };
        let wanted = new.trim();
        if *asked || wanted.is_empty() || wanted == old {
            return None;
        }
        *asked = true;
        *problem = None;
        Some((at, old.clone(), wanted.to_owned()))
    }

    /// Whether the rename field holds the name the symbol already has.
    pub fn rename_is_unchanged(&self) -> bool {
        matches!(&self.language.refactor,
            Some(RefactorPopup::Naming { old, new, .. }) if new.trim() == old)
    }

    /// The text to ask for fixes about, and the problems reported there: the
    /// selection or caret, or for a caret beside a problem on its line, that
    /// problem.
    pub fn fix_request(
        &mut self,
        at: Option<LspPosition>,
    ) -> Option<(LspRange, Vec<LspDiagnostic>)> {
        if !self.editable_surface_visible() {
            return None;
        }
        if let Some(at) = at {
            self.move_cursor_to(at);
        }
        self.dismiss_editor_results();
        self.close_refactor_notice();
        let DocumentState::Editable(document) = &self.document else {
            return None;
        };
        let cursor = document.content.selected_cursor();
        let caret = caret_position(&document.content, cursor.position)?;
        let other = cursor
            .selection
            .and_then(|other| caret_position(&document.content, other))
            .unwrap_or(caret);
        let asked = LspRange::new(caret.min(other), caret.max(other));
        let about = |range: LspRange| -> Vec<LspDiagnostic> {
            self.language
                .diagnostics
                .iter()
                .filter(|item| item.range.start <= range.end && range.start <= item.range.end)
                .cloned()
                .collect()
        };
        let problems = about(asked);
        if !problems.is_empty() || asked.start != asked.end {
            return Some((asked, problems));
        }
        let beside = self
            .language
            .diagnostics
            .iter()
            .filter(|item| item.range.start.line == caret.line)
            .min_by_key(|item| item.range.start.character.abs_diff(caret.character))
            .map(|item| item.range);
        Some(match beside {
            Some(range) => (range, about(range)),
            None => (asked, problems),
        })
    }

    pub fn show_fixes(&mut self, items: Vec<LspCodeAction>) {
        if items.is_empty() {
            self.say_refactor(
                "No fixes here",
                "The language server has nothing to offer for this line.",
            );
            return;
        }
        self.language.completions.clear();
        self.language.hide_hover();
        self.language.refactor = Some(RefactorPopup::Fixes {
            list: CompletionEpoch::new(),
            items,
            selected: 0,
        });
    }

    pub(super) fn next_fix(&mut self, forward: bool) {
        if let Some(RefactorPopup::Fixes {
            items, selected, ..
        }) = &mut self.language.refactor
        {
            let count = items.len();
            *selected = (*selected + if forward { 1 } else { count - 1 }) % count;
        }
    }

    /// Takes the fix chosen from `list`, if that list is still on screen.
    pub fn take_fix(&mut self, index: usize, list: CompletionEpoch) -> Option<LspCodeAction> {
        let Some(RefactorPopup::Fixes {
            list: shown, items, ..
        }) = &self.language.refactor
        else {
            return None;
        };
        if *shown != list {
            return None;
        }
        let item = items.get(index)?.clone();
        self.language.refactor = None;
        Some(item)
    }

    /// Says why the server didn't do as asked, in the field where the reader
    /// is still typing a name and under the editor otherwise.
    pub fn refactor_failed(&mut self, heading: String, error: &LspError) {
        let detail = match error {
            // Typed over, or closed: nobody is waiting for this.
            LspError::Cancelled | LspError::UnknownDocument(_) => return,
            LspError::ContentModified | LspError::StaleVersion { .. } => {
                "The text changed while the language server was working. Try again.".to_owned()
            }
            LspError::Protocol(message) => message.clone(),
            error => sentence(&error.to_string()),
        };
        if let Some(RefactorPopup::Naming { asked, problem, .. }) = &mut self.language.refactor {
            *asked = false;
            *problem = Some(detail);
        } else {
            self.say_refactor(heading, detail);
        }
    }

    /// Makes `edit` here and in the other files it names, or nowhere.
    ///
    /// The buffer takes its part as one undo step. The other files are read
    /// first, and written only where they still hold what was read. `unsaved`
    /// names the files other panes hold unsaved edits of, which a write would
    /// put at odds with their file.
    pub fn apply_workspace_edit(
        &mut self,
        card: CardId,
        edit: LspWorkspaceEdit,
        purpose: RefactorPurpose,
        unsaved: Vec<PathBuf>,
    ) -> Task<RepositoryAction> {
        self.dismiss_editor_results();
        self.close_refactor_notice();
        if self.refactors.running.is_some() {
            self.say_refactor(
                purpose.failed(),
                "The change before it is still being written. Try again.",
            );
            return Task::none();
        }
        self.flush_lsp_change();
        let worktree = self.descriptor.worktree.clone();
        let DocumentState::Editable(document) = &self.document else {
            return Task::none();
        };
        let source = document.source.clone();
        // Only the buffer's own edits are counted in its characters: the
        // manager converts those against the text it shares with the server.
        let (own, others): (Vec<_>, Vec<_>) = edit
            .files
            .into_iter()
            .partition(|file| file.coordinates == LspCoordinates::Scalar);
        let own = match own.into_iter().next() {
            None => None,
            Some(file) => {
                let before = document.content.text();
                let Some(after) = with_edits(&before, &file.edits, |line, text| {
                    document.with_buffer_endings(line, text)
                }) else {
                    self.say_refactor(
                        purpose.failed(),
                        "The language server's answer doesn't fit this file.",
                    );
                    return Task::none();
                };
                (before != after).then(|| OwnChange {
                    change: FileChange {
                        path: source.clone(),
                        before,
                        after,
                    },
                    save: !document.dirty,
                })
            }
        };
        if others.is_empty() {
            // One undo step in the text on screen: nothing to explain, and
            // saving it is the reader's as after any edit.
            if let Some(own) = own {
                self.put_text(&own.change.after);
            }
            return Task::batch([self.markdown_task(card), self.focus_editor(card)]);
        }
        let ticket = self.next_refactor_ticket();
        self.refactors.running = Some(Running {
            ticket,
            change: WorkspaceChange {
                purpose: purpose.clone(),
                path: self.selected_path().map(Path::to_path_buf),
                own,
                others: Arc::from([]),
            },
            back: false,
        });
        let read = cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                read_changes(&worktree, &source, others, &purpose, &unsaved)
            })
            .await
            .unwrap_or_else(|error| Err(error.to_string()));
            RepositoryAction::WorkspaceEditRead {
                card,
                ticket,
                result,
            }
        });
        Task::batch([read, self.focus_editor(card)])
    }

    /// Puts back what the change under the editor did, in every file.
    pub fn undo_workspace_edit(
        &mut self,
        card: CardId,
        unsaved: Vec<PathBuf>,
    ) -> Task<RepositoryAction> {
        if self.refactors.running.is_some() {
            return Task::none();
        }
        let Some(RefactorNotice::Done { change, .. }) = self.refactors.notice.take() else {
            return Task::none();
        };
        if let Some(own) = &change.own
            && !self.holds(&own.change, &own.change.after)
        {
            self.refactors.notice = Some(RefactorNotice::Done {
                change,
                problem: Some(
                    "This file was edited since. Undo those edits first, then undo this.".into(),
                ),
            });
            return Task::none();
        }
        if let Some(own) = change.own.clone() {
            // Read now: the file may have been saved, or edited back, since.
            let save = !self.is_dirty();
            self.put_text(&own.change.before);
            return self.write_refactor(card, change, true, Some(save), unsaved);
        }
        self.write_refactor(card, change, true, None, unsaved)
    }

    /// The other files were read: changes the buffer and writes them.
    pub(super) fn workspace_edit_read(
        &mut self,
        card: CardId,
        ticket: u64,
        result: Result<Arc<[FileChange]>, String>,
    ) -> Task<RepositoryAction> {
        let Some(Running { mut change, .. }) = self
            .refactors
            .running
            .take_if(|running| running.ticket == ticket)
        else {
            return Task::none();
        };
        match result {
            Err(problem) => {
                self.say_refactor(change.purpose.failed(), problem);
                return Task::none();
            }
            Ok(others) => change.others = others,
        }
        if let Some(own) = &change.own {
            if !self.holds(&own.change, &own.change.before) {
                self.say_refactor(
                    change.purpose.failed(),
                    "This file was edited meanwhile, so nothing was changed. Try again.",
                );
                return Task::none();
            }
            let after = own.change.after.clone();
            self.put_text(&after);
        }
        self.write_refactor(card, change, false, None, Vec::new())
    }

    /// Hands the other files to a worker, with the buffer already changed.
    fn write_refactor(
        &mut self,
        card: CardId,
        mut change: WorkspaceChange,
        back: bool,
        save: Option<bool>,
        unsaved: Vec<PathBuf>,
    ) -> Task<RepositoryAction> {
        if let (Some(own), Some(save)) = (&mut change.own, save) {
            own.save = save;
        }
        let ticket = self.next_refactor_ticket();
        let others = Arc::clone(&change.others);
        self.refactors.running = Some(Running {
            ticket,
            change,
            back,
        });
        let worktree = self.descriptor.worktree.clone();
        let written = cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                refuse_unsaved(&worktree, others.iter().map(|file| &file.path), &unsaved)?;
                write_changes(&worktree, &others, back)
            })
            .await
            .unwrap_or_else(|error| Err(error.to_string()));
            RepositoryAction::WorkspaceEditWritten {
                card,
                ticket,
                result,
            }
        });
        Task::batch([written, self.markdown_task(card)])
    }

    /// The other files were written, or none of them was.
    pub(super) fn workspace_edit_written(
        &mut self,
        card: CardId,
        ticket: u64,
        result: Result<(), String>,
    ) -> Task<RepositoryAction> {
        let Some(Running { change, back, .. }) = self
            .refactors
            .running
            .take_if(|running| running.ticket == ticket)
        else {
            return Task::none();
        };
        let own = change.own.as_ref().map(|own| {
            let (from, to) = if back {
                (&own.change.after, &own.change.before)
            } else {
                (&own.change.before, &own.change.after)
            };
            (from.clone(), self.holds(&own.change, to))
        });
        match result {
            Ok(()) => {
                let worktree = &self.descriptor.worktree;
                let paths = change
                    .others
                    .iter()
                    .map(|file| worktree.join(&file.path))
                    .collect();
                self.lsp_intents.push(LspIntent::FilesChanged(paths));
                let save = change.own.as_ref().is_some_and(|own| own.save)
                    && own.is_some_and(|(_, unedited)| unedited)
                    && self.is_dirty();
                self.refactors.notice = if back {
                    let files = counted_files(change.files());
                    Some(RefactorNotice::Said {
                        heading: format!("Undone in {files}"),
                        detail: change.purpose.undone(),
                        caret: self.cursor_position(),
                    })
                } else {
                    Some(RefactorNotice::Done {
                        change,
                        problem: None,
                    })
                };
                if save {
                    // As the reader's own save, so that the shell prepares it.
                    Task::done(RepositoryAction::Save {
                        card,
                        overwrite: false,
                    })
                } else {
                    Task::none()
                }
            }
            Err(mut problem) => {
                match own {
                    Some((from, true)) => self.put_text(&from),
                    Some((_, false)) => {
                        problem.push_str(" This file was edited meanwhile and keeps its part.");
                    }
                    None => {}
                }
                if back {
                    self.refactors.notice = Some(RefactorNotice::Done {
                        change,
                        problem: Some(problem),
                    });
                } else {
                    self.say_refactor(change.purpose.failed(), problem);
                }
                self.markdown_task(card)
            }
        }
    }

    fn next_refactor_ticket(&mut self) -> u64 {
        self.refactors.next_ticket += 1;
        self.refactors.next_ticket
    }

    /// Whether the open buffer is `change`'s file and reads exactly `text`.
    fn holds(&self, change: &FileChange, text: &str) -> bool {
        matches!(&self.document, DocumentState::Editable(document)
            if document.source == change.path && document.content.text() == text)
    }

    /// Puts `text` in the buffer as one undo step.
    fn put_text(&mut self, text: &str) {
        self.flush_lsp_change();
        if let DocumentState::Editable(document) = &mut self.document {
            let edits = document.carry_text(text);
            self.push_lsp_edits(edits);
        }
    }

    /// The file this pane holds unsaved edits of, or is saving.
    pub fn unsaved_file(&self) -> Option<PathBuf> {
        match &self.document {
            DocumentState::Editable(document)
            | DocumentState::Loading {
                predecessor: Some(document),
            } if document.dirty || document.active_save.is_some() => {
                Some(self.descriptor.worktree.join(&document.source))
            }
            _ => None,
        }
    }
}

impl RefactorPurpose {
    fn undone(&self) -> String {
        match self {
            Self::Rename { old, .. } => format!("\u{201c}{old}\u{201d} has its name back."),
            Self::Fix { title } => format!("\u{201c}{title}\u{201d} was taken back."),
        }
    }
}

/// An error's words as a sentence of their own.
fn sentence(error: &str) -> String {
    let mut characters = error.chars();
    let first = characters.next().map(char::to_uppercase);
    let mut sentence: String = first.into_iter().flatten().chain(characters).collect();
    if !sentence.ends_with('.') {
        sentence.push('.');
    }
    sentence
}

/// Reads each file `files` names and works out what it becomes. Nothing is
/// written, so an answer that can't be followed everywhere costs nothing.
fn read_changes(
    worktree: &Path,
    own: &Path,
    files: Vec<crate::lsp::LspFileEdits>,
    purpose: &RefactorPurpose,
    unsaved: &[PathBuf],
) -> Result<Arc<[FileChange]>, String> {
    let mut changes: BTreeMap<PathBuf, FileChange> = BTreeMap::new();
    for file in files {
        let relative = within(worktree, &file.path)
            .ok_or_else(|| format!("{} is outside this folder.", file.path.display()))?;
        let name = relative.display().to_string();
        let loaded =
            crate::editor::load_file(worktree, &relative, crate::editor::PdfTone::Original)
                .map_err(|error| format!("{name}: {error}."))?;
        let FileContent::Editable { text, .. } = loaded.content else {
            return Err(format!("{name} isn't a text file that can be edited here."));
        };
        let doesnt_fit = || {
            format!(
                "The language server has an older version of {name}. Wait for it to catch up, or restart it, then try again."
            )
        };
        let edits = crate::lsp::scalar_edits(&text, file.edits).map_err(|_| doesnt_fit())?;
        if let RefactorPurpose::Rename { old, new } = purpose
            && !names_replaced(&text, &edits, old, new)
        {
            return Err(doesnt_fit());
        }
        let crlf = text
            .split_once('\n')
            .is_some_and(|(first, _)| first.ends_with('\r'));
        let after = with_edits(&text, &edits, |_, new_text| {
            if !new_text.contains('\n') {
                return Cow::Borrowed(new_text);
            }
            let plain = new_text.replace("\r\n", "\n");
            Cow::Owned(if crlf {
                plain.replace('\n', "\r\n")
            } else {
                plain
            })
        })
        .ok_or_else(doesnt_fit)?;
        // One file under two names would be written twice, the second time
        // over what the first wrote.
        if loaded.source == own
            || changes
                .insert(
                    loaded.source.clone(),
                    FileChange {
                        path: loaded.source,
                        before: text,
                        after,
                    },
                )
                .is_some()
        {
            return Err(format!("{name} is reached under two names."));
        }
    }
    let changes: Arc<[FileChange]> = changes
        .into_values()
        .filter(|change| change.before != change.after)
        .collect();
    refuse_unsaved(worktree, changes.iter().map(|file| &file.path), unsaved)?;
    Ok(changes)
}

/// Whether what a rename puts the new name in place of is the old name, in
/// the file as it is on disk now. A server that hasn't noticed an agent's
/// change to the file answers with places that hold something else.
fn names_replaced(text: &str, edits: &[LspTextEdit], old: &str, new: &str) -> bool {
    let lines: Vec<&str> = text.split('\n').collect();
    edits
        .iter()
        .filter(|edit| edit.new_text == new && edit.range.start != edit.range.end)
        .all(|edit| {
            let (start, end) = (edit.range.start, edit.range.end);
            if start.line != end.line {
                return false;
            }
            let Some(line) = usize::try_from(start.line)
                .ok()
                .and_then(|line| lines.get(line))
            else {
                return false;
            };
            let replaced =
                &line[byte_column(line, start.character)..byte_column(line, end.character)];
            // A server may name only the part that differs, or the quotes
            // around it as well.
            replaced.contains(old) || old.contains(replaced)
        })
}

fn within(worktree: &Path, path: &Path) -> Option<PathBuf> {
    if let Ok(relative) = path.strip_prefix(worktree) {
        return Some(relative.to_path_buf());
    }
    let relative = path.canonicalize().ok()?;
    let root = worktree.canonicalize().ok()?;
    relative.strip_prefix(root).ok().map(Path::to_path_buf)
}

fn refuse_unsaved<'a>(
    worktree: &Path,
    files: impl Iterator<Item = &'a PathBuf>,
    unsaved: &[PathBuf],
) -> Result<(), String> {
    let resolved = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let unsaved: Vec<PathBuf> = unsaved.iter().map(|path| resolved(path)).collect();
    for file in files {
        if unsaved.contains(&resolved(&worktree.join(file))) {
            return Err(format!(
                "{} has unsaved edits in another pane. Save it, then try again.",
                file.display()
            ));
        }
    }
    Ok(())
}

/// Writes every file, or puts back those already written: each only where it
/// still holds the text it is changed from.
fn write_changes(worktree: &Path, changes: &[FileChange], back: bool) -> Result<(), String> {
    let write = |change: &FileChange, back: bool| -> Result<(), String> {
        let (from, to) = if back {
            (&change.after, &change.before)
        } else {
            (&change.before, &change.after)
        };
        let name = change.path.display();
        match crate::editor::save_file(
            worktree,
            &change.path,
            to,
            blake3::hash(from.as_bytes()),
            false,
        ) {
            Ok(SaveOutcome::Saved { .. }) => Ok(()),
            Ok(SaveOutcome::Conflict { .. }) => Err(format!("{name} has changed since.")),
            Err(error) => Err(format!("{name}: {error}.")),
        }
    };
    for (index, change) in changes.iter().enumerate() {
        if let Err(problem) = write(change, back) {
            let stuck: Vec<String> = changes[..index]
                .iter()
                .rev()
                .filter(|written| write(written, !back).is_err())
                .map(|written| written.path.display().to_string())
                .collect();
            return Err(if stuck.is_empty() {
                format!("{problem} No other file was changed.")
            } else {
                format!(
                    "{problem} These were changed and couldn't be put back: {}.",
                    stuck.join(", ")
                )
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
