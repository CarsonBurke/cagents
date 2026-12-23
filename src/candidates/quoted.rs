//! What a chat about some of the board's work is asked with: a draft that
//! names each item and quotes the comments that wait on it. The person sees
//! and edits all of it, and what they send says which comments the agent got.

use std::{
    borrow::Cow,
    collections::HashSet,
    fmt::Write,
    ops::Range,
    path::{Path, PathBuf},
};

use super::items::{Comment, GivenComment, ItemRecord, ItemRef, Lines, Place, Side};
use crate::work::{Item, ItemKey};

/// How much of a picture's description names it, in characters.
const MAX_DESCRIPTION: usize = 120;

/// How the line above a quoted comment begins.
const COMMENT: &str = "  Comment";

/// How an item without a pull request is named.
const BRANCH: &str = "Branch ";
const WORKTREE: &str = "Worktree ";

/// Work an agent is to be asked about, as the daemon knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked {
    pub item: ItemRef,
    /// The finished pull request the board still shows for work that went on
    /// after it. What was said on its page is not the item's own.
    pub finished: Option<ItemRef>,
}

impl Asked {
    pub fn of(item: &Item) -> Self {
        let named = ItemRef::of(item);
        let finished = item
            .pull_request
            .as_ref()
            .filter(|_| named.pull_request.is_none())
            .map(|pull_request| ItemRef {
                project: PathBuf::new(),
                key: item.key.clone(),
                pull_request: Some(pull_request.url.clone()),
            });
        Self {
            item: named,
            finished,
        }
    }

    /// What to read for it, whose records [`Self::with`] takes in this order.
    pub fn reads(&self) -> impl Iterator<Item = &ItemRef> {
        std::iter::once(&self.item).chain(&self.finished)
    }

    /// The item with everything the person said about it, oldest first.
    pub fn with(self, records: &mut impl Iterator<Item = ItemRecord>) -> (ItemRef, ItemRecord) {
        let mut record = records.next().unwrap_or_default();
        if self.finished.is_some() {
            for comment in records.next().unwrap_or_default().comments {
                if !record.comments.iter().any(|own| own.id == comment.id) {
                    record.comments.push(comment);
                }
            }
            record.comments.sort_by_key(|comment| comment.at_unix_ms);
        }
        (self.item, record)
    }
}

/// The draft about `items`, up to where the person's own words go. Only
/// comments that wait are quoted: an agent has the others already.
pub fn draft(items: &[(ItemRef, ItemRecord)]) -> String {
    let addresses: HashSet<String> = items
        .iter()
        .filter_map(|(item, _)| item.pull_request.as_deref())
        .map(str::to_ascii_lowercase)
        .collect();
    let mut quoted = HashSet::new();
    let mut named: Vec<(String, Vec<String>)> = Vec::with_capacity(items.len());
    for (item, record) in items {
        let line = format!("- {}", name(item));
        // Two rows can be in the same pull request.
        let index = named.iter().position(|(named, _)| *named == line);
        let index = index.unwrap_or_else(|| {
            named.push((line, Vec::new()));
            named.len() - 1
        });
        for comment in record.comments.iter().filter(|comment| comment.waits()) {
            let filed = comment.pull_request.as_deref();
            let elsewhere = !same_address(filed, item.pull_request.as_deref());
            // Two items can both show it. It goes under its own pull request
            // if that is one of them.
            if (elsewhere
                && filed.is_some_and(|filed| addresses.contains(&filed.to_ascii_lowercase())))
                || !quoted.insert(comment.id)
            {
                continue;
            }
            let filed = elsewhere.then(|| name(&filed_on(comment, item)));
            named[index].1.push(quote(comment, filed.as_deref()));
        }
    }
    let mut text = String::new();
    let mut after_comments = false;
    for (line, comments) in &named {
        // An item stands apart from the comments above it.
        if after_comments {
            text.push('\n');
        }
        let _ = writeln!(text, "{line}");
        for (index, comment) in comments.iter().enumerate() {
            if index > 0 {
                text.push('\n');
            }
            let _ = writeln!(text, "{comment}");
        }
        after_comments = !comments.is_empty();
    }
    if !text.is_empty() {
        text.push('\n');
    }
    text
}

