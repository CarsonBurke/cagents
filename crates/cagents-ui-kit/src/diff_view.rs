//! Immutable native diff models computed away from the application update thread.

use std::{
    borrow::Cow,
    collections::HashMap,
    hash::{Hash, Hasher},
    ops::Range,
    path::Path,
    sync::{Arc, LazyLock, Weak},
};

use imara_diff::{Algorithm, Diff, InternedInput};

use crate::repository::{
    CancellationToken, DiffBasis, DiffContent, DiffRequest, RepoPath, RepositoryService,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiffMode {
    Inline,
    Split,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffRowKind {
    Context,
    Addition,
    Deletion,
    Modification,
}

/// One displayed line's text, referencing a byte slice of [`DiffModel::before`]
/// or [`DiffModel::after`] without duplicating unchanged context lines across
/// inline and split rows. Only lines whose displayed form appends a line-ending
/// marker (such as `[CRLF]`) allocate owned text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffLineText {
    Before(u32, u32),
    After(u32, u32),
    Owned(Box<String>),
}

impl DiffLineText {
    #[inline]
    fn as_str<'a>(&'a self, before: &'a str, after: &'a str) -> &'a str {
        match self {
            Self::Before(start, end) => &before[*start as usize..*end as usize],
            Self::After(start, end) => &after[*start as usize..*end as usize],
            Self::Owned(text) => text.as_str(),
        }
    }

    fn from_slice(before_side: bool, start: usize, end: usize, text: &str) -> Self {
        match (u32::try_from(start), u32::try_from(end)) {
            (Ok(start), Ok(end)) => {
                if before_side {
                    Self::Before(start, end)
                } else {
                    Self::After(start, end)
                }
            }
            _ => Self::Owned(Box::new(text.to_owned())),
        }
    }
}

impl From<&str> for DiffLineText {
    fn from(text: &str) -> Self {
        Self::Owned(Box::new(text.to_owned()))
    }
}

impl From<String> for DiffLineText {
    fn from(text: String) -> Self {
        Self::Owned(Box::new(text))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineDiffRow {
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
    pub text: DiffLineText,
    pub kind: DiffRowKind,
    /// UTF-8 byte ranges in the displayed text, computed once on the diff worker.
    pub changed: Vec<Range<usize>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitDiffRow {
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
    pub old_text: Option<DiffLineText>,
    pub new_text: Option<DiffLineText>,
    pub kind: DiffRowKind,
    pub old_changed: Vec<Range<usize>>,
    pub new_changed: Vec<Range<usize>>,
}

/// One change region, as 0-based line ranges of each side's text.
///
/// A pure insertion has an empty `before` range at the line it goes before,
/// and a pure deletion an empty `after` range.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DiffHunk {
    pub before: Range<u32>,
    pub after: Range<u32>,
}

/// One hunk of one comparison, as an action drawn from it names it.
///
/// It holds the comparison's texts weakly, which keeps their allocations
/// from being reused, so it never matches a later comparison that merely has
/// a hunk with the same line ranges.
#[derive(Debug, Clone)]
pub struct HunkRef {
    pub hunk: DiffHunk,
    texts: [Weak<str>; 2],
}

/// The side of a comparison a hunk patch is checked against and changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatchTarget {
    /// The old side takes the hunk's new lines: staging a working-tree hunk
    /// into the index.
    Before,
    /// The new side gives the hunk's lines back: unstaging an index hunk.
    After,
}

/// What comparing lines without their whitespace left out of a [`DiffModel`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IgnoredWhitespace {
    /// The unchanged split rows whose sides differ in whitespace, in order.
    pub hidden: Vec<usize>,
    /// The 0-based new-side lines that an exact comparison counts as added.
    pub added: Vec<usize>,
    /// Whether an exact comparison has other hunks: it shows hidden changes,
    /// and can take another line for the one that moved.
    pub other_hunks: bool,
}

/// Immutable row, hunk, and unchanged-run collections of a [`DiffModel`],
/// shared behind an [`Arc`] so [`color_diff`] can attach syntax highlighting
/// in O(1) without deep-cloning every row and intraline change range.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiffRows {
    /// Every change region, in file order: hunk `i` is the one whose rows
    /// start at `change_starts(mode)[i]`.
    pub hunks: Vec<DiffHunk>,
    /// Set when the lines were compared without their whitespace.
    pub ignored_whitespace: Option<IgnoredWhitespace>,
    pub inline_rows: Vec<InlineDiffRow>,
    pub split_rows: Vec<SplitDiffRow>,
    pub inline_change_starts: Vec<usize>,
    pub split_change_starts: Vec<usize>,
    /// Maximal runs of unchanged rows, in file order, for `[inline, split]`.
    /// Both layouts hold the same runs with the same lengths, so run `i` of
    /// one names exactly the lines of run `i` of the other; only their row
    /// indices differ. Presentation decides how much of each run to fold.
    pub unchanged: [Vec<Range<usize>>; 2],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffModel {
    /// Complete line extents, retained for constant-time review anchor checks.
    pub line_counts: [usize; 2],
    /// Exact source baseline, including original line endings and final newline.
    pub before: Arc<str>,
    /// Exact compared text, as exact as [`Self::before`].
    pub after: Arc<str>,
    /// Digest of both texts and how they were compared: comparisons with the
    /// same one have the same rows.
    pub rows_digest: u64,
    /// Whether `[before, after]` was a path that does not exist, which reads
    /// as empty text. Creating or deleting a file is a whole-file change, not
    /// a hunk of one.
    pub absent: [bool; 2],
    /// Whether the mode of `[before, after]` lets the file be run.
    pub executable: [bool; 2],
    /// Immutable row and hunk collections shared across plain and coloured builds.
    pub rows: Arc<DiffRows>,
    pub additions: u32,
    pub deletions: u32,
    /// Shaped logical-pixel extents for [light, dark], rounded up on the worker.
    pub max_line_width: [u32; 2],
    /// The font [`Self::max_line_width`] was measured with, or `None` when
    /// widths have not been measured.
    pub(crate) measured_font: Option<cosmic::iced::Font>,
    pub syntax: DiffSyntax,
}

impl std::ops::Deref for DiffModel {
    type Target = DiffRows;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.rows
    }
}

/// Compact syntax span (16 bytes, `Copy`): UTF-8 byte offsets within a line,
/// optional RGBA8 foreground color, and bold/italic emphasis flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyntaxSpan {
    start: u32,
    end: u32,
    rgba: [u8; 4],
    flags: u8,
}

impl SyntaxSpan {
    const BOLD: u8 = 1 << 0;
    const ITALIC: u8 = 1 << 1;
    const HAS_COLOR: u8 = 1 << 2;

    fn from_style(
        range: Range<usize>,
        color: Option<highlighting::Color>,
        font_style: Option<highlighting::FontStyle>,
    ) -> Self {
        let mut flags = 0u8;
        let rgba = match color {
            Some(color) => {
                flags |= Self::HAS_COLOR;
                [color.r, color.g, color.b, color.a]
            }
            None => [0; 4],
        };
        if let Some(style) = font_style {
            if style.contains(highlighting::FontStyle::BOLD) {
                flags |= Self::BOLD;
            }
            if style.contains(highlighting::FontStyle::ITALIC) {
                flags |= Self::ITALIC;
            }
        }
        Self {
            start: u32::try_from(range.start).unwrap_or(u32::MAX),
            end: u32::try_from(range.end).unwrap_or(u32::MAX),
            rgba,
            flags,
        }
    }

    #[inline]
    pub(crate) fn range(self) -> Range<usize> {
        self.start as usize..self.end as usize
    }

    #[inline]
    pub(crate) fn color(self) -> Option<cosmic::iced::Color> {
        (self.flags & Self::HAS_COLOR != 0).then(|| {
            cosmic::iced::Color::from_rgba8(
                self.rgba[0],
                self.rgba[1],
                self.rgba[2],
                self.rgba[3] as f32 / 255.0,
            )
        })
    }

    #[inline]
    pub(crate) fn font(self) -> Option<cosmic::iced::Font> {
        crate::syntax_theme::emphasized(
            cosmic::iced::Font::MONOSPACE,
            self.flags & Self::BOLD != 0,
            self.flags & Self::ITALIC != 0,
        )
    }

    #[inline]
    fn has_font_style(self) -> bool {
        self.flags & (Self::BOLD | Self::ITALIC) != 0
    }

    #[cfg(test)]
    fn from_parts(
        range: Range<usize>,
        color: Option<cosmic::iced::Color>,
        font: Option<cosmic::iced::Font>,
    ) -> Self {
        let mut flags = 0u8;
        let rgba = match color {
            Some(color) => {
                flags |= Self::HAS_COLOR;
                [
                    (color.r * 255.0).round() as u8,
                    (color.g * 255.0).round() as u8,
                    (color.b * 255.0).round() as u8,
                    (color.a * 255.0).round() as u8,
                ]
            }
            None => [0; 4],
        };
        if let Some(font) = font {
            if font.weight == cosmic::iced::font::Weight::Bold {
                flags |= Self::BOLD;
            }
            if font.style == cosmic::iced::font::Style::Italic {
                flags |= Self::ITALIC;
            }
        }
        Self {
            start: u32::try_from(range.start).unwrap_or(u32::MAX),
            end: u32::try_from(range.end).unwrap_or(u32::MAX),
            rgba,
            flags,
        }
    }
}

/// Flat, contiguous storage for one palette's highlighted spans across all
/// lines of a side, avoiding per-line `Vec` heap allocations.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct PackedPalette {
    spans: Vec<SyntaxSpan>,
    /// `offsets.len() == line_count + 1` (or empty when `line_count == 0`).
    offsets: Vec<u32>,
}

impl PackedPalette {
    fn with_capacity(lines: usize) -> Self {
        let mut offsets = Vec::with_capacity(lines.saturating_add(1));
        offsets.push(0);
        Self {
            spans: Vec::with_capacity(lines.saturating_mul(4)),
            offsets,
        }
    }

    fn push_line(&mut self, spans: &[SyntaxSpan]) {
        if self.offsets.is_empty() {
            self.offsets.push(0);
        }
        self.spans.extend_from_slice(spans);
        self.offsets
            .push(u32::try_from(self.spans.len()).expect("syntax spans within u32"));
    }

    fn line_count(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    fn line(&self, index: usize) -> &[SyntaxSpan] {
        let Some(&start) = self.offsets.get(index) else {
            return &[];
        };
        let Some(&end) = self.offsets.get(index + 1) else {
            return &[];
        };
        &self.spans[start as usize..end as usize]
    }

    fn shrink_to_fit(&mut self) {
        self.spans.shrink_to_fit();
        self.offsets.shrink_to_fit();
    }
}

/// One side's highlighted spans for light and (when distinct) dark palettes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct PackedSyntax {
    light: PackedPalette,
    /// `None` when the dark palette is identical to `light` (non-`Auto` themes).
    dark: Option<PackedPalette>,
    /// Whether any span carries bold or italic style (affects glyph metrics).
    has_font_style: bool,
}

impl PackedSyntax {
    fn with_capacity(lines: usize, distinct_palettes: bool) -> Self {
        Self {
            light: PackedPalette::with_capacity(lines),
            dark: distinct_palettes.then(|| PackedPalette::with_capacity(lines)),
            has_font_style: false,
        }
    }

    fn push_line(&mut self, light: &[SyntaxSpan], dark: &[SyntaxSpan]) {
        if !self.has_font_style
            && (light.iter().any(|span| span.has_font_style())
                || dark.iter().any(|span| span.has_font_style()))
        {
            self.has_font_style = true;
        }
        self.light.push_line(light);
        if let Some(palette) = &mut self.dark {
            palette.push_line(dark);
        }
    }

    fn line_count(&self) -> usize {
        self.light.line_count()
    }

    fn line(&self, index: usize, dark: bool) -> &[SyntaxSpan] {
        if dark && let Some(palette) = &self.dark {
            palette.line(index)
        } else {
            self.light.line(index)
        }
    }

    fn has_distinct_palettes(&self) -> bool {
        self.dark.is_some()
    }

    fn shrink_to_fit(&mut self) {
        self.light.shrink_to_fit();
        if let Some(palette) = &mut self.dark {
            palette.shrink_to_fit();
        }
    }
}

/// Stride (in lines) between saved parser checkpoints in a cached baseline.
const BASELINE_CHECKPOINT_STRIDE: usize = 128;

/// Highlighted baseline (`before`) side together with sparse lexical state
/// checkpoints so edits only reparse the changed region and at most
/// `BASELINE_CHECKPOINT_STRIDE - 1` leading/trailing lines.
#[derive(Debug)]
struct CachedBaseline {
    lines: PackedSyntax,
    /// Parser `(ParseState, ScopeStack)` before line `i * BASELINE_CHECKPOINT_STRIDE`.
    checkpoints: Vec<(parsing::ParseState, parsing::ScopeStack)>,
}

#[derive(Debug, Clone, Default)]
enum DiffSyntaxNew {
    #[default]
    SameAsOld,
    Patched {
        /// Leading lines shared directly with `old[0..prefix]`.
        prefix: usize,
        /// Newly highlighted lines for `prefix..prefix + middle.line_count()`.
        middle: Arc<PackedSyntax>,
        /// Starting line index in `old` for the shared trailing suffix.
        /// Equal to `old.lines.line_count()` when no suffix lines are shared.
        suffix_old_start: usize,
    },
}

/// Full-side lexical state, cached for the light and dark palettes of one
/// syntax theme. A context row can have different syntax on each side after a
/// comment delimiter changes.
#[derive(Debug, Clone, Default)]
pub struct DiffSyntax {
    old: Option<Arc<CachedBaseline>>,
    new: DiffSyntaxNew,
    /// Which palette pair `old` and `new` were coloured from. Two models built
    /// from the same text under different themes are genuinely different
    /// models, so this belongs in the identity the cache compares.
    theme: crate::settings::SyntaxTheme,
    /// The colours these plain rows are shown without until they arrive.
    awaited: Option<Arc<AwaitedColors>>,
}

/// Colouring that a worker still does for rows already shown. Nobody waits for
/// it once the last copy of those rows is gone, so that stops it.
#[derive(Debug)]
struct AwaitedColors {
    request: u64,
    cancellation: CancellationToken,
}

impl Drop for AwaitedColors {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

impl PartialEq for DiffSyntax {
    fn eq(&self, other: &Self) -> bool {
        if self.theme != other.theme {
            return false;
        }
        let old_eq = match (&self.old, &other.old) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a.lines == b.lines,
            (Some(a), None) | (None, Some(a)) => a.lines.line_count() == 0,
        };
        if !old_eq {
            return false;
        }
        if matches!(
            (&self.new, &other.new),
            (DiffSyntaxNew::SameAsOld, DiffSyntaxNew::SameAsOld)
        ) {
            return true;
        }
        let new_len = self.new_line_count();
        if new_len != other.new_line_count() {
            return false;
        }
        for dark in [false, true] {
            for index in 0..new_len {
                let line = Some((index + 1) as u32);
                if self.line(false, line, dark) != other.line(false, line, dark) {
                    return false;
                }
            }
        }
        true
    }
}

impl Eq for DiffSyntax {}

impl DiffSyntax {
    pub fn line(&self, old: bool, line: Option<u32>, dark: bool) -> &[SyntaxSpan] {
        let Some(index) = line
            .and_then(|line| line.checked_sub(1))
            .map(|line| line as usize)
        else {
            return &[];
        };
        let Some(baseline) = &self.old else {
            return &[];
        };
        if old {
            return baseline.lines.line(index, dark);
        }
        match &self.new {
            DiffSyntaxNew::SameAsOld => baseline.lines.line(index, dark),
            DiffSyntaxNew::Patched {
                prefix,
                middle,
                suffix_old_start,
            } => {
                if index < *prefix {
                    baseline.lines.line(index, dark)
                } else if index < *prefix + middle.line_count() {
                    middle.line(index - *prefix, dark)
                } else {
                    baseline.lines.line(
                        *suffix_old_start + (index - *prefix - middle.line_count()),
                        dark,
                    )
                }
            }
        }
    }

    fn new_line_count(&self) -> usize {
        let Some(baseline) = &self.old else {
            return 0;
        };
        let old_len = baseline.lines.line_count();
        match &self.new {
            DiffSyntaxNew::SameAsOld => old_len,
            DiffSyntaxNew::Patched {
                prefix,
                middle,
                suffix_old_start,
            } => *prefix + middle.line_count() + old_len.saturating_sub(*suffix_old_start),
        }
    }

    fn has_distinct_palettes(&self) -> bool {
        self.old
            .as_ref()
            .is_some_and(|baseline| baseline.lines.has_distinct_palettes())
            || matches!(&self.new, DiffSyntaxNew::Patched { middle, .. } if middle.has_distinct_palettes())
    }

