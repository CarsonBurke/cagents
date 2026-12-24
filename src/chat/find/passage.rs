//! The line a list of matches shows of each: who wrote it, and the words
//! around the text, on one line.
use super::{Query, Reading, Seen, WORD_JOINER, texts};
use crate::chat::{DeliveryKind, Item, ItemContent, Role, readable};
use serde::{Deserialize, Serialize};
use std::{ops::Range, path::Path};

/// How much of a passage comes before the first of its marks, and how much
/// there is of it, in characters.
const LEAD: usize = 24;
const LENGTH: usize = 160;
/// How far apart, in bytes, words are shown together.
const CLOSE: usize = 110;
/// What a passage begins and ends with where there is more.
const CUT_BEFORE: &str = "… ";
const CUT_AFTER: &str = " …";
/// The most words marked in one passage.
const MARKS: usize = 16;
/// The most places of each word that are weighed for the passage to show.
const PLACES: usize = 64;
/// How many places of the rarest word are looked around for the others.
const RARE_PLACES: usize = 8;
/// How many bytes on either side of a place are read as Markdown for it.
const BEFORE_BYTES: usize = 400;
const AFTER_BYTES: usize = 1200;
/// Text longer than this is not read as Markdown from end to end again.
const RENDERED_BYTES: usize = 256 * 1024;

/// Who wrote what a match holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Author {
    /// The person the conversation is with.
    Person,
    /// The agent, or another agent it heard from.
    Agent,
    /// What a step did, such as a command or the lines of an edit.
    Step,
    /// What a step came to, such as a command's output.
    Output,
}
impl Author {
    /// Whether someone wrote it to be read, rather than ran it.
    pub fn said(self) -> bool {
        matches!(self, Self::Person | Self::Agent)
    }
    /// Who wrote `item`, whichever part of it is asked about.
    pub fn of(item: &Item) -> Self {
        match (&item.content, item.role) {
            (ItemContent::Text { .. } | ItemContent::Image { .. }, Role::User) => Self::Person,
            (ItemContent::Text { .. }, _) => Self::Agent,
            (
                ItemContent::Delivery {
                    kind: DeliveryKind::Report | DeliveryKind::Message,
                    ..
                },
                _,
            ) => Self::Agent,
            (ItemContent::Delivery { .. }, _) => Self::Output,
            _ => Self::Step,
        }
    }
    /// Who wrote the body `field` of `item`; see [`super::bodies`].
    pub fn of_body(item: &Item, field: usize) -> Self {
        match (&item.content, field) {
            (ItemContent::Command { .. }, _) | (ItemContent::Tool { .. }, 1) => Self::Output,
            _ => Self::of(item),
        }
    }
}

