//! Public data types, events, and errors at the LSP boundary.

use super::*;

/// Stable identifier of one editor document at the LSP boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LspDocumentId(pub u64);

/// Stable identifier of one client-initiated request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LspRequestId(pub u64);

/// A position in editor-native coordinates: `line` is zero-based, `character`
/// counts Unicode scalar values from the start of the line, and a line's
/// terminator is not part of the line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LspPosition {
    pub line: u32,
    pub character: u32,
}

impl LspPosition {
    #[must_use]
    pub const fn new(line: u32, character: u32) -> Self {
        Self { line, character }
    }
}

/// A half-open range in editor-native coordinates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LspRange {
    pub start: LspPosition,
    pub end: LspPosition,
}

impl LspRange {
    #[must_use]
    pub const fn new(start: LspPosition, end: LspPosition) -> Self {
        Self { start, end }
    }
}

/// One editor edit, in editor-native coordinates. `range` addresses the text
/// as it was *before* this edit and after every preceding edit of the same
/// [`LspManager::change`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspTextEdit {
    pub range: LspRange,
    pub new_text: String,
}

/// The language server and LSP `languageId` selected for a file extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspLanguage {
    /// [`LanguageServerSettings::id`] of the server that claims the extension.
    pub server_id: String,
    /// LSP `languageId` sent in `textDocument/didOpen`.
    pub language_id: String,
}

/// Liveness of the language server backing one document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LspStatus {
    /// No server is configured for this document, or LSP is switched off
    /// entirely by an empty `language_servers` list.
    Disabled,
    /// The configured executable is not installed: `program`, the command's
    /// first word, names no executable file on `PATH`. Restarting cannot fix
    /// this; installing it and retrying can.
    Missing {
        /// [`LanguageServerSettings::id`] of the server that claims the file.
        server: String,
        program: String,
    },
    /// The server could not be used at all: the path cannot be addressed as a
    /// document URI, no async runtime is running, or a limit refused it.
    Unavailable { reason: String },
    /// The process is spawned and `initialize` is in flight.
    Starting,
    /// `initialize` succeeded and the document is synchronised.
    Ready,
    /// The session initialised badly or died. `stderr_tail` is the last
    /// [`STDERR_TAIL_LINES`] lines the server wrote.
    Failed {
        /// [`LanguageServerSettings::id`] of the server that stopped.
        server: String,
        reason: String,
        stderr_tail: Vec<String>,
    },
}

impl LspStatus {
    /// Whether the surface should offer a `Restart` action.
    #[must_use]
    pub fn can_restart(&self) -> bool {
        !matches!(self, Self::Disabled)
    }

    #[must_use]
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready)
    }
}

/// Diagnostic severity, defaulting to [`LspSeverity::Error`] when the server
/// omits it, as the specification leaves that choice to the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LspSeverity {
    Error,
    Warning,
    Information,
    Hint,
}

/// Routine diagnostic previews are bounded independently of the wire frame.
pub const DIAGNOSTIC_PREVIEW_BYTES: usize = 16 * 1024;
#[cfg(test)]
pub(super) const DIAGNOSTIC_TRUNCATED: &str =
    "\n… [preview truncated; copy full diagnostic for complete text]";
#[cfg(not(test))]
const DIAGNOSTIC_TRUNCATED: &str =
    "\n… [preview truncated; copy full diagnostic for complete text]";

/// A UTF-8-safe, visibly truncated prefix. No allocation or full-text scan is
/// needed for a short value; a long value allocates at most the preview budget.
pub fn diagnostic_preview(text: &str) -> std::borrow::Cow<'_, str> {
    if text.len() <= DIAGNOSTIC_PREVIEW_BYTES {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut end = DIAGNOSTIC_PREVIEW_BYTES - DIAGNOSTIC_TRUNCATED.len();
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    std::borrow::Cow::Owned(format!("{}{DIAGNOSTIC_TRUNCATED}", &text[..end]))
}

/// One diagnostic with editor-native coordinates and its complete, immutable
/// protocol payload. Mirrors and shifted ranges share the original strings,
/// related information and opaque server data rather than copying them.
#[derive(Clone)]
pub struct LspDiagnostic {
    pub range: LspRange,
    pub severity: LspSeverity,
    pub protocol: Arc<lsp_types::Diagnostic>,
}

impl std::ops::Deref for LspDiagnostic {
    type Target = lsp_types::Diagnostic;

    fn deref(&self) -> &Self::Target {
        &self.protocol
    }
}

