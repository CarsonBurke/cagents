//! Says the same as a grammar's pattern in words that suit the engine.

use std::borrow::Cow;

/// What a stretch of a pattern is, as far as anything here asks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Part {
    /// `(`, with what tells its kind of group from others, as in `(?i:`.
    Open,
    /// `)`
    Close,
    /// `|`
    Or,
    /// Flags for what follows, as in `(?x)`.
    Flags,
    /// A character class with all that is in it.
    Class,
    /// `\` with what follows it, as in `\b` or `\x{2019}`.
    Escape,
    /// A comment, or white space in extended mode.
    Blank,
    Char,
}

/// Takes a pattern apart. Put together again, the parts are the pattern.
pub(crate) struct Parts<'p> {
    rest: &'p str,
    /// Whether extended mode is on, for the pattern and each open group.
    extended: Vec<bool>,
}

impl<'p> Parts<'p> {
    pub(crate) fn of(pattern: &'p str) -> Self {
        Self {
            rest: pattern,
            extended: vec![false],
        }
    }
}

impl<'p> Iterator for Parts<'p> {
    type Item = (Part, &'p str);

    fn next(&mut self) -> Option<Self::Item> {
        let text = self.rest;
        let to_end = |end: Option<usize>| end.unwrap_or(text.len());
        let extended = *self.extended.last()?;
        let (part, len) = match text.chars().next()? {
            '\\' => (Part::Escape, escape_len(text)),
            '[' => (Part::Class, class_len(text)),
            '#' if extended => (Part::Blank, to_end(text.find('\n'))),
            ' ' | '\r' | '\n' | '\t' if extended => (Part::Blank, 1),
            '(' if text.starts_with("(?#") => {
                (Part::Blank, to_end(text.find(')').map(|end| end + 1)))
            }
            '(' => {
                let flags = flags(text);
                let extended = match flags.and_then(|flags| Some((flags, flags.find('x')?))) {
                    Some((flags, at)) => !flags[..at].contains('-'),
                    None => extended,
                };
                match flags {
                    Some(flags) if text[flags.len()..].starts_with(')') => {
                        *self.extended.last_mut()? = extended;
                        (Part::Flags, flags.len() + 1)
                    }
                    _ => {
                        self.extended.push(extended);
                        let kind = ["(?:", "(?=", "(?!", "(?>", "(?~", "(?<=", "(?<!"]
                            .into_iter()
                            .find(|kind| text.starts_with(kind));
                        let len = flags.map_or(1, |flags| flags.len() + 1);
                        (Part::Open, kind.map_or(len, str::len))
                    }
                }
            }
            ')' => {
                if self.extended.len() > 1 {
                    self.extended.pop();
                }
                (Part::Close, 1)
            }
            '|' => (Part::Or, 1),
            char => (Part::Char, char.len_utf8()),
        };
        let (text, rest) = text.split_at(len);
        self.rest = rest;
        Some((part, text))
    }
}

/// `(?` and the flags after it, if `text` begins with some.
fn flags(text: &str) -> Option<&str> {
    let end = 2 + text
        .strip_prefix("(?")?
        .find(|char| !matches!(char, 'i' | 'm' | 'R' | 's' | 'U' | 'x' | 'u' | '-'))?;
    (end > 2 && text[end..].starts_with([')', ':'])).then(|| &text[..end])
}

/// The length of the escape `text` begins with.
fn escape_len(text: &str) -> usize {
    let mut chars = text[1..].chars();
    let len = 1 + chars.next().map_or(0, char::len_utf8);
    if matches!(&text[1..len], "p" | "P" | "x" | "u") && chars.next() == Some('{') {
        text.find('}').map_or(text.len(), |end| end + 1)
    } else {
        len
    }
}

/// The length of the character class `text` begins with.
fn class_len(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut at = 1 + usize::from(bytes.get(1) == Some(&b'^'));
    at += usize::from(bytes.get(at) == Some(&b']'));
    let mut depth = 1;
    while let Some(byte) = bytes.get(at) {
        at += 1;
        match byte {
            b'\\' => at += 1,
            b'[' => depth += 1,
            b']' => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            break;
        }
    }
    at.min(text.len())
}

/// Whether `text` names a group by its number, which a grammar does for what
/// the groups of an earlier match held.
pub(crate) fn refers(text: &str) -> bool {
    let mut escaped = false;
    text.chars().any(|char| {
        let refers = escaped && char.is_ascii_digit();
        escaped = char == '\\' && !escaped;
        refers
    })
}

/// Spells out how far flags reach that are set in the middle of a branch.
///
/// In `a(?x)b|c`, Oniguruma has the flag hold for `b|c` and lets either follow
/// `a`. So does fancy-regex since 0.22, where it used to match `ab` or `c`,
/// and the bundled grammars were made for that: with the other reading, the
/// one for makefiles no longer finds a variable whose value has a colon.
pub(crate) fn flags_spelled_out(pattern: &str) -> Cow<'_, str> {
    /// What is known of a group, or of the pattern as a whole.
    #[derive(Default)]
    struct Level<'p> {
        /// This branch has begun.
        begun: bool,
        /// The flags set since, each written as a group that is still open.
        flags: Vec<&'p str>,
    }

    if !pattern.contains("(?") || !pattern.contains('|') {
        return Cow::Borrowed(pattern);
    }
    let mut levels = vec![Level::default()];
    let mut spelled = String::with_capacity(pattern.len() + 16);
    let mut differs = false;
    let mut in_comment = false;
    for (part, text) in Parts::of(pattern) {
        let level = levels.last_mut().expect("the pattern's own level");
        in_comment = part == Part::Blank && text.starts_with('#');
        match part {
            Part::Flags if level.begun => {
                let flags = &text[..text.len() - 1];
                spelled.push_str(flags);
                spelled.push(':');
                level.flags.push(flags);
                continue;
            }
            Part::Or | Part::Close => spelled.extend(level.flags.iter().map(|_| ')')),
            _ => {}
        }
        spelled.push_str(text);
        match part {
            Part::Or => {
                differs |= !level.flags.is_empty();
                for flags in level.flags.drain(..) {
                    spelled.push_str(flags);
                    spelled.push(')');
                }
                level.begun = false;
            }
            Part::Close => {
                if levels.len() > 1 {
                    levels.pop();
                }
            }
            Part::Flags | Part::Blank => {}
            Part::Open | Part::Class | Part::Escape | Part::Char => {
                level.begun = true;
                if part == Part::Open {
                    levels.push(Level::default());
                }
            }
        }
    }
    if !differs {
        return Cow::Borrowed(pattern);
    }
    let level = levels.last().expect("the pattern's own level");
    if in_comment && !level.flags.is_empty() {
        spelled.push('\n');
    }
    spelled.extend(level.flags.iter().map(|_| ')'));
    Cow::Owned(spelled)
}