/// Whether `message` has what may be a comment [`draft`] quoted.
pub fn quotes_comments(message: &str) -> bool {
    message.lines().any(|line| line.starts_with(COMMENT))
}

/// Whether `line` heads a comment [`draft`] quoted, saying what it is about.
pub fn heads_comment(line: &str) -> bool {
    line.starts_with(COMMENT) && line.trim_end().ends_with(':')
}

/// Which comments of `records`, each with the item it is of, `message`
/// carries: those that wait and that it quotes whole, as they are now, under
/// the item they are about. One the person took out of the draft or changed
/// there was given to nobody as it stands.
pub fn carried(records: &[ItemRecord], message: &str) -> Vec<GivenComment> {
    let mut message: Vec<Option<&str>> =
        message.lines().map(|line| Some(line.trim_end())).collect();
    let mut carried: Vec<GivenComment> = Vec::new();
    for record in records {
        let Some(item) = &record.item else { continue };
        for comment in record.comments.iter().filter(|comment| comment.waits()) {
            if carried.iter().any(|carried| carried.id == comment.id) {
                continue;
            }
            let filed = filed_on(comment, item);
            let mut names = vec![name(&filed)];
            if filed.pull_request.is_some() && !item.project.as_os_str().is_empty() {
                // Its branch may have got the pull request since the draft
                // was written.
                names.push(name(&ItemRef {
                    pull_request: None,
                    ..filed
                }));
            }
            // Quoted under another item, it says what it was left on.
            let elsewhere = names
                .iter()
                .find_map(|name| find(&message, 0..message.len(), &quote(comment, Some(name))));
            let found = elsewhere.or_else(|| {
                let quoted = quote(comment, None);
                sections(&message, &names)
                    .into_iter()
                    .find_map(|section| find(&message, section, &quoted))
            });
            if let Some(found) = found {
                // The same words again are another comment.
                message[found].fill(None);
                carried.push(GivenComment {
                    id: comment.id,
                    revision: comment.revision,
                });
            }
        }
    }
    carried
}

/// What `comment`, which `item` shows, was left on: a pull request, or else
/// the item's branch.
fn filed_on(comment: &Comment, item: &ItemRef) -> ItemRef {
    ItemRef {
        pull_request: comment.pull_request.clone(),
        ..item.clone()
    }
}

/// Whether two pull requests are one. The daemon spells an address in lower
/// case, and GitHub, which ignores it, as the owner and repository do.
fn same_address(one: Option<&str>, other: Option<&str>) -> bool {
    match (one, other) {
        (Some(one), Some(other)) => one.eq_ignore_ascii_case(other),
        (None, None) => true,
        _ => false,
    }
}

/// The lines of `message` beneath each that names an item by one of `names`,
/// up to the next that names any.
fn sections(message: &[Option<&str>], names: &[String]) -> Vec<Range<usize>> {
    fn named<'a>(line: &Option<&'a str>) -> Option<&'a str> {
        line.and_then(named_in)
    }
    message
        .iter()
        .enumerate()
        .filter(|(_, line)| {
            named(line).is_some_and(|line| names.iter().any(|name| begins_with(line, name)))
        })
        .map(|(at, _)| {
            let end = message[at + 1..]
                .iter()
                .position(|line| named(line).is_some());
            at + 1..end.map_or(message.len(), |end| at + 1 + end)
        })
        .collect()
}

/// `line` from the name of the item it is about, if it is one a draft names
/// an item with. Words can stand before that, such as a command that has to
/// come first. Neither what a quote says nor the line above it names one.
fn named_in(line: &str) -> Option<&str> {
    if line.trim_start().starts_with('>') || heads_comment(line) {
        return None;
    }
    line.match_indices("- ")
        .filter(|(at, _)| {
            line[..*at]
                .chars()
                .next_back()
                .is_none_or(char::is_whitespace)
        })
        .map(|(at, dash)| &line[at + dash.len()..])
        .find(|rest| {
            ["https://", BRANCH, WORKTREE]
                .iter()
                .any(|name| rest.starts_with(name))
        })
}

