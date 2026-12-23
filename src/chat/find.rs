//! Finding text in a conversation: what one item of it says to a reader, how
//! that is matched, and what a window asks the daemon to look through beyond
//! the part of the conversation it has loaded.
//!
//! The window and the daemon both match with this, so the number of matches
//! is the same whether or not the text is loaded.
use super::{ChangeKind, DeliveryKind, Item, ItemContent, ToolStatus};
use crate::model::TerminalId;
use serde::{Deserialize, Serialize};
use std::{borrow::Cow, collections::VecDeque, ops::Range, path::Path};
use unicode_casefold::UnicodeCaseFold;

/// The longest query that is searched for, in bytes.
pub const QUERY_LIMIT: usize = 4096;
/// The most matches one answer lists.
pub const MATCH_LIMIT: usize = 512;

/// Asks for the messages and steps of a conversation that hold `query`. One
/// answer covers a bounded part of the conversation, and the daemon keeps
/// nothing of a search between answers.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub chat: TerminalId,
    pub query: String,
    pub from: Start,
    /// The window's directory for the conversation and its home folder, by
    /// which it names the directory a command ran in.
    #[serde(default)]
    pub directory: String,
    #[serde(default)]
    pub home: Option<String>,
    /// Asks the provider once more for earlier messages it failed to give.
    #[serde(default)]
    pub retry: bool,
    /// An item the window holds. The daemon's copy can have gained earlier
    /// messages the window has not heard of, which moves every place.
    #[serde(default)]
    pub known: Option<String>,
}

/// Leaves out the query, which a log must not hold.
impl std::fmt::Debug for Request {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Request")
            .field("chat", &self.chat)
            .field("from", &self.from)
            .finish_non_exhaustive()
    }
}

/// Where an answer starts, and which way it goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Start {
    /// At the newest item, toward the oldest.
    Newest,
    /// At this place, toward the oldest.
    Before(Place),
    /// After this place, toward the newest.
    After(Place),
}

/// A place between the items of a conversation, or inside a long output.
/// It holds while items are added at either end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    pub item: i64,
    /// The field and byte a search of a long output has come to.
    #[serde(default)]
    pub inside: Option<(u8, u64)>,
}

/// An item that holds the text.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Match {
    pub item: String,
    /// How many items come before it in the daemon's copy.
    pub index: u64,
    /// The words around the text, where the only places that hold it are in
    /// the part of a long output that is not shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<String>,
}

/// Leaves out the words, which a log must not hold.
impl std::fmt::Debug for Match {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Match")
            .field("item", &self.item)
            .field("index", &self.index)
            .field("hidden", &self.hidden.is_some())
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Found {
    /// In the order they were searched.
    pub matches: Vec<Match>,
    /// Where this answer started, as a count of the items before it.
    pub start: u64,
    /// Where the next answer goes on, as a count of the items before it and
    /// as a place.
    pub end: u64,
    pub next: Place,
    /// How many items come before the one asked about in
    /// [`Request::known`].
    #[serde(default)]
    pub known: Option<u64>,
    /// The place before the newest item this answer covered. Asking for what
    /// comes after it finds what has been added since, that item's own
    /// growth among it.
    #[serde(default)]
    pub newest: Option<Place>,
    /// When the oldest item this answer covered that has a time was written,
    /// in Unix milliseconds.
    #[serde(default)]
    pub since: Option<u64>,
    /// Whether the search came to the end it was going toward.
    pub done: bool,
    /// What comes before the oldest item searched.
    pub earlier: Earlier,
}

/// The messages before those the daemon has a copy of.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Earlier {
    /// There are none, or the search has not come to them.
    #[default]
    None,
    /// They are being read. Asking again finds what has arrived.
    Loading,
    /// The provider did not give them.
    Failed,
    /// Only a running agent's provider gives them, and it has exited.
    NeedsResume,
}

