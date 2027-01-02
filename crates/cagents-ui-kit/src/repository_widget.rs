//! Native repository-card state, asynchronous file review tasks, and focused UI.

use std::{
    borrow::Cow,
    cell::Cell,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

#[path = "editor_widget.rs"]
pub mod text_editor;

pub mod agent_instructions;
mod conflicts;
mod device_host;
mod diff_find;
mod diff_layout;
pub mod diff_menu;
pub mod diff_quote;
mod diff_selection;
mod diff_viewport;
mod diff_wrap;
mod document;
mod file_history;
mod file_host;
mod match_target;
mod refactor;
mod runtime;
mod save_and_reload;
mod trail;
mod typing;
mod update;
mod view;
pub use conflicts::KeptLines;
pub use device_host::{EarlierSaves, SelectedDevice, UnreachableDevice};
pub use diff_selection::{DiffKeyboard, LinesRef};
pub use diff_viewport::DiffMoves;
pub use file_host::{DeviceFiles, FileHost};
pub use match_target::{MatchMiss, MatchTarget};
use refactor::{Done, RefactorNotice, RefactorPopup, Refactors};
pub use refactor::{FilesRead, RefactorAction, RefactorPurpose, TakenFix};
pub use runtime::ClosingSave;
pub use trail::Travel;
pub use typing::LineEdit;
pub use view::{
    ComparisonNote, DiffReview, DiffReviewHost, DiffShownPart, DiffViewAction, FileStepper,
    ReviewAction, ReviewLineFence, diff_focus_id, editor_focus_id, find_focus_id, focus_restore_id,
    no_text_summary, preview_focus_id, replace_focus_id, selected_file_chrome_mapped_with,
    selected_file_toolbar, selected_file_toolbar_mapped_with, selected_file_toolbar_with,
    toolbar_overflow_content_id, toolbar_overflow_id, view, view_with_review, view_with_tab_focus,
};
#[cfg(test)]
use view::{
    DIFF_MARKER_WIDTH, DIFF_ROW_PADDING, DiffAnnotationMeasure, DiffFold, DiffHorizontalContent,
    DiffScrollGeometry, DiffScrollObserver, DiffScrollPolicy, DiffViewportReport, DrawnCode,
    FileView, completion_row, diff_fold_row, diff_model_view, diff_model_view_with_review,
    diff_surface, diff_surface_with_review, disk_comparison_view, editable_document_view,
    editor_surface, file_views, find_strip, inline_diff_row, inline_diff_row_with_review,
    pdf_document_view, replace_field_key, split_diff_row, split_diff_row_with_review,
    staging_choices,
};
use view::{
    DiffReviewContext, DiffTypography, corresponding_change, corresponding_row, diff_row_lines,
    local_file_error_detail, read_only_detail,
};
#[cfg(test)]
mod live_tests;
use crate::file_search::names::{self, MAX_FILE_SEARCH_VISITS};
pub use crate::file_search::names::{SearchCoverage, SearchStop};
use crate::file_watch::{FileWatch, Target as WatchTarget};
use file_history::{DiskRevision, FileHistories, FileHistory};
#[cfg(test)]
mod indentation_tests;
mod preview;
mod preview_find;
#[cfg(test)]
pub(crate) mod retained_save_tests;
/// Fixtures the application's tests share with this module's.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
use diff_layout::{DiffLayout, DisplayRow, RowOffsets};

pub use text_editor::{Action as EditorAction, Edit as EditorEdit};

use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, renderer,
    widget::{Operation, Tree},
};
use cosmic::{
    Element,
    iced::{self, Alignment, Font, Length, Task, keyboard},
    widget::{self, markdown},
};

use crate::{
    design::space,
    diff_view::{
        DIFF_FONT_SIZE, DIFF_LINE_HEIGHT, DiffMode, DiffModel, DiffPalette, DiffRowKind, HunkRef,
        InlineDiffRow, PatchTarget, RenderedDiff, SplitDiffRow, SyntaxSpan, build_document_diff,
        build_working_diff, diff_added_source_lines, diff_fold_background, diff_gutter_text,
        styled_line_spans,
    },
    editor::{
        FileContent, FileIoError, LinkRefusal, LoadedFile, OversizeKind, ReadOnlyReason,
        SaveDurability, SaveOutcome,
        language::{self, DocumentLanguage},
    },
    editor_history::{Basis, EditBuffer, EditKind, History, Replay, TextChange},
    lsp::{LspCompletionItem, LspDocumentId, LspPosition, LspRange, LspTextEdit},
    model::{CardId, RepositoryView},
    repository::{
        CancellationToken, ChangeArea, ChangeKind, ChangedPath, CommitSummary, Conflict,
        ConflictKind, ConflictSide, DiffBasis, DiffContent, DiffSide, FileInventoryDigest,
        FileInventoryRead, HISTORY_PAGE_SIZE, HistoryRequest, HistoryRevision, MAX_DIFF_SIDE_BYTES,
        MAX_FILE_INVENTORY_OUTPUT_BYTES, Oid, ProcessFailureKind, RepoPath, RepositoryError,
        RepositoryService, RepositorySnapshot, ResolveConflictRequest, ShownConflict,
        StatusSnapshot, ValidatedRefName, WorkingFiles,
    },
    ui_controls::{Icon, icon_button},
};

/// Whether what a pane shows leaves room for a review's comments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommentRoom {
    /// They show, or will once the comparison is read.
    Shown,
    /// Something else is shown in the comparison's place, such as a preview.
    Covered,
    /// The pane isn't on a file that would show them.
    Elsewhere,
    /// There is no comparison, or it couldn't be read, so there is nowhere to
    /// show them.
    Failed,
}

/// What [`RepositoryAction::StageHunk`] and
/// [`RepositoryAction::StageLines`] ask of Git.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HunkStaging {
    /// The change is the whole file: stage or unstage it as a file.
    File(crate::repository::PathSelection),
    /// Apply these hunks to the index.
    Patch(crate::repository::IndexPatchRequest),
}

/// The hunk actions a comparison offers: staging (`Some(true)`), unstaging
/// (`Some(false)`) or neither, and whether it can revert.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct HunkOffers {
    stage: Option<bool>,
    revert: bool,
}

/// The other path Git paired with a changed file in one area.
///
/// The old side of that area's comparison reads it either way. Only a rename
/// makes it part of the change: a copy's source is an independent file whose
/// own staged or unstaged changes a mutation of the copy must leave alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OldPath {
    Renamed(PathBuf),
    Copied(PathBuf),
}

impl OldPath {
    /// The pairing a source-control status row reports, by its change kind.
    pub fn from_changed_path(entry: &ChangedPath) -> Option<Self> {
        let path = entry.old_path.as_ref()?.as_path().to_owned();
        match entry.kind {
            ChangeKind::Renamed => Some(Self::Renamed(path)),
            ChangeKind::Copied => Some(Self::Copied(path)),
            _ => None,
        }
    }

    pub fn path(&self) -> &Path {
        match self {
            Self::Renamed(path) | Self::Copied(path) => path,
        }
    }

    /// The source a mutation must act on together with the path itself.
    fn rename_source(&self) -> Option<&Path> {
        match self {
            Self::Renamed(path) => Some(path),
            Self::Copied(_) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RepositoryFile {
    pub path: PathBuf,
    pub staged_old_path: Option<OldPath>,
    pub unstaged_old_path: Option<OldPath>,
    pub staged: bool,
    pub unstaged: bool,
    pub status: Option<String>,
    pub directory: bool,
    /// What the index holds for a tracked change. Staging new contents can
    /// leave the status code as it was, and this is what then shows that the
    /// staged and unstaged comparisons are out of date.
    pub index_oid: Option<String>,
    /// Git couldn't merge the file, and the index has no one version of it.
    /// Both `staged` and `unstaged` are set then.
    pub conflicted: bool,
}

impl RepositoryFile {
    fn changed(&self) -> bool {
        self.staged || self.unstaged
    }

    /// Whether a change that was committed can be back among the file's own.
    /// One in conflict is still being merged.
    fn holds_change(&self) -> bool {
        self.changed() && !self.conflicted
    }

    /// Whether this comparison has anything to show for this file.
    ///
    /// Only the two working bases are answerable from a file's status: a
    /// committed comparison reads two trees and can differ for a file with no
    /// local change at all, so it is always offered.
    fn has_basis(&self, basis: &DiffBasis) -> bool {
        match basis {
            DiffBasis::HeadToIndex => self.staged && !self.conflicted,
            DiffBasis::IndexToWorktree => self.unstaged,
            // A pull request comparison is installed by a review surface with
            // a synthetic file, and it must survive every status refresh the
            // way the other immutable bases do.
            DiffBasis::MergeBaseToHead { .. }
            | DiffBasis::CommitToParent { .. }
            | DiffBasis::PullRequest { .. }
            | DiffBasis::PullRequestSince { .. } => true,
        }
    }

    /// The rename or copy source the old side of this comparison must read.
    ///
    /// `git status` reports a rename source per area, which is where both
    /// working bases get theirs. A committed comparison's rename detection
    /// belongs to the range that produced the file list, and the card's list
    /// comes from the working tree, so nothing is invented here.
    fn previous_path(&self, basis: &DiffBasis) -> Option<PathBuf> {
        self.old_path(basis).map(|old| old.path().to_owned())
    }

    /// [`Self::previous_path`], with whether it was renamed or copied.
    fn old_path(&self, basis: &DiffBasis) -> Option<&OldPath> {
        match basis {
            DiffBasis::HeadToIndex => self.staged_old_path.as_ref(),
            DiffBasis::IndexToWorktree => self.unstaged_old_path.as_ref(),
            DiffBasis::MergeBaseToHead { .. }
            | DiffBasis::CommitToParent { .. }
            | DiffBasis::PullRequest { .. }
            | DiffBasis::PullRequestSince { .. } => None,
        }
    }
}

fn status_with_unstaged_change(status: Option<&str>, already_unstaged: bool) -> String {
    if already_unstaged {
        return status.unwrap_or(" M").into();
    }
    match status {
        None => " M".into(),
        Some(status) => {
            let staged = status.chars().next().filter(char::is_ascii).unwrap_or(' ');
            format!("{staged}M")
        }
    }
}

/// One choice in the card's comparison-basis control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BasisChoice {
    /// `HEAD` to index.
    Staged,
    /// Index to working tree.
    Unstaged,
    /// A comparison against committed history.
    Committed(CommittedChoice),
}

/// Why a pane cannot show a comparison beside its open buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffBasisRefusal {
    /// A save of the buffer is in flight.
    Saving,
    /// The pane shows a folder's files, which have no comparisons.
    NoComparisons,
    /// The comparison names the file's earlier path, which a pane reads only
    /// from the change it was opened for, never beside a buffer.
    Renamed,
    /// A Git change is being re-read; working comparisons wait for it.
    Refreshing,
    /// The pane's file status does not show this comparison yet.
    NotListed,
}

/// A comparison the card cannot name without asking Git: a merge base's
/// default ref comes from the remote's symbolic `HEAD`, and a commit's parent
/// comes from the commit itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommittedChoice {
    /// Merge base of the default base ref with `HEAD`.
    Branch,
    /// `HEAD`'s own commit against its first parent.
    LastCommit,
}

impl CommittedChoice {
    const fn label(self) -> &'static str {
        match self {
            Self::Branch => "Branch",
            Self::LastCommit => "Commit",
        }
    }
}

/// What resolving a committed comparison found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedBasis {
    /// A comparison ready to be read.
    Ready(DiffBasis),
    /// A branch comparison has no default base, because this repository has no
    /// `refs/remotes/<remote>/HEAD` to read one from. The refs that could
    /// serve as one are offered; a name is never guessed.
    NeedsBase { candidates: Vec<ValidatedRefName> },
    /// An unborn branch has no commit to compare against anything.
    NoCommit,
}

/// Where an outstanding committed-comparison resolution got to.
#[derive(Debug, Clone, PartialEq, Eq)]
enum BasisResolution {
    Resolving(CommittedChoice),
    /// The user must choose the base ref, because nothing resolved one.
    NeedsBase(Vec<ValidatedRefName>),
    /// The branch has no commits, so no committed comparison can resolve.
    NoCommits,
    Unavailable(String),
}

/// Where the caret sits in the open buffer, as
/// [`RepositoryRuntime::caret_status`] reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaretStatus {
    /// The caret's line, counted from one.
    pub line: usize,
    /// The caret's column in characters, counted from one.
    pub column: usize,
    /// How many lines the buffer has.
    pub lines: usize,
    /// How much is selected, if anything.
    pub selected: Option<SelectionExtent>,
}

/// The size of a selection: characters within one line, or the lines a
/// selection across lines touches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionExtent {
    Characters(usize),
    Lines(usize),
}

impl CaretStatus {
    /// The readout, such as "Ln 12, Col 5" or "Ln 12, Col 5 (3 lines selected)".
    pub fn label(&self) -> String {
        let position = format!("Ln {}, Col {}", self.line, self.column);
        match self.selected {
            None => position,
            Some(SelectionExtent::Characters(count)) => format!("{position} ({count} selected)"),
            Some(SelectionExtent::Lines(1)) => format!("{position} (1 line selected)"),
            Some(SelectionExtent::Lines(count)) => {
                format!("{position} ({count} lines selected)")
            }
        }
    }
}

/// The comparison a basis names, for the diff surface's own chrome.
///
/// A committed comparison names its ref or its commit: the whole point of a
/// fourth basis is that a user looking at one commit's diff must not see the
/// same heading as a user looking at unstaged work.
pub fn basis_label(basis: &DiffBasis) -> String {
    match basis {
        DiffBasis::IndexToWorktree => "Unstaged changes".into(),
        DiffBasis::HeadToIndex => "Staged changes".into(),
        DiffBasis::MergeBaseToHead { base_ref, .. } => {
            format!("Branch vs {}", base_ref.short_name())
        }
        DiffBasis::CommitToParent {
            oid,
            parent: Some(_),
        } => format!("Commit {}", oid.short()),
        DiffBasis::CommitToParent { oid, parent: None } => {
            format!("Root commit {}", oid.short())
        }
        DiffBasis::PullRequest {
            number, base_ref, ..
        } => format!("#{number} vs {}", base_ref.short_name()),
        DiffBasis::PullRequestSince { number, viewed, .. } => {
            format!("#{number} since you viewed {}", viewed.short())
        }
    }
}

/// The basis in one static word, for the inspector projection, which holds
/// `&'static str` and so cannot carry a ref name or a commit id.
fn basis_choice_label(basis: &DiffBasis) -> &'static str {
    match basis_choice(basis) {
        Some(BasisChoice::Staged) => "Staged",
        Some(BasisChoice::Unstaged) => "Unstaged",
        Some(BasisChoice::Committed(choice)) => choice.label(),
        None => "Pull request",
    }
}

/// Which control choice a basis was made from, so the widget can never show a
/// choice the runtime has not made. A pull request comparison is installed by
/// a review surface, not chosen here, so no control claims it.
fn basis_choice(basis: &DiffBasis) -> Option<BasisChoice> {
    match basis {
        DiffBasis::HeadToIndex => Some(BasisChoice::Staged),
        DiffBasis::IndexToWorktree => Some(BasisChoice::Unstaged),
        DiffBasis::MergeBaseToHead { .. } => Some(BasisChoice::Committed(CommittedChoice::Branch)),
        DiffBasis::CommitToParent { .. } => {
            Some(BasisChoice::Committed(CommittedChoice::LastCommit))
        }
        DiffBasis::PullRequest { .. } | DiffBasis::PullRequestSince { .. } => None,
    }
}

/// Whether a basis lives in the retained committed-diff cache: everything
/// immutable, whichever control (if any) made it.
fn is_committed_choice(basis: &DiffBasis) -> bool {
    basis.is_immutable()
}

/// What one side of a comparison is, in one word, for the inspector.
fn side_kind(side: &DiffSide) -> &'static str {
    match side {
        DiffSide::Absent => "Absent",
        DiffSide::Text { .. } => "Text",
        DiffSide::Binary { .. } => "Binary",
        DiffSide::InvalidUtf8 { .. } => "Invalid UTF-8",
        DiffSide::Oversize { .. } => "Too large",
        DiffSide::Submodule { .. } => "Submodule",
        DiffSide::Symlink { .. } => "Symlink",
        DiffSide::NotRegularFile => "Not a regular file",
        DiffSide::Unreadable { .. } => "Unreadable",
    }
}

/// The one-word state a comparison with no text rows reports.
fn no_text_kind(content: &DiffContent) -> &'static str {
    match content {
        DiffContent::Unmerged { .. } => "Conflicted",
        // At least one side is undiffable, or there would be rows; the first
        // such side is the one the reader has to be told about.
        DiffContent::Comparison { old, new, .. } => [old, new]
            .into_iter()
            .find(|side| !side.is_diffable())
            .map_or("Unavailable", side_kind),
    }
}

/// What one side of a comparison holds, in the diff surface's own words.
fn side_detail(side: &DiffSide) -> String {
    match side {
        DiffSide::Absent => "not present".into(),
        DiffSide::Text { bytes, .. } => format!("{bytes} bytes of text"),
        DiffSide::Binary { bytes } => format!("binary, {bytes} bytes"),
        DiffSide::InvalidUtf8 { bytes } => format!("not valid UTF-8, {bytes} bytes"),
        // A device window's limit is lower than this computer's, so the
        // limit is not named.
        DiffSide::Oversize { bytes } => format!("{bytes} bytes, too large to compare"),
        DiffSide::Submodule { oid: Some(oid) } => {
            format!("a submodule recorded at {}", oid.short())
        }
        DiffSide::Submodule { oid: None } => "a submodule with no recorded commit".into(),
        DiffSide::Symlink { target } => format!("a symlink to {}", target.display()),
        DiffSide::NotRegularFile => "not a regular file".into(),
        DiffSide::Unreadable { reason } => format!("unreadable: {reason}"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AsyncIdentity {
    pub card: CardId,
    pub worktree: PathBuf,
    pub path: PathBuf,
    pub generation: u64,
}

/// One thing the language server must be told about the open document.
///
/// The runtime records these; the application drains them with
/// [`RepositoryRuntime::take_lsp_intents`] and performs them, because the
/// runtime owns no [`crate::lsp::LspManager`] and does no I/O.
/// Deferred text for a protocol change. Ordinary edits retain only an
/// immutable root; full serialization belongs to the session debounce.
#[derive(Debug, Clone)]
pub enum LspChangeText {
    Text(String),
    Snapshot(text_editor::TextSnapshot),
}
impl From<String> for LspChangeText {
    fn from(text: String) -> Self {
        Self::Text(text)
    }
}
impl From<&str> for LspChangeText {
    fn from(text: &str) -> Self {
        Self::Text(text.into())
    }
}
impl PartialEq for LspChangeText {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Text(left), Self::Text(right)) => left == right,
            (Self::Snapshot(left), Self::Snapshot(right)) => left.same_text(right),
            (Self::Snapshot(source), Self::Text(text))
            | (Self::Text(text), Self::Snapshot(source)) => source.text().as_ref() == text,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum LspIntent {
    /// The buffer became the card's open document. `absolute_path` is
    /// resolvable on disk; [`AsyncIdentity::path`] is worktree-relative and a
    /// document URI cannot be built from it alone.
    Open {
        absolute_path: PathBuf,
        worktree: PathBuf,
        version: i32,
        text: LspChangeText,
    },
    /// The buffer changed. Exact ranges accompany an immutable text root;
    /// only full/inexact synchronization materializes that root on a worker.
    Change { version: i32, text: LspChangeText },
    /// The buffer reached disk. `text` is what was written.
    Save { text: String },
    /// Files other than the buffer's were written, which no document says.
    FilesChanged(Vec<PathBuf>),
    /// Asks again for the edits `purpose` is for, with the server shown how
    /// the files they reach read.
    ConfirmRefactor {
        purpose: RefactorPurpose,
        files: Arc<[crate::lsp::LspFileText]>,
    },
    /// The buffer is gone: another file was opened over it, or the card
    /// returned to its file list.
    Close,
}

/// One accepted completion list, distinct even after a runtime is replaced.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CompletionEpoch(uuid::Uuid);

impl CompletionEpoch {
    pub fn new() -> Self {
        Self(uuid::Uuid::new_v4())
    }
}

/// Immutable editor and edit identity captured when a candidate was presented.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionTarget {
    identity: Arc<AsyncIdentity>,
    document: LspDocumentId,
    revision: u64,
    epoch: CompletionEpoch,
    index: usize,
    item: Arc<LspCompletionItem>,
}

impl CompletionTarget {
    pub fn card(&self) -> CardId {
        self.identity.card
    }
    pub fn item(&self) -> &LspCompletionItem {
        &self.item
    }
    pub fn native_key(&self) -> (CardId, LspDocumentId, u64, u64, CompletionEpoch, usize) {
        (
            self.card(),
            self.document,
            self.identity.generation,
            self.revision,
            self.epoch,
            self.index,
        )
    }
}

#[derive(Debug, Clone)]
pub enum EditorLspAction {
    Complete,
    CompleteAt {
        doc: LspDocumentId,
        version: i32,
        at: LspPosition,
    },
    Hover(Option<LspPosition>),
    Definition(Option<LspPosition>),
    References(Option<LspPosition>),
    /// Lays the whole file out.
    Format,
    /// Renames a symbol, or takes a fix the server offers.
    Refactor(RefactorAction),
    Diagnostics,
    Diagnostic(bool),
    Choose {
        index: usize,
        target: CompletionTarget,
    },
    Next(bool),
    Dismiss,
}

/// Why [`RepositoryRuntime::reveal_position`] left the buffer as it was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevealRefusal {
    /// The position names a line the buffer no longer has, or no buffer is
    /// open.
    NotInBuffer,
    /// The buffer cannot be brought on screen now: it is saving, or the
    /// reader is comparing it with the file on disk.
    Busy,
}

#[derive(Default)]
struct EditorLanguageState {
    diagnostics: Vec<crate::lsp::LspDiagnostic>,
    selected_diagnostic: Option<usize>,
    hover_diagnostic: Option<crate::lsp::LspDiagnostic>,
    marks: text_editor::Diagnostics,
    completions: Vec<Arc<LspCompletionItem>>,
    completion_epoch: CompletionEpoch,
    selected: usize,
    /// The rename field or the offered fixes, which stand where completions
    /// do and never beside them.
    refactor: Option<RefactorPopup>,
    /// What that popup waits for while the files it reaches are read and the
    /// server is asked again.
    asking: Option<refactor::Asking>,
    hover: Arc<[markdown::Item]>,
    hover_source: Option<Box<str>>,
    hover_visible: bool,
    /// The hover's fences, highlighted when it arrived.
    hover_fences: crate::code_fence::Fences,
    hover_at: Option<text_editor::Position>,
    /// Text position under the pointer when the editor context menu opened,
    /// so Go to definition and Find references act on the clicked symbol
    /// without moving the caret or clearing an active selection.
    context_menu_at: Option<LspPosition>,
}

/// Keep one compact hover response for the reader's next pass over the symbol.
const HOVER_CACHE_BYTES: usize = 8 * 1024;

impl EditorLanguageState {
    fn retire_completions(&mut self, intent: &mut u64) {
        *intent = intent.wrapping_add(1);
        self.completions.clear();
        self.close_refactor();
    }

    /// Closes the rename field or the fixes, and gives up what they wait for.
    fn close_refactor(&mut self) {
        self.refactor = None;
        self.asking = None;
    }

    fn hover_items(&self) -> &[markdown::Item] {
        if self.hover_visible { &self.hover } else { &[] }
    }

    fn hide_hover(&mut self) {
        self.hover_visible = false;
        self.hover_diagnostic = None;
        self.hover_at = None;
        if self.hover_source.is_none() {
            self.hover = Arc::default();
            self.hover_fences.clear();
        }
    }
}

/// What Tab does in the editors, which the shell decides for all of them,
/// and the chord it binds to switching that, so the editor can say how.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TabFocus<'a> {
    /// Tab and Shift+Tab move focus to the next and previous control rather
    /// than indenting.
    pub moves: bool,
    /// The first chord bound to [`RepositoryAction::ToggleTabFocus`], if any.
    pub toggle: Option<&'a str>,
}

