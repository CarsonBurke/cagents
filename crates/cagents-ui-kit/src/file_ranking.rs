//! Which files a typed query names, and in what order.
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
use crate::line_target::{LineTarget, split_line};
use std::{
    cmp::Ordering,
    collections::HashMap,
    ops::Range,
    path::{Path, PathBuf},
};

/// A parsed file query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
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

    /// Whether the query names no file, as when nothing is typed or only a
    /// line is.
    pub fn names_nothing(&self) -> bool {
        self.terms.is_empty()
    }

    /// Whether this query and `other` find the same files, though they may
    /// go to different lines of them.
    pub fn finds_same(&self, other: &Query) -> bool {
        self.terms == other.terms
    }

    /// Whether the query is `candidate`'s whole name, or its whole path.
    pub fn is_name_of(&self, candidate: &Candidate) -> bool {
        let [word] = self.terms.as_slice() else {
            return false;
        };
        *word == candidate.folded || *word == candidate.folded[candidate.name..]
    }

    /// Whether every file this query matches also matched `earlier`, so
    /// ranking can start from `earlier`'s matches: each of its words is
    /// still there, at least as long, and more may follow.
    pub fn narrows(&self, earlier: &Query) -> bool {
        !earlier.terms.is_empty()
            && earlier.terms.len() <= self.terms.len()
            && earlier
                .terms
                .iter()
                .zip(&self.terms)
                .all(|(before, now)| now.contains(before.as_str()))
    }
}

/// One file a query can find, prepared once per listing so a keystroke
/// only compares text.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub path: PathBuf,
    /// The path as shown.
    pub text: String,
    /// `text` with ASCII letters lowercased; byte offsets match `text`.
    folded: String,
    /// Where the file name starts in `text`.
    pub name: usize,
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
/// matched it, and whether it matched only by its letters.
fn highlight(candidate: &Candidate, word: &str, ranges: &mut Vec<Range<usize>>) -> bool {
    let (text, folded) = (&candidate.text, &candidate.folded);
    match score(candidate, word) {
        Some((_, _, Span::Text(index))) => {
            ranges.push(index..index + word.len());
            false
        }
        Some((_, _, Span::Letters(anchor))) => {
            let mut positions = Vec::with_capacity(word.len());
            letters_from(text, folded, anchor, word, Some(&mut positions));
            ranges.extend(positions.into_iter().map(|index| {
                index..index + text[index..].chars().next().map_or(1, char::len_utf8)
            }));
            true
        }
        None => false,
    }
}

/// A file the query found, with the parts of its path the query matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ranked {
    pub index: usize,
    pub highlights: Vec<Range<usize>>,
    /// Some word matched only by its letters, in order but not together.
    pub by_letters: bool,
}

/// What [`rank`] found.
#[derive(Debug, Default)]
pub struct Ranking {
    /// The best matches, best first, at most as many as were asked for.
    pub rows: Vec<Ranked>,
    /// Every candidate that matched, in listing order: all a longer query
    /// can match.
    pub matched: Vec<usize>,
}