pub const HIGHLIGHT_LIMIT: usize = 4096;
/// Closes a break a pull request label's own characters would allow, as after
/// the slash in `acme/tools` or a hyphen in a title. It takes no room and is
/// never typed.
pub const WORD_JOINER: char = '\u{2060}';
pub struct Highlights {
    pub ranges: Vec<Range<usize>>,
    pub truncated: bool,
    #[cfg(any(test, feature = "test-support"))]
    peak_window: usize,
    #[cfg(any(test, feature = "test-support"))]
    folded_characters: usize,
}
impl Highlights {
    fn empty() -> Self {
        Self {
            ranges: Vec::new(),
            truncated: false,
            #[cfg(any(test, feature = "test-support"))]
            peak_window: 0,
            #[cfg(any(test, feature = "test-support"))]
            folded_characters: 0,
        }
    }
}
/// Full Unicode case folding, with byte ranges in the original text. A match
/// must span whole source characters, never half of a case-fold expansion.
pub fn highlights(text: &str, query: &str) -> Highlights {
    matched_ranges(text, query, HIGHLIGHT_LIMIT)
}
#[cfg(any(test, feature = "test-support"))]
pub fn ranges(text: &str, query: &str) -> Vec<Range<usize>> {
    highlights(text, query).ranges
}

struct Boundary {
    start: Option<usize>,
    end: Option<usize>,
}
/// KMP scans folded characters once. Only query-length source boundaries are
/// retained: large Unicode output never needs a second copy or per-byte map.
pub struct Pattern {
    needle: Vec<char>,
    prefix: Vec<usize>,
}
impl Pattern {
    pub fn prepare(query: &str, current: &impl Fn() -> bool) -> Option<Self> {
        let mut needle = Vec::new();
        for (index, character) in query.chars().map(spaced).case_fold().enumerate() {
            if index % 1024 == 0 && !current() {
                return None;
            }
            needle.push(character);
        }
        let mut prefix = vec![0; needle.len()];
        let mut matched = 0;
        for index in 1..needle.len() {
            if index % 1024 == 0 && !current() {
                return None;
            }
            while matched > 0 && needle[index] != needle[matched] {
                matched = prefix[matched - 1];
            }
            if needle[index] == needle[matched] {
                matched += 1;
            }
            prefix[index] = matched;
        }
        Some(Self { needle, prefix })
    }
    pub fn bytes(&self) -> usize {
        self.needle.capacity() * std::mem::size_of::<char>()
            + self.prefix.capacity() * std::mem::size_of::<usize>()
    }
}
struct Matcher<'a> {
    needle: &'a [char],
    prefix: &'a [usize],
    matched: usize,
    window: VecDeque<Boundary>,
    limit: usize,
    result: Highlights,
}
impl<'a> Matcher<'a> {
    fn new(pattern: &'a Pattern, limit: usize) -> Self {
        Self {
            needle: &pattern.needle,
            prefix: &pattern.prefix,
            matched: 0,
            window: VecDeque::with_capacity(pattern.needle.len()),
            limit,
            result: Highlights::empty(),
        }
    }
    /// True after the next eligible match beyond the requested range budget.
    fn push(&mut self, character: char, boundary: Boundary) -> bool {
        if self.window.len() == self.needle.len() {
            self.window.pop_front();
        }
        self.window.push_back(boundary);
        #[cfg(any(test, feature = "test-support"))]
        {
            self.result.peak_window = self.result.peak_window.max(self.window.len());
            self.result.folded_characters += 1;
        }
        while self.matched > 0 && character != self.needle[self.matched] {
            self.matched = self.prefix[self.matched - 1];
        }
        if character == self.needle[self.matched] {
            self.matched += 1;
        }
        if self.matched != self.needle.len() {
            return false;
        }
        // A folded expansion may match only in part. Keep the KMP fallback so
        // that rejecting it does not skip a later overlapping whole character.
        self.matched = self.prefix[self.matched - 1];
        if let (Some(start), Some(end)) = (
            self.window.front().unwrap().start,
            self.window.back().unwrap().end,
        ) {
            if self.result.ranges.len() == self.limit {
                self.result.truncated = true;
                return true;
            }
            self.result.ranges.push(start..end);
            // Like str::match_indices, successful source matches do not overlap.
            self.matched = 0;
        }
        false
    }
    /// Matches `text`, which continues what was fed before it and starts at
    /// byte `base`. Whether it holds a match beyond the range budget; `None`
    /// when it is no longer wanted.
    fn feed(&mut self, base: usize, text: &str, current: &impl Fn() -> bool) -> Option<bool> {
        for (index, (offset, character)) in text.char_indices().enumerate() {
            if index % 1024 == 0 && !current() {
                return None;
            }
            let start = base + offset;
            let end = start + character.len_utf8();
            // A label's word joiners take no room and are never typed.
            if character == WORD_JOINER {
                continue;
            }
            let character = spaced(character);
            if character.is_ascii() {
                if self.push(
                    character.to_ascii_lowercase(),
                    Boundary {
                        start: Some(start),
                        // A no-break space reads as ASCII but is wider.
                        end: Some(end),
                    },
                ) {
                    return Some(true);
                }
                continue;
            }
            let mut expansion = std::iter::once(character).case_fold().peekable();
            let mut first = true;
            while let Some(folded) = expansion.next() {
                let boundary = Boundary {
                    start: first.then_some(start),
                    end: expansion.peek().is_none().then_some(end),
                };
                first = false;
                if self.push(folded, boundary) {
                    return Some(true);
                }
            }
        }
        Some(false)
    }
    /// Starts over, as at the end of a paragraph, which no match crosses.
    fn split(&mut self) {
        self.matched = 0;
        self.window.clear();
    }
}
/// A space that only keeps words on one line, such as those joining a pull
/// request link's label, reads as the space a reader types.
fn spaced(character: char) -> char {
    match character {
        '\u{a0}' | '\u{2007}' | '\u{202f}' => ' ',
        character => character,
    }
}

