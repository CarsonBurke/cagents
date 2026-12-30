use super::plan::Reading;
use once_cell::sync::OnceCell;
use serde::de::{Deserialize, Deserializer};
use serde::ser::{Serialize, Serializer};
use std::error::Error;
use std::sync::{Arc, Mutex, PoisonError};

/// An abstraction for regex patterns.
///
/// * Allows swapping out the regex implementation because it's only in this module.
/// * Makes regexes serializable and deserializable using just the pattern string.
/// * Lazily compiles regexes on first use to improve initialization time.
#[derive(Debug)]
pub struct Regex {
    regex_str: String,
    /// Looks for it in a line.
    regex: OnceCell<regex_impl::Regex>,
    /// Tries it at one place, for which it takes [`STEPS_AT_A_PLACE`] at most.
    at_a_place: OnceCell<regex_impl::Regex>,
    /// The same for lines that are ASCII alone. It goes without the tables of
    /// Unicode, which are most of what a pattern costs to compile and to keep.
    /// `None` if the pattern has no such form.
    ascii: OnceCell<Option<regex_impl::Regex>>,
    /// Where it can match, `None` if it has to be searched for.
    reading: OnceCell<Option<Reading>>,
    /// If it names the groups of another match: itself with the last few of
    /// those filled in.
    filled: Mutex<Vec<Arc<Regex>>>,
}

/// A search gives up after so many steps, the engine's own limit.
const STEPS_OF_A_SEARCH: usize = 1_000_000;

/// So many steps of the engine a match at one place may take before the line is
/// searched for it instead. A pattern that reads far ahead to tell would
/// otherwise do so again at each place, which takes time in the square of the
/// line's length. In ordinary code three in a hundred thousand take more.
///
/// What an automaton reads takes no steps, so this puts no end to that. Of the
/// patterns that are one as a whole, the parser counts how often they miss
/// instead. Nothing limits those that only have one in them, such as the shell's
/// `\s*\b(alias)(?![-=\w])`: a long line of spaces takes it time in the square
/// of its length.
const STEPS_AT_A_PLACE: usize = 1024;

/// So many forms of a pattern with groups filled in are kept. Each is for the
/// end of a fence or of a heredoc, which is looked for on every line in it.
const FILLED: usize = 4;

/// A region contains text positions for capture groups in a match result.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Region {
    region: regex_impl::Region,
}

impl Regex {
    /// Create a new regex from the pattern string.
    ///
    /// Note that the regex compilation happens on first use, which is why this method does not
    /// return a result.
    pub fn new(regex_str: String) -> Self {
        Self {
            regex_str,
            regex: OnceCell::new(),
            at_a_place: OnceCell::new(),
            ascii: OnceCell::new(),
            reading: OnceCell::new(),
            filled: Mutex::default(),
        }
    }

