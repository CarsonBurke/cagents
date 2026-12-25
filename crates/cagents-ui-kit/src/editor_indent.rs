//! How a document indents, and the text Tab, Shift+Tab, Enter and a typed
//! closing bracket produce with it.
//!
//! A document's indentation comes from its `.editorconfig` when that says,
//! otherwise from its own lines, otherwise four spaces; a Makefile's is tabs
//! unless its `.editorconfig` says otherwise. The EditorConfig is
//! read by the file worker alongside the file ([`read_editorconfig`]); the
//! lines are read once, when an edit first needs them ([`Detector`]). Nothing
//! here walks the whole buffer per keystroke.

use crate::fs_safety::{self, Root};
use std::{io::Read, path::Path};

/// How wide the editor draws a tab: cosmic-text's default tab stop, which the
/// editor does not change.
pub const TAB_DISPLAY_WIDTH: usize = 8;

/// The space indentation a document gets when neither its EditorConfig nor
/// its lines say otherwise.
const DEFAULT_WIDTH: u8 = 4;

/// How many lines [`Detector`] reads before it decides.
pub const DETECTION_LINES: usize = 10_000;

/// How far back a typed closing bracket looks for the bracket it closes.
pub const BRACKET_SCAN_LINES: usize = 2_000;

/// The largest `.editorconfig` read; a larger one is skipped.
const MAX_EDITORCONFIG_BYTES: u64 = 64 * 1024;

/// The most sections, across every `.editorconfig` that applies, whose
/// patterns are compiled for one file.
const MAX_SECTIONS: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    Tabs,
    Spaces,
}

/// The indentation properties an EditorConfig sets for one file; `None` is
/// one it leaves unset.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EditorConfig {
    pub style: Option<Style>,
    /// `indent_size` as a number of columns.
    pub size: Option<u8>,
    /// Whether `indent_size` is `tab`, which defers to `tab_width`.
    pub size_is_tab: bool,
    pub tab_width: Option<u8>,
}

/// What a document's own lines show about its indentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Detected {
    pub style: Style,
    /// The step between space-indented lines, when one was seen.
    pub size: Option<u8>,
}

/// The indentation one level adds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Indentation {
    pub tabs: bool,
    /// Columns per level: the spaces a level inserts, or a tab's width.
    pub width: u8,
}

impl Default for Indentation {
    fn default() -> Self {
        Self {
            tabs: false,
            width: DEFAULT_WIDTH,
        }
    }
}

impl EditorConfig {
    /// Whether the EditorConfig alone decides the indentation, so the
    /// document's lines need not be read for it.
    pub fn decides(self) -> bool {
        match self.style {
            Some(Style::Tabs) => true,
            Some(Style::Spaces) => self.size.is_some() || self.size_is_tab,
            None => false,
        }
    }
}

impl Indentation {
    /// The EditorConfig's settings, then what the lines show, then four
    /// spaces.
    pub fn resolve(config: EditorConfig, detected: Option<Detected>) -> Self {
        let tabs = match config.style.or(detected.map(|detected| detected.style)) {
            Some(Style::Tabs) => true,
            Some(Style::Spaces) | None => false,
        };
        let size = if config.size_is_tab {
            config.tab_width.or(Some(TAB_DISPLAY_WIDTH as u8))
        } else {
            config.size
        };
        let width = if tabs {
            config.tab_width.or(size).unwrap_or(TAB_DISPLAY_WIDTH as u8)
        } else {
            size.or(detected
                .filter(|detected| detected.style == Style::Spaces)
                .and_then(|detected| detected.size))
                .unwrap_or(DEFAULT_WIDTH)
        };
        Self {
            tabs,
            width: width.clamp(1, 16),
        }
    }

    /// One level of indentation.
    pub fn unit(self) -> String {
        if self.tabs {
            "\t".to_owned()
        } else {
            " ".repeat(self.width.into())
        }
    }

    /// What Tab inserts after `before`, the line's text up to the caret: a
    /// tab, or the spaces that reach the next indentation stop.
    pub fn insertion(self, before: &str) -> String {
        if self.tabs {
            return "\t".to_owned();
        }
        let width = usize::from(self.width);
        " ".repeat(width - visual_column(before) % width)
    }

    /// How many bytes at the start of `line` one outdent removes: a leading
    /// tab, or the spaces back to the previous indentation stop.
    pub fn outdent_len(self, line: &str) -> usize {
        if line.starts_with('\t') {
            return 1;
        }
        let spaces = line.bytes().take_while(|byte| *byte == b' ').count();
        let width = usize::from(self.width);
        match spaces % width {
            0 => spaces.min(width),
            partial => partial,
        }
    }
}

/// The column `text` ends at as drawn, with tabs reaching the next tab stop
/// and wide characters, such as CJK, taking two columns.
pub fn visual_column(text: &str) -> usize {
    use unicode_width::UnicodeWidthChar;
    text.chars().fold(0, |column, character| {
        if character == '\t' {
            column + TAB_DISPLAY_WIDTH - column % TAB_DISPLAY_WIDTH
        } else {
            column + character.width().unwrap_or(0)
        }
    })
}

/// The whitespace a line starts with.
pub fn leading_whitespace(line: &str) -> &str {
    &line[..line.len() - line.trim_start_matches([' ', '\t']).len()]
}

/// Reads a document's lines, one at a time, for the indentation they use.
///
/// Counts the lines led by a tab against those led by spaces, and for the
/// latter how far the indentation steps between neighbouring lines; the most
/// common step is the indentation width.
#[derive(Debug, Default)]
pub struct Detector {
    tab_lines: usize,
    space_lines: usize,
    /// How often consecutive lines' space indentation differed by 2..=8.
    steps: [usize; 9],
    previous: usize,
    smallest: Option<usize>,
    /// Whether the line read last left a `/*` comment open.
    in_block_comment: bool,
}

