//! Native repository-card state, asynchronous file review tasks, and focused UI.

use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    ops::Range,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};

#[path = "editor_widget.rs"]
pub mod text_editor;

mod device_host;
mod diff_layout;
mod document_watch;
mod file_history;
mod file_host;
pub use device_host::{EarlierSaves, SelectedDevice, UnreachableDevice};
pub use file_host::{DeviceFiles, FileHost};
#[cfg(test)]
mod live_tests;
use document_watch::DocumentWatch;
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
        diff_added_source_lines, diff_fold_background, diff_gutter_text, styled_line_spans,
    },
    editor::{
        FileContent, FileIoError, LinkRefusal, LoadedFile, OversizeKind, ReadOnlyReason,
        SaveDurability, SaveOutcome,
        language::{self, DocumentLanguage},
    },
    editor_history::{EditBuffer, EditKind, History, Replay, TextChange},
    lsp::{
        LspCompletionEdit, LspCompletionItem, LspDocumentId, LspPosition, LspRange, LspTextEdit,
    },
    model::{CardId, RepositoryView},
    repository::{
        CancellationToken, ChangeArea, ChangeKind, ChangedPath, ConflictKind, DiffBasis,
        DiffContent, DiffSide, FileInventoryDigest, FileInventoryRead, HistoryRequest,
        HistoryRevision, MAX_DIFF_SIDE_BYTES, MAX_FILE_INVENTORY_OUTPUT_BYTES, ProcessFailureKind,
        RepoPath, RepositoryError, RepositoryService, RepositorySnapshot, StatusSnapshot,
        ValidatedRefName, WorkingFiles,
    },
    ui_controls::{Icon, icon_button},
};

/// What [`RepositoryAction::StageHunk`] asks of Git.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HunkStaging {
    /// The hunk is the whole file: stage or unstage it as a file.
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
}

impl RepositoryFile {
    fn changed(&self) -> bool {
        self.staged || self.unstaged
    }

    /// Whether this comparison has anything to show for this file.
    ///
    /// Only the two working bases are answerable from a file's status: a
    /// committed comparison reads two trees and can differ for a file with no
    /// local change at all, so it is always offered.
    fn has_basis(&self, basis: &DiffBasis) -> bool {
        match basis {
            DiffBasis::HeadToIndex => self.staged,
            DiffBasis::IndexToWorktree => self.unstaged,
            // A pull request comparison is installed by a review surface with
            // a synthetic file, and it must survive every status refresh the
            // way the other immutable bases do.
            DiffBasis::MergeBaseToHead { .. }
            | DiffBasis::CommitToParent { .. }
            | DiffBasis::PullRequest { .. } => true,
        }
    }

    /// The rename or copy source the old side of this comparison must read.
    ///
    /// `git status` reports a rename source per area, which is where both
    /// working bases get theirs. A committed comparison's rename detection
    /// belongs to the range that produced the file list, and the card's list
    /// comes from the working tree, so nothing is invented here.
    fn previous_path(&self, basis: &DiffBasis) -> Option<PathBuf> {
        match basis {
            DiffBasis::HeadToIndex => self.staged_old_path.as_ref(),
            DiffBasis::IndexToWorktree => self.unstaged_old_path.as_ref(),
            DiffBasis::MergeBaseToHead { .. }
            | DiffBasis::CommitToParent { .. }
            | DiffBasis::PullRequest { .. } => None,
        }
        .map(|old| old.path().to_owned())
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
        DiffBasis::PullRequest { .. } => None,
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
    References,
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
    completion_popup: bool,
    selected: usize,
    hover: Arc<[markdown::Item]>,
    hover_source: Option<Box<str>>,
    hover_visible: bool,
    /// The hover's fences, highlighted when it arrived.
    hover_fences: crate::code_fence::Fences,
    hover_at: Option<text_editor::Position>,
}

/// Keep one compact hover response for the reader's next pass over the symbol.
const HOVER_CACHE_BYTES: usize = 8 * 1024;

impl EditorLanguageState {
    fn retire_completions(&mut self, intent: &mut u64) {
        *intent = intent.wrapping_add(1);
        self.completions.clear();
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

#[derive(Debug, Clone)]
pub enum RepositoryAction {
    Review {
        card: CardId,
        action: crate::pull_request_review::Action,
    },
    ReviewLine {
        identity: AsyncIdentity,
        basis: DiffBasis,
        action: Box<crate::pull_request_review::Action>,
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
    EditorAction {
        card: CardId,
        action: text_editor::Action,
    },
    Language {
        card: CardId,
        action: EditorLspAction,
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardOp {
    Cut,
    Copy,
    Paste,
    SelectAll,
}

impl RepositoryAction {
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
            Self::Review { card, .. }
            | Self::RefreshFiles { card }
            | Self::ListDirectory { card, .. }
            | Self::SearchDirectory { card, .. }
            | Self::DirectorySearchLoaded { card, .. }
            | Self::NewTerminal { card }
            | Self::OpenFile { card, .. }
            | Self::OpenFileFromBrowser { card, .. }
            | Self::OpenWorkingDiff { card, .. }
            | Self::OpenCommittedFile { card, .. }
            | Self::SelectBranchBase { card, .. }
            | Self::EditorAction { card, .. }
            | Self::Language { card, .. }
            | Self::Clipboard { card, .. }
            | Self::Save { card, .. }
            | Self::RetryDocumentWatch { card }
            | Self::DocumentChanged { card, .. }
            | Self::Reload { card }
            | Self::KeepBufferVersion { card }
            | Self::CompareWithDisk { card }
            | Self::DiskComparisonViewport { card, .. }
            | Self::DiscardEdits { card }
            | Self::Undo { card }
            | Self::Redo { card }
            | Self::BackToFiles { card }
            | Self::OpenExternal { card, .. }
            | Self::StageSelected { card, .. }
            | Self::StageHunk { card, .. }
            | Self::RevertHunk { card, .. }
            | Self::ApplySourceSurface { card, .. }
            | Self::ApplyMarkdownMode { card, .. }
            | Self::ApplyDiffMode { card, .. }
            | Self::SelectCommittedBasis { card, .. }
            | Self::ApplyDiffBasis { card, .. }
            | Self::RetryDiff { card }
            | Self::DiffViewport { card, .. }
            | Self::PreviousChange { card }
            | Self::NextChange { card }
            | Self::RevealDiffTop { card }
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
            | Self::PreviewFindAnchored { card, .. }
            | Self::FindReplacementLoaded { card, .. }
            | Self::ReplaceQueryChanged { card, .. }
            | Self::ToggleReplace { card }
            | Self::ReplaceMatch { card, .. }
            | Self::ToggleToolbarOverflow { card }
            | Self::CloseToolbarOverflow { card }
            | Self::DismissToolbarOverflow { card, .. }
            | Self::ZoomFont { card, .. }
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
    /// The history revision a reload from disk replaced, and the disk
    /// version it took, while that is still the file's version. Undoing back
    /// to it reverts a change made outside the editor, which autosave must
    /// not write without the reader choosing to.
    reload_undo: Option<(u64, blake3::Hash)>,
    error: Option<String>,
    error_from_document_watch: bool,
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
}

/// Why a save was refused: the file changed after the buffer read it.
const SAVE_CONFLICT: &str = "The file changed on disk after it was opened.";
const DEVICE_SAVE_CONFLICT: &str = "The file changed on the device after it was opened.";

/// A file's contents on disk, newer than the ones its buffer was loaded from.
struct DiskVersion {
    text: String,
    disk_hash: blake3::Hash,
    device_revision: Option<crate::fs_safety::FileRevision>,
    /// The reader undid a reload, rather than the file changing under
    /// their edits.
    undone: bool,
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
    snapshot_source: text_editor::TextSnapshot,
    snapshot: String,
}

impl EditorDocument {
    /// Whether the buffer is written as prose, Markdown or plain text, which
    /// [`crate::settings::EditorWrap::prose`] wraps.
    fn is_prose(&self) -> bool {
        self.markdown || matches!(self.syntax_token().as_str(), "txt" | "text")
    }

    fn durability_warning(&self) -> Option<&str> {
        // Cleanup resolution does not qualify the earlier disk durability.
        // Keep the warning visible until Reload or a successful Save does.
        self.durability_warning.as_deref()
    }
    fn new(
        path: PathBuf,
        source: PathBuf,
        text: String,
        disk_hash: blake3::Hash,
        markdown: bool,
    ) -> Self {
        let content = text_editor::Content::with_text(&text);
        let saved_snapshot = content.text_snapshot();
        // The load inferred a nameless buffer's language from this same text,
        // so it is current until the first edit.
        let language = if language::markdown_by_name(&source).is_some() {
            LanguageSource::Name
        } else {
            LanguageSource::Content { stale: false }
        };
        // The load warmed the grammar for a buffer whose content decides
        // (see `FileRead::may_be_markdown`), and the shared cache keeps it for
        // a while after, so joining it here takes no load.
        let markdown_grammar =
            (language != LanguageSource::Name).then(crate::diff_view::syntax_lease);
        Self {
            path,
            source,
            content,
            saved_snapshot,
            saved_text: text,
            saved_history_revision: 0,
            disk_hash,
            local_history_revision: None,
            device_revision: None,
            device_unconfirmed: Vec::new(),
            markdown,
            language,
            _markdown_grammar: markdown_grammar,
            #[cfg(any(test, feature = "test-support"))]
            inferences: 0,
            // Source editing does not consume the preview AST. Parse only
            // when preview is first mounted, alongside its text snapshot.
            markdown_items: Arc::default(),
            markdown_stale: true,
            fences: crate::code_fence::Fences::default(),
            preview_text: String::new(),
            preview_generation: preview_find::next_generation(),
            diagrams: HashMap::new(),
            diagram_pending: None,
            diagram_cancel: None,
            diagram_dark: cosmic::theme::is_dark(),
            diagram_tone_generation: 0,
            dirty: false,
            revision: 0,
            lsp_version: 1,
            active_save: None,
            conflict: false,
            disk_version: None,
            reload_undo: None,
            error: None,
            error_from_document_watch: false,
            durability_warning: None,
            cleanup_recovery: None,
            history: History::default(),
            #[cfg(any(test, feature = "test-support"))]
            history_time: None,
            editorconfig: crate::editor_indent::EditorConfig::default(),
            detected_indentation: None,
            indentation_read: false,
        }
    }

    fn note_document_watch_error(&mut self, error: String) {
        self.conflict = true;
        // Whatever was read before no longer describes the file.
        self.disk_version = None;
        // An observation must not replace a newer Save failure.
        if self.error.is_none() || self.error_from_document_watch {
            self.error = Some(error);
            self.error_from_document_watch = true;
        }
    }

    fn clear_document_watch_error(&mut self) {
        if self.error_from_document_watch {
            self.conflict = false;
            self.error = None;
            self.error_from_document_watch = false;
        }
        // The file is back to the bytes the buffer was loaded from. An
        // undone reload left those bytes on disk on purpose, and its choice
        // stays open.
        if !self
            .disk_version
            .as_ref()
            .is_some_and(|version| version.undone)
        {
            self.disk_version = None;
        }
    }

    fn disk_revision(&self) -> DiskRevision {
        DiskRevision {
            source: self.source.clone(),
            content_hash: self.disk_hash,
            file_revision: self.local_history_revision.or(self.device_revision),
        }
    }

    /// Undo addresses native lines. Equal saved bytes can split differently
    /// on reopening, for example adjacent LF and CR inserted in separate edits.
    fn history_line_layout(&self) -> blake3::Hash {
        let mut hash = blake3::Hasher::new();
        let count = self.content.line_count();
        for index in 0..count {
            self.content.with_line(index, |text, ending| {
                hash.update(&text.len().to_le_bytes());
                hash.update(&[ending as u8]);
            });
        }
        hash.finalize()
    }

    /// A document that is its own file, which is every fixture that is not
    /// about links.
    #[cfg(any(test, feature = "test-support"))]
    fn unlinked(path: PathBuf, text: String, disk_hash: blake3::Hash, markdown: bool) -> Self {
        Self::new(path.clone(), path, text, disk_hash, markdown)
    }

    /// Applies one editor action and brings the derived state with it,
    /// answering whether the text changed and how to tell the server.
    ///
    /// Deliberately does *not* serialize the buffer.
    /// [`text_editor::Content::text`] walks every line into a fresh `String`,
    /// and a file is allowed to be 8 MiB, so answering "is this dirty?" that
    /// way copies megabytes per keystroke on the COSMIC update thread.
    /// Dirtiness is decided from the byte length first and Markdown is
    /// re-parsed at a debounce boundary instead.
    fn apply(&mut self, action: text_editor::Action) -> Applied {
        match action {
            text_editor::Action::Edit(edit) => {
                if let Some(applied) = self.apply_indentation(&edit) {
                    return applied;
                }
                let kind = edit_kind(&edit, self.content.cursor());
                let trailing_cr = trailing_carriage_return(&self.content).is_some();
                let Some(recorded) = self.content.perform_edit(edit) else {
                    return Applied::Unchanged;
                };
                // A final bare `\r` is a byte the protocol does not count, and
                // `protocol_edit` measures against the edited buffer only; while
                // either side ends in one, the server gets the whole document.
                let protocol = if trailing_cr || trailing_carriage_return(&self.content).is_some() {
                    None
                } else {
                    protocol_edit(&self.content, &recorded.change)
                };
                let now = self.now();
                self.history.record(
                    recorded.change,
                    kind,
                    recorded.before,
                    self.content.cursor(),
                    now,
                );
                self.text_changed();
                Applied::Changed(protocol)
            }
            // Scrolling is only looking; everything else moves the caret or
            // the selection, and typing resumed from there is a new step.
            text_editor::Action::Scroll { .. } => {
                self.content.perform(action);
                Applied::Unchanged
            }
            action => {
                self.history.seal();
                self.content.perform(action);
                Applied::Unchanged
            }
        }
    }

    /// The time an edit is recorded at.
    fn now(&self) -> Instant {
        let now = Instant::now();
        #[cfg(any(test, feature = "test-support"))]
        let now = self.history_time.unwrap_or(now);
        now
    }

    fn set_editorconfig(&mut self, config: crate::editor_indent::EditorConfig) {
        self.editorconfig = config;
    }

    /// The indentation one level adds in this buffer.
    ///
    /// The lines are read, up to [`crate::editor_indent::DETECTION_LINES`]
    /// of them, only when the EditorConfig leaves the answer open, and only
    /// once: when they show none, later calls read just the lines around the
    /// caret, so a flat file costs a few dozen lines per Tab or Enter.
    fn indentation(&mut self) -> crate::editor_indent::Indentation {
        use crate::editor_indent::{DETECTION_LINES, Detector, Indentation};
        /// The lines either side of the caret read once the whole buffer
        /// showed no indentation.
        const NEARBY_LINES: usize = 32;
        if !self.editorconfig.decides() && self.detected_indentation.is_none() {
            let count = self.content.line_count();
            let lines = if self.indentation_read {
                let caret = self.content.cursor().position.line;
                caret.saturating_sub(NEARBY_LINES)..(caret + NEARBY_LINES + 1).min(count)
            } else {
                0..count.min(DETECTION_LINES)
            };
            self.indentation_read = true;
            let mut detector = Detector::default();
            for index in lines {
                self.content.with_line(index, |line, _| detector.push(line));
            }
            self.detected_indentation = detector.finish();
        }
        Indentation::resolve(self.editorconfig, self.detected_indentation)
    }

    /// Lets the next edit read the lines for their indentation again, after
    /// the buffer was replaced.
    fn forget_indentation(&mut self) {
        self.detected_indentation = None;
        self.indentation_read = false;
    }

    /// What brackets and colons mean in this buffer's language.
    fn indent_syntax(&self) -> crate::editor_indent::Syntax {
        crate::editor_indent::Syntax::for_token(&self.syntax_token())
    }

    /// Performs the edits that follow the buffer's indentation: Tab,
    /// Shift+Tab, Enter, and a closing bracket typed into a line's
    /// indentation. `None` leaves `edit` to the native editor.
    fn apply_indentation(&mut self, edit: &text_editor::Edit) -> Option<Applied> {
        match edit {
            text_editor::Edit::Indent => Some(self.shift_lines(false)),
            text_editor::Edit::Unindent => Some(self.shift_lines(true)),
            text_editor::Edit::Enter => self.break_line(),
            text_editor::Edit::Insert(character) if crate::editor_indent::is_closer(*character) => {
                self.close_bracket(*character)
            }
            _ => None,
        }
    }

    /// Replaces `start..end` with `text` and measures the change for the
    /// history and the language server.
    fn replace_measured(
        &mut self,
        start: text_editor::Position,
        end: text_editor::Position,
        text: &str,
    ) -> Option<(TextChange, Option<LspTextEdit>)> {
        let trailing_cr = trailing_carriage_return(&self.content).is_some();
        let change = self.content.replace_range_recorded(start, end, text)?;
        let protocol = if trailing_cr || trailing_carriage_return(&self.content).is_some() {
            None
        } else {
            protocol_edit(&self.content, &change)
        };
        Some((change, protocol))
    }

    /// Records one typed change that left the caret at `caret`.
    fn finish_typed(
        &mut self,
        (change, protocol): (TextChange, Option<LspTextEdit>),
        before: text_editor::Cursor,
        caret: text_editor::Position,
    ) -> Applied {
        self.content.set_cursor(text_editor::Cursor {
            position: caret,
            selection: None,
        });
        let now = self.now();
        self.history
            .record(change, EditKind::Insert, before, self.content.cursor(), now);
        self.text_changed();
        Applied::Changed(protocol)
    }

    /// Tab and Shift+Tab.
    ///
    /// Over a selection of several lines, or of one whole line, every line
    /// it touches moves by one level: one replacement, so one undo step and
    /// one protocol edit however many lines. Otherwise Tab indents at the
    /// caret, replacing any selection, and Shift+Tab outdents the caret's
    /// line. The caret and the selection stay on the text they were on.
    fn shift_lines(&mut self, outdent: bool) -> Applied {
        let before = self.content.selected_cursor();
        let (start, end) = ordered(before);
        let indentation = self.indentation();
        // A selection of one whole line, as a triple click makes, shifts the
        // line rather than being replaced by the indentation.
        let whole_line = start != end
            && start.column == 0
            && self
                .content
                .with_line(end.line, |line, _| {
                    !line.is_empty() && end.column == line.len()
                })
                .unwrap_or(false);
        if !outdent && start.line == end.line && !whole_line {
            let Some(text) = self.content.with_line(start.line, |line, _| {
                indentation.insertion(line.get(..start.column).unwrap_or(line))
            }) else {
                return Applied::Unchanged;
            };
            let Some(measured) = self.replace_measured(start, end, &text) else {
                return Applied::Unchanged;
            };
            let caret = text_editor::Position {
                line: start.line,
                column: start.column + text.len(),
            };
            return self.finish_typed(measured, before, caret);
        }
        // A selection ending at the start of a line does not take that line.
        let last = if end.line > start.line && end.column == 0 {
            end.line - 1
        } else {
            end.line
        };
        let unit = indentation.unit();
        let mut change = TextChange {
            start: text_editor::Position {
                line: start.line,
                column: 0,
            },
            removed: String::new(),
            inserted: String::new(),
            removed_breaks: Vec::new(),
            inserted_breaks: Vec::new(),
        };
        // The columns each line moved by, from `start.line`.
        let mut widths = Vec::with_capacity(last - start.line + 1);
        for index in start.line..=last {
            let read = self.content.with_line(index, |line, ending| {
                let width = if outdent {
                    indentation.outdent_len(line)
                } else if line.is_empty() {
                    0
                } else {
                    unit.len()
                };
                change.removed.push_str(line);
                if outdent {
                    change.inserted.push_str(&line[width..]);
                } else {
                    if width > 0 {
                        change.inserted.push_str(&unit);
                    }
                    change.inserted.push_str(line);
                }
                // The lines' own endings, kept as they are.
                if index < last {
                    let ending = if ending == text_editor::LineEnding::None {
                        text_editor::LineEnding::default()
                    } else {
                        ending
                    };
                    change.removed.push_str(ending.as_str());
                    change.removed_breaks.push(change.removed.len());
                    change.inserted.push_str(ending.as_str());
                    change.inserted_breaks.push(change.inserted.len());
                }
                width
            });
            let Some(width) = read else {
                break;
            };
            widths.push(width);
        }
        if widths.iter().all(|width| *width == 0) {
            // Nothing to shift; the selection is as it was.
            return Applied::Unchanged;
        }
        let mut tracked = ProtocolTracked {
            content: &mut self.content,
            edits: Vec::with_capacity(1),
        };
        if !tracked.replace(
            change.start,
            &change.removed,
            &change.inserted,
            &change.inserted_breaks,
        ) {
            return Applied::Unchanged;
        }
        let protocol = tracked.edits.pop().flatten();
        let shift = |position: text_editor::Position| {
            let Some(&width) = position
                .line
                .checked_sub(start.line)
                .and_then(|offset| widths.get(offset))
            else {
                return position;
            };
            text_editor::Position {
                line: position.line,
                column: if outdent {
                    position.column.saturating_sub(width)
                } else if position.column > 0 {
                    position.column + width
                } else {
                    // A selection from a line's start keeps the whole line.
                    0
                },
            }
        };
        self.content.set_cursor(text_editor::Cursor {
            position: shift(before.position),
            selection: before.selection.map(shift),
        });
        let now = self.now();
        self.history
            .record_group(vec![change], before, self.content.cursor(), now);
        self.text_changed();
        Applied::Changed(protocol)
    }

    /// Enter: the new line keeps the indentation, one level deeper after an
    /// opening bracket. See [`crate::editor_indent::line_break`].
    fn break_line(&mut self) -> Option<Applied> {
        let before = self.content.selected_cursor();
        let (start, end) = ordered(before);
        let indentation = self.indentation();
        let syntax = self.indent_syntax();
        // Text moved to the new line starts at the new indentation, so the
        // whitespace it had after the caret goes; Enter within a line's
        // indentation moves the line down as it is.
        let within_indentation = self.content.with_line(start.line, |line, _| {
            line.get(..start.column)
                .map(|before| before.bytes().all(|byte| matches!(byte, b' ' | b'\t')))
        })??;
        let (next, end) = self.content.with_line(end.line, |line, _| {
            let after = line.get(end.column..)?;
            let rest = if within_indentation {
                after
            } else {
                after.trim_start_matches([' ', '\t'])
            };
            Some((
                rest.chars().next().map(String::from).unwrap_or_default(),
                text_editor::Position {
                    line: end.line,
                    column: end.column + after.len() - rest.len(),
                },
            ))
        })??;
        let plan = self.content.with_line(start.line, |line, _| {
            line.get(..start.column)
                .map(|before| crate::editor_indent::line_break(before, &next, indentation, syntax))
        })??;
        let from = text_editor::Position {
            line: start.line,
            column: plan.keep,
        };
        let measured = self.replace_measured(from, end, &plan.inserted)?;
        let caret = text_editor::Position {
            line: start.line + 1,
            column: plan.caret - 1,
        };
        Some(self.finish_typed(measured, before, caret))
    }

    /// A closing bracket typed on a line of nothing but indentation moves the
    /// line back to the indentation of the line holding the bracket it
    /// closes; without one found, the bracket is only typed.
    ///
    /// The history keeps the move apart from the typing, so one undo puts
    /// the bracket back where it was typed.
    fn close_bracket(&mut self, closer: char) -> Option<Applied> {
        use crate::editor_indent::{BRACKET_SCAN_LINES, BracketScan, closing_indent};
        let before = self.content.selected_cursor();
        if before.selection.is_some() {
            return None;
        }
        let at = before.position;
        let blank = |text: &str| text.bytes().all(|byte| matches!(byte, b' ' | b'\t'));
        let typed = self.content.with_line(at.line, |line, _| {
            line.get(..at.column)
                .zip(line.get(at.column..))
                .filter(|(typed, rest)| !typed.is_empty() && blank(typed) && blank(rest))
                .map(|(typed, _)| typed.to_owned())
        })??;
        let mut scan = BracketScan::new(closer, self.indent_syntax())?;
        let matching = (0..at.line)
            .rev()
            .take(BRACKET_SCAN_LINES)
            .find_map(|index| {
                self.content
                    .with_line(index, |line, _| scan.line(line).map(str::to_owned))
                    .flatten()
            })?;
        let target = closing_indent(&typed, &matching)?.to_owned();
        let line_start = text_editor::Position {
            line: at.line,
            column: 0,
        };
        let (_, protocol) = self.replace_measured(line_start, at, &format!("{target}{closer}"))?;
        let typed_closer = TextChange {
            start: at,
            removed: String::new(),
            inserted: closer.to_string(),
            removed_breaks: Vec::new(),
            inserted_breaks: Vec::new(),
        };
        let moved = TextChange {
            start: line_start,
            removed: typed.clone(),
            inserted: target.clone(),
            removed_breaks: Vec::new(),
            inserted_breaks: Vec::new(),
        };
        let caret = |column| text_editor::Cursor {
            position: text_editor::Position {
                line: at.line,
                column,
            },
            selection: None,
        };
        let after_typing = caret(at.column + closer.len_utf8());
        let after_move = caret(target.len() + closer.len_utf8());
        self.content.set_cursor(after_move);
        let now = self.now();
        self.history
            .record(typed_closer, EditKind::Insert, before, after_typing, now);
        self.history
            .record(moved, EditKind::Other, after_typing, after_move, now);
        self.text_changed();
        Some(Applied::Changed(protocol))
    }

    /// Brings the derived state up to date after the text changed.
    fn text_changed(&mut self) {
        self.revision = self.revision.wrapping_add(1).max(1);
        self.refresh_dirty();
        self.content_invalidated();
    }

    /// Marks everything derived from the whole text as needing a fresh read:
    /// the preview's parse and, for a buffer its name does not type, its
    /// language. Both are read at the edit debounce, never per keystroke.
    fn content_invalidated(&mut self) {
        self.markdown_stale = true;
        if let LanguageSource::Content { stale } = &mut self.language {
            *stale = true;
        }
        if let Some(cancel) = &self.diagram_cancel {
            cancel.0.cancel();
        }
    }

    fn refresh_dirty(&mut self) {
        self.dirty = self.history.revision() != self.saved_history_revision;
        if self.dirty && self.content.text_snapshot().same_text(&self.saved_snapshot) {
            // Signature inequality is constant-time on ordinary edits. Only
            // a possible return to the saved bytes pays for exact equality.
            self.history.adopt_revision(self.saved_history_revision);
            self.dirty = false;
        }
    }

    /// Steps through the edit history, reporting what changed for the
    /// language server, or `None` when there was nothing to step to.
    ///
    /// Each entry describes one replacement in the order it was applied; an
    /// entry is `None` where the replacement had no protocol range.
    fn step_history(&mut self, redo: bool) -> Option<Vec<Option<LspTextEdit>>> {
        let mut buffer = ProtocolTracked {
            content: &mut self.content,
            edits: Vec::new(),
        };
        let replay = if redo {
            self.history.redo(&mut buffer)
        } else {
            self.history.undo(&mut buffer)
        };
        let edits = buffer.edits;
        match replay {
            Replay::Empty => return None,
            Replay::Applied => {}
            Replay::Diverged => {
                tracing::warn!("editor history no longer matched its buffer and was cleared");
            }
        }
        if !edits.is_empty() {
            self.text_changed();
        }
        if !redo
            && !self.conflict
            && self.reload_undo == Some((self.history.revision(), self.disk_hash))
        {
            // The file still holds what the reload took; the buffer is back
            // to what it replaced. Ask, as for a change under unsaved edits.
            self.reload_undo = None;
            self.conflict = true;
            self.disk_version = Some(DiskVersion {
                text: self.saved_text.clone(),
                disk_hash: self.disk_hash,
                device_revision: self.device_revision,
                undone: true,
            });
        } else if !self.dirty
            && self
                .disk_version
                .as_ref()
                .is_some_and(|version| version.undone && version.disk_hash == self.disk_hash)
        {
            // Redone: the buffer holds the file's text again.
            self.resolve_disk_state();
        }
        Some(edits)
    }

    /// Returns the buffer to the text last read from or written to disk, as
    /// one step the user can undo.
    ///
    /// Reported like [`EditorDocument::step_history`]. A buffer whose lines
    /// cannot be addressed the way the history needs is rebuilt instead,
    /// which cannot be undone and forgets the history.
    fn discard_edits(&mut self) -> Vec<Option<LspTextEdit>> {
        let edits = self.replace_with_saved_text();
        self.history.adopt_revision(self.saved_history_revision);
        self.dirty = false;
        debug_assert!(self.active_save.is_none());
        self.resolve_disk_state();
        edits
    }

    /// Makes `text`, just read from disk, the buffer's saved contents and
    /// shows it, as one step the user can undo: undoing it brings back the
    /// text the buffer held, unsaved, against the new file.
    ///
    /// The document keeps its identity, so its language-server session, Find
    /// state and comparisons carry on with the new text. Reported like
    /// [`EditorDocument::step_history`].
    fn reload_from_disk(
        &mut self,
        text: String,
        disk_hash: blake3::Hash,
    ) -> Vec<Option<LspTextEdit>> {
        self.saved_text = text;
        self.disk_hash = disk_hash;
        let replaced = self.history.revision();
        let edits = self.replace_with_saved_text();
        // The file's own lines may now show another indentation.
        self.forget_indentation();
        self.saved_snapshot = self.content.text_snapshot();
        self.saved_history_revision = self.history.revision();
        self.dirty = false;
        self.durability_warning = None;
        self.resolve_disk_state();
        // Only a recorded step can be undone back to the replaced text; a
        // buffer that already held the file's text recorded none.
        self.reload_undo = (self.history.revision() != replaced).then_some((replaced, disk_hash));
        edits
    }

    /// Whether the buffer holds something the file on disk does not, which
    /// a Reload that cannot read the file must not throw away.
    fn holds_edits(&self) -> bool {
        self.dirty || self.conflict || self.durability_warning().is_some()
    }

    /// Forgets the disconnected saves that can no longer publish: a
    /// revision never recurs, so only those held to `current`, the file's
    /// version now, still can.
    fn settle_unconfirmed(&mut self, current: Option<crate::fs_safety::FileRevision>) {
        self.device_unconfirmed
            .retain(|(held, _)| Some(*held) == current);
    }

    /// Records that the file on disk now holds `text`, which the buffer has
    /// not taken, because it holds unsaved edits or a disk problem the
    /// reader has to see.
    ///
    /// A buffer that already reads exactly `text` is simply in step with the
    /// file again, such as after an agent wrote the same edit, and needs no
    /// choice.
    fn observe_disk(
        &mut self,
        text: String,
        disk_hash: blake3::Hash,
        device_revision: Option<crate::fs_safety::FileRevision>,
    ) {
        if self.durability_warning.is_none()
            && (self.error.is_none() || self.error_from_document_watch || self.conflict)
            && content_matches(&self.content, &text)
        {
            self.saved_text = text;
            self.disk_hash = disk_hash;
            self.device_revision = device_revision;
            self.settle_unconfirmed(device_revision);
            self.saved_snapshot = self.content.text_snapshot();
            self.saved_history_revision = self.history.revision();
            self.dirty = false;
            self.resolve_disk_state();
            return;
        }
        self.note_document_watch_error(
            "The file changed on disk while it had unsaved edits, which are kept until you choose."
                .into(),
        );
        self.disk_version = Some(DiskVersion {
            text,
            disk_hash,
            device_revision,
            undone: false,
        });
    }

    /// Keeps the buffer as it is and lets it replace the newer file: the
    /// version on disk becomes the one the buffer is compared and saved
    /// against, so autosave, or the next Save, writes the buffer over it
    /// without another conflict. A later change on disk conflicts again.
    ///
    /// Answers `false` when the newer file has not been read, and so cannot
    /// be the baseline.
    fn keep_buffer(&mut self) -> bool {
        let Some(DiskVersion {
            text,
            disk_hash,
            device_revision,
            ..
        }) = self.disk_version.take()
        else {
            return false;
        };
        // Measured once, on the reader's choice, rather than for every disk
        // change: the snapshot is what tells a later return to these exact
        // bytes, typed or undone, that the buffer is clean.
        self.saved_snapshot =
            text_editor::Content::<cosmic::Renderer>::with_text(&text).text_snapshot();
        self.saved_text = text;
        self.disk_hash = disk_hash;
        self.device_revision = device_revision;
        self.settle_unconfirmed(device_revision);
        // No state in the history holds the disk's bytes, so none may claim
        // to be saved until it is shown to match.
        self.saved_history_revision = self.history.reserve_revision();
        self.refresh_dirty();
        self.resolve_disk_state();
        true
    }

    /// Clears every disk-side condition a reader resolves by choosing which
    /// text the file should hold.
    fn resolve_disk_state(&mut self) {
        self.conflict = false;
        self.error = None;
        self.error_from_document_watch = false;
        self.disk_version = None;
        self.reload_undo = None;
    }

    /// Replaces the buffer with [`EditorDocument::saved_text`] as one undo
    /// step, keeping the reader's place.
    ///
    /// The caret and the viewport keep pointing at the same text: lines the
    /// replacement added or removed above them move them by as much, and a
    /// place inside the replaced text keeps its line and column, which is
    /// where an edit in place leaves the same text. A buffer whose lines
    /// cannot be addressed the way the history needs is rebuilt instead,
    /// which cannot be undone and forgets the history.
    fn replace_with_saved_text(&mut self) -> Vec<Option<LspTextEdit>> {
        let text = std::mem::take(&mut self.saved_text);
        let edits = self
            .replace_changed_lines(&text)
            .or_else(|| {
                self.replace_text_in_place(&text, |_, change, cursor, mut scroll| {
                    let (removed_end, inserted_end) = (change.removed_end(), change.inserted_end());
                    if scroll.line > removed_end.line {
                        scroll.line = scroll.line - removed_end.line + inserted_end.line;
                    }
                    (map_cursor_through(cursor, change), scroll)
                })
            })
            .unwrap_or_else(|| {
                self.rebuild(&text);
                vec![None]
            });
        self.saved_text = text;
        edits
    }

    /// Replaces the buffer with `text` by editing only the lines that
    /// differ, as one undo step, the way a formatter's or an agent's write
    /// is taken in: the caret, the selection and the first visible line
    /// are carried through each change, so a line added above the caret
    /// moves it down by one however far below the caret the file also
    /// changed.
    ///
    /// Answers `None`, with the buffer untouched, where lines cannot be
    /// matched one to one: a bare carriage return splits a native line
    /// where a line diff does not, and very many separate changes are
    /// cheaper as the one change [`Self::replace_text_in_place`] measures.
    fn replace_changed_lines(&mut self, text: &str) -> Option<Vec<Option<LspTextEdit>>> {
        use imara_diff::{Algorithm, Diff, InternedInput};
        /// Beyond this many separate changes the text was rewritten rather
        /// than edited, and one replacement places the caret as well.
        const MAX_HUNKS: usize = 1024;
        let current = self.content.text();
        if current == text {
            return Some(Vec::new());
        }
        let paired_returns = |text: &str| {
            !text
                .bytes()
                .zip(text.bytes().skip(1).chain([0]))
                .any(|(byte, next)| byte == b'\r' && next != b'\n')
        };
        if !paired_returns(&current) || !paired_returns(text) {
            return None;
        }
        // Where each line starts: the native lines, one for each, as no
        // carriage return stands alone.
        let line_starts = |text: &str| {
            std::iter::once(0)
                .chain(text.match_indices('\n').map(|(at, _)| at + 1))
                .collect::<Vec<_>>()
        };
        let (old_starts, new_starts) = (line_starts(&current), line_starts(text));
        if self.content.line_count() != old_starts.len() {
            return None;
        }
        // Only the lines between those both texts open and close with are
        // diffed, so a change to a large file costs what it changed rather
        // than interning every line on the UI thread.
        let common = current
            .bytes()
            .zip(text.bytes())
            .take_while(|(left, right)| left == right)
            .count();
        // On bytes: the shared run can end inside a character, but a line
        // break never does.
        let start = current.as_bytes()[..common]
            .iter()
            .rposition(|&byte| byte == b'\n')
            .map_or(0, |at| at + 1);
        let tail = current[start..]
            .bytes()
            .rev()
            .zip(text[start..].bytes().rev())
            .take_while(|(left, right)| left == right)
            .count();
        // The shared ending, from just after a break both texts share.
        let shared = &current.as_bytes()[current.len() - tail..];
        let tail = shared
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(0, |at| tail - at - 1);
        let skipped = old_starts.partition_point(|&line| line < start) as u32;
        let input = InternedInput::new(
            &current[start..current.len() - tail],
            &text[start..text.len() - tail],
        );
        let mut diff = Diff::compute(Algorithm::Histogram, &input);
        diff.postprocess_lines(&input);
        let hunks = diff.hunks().collect::<Vec<_>>();
        if hunks.is_empty() || hunks.len() > MAX_HUNKS {
            return None;
        }
        // The byte a diff line starts at; the last line has no line after it.
        let offset = |starts: &[usize], text: &str, line: u32| {
            starts.get(line as usize).copied().unwrap_or(text.len())
        };
        let position = |at: usize| {
            let line = old_starts.partition_point(|&start| start <= at) - 1;
            text_editor::Position {
                line,
                column: at - old_starts[line],
            }
        };
        // Whether a span may end, or start, at `at`: on a character, and
        // not between the two bytes of a CRLF break.
        let boundary = |text: &str, at: usize| {
            text.is_char_boundary(at)
                && !(at > 0
                    && text.as_bytes()[at - 1] == b'\r'
                    && text.as_bytes().get(at) == Some(&b'\n'))
        };
        let before = self.content.cursor();
        let scroll = self.content.scroll_position();
        let mut after = before;
        let mut top = text_editor::Cursor {
            position: text_editor::Position {
                line: scroll.line,
                column: 0,
            },
            selection: None,
        };
        let mut changes = Vec::with_capacity(hunks.len());
        let mut edits = Vec::with_capacity(hunks.len());
        // Last first, so each earlier change is still where the diff found it.
        for hunk in hunks.into_iter().rev() {
            let (mut removed, mut added) = (
                offset(&old_starts, &current, skipped + hunk.before.start)
                    ..offset(&old_starts, &current, skipped + hunk.before.end),
                offset(&new_starts, text, skipped + hunk.after.start)
                    ..offset(&new_starts, text, skipped + hunk.after.end),
            );
            // Within the changed lines, only the bytes that differ, so a
            // caret on a line edited elsewhere keeps its column.
            let (old, new) = (&current[removed.clone()], &text[added.clone()]);
            let mut prefix = old
                .bytes()
                .zip(new.bytes())
                .take_while(|(left, right)| left == right)
                .count();
            while !boundary(&current, removed.start + prefix)
                || !boundary(text, added.start + prefix)
            {
                prefix -= 1;
            }
            let mut suffix = old[prefix..]
                .bytes()
                .rev()
                .zip(new[prefix..].bytes().rev())
                .take_while(|(left, right)| left == right)
                .count();
            while !boundary(&current, removed.end - suffix) || !boundary(text, added.end - suffix) {
                suffix -= 1;
            }
            removed = removed.start + prefix..removed.end - suffix;
            added = added.start + prefix..added.end - suffix;
            let trailing_cr = trailing_carriage_return(&self.content).is_some();
            let Some(change) = self.content.replace_range_recorded(
                position(removed.start),
                position(removed.end),
                &text[added],
            ) else {
                continue;
            };
            edits.push(
                if trailing_cr || trailing_carriage_return(&self.content).is_some() {
                    None
                } else {
                    protocol_edit(&self.content, &change)
                },
            );
            after = map_cursor_through(after, &change);
            top = map_cursor_through(top, &change);
            changes.push(change);
        }
        if !content_matches(&self.content, text) {
            // The lines did not split the way they were measured; nothing
            // recorded can undo that, so start the buffer afresh.
            self.rebuild(text);
            return Some(vec![None]);
        }
        self.content.set_cursor(after);
        self.history
            .record_group(changes, before, self.content.cursor(), Instant::now());
        self.content
            .restore_scroll_position(text_editor::ScrollPosition {
                line: top.position.line,
                ..scroll
            });
        self.revision = self.revision.wrapping_add(1).max(1);
        self.content_invalidated();
        Some(edits)
    }

    /// Replaces the buffer with `text` as one undo step whose Undo restores
    /// the caret it started from, answering what to tell the server.
    ///
    /// `place` answers where the caret and viewport go in the replaced
    /// buffer, given the one change measured between the texts and where
    /// they were before it. Only the span that differs is edited, so the
    /// history and the language server see that span rather than the whole
    /// document.
    ///
    /// Answers `None`, with the buffer untouched, when it cannot address
    /// that span. A buffer whose lines turn out to disagree with the split
    /// the change was measured on is rebuilt instead, which cannot be undone
    /// and forgets the history.
    fn replace_text_in_place(
        &mut self,
        text: &str,
        place: impl FnOnce(
            &text_editor::Content<cosmic::Renderer>,
            &TextChange,
            text_editor::Cursor,
            text_editor::ScrollPosition,
        ) -> (text_editor::Cursor, text_editor::ScrollPosition),
    ) -> Option<Vec<Option<LspTextEdit>>> {
        let scroll = self.content.scroll_position();
        let cursor = self.content.cursor();
        let Some(change) = self.content.replacement_to_text(text) else {
            // The buffer already holds the text: nothing changed, so nothing
            // derived from it needs renewing.
            return Some(Vec::new());
        };
        let mut buffer = ProtocolTracked {
            content: &mut self.content,
            edits: Vec::new(),
        };
        if !buffer.replace(
            change.start,
            &change.removed,
            &change.inserted,
            &change.inserted_breaks,
        ) {
            return None;
        }
        let mut edits = buffer.edits;
        // Verified afterwards as well: the change was measured on the text
        // re-split into lines, and a buffer whose own lines disagree with
        // that split is rebuilt rather than trusted.
        let rebuilt = !content_matches(&self.content, text);
        if rebuilt {
            self.rebuild(text);
            edits = vec![None];
        }
        let (after, scroll) = place(&self.content, &change, cursor, scroll);
        self.content.set_cursor(after);
        if !rebuilt {
            self.history
                .record_group(vec![change], cursor, self.content.cursor(), Instant::now());
        }
        self.content.restore_scroll_position(scroll);
        self.revision = self.revision.wrapping_add(1).max(1);
        self.content_invalidated();
        Some(edits)
    }

    /// Rebuilds the buffer from `text`, keeping the view, which cannot be
    /// undone and forgets the history whose positions addressed the old one.
    fn rebuild(&mut self, text: &str) {
        tracing::warn!(
            "replaced the editor buffer by rebuilding it; the replacement cannot be undone"
        );
        let scroll = self.content.scroll_position();
        self.content = text_editor::Content::with_text(text);
        self.content.restore_scroll_position(scroll);
        self.history.clear();
        self.revision = self.revision.wrapping_add(1).max(1);
        self.content_invalidated();
    }

    /// Advances the version the language server will be told about, or reports
    /// `None` once the `i32` version space is spent.
    ///
    /// Exhaustion is not a wrap: a document that has been through two billion
    /// edits stops being synchronised rather than being resynchronised
    /// backwards, which a server would reject as a stale version.
    fn bump_lsp_version(&mut self) -> Option<i32> {
        if self.lsp_version == i32::MAX {
            return None;
        }
        self.lsp_version += 1;
        Some(self.lsp_version)
    }

    /// Installs a whole new buffer text and brings the derived editor state
    /// with it.
    ///
    /// Used where the result is computed as text rather than as editor
    /// actions — applying a completion — which the widget's `Content` has no
    /// other way to express.
    fn replace_text(&mut self, text: &str) {
        self.content = text_editor::Content::with_text(text);
        self.forget_indentation();
        // The positions the history recorded address the buffer that was
        // just thrown away.
        self.history.clear();
        self.content_invalidated();
        self.dirty = text != self.saved_text;
        if !self.dirty {
            self.history.adopt_revision(self.saved_history_revision);
        }
        self.revision = self.revision.wrapping_add(1).max(1);
    }

    /// Applies replacements given as byte spans of `text`, the buffer's
    /// current text, in place and in the order given, returning the changes
    /// the history needs to undo them.
    ///
    /// Each span must still address the buffer when its turn comes, which
    /// holds for spans applied highest-first. A span the buffer cannot
    /// address — one splitting a line break — stops the splice and answers
    /// `None`; the caller then replaces the text wholesale, which is what
    /// the partly spliced buffer needs anyway.
    fn splice<'t>(
        &mut self,
        text: &str,
        spans: impl Iterator<Item = (Range<usize>, &'t str)>,
    ) -> Option<Vec<TextChange>> {
        let mut changes = Vec::new();
        for (span, inserted) in spans {
            let removed = text.get(span.clone())?;
            if removed == inserted {
                continue;
            }
            let start = caret_for_offset(&self.content, span.start);
            let end = self.content.range_end(start, removed)?;
            if let Some(change) = self.content.replace_range_recorded(start, end, inserted) {
                changes.push(change);
            }
        }
        Some(changes)
    }

    /// Re-parses Markdown when an edit has invalidated the preview's items.
    ///
    /// Called from the preview debounce and from the moment the preview is
    /// mounted, never from [`EditorDocument::apply`]: this is the one place
    /// that pays for a full document walk, and nothing reads
    /// [`EditorDocument::markdown_items`] until the preview is on screen.
    ///
    /// Index the fences for the syntax worker and the preview.
    fn sync_markdown(&mut self, theme: crate::settings::SyntaxTheme) {
        self.sync_language();
        if std::mem::take(&mut self.markdown_stale) {
            self.preview_text = self.content.text();
            self.markdown_items = if self.markdown {
                crate::code_fence::parse(&self.preview_text)
            } else {
                Arc::default()
            };
            self.preview_generation = preview_find::next_generation();
        } else if self.fences.theme() == Some(theme) && !self.fences.was_evicted() {
            return;
        }
        self.fences.sync(theme, [&self.markdown_items]);
    }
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
        // server is told about.
        let range = caret_position(self.content, start)
            .zip(caret_position(self.content, end))
            .map(|(start, end)| LspRange::new(start, end));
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
/// This is the one place the two numberings have to be reconciled by hand.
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

/// Protocol position of the editor's caret, without serializing the buffer.
///
/// Equivalent to `position_for_offset(&content.text(), caret_offset(..))`,
/// and deliberately so: a caret always sits inside a line's *content* and
/// never on the `\r` of a `\r\n` that [`line_span`] excludes, so that clamp
/// is a no-op here and the walk can accumulate scalars as it goes. Protocol
/// lines break on `\n` alone while the editor also breaks on a bare `\r`,
/// so one protocol line can span several editor lines and the scalar count
/// only resets at a terminator containing `\n`.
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
    let trailing_cr = trailing_carriage_return(content);
    let mut line = 0u32;
    let mut scalars = 0usize;
    for index in 0..caret.line {
        let terminator = content.with_line(index, |text, ending| {
            scalars += text.chars().count();
            terminator_str(ending, index + 1 == lines)
        })?;
        if terminator.contains('\n') {
            line = line.saturating_add(1);
            scalars = 0;
        } else if trailing_cr != Some(index) {
            scalars += terminator.chars().count();
        }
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
    let trailing_cr = trailing_carriage_return(content);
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
        if trailing_cr == Some(index) {
            // The protocol line ends at this `\r`; the empty editor line
            // after it is not a place a protocol position can name.
            break;
        }
        if terminator.contains('\n') {
            if on_target {
                break;
            }
            line = line.saturating_add(1);
            consumed = 0;
        } else {
            consumed += scalars + terminator.chars().count();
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
/// `None` where the start has no protocol position; the caller then falls
/// back to the full document.
fn protocol_edit(
    content: &text_editor::Content<cosmic::Renderer>,
    change: &TextChange,
) -> Option<LspTextEdit> {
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
/// [`LspCompletionEdit::replace_range`] is deliberately ignored: choosing the
/// wider replace range over the insert range is a user preference nothing in
/// this application exposes yet, and guessing it would silently eat the
/// identifier the caret sits inside.
fn completion_span(text: &str, edit: &LspCompletionEdit) -> Option<Range<usize>> {
    let start = byte_offset(text, edit.range.start)?;
    let end = byte_offset(text, edit.range.end)?;
    (start <= end).then_some(start..end)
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

/// The outstanding file-list read, cancelled when it is dropped.
struct FileListReadJob(CancellationToken);

impl Drop for FileListReadJob {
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
fn added_source_lines(model: &DiffModel) -> Vec<usize> {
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

/// A position in the new-side source, shared by the editor and the diff.
#[derive(Debug, Clone, Copy, PartialEq)]
struct SourceLineAnchor {
    /// One-based source line, as diff rows number it.
    line: u32,
    /// How far into that line, in line heights.
    fraction: f64,
    horizontal: f32,
}

/// Scroll coordinates only: the selected document remains the sole live buffer.
#[derive(Debug, Clone, Copy, Default)]
struct FileViewportAnchors {
    editor: text_editor::ScrollPosition,
    /// Whether the reader has moved the editor since it was last placed for
    /// them, on opening or on following the comparison back to Edit. Until
    /// they do, entering Diff keeps the comparison's own place.
    editor_moved: bool,
    preview: f32,
    diff: [Option<DiffViewportAnchor>; 2],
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

pub struct RepositoryRuntime {
    pub descriptor: RepositoryView,
    /// The file and Changes group the host last opened a working diff of
    /// here from. Once the file leaves that group, as staging it does, its
    /// review still steps through the group it was in.
    pub review_origin: Option<(PathBuf, crate::repository::ChangeArea)>,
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
    file_list_read: Option<FileListReadJob>,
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
    /// Last comparison stays readable while Git refreshes this file, or
    /// while it is rebuilt in a new presentation.
    stale_diff: Option<RetainedDiff>,
    /// The buffer compared with the newer file on disk, while the reader
    /// decides whether to keep their edits. Shown in the editor's place.
    disk_comparison: Option<DiskComparison>,
    /// Advances whenever comparisons must be styled or measured again: a
    /// syntax palette or editor font family change.
    diff_presentation: u64,
    diff_hide_unchanged: bool,
    files: FileListState,
    selected: Option<RepositoryFile>,
    document: DocumentState,
    document_watch: Option<DocumentWatch>,
    document_reading: bool,
    document_reload_pending: bool,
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
    /// The committed comparison being resolved, or the reason one could not
    /// be, while that is the whole story of the diff surface.
    basis_resolution: Option<BasisResolution>,
    auto_save: bool,
    wrap: crate::settings::EditorWrap,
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
    diff_layout_revision: u64,
    review_line_anchor: Option<(
        AsyncIdentity,
        DiffBasis,
        crate::pull_request_review::discussion::Anchor,
    )>,
    diff_horizontal: f32,
    /// Where the diff scrollable was last seen scrolled, written directly by
    /// `DiffScrollObserver` without emitting per-frame `DiffViewport` messages.
    diff_scroll_seen: Cell<Option<DiffScrollSeen>>,
    /// Latest finite viewport height observed by `Responsive` or `DiffScrollObserver`,
    /// preserved across scroll resets so clamping always uses the real height.
    diff_viewport_height: Cell<f32>,
    preview_scroll_id: widget::Id,
    /// Where the rendered preview was last seen scrolled, written directly by
    /// the scroll tracker without emitting a message on every scroll step.
    preview_scroll_seen: Cell<Option<f32>>,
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
    pending_editor_focus: Option<AsyncIdentity>,
    next_save_ticket: u64,
    next_diff_request: u64,
    /// Identity the application gave the open buffer at the LSP boundary, or
    /// `None` while nothing is open there. Stored rather than derived: only
    /// the application, which owns the manager, can mint one.
    lsp_document: Option<LspDocumentId>,
    language: EditorLanguageState,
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

impl RepositoryRuntime {
    fn protect_editor_worktree(&mut self, directory: &Path) -> std::io::Result<()> {
        // A device's worktree is not this computer's to lease.
        if !self.host.is_local() {
            return Ok(());
        }
        // Compared as named, so a directory reached through a link is not
        // resolved and leased again on every refresh. If the link is
        // retargeted meanwhile, the lease stays on the original directory,
        // and the pane's retained read root refuses the replacement anyway.
        if self
            .worktree_protection
            .as_ref()
            .is_some_and(|guard| guard.requested() == directory)
        {
            return Ok(());
        }
        let next = crate::worktree_cleanup::protect(directory)?;
        self.worktree_protection = next;
        Ok(())
    }

    /// Reads and saves this pane's files through `host` from now on. A
    /// window's panes take their host from the window when they are made;
    /// this is for a test's fixture device.
    pub fn set_file_host(&mut self, host: FileHost) {
        self.host = host;
    }

    /// Whether this pane's files are on another computer, a device window's
    /// device, so that what only this computer has (a language server, an
    /// external editor, crash-recovery custody) does not apply to them.
    pub fn files_on_device(&self) -> bool {
        !self.host.is_local()
    }

    pub fn new(descriptor: RepositoryView) -> Self {
        let identity = descriptor.worktree.display().to_string();
        Self {
            directory_only: descriptor.selected_file.is_some(),
            descriptor,
            review_origin: None,
            host: FileHost::for_this_window(),
            original_editor_root: None,
            original_read_attested: false,
            save_recovery_window: None,
            known_checkout_paths: None,
            editor_recovery: None,
            worktree_protection: None,
            standalone: false,
            note: false,
            git: Arc::new(crate::repository::RepositoryService::system("git")),
            external_editors: Vec::new(),
            generation: 0,
            file_list_generation: 0,
            pdf_request: 0,
            document_tone: crate::editor::PdfTone::Original,
            file_list_loading: false,
            file_list_started: None,
            file_list_digest: None,
            file_list_read: None,
            file_list_deposit: Arc::new(std::sync::Mutex::new(None)),
            list_head: None,
            head_refresh: None,
            file_list_refresh_queued: false,
            background_file_refresh: false,
            mutation_refresh_pending: false,
            index_mutation_in_flight: false,
            stale_diff: None,
            disk_comparison: None,
            diff_presentation: 0,
            diff_hide_unchanged: true,
            files: FileListState::Loading,
            selected: None,
            search_mode: false,
            completion_intent: 0,
            editor_font: Font::MONOSPACE,
            editor_font_size: 14.0,
            find_open: false,
            find_query: String::new(),
            find_options: crate::editor_search::FindOptions::default(),
            find_selection: None,
            find_selection_revision: None,
            find_selection_candidate: None,
            find_select_on_finish: false,
            replace_preserve_case: false,
            find_index: 0,
            find_total: 0,
            find_input_focused: false,
            last_editor_input: EditorInput::Source,
            reload_input: None,
            kept_read_attested: false,
            reading_shown: false,
            replace_open: false,
            replace_query: String::new(),
            toolbar_overflow_open: false,
            find_matches: text_editor::MatchIndex::default(),
            find_cache: None,
            find_snapshot: None,
            find_active: None,
            find_replacement: None,
            #[cfg(any(test, feature = "test-support"))]
            find_replacement_pause: None,
            find_origin: None,
            find_origin_past_empty: false,
            find_error: None,
            document: DocumentState::None,
            document_watch: None,
            document_reading: false,
            document_reload_pending: false,
            diffs: Vec::new(),
            working_diff: WorkingDiffRefresh::default(),
            next_diff_request: 0,
            source_surface: SourceSurface::Editor,
            markdown_mode: MarkdownMode::Edit,
            pending_fragment: None,
            committed_selection: None,
            diff_mode: DiffMode::Inline,
            diff_basis: DiffBasis::IndexToWorktree,
            basis_resolution: None,
            auto_save: true,
            wrap: crate::settings::EditorWrap::default(),
            line_height: 1.5,
            syntax_theme: crate::settings::SyntaxTheme::Auto,
            listed_directories: BTreeSet::new(),
            file_search_generation: 0,
            file_search_cancel: CancellationToken::new(),
            auto_save_pending: None,
            next_auto_save_ticket: 0,
            deferred_open: None,
            diff_change: 0,
            diff_scroll_id: widget::Id::new(format!("repository.diff.{identity}")),
            diff_viewport: ListViewport::default(),
            pending_diff_anchor: None,
            pending_diff_source: None,
            diff_layout_revision: 0,
            review_line_anchor: None,
            diff_horizontal: 0.0,
            diff_scroll_seen: Cell::new(None),
            diff_viewport_height: Cell::new(0.0),
            preview_scroll_id: widget::Id::new(format!("repository.preview.{identity}")),
            preview_scroll_seen: Cell::new(None),
            preview_find: preview_find::PreviewFind::default(),
            preview_find_reveal: preview_find::Reveal::Nothing,
            preview_find_target: widget::Id::new(format!("repository.preview.find.{identity}")),
            preview_fence_scroll: widget::Id::new(format!(
                "repository.preview.find.fence.{identity}"
            )),
            viewports: FileViewportAnchors::default(),
            retained_viewports: VecDeque::new(),
            file_histories: FileHistories::default(),
            restored_navigation: None,
            pending_editor_navigation: None,
            pending_line: None,
            pending_editor_focus: None,
            next_save_ticket: 0,
            lsp_document: None,
            language: EditorLanguageState::default(),
            lsp_intents: Vec::new(),
            pending_lsp_change: None,
            lsp_edits: Vec::new(),
            lsp_edits_exact: true,
            markdown_debounce: MarkdownDebounce::default(),
            language_choices: BTreeMap::new(),
        }
    }

    /// Shares the safe editor with ordinary folders without inventing Git state.
    pub fn new_directory(descriptor: RepositoryView) -> Self {
        let mut runtime = Self::new(descriptor);
        runtime.directory_only = true;
        runtime
    }

    /// Pure handoff of an original reader/creator root. Never replace an
    /// existing physical scope through a later pathname or sidebar binding.
    pub fn set_original_editor_root(&mut self, root: Arc<crate::fs_safety::Root>) -> bool {
        if let Some(original) = &self.original_editor_root {
            return Arc::ptr_eq(original, &root);
        }
        self.original_editor_root = Some(root);
        true
    }

    pub fn retained_editor_root(&self) -> Option<Arc<crate::fs_safety::Root>> {
        self.original_editor_root.clone()
    }

    /// Pure window-owned custody and negative checkout census. The worker
    /// acquires the real original-root cleanup protection before any effect.
    pub fn configure_save_recovery(
        &mut self,
        window: crate::operation_recovery::Shared,
        known: Vec<PathBuf>,
    ) -> bool {
        if known.len() > 256
            || self
                .save_recovery_window
                .as_ref()
                .is_some_and(|original| !Arc::ptr_eq(original, &window))
        {
            return false;
        }
        self.save_recovery_window = Some(window);
        self.known_checkout_paths = Some(known);
        true
    }
    pub fn has_editor_recovery(&self) -> bool {
        self.editor_recovery
            .as_ref()
            .is_some_and(|authority| !authority.is_resolved())
    }
    fn clear_resolved_operation_recovery(&mut self) {
        if let DocumentState::Editable(document) = &mut self.document
            && document
                .cleanup_recovery
                .as_ref()
                .is_some_and(|authority| authority.is_resolved())
        {
            document.cleanup_recovery = None;
            // Namespace/content recovery completing does not prove earlier
            // directory durability. Explicit Reload or another successful
            // Save owns that baseline transition, as in the ordinary writer.
        }
        if self
            .editor_recovery
            .as_ref()
            .is_some_and(|authority| authority.is_resolved())
        {
            self.editor_recovery = None;
        }
    }
    pub fn reconcile_operation_recovery(&mut self, card: CardId) -> Task<RepositoryAction> {
        self.clear_resolved_operation_recovery();
        self.auto_save_task(card)
    }
    pub fn retire_auto_save_due(
        &mut self,
        identity: &AsyncIdentity,
        revision: u64,
        ticket: u64,
    ) -> bool {
        if ticket == self.next_auto_save_ticket
            && self.accepts_selected(identity)
            && self.auto_save_pending == Some((identity.generation, revision))
            && self.auto_save_revision() == Some(revision)
        {
            self.auto_save_pending = None;
            // The host refused the save an open was waiting on; a later save
            // must not carry the reader off mid-work.
            self.deferred_open = None;
            return true;
        }
        false
    }

    /// Hides workbench launch controls in an independent editor window.
    pub fn set_standalone(&mut self, standalone: bool) {
        self.standalone = standalone;
    }

    /// Marks the pane as a note the shell autosaves to a scratch file, so the
    /// toolbar offers Save as… instead of a Save that is never needed.
    /// The shell answers that [`RepositoryAction::Save`] with its chooser.
    pub fn set_note(&mut self, note: bool) {
        self.note = note;
    }

    /// Reads comparisons with `git` rather than this computer's.
    pub fn set_git(&mut self, git: Arc<dyn crate::repository::PullRequestGit>) {
        self.git = git;
    }

    pub fn set_external_editors(&mut self, editors: Vec<crate::sidebar::SidebarEditor>) {
        self.external_editors = editors;
    }

    /// Changes presentation without replacing the open buffer or its edit history.
    pub fn set_wrap(&mut self, wrap: crate::settings::EditorWrap) {
        self.wrap = wrap;
    }

    /// Changes the editor's relative line height without replacing the buffer.
    pub fn set_line_height(&mut self, line_height: f32) {
        if line_height.is_finite() {
            self.line_height = line_height.clamp(1.0, 2.0);
            self.update_diff_typography();
        }
    }

    /// Installs the syntax palette and drops every comparison coloured with
    /// the old one; [`Self::refresh_diff_presentation`] requests them again.
    ///
    /// The Edit surface re-derives its highlighter in `view` and repaints at
    /// once; a [`DiffModel`] carries baked spans and would keep showing the
    /// previous palette until the next revision happened to rebuild it.
    pub fn set_syntax_theme(&mut self, theme: crate::settings::SyntaxTheme) {
        if self.syntax_theme == theme {
            return;
        }
        self.syntax_theme = theme;
        self.discard_rendered_diffs();
        if self.language.hover_visible {
            self.language
                .hover_fences
                .sync(theme, [&self.language.hover]);
        }
        if self.markdown_mode == MarkdownMode::Preview
            && let DocumentState::Editable(document) = &mut self.document
        {
            document.sync_markdown(theme);
        }
    }

    /// Drops every comparison built with a previous presentation.
    ///
    /// The one on screen stays readable until its successor arrives, which
    /// keeps what the reader unfolded and the row they are on, and keeps the
    /// editor's added-line markers: those name source lines, which no
    /// presentation changes. A working comparison already in flight is
    /// styled the old way, so it is cancelled and started again.
    fn discard_rendered_diffs(&mut self) {
        self.diff_presentation = self.diff_presentation.wrapping_add(1);
        if let Some(active) = &self.working_diff.active
            && active.mode == WorkingDiffMode::Full
        {
            active.cancellation.cancel();
        }
        if let Some(path) = self.selected.as_ref().map(|file| file.path.clone())
            && let Some(index) = self.diffs.iter().position(|(basis, state)| {
                *basis == self.diff_basis && matches!(state, DiffState::Ready(..))
            })
        {
            let (basis, state) = self.diffs.remove(index);
            self.stale_diff = Some(RetainedDiff {
                path,
                basis,
                state,
                restyle: true,
            });
        }
        self.diffs.clear();
        self.diff_layout_revision = self.diff_layout_revision.wrapping_add(1);
    }

    pub fn set_diff_hide_unchanged(&mut self, enabled: bool) -> Task<RepositoryAction> {
        if self.diff_hide_unchanged == enabled {
            return Task::none();
        }
        let anchor = self.current_diff_viewport();
        self.diff_hide_unchanged = enabled;
        for (_, state) in &mut self.diffs {
            if let DiffState::Ready(RenderedDiff::Text { model, .. }, layout) = state {
                layout.set_folding(model, enabled);
            }
        }
        if let Some(RetainedDiff {
            state: DiffState::Ready(RenderedDiff::Text { model, .. }, layout),
            ..
        }) = &mut self.stale_diff
        {
            layout.set_folding(model, enabled);
        }
        self.diff_layout_revision = self.diff_layout_revision.wrapping_add(1);
        self.apply_diff_viewport(anchor);
        self.capture_diff_viewport();
        self.restore_visible_scroll()
    }

    /// Re-renders the open document page for `theme`.
    ///
    /// A page's colours are baked into its pixels when it is rasterized, so a
    /// document opened under a light shell stays a glaring white sheet on a
    /// dark one until the page is rendered again. Anything that is not a
    /// document, and a page whose tone the theme does not change, renders
    /// nothing.
    pub fn retone_document(
        &mut self,
        card: CardId,
        theme: &cosmic::Theme,
    ) -> Task<RepositoryAction> {
        if let DocumentState::Editable(document) = &mut self.document {
            let dark = theme.theme_type.is_dark();
            if document.diagram_dark != dark {
                document.diagram_dark = dark;
                document.diagram_tone_generation = document.diagram_tone_generation.wrapping_add(1);
                document.diagrams.clear();
                document.diagram_cancel = None;
                document.diagram_pending = None;
                return self.diagram_task(card);
            }
            return Task::none();
        }
        let DocumentState::Pdf {
            page,
            zoom,
            chosen_tone,
            ..
        } = &self.document
        else {
            return Task::none();
        };
        // A tone the reader picked is theirs to keep.
        if chosen_tone.is_some() {
            return Task::none();
        }
        let (page, zoom) = (*page, *zoom);
        let tone = pdf_tone(theme);
        // The tone the application's theme now asks for. Recording it is what
        // lets a render that lands afterwards tell whether it was rasterized
        // for the theme in force or for the one on its way out.
        self.document_tone = tone;
        self.update(RepositoryAction::PdfPage {
            card,
            page,
            tone,
            zoom,
        })
    }

    /// The selection in the buffer on screen, including one a Reload keeps
    /// while it reads, so Copy still works then.
    pub fn selected_text(&self) -> Option<String> {
        match &self.document {
            DocumentState::Editable(document)
            | DocumentState::Loading {
                predecessor: Some(document),
            } => document.content.selection(),
            _ => None,
        }
    }

    pub fn list_directory(&mut self, card: CardId, path: PathBuf) -> Task<RepositoryAction> {
        if !self.directory_only {
            return Task::none();
        }
        if self.listed_directories.contains(&path) {
            return Task::none();
        }
        self.listed_directories.insert(path.clone());
        self.directory_listing_task(card, path)
    }

    /// Re-lists every directory the user has expanded.
    ///
    /// A refresh replaces the root listing; without this the tree would keep
    /// showing whatever the children looked like when they were first
    /// expanded, and [`RepositoryRuntime::list_directory`]'s memo would never
    /// let them be read again.
    fn relist_expanded_directories(&mut self, card: CardId) -> Task<RepositoryAction> {
        if !self.directory_only {
            return Task::none();
        }
        let expanded: Vec<PathBuf> = self
            .listed_directories
            .iter()
            .filter(|path| !path.as_os_str().is_empty())
            .cloned()
            .collect();
        Task::batch(
            expanded
                .into_iter()
                .map(|path| self.directory_listing_task(card, path)),
        )
    }

    fn directory_listing_task(&self, card: CardId, path: PathBuf) -> Task<RepositoryAction> {
        let identity = AsyncIdentity {
            card,
            worktree: self.descriptor.worktree.clone(),
            path,
            generation: self.file_list_generation,
        };
        let worktree = identity.worktree.clone();
        let relative = identity.path.clone();
        let host = self.host.clone();
        cosmic::task::future(async move {
            let result =
                tokio::task::spawn_blocking(move || host.list_directory(&worktree, &relative))
                    .await
                    .map_err(|error| format!("folder listing failed: {error}"))
                    .and_then(|result| result);
            RepositoryAction::DirectoryListed { identity, result }
        })
    }

    /// Folds a fresh root listing into the folder tree already on screen.
    ///
    /// A folder tab's expanded children exist only as rows appended by
    /// [`RepositoryAction::DirectoryListed`], and
    /// [`load_directory_files`] lists the root level alone, so installing its
    /// result wholesale is what snapped every open folder shut on each
    /// ten-second refresh tick. Rows under a still-expanded directory are
    /// kept; rows whose parent has gone are dropped, and the expansion that
    /// named it is forgotten with them.
    fn merge_directory_listing(&mut self, root: Vec<RepositoryFile>) -> Vec<RepositoryFile> {
        if !self.directory_only || self.listed_directories.len() <= 1 {
            return root;
        }
        let FileListState::Ready(previous) = &self.files else {
            return root;
        };
        let mut merged = root;
        merged.extend(
            previous
                .iter()
                .filter(|file| {
                    file.path
                        .parent()
                        .is_some_and(|parent| !parent.as_os_str().is_empty())
                })
                .cloned(),
        );
        merged.sort_by(|left, right| left.path.cmp(&right.path));
        merged.dedup_by(|left, right| left.path == right.path);
        // A parent sorts before its children, so one pass decides which
        // expansions still have a directory to hang from.
        let listed = std::mem::take(&mut self.listed_directories);
        let mut expanded = BTreeSet::from([PathBuf::new()]);
        merged.retain(|file| {
            if !expanded.contains(file.path.parent().unwrap_or(Path::new(""))) {
                return false;
            }
            if file.directory && listed.contains(&file.path) {
                expanded.insert(file.path.clone());
            }
            true
        });
        self.listed_directories = expanded;
        merged
    }

    /// Performs the editor context menu's clipboard commands.
    fn clipboard(&mut self, card: CardId, op: ClipboardOp) -> Task<RepositoryAction> {
        match op {
            ClipboardOp::Copy => self
                .selected_text()
                .map_or_else(Task::none, iced::clipboard::write),
            ClipboardOp::Cut => {
                // A Reload's read refuses the deletion, so copying here would
                // leave the text in place.
                if self.retains_reload_buffer() {
                    return Task::none();
                }
                let Some(text) = self.selected_text() else {
                    return Task::none();
                };
                Task::batch([
                    iced::clipboard::write(text),
                    self.update(RepositoryAction::EditorAction {
                        card,
                        action: text_editor::Action::Edit(text_editor::Edit::Delete),
                    }),
                ])
            }
            ClipboardOp::Paste => {
                let Some(path) = self.selected_path() else {
                    return Task::none();
                };
                if !self.editable_surface_visible() {
                    return Task::none();
                }
                let identity = self.current_identity(card, path.to_path_buf());
                iced::clipboard::read().and_then(move |text| {
                    cosmic::task::message(RepositoryAction::ClipboardPasteRead {
                        identity: identity.clone(),
                        text: Arc::new(text),
                    })
                })
            }
            ClipboardOp::SelectAll => self.update(RepositoryAction::EditorAction {
                card,
                action: text_editor::Action::SelectAll,
            }),
        }
    }

    pub fn search_directory(&mut self, card: CardId, query: String) -> Task<RepositoryAction> {
        if !self.directory_only {
            return Task::none();
        }
        self.file_search_cancel.cancel();
        if query.trim().is_empty() {
            return Task::none();
        }
        let token = CancellationToken::new();
        self.file_search_cancel = token.clone();
        self.file_search_generation = self.file_search_generation.wrapping_add(1).max(1);
        let generation = self.file_search_generation;
        let worktree = self.descriptor.worktree.clone();
        let host = self.host.clone();
        cosmic::task::future(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            if token.is_cancelled() {
                return RepositoryAction::DirectorySearchLoaded {
                    card,
                    generation,
                    query,
                    result: Ok(FileMatches::default()),
                };
            }
            let search_token = token.clone();
            let search_query = query.clone();
            let result = tokio::task::spawn_blocking(move || {
                host.search_files(&worktree, &search_query, &search_token)
            })
            .await
            .map_err(|error| format!("file search failed: {error}"))
            .and_then(|result| result);
            RepositoryAction::DirectorySearchLoaded {
                card,
                generation,
                query,
                result,
            }
        })
    }

    pub fn file_search_generation(&self) -> u64 {
        self.file_search_generation
    }

    pub fn cancel_file_search(&mut self) {
        self.file_search_cancel.cancel();
        self.file_search_generation = self.file_search_generation.wrapping_add(1);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn post_persist_failure_fixture(card: CardId) -> (Self, RepositoryAction) {
        let path = PathBuf::from("notes.txt");
        let descriptor = RepositoryView {
            selected_file: None,
            project: crate::model::ProjectId::new(),
            repository: PathBuf::from("/repo/.git"),
            worktree: PathBuf::from("/repo"),
        };
        let mut runtime = Self::new(descriptor);
        runtime.generation = 1;
        runtime.files = FileListState::Ready(vec![RepositoryFile {
            path: path.clone(),
            staged_old_path: None,
            unstaged_old_path: None,
            staged: false,
            unstaged: true,
            status: Some(" M".into()),
            directory: false,
            index_oid: None,
        }]);
        runtime.selected = runtime.file(&path).cloned();
        let identity = AsyncIdentity {
            card,
            worktree: PathBuf::from("/repo"),
            path: path.clone(),
            generation: 1,
        };
        let mut document =
            EditorDocument::unlinked(path, "A\n".into(), blake3::hash(b"A\n"), false);
        document.content = text_editor::Content::with_text("A\n");
        document.dirty = false;
        document.revision = 2;
        document.active_save = Some(SaveTicket {
            id: 1,
            identity: identity.clone(),
            revision: 1,
            history_revision: if content_matches(&document.content, "B\n") {
                document.history.revision()
            } else {
                u64::MAX
            },
            snapshot_source: text_editor::Content::<cosmic::Renderer>::with_text("B\n")
                .text_snapshot(),
            snapshot: "B\n".into(),
        });
        runtime.document = DocumentState::Editable(document);
        let completion = RepositoryAction::SaveFinished {
            identity,
            ticket: 1,
            revision: 1,
            saved_text: "B\n".into(),
            result: Ok(SaveOutcome::Saved {
                content_hash: blake3::hash(b"B\n"),
                durability: SaveDurability::Unconfirmed {
                    error: "injected parent sync failure".into(),
                },
            }),
        };
        (runtime, completion)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn post_persist_warning_fixture(card: CardId) -> Self {
        let (mut runtime, completion) = Self::post_persist_failure_fixture(card);
        let _ = runtime.update(completion);
        runtime
    }

    /// A runtime whose file list is `Ready` with exactly `paths` and nothing
    /// else: no selection, no open document, no save in flight.
    ///
    /// For callers that need [`Self::can_open_file`] to answer truthfully
    /// without also inheriting a fixture's document state.
    #[cfg(any(test, feature = "test-support"))]
    pub fn file_list_fixture(descriptor: RepositoryView, paths: &[&str]) -> Self {
        let mut runtime = Self::new(descriptor);
        runtime.files = FileListState::Ready(
            paths
                .iter()
                .map(|path| RepositoryFile {
                    path: PathBuf::from(path),
                    staged_old_path: None,
                    unstaged_old_path: None,
                    staged: false,
                    unstaged: true,
                    status: Some(" M".into()),
                    directory: false,
                    index_oid: None,
                })
                .collect(),
        );
        runtime
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn dirty_fixture(card: CardId) -> Self {
        let (mut runtime, _) = Self::post_persist_failure_fixture(card);
        let DocumentState::Editable(document) = &mut runtime.document else {
            unreachable!("post-persist fixture has an editable document");
        };
        document.content = text_editor::Content::with_text("unsaved\n");
        document.dirty = true;
        document.revision = 1;
        document.active_save = None;
        runtime
    }

    #[cfg(test)]
    pub(crate) fn durable_active_save_completion(&self) -> RepositoryAction {
        let DocumentState::Editable(document) = &self.document else {
            panic!("test fixture requires an editable document");
        };
        let ticket = document
            .active_save
            .as_ref()
            .expect("test fixture requires an active save");
        RepositoryAction::SaveFinished {
            identity: ticket.identity.clone(),
            ticket: ticket.id,
            revision: ticket.revision,
            saved_text: ticket.snapshot.clone(),
            result: Ok(SaveOutcome::Saved {
                content_hash: blake3::hash(ticket.snapshot.as_bytes()),
                durability: SaveDurability::Durable,
            }),
        }
    }

    /// A card whose file list is loaded and whose `notes.txt` selection is
    /// still in flight, plus the identity that selection's load will carry.
    ///
    /// `other.txt` is listed too, so a test can open a second file over the
    /// first the way the file list does.
    #[cfg(test)]
    pub(crate) fn lsp_selection_fixture(card: CardId) -> (Self, AsyncIdentity) {
        Self::selection_fixture(card, "notes.txt")
    }

    /// The same fixture under a chosen file name, so a test can vary the one
    /// thing a selection tells the highlighter: the extension it was opened
    /// under.
    #[cfg(any(test, feature = "test-support"))]
    pub fn selection_fixture(card: CardId, name: &str) -> (Self, AsyncIdentity) {
        let path = PathBuf::from(name);
        let descriptor = RepositoryView {
            selected_file: None,
            project: crate::model::ProjectId::new(),
            repository: PathBuf::from("/repo/.git"),
            worktree: PathBuf::from("/repo"),
        };
        let mut runtime = Self::new(descriptor);
        runtime.files = FileListState::Ready(
            [name, "other.txt"]
                .into_iter()
                .map(|path| RepositoryFile {
                    path: PathBuf::from(path),
                    staged_old_path: None,
                    unstaged_old_path: None,
                    staged: false,
                    unstaged: true,
                    status: Some(" M".into()),
                    directory: false,
                    index_oid: None,
                })
                .collect(),
        );
        // Drives the real selection path so the generation, the selection and
        // the loading document agree the way they do in the application.
        drop(runtime.open_file(card, path.clone()));
        let identity = AsyncIdentity {
            card,
            worktree: PathBuf::from("/repo"),
            path,
            generation: runtime.generation,
        };
        (runtime, identity)
    }

    /// The same card once `notes.txt` has loaded as an editable buffer holding
    /// `text`, with the resulting intents still queued.
    #[cfg(any(test, feature = "test-support"))]
    pub fn lsp_open_fixture(card: CardId, text: &str) -> (Self, AsyncIdentity) {
        let (mut runtime, identity) = Self::open_fixture(card, "notes.txt", text);
        runtime.set_lsp_document(Some(LspDocumentId(0)));
        (runtime, identity)
    }

    /// An unstaged file with its comparison on screen, for callers that
    /// change the settings comparisons are presented in.
    #[cfg(any(test, feature = "test-support"))]
    pub fn shown_diff_fixture(card: CardId) -> Self {
        let (mut runtime, _) = Self::open_fixture(card, "notes.txt", "added\nkept\n");
        runtime.source_surface = SourceSurface::Diff;
        runtime.set_diff_state(
            DiffBasis::IndexToWorktree,
            DiffState::ready(RenderedDiff::Text {
                model: crate::diff_view::build_diff("removed\nkept\n", "added\nkept\n"),
                old_label: "Index".into(),
                new_label: "Working tree".into(),
            }),
        );
        runtime
    }

    /// Whether the comparison on screen has been requested again: from Git,
    /// or, for one retained only for a restyle, rebuilt from the live buffer,
    /// which then asks Git nothing. A cancelled or differently styled rebuild
    /// does not count.
    #[cfg(any(test, feature = "test-support"))]
    pub fn requests_shown_diff(&self) -> bool {
        matches!(
            self.diff_state(&self.diff_basis),
            Some(DiffState::Loading { .. })
        ) || (self
            .retained_diff()
            .is_some_and(|retained| retained.restyle)
            && (self.working_diff.timer.is_some()
                || self.working_diff.active.as_ref().is_some_and(|active| {
                    active.presentation == self.diff_presentation
                        && !active.cancellation.is_cancelled()
                })))
    }

    /// The same, under a chosen file name.
    #[cfg(any(test, feature = "test-support"))]
    pub fn open_fixture(card: CardId, name: &str, text: &str) -> (Self, AsyncIdentity) {
        let (mut runtime, identity) = Self::selection_fixture(card, name);
        drop(runtime.update(RepositoryAction::FileLoaded {
            identity: identity.clone(),
            result: Ok(LoadedFile {
                source: identity.path.clone(),
                content: FileContent::Editable {
                    text: text.into(),
                    content_hash: blake3::hash(text.as_bytes()),
                    markdown: false,
                },
            }),
        }));
        (runtime, identity)
    }

    /// Completion that reports the in-flight save found the file changed
    /// underneath it.
    #[cfg(test)]
    pub(crate) fn conflicted_active_save_completion(&self) -> RepositoryAction {
        let DocumentState::Editable(document) = &self.document else {
            panic!("test fixture requires an editable document");
        };
        let ticket = document
            .active_save
            .as_ref()
            .expect("test fixture requires an active save");
        RepositoryAction::SaveFinished {
            identity: ticket.identity.clone(),
            ticket: ticket.id,
            revision: ticket.revision,
            saved_text: ticket.snapshot.clone(),
            result: Ok(SaveOutcome::Conflict {
                disk_hash: blake3::hash(b"changed underneath the editor"),
            }),
        }
    }

    /// Drives a document load as the shell would, including the re-read the
    /// runtime starts when its watch invalidates a read, and reports whether
    /// the real file worker answered. Other follow-up tasks are dropped.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn settle_document_read(&mut self, task: Task<RepositoryAction>) -> bool {
        test_support::finish(self, task).await.answered()
    }

    /// Whether `action` is a file-read completion for the selected document.
    /// Shell-level drivers check this before applying the action.
    #[cfg(any(test, feature = "test-support"))]
    pub fn accepts_document_read(&self, action: &RepositoryAction) -> bool {
        matches!(action,
            RepositoryAction::FileLoadedAt { identity, .. }
                | RepositoryAction::DocumentReloaded { identity, .. }
                if self.accepts_selected(identity))
    }

    /// Whether an accepted read left the document loading behind a re-read.
    #[cfg(any(test, feature = "test-support"))]
    pub fn rereading_document(&self) -> bool {
        matches!(self.document, DocumentState::Loading { .. }) && self.document_reading
    }

    /// Apply only navigation for this exact pane recipe. Shared projections can
    /// replace the recipe but cannot replace another window's local selection.
    pub fn restore_navigation(&mut self, navigation: &crate::model::RepositoryNavigation) {
        if navigation.project != self.descriptor.project
            || navigation.worktree != self.descriptor.worktree
            || navigation
                .selected_file
                .as_ref()
                .is_none_or(|path| crate::repository::RepoPath::parse(path).is_err())
            || self
                .descriptor
                .selected_file
                .as_ref()
                .is_some_and(|path| Some(path) != navigation.selected_file.as_ref())
        {
            return;
        }
        self.restored_navigation = Some(navigation.clone());
    }

    pub fn navigation(&self) -> Option<crate::model::RepositoryNavigation> {
        if self.committed_selection.is_some() {
            return None;
        }
        let file = self.selected.as_ref()?;
        let editor = if let DocumentState::Editable(document) = &self.document {
            let cursor = document.content.cursor();
            let position = |position: text_editor::Position| crate::model::EditorPosition {
                line: position.line,
                column: position.column,
            };
            let scroll = if self.editable_surface_visible() {
                document.content.scroll_position()
            } else {
                self.viewports.editor
            };
            Some(crate::model::EditorNavigation {
                caret: position(cursor.position),
                selection: cursor.selection.map(position),
                scroll_line: scroll.line,
                scroll_vertical: scroll.vertical,
                scroll_horizontal: scroll.horizontal,
            })
        } else {
            self.pending_editor_navigation
                .as_ref()
                .filter(|(path, _)| *path == file.path)
                .map(|(_, editor)| *editor)
        };
        Some(crate::model::RepositoryNavigation {
            project: self.descriptor.project,
            worktree: self.descriptor.worktree.clone(),
            selected_file: Some(file.path.clone()),
            editor,
        })
    }

    pub fn initial_load(&mut self, card: CardId) -> Task<RepositoryAction> {
        if (self.descriptor.selected_file.is_some()
            || self
                .restored_navigation
                .as_ref()
                .is_some_and(|navigation| navigation.selected_file.is_some()))
            && let Err(error) = self.protect_editor_worktree(&self.descriptor.worktree.clone())
        {
            let path = self
                .descriptor
                .selected_file
                .clone()
                .or_else(|| {
                    self.restored_navigation
                        .as_ref()
                        .and_then(|navigation| navigation.selected_file.clone())
                })
                .expect("the protected load has a selected file");
            self.fail_file_open(card, path, &error);
            return Task::none();
        }
        if let Some(navigation) = self.restored_navigation.take() {
            let listing = if self.descriptor.selected_file.is_none() {
                // The direct file read can precede the initial Git listing.
                // Install that listing's current status without replacing the buffer.
                self.mutation_refresh_pending = true;
                self.initial_load(card)
            } else {
                self.files = FileListState::Ready(Vec::new());
                Task::none()
            };
            if let Some(path) = navigation.selected_file {
                let load = self.open_file_entry(
                    card,
                    RepositoryFile {
                        path: path.clone(),
                        ..RepositoryFile::default()
                    },
                );
                self.pending_editor_navigation = navigation.editor.map(|editor| (path, editor));
                return Task::batch([listing, load]);
            }
            return listing;
        }
        if let Some(path) = self.descriptor.selected_file.clone() {
            return if self.blocks_navigation() {
                Task::none()
            } else {
                self.files = FileListState::Ready(Vec::new());
                self.open_file(card, path)
            };
        }
        if self.file_list_read_outstanding() {
            self.file_list_refresh_queued = true;
            return Task::none();
        }
        self.files = FileListState::Loading;
        // An explicit load has already thrown the mounted list away, so the
        // "nothing changed" short-circuit would leave the card on `Loading`
        // forever. Only a background refresh, which keeps its list, may take
        // that path.
        self.file_list_digest = None;
        self.background_file_refresh = false;
        self.load_files(card)
    }

    /// Reuses a clean file pane without resetting async generations: an older
    /// read must not win after links switch A → B → A before loading finishes.
    pub fn retarget_file(&mut self, card: CardId, view: RepositoryView) -> Task<RepositoryAction> {
        if self.descriptor.selected_file.is_none()
            || view.selected_file.is_none()
            || self.blocks_navigation()
        {
            return Task::none();
        }
        let protection = self.protect_editor_worktree(&view.worktree);
        if self.descriptor.worktree != view.worktree {
            self.original_editor_root = None;
            self.original_read_attested = false;
            self.file_histories.clear();
            // The host tracks mutations per worktree, and this pane has left
            // the one it was told about.
            self.index_mutation_in_flight = false;
            // The same path there names another file, which no Reload of
            // this buffer may take as an edit of it, and whose place, view
            // and history are its own.
            if matches!(self.document, DocumentState::Editable(_)) {
                self.push_lsp_close();
                self.document = DocumentState::None;
            }
            self.kept_read_attested = false;
            self.selected = None;
        }
        self.descriptor = view;
        self.retained_viewports.clear();
        if let Err(error) = protection {
            self.fail_file_open(
                card,
                self.descriptor
                    .selected_file
                    .clone()
                    .expect("a retargeted file pane has a selected file"),
                &error,
            );
            return Task::none();
        }
        self.initial_load(card)
    }

    /// Forgets histories bound to a path whose identity changed, including
    /// histories opened through links to it.
    pub fn invalidate_file_history(&mut self, path: &Path) {
        self.file_histories.invalidate(path);
        if let DocumentState::Editable(document) = &mut self.document
            && (document.path == path || document.source == path)
            && !document.dirty
            && document.active_save.is_none()
        {
            document.history.clear();
            document.saved_history_revision = document.history.revision();
            document.reload_undo = None;
        }
    }

    /// Poll only visible panes. Keep the mounted list, viewport, and document
    /// intact while discovering external changes, and never overlap a read.
    pub fn refresh_visible(&mut self, card: CardId) -> Task<RepositoryAction> {
        if self.descriptor.selected_file.is_some() {
            return Task::none();
        }
        if self.file_list_read_outstanding() {
            return Task::none();
        }
        self.background_file_refresh = true;
        self.load_files(card)
    }

    /// Whether a file-list read is genuinely still in flight.
    ///
    /// A read whose result the shell dropped would otherwise wedge this card
    /// on `file_list_loading` for the rest of the session, and a card that
    /// silently stops refreshing is a far worse failure than one redundant
    /// Git read a minute.
    fn file_list_read_outstanding(&self) -> bool {
        self.file_list_loading
            && self
                .file_list_started
                .is_some_and(|started| started.elapsed() < LOST_FILE_LIST_READ)
    }

    fn load_files(&mut self, card: CardId) -> Task<RepositoryAction> {
        self.file_list_loading = true;
        self.file_list_started = Some(Instant::now());
        self.file_list_generation = self.file_list_generation.wrapping_add(1).max(1);
        // The expanded set is deliberately *not* cleared. In a folder tab the
        // children of an expanded directory exist only as rows this memo
        // admitted, so forgetting them here is what made every open folder
        // snap shut on each ten-second refresh tick. The root listing is
        // merged into the existing tree instead, and every retained
        // expansion is re-listed so external changes still show up.
        self.listed_directories.insert(PathBuf::new());
        let identity = AsyncIdentity {
            card,
            worktree: self.descriptor.worktree.clone(),
            path: PathBuf::from("."),
            generation: self.file_list_generation,
        };
        let cancellation = CancellationToken::new();
        // Replacing the job cancels the read it supersedes.
        self.file_list_read = Some(FileListReadJob(cancellation.clone()));
        files_task(
            self.host.clone(),
            identity,
            self.directory_only,
            self.file_list_digest,
            Arc::clone(&self.file_list_deposit),
            cancellation,
        )
    }

    /// Refreshes Git's status and mutable comparisons without replacing the
    /// open buffer or changing the identity of its loads and saves.
    pub fn refresh_after_mutation(&mut self, card: CardId) -> Task<RepositoryAction> {
        // A file pane lists no files, so there is no status to refresh, and
        // no file list would ever arrive to settle one: a pending refresh
        // would stay pending and reopen the file, caret, history and all,
        // after every later save. What the mutation may have done to the
        // file itself, such as a discard, is read in the background and
        // taken as an edit like any other change on disk.
        if self.descriptor.selected_file.is_some() {
            if matches!(self.document, DocumentState::Editable(_)) {
                self.document_reload_pending = true;
                // A comparison it shows against the index or `HEAD` may have
                // moved with the mutation; the one on screen stays until
                // Git's replaces it.
                self.retain_displayed_diff();
                self.drop_mutable_diffs();
                return Task::batch([
                    self.reload_changed_document(card),
                    self.ensure_current_diff(card),
                ]);
            }
            return self.initial_load(card);
        }
        self.mutation_refresh_pending = true;
        self.retain_displayed_diff();
        // Resolved branch ranges and commits name immutable objects.
        self.drop_mutable_diffs();
        self.initial_load(card)
    }

    /// Keeps the shown comparison against something Git may since have
    /// changed on screen until Git's answer replaces it.
    fn retain_displayed_diff(&mut self) {
        if let Some(path) = self.selected.as_ref().map(|file| file.path.clone())
            && let Some(index) = self.diffs.iter().position(|(basis, state)| {
                *basis == self.diff_basis
                    && !basis.is_immutable()
                    && matches!(state, DiffState::Ready(..))
            })
        {
            let (basis, state) = self.diffs.remove(index);
            self.stale_diff = Some(RetainedDiff {
                path,
                basis,
                state,
                restyle: false,
            });
        }
    }

    /// Drops the comparisons Git may since have changed.
    fn drop_mutable_diffs(&mut self) {
        self.diffs.retain(|(basis, _)| basis.is_immutable());
        self.expect_git_comparison();
    }

    /// A comparison kept on screen may now be out of date in what it
    /// compares, not just in its style, so only Git may replace it.
    fn expect_git_comparison(&mut self) {
        if let Some(retained) = &mut self.stale_diff {
            retained.restyle = false;
        }
    }

    fn refresh_selected_status(&mut self, card: CardId) -> Task<RepositoryAction> {
        let Some(path) = self.selected.as_ref().map(|file| file.path.clone()) else {
            return Task::none();
        };
        // A discarded untracked file or committed deletion can disappear from
        // the list entirely. Keep its buffer, but remove all obsolete Git facts.
        // The row stays the path that was opened. A link's comparisons follow
        // the target, which is decided again below from the buffer.
        let file = self.file(&path).cloned().unwrap_or_else(|| RepositoryFile {
            path: path.clone(),
            ..RepositoryFile::default()
        });
        self.selected = Some(file);
        let Some(subject) = self.subject_file() else {
            return Task::none();
        };
        if !self.file_has_basis(&subject, &self.diff_basis) && self.basis_resolution.is_none() {
            self.diff_basis = if subject.unstaged {
                DiffBasis::IndexToWorktree
            } else {
                DiffBasis::HeadToIndex
            };
            if !subject.changed() {
                self.set_source_surface(SourceSurface::Editor);
            }
            self.reset_diff_viewports();
        }
        self.ensure_current_diff(card)
    }

    /// Removes and returns every protocol notification the open buffer has
    /// earned since the last drain, oldest first.
    ///
    /// The application performs them in order against its
    /// [`crate::lsp::LspManager`]. Draining is destructive because a
    /// notification performed twice is worse than one performed late.
    pub fn take_lsp_intents(&mut self) -> Vec<LspIntent> {
        self.flush_lsp_change();
        let intents = std::mem::take(&mut self.lsp_intents);
        // A language server runs on this computer, where a device's files
        // are not.
        if !self.host.is_local() {
            return Vec::new();
        }
        intents
    }

    /// The editor edits behind the `didChange` this drain carries, oldest
    /// first, so the boundary can send content ranges instead of the whole
    /// document.
    ///
    /// Empty means the transition cannot be described as ranges — a buffer
    /// rebuilt wholesale, a keystroke this runtime does not model — and the
    /// caller must send the full text, which [`LspIntent::Change`] carries
    /// regardless.
    ///
    /// Drain *after* [`RepositoryRuntime::take_lsp_intents`]: that call is
    /// what materialises the change these edits describe.
    #[must_use]
    pub fn take_lsp_edits(&mut self) -> Vec<LspTextEdit> {
        if !std::mem::replace(&mut self.lsp_edits_exact, true) {
            self.lsp_edits.clear();
            return Vec::new();
        }
        std::mem::take(&mut self.lsp_edits)
    }

    /// Identity of the open buffer at the LSP boundary, if the application
    /// gave it one.
    #[must_use]
    pub fn lsp_document(&self) -> Option<LspDocumentId> {
        self.lsp_document
    }

    /// Records the identity the application minted for the open buffer, or
    /// clears it once the buffer has been closed at the boundary.
    pub fn set_lsp_document(&mut self, doc: Option<LspDocumentId>) {
        if self.lsp_document != doc {
            self.language = EditorLanguageState::default();
        }
        self.lsp_document = doc;
    }

    /// The caret as the protocol counts it: Unicode scalars, not bytes, and
    /// lines as [`crate::lsp`] breaks them rather than as the editor does.
    ///
    /// `None` when no editable buffer is open, which is also every case where
    /// a hover or completion request would have nothing to ask about.
    #[must_use]
    pub fn cursor_position(&self) -> Option<LspPosition> {
        let DocumentState::Editable(document) = &self.document else {
            return None;
        };
        caret_position(&document.content, document.content.cursor().position)
    }

    pub fn diagnostic_navigation_available(&self) -> bool {
        self.editable_surface_visible() && !self.language.diagnostics.is_empty()
    }

    /// The caret as an external editor counts it, so the selected file opens
    /// there where the reader left it.
    ///
    /// `None` unless the selected file's own buffer is open. A buffer with
    /// unsaved edits still reports its caret, although the external editor
    /// opens the saved file: the position is then approximate, and VS Code
    /// and Zed clamp a line or column past the end to the nearest place.
    #[must_use]
    pub fn external_caret(&self) -> Option<crate::external_editor::Caret> {
        let DocumentState::Editable(document) = &self.document else {
            return None;
        };
        if self.selected_path() != Some(document.path.as_path()) {
            return None;
        }
        external_caret(&document.content, document.content.cursor().position)
    }

    pub fn set_editor_diagnostics(&mut self, diagnostics: Vec<crate::lsp::LspDiagnostic>) {
        self.language.marks = if let DocumentState::Editable(document) = &self.document {
            text_editor::Diagnostics::new(
                diagnostics
                    .iter()
                    .filter_map(|diagnostic| {
                        Some(text_editor::Diagnostic {
                            start: caret_for_position(&document.content, diagnostic.range.start)?,
                            end: caret_for_position(&document.content, diagnostic.range.end)?,
                            severity: diagnostic.severity,
                        })
                    })
                    .collect(),
            )
        } else {
            text_editor::Diagnostics::default()
        };
        if self.language.hover_diagnostic.is_some() {
            self.dismiss_editor_results();
        }
        self.language.diagnostics = diagnostics;
        self.language.selected_diagnostic = None;
    }

    fn navigate_diagnostic(&mut self, forward: bool) {
        let Some(at) = self.cursor_position() else {
            return;
        };
        let mut order: Vec<_> = self
            .language
            .diagnostics
            .iter()
            .enumerate()
            .map(|(index, item)| (item.range.start, index))
            .collect();
        order.sort_by_key(|entry| entry.0);
        if order.is_empty() {
            return;
        }
        let current = self.language.selected_diagnostic.and_then(|selected| {
            order
                .iter()
                .position(|(position, index)| *index == selected && *position == at)
        });
        let next = if let Some(current) = current {
            if forward {
                (current + 1) % order.len()
            } else {
                (current + order.len() - 1) % order.len()
            }
        } else if forward {
            order
                .iter()
                .position(|(position, _)| *position > at)
                .unwrap_or(0)
        } else {
            order
                .iter()
                .rposition(|(position, _)| *position < at)
                .unwrap_or(order.len() - 1)
        };
        let (position, index) = order[next];
        let diagnostic = self.language.diagnostics[index].clone();
        if self.move_cursor_to(position) {
            self.dismiss_editor_results();
            // Diagnostic.message is plain text, not MarkupContent. In
            // particular HTML/metadata-looking text must not hide a truncation
            // marker or the explicit full-copy control.
            self.set_editor_hover(None, Some(position));
            self.language.hover_diagnostic = Some(diagnostic);
            self.language.selected_diagnostic = Some(index);
        }
    }

    pub fn set_editor_completions(&mut self, items: Vec<LspCompletionItem>) {
        self.language.selected = items.iter().position(|item| item.preselect).unwrap_or(0);
        self.language.completion_popup = true;
        self.language.completion_epoch = CompletionEpoch::new();
        self.language.completions = items.into_iter().map(Arc::new).collect();
        self.language.hide_hover();
    }

    /// Cache the same response for a host that renders its own completion list.
    pub fn set_editor_completion_list(&mut self, items: Vec<LspCompletionItem>) {
        self.set_editor_completions(items);
        self.language.completion_popup = false;
    }

    pub fn editor_completion_targets(&self, card: CardId) -> Vec<CompletionTarget> {
        let Some(first) = self.completion_target(card, 0) else {
            return Vec::new();
        };
        self.language
            .completions
            .iter()
            .enumerate()
            .map(|(index, item)| CompletionTarget {
                identity: first.identity.clone(),
                document: first.document,
                revision: first.revision,
                epoch: first.epoch,
                index,
                item: item.clone(),
            })
            .collect()
    }

    pub fn set_editor_hover(&mut self, markdown: Option<&str>, at: Option<LspPosition>) {
        if let Some(raw) = markdown {
            self.language.hover_diagnostic = None;
            self.language.hover_visible = true;
            let same = self.language.hover_source.as_deref() == Some(raw);
            if !same {
                self.language.hover = crate::code_fence::parse(raw);
                self.language.hover_source = (raw.len() <= HOVER_CACHE_BYTES).then(|| raw.into());
            }
            if !same
                || self.language.hover_fences.theme() != Some(self.syntax_theme)
                || self.language.hover_fences.was_evicted()
            {
                self.language
                    .hover_fences
                    .sync(self.syntax_theme, [&self.language.hover]);
            }
        } else {
            self.language.hide_hover();
        }
        self.language.hover_at = at.and_then(|at| match &self.document {
            DocumentState::Editable(document) => caret_for_position(&document.content, at),
            _ => None,
        });
    }

    /// Changes even for an accepted no-op caret action or a Find round trip.
    /// Controllers use it to retire pending answers without changing text versions.
    pub fn editor_completion_intent(&self) -> u64 {
        self.completion_intent
    }

    pub fn dismiss_editor_results(&mut self) {
        self.language
            .retire_completions(&mut self.completion_intent);
        self.language.hide_hover();
    }

    /// Moves the caret to a protocol position, for jump-to-location.
    ///
    /// Reports whether the position named a line this buffer has; a character
    /// past the end of that line clamps to its end. The caller is responsible
    /// for only passing [`crate::lsp::LspCoordinates::Scalar`] positions: a
    /// location whose target file was not open at the LSP boundary still
    /// carries UTF-16 code units, and this runtime has no way to tell the two
    /// apart from an [`LspPosition`] alone.
    pub fn move_cursor_to(&mut self, at: LspPosition) -> bool {
        let position = match &self.document {
            DocumentState::Editable(document) => caret_for_position(&document.content, at),
            _ => None,
        };
        let Some(position) = position else {
            return false;
        };
        self.language
            .retire_completions(&mut self.completion_intent);
        let DocumentState::Editable(document) = &mut self.document else {
            unreachable!("the validated editor remains mounted");
        };
        // Typing after a jump is a new undo step, like typing after a click.
        document.history.seal();
        document.content.set_cursor(text_editor::Cursor {
            position,
            selection: None,
        });
        true
    }
    /// Where the caret is, for a status readout, while the buffer is on
    /// screen. A Markdown preview, a diff or a file with no text has no
    /// caret to report.
    pub fn caret_status(&self) -> Option<CaretStatus> {
        if !self.editable_surface_visible() {
            return None;
        }
        let DocumentState::Editable(document) = &self.document else {
            return None;
        };
        let cursor = document.content.cursor();
        let characters = |line: usize, column: usize| {
            document
                .content
                .with_line(line, |text, _| {
                    text[..char_boundary(text, column)].chars().count()
                })
                .unwrap_or(0)
        };
        let position = cursor.position;
        let column = characters(position.line, position.column);
        let selected = cursor.selection.and_then(|anchor| {
            if anchor.line == position.line {
                let other = characters(anchor.line, anchor.column);
                (other != column).then(|| SelectionExtent::Characters(other.abs_diff(column)))
            } else {
                // A selection that ends at the start of a line, as selecting
                // whole lines by dragging or Shift+Down leaves it, doesn't
                // take in that line.
                let end = if anchor.line > position.line {
                    anchor
                } else {
                    position
                };
                let touched = anchor.line.abs_diff(position.line) + usize::from(end.column > 0);
                Some(SelectionExtent::Lines(touched))
            }
        });
        Some(CaretStatus {
            line: position.line + 1,
            column: column + 1,
            lines: document.content.line_count(),
            selected,
        })
    }

    /// Whether the selected file is still being read.
    pub fn document_opening(&self) -> bool {
        matches!(self.document, DocumentState::Loading { .. })
    }

    /// How many lines the open buffer has, or `None` without one.
    pub fn line_count(&self) -> Option<usize> {
        match &self.document {
            DocumentState::Editable(document) => Some(document.content.line_count()),
            _ => None,
        }
    }

    /// Moves the caret to `line`, and to `column` on it, both counted from
    /// one as [`CaretStatus`] shows them, and scrolls that line to the middle
    /// of the view. A line past the end goes to the last line, and a column
    /// past the end of its line to the line's end.
    ///
    /// A Markdown preview or a diff switches back to the buffer, since the
    /// reader asked to see a line of it. Returns `None` when there is no
    /// buffer to move in, or it can't be shown yet, as while a save holds
    /// the preview or a comparison with the file on disk covers it;
    /// otherwise the task that shows and focuses it.
    pub fn go_to_line(
        &mut self,
        card: CardId,
        line: usize,
        column: Option<usize>,
    ) -> Option<Task<RepositoryAction>> {
        let shown = self.show_buffer_for_jump(card).ok()?;
        let DocumentState::Editable(document) = &mut self.document else {
            return None;
        };
        let line = line
            .saturating_sub(1)
            .min(document.content.line_count().saturating_sub(1));
        let column = column.map_or(0, |column| {
            document
                .content
                .with_line(line, |text, _| {
                    text.char_indices()
                        .nth(column.saturating_sub(1))
                        .map_or(text.len(), |(byte, _)| byte)
                })
                .unwrap_or(0)
        });
        // Typing after the jump is a new undo step, as after a click.
        document.history.seal();
        document.content.set_cursor(text_editor::Cursor {
            position: text_editor::Position { line, column },
            selection: None,
        });
        document.content.center_caret();
        Some(Task::batch([shown, self.focus_editor(card)]))
    }

    /// Shows the buffer with its caret at `at` and gives it the keyboard, for
    /// a jump the reader asked for from a list of locations, such as a
    /// diagnostic.
    ///
    /// A buffer behind Preview or Diff is brought on screen first: a caret
    /// moved there would land where nobody can see it, and the keystrokes
    /// that follow would go nowhere. Nothing changes when it is refused.
    pub fn reveal_position(
        &mut self,
        card: CardId,
        at: LspPosition,
    ) -> Result<Task<RepositoryAction>, RevealRefusal> {
        let fits = matches!(
            &self.document,
            DocumentState::Editable(document) if caret_for_position(&document.content, at).is_some()
        );
        if !fits {
            return Err(RevealRefusal::NotInBuffer);
        }
        let shown = self.show_buffer_for_jump(card)?;
        self.move_cursor_to(at);
        Ok(Task::batch([shown, self.focus_editor(card)]))
    }

    /// Brings the buffer on screen for a jump the reader asked for, from
    /// Preview or Diff, before the caret moves there.
    ///
    /// Refused while a comparison with the file on disk stands over the
    /// buffer, or while a save holds the preview. The jump, not Find, then
    /// decides where the caret goes: a search started on the way back from
    /// the preview must not, once it finishes, select a match near where the
    /// caret was before the jump.
    fn show_buffer_for_jump(
        &mut self,
        card: CardId,
    ) -> Result<Task<RepositoryAction>, RevealRefusal> {
        if !matches!(self.document, DocumentState::Editable(_)) {
            return Err(RevealRefusal::NotInBuffer);
        }
        // Refused before anything switches, so a refusal changes nothing.
        if self.current_disk_comparison().is_some()
            || (!self.editable_surface_visible() && self.is_saving())
        {
            return Err(RevealRefusal::Busy);
        }
        let mut tasks = Vec::new();
        if self.source_surface != SourceSurface::Editor {
            tasks.push(self.update(RepositoryAction::ApplySourceSurface { card, diff: false }));
        }
        if self.markdown_mode == MarkdownMode::Preview {
            tasks.push(self.update(RepositoryAction::ApplyMarkdownMode {
                card,
                preview: false,
            }));
        }
        if !self.editable_surface_visible() {
            return Err(RevealRefusal::Busy);
        }
        self.find_select_on_finish = false;
        self.language
            .retire_completions(&mut self.completion_intent);
        Ok(Task::batch(tasks))
    }

    /// Keep the search focus policy while allowing normal buffer editing.
    pub fn set_search_mode(&mut self, enabled: bool) {
        self.search_mode = enabled;
    }

    pub fn set_find_preferences(
        &mut self,
        options: crate::editor_search::FindOptions,
        preserve_case: bool,
    ) {
        self.replace_preserve_case = preserve_case;
        if self.find_options != options {
            self.find_options = options;
            self.refresh_find_matches();
        }
        if let Some(active) = &self.find_replacement
            && !self.replacement_is_current(active)
        {
            active.cancellation.cancel();
        }
    }

    /// Apply shared preferences and dispatch any refreshed asynchronous search.
    pub fn update_find_preferences(
        &mut self,
        card: CardId,
        options: crate::editor_search::FindOptions,
        preserve_case: bool,
    ) -> Task<RepositoryAction> {
        self.set_find_preferences(options, preserve_case);
        self.find_task(card)
    }

    pub fn find_preferences(&self) -> (crate::editor_search::FindOptions, bool) {
        (self.find_options, self.replace_preserve_case)
    }

    fn current_selection_scope(&self) -> Option<FindScope> {
        let (DocumentState::Editable(document)
        | DocumentState::Loading {
            predecessor: Some(document),
        }) = &self.document
        else {
            return None;
        };
        let cursor = document.content.selected_cursor();
        let anchor = cursor.selection?;
        let first = (anchor.line, anchor.column);
        let last = (cursor.position.line, cursor.position.column);
        (first != last).then(|| (first.min(last), first.max(last)))
    }

    /// Selects one case-insensitive occurrence in the open buffer and returns
    /// the total number of occurrences.
    pub fn select_text_match(&mut self, query: &str, occurrence: usize) -> Option<usize> {
        let DocumentState::Editable(document) = &self.document else {
            return None;
        };
        let key = FindKey {
            options: crate::editor_search::FindOptions::default(),
            selection: None,
            generation: self.generation,
            revision: document.revision,
            query: query.to_owned(),
        };
        if self.find_cache.as_ref() != Some(&key) {
            self.find_matches = document
                .content
                .find_matches_with(query, Default::default())
                .ok()?;
            self.find_cache = Some(key);
        }
        self.select_cached_match(occurrence)
    }

    fn select_cached_match(&mut self, occurrence: usize) -> Option<usize> {
        if !self.editable_surface_visible() {
            return None;
        }
        self.language
            .retire_completions(&mut self.completion_intent);
        let DocumentState::Editable(document) = &mut self.document else {
            unreachable!("the validated editor remains mounted");
        };
        document.history.seal();
        let total = self.find_matches.len();
        if total == 0 {
            document
                .content
                .perform(text_editor::Action::ClearSelection);
            return None;
        }
        let (start, end) = self
            .find_matches
            .get(occurrence % total)
            .expect("current find occurrence");
        document.content.move_to(text_editor::Cursor {
            position: end,
            selection: Some(start),
        });
        Some(total)
    }

    /// Selects the first case-insensitive occurrence in the open buffer.
    pub fn select_text(&mut self, query: &str) -> bool {
        self.select_text_match(query, 0).is_some()
    }

    /// The focus target of the editable buffer while that buffer is the
    /// surface actually on screen, and `None` while it is not.
    #[must_use]
    pub fn editor_focus_target(&self, card: CardId) -> Option<widget::Id> {
        self.editable_surface_visible()
            .then(|| editor_focus_id(card))
    }

    /// The focus target of the rendered preview while it is the surface on
    /// screen, so the keyboard scrolls it, and `None` while it is not.
    #[must_use]
    pub fn preview_focus_target(&self, card: CardId) -> Option<widget::Id> {
        (matches!(self.document, DocumentState::Editable(_))
            && self.source_surface == SourceSurface::Editor
            && self.markdown_mode == MarkdownMode::Preview
            && self.current_disk_comparison().is_none())
        .then(|| preview_focus_id(card))
    }

    /// Where the keyboard goes when the reader arrives at this pane: the
    /// buffer in Edit, the rendered document in Preview.
    #[must_use]
    pub fn content_focus_target(&self, card: CardId) -> Option<widget::Id> {
        self.editor_focus_target(card)
            .or_else(|| self.preview_arrival_target(card))
    }

    /// The preview's keyboard target for a reader arriving at it, except
    /// that an open find strip over it keeps the keyboard, as it does over
    /// the buffer.
    fn preview_arrival_target(&self, card: CardId) -> Option<widget::Id> {
        self.preview_focus_target(card).map(|preview| {
            if self.find_open {
                find_focus_id(card)
            } else {
                preview
            }
        })
    }

    /// Gives the keyboard to the surface on screen, as
    /// [`Self::content_focus_target`] names it.
    pub fn focus_content<Message: 'static>(&self, card: CardId) -> Task<Message> {
        self.content_focus_target(card)
            .map_or_else(Task::none, iced::widget::operation::focus)
    }

    /// Apply a history visit only to this load. A later open clears the pending position.
    pub fn restore_opening_editor(&mut self, editor: crate::model::EditorNavigation) {
        if matches!(self.document, DocumentState::Loading { .. })
            && let Some(file) = &self.selected
        {
            self.pending_editor_navigation = Some((file.path.clone(), editor));
        }
    }

    /// Goes to `line` and `column`, counted as [`Self::go_to_line`] counts
    /// them, once the file now loading arrives. A later open drops it.
    pub fn go_to_line_on_open(&mut self, line: usize, column: Option<usize>) {
        if matches!(self.document, DocumentState::Loading { .. })
            && let Some(file) = &self.selected
        {
            self.pending_line = Some((file.path.clone(), line, column));
        }
    }

    pub fn restores_editor_navigation(&self, identity: &AsyncIdentity) -> bool {
        self.accepts_selected(identity)
            && self
                .pending_editor_navigation
                .as_ref()
                .is_some_and(|(path, _)| path == &identity.path)
    }

    /// An accepted foreground buffer keeps its focus handoff until the app can
    /// mount it. Reading the file can finish before the first viewport arrives.
    pub fn take_restored_editor_focus(&mut self, card: CardId) -> Option<widget::Id> {
        let identity = self.pending_editor_focus.as_ref()?;
        if identity.card != card || !self.accepts_selected(identity) {
            self.pending_editor_focus = None;
            return None;
        }
        let target = self.loaded_focus_target(card)?;
        self.pending_editor_focus = None;
        Some(target)
    }

    /// Puts the open buffer's caret and view where the pending navigation
    /// names, when it names the open file, answering whether it did.
    fn apply_pending_editor_navigation(&mut self) -> bool {
        let Some((path, editor)) = self.pending_editor_navigation.take() else {
            return false;
        };
        let DocumentState::Editable(document) = &mut self.document else {
            return false;
        };
        if !self.selected.as_ref().is_some_and(|file| file.path == path) {
            return false;
        }
        let position = |position: crate::model::EditorPosition| text_editor::Position {
            line: position.line,
            column: position.column,
        };
        document.content.set_cursor(text_editor::Cursor {
            position: position(editor.caret),
            selection: editor.selection.map(position),
        });
        self.viewports.editor = text_editor::ScrollPosition {
            line: editor.scroll_line,
            vertical: editor.scroll_vertical,
            horizontal: editor.scroll_horizontal,
        };
        // A navigation names the place to read.
        self.viewports.editor_moved = true;
        true
    }

    /// Whether the buffer a Reload keeps on screen holds something the file
    /// on disk does not: unsaved edits or a disk problem. A read that cannot
    /// replace such a buffer leaves it, and nothing may navigate it away
    /// meanwhile. A clean one is only the file being read, and blocks
    /// nothing.
    fn reload_holds_edits(&self) -> bool {
        matches!(
            &self.document,
            DocumentState::Loading {
                predecessor: Some(document)
            } if document.holds_edits()
        )
    }

    /// Whether the pending explicit Reload still owns its predecessor.
    pub fn retains_reload_buffer(&self) -> bool {
        matches!(
            &self.document,
            DocumentState::Loading {
                predecessor: Some(_)
            }
        )
    }

    /// The control a completed read restores when no other control owns input.
    /// A retained Reload keeps a focused Find field with its predecessor.
    pub fn loaded_focus_target(&self, card: CardId) -> Option<widget::Id> {
        self.editor_focus_target(card)
            .map(|editor| match self.last_editor_input {
                EditorInput::Replace if self.find_open && self.replace_open => {
                    replace_focus_id(card)
                }
                EditorInput::Find | EditorInput::Replace if self.find_open => find_focus_id(card),
                _ => editor,
            })
            .or_else(|| self.preview_arrival_target(card))
    }

    /// Whether the editable buffer is the surface actually on screen.
    ///
    /// Only Edit mounts it. The comparison surface renders the diff model, and
    /// Markdown preview renders the parsed document, so neither has a buffer
    /// to focus or search.
    pub fn editable_surface_visible(&self) -> bool {
        let DocumentState::Editable(_) = &self.document else {
            return false;
        };
        self.source_surface == SourceSurface::Editor && self.markdown_mode != MarkdownMode::Preview
    }

    /// Whether an editable document's rendered preview is on screen, which
    /// Find then searches in place of the buffer. A diagram file's preview
    /// is a picture, with no text to search.
    fn preview_surface_visible(&self) -> bool {
        let DocumentState::Editable(document) = &self.document else {
            return false;
        };
        self.source_surface == SourceSurface::Editor
            && self.markdown_mode == MarkdownMode::Preview
            && self.current_disk_comparison().is_none()
            && !preview::standalone(&document.path)
    }

    /// Whether Find has text on screen to search: the buffer, or its
    /// rendered preview. A shell disables its Find command otherwise.
    #[must_use]
    pub fn find_available(&self) -> bool {
        self.editable_surface_visible() || self.preview_surface_visible()
    }

    /// Gives the keyboard to the editable buffer.
    ///
    /// Moving the caret is not enough on its own to *show* a jump: an
    /// unfocused [`text_editor`] draws no caret at all, so a jump into a
    /// buffer the user has not clicked into lands invisibly. Callers that
    /// move the caret programmatically chain this after it.
    pub fn focus_editor<Message: 'static>(&self, card: CardId) -> Task<Message> {
        self.editor_focus_target(card)
            .map_or_else(Task::none, iced::widget::operation::focus)
    }

    /// Whether the find strip is mounted over the open buffer.
    ///
    /// The shell consults this to route Ctrl+F and Escape: a card already
    /// showing find owns them, and one that is not leaves them to the
    /// project-wide meaning.
    #[must_use]
    pub fn find_is_open(&self) -> bool {
        self.find_open
    }

    /// Current selected match (zero based) and total, after the current
    /// query and buffer revision have settled. Pending or closed Find has
    /// no current result; a settled query without matches returns `(0, 0)`.
    pub fn find_match_position(&self) -> Option<(usize, usize)> {
        (self.find_open && self.find_cache.as_ref() == self.wanted_find().as_ref())
            .then_some((self.find_index, self.find_total))
    }

    /// Whether the find strip shows its Replace row.
    #[must_use]
    pub fn replace_is_open(&self) -> bool {
        self.find_open && self.replace_open
    }

    pub fn find_input_is_focused(&self) -> bool {
        self.find_open && self.find_input_focused
    }

    /// Mounts the find strip and selects the occurrence the user is looking
    /// at.
    ///
    /// Seeding from the selection is why Ctrl+F feels instant, and starting
    /// from the caret rather than from occurrence zero is why it does not
    /// throw a reader a thousand lines back up the file. A selection
    /// spanning lines seeds nothing: this search is a substring search, and
    /// a paragraph is not a term anyone meant to look for.
    fn open_find(&mut self, card: CardId) -> Task<RepositoryAction> {
        if !self.find_available() {
            return Task::none();
        }
        self.last_editor_input = EditorInput::Find;
        if self.find_open {
            return iced::widget::operation::focus(find_focus_id(card));
        }
        if self.preview_surface_visible() {
            // The preview has no caret to start from, so the search starts
            // where the reader is looking, once the update after this one
            // has searched and drawn the matches.
            self.find_open = true;
            self.set_search_mode(true);
            self.preview_find_reveal = preview_find::Reveal::FromView;
            return iced::widget::operation::focus(find_focus_id(card));
        }
        if let Some(selection) = self.selected_text()
            && !selection.trim().is_empty()
            && !selection.contains('\n')
        {
            self.find_query = selection;
        }
        self.find_selection_candidate = self.current_selection_scope();
        self.find_open = true;
        self.set_search_mode(true);
        self.select_find_from_caret();
        iced::widget::operation::focus(find_focus_id(card))
    }

    /// Selects the first match at or after the caret's selection. A search
    /// still running elsewhere keeps that origin and selects from it when it
    /// finishes, rather than from wherever the caret is by then.
    fn select_find_from_caret(&mut self) {
        if let DocumentState::Editable(document) = &self.document {
            let cursor = document.content.cursor();
            let origin = cursor.selection.map_or(cursor.position, |anchor| {
                if (anchor.line, anchor.column) < (cursor.position.line, cursor.position.column) {
                    anchor
                } else {
                    cursor.position
                }
            });
            self.find_origin = Some((origin.line, origin.column));
            self.find_origin_past_empty = false;
        }
        self.prepare_find_matches();
        let occurrence = self.occurrence_from_caret();
        self.select_find_match(occurrence);
        if self.find_cache.as_ref() == self.wanted_find().as_ref() {
            self.find_origin = None;
        }
    }

    /// Opens Find with its Replace row showing.
    ///
    /// The keyboard goes to the Replace field once there is something to
    /// replace, as when the selection seeded the query, and to the Find
    /// field while the query is still to be typed.
    fn open_replace(&mut self, card: CardId) -> Task<RepositoryAction> {
        let find = self.open_find(card);
        if !self.find_open || !self.editable_surface_visible() {
            return find;
        }
        self.replace_open = true;
        if self.find_query.is_empty() {
            return find;
        }
        self.last_editor_input = EditorInput::Replace;
        iced::widget::operation::focus(replace_focus_id(card))
    }

    /// Dismisses the find strip and gives the keyboard back to what is on
    /// screen: the buffer, or the preview so it still pages from the keys.
    fn close_find(&mut self, card: CardId) -> Task<RepositoryAction> {
        self.clear_find();
        self.focus_content(card)
    }

    /// Drops the strip and its transient match/selection state.
    fn clear_find(&mut self) {
        self.find_open = false;
        self.find_query.clear();
        self.find_index = 0;
        self.find_total = 0;
        self.find_input_focused = false;
        self.last_editor_input = EditorInput::Source;
        self.reload_input = None;
        self.find_matches.clear();
        self.find_cache = None;
        self.find_snapshot = None;
        self.find_origin = None;
        self.find_error = None;
        self.find_selection = None;
        self.find_selection_revision = None;
        self.find_selection_candidate = None;
        self.find_select_on_finish = false;
        self.preview_find = preview_find::PreviewFind::default();
        self.preview_find_reveal = preview_find::Reveal::Nothing;
        if let Some(active) = &self.find_active {
            active.cancellation.cancel();
        }
        if let Some(active) = &self.find_replacement {
            active.cancellation.cancel();
        }
        self.set_search_mode(false);
    }

    /// Selects one occurrence and records the count that search reported,
    /// which is the only place the count is ever computed.
    fn select_find_match(&mut self, occurrence: usize) {
        self.prepare_find_matches();
        if self.find_cache.as_ref() != self.wanted_find().as_ref() {
            // Keep the requested occurrence while a revision is re-searched;
            // an empty pending result is not a completed zero-match search.
            self.find_index = occurrence;
            self.find_select_on_finish = true;
            return;
        }
        let total = self.select_cached_match(occurrence);
        match total {
            Some(total) => {
                self.find_index = occurrence % total;
                self.find_total = total;
            }
            // No query, or none of it in the buffer: the search already
            // cleared the selection, and there is no count to show.
            None => {
                self.find_index = 0;
                self.find_total = 0;
            }
        }
    }

    fn wanted_find(&self) -> Option<FindKey> {
        let DocumentState::Editable(document) = &self.document else {
            return None;
        };
        // Over the preview, the buffer is not what Find searches; Edit
        // searches it again on the way back.
        if self.preview_surface_visible() {
            return None;
        }
        self.find_open.then(|| FindKey {
            options: self.find_options,
            selection: self.find_selection,
            generation: self.generation,
            revision: document.revision,
            query: self.find_query.clone(),
        })
    }

    /// Small literal searches complete immediately. Regex and larger buffers
    /// scan a reusable immutable snapshot off the update thread, preserving
    /// the engine's greedy semantics rather than enabling earliest-match mode.
    fn prepare_find_matches(&mut self) {
        let Some(wanted) = self.wanted_find() else {
            return;
        };
        if let Some(active) = &self.find_active
            && active.key != wanted
        {
            active.cancellation.cancel();
        }
        if self.find_cache.as_ref() == Some(&wanted) {
            return;
        }
        self.find_matches.clear();
        self.find_total = 0;
        self.find_error = None;
        let DocumentState::Editable(document) = &mut self.document else {
            return;
        };
        if wanted.selection.is_some() && self.find_selection_revision != Some(document.revision) {
            // Native edits, Undo, completion and other transactions can all
            // move a captured span. Never reinterpret its old coordinates as
            // a different region or widen replacement to the whole file.
            self.find_selection_candidate = None;
            self.find_error = Some(
                "The captured selection changed. Select a new range and turn Selection off and on to search it.".into(),
            );
            self.find_cache = Some(wanted);
            return;
        }
        if wanted.query.is_empty()
            || (!wanted.options.regex
                && document.content.line_count() <= 2048
                && document.content.text_len() <= 64 * 1024)
        {
            match document
                .content
                .find_matches_with(&wanted.query, wanted.options)
            {
                Ok(mut matches) => {
                    scoped_matches(&mut matches, wanted.selection);
                    self.find_matches = matches;
                }
                Err(error) => self.find_error = Some(error),
            }
            self.find_cache = Some(wanted);
        }
    }

    /// Only one CPU worker is outstanding, including after cancellation. A
    /// completed superseded query releases that slot before the latest starts.
    fn find_task(&mut self, card: CardId) -> Task<RepositoryAction> {
        self.prepare_find_matches();
        let Some(key) = self.wanted_find() else {
            return Task::none();
        };
        if self.find_cache.as_ref() == Some(&key) || self.find_active.is_some() {
            return Task::none();
        }
        let DocumentState::Editable(document) = &self.document else {
            return Task::none();
        };
        if self
            .find_snapshot
            .as_ref()
            .is_none_or(|(generation, revision, _)| {
                *generation != key.generation || *revision != key.revision
            })
        {
            self.find_snapshot = Some((
                key.generation,
                key.revision,
                Arc::new(document.content.search_snapshot()),
            ));
        }
        let snapshot = Arc::clone(&self.find_snapshot.as_ref().unwrap().2);
        // A card can replace its runtime while an already-completed task is
        // waiting for delivery. A fresh identity fences that old callback too.
        let ticket = uuid::Uuid::new_v4();
        let cancellation = CancellationToken::new();
        self.find_active = Some(FindJob {
            key: key.clone(),
            ticket,
            cancellation: cancellation.clone(),
        });
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                snapshot
                    .find_matches_with(&key.query, key.options, || cancellation.is_cancelled())
                    .map(|result| {
                        result.map(|mut matches| {
                            scoped_matches(&mut matches, key.selection);
                            matches
                        })
                    })
            })
            .await
            .map_err(|error| format!("Find worker failed: {error}"))
            .and_then(std::convert::identity);
            RepositoryAction::FindLoaded {
                card,
                ticket,
                result,
            }
        })
    }

    fn finish_find(
        &mut self,
        ticket: uuid::Uuid,
        result: Result<Option<text_editor::MatchIndex>, String>,
    ) {
        if self
            .find_active
            .as_ref()
            .is_none_or(|active| active.ticket != ticket)
        {
            return;
        }
        let active = self.find_active.take().unwrap();
        if active.cancellation.is_cancelled() || self.wanted_find().as_ref() != Some(&active.key) {
            return;
        }
        match result {
            Ok(Some(matches)) => self.find_matches = matches,
            Ok(None) => return,
            Err(error) => self.find_error = Some(error),
        }
        self.find_cache = Some(active.key.clone());
        let occurrence = if self.find_origin.is_some() {
            self.occurrence_from_caret()
        } else {
            self.find_index
        };
        self.find_origin = None;
        if std::mem::take(&mut self.find_select_on_finish) && self.editable_surface_visible() {
            self.select_find_match(occurrence);
        } else {
            self.find_total = self.find_matches.len();
            self.find_index = self.find_index.min(self.find_total.saturating_sub(1));
        }
    }

    /// Replaces the current match, or with `all` every match, leaving the
    /// reader where they were.
    ///
    /// Replace edits the match on screen: when the caret is not on a match,
    /// as after the reader clicked elsewhere, it first selects the next one
    /// instead. Once replaced, it selects the next match after the inserted
    /// text, so pressing it again walks the file.
    ///
    /// Replace all keeps the caret and viewport on the same text, and Undo
    /// returns the caret to where it was. Up to
    /// [`RECORDED_REPLACEMENTS`] matches are edited one by one, so the
    /// history retains only what changed; denser replacements build the new
    /// text in one pass, off the update thread for a large file, and apply
    /// the span that differs.
    fn replace_find_matches(
        &mut self,
        card: CardId,
        all: bool,
        prepared: Option<PreparedFindReplacement>,
    ) -> Task<RepositoryAction> {
        if !self.editable_surface_visible()
            || self.is_saving()
            || self.find_cache.as_ref() != self.wanted_find().as_ref()
            || self.find_matches.is_empty()
        {
            return Task::none();
        }
        if prepared.is_none() {
            if self.find_replacement.is_some() {
                return Task::none();
            }
            if all
                && self.find_matches.len() > RECORDED_REPLACEMENTS
                && matches!(&self.document, DocumentState::Editable(document) if document.content.text_len() > 64 * 1024)
            {
                return self.prepare_find_replacement(card);
            }
        }
        if !all {
            match self.match_at_caret() {
                Some(occurrence) => self.find_index = occurrence,
                None => {
                    let occurrence = self.occurrence_after_caret(true);
                    self.select_find_match(occurrence);
                    return Task::none();
                }
            }
        }
        self.language
            .retire_completions(&mut self.completion_intent);
        let DocumentState::Editable(document) = &mut self.document else {
            return Task::none();
        };
        let mut protocols = Vec::new();
        let mut advance_from = None;
        if all && prepared.is_none() && self.find_matches.len() <= RECORDED_REPLACEMENTS {
            let snapshot = document.content.search_snapshot();
            let replacements = match snapshot.replacement_edits(
                &self.find_matches,
                &self.find_query,
                &self.replace_query,
                self.find_options,
                self.replace_preserve_case,
            ) {
                Ok(edits) => edits,
                Err(error) => {
                    self.find_error = Some(error);
                    return Task::none();
                }
            };
            let before = document.content.cursor();
            let scroll = document.content.scroll_position();
            // Each edit moves the caret onto itself; the reader's own caret
            // and first visible line are carried through every one instead.
            let mut after = before;
            let mut top = text_editor::Cursor {
                position: text_editor::Position {
                    line: scroll.line,
                    column: 0,
                },
                selection: None,
            };
            let mut changes = Vec::with_capacity(replacements.len());
            // Highest first, so each match is still where search found it.
            for (start, end, inserted) in replacements.into_iter().rev() {
                let trailing_cr = trailing_carriage_return(&document.content).is_some();
                if let Some(change) = document
                    .content
                    .replace_range_recorded(start, end, &inserted)
                {
                    protocols.push(
                        if trailing_cr || trailing_carriage_return(&document.content).is_some() {
                            None
                        } else {
                            protocol_edit(&document.content, &change)
                        },
                    );
                    after = map_cursor_through(after, &change);
                    top = map_cursor_through(top, &change);
                    changes.push(change);
                }
            }
            if !changes.is_empty() {
                document.content.set_cursor(after);
                document
                    .content
                    .restore_scroll_position(text_editor::ScrollPosition {
                        line: top.position.line,
                        ..scroll
                    });
                document.history.record_group(
                    changes,
                    before,
                    document.content.cursor(),
                    Instant::now(),
                );
                document.text_changed();
            }
        } else if all {
            let (text, carried) = if let Some(prepared) = prepared {
                (prepared.text, prepared.place)
            } else {
                let snapshot = document.content.search_snapshot();
                let mut carried = CarriedPlace::capture(
                    |position| snapshot.byte_offset(position),
                    document.content.cursor(),
                    document.content.scroll_position(),
                );
                match snapshot.replace_matches_carrying(
                    &self.find_matches,
                    &self.find_query,
                    &self.replace_query,
                    self.find_options,
                    self.replace_preserve_case,
                    || false,
                    &mut carried.marks,
                ) {
                    Ok(text) => (Arc::new(text), carried),
                    Err(error) => {
                        self.find_error = Some(error);
                        return Task::none();
                    }
                }
            };
            let replaced =
                document.replace_text_in_place(text.as_str(), |content, change, cursor, scroll| {
                    // What the reader moved while the text was prepared, or
                    // what could not be carried, follows the one change.
                    let (carried_cursor, carried_scroll) = carried.place(content, cursor, scroll);
                    (
                        carried_cursor.unwrap_or_else(|| map_cursor_through(cursor, change)),
                        carried_scroll.unwrap_or_else(|| text_editor::ScrollPosition {
                            line: map_cursor_through(
                                text_editor::Cursor {
                                    position: text_editor::Position {
                                        line: scroll.line,
                                        column: 0,
                                    },
                                    selection: None,
                                },
                                change,
                            )
                            .position
                            .line,
                            ..scroll
                        }),
                    )
                });
            protocols = match replaced {
                Some(edits) => edits,
                None => {
                    // The span could not be addressed in place: paste the
                    // whole text as one step and put the reader back.
                    let cursor = document.content.cursor();
                    let scroll = document.content.scroll_position();
                    document.content.perform(text_editor::Action::SelectAll);
                    let mut edits = Vec::new();
                    if let Applied::Changed(protocol) =
                        document.apply(text_editor::Action::Edit(text_editor::Edit::Paste(text)))
                    {
                        edits.push(protocol);
                    }
                    document.content.set_cursor(cursor);
                    document.content.restore_scroll_position(scroll);
                    edits
                }
            };
            document.refresh_dirty();
        } else {
            let (start, end) = self
                .find_matches
                .get(self.find_index)
                .expect("current find occurrence");
            let limit = crate::editor_search::replacement_budget(document.content.text_len())
                - (document.content.text_len() - (end.column - start.column));
            let replacement = document.content.with_line(start.line, |line, _| {
                crate::editor_search::Replacement::new(
                    &self.find_query,
                    &self.replace_query,
                    self.find_options,
                    self.replace_preserve_case,
                )
                .and_then(|replacement| {
                    replacement.expand_bounded(line, start.column, end.column, limit)
                })
            });
            let replacement = match replacement {
                Some(Ok(replacement)) => replacement,
                Some(Err(error)) => {
                    self.find_error = Some(error);
                    return Task::none();
                }
                None => {
                    self.find_error = Some("The selected match changed; search again.".into());
                    return Task::none();
                }
            };
            document.content.move_to(text_editor::Cursor {
                position: end,
                selection: Some(start),
            });
            if let Applied::Changed(protocol) = document.apply(text_editor::Action::Edit(
                text_editor::Edit::Paste(Arc::new(replacement)),
            )) {
                protocols.push(protocol);
            }
            // The caret now ends the inserted text, or still ends the match
            // when the replacement was the same text.
            advance_from = Some(document.content.cursor().position);
        }
        let mut protocols = protocols.into_iter();
        let task = if let Some(first) = protocols.next() {
            self.push_lsp_change(first);
            if self.pending_lsp_change.is_some() {
                for protocol in protocols {
                    self.append_lsp_edit(protocol);
                }
            }
            self.markdown_task(card)
        } else {
            Task::none()
        };
        if let Some(origin) = advance_from {
            // The next match is the first one starting at or after the
            // inserted text, so a replacement that contains the query is not
            // replaced again. A pending search selects it once it settles.
            self.find_origin = Some((origin.line, origin.column));
            self.find_origin_past_empty = true;
            let occurrence = self.occurrence_from_caret();
            self.select_find_match(occurrence);
            if self.find_cache.as_ref() == self.wanted_find().as_ref() {
                self.find_origin = None;
            }
        }
        task
    }

    fn replacement_is_current(&self, active: &FindReplacementJob) -> bool {
        !active.cancellation.is_cancelled()
            && self.wanted_find().as_ref() == Some(&active.key)
            && self.find_cache.as_ref() == Some(&active.key)
            && self.replace_query == active.replacement
            && self.replace_preserve_case == active.preserve_case
            && self.editable_surface_visible()
            && !self.is_saving()
    }

    fn prepare_find_replacement(&mut self, card: CardId) -> Task<RepositoryAction> {
        let Some(key) = self.wanted_find() else {
            return Task::none();
        };
        let DocumentState::Editable(document) = &self.document else {
            return Task::none();
        };
        let snapshot = document.content.search_snapshot();
        let mut place = CarriedPlace::capture(
            |position| snapshot.byte_offset(position),
            document.content.cursor(),
            document.content.scroll_position(),
        );
        let matches = self.find_matches.clone();
        let replacement = self.replace_query.clone();
        let preserve_case = self.replace_preserve_case;
        let ticket = uuid::Uuid::new_v4();
        let cancellation = CancellationToken::new();
        self.find_replacement = Some(FindReplacementJob {
            key: key.clone(),
            replacement: replacement.clone(),
            preserve_case,
            ticket,
            cancellation: cancellation.clone(),
        });
        #[cfg(any(test, feature = "test-support"))]
        let pause = self.find_replacement_pause.take();
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                #[cfg(any(test, feature = "test-support"))]
                if let Some((entered, release)) = pause {
                    let _ = entered.send(());
                    release
                        .recv()
                        .map_err(|_| "Replacement fixture pause disconnected.".to_string())?;
                }
                let result = snapshot.replace_matches_carrying(
                    &matches,
                    &key.query,
                    &replacement,
                    key.options,
                    preserve_case,
                    || cancellation.is_cancelled(),
                    &mut place.marks,
                );
                if cancellation.is_cancelled() {
                    return Ok(None);
                }
                result.map(|text| {
                    Some(PreparedFindReplacement {
                        text: Arc::new(text),
                        place,
                    })
                })
            })
            .await
            .map_err(|error| format!("Replacement worker failed: {error}"))
            .and_then(std::convert::identity);
            RepositoryAction::FindReplacementLoaded {
                card,
                ticket,
                result,
            }
        })
    }

    fn finish_find_replacement(
        &mut self,
        card: CardId,
        ticket: uuid::Uuid,
        result: Result<Option<PreparedFindReplacement>, String>,
    ) -> Task<RepositoryAction> {
        if self
            .find_replacement
            .as_ref()
            .is_none_or(|active| active.ticket != ticket)
        {
            return Task::none();
        }
        let active = self.find_replacement.take().unwrap();
        if !self.replacement_is_current(&active) {
            return Task::none();
        }
        match result {
            Ok(Some(prepared)) => self.replace_find_matches(card, true, Some(prepared)),
            Ok(None) => Task::none(),
            Err(error) => {
                self.find_error = Some(error);
                Task::none()
            }
        }
    }

    /// Renews the cached count after something changed the buffer under an
    /// open find strip, clamping the selected occurrence into the new total.
    ///
    /// Without this the strip keeps claiming "3 of 7" over text that no
    /// longer contains seven of anything.
    fn refresh_find_matches(&mut self) {
        if !self.find_open {
            return;
        }
        self.find_select_on_finish = false;
        self.prepare_find_matches();
        self.find_total = self.find_matches.len();
        if self.find_cache.as_ref() == self.wanted_find().as_ref() {
            self.find_index = self.find_index.min(self.find_total.saturating_sub(1));
        }
    }

    /// Steps to the next or previous occurrence.
    ///
    /// From the selected match, that is its neighbour. Once the reader has
    /// moved the caret elsewhere, it is the nearest match after or before
    /// the caret instead, as in other editors, rather than one beside a
    /// match they have long left.
    ///
    /// Going backwards is written against the known total rather than as
    /// `wrapping_sub`: `usize::MAX % total` is `total - 1` only when `total`
    /// divides 2^64, so a wrapped index re-selects occurrence zero for a
    /// total of three or five and Previous appears to do nothing at all.
    fn step_find(&mut self, forward: bool) {
        if self.preview_surface_visible() {
            if self.preview_find.step(forward) {
                self.preview_find_reveal =
                    self.preview_find_reveal.max(preview_find::Reveal::Current);
            }
            return;
        }
        if self.find_total == 0 {
            return;
        }
        let occurrence = match self.match_at_caret() {
            Some(current) if forward => (current + 1) % self.find_total,
            Some(current) => current
                .checked_sub(1)
                .unwrap_or(self.find_total.saturating_sub(1)),
            None if forward => self.occurrence_after_caret(true),
            None => self
                .occurrence_after_caret(false)
                .checked_sub(1)
                .unwrap_or(self.find_total.saturating_sub(1)),
        };
        self.select_find_match(occurrence);
    }

    /// The caret's selection as a range, earlier end first.
    fn caret_range(&self) -> Option<(text_editor::Position, text_editor::Position)> {
        let DocumentState::Editable(document) = &self.document else {
            return None;
        };
        let cursor = document.content.cursor();
        let anchor = cursor.selection.unwrap_or(cursor.position);
        Some(
            if (anchor.line, anchor.column) <= (cursor.position.line, cursor.position.column) {
                (anchor, cursor.position)
            } else {
                (cursor.position, anchor)
            },
        )
    }

    /// The match the caret's selection is exactly, which is the one Replace
    /// edits and Next and Previous step from.
    fn match_at_caret(&self) -> Option<usize> {
        let (start, end) = self.caret_range()?;
        let key = |position: text_editor::Position| (position.line, position.column);
        let occurrence = self
            .find_matches
            .partition_point(|(found, _)| key(found) < key(start));
        self.find_matches
            .get(occurrence)
            .filter(|&(found_start, found_end)| {
                key(found_start) == key(start) && key(found_end) == key(end)
            })
            .map(|_| occurrence)
    }

    /// The first occurrence starting at or after the caret's selection: past
    /// its end going `forward`, from its start going back. Equal to the total
    /// when none does.
    fn occurrence_after_caret(&self, forward: bool) -> usize {
        self.caret_range().map_or(0, |(start, end)| {
            let origin = if forward { end } else { start };
            self.occurrence_at((origin.line, origin.column))
        })
    }

    fn occurrence_at(&self, origin: (usize, usize)) -> usize {
        self.find_matches
            .partition_point(|(start, _)| (start.line, start.column) < origin)
    }

    /// Which occurrence of the current query the caret is sitting at or
    /// before, and zero when the caret is past the last one — a search that
    /// runs off the end of the buffer wraps to the top.
    ///
    /// A selection is measured from its own start, so opening find on a
    /// selected word keeps that very word selected instead of jumping to the
    /// next copy of it.
    fn occurrence_from_caret(&self) -> usize {
        if self.find_query.is_empty() {
            return 0;
        }
        let Some((start, _)) = self.caret_range() else {
            return 0;
        };
        let Some(origin) = self.find_origin else {
            return self.occurrence_at((start.line, start.column));
        };
        let occurrence = self.occurrence_at(origin);
        let empty_at_origin = self.find_origin_past_empty
            && self
                .find_matches
                .get(occurrence)
                .is_some_and(|(found, end)| (found.line, found.column) == origin && found == end);
        occurrence + usize::from(empty_at_origin)
    }

    fn completion_target(&self, card: CardId, index: usize) -> Option<CompletionTarget> {
        let DocumentState::Editable(document) = &self.document else {
            return None;
        };
        Some(CompletionTarget {
            identity: Arc::new(AsyncIdentity {
                card,
                worktree: self.descriptor.worktree.clone(),
                path: self.selected_path()?.to_path_buf(),
                generation: self.generation,
            }),
            document: self.lsp_document()?,
            revision: document.revision,
            epoch: self.language.completion_epoch,
            index,
            item: self.language.completions.get(index)?.clone(),
        })
    }

    pub fn apply_completion_target(&mut self, card: CardId, target: &CompletionTarget) -> bool {
        if target.card() != card
            || target.epoch != self.language.completion_epoch
            || !self
                .language
                .completions
                .get(target.index)
                .is_some_and(|item| Arc::ptr_eq(item, &target.item))
            || !self.accepts_selected(&target.identity)
            || self.lsp_document() != Some(target.document)
            || !matches!(&self.document, DocumentState::Editable(document) if document.revision == target.revision)
        {
            return false;
        }
        self.apply_completion(target.item())
    }

    /// Applies a completion's edits to the open buffer.
    ///
    /// Reports whether it was applied. A completion is refused rather than
    /// half-applied when any of its edits cannot be addressed against the
    /// current buffer or when two of them overlap, because a partially applied
    /// completion is a corrupted file the user did not ask for.
    ///
    /// A snippet is inserted as its literal
    /// [`crate::lsp::LspSnippet::text`] — equal to
    /// [`LspCompletionEdit::new_text`], so the text is right — and its tab
    /// stops are not entered. `text_editor` has no multi-caret or placeholder
    /// concept to enter them with; a following pass that adds one can consume
    /// [`crate::lsp::LspSnippet::stops`], which is why they are carried this
    /// far rather than dropped at the protocol boundary.
    ///
    /// Unlike an [`crate::lsp::LspLocation`], a completion edit carries no
    /// [`crate::lsp::LspCoordinates`] to check: the manager converts every
    /// completion range against the snapshot of *this* document, so scalar
    /// coordinates are the only kind that can arrive here. There is
    /// consequently nothing to refuse on that ground, and pretending to check
    /// would only suggest the field exists.
    pub fn apply_completion(&mut self, item: &LspCompletionItem) -> bool {
        if self.source_surface != SourceSurface::Editor {
            return false;
        }
        // A keystroke recorded but not yet materialised describes the buffer
        // as it was before this completion; it has to be said first.
        self.flush_lsp_change();
        let DocumentState::Editable(document) = &mut self.document else {
            return false;
        };
        let text = document.content.text();
        // Every range is resolved against the buffer as it stands *now*,
        // before anything is applied, and the edits are then applied
        // last-first. Resolving as we go would let an earlier insertion shift
        // a later edit's range out from under it — which is how "add the `use`
        // line and complete the call" quietly writes the call into the middle
        // of the import.
        let mut edits = Vec::with_capacity(1 + item.additional_edits.len());
        for edit in std::iter::once(&item.edit).chain(&item.additional_edits) {
            let Some(span) = completion_span(&text, edit) else {
                return false;
            };
            edits.push((span, edit.new_text.as_str(), edit.range));
        }
        let primary = edits[0].0.clone();
        edits.sort_by(|left, right| left.0.start.cmp(&right.0.start));
        if edits.windows(2).any(|pair| pair[0].0.end > pair[1].0.start) {
            // Overlapping edits have no defined joint meaning; applying them
            // in either order would invent one.
            return false;
        }

        let mut updated = text.clone();
        for (span, new_text, _) in edits.iter().rev() {
            updated.replace_range(span.clone(), new_text);
        }
        // The caret belongs after the text the user chose. Edits that sit
        // before the primary one displace it by however much they inserted
        // less however much they removed; none of them can reach past
        // `primary.start`, having just been proven disjoint, so this cannot
        // underflow.
        let (inserted, removed) = edits
            .iter()
            .filter(|(span, _, _)| span.start < primary.start)
            .fold((0, 0), |(inserted, removed), (span, new_text, _)| {
                (inserted + new_text.len(), removed + (span.end - span.start))
            });
        let caret = primary.start + item.edit.new_text.len() + inserted - removed;

        // One version for the whole application: the server is told about a
        // completion as the single document transition the user performed, not
        // as one transition per edit it happened to decompose into.
        let version = document.bump_lsp_version();
        let before = document.content.cursor();
        let changes = document.splice(
            &text,
            edits
                .iter()
                .rev()
                .map(|(span, new_text, _)| (span.clone(), *new_text)),
        );
        if changes.is_none() {
            document.replace_text(&updated);
        }
        debug_assert_eq!(document.content.text(), updated);
        // Resolved against the edited buffer, so the caret lands where the
        // editor now believes that offset to be.
        let position = caret_for_offset(&document.content, caret);
        document.content.set_cursor(text_editor::Cursor {
            position,
            selection: None,
        });
        if let Some(changes) = changes {
            // One step, like the one choice the user made.
            document.history.record_group(
                changes,
                before,
                document.content.cursor(),
                Instant::now(),
            );
            document.text_changed();
        }
        if let Some(version) = version {
            // Recorded highest-range-first, the order they were applied in:
            // each range then still addresses the document the one before it
            // produced.
            self.lsp_edits
                .extend(edits.iter().rev().map(|(_, new_text, range)| LspTextEdit {
                    range: *range,
                    new_text: (*new_text).to_owned(),
                }));
            self.lsp_intents.push(LspIntent::Change {
                version,
                text: LspChangeText::Snapshot(document.content.text_snapshot()),
            });
        }
        // The one buffer mutation that does not pass through
        // `push_lsp_change`, because it owns its own version bookkeeping —
        // and therefore the one that has to renew the find count by hand.
        self.refresh_find_matches();
        true
    }

    /// Records that the open buffer became the card's LSP document, and does
    /// nothing at all when what loaded was read-only or unreadable.
    ///
    /// The path comes from the buffer rather than from the caller, so the
    /// intent cannot name a file other than the one that was opened. It is
    /// worktree-relative, as every [`AsyncIdentity`] carries it, and is joined
    /// here because a document URI cannot be built from a relative path.
    fn push_lsp_open(&mut self, worktree: &Path) {
        self.flush_lsp_change();
        // A new baseline: ranges measured against the previous document
        // address nothing here.
        self.lsp_edits.clear();
        self.lsp_edits_exact = true;
        let DocumentState::Editable(document) = &self.document else {
            return;
        };
        self.lsp_intents.push(LspIntent::Open {
            absolute_path: worktree.join(&document.source),
            worktree: worktree.to_path_buf(),
            version: document.lsp_version,
            text: LspChangeText::Snapshot(document.content.text_snapshot()),
        });
    }

    /// Whether `path` names a row this card's file list can open.
    ///
    /// A location can resolve into a file the card has no row for - a
    /// gitignored or generated source a build script produced - or arrive
    /// while the list is still loading, and [`Self::update`]'s `OpenFile`
    /// answers both by doing nothing. A caller about to park work on that open
    /// has to know that before it waits for something that will never happen.
    #[must_use]
    pub fn can_open_file(&self, path: &Path) -> bool {
        self.file(path).map_or_else(
            || self.directory_only && crate::repository::RepoPath::parse(path).is_ok(),
            |file| !file.directory,
        )
    }

    pub fn listed_files(&self) -> &[RepositoryFile] {
        match &self.files {
            FileListState::Ready(files) => files,
            _ => &[],
        }
    }
    #[must_use]
    pub fn is_directory_only(&self) -> bool {
        self.directory_only
    }

    /// Whether the runtime compares a fetched pull request range. The
    /// working tree plays no part in that comparison, so staging and the
    /// basis switch are left out of the toolbar.
    pub fn reviews_pull_request(&self) -> bool {
        matches!(self.diff_basis, DiffBasis::PullRequest { .. })
    }

    pub fn shows_diff(&self) -> bool {
        self.source_surface == SourceSurface::Diff
    }

    pub fn selected_diff_basis(&self) -> &DiffBasis {
        &self.diff_basis
    }

    pub fn selected_path(&self) -> Option<&Path> {
        self.selected.as_ref().map(|file| file.path.as_path())
    }

    /// The file the open buffer really is, when the selected path is a
    /// symbolic link to it; `None` for a buffer that is its own file.
    ///
    /// The chrome shows this so a reader editing `AGENTS.md` can see that the
    /// keystrokes land in `CLAUDE.md`, which is also where a save will be
    /// reported by the file list.
    #[must_use]
    pub fn linked_source(&self) -> Option<&Path> {
        let source = match &self.document {
            DocumentState::Editable(document) => &document.source,
            DocumentState::Image { source, .. }
            | DocumentState::Pdf { source, .. }
            | DocumentState::ReadOnly { path: source, .. } => source,
            DocumentState::None | DocumentState::Loading { .. } | DocumentState::Failed { .. } => {
                return None;
            }
        };
        let selected = self.selected.as_ref()?;
        (*source != selected.path).then_some(source.as_path())
    }

    /// The file the open buffer's bytes belong to, when that is not the row.
    ///
    /// A refused link stays on the row: its source names the link that failed,
    /// not a file Git can compare. An editable, image, or document buffer
    /// names the target the bytes were read from.
    fn followed_source(&self) -> Option<&Path> {
        let selected = self.selected.as_ref()?;
        let source = match &self.document {
            DocumentState::Editable(document) => &document.source,
            DocumentState::Image { source, .. } | DocumentState::Pdf { source, .. } => source,
            _ => return None,
        };
        (source != &selected.path).then_some(source.as_path())
    }

    /// Git's facts for the open buffer.
    ///
    /// A link aliases the target's row while it is open, so a diff, a gutter
    /// baseline, and stage or unstage describe that file. The selected row
    /// stays the link, which is what a result is matched against. A target
    /// the list does not name has no index facts, and staging stays hidden.
    fn subject_file(&self) -> Option<RepositoryFile> {
        let selected = self.selected.as_ref()?;
        let Some(source) = self.followed_source() else {
            return Some(selected.clone());
        };
        Some(
            self.file(source)
                .cloned()
                .unwrap_or_else(|| RepositoryFile {
                    path: source.to_path_buf(),
                    ..RepositoryFile::default()
                }),
        )
    }

    /// The path a comparison of the open buffer asks Git to read.
    fn diff_pathspec(&self) -> Option<PathBuf> {
        self.subject_file().map(|file| file.path)
    }

    /// Whether the open buffer's bytes live in a file other than the selected
    /// row, so that a save changes a row the list has to be asked about.
    fn saves_elsewhere(&self) -> bool {
        matches!(&self.document, DocumentState::Editable(document) if document.source != document.path)
    }

    pub fn preview_fragment(&mut self, card: CardId, fragment: &str) -> Task<RepositoryAction> {
        if matches!(self.document, DocumentState::Loading { .. }) {
            self.pending_fragment = Some(fragment.to_owned());
            return Task::none();
        }
        if let Some(coordinates) = fragment.strip_prefix('L') {
            let (line, column) = coordinates
                .split_once(':')
                .or_else(|| coordinates.split_once('C'))
                .unwrap_or((coordinates, "1"));
            if let (Ok(line), Ok(column)) = (line.parse::<u32>(), column.parse::<u32>()) {
                self.set_surface_mode(SourceSurface::Editor, MarkdownMode::Edit);
                self.move_cursor_to(LspPosition::new(
                    line.saturating_sub(1),
                    column.saturating_sub(1),
                ));
                if let DocumentState::Editable(document) = &mut self.document {
                    document
                        .content
                        .restore_scroll_position(text_editor::ScrollPosition {
                            line: line.saturating_sub(1) as usize,
                            vertical: 0.0,
                            horizontal: 0.0,
                        });
                }
                return Task::none();
            }
        }
        let DocumentState::Editable(document) = &mut self.document else {
            return Task::none();
        };
        document.sync_language();
        if !document.markdown {
            return Task::none();
        }
        document.sync_markdown(self.syntax_theme);
        let target_heading = (!fragment.is_empty())
            .then(|| crate::markdown_links::heading_index(&document.markdown_items, fragment))
            .flatten();
        self.set_surface_mode(SourceSurface::Editor, MarkdownMode::Preview);
        if fragment.is_empty() {
            self.viewports.preview = 0.0;
            self.preview_scroll_seen.set(None);
            return Task::batch([
                self.diagram_task(card),
                iced::widget::scrollable::scroll_to(
                    self.preview_scroll_id.clone(),
                    iced::widget::scrollable::AbsoluteOffset {
                        x: None,
                        y: Some(0.0),
                    },
                ),
            ]);
        }
        let scroll = target_heading.map_or_else(Task::none, |index| {
            crate::markdown_links::scroll_to_heading(
                self.preview_scroll_id.clone(),
                crate::markdown_links::heading_id(card, index),
            )
        });
        Task::batch([scroll, self.diagram_task(card)])
    }

    /// The language the reader chose for the buffer at worktree-relative
    /// `source`, for a shell that keeps the choice across sessions.
    pub fn language_choice(&self, source: &Path) -> Option<DocumentLanguage> {
        self.language_choices
            .get(&self.descriptor.worktree.join(source))
            .copied()
    }

    /// The language the reader chose for the file this pane shows, or is
    /// opening: the open buffer's own choice, which follows a symbolic link
    /// to the file it names, including a buffer kept while a reload of it is
    /// read, or else the choice kept for the selected path.
    pub fn shown_language_choice(&self) -> Option<DocumentLanguage> {
        match &self.document {
            DocumentState::Editable(document)
            | DocumentState::Loading {
                predecessor: Some(document),
            } => document.chosen_language(),
            _ => self
                .selected_path()
                .and_then(|path| self.language_choice(path)),
        }
    }

    /// Restores a language chosen in an earlier session, before the buffer
    /// at worktree-relative `source` is opened.
    pub fn restore_language_choice(&mut self, source: &Path, language: DocumentLanguage) {
        self.language_choices
            .insert(self.descriptor.worktree.join(source), language);
    }

    /// The open buffer's language as the toolbar offers it: whether it reads
    /// as Markdown and what the reader chose, or `None` when its name decides
    /// and there is nothing to choose.
    fn language_offer(&self) -> Option<(bool, Option<DocumentLanguage>)> {
        match &self.document {
            DocumentState::Editable(document) if document.language != LanguageSource::Name => {
                Some((document.markdown, document.chosen_language()))
            }
            _ => None,
        }
    }

    /// The live buffer, or nothing while no editable document is open.
    pub fn editor_text(&self) -> Option<String> {
        match &self.document {
            DocumentState::Editable(document) => Some(document.content.text()),
            _ => None,
        }
    }

    pub fn selected_staging_selection(
        &self,
        stage: bool,
    ) -> Option<crate::repository::PathSelection> {
        use crate::repository::{PathSelection, RepoPath};
        let file = self.subject_file()?;
        if self.mutation_refresh_pending
            || self.blocks_navigation()
            || !(if stage { file.unstaged } else { file.staged })
        {
            return None;
        }
        let old_path = if stage {
            &file.unstaged_old_path
        } else {
            &file.staged_old_path
        };
        Some(PathSelection {
            path: RepoPath::parse(file.path.as_os_str()).ok()?,
            old_path: old_path
                .as_ref()
                .and_then(OldPath::rename_source)
                .map(|path| RepoPath::parse(path.as_os_str()))
                .transpose()
                .ok()?,
        })
    }

    /// The comparison the surface would act on: the current one for the
    /// selected basis, never one retained while it reloads.
    fn current_diff_model(&self) -> Option<&DiffModel> {
        match self.diff_state(&self.diff_basis) {
            Some(DiffState::Ready(RenderedDiff::Text { model, .. }, _)) => Some(model),
            _ => None,
        }
    }

    /// Which hunk actions the comparison on screen offers, enabled or not.
    fn hunk_offers(&self) -> HunkOffers {
        if self.directory_only || self.reviews_pull_request() || self.basis_resolution.is_some() {
            return HunkOffers::default();
        }
        match self.diff_basis {
            DiffBasis::IndexToWorktree => HunkOffers {
                stage: Some(true),
                // Reverting edits the buffer, so it needs one, and one whose
                // text this comparison was computed from.
                revert: matches!(self.document, DocumentState::Editable(_))
                    && self
                        .current_diff_model()
                        .is_some_and(|model| !model.changes_existence()),
            },
            DiffBasis::HeadToIndex => HunkOffers {
                stage: Some(false),
                revert: false,
            },
            _ => HunkOffers::default(),
        }
    }

    /// Whether the comparison on screen describes the buffer as it is now.
    /// A live comparison lags typing by its debounce; a hunk taken from a
    /// superseded one would name lines that have since moved.
    /// Records that a Git mutation of this worktree was admitted. Hunk
    /// actions stand down until the host reports it finished and the refresh
    /// after it lands: reverting a hunk the mutation is staging would
    /// otherwise leave the index and the file disagreeing.
    pub fn index_mutation_started(&mut self) {
        self.index_mutation_in_flight = true;
    }

    /// Records that the admitted Git mutation finished, whatever it did. The
    /// host follows this with [`Self::refresh_after_mutation`].
    pub fn index_mutation_finished(&mut self) {
        self.index_mutation_in_flight = false;
    }

    fn hunks_current(&self) -> bool {
        !self.index_mutation_in_flight
            && !self.mutation_refresh_pending
            && self.current_diff_model().is_some()
            && (!self.editable_working_diff() || self.working_model_current())
    }

    fn can_revert_hunks(&self) -> bool {
        self.hunk_offers().revert && self.hunks_current() && !self.is_saving()
    }

    fn can_stage_hunks(&self) -> bool {
        self.hunk_offers().stage.is_some() && self.hunks_current() && !self.blocks_navigation()
    }

    /// What staging (`stage`) or unstaging `hunk` of the comparison on
    /// screen asks Git to do, or `None` when it cannot be done now.
    ///
    /// A file that one side lacks is a single hunk that creates or deletes
    /// it, which the whole-file action already records with the right mode
    /// and filters; every other hunk is a patch applied to the index alone.
    pub fn hunk_staging(&self, hunk: &HunkRef, stage: bool) -> Option<HunkStaging> {
        use crate::repository::{IndexPatchRequest, RepoPath};
        if !self.can_stage_hunks() || self.hunk_offers().stage != Some(stage) {
            return None;
        }
        let model = self.current_diff_model()?;
        let index = model.hunk_index(hunk)?;
        if model.changes_existence() {
            return self
                .selected_staging_selection(stage)
                .map(HunkStaging::File);
        }
        // Staging patches the index shown as the old side, unstaging the
        // one shown as the new side; staged lines come from the working file.
        let (target, index_text) = if stage {
            (PatchTarget::Before, &model.before)
        } else {
            (PatchTarget::After, &model.after)
        };
        Some(HunkStaging::Patch(IndexPatchRequest {
            worktree: self.descriptor.worktree.clone(),
            path: RepoPath::parse(self.diff_pathspec()?.as_os_str()).ok()?,
            index: index_text.to_string(),
            hunks: model.hunk_patch(index, target)?,
            worktree_text: stage.then(|| model.after.to_string()),
        }))
    }

    fn revert_hunk(&mut self, card: CardId, hunk: &HunkRef) -> Task<RepositoryAction> {
        if !self.can_revert_hunks() {
            return Task::none();
        }
        let Some(model) = self.current_diff_model() else {
            return Task::none();
        };
        let Some((span, restored)) = model
            .hunk_index(hunk)
            .and_then(|index| model.hunk_reversal(index))
        else {
            return Task::none();
        };
        let restored = restored.to_owned();
        let DocumentState::Editable(document) = &mut self.document else {
            return Task::none();
        };
        // The comparison is current, so its new side is this buffer's text
        // and the span addresses it.
        let start = caret_for_offset(&document.content, span.start);
        let end = caret_for_offset(&document.content, span.end);
        self.language
            .retire_completions(&mut self.completion_intent);
        document.content.move_to(text_editor::Cursor {
            position: end,
            selection: ((start.line, start.column) != (end.line, end.column)).then_some(start),
        });
        let edit = if restored.is_empty() {
            text_editor::Edit::Delete
        } else {
            text_editor::Edit::Paste(Arc::new(restored))
        };
        if let Applied::Changed(protocol) = document.apply(text_editor::Action::Edit(edit)) {
            self.push_lsp_change(protocol);
        }
        Task::batch([self.markdown_task(card), self.working_diff_task(card)])
    }

    /// Re-announces the open buffer to a replaced language-server manager.
    ///
    /// A manager's server set is fixed at construction, so a changed
    /// configuration is a new manager holding no documents. Without this the
    /// buffer stays open on screen while the servers it is checked against know
    /// nothing about it, and no diagnostic arrives until the next keystroke.
    pub fn resync_lsp(&mut self) {
        let worktree = self.descriptor.worktree.clone();
        self.push_lsp_open(&worktree);
    }

    /// Arms the Markdown preview's parse, coalescing a burst of edits into
    /// one parse once typing stops.
    ///
    /// Shaped like [`RepositoryRuntime::working_diff_task`]: at most one
    /// timer exists at a time and it always observes the latest deadline,
    /// so continuous typing in a large Markdown file parses once rather than
    /// once per character.
    fn markdown_task(&mut self, card: CardId) -> Task<RepositoryAction> {
        let DocumentState::Editable(document) = &self.document else {
            return Task::none();
        };
        // The edit surface reads nothing parsed, but highlights a nameless
        // buffer in the language its content reads as.
        let due = if self.markdown_mode == MarkdownMode::Preview {
            document.markdown_stale
        } else {
            document.language_stale()
        };
        if !due {
            return Task::none();
        }
        self.markdown_debounce.deadline = Some(Instant::now() + MARKDOWN_DEBOUNCE);
        if self.markdown_debounce.timer.is_some() {
            return Task::none();
        }
        self.markdown_debounce.next_ticket =
            self.markdown_debounce.next_ticket.wrapping_add(1).max(1);
        let ticket = self.markdown_debounce.next_ticket;
        self.markdown_debounce.timer = Some(ticket);
        cosmic::task::future(async move {
            tokio::time::sleep(MARKDOWN_DEBOUNCE).await;
            RepositoryAction::MarkdownDue { card, ticket }
        })
    }

    fn finish_markdown(&mut self, card: CardId, ticket: u64) -> Task<RepositoryAction> {
        if self.markdown_debounce.timer != Some(ticket) {
            return Task::none();
        }
        self.markdown_debounce.timer = None;
        if self
            .markdown_debounce
            .deadline
            .is_some_and(|deadline| Instant::now() < deadline)
        {
            // Typing continued while this timer ran; wait out the newer
            // deadline instead of parsing a document about to change again.
            return self.markdown_task(card);
        }
        self.markdown_debounce.deadline = None;
        if let DocumentState::Editable(document) = &mut self.document {
            if self.markdown_mode == MarkdownMode::Preview {
                document.sync_markdown(self.syntax_theme);
            } else {
                // The parse waits for the preview to be mounted.
                document.sync_language();
            }
        }
        self.diagram_task(card)
    }

    fn diagram_task(&mut self, card: CardId) -> Task<RepositoryAction> {
        if self.markdown_mode != MarkdownMode::Preview {
            return Task::none();
        }
        let DocumentState::Editable(document) = &mut self.document else {
            return Task::none();
        };
        if document.diagram_pending.is_some() {
            return Task::none();
        }
        document.sync_markdown(self.syntax_theme);
        let sources = preview::sources(
            &document.path,
            &document.preview_text,
            &document.markdown_items,
        );
        let keys: std::collections::HashSet<_> = sources
            .iter()
            .map(|source| blake3::hash(source.as_bytes()))
            .collect();
        document.diagrams.retain(|key, _| keys.contains(key));
        let sources: Vec<_> = sources
            .into_iter()
            .filter(|source| {
                !document
                    .diagrams
                    .contains_key(&blake3::hash(source.as_bytes()))
            })
            .collect();
        if sources.is_empty() {
            return Task::none();
        }
        let available = preview::available_budget(&document.diagrams);
        let path = document.path.clone();
        let revision = document.revision;
        document.diagram_pending = Some(revision);
        let cancel = tokio_util::sync::CancellationToken::new();
        document.diagram_cancel = Some(preview::CancellationGuard(cancel.clone()));
        let dark = document.diagram_dark;
        let tone_generation = document.diagram_tone_generation;
        let identity = self.current_identity(card, path);
        cosmic::task::future(async move {
            let result = preview::render(sources, dark, available, cancel).await;
            RepositoryAction::DiagramsRendered {
                identity,
                revision,
                tone_generation,
                result,
            }
        })
    }

    /// Records that the open buffer's text changed, whatever changed it, and
    /// how — `None` where the change cannot be described as one range.
    ///
    /// Silent once the version space is spent: the buffer keeps working and
    /// the server keeps its last coherent version rather than being rewound.
    ///
    /// The text is deliberately *not* produced here. Serializing the buffer
    /// is work proportional to the document and a keystroke arrives on the
    /// COSMIC update thread, so the whole burst of edits inside one drain
    /// window collapses onto one serialization at
    /// [`RepositoryRuntime::take_lsp_intents`]. Intermediate versions are
    /// never sent, which is exactly what a full-text `didChange` allows.
    fn push_lsp_change(&mut self, edit: Option<LspTextEdit>) {
        // Every path that changes the buffer's text passes through here, so
        // this is where the find strip's cached count is renewed rather than
        // recounted per frame in `view`. It runs before the version
        // bookkeeping because an exhausted version space stops that
        // bookkeeping early and must not leave the strip counting text that
        // is no longer there.
        self.refresh_find_matches();
        let DocumentState::Editable(document) = &mut self.document else {
            return;
        };
        let Some(version) = document.bump_lsp_version() else {
            return;
        };
        self.pending_lsp_change = Some(version);
        self.append_lsp_edit(edit);
    }

    fn append_lsp_edit(&mut self, edit: Option<LspTextEdit>) {
        match edit {
            Some(edit) => self.lsp_edits.push(edit),
            // One indescribable edit poisons the batch: every later range is
            // measured against a document the server was never told about.
            None => {
                self.lsp_edits.clear();
                self.lsp_edits_exact = false;
            }
        }
    }

    /// Undoes or redoes one step in the open buffer.
    fn step_history(&mut self, card: CardId, redo: bool) -> Task<RepositoryAction> {
        // A history step edits the mounted source buffer, including while Find is open.
        if self.source_surface != SourceSurface::Editor {
            return Task::none();
        }
        let DocumentState::Editable(document) = &mut self.document else {
            return Task::none();
        };
        let Some(edits) = document.step_history(redo) else {
            return Task::none();
        };
        self.push_lsp_edits(edits);
        // Undo from the context menu leaves the keyboard on the menu; the
        // restored caret is only visible in a focused buffer.
        Task::batch([self.markdown_task(card), self.focus_editor(card)])
    }

    /// Reports a run of replacements, in the order they were applied, and
    /// nothing at all for an empty run.
    fn push_lsp_edits(&mut self, edits: Vec<Option<LspTextEdit>>) {
        for edit in edits {
            self.push_lsp_change(edit);
        }
    }

    /// Materialises the text of a deferred `didChange`, if one is pending.
    fn flush_lsp_change(&mut self) {
        let Some(version) = self.pending_lsp_change.take() else {
            return;
        };
        if self.lsp_document.is_none() {
            self.lsp_edits.clear();
            self.lsp_edits_exact = true;
            return;
        }
        let DocumentState::Editable(document) = &self.document else {
            // The buffer stopped existing before anyone drained; the close
            // that replaced it is the only thing left worth saying.
            self.lsp_edits.clear();
            self.lsp_edits_exact = true;
            return;
        };
        let text = LspChangeText::Snapshot(document.content.text_snapshot());
        self.lsp_intents.push(LspIntent::Change { version, text });
    }

    /// Records that the open buffer reached disk.
    fn push_lsp_save(&mut self) {
        self.flush_lsp_change();
        let DocumentState::Editable(document) = &self.document else {
            return;
        };
        self.lsp_intents.push(LspIntent::Save {
            text: document.saved_text.clone(),
        });
    }

    /// Closes the language server's copy without changing the reader's Find
    /// state. A same-document replacement reopens that protocol document while
    /// keeping the query, options and keyboard focus in the mounted strip.
    fn push_lsp_close_notification(&mut self) {
        self.flush_lsp_change();
        self.lsp_edits.clear();
        self.lsp_edits_exact = true;
        if matches!(&self.document, DocumentState::Editable(_)) {
            self.lsp_intents.push(LspIntent::Close);
        }
    }

    /// Records that the open buffer is about to stop existing.
    ///
    /// Conditioned on there being an editable buffer rather than on
    /// [`RepositoryRuntime::lsp_document`], which is only set once the
    /// application has drained the matching [`LspIntent::Open`]: gating on it
    /// would drop the close of a document opened and abandoned between two
    /// drains, and leak that session.
    fn push_lsp_close(&mut self) {
        self.pending_diff_source = None;
        self.push_lsp_close_notification();
        // The buffer the strip was searching is going away, and a strip left
        // mounted over the next one would hold it in search mode while
        // counting occurrences of a query nobody typed for it.
        self.clear_find();
    }

    /// Whether the working-tree comparison is taken from the live buffer
    /// rather than from the file on disk.
    ///
    /// It is taken from the buffer whenever the index baseline is already
    /// known, on either surface: the comparison then keeps step with unsaved
    /// edits, and the editor can tint the lines the author added while they
    /// are still typing them. Without a loaded comparison there is no baseline
    /// to diff against; [`Self::ensure_current_diff`] asks Git for one on
    /// either surface.
    fn editable_working_diff(&self) -> bool {
        self.editable_working_tree() && self.diff_model().is_some()
    }

    /// Whether the open buffer is editable text compared with the index: the
    /// comparison Edit marks its uncommitted lines from.
    fn editable_working_tree(&self) -> bool {
        self.diff_basis == DiffBasis::IndexToWorktree
            && self.basis_resolution.is_none()
            && matches!(self.document, DocumentState::Editable(_))
    }

    fn wanted_working_diff(&self) -> Option<(u64, u64, Arc<str>)> {
        if !self.editable_working_diff() || self.mutation_refresh_pending {
            return None;
        }
        let DocumentState::Editable(document) = &self.document else {
            return None;
        };
        Some((
            self.generation,
            document.revision,
            Arc::clone(self.working_baseline()?),
        ))
    }

    /// The index text a live comparison is built against: the current
    /// comparison's, or one retained only for a restyle. One retained across
    /// a Git refresh may name an index that has since moved, and a rebuild
    /// against it would replace the comparison Git is reading.
    fn working_baseline(&self) -> Option<&Arc<str>> {
        let state = match self.diff_state(&self.diff_basis) {
            Some(state @ DiffState::Ready(..)) => state,
            _ => {
                &self
                    .retained_diff()
                    .filter(|retained| retained.restyle)?
                    .state
            }
        };
        match state {
            DiffState::Ready(RenderedDiff::Text { model, .. }, _) => Some(&model.before),
            _ => None,
        }
    }

    fn wanted_working_diff_mode(&self) -> WorkingDiffMode {
        match self.source_surface {
            SourceSurface::Diff => WorkingDiffMode::Full,
            SourceSurface::Editor => WorkingDiffMode::GutterOnly,
        }
    }

    /// Whether the live-buffer comparison wanted is satisfied for the active surface.
    fn working_diff_settled(&self) -> bool {
        match self.wanted_working_diff_mode() {
            WorkingDiffMode::GutterOnly => {
                same_diff_revision(
                    &self.working_diff.desired,
                    &self.working_diff.gutter_applied,
                ) || same_diff_revision(&self.working_diff.desired, &self.working_diff.applied)
            }
            WorkingDiffMode::Full => {
                same_diff_revision(&self.working_diff.desired, &self.working_diff.applied)
                    && self.working_diff.presentation == self.diff_presentation
            }
        }
    }

    /// Whether the full working-buffer `DiffModel` in `self.diffs` matches the
    /// current buffer revision.
    fn working_model_current(&self) -> bool {
        self.editable_working_diff()
            && same_diff_revision(&self.working_diff.applied, &self.wanted_working_diff())
            && self.working_diff.error.is_none()
    }

    /// Whether the editor's gutter addition markers match the current buffer revision.
    fn working_annotations_current(&self) -> bool {
        let wanted = self.wanted_working_diff();
        self.editable_working_diff()
            && (same_diff_revision(&self.working_diff.gutter_applied, &wanted)
                || same_diff_revision(&self.working_diff.applied, &wanted))
            && self.working_diff.error.is_none()
    }

    /// The live-buffer comparison's failure, while that comparison is the one
    /// the surface would show.
    fn working_diff_failure(&self) -> Option<&str> {
        self.editable_working_tree()
            .then_some(self.working_diff.error.as_deref())
            .flatten()
    }

    /// Call after repository actions and LSP edits, alongside autosave. At most
    /// one timer or one immutable CPU snapshot exists, even under continuous
    /// typing or selection/basis churn. The timer observes the latest deadline.
    pub fn working_diff_task(&mut self, card: CardId) -> Task<RepositoryAction> {
        let wanted = self.wanted_working_diff();
        let mode = self.wanted_working_diff_mode();
        if !same_diff_revision(&wanted, &self.working_diff.desired) {
            self.working_diff.desired = wanted;
            self.working_diff.deadline = Some(Instant::now() + Duration::from_millis(180));
            if self.working_diff.error.take().is_some() {
                self.working_diff.applied = None;
                self.working_diff.gutter_applied = None;
            }
            if let Some(active) = &self.working_diff.active {
                active.cancellation.cancel();
            }
        }
        if mode == WorkingDiffMode::Full
            && let Some(active) = &self.working_diff.active
            && active.mode == WorkingDiffMode::GutterOnly
        {
            active.cancellation.cancel();
        }
        if self.working_diff.active.is_some()
            || self.working_diff.timer.is_some()
            || self.working_diff.desired.is_none()
            || self.working_diff_settled()
        {
            return Task::none();
        }
        self.working_diff.next_ticket = self.working_diff.next_ticket.wrapping_add(1).max(1);
        let ticket = self.working_diff.next_ticket;
        self.working_diff.timer = Some(ticket);
        let delay = self
            .working_diff
            .deadline
            .unwrap_or_else(Instant::now)
            .saturating_duration_since(Instant::now());
        cosmic::task::future(async move {
            tokio::time::sleep(delay).await;
            RepositoryAction::WorkingDiffDue { card, ticket }
        })
    }

    /// When entering Diff after editing in Edit (where only gutter marks ran),
    /// trigger the full diff build without waiting another 180ms debounce window.
    fn trigger_diff_surface_working_diff(&mut self, card: CardId) -> Task<RepositoryAction> {
        if self.source_surface == SourceSurface::Diff && !self.working_diff_settled() {
            self.working_diff.deadline = Some(Instant::now());
            self.working_diff.timer = None;
        }
        self.working_diff_task(card)
    }

    fn start_working_diff(&mut self, card: CardId, ticket: u64) -> Task<RepositoryAction> {
        if self.working_diff.timer != Some(ticket) {
            return Task::none();
        }
        self.working_diff.timer = None;
        if !same_diff_revision(&self.wanted_working_diff(), &self.working_diff.desired)
            || self
                .working_diff
                .deadline
                .is_some_and(|deadline| Instant::now() < deadline)
        {
            return self.working_diff_task(card);
        }
        let Some((_, revision, before)) = self.wanted_working_diff() else {
            return Task::none();
        };
        if self.working_diff.active.is_some() || self.working_diff_settled() {
            return Task::none();
        }
        let DocumentState::Editable(document) = &self.document else {
            return Task::none();
        };
        let identity = self.current_identity(card, document.path.clone());
        // Highlighting follows the bytes, which is the source; the identity
        // stays the row, which is what the result is matched against.
        let source = document.source.clone();
        // Capture an O(1) persistent line-tree snapshot on the UI thread;
        // materialization and diffing run off-thread inside spawn_blocking.
        let snapshot = document.content.text_snapshot();
        if snapshot.len() as u64 > MAX_DIFF_SIDE_BYTES {
            self.working_diff.applied = self.working_diff.desired.clone();
            self.working_diff.gutter_applied = self.working_diff.desired.clone();
            self.working_diff.presentation = self.diff_presentation;
            self.working_diff.error = Some("The unsaved buffer exceeds the diff size limit. Editing and safe saving remain available.".into());
            // A restyle left Git's comparison to this rebuild.
            return self.ensure_current_diff(card);
        }
        let cancellation = CancellationToken::new();
        let syntax_theme = self.syntax_theme;
        let font = self.editor_font;
        let mode = self.wanted_working_diff_mode();
        self.working_diff.active = Some(WorkingDiffJob {
            identity: identity.clone(),
            revision,
            ticket,
            before: Arc::clone(&before),
            presentation: self.diff_presentation,
            mode,
            cancellation: cancellation.clone(),
        });
        cosmic::task::future(async move {
            let baseline = Arc::clone(&before);
            let result = tokio::task::spawn_blocking(move || match mode {
                WorkingDiffMode::GutterOnly => {
                    let after = snapshot.without_cached_text().to_string_uncached();
                    diff_added_source_lines(&baseline, &after, &cancellation)
                        .ok()
                        .map(WorkingDiffOutcome::Gutter)
                }
                WorkingDiffMode::Full => {
                    let after = snapshot.without_cached_text().text();
                    build_document_diff(baseline, after, &source, syntax_theme, font, &cancellation)
                        .map(|model| WorkingDiffOutcome::Full(Box::new(model)))
                }
            })
            .await
            .map_err(|error| format!("Diff worker failed: {error}"));
            RepositoryAction::WorkingDiffLoaded {
                identity,
                revision,
                ticket,
                before,
                result,
            }
        })
    }

    fn finish_working_diff(
        &mut self,
        identity: AsyncIdentity,
        revision: u64,
        ticket: u64,
        before: Arc<str>,
        result: Result<Option<WorkingDiffOutcome>, String>,
    ) -> Task<RepositoryAction> {
        let matches_active = self.working_diff.active.as_ref().is_some_and(|active| {
            active.ticket == ticket
                && active.identity == identity
                && active.revision == revision
                && Arc::ptr_eq(&active.before, &before)
        });
        if !matches_active {
            return Task::none();
        }
        // A full job styled in a superseded presentation is cancelled when that
        // presentation is dropped; checking both keeps a result already queued
        // from installing the old palette or measurements. Gutter-only jobs do
        // not depend on presentation.
        let cancelled = self.working_diff.active.as_ref().is_some_and(|active| {
            active.cancellation.is_cancelled()
                || (active.mode == WorkingDiffMode::Full
                    && active.presentation != self.diff_presentation)
        });
        self.working_diff.active = None;
        let mut installed = false;
        let completed = Some((identity.generation, revision, Arc::clone(&before)));
        if !cancelled
            && self.accepts_selected(&identity)
            && same_diff_revision(&completed, &self.wanted_working_diff())
        {
            match result {
                Ok(Some(WorkingDiffOutcome::Gutter(additions))) => {
                    self.working_diff.additions = additions;
                    if let DocumentState::Editable(document) = &self.document {
                        let lines = document.content.source_line_ranges();
                        self.working_diff.additions = self
                            .working_diff
                            .additions
                            .iter()
                            .filter_map(|line| lines.get(*line))
                            .cloned()
                            .flatten()
                            .collect();
                    }
                    self.working_diff.gutter_applied = completed;
                    self.working_diff.error = None;
                }
                Ok(Some(WorkingDiffOutcome::Full(model))) => {
                    let mut model = *model;
                    model.before = before;
                    // The buffer exists; whether the index has the file is
                    // the baseline's to say.
                    model.absent = [
                        self.diff_model().is_some_and(|baseline| baseline.absent[0]),
                        false,
                    ];
                    self.working_diff.additions = added_source_lines(&model);
                    if let DocumentState::Editable(document) = &self.document {
                        let lines = document.content.source_line_ranges();
                        self.working_diff.additions = self
                            .working_diff
                            .additions
                            .iter()
                            .filter_map(|line| lines.get(*line))
                            .cloned()
                            .flatten()
                            .collect();
                    }
                    self.working_diff.applied = completed.clone();
                    self.working_diff.gutter_applied = completed;
                    self.working_diff.presentation = self.diff_presentation;
                    self.working_diff.error = None;
                    self.set_diff_state(
                        DiffBasis::IndexToWorktree,
                        DiffState::ready(RenderedDiff::Text {
                            model,
                            old_label: "Index".into(),
                            new_label: "Working buffer".into(),
                        }),
                    );
                    self.diff_change = self.diff_change.min(self.change_count().saturating_sub(1));
                    installed = true;
                }
                Ok(None) => {}
                Err(error) => {
                    self.working_diff.applied = completed.clone();
                    self.working_diff.gutter_applied = completed;
                    self.working_diff.presentation = self.diff_presentation;
                    self.working_diff.error = Some(error);
                }
            }
        }
        let mut next = self.working_diff_task(identity.card);
        if self.working_diff.error.is_some() {
            // A restyle may have left Git's comparison to this rebuild.
            next = Task::batch([next, self.ensure_current_diff(identity.card)]);
        }
        // A rebuild re-anchors the viewport in rows of the new model; a
        // mounted comparison has to be moved to match.
        if installed && self.source_surface == SourceSurface::Diff {
            return Task::batch([next, self.restore_visible_scroll()]);
        }
        next
    }

    fn file_has_basis(&self, file: &RepositoryFile, basis: &DiffBasis) -> bool {
        file.has_basis(basis) || (*basis == DiffBasis::IndexToWorktree && self.is_dirty())
    }

    fn can_show_diff(&self) -> bool {
        !self.is_saving()
            && !self.directory_only
            && self.subject_file().is_some_and(|file| {
                self.file_has_basis(&file, &self.diff_basis) || self.basis_resolution.is_some()
            })
    }

    /// Whether the diff surface can hold a discussion of the whole file: it
    /// renders one only above a text or no-text comparison, so a failed,
    /// empty, or unresolved comparison would hide a draft begun there. A
    /// comparison still loading does not count: a failure would leave its
    /// draft without a visible Save or Cancel control.
    pub fn can_show_file_discussion(&self) -> bool {
        self.can_show_diff()
            && self.basis_resolution.is_none()
            && self.working_diff_failure().is_none()
            && matches!(
                self.diff_state(&self.diff_basis),
                Some(DiffState::Ready(
                    RenderedDiff::Text { .. } | RenderedDiff::NoText(_),
                    _
                ))
            )
    }

    fn can_apply_markdown_mode(&self, preview: bool) -> bool {
        !self.is_saving() && self.offers_markdown_mode(preview)
    }

    /// Whether the open file has the mode at all, which a save or a Reload
    /// of the buffer on screen only holds still rather than takes away: the
    /// toolbar keeps showing the mode the reader is in meanwhile.
    fn offers_markdown_mode(&self, preview: bool) -> bool {
        match &self.document {
            DocumentState::Editable(_)
            | DocumentState::Loading {
                predecessor: Some(_),
            } => true,
            DocumentState::Image { .. } => preview,
            _ => false,
        }
    }

    /// Why the open file cannot switch to `basis` in place, as the toolbar's
    /// comparison control does without leaving its buffer, or `None` when it
    /// can.
    pub fn diff_basis_refusal(&self, basis: &DiffBasis) -> Option<DiffBasisRefusal> {
        if self.is_saving() {
            Some(DiffBasisRefusal::Saving)
        } else if self.directory_only {
            Some(DiffBasisRefusal::NoComparisons)
        } else if self.mutation_refresh_pending && !basis.is_immutable() {
            Some(DiffBasisRefusal::Refreshing)
        } else if !self
            .subject_file()
            .is_some_and(|file| self.file_has_basis(&file, basis))
        {
            Some(DiffBasisRefusal::NotListed)
        } else {
            None
        }
    }

    fn can_select_diff_basis(&self, basis: &DiffBasis) -> bool {
        self.diff_basis_refusal(basis).is_none()
    }

    fn can_select_committed_basis(&self, choice: CommittedChoice) -> bool {
        !self.is_saving()
            && !self.directory_only
            && self.selected.is_some()
            && self.basis_resolution != Some(BasisResolution::Resolving(choice))
            && !matches!(self.basis_resolution, Some(BasisResolution::NoCommits))
    }

    fn can_change_diff_layout(&self) -> bool {
        !self.is_saving()
            && self.source_surface == SourceSurface::Diff
            && self.diff_model().is_some()
    }

    fn can_navigate_diff(&self) -> bool {
        self.can_change_diff_layout()
            && self.change_count() != 0
            && (!self.editable_working_diff() || self.working_model_current())
    }

    fn can_retry_diff(&self) -> bool {
        self.source_surface == SourceSurface::Diff
            && self.basis_resolution.is_none()
            && self.can_select_diff_basis(&self.diff_basis)
            && (matches!(
                self.diff_state(&self.diff_basis),
                Some(DiffState::Ready(RenderedDiff::Error(_), _))
            ) || (self.editable_working_diff() && self.working_diff.error.is_some()))
    }

    pub fn is_dirty(&self) -> bool {
        matches!(&self.document,
            DocumentState::Editable(document)
                | DocumentState::Loading { predecessor: Some(document) }
                if document.dirty)
    }

    pub fn can_save(&self) -> bool {
        matches!(&self.document, DocumentState::Editable(document)
            if (document.dirty || document.durability_warning().is_some() || !document.device_unconfirmed.is_empty())
                && document.active_save.is_none())
    }

    fn can_discard_edits(&self) -> bool {
        matches!(&self.document, DocumentState::Editable(document) if document.dirty)
            && !self.is_saving()
            && !self.has_editor_recovery()
    }

    pub fn can_open_external(&self) -> bool {
        !self.standalone && self.selected.is_some() && !self.is_saving() && self.host.is_local()
    }

    /// Whether the open buffer reads as Markdown, by its name, its content or
    /// the reader's choice.
    pub fn reads_as_markdown(&self) -> bool {
        matches!(&self.document, DocumentState::Editable(document) if document.markdown)
    }

    pub fn is_saving(&self) -> bool {
        matches!(&self.document, DocumentState::Editable(document) if document.active_save.is_some())
    }

    pub fn blocks_navigation(&self) -> bool {
        self.has_editor_recovery()
            || self.is_dirty()
            || self.is_saving()
            || self.reload_holds_edits()
            || matches!(&self.document, DocumentState::Editable(document) if document.durability_warning().is_some())
    }

    /// Whether abandoning the editor buffer is sufficient to release every
    /// repository navigation fence.
    ///
    /// A post-persist durability warning describes unresolved disk state, not
    /// merely unsaved editor contents. Discarding the buffer cannot resolve it.
    pub fn can_abandon_unsaved_changes(&self) -> bool {
        !self.has_editor_recovery()
            && matches!(
                &self.document,
                DocumentState::Editable(document)
                    if document.dirty
                        && document.active_save.is_none()
                        && document.durability_warning().is_none()
            )
    }

    pub fn has_durability_warning(&self) -> bool {
        matches!(&self.document, DocumentState::Editable(document) if document.durability_warning().is_some())
    }

    pub fn inspector_context(&self) -> RepositoryInspectorContext {
        let (file_list, file_count, file_error) = match &self.files {
            FileListState::Loading => ("Loading", None, None),
            FileListState::Ready(files) => ("Ready", Some(files.len()), None),
            FileListState::Failed(error) => ("Unavailable", None, Some(error.clone())),
        };
        let selected_path = self.selected.as_ref().map(|file| file.path.clone());
        let selected_status = self.selected.as_ref().and_then(|file| file.status.clone());
        let document = match &self.document {
            DocumentState::None => "No file selected",
            DocumentState::Loading { .. } => "Loading",
            DocumentState::Editable(_) if self.is_saving() => "Saving",
            DocumentState::Editable(document) if document.conflict => "Save conflict",
            DocumentState::Editable(document) if document.durability_warning().is_some() => {
                "Durability warning"
            }
            DocumentState::Editable(document) if document.error.is_some() => "Save failed",
            DocumentState::Editable(_) if self.is_dirty() => "Unsaved changes",
            DocumentState::Editable(_) => "Editable",
            DocumentState::Image { .. } => "Image preview",
            DocumentState::Pdf { rendering, .. } if rendering.is_some() => "Rendering page",
            DocumentState::Pdf { .. } => "Document preview",
            DocumentState::ReadOnly { .. } => "Read-only",
            DocumentState::Failed { .. } => "Unavailable",
        };
        let (document_error, conflict) = match &self.document {
            DocumentState::Editable(document) => (
                document
                    .error
                    .clone()
                    .or_else(|| document.durability_warning.clone()),
                document.conflict,
            ),
            DocumentState::Failed { message, .. } => (Some(message.clone()), false),
            _ => (None, false),
        };
        let selected = self.selected.is_some();
        let selected_changed = self.selected.as_ref().is_some_and(RepositoryFile::changed);
        let subject = self.subject_file();
        let has_staged = subject.as_ref().is_some_and(|file| file.staged);
        let has_unstaged = subject.as_ref().is_some_and(|file| file.unstaged);
        let editor = selected && self.source_surface == SourceSurface::Editor;
        let diff = selected && self.source_surface == SourceSurface::Diff;
        let markdown_mode = editor.then_some(match self.markdown_mode {
            MarkdownMode::Edit => "Edit",
            MarkdownMode::Preview => "Preview",
        });
        let markdown_mode = matches!(&self.document, DocumentState::Editable(_))
            .then_some(markdown_mode)
            .flatten();
        let (diff_state, diff_error, diff_additions, diff_deletions, diff_change) = if !diff {
            (None, None, None, None, None)
        } else if let Some(resolution) = &self.basis_resolution {
            // An unresolved comparison is the whole story of the surface, so
            // no stale diff is reported behind it.
            match resolution {
                BasisResolution::Resolving(_) => (Some("Loading"), None, None, None, None),
                BasisResolution::NeedsBase(_) => (Some("Choose a base"), None, None, None, None),
                BasisResolution::NoCommits => (
                    Some("Unavailable"),
                    Some("This branch has no commits yet, so there is nothing to compare.".into()),
                    None,
                    None,
                    None,
                ),
                BasisResolution::Unavailable(message) => {
                    (Some("Unavailable"), Some(message.clone()), None, None, None)
                }
            }
        } else {
            match self.displayed_diff_state() {
                None => (Some("No changes"), None, Some(0), Some(0), None),
                Some(DiffState::Loading { .. }) => (Some("Loading"), None, None, None, None),
                Some(DiffState::Ready(RenderedDiff::Text { model, .. }, _)) => {
                    let changes = model.change_starts(self.diff_mode).len();
                    (
                        Some(if changes == 0 { "No changes" } else { "Ready" }),
                        None,
                        Some(model.additions),
                        Some(model.deletions),
                        (changes != 0).then_some((self.diff_change + 1, changes)),
                    )
                }
                Some(DiffState::Ready(RenderedDiff::Error(error), _)) => {
                    (Some("Unavailable"), Some(error.clone()), None, None, None)
                }
                Some(DiffState::Ready(RenderedDiff::NoText(content), _)) => {
                    (Some(no_text_kind(content)), None, None, None, None)
                }
            }
        };
        // A retry re-reads the comparison. A basis that never resolved has no
        // comparison to re-read, and its own surface offers the base choice,
        // so the retry control stays unarmed for it.
        let can_retry_diff = self.can_retry_diff();
        RepositoryInspectorContext {
            file_list,
            file_count,
            file_error,
            selected_path,
            selected_status,
            selected_changed,
            has_staged,
            has_unstaged,
            surface: if !selected {
                "Files"
            } else if diff {
                "Diff"
            } else {
                "Editor"
            },
            document,
            document_error,
            conflict,
            markdown_mode,
            diff_basis: diff.then(|| basis_choice_label(&self.diff_basis)),
            diff_mode: diff.then_some(match self.diff_mode {
                DiffMode::Inline => "Inline",
                DiffMode::Split => "Split",
            }),
            diff_state,
            diff_error,
            diff_additions,
            diff_deletions,
            diff_change,
            dirty: self.is_dirty(),
            saving: self.is_saving(),
            can_save: self.can_save(),
            // Discarding the local buffer is still a valid editor action when
            // a durability warning remains; it just cannot authorize closing
            // or navigation, because that disk-state fence stays installed.
            can_discard: self.can_discard_edits(),
            can_reload: conflict
                || matches!(&self.document, DocumentState::Editable(document) if document.durability_warning().is_some())
                || matches!(&self.document, DocumentState::Failed { .. }),
            can_retry_diff,
            can_show_diff: self.can_show_diff(),
            can_change_diff_layout: self.can_change_diff_layout(),
            can_select_staged_diff: self.can_select_diff_basis(&DiffBasis::HeadToIndex),
            can_select_unstaged_diff: self.can_select_diff_basis(&DiffBasis::IndexToWorktree),
            can_back: selected
                && self.descriptor.selected_file.is_none()
                && !self.blocks_navigation(),
        }
    }

    pub fn abandon_unsaved_changes(&mut self) -> bool {
        if !self.can_abandon_unsaved_changes() {
            return false;
        }
        let DocumentState::Editable(document) = &mut self.document else {
            unreachable!("discard eligibility requires an editable document");
        };
        // Reached from the application's dirty-close dialog, which throws the
        // buffer away without the editor ever seeing an action for it.
        let edits = document.discard_edits();
        self.push_lsp_edits(edits);
        true
    }

    pub fn save_error(&self) -> Option<&str> {
        match &self.document {
            DocumentState::Editable(document) => document
                .error
                .as_deref()
                .or(document.durability_warning.as_deref()),
            _ => None,
        }
    }

    pub fn has_save_conflict(&self) -> bool {
        matches!(&self.document, DocumentState::Editable(document) if document.conflict)
    }

    pub fn set_auto_save(&mut self, enabled: bool) {
        if self.auto_save != enabled {
            self.auto_save = enabled;
            self.auto_save_pending = None;
            self.next_auto_save_ticket = self.next_auto_save_ticket.wrapping_add(1);
        }
    }

    /// Diff rows are editor lines: they follow the editor's family, size and
    /// line height, keeping the reader's logical position.
    ///
    /// A size change scales the measured line widths. Another family has
    /// other advances, so its comparisons are dropped like a palette change
    /// and measured again; [`Self::refresh_diff_presentation`] requests them.
    pub fn set_editor_font(&mut self, font: Font, size: f32) {
        if self.editor_font == font && self.editor_font_size == size {
            return;
        }
        let family_changed = self.editor_font.family != font.family;
        self.editor_font = font;
        self.editor_font_size = size;
        if family_changed {
            self.discard_rendered_diffs();
        }
        self.update_diff_typography();
    }

    /// Requests the comparisons a presentation change dropped, the live
    /// buffer's or else the Git one on screen, and moves the mounted surface
    /// to its retained position.
    pub fn refresh_diff_presentation(&mut self, card: CardId) -> Task<RepositoryAction> {
        Task::batch([
            self.ensure_current_diff(card),
            self.working_diff_task(card),
            self.restore_visible_scroll(),
        ])
    }

    fn diff_typography(&self) -> DiffTypography {
        DiffTypography {
            font: self.editor_font,
            size: self.editor_font_size,
            line_height: self.editor_font_size * self.line_height,
        }
    }

    /// Re-lays every retained comparison at the current row height, keeping
    /// the logical row the reader is on.
    fn update_diff_typography(&mut self) {
        let anchor = self.current_diff_viewport();
        let height = self.diff_typography().line_height;
        for (_, state) in &mut self.diffs {
            if let DiffState::Ready(_, layout) = state {
                layout.set_row_height(height);
            }
        }
        if let Some(RetainedDiff {
            state: DiffState::Ready(_, layout),
            ..
        }) = &mut self.stale_diff
        {
            layout.set_row_height(height);
        }
        self.diff_layout_revision = self.diff_layout_revision.wrapping_add(1);
        self.apply_diff_viewport(anchor);
    }

    fn auto_save_revision(&self) -> Option<u64> {
        if self.has_editor_recovery() {
            return None;
        }
        match &self.document {
            DocumentState::Editable(document)
                if self.auto_save
                    && document.dirty
                    && document.active_save.is_none()
                    && !document.conflict
                    && document.error.is_none()
                    && document.durability_warning().is_none() =>
            {
                Some(document.revision)
            }
            _ => None,
        }
    }

    /// Called after buffer changes (including LSP completions) and save results.
    /// Unchanged revisions do not create timers; stale timers cannot write.
    pub fn auto_save_task(&mut self, card: CardId) -> Task<RepositoryAction> {
        let Some(revision) = self.auto_save_revision() else {
            self.auto_save_pending = None;
            return Task::none();
        };
        if self.auto_save_pending == Some((self.generation, revision)) {
            return Task::none();
        }
        let Some(due) = self.schedule_auto_save(card, revision) else {
            return Task::none();
        };
        cosmic::task::future(async move {
            tokio::time::sleep(Duration::from_millis(800)).await;
            due
        })
    }

    /// Makes the automatic save of the current edits due now rather than
    /// after the idle delay, as leaving the file does. The save goes through
    /// the host as a timed one would, as [`RepositoryAction::AutoSaveDue`],
    /// and the timer already waiting is retired.
    pub fn auto_save_now(&mut self, card: CardId) -> Task<RepositoryAction> {
        self.auto_save_revision()
            .and_then(|revision| self.schedule_auto_save(card, revision))
            .map_or_else(Task::none, Task::done)
    }

    fn schedule_auto_save(&mut self, card: CardId, revision: u64) -> Option<RepositoryAction> {
        let selected = self.selected.as_ref()?;
        let identity = self.current_identity(card, selected.path.clone());
        self.auto_save_pending = Some((self.generation, revision));
        self.next_auto_save_ticket = self.next_auto_save_ticket.wrapping_add(1);
        Some(RepositoryAction::AutoSaveDue {
            identity,
            revision,
            ticket: self.next_auto_save_ticket,
        })
    }

    /// Holds an open asked for while this buffer blocks navigation. When its
    /// save alone stands in the way, the save is started now and the open
    /// follows it; anything that needs the reader refuses the open, as before.
    fn defer_open(&mut self, open: RepositoryAction) -> Task<RepositoryAction> {
        if !self.save_releases_navigation() {
            return Task::none();
        }
        let card = open.card();
        self.deferred_open = Some((self.generation, open));
        self.auto_save_now(card)
    }

    /// Runs the deferred open once its save has landed, or drops it when the
    /// save failed or met something the reader has to resolve.
    /// `save_finished` says whether a save has just ended.
    fn resume_deferred_open(&mut self, save_finished: bool) -> Task<RepositoryAction> {
        let Some((generation, _)) = &self.deferred_open else {
            return Task::none();
        };
        if *generation != self.generation {
            self.deferred_open = None;
            return Task::none();
        }
        if !self.blocks_navigation() {
            let (_, open) = self.deferred_open.take().expect("checked above");
            return self.update_inner(open);
        }
        if !self.save_releases_navigation() {
            self.deferred_open = None;
            return Task::none();
        }
        if !save_finished || self.is_saving() {
            return Task::none();
        }
        // Edits made while the save ran are saved too, rather than after the
        // idle delay.
        let card = self.deferred_open.as_ref().expect("checked above").1.card();
        self.auto_save_now(card)
    }

    /// Whether saving alone stands between this buffer and leaving it: its
    /// edits are waiting only for autosave, or a save of them is running,
    /// and nothing needs the reader, such as a conflict, a failed save or a
    /// durability warning. Leaving can then wait for the save rather than
    /// refuse.
    pub fn save_releases_navigation(&self) -> bool {
        !self.has_editor_recovery()
            && matches!(&self.document, DocumentState::Editable(document)
                if !document.conflict
                    && document.error.is_none()
                    && document.durability_warning().is_none()
                    && (document.active_save.is_some() || (self.auto_save && document.dirty)))
    }

    pub fn request_save(&mut self, card: CardId, overwrite: bool) -> Task<RepositoryAction> {
        // Save is an editing boundary even when the current bytes are already
        // saved, or a background write currently prevents starting a new one.
        if let DocumentState::Editable(document) = &mut self.document {
            document.history.seal();
        }
        self.request_save_inner(card, overwrite)
    }

    /// Saves without changing what the pane shows: a reader saving from
    /// Preview stays in Preview. Only a failed or conflicting save reveals the
    /// editor, when its result arrives, so the reader can recover the buffer.
    fn request_save_inner(&mut self, card: CardId, overwrite: bool) -> Task<RepositoryAction> {
        self.request_save_with_writer(card, overwrite, crate::editor::retained_save::save_file_at)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn request_save_with_sync_warning_for_test(
        &mut self,
        card: CardId,
    ) -> Task<RepositoryAction> {
        self.request_save_with_writer(card, false, |root, path, text, hash, overwrite, context| {
            crate::editor::retained_save::save_file_with_cleanup_warning_at(
                root,
                path,
                text,
                hash,
                overwrite,
                context,
                |_, _| Ok(()),
            )
        })
    }

    fn request_save_with_writer(
        &mut self,
        card: CardId,
        overwrite: bool,
        write: impl FnOnce(
            &crate::fs_safety::Root,
            &Path,
            &str,
            blake3::Hash,
            bool,
            &crate::filesystem_recovery_context::FilesystemRecoveryContext,
        ) -> Result<
            crate::editor::retained_save::RetainedSaveOutcome,
            crate::editor::retained_save::RetainedSaveError,
        > + Send
        + 'static,
    ) -> Task<RepositoryAction> {
        self.clear_resolved_operation_recovery();
        if self.has_editor_recovery() {
            return Task::none();
        }
        if let FileHost::Device(device) = &self.host {
            return self.request_device_save(card, overwrite, device.clone());
        }
        let Some(root) = self
            .original_editor_root
            .clone()
            .filter(|_| self.original_read_attested)
        else {
            if let DocumentState::Editable(document) = &mut self.document {
                document.error = Some(
                    "The original read root is unavailable; reopen this file before saving.".into(),
                );
                document.error_from_document_watch = false;
            }
            return Task::none();
        };
        let Some((window, known)) = self
            .save_recovery_window
            .clone()
            .zip(self.known_checkout_paths.clone())
        else {
            if let DocumentState::Editable(document) = &mut self.document {
                document.error = Some("File recovery custody is unavailable; the save was refused before changing files.".into());
                document.error_from_document_watch = false;
            }
            return Task::none();
        };
        let (path, destination, text, disk_hash, revision, history_revision, snapshot_source) =
            match &self.document {
                DocumentState::Editable(document)
                    if (document.dirty || document.durability_warning().is_some())
                        && document.active_save.is_none() =>
                {
                    (
                        document.path.clone(),
                        document.source.clone(),
                        document.content.text(),
                        document.disk_hash,
                        document.revision,
                        document.history.revision(),
                        document.content.text_snapshot(),
                    )
                }
                _ => return Task::none(),
            };
        let operation = match crate::operation_recovery::begin_operation(
            &window,
            self.descriptor.worktree.clone(),
            root.clone(),
        ) {
            Ok(operation) => operation,
            Err(error) => {
                if let DocumentState::Editable(document) = &mut self.document {
                    document.error = Some(error);
                    document.error_from_document_watch = false;
                }
                return Task::none();
            }
        };

        // The ticket is about the selected row, which is what a result is
        // matched against; the bytes go where they were read from.
        let identity = self.current_identity(card, path);
        self.next_save_ticket = self.next_save_ticket.wrapping_add(1).max(1);
        let ticket = SaveTicket {
            id: self.next_save_ticket,
            identity: identity.clone(),
            revision,
            history_revision,
            snapshot_source,
            snapshot: text.clone(),
        };
        if let DocumentState::Editable(document) = &mut self.document {
            // Background persistence is not a new editing gesture. Its
            // 800 ms debounce can expire inside a one-second typing group;
            // explicit Save seals that group at its public entry point.
            document.active_save = Some(ticket.clone());
            document.error = None;
            document.error_from_document_watch = false;
        }
        let saved_text = text.clone();
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                operation.start();
                let result =
                    crate::filesystem_recovery_context::FilesystemRecoveryContext::acquire_for_save(
                        &root, &destination, &known,
                    )
                    .map_err(|error| {
                        #[cfg(any(test, feature = "test-support"))]
                        {
                            use std::io::Write as _;
                            let _ = writeln!(
                                std::io::stderr().lock(),
                                "[save-worker-diagnostic] stage=acquire_for_save boundary=Err fd_role=original_source source={:?} destination={:?} raw_errno=not_retained error={}",
                                root.path(),
                                destination,
                                error,
                            );
                        }
                        match error.authority {
                            Some(authority) => {
                                crate::editor::retained_save::RetainedSaveError::Recovery {
                                    message: error.message,
                                    authority,
                                }
                            }
                            None => crate::editor::retained_save::RetainedSaveError::Io(error.message),
                        }
                    })
                    .and_then(|context| {
                        let result = write(
                            &root,
                            &destination,
                            &text,
                            disk_hash,
                            overwrite,
                            &context,
                        );
                        #[cfg(any(test, feature = "test-support"))]
                        if let Err(error) = &result {
                            use std::io::Write as _;
                            let _ = writeln!(
                                std::io::stderr().lock(),
                                "[save-worker-diagnostic] stage=write boundary=Err fd_roles=original_source,recovery_placement source={:?} destination={:?} placement={:?} raw_errno=not_retained error={}",
                                root.path(),
                                destination,
                                context.placement().directory().path(),
                                error,
                            );
                        }
                        crate::editor::retained_save::finish_context(&context, result)
                    });
                let authority = match &result {
                    Ok(outcome) => outcome.recovery_authority(),
                    Err(error) => error.recovery_authority(),
                }
                .cloned();
                operation.finish(authority);
                result
            })
            .await
            .map_err(|error| {
                crate::editor::retained_save::RetainedSaveError::Io(format!(
                    "save worker failed: {error}"
                ))
            })
            .and_then(|result| result);
            RepositoryAction::RetainedSaveFinished {
                identity,
                ticket: ticket.id,
                revision,
                saved_text,
                result,
            }
        })
    }

    /// Saves a device pane's buffer on its device. The device holds the
    /// save to the file the buffer was read from, as a save here is held to
    /// this computer's; there is no crash-recovery copy on this computer to
    /// take custody of, because the bytes never touch its disk.
    fn request_device_save(
        &mut self,
        card: CardId,
        overwrite: bool,
        device: Arc<dyn DeviceFiles>,
    ) -> Task<RepositoryAction> {
        if !self.original_read_attested {
            if let DocumentState::Editable(document) = &mut self.document {
                document.error = Some("Reopen this file before saving it.".into());
                document.error_from_document_watch = false;
            }
            return Task::none();
        }
        let (
            path,
            destination,
            text,
            disk_hash,
            disk_revision,
            overwrite,
            unconfirmed,
            revision,
            history_revision,
            snapshot_source,
        ) = match &self.document {
            DocumentState::Editable(document)
                if (document.dirty
                    || document.durability_warning().is_some()
                    || !document.device_unconfirmed.is_empty())
                    && document.active_save.is_none() =>
            {
                // Overwrite replaces the version the reader was shown, so
                // a change made after they looked is a conflict again.
                let (disk_hash, disk_revision, overwrite_current) = match &document.disk_version {
                    Some(DiskVersion {
                        disk_hash,
                        device_revision: Some(revision),
                        ..
                    }) if overwrite => (*disk_hash, Some(*revision), false),
                    _ => (document.disk_hash, document.device_revision, overwrite),
                };
                (
                    document.path.clone(),
                    document.source.clone(),
                    document.content.text(),
                    disk_hash,
                    disk_revision,
                    overwrite_current,
                    document.device_unconfirmed.clone(),
                    document.revision,
                    document.history.revision(),
                    document.content.text_snapshot(),
                )
            }
            _ => return Task::none(),
        };
        let identity = self.current_identity(card, path);
        self.next_save_ticket = self.next_save_ticket.wrapping_add(1).max(1);
        let ticket = SaveTicket {
            id: self.next_save_ticket,
            identity: identity.clone(),
            revision,
            history_revision,
            snapshot_source,
            snapshot: text.clone(),
        };
        if let DocumentState::Editable(document) = &mut self.document {
            document.active_save = Some(ticket.clone());
            document.error = None;
            document.error_from_document_watch = false;
        }
        let save = device_host::DeviceSave {
            worktree: identity.worktree.clone(),
            destination,
            text: text.clone(),
            disk_hash,
            disk_revision,
            unconfirmed,
            overwrite,
        };
        cosmic::task::future(async move {
            let saved =
                tokio::task::spawn_blocking(move || device_host::save(device.as_ref(), save))
                    .await
                    .unwrap_or_else(|error| device_host::DeviceSaved {
                        result: Err(FileIoError::Io(format!("save worker failed: {error}"))),
                        revision: None,
                        // Whatever it sent, the file's version is unknown.
                        earlier: EarlierSaves::Pending,
                    });
            RepositoryAction::DeviceSaveFinished {
                identity,
                ticket: ticket.id,
                revision,
                saved_text: text,
                result: saved.result,
                device_revision: saved.revision,
                earlier: saved.earlier,
            }
        })
    }

    /// The shell owns this subscription for every open buffer, including
    /// background tabs. Its identity is the document lifetime, not its path.
    pub fn document_subscription(&self, card: CardId) -> iced::Subscription<RepositoryAction> {
        let Some(watch) = &self.document_watch else {
            return iced::Subscription::none();
        };
        #[derive(Clone)]
        struct Source(CardId, DocumentWatch);
        impl std::hash::Hash for Source {
            fn hash<H: std::hash::Hasher>(&self, hasher: &mut H) {
                std::hash::Hash::hash(&self.0, hasher);
                std::hash::Hash::hash(&self.1.id(), hasher);
            }
        }
        iced::Subscription::run_with(Source(card, watch.clone()), |source| {
            let card = source.0;
            let watch = source.1.id();
            let receiver = source.1.receiver();
            iced::futures::stream::unfold(receiver, move |receiver| async move {
                receiver.recv().await.ok()?;
                Some((RepositoryAction::DocumentChanged { card, watch }, receiver))
            })
        })
    }

    /// Shows the file's new contents in the open buffer as one undoable edit,
    /// keeping the document, its caret, scroll position and comparisons.
    ///
    /// The working comparison follows the new text the way it follows typing;
    /// the index and committed sides it compares against are unchanged by a
    /// write to the worktree file.
    fn reload_in_place(
        &mut self,
        card: CardId,
        text: String,
        disk_hash: blake3::Hash,
    ) -> Task<RepositoryAction> {
        let DocumentState::Editable(document) = &mut self.document else {
            return Task::none();
        };
        let edits = document.reload_from_disk(text, disk_hash);
        self.disk_comparison = None;
        self.push_lsp_edits(edits);
        // Completions and hover answered positions in the replaced text.
        self.dismiss_editor_results();
        self.refresh_find_matches();
        Task::batch([self.markdown_task(card), self.diagram_task(card)])
    }

    /// The comparison with the newer file on disk, while it still compares
    /// the buffer and the disk version the reader is deciding between.
    fn current_disk_comparison(&self) -> Option<&DiskComparison> {
        let comparison = self.disk_comparison.as_ref()?;
        let DocumentState::Editable(document) = &self.document else {
            return None;
        };
        (self.accepts_selected(&comparison.identity)
            && comparison.revision == document.revision
            && document
                .disk_version
                .as_ref()
                .is_some_and(|version| version.disk_hash == comparison.disk_hash))
        .then_some(comparison)
    }

    /// Starts comparing the buffer with the newer file on disk, off the UI
    /// thread, and shows the comparison in the editor's place.
    fn compare_with_disk(&mut self, card: CardId) -> Task<RepositoryAction> {
        let DocumentState::Editable(document) = &self.document else {
            return Task::none();
        };
        let Some(version) = &document.disk_version else {
            self.disk_comparison = None;
            return Task::none();
        };
        let identity = self.current_identity(card, document.path.clone());
        let (revision, disk_hash) = (document.revision, version.disk_hash);
        let cancellation = CancellationToken::new();
        // A comparison rebuilt for a newer file keeps the reader's place.
        let (viewport, horizontal, scroll_id) = self.disk_comparison.take().map_or_else(
            || (ListViewport::default(), 0.0, widget::Id::unique()),
            |previous| {
                (
                    previous.live_viewport(),
                    previous.live_horizontal(),
                    previous.scroll_id,
                )
            },
        );
        let comparison = |state| DiskComparison {
            identity: identity.clone(),
            revision,
            disk_hash,
            state,
            viewport,
            horizontal,
            scroll_id: scroll_id.clone(),
            scroll_seen: Cell::new(None),
        };
        let snapshot = document.content.text_snapshot();
        if snapshot.len() as u64 > MAX_DIFF_SIDE_BYTES
            || version.text.len() as u64 > MAX_DIFF_SIDE_BYTES
        {
            self.disk_comparison = Some(comparison(DiffState::ready(RenderedDiff::Error(
                "This file is too large to compare. Reload or keep your edits without a comparison."
                    .into(),
            ))));
            return Task::none();
        }
        let before: Arc<str> = Arc::from(version.text.as_str());
        let source = document.source.clone();
        let (syntax_theme, font) = (self.syntax_theme, self.editor_font);
        self.disk_comparison = Some(comparison(DiffState::Loading {
            request: 0,
            cancellation: cancellation.clone(),
        }));
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                let after = snapshot.without_cached_text().text();
                build_document_diff(before, after, &source, syntax_theme, font, &cancellation)
            })
            .await
            .map_err(|error| format!("Diff worker failed: {error}"));
            RepositoryAction::DiskComparisonLoaded {
                identity,
                revision,
                disk_hash,
                result: result.map(|model| model.map(Box::new)),
            }
        })
    }

    fn reload_changed_document(&mut self, card: CardId) -> Task<RepositoryAction> {
        if !self.document_reload_pending
            || self.document_reading
            || self.is_saving()
            || self.has_editor_recovery()
        {
            return Task::none();
        }
        let Some(selected) = &self.selected else {
            return Task::none();
        };
        let watch = self.document_watch.clone();
        if watch.is_none() && self.host.is_local() {
            return Task::none();
        }
        self.document_reload_pending = false;
        self.document_reading = true;
        let identity = self.current_identity(card, selected.path.clone());
        let retained_source = match &self.document {
            DocumentState::Editable(document)
            | DocumentState::Loading {
                predecessor: Some(document),
            } => Some(document.source.clone()),
            _ => None,
        };
        file_task(
            self.host.clone(),
            identity,
            self.document_tone,
            self.original_editor_root.clone(),
            retained_source,
            watch,
            true,
        )
    }

    pub fn update(&mut self, action: RepositoryAction) -> Task<RepositoryAction> {
        self.clear_resolved_operation_recovery();
        if let Some(authority) = action
            .recovery_authority()
            .filter(|authority| !authority.is_resolved())
        {
            self.editor_recovery = Some(
                match self.editor_recovery.take().filter(|old| !old.is_resolved()) {
                    Some(old) => old.combine(authority.clone()),
                    None => authority.clone(),
                },
            );
        }
        let card = action.card();
        // Another destination replaces an open still waiting on a save.
        if matches!(
            action,
            RepositoryAction::OpenWorkingDiff { .. }
                | RepositoryAction::OpenCommittedFile { .. }
                | RepositoryAction::BackToFiles { .. }
        ) {
            self.deferred_open = None;
        }
        let save_finished = matches!(
            action,
            RepositoryAction::SaveFinished { .. } | RepositoryAction::RetainedSaveFinished { .. }
        );
        let task = self.update_inner(action);
        let task = Task::batch([task, self.resume_deferred_open(save_finished)]);
        if let Some(active) = &self.find_replacement
            && !self.replacement_is_current(active)
        {
            active.cancellation.cancel();
        }
        Task::batch([
            task,
            self.find_task(card),
            self.reload_changed_document(card),
            self.sync_preview_find(card),
        ])
    }

    /// Searches the rendered preview while Find is open over it. A new
    /// search lands on the first match from the top of the viewport; a step
    /// scrolls to the match it moved to.
    fn sync_preview_find(&mut self, card: CardId) -> Task<RepositoryAction> {
        if !self.find_open || !self.preview_surface_visible() {
            return Task::none();
        }
        let DocumentState::Editable(document) = &self.document else {
            return Task::none();
        };
        // The view's own style, so the parsed text's cached spans survive.
        let style =
            crate::design::markdown_settings(&cosmic::theme::active(), self.editor_font_size).style;
        if self.preview_find.sync(
            document.preview_generation,
            &document.markdown_items,
            &document.preview_text,
            document.markdown,
            style,
            &self.find_query,
            self.find_options,
        ) {
            self.preview_find_reveal = preview_find::Reveal::FromView;
        }
        let reveal = std::mem::take(&mut self.preview_find_reveal);
        if self.preview_find.total() == 0 {
            return Task::none();
        }
        match reveal {
            preview_find::Reveal::Nothing => Task::none(),
            preview_find::Reveal::Current => preview_find::scroll_to_current(
                self.preview_scroll_id.clone(),
                self.preview_fence_scroll.clone(),
                self.preview_find_target.clone(),
            ),
            preview_find::Reveal::FromView => {
                let revision = self.preview_find.revision();
                preview_find::first_in_view(
                    self.preview_scroll_id.clone(),
                    self.preview_find_target.clone(),
                )
                .map(move |occurrence| RepositoryAction::PreviewFindAnchored {
                    card,
                    revision,
                    occurrence,
                })
            }
        }
    }

    fn update_inner(&mut self, action: RepositoryAction) -> Task<RepositoryAction> {
        if matches!(
            &action,
            RepositoryAction::Save { .. }
                | RepositoryAction::DiscardEdits { .. }
                | RepositoryAction::StageSelected { .. }
                | RepositoryAction::StageHunk { .. }
                | RepositoryAction::RevertHunk { .. }
                | RepositoryAction::ApplySourceSurface { .. }
                | RepositoryAction::ApplyMarkdownMode { .. }
                | RepositoryAction::ApplyDiffMode { .. }
                | RepositoryAction::ApplyDiffBasis { .. }
                | RepositoryAction::OpenExternal { .. }
        ) {
            self.toolbar_overflow_open = false;
        }
        match action {
            RepositoryAction::RefreshFiles { card } => self.initial_load(card),
            RepositoryAction::ListDirectory { card, path } => self.list_directory(card, path),
            RepositoryAction::SearchDirectory { card, query } => self.search_directory(card, query),
            RepositoryAction::DirectoryListed { identity, result } => {
                if identity.generation != self.file_list_generation {
                    return Task::none();
                }
                let FileListState::Ready(files) = &mut self.files else {
                    return Task::none();
                };
                let Ok(entries) = result else {
                    return Task::none();
                };
                let prefix = &identity.path;
                files
                    .retain(|file| file.path == *prefix || file.path.strip_prefix(prefix).is_err());
                files.extend(entries);
                files.sort_by(|left, right| left.path.cmp(&right.path));
                Task::none()
            }
            RepositoryAction::NewTerminal { .. }
            | RepositoryAction::DirectorySearchLoaded { .. } => Task::none(),
            RepositoryAction::Clipboard { card, op } => self.clipboard(card, op),
            RepositoryAction::ClipboardPasteRead { identity, text } => {
                if !self.accepts_selected(&identity) {
                    return Task::none();
                }
                self.update_inner(RepositoryAction::EditorAction {
                    card: identity.card,
                    action: text_editor::Action::Edit(text_editor::Edit::Paste(text)),
                })
            }
            RepositoryAction::StageSelected { .. } | RepositoryAction::StageHunk { .. } => {
                Task::none()
            }
            RepositoryAction::RevertHunk { card, hunk } => self.revert_hunk(card, &hunk),
            RepositoryAction::FileListUnchanged { identity } => {
                if !self.accepts_file_list(&identity) || identity.path != Path::new(".") {
                    return Task::none();
                }
                self.file_list_loading = false;
                self.file_list_started = None;
                self.background_file_refresh = false;
                if std::mem::take(&mut self.file_list_refresh_queued) {
                    return self.initial_load(identity.card);
                }
                // Nothing in the worktree moved, so nothing here moves
                // either: no rebuild, no assignment to `files`, no repaint.
                // A comparison that could not be named again last time, for
                // a save or a choice in progress, gets another chance.
                self.refresh_head_basis(identity.card)
            }
            RepositoryAction::FilesLoaded { identity, result } => {
                if !self.accepts_file_list(&identity) || identity.path != Path::new(".") {
                    return Task::none();
                }
                self.file_list_loading = false;
                self.file_list_started = None;
                if std::mem::take(&mut self.file_list_refresh_queued) {
                    // A save or mutation happened after this read started.
                    // Discard its status and perform one authoritative follow-up.
                    return self.initial_load(identity.card);
                }
                // Committed only now: a digest recorded for a list this card
                // never installed would make the next refresh believe the
                // worktree it describes is already on screen.
                let deposited = self
                    .file_list_deposit
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone()
                    .filter(|deposit| deposit.generation == identity.generation);
                self.file_list_digest = deposited.as_ref().map(|deposit| deposit.digest);
                let head_moved = match deposited {
                    Some(deposit) => self
                        .list_head
                        .replace(deposit.head.clone())
                        .is_some_and(|previous| previous != deposit.head),
                    None => false,
                };
                let result = result.map(|files| self.merge_directory_listing(files));
                let changed = match (&result, &self.selected) {
                    (Ok(after), Some(selected)) => {
                        // A successful save already updates this snapshot.
                        // Comparing the older list would discard its current
                        // native diff after every first autosave.
                        after
                            .iter()
                            .find(|file| file.path == selected.path)
                            .map_or(selected.changed(), |file| status_moved(file, selected))
                    }
                    _ => false,
                };
                // A moved `HEAD` changes what the staged comparison is taken
                // against even when the file's own status reads the same, and
                // whichever read sees the move first is the only one that
                // will.
                let background_changed =
                    (std::mem::take(&mut self.background_file_refresh) && changed) || head_moved;
                if background_changed {
                    self.drop_mutable_diffs();
                }
                let refresh_selected =
                    (self.mutation_refresh_pending || background_changed) && result.is_ok();
                self.files = result.map_or_else(FileListState::Failed, FileListState::Ready);
                let rebase = self.refresh_head_basis(identity.card);
                let relist = Task::batch([self.relist_expanded_directories(identity.card), rebase]);
                if refresh_selected {
                    self.mutation_refresh_pending = false;
                    Task::batch([relist, self.refresh_selected_status(identity.card)])
                } else {
                    relist
                }
            }
            RepositoryAction::OpenFile { .. } | RepositoryAction::OpenFileFromBrowser { .. }
                if self.blocks_navigation() =>
            {
                self.defer_open(action)
            }
            RepositoryAction::OpenFile { card, path } => {
                self.deferred_open = None;
                self.open_file(card, path)
            }
            RepositoryAction::OpenFileFromBrowser { card, path } => {
                self.deferred_open = None;
                let path = path.as_path().to_path_buf();
                let file = self.file(&path).cloned().unwrap_or(RepositoryFile {
                    path,
                    ..RepositoryFile::default()
                });
                if file.directory {
                    return Task::none();
                }
                self.open_file_entry(card, file)
            }
            RepositoryAction::DocumentReloaded { identity, result } => {
                self.update_inner(RepositoryAction::FileLoadedAt { identity, result })
            }
            RepositoryAction::RetryDocumentWatch { .. } => {
                self.document_reload_pending = self.document_watch.is_some();
                Task::none()
            }
            RepositoryAction::DocumentChanged { card: _, watch } => {
                if self
                    .document_watch
                    .as_ref()
                    .is_some_and(|current| current.id() == watch)
                {
                    self.document_reload_pending = true;
                }
                Task::none()
            }
            RepositoryAction::FileLoadedAt {
                mut identity,
                result,
            } => {
                let result = result.map(|read| *read);
                if !self.accepts_selected(&identity) {
                    return Task::none();
                }
                self.document_reading = false;
                let watched = result.as_ref().ok().and_then(|read| read.watch_revision);
                if let (Some(revision), Some(watch)) = (watched, &self.document_watch)
                    && revision != watch.revision()
                {
                    self.document_reload_pending = true;
                    return Task::none();
                }
                // A device pane has no watch, and reads in the background
                // only to learn what a conflicting save found.
                let background = (self.document_watch.is_some() || !self.host.is_local())
                    && !matches!(self.document, DocumentState::Loading { .. });
                // A save's events are reconciled against its final disk hash.
                if background && (self.is_saving() || self.has_editor_recovery()) {
                    self.document_reload_pending = true;
                    return Task::none();
                }
                let mut device_revision = None;
                let mut local_revision = None;
                let mut editorconfig = crate::editor_indent::EditorConfig::default();
                let result = match result {
                    Ok(read) if read.worktree() == identity.worktree => {
                        local_revision = read.local_revision;
                        editorconfig = read.editorconfig;
                        let (origin, result) = read.into_parts();
                        if let crate::editor::ReadOrigin::Device { revision } = origin {
                            device_revision = revision;
                        }
                        if let crate::editor::ReadOrigin::Local(root) = origin
                            && !self.set_original_editor_root(root)
                        {
                            Err(FileIoError::Io(
                                "The file read belongs to another physical root; reopen the pane"
                                    .into(),
                            ))
                        } else {
                            result
                        }
                    }
                    Ok(_) => Err(FileIoError::Io(
                        "The file read belongs to another worktree".into(),
                    )),
                    Err(error) => Err(error),
                };
                // A refused noneditable replacement does not attest the old
                // retained buffer merely because its read succeeded.
                let attested = result.is_ok() && !self.rejects_reload_replacement(&result);
                if !matches!(
                    &result,
                    Ok(LoadedFile {
                        content: FileContent::Editable { .. },
                        ..
                    })
                ) {
                    self.file_histories.invalidate(&identity.path);
                }
                if background {
                    let comparing = self.current_disk_comparison().is_some();
                    if let DocumentState::Editable(document) = &mut self.document {
                        let unchanged = matches!(&result, Ok(LoadedFile { source, content: FileContent::Editable { content_hash, .. } })
                            if *content_hash == document.disk_hash && *source == document.source
                                && device_revision == document.device_revision);
                        if unchanged {
                            // The validated original-root read may recover a
                            // failed explicit Reload without replacing its
                            // retained buffer or clearing a newer Save error.
                            self.original_read_attested = attested;
                            document.clear_document_watch_error();
                            return Task::none();
                        }
                        // A missing or refused symlink target is classified
                        // as read-only rather than an I/O error. It still
                        // cannot replace the last readable editor buffer.
                        let unavailable = result.is_err()
                            || matches!(
                                &result,
                                Ok(LoadedFile {
                                    content: FileContent::ReadOnly(ReadOnlyReason::Symlink { .. }),
                                    ..
                                })
                            );
                        let held = document.dirty
                            || !document.device_unconfirmed.is_empty()
                            || document.durability_warning().is_some()
                            || (document.error.is_some() && !document.error_from_document_watch);
                        // Still the same file and still text, so the buffer
                        // can take the new contents as an edit of its own.
                        let in_place = matches!(&result, Ok(LoadedFile { source, content: FileContent::Editable { .. } }) if *source == document.source);
                        if in_place && !held {
                            let Ok(LoadedFile {
                                content:
                                    FileContent::Editable {
                                        text, content_hash, ..
                                    },
                                ..
                            }) = result
                            else {
                                unreachable!("an in-place reload reads editable text");
                            };
                            self.original_read_attested = attested;
                            // A change on disk is not a foreground navigation,
                            // and must not take the keyboard.
                            self.pending_editor_focus = None;
                            document.device_revision = device_revision;
                            return self.reload_in_place(identity.card, text, content_hash);
                        }
                        if unavailable || held {
                            if let Ok(LoadedFile {
                                content: FileContent::Editable { content_hash, .. },
                                ..
                            }) = &result
                                && in_place
                                && document.disk_version.as_ref().is_some_and(|version| {
                                    version.disk_hash == *content_hash
                                        && version.device_revision == device_revision
                                })
                            {
                                // Already the version the reader is deciding
                                // about.
                                return Task::none();
                            }
                            match result {
                                Ok(LoadedFile {
                                    content:
                                        FileContent::Editable {
                                            text, content_hash, ..
                                        },
                                    ..
                                }) if in_place => document.observe_disk(text, content_hash, device_revision),
                                Err(error) => document.note_document_watch_error(format!("File unavailable on disk: {error}. Your text is preserved. Reload to retry.")),
                                Ok(LoadedFile { source, content: FileContent::ReadOnly(reason @ ReadOnlyReason::Symlink { .. }) }) => document.note_document_watch_error(format!("File unavailable on disk: {} Your text is preserved. Reload to retry.", read_only_detail(&source, &reason))),
                                Ok(LoadedFile { content: FileContent::Editable { .. }, .. }) => document.note_document_watch_error("The link now points to a different file. Your edits are kept. Reload to open the file it points to now.".into()),
                                Ok(_) => document.note_document_watch_error("The file changed on disk and no longer opens as editable text. Your edits are kept. Reload to open it as it is now.".into()),
                            }
                            // An open comparison follows the file it compares
                            // against, or closes once there is none.
                            if comparing {
                                return self.compare_with_disk(identity.card);
                            }
                            self.disk_comparison = None;
                            return Task::none();
                        }
                    }
                    // A new buffer must not share revision-zero jobs or find
                    // caches with the old document, even at the same path.
                    identity = self.next_identity(identity.card, identity.path.clone());
                    self.capture_native_viewport();
                    if let Some(navigation) = self.navigation()
                        && let Some(editor) = navigation.editor
                    {
                        self.pending_editor_navigation = Some((identity.path.clone(), editor));
                    }
                    self.push_lsp_close_notification();
                    self.dismiss_editor_results();
                    self.drop_mutable_diffs();
                }
                let card = identity.card;
                // A reload of a kept buffer carries that buffer's own history.
                let opening = matches!(self.document, DocumentState::Loading { predecessor: None });
                // A Reload the buffer on screen takes as an edit: the read is
                // now the version on disk its device saves are held against.
                let kept = matches!(&self.document, DocumentState::Loading { predecessor: Some(document) }
                    if matches!(&result, Ok(LoadedFile { source, content: FileContent::Editable { .. } })
                        if *source == document.source));
                let task = self.update_inner(RepositoryAction::FileLoaded { identity, result });
                self.original_read_attested = attested;
                if attested && let DocumentState::Editable(document) = &mut self.document {
                    document.device_revision = device_revision;
                    if kept {
                        document.settle_unconfirmed(device_revision);
                    }
                    document.local_history_revision = local_revision;
                    document.set_editorconfig(editorconfig);
                    if opening
                        && let Some(retained) = self
                            .file_histories
                            .take(&document.path, &document.disk_revision())
                        && retained.line_layout == document.history_line_layout()
                    {
                        document.history = retained.history;
                        document.saved_history_revision = document.history.revision();
                        document.reload_undo = retained.reload_undo;
                    }
                }
                if background {
                    // Restoring the caret is not a foreground navigation.
                    self.pending_editor_focus = None;
                    self.refresh_find_matches();
                    Task::batch([task, self.diagram_task(card)])
                } else {
                    task
                }
            }
            RepositoryAction::FileLoaded { identity, result } => {
                if !self.accepts_selected(&identity) {
                    return Task::none();
                }
                if let Some(input) = self.reload_input.take() {
                    self.last_editor_input = input;
                }
                self.original_read_attested = false;
                if self.rejects_reload_replacement(&result) {
                    let detail = match &result {
                        Err(error) => {
                            local_file_error_detail(&identity.worktree.join(&identity.path), error)
                        }
                        Ok(LoadedFile {
                            source,
                            content: FileContent::ReadOnly(reason),
                        }) => read_only_detail(source, reason),
                        Ok(_) => "The file no longer opens as editable text.".into(),
                    };
                    let DocumentState::Loading { predecessor } = &mut self.document else {
                        unreachable!("only a retained reload rejects its replacement");
                    };
                    let mut document = predecessor
                        .take()
                        .expect("the rejected reload retains its buffer");
                    document.error = Some(format!(
                        "Reload did not replace the editor buffer; your edits were kept. {detail}"
                    ));
                    document.error_from_document_watch = false;
                    self.document = DocumentState::Editable(document);
                    // A location requested for the rejected disk read must not
                    // move the retained buffer's original caret or selection.
                    self.pending_editor_navigation = None;
                    self.pending_line = None;
                    // The accepted read can finish while another surface or
                    // dialog owns the keyboard. Let the shell restore focus
                    // only when this editor is mounted and owns input again.
                    self.pending_editor_focus = Some(identity.clone());
                    self.pending_fragment = None;
                    self.push_lsp_open(&identity.worktree);
                    self.refresh_find_matches();
                    // The kept comparison is asked for again, as on any
                    // landing.
                    return Task::batch([
                        self.restore_visible_scroll(),
                        self.ensure_current_diff(identity.card),
                    ]);
                }
                // A Reload of the buffer it kept on screen takes the file's
                // text as an edit of that buffer, as a change on disk is
                // taken: the caret, selection and view stay on their text,
                // and Undo brings the reader's own text back.
                if let DocumentState::Loading { predecessor } = &mut self.document
                    && let Some(document) = predecessor.take_if(|document| {
                        matches!(&result, Ok(LoadedFile {
                            source,
                            content: FileContent::Editable { .. },
                        }) if *source == document.source)
                    })
                {
                    let Ok(LoadedFile {
                        content:
                            FileContent::Editable {
                                text, content_hash, ..
                            },
                        ..
                    }) = result
                    else {
                        unreachable!("only an editable read of the same file reloads in place");
                    };
                    let mut document = document;
                    document.error = None;
                    document.error_from_document_watch = false;
                    // The protocol was closed for the read; it reopens on
                    // the reloaded text, so the edits themselves go unsaid.
                    drop(document.reload_from_disk(text, content_hash));
                    self.document = DocumentState::Editable(document);
                    self.pending_editor_focus = Some(identity.clone());
                    self.push_lsp_open(&identity.worktree);
                    self.dismiss_editor_results();
                    self.refresh_find_matches();
                    // The buffer already shows its place; a place asked for
                    // during the read, such as a visit from history, moves it.
                    if self.apply_pending_editor_navigation()
                        && let DocumentState::Editable(document) = &mut self.document
                    {
                        document
                            .content
                            .restore_scroll_position(self.viewports.editor);
                    }
                    let line = match self.pending_line.take() {
                        Some((path, line, column)) if path == identity.path => {
                            self.set_surface_mode(SourceSurface::Editor, MarkdownMode::Edit);
                            self.go_to_line(identity.card, line, column)
                        }
                        _ => None,
                    };
                    let fragment = self
                        .pending_fragment
                        .take()
                        .map_or_else(Task::none, |fragment| {
                            self.preview_fragment(identity.card, &fragment)
                        });
                    // The open asked Git again for the comparison it kept on
                    // screen, as the reader asked for a fresh read.
                    return Task::batch([
                        line.unwrap_or_else(Task::none),
                        self.restore_visible_scroll(),
                        self.ensure_current_diff(identity.card),
                        self.markdown_task(identity.card),
                        self.diagram_task(identity.card),
                        fragment,
                    ]);
                }
                // A kept buffer this read does not continue goes the way any
                // replaced buffer goes; nothing typed into it is waiting.
                if matches!(
                    self.document,
                    DocumentState::Loading {
                        predecessor: Some(_)
                    }
                ) {
                    self.pending_diff_source = None;
                    self.clear_find();
                    // Nor is the comparison it kept on screen this file's.
                    self.stale_diff = None;
                }
                // Captured coordinates belong to the old buffer, even when
                // both documents have revision zero. Keep an active scope so
                // Find reports its existing stale-selection refusal until the
                // user deliberately captures a range in the replacement.
                self.find_selection_revision = None;
                self.find_selection_candidate = None;
                // Fresh navigation needs the same loading-to-editor handoff
                // as a restored caret. Background reads clear this request
                // before returning to the shell; they never claim input.
                let loaded_focus = (matches!(self.document, DocumentState::Loading { .. })
                    || self.restores_editor_navigation(&identity))
                .then(|| identity.clone());
                // The file the buffer this read replaces came from, when its
                // content read as Markdown. A fresh read of the same file
                // holds on to that the way an edit would.
                let read_as_markdown = match &self.document {
                    DocumentState::Editable(document)
                    | DocumentState::Loading {
                        predecessor: Some(document),
                    } if document.markdown
                        && matches!(document.language, LanguageSource::Content { .. }) =>
                    {
                        Some(document.source.clone())
                    }
                    _ => None,
                };
                self.document = match result {
                    Ok(LoadedFile {
                        source,
                        content:
                            FileContent::Editable {
                                text,
                                content_hash,
                                markdown,
                            },
                    }) => {
                        let mut document = EditorDocument::new(
                            identity.path,
                            source,
                            text,
                            content_hash,
                            markdown,
                        );
                        if let Some(language) = self.language_choice(&document.source) {
                            document.choose_language(Some(language));
                        } else if read_as_markdown.as_ref() == Some(&document.source) {
                            document.hold_markdown();
                        }
                        DocumentState::Editable(document)
                    }
                    Ok(LoadedFile {
                        source,
                        content:
                            FileContent::Image {
                                width,
                                height,
                                file_bytes,
                                has_transparency,
                                tiles,
                            },
                    }) => {
                        let zoom = match &self.document {
                            DocumentState::Image {
                                source: existing,
                                zoom,
                                ..
                            } if existing == &source => *zoom,
                            _ => crate::editor::ImageZoom::default_for(width, height),
                        };
                        DocumentState::Image {
                            source,
                            image: crate::image_surface::TiledImage::from_tiles(
                                width,
                                height,
                                has_transparency,
                                tiles,
                            ),
                            file_bytes,
                            zoom,
                        }
                    }
                    Ok(LoadedFile {
                        source,
                        content: FileContent::Pdf { pages, page, copy },
                    }) => DocumentState::Pdf {
                        handle: iced::widget::image::Handle::from_rgba(
                            page.width,
                            page.height,
                            page.rgba,
                        ),
                        width: page.width,
                        height: page.height,
                        points_wide: page.points_wide,
                        page: page.index,
                        // A freshly opened document is drawn at the pane's
                        // width, which is the zoom the load rendered it for.
                        zoom: crate::editor::PdfZoom::default(),
                        // The tone the load baked into these pixels, not the
                        // theme as it is now: the two differ when the reader
                        // changed their shell while the document rendered.
                        tone: self.document_tone,
                        // The same absolute path the load resolved, or the
                        // copy of a device's document, because every later
                        // page is read from the file again.
                        path: copy.unwrap_or_else(|| identity.worktree.join(&source)),
                        source,
                        pages,
                        rendering: None,
                        message: None,
                        // A freshly opened document follows the theme until
                        // the reader says otherwise.
                        chosen_tone: None,
                    },
                    // The notice is about the file that was classified: for
                    // a refused link the link that failed, which in a chain
                    // is not the row, and otherwise the file the row led to.
                    Ok(LoadedFile {
                        source,
                        content: FileContent::ReadOnly(reason),
                    }) => DocumentState::ReadOnly {
                        path: source,
                        reason,
                    },
                    Err(error) => {
                        let path = identity.worktree.join(&identity.path);
                        let message = local_file_error_detail(&path, &error);
                        DocumentState::Failed { path, message }
                    }
                };
                if matches!(self.document, DocumentState::Editable(_)) {
                    self.pending_editor_focus = loaded_focus;
                    self.apply_pending_editor_navigation();
                    if let DocumentState::Editable(document) = &mut self.document {
                        document
                            .content
                            .restore_scroll_position(self.viewports.editor);
                    }
                }
                let mut line_task = Task::none();
                if let Some((path, line, column)) = self.pending_line.take()
                    && self.selected.as_ref().is_some_and(|file| file.path == path)
                    && matches!(self.document, DocumentState::Editable(_))
                {
                    // The reader asked for a line of the source, which a
                    // Markdown preview or a diff doesn't show. Nothing is
                    // mounted yet, so there is no viewport for the mode
                    // actions to capture or align: the surface is simply
                    // chosen, and the restore below shows it.
                    self.set_surface_mode(SourceSurface::Editor, MarkdownMode::Edit);
                    line_task = self
                        .go_to_line(identity.card, line, column)
                        .unwrap_or_else(Task::none);
                }
                self.refresh_find_matches();
                // A read-only or unreadable file is not a document a language
                // server can serve, and `push_lsp_open` reports nothing for
                // either of them.
                self.push_lsp_open(&identity.worktree);
                // A theme change while the document was rendering had no page
                // to re-render, so the page reconciles with the shell as it is
                // now. Nothing to reconcile renders nothing.
                let retone = self.retone_document(identity.card, &cosmic::theme::active());
                // The row may already have asked Git about itself, which for a
                // symbolic link is the link. The buffer is the target, so that
                // comparison is discarded and read again from the target.
                if self.followed_source().is_some() {
                    self.drop_mutable_diffs();
                }
                // The comparison the shown buffer reads: Diff's rows, or the
                // index baseline Edit marks the uncommitted lines against.
                let reload = self.ensure_current_diff(identity.card);
                let fragment = self
                    .pending_fragment
                    .take()
                    .map_or_else(Task::none, |fragment| {
                        self.preview_fragment(identity.card, &fragment)
                    });
                Task::batch([
                    retone,
                    self.restore_visible_scroll(),
                    reload,
                    fragment,
                    line_task,
                ])
            }
            RepositoryAction::PdfTone { card, tone } => {
                let DocumentState::Pdf {
                    page,
                    zoom,
                    chosen_tone,
                    ..
                } = &mut self.document
                else {
                    return Task::none();
                };
                *chosen_tone = Some(tone);
                let (page, zoom) = (*page, *zoom);
                self.update(RepositoryAction::PdfPage {
                    card,
                    page,
                    tone,
                    zoom,
                })
            }
            RepositoryAction::PdfZoom { card, zoom } => {
                let DocumentState::Pdf { page, tone, .. } = &self.document else {
                    return Task::none();
                };
                let (page, tone) = (*page, *tone);
                self.update(RepositoryAction::PdfPage {
                    card,
                    page,
                    tone,
                    zoom,
                })
            }
            RepositoryAction::ImageZoom { card: _, zoom } => {
                if let DocumentState::Image { zoom: current, .. } = &mut self.document {
                    *current = zoom;
                }
                Task::none()
            }
            RepositoryAction::PdfPage {
                card,
                page,
                tone,
                zoom,
            } => {
                let DocumentState::Pdf {
                    path,
                    pages,
                    page: current,
                    tone: current_tone,
                    zoom: current_zoom,
                    rendering,
                    message,
                    ..
                } = &mut self.document
                else {
                    return Task::none();
                };
                if page >= *pages {
                    return Task::none();
                }
                let wanted = PdfView { page, tone, zoom };
                // What is drawn right now, which is what the display fields
                // hold whenever no render is in flight.
                let drawn = PdfView {
                    page: *current,
                    tone: *current_tone,
                    zoom: *current_zoom,
                };
                if wanted == drawn && rendering.is_none() {
                    return Task::none();
                }
                // The page, tone and zoom move now so the controls reflect
                // where the reader is going, while the image keeps showing the
                // page they can still read until its replacement arrives.
                *current = page;
                *current_tone = tone;
                *current_zoom = zoom;
                *message = None;
                if let Some(active) = rendering {
                    // A render is already running. Starting a second one would
                    // reparse the document and rasterize a page nobody will
                    // see, so this turn waits, and replaces whichever turn was
                    // waiting before it. Asking again for what is already
                    // being rendered queues nothing.
                    active.pending = (active.requested != wanted).then_some(wanted);
                    return Task::none();
                }
                self.pdf_request = self.pdf_request.wrapping_add(1);
                let request = self.pdf_request;
                let path = path.clone();
                *rendering = Some(PdfRender {
                    request,
                    requested: wanted,
                    drawn,
                    pending: None,
                });
                pdf_page_task(card, path, wanted, request)
            }
            RepositoryAction::PdfPageRendered {
                card,
                request,
                result,
            } => {
                // Read before the document is borrowed, because the intent
                // lives beside it rather than in it.
                let intended = self.document_tone;
                let DocumentState::Pdf {
                    source: _,
                    path,
                    pages,
                    page,
                    tone,
                    zoom,
                    handle,
                    width,
                    height,
                    points_wide,
                    rendering,
                    message,
                    chosen_tone,
                } = &mut self.document
                else {
                    return Task::none();
                };
                // One fence: a page the reader has already turned away from
                // must not replace the one they are looking at now.
                let Some(active) = rendering.take_if(|active| active.request == request) else {
                    return Task::none();
                };
                // What the next render, if the reader queued one, will have to
                // put back should it fail.
                let drawn = match result {
                    Ok(rendered) => {
                        // The child re-read the file, so its page count is
                        // newer than the one the open reported and the counter
                        // follows it rather than a count from before.
                        *pages = rendered.pages;
                        let raster = rendered.page;
                        *width = raster.width;
                        *height = raster.height;
                        // A page's printed width can differ from the last
                        // one's, because a document may mix page sizes, and
                        // every zoom step is a fraction of it.
                        *points_wide = raster.points_wide;
                        *handle = iced::widget::image::Handle::from_rgba(
                            raster.width,
                            raster.height,
                            raster.rgba,
                        );
                        PdfView {
                            // The index the child rendered, not the one it was
                            // asked for, because the drawn page is what the
                            // counter has to name.
                            page: raster.index,
                            ..active.requested
                        }
                    }
                    Err(reason) => {
                        // The previously rendered page stays on screen, so
                        // everything that describes it goes back too: a
                        // counter, a tooltip, a tone toggle or a zoom control
                        // naming a page nobody drew would also make the next
                        // turn skip one. The message is only worth showing
                        // while the reader is still on the page it is about; a
                        // turn they have already made replaces it.
                        if active.pending.is_none() {
                            *message = Some(reason);
                        }
                        active.drawn
                    }
                };
                // A theme change and the raster it invalidates do not arrive
                // in a defined order, so a page can land rendered for the
                // theme that was on its way out. Comparing what was drawn
                // against the tone the application last asked for converges
                // without assuming either order, and without consulting a
                // global whose own update is a separate command.
                let pending = active.pending.or_else(|| {
                    (chosen_tone.is_none() && drawn.tone != intended).then_some(PdfView {
                        tone: intended,
                        ..drawn
                    })
                });
                let Some(next) = pending else {
                    (*page, *tone, *zoom) = (drawn.page, drawn.tone, drawn.zoom);
                    return Task::none();
                };
                self.pdf_request = self.pdf_request.wrapping_add(1);
                let request = self.pdf_request;
                let path = path.clone();
                *rendering = Some(PdfRender {
                    request,
                    requested: next,
                    drawn,
                    pending: None,
                });
                pdf_page_task(card, path, next, request)
            }
            RepositoryAction::DiffLoaded {
                identity,
                basis,
                request,
                content,
            } => {
                let content = *content;
                // Three independent fences: the generation and path in the
                // identity, the per-basis slot the result is keyed by, and the
                // request counter within that slot. A result for a basis the
                // user has left lands in its own slot and is displayed by
                // nothing; a superseded result for the same basis is dropped.
                let current_request = matches!(
                    self.diff_state(&basis),
                    Some(DiffState::Loading { request: active, .. }) if *active == request
                );
                if self.accepts_selected(&identity) && current_request {
                    let current = basis == self.diff_basis;
                    self.set_diff_state(basis, DiffState::ready(content));
                    if current {
                        self.diff_change =
                            self.diff_change.min(self.change_count().saturating_sub(1));
                        // Edit reads the comparison only for its markers, so
                        // its buffer and scroll stay where the reader has them.
                        if self.source_surface == SourceSurface::Diff {
                            self.restore_native_viewport();
                            return self.restore_visible_scroll();
                        }
                    }
                }
                Task::none()
            }
            RepositoryAction::EditorAction { card, action } => {
                // While a Reload reads the file, the buffer it keeps on screen
                // still scrolls and takes the caret and selection, which the
                // read then carries through as it lands as an edit. It takes
                // no typing meanwhile, and says so on screen.
                if let DocumentState::Loading {
                    predecessor: Some(document),
                } = &mut self.document
                {
                    if self.source_surface != SourceSurface::Editor
                        || self.markdown_mode == MarkdownMode::Preview
                    {
                        return Task::none();
                    }
                    // The text is about to change under any edit, so the
                    // buffer reads as read-only until the read lands.
                    if matches!(action, text_editor::Action::Edit(_)) {
                        return Task::none();
                    }
                    let moved = !matches!(action, text_editor::Action::Scroll { .. });
                    let cleared = matches!(action, text_editor::Action::ClearSelection);
                    let _ = document.apply(action);
                    if moved {
                        if !cleared {
                            // The read restores the input it began with;
                            // the reader has since come back to the buffer.
                            self.last_editor_input = EditorInput::Source;
                            self.reload_input = Some(EditorInput::Source);
                        }
                        self.dismiss_editor_results();
                        if self.find_open {
                            self.find_selection_candidate = self.current_selection_scope();
                        }
                    }
                    return Task::none();
                }
                // No buffer is mounted outside Edit, so an action arriving
                // from any other surface is a stale message about a surface
                // that has already been replaced.
                if !self.editable_surface_visible() {
                    return Task::none();
                }
                if !matches!(
                    action,
                    text_editor::Action::Scroll { .. } | text_editor::Action::ClearSelection
                ) {
                    self.last_editor_input = EditorInput::Source;
                }
                if !matches!(action, text_editor::Action::Scroll { .. }) {
                    self.dismiss_editor_results();
                }
                let moved = !matches!(
                    action,
                    text_editor::Action::Edit(_) | text_editor::Action::Scroll { .. }
                );
                let applied = match &mut self.document {
                    DocumentState::Editable(document) => document.apply(action),
                    _ => Applied::Unchanged,
                };
                // A caret movement is not a document change, and neither is
                // an edit that found nothing to change. Bumping the version
                // for one would leave every request the user makes next
                // quoting a version the server has never been sent.
                match applied {
                    Applied::Changed(edit) => {
                        self.push_lsp_change(edit);
                        self.markdown_task(card)
                    }
                    Applied::Unchanged => {
                        if self.find_open && moved {
                            self.find_selection_candidate = self.current_selection_scope();
                        }
                        Task::none()
                    }
                }
            }
            RepositoryAction::Language { card, action } => {
                let diagnostic = matches!(action, EditorLspAction::Diagnostic(_));
                match action {
                    EditorLspAction::Next(forward) if !self.language.completions.is_empty() => {
                        let count = self.language.completions.len();
                        self.language.selected = if forward {
                            (self.language.selected + 1) % count
                        } else {
                            (self.language.selected + count - 1) % count
                        };
                    }
                    EditorLspAction::Diagnostic(forward) => self.navigate_diagnostic(forward),
                    EditorLspAction::Dismiss => self.dismiss_editor_results(),
                    _ => {}
                }
                if diagnostic {
                    self.focus_editor(card)
                } else {
                    Task::none()
                }
            }
            RepositoryAction::Save { card, overwrite } => self.request_save(card, overwrite),
            RepositoryAction::ReadingDue { identity } => {
                if self.accepts_selected(&identity) && self.retains_reload_buffer() {
                    self.reading_shown = true;
                }
                Task::none()
            }
            RepositoryAction::AutoSaveDue {
                identity,
                revision,
                ticket,
            } => {
                if ticket != self.next_auto_save_ticket
                    || !self.accepts_selected(&identity)
                    || self.auto_save_pending != Some((identity.generation, revision))
                    || self.auto_save_revision() != Some(revision)
                {
                    return Task::none();
                }
                self.auto_save_pending = None;
                self.request_save_inner(identity.card, false)
            }
            RepositoryAction::RetainedSaveFinished {
                identity,
                ticket,
                revision,
                saved_text,
                result,
            } => {
                let cleanup = result
                    .as_ref()
                    .ok()
                    .and_then(|outcome| outcome.recovery_authority())
                    .cloned();
                let owns_snapshot = matches!(&self.document, DocumentState::Editable(document)
                    if document.active_save.as_ref().is_some_and(|active| active.id == ticket && active.identity == identity && active.revision == revision && active.snapshot == saved_text));
                if owns_snapshot
                    && let Ok(outcome) = &result
                    && matches!(outcome.outcome(), SaveOutcome::Saved { .. })
                    && let DocumentState::Editable(document) = &mut self.document
                {
                    document.local_history_revision = outcome.published_revision;
                }
                let result = result
                    .map(|outcome| outcome.into_parts().0)
                    .map_err(|error| FileIoError::Io(error.to_string()));
                let task = self.update_inner(RepositoryAction::SaveFinished {
                    identity,
                    ticket,
                    revision,
                    saved_text,
                    result,
                });
                if owns_snapshot && let DocumentState::Editable(document) = &mut self.document {
                    document.cleanup_recovery = cleanup;
                }
                task
            }
            RepositoryAction::DeviceSaveFinished {
                identity,
                ticket,
                revision,
                saved_text,
                result,
                device_revision,
                earlier,
            } => {
                if let DocumentState::Editable(document) = &mut self.document
                    && document.active_save.as_ref().is_some_and(|active| {
                        active.id == ticket
                            && active.identity == identity
                            && active.revision == revision
                            && active.snapshot == saved_text
                    })
                {
                    match earlier {
                        EarlierSaves::Pending => {}
                        EarlierSaves::Settled { current } => document.settle_unconfirmed(current),
                        // Those held to versions the file has left can't
                        // land, but their texts still name versions this
                        // buffer wrote, until it reads or saves a newer one.
                        EarlierSaves::Joined { held_to } => {
                            let save = (held_to, blake3::hash(saved_text.as_bytes()));
                            if !document.device_unconfirmed.contains(&save) {
                                document.device_unconfirmed.push(save);
                            }
                        }
                    }
                    if matches!(result, Ok(SaveOutcome::Saved { .. })) {
                        document.device_revision = device_revision;
                    }
                }
                self.update_inner(RepositoryAction::SaveFinished {
                    identity,
                    ticket,
                    revision,
                    saved_text,
                    result,
                })
            }
            RepositoryAction::SaveFinished {
                identity,
                ticket,
                revision,
                saved_text,
                result,
            } => {
                let active_matches = matches!(
                    &self.document,
                    DocumentState::Editable(document)
                        if document.active_save.as_ref().is_some_and(|active| {
                            active.id == ticket
                                && active.identity == identity
                                && active.revision == revision
                                && active.snapshot == saved_text
                        })
                );
                if !active_matches {
                    if let DocumentState::Editable(document) = &mut self.document
                        && document.active_save.is_some()
                    {
                        document.active_save = None;
                        document.dirty = true;
                        document.conflict = true;
                        document.error = Some(
                            "The save result did not match the active document snapshot; the disk state is unknown. Reload or overwrite before leaving."
                                .into(),
                        );
                        document.error_from_document_watch = false;
                    }
                    return Task::none();
                }
                let mut saved = false;
                if let DocumentState::Editable(document) = &mut self.document {
                    let ticket = document.active_save.take().expect("matched save ticket");
                    document.error_from_document_watch = false;
                    match result {
                        Ok(SaveOutcome::Saved {
                            content_hash,
                            durability,
                        }) => {
                            document.saved_text = saved_text;
                            document.disk_hash = content_hash;
                            document.saved_history_revision = ticket.history_revision;
                            document.saved_snapshot = ticket.snapshot_source;
                            document.refresh_dirty();
                            let undone = document
                                .disk_version
                                .as_ref()
                                .is_some_and(|version| version.undone);
                            // The buffer now is the file, whichever version
                            // was waiting to be chosen.
                            document.resolve_disk_state();
                            self.disk_comparison = None;
                            if undone && document.dirty {
                                // Undone past this save while it was written:
                                // the buffer is still text the reader took
                                // back from the file, and must not be saved
                                // over it unasked.
                                document.conflict = true;
                                document.disk_version = Some(DiskVersion {
                                    text: document.saved_text.clone(),
                                    disk_hash: content_hash,
                                    device_revision: document.device_revision,
                                    undone: true,
                                });
                            }
                            document.durability_warning = match durability {
                                SaveDurability::Durable => None,
                                SaveDurability::Unconfirmed { error } => Some(format!(
                                    "The file was replaced on disk, but its durability could not be confirmed: {error}. Reload from disk or retry the save before leaving."
                                )),
                            };
                            saved = true;
                        }
                        Ok(SaveOutcome::Conflict { .. }) => {
                            document.conflict = true;
                            document.error = Some(
                                if self.host.is_local() {
                                    SAVE_CONFLICT
                                } else {
                                    DEVICE_SAVE_CONFLICT
                                }
                                .into(),
                            );
                            // Read the newer file, so the reader can compare
                            // it or keep their edits over it.
                            self.document_reload_pending =
                                self.document_watch.is_some() || !self.host.is_local();
                        }
                        Err(error) => {
                            let error = error.to_string();
                            document.error = Some(
                                document
                                    .durability_warning
                                    .as_ref()
                                    .map_or(error.clone(), |warning| format!("{error} {warning}")),
                            );
                        }
                    }
                }
                if self.save_error().is_some() {
                    self.set_surface_mode(SourceSurface::Editor, MarkdownMode::Edit);
                }
                if saved {
                    // Only here: not when the write was submitted, not on a
                    // conflict, and not on a failure — in none of those does
                    // the file on disk match this buffer.
                    self.push_lsp_save();
                    if self.mutation_refresh_pending || self.saves_elsewhere() {
                        // Status may have been read before this save reached
                        // disk. Supersede that read rather than let it erase the
                        // newly saved worktree change. A save through a
                        // symbolic link changed a different row from the
                        // selected one, and only Git knows which state that
                        // row is in now.
                        return self.refresh_after_mutation(identity.card);
                    }
                    let Some(selected) = self.selected.as_mut() else {
                        return Task::none();
                    };
                    selected.status = Some(status_with_unstaged_change(
                        selected.status.as_deref(),
                        selected.unstaged,
                    ));
                    selected.unstaged = true;
                    if !selected.has_basis(&self.diff_basis) && self.basis_resolution.is_none() {
                        self.diff_basis = DiffBasis::IndexToWorktree;
                    }
                    // A save changes the worktree, not its index baseline.
                    // Keep a live comparison and recompute from the buffer;
                    // a disk comparison is read again for whichever surface
                    // shows it, Edit's markers included.
                    if !self.editable_working_diff() {
                        self.diffs
                            .retain(|(basis, _)| *basis != DiffBasis::IndexToWorktree);
                    }
                    self.ensure_current_diff(identity.card)
                } else {
                    Task::none()
                }
            }
            RepositoryAction::Reload { card } => {
                if self.is_saving()
                    || matches!(
                        &self.document,
                        DocumentState::Loading {
                            predecessor: Some(_)
                        }
                    )
                {
                    return Task::none();
                }
                // The newer file is already read: taking it is an edit the
                // reader can undo to get their own text back.
                if !self.has_editor_recovery()
                    && let DocumentState::Editable(document) = &mut self.document
                    && let Some(DiskVersion {
                        text,
                        disk_hash,
                        device_revision,
                        ..
                    }) = document.disk_version.take()
                {
                    document.device_revision = device_revision;
                    document.settle_unconfirmed(device_revision);
                    let reload = self.reload_in_place(card, text, disk_hash);
                    // Find keeps the keyboard while it is open.
                    if self.search_mode {
                        return reload;
                    }
                    return Task::batch([reload, self.focus_editor(card)]);
                }
                let Some(path) = self.selected.as_ref().map(|file| file.path.clone()) else {
                    return Task::none();
                };
                self.open_file(card, path)
            }
            RepositoryAction::KeepBufferVersion { card } => {
                if self.is_saving() || self.has_editor_recovery() {
                    return Task::none();
                }
                let DocumentState::Editable(document) = &mut self.document else {
                    return Task::none();
                };
                if !document.keep_buffer() {
                    return Task::none();
                }
                self.disk_comparison = None;
                // Autosave, when on, writes the buffer from here; the shell
                // asks for it after every action.
                if self.search_mode {
                    return Task::none();
                }
                self.focus_editor(card)
            }
            RepositoryAction::CompareWithDisk { card } => {
                if self.current_disk_comparison().is_some() {
                    self.disk_comparison = None;
                    if self.search_mode {
                        return Task::none();
                    }
                    return self.focus_editor(card);
                }
                self.compare_with_disk(card)
            }
            RepositoryAction::DiskComparisonLoaded {
                identity,
                revision,
                disk_hash,
                result,
            } => {
                let row_height = self.diff_typography().line_height;
                let accepted = self.accepts_selected(&identity);
                let Some(comparison) = &mut self.disk_comparison else {
                    return Task::none();
                };
                if comparison.revision != revision || comparison.disk_hash != disk_hash || !accepted
                {
                    return Task::none();
                }
                comparison.state = DiffState::ready(match result {
                    Ok(Some(model)) => RenderedDiff::Text {
                        model: *model,
                        old_label: "On disk".into(),
                        new_label: "Your text".into(),
                    },
                    Ok(None) => return Task::none(),
                    Err(error) => RenderedDiff::Error(error),
                });
                if let DiffState::Ready(RenderedDiff::Text { model, .. }, layout) =
                    &mut comparison.state
                {
                    // The reader is deciding about every difference, so none
                    // is folded away.
                    layout.set_folding(model, false);
                    layout.set_row_height(row_height);
                }
                if comparison.viewport.offset > 0.0 || comparison.horizontal > 0.0 {
                    return iced::widget::scrollable::scroll_to(
                        comparison.scroll_id.clone(),
                        iced::widget::scrollable::AbsoluteOffset {
                            x: Some(comparison.horizontal),
                            y: Some(comparison.viewport.offset),
                        },
                    );
                }
                Task::none()
            }
            RepositoryAction::DiskComparisonViewport {
                offset,
                height,
                horizontal,
                ..
            } => {
                if let Some(comparison) = &mut self.disk_comparison {
                    comparison.viewport = ListViewport { offset, height };
                    comparison.horizontal = horizontal;
                    comparison.scroll_seen.set(None);
                }
                Task::none()
            }
            RepositoryAction::DiscardEdits { card } => {
                if !self.can_discard_edits() {
                    return Task::none();
                }
                let DocumentState::Editable(document) = &mut self.document else {
                    return Task::none();
                };
                // The file already holds a newer version than the one the
                // edits started from: discarding them means taking that, not
                // going back to text that is no longer on disk.
                if document.disk_version.is_some() {
                    return self.update_inner(RepositoryAction::Reload { card });
                }
                // `discard_edits` changes the buffer without going through
                // an editor action, so nothing else here would notice that
                // the server's copy just became wrong.
                let edits = document.discard_edits();
                self.push_lsp_edits(edits);
                // Find keeps the keyboard while it is open.
                if self.search_mode {
                    return self.markdown_task(card);
                }
                // The toolbar button took the keyboard; give it back so the
                // Ctrl+Z its tooltip promises reaches the buffer.
                Task::batch([self.markdown_task(card), self.focus_editor(card)])
            }
            RepositoryAction::Undo { card } => self.step_history(card, false),
            RepositoryAction::Redo { card } => self.step_history(card, true),
            RepositoryAction::BackToFiles { card } => {
                if self.descriptor.selected_file.is_some() || self.blocks_navigation() {
                    return Task::none();
                }
                self.retain_viewports();
                self.preview_scroll_seen.set(None);
                self.diff_scroll_seen.set(None);
                self.retain_current_file_history();
                self.push_lsp_close();
                self.selected = None;
                self.committed_selection = None;
                self.document = DocumentState::None;
                self.document_watch = None;
                self.document_reading = false;
                self.document_reload_pending = false;
                self.diffs.clear();
                self.basis_resolution = None;
                self.source_surface = SourceSurface::Editor;
                self.initial_load(card)
            }
            RepositoryAction::ApplySourceSurface { card, diff } => {
                let surface = if diff {
                    SourceSurface::Diff
                } else {
                    SourceSurface::Editor
                };
                if self.is_saving()
                    || self.selected.is_none()
                    || (surface == SourceSurface::Diff && !self.can_show_diff())
                {
                    return Task::none();
                }
                self.capture_native_viewport();
                if surface == SourceSurface::Editor {
                    self.align_editor_to_diff();
                } else {
                    self.align_diff_to_editor();
                }
                self.set_source_surface(surface);
                self.restore_native_viewport();
                Task::batch([
                    self.ensure_current_diff(card),
                    self.trigger_diff_surface_working_diff(card),
                    self.restore_visible_scroll(),
                ])
            }
            RepositoryAction::ApplyMarkdownMode { card, preview } => {
                if !self.can_apply_markdown_mode(preview) {
                    return Task::none();
                }
                self.capture_native_viewport();
                // Preview has its own retained viewport. Only an explicit
                // return to Edit follows the source line currently in Diff.
                if !preview {
                    self.align_editor_to_diff();
                }
                let next_mode = if preview {
                    MarkdownMode::Preview
                } else {
                    MarkdownMode::Edit
                };
                self.set_surface_mode(SourceSurface::Editor, next_mode);
                if preview && let DocumentState::Editable(document) = &mut self.document {
                    // The only reader of the parsed items is about to be
                    // mounted, so this is the deadline the debounce was
                    // deferring to — and the one tick a shell may have
                    // filtered away while a modal was open.
                    document.sync_markdown(self.syntax_theme);
                }
                if self.find_open {
                    if preview {
                        // Find stays open over the preview, on its matches,
                        // from where the restored viewport shows.
                        self.preview_find_reveal = preview_find::Reveal::FromView;
                    } else {
                        // Back in the buffer, Find picks up from the caret,
                        // also once a long file's search finishes.
                        self.select_find_from_caret();
                    }
                }
                self.restore_native_viewport();
                // The toolbar button that chose Preview keeps the keyboard
                // otherwise, and Page Down would scroll nothing.
                let focus = if preview {
                    self.focus_content(card)
                } else {
                    Task::none()
                };
                Task::batch([
                    self.ensure_current_diff(card),
                    self.restore_visible_scroll(),
                    self.diagram_task(card),
                    focus,
                ])
            }
            RepositoryAction::DiagramsRendered {
                identity,
                revision,
                tone_generation,
                result,
            } => {
                if !self.accepts_selected(&identity) {
                    return Task::none();
                }
                let DocumentState::Editable(document) = &mut self.document else {
                    return Task::none();
                };
                if document.diagram_pending != Some(revision)
                    || document.diagram_tone_generation != tone_generation
                {
                    return Task::none();
                }
                document.diagram_pending = None;
                document.diagram_cancel = None;
                if document.revision == revision {
                    document.diagrams.extend(result);
                    self.diagram_task(identity.card)
                } else {
                    // A superseded worker never bypasses the typing debounce.
                    self.markdown_task(identity.card)
                }
            }
            RepositoryAction::MarkdownDue { card, ticket } => self.finish_markdown(card, ticket),
            RepositoryAction::ChooseLanguage { card, language } => {
                let DocumentState::Editable(document) = &mut self.document else {
                    return Task::none();
                };
                if !document.choose_language(language) {
                    return Task::none();
                }
                let key = self.descriptor.worktree.join(&document.source);
                match language {
                    Some(language) => {
                        self.language_choices.insert(key, language);
                    }
                    None => {
                        self.language_choices.remove(&key);
                    }
                }
                if self.markdown_mode != MarkdownMode::Preview {
                    return Task::none();
                }
                document.sync_markdown(self.syntax_theme);
                self.diagram_task(card)
            }
            RepositoryAction::ApplyDiffMode { split, .. } => {
                if !self.can_change_diff_layout() {
                    return Task::none();
                }
                let mode = if split {
                    DiffMode::Split
                } else {
                    DiffMode::Inline
                };
                if mode == self.diff_mode {
                    return Task::none();
                }
                self.capture_native_viewport();
                self.capture_diff_viewport();
                let mut previous = self.current_diff_viewport();
                // On the first visit to the other layout, keep the same line
                // on screen: the layouts number their rows differently.
                // Subsequent visits restore that layout independently.
                if let Some(model) = self.diff_model()
                    && let Some(diff_layout::Anchor::Row { row, fraction }) = previous.row
                {
                    previous.row = Some(diff_layout::Anchor::Row {
                        row: corresponding_row((model, self.diff_mode), row, (model, mode)),
                        fraction,
                    });
                }
                self.diff_mode = mode;
                let anchor = self.viewports.diff[self.diff_mode_index()].unwrap_or(previous);
                self.apply_diff_viewport(anchor);
                self.restore_native_viewport();
                self.diff_change = self.diff_change.min(self.change_count().saturating_sub(1));
                self.restore_visible_scroll()
            }
            RepositoryAction::OpenWorkingDiff { card, file, basis } => {
                if self.blocks_navigation()
                    || file.directory
                    || self.directory_only
                    || !matches!(basis, DiffBasis::HeadToIndex | DiffBasis::IndexToWorktree)
                    || RepoPath::parse(&file.path).is_err()
                {
                    return Task::none();
                }
                let task = self.open_file_entry(card, file);
                self.set_source_surface(SourceSurface::Diff);
                self.diff_basis = basis;
                Task::batch([
                    task,
                    self.ensure_current_diff(card),
                    self.trigger_diff_surface_working_diff(card),
                ])
            }
            RepositoryAction::OpenCommittedFile {
                card,
                path,
                old_path,
                basis,
            } => self.open_committed_file(card, path, old_path, basis),
            RepositoryAction::SelectBranchBase { card, base_ref } => {
                let offered = matches!(&self.basis_resolution,
                    Some(BasisResolution::NeedsBase(candidates)) if candidates.contains(&base_ref));
                if !offered || self.is_saving() {
                    return Task::none();
                }
                let Some(selected) = &self.selected else {
                    return Task::none();
                };
                let identity = self.current_identity(card, selected.path.clone());
                self.basis_resolution = Some(BasisResolution::Resolving(CommittedChoice::Branch));
                let host = self.host.clone();
                cosmic::task::future(async move {
                    let worktree = identity.worktree.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        host.resolved_branch_basis(&worktree, base_ref)
                    })
                    .await
                    .map_err(|error| format!("basis worker failed: {error}"))
                    .and_then(|result| result);
                    RepositoryAction::DiffBasisResolved {
                        identity,
                        choice: CommittedChoice::Branch,
                        result,
                    }
                })
            }
            RepositoryAction::SelectCommittedBasis { card, choice } => {
                if !self.can_select_committed_basis(choice) {
                    return Task::none();
                }
                let Some(selected) = self.selected.as_ref() else {
                    return Task::none();
                };
                let identity = self.current_identity(card, selected.path.clone());
                if self.is_saving() {
                    return Task::none();
                }
                self.capture_native_viewport();
                self.set_source_surface(SourceSurface::Diff);
                self.basis_resolution = Some(BasisResolution::Resolving(choice));
                self.diffs
                    .retain(|(_, state)| !matches!(state, DiffState::Loading { .. }));
                basis_task(self.host.clone(), identity, choice)
            }
            RepositoryAction::DiffBasisResolved {
                identity,
                choice,
                result,
            } => {
                // A resolution nobody is waiting for must not install a basis:
                // the selection, or the choice, has moved on since it started.
                if !self.accepts_selected(&identity)
                    || self.basis_resolution != Some(BasisResolution::Resolving(choice))
                {
                    return Task::none();
                }
                match result {
                    Ok(ResolvedBasis::Ready(basis)) => {
                        self.basis_resolution = None;
                        return cosmic::task::message(RepositoryAction::ApplyDiffBasis {
                            card: identity.card,
                            basis,
                        });
                    }
                    Ok(ResolvedBasis::NeedsBase { candidates }) => {
                        self.basis_resolution = Some(BasisResolution::NeedsBase(candidates));
                    }
                    Ok(ResolvedBasis::NoCommit) => {
                        self.basis_resolution = Some(BasisResolution::NoCommits);
                    }
                    Err(error) => {
                        self.basis_resolution = Some(BasisResolution::Unavailable(error));
                    }
                }
                Task::none()
            }
            RepositoryAction::DiffBasisRefreshed {
                identity,
                previous,
                result,
            } => {
                // A comparison that cannot be named for this `HEAD` is
                // remembered, so the next read does not ask again until
                // `HEAD` moves; one waiting only on the reader, who moved on
                // or started a save meanwhile, is forgotten so the next read
                // tries again.
                let unnamed = match &result {
                    Ok(ResolvedBasis::Ready(basis)) => !matches!(
                        self.diff_basis_refusal(basis),
                        None | Some(DiffBasisRefusal::Saving)
                    ),
                    _ => true,
                };
                if self
                    .head_refresh
                    .as_ref()
                    .is_some_and(|attempt| attempt.basis == previous)
                {
                    if unnamed {
                        if let Some(attempt) = &mut self.head_refresh {
                            attempt.running = false;
                        }
                    } else {
                        self.head_refresh = None;
                    }
                }
                // Only a comparison still on its old `HEAD`, with no choice
                // in progress, is replaced; anything else has moved on.
                if !self.accepts_selected(&identity)
                    || self.diff_basis != previous
                    || self.basis_resolution.is_some()
                {
                    return Task::none();
                }
                let Ok(ResolvedBasis::Ready(basis)) = result else {
                    // The old comparison stays readable; choosing again
                    // reports what went wrong.
                    return Task::none();
                };
                if basis == previous || !self.can_select_diff_basis(&basis) {
                    return Task::none();
                }
                self.capture_native_viewport();
                // The comparison it replaces names commits that no longer
                // describe the branch.
                self.diffs.retain(|(candidate, _)| *candidate != previous);
                self.diff_basis = basis;
                let load = self.ensure_current_diff(identity.card);
                self.restore_native_viewport();
                load
            }
            RepositoryAction::ApplyDiffBasis { card, basis } => {
                if !self.can_select_diff_basis(&basis) {
                    return Task::none();
                }
                self.capture_native_viewport();
                self.basis_resolution = None;
                self.set_source_surface(SourceSurface::Diff);
                self.diff_basis = basis;
                self.reset_diff_viewports();
                let load = self.ensure_current_diff(card);
                let working = self.trigger_diff_surface_working_diff(card);
                self.restore_native_viewport();
                Task::batch([load, working, self.restore_visible_scroll()])
            }
            RepositoryAction::RetryDiff { card } => {
                if !self.can_retry_diff() {
                    return Task::none();
                }
                if self.editable_working_diff() && self.working_diff.error.is_some() {
                    self.working_diff.applied = None;
                    self.working_diff.gutter_applied = None;
                    self.working_diff.error = None;
                    return self.working_diff_task(card);
                }
                let Some(selected) = self.selected.as_ref() else {
                    return Task::none();
                };
                let Some(subject) = self.subject_file() else {
                    return Task::none();
                };
                if !self.file_has_basis(&subject, &self.diff_basis) {
                    return Task::none();
                }
                let previous_path = self.comparison_old_path();
                let identity = self.current_identity(card, selected.path.clone());
                let basis = self.diff_basis.clone();
                self.request_diff(identity, basis, previous_path)
            }
            RepositoryAction::Review { .. } => Task::none(),
            RepositoryAction::ReviewLine {
                identity,
                basis,
                action,
                extend,
            } => {
                let mut action = *action;
                if !self.accepts_selected(&identity) || self.diff_basis != basis {
                    return Task::none();
                }
                if let Some(anchor) = review_begin_anchor(&mut action) {
                    if extend
                        && let Some((previous_identity, previous_basis, previous)) =
                            &self.review_line_anchor
                        && previous_identity == &identity
                        && previous_basis == &basis
                        && previous.path == anchor.path
                        && previous.side == anchor.side
                    {
                        let origin = previous.start_line;
                        anchor.start_line = origin.min(anchor.line);
                        anchor.line = origin.max(anchor.line);
                    } else {
                        self.review_line_anchor = Some((identity.clone(), basis, anchor.clone()));
                    }
                }
                Task::done(RepositoryAction::Review {
                    card: identity.card,
                    action,
                })
            }
            RepositoryAction::DiffAnnotations {
                identity,
                basis,
                mode,
                layout_revision,
                leading,
                rows,
                ..
            } => {
                if !self.accepts_selected(&identity)
                    || self.diff_basis != basis
                    || self.diff_mode != mode
                    || self.diff_layout_revision != layout_revision
                {
                    return Task::none();
                }
                self.set_diff_annotation_heights(mode, leading, &rows)
            }
            RepositoryAction::DiffViewport {
                offset,
                height,
                horizontal,
                user_initiated,
                ..
            } => {
                if user_initiated {
                    self.pending_diff_anchor = None;
                    self.pending_diff_source = None;
                }
                self.diff_viewport = ListViewport { offset, height };
                self.diff_horizontal = horizontal;
                self.diff_scroll_seen.set(None);
                if user_initiated
                    && let (Some(model), Some(layout)) = (self.diff_model(), self.diff_layout())
                {
                    let rows = layout.rows(self.diff_mode);
                    self.diff_change = model
                        .change_starts(self.diff_mode)
                        .partition_point(|row| {
                            rows.offset(layout.folded(self.diff_mode).display(*row)) <= offset + 0.5
                        })
                        .saturating_sub(1);
                }
                Task::none()
            }
            RepositoryAction::PreviousChange { .. } => {
                self.pending_diff_source = None;
                if !self.can_navigate_diff() {
                    return Task::none();
                }
                if !self.navigate_change(false) {
                    return Task::none();
                }
                self.realize_current_change();
                self.scroll_to_change()
            }
            RepositoryAction::NextChange { .. } => {
                self.pending_diff_source = None;
                if !self.can_navigate_diff() {
                    return Task::none();
                }
                if !self.navigate_change(true) {
                    return Task::none();
                }
                self.realize_current_change();
                self.scroll_to_change()
            }
            RepositoryAction::RevealDiffTop { card } => {
                if self.is_saving() || self.selected.is_none() || !self.can_show_diff() {
                    return Task::none();
                }
                // File discussions exist only above a diff, so a reader in
                // the source view is taken to it.
                let surface = if self.source_surface == SourceSurface::Diff {
                    Task::none()
                } else {
                    self.capture_native_viewport();
                    self.set_source_surface(SourceSurface::Diff);
                    self.restore_native_viewport();
                    Task::batch([
                        self.ensure_current_diff(card),
                        self.trigger_diff_surface_working_diff(card),
                    ])
                };
                // The block being revealed is usually not measured yet. An
                // anchor at the top of the leading block holds the viewport
                // there when its height arrives, rather than preserving the
                // first code row and scrolling the new block out of view.
                self.apply_diff_viewport(DiffViewportAnchor {
                    offset: 0.0,
                    row: Some(diff_layout::Anchor::Leading(0.0)),
                    first_change: false,
                    horizontal: self.live_diff_horizontal(),
                    change: self.diff_change,
                });
                self.capture_diff_viewport();
                Task::batch([surface, self.restore_visible_scroll()])
            }
            RepositoryAction::ExpandDiffFold {
                identity,
                basis,
                mode,
                fold,
                run,
                expansion,
            } => {
                if !self.accepts_selected(&identity)
                    || self.diff_basis != basis
                    || !self.can_change_diff_layout()
                    || self
                        .diff_model()
                        .is_none_or(|model| model.unchanged_runs(mode).get(fold) != Some(&run))
                {
                    return Task::none();
                }
                self.expand_diff_fold(fold, expansion)
            }
            RepositoryAction::CopyDiagnostic { diagnostic, .. } => {
                iced::clipboard::write(diagnostic.copy_text())
            }
            RepositoryAction::MarkdownLink { .. } | RepositoryAction::OpenExternal { .. } => {
                Task::none()
            }
            RepositoryAction::WorkingDiffDue { card, ticket } => {
                self.start_working_diff(card, ticket)
            }
            RepositoryAction::WorkingDiffLoaded {
                identity,
                revision,
                ticket,
                before,
                result,
            } => self.finish_working_diff(identity, revision, ticket, before, result),
            RepositoryAction::OpenFind { card } => self.open_find(card),
            RepositoryAction::OpenReplace { card } => self.open_replace(card),
            RepositoryAction::CloseFind { card } => self.close_find(card),
            RepositoryAction::FindQueryChanged { query, .. } => {
                self.last_editor_input = EditorInput::Find;
                self.find_query = query;
                self.find_origin = None;
                // A new query knows nothing of where the last one had got
                // to, so it starts at its own first occurrence.
                self.find_index = 0;
                // The preview is searched after the update; selecting in the
                // hidden buffer would move a caret the reader cannot see.
                if !self.preview_surface_visible() {
                    self.select_find_match(0);
                }
                Task::none()
            }
            RepositoryAction::FindOptionsChanged {
                option, enabled, ..
            } => {
                match option {
                    crate::ui_controls::FindOption::CaseSensitive => {
                        self.find_options.case_sensitive = enabled
                    }
                    crate::ui_controls::FindOption::Regex => self.find_options.regex = enabled,
                    crate::ui_controls::FindOption::WholeWord => {
                        self.find_options.whole_word = enabled
                    }
                }
                if !self.preview_surface_visible() {
                    self.select_find_match(0);
                }
                Task::none()
            }
            // Replace and the selection scope belong to the buffer, and the
            // preview hides both.
            RepositoryAction::ToggleReplace { .. }
            | RepositoryAction::FindSelectionChanged { .. }
                if self.preview_surface_visible() =>
            {
                Task::none()
            }
            RepositoryAction::FindSelectionChanged { enabled, .. } => {
                self.find_selection = enabled
                    .then(|| {
                        self.find_selection_candidate
                            .or_else(|| self.current_selection_scope())
                    })
                    .flatten();
                self.find_selection_revision = self.find_selection.and(match &self.document {
                    DocumentState::Editable(document) => Some(document.revision),
                    _ => None,
                });
                // Recapturing the same coordinates after a change must also
                // replace a cached stale-scope refusal for this revision.
                self.find_cache = None;
                self.select_find_match(0);
                Task::none()
            }
            RepositoryAction::PreserveCaseChanged { enabled, .. } => {
                self.replace_preserve_case = enabled;
                Task::none()
            }
            RepositoryAction::FindNext { .. } => {
                self.step_find(true);
                Task::none()
            }
            RepositoryAction::FindPrevious { .. } => {
                self.step_find(false);
                Task::none()
            }
            RepositoryAction::FindInputFocus { focused, .. } => {
                self.find_input_focused = focused;
                if focused {
                    self.last_editor_input = EditorInput::Find;
                }
                Task::none()
            }
            RepositoryAction::ReplaceInputFocus { .. } => {
                self.last_editor_input = EditorInput::Replace;
                Task::none()
            }
            RepositoryAction::PreviewFindAnchored {
                revision,
                occurrence,
                ..
            } => {
                // Landing on a match already in view scrolls nothing; one
                // further down, or the first after wrapping, comes into view.
                if self.find_open
                    && self.preview_surface_visible()
                    && let Some(occurrence) = occurrence
                    && self.preview_find.select(revision, occurrence)
                {
                    self.preview_find_reveal = preview_find::Reveal::Current;
                }
                Task::none()
            }
            RepositoryAction::FindLoaded { ticket, result, .. } => {
                self.finish_find(ticket, result);
                Task::none()
            }
            RepositoryAction::ReplaceQueryChanged { query, .. } => {
                self.last_editor_input = EditorInput::Replace;
                self.replace_query = query;
                Task::none()
            }
            RepositoryAction::ToggleReplace { .. } => {
                self.replace_open = !self.replace_open;
                Task::none()
            }
            // The preview has no source text to replace in.
            RepositoryAction::ReplaceMatch { .. } if self.preview_surface_visible() => Task::none(),
            RepositoryAction::ReplaceMatch { card, all } => {
                self.replace_find_matches(card, all, None)
            }
            RepositoryAction::FindReplacementLoaded {
                card,
                ticket,
                result,
            } => self.finish_find_replacement(card, ticket, result),
            RepositoryAction::ToggleToolbarOverflow { .. } => {
                self.toolbar_overflow_open = !self.toolbar_overflow_open;
                Task::none()
            }
            RepositoryAction::CloseToolbarOverflow { .. } => {
                self.toolbar_overflow_open = false;
                Task::none()
            }
            RepositoryAction::DismissToolbarOverflow { opener, .. } => {
                if !std::mem::take(&mut self.toolbar_overflow_open) {
                    return Task::none();
                }
                crate::ui_controls::return_focus(opener)
            }
            RepositoryAction::ZoomFont { .. } => Task::none(),
        }
    }

    /// The state of one comparison, or `None` when it has never been asked for.
    fn diff_state(&self, basis: &DiffBasis) -> Option<&DiffState> {
        self.diffs
            .iter()
            .find(|(candidate, _)| candidate == basis)
            .map(|(_, state)| state)
    }

    fn set_diff_state(&mut self, basis: DiffBasis, mut state: DiffState) {
        if let DiffState::Ready(_, layout) = &mut state {
            layout.set_row_height(self.diff_typography().line_height);
        }
        self.diff_layout_revision = self.diff_layout_revision.wrapping_add(1);
        let restores_current = basis == self.diff_basis && matches!(&state, DiffState::Ready(_, _));
        // The rows on screen before a rebuild, which a rebuild must not move:
        // display rows and pixel offsets both change meaning with the model.
        // They may be a stale comparison kept on screen while this one loaded.
        let mut rebuilt = None;
        if restores_current
            && let Some(DiffState::Ready(
                RenderedDiff::Text {
                    model: previous, ..
                },
                previous_layout,
            )) = self.displayed_diff_state()
            && let DiffState::Ready(RenderedDiff::Text { model, .. }, layout) = &mut state
        {
            // What the reader unfolded survives whatever the viewport awaits.
            layout.carry_reveals(model, (previous, previous_layout));
            // A pending anchor is logical and is applied below as it stands.
            if self.pending_diff_anchor.is_none() {
                let mut anchor = self.current_diff_viewport();
                if let Some(diff_layout::Anchor::Row { row, fraction }) = anchor.row {
                    anchor.row = Some(diff_layout::Anchor::Row {
                        row: corresponding_row(
                            (previous, self.diff_mode),
                            row,
                            (model, self.diff_mode),
                        ),
                        fraction,
                    });
                }
                rebuilt = Some(anchor);
            }
        }
        if let DiffState::Ready(RenderedDiff::Text { model, .. }, layout) = &mut state {
            layout.set_folding(model, self.diff_hide_unchanged);
        }
        if restores_current {
            self.stale_diff = None;
        }
        match self
            .diffs
            .iter_mut()
            .find(|(candidate, _)| *candidate == basis)
        {
            Some(entry) => entry.1 = state,
            None => {
                self.diffs.push((basis, state));
                self.prune_committed_diffs();
            }
        }
        if let Some(mut anchor) = rebuilt {
            anchor.change = anchor.change.min(self.change_count().saturating_sub(1));
            self.apply_diff_viewport(anchor);
        } else if restores_current && let Some(mut anchor) = self.pending_diff_anchor {
            anchor.change = anchor.change.min(self.change_count().saturating_sub(1));
            self.apply_diff_viewport(anchor);
            // Leading threads may not be measured yet; retain their logical
            // anchor until the first annotation projection or actual scroll.
            // A first visit resolves itself, and is only held while it sits
            // at the top, above which file-level threads may still appear.
            if !anchor.first_change {
                self.pending_diff_anchor = Some(anchor);
            }
        }
        if restores_current && self.source_surface == SourceSurface::Diff {
            self.settle_pending_diff_source();
        }
    }

    /// Drops the committed comparisons added longest ago, beyond the cap.
    ///
    /// Never the one on screen, and never a working basis. Dropping a loading
    /// slot cancels its worker; the completion fence also prevents an already
    /// queued answer from recreating that abandoned slot.
    fn prune_committed_diffs(&mut self) {
        let committed = is_committed_choice;
        let mut excess = self
            .diffs
            .iter()
            .filter(|(basis, _)| committed(basis))
            .count()
            .saturating_sub(MAX_RETAINED_COMMITTED_DIFFS);
        if excess == 0 {
            return;
        }
        let current = self.diff_basis.clone();
        // `retain` visits in insertion order, so the oldest go first.
        self.diffs.retain(|(basis, _)| {
            if excess == 0 || *basis == current || !committed(basis) {
                return true;
            }
            excess -= 1;
            false
        });
    }

    /// Names the chosen Branch or Last commit comparison again after `HEAD`
    /// moved, off the update thread. Both were resolved against the old
    /// `HEAD` and would otherwise keep showing it: a commit made since would
    /// be missing from the branch, and Last commit would name the one
    /// before. A commit opened from History, or a pull request, names its
    /// own commits and stays as it is.
    ///
    /// Each comparison names the commit it was taken at, so this compares
    /// that with the `HEAD` the installed list last read rather than
    /// remembering moves: one skipped while a save or a choice was in
    /// progress is caught on the next read.
    fn refresh_head_basis(&mut self, card: CardId) -> Task<RepositoryAction> {
        let previous = self.diff_basis.clone();
        let Some(Some(head)) = self.list_head.clone() else {
            return Task::none();
        };
        let named = match &previous {
            DiffBasis::MergeBaseToHead { head, .. }
            | DiffBasis::CommitToParent { oid: head, .. } => head.as_str(),
            _ => return Task::none(),
        };
        let opened_directly = self
            .committed_selection
            .as_ref()
            .is_some_and(|(basis, _)| *basis == previous);
        if named == head
            || opened_directly
            || self.basis_resolution.is_some()
            || self.is_saving()
            || self.head_refresh.as_ref().is_some_and(|attempt| {
                attempt.head == head && (attempt.running || attempt.basis == previous)
            })
        {
            return Task::none();
        }
        let Some(selected) = self.selected.as_ref() else {
            return Task::none();
        };
        let identity = self.current_identity(card, selected.path.clone());
        // Running, or failed for this `HEAD` and this comparison: either
        // way not asked again until one of them changes.
        self.head_refresh = Some(HeadRefresh {
            head,
            basis: previous.clone(),
            running: true,
        });
        let worktree = identity.worktree.clone();
        let host = self.host.clone();
        let resolve: Box<dyn FnOnce() -> Result<ResolvedBasis, String> + Send> = match &previous {
            // The base the reader chose, or the default one, stays the base.
            DiffBasis::MergeBaseToHead { base_ref, .. } => {
                let base_ref = base_ref.clone();
                Box::new(move || host.resolved_branch_basis(&worktree, base_ref))
            }
            DiffBasis::CommitToParent { .. } => {
                Box::new(move || host.resolve_basis(&worktree, CommittedChoice::LastCommit))
            }
            _ => return Task::none(),
        };
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(resolve)
                .await
                .unwrap_or_else(|error| Err(format!("basis worker failed: {error}")));
            RepositoryAction::DiffBasisRefreshed {
                identity,
                previous,
                result,
            }
        })
    }

    /// Whether the selected comparison is wanted now. Diff renders whichever
    /// comparison is selected. Edit marks an editable buffer's uncommitted
    /// lines against the working-tree comparison, however the pane appeared:
    /// from source control, the file tree, a link or a restored workspace.
    /// Markdown's Preview counts as Edit, so the comparison keeps loading and
    /// is there when the reader switches back.
    fn wants_current_diff(&self) -> bool {
        match self.source_surface {
            SourceSurface::Diff => self.basis_resolution.is_none(),
            SourceSurface::Editor => self.editable_working_tree(),
        }
    }

    /// Only a comparison read on screen earns a worker. Completed comparisons
    /// remain cached, but navigating away cancels unfinished work rather than
    /// merely discarding its expensive result later.
    fn ensure_current_diff(&mut self, card: CardId) -> Task<RepositoryAction> {
        let wanted = self.wants_current_diff();
        self.diffs.retain(|(basis, state)| {
            !matches!(state, DiffState::Loading { .. }) || (wanted && *basis == self.diff_basis)
        });
        if !wanted || self.diff_state(&self.diff_basis).is_some() {
            return Task::none();
        }
        // A comparison retained for a presentation change is rebuilt from
        // the live buffer. Git compares the file on disk instead, so its rows
        // could replace the retained ones before the buffer's arrive. A buffer
        // the live comparison could not cover still asks Git.
        if self
            .retained_diff()
            .is_some_and(|retained| retained.restyle)
            && self.wanted_working_diff().is_some()
            && self.working_diff.error.is_none()
        {
            return Task::none();
        }
        let Some(selected) = self.selected.as_ref() else {
            return Task::none();
        };
        let Some(subject) = self.subject_file() else {
            return Task::none();
        };
        if !self.file_has_basis(&subject, &self.diff_basis) {
            return Task::none();
        }
        let old_path = self.comparison_old_path();
        // The result is matched to the row. Git reads the file the buffer is.
        let identity = self.current_identity(card, selected.path.clone());
        self.request_diff(identity, self.diff_basis.clone(), old_path)
    }

    fn request_diff(
        &mut self,
        identity: AsyncIdentity,
        basis: DiffBasis,
        old_path: Option<PathBuf>,
    ) -> Task<RepositoryAction> {
        if self.mutation_refresh_pending && !basis.is_immutable() {
            return Task::none();
        }
        self.next_diff_request = self.next_diff_request.wrapping_add(1).max(1);
        let request = self.next_diff_request;
        let cancellation = CancellationToken::new();
        let pathspec = self
            .diff_pathspec()
            .unwrap_or_else(|| identity.path.clone());
        self.set_diff_state(
            basis.clone(),
            DiffState::Loading {
                request,
                cancellation: cancellation.clone(),
            },
        );
        diff_task(
            self.host.clone(),
            self.git.clone(),
            identity,
            basis,
            request,
            old_path,
            pathspec,
            self.syntax_theme,
            self.editor_font,
            cancellation,
        )
    }

    /// The rename or copy source the old side of the visible comparison reads.
    pub fn comparison_old_path(&self) -> Option<PathBuf> {
        if let Some((basis, old_path)) = &self.committed_selection
            && *basis == self.diff_basis
        {
            return old_path.clone();
        }
        self.subject_file()?.previous_path(&self.diff_basis)
    }

    fn open_committed_file(
        &mut self,
        card: CardId,
        path: RepoPath,
        old_path: Option<RepoPath>,
        basis: DiffBasis,
    ) -> Task<RepositoryAction> {
        if self.blocks_navigation() || self.directory_only || !basis.is_immutable() {
            return Task::none();
        }
        let path = path.as_path().to_path_buf();
        let old_path = old_path.map(|path| path.as_path().to_path_buf());
        let retained = self
            .retained_viewports
            .iter()
            .position(|(candidate, _)| *candidate == path)
            .and_then(|index| self.retained_viewports.remove(index))
            .map(|(_, anchors)| anchors);
        self.retain_viewports();
        self.retain_current_file_history();
        self.push_lsp_close();
        self.viewports = retained.unwrap_or_default();
        self.preview_scroll_seen.set(None);
        self.selected = Some(RepositoryFile {
            path: path.clone(),
            ..RepositoryFile::default()
        });
        self.document = DocumentState::None;
        self.document_watch = None;
        self.document_reading = false;
        self.document_reload_pending = false;
        self.diffs.clear();
        self.basis_resolution = None;
        self.source_surface = SourceSurface::Diff;
        self.diff_basis = basis.clone();
        self.committed_selection = Some((basis.clone(), old_path.clone()));
        self.apply_diff_viewport(
            self.viewports.diff[self.diff_mode_index()].unwrap_or(DiffViewportAnchor::FIRST_CHANGE),
        );
        let identity = self.next_identity(card, path);
        self.request_diff(identity, basis, old_path)
    }

    fn open_file(&mut self, card: CardId, path: PathBuf) -> Task<RepositoryAction> {
        let file = match self.file(&path).cloned() {
            Some(file) => file,
            None if (self.standalone
                || self.directory_only
                || self.descriptor.selected_file.is_some())
                && crate::repository::RepoPath::parse(&path).is_ok() =>
            {
                RepositoryFile {
                    path: path.clone(),
                    staged_old_path: None,
                    unstaged_old_path: None,
                    staged: false,
                    unstaged: false,
                    status: None,
                    directory: false,
                    index_oid: None,
                }
            }
            None => return Task::none(),
        };
        self.open_file_entry(card, file)
    }

    fn retain_current_file_history(&mut self) {
        // A clean buffer left while a Reload reads it is still the buffer
        // its first read attested.
        let (document, attested) = match &mut self.document {
            DocumentState::Editable(document) => (document, self.original_read_attested),
            DocumentState::Loading {
                predecessor: Some(document),
            } => (document, self.kept_read_attested),
            _ => return,
        };
        if !attested
            || document.dirty
            || document.conflict
            || document.active_save.is_some()
            || !document.device_unconfirmed.is_empty()
            || document.error.is_some()
            || document.durability_warning().is_some()
            || document
                .local_history_revision
                .or(document.device_revision)
                .is_none()
            || (!document.history.can_undo() && !document.history.can_redo())
        {
            return;
        }
        self.file_histories.insert(
            document.path.clone(),
            document.disk_revision(),
            FileHistory {
                history: std::mem::take(&mut document.history),
                reload_undo: document.reload_undo,
                line_layout: document.history_line_layout(),
            },
        );
    }

    fn open_file_entry(&mut self, card: CardId, file: RepositoryFile) -> Task<RepositoryAction> {
        if let Err(error) = self.protect_editor_worktree(&self.descriptor.worktree.clone()) {
            self.fail_file_open(card, file.path, &error);
            return Task::none();
        }
        let path = file.path.clone();
        let reopening = self.selected.as_ref().is_some_and(|file| file.path == path);
        // Reading the open file again keeps the reader's place in it, the
        // way a change on disk does.
        let place = reopening
            .then(|| self.navigation())
            .flatten()
            .and_then(|navigation| navigation.editor)
            .map(|editor| (path.clone(), editor));
        self.pending_fragment = None;
        self.pending_editor_navigation = place;
        self.pending_line = None;
        self.pending_editor_focus = None;
        if self.descriptor.selected_file.is_some() {
            self.descriptor.selected_file = Some(file.path.clone());
        }
        // Take the destination before retaining the departing file, which may
        // evict the oldest anchor when the cache is full.
        let retained = self
            .retained_viewports
            .iter()
            .position(|(retained, _)| *retained == path)
            .and_then(|index| self.retained_viewports.remove(index))
            .map(|(_, anchors)| anchors);
        self.retain_viewports();
        if !reopening {
            self.viewports = retained.unwrap_or_default();
            self.file_histories.touch(&path);
            self.retain_current_file_history();
        }
        self.preview_scroll_seen.set(None);
        // Every Reload of an open buffer keeps it on screen while the file
        // is read, and takes the read as an edit of it, so the caret,
        // selection, view and history stay with their text. Only one that
        // holds edits also survives a read that cannot replace it.
        let retain_buffer = reopening
            && matches!(
                &self.document,
                DocumentState::Editable(_)
                    | DocumentState::Loading {
                        predecessor: Some(_)
                    }
            );
        if retain_buffer {
            // The kept buffer already shows the reader's place.
            self.pending_editor_navigation = None;
        }
        self.kept_read_attested = match &self.document {
            DocumentState::Editable(_) => retain_buffer && self.original_read_attested,
            // Read again while being read: the first read's attestation.
            _ => retain_buffer && self.kept_read_attested,
        };
        // A retained Reload proposes replacement; its Find state still belongs
        // to the predecessor if the disk read fails. Close only the protocol.
        if retain_buffer {
            self.push_lsp_close_notification();
        } else {
            self.push_lsp_close();
        }
        self.committed_selection = None;
        self.selected = Some(file.clone());
        self.original_read_attested = false;
        self.reload_input = retain_buffer.then_some(self.last_editor_input);
        let predecessor = match std::mem::replace(&mut self.document, DocumentState::None) {
            DocumentState::Loading {
                predecessor: Some(document),
            } if retain_buffer => Some(document),
            DocumentState::Editable(mut document) if retain_buffer => {
                // Its old-generation callback can never be admitted after
                // Reload. Retain finished previews, not a permanently busy slot.
                if let Some(cancel) = document.diagram_cancel.take() {
                    cancel.0.cancel();
                }
                document.diagram_pending = None;
                Some(document)
            }
            _ => None,
        };
        let retained_source = predecessor.as_ref().map(|document| document.source.clone());
        let kept = predecessor.is_some();
        // A kept buffer keeps the comparison it shows until Git answers again.
        if kept {
            self.retain_displayed_diff();
        }
        self.reading_shown = false;
        self.document = DocumentState::Loading { predecessor };
        self.disk_comparison = None;
        self.diffs.clear();
        self.expect_git_comparison();
        self.basis_resolution = None;
        self.apply_diff_viewport(
            self.viewports.diff[self.diff_mode_index()].unwrap_or(DiffViewportAnchor::FIRST_CHANGE),
        );
        self.diff_basis = if file.unstaged {
            DiffBasis::IndexToWorktree
        } else {
            DiffBasis::HeadToIndex
        };
        self.source_surface = SourceSurface::Editor;
        // A Reload keeps the reader in the mode they read the file in.
        if !retain_buffer {
            self.markdown_mode = MarkdownMode::Edit;
        }
        self.document_tone = pdf_tone(&cosmic::theme::active());
        let identity = self.next_identity(card, path);
        // A watch is on this computer's files; a device's are not here.
        let watch = self.host.is_local().then(DocumentWatch::new);
        self.document_watch = watch.clone();
        self.document_reading = true;
        self.document_reload_pending = false;
        let reading_due = if kept {
            let identity = identity.clone();
            cosmic::task::future(async move {
                tokio::time::sleep(READING_LABEL_DELAY).await;
                RepositoryAction::ReadingDue { identity }
            })
        } else {
            Task::none()
        };
        let read = file_task(
            self.host.clone(),
            identity,
            self.document_tone,
            self.original_editor_root.clone(),
            retained_source,
            watch,
            false,
        );
        Task::batch([read, reading_due])
    }

    /// A refused explicit read is a failure of that file, even when acquiring
    /// its directory lease failed before the read could start. Replace the
    /// departing pixels and fence their callbacks without releasing its lease.
    fn fail_file_open(&mut self, card: CardId, path: PathBuf, error: &std::io::Error) {
        let absolute = self.descriptor.worktree.join(&path);
        let message = local_file_error_detail(&absolute, error);
        self.files = FileListState::Failed(message.clone());
        // A refresh must never abandon a dirty buffer, recovery, or an
        // outstanding save merely because its directory became unavailable.
        if self.blocks_navigation() {
            return;
        }
        // A refused destination owns no document watch. A queued event from
        // the departed buffer must not reopen it without the protection that
        // just failed (nor reuse its cleared original-root attestation).
        self.document_watch = None;
        self.document_reading = false;
        self.document_reload_pending = false;
        self.push_lsp_close();
        self.pending_fragment = None;
        self.pending_editor_navigation = None;
        self.pending_line = None;
        self.pending_editor_focus = None;
        self.restored_navigation = None;
        self.committed_selection = None;
        self.original_editor_root = None;
        self.original_read_attested = false;
        self.file_histories.clear();
        self.selected = Some(RepositoryFile {
            path: path.clone(),
            ..RepositoryFile::default()
        });
        if self.descriptor.selected_file.is_some() {
            self.descriptor.selected_file = Some(path.clone());
        }
        self.document = DocumentState::Failed {
            path: absolute,
            message,
        };
        self.diffs.clear();
        self.stale_diff = None;
        self.basis_resolution = None;
        self.source_surface = SourceSurface::Editor;
        self.markdown_mode = MarkdownMode::Edit;
        self.preview_scroll_seen.set(None);
        self.diff_scroll_seen.set(None);
        self.next_identity(card, path);
        self.file_list_generation = self.file_list_generation.wrapping_add(1).max(1);
        self.file_list_loading = false;
        self.file_list_started = None;
        self.file_list_refresh_queued = false;
        self.background_file_refresh = false;
        self.file_list_digest = None;
        self.file_list_read = None;
    }

    fn diff_mode_index(&self) -> usize {
        match self.diff_mode {
            DiffMode::Inline => 0,
            DiffMode::Split => 1,
        }
    }

    fn live_diff_viewport(&self) -> ListViewport {
        let fallback_height = {
            let observed = self.diff_viewport_height.get();
            if observed.is_finite() && observed > 0.0 {
                observed
            } else {
                self.diff_viewport.height
            }
        };
        self.diff_scroll_seen.get().map_or(
            ListViewport {
                offset: self.diff_viewport.offset,
                height: fallback_height,
            },
            |seen| ListViewport {
                offset: seen.offset,
                height: if seen.height.is_finite() && seen.height > 0.0 {
                    seen.height
                } else {
                    fallback_height
                },
            },
        )
    }

    fn live_diff_horizontal(&self) -> f32 {
        self.diff_scroll_seen
            .get()
            .map_or(self.diff_horizontal, |seen| seen.horizontal)
    }

    fn current_diff_viewport(&self) -> DiffViewportAnchor {
        if let Some(anchor) = self.pending_diff_anchor {
            return anchor;
        }
        let mode = self.diff_mode;
        let offset = self.live_diff_viewport().offset;
        DiffViewportAnchor {
            offset,
            row: self.diff_layout().map(|layout| {
                layout
                    .folded(mode)
                    .to_model(layout.rows(mode).anchor(offset))
            }),
            horizontal: self.live_diff_horizontal(),
            change: self.diff_change,
            first_change: false,
        }
    }

    fn capture_diff_viewport(&mut self) {
        let index = self.diff_mode_index();
        self.viewports.diff[index] = Some(self.current_diff_viewport());
    }

    fn apply_diff_viewport(&mut self, anchor: DiffViewportAnchor) {
        self.diff_viewport.height = self.live_diff_viewport().height;
        self.diff_scroll_seen.set(None);
        if anchor.first_change {
            self.diff_horizontal = anchor.horizontal;
            self.diff_change = 0;
            let offset = self.first_change_offset();
            // Until the comparison has rows, the first change has no place;
            // at the top, file-level threads measured later belong above it.
            self.pending_diff_anchor = offset.is_none_or(|offset| offset == 0.0).then_some(anchor);
            self.diff_viewport.offset = offset.unwrap_or(0.0);
            return;
        }
        let awaiting_geometry = anchor.row.is_some()
            && self.diff_rows().is_none_or(|rows| {
                matches!(anchor.row, Some(diff_layout::Anchor::Leading(_)))
                    && rows.leading_height() == 0.0
            });
        self.pending_diff_anchor = awaiting_geometry.then_some(anchor);
        let mode = self.diff_mode;
        self.diff_viewport.offset =
            anchor
                .row
                .zip(self.diff_layout())
                .map_or(anchor.offset, |(anchor, layout)| {
                    let offset = layout
                        .rows(mode)
                        .restore(layout.folded(mode).to_display(anchor));
                    self.reachable_diff_offset(layout.rows(mode), offset)
                });
        self.diff_horizontal = anchor.horizontal;
        self.diff_change = anchor.change;
    }

    /// Where a first visit to the current comparison starts: its first
    /// change, below its [`diff_layout::FOLD_CONTEXT`] rows of context and
    /// the row before them, which is the fold when one precedes the context,
    /// so the reader sees what was folded away. A change that close to the
    /// top starts at the top, which keeps any file-level review threads above
    /// the first row in view. `None` while the comparison is still loading.
    fn first_change_offset(&self) -> Option<f32> {
        let (model, layout) = match self.diff_state(&self.diff_basis)? {
            DiffState::Ready(RenderedDiff::Text { model, .. }, layout) => (model, layout),
            DiffState::Ready(..) => return Some(0.0),
            DiffState::Loading { .. } => return None,
        };
        let Some(&first) = model.change_starts(self.diff_mode).first() else {
            return Some(0.0);
        };
        let row = layout
            .folded(self.diff_mode)
            .display(first)
            .saturating_sub(diff_layout::FOLD_CONTEXT + 1);
        let rows = layout.rows(self.diff_mode);
        Some(if row == 0 {
            0.0
        } else {
            self.reachable_diff_offset(rows, rows.offset(row))
        })
    }

    fn reset_diff_viewports(&mut self) {
        self.pending_diff_source = None;
        self.viewports.diff = [None; 2];
        self.apply_diff_viewport(DiffViewportAnchor::FIRST_CHANGE);
    }

    /// The editable buffer's scroll position, retained while a surface that
    /// does not mount it is on screen.
    fn capture_native_viewport(&mut self) {
        if !self.editable_surface_visible() {
            return;
        }
        if let DocumentState::Editable(document) = &self.document {
            let position = document.content.scroll_position();
            self.viewports.editor_moved |= position != self.viewports.editor;
            self.viewports.editor = position;
        }
    }

    fn restore_native_viewport(&mut self) {
        if !self.editable_surface_visible() {
            return;
        }
        let position = self.viewports.editor;
        if let DocumentState::Editable(document) = &mut self.document {
            document.content.restore_scroll_position(position);
        }
    }

    /// The editor line `source` (one-based) starts on. The native buffer
    /// also breaks lines at a bare CR, which the comparison's rows do not.
    fn editor_line_for_source(&self, source: u32) -> usize {
        let line = source.saturating_sub(1) as usize;
        let DocumentState::Editable(document) = &self.document else {
            return line;
        };
        if document.content.text_snapshot().protocol_compatible_lines() {
            return line;
        }
        document.content.source_line_ranges().get(line).map_or_else(
            || document.content.line_count().saturating_sub(1),
            |range| range.start,
        )
    }

    /// The one-based source line holding editor line `line`.
    fn source_for_editor_line(&self, line: usize) -> u32 {
        let source = |line: usize| u32::try_from(line.saturating_add(1)).unwrap_or(u32::MAX);
        let DocumentState::Editable(document) = &self.document else {
            return source(line);
        };
        if document.content.text_snapshot().protocol_compatible_lines() {
            return source(line);
        }
        let ranges = document.content.source_line_ranges();
        source(
            ranges
                .partition_point(|range| range.end <= line)
                .min(ranges.len().saturating_sub(1)),
        )
    }

    fn editor_line_height(&self) -> f32 {
        self.editor_font_size * self.line_height
    }

    fn align_editor_to_diff(&mut self) {
        if self.source_surface != SourceSurface::Diff {
            return;
        }
        // Rows have not yet placed the line Diff was entered from: return
        // to exactly that line.
        let source = self.pending_diff_source.take().or_else(|| {
            let Some(diff_layout::Anchor::Row { row, fraction }) = self.current_diff_viewport().row
            else {
                return None;
            };
            let line = self.diff_model()?.new_line_at_row(self.diff_mode, row)?;
            Some(SourceLineAnchor {
                line,
                fraction,
                horizontal: self.live_diff_horizontal(),
            })
        });
        if let Some(source) = source {
            self.viewports.editor = text_editor::ScrollPosition {
                line: self.editor_line_for_source(source.line),
                vertical: source.fraction as f32 * self.editor_line_height(),
                horizontal: source.horizontal,
            };
            self.viewports.editor_moved = false;
        }
    }

    /// Entering Diff from the editor shows the line the reader was on.
    ///
    /// An editor nobody has moved since it was placed says nothing about
    /// where to read: a freshly opened file keeps the first change, and a
    /// return from Diff keeps the comparison where it was left.
    fn align_diff_to_editor(&mut self) {
        if !self.editable_surface_visible() || !self.viewports.editor_moved {
            return;
        }
        let position = self.viewports.editor;
        self.pending_diff_source = Some(SourceLineAnchor {
            line: self.source_for_editor_line(position.line),
            fraction: f64::from((position.vertical / self.editor_line_height()).clamp(0.0, 1.0)),
            horizontal: position.horizontal,
        });
        self.settle_pending_diff_source();
    }

    /// Places the pending source line, and lets it go once the rows it was
    /// placed in describe the current buffer. A working comparison behind
    /// the buffer keeps it until the rebuild for the current revision.
    fn settle_pending_diff_source(&mut self) {
        let current = self.diff_basis != DiffBasis::IndexToWorktree
            || !matches!(self.document, DocumentState::Editable(_))
            || self.working_model_current();
        if self.place_pending_diff_source() && current {
            self.pending_diff_source = None;
        }
    }

    /// Scrolls the comparison to the pending source line, unfolding it if
    /// it is hidden. False while there are no rows to place it in.
    fn place_pending_diff_source(&mut self) -> bool {
        let Some(source) = self.pending_diff_source else {
            return false;
        };
        let Some(row) = self
            .diff_model()
            .and_then(|model| model.row_at_new_line(self.diff_mode, source.line))
        else {
            return false;
        };
        self.reveal_diff_row(row);
        // A deleted row shown above the line starts at its top; only the
        // line itself carries the editor's offset within it.
        let fraction = if self
            .diff_model()
            .is_some_and(|model| diff_row_lines(model, self.diff_mode, row).1 == Some(source.line))
        {
            source.fraction
        } else {
            Default::default()
        };
        // The other layout's saved place predates this line; switching
        // layouts now keeps the line on screen.
        self.viewports.diff = [None; 2];
        self.apply_diff_viewport(DiffViewportAnchor {
            row: Some(diff_layout::Anchor::Row { row, fraction }),
            horizontal: source.horizontal,
            first_change: false,
            ..self.current_diff_viewport()
        });
        true
    }

    fn capture_preview_viewport(&mut self) {
        if self.source_surface == SourceSurface::Editor
            && self.markdown_mode == MarkdownMode::Preview
            && let Some(offset) = self.preview_scroll_seen.get()
        {
            self.viewports.preview = offset;
        }
    }

    fn set_surface_mode(&mut self, surface: SourceSurface, mode: MarkdownMode) {
        let was_preview = self.source_surface == SourceSurface::Editor
            && self.markdown_mode == MarkdownMode::Preview;
        let will_be_preview = surface == SourceSurface::Editor && mode == MarkdownMode::Preview;
        if was_preview {
            self.capture_preview_viewport();
        }
        if was_preview != will_be_preview {
            self.preview_scroll_seen.set(None);
        }
        let was_diff = self.source_surface == SourceSurface::Diff;
        let will_be_diff = surface == SourceSurface::Diff;
        if was_diff {
            self.diff_viewport = self.live_diff_viewport();
            self.diff_horizontal = self.live_diff_horizontal();
        }
        if was_diff != will_be_diff {
            self.diff_viewport.height = self.live_diff_viewport().height;
            self.diff_scroll_seen.set(None);
        }
        self.source_surface = surface;
        self.markdown_mode = mode;
    }

    fn set_source_surface(&mut self, surface: SourceSurface) {
        self.set_surface_mode(surface, self.markdown_mode);
    }

    fn retain_viewports(&mut self) {
        if self.selected.is_none() {
            return;
        }
        self.capture_native_viewport();
        self.capture_preview_viewport();
        self.capture_diff_viewport();
        let path = self.selected.as_ref().expect("selected file").path.clone();
        if let Some(index) = self
            .retained_viewports
            .iter()
            .position(|(retained, _)| *retained == path)
        {
            self.retained_viewports.remove(index);
        }
        if self.retained_viewports.len() == MAX_RETAINED_FILE_VIEWPORTS {
            self.retained_viewports.pop_front();
        }
        self.retained_viewports.push_back((path, self.viewports));
    }

    /// Run after the new surface has been mounted. Restoring virtual diff
    /// rows also requires the runtime offset, set before building that surface.
    fn restore_visible_scroll(&self) -> Task<RepositoryAction> {
        let (id, x, y) = match self.source_surface {
            SourceSurface::Diff if self.diff_model().is_some() => (
                &self.diff_scroll_id,
                self.live_diff_horizontal(),
                self.live_diff_viewport().offset,
            ),
            SourceSurface::Editor
                if self.markdown_mode == MarkdownMode::Preview
                    && matches!(&self.document, DocumentState::Editable(_)) =>
            {
                (
                    &self.preview_scroll_id,
                    0.0,
                    self.preview_scroll_seen
                        .get()
                        .unwrap_or(self.viewports.preview),
                )
            }
            _ => return Task::none(),
        };
        iced::widget::scrollable::scroll_to(
            id.clone(),
            iced::widget::scrollable::AbsoluteOffset {
                x: Some(x),
                y: Some(y),
            },
        )
    }

    fn file(&self, path: &Path) -> Option<&RepositoryFile> {
        match &self.files {
            FileListState::Ready(files) => files.iter().find(|file| file.path == path),
            _ => None,
        }
    }

    fn rejects_reload_replacement(&self, result: &Result<LoadedFile, FileIoError>) -> bool {
        self.reload_holds_edits()
            && !matches!(
                result,
                Ok(LoadedFile {
                    content: FileContent::Editable { .. },
                    ..
                })
            )
    }

    fn next_identity(&mut self, card: CardId, path: PathBuf) -> AsyncIdentity {
        self.generation = self.generation.wrapping_add(1).max(1);
        AsyncIdentity {
            card,
            worktree: self.descriptor.worktree.clone(),
            path,
            generation: self.generation,
        }
    }

    fn current_identity(&self, card: CardId, path: PathBuf) -> AsyncIdentity {
        AsyncIdentity {
            card,
            worktree: self.descriptor.worktree.clone(),
            path,
            generation: self.generation,
        }
    }

    fn accepts(&self, identity: &AsyncIdentity) -> bool {
        identity.worktree == self.descriptor.worktree && identity.generation == self.generation
    }

    pub fn accepts_file_list(&self, identity: &AsyncIdentity) -> bool {
        identity.worktree == self.descriptor.worktree
            && identity.generation == self.file_list_generation
    }

    fn accepts_selected(&self, identity: &AsyncIdentity) -> bool {
        self.accepts(identity)
            && self
                .selected
                .as_ref()
                .is_some_and(|file| file.path == identity.path)
    }

    fn diff_model(&self) -> Option<&DiffModel> {
        match self.displayed_diff_state() {
            Some(DiffState::Ready(RenderedDiff::Text { model, .. }, _)) => Some(model),
            _ => None,
        }
    }

    fn diff_layout(&self) -> Option<&DiffLayout> {
        match self.displayed_diff_state() {
            Some(DiffState::Ready(_, layout)) => Some(layout),
            _ => None,
        }
    }

    /// The retained comparison, while it belongs to the selected file and
    /// basis.
    fn retained_diff(&self) -> Option<&RetainedDiff> {
        self.stale_diff.as_ref().filter(|retained| {
            retained.basis == self.diff_basis
                && self
                    .selected
                    .as_ref()
                    .is_some_and(|file| file.path == retained.path)
        })
    }

    fn displayed_diff_state(&self) -> Option<&DiffState> {
        let current = self.diff_state(&self.diff_basis);
        if matches!(current, Some(DiffState::Ready(..))) {
            return current;
        }
        self.retained_diff()
            .map(|retained| &retained.state)
            .or(current)
    }

    fn diff_rows(&self) -> Option<&RowOffsets> {
        self.diff_layout().map(|layout| layout.rows(self.diff_mode))
    }

    /// Installs measured review blocks for the active comparison. The caller
    /// fences document/request identity before applying asynchronous layout
    /// measurements. Heights exclude the code row itself; `leading` precedes
    /// the first row and holds discussions without a live line anchor.
    pub fn set_diff_annotation_heights(
        &mut self,
        mode: DiffMode,
        leading: f32,
        measurements: &[(usize, f32)],
    ) -> Task<RepositoryAction> {
        let anchor = self.current_diff_viewport();
        let Some((_, DiffState::Ready(_, layout))) = self
            .diffs
            .iter_mut()
            .find(|(basis, _)| *basis == self.diff_basis)
        else {
            return Task::none();
        };
        let changed = layout.rows_mut(mode).annotate(leading, measurements);
        if mode != self.diff_mode || (!changed && self.pending_diff_anchor.is_none()) {
            return Task::none();
        }
        self.apply_diff_viewport(anchor);
        self.pending_diff_anchor = None;
        self.capture_diff_viewport();
        self.restore_visible_scroll()
    }

    fn change_count(&self) -> usize {
        self.diff_model()
            .map_or(0, |model| model.change_starts(self.diff_mode).len())
    }

    fn change_target(&self, next: bool) -> Option<usize> {
        let (model, layout) = (self.diff_model()?, self.diff_layout()?);
        let rows = layout.rows(self.diff_mode);
        let starts = model.change_starts(self.diff_mode);
        let offset = self.live_diff_viewport().offset;
        // A short folded comparison may clamp multiple changes to the same
        // reachable scroll offset. Keep explicit stepping exact there.
        if self
            .current_change_offset()
            .is_some_and(|current| (current - offset).abs() < 0.5)
        {
            return if next {
                (self.diff_change + 1 < starts.len()).then_some(self.diff_change + 1)
            } else {
                self.diff_change.checked_sub(1)
            };
        }
        let position = |row: &usize| rows.offset(layout.folded(self.diff_mode).display(*row));
        if next {
            let target = starts.partition_point(|row| position(row) <= offset + 0.5);
            (target < starts.len()).then_some(target)
        } else {
            starts
                .partition_point(|row| position(row) < offset - 0.5)
                .checked_sub(1)
        }
    }

    fn navigate_change(&mut self, next: bool) -> bool {
        let Some(target) = self.change_target(next) else {
            return false;
        };
        self.diff_change = target;
        true
    }

    /// The offset that puts the current change at the top of the viewport.
    /// Changes are never folded, so the change's own row is always drawn.
    fn current_change_offset(&self) -> Option<f32> {
        let row = *self
            .diff_model()?
            .change_starts(self.diff_mode)
            .get(self.diff_change)?;
        let layout = self.diff_layout()?;
        let rows = layout.rows(self.diff_mode);
        Some(self.reachable_diff_offset(
            rows,
            rows.offset(layout.folded(self.diff_mode).display(row)),
        ))
    }

    /// `offset` limited to what the scrollable can actually reach. Folding
    /// makes comparisons short, so a change near the end is often less than
    /// a viewport from the bottom. The scrollable clamps a jump there on its
    /// own, but virtualization reads this runtime offset: left unclamped, it
    /// mounts rows below the ones on screen and the viewport draws blank.
    fn reachable_diff_offset(&self, rows: &RowOffsets, offset: f32) -> f32 {
        let height = self.live_diff_viewport().height;
        if !(height.is_finite() && height > 0.0) {
            return offset;
        }
        // The column ends with the horizontal thumb's rail.
        let content = rows.total_height() + crate::design::SCROLLBAR_GUTTER;
        offset.min((content - height).max(0.0))
    }

    fn realize_current_change(&mut self) {
        // An explicit step supersedes whatever position was still waiting for
        // geometry; measuring review threads later must not undo it.
        self.pending_diff_anchor = None;
        // Persist live viewport height and horizontal scroll before clearing
        // `diff_scroll_seen` so `scroll_to_change` (which keeps X unchanged)
        // and `reachable_diff_offset` retain accurate geometry.
        self.diff_viewport.height = self.live_diff_viewport().height;
        self.diff_horizontal = self.live_diff_horizontal();
        if let Some(offset) = self.current_change_offset() {
            self.diff_viewport.offset = offset;
            self.diff_scroll_seen.set(None);
        }
    }

    fn scroll_to_change(&self) -> Task<RepositoryAction> {
        let Some(offset) = self.current_change_offset() else {
            return Task::none();
        };
        iced::widget::scrollable::scroll_to(
            self.diff_scroll_id.clone(),
            iced::widget::scrollable::AbsoluteOffset {
                x: None,
                y: Some(offset),
            },
        )
    }

    /// Opens just enough of the fold hiding model `row` to show it.
    fn reveal_diff_row(&mut self, row: usize) {
        let (basis, mode) = (self.diff_basis.clone(), self.diff_mode);
        let Some((_, DiffState::Ready(RenderedDiff::Text { model, .. }, layout))) = self
            .diffs
            .iter_mut()
            .find(|(candidate, _)| *candidate == basis)
        else {
            return;
        };
        if layout.reveal_row(model, mode, row) {
            self.diff_layout_revision = self.diff_layout_revision.wrapping_add(1);
        }
    }

    /// Reveals rows of fold `fold` while keeping the rows on screen where
    /// they are: the viewport is anchored in model rows across the change.
    fn expand_diff_fold(
        &mut self,
        fold: usize,
        expansion: FoldExpansion,
    ) -> Task<RepositoryAction> {
        // The reader is acting on what is on screen, not on a position that
        // was still waiting to be placed.
        self.pending_diff_anchor = None;
        let anchor = self.current_diff_viewport();
        let basis = self.diff_basis.clone();
        let Some((_, DiffState::Ready(RenderedDiff::Text { model, .. }, layout))) = self
            .diffs
            .iter_mut()
            .find(|(candidate, _)| *candidate == basis)
        else {
            return Task::none();
        };
        if !layout.expand(model, fold, expansion) {
            return Task::none();
        }
        // Display rows moved: annotation measurements taken against the old
        // rows no longer name the rows they measured.
        self.diff_layout_revision = self.diff_layout_revision.wrapping_add(1);
        self.apply_diff_viewport(anchor);
        self.capture_diff_viewport();
        self.restore_visible_scroll()
    }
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
    watch: Option<DocumentWatch>,
    background: bool,
) -> Task<RepositoryAction> {
    let worktree = identity.worktree.clone();
    let path = identity.path.clone();
    cosmic::task::future(async move {
        let result = tokio::task::spawn_blocking(move || {
            let mut targets = vec![worktree.join(&path)];
            // A dangling link read names the refused link, so it cannot
            // rediscover its old target. Keep watching the retained buffer's
            // source for recreation, including across a failed Reload.
            if let Some(source) = retained_source
                && !targets.contains(&worktree.join(&source))
            {
                targets.push(worktree.join(source));
            }
            if let Some(watch) = &watch {
                watch.arm(targets.clone());
            }
            // A symlink can be retargeted while its source is discovered.
            // Accept only a read whose actual source was already watched.
            for _ in 0..4 {
                let revision = watch.as_ref().map(DocumentWatch::revision);
                let mut result = host.read(&worktree, &path, tone, original.clone());
                if let (Some(watch), Ok(read)) = (&watch, &result)
                    && let Some(source) = read.source()
                    && !targets.contains(&worktree.join(source))
                {
                    targets.push(worktree.join(source));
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
    cancellation: CancellationToken,
) -> Task<RepositoryAction> {
    let worktree = identity.worktree.clone();
    let requested = basis.clone();
    cosmic::task::future(async move {
        let content = tokio::task::spawn_blocking(move || {
            host.diff(
                git.as_ref(),
                &worktree,
                &pathspec,
                &requested,
                old_path.as_deref(),
                syntax_theme,
                font,
                &cancellation,
            )
        })
        .await
        .unwrap_or_else(|error| RenderedDiff::Error(format!("diff worker failed: {error}")));
        RepositoryAction::DiffLoaded {
            identity,
            basis,
            request,
            content: Box::new(content),
        }
    })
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
            Ok(match snapshot.default_branch_base() {
                Some(base_ref) => return resolved_branch_basis(worktree, base_ref.clone()),
                None => ResolvedBasis::NeedsBase {
                    candidates: base_candidates(&snapshot),
                },
            })
        }
        CommittedChoice::LastCommit => {
            let page = service
                .history(
                    &HistoryRequest {
                        worktree: worktree.to_path_buf(),
                        revision: HistoryRevision::Head,
                        page: 0,
                        path: None,
                    },
                    &cancellation,
                )
                .map_err(|error| error.to_string())?;
            // History is newest first, so `HEAD`'s own commit is the first
            // entry and its first parent is what it was written against.
            Ok(match page.first() {
                Some(head) => ResolvedBasis::Ready(DiffBasis::CommitToParent {
                    oid: head.oid.clone(),
                    parent: head.parents.first().cloned(),
                }),
                None => ResolvedBasis::NoCommit,
            })
        }
    }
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

/// Limits on what a folder search was able to inspect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SearchCoverage {
    pub stopped: Option<SearchStop>,
    /// At least one folder could not be listed, even if the walk continued.
    pub skipped_folders: bool,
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

/// The bound that stopped a folder search before it searched every folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchStop {
    /// It listed this many folders, each a request to a device.
    Folders(usize),
    /// It looked at this many files and folders.
    Entries(usize),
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

/// The most files and folders a search of a folder on this computer looks
/// at before it stops and says so.
const MAX_FILE_SEARCH_VISITS: usize = 50_000;

/// Files beneath `root` on this computer whose paths contain `query`, as a
/// folder project's filter finds them; see [`FileMatches`].
pub fn search_directory_files(
    root: &Path,
    query: &str,
    token: &CancellationToken,
) -> Result<FileMatches, String> {
    search_listing(query, token, usize::MAX, |directory| {
        let entries = load_directory_listing(root, directory);
        if directory.as_os_str().is_empty() {
            entries.map(Some)
        } else {
            Ok(entries.ok())
        }
    })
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

/// Every file beneath `root` on this computer, breadth first, for quick
/// open to rank as the reader types. The walk stops at the same bound a
/// folder search does, and [`FileMatches::coverage`] says when it did.
pub fn walk_directory_files(root: &Path, token: &CancellationToken) -> Result<FileMatches, String> {
    let mut found = FileMatches::default();
    found.coverage = walk_listing(
        token,
        usize::MAX,
        |directory| {
            let entries = load_directory_listing(root, directory);
            if directory.as_os_str().is_empty() {
                entries.map(Some)
            } else {
                Ok(entries.ok())
            }
        },
        |entry| found.files.push(entry),
    )?;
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
            }
        })
        .collect()
}

pub fn view(card: CardId, runtime: &RepositoryRuntime) -> Element<'_, RepositoryAction> {
    view_with_review(card, runtime, None)
}

pub fn view_with_review<'a>(
    card: CardId,
    runtime: &'a RepositoryRuntime,
    review: Option<&'a crate::pull_request_review::State>,
) -> Element<'a, RepositoryAction> {
    // File browsing lives in the sidebar tree, and the flat list exists only
    // for diff/change review. With nothing selected the card reports its
    // file-listing state instead of duplicating the tree as a second flat
    // browser: a loading or failed list must stay visible with its retry.
    let body = if runtime.selected.is_some() {
        selected_file_view(card, runtime, review)
    } else {
        match &runtime.files {
            FileListState::Loading => loading(),
            FileListState::Failed(error) => widget::container(
                widget::column::with_children(vec![
                    information_state("Could not list files", error.clone()),
                    crate::ui_controls::button::secondary("Retry loading files")
                        .on_press_maybe(
                            (!runtime.file_list_loading)
                                .then_some(RepositoryAction::RefreshFiles { card }),
                        )
                        .into(),
                ])
                .align_x(Alignment::Center)
                .spacing(space::L),
            )
            .center(Length::Fill)
            .into(),
            FileListState::Ready(_) => information_state(
                "No file selected",
                "Choose a file from the repository list.",
            ),
        }
    };
    // Ordinary columns reconcile children through Tree::diff, including tag
    // changes. The pinned keyed column directly diffs equal-length children
    // even when keys change, which reuses incompatible placeholder state.
    widget::column::with_children([body])
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

/// The focus target of the card's editable buffer.
///
/// Derived from the card rather than minted, so it is the same id on every
/// rebuild of the view — a focus operation is delivered on the frame *after*
/// the one that asked for it, and an id that changed in between would address
/// nothing — and so two repository cards never contend for one focus target.
pub fn editor_focus_id(card: CardId) -> widget::Id {
    widget::Id::new(format!("repository.{card}.editor"))
}

/// Focus target of the rendered preview, which pages from the keyboard.
pub fn preview_focus_id(card: CardId) -> widget::Id {
    widget::Id::new(format!("repository.{card}.preview"))
}

/// Focus target of the find strip's query input, derived from the card for
/// the same reason [`editor_focus_id`] is: the focus operation the open
/// action returns is performed on a later frame than the one that asked for
/// it.
pub fn find_focus_id(card: CardId) -> widget::Id {
    widget::Id::new(format!("repository.{card}.find"))
}

pub fn replace_focus_id(card: CardId) -> widget::Id {
    widget::Id::new(format!("repository.{card}.replace"))
}

pub fn focus_restore_id(card: CardId) -> widget::Id {
    widget::Id::new(format!("repository.{card}.view"))
}

/// The toolbar control that opens the commands it has no room for.
pub fn toolbar_overflow_id(card: CardId) -> widget::Id {
    widget::Id::new(format!("repository.{card}.more"))
}
fn branch_comparison_icon() -> widget::icon::Handle {
    static ICON: LazyLock<widget::icon::Handle> = LazyLock::new(|| {
        widget::icon::from_svg_bytes(&br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><g fill="none" stroke="black" stroke-width="1.7" stroke-linecap="round"><circle cx="6" cy="5" r="2"/><circle cx="6" cy="19" r="2"/><circle cx="18" cy="5" r="2"/><path d="M6 7v10M18 7c0 7-12 3-12 10"/></g></svg>"#[..]).symbolic(true)
    });
    ICON.clone()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ExternalEditorCommand<'a>(CardId, &'a str);

/// An entry in the editor's context menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditorMenuCommand {
    Undo(CardId),
    Redo(CardId),
    Clipboard(CardId, ClipboardOp),
}

impl widget::menu::Action for EditorMenuCommand {
    type Message = RepositoryAction;

    fn message(&self) -> RepositoryAction {
        match *self {
            Self::Undo(card) => RepositoryAction::Undo { card },
            Self::Redo(card) => RepositoryAction::Redo { card },
            Self::Clipboard(card, op) => RepositoryAction::Clipboard { card, op },
        }
    }
}

/// The editor's context menu: history, then the clipboard, each entry
/// showing the chord that does the same thing.
/// While a Reload reads the file, `reading` leaves only the commands that
/// don't edit (Copy and Select all) available.
fn editor_context_menu(
    card: CardId,
    document: &EditorDocument,
    reading: bool,
) -> Vec<widget::menu::Tree<RepositoryAction>> {
    use widget::menu::{Item, KeyBind, key_bind::Modifier};
    let chord = |modifiers: &[Modifier], key: &str| KeyBind {
        modifiers: modifiers.to_vec(),
        key: iced::keyboard::Key::Character(key.into()),
    };
    let ctrl = [Modifier::Ctrl];
    let entries = [
        (
            "Undo",
            EditorMenuCommand::Undo(card),
            chord(&ctrl, "z"),
            !reading && document.history.can_undo(),
        ),
        (
            "Redo",
            EditorMenuCommand::Redo(card),
            chord(&[Modifier::Ctrl, Modifier::Shift], "z"),
            !reading && document.history.can_redo(),
        ),
        (
            "Cut",
            EditorMenuCommand::Clipboard(card, ClipboardOp::Cut),
            chord(&ctrl, "x"),
            !reading,
        ),
        (
            "Copy",
            EditorMenuCommand::Clipboard(card, ClipboardOp::Copy),
            chord(&ctrl, "c"),
            true,
        ),
        (
            "Paste",
            EditorMenuCommand::Clipboard(card, ClipboardOp::Paste),
            chord(&ctrl, "v"),
            !reading,
        ),
        (
            "Select all",
            EditorMenuCommand::Clipboard(card, ClipboardOp::SelectAll),
            chord(&ctrl, "a"),
            true,
        ),
    ];
    let key_binds = entries
        .iter()
        .map(|(_, command, chord, _)| (chord.clone(), *command))
        .collect::<HashMap<_, _>>();
    let mut items = Vec::with_capacity(entries.len() + 1);
    for (index, (label, command, _, enabled)) in entries.into_iter().enumerate() {
        if index == 2 {
            items.push(Item::Divider);
        }
        items.push(if enabled {
            Item::Button(label, None, command)
        } else {
            Item::ButtonDisabled(label, None, command)
        });
    }
    widget::menu::items(&key_binds, items)
}

impl widget::menu::Action for ExternalEditorCommand<'_> {
    type Message = RepositoryAction;

    fn message(&self) -> RepositoryAction {
        RepositoryAction::OpenExternal {
            card: self.0,
            editor_id: self.1.to_owned(),
        }
    }
}

fn toolbar_group<'a>(
    controls: Vec<Element<'a, RepositoryAction>>,
) -> Element<'a, RepositoryAction> {
    crate::ui_controls::toolbar_actions(controls)
}

/// Dedicated content toolbar, mounted separately from tabs and the scroll viewport.
pub fn selected_file_toolbar(
    card: CardId,
    runtime: &RepositoryRuntime,
) -> Option<Element<'_, RepositoryAction>> {
    selected_file_toolbar_with(
        card,
        runtime,
        None,
        &crate::shortcut_hints::EditorChords::default(),
    )
}

/// [`selected_file_toolbar`] with a shell's own control group at its trailing
/// edge, such as a pull request review's file actions.
pub fn selected_file_toolbar_with<'a>(
    card: CardId,
    runtime: &'a RepositoryRuntime,
    trailing: Option<Element<'a, RepositoryAction>>,
    chords: &crate::shortcut_hints::EditorChords,
) -> Option<Element<'a, RepositoryAction>> {
    selected_file_toolbar_mapped_with(card, runtime, trailing, chords, std::convert::identity)
}

/// Compose shell actions into the file header while retaining the find strip
/// as a separate row. The shell owns its message type and its extra controls,
/// and says which chords it binds to the header's commands.
pub fn selected_file_toolbar_mapped_with<'a, M: 'a>(
    card: CardId,
    runtime: &'a RepositoryRuntime,
    trailing: Option<Element<'a, M>>,
    chords: &crate::shortcut_hints::EditorChords,
    map: impl Fn(RepositoryAction) -> M + Clone + 'a,
) -> Option<Element<'a, M>> {
    let selected = runtime.selected.as_ref()?;
    let editing = runtime.source_surface == SourceSurface::Editor
        && runtime.markdown_mode == MarkdownMode::Edit;
    // A Reload keeps its buffer on screen, and the controls around it.
    let editable = matches!(
        runtime.document,
        DocumentState::Editable(_)
            | DocumentState::Loading {
                predecessor: Some(_)
            }
    );
    // A buffer reached through a symbolic link says so in the chrome, even in
    // a standalone window whose tab already names the file: the row the
    // reader clicked is not the file their keystrokes land in, and the file
    // list will report the save against the other name.
    let linked = runtime.linked_source();
    let title = (!runtime.standalone || linked.is_some()).then(|| {
        let file_name = |path: &Path| {
            path.file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy()
                .into_owned()
        };
        // A path is told apart by its end, so it gives way at its start.
        let one_line = |text: crate::ui_controls::FadeText<'static>| {
            text.edge(crate::ui_controls::FadeEdge::Start)
        };
        let mut label: Vec<Element<'_, RepositoryAction>> = Vec::new();
        let caption = linked.map(|source| {
            if runtime.standalone {
                format!(
                    "{} \u{2192} {}",
                    file_name(&selected.path),
                    file_name(source)
                )
            } else {
                format!("\u{2192} {}", file_name(source))
            }
        });
        let caption =
            caption.map(|caption| one_line(crate::ui_controls::FadeText::caption(caption)));
        if runtime.standalone {
            label.extend(caption.map(Element::from));
        } else {
            label.push(crate::file_icon::icon(&selected.path).into());
            let path = one_line(crate::ui_controls::fade_text(
                selected.path.to_string_lossy().into_owned(),
            ));
            // The path gives way to the caption when there is one; on its
            // own it fills the slot as it always has.
            label.push(match caption {
                Some(caption) => crate::ui_controls::trailing(path, caption, space::S),
                None => path.width(Length::Fill).into(),
            });
        }
        let tooltip = match linked {
            Some(source) => format!("{} \u{2192} {}", selected.path.display(), source.display()),
            None => selected.path.to_string_lossy().into_owned(),
        };
        widget::container(crate::interaction::tooltip(
            widget::row::with_children(label)
                .spacing(space::S)
                .align_y(Alignment::Center)
                .width(Length::Fill),
            tooltip,
        ))
        .width(Length::FillPortion(1))
        .max_width(220)
    });
    // Noneditable and failed files
    // still expose file information, so inspecting a binary diff is reversible.
    //
    // A file still on its way is shown as the text it almost always is, Edit
    // selected and nothing pressable, rather than as file information for a
    // moment.
    let opening = matches!(
        runtime.document,
        DocumentState::Loading { predecessor: None }
    );
    let file_information =
        !editable && !opening && !matches!(runtime.document, DocumentState::Image { .. });
    let preview = icon_button(
        Icon::Preview,
        if file_information {
            "View file information"
        } else {
            "Preview file"
        },
    )
    .selected(
        runtime.source_surface == SourceSurface::Editor
            && (!editable || !editing)
            && (file_information || runtime.offers_markdown_mode(true)),
    )
    .on_press_maybe(
        (if file_information {
            !runtime.is_saving()
        } else {
            runtime.can_apply_markdown_mode(true)
        })
        .then(|| {
            if file_information {
                RepositoryAction::ApplySourceSurface { card, diff: false }
            } else {
                RepositoryAction::ApplyMarkdownMode {
                    card,
                    preview: true,
                }
            }
        }),
    );
    let preview = if editable {
        preview
    } else {
        preview.id(focus_restore_id(card))
    };
    let edit = icon_button(Icon::Edit, "Edit file")
        .selected((editable || opening) && editing)
        .on_press_maybe(runtime.can_apply_markdown_mode(false).then(|| {
            RepositoryAction::ApplyMarkdownMode {
                card,
                preview: false,
            }
        }));
    let edit = if editable {
        edit.id(focus_restore_id(card))
    } else {
        edit
    };
    let mut modes = vec![preview.into(), edit.into()];
    // A folder without Git has nothing to compare against, ever: an inactive
    // Diff there would only promise a view this pane can never open.
    if !runtime.directory_only {
        modes.push(
            icon_button(Icon::Diff, "View diff")
                .selected(runtime.source_surface == SourceSurface::Diff && runtime.can_show_diff())
                .on_press_maybe(
                    runtime
                        .can_show_diff()
                        .then(|| RepositoryAction::ApplySourceSurface { card, diff: true }),
                )
                .into(),
        );
    }
    let mut controls: Vec<Element<'_, RepositoryAction>> =
        vec![crate::ui_controls::segmented_controls(modes)];
    // File actions stay mounted whether or not they can run: an inactive
    // icon renders muted but keeps its tooltip, so the toolbar never jumps
    // around as edits, saves, and staging change what is available. What a
    // pane can never do, such as staging in a folder without Git, is absent.
    let mut document_actions = Vec::new();
    let mut note_save_as = None;
    // A file on its way keeps Discard and Save in place, inactive, so the
    // controls after them don't shift left and back as each file opens.
    if editable || matches!(runtime.document, DocumentState::Loading { .. }) {
        document_actions.push(
            icon_button(
                Icon::RevertFile,
                crate::interaction::RichTip::new("Discard unsaved edits").row(
                    crate::interaction::TipRow::shortcut(
                        "Undo restores them",
                        format!("{}+Z", cagents::settings::ModifierNames::CURRENT.primary),
                    ),
                ),
            )
            .on_press_maybe(
                runtime
                    .can_discard_edits()
                    .then(|| RepositoryAction::DiscardEdits { card }),
            )
            .into(),
        );
        // A note is saved from its buffer, so a write of it under way does
        // not hold Save as back.
        let save_as = (runtime.note && matches!(runtime.document, DocumentState::Editable(_)))
            .then_some(RepositoryAction::Save {
                card,
                overwrite: false,
            });
        controls.push(if runtime.note {
            icon_button(Icon::Save, "Save as…")
                .chord(chords.save.clone())
                .on_press_maybe(save_as.clone())
                .into()
        } else {
            icon_button(
                Icon::Save,
                if runtime.is_saving() {
                    "Saving file…"
                } else if runtime.is_dirty() {
                    "Save unsaved changes"
                } else {
                    "Save file"
                },
            )
            .chord(chords.save.clone())
            .selected(runtime.is_dirty())
            .on_press_maybe(runtime.can_save().then(|| RepositoryAction::Save {
                card,
                overwrite: false,
            }))
            .into()
        });
        // A note's only way to a file of its own is also listed by name
        // among the file actions, where a menu of them would put it.
        if runtime.note {
            note_save_as = Some(
                widget::button::text("Save as…")
                    .leading_icon(Icon::Save)
                    .on_press_maybe(save_as)
                    .into(),
            );
        }
    }
    // Stage and unstage follow the file the buffer is. On a symbolic link
    // that is the target's row, or nothing when that row has no changes.
    let subject = runtime.subject_file();
    let staged = subject.as_ref().is_some_and(|file| file.staged);
    let unstaged = subject.as_ref().is_some_and(|file| file.unstaged);
    for &(stage, icon, label) in staging_choices(runtime) {
        let has_changes = if stage { unstaged } else { staged };
        document_actions.push(
            icon_button(icon, label)
                .on_press_maybe(
                    (has_changes
                        && !runtime.mutation_refresh_pending
                        && !runtime.blocks_navigation())
                    .then(|| RepositoryAction::StageSelected { card, stage }),
                )
                .into(),
        );
    }
    if !document_actions.is_empty() {
        controls.push(toolbar_group(document_actions));
    }
    // Diff navigation follows the file it compares: view modes, file
    // actions, then diff scope.
    if !runtime.directory_only && !runtime.reviews_pull_request() {
        controls.push(diff_basis_controls(card, runtime));
    }
    if runtime.source_surface == SourceSurface::Diff {
        controls.push(diff_review_controls(card, runtime, chords));
    }
    if editing && runtime.lsp_document.is_some() {
        let errors = runtime
            .language
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.severity == crate::lsp::LspSeverity::Error)
            .count();
        let warnings = runtime
            .language
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.severity == crate::lsp::LspSeverity::Warning)
            .count();
        controls.push(crate::interaction::tooltip(
            widget::button::custom(crate::design::caption(format!(
                "{errors} errors · {warnings} warnings"
            )))
            .name(format!(
                "Show problems: {errors} errors, {warnings} warnings"
            ))
            .class(crate::ui_controls::control_style(false, None))
            .on_press(RepositoryAction::Language {
                card,
                action: EditorLspAction::Diagnostics,
            }),
            "Show problems",
        ));
    }
    let mut secondary = Vec::new();
    if !runtime.standalone
        && let Some(editor) = runtime.external_editors.first()
    {
        let icon = |editor: &crate::sidebar::SidebarEditor| {
            if Path::new(&editor.icon).is_absolute() {
                widget::icon::from_path(PathBuf::from(&editor.icon))
            } else {
                widget::icon::from_name(editor.icon.clone()).handle()
            }
        };
        let button = icon_button(
            icon(editor),
            format!("Open in {} · right-click for other editors", editor.name),
        )
        .on_press_maybe(runtime.can_open_external().then(|| {
            RepositoryAction::OpenExternal {
                card,
                editor_id: editor.id.clone(),
            }
        }));
        if runtime.is_saving() {
            secondary.push(button.into());
        } else {
            let entries = runtime
                .external_editors
                .iter()
                .map(|editor| {
                    widget::menu::Item::Button(
                        editor.name.clone(),
                        Some(icon(editor)),
                        ExternalEditorCommand(card, editor.id.as_str()),
                    )
                })
                .collect();
            secondary.push(crate::interaction::context_menu(
                button,
                widget::menu::items(&HashMap::new(), entries),
            ));
        }
    }
    // The common commands stay visible. File, comparison, review and external
    // editor commands use a popover rather than clipping an icon rail.
    let primary_count = if editable { 2 } else { 1 };
    let mut overflow: Vec<_> = note_save_as.into_iter().collect();
    overflow.extend(controls.drain(primary_count..));
    overflow.extend(secondary);
    overflow.extend(language_choice(card, runtime));
    let more = icon_button(Icon::More, "More file actions")
        .id(toolbar_overflow_id(card))
        .selected(runtime.toolbar_overflow_open)
        .on_press(RepositoryAction::ToggleToolbarOverflow { card });
    controls.push(crate::ui_controls::popover(
        more,
        runtime.toolbar_overflow_open.then(|| {
            widget::container(
                widget::column::with_children(overflow)
                    .spacing(crate::design::TOOLBAR_GROUP_SPACING),
            )
            .padding(crate::design::TOOLBAR_INSET)
            .into()
        }),
        widget::popover::Position::Bottom,
        crate::ui_controls::Close::new(
            RepositoryAction::CloseToolbarOverflow { card },
            toolbar_overflow_id(card),
            move |opener| RepositoryAction::DismissToolbarOverflow { card, opener },
        ),
    ));
    let actions = widget::row::with_children(controls)
        .spacing(crate::design::TOOLBAR_GROUP_SPACING)
        .align_y(Alignment::Center)
        .height(crate::design::HEADER_CONTENT_HEIGHT);
    let mut header = Vec::with_capacity(3);
    if let Some(title) = title {
        let title: Element<'a, RepositoryAction> = title.into();
        header.push(title.map(map.clone()));
    }
    let actions: Element<'a, RepositoryAction> = actions.into();
    header.push(actions.map(map.clone()));
    header.extend(trailing);
    let toolbar = widget::container(
        widget::row::with_children(header)
            .spacing(crate::design::TOOLBAR_GROUP_SPACING)
            .align_y(Alignment::Center)
            .width(Length::Fill),
    )
    .padding([0.0, crate::design::TOOLBAR_INSET])
    .height(crate::design::HEADER_CONTENT_HEIGHT)
    .align_y(Alignment::Center)
    .width(Length::Fill);
    // The strip is mounted here rather than beside the buffer because it is
    // a subordinate row of this editor's chrome, not a surface of its own:
    // it must sit under the toolbar and directly above the text it searches.
    let Some(find) = find_strip(card, runtime) else {
        return Some(toolbar.into());
    };
    Some(
        widget::column::with_children(vec![toolbar.into(), find.map(map)])
            .width(Length::Fill)
            .into(),
    )
}

/// Stage and unstage, where the pane has an index to move the file's changes
/// into and out of: not in a folder without Git, and not in a pull request
/// review, whose changes are commits rather than the worktree's.
fn staging_choices(runtime: &RepositoryRuntime) -> &'static [(bool, Icon, &'static str)] {
    if runtime.directory_only || runtime.reviews_pull_request() {
        &[]
    } else {
        &[
            (true, Icon::Plus, "Stage file changes"),
            (false, Icon::Minus, "Unstage file changes"),
        ]
    }
}

/// "Language" for a buffer its name does not type: whether its preview and
/// highlighting follow its content, or the language the reader settled on.
fn language_choice(
    card: CardId,
    runtime: &RepositoryRuntime,
) -> Option<Element<'_, RepositoryAction>> {
    let (markdown, chosen) = runtime.language_offer()?;
    let enabled = !runtime.is_saving();
    // While a choice stands, the buffer reads as the choice rather than as
    // what was detected, so only Automatic itself can say what that is.
    let automatic = match chosen {
        None if markdown => "Detect from the content (now Markdown)",
        None => "Detect from the content (now plain text)",
        Some(_) => "Detect from the content",
    };
    let choices = [
        (None, "Automatic", automatic),
        (
            Some(DocumentLanguage::Markdown),
            "Markdown",
            "Always Markdown",
        ),
        (
            Some(DocumentLanguage::PlainText),
            "Plain text",
            "Always plain text",
        ),
    ];
    let buttons = choices
        .into_iter()
        .map(|(language, label, tooltip)| {
            let selected = chosen == language;
            crate::ui_controls::Segment::new(label, selected)
                .name(format!("Language: {label}"))
                .tooltip(tooltip)
                .on_press_maybe(
                    enabled.then_some(RepositoryAction::ChooseLanguage { card, language }),
                )
        })
        .collect();
    Some(
        widget::row::with_children(vec![
            crate::design::caption("Language").into(),
            crate::ui_controls::segmented_compact(buttons),
        ])
        .spacing(space::S)
        .align_y(Alignment::Center)
        .into(),
    )
}

/// The find strip, while find is open over a buffer that is on screen.
fn find_strip<'a>(
    card: CardId,
    runtime: &'a RepositoryRuntime,
) -> Option<Element<'a, RepositoryAction>> {
    if !runtime.find_open || !runtime.find_available() {
        return None;
    }
    // Over the preview, Find reads the rendered text: there is nothing there
    // to replace, and no buffer selection to search within.
    let preview = runtime.preview_surface_visible();
    let (index, total, error) = if preview {
        (
            runtime.preview_find.current(),
            runtime.preview_find.total(),
            runtime.preview_find.error(),
        )
    } else {
        (
            runtime.find_index,
            runtime.find_total,
            runtime.find_error.as_deref(),
        )
    };
    let matched = total != 0;
    let mut row: Vec<Element<'a, RepositoryAction>> = Vec::new();
    if !preview {
        row.push(
            icon_button(Icon::Search, "Find and replace")
                .selected(runtime.replace_open)
                .on_press(RepositoryAction::ToggleReplace { card })
                .into(),
        );
    }
    row.push(crate::interaction::focused_key(
        crate::ui_controls::field::search("Find in file", &runtime.find_query)
            .id(find_focus_id(card))
            .on_input(move |query| RepositoryAction::FindQueryChanged { card, query })
            .on_focus(RepositoryAction::FindInputFocus {
                card,
                focused: true,
            })
            .on_unfocus(RepositoryAction::FindInputFocus {
                card,
                focused: false,
            })
            .width(Length::Fill),
        move |event| {
            let keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(key),
                modifiers,
                ..
            } = event
            else {
                return None;
            };
            match key {
                keyboard::key::Named::Escape => Some(RepositoryAction::CloseFind { card }),
                keyboard::key::Named::Enter
                    if !modifiers.control() && !modifiers.alt() && !modifiers.logo() =>
                {
                    Some(if modifiers.shift() {
                        RepositoryAction::FindPrevious { card }
                    } else {
                        RepositoryAction::FindNext { card }
                    })
                }
                _ => None,
            }
        },
    ));
    // A count is read off the cache the search filled in; an empty query has
    // not searched for anything and says nothing rather than "No results".
    if !runtime.find_query.is_empty() {
        row.push(
            crate::design::caption(if error.is_some() {
                "Invalid expression".into()
            } else if !preview && runtime.find_cache.as_ref() != runtime.wanted_find().as_ref() {
                "Searching…".to_owned()
            } else if matched {
                format!("{} of {}", index + 1, total)
            } else {
                "No results".to_owned()
            })
            .into(),
        );
    }
    for (icon, label, action) in [
        (
            Icon::ChevronUp,
            crate::interaction::find_tips::previous(),
            RepositoryAction::FindPrevious { card },
        ),
        (
            Icon::ChevronDown,
            crate::interaction::find_tips::next(),
            RepositoryAction::FindNext { card },
        ),
    ] {
        row.push(
            icon_button(icon, label)
                .on_press_maybe(matched.then_some(action))
                .into(),
        );
    }
    row.push(
        icon_button(Icon::Close, crate::interaction::find_tips::close())
            .on_press(RepositoryAction::CloseFind { card })
            .into(),
    );
    let find = widget::row::with_children(row)
        .spacing(space::S)
        .align_y(Alignment::Center)
        .width(Length::Fill);
    let mut strips: Vec<Element<'a, RepositoryAction>> = vec![find.into()];
    let mut options = vec![crate::ui_controls::find_options(
        runtime.find_options.case_sensitive,
        runtime.find_options.regex,
        runtime.find_options.whole_word,
        move |option, enabled| RepositoryAction::FindOptionsChanged {
            card,
            option,
            enabled,
        },
    )];
    if preview {
        strips.push(
            widget::row::with_children(options)
                .spacing(space::S)
                .align_y(Alignment::Center)
                .into(),
        );
        if let Some(error) = error {
            strips.push(find_error(error));
        }
        return Some(
            widget::container(widget::column::with_children(strips))
                .padding([0.0, space::M])
                .width(Length::Fill)
                .into(),
        );
    }
    let selection_enabled =
        runtime.find_selection.is_some() || runtime.find_selection_candidate.is_some();
    let selection =
        crate::ui_controls::field::checkbox(runtime.find_selection.is_some()).label("Selection");
    options.push(if selection_enabled {
        crate::interaction::tooltip(
            selection
                .on_toggle(move |enabled| RepositoryAction::FindSelectionChanged { card, enabled }),
            "Search the selection captured when enabled",
        )
    } else {
        // Nothing is selected to search within.
        crate::interaction::disabled_tooltip(
            selection.description(FIND_SELECTION_UNAVAILABLE),
            FIND_SELECTION_UNAVAILABLE,
        )
    });
    strips.push(
        widget::row::with_children(options)
            .spacing(space::S)
            .align_y(Alignment::Center)
            .into(),
    );
    if let Some(error) = error {
        strips.push(find_error(error));
    }
    if runtime.find_replacement.is_some() {
        strips.push(
            widget::text::body("Preparing replacements… You can keep editing to cancel.")
                .size(12)
                .into(),
        );
    }
    if runtime.replace_open {
        strips.push(
            widget::row::with_children(vec![
                crate::interaction::focused_key(
                    crate::ui_controls::field::text("Replace with", &runtime.replace_query)
                        .id(replace_focus_id(card))
                        .on_focus(RepositoryAction::ReplaceInputFocus { card })
                        .on_input(move |query| RepositoryAction::ReplaceQueryChanged {
                            card,
                            query,
                        })
                        .width(Length::Fill),
                    move |event| replace_field_key(card, event),
                ),
                {
                    let preserve =
                        crate::ui_controls::field::checkbox(runtime.replace_preserve_case)
                            .label("Preserve case");
                    if runtime.find_options.regex {
                        crate::interaction::disabled_tooltip(
                            preserve.description(PRESERVE_CASE_UNAVAILABLE),
                            PRESERVE_CASE_UNAVAILABLE,
                        )
                    } else {
                        crate::interaction::tooltip(
                            preserve.on_toggle(move |enabled| {
                                RepositoryAction::PreserveCaseChanged { card, enabled }
                            }),
                            "Keep each matched word's upper, lower or title case",
                        )
                    }
                },
                crate::interaction::tooltip(
                    crate::ui_controls::button::secondary("Replace").on_press_maybe(
                        (matched && !runtime.is_saving() && runtime.find_replacement.is_none())
                            .then_some(RepositoryAction::ReplaceMatch { card, all: false }),
                    ),
                    crate::interaction::find_tips::replace(),
                ),
                crate::interaction::tooltip(
                    crate::ui_controls::button::secondary("Replace all").on_press_maybe(
                        (matched && !runtime.is_saving() && runtime.find_replacement.is_none())
                            .then_some(RepositoryAction::ReplaceMatch { card, all: true }),
                    ),
                    crate::interaction::find_tips::replace_all(),
                ),
            ])
            .spacing(space::S)
            .align_y(Alignment::Center)
            .into(),
        );
    }
    Some(
        widget::container(widget::column::with_children(strips))
            .padding([0.0, space::M])
            .width(Length::Fill)
            .into(),
    )
}

/// Keys the Replace field answers while it has the keyboard: Enter replaces
/// the current match, Ctrl+Enter or Ctrl+Alt+Enter (Cmd on macOS) replaces
/// every match, Shift+Enter steps back like it does in the Find field, and
/// Escape closes Find.
fn replace_field_key(card: CardId, event: &keyboard::Event) -> Option<RepositoryAction> {
    let keyboard::Event::KeyPressed {
        key: keyboard::Key::Named(key),
        modifiers,
        ..
    } = event
    else {
        return None;
    };
    match key {
        keyboard::key::Named::Escape => Some(RepositoryAction::CloseFind { card }),
        keyboard::key::Named::Enter if modifiers.shift() => {
            (!modifiers.control() && !modifiers.alt() && !modifiers.logo())
                .then_some(RepositoryAction::FindPrevious { card })
        }
        keyboard::key::Named::Enter if modifiers.control() || modifiers.logo() => {
            Some(RepositoryAction::ReplaceMatch { card, all: true })
        }
        keyboard::key::Named::Enter if !modifiers.alt() => {
            Some(RepositoryAction::ReplaceMatch { card, all: false })
        }
        _ => None,
    }
}

fn find_error<'a>(error: &str) -> Element<'a, RepositoryAction> {
    widget::text::body(format!("Find: {error}"))
        .size(12)
        .class(cosmic::theme::Text::Custom(crate::design::destructive_text))
        .into()
}

fn selected_file_view<'a>(
    card: CardId,
    runtime: &'a RepositoryRuntime,
    review: Option<&'a crate::pull_request_review::State>,
) -> Element<'a, RepositoryAction> {
    match runtime.source_surface {
        SourceSurface::Editor => editor_surface(card, runtime),
        SourceSurface::Diff => diff_surface(card, runtime, review),
    }
}

fn local_file_error_detail(path: &Path, error: impl std::fmt::Display) -> String {
    format!("{} on this device: {error}", path.display())
}

fn editor_surface(card: CardId, runtime: &RepositoryRuntime) -> Element<'_, RepositoryAction> {
    let content = match &runtime.document {
        DocumentState::None => information_state(
            "No file selected",
            "Choose a file from the repository list.",
        ),
        // A Reload keeps the buffer it may replace on screen, as it was,
        // until the file is read: the reader's place and the editor's
        // layout stay put rather than flashing through a spinner.
        DocumentState::Loading {
            predecessor: Some(document),
        } => editable_document_view(card, runtime, document),
        DocumentState::Loading { predecessor: None } => loading(),
        DocumentState::Failed { path, message } => {
            let name = path.file_name().unwrap_or(path.as_os_str());
            information_state(
                format!("Could not open {}", name.to_string_lossy()),
                message,
            )
        }
        DocumentState::ReadOnly { path, reason } => read_only_state(path, reason),
        DocumentState::Editable(document) => editable_document_view(card, runtime, document),
        DocumentState::Image {
            image,
            file_bytes,
            zoom,
            source: _,
        } => image_document_view(card, image, *file_bytes, *zoom),
        DocumentState::Pdf {
            source: _,
            path: _,
            pages,
            page,
            tone,
            zoom,
            handle,
            width,
            height,
            points_wide,
            rendering,
            message,
            chosen_tone: _,
        } => pdf_document_view(
            card,
            *pages,
            PdfView {
                page: *page,
                tone: *tone,
                zoom: *zoom,
            },
            handle,
            *width,
            *height,
            *points_wide,
            rendering.is_some(),
            message,
        ),
    };
    // The content first, so a notice under it never moves its text.
    let mut rows = vec![content];
    if let Some(error) = runtime
        .document_watch
        .as_ref()
        .and_then(DocumentWatch::error)
    {
        rows.push(
            widget::row::with_children(vec![
                crate::design::body(format!("Live updates unavailable: {error}"))
                    .width(Length::Fill)
                    .into(),
                icon_button(Icon::Refresh, "Retry live updates")
                    .on_press(RepositoryAction::RetryDocumentWatch { card })
                    .into(),
            ])
            .spacing(space::S)
            .into(),
        );
    }
    widget::column::with_children(rows)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

/// A raster or SVG image with fit/zoom controls, visible dimensions, and
/// seamless GPU-safe tiled rendering.
fn image_document_view<'a>(
    card: CardId,
    image: &'a crate::image_surface::TiledImage,
    file_bytes: u64,
    zoom: crate::editor::ImageZoom,
) -> Element<'a, RepositoryAction> {
    let metadata = if file_bytes > 0 {
        format!(
            "{} × {} · {}",
            image.width,
            image.height,
            crate::image_surface::format_byte_size(file_bytes)
        )
    } else {
        format!("{} × {}", image.width, image.height)
    };

    let mode_button = |label: &'static str,
                       tip: &'static str,
                       target: crate::editor::ImageZoom|
     -> Element<'a, RepositoryAction> {
        let selected = zoom == target;
        crate::interaction::tooltip(
            widget::button::custom(
                widget::container(
                    crate::design::caption(label).wrapping(iced::widget::text::Wrapping::None),
                )
                .height(Length::Fill)
                .align_y(Alignment::Center),
            )
            .padding([0.0, space::S])
            .height(crate::design::COMPACT_CONTROL_SIZE)
            .class(crate::ui_controls::control_style(selected, None))
            .on_press(RepositoryAction::ImageZoom { card, zoom: target }),
            tip,
        )
    };

    let modes = crate::ui_controls::segmented_controls(vec![
        mode_button(
            "Fit",
            "Fit entire image in view",
            crate::editor::ImageZoom::Fit,
        ),
        mode_button(
            "Fit width",
            "Fit image width to the pane and scroll vertically",
            crate::editor::ImageZoom::FitWidth,
        ),
        mode_button(
            "100%",
            "View at actual pixel size (100%)",
            crate::editor::ImageZoom::actual(),
        ),
    ]);

    let step = |to: Option<crate::editor::ImageZoom>, glyph: Icon, label: &'static str| {
        icon_button(glyph, label)
            .on_press_maybe(to.map(|zoom| RepositoryAction::ImageZoom { card, zoom }))
    };

    let controls: Vec<Element<'a, RepositoryAction>> = vec![
        crate::design::caption(metadata)
            .width(Length::Fill)
            .wrapping(iced::widget::text::Wrapping::None)
            .into(),
        modes,
        step(zoom.smaller(), Icon::ZoomOut, "Zoom out").into(),
        crate::interaction::tooltip(
            widget::container(
                crate::design::body(zoom.label())
                    .width(Length::Fill)
                    .center(),
            )
            .width(Length::Fixed(ZOOM_LABEL_WIDTH)),
            "Current image zoom",
        ),
        step(zoom.larger(), Icon::ZoomIn, "Zoom in").into(),
    ];

    widget::column::with_children(vec![
        widget::container(
            widget::row::with_children(controls)
                .spacing(space::XS)
                .align_y(Alignment::Center)
                .width(Length::Fill),
        )
        .padding([0.0, space::M])
        .height(crate::design::DENSE_ROW_HEIGHT)
        .align_y(Alignment::Center)
        .width(Length::Fill)
        .into(),
        image_surface_view(image.clone(), zoom),
    ])
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

fn image_surface_view(
    image: crate::image_surface::TiledImage,
    zoom: crate::editor::ImageZoom,
) -> Element<'static, RepositoryAction> {
    let surface = crate::image_surface::TiledImageSurface::new(image, zoom);
    match zoom {
        crate::editor::ImageZoom::Fit => widget::container(surface)
            .padding(space::M)
            .width(Length::Fill)
            .height(Length::Fill)
            .into(),
        crate::editor::ImageZoom::FitWidth => {
            let sheet = widget::container(surface)
                .padding(crate::design::with_vertical_rail(iced::Padding::from(
                    crate::design::BORDER_WIDTH,
                )))
                .width(Length::Fill);
            widget::container(
                widget::scrollable(sheet)
                    .direction(iced::widget::scrollable::Direction::Vertical(
                        crate::design::scrollbar(),
                    ))
                    .width(Length::Fill)
                    .height(Length::Fill),
            )
            .padding(space::M)
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
        }
        crate::editor::ImageZoom::Scaled(_) => {
            let sheet = widget::container(surface).padding(crate::design::with_both_rails(
                iced::Padding::from(crate::design::BORDER_WIDTH),
            ));
            widget::container(
                widget::scrollable(sheet)
                    .direction(iced::widget::scrollable::Direction::Both {
                        vertical: crate::design::scrollbar(),
                        horizontal: crate::design::scrollbar(),
                    })
                    .width(Length::Fill)
                    .height(Length::Fill),
            )
            .padding(space::M)
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
        }
    }
}

/// A paged document: the page, and the controls for moving through it.
///
/// The page counter is a label rather than a field because a reader turning
/// pages wants the next one, not a number entry; `Home` and `End` reach the
/// ends in one press through the first and last controls.
#[allow(clippy::too_many_arguments)]
fn pdf_document_view<'a>(
    card: CardId,
    pages: usize,
    view: PdfView,
    handle: &iced::widget::image::Handle,
    width: u32,
    height: u32,
    points_wide: f32,
    rendering: bool,
    message: &'a Option<String>,
) -> Element<'a, RepositoryAction> {
    let PdfView { page, tone, zoom } = view;
    let inverted = matches!(tone, crate::editor::PdfTone::Inverted { .. });
    let turn = |to: usize, glyph: Icon, label: &'static str, enabled: bool| {
        icon_button(glyph, label).on_press_maybe(enabled.then(|| RepositoryAction::PdfPage {
            card,
            page: to,
            tone,
            zoom,
        }))
    };
    // A one-page document has no pages to turn, so it draws no "1 / 1"
    // among four controls that could never be pressed.
    let mut controls: Vec<Element<'a, RepositoryAction>> = Vec::with_capacity(12);
    if pages > 1 {
        controls.extend([
            turn(0, Icon::First, "First page", page > 0).into(),
            turn(
                page.saturating_sub(1),
                Icon::ChevronLeft,
                "Previous page",
                page > 0,
            )
            .into(),
            crate::design::body(format!("{} / {pages}", page + 1)).into(),
            turn(page + 1, Icon::ChevronRight, "Next page", page + 1 < pages).into(),
            turn(pages - 1, Icon::Last, "Last page", page + 1 < pages).into(),
        ]);
    }
    // The status sits on the flexible gap's left, so that a render starting or
    // landing cannot move the controls on its right. The zoom controls are the
    // ones a reader presses repeatedly, and a caption appearing beneath the
    // cursor between two presses would put the second press on a different
    // control.
    //
    // A caption takes the gap rather than its own width, because a row lays
    // out its rigid children against what the ones before them left: a long
    // failure message sized to its text would leave the controls after it
    // nothing and collapse them to nothing at all.
    let caption = |text: String| {
        crate::design::caption(text)
            .width(Length::Fill)
            .wrapping(iced::widget::text::Wrapping::None)
    };
    if let Some(message) = message {
        controls.push(caption(message.clone()).into());
    } else if rendering {
        controls.push(caption("Rendering…".to_owned()).into());
    } else {
        controls.push(iced::widget::Space::new().width(Length::Fill).into());
    }
    let step = |to: Option<crate::editor::PdfZoom>, glyph: Icon, label: &'static str| {
        icon_button(glyph, label)
            .on_press_maybe(to.map(|zoom| RepositoryAction::PdfZoom { card, zoom }))
    };
    controls.push(step(zoom.smaller(), Icon::ZoomOut, "Draw the page smaller").into());
    controls.push(crate::interaction::tooltip(
        // A fixed width, because the label is between the two controls a
        // reader presses repeatedly and "Fit", "50%" and "125%" are three
        // different widths. The text fills that width so that it is the
        // label rather than the box that is centred on.
        widget::container(
            crate::design::body(
                zoom.percent()
                    .map_or_else(|| "Fit".to_owned(), |percent| format!("{percent}%")),
            )
            .width(Length::Fill)
            .center(),
        )
        .width(Length::Fixed(ZOOM_LABEL_WIDTH)),
        "How large the page is drawn, against the size it would print",
    ));
    controls.push(step(zoom.larger(), Icon::ZoomIn, "Draw the page larger").into());
    controls.push(
        // Enabled even while fitted, because this is the mode the viewer is
        // in rather than an action: pressing it again asks for what is already
        // drawn, which the update rejects, and staying enabled is what lets
        // the selected surface say that fitting is what the size means now.
        icon_button(Icon::ZoomFit, "Fit the page to the pane")
            .selected(zoom.is_fit())
            .on_press(RepositoryAction::PdfZoom {
                card,
                zoom: crate::editor::PdfZoom::Fit,
            })
            .into(),
    );
    controls.push(
        icon_button(
            if inverted {
                Icon::Brightness
            } else {
                Icon::Night
            },
            if inverted {
                "Show the document's own colors"
            } else {
                "Adapt the document to a dark surface"
            },
        )
        .selected(inverted)
        .on_press(RepositoryAction::PdfTone {
            card,
            tone: if inverted {
                crate::editor::PdfTone::Original
            } else {
                // Deliberately re-read rather than remembered: the reader
                // may have changed their theme since the page was opened.
                pdf_tone_inverted(&cosmic::theme::active())
            },
        })
        .into(),
    );
    widget::column::with_children(vec![
        widget::container(
            widget::row::with_children(controls)
                .spacing(space::XS)
                .align_y(Alignment::Center)
                .width(Length::Fill),
        )
        .padding([0.0, space::M])
        .height(crate::design::DENSE_ROW_HEIGHT)
        .align_y(Alignment::Center)
        .width(Length::Fill)
        .into(),
        crate::interaction::tooltip(
            widget::container(pdf_page_surface(
                handle.clone(),
                zoom,
                points_wide,
                width,
                height,
            ))
            .padding(space::M)
            .width(Length::Fill)
            .height(Length::Fill),
            format!("Page {} of {pages}, {width} × {height} pixels", page + 1),
        ),
    ])
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

/// The sheet the page is drawn on.
///
/// At `PdfZoom::Fit` the page fills the pane's width and scrolls, rather than
/// being shrunk to fit its height: a document is read a column at a time, and
/// a whole page scaled into a wide pane is too small to read. Every other step
/// is a fraction of the page's printed width, so nothing here measures the
/// pane. Measuring it would mean `Responsive`, which implements no
/// `a11y_nodes` and would take this region's scroll view and image out of the
/// accessibility tree.
fn pdf_page_surface(
    handle: iced::widget::image::Handle,
    zoom: crate::editor::PdfZoom,
    points_wide: f32,
    raster_width: u32,
    raster_height: u32,
) -> Element<'static, RepositoryAction> {
    let drawn = zoom.logical_width(points_wide).map(|width| {
        // Both axes are stated, at the raster's own aspect, so that
        // `ContentFit::Contain` fills the box exactly whichever way it has to
        // scale and the hairline sits on the paper rather than around a
        // letterboxed image. Left to `Length::Shrink` the height would
        // collapse to the raster's pixel height, which is the wrong shape for
        // any page drawn wider than it was rendered.
        let height = width * raster_height.max(1) as f32 / raster_width.max(1) as f32;
        (width, height)
    });
    let sheet = widget::container(
        iced::widget::image(handle)
            .content_fit(iced::ContentFit::Contain)
            .width(drawn.map_or(Length::Fill, |(width, _)| Length::Fixed(width)))
            .height(drawn.map_or(Length::Shrink, |(_, height)| Length::Fixed(height))),
    )
    // A hairline around the sheet, because a recolored page is close in tone
    // to the surface behind it and a reader needs to see where the paper ends.
    .class(cosmic::theme::Container::Custom(Box::new(page_edge)));
    // Both rails are reserved rather than left to float, because a thumb over
    // the page is a thumb over the text the reader zoomed in to read. A page
    // drawn at a fixed size may need either axis, so a scrollable that can
    // move on both is used whenever the size is the reader's choice. As in the
    // removed-lines pane, the reservation is an inset on the content and the
    // thumbs are anchored to the viewport, so it clears a thumb whenever the
    // other axis is at its end and only narrows the overlap elsewhere.
    //
    // The page's top left corner stays at the pane's, at every size the reader
    // chooses. Centring a page narrower than the pane would need the pane's
    // width, which a two-axis scrollable does not report while its content
    // fits, and it would move the page sideways as it crossed the pane's width
    // on the way in.
    let sheet = widget::container(sheet).padding(if drawn.is_some() {
        crate::design::with_both_rails(iced::Padding::ZERO)
    } else {
        crate::design::with_vertical_rail(iced::Padding::ZERO)
    });
    widget::scrollable(sheet)
        .direction(if drawn.is_some() {
            iced::widget::scrollable::Direction::Both {
                vertical: crate::design::scrollbar(),
                horizontal: crate::design::scrollbar(),
            }
        } else {
            iced::widget::scrollable::Direction::Vertical(crate::design::scrollbar())
        })
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

fn completion_row(
    card: CardId,
    runtime: &RepositoryRuntime,
    index: usize,
) -> Option<Element<'_, RepositoryAction>> {
    let item = runtime.language.completions.get(index)?;
    let target = runtime.completion_target(card, index)?;
    let key = target.native_key();
    let label = crate::design::body(&item.label).width(Length::Fill);
    let detail = crate::ui_controls::FadeText::caption(item.detail.as_deref().unwrap_or_default());
    let button = widget::button::custom(widget::column::with_children(vec![
        label.into(),
        detail.into(),
    ]))
    .class(crate::ui_controls::control_style(
        index == runtime.language.selected,
        None,
    ))
    .width(Length::Fill)
    .on_press(RepositoryAction::Language {
        card,
        action: EditorLspAction::Choose { index, target },
    });
    Some(crate::ui_controls::owned(key, button))
}

/// What the reader must know about the file on disk, and their way out.
///
/// A newer file the buffer could not take gets the labelled choice: Reload
/// (an edit the reader can undo), Compare, or Keep mine. Every other disk or
/// save problem says what happened beside the one or two commands that
/// resolve it.
fn disk_notice<'a>(
    card: CardId,
    runtime: &'a RepositoryRuntime,
    document: &'a EditorDocument,
) -> Option<Element<'a, RepositoryAction>> {
    use crate::ui_controls::button;
    // The reader chose Reload, and the read answers the notice: taken, it
    // clears it, and refused, it says why in its place.
    if runtime.retains_reload_buffer() {
        return None;
    }
    let choosable = !runtime.is_saving() && !runtime.has_editor_recovery();
    let reload = (!runtime.is_saving()).then_some(RepositoryAction::Reload { card });
    let (heading, detail, actions): (Option<&str>, &str, Vec<Element<'a, RepositoryAction>>) =
        if let Some(version) = &document.disk_version {
            let comparing = runtime.current_disk_comparison().is_some();
            let reload = choosable.then_some(RepositoryAction::Reload { card });
            // A save that failed for its own reason, not because of this
            // newer file, still needs saying.
            let save_error = document
                .error
                .as_deref()
                .filter(|error| !document.error_from_document_watch && *error != SAVE_CONFLICT);
            // Autosave is only worth mentioning to someone who has it on.
            let (heading, detail) = match (version.undone, runtime.auto_save) {
                (true, true) => (
                    "Undid a change from disk",
                    "Your text no longer matches the file on disk, and autosave is paused until you choose. Reload takes the file on disk; Keep mine saves this text over it.",
                ),
                (true, false) => (
                    "Undid a change from disk",
                    "Your text no longer matches the file on disk. Reload takes the file on disk; Keep mine lets your next save replace it.",
                ),
                (false, true) => (
                    "Changed on disk",
                    "Your unsaved edits are kept, and autosave is paused until you choose. Reload takes the new version, and you can undo it.",
                ),
                (false, false) => (
                    "Changed on disk",
                    "Your unsaved edits are kept. Reload takes the new version, and you can undo it.",
                ),
            };
            (
                Some(heading),
                save_error.unwrap_or(detail),
                vec![
                    button::primary("Reload")
                        .description("Replace your edits with the file on disk")
                        .on_press_maybe(reload)
                        .into(),
                    button::secondary("Compare")
                        .instead("Hide comparison", comparing)
                        .description("Show how your edits differ from the file on disk")
                        .on_press(RepositoryAction::CompareWithDisk { card })
                        .into(),
                    button::secondary("Keep mine")
                        .description("Keep your edits; the next save replaces the file on disk")
                        .on_press_maybe(
                            choosable.then_some(RepositoryAction::KeepBufferVersion { card }),
                        )
                        .into(),
                ],
            )
        } else if let Some(error) = document.error.as_deref() {
            let mut actions: Vec<Element<'a, RepositoryAction>> = Vec::new();
            if document.conflict {
                actions.push(
                    button::primary("Reload")
                        .description("Open the file as it is on disk now")
                        .on_press_maybe(reload)
                        .into(),
                );
                // Saving over a missing or unreadable file recreates it, which
                // is the reader's call.
                actions.push(
                    button::secondary("Overwrite")
                        .description("Save your edits over the file on disk")
                        .on_press_maybe(runtime.can_save().then_some(RepositoryAction::Save {
                            card,
                            overwrite: true,
                        }))
                        .into(),
                );
            }
            (None, error, actions)
        } else {
            let warning = document.durability_warning()?;
            (
                None,
                warning,
                vec![
                    button::primary("Retry save")
                        .on_press_maybe(runtime.can_save().then_some(RepositoryAction::Save {
                            card,
                            overwrite: false,
                        }))
                        .into(),
                    button::secondary("Reload").on_press_maybe(reload).into(),
                ],
            )
        };
    let text = widget::column::with_children(
        heading
            .map(|heading| crate::design::heading(heading).into())
            .into_iter()
            .chain(std::iter::once(
                crate::design::body(detail)
                    .wrapping(iced::widget::text::Wrapping::Word)
                    .into(),
            ))
            .collect::<Vec<Element<'a, RepositoryAction>>>(),
    )
    .spacing(space::XXS)
    .width(Length::Fill);
    Some(
        widget::container(
            widget::row::with_children([
                text.into(),
                widget::row::with_children(actions)
                    .spacing(space::S)
                    .align_y(Alignment::Center)
                    .into(),
            ])
            .spacing(space::M)
            .align_y(Alignment::Center),
        )
        .class(cosmic::theme::Container::Secondary)
        .padding([space::S, space::M])
        .width(Length::Fill)
        .into(),
    )
}

/// The buffer against the newer file on disk, read-only, in the comparison
/// layout the reader chose for diffs: lines only on disk are removed, lines
/// only in the buffer are added.
fn disk_comparison_view<'a>(
    _card: CardId,
    runtime: &'a RepositoryRuntime,
    comparison: &'a DiskComparison,
) -> Element<'a, RepositoryAction> {
    let (model, layout) = match &comparison.state {
        DiffState::Loading { .. } => return loading(),
        DiffState::Ready(RenderedDiff::Text { model, .. }, layout) => (model, layout),
        DiffState::Ready(RenderedDiff::Error(error), _) => {
            return information_state("Could not compare with the file on disk", error.clone());
        }
        DiffState::Ready(RenderedDiff::NoText(content), _) => return no_text_view(content),
    };
    if model.is_empty() {
        return information_state(
            "No differences",
            "Your edits and the file on disk hold the same text.",
        );
    }
    let mode = runtime.diff_mode;
    // Which side is which, in the tones the rows use: neither side is the
    // reader's mistake, so the names say where the text is, not who is right.
    let side = |label: &'static str, style: fn(&cosmic::Theme) -> iced::widget::text::Style| {
        crate::design::caption(label).class(cosmic::theme::Text::Custom(style))
    };
    let legend = widget::row::with_children([
        side("\u{2212} On disk", crate::design::removed_text).into(),
        side("+ Your text", crate::design::added_text).into(),
    ])
    .spacing(space::M)
    .padding([space::XS, space::M]);
    let rows = crate::ui_controls::responsive(move |size| {
        let typography = runtime.diff_typography();
        let gutter = typography.gutter_width(model.row_count(DiffMode::Inline));
        let code_width = typography.code_width(model);
        let geometry = DiffScrollGeometry::new(size.width, gutter, mode);
        let viewport_width = geometry.viewport_width;
        let overflow = geometry.overflow(code_width);
        let horizontal = comparison.live_horizontal().clamp(0.0, overflow);
        let rows = layout.rows(mode);
        let mut viewport = comparison.live_viewport();
        if size.height.is_finite() && size.height > 0.0 {
            viewport.height = size.height;
        }
        if viewport.height.is_finite() && viewport.height > 0.0 {
            let max_offset =
                (rows.total_height() + crate::design::SCROLLBAR_GUTTER - viewport.height).max(0.0);
            viewport.offset = viewport.offset.clamp(0.0, max_offset);
        }
        let visible = visible_diff_rows(rows, viewport);
        let palette = DiffPalette::new(&cosmic::theme::active());
        let mut children = Vec::with_capacity(visible.end - visible.start + 3);
        if visible.top_space > 0.0 {
            children.push(iced::widget::Space::new().height(visible.top_space).into());
        }
        for row in visible.start..visible.end {
            children.push(match mode {
                DiffMode::Inline => inline_diff_row_with_review(
                    model,
                    &model.inline_rows[row],
                    &palette,
                    gutter,
                    code_width,
                    horizontal,
                    None,
                    typography,
                ),
                DiffMode::Split => split_diff_row_with_review(
                    model,
                    &model.split_rows[row],
                    &palette,
                    gutter,
                    code_width,
                    horizontal,
                    None,
                    typography,
                ),
            });
        }
        if visible.bottom_space > 0.0 {
            children.push(
                iced::widget::Space::new()
                    .height(visible.bottom_space)
                    .into(),
            );
        }
        // The horizontal thumb's rail, as in `diff_model_view`.
        children.push(
            iced::widget::Space::new()
                .height(crate::design::SCROLLBAR_GUTTER)
                .into(),
        );
        let canvas = Element::new(DiffHorizontalContent {
            content: widget::column::with_children(children)
                .width(viewport_width)
                .into(),
            width: Length::Fixed(size.width + overflow),
            content_width: viewport_width,
            offset: -horizontal,
            accessible_text: None,
            viewport: Some(iced::Size::new(viewport_width, size.height)),
        });
        let scrollable = widget::scrollable(canvas)
            .direction(iced::widget::scrollable::Direction::Both {
                vertical: crate::design::scrollbar(),
                horizontal: crate::design::scrollbar(),
            })
            .id(comparison.scroll_id.clone())
            .height(Length::Fill)
            .width(Length::Fill)
            .into();
        Element::new(DiffScrollObserver {
            content: scrollable,
            policy: Some(DiffScrollPolicy::new(
                &comparison.scroll_seen,
                rows,
                &visible,
                viewport,
                typography.line_height,
                horizontal,
                overflow,
                None,
            )),
        })
    });
    widget::column::with_children([legend.into(), rows.into()]).into()
}

fn editable_document_view<'a>(
    card: CardId,
    runtime: &'a RepositoryRuntime,
    document: &'a EditorDocument,
) -> Element<'a, RepositoryAction> {
    let error_rows: Vec<Element<'a, RepositoryAction>> =
        disk_notice(card, runtime, document).into_iter().collect();
    let reading = runtime.retains_reload_buffer();
    let comparison = runtime.current_disk_comparison();
    let content: Element<'a, RepositoryAction> = if let Some(comparison) = comparison {
        disk_comparison_view(card, runtime, comparison)
    } else if runtime.source_surface == SourceSurface::Editor
        && runtime.markdown_mode == MarkdownMode::Preview
    {
        // The preview is the same document the editor shows, so it reads at
        // the editor's size: switching modes must not shrink the text, and a
        // reader who enlarged their editor gets the same from the rendering.
        let settings =
            crate::design::markdown_settings(&cosmic::theme::active(), runtime.editor_font_size);
        let find = runtime.find_open.then_some(&runtime.preview_find);
        // One selection across the whole rendered document, its margins
        // included, so a drag can start beside the text. The keyboard pages
        // through it, as there is no caret to move.
        let preview = widget::scrollable(crate::text_selection::scope(
            widget::container(if preview::standalone(&document.path) {
                preview::diagram_view(
                    document
                        .diagrams
                        .get(&blake3::hash(document.preview_text.as_bytes())),
                    &document.preview_text,
                    document.diagram_pending.is_some(),
                    settings.code_size,
                )
            } else if !document.markdown {
                crate::text_selection::rich::<(), RepositoryAction>([
                    iced::widget::text::Span::new(document.preview_text.as_str()),
                ])
                .font(Font::MONOSPACE)
                .size(settings.code_size)
                .marks(find.and_then(|find| {
                    find.marks(
                        document.preview_text.as_ptr().addr(),
                        &runtime.preview_find_target,
                    )
                }))
                .into()
            } else {
                widget::column::with_children(
                    document
                        .markdown_items
                        .iter()
                        .enumerate()
                        .map(|(index, item)| {
                            let content = markdown::item(
                                &preview::Viewer {
                                    diagrams: &document.diagrams,
                                    loading: document.diagram_pending.is_some(),
                                    fences: &document.fences,
                                    find,
                                    find_target: &runtime.preview_find_target,
                                    fence_scroll: &runtime.preview_fence_scroll,
                                },
                                settings,
                                item,
                                index,
                            )
                            .map(move |uri| RepositoryAction::MarkdownLink { card, uri });
                            widget::container(content)
                                .id(crate::markdown_links::heading_id(card, index))
                                .into()
                        })
                        .collect::<Vec<_>>(),
                )
                .spacing(settings.spacing.0)
                .into()
            })
            .padding(space::XL)
            .width(Length::Fill)
            .max_width(900),
        ))
        .id(runtime.preview_scroll_id.clone())
        .direction(iced::widget::scrollable::Direction::Vertical(
            crate::design::scrollbar(),
        ))
        .height(Length::Fill)
        .width(Length::Fill);
        crate::interaction::track_scroll_y_changes(
            crate::ui_controls::keyboard_scroll::keyboard_scroll_unreported(
                preview,
                preview_focus_id(card),
            ),
            &runtime.preview_scroll_seen,
        )
    } else {
        let has_completions =
            runtime.language.completion_popup && !runtime.language.completions.is_empty();
        let popup: Option<Element<'a, RepositoryAction>> = if has_completions {
            let selected = runtime.language.selected;
            let first = selected.saturating_sub(4);
            let choices = runtime
                .language
                .completions
                .iter()
                .enumerate()
                .skip(first)
                .take(10)
                .filter_map(|(index, _)| completion_row(card, runtime, index))
                .collect::<Vec<_>>();
            Some(
                widget::container(
                    widget::column::with_children(choices)
                        .spacing(space::XS)
                        .width(360),
                )
                .class(crate::design::surface(
                    Some(crate::design::raised),
                    [crate::design::RADIUS_S; 4],
                    true,
                ))
                .padding(space::M)
                .into(),
            )
        } else if runtime.language.hover_diagnostic.is_some()
            || !runtime.language.hover_items().is_empty()
        {
            let settings = crate::design::markdown_settings(
                &cosmic::theme::active(),
                crate::design::TEXT_BODY,
            );
            let copy: Option<Element<'_, RepositoryAction>> = runtime
                .language
                .hover_diagnostic
                .as_ref()
                .map(|diagnostic| {
                    // Under the message, as in the inspector's diagnostics.
                    icon_button(Icon::Copy, "Copy full diagnostic")
                        .compact()
                        .on_press(RepositoryAction::CopyDiagnostic {
                            card,
                            diagnostic: diagnostic.clone(),
                        })
                        .into()
                });
            let rows: Vec<Element<'_, RepositoryAction>> =
                if let Some(diagnostic) = &runtime.language.hover_diagnostic {
                    vec![
                        crate::design::body(diagnostic.message_preview().into_owned())
                            .wrapping(iced::widget::text::Wrapping::Word)
                            .width(Length::Fill)
                            .into(),
                    ]
                } else {
                    runtime
                        .language
                        .hover_items()
                        .iter()
                        .enumerate()
                        .map(|(index, item)| {
                            markdown::item(
                                &crate::code_fence::Viewer(&runtime.language.hover_fences),
                                settings,
                                item,
                                index,
                            )
                            .map(move |uri| RepositoryAction::MarkdownLink { card, uri })
                        })
                        .collect()
                };
            // Escape and a caret move dismiss it too, but only a reader who
            // knows that would find them.
            let close =
                icon_button(Icon::Close, "Close")
                    .compact()
                    .on_press(RepositoryAction::Language {
                        card,
                        action: EditorLspAction::Dismiss,
                    });
            Some(
                widget::container(
                    widget::row::with_children([
                        widget::scrollable(crate::text_selection::scope(
                            widget::column::with_children(rows)
                                .push_maybe(copy)
                                .spacing(space::M),
                        ))
                        .height(Length::Shrink)
                        .into(),
                        close.into(),
                    ])
                    .spacing(space::XS)
                    .align_y(Alignment::Start),
                )
                .max_height(240)
                .max_width(420)
                .class(crate::design::surface(
                    Some(crate::design::raised),
                    [crate::design::RADIUS_S; 4],
                    true,
                ))
                .padding(space::M)
                .into(),
            )
        } else {
            None
        };
        let editor = text_editor::TextEditor::new(&document.content)
            // Before `highlight_with`: `id` is only offered by the
            // not-yet-highlighted builder.
            .id(editor_focus_id(card))
            .highlight_with::<crate::editor_highlight::Highlighter>(
                crate::editor_highlight::Settings {
                    code: document.highlighter(runtime.syntax_theme, cosmic::theme::is_dark()),
                    markdown: document.markdown,
                    font: runtime.editor_font,
                },
                crate::editor_highlight::format,
            )
            .font(runtime.editor_font)
            .find_matches(
                runtime.find_open.then_some(&runtime.find_matches),
                runtime.find_index,
            )
            .size(runtime.editor_font_size)
            .line_height(iced::widget::text::LineHeight::Relative(
                runtime.line_height,
            ))
            .added_lines(if runtime.working_annotations_current() {
                &runtime.working_diff.additions
            } else {
                &[]
            })
            .diagnostics(&runtime.language.marks)
            .popup(
                popup,
                if runtime.language.completions.is_empty() {
                    runtime.language.hover_at
                } else {
                    None
                },
            )
            .on_hover(move |at| RepositoryAction::Language {
                card,
                action: EditorLspAction::Hover(
                    at.and_then(|at| caret_position(&document.content, at)),
                ),
            })
            .on_definition(move |at| RepositoryAction::Language {
                card,
                action: EditorLspAction::Definition(caret_position(&document.content, at)),
            })
            .wrapping(if runtime.wrap.wraps(document.is_prose()) {
                iced::advanced::text::Wrapping::WordOrGlyph
            } else {
                iced::advanced::text::Wrapping::None
            })
            .padding(space::M)
            .height(Length::Fill)
            .style(|theme, status| {
                use iced::widget::text_editor::Catalog;
                let mut style = theme.style(&<cosmic::Theme as Catalog>::default(), status);
                style.border = iced::Border::default();
                style
            })
            .key_binding(move |press| {
                use iced::keyboard::{Key, key::Named};
                if let Some(delta) = crate::interaction::font_zoom_chord(
                    &press.key,
                    press.physical_key,
                    press.modifiers,
                ) {
                    return Some(text_editor::Binding::Custom(RepositoryAction::ZoomFont {
                        card,
                        delta,
                    }));
                }
                if let Some(command) = text_editor::history_command(&press) {
                    return Some(text_editor::Binding::Custom(match command {
                        text_editor::HistoryCommand::Undo => RepositoryAction::Undo { card },
                        text_editor::HistoryCommand::Redo => RepositoryAction::Redo { card },
                    }));
                }
                if !matches!(
                    press.status,
                    iced::widget::text_editor::Status::Focused { .. }
                ) {
                    return text_editor::default_bindings(press);
                }
                let action = match &press.key {
                    Key::Character(character)
                        if character.as_str() == " " && press.modifiers.command() =>
                    {
                        Some(EditorLspAction::Complete)
                    }
                    Key::Named(Named::F8)
                        if !press.modifiers.control()
                            && !press.modifiers.alt()
                            && !press.modifiers.logo() =>
                    {
                        Some(EditorLspAction::Diagnostic(!press.modifiers.shift()))
                    }
                    Key::Named(Named::F12) => Some(if press.modifiers.shift() {
                        EditorLspAction::References
                    } else {
                        EditorLspAction::Definition(None)
                    }),
                    Key::Named(Named::Escape)
                        if has_completions
                            || !runtime.language.hover_items().is_empty()
                            || runtime.language.hover_diagnostic.is_some() =>
                    {
                        Some(EditorLspAction::Dismiss)
                    }
                    Key::Named(Named::ArrowDown) if has_completions => {
                        Some(EditorLspAction::Next(true))
                    }
                    Key::Named(Named::ArrowUp) if has_completions => {
                        Some(EditorLspAction::Next(false))
                    }
                    Key::Named(Named::Tab | Named::Enter) if has_completions => {
                        let index = runtime.language.selected;
                        runtime
                            .completion_target(card, index)
                            .map(|target| EditorLspAction::Choose { index, target })
                    }
                    _ => None,
                };
                action
                    .map(|action| {
                        text_editor::Binding::Custom(RepositoryAction::Language { card, action })
                    })
                    // Tab indents rather than moving focus out of the
                    // buffer, once a completion has not claimed it.
                    .or_else(|| {
                        text_editor::indentation_edit(&press).map(|edit| {
                            text_editor::Binding::Custom(RepositoryAction::EditorAction {
                                card,
                                action: text_editor::Action::Edit(edit),
                            })
                        })
                    })
                    .or_else(|| text_editor::default_bindings(press))
                    // The edit half of a Cut is refused during a Reload's
                    // read, so the chord only copies rather than taking text
                    // to the clipboard while leaving it in place.
                    .map(|binding| match binding {
                        text_editor::Binding::Cut if reading => text_editor::Binding::Copy,
                        binding => binding,
                    })
            });
        let editor =
            editor.on_action(move |action| RepositoryAction::EditorAction { card, action });
        crate::interaction::context_menu(editor, editor_context_menu(card, document, reading))
    };
    // While a Reload reads the file, the buffer stays on screen and takes no
    // typing; a label over its corner says why, without moving the text.
    let content = if reading && runtime.reading_shown {
        let label = widget::container(crate::design::caption("Reading the file\u{2026}"))
            .padding([space::XXS, space::S])
            .class(cosmic::theme::Container::custom(|theme| {
                iced::widget::container::Style {
                    background: Some(iced::Background::Color(crate::design::raised(theme))),
                    border: iced::Border {
                        radius: theme.cosmic().corner_radii.radius_s.into(),
                        width: 1.0,
                        color: crate::design::hairline(theme),
                    },
                    ..Default::default()
                }
            }));
        let overlay = widget::container(label)
            .width(Length::Fill)
            .align_x(Alignment::End)
            .padding(space::S);
        iced::widget::Stack::with_children([content, overlay.into()]).into()
    } else {
        content
    };
    // Below the editor, in a slot of its own: a notice that comes and goes
    // takes room from the bottom of the view, and the text the reader is
    // looking at stays where it is rather than moving down and back.
    let error_slot = widget::column::with_children(error_rows).width(Length::Fill);
    widget::column::with_children([content, error_slot.into()])
        .height(Length::Fill)
        .into()
}

fn diff_basis_controls(card: CardId, runtime: &RepositoryRuntime) -> Element<'_, RepositoryAction> {
    let selected = match &runtime.basis_resolution {
        Some(BasisResolution::Resolving(choice)) => Some(BasisChoice::Committed(*choice)),
        Some(BasisResolution::NeedsBase(_)) => {
            Some(BasisChoice::Committed(CommittedChoice::Branch))
        }
        Some(BasisResolution::NoCommits | BasisResolution::Unavailable(_)) => None,
        None => basis_choice(&runtime.diff_basis),
    };
    let unstaged = runtime.can_select_diff_basis(&DiffBasis::IndexToWorktree);
    let staged = runtime.can_select_diff_basis(&DiffBasis::HeadToIndex);
    crate::ui_controls::segmented_controls(vec![
        icon_button(Icon::Changes, "Unstaged changes")
            .selected(unstaged && selected == Some(BasisChoice::Unstaged))
            .on_press_maybe(unstaged.then(|| RepositoryAction::ApplyDiffBasis {
                card,
                basis: DiffBasis::IndexToWorktree,
            }))
            .into(),
        icon_button(Icon::Check, "Staged changes")
            .selected(staged && selected == Some(BasisChoice::Staged))
            .on_press_maybe(staged.then(|| RepositoryAction::ApplyDiffBasis {
                card,
                basis: DiffBasis::HeadToIndex,
            }))
            .into(),
        icon_button(branch_comparison_icon(), "Compare branch with base")
            .selected(
                runtime.can_select_committed_basis(CommittedChoice::Branch)
                    && selected == Some(BasisChoice::Committed(CommittedChoice::Branch)),
            )
            .on_press_maybe(
                runtime
                    .can_select_committed_basis(CommittedChoice::Branch)
                    .then(|| RepositoryAction::SelectCommittedBasis {
                        card,
                        choice: CommittedChoice::Branch,
                    }),
            )
            .into(),
        icon_button(Icon::History, "Last commit changes")
            .selected(
                runtime.can_select_committed_basis(CommittedChoice::LastCommit)
                    && selected == Some(BasisChoice::Committed(CommittedChoice::LastCommit)),
            )
            .on_press_maybe(
                runtime
                    .can_select_committed_basis(CommittedChoice::LastCommit)
                    .then(|| RepositoryAction::SelectCommittedBasis {
                        card,
                        choice: CommittedChoice::LastCommit,
                    }),
            )
            .into(),
    ])
}

fn diff_review_controls<'a>(
    card: CardId,
    runtime: &'a RepositoryRuntime,
    chords: &crate::shortcut_hints::EditorChords,
) -> Element<'a, RepositoryAction> {
    let model = match runtime.displayed_diff_state() {
        Some(DiffState::Ready(RenderedDiff::Text { model, .. }, _)) => Some(model),
        _ => None,
    };
    let change_count = model.map_or(0, |model| model.change_starts(runtime.diff_mode).len());
    let mut controls = vec![
        crate::interaction::tooltip(
            widget::container(
                if runtime.mutation_refresh_pending
                    || (runtime.stale_diff.is_some()
                        && matches!(
                            runtime.diff_state(&runtime.diff_basis),
                            Some(DiffState::Loading { .. })
                        ))
                {
                    crate::ui_controls::activity_spinner(
                        f32::from(crate::design::ROW_ICON_SIZE),
                        crate::design::muted_icon_color,
                    )
                } else {
                    iced::widget::Space::new().into()
                },
            )
            .width(crate::design::ROW_ICON_SIZE)
            .height(crate::design::ROW_ICON_SIZE),
            "Refreshing diff",
        ),
        crate::ui_controls::segmented_controls(vec![
            icon_button(Icon::List, "Inline diff")
                .selected(runtime.can_change_diff_layout() && runtime.diff_mode == DiffMode::Inline)
                .on_press_maybe(
                    runtime
                        .can_change_diff_layout()
                        .then(|| RepositoryAction::ApplyDiffMode { card, split: false }),
                )
                .into(),
            icon_button(Icon::Diff, "Side-by-side diff")
                .selected(runtime.can_change_diff_layout() && runtime.diff_mode == DiffMode::Split)
                .on_press_maybe(
                    runtime
                        .can_change_diff_layout()
                        .then(|| RepositoryAction::ApplyDiffMode { card, split: true }),
                )
                .into(),
        ]),
        // Navigation commands are a plain cluster, distinct from mode choices.
        toolbar_group(vec![
            icon_button(Icon::ChevronUp, "Previous change")
                .chord(chords.previous_change.clone())
                .on_press_maybe(
                    (runtime.can_navigate_diff() && runtime.change_target(false).is_some())
                        .then(|| RepositoryAction::PreviousChange { card }),
                )
                .into(),
            crate::interaction::tooltip(
                // A fixed width, because this label sits between the two
                // controls a reader presses repeatedly and "1/4" and "12/128"
                // are different widths. The text fills that width so the
                // label, not its box, is what is centred.
                widget::container(
                    crate::design::caption(if change_count == 0 {
                        "0/0".into()
                    } else {
                        format!("{}/{change_count}", runtime.diff_change + 1)
                    })
                    .width(Length::Fill)
                    .center(),
                )
                .width(Length::Fixed(crate::design::STEPPER_LABEL_WIDTH)),
                basis_label(&runtime.diff_basis),
            ),
            icon_button(Icon::ChevronDown, "Next change")
                .chord(chords.next_change.clone())
                .on_press_maybe(
                    (runtime.can_navigate_diff() && runtime.change_target(true).is_some())
                        .then(|| RepositoryAction::NextChange { card }),
                )
                .into(),
        ]),
    ];
    if runtime.can_retry_diff() {
        controls.push(toolbar_group(vec![
            icon_button(Icon::Refresh, "Retry diff")
                .on_press(RepositoryAction::RetryDiff { card })
                .into(),
        ]));
    }
    if let Some(model) = model
        && let counts = crate::repository::line_change_counts(
            Some(u64::from(model.additions)),
            Some(u64::from(model.deletions)),
        )
        && !counts.is_empty()
    {
        controls.push(crate::interaction::tooltip(
            crate::ui_controls::change_counts(&counts),
            match runtime.diff_state(&runtime.diff_basis) {
                Some(DiffState::Ready(
                    RenderedDiff::Text {
                        old_label,
                        new_label,
                        ..
                    },
                    _,
                )) => format!(
                    "{}: {old_label} → {new_label}",
                    basis_label(&runtime.diff_basis)
                ),
                _ => basis_label(&runtime.diff_basis),
            },
        ));
    }
    widget::row::with_children(controls)
        .spacing(crate::design::TOOLBAR_GROUP_SPACING)
        .align_y(Alignment::Center)
        .into()
}

fn diff_surface<'a>(
    card: CardId,
    runtime: &'a RepositoryRuntime,
    review: Option<&'a crate::pull_request_review::State>,
) -> Element<'a, RepositoryAction> {
    if runtime.mutation_refresh_pending
        && runtime.displayed_diff_state().is_none()
        && !runtime.diff_basis.is_immutable()
    {
        return match &runtime.files {
            FileListState::Failed(error) => {
                information_state("Could not refresh file status", error.clone())
            }
            _ => loading(),
        };
    }
    // A failed live-buffer comparison has to be said rather than papered over
    // with the model it superseded, which describes text the buffer no longer
    // holds.
    if let Some(error) = runtime.working_diff_failure() {
        return information_state("Could not compare the working buffer", error.to_owned());
    }
    match &runtime.basis_resolution {
        Some(BasisResolution::Resolving(_)) => loading(),
        Some(BasisResolution::NeedsBase(candidates)) => base_choice_view(card, candidates),
        Some(BasisResolution::NoCommits) => information_state(
            "Comparison unavailable",
            "This branch has no commits yet, so there is nothing to compare.",
        ),
        Some(BasisResolution::Unavailable(message)) => {
            information_state("Comparison unavailable", message.clone())
        }
        None => match runtime.displayed_diff_state() {
            None => information_state(
                "Nothing to compare",
                "This file has nothing to show for the selected comparison.",
            ),
            Some(DiffState::Loading { .. }) => loading(),
            Some(DiffState::Ready(
                RenderedDiff::Text {
                    model,
                    old_label,
                    new_label,
                },
                _,
            )) => diff_model_view(card, runtime, model, old_label, new_label, review),
            Some(DiffState::Ready(RenderedDiff::NoText(content), _)) => {
                let leading = review.and_then(|review| {
                    let path = runtime.selected.as_ref()?.path.to_str()?;
                    review
                        .has_leading_annotation(path, [0; 2])
                        .then_some((review, path))
                });
                if let Some((review, path)) = leading {
                    widget::scrollable(
                        widget::column::with_children([
                            review
                                .leading_annotation(path, [0; 2])
                                .map(move |action| RepositoryAction::Review { card, action }),
                            no_text_view_height(content, Length::Shrink),
                        ])
                        .width(Length::Fill),
                    )
                    .height(Length::Fill)
                    .width(Length::Fill)
                    .into()
                } else {
                    no_text_view(content)
                }
            }
            Some(DiffState::Ready(RenderedDiff::Error(error), _)) => {
                information_state("Could not compute diff", error.clone())
            }
        },
    }
}

/// A comparison with no text rows, reported as the fact it is.
///
/// A conflicted path is drawn as its stages, never as a two-sided diff: it has
/// no single old side, and pretending otherwise would claim the file had been
/// added.
fn no_text_view(content: &DiffContent) -> Element<'static, RepositoryAction> {
    no_text_view_height(content, Length::Fill)
}

fn no_text_view_height(
    content: &DiffContent,
    height: Length,
) -> Element<'static, RepositoryAction> {
    let (title, detail) = no_text_summary(content);
    information_state_height(title, detail, height)
}

/// What a comparison with no text rows is, as a heading and the account of
/// each side that has none, one per line.
pub fn no_text_summary(content: &DiffContent) -> (String, String) {
    match content {
        DiffContent::Comparison {
            old,
            new,
            old_label,
            new_label,
        } => (
            format!("No text diff between {old_label} and {new_label}"),
            [(old_label, old), (new_label, new)]
                .into_iter()
                .filter(|(_, side)| !side.is_diffable())
                .map(|(label, side)| format!("{label}: {}", side_detail(side)))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        DiffContent::Unmerged {
            base,
            ours,
            theirs,
            worktree,
        } => (
            "This path is conflicted".into(),
            [
                ("Common ancestor", base),
                ("Ours", ours),
                ("Theirs", theirs),
                ("Working tree", worktree),
            ]
            .into_iter()
            .map(|(label, side)| format!("{label}: {}", side_detail(side)))
            .collect::<Vec<_>>()
            .join("\n"),
        ),
    }
}

/// The base-ref picker a branch comparison falls back to.
///
/// Reached exactly when this repository has no `refs/remotes/<remote>/HEAD`,
/// which is what a remote added by hand rather than by cloning never gets. A
/// name is never guessed: the refs that could serve are offered instead.
fn base_choice_view(
    card: CardId,
    candidates: &[ValidatedRefName],
) -> Element<'static, RepositoryAction> {
    let mut rows: Vec<Element<'static, RepositoryAction>> = vec![
        crate::design::title("Choose a branch comparison base").into(),
        crate::design::body(
            "This repository has no remote HEAD to take a default base from, so there is no branch to compare against yet.",
        )
        .wrapping(iced::widget::text::Wrapping::Word)
        .into(),
    ];
    if candidates.is_empty() {
        rows.push(
            crate::design::body(
                "It also has no other ref to offer. Fetch a remote, or point refs/remotes/<remote>/HEAD at its default branch.",
            )
            .wrapping(iced::widget::text::Wrapping::Word)
            .into(),
        );
    } else {
        let labels: Vec<String> = candidates
            .iter()
            .map(|base_ref| base_ref.short_name().to_owned())
            .collect();
        let refs = candidates.to_vec();
        rows.push(
            crate::ui_controls::field::select(labels, None, move |index| {
                // The dropdown reports an index into the very list it was given.
                RepositoryAction::SelectBranchBase {
                    card,
                    base_ref: refs[index].clone(),
                }
            })
            .into(),
        );
    }
    widget::container(
        widget::container(
            widget::column::with_children(rows)
                .align_x(Alignment::Center)
                .spacing(space::M),
        )
        .class(cosmic::theme::Container::Card)
        .padding(space::XL)
        .max_width(620),
    )
    .center(Length::Fill)
    .into()
}

fn diff_model_view<'a>(
    card: CardId,
    runtime: &'a RepositoryRuntime,
    model: &'a DiffModel,
    old_label: &'a str,
    new_label: &'a str,
    review: Option<&'a crate::pull_request_review::State>,
) -> Element<'a, RepositoryAction> {
    let rows: Element<'a, RepositoryAction> = if model.is_empty() && review.is_none() {
        information_state(
            "No content changes",
            format!("{old_label} and {new_label} hold identical text."),
        )
    } else {
        crate::ui_controls::responsive(move |size| {
            // One native two-axis scrollable owns both coordinates. The canvas
            // counter-translates the fixed gutters/center; only code moves in X.
            let typography = runtime.diff_typography();
            let gutter = typography.gutter_width(model.row_count(DiffMode::Inline));
            let code_width = typography.code_width(model);
            let geometry = DiffScrollGeometry::new(size.width, gutter, runtime.diff_mode);
            let viewport_width = geometry.viewport_width;
            let overflow = geometry.overflow(code_width);
            let horizontal = runtime.live_diff_horizontal().clamp(0.0, overflow);
            let layout = runtime
                .diff_layout()
                .expect("rendered comparison owns its row layout");
            let rows = layout.rows(runtime.diff_mode);
            let folded = layout.folded(runtime.diff_mode);
            let mut viewport = runtime.live_diff_viewport();
            if size.height.is_finite() && size.height > 0.0 {
                runtime.diff_viewport_height.set(size.height);
                viewport.height = size.height;
            }
            if viewport.height.is_finite() && viewport.height > 0.0 {
                let max_offset = (rows.total_height() + crate::design::SCROLLBAR_GUTTER
                    - viewport.height)
                    .max(0.0);
                viewport.offset = viewport.offset.clamp(0.0, max_offset);
            }
            let visible = visible_diff_rows(rows, viewport);
            let palette = DiffPalette::new(&cosmic::theme::active());
            let context = review.and_then(|review| {
                let path = runtime.selected.as_ref()?.path.to_str()?;
                Some(DiffReviewContext {
                    card,
                    runtime,
                    review,
                    path,
                    line_counts: model.line_counts,
                })
            });
            // Only mounted rows and the sparse set of previously measured
            // annotations are inspected; large unchanged files stay virtual.
            let retained: BTreeMap<usize, f32> = rows
                .annotations()
                .iter()
                .filter(|(index, _)| {
                    let DisplayRow::Code(row) = folded.row(**index) else {
                        return false;
                    };
                    context.is_some_and(|ctx| {
                        let (old, new) = diff_row_lines(model, runtime.diff_mode, row);
                        ctx.review.has_annotation(ctx.path, old, new, false)
                    })
                })
                .map(|(row, height)| (*row, *height))
                .collect();
            let mut children = Vec::with_capacity(visible.end - visible.start + 3);
            let mut slots = Vec::new();
            if let Some(ctx) =
                context.filter(|ctx| ctx.review.has_leading_annotation(ctx.path, ctx.line_counts))
            {
                slots.push((children.len(), None));
                children.push(ctx.annotation(None, None, true));
            }
            if visible.top_space > 0.0 {
                children.push(iced::widget::Space::new().height(visible.top_space).into());
            }
            for index in visible.start..visible.end {
                let row = match folded.row(index) {
                    DisplayRow::Code(row) => row,
                    DisplayRow::Fold { fold, rows: hidden } => {
                        let discussions = context.map_or(0, |ctx| {
                            let (first, last) = (
                                diff_row_lines(model, runtime.diff_mode, hidden.start),
                                diff_row_lines(model, runtime.diff_mode, hidden.end - 1),
                            );
                            ctx.review.discussions_within(
                                ctx.path,
                                first.0.unwrap_or(0)..=last.0.unwrap_or(0),
                                first.1.unwrap_or(0)..=last.1.unwrap_or(0),
                            )
                        });
                        children.push(diff_fold_row(
                            card,
                            runtime,
                            model,
                            DiffFold {
                                fold,
                                hidden,
                                discussions,
                            },
                            gutter,
                            viewport_width,
                        ));
                        continue;
                    }
                };
                let (old, new) = diff_row_lines(model, runtime.diff_mode, row);
                let code = match runtime.diff_mode {
                    DiffMode::Inline => inline_diff_row_with_review(
                        model,
                        &model.inline_rows[row],
                        &palette,
                        gutter,
                        code_width,
                        horizontal,
                        context.and_then(|ctx| ctx.line_action(old, new)),
                        typography,
                    ),
                    DiffMode::Split => split_diff_row_with_review(
                        model,
                        &model.split_rows[row],
                        &palette,
                        gutter,
                        code_width,
                        horizontal,
                        context.map(|ctx| (ctx.line_action(old, None), ctx.line_action(None, new))),
                        typography,
                    ),
                };
                let hunk = model
                    .change_starts(runtime.diff_mode)
                    .binary_search(&row)
                    .ok()
                    .and_then(|hunk| model.hunk_ref(hunk));
                let code = match hunk {
                    Some(hunk) => hunk_controls(card, runtime, hunk, code, typography),
                    None => code,
                };
                if let Some(ctx) =
                    context.filter(|ctx| ctx.review.has_annotation(ctx.path, old, new, false))
                {
                    slots.push((children.len(), Some(index)));
                    children.push(
                        widget::column::with_children([code, ctx.annotation(old, new, false)])
                            .width(Length::Fill)
                            .into(),
                    );
                } else {
                    children.push(code);
                }
            }
            if visible.bottom_space > 0.0 {
                children.push(
                    iced::widget::Space::new()
                        .height(visible.bottom_space)
                        .into(),
                );
            }
            // Both thumbs float over this content, so each axis reserves its
            // own rail: the bottom one here, the right one in
            // `DiffScrollGeometry`. The padding helpers in `design` would
            // reserve the same space, but the canvas's own coordinates are
            // derived from `viewport_width`, so the reservation has to be
            // visible to that arithmetic rather than applied above it.
            children.push(
                iced::widget::Space::new()
                    .height(crate::design::SCROLLBAR_GUTTER)
                    .into(),
            );
            let column = widget::column::with_children(children)
                .width(viewport_width)
                .into();
            let content = if let Some(ctx) = context {
                Element::new(DiffAnnotationMeasure {
                    content: column,
                    identity: runtime.current_identity(card, PathBuf::from(ctx.path)),
                    basis: runtime.diff_basis.clone(),
                    mode: runtime.diff_mode,
                    layout_revision: runtime.diff_layout_revision,
                    review_revision: ctx.review.annotation_revision(),
                    row_height: typography.line_height,
                    expected_leading: rows.leading_height(),
                    expected: rows.annotations().clone(),
                    retained,
                    slots,
                    pending_anchor: runtime.pending_diff_anchor.is_some(),
                })
            } else {
                column
            };
            let canvas = Element::new(DiffHorizontalContent {
                content,
                width: Length::Fixed(size.width + overflow),
                content_width: viewport_width,
                offset: -horizontal,
                accessible_text: None,
                viewport: Some(iced::Size::new(viewport_width, size.height)),
            });
            let scrollable = widget::scrollable(canvas)
                .direction(iced::widget::scrollable::Direction::Both {
                    vertical: crate::design::scrollbar(),
                    horizontal: crate::design::scrollbar(),
                })
                .id(runtime.diff_scroll_id.clone())
                .height(Length::Fill)
                .width(Length::Fill)
                .into();
            let change_offsets: Vec<f32> = model
                .change_starts(runtime.diff_mode)
                .iter()
                .map(|row| rows.offset(folded.display(*row)))
                .collect();
            Element::new(DiffScrollObserver {
                content: scrollable,
                policy: Some(DiffScrollPolicy::new(
                    &runtime.diff_scroll_seen,
                    rows,
                    &visible,
                    viewport,
                    typography.line_height,
                    horizontal,
                    overflow,
                    Some(DiffViewportReport {
                        card,
                        pending_anchor: runtime.pending_diff_anchor.is_some()
                            || runtime.pending_diff_source.is_some(),
                        current_change: runtime.diff_change,
                        change_offsets,
                    }),
                )),
            })
        })
        .into()
    };
    rows
}

/// The first row of a hunk, with the hunk's own actions at the viewport's
/// trailing edge, where they stay as the code scrolls beneath them.
fn hunk_controls<'a>(
    card: CardId,
    runtime: &RepositoryRuntime,
    hunk: HunkRef,
    code: Element<'a, RepositoryAction>,
    typography: DiffTypography,
) -> Element<'a, RepositoryAction> {
    let offers = runtime.hunk_offers();
    let mut actions: Vec<Element<'a, RepositoryAction>> = Vec::new();
    if offers.revert {
        actions.push(
            icon_button(
                Icon::Undo,
                "Revert this change in the file · Undo in the editor restores it",
            )
            .compact()
            .on_press_maybe(
                runtime
                    .can_revert_hunks()
                    .then(|| RepositoryAction::RevertHunk {
                        card,
                        hunk: hunk.clone(),
                    }),
            )
            .into(),
        );
    }
    if let Some(stage) = offers.stage {
        let (icon, label) = if stage {
            (Icon::Plus, "Stage this change")
        } else {
            (Icon::Minus, "Unstage this change")
        };
        actions.push(
            icon_button(icon, label)
                .compact()
                .on_press_maybe(
                    runtime
                        .can_stage_hunks()
                        .then(|| RepositoryAction::StageHunk {
                            card,
                            hunk: hunk.clone(),
                            stage,
                        }),
                )
                .into(),
        );
    }
    if actions.is_empty() {
        return code;
    }
    let pill = widget::container(widget::row::with_children(actions).spacing(space::XXS))
        .padding([0.0, space::XXS])
        .class(cosmic::theme::Container::custom(|theme| {
            iced::widget::container::Style {
                background: Some(iced::Background::Color(crate::design::raised(theme))),
                border: iced::Border {
                    radius: theme.cosmic().corner_radii.radius_s.into(),
                    width: 1.0,
                    color: crate::design::hairline(theme),
                },
                ..Default::default()
            }
        }));
    let overlay = widget::container(pill)
        .width(Length::Fill)
        .height(typography.line_height)
        .align_x(Alignment::End)
        .align_y(Alignment::Center)
        .padding([0.0, space::S]);
    iced::widget::Stack::with_children([code, overlay.into()]).into()
}

#[derive(Clone, Copy)]
struct DiffReviewContext<'a> {
    card: CardId,
    runtime: &'a RepositoryRuntime,
    review: &'a crate::pull_request_review::State,
    path: &'a str,
    line_counts: [usize; 2],
}

impl<'a> DiffReviewContext<'a> {
    fn annotation(
        self,
        old: Option<u32>,
        new: Option<u32>,
        leading: bool,
    ) -> Element<'a, RepositoryAction> {
        let annotation = if leading {
            self.review.leading_annotation(self.path, self.line_counts)
        } else {
            self.review.annotation(self.path, old, new, false)
        };
        annotation.map(move |action| RepositoryAction::Review {
            card: self.card,
            action,
        })
    }

    fn line_action(self, old: Option<u32>, new: Option<u32>) -> Option<RepositoryAction> {
        use crate::github::ReviewDiffSide;
        // A cached review read offline is read-only until GitHub verifies it.
        if !self.review.has_discussion_authority() {
            return None;
        }
        let (side, line) = if let Some(line) = new {
            (ReviewDiffSide::Right, line)
        } else {
            (ReviewDiffSide::Left, old?)
        };
        let anchor = crate::pull_request_review::discussion::Anchor {
            path: self.path.to_owned(),
            side,
            start_line: u64::from(line),
            line: u64::from(line),
        };
        Some(RepositoryAction::ReviewLine {
            identity: self
                .runtime
                .current_identity(self.card, PathBuf::from(self.path)),
            basis: self.runtime.diff_basis.clone(),
            action: Box::new(self.review.review_action(
                crate::pull_request_review::discussion_ui::Action::Begin(anchor),
            )),
            extend: false,
        })
    }
}

/// The row of `to` showing the line `row` of `from` shows, or the first row
/// after it when that line is gone. Lines, unlike rows, mean the same thing in
/// both layouts and across a rebuild. A linear scan, run once per rebuild or
/// layout switch, never per frame.
fn corresponding_row(
    (from, from_mode): (&DiffModel, DiffMode),
    row: usize,
    (to, to_mode): (&DiffModel, DiffMode),
) -> usize {
    let (from_rows, to_rows) = (from.row_count(from_mode), to.row_count(to_mode));
    if row >= from_rows {
        return to_rows + (row - from_rows);
    }
    let (old, new) = diff_row_lines(from, from_mode, row);
    (0..to_rows)
        .position(|candidate| {
            let (candidate_old, candidate_new) = diff_row_lines(to, to_mode, candidate);
            // The old side is the comparison's baseline, which an edit to
            // the working file does not renumber; an added line has only
            // its new number.
            match (old, new) {
                (Some(line), _) => candidate_old.is_some_and(|candidate| candidate >= line),
                (None, Some(line)) => candidate_new.is_some_and(|candidate| candidate >= line),
                (None, None) => false,
            }
        })
        .unwrap_or(to_rows)
}

fn diff_row_lines(model: &DiffModel, mode: DiffMode, index: usize) -> (Option<u32>, Option<u32>) {
    match mode {
        DiffMode::Inline => model
            .inline_rows
            .get(index)
            .map(|row| (row.old_line, row.new_line)),
        DiffMode::Split => model
            .split_rows
            .get(index)
            .map(|row| (row.old_line, row.new_line)),
    }
    .unwrap_or_default()
}

/// One folded run of unchanged rows, as drawn.
struct DiffFold {
    /// Which unchanged run of the model this fold belongs to.
    fold: usize,
    /// The model rows the fold stands in for.
    hidden: Range<usize>,
    /// Review discussions anchored to hidden lines.
    discussions: usize,
}

/// The row that stands in for folded unchanged lines.
///
/// Its gutter holds the directional reveals, beside the line numbers they
/// continue; the label reveals the whole run. A run that opens the file has
/// nothing above it to continue, and one that ends the file nothing below.
fn diff_fold_row<'a>(
    card: CardId,
    runtime: &RepositoryRuntime,
    model: &DiffModel,
    fold: DiffFold,
    gutter: f32,
    width: f32,
) -> Element<'a, RepositoryAction> {
    let mode = runtime.diff_mode;
    let run = &model.unchanged_runs(mode)[fold.fold];
    let count = fold.hidden.len();
    let identity = runtime
        .selected
        .as_ref()
        .map(|file| runtime.current_identity(card, file.path.clone()));
    let action = |expansion| {
        identity
            .clone()
            .map(|identity| RepositoryAction::ExpandDiffFold {
                identity,
                basis: runtime.diff_basis.clone(),
                mode,
                fold: fold.fold,
                run: run.clone(),
                expansion,
            })
    };
    let step = diff_layout::FOLD_STEP;
    let reveal = |icon: Icon, label: String, expansion| -> Element<'a, RepositoryAction> {
        crate::ui_controls::icon_button(icon, label)
            .compact()
            .on_press_maybe(action(expansion))
            .into()
    };
    let mut controls = Vec::with_capacity(2);
    // A step that would leave too few rows to fold opens the whole run, so
    // offer that honestly instead of a step that reveals more than it says.
    if count >= step + diff_layout::FOLD_MIN_HIDDEN {
        if run.start > 0 {
            controls.push(reveal(
                Icon::ExpandDown,
                format!("Expand down {step} lines"),
                FoldExpansion::Down,
            ));
        }
        if run.end < model.row_count(mode) {
            controls.push(reveal(
                Icon::ExpandUp,
                format!("Expand up {step} lines"),
                FoldExpansion::Up,
            ));
        }
    } else {
        controls.push(reveal(
            Icon::ExpandAll,
            format!("Show {count} unchanged lines"),
            FoldExpansion::All,
        ));
    }
    // Room for both reveals in either layout; a split half has no marker
    // column, but the fold row spans both halves and needs no alignment.
    let gutter_width = gutter + DIFF_MARKER_WIDTH;
    // The label sits in the row's line box, as the code does, with no padding
    // above or below: a line box and padding that only fit the default row
    // were squeezed in a shorter one and drawn from its top, low and clipped.
    let typography = runtime.diff_typography();
    let line = |text: String| {
        widget::text::body(text)
            .size(crate::design::TEXT_DESCRIPTION)
            .line_height(typography.line_box())
            .wrapping(iced::widget::text::Wrapping::None)
    };
    let mut label = vec![
        line(format!("{count} unchanged lines"))
            .class(cosmic::theme::Text::Custom(crate::design::muted_text))
            .into(),
    ];
    if fold.discussions > 0 {
        label.push(
            line(if fold.discussions == 1 {
                "· 1 comment".to_owned()
            } else {
                format!("· {} comments", fold.discussions)
            })
            .class(cosmic::theme::Text::Custom(|theme| {
                iced::widget::text::Style {
                    color: Some(crate::design::accent_color(theme)),
                    ..Default::default()
                }
            }))
            .into(),
        );
    }
    let expand_all = crate::interaction::tooltip(
        widget::button::custom(
            widget::row::with_children(label)
                .spacing(6)
                .align_y(Alignment::Center),
        )
        .name(format!("Show all {count} unchanged lines"))
        .class(crate::ui_controls::control_style(false, None))
        .padding([0.0, space::S])
        .on_press_maybe(action(FoldExpansion::All)),
        format!("Show all {count} lines"),
    );
    widget::container(
        widget::row::with_children([
            widget::container(
                widget::row::with_children(controls)
                    .spacing(space::XXS)
                    .align_y(Alignment::Center),
            )
            .align_x(Alignment::End)
            .padding([0.0, space::XS])
            .width(gutter_width)
            .into(),
            expand_all,
        ])
        .spacing(DIFF_ROW_PADDING)
        .align_y(Alignment::Center),
    )
    .class(cosmic::theme::Container::custom(|theme| {
        iced::widget::container::Style {
            background: Some(iced::Background::Color(diff_fold_background(theme))),
            ..Default::default()
        }
    }))
    .padding([0.0, DIFF_ROW_PADDING])
    .height(typography.line_height)
    .width(width)
    .align_y(Alignment::Center)
    .clip(true)
    .into()
}

fn review_begin_anchor(
    action: &mut crate::pull_request_review::Action,
) -> Option<&mut crate::pull_request_review::discussion::Anchor> {
    use crate::pull_request_review::{Action, discussion_ui};
    let Action::Discussion(discussion_ui::Action::Fenced { action, .. }) = action else {
        return None;
    };
    if let discussion_ui::Action::Begin(anchor) = action.as_mut() {
        Some(anchor)
    } else {
        None
    }
}

/// The editor's family, size and line height, which every diff row uses.
#[derive(Debug, Clone, Copy, PartialEq)]
struct DiffTypography {
    font: Font,
    size: f32,
    line_height: f32,
}

impl Default for DiffTypography {
    fn default() -> Self {
        Self {
            font: Font::MONOSPACE,
            size: DIFF_FONT_SIZE,
            line_height: DIFF_LINE_HEIGHT,
        }
    }
}

impl DiffTypography {
    /// The widest line at this size. The model measured its own family at
    /// [`DIFF_FONT_SIZE`], and advances scale linearly with the size.
    fn code_width(self, model: &DiffModel) -> f32 {
        (model.max_line_width[usize::from(cosmic::theme::is_dark())] as f32 * self.size
            / DIFF_FONT_SIZE)
            .max(1.0)
    }

    /// The line box every text in a diff row sits in: the row's own height,
    /// so a line number, a marker and the code are centred alike at any
    /// editor size and line height, and none of them is taller than its row.
    fn line_box(self) -> iced::widget::text::LineHeight {
        iced::widget::text::LineHeight::Absolute(iced::Pixels(self.line_height))
    }

    /// Line numbers keep their proportion to the code: 12 px beside the
    /// default 14 px editor font.
    fn gutter_size(self) -> f32 {
        self.size * 12.0 / DIFF_FONT_SIZE
    }

    /// A line-number column wide enough for `rows`' numbers at
    /// [`Self::gutter_size`], and never fewer than four digits.
    fn gutter_width(self, rows: usize) -> f32 {
        let digits = (rows.max(1).ilog10() + 1).max(4) as f32;
        digits * self.gutter_size() * 2.0 / 3.0 + 12.0
    }
}

const DIFF_ROW_PADDING: f32 = 4.0;
const DIFF_MARKER_WIDTH: f32 = 16.0;
const DIFF_SPLIT_DIVIDER: f32 = 1.0;

#[derive(Debug, Clone, Copy)]
struct DiffScrollGeometry {
    viewport_width: f32,
    code_viewport: f32,
}

impl DiffScrollGeometry {
    fn new(width: f32, gutter: f32, mode: DiffMode) -> Self {
        // The vertical thumb's rail, taken off the width every coordinate
        // downstream is measured in, so a code column never ends underneath it.
        let viewport_width = (width - crate::design::SCROLLBAR_GUTTER).max(0.0);
        let code_viewport = match mode {
            DiffMode::Inline => viewport_width - 2.0 * gutter - DIFF_MARKER_WIDTH,
            DiffMode::Split => (viewport_width - DIFF_SPLIT_DIVIDER) / 2.0 - gutter,
        }
        .max(0.0);
        Self {
            viewport_width,
            code_viewport,
        }
    }

    fn overflow(self, code_width: f32) -> f32 {
        (code_width + 2.0 * DIFF_ROW_PADDING - self.code_viewport).max(0.0)
    }
}

#[cfg(test)]
fn inline_diff_row<'a>(
    model: &'a DiffModel,
    row: &'a InlineDiffRow,
    gutter: f32,
    code_width: f32,
    horizontal: f32,
) -> Element<'a, RepositoryAction> {
    let palette = DiffPalette::new(&cosmic::theme::active());
    inline_diff_row_with_review(
        model,
        row,
        &palette,
        gutter,
        code_width,
        horizontal,
        None,
        DiffTypography::default(),
    )
}

#[allow(clippy::too_many_arguments)]
fn inline_diff_row_with_review<'a>(
    model: &'a DiffModel,
    row: &'a InlineDiffRow,
    palette: &DiffPalette,
    gutter: f32,
    code_width: f32,
    horizontal: f32,
    action: Option<RepositoryAction>,
    typography: DiffTypography,
) -> Element<'a, RepositoryAction> {
    let marker = match row.kind {
        DiffRowKind::Addition => "+",
        DiffRowKind::Deletion => "−",
        _ => " ",
    };
    diff_container(
        widget::row::with_children(vec![
            diff_review_gutter(
                row.old_line,
                gutter,
                if row.new_line.is_none() {
                    action.clone()
                } else {
                    None
                },
                typography,
            ),
            diff_review_gutter(
                row.new_line,
                gutter,
                if row.new_line.is_some() { action } else { None },
                typography,
            ),
            widget::text::body(marker)
                .size(typography.size)
                .font(typography.font)
                .line_height(typography.line_box())
                .width(DIFF_MARKER_WIDTH)
                .into(),
            diff_text(
                model.inline_text(row),
                &row.changed,
                model.syntax.line(
                    row.new_line.is_none(),
                    row.new_line.or(row.old_line),
                    palette.dark,
                ),
                row.kind,
                palette,
                code_width,
                horizontal,
                (row.old_line, row.new_line),
                typography,
            ),
        ])
        .align_y(Alignment::Center),
        palette.row_background(row.kind),
        Length::FillPortion(1),
        typography,
    )
}

#[cfg(test)]
fn split_diff_row<'a>(
    model: &'a DiffModel,
    row: &'a SplitDiffRow,
    gutter: f32,
    code_width: f32,
    horizontal: f32,
) -> Element<'a, RepositoryAction> {
    let palette = DiffPalette::new(&cosmic::theme::active());
    split_diff_row_with_review(
        model,
        row,
        &palette,
        gutter,
        code_width,
        horizontal,
        None,
        DiffTypography::default(),
    )
}

#[allow(clippy::too_many_arguments)]
fn split_diff_row_with_review<'a>(
    model: &'a DiffModel,
    row: &'a SplitDiffRow,
    palette: &DiffPalette,
    gutter: f32,
    code_width: f32,
    horizontal: f32,
    actions: Option<(Option<RepositoryAction>, Option<RepositoryAction>)>,
    typography: DiffTypography,
) -> Element<'a, RepositoryAction> {
    let (old_action, new_action) = actions.unwrap_or_default();
    let old_kind = if row.kind != DiffRowKind::Context && row.old_text.is_some() {
        DiffRowKind::Deletion
    } else {
        DiffRowKind::Context
    };
    let new_kind = if row.kind != DiffRowKind::Context && row.new_text.is_some() {
        DiffRowKind::Addition
    } else {
        DiffRowKind::Context
    };
    widget::row::with_children(vec![
        diff_half(
            (row.old_line, None),
            model.split_old_text(row).unwrap_or(""),
            &row.old_changed,
            model.syntax.line(true, row.old_line, palette.dark),
            old_kind,
            palette,
            gutter,
            code_width,
            horizontal,
            old_action,
            typography,
        ),
        widget::container(iced::widget::Space::new())
            .width(DIFF_SPLIT_DIVIDER)
            .height(typography.line_height)
            .class(cosmic::theme::Container::custom(|theme| {
                let mut color: iced::Color = theme.current_container().on.into();
                color.a = crate::design::DIFF_DIVIDER_ALPHA;
                iced::widget::container::Style {
                    background: Some(iced::Background::Color(color)),
                    ..Default::default()
                }
            }))
            .into(),
        diff_half(
            (None, row.new_line),
            model.split_new_text(row).unwrap_or(""),
            &row.new_changed,
            model.syntax.line(false, row.new_line, palette.dark),
            new_kind,
            palette,
            gutter,
            code_width,
            horizontal,
            new_action,
            typography,
        ),
    ])
    .height(typography.line_height)
    .into()
}

#[allow(clippy::too_many_arguments)]
fn diff_half<'a>(
    lines: (Option<u32>, Option<u32>),
    text: &'a str,
    changed: &'a [Range<usize>],
    syntax: &[SyntaxSpan],
    kind: DiffRowKind,
    palette: &DiffPalette,
    gutter: f32,
    code_width: f32,
    horizontal: f32,
    action: Option<RepositoryAction>,
    typography: DiffTypography,
) -> Element<'a, RepositoryAction> {
    diff_container(
        widget::row::with_children(vec![
            diff_review_gutter(lines.0.or(lines.1), gutter, action, typography),
            diff_text(
                text, changed, syntax, kind, palette, code_width, horizontal, lines, typography,
            ),
        ])
        .align_y(Alignment::Center),
        palette.row_background(kind),
        Length::FillPortion(1),
        typography,
    )
}

fn diff_review_gutter(
    line: Option<u32>,
    width: f32,
    action: Option<RepositoryAction>,
    typography: DiffTypography,
) -> Element<'static, RepositoryAction> {
    let label = diff_gutter(line, width, typography);
    match action {
        Some(action) => crate::interaction::tooltip(
            widget::button::custom(label)
                .on_press(action)
                .padding(0)
                .width(width)
                .height(typography.line_height)
                .class(cosmic::theme::Button::Text),
            "Comment on this line · Shift-click to select a range",
        ),
        None => label,
    }
}

fn diff_gutter(
    line: Option<u32>,
    width: f32,
    typography: DiffTypography,
) -> Element<'static, RepositoryAction> {
    widget::container(
        crate::design::caption(line.map_or_else(String::new, |line| line.to_string()))
            .font(typography.font)
            .size(typography.gutter_size())
            .line_height(typography.line_box())
            .align_x(Alignment::End)
            .width(Length::Fill)
            .class(cosmic::theme::Text::Custom(diff_gutter_text)),
    )
    .padding([0.0, space::S])
    .width(width)
    .into()
}

#[allow(clippy::too_many_arguments)]
fn diff_text<'a>(
    text: &'a str,
    changed: &[Range<usize>],
    syntax: &[SyntaxSpan],
    kind: DiffRowKind,
    palette: &DiffPalette,
    code_width: f32,
    horizontal: f32,
    lines: (Option<u32>, Option<u32>),
    typography: DiffTypography,
) -> Element<'a, RepositoryAction> {
    let spans = styled_line_spans::<()>(
        text,
        changed,
        syntax,
        kind,
        palette,
        Some(typography.font.family),
    );
    Element::new(DiffHorizontalContent {
        content: widget::container(
            iced::widget::rich_text(spans)
                .size(typography.size)
                .font(typography.font)
                .line_height(typography.line_box())
                .wrapping(iced::widget::text::Wrapping::None)
                .width(code_width),
        )
        .padding([0.0, DIFF_ROW_PADDING])
        .into(),
        width: Length::Fill,
        content_width: code_width + 2.0 * DIFF_ROW_PADDING,
        offset: horizontal,
        accessible_text: Some(DiffAccessibleText { text, lines }),
        viewport: None,
    })
}

/// `width` is the row's cross-axis extent, which the caller must state because
/// a `Direction::Both` scrollable compresses its content's cross axis: a column
/// of width-fluid rows there takes its width from nothing and collapses.
fn diff_container<'a>(
    content: impl Into<Element<'a, RepositoryAction>>,
    background: iced::Color,
    width: Length,
    typography: DiffTypography,
) -> Element<'a, RepositoryAction> {
    widget::container(content)
        .class(cosmic::theme::Container::custom(move |_| {
            iced::widget::container::Style {
                background: Some(iced::Background::Color(background)),
                ..Default::default()
            }
        }))
        .height(typography.line_height)
        .width(width)
        .clip(true)
        .into()
}

/// Borrow the model's exact text; only AccessKit's owned node copies it, when
/// accessibility is queried, not when the view or rich-text spans are rebuilt.
struct DiffAccessibleText<'a> {
    text: &'a str,
    lines: (Option<u32>, Option<u32>),
}

/// Controls when [`DiffScrollObserver`] triggers a local relayout or emits a
/// viewport message instead of rebuilding the whole window on every scroll step.
struct DiffScrollPolicy<'a> {
    seen: &'a Cell<Option<DiffScrollSeen>>,
    mounted_height: f32,
    safe_min_y: f32,
    safe_max_y: f32,
    all_mounted: bool,
    mounted_horizontal: f32,
    max_horizontal: f32,
    diff_report: Option<DiffViewportReport>,
}

struct DiffViewportReport {
    card: CardId,
    pending_anchor: bool,
    current_change: usize,
    change_offsets: Vec<f32>,
}

impl<'a> DiffScrollPolicy<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        seen: &'a Cell<Option<DiffScrollSeen>>,
        rows: &RowOffsets,
        visible: &VisibleRows,
        viewport: ListViewport,
        line_height: f32,
        mounted_horizontal: f32,
        max_horizontal: f32,
        diff_report: Option<DiffViewportReport>,
    ) -> Self {
        let total_rows = rows.len();
        let all_mounted = visible.start == 0 && visible.end >= total_rows;
        let mounted_height = if viewport.height.is_finite() && viewport.height > 0.0 {
            viewport.height
        } else {
            INITIAL_VIEWPORT_HEIGHT
        };
        let margin = DIFF_SCROLL_REMOUNT_MARGIN_ROWS as f32 * line_height.max(1.0);
        let safe_min_y = if visible.start == 0 {
            0.0
        } else {
            rows.offset(visible.start) + margin
        };
        let safe_max_y = if visible.end >= total_rows {
            f32::INFINITY
        } else {
            (rows.offset(visible.end) - margin - mounted_height).max(0.0)
        };
        Self {
            seen,
            mounted_height,
            safe_min_y,
            safe_max_y,
            all_mounted,
            mounted_horizontal,
            max_horizontal,
            diff_report,
        }
    }
}

#[derive(Default)]
struct DiffScrollState {
    modifiers: iced::keyboard::Modifiers,
    last_seen: Option<DiffScrollSeen>,
    last_policy_window: Option<(f32, f32, f32, f32)>,
    last_relayout_for: Option<DiffScrollSeen>,
    last_report_key: Option<(CardId, bool, usize)>,
    last_reported_change: Option<usize>,
    reported_pending_clear: bool,
}

struct OuterScrollableProbe {
    seen: bool,
    offset: iced::Vector,
    height: f32,
    wheel_animating: bool,
}

impl OuterScrollableProbe {
    fn new() -> Self {
        Self {
            seen: false,
            offset: iced::Vector::ZERO,
            height: 0.0,
            wheel_animating: false,
        }
    }
}

impl Operation for OuterScrollableProbe {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        if !self.seen {
            visit(self);
        }
    }
    fn scrollable(
        &mut self,
        _: Option<&iced::widget::Id>,
        bounds: iced::Rectangle,
        _: iced::Rectangle,
        translation: iced::Vector,
        state: &mut dyn iced::advanced::widget::operation::Scrollable,
    ) {
        if !self.seen {
            self.seen = true;
            self.offset = translation;
            self.height = bounds.height;
            self.wheel_animating = state.is_wheel_animating();
        }
    }
}

/// Observes the diff scrollable locally without per-frame `on_scroll` messages:
/// updates the live scroll cell, triggers a local `shell.invalidate_layout()`
/// only when scrolling crosses the mounted overscan band or shifts horizontally,
/// and publishes `DiffViewport` only when user input clears a pending anchor or
/// crosses a hunk boundary (and still tags Shift-clicks on `ReviewLine`).
struct DiffScrollObserver<'a> {
    content: Element<'a, RepositoryAction>,
    policy: Option<DiffScrollPolicy<'a>>,
}

impl Widget<RepositoryAction, cosmic::Theme, cosmic::Renderer> for DiffScrollObserver<'_> {
    fn tag(&self) -> iced::advanced::widget::tree::Tag {
        iced::advanced::widget::tree::Tag::of::<DiffScrollState>()
    }
    fn state(&self) -> iced::advanced::widget::tree::State {
        iced::advanced::widget::tree::State::new(DiffScrollState::default())
    }
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }
    fn diff(&mut self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<DiffScrollState>();
        if let Some(policy) = &self.policy {
            let window = (
                policy.mounted_height,
                policy.safe_min_y,
                policy.safe_max_y,
                policy.mounted_horizontal,
            );
            if state.last_policy_window != Some(window) {
                state.last_policy_window = Some(window);
                state.last_relayout_for = None;
            }
            let report_key = policy
                .diff_report
                .as_ref()
                .map(|r| (r.card, r.pending_anchor, r.current_change));
            if state.last_report_key != report_key {
                state.last_report_key = report_key;
                state.reported_pending_clear = false;
                state.last_reported_change = None;
            }
        }
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }
    fn size(&self) -> iced::Size<Length> {
        self.content.as_widget().size()
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &cosmic::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }
    fn update(
        &mut self,
        tree: &mut Tree,
        event: &iced::Event,
        layout: Layout<'_>,
        cursor: iced::mouse::Cursor,
        renderer: &cosmic::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, RepositoryAction>,
        viewport: &iced::Rectangle,
    ) {
        let state = tree.state.downcast_mut::<DiffScrollState>();
        match event {
            iced::Event::Keyboard(iced::keyboard::Event::ModifiersChanged(value)) => {
                state.modifiers = *value
            }
            iced::Event::Window(iced::window::Event::Unfocused) => {
                state.modifiers = iced::keyboard::Modifiers::default()
            }
            _ => {}
        }
        let extend = state.modifiers.shift();
        let before = {
            let mut probe = OuterScrollableProbe::new();
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                layout,
                renderer,
                &mut probe,
            );
            probe
        };
        let wheel_animating = matches!(
            event,
            iced::Event::Window(iced::window::Event::RedrawRequested(_))
        ) && before.wheel_animating;
        let user_initiated = wheel_animating
            || matches!(
                event,
                iced::Event::Mouse(_) | iced::Event::Touch(_) | iced::Event::Keyboard(_)
            );
        if let Some(policy) = &self.policy
            && state.last_seen.is_none()
            && before.seen
        {
            // Seed `last_seen` from the mounted scrollable's initial state
            // without overwriting `policy.seen` or triggering a relayout, so
            // an async `scroll_to` restore or kept undrawn copy cannot be
            // clobbered by an initial 0.0 offset.
            state.last_seen = Some(DiffScrollSeen {
                offset: before.offset.y.max(0.0),
                height: before.height,
                horizontal: before.offset.x.clamp(0.0, policy.max_horizontal),
            });
        }
        let mut messages = Vec::new();
        let mut local = Shell::new(&mut messages);
        if shell.is_event_captured() {
            local.capture_event();
        }
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            &mut local,
            viewport,
        );
        shell.merge(local, |mut message| {
            if let RepositoryAction::DiffViewport {
                user_initiated: tagged,
                ..
            } = &mut message
            {
                *tagged = user_initiated;
            }
            if let RepositoryAction::ReviewLine { extend: tagged, .. } = &mut message {
                *tagged = extend;
            }
            message
        });

        let Some(policy) = &self.policy else {
            return;
        };
        let mut after = OuterScrollableProbe::new();
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut after);
        if !after.seen {
            return;
        }
        let horizontal = after.offset.x.clamp(0.0, policy.max_horizontal);
        let now = DiffScrollSeen {
            offset: after.offset.y.max(0.0),
            height: after.height,
            horizontal,
        };
        let previous = state.last_seen.replace(now);
        let changed_since_last = previous.is_some_and(|prev| prev != now);
        let before_y = before.offset.y.max(0.0);
        let before_x = before.offset.x.clamp(0.0, policy.max_horizontal);
        let moved_y_by_event = before.seen && (now.offset - before_y).abs() > 0.01;
        let moved_x_by_event = before.seen && (now.horizontal - before_x).abs() > 0.01;
        let moved_by_event = moved_y_by_event || moved_x_by_event;

        if !changed_since_last && !moved_by_event {
            return;
        }
        policy.seen.set(Some(now));

        let horizontal_moved = (now.horizontal - policy.mounted_horizontal).abs() > 0.05;
        let left_overscan = now.offset < policy.safe_min_y || now.offset > policy.safe_max_y;
        let height_changed = !policy.all_mounted
            && now.height > 0.0
            && (now.height - policy.mounted_height).abs() > 1.0;

        if (horizontal_moved || left_overscan || height_changed)
            && state.last_relayout_for != Some(now)
        {
            state.last_relayout_for = Some(now);
            shell.invalidate_layout();
        }

        if let Some(report) = &policy.diff_report {
            if !report.pending_anchor {
                state.reported_pending_clear = false;
            }
            let clears_pending = user_initiated
                && moved_by_event
                && report.pending_anchor
                && !state.reported_pending_clear;
            let new_change = if report.change_offsets.is_empty() {
                report.current_change
            } else {
                report
                    .change_offsets
                    .partition_point(|&offset| offset <= now.offset + 0.5)
                    .saturating_sub(1)
            };
            if new_change == report.current_change {
                state.last_reported_change = None;
            }
            let crossed_change = user_initiated
                && moved_y_by_event
                && new_change != report.current_change
                && state.last_reported_change != Some(new_change);
            if clears_pending || crossed_change {
                if clears_pending {
                    state.reported_pending_clear = true;
                }
                if crossed_change {
                    state.last_reported_change = Some(new_change);
                }
                shell.publish(RepositoryAction::DiffViewport {
                    card: report.card,
                    offset: now.offset,
                    height: now.height,
                    horizontal: now.horizontal,
                    user_initiated: true,
                });
            }
        }
    }
    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }
    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
        renderer: &cosmic::Renderer,
    ) -> iced::mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }
    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &cosmic::Renderer,
        viewport: &iced::Rectangle,
        translation: iced::Vector,
    ) -> Option<
        iced::advanced::overlay::Element<'b, RepositoryAction, cosmic::Theme, cosmic::Renderer>,
    > {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: iced::mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        self.content
            .as_widget()
            .a11y_nodes(layout, &tree.children[0], cursor)
    }
}

/// Measures the actual natural-height column after layout. Every child remains
/// part of the ordinary widget tree, including focus, overlays and accessibility.
struct DiffAnnotationMeasure<'a> {
    content: Element<'a, RepositoryAction>,
    identity: AsyncIdentity,
    basis: DiffBasis,
    mode: DiffMode,
    layout_revision: u64,
    review_revision: (u64, u64),
    /// The code row's own height; the rest of a slot is its annotation.
    row_height: f32,
    expected_leading: f32,
    expected: BTreeMap<usize, f32>,
    retained: BTreeMap<usize, f32>,
    slots: Vec<(usize, Option<usize>)>,
    pending_anchor: bool,
}

impl Widget<RepositoryAction, cosmic::Theme, cosmic::Renderer> for DiffAnnotationMeasure<'_> {
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }
    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }
    fn size(&self) -> iced::Size<Length> {
        self.content.as_widget().size()
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &cosmic::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }
    fn update(
        &mut self,
        tree: &mut Tree,
        event: &iced::Event,
        layout: Layout<'_>,
        cursor: iced::mouse::Cursor,
        renderer: &cosmic::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, RepositoryAction>,
        viewport: &iced::Rectangle,
    ) {
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        if matches!(
            event,
            iced::Event::Window(iced::window::Event::RedrawRequested(_))
        ) {
            let mut rows = self.retained.clone();
            let mut leading = 0.0;
            for (child, (_, row)) in layout.children().enumerate().filter_map(|(index, child)| {
                self.slots
                    .iter()
                    .find(|(slot, _)| *slot == index)
                    .map(|slot| (child, slot))
            }) {
                let height = child.bounds().height;
                match row {
                    Some(row) => {
                        rows.insert(*row, (height - self.row_height).max(0.0));
                    }
                    None => leading = height,
                }
            }
            rows.retain(|_, height| height.is_finite() && *height > 0.0);
            if leading != self.expected_leading || rows != self.expected || self.pending_anchor {
                shell.publish(RepositoryAction::DiffAnnotations {
                    identity: self.identity.clone(),
                    basis: self.basis.clone(),
                    mode: self.mode,
                    layout_revision: self.layout_revision,
                    review_revision: self.review_revision,
                    leading,
                    rows: rows.into_iter().collect(),
                });
            }
        }
    }
    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }
    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
        renderer: &cosmic::Renderer,
    ) -> iced::mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }
    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &cosmic::Renderer,
        viewport: &iced::Rectangle,
        translation: iced::Vector,
    ) -> Option<
        iced::advanced::overlay::Element<'b, RepositoryAction, cosmic::Theme, cosmic::Renderer>,
    > {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: iced::mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        self.content
            .as_widget()
            .a11y_nodes(layout, &tree.children[0], cursor)
    }
}

/// A clipped native-text viewport, also used in reverse to keep the split
/// canvas fixed inside its single native horizontal scrollable. No text is
/// truncated or reshaped as the shared coordinate changes.
struct DiffHorizontalContent<'a> {
    content: Element<'a, RepositoryAction>,
    width: Length,
    content_width: f32,
    offset: f32,
    accessible_text: Option<DiffAccessibleText<'a>>,
    viewport: Option<iced::Size>,
}

impl DiffHorizontalContent<'_> {
    /// The translated content, still in the enclosing scrollable's
    /// coordinates. The real X translation is part of the child's layout, so
    /// it must not consume the virtual offset descendants use for screen
    /// positions, popup anchors and operation bounds.
    fn content_layout(layout: Layout<'_>) -> Layout<'_> {
        layout
            .children()
            .next()
            .expect("diff content")
            .with_virtual_offset(layout.virtual_offset())
    }
}

struct DiffHorizontalState {
    a11y_id: iced::advanced::widget::Id,
}

impl Widget<RepositoryAction, cosmic::Theme, cosmic::Renderer> for DiffHorizontalContent<'_> {
    fn tag(&self) -> iced::advanced::widget::tree::Tag {
        iced::advanced::widget::tree::Tag::of::<DiffHorizontalState>()
    }
    fn state(&self) -> iced::advanced::widget::tree::State {
        iced::advanced::widget::tree::State::new(DiffHorizontalState {
            a11y_id: iced::advanced::widget::Id::unique(),
        })
    }
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }
    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }
    fn size(&self) -> iced::Size<Length> {
        iced::Size::new(self.width, Length::Shrink)
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &cosmic::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let child = self.content.as_widget_mut().layout(
            &mut tree.children[0],
            renderer,
            &layout::Limits::new(
                iced::Size::ZERO,
                iced::Size::new(self.content_width, limits.max().height),
            ),
        );
        let size = limits.resolve(self.width, Length::Shrink, child.size());
        layout::Node::with_children(
            size,
            vec![child.move_to(iced::Point::new(-self.offset, 0.0))],
        )
    }
    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &cosmic::Renderer,
        destinations: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        let Some(child) = layout.children().next() else {
            return;
        };
        let mut inner = cosmic::iced::advanced::clipboard::DndDestinationRectangles::new();
        self.content.as_widget().drag_destinations(
            &tree.children[0],
            child.with_virtual_offset(layout.virtual_offset()),
            renderer,
            &mut inner,
        );
        let mut rectangles = inner.into_rectangles();
        crate::workspace_widget::clip_drag_destinations(&mut rectangles, layout.bounds());
        destinations.append(&mut rectangles);
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content.as_widget_mut().operate(
            &mut tree.children[0],
            Self::content_layout(layout),
            renderer,
            operation,
        );
    }
    fn update(
        &mut self,
        tree: &mut Tree,
        event: &iced::Event,
        layout: Layout<'_>,
        cursor: iced::mouse::Cursor,
        renderer: &cosmic::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, RepositoryAction>,
        viewport: &iced::Rectangle,
    ) {
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            Self::content_layout(layout),
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }
    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
    ) {
        use iced::advanced::Renderer as _;
        if let Some(clip) = layout.bounds().intersection(viewport) {
            renderer.with_layer(clip, |renderer| {
                self.content.as_widget().draw(
                    &tree.children[0],
                    renderer,
                    theme,
                    style,
                    Self::content_layout(layout),
                    cursor,
                    &clip,
                );
            });
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
        renderer: &cosmic::Renderer,
    ) -> iced::mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            Self::content_layout(layout),
            cursor,
            viewport,
            renderer,
        )
    }
    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &cosmic::Renderer,
        viewport: &iced::Rectangle,
        translation: iced::Vector,
    ) -> Option<
        iced::advanced::overlay::Element<'b, RepositoryAction, cosmic::Theme, cosmic::Renderer>,
    > {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            Self::content_layout(layout),
            renderer,
            viewport,
            translation,
        )
    }
    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: iced::mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        use iced_accessibility::{
            A11yTree,
            accesskit::{Node, Rect, Role},
        };

        let child_layout = layout.children().next().expect("diff content");
        let mut accessible = if let Some(text) = &self.accessible_text {
            // The pinned native Rich widget draws spans but emits no nodes.
            // Keep the source label separate from its old/new line context.
            let mut node = Node::new(Role::Paragraph);
            node.set_label(text.text);
            match text.lines {
                (Some(old), Some(new)) => {
                    node.set_description(format!("Old line {old}, new line {new}"));
                }
                (Some(old), None) => node.set_description(format!("Old line {old}")),
                (None, Some(new)) => node.set_description(format!("New line {new}")),
                (None, None) => return A11yTree::default(),
            }
            let bounds = child_layout.bounds();
            node.set_bounds(Rect::new(
                f64::from(bounds.x),
                f64::from(bounds.y),
                f64::from(bounds.x + bounds.width),
                f64::from(bounds.y + bounds.height),
            ));
            A11yTree::leaf(
                node,
                tree.state
                    .downcast_ref::<DiffHorizontalState>()
                    .a11y_id
                    .clone(),
            )
        } else {
            self.content
                .as_widget()
                .a11y_nodes(child_layout, &tree.children[0], cursor)
        };

        // Child layout already includes this wrapper's real X translation.
        // Native text ignores virtual offsets: apply the scrollable's offset
        // once, after traversal, so gutters and nested code nodes agree.
        let offset = layout.virtual_offset();
        let clip = self.viewport.map_or_else(
            || layout.bounds(),
            |size| iced::Rectangle::new(layout.position() + offset, size),
        );
        crate::ui_controls::accessible_bounds::place(&mut accessible, offset, Some(clip));
        accessible
    }
}

/// The sentence under the read-only title, about the file that was classified.
fn read_only_detail(path: &Path, reason: &ReadOnlyReason) -> String {
    match reason {
        // A link is followed when it can be, so the sentence has to say why
        // this one was not: the reader's next move differs for each.
        ReadOnlyReason::Symlink { target, refusal } => format!(
            "{} is a symbolic link to {}, {}",
            path.display(),
            target.display(),
            match refusal {
                LinkRefusal::LeavesWorktree =>
                    "which is outside the worktree or reached through another link.",
                LinkRefusal::Dangling => "which does not exist.",
                LinkRefusal::TooManyLinks => "which leads through too many links to follow.",
            }
        ),
        ReadOnlyReason::Binary => format!("{} contains binary data.", path.display()),
        ReadOnlyReason::InvalidUtf8 => format!("{} is not valid UTF-8.", path.display()),
        ReadOnlyReason::Image(message) | ReadOnlyReason::Document(message) => {
            format!("{}: {message}", path.display())
        }
        // The limit that refused the file is not the same limit for a
        // document as for a text buffer, so the sentence names what was
        // actually applied rather than claiming the editable one for both.
        ReadOnlyReason::Oversize { bytes, limit, kind } => format!(
            "{} is {bytes} bytes; {} are limited to {limit} bytes.",
            path.display(),
            match kind {
                OversizeKind::Editable => "editable files",
                OversizeKind::Image => "images",
                OversizeKind::Document => "documents",
            }
        ),
        ReadOnlyReason::NotRegularFile => format!("{} is not a regular file.", path.display()),
    }
}

fn read_only_state(path: &Path, reason: &ReadOnlyReason) -> Element<'static, RepositoryAction> {
    let detail = read_only_detail(path, reason);
    information_state(
        match reason {
            ReadOnlyReason::Image(_)
            | ReadOnlyReason::Oversize {
                kind: OversizeKind::Image,
                ..
            } => "Image preview unavailable",
            ReadOnlyReason::Document(_)
            | ReadOnlyReason::Oversize {
                kind: OversizeKind::Document,
                ..
            } => "Document preview unavailable",
            _ => "Read-only file",
        },
        &detail,
    )
}

/// The card while its file list is still on its way: one spinner, and no
/// caption. The wait is usually a fraction of a second, and a sentence that
/// flashes up and is replaced before it can be read is a flicker rather than
/// a state; the spinner alone says the card is alive and about to fill.
fn loading() -> Element<'static, RepositoryAction> {
    widget::container(crate::ui_controls::activity_spinner(
        24.0,
        crate::design::accent_color,
    ))
    .center(Length::Fill)
    .into()
}

fn information_state<'a>(
    title: impl Into<String>,
    detail: impl Into<String>,
) -> Element<'a, RepositoryAction> {
    information_state_height(title, detail, Length::Fill)
}

fn information_state_height<'a>(
    title: impl Into<String>,
    detail: impl Into<String>,
    height: Length,
) -> Element<'a, RepositoryAction> {
    crate::ui_controls::placeholder(title.into())
        .icon(Icon::Info)
        .detail(detail.into())
        .height(height)
        .into()
}

#[cfg(test)]
mod tests;