/// The words around a match, on one line.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Passage {
    pub text: String,
    /// The bytes of `text` that were looked for, in order and apart.
    pub marks: Vec<Range<usize>>,
}
/// Leaves out the words, which a log must not hold.
impl std::fmt::Debug for Passage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Passage")
            .field("bytes", &self.text.len())
            .field("marks", &self.marks.len())
            .finish()
    }
}
impl Passage {
    /// A passage from another process, with the marks that lie in its text.
    pub fn checked(mut self) -> Self {
        let text = &self.text;
        let mut from = 0;
        self.marks.retain(|mark| {
            let fits =
                mark.start >= from && mark.start < mark.end && text.get(mark.clone()).is_some();
            if fits {
                from = mark.end;
            }
            fits
        });
        self
    }
    /// Where this passage is in `blocks`, the texts an item is drawn in with
    /// the places in each that hold what was looked for: those of the places
    /// that lie in it, each with its block. It can go on from one block to the
    /// next, and where it is drawn in another way than it reads, it is where
    /// the most around its words is the same. `None` when no longer wanted.
    pub fn places(
        &self,
        blocks: &[(&str, Vec<Range<usize>>)],
        current: &impl Fn() -> bool,
    ) -> Option<Vec<(usize, Range<usize>)>> {
        let start = if self.text.starts_with(CUT_BEFORE) {
            CUT_BEFORE.len()
        } else {
            0
        };
        let end = (self.text.strip_suffix(CUT_AFTER))
            .map_or(self.text.len(), str::len)
            .max(start);
        // How much reads alike, and from where to where.
        let mut best: Option<(usize, Drawn, Drawn)> = None;
        for (index, (text, found)) in blocks.iter().enumerate() {
            if !current() {
                return None;
            }
            for place in found {
                let Some((above, below)) = text.split_at_checked(place.start) else {
                    continue;
                };
                for mark in &self.marks {
                    if mark.start < start || mark.end > end {
                        continue;
                    }
                    let own = shown(0, 0, &self.text[mark.clone()]).count();
                    let later = blocks.iter().enumerate().skip(index + 1);
                    let (after, last) = alike(
                        shown(index, place.start, below)
                            .chain(later.flat_map(|(index, (text, _))| shown(index, 0, text))),
                        shown(0, 0, &self.text[mark.start..end]),
                    );
                    if after < own {
                        continue;
                    }
                    let earlier = blocks.iter().enumerate().take(index).rev();
                    let (before, first) = alike(
                        shown(index, 0, above).rev().chain(
                            earlier.flat_map(|(index, (text, _))| shown(index, 0, text).rev()),
                        ),
                        shown(0, 0, &self.text[start..mark.start]).rev(),
                    );
                    if best
                        .as_ref()
                        .is_none_or(|(most, ..)| before + after > *most)
                    {
                        let own = Drawn {
                            block: index,
                            at: place.clone(),
                        };
                        let first = first.unwrap_or_else(|| own.clone());
                        best = Some((before + after, first, last.unwrap_or(own)));
                    }
                }
            }
        }
        let Some((_, first, last)) = best else {
            return Some(Vec::new());
        };
        let from = (first.block, first.at.start);
        let to = (last.block, last.at.end);
        Some(
            (first.block..=last.block)
                .flat_map(|index| blocks[index].1.iter().map(move |place| (index, place)))
                .filter(|(index, place)| (*index, place.start) >= from && (*index, place.end) <= to)
                .map(|(index, place)| (index, place.clone()))
                .collect(),
        )
    }
}

/// A character drawn in one of an item's blocks.
#[derive(Clone)]
struct Drawn {
    block: usize,
    at: Range<usize>,
}

/// The characters of `text` that show, `text` being drawn from byte `from` of
/// `block`. Spaces are left out: blocks have none between them.
fn shown(block: usize, from: usize, text: &str) -> impl DoubleEndedIterator<Item = (Drawn, char)> {
    text.char_indices()
        .filter(|(_, character)| !character.is_whitespace() && takes_room(*character))
        .map(move |(at, character)| {
            let at = from + at..from + at + character.len_utf8();
            (Drawn { block, at }, character)
        })
}

/// How many characters `text` and `passage` share before they differ, and
/// where the last of those is in `text`.
fn alike(
    text: impl Iterator<Item = (Drawn, char)>,
    passage: impl Iterator<Item = (Drawn, char)>,
) -> (usize, Option<Drawn>) {
    text.zip(passage)
        .take_while(|((_, character), (_, wanted))| character == wanted)
        .fold((0, None), |(shared, _), ((at, _), _)| {
            (shared + 1, Some(at))
        })
}