impl Detector {
    pub fn push(&mut self, line: &str) {
        let indentation = leading_whitespace(line);
        let rest = &line[indentation.len()..];
        if rest.is_empty() {
            return;
        }
        let in_comment = self.in_block_comment;
        if let Some(opened) = rest.rfind("/*") {
            self.in_block_comment = !rest[opened + 2..].contains("*/");
        } else if rest.contains("*/") {
            self.in_block_comment = false;
        }
        // A block comment's continuation (` * text`) is aligned, not
        // indented; a Markdown `*` bullet is indented.
        if in_comment && rest.starts_with('*') {
            return;
        }
        if indentation.starts_with('\t') {
            self.tab_lines += 1;
            return;
        }
        let spaces = indentation.bytes().take_while(|byte| *byte == b' ').count();
        if spaces > 0 {
            self.space_lines += 1;
            if spaces >= 2 {
                self.smallest = Some(
                    self.smallest
                        .map_or(spaces, |smallest| smallest.min(spaces)),
                );
            }
        }
        let step = spaces.abs_diff(self.previous);
        if (2..=8).contains(&step) {
            self.steps[step] += 1;
        }
        self.previous = spaces;
    }

    /// What the lines read so far show, or `None` when none was indented.
    pub fn finish(&self) -> Option<Detected> {
        if self.tab_lines == 0 && self.space_lines == 0 {
            return None;
        }
        if self.tab_lines > self.space_lines {
            return Some(Detected {
                style: Style::Tabs,
                size: None,
            });
        }
        // Ties go to the narrower step: a two-space file steps by four
        // where it closes two levels at once.
        let size = (2..=8)
            .filter(|step| self.steps[*step] > 0)
            .max_by_key(|step| (self.steps[*step], std::cmp::Reverse(*step)))
            .or(self.smallest.filter(|smallest| *smallest <= 8));
        Some(Detected {
            style: Style::Spaces,
            size: size.map(|size| size as u8),
        })
    }
}

/// What brackets mean in a document's language, by its syntax token.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Syntax {
    /// What starts a comment that runs to the end of the line.
    pub line_comment: Option<&'static str>,
    /// What opens and closes a comment, for a language without
    /// [`Self::line_comment`].
    pub block_comment: Option<(&'static str, &'static str)>,
    /// Whether `'` delimits strings, rather than only `'x'` character
    /// literals beside Rust lifetimes and prose apostrophes.
    pub single_quoted_strings: bool,
    /// Whether a line ending in `:` opens a block, as in Python.
    pub colon_opens: bool,
    /// Whether the text is prose, whose brackets are no structure to
    /// indent by.
    pub prose: bool,
    /// Whether the language gives a leading tab a meaning spaces don't have,
    /// as Make does to the lines of a recipe.
    pub needs_tabs: bool,
    /// Whether `<script>` and `<style>` elements hold code in languages of
    /// their own, which [`EmbeddedCode`] finds.
    pub embeds_code: bool,
}

impl Syntax {
    /// The syntax a [`crate::diff_view::syntax_token`] names. An unknown
    /// token counts brackets outside double-quoted strings.
    pub fn for_token(token: &str) -> Self {
        let token = token.to_ascii_lowercase();
        let c_like = Self {
            line_comment: Some("//"),
            ..Self::default()
        };
        let hash = Self {
            line_comment: Some("#"),
            single_quoted_strings: true,
            ..Self::default()
        };
        let markup = Self {
            block_comment: Some(("<!--", "-->")),
            ..Self::default()
        };
        match token.as_str() {
            "rs" | "rust" | "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" | "cs" | "java"
            | "kt" | "kts" | "go" | "swift" | "scala" | "dart" | "zig" | "proto" | "glsl"
            | "wgsl" | "jsonc" | "c++" | "m" | "mm" | "groovy" | "gradle" | "sol" => c_like,
            "javascript" | "typescript" | "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts"
            | "cts" | "php" | "scss" | "less" => Self {
                single_quoted_strings: true,
                ..c_like
            },
            "py" | "pyi" | "pyw" | "python" => Self {
                colon_opens: true,
                ..hash
            },
            "sh" | "bash" | "zsh" | "fish" | "rb" | "ruby" | "yaml" | "yml" | "toml" | "r"
            | "pl" | "nim" | "ex" | "exs" | "cmake" | "nix" | "jl" | "dotenv" | "dockerfile"
            | "just" | "justfile" | "tf" | "hcl" | "ps1" | "graphql" | "gitignore"
            | ".gitignore" | "conf" => hash,
            "makefile" | "gnumakefile" | "make" | "mak" | "mk" => Self {
                needs_tabs: true,
                ..hash
            },
            "lua" | "sql" | "hs" | "elm" => Self {
                line_comment: Some("--"),
                single_quoted_strings: true,
                ..Self::default()
            },
            "css" => Self {
                block_comment: Some(("/*", "*/")),
                single_quoted_strings: true,
                ..Self::default()
            },
            "html" | "htm" | "vue" | "svelte" => Self {
                embeds_code: true,
                ..markup
            },
            "xml" | "svg" | "plist" => markup,
            "md" | "markdown" => Self {
                prose: true,
                ..markup
            },
            "txt" | "text" | "rst" | "adoc" | "org" | "tex" => Self {
                prose: true,
                ..Self::default()
            },
            _ => Self::default(),
        }
    }

    /// Whether a line can be made a comment.
    pub fn has_comments(self) -> bool {
        self.line_comment.is_some() || self.block_comment.is_some()
    }