impl TabFocus<'_> {
    /// What assistive technology says about an editable buffer after its
    /// name: what Tab does there and how the keyboard leaves it.
    pub fn description(self) -> String {
        let toggle = self.toggle.map(|chord| {
            crate::interaction::KeyChord::new(chord)
                .spoken()
                .into_owned()
        });
        if self.moves {
            let mut description = "Tab moves focus instead of indenting.".to_owned();
            if let Some(chord) = toggle {
                description.push_str(&format!(" Press {chord} to indent with Tab again."));
            }
            description
        } else {
            let mut description =
                "Tab indents. To leave the editor, press Escape, then Tab or Shift Tab.".to_owned();
            if let Some(chord) = toggle {
                description.push_str(&format!(" Press {chord} to make Tab move focus instead."));
            }
            description
        }
    }
}

#[derive(Debug, Clone)]
pub enum RepositoryAction {
    /// Begins a pull-request line-comment composer after `RepositoryRuntime`
    /// has verified the diff basis and applied any Shift-click range extension.
    BeginReviewLine {
        card: CardId,
        fence: ReviewLineFence,
        anchor: cagents::review_cache::Anchor,
    },
    ReviewLine {
        identity: AsyncIdentity,
        basis: DiffBasis,
        fence: ReviewLineFence,
        anchor: cagents::review_cache::Anchor,
        extend: bool,
    },
    DiffAnnotations {
        identity: AsyncIdentity,
        basis: DiffBasis,
        mode: DiffMode,
        layout_revision: u64,
        review_revision: (u64, u64),
        leading: f32,
        rows: Vec<(usize, f32)>,
    },
    RefreshFiles {
        card: CardId,
    },
    ListDirectory {
        card: CardId,
        path: PathBuf,
    },
    DirectoryListed {
        identity: AsyncIdentity,
        result: Result<Vec<RepositoryFile>, String>,
    },
    SearchDirectory {
        card: CardId,
        query: String,
    },
    DirectorySearchLoaded {
        card: CardId,
        generation: u64,
        query: String,
        result: Result<FileMatches, String>,
    },
    NewTerminal {
        card: CardId,
    },
    /// Puts `text`, which quotes the selected lines of a comparison, in the
    /// message box of a chat for the person to ask about.
    AskAboutLines {
        card: CardId,
        text: String,
    },
    FilesLoaded {
        identity: AsyncIdentity,
        result: Result<Vec<RepositoryFile>, String>,
    },
    /// A file-list read that found the worktree exactly as this card already
    /// has it.
    ///
    /// Carries no list on purpose: rebuilding one would allocate a `PathBuf`
    /// per file and invalidate the card's view for nothing. A variant of its
    /// own rather than an empty [`RepositoryAction::FilesLoaded`], because
    /// an empty list legitimately means "this repository has no files".
    FileListUnchanged {
        identity: AsyncIdentity,
    },
    /// The edit debounce elapsed; re-read the buffer's language and, in the
    /// preview, re-parse if an edit invalidated the items.
    MarkdownDue {
        card: CardId,
        ticket: u64,
    },
    /// The reader settled the open buffer's language, or handed it back to
    /// its content with `None`.
    ChooseLanguage {
        card: CardId,
        language: Option<DocumentLanguage>,
    },
    DiagramsRendered {
        identity: AsyncIdentity,
        revision: u64,
        tone_generation: u64,
        result: Vec<(blake3::Hash, preview::Diagram)>,
    },
    OpenFile {
        card: CardId,
        path: PathBuf,
    },
    /// A validated path selected in the browser, including ignored files
    /// absent from the repository's source-control listing.
    OpenFileFromBrowser {
        card: CardId,
        path: RepoPath,
    },
    OpenWorkingDiff {
        card: CardId,
        file: RepositoryFile,
        basis: DiffBasis,
    },
    OpenCommittedFile {
        card: CardId,
        path: RepoPath,
        old_path: Option<RepoPath>,
        basis: DiffBasis,
    },
    SelectBranchBase {
        card: CardId,
        base_ref: ValidatedRefName,
    },
    FileLoaded {
        identity: AsyncIdentity,
        result: Result<LoadedFile, FileIoError>,
    },
    /// Actual file-worker completion, carrying the root used for the read.
    RetryDocumentWatch {
        card: CardId,
    },
    DocumentReloaded {
        identity: AsyncIdentity,
        result: Result<Box<crate::editor::FileRead>, FileIoError>,
    },
    DocumentChanged {
        card: CardId,
        watch: uuid::Uuid,
    },
    FileLoadedAt {
        identity: AsyncIdentity,
        result: Result<Box<crate::editor::FileRead>, FileIoError>,
    },
    /// Turn to a page of the open document, or re-render the current one after
    /// the reader changes how its colors are adapted or how large it is drawn.
    PdfPage {
        card: CardId,
        page: usize,
        tone: crate::editor::PdfTone,
        zoom: crate::editor::PdfZoom,
    },
    /// The reader chose a tone for the open document, which stops the shell's
    /// theme deciding it. Separate from `PdfPage` so the state can tell a
    /// deliberate choice from the tone a page turn or a theme change carries.
    PdfTone {
        card: CardId,
        tone: crate::editor::PdfTone,
    },
    /// The reader changed how large the page is drawn.
    PdfZoom {
        card: CardId,
        zoom: crate::editor::PdfZoom,
    },
    /// The reader changed how an image is sized in the native file viewer.
    ImageZoom {
        card: CardId,
        zoom: crate::editor::ImageZoom,
    },
    PdfPageRendered {
        card: CardId,
        request: u64,
        result: Result<crate::editor::DocumentPage, String>,
    },
    DiffLoaded {
        identity: AsyncIdentity,
        basis: DiffBasis,
        request: u64,
        content: Box<RenderedDiff>,
    },
    /// The colours of the comparison `request` has already shown plain; `None`
    /// when they could not be worked out.
    DiffColored {
        identity: AsyncIdentity,
        basis: DiffBasis,
        request: u64,
        content: Option<Box<RenderedDiff>>,
    },
    WorkingDiffDue {
        card: CardId,
        ticket: u64,
    },
    WorkingDiffLoaded {
        identity: AsyncIdentity,
        revision: u64,
        ticket: u64,
        before: Arc<str>,
        result: Result<Option<WorkingDiffOutcome>, String>,
    },
    /// Edits whole lines, those the caret or the selection is on.
    EditLines {
        card: CardId,
        edit: LineEdit,
    },
    EditorAction {
        card: CardId,
        action: text_editor::Action,
    },
    Language {
        card: CardId,
        action: EditorLspAction,
    },
    /// The files a change reaches beyond the buffer were read.
    WorkspaceEditRead {
        card: CardId,
        ticket: u64,
        read: FilesRead,
    },
    /// Those files were written, or put back.
    WorkspaceEditWritten {
        card: CardId,
        ticket: u64,
        result: Result<(), String>,
    },
    /// A command of the comparison's own menu, on the text selected in it.
    DiffText {
        card: CardId,
        command: DiffTextCommand,
    },
    /// Records the buffer position where the editor context menu opened.
    ContextMenuAt {
        card: CardId,
        at: Option<LspPosition>,
    },
    Clipboard {
        card: CardId,
        op: ClipboardOp,
    },
    ClipboardPasteRead {
        identity: AsyncIdentity,
        text: Arc<String>,
    },
    Save {
        card: CardId,
        overwrite: bool,
    },
    AutoSaveDue {
        identity: AsyncIdentity,
        revision: u64,
        ticket: u64,
    },
    /// A Reload's read has outlasted [`READING_LABEL_DELAY`], so the kept
    /// buffer says why it takes no typing.
    ReadingDue {
        identity: AsyncIdentity,
    },
    SaveFinished {
        identity: AsyncIdentity,
        ticket: u64,
        revision: u64,
        saved_text: String,
        result: Result<SaveOutcome, FileIoError>,
    },
    /// A device pane's save, and what it means for the buffer's earlier
    /// saves the device may hold without having said so.
    DeviceSaveFinished {
        identity: AsyncIdentity,
        ticket: u64,
        revision: u64,
        saved_text: String,
        result: Result<SaveOutcome, FileIoError>,
        device_revision: Option<crate::fs_safety::FileRevision>,
        earlier: EarlierSaves,
    },
    RetainedSaveFinished {
        identity: AsyncIdentity,
        ticket: u64,
        revision: u64,
        saved_text: String,
        result: Result<
            crate::editor::retained_save::RetainedSaveOutcome,
            crate::editor::retained_save::RetainedSaveError,
        >,
    },
    Reload {
        card: CardId,
    },
    /// Keeps the buffer's edits over a newer file on disk, which the next
    /// save replaces.
    KeepBufferVersion {
        card: CardId,
    },
    /// Shows, or hides, how the buffer differs from the newer file on disk.
    CompareWithDisk {
        card: CardId,
    },
    DiskComparisonLoaded {
        identity: AsyncIdentity,
        revision: u64,
        disk_hash: blake3::Hash,
        result: Result<Option<Box<DiffModel>>, String>,
    },
    DiskComparisonViewport {
        card: CardId,
        offset: f32,
        height: f32,
        horizontal: f32,
    },
    DiscardEdits {
        card: CardId,
    },
    /// Reads a file that couldn't be read again, keeping its buffer.
    ReadAgain {
        card: CardId,
    },
    /// Drops a buffer whose file is no longer its text, for what is there
    /// now.
    OpenInstead {
        card: CardId,
    },
    /// Shows what a link took for a file, but is none, in Device files. The
    /// application does this.
    OpenInDeviceFiles {
        card: CardId,
        path: PathBuf,
    },
    /// Reverts the newest step of the open buffer's edit history.
    Undo {
        card: CardId,
    },
    /// Re-applies the newest undone step.
    Redo {
        card: CardId,
    },
    BackToFiles {
        card: CardId,
    },
    OpenExternal {
        card: CardId,
        editor_id: String,
    },
    /// Copies the selected device file here and opens it in this computer's
    /// default app, saving edits back to the device when supported. The
    /// application handles this.
    OpenInSystemApp {
        card: CardId,
    },
    /// Puts the whole of the image the pane shows on the clipboard. The
    /// application answers it, from the pixels already decoded for display.
    CopyImage {
        card: CardId,
    },
    StageSelected {
        card: CardId,
        stage: bool,
    },
    /// Stages (`stage`) or unstages one hunk of the comparison on screen.
    /// Git mutations belong to the host, as [`Self::StageSelected`]'s do;
    /// [`RepositoryRuntime::hunk_staging`] says what to run.
    StageHunk {
        card: CardId,
        hunk: HunkRef,
        stage: bool,
    },
    /// Makes one side of the conflict on screen, which was `shown`, the file.
    /// Run by the host, as [`RepositoryRuntime::conflict_resolution`] says.
    ResolveConflict {
        card: CardId,
        shown: Box<ShownConflict>,
        keep: ConflictSide,
    },
    /// Replaces one of the conflicts marked in the text at `revision` with the
    /// lines kept of it, as one edit that Undo takes back.
    KeepLines {
        card: CardId,
        revision: u64,
        conflict: usize,
        keep: KeptLines,
    },
    /// Opens the text of a file in conflict at the first of its conflicts.
    EditConflicts {
        card: CardId,
    },
    /// [`Self::StageHunk`] for the changes among the selected lines alone;
    /// [`RepositoryRuntime::line_staging`] says what to run.
    StageLines {
        card: CardId,
        lines: LinesRef,
        stage: bool,
    },
    /// A key asked for one of these and `reason` says why it can't be done. The
    /// host shows it.
    LinesRefused {
        card: CardId,
        reason: &'static str,
    },
    /// [`Self::RevertHunk`] for the changes among the selected lines alone.
    RevertLines {
        card: CardId,
        lines: LinesRef,
    },
    /// Gives one working-tree hunk back the index's lines, as one edit of
    /// the buffer that Undo takes back.
    RevertHunk {
        card: CardId,
        hunk: HunkRef,
    },
    ApplySourceSurface {
        card: CardId,
        diff: bool,
    },
    ApplyMarkdownMode {
        card: CardId,
        preview: bool,
    },
    ApplyDiffMode {
        card: CardId,
        split: bool,
    },
    /// Wraps the comparison's long lines in this pane, or stops.
    ToggleDiffWrap {
        card: CardId,
    },
    /// Hides changes in whitespace alone, or shows them. The embedding view
    /// saves the choice and gives it to the other panes.
    SetDiffIgnoreWhitespace {
        card: CardId,
        ignore: bool,
    },
    /// The comparison is shown with `available` pixels for its code, which
    /// its lines aren't broken for yet.
    MeasureDiffWrap {
        card: CardId,
        available: f32,
    },
    DiffWrapMeasured {
        card: CardId,
        measured: Box<diff_wrap::DiffWrapMeasured>,
    },
    SelectCommittedBasis {
        card: CardId,
        choice: CommittedChoice,
    },
    /// Installs a fully-formed comparison, however it was chosen: the basis
    /// control, the base-ref picker, or any other producer of one.
    ApplyDiffBasis {
        card: CardId,
        basis: DiffBasis,
    },
    DiffBasisResolved {
        identity: AsyncIdentity,
        choice: CommittedChoice,
        result: Result<ResolvedBasis, String>,
    },
    /// The chosen Branch or Last commit comparison, named again after the
    /// checkout's `HEAD` moved, replacing `previous` if that is still shown.
    DiffBasisRefreshed {
        identity: AsyncIdentity,
        previous: DiffBasis,
        result: Result<ResolvedBasis, String>,
    },
    RetryDiff {
        card: CardId,
    },
    DiffViewport {
        card: CardId,
        offset: f32,
        height: f32,
        horizontal: f32,
        user_initiated: bool,
    },
    PreviousChange {
        card: CardId,
    },
    NextChange {
        card: CardId,
    },
    /// Scrolls the diff to its first row, where file-level annotations sit.
    RevealDiffTop {
        card: CardId,
    },
    /// Scrolls the diff to a line of one of its sides, once it has loaded.
    RevealDiffLine {
        card: CardId,
        side: crate::github::ReviewDiffSide,
        line: u32,
    },
    /// Reveals rows of a folded run of unchanged lines. `run` is the rows
    /// that run held in `mode` when the fold was drawn: a fold index names a
    /// run of one model, and a rebuilt model may number its runs differently.
    /// Anything else may change in between; a second click lands as a second
    /// reveal, as a reader clicking twice expects.
    ExpandDiffFold {
        identity: AsyncIdentity,
        basis: DiffBasis,
        mode: DiffMode,
        fold: usize,
        run: Range<usize>,
        expansion: FoldExpansion,
    },
    CopyDiagnostic {
        card: CardId,
        diagnostic: crate::lsp::LspDiagnostic,
    },
    MarkdownLink {
        card: CardId,
        uri: markdown::Uri,
    },
    /// Mounts the find bar over the open buffer and hands it the keyboard.
    ///
    /// Find keeps the buffer editable; clicks return keyboard focus to it.
    OpenFind {
        card: CardId,
    },
    /// Opens Find with its Replace row, as Ctrl+H does in other editors.
    OpenReplace {
        card: CardId,
    },
    CloseFind {
        card: CardId,
    },
    FindQueryChanged {
        card: CardId,
        query: String,
    },
    FindOptionsChanged {
        card: CardId,
        option: crate::ui_controls::FindOption,
        enabled: bool,
    },
    FindSelectionChanged {
        card: CardId,
        enabled: bool,
    },
    PreserveCaseChanged {
        card: CardId,
        enabled: bool,
    },
    FindNext {
        card: CardId,
    },
    FindPrevious {
        card: CardId,
    },
    FindInputFocus {
        card: CardId,
        focused: bool,
    },
    ReplaceInputFocus {
        card: CardId,
    },
    FindLoaded {
        card: CardId,
        ticket: uuid::Uuid,
        result: Result<Option<text_editor::MatchIndex>, String>,
    },
    /// What a search of the comparison on screen found.
    DiffFindLoaded {
        card: CardId,
        ticket: uuid::Uuid,
        result: Result<Option<Arc<diff_find::DiffMatches>>, String>,
    },
    /// The preview match a search starting from the viewport lands on, for
    /// the search numbered `revision`.
    PreviewFindAnchored {
        card: CardId,
        revision: u64,
        occurrence: Option<usize>,
    },
    FindReplacementLoaded {
        card: CardId,
        ticket: uuid::Uuid,
        result: Result<Option<PreparedFindReplacement>, String>,
    },
    ReplaceQueryChanged {
        card: CardId,
        query: String,
    },
    ToggleReplace {
        card: CardId,
    },
    ReplaceMatch {
        card: CardId,
        all: bool,
    },
    ToggleToolbarOverflow {
        card: CardId,
    },
    CloseToolbarOverflow {
        card: CardId,
    },
    /// Escape closed the toolbar's overflow: focus goes back to `opener`.
    DismissToolbarOverflow {
        card: CardId,
        opener: widget::Id,
    },
    ZoomFont {
        card: CardId,
        delta: i8,
    },
    /// The buffer took the keyboard, or lost it.
    EditorFocus {
        card: CardId,
        change: text_editor::FocusChange,
    },
    /// Switches whether Tab moves focus out of the editors rather than
    /// indenting. The shell holds that choice for all of them, and answers
    /// this itself.
    ToggleTabFocus {
        card: CardId,
    },
    /// Goes back to the place before the last jump, or forward again.
    Travel {
        card: CardId,
        travel: Travel,
    },
    /// Opens `path` at a match a search of the worktree's files found, with
    /// the match selected. Without `focus` it is only shown, for a reader
    /// moving through the matches elsewhere.
    OpenMatch {
        card: CardId,
        path: PathBuf,
        target: Box<MatchTarget>,
        focus: bool,
    },
    /// Why a match that was asked for isn't what is on screen, for the shell
    /// to say.
    MatchMissed {
        card: CardId,
        miss: MatchMiss,
    },
}

/// What the comparison's menu does with the lines selected in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffTextCommand {
    Copy,
    /// The new version alone, of a selection that has both.
    CopyWithoutRemoved,
    CopyPatch,
    CopyReference,
    /// Stages them, or unstages them in the staged comparison.
    StageLines,
    RevertLines,
    /// [`Self::StageLines`] for the whole change that has them.
    StageChange,
    RevertChange,
    OpenInEditor,
    AskAgent,
    /// Begins a review comment on the lines.
    Comment,
    SelectAll,
    Find,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardOp {
    Cut,
    Copy,
    Paste,
    SelectAll,
}

impl RepositoryAction {
    /// Whether it says how high the comments in a comparison are. What
    /// [`RepositoryRuntime::update`] returns for it scrolls the comparison,
    /// before anything that scrolls to one of them.
    pub fn measures_comments(&self) -> bool {
        matches!(self, Self::DiffAnnotations { .. })
    }

