//! Which listed conversations a query finds, and how well: one ranking for the
//! app's Resume conversation and for a client that asks the daemon
//! ([`crate::conversation_search`]).
use crate::Summary;
use crate::agent::Provider;
#[cfg(feature = "host")]
use crate::{
    Cache, Found, Listing,
    account::{Account, home::Homes, registry::Store},
    chat,
    conversation_search::{self as wire, Hit, Search, Unsearched},
    model::TerminalId,
    wire::{Heard, Messages, Passage},
};
use memchr::memmem;
use std::{cmp::Reverse, path::Path};
#[cfg(feature = "host")]
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// What a query is matched against, lowercased once: the title and place
/// first, each on its own so that where a word falls in one does not depend on
/// the other, then what was said, then the other facts a reader may remember a
/// conversation by.
#[derive(Debug, Clone, Default)]
pub struct Keys {
    title: String,
    place: String,
    /// A message to a line, so that no phrase runs from one into the next.
    said: String,
    facts: String,
}

impl Keys {
    pub fn new(
        title: &str,
        place: &str,
        provider: Provider,
        account: &str,
        directory: &Path,
        summary: Option<&Summary>,
    ) -> Self {
        let mut keys = Self::without_place(title, provider, account, directory, summary);
        keys.set_place(place);
        keys
    }

    /// Builds keys for everything known from a conversation's transcript and
    /// launch, without `place`, so a background thread or cached index can do
    /// the heavy lowercasing once and attach a place later.
    pub fn without_place(
        title: &str,
        provider: Provider,
        account: &str,
        directory: &Path,
        summary: Option<&Summary>,
    ) -> Self {
        let mut title_lower = String::with_capacity(title.len());
        push_lowercase(&mut title_lower, title);

        let mut said_lower = String::new();
        if let Some(summary) = summary {
            let cap = summary.asked.len()
                + summary
                    .last_reply
                    .as_deref()
                    .map_or(0, |reply| reply.len() + 1);
            said_lower.reserve(cap);
            let mut first = true;
            for line in said(summary) {
                if !first {
                    said_lower.push('\n');
                }
                first = false;
                push_one_line_lowercase(&mut said_lower, line);
            }
        }

        let provider_label = provider.label();
        let model = summary
            .and_then(|summary| summary.model.as_deref())
            .unwrap_or_default();
        let branch = summary
            .and_then(|summary| summary.branch.as_deref())
            .unwrap_or_default();
        let directory_str = directory.to_string_lossy();
        let mut facts = String::with_capacity(
            provider_label.len()
                + model.len()
                + branch.len()
                + account.len()
                + directory_str.len()
                + 4,
        );
        for (index, part) in [
            provider_label,
            model,
            branch,
            account,
            directory_str.as_ref(),
        ]
        .into_iter()
        .enumerate()
        {
            if index > 0 {
                facts.push('\n');
            }
            push_lowercase(&mut facts, part);
        }

        Self {
            title: title_lower,
            place: String::new(),
            said: said_lower,
            facts,
        }
    }

    /// Sets the lowercased place on keys built with [`Self::without_place`].
    pub fn set_place(&mut self, place: &str) {
        self.place.clear();
        push_lowercase(&mut self.place, place);
    }

    /// Appends an account name to the facts of keys built before the account
    /// label was known.
    pub fn add_fact(&mut self, fact: &str) {
        if fact.is_empty() {
            return;
        }
        if !self.facts.is_empty() {
            self.facts.push('\n');
        }
        push_lowercase(&mut self.facts, fact);
    }

    /// Also finds the conversation by `message`, which its summary lacks.
    pub fn add_said(&mut self, message: &str) {
        if !self.said.is_empty() {
            self.said.push('\n');
        }
        push_one_line_lowercase(&mut self.said, message);
    }
}

/// Lowercases `text`, taking an ASCII byte path when possible.
pub fn lowercase(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    push_lowercase(&mut out, text);
    out
}

fn push_lowercase(out: &mut String, text: &str) {
    if text.is_ascii() {
        out.reserve(text.len());
        for byte in text.bytes() {
            out.push(byte.to_ascii_lowercase() as char);
        }
    } else {
        for ch in text.chars() {
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
        }
    }
}

fn push_one_line_lowercase(out: &mut String, text: &str) {
    if text.is_ascii() {
        out.reserve(text.len());
        let mut in_word = false;
        let mut need_space = false;
        for byte in text.bytes() {
            if byte == b' ' || (0x09..=0x0d).contains(&byte) {
                if in_word {
                    need_space = true;
                    in_word = false;
                }
            } else {
                if need_space {
                    out.push(' ');
                    need_space = false;
                }
                out.push(byte.to_ascii_lowercase() as char);
                in_word = true;
            }
        }
    } else {
        let mut first = true;
        for word in text.split_whitespace() {
            if !first {
                out.push(' ');
            }
            first = false;
            for ch in word.chars() {
                for lower in ch.to_lowercase() {
                    out.push(lower);
                }
            }
        }
    }
}

/// How well a conversation fits a query, best first. Those that fit alike are
/// for the caller to order, newest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Fit {
    /// Its title is the query.
    Title,
    /// Its title has the query, from the start of a word.
    TitleWord,
    /// Its title has the query inside a word.
    InTitle,
    /// Its title and place have every word.
    Named,
    /// What was said in it has the query as typed.
    Said,
    /// One message has every word.
    Together,
    /// Its title, place and what was said in it have every word.
    Words,
    /// Some word is only its agent, model, account, branch or folder.
    Facts,
    /// Its title or place has the letters of the query's one word, in order.
    Loose,
}

/// What the reader typed. Every word must be in the conversation, as typed;
/// a query of one word also finds a title that only has its letters in order.
pub struct Query {
    /// Its words, one space between them.
    whole: String,
    words: Vec<String>,
    whole_finder: memmem::Finder<'static>,
    word_finders: Vec<memmem::Finder<'static>>,
}