    fn has_font_style(&self) -> bool {
        self.old
            .as_ref()
            .is_some_and(|baseline| baseline.lines.has_font_style)
            || matches!(&self.new, DiffSyntaxNew::Patched { middle, .. } if middle.has_font_style)
    }

    /// Whether context row `(old_line, new_line)` is guaranteed to have
    /// identical syntax spans on both sides (so measurement need not repeat it).
    fn context_sides_share_syntax(&self, old_line: Option<u32>, new_line: Option<u32>) -> bool {
        let (Some(old_idx), Some(new_idx)) = (
            old_line
                .and_then(|line| line.checked_sub(1))
                .map(|line| line as usize),
            new_line
                .and_then(|line| line.checked_sub(1))
                .map(|line| line as usize),
        ) else {
            return false;
        };
        match &self.new {
            DiffSyntaxNew::SameAsOld => old_idx == new_idx,
            DiffSyntaxNew::Patched {
                prefix,
                middle,
                suffix_old_start,
            } => {
                (new_idx < *prefix && old_idx == new_idx)
                    || (new_idx >= *prefix + middle.line_count()
                        && old_idx == *suffix_old_start + (new_idx - *prefix - middle.line_count()))
            }
        }
    }

    #[cfg(test)]
    fn to_side_lines(&self, old: bool) -> SyntaxLines {
        let count = if old {
            self.old
                .as_ref()
                .map_or(0, |baseline| baseline.lines.line_count())
        } else {
            self.new_line_count()
        };
        [false, true].map(|dark| {
            (0..count)
                .map(|index| self.line(old, Some((index + 1) as u32), dark).to_vec())
                .collect()
        })
    }
}

/// The bundled grammar token for `path`: named files that a bare extension
/// would misread, then the lowercased extension, then the file name. CUDA uses
/// the bundled C++ grammar (there is no bundled CUDA grammar).
pub fn syntax_token(path: &Path) -> String {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let extension = path
        .extension()
        .map(|extension| extension.to_string_lossy().to_lowercase());
    match name {
        "CMakeLists.txt" => "CMake".to_owned(),
        "Cargo.lock" => "TOML".to_owned(),
        ".bashrc" | ".bash_profile" | ".bash_login" => "Bash".to_owned(),
        ".env" => "DotENV".to_owned(),
        _ if name.starts_with("Dockerfile.") => "Dockerfile".to_owned(),
        _ => match extension.as_deref() {
            Some("cu" | "cuh") => "C++".to_owned(),
            Some("mjs" | "cjs") => "JavaScript".to_owned(),
            Some("mts" | "cts") => "TypeScript".to_owned(),
            Some(extension) => extension.to_owned(),
            None => name.to_owned(),
        },
    }
}

/// The grammar and palette the editable buffer highlights `path` with, the
/// same grammar and palette its diffs are coloured in.
pub(crate) fn highlighter_settings(
    path: &Path,
    theme: crate::settings::SyntaxTheme,
    dark: bool,
) -> crate::editor_highlight::Code {
    crate::editor_highlight::Code {
        theme,
        dark,
        token: syntax_token(path),
    }
}

/// One text's highlighted lines, the light palette first and the dark second.
#[cfg(any(test, feature = "test-support"))]
pub type SyntaxLines = [Vec<Vec<SyntaxSpan>>; 2];

/// Immutable grammar/theme tables, identical to iced's highlighter. Parsing is
/// theme-independent: advance one parser and scope stack, then color each scope
/// for both of `theme`'s palettes without reparsing or cloning the parser at
/// every line.
///
/// Both palettes are produced because the application's light/dark mode can
/// change without the document changing, and a theme that is not `Auto` simply
/// yields the same palette twice.
#[cfg(test)]
fn highlight_side(
    text: &str,
    path: &Path,
    theme: crate::settings::SyntaxTheme,
    cancellation: &CancellationToken,
) -> Result<SyntaxLines, Cancelled> {
    let settings = highlighter_settings(path, theme, false);
    highlight_lines(text, &settings.token, theme, cancellation)
}

/// A whole snippet highlighted in one pass, which is what highlighting it a
/// line at a time through [`SnippetHighlighter`] is checked against.
#[cfg(any(test, feature = "test-support"))]
pub fn highlight_snippet(
    code: &str,
    token: &str,
    theme: crate::settings::SyntaxTheme,
) -> SyntaxLines {
    highlight_lines(code, token, theme, &CancellationToken::new())
        .unwrap_or_else(|Cancelled| unreachable!("a fresh token is never cancelled"))
}

/// Highlights a snippet whose language is named by `token` - a Markdown
/// fence's info string, say - in both of `theme`'s palettes, a line at a
/// time.
///
/// This is the highlighting a diff gets, applied to text that has no path:
/// the same grammars, the same palettes, and the same spans, so code an agent
/// quotes reads the way the same code reads in the editor beside it.
///
/// It takes lines rather than the snippet because a fence an agent is
/// streaming grows by a few words per frame, and highlighting all of it again
/// for each of them costs its whole length every time. The lexical state
/// after a line depends only on the lines before it, so the caller keeps this
/// at the last whole line it has and feeds it what came after.
pub struct SnippetHighlighter {
    parser: HighlightParser,
    /// A snippet is highlighted where it is cached, so nothing cancels it.
    uncancelled: CancellationToken,
}

impl SnippetHighlighter {
    pub fn new(token: &str, theme: crate::settings::SyntaxTheme) -> Self {
        Self::with_syntaxes(token, theme, syntax_lease())
    }

    /// Joins a live grammar only after it has coloured a snippet. A cold
    /// syntax set or grammar goes to the Markdown worker.
    pub(crate) fn try_warm(token: &str, theme: crate::settings::SyntaxTheme) -> Option<Self> {
        let cache = syntax_cache();
        let mut current = cache.current.try_lock().ok()?;
        let syntaxes = current.shared.upgrade()?;
        if !current
            .warmed
            .contains(syntax_for(&syntaxes.syntaxes, token).name.as_str())
        {
            return None;
        }
        cache.keep(&mut current, &syntaxes);
        drop(current);
        Some(Self::with_syntaxes(
            token,
            theme,
            SyntaxLease(syntaxes, cache.clone()),
        ))
    }

    fn with_syntaxes(
        token: &str,
        theme: crate::settings::SyntaxTheme,
        syntaxes: SyntaxLease,
    ) -> Self {
        Self {
            parser: HighlightParser::with_syntaxes(token, theme, syntaxes),
            uncancelled: CancellationToken::new(),
        }
    }

    pub(crate) fn remember_syntax(&self, token: &str) {
        let lease = &self.parser.syntaxes;
        let name = &syntax_for(lease.syntaxes(), token).name;
        let mut current = lease.1.retained();
        if !current.warmed.contains(name) {
            current.warmed.insert(name.clone());
        }
    }

    /// Highlights the snippet's next line, in both palettes, and moves past
    /// it.
    pub fn line(&mut self, line: &str) -> [Vec<SyntaxSpan>; 2] {
        self.parser
            .line(line, &self.uncancelled)
            .unwrap_or_else(|Cancelled| unreachable!("a fresh token is never cancelled"))
    }

    /// Highlights a last line that has no ending yet without moving past it,
    /// so the rest of the line can still arrive.
    pub fn unfinished(&mut self, line: &str) -> [Vec<SyntaxSpan>; 2] {
        let state = (self.parser.parser.clone(), self.parser.stack.clone());
        let spans = self.line(line);
        (self.parser.parser, self.parser.stack) = state;
        spans
    }
}

/// The spans that draw one line of `text` under its highlights alone, with no
/// change to mark.
pub fn syntax_spans<'a>(
    text: &'a str,
    syntax: &[SyntaxSpan],
) -> Vec<cosmic::iced::widget::text::Span<'a>> {
    line_spans(text, &[], syntax, cosmic::iced::Color::TRANSPARENT)
}

use two_face::re_exports::syntect::{highlighting, parsing};

/// Parsers and preparation jobs share grammar and regex storage.
///
/// A grammar compiles its regexes as it first meets each construct. For two
/// hundred lines of Rust that takes ten times what parsing them does, and
/// about 3 MB; seven languages hold about 30 MB. Releasing it the moment its
/// last parser finished meant each message of a transcript prepared one after
/// another compiled it all again. It now stays until it has gone unused for
/// [`LINGER`], so a burst of preparation shares one and an idle application
/// keeps none.
struct SyntaxCache {
    current: std::sync::Mutex<Retained>,
    linger: std::time::Duration,
    #[cfg(test)]
    loads: std::sync::atomic::AtomicUsize,
}

/// How long a grammar outlives its last use.
const LINGER: std::time::Duration = std::time::Duration::from_secs(20);

#[derive(Default)]
struct Retained {
    /// The grammar every live lease shares, which a new lease joins rather
    /// than loading another copy while any parser still holds it.
    shared: std::sync::Weak<Grammars>,
    warmed: std::collections::HashSet<String>,
    /// The cache's own hold, which keeps the grammar loaded between parsers.
    kept: Option<Arc<Grammars>>,
    /// When `kept` is let go, unless a parser takes or returns a lease first.
    until: Option<std::time::Instant>,
    /// Whether a thread is already waiting to let `kept` go, so each use
    /// moves `until` instead of starting another waiter.
    releasing: bool,
}

impl SyntaxCache {
    fn new(linger: std::time::Duration) -> Self {
        Self {
            current: std::sync::Mutex::default(),
            linger,
            #[cfg(test)]
            loads: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn acquire(self: &Arc<Self>) -> SyntaxLease {
        let mut current = self.retained();
        let syntaxes = current.shared.upgrade().unwrap_or_else(|| {
            let syntaxes = Arc::new(Grammars {
                syntaxes: two_face::syntax::extra_no_newlines(),
                palettes: std::sync::Mutex::default(),
            });
            current.warmed.clear();
            #[cfg(test)]
            self.loads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            current.shared = Arc::downgrade(&syntaxes);
            syntaxes
        });
        self.keep(&mut current, &syntaxes);
        SyntaxLease(syntaxes, self.clone())
    }

    /// Whether a lease taken now joins a loaded grammar, which then stays for
    /// the linger period. One that another thread is loading is not loaded
    /// yet, and is not waited for.
    fn is_loaded(self: &Arc<Self>) -> bool {
        let Ok(mut current) = self.current.try_lock() else {
            return false;
        };
        let Some(syntaxes) = current.shared.upgrade() else {
            return false;
        };
        self.keep(&mut current, &syntaxes);
        true
    }

    /// Hold `syntaxes` for the linger period from now, which a lease taken
    /// or returned extends.
    fn keep(self: &Arc<Self>, current: &mut Retained, syntaxes: &Arc<Grammars>) {
        if self.linger.is_zero() {
            return;
        }
        current.kept = Some(syntaxes.clone());
        current.until = Some(std::time::Instant::now() + self.linger);
        if !current.releasing {
            current.releasing = true;
            let cache = self.clone();
            let started = std::thread::Builder::new()
                .name("syntax-linger".into())
                .spawn(move || cache.release_when_idle());
            if started.is_err() {
                // Without a thread to let it go, the cache does not keep it.
                current.releasing = false;
                current.kept = None;
            }
        }
    }

    /// Wait until the grammar has gone unused for the linger period, then
    /// drop the cache's hold. Parsers still running keep their own.
    fn release_when_idle(&self) {
        let mut current = self.retained();
        loop {
            let now = std::time::Instant::now();
            match current.until {
                Some(until) if until > now => {
                    drop(current);
                    std::thread::sleep(until - now);
                    current = self.retained();
                }
                _ => break,
            }
        }
        let kept = current.kept.take();
        current.until = None;
        current.releasing = false;
        drop(current);
        drop(kept);
    }

    fn retained(&self) -> std::sync::MutexGuard<'_, Retained> {
        self.current
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
}

/// The grammars, and the styles the code they parsed resolved to.
struct Grammars {
    syntaxes: parsing::SyntaxSet,
    palettes: std::sync::Mutex<HashMap<crate::settings::SyntaxTheme, Arc<Palettes>>>,
}

/// A theme's two palettes, and what they draw each stack of scopes in.
///
/// Finding that out matches the stack against every selector of a palette,
/// which costs as much as parsing a line or two. The stacks of a language are
/// few and recur in everything written in it, so all parsers share them.
struct Palettes {
    /// The palette on a light appearance, and on a dark one.
    highlighters: [highlighting::Highlighter<'static>; 2],
    distinct: bool,
    styles: std::sync::RwLock<HashMap<Vec<parsing::Scope>, [highlighting::StyleModifier; 2]>>,
}

impl Palettes {
    /// Code nested ever deeper keeps making new stacks.
    const MOST_STYLES: usize = 4096;

    fn new(theme: crate::settings::SyntaxTheme) -> Self {
        let themes = [false, true].map(|dark| crate::syntax_theme::syntect_theme(theme, dark));
        Self {
            highlighters: themes.map(highlighting::Highlighter::new),
            distinct: !std::ptr::eq(themes[0], themes[1]),
            styles: std::sync::RwLock::default(),
        }
    }

    fn style(&self, scopes: &[parsing::Scope]) -> [highlighting::StyleModifier; 2] {
        let known = self
            .styles
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .get(scopes)
            .copied();
        if let Some(style) = known {
            return style;
        }
        let [light, dark] = &self.highlighters;
        let light = light.style_mod_for_stack(scopes);
        let dark = if self.distinct {
            dark.style_mod_for_stack(scopes)
        } else {
            light
        };
        let mut styles = self
            .styles
            .write()
            .unwrap_or_else(|error| error.into_inner());
        if styles.len() >= Self::MOST_STYLES {
            styles.clear();
        }
        styles.insert(scopes.to_vec(), [light, dark]);
        [light, dark]
    }
}

/// A parser's share of the grammar. Returning it counts as use, so the
/// grammar lingers from when the last parser finished, however long it ran.
pub struct SyntaxLease(Arc<Grammars>, Arc<SyntaxCache>);

impl Drop for SyntaxLease {
    fn drop(&mut self) {
        // Every return re-keeps the grammar on purpose: the linger counts
        // from the last parser to finish, not from when it started.
        let mut current = self.1.retained();
        self.1.keep(&mut current, &self.0);
    }
}

impl SyntaxLease {
    pub(crate) fn syntaxes(&self) -> &parsing::SyntaxSet {
        &self.0.syntaxes
    }

    fn palettes(&self, theme: crate::settings::SyntaxTheme) -> Arc<Palettes> {
        self.0
            .palettes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entry(theme)
            .or_insert_with(|| Arc::new(Palettes::new(theme)))
            .clone()
    }
}

fn syntax_cache() -> &'static Arc<SyntaxCache> {
    static CACHE: LazyLock<Arc<SyntaxCache>> = LazyLock::new(|| Arc::new(SyntaxCache::new(LINGER)));
    &CACHE
}

pub fn syntax_lease() -> SyntaxLease {
    syntax_cache().acquire()
}

/// Whether highlighting can start without loading the grammars, which takes
/// long enough to drop frames on the UI thread.
pub fn syntaxes_loaded() -> bool {
    syntax_cache().is_loaded()
}

fn syntax_for<'a>(syntaxes: &'a parsing::SyntaxSet, token: &str) -> &'a parsing::SyntaxReference {
    syntaxes
        .find_syntax_by_token(token)
        .unwrap_or_else(|| syntaxes.find_syntax_plain_text())
}

struct HighlightParser {
    syntaxes: SyntaxLease,
    parser: parsing::ParseState,
    stack: parsing::ScopeStack,
    palettes: Arc<Palettes>,
}

impl HighlightParser {
    fn new(token: &str, theme: crate::settings::SyntaxTheme) -> Self {
        Self::with_syntaxes(token, theme, syntax_lease())
    }

    fn with_syntaxes(
        token: &str,
        theme: crate::settings::SyntaxTheme,
        syntaxes: SyntaxLease,
    ) -> Self {
        let syntax = syntax_for(syntaxes.syntaxes(), token);
        Self {
            parser: parsing::ParseState::new(syntax),
            stack: parsing::ScopeStack::new(),
            palettes: syntaxes.palettes(theme),
            syntaxes,
        }
    }

    fn line(
        &mut self,
        line: &str,
        cancellation: &CancellationToken,
    ) -> Result<[Vec<SyntaxSpan>; 2], Cancelled> {
        let mut spans: [Vec<SyntaxSpan>; 2] = Default::default();
        self.line_into(line, &mut spans, true, cancellation)?;
        Ok(spans)
    }

