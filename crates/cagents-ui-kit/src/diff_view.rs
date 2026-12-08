//! Immutable native diff models computed away from the application update thread.

use std::{
    collections::HashMap,
    ops::Range,
    path::Path,
    sync::{Arc, LazyLock, Weak},
};

use imara_diff::{Algorithm, Diff, InternedInput};

use crate::repository::{
    CancellationToken, DiffBasis, DiffContent, DiffRequest, RepoPath, RepositoryService,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineDiffRow {
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
    pub text: String,
    pub kind: DiffRowKind,
    /// UTF-8 byte ranges in the displayed text, computed once on the diff worker.
    pub changed: Vec<Range<usize>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitDiffRow {
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
    pub old_text: Option<String>,
    pub new_text: Option<String>,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffModel {
    /// Complete line extents, retained for constant-time review anchor checks.
    pub line_counts: [usize; 2],
    /// Exact source baseline, including original line endings and final newline.
    pub before: Arc<str>,
    /// Exact compared text, as exact as [`Self::before`].
    pub after: Arc<str>,
    /// Every change region, in file order: hunk `i` is the one whose rows
    /// start at `change_starts(mode)[i]`.
    pub hunks: Vec<DiffHunk>,
    /// Whether `[before, after]` was a path that does not exist, which reads
    /// as empty text. Creating or deleting a file is a whole-file change, not
    /// a hunk of one.
    pub absent: [bool; 2],
    pub inline_rows: Vec<InlineDiffRow>,
    pub split_rows: Vec<SplitDiffRow>,
    pub inline_change_starts: Vec<usize>,
    pub split_change_starts: Vec<usize>,
    /// Maximal runs of unchanged rows, in file order, for `[inline, split]`.
    /// Both layouts hold the same runs with the same lengths, so run `i` of
    /// one names exactly the lines of run `i` of the other; only their row
    /// indices differ. Presentation decides how much of each run to fold.
    pub unchanged: [Vec<Range<usize>>; 2],
    pub additions: u32,
    pub deletions: u32,
    /// Shaped logical-pixel extents for [light, dark], rounded up on the worker.
    pub max_line_width: [u32; 2],
    pub syntax: DiffSyntax,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxSpan {
    range: Range<usize>,
    color: Option<[u32; 4]>,
    font: Option<cosmic::iced::Font>,
}

/// Full-side lexical state, cached for the light and dark palettes of one
/// syntax theme. A context row can have different syntax on each side after a
/// comment delimiter changes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiffSyntax {
    old: Arc<SyntaxLines>,
    new: Arc<SyntaxLines>,
    /// Which palette pair `old` and `new` were coloured from. Two models built
    /// from the same text under different themes are genuinely different
    /// models, so this belongs in the identity the cache compares.
    theme: crate::settings::EditorSyntaxTheme,
}

impl DiffSyntax {
    pub fn line(&self, old: bool, line: Option<u32>, dark: bool) -> &[SyntaxSpan] {
        let side = if old { &self.old } else { &self.new };
        line.and_then(|line| line.checked_sub(1))
            .and_then(|line| side[usize::from(dark)].get(line as usize))
            .map_or(&[], Vec::as_slice)
    }
}

/// The bundled grammar token for `path`: named files that a bare extension
/// would misread, then the lowercased extension, then the file name. CUDA uses
/// the bundled C++ grammar (there is no bundled CUDA grammar).
pub(crate) fn syntax_token(path: &Path) -> String {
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

/// Native bundled grammar names are shared by the editable buffer and diffs.
pub(crate) fn highlighter_settings(
    path: &Path,
    theme: crate::settings::EditorSyntaxTheme,
    dark: bool,
) -> cosmic::iced::highlighter::Settings {
    cosmic::iced::highlighter::Settings {
        theme: syntax_highlighter_theme(theme, dark),
        token: syntax_token(path),
    }
}

pub(crate) fn syntax_highlighter_theme(
    theme: crate::settings::EditorSyntaxTheme,
    dark: bool,
) -> cosmic::iced::highlighter::Theme {
    use cosmic::iced::highlighter::Theme;
    match theme {
        crate::settings::EditorSyntaxTheme::Auto => {
            if dark {
                Theme::Base16Ocean
            } else {
                Theme::InspiredGitHub
            }
        }
        crate::settings::EditorSyntaxTheme::SolarizedDark => Theme::SolarizedDark,
        crate::settings::EditorSyntaxTheme::Mocha => Theme::Base16Mocha,
        crate::settings::EditorSyntaxTheme::Ocean => Theme::Base16Ocean,
        crate::settings::EditorSyntaxTheme::Eighties => Theme::Base16Eighties,
        crate::settings::EditorSyntaxTheme::InspiredGitHub => Theme::InspiredGitHub,
    }
}

/// syntect's own name for the palette [`syntax_highlighter_theme`] selects.
///
/// The diff worker drives syntect directly — it colours every scope for both
/// palettes from one parse, which iced's per-line `Stream` cannot do — and
/// iced keeps `Theme::key` private, so the name has to be repeated here. It is
/// derived from the same function the editable buffer uses, so the two
/// surfaces cannot disagree about *which* palette the setting means.
fn syntect_theme_name(theme: crate::settings::EditorSyntaxTheme, dark: bool) -> &'static str {
    use cosmic::iced::highlighter::Theme;
    match syntax_highlighter_theme(theme, dark) {
        Theme::SolarizedDark => "Solarized (dark)",
        Theme::Base16Mocha => "base16-mocha.dark",
        Theme::Base16Ocean => "base16-ocean.dark",
        Theme::Base16Eighties => "base16-eighties.dark",
        Theme::InspiredGitHub => "InspiredGitHub",
    }
}

/// One text's highlighted lines, the light palette first and the dark second.
pub(crate) type SyntaxLines = [Vec<Vec<SyntaxSpan>>; 2];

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
    theme: crate::settings::EditorSyntaxTheme,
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
    theme: crate::settings::EditorSyntaxTheme,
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
    pub fn new(token: &str, theme: crate::settings::EditorSyntaxTheme) -> Self {
        Self::with_syntaxes(token, theme, syntax_lease())
    }

    /// Joins a live grammar only after it has coloured a snippet. A cold
    /// syntax set or grammar goes to the Markdown worker.
    pub(crate) fn try_warm(token: &str, theme: crate::settings::EditorSyntaxTheme) -> Option<Self> {
        let cache = syntax_cache();
        let mut current = cache.current.try_lock().ok()?;
        let syntaxes = current.shared.upgrade()?;
        if !current
            .warmed
            .contains(syntax_for(&syntaxes, token).name.as_str())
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
        theme: crate::settings::EditorSyntaxTheme,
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
/// A grammar compiles its regexes as it first meets each construct, which
/// costs a message with a Rust fence about 10 ms more than the next one, and
/// the compiled set holds about 20 MiB. Releasing it the moment its last
/// parser finished meant each message of a transcript prepared one after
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
    shared: std::sync::Weak<parsing::SyntaxSet>,
    warmed: std::collections::HashSet<String>,
    /// The cache's own hold, which keeps the grammar loaded between parsers.
    kept: Option<Arc<parsing::SyntaxSet>>,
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
            let syntaxes = Arc::new(two_face::syntax::extra_no_newlines());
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

    /// Hold `syntaxes` for the linger period from now, which a lease taken
    /// or returned extends.
    fn keep(self: &Arc<Self>, current: &mut Retained, syntaxes: &Arc<parsing::SyntaxSet>) {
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

/// A parser's share of the grammar. Returning it counts as use, so the
/// grammar lingers from when the last parser finished, however long it ran.
pub struct SyntaxLease(Arc<parsing::SyntaxSet>, Arc<SyntaxCache>);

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
        &self.0
    }
}

/// The syntect palette the `theme` setting selects for a light or dark
/// application, from the same bundled set iced's highlighter loads.
pub(crate) fn syntect_theme(
    theme: crate::settings::EditorSyntaxTheme,
    dark: bool,
) -> &'static highlighting::Theme {
    static THEMES: LazyLock<highlighting::ThemeSet> =
        LazyLock::new(highlighting::ThemeSet::load_defaults);
    &THEMES.themes[syntect_theme_name(theme, dark)]
}

fn syntax_cache() -> &'static Arc<SyntaxCache> {
    static CACHE: LazyLock<Arc<SyntaxCache>> = LazyLock::new(|| Arc::new(SyntaxCache::new(LINGER)));
    &CACHE
}

pub fn syntax_lease() -> SyntaxLease {
    syntax_cache().acquire()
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
    highlighters: [highlighting::Highlighter<'static>; 2],
    styles: HashMap<Vec<parsing::Scope>, [highlighting::StyleModifier; 2]>,
}

impl HighlightParser {
    fn new(token: &str, theme: crate::settings::EditorSyntaxTheme) -> Self {
        Self::with_syntaxes(token, theme, syntax_lease())
    }

    fn with_syntaxes(
        token: &str,
        theme: crate::settings::EditorSyntaxTheme,
        syntaxes: SyntaxLease,
    ) -> Self {
        let syntax = syntax_for(syntaxes.syntaxes(), token);
        let parser = parsing::ParseState::new(syntax);
        Self {
            syntaxes,
            parser,
            stack: parsing::ScopeStack::new(),
            highlighters: [false, true]
                .map(|dark| highlighting::Highlighter::new(syntect_theme(theme, dark))),
            styles: HashMap::new(),
        }
    }

    fn line(
        &mut self,
        line: &str,
        cancellation: &CancellationToken,
    ) -> Result<[Vec<SyntaxSpan>; 2], Cancelled> {
        check_cancelled(cancellation)?;
        let line = line
            .strip_suffix("\r\n")
            .or_else(|| line.strip_suffix('\n'))
            .unwrap_or(line);
        let ops = self
            .parser
            .parse_line(line, &self.syntaxes.0)
            .unwrap_or_default();
        check_cancelled(cancellation)?;
        let mut spans: [Vec<SyntaxSpan>; 2] = Default::default();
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
                // Theme selector matching allocates and sorts; identical lexical
                // scopes recur throughout a file, so resolve each stack once.
                let resolved =
                    self.styles
                        .get(self.stack.scopes.as_slice())
                        .copied()
                        .unwrap_or_else(|| {
                            let resolved = self.highlighters.each_ref().map(|highlighter| {
                                highlighter.style_mod_for_stack(&self.stack.scopes)
                            });
                            if self.styles.len() < 4096 {
                                self.styles.insert(self.stack.scopes.clone(), resolved);
                            }
                            resolved
                        });
                for (palette, style) in resolved.into_iter().enumerate() {
                    let color = style.foreground.map(|color| {
                        let color = cosmic::iced::Color::from_rgba8(
                            color.r,
                            color.g,
                            color.b,
                            color.a as f32 / 255.0,
                        );
                        [
                            color.r.to_bits(),
                            color.g.to_bits(),
                            color.b.to_bits(),
                            color.a.to_bits(),
                        ]
                    });
                    let font = style.font_style.and_then(|style| {
                        use cosmic::iced::{Font, font};
                        let bold = style.contains(highlighting::FontStyle::BOLD);
                        let italic = style.contains(highlighting::FontStyle::ITALIC);
                        (bold || italic).then_some(Font {
                            weight: if bold {
                                font::Weight::Bold
                            } else {
                                font::Weight::Normal
                            },
                            style: if italic {
                                font::Style::Italic
                            } else {
                                font::Style::Normal
                            },
                            ..Font::MONOSPACE
                        })
                    });
                    spans[palette].push(SyntaxSpan {
                        range: start..end,
                        color,
                        font,
                    });
                }
            }
            if let Some(op) = op {
                let _ = self.stack.apply(op);
            }
            start = end;
        }

        Ok(spans)
    }
}

