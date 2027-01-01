//! `cagents work comments`: what the person, or an agent with Full approvals,
//! said about branches and pull requests for later; see [`cagents::candidates::items`].

use super::*;
use cagents::{
    candidates::{
        MAX_TEXT_BYTES,
        items::{Comment, ItemRecord, ItemRef, ItemRequest, Place},
    },
    model::id_prefix,
};
use std::fmt::Write as _;
use uuid::Uuid;

pub(super) fn execute(
    command: Option<WorkCommentsCommand>,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    let (name, id, records, human) = match command {
        None => {
            let records = Daemon::connect(context, false)?.commented(context)?;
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
            let mut daemon = Daemon::connect(context, true)?;
            let request = Request::Board {
                scope: daemon.scope(project)?,
                fresh: false,
            };
            let Response::Board(board) = daemon.send(request, BOARD_TIMEOUT)? else {
                return Err(AppError::new("work", "Unexpected Work board response"));
            };
            let (item, head, label) = subject(&board.items, &item_argument(item))?;
            let id = Uuid::new_v4();
            let request = ItemRequest::Comment {
                item,
                id,
                text,
                place: None,
                head,
            };
            (
                "work.comments.add",
                id,
                daemon.items(context, request)?,
                format!("Kept comment {id} on {label}"),
            )
        }
        Some(WorkCommentsCommand::Edit { id, message }) => {
            let text = read(message)?;
            let mut daemon = Daemon::connect(context, true)?;
            let (item, comment) = one(daemon.commented(context)?, &id)?;
            let request = ItemRequest::Reword {
                item,
                id: comment.id,
                revision: comment.revision,
                text,
            };
            (
                "work.comments.edit",
                comment.id,
                daemon.items(context, request)?,
                "Changed the comment".to_owned(),
            )
        }
        Some(WorkCommentsCommand::Remove { id }) => {
            let mut daemon = Daemon::connect(context, true)?;
            let (item, comment) = one(daemon.commented(context)?, &id)?;
            let request = ItemRequest::Remove {
                item,
                id: comment.id,
                revision: comment.revision,
            };
            (
                "work.comments.remove",
                comment.id,
                daemon.items(context, request)?,
                "Removed the comment".to_owned(),
            )
        }
    };
    Ok(CommandOutput {
        command: name,
        data: json!({ "id": id, "item": records.first() }),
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
                    "The running background service can't keep comments yet. Update cagents there first.",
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
                return Ok(by_pull_request(records));
            }
            records.extend(more);
        }
    }
}

/// Joins the records of one pull request, whose comments are kept apart when
/// some were left on its page and others from the board.
fn by_pull_request(records: Vec<ItemRecord>) -> Vec<ItemRecord> {
    let its_pull_request = |record: &ItemRecord| {
        record
            .item
            .as_ref()
            .and_then(|item| item.pull_request.clone())
    };
    let mut joined: Vec<ItemRecord> = Vec::new();
    for record in records {
        let pull_request = its_pull_request(&record);
        let same = joined
            .iter_mut()
            .find(|other| pull_request.is_some() && its_pull_request(other) == pull_request);
        match same {
            Some(same) => {
                same.comments.extend(record.comments);
                same.comments.sort_by_key(|comment| comment.at_unix_ms);
            }
            None => joined.push(record),
        }
    }
    joined
}

/// What a comment on `name` is about, the commit that is at, and what to call
/// it. A pull request's number or address means that one itself, even once its
/// branch went on to other work.
fn subject(items: &[Item], name: &str) -> Result<(ItemRef, Option<String>, String), AppError> {
    let card = named(items, name)?;
    let its_pull_request = card
        .pull_request
        .as_ref()
        .filter(|pull_request| names_pull_request(name, pull_request));
    Ok(match its_pull_request {
        Some(pull_request) => (
            ItemRef {
                project: PathBuf::new(),
                key: card.key.clone(),
                pull_request: Some(pull_request.url.clone()),
            },
            Some(pull_request.head_oid.clone()),
            pull_request.url.clone(),
        ),
        None => (
            ItemRef::of(card),
            card.head.as_ref().map(|head| head.oid.clone()),
            super::super::format::plain(&card.label()),
        ),
    })
}