    fn line_into(
        &mut self,
        line: &str,
        spans: &mut [Vec<SyntaxSpan>; 2],
        fill_both: bool,
        cancellation: &CancellationToken,
    ) -> Result<(), Cancelled> {
        check_cancelled(cancellation)?;
        spans[0].clear();
        spans[1].clear();
        let line = strip_line_ending(line);
        let ops = self
            .parser
            .parse_line(line, self.syntaxes.syntaxes())
            .unwrap_or_default();
        check_cancelled(cancellation)?;
        let emit_dark = self.palettes.distinct || fill_both;
        let mut start = 0;
        // Apply even zero-length operations: they carry multiline lexical
        // state. This is iced's scope iteration, shared across both themes.
        for (end, op) in ops
            .iter()
            .map(|(end, op)| (*end, Some(op)))
            .chain(std::iter::once((line.len(), None)))
        {
            check_cancelled(cancellation)?;
            if start < end {
                let resolved = crate::syntax_theme::style_token(
                    &mut self.stack.scopes,
                    &line[start..end],
                    |scopes| self.palettes.style(scopes),
                );
                let light_span = SyntaxSpan::from_style(
                    start..end,
                    resolved[0].foreground,
                    resolved[0].font_style,
                );
                spans[0].push(light_span);
                if emit_dark {
                    let dark_span = if self.palettes.distinct {
                        SyntaxSpan::from_style(
                            start..end,
                            resolved[1].foreground,
                            resolved[1].font_style,
                        )
                    } else {
                        light_span
                    };
                    spans[1].push(dark_span);
                }
            }
            if let Some(op) = op {
                let _ = self.stack.apply(op);
            }
            start = end;
        }

        Ok(())
    }

    fn advance_state_only(
        &mut self,
        line: &str,
        cancellation: &CancellationToken,
    ) -> Result<(), Cancelled> {
        check_cancelled(cancellation)?;
        let line = strip_line_ending(line);
        let ops = self
            .parser
            .parse_line(line, self.syntaxes.syntaxes())
            .unwrap_or_default();
        check_cancelled(cancellation)?;
        for (_, op) in ops {
            let _ = self.stack.apply(&op);
        }
        Ok(())
    }
}

fn strip_line_ending(line: &str) -> &str {
    line.strip_suffix("\r\n")
        .or_else(|| line.strip_suffix('\n'))
        .unwrap_or(line)
}

struct BaselineCacheEntry {
    text: Option<Weak<str>>,
    len: usize,
    hash: blake3::Hash,
    token: String,
    theme: crate::settings::SyntaxTheme,
    baseline: Weak<CachedBaseline>,
}

static BASELINE_SYNTAX_CACHE: LazyLock<std::sync::Mutex<Vec<BaselineCacheEntry>>> =
    LazyLock::new(|| std::sync::Mutex::new(Vec::new()));

#[cfg(test)]
thread_local! {
    static THREAD_BASELINE_HIGHLIGHT_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn baseline_highlight_build_count() -> usize {
    THREAD_BASELINE_HIGHLIGHT_BUILDS.with(std::cell::Cell::get)
}

impl Drop for CachedBaseline {
    fn drop(&mut self) {
        // The last strong `Arc<CachedBaseline>` has already dropped its count
        // to zero. Prune the dead cache entry immediately so its `Weak<str>`
        // does not keep `before`'s inline `ArcInner<str>` bytes allocated until
        // an unrelated lookup. No `Arc<CachedBaseline>` is ever dropped while
        // `BASELINE_SYNTAX_CACHE` is locked, so this cannot deadlock.
        let mut cache = BASELINE_SYNTAX_CACHE
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        prune_baseline_cache(&mut cache);
    }
}

fn prune_baseline_cache(cache: &mut Vec<BaselineCacheEntry>) {
    cache.retain_mut(|entry| {
        if entry.baseline.strong_count() == 0 {
            return false;
        }
        if entry
            .text
            .as_ref()
            .is_some_and(|text| text.strong_count() == 0)
        {
            entry.text = None;
        }
        true
    });
}

fn lookup_cached_baseline(
    before_arc: Option<&Arc<str>>,
    before: &str,
    token: &str,
    theme: crate::settings::SyntaxTheme,
) -> (Option<Arc<CachedBaseline>>, Option<blake3::Hash>) {
    let mut found = None;
    {
        let mut cache = BASELINE_SYNTAX_CACHE
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        prune_baseline_cache(&mut cache);
        if let Some(before_arc) = before_arc {
            for entry in &*cache {
                if entry.token == token
                    && entry.theme == theme
                    && entry
                        .text
                        .as_ref()
                        .and_then(Weak::upgrade)
                        .is_some_and(|alive| Arc::ptr_eq(&alive, before_arc))
                    && let Some(baseline) = entry.baseline.upgrade()
                {
                    found = Some(baseline);
                    break;
                }
            }
        }
        if found.is_none() && cache.is_empty() {
            return (None, None);
        }
    }
    if let Some(baseline) = found {
        return (Some(baseline), None);
    }
    let hash = blake3::hash(before.as_bytes());
    {
        let mut cache = BASELINE_SYNTAX_CACHE
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        prune_baseline_cache(&mut cache);
        for entry in &mut *cache {
            if entry.len == before.len()
                && entry.hash == hash
                && entry.token == token
                && entry.theme == theme
                && let Some(baseline) = entry.baseline.upgrade()
            {
                if let Some(before_arc) = before_arc
                    && entry.text.is_none()
                {
                    entry.text = Some(Arc::downgrade(before_arc));
                }
                found = Some(baseline);
                break;
            }
        }
    }
    (found, Some(hash))
}

fn store_cached_baseline(
    before_arc: Option<&Arc<str>>,
    before: &str,
    hash: Option<blake3::Hash>,
    token: &str,
    theme: crate::settings::SyntaxTheme,
    baseline: &Arc<CachedBaseline>,
) {
    let hash = hash.unwrap_or_else(|| blake3::hash(before.as_bytes()));
    let mut cache = BASELINE_SYNTAX_CACHE
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    prune_baseline_cache(&mut cache);
    if cache.len() >= 64 {
        cache.remove(0);
    }
    cache.push(BaselineCacheEntry {
        text: before_arc.map(Arc::downgrade),
        len: before.len(),
        hash,
        token: token.to_owned(),
        theme,
        baseline: Arc::downgrade(baseline),
    });
}

fn build_baseline_syntax(
    old_lines: &[&str],
    parser: &mut HighlightParser,
    scratch: &mut [Vec<SyntaxSpan>; 2],
    cancellation: &CancellationToken,
) -> Result<Arc<CachedBaseline>, Cancelled> {
    #[cfg(test)]
    THREAD_BASELINE_HIGHLIGHT_BUILDS.with(|count| count.set(count.get() + 1));
    let mut lines = PackedSyntax::with_capacity(old_lines.len(), parser.palettes.distinct);
    let mut checkpoints = Vec::with_capacity(old_lines.len() / BASELINE_CHECKPOINT_STRIDE + 1);
    for (index, line) in old_lines.iter().enumerate() {
        if index.is_multiple_of(BASELINE_CHECKPOINT_STRIDE) {
            checkpoints.push((parser.parser.clone(), parser.stack.clone()));
        }
        parser.line_into(line, scratch, false, cancellation)?;
        lines.push_line(&scratch[0], &scratch[1]);
    }
    if old_lines.len().is_multiple_of(BASELINE_CHECKPOINT_STRIDE) {
        checkpoints.push((parser.parser.clone(), parser.stack.clone()));
    }
    lines.shrink_to_fit();
    Ok(Arc::new(CachedBaseline { lines, checkpoints }))
}

fn baseline_state_at(
    baseline: &CachedBaseline,
    old_lines: &[&str],
    target: usize,
    known: Option<(usize, &(parsing::ParseState, parsing::ScopeStack))>,
    parser: &mut HighlightParser,
    cancellation: &CancellationToken,
) -> Result<(parsing::ParseState, parsing::ScopeStack), Cancelled> {
    let cp_index = target / BASELINE_CHECKPOINT_STRIDE;
    let cp_line = cp_index * BASELINE_CHECKPOINT_STRIDE;
    let (start_line, (state_parser, state_stack)) = match known {
        Some((known_line, known_state)) if known_line <= target && known_line >= cp_line => {
            (known_line, known_state.clone())
        }
        _ => (cp_line, baseline.checkpoints[cp_index].clone()),
    };
    parser.parser = state_parser;
    parser.stack = state_stack;
    for line in &old_lines[start_line..target] {
        parser.advance_state_only(line, cancellation)?;
    }
    Ok((parser.parser.clone(), parser.stack.clone()))
}

#[cfg(any(test, feature = "test-support"))]
fn highlight_lines(
    text: &str,
    token: &str,
    theme: crate::settings::SyntaxTheme,
    cancellation: &CancellationToken,
) -> Result<SyntaxLines, Cancelled> {
    let mut parser = HighlightParser::new(token, theme);
    let mut lines: SyntaxLines = Default::default();
    for line in text.split_inclusive('\n') {
        for (lines, spans) in lines.iter_mut().zip(parser.line(line, cancellation)?) {
            lines.push(spans);
        }
    }
    Ok(lines)
}

/// Reuse common text only when the complete lexical states also agree.
/// Bounded checkpoints suffice; a changed multiline string/comment must reparse
/// the suffix, even when every subsequent source line is byte-identical.
pub fn highlight_comparison(
    before: &str,
    after: &str,
    path: &Path,
    theme: crate::settings::SyntaxTheme,
    cancellation: &CancellationToken,
) -> Result<DiffSyntax, Cancelled> {
    highlight_comparison_inner(None, before, after, path, theme, cancellation)
}

fn highlight_comparison_inner(
    before_arc: Option<&Arc<str>>,
    before: &str,
    after: &str,
    path: &Path,
    theme: crate::settings::SyntaxTheme,
    cancellation: &CancellationToken,
) -> Result<DiffSyntax, Cancelled> {
    check_cancelled(cancellation)?;
    let settings = highlighter_settings(path, theme, false);
    let (cached, hash) = lookup_cached_baseline(before_arc, before, &settings.token, theme);
    if before == after {
        let baseline = match cached {
            Some(baseline) => baseline,
            None => {
                let old_lines: Vec<_> = before.split_inclusive('\n').collect();
                let mut parser = HighlightParser::new(&settings.token, theme);
                let mut scratch: [Vec<SyntaxSpan>; 2] = Default::default();
                let baseline =
                    build_baseline_syntax(&old_lines, &mut parser, &mut scratch, cancellation)?;
                store_cached_baseline(before_arc, before, hash, &settings.token, theme, &baseline);
                baseline
            }
        };
        return Ok(DiffSyntax {
            old: Some(baseline),
            new: DiffSyntaxNew::SameAsOld,
            theme,
            awaited: None,
        });
    }
    let old_lines: Vec<_> = before.split_inclusive('\n').collect();
    let new_lines: Vec<_> = after.split_inclusive('\n').collect();
    let prefix = old_lines
        .iter()
        .zip(&new_lines)
        .take_while(|(old, new)| old == new)
        .count();
    let suffix = old_lines[prefix..]
        .iter()
        .rev()
        .zip(new_lines[prefix..].iter().rev())
        .take_while(|(old, new)| old == new)
        .count();
    let mut parser = HighlightParser::new(&settings.token, theme);
    let mut scratch: [Vec<SyntaxSpan>; 2] = Default::default();
    let baseline = match cached {
        Some(baseline) => baseline,
        None => {
            let baseline =
                build_baseline_syntax(&old_lines, &mut parser, &mut scratch, cancellation)?;
            store_cached_baseline(before_arc, before, hash, &settings.token, theme, &baseline);
            baseline
        }
    };
    let prefix_state = baseline_state_at(
        &baseline,
        &old_lines,
        prefix,
        None,
        &mut parser,
        cancellation,
    )?;
    let suffix_old_pos = old_lines.len() - suffix;
    let suffix_state = baseline_state_at(
        &baseline,
        &old_lines,
        suffix_old_pos,
        Some((prefix, &prefix_state)),
        &mut parser,
        cancellation,
    )?;
    let suffix_next_state = if suffix > 0 {
        let mut next = suffix_state.clone();
        parser.parser = next.0;
        parser.stack = next.1;
        parser.advance_state_only(old_lines[suffix_old_pos], cancellation)?;
        next = (parser.parser.clone(), parser.stack.clone());
        Some(next)
    } else {
        None
    };

    (parser.parser, parser.stack) = prefix_state;
    let edited_len = new_lines.len() - prefix - suffix;
    let mut middle = PackedSyntax::with_capacity(edited_len + 1, parser.palettes.distinct);
    for line in &new_lines[prefix..new_lines.len() - suffix] {
        parser.line_into(line, &mut scratch, false, cancellation)?;
        middle.push_line(&scratch[0], &scratch[1]);
    }
    let (suffix_parser, suffix_stack) = suffix_state;
    let mut reused_suffix = suffix;
    let mut can_reuse = parser.parser == suffix_parser && parser.stack == suffix_stack;
    if !can_reuse && suffix > 0 {
        // Inserting a header changes first-line state. One matching suffix
        // line can establish convergence without reparsing the whole file.
        parser.line_into(
            new_lines[new_lines.len() - suffix],
            &mut scratch,
            false,
            cancellation,
        )?;
        middle.push_line(&scratch[0], &scratch[1]);
        reused_suffix -= 1;
        let (next_parser, next_stack) =
            suffix_next_state.expect("nonempty suffix has an end state");
        can_reuse = parser.parser == next_parser && parser.stack == next_stack;
    }
    let suffix_old_start = if can_reuse {
        old_lines.len() - reused_suffix
    } else {
        for line in &new_lines[new_lines.len() - reused_suffix..] {
            parser.line_into(line, &mut scratch, false, cancellation)?;
            middle.push_line(&scratch[0], &scratch[1]);
        }
        old_lines.len()
    };
    middle.shrink_to_fit();
    Ok(DiffSyntax {
        old: Some(baseline),
        new: DiffSyntaxNew::Patched {
            prefix,
            middle: Arc::new(middle),
            suffix_old_start,
        },
        theme,
        awaited: None,
    })
}

/// A source line compared without its leading, trailing and repeated ASCII
/// whitespace. Joining two words is still a change, and so is a final newline,
/// which a patch has to carry.
#[derive(Debug, Clone, Copy, Default)]
struct Unspaced<'a>(&'a str);

/// What [`Unspaced`] ignores; other Unicode spaces are text.
const IGNORED_WHITESPACE: [char; 4] = [' ', '\t', '\r', '\n'];

impl<'a> Unspaced<'a> {
    fn words(self) -> impl Iterator<Item = &'a str> {
        self.0
            .split(IGNORED_WHITESPACE)
            .filter(|word| !word.is_empty())
    }

    fn terminated(self) -> bool {
        self.0.ends_with('\n')
    }
}

impl PartialEq for Unspaced<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
            || (self.terminated() == other.terminated() && self.words().eq(other.words()))
    }
}

impl Eq for Unspaced<'_> {}

impl Hash for Unspaced<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.words().for_each(|word| word.hash(state));
        self.terminated().hash(state);
    }
}

/// The line as written, whose indentation decides where a hunk is best split.
impl AsRef<[u8]> for Unspaced<'_> {
    fn as_ref(&self) -> &[u8] {
        self.0.as_bytes()
    }
}

/// Which lines of `input` changed.
fn line_diff<T: AsRef<[u8]> + Eq + Hash>(
    input: &InternedInput<T>,
    cancellation: &CancellationToken,
) -> Result<Diff, Cancelled> {
    check_cancelled(cancellation)?;
    let mut diff = Diff::compute(Algorithm::Histogram, input);
    check_cancelled(cancellation)?;
    diff.postprocess_lines(input);
    check_cancelled(cancellation)?;
    Ok(diff)
}

/// Computes 0-based source line indices in `after` that are added or modified
/// relative to `before`. Runs only the line diff — no row construction,
/// intraline alignment, syntax highlighting, or text shaping.
pub fn diff_added_source_lines(
    before: &str,
    after: &str,
    cancellation: &CancellationToken,
) -> Result<Vec<usize>, Cancelled> {
    check_cancelled(cancellation)?;
    if before == after {
        return Ok(Vec::new());
    }
    let diff = line_diff(&InternedInput::new(before, after), cancellation)?;
    let mut additions = Vec::new();
    for hunk in diff.hunks() {
        check_cancelled(cancellation)?;
        for line in hunk.after.start..hunk.after.end {
            additions.push(line as usize);
        }
    }
    Ok(additions)
}

#[derive(Debug)]
pub struct Cancelled;

fn check_cancelled(cancellation: &CancellationToken) -> Result<(), Cancelled> {
    if cancellation.is_cancelled() {
        Err(Cancelled)
    } else {
        Ok(())
    }
}

