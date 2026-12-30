//! What quick open lists for a query, and in what order.
//!
//! A query names files the way people remember them: by part of the file
//! name, often abbreviated, sometimes with a folder to tell two apart. Each
//! word of the query must match a file's path, and a match in the file name
//! ranks above one only in its folders. A `:line` suffix, as compilers
//! print it, goes to that line, and a query of only `:line` goes to a line of
//! the open file.
//!
//! Matching ignores ASCII case only. Folding ASCII keeps every byte offset
//! the same in the folded and original text, so highlights need no mapping
//! back; other letters match as typed.
use super::*;
use cagents_ui_kit::interaction::{Ends, UniformRows};
use std::{cmp::Ordering, ops::Range};

/// The most rows the palette shows at once.
pub(super) const LIMIT: usize = 40;

pub(super) use crate::launch::LineTarget;
use crate::launch::split_line;

/// A parsed quick-open query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Query {
    /// ASCII-lowercased words, each of which a path must match.
    terms: Vec<String>,
    /// Where to go in the chosen file.
    pub line: Option<LineTarget>,
    /// The query named only a place, as `:42` does: a line of the open file.
    pub line_only: bool,
}

impl Query {
    pub fn parse(raw: &str) -> Self {
        let raw = raw.trim();
        let (path, line) = split_line(raw);
        Self {
            terms: path
                .split_whitespace()
                .map(str::to_ascii_lowercase)
                .collect(),
            line,
            line_only: raw.starts_with(':') && path.trim().is_empty(),
        }
    }
}

/// One file quick open can offer, prepared once per listing so a keystroke
/// only compares text.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub(super) path: PathBuf,
    /// The path as shown.
    pub(super) text: String,
    /// `text` with ASCII letters lowercased; byte offsets match `text`.
    folded: String,
    /// Where the file name starts in `text`.
    pub(super) name: usize,
    /// Which letters the path holds; see [`bag`].
    bag: u64,
}

impl Candidate {
    pub fn new(path: PathBuf) -> Self {
        let text = path.to_string_lossy().into_owned();
        let folded = text.to_ascii_lowercase();
        let name = text.rfind('/').map_or(0, |slash| slash + 1);
        Self {
            path,
            bag: bag(&folded),
            text,
            folded,
            name,
        }
    }
}

/// The set of characters in `folded`, one bit each for ASCII letters and
/// digits and one for everything else, so a path missing any of a word's
/// characters is passed over without reading it.
fn bag(folded: &str) -> u64 {
    folded.bytes().fold(0, |bag, byte| {
        bag | 1
            << match byte {
                b'a'..=b'z' => byte - b'a',
                b'0'..=b'9' => byte - b'0' + 26,
                b'/' => 36,
                b'.' => 37,
                b'_' => 38,
                b'-' => 39,
                _ => 40,
            }
    })
}

/// How one word matched a path. Lower tiers rank first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Tier {
    /// The file name is the word.
    Name,
    /// The file name starts with the word.
    NamePrefix,
    /// The word starts a part of the file name, as `widget` in `repository_widget.rs`.
    NameWord,
    /// The word's letters start the parts of the file name, in order, as
    /// `ew` and `rwid` do in `editor_widget.rs` and `repository_widget.rs`.
    NameInitials,
    /// The word is somewhere in the file name.
    NameInside,
    /// The word starts a folder or a part of one, as `src/app`.
    PathWord,
    /// The word is somewhere in the path.
    PathInside,
    /// The word's letters appear in order in the file name.
    NameLetters,
    /// The word's letters appear in order in the path.
    PathLetters,
}

/// Whether `index` in `text` starts a word: the start of the text, after a
/// separator, or at a capital after a lowercase letter.
fn starts_word(text: &str, index: usize) -> bool {
    let bytes = text.as_bytes();
    index == 0
        || matches!(bytes[index - 1], b'/' | b'_' | b'-' | b'.' | b' ')
        || (bytes[index - 1].is_ascii_lowercase() && bytes[index].is_ascii_uppercase())
}

/// The first occurrence of `word` in `folded[from..]` that starts a word of
/// `text`, else the first occurrence; with whether it starts a word.
fn find(text: &str, folded: &str, from: usize, word: &str) -> Option<(usize, bool)> {
    let mut first = None;
    for (index, _) in folded[from..].match_indices(word) {
        let index = from + index;
        if starts_word(text, index) {
            return Some((index, true));
        }
        first.get_or_insert(index);
    }
    first.map(|index| (index, false))
}

/// How `word`'s characters fell in order in a path.
#[derive(Debug, Clone, Copy)]
struct Letters {
    /// Where the first character matched.
    anchor: usize,
    /// Each break between runs of adjacent characters costs more than the
    /// characters skipped, and a run that starts mid-word costs a little
    /// more, so `rwid` reads `repository_widget` before `report_window`.
    penalty: usize,
    /// Every run starts a word.
    initials: bool,
}

/// Where `word`'s characters fall, in order, in `folded[from..]`.
///
/// The first character is tried both where it first starts a word and where
/// it first appears, since either can be the only one the rest follow, as
/// `ae` needs the first `a` of `cabe_a.rs`. Later characters take the next
/// occurrence, which keeps runs together. Initials outrank any other
/// alignment, as their tier does.
fn letters(text: &str, folded: &str, from: usize, word: &str) -> Option<Letters> {
    let wanted = word.chars().next()?;
    let mut plain = None;
    let mut boundary = None;
    for (offset, character) in folded[from..].char_indices() {
        if character != wanted {
            continue;
        }
        let index = from + offset;
        plain.get_or_insert(index);
        if starts_word(text, index) {
            boundary = Some(index);
            break;
        }
    }
    let from_boundary = boundary.and_then(|anchor| letters_from(text, folded, anchor, word, None));
    let from_plain = plain
        .filter(|&anchor| Some(anchor) != boundary)
        .and_then(|anchor| letters_from(text, folded, anchor, word, None));
    match (from_boundary, from_plain) {
        (Some(a), Some(b)) => Some(std::cmp::min_by_key(a, b, |letters| {
            (!letters.initials, letters.penalty)
        })),
        (a, b) => a.or(b),
    }
}

