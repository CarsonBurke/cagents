//! `cagents work comments`: what the person said about branches and pull
//! requests and keeps for later; see [`cagents::candidates::items`].

use super::*;
use cagents::candidates::{
    MAX_TEXT_BYTES,
    items::{Comment, ItemRecord, ItemRef, ItemRequest, Place},
};
use std::fmt::Write as _;
use uuid::Uuid;

pub(super) fn execute(
    command: Option<WorkCommentsCommand>,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    let mut daemon = Daemon::connect(context, command.is_some())?;
    let (name, records, human) = match command {
        None => {
            let records = daemon.commented(context)?;
            let human = human(&records, cagents::chat::now_ms().unwrap_or_default());
            return Ok(CommandOutput {
                command: "work.comments",
                data: json!({ "items": records }),
                human,
            });
        }
        Some(WorkCommentsCommand::Add {
            item,
            message,
            project,
        }) => {
            let text = read(message)?;
            let request = Request::Board {
                scope: daemon.scope(project)?,
                fresh: false,
            };
            let Response::Board(board) = daemon.send(request, BOARD_TIMEOUT)? else {
                return Err(AppError::new("work", "Unexpected Work board response"));
            };
            let card = named(&board.items, &item_argument(item))?;
            let label = super::super::format::plain(&card.label());
            let request = ItemRequest::Comment {
                item: ItemRef::of(card),
                id: Uuid::new_v4(),
                text,
                place: None,
            };
            (
                "work.comments.add",
                daemon.items(context, request)?,
                format!("Kept a comment on {label}"),
            )
        }
        Some(WorkCommentsCommand::Edit { id, message }) => {
            let text = read(message)?;
            let (item, comment) = one(daemon.commented(context)?, &id)?;
            let request = ItemRequest::Reword {
                item,
                id: comment.id,
                revision: comment.revision,
                text,
            };
            (
                "work.comments.edit",
                daemon.items(context, request)?,
                "Changed the comment".to_owned(),
            )
        }
        Some(WorkCommentsCommand::Remove { id }) => {
            let (item, comment) = one(daemon.commented(context)?, &id)?;
            let request = ItemRequest::Remove {
                item,
                id: comment.id,
                revision: comment.revision,
            };
            (
                "work.comments.remove",
                daemon.items(context, request)?,
                "Removed the comment".to_owned(),
            )
        }
    };
    Ok(CommandOutput {
        command: name,
        data: json!({ "item": records.first() }),
        human,
    })
}

fn read(message: cagents::control::grammar::messages::MessageArgs) -> Result<String, AppError> {
    super::super::agents::read_text(
        message.text,
        message.file,
        "work_comment",
        "Give a comment or --file FILE",
        MAX_TEXT_BYTES,
    )
}

impl Daemon {
    fn items(
        &mut self,
        context: &ServiceRequestContext,
        request: ItemRequest,
    ) -> Result<Vec<ItemRecord>, AppError> {
        self.client
            .candidate_items(context.authority.clone(), request)
            .map_err(protocol_error)?
            .ok_or_else(|| {
                AppError::new(
                    "work_comments_unsupported",
                    "The running daemon can't keep comments yet. Update cagents there first.",
                )
            })
    }

    /// Every item that has comments that wait, with them.
    fn commented(&mut self, context: &ServiceRequestContext) -> Result<Vec<ItemRecord>, AppError> {
        let mut records: Vec<ItemRecord> = Vec::new();
        loop {
            let after = records.last().and_then(|record| record.item.clone());
            let more = self.items(context, ItemRequest::Waiting { after })?;
            if more.is_empty() {
                return Ok(records);
            }
            records.extend(more);
        }
    }
}

/// The one card `name` stands for: by its branch, its worktree's path, or its
/// pull request's number or address.
fn named<'a>(items: &'a [Item], name: &str) -> Result<&'a Item, AppError> {
    let number = name.strip_prefix('#').unwrap_or(name).parse::<u64>().ok();
    let is_named = |item: &&Item| {
        let its_branch = item.branch.as_deref() == Some(name);
        let its_path = item
            .worktree
            .as_ref()
            .is_some_and(|worktree| worktree.path == Path::new(name));
        let its_pull_request = item.pull_request.as_ref().is_some_and(|pull_request| {
            number == Some(pull_request.number)
                || pull_request
                    .url
                    .eq_ignore_ascii_case(name.trim_end_matches('/'))
        });
        its_branch || its_path || its_pull_request
    };
    let mut found = items.iter().filter(is_named);
    match (found.next(), found.next()) {
        (Some(item), None) => Ok(item),
        (None, _) => Err(AppError::new(
            "work",
            format!("No card on the board is named {name}. `cagents work` lists them."),
        )),
        (Some(_), Some(_)) => Err(AppError::new(
            "work",
            format!("Several cards are named {name}. Choose one with --project or its worktree."),
        )),
    }
}

/// The comment whose ID starts with `id`, and the item it is filed under.
fn one(records: Vec<ItemRecord>, id: &str) -> Result<(ItemRef, Comment), AppError> {
    let wanted = id.to_ascii_lowercase();
    let mut found = records.into_iter().flat_map(|record| {
        let ItemRecord { item, comments, .. } = record;
        comments
            .into_iter()
            .filter_map(move |comment| Some((item.clone()?, comment)))
    });
    let mut matching = found
        .by_ref()
        .filter(|(_, comment)| comment.id.to_string().starts_with(&wanted));
    match (matching.next(), matching.next()) {
        (Some(comment), None) if !wanted.is_empty() => Ok(comment),
        (None, _) => Err(AppError::new(
            "work",
            format!("No comment has the ID {id}. `cagents work comments` lists them."),
        )),
        _ => Err(AppError::new(
            "work",
            format!("Several comments' IDs start with {id}. Give more of it."),
        )),
    }
}