impl Query {
    pub fn new(text: &str) -> Self {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Self {
                whole: String::new(),
                words: Vec::new(),
                whole_finder: memmem::Finder::new(b"").into_owned(),
                word_finders: Vec::new(),
            };
        }
        let lower = lowercase(trimmed);
        let words: Vec<String> = lower.split_whitespace().map(str::to_owned).collect();
        let whole = words.join(" ");
        let whole_finder = memmem::Finder::new(whole.as_bytes()).into_owned();
        let word_finders = words
            .iter()
            .map(|word| memmem::Finder::new(word.as_bytes()).into_owned())
            .collect();
        Self {
            whole,
            words,
            whole_finder,
            word_finders,
        }
    }

    /// Its words, lowercase.
    #[cfg(feature = "host")]
    pub(crate) fn words(&self) -> &[String] {
        &self.words
    }

    /// Its words, one space between them.
    pub fn text(&self) -> &str {
        &self.whole
    }

    /// Whether the title and place of `keys` already hold every word of the
    /// query.
    pub fn named_by(&self, keys: &Keys) -> bool {
        self.named_with(keys, &keys.place)
    }

    fn named_with(&self, keys: &Keys, place: &str) -> bool {
        let title = keys.title.as_bytes();
        let place = place.as_bytes();
        self.word_finders
            .iter()
            .all(|finder| finder.find(title).is_some() || finder.find(place).is_some())
    }

    /// What of it is in `passages` of a conversation's messages.
    pub fn told<'a>(&self, passages: impl IntoIterator<Item = &'a str>) -> Told {
        let mut lower = String::new();
        let mut told = Told::default();
        let single = self.words.len() == 1;
        let all_words_mask = if self.words.len() < 64 {
            (1u64 << self.words.len()) - 1
        } else {
            u64::MAX
        };
        for passage in passages {
            lower.clear();
            push_lowercase(&mut lower, passage);
            self.accumulate_told(&mut told, lower.as_bytes(), single);
            if told.whole && told.together && told.words == all_words_mask && self.words.len() <= 64
            {
                break;
            }
        }
        told
    }

    /// What of it is in already-lowercased `passages` of a conversation's
    /// messages.
    pub fn told_lower<'a>(&self, passages: impl IntoIterator<Item = &'a str>) -> Told {
        let mut told = Told::default();
        let single = self.words.len() == 1;
        let all_words_mask = if self.words.len() < 64 {
            (1u64 << self.words.len()) - 1
        } else {
            u64::MAX
        };
        for passage in passages {
            self.accumulate_told(&mut told, passage.as_bytes(), single);
            if told.whole && told.together && told.words == all_words_mask && self.words.len() <= 64
            {
                break;
            }
        }
        told
    }

    fn accumulate_told(&self, told: &mut Told, bytes: &[u8], single: bool) {
        let mut all = true;
        for (index, finder) in self.word_finders.iter().enumerate() {
            let found = finder.find(bytes).is_some();
            if found && index < 64 {
                told.words |= 1u64 << index;
            }
            all &= found;
        }
        if all {
            told.together = true;
            if !told.whole {
                told.whole = single || self.whole_finder.find(bytes).is_some();
            }
        }
    }

    /// How `keys` fit, or `None` when some word is nowhere in them.
    pub fn fit(&self, keys: &Keys) -> Option<Fit> {
        self.fit_parts(keys, &keys.place, Told::default)
    }

    /// How a conversation fits by its `keys` and by `more` that was said in it
    /// than they keep.
    pub fn fit_told(&self, keys: &Keys, more: Told) -> Option<Fit> {
        self.fit_parts(keys, &keys.place, || more)
    }

    /// Like [`Self::fit_told`], computing `more` only when `keys`'s title,
    /// place and kept messages do not already rank the conversation higher.
    pub fn fit_with(&self, keys: &Keys, more: impl FnOnce() -> Told) -> Option<Fit> {
        self.fit_parts(keys, &keys.place, more)
    }

    fn title_fit(&self, title: &str) -> Option<Fit> {
        if title == self.whole {
            return Some(Fit::Title);
        }
        if title.starts_with(&self.whole) {
            return Some(Fit::TitleWord);
        }
        if self.whole.len() > title.len() {
            return None;
        }
        let bytes = title.as_bytes();
        let mut offset = 0;
        let mut found = false;
        while let Some(rel) = self.whole_finder.find(&bytes[offset..]) {
            let pos = offset + rel;
            if crate::search_match::starts_at_boundary(title, pos) {
                return Some(Fit::TitleWord);
            }
            found = true;
            offset = pos + 1;
            if offset + self.whole.len() > bytes.len() {
                break;
            }
        }
        found.then_some(Fit::InTitle)
    }

    fn fit_parts(&self, keys: &Keys, place: &str, more: impl FnOnce() -> Told) -> Option<Fit> {
        if self.words.is_empty() {
            return Some(Fit::Title);
        }
        if let Some(fit) = self.title_fit(&keys.title) {
            return Some(fit);
        }
        let title_bytes = keys.title.as_bytes();
        let place_bytes = place.as_bytes();
        let said_bytes = keys.said.as_bytes();
        let facts_bytes = keys.facts.as_bytes();

        if self.words.len() == 1 {
            // Already known not to be in `keys.title`.
            if self.whole_finder.find(place_bytes).is_some() {
                return Some(Fit::Named);
            }
            if self.whole_finder.find(said_bytes).is_some() {
                return Some(Fit::Said);
            }
            let more = more();
            if more.whole {
                return Some(Fit::Said);
            }
            if more.together {
                return Some(Fit::Together);
            }
            if more.has(0) {
                return Some(Fit::Words);
            }
            if self.whole_finder.find(facts_bytes).is_some() {
                return Some(Fit::Facts);
            }
            return (is_subsequence(&keys.title, &self.whole)
                || is_subsequence(place, &self.whole))
            .then_some(Fit::Loose);
        }

        // Multi-word query (`words.len() >= 2`): `Fit::Loose` never applies.
        let mut in_name_mask = 0u64;
        let mut in_name_extra = Vec::new();
        let mut all_in_name = true;
        for (index, finder) in self.word_finders.iter().enumerate() {
            let in_name = finder.find(title_bytes).is_some() || finder.find(place_bytes).is_some();
            if in_name {
                if index < 64 {
                    in_name_mask |= 1u64 << index;
                } else {
                    in_name_extra.push(index);
                }
            } else {
                all_in_name = false;
            }
        }
        if all_in_name {
            return Some(Fit::Named);
        }

        let is_in_name = |index: usize| {
            if index < 64 {
                (in_name_mask >> index) & 1 == 1
            } else {
                in_name_extra.binary_search(&index).is_ok()
            }
        };

        // Check words absent from title/place against `keys.said` once before
        // running the whole-phrase search on `keys.said` or checking lines:
        // if any word is absent from `keys.said`, neither `whole` nor any
        // single line of `keys.said` can match.
        let mut missing_said_mask = 0u64;
        let mut missing_said_extra = Vec::new();
        let mut all_in_said = true;
        for (index, finder) in self.word_finders.iter().enumerate() {
            if is_in_name(index) {
                continue;
            }
            if finder.find(said_bytes).is_none() {
                all_in_said = false;
                if index < 64 {
                    missing_said_mask |= 1u64 << index;
                } else {
                    missing_said_extra.push(index);
                }
            }
        }
        if all_in_said && self.whole_finder.find(said_bytes).is_some() {
            return Some(Fit::Said);
        }
        let more = more();
        if more.whole {
            return Some(Fit::Said);
        }
        if more.together {
            return Some(Fit::Together);
        }

        let mut all_in_words = true;
        if !all_in_said {
            let mut check_missing = |index: usize| -> Option<()> {
                if more.has(index) {
                    return Some(());
                }
                all_in_words = false;
                self.word_finders[index].find(facts_bytes)?;
                Some(())
            };
            let mut bits = missing_said_mask;
            while bits != 0 {
                let index = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                check_missing(index)?;
            }
            for index in missing_said_extra {
                check_missing(index)?;
            }
        }

        if all_in_said {
            let name_words_in_said = self
                .word_finders
                .iter()
                .enumerate()
                .filter(|(index, _)| is_in_name(*index))
                .all(|(_, finder)| finder.find(said_bytes).is_some());
            if name_words_in_said
                && keys.said.lines().any(|line| {
                    let line_bytes = line.as_bytes();
                    self.word_finders
                        .iter()
                        .all(|finder| finder.find(line_bytes).is_some())
                })
            {
                return Some(Fit::Together);
            }
        }

        if all_in_words {
            Some(Fit::Words)
        } else {
            Some(Fit::Facts)
        }
    }

    /// What one of the messages in `said` holds around what the title, the
    /// place and the messages `shown` beside it don't already show of the
    /// query, in one line: around the query as typed where that was said, else
    /// from the message with the most of the words they lack. About `lead`
    /// characters come before what it is around.
    pub fn passage(
        &self,
        keys: &Keys,
        said: &[&str],
        shown: &[&str],
        lead: usize,
    ) -> Option<String> {
        self.passage_of(keys, said, shown, lead)
            .map(|(_, passage)| passage)
    }

    /// A [`Self::passage`], and which of the messages in `said` it is from.
    pub fn passage_of(
        &self,
        keys: &Keys,
        said: &[&str],
        shown: &[&str],
        lead: usize,
    ) -> Option<(usize, String)> {
        self.passage_of_with_place(keys, &keys.place, said, shown, lead)
    }

    fn passage_of_with_place(
        &self,
        keys: &Keys,
        place: &str,
        said: &[&str],
        shown: &[&str],
        lead: usize,
    ) -> Option<(usize, String)> {
        if self.named_with(keys, place) {
            return None;
        }
        let shown: Vec<_> = shown
            .iter()
            .map(|text| {
                let mut line = String::with_capacity(text.len());
                push_one_line_lowercase(&mut line, text);
                line
            })
            .collect();
        let seen = |finder: &memmem::Finder<'static>| {
            shown
                .iter()
                .any(|shown| finder.find(shown.as_bytes()).is_some())
        };
        if seen(&self.whole_finder) {
            return None;
        }
        let mut messages = said.iter().enumerate();
        let whole =
            messages.find_map(|(index, said)| Some((index, around(said, &self.whole, lead)?)));
        if whole.is_some() {
            return whole;
        }
        let title_bytes = keys.title.as_bytes();
        let place_bytes = place.as_bytes();
        let lacking: Vec<_> = self
            .words
            .iter()
            .zip(&self.word_finders)
            .filter(|(_, finder)| {
                finder.find(title_bytes).is_none()
                    && finder.find(place_bytes).is_none()
                    && !seen(finder)
            })
            .collect();
        // How many of them `text` has, and the first it has before a later one.
        let has = |text: &str| {
            let text = lowercase(text);
            let bytes = text.as_bytes();
            let mut has = (0..lacking.len()).filter(|&word| lacking[word].1.find(bytes).is_some());
            let first = has.next();
            (usize::from(first.is_some()) + has.count(), Reverse(first))
        };
        // The last of the greatest is taken, so the first of those alike.
        let (index, said) = said
            .iter()
            .enumerate()
            .rev()
            .max_by_key(|(_, said)| has(said))?;
        let passages = lacking
            .iter()
            .rev()
            .filter_map(|(word, _)| around(said, word, lead));
        Some((index, passages.max_by_key(|passage| has(passage))?))
    }
}

