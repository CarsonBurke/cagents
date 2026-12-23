//! What a message is about, folded to one chip each: lines of code, or GitHub
//! issues.
//!
//! A quote is part of the message's text. `Ask an agent` writes where the
//! lines are, then the lines in a fence; the composer's Issues writes a list
//! ([`attached_issues`]). That text is what is saved, queued and sent, so an
//! agent reads it whole and a phone or an older window shows it. Only the
//! message box and the message as shown take it apart, and [`Composer::text`]
//! gives back exactly what [`split`] took.
use super::attachment_draft;
use cagents::chat::attached_issues::{self, Attached};
use cosmic::widget::text_editor::{Action, Content, Cursor, Edit};
use std::ops::{Deref, DerefMut, Range};
use std::sync::Arc;

/// One quote, with the text it was read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Quote {
    Lines(Lines),
    Issues(Issues),
}

impl Quote {
    /// The quote `text` begins with, up to what is written after it.
    fn leading(text: &str) -> Option<Self> {
        if let Some((attached, end)) = attached_issues::leading(text) {
            return Some(Self::Issues(Issues {
                raw: text[..end].into(),
                attached: attached.into(),
            }));
        }
        Lines::leading(text).map(Self::Lines)
    }

    fn raw(&self) -> &Arc<str> {
        match self {
            Self::Lines(lines) => &lines.raw,
            Self::Issues(issues) => &issues.raw,
        }
    }

    /// The quote in one line, for a screen reader or a row of the queue.
    pub fn name(&self) -> String {
        match self {
            Self::Lines(lines) => lines.name(),
            Self::Issues(issues) => issues.name(),
        }
    }

    /// The issues, when that is what it quotes.
    pub fn issues(&self) -> Option<&Attached> {
        match self {
            Self::Lines(_) => None,
            Self::Issues(issues) => Some(&issues.attached),
        }
    }
}

/// GitHub issues chosen together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issues {
    raw: Arc<str>,
    attached: Arc<Attached>,
}

impl Issues {
    /// How many there are, or which one it is, and whose when they are on
    /// another host than github.com.
    pub fn name(&self) -> String {
        let repository = &self.attached.repository;
        let elsewhere = repository.split('/').count() > 2;
        match &*self.attached.issues {
            [issue] if elsewhere => format!("{repository}#{} {}", issue.number, issue.title),
            [issue] => format!("#{} {}", issue.number, issue.title),
            issues if elsewhere => format!("{} issues of {repository}", issues.len()),
            issues => format!("{} issues", issues.len()),
        }
    }

    pub fn attached(&self) -> &Attached {
        &self.attached
    }
}

/// Lines of code, where a comparison showed them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lines {
    raw: Arc<str>,
    path: Range<usize>,
    lines: Range<usize>,
    old: bool,
    comparison: Range<usize>,
    code: Range<usize>,
    /// The lines carry their `+` and `-`.
    signs: bool,
    /// `(The first 200 of 340 lines.)`, where not all were quoted.
    note: Range<usize>,
}

impl Lines {
    /// The lines `text` begins with, up to what is written after them.
    fn leading(text: &str) -> Option<Self> {
        let place = text.strip_prefix("About ")?;
        let heading = place.find('\n')?;
        let start = "About ".len();
        let (reference, comparison) = place[..heading].strip_suffix(':')?.rsplit_once(", in ")?;
        let old = reference.strip_suffix(" (old)");
        let (path, lines) = old.unwrap_or(reference).rsplit_once(':')?;
        let (first, last) = lines.split_once('-').unwrap_or((lines, lines));
        let number =
            |digits: &str| !digits.is_empty() && digits.bytes().all(|digit| digit.is_ascii_digit());
        if path.is_empty() || comparison.is_empty() || !number(first) || !number(last) {
            return None;
        }

        let fenced = start + heading + 1;
        let opening = text[fenced..].strip_prefix('\n')?;
        let ticks = opening.bytes().take_while(|byte| *byte == b'`').count();
        let language = &opening[ticks..ticks + opening[ticks..].find('\n')?];
        if ticks < 3 || !language.chars().all(char::is_alphanumeric) {
            return None;
        }
        let code = fenced + 1 + ticks + language.len() + 1;
        let fence = &opening[..ticks];
        let mut at = code;
        let mut end = loop {
            let line = text[at..].split('\n').next().unwrap_or_default();
            if line == fence {
                break at + line.len();
            }
            at += line.len() + 1;
            if at > text.len() {
                return None;
            }
        };
        let code = code..at;

        let mut note = end..end;
        if let Some(after) = text[end..].strip_prefix("\n(The first ") {
            let line = after.split('\n').next().unwrap_or_default();
            if line.ends_with(" lines.)") {
                note = end + 1..end + "\n(The first ".len() + line.len();
                end = note.end;
            }
        }
        // The line break that ends it, and the blank line under it.
        end += text[end..]
            .bytes()
            .take(2)
            .take_while(|byte| *byte == b'\n')
            .count();

        let path = start..start + path.len();
        let lines = path.end + 1..path.end + 1 + lines.len();
        let comparison = start + heading - 1 - comparison.len()..start + heading - 1;
        Some(Self {
            raw: text[..end].into(),
            path,
            lines,
            old: old.is_some(),
            comparison,
            code,
            signs: language == "diff",
            note,
        })
    }

