//! What a change does in a few words, taken from what someone wrote about it.

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

/// How much of a description is read. One that says nothing by then has no
/// opening sentence.
const SOURCE_BYTES: usize = 16 * 1024;
/// The most kept, in characters: whole sentences, or a first one longer than
/// this cut at a word.
const OPENING_CHARS: usize = 240;

/// What `markdown` opens by saying about the change it describes, as plain
/// text: the first sentence that says something and those after it in its
/// paragraph, as far as there is room. It describes a pull request, work that
/// was filed or a commit.
///
/// Descriptions open with things that are not one: a heading, a label such as
/// a bold "Summary:", an HTML comment left by a template, a picture, a line
/// that only links the work to an issue. Those are passed over, with code
/// blocks, tables, quotes, checklists and a commit message's trailers.
pub fn opening(markdown: &str) -> Option<String> {
    let source = &markdown[..markdown.floor_char_boundary(SOURCE_BYTES)];
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_FOOTNOTES;
    // How many of the elements around the text are passed over.
    let mut skipped = 0_usize;
    // Whether each list item around the text is a checklist's, innermost last.
    let mut checklist = Vec::new();
    let mut block = Block::default();
    for event in Parser::new_ext(source, options) {
        match event {
            Event::Start(tag) if passed_over(&tag) => skipped += 1,
            Event::End(tag) if closes_passed_over(&tag) => skipped = skipped.saturating_sub(1),
            Event::Start(Tag::Item) => checklist.push(false),
            Event::TaskListMarker(_) => {
                if let Some(item) = checklist.last_mut()
                    && !std::mem::replace(item, true)
                {
                    skipped += 1;
                }
            }
            // A tight list's items hold their text without a paragraph, and
            // a nested list ends the text of the item it is in.
            Event::Start(Tag::Paragraph | Tag::List(_)) | Event::End(TagEnd::Paragraph) => {
                if let Some(said) = std::mem::take(&mut block).says() {
                    return Some(said);
                }
            }
            Event::End(TagEnd::Item) => {
                if let Some(said) = std::mem::take(&mut block).says() {
                    return Some(said);
                }
                if checklist.pop() == Some(true) {
                    skipped = skipped.saturating_sub(1);
                }
            }
            _ if skipped > 0 => {}
            Event::Start(Tag::Strong) => block.strong_starts(),
            Event::End(TagEnd::Strong) => block.strong_ends(),
            Event::Text(text) | Event::Code(text) => block.push(&text),
            Event::SoftBreak | Event::HardBreak => block.text.push('\n'),
            _ => {}
        }
    }
    block.says()
}

fn passed_over(tag: &Tag<'_>) -> bool {
    matches!(
        tag,
        Tag::Heading { .. }
            | Tag::BlockQuote(_)
            | Tag::CodeBlock(_)
            | Tag::HtmlBlock
            | Tag::Table(_)
            | Tag::Image { .. }
            | Tag::Strikethrough
            | Tag::FootnoteDefinition(_)
    )
}

fn closes_passed_over(tag: &TagEnd) -> bool {
    matches!(
        tag,
        TagEnd::Heading(_)
            | TagEnd::BlockQuote(_)
            | TagEnd::CodeBlock
            | TagEnd::HtmlBlock
            | TagEnd::Table
            | TagEnd::Image
            | TagEnd::Strikethrough
            | TagEnd::FootnoteDefinition
    )
}

/// The text of one paragraph or list item, its line breaks kept.
#[derive(Default)]
struct Block {
    text: String,
    /// Where bold text the block opens with ends, once it has.
    opening: Option<usize>,
    opens_bold: bool,
}

impl Block {
    fn push(&mut self, text: &str) {
        self.text.extend(
            text.chars()
                .map(|character| if character == '\t' { ' ' } else { character })
                .filter(|character| !character.is_control()),
        );
    }

    fn strong_starts(&mut self) {
        self.opens_bold = self.text.trim().is_empty();
    }

    fn strong_ends(&mut self) {
        if std::mem::take(&mut self.opens_bold) {
            self.opening = Some(self.text.len());
        }
    }

