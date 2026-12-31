//! Which patterns of a context can match at a place in a line.
//!
//! The pattern that matches first in a line wins, and of those that match at
//! the same place the first of the context. Searching the line for one pattern
//! after another reads it to its end for each that isn't there, and most
//! aren't. A [`Plan`] tells from a character and the one before it which
//! patterns can match between them, commonly a few of a hundred, so the parser
//! goes through a line once and asks no others.

use super::spaces::Spaces;
use super::spelling::{flags_spelled_out, for_ascii, refers, Part, Parts};
use super::syntax_definition::*;
use super::syntax_set::SyntaxSet;
use super::ParsingError;
use fancy_regex::internal::{
    analyze, optimize, AnalyzeContext, OptimizeOptions, FLAG_ONIGURUMA_MODE, FLAG_UNICODE,
};
use fancy_regex::{Assertion, Expr, LookAround, RegexOptionsBuilder};
use fnv::FnvHasher;
use std::collections::HashMap;
use std::hash::BuildHasherDefault;

/// A place in a line, as far as it matters to which patterns match there.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Place {
    before: Before,
    next: Next,
}

/// What stands before a place, as far as `^` and `\b` ask.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Before {
    LineStart,
    /// A word character of ASCII.
    Word,
    /// Another character of ASCII.
    Other,
    /// A character beyond ASCII, which may be a word character.
    Beyond,
}

/// What follows a place.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Next {
    Ascii(u8),
    /// A character beyond ASCII.
    Beyond,
    End,
}

const NEXTS: usize = 128 + 2;
const PLACES: usize = 4 * NEXTS;

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

impl Place {
    pub(crate) fn at(line: &[u8], at: usize) -> Self {
        let before = match at.checked_sub(1).map(|at| line[at]) {
            None | Some(b'\n') => Before::LineStart,
            Some(byte) if !byte.is_ascii() => Before::Beyond,
            Some(byte) if is_word(byte) => Before::Word,
            Some(_) => Before::Other,
        };
        let next = match line.get(at) {
            Some(byte) if byte.is_ascii() => Next::Ascii(*byte),
            Some(_) => Next::Beyond,
            None => Next::End,
        };
        Self { before, next }
    }

    /// All there are, in the order of [`Self::index`].
    fn all() -> impl Iterator<Item = Self> {
        [
            Before::LineStart,
            Before::Word,
            Before::Other,
            Before::Beyond,
        ]
        .into_iter()
        .flat_map(|before| {
            let nexts = (0..128).map(Next::Ascii);
            nexts
                .chain([Next::Beyond, Next::End])
                .map(move |next| Self { before, next })
        })
    }

    fn index(self) -> usize {
        let next = match self.next {
            Next::Ascii(byte) => usize::from(byte),
            Next::Beyond => 128,
            Next::End => 129,
        };
        self.before as usize * NEXTS + next
    }

    /// Whether a word character may stand before, and whether something else
    /// may.
    fn word_before(self) -> (bool, bool) {
        match self.before {
            Before::Word => (true, false),
            Before::LineStart | Before::Other => (false, true),
            Before::Beyond => (true, true),
        }
    }

    /// Whether a word character may follow, and whether something else may.
    fn word_next(self) -> (bool, bool) {
        match self.next {
            Next::Ascii(byte) => (is_word(byte), !is_word(byte)),
            Next::Beyond => (true, true),
            Next::End => (false, true),
        }
    }
}

/// A set of places, with a bit for each by its [`Place::index`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Places([u64; PLACES.div_ceil(64)]);

impl Places {
    const ALL: Self = {
        let mut words = [u64::MAX; PLACES.div_ceil(64)];
        words[PLACES / 64] >>= 64 - PLACES % 64;
        Self(words)
    };

    fn of(admits: impl Fn(Place) -> bool) -> Self {
        let mut places = Self([0; PLACES.div_ceil(64)]);
        for (at, place) in Place::all().enumerate() {
            places.0[at / 64] |= u64::from(admits(place)) << (at % 64);
        }
        places
    }