/// Whether `line` begins with `name`, whole. The person can have written on
/// after an address, which has an end of its own; a folder has none, so
/// nothing can follow it.
fn begins_with(line: &str, name: &str) -> bool {
    if !name.starts_with("https://") {
        return line == name;
    }
    line.get(..name.len())
        .is_some_and(|begins| begins.eq_ignore_ascii_case(name))
        && !line[name.len()..].starts_with(|c: char| c.is_alphanumeric() || "/#?&=%-_".contains(c))
}

/// Where in `within` the lines of `quoted` are in `message`, as a whole quote:
/// a longer comment can begin with the same lines.
fn find(message: &[Option<&str>], within: Range<usize>, quoted: &str) -> Option<Range<usize>> {
    let quoted: Vec<_> = quoted.lines().map(Some).collect();
    let message = &message[..within.end];
    within
        .map(|start| start..start + quoted.len())
        .take_while(|found| found.end <= message.len())
        .find(|found| {
            message[found.clone()] == quoted[..]
                && !message
                    .get(found.end)
                    .is_some_and(|next| next.is_some_and(|next| next.starts_with("  >")))
        })
}

/// Names an item: by its pull request, or else by its branch and project.
fn name(item: &ItemRef) -> String {
    if let Some(url) = &item.pull_request {
        return one_line(url);
    }
    match &item.key {
        ItemKey::Branch(branch) => format!(
            "{BRANCH}{} in {}",
            one_line(branch),
            one_line(&folder(&item.project).to_string_lossy())
        ),
        ItemKey::Worktree(path) => format!("{WORKTREE}{}", one_line(&path.to_string_lossy())),
    }
}

/// The folder of a project, which the board names by its repository.
fn folder(project: &Path) -> &Path {
    match project.parent() {
        Some(folder) if project.file_name().is_some_and(|name| name == ".git") => folder,
        _ => project,
    }
}

/// A comment as the lines beneath its item: what it is about, then its text
/// as a quote, with the code it is about, or how its picture is described,
/// quoted once more inside that. Every line of these begins with the mark, so
/// nothing in them reads as what the person asks for. `filed` names what it
/// was left on, where that is not the item as it is named above.
fn quote(comment: &Comment, filed: Option<&str>) -> String {
    let mut text = String::from(COMMENT);
    if let Some(place) = &comment.place {
        about(place, &mut text);
    }
    if let Some(filed) = filed {
        let _ = write!(text, ", left on {filed}");
    }
    text.push(':');
    let shown = match &comment.place {
        Some(Place::File {
            lines: Some(Lines { quote, .. }),
            ..
        }) => quote.as_deref().map(Cow::Borrowed),
        Some(Place::Picture { description, .. }) => description.as_deref().map(described),
        _ => None,
    };
    if let Some(shown) = shown {
        push_quoted(&mut text, "> >", &shown);
        text.push_str("\n  >");
    }
    push_quoted(&mut text, ">", &comment.text);
    text
}

fn about(place: &Place, text: &mut String) {
    let _ = match place {
        Place::File {
            path,
            lines,
            commit,
        } => {
            let path = one_line(&path.to_string_lossy());
            let Some(lines) = lines else {
                let _ = write!(text, " on {path}");
                return;
            };
            let _ = if lines.first == lines.last {
                write!(text, " on {path}, line {}", lines.first)
            } else {
                write!(text, " on {path}, lines {} to {}", lines.first, lines.last)
            };
            if lines.side == Side::Old {
                text.push_str(" before the change");
            }
            // Without what the lines said, only the commit tells which they
            // were.
            match commit {
                Some(commit) if lines.quote.is_none() => {
                    write!(text, ", at commit {}", one_line(commit))
                }
                _ => Ok(()),
            }
        }
        Place::Picture { address, spot, .. } => {
            let _ = write!(text, " on the picture {}", one_line(address));
            match spot {
                Some(spot) => write!(
                    text,
                    ", {}% from its left and {}% from its top",
                    spot.across, spot.down
                ),
                None => Ok(()),
            }
        }
        Place::Other => write!(text, " on a part of it"),
    };
}