fn is_subsequence(candidate: &str, needle: &str) -> bool {
    if needle.len() > candidate.len() {
        return false;
    }
    if needle.is_ascii() {
        let mut haystack = candidate.as_bytes();
        for &byte in needle.as_bytes() {
            let Some(pos) = memchr::memchr(byte, haystack) else {
                return false;
            };
            haystack = &haystack[pos + 1..];
        }
        return true;
    }
    let mut remaining = candidate.chars();
    for expected in needle.chars() {
        if !remaining.any(|actual| actual == expected) {
            return false;
        }
    }
    true
}

/// Leaves out of `found` what has only the letters of the query's word, unless
/// nothing has the word itself.
pub fn keep_written<T>(found: &mut Vec<T>, fit: impl Fn(&T) -> Fit) {
    let loose = |found: &T| fit(found) == Fit::Loose;
    if !found.iter().all(loose) {
        found.retain(|found| !loose(found));
    }
}

/// What the messages of a conversation have of a query.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Told {
    /// Which of its words, the first in the lowest bit.
    pub words: u64,
    /// Whether one has it as typed.
    pub whole: bool,
    /// Whether one has all of its words.
    pub together: bool,
}

impl From<&crate::wire::Heard> for Told {
    fn from(heard: &crate::wire::Heard) -> Self {
        Self {
            words: heard.words,
            whole: heard.whole,
            together: heard.together,
        }
    }
}

impl Told {
    fn has(self, word: usize) -> bool {
        word < 64 && (self.words >> word) & 1 == 1
    }
}

/// Characters of a [`Query::passage`] before its match, where there is room
/// to read them, and in all.
pub const LEAD: usize = 40;
const PASSAGE: usize = 200;

/// The messages kept of a conversation for search: what the reader asked, then
/// the last reply.
pub fn said(summary: &Summary) -> impl Iterator<Item = &str> {
    summary.asked.lines().chain(summary.last_reply.as_deref())
}