    /// Check whether the pattern compiles as a valid regex or not.
    pub fn try_compile(regex_str: &str) -> Option<Box<dyn Error + Send + Sync + 'static>> {
        regex_impl::Regex::new(regex_str, STEPS_OF_A_SEARCH).err()
    }

    /// Return the regex pattern.
    pub fn regex_str(&self) -> &str {
        &self.regex_str
    }

    /// Check if the regex matches the given text.
    pub fn is_match(&self, text: &str) -> bool {
        self.regex().is_match(text)
    }

    /// Search for the pattern in the given text from begin/end positions.
    ///
    /// If a region is passed, it is used for storing match group positions. The argument allows
    /// the [`Region`] to be reused between searches, which makes a significant performance
    /// difference.
    ///
    /// [`Region`]: struct.Region.html
    pub fn search(
        &self,
        text: &str,
        begin: usize,
        end: usize,
        region: Option<&mut Region>,
    ) -> bool {
        self.regex()
            .search(text, begin, end, region.map(|r| &mut r.region))
    }

    /// Where a match that starts at `at` ends, `Err` if it takes too many steps
    /// to tell. `ascii` says that all of `text` is.
    pub(crate) fn end_at(&self, text: &str, at: usize, ascii: bool) -> Result<Option<usize>, ()> {
        self.regex_for(ascii).end_at(text, at)
    }

    /// The groups of a match that starts at `at`.
    pub(crate) fn groups_at(&self, text: &str, at: usize, ascii: bool) -> Option<Region> {
        let mut region = Region::new();
        let found = self
            .regex_for(ascii)
            .groups_at(text, at, &mut region.region)
            .or_else(|()| self.regex().groups_at(text, at, &mut region.region));
        (found == Ok(true)).then_some(region)
    }

    /// Where the first match from `at` on starts and ends, after
    /// [`Self::end_at`] couldn't tell whether there is one at `at`. `None` as
    /// well if the engine gave up.
    pub(crate) fn first_from(&self, text: &str, at: usize) -> Option<(usize, usize)> {
        self.regex().first_from(text, at).ok().flatten()
    }

    /// Before which place no match starts from `at` on, for a pattern that is
    /// one automaton: only for those does the engine always come to an end.
    pub(crate) fn misses_until(&self, text: &str, at: usize, ascii: bool) -> usize {
        match self.regex_for(ascii).first_from(text, at) {
            Ok(found) => found.map_or(usize::MAX, |(start, _)| start),
            Err(()) => at,
        }
    }

    pub(crate) fn reading(&self) -> Option<&Reading> {
        self.reading
            .get_or_init(|| Reading::of(&self.regex_str))
            .as_ref()
    }

    /// `filled`, which is this with another match's groups filled in, or the
    /// same one from before, which is compiled.
    pub(crate) fn filled(&self, filled: Regex) -> Arc<Regex> {
        let mut kept = self.filled.lock().unwrap_or_else(PoisonError::into_inner);
        let filled = match kept.iter().position(|kept| **kept == filled) {
            Some(at) => kept.remove(at),
            None => Arc::new(filled),
        };
        if kept.len() == FILLED {
            kept.remove(0);
        }
        kept.push(filled.clone());
        filled
    }

    fn regex_for(&self, ascii: bool) -> &regex_impl::Regex {
        ascii
            .then(|| {
                self.ascii
                    .get_or_init(|| regex_impl::Regex::for_ascii(&self.regex_str, STEPS_AT_A_PLACE))
                    .as_ref()
            })
            .flatten()
            .unwrap_or_else(|| {
                self.at_a_place
                    .get_or_init(|| self.compiled(STEPS_AT_A_PLACE))
            })
    }

    fn regex(&self) -> &regex_impl::Regex {
        self.regex.get_or_init(|| self.compiled(STEPS_OF_A_SEARCH))
    }

    fn compiled(&self, steps: usize) -> regex_impl::Regex {
        regex_impl::Regex::new(&self.regex_str, steps).expect("regex string should be pre-tested")
    }
}

impl Clone for Regex {
    fn clone(&self) -> Self {
        Regex::new(self.regex_str.clone())
    }
}

impl PartialEq for Regex {
    fn eq(&self, other: &Regex) -> bool {
        self.regex_str == other.regex_str
    }
}

impl Eq for Regex {}

impl Serialize for Regex {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.regex_str)
    }
}

impl<'de> Deserialize<'de> for Regex {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let regex_str = String::deserialize(deserializer)?;
        Ok(Regex::new(regex_str))
    }
}

impl Region {
    pub fn new() -> Self {
        Self {
            region: regex_impl::new_region(),
        }
    }

    /// Get the start/end positions of the capture group with given index.
    ///
    /// If there is no match for that group or the index does not correspond to a group, `None` is
    /// returned. The index 0 returns the whole match.
    pub fn pos(&self, index: usize) -> Option<(usize, usize)> {
        self.region.pos(index)
    }

    /// Of a match whose groups nothing asks for.
    pub(crate) fn whole(start: usize, end: usize) -> Self {
        Self {
            region: regex_impl::whole(start, end),
        }
    }
}

impl Default for Region {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "regex-fancy")]
mod regex_impl {
    use super::super::spelling::{flags_spelled_out, for_ascii};
    use fancy_regex::{BytesMode, RegexInput, RegexOptionsBuilder};
    use std::error::Error;