    pub fn recovery_authority(&self) -> Option<&crate::recovery_authority::RecoveryAuthority> {
        match self {
            Self::RetainedSaveFinished { result, .. } => match result {
                Ok(outcome) => outcome.recovery_authority(),
                Err(error) => error.recovery_authority(),
            },
            _ => None,
        }
    }
    pub fn recovery_scope(&self) -> Option<&Path> {
        match self {
            Self::RetainedSaveFinished { identity, .. } => Some(&identity.worktree),
            _ => None,
        }
    }
    pub fn card(&self) -> CardId {
        match self {
            Self::BeginReviewLine { card, .. }
            | Self::RefreshFiles { card }
            | Self::ListDirectory { card, .. }
            | Self::SearchDirectory { card, .. }
            | Self::DirectorySearchLoaded { card, .. }
            | Self::NewTerminal { card }
            | Self::AskAboutLines { card, .. }
            | Self::OpenFile { card, .. }
            | Self::OpenFileFromBrowser { card, .. }
            | Self::OpenWorkingDiff { card, .. }
            | Self::OpenCommittedFile { card, .. }
            | Self::SelectBranchBase { card, .. }
            | Self::EditorAction { card, .. }
            | Self::EditLines { card, .. }
            | Self::Language { card, .. }
            | Self::WorkspaceEditRead { card, .. }
            | Self::WorkspaceEditWritten { card, .. }
            | Self::ContextMenuAt { card, .. }
            | Self::DiffText { card, .. }
            | Self::Clipboard { card, .. }
            | Self::Save { card, .. }
            | Self::RetryDocumentWatch { card }
            | Self::DocumentChanged { card, .. }
            | Self::Reload { card }
            | Self::KeepBufferVersion { card }
            | Self::CompareWithDisk { card }
            | Self::DiskComparisonViewport { card, .. }
            | Self::DiscardEdits { card }
            | Self::ReadAgain { card }
            | Self::OpenInstead { card }
            | Self::OpenInDeviceFiles { card, .. }
            | Self::Undo { card }
            | Self::Redo { card }
            | Self::BackToFiles { card }
            | Self::OpenExternal { card, .. }
            | Self::OpenInSystemApp { card }
            | Self::CopyImage { card }
            | Self::StageSelected { card, .. }
            | Self::StageHunk { card, .. }
            | Self::ResolveConflict { card, .. }
            | Self::KeepLines { card, .. }
            | Self::EditConflicts { card }
            | Self::StageLines { card, .. }
            | Self::RevertLines { card, .. }
            | Self::LinesRefused { card, .. }
            | Self::RevertHunk { card, .. }
            | Self::ApplySourceSurface { card, .. }
            | Self::ApplyMarkdownMode { card, .. }
            | Self::ApplyDiffMode { card, .. }
            | Self::ToggleDiffWrap { card }
            | Self::SetDiffIgnoreWhitespace { card, .. }
            | Self::MeasureDiffWrap { card, .. }
            | Self::DiffWrapMeasured { card, .. }
            | Self::SelectCommittedBasis { card, .. }
            | Self::ApplyDiffBasis { card, .. }
            | Self::RetryDiff { card }
            | Self::DiffViewport { card, .. }
            | Self::PreviousChange { card }
            | Self::NextChange { card }
            | Self::RevealDiffTop { card }
            | Self::RevealDiffLine { card, .. }
            | Self::WorkingDiffDue { card, .. }
            | Self::MarkdownDue { card, .. }
            | Self::ChooseLanguage { card, .. }
            | Self::CopyDiagnostic { card, .. }
            | Self::MarkdownLink { card, .. }
            | Self::OpenFind { card }
            | Self::OpenReplace { card }
            | Self::CloseFind { card }
            | Self::FindQueryChanged { card, .. }
            | Self::FindOptionsChanged { card, .. }
            | Self::FindSelectionChanged { card, .. }
            | Self::PreserveCaseChanged { card, .. }
            | Self::FindNext { card }
            | Self::FindPrevious { card }
            | Self::FindInputFocus { card, .. }
            | Self::ReplaceInputFocus { card }
            | Self::FindLoaded { card, .. }
            | Self::DiffFindLoaded { card, .. }
            | Self::PreviewFindAnchored { card, .. }
            | Self::FindReplacementLoaded { card, .. }
            | Self::ReplaceQueryChanged { card, .. }
            | Self::ToggleReplace { card }
            | Self::ReplaceMatch { card, .. }
            | Self::ToggleToolbarOverflow { card }
            | Self::CloseToolbarOverflow { card }
            | Self::DismissToolbarOverflow { card, .. }
            | Self::ZoomFont { card, .. }
            | Self::EditorFocus { card, .. }
            | Self::ToggleTabFocus { card }
            | Self::Travel { card, .. }
            | Self::OpenMatch { card, .. }
            | Self::MatchMissed { card, .. }
            | Self::PdfPage { card, .. }
            | Self::PdfTone { card, .. }
            | Self::PdfZoom { card, .. }
            | Self::ImageZoom { card, .. }
            | Self::PdfPageRendered { card, .. } => *card,
            Self::ReviewLine { identity, .. }
            | Self::DiffAnnotations { identity, .. }
            | Self::ExpandDiffFold { identity, .. }
            | Self::FilesLoaded { identity, .. }
            | Self::FileListUnchanged { identity }
            | Self::DirectoryListed { identity, .. }
            | Self::FileLoaded { identity, .. }
            | Self::DocumentReloaded { identity, .. }
            | Self::FileLoadedAt { identity, .. }
            | Self::DiagramsRendered { identity, .. }
            | Self::DiffLoaded { identity, .. }
            | Self::DiffColored { identity, .. }
            | Self::WorkingDiffLoaded { identity, .. }
            | Self::DiskComparisonLoaded { identity, .. }
            | Self::DiffBasisResolved { identity, .. }
            | Self::DiffBasisRefreshed { identity, .. }
            | Self::ClipboardPasteRead { identity, .. }
            | Self::AutoSaveDue { identity, .. }
            | Self::ReadingDue { identity }
            | Self::SaveFinished { identity, .. }
            | Self::DeviceSaveFinished { identity, .. }
            | Self::RetainedSaveFinished { identity, .. } => identity.card,
        }
    }

    /// Whether this action is an async completion, watcher update, or debounce
    /// timer that must still land while a modal dialog is open.
    ///
    /// User input aimed at a pane behind a modal is refused, whereas dropping
    /// a completion strands whatever it completes (for example, a dropped
    /// `PdfPageRendered` leaves the viewer reading "Rendering page", and a
    /// dropped `FileListUnchanged` or `DirectoryListed` strands the file list
    /// behind its debounce).
    pub fn allowed_while_modal(&self) -> bool {
        matches!(
            self,
            Self::FilesLoaded { .. }
                | Self::FileListUnchanged { .. }
                | Self::DirectoryListed { .. }
                | Self::DirectorySearchLoaded { .. }
                | Self::FileLoaded { .. }
                | Self::FileLoadedAt { .. }
                | Self::DocumentChanged { .. }
                | Self::DocumentReloaded { .. }
                | Self::DiffLoaded { .. }
                | Self::DiffColored { .. }
                | Self::DiffBasisResolved { .. }
                | Self::DiffBasisRefreshed { .. }
                | Self::WorkspaceEditRead { .. }
                | Self::WorkspaceEditWritten { .. }
                | Self::SaveFinished { .. }
                | Self::DeviceSaveFinished { .. }
                | Self::RetainedSaveFinished { .. }
                | Self::PdfPageRendered { .. }
                | Self::WorkingDiffDue { .. }
                | Self::WorkingDiffLoaded { .. }
                | Self::DiskComparisonLoaded { .. }
                | Self::FindLoaded { .. }
                | Self::DiffFindLoaded { .. }
                | Self::FindReplacementLoaded { .. }
                | Self::AutoSaveDue { .. }
                | Self::ReadingDue { .. }
                | Self::MarkdownDue { .. }
                | Self::DiagramsRendered { .. }
                // The comparison asks for its rows' heights on every frame
                // until it has them, and draws the next frame to ask again.
                | Self::MeasureDiffWrap { .. }
                | Self::DiffWrapMeasured { .. }
                | Self::DiffAnnotations { .. }
                // The search field reports once that the keyboard left it,
                // as for the dialog that took it.
                | Self::FindInputFocus { focused: false, .. }
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceSurface {
    Editor,
    Diff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkdownMode {
    Edit,
    Preview,
}

/// Who decides whether a buffer is Markdown, for its preview and its
/// highlighting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LanguageSource {
    /// Its name: an extension, a `README` or a dotfile. Nothing is inferred.
    Name,
    /// Its content, for a name that says nothing. `stale` from an edit until
    /// the edit debounce, or the preview, reads the content again.
    Content { stale: bool },
    /// The reader, until they hand the choice back to the content.
    Chosen(DocumentLanguage),
}

struct EditorDocument {
    /// The selected path: the name the reader opened and the file list rows.
    path: PathBuf,
    /// The file the bytes were read from and are saved to. Differs from
    /// [`EditorDocument::path`] when that is a symbolic link, and everything
    /// that is about the bytes rather than the row — saving, the language
    /// server's document, the syntax the buffer is highlighted with — goes by
    /// this one. See [`LoadedFile::source`].
    source: PathBuf,
    content: text_editor::Content<cosmic::Renderer>,
    saved_text: String,
    saved_history_revision: u64,
    saved_snapshot: text_editor::TextSnapshot,
    disk_hash: blake3::Hash,
    /// The local snapshot from which this history may be retained. A live
    /// external reload keeps its undo step in the active buffer, and only
    /// our own saves advance this revision for retention.
    local_history_revision: Option<crate::fs_safety::FileRevision>,
    device_revision: Option<crate::fs_safety::FileRevision>,
    /// Disconnected saves that may yet publish, even if Undo returns the
    /// buffer to the last acknowledged bytes: the version each was held to,
    /// and its text.
    device_unconfirmed: Vec<(crate::fs_safety::FileRevision, blake3::Hash)>,
    /// Whether the buffer reads as Markdown, as [`EditorDocument::language`]
    /// last decided.
    markdown: bool,
    language: LanguageSource,
    /// The grammar the Markdown highlighter is built from, held while the
    /// buffer's language can change, so that turning to Markdown at the
    /// edit debounce or by the reader's choice never loads it on the UI
    /// thread. The price is that the shared grammar (about 20 MiB) stays
    /// loaded while such a buffer is open, rather than lingering only after
    /// use.
    _markdown_grammar: Option<crate::diff_view::SyntaxLease>,
    /// How many times the content was read to infer its language.
    #[cfg(any(test, feature = "test-support"))]
    inferences: usize,
    markdown_items: Arc<[markdown::Item]>,
    /// Inclusive 1-based source line range for each top-level entry in
    /// [`EditorDocument::markdown_items`], kept 1-to-1 for Edit/Preview sync (#7819).
    markdown_item_lines: Arc<[std::ops::RangeInclusive<u32>]>,
    /// Whether [`EditorDocument::markdown_items`] still describes the buffer.
    ///
    /// Parsing is the whole document's work and only the preview surface
    /// reads the result, so an edit records staleness and the parse happens
    /// at the debounce boundary — or at the moment the preview is mounted,
    /// whichever comes first.
    markdown_stale: bool,
    /// Highlights indexed when the preview's Markdown was parsed.
    fences: crate::code_fence::Fences,
    preview_text: String,
    /// Names the preview's current text and parse among every document's,
    /// renewed whenever they are, so a search of the preview can tell it
    /// still describes what is drawn.
    preview_generation: u64,
    diagrams: HashMap<blake3::Hash, preview::Diagram>,
    diagram_pending: Option<u64>,
    diagram_cancel: Option<preview::CancellationGuard>,
    diagram_dark: bool,
    diagram_tone_generation: u64,
    dirty: bool,
    revision: u64,
    /// Version of this buffer as the language server counts it: monotonic and
    /// starting at the `1` sent with `textDocument/didOpen`.
    ///
    /// Deliberately not [`EditorDocument::revision`], which is a `u64` that
    /// *wraps* — a wrapped version would silently rewind the server's idea of
    /// the document, while [`crate::lsp::LspManager::change`] takes an `i32`
    /// and reports exhaustion as [`crate::lsp::LspError::VersionExhausted`].
    /// This one saturates instead, and a saturated document simply stops
    /// reporting changes.
    lsp_version: i32,
    active_save: Option<SaveTicket>,
    conflict: bool,
    /// The newer file, read while this buffer could not take it. Present
    /// exactly while the reader is asked whether to reload, compare or keep
    /// their edits.
    disk_version: Option<DiskVersion>,
    /// Why the file can't be read, while the buffer keeps its text.
    disk_problem: Option<DiskProblem>,
    /// The newest version of the file the buffer took, or the reader chose
    /// their text over. Text made from an earlier one is older than the file
    /// until the reader chooses it over this one.
    file_basis: Arc<Basis>,
    /// The copy kept of the unsaved text, while no file is about to hold it.
    unsaved_copy: crate::editor::unsaved::UnsavedCopy,
    /// The reader saved this text to the file it came from although the link
    /// they opened no longer leads there, so the link being broken is not
    /// news again.
    left_link: bool,
    /// Whether the file may be saved although its permissions say read-only.
    write_protection: WriteProtection,
    /// The bits of the file's mode that let it run, which it gets again when
    /// it is created again.
    executable: u32,
    error: Option<String>,
    error_from_document_watch: bool,
    /// Why the disk didn't confirm the last save, as it reported it; see
    /// [`UNCONFIRMED_SAVE`].
    durability_warning: Option<String>,
    cleanup_recovery: Option<crate::recovery_authority::RecoveryAuthority>,
    /// Undo and redo for this buffer, which a matching disk read can restore.
    history: History,
    #[cfg(any(test, feature = "test-support"))]
    history_time: Option<Instant>,
    /// The indentation the file's `.editorconfig` gives it.
    editorconfig: crate::editor_indent::EditorConfig,
    /// What the buffer's lines showed about its indentation, read when Tab
    /// or Enter first needs it rather than when the file opens.
    detected_indentation: Option<crate::editor_indent::Detected>,
    /// Whether the lines were read for [`Self::detected_indentation`]. A
    /// buffer whose lines showed none is not read whole again; only the
    /// lines around the caret are, for indentation typed or pasted since.
    indentation_read: bool,
    /// Whether an opening bracket or quote brings its closer with it.
    auto_close: bool,
    /// The closers typing put in on the caret's line and has not typed over.
    closers: typing::Closers,
    /// The brackets last found beside the caret, for the text and caret they
    /// were found at.
    matched_brackets: std::cell::Cell<Option<typing::MatchedBrackets>>,
    /// The conflicts last read from the text, and at which revision.
    conflicts: std::cell::RefCell<Option<(u64, Arc<conflicts::Conflicts>)>>,
}

/// What a save whose disk didn't confirm it means for the text. The write
/// went through and other programs read it; only a crash of the computer
/// before the disk catches up could still lose it.
const UNCONFIRMED_SAVE: &str = "Your last save is in the file, but it might not survive a power cut, because the disk didn't confirm it.";

/// Why a save was refused: the file changed after the buffer read it.
const SAVE_CONFLICT: &str = "The file changed on disk after it was opened.";
const DEVICE_SAVE_CONFLICT: &str = "The file changed on the device after it was opened.";
/// The same, noticed before any save.
const NEWER_ON_DISK: &str =
    "The file has changed since this text was written. Overwriting replaces that newer version.";
/// The same of text a window that is gone left, which can be the newer one: a
/// power cut takes back a save the disk didn't confirm.
const OTHER_ON_DISK: &str =
    "The file on disk holds another version of this text. Overwriting replaces that version.";

/// Why the open file can no longer be read as its buffer's text.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DiskProblem {
    /// Nothing is at the path, so a save creates the file again.
    Deleted,
    /// The file, or the device it is on, can't be read now.
    Unreadable { cause: String },
    /// The link the reader opened no longer leads to the buffer's file. That
    /// file may still be there, and is what a save writes.
    Relinked {
        /// The link leads to another file that opens.
        opens: bool,
    },
    /// What is there now isn't text the editor opens.
    NotText { cause: String },
}

/// What the reader decided about a file whose permissions make it read-only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum WriteProtection {
    #[default]
    Unasked,
    /// A save was refused, and the notice asks.
    Refused,
    /// The reader saves it anyway, for as long as it stays open.
    Allowed,
}

impl DiskProblem {
    /// What a read answered in place of `document`'s file. A read of the same
    /// file's text is no problem, and is answered as the link leading
    /// elsewhere: callers take it first.
    fn of(document: &EditorDocument, result: Result<LoadedFile, FileIoError>) -> Self {
        let link = document.path.as_path();
        let linked = document.source != link;
        match result {
            // A row that led to the file says nothing of the file itself.
            Err(FileIoError::Missing(_)) if linked => Self::Relinked { opens: false },
            Ok(LoadedFile {
                content: FileContent::ReadOnly(ReadOnlyReason::Symlink { .. }),
                ..
            }) if linked => Self::Relinked { opens: false },
            Err(FileIoError::Missing(_)) => Self::Deleted,
            Err(error) => Self::Unreadable {
                cause: error.to_string(),
            },
            Ok(LoadedFile {
                content: FileContent::Editable { .. },
                ..
            }) => Self::Relinked { opens: true },
            Ok(LoadedFile {
                content: FileContent::ReadOnly(reason @ ReadOnlyReason::Symlink { .. }),
                ..
            }) => Self::Unreadable {
                cause: read_only_detail(link, &reason),
            },
            Ok(LoadedFile {
                source,
                content: FileContent::ReadOnly(reason),
            }) => Self::NotText {
                cause: read_only_detail(&source, &reason),
            },
            Ok(_) => Self::NotText {
                cause: String::new(),
            },
        }
    }

    fn heading(&self) -> &'static str {
        match self {
            Self::Deleted => "Deleted on disk",
            Self::Unreadable { .. } => "Can't read the file",
            Self::Relinked { opens: true } => "The link leads elsewhere",
            Self::Relinked { opens: false } => "The link no longer opens",
            Self::NotText { .. } => "No longer a text file",
        }
    }

    /// What happened to the open file, and to `document`'s text.
    fn detail(&self, document: &EditorDocument) -> String {
        let name = file_name(&document.path);
        match self {
            Self::Deleted => format!(
                "{name} was deleted or moved. Your text is kept here; saving creates the file again."
            ),
            Self::Unreadable { .. } => {
                format!("{name} can't be read right now. Your text is kept here.")
            }
            Self::Relinked { .. } => {
                format!(
                    "{name} no longer leads to this file. Your text is kept here; saving writes it to {}.",
                    document.source.display()
                )
            }
            Self::NotText { .. } => {
                format!(
                    "{name} changed on disk and no longer opens as text. Your text is kept here."
                )
            }
        }
    }

    /// What the read reported, for a line beneath [`Self::detail`].
    fn cause(&self) -> Option<&str> {
        match self {
            Self::Deleted | Self::Relinked { .. } => None,
            Self::Unreadable { cause } | Self::NotText { cause } => {
                Some(cause.as_str()).filter(|cause| !cause.is_empty())
            }
        }
    }
}

/// A file as a notice names it.
fn file_name(path: &Path) -> Cow<'_, str> {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
}

/// A file's contents on disk, newer than the ones its buffer was loaded from.
struct DiskVersion {
    text: String,
    disk_hash: blake3::Hash,
    device_revision: Option<crate::fs_safety::FileRevision>,
    origin: DiskVersionOrigin,
}

/// Unsaved text on its way from one opening of a file to another, as when the
/// file is renamed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsavedText {
    pub text: String,
    /// The version of the file the text was made from.
    base: blake3::Hash,
    /// Whether a window that is gone left it, and the reader has not chosen
    /// it.
    recovered: bool,
}

impl UnsavedText {
    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test(text: &str) -> Self {
        Self {
            text: text.into(),
            base: blake3::hash(b""),
            recovered: false,
        }
    }
}

/// How the buffer and the file on disk came to differ, with the reader asked
/// which to keep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiskVersionOrigin {
    /// The file changed under unsaved edits.
    Changed,
    /// The reader came back to text from before the file changed, as by
    /// undoing a reload.
    Undone,
    /// A window that ended before saving them left these edits.
    Recovered,
}

impl DiskVersion {
    /// Whether the file is as the buffer last read it, so that the buffer
    /// returning to that text settles the question, and a read finding that
    /// text again does not.
    fn is_baseline(&self) -> bool {
        self.origin != DiskVersionOrigin::Changed
    }
}

