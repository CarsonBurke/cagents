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

mod passage;
pub use passage::{Author, Excerpt, Passage};

/// The longest query that is searched for, in bytes.
pub const QUERY_LIMIT: usize = 4096;
/// The most matches one answer lists.
pub const MATCH_LIMIT: usize = 512;
/// The most words that are looked for one by one. More of them are a passage,
/// which is looked for as it is written.
pub const WORD_LIMIT: usize = 16;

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
    /// Whether `query` is several words to look for wherever each stands, as
    /// [`terms`] reads them, rather than one text to find as it is.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub words: bool,
    /// Asks, rather than for text, for the person's own message nearest to
    /// `known` on this side of it. `query` is empty, which a daemon that
    /// predates this refuses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<Side>,
}

/// Which way a conversation is gone through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Side {
    /// Toward its first message.
    Earlier,
    /// Toward its newest.
    Later,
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
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    pub item: i64,
    /// The field and byte a search of a long output has come to.
    #[serde(default)]
    pub inside: Option<(u8, u64)>,
    /// Which of several words the item was found to hold before that byte.
    #[serde(default, skip_serializing_if = "nothing_seen")]
    pub seen: Seen,
}

/// An item that holds the text.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Match {
    pub item: String,
    /// How many items come before it in the daemon's copy.
    pub index: u64,
    /// The words around the text, where the only places that hold it are in
    /// the part of a long output that is not shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<String>,
    /// What a list of the matches says of it. A daemon that predates this
    /// says none of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<Author>,
    /// When it was written, in Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passage: Option<Passage>,
}

