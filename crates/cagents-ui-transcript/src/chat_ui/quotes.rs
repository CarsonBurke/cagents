//! What a message is about, folded to one chip each: lines of code, a review
//! discussion or failed checks.
//!
//! A quote is part of the message's text, as `Ask about these lines` writes it: where
//! the lines are, then the lines in a fence. That text is what is saved,
//! queued and sent, so an agent reads it whole and a phone or an older window
//! shows it. Only the message box and the message as shown take it apart, and
//! [`Composer::text`] gives back exactly what [`split`] took.
use super::{attachment_draft, syntax_fences::Highlight};
use crate::chat::quotation::{self, Fenced, Heading, Quoted};
use crate::editor_history::TextChange;
use cosmic::iced::Color;
use cosmic::widget::text_editor::{Action, Content, Cursor, Edit};
use std::ops::{Deref, DerefMut, Range};
use std::sync::{Arc, Mutex, PoisonError};

/// What a person reads for [`quotation::REPORTED`], which stays in the message.
const EDIT: &str = "an agent’s edit";

/// One quote, with the text it was read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Quote {
    raw: Arc<str>,
    path: Range<usize>,
    /// Empty when only the file is known.
    lines: Range<usize>,
    old: bool,
    comparison: Range<usize>,
    /// The quoted lines, without a line break after the last.
    code: Arc<str>,
    tones: Tones,
    /// The lines carry their `+` and `-`.
    signs: bool,
    /// `(The first 200 of 340 lines.)`, where not all were quoted.
    note: Range<usize>,
}

/// How a quote's lines were last coloured, and by which colours. Drawing them
/// with the same highlighting spares shaping them again.
#[derive(Debug, Clone, Default)]
struct Tones(Arc<Mutex<Option<([Option<Color>; 2], Highlight)>>>);

/// What a quote was last drawn in is no part of what it says.
impl PartialEq for Tones {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Tones {}

impl Quote {
    /// The quote `text` begins with, up to what is written after it.
    fn leading(text: &str) -> Option<Self> {
        let heading = text.find('\n')?;
        let Heading {
            path,
            lines,
            old,
            comparison,
        } = Heading::parse(&text[..heading])?;

        let fenced = heading + 1;
        let opening = text[fenced..].strip_prefix('\n')?;
        let fence = Fenced::leading(opening)?;
        let language = fence.language;
        if !language.chars().all(char::is_alphanumeric) {
            return None;
        }
        let code = &opening[fence.code];
        let code = code.strip_suffix('\n').unwrap_or(code).into();
        let mut end = fenced + 1 + fence.end;

        let mut note = end..end;
        let noted = quotation::note(&text[end..]);
        if noted > 0 {
            note = end + 1..end + noted;
            end = note.end;
        }
        // The line break that ends it, and the blank line under it.
        end += text[end..]
            .bytes()
            .take(2)
            .take_while(|byte| *byte == b'\n')
            .count();

        Some(Self {
            raw: text[..end].into(),
            path,
            lines,
            old,
            comparison,
            code,
            tones: Tones::default(),
            signs: language == "diff",
            note,
        })
    }

    /// What is quoted.
    pub fn subject(&self) -> Quoted {
        Quoted::of(&self.raw[self.comparison.clone()])
    }

    /// Its first line, which the message says before what is quoted.
    pub fn heading(&self) -> String {
        let Range { start, end } = self.comparison;
        let rest = self.raw[end..].lines().next().unwrap_or_default();
        format!("{}{}{rest}", &self.raw[..start], self.comparison())
    }

    /// What the lines are of, as a person reads it.
    fn comparison(&self) -> &str {
        match &self.raw[self.comparison.clone()] {
            quotation::REPORTED => EDIT,
            comparison => comparison,
        }
    }

    /// The number of the pull request it is from.
    pub fn pull_request(&self) -> Option<u64> {
        let (_, rest) = self.raw[self.comparison.clone()].split_once("pull request #")?;
        rest.split(' ').next()?.parse().ok()
    }

    /// The file the lines are in, or how many checks failed.
    pub fn path(&self) -> &str {
        &self.raw[self.path.clone()]
    }