/// The rows of a comparison, measured and ready to show, without its colours:
/// highlighting a long file takes many times longer than everything else.
/// [`color_diff`] adds them.
fn build_plain_diff(
    before: Arc<str>,
    after: Arc<str>,
    theme: crate::settings::SyntaxTheme,
    font: cosmic::iced::Font,
    ignore_whitespace: bool,
    cancellation: &CancellationToken,
) -> Option<DiffModel> {
    let mut model = build_diff_rows(&before, &after, ignore_whitespace, cancellation).ok()?;
    model.syntax.theme = theme;
    measure_diff(&mut model, font, cancellation).ok()?;
    check_cancelled(cancellation).ok()?;
    Some(model)
}

/// The same rows as `plain`, highlighted, and measured in the styles that
/// highlighting gives them. `None` means cancellation.
fn color_diff(
    plain: &DiffModel,
    path: &Path,
    font: cosmic::iced::Font,
    cancellation: &CancellationToken,
) -> Option<DiffModel> {
    let syntax = highlight_comparison_inner(
        Some(&plain.before),
        &plain.before,
        &plain.after,
        path,
        plain.syntax.theme,
        cancellation,
    )
    .ok()?;
    let mut model = DiffModel {
        line_counts: plain.line_counts,
        before: Arc::clone(&plain.before),
        after: Arc::clone(&plain.after),
        rows_digest: plain.rows_digest,
        absent: plain.absent,
        executable: plain.executable,
        rows: Arc::clone(&plain.rows),
        additions: plain.additions,
        deletions: plain.deletions,
        max_line_width: plain.max_line_width,
        measured_font: plain.measured_font,
        syntax,
    };
    measure_diff(&mut model, font, cancellation).ok()?;
    Some(model)
}

/// Builds a highlighted comparison against an exact in-memory document.
///
/// Uses the same rows, syntax, and native metrics as repository comparisons,
/// without invoking Git. `None` means cancellation; no partial model is exposed.
/// Pass existing `Arc<str>` values to retain both sides without copying bytes.
/// Widths are measured in `font`'s family, which the surface renders with.
pub fn build_document_diff(
    before: impl Into<Arc<str>>,
    after: impl Into<Arc<str>>,
    path: &Path,
    theme: crate::settings::SyntaxTheme,
    font: cosmic::iced::Font,
    cancellation: &CancellationToken,
) -> Option<DiffModel> {
    build_working_diff(
        before.into(),
        after.into(),
        path,
        theme,
        font,
        false,
        cancellation,
    )
}

/// [`build_document_diff`], with the reader's choice of whether changes in
/// whitespace count.
pub(crate) fn build_working_diff(
    before: Arc<str>,
    after: Arc<str>,
    path: &Path,
    theme: crate::settings::SyntaxTheme,
    font: cosmic::iced::Font,
    ignore_whitespace: bool,
    cancellation: &CancellationToken,
) -> Option<DiffModel> {
    let mut model = build_diff_rows(&before, &after, ignore_whitespace, cancellation).ok()?;
    model.syntax =
        highlight_comparison_inner(Some(&before), &before, &after, path, theme, cancellation)
            .ok()?;
    measure_diff(&mut model, font, cancellation).ok()?;
    check_cancelled(cancellation).ok()?;
    Some(model)
}

/// The lines of two short texts compared, without syntax colors or widths,
/// for a surface that wraps them as prose.
pub fn compare_text(before: &str, after: &str) -> DiffModel {
    build_diff_rows(
        &before.into(),
        &after.into(),
        false,
        &CancellationToken::new(),
    )
    .unwrap_or_else(|_| unreachable!("a fresh token is never cancelled"))
}

#[inline]
fn is_printable_ascii(text: &str) -> bool {
    text.bytes().all(|byte| (0x20..=0x7E).contains(&byte))
}

#[derive(Debug, Clone, Copy)]
enum MonospaceMetric {
    /// Every printable ASCII character (`0x20..=0x7E`) and common ligature/kerning
    /// sequence shapes to exact multiples of `cell_width` at [`DIFF_FONT_SIZE`].
    Fixed(f32),
    /// Proportional or non-uniform glyph advances; must shape through a worker buffer.
    Proportional,
}

/// Worker-local font database and reusable [`cosmic_text::FontSystem`] pool,
/// snapshotted once per application font version so background diff measurement
/// never contends on iced's global `font_system().write()` lock.
struct DiffFonts {
    version: cosmic::iced::advanced::graphics::text::Version,
    db: cosmic::iced::advanced::graphics::text::cosmic_text::fontdb::Database,
    locale: String,
    idle: std::sync::Mutex<Vec<cosmic::iced::advanced::graphics::text::cosmic_text::FontSystem>>,
    monospace: std::sync::Mutex<HashMap<cosmic::iced::Font, MonospaceMetric>>,
}

impl DiffFonts {
    fn current() -> Arc<Self> {
        use cosmic::iced::advanced::graphics::text as graphics_text;
        static CURRENT: std::sync::Mutex<Option<Arc<DiffFonts>>> = std::sync::Mutex::new(None);
        // Never block behind a UI-thread `font_system().write()` when a
        // snapshotted font database is already available.
        let version = graphics_text::font_system()
            .try_read()
            .ok()
            .map(|system| system.version());
        {
            let current = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(fonts) = current.as_ref()
                && version.is_none_or(|version| fonts.version == version)
            {
                return Arc::clone(fonts);
            }
        }
        let (version, db, locale) = {
            let mut system = graphics_text::font_system().write().expect("font system");
            (
                system.version(),
                system.db().clone(),
                system.raw().locale().to_owned(),
            )
        };
        let mut current = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(fonts) = current.as_ref().filter(|fonts| fonts.version == version) {
            return Arc::clone(fonts);
        }
        let fonts = Arc::new(Self {
            version,
            db,
            locale,
            idle: std::sync::Mutex::default(),
            monospace: std::sync::Mutex::default(),
        });
        *current = Some(Arc::clone(&fonts));
        fonts
    }

    fn checkout(&self) -> cosmic::iced::advanced::graphics::text::cosmic_text::FontSystem {
        self.idle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop()
            .unwrap_or_else(|| {
                cosmic::iced::advanced::graphics::text::cosmic_text::FontSystem::new_with_locale_and_db(
                    self.locale.clone(),
                    self.db.clone(),
                )
            })
    }

    fn checkin(&self, system: cosmic::iced::advanced::graphics::text::cosmic_text::FontSystem) {
        let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        if idle.len() < 4 {
            idle.push(system);
        }
    }

    fn cached_metric(&self, font: cosmic::iced::Font) -> Option<MonospaceMetric> {
        self.monospace
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&font)
            .copied()
    }

    fn cache_metric(&self, font: cosmic::iced::Font, metric: MonospaceMetric) {
        let mut cache = self.monospace.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() < 128 {
            cache.insert(font, metric);
        }
    }
}

struct WorkerShaper {
    fonts: Arc<DiffFonts>,
    system: Option<cosmic::iced::advanced::graphics::text::cosmic_text::FontSystem>,
    buffer: cosmic::iced::advanced::graphics::text::cosmic_text::Buffer,
}

impl WorkerShaper {
    fn new() -> Self {
        use cosmic::iced::advanced::graphics::text::cosmic_text;
        let fonts = DiffFonts::current();
        let mut system = fonts.checkout();
        let mut buffer = cosmic_text::Buffer::new(
            &mut system,
            cosmic_text::Metrics::new(DIFF_FONT_SIZE, DIFF_LINE_HEIGHT),
        );
        buffer.set_wrap(cosmic_text::Wrap::None);
        buffer.set_size(Some(f32::INFINITY), Some(f32::INFINITY));
        Self {
            fonts,
            system: Some(system),
            buffer,
        }
    }

    fn shape_plain(&mut self, text: &str, font: cosmic::iced::Font) -> f32 {
        use cosmic::iced::advanced::graphics::text::{self as graphics_text, cosmic_text};
        if text.is_empty() {
            return 0.0;
        }
        let attrs = graphics_text::to_attributes(font);
        self.buffer
            .set_text(text, &attrs, cosmic_text::Shaping::Advanced, None);
        let system = self.system.as_mut().expect("active worker font system");
        self.buffer.shape_until_scroll(system, false);
        graphics_text::measure(&self.buffer).0.width
    }

    fn shape_spans(
        &mut self,
        text: &str,
        spans: &[(Range<usize>, cosmic::iced::Font)],
        base_font: cosmic::iced::Font,
    ) -> f32 {
        use cosmic::iced::advanced::graphics::text::{self as graphics_text, cosmic_text};
        if text.is_empty() {
            return 0.0;
        }
        let base_attrs = graphics_text::to_attributes(base_font);
        self.buffer.set_rich_text(
            spans.iter().enumerate().map(|(index, (range, font))| {
                (
                    &text[range.clone()],
                    graphics_text::to_attributes(*font).metadata(index),
                )
            }),
            &base_attrs,
            cosmic_text::Shaping::Advanced,
            Some(cosmic_text::Align::Left),
        );
        let system = self.system.as_mut().expect("active worker font system");
        self.buffer.shape_until_scroll(system, false);
        graphics_text::measure(&self.buffer).0.width
    }

    fn monospace_metric(&mut self, font: cosmic::iced::Font) -> MonospaceMetric {
        if let Some(metric) = self.fonts.cached_metric(font) {
            return metric;
        }
        let metric = self.probe_monospace(font);
        self.fonts.cache_metric(font, metric);
        metric
    }

    fn probe_monospace(&mut self, font: cosmic::iced::Font) -> MonospaceMetric {
        use cosmic::iced::advanced::graphics::text::{self as graphics_text, cosmic_text};
        const ASCII_COUNT: usize = 95; // 0x20..=0x7E
        let mut ascii = String::with_capacity(ASCII_COUNT);
        for byte in 0x20u8..=0x7Eu8 {
            ascii.push(byte as char);
        }
        let attrs = graphics_text::to_attributes(font);
        self.buffer
            .set_text(&ascii, &attrs, cosmic_text::Shaping::Advanced, None);
        let system = self.system.as_mut().expect("active worker font system");
        self.buffer.shape_until_scroll(system, false);
        let mut runs = self.buffer.layout_runs();
        let Some(run) = runs.next() else {
            return MonospaceMetric::Proportional;
        };
        if runs.next().is_some() || run.glyphs.len() != ASCII_COUNT {
            return MonospaceMetric::Proportional;
        }
        let cell = run.glyphs[0].w;
        if !cell.is_finite() || cell <= 0.0 {
            return MonospaceMetric::Proportional;
        }
        if !run.glyphs.iter().all(|glyph| (glyph.w - cell).abs() < 1e-4) {
            return MonospaceMetric::Proportional;
        }
        if (run.line_w - ASCII_COUNT as f32 * cell).abs() > 0.01 {
            return MonospaceMetric::Proportional;
        }
        // Verify common coding ligatures and Latin kerning pairs preserve exact cell multiples.
        const PROBE: &str = "!= == === -> => |> ffi ffl fi fl AV To Wa";
        let probe_width = self.shape_plain(PROBE, font);
        if (probe_width - PROBE.len() as f32 * cell).abs() > 0.01 {
            return MonospaceMetric::Proportional;
        }
        MonospaceMetric::Fixed(cell)
    }

    /// Returns `Some(cell_width)` when `font` and all of its bold/italic
    /// emphasis variants share the exact same fixed ASCII cell width.
    fn uniform_monospace_cell(&mut self, font: cosmic::iced::Font, styled: bool) -> Option<f32> {
        let MonospaceMetric::Fixed(base) = self.monospace_metric(font) else {
            return None;
        };
        if !styled {
            return Some(base);
        }
        for (bold, italic) in [(true, false), (false, true), (true, true)] {
            let Some(variant) = crate::syntax_theme::emphasized(font, bold, italic) else {
                continue;
            };
            match self.monospace_metric(variant) {
                MonospaceMetric::Fixed(width) if (width - base).abs() < 1e-4 => {}
                _ => return None,
            }
        }
        Some(base)
    }
}

impl Drop for WorkerShaper {
    fn drop(&mut self) {
        if let Some(system) = self.system.take() {
            self.fonts.checkin(system);
        }
    }
}

/// The native shaper joins adjacent spans with the same font attributes.
/// Color, change backgrounds and link metadata do not change glyph advances.
#[derive(Clone, PartialEq, Eq, Hash)]
struct ShapeKey<'a> {
    text: &'a str,
    fonts: Vec<(Range<usize>, cosmic::iced::Font)>,
}

impl<'a> ShapeKey<'a> {
    /// Syntax keeps its weight and style; every span takes `font`'s family,
    /// as the rendered row does.
    fn new(text: &'a str, syntax: &[SyntaxSpan], font: cosmic::iced::Font) -> Self {
        let mut fonts: Vec<(Range<usize>, cosmic::iced::Font)> = Vec::new();
        let mut append = |range: Range<usize>, font| {
            if range.is_empty() {
                return;
            }
            if let Some((previous, previous_font)) = fonts.last_mut()
                && *previous_font == font
                && previous.end == range.start
            {
                previous.end = range.end;
            } else {
                fonts.push((range, font));
            }
        };
        let mut cursor = 0;
        for span in syntax {
            let range = span.range();
            let start = range.start.min(text.len()).max(cursor);
            let end = range.end.min(text.len()).max(start);
            if cursor < start {
                append(cursor..start, font);
            }
            let styled = span.font().map_or(font, |styled| cosmic::iced::Font {
                family: font.family,
                ..styled
            });
            append(start..end, styled);
            cursor = end;
        }
        if cursor < text.len() {
            append(cursor..text.len(), font);
        }
        Self { text, fonts }
    }

    fn width(
        &self,
        words: &mut HashMap<ShapeKey<'a>, f32>,
        shaper: &mut WorkerShaper,
        base_font: cosmic::iced::Font,
    ) -> f32 {
        if !self.text.is_ascii() || self.text.bytes().any(|byte| byte.is_ascii_control()) {
            return self.native_width(shaper, base_font);
        }
        let mut width = 0.0;
        let mut start = 0;
        for (end, _) in unicode_linebreak::linebreaks(self.text) {
            // Only split at actual native whitespace breaks. Punctuation
            // ligature probes and forbidden breaks stay inside each segment.
            if end != self.text.len() && self.text.as_bytes()[end - 1] != b' ' {
                continue;
            }
            let fonts = self
                .fonts
                .iter()
                .filter_map(|(range, font)| {
                    let a = range.start.max(start);
                    let b = range.end.min(end);
                    (a < b).then(|| (a - start..b - start, *font))
                })
                .collect();
            let key = ShapeKey {
                text: &self.text[start..end],
                fonts,
            };
            let measured = if let Some(width) = words.get(&key) {
                *width
            } else {
                let width = key.native_width(shaper, base_font);
                if words.len() < 32768 {
                    words.insert(key, width);
                }
                width
            };
            width += measured;
            start = end;
        }
        width
    }

    fn native_width(&self, shaper: &mut WorkerShaper, base_font: cosmic::iced::Font) -> f32 {
        let text = one_line(self.text);
        if self.fonts.len() <= 1 {
            return shaper.shape_plain(
                &text,
                self.fonts.first().map_or(base_font, |(_, font)| *font),
            );
        }
        shaper.shape_spans(&text, &self.fonts, base_font)
    }
}

/// Native widths of many lines at [`DIFF_FONT_SIZE`], sharing the shaping of
/// every repeated line and word on a worker-local [`cosmic_text::FontSystem`].
///
/// Printable ASCII lines under fixed-width fonts are measured arithmetically
/// from the font's probed cell width; non-ASCII, control characters, and
/// proportional fonts shape through the worker-local buffer without taking
/// iced's global `font_system().write()` lock.
pub struct LineMeasurer<'a> {
    measured: HashMap<ShapeKey<'a>, f32>,
    words: HashMap<ShapeKey<'a>, f32>,
    shaper: WorkerShaper,
}

impl Default for LineMeasurer<'_> {
    fn default() -> Self {
        Self {
            measured: HashMap::new(),
            words: HashMap::new(),
            shaper: WorkerShaper::new(),
        }
    }
}

impl<'a> LineMeasurer<'a> {
    /// The width `text` draws at under `syntax`, every span in `font`'s
    /// family.
    pub fn width(&mut self, text: &'a str, syntax: &[SyntaxSpan], font: cosmic::iced::Font) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        if is_printable_ascii(text)
            && let Some(width) = self.ascii_monospace_width(text, syntax, font)
        {
            return width;
        }
        let key = ShapeKey::new(text, syntax, font);
        if let Some(width) = self.measured.get(&key) {
            return *width;
        }
        let width = key.width(&mut self.words, &mut self.shaper, font);
        if self.measured.len() < 32768 {
            self.measured.insert(key, width);
        }
        width
    }

