//! Local transcript matching and temporary search disclosure ownership.
use super::revised::Revised;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    ops::Range,
};
use unicode_casefold::UnicodeCaseFold;

pub const HIGHLIGHT_LIMIT: usize = 4096;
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
pub(crate) fn matched_ranges_checked(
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
    'source: for (index, (offset, character)) in text.char_indices().enumerate() {
        if index % 1024 == 0 && !current() {
            return None;
        }
        let width = character.len_utf8();
        // A label's word joiners take no room and are never typed.
        if character == super::pull_request_links::WORD_JOINER {
            continue;
        }
        let character = spaced(character);
        if character.is_ascii() {
            if matcher.push(
                character.to_ascii_lowercase(),
                Boundary {
                    start: Some(offset),
                    // A no-break space reads as ASCII but is wider.
                    end: Some(offset + width),
                },
            ) {
                break;
            }
            continue;
        }
        let mut expansion = std::iter::once(character).case_fold().peekable();
        let mut first = true;
        while let Some(folded) = expansion.next() {
            let boundary = Boundary {
                start: first.then_some(offset),
                end: expansion.peek().is_none().then_some(offset + width),
            };
            first = false;
            if matcher.push(folded, boundary) {
                break 'source;
            }
        }
    }
    current().then_some(matcher.result)
}
#[cfg(test)]
pub(crate) fn first(text: &str, query: &str) -> Option<Range<usize>> {
    matched_ranges(text, query, 1).ranges.into_iter().next()
}

#[cfg(any(test, feature = "test-support"))]
pub fn contains(text: &str, query: &str) -> bool {
    matched_ranges(text, query, 0).truncated
}