/// The line of words around `found`, which is lowercase, in `text`: the first
/// that starts a word, which is the one a reader sees marked, or the first.
pub(crate) fn around(text: &str, found: &str, lead: usize) -> Option<String> {
    let line = one_line(text);
    // Lowercasing can change a character's length, so the match is placed by
    // counting characters rather than bytes.
    let lower: Vec<(usize, char)> = line
        .chars()
        .enumerate()
        .flat_map(|(index, c)| c.to_lowercase().map(move |c| (index, c)))
        .collect();
    let found: Vec<char> = found.chars().collect();
    let mut matches = lower
        .windows(found.len())
        .enumerate()
        .filter(|(_, window)| window.iter().map(|(_, c)| c).eq(found.iter()))
        .map(|(at, _)| at)
        .peekable();
    let first = *matches.peek()?;
    let at = matches
        .find(|at| {
            at.checked_sub(1)
                .is_none_or(|before| !lower[before].1.is_alphanumeric())
        })
        .unwrap_or(first);
    let at = lower[at].0;
    let start = at.saturating_sub(lead);
    let mut passage: String = line.chars().skip(start).take(PASSAGE).collect();
    if start > 0 {
        // Begins at a word rather than inside one.
        let space = passage
            .char_indices()
            .take(at - start)
            .find(|(_, c)| *c == ' ');
        if let Some((space, _)) = space {
            passage.drain(..=space);
        }
        passage.insert(0, '…');
    }
    if line.chars().count() > start + PASSAGE {
        passage.push('…');
    }
    Some(passage)
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// How long one search reads transcripts before it answers with what it has.
#[cfg(feature = "host")]
const READING: Duration = Duration::from_millis(1_200);
/// How long a finished reading serves searches before the histories are
/// looked through again. What changed since is read from where it left off.
#[cfg(feature = "host")]
const FRESH: Duration = Duration::from_secs(20);
/// How long the daemon keeps a reading nobody searches.
#[cfg(feature = "host")]
const IDLE: Duration = Duration::from_secs(300);

/// One reading of the histories of this computer's accounts.
#[cfg(feature = "host")]
struct Index {
    accounts: Vec<Account>,
    labels: Vec<String>,
    listing: Listing,
    read: usize,
    found: Vec<(Found, Keys)>,
    seen: std::collections::HashSet<(Provider, String)>,
    opened: Instant,
    used: Instant,
    /// What was said of the last query, for the later pages of its answer.
    said: Option<(String, Said)>,
}

#[cfg(feature = "host")]
impl Index {
    fn open(accounts: Vec<(Account, String)>, store: Option<PathBuf>, cache: Arc<Cache>) -> Self {
        // A history is found by its account's home; the directory a session
        // would start in plays no part.
        let (accounts, launches): (Vec<_>, Vec<_>) = accounts
            .into_iter()
            .filter_map(|(account, label)| {
                let session = chat::fresh_session(
                    account.provider,
                    TerminalId::new(),
                    PathBuf::from("/"),
                    &account,
                )
                .ok()?;
                Some(((account, label), session.launch))
            })
            .unzip();
        let (accounts, labels) = accounts.into_iter().unzip();
        let cancel = AtomicBool::new(false);
        let (listing, _) = Listing::open(launches, cache, store, &[], &cancel);
        let now = Instant::now();
        Self {
            accounts,
            labels,
            listing: listing.shared(),
            read: 0,
            found: Vec::new(),
            seen: Default::default(),
            opened: now,
            used: now,
            said: None,
        }
    }

    /// What was said of `search` when its first page was answered. A later
    /// page takes the same, or what was read in between could move a
    /// conversation to a page already given, or give it twice.
    fn said_before(&self, search: &Search) -> Option<Said> {
        let (query, said) = self.said.as_ref()?;
        (search.from > 0 && *query == search.query).then(|| said.clone())
    }

    fn reading(&self) -> bool {
        self.read < self.listing.total()
    }

    /// Reads on until every transcript was read or `until` passes.
    fn read_on(&mut self, until: Instant) {
        let cancel = AtomicBool::new(false);
        while self.reading() && Instant::now() < until {
            let limit = if self.read == 0 {
                crate::FIRST_PAGE
            } else {
                crate::PAGE
            };
            let page = self.listing.read(self.read, limit, None, &cancel);
            if page.read <= self.read {
                break;
            }
            self.read = page.read;
            for found in page.conversations {
                let Some(account) = self.accounts.get(found.seed) else {
                    continue;
                };
                // Accounts that share a history list it once.
                if self.seen.insert((account.provider, found.id().to_owned())) {
                    let keys = Keys::without_place(
                        &found.title,
                        account.provider,
                        &self.labels[found.seed],
                        found.directory(),
                        Some(&found.summary),
                    );
                    self.found.push((found, keys));
                }
            }
        }
    }

    /// `heard` is what was said of this search beyond what the listing keeps.
    fn search(&self, search: &Search, heard: &[Heard]) -> wire::Found {
        let query = Query::new(&search.query);
        let heard: HashMap<_, _> = heard
            .iter()
            .map(|heard| ((heard.provider, heard.conversation.as_str()), heard))
            .collect();
        let heard = |found: &Found| {
            let provider = self.accounts.get(found.seed)?.provider;
            heard.get(&(provider, found.id())).copied()
        };
        let place_names: Vec<String> = search
            .places
            .iter()
            .map(|place| lowercase(&place.name))
            .collect();
        let mut places = PlaceLookup::new(search);
        let mut ranked: Vec<(Fit, &Found, Option<usize>, &Keys)> = self
            .found
            .iter()
            .filter_map(|(found, keys)| {
                let account = self.accounts.get(found.seed)?;
                if let Some((id, conversation)) = &search.exact
                    && (account.id() != *id || found.id() != conversation)
                {
                    return None;
                }
                let place = places.find(found.directory());
                if search.placed_only && place.is_none() {
                    return None;
                }
                let place_name = place.map_or("", |place| place_names[place].as_str());
                let fit = query.fit_parts(keys, place_name, || {
                    heard(found).map(Told::from).unwrap_or_default()
                })?;
                Some((fit, found, place, keys))
            })
            .collect();
        keep_written(&mut ranked, |(fit, ..)| *fit);
        // Newest first among equally good matches. Transcripts are read
        // newest first by file, which a copied history can disagree with.
        ranked.sort_by_key(|(fit, found, ..)| (*fit, std::cmp::Reverse(found.updated_at_unix_ms)));
        let hits = ranked
            .iter()
            .skip(search.from)
            .take(search.limit.min(wire::MAX_HITS))
            .map(|(_, found, place, keys)| {
                let passages = heard(found).map_or(&[][..], |heard| heard.passages.as_slice());
                let place_name = place.map_or("", |place| place_names[place].as_str());
                self.hit(found, *place, keys, place_name, &query, passages)
            })
            .collect();
        wire::Found {
            hits,
            matched: ranked.len(),
            reading: self.reading(),
            unsearched: None,
        }
    }

    fn hit(
        &self,
        found: &Found,
        place: Option<usize>,
        keys: &Keys,
        place_name: &str,
        query: &Query,
        heard: &[Passage],
    ) -> Hit {
        let account = &self.accounts[found.seed];
        let summary = &found.summary;
        let said: Vec<_> = said(summary)
            .chain(heard.iter().map(|passage| passage.text.as_str()))
            .collect();
        Hit {
            provider: account.provider,
            account: account.id(),
            conversation: found.id().to_owned(),
            transcript: found.path.clone(),
            directory: found.directory().to_owned(),
            directory_gone: !found.directory().is_dir(),
            place,
            title: found.title.clone(),
            branch: summary.branch.clone(),
            model: summary.model.clone(),
            updated_at_unix_ms: found.updated_at_unix_ms,
            messages: summary.messages(),
            last_prompt: shown(summary.last_prompt.as_deref()),
            last_reply: shown(summary.last_reply.as_deref()),
            passage: query
                .passage_of_with_place(keys, place_name, &said, &[], LEAD)
                .map(|(_, passage)| passage),
        }
    }
}

/// An excerpt as the app's picker cuts it.
#[cfg(feature = "host")]
fn shown(excerpt: Option<&str>) -> Option<String> {
    let (text, limit) = crate::scan::shown_excerpt(excerpt?);
    let mut shown: String = text.chars().take(limit).collect();
    if text.chars().nth(limit).is_some() {
        shown.push('…');
    }
    Some(shown)
}

/// Looks up the innermost of a search's places that holds each folder, unless
/// a directory elsewhere holds it further in, memoized by folder.
#[cfg(feature = "host")]
struct PlaceLookup<'a> {
    places: HashMap<&'a Path, (usize, usize)>,
    elsewhere: HashMap<&'a Path, usize>,
    folders: HashMap<&'a Path, Option<usize>>,
}

