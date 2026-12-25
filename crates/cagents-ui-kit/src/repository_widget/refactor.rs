//! What a language server changes for the reader beyond the caret: a symbol's
//! name wherever it is used, or a fix it offers. Either may reach into other
//! files, and then it happens in all of them or in none.

use super::view::rename_focus_id;
use super::*;
use crate::editor::retained_save;
use crate::lsp::{
    LspCodeAction, LspCoordinates, LspDiagnostic, LspError, LspFileText, LspWorkspaceEdit,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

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

/// What stands over the text while the reader decides, or waits.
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
    /// The server is looking for fixes, or for what one changes.
    Working {
        doing: String,
        /// What to say if nothing comes of it.
        failed: String,
    },
}

/// A fix the reader took from the list.
#[derive(Debug, Clone, PartialEq)]
pub struct TakenFix {
    pub fix: LspCodeAction,
    pub purpose: RefactorPurpose,
    /// Nothing else on the list reads the same, so the fix can be found again
    /// when the server is asked again.
    pub distinct: bool,
}

/// One file before and after a change, by its path in the worktree: as it is
/// on disk, any byte order mark included, or for the open file, as its buffer
/// has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    path: PathBuf,
    before: Arc<str>,
    after: String,
}

/// The files an answer reaches beyond the buffer, as they were read.
#[derive(Debug, Clone)]
pub struct FilesRead {
    texts: Arc<[LspFileText]>,
    /// What becomes of them, or why the answer can't be followed.
    others: Result<OtherFiles, String>,
}

/// The files a change reaches beyond the buffer, and the folder they were
/// read in, which any write is held to.
#[derive(Debug, Clone)]
struct OtherFiles {
    root: Arc<crate::fs_safety::Root>,
    changes: Arc<[FileChange]>,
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
    others: OtherFiles,
}

impl WorkspaceChange {
    pub(super) fn files(&self) -> usize {
        self.others.changes.len() + usize::from(self.own.is_some())
    }
}

/// Why nothing happened, or that it was undone, until the caret next moves.
pub(super) struct Said {
    pub(super) heading: String,
    pub(super) detail: String,
    caret: Option<LspPosition>,
}

/// What was changed, until the reader closes it, takes it back or makes
/// another change.
pub(super) struct Done {
    pub(super) change: WorkspaceChange,
    pub(super) problem: Option<String>,
}

