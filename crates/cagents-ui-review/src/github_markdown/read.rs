//! Reads a description with the Markdown parser its review's comments use, then
//! adds what GitHub adds to it: links nobody marked up, and the pictures
//! written as HTML, which is the only way to give one a width.

use super::{Pictures, Table, links};
use crate::{
    code_fence,
    github::GitHubRepoKey,
    table_layout::{self, Face, Measure},
};
use cosmic::widget::markdown::{self, Bullet, Column, Item, Row, Run, Text};
use pulldown_cmark::{Event, LinkType, Parser, Tag, TagEnd};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
    ops::Range,
};

/// A text's items, before its sections are told apart.
#[derive(Default)]
pub(super) struct Read {
    pub items: Vec<Item>,
    /// What the tables among them hold, by the address of their columns.
    pub tables: HashMap<usize, Table>,
    /// The addresses of its pictures, in the order they are written.
    pub pictures: Vec<String>,
    /// Whether the text says something in HTML, which the parser leaves out.
    pub leaves_out: bool,
}

/// Reads `source`, written about `repository`. A picture among `shown` stays
/// one, and any other is a link to it.
pub(super) fn read(source: &str, repository: Option<&GitHubRepoKey>, shown: &Pictures) -> Read {
    let source = with_pictures(source);
    let mut read = Read {
        items: code_fence::parse(&source).to_vec(),
        tables: HashMap::new(),
        pictures: Vec::new(),
        leaves_out: says_html(&source),
    };
    let mut finish = Finish {
        repository,
        shown,
        tables: &mut read.tables,
        pictures: &mut read.pictures,
    };
    finish.items(&mut read.items);
    read
}

/// `source` as its author typed it, for when it could not be read.
pub(super) fn unread(source: &str) -> Read {
    Read {
        items: vec![code_fence::as_typed(source)],
        ..Read::default()
    }
}

struct Finish<'a> {
    repository: Option<&'a GitHubRepoKey>,
    shown: &'a Pictures,
    tables: &'a mut HashMap<usize, Table>,
    pictures: &'a mut Vec<String>,
}

impl Finish<'_> {
    /// Links what is in `items`, measures the tables among them and tells
    /// which pictures they name. Returns whether they hold one that is shown.
    fn items(&mut self, items: &mut [Item]) -> bool {
        let mut pictured = false;
        for item in items {
            match item {
                Item::Heading(_, text) | Item::Paragraph(text) => {
                    *text = linked(text, self.repository);
                }
                Item::Image { url, title, alt } => {
                    if !self.pictures.contains(url) {
                        self.pictures.push(url.clone());
                    }
                    let name = named(title, alt);
                    if self.shown.contains_key(url.as_str()) {
                        pictured = true;
                        // What a reader is told of it, beneath it.
                        *alt = Text::from_runs([Run {
                            text: name.unwrap_or_default(),
                            ..Run::default()
                        }]);
                    } else {
                        *item = Item::Paragraph(picture(url, name));
                    }
                }
                Item::List { bullets, .. } => {
                    for bullet in bullets {
                        let (Bullet::Point { items } | Bullet::Task { items, .. }) = bullet;
                        pictured |= self.items(items);
                    }
                }
                Item::Quote(items) => pictured |= self.items(items),
                Item::Table { columns, rows } => pictured |= self.table(columns, rows),
                Item::CodeBlock { .. } | Item::Rule => {}
            }
        }
        pictured
    }

    fn table(&mut self, columns: &mut [Column], rows: &mut [Row]) -> bool {
        let mut pictured = false;
        for column in &mut *columns {
            pictured |= self.items(&mut column.header);
        }
        for cell in rows.iter_mut().flat_map(|row| &mut row.cells) {
            pictured |= self.items(cell);
        }
        self.tables.insert(
            columns.as_ptr() as usize,
            Table {
                measures: measures(columns, rows),
                headed: columns.iter().any(|column| !column.header.is_empty()),
                pictured,
            },
        );
        pictured
    }
}

