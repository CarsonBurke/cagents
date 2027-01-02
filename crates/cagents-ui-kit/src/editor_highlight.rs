//! Syntax colouring for the editable buffer.
//!
//! Code is coloured by syntect in the palette the settings resolve to, as
//! iced's highlighter would colour it, which knows only syntect's bundled
//! palettes and not one generated from the app theme. Markdown is prose, and a code palette paints it as code: a numbered
//! item, a quote or a task took the colour a theme gives a list or a deleted
//! line across the whole line, so the writing itself read as an error. A
//! Markdown buffer is coloured here instead: its words keep the editor's ink,
//! the marks that give it structure share one muted accent, emphasis is drawn
//! as weight and slant, and only code keeps a tint of its own.

use std::{collections::HashMap, ops::Range};

use cosmic::iced::{
    Color, Font,
    advanced::text::highlighter::{self as text_highlighter, Format},
};
use two_face::re_exports::syntect::{highlighting, parsing};

use crate::diff_view::{SyntaxLease, syntax_lease};
use crate::syntax_theme::{emphasized, style_token, syntect_theme, token_font};

/// How many lines one saved parser state covers, as in iced's highlighter: an
/// edit reparses from the snapshot before it rather than from the top.
const LINES_PER_SNAPSHOT: usize = 50;

/// The editor colours lines on the window's thread, up to a snapshot's
/// worth for one key. Don't give a grammar an unbounded line of generated
/// code there. This is in bytes, like the limits on code in a chat.
const HIGHLIGHT_LIMIT: usize = 2 * 1024;

/// The grammar and palette code is highlighted with.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Code {
    /// The palette, in the appearance's tone.
    pub theme: crate::settings::SyntaxTheme,
    pub dark: bool,
    /// The file's extension or the language's name, which picks the grammar.
    pub token: String,
}

impl Code {
    fn palette(&self) -> &'static highlighting::Theme {
        syntect_theme(self.theme, self.dark)
    }
}

/// What the editor highlights a buffer with.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Settings {
    /// The grammar and palette a code buffer is highlighted with. A Markdown
    /// buffer uses the palette only for the code its fences hold.
    pub code: Code,
    /// Whether the buffer is Markdown, which is coloured as prose.
    pub markdown: bool,
    /// The editor's font, which a bold or italic span keeps the family of.
    pub font: Font,
}

/// The editor's highlighter: [`CodeHighlighter`] for code, and
/// [`MarkdownHighlighter`] for Markdown.
pub(crate) enum Highlighter {
    Code(CodeHighlighter),
    Markdown(MarkdownHighlighter),
}

/// A span's highlight, resolved against the theme when it is drawn.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Highlight {
    Code(CodeHighlight),
    Markdown(MarkdownHighlight),
}

/// Concrete zero-allocation iterator over one highlighted line's spans,
/// borrowing the highlighter's reusable scratch buffer instead of allocating a
/// `Vec` and boxing a trait object on every line.
pub(crate) struct LineHighlights<'a> {
    inner: std::slice::Iter<'a, (Range<usize>, Highlight)>,
}

impl Iterator for LineHighlights<'_> {
    type Item = (Range<usize>, Highlight);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.inner
            .next()
            .map(|(range, highlight)| (range.clone(), *highlight))
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

impl ExactSizeIterator for LineHighlights<'_> {}

impl text_highlighter::Highlighter for Highlighter {
    type Settings = Settings;
    type Highlight = Highlight;
    type Iterator<'a> = LineHighlights<'a>;

    fn new(settings: &Settings) -> Self {
        if settings.markdown {
            Self::Markdown(MarkdownHighlighter::new(settings))
        } else {
            Self::Code(CodeHighlighter::new(settings))
        }
    }

    fn update(&mut self, settings: &Settings) {
        *self = Self::new(settings);
    }

    fn change_line(&mut self, line: usize) {
        match self {
            Self::Code(code) => code.lines.change_line(line),
            Self::Markdown(markdown) => markdown.lines.change_line(line),
        }
    }

    fn highlight_line(&mut self, line: &str) -> Self::Iterator<'_> {
        // Give both grammars a blank line in its place. No spans, but still
        // advance the line, apply end-of-line operations and keep snapshots.
        // A delimiter on the omitted line itself won't change the state.
        let line = if line.len() > HIGHLIGHT_LIMIT {
            ""
        } else {
            line
        };
        let spans = match self {
            Self::Code(code) => code.highlight_line(line),
            Self::Markdown(markdown) => markdown.highlight_line(line),
        };
        LineHighlights {
            inner: spans.iter(),
        }
    }

    fn current_line(&self) -> usize {
        match self {
            Self::Code(code) => code.lines.current_line,
            Self::Markdown(markdown) => markdown.lines.current_line,
        }
    }
}

/// The text editor's `highlight_with` format function.
pub(crate) fn format(highlight: &Highlight, theme: &cosmic::Theme) -> Format<Font> {
    match highlight {
        Highlight::Code(highlight) => highlight.format(),
        Highlight::Markdown(highlight) => highlight.format(&Palette::of(theme)),
    }
}