#[cfg(feature = "host")]
impl<'a> PlaceLookup<'a> {
    fn new(search: &'a Search) -> Self {
        let mut places: HashMap<&'a Path, (usize, usize)> =
            HashMap::with_capacity(search.places.len());
        for (index, place) in search.places.iter().enumerate() {
            let depth = place.root.components().count();
            places
                .entry(place.root.as_path())
                .and_modify(|entry| *entry = (*entry).max((depth, index)))
                .or_insert((depth, index));
        }
        let mut elsewhere: HashMap<&'a Path, usize> =
            HashMap::with_capacity(search.elsewhere.len());
        for root in &search.elsewhere {
            let depth = root.components().count();
            elsewhere
                .entry(root.as_path())
                .and_modify(|entry| *entry = (*entry).max(depth))
                .or_insert(depth);
        }
        Self {
            places,
            elsewhere,
            folders: HashMap::new(),
        }
    }

    fn find(&mut self, directory: &'a Path) -> Option<usize> {
        if self.places.is_empty() {
            return None;
        }
        if let Some(&cached) = self.folders.get(directory) {
            return cached;
        }
        let mut best_place: Option<(usize, usize)> = None;
        let mut best_elsewhere: Option<usize> = None;
        for ancestor in directory.ancestors() {
            if let Some(&entry) = self.places.get(ancestor) {
                best_place = Some(best_place.map_or(entry, |best| best.max(entry)));
            }
            if let Some(&depth) = self.elsewhere.get(ancestor) {
                best_elsewhere = Some(best_elsewhere.map_or(depth, |best| best.max(depth)));
            }
        }
        let found = best_place
            .filter(|(place, _)| best_elsewhere.is_none_or(|elsewhere| *place >= elsewhere))
            .map(|(_, index)| index);
        self.folders.insert(directory, found);
        found
    }
}

/// A reading kept for the next search, and the cache it holds with it.
#[cfg(feature = "host")]
#[derive(Default)]
struct Kept {
    index: Mutex<Option<Index>>,
    /// Whether a thread waits to let the reading go.
    expiring: AtomicBool,
}

#[cfg(feature = "host")]
impl Kept {
    /// Lets the reading go once nobody has searched it for `idle`. One thread
    /// sleeps until then, however many searches come.
    fn expire(&'static self, idle: Duration) {
        if self.expiring.swap(true, Ordering::AcqRel) {
            return;
        }
        let waiting = std::thread::Builder::new()
            .name("cagents-history-index".into())
            .spawn(move || {
                let mut left = idle;
                loop {
                    std::thread::sleep(left);
                    let mut index = self.index.lock().unwrap_or_else(|p| p.into_inner());
                    left = index.as_ref().map_or(Duration::ZERO, |index| {
                        idle.saturating_sub(index.used.elapsed())
                    });
                    if left.is_zero() {
                        let gone = index.take();
                        // Under the lock, so the next search waits for it anew.
                        self.expiring.store(false, Ordering::Release);
                        drop(index);
                        // Saving can wait for another's use of the catalog, so
                        // no search waits for it.
                        if let Some(mut gone) = gone {
                            gone.listing.finish();
                        }
                        return;
                    }
                }
            });
        if let Err(error) = waiting {
            // The next search asks again.
            self.expiring.store(false, Ordering::Release);
            tracing::warn!(%error, "a search's reading of the histories stays until the next search");
        }
    }
}

/// What was said of a search, and why that may not be all.
#[cfg(feature = "host")]
#[derive(Clone, Default)]
struct Said {
    heard: Arc<[Heard]>,
    unsearched: Option<Unsearched>,
}

#[cfg(feature = "host")]
impl Said {
    /// What came of looking for `asked` in every message.
    fn of(asked: &str, messages: Result<Messages, String>) -> Self {
        let said = match messages {
            Ok(messages) => Self {
                unsearched: messages.unsearched(),
                heard: messages.heard.into(),
            },
            Err(_) => Self {
                unsearched: Some(Unsearched::Failed),
                ..Self::default()
            },
        };
        // With nothing to look for, no message is left out.
        let looks = !Query::new(asked).text().is_empty();
        Self {
            unsearched: said.unsearched.filter(|_| looks),
            ..said
        }
    }
}

/// Searches the histories of the accounts this computer has, keeping what
/// it read for the next search.
#[cfg(feature = "host")]
pub(crate) fn installation(search: Search, store: Option<PathBuf>) -> Result<wire::Found, String> {
    static KEPT: Kept = Kept {
        index: Mutex::new(None),
        expiring: AtomicBool::new(false),
    };
    let kept = || KEPT.index.lock().unwrap_or_else(|p| p.into_inner());
    // Only for a later page: another search can hold the reading for a while.
    let before = if search.from > 0 {
        kept().as_ref().and_then(|index| index.said_before(&search))
    } else {
        None
    };
    // What was said is searched as far as it was read: a client takes
    // `reading` to mean the listing, and asks again at once until that is
    // done. `unsearched` tells it of the rest, which can take far longer.
    let said = match before {
        Some(said) => said,
        None if search.exact.is_some() => Said::default(),
        None => {
            let asked = asked_of_messages(&search.query);
            Said::of(
                asked,
                crate::messages::installation(asked, store.as_deref()),
            )
        }
    };
    let mut index = kept();
    let now = Instant::now();
    // Held across a new reading, which then reads only what changed.
    let cache = crate::device::cache();
    if index
        .as_ref()
        .is_some_and(|index| !index.reading() && now.duration_since(index.opened) > FRESH)
    {
        *index = None;
    }
    if index.is_none() {
        let registry = Store::installation()
            .ok_or("This computer's accounts can't be read")?
            .load()
            .map_err(|error| error.to_string())?;
        let homes = Homes::installation();
        let accounts = registry
            .accounts(homes.as_ref())
            .into_iter()
            .map(|account| {
                let label = registry.label(&account).unwrap_or_default().to_owned();
                (account, label)
            })
            .collect();
        *index = Some(Index::open(accounts, store, cache));
    }
    let index = index.as_mut().expect("opened above");
    index.used = now;
    KEPT.expire(IDLE);
    index.read_on(now + READING);
    let found = wire::Found {
        unsearched: said.unsearched,
        ..index.search(&search, &said.heard)
    };
    if search.exact.is_none() {
        index.said = Some((search.query, said));
    }
    Ok(found)
}