fn names_pull_request(name: &str, pull_request: &cagents::work::PullRequest) -> bool {
    let number = name.strip_prefix('#').unwrap_or(name).parse().ok();
    number == Some(pull_request.number)
        || pull_request
            .url
            .eq_ignore_ascii_case(name.trim_end_matches('/'))
}

/// The one card `name` stands for: by its name on the board, its branch, its
/// worktree's path, or its pull request's number or address.
pub(super) fn named<'a>(items: &'a [Item], name: &str) -> Result<&'a Item, AppError> {
    let is_named = |item: &&Item| {
        let its_branch = match &item.key {
            // Another pull request from a branch of this name has a card of
            // its own, whose key adds the number.
            ItemKey::Branch(identity) => {
                cagents::work::branch_display(&cagents::work::branch_name(identity)) == name
            }
            ItemKey::Worktree(_) => item.branch.as_deref() == Some(name),
        };
        let its_path = item
            .worktree
            .as_ref()
            .is_some_and(|worktree| worktree.path == Path::new(name));
        let its_pull_request = item
            .pull_request
            .as_ref()
            .is_some_and(|pull_request| names_pull_request(name, pull_request));
        its_branch || its_path || its_pull_request
    };
    let mut found = items.iter().filter(is_named);
    match (found.next(), found.next()) {
        (Some(item), None) => Ok(item),
        (None, _) => Err(AppError::new(
            "work",
            format!(
                "No card on the board is named {name}. `{} work` lists them.",
                super::super::format::program()
            ),
        )),
        (Some(_), Some(_)) => Err(AppError::new(
            "work",
            format!("Several cards are named {name}. Choose one with --project or its worktree."),
        )),
    }
}

/// The comment whose ID starts with `id`, and the item it is filed under.
fn one(records: Vec<ItemRecord>, id: &str) -> Result<(ItemRef, Comment), AppError> {
    let prefix = id_prefix(id);
    let found = records.into_iter().flat_map(|record| {
        let ItemRecord { item, comments, .. } = record;
        comments
            .into_iter()
            .filter_map(move |comment| Some((item.clone()?, comment)))
    });
    let mut matching = found.filter(|(_, comment)| {
        prefix
            .as_deref()
            .is_some_and(|prefix| comment.id.to_string().starts_with(prefix))
    });
    match (matching.next(), matching.next()) {
        (Some(comment), None) => Ok(comment),
        (None, _) => Err(AppError::new(
            "work",
            format!(
                "No comment that waits has the ID {id}. `{} work comments` lists them.",
                super::super::format::program()
            ),
        )),
        _ => Err(AppError::new(
            "work",
            format!("Several comments' IDs start with {id}. Give more of it."),
        )),
    }
}

fn human(records: &[ItemRecord], now_ms: u64) -> String {
    use super::super::{
        format::{abbreviation, plain, prefix, relative_time},
        messages::printable,
    };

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
            if let Some(session) = comment.by {
                let _ = write!(out, "  from session {session}");
            }
            out.push('\n');
            for line in comment.text.lines() {
                let _ = writeln!(out, "    {}", printable(line));
            }
        }
    }
    if out.is_empty() {
        out.push_str("No comments");
    }
    out.truncate(out.trim_end().len());
    out
}