    /// Which lines they are, and of what: `lines 5–10, unstaged`. The number
    /// of a pull request they are discussed on comes first, where a chip that
    /// runs out of room keeps it.
    pub fn place(&self) -> String {
        let lines = &self.raw[self.lines.clone()];
        let old = if self.old { "old " } else { "" };
        let lines = match lines.split_once('-') {
            Some((first, last)) => format!("{old}lines {first}–{last}"),
            None => format!("{old}line {lines}"),
        };
        if let Some(number) = self.pull_request() {
            match self.subject() {
                Quoted::Discussion if self.lines.is_empty() => {
                    return format!("#{number}, discussion");
                }
                Quoted::Discussion => return format!("#{number}, {lines}"),
                Quoted::Checks => return format!("#{number}, failed checks"),
                Quoted::Lines => {}
            }
        }
        let comparison = self.comparison();
        let comparison = comparison
            .strip_prefix("the ")
            .and_then(|kind| kind.strip_suffix(" changes"))
            .or_else(|| comparison.strip_prefix("this branch "))
            .unwrap_or(comparison);
        if self.lines.is_empty() {
            return comparison.to_owned();
        }
        format!("{lines}, {comparison}")
    }

    /// The quote in one line, for a screen reader or a row of the queue.
    pub fn name(&self) -> String {
        let kind = match self.subject() {
            Quoted::Discussion => "Discussion on ",
            Quoted::Lines | Quoted::Checks => "",
        };
        format!("{kind}{}, {}", self.path(), self.place())
    }

    /// The quoted lines, without a line break after the last.
    pub fn code(&self) -> &Arc<str> {
        &self.code
    }

    /// The lines in the colours their comparison gives them, `added` and
    /// `removed`.
    pub fn highlight(&self, added: Option<Color>, removed: Option<Color>) -> Highlight {
        let mut tones = self.tones.0.lock().unwrap_or_else(PoisonError::into_inner);
        let colors = [added, removed];
        if let Some((_, highlight)) = tones.as_ref().filter(|(drawn, _)| *drawn == colors) {
            return highlight.clone();
        }
        let highlight = Highlight::lines(&self.code, |line| {
            match line.as_bytes().first().filter(|_| self.signs) {
                Some(b'+') => added,
                Some(b'-') => removed,
                _ => None,
            }
        });
        *tones = Some((colors, highlight.clone()));
        highlight
    }

    /// Exposed text, not allocator or renderer totals.
    pub fn retained_bytes(&self) -> usize {
        self.raw.len() + self.code.len()
    }

    /// How many lines there were, when these are only the first of them.
    pub fn note(&self) -> Option<&str> {
        Some(self.raw[self.note.clone()].trim_matches(['(', ')'])).filter(|note| !note.is_empty())
    }
}

/// The quotes a message is about, and the offset its own words start at.
pub fn split(text: &str) -> (Vec<Quote>, usize) {
    let mut quotes = Vec::new();
    let mut at = 0;
    while let Some(quote) = Quote::leading(&text[at..]) {
        at += quote.raw.len();
        quotes.push(quote);
    }
    (quotes, at)
}

/// The quotes of `text` and its own words, which go before the quotes when
/// they begin with a command: `/review`, then what to review.
pub fn parts(text: &str) -> (Vec<Quote>, &str) {
    let (quotes, words) = split(text);
    if quotes.is_empty() && commands(text) {
        for (at, _) in text.match_indices("\n\nAbout ") {
            let after = at + 2;
            let (quotes, read) = split(&text[after..]);
            if after + read == text.len() {
                return (quotes, &text[..at]);
            }
        }
    }
    (quotes, &text[words..])
}

/// Whether a message is read as a command, which only its first word can be.
fn commands(words: &str) -> bool {
    let words = words.trim_start();
    // A skill comes back from the provider in its own spelling.
    words.starts_with(['/', '$']) || words.starts_with("[$")
}

/// The message being written: its words, which the editor holds, and the
/// quotes folded above them.
///
/// It stands for the editor's own content wherever the caret or an edit is
/// concerned. [`Self::text`] is the whole message.
#[derive(Default)]
pub struct Composer {
    content: Content<cosmic::Renderer>,
    quotes: Vec<Quote>,
    /// The text of the quote whose lines are shown. It is that quote's own,
    /// wherever an undo puts it.
    open: Option<Arc<str>>,
}

impl Composer {
    pub fn new() -> Self {
        Self::default()
    }