    /// The file the lines are in.
    pub fn path(&self) -> &str {
        &self.raw[self.path.clone()]
    }

    /// Which lines they are, and of what: `lines 5–10, unstaged`.
    pub fn place(&self) -> String {
        let lines = &self.raw[self.lines.clone()];
        let old = if self.old { "old " } else { "" };
        let lines = match lines.split_once('-') {
            Some((first, last)) => format!("{old}lines {first}–{last}"),
            None => format!("{old}line {lines}"),
        };
        let comparison = &self.raw[self.comparison.clone()];
        let comparison = comparison
            .strip_prefix("the ")
            .and_then(|kind| kind.strip_suffix(" changes"))
            .or_else(|| comparison.strip_prefix("this branch "))
            .unwrap_or(comparison);
        format!("{lines}, {comparison}")
    }

    fn name(&self) -> String {
        format!("{}, {}", self.path(), self.place())
    }

    /// The quoted lines, without a line break after the last.
    pub fn code(&self) -> &str {
        let code = &self.raw[self.code.clone()];
        code.strip_suffix('\n').unwrap_or(code)
    }

    /// Whether the lines carry their `+` and `-`.
    pub fn signs(&self) -> bool {
        self.signs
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
        at += quote.raw().len();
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
    /// The text of the quote that is unfolded. It is that quote's own,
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

    /// The whole message, and where in it the words are.
    fn joined(&self) -> (String, usize) {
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
            text.push_str(quote.raw());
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

    /// Quotes more, after the others. Answers whether `text` held any;
    /// anything else in it is left to the caller.
    pub fn quote(&mut self, text: &str) -> bool {
        let (quotes, read) = split(text);
        let quoted = read == text.len() && !quotes.is_empty();
        if quoted {
            self.quotes.extend(quotes);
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

    /// The issues of `repository` the message is about, and which quote holds
    /// them.
    pub fn issues_of(&self, repository: &str) -> Option<(usize, &Attached)> {
        self.quotes.iter().enumerate().find_map(|(index, quote)| {
            let attached = quote.issues()?;
            attached
                .repository
                .eq_ignore_ascii_case(repository)
                .then_some((index, attached))
        })
    }

    /// Makes `attached` the issues of its repository the message is about, in
    /// place of the ones chosen before. Answers whether that changed any.
    pub fn attach_issues(&mut self, attached: &Attached) -> bool {
        let before = self.issues_of(&attached.repository);
        if attached.issues.is_empty() || before.is_some_and(|(_, before)| before == attached) {
            return false;
        }
        let before = before.map(|(index, _)| index);
        let quote = Quote::Issues(Issues {
            raw: attached.render().into(),
            attached: Arc::new(attached.clone()),
        });
        match before {
            Some(index) => {
                // Unfolded, it shows the new list.
                if self.open_quote().is_some_and(|(open, _)| open == index) {
                    self.open = Some(Arc::clone(quote.raw()));
                }
                self.quotes[index] = quote;
            }
            None => self.quotes.push(quote),
        }
        true
    }

    /// Shows what the quote at `index` holds, or folds it again.
    pub fn toggle_quote(&mut self, index: usize) {
        let open = self.open_quote().is_some_and(|(open, _)| open == index);
        self.open = self
            .quotes
            .get(index)
            .filter(|_| !open)
            .map(|quote| Arc::clone(quote.raw()));
    }

    pub fn open_quote(&self) -> Option<(usize, &Quote)> {
        let open = self.open.as_ref()?;
        self.quotes
            .iter()
            .enumerate()
            .find(|(_, quote)| Arc::ptr_eq(quote.raw(), open))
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
                read = at + quote.raw().len();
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
/// keeps apart.
fn cut(content: &mut Content<cosmic::Renderer>, range: Range<usize>) {
    let whole = excerpt(content);
    let selection = content.selection_span();
    attachment_draft::move_to(
        content,
        Cursor {
            position: whole.position(range.end),
            selection: Some(whole.position(range.start)),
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

    fn issues(numbers: &[u64]) -> Attached {
        let issue = |number: &u64| attached_issues::Issue {
            number: *number,
            url: format!("https://github.com/octo-org/atlas/issues/{number}"),
            title: format!("About {number}:"),
        };
        Attached {
            repository: "octo-org/atlas".into(),
            issues: numbers.iter().map(issue).collect(),
        }
    }

    fn lines(quote: &Quote) -> &Lines {
        match quote {
            Quote::Lines(lines) => lines,
            Quote::Issues(issues) => panic!("{issues:?}"),
        }
    }

    fn composer(text: &str) -> Composer {
        Content::with_text(text).into()
    }

    #[test]
    fn a_quote_says_where_its_lines_are() {
        let text = format!("{ONE}{TWO}Why?");
        let (quotes, words) = parts(&text);
        assert_eq!(words, "Why?");
        let (first, second) = (lines(&quotes[0]), lines(&quotes[1]));
        assert_eq!(first.path(), "src/retry.rs");
        assert_eq!(first.place(), "lines 5–10, unstaged");
        assert_eq!(first.code(), "+a\n-b");
        assert!(first.signs());
        assert_eq!(first.note(), None);
        assert_eq!(second.path(), "a, in b.rs");
        assert_eq!(second.place(), "old line 7, commit 12ab");
        assert_eq!(second.code(), "```");
        assert_eq!(second.note(), Some("The first 1 of 3 lines."));
        assert_eq!(quotes[1].name(), "a, in b.rs, old line 7, commit 12ab");
    }

    #[test]
    fn issues_fold_to_one_quote_beside_lines() {
        let chosen = issues(&[812, 840]);
        let text = format!("{}{ONE}Fix them", chosen.render());
        let composer = composer(&text);
        assert_eq!(composer.quotes()[0].name(), "2 issues");
        assert_eq!(composer.quotes()[0].issues(), Some(&chosen));
        assert_eq!(composer.quotes()[1].issues(), None);
        assert_eq!(composer.words(), "Fix them");
        assert_eq!(composer.text(), text);
        let one = parts(&issues(&[812]).render()).0;
        assert_eq!(one[0].name(), "#812 About 812:");
        // A skill keeps its place at the head of the message.
        let skill = format!("/fix-issues\n\n{}", chosen.render());
        assert_eq!(Composer::from(Content::with_text(&skill)).text(), skill);
        assert_eq!(parts(&skill).1, "/fix-issues");
    }

    #[test]
    fn choosing_issues_again_replaces_the_ones_chosen_before() {
        let mut composer = composer(&format!("{ONE}Fix them"));
        assert!(!composer.attach_issues(&issues(&[])));
        assert!(composer.attach_issues(&issues(&[812, 840])));
        assert!(composer.quote(TWO));
        composer.toggle_quote(1);
        assert!(composer.attach_issues(&issues(&[840])));
        assert!(!composer.attach_issues(&issues(&[840])));
        assert_eq!(composer.quotes().len(), 3);
        assert_eq!(composer.open_quote().unwrap().0, 1);
        assert_eq!(
            composer.issues_of("Octo-Org/atlas"),
            Some((1, &issues(&[840])))
        );
        let mut others = issues(&[1]);
        others.repository = "github.example.com/octo-org/atlas".into();
        others.issues[0].url = attached_issues::address(&others.repository, 1);
        assert!(composer.attach_issues(&others));
        assert_eq!(composer.quotes().len(), 4);
        let name = "github.example.com/octo-org/atlas#1 About 1:";
        assert_eq!(composer.quotes()[3].name(), name);
        let text = composer.text();
        assert_eq!(Composer::from(Content::with_text(&text)).text(), text);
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
        assert_eq!(
            lines(composer.open_quote().unwrap().1).path(),
            "src/retry.rs"
        );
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
}