#[cfg(any(test, feature = "test-support"))]
fn highlight_lines(
    text: &str,
    token: &str,
    theme: crate::settings::EditorSyntaxTheme,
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
    theme: crate::settings::EditorSyntaxTheme,
    cancellation: &CancellationToken,
) -> Result<DiffSyntax, Cancelled> {
    check_cancelled(cancellation)?;
    let settings = highlighter_settings(path, theme, false);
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
    let mut prefix_state = None;
    let mut suffix_state = None;
    let mut suffix_next_state = None;
    let mut old: SyntaxLines = Default::default();
    for index in 0..=old_lines.len() {
        if index == prefix {
            prefix_state = Some((parser.parser.clone(), parser.stack.clone()));
        }
        if index == old_lines.len() - suffix {
            suffix_state = Some((parser.parser.clone(), parser.stack.clone()));
        }
        if suffix > 0 && index == old_lines.len() - suffix + 1 {
            suffix_next_state = Some((parser.parser.clone(), parser.stack.clone()));
        }
        if let Some(line) = old_lines.get(index) {
            for (lines, spans) in old.iter_mut().zip(parser.line(line, cancellation)?) {
                lines.push(spans);
            }
        }
    }
    if before == after {
        let old = Arc::new(old);
        return Ok(DiffSyntax {
            new: Arc::clone(&old),
            old,
            theme,
        });
    }
    (parser.parser, parser.stack) = prefix_state.expect("prefix is inside the old side");
    let mut new: SyntaxLines = std::array::from_fn(|palette| old[palette][..prefix].to_vec());
    for line in &new_lines[prefix..new_lines.len() - suffix] {
        for (lines, spans) in new.iter_mut().zip(parser.line(line, cancellation)?) {
            lines.push(spans);
        }
    }
    let (suffix_parser, suffix_stack) = suffix_state.expect("suffix is inside the old side");
    let mut reused_suffix = suffix;
    let mut can_reuse = parser.parser == suffix_parser && parser.stack == suffix_stack;
    if !can_reuse && suffix > 0 {
        // Inserting a header changes first-line state. One matching suffix
        // line can establish convergence without reparsing the whole file.
        for (lines, spans) in new
            .iter_mut()
            .zip(parser.line(new_lines[new_lines.len() - suffix], cancellation)?)
        {
            lines.push(spans);
        }
        reused_suffix -= 1;
        let (next_parser, next_stack) =
            suffix_next_state.expect("nonempty suffix has an end state");
        can_reuse = parser.parser == next_parser && parser.stack == next_stack;
    }
    if can_reuse {
        for (new, old) in new.iter_mut().zip(&old) {
            for spans in &old[old.len() - reused_suffix..] {
                check_cancelled(cancellation)?;
                new.push(spans.clone());
            }
        }
    } else {
        for line in &new_lines[new_lines.len() - reused_suffix..] {
            for (lines, spans) in new.iter_mut().zip(parser.line(line, cancellation)?) {
                lines.push(spans);
            }
        }
    }
    Ok(DiffSyntax {
        old: Arc::new(old),
        new: Arc::new(new),
        theme,
    })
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

/// Builds a highlighted comparison against an exact in-memory document.
///
/// Uses the same rows, syntax, and native metrics as repository comparisons,
/// without invoking Git. `None` means cancellation; no partial model is exposed.
/// Pass an existing `Arc<str>` to retain the baseline without copying its bytes.
/// Widths are measured in `font`'s family, which the surface renders with.
pub fn build_document_diff(
    before: impl Into<Arc<str>>,
    after: &str,
    path: &Path,
    theme: crate::settings::EditorSyntaxTheme,
    font: cosmic::iced::Font,
    cancellation: &CancellationToken,
) -> Option<DiffModel> {
    check_cancelled(cancellation).ok()?;
    let before = before.into();
    let mut model = build_diff_rows(&before, after, cancellation).ok()?;
    model.syntax = highlight_comparison(&before, after, path, theme, cancellation).ok()?;
    measure_diff(&mut model, font, cancellation).ok()?;
    check_cancelled(cancellation).ok()?;
    Some(model)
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
            let start = span.range.start.min(text.len());
            let end = span.range.end.min(text.len());
            if cursor < start {
                append(cursor..start, font);
            }
            let styled = span.font.map_or(font, |styled| cosmic::iced::Font {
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

    fn width(&self, words: &mut HashMap<ShapeKey<'a>, f32>) -> f32 {
        if !self.text.is_ascii() || self.text.bytes().any(|byte| byte.is_ascii_control()) {
            return self.native_width();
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
                let width = key.native_width();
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

    fn native_width(&self) -> f32 {
        use cosmic::iced::Font;
        if self.fonts.len() <= 1 {
            return plain_line_width(
                self.text,
                self.fonts
                    .first()
                    .map_or(Font::MONOSPACE, |(_, font)| *font),
            );
        }
        let spans: Vec<_> = self
            .fonts
            .iter()
            .map(|(range, font)| {
                cosmic::iced::widget::text::Span::new(&self.text[range.clone()]).font(*font)
            })
            .collect();
        shaped_spans_width(&spans)
    }
}

/// Native widths of many lines at [`DIFF_FONT_SIZE`], sharing the shaping of
/// every repeated line and word.
///
/// Worker-local and bounded, borrowing the text it measures: no retained
/// native paragraphs or copies of source text, and no cache shared between
/// documents.
#[derive(Default)]
pub struct LineMeasurer<'a> {
    measured: HashMap<ShapeKey<'a>, f32>,
    words: HashMap<ShapeKey<'a>, f32>,
}

impl<'a> LineMeasurer<'a> {
    /// The width `text` draws at under `syntax`, every span in `font`'s
    /// family.
    pub fn width(&mut self, text: &'a str, syntax: &[SyntaxSpan], font: cosmic::iced::Font) -> f32 {
        let key = ShapeKey::new(text, syntax, font);
        if let Some(width) = self.measured.get(&key) {
            return *width;
        }
        let width = key.width(&mut self.words);
        if self.measured.len() < 32768 {
            self.measured.insert(key, width);
        }
        width
    }
}

fn plain_line_width(line: &str, font: cosmic::iced::Font) -> f32 {
    use cosmic::iced::{
        Pixels, Size,
        advanced::text::{self, Paragraph as _},
    };
    let paragraph = <cosmic::Renderer as text::Renderer>::Paragraph::with_text(text::Text {
        content: line,
        bounds: Size::new(f32::INFINITY, f32::INFINITY),
        size: Pixels(DIFF_FONT_SIZE),
        line_height: text::LineHeight::Absolute(Pixels(DIFF_LINE_HEIGHT)),
        font,
        align_x: text::Alignment::Left,
        align_y: cosmic::iced::alignment::Vertical::Top,
        shaping: text::Shaping::Advanced,
        wrapping: text::Wrapping::None,
        ellipsize: text::Ellipsize::None,
    });
    paragraph.min_bounds().width
}

fn measure_diff(
    model: &mut DiffModel,
    font: cosmic::iced::Font,
    cancellation: &CancellationToken,
) -> Result<(), Cancelled> {
    let palettes = if model
        .syntax
        .old
        .iter()
        .chain(model.syntax.new.iter())
        .all(Vec::is_empty)
    {
        1
    } else {
        2
    };
    let mut widths = [0.0_f32; 2];
    let mut measurer = LineMeasurer::default();
    for row in &model.split_rows {
        for (old, line, text) in [
            (true, row.old_line, row.old_text.as_deref()),
            (false, row.new_line, row.new_text.as_deref()),
        ] {
            if let Some(text) = text {
                for (palette, width) in widths.iter_mut().enumerate().take(palettes) {
                    check_cancelled(cancellation)?;
                    let syntax = model.syntax.line(old, line, palette == 1);
                    let shaped = measurer.width(text, syntax, font);
                    check_cancelled(cancellation)?;
                    *width = width.max(shaped);
                }
            }
        }
    }
    if palettes == 1 {
        widths[1] = widths[0];
    }
    model.max_line_width = widths.map(|width| width.ceil() as u32);
    Ok(())
}
impl DiffModel {
    pub fn is_empty(&self) -> bool {
        self.additions == 0 && self.deletions == 0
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
        fn row(lines: &[Option<u32>], line: u32) -> Option<usize> {
            if lines.is_empty() {
                return None;
            }
            let Some(at) = lines
                .iter()
                .position(|new| new.is_some_and(|new| new >= line))
            else {
                return Some(if lines.iter().any(Option::is_some) {
                    lines.len() - 1
                } else {
                    0
                });
            };
            let deleted = lines[..at].iter().rev().take_while(|new| new.is_none());
            Some(at - deleted.count())
        }
        let lines: Vec<Option<u32>> = match mode {
            DiffMode::Inline => self.inline_rows.iter().map(|row| row.new_line).collect(),
            DiffMode::Split => self.split_rows.iter().map(|row| row.new_line).collect(),
        };
        row(&lines, line)
    }

    /// The syntax theme this model's spans were coloured with, so a cached
    /// model can be rebuilt when the user changes the setting.
    #[must_use]
    pub fn syntax_theme(&self) -> crate::settings::EditorSyntaxTheme {
        self.syntax.theme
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
        model: DiffModel,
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
        theme: crate::settings::EditorSyntaxTheme,
        font: cosmic::iced::Font,
        cancellation: &CancellationToken,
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
                if !old.is_diffable() || !new.is_diffable() {
                    return Self::NoText(DiffContent::Comparison {
                        old,
                        new,
                        old_label,
                        new_label,
                    });
                }
                let mut model = match build_document_diff(
                    old.text().unwrap_or_default(),
                    new.text().unwrap_or_default(),
                    path,
                    theme,
                    font,
                    cancellation,
                ) {
                    Some(model) => model,
                    None => return Self::Error("repository operation cancelled".into()),
                };
                model.absent = [
                    matches!(old, crate::repository::DiffSide::Absent),
                    matches!(new, crate::repository::DiffSide::Absent),
                ];
                Self::Text {
                    model,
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
    theme: crate::settings::EditorSyntaxTheme,
    font: cosmic::iced::Font,
    cancellation: &CancellationToken,
) -> RenderedDiff {
    load_repository_diff_with(
        &RepositoryService::system("git"),
        worktree,
        relative_path,
        basis,
        previous_path,
        theme,
        font,
        cancellation,
    )
}

/// [`load_repository_diff`] read by `git`, such as a device's.
#[allow(clippy::too_many_arguments)]
pub fn load_repository_diff_with(
    git: &dyn crate::repository::PullRequestGit,
    worktree: &Path,
    relative_path: &Path,
    basis: &DiffBasis,
    previous_path: Option<&Path>,
    theme: crate::settings::EditorSyntaxTheme,
    font: cosmic::iced::Font,
    cancellation: &CancellationToken,
) -> RenderedDiff {
    let request = match diff_request(worktree, relative_path, basis, previous_path) {
        Ok(request) => request,
        Err(error) => return RenderedDiff::Error(error),
    };
    match git.diff(&request, cancellation) {
        Ok(content) => {
            RenderedDiff::from_content(content, relative_path, theme, font, cancellation)
        }
        Err(error) => RenderedDiff::Error(error.to_string()),
    }
}

/// The request for one path's comparison. `RepoPath` *is* the path
/// validation: it rejects an absolute path, `.`, `..`, an empty component
/// and an interior NUL, which is what makes the pathspec safe to hand to Git.
pub(crate) fn diff_request(
    worktree: &Path,
    relative_path: &Path,
    basis: &DiffBasis,
    previous_path: Option<&Path>,
) -> Result<DiffRequest, String> {
    Ok(DiffRequest {
        worktree: worktree.to_path_buf(),
        basis: basis.clone(),
        path: RepoPath::parse(relative_path).map_err(|error| error.to_string())?,
        old_path: previous_path
            .map(RepoPath::parse)
            .transpose()
            .map_err(|error| error.to_string())?,
    })
}

pub fn build_diff(before: &str, after: &str) -> DiffModel {
    let cancellation = CancellationToken::new();
    let before = Arc::from(before);
    let mut model =
        build_diff_rows(&before, after, &cancellation).expect("local token is not cancelled");
    measure_diff(&mut model, cosmic::iced::Font::MONOSPACE, &cancellation)
        .expect("local token is not cancelled");
    model
}

fn build_diff_rows(
    before: &Arc<str>,
    after: &str,
    cancellation: &CancellationToken,
) -> Result<DiffModel, Cancelled> {
    check_cancelled(cancellation)?;
    if before.as_ref() == after {
        // Keep every context row, but skip interning and line diffing entirely.
        // Display lines borrow the source; output rows are the only text copies.
        let lines = before
            .split_inclusive('\n')
            .map(|line| {
                check_cancelled(cancellation)?;
                Ok(display_line(line))
            })
            .collect::<Result<Vec<_>, Cancelled>>()?;
        let mut model = DiffModel {
            line_counts: [lines.len(); 2],
            before: Arc::clone(before),
            after: Arc::clone(before),
            hunks: Vec::new(),
            absent: [false; 2],
            inline_rows: Vec::with_capacity(lines.len()),
            split_rows: Vec::with_capacity(lines.len()),
            inline_change_starts: Vec::new(),
            split_change_starts: Vec::new(),
            unchanged: Default::default(),
            additions: 0,
            deletions: 0,
            max_line_width: [0; 2],
            syntax: DiffSyntax::default(),
        };
        let mut old_cursor = 0;
        let mut new_cursor = 0;
        append_context(
            &lines,
            &lines,
            &mut old_cursor,
            lines.len(),
            &mut new_cursor,
            lines.len(),
            &mut model.inline_rows,
            &mut model.split_rows,
            &mut model.unchanged,
            cancellation,
        )?;
        check_cancelled(cancellation)?;
        return Ok(model);
    }
    let input = InternedInput::new(before.as_ref(), after);
    check_cancelled(cancellation)?;
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    check_cancelled(cancellation)?;
    diff.postprocess_lines(&input);
    check_cancelled(cancellation)?;

    let before_lines = input
        .before
        .iter()
        .map(|token| {
            check_cancelled(cancellation)?;
            Ok(display_line(input.interner[*token]))
        })
        .collect::<Result<Vec<_>, Cancelled>>()?;
    let after_lines = input
        .after
        .iter()
        .map(|token| {
            check_cancelled(cancellation)?;
            Ok(display_line(input.interner[*token]))
        })
        .collect::<Result<Vec<_>, Cancelled>>()?;
    let mut inline_rows = Vec::new();
    let mut split_rows = Vec::new();
    let mut inline_change_starts = Vec::new();
    let mut split_change_starts = Vec::new();
    let mut unchanged = <[Vec<Range<usize>>; 2]>::default();
    let mut old_cursor = 0usize;
    let mut new_cursor = 0usize;
    let mut before_endings = HashMap::<&str, u8>::new();
    let mut after_endings = HashMap::<&str, u8>::new();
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
            &before_lines,
            &after_lines,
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
            let ending_changed = line.ending_differs(&after_endings);
            inline_rows.push(InlineDiffRow {
                old_line: Some((old_start + offset + 1) as u32),
                new_line: None,
                text: if ending_changed {
                    line.changed_text()
                } else {
                    line.text.to_owned()
                },
                kind: DiffRowKind::Deletion,
                changed: Vec::new(),
            });
        }
        for (offset, line) in after_lines[new_start..new_end].iter().enumerate() {
            check_cancelled(cancellation)?;
            let ending_changed = line.ending_differs(&before_endings);
            inline_rows.push(InlineDiffRow {
                old_line: None,
                new_line: Some((new_start + offset + 1) as u32),
                text: if ending_changed {
                    line.changed_text()
                } else {
                    line.text.to_owned()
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
            let old_str = old_display.as_deref().unwrap_or("");
            let new_str = new_display.as_deref().unwrap_or("");
            let (old_changed, new_changed) = if similar {
                intraline_changes(old_str, new_str, &mut intraline_budget)
            } else {
                // Adjacency is not evidence of a corresponding edited line.
                (whole_line_change(old_str), whole_line_change(new_str))
            };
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
        &before_lines,
        &after_lines,
        &mut old_cursor,
        before_lines.len(),
        &mut new_cursor,
        after_lines.len(),
        &mut inline_rows,
        &mut split_rows,
        &mut unchanged,
        cancellation,
    )?;

    Ok(DiffModel {
        line_counts: [before_lines.len(), after_lines.len()],
        before: Arc::clone(before),
        after: Arc::from(after),
        hunks,
        absent: [false; 2],
        inline_rows,
        split_rows,
        inline_change_starts,
        split_change_starts,
        unchanged,
        additions: diff.count_additions(),
        deletions: diff.count_removals(),
        max_line_width: [0; 2],
        syntax: DiffSyntax::default(),
    })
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
            .is_some_and(|span| span.range.end <= cursor)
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
            .min(style.map_or(text.len(), |span| next_boundary(&span.range)))
            .min(text.len());
        let mut span = Span::new(&text[cursor..end]);
        if change.is_some_and(|range| range.contains(&cursor)) {
            span = span.background(background);
        }
        if let Some(style) = style.filter(|span| span.range.contains(&cursor)) {
            if let Some(color) = style.color {
                span = span.color(cosmic::iced::Color::from_rgba(
                    f32::from_bits(color[0]),
                    f32::from_bits(color[1]),
                    f32::from_bits(color[2]),
                    f32::from_bits(color[3]),
                ));
            }
            if let Some(font) = style.font {
                span = span.font(font);
            }
        }
        spans.push(span);
        cursor = end;
    }
    spans
}

/// How far toward its hue a version's row is tinted: as far as
/// `design::diff_added_color` tints a change's.
const VERSION_TONE: f32 = 0.22;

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
        let tone = |hue| crate::design::mix(crate::design::base(theme), hue, VERSION_TONE);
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
/// as far as it takes to reach a 4.5:1 contrast.
pub(crate) fn readable_diff_color(
    foreground: cosmic::iced::Color,
    background: cosmic::iced::Color,
) -> cosmic::iced::Color {
    use cosmic::iced::Color;
    let foreground = color_over(foreground, background);
    if foreground.relative_contrast(background) >= 4.5 {
        return foreground;
    }
    let target = if Color::BLACK.relative_contrast(background)
        >= Color::WHITE.relative_contrast(background)
    {
        Color::BLACK
    } else {
        Color::WHITE
    };
    // Correct only as much luminance as necessary. Replacing a syntax color
    // outright with black/white erased the distinction between token kinds.
    let mix = |amount: f32| {
        Color::from_rgb(
            foreground.r + (target.r - foreground.r) * amount,
            foreground.g + (target.g - foreground.g) * amount,
            foreground.b + (target.b - foreground.b) * amount,
        )
    };
    let (mut low, mut high) = (0.0, 1.0);
    for _ in 0..12 {
        let mid = (low + high) * 0.5;
        if mix(mid).relative_contrast(background) >= 4.5 {
            high = mid;
        } else {
            low = mid;
        }
    }
    mix(high)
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
    color.a = crate::design::DIFF_GUTTER_ALPHA;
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

/// Find corresponding changed lines without using indentation or punctuation
/// as evidence. A bounded weighted sequence alignment keeps matches monotonic,
/// allowing leading insertions/deletions without shifting every intraline pair.
/// Oversized or exhausted hunks conservatively remain whole-line changes.
pub fn replacement_matches(
    before: &[DisplayLine<'_>],
    after: &[DisplayLine<'_>],
    budget: &mut usize,
    cancellation: &CancellationToken,
) -> Result<Vec<(usize, usize)>, Cancelled> {
    let columns = after.len() + 1;
    let cells = (before.len() + 1).checked_mul(columns);
    if before.is_empty() || after.is_empty() || cells.is_none_or(|cells| cells > 16_384) {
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
    let cells = cells.expect("bounded matrix");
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
    before: &[DisplayLine<'_>],
    after: &[DisplayLine<'_>],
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
        let text = before[*old_cursor].text.to_owned();
        inline.push(InlineDiffRow {
            old_line: Some(old_line as u32),
            new_line: Some(new_line as u32),
            text: text.clone(),
            kind: DiffRowKind::Context,
            changed: Vec::new(),
        });
        split.push(SplitDiffRow {
            old_line: Some(old_line as u32),
            new_line: Some(new_line as u32),
            old_text: Some(text),
            new_text: Some(after[*new_cursor].text.to_owned()),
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

    fn changed_text(&self) -> String {
        let ending = match self.ending {
            LineEnding::Lf => "[LF]",
            LineEnding::CrLf => "[CRLF]",
            LineEnding::None => "[no newline]",
        };
        format!("{} {ending}", self.text)
    }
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
mod tests {
    use std::{fs, path::PathBuf, process::Command};

    use tempfile::tempdir;

    use super::*;
    use crate::repository::{DiffSide, Oid, ValidatedRefName};

    /// Comparisons whose hunks a patch has to carry exactly: several far
    /// apart, two within each other's context, CRLF, a final line gaining
    /// or losing its newline, a line ending changing alone, and an empty
    /// file that exists.
    const HUNK_CASES: &[(&str, &str, &str)] = &[
        (
            "separate",
            "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\n17\n18\n",
            "1\ntwo\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\n17\n18\neighteen and on\n",
        ),
        (
            "adjacent",
            "a\nb\nc\nd\ne\nf\ng\nh\n",
            "a\nb\nC\nd\nE\nf\ng\nh\n",
        ),
        (
            "crlf",
            "one\r\ntwo\r\nthree\r\nfour\r\nfive\r\nsix\r\nseven\r\neight\r\n",
            "one\r\n2\r\nthree\r\nfour\r\nfive\r\nsix\r\n7\r\neight\r\n",
        ),
        ("loses newline", "a\nb\nc\n", "a\nb\nc"),
        ("gains newline", "a\nb\nc", "a\nb\nc\nd\n"),
        ("neither newline", "a\nb\nc", "a\nB\nc"),
        ("ending only", "a\r\nb\nc\n", "a\nb\nc\n"),
        ("filled", "", "x\ny\n"),
        ("emptied", "x\ny\n", ""),
    ];

    fn git_output(root: &Path, arguments: &[&str]) -> Vec<u8> {
        let output = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["-c", "core.autocrlf=false", "-c", "core.fsmonitor=false"])
            .args(arguments)
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {arguments:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    /// A repository whose index holds `staged` as `f.txt`.
    fn indexed(staged: &str) -> tempfile::TempDir {
        let directory = tempdir().unwrap();
        git_output(directory.path(), &["init", "-q"]);
        fs::write(directory.path().join("f.txt"), staged).unwrap();
        git_output(directory.path(), &["add", "f.txt"]);
        directory
    }

    fn index_text(root: &Path) -> String {
        String::from_utf8(git_output(root, &["show", ":f.txt"])).unwrap()
    }

    /// Applies hunk `index` of `model` to the index through the service,
    /// as staging (`target` Before, the index) or unstaging (After) does.
    fn apply_hunk(root: &Path, model: &DiffModel, index: usize, target: PatchTarget) {
        let staging = target == PatchTarget::Before;
        let request = crate::repository::IndexPatchRequest {
            worktree: root.to_path_buf(),
            path: RepoPath::parse("f.txt").unwrap(),
            index: if staging { &model.before } else { &model.after }.to_string(),
            hunks: model.hunk_patch(index, target).unwrap(),
            worktree_text: staging.then(|| model.after.to_string()),
        };
        let outcome = cagents_source_control::Index::new(&RepositoryService::system("git"))
            .apply_index_patch(&request, &CancellationToken::new())
            .unwrap();
        assert!(
            matches!(outcome, crate::repository::MutationOutcome::Applied { .. }),
            "{outcome:?} for\n{}",
            request.hunks
        );
    }

    /// `text` with the lines `own` replaced by `other`'s lines `theirs`.
    fn spliced(text: &str, own: &Range<u32>, other: &str, theirs: &Range<u32>) -> String {
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        let replacement = other
            .split_inclusive('\n')
            .skip(theirs.start as usize)
            .take(theirs.len());
        lines[..own.start as usize]
            .iter()
            .copied()
            .chain(replacement)
            .chain(lines[own.end as usize..].iter().copied())
            .collect()
    }

    /// Staging one hunk moves exactly that hunk into the index, whichever
    /// it is, and staging them one at a time arrives at the working text.
    #[test]
    fn staging_one_hunk_moves_only_that_hunk_into_the_index() {
        for (name, before, after) in HUNK_CASES {
            let model = build_diff(before, after);
            assert!(!model.hunks.is_empty(), "{name}");
            for (index, hunk) in model.hunks.iter().enumerate() {
                let repository = indexed(before);
                apply_hunk(repository.path(), &model, index, PatchTarget::Before);
                assert_eq!(
                    index_text(repository.path()),
                    spliced(before, &hunk.before, after, &hunk.after),
                    "{name} hunk {index}"
                );
            }
            let repository = indexed(before);
            loop {
                let staged = index_text(repository.path());
                let remaining = build_diff(&staged, after);
                if remaining.hunks.is_empty() {
                    break;
                }
                apply_hunk(repository.path(), &remaining, 0, PatchTarget::Before);
            }
            assert_eq!(index_text(repository.path()), *after, "{name}");
        }
    }

    /// Unstaging checks the patch against the index, the new side, so a
    /// staged hunk next to another comes out alone.
    #[test]
    fn unstaging_one_hunk_gives_the_index_back_only_that_hunk() {
        for (name, before, after) in HUNK_CASES {
            let model = build_diff(before, after);
            for (index, hunk) in model.hunks.iter().enumerate() {
                let repository = indexed(after);
                apply_hunk(repository.path(), &model, index, PatchTarget::After);
                assert_eq!(
                    index_text(repository.path()),
                    spliced(after, &hunk.after, before, &hunk.before),
                    "{name} hunk {index}"
                );
            }
        }
    }

    #[test]
    fn a_reversal_gives_one_hunk_back_its_old_lines() {
        for (name, before, after) in HUNK_CASES {
            let model = build_diff(before, after);
            for (index, hunk) in model.hunks.iter().enumerate() {
                let (span, restored) = model.hunk_reversal(index).unwrap();
                let mut reverted = after.to_string();
                reverted.replace_range(span, restored);
                assert_eq!(
                    reverted,
                    spliced(after, &hunk.after, before, &hunk.before),
                    "{name} hunk {index}"
                );
            }
        }
        assert!(build_diff("a\n", "b\n").hunk_reversal(1).is_none());
    }

    #[test]
    fn a_patch_marks_the_final_line_without_a_newline() {
        let model = build_diff("a\nb\nc\n", "a\nb\nc");
        assert_eq!(
            model.hunk_patch(0, PatchTarget::Before).unwrap(),
            "@@ -1,3 +1,3 @@\n a\n b\n-c\n+c\n\\ No newline at end of file\n"
        );
        assert_eq!(
            build_diff("", "x\n")
                .hunk_patch(0, PatchTarget::Before)
                .unwrap(),
            "@@ -0,0 +1,1 @@\n+x\n"
        );
    }

    /// The default syntax theme, spelled once for the call sites that only
    /// need *a* theme rather than a particular one.
    const AUTO: crate::settings::EditorSyntaxTheme = crate::settings::EditorSyntaxTheme::Auto;
    const MONO: cosmic::iced::Font = cosmic::iced::Font::MONOSPACE;

    #[test]
    fn syntax_job_shares_892_real_parsers_and_releases_grammar_after_last_owner() {
        let cache = Arc::new(SyntaxCache::new(std::time::Duration::ZERO));
        let job = cache.acquire();
        let grammar = Arc::downgrade(&job.0);
        let source = "let answer = values.iter().map(|value| value + 1);\n";
        let mut expected = None;
        for _ in 0..892 {
            let lease = cache.acquire();
            assert!(Arc::ptr_eq(&job.0, &lease.0));
            let mut parser = HighlightParser::with_syntaxes("rust", AUTO, lease);
            let spans = parser.line(source, &CancellationToken::new()).unwrap();
            assert!(!spans[0].is_empty());
            if let Some(expected) = &expected {
                assert_eq!(&spans, expected);
            } else {
                expected = Some(spans);
            }
        }
        assert_eq!(cache.loads.load(std::sync::atomic::Ordering::Relaxed), 1);
        let mut streaming = HighlightParser::with_syntaxes("rust", AUTO, cache.acquire());
        streaming
            .line("/* open\n", &CancellationToken::new())
            .unwrap();
        drop(job);
        assert!(
            grammar.upgrade().is_some(),
            "live streaming parser owns its grammar"
        );
        streaming
            .line("still comment */ let x = 1;\n", &CancellationToken::new())
            .unwrap();
        drop(streaming);
        assert!(
            grammar.upgrade().is_none(),
            "no process strong owner remains"
        );
        let next_job = cache.acquire();
        assert_eq!(cache.loads.load(std::sync::atomic::Ordering::Relaxed), 2);
        assert!(next_job.0.find_syntax_by_token("rust").is_some());
    }

    #[test]
    fn concurrent_syntax_leases_share_one_actual_grammar_until_all_parsers_finish() {
        let cache = Arc::new(SyntaxCache::new(std::time::Duration::ZERO));
        let (sender, receiver) = std::sync::mpsc::channel();
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let cache = cache.clone();
                let sender = sender.clone();
                std::thread::spawn(move || {
                    let mut parser = HighlightParser::with_syntaxes("rust", AUTO, cache.acquire());
                    let spans = parser
                        .line("fn main() {}\n", &CancellationToken::new())
                        .unwrap();
                    assert!(!spans[0].is_empty());
                    sender.send(parser).unwrap();
                })
            })
            .collect();
        drop(sender);
        let mut parsers = Vec::new();
        for _ in 0..4 {
            parsers.push(
                receiver
                    .recv_timeout(std::time::Duration::from_secs(30))
                    .unwrap(),
            );
        }
        for thread in threads {
            thread.join().unwrap();
        }
        let grammar = Arc::downgrade(&parsers[0].syntaxes.0);
        assert!(
            parsers
                .iter()
                .all(|parser| Arc::ptr_eq(&parsers[0].syntaxes.0, &parser.syntaxes.0))
        );
        assert_eq!(cache.loads.load(std::sync::atomic::Ordering::Relaxed), 1);
        while parsers.len() > 1 {
            parsers.pop();
        }
        assert!(grammar.upgrade().is_some());
        parsers.clear();
        assert!(grammar.upgrade().is_none());
    }

    #[test]
    fn messages_prepared_one_after_another_share_one_grammar_until_it_idles() {
        let linger = std::time::Duration::from_millis(500);
        let cache = Arc::new(SyntaxCache::new(linger));
        let loads = || cache.loads.load(std::sync::atomic::Ordering::Relaxed);
        let parse = |line: &str| {
            let mut parser = HighlightParser::with_syntaxes("rust", AUTO, cache.acquire());
            parser.line(line, &CancellationToken::new()).unwrap();
            parser
        };
        let grammar = Arc::downgrade(&parse("fn first() {}\n").syntaxes.0);
        // The first message's parser has finished; the next one, moments
        // later, finds the same compiled grammar.
        let parser = parse("fn second() {}\n");
        assert!(Arc::ptr_eq(&parser.syntaxes.0, &grammar.upgrade().unwrap()));
        // A parser that runs longer than the linger keeps it lingering from
        // when it finishes, not from when it started.
        std::thread::sleep(linger * 2);
        drop(parser);
        let parser = parse("fn third() {}\n");
        assert!(Arc::ptr_eq(&parser.syntaxes.0, &grammar.upgrade().unwrap()));
        drop(parser);
        assert_eq!(loads(), 1);
        // Unused for longer than it lingers, it goes.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while grammar.upgrade().is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "an idle grammar is released"
            );
            std::thread::sleep(linger / 4);
        }
        assert!(!cache.retained().releasing);
        let _next = cache.acquire();
        assert_eq!(loads(), 2);
    }

    /// What keeping the grammar costs the process, and whether letting it go
    /// gives that back: resident memory before a load, while kept after
    /// highlighting a few languages, and once the linger has passed.
    // Reads glibc's resident set from `/proc` and trims glibc's heap.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "measurement; run with --ignored --nocapture"]
    fn what_a_kept_grammar_costs_the_process() {
        fn resident_mib() -> f64 {
            let statm = std::fs::read_to_string("/proc/self/statm").unwrap();
            let pages: f64 = statm.split_whitespace().nth(1).unwrap().parse().unwrap();
            pages * 4096.0 / (1024.0 * 1024.0)
        }
        let linger = std::time::Duration::from_millis(300);
        let cache = Arc::new(SyntaxCache::new(linger));
        let before = resident_mib();
        let grammar = {
            let lease = cache.acquire();
            let grammar = Arc::downgrade(&lease.0);
            drop(lease);
            for (language, line) in [
                ("rust", "fn main() { let x = vec![1, 2, 3]; }\n"),
                ("python", "def main():\n"),
                ("ts", "const x: number = 1;\n"),
                ("sh", "for f in *; do echo \"$f\"; done\n"),
            ] {
                let mut parser = HighlightParser::with_syntaxes(language, AUTO, cache.acquire());
                parser.line(line, &CancellationToken::new()).unwrap();
            }
            grammar
        };
        let kept = resident_mib();
        while grammar.upgrade().is_some() || cache.retained().releasing {
            std::thread::sleep(linger / 4);
        }
        let released = resident_mib();
        let clock = std::time::Instant::now();
        // SAFETY: malloc_trim only returns free heap pages to the system.
        unsafe { libc::malloc_trim(0) };
        let trim = clock.elapsed();
        let trimmed = resident_mib();
        println!(
            "resident {before:.1} MiB before, {kept:.1} MiB kept, {released:.1} MiB released, \
             {trimmed:.1} MiB after a {:.1} ms malloc_trim",
            trim.as_secs_f64() * 1e3
        );
    }

    #[test]
    fn cancelled_and_unwound_syntax_jobs_release_their_actual_grammar() {
        let cache = Arc::new(SyntaxCache::new(std::time::Duration::ZERO));
        let job = cache.acquire();
        let grammar = Arc::downgrade(&job.0);
        let mut parser = HighlightParser::with_syntaxes("rust", AUTO, cache.acquire());
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        assert!(parser.line("fn cancelled() {}\n", &cancellation).is_err());
        drop(parser);
        drop(job);
        assert!(grammar.upgrade().is_none());

        let job = cache.acquire();
        let grammar = Arc::downgrade(&job.0);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut parser = HighlightParser::with_syntaxes("rust", AUTO, job);
            parser
                .line("fn actual() {}\n", &CancellationToken::new())
                .unwrap();
            panic!("fixture job unwind after actual grammar work");
        }));
        assert!(result.is_err());
        assert!(grammar.upgrade().is_none());
    }

    /// The diff surface and the editable buffer must agree for *every* theme
    /// the setting offers, not only the default: they are two independent
    /// highlighters over the same grammar, so the same file would otherwise
    /// show different colours depending on which tab it is open in.
    #[test]
    fn shared_parser_matches_editor_highlighting_across_multiline_and_unicode() {
        for (path, source) in [
            (
                "sample.rs",
                "/* outer\n/* nested */ still comment\n*/\nlet café = \"a\\\"b\";\r\n/// docs\nfn office() {}\n",
            ),
            (
                "sample.py",
                "value = '''multiline\n雪 e\u{301}\n'''\ndef office():\n\treturn \"ffi\"\n",
            ),
            (
                "sample.js",
                "const template = `a\n${value + \"雪\"}\nz`;\n/* comment\n*/ let b = /x+/g;",
            ),
            ("unknown.unsupported", "plain\t雪\r\n\nlast"),
        ] {
            for &theme in crate::settings::EditorSyntaxTheme::ALL {
                let actual =
                    highlight_side(source, Path::new(path), theme, &CancellationToken::new())
                        .unwrap();
                for (palette, dark) in [false, true].into_iter().enumerate() {
                    let mut stream = cosmic::iced::highlighter::Stream::new(&highlighter_settings(
                        Path::new(path),
                        theme,
                        dark,
                    ));
                    let expected = source
                        .split_inclusive('\n')
                        .map(|line| {
                            let line = line
                                .strip_suffix("\r\n")
                                .or_else(|| line.strip_suffix('\n'))
                                .unwrap_or(line);
                            let spans = stream
                                .highlight_line(line)
                                .map(|(range, highlight)| SyntaxSpan {
                                    range,
                                    color: highlight.color().map(|color| {
                                        [
                                            color.r.to_bits(),
                                            color.g.to_bits(),
                                            color.b.to_bits(),
                                            color.a.to_bits(),
                                        ]
                                    }),
                                    font: highlight.font(),
                                })
                                .collect::<Vec<_>>();
                            stream.commit();
                            spans
                        })
                        .collect::<Vec<_>>();
                    assert_eq!(actual[palette], expected, "{path}, {theme:?}, dark={dark}");
                }
            }
        }
    }

    #[test]
    fn source_lines_map_to_rows_across_deleted_rows_in_both_layouts() {
        let model = build_diff("one\ndeleted\ntwo\n", "one\ntwo\n");
        for mode in [DiffMode::Inline, DiffMode::Split] {
            let second = model.row_at_new_line(mode, 2).unwrap();
            assert_eq!(model.new_line_at_row(mode, second), Some(2));
            // The deleted row directly above line 2 stays in view.
            assert_eq!(second, 1, "{mode:?}");
            assert_eq!(model.row_at_new_line(mode, 1), Some(0));
            assert_eq!(model.new_line_at_row(mode, 1), Some(2), "{mode:?}");
            assert_eq!(model.new_line_at_row(mode, usize::MAX), Some(2));
            assert_eq!(
                model.row_at_new_line(mode, 99),
                Some(model.row_count(mode) - 1)
            );
        }
        assert_eq!(
            build_diff("", "").row_at_new_line(DiffMode::Inline, 1),
            None
        );
        // An emptied file has no new-side lines: it opens at the top.
        let emptied = build_diff("one\ntwo\n", "");
        for mode in [DiffMode::Inline, DiffMode::Split] {
            assert_eq!(emptied.row_at_new_line(mode, 1), Some(0), "{mode:?}");
        }
    }

    #[test]
    fn widths_are_measured_in_the_editor_family_with_syntax_weight_and_style() {
        use cosmic::iced::{Font, font};
        let selected = Font {
            family: font::Family::SansSerif,
            ..Font::MONOSPACE
        };
        let bold_italic = Font {
            weight: font::Weight::Bold,
            style: font::Style::Italic,
            ..Font::MONOSPACE
        };
        let key = ShapeKey::new(
            "bold tail",
            &[SyntaxSpan {
                range: 0..4,
                color: None,
                font: Some(bold_italic),
            }],
            selected,
        );
        assert!(
            key.fonts
                .iter()
                .all(|(_, font)| font.family == selected.family)
        );
        assert_eq!(
            (key.fonts[0].1.weight, key.fonts[0].1.style),
            (font::Weight::Bold, font::Style::Italic)
        );
        assert_eq!(key.fonts[1].1, selected);

        let before = "fn family() { let iii = \"WWWW café\"; }\n";
        let after = "fn family() { let iii = \"WWWW changed café\"; }\n";
        let build = |font| {
            build_document_diff(
                before,
                after,
                Path::new("family.rs"),
                AUTO,
                font,
                &CancellationToken::new(),
            )
            .unwrap()
        };
        let (mono, model) = (build(MONO), build(selected));
        assert_ne!(
            mono.max_line_width, model.max_line_width,
            "the fixture's advances must differ between the families"
        );
        for (palette, extent) in model.max_line_width.into_iter().enumerate() {
            let mut expected = 0.0_f32;
            for row in &model.split_rows {
                for (old, line, text) in [
                    (true, row.old_line, row.old_text.as_deref()),
                    (false, row.new_line, row.new_text.as_deref()),
                ] {
                    let Some(text) = text else { continue };
                    let syntax = model.syntax.line(old, line, palette == 1);
                    let mut spans = line_spans(text, &[], syntax, cosmic::iced::Color::TRANSPARENT);
                    for span in &mut spans {
                        span.font = Some(span.font.map_or(selected, |styled| Font {
                            family: selected.family,
                            ..styled
                        }));
                    }
                    expected = expected.max(shaped_spans_width(&spans));
                }
            }
            assert_eq!(extent, expected.ceil() as u32, "palette {palette}");
        }
    }

    #[test]
    fn cached_measurement_matches_every_native_paragraph_in_both_palettes() {
        let before = "/*\nlet office = \"ffi 雪 e\u{301}\";\n*/\n\tlet repeated = 42;\n\tlet repeated = 42;\n";
        let after = "//\nlet office = \"ffl 雪 e\u{301}\";\n//\n\tlet repeated = 42;\n\tlet repeated = 42;\n";
        let model = build_document_diff(
            before,
            after,
            Path::new("sample.rs"),
            AUTO,
            MONO,
            &CancellationToken::new(),
        )
        .unwrap();
        for dark in [false, true] {
            let mut expected = 0.0_f32;
            for row in &model.split_rows {
                for (old, line, text, changed) in [
                    (
                        true,
                        row.old_line,
                        row.old_text.as_deref(),
                        &row.old_changed,
                    ),
                    (
                        false,
                        row.new_line,
                        row.new_text.as_deref(),
                        &row.new_changed,
                    ),
                ] {
                    if let Some(text) = text {
                        expected = expected.max(shaped_line_width(
                            text,
                            changed,
                            model.syntax.line(old, line, dark),
                        ));
                    }
                }
            }
            assert_eq!(
                model.max_line_width[usize::from(dark)],
                expected.ceil() as u32
            );
        }
    }

    #[test]
    fn cancelled_comparison_never_publishes_a_partial_diff() {
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let result = RenderedDiff::from_content(
            DiffContent::Comparison {
                old: crate::repository::DiffSide::Text {
                    text: "old\n".into(),
                    bytes: 4,
                },
                new: crate::repository::DiffSide::Text {
                    text: "new\n".into(),
                    bytes: 4,
                },
                old_label: "old".into(),
                new_label: "new".into(),
            },
            Path::new("sample.rs"),
            AUTO,
            MONO,
            &cancellation,
        );
        assert!(matches!(result, RenderedDiff::Error(_)));
        assert!(
            highlight_side(
                "let value = 1;",
                Path::new("sample.rs"),
                AUTO,
                &cancellation
            )
            .is_err()
        );
        assert!(build_diff_rows(&Arc::from("old\n"), "new\n", &cancellation).is_err());
        assert!(
            build_document_diff(
                "old\n",
                "new\n",
                Path::new("sample.rs"),
                AUTO,
                MONO,
                &cancellation
            )
            .is_none()
        );
        assert!(
            build_document_diff("", "", Path::new("sample.rs"), AUTO, MONO, &cancellation)
                .is_none()
        );
    }

    #[test]
    fn restoring_exact_document_baseline_preserves_unchanged_context() {
        let before = "/* comment\r\n雪 e\u{301}\n*/\r\n\nlast";
        let edited = build_document_diff(
            before,
            "/* changed\n雪 e\u{301}\n*/\n\nlast\n",
            Path::new("sample.rs"),
            AUTO,
            MONO,
            &CancellationToken::new(),
        )
        .unwrap();
        let restored = build_document_diff(
            Arc::clone(&edited.before),
            before,
            Path::new("sample.rs"),
            AUTO,
            MONO,
            &CancellationToken::new(),
        )
        .unwrap();
        assert!(restored.is_empty());
        assert!(restored.inline_change_starts.is_empty());
        assert!(restored.split_change_starts.is_empty());
        let expected = ["/* comment", "雪 e\u{301}", "*/", "", "last"];
        assert_eq!(restored.inline_rows.len(), expected.len());
        assert_eq!(restored.split_rows.len(), expected.len());
        for (index, text) in expected.into_iter().enumerate() {
            let line = Some(index as u32 + 1);
            let inline = &restored.inline_rows[index];
            assert_eq!((inline.old_line, inline.new_line), (line, line));
            assert_eq!(inline.text, text);
            assert_eq!(inline.kind, DiffRowKind::Context);
            assert!(inline.changed.is_empty());
            let split = &restored.split_rows[index];
            assert_eq!((split.old_line, split.new_line), (line, line));
            assert_eq!(split.old_text.as_deref(), Some(text));
            assert_eq!(split.new_text.as_deref(), Some(text));
            assert_eq!(split.kind, DiffRowKind::Context);
            assert!(split.old_changed.is_empty());
            assert!(split.new_changed.is_empty());
        }
    }

    #[test]
    fn cuda_and_named_files_resolve_to_real_bundled_syntax() {
        for (path, source) in [
            (
                "kernel.cu",
                "__global__ void kernel() { int value = 42; } // CUDA",
            ),
            (
                "kernel.CUH",
                "template<class T> __device__ T value(T x) { return x; }",
            ),
            ("CMakeLists.txt", "set(VERSION \"1.0\") # version"),
            (
                "Cargo.lock",
                "[[package]]\nname = \"example\"\nversion = \"1.0.0\"",
            ),
            (".bashrc", "export PATH=\"$HOME/bin:$PATH\" # shell"),
            (".env", "PORT=8080 # service"),
            ("Dockerfile.dev", "FROM alpine\nENV MODE=\"development\""),
            (
                "module.mjs",
                "export const value = \"module\"; // JavaScript",
            ),
            (
                "module.cts",
                "const value: string = \"module\"; // TypeScript",
            ),
        ] {
            let palettes =
                highlight_side(source, Path::new(path), AUTO, &CancellationToken::new()).unwrap();
            for lines in palettes {
                let colors = lines
                    .iter()
                    .flatten()
                    .filter_map(|span| span.color)
                    .collect::<std::collections::BTreeSet<_>>();
                assert!(
                    colors.len() > 1,
                    "{path} must distinguish source tokens in both palettes"
                );
            }
        }
        let source = "template<class T> T value(T input) { return input; }";
        assert_eq!(
            highlight_side(
                source,
                Path::new("kernel.cu"),
                AUTO,
                &CancellationToken::new()
            )
            .unwrap(),
            highlight_side(
                source,
                Path::new("kernel.cpp"),
                AUTO,
                &CancellationToken::new()
            )
            .unwrap(),
            "CUDA's C++ constructs must use the actual bundled C++ grammar",
        );
        assert!(
            highlight_side(
                source,
                Path::new("unknown.unsupported"),
                AUTO,
                &CancellationToken::new()
            )
            .unwrap()[1]
                .iter()
                .flatten()
                .all(|span| span.color.is_none())
        );
    }

    #[test]
    fn diff_syntax_keeps_side_specific_multiline_state_and_change_backgrounds() {
        let before = "/*\nint value = 1;\n*/\nvoid old_kernel() {}\n";
        let after = "// comment\nint value = 1;\n// end\nvoid new_kernel() {}\n";
        let model = build_document_diff(
            before,
            after,
            Path::new("kernel.cu"),
            AUTO,
            MONO,
            &CancellationToken::new(),
        )
        .unwrap();
        let context = model
            .split_rows
            .iter()
            .find(|row| row.old_line == Some(2))
            .unwrap();
        assert_eq!(context.kind, DiffRowKind::Context);
        let color_at = |spans: &[SyntaxSpan], index| {
            spans
                .iter()
                .find(|span| span.range.contains(&index))
                .and_then(|span| span.color)
        };
        for dark in [false, true] {
            let old = model.syntax.line(true, context.old_line, dark);
            let new = model.syntax.line(false, context.new_line, dark);
            assert_ne!(
                color_at(old, 0),
                color_at(new, 0),
                "unchanged text is a comment only on the old side"
            );
            assert!(color_at(old, 0).is_some() && color_at(new, 0).is_some());

            // Every inline row selects its actual source side; split rows use
            // both side maps, even for unchanged text after a delimiter edit.
            for row in &model.inline_rows {
                let syntax =
                    model
                        .syntax
                        .line(row.new_line.is_none(), row.new_line.or(row.old_line), dark);
                let background = cosmic::iced::Color::from_rgba(0.2, 0.8, 0.3, 0.46);
                let spans = line_spans::<()>(&row.text, &row.changed, syntax, background);
                let mut offset = 0;
                for span in spans {
                    let length = span.text.len();
                    if row.changed.iter().any(|range| range.contains(&offset)) {
                        assert_eq!(
                            span.highlight.map(|highlight| highlight.background),
                            Some(background.into()),
                            "intraline background must coexist with syntax foreground"
                        );
                    }
                    if syntax
                        .iter()
                        .any(|style| style.range.contains(&offset) && style.color.is_some())
                    {
                        assert!(span.color.is_some());
                    }
                    offset += length;
                }
                assert_eq!(
                    offset,
                    row.text.len(),
                    "highlighting must preserve the complete source"
                );
                let width = shaped_line_width(&row.text, &row.changed, syntax);
                assert!(width <= model.max_line_width[usize::from(dark)] as f32);
            }
        }
        assert_ne!(
            color_at(model.syntax.line(false, Some(2), false), 0),
            color_at(model.syntax.line(false, Some(2), true), 0),
            "palette changes must select cached matching syntax foregrounds",
        );
    }

    #[test]
    fn unchanged_runs_are_the_context_rows_of_both_layouts() {
        let before: String = (1..=40).map(|line| format!("line {line}\n")).collect();
        let mut after: Vec<String> = (1..=40).map(|line| format!("line {line}\n")).collect();
        after[9] = "changed 10\n".into();
        after.insert(30, "inserted\n".into());
        let model = build_diff(&before, &after.concat());
        assert_eq!(
            model.unchanged_runs(DiffMode::Inline),
            &[0..9, 11..31, 32..42]
        );
        assert_eq!(
            model.unchanged_runs(DiffMode::Split),
            &[0..9, 10..30, 31..41]
        );
        for mode in [DiffMode::Inline, DiffMode::Split] {
            let runs = model.unchanged_runs(mode);
            for row in 0..model.row_count(mode) {
                let kind = match mode {
                    DiffMode::Inline => model.inline_rows[row].kind,
                    DiffMode::Split => model.split_rows[row].kind,
                };
                assert_eq!(
                    runs.iter().any(|run| run.contains(&row)),
                    kind == DiffRowKind::Context,
                    "{mode:?} row {row}"
                );
            }
        }
        // Run `i` names the same lines in both layouts.
        for (inline, split) in model.unchanged[0].iter().zip(&model.unchanged[1]) {
            assert_eq!(inline.len(), split.len());
            assert_eq!(
                model.inline_rows[inline.start].new_line,
                model.split_rows[split.start].new_line
            );
        }

        let identical = build_diff("a\nb\nc\n", "a\nb\nc\n");
        assert_eq!(identical.unchanged, [vec![0..3], vec![0..3]]);
        assert!(
            build_diff("", "added\n")
                .unchanged
                .iter()
                .all(Vec::is_empty)
        );
    }

    #[test]
    fn line_model_has_correct_numbers_and_kinds() {
        let model = build_diff("one\ntwo\nthree\n", "one\nsecond\nthree\nfour\n");
        assert_eq!(model.additions, 2);
        assert_eq!(model.deletions, 1);
        assert_eq!(model.inline_change_starts, vec![1, 4]);
        assert_eq!(
            model.inline_rows,
            vec![
                InlineDiffRow {
                    old_line: Some(1),
                    new_line: Some(1),
                    text: "one".into(),
                    kind: DiffRowKind::Context,
                    changed: Vec::new(),
                },
                InlineDiffRow {
                    old_line: Some(2),
                    new_line: None,
                    text: "two".into(),
                    kind: DiffRowKind::Deletion,
                    changed: vec![0..3],
                },
                InlineDiffRow {
                    old_line: None,
                    new_line: Some(2),
                    text: "second".into(),
                    kind: DiffRowKind::Addition,
                    changed: vec![0..6],
                },
                InlineDiffRow {
                    old_line: Some(3),
                    new_line: Some(3),
                    text: "three".into(),
                    kind: DiffRowKind::Context,
                    changed: Vec::new(),
                },
                InlineDiffRow {
                    old_line: None,
                    new_line: Some(4),
                    text: "four".into(),
                    kind: DiffRowKind::Addition,
                    changed: vec![0..4],
                },
            ]
        );
        assert_eq!(model.split_change_starts, vec![1, 3]);
        assert_eq!(model.split_rows[1].kind, DiffRowKind::Modification);
        assert_eq!(model.split_rows[1].old_line, Some(2));
        assert_eq!(model.split_rows[1].new_line, Some(2));
    }

    fn highlighted<'a>(text: &'a str, ranges: &[Range<usize>]) -> Vec<&'a str> {
        ranges.iter().map(|range| &text[range.clone()]).collect()
    }

    #[test]
    fn faint_diff_syntax_remains_readable_over_both_highlight_layers() {
        let themes = [cosmic::Theme::light(), cosmic::Theme::dark()];
        let palettes = themes
            .iter()
            .flat_map(|theme| [DiffPalette::new(theme), DiffPalette::versions(theme)]);
        for palette in palettes {
            for kind in [DiffRowKind::Addition, DiffRowKind::Deletion] {
                let row = palette.row_background(kind);
                let highlight = palette.emphasis(kind);
                let faint = cosmic::iced::Color::from_rgba(0.6, 0.6, 0.6, 0.7);
                for background in [row, highlight] {
                    let foreground = readable_diff_color(faint, background);
                    assert!(foreground.relative_contrast(background) >= 4.5);
                    assert_eq!(readable_diff_color(foreground, background), foreground);
                }
            }
        }
    }

    #[test]
    fn contrast_correction_retains_syntax_hue_instead_of_replacing_it() {
        for background in [
            cosmic::iced::Color::from_rgb8(42, 29, 31),
            cosmic::iced::Color::from_rgb8(251, 231, 233),
        ] {
            let syntax = cosmic::iced::Color::from_rgb8(110, 75, 170);
            let adjusted = readable_diff_color(syntax, background);
            assert!(adjusted.relative_contrast(background) >= 4.5);
            assert_ne!(adjusted, cosmic::iced::Color::WHITE);
            assert_ne!(adjusted, cosmic::iced::Color::BLACK);
            assert!(adjusted.b > adjusted.r && adjusted.r > adjusted.g);
        }
    }

    #[test]
    fn intraline_spans_preserve_unicode_and_separate_changed_words() {
        let before = "\tlet café = \"你好 old\";  // keep";
        let after = "\tlet café = \"你好 new\";  // stay";
        let model = build_diff(&format!("{before}\n"), &format!("{after}\n"));
        let row = &model.split_rows[0];
        assert_eq!(row.old_text.as_deref(), Some(before));
        assert_eq!(row.new_text.as_deref(), Some(after));
        assert_eq!(highlighted(before, &row.old_changed), ["old", "keep"]);
        assert_eq!(highlighted(after, &row.new_changed), ["new", "stay"]);
        let unicode = build_diff("café = \"旧🙂\";\n", "café = \"新🙃\";\n");
        let row = &unicode.split_rows[0];
        assert_eq!(
            highlighted(row.old_text.as_deref().unwrap(), &row.old_changed).concat(),
            "旧🙂"
        );
        assert_eq!(
            highlighted(row.new_text.as_deref().unwrap(), &row.new_changed).concat(),
            "新🙃"
        );
    }

    #[test]
    fn asymmetric_replacement_keeps_missing_side_empty_and_context_unmarked() {
        let model = build_diff(
            "keep\nvalue = old;\nend\n",
            "keep\nvalue = new;\nextra();\nend\n",
        );
        let replaced = &model.split_rows[1];
        assert_eq!(
            highlighted(replaced.old_text.as_deref().unwrap(), &replaced.old_changed),
            ["old"]
        );
        assert_eq!(
            highlighted(replaced.new_text.as_deref().unwrap(), &replaced.new_changed),
            ["new"]
        );
        let inserted = &model.split_rows[2];
        assert_eq!(inserted.old_text, None);
        assert_eq!(inserted.old_line, None);
        assert!(inserted.old_changed.is_empty());
        assert_eq!(
            highlighted(inserted.new_text.as_deref().unwrap(), &inserted.new_changed),
            ["extra();"]
        );
        assert!(model.split_rows[0].old_changed.is_empty());
        assert!(model.split_rows[3].new_changed.is_empty());
    }

    #[test]
    fn changed_line_alignment_skips_leading_block_insertions_and_deletions() {
        let shorter = "let value = old;\nlet next = old;\n";
        let longer = "audit();\nlet value = new;\nlet next = new;\n";
        for deleting in [false, true] {
            let model = if deleting {
                build_diff(longer, shorter)
            } else {
                build_diff(shorter, longer)
            };
            let leading = &model.split_rows[0];
            assert_eq!(
                leading.kind,
                if deleting {
                    DiffRowKind::Deletion
                } else {
                    DiffRowKind::Addition
                }
            );
            assert_eq!(
                (leading.old_line, leading.new_line),
                if deleting {
                    (Some(1), None)
                } else {
                    (None, Some(1))
                }
            );
            assert_eq!(model.split_rows.len(), 3);
            for (index, row) in model.split_rows[1..].iter().enumerate() {
                assert_eq!(
                    (row.old_line, row.new_line),
                    if deleting {
                        (Some(index as u32 + 2), Some(index as u32 + 1))
                    } else {
                        (Some(index as u32 + 1), Some(index as u32 + 2))
                    }
                );
                assert_eq!(
                    highlighted(row.old_text.as_deref().unwrap(), &row.old_changed),
                    [if deleting { "new" } else { "old" }]
                );
                assert_eq!(
                    highlighted(row.new_text.as_deref().unwrap(), &row.new_changed),
                    [if deleting { "old" } else { "new" }]
                );
            }
        }
    }

    #[test]
    fn indentation_edits_keep_substantive_line_correspondence() {
        let model = build_diff("\tlet café = 1;\n", "    let café = 1;\n");
        let row = &model.split_rows[0];
        assert_eq!(row.kind, DiffRowKind::Modification);
        assert_eq!(
            highlighted(row.old_text.as_deref().unwrap(), &row.old_changed),
            ["\t"]
        );
        assert_eq!(
            highlighted(row.new_text.as_deref().unwrap(), &row.new_changed),
            ["    "]
        );
    }

    #[test]
    fn unrelated_block_lines_do_not_anchor_on_repeated_spaces_or_punctuation() {
        let model = build_diff(
            "    alpha  ( old );\n    beta  ( stale );\n;;  ,,\n",
            "    gamma  ( fresh );\n    delta  ( modern );\n,,  ;;\n",
        );
        for row in &model.inline_rows {
            assert_eq!(highlighted(&row.text, &row.changed), [row.text.as_str()]);
        }
        for row in &model.split_rows {
            if let Some(text) = &row.old_text {
                assert_eq!(highlighted(text, &row.old_changed), [text.as_str()]);
            }
            if let Some(text) = &row.new_text {
                assert_eq!(highlighted(text, &row.new_changed), [text.as_str()]);
            }
        }
    }

    #[test]
    fn whitespace_edits_and_bounded_fallback_are_real_highlights() {
        let mut budget = 4_000_000;
        let (old, new) = intraline_changes("a\t b", "a  b", &mut budget);
        assert_eq!(highlighted("a\t b", &old), ["\t "]);
        assert_eq!(highlighted("a  b", &new), ["  "]);
        let (old, new) = intraline_changes("old café", "new café", &mut 0);
        assert_eq!(highlighted("old café", &old), ["old café"]);
        assert_eq!(highlighted("new café", &new), ["new café"]);
        let long = "界".repeat(4096);
        let (old, new) = intraline_changes(&long, "short", &mut budget);
        assert_eq!(highlighted(&long, &old), [long.as_str()]);
        assert_eq!(highlighted("short", &new), ["short"]);
    }

    #[test]
    fn line_ending_only_changes_have_distinct_visible_rows() {
        let crlf_to_lf = build_diff("same\r\n", "same\n");
        assert_eq!(crlf_to_lf.inline_rows[0].text, "same [CRLF]");
        assert_eq!(crlf_to_lf.inline_rows[1].text, "same [LF]");
        assert_eq!(
            crlf_to_lf.split_rows[0].old_text.as_deref(),
            Some("same [CRLF]")
        );
        assert_eq!(
            crlf_to_lf.split_rows[0].new_text.as_deref(),
            Some("same [LF]")
        );

        let missing_newline = build_diff("same\n", "same");
        assert_eq!(missing_newline.inline_rows[0].text, "same [LF]");
        assert_eq!(missing_newline.inline_rows[1].text, "same [no newline]");

        let mixed = build_diff("same\r\nold\n", "same\nnew\n");
        assert!(
            mixed
                .inline_rows
                .iter()
                .any(|row| row.text == "same [CRLF]")
        );
        assert!(mixed.inline_rows.iter().any(|row| row.text == "same [LF]"));

        let shifted = build_diff("same\r\n", "added\nsame\n");
        assert!(
            shifted
                .inline_rows
                .iter()
                .any(|row| row.text == "same [CRLF]")
        );
        assert!(
            shifted
                .inline_rows
                .iter()
                .any(|row| row.text == "same [LF]")
        );
    }

    #[test]
    fn pure_insertion_and_deletion_align_split_gutters() {
        let model = build_diff("a\nb\n", "b\nc\n");
        assert_eq!(model.split_rows[0].old_line, Some(1));
        assert_eq!(model.split_rows[0].new_line, None);
        assert_eq!(model.split_rows[2].old_line, None);
        assert_eq!(model.split_rows[2].new_line, Some(2));
    }

    /// Only a side that is text — or absent, which is an empty side — becomes
    /// rows. Every other side the service can report is passed through as the
    /// fact it is, so the surface never draws an empty diff over a file it
    /// could not read.
    #[test]
    fn only_text_and_absent_sides_become_rows() {
        let comparison = |old: DiffSide, new: DiffSide| {
            RenderedDiff::from_content(
                DiffContent::Comparison {
                    old,
                    new,
                    old_label: "old".into(),
                    new_label: "new".into(),
                },
                Path::new("sample.txt"),
                AUTO,
                MONO,
                &CancellationToken::new(),
            )
        };
        let text = |text: &str| DiffSide::Text {
            text: text.into(),
            bytes: text.len() as u64,
        };

        assert!(matches!(
            comparison(text("a\n"), text("b\n")),
            RenderedDiff::Text { .. }
        ));
        assert!(matches!(
            comparison(DiffSide::Absent, text("a\n")),
            RenderedDiff::Text { .. }
        ));
        assert!(matches!(
            comparison(text("a\n"), DiffSide::Absent),
            RenderedDiff::Text { .. }
        ));
        assert!(matches!(
            comparison(DiffSide::Absent, DiffSide::Absent),
            RenderedDiff::Text { .. }
        ));

        for opaque in [
            DiffSide::Binary { bytes: 3 },
            DiffSide::InvalidUtf8 { bytes: 1 },
            DiffSide::Oversize { bytes: u64::MAX },
            DiffSide::Submodule {
                oid: Some(fixture_oid()),
            },
            DiffSide::Submodule { oid: None },
            DiffSide::Symlink {
                target: PathBuf::from("elsewhere"),
            },
            DiffSide::NotRegularFile,
            DiffSide::Unreadable {
                reason: "permission denied".into(),
            },
        ] {
            assert!(
                matches!(
                    comparison(opaque.clone(), text("a\n")),
                    RenderedDiff::NoText(_)
                ),
                "{opaque:?} must not be diffed as text on the old side"
            );
            assert!(
                matches!(
                    comparison(text("a\n"), opaque.clone()),
                    RenderedDiff::NoText(_)
                ),
                "{opaque:?} must not be diffed as text on the new side"
            );
        }

        assert!(matches!(
            RenderedDiff::from_content(
                DiffContent::Unmerged {
                    base: text("base\n"),
                    ours: text("ours\n"),
                    theirs: text("theirs\n"),
                    worktree: text("merged\n"),
                },
                Path::new("sample.txt"),
                AUTO,
                MONO,
                &CancellationToken::new(),
            ),
            RenderedDiff::NoText(DiffContent::Unmerged { .. })
        ));
    }

    /// A path that could name something outside the worktree is refused before
    /// any Git process starts, on either side of a rename.
    #[test]
    fn an_escaping_path_is_refused_on_either_side() {
        let root = tempdir().unwrap();
        for (path, previous) in [
            (Path::new("../escape.txt"), None),
            (Path::new("/etc/passwd"), None),
            (Path::new(""), None),
            (Path::new("ok.txt"), Some(Path::new("../escape.txt"))),
            (Path::new("ok.txt"), Some(Path::new("nested/../escape.txt"))),
        ] {
            let content = load_repository_diff(
                root.path(),
                path,
                &DiffBasis::IndexToWorktree,
                previous,
                AUTO,
                MONO,
                &CancellationToken::new(),
            );
            assert!(
                matches!(content, RenderedDiff::Error(_)),
                "{path:?} with previous {previous:?} must be refused, got {content:?}"
            );
        }
    }

    #[test]
    fn real_git_fixture_reads_head_and_worktree_without_shell_or_lossy_text() {
        let root = git_fixture();
        fs::write(root.path().join("sample.txt"), "one\ntwo\n").unwrap();
        run_git(root.path(), ["add", "sample.txt"]);
        run_git(root.path(), ["commit", "-qm", "initial"]);
        fs::write(root.path().join("sample.txt"), "one\nsecond\nthree\n").unwrap();

        let RenderedDiff::Text {
            model,
            old_label,
            new_label,
        } = load_repository_diff(
            root.path(),
            Path::new("sample.txt"),
            &DiffBasis::IndexToWorktree,
            None,
            AUTO,
            MONO,
            &CancellationToken::new(),
        )
        else {
            panic!("fixture should produce a text diff");
        };
        assert_eq!((model.additions, model.deletions), (2, 1));
        assert_eq!(model.inline_rows[1].old_line, Some(2));
        assert_eq!(model.inline_rows[2].new_line, Some(2));
        assert_eq!(
            (old_label.as_str(), new_label.as_str()),
            ("Index", "Working tree")
        );
    }

    /// Every one of the service's four bases reaches the loader and reads the
    /// pair of trees it names.
    ///
    /// `other.txt` is the load-bearing assertion for the branch basis: it
    /// exists only on the base branch's tip, so a comparison against that tip
    /// would report it deleted. Against the *merge base* it is absent on both
    /// sides, which is what a branch review must show.
    #[test]
    fn every_basis_reads_the_pair_of_trees_it_names() {
        let root = git_fixture();
        fs::write(root.path().join("base.txt"), "one\n").unwrap();
        run_git(root.path(), ["add", "base.txt"]);
        run_git(root.path(), ["commit", "-qm", "base"]);
        run_git(root.path(), ["checkout", "-q", "-b", "feature"]);
        fs::write(root.path().join("base.txt"), "one\ntwo\n").unwrap();
        run_git(root.path(), ["commit", "-qam", "feature"]);
        run_git(root.path(), ["checkout", "-q", "main"]);
        fs::write(root.path().join("other.txt"), "main only\n").unwrap();
        run_git(root.path(), ["add", "other.txt"]);
        run_git(root.path(), ["commit", "-qm", "main only"]);
        run_git(root.path(), ["checkout", "-q", "feature"]);
        // A staged and an unstaged change on top, so all four bases have
        // something distinct to report for the same path.
        fs::write(root.path().join("base.txt"), "one\ntwo\nstaged\n").unwrap();
        run_git(root.path(), ["add", "base.txt"]);
        fs::write(root.path().join("base.txt"), "one\ntwo\nstaged\nworking\n").unwrap();

        let head = revision(root.path(), "HEAD");
        let parent = revision(root.path(), "HEAD^");

        let unstaged = text_diff(root.path(), "base.txt", &DiffBasis::IndexToWorktree, None);
        assert_eq!(unstaged.0.additions, 1);
        assert_eq!(unstaged.0.deletions, 0);
        assert_eq!(
            (unstaged.1.as_str(), unstaged.2.as_str()),
            ("Index", "Working tree")
        );

        let staged = text_diff(root.path(), "base.txt", &DiffBasis::HeadToIndex, None);
        assert_eq!((staged.0.additions, staged.0.deletions), (1, 0));
        assert_eq!((staged.1.as_str(), staged.2.as_str()), ("HEAD", "Index"));

        let merge_base = merge_base(root.path(), "main", "HEAD");
        let branch = DiffBasis::MergeBaseToHead {
            base_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
            head: head.clone(),
            merge_base: merge_base.clone(),
        };
        let compared = text_diff(root.path(), "base.txt", &branch, None);
        // The merge base has `one`; HEAD has `one` and `two`. The staged and
        // working changes are deliberately absent: a committed comparison
        // never reads the index or the worktree.
        assert_eq!((compared.0.additions, compared.0.deletions), (1, 0));
        assert_eq!(compared.0.inline_rows[1].text, "two");
        let expected_old = format!("main ({})", merge_base.short());
        let expected_new = format!("HEAD ({})", head.short());
        assert_eq!(
            (compared.1.as_str(), compared.2.as_str()),
            (expected_old.as_str(), expected_new.as_str())
        );
        let untouched = text_diff(root.path(), "other.txt", &branch, None);
        assert!(
            untouched.0.is_empty(),
            "a file only the base branch tip has must be absent on both sides of a merge-base comparison, got {:?}",
            untouched.0
        );

        let commit = DiffBasis::CommitToParent {
            oid: head.clone(),
            parent: Some(parent.clone()),
        };
        let committed = text_diff(root.path(), "base.txt", &commit, None);
        assert_eq!((committed.0.additions, committed.0.deletions), (1, 0));
        assert_eq!(committed.0.inline_rows[1].text, "two");
        assert_eq!(
            (committed.1.as_str(), committed.2.as_str()),
            (parent.short(), head.short())
        );
    }

    /// A root commit has no parent, so it compares against the empty tree and
    /// every one of its lines is an addition.
    #[test]
    fn a_root_commit_diffs_against_the_empty_tree() {
        let root = git_fixture();
        fs::write(root.path().join("first.txt"), "one\ntwo\n").unwrap();
        run_git(root.path(), ["add", "first.txt"]);
        run_git(root.path(), ["commit", "-qm", "root"]);
        let first = revision(root.path(), "HEAD");

        let (model, old_label, new_label) = text_diff(
            root.path(),
            "first.txt",
            &DiffBasis::CommitToParent {
                oid: first.clone(),
                parent: None,
            },
            None,
        );
        assert_eq!((model.additions, model.deletions), (2, 0));
        assert_eq!(model.inline_rows[0].old_line, None);
        assert_eq!(model.inline_rows[0].new_line, Some(1));
        assert_eq!(
            (old_label.as_str(), new_label.as_str()),
            ("root commit", first.short())
        );
    }

    /// A conflicted path has no stage 0. Reading that absence as an empty old
    /// side would claim the file was added, so the three conflict stages are
    /// reported instead of a two-sided diff.
    #[test]
    fn a_conflicted_path_renders_as_its_three_stages() {
        let root = git_fixture();
        fs::write(root.path().join("conflict.txt"), "base\n").unwrap();
        run_git(root.path(), ["add", "conflict.txt"]);
        run_git(root.path(), ["commit", "-qm", "base"]);
        run_git(root.path(), ["checkout", "-q", "-b", "other"]);
        fs::write(root.path().join("conflict.txt"), "theirs\n").unwrap();
        run_git(root.path(), ["commit", "-qam", "theirs"]);
        run_git(root.path(), ["checkout", "-q", "main"]);
        fs::write(root.path().join("conflict.txt"), "ours\n").unwrap();
        run_git(root.path(), ["commit", "-qam", "ours"]);
        let merge = Command::new("git")
            .arg("-C")
            .arg(root.path())
            .args(["merge", "other"])
            .output()
            .unwrap();
        assert!(!merge.status.success(), "the merge must conflict");

        let content = load_repository_diff(
            root.path(),
            Path::new("conflict.txt"),
            &DiffBasis::IndexToWorktree,
            None,
            AUTO,
            MONO,
            &CancellationToken::new(),
        );
        let RenderedDiff::NoText(DiffContent::Unmerged {
            base,
            ours,
            theirs,
            worktree,
        }) = &content
        else {
            panic!("a conflicted path must render as unmerged, got {content:?}");
        };
        assert_eq!(base.text(), Some("base\n"));
        assert_eq!(ours.text(), Some("ours\n"));
        assert_eq!(theirs.text(), Some("theirs\n"));
        // The worktree holds Git's conflict markers, which is neither side.
        assert!(
            worktree.text().is_some_and(|text| text.contains("<<<<<<<")),
            "the worktree stage should hold the conflict markers, got {worktree:?}"
        );
    }

    #[test]
    fn head_lookup_handles_added_renamed_and_prior_symlink_paths() {
        use std::os::unix::fs::symlink;

        let root = git_fixture();
        fs::write(root.path().join("original.txt"), "same\n").unwrap();
        symlink("destination", root.path().join("link")).unwrap();
        run_git(root.path(), ["add", "original.txt", "link"]);
        run_git(root.path(), ["commit", "-qm", "initial"]);

        fs::write(root.path().join("added.txt"), "added\n").unwrap();
        run_git(root.path(), ["add", "added.txt"]);
        let (added, ..) = text_diff(root.path(), "added.txt", &DiffBasis::HeadToIndex, None);
        assert_eq!((added.additions, added.deletions), (1, 0));

        run_git(root.path(), ["mv", "original.txt", "renamed.txt"]);
        let (renamed, ..) = text_diff(
            root.path(),
            "renamed.txt",
            &DiffBasis::HeadToIndex,
            Some(Path::new("original.txt")),
        );
        assert!(
            renamed.is_empty(),
            "a rename should compare against its original HEAD path"
        );

        fs::remove_file(root.path().join("link")).unwrap();
        fs::write(root.path().join("link"), "ordinary file\n").unwrap();
        let content = load_repository_diff(
            root.path(),
            Path::new("link"),
            &DiffBasis::IndexToWorktree,
            None,
            AUTO,
            MONO,
            &CancellationToken::new(),
        );
        let RenderedDiff::NoText(DiffContent::Comparison { old, new, .. }) = &content else {
            panic!("a symlink replaced by a file has no text diff, got {content:?}");
        };
        assert_eq!(
            old,
            &DiffSide::Symlink {
                target: PathBuf::from("destination")
            }
        );
        assert!(matches!(new, DiffSide::Text { .. }));
    }

    /// A rename is read from its source on the old side for a committed
    /// comparison too, not only for the index bases.
    #[test]
    fn a_committed_rename_reads_the_old_path_on_the_old_side() {
        let root = git_fixture();
        fs::write(root.path().join("old.txt"), "same\n").unwrap();
        run_git(root.path(), ["add", "old.txt"]);
        run_git(root.path(), ["commit", "-qm", "initial"]);
        run_git(root.path(), ["mv", "old.txt", "new.txt"]);
        run_git(root.path(), ["commit", "-qm", "rename"]);
        let basis = DiffBasis::CommitToParent {
            oid: revision(root.path(), "HEAD"),
            parent: Some(revision(root.path(), "HEAD^")),
        };

        let (renamed, ..) = text_diff(root.path(), "new.txt", &basis, Some(Path::new("old.txt")));
        assert!(
            renamed.is_empty(),
            "the old side must read old.txt, got {renamed:?}"
        );

        // Without the source, the old side is absent and the whole file reads
        // as added — which is exactly why the source has to be carried.
        let (without_source, ..) = text_diff(root.path(), "new.txt", &basis, None);
        assert_eq!((without_source.additions, without_source.deletions), (1, 0));
    }

    #[test]
    fn diff_inputs_have_typed_binary_invalid_utf8_and_symlink_states() {
        use std::os::unix::fs::symlink;

        let root = git_fixture();
        fs::write(root.path().join("binary"), b"a\0b").unwrap();
        fs::write(root.path().join("invalid"), [0xff]).unwrap();
        symlink("binary", root.path().join("link")).unwrap();

        assert_eq!(
            working_side(root.path(), "binary"),
            DiffSide::Binary { bytes: 3 }
        );
        assert_eq!(
            working_side(root.path(), "invalid"),
            DiffSide::InvalidUtf8 { bytes: 1 }
        );
        assert_eq!(
            working_side(root.path(), "link"),
            DiffSide::Symlink {
                target: PathBuf::from("binary")
            }
        );
    }

    /// A tracked file replaced by a directory is reported as what the worktree
    /// now holds, never read as though it were still a file.
    #[test]
    fn a_tracked_path_replaced_by_a_directory_is_not_a_regular_file() {
        let root = git_fixture();
        fs::write(root.path().join("swapped"), "content\n").unwrap();
        run_git(root.path(), ["add", "swapped"]);
        run_git(root.path(), ["commit", "-qm", "initial"]);
        fs::remove_file(root.path().join("swapped")).unwrap();
        fs::create_dir(root.path().join("swapped")).unwrap();

        assert_eq!(
            working_side(root.path(), "swapped"),
            DiffSide::NotRegularFile
        );
    }

    #[test]
    fn staged_and_unstaged_bases_preserve_opposing_changes() {
        let root = git_fixture();
        fs::write(root.path().join("opposite.txt"), "head\n").unwrap();
        run_git(root.path(), ["add", "opposite.txt"]);
        run_git(root.path(), ["commit", "-qm", "initial"]);
        fs::write(root.path().join("opposite.txt"), "staged\n").unwrap();
        run_git(root.path(), ["add", "opposite.txt"]);
        fs::write(root.path().join("opposite.txt"), "head\n").unwrap();

        let (staged, ..) = text_diff(root.path(), "opposite.txt", &DiffBasis::HeadToIndex, None);
        let (unstaged, ..) = text_diff(
            root.path(),
            "opposite.txt",
            &DiffBasis::IndexToWorktree,
            None,
        );
        assert_eq!((staged.additions, staged.deletions), (1, 1));
        assert_eq!((unstaged.additions, unstaged.deletions), (1, 1));
        assert_eq!(staged.inline_rows[0].text, "head");
        assert_eq!(staged.inline_rows[1].text, "staged");
        assert_eq!(unstaged.inline_rows[0].text, "staged");
        assert_eq!(unstaged.inline_rows[1].text, "head");
    }

    #[test]
    fn staged_change_plus_unstaged_deletion_has_two_independent_diffs() {
        let root = git_fixture();
        fs::write(root.path().join("deleted.txt"), "head\n").unwrap();
        run_git(root.path(), ["add", "deleted.txt"]);
        run_git(root.path(), ["commit", "-qm", "initial"]);
        fs::write(root.path().join("deleted.txt"), "indexed\n").unwrap();
        run_git(root.path(), ["add", "deleted.txt"]);
        fs::remove_file(root.path().join("deleted.txt")).unwrap();

        let (staged, ..) = text_diff(root.path(), "deleted.txt", &DiffBasis::HeadToIndex, None);
        let (unstaged, ..) = text_diff(
            root.path(),
            "deleted.txt",
            &DiffBasis::IndexToWorktree,
            None,
        );
        assert_eq!((staged.additions, staged.deletions), (1, 1));
        assert_eq!((unstaged.additions, unstaged.deletions), (0, 1));
        assert_eq!(unstaged.inline_rows[0].text, "indexed");
    }

    #[test]
    fn unstaged_deletion_with_missing_parent_has_an_empty_worktree_side() {
        let root = git_fixture();
        fs::create_dir(root.path().join("nested")).unwrap();
        fs::write(root.path().join("nested/deleted.txt"), "indexed\n").unwrap();
        run_git(root.path(), ["add", "nested/deleted.txt"]);
        run_git(root.path(), ["commit", "-qm", "initial"]);
        fs::remove_dir_all(root.path().join("nested")).unwrap();

        let (unstaged, ..) = text_diff(
            root.path(),
            "nested/deleted.txt",
            &DiffBasis::IndexToWorktree,
            None,
        );
        assert_eq!((unstaged.additions, unstaged.deletions), (0, 1));
        assert_eq!(unstaged.inline_rows[0].text, "indexed");
    }

    #[test]
    fn unstaged_rename_reads_the_old_index_path() {
        let root = git_fixture();
        fs::write(root.path().join("old.txt"), "same\n").unwrap();
        run_git(root.path(), ["add", "old.txt"]);
        run_git(root.path(), ["commit", "-qm", "initial"]);
        fs::rename(root.path().join("old.txt"), root.path().join("new.txt")).unwrap();

        let (renamed, ..) = text_diff(
            root.path(),
            "new.txt",
            &DiffBasis::IndexToWorktree,
            Some(Path::new("old.txt")),
        );
        assert!(renamed.is_empty());
    }

    #[test]
    fn staged_deletion_with_untracked_replacement_has_two_bases() {
        let root = git_fixture();
        fs::write(root.path().join("replacement.txt"), "content\n").unwrap();
        run_git(root.path(), ["add", "replacement.txt"]);
        run_git(root.path(), ["commit", "-qm", "initial"]);
        run_git(root.path(), ["rm", "--cached", "-q", "replacement.txt"]);

        let (staged, ..) = text_diff(
            root.path(),
            "replacement.txt",
            &DiffBasis::HeadToIndex,
            None,
        );
        let (unstaged, ..) = text_diff(
            root.path(),
            "replacement.txt",
            &DiffBasis::IndexToWorktree,
            None,
        );
        assert_eq!((staged.additions, staged.deletions), (0, 1));
        assert_eq!((unstaged.additions, unstaged.deletions), (1, 0));
    }

    /// The rows of a comparison that must be text, with both side labels.
    fn text_diff(
        worktree: &Path,
        path: &str,
        basis: &DiffBasis,
        previous_path: Option<&Path>,
    ) -> (DiffModel, String, String) {
        let content = load_repository_diff(
            worktree,
            Path::new(path),
            basis,
            previous_path,
            AUTO,
            MONO,
            &CancellationToken::new(),
        );
        let RenderedDiff::Text {
            model,
            old_label,
            new_label,
        } = content
        else {
            panic!("{path} on {basis:?} should produce a text diff, got {content:?}");
        };
        (model, old_label, new_label)
    }

    /// The working-tree side of an untracked or replaced path, which the
    /// unstaged basis reports as its new side.
    fn working_side(worktree: &Path, path: &str) -> DiffSide {
        let content = load_repository_diff(
            worktree,
            Path::new(path),
            &DiffBasis::IndexToWorktree,
            None,
            AUTO,
            MONO,
            &CancellationToken::new(),
        );
        let RenderedDiff::NoText(DiffContent::Comparison { new, .. }) = content else {
            panic!("{path} should have no text diff, got {content:?}");
        };
        new
    }

    fn revision(root: &Path, revision: &str) -> Oid {
        let output = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["rev-parse", "--verify", revision])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git rev-parse {revision} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Oid::parse_object(String::from_utf8(output.stdout).unwrap().trim()).unwrap()
    }

    fn merge_base(root: &Path, left: &str, right: &str) -> Oid {
        let output = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["merge-base", left, right])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git merge-base {left} {right} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Oid::parse_object(String::from_utf8(output.stdout).unwrap().trim()).unwrap()
    }

    fn fixture_oid() -> Oid {
        Oid::parse_object(format!("{}1", "0".repeat(39))).unwrap()
    }

    fn git_fixture() -> tempfile::TempDir {
        let root = tempdir().unwrap();
        // An explicit initial branch: `main` is named by the branch-comparison
        // tests, and Git's default depends on the host's configuration.
        run_git(root.path(), ["init", "-q", "-b", "main"]);
        run_git(root.path(), ["config", "user.name", "Fixture"]);
        run_git(
            root.path(),
            ["config", "user.email", "fixture@example.invalid"],
        );
        root
    }

    fn run_git<const N: usize>(root: &Path, args: [&str; N]) {
        let output = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    #[test]
    #[ignore = "manual diff pipeline benchmark; set CAGENTS_DIFF_BENCH_PATH to a source file"]
    fn benchmark_large_source_diff() {
        let path = std::env::var_os("CAGENTS_DIFF_BENCH_PATH")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../cagents-ui/src/app.rs")
            });
        let text = std::fs::read_to_string(&path).unwrap();
        let before: Arc<str> = Arc::from(text.as_str());
        let after = format!("// inserted header\n{text}");
        let cancellation = CancellationToken::new();
        for iteration in 0..3 {
            let started = std::time::Instant::now();
            let mut model = build_diff_rows(&before, &after, &cancellation).unwrap();
            let rows = started.elapsed();
            model.syntax =
                highlight_comparison(&before, &after, &path, AUTO, &cancellation).unwrap();
            let highlighted = started.elapsed();
            measure_diff(&mut model, MONO, &cancellation).unwrap();
            eprintln!(
                "diff bench {iteration}: {} lines; rows={rows:?}, syntax={:?}, measure={:?}, total={:?}",
                text.lines().count(),
                highlighted - rows,
                started.elapsed() - highlighted,
                started.elapsed()
            );
        }
    }
    #[test]
    fn cached_shaping_runs_match_full_rich_text_including_fonts_and_spaces() {
        use cosmic::iced::{Font, font};
        let mut words = HashMap::new();
        let samples = [
            "",
            " ",
            "    ",
            "  leading and trailing  ",
            "( foo",
            "[ foo",
            "\" foo bar\"",
            "if a != b |> c -> d { return foo(); }",
            "a\tb",
            "café = \"日本語\"",
            "let שלום = 2;",
            "combining e\u{301}",
            "ffi => office",
        ];
        for text in samples {
            let split = text
                .char_indices()
                .nth(text.chars().count() / 2)
                .map_or(text.len(), |(index, _)| index);
            for font in [
                None,
                Some(Font {
                    weight: font::Weight::Bold,
                    ..Font::MONOSPACE
                }),
                Some(Font {
                    style: font::Style::Italic,
                    ..Font::MONOSPACE
                }),
            ] {
                let syntax = vec![
                    SyntaxSpan {
                        range: 0..split,
                        color: None,
                        font,
                    },
                    SyntaxSpan {
                        range: split..text.len(),
                        color: None,
                        font: None,
                    },
                ];
                let changed = vec![0..split];
                let native = shaped_line_width(text, &changed, &syntax);
                let cached = ShapeKey::new(text, &syntax, MONO).width(&mut words);
                // Darwin's native paragraph can report an unbounded width
                // for some glyph runs. The cached path must agree there too.
                #[cfg(target_os = "macos")]
                if native == f32::INFINITY {
                    assert_eq!(cached, native, "{text:?}, font {font:?}");
                    continue;
                }
                assert!(
                    (native - cached).abs() < 0.02,
                    "{text:?}: native {native}, cached {cached}, font {font:?}"
                );
            }
        }
    }

    #[test]
    fn reused_syntax_preserves_multiline_parser_state_and_line_endings() {
        for (before, after) in [
            (
                "fn main() {\n    run();\n}\n",
                "// header\nfn main() {\n    run();\n}\n",
            ),
            ("let a = 1;\nrun();\n", "/*\nrun();\n"),
            ("/* comment */\nrun();\n", "/* comment\nrun();\n"),
            ("let a = 1;\nrun();\n", "let a = 2;\nrun();\n"),
            ("first\nsecond\nthird", "second\nthird"),
            ("same\r\nlast", "same\nlast\n"),
            ("", "new\n"),
            ("old\n", ""),
            ("same", "same"),
        ] {
            let cancellation = CancellationToken::new();
            let result =
                highlight_comparison(before, after, Path::new("sample.rs"), AUTO, &cancellation)
                    .unwrap();
            assert_eq!(
                *result.old,
                highlight_side(before, Path::new("sample.rs"), AUTO, &cancellation).unwrap(),
                "old side {before:?}"
            );
            assert_eq!(
                *result.new,
                highlight_side(after, Path::new("sample.rs"), AUTO, &cancellation).unwrap(),
                "new side {after:?}"
            );
        }
    }
}