/// Stands for all that isn't ASCII, in a pattern for text that is.
const BEYOND: &str = r"\xFF";

/// The pattern as it reads for text that is ASCII alone, without the tables of
/// Unicode, which are most of what a pattern costs to compile. `None` if it
/// uses something this knows no such reading of.
pub(crate) fn for_ascii(pattern: &str) -> Option<String> {
    let mut read = String::with_capacity(pattern.len());
    let mut folds = false;
    let mut beyond = false;
    for (part, text) in Parts::of(pattern) {
        match part {
            Part::Class => {
                let mut rest = text;
                while !rest.is_empty() {
                    let len = match rest.chars().next() {
                        Some('\\') => escape_len(rest),
                        char => char.map_or(0, char::len_utf8),
                    };
                    let (item, after) = rest.split_at(len);
                    let item_read = item_for_ascii(item)?;
                    beyond |= item_read == BEYOND;
                    read.push_str(item_read);
                    rest = after;
                }
            }
            Part::Escape | Part::Char => match item_for_ascii(text)? {
                BEYOND => {
                    beyond = true;
                    read.push('[');
                    read.push_str(BEYOND);
                    read.push(']');
                }
                item => read.push_str(item),
            },
            // What a comment says doesn't matter, but that one is there may.
            Part::Blank if text.starts_with('#') => read.push('#'),
            Part::Blank if text.starts_with('(') => read.push_str("(?#)"),
            Part::Flags | Part::Open => {
                folds |= text.starts_with("(?") && text.contains('i');
                read.push_str(text);
            }
            Part::Blank | Part::Or | Part::Close => read.push_str(text),
        }
    }
    // Two characters beyond ASCII, `ſ` and the sign for kelvin, are an `s` and
    // a `k` where case doesn't matter.
    (!(folds && beyond)).then_some(read)
}

/// What an escape or a character matches of ASCII.
fn item_for_ascii(item: &str) -> Option<&str> {
    if let Some(name) = item.strip_prefix(r"\p") {
        return named_for_ascii(name.strip_prefix('{')?.strip_suffix('}')?);
    }
    if let Some(code) = item.strip_prefix(r"\x{") {
        let code = u32::from_str_radix(code.strip_suffix('}')?, 16).ok()?;
        return Some(if code < 0x80 { item } else { BEYOND });
    }
    if item.starts_with(r"\P") || item.starts_with(r"\u") {
        return None;
    }
    Some(if item.is_ascii() { item } else { BEYOND })
}