/// Picks the passage to show of an item, from its texts in the order they are
/// searched: the one that holds the most of the words, and the first of those.
pub struct Excerpt<'a> {
    query: &'a Query,
    best: Option<(usize, Author, Passage)>,
}
impl<'a> Excerpt<'a> {
    pub fn new(query: &'a Query) -> Self {
        Self { query, best: None }
    }
    /// Weighs `text`. `cut` says whether more of it comes before and after
    /// what is given. `None` when it is no longer wanted.
    pub fn read(
        &mut self,
        text: &str,
        reading: Reading,
        author: Author,
        cut: (bool, bool),
        current: &impl Fn() -> bool,
    ) -> Option<()> {
        let most = self.query.everything().count_ones() as usize;
        if self.best.as_ref().is_some_and(|(held, ..)| *held == most) {
            return Some(());
        }
        let shown = match reading {
            Reading::Written => around(text, false, self.query, cut, current)?,
            Reading::Prose => match around(text, true, self.query, cut, current)? {
                // The marks that divide the words are gone where it is read.
                None if text.len() <= RENDERED_BYTES => {
                    around(&rendered(text), false, self.query, cut, current)?
                }
                shown => shown,
            },
            Reading::Input => match readable::readable(text) {
                Some(readable) => around(&readable.text, false, self.query, cut, current)?,
                None => around(text, false, self.query, cut, current)?,
            },
            Reading::Output => match readable::result(text) {
                Some(readable) => around(&readable, false, self.query, cut, current)?,
                None => around(text, false, self.query, cut, current)?,
            },
        };
        if let Some((held, passage)) = shown
            && self.best.as_ref().is_none_or(|(most, ..)| held > *most)
        {
            self.best = Some((held, author, passage));
        }
        Some(())
    }
    /// Weighs every text of a loaded item.
    pub fn read_item(
        &mut self,
        item: &Item,
        directory: &Path,
        home: Option<&Path>,
        current: &impl Fn() -> bool,
    ) -> Option<()> {
        for text in super::captions(&item.content, directory, home) {
            self.read(
                &text,
                Reading::Written,
                Author::of(item),
                (false, false),
                current,
            )?;
        }
        for (field, text, reading) in texts(item) {
            let author = Author::of_body(item, field);
            self.read(text, reading, author, (false, false), current)?;
        }
        Some(())
    }
    pub fn found(self) -> Option<(Author, Passage)> {
        self.best.map(|(_, author, passage)| (author, passage))
    }
}

/// The passage of `text` with the most of the query's terms close together,
/// and how many it has.
fn around(
    text: &str,
    prose: bool,
    query: &Query,
    cut: (bool, bool),
    current: &impl Fn() -> bool,
) -> Option<Option<(usize, Passage)>> {
    let Some((_, at)) = densest(text, query, current)? else {
        return Some(None);
    };
    let mut start = text.floor_char_boundary(at.saturating_sub(BEFORE_BYTES));
    let end = text.ceil_char_boundary((at + AFTER_BYTES).min(text.len()));
    if start > 0 {
        // From a whole line where there is one, or a whole word.
        let before = &text[start..at];
        let after = |wanted: fn(char) -> bool| {
            let mut characters = before.char_indices();
            characters
                .find(|(_, character)| wanted(*character))
                .map(|(at, character)| at + character.len_utf8())
        };
        start += after(|character| character == '\n')
            .or_else(|| after(char::is_whitespace))
            .unwrap_or(0);
    }
    let cut = (cut.0 || start > 0, cut.1 || end < text.len());
    if prose {
        let read = line(&rendered(&text[start..end]));
        if let Some((held, at)) = densest(&read, query, current)? {
            return Some(Some((held, crop(&read, at, cut, query, current)?)));
        }
    }
    // What was found is only in how it is written, such as a link's address.
    let read = line(&text[start..end]);
    let (held, at) = densest(&read, query, current)?.unwrap_or((
        1,
        // A run of spaces in what was asked for is one space on this line.
        line(&text[start..at]).len().min(read.len()),
    ));
    Some(Some((
        held,
        crop(&read, read.floor_char_boundary(at), cut, query, current)?,
    )))
}