/// What stands under the editor about changes across files.
pub(super) enum RefactorNotice<'a> {
    /// The files being changed, which may take a while where there are many.
    Writing(String),
    Said(&'a Said),
    Done(&'a Done),
}

/// An answer that reaches other files, on its way to being made.
///
/// Agents write files no server is told about, so its places may be those of
/// an older version. The files are read and shown to the server as open
/// documents, whose text it takes before the request that follows, where a
/// notice that a file changed may be acted on any time later. The edits are
/// made once that answer is the one the files were read for: it then holds
/// for the text that was read, which the writes are held to.
pub(super) struct Asking {
    ticket: u64,
    edit: LspWorkspaceEdit,
    purpose: RefactorPurpose,
    round: u8,
    read: Option<Result<OtherFiles, String>>,
}

/// How many different answers are followed before the reader is told that
/// the files won't hold still.
const ROUNDS: u8 = 3;

/// The change being written, or undone, by a worker.
struct Running {
    ticket: u64,
    change: WorkspaceChange,
    back: bool,
    /// The buffer took its part, and gives it back if the files can't.
    put: bool,
    /// The reader asked to save meanwhile.
    save_asked: bool,
}

/// This pane's changes across files.
#[derive(Default)]
pub(super) struct Refactors {
    said: Option<Said>,
    done: Option<Done>,
    running: Option<Running>,
    next_ticket: u64,
}

impl RepositoryRuntime {
    /// What to say under the editor about the last change, if anything.
    pub(super) fn refactor_notice(&self) -> Option<RefactorNotice<'_>> {
        if let Some(running) = &self.refactors.running {
            let files = counted_files(running.change.files());
            return Some(RefactorNotice::Writing(if running.back {
                format!("Putting back {files}\u{2026}")
            } else {
                format!("Changing {files}\u{2026}")
            }));
        }
        if let Some(said) = &self.refactors.said
            && said.caret == self.cursor_position()
        {
            return Some(RefactorNotice::Said(said));
        }
        self.refactors
            .done
            .as_ref()
            .filter(|done| done.change.path.as_deref() == self.selected_path())
            .map(RefactorNotice::Done)
    }

    /// Whether files are being written for a change made here, which ends
    /// like a save: until then the pane, its file and the window stay.
    pub const fn refactor_running(&self) -> bool {
        self.refactors.running.is_some()
    }

    /// Stands as if a rename's files were being written, in `root`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn write_files_for_test(&mut self, root: &Path) {
        self.refactors.running = Some(Running {
            ticket: 0,
            change: WorkspaceChange {
                purpose: RefactorPurpose::Rename {
                    old: "old".into(),
                    new: "new".into(),
                },
                path: None,
                own: None,
                others: OtherFiles {
                    root: Arc::new(crate::editor::open_read_root(root).unwrap()),
                    changes: Arc::default(),
                },
            },
            back: false,
            put: false,
            save_asked: false,
        });
    }

    /// Notes a save asked for while files are being written for a change
    /// made here, which it follows. Whether one is.
    pub(super) fn save_follows_refactor(&mut self) -> bool {
        let Some(running) = &mut self.refactors.running else {
            return false;
        };
        running.save_asked = true;
        true
    }

    /// Says something that stands until the caret moves.
    pub fn say_refactor(&mut self, heading: impl Into<String>, detail: impl Into<String>) {
        self.refactors.said = Some(Said {
            heading: heading.into(),
            detail: detail.into(),
            caret: self.cursor_position(),
        });
    }

    /// Gives up the way back from the last change.
    pub fn close_refactor_notice(&mut self) {
        self.refactors.done = None;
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
        self.refactors.said = None;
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
            // The answer on its way is about the name before.
            self.language.asking = None;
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
        let request = (at, old.clone(), wanted.to_owned());
        self.language.asking = None;
        Some(request)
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
        // A right click inside the selection asks about the selection.
        if let Some(at) = at
            && !self.selection_holds(at)
        {
            self.move_cursor_to(at);
        }
        self.dismiss_editor_results();
        self.refactors.said = None;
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

    fn selection_holds(&self, at: LspPosition) -> bool {
        let DocumentState::Editable(document) = &self.document else {
            return false;
        };
        let cursor = document.content.selected_cursor();
        cursor
            .selection
            .and_then(|other| caret_position(&document.content, other))
            .zip(caret_position(&document.content, cursor.position))
            .is_some_and(|(other, caret)| caret.min(other) <= at && at <= caret.max(other))
    }

    /// Shows that the server is at work, until it answers or the reader
    /// closes it.
    pub fn wait_for_refactor(&mut self, doing: impl Into<String>, failed: impl Into<String>) {
        self.language.refactor = Some(RefactorPopup::Working {
            doing: doing.into(),
            failed: failed.into(),
        });
    }

    /// What to say if the name being typed, or what the server is working on,
    /// has to be given up.
    pub(super) fn refactor_heading(&self) -> Option<String> {
        match self.language.refactor.as_ref()? {
            RefactorPopup::Naming { old, new, .. } => Some(
                RefactorPurpose::Rename {
                    old: old.clone(),
                    new: new.clone(),
                }
                .failed(),
            ),
            RefactorPopup::Working { failed, .. } => Some(failed.clone()),
            RefactorPopup::Fixes { .. } => None,
        }
    }

    /// Closes the rename field or the fixes when their document goes away.
    pub fn close_refactor_popup(&mut self) {
        self.language.close_refactor();
    }

    pub fn show_fixes(&mut self, items: Vec<LspCodeAction>) {
        self.language.close_refactor();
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

    /// The fix Enter takes, while fixes are listed.
    pub fn selected_fix(&self) -> Option<(usize, CompletionEpoch)> {
        match &self.language.refactor {
            Some(RefactorPopup::Fixes { list, selected, .. }) => Some((*selected, *list)),
            _ => None,
        }
    }

    /// Takes the fix chosen from `list`, if that list is still on screen.
    pub fn take_fix(&mut self, index: usize, list: CompletionEpoch) -> Option<TakenFix> {
        let Some(RefactorPopup::Fixes {
            list: shown, items, ..
        }) = &self.language.refactor
        else {
            return None;
        };
        if *shown != list {
            return None;
        }
        let fix = items.get(index)?.clone();
        let distinct = fix.again_in(items).is_ok();
        let purpose = RefactorPurpose::Fix {
            title: fix.title.clone(),
        };
        self.language.asking = None;
        self.wait_for_refactor(
            format!("Applying \u{201c}{}\u{201d}\u{2026}", fix.title),
            purpose.failed(),
        );
        Some(TakenFix {
            fix,
            purpose,
            distinct,
        })
    }

    /// Says why the server didn't do as asked, in the field where the reader
    /// is still typing a name and under the editor otherwise.
    pub fn refactor_failed(&mut self, heading: String, error: &LspError) {
        self.language.asking = None;
        if matches!(self.language.refactor, Some(RefactorPopup::Working { .. })) {
            self.language.refactor = None;
        }
        let detail = match error {
            // The reader's own cancelling never gets here: the server gave up.
            LspError::Cancelled => {
                "The language server stopped working on this. Try again.".to_owned()
            }
            LspError::UnknownDocument(_) => {
                "The language server isn't ready for this file yet. Try again.".to_owned()
            }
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
    /// The buffer takes its part as one undo step. An answer that reaches
    /// other files is confirmed first, as [`Asking`] has it. `unsaved` names
    /// the files other panes hold unsaved edits of, which a write would put
    /// at odds with their file.
    pub fn apply_workspace_edit(
        &mut self,
        card: CardId,
        edit: LspWorkspaceEdit,
        purpose: RefactorPurpose,
        unsaved: Vec<PathBuf>,
    ) -> Task<RepositoryAction> {
        self.refactors.said = None;
        if self.refactors.running.is_some() {
            return self.refuse_refactor(
                card,
                &purpose,
                "The change before it is still being written. Try again.",
            );
        }
        let asking = self
            .language
            .asking
            .take()
            .filter(|asking| asking.purpose == purpose && asking.read.is_some());
        self.flush_lsp_change();
        let DocumentState::Editable(document) = &self.document else {
            return Task::none();
        };
        let source = document.source.clone();
        if edit
            .files
            .iter()
            .any(|file| file.coordinates != LspCoordinates::Scalar)
        {
            let round = match asking {
                Some(Asking {
                    edit: before,
                    read: Some(read),
                    ..
                }) if before == edit => {
                    return match read {
                        Ok(files) => self.make_workspace_edit(card, edit, purpose, files, unsaved),
                        Err(problem) => self.refuse_refactor(card, &purpose, problem),
                    };
                }
                Some(asking) if asking.round == ROUNDS => {
                    return self.refuse_refactor(
                        card,
                        &purpose,
                        "The files it reaches keep changing. Try again when they hold still.",
                    );
                }
                asking => asking.map_or(1, |asking| asking.round + 1),
            };
            return self.read_workspace_edit(card, edit, purpose, round, source);
        }
        // One undo step in the text on screen: nothing to explain, and saving
        // it is the reader's as after any edit.
        match self.own_change(&edit) {
            Ok(own) => {
                self.dismiss_editor_results();
                if let Some(own) = own {
                    self.put_text(&own.change.after);
                }
                Task::batch([self.markdown_task(card), self.focus_editor(card)])
            }
            Err(problem) => self.refuse_refactor(card, &purpose, problem),
        }
    }

    fn refuse_refactor(
        &mut self,
        card: CardId,
        purpose: &RefactorPurpose,
        problem: impl Into<String>,
    ) -> Task<RepositoryAction> {
        self.dismiss_editor_results();
        self.say_refactor(purpose.failed(), problem);
        self.focus_editor(card)
    }

    /// The buffer's part of `edit`. Only the buffer's own edits are counted
    /// in its characters: the manager converts those against the text it
    /// shares with the server.
    fn own_change(&self, edit: &LspWorkspaceEdit) -> Result<Option<OwnChange>, String> {
        let DocumentState::Editable(document) = &self.document else {
            return Ok(None);
        };
        let Some(file) = edit
            .files
            .iter()
            .find(|file| file.coordinates == LspCoordinates::Scalar)
        else {
            return Ok(None);
        };
        let before = document.content.text();
        let after = with_edits(&before, &file.edits, |line, text| {
            document.with_buffer_endings(line, text)
        })
        .ok_or("The language server's answer doesn't fit this file.")?;
        Ok((before != after).then(|| OwnChange {
            change: FileChange {
                path: document.source.clone(),
                before: before.into(),
                after,
            },
            save: !document.dirty,
        }))
    }

    /// Reads the files `edit` reaches beyond the buffer.
    fn read_workspace_edit(
        &mut self,
        card: CardId,
        edit: LspWorkspaceEdit,
        purpose: RefactorPurpose,
        round: u8,
        source: PathBuf,
    ) -> Task<RepositoryAction> {
        let ticket = self.next_refactor_ticket();
        let worktree = self.descriptor.worktree.clone();
        let others: Vec<_> = edit
            .files
            .iter()
            .filter(|file| file.coordinates != LspCoordinates::Scalar)
            .cloned()
            .collect();
        self.language.asking = Some(Asking {
            ticket,
            edit,
            purpose: purpose.clone(),
            round,
            read: None,
        });
        cosmic::task::future(async move {
            let read = tokio::task::spawn_blocking(move || {
                read_changes(&worktree, &source, others, &purpose)
            })
            .await
            .unwrap_or_else(|error| FilesRead {
                texts: Arc::default(),
                others: Err(error.to_string()),
            });
            RepositoryAction::WorkspaceEditRead { card, ticket, read }
        })
    }

    /// The files were read: has the server shown them and asked again.
    pub(super) fn workspace_edit_read(&mut self, ticket: u64, read: FilesRead) {
        let Some(asking) = self
            .language
            .asking
            .as_mut()
            .filter(|asking| asking.ticket == ticket)
        else {
            return;
        };
        let paths = asking
            .edit
            .files
            .iter()
            .filter(|file| file.coordinates != LspCoordinates::Scalar)
            .map(|file| file.path.clone())
            .collect();
        asking.read = Some(read.others);
        let purpose = asking.purpose.clone();
        self.lsp_intents.push(LspIntent::FilesChanged(paths));
        self.lsp_intents.push(LspIntent::ConfirmRefactor {
            purpose,
            files: read.texts,
        });
    }

    /// Makes a confirmed change: in the buffer now, and in `others` by a
    /// worker.
    fn make_workspace_edit(
        &mut self,
        card: CardId,
        edit: LspWorkspaceEdit,
        purpose: RefactorPurpose,
        others: OtherFiles,
        unsaved: Vec<PathBuf>,
    ) -> Task<RepositoryAction> {
        let own = match self.own_change(&edit) {
            Ok(own) => own,
            Err(problem) => return self.refuse_refactor(card, &purpose, problem),
        };
        let change = WorkspaceChange {
            purpose,
            path: self.selected_path().map(Path::to_path_buf),
            own,
            others,
        };
        self.dismiss_editor_results();
        let written = self
            .write_refactor(card, change, false, unsaved)
            .unwrap_or_else(|refused| {
                let (change, problem) = *refused;
                self.say_refactor(change.purpose.failed(), problem);
                Task::none()
            });
        Task::batch([written, self.focus_editor(card)])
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
        let Some(Done { mut change, .. }) = self.refactors.done.take() else {
            return Task::none();
        };
        self.refactors.said = None;
        let save = !self.is_dirty();
        let saving = self.is_saving();
        let stepped_back = change
            .own
            .as_ref()
            .is_some_and(|own| self.holds(&own.change, &own.change.before));
        if let Some(own) = &mut change.own {
            // Read now: the file may have been saved, or edited back, since.
            // One the reader has undone by hand, or whose save is still on its
            // way, is saved if the change was.
            own.save = save || (own.save && (stepped_back || saving));
        }
        self.write_refactor(card, change, true, unsaved)
            .unwrap_or_else(|refused| {
                let (change, problem) = *refused;
                self.refactors.done = Some(Done {
                    change,
                    problem: Some(problem),
                });
                Task::none()
            })
    }

    /// Changes the buffer and hands the other files to a worker, or gives
    /// the change back with why nothing was done.
    fn write_refactor(
        &mut self,
        card: CardId,
        change: WorkspaceChange,
        back: bool,
        unsaved: Vec<PathBuf>,
    ) -> Result<Task<RepositoryAction>, Box<(WorkspaceChange, String)>> {
        let refused = |change, problem: &str| Err(Box::new((change, problem.to_owned())));
        let put = match &change.own {
            None => None,
            Some(own) => {
                let (from, to) = own.change.sides(back);
                if self.holds(&own.change, from) {
                    Some(to.to_owned())
                } else if self.holds(&own.change, to) {
                    None
                } else {
                    return refused(
                        change,
                        "This file was edited since. Undo those edits first, then undo this.",
                    );
                }
            }
        };
        let own_file = if change.own.as_ref().is_some_and(|own| own.save) {
            let file = match &self.document {
                DocumentState::Editable(document) if document.active_save.is_none() => self
                    .original_editor_root
                    .clone()
                    .filter(|_| self.original_read_attested)
                    .map(|root| OwnFile {
                        root,
                        path: document.source.clone(),
                        hash: document.disk_hash,
                        ask: document.write_protection != WriteProtection::Allowed,
                    }),
                _ => None,
            };
            let Some(file) = file else {
                return refused(
                    change,
                    if self.is_saving() {
                        "This file is still being saved. Try again in a moment."
                    } else {
                        "This file can't be saved right now. Save it, then try again."
                    },
                );
            };
            Some(file)
        } else {
            None
        };
        let Some((window, known)) = self
            .save_recovery_window
            .clone()
            .zip(self.known_checkout_paths.clone())
        else {
            return refused(change, "These files can't be changed safely right now.");
        };
        let worktree = self.descriptor.worktree.clone();
        let operation = match crate::operation_recovery::begin_operation(
            &window,
            worktree.clone(),
            Arc::clone(&change.others.root),
        ) {
            Ok(operation) => operation,
            Err(problem) => return refused(change, &problem),
        };
        if let Some(text) = &put {
            self.put_text(text);
        }
        let ticket = self.next_refactor_ticket();
        let own_path = change.own.as_ref().map(|own| own.change.path.clone());
        let writer = Writer {
            files: change.others.clone(),
            own: own_file,
            window,
            scope: worktree.clone(),
            known,
        };
        self.refactors.running = Some(Running {
            ticket,
            change,
            back,
            put: put.is_some(),
            save_asked: false,
        });
        let written = cosmic::task::future(async move {
            let write = async move {
                operation.turn().await?;
                tokio::task::spawn_blocking(move || {
                    operation.start();
                    let paths = writer.files.changes.iter().map(|file| &file.path);
                    let result = refuse_unsaved(&worktree, paths.chain(&own_path), &unsaved)
                        .and_then(|()| writer.write(back));
                    operation.finish(None);
                    result
                })
                .await
                .unwrap_or_else(|error| Err(error.to_string()))
            };
            let result = write.await;
            RepositoryAction::WorkspaceEditWritten {
                card,
                ticket,
                result,
            }
        });
        Ok(Task::batch([written, self.markdown_task(card)]))
    }

    /// The other files were written, or none of them was.
    pub(super) fn workspace_edit_written(
        &mut self,
        card: CardId,
        ticket: u64,
        result: Result<(), String>,
    ) -> Task<RepositoryAction> {
        let Some(Running {
            change,
            back,
            put,
            save_asked,
            ..
        }) = self
            .refactors
            .running
            .take_if(|running| running.ticket == ticket)
        else {
            return Task::none();
        };
        let mut save = save_asked;
        let mut tasks = Vec::new();
        match result {
            Ok(()) => {
                let worktree = &self.descriptor.worktree;
                let paths = change
                    .others
                    .changes
                    .iter()
                    .map(|file| worktree.join(&file.path))
                    .collect();
                self.lsp_intents.push(LspIntent::FilesChanged(paths));
                save |= change.own.as_ref().is_some_and(|own| {
                    own.save && self.holds(&own.change, own.change.sides(back).1)
                });
                if back {
                    let mut undone = change.purpose.undone();
                    if let Some(own) = &change.own
                        && !self.holds(&own.change, &own.change.before)
                    {
                        undone.push(' ');
                        undone.push_str(KEEPS_ITS_PART);
                    }
                    self.say_refactor(
                        format!("Undone in {}", counted_files(change.files())),
                        undone,
                    );
                } else {
                    self.refactors.done = Some(Done {
                        change,
                        problem: None,
                    });
                    // The reader may have undone this file's part meanwhile.
                    self.note_refactor_stepped();
                }
            }
            Err(mut problem) => {
                if put && let Some(own) = &change.own {
                    let (from, to) = own.change.sides(back);
                    if self.holds(&own.change, to) {
                        self.put_text(from);
                    } else if !self.holds(&own.change, from) {
                        problem.push(' ');
                        problem.push_str(KEEPS_ITS_PART);
                    }
                }
                if back {
                    self.refactors.done = Some(Done {
                        change,
                        problem: Some(problem),
                    });
                } else {
                    self.say_refactor(change.purpose.failed(), problem);
                }
                tasks.push(self.markdown_task(card));
            }
        }
        if save && self.is_dirty() {
            // The shell readied saves before the files were written.
            tasks.push(self.request_save(card, false));
        }
        Task::batch(tasks)
    }

    /// Undo and Redo in the buffer step over its part of the last change and
    /// leave the other files: says so, beside the way to take those along.
    pub(super) fn note_refactor_stepped(&mut self) {
        let Some(done) = &self.refactors.done else {
            return;
        };
        let back = done
            .change
            .own
            .as_ref()
            .is_some_and(|own| self.holds(&own.change, &own.change.before));
        if let Some(done) = &mut self.refactors.done {
            done.problem = back.then(|| {
                "Only this file has its old text again. Undo puts the others back too.".into()
            });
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

const KEEPS_ITS_PART: &str = "This file was edited meanwhile and keeps its part.";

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
/// Every file is read even then: shown them all, the server may answer with
/// something that can.
fn read_changes(
    worktree: &Path,
    own: &Path,
    files: Vec<crate::lsp::LspFileEdits>,
    purpose: &RefactorPurpose,
) -> FilesRead {
    let root = match crate::editor::open_read_root(worktree) {
        Ok(root) => root,
        Err(error) => {
            return FilesRead {
                texts: Arc::default(),
                others: Err(error.to_string()),
            };
        }
    };
    let mut texts = Vec::with_capacity(files.len());
    let mut changes: BTreeMap<PathBuf, FileChange> = BTreeMap::new();
    let mut problem = None;
    for file in files {
        let name = file.path.clone();
        match read_change(worktree, &root, file, purpose, &mut texts) {
            Ok(change) => {
                // One file under two names would be written twice, the second
                // time over what the first wrote.
                if change.path == own || changes.insert(change.path.clone(), change).is_some() {
                    let name = name.strip_prefix(worktree).unwrap_or(&name).display();
                    problem.get_or_insert(format!("{name} is reached under two names."));
                }
            }
            Err(error) => {
                problem.get_or_insert(error);
            }
        }
    }
    FilesRead {
        texts: texts.into(),
        others: match problem {
            Some(problem) => Err(problem),
            None => Ok(OtherFiles {
                root: Arc::new(root),
                changes: changes
                    .into_values()
                    .filter(|change| *change.before != *change.after)
                    .collect(),
            }),
        },
    }
}

fn read_change(
    worktree: &Path,
    root: &crate::fs_safety::Root,
    file: crate::lsp::LspFileEdits,
    purpose: &RefactorPurpose,
    texts: &mut Vec<LspFileText>,
) -> Result<FileChange, String> {
    let relative = within(worktree, &file.path)
        .ok_or_else(|| format!("{} is outside this folder.", file.path.display()))?;
    let name = relative.display().to_string();
    let loaded = crate::editor::load_file_at(root, &relative, crate::editor::PdfTone::Original)
        .map_err(|error| format!("{name}: {error}."))?;
    let FileContent::Editable { text, .. } = loaded.content else {
        return Err(format!("{name} isn't a text file that can be edited here."));
    };
    // Open files, the server and its answers all leave the mark out.
    let (mark, text) = super::document::split_mark(text);
    let text: Arc<str> = text.into();
    texts.push(LspFileText {
        path: file.path,
        text: Arc::clone(&text),
    });
    let doesnt_fit = || {
        format!(
            "The language server has an older version of {name}. Wait for it to catch up, or restart it, then try again."
        )
    };
    let edits = crate::lsp::scalar_edits(&text, file.edits).map_err(|_| doesnt_fit())?;
    if let RefactorPurpose::Rename { old, .. } = purpose
        && !names_replaced(&text, &edits, old)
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
    if retained_save::write_protected(root, &loaded.source) {
        return Err(format!("{name} is read-only."));
    }
    Ok(FileChange {
        path: loaded.source,
        before: [mark, &text].concat().into(),
        after: [mark, &after].concat(),
    })
}

/// Whether what a rename replaces is the old name, in the file as it is on
/// disk now. A server that hasn't noticed an agent's change to the file
/// answers with places that hold something else.
fn names_replaced(text: &str, edits: &[LspTextEdit], old: &str) -> bool {
    let lines: Vec<&str> = text.split('\n').collect();
    edits
        .iter()
        .filter(|edit| edit.range.start != edit.range.end)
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

/// The buffer's file, which is saved once the others are written and so has
/// to be one a save would take.
struct OwnFile {
    root: Arc<crate::fs_safety::Root>,
    path: PathBuf,
    /// What the buffer knows the file to hold.
    hash: blake3::Hash,
    /// The reader hasn't said to write it although it is read-only.
    ask: bool,
}

impl OwnFile {
    fn check(&self) -> Result<(), String> {
        let name = self.path.display();
        if retained_save::content_hash(&self.root, &self.path) != Some(self.hash) {
            return Err(format!("{name} has changed since."));
        }
        if self.ask && retained_save::write_protected(&self.root, &self.path) {
            return Err(format!("{name} is read-only."));
        }
        Ok(())
    }
}

impl FileChange {
    /// The text a step replaces and the one it writes.
    fn sides(&self, back: bool) -> (&str, &str) {
        if back {
            (&self.after, &self.before)
        } else {
            (&self.before, &self.after)
        }
    }
}

/// How many files are written at once. Most of writing one is waiting for the
/// disk to have it, which it does for several in about the time of one. Each
/// holds some ten of the 128 descriptors all saves share, and saves elsewhere
/// need theirs meanwhile.
const MAX_WRITERS: usize = 6;

/// Whether the files after one that can't be written still are.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OnRefusal {
    Stop,
    GoOn,
}

/// Keeps the other writers from going on to more files once one panics.
struct StopOnPanic<'a>(&'a AtomicBool);

impl Drop for StopOnPanic<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.store(true, Ordering::Relaxed);
        }
    }
}

/// Why a file wasn't written, in words.
enum Unwritten {
    /// No place for its recovery copy, so nothing was touched.
    NoRoom(String),
    Refused(String),
}

impl Unwritten {
    fn problem(&self) -> &str {
        match self {
            Self::NoRoom(problem) | Self::Refused(problem) => problem,
        }
    }
}

/// Writes the files of a change the way an ordinary save writes one: each
/// only while it holds the text it is changed from, up to the moment it is
/// replaced.
struct Writer {
    files: OtherFiles,
    own: Option<OwnFile>,
    window: crate::operation_recovery::Shared,
    scope: PathBuf,
    known: Vec<PathBuf>,
}

impl Writer {
    /// Writes every file, or puts back those already written.
    fn write(&self, back: bool) -> Result<(), String> {
        if let Some(own) = &self.own {
            own.check()
                .map_err(|problem| format!("{problem} No other file was changed."))?;
        }
        let changes: Vec<&FileChange> = self.files.changes.iter().collect();
        let written = self.write_each(&changes, back, OnRefusal::Stop);
        // What had no room isn't tried again after a refusal, which is then
        // the reason.
        if let Some(problem) = written
            .iter()
            .filter_map(|(_, result)| result.as_ref().err())
            .min_by_key(|unwritten| matches!(unwritten, Unwritten::NoRoom(_)))
            .map(Unwritten::problem)
        {
            // A write may fail after its text is in place.
            let landed = |change: &FileChange| {
                retained_save::content_hash(&self.files.root, &change.path)
                    == Some(blake3::hash(change.sides(back).1.as_bytes()))
            };
            let landed: Vec<&FileChange> = written
                .iter()
                .filter(|(change, result)| result.is_ok() || landed(change))
                .map(|(change, _)| *change)
                .collect();
            return Err(self.put_back(&landed, back, problem));
        }
        match self.own.as_ref().map_or(Ok(()), OwnFile::check) {
            Ok(()) => Ok(()),
            Err(problem) => Err(self.put_back(&changes, back, &problem)),
        }
    }

    fn put_back(&self, written: &[&FileChange], back: bool, problem: &str) -> String {
        let stuck: Vec<String> = self
            .write_each(written, !back, OnRefusal::GoOn)
            .into_iter()
            .filter(|(_, result)| result.is_err())
            .map(|(change, _)| change.path.display().to_string())
            .collect();
        if stuck.is_empty() {
            format!("{problem} No other file was changed.")
        } else {
            format!(
                "{problem} These were changed and couldn't be put back: {}.",
                stuck.join(", ")
            )
        }
    }

    /// Writes files several at a time, each by itself as safe as a save, and
    /// says in their order what became of those it came to.
    fn write_each<'a>(
        &self,
        changes: &[&'a FileChange],
        back: bool,
        on_refusal: OnRefusal,
    ) -> Vec<(&'a FileChange, Result<(), Unwritten>)> {
        let next = AtomicUsize::new(0);
        let refused = AtomicBool::new(false);
        let stopped = || on_refusal == OnRefusal::Stop && refused.load(Ordering::Relaxed);
        let write = |change: &FileChange| {
            let result = self.write_one(change, back);
            if matches!(result, Err(Unwritten::Refused(_))) {
                refused.store(true, Ordering::Relaxed);
            }
            result
        };
        let work = || {
            let _stop = StopOnPanic(&refused);
            let mut done = Vec::new();
            while !stopped() {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(change) = changes.get(index) else {
                    break;
                };
                // Its other name may be among the files too. Looked up now, as
                // links come and go between a change and its undo.
                let linked = retained_save::hard_linked(&self.files.root, &change.path);
                done.push((index, (!linked).then(|| write(change))));
            }
            done
        };
        let mut done = std::thread::scope(|scope| {
            // This thread writes too, so one that can't start is only slower.
            let others: Vec<_> = (1..MAX_WRITERS.min(changes.len()))
                .filter_map(|_| {
                    std::thread::Builder::new()
                        .name("change-files".into())
                        .spawn_scoped(scope, work)
                        .ok()
                })
                .collect();
            let mut done = work();
            for other in others {
                match other.join() {
                    Ok(more) => done.extend(more),
                    Err(panic) => std::panic::resume_unwind(panic),
                }
            }
            done
        });
        done.sort_unstable_by_key(|(index, _)| *index);
        done.into_iter()
            .filter_map(|(index, result)| {
                let change = changes[index];
                // It was left for now, or there may have been no room for it
                // beside the others.
                let result = match result {
                    None | Some(Err(Unwritten::NoRoom(_))) if !stopped() => Some(write(change)),
                    result => result,
                };
                Some((change, result?))
            })
            .collect()
    }

    fn write_one(&self, change: &FileChange, back: bool) -> Result<(), Unwritten> {
        use crate::filesystem_recovery_context::FilesystemRecoveryContext;
        let root = &self.files.root;
        let name = change.path.display();
        let (from, to) = change.sides(back);
        if retained_save::write_protected(root, &change.path) {
            return Err(Unwritten::Refused(format!("{name} is read-only.")));
        }
        // What couldn't be cleaned up after stays in the window's custody, as
        // after a save.
        let retain = |authority| {
            crate::operation_recovery::retain_shared(
                &self.window,
                Some(self.scope.clone()),
                authority,
            );
        };
        let context = FilesystemRecoveryContext::acquire_for_save(root, &change.path, &self.known)
            .map_err(|error| {
                let problem = format!("{name}: {}.", error.message);
                match error.authority {
                    Some(authority) => {
                        retain(authority);
                        Unwritten::Refused(problem)
                    }
                    None => Unwritten::NoRoom(problem),
                }
            })?;
        let written = retained_save::save_file_at(
            root,
            &change.path,
            to,
            blake3::hash(from.as_bytes()),
            false,
            &context,
        );
        let written = retained_save::finish_context(&context, written);
        let authority = match &written {
            Ok(outcome) => outcome.recovery_authority(),
            Err(error) => error.recovery_authority(),
        };
        if let Some(authority) = authority {
            retain(authority.clone());
        }
        match written.as_ref().map(|outcome| outcome.outcome()) {
            Ok(SaveOutcome::Saved { .. }) => Ok(()),
            Ok(SaveOutcome::Conflict { .. }) => {
                Err(Unwritten::Refused(format!("{name} has changed since.")))
            }
            Err(error) => Err(Unwritten::Refused(format!("{name}: {error}"))),
        }
    }
}

#[cfg(test)]
mod tests;