/// [`letters`] with the first character at `anchor`, recording each
/// character's position in `positions` when asked.
fn letters_from(
    text: &str,
    folded: &str,
    anchor: usize,
    word: &str,
    mut positions: Option<&mut Vec<usize>>,
) -> Option<Letters> {
    let mut at = anchor;
    let mut previous_end = None;
    let mut first = None;
    let mut last = anchor;
    let mut penalty = 0;
    let mut initials = true;
    let mut count = 0;
    for wanted in word.chars() {
        let index = if first.is_none() {
            anchor
        } else {
            at + folded[at..].find(wanted)?
        };
        if previous_end != Some(index) {
            penalty += 8;
            if !starts_word(text, index) {
                penalty += 4;
                initials = false;
            }
        }
        if let Some(positions) = positions.as_deref_mut() {
            positions.push(index);
        }
        first.get_or_insert(index);
        last = index;
        count += 1;
        at = index + wanted.len_utf8();
        previous_end = Some(at);
    }
    Some(Letters {
        anchor,
        penalty: penalty + (last + 1).saturating_sub(first? + count),
        initials,
    })
}

/// Where a word matched, to highlight it.
#[derive(Debug, Clone, Copy)]
enum Span {
    /// The word itself, starting here.
    Text(usize),
    /// The word's characters, the first of them here.
    Letters(usize),
}

/// How well `word` matches `candidate`, as a tier, a penalty within it and
/// where.
fn score(candidate: &Candidate, word: &str) -> Option<(Tier, usize, Span)> {
    let (text, folded, name) = (&candidate.text, &candidate.folded, candidate.name);
    let file = &folded[name..];
    let mut name_letters = None;
    if !word.contains('/') {
        if file == word {
            return Some((Tier::Name, 0, Span::Text(name)));
        }
        if file.starts_with(word) {
            return Some((Tier::NamePrefix, file.len() - word.len(), Span::Text(name)));
        }
        let inside = find(text, folded, name, word);
        if let Some((index, true)) = inside {
            return Some((Tier::NameWord, index - name, Span::Text(index)));
        }
        name_letters = letters(text, folded, name, word);
        if let Some(letters) = name_letters.filter(|letters| letters.initials) {
            return Some((
                Tier::NameInitials,
                letters.penalty,
                Span::Letters(letters.anchor),
            ));
        }
        if let Some((index, _)) = inside {
            return Some((Tier::NameInside, index - name, Span::Text(index)));
        }
    }
    if let Some((index, boundary)) = find(text, folded, 0, word) {
        // Nearer the file name is more specific.
        let distance = name.saturating_sub(index);
        let tier = if boundary {
            Tier::PathWord
        } else {
            Tier::PathInside
        };
        return Some((tier, distance, Span::Text(index)));
    }
    if let Some(letters) = name_letters {
        return Some((
            Tier::NameLetters,
            letters.penalty,
            Span::Letters(letters.anchor),
        ));
    }
    letters(text, folded, 0, word).map(|letters| {
        (
            Tier::PathLetters,
            letters.penalty,
            Span::Letters(letters.anchor),
        )
    })
}

/// The byte ranges of `candidate.text` that `word` matched, as [`score`]
/// matched it.
fn highlight(candidate: &Candidate, word: &str, ranges: &mut Vec<Range<usize>>) {
    let (text, folded) = (&candidate.text, &candidate.folded);
    match score(candidate, word) {
        Some((_, _, Span::Text(index))) => ranges.push(index..index + word.len()),
        Some((_, _, Span::Letters(anchor))) => {
            let mut positions = Vec::with_capacity(word.len());
            letters_from(text, folded, anchor, word, Some(&mut positions));
            ranges.extend(positions.into_iter().map(|index| {
                index..index + text[index..].chars().next().map_or(1, char::len_utf8)
            }));
        }
        None => {}
    }
}

/// A file quick open lists, with the parts of its path the query matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Ranked {
    pub index: usize,
    pub highlights: Vec<Range<usize>>,
}

/// What [`rank`] found.
#[derive(Debug, Default)]
pub(super) struct Ranking {
    /// The best matches, best first, at most [`LIMIT`] of them.
    pub rows: Vec<Ranked>,
    /// Every candidate that matched, in listing order: all a longer query
    /// can match.
    pub matched: Vec<usize>,
}