/// How many terms the passage of `text` with the most of them holds, and
/// where it starts. `None` inside where the text holds none.
fn densest(
    text: &str,
    query: &Query,
    current: &impl Fn() -> bool,
) -> Option<Option<(usize, usize)>> {
    let places = places(text, query, current)?;
    let mut best = weigh(places.iter().flatten().copied().collect());
    let held = places.iter().filter(|places| !places.is_empty()).count();
    if best.is_none_or(|(most, _)| most == held) {
        return Some(best);
    }
    // A common word can have more places than are weighed before the first
    // that stands by a rare one.
    let rarest = places
        .iter()
        .filter(|places| !places.is_empty())
        .min_by_key(|places| places.len());
    for (start, end, _) in rarest.into_iter().flatten().take(RARE_PLACES) {
        let from = text.floor_char_boundary(start.saturating_sub(CLOSE));
        let to = text.ceil_char_boundary((end + CLOSE).min(text.len()));
        let near = self::places(&text[from..to], query, current)?;
        if let Some((held, at)) = weigh(near.into_iter().flatten().collect())
            && best.is_none_or(|(most, _)| held > most)
        {
            best = Some((held, from + at));
        }
    }
    Some(best)
}

/// The first places of each term, with its bit.
fn places(
    text: &str,
    query: &Query,
    current: &impl Fn() -> bool,
) -> Option<Vec<Vec<(usize, usize, Seen)>>> {
    query
        .missing(0)
        .map(|(term, pattern)| {
            let found = super::matched_pattern_checked(text, pattern, PLACES, current)?;
            let places = found.ranges.into_iter();
            Some(places.map(|at| (at.start, at.end, term)).collect())
        })
        .collect()
}

/// The first of `places` that has the most terms close after it, and how many.
fn weigh(mut places: Vec<(usize, usize, Seen)>) -> Option<(usize, usize)> {
    places.sort_unstable();
    let mut best: Option<(usize, usize)> = None;
    for (index, (start, _, own)) in places.iter().enumerate() {
        let held = places[index..]
            .iter()
            .take_while(|(_, end, _)| *end <= start + CLOSE)
            .fold(*own, |held, (_, _, term)| held | *term)
            .count_ones() as usize;
        if best.is_none_or(|(most, _)| held > most) {
            best = Some((held, *start));
        }
    }
    best
}

/// The part of a line around byte `at`, with what was looked for marked.
fn crop(
    line: &str,
    at: usize,
    cut: (bool, bool),
    query: &Query,
    current: &impl Fn() -> bool,
) -> Option<Passage> {
    let mut start = line[..at]
        .char_indices()
        .rev()
        .nth(LEAD - 1)
        .map_or(0, |(start, _)| start);
    if start > 0 && !line[..start].ends_with(' ') {
        // Not from the middle of a word, unless it is a long one.
        start += line[start..at].find(' ').map_or(0, |space| space + 1);
    }
    let mut end = line[start..]
        .char_indices()
        .nth(LENGTH)
        .map_or(line.len(), |(end, _)| start + end);
    if end < line.len()
        && let Some(space) = line[start..end].rfind(' ')
        && space > (end - start) / 2
    {
        end = start + space;
    }
    let shown = line[start..end].trim_end();
    let before = if cut.0 || start > 0 { CUT_BEFORE } else { "" };
    let after = if cut.1 || end < line.len() {
        CUT_AFTER
    } else {
        ""
    };
    let marks = query.highlights(shown, MARKS, current)?.ranges;
    Some(Passage {
        text: format!("{before}{shown}{after}"),
        marks: marks
            .into_iter()
            .map(|mark| mark.start + before.len()..mark.end + before.len())
            .collect(),
    })
}

/// Whether `character` shows, and turns none of the text around it.
fn takes_room(character: char) -> bool {
    !character.is_control()
        && !matches!(
            character,
            WORD_JOINER
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
                | char::REPLACEMENT_CHARACTER
        )
}