/// What one editor action did to the buffer's text.
#[derive(Debug, Clone, PartialEq)]
enum Applied {
    Unchanged,
    /// The text changed; the protocol edit describing it, or `None` where it
    /// has no protocol range and the server needs the whole document.
    Changed(Option<LspTextEdit>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SaveTicket {
    id: u64,
    identity: AsyncIdentity,
    revision: u64,
    history_revision: u64,
    /// What the saved text was made from.
    basis: Option<Arc<Basis>>,
    snapshot_source: text_editor::TextSnapshot,
    snapshot: String,
}

impl EditorDocument {
    /// Whether an edit left the buffer's language to be read again.
    fn language_stale(&self) -> bool {
        matches!(self.language, LanguageSource::Content { stale: true })
    }

    /// Reads an edited buffer's language from its content again, if its name
    /// leaves that to the content.
    ///
    /// Only the bounded [`language::InferencePrefix`] is read, line by line,
    /// so the buffer is never serialized for it; and only after an edit, from
    /// the edit debounce or the moment the preview needs it.
    fn sync_language(&mut self) {
        let LanguageSource::Content {
            stale: stale @ true,
        } = &mut self.language
        else {
            return;
        };
        *stale = false;
        #[cfg(any(test, feature = "test-support"))]
        {
            self.inferences += 1;
        }
        let mut prefix = language::InferencePrefix::default();
        for index in 0..self.content.line_count() {
            if self
                .content
                .with_line(index, |line, _| prefix.push_line(line))
                != Some(true)
            {
                break;
            }
        }
        self.set_markdown(language::infer_markdown(prefix.as_str(), self.markdown));
    }

    /// Reads a buffer that replaced one read as Markdown by its content,
    /// such as the same file reloaded from disk, the way an edit to that
    /// buffer would: it stays Markdown while any Markdown is left.
    fn hold_markdown(&mut self) {
        if !self.markdown && matches!(self.language, LanguageSource::Content { .. }) {
            self.markdown = true;
            self.language = LanguageSource::Content { stale: true };
            self.sync_language();
        }
    }

    /// Whether there is a rendering of the text to read besides the text.
    fn has_preview(&self) -> bool {
        self.markdown || preview::standalone(&self.path)
    }

    fn set_markdown(&mut self, markdown: bool) {
        if self.markdown != markdown {
            self.markdown = markdown;
            // The preview's items were parsed, or skipped, for the other
            // language.
            self.markdown_stale = true;
        }
    }

    /// The reader's choice of language, or `None` while the content decides.
    fn chosen_language(&self) -> Option<DocumentLanguage> {
        match self.language {
            LanguageSource::Chosen(language) => Some(language),
            _ => None,
        }
    }

    /// Settles the buffer's language on `choice`, or hands it back to the
    /// content with `None`. A buffer its name types offers no choice and
    /// answers `false`.
    fn choose_language(&mut self, choice: Option<DocumentLanguage>) -> bool {
        if self.language == LanguageSource::Name {
            return false;
        }
        match choice {
            Some(language) => {
                self.language = LanguageSource::Chosen(language);
                self.set_markdown(language.is_markdown());
            }
            None => {
                if !matches!(self.language, LanguageSource::Content { .. }) {
                    self.language = LanguageSource::Content { stale: true };
                    // Read afresh, not from the chosen language: what the
                    // reader picked is not evidence about the content.
                    self.markdown = false;
                    self.markdown_stale = true;
                    self.sync_language();
                }
            }
        }
        true
    }

    /// The grammar the edit surface reads the buffer with, which follows the
    /// language the preview uses rather than the name alone, and so decides
    /// both its colours and whether it wraps as prose.
    fn syntax_token(&self) -> String {
        match self.language {
            // A `README` is Markdown by its name, though no grammar goes by it.
            _ if self.markdown => "md".to_owned(),
            LanguageSource::Name => crate::diff_view::syntax_token(&self.source),
            // A script names its interpreter rather than its file type, and
            // is code: it keeps its name's token and does not wrap as prose.
            LanguageSource::Content { .. }
                if self
                    .content
                    .with_line(0, |line, _| line.starts_with("#!"))
                    .unwrap_or(false) =>
            {
                crate::diff_view::syntax_token(&self.source)
            }
            // No grammar goes by the name of a buffer whose language is not
            // its name's, so read as plain text it is plain text, and wraps
            // as prose however it came to be so.
            LanguageSource::Content { .. } | LanguageSource::Chosen(_) => "txt".to_owned(),
        }
    }

    /// The edit surface's code highlighting, in the grammar of
    /// [`EditorDocument::syntax_token`].
    fn highlighter(
        &self,
        theme: crate::settings::SyntaxTheme,
        dark: bool,
    ) -> crate::editor_highlight::Code {
        crate::editor_highlight::Code {
            theme,
            dark,
            token: self.syntax_token(),
        }
    }
}

/// A cursor's two ends, earlier first.
fn ordered(cursor: text_editor::Cursor) -> (text_editor::Position, text_editor::Position) {
    let anchor = cursor.selection.unwrap_or(cursor.position);
    let key = |position: text_editor::Position| (position.line, position.column);
    if key(anchor) <= key(cursor.position) {
        (anchor, cursor.position)
    } else {
        (cursor.position, anchor)
    }
}

/// How an edit may coalesce with the undo step before it, judged from the
/// caret it was made at.
fn edit_kind(edit: &text_editor::Edit, before: text_editor::Cursor) -> EditKind {
    // Any selection counts, even one reported as anchored where the caret
    // is: a double-clicked word selects its span from a single point.
    let selected = before.selection.is_some();
    match edit {
        text_editor::Edit::Insert(_) | text_editor::Edit::Enter => EditKind::Insert,
        text_editor::Edit::Backspace if !selected => EditKind::DeleteBackward,
        text_editor::Edit::Delete if !selected => EditKind::DeleteForward,
        text_editor::Edit::Backspace
        | text_editor::Edit::Delete
        | text_editor::Edit::Paste(_)
        | text_editor::Edit::Indent
        | text_editor::Edit::Unindent => EditKind::Other,
    }
}

/// The editor buffer as the history replays into it, recording each
/// replacement as the protocol edit that describes it.
struct ProtocolTracked<'a> {
    content: &'a mut text_editor::Content<cosmic::Renderer>,
    edits: Vec<Option<LspTextEdit>>,
}

impl EditBuffer for ProtocolTracked<'_> {
    fn replace(
        &mut self,
        start: text_editor::Position,
        expected: &str,
        replacement: &str,
        replacement_breaks: &[usize],
    ) -> bool {
        let Some(end) = self.content.range_end(start, expected) else {
            return false;
        };
        // Measured before the replacement lands, like every other edit the
        // server is told about. An edge right after a `\r` may have no
        // position of its own.
        let range = if follows_carriage_return(self.content, start)
            || follows_carriage_return(self.content, end)
        {
            None
        } else {
            caret_position(self.content, start)
                .zip(caret_position(self.content, end))
                .map(|(start, end)| LspRange::new(start, end))
        };
        let trailing_cr = trailing_carriage_return(self.content).is_some();
        self.content
            .replace_range_with_breaks(start, end, replacement, replacement_breaks);
        // A final bare carriage return has no protocol column. Replaying
        // its removal would otherwise report an empty range and leave the
        // server holding a byte that the editor has removed.
        self.edits.push(
            if trailing_cr || trailing_carriage_return(self.content).is_some() {
                None
            } else {
                range.map(|range| LspTextEdit {
                    range,
                    new_text: replacement.to_owned(),
                })
            },
        );
        true
    }

    fn set_cursor(&mut self, cursor: text_editor::Cursor) {
        self.content.set_cursor(cursor);
    }
}

/// Where `position` lands once the text from `start` to `removed_end` has been
/// replaced by text ending at `inserted_end`.
///
/// Before the replacement it stays. After it, it keeps its distance from the
/// replacement's end: its column on the replacement's last line, its line
/// count further down. Inside the replaced text it keeps its line and column,
/// clamped to the replacement, which follows an edit that changed those lines
/// in place.
fn map_through_replacement(
    position: text_editor::Position,
    start: text_editor::Position,
    removed_end: text_editor::Position,
    inserted_end: text_editor::Position,
) -> text_editor::Position {
    let key = |position: text_editor::Position| (position.line, position.column);
    if key(position) < key(start) {
        position
    } else if key(position) >= key(removed_end) {
        if position.line == removed_end.line {
            text_editor::Position {
                line: inserted_end.line,
                column: inserted_end.column + (position.column - removed_end.column),
            }
        } else {
            text_editor::Position {
                line: position.line - removed_end.line + inserted_end.line,
                column: position.column,
            }
        }
    } else if key(position) <= key(inserted_end) {
        position
    } else {
        inserted_end
    }
}

/// Whether the buffer's text equals `saved`, decided without building it.
///
/// [`text_editor::Content::text`] allocates the whole document, so comparing
/// a keystroke against the saved text that way copies megabytes per
/// character. The byte length settles almost every case in constant time,
/// and the rare length-preserving edit falls through to a streaming
/// comparison that allocates nothing and stops at the first differing byte.
fn content_matches(content: &text_editor::Content<cosmic::Renderer>, saved: &str) -> bool {
    if content.text_len() != saved.len() {
        return false;
    }
    let lines = content.line_count();
    let mut rest = saved;
    for index in 0..lines {
        let here = rest;
        let matched = content.with_line(index, |text, ending| {
            let tail = here.strip_prefix(text)?;
            tail.strip_prefix(terminator_str(ending, index + 1 == lines))
        });
        let Some(Some(tail)) = matched else {
            return false;
        };
        rest = tail;
    }
    rest.is_empty()
}

// Caret coordinates.
//
// The two sides of the editor boundary count a column differently and neither
// says so in its types. `text_editor::Position::column` is a **byte** index
// into the line: libcosmic re-exports iced's type, and `iced_graphics`'
// editor builds it straight from a `cosmic_text::Cursor::index`, which is a
// byte offset. [`LspPosition::character`] counts **Unicode scalar values**.
// On any line that is pure ASCII the two agree, which is exactly why getting
// this wrong survives casual testing and then misplaces every diagnostic in a
// file with an accent or an emoji in it.

/// Converts a byte column inside `line` into the scalar count the protocol
/// uses.
///
/// A byte index that does not land on a character boundary is rounded down to
/// the boundary before it rather than slicing: a caret can only sit between
/// scalars, and panicking would throw away a position the editor considers
/// perfectly valid.
///
/// Production code reads the caret straight off the buffer with
/// [`caret_position`], which does the same arithmetic without materialising
/// the document; this is the obvious-but-allocating reference the tests
/// check that one against.
#[cfg(test)]
fn scalar_column(line: &str, byte_column: usize) -> u32 {
    let mut boundary = byte_column.min(line.len());
    while !line.is_char_boundary(boundary) {
        boundary -= 1;
    }
    u32::try_from(line[..boundary].chars().count()).unwrap_or(u32::MAX)
}

/// Converts a scalar count into the byte column the caret uses.
///
/// A count past the end of the line clamps to its end, which is what the
/// protocol asks a client to do with an out-of-range character.
fn byte_column(line: &str, character: u32) -> usize {
    let character = usize::try_from(character).unwrap_or(usize::MAX);
    line.char_indices()
        .nth(character)
        .map_or(line.len(), |(at, _)| at)
}

/// Byte range of the given zero-based line inside `text`, excluding its
/// terminator.
///
/// Deliberately identical to `Snapshot::line_span` in [`crate::lsp`]: lines
/// break on `\n` alone and a `\r` immediately before one is its partner, not
/// content. Every [`LspPosition`] crossing this boundary was produced in that
/// numbering, so anything else here would address the wrong line.
fn line_span(text: &str, line: u32) -> Option<Range<usize>> {
    let line = usize::try_from(line).unwrap_or(usize::MAX);
    let mut start = 0;
    let mut index = 0;
    loop {
        let end = text[start..].find('\n').map_or(text.len(), |at| start + at);
        if index == line {
            let content_end = if end > start && text.as_bytes()[end - 1] == b'\r' {
                end - 1
            } else {
                end
            };
            return Some(start..content_end);
        }
        if end == text.len() {
            return None;
        }
        start = end + 1;
        index += 1;
    }
}

/// Byte offset of a protocol position inside `text`, or `None` when it names a
/// line the buffer does not have.
fn byte_offset(text: &str, at: LspPosition) -> Option<usize> {
    let span = line_span(text, at.line)?;
    Some(span.start + byte_column(&text[span.clone()], at.character))
}

/// Protocol position of a byte offset into `text`.
///
/// The reference implementation [`caret_position`] is checked against; see
/// [`scalar_column`].
#[cfg(test)]
fn position_for_offset(text: &str, offset: usize) -> LspPosition {
    let offset = char_boundary(text, offset);
    let line = u32::try_from(text[..offset].matches('\n').count()).unwrap_or(u32::MAX);
    // Clamped to the line's *content*, not merely to the offset: [`line_span`]
    // drops a `\r` that the editor treats as a terminator of its own and will
    // happily park a caret after. A column that counted such a `\r` would name
    // a character the protocol's line does not have, and
    // `Snapshot::utf16_position` refuses that outright — silently failing every
    // hover, completion and definition made from that caret.
    let span = line_span(text, line).unwrap_or(0..offset);
    let content = &text[span.start..offset.min(span.end)];
    LspPosition::new(line, scalar_column(content, content.len()))
}

/// Largest character boundary of `text` at or before `offset`, clamped to its
/// length.
fn char_boundary(text: &str, offset: usize) -> usize {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

// Editor lines against protocol lines.
//
// These two do not agree, and no amount of column arithmetic hides it:
// `cosmic_text`'s `LineIter` breaks a buffer on a bare `\r` and on `\n\r` as
// well as on `\n`, while [`crate::lsp`] counts `\n` alone. A file carrying a
// stray carriage return therefore has two different line numberings at once.
// Byte offsets into [`text_editor::Content::text`] are the one space both
// sides provably share, so every conversion below goes through an offset
// rather than passing a line index off as if it meant the same thing on both
// sides of the boundary.

/// What [`text_editor::Content::text`] writes after this line: nothing after
/// the last one, and a newline for an unterminated line in the middle.
fn terminator_str(ending: text_editor::LineEnding, last: bool) -> &'static str {
    if last {
        ""
    } else if ending == text_editor::LineEnding::None {
        text_editor::LineEnding::default().as_str()
    } else {
        ending.as_str()
    }
}

/// The editor-native caret for a byte offset into the buffer's text.
///
/// An offset past the end lands at the end of the last line, because a caret
/// has to be somewhere.
///
/// Reads each line in place. The obvious loop over
/// [`text_editor::Content::line`] allocates and frees one `String` per line
/// of the document for every conversion, which is what a single hover used
/// to cost on a hundred-thousand-line file.
/// [`caret_for_offset`] for several offsets in one walk over the lines.
fn carets_for_offsets<const N: usize>(
    content: &text_editor::Content<cosmic::Renderer>,
    offsets: [usize; N],
) -> [text_editor::Position; N] {
    let mut order: [usize; N] = std::array::from_fn(|index| index);
    order.sort_unstable_by_key(|&index| offsets[index]);
    let mut carets = [text_editor::Position { line: 0, column: 0 }; N];
    let lines = content.line_count();
    let (mut start, mut resolved) = (0, 0);
    for index in 0..lines {
        if resolved == N {
            break;
        }
        let last = index + 1 == lines;
        let Some(next) = content.with_line(index, |text, ending| {
            let end = start + text.len();
            while let Some(&mark) = order.get(resolved)
                && (last || offsets[mark] <= end)
            {
                carets[mark] = text_editor::Position {
                    line: index,
                    column: char_boundary(text, offsets[mark].saturating_sub(start)),
                };
                resolved += 1;
            }
            end + terminator_str(ending, last).len()
        }) else {
            break;
        };
        start = next;
    }
    carets
}

/// A caret and its selection anchor carried through one replacement.
fn map_cursor_through(cursor: text_editor::Cursor, change: &TextChange) -> text_editor::Cursor {
    let (removed_end, inserted_end) = (change.removed_end(), change.inserted_end());
    let map = |position| map_through_replacement(position, change.start, removed_end, inserted_end);
    text_editor::Cursor {
        position: map(cursor.position),
        selection: cursor.selection.map(map),
    }
}

fn caret_for_offset(
    content: &text_editor::Content<cosmic::Renderer>,
    offset: usize,
) -> text_editor::Position {
    let lines = content.line_count();
    let mut start = 0;
    let mut caret = text_editor::Position { line: 0, column: 0 };
    for index in 0..lines {
        let Some((position, next, reached)) = content.with_line(index, |text, ending| {
            let end = start + text.len();
            (
                text_editor::Position {
                    line: index,
                    column: char_boundary(text, offset.saturating_sub(start)),
                },
                end + terminator_str(ending, index + 1 == lines).len(),
                offset <= end,
            )
        }) else {
            break;
        };
        caret = position;
        if reached {
            break;
        }
        start = next;
    }
    caret
}

/// Index of the editor line whose bare `\r` terminator is the buffer's very
/// last byte, if there is one.
///
/// [`line_span`] ends a protocol line before a `\r` that sits at its end,
/// and the last protocol line ends at the end of the buffer — so a buffer
/// finishing in a bare `\r` has one byte the protocol does not count. The
/// editor disagrees: it breaks on that `\r` and will park a caret after it.
fn trailing_carriage_return(content: &text_editor::Content<cosmic::Renderer>) -> Option<usize> {
    let last = content.line_count().checked_sub(1)?;
    let previous = last.checked_sub(1)?;
    if !content.with_line(last, |text, _| text.is_empty())? {
        return None;
    }
    content
        .with_line(previous, |_, ending| {
            !terminator_str(ending, false).contains('\n')
        })?
        .then_some(previous)
}

/// Whether `position` starts an editor line that a lone `\r` or an `\n\r`
/// opened.
///
/// An edit with an edge there can fall between a `\r` and the `\n` that
/// follows it, before the edit or after it. The protocol counts those two as
/// one line ending and has no position between them, so the server gets the
/// whole document instead of a range.
fn follows_carriage_return(
    content: &text_editor::Content<cosmic::Renderer>,
    position: text_editor::Position,
) -> bool {
    position.column == 0
        && position
            .line
            .checked_sub(1)
            .and_then(|previous| {
                content.with_line(previous, |_, ending| {
                    terminator_str(ending, false).ends_with('\r')
                })
            })
            .unwrap_or(false)
}

/// Whether editor line `index` is only the gap between a `\r` and its
/// partner: an empty line that a `\r` opened and a `\n`, or the end of the
/// buffer, closes. [`line_span`] leaves that `\r` out of its protocol line.
fn splits_carriage_return(content: &text_editor::Content<cosmic::Renderer>, index: usize) -> bool {
    let last = index + 1 == content.line_count();
    follows_carriage_return(
        content,
        text_editor::Position {
            line: index,
            column: 0,
        },
    ) && content
        .with_line(index, |text, ending| {
            text.is_empty() && (last || terminator_str(ending, false).starts_with('\n'))
        })
        .unwrap_or(false)
}

/// Protocol position of the editor's caret, without serializing the buffer.
///
/// Equivalent to `position_for_offset(&content.text(), caret_offset(..))`.
/// Protocol lines break on `\n` alone while the editor also breaks on a bare
/// `\r`, so one protocol line can span several editor lines and the scalar
/// count only restarts at a terminator containing `\n`. It restarts at one
/// after `\n\r`, whose `\r` is the next protocol line's first character. A
/// `\r` that [`line_span`] excludes counts for nothing; a caret can follow
/// one only on a line that [`splits_carriage_return`].
fn caret_position(
    content: &text_editor::Content<cosmic::Renderer>,
    caret: text_editor::Position,
) -> Option<LspPosition> {
    let snapshot = content.text_snapshot();
    if snapshot.protocol_compatible_lines() {
        let line = snapshot.line(caret.line)?;
        let column = line.text[..char_boundary(&line.text, caret.column)]
            .chars()
            .count();
        return Some(LspPosition::new(
            u32::try_from(caret.line).ok()?,
            u32::try_from(column).ok()?,
        ));
    }
    let lines = content.line_count();
    if caret.line >= lines {
        return None;
    }
    let mut line = 0u32;
    let mut scalars = 0usize;
    for index in 0..caret.line {
        let (text, terminator) = content.with_line(index, |text, ending| {
            (text.chars().count(), terminator_str(ending, false))
        })?;
        if let Some((_, carried)) = terminator.split_once('\n') {
            line = line.saturating_add(1);
            scalars = carried.len();
        } else {
            scalars += text + terminator.len();
        }
    }
    if splits_carriage_return(content, caret.line) {
        scalars -= 1;
    }
    content.with_line(caret.line, |text, _| {
        let column = scalars + text[..char_boundary(text, caret.column)].chars().count();
        LspPosition::new(line, u32::try_from(column).unwrap_or(u32::MAX))
    })
}

/// The editor's caret as an external editor counts it.
///
/// VS Code and Zed read the saved text and break lines on `\n`, `\r\n` and
/// a lone `\r`, one break each. This editor's lines carry the same
/// characters but can split a `\r\n` across two terminators: the `\r` that
/// ends one line and the `\n` that ends the empty line after it.
///
/// - `\n\r\n` loads as `\n\r` and then an empty line ending in `\n`.
/// - Deleting the text of the line after a lone `\r` leaves that `\r`, then
///   an empty line ending in `\n`.
///
/// Either way the saved text has one break where the terminators look like
/// two.
fn external_caret(
    content: &text_editor::Content<cosmic::Renderer>,
    caret: text_editor::Position,
) -> Option<crate::external_editor::Caret> {
    let lines = content.line_count();
    if caret.line >= lines {
        return None;
    }
    // Whether the `\r` ending line `index` pairs with the `\n` that ends the
    // empty line after it. That line exists whenever this is asked: it is at
    // most the caret's.
    let pairs_with_next = |index: usize| -> Option<bool> {
        let ends_in_cr = content.with_line(index, |_, ending| {
            terminator_str(ending, index + 1 == lines).ends_with('\r')
        })?;
        let next_is_newline = content.with_line(index + 1, |text, ending| {
            text.is_empty() && terminator_str(ending, index + 2 == lines).starts_with('\n')
        })?;
        Some(ends_in_cr && next_is_newline)
    };
    let mut line = 0u32;
    for index in 0..caret.line {
        let ending = content.with_line(index, |_, ending| ending)?;
        // Each terminator is one break and `\n\r` two; an unterminated line
        // before the last is written with `\n`.
        let mut breaks = if ending == text_editor::LineEnding::LfCr {
            2
        } else {
            1
        };
        if pairs_with_next(index)? {
            breaks -= 1;
        }
        line = line.saturating_add(breaks);
    }
    // A caret on the empty line between a paired `\r` and `\n` is inside a
    // `\r\n`, where an external editor cannot put one. The nearest place is
    // the end of the line that `\r\n` ends: after `\n\r` that is the empty
    // line between them, which the caret's own empty line already gives;
    // after a lone `\r` it is the previous line.
    if let Some(previous) = caret.line.checked_sub(1)
        && pairs_with_next(previous)?
        && content.with_line(previous, |_, ending| ending == text_editor::LineEnding::Cr)?
    {
        return content.with_line(previous, |text, _| {
            crate::external_editor::Caret::new(line, text)
        });
    }
    content.with_line(caret.line, |text, _| {
        crate::external_editor::Caret::new(line, &text[..char_boundary(text, caret.column)])
    })
}