    /// Its first sentence that says something, and what follows from it.
    fn says(self) -> Option<String> {
        let (opening, after) = self.text.split_at(self.opening.unwrap_or(0));
        let text = if labels(opening, after) {
            after.trim_start_matches(|character: char| {
                character.is_whitespace() || matches!(character, ':' | '-' | '–' | '—')
            })
        } else {
            self.text.trim_start()
        };
        if trailers(text) {
            return None;
        }
        // A line that only links the work ends there, with or without a full
        // stop, though Markdown joins it to the next one.
        let mut lines = text.lines().peekable();
        while lines.next_if(|line| only_links(line)).is_some() {}
        let text = lines.collect::<Vec<_>>().join(" ");
        let mut rest = text.trim();
        let mut kept = String::new();
        // What is kept has this many characters, or would have uncut.
        let mut length = 0;
        while !rest.is_empty() {
            let (sentence, after) = split_sentence(rest);
            // A script written without spaces has none between sentences.
            let apart = rest.starts_with(char::is_whitespace);
            rest = after;
            if !says_something(sentence.trim()) {
                if kept.is_empty() {
                    continue;
                }
                break;
            }
            let adds = length_on_a_line(sentence) + usize::from(apart && !kept.is_empty());
            if kept.is_empty() {
                kept = bounded(sentence);
            } else if length + adds > OPENING_CHARS {
                break;
            } else {
                if apart {
                    kept.push(' ');
                }
                kept.push_str(&bounded(sentence));
            }
            length += adds;
        }
        (!kept.is_empty()).then_some(kept)
    }
}

/// Whether the bold text a block opens with is a label for `after`, the rest
/// of the block, such as "**Summary:** Adds…", "**Why.** The…" or a line of
/// its own that stands for a heading, rather than part of its sentence.
fn labels(opening: &str, after: &str) -> bool {
    let (opening, after) = (opening.trim(), after.trim_start());
    if opening.is_empty() {
        return false;
    }
    opening.ends_with(':')
        || after.starts_with(':')
        || (after.is_empty() && !opening.ends_with(['.', '!', '?']))
        || (opening.ends_with('.') && opening.split_whitespace().count() <= 3)
}

/// Whether this is the block of trailers a commit message ends with, such as
/// `Reviewed-by: Someone <someone@example.com>`.
fn trailers(text: &str) -> bool {
    text.split_whitespace().next().is_some_and(|word| {
        word.strip_suffix(':').is_some_and(|token| {
            let token = token.to_ascii_lowercase();
            token.ends_with("-by") || token == "change-id"
        })
    })
}

/// Splits `text` after its first sentence. Text without an end is one.
fn split_sentence(text: &str) -> (&str, &str) {
    for (at, end) in text.char_indices() {
        let after = at + end.len_utf8();
        let after = match end {
            '。' | '！' | '？' => after,
            '.' if abbreviated(&text[..at]) => continue,
            '.' | '!' | '?' => {
                let closed = text[after..].trim_start_matches([')', ']', '"', '\'', '”', '’']);
                if closed.chars().next().is_some_and(|c| !c.is_whitespace()) {
                    continue;
                }
                text.len() - closed.len()
            }
            _ => continue,
        };
        return text.split_at(after);
    }
    (text, "")
}

/// Whether a full stop after `before` belongs to its last word, as in "e.g."
/// and "vs.", rather than ending a sentence.
fn abbreviated(before: &str) -> bool {
    let word = before
        .rsplit(char::is_whitespace)
        .next()
        .unwrap_or_default()
        .trim_start_matches(['(', '[', '"', '\'']);
    let initials = word.contains('.')
        && word
            .split('.')
            .all(|letter| letter.chars().count() == 1 && letter.contains(char::is_alphabetic));
    initials
        || ["vs", "cf", "approx", "incl"]
            .iter()
            .any(|known| word.eq_ignore_ascii_case(known))
}

/// Whether `sentence` stands on its own: not what introduces a list, a word
/// or two left where a template asked for more, or a link to other work.
fn says_something(sentence: &str) -> bool {
    let words = sentence
        .split_whitespace()
        .filter(|word| word.contains(char::is_alphabetic) || word.starts_with('#'))
        .count();
    // A script written without spaces says it in one word.
    let spaceless = sentence.chars().any(|c| c.is_alphabetic() && !c.is_ascii());
    !sentence.ends_with(':') && (words > 1 || (words == 1 && spaceless)) && !only_links(sentence)
}