    fn and(mut self, other: Self) -> Self {
        for (word, other) in self.0.iter_mut().zip(other.0) {
            *word &= other;
        }
        self
    }

    fn or(mut self, other: Self) -> Self {
        for (word, other) in self.0.iter_mut().zip(other.0) {
            *word |= other;
        }
        self
    }
}

/// The bits that are set in `words`.
fn ones(words: &[u64]) -> impl Iterator<Item = usize> + '_ {
    words.iter().enumerate().flat_map(|(at, word)| {
        let mut word = *word;
        std::iter::from_fn(move || {
            let bit = (word != 0).then(|| word.trailing_zeros() as usize)?;
            word &= word - 1;
            Some(at * 64 + bit)
        })
    })
}

/// What the text of a pattern tells about its matches.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Reading {
    /// It matches at no other.
    places: Places,
    /// An ASCII character that each match needs at or after its start.
    needs: Option<u8>,
    /// The engine can search a line for it in one go, rather than try one
    /// place after another.
    plain: bool,
    /// A miss holds for the spaces and tabs that follow.
    spaces: Spaces,
}

impl Reading {
    /// `None` if it takes the start of a search to tell what matches, or if a
    /// match starts elsewhere than where the engine tried.
    pub(crate) fn of(pattern: &str) -> Option<Self> {
        let pattern = flags_spelled_out(pattern);
        let searched = |(part, text)| part == Part::Escape && matches!(text, r"\G" | r"\K");
        if Parts::of(&pattern).any(searched) {
            return None;
        }
        Some(Self::from_text(&pattern).unwrap_or(Self {
            places: Places::ALL,
            needs: None,
            plain: false,
            spaces: Spaces::Never,
        }))
    }

    /// `None` if the text says nothing.
    fn from_text(pattern: &str) -> Option<Self> {
        let mut filled = String::with_capacity(pattern.len());
        let mut names_groups = false;
        for (part, text) in Parts::of(pattern) {
            if !refers(text) {
                filled.push_str(text);
                continue;
            }
            if part == Part::Class {
                return None;
            }
            // Whatever the group held.
            filled.push_str(r"[\s\S]*");
            names_groups = true;
        }
        // Characters beyond ASCII are all one here, so the shorter form does.
        let read = for_ascii(&filled).unwrap_or(filled);
        let mut tree =
            Expr::parse_tree_with_flags(&read, FLAG_ONIGURUMA_MODE | FLAG_UNICODE).ok()?;
        let places = starts(&read).and(leads(&tree.expr));
        let needs = required(&tree.expr);
        // A reference can tell how much the first repeat took. Control
        // verbs can stop it trying the rest of the lengths.
        let spaces = if names_groups
            || !tree.backrefs.is_empty()
            || !tree.condition_groups.is_empty()
            || tree.contains_subroutines
            || pattern.contains("(*")
        {
            Spaces::Never
        } else {
            Spaces::of(&tree.expr)
        };
        // How the engine tells whether to make one automaton of it all.
        let context = AnalyzeContext {
            explicit_capture_group_0: optimize(&mut tree, OptimizeOptions::default()),
            ..AnalyzeContext::default()
        };
        let plain = analyze(&tree, context).is_ok_and(|info| !info.hard);
        Some(Self {
            places,
            needs: RARE.iter().copied().find(|rare| needs & 1 << rare != 0),
            plain: plain && !names_groups,
            spaces,
        })
    }
}

/// The places before the characters that a match of `pattern` can start with.
fn starts(pattern: &str) -> Places {
    let mut options = RegexOptionsBuilder::new();
    match options.oniguruma_mode(true).start_bytes(pattern) {
        Ok(Some(starts)) => Places::of(|place| match place.next {
            Next::Ascii(byte) => starts.contains(byte),
            // The form for ASCII doesn't tell.
            Next::Beyond => true,
            Next::End => false,
        }),
        _ => Places::ALL,
    }
}

