//! Reads a description with the Markdown parser its review's comments use, then
//! adds what GitHub adds to it: links nobody marked up. Pictures that aren't
//! shown are links too.

use super::{Table, links, pictures};
use crate::{code_fence, github::GitHubRepoKey, table_layout::Measure};
use cosmic::widget::markdown::{self, Bullet, Column, Item, Row, Run, Text};
use pulldown_cmark::{Event, Parser};
use std::collections::HashMap;

/// A text's items, before its sections are told apart.
#[derive(Default)]
pub(super) struct Read {
    pub items: Vec<Item>,
    /// What the tables among them hold, by the address of their columns.
    pub tables: HashMap<usize, Table>,
    /// Whether the text says something in HTML, which the parser leaves out.
    pub leaves_out: bool,
}

/// Reads `source`, written about `repository`.
pub(super) fn read(source: &str, repository: Option<&GitHubRepoKey>) -> Read {
    let mut read = Read {
        items: code_fence::parse(source).to_vec(),
        tables: HashMap::new(),
        leaves_out: says_html(source),
    };
    finish(&mut read.items, repository, &mut read.tables);
    read
}

/// `source` as its author typed it, for when it could not be read.
pub(super) fn unread(source: &str) -> Read {
    Read {
        items: vec![code_fence::as_typed(source)],
        ..Read::default()
    }
}

/// Links what is in `items` and measures the tables among them.
fn finish(
    items: &mut [Item],
    repository: Option<&GitHubRepoKey>,
    tables: &mut HashMap<usize, Table>,
) {
    for item in items {
        match item {
            Item::Heading(_, text) | Item::Paragraph(text) => *text = linked(text, repository),
            Item::Image { url, title, alt } => {
                let named = picture(url, title, alt);
                if pictures::shown(url, repository).is_some() {
                    *alt = named;
                } else {
                    *item = Item::Paragraph(named);
                }
            }
            Item::List { bullets, .. } => {
                for bullet in bullets {
                    let (Bullet::Point { items } | Bullet::Task { items, .. }) = bullet;
                    finish(items, repository, tables);
                }
            }
            Item::Quote(items) => finish(items, repository, tables),
            Item::Table { columns, rows } => {
                for column in &mut *columns {
                    finish(&mut column.header, repository, tables);
                }
                for cell in rows.iter_mut().flat_map(|row| &mut row.cells) {
                    finish(cell, repository, tables);
                }
                tables.insert(
                    columns.as_ptr() as usize,
                    Table {
                        measures: measures(columns, rows),
                        headed: columns.iter().any(|column| !column.header.is_empty()),
                    },
                );
            }
            Item::CodeBlock { .. } | Item::Rule => {}
        }
    }
}

/// The room a picture wants in a table: most of a line, but no less than it
/// takes to make something of it. Those side by side come out as wide as each
/// other.
const PICTURE: Measure = Measure { line: 64, word: 20 };

/// How much room each of a table's columns wants. A cell holds text and
/// pictures alone.
fn measures(columns: &[Column], rows: &[Row]) -> Box<[Measure]> {
    let of_items = |items: &[Item]| {
        items
            .iter()
            .filter_map(|item| match item {
                Item::Paragraph(text) => Some(Measure::of_text(&plain(text))),
                Item::Image { .. } => Some(PICTURE),
                _ => None,
            })
            .fold(Measure::default(), Measure::max)
    };
    columns
        .iter()
        .enumerate()
        .map(|(index, column)| {
            rows.iter()
                .filter_map(|row| row.cells.get(index))
                .fold(of_items(&column.header), |widest, cell| {
                    widest.max(of_items(cell))
                })
        })
        .collect()
}

/// `text` with the links GitHub adds to it, and none a browser can't follow.
fn linked(text: &Text, repository: Option<&GitHubRepoKey>) -> Text {
    let mut linked = Vec::new();
    for mut run in joined(text) {
        run.link = run.link.filter(|url| links::is_followed(url));
        if let Some(url) = &run.link {
            if run.text == *url
                && let Some(label) = links::label(url, repository)
            {
                run.text = label;
            }
            linked.push(run);
            continue;
        }
        let found = if run.code {
            Vec::new()
        } else {
            links::find(&run.text, repository)
        };
        let mut end = 0;
        for found in found {
            if found.range.start > end {
                linked.push(Run {
                    text: run.text[end..found.range.start].to_owned(),
                    ..run.clone()
                });
            }
            end = found.range.end;
            let written = &run.text[found.range];
            let label = (written == found.url)
                .then(|| links::label(&found.url, repository))
                .flatten();
            linked.push(Run {
                text: label.unwrap_or_else(|| written.to_owned()),
                link: Some(found.url),
                ..run.clone()
            });
        }
        if end < run.text.len() {
            run.text.drain(..end);
            linked.push(run);
        }
    }
    Text::from_runs(linked)
}

