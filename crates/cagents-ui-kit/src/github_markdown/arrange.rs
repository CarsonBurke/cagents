//! Tells a document's sections apart, so that a long one can be read by its
//! first words: how it opens, then each heading with the first sentence under
//! it.

use super::{
    Document, Outline, Section, Table,
    read::{Read, plain},
};
use cosmic::widget::markdown::{Bullet, Item, Text};
use std::collections::HashMap;
use unicode_segmentation::UnicodeSegmentation;

/// How many characters of a first sentence are kept, more than fit on a line.
const LONGEST_LINE: usize = 240;

/// How many characters a section may have and never be folded, a few lines of
/// them, and how many a paragraph takes at least, about a line.
const SHORT: usize = 240;
const SHORTEST_PARAGRAPH: usize = 60;

/// Headings that only announce what any description says: what it changes,
/// which a reviewer reads first, so their sections start open.
const ANNOUNCEMENTS: [&str; 13] = [
    "change",
    "changes",
    "description",
    "goal",
    "intent",
    "overview",
    "purpose",
    "summary",
    "tl;dr",
    "tldr",
    "what",
    "what changed",
    "what changes",
];

pub(super) fn arrange(read: Read) -> Document {
    let mut opening = Vec::new();
    let mut sections: Vec<(String, Vec<Item>)> = Vec::new();
    for item in read.items {
        let above = sections.last_mut().map_or(&mut opening, |(_, items)| items);
        let Item::Heading(_, text) = item else {
            above.push(item);
            continue;
        };
        // A rule that sets the next section off has nothing to do here.
        while let Some(Item::Rule) = above.last() {
            above.pop();
        }
        sections.push((on_one_line(&plain(&text)), Vec::new()));
    }

    // What stands above the first heading may only say which issue it is for.
    let mut label = None;
    if !opening.iter().any(says_something)
        && let Some((index, last)) = sections
            .iter()
            .enumerate()
            .find_map(|(index, (_, items))| Some((index, opening_end(items)?)))
    {
        let (_, items) = &mut sections[index];
        opening.extend(items.drain(..=last));
        // Over what is left of its section, the heading stays.
        if items.is_empty() {
            let (heading, _) = sections.remove(index);
            label = Some(heading).filter(|heading| !announces_the_change(heading));
        }
    }

    let mut items = opening;
    let opening = 0..items.len();
    let sections = sections
        .into_iter()
        .map(|(label, under)| {
            let line = first_line(&under).unwrap_or_default();
            let whole = is_short(&under);
            let pictured = under.iter().any(|item| is_pictured(item, &read.tables));
            let main = announces_the_change(&label);
            let start = items.len();
            items.extend(under);
            Section {
                label,
                line,
                whole,
                pictured,
                main,
                items: start..items.len(),
            }
        })
        .collect();
    Document {
        items,
        outline: Outline {
            label,
            opening,
            sections,
            tables: read.tables,
            leaves_out: read.leaves_out,
        },
        pictures: read.pictures,
    }
}

fn announces_the_change(heading: &str) -> bool {
    ANNOUNCEMENTS.contains(&heading.to_lowercase().as_str())
}

/// The last of `items` that a text opens with: the first that says something,
/// and what that announces, as "It does three things:" does.
fn opening_end(items: &[Item]) -> Option<usize> {
    let first = items.iter().position(says_something)?;
    let announces = matches!(
        &items[first],
        Item::Paragraph(text) if plain(text).trim_end().ends_with(':')
    );
    Some(if announces && first + 1 < items.len() {
        first + 1
    } else {
        first
    })
}

/// Whether `item` is words of its own, not only a pointer to something else,
/// such as "Fixes #12" or a link to a preview.
fn says_something(item: &Item) -> bool {
    match item {
        Item::Paragraph(text) => {
            let (mut links, mut words) = (0, 0);
            for run in text.runs() {
                if run.link.is_some() {
                    links += 1;
                } else {
                    words += run.text.unicode_words().count();
                }
            }
            words > 3 * links
        }
        Item::List { bullets, .. } => bullets
            .iter()
            .any(|bullet| items(bullet).iter().any(says_something)),
        Item::Quote(items) => items.iter().any(says_something),
        Item::Heading(..)
        | Item::CodeBlock { .. }
        | Item::Image { .. }
        | Item::Rule
        | Item::Table { .. } => false,
    }
}