/// The places that the assertions admit with which `expr` begins.
fn leads(expr: &Expr) -> Places {
    match expr {
        Expr::Assertion(assertion) => admitted(assertion),
        Expr::Group(child) => leads(child),
        Expr::AtomicGroup(child) => leads(child),
        Expr::Alt(children) => children
            .iter()
            .map(leads)
            .reduce(Places::or)
            .unwrap_or(Places::ALL),
        Expr::Concat(children) => {
            let mut places = Places::ALL;
            for child in children {
                places = places.and(leads(child));
                if !matches!(child, Expr::Assertion(_) | Expr::LookAround(..)) {
                    break;
                }
            }
            places
        }
        _ => Places::ALL,
    }
}

fn admitted(assertion: &Assertion) -> Places {
    match assertion {
        // After a `\r` as well.
        Assertion::StartLine { crlf: true } | Assertion::StartLineOniguruma { crlf: true } => {
            Places::ALL
        }
        Assertion::StartText
        | Assertion::StartLine { crlf: false }
        | Assertion::StartLineOniguruma { crlf: false } => {
            Places::of(|place| place.before == Before::LineStart)
        }
        Assertion::EndText
        | Assertion::EndTextIgnoreTrailingNewlines { .. }
        | Assertion::EndLine { .. } => {
            Places::of(|place| matches!(place.next, Next::Ascii(b'\n' | b'\r') | Next::End))
        }
        Assertion::WordBoundary => Places::of(|place| {
            let ((word_before, other_before), (word_next, other_next)) =
                (place.word_before(), place.word_next());
            word_before && other_next || other_before && word_next
        }),
        Assertion::NotWordBoundary => Places::of(|place| {
            let ((word_before, other_before), (word_next, other_next)) =
                (place.word_before(), place.word_next());
            word_before && word_next || other_before && other_next
        }),
        Assertion::LeftWordBoundary => {
            Places::of(|place| place.word_before().1 && place.word_next().0)
        }
        Assertion::RightWordBoundary => {
            Places::of(|place| place.word_before().0 && place.word_next().1)
        }
        Assertion::LeftWordHalfBoundary => Places::of(|place| place.word_before().1),
        Assertion::RightWordHalfBoundary => Places::of(|place| place.word_next().1),
    }
}

/// The characters worth looking for, the rarest in code first.
const RARE: &[u8] = b"@`^~%\\|$?#!&*+<>{}[]=:/;'\"-(),.";

/// The ASCII characters, a bit for each, without which `expr` doesn't match,
/// and which come at or after the start of the match.
fn required(expr: &Expr) -> u128 {
    match expr {
        Expr::Literal { val, casei } => val
            .bytes()
            .filter(|byte| byte.is_ascii() && !(*casei && byte.is_ascii_alphabetic()))
            .fold(0, |all, byte| all | 1 << byte),
        Expr::Concat(children) => children.iter().fold(0, |all, child| all | required(child)),
        Expr::Alt(children) => children
            .iter()
            .map(required)
            .reduce(|both, child| both & child)
            .unwrap_or(0),
        Expr::Group(child) => required(child),
        Expr::AtomicGroup(child) => required(child),
        Expr::LookAround(child, LookAround::LookAhead) | Expr::Repeat { child, lo: 1.., .. } => {
            required(child)
        }
        _ => 0,
    }
}