/// Whether `text` only links the change to an issue or another change, such
/// as "Fixes #12", "Part of owner/repo#3.", "Closes ABC-12" or "Step 1 of #8
/// (follow-up to #7)". One that reverts another change says so.
fn only_links(text: &str) -> bool {
    /// Words that relate one change to another and say nothing of either.
    const RELATIONS: &[&str] = &[
        "a",
        "after",
        "also",
        "and",
        "as",
        "before",
        "by",
        "close",
        "closed",
        "closes",
        "completes",
        "depends",
        "fix",
        "fixed",
        "fixes",
        "follow",
        "follow-up",
        "follows",
        "followup",
        "for",
        "from",
        "in",
        "issue",
        "issues",
        "milestone",
        "of",
        "on",
        "part",
        "pr",
        "prs",
        "pull",
        "ref",
        "references",
        "refs",
        "related",
        "relates",
        "request",
        "requires",
        "resolve",
        "resolved",
        "resolves",
        "see",
        "stacked",
        "step",
        "the",
        "to",
        "towards",
        "up",
        "with",
    ];
    let mut linked = false;
    let mut ticketed = false;
    let mut others = 0;
    for word in text.split_whitespace() {
        let word = word.trim_matches(|c: char| !c.is_alphanumeric() && c != '#');
        let reference = word.starts_with("https://")
            || word.starts_with("http://")
            || word
                .rsplit_once('#')
                .is_some_and(|(_, number)| number.starts_with(|c: char| c.is_ascii_digit()));
        if reference {
            linked = true;
        } else if ticket(word) {
            ticketed = true;
        } else if matches!(word.to_ascii_lowercase().as_str(), "revert" | "reverts") {
            return false;
        } else if word.contains(char::is_alphabetic)
            && !RELATIONS.contains(&word.to_ascii_lowercase().as_str())
        {
            others += 1;
        }
    }
    // "UTF-8" is written as a ticket is, so any word beside one counts.
    (linked && others < 2) || (ticketed && others == 0)
}

/// Whether `word` is written as an issue tracker's identifier, such as
/// "ABC-12".
fn ticket(word: &str) -> bool {
    word.split_once('-').is_some_and(|(team, number)| {
        team.len() > 1
            && team.starts_with(|c: char| c.is_ascii_uppercase())
            && team
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            && !number.is_empty()
            && number.chars().all(|c| c.is_ascii_digit())
    })
}

/// How many characters `sentence` has on one line.
fn length_on_a_line(sentence: &str) -> usize {
    let words = sentence.split_whitespace();
    let count = words.clone().count();
    words.map(|word| word.chars().count()).sum::<usize>() + count.saturating_sub(1)
}