impl PartialEq for LspDiagnostic {
    fn eq(&self, other: &Self) -> bool {
        self.range == other.range
            && self.severity == other.severity
            && (Arc::ptr_eq(&self.protocol, &other.protocol) || self.protocol == other.protocol)
    }
}
impl Eq for LspDiagnostic {}

impl std::fmt::Debug for LspDiagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LspDiagnostic")
            .field("range", &self.range)
            .field("severity", &self.severity)
            .field("message", &diagnostic_preview(&self.message))
            .finish_non_exhaustive()
    }
}

impl LspDiagnostic {
    /// Construct a local diagnostic; server diagnostics retain the actual wire
    /// object instead, including its original UTF-16 range and opaque data.
    pub fn new(
        range: LspRange,
        severity: LspSeverity,
        message: String,
        source: Option<String>,
        code: Option<String>,
    ) -> Self {
        Self {
            range,
            severity,
            protocol: Arc::new(lsp_types::Diagnostic {
                range: lsp_types::Range::new(
                    lsp_types::Position::new(range.start.line, range.start.character),
                    lsp_types::Position::new(range.end.line, range.end.character),
                ),
                severity: Some(match severity {
                    LspSeverity::Error => lsp_types::DiagnosticSeverity::ERROR,
                    LspSeverity::Warning => lsp_types::DiagnosticSeverity::WARNING,
                    LspSeverity::Information => lsp_types::DiagnosticSeverity::INFORMATION,
                    LspSeverity::Hint => lsp_types::DiagnosticSeverity::HINT,
                }),
                message,
                source,
                code: code.map(lsp_types::NumberOrString::String),
                ..Default::default()
            }),
        }
    }

    pub fn message_preview(&self) -> std::borrow::Cow<'_, str> {
        diagnostic_preview(&self.message)
    }

    /// Bounded origin text; combine only bounded pieces before formatting so a
    /// pathological source/code cannot allocate its complete value in a view.
    pub fn origin_preview(&self) -> String {
        let source = self.source.as_deref().unwrap_or("");
        let code = match &self.code {
            Some(lsp_types::NumberOrString::String(code)) => {
                std::borrow::Cow::Borrowed(code.as_str())
            }
            Some(lsp_types::NumberOrString::Number(code)) => {
                std::borrow::Cow::Owned(code.to_string())
            }
            None => std::borrow::Cow::Borrowed(""),
        };
        if source.is_empty() {
            return diagnostic_preview(&code).into_owned();
        }
        if code.is_empty() {
            return diagnostic_preview(source).into_owned();
        }
        diagnostic_preview(&format!(
            "{} {}",
            diagnostic_preview(source),
            diagnostic_preview(&code)
        ))
        .into_owned()
    }

    /// Full protocol JSON is materialized only after an explicit copy action.
    /// It preserves message, source, numeric/string code, related info and data.
    pub fn copy_text(&self) -> String {
        // Compact JSON avoids multiplying deeply nested opaque data with
        // indentation when a user requests the complete payload.
        serde_json::to_string(self.protocol.as_ref()).expect("diagnostic JSON is serializable")
    }
}

/// Shifts `range` through a sequence of exact editor changes, returning the
/// updated range and whether any edit touched or crossed it.
///
/// Insertions at a range's beginning move it with the original text;
/// insertions at its end stay outside the span. Replaced portions clamp to
/// the replacement rather than leaving ranges aimed at unrelated lines.
#[must_use]
pub fn shift_range(mut range: LspRange, edits: &[LspTextEdit]) -> (LspRange, bool) {
    let mut overlapped = false;
    for edit in edits {
        let mut ending = edit.range.start;
        for character in edit.new_text.chars() {
            if character == '\n' {
                ending.line = ending.line.saturating_add(1);
                ending.character = 0;
            } else {
                ending.character = ending.character.saturating_add(1);
            }
        }
        // CRLF's carriage return is not counted on its completed line. The
        // final line contains no LF, so only its scalar count is used above.
        if edit_overlaps_range(edit, range) {
            overlapped = true;
        }
        let point = range.start == range.end;
        range.start = shift_diagnostic_position(range.start, edit.range, ending, true);
        range.end = shift_diagnostic_position(range.end, edit.range, ending, point);
        range.end = range.end.max(range.start);
    }
    (range, overlapped)
}

