//! Plain one-line summaries, prepared with the message rather than per frame.

use crate::chat::{ItemContent, cut_markdown};
use pulldown_cmark::{Event, Options, Parser, TagEnd};
use std::borrow::Cow;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Preview {
    pub first: String,
    pub latest: String,
}

impl Preview {
    pub fn of(content: &ItemContent) -> Option<Self> {
        match content {
            ItemContent::Text {
                text,
                thinking: true,
                ..
            } => Some(Self::new(text)),
            _ => None,
        }
    }

    pub fn new(text: &str) -> Self {
        if redacted(text) {
            return Self::default();
        }
        let first = text
            .lines()
            .find_map(|line| plain_line(line, PREVIEW_CHARS))
            .unwrap_or_default();
        let latest = text
            .lines()
            .rev()
            .find_map(|line| plain_line(line, PREVIEW_CHARS))
            .unwrap_or_default();
        Self { first, latest }
    }

    pub fn retained_bytes(&self) -> usize {
        self.first.capacity() + self.latest.capacity()
    }
}

/// Claude's canonical placeholder for a redacted_thinking block.
fn redacted(text: &str) -> bool {
    text.trim() == "[Redacted thinking]"
}

/// Whether `content` is reasoning with nothing a reader can read. Claude
/// usually sends a thinking block as only its signature, or redacts it, and
/// Codex can send an empty summary. Such a thought is time spent working,
/// which the working indicator and its group's duration already tell, and
/// not a row of its own.
pub fn contentless(content: &ItemContent) -> bool {
    match content {
        ItemContent::Text {
            text,
            thinking: true,
            ..
        } => {
            redacted(text)
                || !text
                    .lines()
                    .any(|line| plain_line(line, PREVIEW_CHARS).is_some())
        }
        _ => false,
    }
}

// More than any visible row can show; expanded prose keeps the full source.
const PREVIEW_CHARS: usize = 1024;

/// How many of a line's words [`one_line`] says: more than any tab, row or
/// tooltip that shows one line of a prompt has room for.
const ONE_LINE_CHARS: usize = 512;

/// How much of a line [`one_line`] reads for its markdown: well past what it
/// says, to where most long commands and addresses end, so the words after
/// one are said too.
const ONE_LINE_SOURCE_CHARS: usize = 4096;

/// `line`, one line of a prompt or a name, as the words it says, for a place
/// that shows it on one line rather than rendered: inline code, emphasis,
/// links and heading, quote or list marks give up their markers, so a task
/// that asks to run `make check` reads as the words. Words that only look
/// like markup, such as `snake_case` or `2 * 3`, stay as written. Lines
/// after the first, if any, follow it after a space.
///
/// Tabs and rows name things by such lines while they draw, so a line with
/// nothing markdown could read differently is borrowed without parsing, and
/// a long one is parsed only up to a bound. A line made of markers alone,
/// such as a rule, stays as written.
pub fn one_line(line: &str) -> Cow<'_, str> {
    let line = line.trim();
    // Punctuation that starts no inline markup and, after a letter, no block.
    const INERT: &[u8] = b",.:;'\"?()/%@$=";
    if !line.starts_with(|first: char| first.is_ascii_digit())
        && line.chars().all(|ch| {
            !line_break(ch) && (!ch.is_ascii_punctuation() || INERT.contains(&(ch as u8)))
        })
    {
        return Cow::Borrowed(line);
    }
    let end = line
        .char_indices()
        .nth(ONE_LINE_SOURCE_CHARS)
        .map_or(line.len(), |(end, _)| end);
    let source = cut_markdown::cut(line, end);
    let parsed = plain_line(&source, ONE_LINE_SOURCE_CHARS);
    let words = parsed.as_deref().unwrap_or(&source);
    let mut cut = end < line.len();
    if !cut && words.chars().nth(ONE_LINE_CHARS).is_none() && !words.contains(line_break) {
        return parsed.map_or(Cow::Borrowed(line), Cow::Owned);
    }
    let mut words = words
        .split(line_break)
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if let Some((end, _)) = words.char_indices().nth(ONE_LINE_CHARS) {
        words.truncate(end);
        cut = true;
    }
    if cut {
        words.push('…');
    }
    Cow::Owned(words)
}