/// What to look for in every message. One letter is in nearly every
/// conversation, so only the listing is searched for it; in other scripts one
/// character, of more bytes, can be a word.
#[cfg(feature = "host")]
fn asked_of_messages(query: &str) -> &str {
    if query.trim().len() == 1 { "" } else { query }
}

#[cfg(all(test, feature = "host"))]
mod tests {
    use super::*;
    use serde_json::json;

    fn keys(title: &str, place: &str, asked: &str) -> Keys {
        Keys::new(
            title,
            place,
            Provider::Claude,
            "",
            Path::new("/work"),
            Some(&Summary {
                asked: asked.into(),
                ..Default::default()
            }),
        )
    }

    #[test]
    fn an_added_message_is_found_as_one_that_was_said() {
        let mut keys = keys("Tidy up", "shop", "check the invoice");
        let fit = |keys: &Keys, query| Query::new(query).fit(keys);
        assert_eq!(fit(&keys, "zürich ledger"), None);
        keys.add_said("Send the LEDGER\nto ZÜRICH");
        assert_eq!(fit(&keys, "zürich ledger"), Some(Fit::Together));
        assert_eq!(fit(&keys, "ledger to"), Some(Fit::Said));
        // One message ends as the next begins.
        assert_eq!(fit(&keys, "invoice send"), Some(Fit::Words));
    }

    #[test]
    fn every_word_must_match_and_the_closest_fit_ranks_first() {
        let query = Query::new(" Invoice  ROUNDING ");
        let fits = [
            keys("Invoice rounding", "", ""),
            keys("Fix invoice rounding", "shop", ""),
            keys("Fix preinvoice rounding", "shop", ""),
            keys("Rounding of an invoice", "shop", ""),
            keys("Tidy up", "shop", "why is invoice rounding off"),
            keys("Tidy up", "shop", "rounding of an invoice"),
            // One message ends as the next begins.
            keys("Tidy up", "shop", "check the invoice\nrounding is off"),
            Keys::new(
                "Invoice list",
                "",
                Provider::Claude,
                "Rounding",
                Path::new("/work"),
                None,
            ),
        ]
        .map(|keys| query.fit(&keys).unwrap());
        assert_eq!(
            fits,
            [
                Fit::Title,
                Fit::TitleWord,
                Fit::InTitle,
                Fit::Named,
                Fit::Said,
                Fit::Together,
                Fit::Words,
                Fit::Facts
            ]
        );
        assert!(fits.is_sorted());
        assert_eq!(query.fit(&keys("Fix invoice totals", "shop", "")), None);
        assert_eq!(
            Query::new("  ").fit(&keys("Anything", "", "")),
            Some(Fit::Title)
        );
    }

    /// The keys hold the start of what was asked and the last reply; a daemon
    /// that keeps every message knows of the rest.
    #[test]
    fn what_was_said_beyond_the_keys_counts_as_said() {
        let query = Query::new("invoice rounding");
        let titled = keys("Invoice list", "shop", "tidy the list");
        let told = |words, together, whole| {
            let more = Told {
                words,
                whole,
                together,
            };
            query.fit_told(&titled, more)
        };
        assert_eq!(told(0, false, false), None);
        assert_eq!(told(0b01, false, false), None, "the title has that word");
        assert_eq!(told(0b10, false, false), Some(Fit::Words));
        assert_eq!(told(0b11, false, false), Some(Fit::Words));
        assert_eq!(told(0b11, true, false), Some(Fit::Together));
        assert_eq!(told(0b11, true, true), Some(Fit::Said));
        // The title still says more.
        let named = keys("Invoice rounding", "", "");
        let all = Told {
            words: 0b11,
            whole: true,
            together: true,
        };
        assert_eq!(query.fit_told(&named, all), Some(Fit::Title));

        // What an answer to a shorter query told answers a longer one.
        let longer = Query::new("Invoice rounding off");
        assert_eq!(
            longer.told(["the invoice\u{2026}", "ROUNDING offers"]),
            Told {
                words: 0b111,
                whole: false,
                together: false,
            }
        );
        assert!(query.told(["an Invoice rounding"]).whole);
        let apart = query.told(["rounding an invoice"]);
        assert!(apart.together && !apart.whole);
        assert_eq!(query.told([]), Told::default());
    }

    /// The letters of several words are in most long titles.
    #[test]
    fn only_a_query_of_one_word_finds_a_title_by_its_letters() {
        let titled = keys("Fix invoice rounding", "", "");
        assert_eq!(Query::new("invrnd").fit(&titled), Some(Fit::Loose));
        assert_eq!(Query::new("inv rnd").fit(&titled), None);
    }

    #[test]
    fn a_passage_prefers_the_words_together() {
        let query = Query::new("invoice rounding");
        let said = "rounding first, then the invoice\n rounding itself";
        let keys = keys("Tidy up", "", said);
        let beside = |shown: &str| query.passage(&keys, &[said], &[shown], 9);
        let together = Some("…the invoice rounding itself".to_owned());
        assert_eq!(beside(""), together);
        // Messages shown with it say only one of the words, or both apart.
        assert_eq!(beside("send the invoice"), together);
        assert_eq!(beside("rounding the invoice"), together);
        assert_eq!(beside("is Invoice\nrounding off?"), None);
    }

    #[test]
    fn a_passage_is_about_the_word_the_messages_beside_it_lack() {
        let query = Query::new("invoice rounding");
        let said = "the invoice is late, and its rounding is off";
        let passage = query.passage(&keys("Tidy up", "", said), &[said], &["Invoice"], 5);
        assert_eq!(passage.as_deref(), Some("…its rounding is off"));
    }

    /// One word of several is in many messages, and says little of why the
    /// conversation was found.
    #[test]
    fn a_passage_is_from_the_message_with_most_of_the_words() {
        let query = Query::new("invoice rounding fails");
        let passage = |said: &[&str], lead| {
            let keys = keys("Tidy up", "", &said.join("\n"));
            query.passage_of(&keys, said, &[], lead)
        };
        let some = |index, passage: &str| Some((index, passage.to_owned()));
        let most = "rounding of an invoice fails";
        assert_eq!(
            passage(&["an invoice came", most, "an invoice that fails"], LEAD),
            some(1, most)
        );
        // The first of those alike, and the earlier word.
        assert_eq!(
            passage(&["it fails", "an invoice", "one invoice"], LEAD),
            some(1, "an invoice")
        );
        // Around the word near which most of the others are.
        let far = format!("invoice {} rounding fails", "a ".repeat(200));
        let (_, near) = passage(&[&far], 5).unwrap();
        assert!(near.ends_with("rounding fails"), "{near}");
    }