fn edit_overlaps_range(edit: &LspTextEdit, target: LspRange) -> bool {
    let touches_ident_start = edit.range.end == target.start
        && edit
            .new_text
            .chars()
            .last()
            .is_some_and(|ch| ch.is_alphanumeric() || ch == '_');
    let touches_ident_end = edit.range.start == target.end
        && edit
            .new_text
            .chars()
            .next()
            .is_some_and(|ch| ch.is_alphanumeric() || ch == '_');
    if target.start == target.end {
        (edit.range.start < edit.range.end
            && edit.range.start <= target.start
            && target.start <= edit.range.end)
            || touches_ident_start
            || touches_ident_end
    } else if edit.range.start == edit.range.end {
        (edit.range.start > target.start && edit.range.start < target.end)
            || touches_ident_start
            || touches_ident_end
    } else {
        (edit.range.start < target.end && edit.range.end > target.start)
            || touches_ident_start
            || touches_ident_end
    }
}

/// Retains standing diagnostics through a sequence of exact editor changes.
/// Insertions at a diagnostic's beginning move it with the original text;
/// insertions at its end stay outside the underline. Replaced portions clamp
/// to the replacement rather than leaving ranges aimed at unrelated lines.
pub fn shift_diagnostics(items: &mut [LspDiagnostic], edits: &[LspTextEdit]) {
    for item in items.iter_mut() {
        (item.range, _) = shift_range(item.range, edits);
    }
}

fn shift_diagnostic_position(
    at: LspPosition,
    old: LspRange,
    new_end: LspPosition,
    right: bool,
) -> LspPosition {
    if at < old.start {
        return at;
    }
    if old.start == old.end && at == old.start {
        return if right { new_end } else { old.start };
    }
    if at < old.end {
        return if right { old.start } else { new_end };
    }
    if at.line == old.end.line {
        LspPosition::new(
            new_end.line,
            new_end
                .character
                .saturating_add(at.character.saturating_sub(old.end.character)),
        )
    } else {
        LspPosition::new(
            new_end
                .line
                .saturating_add(at.line.saturating_sub(old.end.line)),
            at.character,
        )
    }
}

/// Completion item kind, used only to pick an icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LspCompletionKind {
    Text,
    Method,
    Function,
    Constructor,
    Field,
    Variable,
    Class,
    Interface,
    Module,
    Property,
    Unit,
    Value,
    Enum,
    Keyword,
    Snippet,
    Color,
    File,
    Reference,
    Folder,
    EnumMember,
    Constant,
    Struct,
    Event,
    Operator,
    TypeParameter,
}

/// One snippet tab stop, as a byte range into [`LspSnippet::text`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspSnippetStop {
    /// Tab-stop index. `$0` is the final cursor position and sorts last.
    pub index: u32,
    pub range: Range<usize>,
}

/// An expanded snippet: literal text plus the tab stops the editor cycles
/// through, in visit order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspSnippet {
    pub text: String,
    pub stops: Vec<LspSnippetStop>,
}

/// How the editor must apply one completion.
///
/// `range` is always populated: when the server supplies neither `textEdit`
/// nor `insertText`, it is the identifier prefix immediately before the
/// requested position, so the editor never has to guess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspCompletionEdit {
    /// The range to replace when inserting.
    pub range: LspRange,
    /// The wider range offered by an `InsertReplaceEdit`, when the server
    /// distinguished insert from replace.
    pub replace_range: Option<LspRange>,
    /// Literal replacement text. Equal to [`LspSnippet::text`] when `snippet`
    /// is set, so a caller without snippet support stays correct.
    pub new_text: String,
    /// Present only when the server marked the item as a snippet.
    pub snippet: Option<LspSnippet>,
}

/// One completion candidate, already converted to editor-native coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspCompletionItem {
    pub label: String,
    pub kind: Option<LspCompletionKind>,
    pub detail: Option<String>,
    pub documentation: Option<String>,
    pub sort_text: Option<String>,
    pub filter_text: Option<String>,
    pub preselect: bool,
    pub deprecated: bool,
    pub edit: LspCompletionEdit,
    /// Extra edits (imports, `use` lines) applied together with `edit`.
    pub additional_edits: Vec<LspCompletionEdit>,
}

/// Which navigation request produced a location list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LocationKind {
    Definition,
    References,
}

/// What a location points at, and therefore how it may be opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LspTarget {
    /// A file inside the requesting worktree: open a normal editable tab.
    Workspace { path: PathBuf },
    /// A file outside the requesting worktree: open a read-only
    /// external-source tab.
    External { path: PathBuf },
    /// A non-`file:` URI. Listed for the user, never written.
    Uri { uri: String },
}

/// Which coordinate space a [`LspLocation::range`] is expressed in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LspCoordinates {
    /// Converted against a known snapshot; editor-native scalar offsets.
    Scalar,
    /// The target's text is not open at the LSP boundary, so the range is
    /// still in protocol UTF-16 code units and must be converted by whoever
    /// loads the file.
    Utf16,
}

