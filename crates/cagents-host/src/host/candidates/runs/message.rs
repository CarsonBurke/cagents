//! What the agent of a run is told: the person's prompt, then a list of the
//! items with the comments left on them. What to do with them is for the
//! person to say, so nothing here does.

use std::path::Path;

use crate::{
    candidates::items::{Comment, ItemRef, Lines, Place, Side, Spot},
    github_identity::PullRequestKey,
    work::{ItemKey, branch_display, branch_name},
    workspace_model::{channel_title, channel_title_from_prompt, shorten},
};

/// How much of a title says what was asked, in characters, so that there is
/// room for which candidates.
const MAX_ASKED: usize = 32;

pub(super) struct Entry<'a> {
    pub(super) item: &'a ItemRef,
    /// The folder its branch is checked out in, where there is one.
    pub(super) folder: Option<&'a Path>,
    /// Its newest commit. A comment on the lines of another one says which.
    pub(super) head: Option<&'a str>,
    pub(super) comments: &'a [Comment],
}

/// The prompt comes first and unchanged, as a command is only recognised at
/// the start.
pub(super) fn message(prompt: &str, list: &str) -> String {
    if prompt.trim().is_empty() {
        list.to_owned()
    } else {
        format!("{prompt}\n\n{list}")
    }
}