pub(super) fn item_name(item: &ItemRef) -> String {
    let name = match &item.key {
        ItemKey::Branch(identity) => {
            cagents::work::branch_display(&cagents::work::branch_name(identity))
        }
        ItemKey::Worktree(path) => path.display().to_string(),
    };
    match &item.pull_request {
        Some(pull_request) => format!("{name}  {pull_request}"),
        None => format!(
            "{name}  {}",
            super::super::format::project_folder(&item.project).display()
        ),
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
            head: None,
            by: None,
            pull_request: None,
            given: None,
        }
    }

    fn records() -> Vec<ItemRecord> {
        let item = |branch: &str, pull_request: Option<&str>| ItemRef {
            project: "/app/.git".into(),
            key: ItemKey::Branch(branch.into()),
            pull_request: pull_request.map(str::to_owned),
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
                    comment(1 << 120, "Why?\n    if  quota {", lines(3, 4)),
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
        assert_eq!(lines[2..4], ["    Why?", "        if  quota {"]);
        assert!(lines[4].ends_with("  src/a.rs:5"), "{shown}");
        assert!(!shown.contains('\u{1b}'), "{shown}");
        assert_eq!(lines[7], "other  /app");
        assert_eq!(human(&[], 0), "No comments");
        assert!(!shown.contains("from session"), "{shown}");

        let session = Uuid::from_u128(9);
        let mut records = records();
        records[0].comments[0].by = Some(session.into());
        let shown = human(&records, 60_000);
        let line = shown.lines().nth(1).unwrap();
        assert!(
            line.ends_with(&format!("  src/a.rs:3-4  from session {session}")),
            "{shown}"
        );
    }

    #[test]
    fn a_pull_request_is_listed_once_however_it_was_named() {
        let [fix, other] = records().try_into().unwrap();
        let mut page = fix.clone();
        page.item = Some(ItemRef::of_pull_request(
            "https://github.com/me/app/pull/7".into(),
            "fix",
        ));
        page.comments = vec![Comment {
            at_unix_ms: 1,
            ..comment(9, "Newest", None)
        }];
        let mut unopened = other.clone();
        unopened.comments[0].text = "Another branch".into();
        let joined = by_pull_request(vec![page, fix, other, unopened]);
        let says = |record: &ItemRecord| {
            let comments = record.comments.iter();
            comments.map(|it| it.text.clone()).collect::<Vec<_>>()
        };
        assert_eq!(
            says(&joined[0]),
            ["Why?\n    if  quota {", "\u{1b}[31mred", "Newest"]
        );
        assert_eq!(joined.len(), 3, "a branch without one is only itself");
    }

    #[test]
    fn a_comment_is_found_by_the_start_of_its_id() {
        let found = |id: &str| one(records(), id).map(|(item, comment)| (item.key, comment.text));
        let (key, text) = found("0100").unwrap();
        assert_eq!(key, ItemKey::Branch("fix".into()));
        assert_eq!(text, "Why?\n    if  quota {");
        assert!(found("0200").is_err(), "two start with it");
        let whole = Uuid::from_u128((2 << 120) + 1).to_string();
        assert_eq!(found(&whole.to_uppercase()).unwrap().1, "Later");
        for missing in ["0300", "", "01", "010"] {
            assert!(found(missing).is_err(), "{missing:?}");
        }
    }

    #[test]
    fn hints_name_the_device_the_board_is_on() {
        crate::control::tests::on_a_named_device(|| {
            let card = named(&[], "gone").unwrap_err().message;
            assert!(card.contains("`cagents --device local work`"), "{card}");
            let comment = one(records(), "0300").unwrap_err().message;
            assert!(
                comment.contains("`cagents --device local work comments`"),
                "{comment}"
            );
        });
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
        for (name, project) in [
            ("42", ""),
            ("fix/main-12-login", card.project.to_str().unwrap()),
        ] {
            let (item, ..) = subject(&items, name).unwrap();
            assert_eq!(item.project, Path::new(project), "{name}");
        }
        assert!(named(&[card.clone(), card], "42").is_err());
    }

    #[test]
    fn a_branch_names_its_own_card_beside_those_of_other_pull_requests() {
        let card = |key: ItemKey, branch: &str, number: u64| {
            let mut card = super::super::tests::item();
            card.key = key;
            card.branch = Some(branch.into());
            let pull_request = card.pull_request.as_mut().unwrap();
            pull_request.number = number;
            pull_request.url = format!("https://github.com/me/repo/pull/{number}");
            card
        };
        let branch = |key: &str| ItemKey::Branch(key.into());
        let second_checkout = ItemKey::Worktree("/repo/.worktrees/second".into());
        let items = [
            card(branch("x"), "x", 20),
            card(branch("x:21"), "x", 21),
            card(branch("main"), "main", 5),
            // From a fork, whose branch is called as the local one is.
            card(branch("main:22"), "main", 22),
            card(second_checkout.clone(), "second", 6),
        ];
        for (name, key) in [
            ("x", branch("x")),
            ("x:21", branch("x:21")),
            ("#21", branch("x:21")),
            ("main", branch("main")),
            ("main:22", branch("main:22")),
            ("second", second_checkout),
        ] {
            assert_eq!(named(&items, name).unwrap().key, key, "{name}");
        }
        assert!(named(&items, "x:20").is_err());
    }
}