fn line_break(ch: char) -> bool {
    matches!(ch, '\n' | '\r' | '\u{85}' | '\u{2028}' | '\u{2029}')
}

/// `line` without its markdown's markers, up to `limit` characters.
fn plain_line(line: &str, limit: usize) -> Option<String> {
    if line.chars().all(|character| {
        character.is_whitespace() || matches!(character, '*' | '_' | '#' | '>' | '-' | '`')
    }) {
        return None;
    }
    let mut plain = String::new();
    let mut remaining = limit;
    for event in Parser::new_ext(line.trim(), Options::ENABLE_STRIKETHROUGH) {
        match event {
            Event::Text(text) | Event::Code(text) | Event::Html(text) | Event::InlineHtml(text) => {
                for character in text.chars().take(remaining) {
                    plain.push(character);
                    remaining -= 1;
                }
            }
            Event::SoftBreak | Event::HardBreak => {
                plain.push(' ');
                remaining -= 1;
            }
            // Blocks that follow one another read as words apart.
            Event::End(
                TagEnd::Paragraph
                | TagEnd::Heading(_)
                | TagEnd::BlockQuote(_)
                | TagEnd::CodeBlock
                | TagEnd::HtmlBlock
                | TagEnd::Item
                | TagEnd::TableCell,
            ) if !plain.is_empty() && !plain.ends_with(' ') => {
                plain.push(' ');
                remaining -= 1;
            }
            _ => {}
        }
        if remaining == 0 {
            break;
        }
    }
    let plain = plain.trim();
    (!plain.is_empty()).then(|| plain.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previews_choose_readable_first_and_latest_lines_without_markdown() {
        let preview = Preview::new(
            "\n# **Checking permissions**\n\n> - Retry the `probe` with [new settings](https://example.test).\n\n",
        );
        assert_eq!(preview.first, "Checking permissions");
        assert_eq!(preview.latest, "Retry the probe with new settings.");
        assert_eq!(Preview::new("***\n\n**A thought**\n___").first, "A thought");
        assert_eq!(
            Preview::new("Inspect Option<String>").first,
            "Inspect Option<String>"
        );
        assert_eq!(
            Preview::new("Keep snake_case and 2 * 3").first,
            "Keep snake_case and 2 * 3"
        );
        assert_eq!(
            Preview::new("  ~~Old~~ **new** &amp; useful  ").latest,
            "Old new & useful"
        );
    }

    #[test]
    fn one_line_reads_a_prompt_as_its_words() {
        for (line, words) in [
            (
                "Run `make check` in the project and report whether it passes.",
                "Run make check in the project and report whether it passes.",
            ),
            (
                "## **Audit** the [release notes](https://example.test)",
                "Audit the release notes",
            ),
            ("> - Retry the `probe`", "Retry the probe"),
            ("1. Fix `parse_args`", "Fix parse_args"),
            ("Keep snake_case and 2 * 3", "Keep snake_case and 2 * 3"),
            (
                "Inspect Option<String> & Vec<u8>",
                "Inspect Option<String> & Vec<u8>",
            ),
            (
                "  Review the change: does it hold?  ",
                "Review the change: does it hold?",
            ),
            ("---", "---"),
            (
                "Fix the probe\n\nthen *report*",
                "Fix the probe then report",
            ),
            ("- Retry it\n- Say why", "Retry it Say why"),
            (
                "```sh\nprintf one\nprintf two\n```",
                "printf one printf two",
            ),
            ("---\n---", "--- ---"),
            ("Check&#10;then report", "Check then report"),
            ("Check\u{2028}then report", "Check then report"),
            ("Check 思考 and 🚀 launch", "Check 思考 and 🚀 launch"),
            ("AT&amp;T \\*not emphasis\\*", "AT&T *not emphasis*"),
        ] {
            assert_eq!(one_line(line), words, "{line:?}");
        }
        // Several lines read as one, never as they break.
        assert!(matches!(one_line("Fix it\nthen say so"), Cow::Owned(_)));
        assert_eq!(one_line("Fix it\nthen say so"), "Fix it then say so");
        // Plain words are borrowed as they are, however long.
        let plain = "Review the release checklist and verify its evidence. ".repeat(512);
        assert!(matches!(one_line(&plain), Cow::Borrowed(_)));
        // A long line of markdown is cut, and says it goes on.
        let long = format!("Run `make check` {}", "and then the rest ".repeat(2_000));
        let shown = one_line(&long);
        assert!(shown.starts_with("Run make check and then"), "{shown}");
        assert!(shown.ends_with('…'), "{shown}");
        assert!(shown.chars().count() <= ONE_LINE_CHARS + 1);
    }

    /// #6569: a code span or a link longer than the words shown still gives
    /// up its markers, as its end is read though it isn't said.
    #[test]
    fn one_line_keeps_the_markers_of_a_long_span_or_link_out() {
        let command = format!("cargo test {}", "--package fixture ".repeat(60));
        let task = format!("Run `{command}` and report");
        let shown = one_line(&task);
        assert!(shown.starts_with("Run cargo test --package"), "{shown}");
        assert!(!shown.contains('`') && shown.ends_with('…'), "{shown}");
        assert_eq!(shown.chars().count(), ONE_LINE_CHARS + 1);
        // Blank and indented lines don't use up what is read, which would
        // drop the words after them with no sign of it.
        let indented = format!(
            "```\nstart\n{}end\n```",
            format!("{}\n", " ".repeat(99)).repeat(12)
        );
        assert_eq!(one_line(&indented), "start end");
        let address = format!("https://example.test/?query={}", "a".repeat(900));
        assert_eq!(
            one_line(&format!("Read [the guide]({address}) and report")),
            "Read the guide and report"
        );
    }

    /// #8816: one longer still, whose end isn't read, gives them up too.
    #[test]
    fn one_line_keeps_the_marker_of_a_span_or_link_it_cuts_out() {
        let long = "a".repeat(ONE_LINE_SOURCE_CHARS);
        for (task, start) in [
            (
                format!("Run `cargo test {long}` and report"),
                "Run cargo test aa",
            ),
            (
                format!("Read [the guide](https://example.test/{long}) and report"),
                "Read the guide",
            ),
        ] {
            let shown = one_line(&task);
            assert!(shown.starts_with(start), "{shown}");
            assert!(!shown.contains(['`', '[', ']']), "{shown}");
            assert!(shown.ends_with('…'), "{shown}");
        }
    }

    #[test]
    fn readable_reasoning_and_answers_are_not_contentless() {
        for text in ["**Planning the fix**", "\n\nCheck the `probe`"] {
            let thought = ItemContent::Text {
                text: text.into(),
                thinking: true,
                phase: crate::chat::Phase::Commentary,
            };
            assert!(!contentless(&thought), "{text:?}");
        }
        let empty_answer = ItemContent::Text {
            text: String::new(),
            thinking: false,
            phase: crate::chat::Phase::Final,
        };
        assert!(!contentless(&empty_answer));
    }

    #[test]
    fn a_long_single_line_has_bounded_preview_storage_without_ellipsis() {
        let source = format!("**{}**", "思".repeat(100_000));
        let preview = Preview::new(&source);
        assert_eq!(preview.first, "思".repeat(PREVIEW_CHARS));
        assert_eq!(preview.latest, preview.first);
        assert!(preview.retained_bytes() <= 2 * PREVIEW_CHARS * 4);
    }

    #[test]
    fn empty_and_redacted_reasoning_has_no_disclosure_text() {
        for source in [
            "",
            "\n  \t\r\n",
            "** **",
            "[Redacted thinking]",
            "\n[Redacted thinking]\n",
        ] {
            assert_eq!(Preview::new(source), Preview::default(), "{source:?}");
            let thought = ItemContent::Text {
                text: source.into(),
                thinking: true,
                phase: crate::chat::Phase::Commentary,
            };
            assert!(contentless(&thought), "{source:?}");
        }
    }
}
