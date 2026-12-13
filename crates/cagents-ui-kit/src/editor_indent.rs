//! How a document indents, and the text Tab, Shift+Tab, Enter and a typed
//! closing bracket produce with it.
//!
//! A document's indentation comes from its `.editorconfig` when that says,
//! otherwise from its own lines, otherwise four spaces. The EditorConfig is
//! read by the file worker alongside the file ([`read_editorconfig`]); the
//! lines are read once when the buffer opens, and again only while they have
//! not shown any indentation ([`Detector`]). Nothing here walks the whole
//! buffer per keystroke.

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

/// The column `text` ends at as drawn, with tabs reaching the next tab stop.
pub fn visual_column(text: &str) -> usize {
    text.chars().fold(0, |column, character| {
        if character == '\t' {
            column + TAB_DISPLAY_WIDTH - column % TAB_DISPLAY_WIDTH
        } else {
            column + 1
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
}

impl Detector {
    pub fn push(&mut self, line: &str) {
        let indentation = leading_whitespace(line);
        let rest = &line[indentation.len()..];
        if rest.is_empty() {
            return;
        }
        if indentation.starts_with('\t') {
            self.tab_lines += 1;
            return;
        }
        let spaces = indentation.bytes().take_while(|byte| *byte == b' ').count();
        // A block comment's continuation (` * text`) is aligned, not
        // indented.
        if rest.starts_with('*') {
            return;
        }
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
/// after an opening bracket (or, where `colon_opens`, a colon). Between a
/// bracket and the bracket that closes it, the closing one moves to a line
/// of its own at the outer level. A line holding only indentation before the
/// break is left empty, and whitespace after an opening bracket is dropped;
/// other trailing whitespace stays.
pub fn line_break(
    before: &str,
    after: &str,
    indentation: Indentation,
    colon_opens: bool,
) -> LineBreak {
    let indent = leading_whitespace(before);
    let trimmed = before.trim_end_matches([' ', '\t']).len();
    let opener = before[..trimmed]
        .chars()
        .next_back()
        .filter(|last| matches!(last, '{' | '(' | '[') || (colon_opens && *last == ':'));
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

fn closer_of(opener: char) -> Option<char> {
    match opener {
        '{' => Some('}'),
        '(' => Some(')'),
        '[' => Some(']'),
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

/// Whether typing `character` can dedent the line it is typed on.
pub fn is_closer(character: char) -> bool {
    opener_of(character).is_some()
}

/// Finds the line a closing bracket typed at `line` closes, reading `line`'s
/// text before the caret and then the lines above it, nearest first.
pub struct BracketScan {
    opener: char,
    closer: char,
    depth: usize,
}

impl BracketScan {
    pub fn new(closer: char) -> Option<Self> {
        Some(Self {
            opener: opener_of(closer)?,
            closer,
            depth: 0,
        })
    }

    /// Reads one line above the caret. Answers the indentation of the line
    /// holding the matching opening bracket once it is found.
    ///
    /// Brackets are counted as written, strings and comments included,
    /// which is right for the code people type closing brackets into.
    pub fn line<'l>(&mut self, line: &'l str) -> Option<&'l str> {
        for character in line.chars().rev() {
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
/// `matching` is the indentation of the line holding the bracket it closes,
/// when that was found. Without one the line loses one level. The line only
/// ever moves left.
pub fn closing_indent<'a>(
    before: &'a str,
    matching: Option<&'a str>,
    indentation: Indentation,
) -> Option<&'a str> {
    if before.is_empty() || leading_whitespace(before).len() != before.len() {
        return None;
    }
    let target = matching.unwrap_or_else(|| &before[indentation.outdent_len(before)..]);
    (visual_column(target) < visual_column(before)).then_some(target)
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
    let end = start
        + chars[start..]
            .iter()
            .position(|character| *character == ']')?;
    let members = &chars[start..end];
    if members.is_empty() || members.contains(&'/') {
        return None;
    }
    let mut expression = String::from(if negated { "[^/" } else { "[" });
    let mut index = 0;
    while index < members.len() {
        if members.get(index + 1) == Some(&'-') && index + 2 < members.len() {
            if members[index] > members[index + 2] {
                return None;
            }
            push_class_literal(&mut expression, members[index]);
            expression.push('-');
            push_class_literal(&mut expression, members[index + 2]);
            index += 3;
        } else {
            push_class_literal(&mut expression, members[index]);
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
            line_break("    let a = 1;", "", SPACES, false),
            LineBreak {
                keep: 14,
                inserted: "\n    ".into(),
                caret: 5
            }
        );
        assert_eq!(
            line_break("    if a {", "", SPACES, false).inserted,
            "\n        "
        );
        assert_eq!(line_break("\tcall(", "", TABS, false).inserted, "\n\t\t");
        // Between a bracket pair, the closing one moves to its own line.
        let between = line_break("    fn a() {", "}", SPACES, false);
        assert_eq!(between.inserted, "\n        \n    ");
        assert_eq!(between.caret, 9);
        // Whitespace after an opener is dropped and a blank indented line is
        // left empty; other trailing whitespace, such as a Markdown line
        // break, stays.
        assert_eq!(line_break("    a {  ", "", SPACES, false).keep, 7);
        assert_eq!(line_break("    a;   ", "", SPACES, false).keep, 9);
        assert_eq!(line_break("line  ", "", SPACES, false).keep, 6);
        assert_eq!(line_break("    ", "", SPACES, false).keep, 0);
        assert_eq!(line_break("    ", "", SPACES, false).inserted, "\n    ");
        // Before the indentation's end the new line keeps only what was
        // before the caret.
        assert_eq!(line_break("  ", "  x", SPACES, false).inserted, "\n  ");
        assert_eq!(line_break("def a():", "", SPACES, true).inserted, "\n    ");
        assert_eq!(line_break("a = {'b':", "", SPACES, false).inserted, "\n");
    }

    #[test]
    fn closing_bracket_returns_to_the_line_it_closes() {
        let mut scan = BracketScan::new('}').unwrap();
        assert_eq!(scan.line("        call(a);"), None);
        assert_eq!(scan.line("        if b { c(); }"), None);
        assert_eq!(scan.line("    fn a() {"), Some("    "));
        assert_eq!(
            closing_indent("        ", Some("    "), SPACES),
            Some("    ")
        );
        assert_eq!(closing_indent("        ", None, SPACES), Some("    "));
        // Never further right, and never after text.
        assert_eq!(closing_indent("    ", Some("    "), SPACES), None);
        assert_eq!(closing_indent("  ", Some("    "), SPACES), None);
        assert_eq!(closing_indent("    a", None, SPACES), None);
        assert_eq!(closing_indent("", None, SPACES), None);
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