/// The ASCII characters in the classes of Unicode that the bundled grammars
/// name.
fn named_for_ascii(name: &str) -> Option<&'static str> {
    Some(match name {
        "Alpha" | "L" => "[A-Za-z]",
        "Lu" => "[A-Z]",
        "Ll" => "[a-z]",
        "N" | "Nd" => "[0-9]",
        "Pc" => "[_]",
        "S" => "[$+<=>^`|~]",
        "Sm" => "[+<=>|~]",
        "Lo" | "Lt" | "M" | "Mc" | "Mn" | "Nl" | "So" => BEYOND,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use regex_syntax::hir::{Class, HirKind};

    #[test]
    fn flags_in_the_middle_of_a_branch_end_with_it() {
        for (pattern, spelled) in [
            ("a(?x)b|c", "a(?x:b)|(?x)c"),
            ("a(?x)b|c|d", "a(?x:b)|(?x)c|d"),
            ("a(?x)b(?i)c|d", "a(?x:b(?i:c))|(?x)(?i)d"),
            ("(z(?i)b|c)|d", "(z(?i:b)|(?i)c)|d"),
            ("(?:a(?i)b|c)d(?x)e|f", "(?:a(?i:b)|(?i)c)d(?x:e)|(?x)f"),
            (
                "(?x) a (?i) b |c(?-x) # d",
                "(?x) a (?i: b )|(?i)c(?-x: # d)",
            ),
            ("a(?x)b|c(?i)d # e", "a(?x:b)|(?x)c(?i:d # e\n)"),
        ] {
            assert_eq!(flags_spelled_out(pattern), spelled);
        }
        for alike in [
            "(?x)a|b",
            "a|(?i)b|c",
            "(?:(?i)a|b)c",
            "(?:a|b)(?i)c",
            "a(?i:b)|c",
            "a[(?x)]b|c",
            "a\\(?x)b|c",
            "(?x) # a(?i)b\n c|d",
            "a(?x)b(?:c|d)",
        ] {
            assert_eq!(flags_spelled_out(alike), alike);
        }
    }

    #[test]
    fn a_group_is_named_by_an_escaped_digit() {
        for names in [r"\1", r"[^\2]", r"\\\3", r"a\\b\0"] {
            assert!(refers(names), "{names}");
        }
        for names_none in ["1", r"\\1", r"\x31", r"[\\0-9]", r"\"] {
            assert!(!refers(names_none), "{names_none}");
        }
    }

    #[test]
    fn a_pattern_for_ascii_names_nothing_else() {
        for (pattern, read) in [
            (r"\b[\p{Lu}_][\p{L}\p{N}]*", r"\b[[A-Z]_][[A-Za-z][0-9]]*"),
            (r"\p{Pc}\p{Mn}?", r"[_][\xFF]?"),
            (r"[a\x{200C}-\x{200D}]|\x{e9}", r"[a\xFF-\xFF]|[\xFF]"),
            (r"[\]é]é\\u\x{41}", r"[\]\xFF][\xFF]\\u\x{41}"),
            ("(?x) a # é (\n b(?#é)[#]", "(?x) a #\n b(?#)[#]"),
            ("(?:(?x)#é\n)#a", "(?:(?x)#\n)#a"),
        ] {
            assert_eq!(for_ascii(pattern).as_deref(), Some(read));
        }
        for unknown in [
            r"\P{L}",
            r"\pL",
            r"\p{Greek}",
            r"\u00e9",
            "(?i)[é]",
            "a(?xi:é)",
        ] {
            assert_eq!(for_ascii(unknown), None, "{unknown}");
        }
    }

    #[test]
    fn named_classes_hold_the_ascii_characters_they_should() {
        let ascii = |class: &str, unicode| -> Vec<u8> {
            let hir = regex_syntax::ParserBuilder::new()
                .unicode(unicode)
                .utf8(unicode)
                .build()
                .parse(class)
                .unwrap();
            let holds = |byte: u8| match hir.kind() {
                HirKind::Class(Class::Unicode(class)) => class
                    .ranges()
                    .iter()
                    .any(|range| (range.start()..=range.end()).contains(&char::from(byte))),
                HirKind::Class(Class::Bytes(class)) => class
                    .ranges()
                    .iter()
                    .any(|range| (range.start()..=range.end()).contains(&byte)),
                HirKind::Literal(literal) => *literal.0 == [byte],
                kind => panic!("{class} is {kind:?}"),
            };
            (0..0x80).filter(|byte| holds(*byte)).collect()
        };
        for name in [
            "Alpha", "L", "Lu", "Ll", "Lt", "Lo", "N", "Nd", "Nl", "Pc", "S", "Sm", "So", "M",
            "Mc", "Mn",
        ] {
            assert_eq!(
                ascii(named_for_ascii(name).unwrap(), false),
                ascii(&format!(r"\p{{{name}}}"), true),
                "{name}"
            );
        }
    }
}