/// The files that match `query`, best first, looking only at `within` when
/// given, as when a longer query narrows the last one's matches.
///
/// Every word must match. A file ranks by its worst-matching word, then by
/// how loosely the words matched, then by how recently it was opened, as
/// `recent` lists paths most recent first, then by the shorter path. With no
/// words, recent files come first, then the rest in listing order.
pub(super) fn rank(
    candidates: &[Candidate],
    query: &Query,
    recent: &[PathBuf],
    within: Option<&[usize]>,
) -> Ranking {
    // Each candidate's place among the recent files, looked up once rather
    // than in every comparison.
    let mut places: std::collections::HashMap<&Path, usize> =
        std::collections::HashMap::with_capacity(recent.len());
    for (place, path) in recent.iter().enumerate() {
        places.entry(path.as_path()).or_insert(place);
    }
    let recency = |candidate: &Candidate| {
        places
            .get(candidate.path.as_path())
            .copied()
            .unwrap_or(usize::MAX)
    };
    if query.terms.is_empty() {
        // Recent files first, then the shallowest files by name, so the
        // folder's own files lead rather than whatever the walk met first.
        let mut first: Vec<(usize, usize)> = candidates
            .iter()
            .enumerate()
            .filter_map(|(index, candidate)| Some((*places.get(candidate.path.as_path())?, index)))
            .collect();
        first.sort_unstable();
        let mut rest: Vec<usize> = candidates
            .iter()
            .enumerate()
            .filter(|(_, candidate)| recency(candidate) == usize::MAX)
            .map(|(index, _)| index)
            .collect();
        let shallow = |&a: &usize, &b: &usize| {
            let (a, b) = (&candidates[a].text, &candidates[b].text);
            (a.matches('/').count(), a).cmp(&(b.matches('/').count(), b))
        };
        let wanted = LIMIT.saturating_sub(first.len());
        if wanted == 0 {
            rest.clear();
        } else if rest.len() > wanted {
            rest.select_nth_unstable_by(wanted - 1, shallow);
            rest.truncate(wanted);
        }
        rest.sort_unstable_by(shallow);
        let rows = first
            .into_iter()
            .map(|(_, index)| index)
            .chain(rest)
            .take(LIMIT)
            .map(|index| Ranked {
                index,
                highlights: Vec::new(),
            })
            .collect();
        return Ranking {
            rows,
            matched: (0..candidates.len()).collect(),
        };
    }
    let bags: Vec<u64> = query.terms.iter().map(|term| bag(term)).collect();
    // Worst tier, summed penalty, recency, then the candidate.
    type Key = (Tier, usize, usize, usize);
    let score_one = |index: usize| -> Option<Key> {
        let candidate = &candidates[index];
        if bags.iter().any(|bag| candidate.bag & bag != *bag) {
            return None;
        }
        let mut worst = Tier::Name;
        let mut penalty = 0usize;
        for word in &query.terms {
            let (tier, cost, _) = score(candidate, word)?;
            worst = worst.max(tier);
            penalty = penalty.saturating_add(cost);
        }
        Some((worst, penalty, recency(candidate), index))
    };
    let mut keys: Vec<Key> = match within {
        Some(within) => within
            .iter()
            .filter_map(|&index| score_one(index))
            .collect(),
        None => (0..candidates.len()).filter_map(score_one).collect(),
    };
    let matched = keys.iter().map(|key| key.3).collect();
    let order = |left: &Key, right: &Key| -> Ordering {
        let (a, b) = (&candidates[left.3], &candidates[right.3]);
        (left.0, left.1, left.2)
            .cmp(&(right.0, right.1, right.2))
            .then_with(|| a.text.len().cmp(&b.text.len()))
            .then_with(|| a.text.cmp(&b.text))
    };
    if keys.len() > LIMIT {
        keys.select_nth_unstable_by(LIMIT - 1, order);
        keys.truncate(LIMIT);
    }
    keys.sort_by(order);
    let rows = keys
        .into_iter()
        .map(|(_, _, _, index)| {
            let candidate = &candidates[index];
            let mut highlights = Vec::new();
            for word in &query.terms {
                highlight(candidate, word, &mut highlights);
            }
            highlights.sort_by_key(|range| range.start);
            highlights.dedup();
            Ranked { index, highlights }
        })
        .collect();
    Ranking { rows, matched }
}

impl Query {
    /// Whether every file this query matches also matched `earlier`, so
    /// ranking can start from `earlier`'s matches: each of its words is
    /// still there, at least as long, and more may follow.
    fn narrows(&self, earlier: &Query) -> bool {
        !earlier.terms.is_empty()
            && earlier.terms.len() <= self.terms.len()
            && earlier
                .terms
                .iter()
                .zip(&self.terms)
                .all(|(before, now)| now.contains(before.as_str()))
    }
}

/// Splits `highlights` of a whole path into those in its folder, held to
/// the `folder` length shown without the trailing slash, and those in its
/// file name, which starts at `name`, counted from the name. A range across
/// the slash goes to both.
fn split_highlights(
    highlights: &[Range<usize>],
    name: usize,
    folder: usize,
) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
    let mut in_folder = Vec::new();
    let mut in_name = Vec::new();
    for range in highlights {
        let shown = range.start..range.end.min(folder);
        if !shown.is_empty() {
            in_folder.push(shown);
        }
        if range.end > name {
            in_name.push(range.start.max(name) - name..range.end - name);
        }
    }
    (in_folder, in_name)
}