fn matched_ranges(text: &str, query: &str, limit: usize) -> Highlights {
    matched_ranges_checked(text, query, limit, &|| true).unwrap_or_else(Highlights::empty)
}
/// Check cancellation while folding both the query and a huge source block.
pub fn matched_ranges_checked(
    text: &str,
    query: &str,
    limit: usize,
    current: &impl Fn() -> bool,
) -> Option<Highlights> {
    let pattern = Pattern::prepare(query, current)?;
    matched_pattern_checked(text, &pattern, limit, current)
}
pub fn matched_pattern_checked(
    text: &str,
    pattern: &Pattern,
    limit: usize,
    current: &impl Fn() -> bool,
) -> Option<Highlights> {
    // Unicode default folding emits at most three scalar values per source
    // scalar. This O(1) refusal also bounds scratch for a tiny inline leaf.
    if pattern.needle.is_empty() || pattern.needle.len() > text.len().saturating_mul(3) {
        return Some(Highlights::empty());
    }
    let mut matcher = Matcher::new(pattern, limit);
    matcher.feed(0, text, current)?;
    current().then_some(matcher.result)
}
#[cfg(any(test, feature = "test-support"))]
pub fn first(text: &str, query: &str) -> Option<Range<usize>> {
    matched_ranges(text, query, 1).ranges.into_iter().next()
}

#[cfg(any(test, feature = "test-support"))]
pub fn contains(text: &str, query: &str) -> bool {
    matched_ranges(text, query, 0).truncated
}