/// One definition or reference result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspLocation {
    pub target: LspTarget,
    pub range: LspRange,
    pub coordinates: LspCoordinates,
}

/// The edits a server asks for in one file, each addressed against the file
/// as it was when the server answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspFileEdits {
    /// Inside the requesting worktree.
    pub path: PathBuf,
    pub edits: Vec<LspTextEdit>,
    /// `Scalar` in the document the request was about, whose text is known
    /// here, and `Utf16` in every other file.
    pub coordinates: LspCoordinates,
}

/// Edits that belong together, across the files of a worktree: applied in
/// part they would leave code that doesn't build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspWorkspaceEdit {
    pub files: Vec<LspFileEdits>,
}

/// A file as it was read, to show a server that has no document for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspFileText {
    pub path: PathBuf,
    pub text: Arc<str>,
}

/// Something a server offers to do about a piece of text, such as adding a
/// missing import.
#[derive(Debug, Clone, PartialEq)]
pub struct LspCodeAction {
    pub title: String,
    /// The offer as the server made it, which is what it resolves into edits.
    pub(super) action: Arc<lsp_types::CodeAction>,
}

impl LspCodeAction {
    /// This offer among `offers`, made for the same text at another time.
    /// Servers give offers no identity, so one that reads like another in
    /// all it says of itself can't be told from it.
    pub fn again_in<'a>(&self, offers: &'a [Self]) -> Result<&'a Self, LspError> {
        let mut same = offers.iter().filter(|offer| {
            offer.title == self.title
                && offer.action.kind == self.action.kind
                && offer.action.is_preferred == self.action.is_preferred
                && offer.action.diagnostics == self.action.diagnostics
        });
        match (same.next(), same.next()) {
            (Some(offer), None) => Ok(offer),
            (Some(_), Some(_)) => Err(LspError::AmbiguousFix),
            (None, _) => Err(LspError::NothingToChange),
        }
    }
}

/// The task a server is working on, forwarded for a status line. Each says all
/// that is known of it, so one may replace another that was never read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspProgress {
    pub token: String,
    pub title: String,
    pub message: Option<String>,
    pub percentage: Option<u32>,
    /// It has ended, and nothing else is running.
    pub done: bool,
}

/// Authority to deliver one document's current server status or progress.
/// Only the manager and its bound producer can mint this capability.
#[derive(Clone)]
pub struct LspDelivery(pub(super) Arc<DeliveryState>);

pub(super) struct DeliveryState {
    pub(super) active: AtomicBool,
    pub(super) session: Option<Arc<AtomicBool>>,
}

impl fmt::Debug for LspDelivery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LspDelivery").finish_non_exhaustive()
    }
}

impl PartialEq for LspDelivery {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl LspDelivery {
    #[cfg(test)]
    pub(crate) fn active_for_test() -> Self {
        Self(Arc::new(DeliveryState {
            active: AtomicBool::new(true),
            session: None,
        }))
    }