/// The match patterns of a context, and which of them can match where.
#[derive(Clone, Debug)]
pub(crate) struct Plan {
    /// Those of the contexts it includes stand where they are included.
    patterns: Vec<Planned>,
    /// For each place, which of `rows` it has.
    cells: Vec<u16>,
    /// Places in `patterns`, in order.
    rows: Vec<Box<[u16]>>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Planned {
    /// The context that has the pattern, and where.
    pub(crate) context: ContextId,
    pub(crate) at: usize,
    /// What the pattern's groups hold is asked for once it matched.
    pub(crate) reads_groups: bool,
    /// As in [`Reading`].
    pub(crate) needs: Option<u8>,
    pub(crate) plain: bool,
    pub(crate) spaces: Spaces,
}

impl Plan {
    /// `None` if a pattern of `context` has to be searched for.
    pub(crate) fn new(
        syntaxes: &SyntaxSet,
        context: ContextId,
    ) -> Result<Option<Self>, ParsingError> {
        let mut patterns = Vec::new();
        let read = collect(syntaxes, context, &mut patterns)?;
        if !read || patterns.len() > usize::from(u16::MAX) {
            return Ok(None);
        }
        // A column for each place, with a bit for every pattern that can match
        // there.
        let words = patterns.len().div_ceil(64).max(1);
        let mut columns = vec![0u64; PLACES * words];
        for (at, (_, places)) in patterns.iter().enumerate() {
            for place in ones(&places.0) {
                columns[place * words + at / 64] |= 1 << (at % 64);
            }
        }
        // Most places have the same patterns as others, and letters the same
        // as the letter before them.
        let mut rows = Vec::new();
        let mut known: HashMap<&[u64], u16, BuildHasherDefault<FnvHasher>> = HashMap::default();
        let mut cells: Vec<u16> = Vec::with_capacity(PLACES);
        let mut last: &[u64] = &[];
        for column in columns.chunks_exact(words) {
            let row = match cells.last() {
                Some(row) if column == last => *row,
                _ => *known.entry(column).or_insert_with(|| {
                    rows.push(ones(column).map(|at| at as u16).collect());
                    (rows.len() - 1) as u16
                }),
            };
            cells.push(row);
            last = column;
        }
        Ok(Some(Self {
            patterns: patterns.into_iter().map(|(planned, _)| planned).collect(),
            cells,
            rows,
        }))
    }

    /// The patterns that can match at `place`, in order.
    pub(crate) fn asks(&self, place: Place) -> impl Iterator<Item = &Planned> + '_ {
        let row = &self.rows[usize::from(self.cells[place.index()])];
        row.iter().map(|at| &self.patterns[usize::from(*at)])
    }
}

/// Collects the match patterns of `context`, those it includes in their place.
/// `false` if one has to be searched for.
fn collect(
    syntaxes: &SyntaxSet,
    context: ContextId,
    patterns: &mut Vec<(Planned, Places)>,
) -> Result<bool, ParsingError> {
    for (at, pattern) in syntaxes.get_context(&context)?.patterns.iter().enumerate() {
        match pattern {
            Pattern::Match(pattern) => {
                let Some(reading) = pattern.regex.reading() else {
                    return Ok(false);
                };
                let planned = Planned {
                    context,
                    at,
                    reads_groups: reads_groups(syntaxes, pattern),
                    needs: reading.needs,
                    plain: reading.plain,
                    spaces: reading.spaces,
                };
                patterns.push((planned, reading.places));
            }
            Pattern::Include(ContextReference::Direct(included)) => {
                if !collect(syntaxes, *included, patterns)? {
                    return Ok(false);
                }
            }
            Pattern::Include(_) => {}
        }
    }
    Ok(true)
}

/// Whether the scopes of `pattern` or the contexts it moves to name its groups.
fn reads_groups(syntaxes: &SyntaxSet, pattern: &MatchPattern) -> bool {
    let named_in = |reference: &ContextReference| {
        reference
            .resolve(syntaxes)
            .map_or(true, |context| context.uses_backrefs)
    };
    pattern.captures.is_some()
        || pattern.with_prototype.as_ref().is_some_and(named_in)
        || match &pattern.operation {
            MatchOperation::Push(contexts) | MatchOperation::Set(contexts) => {
                contexts.iter().any(named_in)
            }
            MatchOperation::Pop | MatchOperation::None => false,
        }
}