/// Matches a text that arrives in pieces, holding no more of it than the
/// query is long.
pub struct Stream<'a> {
    matcher: Matcher<'a>,
    at: usize,
    /// A character whose bytes the pieces divide.
    partial: Vec<u8>,
}
impl<'a> Stream<'a> {
    /// `at` is the first byte's position in the whole text.
    pub fn new(pattern: &'a Pattern, at: usize) -> Self {
        Self {
            matcher: Matcher::new(pattern, 1),
            at,
            partial: Vec::new(),
        }
    }
    /// The bytes of the first match, once `bytes` completes one.
    pub fn feed(&mut self, bytes: &[u8]) -> Option<Range<usize>> {
        if self.matcher.needle.is_empty() {
            return None;
        }
        let mut bytes = bytes;
        while !self.partial.is_empty() && !bytes.is_empty() {
            self.partial.push(bytes[0]);
            bytes = &bytes[1..];
            match std::str::from_utf8(&self.partial) {
                Err(error) if error.error_len().is_none() => {}
                read => {
                    let text = read.unwrap_or("\u{fffd}").to_owned();
                    let at = self.at;
                    self.at += self.partial.len();
                    self.partial.clear();
                    self.matcher.feed(at, &text, &|| true);
                }
            }
        }
        while !bytes.is_empty() && self.matcher.result.ranges.is_empty() {
            let (text, skipped) = match std::str::from_utf8(bytes) {
                Ok(text) => (text, 0),
                Err(error) => {
                    let (valid, rest) = bytes.split_at(error.valid_up_to());
                    if error.error_len().is_none() {
                        self.partial = rest.to_vec();
                    }
                    (
                        std::str::from_utf8(valid).unwrap_or_default(),
                        error.error_len().unwrap_or(rest.len()),
                    )
                }
            };
            self.matcher.feed(self.at, text, &|| true);
            self.at += text.len();
            if self.partial.is_empty() && skipped > 0 {
                self.at += skipped;
                self.matcher.split();
            }
            bytes = &bytes[text.len() + skipped..];
        }
        self.matcher.result.ranges.first().cloned()
    }
}

impl Pattern {
    /// How far a match can reach back, in bytes of the text it is in.
    pub fn reach(&self) -> usize {
        self.needle.len().saturating_mul(4)
    }
    pub fn is_empty(&self) -> bool {
        self.needle.is_empty()
    }
}

/// How a body reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reading {
    /// As it is written, such as a command's output or a patch.
    Written,
    /// As Markdown: without its marks, and with a line break inside a
    /// paragraph as a space. What is written still matches, so a link's
    /// address does.
    Prose,
    /// A tool's input and output, as [`super::readable`] words them.
    Input,
    Output,
}

/// Whether `text` holds the pattern, read as `reading` says. `None` when it
/// is no longer wanted.
pub fn holds(
    text: &str,
    reading: Reading,
    pattern: &Pattern,
    current: &impl Fn() -> bool,
) -> Option<bool> {
    let written = |text: &str| {
        matched_pattern_checked(text, pattern, 0, current).map(|result| result.truncated)
    };
    match reading {
        Reading::Written => written(text),
        Reading::Prose => Some(written(text)? || prose_holds(text, pattern, current)?),
        Reading::Input => match super::readable::readable(text) {
            Some(readable) => written(&readable.text),
            None => written(text),
        },
        Reading::Output => match super::readable::result(text) {
            Some(readable) => written(&readable),
            None => written(text),
        },
    }
}

fn prose_holds(text: &str, pattern: &Pattern, current: &impl Fn() -> bool) -> Option<bool> {
    use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
    // Text without marks or line breaks reads as it is written.
    if pattern.is_empty() || !text.contains(['\n', '*', '_', '`', '[', '~', '\\', '&', '<']) {
        return Some(false);
    }
    let options =
        Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS;
    let mut matcher = Matcher::new(pattern, 0);
    for event in Parser::new_ext(text, options) {
        if !current() {
            return None;
        }
        let found = match event {
            Event::Text(text) | Event::Code(text) => matcher.feed(0, &text, current)?,
            Event::SoftBreak => matcher.feed(0, " ", current)?,
            // Emphasis and links read on with the words around them.
            Event::Start(Tag::Emphasis | Tag::Strong | Tag::Strikethrough | Tag::Link { .. })
            | Event::End(
                TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough | TagEnd::Link,
            ) => false,
            _ => {
                matcher.split();
                false
            }
        };
        if found {
            return Some(true);
        }
    }
    Some(false)
}