/// The part a span of Markdown source plays, which decides its ink.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Tone {
    /// The writing itself, in the editor's own ink.
    Text,
    /// A mark that gives a block its structure: a list bullet or number, a
    /// quote's `>`, a task box, a heading's hashes, a table's pipes, a fence.
    Marker,
    /// The words of a link, which are what a reader follows.
    Link,
    /// Inline punctuation and a link's destination: present, but receding
    /// behind the words they wrap.
    Dim,
    /// Code the grammar does not colour: an inline span, or a fence with no
    /// language.
    Code,
    /// A token of a fence's language, in the code palette's colour for it.
    Syntax(Color),
}

/// How a span of Markdown source is drawn.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Style {
    pub tone: Tone,
    pub bold: bool,
    pub italic: bool,
}

impl Style {
    const TEXT: Self = Self {
        tone: Tone::Text,
        bold: false,
        italic: false,
    };
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct MarkdownHighlight {
    style: Style,
    font: Font,
}

impl MarkdownHighlight {
    fn format(&self, palette: &Palette) -> Format<Font> {
        let Style { tone, bold, italic } = self.style;
        Format {
            color: match tone {
                Tone::Text => None,
                Tone::Marker => Some(palette.marker),
                Tone::Link => Some(palette.link),
                Tone::Dim => Some(palette.dim),
                Tone::Code => Some(palette.code),
                Tone::Syntax(color) => Some(color),
            },
            font: emphasized(self.font, bold, italic),
        }
    }
}

/// The inks Markdown is drawn in, from the theme the editor is drawn with.
struct Palette {
    marker: Color,
    link: Color,
    dim: Color,
    code: Color,
}

impl Palette {
    fn of(theme: &cosmic::Theme) -> Self {
        use cosmic::iced::{Background, widget::text_editor::Catalog};

        let editor = theme.style(
            &<cosmic::Theme as Catalog>::default(),
            cosmic::iced::widget::text_editor::Status::Active,
        );
        let cosmic = theme.cosmic();
        let ink = editor.value;
        let ground = match editor.background {
            Background::Color(color) => color,
            Background::Gradient(_) => cosmic.bg_color().into(),
        };
        let accent: Color = cosmic.accent_text_color().into();
        Self {
            // Muted so a column of bullets or a run of table pipes reads as
            // structure beside the words rather than above them.
            marker: crate::design::mix(ground, accent, 0.78),
            link: accent,
            dim: crate::design::mix(ground, ink, crate::design::markup_share(theme)),
            code: cosmic.palette.accent_warm_grey.into(),
        }
    }
}

/// A grammar's parse of a buffer, line by line, as iced's highlighter keeps
/// it: the parser state every [`LINES_PER_SNAPSHOT`] lines, so an edit
/// reparses from the snapshot before it rather than from the top.
struct Lines {
    syntaxes: SyntaxLease,
    /// The parser state at the top of the buffer.
    initial: parsing::ParseState,
    /// The parser state every [`LINES_PER_SNAPSHOT`] lines so far; see
    /// [`Lines::change_line`].
    snapshots: Vec<(parsing::ParseState, parsing::ScopeStack)>,
    current_line: usize,
}

impl Lines {
    /// A parse in the grammar `find` picks, or plain text if it picks none.
    fn new(find: impl FnOnce(&parsing::SyntaxSet) -> Option<&parsing::SyntaxReference>) -> Self {
        let syntaxes = syntax_lease();
        let syntax = find(syntaxes.syntaxes())
            .unwrap_or_else(|| syntaxes.syntaxes().find_syntax_plain_text());
        let initial = parsing::ParseState::new(syntax);
        Self {
            snapshots: vec![(initial.clone(), parsing::ScopeStack::new())],
            initial,
            syntaxes,
            current_line: 0,
        }
    }

    /// Rewinds to the last snapshot at or before `line`, as iced's
    /// highlighter does: `snapshots[k]` holds the state at line
    /// `(k + 1) * LINES_PER_SNAPSHOT`, and the last entry is the one being
    /// advanced.
    ///
    /// A line the highlighter has not reached yet needs no rewind. iced's
    /// rewinds to the block it falls in all the same, which resumes a block
    /// it never finished from the wrong state.
    fn change_line(&mut self, line: usize) {
        if line >= self.current_line {
            return;
        }
        let snapshot = line / LINES_PER_SNAPSHOT;
        if snapshot < self.snapshots.len() {
            self.snapshots.truncate(snapshot);
            self.current_line = snapshot * LINES_PER_SNAPSHOT;
        } else {
            self.snapshots.clear();
            self.current_line = 0;
        }
        let start = self
            .snapshots
            .last()
            .cloned()
            .unwrap_or_else(|| (self.initial.clone(), parsing::ScopeStack::new()));
        self.snapshots.push(start);
    }