    /// The characters of `line` that are code: neither inside a string or
    /// character literal on that line nor in a line comment. Strings and
    /// block comments that span lines are not followed.
    fn code(self, line: &str) -> impl Iterator<Item = char> + '_ {
        self.code_indices(line).map(|(_, character)| character)
    }

    /// As [`Self::code`], with where each character starts.
    fn code_indices(self, line: &str) -> impl Iterator<Item = (usize, char)> + '_ {
        let mut chars = line.char_indices().peekable();
        let mut quote = None;
        std::iter::from_fn(move || {
            while let Some((index, character)) = chars.next() {
                if let Some(open) = quote {
                    if character == '\\' {
                        chars.next();
                    } else if character == open {
                        quote = None;
                    }
                    continue;
                }
                if self
                    .line_comment
                    .is_some_and(|marker| line[index..].starts_with(marker))
                {
                    return None;
                }
                match character {
                    '"' | '`' => quote = Some(character),
                    '\'' if self.single_quoted_strings => quote = Some(character),
                    // 'x' or '\n': a character literal, not a lifetime.
                    '\'' => {
                        let rest = &line[index + 1..];
                        let literal = if let Some(escaped) = rest.strip_prefix('\\') {
                            escaped
                                .find('\'')
                                .filter(|end| *end <= 10)
                                .map(|end| end + 2)
                        } else {
                            let mut rest = rest.chars();
                            rest.next()
                                .filter(|_| rest.next() == Some('\''))
                                .map(|first| first.len_utf8() + 1)
                        };
                        if let Some(length) = literal {
                            while chars.next_if(|(at, _)| *at <= index + length).is_some() {}
                        }
                    }
                    _ => return Some((index, character)),
                }
            }
            None
        })
    }

    /// Calls `found` with every bracket of `line` that [`pair_with`] matches,
    /// from the first. Prose has brackets in all of its text.
    pub fn brackets(self, line: &str, mut found: impl FnMut(usize, char)) {
        let mut visit = |(index, character)| {
            if closer_of(character).is_some() || is_closer(character) {
                found(index, character);
            }
        };
        if self.prose {
            line.char_indices().for_each(&mut visit);
        } else {
            self.code_indices(line).for_each(&mut visit);
        }
    }

    /// Whether a quote typed after `before`, a line's text up to the caret,
    /// starts a string: it is in no string or line comment already, and
    /// follows no word it could be the apostrophe or the end of.
    pub fn quote_opens(self, before: &str, quote: char) -> bool {
        if !matches!(quote, '"' | '`' | '\'')
            || quote == '\'' && !self.single_quoted_strings
            || before.chars().next_back().is_some_and(|last| {
                last.is_alphanumeric() || matches!(last, '_' | '\\') || last == quote
            })
        {
            return false;
        }
        // A character put after the text is code only where a string would be
        // read as one.
        let probe = format!("{before}\u{1}");
        self.code_indices(&probe)
            .any(|(index, _)| index == before.len())
    }
}

/// Follows a document that [embeds code](Syntax::embeds_code), a line at a
/// time from its first, through its `<script>` and `<style>` elements.
#[derive(Debug, Default)]
pub struct EmbeddedCode {
    place: Place,
}

/// Where in the markup the text read so far ends.
#[derive(Debug, Default)]
enum Place {
    #[default]
    Markup,
    Comment,
    /// In the start tag of `element`, after `attributes`.
    Tag {
        element: &'static str,
        attributes: String,
        quote: Option<char>,
    },
    Code {
        element: &'static str,
        syntax: Syntax,
    },
}

impl EmbeddedCode {
    /// Whether the text read so far ends in no element with code, nor in a
    /// comment or a tag.
    pub fn in_markup(&self) -> bool {
        matches!(self.place, Place::Markup)
    }

    /// Reads the next line, answering the syntax of the code it is a line of.
    /// `None` is markup, which a line that a tag of the element is on is too.
    pub fn line(&mut self, line: &str) -> Option<Syntax> {
        let mut rest = line;
        let mut only_code = matches!(self.place, Place::Code { .. });
        loop {
            match &mut self.place {
                Place::Markup => {
                    let (end, place) = markup_opening(rest)?;
                    rest = &rest[end..];
                    self.place = place;
                }
                Place::Comment => {
                    let end = rest.find("-->")?;
                    rest = &rest[end + 3..];
                    self.place = Place::Markup;
                }
                Place::Tag {
                    element,
                    attributes,
                    quote,
                } => {
                    let end = rest.find(|character: char| {
                        match *quote {
                            Some(open) if character == open => *quote = None,
                            Some(_) => {}
                            None if matches!(character, '"' | '\'') => *quote = Some(character),
                            None => return character == '>',
                        }
                        false
                    });
                    let Some(end) = end else {
                        attributes.push_str(rest);
                        attributes.push('\n');
                        return None;
                    };
                    attributes.push_str(&rest[..end]);
                    rest = &rest[end + 1..];
                    let place = if attributes.ends_with('/') {
                        Place::Markup
                    } else {
                        Place::Code {
                            element: *element,
                            syntax: embedded_syntax(element, attributes),
                        }
                    };
                    self.place = place;
                }
                Place::Code { element, syntax } => {
                    let closing = rest
                        .match_indices("</")
                        .map(|(at, _)| at + 2)
                        .find(|at| names_element(&rest[*at..], element));
                    let Some(at) = closing else {
                        return only_code.then_some(*syntax);
                    };
                    rest = &rest[at + element.len()..];
                    only_code = false;
                    self.place = Place::Markup;
                }
            }
        }
    }
}

/// The first comment or element with code that `markup` opens, and where the
/// text inside it starts.
fn markup_opening(markup: &str) -> Option<(usize, Place)> {
    markup.match_indices('<').find_map(|(at, _)| {
        let tag = &markup[at + 1..];
        if tag.starts_with("!--") {
            // The dashes are left to be read: `<!-->` is a whole comment.
            return Some((at + 2, Place::Comment));
        }
        let element = ["script", "style"]
            .into_iter()
            .find(|element| names_element(tag, element))?;
        let place = Place::Tag {
            element,
            attributes: String::new(),
            quote: None,
        };
        Some((at + 1 + element.len(), place))
    })
}