    /// The row marks the match that starts a word, so its line is around that.
    #[test]
    fn a_passage_is_around_a_whole_word_before_a_part_of_one() {
        let passage = |said| Query::new("port").passage(&keys("", "", said), &[said], &[], 6);
        assert_eq!(
            passage("an important fix, then port it").as_deref(),
            Some("…then port it")
        );
        assert_eq!(passage("so important").as_deref(), Some("so important"));
    }

    #[test]
    fn a_passage_shows_the_words_around_a_match_the_title_does_not_show() {
        let query = Query::new("invoice İzmir");
        let keys = keys("Fix invoice rounding", "", "");
        let said = format!(
            "{} the office in İzmir sends {}",
            "a ".repeat(60),
            "b ".repeat(200)
        );
        let passage = query
            .passage(&keys, &["nothing", &said], &[], LEAD)
            .unwrap();
        assert!(
            passage.starts_with('…') && passage.ends_with('…'),
            "{passage}"
        );
        assert!(passage.contains("office in İzmir sends"), "{passage}");
        assert!(passage.chars().count() <= PASSAGE + 2);
        assert_eq!(
            Query::new("invoice").passage(&keys, &["the invoice"], &[], LEAD),
            None
        );
    }

    /// A client without this crate spells the request and reads the reply on
    /// its own.
    #[test]
    fn a_client_without_the_catalog_speaks_this_services_wire() {
        let search = Search {
            query: "invoice".into(),
            limit: 3,
            ..Default::default()
        };
        let asked = serde_json::from_str(&search.request().unwrap()).unwrap();
        assert!(matches!(asked, crate::wire::Request::Search(read) if read == search));
        let found = wire::Found {
            matched: 7,
            ..Default::default()
        };
        let reply = serde_json::to_string(&crate::wire::Reply::Search(found.clone())).unwrap();
        // As a daemon from before the field writes it.
        assert!(!reply.contains("unsearched"));
        assert_eq!(wire::Found::of_reply(&reply).unwrap(), found);
        let found = wire::Found {
            unsearched: Some(Unsearched::Reading),
            ..found
        };
        let reply = serde_json::to_string(&crate::wire::Reply::Search(found.clone())).unwrap();
        assert_eq!(wire::Found::of_reply(&reply).unwrap(), found);
    }

    #[test]
    fn a_search_says_why_what_was_said_was_not_all_looked_through() {
        let reading = || Messages {
            reading: true,
            ..Default::default()
        };
        let unsearched = |query, messages| Said::of(asked_of_messages(query), messages).unsearched;
        assert_eq!(unsearched("invoice", Ok(Messages::default())), None);
        assert_eq!(
            unsearched("invoice", Ok(reading())),
            Some(Unsearched::Reading)
        );
        assert_eq!(
            unsearched("invoice", Err("damaged".into())),
            Some(Unsearched::Failed)
        );
        // The newest are asked for, which nothing said can add to.
        assert_eq!(unsearched(" ", Ok(reading())), None);
        assert_eq!(unsearched("", Err("damaged".into())), None);
        // One letter is looked for in the listing alone.
        assert_eq!(unsearched("a", Ok(reading())), None);
    }

    #[test]
    fn a_reading_goes_once_nobody_has_searched_it_for_a_while() {
        const IDLE: Duration = Duration::from_millis(300);
        let kept: &'static Kept = Box::leak(Box::default());
        let cache = Arc::<Cache>::default();
        let search = || {
            let mut index = kept.index.lock().unwrap();
            index
                .get_or_insert_with(|| Index::open(Vec::new(), None, cache.clone()))
                .used = Instant::now();
            kept.expire(IDLE);
        };
        let gone = || {
            let deadline = Instant::now() + Duration::from_secs(10);
            // The cache goes with it.
            while Arc::strong_count(&cache) > 1 {
                assert!(Instant::now() < deadline, "the reading stayed");
                std::thread::sleep(Duration::from_millis(5));
            }
            Instant::now()
        };
        search();
        std::thread::sleep(IDLE / 2);
        let last = Instant::now();
        search();
        assert!(gone() - last >= IDLE, "it went while it was searched");
        assert!(kept.index.lock().unwrap().is_none());
        // So does a later one.
        search();
        gone();
    }

    /// Whoever searched left before everything was read.
    #[test]
    fn a_reading_that_goes_unfinished_keeps_what_it_read() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("claude");
        let transcripts = home.join("projects/shop");
        std::fs::create_dir_all(&transcripts).unwrap();
        for _ in 0..=crate::FIRST_PAGE {
            let id = uuid::Uuid::new_v4();
            let record = json!({
                "type": "user", "sessionId": id, "cwd": root.path(),
                "message": {"role": "user", "content": "Fix the invoice rounding"},
            });
            std::fs::write(
                transcripts.join(format!("{id}.jsonl")),
                format!("{record}\n"),
            )
            .unwrap();
        }
        let store = root.path().join("cache/catalog");
        let account = Account::linked(Provider::Claude, uuid::Uuid::new_v4(), home);
        let cache = Arc::<Cache>::default();
        let mut index = Index::open(
            vec![(account, "Work".into())],
            Some(store.clone()),
            cache.clone(),
        );
        let cancel = AtomicBool::new(false);
        index.read = index.listing.read(0, crate::FIRST_PAGE, None, &cancel).read;
        assert!(index.reading());
        assert!(!store.exists());