/// `source` with the pictures it writes as HTML written as Markdown, which
/// the parser reads. What is said in a comment stays there.
fn with_pictures(source: &str) -> Cow<'_, str> {
    if !source
        .as_bytes()
        .windows(4)
        .any(|start| start.eq_ignore_ascii_case(b"<img"))
    {
        return Cow::Borrowed(source);
    }
    let mut written = String::with_capacity(source.len());
    let mut end = 0;
    // How many lists and quotes a line is within, and whether it is in the
    // middle of a comment.
    let (mut within, mut comment) = (0_usize, false);
    for (event, range) in Parser::new_ext(source, markdown::OPTIONS).into_offset_iter() {
        let pictures = match event {
            Event::Start(Tag::BlockQuote(_) | Tag::Item) => {
                within += 1;
                continue;
            }
            Event::End(TagEnd::BlockQuote(_) | TagEnd::Item) => {
                within -= 1;
                continue;
            }
            Event::Start(Tag::HtmlBlock) => {
                comment = false;
                continue;
            }
            Event::InlineHtml(tag) => markdown_picture(&tag),
            Event::Html(line) => {
                if comment {
                    comment = !line.contains("-->");
                    continue;
                }
                comment = match (line.rfind("<!--"), line.rfind("-->")) {
                    (Some(opened), Some(closed)) => opened > closed,
                    (opened, _) => opened.is_some(),
                };
                // Among other tags the parser reads no Markdown until a
                // blank line, which in a list would end the list instead.
                markdown_pictures(line.trim()).map(|pictures| {
                    if within == 0 {
                        format!("\n\n{pictures}\n\n")
                    } else {
                        pictures
                    }
                })
            }
            _ => continue,
        };
        let Some(pictures) = pictures else {
            continue;
        };
        let html = &source[range.clone()];
        let start = range.start + (html.len() - html.trim_start().len());
        written.push_str(&source[end..start]);
        written.push_str(&pictures);
        end = start + html.trim().len();
    }
    written.push_str(&source[end..]);
    Cow::Owned(written)
}

/// `source` without its HTML comments, and without the link definitions no
/// link uses, which can say anything (`[//]: # (like this)`) and show as
/// nothing. Either in code is part of the code, and stays. So does a
/// definition repeated under one label inside or right after a list, or
/// inside a quotation.
pub(crate) fn without_comments(source: &str) -> Cow<'_, str> {
    if !source.contains("<!--") && !source.contains("]:") {
        return Cow::Borrowed(source);
    }
    let mut hidden: Vec<Range<usize>> = Vec::new();
    let mut labels = Vec::new();
    // The parser keeps only the first definition of a label. No block holds
    // the others, so they are in what is between the outermost ones.
    let mut between: Vec<Range<usize>> = Vec::new();
    let (mut depth, mut end) = (0_usize, 0);
    let mut parser = Parser::new_ext(source, markdown::OPTIONS).into_offset_iter();
    for (event, range) in parser.by_ref() {
        if matches!(event, Event::End(_)) {
            depth = depth.saturating_sub(1);
        } else {
            if depth == 0 {
                between.push(end..range.start);
                end = range.end;
            }
            depth += usize::from(matches!(event, Event::Start(_)));
        }
        match event {
            Event::InlineHtml(tag) if tag.starts_with("<!--") => hidden.push(range),
            Event::Start(Tag::HtmlBlock) => hidden.extend(
                comments(&source[range.clone()])
                    .into_iter()
                    .map(|comment| range.start + comment.start..range.start + comment.end),
            ),
            Event::Start(
                Tag::Link {
                    link_type: LinkType::Reference | LinkType::Collapsed | LinkType::Shortcut,
                    id,
                    ..
                }
                | Tag::Image {
                    link_type: LinkType::Reference | LinkType::Collapsed | LinkType::Shortcut,
                    id,
                    ..
                },
            ) => labels.push(id),
            _ => {}
        }
    }
    between.push(end..source.len());
    let definitions = parser.reference_definitions();
    let used: BTreeMap<usize, usize> = labels
        .iter()
        .filter_map(|label| definitions.get(label))
        .map(|definition| (definition.span.start, definition.span.end))
        .collect();
    for gap in between.into_iter().filter(|gap| gap.start < gap.end) {
        let mut start = gap.start;
        let kept = used.range(gap.clone()).map(|(start, end)| (*start, *end));
        for (stop, next) in kept.chain([(gap.end, gap.end)]) {
            let text = source.get(start..stop).unwrap_or_default();
            let shown = text.trim_start();
            if shown.starts_with('[') {
                let from = stop - shown.len();
                hidden.push(from..from + shown.trim_end().len());
            }
            start = next;
        }
    }
    hidden.extend(
        definitions
            .iter()
            .map(|(_, definition)| definition.span.clone())
            .filter(|span| !used.contains_key(&span.start)),
    );
    hidden.sort_unstable_by_key(|range| range.start);
    let mut written = String::with_capacity(source.len());
    let mut end = 0;
    for range in hidden {
        if let Some(shown) = source.get(end..range.start) {
            written.push_str(shown);
        }
        end = end.max(range.end);
    }
    written.push_str(&source[end..]);
    Cow::Owned(written)
}