/// Whether `tag`, the text after a `<` or `</`, is a tag of `element`.
fn names_element(tag: &str, element: &str) -> bool {
    tag.get(..element.len())
        .is_some_and(|name| name.eq_ignore_ascii_case(element))
        && !tag[element.len()..].starts_with(|next: char| {
            next.is_alphanumeric() || matches!(next, '-' | '_' | ':' | '.')
        })
}

/// The syntax of the code in a `<script>` or `<style>` with `attributes`.
fn embedded_syntax(element: &str, attributes: &str) -> Syntax {
    let language = attribute(attributes, "lang")
        .or_else(|| attribute(attributes, "type"))
        .unwrap_or_default()
        .to_ascii_lowercase();
    // `text/x-template; charset=utf-8` is a `template`.
    let name = language.split(';').next().unwrap_or_default().trim();
    let name = name.rsplit('/').next().unwrap_or_default();
    Syntax::for_token(match name.strip_prefix("x-").unwrap_or(name) {
        "" if element == "style" => "css",
        "" | "module" | "babel" | "ecmascript" => "js",
        "postcss" | "pcss" => "css",
        "sass" | "stylus" | "styl" => "scss",
        name if ["template", "handlebars", "mustache"]
            .iter()
            .any(|kind| name.ends_with(kind)) =>
        {
            "html"
        }
        name => name,
    })
}

/// The value a start tag's `attributes` give `name`.
fn attribute<'a>(attributes: &'a str, name: &str) -> Option<&'a str> {
    let mut rest = attributes;
    while let Some((before, value)) = rest.split_once('=') {
        let value = value.trim_start();
        let (value, after) = match value.chars().next() {
            Some(quote @ ('"' | '\'')) => value[1..].split_once(quote)?,
            _ => value.split_once(char::is_whitespace).unwrap_or((value, "")),
        };
        let found = before.split_whitespace().next_back();
        if found.is_some_and(|found| found.eq_ignore_ascii_case(name)) {
            return Some(value);
        }
        rest = after;
    }
    None
}

/// What Enter does at a caret, or over a selection: the line it breaks keeps
/// `keep` bytes, the break inserts `inserted`, and the caret goes `caret`
/// bytes into it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineBreak {
    pub keep: usize,
    pub inserted: String,
    pub caret: usize,
}

/// Breaks a line whose text before the caret is `before` and after it (or
/// after the selection) is `after`.
///
/// The new line starts with the old one's indentation, and one level more
/// after an opening bracket, or where the syntax says so a colon ending the
/// line outside brackets. Strings and comments do not count. Between a
/// bracket and the bracket that closes it, the closing one moves to a line
/// of its own at the outer level. A line holding only indentation before the
/// break is left empty, and whitespace after an opening bracket is dropped;
/// other trailing whitespace stays.
pub fn line_break(
    before: &str,
    after: &str,
    indentation: Indentation,
    syntax: Syntax,
) -> LineBreak {
    let indent = leading_whitespace(before);
    let trimmed = before.trim_end_matches([' ', '\t']).len();
    let opener = opening(before, syntax);
    // Trailing whitespace can be meant, as a Markdown line break is.
    let keep = if trimmed == 0 || opener.is_some() {
        trimmed
    } else {
        before.len()
    };
    let mut inserted = format!("\n{indent}");
    if let Some(opener) = opener {
        inserted.push_str(&indentation.unit());
        let caret = inserted.len();
        if closer_of(opener).is_some_and(|closer| after.trim_start().starts_with(closer)) {
            inserted.push('\n');
            inserted.push_str(indent);
        }
        return LineBreak {
            keep,
            inserted,
            caret,
        };
    }
    let caret = inserted.len();
    LineBreak {
        keep,
        inserted,
        caret,
    }
}

/// The bracket or block colon `before` ends with, as code.
fn opening(before: &str, syntax: Syntax) -> Option<char> {
    if syntax.prose {
        return None;
    }
    let mut depth = 0i32;
    let mut last = None;
    // The last word, kept to tell `lambda:` apart.
    let mut word = String::new();
    let mut in_word = false;
    for character in syntax.code(before) {
        match character {
            '{' | '(' | '[' => depth += 1,
            '}' | ')' | ']' => depth -= 1,
            _ => {}
        }
        let word_character = character.is_alphanumeric() || character == '_';
        if word_character && !in_word {
            word.clear();
        }
        if word_character {
            word.push(character);
        }
        in_word = word_character;
        if !character.is_whitespace() {
            last = Some((character, depth));
        }
    }
    match last? {
        (opener @ ('{' | '(' | '['), _) => Some(opener),
        // A slice or dictionary colon sits inside brackets.
        (':', depth) if syntax.colon_opens && depth <= 0 && word != "lambda" => Some(':'),
        _ => None,
    }
}

fn opener_of(closer: char) -> Option<char> {
    match closer {
        '}' => Some('{'),
        ')' => Some('('),
        ']' => Some('['),
        _ => None,
    }
}

/// The bracket that closes `opener`.
pub fn closer_of(opener: char) -> Option<char> {
    match opener {
        '{' => Some('}'),
        '(' => Some(')'),
        '[' => Some(']'),
        _ => None,
    }
}

/// The bracket the one at `character` is paired with, and whether it comes
/// after it.
pub fn pair_with(character: char) -> Option<(char, bool)> {
    closer_of(character)
        .map(|closer| (closer, true))
        .or_else(|| opener_of(character).map(|opener| (opener, false)))
}

/// Whether typing `character` can dedent the line it is typed on.
pub fn is_closer(character: char) -> bool {
    opener_of(character).is_some()
}

/// Finds the line a closing bracket typed at `line` closes, reading `line`'s
/// text before the caret and then the lines above it, nearest first.
pub struct BracketScan {
    opener: char,
    closer: char,
    syntax: Syntax,
    depth: usize,
    /// One line's brackets, reused from line to line.
    brackets: Vec<char>,
}