    fn ascii_monospace_width(
        &mut self,
        text: &str,
        syntax: &[SyntaxSpan],
        font: cosmic::iced::Font,
    ) -> Option<f32> {
        let MonospaceMetric::Fixed(base_cell) = self.shaper.monospace_metric(font) else {
            return None;
        };
        if !syntax.iter().any(|span| span.has_font_style()) {
            return Some(text.len() as f32 * base_cell);
        }
        let mut total = 0.0_f32;
        let mut cursor = 0usize;
        for span in syntax {
            let range = span.range();
            let start = range.start.min(text.len()).max(cursor);
            let end = range.end.min(text.len()).max(start);
            if cursor < start {
                total += (start - cursor) as f32 * base_cell;
            }
            if start < end {
                let cell = match span.font() {
                    Some(styled) => {
                        let styled = cosmic::iced::Font {
                            family: font.family,
                            ..styled
                        };
                        match self.shaper.monospace_metric(styled) {
                            MonospaceMetric::Fixed(width) => width,
                            MonospaceMetric::Proportional => return None,
                        }
                    }
                    None => base_cell,
                };
                total += (end - start) as f32 * cell;
            }
            cursor = end;
        }
        if cursor < text.len() {
            total += (text.len() - cursor) as f32 * base_cell;
        }
        Some(total)
    }

    fn shape_exact(
        &mut self,
        text: &'a str,
        syntax: &[SyntaxSpan],
        font: cosmic::iced::Font,
    ) -> f32 {
        let key = ShapeKey::new(text, syntax, font);
        key.native_width(&mut self.shaper, font)
    }
}

/// The rows of `model` in `mode` that take more than one line when their code
/// wraps at `width`, each with how many more.
///
/// Lines are broken by the shaper that draws them, at the size they are drawn
/// at, so the rows are exactly as tall as their text.
pub(crate) fn wrapped_rows(
    model: &DiffModel,
    mode: DiffMode,
    font: cosmic::iced::Font,
    size: f32,
    width: f32,
    dark: bool,
    cancellation: &CancellationToken,
) -> Result<Vec<(usize, u16)>, Cancelled> {
    use cosmic::iced::advanced::graphics::text::cosmic_text;
    const MAX_KNOWN: usize = 32_768;

    check_cancelled(cancellation)?;
    // A line this much narrower than the width is one line without asking
    // where it breaks: advances scale with the size.
    let fits = (width - 1.0) * DIFF_FONT_SIZE / size;
    if model.row_count(mode) == 0
        || (model.measured_font == Some(font)
            && f64::from(model.max_line_width[usize::from(dark)]) <= f64::from(fits))
    {
        return Ok(Vec::new());
    }

    let mut measurer = LineMeasurer::default();
    let mut wrapping: Option<WorkerShaper> = None;
    let mut known: HashMap<ShapeKey<'_>, u16> = HashMap::new();
    let mut rows = Vec::new();
    for row in 0..model.row_count(mode) {
        check_cancelled(cancellation)?;
        let skip_second = mode == DiffMode::Split && {
            let split = &model.split_rows[row];
            split.kind == DiffRowKind::Context
                && model
                    .syntax
                    .context_sides_share_syntax(split.old_line, split.new_line)
                && !model.hides_whitespace_in(split)
        };
        let mut lines = 1;
        for (side_index, (old, line, text)) in model.row_sides(mode, row).enumerate() {
            if skip_second && side_index == 1 {
                break;
            }
            let Some(text) = text.filter(|text| !text.is_empty()) else {
                continue;
            };
            let syntax = model.syntax.line(old, line, dark);
            if measurer.width(text, syntax, font) <= fits {
                continue;
            }
            let key = ShapeKey::new(text, syntax, font);
            let taken = known.get(&key).copied().unwrap_or_else(|| {
                let shaper = wrapping.get_or_insert_with(|| {
                    let mut shaper = WorkerShaper::new();
                    shaper.buffer = cosmic_text::Buffer::new(
                        shaper.system.as_mut().expect("active worker font system"),
                        cosmic_text::Metrics::new(size, size),
                    );
                    shaper.buffer.set_wrap(cosmic_text::Wrap::WordOrGlyph);
                    shaper.buffer.set_size(Some(width), None);
                    shaper
                });
                key.native_width(shaper, font);
                let taken = u16::try_from(shaper.buffer.layout_runs().count()).unwrap_or(u16::MAX);
                if known.len() < MAX_KNOWN {
                    known.insert(key, taken);
                }
                taken
            });
            lines = lines.max(taken);
        }
        if lines > 1 {
            rows.push((row, lines - 1));
        }
    }
    Ok(rows)
}

fn measure_diff(
    model: &mut DiffModel,
    font: cosmic::iced::Font,
    cancellation: &CancellationToken,
) -> Result<(), Cancelled> {
    let has_font_style = model.syntax.has_font_style();
    let palettes = if model.syntax.has_distinct_palettes() && has_font_style {
        2
    } else {
        1
    };
    let mut widths = [0.0_f32; 2];
    let mut measurer = LineMeasurer::default();
    let uniform_cell = measurer.shaper.uniform_monospace_cell(font, has_font_style);
    // For uniform-cell monospace fonts, every printable ASCII line's width is
    // strictly proportional to its byte length. Track the single longest ASCII
    // line and shape only that one line at the end for exact float agreement.
    let mut widest_ascii: Option<(usize, bool, Option<u32>, &str)> = None;
    for row in &model.split_rows {
        let skip_new = row.kind == DiffRowKind::Context
            && model
                .syntax
                .context_sides_share_syntax(row.old_line, row.new_line)
            && !model.hides_whitespace_in(row);
        let sides: [(bool, Option<u32>, Option<&str>); 2] = [
            (true, row.old_line, model.split_old_text(row)),
            (
                false,
                row.new_line,
                if skip_new {
                    None
                } else {
                    model.split_new_text(row)
                },
            ),
        ];
        for (old, line, text) in sides {
            let Some(text) = text else { continue };
            check_cancelled(cancellation)?;
            if uniform_cell.is_some() && is_printable_ascii(text) {
                if widest_ascii.is_none_or(|(best, ..)| text.len() > best) {
                    widest_ascii = Some((text.len(), old, line, text));
                }
                continue;
            }
            for (palette, width) in widths.iter_mut().enumerate().take(palettes) {
                check_cancelled(cancellation)?;
                let syntax = model.syntax.line(old, line, palette == 1);
                let shaped = measurer.width(text, syntax, font);
                check_cancelled(cancellation)?;
                *width = width.max(shaped);
            }
        }
    }
    if let Some((_, old, line, text)) = widest_ascii {
        for (palette, width) in widths.iter_mut().enumerate().take(palettes) {
            check_cancelled(cancellation)?;
            let syntax = model.syntax.line(old, line, palette == 1);
            let shaped = measurer.shape_exact(text, syntax, font);
            *width = width.max(shaped);
        }
    }
    if palettes == 1 {
        widths[1] = widths[0];
    }
    model.max_line_width = widths.map(|width| width.ceil() as u32);
    model.measured_font = Some(font);
    Ok(())
}
impl DiffModel {
    pub fn is_empty(&self) -> bool {
        self.additions == 0 && self.deletions == 0
    }

    /// How many lines read as unchanged although their whitespace changed.
    pub fn hidden_whitespace(&self) -> u32 {
        self.ignored_whitespace
            .as_ref()
            .map_or(0, |ignored| ignored.hidden.len() as u32)
    }

    /// How many of `rows`, which are in run `run` of `mode`'s
    /// [`Self::unchanged_runs`], read as unchanged although their whitespace
    /// changed.
    pub fn hidden_whitespace_in(&self, mode: DiffMode, run: usize, rows: &Range<usize>) -> usize {
        let Some(ignored) = &self.ignored_whitespace else {
            return 0;
        };
        // The run holds the same lines in both layouts, from another row on.
        let start = self.unchanged_runs(mode)[run].start;
        let split = self.unchanged_runs(DiffMode::Split)[run].start;
        let before = |row: usize| {
            let row = split + (row - start);
            ignored.hidden.partition_point(|hidden| *hidden < row)
        };
        before(rows.end) - before(rows.start)
    }

    /// Whether the hunks are those of an exact comparison. Others would stage
    /// or revert something else than what the file's changes are.
    pub fn has_exact_hunks(&self) -> bool {
        self.ignored_whitespace
            .as_ref()
            .is_none_or(|ignored| !ignored.other_hunks)
    }

    /// Whether every line ends otherwise than before.
    pub(crate) fn converts_endings(&self) -> bool {
        let lines = |text| {
            str::split_inclusive(text, '\n')
                .map(display_line)
                .collect::<Vec<_>>()
        };
        converts_endings(&lines(&*self.before), &lines(&*self.after))
    }

    /// Whether `row` reads as unchanged although its sides show different text.
    pub(crate) fn hides_whitespace_in(&self, row: &SplitDiffRow) -> bool {
        row.kind == DiffRowKind::Context
            && self.hidden_whitespace() > 0
            && self.split_old_text(row) != self.split_new_text(row)
    }

    /// Resolves a [`DiffLineText`] reference into its displayed text slice.
    #[inline]
    pub fn line_text<'a>(&'a self, text: &'a DiffLineText) -> &'a str {
        match text {
            DiffLineText::Before(start, end) => &self.before[*start as usize..*end as usize],
            DiffLineText::After(start, end) => &self.after[*start as usize..*end as usize],
            DiffLineText::Owned(text) => text.as_str(),
        }
    }

    #[inline]
    pub fn inline_text<'a>(&'a self, row: &'a InlineDiffRow) -> &'a str {
        self.line_text(&row.text)
    }

    #[inline]
    pub fn split_old_text<'a>(&'a self, row: &'a SplitDiffRow) -> Option<&'a str> {
        row.old_text.as_ref().map(|text| self.line_text(text))
    }

    #[inline]
    pub fn split_new_text<'a>(&'a self, row: &'a SplitDiffRow) -> Option<&'a str> {
        row.new_text.as_ref().map(|text| self.line_text(text))
    }

    /// The texts `row` shows in `mode`, each with whether it is the old
    /// side's and its line there.
    fn row_sides(
        &self,
        mode: DiffMode,
        row: usize,
    ) -> impl Iterator<Item = (bool, Option<u32>, Option<&str>)> {
        match mode {
            DiffMode::Inline => {
                let row = &self.inline_rows[row];
                [
                    Some((
                        row.new_line.is_none(),
                        row.new_line.or(row.old_line),
                        Some(self.inline_text(row)),
                    )),
                    None,
                ]
            }
            DiffMode::Split => {
                let row = &self.split_rows[row];
                [
                    Some((true, row.old_line, self.split_old_text(row))),
                    Some((false, row.new_line, self.split_new_text(row))),
                ]
            }
        }
        .into_iter()
        .flatten()
    }

    /// The texts `row` shows in `mode`.
    pub(crate) fn row_texts(&self, mode: DiffMode, row: usize) -> [Option<&str>; 2] {
        let mut sides = self.row_sides(mode, row).map(|(_, _, text)| text);
        [sides.next().flatten(), sides.next().flatten()]
    }

    /// Names hunk `index` of this comparison for an action to carry.
    pub fn hunk_ref(&self, index: usize) -> Option<HunkRef> {
        Some(HunkRef {
            hunk: self.hunks.get(index)?.clone(),
            texts: [Arc::downgrade(&self.before), Arc::downgrade(&self.after)],
        })
    }

    /// Which of this comparison's hunks `hunk` names, if it was drawn from
    /// this comparison rather than an earlier one.
    pub fn hunk_index(&self, hunk: &HunkRef) -> Option<usize> {
        let [before, after] = &hunk.texts;
        (std::ptr::addr_eq(before.as_ptr(), Arc::as_ptr(&self.before))
            && std::ptr::addr_eq(after.as_ptr(), Arc::as_ptr(&self.after)))
        .then(|| {
            self.hunks
                .iter()
                .position(|candidate| *candidate == hunk.hunk)
        })
        .flatten()
    }

    /// Whether both sides are the same, so that there is no change at all, not
    /// even one that isn't shown.
    pub fn sides_match(&self) -> bool {
        self.hunks.is_empty()
            && self.before == self.after
            && self.absent[0] == self.absent[1]
            && self.executable[0] == self.executable[1]
    }

    /// Whether the comparison creates or deletes the file, so that its one
    /// hunk is the whole file and is staged, unstaged or reverted as one.
    pub fn changes_existence(&self) -> bool {
        self.absent[0] != self.absent[1]
    }

    /// The `@@` section of a unified diff that changes the `target` side's
    /// text by hunk `index` alone, for `git apply` to check and apply there.
    ///
    /// Context is the target's own lines, so another hunk nearby never makes
    /// the patch disagree with the text it is applied to. Lines keep their
    /// exact bytes, CR included, and one without a final newline is marked
    /// as `git diff` marks it. `None` when there is no such hunk.
    pub fn hunk_patch(&self, index: usize, target: PatchTarget) -> Option<String> {
        let hunk = self.hunks.get(index)?;
        let (target_text, other_text, own, other) = match target {
            PatchTarget::Before => (&self.before, &self.after, &hunk.before, &hunk.after),
            PatchTarget::After => (&self.after, &self.before, &hunk.after, &hunk.before),
        };
        let lines: Vec<&str> = target_text.split_inclusive('\n').collect();
        let replacement: Vec<&str> = other_text
            .split_inclusive('\n')
            .skip(other.start as usize)
            .take(other.len())
            .collect();
        let (start, end) = (own.start as usize, own.end as usize);
        if end > lines.len() || replacement.len() != other.len() {
            return None;
        }
        let lead = start.saturating_sub(FOLD_CONTEXT);
        let tail = (end + FOLD_CONTEXT).min(lines.len());
        let old_count = tail - lead;
        let new_count = old_count - (end - start) + replacement.len();
        // A side with no lines in the patch names the line it follows.
        let first = |count: usize| if count == 0 { lead } else { lead + 1 };
        let mut patch = format!(
            "@@ -{},{old_count} +{},{new_count} @@\n",
            first(old_count),
            first(new_count)
        );
        let mut push = |marker: char, line: &str| {
            patch.push(marker);
            patch.push_str(line);
            if !line.ends_with('\n') {
                patch.push_str("\n\\ No newline at end of file\n");
            }
        };
        lines[lead..start].iter().for_each(|line| push(' ', line));
        lines[start..end].iter().for_each(|line| push('-', line));
        replacement.iter().for_each(|line| push('+', line));
        lines[end..tail].iter().for_each(|line| push(' ', line));
        Some(patch)
    }

    /// `after` with hunk `index` given back its `before` lines, as the byte
    /// range of `after` to replace and the text replacing it.
    pub fn hunk_reversal(&self, index: usize) -> Option<(Range<usize>, &str)> {
        let hunk = self.hunks.get(index)?;
        let span = |text: &str, lines: &Range<u32>| {
            Some(line_offset(text, lines.start as usize)?..line_offset(text, lines.end as usize)?)
        };
        let replaced = span(&self.after, &hunk.after)?;
        let restored = span(&self.before, &hunk.before)?;
        Some((replaced, &self.before[restored]))
    }

    pub fn change_starts(&self, mode: DiffMode) -> &[usize] {
        match mode {
            DiffMode::Inline => &self.inline_change_starts,
            DiffMode::Split => &self.split_change_starts,
        }
    }

    /// Runs of unchanged rows in `mode`, in file order. See
    /// [`DiffModel::unchanged`].
    pub fn unchanged_runs(&self, mode: DiffMode) -> &[Range<usize>] {
        &self.unchanged[usize::from(mode == DiffMode::Split)]
    }

    pub fn row_count(&self, mode: DiffMode) -> usize {
        match mode {
            DiffMode::Inline => self.inline_rows.len(),
            DiffMode::Split => self.split_rows.len(),
        }
    }

    /// The new-side source line at logical `row`, or the nearest one after
    /// it, then before it: a deleted row has none of its own.
    pub fn new_line_at_row(&self, mode: DiffMode, row: usize) -> Option<u32> {
        fn nearest(
            lines: impl DoubleEndedIterator<Item = Option<u32>> + Clone,
            row: usize,
        ) -> Option<u32> {
            lines
                .clone()
                .skip(row)
                .flatten()
                .next()
                .or_else(|| lines.take(row).flatten().last())
        }
        match mode {
            DiffMode::Inline => nearest(self.inline_rows.iter().map(|row| row.new_line), row),
            DiffMode::Split => nearest(self.split_rows.iter().map(|row| row.new_line), row),
        }
    }