/// The editor-native caret for a protocol position, or `None` when it names a
/// line the buffer does not have.
///
/// The inverse of [`caret_position`], and allocation-free for the same
/// reason. A character past the end of the protocol line clamps to its end,
/// which is what the protocol asks a client to do.
fn caret_for_position(
    content: &text_editor::Content<cosmic::Renderer>,
    at: LspPosition,
) -> Option<text_editor::Position> {
    let snapshot = content.text_snapshot();
    if snapshot.protocol_compatible_lines() {
        let line_index = usize::try_from(at.line).ok()?;
        let line = snapshot.line(line_index)?;
        let column = line
            .text
            .char_indices()
            .nth(usize::try_from(at.character).ok()?)
            .map_or(line.text.len(), |(byte, _)| byte);
        return Some(text_editor::Position {
            line: line_index,
            column,
        });
    }
    let lines = content.line_count();
    let target = usize::try_from(at.character).unwrap_or(usize::MAX);
    let mut line = 0u32;
    let mut consumed = 0usize;
    let mut found = None;
    for index in 0..lines {
        if line > at.line {
            break;
        }
        let Some((position, scalars, terminator)) = content.with_line(index, |text, ending| {
            let remaining = target.saturating_sub(consumed);
            (
                text_editor::Position {
                    line: index,
                    column: text
                        .char_indices()
                        .nth(remaining)
                        .map_or(text.len(), |(byte, _)| byte),
                },
                text.chars().count(),
                terminator_str(ending, index + 1 == lines),
            )
        }) else {
            break;
        };
        let on_target = line == at.line;
        if on_target {
            found = Some(position);
            if consumed + scalars >= target {
                break;
            }
        }
        let excluded = splits_carriage_return(content, index + 1);
        if let Some((_, carried)) = terminator.split_once('\n') {
            if on_target {
                break;
            }
            line = line.saturating_add(1);
            // The `\r` of `\n\r` is the first character of the line it opens.
            consumed = if excluded { 0 } else { carried.len() };
        } else if on_target && excluded {
            // The protocol line ends at this `\r`; the empty editor line
            // after it is not a place a protocol position can name.
            break;
        } else {
            consumed += scalars + terminator.len();
        }
    }
    found
}

/// The protocol edit that describes a change the buffer has just made.
///
/// Built from the measured change rather than guessed from the keystroke: a
/// double-clicked word reports its selection as a single point, so a guess
/// would tell the server one character went where a whole word did. The
/// start is read off the edited buffer, where nothing before it moved; the
/// end is the start advanced over the removed text in protocol terms, where
/// lines break on `\n` alone.
///
/// `None` where an edge has no protocol position, as beside a `\r` (see
/// [`follows_carriage_return`]); the caller then falls back to the full
/// document.
fn protocol_edit(
    content: &text_editor::Content<cosmic::Renderer>,
    change: &TextChange,
) -> Option<LspTextEdit> {
    if follows_carriage_return(content, change.start) || change.removed.ends_with('\r') {
        return None;
    }
    let start = caret_position(content, change.start)?;
    let mut end = start;
    for character in change.removed.chars() {
        if character == '\n' {
            end = LspPosition::new(end.line.checked_add(1)?, 0);
        } else {
            end = LspPosition::new(end.line, end.character.checked_add(1)?);
        }
    }
    Some(LspTextEdit {
        range: LspRange::new(start, end),
        new_text: change.inserted.clone(),
    })
}

/// Byte range one completion edit replaces, or `None` when it cannot be
/// addressed against `text` at all.
///
/// [`crate::lsp::LspCompletionEdit::replace_range`] is deliberately ignored: choosing the
/// wider replace range over the insert range is a user preference nothing in
/// this application exposes yet, and guessing it would silently eat the
/// identifier the caret sits inside.
fn completion_span(text: &str, edit: &crate::lsp::LspCompletionEdit) -> Option<Range<usize>> {
    let start = byte_offset(text, edit.range.start)?;
    let end = byte_offset(text, edit.range.end)?;
    (start <= end).then_some(start..end)
}

/// `text` with `edits` made, each addressing `text` as it stands, and their
/// new text put in as `ending` answers for the line it goes to. `None` when an
/// edit names no place in `text` or two overlap, which has no defined meaning.
///
/// Read in one pass, as a server may answer with thousands of edits.
fn with_edits<'t>(
    text: &str,
    edits: &'t [LspTextEdit],
    ending: impl Fn(usize, &'t str) -> Cow<'t, str>,
) -> Option<String> {
    let mut starts = vec![0];
    starts.extend(text.match_indices('\n').map(|(at, _)| at + 1));
    let offset = |at: LspPosition| {
        let line = usize::try_from(at.line).ok()?;
        let start = *starts.get(line)?;
        let end = starts.get(line + 1).map_or(text.len(), |next| next - 1);
        let content = &text[start..end];
        let content = content.strip_suffix('\r').unwrap_or(content);
        Some(start + byte_column(content, at.character))
    };
    let mut spans = edits
        .iter()
        .map(|edit| {
            let (start, end) = (offset(edit.range.start)?, offset(edit.range.end)?);
            (start <= end).then_some((start..end, edit))
        })
        .collect::<Option<Vec<_>>>()?;
    // Stable, as edits inserting at one place go in the order given.
    spans.sort_by_key(|(span, _)| (span.start, span.end));
    let mut updated = String::with_capacity(text.len());
    let mut taken = 0;
    for (span, edit) in spans {
        updated.push_str(text.get(taken..span.start)?);
        updated.push_str(&ending(edit.range.start.line as usize, &edit.new_text));
        taken = span.end;
    }
    updated.push_str(&text[taken..]);
    Some(updated)
}

enum FileListState {
    Loading,
    Ready(Vec<RepositoryFile>),
    Failed(String),
}

/// The last input inside this editor, independent of toolbar-click blur.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum EditorInput {
    #[default]
    Source,
    Find,
    Replace,
}

enum DocumentState {
    None,
    Loading {
        // A dirty/conflicted Reload is only a proposed replacement. Keep its
        // exact buffer and history until an editable read can replace it.
        predecessor: Option<EditorDocument>,
    },
    Editable(EditorDocument),
    Image {
        /// The worktree-relative file the pixels came from, which is not the
        /// selected row when that row is a symbolic link. See
        /// [`LoadedFile::source`].
        source: PathBuf,
        image: crate::image_surface::TiledImage,
        file_bytes: u64,
        zoom: crate::editor::ImageZoom,
    },
    /// A paged document. `path` is the file the pages are read from, because
    /// no document bytes are kept in this process: each page is rendered by a
    /// child process that re-reads the file, which is what keeps a damaged or
    /// hostile document from taking the window down with it.
    Pdf {
        /// The same file as `path`, worktree-relative, kept so the chrome can
        /// say which file a row that is a symbolic link resolved to.
        source: PathBuf,
        path: PathBuf,
        pages: usize,
        page: usize,
        tone: crate::editor::PdfTone,
        /// How large the page is drawn: the pane's width at
        /// `PdfZoom::Fit`, and a fraction of the page's printed size
        /// otherwise. Not part of the raster's identity by accident: a page
        /// rendered at one size and drawn at another is either soft or
        /// needlessly large, so a change here re-renders exactly as a page
        /// turn does.
        zoom: crate::editor::PdfZoom,
        handle: iced::widget::image::Handle,
        width: u32,
        height: u32,
        /// The drawn page's printed width in points, which is what a zoom
        /// step is a fraction of.
        points_wide: f32,
        /// The page turn being rendered now, if any. A page is rasterized in
        /// another process, and the reader can turn faster than that, so only
        /// one render runs at a time and the newest turn waits in it.
        rendering: Option<PdfRender>,
        message: Option<String>,
        /// The tone the reader asked for with the toolbar toggle, which the
        /// shell's theme then stops deciding. Following the theme is the right
        /// default and the wrong override: a reader who turned a figure back
        /// to its own colours did so to read the figure, and a theme change
        /// is no reason to take that away.
        chosen_tone: Option<crate::editor::PdfTone>,
    },
    ReadOnly {
        path: PathBuf,
        reason: ReadOnlyReason,
    },
    Failed {
        path: PathBuf,
        message: String,
    },
}

/// Everything about the open document that decides which raster belongs on
/// screen.
///
/// One value rather than three fields compared pairwise, because every place
/// that asks "is this the page the reader is looking at" has to ask about all
/// three, and a comparison that forgets one silently accepts a stale raster.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PdfView {
    page: usize,
    tone: crate::editor::PdfTone,
    zoom: crate::editor::PdfZoom,
}

/// The page turn a child process is rendering now.
struct PdfRender {
    /// Which request this is, so a result the reader has already turned away
    /// from cannot replace the page they are looking at now.
    request: u64,
    /// The view being rendered, which becomes the drawn one once the render
    /// succeeds.
    requested: PdfView,
    /// The view actually on screen. A render can fail - a document the helper
    /// cannot parse does - and the counter, the tooltip, the tone toggle and
    /// the zoom controls then have to describe the page that is still drawn
    /// rather than the one that never arrived.
    drawn: PdfView,
    /// The newest view the reader asked for while this render was in flight.
    ///
    /// Turning twenty pages must cost the two renders the reader can see, not
    /// twenty that each reparse the document, so intermediate turns replace
    /// this one and only the last of them is dispatched.
    pending: Option<PdfView>,
}

// `Ready` is the steady state, and boxing it would break the nested `Ready(RenderedDiff::…)` patterns.
#[allow(clippy::large_enum_variant)]
enum DiffState {
    Loading {
        request: u64,
        cancellation: CancellationToken,
    },
    Ready(RenderedDiff, DiffLayout),
}

impl DiffState {
    fn ready(content: RenderedDiff) -> Self {
        let layout = DiffLayout::new(
            match &content {
                RenderedDiff::Text { model, .. } => Some(model),
                _ => None,
            },
            DIFF_ROW_HEIGHT,
        );
        Self::Ready(content, layout)
    }
}

impl Drop for DiffState {
    fn drop(&mut self) {
        if let Self::Loading { cancellation, .. } = self {
            cancellation.cancel();
        }
    }
}

/// A change on screen that Git lists no more: committed or discarded.
///
/// Also a commit the pane followed it to, while `HEAD`'s history is searched
/// for that commit again.
struct Departed {
    path: PathBuf,
    basis: DiffBasis,
    old_path: Option<PathBuf>,
    search: Search,
    /// The commit `HEAD` named when the search began.
    head: Option<String>,
    /// Git couldn't be asked the last time, which the pane says until it can.
    unchecked: bool,
}

/// Looking for a [`Departed`] change in what is committed.
enum Search {
    Running(
        #[expect(dead_code, reason = "held only to stop the search when dropped")]
        iced::task::Handle,
    ),
    /// Git couldn't be asked, so it is tried again once the worktree moves,
    /// or for a commit once `HEAD` does, or after a while.
    Failed { retry_at: Instant },
    /// It isn't in the last commit either.
    Nothing,
}

/// How long a search Git failed waits while nothing in the worktree moves.
const SEARCH_RETRY: Duration = Duration::from_secs(60);

/// How often a search for a commit that Git failed is tried again with the
/// lists after it, before the pane says so and waits [`SEARCH_RETRY`].
const MAX_SEARCH_RETRIES: u8 = 2;

/// What a comparison of `path` showed before it was read again and had no
/// change left, which it may be before Git's list says where the change went.
struct EmptiedDiff {
    path: PathBuf,
    basis: DiffBasis,
    model: Arc<DiffModel>,
}

/// A comparison the pane went over to because an agent staged, unstaged or
/// committed the change being read.
#[derive(Debug, Clone, PartialEq)]
struct Followed {
    path: PathBuf,
    basis: DiffBasis,
    /// The comparison the file was opened as.
    reviewed: DiffBasis,
    old_path: Option<PathBuf>,
    /// The commit the change was last seen in, also once it is out of it: an
    /// agent may put it back, as a rebase does after a conflict.
    commit: Option<Oid>,
    /// The `HEAD` whose history was last searched for the commit `basis`
    /// names. Another one may not have it, as after an amend.
    head: Option<String>,
    /// How many searches Git has failed since it last answered one, up to
    /// [`MAX_SEARCH_RETRIES`].
    failures: u8,
    /// That history has neither the commit nor what it was rewritten to, and
    /// the change isn't back in the worktree either.
    gone: bool,
}

/// A comparison kept on screen after it stopped being current.
struct RetainedDiff {
    path: PathBuf,
    basis: DiffBasis,
    state: DiffState,
    /// Retained only because its presentation changed. It still compares
    /// what the surface compares, so the live buffer can rebuild it without
    /// asking Git. A comparison retained across a Git refresh compares
    /// a baseline that may have moved, and only Git can replace it.
    restyle: bool,
}

/// The open buffer against the newer file on disk, for one buffer revision
/// and one disk version: either moving makes it a comparison of something
/// else, and it is no longer shown.
#[derive(Clone, Copy, Debug, PartialEq)]
struct DiffScrollSeen {
    offset: f32,
    height: f32,
    horizontal: f32,
}

struct DiskComparison {
    identity: AsyncIdentity,
    revision: u64,
    disk_hash: blake3::Hash,
    state: DiffState,
    viewport: ListViewport,
    horizontal: f32,
    scroll_id: widget::Id,
    /// Where the disk comparison was last seen scrolled, written directly by
    /// `DiffScrollObserver` without emitting a per-frame `on_scroll` message.
    scroll_seen: Cell<Option<DiffScrollSeen>>,
}

impl DiskComparison {
    fn live_viewport(&self) -> ListViewport {
        self.scroll_seen
            .get()
            .map_or(self.viewport, |seen| ListViewport {
                offset: seen.offset,
                height: if seen.height.is_finite() && seen.height > 0.0 {
                    seen.height
                } else {
                    self.viewport.height
                },
            })
    }

    fn live_horizontal(&self) -> f32 {
        self.scroll_seen
            .get()
            .map_or(self.horizontal, |seen| seen.horizontal)
    }
}

/// What the live working-buffer diff worker produces.
#[derive(Debug, Clone)]
pub enum WorkingDiffOutcome {
    /// Editor surface is active: only 0-based added/modified source line
    /// indices were computed for the editor gutter.
    Gutter(Vec<usize>),
    /// Diff surface is active: full diff model with rows, syntax, and widths.
    Full(Box<DiffModel>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkingDiffMode {
    GutterOnly,
    Full,
}

/// One immutable snapshot is in flight; further edits only advance the desired
/// revision/deadline. Cancellation does not release the slot until it returns.
struct WorkingDiffJob {
    identity: AsyncIdentity,
    revision: u64,
    ticket: u64,
    before: Arc<str>,
    /// The [`RepositoryRuntime::diff_presentation`] its rows are styled in.
    presentation: u64,
    mode: WorkingDiffMode,
    cancellation: CancellationToken,
}

/// A read's cancellation, which happens when what waits for it is dropped.
struct CancelOnDrop(CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl Drop for WorkingDiffJob {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

#[derive(Default)]
struct WorkingDiffRefresh {
    /// What a file Git has no changes for held when its first unsaved edit
    /// was made, which is what the index holds of it. Edit marks the typed
    /// lines from this until Git's own comparison arrives.
    clean_baseline: Option<(PathBuf, Arc<str>)>,
    /// The document and file list generations under which the open buffer was
    /// found to have no such baseline, as an ignored file has none.
    without_clean_baseline: Option<(u64, u64)>,
    timer: Option<u64>,
    next_ticket: u64,
    desired: Option<(u64, u64, Arc<str>)>,
    /// Revision whose full `DiffModel` is installed in `self.diffs`.
    applied: Option<(u64, u64, Arc<str>)>,
    /// Revision whose editor-gutter `additions` are current. Satisfied by
    /// either a `GutterOnly` or `Full` completion.
    gutter_applied: Option<(u64, u64, Arc<str>)>,
    /// The presentation the applied comparison was styled in. Its line
    /// markers hold in any presentation; its rows are rebuilt in a new one.
    presentation: u64,
    deadline: Option<Instant>,
    active: Option<WorkingDiffJob>,
    error: Option<String>,
    additions: Vec<usize>,
}

/// Coalescing timer for the Markdown preview's parse, shaped exactly like
/// [`WorkingDiffRefresh`]: at most one timer is ever in flight and it always
/// observes the latest deadline, so continuous typing parses once when the
/// typing stops rather than once per character.
#[derive(Debug, Default)]
struct MarkdownDebounce {
    timer: Option<u64>,
    next_ticket: u64,
    deadline: Option<Instant>,
}

/// How long the Markdown preview waits for typing to stop before re-parsing.
/// The same window [`RepositoryRuntime::working_diff_task`] uses, for the
/// same reason: a parse is the whole document's work.
const MARKDOWN_DEBOUNCE: Duration = Duration::from_millis(180);
/// How long a Reload reads before its kept buffer is labeled, so a fast local
/// read never flashes the label.
const READING_LABEL_DELAY: Duration = Duration::from_millis(150);

/// A file-list read still outstanding after this long is presumed lost.
const LOST_FILE_LIST_READ: Duration = Duration::from_secs(60);

fn same_diff_revision(
    left: &Option<(u64, u64, Arc<str>)>,
    right: &Option<(u64, u64, Arc<str>)>,
) -> bool {
    match (left, right) {
        (Some((lg, lr, lb)), Some((rg, rr, rb))) => lg == rg && lr == rr && Arc::ptr_eq(lb, rb),
        (None, None) => true,
        _ => false,
    }
}

/// The source lines an unsaved buffer has added, for the editor to tint.
///
/// Deleted lines are not in the buffer at all, so they have no source line to
/// name: the comparison surface is where a reader sees them, with their text.
/// The tint is the same whether or not the comparison ignores whitespace.
fn added_source_lines(model: &DiffModel) -> Vec<usize> {
    if let Some(ignored) = &model.ignored_whitespace {
        return ignored.added.clone();
    }
    let mut additions = Vec::new();
    for row in &model.inline_rows {
        if let Some(line) = row.new_line
            && row.kind == DiffRowKind::Addition
        {
            additions.push((line as usize).saturating_sub(1));
        }
    }
    additions
}

#[derive(Debug, Clone, Copy, Default)]
struct ListViewport {
    offset: f32,
    height: f32,
}

/// Which rows of a folded run of unchanged lines to reveal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoldExpansion {
    /// The run's first rows, continuing the content above the fold.
    Down,
    /// The run's last rows, leading into the content below the fold.
    Up,
    All,
}

/// A logical diff position. `row` is in model rows, not display rows, so
/// neither expanding a fold nor rebuilding the model can move it.
#[derive(Debug, Clone, Copy, Default)]
struct DiffViewportAnchor {
    offset: f32,
    row: Option<diff_layout::Anchor>,
    horizontal: f32,
    change: usize,
    /// A comparison opened for the first time: show its first change, with
    /// context, as soon as its rows exist.
    first_change: bool,
}

impl DiffViewportAnchor {
    const FIRST_CHANGE: Self = Self {
        offset: 0.0,
        row: None,
        horizontal: 0.0,
        change: 0,
        first_change: true,
    };
}

/// Where a comparison opens, whatever place the file was left at before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffStart {
    FirstChange,
    LastChange,
    /// This line of the new side, counted from one.
    Line(u32),
}

/// A position in the source, shared by the editor and the diff where it is
/// on the new side.
#[derive(Debug, Clone, Copy, PartialEq)]
struct SourceLineAnchor {
    side: crate::github::ReviewDiffSide,
    /// One-based source line, as diff rows number it.
    line: u32,
    /// How far into that line, in line heights.
    fraction: f64,
    horizontal: f32,
    /// Land on the row that holds `line` itself rather than walking back over
    /// preceding deletion rows, which can push a jumped-to line comment below
    /// the viewport over a large deletion hunk.
    exact: bool,
}

/// The gutter Shift-click anchor for an open line review comment.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReviewLineAnchor {
    identity: AsyncIdentity,
    basis: DiffBasis,
    /// Non-extending anchor the comment started from: a single line for a
    /// gutter click, or the full span for "Comment on selected lines" or a
    /// restored multi-line draft.
    origin: cagents::review_cache::Anchor,
    /// Latest range requested for the open composer, matched against the live
    /// composer on sync so a closed or refused draft cannot stay anchored.
    active: cagents::review_cache::Anchor,
}

/// Scroll coordinates only: the selected document remains the sole live buffer.
#[derive(Debug, Clone, Default)]
struct FileViewportAnchors {
    editor: text_editor::ScrollPosition,
    /// Whether the reader has moved the editor since it was last placed for
    /// them, on opening or on following the comparison back to Edit. Until
    /// they do, entering Diff keeps the comparison's own place.
    editor_moved: bool,
    preview: f32,
    /// The comparison `diff` belongs to. Diff anchors name model rows and
    /// change indices of that comparison, so opening the same path on another
    /// comparison must not apply them.
    diff_basis: Option<DiffBasis>,
    diff: [Option<DiffViewportAnchor>; 2],
    /// What `diff` can be found again by once the rows it names are others.
    left_line: Option<LeftLine>,
}

/// The line at the top of a comparison the reader left, to find it by when
/// the file has changed by the time they return.
#[derive(Debug, Clone, Copy)]
struct LeftLine {
    /// [`DiffModel::rows_digest`] of the comparison its row was counted in.
    rows: u64,
    /// One-based new-side source line.
    line: u32,
    /// Digests of that line and those after it, zero for a blank one.
    lines: [u64; 8],
    /// Whether the row at the top was a deleted one shown above that line.
    deleted: bool,
    /// Whether a fold hid it.
    folded: bool,
}

impl FileViewportAnchors {
    /// Discards diff anchors unless they belong to the same comparison as
    /// `basis`, leaving editor and preview scroll coordinates intact.
    fn retain_diff_for_basis(&mut self, basis: &DiffBasis) {
        let Some(saved) = self.diff_basis.as_ref() else {
            self.clear_diff();
            return;
        };
        if !same_retained_basis(saved, basis) {
            self.clear_diff();
        } else if saved != basis {
            self.diff_basis = Some(basis.clone());
        }
    }