/// `text` on one line, without what takes no room or turns the text around.
fn line(text: &str) -> String {
    let mut line = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        let before = line.len();
        if before > 0 {
            line.push(' ');
        }
        let started = line.len();
        line.extend(word.chars().filter(|character| takes_room(*character)));
        if line.len() == started {
            line.truncate(before);
        }
    }
    line
}

/// Markdown as it reads, with its blocks on lines of their own.
fn rendered(text: &str) -> String {
    use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
    let options =
        Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS;
    let mut read = String::with_capacity(text.len());
    for event in Parser::new_ext(text, options) {
        match event {
            Event::Text(text) | Event::Code(text) => read.push_str(&text),
            Event::SoftBreak => read.push(' '),
            Event::Start(Tag::Emphasis | Tag::Strong | Tag::Strikethrough | Tag::Link { .. })
            | Event::End(
                TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough | TagEnd::Link,
            ) => {}
            _ => read.push('\n'),
        }
    }
    read
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str, reading: Reading, query: &str) -> Option<Passage> {
        let query = Query::prepare(query, &|| true).unwrap();
        let mut excerpt = Excerpt::new(&query);
        excerpt
            .read(text, reading, Author::Agent, (false, false), &|| true)
            .unwrap();
        excerpt.found().map(|(_, passage)| passage)
    }
    fn marked(passage: &Passage) -> Vec<&str> {
        passage
            .marks
            .iter()
            .map(|mark| &passage.text[mark.clone()])
            .collect()
    }

    /// Where `passage` is in `blocks`: the block and the word of each place.
    fn placed<'a>(passage: &Passage, blocks: &[&'a str], query: &str) -> Vec<(usize, &'a str)> {
        let query = Query::prepare(query, &|| true).unwrap();
        let blocks: Vec<_> = (blocks.iter())
            .map(|text| (*text, query.highlights(text, 100, &|| true).unwrap().ranges))
            .collect();
        let places = passage.places(&blocks, &|| true).unwrap();
        (places.into_iter())
            .map(|(block, at)| (block, &blocks[block].0[at]))
            .collect()
    }

    /// The words of a passage are told from the same ones elsewhere in what
    /// it was read from, whichever blocks draw it.
    #[test]
    fn a_passage_is_found_again_in_the_blocks_it_is_drawn_in() {
        let far = format!("The linker {} needs memory.", "and so on ".repeat(30));
        let other = "Nothing of it is said here.";
        let near = "Then **linker** memory grew.";
        let text = [&*far, other, other, other, other, other, other, other, near].join("\n\n");
        let drawn = "Then linker memory grew.";
        let blocks = [
            &*far, other, other, other, other, other, other, other, drawn,
        ];
        let passage = read(&text, Reading::Prose, "linker memory").unwrap();
        assert_eq!(
            placed(&passage, &blocks, "linker memory"),
            [(8, "linker"), (8, "memory")]
        );

        // Two blocks can hold the words between them.
        let passage = read(
            "- The linker ran\n- Out of memory",
            Reading::Prose,
            "linker memory",
        );
        assert_eq!(
            placed(
                &passage.unwrap(),
                &["The linker ran", "Out of memory"],
                "linker memory"
            ),
            [(0, "linker"), (1, "memory")]
        );

        // What is drawn beside the words need not be what was read.
        let passage = read("See #12, the needle, there", Reading::Written, "needle").unwrap();
        let blocks = ["a needle", "See Fix it, the needle, there"];
        assert_eq!(placed(&passage, &blocks, "needle"), [(1, "needle")]);
        assert!(placed(&passage, &["nothing"], "needle").is_empty());
        assert!(placed(&Passage::default(), &["needle"], "needle").is_empty());
    }

    /// A cell or a list's line that is only the word reads as every passage
    /// with the word does, until what stands around it is read too.
    #[test]
    fn a_passage_is_one_cell_of_a_column_that_repeats_its_word() {
        let table = "| Step | Needs |\n|---|---|\n| load | memory |\n| check | memory |\n\
                     | linker | memory |\n| strip | memory |";
        let cells = [
            "Step", "Needs", "load", "memory", "check", "memory", "linker", "memory", "strip",
            "memory",
        ];
        let passage = Passage {
            text: "… check memory linker …".into(),
            marks: vec![10..16],
        };
        assert_eq!(placed(&passage, &cells, "memory"), [(5, "memory")]);

        let whole = read(table, Reading::Prose, "linker memory").unwrap();
        let places = placed(&whole, &cells, "linker memory");
        assert_eq!(places.len(), 5, "the passage quotes the whole table");

        let far = "It loads and checks every section of the file before it goes on. ".repeat(4);
        let text = format!("- memory\n- {far}\n- linker\n- memory\n- {far}\n- memory");
        let lines = ["memory", &far, "linker", "memory", &far, "memory"];
        let passage = read(&text, Reading::Prose, "linker memory").unwrap();
        assert_eq!(
            placed(&passage, &lines, "linker memory"),
            [(2, "linker"), (3, "memory")]
        );
    }

    #[test]
    fn a_passage_is_one_line_around_the_words() {
        let passage = read(
            "## Memory\n\nThe **linker** ran\nout of `memory`.\n",
            Reading::Prose,
            "memory linker",
        )
        .unwrap();
        assert_eq!(passage.text, "Memory The linker ran out of memory.");
        assert_eq!(marked(&passage), ["Memory", "linker", "memory"]);

        let long = format!(
            "{} the linker ran out of memory {}",
            "one linker alone ".repeat(200),
            "and on ".repeat(200)
        );
        let passage = read(&long, Reading::Prose, "memory linker").unwrap();
        assert!(passage.text.starts_with("… "), "{}", passage.text);
        assert!(passage.text.ends_with(" …"));
        assert!(passage.text.chars().count() <= LENGTH + 4);
        assert!(
            marked(&passage).contains(&"memory"),
            "where they stand together: {}",
            passage.text
        );
    }

    #[test]
    fn a_passage_is_found_where_only_reading_or_writing_holds_it() {
        let passage = read("the **whole** plan", Reading::Prose, "\"the whole\"").unwrap();
        assert_eq!(passage.text, "the whole plan");
        assert_eq!(marked(&passage), ["the whole"]);
        let passage = read(
            "see [the plan](https://example.test/plan)",
            Reading::Prose,
            "example.test",
        )
        .unwrap();
        assert_eq!(marked(&passage), ["example.test"]);
        assert_eq!(read("the plan", Reading::Prose, "needle"), None);
    }

    #[test]
    fn a_passage_is_cut_between_characters_and_drops_what_has_no_width() {
        let text = format!("{}needle{}", "漢".repeat(900), "é".repeat(900));
        let passage = read(&text, Reading::Written, "needle").unwrap();
        assert_eq!(marked(&passage), ["needle"]);
        assert!(passage.text.chars().count() <= LENGTH + 4);
        let passage = read(
            "a\u{1b}[1m\u{202e} \u{0}\tneedle",
            Reading::Written,
            "needle",
        )
        .unwrap();
        assert_eq!(passage.text, "a[1m needle");
        // What the line has no room for apart is still shown.
        let passage = read("two  spaces", Reading::Written, "\"two  spaces\"").unwrap();
        assert_eq!(passage.text, "two spaces");
        assert!(passage.marks.is_empty());
    }

    #[test]
    fn a_passage_from_elsewhere_keeps_only_marks_in_its_text() {
        let passage = Passage {
            text: "é needle".into(),
            marks: vec![0..1, 0..2, 1..4, 3..9, 9..20],
        };
        assert_eq!(passage.checked().marks, [0..2, 3..9]);
    }

    #[test]
    fn nothing_logs_the_words() {
        let passage = read("a needle", Reading::Written, "needle").unwrap();
        assert!(!format!("{passage:?}").contains("needle"));
    }
}