    /// The logical row that shows new-side source `line`: the first row at
    /// or after it, moved up over the deleted rows directly above so a
    /// change to the line stays in view. Past the end it is the last row,
    /// and the top when the new side has no lines. `None` without rows.
    pub fn row_at_new_line(&self, mode: DiffMode, line: u32) -> Option<usize> {
        let at = self.exact_row_at_new_line(mode, line)?;
        let new_line = |row: usize| match mode {
            DiffMode::Inline => self.inline_rows[row].new_line,
            DiffMode::Split => self.split_rows[row].new_line,
        };
        if new_line(at).is_none_or(|new| new < line) {
            return Some(at);
        }
        let deleted = (0..at)
            .rev()
            .take_while(|&row| new_line(row).is_none())
            .count();
        Some(at - deleted)
    }

    /// The logical row that shows new-side source `line` itself, or the first
    /// one after it, without stepping back over deleted rows above it. Past
    /// the end it is the last row, and the top when the new side has no lines.
    /// `None` without rows.
    pub fn exact_row_at_new_line(&self, mode: DiffMode, line: u32) -> Option<usize> {
        let shows = |new: Option<u32>| new.is_some_and(|new| new >= line);
        let (found, has_new) = match mode {
            DiffMode::Inline => (
                self.inline_rows.iter().position(|row| shows(row.new_line)),
                self.inline_rows.iter().any(|row| row.new_line.is_some()),
            ),
            DiffMode::Split => (
                self.split_rows.iter().position(|row| shows(row.new_line)),
                self.split_rows.iter().any(|row| row.new_line.is_some()),
            ),
        };
        if let Some(at) = found {
            return Some(at);
        }
        let count = self.row_count(mode);
        if count == 0 {
            None
        } else if has_new {
            Some(count - 1)
        } else {
            Some(0)
        }
    }

    /// The logical row that shows old-side source `line`, or the first one
    /// after it, and the last row past the end. `None` without rows.
    pub fn row_at_old_line(&self, mode: DiffMode, line: u32) -> Option<usize> {
        let shows = |old: Option<u32>| old.is_some_and(|old| old >= line);
        match mode {
            DiffMode::Inline => self.inline_rows.iter().position(|row| shows(row.old_line)),
            DiffMode::Split => self.split_rows.iter().position(|row| shows(row.old_line)),
        }
        .or_else(|| self.row_count(mode).checked_sub(1))
    }

    /// The syntax theme this model's spans were coloured with, so a cached
    /// model can be rebuilt when the user changes the setting.
    #[must_use]
    pub fn syntax_theme(&self) -> crate::settings::SyntaxTheme {
        self.syntax.theme
    }

    /// Whether these rows are shown plain while `request` colours them.
    pub(crate) fn awaits_colors_of(&self, request: u64) -> bool {
        self.syntax
            .awaited
            .as_ref()
            .is_some_and(|awaited| awaited.request == request)
    }

    /// Leaves these rows plain.
    pub(crate) fn stop_awaiting_colors(&mut self) {
        self.syntax.awaited = None;
    }

    /// Whether a worker is still colouring these rows.
    #[cfg(test)]
    pub(crate) fn awaits_colors(&self) -> bool {
        self.syntax.awaited.is_some()
    }
}

/// What the diff surface draws for one path and one comparison basis.
///
/// Built on a worker thread: reading both sides and turning them into rows are
/// each unbounded in the size of the file, and neither belongs on the update
/// thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderedDiff {
    /// Line rows, with the labels of the two sides they were computed from.
    ///
    /// The labels are the service's own, so the chrome names the comparison
    /// being shown — `Index`/`Working tree`, `HEAD`/`Index`,
    /// `main (a1b2c3d4)`/`HEAD (e5f6a7b8)`, or a pair of commit ids —
    /// instead of one wording for every basis.
    Text {
        model: Arc<DiffModel>,
        old_label: String,
        new_label: String,
    },
    /// This comparison has no text rows. The service's account of the sides is
    /// kept verbatim, so the surface reports what they are — absent, binary,
    /// not UTF-8, oversize, a symlink, a submodule, unreadable, or the three
    /// stages of a conflict — rather than an empty or invented diff.
    NoText(DiffContent),
    /// The comparison could not be read at all.
    Error(String),
}

impl RenderedDiff {
    /// Turns one comparison into rows, or into the fact that it has none.
    ///
    /// An added or deleted path still diffs:
    /// [`Absent`](crate::repository::DiffSide::Absent) reads as an empty side.
    /// An unmerged path never does — it has three index stages and no single
    /// old side — so it is passed through instead of being flattened into a
    /// two-sided diff.
    ///
    /// Cancellation discards the entire model, never exposing partially built
    /// rows, syntax, or widths.
    pub fn from_content(
        content: DiffContent,
        path: &Path,
        theme: crate::settings::SyntaxTheme,
        font: cosmic::iced::Font,
        cancellation: &CancellationToken,
    ) -> Self {
        Self::build(content, cancellation, |before, after| {
            build_document_diff(before, after, path, theme, font, cancellation)
        })
    }

    /// [`Self::from_content`] without the colours, which
    /// [`Self::colored`] adds, and with the reader's choice of whether changes
    /// in whitespace count.
    pub(crate) fn plain(
        content: DiffContent,
        theme: crate::settings::SyntaxTheme,
        font: cosmic::iced::Font,
        ignore_whitespace: bool,
        cancellation: &CancellationToken,
    ) -> Self {
        Self::build(content, cancellation, |before, after| {
            build_plain_diff(
                before.into(),
                after.into(),
                theme,
                font,
                ignore_whitespace,
                cancellation,
            )
        })
    }

    /// This comparison with its text highlighted. `None` means cancellation.
    pub(crate) fn colored(
        &self,
        path: &Path,
        font: cosmic::iced::Font,
        cancellation: &CancellationToken,
    ) -> Option<Self> {
        let Self::Text {
            model,
            old_label,
            new_label,
        } = self
        else {
            return Some(self.clone());
        };
        Some(Self::Text {
            model: Arc::new(color_diff(model, path, font, cancellation)?),
            old_label: old_label.clone(),
            new_label: new_label.clone(),
        })
    }

    /// This plain comparison, to be shown until `request` has coloured it.
    /// `cancellation` is cancelled once nothing shows it any more.
    pub(crate) fn awaiting_colors(mut self, request: u64, cancellation: CancellationToken) -> Self {
        if let Self::Text { model, .. } = &mut self {
            Arc::make_mut(model).syntax.awaited = Some(Arc::new(AwaitedColors {
                request,
                cancellation,
            }));
        }
        self
    }

    fn build(
        content: DiffContent,
        cancellation: &CancellationToken,
        rows: impl FnOnce(&str, &str) -> Option<DiffModel>,
    ) -> Self {
        if cancellation.is_cancelled() {
            return Self::Error("repository operation cancelled".into());
        }
        match content {
            DiffContent::Comparison {
                old,
                new,
                old_label,
                new_label,
            } => {
                let executable = [&old, &new].map(|side| {
                    matches!(
                        side,
                        crate::repository::DiffSide::Text {
                            executable: true,
                            ..
                        }
                    )
                });
                if !old.is_diffable() || !new.is_diffable() {
                    return Self::NoText(DiffContent::Comparison {
                        old,
                        new,
                        old_label,
                        new_label,
                    });
                }
                let Some(mut model) = rows(
                    old.text().unwrap_or_default(),
                    new.text().unwrap_or_default(),
                ) else {
                    return Self::Error("repository operation cancelled".into());
                };
                model.absent = [
                    matches!(old, crate::repository::DiffSide::Absent),
                    matches!(new, crate::repository::DiffSide::Absent),
                ];
                model.executable = executable;
                Self::Text {
                    model: Arc::new(model),
                    old_label,
                    new_label,
                }
            }
            unmerged @ DiffContent::Unmerged { .. } => Self::NoText(unmerged),
        }
    }
}

/// Reads one path's comparison through [`RepositoryService::diff`] and renders
/// it.
///
/// `previous_path` is a rename or copy source: the old side reads it instead of
/// `relative_path`, so a renamed file compares against its own former content
/// rather than against nothing.
///
/// The caller owns cancellation and must fence completed results by request.
/// Git is interruptible; CPU work checks between rows, lexical scope operations
/// and native paragraphs. A single parser line, native shaping call, or imara
/// diff operation is indivisible and finishes before the next checkpoint.
pub fn load_repository_diff(
    worktree: &Path,
    relative_path: &Path,
    basis: &DiffBasis,
    previous_path: Option<&Path>,
    theme: crate::settings::SyntaxTheme,
    font: cosmic::iced::Font,
    cancellation: &CancellationToken,
) -> RenderedDiff {
    match read_repository_diff(
        &RepositoryService::system("git"),
        worktree,
        relative_path,
        basis,
        previous_path,
        cancellation,
    ) {
        Ok(content) => {
            RenderedDiff::from_content(content, relative_path, theme, font, cancellation)
        }
        Err(error) => RenderedDiff::Error(error),
    }
}

/// Both sides of one path's comparison, read by `git`, such as a device's.
pub(crate) fn read_repository_diff(
    git: &dyn crate::repository::PullRequestGit,
    worktree: &Path,
    relative_path: &Path,
    basis: &DiffBasis,
    previous_path: Option<&Path>,
    cancellation: &CancellationToken,
) -> Result<DiffContent, String> {
    let request = diff_request(worktree, relative_path, basis, previous_path)?;
    git.diff(&request, cancellation)
        .map_err(|error| error.to_string())
}

/// The request for one path's comparison. `RepoPath` *is* the path
/// validation: it rejects an absolute path, `.`, `..`, an empty component
/// and an interior NUL, which is what makes the pathspec safe to hand to Git.
pub fn diff_request(
    worktree: &Path,
    relative_path: &Path,
    basis: &DiffBasis,
    previous_path: Option<&Path>,
) -> Result<DiffRequest, String> {
    Ok(DiffRequest {
        worktree: worktree.to_path_buf(),
        basis: basis.to_read(),
        path: RepoPath::parse(relative_path).map_err(|error| error.to_string())?,
        old_path: previous_path
            .map(RepoPath::parse)
            .transpose()
            .map_err(|error| error.to_string())?,
    })
}

pub fn build_diff(before: &str, after: &str) -> DiffModel {
    let cancellation = CancellationToken::new();
    let before: Arc<str> = Arc::from(before);
    let after: Arc<str> = Arc::from(after);
    let mut model = build_diff_rows(&before, &after, false, &cancellation)
        .expect("local token is not cancelled");
    measure_diff(&mut model, cosmic::iced::Font::MONOSPACE, &cancellation)
        .expect("local token is not cancelled");
    model
}

fn rows_digest(before: &str, after: &str, ignore_whitespace: bool) -> u64 {
    use std::hash::BuildHasher;
    std::hash::BuildHasherDefault::<std::hash::DefaultHasher>::default().hash_one((
        before,
        after,
        ignore_whitespace,
    ))
}

fn build_diff_rows(
    before: &Arc<str>,
    after: &Arc<str>,
    ignore_whitespace: bool,
    cancellation: &CancellationToken,
) -> Result<DiffModel, Cancelled> {
    check_cancelled(cancellation)?;
    if before.as_ref() == after.as_ref() {
        // Keep every context row, but skip interning and line diffing entirely.
        // Rows reference slices of `before` directly with zero per-line allocations.
        let mut offset = 0usize;
        let mut ranges = Vec::new();
        for raw in before.split_inclusive('\n') {
            check_cancelled(cancellation)?;
            let line = display_line(raw);
            ranges.push((offset, offset + line.text.len()));
            offset += raw.len();
        }
        let mut inline_rows = Vec::with_capacity(ranges.len());
        let mut split_rows = Vec::with_capacity(ranges.len());
        let mut unchanged = <[Vec<Range<usize>>; 2]>::default();
        let mut old_cursor = 0;
        let mut new_cursor = 0;
        append_context(
            before,
            before,
            &ranges,
            &ranges,
            true,
            &mut old_cursor,
            ranges.len(),
            &mut new_cursor,
            ranges.len(),
            &mut inline_rows,
            &mut split_rows,
            &mut unchanged,
            cancellation,
        )?;
        check_cancelled(cancellation)?;
        return Ok(DiffModel {
            line_counts: [ranges.len(); 2],
            before: Arc::clone(before),
            after: Arc::clone(before),
            rows_digest: rows_digest(before, after, ignore_whitespace),
            absent: [false; 2],
            executable: [false; 2],
            rows: Arc::new(DiffRows {
                hunks: Vec::new(),
                ignored_whitespace: ignore_whitespace.then(IgnoredWhitespace::default),
                inline_rows,
                split_rows,
                inline_change_starts: Vec::new(),
                split_change_starts: Vec::new(),
                unchanged,
            }),
            additions: 0,
            deletions: 0,
            max_line_width: [0; 2],
            measured_font: None,
            syntax: DiffSyntax::default(),
        });
    }
    let diff = if ignore_whitespace {
        let mut input = InternedInput::default();
        input.update_before(before.split_inclusive('\n').map(Unspaced));
        input.update_after(after.split_inclusive('\n').map(Unspaced));
        line_diff(&input, cancellation)?
    } else {
        line_diff(
            &InternedInput::new(before.as_ref(), after.as_ref()),
            cancellation,
        )?
    };
    let (before_lines, before_ranges) = source_lines(before, cancellation)?;
    let (after_lines, after_ranges) = source_lines(after, cancellation)?;
    let mut inline_rows = Vec::with_capacity(before_lines.len().max(after_lines.len()));
    let mut split_rows = Vec::with_capacity(before_lines.len().max(after_lines.len()));
    let mut inline_change_starts = Vec::new();
    let mut split_change_starts = Vec::new();
    let mut unchanged = <[Vec<Range<usize>>; 2]>::default();
    let mut old_cursor = 0usize;
    let mut new_cursor = 0usize;
    let mut before_endings = HashMap::<&str, u8>::new();
    let mut after_endings = HashMap::<&str, u8>::new();
    // Ignoring whitespace ignores changed endings.
    let converted = !ignore_whitespace && converts_endings(&before_lines, &after_lines);
    let mut intraline_budget = 4_000_000usize;
    let mut pairing_budget = 1_000_000usize;
    let mut hunks = Vec::new();

    for hunk in diff.hunks() {
        check_cancelled(cancellation)?;
        hunks.push(DiffHunk {
            before: hunk.before.clone(),
            after: hunk.after.clone(),
        });
        append_context(
            before,
            after,
            &before_ranges,
            &after_ranges,
            false,
            &mut old_cursor,
            hunk.before.start as usize,
            &mut new_cursor,
            hunk.after.start as usize,
            &mut inline_rows,
            &mut split_rows,
            &mut unchanged,
            cancellation,
        )?;
        inline_change_starts.push(inline_rows.len());
        split_change_starts.push(split_rows.len());

        let old_start = hunk.before.start as usize;
        let old_end = hunk.before.end as usize;
        let new_start = hunk.after.start as usize;
        let new_end = hunk.after.end as usize;
        before_endings.clear();
        after_endings.clear();
        for line in &before_lines[old_start..old_end] {
            check_cancelled(cancellation)?;
            *before_endings.entry(line.text).or_default() |= line.ending.bit();
        }
        for line in &after_lines[new_start..new_end] {
            check_cancelled(cancellation)?;
            *after_endings.entry(line.text).or_default() |= line.ending.bit();
        }
        for (offset, line) in before_lines[old_start..old_end].iter().enumerate() {
            check_cancelled(cancellation)?;
            let ending_changed = line.ending_differs(&after_endings)
                || (converted && line.ending != LineEnding::None)
                || line.alone_unended(&after_lines);
            let (start, end) = before_ranges[old_start + offset];
            inline_rows.push(InlineDiffRow {
                old_line: Some((old_start + offset + 1) as u32),
                new_line: None,
                text: if ending_changed {
                    DiffLineText::Owned(Box::new(line.changed_text()))
                } else {
                    DiffLineText::from_slice(true, start, end, line.text)
                },
                kind: DiffRowKind::Deletion,
                changed: Vec::new(),
            });
        }
        for (offset, line) in after_lines[new_start..new_end].iter().enumerate() {
            check_cancelled(cancellation)?;
            let ending_changed = line.ending_differs(&before_endings)
                || (converted && line.ending != LineEnding::None)
                || line.alone_unended(&before_lines);
            let (start, end) = after_ranges[new_start + offset];
            inline_rows.push(InlineDiffRow {
                old_line: None,
                new_line: Some((new_start + offset + 1) as u32),
                text: if ending_changed {
                    DiffLineText::Owned(Box::new(line.changed_text()))
                } else {
                    DiffLineText::from_slice(false, start, end, line.text)
                },
                kind: DiffRowKind::Addition,
                changed: Vec::new(),
            });
        }

        let matches = replacement_matches(
            &before_lines[old_start..old_end],
            &after_lines[new_start..new_end],
            &mut pairing_budget,
            cancellation,
        )?;
        let mut matches = matches.into_iter().peekable();
        let mut old_offset = 0;
        let mut new_offset = 0;
        let old_len = old_end - old_start;
        let new_len = new_end - new_start;
        let inline_start = *inline_change_starts.last().expect("current hunk");
        while old_offset < old_len || new_offset < new_len {
            check_cancelled(cancellation)?;
            let (next_old, next_new) = matches.peek().copied().unwrap_or((old_len, new_len));
            let similar = old_offset == next_old && new_offset == next_new;
            let old_index = (similar || old_offset < next_old).then_some(old_offset);
            let new_index = (similar || new_offset < next_new).then_some(new_offset);
            if similar {
                matches.next();
            }
            // Reuse the exact inline display text, including ending markers.
            let old_display = old_index.map(|index| inline_rows[inline_start + index].text.clone());
            let new_display =
                new_index.map(|index| inline_rows[inline_start + old_len + index].text.clone());
            let old_str = old_display
                .as_ref()
                .map_or("", |text| text.as_str(before, after));
            let new_str = new_display
                .as_ref()
                .map_or("", |text| text.as_str(before, after));
            let (mut old_changed, mut new_changed) = if similar {
                intraline_changes(old_str, new_str, &mut intraline_budget)
            } else {
                // Adjacency is not evidence of a corresponding edited line.
                (whole_line_change(old_str), whole_line_change(new_str))
            };
            if ignore_whitespace {
                let has_words = |text: &str, range: &Range<usize>| {
                    Unspaced(&text[range.clone()]).words().next().is_some()
                };
                // A line split or joined by a space has no other mark.
                if old_changed.iter().any(|range| has_words(old_str, range))
                    || new_changed.iter().any(|range| has_words(new_str, range))
                {
                    old_changed.retain(|range| has_words(old_str, range));
                    new_changed.retain(|range| has_words(new_str, range));
                }
            }
            if let Some(index) = old_index {
                inline_rows[inline_start + index]
                    .changed
                    .clone_from(&old_changed);
                old_offset += 1;
            }
            if let Some(index) = new_index {
                inline_rows[inline_start + old_len + index]
                    .changed
                    .clone_from(&new_changed);
                new_offset += 1;
            }
            split_rows.push(SplitDiffRow {
                old_line: old_index.map(|index| (old_start + index + 1) as u32),
                new_line: new_index.map(|index| (new_start + index + 1) as u32),
                old_text: old_display,
                new_text: new_display,
                old_changed,
                new_changed,
                kind: match (old_index, new_index) {
                    (Some(_), Some(_)) => DiffRowKind::Modification,
                    (Some(_), None) => DiffRowKind::Deletion,
                    (None, Some(_)) => DiffRowKind::Addition,
                    (None, None) => unreachable!("a diff hunk cannot be empty on both sides"),
                },
            });
        }
        old_cursor = old_end;
        new_cursor = new_end;
    }
    append_context(
        before,
        after,
        &before_ranges,
        &after_ranges,
        false,
        &mut old_cursor,
        before_lines.len(),
        &mut new_cursor,
        after_lines.len(),
        &mut inline_rows,
        &mut split_rows,
        &mut unchanged,
        cancellation,
    )?;

    let ignored_whitespace = if ignore_whitespace {
        let differs = |row: &SplitDiffRow| {
            row.kind == DiffRowKind::Context
                && row.old_line.zip(row.new_line).is_some_and(|(old, new)| {
                    before_lines[old as usize - 1] != after_lines[new as usize - 1]
                })
        };
        let exact = line_diff(
            &InternedInput::new(before.as_ref(), after.as_ref()),
            cancellation,
        )?;
        Some(IgnoredWhitespace {
            hidden: split_rows
                .iter()
                .enumerate()
                .filter(|(_, row)| differs(row))
                .map(|(index, _)| index)
                .collect(),
            added: exact
                .hunks()
                .flat_map(|hunk| hunk.after)
                .map(|line| line as usize)
                .collect(),
            other_hunks: !exact
                .hunks()
                .map(|hunk| (hunk.before, hunk.after))
                .eq(diff.hunks().map(|hunk| (hunk.before, hunk.after))),
        })
    } else {
        None
    };

    Ok(DiffModel {
        line_counts: [before_lines.len(), after_lines.len()],
        before: Arc::clone(before),
        after: Arc::clone(after),
        rows_digest: rows_digest(before, after, ignore_whitespace),
        absent: [false; 2],
        executable: [false; 2],
        rows: Arc::new(DiffRows {
            hunks,
            ignored_whitespace,
            inline_rows,
            split_rows,
            inline_change_starts,
            split_change_starts,
            unchanged,
        }),
        additions: diff.count_additions(),
        deletions: diff.count_removals(),
        max_line_width: [0; 2],
        measured_font: None,
        syntax: DiffSyntax::default(),
    })
}