    /// Parses the next line, and calls `span` with each nonempty run of it
    /// and the scopes the run is styled by; see [`style_token`].
    fn parse(&mut self, line: &str, mut span: impl FnMut(Range<usize>, &[parsing::Scope])) {
        if self.current_line / LINES_PER_SNAPSHOT >= self.snapshots.len() {
            let snapshot = self
                .snapshots
                .last()
                .expect("one snapshot is always kept")
                .clone();
            self.snapshots.push(snapshot);
        }
        self.current_line += 1;

        let (parser, stack) = self
            .snapshots
            .last_mut()
            .expect("one snapshot is always kept");
        let ops = parser
            .parse_line(line, self.syntaxes.syntaxes())
            .unwrap_or_default();
        let mut start = 0;
        // Zero-length operations still carry state from line to line, so
        // every one is applied, as iced's highlighter does.
        for (end, op) in ops
            .iter()
            .map(|(end, op)| (*end, Some(op)))
            .chain(std::iter::once((line.len(), None)))
        {
            if start < end {
                style_token(&mut stack.scopes, &line[start..end], |scopes| {
                    span(start..end, scopes);
                });
            }
            if let Some(op) = op {
                let _ = stack.apply(op);
            }
            start = end;
        }
    }
}

/// Resolves each scope stack once: stacks recur throughout a document, and
/// resolving one matches every selector of the palette.
fn cached<T: Copy>(
    styles: &mut HashMap<Vec<parsing::Scope>, T>,
    scopes: &[parsing::Scope],
    resolve: impl FnOnce() -> T,
) -> T {
    if let Some(style) = styles.get(scopes) {
        return *style;
    }
    let style = resolve();
    if styles.len() < 4096 {
        styles.insert(scopes.to_vec(), style);
    }
    style
}

/// Highlights code in its grammar and the settings' palette, span for span
/// as iced's highlighter would in a palette it knows.
pub(crate) struct CodeHighlighter {
    lines: Lines,
    palette: highlighting::Highlighter<'static>,
    font: Font,
    styles: HashMap<Vec<parsing::Scope>, highlighting::StyleModifier>,
    scratch: Vec<(Range<usize>, Highlight)>,
}

impl CodeHighlighter {
    fn new(settings: &Settings) -> Self {
        Self {
            lines: Lines::new(|syntaxes| syntaxes.find_syntax_by_token(&settings.code.token)),
            palette: highlighting::Highlighter::new(settings.code.palette()),
            font: settings.font,
            styles: HashMap::new(),
            scratch: Vec::new(),
        }
    }

    fn highlight_line(&mut self, line: &str) -> &[(Range<usize>, Highlight)] {
        let Self {
            lines,
            palette,
            font,
            styles,
            scratch,
        } = self;
        scratch.clear();
        lines.parse(line, |range, scopes| {
            let style = cached(styles, scopes, || palette.style_mod_for_stack(scopes));
            scratch.push((range, Highlight::Code(CodeHighlight { style, font: *font })));
        });
        scratch.as_slice()
    }
}

/// A span of code: its palette's style, and the editor's font, which a bold
/// or italic span keeps the family of.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CodeHighlight {
    style: highlighting::StyleModifier,
    font: Font,
}

impl CodeHighlight {
    /// The span's colour and font, as iced's highlighter draws them but in
    /// the editor's font.
    fn format(&self) -> Format<Font> {
        Format {
            color: self.style.foreground.map(|color| {
                Color::from_rgba8(color.r, color.g, color.b, f32::from(color.a) / 255.0)
            }),
            font: token_font(self.font, self.style.font_style),
        }
    }
}

/// Highlights Markdown source as prose, and the code its fences hold in the
/// code palette.
pub(crate) struct MarkdownHighlighter {
    lines: Lines,
    code: highlighting::Highlighter<'static>,
    font: Font,
    /// Each scope stack's style. Stacks recur throughout a document, and
    /// classifying one builds its scopes' names.
    styles: HashMap<Vec<parsing::Scope>, Style>,
    raw_scratch: Vec<(Range<usize>, Style)>,
    scratch: Vec<(Range<usize>, Highlight)>,
}

impl MarkdownHighlighter {
    fn new(settings: &Settings) -> Self {
        Self {
            lines: Lines::new(|syntaxes| syntaxes.find_syntax_by_name("Markdown")),
            code: highlighting::Highlighter::new(settings.code.palette()),
            font: settings.font,
            styles: HashMap::new(),
            raw_scratch: Vec::new(),
            scratch: Vec::new(),
        }
    }

    fn highlight_line(&mut self, line: &str) -> &[(Range<usize>, Highlight)] {
        let Self {
            lines,
            code,
            styles,
            font,
            raw_scratch,
            scratch,
        } = self;
        raw_scratch.clear();
        scratch.clear();
        lines.parse(line, |range, scopes| {
            raw_scratch.push((range, cached(styles, scopes, || classify(scopes, code))));
        });
        let font = *font;
        if let Some(task) = task_box(line) {
            for (range, style) in raw_scratch.drain(..) {
                let inside = range.start.max(task.start)..range.end.min(task.end);
                if style.tone != Tone::Text || inside.is_empty() {
                    if style != Style::TEXT {
                        scratch.push((
                            range,
                            Highlight::Markdown(MarkdownHighlight { style, font }),
                        ));
                    }
                    continue;
                }
                let marker = Style {
                    tone: Tone::Marker,
                    ..style
                };
                for (part, style) in [
                    (range.start..inside.start, style),
                    (inside.clone(), marker),
                    (inside.end..range.end, style),
                ] {
                    if !part.is_empty() && style != Style::TEXT {
                        scratch
                            .push((part, Highlight::Markdown(MarkdownHighlight { style, font })));
                    }
                }
            }
        } else {
            for (range, style) in raw_scratch.drain(..) {
                if style != Style::TEXT {
                    scratch.push((
                        range,
                        Highlight::Markdown(MarkdownHighlight { style, font }),
                    ));
                }
            }
        }
        scratch.as_slice()
    }
}