    /// The whole message: the quotes, then the words, or the other way around
    /// for a command.
    pub fn text(&self) -> String {
        self.joined().0
    }

    /// Whether the draft has neither quotes nor non-whitespace words, without
    /// allocating a full copy of the draft text.
    pub fn is_blank(&self) -> bool {
        self.quotes.is_empty()
            && (0..self.content.line_count()).all(|index| {
                self.content
                    .with_line(index, |line| line.text.trim().is_empty())
                    == Some(true)
            })
    }

    /// Whether [`Self::text`] contains `needle`, avoiding a full draft `String`
    /// allocation on every view frame in the common cases.
    pub fn contains(&self, needle: &str) -> bool {
        if needle.is_empty() {
            return true;
        }
        if !needle.contains(['\n', '\r']) {
            if self.quotes.iter().any(|quote| quote.raw.contains(needle)) {
                return true;
            }
            return (0..self.content.line_count()).any(|index| {
                self.content
                    .with_line(index, |line| line.text.contains(needle))
                    == Some(true)
            });
        }
        if self.quotes.is_empty() && !needle.contains('\r') {
            let first = needle.split('\n').next().unwrap_or_default();
            let has_first = (0..self.content.line_count()).any(|index| {
                self.content
                    .with_line(index, |line| line.text.ends_with(first))
                    == Some(true)
            });
            if !has_first {
                return false;
            }
        }
        self.text().contains(needle)
    }

    /// The whole message, and where in it the words are.
    pub fn joined(&self) -> (String, usize) {
        let words = self.content.text();
        if self.quotes.is_empty() {
            return (words, 0);
        }
        let mut text = String::new();
        let first = commands(&words);
        if first {
            text.push_str(&words);
            text.push_str("\n\n");
        }
        for quote in &self.quotes {
            separate(&mut text);
            text.push_str(&quote.raw);
        }
        if first || words.is_empty() {
            let at = if first { 0 } else { text.len() };
            return (text, at);
        }
        separate(&mut text);
        let at = text.len();
        text.push_str(&words);
        (text, at)
    }

    /// What putting `next` in this one's place does to the words, where text
    /// was put in at byte `at` of [`Self::text`].
    pub fn inserted_change(&self, next: &Self, at: usize) -> Option<TextChange> {
        let at = at.saturating_sub(self.joined().1);
        crate::editor_history::replacement(&excerpt(&self.content), &excerpt(&next.content), at)
    }

    /// The words alone.
    pub fn words(&self) -> String {
        self.content.text()
    }

    /// Whether there is nothing written and nothing quoted.
    pub fn is_empty(&self) -> bool {
        self.quotes.is_empty() && self.content.is_empty()
    }

    pub fn quotes(&self) -> &[Quote] {
        &self.quotes
    }

    /// The words to edit beside the quotes, for undo to replay both.
    pub fn editing(&mut self) -> (&mut Content<cosmic::Renderer>, &mut Vec<Quote>) {
        (&mut self.content, &mut self.quotes)
    }

    /// Quotes what `text` holds after the others, unless it is quoted already.
    /// Answers whether it held anything; what else is in it is left to the
    /// caller.
    pub fn quote(&mut self, text: &str) -> bool {
        let (quotes, read) = split(text);
        let quoted = read == text.len() && !quotes.is_empty();
        if quoted {
            for quote in quotes {
                let same = |held: &Quote| held.raw.trim_end() == quote.raw.trim_end();
                if !self.quotes.iter().any(same) {
                    self.quotes.push(quote);
                }
            }
        }
        quoted
    }

    pub fn remove_quote(&mut self, index: usize) -> bool {
        let found = index < self.quotes.len();
        if found {
            self.quotes.remove(index);
        }
        found
    }