    fn clear_diff(&mut self) {
        self.diff_basis = None;
        self.diff = [None; 2];
        self.left_line = None;
    }
}

/// Whether a diff viewport retained under `saved` still belongs to `next`.
///
/// Advances of the same ongoing comparison keep a file's place so a push to a
/// pull request or a new commit on the branch does not reset every other file
/// the reader already scrolled. Switching to a different pull request, base
/// ref, commit, parent, viewed checkpoint, or comparison kind (such as full
/// pull request vs changes since viewed, or unstaged vs staged) starts fresh.
fn same_retained_basis(saved: &DiffBasis, next: &DiffBasis) -> bool {
    match (saved, next) {
        (DiffBasis::IndexToWorktree, DiffBasis::IndexToWorktree)
        | (DiffBasis::HeadToIndex, DiffBasis::HeadToIndex) => true,
        (
            DiffBasis::MergeBaseToHead { base_ref: a, .. },
            DiffBasis::MergeBaseToHead { base_ref: b, .. },
        ) => a == b,
        (
            DiffBasis::CommitToParent {
                oid: a,
                parent: parent_a,
            },
            DiffBasis::CommitToParent {
                oid: b,
                parent: parent_b,
            },
        ) => a == b && parent_a == parent_b,
        (
            DiffBasis::PullRequest {
                number: a,
                base_ref: base_a,
                ..
            },
            DiffBasis::PullRequest {
                number: b,
                base_ref: base_b,
                ..
            },
        ) => a == b && base_a == base_b,
        (
            DiffBasis::PullRequestSince {
                number: a,
                viewed: viewed_a,
                ..
            },
            DiffBasis::PullRequestSince {
                number: b,
                viewed: viewed_b,
                ..
            },
        ) => a == b && viewed_a == viewed_b,
        _ => false,
    }
}

/// The files of a pull request that have a discussion or an open draft.
#[derive(Debug, Default)]
pub struct DiscussedFiles {
    pub paths: HashSet<String>,
    /// A draft whose line is gone stands above every file.
    pub everywhere: bool,
}

impl DiscussedFiles {
    fn contains(&self, path: &Path) -> bool {
        path.to_str()
            .is_some_and(|path| self.everywhere || self.paths.contains(path))
    }
}

const MAX_RETAINED_FILE_VIEWPORTS: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq)]
struct VisibleRows {
    start: usize,
    end: usize,
    top_space: f32,
    bottom_space: f32,
}

/// A diff row at the default editor typography: one editor line. A runtime
/// uses [`RepositoryRuntime::diff_typography`], which follows the editor.
const DIFF_ROW_HEIGHT: f32 = DIFF_LINE_HEIGHT;
const VISIBLE_ROW_OVERSCAN: usize = 16;
/// Safety margin (in rows) inside [`VISIBLE_ROW_OVERSCAN`] before scrolling
/// triggers a local relayout to remount newly approaching diff rows.
const DIFF_SCROLL_REMOUNT_MARGIN_ROWS: usize = 4;
const INITIAL_VIEWPORT_HEIGHT: f32 = 900.0;
/// Room for the widest zoom step the viewer's label can hold, so the controls
/// either side of it do not move when the step changes.
const ZOOM_LABEL_WIDTH: f32 = 48.0;
/// Why the find bar's Selection option is unavailable: there is no
/// selection to search, which a selection in the file supplies.
const FIND_SELECTION_UNAVAILABLE: &str = "Select text in the file to search only within it";
/// Why Replace's Preserve case option is unavailable while Regex is on.
const PRESERVE_CASE_UNAVAILABLE: &str = "Turn off regular expressions (.*) to preserve case";
/// How many committed comparisons one open file keeps.
///
/// Viewed working bases stay cached until a save or mutation invalidates them.
/// A committed basis is named by a ref or a commit
/// id, so its keyspace is open - stepping through history would otherwise
/// retain one whole diff model per commit visited for as long as the file
/// stays open, and a side is allowed to be megabytes. Four keeps stepping back
/// instant and the ceiling bounded.
const MAX_RETAINED_COMMITTED_DIFFS: usize = 4;

#[cfg(test)]
fn visible_rows(total: usize, viewport: ListViewport, row_height: f32) -> VisibleRows {
    visible_diff_rows(&RowOffsets::uniform(total, row_height), viewport)
}

fn visible_diff_rows(rows: &RowOffsets, viewport: ListViewport) -> VisibleRows {
    let height = if viewport.height.is_finite() && viewport.height > 0.0 {
        viewport.height
    } else {
        INITIAL_VIEWPORT_HEIGHT
    };
    let Range { start, end } = rows.visible(viewport.offset, height, VISIBLE_ROW_OVERSCAN);
    VisibleRows {
        start,
        end,
        top_space: rows.offset(start) - rows.leading_height(),
        bottom_space: rows.total_height() - rows.offset(end),
    }
}

type FindScope = ((usize, usize), (usize, usize));

fn scoped_matches(matches: &mut text_editor::MatchIndex, scope: Option<FindScope>) {
    *matches = matches.scoped(scope.map(|(first, last)| {
        (
            text_editor::Position {
                line: first.0,
                column: first.1,
            },
            text_editor::Position {
                line: last.0,
                column: last.1,
            },
        )
    }));
}

#[derive(Clone, PartialEq, Eq)]
struct FindKey {
    options: crate::editor_search::FindOptions,
    selection: Option<FindScope>,
    generation: u64,
    revision: u64,
    query: String,
}

struct FindJob {
    key: FindKey,
    ticket: uuid::Uuid,
    cancellation: CancellationToken,
}

impl Drop for FindJob {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

/// Immutable replacement work prepared from one exact Find revision. The
/// payload is opaque and shared so delivery does not copy a large output.
#[derive(Clone)]
pub struct PreparedFindReplacement {
    text: Arc<String>,
    place: CarriedPlace,
}

impl std::fmt::Debug for PreparedFindReplacement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedFindReplacement")
            .field("bytes", &self.text.len())
            .field("place", &self.place)
            .finish()
    }
}

/// Most matches Replace all edits one at a time, each a step of the
/// history's group. More are replaced as one span of rebuilt text, which
/// keeps a dense replacement from paying an edit per match.
const RECORDED_REPLACEMENTS: usize = 256;

/// Where Replace all found the caret and the top of the view, carried to
/// the replaced text by the same pass that builds it.
#[derive(Debug, Clone, Copy)]
struct CarriedPlace {
    cursor: text_editor::Cursor,
    scroll: text_editor::ScrollPosition,
    /// Byte offsets of the caret, its selection anchor and the first line
    /// in view: in the source until carried, then in the replaced text.
    /// One the snapshot could not address is `None` and is not carried.
    marks: [usize; 3],
    addressed: [bool; 3],
}

impl CarriedPlace {
    fn capture(
        offset: impl Fn(text_editor::Position) -> Option<usize>,
        cursor: text_editor::Cursor,
        scroll: text_editor::ScrollPosition,
    ) -> Self {
        let offsets = [
            offset(cursor.position),
            offset(cursor.selection.unwrap_or(cursor.position)),
            offset(text_editor::Position {
                line: scroll.line,
                column: 0,
            }),
        ];
        Self {
            cursor,
            scroll,
            marks: offsets.map(|offset| offset.unwrap_or(0)),
            addressed: offsets.map(|offset| offset.is_some()),
        }
    }

    /// The carried caret and viewport in `content`, which holds the replaced
    /// text, each only while the reader has not moved it since the capture
    /// and its offsets were addressed.
    fn place(
        &self,
        content: &text_editor::Content<cosmic::Renderer>,
        cursor: text_editor::Cursor,
        scroll: text_editor::ScrollPosition,
    ) -> (
        Option<text_editor::Cursor>,
        Option<text_editor::ScrollPosition>,
    ) {
        let [position, anchor, top] = carets_for_offsets(content, self.marks);
        (
            (self.cursor == cursor && self.addressed[0] && self.addressed[1]).then(|| {
                text_editor::Cursor {
                    position,
                    selection: cursor.selection.map(|_| anchor),
                }
            }),
            (self.scroll == scroll && self.addressed[2]).then_some(text_editor::ScrollPosition {
                line: top.line,
                ..scroll
            }),
        )
    }
}

struct FindReplacementJob {
    key: FindKey,
    replacement: String,
    preserve_case: bool,
    ticket: uuid::Uuid,
    cancellation: CancellationToken,
}

impl Drop for FindReplacementJob {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

#[derive(Debug, Default)]
enum BufferEdits {
    #[default]
    None,
    Exact(Vec<LspTextEdit>),
    Inexact,
}

/// The chat a comparison was opened from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenedFrom {
    /// The file compared. It says nothing about any other file.
    pub file: PathBuf,
    pub chat: CardId,
    /// The chat reported changing the file, and that is what was opened. A
    /// row of its Changes panel can be anyone's work.
    pub reported: bool,
}

/// Selected lines on their way to a chat, until the host knows which.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskedLines {
    pub quote: String,
    /// The file on screen when they were asked about.
    pub file: Option<PathBuf>,
    /// The chat its comparison was opened from, if it can still be asked.
    pub opener: Option<CardId>,
}

pub struct RepositoryRuntime {
    pub descriptor: RepositoryView,
    /// The chat the host last opened a comparison here from.
    pub opened_from: Option<OpenedFrom>,
    pub asking_about: Vec<AskedLines>,
    /// The Changes group the host last opened a working diff of each file
    /// here from. Once the file leaves that group, as staging it does, its
    /// review still steps through the group it was in, also when gone back to.
    pub review_origins: HashMap<PathBuf, ChangeArea>,
    /// The file whose comparison stays as chosen once staging has emptied it;
    /// see [`RepositoryRuntime::keep_comparison`].
    kept_comparison: Option<(PathBuf, DiffBasis)>,
    /// The change on screen, once Git no longer lists it.
    departed: Option<Departed>,
    /// The change last on screen in a comparison that has none any more.
    emptied: Option<EmptiedDiff>,
    /// The comparison the pane went over to by itself.
    followed: Option<Followed>,
    /// Whose disk and Git answer this pane's reads, listings and
    /// comparisons.
    host: FileHost,
    original_editor_root: Option<Arc<crate::fs_safety::Root>>,
    original_read_attested: bool,
    save_recovery_window: Option<crate::operation_recovery::Shared>,
    known_checkout_paths: Option<Vec<PathBuf>>,
    editor_recovery: Option<crate::recovery_authority::RecoveryAuthority>,
    worktree_protection: Option<crate::worktree_cleanup::Protection>,
    directory_only: bool,
    standalone: bool,
    /// Whether the file's name is shown over it though `standalone`.
    named: bool,
    /// Whether the pane holds a note that has no file of its own yet, which
    /// the shell keeps saved as it is typed: Save then asks where to keep it.
    note: bool,
    /// The Git its comparisons are read with: this computer's, or in a
    /// device window's pull request review, the device's.
    git: Arc<dyn crate::repository::PullRequestGit>,
    external_editors: Vec<crate::sidebar::SidebarEditor>,
    /// Epoch for selected-document, diff, and save work. File-list refreshes
    /// deliberately use a separate epoch so they cannot obsolete an active
    /// document operation.
    generation: u64,
    file_list_generation: u64,
    /// Counter fencing PDF page renders. A page turn supersedes the render in
    /// flight, and the reader can turn faster than a page rasterizes.
    pdf_request: u64,
    /// The tone the open file's load rendered its first document page with.
    ///
    /// Taken when the load is dispatched rather than when it completes,
    /// because a document takes as long to rasterize as it takes and the
    /// reader may change their shell theme while it does. Reading the theme
    /// again at completion would record a tone the pixels do not have, and
    /// the theme-change re-render would then decide there was nothing to do.
    document_tone: crate::editor::PdfTone,
    file_list_loading: bool,
    /// When the outstanding file-list read started.
    ///
    /// A read whose result never comes back — a shell that filtered it away
    /// while a modal was open, a cancelled subscription — would otherwise
    /// leave `file_list_loading` set and stop this card refreshing for the
    /// rest of the session. Being wrong costs one extra Git read.
    file_list_started: Option<Instant>,
    /// Digest of the raw Git output the current file list was built from, so
    /// a refresh tick that finds nothing changed can say so without
    /// rebuilding the list. `None` before the first successful read, and
    /// after any read this card did not install.
    file_list_digest: Option<FileInventoryDigest>,
    /// Cancels the outstanding file-list read when a newer read supersedes
    /// it, the card gives up on a file it could not open, or the card is
    /// closed. A read the card no longer wants for any other reason finishes
    /// and is discarded by [`RepositoryRuntime::accepts_file_list`].
    file_list_read: Option<CancelOnDrop>,
    /// Where the worker leaves the digest of the read in flight, tagged with
    /// the generation that asked for it. Committed into
    /// [`RepositoryRuntime::file_list_digest`] only once the matching list
    /// has actually been installed.
    file_list_deposit: Arc<std::sync::Mutex<Option<ListDeposit>>>,
    /// The commit `HEAD` named in the installed file list, `Some(None)` on an
    /// unborn branch, and `None` before a list has said. A Branch or Last
    /// commit comparison chosen against one `HEAD` is named again when it
    /// moves.
    list_head: Option<Option<String>>,
    /// The last attempt to name the shown comparison again for a moved
    /// `HEAD`, so a running or failed one is not repeated on every read.
    head_refresh: Option<HeadRefresh>,
    file_list_refresh_queued: bool,
    background_file_refresh: bool,
    mutation_refresh_pending: bool,
    /// A Git mutation of this worktree has been admitted and has not
    /// finished, so the comparison on screen may already be out of date.
    index_mutation_in_flight: bool,
    /// What was last reverted, until the host has said so; see
    /// [`RepositoryRuntime::take_reverted`].
    reverted: Option<String>,
    /// Last comparison stays readable while Git refreshes this file, or
    /// while it is rebuilt in a new presentation.
    stale_diff: Option<RetainedDiff>,
    /// The buffer compared with the newer file on disk, while the reader
    /// decides whether to keep their edits. Shown in the editor's place.
    disk_comparison: Option<DiskComparison>,
    /// Advances whenever comparisons must be built again from the same texts:
    /// a syntax palette, editor font family or whitespace choice change.
    diff_presentation: u64,
    diff_hide_unchanged: bool,
    diff_ignore_whitespace: bool,
    files: FileListState,
    selected: Option<RepositoryFile>,
    document: DocumentState,
    document_watch: Option<FileWatch>,
    document_reading: bool,
    /// When the read under way began to ask its device.
    document_read_began: Option<Instant>,
    /// A save landed since then, so what the read brings may be older than
    /// what the pane shows.
    document_read_outrun: bool,
    /// The device's link is left to others until then, and what ends that.
    document_rests_until: Option<Instant>,
    document_rest: Option<iced::task::Handle>,
    document_reload_pending: bool,
    /// Reads in a row that were dropped because the file changed meanwhile.
    document_discards: u8,
    search_mode: bool,
    /// Accepted caret/selection intent, independent of text version and response epoch.
    completion_intent: u64,
    editor_font: Font,
    editor_font_size: f32,
    find_open: bool,
    /// The find bar's query exactly as the user typed it.
    find_query: String,
    find_options: crate::editor_search::FindOptions,
    find_selection: Option<FindScope>,
    /// Captured scope coordinates belong only to this native buffer revision.
    find_selection_revision: Option<u64>,
    find_selection_candidate: Option<FindScope>,
    find_select_on_finish: bool,
    replace_preserve_case: bool,
    /// Which occurrence of [`RepositoryRuntime::find_query`] is selected, and
    /// how many there are.
    ///
    /// The total is recorded by the search that produced it rather than
    /// recounted where it is displayed: counting means materialising the
    /// whole rope and lowercasing a copy of it, which a redraw must not do
    /// once per frame. It is therefore only true of the query and the buffer
    /// revision it was measured against, and every path that changes either
    /// renews it.
    find_index: usize,
    find_total: usize,
    find_input_focused: bool,
    last_editor_input: EditorInput,
    reload_input: Option<EditorInput>,
    /// Whether the read a Reload keeps its buffer on screen through began
    /// from a buffer the original read attested, so leaving during the
    /// read can still keep that buffer's history.
    kept_read_attested: bool,
    /// Whether a Reload's read has lasted long enough to label the kept
    /// buffer; a fast local read lands before it would flash.
    reading_shown: bool,
    replace_open: bool,
    replace_query: String,
    toolbar_overflow_open: bool,
    /// Whether the buffer holds the keyboard, reached from the keyboard, so
    /// the view says how Tab leaves it.
    keyboard_focus: bool,
    find_matches: text_editor::MatchIndex,
    find_cache: Option<FindKey>,
    find_snapshot: Option<(u64, u64, Arc<text_editor::SearchSnapshot>)>,
    find_active: Option<FindJob>,
    find_replacement: Option<FindReplacementJob>,
    #[cfg(any(test, feature = "test-support"))]
    find_replacement_pause: Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>,
    find_origin: Option<(usize, usize)>,
    /// Whether an empty match exactly at `find_origin` is passed over: after
    /// a Replace, one there is the same spot again, and selecting it would
    /// replace at the same place forever.
    find_origin_past_empty: bool,
    find_error: Option<String>,
    /// One entry per comparison this selection has been asked for.
    ///
    /// A list rather than a map: at most six bases are live at once, and
    /// [`DiffBasis`] is deliberately neither `Ord` nor `Hash` — it owns a ref
    /// name and an object id.
    diffs: Vec<(DiffBasis, DiffState)>,
    working_diff: WorkingDiffRefresh,
    source_surface: SourceSurface,
    markdown_mode: MarkdownMode,
    pending_fragment: Option<String>,
    diff_mode: DiffMode,
    committed_selection: Option<(DiffBasis, Option<PathBuf>)>,
    diff_basis: DiffBasis,
    /// What Last commit, chosen in the header, compared when it was last
    /// named. It follows `HEAD`, where a commit opened from a list does not.
    last_commit: Option<DiffBasis>,
    /// The committed choice just resolved for the next `ApplyDiffBasis`, so
    /// `last_commit` and `committed_selection` only change once it is allowed.
    pending_basis_choice: Option<(CommittedChoice, DiffBasis)>,
    /// The commits Git keeps stashes in that files were opened from here.
    stash_commits: Vec<Oid>,
    /// The committed comparison being resolved, or the reason one could not
    /// be, while that is the whole story of the diff surface.
    basis_resolution: Option<BasisResolution>,
    auto_save: bool,
    auto_close: bool,
    wrap: crate::settings::EditorWrap,
    /// Whether comparisons wrap in this pane, once the reader chose.
    wrap_diff: Option<bool>,
    measuring_wrap: Option<diff_wrap::Measuring>,
    /// Where a first visit put the comparison: at its first change.
    opened_diff_offset: Option<f32>,
    line_height: f32,
    syntax_theme: crate::settings::SyntaxTheme,
    listed_directories: BTreeSet<PathBuf>,
    file_search_generation: u64,
    file_search_cancel: CancellationToken,
    auto_save_pending: Option<(u64, u64)>,
    next_auto_save_ticket: u64,
    /// The open, [`RepositoryAction::OpenFile`] or
    /// [`RepositoryAction::OpenFileFromBrowser`], asked for while the current
    /// file waited only on its save; it runs once that save lands. See
    /// [`Self::save_releases_navigation`]. Kept with the document generation
    /// it was asked over: a document replaced since, such as by a reload or
    /// another worktree, drops it.
    deferred_open: Option<(u64, RepositoryAction)>,
    diff_change: usize,
    diff_scroll_id: widget::Id,
    diff_viewport: ListViewport,
    /// Retained logical position while a reopened comparison has no geometry.
    /// Kept through the first uniform layout until measurement or user scroll.
    pending_diff_anchor: Option<DiffViewportAnchor>,
    /// The editor line Diff was entered from, held until rows that describe
    /// the current buffer place it: a stale working comparison's rows cannot
    /// name that line after edits above it.
    pending_diff_source: Option<SourceLineAnchor>,
    /// A line asked to be shown by a review while the comparison is still
    /// loading, held until its rows arrive.
    pending_reviewed_line: Option<(crate::github::ReviewDiffSide, u64)>,
    /// Where the comparison of this file about to be opened starts.
    opens_at: Option<(PathBuf, DiffStart)>,
    /// Where the comparison on screen starts, until its rows exist.
    pending_start: Option<DiffStart>,
    diff_layout_revision: u64,
    /// How often the heights of its comments were measured to be others.
    annotation_measures: u64,
    /// How often the person scrolled it up or down, counted by
    /// `DiffScrollObserver`.
    diff_scrolls: Cell<u64>,
    review_line_anchor: Option<ReviewLineAnchor>,
    diff_horizontal: f32,
    /// Where the diff scrollable was last seen scrolled, written directly by
    /// `DiffScrollObserver` without emitting per-frame `DiffViewport` messages.
    diff_scroll_seen: Cell<Option<DiffScrollSeen>>,
    /// Latest finite viewport height observed by `Responsive` or `DiffScrollObserver`,
    /// preserved across scroll resets so clamping always uses the real height.
    diff_viewport_height: Cell<f32>,
    /// The files whose lines a review keeps on screen for their discussions.
    discussed_files: DiscussedFiles,
    /// The pull request and file whose lines were on screen for a discussion.
    /// They stay there once it ends.
    kept_lines: Option<(u64, PathBuf)>,
    /// The selection and caret in the comparison's text, which the text itself
    /// changes and draws without a message or a rebuilt view.
    diff_text: std::cell::RefCell<diff_selection::DiffTextState>,
    preview_scroll_id: widget::Id,
    /// Where the rendered preview was last seen scrolled, written directly by
    /// the scroll tracker without emitting a message on every scroll step.
    preview_scroll_seen: Cell<Option<f32>>,
    /// Whether the user has scrolled the rendered preview via pointer, touch,
    /// or keyboard since the current preview scroll was restored.
    preview_user_scrolled: Cell<bool>,
    /// Restored preview scroll offset waiting for async Mermaid diagrams to
    /// finish laying out before re-applying `scroll_to`.
    pending_preview_scroll: Option<f32>,
    /// Laid-out `(top, height)` in scrollable-content coordinates for each
    /// top-level block in the rendered Markdown preview, updated during layout
    /// so Preview -> Edit switches can align synchronously to the top visible
    /// block's source line (#7819).
    preview_block_bounds: std::cell::RefCell<Vec<(f32, f32)>>,
    /// Find over the comparison, while that is what is on screen.
    diff_find: diff_find::DiffFind,
    /// Find over the rendered preview, while the preview is what Find
    /// searches: the text on screen, not the Markdown behind it.
    preview_find: preview_find::PreviewFind,
    /// What the preview scrolls to once Find has searched it.
    preview_find_reveal: preview_find::Reveal,
    /// The identity the current preview match reports its bounds under.
    preview_find_target: widget::Id,
    /// The sideways scroll of the fence holding the current preview match.
    preview_fence_scroll: widget::Id,
    viewports: FileViewportAnchors,
    retained_viewports: VecDeque<(PathBuf, FileViewportAnchors)>,
    file_histories: FileHistories,
    restored_navigation: Option<crate::model::RepositoryNavigation>,
    pending_editor_navigation: Option<(PathBuf, crate::model::EditorNavigation)>,
    /// A line, and column on it, asked of a file still loading, as
    /// "path:line" in quick open names one. See [`Self::go_to_line_on_open`].
    pending_line: Option<(PathBuf, usize, Option<usize>)>,
    /// A conflicted text file opened from Source Control, waiting to land in
    /// the editor at its first conflict marker once its buffer loads.
    pending_conflict_open: Option<PathBuf>,
    /// A match to show in the file still loading, and whether the reader goes
    /// to it.
    pending_match: Option<(PathBuf, Box<MatchTarget>, bool)>,
    /// The places jumps have left, for going back and forward.
    trail: trail::Trail,
    pending_editor_focus: Option<AsyncIdentity>,
    next_save_ticket: u64,
    next_diff_request: u64,
    /// Identity the application gave the open buffer at the LSP boundary, or
    /// `None` while nothing is open there. Stored rather than derived: only
    /// the application, which owns the manager, can mint one.
    lsp_document: Option<LspDocumentId>,
    language: EditorLanguageState,
    refactors: Refactors,
    /// Protocol notifications this buffer has earned but nobody has performed
    /// yet, oldest first.
    ///
    /// An outbox rather than direct calls, because a widget that reached a
    /// language server would have to own one, and because the ordering of
    /// `didOpen`/`didChange`/`didClose` is exactly what a server cannot
    /// tolerate being wrong. Every buffer mutation appends here, so a mutation
    /// that forgets is a desynchronised server rather than a silent nothing.
    lsp_intents: Vec<LspIntent>,
    /// A recorded `didChange` whose text has not been produced yet.
    ///
    /// Serializing the buffer is work proportional to the document, so a
    /// burst of edits inside one drain window materialises the text once, at
    /// the drain, rather than once per keystroke. Any other intent flushes
    /// this first: a `Close` followed by an `Open` names a different
    /// document, and a change recorded before it can no longer be read off
    /// the buffer afterwards.
    pending_lsp_change: Option<i32>,
    /// The edits behind [`RepositoryRuntime::pending_lsp_change`], in the
    /// order they were applied, for incremental synchronisation.
    ///
    /// Empty means "this transition cannot be described as ranges"; the
    /// application must then send the whole document, which is what
    /// [`LspIntent::Change`] carries regardless.
    lsp_edits: Vec<LspTextEdit>,
    /// Whether [`RepositoryRuntime::lsp_edits`] still describes the whole
    /// transition. One edit this runtime cannot express as a range makes the
    /// batch unusable until the next drain.
    lsp_edits_exact: bool,
    /// Buffer edits accumulated since the last [`RepositoryRuntime::take_buffer_edits`]
    /// drain, independent of whether a language server document is attached.
    buffer_edits: BufferEdits,
    markdown_debounce: MarkdownDebounce,
    /// Languages the reader chose for buffers their names do not type, by
    /// the source's path under its worktree, since a reused file pane can
    /// move to another worktree that has a file of the same name. Kept here
    /// rather than on the buffer so the choice outlives a reload or
    /// reopening the file, and a shell can keep it across sessions.
    language_choices: BTreeMap<PathBuf, DocumentLanguage>,
}