fn human(records: &[ItemRecord], now_ms: u64) -> String {
    use super::super::format::{abbreviation, plain, prefix, relative_time, visible};

    let ids: Vec<_> = records
        .iter()
        .flat_map(|record| &record.comments)
        .map(|comment| comment.id.to_string())
        .collect();
    let digits = abbreviation(ids.iter().map(String::as_str));
    let mut ids = ids.iter();
    let mut out = String::new();
    for record in records {
        if !out.is_empty() {
            out.push('\n');
        }
        let name = record.item.as_ref().map(item_name).unwrap_or_default();
        let _ = writeln!(out, "{}", plain(&name));
        for comment in &record.comments {
            let id = ids.next().map_or("", |id| prefix(id, digits));
            let age = relative_time(comment.at_unix_ms, now_ms);
            let _ = write!(out, "  {id}  {age}");
            if let Some(place) = comment.place.as_ref().map(place_name) {
                let _ = write!(out, "  {}", plain(&place));
            }
            out.push('\n');
            for line in comment.text.lines() {
                let _ = writeln!(out, "    {}", visible(line));
            }
        }
    }
    if out.is_empty() {
        out.push_str("No comments");
    }
    out.truncate(out.trim_end().len());
    out
}

fn item_name(item: &ItemRef) -> String {
    let name = match &item.key {
        ItemKey::Branch(identity) => {
            cagents::work::branch_display(&cagents::work::branch_name(identity))
        }
        ItemKey::Worktree(path) => path.display().to_string(),
    };
    match &item.pull_request {
        Some(pull_request) => format!("{name}  {pull_request}"),
        None => format!("{name}  {}", item.project.display()),
    }
}

fn place_name(place: &Place) -> String {
    match place {
        Place::File { path, lines, .. } => match lines {
            Some(lines) if lines.first == lines.last => {
                format!("{}:{}", path.display(), lines.first)
            }
            Some(lines) => format!("{}:{}-{}", path.display(), lines.first, lines.last),
            None => path.display().to_string(),
        },
        Place::Picture {
            address,
            description,
            ..
        } => description.clone().unwrap_or_else(|| address.clone()),
        Place::Other => "somewhere this version can't show".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cagents::candidates::items::{Lines, Side};

    fn comment(id: u128, text: &str, place: Option<Place>) -> Comment {
        Comment {
            id: Uuid::from_u128(id),
            at_unix_ms: 0,
            text: text.into(),
            revision: 0,
            place,
            earlier_pull_request: None,
            given: None,
        }
    }

    fn records() -> Vec<ItemRecord> {
        let item = |branch: &str, pull_request: Option<&str>| ItemRef {
            project: "/app/.git".into(),
            key: ItemKey::Branch(branch.into()),
            pull_request: pull_request.map(str::to_owned),
            worktree: None,
        };
        let lines = |first, last| {
            Some(Place::File {
                path: "src/a.rs".into(),
                lines: Some(Lines {
                    side: Side::New,
                    first,
                    last,
                    quote: None,
                }),
                commit: None,
            })
        };
        vec![
            ItemRecord {
                item: Some(item("fix", Some("https://github.com/me/app/pull/7"))),
                seen: None,
                comments: vec![
                    comment(1 << 120, "Why?\nIt was fine", lines(3, 4)),
                    comment(2 << 120, "\u{1b}[31mred", lines(5, 5)),
                ],
            },
            ItemRecord {
                item: Some(item("other", None)),
                seen: None,
                comments: vec![comment((2 << 120) + 1, "Later", None)],
            },
        ]
    }

    #[test]
    fn comments_are_listed_under_their_work() {
        let shown = human(&records(), 60_000);
        let lines: Vec<_> = shown.lines().collect();
        assert_eq!(lines[0], "fix  https://github.com/me/app/pull/7");
        assert!(lines[1].starts_with("  01"), "{shown}");
        assert!(lines[1].ends_with("  src/a.rs:3-4"), "{shown}");
        assert_eq!(lines[2..4], ["    Why?", "    It was fine"]);
        assert!(lines[4].ends_with("  src/a.rs:5"), "{shown}");
        assert!(!shown.contains('\u{1b}'), "{shown}");
        assert_eq!(lines[7], "other  /app/.git");
        assert_eq!(human(&[], 0), "No comments");
    }

    #[test]
    fn a_comment_is_found_by_the_start_of_its_id() {
        let found = |id: &str| one(records(), id).map(|(item, comment)| (item.key, comment.text));
        let (key, text) = found("01").unwrap();
        assert_eq!(key, ItemKey::Branch("fix".into()));
        assert_eq!(text, "Why?\nIt was fine");
        assert!(found("02").is_err(), "two start with it");
        let whole = Uuid::from_u128((2 << 120) + 1).to_string();
        assert_eq!(found(&whole.to_uppercase()).unwrap().1, "Later");
        assert!(found("03").is_err());
        assert!(found("").is_err());
    }

    #[test]
    fn a_card_is_named_by_its_branch_worktree_or_pull_request() {
        let card = super::super::tests::item();
        let items = [card.clone()];
        for name in [
            "fix/main-12-login",
            "/repo/.worktrees/login",
            "42",
            "#42",
            "https://github.com/Me/Repo/pull/42/",
        ] {
            assert_eq!(named(&items, name).unwrap().key, card.key, "{name}");
        }
        assert!(named(&items, "43").is_err());
        assert!(named(&[card.clone(), card], "42").is_err());
    }
}