/// Whether `item` holds a picture that is shown.
pub(super) fn is_pictured(item: &Item, tables: &HashMap<usize, Table>) -> bool {
    match item {
        Item::Image { .. } => true,
        Item::List { bullets, .. } => bullets
            .iter()
            .any(|bullet| items(bullet).iter().any(|item| is_pictured(item, tables))),
        Item::Quote(items) => items.iter().any(|item| is_pictured(item, tables)),
        Item::Table { columns, .. } => tables
            .get(&(columns.as_ptr() as usize))
            .is_some_and(|table| table.pictured),
        Item::Heading(..) | Item::Paragraph(_) | Item::CodeBlock { .. } | Item::Rule => false,
    }
}

/// Whether `items` are words that take no more than a few lines, so that
/// folding them saves less room than opening them costs.
fn is_short(items: &[Item]) -> bool {
    length(items).is_some_and(|length| length <= SHORT)
}

/// How long the paragraphs and lists of `items` are, or nothing where there
/// is something else among them.
fn length(all: &[Item]) -> Option<usize> {
    all.iter()
        .map(|item| match item {
            Item::Paragraph(text) => {
                Some(plain(text).graphemes(true).count().max(SHORTEST_PARAGRAPH))
            }
            Item::List { bullets, .. } => bullets.iter().map(|bullet| length(items(bullet))).sum(),
            _ => None,
        })
        .sum()
}

/// The first line `all` say, for the section they are folded into.
fn first_line(all: &[Item]) -> Option<String> {
    let line = all.iter().enumerate().find_map(|(index, item)| {
        let line = match item {
            Item::Heading(_, text) | Item::Paragraph(text) => {
                let mut line = first_sentence(text);
                // "It does three things:" says nothing without the first.
                if line.ends_with(':')
                    && let Some(list @ Item::List { .. }) = all.get(index + 1)
                    && let Some(first) = first_line(std::slice::from_ref(list))
                {
                    line.push(' ');
                    line.push_str(&first);
                }
                line
            }
            Item::Image { alt, .. } => plain(alt),
            Item::CodeBlock { code, .. } => code
                .lines()
                .find(|line| !line.trim().is_empty())
                .unwrap_or_default()
                .to_owned(),
            Item::List { bullets, .. } => bullets
                .iter()
                .find_map(|bullet| first_line(items(bullet)))?,
            Item::Quote(items) => first_line(items)?,
            Item::Table { columns, rows } => {
                let header = cells(columns.iter().map(|column| &column.header));
                if header.is_empty() {
                    cells(rows.first()?.cells.iter())
                } else {
                    header
                }
            }
            Item::Rule => return None,
        };
        Some(line).filter(|line| !line.trim().is_empty())
    })?;
    Some(on_one_line(&line))
}

/// What a table's row says, each of its cells apart.
fn cells<'a>(cells: impl Iterator<Item = &'a Vec<Item>>) -> String {
    cells
        .filter_map(|cell| first_line(cell))
        .collect::<Vec<_>>()
        .join(" · ")
}

fn items(bullet: &Bullet) -> &[Item] {
    let (Bullet::Point { items } | Bullet::Task { items, .. }) = bullet;
    items
}

/// `text` up to the end of its first sentence.
fn first_sentence(text: &Text) -> String {
    let mut said = String::new();
    // The same bytes, without what doesn't end a sentence where it stands.
    let mut read = String::new();
    for run in text.runs() {
        said.push_str(&run.text);
        if run.code || run.link.is_some() {
            read.extend(run.text.chars().map(|character| {
                if character.is_ascii_punctuation() {
                    '_'
                } else {
                    character
                }
            }));
        } else {
            read.push_str(&run.text);
        }
    }
    let end = read
        .split_sentence_bound_indices()
        .map(|(at, sentence)| at + sentence.len())
        .find(|&end| ends_sentence(&read[..end]))
        .unwrap_or(read.len());
    said.truncate(end);
    said
}