        let kept: &'static Kept = Box::leak(Box::default());
        *kept.index.lock().unwrap() = Some(index);
        kept.expire(Duration::from_millis(1));
        let deadline = Instant::now() + Duration::from_secs(10);
        while Arc::strong_count(&cache) > 1 {
            assert!(Instant::now() < deadline, "the reading stayed");
            std::thread::sleep(Duration::from_millis(5));
        }
        let saved: usize = rusqlite::Connection::open(&store)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM entries", [], |row| row.get(0))
            .unwrap();
        assert_eq!(saved, crate::FIRST_PAGE);
    }

    #[test]
    fn a_later_page_is_of_what_the_first_was_found_by() {
        let mut index = Index::open(Vec::new(), None, Arc::default());
        let search = |query: &str, from| Search {
            query: query.into(),
            from,
            ..Default::default()
        };
        assert!(index.said_before(&search("invoice", 30)).is_none());
        let said = Said {
            heard: Arc::default(),
            unsearched: Some(Unsearched::Reading),
        };
        index.said = Some(("invoice".into(), said.clone()));
        let page = index.said_before(&search("invoice", 30)).unwrap();
        assert!(Arc::ptr_eq(&page.heard, &said.heard));
        // Nor does it claim more was looked through by then.
        assert_eq!(page.unsearched, said.unsearched);
        assert!(index.said_before(&search("invoice", 0)).is_none());
        assert!(index.said_before(&search("invoices", 30)).is_none());
    }

    #[test]
    fn one_letter_is_not_looked_for_in_every_message() {
        assert_eq!(asked_of_messages(" a "), "");
        assert_eq!(asked_of_messages("ab"), "ab");
        assert_eq!(asked_of_messages("税"), "税");
    }

    #[test]
    fn a_search_reads_an_accounts_history_and_says_where_each_ran() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("claude");
        let project = root.path().join("shop");
        let transcripts = home.join("projects/shop");
        std::fs::create_dir_all(&transcripts).unwrap();
        std::fs::create_dir_all(project.join("linked")).unwrap();
        let ids = [
            "f0e49307-af96-4edd-b23f-60b185fe4fea",
            "0b9c5a55-5cc0-4cf4-9b2a-0f5f7a4c6f11",
            "7d0a0b5e-3f5e-4f0b-8f8c-2f6f0a1f9b22",
        ];
        for (id, directory, asked) in [
            (ids[0], project.clone(), "Fix the invoice rounding drift"),
            (ids[1], project.join("linked"), "Write the release notes"),
            (
                ids[2],
                root.path().join("gone"),
                "Rename the invoice module",
            ),
        ] {
            let record = json!({
                "type": "user", "sessionId": id, "cwd": directory,
                "timestamp": "2026-07-01T10:00:00Z",
                "message": {"role": "user", "content": asked},
            });
            std::fs::write(
                transcripts.join(format!("{id}.jsonl")),
                format!("{record}\n"),
            )
            .unwrap();
        }
        let account = Account::linked(Provider::Claude, uuid::Uuid::new_v4(), home);
        let id = account.id();
        let mut index = Index::open(vec![(account, "Work".into())], None, Arc::default());
        index.read_on(Instant::now() + Duration::from_secs(10));
        assert!(!index.reading());

        let places = vec![
            wire::Place {
                root: project.clone(),
                name: "shop".into(),
            },
            wire::Place {
                root: project.join("linked"),
                name: "shop notes".into(),
            },
        ];
        let search = |query: &str, placed_only| Search {
            query: query.into(),
            places: places.clone(),
            placed_only,
            limit: 10,
            ..Default::default()
        };
        let found = index.search(&search("invoice", false), &[]);
        let mut hits: Vec<_> = found
            .hits
            .iter()
            .map(|hit| hit.conversation.as_str())
            .collect();
        hits.sort_unstable();
        assert_eq!(hits, [ids[2], ids[0]]);
        assert_eq!(found.matched, 2);

        // "Rename the invoice module" has the letters of "rele" in order.
        let written = index.search(&search("rele", false), &[]);
        assert_eq!(written.matched, 1);
        assert_eq!(written.hits[0].conversation, ids[1]);
        let loose = index.search(&search("rnme", false), &[]);
        assert_eq!(loose.matched, 1);
        assert_eq!(loose.hits[0].conversation, ids[2]);

        let placed = index.search(&search("", true), &[]);
        assert_eq!(placed.matched, 2);
        let linked = placed
            .hits
            .iter()
            .find(|hit| hit.conversation == ids[1])
            .unwrap();
        assert_eq!((linked.place, linked.directory_gone), (Some(1), false));

        // Leaving the inner project out doesn't make its conversations the
        // outer one's, while a directory that is both is still searched.
        let outer = |elsewhere: PathBuf, exact: Option<&str>| {
            let outer = Search {
                places: places[..1].to_vec(),
                elsewhere: vec![elsewhere],
                exact: exact.map(|exact| (id.clone(), exact.into())),
                ..search("", true)
            };
            let found = index.search(&outer, &[]);
            assert_eq!(found.matched, found.hits.len());
            found
                .hits
                .into_iter()
                .map(|hit| hit.conversation)
                .collect::<Vec<_>>()
        };
        assert_eq!(outer(project.join("linked"), None), [ids[0]]);
        assert!(outer(project.join("linked"), Some(ids[1])).is_empty());
        assert_eq!(outer(project.clone(), None).len(), 2);

        let exact = Search {
            exact: Some((id.clone(), ids[2].into())),
            ..search("", false)
        };
        let exact = index.search(&exact, &[]);
        assert_eq!(exact.hits.len(), 1);
        assert!(exact.hits[0].directory_gone);
        assert_eq!(exact.hits[0].account, id);

        // Said in the middle, where the listing keeps nothing of it.
        let heard = [Heard {
            provider: Provider::Claude,
            conversation: ids[1].into(),
            words: 0b1,
            whole: true,
            together: true,
            passages: vec![Passage {
                by_reader: false,
                text: "It is the marmalade clause".into(),
            }],
        }];
        let found = index.search(&search("marmalade", true), &heard);
        assert_eq!(found.matched, 1);
        assert_eq!(found.hits[0].conversation, ids[1]);
        assert_eq!(
            found.hits[0].passage.as_deref(),
            Some("It is the marmalade clause")
        );
    }

    #[test]
    fn prebuilt_keys_and_lazy_fit_match_direct_keys_across_tiers() {
        let summary = Summary {
            id: "s1".into(),
            directory: PathBuf::from("/w/Shop"),
            model: Some("Claude-Sonnet".into()),
            branch: Some("Feat/Rounding".into()),
            asked: "Check\tthe  Invoice\x0bline\nSend LEDGER to ZÜRICH".into(),
            last_reply: Some("All   DONE\nin İzmir".into()),
            ..Default::default()
        };
        let direct = Keys::new(
            "Fix xa-a-a xå-å-å",
            "Shop › Main",
            Provider::Claude,
            "Work",
            Path::new("/w/Shop"),
            Some(&summary),
        );
        let mut prebuilt = Keys::without_place(
            "Fix xa-a-a xå-å-å",
            Provider::Claude,
            "",
            Path::new("/w/Shop"),
            Some(&summary),
        );
        prebuilt.set_place("Shop › Main");
        prebuilt.add_fact("Work");

        for text in [
            "",
            "fix xa-a-a xå-å-å",
            "a-a",
            "å-å",
            "xa-a",
            "fix main",
            "check the invoice line",
            "ledger zürich",
            "invoice zürich",
            "invoice work",
            "invoice claude-sonnet",
            "invoice feat/rounding",
            "izmir",
            "fxa",
            "xåå",
            "missing",
            "invoice missing",
        ] {
            let query = Query::new(text);
            assert_eq!(
                query.fit(&prebuilt),
                query.fit(&direct),
                "fit mismatch for query={text:?}"
            );
        }

        // `fit_with` skips computing `more` when title, place, or kept `said`
        // already ranks the conversation at least as high as `Fit::Said`.
        let mut called = false;
        let query = Query::new("fix main");
        assert_eq!(
            query.fit_with(&direct, || {
                called = true;
                Told::default()
            }),
            Some(Fit::Named)
        );
        assert!(!called, "Named hit should not compute `more`");

        let query = Query::new("invoice rounding");
        let passages = ["The INVOICE was sent", "rounding is off"];
        let lower: Vec<String> = passages.iter().map(|p| lowercase(p)).collect();
        assert_eq!(
            query.told_lower(lower.iter().map(String::as_str)),
            query.told(passages)
        );
    }
}