impl BracketScan {
    /// `None` where `closer` is no closing bracket, or the text is prose.
    pub fn new(closer: char, syntax: Syntax) -> Option<Self> {
        Some(Self {
            opener: opener_of(closer)?,
            closer,
            syntax: (!syntax.prose).then_some(syntax)?,
            depth: 0,
            brackets: Vec::new(),
        })
    }

    /// Reads one line above the caret. Answers the indentation of the line
    /// holding the matching opening bracket once it is found.
    ///
    /// Brackets in strings and line comments do not count; a string or
    /// block comment spanning lines is read as code.
    pub fn line<'l>(&mut self, line: &'l str) -> Option<&'l str> {
        let (opener, closer) = (self.opener, self.closer);
        self.brackets.clear();
        self.brackets.extend(
            self.syntax
                .code(line)
                .filter(|character| *character == opener || *character == closer),
        );
        for &character in self.brackets.iter().rev() {
            if character == self.closer {
                self.depth += 1;
            } else if character == self.opener {
                if self.depth == 0 {
                    return Some(leading_whitespace(line));
                }
                self.depth -= 1;
            }
        }
        None
    }
}

/// The whitespace that should precede a closing bracket typed after
/// `before`, a line's whitespace before the caret, or `None` to leave it.
///
/// `matching` is the indentation of the line holding the bracket it closes;
/// without one, the line stays where it is. The line only ever moves left.
pub fn closing_indent<'a>(before: &str, matching: &'a str) -> Option<&'a str> {
    if before.is_empty() || leading_whitespace(before).len() != before.len() {
        return None;
    }
    (visual_column(matching) < visual_column(before)).then_some(matching)
}

/// The indentation properties `.editorconfig` files under `root` give the
/// file at `relative`, the nearest file's sections winning.
///
/// Reads only beneath the worktree, following no link, at most
/// [`MAX_EDITORCONFIG_BYTES`] per file, and stops at a file declaring
/// `root = true`. Unreadable files are skipped. Runs in the file worker.
pub fn read_editorconfig(root: &Root, relative: &Path) -> EditorConfig {
    let mut files = Vec::new();
    for directory in relative.parent().into_iter().flat_map(Path::ancestors) {
        let Ok(file) = fs_safety::open_beneath(root, &directory.join(".editorconfig")) else {
            continue;
        };
        let mut text = String::new();
        if file
            .take(MAX_EDITORCONFIG_BYTES + 1)
            .read_to_string(&mut text)
            .is_err()
            || text.len() as u64 > MAX_EDITORCONFIG_BYTES
        {
            continue;
        }
        let Some(target) = relative.strip_prefix(directory).ok().and_then(Path::to_str) else {
            continue;
        };
        let parsed = parse(&text);
        let is_root = parsed.root;
        files.push((parsed, target.to_owned()));
        if is_root {
            break;
        }
    }
    let mut config = EditorConfig::default();
    let mut budget = MAX_SECTIONS;
    // The farthest file first, so nearer ones override it.
    for (file, target) in files.iter().rev() {
        file.apply(target, &mut config, &mut budget);
    }
    config
}

#[derive(Debug, Default)]
struct ConfigFile {
    root: bool,
    sections: Vec<Section>,
}

#[derive(Debug)]
struct Section {
    pattern: String,
    /// Only the indentation properties, keys and values lowercased.
    properties: Vec<(String, String)>,
}

fn parse(text: &str) -> ConfigFile {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut file = ConfigFile::default();
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if let Some(pattern) = line
            .strip_prefix('[')
            .and_then(|line| line.strip_suffix(']'))
        {
            file.sections.push(Section {
                pattern: pattern.to_owned(),
                properties: Vec::new(),
            });
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim().to_ascii_lowercase();
        match file.sections.last_mut() {
            None if key == "root" => file.root = value == "true",
            Some(section)
                if matches!(key.as_str(), "indent_style" | "indent_size" | "tab_width") =>
            {
                section.properties.push((key, value));
            }
            _ => {}
        }
    }
    file
}