/// Where the comments are in a block of HTML. One in a tag's attribute is
/// none, and one never closed goes on to the end of the block.
fn comments(html: &str) -> Vec<Range<usize>> {
    let mut comments = Vec::new();
    let mut at = 0;
    while let Some(found) = html[at..].find('<') {
        let start = at + found;
        let rest = &html[start..];
        if rest.starts_with("<!--") {
            // `<!-->` is a whole one.
            at = rest[2..]
                .find("-->")
                .map_or(html.len(), |close| start + 2 + close + 3);
            comments.push(start..at);
            continue;
        }
        let tag = rest[1..].starts_with(|next: char| next == '/' || next.is_ascii_alphabetic());
        let mut quote = None;
        let close = rest.bytes().position(|byte| match (quote, byte) {
            _ if !tag => true,
            (Some(open), _) => {
                if byte == open {
                    quote = None;
                }
                false
            }
            (None, b'"' | b'\'') => {
                quote = Some(byte);
                false
            }
            (None, _) => byte == b'>',
        });
        at = close.map_or(html.len(), |close| start + close + 1);
    }
    comments
}

/// The pictures of a `line` that has nothing else on it, as Markdown.
fn markdown_pictures(line: &str) -> Option<String> {
    let mut pictures = Vec::new();
    let mut rest = line;
    while !rest.is_empty() {
        let mut quote = None;
        let end = rest.char_indices().find_map(|(at, character)| {
            match (quote, character) {
                (None, '>') => return Some(at + 1),
                (None, '"' | '\'') => quote = Some(character),
                (Some(open), _) if open == character => quote = None,
                _ => {}
            }
            None
        })?;
        pictures.push(markdown_picture(&rest[..end])?);
        rest = rest[end..].trim_start();
    }
    (!pictures.is_empty()).then(|| pictures.join(" "))
}