/// The lines of `text` as they are drawn, each with its byte range there.
///
/// They come from the text itself: lines that compare equal need not be the
/// same.
fn source_lines<'a>(
    text: &'a str,
    cancellation: &CancellationToken,
) -> Result<(Vec<DisplayLine<'a>>, Vec<(usize, usize)>), Cancelled> {
    let mut offset = 0;
    let mut lines = Vec::new();
    let mut ranges = Vec::new();
    for raw in text.split_inclusive('\n') {
        check_cancelled(cancellation)?;
        let line = display_line(raw);
        ranges.push((offset, offset + line.text.len()));
        lines.push(line);
        offset += raw.len();
    }
    Ok((lines, ranges))
}

/// The byte offset line `line` (0-based) starts at; the text's length for
/// the line after its last.
fn line_offset(text: &str, line: usize) -> Option<usize> {
    if line == 0 {
        return Some(0);
    }
    text.match_indices('\n')
        .nth(line - 1)
        .map(|(index, _)| index + 1)
        .or_else(|| (line == text.split_inclusive('\n').count()).then_some(text.len()))
}

/// Unchanged rows kept beside every change, as `git diff` does by default.
pub const FOLD_CONTEXT: usize = 3;
/// A fold stands in for its rows with one row of its own, so hiding only a
/// handful would cost nearly as much height as it saves.
pub const FOLD_MIN_HIDDEN: usize = 4;

/// The reference size widths are measured at: the default editor font size.
/// The surface scales them to the editor's actual size, since glyph advances
/// scale with it; a different family is measured again instead.
pub const DIFF_FONT_SIZE: f32 = 14.0;
/// The default editor line: [`DIFF_FONT_SIZE`] at the editor's 1.5 spacing.
pub(crate) const DIFF_LINE_HEIGHT: f32 = 21.0;

/// Use the same native paragraph, advanced shaping, font and no-wrap policy as
/// Rich text. Character counts are not pixel advances: combining marks, tabs,
/// fallback glyphs and ligatures must be measured by the renderer.
#[cfg(test)]
fn shaped_line_width(line: &str, changed: &[Range<usize>], syntax: &[SyntaxSpan]) -> f32 {
    shaped_spans_width(&line_spans(
        line,
        changed,
        syntax,
        cosmic::iced::Color::TRANSPARENT,
    ))
}

#[cfg(test)]
fn shaped_spans_width(spans: &[cosmic::iced::widget::text::Span<'_>]) -> f32 {
    use cosmic::iced::{
        Font, Pixels, Size,
        advanced::text::{self, Paragraph as _},
    };

    let paragraph = <cosmic::Renderer as text::Renderer>::Paragraph::with_spans(text::Text {
        content: spans,
        bounds: Size::new(f32::INFINITY, f32::INFINITY),
        size: Pixels(DIFF_FONT_SIZE),
        line_height: text::LineHeight::Absolute(Pixels(DIFF_LINE_HEIGHT)),
        font: Font::MONOSPACE,
        align_x: text::Alignment::Left,
        align_y: cosmic::iced::alignment::Vertical::Top,
        shaping: text::Shaping::Advanced,
        wrapping: text::Wrapping::None,
        ellipsize: text::Ellipsize::None,
    });
    paragraph.min_bounds().width
}

/// Span boundaries also participate in native shaping, so measurement and
/// drawing must partition intraline highlights identically.
pub(crate) fn line_spans<'a, Link>(
    text: &'a str,
    changed: &[Range<usize>],
    syntax: &[SyntaxSpan],
    background: cosmic::iced::Color,
) -> Vec<cosmic::iced::widget::text::Span<'a, Link>> {
    use cosmic::iced::widget::text::Span;

    let mut spans = Vec::with_capacity(changed.len() * 2 + syntax.len() + 1);
    let mut cursor = 0;
    let mut change_index = 0;
    let mut syntax_index = 0;
    while cursor < text.len() {
        while changed
            .get(change_index)
            .is_some_and(|range| range.end <= cursor)
        {
            change_index += 1;
        }
        while syntax
            .get(syntax_index)
            .is_some_and(|span| span.range().end <= cursor)
        {
            syntax_index += 1;
        }
        let change = changed.get(change_index);
        let style = syntax.get(syntax_index);
        let next_boundary = |range: &Range<usize>| {
            if range.start > cursor {
                range.start
            } else {
                range.end
            }
        };
        let end = change
            .map_or(text.len(), next_boundary)
            .min(style.map_or(text.len(), |span| next_boundary(&span.range())))
            .min(text.len());
        let mut span = Span::new(&text[cursor..end]);
        if change.is_some_and(|range| range.contains(&cursor)) {
            span = span.background(background);
        }
        if let Some(style) = style.filter(|span| span.range().contains(&cursor)) {
            if let Some(color) = style.color() {
                span = span.color(color);
            }
            if let Some(font) = style.font() {
                span = span.font(font);
            }
        }
        spans.push(span);
        cursor = end;
    }
    spans
}

/// The colours diff rows draw with, resolved from the theme once for a whole
/// view rather than once per row.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DiffPalette {
    context: cosmic::iced::Color,
    added: cosmic::iced::Color,
    removed: cosmic::iced::Color,
    /// Word emphasis, already mixed over its row's tint.
    added_emphasis: cosmic::iced::Color,
    removed_emphasis: cosmic::iced::Color,
    foreground: cosmic::iced::Color,
    pub dark: bool,
}

impl DiffPalette {
    pub fn new(theme: &cosmic::Theme) -> Self {
        Self::toned(
            theme,
            diff_row_background(theme, DiffRowKind::Addition),
            diff_row_background(theme, DiffRowKind::Deletion),
            crate::design::success_color(theme),
            crate::design::destructive_color(theme),
        )
    }

    /// For two versions of a file that differ without either being wrong,
    /// such as a conflict's: the lines only in one are tinted in a hue that
    /// names their side rather than judging it, as success and failure would.
    pub fn versions(theme: &cosmic::Theme) -> Self {
        let palette = &theme.cosmic().palette;
        let added: cosmic::iced::Color = palette.accent_blue.into();
        let removed: cosmic::iced::Color = palette.accent_purple.into();
        let tone = |hue| crate::design::diff_tone(theme, hue);
        Self::toned(theme, tone(added), tone(removed), added, removed)
    }

    /// Rows tinted `added` and `removed`, whose changed words are emphasised
    /// in `added_hue` and `removed_hue`.
    fn toned(
        theme: &cosmic::Theme,
        added: cosmic::iced::Color,
        removed: cosmic::iced::Color,
        added_hue: cosmic::iced::Color,
        removed_hue: cosmic::iced::Color,
    ) -> Self {
        let dark = theme.theme_type.is_dark();
        // Keep additions and deletions distinct without obscuring their text.
        let alpha = if dark { 0.24 } else { 0.18 };
        Self {
            context: diff_row_background(theme, DiffRowKind::Context),
            added,
            removed,
            added_emphasis: diff_tint(
                cosmic::iced::Color {
                    a: alpha,
                    ..added_hue
                },
                added,
            ),
            removed_emphasis: diff_tint(
                cosmic::iced::Color {
                    a: alpha,
                    ..removed_hue
                },
                removed,
            ),
            foreground: theme.cosmic().on_bg_color().into(),
            dark,
        }
    }

    /// The ink of a line's text where its syntax gives it none.
    pub fn foreground(&self) -> cosmic::iced::Color {
        self.foreground
    }

    pub fn row_background(&self, kind: DiffRowKind) -> cosmic::iced::Color {
        match kind {
            DiffRowKind::Addition => self.added,
            DiffRowKind::Deletion => self.removed,
            DiffRowKind::Context | DiffRowKind::Modification => self.context,
        }
    }

    fn emphasis(&self, kind: DiffRowKind) -> cosmic::iced::Color {
        match kind {
            DiffRowKind::Addition => self.added_emphasis,
            DiffRowKind::Deletion => self.removed_emphasis,
            DiffRowKind::Context | DiffRowKind::Modification => self.context,
        }
    }
}

/// `text` as the shaper is given it, byte for byte as long. A separator inside
/// a line, such as a progress bar's carriage return, would start a paragraph
/// below the row's one line, so a space that doesn't takes its place.
fn one_line(text: &str) -> Cow<'_, str> {
    let drawn = |character: char| match character {
        '\r' | '\u{1c}'..='\u{1e}' => ' ',
        '\u{85}' => '\u{a0}',
        '\u{2029}' => '\u{2007}',
        _ => character,
    };
    if text.chars().all(|character| drawn(character) == character) {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(text.chars().map(drawn).collect())
    }
}

/// One diff row's text as drawn: syntax colour corrected to stay readable on
/// the row's tint, and the words that changed emphasised.
///
/// `family`, when given, is the family every span is drawn in; syntax keeps
/// its weight and style in it, as the row was measured.
pub fn styled_line_spans<'a, Link>(
    text: &'a str,
    changed: &[Range<usize>],
    syntax: &[SyntaxSpan],
    kind: DiffRowKind,
    palette: &DiffPalette,
    family: Option<cosmic::iced::font::Family>,
) -> Vec<cosmic::iced::widget::text::Span<'a, Link>> {
    let row_background = palette.row_background(kind);
    // A wholly added/deleted line already has a line tint. Word emphasis is
    // useful only when it distinguishes an edit within otherwise shared text.
    let changed = if changed == [0..text.len()] {
        &[]
    } else {
        changed
    };
    let emphasis = palette.emphasis(kind);
    let mut spans = line_spans(text, changed, syntax, emphasis);
    for span in &mut spans {
        if let Cow::Borrowed(text) = span.text {
            span.text = one_line(text);
        }
        if let (Some(font), Some(family)) = (&mut span.font, family) {
            font.family = family;
        }
        let background = if span.highlight.is_some() {
            emphasis
        } else {
            row_background
        };
        let foreground = span.color.unwrap_or(palette.foreground);
        span.color = Some(readable_diff_color(foreground, background));
    }
    spans
}

fn color_over(
    foreground: cosmic::iced::Color,
    background: cosmic::iced::Color,
) -> cosmic::iced::Color {
    if foreground.a == 1.0 {
        return foreground;
    }
    if foreground.a == 0.0 {
        return background;
    }
    let foreground = foreground.into_linear();
    let background = background.into_linear();
    let alpha = foreground[3];
    cosmic::iced::Color::from_linear_rgba(
        foreground[0] * alpha + background[0] * (1.0 - alpha),
        foreground[1] * alpha + background[1] * (1.0 - alpha),
        foreground[2] * alpha + background[2] * (1.0 - alpha),
        1.0,
    )
}

/// `foreground` as drawn over `background`, moved toward black or white only
/// as far as it takes to reach a 4.5:1 contrast; see
/// [`crate::syntax_theme::readable`].
pub(crate) fn readable_diff_color(
    foreground: cosmic::iced::Color,
    background: cosmic::iced::Color,
) -> cosmic::iced::Color {
    crate::syntax_theme::readable(color_over(foreground, background), &[background])
}

/// Mix diff tints in display color space, then draw an opaque background.
/// Linear-light mixing made small alpha values much brighter than expected.
pub(crate) fn diff_tint(
    tint: cosmic::iced::Color,
    background: cosmic::iced::Color,
) -> cosmic::iced::Color {
    cosmic::iced::Color::from_rgb(
        background.r + (tint.r - background.r) * tint.a,
        background.g + (tint.g - background.g) * tint.a,
        background.b + (tint.b - background.b) * tint.a,
    )
}

/// A row that stands in for unchanged lines: a fold, or the lines between
/// two hunks.
pub fn diff_fold_background(theme: &cosmic::Theme) -> cosmic::iced::Color {
    let mut accent = crate::design::accent_color(theme);
    accent.a = if theme.theme_type.is_dark() {
        0.10
    } else {
        0.07
    };
    diff_tint(accent, theme.cosmic().bg_color().into())
}