/// How an item's two bodies read: a message's text, a command's output, the
/// patches of an edit or an image's description, and a tool's input and then
/// its output.
pub fn bodies(item: &Item) -> [Option<Reading>; 2] {
    match &item.content {
        ItemContent::Text { .. } => [Some(Reading::Prose), None],
        ItemContent::Delivery { kind, .. } => [
            Some(match kind {
                DeliveryKind::Notice => Reading::Written,
                DeliveryKind::Report | DeliveryKind::Message => Reading::Prose,
            }),
            None,
        ],
        ItemContent::Command { .. } | ItemContent::Changes { .. } | ItemContent::Image { .. } => {
            [Some(Reading::Written), None]
        }
        ItemContent::Tool { .. } => [Some(Reading::Input), Some(Reading::Output)],
        ItemContent::WebSearch { .. } => [None, None],
    }
}

/// What an item says beside its bodies: a command and where it ran, the
/// files of an edit, who sent a report.
pub fn captions<'a>(
    content: &'a ItemContent,
    directory: &Path,
    home: Option<&Path>,
) -> Vec<Cow<'a, str>> {
    match content {
        ItemContent::Text { .. } => Vec::new(),
        ItemContent::Command {
            label,
            command,
            working_directory,
            ..
        } => {
            let mut texts = vec![Cow::from(command), Cow::from(label)];
            // As its caption reads, and not at all where that leaves it out.
            texts.extend(super::step_title::command_directory(
                working_directory,
                directory,
                home,
            ));
            texts
        }
        ItemContent::Tool { name, .. } => vec![name.into()],
        ItemContent::Changes { changes, status } => {
            let pending = matches!(status, ToolStatus::Running | ToolStatus::Waiting);
            let mut texts = Vec::new();
            for change in changes {
                texts.push(Cow::from(&change.path));
                if let ChangeKind::Renamed { from } = &change.kind {
                    texts.push(from.into());
                }
                if change.patch_too_large && !pending {
                    texts.push("Patch too large to show".into());
                }
            }
            texts
        }
        ItemContent::WebSearch { query, results } => {
            let mut texts = vec![Cow::from(query)];
            for result in results {
                texts.extend([
                    Cow::from(&result.title),
                    Cow::from(&result.url),
                    Cow::from(&result.snippet),
                ]);
            }
            texts
        }
        ItemContent::Image { path, .. } => vec![path.into()],
        // Its sender's address is not shown, so it is not a match either.
        ItemContent::Delivery { from, summary, .. } => vec![from.into(), summary.into()],
    }
}