    /// Shows the lines of the quote at `index`, or folds them again.
    pub fn toggle_quote(&mut self, index: usize) {
        let open = self.open_quote().is_some_and(|(open, _)| open == index);
        self.open = self
            .quotes
            .get(index)
            .filter(|_| !open)
            .map(|quote| Arc::clone(&quote.raw));
    }

    pub fn open_quote(&self) -> Option<(usize, &Quote)> {
        let open = self.open.as_ref()?;
        self.quotes
            .iter()
            .enumerate()
            .find(|(_, quote)| Arc::ptr_eq(&quote.raw, open))
    }

    /// Folds the quotes among the words too, after the others, where two
    /// messages were joined. Answers whether there were any.
    pub fn gather(&mut self) -> bool {
        let words = self.content.text();
        let mut found = Vec::new();
        let mut read = 0;
        for (at, _) in words.match_indices("About ") {
            if at < read || !(at == 0 || words.as_bytes()[at - 1] == b'\n') {
                continue;
            }
            if let Some(quote) = Quote::leading(&words[at..]) {
                read = at + quote.raw.len();
                found.push((at..read, quote));
            }
        }
        for (range, _) in found.iter().rev() {
            cut(&mut self.content, range.clone());
        }
        let gathered = !found.is_empty();
        self.quotes
            .extend(found.into_iter().map(|(_, quote)| quote));
        gathered
    }

    /// The whole message as the editor would hold it, with the selection
    /// where it is; `None` when the words are all of it.
    pub fn flat(&self) -> Option<Content<cosmic::Renderer>> {
        if self.quotes.is_empty() {
            return None;
        }
        let (text, at) = self.joined();
        let mut content = Content::with_text(&text);
        let words = excerpt(&self.content);
        let whole = excerpt(&content);
        let moved = |position| Some(whole.position(at + words.offset(position)?));
        let selection = self.content.selection_span();
        if let Some(position) = moved(selection.position) {
            attachment_draft::move_to(
                &mut content,
                Cursor {
                    position,
                    selection: selection.selection.and_then(moved),
                },
            );
        }
        Some(content)
    }
}

/// Sets what follows `text` apart from it, unless a line break already does.
fn separate(text: &mut String) {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push_str("\n\n");
    }
}

fn excerpt(content: &Content<cosmic::Renderer>) -> crate::editor_history::Excerpt {
    attachment_draft::excerpt(content, 0, content.line_count().saturating_sub(1))
}

impl Deref for Composer {
    type Target = Content<cosmic::Renderer>;

    fn deref(&self) -> &Self::Target {
        &self.content
    }
}

impl DerefMut for Composer {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.content
    }
}

impl From<Content<cosmic::Renderer>> for Composer {
    /// Folds the quotes `content` holds. The caret stays with the words it
    /// was in, or goes to their start.
    fn from(mut content: Content<cosmic::Renderer>) -> Self {
        let text = content.text();
        let (quotes, words) = parts(&text);
        if !quotes.is_empty() {
            let start = words.as_ptr() as usize - text.as_ptr() as usize;
            let quoted = if start == 0 {
                words.len()..text.len()
            } else {
                0..start
            };
            cut(&mut content, quoted);
        }
        Self {
            content,
            quotes,
            open: None,
        }
    }
}