/// The picture an `<img>` tag names, as Markdown that reads the same in a
/// table's cell.
fn markdown_picture(tag: &str) -> Option<String> {
    let start = tag.get(..4)?;
    let mut rest = tag[4..].strip_suffix('>')?;
    if !start.eq_ignore_ascii_case("<img")
        || !rest.starts_with(|next: char| next.is_ascii_whitespace())
    {
        return None;
    }
    let (mut source, mut alt) = (None, None);
    loop {
        rest = rest.trim_start_matches(|next: char| next.is_ascii_whitespace() || next == '/');
        if rest.is_empty() {
            break;
        }
        let end = rest
            .find(|next: char| next.is_ascii_whitespace() || next == '=')
            .unwrap_or(rest.len());
        let (name, after) = rest.split_at(end);
        let Some(value) = after.trim_start().strip_prefix('=') else {
            rest = after;
            continue;
        };
        let value = value.trim_start();
        let (value, after) = match value.chars().next() {
            Some(quote @ ('"' | '\'')) => value[1..].split_once(quote)?,
            _ => value.split_at(
                value
                    .find(|next: char| next.is_ascii_whitespace())
                    .unwrap_or(value.len()),
            ),
        };
        // The first of two is the one a browser goes by.
        if name.eq_ignore_ascii_case("src") {
            source.get_or_insert(value.trim());
        } else if name.eq_ignore_ascii_case("alt") {
            alt.get_or_insert(value);
        }
        rest = after;
    }
    let source = source.filter(|source| {
        !source.is_empty()
            && !source.contains(|next: char| {
                next.is_whitespace() || next.is_control() || matches!(next, '<' | '>' | '\\' | '|')
            })
    })?;
    let mut said = String::new();
    for word in alt.unwrap_or_default().split_whitespace() {
        if !said.is_empty() {
            said.push(' ');
        }
        for character in word.chars() {
            // HTML and Markdown write `&quot;` and `&#39;` alike.
            if character.is_ascii_punctuation() && !matches!(character, '&' | '#' | ';') {
                said.push('\\');
            }
            said.push(character);
        }
    }
    Some(format!("![{said}](<{source}>)"))
}