/// Owned, renderer-free projection of the active repository source surface.
///
/// The contextual inspector is rebuilt independently from the repository card
/// widget tree, so it consumes a snapshot rather than reaching into editor state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositoryInspectorContext {
    pub file_list: &'static str,
    pub file_count: Option<usize>,
    pub file_error: Option<String>,
    pub selected_path: Option<PathBuf>,
    pub selected_status: Option<String>,
    pub selected_changed: bool,
    pub has_staged: bool,
    pub has_unstaged: bool,
    pub surface: &'static str,
    pub document: &'static str,
    pub document_error: Option<String>,
    pub conflict: bool,
    pub markdown_mode: Option<&'static str>,
    pub diff_basis: Option<&'static str>,
    pub diff_mode: Option<&'static str>,
    pub diff_state: Option<&'static str>,
    pub diff_error: Option<String>,
    pub diff_additions: Option<u32>,
    pub diff_deletions: Option<u32>,
    pub diff_change: Option<(usize, usize)>,
    pub dirty: bool,
    pub saving: bool,
    pub can_save: bool,
    pub can_discard: bool,
    pub can_reload: bool,
    pub can_retry_diff: bool,
    pub can_show_diff: bool,
    pub can_change_diff_layout: bool,
    pub can_select_staged_diff: bool,
    pub can_select_unstaged_diff: bool,
    pub can_back: bool,
}

/// Reads the card's file list off the update thread.
///
/// `deposit` is where a successful read leaves the digest it produced,
/// tagged with the generation that asked for it. It travels in a cell rather
/// than in the action because [`RepositoryAction::FilesLoaded`] is matched by
/// both shells and its shape is not this module's to change; the generation
/// tag stops a superseded read committing its digest over a newer one's,
/// which would leave the card believing a list it never installed.
fn files_task(
    host: FileHost,
    identity: AsyncIdentity,
    directory_only: bool,
    previous: Option<FileInventoryDigest>,
    deposit: Arc<std::sync::Mutex<Option<ListDeposit>>>,
    cancellation: CancellationToken,
) -> Task<RepositoryAction> {
    let worktree = identity.worktree.clone();
    let generation = identity.generation;
    cosmic::task::future(async move {
        let result = tokio::task::spawn_blocking(move || {
            host.list_files(&worktree, directory_only, previous, &cancellation)
        })
        .await
        .map_err(|error| format!("file-list worker failed: {error}"))
        .and_then(|result| result);
        match result {
            Ok(FileListRead::Unchanged) => RepositoryAction::FileListUnchanged { identity },
            Ok(FileListRead::Listed(read, files)) => {
                if let Some((digest, head)) = read {
                    *deposit
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(ListDeposit {
                        generation,
                        digest,
                        head,
                    });
                }
                RepositoryAction::FilesLoaded {
                    identity,
                    result: Ok(files),
                }
            }
            Err(error) => RepositoryAction::FilesLoaded {
                identity,
                result: Err(error),
            },
        }
    })
}

/// How a PDF page's colors should be adapted for `theme`.
///
/// A document is authored on white paper. Reading that on a dark shell at
/// night is what the inverted tone exists for, so the default follows the
/// theme rather than making the reader ask for it every time, and the page's
/// paper is the theme's own raised surface so a document reads as a sheet
/// lying on the shell rather than a hole cut out of it.
///
/// The theme is a parameter rather than read from the global here, because a
/// shell theme change has to re-render the open page with the theme it is
/// changing to, which the application knows before the global is updated.
pub(crate) fn pdf_tone(theme: &cosmic::Theme) -> crate::editor::PdfTone {
    if theme.theme_type.is_dark() {
        pdf_tone_inverted(theme)
    } else {
        crate::editor::PdfTone::Original
    }
}

/// The inverted tone for `theme`.
///
/// Separate because the toolbar's toggle asks for it directly: the reader who
/// presses it has decided they want the page adapted whatever the shell is.
pub(crate) fn pdf_tone_inverted(theme: &cosmic::Theme) -> crate::editor::PdfTone {
    let paper = theme.current_container().component.base;
    crate::editor::PdfTone::Inverted {
        paper: [
            (paper.red * 255.0).round() as u8,
            (paper.green * 255.0).round() as u8,
            (paper.blue * 255.0).round() as u8,
        ],
    }
}

/// A hairline around a rendered document page.
fn page_edge(theme: &cosmic::Theme) -> cosmic::widget::container::Style {
    cosmic::widget::container::Style {
        border: iced::Border {
            color: crate::design::rule(theme),
            width: crate::design::BORDER_WIDTH,
            radius: 0.0.into(),
        },
        ..Default::default()
    }
}

/// Reads the file, rendering a document's first page with `tone`.
fn file_task(
    host: FileHost,
    identity: AsyncIdentity,
    tone: crate::editor::PdfTone,
    original: Option<Arc<crate::fs_safety::Root>>,
    retained_source: Option<PathBuf>,
    watch: Option<FileWatch>,
    background: bool,
) -> Task<RepositoryAction> {
    let worktree = identity.worktree.clone();
    let path = identity.path.clone();
    cosmic::task::future(async move {
        let result = tokio::task::spawn_blocking(move || {
            let edited = retained_source.clone();
            let mut targets = vec![WatchTarget::File(worktree.join(&path))];
            // A dangling link read names the refused link, so it cannot
            // rediscover its old target. Keep watching the retained buffer's
            // source for recreation, including across a failed Reload.
            if let Some(source) = retained_source
                && let source = WatchTarget::File(worktree.join(source))
                && !targets.contains(&source)
            {
                targets.push(source);
            }
            if let Some(watch) = &watch {
                watch.arm(targets.clone());
            }
            // A symlink can be retargeted while its source is discovered.
            // Accept only a read whose actual source was already watched.
            for _ in 0..4 {
                let revision = watch.as_ref().map(FileWatch::revision);
                let mut result =
                    host.read(&worktree, &path, tone, original.clone(), edited.as_deref());
                if let (Some(watch), Ok(read)) = (&watch, &result)
                    && let Some(source) = read.source()
                    && let source = WatchTarget::File(worktree.join(source))
                    && !targets.contains(&source)
                {
                    targets.push(source);
                    watch.arm(targets.clone());
                    continue;
                }
                if let Ok(read) = &mut result {
                    read.watch_revision = revision;
                    if read.may_be_markdown() {
                        // The editor builds its Markdown highlighter on the
                        // UI thread, where loading the grammar would stall a
                        // frame. Load it here; the shared cache keeps it
                        // long enough for the highlighter, or a buffer whose
                        // content decides, to join it.
                        drop(crate::diff_view::syntax_lease());
                    }
                }
                return result;
            }
            Err(FileIoError::Io(
                "The file's link target keeps changing; retry opening the file".into(),
            ))
        })
        .await
        .map_err(|error| FileIoError::Io(format!("file worker failed: {error}")))
        .and_then(|result| result)
        .map(Box::new);
        if background {
            RepositoryAction::DocumentReloaded { identity, result }
        } else {
            RepositoryAction::FileLoadedAt { identity, result }
        }
    })
}

/// Rasterizes one page in a child process.
///
/// A page is tens of milliseconds of CPU at reading resolution and a complex
/// one is considerably more, so it never runs on the thread that has to draw
/// the next frame; and because a damaged document can take its renderer down
/// with it, the renderer is not this process.
fn pdf_page_task(
    card: CardId,
    path: PathBuf,
    view: PdfView,
    request: u64,
) -> Task<RepositoryAction> {
    cosmic::task::future(async move {
        let result = tokio::task::spawn_blocking(move || {
            crate::editor::render_document_page(&path, view.page, view.tone, view.zoom)
        })
        .await
        .unwrap_or_else(|error| Err(format!("page worker failed: {error}")));
        RepositoryAction::PdfPageRendered {
            card,
            request,
            result,
        }
    })
}

/// How long a comparison waits for its colours before it is shown plain.
const DIFF_COLOR_GRACE: Duration = Duration::from_millis(100);

#[allow(clippy::too_many_arguments)]
fn diff_task(
    host: FileHost,
    git: Arc<dyn crate::repository::PullRequestGit>,
    identity: AsyncIdentity,
    basis: DiffBasis,
    request: u64,
    old_path: Option<PathBuf>,
    pathspec: PathBuf,
    syntax_theme: crate::settings::SyntaxTheme,
    font: Font,
    ignore_whitespace: bool,
    plain_first: bool,
    cancellation: CancellationToken,
) -> Task<RepositoryAction> {
    use cosmic::iced::futures::{SinkExt, channel::mpsc};
    cosmic::task::stream(cosmic::iced::stream::channel(
        1,
        async move |mut output: mpsc::Sender<RepositoryAction>| {
            let worktree = identity.worktree.clone();
            let requested = basis.clone();
            let path = pathspec.clone();
            let replaced = cancellation.clone();
            let plain = tokio::task::spawn_blocking(move || {
                match host.diff(
                    git.as_ref(),
                    &worktree,
                    &pathspec,
                    &requested,
                    old_path.as_deref(),
                    &cancellation,
                ) {
                    Ok(content) => RenderedDiff::plain(
                        content,
                        syntax_theme,
                        font,
                        ignore_whitespace,
                        &cancellation,
                    ),
                    Err(error) => RenderedDiff::Error(error),
                }
            })
            .await
            .unwrap_or_else(|error| RenderedDiff::Error(format!("diff worker failed: {error}")));
            let loaded = |content| RepositoryAction::DiffLoaded {
                identity: identity.clone(),
                basis: basis.clone(),
                request,
                content: Box::new(content),
            };
            if !matches!(plain, RenderedDiff::Text { .. }) {
                let _ = output.send(loaded(plain)).await;
                return;
            }
            let unwanted = if plain_first {
                CancellationToken::new()
            } else {
                replaced
            };
            let mut coloring = tokio::task::spawn_blocking({
                let (plain, unwanted) = (plain.clone(), unwanted.clone());
                move || plain.colored(&path, font, &unwanted)
            });
            // An ordinary file is coloured before anyone could see it plain.
            let colored = if plain_first {
                tokio::time::timeout(DIFF_COLOR_GRACE, &mut coloring).await
            } else {
                Ok((&mut coloring).await)
            };
            if let Ok(colored) = colored {
                let content = colored.ok().flatten().unwrap_or(plain);
                let _ = output.send(loaded(content)).await;
                return;
            }
            let plain = plain.awaiting_colors(request, unwanted);
            if output.send(loaded(plain)).await.is_err() {
                return;
            }
            let content = coloring.await.ok().flatten().map(Box::new);
            let _ = output
                .send(RepositoryAction::DiffColored {
                    identity,
                    basis,
                    request,
                    content,
                })
                .await;
        },
    ))
}

fn basis_task(
    host: FileHost,
    identity: AsyncIdentity,
    choice: CommittedChoice,
) -> Task<RepositoryAction> {
    let worktree = identity.worktree.clone();
    cosmic::task::future(async move {
        let result = tokio::task::spawn_blocking(move || host.resolve_basis(&worktree, choice))
            .await
            .unwrap_or_else(|error| Err(format!("basis worker failed: {error}")));
        RepositoryAction::DiffBasisResolved {
            identity,
            choice,
            result,
        }
    })
}

/// Names the comparison a committed choice stands for.
///
/// Both halves come from Git rather than from a guess: the branch base is the
/// remote's own symbolic `HEAD`, and the commit's parent is the commit's own
/// first parent — `None` for a root commit, which the service compares against
/// the empty tree.
fn resolve_basis(worktree: &Path, choice: CommittedChoice) -> Result<ResolvedBasis, String> {
    let service = RepositoryService::system("git");
    let cancellation = CancellationToken::new();
    match choice {
        CommittedChoice::Branch => {
            // A merge base is taken against `HEAD`, so an unborn branch has
            // nothing to compare here either. Without this the base ref
            // resolves, `MergeBaseToHead` is installed, and the comparison
            // dies in Git with "Not a valid object name HEAD".
            if service
                .resolve_head(worktree, &cancellation)
                .map_err(|error| error.to_string())?
                .is_none()
            {
                return Ok(ResolvedBasis::NoCommit);
            }
            let snapshot = service
                .snapshot_with_options(
                    worktree,
                    crate::repository::SnapshotOptions {
                        untracked_changes: false,
                        untracked_files: false,
                    },
                    &cancellation,
                )
                .map_err(|error| error.to_string())?;
            Ok(match snapshot.comparison_base() {
                Some(base_ref) => return resolved_branch_basis(worktree, base_ref.clone()),
                None => ResolvedBasis::NeedsBase {
                    candidates: base_candidates(&snapshot),
                },
            })
        }
        CommittedChoice::LastCommit => service
            .last_commit(worktree, None, &cancellation)
            .map(|commit| last_commit(commit.as_ref()))
            .map_err(|error| error.to_string()),
    }
}

/// The latest commits `revision` reaches, or with `path` those of them that
/// changed it, newest first.
fn read_history(
    worktree: &Path,
    revision: HistoryRevision,
    path: Option<RepoPath>,
    cancellation: &CancellationToken,
) -> Result<Vec<CommitSummary>, String> {
    RepositoryService::system("git")
        .history(
            &HistoryRequest {
                worktree: worktree.to_path_buf(),
                revision,
                page: 0,
                path,
            },
            cancellation,
        )
        .map_err(|error| error.to_string())
}

/// Whether the repository still has the commit `oid`: a range names none that
/// is missing.
fn has_commit(
    worktree: &Path,
    oid: &Oid,
    cancellation: &CancellationToken,
) -> Result<bool, String> {
    let commit = HistoryRevision::Object { oid: oid.clone() };
    RepositoryService::system("git")
        .work_range(worktree, &commit, &commit, cancellation)
        .map(|range| range.is_some())
        .map_err(|error| error.to_string())
}

/// Whether `HEAD` reaches the commit `oid`, `None` for one the repository
/// doesn't have.
fn in_history(
    worktree: &Path,
    oid: &Oid,
    cancellation: &CancellationToken,
) -> Result<Option<bool>, String> {
    RepositoryService::system("git")
        .in_history(worktree, oid, cancellation)
        .map_err(|error| error.to_string())
}

/// `commit` against its first parent, which is what it was written against.
fn commit_basis(commit: &CommitSummary) -> DiffBasis {
    DiffBasis::CommitToParent {
        oid: commit.oid.clone(),
        parent: commit.parents.first().cloned(),
    }
}

/// What the last commit changed, if there is one.
fn last_commit(commit: Option<&CommitSummary>) -> ResolvedBasis {
    commit.map_or(ResolvedBasis::NoCommit, |commit| {
        ResolvedBasis::Ready(commit_basis(commit))
    })
}

/// How many commits a followed one may have become are compared with it.
const MAX_REWRITES: usize = 8;

/// Looks for the change on screen in `HEAD`'s history, and a commit's in the
/// worktree too.
struct ChangeSearch {
    host: FileHost,
    git: Arc<dyn crate::repository::PullRequestGit>,
    worktree: PathBuf,
    path: PathBuf,
    old_path: Option<PathBuf>,
    shown: Arc<DiffModel>,
    /// The commit the change was last seen in.
    commit: Option<Oid>,
    /// What the rows compare.
    basis: DiffBasis,
    cancellation: CancellationToken,
}