/// Leaves out the words, which a log must not hold.
impl std::fmt::Debug for Match {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Match")
            .field("item", &self.item)
            .field("index", &self.index)
            .field("hidden", &self.hidden.is_some())
            .field("author", &self.author)
            .finish_non_exhaustive()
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
    /// Where in the newest item this answer covered a search goes on once it
    /// has grown. Asking for what comes after it finds what has been added
    /// since.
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
    /// Whether this looked for the query's words one by one. A daemon that
    /// predates [`Request::words`] looked for the whole of it as one text.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub words: bool,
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
/// The texts `query` asks for, all of which a message or step must hold, in
/// any order: each of its words, and each passage in double quotes as it is
/// written. One that is blank or runs on past [`WORD_LIMIT`] words is one
/// text.
pub fn terms(query: &str) -> Vec<&str> {
    let mut terms = Vec::new();
    let mut rest = query.trim_start();
    while !rest.is_empty() {
        let (term, after) = match rest.strip_prefix('"') {
            // A passage still being typed goes on to the end.
            Some(quoted) => quoted.split_once('"').unwrap_or((quoted, "")),
            None => rest.split_at(rest.find(char::is_whitespace).unwrap_or(rest.len())),
        };
        if !term.is_empty() && !terms.contains(&term) {
            terms.push(term);
        }
        if terms.len() > WORD_LIMIT {
            return vec![query];
        }
        rest = after.trim_start();
    }
    if terms.is_empty() {
        terms.push(query);
    }
    terms
}

/// Which of a query's terms have been found, with a bit for each.
pub type Seen = u32;
fn nothing_seen(seen: &Seen) -> bool {
    *seen == 0
}

/// Everything a search looks for: an item is a match once it holds each term
/// somewhere, in any of its texts.
pub struct Query {
    terms: Vec<Pattern>,
}
impl Query {
    /// The words of `query`; see [`terms`].
    pub fn prepare(query: &str, current: &impl Fn() -> bool) -> Option<Self> {
        Self::of(terms(query), current)
    }
    /// `query` as one text, as it is.
    pub fn phrase(query: &str, current: &impl Fn() -> bool) -> Option<Self> {
        Self::of(vec![query], current)
    }
    fn of(terms: Vec<&str>, current: &impl Fn() -> bool) -> Option<Self> {
        let terms = terms
            .into_iter()
            .map(|term| Pattern::prepare(term, current))
            .collect::<Option<_>>()?;
        Some(Self { terms })
    }
    pub fn bytes(&self) -> usize {
        self.terms.iter().map(Pattern::bytes).sum()
    }
    /// How far a match of any term can reach back; see [`Pattern::reach`].
    pub fn reach(&self) -> usize {
        self.terms
            .iter()
            .map(Pattern::reach)
            .max()
            .unwrap_or_default()
    }
    /// What an item that holds every term has.
    pub fn everything(&self) -> Seen {
        self.terms
            .iter()
            .enumerate()
            .fold(0, |seen, (index, _)| seen | 1 << index)
    }
    /// The terms that are not among `seen`.
    pub fn missing(&self, seen: Seen) -> impl Iterator<Item = (Seen, &Pattern)> {
        self.terms
            .iter()
            .enumerate()
            .map(|(index, term)| (1 << index, term))
            .filter(move |(term, _)| seen & term == 0)
    }
    /// The terms `text` holds, read as `reading` says, beside those already
    /// `seen`, which are not looked for. `None` when it is no longer wanted.
    pub fn look(
        &self,
        text: &str,
        reading: Reading,
        seen: Seen,
        current: &impl Fn() -> bool,
    ) -> Option<Seen> {
        let written = |text: &str| {
            let mut found = 0;
            for (term, pattern) in self.missing(seen) {
                if matched_pattern_checked(text, pattern, 0, current)?.truncated {
                    found |= term;
                }
            }
            Some(found)
        };
        match reading {
            Reading::Written => written(text),
            Reading::Prose => {
                let found = written(text)?;
                Some(found | self.look_in_prose(text, seen | found, current)?)
            }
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
    fn look_in_prose(&self, text: &str, seen: Seen, current: &impl Fn() -> bool) -> Option<Seen> {
        use pulldown_cmark::{CowStr, Event, Options, Parser, Tag, TagEnd};
        let mut matchers: Vec<_> = self
            .missing(seen)
            .filter(|(_, pattern)| !pattern.is_empty())
            .map(|(term, pattern)| (term, Matcher::new(pattern, 0)))
            .collect();
        // Text without marks or line breaks reads as it is written.
        if matchers.is_empty() || !text.contains(['\n', '*', '_', '`', '[', '~', '\\', '&', '<']) {
            return Some(0);
        }
        let options =
            Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS;
        let mut found = 0;
        for event in Parser::new_ext(text, options) {
            if !current() {
                return None;
            }
            let text = match event {
                Event::Text(text) | Event::Code(text) => text,
                Event::SoftBreak => CowStr::Borrowed(" "),
                // Emphasis and links read on with the words around them.
                Event::Start(
                    Tag::Emphasis | Tag::Strong | Tag::Strikethrough | Tag::Link { .. },
                )
                | Event::End(
                    TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough | TagEnd::Link,
                ) => continue,
                _ => {
                    for (_, matcher) in &mut matchers {
                        matcher.split();
                    }
                    continue;
                }
            };
            let mut index = 0;
            while index < matchers.len() {
                if matchers[index].1.feed(0, &text, current)? {
                    found |= matchers.swap_remove(index).0;
                } else {
                    index += 1;
                }
            }
            if matchers.is_empty() {
                break;
            }
        }
        Some(found)
    }
    /// The terms `text` holds as it is written, and where the first of them
    /// is.
    pub fn first(&self, text: &str, current: &impl Fn() -> bool) -> Option<Option<(Seen, usize)>> {
        let mut first: Option<(Seen, usize)> = None;
        for (term, pattern) in self.missing(0) {
            let found = matched_pattern_checked(text, pattern, 1, current)?;
            if let Some(range) = found.ranges.first() {
                let (seen, at) = first.unwrap_or((0, range.start));
                first = Some((seen | term, at.min(range.start)));
            }
        }
        Some(first)
    }
    /// Every place `text` holds one of the terms, in order and apart, up to
    /// `limit` of them.
    pub fn highlights(
        &self,
        text: &str,
        limit: usize,
        current: &impl Fn() -> bool,
    ) -> Option<Highlights> {
        if let [term] = &self.terms[..] {
            return matched_pattern_checked(text, term, limit, current);
        }
        let mut all = Highlights::empty();
        // Past the last match of a term that has too many of them, its own
        // would be missing among the others'.
        let mut until = usize::MAX;
        for term in &self.terms {
            let found = matched_pattern_checked(text, term, limit, current)?;
            if found.truncated {
                all.truncated = true;
                until = until.min(found.ranges.last().map_or(0, |last| last.end));
            }
            all.ranges.extend(found.ranges);
        }
        all.ranges
            .sort_unstable_by_key(|range| (range.start, std::cmp::Reverse(range.end)));
        all.ranges.retain(|range| range.start < until);
        // One term can stand inside another, or run on into it.
        all.ranges.dedup_by(|next, kept| {
            let joined = next.start < kept.end;
            if joined {
                kept.end = kept.end.max(next.end);
            }
            joined
        });
        if all.ranges.len() > limit {
            all.truncated = true;
            all.ranges.truncate(limit);
        }
        all.ranges.shrink_to_fit();
        Some(all)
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
    /// How many folded characters this pattern holds.
    fn chars(&self) -> usize {
        self.needle.len()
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

/// The bodies of a loaded item, each with which of its two it is of and how it
/// reads.
fn texts(item: &Item) -> Vec<(usize, &str, Reading)> {
    let texts: Vec<(usize, &str)> = match &item.content {
        ItemContent::Text { text, .. } => vec![(0, text)],
        ItemContent::Delivery { body, .. } => vec![(0, body)],
        ItemContent::Command { output, .. } => vec![(0, output)],
        ItemContent::Changes { changes, .. } => changes
            .iter()
            .map(|change| (0, change.diff.as_str()))
            .collect(),
        ItemContent::Tool { input, output, .. } => vec![(0, input), (1, output)],
        ItemContent::Image { description, .. } => vec![(0, description)],
        ItemContent::WebSearch { .. } => Vec::new(),
    };
    let bodies = bodies(item);
    texts
        .into_iter()
        .map(|(body, text)| (body, text, bodies[body].unwrap_or(Reading::Written)))
        .collect()
}

/// Which of the query's terms a loaded item holds. `None` when it is no longer
/// wanted.
pub fn look_in_item(
    item: &Item,
    directory: &Path,
    home: Option<&Path>,
    query: &Query,
    current: &impl Fn() -> bool,
) -> Option<Seen> {
    let everything = query.everything();
    let mut seen = 0;
    for text in captions(&item.content, directory, home) {
        seen |= query.look(&text, Reading::Written, seen, current)?;
        if seen == everything {
            return Some(seen);
        }
    }
    for (_, text, reading) in texts(item) {
        seen |= query.look(text, reading, seen, current)?;
        if seen == everything {
            break;
        }
    }
    Some(seen)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reads(text: &str, reading: Reading, query: &str) -> bool {
        let query = Query::phrase(query, &|| true).unwrap();
        query.look(text, reading, 0, &|| true).unwrap() == query.everything()
    }

    #[test]
    fn a_query_is_its_words_and_its_quoted_passages() {
        assert_eq!(terms("needle"), ["needle"]);
        assert_eq!(terms(" linker  memory "), ["linker", "memory"]);
        assert_eq!(terms("linker memory linker"), ["linker", "memory"]);
        assert_eq!(terms(r#""linker exited" 1"#), ["linker exited", "1"]);
        assert_eq!(terms(r#""linker ex"#), ["linker ex"], "still being typed");
        assert_eq!(terms(r#"say"it" x"#), [r#"say"it""#, "x"]);
        for query in ["", " ", "\t ", "\"", "\"\""] {
            assert_eq!(terms(query), [query], "looked for as it is");
        }
        let passage = "a b c d e f g h i j k l m n o p q";
        assert_eq!(terms(passage), [passage]);
        assert_eq!(terms(&passage[..passage.len() - 2]).len(), WORD_LIMIT);
    }

    #[test]
    fn every_word_is_wanted_wherever_it_stands() {
        let query = Query::prepare("memory linker", &|| true).unwrap();
        let look = |text: &str, seen| query.look(text, Reading::Prose, seen, &|| true).unwrap();
        assert_eq!(
            look("The **lin**ker ran\nout of Memory", 0),
            query.everything()
        );
        assert_eq!(look("the linker", 0), 0b10);
        assert_eq!(look("the linker", 0b10), 0, "already seen");
        assert_eq!(
            look("the memory", 0b10) | 0b10,
            query.everything(),
            "in another part of the same item"
        );
        let at = query.first("the linker's memory", &|| true).unwrap();
        assert_eq!(at, Some((0b11, 4)));
        assert_eq!(query.first("neither", &|| true), Some(None));
    }

    #[test]
    fn the_places_of_several_words_come_in_order_and_apart() {
        let places = |query: &str, text: &str, limit| {
            let query = Query::prepare(query, &|| true).unwrap();
            query.highlights(text, limit, &|| true).unwrap()
        };
        let found = places("memory link linker", "Memory, linker, link memory", 9);
        assert_eq!(found.ranges, [0..6, 8..14, 16..20, 21..27]);
        assert!(!found.truncated);
        // The second word stands after as many of the first as are kept.
        let found = places("a b", &format!("{}b", "a ".repeat(8)), 4);
        assert_eq!(found.ranges, [0..1, 2..3, 4..5, 6..7]);
        assert!(found.truncated);
    }

    #[test]
    fn a_query_of_one_text_is_asked_for_as_it_always_was() {
        let request = Request {
            chat: TerminalId::from_uuid(uuid::Uuid::from_u128(1)),
            query: "linker".into(),
            from: Start::Before(Place {
                item: 3,
                inside: Some((1, 9)),
                seen: 0,
            }),
            directory: String::new(),
            home: None,
            retry: false,
            known: None,
            words: false,
            message: None,
        };
        let text = serde_json::to_string(&request).unwrap();
        assert!(!text.contains("words") && !text.contains("seen"), "{text}");
        assert!(!text.contains("message"), "{text}");
        assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), request);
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