    pub(super) fn active(&self) -> bool {
        self.0.active.load(Ordering::Acquire)
            && self
                .0
                .session
                .as_ref()
                .is_none_or(|retired| !retired.load(Ordering::Acquire))
    }
}

/// Everything the runtime pushes to the application.
#[derive(Debug, Clone, PartialEq)]
pub enum LspEvent {
    /// Discovery completed off the UI thread. The application acknowledges it
    /// with `LspManager::finish_discovery`; closed/replaced documents are ignored.
    RootDiscovered {
        doc: LspDocumentId,
        ticket: u64,
        root: PathBuf,
    },
    /// Cached process metrics were refreshed by a background worker.
    Resources { doc: LspDocumentId },
    /// Current diagnostics for `doc` as of `version`. Always a full
    /// replacement, never a delta.
    Diagnostics {
        doc: LspDocumentId,
        version: i32,
        items: Vec<LspDiagnostic>,
    },
    Completion {
        request: LspRequestId,
        doc: LspDocumentId,
        items: Vec<LspCompletionItem>,
    },
    Hover {
        request: LspRequestId,
        doc: LspDocumentId,
        markdown: Option<String>,
        range: Option<LspRange>,
    },
    Locations {
        request: LspRequestId,
        doc: LspDocumentId,
        kind: LocationKind,
        items: Vec<LspLocation>,
    },
    /// Edits that lay the document out, each addressed against the text the
    /// request was made for. None overlap.
    Formatting {
        request: LspRequestId,
        doc: LspDocumentId,
        edits: Vec<LspTextEdit>,
    },
    /// What the server offers to do, best first. Every one can be asked for
    /// its edits.
    CodeActions {
        request: LspRequestId,
        doc: LspDocumentId,
        items: Vec<LspCodeAction>,
    },
    /// The edits a rename or an offered action makes, never empty.
    WorkspaceEdit {
        request: LspRequestId,
        doc: LspDocumentId,
        edit: LspWorkspaceEdit,
    },
    Status {
        doc: LspDocumentId,
        status: LspStatus,
        delivery: LspDelivery,
    },
    Progress {
        doc: LspDocumentId,
        progress: LspProgress,
        delivery: LspDelivery,
    },
    /// The server had an error to show the person, such as a workspace it
    /// couldn't load.
    ServerMessage {
        doc: LspDocumentId,
        text: String,
        delivery: LspDelivery,
    },
    /// A request produced no usable answer. Superseded requests report
    /// [`LspError::Cancelled`].
    RequestFailed {
        request: LspRequestId,
        doc: LspDocumentId,
        error: LspError,
    },
    /// The editor's edits could not be converted against this runtime's
    /// snapshot, so the whole document was resent. The buffer is intact; the
    /// two sides had drifted apart.
    DocumentDesynced {
        doc: LspDocumentId,
        version: i32,
        error: LspError,
    },
}

impl LspEvent {
    /// The attachment to which the event is addressed.
    pub const fn document(&self) -> LspDocumentId {
        match self {
            Self::RootDiscovered { doc, .. }
            | Self::Resources { doc }
            | Self::Diagnostics { doc, .. }
            | Self::Completion { doc, .. }
            | Self::Hover { doc, .. }
            | Self::Locations { doc, .. }
            | Self::Formatting { doc, .. }
            | Self::CodeActions { doc, .. }
            | Self::WorkspaceEdit { doc, .. }
            | Self::Status { doc, .. }
            | Self::Progress { doc, .. }
            | Self::ServerMessage { doc, .. }
            | Self::RequestFailed { doc, .. }
            | Self::DocumentDesynced { doc, .. } => *doc,
        }
    }
}

/// Why a conversion or request was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LspError {
    #[error("document {0} is not open at the LSP boundary")]
    UnknownDocument(u64),
    #[error("no language server is running for this document")]
    NoServer,
    #[error("result applies to version {result} but the document is at version {current}")]
    StaleVersion { result: i32, current: i32 },
    #[error("line {line} character {character} is outside the version {version} snapshot")]
    PositionOutOfRange {
        line: u32,
        character: u32,
        version: i32,
    },
    #[error("UTF-16 offset {character} on line {line} splits a surrogate pair")]
    SplitSurrogate { line: u32, character: u32 },
    #[error("range start is after range end")]
    InvertedRange,
    #[error("the edit batch does not reconstruct the document it claims to produce")]
    InconsistentEdits,
    #[error("the document's LSP version stream is exhausted")]
    VersionExhausted,
    #[error("path {0} is not valid UTF-8 and cannot be used as an LSP document URI")]
    NonUtf8Path(String),
    #[error("path {0} cannot be represented as a file URI")]
    UnrepresentablePath(String),
    #[error("the server replied with an error: {0}")]
    Protocol(String),
    #[error("the language server doesn't offer this")]
    Unsupported,
    #[error("the language server found nothing to change")]
    NothingToChange,
    #[error("it would also change {0}, which is outside this folder")]
    OutsideWorktree(String),
    #[error("it would also create, rename or delete files")]
    FileOperations,
    #[error("the language server offers this more than once, and it isn't clear which was chosen")]
    AmbiguousFix,
    #[error(
        "another pane has {0} open with different text. Save or reload it there, then try again"
    )]
    OpenElsewhere(String),
    #[error("it reaches more text than the language server can be shown at once")]
    TooMuchText,
    #[error("superseded by a newer request")]
    Cancelled,
    /// The server dropped the request because the document changed while it
    /// was computing the answer (JSON-RPC `ContentModified`, -32801).
    #[error("the document changed before the server answered")]
    ContentModified,
}

impl LspError {
    /// Whether this failure is the ordinary end of a request the buffer has
    /// moved past, rather than something wrong with the server or the
    /// document. Every one of these describes text or a request the user no
    /// longer has; reporting them would only show noise that resolves itself
    /// on the next request.
    #[must_use]
    pub const fn is_superseded(&self) -> bool {
        matches!(
            self,
            Self::Cancelled
                | Self::ContentModified
                | Self::StaleVersion { .. }
                | Self::UnknownDocument(_)
        )
    }
}