pub(super) fn list(entries: &[Entry<'_>]) -> String {
    let mut lines = Vec::new();
    for entry in entries {
        lines.push(format!("- {}", name(entry)));
        let pull_request = entry.item.pull_request.as_deref().and_then(canonical);
        for comment in entry.comments {
            add_comment(&mut lines, comment, pull_request.as_deref(), entry.head);
        }
    }
    lines.join("\n")
}

/// What the conversation is called: what was asked, and of `which`
/// candidates.
pub(super) fn title(prompt: &str, which: &str) -> Option<String> {
    let asked = channel_title_from_prompt(prompt).or_else(|| {
        let mut lines = prompt.lines().map(str::trim);
        let line = lines.find(|line| !line.is_empty())?;
        // A command says what it does without its marker.
        Some(line.trim_start_matches(['/', '$']).to_owned())
    });
    channel_title(&match asked {
        Some(asked) => format!("{}, {which}", shorten(asked, MAX_ASKED)),
        None => which.to_owned(),
    })
}

fn name(entry: &Entry<'_>) -> String {
    let work = match (&entry.item.pull_request, &entry.item.key) {
        (Some(url), _) => url.clone(),
        (None, ItemKey::Branch(identity)) => {
            format!("Branch {}", branch_display(&branch_name(identity)))
        }
        (None, ItemKey::Worktree(path)) => return path.display().to_string(),
    };
    match entry.folder {
        Some(folder) => format!("{work}, checked out in {}", folder.display()),
        None => work,
    }
}

fn add_comment(
    lines: &mut Vec<String>,
    comment: &Comment,
    pull_request: Option<&str>,
    head: Option<&str>,
) {
    let place = comment.place.as_ref();
    let quote = match place {
        Some(Place::File {
            lines: Some(Lines { quote, .. }),
            ..
        }) => quote.as_deref().filter(|quote| !quote.trim().is_empty()),
        _ => None,
    };
    let mut text = comment.text.trim().lines();
    let first = text.next().unwrap_or_default();
    let earlier = comment
        .pull_request
        .as_deref()
        .filter(|filed_under| canonical(filed_under).as_deref() != pull_request);
    let about: Vec<_> = place
        .and_then(|place| place_name(place, head))
        .into_iter()
        .chain(earlier.map(|earlier| format!("on {earlier}")))
        .collect();
    let about = (!about.is_empty()).then(|| about.join(", "));
    match (about, quote) {
        (Some(about), Some(quote)) => {
            lines.push(format!("  - {about}"));
            lines.extend(quote.lines().map(|line| indented(&format!("> {line}"))));
            // Without it, Markdown takes the comment for more of the quote.
            lines.push(String::new());
            lines.push(indented(first));
        }
        (Some(about), None) => lines.push(format!("  - {about}: {first}")),
        (None, _) => lines.push(format!("  - {first}")),
    }
    lines.extend(text.map(indented));
}

/// The pull request at `address`, however that is written.
fn canonical(address: &str) -> Option<String> {
    Some(PullRequestKey::from_url(address).ok()?.canonical())
}

fn indented(line: &str) -> String {
    format!("    {line}").trim_end().to_owned()
}

fn place_name(place: &Place, head: Option<&str>) -> Option<String> {
    match place {
        Place::File {
            path,
            lines,
            commit,
        } => {
            let mut name = path.display().to_string();
            if let Some(lines) = lines {
                name += &format!(":{}", lines.first);
                if lines.last > lines.first {
                    name += &format!("-{}", lines.last);
                }
                if lines.side == Side::Old {
                    name += " before the change";
                }
            }
            if let Some(commit) = commit.as_deref()
                && Some(commit) != head
            {
                name += &format!(" at {}", commit.get(..10).unwrap_or(commit));
            }
            Some(name)
        }
        Place::Picture {
            address,
            description,
            spot,
        } => {
            let mut name = "picture ".to_owned();
            if let Some(description) = description.as_deref().and_then(channel_title) {
                name += &format!("“{description}” ");
            }
            name += &format!("<{address}>");
            if let Some(Spot { across, down }) = spot {
                name += &format!(", {across}% across and {down}% down");
            }
            Some(name)
        }
        Place::Other => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn item(key: ItemKey, pull_request: Option<&str>) -> ItemRef {
        ItemRef {
            project: "/me/app/.git".into(),
            key,
            pull_request: pull_request.map(Into::into),
        }
    }

    fn branch(name: &str) -> ItemRef {
        item(ItemKey::Branch(name.into()), None)
    }

    fn comment(text: &str, place: Option<Place>) -> Comment {
        Comment {
            id: Uuid::nil(),
            at_unix_ms: 1,
            text: text.into(),
            revision: 0,
            place,
            head: None,
            pull_request: None,
            given: None,
        }
    }

    fn place(lines: Option<Lines>, commit: Option<&str>) -> Option<Place> {
        Some(Place::File {
            path: "src/quota.rs".into(),
            lines,
            commit: commit.map(Into::into),
        })
    }

    fn picture(description: Option<&str>, spot: Option<Spot>) -> Option<Place> {
        Some(Place::Picture {
            address: "https://github.com/after.png".into(),
            description: description.map(Into::into),
            spot,
        })
    }

    fn lines(side: Side, first: u32, last: u32, quote: Option<&str>) -> Option<Lines> {
        Some(Lines {
            side,
            first,
            last,
            quote: quote.map(Into::into),
        })
    }

    #[test]
    fn an_agent_gets_the_prompt_and_then_every_item_with_its_comments() {
        let pull_request = item(
            ItemKey::Branch("fix-login".into()),
            Some("https://github.com/me/app/pull/7"),
        );
        let worktree = item(ItemKey::Worktree("/me/app/detached".into()), None);
        let (tidy, old) = (branch("tidy"), branch("old-idea"));
        let head = "a".repeat(40);
        let comments = [
            comment(
                "This clamps twice.\n\nOnce is enough.\n",
                place(
                    lines(
                        Side::New,
                        41,
                        42,
                        Some("let left = left.max(0);\n\nlet left = left.max(0);\n"),
                    ),
                    Some(&head),
                ),
            ),
            comment("  Rename the flag.", None),
        ];
        let entry = |item, folder: Option<&'static str>, comments| Entry {
            item,
            folder: folder.map(Path::new),
            head: Some(&head),
            comments,
        };
        let list = list(&[
            entry(&pull_request, Some("/me/app/fix-login"), &comments),
            entry(&tidy, Some("/me/app"), &[]),
            entry(&old, None, &comments[1..]),
            entry(&worktree, Some("/me/app/detached"), &[]),
        ]);
        let expected = "\
- https://github.com/me/app/pull/7, checked out in /me/app/fix-login
  - src/quota.rs:41-42
    > let left = left.max(0);
    >
    > let left = left.max(0);

    This clamps twice.

    Once is enough.
  - Rename the flag.
- Branch tidy, checked out in /me/app
- Branch old-idea
  - Rename the flag.
- /me/app/detached";
        assert_eq!(list, expected);
        assert_eq!(
            message("/steward-pr", &list),
            format!("/steward-pr\n\n{expected}")
        );
        assert_eq!(message(" \n", &list), expected);
    }

    #[test]
    fn a_comment_says_what_it_is_on() {
        let head = "a".repeat(40);
        let earlier = "b".repeat(40);
        let spot = Some(Spot {
            across: 62,
            down: 30,
        });
        for (place, expected) in [
            (place(None, None), "src/quota.rs: "),
            (
                place(lines(Side::New, 4, 4, None), Some(&head)),
                "src/quota.rs:4: ",
            ),
            (
                place(lines(Side::New, 4, 6, None), Some(&earlier)),
                "src/quota.rs:4-6 at bbbbbbbbbb: ",
            ),
            (
                place(lines(Side::Old, 4, 4, Some(" \n")), None),
                "src/quota.rs:4 before the change: ",
            ),
            (
                picture(Some("After:\n narrow window"), spot),
                "picture “After: narrow window” <https://github.com/after.png>, \
                 62% across and 30% down: ",
            ),
            (
                picture(Some(" "), None),
                "picture <https://github.com/after.png>: ",
            ),
            (Some(Place::Other), ""),
        ] {
            let item = branch("fix");
            let list = list(&[Entry {
                item: &item,
                folder: None,
                head: Some(&head),
                comments: &[comment("Why?\nIt was fine.", place)],
            }]);
            assert_eq!(
                list,
                format!("- Branch fix\n  - {expected}Why?\n    It was fine.")
            );
        }

        let earlier = |place| Comment {
            pull_request: Some("https://github.com/me/app/pull/6".into()),
            ..comment("Why?", place)
        };
        let list = list(&[Entry {
            item: &branch("fix"),
            folder: None,
            head: Some(&head),
            comments: &[earlier(None), earlier(place(None, None))],
        }]);
        let expected = "\
- Branch fix
  - on https://github.com/me/app/pull/6: Why?
  - src/quota.rs, on https://github.com/me/app/pull/6: Why?";
        assert_eq!(list, expected);
    }

    #[test]
    fn a_conversation_is_called_by_what_was_asked_of_which_candidates() {
        for (prompt, title_of) in [
            ("/steward-pr", "steward-pr, 3 candidates"),
            ("\n$steward-pr\n", "steward-pr, 3 candidates"),
            (
                "Check whether these still apply. Close the ones that don't.",
                "Check whether these still…, 3 candidates",
            ),
            (" ", "3 candidates"),
        ] {
            assert_eq!(
                title(prompt, "3 candidates").as_deref(),
                Some(title_of),
                "{prompt}"
            );
        }
        let long = title("/steward-pr", &"Fix the login ".repeat(20)).unwrap();
        assert!(long.chars().count() <= 80, "{long}");
    }
}