/// The runs of `text`, those set alike as one. The parser ends one at every
/// character that could have been Markdown, such as the `_` in an address.
fn joined(text: &Text) -> Vec<Run> {
    let mut joined: Vec<Run> = Vec::new();
    for run in text.runs() {
        match joined.last_mut() {
            Some(last)
                if last.link == run.link
                    && last.strong == run.strong
                    && last.emphasis == run.emphasis
                    && last.strikethrough == run.strikethrough
                    && last.code == run.code =>
            {
                last.text.push_str(&run.text);
            }
            _ => joined.push(run),
        }
    }
    joined
}

/// A picture as a link to it, named as its author did.
fn picture(url: &str, title: &str, alt: &Text) -> Text {
    let alt = plain(alt);
    let name = [alt.trim(), title.trim()]
        .into_iter()
        .find(|name| !name.is_empty())
        .unwrap_or("Picture");
    Text::from_runs([Run {
        text: name.to_owned(),
        link: links::is_followed(url).then(|| url.to_owned()),
        ..Run::default()
    }])
}

/// What `text` says, however it is set.
pub(super) fn plain(text: &Text) -> String {
    text.runs().map(|run| run.text).collect()
}

/// Whether `source` says something in HTML. Comments say nothing, and tags
/// within a line only set the text between them, which is read, unless they
/// are pictures.
fn says_html(source: &str) -> bool {
    let mut blocks = String::new();
    for event in Parser::new_ext(source, markdown::OPTIONS) {
        match event {
            Event::Html(markup) => blocks.push_str(&markup),
            Event::InlineHtml(tag) => {
                let tag = tag.to_ascii_lowercase();
                if ["<img", "<video", "<source"]
                    .iter()
                    .any(|media| tag.starts_with(media))
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    let mut rest = blocks.as_str();
    while let Some((said, comment)) = rest.split_once("<!--") {
        if !said.trim().is_empty() {
            return true;
        }
        rest = comment.split_once("-->").map_or("", |(_, after)| after);
    }
    !rest.trim().is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github_markdown::tests::repository;

    /// The text of `source`, its links as `[text](address)`, a line for each
    /// paragraph or cell.
    fn drawn(source: &str) -> Vec<String> {
        fn visit(items: &[Item], lines: &mut Vec<String>) {
            for item in items {
                match item {
                    Item::Heading(_, text) | Item::Paragraph(text) => lines.push(
                        text.runs()
                            .map(|run| match run.link {
                                Some(link) => format!("[{}]({link})", run.text),
                                None => run.text,
                            })
                            .collect(),
                    ),
                    Item::List { bullets, .. } => {
                        for bullet in bullets {
                            let (Bullet::Point { items } | Bullet::Task { items, .. }) = bullet;
                            visit(items, lines);
                        }
                    }
                    Item::Quote(items) => visit(items, lines),
                    Item::Table { columns, rows } => {
                        for column in columns {
                            visit(&column.header, lines);
                        }
                        for cell in rows.iter().flat_map(|row| &row.cells) {
                            visit(cell, lines);
                        }
                    }
                    Item::CodeBlock { code, .. } => lines.push(code.clone()),
                    Item::Image { url, .. } => panic!("{url} is not a link"),
                    Item::Rule => {}
                }
            }
        }
        let mut lines = Vec::new();
        visit(&read(source, Some(&repository())).items, &mut lines);
        lines
    }

    #[test]
    fn references_are_links_wherever_they_are_written() {
        let seven = "[#7](https://github.com/octo-org/fixture-app/issues/7)";
        assert_eq!(
            drawn("# On #7\n\n- _see_ #7\n\n> #7\n\n| #7 |\n| --- |\n| `#7` |\n\n```\n#7\n```"),
            [
                &format!("On {seven}"),
                &format!("see {seven}"),
                seven,
                seven,
                "#7",
                "#7\n"
            ]
        );
    }

    #[test]
    fn an_address_is_one_link_whatever_is_in_it() {
        assert_eq!(
            drawn("See https://example.com/a_b_c?d=[e]*f and more."),
            [
                "See [https://example.com/a_b_c?d=[e]*f](https://example.com/a_b_c?d=[e]*f) and more."
            ]
        );
        assert_eq!(
            drawn("<https://github.com/octo-org/fixture-app/pull/7>"),
            ["[#7](https://github.com/octo-org/fixture-app/pull/7)"]
        );
    }

    #[test]
    fn only_a_link_a_browser_can_follow_is_one() {
        assert_eq!(
            drawn("[a](docs/a.md) [b](javascript:alert(1)) [c](file:///etc/passwd)"),
            ["a b c"]
        );
    }

    #[test]
    fn a_picture_kept_elsewhere_is_a_link_named_as_its_author_did() {
        for (written, line) in [
            (
                "![The **list**](https://example.com/a.png)",
                "[The list](https://example.com/a.png)",
            ),
            (
                "![](https://example.com/a.png \"The list\")",
                "[The list](https://example.com/a.png)",
            ),
            (
                "![](https://example.com/a.png)",
                "[Picture](https://example.com/a.png)",
            ),
            ("![Diagram](docs/diagram.png)", "Diagram"),
        ] {
            assert_eq!(drawn(written), [line], "{written}");
        }
    }

    #[test]
    fn a_picture_github_keeps_is_shown_and_always_has_a_name() {
        let url = "https://github.com/octo-org/fixture-app/blob/main/shots/a.png?raw=true";
        for (written, name) in [
            (format!("![The **list**]({url})"), "The list"),
            (format!("![]({url} \"The list\")"), "The list"),
            (format!("![]({url})"), "Picture"),
        ] {
            let read = read(&written, Some(&repository()));
            let [
                Item::Image {
                    url: shown, alt, ..
                },
            ] = &read.items[..]
            else {
                panic!("{written}: {:?}", read.items);
            };
            assert_eq!((shown.as_str(), plain(alt).as_str()), (url, name));
        }
        assert_eq!(drawn_without_repository(url), "Picture");
    }

    /// What a picture at `url` says in a text about no repository.
    fn drawn_without_repository(url: &str) -> String {
        let read = read(&format!("![]({url})"), None);
        let [Item::Paragraph(text)] = &read.items[..] else {
            panic!("{:?}", read.items);
        };
        plain(text)
    }

    #[test]
    fn pictures_side_by_side_are_as_wide_as_each_other() {
        let url = "https://github.com/octo-org/fixture-app/blob/main/shots/a.png";
        let read = read(
            &format!(
                "| Before | After it was changed |\n| --- | --- |\n| ![]({url}) | ![]({url}) |"
            ),
            Some(&repository()),
        );
        let table = read.tables.values().next().unwrap();
        assert_eq!(*table.measures, [PICTURE, PICTURE]);
    }

    #[test]
    fn what_is_said_in_html_is_known_to_be_left_out() {
        for (source, leaves_out) in [
            (
                "Plain.\n\n<!-- What\n\ndoes it do? -->\n\nMore. <!-- x -->",
                false,
            ),
            ("Press <kbd>Enter</kbd>.<br>Then wait.", false),
            ("`<details>` and\n\n```\n<p>\n```", false),
            (
                "<details><summary>Log</summary>\n\nlong\n\n</details>",
                true,
            ),
            ("<!-- a -->\n<p>b</p>", true),
            (
                "| a |\n| --- |\n| <IMG src=\"https://example.com/a.png\"> |",
                true,
            ),
        ] {
            assert_eq!(read(source, None).leaves_out, leaves_out, "{source}");
        }
    }

    #[test]
    fn a_table_is_measured_wherever_it_is() {
        let read = read(
            "| a | the longest |\n| --- | --- |\n| bbb | c |\n\n> | | |\n> | --- | --- |\n> | dd | #7 |",
            Some(&repository()),
        );
        let mut measured: Vec<_> = read
            .tables
            .values()
            .map(|table| {
                let lines: Vec<_> = table.measures.iter().map(|measure| measure.line).collect();
                (table.headed, lines)
            })
            .collect();
        measured.sort();
        assert_eq!(measured, [(false, vec![2, 2]), (true, vec![3, 11])]);
    }

    /// Drawing recurses into what holds what.
    #[test]
    fn a_text_that_nests_without_end_is_shown_as_typed() {
        for nesting in ["> ", "- ", "- [ ] "] {
            let source = nesting.repeat(20_000) + "deep";
            let read = read(&source, None);
            let [Item::Paragraph(text)] = &read.items[..] else {
                panic!("one paragraph");
            };
            assert_eq!(plain(text), source);
        }
        assert_eq!(drawn(&("> ".repeat(8) + "- - - deep")), ["deep"]);
    }

    #[test]
    fn text_between_rules_is_not_metadata() {
        assert_eq!(
            drawn("---\nOne: two\n---\n\nThree.\n\n---\nFour: five\n---\n"),
            ["One: two", "Three.", "Four: five"]
        );
    }

    #[test]
    fn a_text_that_cannot_be_read_is_shown_as_typed() {
        let read = unread("# *a*\n<b>");
        let [Item::Paragraph(text)] = &read.items[..] else {
            panic!("one paragraph");
        };
        assert_eq!(plain(text), "# *a*\n<b>");
    }
}