    #[derive(Debug)]
    pub struct Regex {
        regex: fancy_regex::Regex,
    }

    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct Region {
        positions: Vec<Option<(usize, usize)>>,
    }

    pub fn new_region() -> Region {
        Region {
            positions: Vec::with_capacity(8),
        }
    }

    pub fn whole(start: usize, end: usize) -> Region {
        Region {
            positions: vec![Some((start, end))],
        }
    }

    impl Regex {
        /// A call of it gives up after so many `steps`.
        pub fn new(
            regex_str: &str,
            steps: usize,
        ) -> Result<Regex, Box<dyn Error + Send + Sync + 'static>> {
            let result = fancy_regex::RegexBuilder::new(&flags_spelled_out(regex_str))
                .oniguruma_mode(true)
                .backtrack_limit(steps)
                .build();
            match result {
                Ok(regex) => Ok(Regex { regex }),
                Err(error) => Err(Box::new(error)),
            }
        }

        /// A form for text of ASCII, `None` if `regex_str` has none.
        pub fn for_ascii(regex_str: &str, steps: usize) -> Option<Regex> {
            RegexOptionsBuilder::new()
                .oniguruma_mode(true)
                .backtrack_limit(steps)
                .bytes_mode(BytesMode::Ascii)
                // Most often it is asked about one place alone.
                .build_delegate_prefilter(false)
                .build(for_ascii(&flags_spelled_out(regex_str))?)
                .ok()
                .map(|regex| Regex { regex })
        }

        pub fn is_match(&self, text: &str) -> bool {
            // Errors are treated as non-matches
            self.regex.is_match(text).unwrap_or(false)
        }

        pub fn search(
            &self,
            text: &str,
            begin: usize,
            end: usize,
            region: Option<&mut Region>,
        ) -> bool {
            // If there's an error during search, treat it as non-matching.
            // For example, in case of catastrophic backtracking, fancy-regex should
            // fail with an error eventually.
            if let Ok(Some(captures)) = self.regex.captures_from_pos(&text[..end], begin) {
                if let Some(region) = region {
                    region.init_from_captures(&captures);
                }
                true
            } else {
                false
            }
        }

        pub fn end_at(&self, text: &str, at: usize) -> Result<Option<usize>, ()> {
            let input = RegexInput::new(text).from_pos(at).anchored(true);
            let found = self.regex.find_input(input).map_err(drop)?;
            Ok(found.map(|found| found.end()))
        }

        pub fn groups_at(&self, text: &str, at: usize, region: &mut Region) -> Result<bool, ()> {
            let input = RegexInput::new(text).from_pos(at).anchored(true);
            let captures = self.regex.captures_input(input).map_err(drop)?;
            if let Some(captures) = &captures {
                region.init_from_captures(captures);
            }
            Ok(captures.is_some())
        }

        pub fn first_from(&self, text: &str, at: usize) -> Result<Option<(usize, usize)>, ()> {
            let input = RegexInput::new(text).from_pos(at);
            let found = self.regex.find_input(input).map_err(drop)?;
            Ok(found.map(|found| (found.start(), found.end())))
        }
    }

    impl Region {
        fn init_from_captures(&mut self, captures: &fancy_regex::Captures<'_, str>) {
            self.positions.clear();
            for i in 0..captures.len() {
                let pos = captures.get(i).map(|m| (m.start(), m.end()));
                self.positions.push(pos);
            }
        }

        pub fn pos(&self, i: usize) -> Option<(usize, usize)> {
            if i < self.positions.len() {
                self.positions[i]
            } else {
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caches_compiled_regex() {
        let regex = Regex::new(String::from(r"\w+"));

        assert!(regex.regex.get().is_none());
        assert!(regex.is_match("test"));
        assert!(regex.regex.get().is_some());
    }

    #[test]
    fn serde_as_string() {
        let pattern: Regex = serde_json::from_str("\"just a string\"").unwrap();
        assert_eq!(pattern.regex_str(), "just a string");
        let back_to_str = serde_json::to_string(&pattern).unwrap();
        assert_eq!(back_to_str, "\"just a string\"");
    }
}