/// `count` with its thousands set apart, as "50,000".
fn thousands(count: usize) -> String {
    let digits = count.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// The result rows, which the keyboard steps and scrolls by.
const ROWS: UniformRows = UniformRows {
    height: 40.0,
    gap: 2.0,
    padding: 0.0,
    rail_in_padding: false,
};
/// How many rows the list shows before it scrolls.
const VISIBLE_ROWS: usize = 12;
const QUERY_ID: &str = "ceditor.quick-open.query";
pub(super) const RESULTS_ID: &str = "ceditor.quick-open.results";

/// The open quick-open palette: the files of the tab it opened over, listed
/// once, and the rows the current query ranks from them.
/// Every file of a folder, walked and prepared for ranking off the update
/// thread.
#[derive(Debug, Clone)]
pub struct Listing {
    candidates: Vec<Candidate>,
    /// Some folders couldn't be read, so their files are missing.
    skipped: bool,
    /// How many entries the walk looked at before it stopped short of
    /// every file.
    partial: Option<usize>,
}

pub(super) struct Palette {
    pub(super) query: String,
    parsed: Query,
    index: usize,
    card: CardId,
    candidates: Vec<Candidate>,
    recent: Vec<PathBuf>,
    rows: Vec<Ranked>,
    /// Every candidate the query matched, which a longer query narrows.
    matched: Vec<usize>,
    /// The query `rows` and `matched` were ranked for.
    ranked: Query,
    /// The files are still being read: a folder's walked, `candidates`
    /// holding what its tree has listed so far, or a Git tab's first list.
    pub(super) listing: bool,
    /// How many entries the walk looked at before it stopped short of
    /// every file.
    partial: Option<usize>,
    /// Why the list is incomplete when the files couldn't be read, or not
    /// from every folder.
    pub(super) trouble: Option<String>,
    generation: u64,
    cancel: CancellationToken,
}

/// The files among `files` as quick open offers them.
fn file_candidates(files: &[RepositoryFile]) -> Vec<Candidate> {
    files
        .iter()
        .filter(|file| !file.directory)
        .map(|file| Candidate::new(file.path.clone()))
        .collect()
}

impl Drop for Palette {
    /// A dismissed palette abandons the walk it started.
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl Palette {
    fn set_query(&mut self, query: String) {
        self.parsed = Query::parse(&query);
        self.query = query;
        // A new query means a new result list: start at its top.
        self.index = 0;
        let within = self.parsed.narrows(&self.ranked);
        self.rerank(within);
    }

    /// Ranks the candidates for the query, among the last matches only when
    /// `within` says the query can only narrow them.
    fn rerank(&mut self, within: bool) {
        let earlier = std::mem::take(&mut self.matched);
        let ranking = rank(
            &self.candidates,
            &self.parsed,
            &self.recent,
            within.then_some(earlier.as_slice()),
        );
        self.rows = ranking.rows;
        self.matched = ranking.matched;
        self.ranked = self.parsed.clone();
    }

    /// Replaces the candidates with a fuller listing, keeping the selected
    /// file selected when the reader moved to it or typed a query that
    /// found it, so Enter pressed as the walk lands opens what was shown.
    fn relist(&mut self, candidates: Vec<Candidate>) {
        let chosen = (self.index > 0 || !self.parsed.terms.is_empty())
            .then(|| self.path(self.selection()).map(Path::to_path_buf))
            .flatten();
        self.candidates = candidates;
        self.rerank(false);
        self.index = chosen
            .and_then(|chosen| (0..self.rows.len()).find(|&row| self.path(row) == Some(&chosen)))
            .unwrap_or(0);
    }

    /// How many rows the keyboard can move through.
    fn entries(&self) -> usize {
        if self.parsed.line_only {
            usize::from(self.parsed.line.is_some())
        } else {
            self.rows.len()
        }
    }

    /// The selection, held to the rows listed, so a shrinking result set
    /// never leaves the highlight off the end.
    pub(super) fn selection(&self) -> usize {
        self.index.min(self.entries().saturating_sub(1))
    }

    /// The path the row at `index` offers.
    pub(super) fn path(&self, index: usize) -> Option<&Path> {
        let row = self.rows.get(index)?;
        Some(&self.candidates[row.index].path)
    }

    /// Lists `paths` in place of the tab's files.
    #[cfg(test)]
    pub(super) fn list(&mut self, paths: Vec<PathBuf>) {
        self.listing = false;
        self.relist(paths.into_iter().map(Candidate::new).collect());
    }

    /// The message this palette's walk delivers when it lists `paths`.
    #[cfg(test)]
    pub(super) fn listed(&self, paths: Vec<PathBuf>) -> Message {
        Message::QuickOpenListed {
            generation: self.generation,
            result: Ok(Listing {
                candidates: paths.into_iter().map(Candidate::new).collect(),
                skipped: false,
                partial: None,
            }),
        }
    }

    fn reveal(&self) -> Task<Message> {
        cagents_ui_kit::interaction::reveal_list_selection(
            widget::Id::new(RESULTS_ID),
            self.selection(),
            ROWS.height,
            ROWS.gap,
        )
    }
}

impl Editor {
    /// Opens the palette over the active tab with `query` typed, or closes
    /// it when it is already open with nothing new to type.
    pub(super) fn open_quick_open(&mut self, query: &str) -> Task<Message> {
        if let Some(palette) = &mut self.quick_open {
            // A palette's own chord closes it, and the other one switches
            // between finding files and going to a line.
            if palette.parsed.line_only == query.starts_with(':') {
                return self.close_quick_open();
            }
            palette.set_query(query.to_owned());
            return self.focus_quick_open();
        }
        let Some(tab) = self.current() else {
            return Task::none();
        };
        let card = tab.id;
        let walk = tab.runtime.is_directory_only();
        let root = tab.runtime.descriptor.worktree.clone();
        // A Git tab's list names every file, once it is read. A folder's tree
        // lists only the folders opened in it, which stands in while the walk
        // runs.
        let recent = self.recent_files(card);
        let mut candidates = Vec::new();
        if walk {
            candidates = file_candidates(tab.runtime.listed_files());
            // The files visited lately are worth offering before the walk
            // reaches them.
            let listed: std::collections::HashSet<&Path> = candidates
                .iter()
                .map(|candidate| candidate.path.as_path())
                .collect();
            let missing: Vec<Candidate> = recent
                .iter()
                .filter(|path| !listed.contains(path.as_path()))
                .map(|path| Candidate::new(path.clone()))
                .collect();
            candidates.extend(missing);
        }
        self.quick_open_generation = self.quick_open_generation.wrapping_add(1);
        let generation = self.quick_open_generation;
        let cancel = CancellationToken::new();
        let mut palette = Palette {
            query: String::new(),
            parsed: Query::parse(""),
            index: 0,
            card,
            candidates,
            recent,
            rows: Vec::new(),
            matched: Vec::new(),
            ranked: Query::parse(""),
            listing: true,
            partial: None,
            trouble: None,
            generation,
            cancel: cancel.clone(),
        };
        palette.set_query(query.to_owned());
        self.quick_open = Some(palette);
        let listing = if walk {
            cosmic::task::future(async move {
                let result = tokio::task::spawn_blocking(move || {
                    // Preparing the candidates is a pass over every path, so
                    // it is done here rather than on the update thread.
                    repository_widget::walk_directory_files(&root, &cancel).map(|found| Listing {
                        skipped: found.coverage.skipped_folders,
                        partial: found.coverage.stopped.map(|stop| match stop {
                            repository_widget::SearchStop::Entries(limit)
                            | repository_widget::SearchStop::Folders(limit) => limit,
                        }),
                        candidates: found
                            .files
                            .into_iter()
                            .map(|file| Candidate::new(file.path))
                            .collect(),
                    })
                })
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
                Message::QuickOpenListed { generation, result }
            })
        } else {
            self.fill_quick_open(card)
        };
        Task::batch([self.focus_quick_open(), listing])
    }

    /// Fills a palette waiting for the file list of `card`'s Git tab, which
    /// has been read or has failed. One already filled keeps its files: a
    /// background refresh would only rebuild them under the reader's typing.
    pub(super) fn fill_quick_open(&mut self, card: CardId) -> Task<Message> {
        let Some(palette) = self.quick_open.as_mut().filter(|palette| {
            palette.card == card && (palette.listing || palette.trouble.is_some())
        }) else {
            return Task::none();
        };
        let Some(files) = self
            .tabs
            .iter()
            .find(|tab| tab.id == card && !tab.runtime.is_directory_only())
            .and_then(|tab| tab.runtime.file_list())
        else {
            return Task::none();
        };
        palette.listing = false;
        match files {
            Ok(files) => {
                palette.trouble = None;
                palette.relist(file_candidates(files));
            }
            Err(error) => {
                palette.trouble = Some(format!("Couldn't list this repository's files ({error})."));
            }
        }
        palette.reveal()
    }

    /// Dismisses the palette and gives the keyboard back to the file, once
    /// anything that waited behind the palette has gone ahead.
    fn close_quick_open(&mut self) -> Task<Message> {
        self.quick_open = None;
        let resume = self.resume_pending_files();
        Task::batch([resume, self.focus_active_editor()])
    }

    /// Closes the palette for a choice made in it, which is newer than a
    /// step to a folder still waiting for its save and supersedes it.
    fn leave_quick_open_for_choice(&mut self) {
        self.quick_open = None;
        for tab in &mut self.tabs {
            tab.leaving_for_folder = None;
        }
    }

    fn focus_quick_open(&self) -> Task<Message> {
        let id = widget::Id::new(QUERY_ID);
        let reveal = self
            .quick_open
            .as_ref()
            .map_or_else(Task::none, Palette::reveal);
        iced::widget::operation::focus(id.clone())
            .chain(widget::text_input::move_cursor_to_end(id))
            .map(cosmic::Action::App)
            .chain(reveal)
    }

    /// Files of the active tab's folder the reader visited, most recent
    /// first: where Back would go, then files open in other tabs.
    fn recent_files(&self, card: CardId) -> Vec<PathBuf> {
        let Some(tab) = self.tab(card) else {
            return Vec::new();
        };
        let worktree = &tab.runtime.descriptor.worktree;
        let current = tab.runtime.selected_path();
        let same_folder = |id: CardId| {
            self.tab(id)
                .is_some_and(|other| other.runtime.descriptor.worktree == *worktree)
        };
        let mut recent: Vec<PathBuf> = Vec::new();
        let visited = self
            .history
            .visited()
            .filter(|(id, _)| same_folder(*id))
            .map(|(_, path)| path.to_path_buf());
        let open = self
            .tab_history
            .recent()
            .iter()
            .chain(self.tabs.iter().map(|tab| &tab.id))
            .filter(|&&id| id != card && same_folder(id))
            .filter_map(|&id| Some(self.tab(id)?.runtime.selected_path()?.to_path_buf()));
        for path in visited.chain(open) {
            if Some(path.as_path()) != current && !recent.contains(&path) {
                recent.push(path);
            }
        }
        recent
    }

    pub(super) fn quick_open_update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::QuickOpen => self.open_quick_open(""),
            Message::GoToLine => self.open_quick_open(":"),
            Message::QuickOpenQueryChanged(query) => {
                let Some(palette) = &mut self.quick_open else {
                    return Task::none();
                };
                palette.set_query(query);
                palette.reveal()
            }
            Message::QuickOpenStep(step) => {
                let Some(palette) = &mut self.quick_open else {
                    return Task::none();
                };
                if let Some(index) = ROWS.step(
                    step,
                    Some(palette.selection()),
                    palette.entries(),
                    ROWS.span(VISIBLE_ROWS),
                    Ends::Wrap,
                ) {
                    palette.index = index;
                }
                palette.reveal()
            }
            Message::QuickOpenPointed(index) => {
                if let Some(palette) = &mut self.quick_open {
                    palette.index = index;
                }
                Task::none()
            }
            Message::QuickOpenActivate => {
                let Some(palette) = &self.quick_open else {
                    return Task::none();
                };
                let path = palette.path(palette.selection()).map(Path::to_path_buf);
                self.pick(path)
            }
            Message::QuickOpenPick(path) => self.pick(path),
            Message::QuickOpenListed { generation, result } => {
                let Some(palette) = &mut self.quick_open else {
                    return Task::none();
                };
                if palette.generation != generation {
                    return Task::none();
                }
                palette.listing = false;
                match result {
                    Ok(listing) => {
                        palette.partial = listing.partial;
                        palette.trouble = listing.skipped.then(|| {
                            "Some folders couldn't be read, so their files aren't listed."
                                .to_owned()
                        });
                        palette.relist(listing.candidates);
                    }
                    Err(error) => {
                        palette.trouble = Some(format!(
                            "Couldn't list this folder's files ({error}), so only the folders \
                             opened in the sidebar are searched."
                        ));
                    }
                }
                self.quick_open
                    .as_ref()
                    .map_or_else(Task::none, Palette::reveal)
            }
            Message::CloseQuickOpen => self.close_quick_open(),
            _ => Task::none(),
        }
    }

    /// Goes to the line typed, in line mode, or opens `path`. A row names
    /// its path rather than its place, which a fuller listing can change
    /// before the click arrives.
    fn pick(&mut self, path: Option<PathBuf>) -> Task<Message> {
        let Some(palette) = &self.quick_open else {
            return Task::none();
        };
        let card = palette.card;
        let line = palette.parsed.line;
        if palette.parsed.line_only {
            let has_lines = self.tab(card).is_some_and(|tab| {
                tab.runtime.line_count().is_some() || tab.runtime.document_opening()
            });
            let Some(line) = line.filter(|_| has_lines) else {
                return Task::none();
            };
            self.leave_quick_open_for_choice();
            let go = self.go_to_line_here(card, line);
            return Task::batch([go, self.resume_pending_files()]);
        }
        let Some(path) = path else {
            return Task::none();
        };
        self.leave_quick_open_for_choice();
        let current = self
            .tab(card)
            .is_some_and(|tab| tab.runtime.selected_path() == Some(path.as_path()));
        let chosen = if current {
            match line {
                Some(line) => self.go_to_line_here(card, line),
                None => self.focus_active_editor(),
            }
        } else {
            self.request_file_at(card, path, line)
        };
        Task::batch([chosen, self.resume_pending_files()])
    }

    /// Moves the caret in the file `card` shows to `target`, now or, while
    /// it is still opening, once it opens.
    pub(super) fn go_to_line_here(&mut self, card: CardId, target: LineTarget) -> Task<Message> {
        let Some(tab) = self.tab_mut(card) else {
            return Task::none();
        };
        if tab.runtime.document_opening() {
            tab.runtime.go_to_line_on_open(target.line, target.column);
            return self.focus_active_editor();
        }
        let task = self.go_to_line(card, target);
        Task::batch([task, self.focus_active_editor()])
    }

    /// Moves the caret in `card`'s open file to `target`.
    pub(super) fn go_to_line(&mut self, card: CardId, target: LineTarget) -> Task<Message> {
        let Some(tab) = self.tab_mut(card) else {
            return Task::none();
        };
        tab.runtime
            .go_to_line(card, target.line, target.column)
            .map_or_else(Task::none, repository_task)
    }

    /// Moves the caret to `target` in `canonical`, which `card` has open or
    /// is opening, whenever its text is there to move in.
    pub(super) fn go_to_line_when_open(
        &mut self,
        card: CardId,
        canonical: &Path,
        target: LineTarget,
    ) -> Task<Message> {
        let Some(tab) = self.tab_mut(card) else {
            return Task::none();
        };
        if let Some(pending) = tab
            .pending_file
            .as_mut()
            .filter(|pending| pending.canonical.as_deref() == Some(canonical))
        {
            pending.line = Some(target);
            return Task::none();
        }
        if tab.owned_file.as_deref() != Some(canonical) {
            return Task::none();
        }
        if tab.runtime.line_count().is_some() {
            return self.go_to_line(card, target);
        }
        tab.runtime.go_to_line_on_open(target.line, target.column);
        Task::none()
    }

    pub(super) fn quick_open_view<'a>(&'a self, palette: &'a Palette) -> Element<'a, Message> {
        let selected = palette.selection();
        let row = |content: Element<'static, Message>, index: usize, message: Message| {
            let button = widget::button::custom(
                widget::container(content)
                    .height(Length::Fill)
                    .align_y(iced::Alignment::Center),
            )
            .height(ROWS.height)
            .width(Length::Fill)
            // Neutral, as the command palette's, so the accent of the letters
            // the query matched shows on it.
            .class(cagents_ui_kit::sidebar::navigation_row_style(
                index == selected,
            ))
            .on_press(message);
            // The pointer moves the row Enter takes, as the arrows do.
            cagents_ui_kit::ui_controls::pointed(
                button,
                (index != selected).then_some(Message::QuickOpenPointed(index)),
            )
        };
        let mut rows: Vec<Element<'_, Message>> = Vec::new();
        let mut caption: Option<String>;
        if palette.parsed.line_only {
            enum Text {
                Lines(usize),
                Opening,
                Missing(&'static str),
            }
            let runtime = self.tab(palette.card).map(|tab| &tab.runtime);
            let text = if let Some(lines) = runtime.and_then(RepositoryRuntime::line_count) {
                Text::Lines(lines)
            } else if runtime.is_some_and(RepositoryRuntime::document_opening) {
                Text::Opening
            } else if runtime.is_some_and(|runtime| runtime.selected_path().is_some()) {
                Text::Missing("This file has no lines of text to go to")
            } else {
                Text::Missing("Open a file to go to a line in it")
            };
            let go = |target: LineTarget, lines: Option<usize>| {
                let line = lines.map_or(target.line, |lines| target.line.min(lines));
                let label = match target.column {
                    Some(column) => format!("Go to line {line}, column {column}"),
                    None => format!("Go to line {line}"),
                };
                row(design::body(label).into(), 0, Message::QuickOpenPick(None))
            };
            match (palette.parsed.line, text) {
                (_, Text::Missing(why)) => caption = Some(why.to_owned()),
                (None, Text::Lines(lines)) => {
                    caption = Some(format!("Type a line number from 1 to {lines}"));
                }
                (None, Text::Opening) => {
                    caption = Some("Type a line number to go to once the file opens".to_owned());
                }
                (Some(target), Text::Lines(lines)) => {
                    rows.push(go(target, Some(lines)));
                    let now = runtime
                        .and_then(RepositoryRuntime::caret_status)
                        .map_or(String::new(), |caret| {
                            format!(" The caret is on line {}.", thousands(caret.line))
                        });
                    caption = Some(format!("The file has {} lines.{now}", thousands(lines)));
                }
                (Some(target), Text::Opening) => {
                    rows.push(go(target, None));
                    caption = Some("The file is still opening".to_owned());
                }
            }
        } else {
            let accent = cosmic::theme::Text::Custom(design::accent_text);
            for (index, ranked) in palette.rows.iter().enumerate() {
                let candidate = &palette.candidates[ranked.index];
                let name = candidate.name;
                let (folder, file) = candidate.text.split_at(name);
                let folder = folder.trim_end_matches('/');
                let (in_folder, in_name) = split_highlights(&ranked.highlights, name, folder.len());
                let mut label = vec![
                    ui_controls::fade_text(file.to_owned())
                        .highlight(&in_name, accent)
                        .into(),
                ];
                if !folder.is_empty() {
                    label.push(
                        ui_controls::FadeText::caption(folder.to_owned())
                            .edge(ui_controls::FadeEdge::Start)
                            .highlight(&in_folder, accent)
                            .width(Length::Fill)
                            .into(),
                    );
                }
                rows.push(row(
                    widget::row::with_children(label)
                        .spacing(8)
                        .align_y(iced::Alignment::Center)
                        .into(),
                    index,
                    Message::QuickOpenPick(Some(candidate.path.clone())),
                ));
            }
            caption = if palette.listing {
                Some("Listing files…".to_owned())
            } else if rows.is_empty() {
                if palette.candidates.is_empty() {
                    // Files that couldn't be listed may well exist.
                    palette
                        .trouble
                        .is_none()
                        .then(|| "No files to open".to_owned())
                } else {
                    Some("No matching files".to_owned())
                }
            } else if palette.matched.len() > rows.len() {
                Some(if palette.parsed.terms.is_empty() {
                    let lead = if palette.recent.is_empty() {
                        ""
                    } else {
                        "Recent files first. "
                    };
                    format!(
                        "{lead}Type to search all {} files.",
                        thousands(palette.matched.len())
                    )
                } else {
                    format!(
                        "Best {} of {} matches. Type more to narrow them.",
                        rows.len(),
                        thousands(palette.matched.len())
                    )
                })
            } else {
                None
            };
            if let Some(target) = palette.parsed.line.filter(|_| !rows.is_empty()) {
                let note = format!("Enter opens the file at line {}.", thousands(target.line));
                caption = Some(match caption {
                    Some(caption) => format!("{note} {caption}"),
                    None => note,
                });
            }
            let partial = palette.partial.map(|limit| {
                format!(
                    "This folder is too large to list whole: only its first {} files and \
                     folders are searched.",
                    thousands(limit)
                )
            });
            for note in [partial, palette.trouble.clone()].into_iter().flatten() {
                caption = Some(match caption {
                    Some(caption) => format!("{caption} {note}"),
                    None => note,
                });
            }
        }
        let mut content = vec![
            widget::text::title3(if palette.parsed.line_only {
                "Go to line"
            } else {
                "Quick open"
            })
            .into(),
            widget::text_input("Search files, or :line to go to a line", &palette.query)
                .id(widget::Id::new(QUERY_ID))
                .on_input(Message::QuickOpenQueryChanged)
                .into(),
        ];
        if !rows.is_empty() {
            // A list sized to its rows, up to a screenful, so the caption
            // beneath it stays inside the dialog.
            let list_height = ROWS.span(rows.len().min(VISIBLE_ROWS));
            content.push(
                widget::scrollable(
                    widget::column::with_children(rows)
                        .spacing(ROWS.gap)
                        // Every result button fills the row, so the thumb
                        // would sit on top of its background.
                        .padding(design::with_vertical_rail(iced::Padding::ZERO)),
                )
                .direction(iced::widget::scrollable::Direction::Vertical(
                    design::scrollbar(),
                ))
                .id(widget::Id::new(RESULTS_ID))
                .height(Length::Fixed(list_height))
                .into(),
            );
        }
        if let Some(caption) = caption {
            content.push(design::caption(caption).into());
        }
        // Held near the top, as other editors' palettes are, so the query
        // stays put while the list grows and shrinks under it.
        super::palette_overlay(
            dialog_surface(widget::column::with_children(content).spacing(12), 620.0),
            Message::CloseQuickOpen,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidates(paths: &[&str]) -> Vec<Candidate> {
        paths
            .iter()
            .map(|path| Candidate::new(PathBuf::from(path)))
            .collect()
    }

    fn ranked(paths: &[&str], query: &str) -> Vec<String> {
        let candidates = candidates(paths);
        rank(&candidates, &Query::parse(query), &[], None)
            .rows
            .into_iter()
            .map(|ranked| candidates[ranked.index].text.clone())
            .collect()
    }

    #[test]
    fn line_suffixes_are_parsed_and_partial_ones_ignored() {
        let query = Query::parse("src/app.rs:42:7");
        assert_eq!(query.terms, ["src/app.rs"]);
        assert_eq!(
            query.line,
            Some(LineTarget {
                line: 42,
                column: Some(7)
            })
        );
        assert!(!query.line_only);
        let typing = Query::parse("app.rs:");
        assert_eq!(typing.terms, ["app.rs"]);
        assert_eq!(typing.line, None);
        let only = Query::parse(" :120 ");
        assert!(only.line_only && only.terms.is_empty());
        assert_eq!(
            only.line,
            Some(LineTarget {
                line: 120,
                column: None
            })
        );
        assert!(Query::parse(":").line_only);
        // A colon that isn't followed by a number belongs to the name.
        assert_eq!(Query::parse("notes: draft").terms, ["notes:", "draft"]);
        // Line zero names nothing.
        assert_eq!(Query::parse("a:0").line, None);
        // The first colon followed only by numbers starts the place, so a
        // name ending in digits after a colon reads as a line there.
        let log = Query::parse("log:2024");
        assert_eq!(
            (log.terms.as_slice(), log.line.map(|at| at.line)),
            (&["log".to_owned()][..], Some(2024))
        );
        let time = Query::parse("12:30");
        assert_eq!(
            (time.terms.as_slice(), time.line.map(|at| at.line)),
            (&["12".to_owned()][..], Some(30))
        );
    }

    #[test]
    fn file_names_outrank_folders_and_exact_names_come_first() {
        let paths = [
            "app/src/main.rs",
            "crates/ceditor/src/app.rs",
            "crates/ceditor/src/app/quick_open.rs",
            "docs/apple.md",
            "web/wrapper.js",
        ];
        assert_eq!(
            ranked(&paths, "app"),
            [
                "crates/ceditor/src/app.rs",
                "docs/apple.md",
                "web/wrapper.js",
                // The folder holding the file says more than one further up.
                "crates/ceditor/src/app/quick_open.rs",
                "app/src/main.rs",
            ]
        );
        assert_eq!(ranked(&paths, "app.rs")[0], "crates/ceditor/src/app.rs");
    }

    #[test]
    fn abbreviations_match_letters_in_order_and_prefer_word_starts() {
        let paths = [
            "crates/kit/src/repository_widget.rs",
            "crates/kit/src/report_window.rs",
            "README.md",
        ];
        assert_eq!(
            ranked(&paths, "rwid"),
            [
                "crates/kit/src/repository_widget.rs",
                "crates/kit/src/report_window.rs"
            ]
        );
        assert_eq!(
            ranked(&paths, "rw")[..2],
            [
                "crates/kit/src/report_window.rs",
                "crates/kit/src/repository_widget.rs"
            ]
        );
        assert!(ranked(&paths, "zzz").is_empty());
    }

    /// The starts of a name's words outrank the same letters inside a
    /// folder's name, as editors' "camel humps" do.
    #[test]
    fn initials_of_a_name_outrank_letters_inside_folders() {
        let paths = [
            "src/preview/mod.rs",
            "src/new/mod.rs",
            "crates/kit/src/editor_widget.rs",
        ];
        assert_eq!(ranked(&paths, "ew")[0], "crates/kit/src/editor_widget.rs");
    }

    /// With nothing typed, and nothing visited, the folder's own files lead,
    /// then deeper ones, each by name.
    #[test]
    fn an_empty_query_lists_the_shallowest_files_first() {
        let paths = [
            "src/b/deep.rs",
            "zeta.md",
            "src/main.rs",
            "README.md",
            "src/a.rs",
        ];
        assert_eq!(
            ranked(&paths, ""),
            [
                "README.md",
                "zeta.md",
                "src/a.rs",
                "src/main.rs",
                "src/b/deep.rs"
            ]
        );
    }

    /// The letters starting each word of a name rank as initials even when
    /// a closer, scattered reading of them is cheaper.
    #[test]
    fn initials_win_over_a_cheaper_scattered_reading() {
        let candidates = candidates(&["src/sew_e_w.rs"]);
        let (tier, _, _) = score(&candidates[0], "ew").unwrap();
        assert_eq!(tier, Tier::NameInitials);
        let found = rank(&candidates, &Query::parse("ew"), &[], None).rows;
        assert_eq!(found[0].highlights, [8..9, 10..11]);
    }

    /// A first letter that starts a word, but that the rest can't follow,
    /// gives way to an earlier one they can.
    #[test]
    fn letters_retry_from_an_earlier_first_letter() {
        assert_eq!(ranked(&["src/cabe_a.rs"], "ae"), ["src/cabe_a.rs"]);
        let candidates = candidates(&["src/cabe_a.rs"]);
        let found = rank(&candidates, &Query::parse("ae"), &[], None).rows;
        assert_eq!(found[0].highlights, [5..6, 7..8]);
    }

    /// A longer query looks only at what the shorter one matched, and
    /// finds the same files as looking at them all.
    #[test]
    fn a_longer_query_narrows_the_last_matches() {
        let paths: Vec<String> = (0..300)
            .map(|index| format!("dir{}/file{index}_{}.rs", index % 7, index % 5))
            .collect();
        let candidates: Vec<Candidate> = paths
            .iter()
            .map(|path| Candidate::new(path.into()))
            .collect();
        let short = Query::parse("fil");
        let first = rank(&candidates, &short, &[], None);
        for longer in ["file1", "file1 dir3", "fil_2", "file 2"] {
            let query = Query::parse(longer);
            assert!(query.narrows(&short), "{longer}");
            let narrowed = rank(&candidates, &query, &[], Some(&first.matched));
            let whole = rank(&candidates, &query, &[], None);
            assert_eq!(narrowed.rows, whole.rows, "{longer}");
            assert_eq!(narrowed.matched, whole.matched, "{longer}");
        }
        assert!(!Query::parse("fl").narrows(&short));
        assert!(!Query::parse("x fil").narrows(&short));
    }

    #[test]
    fn highlights_across_the_slash_go_to_both_parts() {
        // "c/a" matched across "src/app.rs"; the folder shows as "src".
        let (folder, name) = split_highlights(&[2..5, 6..7], 4, 3);
        assert_eq!(folder, [2..3]);
        assert_eq!(name, [0..1, 2..3]);
        assert_eq!(thousands(50_000), "50,000");
        assert_eq!(thousands(999), "999");
    }

    /// Ranking a large folder on every keystroke has to stay well inside a
    /// frame. Timing on a shared machine is noisy, so this is run on demand:
    /// `cargo test -p ceditor --release -- --ignored ranking_fifty_thousand`.
    #[test]
    #[ignore = "a timing measurement, run on demand"]
    fn ranking_fifty_thousand_paths() {
        let words = [
            "src", "lib", "app", "widget", "editor", "test", "util", "view",
        ];
        let candidates: Vec<Candidate> = (0..50_000)
            .map(|index| {
                let a = words[index % words.len()];
                let b = words[index / 8 % words.len()];
                Candidate::new(
                    format!("crates/{a}_{}/src/{b}/{a}_{b}_{index}.rs", index % 97).into(),
                )
            })
            .collect();
        for query in ["e", "ed", "edw", "editor", "zq", "src view 123", "w"] {
            let started = std::time::Instant::now();
            let ranking = rank(&candidates, &Query::parse(query), &[], None);
            eprintln!(
                "{query:>14}: {:>6} matches in {:?}",
                ranking.matched.len(),
                started.elapsed()
            );
        }
        // Typing on: each longer query ranks only the last matches.
        let mut earlier = rank(&candidates, &Query::parse("e"), &[], None).matched;
        for query in ["ed", "edi", "edit", "editor"] {
            let started = std::time::Instant::now();
            let ranking = rank(&candidates, &Query::parse(query), &[], Some(&earlier));
            eprintln!(
                "{query:>14}: {:>6} matches in {:?}, narrowed",
                ranking.matched.len(),
                started.elapsed()
            );
            earlier = ranking.matched;
        }
    }

    #[test]
    fn every_word_must_match_and_folders_tell_names_apart() {
        let paths = ["a/ui/mod.rs", "b/ui/mod.rs", "b/core/mod.rs"];
        assert_eq!(ranked(&paths, "mod b/ui"), ["b/ui/mod.rs"]);
        assert_eq!(ranked(&paths, "ui mod").len(), 2);
    }

    #[test]
    fn case_is_ignored_and_highlights_cover_what_matched() {
        let candidates = candidates(&["src/ReadMe.md", "src/QuickOpen.rs"]);
        let found = rank(&candidates, &Query::parse("readme"), &[], None).rows;
        assert_eq!(found.len(), 1);
        assert_eq!(candidates[found[0].index].text, "src/ReadMe.md");
        assert_eq!(found[0].highlights, [4..10]);
        let found = rank(&candidates, &Query::parse("qo"), &[], None).rows;
        assert_eq!(candidates[found[0].index].text, "src/QuickOpen.rs");
        assert_eq!(found[0].highlights, [4..5, 9..10]);
    }

    #[test]
    fn recent_files_lead_an_empty_query_and_break_ties() {
        let candidates = candidates(&["a.rs", "b.rs", "c.rs"]);
        let recent = [PathBuf::from("c.rs"), PathBuf::from("b.rs")];
        let order = |query: &str| {
            rank(&candidates, &Query::parse(query), &recent, None)
                .rows
                .into_iter()
                .map(|ranked| candidates[ranked.index].text.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(order(""), ["c.rs", "b.rs", "a.rs"]);
        assert_eq!(order(".rs"), ["c.rs", "b.rs", "a.rs"]);
    }

    #[test]
    fn only_the_best_rows_are_kept() {
        let paths: Vec<String> = (0..500)
            .map(|index| format!("dir/file{index}.txt"))
            .collect();
        let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
        let found = ranked(&paths, "file1");
        assert_eq!(found.len(), LIMIT);
        // `file1.txt` is the shortest name starting with the word.
        assert_eq!(found[0], "dir/file1.txt");
    }
}
