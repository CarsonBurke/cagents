//! What an agent said about each item it was given, by its last message.

use std::{ffi::OsStr, path::Path};

use crate::{
    candidates::items::ItemRef,
    github_identity::PullRequestKey,
    work::{ItemKey, branch_display, branch_name},
    workspace_model::shorten,
};

/// The most that is kept of what was said about one item, in characters.
const MAX_WORDS: usize = 1000;

/// What `message` says about each of `items`, given with the folder each is
/// checked out in. That is what names the item, or else how the message
/// begins, as it also does for an item that has the message to itself.
pub(super) fn about(message: &str, items: &[(&ItemRef, Option<&Path>)]) -> Vec<Option<String>> {
    let lines = lines(message);
    let beginning = beginning(&lines);
    let names: Vec<_> = items
        .iter()
        .map(|(item, folder)| Names::new(item, *folder, items))
        .collect();
    let named: Vec<usize> = lines
        .iter()
        .map(|line| names.iter().filter(|names| names.are_in(line)).count())
        .collect();
    let words = |names: &Names| {
        // What is about several says less about each of them.
        let mut passages: Vec<(usize, String)> = Vec::new();
        let mut next = 0;
        for (at, line) in lines.iter().enumerate() {
            if at >= next && names.are_in(line) {
                let (end, text) = passage(&lines, at, names);
                passages.push((named[at], text));
                next = end;
            }
        }
        passages.sort_by_key(|(items, _)| *items);
        let passages: Vec<_> = passages.into_iter().map(|(_, text)| text).collect();
        (!passages.is_empty()).then(|| shorten(passages.join("\n"), MAX_WORDS))
    };
    names
        .iter()
        .map(|names| {
            (names.of_several.then(|| words(names)))
                .flatten()
                .or_else(|| beginning.clone())
        })
        .collect()
}

struct Line<'a> {
    kind: Kind,
    indent: usize,
    /// Without what makes it a heading or an entry of a list.
    text: &'a str,
    lowercase: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// The smaller, the more is under it.
    Heading(usize),
    Entry,
    Row,
    Code,
    Text,
}

fn lines(message: &str) -> Vec<Line<'_>> {
    let mut in_code = false;
    message
        .lines()
        .map(|line| {
            let text = line.trim();
            let is_fence = text.starts_with("```") || text.starts_with("~~~");
            let (kind, text) = if in_code || is_fence {
                (Kind::Code, text)
            } else {
                kind(text)
            };
            in_code ^= is_fence;
            Line {
                kind,
                indent: line.len() - line.trim_start().len(),
                text,
                lowercase: text.to_lowercase(),
            }
        })
        .collect()
}

fn kind(text: &str) -> (Kind, &str) {
    let level = text.len() - text.trim_start_matches('#').len();
    if (1..=6).contains(&level)
        && let Some(heading) = text[level..].strip_prefix(' ')
    {
        return (Kind::Heading(level), heading.trim());
    }
    if text.starts_with('|') {
        return (Kind::Row, text);
    }
    // A line that is bold as a whole stands for a heading.
    if text
        .strip_prefix("**")
        .and_then(|text| text.trim_end_matches(':').strip_suffix("**"))
        .is_some_and(|text| !text.is_empty() && !text.contains("**"))
    {
        return (Kind::Heading(7), text);
    }
    let number = text.trim_start_matches(|digit: char| digit.is_ascii_digit());
    let entry = if number.len() < text.len() {
        number.strip_prefix(". ").or(number.strip_prefix(") "))
    } else {
        ["- ", "* ", "+ "]
            .into_iter()
            .find_map(|marker| text.strip_prefix(marker))
    };
    match entry {
        Some(entry) => (Kind::Entry, entry.trim()),
        None => (Kind::Text, text),
    }
}