/// Whether `text`, up to where a sentence may end, does end there.
fn ends_sentence(text: &str) -> bool {
    let sentence = text.trim_end();
    let Some(last) = sentence.chars().next_back() else {
        return false;
    };
    // Only scripts that set no space between sentences leave it out, so
    // `a != b` and `path?query` go on.
    if last.is_ascii() && sentence.len() == text.len() {
        return false;
    }
    let word = sentence
        .rsplit(|character: char| character.is_whitespace() || character == '(')
        .next()
        .unwrap_or_default();
    !["e.g.", "i.e.", "vs.", "cf."]
        .iter()
        .any(|short| word.eq_ignore_ascii_case(short))
}

/// `text` with each run of white space one space, and no longer than a line
/// can show.
fn on_one_line(text: &str) -> String {
    let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match words.grapheme_indices(true).nth(LONGEST_LINE) {
        Some((end, _)) => words[..end].to_owned(),
        None => words,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github_markdown::{Pictures, read::read, tests::repository};
    use cosmic::iced::widget::image::Handle;

    fn document(source: &str) -> Document {
        arrange(read(source, Some(&repository()), &Pictures::new()))
    }

    /// Every section as `label | line`.
    fn lines(source: &str) -> Vec<String> {
        document(source)
            .outline
            .sections
            .iter()
            .map(|section| format!("{} | {}", section.label, section.line))
            .collect()
    }

    fn opening(source: &str) -> String {
        let document = document(source);
        document.items[document.outline.opening.clone()]
            .iter()
            .map(|item| first_line(std::slice::from_ref(item)).unwrap_or_default())
            .collect::<Vec<_>>()
            .join(" / ")
    }

    #[test]
    fn a_section_is_known_to_hold_a_picture_wherever_it_is() {
        let address = "https://example.com/a.png";
        let shown = Pictures::from([(address.to_owned(), Handle::from_rgba(1, 1, vec![0; 4]))]);
        for (under, pictured) in [
            (format!("![]({address})"), true),
            (
                format!("| Before |\n| --- |\n| <img src=\"{address}\"> |"),
                true,
            ),
            (format!("- One\n  > ![]({address})"), true),
            ("![](https://example.com/b.png)".to_owned(), false),
        ] {
            let source = format!("Opens it.\n\n## Screenshots\n\n{under}");
            let document = arrange(read(&source, None, &shown));
            assert_eq!(document.outline.sections[0].pictured, pictured, "{under}");
        }
    }

    #[test]
    fn a_description_opens_with_its_first_paragraph_and_folds_every_section() {
        let source = "\
Fixes #12.

## Summary

The list keeps its place. It used to jump.

It also keeps the keyboard.

## Testing
- Ran it. Twice.
- Looked at it.

### New tests

One for each. They're quick.
";
        assert_eq!(opening(source), "Fixes #12. / The list keeps its place.");
        assert_eq!(
            lines(source),
            [
                "Summary | It also keeps the keyboard.",
                "Testing | Ran it.",
                "New tests | One for each."
            ]
        );
    }

    #[test]
    fn an_opening_that_announces_what_follows_holds_it() {
        assert_eq!(
            opening("## Summary\n\nIt does two things:\n\n- reads less\n- waits\n\nMore of it."),
            "It does two things: / reads less"
        );
        assert_eq!(
            opening("## Summary\n\nIt is faster:\n\n| Before | After |\n| --- | --- |"),
            "It is faster: / Before · After"
        );
        assert_eq!(
            opening("## Summary\n\nIt ends with this one:"),
            "It ends with this one:"
        );
    }

    #[test]
    fn a_first_heading_goes_only_when_it_just_announces_the_description() {
        for (heading, label) in [
            ("Summary", None),
            ("TL;DR", None),
            ("**Intent**", None),
            ("Root cause", Some("Root cause")),
        ] {
            let document = document(&format!(
                "## {heading}\n\nThe lock was held while reading.\n\n## Fix\n\nRead first."
            ));
            assert_eq!(document.outline.label.as_deref(), label, "{heading}");
            assert_eq!(document.outline.sections.len(), 1, "{heading}");
        }
        // Over what is left of its section, the heading is still there.
        let long = document("## Root cause\n\nThe lock was held.\n\nIt was held for long.");
        assert_eq!(long.outline.label, None);
        assert_eq!(long.outline.sections[0].label, "Root cause");
    }

    #[test]
    fn a_section_that_only_points_elsewhere_is_not_the_opening() {
        let source = "\
## Preview

[Open it](https://preview.example.com)

## Numbers

| Before | After |
| --- | --- |
| 40 ms | 3 ms |

## Intent

Reading a description takes seconds.
";
        assert_eq!(opening(source), "Reading a description takes seconds.");
        assert_eq!(
            lines(source),
            ["Preview | Open it", "Numbers | Before · After"]
        );
    }

    #[test]
    fn a_description_without_headings_is_all_opening() {
        let source = "One thing.\n\n---\n\n- and\n- another";
        assert_eq!(opening(source), "One thing. /  / and");
        assert_eq!(lines(source), Vec::<String>::new());
        assert!(document(" \n").outline.is_empty());
        assert!(!document("## Only a heading").outline.is_empty());
    }

    #[test]
    fn rules_between_sections_are_dropped_with_nothing_to_set_apart() {
        let document = document("One.\n\n---\n\n## Two\n\nThree.\n\n***\n\n## Four");
        assert!(!document.items.iter().any(|item| matches!(item, Item::Rule)));
        let [two, four] = document.outline.sections.as_slice() else {
            panic!("two sections");
        };
        assert_eq!((two.line.as_str(), two.whole), ("Three.", true));
        assert_eq!(
            (four.line.as_str(), four.whole),
            ("", true),
            "nothing under it"
        );
    }

    #[test]
    fn a_section_of_a_few_lines_is_never_folded() {
        let line = "Ran it on both machines. ".repeat(4);
        for (under, whole) in [
            (line.clone(), true),
            (format!("{line}\n\n{line}"), true),
            (format!("{line}\n\n{line}\n\n{line}"), false),
            ("- Ran it. Twice.\n- Looked.\n- [x] Asked.".to_owned(), true),
            // Each stands on a line of its own.
            ("- one\n- two\n- three\n- four\n- five".to_owned(), false),
            ("Ran it.\n\n```sh\ncargo test\n```".to_owned(), false),
            ("| a |\n| --- |\n| b |".to_owned(), false),
        ] {
            let document = document(&format!("Opens it.\n\n## Testing\n\n{under}"));
            assert_eq!(document.outline.sections[0].whole, whole, "{under}");
        }
    }

    #[test]
    fn a_line_ends_with_the_sentence() {
        for (written, line) in [
            ("It reads 3.5 MB. Then it stops.", "It reads 3.5 MB."),
            (
                "See e.g. The Manual (vs. Others). Next",
                "See e.g. The Manual (vs. Others).",
            ),
            ("`a.b(). C` runs first. Then d.", "a.b(). C runs first."),
            ("It said \"no.\" Then yes.", "It said \"no.\""),
            ("Is it so? Yes.", "Is it so?"),
            (
                "a != b holds, and a?b too. End.",
                "a != b holds, and a?b too.",
            ),
            ("读取一次。然后停止。", "读取一次。"),
            (
                "A line its author\nbroke here. More.",
                "A line its author broke here.",
            ),
            ("**Before:** slow  \nAfter: quick", "Before: slow"),
            (
                "It does two things:\n\n- reads less. Much less.\n- waits",
                "It does two things: reads less.",
            ),
            ("> quoted. Twice.", "quoted."),
            ("```sh\n\ncargo test\n```", "cargo test"),
            ("- [x] done", "done"),
        ] {
            assert_eq!(
                lines(&format!("# A\n\nOpens it.\n\n# B\n\n{written}")),
                [format!("B | {line}")],
                "{written}"
            );
        }
        let long = "word ".repeat(200);
        let document = document(&format!("Opens.\n\n# B\n\n{long}"));
        let section = &document.outline.sections[0];
        assert_eq!(section.line.chars().count(), LONGEST_LINE);
        assert!(!section.whole, "there is more of it");
    }
}