impl ChangeSearch {
    /// The commit the change was in, if `HEAD`'s history has it, or what an
    /// amend or a rebase made of it, which keeps its author and the time it was
    /// written. Otherwise the last commit that changed the file, if it holds
    /// the change, or what is staged or unstaged, if that is the file as the
    /// commit left it: any other edit is not this change. A discarded change is
    /// in no commit, and neither is one another branch doesn't have.
    fn run(&self) -> Result<ResolvedBasis, String> {
        let committed = self.basis.is_immutable();
        // `None` for a device from before the question, or a pruned commit:
        // the pages below tell.
        let in_history = match &self.commit {
            Some(oid) => self
                .host
                .in_history(&self.worktree, oid, &self.cancellation)?,
            None => None,
        };
        if committed && in_history == Some(true) {
            return Ok(ResolvedBasis::Ready(self.basis.clone()));
        }
        let commits = if self.commit.is_some() {
            self.commits_of(HistoryRevision::Head)?
        } else {
            // Git walks on through all of history to fill a page.
            self.host
                .last_commit_of(&self.worktree, &self.path, &self.cancellation)?
                .into_iter()
                .collect()
        };
        let mut rewrites = Vec::<&CommitSummary>::new();
        if let Some(oid) = &self.commit {
            if let Some(commit) = commits.iter().find(|commit| commit.oid == *oid) {
                return Ok(ResolvedBasis::Ready(commit_basis(commit)));
            }
            let before = match self.commits_of(HistoryRevision::Object { oid: oid.clone() }) {
                // Git has pruned the commit, as it may one that no history
                // has. Only the text can tell where the change is.
                Err(_)
                    if in_history.is_none()
                        && !self
                            .host
                            .has_commit(&self.worktree, oid, &self.cancellation)? =>
                {
                    Vec::new()
                }
                before => before?,
            };
            if let Some(commit) = before.iter().find(|commit| commit.oid == *oid) {
                if in_history.unwrap_or_else(|| may_be_past(&commits, commit)) {
                    return Ok(ResolvedBasis::Ready(commit_basis(commit)));
                }
                rewrites.extend(commits.iter().filter(|candidate| {
                    candidate.author == commit.author && !before.contains(candidate)
                }));
                let mut namesakes = rewrites
                    .iter()
                    .filter(|candidate| candidate.subject == commit.subject);
                if let (Some(rewrite), None) = (namesakes.next(), namesakes.next()) {
                    return Ok(ResolvedBasis::Ready(commit_basis(rewrite)));
                }
            }
        }
        // The rows, and the open buffer, can be a moment behind the disk.
        let working = self.compare(&DiffBasis::IndexToWorktree, None)?;
        let on_disk = match &working {
            DiffContent::Comparison { new: side, .. }
            | DiffContent::Unmerged { worktree: side, .. } => side.text(),
        };
        // Commits can share an author and a second without sharing a change.
        for rewrite in rewrites.into_iter().take(MAX_REWRITES) {
            if self.is_in(rewrite, on_disk)? {
                return Ok(ResolvedBasis::Ready(commit_basis(rewrite)));
            }
        }
        // What is on disk now says nothing of a change committed before.
        let current = on_disk.filter(|_| !committed);
        if let Some(last) = commits.first()
            && self.is_in(last, current)?
        {
            return Ok(ResolvedBasis::Ready(commit_basis(last)));
        }
        if committed && let DiffContent::Comparison { old, new, .. } = &working {
            let [_, after] = self.shown_texts();
            if has_text(old, after) {
                return Ok(ResolvedBasis::Ready(DiffBasis::HeadToIndex));
            }
            if has_text(new, after) {
                return Ok(ResolvedBasis::Ready(DiffBasis::IndexToWorktree));
            }
        }
        Ok(ResolvedBasis::NoCommit)
    }

    /// Whether `commit` left the file as shown, or took it from what the rows
    /// start from to its `current` text.
    fn is_in(&self, commit: &CommitSummary, current: Option<&str>) -> Result<bool, String> {
        let content = self.compare(&commit_basis(commit), self.old_path.as_deref())?;
        let [before, after] = self.shown_texts();
        Ok(matches!(
            &content,
            DiffContent::Comparison { old, new, .. }
                if old != new
                    && (has_text(new, after)
                        || current.is_some() && has_text(old, before) && has_text(new, current))
        ))
    }

    fn commits_of(&self, revision: HistoryRevision) -> Result<Vec<CommitSummary>, String> {
        self.host
            .commits_of(&self.worktree, revision, &self.path, &self.cancellation)
    }

    fn compare(&self, basis: &DiffBasis, old_path: Option<&Path>) -> Result<DiffContent, String> {
        self.host.diff(
            self.git.as_ref(),
            &self.worktree,
            &self.path,
            basis,
            old_path,
            &self.cancellation,
        )
    }

    /// What the rows compare, `None` for a side without the file.
    fn shown_texts(&self) -> [Option<&str>; 2] {
        let shown = &self.shown;
        [
            (!shown.absent[0]).then_some(&*shown.before),
            (!shown.absent[1]).then_some(&*shown.after),
        ]
    }
}

/// Whether `side` is `text`, or without the file for `None`. Git may store other
/// line endings than the worktree has.
fn has_text(side: &DiffSide, text: Option<&str>) -> bool {
    match (side, text) {
        (DiffSide::Text { text: side, .. }, Some(text)) => side.lines().eq(text.lines()),
        (DiffSide::Absent, None) => true,
        _ => false,
    }
}

/// Whether `commit`, which isn't in `page`, may be in the history after it: the
/// page is full, and the commit is no newer than its last one.
fn may_be_past(page: &[CommitSummary], commit: &CommitSummary) -> bool {
    page.len() >= HISTORY_PAGE_SIZE as usize
        && page
            .last()
            .is_some_and(|oldest| commit.committer.timestamp <= oldest.committer.timestamp)
}

fn resolved_branch_basis(
    worktree: &Path,
    base_ref: ValidatedRefName,
) -> Result<ResolvedBasis, String> {
    let (head, merge_base, _) = RepositoryService::system("git")
        .resolve_branch_range(worktree, &base_ref, &CancellationToken::new())
        .map_err(|error| error.to_string())?;
    Ok(ResolvedBasis::Ready(DiffBasis::MergeBaseToHead {
        base_ref,
        head,
        merge_base,
    }))
}

/// The refs a branch comparison could take its merge base from, offered when
/// no default resolves.
///
/// Remote-tracking branches first, because a review base is normally one, and
/// the checked-out branch is left out: its merge base with `HEAD` is `HEAD`.
fn base_candidates(snapshot: &RepositorySnapshot) -> Vec<ValidatedRefName> {
    snapshot
        .remote_refs
        .iter()
        .map(|record| record.name.clone())
        .chain(
            snapshot
                .local_refs
                .iter()
                .filter(|record| !record.head)
                .map(|record| record.name.clone()),
        )
        .collect()
}

/// Lists one directory without following symlinked directories or walking
/// descendants. Folder trees start collapsed, so a recursive walk would spend
/// the first paint of `Documents/unorganized` enumerating files the panel
/// will not show. Children are listed when the folder is expanded.
pub fn load_directory_files(directory: &Path) -> Result<Vec<RepositoryFile>, String> {
    load_directory_listing(directory, Path::new(""))
}
/// What a folder search found and how much of the tree it searched.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FileMatches {
    pub files: Vec<RepositoryFile>,
    /// Matches found beyond `files`, among the folders the search reached.
    /// A count of what was found, never an estimate of what was not.
    pub hidden: usize,
    pub coverage: SearchCoverage,
}

impl From<names::Names> for FileMatches {
    fn from(found: names::Names) -> Self {
        Self {
            files: found
                .paths
                .into_iter()
                .map(|path| RepositoryFile {
                    path,
                    ..RepositoryFile::default()
                })
                .collect(),
            hidden: found.hidden,
            coverage: found.coverage,
        }
    }
}

impl FileMatches {
    /// A plain folder listing, which has no matches to count or bound.
    pub fn listing(files: Vec<RepositoryFile>) -> Self {
        Self {
            files,
            ..Self::default()
        }
    }
}

/// Searches a folder tree that `list` reads one folder at a time, as
/// [`load_directory_listing`] reads one beneath its root: a device's folder,
/// listed by its daemon. `list` answers `Ok(None)` for a folder it could not
/// read, which is skipped, and an error for a failure that leaves the rest
/// of the walk meaningless, such as a lost connection, which fails the
/// search rather than presenting what it found so far as every match. The
/// walk stops after `max_folders` folders, each of which costs a request.
/// Returns the first matches, how many more it found, and whether it stopped
/// before searching every folder.
pub fn search_listed_files(
    query: &str,
    token: &CancellationToken,
    max_folders: usize,
    list: impl FnMut(&Path) -> Result<Option<Vec<RepositoryFile>>, String>,
) -> Result<FileMatches, String> {
    search_listing(query, token, max_folders, list)
}

/// Lists expanded ignored folders without allowing one failed read to hide
/// the worktree. Failed folders are retried only after an explicit user action.
pub fn expand_ignored_directories(
    root: &Path,
    files: &mut WorkingFiles,
    expanded: &[RepoPath],
    previous_errors: &BTreeMap<RepoPath, String>,
    cancellation: &CancellationToken,
) -> Result<(), String> {
    expand_listed_ignored_directories(files, expanded, previous_errors, cancellation, |path| {
        load_directory_listing(root, path)
    })
}

/// [`expand_ignored_directories`] for a checkout whose folders `list` reads
/// one at a time, as [`load_directory_listing`] reads one beneath its root:
/// a device's checkout, listed by its daemon.
pub fn expand_listed_ignored_directories(
    files: &mut WorkingFiles,
    expanded: &[RepoPath],
    previous_errors: &BTreeMap<RepoPath, String>,
    cancellation: &CancellationToken,
    mut list: impl FnMut(&Path) -> Result<Vec<RepositoryFile>, String>,
) -> Result<(), String> {
    for path in expanded {
        if !files
            .ignored_directories
            .iter()
            .any(|directory| path.as_path().starts_with(directory.as_path()))
        {
            continue;
        }
        if cancellation.is_cancelled() {
            return Err("file listing cancelled".into());
        }
        if let Some(error) = previous_errors.get(path) {
            files
                .ignored_directory_errors
                .insert(path.clone(), error.clone());
            continue;
        }
        match list(path.as_path()) {
            Ok(entries) => {
                for entry in entries {
                    let Ok(path) = RepoPath::parse(&entry.path) else {
                        continue;
                    };
                    if entry.directory {
                        files.ignored_directories.push(path);
                    } else {
                        files.ignored.push(path);
                    }
                }
            }
            Err(error) => {
                files.ignored_directory_errors.insert(path.clone(), error);
            }
        }
    }
    Ok(())
}

pub fn load_directory_listing(root: &Path, relative: &Path) -> Result<Vec<RepositoryFile>, String> {
    const LIMIT: usize = 20_000;
    // The folder may itself be the user's link, such as `~/.gemini` into a
    // dotfiles checkout. List the directory it names, as opening it would;
    // links among its entries are still listed rather than followed.
    let root = std::fs::canonicalize(root).map_err(|error| error.to_string())?;
    let handle_root = crate::fs_safety::Root::open(&root).map_err(|error| error.to_string())?;
    crate::editor::retained_save::interrupted::finish(&handle_root, relative);
    let (names, more) = crate::fs_safety::first_entries_beneath(&handle_root, relative, LIMIT)
        .map_err(|error| error.to_string())?;
    if more {
        return Err("This folder has more than 20,000 entries; open a narrower folder.".into());
    }
    let mut files = Vec::new();
    for name in names {
        if name == ".git" {
            continue;
        }
        let path = if relative.as_os_str().is_empty() {
            PathBuf::from(&name)
        } else {
            relative.join(&name)
        };
        if crate::repository::RepoPath::parse(&path).is_err() {
            continue;
        }
        let metadata = crate::fs_safety::metadata_beneath(&handle_root, &path)
            .map_err(|error| error.to_string())?;
        files.push(RepositoryFile {
            path,
            directory: metadata.is_dir(),
            ..RepositoryFile::default()
        });
    }
    files.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(files)
}

/// Files beneath `root` on this computer whose paths contain `query`, as a
/// folder project's filter finds them; see [`FileMatches`].
pub fn search_directory_files(
    root: &Path,
    query: &str,
    token: &CancellationToken,
) -> Result<FileMatches, String> {
    let (global, _) = ignore::gitignore::Gitignore::global();
    search_directory_files_with_global(root, query, token, &global, MAX_FILE_SEARCH_VISITS)
}

fn search_directory_files_with_global(
    root: &Path,
    query: &str,
    token: &CancellationToken,
    global: &ignore::gitignore::Gitignore,
    max_visits: usize,
) -> Result<FileMatches, String> {
    names::search(
        root,
        query,
        crate::sidebar::MAX_VISIBLE_FILE_ROWS,
        token,
        global,
        max_visits,
    )
    .map(FileMatches::from)
}

fn search_listing(
    query: &str,
    token: &CancellationToken,
    max_folders: usize,
    list: impl FnMut(&Path) -> Result<Option<Vec<RepositoryFile>>, String>,
) -> Result<FileMatches, String> {
    let needle = query.trim().to_ascii_lowercase();
    let mut found = FileMatches::default();
    if needle.is_empty() {
        return Ok(found);
    }
    found.coverage = walk_listing(token, max_folders, list, |entry| {
        let haystack = entry.path.to_string_lossy().to_ascii_lowercase();
        if !haystack.contains(&needle) {
            return;
        }
        if found.files.len() < crate::sidebar::MAX_VISIBLE_FILE_ROWS {
            found.files.push(entry);
        } else {
            found.hidden += 1;
        }
    })?;
    found
        .files
        .sort_by(|left, right| left.path.cmp(&right.path));
    Ok(found)
}

/// Every non-ignored file beneath `root` on this computer, breadth first, for
/// quick open to rank as the reader types. Honors `.ignore`, `.gitignore` and
/// global Git excludes even when `root` is not a Git repository; the walk
/// stops at the same kept-entry bound a folder search does, and
/// [`FileMatches::coverage`] says when it did.
pub fn walk_directory_files(root: &Path, token: &CancellationToken) -> Result<FileMatches, String> {
    let (global, _) = ignore::gitignore::Gitignore::global();
    walk_directory_files_with_global(root, token, &global, MAX_FILE_SEARCH_VISITS)
}

fn walk_directory_files_with_global(
    root: &Path,
    token: &CancellationToken,
    global: &ignore::gitignore::Gitignore,
    max_visits: usize,
) -> Result<FileMatches, String> {
    let mut found = FileMatches::default();
    found.coverage = names::walk(root, token, global, max_visits, |path| {
        found.files.push(RepositoryFile {
            path,
            ..RepositoryFile::default()
        });
    })?;
    Ok(found)
}

/// Walks a folder tree that `list` reads one folder at a time, handing each
/// file to `file`, until it has looked at [`MAX_FILE_SEARCH_VISITS`] entries,
/// listed `max_folders` folders, or `token` is cancelled.
fn walk_listing(
    token: &CancellationToken,
    max_folders: usize,
    mut list: impl FnMut(&Path) -> Result<Option<Vec<RepositoryFile>>, String>,
    mut file: impl FnMut(RepositoryFile),
) -> Result<SearchCoverage, String> {
    let mut coverage = SearchCoverage::default();
    let mut queue = VecDeque::from([PathBuf::new()]);
    let mut visited = 0usize;
    let mut folders = 0usize;
    'walk: while let Some(directory) = queue.pop_front() {
        if token.is_cancelled() {
            break;
        }
        if folders == max_folders {
            coverage.stopped = Some(SearchStop::Folders(max_folders));
            break;
        }
        folders += 1;
        let Some(entries) = list(&directory)? else {
            coverage.skipped_folders = true;
            continue;
        };
        for entry in entries {
            visited += 1;
            if visited > MAX_FILE_SEARCH_VISITS {
                coverage.stopped = Some(SearchStop::Entries(MAX_FILE_SEARCH_VISITS));
                break 'walk;
            }
            if entry.directory {
                queue.push_back(entry.path);
            } else {
                file(entry);
            }
        }
    }
    Ok(coverage)
}

/// What one file-list read produced.
enum FileListRead {
    /// Git's raw output is byte-for-byte what the card already digested, so
    /// there is nothing to rebuild and nothing to repaint.
    Unchanged,
    /// A fresh list, with the digest of the read behind it and the commit
    /// `HEAD` named then. Folder tabs carry neither: they list one level and
    /// are merged into the tree.
    Listed(
        Option<(FileInventoryDigest, Option<String>)>,
        Vec<RepositoryFile>,
    ),
}

/// What a file-list read leaves for the card to commit once it installs the
/// list, tagged with the generation that asked for it.
#[derive(Debug, Clone)]
struct ListDeposit {
    generation: u64,
    digest: FileInventoryDigest,
    head: Option<String>,
}

/// Reads the repository's file list through [`RepositoryService`], reporting
/// [`FileListRead::Unchanged`] when Git's raw output is byte-for-byte what
/// `previous` digested, so an idle card's ten-second refresh tick costs two
/// bounded Git reads and a hash rather than a rebuilt list and a repaint.
fn read_repository_files(
    worktree: &Path,
    previous: Option<FileInventoryDigest>,
    cancellation: &CancellationToken,
) -> Result<FileListRead, String> {
    RepositoryService::system("git")
        .file_inventory(worktree, previous, cancellation)
        .map_err(|error| {
            let detail = match error {
                RepositoryError::Process(failure)
                    if failure.kind == ProcessFailureKind::OutputLimit =>
                {
                    format!(
                        "the list is larger than {} MiB",
                        MAX_FILE_INVENTORY_OUTPUT_BYTES / (1024 * 1024)
                    )
                }
                // Git's own `fatal:` line, rather than an exit status.
                RepositoryError::Process(failure) => failure.reported_detail(),
                error => error.to_string(),
            };
            format!("Git failed while listing repository files: {detail}")
        })
        .map(file_list_read)
}

/// The pane's file list from a checkout's file inventory.
fn file_list_read(read: FileInventoryRead) -> FileListRead {
    match read {
        FileInventoryRead::Unchanged => FileListRead::Unchanged,
        FileInventoryRead::Changed(inventory) => FileListRead::Listed(
            Some((inventory.digest, head_oid(&inventory.status.head))),
            repository_files(&inventory.files, &inventory.status),
        ),
    }
}

/// One attempt at naming a comparison again for a moved `HEAD`.
#[derive(Debug, Clone)]
struct HeadRefresh {
    head: String,
    basis: DiffBasis,
    running: bool,
}

/// Whether the selected file's row says something changed since it was
/// read. An index object the selection never recorded, as after a save
/// marked it modified, is no news: saving the worktree leaves the index as
/// it was.
fn status_moved(listed: &RepositoryFile, selected: &RepositoryFile) -> bool {
    if selected.index_oid.is_none() {
        return RepositoryFile {
            index_oid: None,
            ..listed.clone()
        } != *selected;
    }
    listed != selected
}

/// The commit `HEAD` names, if the branch has one.
fn head_oid(head: &crate::repository::HeadState) -> Option<String> {
    match head {
        crate::repository::HeadState::Branch { oid, .. }
        | crate::repository::HeadState::Detached { oid } => Some(oid.clone()),
        crate::repository::HeadState::Unborn { .. } | crate::repository::HeadState::Unknown => None,
    }
}

/// One path's porcelain status, gathered from its per-area entries.
#[derive(Debug, Default)]
struct FileStatus {
    staged: Option<u8>,
    unstaged: Option<u8>,
    staged_old_path: Option<OldPath>,
    unstaged_old_path: Option<OldPath>,
    index_oid: Option<String>,
    conflicted: bool,
}

impl FileStatus {
    /// The two-letter `XY` code the card shows, `??` for an untracked file.
    fn display_code(&self) -> String {
        match (self.staged, self.unstaged) {
            (None, Some(b'?')) => "??".into(),
            (staged, unstaged) => [staged.unwrap_or(b' '), unstaged.unwrap_or(b' ')]
                .map(char::from)
                .into_iter()
                .collect(),
        }
    }
}

/// The card's rows: every indexed and untracked file, plus status-only paths
/// such as staged deletions, in path order.
fn repository_files(files: &WorkingFiles, status: &StatusSnapshot) -> Vec<RepositoryFile> {
    let mut statuses = HashMap::<&Path, FileStatus>::new();
    for entry in &status.entries {
        let status = statuses.entry(entry.path.as_path()).or_default();
        if entry.index_oid.is_some() {
            status.index_oid.clone_from(&entry.index_oid);
        }
        match entry.area {
            ChangeArea::Staged => {
                status.staged = Some(entry.kind.code());
                status.staged_old_path = OldPath::from_changed_path(entry);
            }
            ChangeArea::Unstaged => {
                status.unstaged = Some(entry.kind.code());
                status.unstaged_old_path = OldPath::from_changed_path(entry);
            }
            ChangeArea::Untracked => status.unstaged = Some(b'?'),
            ChangeArea::Conflict => {
                let [staged, unstaged] = entry.conflict.map_or([b'U', b'U'], ConflictKind::code);
                status.staged = Some(staged);
                status.unstaged = Some(unstaged);
                status.conflicted = true;
            }
        }
    }
    let mut paths = files
        .paths
        .iter()
        .map(RepoPath::as_path)
        .collect::<BTreeSet<_>>();
    // A rename source no longer exists under that name, so the destination
    // row stands for it. A copy source is still a file of its own.
    for status in statuses.values() {
        for source in [&status.staged_old_path, &status.unstaged_old_path]
            .into_iter()
            .flatten()
            .filter_map(OldPath::rename_source)
        {
            paths.remove(source);
        }
    }
    paths.extend(statuses.keys().copied());
    paths
        .into_iter()
        .map(|path| {
            let status = statuses.get(path);
            RepositoryFile {
                path: path.to_owned(),
                staged_old_path: status.and_then(|status| status.staged_old_path.clone()),
                unstaged_old_path: status.and_then(|status| status.unstaged_old_path.clone()),
                staged: status.is_some_and(|status| status.staged.is_some()),
                unstaged: status.is_some_and(|status| status.unstaged.is_some()),
                status: status.map(FileStatus::display_code),
                directory: false,
                index_oid: status.and_then(|status| status.index_oid.clone()),
                conflicted: status.is_some_and(|status| status.conflicted),
            }
        })
        .collect()
}

#[cfg(test)]
mod diff_page_tests;
#[cfg(test)]
mod tests;