/// How much room each of a table's columns wants. A cell holds text alone.
fn measures(columns: &[Column], rows: &[Row]) -> Box<[Measure]> {
    let of_items = |items: &[Item]| {
        items
            .iter()
            .filter_map(|item| match item {
                Item::Paragraph(text) => Some(measure(text)),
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

fn measure(text: &Text) -> Measure {
    let mut plain = String::new();
    let runs: Vec<_> = text
        .runs()
        .map(|run| {
            plain.push_str(&run.text);
            let run = match &run.drawn {
                Some(drawn) => table_layout::Run::formula(drawn.advance),
                None => table_layout::Run::Text(Face {
                    code: run.code,
                    strong: run.strong,
                }),
            };
            (plain.len(), run)
        })
        .collect();
    Measure::of_spans(&plain, runs)
}

/// `text` with the links GitHub adds to it, and none a browser can't follow.
fn linked(text: &Text, repository: Option<&GitHubRepoKey>) -> Text {
    let mut linked = Vec::new();
    for mut run in joined(text) {
        run.link = run.link.filter(|url| links::is_followed(url));
        if run.link.is_some() || run.drawn.is_some() {
            if let Some(url) = &run.link
                && run.text == *url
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
                if last.drawn.is_none()
                    && run.drawn.is_none()
                    && last.link == run.link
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

/// What a picture's author called it.
fn named(title: &str, alt: &Text) -> Option<String> {
    let alt = plain(alt);
    [alt.trim(), title.trim()]
        .into_iter()
        .find(|name| !name.is_empty())
        .map(str::to_owned)
}

/// A picture that isn't shown is a link to it, named as its author did.
fn picture(url: &str, name: Option<String>) -> Text {
    Text::from_runs([Run {
        text: name.unwrap_or_else(|| "Picture".to_owned()),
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
    use cosmic::iced::widget::image::Handle;

    /// `source` as it is read before any of its pictures is.
    fn read(source: &str, repository: Option<&GitHubRepoKey>) -> Read {
        super::read(source, repository, &Pictures::new())
    }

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
    fn a_picture_is_a_link_named_as_its_author_did() {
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
    fn a_picture_written_as_html_reads_as_one_written_as_markdown() {
        for (written, lines) in [
            (
                "| Before | After |\n| --- | --- |\n| <img width=\"300\" alt=\"The *old* list\" src=\"https://example.com/a.png?raw=true&amp;x=1\"> | <IMG src='https://example.com/b.png' /> |",
                &[
                    "Before",
                    "After",
                    "[The *old* list](https://example.com/a.png?raw=true&x=1)",
                    "[Picture](https://example.com/b.png)",
                ][..],
            ),
            (
                "Above.\n\n<img src=https://example.com/a.png alt=\"It&#39;s\nnew\">\n\nBelow.",
                &["Above.", "[It's new](https://example.com/a.png)", "Below."],
            ),
            (
                "<p align=\"center\">\n    <img src=\"https://example.com/a.png\">\n</p>\n\nBelow.",
                &["[Picture](https://example.com/a.png)", "Below."],
            ),
            (
                "- One\n- <img src=\"https://example.com/a.png\">\n- Three",
                &["One", "[Picture](https://example.com/a.png)", "Three"],
            ),
            (
                "<!--\n<img src=\"https://example.com/a.png\">\n-->\n\n`<img src=\"b.png\">` <img src=\"javascript:alert(1)\">",
                &["<img src=\"b.png\">"],
            ),
        ] {
            assert_eq!(drawn(written), lines, "{written}");
        }
    }

    #[test]
    fn only_a_picture_that_is_shown_stays_one() {
        let source = "| Before | After |\n| --- | --- |\n| <img alt=\"Old\" src=\"https://example.com/a.png\"> | ![New](https://example.com/b.png) |\n\n![Old](https://example.com/a.png)";
        let shown = Pictures::from([(
            "https://example.com/a.png".to_owned(),
            Handle::from_rgba(1, 1, vec![0; 4]),
        )]);
        let read = super::read(source, None, &shown);
        assert_eq!(
            read.pictures,
            ["https://example.com/a.png", "https://example.com/b.png"],
            "each is named once"
        );
        assert!(read.tables.values().all(|table| table.pictured));
        let [Item::Table { rows, .. }, Item::Image { alt, .. }] = &read.items[..] else {
            panic!("a table and a picture: {:?}", read.items);
        };
        assert_eq!(plain(alt), "Old");
        assert!(matches!(rows[0].cells[0][..], [Item::Image { .. }]));
        assert!(matches!(rows[0].cells[1][..], [Item::Paragraph(_)]));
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
                false,
            ),
            ("One <img alt=\"without an address\"> here", true),
            ("One <video src=\"https://example.com/a.mp4\"> here", true),
        ] {
            assert_eq!(read(source, None).leaves_out, leaves_out, "{source}");
        }
    }

    #[test]
    fn what_shows_as_nothing_is_taken_out_except_from_code() {
        for (source, left) in [
            ("One <!-- two --> three", "One  three"),
            ("<!-- one\ntwo -->\n\nThree", "\n\nThree"),
            ("One\n\n<!-- never closed\n\ntwo", "One\n\n"),
            ("> <!-- one -->\n> two", "> \n> two"),
            ("`<!-- one -->`", "`<!-- one -->`"),
            ("```\n<!-- one -->\n```", "```\n<!-- one -->\n```"),
            ("<b>One</b> <!-- two -->", "<b>One</b> "),
            ("One\n\n[//]: # (also push)", "One\n\n"),
            (
                "[a], [b][c]\n\n[a]: /x\n[C]: /y\n[d]: /z",
                "[a], [b][c]\n\n[a]: /x\n[C]: /y\n",
            ),
            ("```\n[a]: /x\n```", "```\n[a]: /x\n```"),
            // However often a label is defined, only its first can be used.
            (
                "One\n\n[//]: # (a)\n[//]: # (b)\n\n[//]: # (c)\n\nTwo\n\n[//]: # (d)",
                "One\n\n\n\nTwo\n\n",
            ),
            (
                "[a]\n\n[a]: /x\n[a]: /y (also push)\n\n[b] is text",
                "[a]\n\n[a]: /x\n\n\n[b] is text",
            ),
            (
                "One <a title=\"<!--\">two</a> three",
                "One <a title=\"<!--\">two</a> three",
            ),
            (
                "<div title=\"<!--\">one</div>\n<!-- two -->\n",
                "<div title=\"<!--\">one</div>\n\n",
            ),
        ] {
            assert_eq!(without_comments(source), left, "{source}");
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
        assert_eq!(measured, [(false, vec![126, 126]), (true, vec![189, 630])]);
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