/// Save only choices changed by search. A manual toggle relinquishes search
/// ownership before editing the visible choice, so closing search preserves it.
///
/// Item and group choices are [`Revised`], and each is edited only when its
/// content actually changes, so a search that reveals or restores nothing
/// leaves their stamps, and whatever is derived from them, as they were.
#[derive(Default)]
pub struct Disclosure {
    items: HashSet<String>,
    /// Coordination card parts unfolded, by their `unfolded` keys.
    parts: HashSet<String>,
    turns: HashMap<String, Option<bool>>,
}
impl Disclosure {
    pub fn item(&mut self, id: &str, expanded: &mut Revised<HashSet<String>>) -> bool {
        if expanded.contains(id) {
            return false;
        }
        expanded.edit().insert(id.to_owned());
        self.items.insert(id.to_owned());
        true
    }
    pub fn part(&mut self, key: &str, unfolded: &mut HashSet<String>) {
        if unfolded.insert(key.to_owned()) {
            self.parts.insert(key.to_owned());
        }
    }
    pub fn turn(&mut self, key: &str, opened: &mut Revised<HashMap<String, bool>>) {
        if opened.get(key) != Some(&true) {
            self.turns
                .entry(key.to_owned())
                .or_insert_with(|| opened.get(key).copied());
            opened.edit().insert(key.to_owned(), true);
        }
    }
    /// Read the reader's choice beneath any temporary search disclosure.
    pub fn reader_turn(&self, key: &str, opened: &HashMap<String, bool>) -> Option<bool> {
        self.turns
            .get(key)
            .copied()
            .unwrap_or_else(|| opened.get(key).copied())
    }
    /// Regrouping inherits the reader's choice without taking ownership away
    /// from an active search that temporarily opened the destination group.
    pub fn inherit_turn(
        &mut self,
        key: &str,
        choice: bool,
        opened: &mut Revised<HashMap<String, bool>>,
    ) {
        if let Some(previous) = self.turns.get_mut(key) {
            *previous = Some(choice);
        } else if opened.get(key) != Some(&choice) {
            opened.edit().insert(key.to_owned(), choice);
        }
    }
    /// Whether this search, not the reader, opened item `id`.
    pub fn opened_item(&self, id: &str) -> bool {
        self.items.contains(id)
    }
    /// Whether this search, not the reader, unfolded part `key`.
    pub fn opened_part(&self, key: &str) -> bool {
        self.parts.contains(key)
    }
    pub fn manual_item(&mut self, id: &str) {
        self.items.remove(id);
    }
    pub fn manual_part(&mut self, key: &str) {
        self.parts.remove(key);
    }
    pub fn manual_turn(&mut self, key: &str) {
        self.turns.remove(key);
    }
    /// Choice pruning retires the corresponding temporary search ownership.
    /// Keeping an evicted ID here would retain it for the whole query and could
    /// later undo a new choice made under the same opaque identity.
    pub fn retain(
        &mut self,
        expanded: &HashSet<String>,
        unfolded: &HashSet<String>,
        opened: &HashMap<String, bool>,
    ) {
        self.items.retain(|id| expanded.contains(id));
        self.parts.retain(|key| unfolded.contains(key));
        self.turns.retain(|key, _| opened.contains_key(key));
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn owned_count(&self) -> usize {
        self.items.len() + self.parts.len() + self.turns.len()
    }
    /// Gives back every disclosure this search opened, and returns the items
    /// it collapsed, whose temporarily prepared bodies the caller may drop.
    pub fn restore(
        &mut self,
        expanded: &mut Revised<HashSet<String>>,
        unfolded: &mut HashSet<String>,
        opened: &mut Revised<HashMap<String, bool>>,
    ) -> Vec<String> {
        let collapsed: Vec<String> = self
            .items
            .drain()
            .filter(|id| expanded.contains(id))
            .collect();
        if !collapsed.is_empty() {
            let expanded = expanded.edit();
            for id in &collapsed {
                expanded.remove(id);
            }
        }
        for key in self.parts.drain() {
            unfolded.remove(&key);
        }
        for (key, previous) in self.turns.drain() {
            if opened.get(&key) == previous.as_ref() {
                continue;
            }
            match previous {
                Some(previous) => opened.edit().insert(key, previous),
                None => opened.edit().remove(&key),
            };
        }
        collapsed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pruning_choices_retires_search_owners_without_undoing_live_manual_choices() {
        let mut disclosure = Disclosure::default();
        let mut expanded = Revised::new(HashSet::from(["manual".to_owned()]));
        let mut unfolded = HashSet::new();
        let mut opened = Revised::new(HashMap::from([("live-turn".to_owned(), false)]));
        for item in ["retired", "live"] {
            disclosure.item(item, &mut expanded);
            disclosure.part(&format!("{item}#body"), &mut unfolded);
            disclosure.turn(&format!("{item}-turn"), &mut opened);
        }
        expanded.edit().remove("retired");
        unfolded.remove("retired#body");
        opened.edit().remove("retired-turn");
        disclosure.retain(&expanded, &unfolded, &opened);
        assert_eq!(disclosure.owned_count(), 3);
        disclosure.restore(&mut expanded, &mut unfolded, &mut opened);
        assert_eq!(expanded, HashSet::from(["manual".to_owned()]));
        assert!(unfolded.is_empty());
        assert_eq!(opened, HashMap::from([("live-turn".to_owned(), false)]));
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
    fn search_restores_only_its_disclosures_and_preserves_manual_changes() {
        let mut expanded = Revised::new(HashSet::from(["manual".to_owned()]));
        let mut opened = Revised::new(HashMap::from([("closed".to_owned(), false)]));
        let mut unfolded = HashSet::from(["card#manual".to_owned()]);
        let mut search = Disclosure::default();
        search.part("card#manual", &mut unfolded);
        search.part("card#body", &mut unfolded);
        search.part("card#prompt-0", &mut unfolded);
        search.manual_part("card#prompt-0");
        assert!(!search.item("manual", &mut expanded));
        assert!(search.item("automatic", &mut expanded));
        assert!(search.item("changed", &mut expanded));
        search.turn("closed", &mut opened);
        search.turn("default", &mut opened);
        search.turn("changed", &mut opened);
        search.manual_item("changed");
        // Explicitly choosing to leave this visible is now a manual choice.
        search.manual_turn("changed");
        search.restore(&mut expanded, &mut unfolded, &mut opened);
        assert_eq!(expanded, HashSet::from(["manual".into(), "changed".into()]));
        assert_eq!(
            unfolded,
            HashSet::from(["card#manual".into(), "card#prompt-0".into()])
        );
        assert_eq!(
            opened,
            HashMap::from([("closed".into(), false), ("changed".into(), true)])
        );
        assert!(search.item("automatic", &mut expanded));
        search.manual_item("automatic");
        expanded.edit().remove("automatic");
        search.restore(&mut expanded, &mut unfolded, &mut opened);
        assert!(!expanded.contains("automatic"));
    }

    #[test]
    fn disclosure_stamps_move_only_when_search_changes_a_choice() {
        let mut expanded = Revised::new(HashSet::from(["open".to_owned()]));
        let mut opened = Revised::new(HashMap::from([("open".to_owned(), true)]));
        let mut unfolded = HashSet::new();
        let mut search = Disclosure::default();
        let stamps = |expanded: &Revised<HashSet<String>>,
                      opened: &Revised<HashMap<String, bool>>| {
            (expanded.stamp(), opened.stamp())
        };
        let before = stamps(&expanded, &opened);
        search.restore(&mut expanded, &mut unfolded, &mut opened);
        assert_eq!(
            stamps(&expanded, &opened),
            before,
            "nothing owned, nothing restored"
        );
        assert!(!search.item("open", &mut expanded));
        search.turn("open", &mut opened);
        search.inherit_turn("open", true, &mut opened);
        assert_eq!(stamps(&expanded, &opened), before, "already open");
        assert!(search.item("closed", &mut expanded));
        search.turn("closed", &mut opened);
        let revealed = stamps(&expanded, &opened);
        assert!(revealed.0 != before.0 && revealed.1 != before.1);
        search.restore(&mut expanded, &mut unfolded, &mut opened);
        let restored = stamps(&expanded, &opened);
        assert!(restored.0 != revealed.0 && restored.1 != revealed.1);
        search.restore(&mut expanded, &mut unfolded, &mut opened);
        assert_eq!(
            stamps(&expanded, &opened),
            restored,
            "a second restore owns nothing"
        );
    }
}

#[cfg(test)]
mod cancellation_tests {
    use super::*;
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