/// Takes `range` out of `content`, whose selection stays with the text it was
/// in. Cut rather than read again, which could join line endings the rest
/// keeps apart. Where `range` ends inside a line break, as when the words
/// after a quote begin with a carriage return, the whole break goes.
fn cut(content: &mut Content<cosmic::Renderer>, range: Range<usize>) {
    let whole = excerpt(content);
    let selection = content.selection_span();
    let [start, end] = [range.start, range.end].map(|offset| whole.position(offset));
    let (Some(from), Some(to)) = (whole.offset(start), whole.offset(end)) else {
        return;
    };
    let range = from..to;
    attachment_draft::move_to(
        content,
        Cursor {
            position: end,
            selection: Some(start),
        },
    );
    content.perform(Action::Edit(Edit::Paste(Arc::new(String::new()))));
    let left = excerpt(content);
    let moved = |position| {
        let at = whole.offset(position)?;
        Some(left.position(if at >= range.end {
            at - range.len()
        } else {
            at.min(range.start)
        }))
    };
    if let Some(position) = moved(selection.position) {
        attachment_draft::move_to(
            content,
            Cursor {
                position,
                selection: selection
                    .selection
                    .and_then(moved)
                    .filter(|anchor| *anchor != position),
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::widget::text_editor::{Motion, Position};

    const ONE: &str =
        "About src/retry.rs:5-10, in the unstaged changes:\n\n```diff\n+a\n-b\n```\n\n";
    const TWO: &str = "About a, in b.rs:7 (old), in commit 12ab:\n\n````rs\n```\n````\n(The first 1 of 3 lines.)\n\n";

    const THREAD: &str = "About src/retry.rs:40-42 (old), in a discussion on pull request #7:\n\n```text\nhttps://github.com/o/r/pull/7#discussion_r1\n\nann wrote:\n> Is that meant?\n```\n\n";
    const FILE_THREAD: &str = "About src/retry.rs, in a discussion on pull request #7:\n\n```text\nann wrote:\n> Why?\n```\n\n";
    const CHECKS: &str = "About 2 checks that didn't pass, in the failed checks of pull request #7:\n\n```text\nAt commit 1a2b3c4\nCI / test, shard:3: failed\n```\n\n";

    fn composer(text: &str) -> Composer {
        Content::with_text(text).into()
    }

    #[test]
    fn discussions_and_checks_fold_like_lines() {
        let text = format!("{ONE}{THREAD}{FILE_THREAD}{CHECKS}Why?");
        let (quotes, words) = parts(&text);
        assert_eq!(words, "Why?");
        let read: Vec<_> = quotes
            .iter()
            .map(|quote| (quote.subject(), quote.path(), quote.place()))
            .collect();
        let read: Vec<_> = read
            .iter()
            .map(|(subject, path, place)| (*subject, *path, place.as_str()))
            .collect();
        assert_eq!(
            read,
            [
                (Quoted::Lines, "src/retry.rs", "lines 5–10, unstaged"),
                (Quoted::Discussion, "src/retry.rs", "#7, old lines 40–42"),
                (Quoted::Discussion, "src/retry.rs", "#7, discussion"),
                (
                    Quoted::Checks,
                    "2 checks that didn't pass",
                    "#7, failed checks"
                ),
            ]
        );
        assert_eq!(
            quotes[1].name(),
            "Discussion on src/retry.rs, #7, old lines 40–42"
        );
        assert_eq!(
            quotes[2].heading(),
            "About src/retry.rs, in a discussion on pull request #7:"
        );
        let numbers: Vec<_> = quotes.iter().map(Quote::pull_request).collect();
        assert_eq!(numbers, [None, Some(7), Some(7), Some(7)]);
        let since = ONE.replace("the unstaged changes", "pull request #12 since commit 1a");
        assert_eq!(parts(&since).0[0].pull_request(), Some(12));
    }

    #[test]
    fn the_same_thing_is_quoted_once() {
        let mut composer = composer(THREAD.trim_end());
        assert!(composer.quote(THREAD) && composer.quote(CHECKS) && composer.quote(CHECKS));
        assert_eq!(composer.quotes().len(), 2);
    }

    #[test]
    fn a_quote_says_where_its_lines_are() {
        let text = format!("{ONE}{TWO}Why?");
        let (quotes, words) = parts(&text);
        assert_eq!(words, "Why?");
        assert_eq!(quotes[0].path(), "src/retry.rs");
        assert_eq!(quotes[0].place(), "lines 5–10, unstaged");
        assert_eq!(&**quotes[0].code(), "+a\n-b");
        let [added, removed] = [Color::WHITE, Color::BLACK].map(Some);
        let coloured = quotes[0].highlight(added, removed);
        let colours = coloured
            .all(quotes[0].code())
            .iter()
            .filter(|span| span.text != "\n")
            .map(|span| span.color)
            .collect::<Vec<_>>();
        assert_eq!(colours, [added, removed]);
        assert!(coloured.ptr_eq(&quotes[0].clone().highlight(added, removed)));
        assert!(!coloured.ptr_eq(&quotes[0].highlight(removed, added)));
        assert_eq!(quotes[0].note(), None);
        assert_eq!(quotes[1].path(), "a, in b.rs");
        assert_eq!(quotes[1].place(), "old line 7, commit 12ab");
        assert_eq!(&**quotes[1].code(), "```");
        assert_eq!(quotes[1].note(), Some("The first 1 of 3 lines."));
        assert_eq!(quotes[1].name(), "a, in b.rs, old line 7, commit 12ab");
    }

    /// The message keeps the words that tell a quote from the person's own,
    /// also to a service of another version.
    #[test]
    fn a_quoted_edit_is_named_plainly_and_sent_as_before() {
        for (reference, place) in [
            ("src/a.rs:4", "line 4, an agent’s edit"),
            ("src/a.rs", "an agent’s edit"),
        ] {
            let text = quotation::about(reference, quotation::REPORTED, "rs", "x\n");
            assert!(text.starts_with(&format!("About {reference}, in a reported edit:\n")));
            let mut composer = composer("");
            assert!(composer.quote(&text));
            let quote = &composer.quotes()[0];
            assert_eq!(quote.subject(), Quoted::Lines);
            assert_eq!(quote.place(), place);
            assert_eq!(quote.name(), format!("src/a.rs, {place}"));
            assert_eq!(
                quote.heading(),
                format!("About {reference}, in an agent’s edit:")
            );
            assert_eq!(composer.text().trim_end(), text.trim_end());
        }
    }

    /// Whatever is folded, saving or sending the message gives the same text.
    #[test]
    fn the_whole_text_survives_folding() {
        let trimmed = ONE.trim_end();
        for text in [
            String::new(),
            "Just words\n".to_owned(),
            ONE.to_owned(),
            trimmed.to_owned(),
            format!("{ONE}Why?\n"),
            format!("{ONE}{TWO}Why?"),
            format!("{ONE}\n\n  Why?"),
            format!("{THREAD}{CHECKS}{FILE_THREAD}Why?"),
            format!("/review this\n\n{CHECKS}"),
            format!("{trimmed}\nWhy?"),
            format!("Look:\n\n{ONE}"),
            format!("/review this\n\n{ONE}{TWO}"),
            format!("/review this\n\n{ONE}and more"),
            format!("{ONE}/review"),
            format!("$commits this\n\n{ONE}"),
            format!("[$commits](a/SKILL.md) this\n\n{ONE}"),
            format!("\n /review this\n\n{ONE}"),
            "About x:1, in y:\n\n```\nnever closed".to_owned(),
            "About x:1, in y:\n\n```\n```words".to_owned(),
            "About x:one, in y:\n\n```\n```\n".to_owned(),
        ] {
            let composer = composer(&text);
            if text.starts_with(ONE) && text.ends_with("/review") {
                // The words come first once they are a command.
                assert_eq!(composer.text(), format!("/review\n\n{ONE}"));
            } else {
                assert_eq!(composer.text(), text);
            }
            if let Some(flat) = composer.flat() {
                assert_eq!(flat.text(), composer.text());
            }
        }
        assert_eq!(composer(&format!("{ONE}{TWO}Why?")).quotes().len(), 2);
        assert_eq!(composer(&format!("Look:\n\n{ONE}")).quotes().len(), 0);
        assert_eq!(
            composer(&format!("/review this\n\n{ONE}{TWO}")).words(),
            "/review this"
        );
    }

    /// The quote's last line break and the carriage return after it read as
    /// one break, which no caret can be inside.
    #[test]
    fn words_that_begin_with_a_carriage_return_leave_the_quote_folded() {
        for words in ["\rWhy?", "\r\nWhy?", "\r"] {
            let mut content = Content::with_text(&format!("{ONE}{words}"));
            content.perform(Action::Move(Motion::DocumentEnd));
            let mut composer = Composer::from(content);
            assert_eq!(composer.quotes().len(), 1, "{words:?}");
            assert_eq!(composer.words().trim(), words.trim(), "{words:?}");
            assert!(composer.flat().is_some(), "{words:?}");
            composer.perform(Action::Edit(Edit::Insert('!')));
            assert!(composer.words().ends_with('!'), "{words:?}");
        }
    }

    #[test]
    fn words_written_after_a_trimmed_quote_are_set_apart() {
        let mut composer = composer(ONE.trim_end());
        assert!(composer.words().is_empty() && !composer.is_empty());
        composer.perform(Action::Edit(Edit::Paste(Arc::new("Why?".into()))));
        assert_eq!(composer.text(), format!("{}\n\nWhy?", ONE.trim_end()));
        assert!(composer.quote(TWO));
        assert_eq!(composer.text(), format!("{}\n\n{TWO}Why?", ONE.trim_end()));
        assert!(!composer.quote("Not a quote"));
        composer.toggle_quote(0);
        assert_eq!(composer.open_quote().unwrap().1.path(), "src/retry.rs");
        assert!(composer.remove_quote(0) && composer.open_quote().is_none());
        assert_eq!(composer.text(), format!("{TWO}Why?"));
    }

    /// A message that comes back to a draft joins it with a line break.
    #[test]
    fn joined_messages_keep_their_quotes_folded() {
        let mut composer = composer(&format!("Why?\n{ONE}How?\n{TWO}Who?"));
        assert!(composer.quotes().is_empty());
        composer.perform(Action::Move(Motion::DocumentEnd));
        assert!(composer.gather() && !composer.gather());
        assert_eq!(composer.quotes().len(), 2);
        assert_eq!(composer.words(), "Why?\nHow?\nWho?");
        assert_eq!(composer.cursor().position, Position { line: 2, column: 4 });
        assert_eq!(composer.text(), format!("{ONE}{TWO}Why?\nHow?\nWho?"));
    }

    /// An undo that brings an earlier quote back leaves the open one open.
    #[test]
    fn the_open_quote_stays_open_where_an_undo_moves_it() {
        let mut composer = composer(&format!("{ONE}{TWO}"));
        let both = composer.quotes().to_vec();
        composer.remove_quote(0);
        composer.toggle_quote(0);
        *composer.editing().1 = both;
        assert_eq!(composer.open_quote().unwrap().0, 1);
        composer.toggle_quote(1);
        assert!(composer.open_quote().is_none());
    }

    /// The caret stays in the words it was among, folded and laid out whole.
    #[test]
    fn the_caret_stays_with_its_words() {
        let mut content = Content::with_text(&format!("{ONE}one\ntwo"));
        content.perform(Action::Move(Motion::DocumentEnd));
        let end = content.cursor().position;
        let composer = Composer::from(content);
        let caret = Position { line: 1, column: 3 };
        assert_eq!(composer.cursor().position, caret);
        assert_eq!(composer.flat().unwrap().cursor().position, end);
        let start = Composer::from(Content::with_text(&format!("{ONE}one")));
        assert_eq!(start.cursor().position, Position { line: 0, column: 0 });
    }

    #[test]
    fn composer_is_blank_and_contains_match_text() {
        let empty = Composer::new();
        assert!(empty.is_blank());
        assert!(empty.contains(""));
        assert!(!empty.contains("hello"));

        let spaces = Composer::from(Content::with_text("   \n\t \n"));
        assert!(spaces.is_blank());
        assert!(!spaces.contains("hello"));

        let multi = Composer::from(Content::with_text("first line\nsecond line\nthird line"));
        assert!(!multi.is_blank());
        for needle in [
            "",
            "second",
            "missing",
            "first line\nsecond",
            "second line\nthird line",
            "first line\nthird",
        ] {
            assert_eq!(
                multi.contains(needle),
                multi.text().contains(needle),
                "needle={needle:?}"
            );
        }

        let quoted = composer(&format!("{ONE}Ask about this\nplease"));
        assert!(!quoted.is_blank());
        for needle in [
            "Ask about this",
            "Ask about this\nplease",
            "src/lib.rs",
            "not present",
        ] {
            assert_eq!(
                quoted.contains(needle),
                quoted.text().contains(needle),
                "quoted needle={needle:?}"
            );
        }
    }
}