/// The best `limit` files that match `query`, best first, looking only at
/// `within` when given, as when a longer query narrows the last one's
/// matches.
///
/// Every word must match. A file ranks by its worst-matching word, then by
/// how loosely the words matched, then by how recently it was opened, as
/// `recent` lists paths most recent first, then by the shorter path. With no
/// words, recent files come first, then the rest in listing order.
pub fn rank(
    candidates: &[Candidate],
    query: &Query,
    recent: &[PathBuf],
    within: Option<&[usize]>,
    limit: usize,
) -> Ranking {
    // Each candidate's place among the recent files, looked up once rather
    // than in every comparison.
    let mut places: HashMap<&Path, usize> = HashMap::with_capacity(recent.len());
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
        let wanted = limit.saturating_sub(first.len());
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
            .take(limit)
            .map(|index| Ranked {
                index,
                highlights: Vec::new(),
                by_letters: false,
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
    if keys.len() > limit {
        keys.select_nth_unstable_by(limit - 1, order);
        keys.truncate(limit);
    }
    keys.sort_by(order);
    let rows = keys
        .into_iter()
        .map(|(_, _, _, index)| {
            let candidate = &candidates[index];
            let mut highlights = Vec::new();
            let mut by_letters = false;
            for word in &query.terms {
                by_letters |= highlight(candidate, word, &mut highlights);
            }
            highlights.sort_by_key(|range| range.start);
            highlights.dedup();
            Ranked {
                index,
                highlights,
                by_letters,
            }
        })
        .collect();
    Ranking { rows, matched }
}

/// Splits `highlights` of a whole path into those in its folder, held to
/// the `folder` length shown without the trailing slash, and those in its
/// file name, which starts at `name`, counted from the name. A range across
/// the slash goes to both.
pub fn split_highlights(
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

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: usize = 40;

    fn candidates(paths: &[&str]) -> Vec<Candidate> {
        paths
            .iter()
            .map(|path| Candidate::new(PathBuf::from(path)))
            .collect()
    }

    fn ranked(paths: &[&str], query: &str) -> Vec<String> {
        let candidates = candidates(paths);
        rank(&candidates, &Query::parse(query), &[], None, LIMIT)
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
        let found = rank(&candidates, &Query::parse("ew"), &[], None, LIMIT).rows;
        assert_eq!(found[0].highlights, [8..9, 10..11]);
    }

    /// A first letter that starts a word, but that the rest can't follow,
    /// gives way to an earlier one they can.
    #[test]
    fn letters_retry_from_an_earlier_first_letter() {
        assert_eq!(ranked(&["src/cabe_a.rs"], "ae"), ["src/cabe_a.rs"]);
        let candidates = candidates(&["src/cabe_a.rs"]);
        let found = rank(&candidates, &Query::parse("ae"), &[], None, LIMIT).rows;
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
        let first = rank(&candidates, &short, &[], None, LIMIT);
        for longer in ["file1", "file1 dir3", "fil_2", "file 2"] {
            let query = Query::parse(longer);
            assert!(query.narrows(&short), "{longer}");
            let narrowed = rank(&candidates, &query, &[], Some(&first.matched), LIMIT);
            let whole = rank(&candidates, &query, &[], None, LIMIT);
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
    }

    /// Ranking a large folder on every keystroke has to stay well inside a
    /// frame. Timing on a shared machine is noisy, so this is run on demand:
    /// `cargo test -p cagents-ui-kit --release -- --ignored ranking_fifty_thousand`.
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
            let ranking = rank(&candidates, &Query::parse(query), &[], None, LIMIT);
            eprintln!(
                "{query:>14}: {:>6} matches in {:?}",
                ranking.matched.len(),
                started.elapsed()
            );
        }
        // Typing on: each longer query ranks only the last matches.
        let mut earlier = rank(&candidates, &Query::parse("e"), &[], None, LIMIT).matched;
        for query in ["ed", "edi", "edit", "editor"] {
            let started = std::time::Instant::now();
            let ranking = rank(
                &candidates,
                &Query::parse(query),
                &[],
                Some(&earlier),
                LIMIT,
            );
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
        let found = rank(&candidates, &Query::parse("readme"), &[], None, LIMIT).rows;
        assert_eq!(found.len(), 1);
        assert_eq!(candidates[found[0].index].text, "src/ReadMe.md");
        assert_eq!(found[0].highlights, [4..10]);
        let found = rank(&candidates, &Query::parse("qo"), &[], None, LIMIT).rows;
        assert_eq!(candidates[found[0].index].text, "src/QuickOpen.rs");
        assert_eq!(found[0].highlights, [4..5, 9..10]);
    }

    #[test]
    fn recent_files_lead_an_empty_query_and_break_ties() {
        let candidates = candidates(&["a.rs", "b.rs", "c.rs"]);
        let recent = [PathBuf::from("c.rs"), PathBuf::from("b.rs")];
        let order = |query: &str| {
            rank(&candidates, &Query::parse(query), &recent, None, LIMIT)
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