/// Where a task item's box, `[ ]` or `[x]`, sits in `line`, if the line
/// opens one.
///
/// The grammar scopes a task's box as part of the item's words, so it is
/// found here: a bullet or number, whitespace, the box, and whitespace after
/// it, as GitHub requires.
fn task_box(line: &str) -> Option<Range<usize>> {
    let body = line.trim_start_matches([' ', '\t', '>']);
    let rest = match body.strip_prefix(['-', '*', '+']) {
        Some(rest) => rest,
        None => {
            let digits = body.bytes().take_while(u8::is_ascii_digit).count();
            if !(1..=9).contains(&digits) {
                return None;
            }
            body[digits..].strip_prefix(['.', ')'])?
        }
    };
    let words = rest.trim_start_matches([' ', '\t']);
    if words.len() == rest.len() {
        return None;
    }
    let at = line.len() - words.len();
    let mark = words.get(..3)?;
    (matches!(mark, "[ ]" | "[x]" | "[X]") && words[3..].starts_with([' ', '\t']))
        .then_some(at..at + 3)
}

/// The style of a span whose scopes, outermost first, are `scopes`.
///
/// A fence's contents defer to the code palette for the language it names;
/// everything else is decided by the innermost scope that means something to
/// a reader of Markdown, with bold and italic accumulated from every scope
/// around it.
pub(crate) fn classify(scopes: &[parsing::Scope], code: &highlighting::Highlighter<'_>) -> Style {
    let names: Vec<String> = scopes.iter().map(|scope| scope.build_string()).collect();
    let has = |prefix: &str| names.iter().any(|name| name.starts_with(prefix));
    let bold = has("markup.bold") || has("markup.heading");
    let italic = has("markup.italic");
    let style = |tone| Style { tone, bold, italic };

    // A fence's body: the language it names keeps its own colours, from the
    // scopes the embedded grammar added, and anything that grammar leaves
    // uncoloured is code all the same.
    if let Some(embedded) = names
        .iter()
        .skip(1)
        .position(|name| name.starts_with("source.") || name.starts_with("text."))
        .map(|index| index + 1)
    {
        let fence = names[..embedded]
            .iter()
            .any(|name| name.starts_with("markup.raw"));
        if fence {
            let style = code.style_mod_for_stack(&scopes[embedded..]);
            let tone = style.foreground.map_or(Tone::Code, |color| {
                Tone::Syntax(Color::from_rgba8(
                    color.r,
                    color.g,
                    color.b,
                    f32::from(color.a) / 255.0,
                ))
            });
            // Weight and slant too, so a comment in a fence is italic as it
            // is in a file of its language.
            let font_style = style.font_style.unwrap_or_default();
            return Style {
                tone,
                bold: font_style.contains(highlighting::FontStyle::BOLD),
                italic: font_style.contains(highlighting::FontStyle::ITALIC),
            };
        }
    }

    for name in names.iter().rev() {
        let name = name.as_str();
        let tone = if name.starts_with("punctuation.definition.heading")
            || name.starts_with("punctuation.definition.list_item")
            || name.starts_with("punctuation.definition.blockquote")
            || name.starts_with("punctuation.separator.table-cell")
            || name.starts_with("punctuation.definition.raw.code-fence")
            || name.starts_with("punctuation.definition.checkbox")
            || name.starts_with("markup.checkbox")
            || name.starts_with("meta.table.header-separator")
            || name.starts_with("meta.code-fence.definition")
            || name.starts_with("markup.list.numbered.bullet")
            || name.starts_with("markup.list.unnumbered.bullet")
            || name.starts_with("meta.separator")
        {
            Some(Tone::Marker)
        } else if name.starts_with("markup.underline.link") {
            // A destination recedes behind the words that name it, or an
            // image's description; a bare or angle-bracketed URL has no
            // other words, so it is the link.
            Some(
                if has("meta.link.inline") || has("meta.link.reference") || has("meta.image") {
                    Tone::Dim
                } else {
                    Tone::Link
                },
            )
        } else if name.starts_with("punctuation.definition.link")
            || name.starts_with("punctuation.definition.metadata")
            || name.starts_with("punctuation.definition.string")
            || name.starts_with("punctuation.definition.bold")
            || name.starts_with("punctuation.definition.italic")
            || name.starts_with("punctuation.definition.raw")
            || name.starts_with("comment")
        {
            Some(Tone::Dim)
        } else if name.starts_with("string.other.link")
            || name.starts_with("meta.link.reference.description")
            || name.starts_with("meta.link.inline.description")
        {
            Some(Tone::Link)
        } else if name.starts_with("markup.raw") {
            Some(Tone::Code)
        } else {
            None
        };
        if let Some(tone) = tone {
            return style(tone);
        }
    }
    style(Tone::Text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::{advanced::text::Highlighter as _, font};

    /// The Markdown a user reported reading as errors: every construct the
    /// editor has to draw as prose.
    const DOCUMENT: &str = "## Summary

The nightly build failed because the **cache key** ignored `Cargo.lock`, so CI restored a stale target directory.

### What I changed

1. Keyed the cache on the lockfile hash.
2. Added a *cold* build to the weekly job.
3. Documented the cache in [the CI guide](docs/ci.md).

| Job | Before | After |
|---|---|---|
| nightly | 14 min | 6 min |

```sh
cargo clean && cargo build --locked
```

```
- [ ] not a task
```

> The old cache entries expire on their own within a week.

- [x] Verified on a fresh runner
- [ ] Watch the next nightly run
";

    fn settings(markdown: bool, token: &str) -> Settings {
        Settings {
            code: Code {
                theme: crate::settings::SyntaxTheme::Ocean,
                dark: true,
                token: token.to_owned(),
            },
            markdown,
            font: Font::MONOSPACE,
        }
    }

    /// One highlighted range of `lines[line]`.
    struct Span {
        line: usize,
        range: Range<usize>,
        highlight: Highlight,
    }

    struct Highlights {
        lines: Vec<String>,
        spans: Vec<Span>,
    }

    impl Highlights {
        fn text(&self, span: &Span) -> &str {
            &self.lines[span.line][span.range.clone()]
        }
    }

    /// Every highlighted span of `text`, with its lines.
    fn highlights(settings: &Settings, text: &str) -> Highlights {
        let mut highlighter = Highlighter::new(settings);
        let lines: Vec<String> = text.lines().map(str::to_owned).collect();
        let mut spans = Vec::new();
        for (index, line) in lines.iter().enumerate() {
            spans.extend(
                highlighter
                    .highlight_line(line)
                    .map(|(range, highlight)| Span {
                        line: index,
                        range,
                        highlight,
                    }),
            );
        }
        Highlights { lines, spans }
    }

    /// The style of the first `text` on `line` (counting from 0), which every
    /// byte of it must share; bytes no span covers are plain text.
    fn style(highlights: &Highlights, line: usize, text: &str) -> Style {
        let start = highlights.lines[line]
            .find(text)
            .unwrap_or_else(|| panic!("{text:?} is not on line {line}"));
        let styles: Vec<Style> = (start..start + text.len())
            .map(|byte| {
                highlights
                    .spans
                    .iter()
                    .find(|span| span.line == line && span.range.contains(&byte))
                    .map_or(Style::TEXT, |span| match &span.highlight {
                        Highlight::Markdown(highlight) => highlight.style,
                        Highlight::Code(_) => panic!("Markdown is drawn as code"),
                    })
            })
            .collect();
        assert!(
            styles.iter().all(|style| *style == styles[0]),
            "{text:?} on line {line} is drawn in several styles: {styles:?}"
        );
        styles[0]
    }

    fn tone(tone: Tone) -> Style {
        Style {
            tone,
            ..Style::TEXT
        }
    }

    #[test]
    fn markdown_words_keep_the_ink_and_only_structure_is_accented() {
        let spans = highlights(&settings(true, "md"), DOCUMENT);
        let plain = |line: usize, text: &str| {
            assert_eq!(style(&spans, line, text), Style::TEXT, "{text:?}");
        };
        // The words of a list item, a quote and a task are prose.
        plain(6, "Keyed the cache on the lockfile hash.");
        plain(
            22,
            " The old cache entries expire on their own within a week.",
        );
        plain(24, " Verified on a fresh runner");
        plain(25, " Watch the next nightly run");
        plain(2, "The nightly build failed because the ");

        // Only the marks that give a block its shape are accented.
        for (line, marker) in [
            (6, "1"),
            (6, "."),
            (22, ">"),
            (24, "-"),
            (24, "[x]"),
            (25, "[ ]"),
            (10, "|"),
            (11, "|"),
            (11, "---"),
            (14, "```"),
            (16, "```"),
        ] {
            assert_eq!(style(&spans, line, marker).tone, Tone::Marker, "{marker:?}");
        }

        // Headings are bold in the text's own ink, hashes included.
        assert_eq!(
            style(&spans, 0, "Summary"),
            Style {
                bold: true,
                ..Style::TEXT
            }
        );
        assert_eq!(
            style(&spans, 0, "##"),
            Style {
                tone: Tone::Marker,
                bold: true,
                italic: false
            }
        );
        assert_eq!(
            style(&spans, 4, "What I changed"),
            Style {
                bold: true,
                ..Style::TEXT
            }
        );

        // Emphasis is weight and slant; its delimiters recede.
        assert_eq!(
            style(&spans, 2, "cache key"),
            Style {
                bold: true,
                ..Style::TEXT
            }
        );
        assert_eq!(style(&spans, 2, "**").tone, Tone::Dim);
        assert_eq!(
            style(&spans, 7, "cold"),
            Style {
                italic: true,
                ..Style::TEXT
            }
        );

        // Code is tinted, a link's words are accented and its target dimmed.
        assert_eq!(style(&spans, 2, "Cargo.lock"), tone(Tone::Code));
        assert_eq!(style(&spans, 2, "`"), tone(Tone::Dim));
        assert_eq!(style(&spans, 8, "the CI guide"), tone(Tone::Link));
        assert_eq!(style(&spans, 8, "docs/ci.md"), tone(Tone::Dim));

        // A fence keeps its language's colours, and a fence without one is
        // code, even where its text looks like a task.
        assert!(matches!(style(&spans, 15, "cargo").tone, Tone::Syntax(_)));
        assert_eq!(style(&spans, 19, "- [ ] not a task"), tone(Tone::Code));
    }

    #[test]
    fn a_url_with_no_words_of_its_own_is_the_link() {
        let spans = highlights(
            &settings(true, "md"),
            "See <https://example.com/a> and https://example.com/b.\n\
             Read [the guide][guide] or [this](https://example.com/c).\n\
             \n\
             [guide]: https://example.com/d\n\
             ![A diagram](img/diagram.png)\n",
        );
        assert_eq!(style(&spans, 0, "https://example.com/a"), tone(Tone::Link));
        assert_eq!(style(&spans, 0, "https://example.com/b"), tone(Tone::Link));
        assert_eq!(style(&spans, 1, "the guide"), tone(Tone::Link));
        assert_eq!(style(&spans, 1, "this"), tone(Tone::Link));
        assert_eq!(style(&spans, 1, "https://example.com/c"), tone(Tone::Dim));
        assert_eq!(style(&spans, 3, "https://example.com/d"), tone(Tone::Dim));
        assert_eq!(style(&spans, 4, "img/diagram.png"), tone(Tone::Dim));
    }

    #[test]
    fn markdown_inks_come_from_the_theme_and_none_is_the_error_red() {
        for (name, theme) in [
            ("dark", cosmic::Theme::dark()),
            ("light", cosmic::Theme::light()),
        ] {
            let palette = Palette::of(&theme);
            let inks = [palette.marker, palette.link, palette.dim, palette.code];
            for red in [
                crate::design::destructive_color(&theme),
                crate::design::diff_removed_color(&theme),
            ] {
                assert!(!inks.contains(&red), "{red:?} in {name}");
            }
            let spans = highlights(&settings(true, "md"), DOCUMENT);
            for span in &spans.spans {
                let (text, highlight) = (spans.text(span), &span.highlight);
                let format = format(highlight, &theme);
                if let Highlight::Markdown(MarkdownHighlight {
                    style:
                        Style {
                            tone: Tone::Syntax(_),
                            ..
                        },
                    ..
                }) = highlight
                {
                    continue;
                }
                // Headings and emphasis keep the ink and change only weight.
                if let Some(color) = format.color {
                    assert!(inks.contains(&color), "{text:?} drawn in {color:?}");
                }
            }
        }
    }

    #[test]
    fn bold_and_italic_keep_the_editor_font_family() {
        let mut settings = settings(true, "md");
        settings.font = Font::with_name("Iosevka");
        let spans = highlights(&settings, "## Plan\n\n**bold** and *slant*\n");
        let theme = cosmic::Theme::dark();
        let font = |line: usize, text: &str| {
            let span = spans
                .spans
                .iter()
                .find(|span| span.line == line && spans.text(span) == text)
                .unwrap();
            format(&span.highlight, &theme).font.unwrap()
        };
        assert_eq!(font(0, "Plan").family, settings.font.family);
        assert_eq!(font(0, "Plan").weight, font::Weight::Bold);
        assert_eq!(font(2, "bold").weight, font::Weight::Bold);
        assert_eq!(font(2, "slant").style, font::Style::Italic);
        assert_eq!(font(2, "slant").family, settings.font.family);
    }

    /// A palette that sets comments in italic, as a named app theme's does,
    /// keeps the editor's font: the comment changes slant, not family, in a
    /// file of code and in a Markdown fence alike.
    #[test]
    fn an_italic_comment_keeps_the_editor_font_family() {
        use crate::settings::{AppTheme, SyntaxTheme};
        for (markdown, token, source, line) in [
            (false, "rs", "let x = 1; // note\n", 0),
            (true, "md", "```rust\nlet x = 1; // note\n```\n", 1),
        ] {
            let mut settings = settings(markdown, token);
            settings.code.theme = SyntaxTheme::App(AppTheme::Dracula);
            settings.font = Font::with_name("Iosevka");
            let spans = highlights(&settings, source);
            let comment = spans
                .spans
                .iter()
                .find(|span| span.line == line && spans.text(span).trim() == "note")
                .unwrap_or_else(|| panic!("{token}: no comment"));
            let font = format(&comment.highlight, &cosmic::Theme::dark())
                .font
                .unwrap_or_else(|| panic!("{token}: the comment is upright"));
            assert_eq!(font.style, font::Style::Italic, "{token}");
            assert_eq!(font.family, settings.font.family, "{token}");
            assert_eq!(font.weight, settings.font.weight, "{token}");
        }
    }

    /// Code in every bundled palette is drawn as iced's highlighter draws it,
    /// span for span, word operators included: the scope they are styled by
    /// changes nothing a bundled palette sets.
    #[test]
    fn code_is_highlighted_exactly_as_before() {
        use crate::settings::SyntaxTheme;
        use cosmic::iced::{advanced::text::Highlighter as _, highlighter};
        let theme = cosmic::Theme::dark();
        for (token, source) in [
            (
                "rs",
                "/// Docs.\npub fn main() -> u32 {\n    let x = \"s\"; // note\n    for b in v {}\n    let n = v.len() as u32;\n    let f = v.first()?;\n    0\n}\n",
            ),
            (
                "js",
                "// note\nif (typeof a === 'x' && 'k' in a && a instanceof B) { delete a.k; }\nconst c = new B();\n",
            ),
        ] {
            for (ours, theirs) in [
                (
                    SyntaxTheme::SolarizedDark,
                    highlighter::Theme::SolarizedDark,
                ),
                (SyntaxTheme::Mocha, highlighter::Theme::Base16Mocha),
                (SyntaxTheme::Ocean, highlighter::Theme::Base16Ocean),
                (SyntaxTheme::Eighties, highlighter::Theme::Base16Eighties),
                (
                    SyntaxTheme::InspiredGitHub,
                    highlighter::Theme::InspiredGitHub,
                ),
            ] {
                let mut settings = settings(false, token);
                settings.code.theme = ours;
                let ours_spans = highlights(&settings, source);
                let mut iced = highlighter::Highlighter::new(&highlighter::Settings {
                    theme: theirs,
                    token: token.to_owned(),
                });
                let mut expected = Vec::new();
                for (index, line) in source.lines().enumerate() {
                    for (range, highlight) in iced.highlight_line(line) {
                        expected.push((index, range, highlight.to_format()));
                    }
                }
                let actual: Vec<_> = ours_spans
                    .spans
                    .iter()
                    .map(|span| {
                        (
                            span.line,
                            span.range.clone(),
                            format(&span.highlight, &theme),
                        )
                    })
                    .collect();
                assert!(!actual.is_empty());
                assert_eq!(actual, expected, "{token} in {ours:?}");
            }
        }
    }

    /// Under Match app, a named app theme's palette colours code and the
    /// code in a Markdown fence alike.
    #[test]
    fn code_takes_a_named_app_themes_palette() {
        use crate::settings::{AppTheme, SyntaxTheme};
        // The generated palette's keyword colour: Dracula's magenta, which
        // the palette lightens a little to read on every surface.
        let keyword = highlighting::Highlighter::new(syntect_theme(
            SyntaxTheme::App(AppTheme::Dracula),
            true,
        ))
        .style_mod_for_stack(&[parsing::Scope::new("keyword.other").unwrap()])
        .foreground
        .unwrap();
        let magenta = Color::from_rgb8(keyword.r, keyword.g, keyword.b);
        let theme = cosmic::Theme::dark();
        for (markdown, token, source, line) in [
            (false, "rs", "fn main() {}", 0),
            (true, "md", "```rust\nfn main() {}\n```", 1),
        ] {
            let mut settings = settings(markdown, token);
            settings.code.theme = SyntaxTheme::App(AppTheme::Dracula);
            let spans = highlights(&settings, source);
            let keyword = spans
                .spans
                .iter()
                .find(|span| span.line == line && spans.text(span) == "fn")
                .unwrap();
            assert_eq!(
                format(&keyword.highlight, &theme).color,
                Some(magenta),
                "{token}"
            );
        }
    }

    #[test]
    fn a_change_past_the_highlighted_lines_keeps_the_position() {
        let mut highlighter = Highlighter::new(&settings(true, "md"));
        for line in ["```sh", "echo 1"] {
            highlighter.highlight_line(line).for_each(drop);
        }
        highlighter.change_line(60);
        assert_eq!(highlighter.current_line(), 2);
        let spans: Vec<_> = highlighter.highlight_line("echo 2").collect();
        assert!(spans.iter().all(|(_, highlight)| matches!(
            highlight,
            Highlight::Markdown(MarkdownHighlight {
                style: Style {
                    tone: Tone::Syntax(_) | Tone::Code,
                    ..
                },
                ..
            })
        )));
    }

    #[test]
    fn task_boxes_follow_a_bullet_or_number() {
        assert_eq!(task_box("- [ ] todo"), Some(2..5));
        assert_eq!(task_box("  * [x] done"), Some(4..7));
        assert_eq!(task_box("12. [X] done"), Some(4..7));
        assert_eq!(task_box("> - [ ] quoted"), Some(4..7));
        assert_eq!(task_box("- [ ]"), None);
        assert_eq!(task_box("-[ ] tight"), None);
        assert_eq!(task_box("[ ] bare"), None);
        assert_eq!(task_box("- [y] other"), None);
    }

    #[test]
    fn an_overlong_line_is_plain_and_keeps_the_grammars_place_across_edits() {
        let at_limit = format!("//{}", "é".repeat((HIGHLIGHT_LIMIT - 2) / 2));
        let over = format!("{at_limit}!");
        let mut code = Highlighter::new(&settings(false, "rs"));
        assert!(code.highlight_line(&at_limit).next().is_some());
        assert!(code.highlight_line(&over).next().is_none());
        assert_eq!(code.current_line(), 2);
        assert!(code.highlight_line("fn main() {}").next().is_some());

        // The long line ends a snapshot inside a Markdown code block. The
        // next line should still be in the block, even after a rewind.
        let mut markdown = Highlighter::new(&settings(true, "md"));
        markdown.highlight_line("```rust").for_each(drop);
        for _ in 1..LINES_PER_SNAPSHOT - 1 {
            markdown.highlight_line("").for_each(drop);
        }
        assert!(markdown.highlight_line(&over).next().is_none());
        for _ in 0..2 {
            assert_eq!(markdown.current_line(), LINES_PER_SNAPSHOT);
            assert!(
                markdown
                    .highlight_line("fn main() {}")
                    .any(|(_, highlight)| {
                        matches!(
                            highlight,
                            Highlight::Markdown(MarkdownHighlight {
                                style: Style {
                                    tone: Tone::Syntax(_),
                                    ..
                                },
                                ..
                            })
                        )
                    })
            );
            markdown.highlight_line("```").for_each(drop);
            assert!(markdown.highlight_line("Plain words").next().is_none());
            markdown.change_line(LINES_PER_SNAPSHOT);
        }
    }

    /// An edit part-way down a long document reparses from the snapshot
    /// before it and colours the rest as a fresh pass would.
    #[test]
    fn an_edit_reparses_from_the_nearest_snapshot() {
        let text: String = (0..120)
            .map(|index| match index % 4 {
                0 => "```sh\n".to_owned(),
                1 => format!("echo {index}\n"),
                2 => "```\n".to_owned(),
                _ => format!("- [ ] item {index}\n"),
            })
            .collect();
        let settings = settings(true, "md");
        let fresh = highlights(&settings, &text);
        let mut highlighter = Highlighter::new(&settings);
        let lines: Vec<&str> = text.lines().collect();
        for line in &lines {
            highlighter.highlight_line(line).for_each(drop);
        }
        highlighter.change_line(75);
        assert_eq!(highlighter.current_line(), 50);
        let theme = cosmic::Theme::dark();
        let mut again = Vec::new();
        for (index, line) in lines.iter().enumerate().skip(50) {
            for (range, highlight) in highlighter.highlight_line(line) {
                again.push((index, range, format(&highlight, &theme)));
            }
        }
        let fresh: Vec<_> = fresh
            .spans
            .iter()
            .filter(|span| span.line >= 50)
            .map(|span| {
                (
                    span.line,
                    span.range.clone(),
                    format(&span.highlight, &theme),
                )
            })
            .collect();
        assert_eq!(again, fresh);
    }

    #[test]
    fn highlight_line_reuses_scratch_buffer_across_lines() {
        let mut code = Highlighter::new(&settings(false, "rs"));
        for _ in 0..4 {
            let count = code
                .highlight_line("pub fn f(x: usize) -> usize { x + 1 }")
                .len();
            assert_ne!(count, 0);
        }
        let capacity = match &code {
            Highlighter::Code(inner) => inner.scratch.capacity(),
            Highlighter::Markdown(_) => unreachable!(),
        };
        let ptr = match &code {
            Highlighter::Code(inner) => inner.scratch.as_ptr(),
            Highlighter::Markdown(_) => unreachable!(),
        };
        let _ = code.highlight_line("let y = 2;");
        match &code {
            Highlighter::Code(inner) => {
                assert_eq!(inner.scratch.capacity(), capacity);
                assert_eq!(inner.scratch.as_ptr(), ptr);
            }
            Highlighter::Markdown(_) => unreachable!(),
        }

        let mut markdown = Highlighter::new(&settings(true, "md"));
        for line in ["- [x] done", "**bold** and `code`", "- [ ] next"] {
            assert_ne!(markdown.highlight_line(line).len(), 0);
        }
        let (md_ptr, md_cap) = match &markdown {
            Highlighter::Markdown(inner) => (inner.scratch.as_ptr(), inner.scratch.capacity()),
            Highlighter::Code(_) => unreachable!(),
        };
        let _ = markdown.highlight_line("- [ ] steady");
        match &markdown {
            Highlighter::Markdown(inner) => {
                assert_eq!(inner.scratch.as_ptr(), md_ptr);
                assert_eq!(inner.scratch.capacity(), md_cap);
            }
            Highlighter::Code(_) => unreachable!(),
        }
    }
}