impl ConfigFile {
    fn apply(&self, target: &str, config: &mut EditorConfig, budget: &mut usize) {
        for section in &self.sections {
            if section.properties.is_empty() {
                continue;
            }
            let Some(remaining) = budget.checked_sub(1) else {
                return;
            };
            *budget = remaining;
            if !glob_matches(&section.pattern, target) {
                continue;
            }
            for (key, value) in &section.properties {
                let width = || {
                    value
                        .parse::<u8>()
                        .ok()
                        .filter(|width| (1..=16).contains(width))
                };
                match (key.as_str(), value.as_str()) {
                    ("indent_style", "tab") => config.style = Some(Style::Tabs),
                    ("indent_style", "space") => config.style = Some(Style::Spaces),
                    ("indent_style", "unset") => config.style = None,
                    ("indent_size", "tab") => {
                        config.size = None;
                        config.size_is_tab = true;
                    }
                    ("indent_size", "unset") => {
                        config.size = None;
                        config.size_is_tab = false;
                    }
                    ("indent_size", _) => {
                        if let Some(width) = width() {
                            config.size = Some(width);
                            config.size_is_tab = false;
                        }
                    }
                    ("tab_width", "unset") => config.tab_width = None,
                    ("tab_width", _) => {
                        if let Some(width) = width() {
                            config.tab_width = Some(width);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

/// Whether an EditorConfig section `pattern` covers `target`, a path relative
/// to the file's directory with `/` separators.
///
/// The glob becomes a regular expression, which matches in linear time
/// however the pattern is written, and is compiled under a size limit; a
/// pattern that cannot be compiled matches nothing.
fn glob_matches(pattern: &str, target: &str) -> bool {
    let (anchored, pattern) = match pattern.strip_prefix('/') {
        Some(rest) => (true, rest),
        None => (pattern.contains('/'), pattern),
    };
    let chars: Vec<char> = pattern.chars().collect();
    let mut expression = String::from(if anchored { "^" } else { "^(?:.*/)?" });
    if translate(&chars, &mut expression, 0).is_none() {
        return false;
    }
    expression.push('$');
    regex::RegexBuilder::new(&expression)
        .size_limit(1 << 18)
        .build()
        .is_ok_and(|regex| regex.is_match(target))
}

fn push_literal(out: &mut String, character: char) {
    let mut buffer = [0; 4];
    out.push_str(&regex::escape(character.encode_utf8(&mut buffer)));
}

fn push_class_literal(out: &mut String, character: char) {
    if matches!(character, '\\' | ']' | '[' | '^' | '-' | '&' | '~') {
        out.push('\\');
    }
    out.push(character);
}

/// Translates an EditorConfig glob into regular-expression syntax: `*`, `**`,
/// `?`, `[class]`, `[!class]`, `{a,b}`, `{1..9}` and `\` escapes.
fn translate(chars: &[char], out: &mut String, depth: usize) -> Option<()> {
    if depth > 8 {
        return None;
    }
    let mut index = 0;
    while index < chars.len() {
        match chars[index] {
            '\\' if index + 1 < chars.len() => {
                push_literal(out, chars[index + 1]);
                index += 2;
            }
            '*' if chars.get(index + 1) == Some(&'*') => {
                if chars.get(index + 2) == Some(&'/') {
                    out.push_str("(?:.*/)?");
                    index += 3;
                } else {
                    out.push_str(".*");
                    index += 2;
                }
            }
            '*' => {
                out.push_str("[^/]*");
                index += 1;
            }
            '?' => {
                out.push_str("[^/]");
                index += 1;
            }
            '[' => match class(&chars[index + 1..]) {
                Some((expression, length)) => {
                    out.push_str(&expression);
                    index += length + 1;
                }
                None => {
                    push_literal(out, '[');
                    index += 1;
                }
            },
            '{' => match closing_brace(&chars[index + 1..]) {
                Some(length) => {
                    braces(&chars[index + 1..index + 1 + length], out, depth)?;
                    index += length + 2;
                }
                None => {
                    push_literal(out, '{');
                    index += 1;
                }
            },
            character => {
                push_literal(out, character);
                index += 1;
            }
        }
    }
    Some(())
}

/// A character class whose text follows its `[`, and how many characters it
/// spans including its `]`; `None` when it never closes or names a `/`.
fn class(chars: &[char]) -> Option<(String, usize)> {
    let negated = matches!(chars.first(), Some('!' | '^'));
    let start = usize::from(negated);
    // The members, with a `\` escape taken as the character it escapes and
    // marked so an escaped `-` makes no range.
    let mut members: Vec<(char, bool)> = Vec::new();
    let mut end = start;
    loop {
        match *chars.get(end)? {
            ']' => break,
            '\\' => {
                members.push((*chars.get(end + 1)?, true));
                end += 2;
            }
            character => {
                members.push((character, false));
                end += 1;
            }
        }
    }
    if members.is_empty() || members.iter().any(|(character, _)| *character == '/') {
        return None;
    }
    let mut expression = String::from(if negated { "[^/" } else { "[" });
    let mut index = 0;
    while index < members.len() {
        let (low, _) = members[index];
        if members.get(index + 1) == Some(&('-', false)) && index + 2 < members.len() {
            let (high, _) = members[index + 2];
            if low > high {
                return None;
            }
            push_class_literal(&mut expression, low);
            expression.push('-');
            push_class_literal(&mut expression, high);
            index += 3;
        } else {
            push_class_literal(&mut expression, low);
            index += 1;
        }
    }
    expression.push_str(if negated { "]" } else { "&&[^/]]" });
    Some((expression, end + 1))
}

/// The length of a brace group's contents, which follow its `{`, up to its
/// matching `}`.
fn closing_brace(chars: &[char]) -> Option<usize> {
    let mut depth = 0usize;
    let mut index = 0;
    while index < chars.len() {
        match chars[index] {
            '\\' => index += 1,
            '{' => depth += 1,
            '}' if depth == 0 => return Some(index),
            '}' => depth -= 1,
            _ => {}
        }
        index += 1;
    }
    None
}

/// A brace group: alternatives, a numeric range, or, holding neither, the
/// literal braces around its contents.
fn braces(inner: &[char], out: &mut String, depth: usize) -> Option<()> {
    let mut alternatives = Vec::new();
    let mut nesting = 0usize;
    let mut start = 0;
    let mut index = 0;
    while index < inner.len() {
        match inner[index] {
            '\\' => index += 1,
            '{' => nesting += 1,
            '}' => nesting = nesting.saturating_sub(1),
            ',' if nesting == 0 => {
                alternatives.push(&inner[start..index]);
                start = index + 1;
            }
            _ => {}
        }
        index += 1;
    }
    if !alternatives.is_empty() {
        alternatives.push(&inner[start..]);
        out.push_str("(?:");
        for (position, alternative) in alternatives.into_iter().enumerate() {
            if position > 0 {
                out.push('|');
            }
            translate(alternative, out, depth + 1)?;
        }
        out.push(')');
        return Some(());
    }
    let text: String = inner.iter().collect();
    if let Some((low, high)) = text.split_once("..")
        && let (Ok(low), Ok(high)) = (low.parse::<i64>(), high.parse::<i64>())
    {
        let (low, high) = (low.min(high), low.max(high));
        // A range too wide to list matches nothing rather than everything.
        if high.abs_diff(low) > 1000 {
            return None;
        }
        out.push_str("(?:");
        for number in low..=high {
            if number > low {
                out.push('|');
            }
            out.push_str(&regex::escape(&number.to_string()));
        }
        out.push(')');
        return Some(());
    }
    push_literal(out, '{');
    translate(inner, out, depth + 1)?;
    push_literal(out, '}');
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detect(text: &str) -> Option<Detected> {
        let mut detector = Detector::default();
        for line in text.lines() {
            detector.push(line);
        }
        detector.finish()
    }

    const SPACES: Indentation = Indentation {
        tabs: false,
        width: 4,
    };
    const TABS: Indentation = Indentation {
        tabs: true,
        width: 8,
    };

    #[test]
    fn detects_tabs_and_the_space_step() {
        assert_eq!(
            detect("fn a() {\n\tb();\n\tif c {\n\t\td();\n\t}\n}\n"),
            Some(Detected {
                style: Style::Tabs,
                size: None
            })
        );
        let two = "a:\n  b:\n    c: 1\n    d: 2\n  e:\n    f: 3\n";
        assert_eq!(detect(two).unwrap().size, Some(2));
        let four = "fn a() {\n    if b {\n        c();\n    }\n}\nfn d() {\n    e();\n}\n";
        assert_eq!(detect(four).unwrap().size, Some(4));
        // Block comment continuations are aligned by one space, which is
        // not the file's step.
        let commented = "/**\n * one\n * two\n * three\n */\nint a() {\n    return 1;\n}\n";
        assert_eq!(detect(commented).unwrap().size, Some(4));
        // A Markdown `*` bullet is indented, not a comment's continuation.
        let bullets = "* a\n  * b\n    * c\n  * d\n";
        assert_eq!(detect(bullets).unwrap().size, Some(2));
        assert_eq!(detect("no\nindentation\n"), None);
    }

    #[test]
    fn editorconfig_overrides_detection_and_falls_back_to_four_spaces() {
        let detected = Some(Detected {
            style: Style::Spaces,
            size: Some(2),
        });
        assert_eq!(
            Indentation::resolve(EditorConfig::default(), detected),
            Indentation {
                tabs: false,
                width: 2
            }
        );
        let tabs = EditorConfig {
            style: Some(Style::Tabs),
            tab_width: Some(4),
            ..EditorConfig::default()
        };
        assert!(tabs.decides());
        assert_eq!(
            Indentation::resolve(tabs, detected),
            Indentation {
                tabs: true,
                width: 4
            }
        );
        // A size alone keeps the detected style.
        let size = EditorConfig {
            size: Some(3),
            ..EditorConfig::default()
        };
        assert_eq!(Indentation::resolve(size, detected).width, 3);
        assert_eq!(
            Indentation::resolve(EditorConfig::default(), None),
            Indentation::default()
        );
    }

    #[test]
    fn tab_reaches_the_next_stop_and_outdent_returns_to_the_previous_one() {
        assert_eq!(SPACES.insertion(""), "    ");
        assert_eq!(SPACES.insertion("ab"), "  ");
        assert_eq!(SPACES.insertion("\tx"), "   ");
        // A wide character takes two columns.
        assert_eq!(SPACES.insertion("中"), "  ");
        assert_eq!(TABS.insertion("ab"), "\t");
        assert_eq!(SPACES.outdent_len("        x"), 4);
        assert_eq!(SPACES.outdent_len("      x"), 2);
        assert_eq!(SPACES.outdent_len("  x"), 2);
        assert_eq!(SPACES.outdent_len("x"), 0);
        assert_eq!(SPACES.outdent_len("\t\tx"), 1);
        assert_eq!(TABS.outdent_len("    x"), 4);
    }

    #[test]
    fn enter_keeps_indentation_and_opens_a_level_after_a_bracket() {
        assert_eq!(
            line_break("    let a = 1;", "", SPACES, Syntax::default()),
            LineBreak {
                keep: 14,
                inserted: "\n    ".into(),
                caret: 5
            }
        );
        assert_eq!(
            line_break("    if a {", "", SPACES, Syntax::default()).inserted,
            "\n        "
        );
        assert_eq!(
            line_break("\tcall(", "", TABS, Syntax::default()).inserted,
            "\n\t\t"
        );
        // Between a bracket pair, the closing one moves to its own line.
        let between = line_break("    fn a() {", "}", SPACES, Syntax::default());
        assert_eq!(between.inserted, "\n        \n    ");
        assert_eq!(between.caret, 9);
        // Whitespace after an opener is dropped and a blank indented line is
        // left empty; other trailing whitespace, such as a Markdown line
        // break, stays.
        assert_eq!(
            line_break("    a {  ", "", SPACES, Syntax::default()).keep,
            7
        );
        assert_eq!(
            line_break("    a;   ", "", SPACES, Syntax::default()).keep,
            9
        );
        assert_eq!(line_break("line  ", "", SPACES, Syntax::default()).keep, 6);
        assert_eq!(line_break("    ", "", SPACES, Syntax::default()).keep, 0);
        assert_eq!(
            line_break("    ", "", SPACES, Syntax::default()).inserted,
            "\n    "
        );
        // Before the indentation's end the new line keeps only what was
        // before the caret.
        assert_eq!(
            line_break("  ", "  x", SPACES, Syntax::default()).inserted,
            "\n  "
        );
        assert_eq!(
            line_break("a = {'b':", "", SPACES, Syntax::default()).inserted,
            "\n"
        );
        // Brackets in strings and comments are not code.
        let rust = Syntax::for_token("rs");
        assert_eq!(
            line_break("    let a = \"{\";", "", SPACES, rust).inserted,
            "\n    "
        );
        assert_eq!(
            line_break("    a(); // see (b", "", SPACES, rust).inserted,
            "\n    "
        );
        assert_eq!(
            line_break("    if a { // why", "", SPACES, rust).inserted,
            "\n        "
        );
        // Markdown's brackets are prose.
        assert_eq!(
            line_break("- [", "", SPACES, Syntax::for_token("md")).inserted,
            "\n"
        );
    }

    #[test]
    fn a_python_colon_opens_a_block_only_where_it_ends_a_statement() {
        let python = Syntax::for_token("py");
        let opens = |before: &str| {
            line_break(before, "", SPACES, python).inserted
                == format!("\n{}    ", leading_whitespace(before))
        };
        assert!(opens("def a():"));
        assert!(opens("    if a and b:  # why"));
        assert!(opens("class A(B):"));
        assert!(!opens("x = 1  # TODO:"), "a colon in a comment");
        assert!(!opens("x = a[1:"), "a slice");
        assert!(!opens("d = {'a':"), "a dictionary");
        assert!(!opens("f = lambda:"));
        assert!(!opens("s = 'a:'"), "a colon in a string");
        assert_eq!(
            line_break("a:", "", SPACES, Syntax::default()).inserted,
            "\n",
            "outside Python"
        );
    }

    #[test]
    fn closing_bracket_returns_to_the_line_it_closes() {
        let mut scan = BracketScan::new('}', Syntax::for_token("rs")).unwrap();
        assert_eq!(scan.line("        call(a);"), None);
        assert_eq!(scan.line("        if b { c(); }"), None);
        assert_eq!(scan.line("    fn a() {"), Some("    "));
        // Brackets in strings, character literals and comments are not
        // code, and a lifetime is no string.
        let mut scan = BracketScan::new('}', Syntax::for_token("rs")).unwrap();
        assert_eq!(scan.line("        let a = \"}\"; // }"), None);
        assert_eq!(scan.line("        let b = '{';"), None);
        assert_eq!(scan.line("    fn a<'a>(x: &'a str) {"), Some("    "));
        let mut scan = BracketScan::new(')', Syntax::for_token("py")).unwrap();
        assert_eq!(scan.line("    s = 'it(' + \"(\"  # ("), None);
        assert_eq!(scan.line("call("), Some(""));
        assert!(BracketScan::new(')', Syntax::for_token("md")).is_none());

        assert_eq!(closing_indent("        ", "    "), Some("    "));
        // Never further right, and never after text.
        assert_eq!(closing_indent("    ", "    "), None);
        assert_eq!(closing_indent("  ", "    "), None);
        assert_eq!(closing_indent("    a", ""), None);
        assert_eq!(closing_indent("", ""), None);
    }

    #[test]
    fn editorconfig_globs() {
        for (pattern, target, expected) in [
            ("*", "src/a.rs", true),
            ("*.rs", "src/deep/a.rs", true),
            ("*.rs", "a.rsx", false),
            ("*.{js,py}", "lib/a.py", true),
            ("*.{js,py}", "lib/a.rs", false),
            ("{package.json,.travis.yml}", "package.json", true),
            ("src/*.rs", "src/a.rs", true),
            ("src/*.rs", "src/deep/a.rs", false),
            ("src/*.rs", "lib/src/a.rs", false),
            ("/src/**.rs", "src/deep/a.rs", true),
            ("src/**/a.rs", "src/a.rs", true),
            ("[ab].rs", "a.rs", true),
            ("[!ab].rs", "a.rs", false),
            ("[!ab].rs", "c.rs", true),
            ("[a-c].rs", "b.rs", true),
            ("?.rs", "é.rs", true),
            ("file{1..3}.txt", "file2.txt", true),
            ("file{1..3}.txt", "file4.txt", false),
            ("{single}.rs", "{single}.rs", true),
            ("a\\*.rs", "a*.rs", true),
            ("a\\*.rs", "ab.rs", false),
            ("Makefile", "sub/Makefile", true),
            // Characters the regular expression gives a meaning to in a
            // class stay literal.
            ("[&~]x", "&x", true),
            ("[a&&b]x", "bx", true),
            ("[a&&b]x", "&x", true),
            ("[a&&b]x", "cx", false),
            ("[\\]]x", "]x", true),
            ("[a\\-c]x", "-x", true),
            ("[a\\-c]x", "bx", false),
            ("[.-]x", "-x", true),
            ("[.-]x", "ax", false),
            ("[*]x", "*x", true),
            ("[*]x", "ax", false),
        ] {
            assert_eq!(
                glob_matches(pattern, target),
                expected,
                "{pattern} {target}"
            );
        }
    }

    #[test]
    fn hostile_globs_finish_quickly() {
        let pattern = "*a".repeat(40) + "b";
        let target = "a".repeat(200);
        let started = std::time::Instant::now();
        assert!(!glob_matches(&pattern, &target));
        assert!(!glob_matches("{1..99999999}", "5"));
        // A range whose width overflows is as wide as any other.
        assert!(!glob_matches(
            "{-9000000000000000000..9000000000000000000}",
            "5"
        ));
        assert!(glob_matches("{1..1000}.txt", "999.txt"));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn nearer_editorconfig_overrides_and_root_stops_the_search() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        std::fs::create_dir_all(path.join("repo/src")).unwrap();
        std::fs::write(path.join(".editorconfig"), "[*]\nindent_size = 7\n").unwrap();
        std::fs::write(
            path.join("repo/.editorconfig"),
            "root = true\n[*]\nindent_style = tab\ntab_width = 4\n[*.md]\nindent_style = space\n",
        )
        .unwrap();
        std::fs::write(
            path.join("repo/src/.editorconfig"),
            "[*.rs]\nindent_style = space\nindent_size = 2\n",
        )
        .unwrap();
        let root = Root::open(&path.join("repo")).unwrap();
        assert_eq!(
            read_editorconfig(&root, Path::new("src/a.rs")),
            EditorConfig {
                style: Some(Style::Spaces),
                size: Some(2),
                size_is_tab: false,
                tab_width: Some(4),
            }
        );
        let config = read_editorconfig(&root, Path::new("b.txt"));
        assert_eq!(config.style, Some(Style::Tabs));
        assert_eq!(config.size, None, "the parent above root = true was read");
        assert_eq!(
            read_editorconfig(&root, Path::new("README.md")).style,
            Some(Style::Spaces)
        );
        // The worktree's own root is as far as the search goes even without
        // `root = true`.
        let root = Root::open(&path.join("repo/src")).unwrap();
        assert_eq!(
            read_editorconfig(&root, Path::new("c.py")),
            EditorConfig::default()
        );
    }
}