/// A line number in a diff's gutter: the text colour, faded.
pub fn diff_gutter_text(theme: &cosmic::Theme) -> cosmic::iced::widget::text::Style {
    let mut color: cosmic::iced::Color = theme.current_container().on.into();
    color.a = crate::design::diff_gutter_alpha(theme);
    cosmic::iced::widget::text::Style {
        color: Some(color),
        ..Default::default()
    }
}

pub(crate) fn diff_row_background(theme: &cosmic::Theme, kind: DiffRowKind) -> cosmic::iced::Color {
    match kind {
        DiffRowKind::Addition => crate::design::diff_added_color(theme),
        DiffRowKind::Deletion => crate::design::diff_removed_color(theme),
        _ => theme.cosmic().bg_color().into(),
    }
}

/// The largest hunk whose every pair of lines [`similar_lines`] weighs at
/// once. Weighing them finds the better correspondence, but one large hunk
/// would spend the budget of the whole file.
const WEIGHED_WHOLE_PAIRS: usize = 48 * 48;
/// The largest stretch of lines [`similar_lines`] weighs at all.
const MAX_WEIGHED_PAIRS: usize = 16_384;

/// The changed lines that correspond, in order, as indices into both sides.
///
/// A large hunk, such as a block that moved into a new scope, is first split
/// at the lines that differ only in indentation; what lies between those is
/// weighed on its own.
pub fn replacement_matches(
    before: &[DisplayLine<'_>],
    after: &[DisplayLine<'_>],
    budget: &mut usize,
    cancellation: &CancellationToken,
) -> Result<Vec<(usize, usize)>, Cancelled> {
    if before.len().saturating_mul(after.len()) <= WEIGHED_WHOLE_PAIRS {
        return similar_lines(before, after, budget, cancellation);
    }
    let mut matches = Vec::new();
    let (mut old, mut new) = (0, 0);
    let end = (before.len()..before.len(), after.len()..after.len());
    let runs = reindented_runs(before, after, budget, cancellation)?;
    for (old_run, new_run) in runs.into_iter().chain([end]) {
        let between = similar_lines(
            &before[old..old_run.start],
            &after[new..new_run.start],
            budget,
            cancellation,
        )?;
        matches.extend(between.into_iter().map(|pair| (old + pair.0, new + pair.1)));
        (old, new) = (old_run.end, new_run.end);
        matches.extend(old_run.zip(new_run));
    }
    Ok(matches)
}

/// Runs of lines that are the same on both sides but for the whitespace
/// around them. A run of only blank lines or brackets is no evidence that its
/// neighbours correspond, so it is left out.
#[allow(clippy::type_complexity)]
fn reindented_runs(
    before: &[DisplayLine<'_>],
    after: &[DisplayLine<'_>],
    budget: &mut usize,
    cancellation: &CancellationToken,
) -> Result<Vec<(Range<usize>, Range<usize>)>, Cancelled> {
    let bytes: usize = before.iter().chain(after).map(|line| line.text.len()).sum();
    if bytes > *budget {
        return Ok(Vec::new());
    }
    *budget -= bytes;
    let mut input = InternedInput::default();
    input.update_before(before.iter().map(|line| line.text.trim()));
    input.update_after(after.iter().map(|line| line.text.trim()));
    check_cancelled(cancellation)?;
    let diff = Diff::compute(Algorithm::Histogram, &input);
    check_cancelled(cancellation)?;
    let mut runs = Vec::new();
    let (mut old, mut new) = (0, 0);
    let end = (before.len()..before.len(), after.len()..after.len());
    let changes = diff.hunks().map(|hunk| {
        (
            hunk.before.start as usize..hunk.before.end as usize,
            hunk.after.start as usize..hunk.after.end as usize,
        )
    });
    for (old_change, new_change) in changes.chain([end]) {
        let run = (old..old_change.start, new..new_change.start);
        if before[run.0.clone()]
            .iter()
            .any(|line| line.text.contains(char::is_alphanumeric))
        {
            runs.push(run);
        }
        (old, new) = (old_change.end, new_change.end);
    }
    Ok(runs)
}

/// Find corresponding changed lines without using indentation or punctuation
/// as evidence. A bounded weighted sequence alignment keeps matches monotonic,
/// allowing leading insertions/deletions without shifting every intraline pair.
/// Oversized or exhausted hunks conservatively remain whole-line changes.
fn similar_lines(
    before: &[DisplayLine<'_>],
    after: &[DisplayLine<'_>],
    budget: &mut usize,
    cancellation: &CancellationToken,
) -> Result<Vec<(usize, usize)>, Cancelled> {
    let columns = after.len() + 1;
    let cells = (before.len() + 1).saturating_mul(columns);
    if before.is_empty() || after.is_empty() || cells > MAX_WEIGHED_PAIRS {
        return Ok(Vec::new());
    }
    let mut bytes = 0usize;
    for line in before.iter().chain(after) {
        check_cancelled(cancellation)?;
        bytes = bytes.saturating_add(line.text.len());
        if line.text.len() > 8192 || bytes > *budget {
            return Ok(Vec::new());
        }
    }
    *budget -= bytes;
    let mut words = Vec::with_capacity(before.len() + after.len());
    for line in before.iter().chain(after) {
        check_cancelled(cancellation)?;
        let mut line_words = line
            .text
            .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
            .filter(|word| word.chars().any(char::is_alphanumeric))
            .collect::<Vec<_>>();
        line_words.sort_unstable();
        words.push(line_words);
    }
    let (old_words, new_words) = words.split_at(before.len());
    let mut scores = vec![0u32; cells];
    let mut directions = vec![0u8; cells];
    for (old, old_words) in old_words.iter().enumerate() {
        for (new, new_words) in new_words.iter().enumerate() {
            check_cancelled(cancellation)?;
            // Charge bytes, not only token counts: long common identifier
            // prefixes also cost work in lexical comparisons.
            let work = old_words
                .iter()
                .chain(new_words)
                .map(|word| word.len() + 1)
                .sum::<usize>()
                + 1;
            if work > *budget {
                return Ok(Vec::new());
            }
            *budget -= work;
            let similarity = substantive_similarity(old_words, new_words);
            let cell = (old + 1) * columns + new + 1;
            let above = scores[cell - columns];
            let left = scores[cell - 1];
            let paired = scores[cell - columns - 1] + similarity;
            if similarity != 0 && paired >= above.max(left) {
                scores[cell] = paired;
                directions[cell] = 1;
            } else if above >= left {
                scores[cell] = above;
                directions[cell] = 2;
            } else {
                scores[cell] = left;
                directions[cell] = 3;
            }
        }
    }
    let mut matches = Vec::new();
    let mut old = before.len();
    let mut new = after.len();
    while old != 0 && new != 0 {
        check_cancelled(cancellation)?;
        match directions[old * columns + new] {
            1 => {
                old -= 1;
                new -= 1;
                matches.push((old, new));
            }
            2 => old -= 1,
            _ => new -= 1,
        }
    }
    matches.reverse();
    Ok(matches)
}

/// Dice overlap of substantive bytes, counting repeated words only as often as
/// they occur on both sides. A shared keyword alone must not align whole blocks.
fn substantive_similarity(before: &[&str], after: &[&str]) -> u32 {
    let total: usize = before.iter().chain(after).map(|word| word.len()).sum();
    if total == 0 {
        return 0;
    }
    let mut shared = 0;
    let mut old = 0;
    let mut new = 0;
    while old < before.len() && new < after.len() {
        match before[old].cmp(after[new]) {
            std::cmp::Ordering::Less => old += 1,
            std::cmp::Ordering::Greater => new += 1,
            std::cmp::Ordering::Equal => {
                shared += before[old].len();
                old += 1;
                new += 1;
            }
        }
    }
    if shared * 10 < total * 3 {
        0
    } else {
        (shared * 2000 / total) as u32
    }
}

/// The words that changed in one run of a patch's changed lines: `removed`
/// lines replaced by `added` ones, each line's changes as byte ranges of
/// its text, in the order given.
///
/// A removed line is paired with the added line that replaced it, as
/// [`replacement_matches`] finds them, and only a pair has words picked out
/// ([`intraline_changes`]); a line with no partner changed as a whole, since
/// lying next to another is not evidence that it replaced it. The budgets
/// are spent as those two spend them, across every run of one comparison.
pub fn replacement_changes(
    removed: &[&str],
    added: &[&str],
    pairing_budget: &mut usize,
    intraline_budget: &mut usize,
    cancellation: &CancellationToken,
) -> Result<(Vec<Vec<Range<usize>>>, Vec<Vec<Range<usize>>>), Cancelled> {
    fn display<'a>(lines: &[&'a str]) -> Vec<DisplayLine<'a>> {
        lines.iter().map(|line| display_line(line)).collect()
    }
    let matches = replacement_matches(
        &display(removed),
        &display(added),
        pairing_budget,
        cancellation,
    )?;
    let mut old_changes = Vec::with_capacity(removed.len());
    let mut new_changes = Vec::with_capacity(added.len());
    let mut matches = matches.into_iter().peekable();
    while old_changes.len() < removed.len() || new_changes.len() < added.len() {
        let (old, new) = (old_changes.len(), new_changes.len());
        let (next_old, next_new) = matches
            .peek()
            .copied()
            .unwrap_or((removed.len(), added.len()));
        if old == next_old && new == next_new {
            matches.next();
            let (before, after) = intraline_changes(removed[old], added[new], intraline_budget);
            old_changes.push(before);
            new_changes.push(after);
        } else if old < next_old {
            old_changes.push(whole_line_change(removed[old]));
        } else {
            new_changes.push(whole_line_change(added[new]));
        }
    }
    Ok((old_changes, new_changes))
}

pub fn whole_line_change(text: &str) -> Vec<Range<usize>> {
    if text.is_empty() {
        Vec::new()
    } else {
        vec![0..text.len()]
    }
}

/// Word/whitespace/punctuation tokens preserve the original UTF-8 slices. The
/// byte, token-product and whole-file budgets bound pathological replacement
/// hunks; when exhausted the actual entire changed line remains highlighted.
pub fn intraline_changes(
    before: &str,
    after: &str,
    budget: &mut usize,
) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
    let whole = whole_line_change;
    if before == after {
        return (Vec::new(), Vec::new());
    }
    if before.is_empty() || after.is_empty() || before.len() + after.len() > 8192 || *budget == 0 {
        return (whole(before), whole(after));
    }
    let old_tokens = word_ranges(before);
    let new_tokens = word_ranges(after);
    let work = old_tokens.len().saturating_mul(new_tokens.len());
    if work > 262_144 || work > *budget {
        return (whole(before), whole(after));
    }
    *budget -= work;
    let mut input = InternedInput::default();
    input.update_before(old_tokens.iter().map(|range| &before[range.clone()]));
    input.update_after(new_tokens.iter().map(|range| &after[range.clone()]));
    let diff = Diff::compute(Algorithm::Histogram, &input);
    let mut old_changed = Vec::new();
    let mut new_changed = Vec::new();
    for hunk in diff.hunks() {
        if !hunk.before.is_empty() {
            old_changed.push(
                old_tokens[hunk.before.start as usize].start
                    ..old_tokens[hunk.before.end as usize - 1].end,
            );
        }
        if !hunk.after.is_empty() {
            new_changed.push(
                new_tokens[hunk.after.start as usize].start
                    ..new_tokens[hunk.after.end as usize - 1].end,
            );
        }
    }
    (old_changed, new_changed)
}

fn word_ranges(text: &str) -> Vec<Range<usize>> {
    let mut ranges: Vec<Range<usize>> = Vec::new();
    let mut previous = 0;
    for (start, ch) in text.char_indices() {
        let kind = if ch.is_whitespace() {
            1
        } else if ch.is_alphanumeric() || ch == '_' {
            2
        } else {
            0
        };
        if kind != 0 && kind == previous {
            ranges.last_mut().expect("preceding token").end = start + ch.len_utf8();
        } else {
            ranges.push(start..start + ch.len_utf8());
        }
        previous = kind;
    }
    ranges
}

#[allow(clippy::too_many_arguments)]
fn append_context(
    before: &str,
    after: &str,
    before_ranges: &[(usize, usize)],
    after_ranges: &[(usize, usize)],
    identical: bool,
    old_cursor: &mut usize,
    old_end: usize,
    new_cursor: &mut usize,
    new_end: usize,
    inline: &mut Vec<InlineDiffRow>,
    split: &mut Vec<SplitDiffRow>,
    unchanged: &mut [Vec<Range<usize>>; 2],
    cancellation: &CancellationToken,
) -> Result<(), Cancelled> {
    debug_assert_eq!(old_end - *old_cursor, new_end - *new_cursor);
    let starts = [inline.len(), split.len()];
    while *old_cursor < old_end && *new_cursor < new_end {
        check_cancelled(cancellation)?;
        let old_line = *old_cursor + 1;
        let new_line = *new_cursor + 1;
        let (old_start, old_end_byte) = before_ranges[*old_cursor];
        let old_text = DiffLineText::from_slice(
            true,
            old_start,
            old_end_byte,
            &before[old_start..old_end_byte],
        );
        let new_text = if identical {
            old_text.clone()
        } else {
            let (new_start, new_end_byte) = after_ranges[*new_cursor];
            DiffLineText::from_slice(
                false,
                new_start,
                new_end_byte,
                &after[new_start..new_end_byte],
            )
        };
        // Where whitespace is ignored the sides can differ, and one row for
        // both shows the file as it is now.
        inline.push(InlineDiffRow {
            old_line: Some(old_line as u32),
            new_line: Some(new_line as u32),
            text: new_text.clone(),
            kind: DiffRowKind::Context,
            changed: Vec::new(),
        });
        split.push(SplitDiffRow {
            old_line: Some(old_line as u32),
            new_line: Some(new_line as u32),
            old_text: Some(old_text),
            new_text: Some(new_text),
            kind: DiffRowKind::Context,
            old_changed: Vec::new(),
            new_changed: Vec::new(),
        });
        *old_cursor += 1;
        *new_cursor += 1;
    }
    if inline.len() > starts[0] {
        unchanged[0].push(starts[0]..inline.len());
        unchanged[1].push(starts[1]..split.len());
    }
    Ok(())
}

/// What a line whose ending changed is drawn with, after a space.
pub(crate) const LINE_ENDING_MARKS: [&str; 3] = ["[LF]", "[CRLF]", "[no newline]"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineEnding {
    Lf,
    CrLf,
    None,
}

impl LineEnding {
    const fn bit(self) -> u8 {
        match self {
            Self::Lf => 1,
            Self::CrLf => 2,
            Self::None => 4,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayLine<'a> {
    text: &'a str,
    ending: LineEnding,
}

impl DisplayLine<'_> {
    fn ending_differs(&self, other: &HashMap<&str, u8>) -> bool {
        other
            .get(self.text)
            .is_some_and(|endings| endings & !self.ending.bit() != 0)
    }

    /// Whether this line, the last of its file, has no newline although the
    /// last of `other`, the other file's lines, has one.
    fn alone_unended(&self, other: &[DisplayLine<'_>]) -> bool {
        self.ending == LineEnding::None
            && other
                .last()
                .is_some_and(|line| line.ending != LineEnding::None)
    }

    fn changed_text(&self) -> String {
        let [lf, crlf, none] = LINE_ENDING_MARKS;
        let ending = match self.ending {
            LineEnding::Lf => lf,
            LineEnding::CrLf => crlf,
            LineEnding::None => none,
        };
        format!("{} {ending}", self.text)
    }
}

/// Whether every line's ending changed, as in a file that Git checks out with
/// other line endings than it stores.
fn converts_endings(before: &[DisplayLine<'_>], after: &[DisplayLine<'_>]) -> bool {
    common_ending(before)
        .zip(common_ending(after))
        .is_some_and(|(before, after)| before != after)
}

/// The ending all `lines` have that have one, unless they differ.
fn common_ending(lines: &[DisplayLine<'_>]) -> Option<LineEnding> {
    let mut endings = lines
        .iter()
        .map(|line| line.ending)
        .filter(|ending| *ending != LineEnding::None);
    let first = endings.next()?;
    endings.all(|ending| ending == first).then_some(first)
}

pub fn display_line(line: &str) -> DisplayLine<'_> {
    if let Some(text) = line.strip_suffix("\r\n") {
        DisplayLine {
            text,
            ending: LineEnding::CrLf,
        }
    } else if let Some(text) = line.strip_suffix('\n') {
        DisplayLine {
            text,
            ending: LineEnding::Lf,
        }
    } else {
        DisplayLine {
            text: line,
            ending: LineEnding::None,
        }
    }
}

#[cfg(test)]
mod tests;