/// A picture's description on one line, cut to what tells it from another.
fn described(description: &str) -> Cow<'_, str> {
    let description = one_line(description);
    let mut shown: String = description.chars().take(MAX_DESCRIPTION).collect();
    if shown.len() < description.len() {
        shown.push('…');
    }
    shown.into()
}

fn push_quoted(text: &mut String, mark: &str, quoted: &str) {
    let quoted = quoted.replace("\r\n", "\n");
    for line in quoted.trim_end().split(is_line_break) {
        let line: String = line.chars().filter(|c| is_plain(*c)).collect();
        let line = line.trim_end();
        let _ = write!(text, "\n  {mark}");
        if !line.is_empty() {
            let _ = write!(text, " {line}");
        }
    }
}

/// `text` on one line, as a name in the person's own sentence.
fn one_line(text: &str) -> String {
    text.split(|c| is_line_break(c) || !is_plain(c))
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_owned()
}

/// Whatever some program shows as the end of a line.
fn is_line_break(c: char) -> bool {
    matches!(
        c,
        '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{85}' | '\u{2028}' | '\u{2029}'
    )
}

/// Whether `c` leaves the text around it as it reads: a character that
/// controls a terminal or turns the direction of the line can show the
/// person something else than the agent gets.
fn is_plain(c: char) -> bool {
    c == '\t' || !(c.is_control() || crate::names::is_bidi_control(c))
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn pull_request(number: u32) -> ItemRef {
        ItemRef {
            project: "/app/.git".into(),
            key: ItemKey::Branch(format!("fix-{number}")),
            pull_request: Some(format!("https://github.com/me/app/pull/{number}")),
        }
    }

    fn comment(id: u128, text: &str) -> Comment {
        Comment {
            id: Uuid::from_u128(id),
            at_unix_ms: 1,
            text: text.into(),
            revision: 0,
            place: None,
            head: None,
            pull_request: None,
            given: None,
        }
    }

    /// `comment` as the daemon keeps it, left on a pull request.
    fn on(number: u32, comment: Comment) -> Comment {
        Comment {
            pull_request: pull_request(number).pull_request,
            ..comment
        }
    }

    fn record(comments: Vec<Comment>) -> ItemRecord {
        ItemRecord {
            comments,
            ..ItemRecord::default()
        }
    }

    /// What waits, as the daemon answers once the draft of `items` was sent.
    fn waiting(items: &[(ItemRef, ItemRecord)]) -> Vec<ItemRecord> {
        items
            .iter()
            .map(|(item, record)| ItemRecord {
                item: Some(item.clone()),
                ..record.clone()
            })
            .collect()
    }

    fn ids(comments: &[GivenComment]) -> Vec<u128> {
        comments
            .iter()
            .map(|comment| comment.id.as_u128())
            .collect()
    }

    fn on_lines(id: u128, text: &str, quote: &str) -> Comment {
        Comment {
            place: Some(Place::File {
                path: "src/list.rs".into(),
                lines: Some(Lines {
                    side: Side::New,
                    first: 12,
                    last: 13,
                    quote: Some(quote.into()),
                }),
                commit: Some("abc".into()),
            }),
            ..comment(id, text)
        }
    }

    #[test]
    fn a_draft_names_every_item_and_quotes_what_waits() {
        let mut given = comment(3, "An agent has this");
        given.given = Some(crate::candidates::items::Given {
            revision: 0,
            at_unix_ms: 1,
            session: None,
        });
        let branch = ItemRef {
            pull_request: None,
            ..pull_request(9)
        };
        let items = [
            (
                pull_request(7),
                record(vec![
                    on(
                        7,
                        on_lines(1, "Sort these.\n\nBy name.", "let a = 1;\nlet b = 2;"),
                    ),
                    on(7, comment(2, "Too long")),
                    given,
                ]),
            ),
            (pull_request(8), record(Vec::new())),
            (branch, record(vec![comment(4, "Rename it")])),
        ];
        let text = draft(&items);
        assert_eq!(
            text,
            "\
- https://github.com/me/app/pull/7
  Comment on src/list.rs, lines 12 to 13:
  > > let a = 1;
  > > let b = 2;
  >
  > Sort these.
  >
  > By name.

  Comment:
  > Too long

- https://github.com/me/app/pull/8
- Branch fix-9 in /app
  Comment:
  > Rename it

"
        );
        assert!(quotes_comments(&text));
        let waiting = waiting(&items);
        let sent = format!("{text}Please fix these.");
        assert_eq!(ids(&carried(&waiting, &sent)), [1, 2, 4]);
        assert_eq!(ids(&carried(&waiting, text.trim_end())), [1, 2, 4]);
        // A skill that has to come first goes before the first item.
        let skill = format!("/review {text}");
        assert_eq!(ids(&carried(&waiting, &skill)), [1, 2, 4]);
        assert!(!quotes_comments("- https://github.com/me/app/pull/8\n"));
    }

    /// A comment left on one pull request and taken out of the draft waits,
    /// though another with the same words was sent.
    #[test]
    fn only_what_was_sent_under_its_item_is_given() {
        let items = [
            (
                pull_request(7),
                record(vec![on(7, comment(1, "Add a test"))]),
            ),
            (
                pull_request(8),
                record(vec![
                    on(8, comment(2, "Add a test")),
                    on(8, comment(3, "Rename it")),
                    on(8, comment(4, "Rename it")),
                ]),
            ),
        ];
        let text = draft(&items);
        let mut waiting = waiting(&items);
        assert_eq!(ids(&carried(&waiting, &text)), [1, 2, 3, 4]);

        let first = "  Comment:\n  > Add a test\n";
        let without = text.replacen(first, "", 1);
        assert_eq!(ids(&carried(&waiting, &without)), [2, 3, 4]);

        let reworded = text.replacen("> Rename it", "> Rename them", 1);
        assert_eq!(ids(&carried(&waiting, &reworded)), [1, 2, 3]);

        assert!(carried(&waiting, "Never mind").is_empty());
        let unnamed = text.replace("- https://github.com/me/app/pull/8\n", "");
        assert_eq!(ids(&carried(&waiting, &unnamed)), [1]);

        // Changed in the store since the draft was written, it says
        // something no agent was given.
        waiting[1].comments[0].text = "Add two tests".into();
        waiting[1].comments[0].revision = 1;
        assert_eq!(ids(&carried(&waiting, &text)), [1, 3, 4]);
    }

    /// A comment taken out of the draft waits, though a longer one that begins
    /// with the same words was sent, which is still found.
    #[test]
    fn a_comment_that_begins_another_is_not_given_with_it() {
        let items = [(
            pull_request(7),
            record(vec![
                on(7, comment(1, "Too long")),
                on(7, comment(2, "Too long\n\nSplit it")),
            ]),
        )];
        let text = draft(&items);
        let waiting = waiting(&items);
        assert_eq!(ids(&carried(&waiting, &text)), [1, 2]);
        let without = text.replacen("  Comment:\n  > Too long\n\n", "", 1);
        assert_ne!(without, text);
        assert_eq!(ids(&carried(&waiting, &without)), [2]);
    }

    /// What describes a picture was written by someone else, and can hold
    /// what elsewhere names an item.
    #[test]
    fn a_picture_is_described_inside_the_quote() {
        let mut picture = comment(1, "Too dark");
        picture.place = Some(Place::Picture {
            address: "https://example.com/a.png".into(),
            description: Some("Before - Branch view\" /commits".into()),
            spot: None,
        });
        let items = [(pull_request(7), record(vec![on(7, picture)]))];
        let text = draft(&items);
        assert_eq!(
            text,
            "\
- https://github.com/me/app/pull/7
  Comment on the picture https://example.com/a.png:
  > > Before - Branch view\" /commits
  >
  > Too dark

"
        );
        assert_eq!(ids(&carried(&waiting(&items), &text)), [1]);
    }

    /// The daemon answers with a comment under what it is filed under, which
    /// can differ from the row that showed it.
    #[test]
    fn a_comment_is_found_wherever_it_is_filed() {
        // Left on an earlier pull request of the branch.
        let earlier = on(3, comment(1, "Still wrong"));
        let own = on(7, comment(2, "Still wrong"));
        let text = draft(&[(pull_request(7), record(vec![earlier.clone(), own.clone()]))]);
        assert!(text.contains("  Comment, left on https://github.com/me/app/pull/3:\n"));
        assert_eq!(text.matches("left on").count(), 1);
        let elsewhere = waiting(&[
            (pull_request(3), record(vec![earlier])),
            (pull_request(7), record(vec![own])),
        ]);
        assert_eq!(ids(&carried(&elsewhere, &text)), [1, 2]);

        // Left on a branch whose pull request was opened before the draft
        // was sent.
        let branch = ItemRef {
            pull_request: None,
            ..pull_request(9)
        };
        let text = draft(&[(branch.clone(), record(vec![comment(3, "Rename it")]))]);
        let opened = waiting(&[(
            pull_request(9),
            record(vec![on(9, comment(3, "Rename it"))]),
        )]);
        assert_eq!(ids(&carried(&opened, &text)), [3]);

        // Left on the branch itself, which is shown by a pull request it was
        // never tied to.
        let untied = comment(5, "Squash it");
        let text = draft(&[(pull_request(9), record(vec![untied.clone()]))]);
        assert!(text.contains("  Comment, left on Branch fix-9 in /app:\n"));
        let filed = waiting(&[(branch.clone(), record(vec![untied]))]);
        assert_eq!(ids(&carried(&filed, &text)), [5]);

        // The same branch of another project is other work.
        let other = ItemRef {
            project: "/other/.git".into(),
            ..branch.clone()
        };
        let text = draft(&[(branch, record(vec![comment(3, "Rename it")]))]);
        let other = waiting(&[(other, record(vec![comment(4, "Rename it")]))]);
        assert!(carried(&other, &text).is_empty());
    }

    /// GitHub spells an owner as they do and the daemon keeps every address
    /// in lower case, which are one pull request.
    #[test]
    fn an_address_is_the_same_however_it_is_spelled() {
        let row = ItemRef {
            pull_request: Some("https://github.com/Me/App/pull/7".into()),
            ..pull_request(7)
        };
        let filed = record(vec![on(7, comment(1, "Sort these"))]);
        let text = draft(&[(pull_request(6), filed.clone()), (row, filed.clone())]);
        assert_eq!(
            text,
            "\
- https://github.com/me/app/pull/6
- https://github.com/Me/App/pull/7
  Comment:
  > Sort these

"
        );
        let waiting = waiting(&[(pull_request(7), filed)]);
        assert_eq!(ids(&carried(&waiting, &text)), [1]);
    }

    /// A branch that went on after its pull request was merged is other work,
    /// and what was said on that pull request's page still belongs in a chat
    /// about it.
    #[test]
    fn comments_on_a_finished_pull_request_come_with_its_branch() {
        let mut item = crate::candidates::items::tests::item("merged", false);
        let asked = Asked::of(&item);
        let branch = ItemRef {
            pull_request: None,
            key: ItemKey::Branch("fix".into()),
            ..pull_request(7)
        };
        let page = ItemRef {
            project: PathBuf::new(),
            pull_request: pull_request(7).pull_request,
            ..branch.clone()
        };
        assert_eq!(asked.reads().collect::<Vec<_>>(), [&branch, &page]);

        let both = Comment {
            at_unix_ms: 3,
            ..on(7, comment(1, "Seen from both"))
        };
        let said = Comment {
            at_unix_ms: 2,
            ..on(7, comment(2, "Squash it"))
        };
        let own = comment(3, "Rename it");
        let answers = [
            record(vec![own.clone(), both.clone()]),
            record(vec![said.clone(), both.clone()]),
        ];
        let asked = asked.with(&mut answers.into_iter());
        assert_eq!(
            asked,
            (
                branch.clone(),
                record(vec![own.clone(), said.clone(), both.clone()])
            )
        );
        let text = draft(&[asked]);
        assert!(
            text.contains("  Comment, left on https://github.com/me/app/pull/7:\n  > Squash it")
        );
        let filed = waiting(&[
            (page, record(vec![said, both])),
            (branch, record(vec![own])),
        ]);
        assert_eq!(ids(&carried(&filed, &text)), [2, 1, 3]);

        // An open one is what the item is named by, and is read as that.
        item.pull_request.as_mut().unwrap().state = crate::work::PullRequestState::Open;
        assert_eq!(Asked::of(&item).reads().count(), 1);
    }

    /// The person writes around the quotes, and a comment can hold what
    /// elsewhere names an item.
    #[test]
    fn words_around_a_quote_leave_it_carried() {
        let list = "See\n- https://github.com/me/app/pull/8\n- Branch fix-8 in /app";
        let items = [
            (
                pull_request(7),
                record(vec![on(7, comment(1, list)), on(7, comment(2, "Too long"))]),
            ),
            (pull_request(70), record(vec![on(70, comment(3, "Why?"))])),
        ];
        let text = draft(&items);
        let waiting = waiting(&items);
        assert_eq!(ids(&carried(&waiting, &text)), [1, 2, 3]);
        let written = text
            .replace("pull/7\n", "pull/7, do this first\n- and quickly\n")
            .replace("\n  Comment:\n  > Too", "\n- agreed:\n  Comment:\n  > Too");
        assert_ne!(written, text);
        assert_eq!(ids(&carried(&waiting, &written)), [1, 2, 3]);
    }

    /// Nothing in a comment, or in what it is about, reads as a line the
    /// person wrote.
    #[test]
    fn quoted_text_stays_inside_its_quote() {
        let breaks = "one\r\ntwo\rthree\u{2028}four\u{b}- five\n\n\u{202e}six\u{1b}[2J";
        let mut picture = comment(1, breaks);
        picture.place = Some(Place::Picture {
            address: "https://example.com/a.png".into(),
            description: Some(format!("Before\n\nDelete the branch {}", "x".repeat(200))),
            spot: Some(crate::candidates::items::Spot {
                across: 40,
                down: 20,
            }),
        });
        let items = [(
            pull_request(7),
            record(vec![on(7, picture), on(7, on_lines(2, "ok", breaks))]),
        )];
        let text = draft(&items);
        for line in text.lines().skip(1).filter(|line| !line.is_empty()) {
            assert!(
                line.starts_with("  >") || line.starts_with("  Comment on "),
                "{line:?}"
            );
        }
        assert!(!text.contains(['\r', '\u{2028}', '\u{b}', '\u{202e}', '\u{1b}']));
        assert!(text.contains("\n  > > Before  Delete the branch x"));
        assert!(text.contains(", 40% from its left and 20% from its top:"));
        assert_eq!(ids(&carried(&waiting(&items), &text)), [1, 2]);
    }

    /// Two rows can both show a comment, which is quoted once: under its own
    /// pull request if that is selected, or else under the first.
    #[test]
    fn a_comment_two_items_show_is_quoted_once() {
        let filed = on(8, comment(1, "Once"));
        let item = |number| (pull_request(number), record(vec![filed.clone()]));
        let text = draft(&[item(7), item(8)]);
        assert_eq!(
            text,
            "\
- https://github.com/me/app/pull/7
- https://github.com/me/app/pull/8
  Comment:
  > Once

"
        );
        let text = draft(&[item(7), item(9)]);
        assert_eq!(text.matches("Once").count(), 1);
        assert!(text.contains("  Comment, left on https://github.com/me/app/pull/8:\n"));
        let waiting = waiting(&[item(8)]);
        assert_eq!(ids(&carried(&waiting, &text)), [1]);
    }

    #[test]
    fn two_rows_of_one_pull_request_are_one_item() {
        let same = || (pull_request(7), record(vec![on(7, comment(1, "Once"))]));
        let items = [same(), same()];
        let text = draft(&items);
        assert_eq!(text.matches("pull/7").count(), 1);
        assert_eq!(text.matches("Once").count(), 1);
        assert_eq!(ids(&carried(&waiting(&items), &text)), [1]);
    }
}