/// Whether a loaded item holds the pattern. `None` when it is no longer
/// wanted.
pub fn item_holds(
    item: &Item,
    directory: &Path,
    home: Option<&Path>,
    pattern: &Pattern,
    current: &impl Fn() -> bool,
) -> Option<bool> {
    for text in captions(&item.content, directory, home) {
        if holds(&text, Reading::Written, pattern, current)? {
            return Some(true);
        }
    }
    let [first, second] = bodies(item);
    let texts: Vec<(&str, Option<Reading>)> = match &item.content {
        ItemContent::Text { text, .. } => vec![(text, first)],
        ItemContent::Delivery { body, .. } => vec![(body, first)],
        ItemContent::Command { output, .. } => vec![(output, first)],
        ItemContent::Changes { changes, .. } => changes
            .iter()
            .map(|change| (change.diff.as_str(), first))
            .collect(),
        ItemContent::Tool { input, output, .. } => vec![(input, first), (output, second)],
        ItemContent::Image { description, .. } => vec![(description, first)],
        ItemContent::WebSearch { .. } => Vec::new(),
    };
    for (text, reading) in texts {
        if holds(text, reading.unwrap_or(Reading::Written), pattern, current)? {
            return Some(true);
        }
    }
    Some(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reads(text: &str, reading: Reading, query: &str) -> bool {
        let pattern = Pattern::prepare(query, &|| true).unwrap();
        holds(text, reading, &pattern, &|| true).unwrap()
    }

    #[test]
    fn prose_matches_as_it_reads_and_as_it_is_written() {
        let text = "The **whole** conversation\nis `searched`, see [the plan](https://example.test/plan).\n\n- one\n- two";
        for query in [
            "whole conversation is searched",
            "see the plan.",
            "**whole**",
            "example.test/plan",
            "ONE",
        ] {
            assert!(reads(text, Reading::Prose, query), "{query}");
        }
        // Nothing reads across a paragraph or a list's items.
        assert!(!reads(text, Reading::Prose, "plan. one"));
        assert!(!reads(text, Reading::Prose, "one two"));
        assert!(!reads(text, Reading::Written, "whole conversation"));
        assert!(!reads("2*3 is six", Reading::Prose, "23"));
        assert!(reads("Fish &amp; chips", Reading::Prose, "fish & chips"));
    }

    #[test]
    fn a_match_is_found_wherever_its_text_is_divided() {
        let text = "aaß漢字 needle İ end";
        for query in ["needle", "漢字 NEEDLE", "ss漢", "İ end"] {
            let pattern = Pattern::prepare(query, &|| true).unwrap();
            let expected = first(text, query).unwrap();
            for cut in 0..=text.len() {
                for again in cut..=text.len() {
                    let mut stream = Stream::new(&pattern, 100);
                    let bytes = text.as_bytes();
                    let found = [&bytes[..cut], &bytes[cut..again], &bytes[again..]]
                        .into_iter()
                        .find_map(|piece| stream.feed(piece));
                    assert_eq!(
                        found,
                        Some(100 + expected.start..100 + expected.end),
                        "{query} cut at {cut} and {again}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_stream_passes_over_bytes_that_are_not_text() {
        let pattern = Pattern::prepare("ab", &|| true).unwrap();
        let mut stream = Stream::new(&pattern, 0);
        assert_eq!(stream.feed(b"a\xffb"), None);
        assert_eq!(stream.feed(b" ab"), Some(4..6));
    }

    #[test]
    fn a_tool_matches_as_it_is_shown() {
        assert!(reads(r#"{"path":"a\nb"}"#, Reading::Input, "path"));
        assert!(!reads(r#"{"note":"say \"hi\""}"#, Reading::Output, r#"\""#));
        assert!(reads("plain output", Reading::Output, "plain"));
    }

    #[test]
    fn a_match_ending_in_a_no_break_space_ends_after_it() {
        let text = "#12\u{a0}Group\u{a0}the";
        for query in ["#12 ", "#12 group "] {
            for range in ranges(text, query) {
                assert!(text.is_char_boundary(range.end), "{query:?} {range:?}");
            }
        }
        assert_eq!(ranges(text, "#12 "), [0..5]);
    }

    #[test]
    fn matching_uses_unicode_fold_and_preserves_original_byte_boundaries() {
        assert_eq!(ranges("Straße CAFÉ", "STRASSE"), vec![0..7]);
        assert_eq!(ranges("Straße CAFÉ", "café"), vec![8..13]);
        assert!(ranges("ß", "s").is_empty());
        assert_eq!(ranges("ßs", "s"), vec![2..3]);
        assert_eq!(ranges("ﬃfi", "fi"), vec![3..5]);
        assert_eq!(ranges("a A", " "), vec![1..2]);
        assert!(ranges("anything", "").is_empty());
    }

    #[test]
    fn common_queries_bound_highlights_without_limiting_discovery() {
        let exact = " ".repeat(HIGHLIGHT_LIMIT);
        let marks = highlights(&exact, " ");
        assert_eq!(marks.ranges.len(), HIGHLIGHT_LIMIT);
        assert!(!marks.truncated);
        let huge = format!("{} late NEEDLE", " ".repeat(HIGHLIGHT_LIMIT * 16));
        let marks = highlights(&huge, " ");
        assert_eq!(marks.ranges.len(), HIGHLIGHT_LIMIT);
        assert!(marks.truncated);
        assert!(contains(&huge, "needle"));
        let unicode = "ß".repeat(HIGHLIGHT_LIMIT + 1);
        let marks = highlights(&unicode, "ss");
        assert!(marks.truncated);
        assert_eq!(marks.ranges.len(), HIGHLIGHT_LIMIT);
        assert_eq!(
            marks.ranges.last(),
            Some(&(2 * (HIGHLIGHT_LIMIT - 1)..2 * HIGHLIGHT_LIMIT))
        );
        assert!(!highlights(&unicode, "s").truncated);
    }

    #[test]
    fn huge_unicode_output_has_query_sized_scratch_and_first_hit_exits_early() {
        let huge = format!("Straße {} late NEEDLE", "漢ß".repeat(100_000));
        let first = matched_ranges(&huge, "STRASSE", 0);
        assert!(first.truncated);
        assert_eq!(first.folded_characters, 7);
        assert!(first.peak_window <= 7);
        let late = highlights(&huge, "needle");
        assert_eq!(late.ranges.len(), 1);
        assert_eq!(&huge[late.ranges[0].clone()], "NEEDLE");
        assert!(late.peak_window <= 6);
        let common = highlights(&huge, "SS");
        assert!(common.truncated);
        assert_eq!(common.ranges.len(), HIGHLIGHT_LIMIT);
        assert!(common.peak_window <= 2);
        assert!(common.folded_characters < 100_000);
    }

    #[test]
    fn streaming_matches_agree_with_whole_source_character_reference() {
        fn reference(text: &str, query: &str) -> Vec<Range<usize>> {
            let query: String = query.case_fold().collect();
            let offsets: Vec<_> = text
                .char_indices()
                .map(|(offset, _)| offset)
                .chain(std::iter::once(text.len()))
                .collect();
            let mut matches = Vec::new();
            let mut after = 0;
            for &start in &offsets {
                if start < after {
                    continue;
                }
                for &end in offsets.iter().filter(|&&end| end > start) {
                    let folded: String = text[start..end].case_fold().collect();
                    if folded == query {
                        matches.push(start..end);
                        after = end;
                        break;
                    }
                }
            }
            matches
        }
        let tokens = ["s", "ß", "f", "ﬃ", "İ", "i", "\u{307}", "漢", " "];
        let queries = [
            "s", "ss", "sss", "f", "fi", "ffi", "SSf", "İ", "i", "i\u{307}", "漢", " ",
        ];
        for a in tokens {
            for b in tokens {
                for c in tokens {
                    let text = format!("{a}{b}{c}");
                    for query in queries {
                        assert_eq!(
                            ranges(&text, query),
                            reference(&text, query),
                            "{text:?} / {query:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn cancellation_interrupts_inside_a_giant_unicode_source_and_query() {
        let calls = std::cell::Cell::new(0usize);
        let current = || {
            let next = calls.get() + 1;
            calls.set(next);
            next < 5
        };
        assert!(
            matched_ranges_checked(
                &"漢ß".repeat(1_000_000),
                "absent",
                HIGHLIGHT_LIMIT,
                &current
            )
            .is_none()
        );
        assert_eq!(calls.get(), 5, "cancellation is checked within the block");
        calls.set(0);
        assert!(Pattern::prepare(&"İß漢".repeat(100_000), &current).is_none());
        assert_eq!(calls.get(), 5, "query folding is cancellable too");
    }

    #[test]
    fn huge_prepared_query_refuses_tiny_source_without_source_scratch() {
        let pattern = Pattern::prepare(&"needle".repeat(100_000), &|| true).unwrap();
        let result = matched_pattern_checked("tiny ß", &pattern, HIGHLIGHT_LIMIT, &|| {
            panic!("O(1) length proof precedes scanning")
        })
        .unwrap();
        assert!(result.ranges.is_empty());
        assert_eq!(result.peak_window, 0);
        assert_eq!(result.folded_characters, 0);
    }
}
