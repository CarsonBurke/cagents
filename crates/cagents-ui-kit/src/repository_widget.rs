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
mod document;
mod document_watch;
mod file_history;
mod file_host;
mod runtime;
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