/// `sentence` on one line, cut at a word when it is too long to keep.
fn bounded(sentence: &str) -> String {
    let mut kept = String::new();
    let mut length = 0;
    for word in sentence.split_whitespace() {
        let word_length = word.chars().count();
        if length + word_length + usize::from(length > 0) > OPENING_CHARS {
            if kept.is_empty() {
                kept.extend(word.chars().take(OPENING_CHARS));
            }
            kept.push('…');
            break;
        }
        if length > 0 {
            kept.push(' ');
            length += 1;
        }
        kept.push_str(word);
        length += word_length;
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(markdown: &str) -> String {
        opening(markdown).unwrap_or_default()
    }

    #[test]
    fn a_description_is_summed_up_by_what_it_opens_with() {
        for (markdown, opening) in [
            (
                "Keeps the login form open after a failed attempt. It used to close.\n\nMore of it.",
                "Keeps the login form open after a failed attempt. It used to close.",
            ),
            (
                "It used to close. The form stays open now. These are the cases: a slow network.",
                "It used to close. The form stays open now. These are the cases: a slow network.",
            ),
            (
                "The form stays open. It also does so for:\n\n- a slow network",
                "The form stays open.",
            ),
            (
                "The form stays open. Fixes #12. It used to close.",
                "The form stays open.",
            ),
            (
                "A sentence wrapped by hand\nat seventy-two columns, as commit\nmessages are.\n\nMore.",
                "A sentence wrapped by hand at seventy-two columns, as commit messages are.",
            ),
            (
                "Reads `config.toml` from [the docs](https://example.com/a.b), **not** twice! Then",
                "Reads config.toml from the docs, not twice!",
            ),
            (
                "Compares A vs. B, e.g. their sizes (i.e. bytes). Next.",
                "Compares A vs. B, e.g. their sizes (i.e. bytes).",
            ),
            (
                "It says \"done.\" Then it stops.",
                "It says \"done.\" Then it stops.",
            ),
            ("Bumps the client to 1.2. Next.", "Bumps the client to 1.2."),
            ("Keeps\ttabs apart.", "Keeps tabs apart."),
            (
                "Bumps v0.2.19 to v0.3 everywhere",
                "Bumps v0.2.19 to v0.3 everywhere",
            ),
            (
                "ログイン画面を閉じない。次の文。",
                "ログイン画面を閉じない。次の文。",
            ),
        ] {
            assert_eq!(said(markdown), opening, "{markdown}");
        }
    }

    #[test]
    fn what_descriptions_open_with_before_saying_anything_is_passed_over() {
        for markdown in [
            "## Summary\n\nKeeps the form open.",
            "**Summary**\n\nKeeps the form open.",
            "**Summary:** Keeps the form open.",
            "**What changed**: Keeps the form open.",
            "**Task.** Keeps the form open.",
            "<!-- Describe your change -->\n\nKeeps the form open.",
            "![before](https://example.com/a.webp)\n\nKeeps the form open.",
            "<img src=\"a.webp\">\n\nKeeps the form open.",
            "| Before | After |\n| --- | --- |\n| this | that |\n\nKeeps the form open.",
            "```sh\nmake check\n```\n\nKeeps the form open.",
            "> A quote from the issue.\n\nKeeps the form open.",
            "- [ ] Tests pass\n- [x] Docs are written\n  - for real\n\nKeeps the form open.",
            "Summary\n\nKeeps the form open.",
            "This change:\n\n- Keeps the form open.\n- Says why.",
            "## Changes\n- Keeps the form open.\n- Says why.",
            "1. Keeps the form open.\n   - Nested.",
        ] {
            assert_eq!(said(markdown), "Keeps the form open.", "{markdown}");
        }
    }

    #[test]
    fn links_to_other_work_are_passed_over_unless_they_say_more() {
        for markdown in [
            "Fixes #12\n\nKeeps the form open.",
            "Fixes #12.\nCloses owner/repo#13\nKeeps the form open.",
            "Part of #8 (Milestone 1, PR 1 of 3). Keeps the form open.",
            "Fixes #7 (follow-up to #5, part of #3).\n\nKeeps the form open.",
            "Step 1 of [#8](https://example.com/8).\n\nKeeps the form open.",
            "See https://example.com/issues/8\n\nKeeps the form open.",
            "Fixes ABC-12.\n\nKeeps the form open.",
        ] {
            assert_eq!(said(markdown), "Keeps the form open.", "{markdown}");
        }
        assert_eq!(
            said("Part of #8: the form also stays open on a slow network. More."),
            "Part of #8: the form also stays open on a slow network."
        );
        assert_eq!(
            said("Reverts #8, which lost drafts."),
            "Reverts #8, which lost drafts."
        );
        for whole in ["Reverts #8.", "Fixes UTF-8 names."] {
            assert_eq!(said(whole), whole);
        }
    }

    #[test]
    fn text_that_says_nothing_has_no_opening() {
        for markdown in [
            "",
            "   \n\n",
            "Fixes #12",
            "WIP",
            "## Only a heading",
            "**Only a bold line**",
            "- [ ] Only a checklist",
            "Reviewed-by: Someone <someone@example.com>\nSigned-off-by: Someone Else <else@example.com>",
            "Change-Id: I0123456789",
            "\u{1b}[31m",
        ] {
            assert_eq!(opening(markdown), None, "{markdown}");
        }
    }

    #[test]
    fn a_bold_opening_that_is_the_sentence_is_kept() {
        assert_eq!(
            said("**The form stays open after a failed attempt.** It used to close."),
            "The form stays open after a failed attempt. It used to close."
        );
        assert_eq!(said("**Never** closes the form."), "Never closes the form.");
    }

    #[test]
    fn a_long_sentence_is_cut_at_a_word_and_a_long_description_read_only_so_far() {
        let long = opening(&"word ".repeat(200)).unwrap();
        assert!(long.chars().count() <= OPENING_CHARS + 1, "{long}");
        assert!(long.ends_with("word…"), "{long}");
        // Only whole sentences follow, and none follows one that was cut.
        let first = format!("{}ends.", "word ".repeat(40));
        assert_eq!(
            said(&format!("{first} It goes {}on.", "on and ".repeat(9))),
            first
        );
        assert!(said(&format!("{}ends. It goes on.", "word ".repeat(50))).ends_with("word…"));
        let unbroken = opening(&format!("{} is long", "é".repeat(400))).unwrap();
        assert_eq!(unbroken.chars().count(), OPENING_CHARS + 1);

        let buried = format!(
            "<!-- {} -->\n\nKeeps the form open.",
            "é".repeat(SOURCE_BYTES)
        );
        assert_eq!(opening(&buried), None);
    }
}