/// The first line that says something by itself.
fn beginning(lines: &[Line<'_>]) -> Option<String> {
    let says_something = |line: &&Line<'_>| line.text.chars().any(char::is_alphanumeric);
    lines
        .iter()
        .filter(says_something)
        .find(|line| matches!(line.kind, Kind::Text | Kind::Entry))
        .or_else(|| lines.iter().find(says_something))
        .map(|line| shorten(line.text.to_owned(), MAX_WORDS))
}

/// What the line at `start` says about the item it names, with what belongs
/// to that line, and where the next passage can begin.
fn passage(lines: &[Line<'_>], start: usize, names: &Names) -> (usize, String) {
    let line = &lines[start];
    let rest = &lines[start + 1..];
    let ends = |line_ends: &dyn Fn(&Line<'_>) -> bool| {
        start + 1 + rest.iter().position(line_ends).unwrap_or(rest.len())
    };
    match line.kind {
        Kind::Heading(level) => {
            let end = ends(&|line| matches!(line.kind, Kind::Heading(other) if other <= level));
            let under = text_of(&lines[start + 1..end], 0);
            let text = if under.is_empty() {
                line.text.to_owned()
            } else {
                under
            };
            (end, text)
        }
        Kind::Entry => {
            let end = ends(&|line_| !line_.text.is_empty() && line_.indent <= line.indent);
            let mut text = after_label(line.text, names).to_owned();
            let under = text_of(&lines[start + 1..end], line.indent + 2);
            if !under.is_empty() {
                text.push('\n');
                text.push_str(&under);
            }
            (end, text)
        }
        Kind::Row => {
            let cells: Vec<_> = line
                .text
                .trim_matches('|')
                .split('|')
                .map(str::trim)
                .filter(|cell| !cell.is_empty())
                .collect();
            let name = cells
                .iter()
                .position(|cell| names.are_in_text(cell, &cell.to_lowercase()));
            let mut others = cells.clone();
            if let Some(name) = name
                && cells.len() > 1
            {
                others.remove(name);
            }
            (start + 1, others.join(" · "))
        }
        Kind::Code | Kind::Text => (start + 1, after_label(line.text, names).to_owned()),
    }
}

/// The lines as they were, without the blank ones around them and the first
/// `indent` columns.
fn text_of(lines: &[Line<'_>], indent: usize) -> String {
    let mut text = String::new();
    for line in lines {
        let marker = match line.kind {
            Kind::Entry => "- ",
            Kind::Heading(level) if level <= 6 => "#### ",
            _ => "",
        };
        let indent = " ".repeat(line.indent.saturating_sub(indent));
        text.push_str(&format!("{indent}{marker}{}\n", line.text));
    }
    text.trim_matches('\n').to_owned()
}

/// What follows the item's name where `text` starts with it as a label, as in
/// `**#7**: merged`.
fn after_label<'a>(text: &'a str, names: &Names) -> &'a str {
    let after = [": ", ":** ", " – ", " — "]
        .into_iter()
        .filter_map(|separator| {
            let at = text.find(separator)?;
            Some((at, at + separator.len()))
        })
        .min();
    let Some((end, start)) = after else {
        return text;
    };
    let label = &text[..end];
    // Any words there may say something, unless they are all one title.
    let is_label = !label.contains(char::is_whitespace)
        || label
            .strip_prefix("**")
            .is_some_and(|label| !label.trim_end_matches("**").contains("**"));
    if is_label && names.are_in_text(label, &label.to_lowercase()) {
        text[start..].trim_start()
    } else {
        text
    }
}

/// What a message can call an item.
struct Names {
    /// Other items were given along with it.
    of_several: bool,
    pull_request: Option<PullRequestNames>,
    /// Its branch and its folder.
    words: Vec<String>,
}

/// All in lowercase.
struct PullRequestNames {
    link: String,
    number: String,
    /// What can stand before the number.
    repository: Vec<String>,
}

impl Names {
    fn new(item: &ItemRef, folder: Option<&Path>, all: &[(&ItemRef, Option<&Path>)]) -> Self {
        let pull_request = pull_request(item).map(|key| {
            let repository = &key.repository;
            let mut names = vec![
                format!("{}/{}", repository.owner, repository.name),
                repository.name.clone(),
            ];
            // Pull requests of several repositories can share a number.
            let same_number = all.iter().filter_map(|(item, _)| pull_request(item));
            if same_number.filter(|it| it.number == key.number).count() == 1 {
                names.extend([String::new(), "pr".into()]);
            }
            PullRequestNames {
                link: format!("{}/pull/{}", repository.gh_selector(), key.number).to_lowercase(),
                number: format!("#{}", key.number),
                repository: names.iter().map(|name| name.to_lowercase()).collect(),
            }
        });
        let (branch, folder) = match &item.key {
            ItemKey::Branch(identity) => (Some(branch_display(&branch_name(identity))), folder),
            ItemKey::Worktree(path) => (None, Some(path.as_path())),
        };
        let folder = folder
            .and_then(Path::file_name)
            .and_then(OsStr::to_str)
            .map(str::to_owned);
        let words = branch.into_iter().chain(folder).map(|word| {
            // What could be any word is a name only where it is marked as one.
            if word.chars().all(char::is_alphabetic) {
                format!("`{word}`")
            } else {
                word
            }
        });
        Self {
            of_several: all.len() > 1,
            pull_request,
            words: words.collect(),
        }
    }

    fn are_in(&self, line: &Line<'_>) -> bool {
        line.kind != Kind::Code && self.are_in_text(line.text, &line.lowercase)
    }

    fn are_in_text(&self, text: &str, lowercase: &str) -> bool {
        self.pull_request
            .as_ref()
            .is_some_and(|names| names.are_in(lowercase))
            || self.words.iter().any(|word| has_word(text, word))
    }
}

impl PullRequestNames {
    fn are_in(&self, text: &str) -> bool {
        let goes_on = |text: &str| text.starts_with(|next: char| next.is_alphanumeric());
        let by_link = text
            .match_indices(&self.link)
            .any(|(at, link)| !goes_on(&text[at + link.len()..]));
        by_link
            || text.match_indices(&self.number).any(|(at, number)| {
                let before = &text[..at];
                let repository = &before[before.trim_end_matches(is_in_a_name).len()..];
                !goes_on(&text[at + number.len()..])
                    && self.repository.iter().any(|name| name == repository)
            })
    }
}

fn pull_request(item: &ItemRef) -> Option<PullRequestKey> {
    PullRequestKey::from_url(item.pull_request.as_deref()?).ok()
}

/// Whether `text` has `word`, not as a part of a longer one.
fn has_word(text: &str, word: &str) -> bool {
    text.match_indices(word).any(|(at, _)| {
        let mut after = text[at + word.len()..].chars();
        let goes_on = match after.next() {
            // It may only end the sentence.
            Some('.') => after.next().is_some_and(char::is_alphanumeric),
            next => next.is_some_and(is_in_a_name),
        };
        !goes_on && !text[..at].ends_with(|before| is_in_a_name(before) && before != '/')
    })
}

fn is_in_a_name(character: char) -> bool {
    character.is_alphanumeric() || matches!(character, '-' | '_' | '.' | '/')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn branch(name: &str, number: Option<u32>) -> ItemRef {
        ItemRef {
            project: "/app/.git".into(),
            key: ItemKey::Branch(name.into()),
            pull_request: number.map(|number| format!("https://github.com/me/app/pull/{number}")),
            worktree: None,
        }
    }

    fn said(message: &str, items: &[ItemRef]) -> Vec<String> {
        let items: Vec<_> = items.iter().map(|item| (item, None)).collect();
        about(message, &items)
            .into_iter()
            .map(Option::unwrap_or_default)
            .collect()
    }

    #[test]
    fn each_item_has_what_the_message_says_of_it() {
        let items = [
            branch("dates", Some(7)),
            branch("tidy-up", None),
            branch("photos", Some(71)),
            branch("texts", None),
        ];
        for (name, message, expected) in [
            (
                "a list",
                "Looked at #7, #71, `tidy-up` and `texts`.\n\n\
                 - **#7**: fixed, both checks pass.\n\
                 - [#71](https://github.com/me/app/pull/71) – merged\n  \
                   - after a rebase\n\
                 1. **tidy-up, the old one**: opened as #90.",
                [
                    "fixed, both checks pass.\nLooked at #7, #71, `tidy-up` and `texts`.",
                    "opened as #90.\nLooked at #7, #71, `tidy-up` and `texts`.",
                    "merged\n- after a rebase\nLooked at #7, #71, `tidy-up` and `texts`.",
                    "Looked at #7, #71, `tidy-up` and `texts`.",
                ],
            ),
            (
                "a table",
                "All of them are done.\n\n\
                 | Work | Result | Checks |\n\
                 |---|---|---|\n\
                 | PR #7 Swap the date picker | Merged | pass |\n\
                 | https://github.com/Me/App/pull/71 | Rebased | |\n\
                 | `texts` | Dropped | |",
                [
                    "Merged · pass",
                    "All of them are done.",
                    "Rebased",
                    "Dropped",
                ],
            ),
            (
                "headings",
                "## Result\n\n\
                 ### #7: Swap the date picker\n\n\
                 Fixed.\n\n```\n#71 failed\n```\n\n\
                 ### #71\n\n\
                 **tidy-up:**\n\
                 Left as it is.\n",
                [
                    "Fixed.\n\n```\n#71 failed\n```",
                    "Left as it is.",
                    "**tidy-up:**\nLeft as it is.",
                    "Fixed.",
                ],
            ),
            (
                "other names",
                "- you/app#7 and #7a are something else, as is fix/tidy-up-2.\n\
                 - The texts are fine.\n\
                 - Pushed .worktrees/tidy-up.\n",
                [
                    "you/app#7 and #7a are something else, as is fix/tidy-up-2.",
                    "Pushed .worktrees/tidy-up.",
                    "you/app#7 and #7a are something else, as is fix/tidy-up-2.",
                    "you/app#7 and #7a are something else, as is fix/tidy-up-2.",
                ],
            ),
        ] {
            assert_eq!(said(message, &items), expected, "{name}");
        }
    }

    #[test]
    fn an_item_that_was_given_alone_has_how_the_message_begins() {
        let item = [branch("tidy-up", Some(7))];
        assert_eq!(
            said("# Done\n\n---\nMerged it.\n\nCloses #7.", &item),
            ["Merged it."]
        );
        assert_eq!(said("## Merged\n", &item), ["Merged"]);
        assert_eq!(said("\n---\n", &item), [""]);
        let long = said(&"word ".repeat(1000), &item).remove(0);
        assert!(long.chars().count() <= MAX_WORDS && long.ends_with('…'));
    }

    #[test]
    fn a_number_two_repositories_have_names_neither() {
        let mut other = branch("texts", None);
        other.pull_request = Some("https://github.com/you/app/pull/7".into());
        let items = [branch("dates", Some(7)), other];
        assert_eq!(
            said("Both done.\n- #7 merged\n- you/app#7 closed", &items),
            ["Both done.", "you/app#7 closed"]
        );
    }
}
