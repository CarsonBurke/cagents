//! `cagents work steward`: what is marked for the person's automations to work
//! through; see [`cagents::candidates::steward`].

use super::{
    super::format::{MIN_ABBREVIATION, abbreviation, hint, plain, prefix, program, relative_time},
    comments::{item_name, named},
    *,
};
use cagents::{
    candidates::{
        items::ItemRef,
        steward::{Entry, Mode, Queue, Request as QueueRequest, State, same_pull_request},
    },
    model::id_prefix,
    work::{branch_display, branch_name},
};
use std::fmt::Write as _;

pub(super) fn execute(
    command: Option<WorkStewardCommand>,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    let mut daemon = Daemon::connect(context, command.is_some())?;
    let (name, request) = match command {
        None => ("work.steward", QueueRequest::Read),
        Some(WorkStewardCommand::Add {
            items,
            merge,
            project,
        }) => {
            let request = Request::Board {
                scope: daemon.scope(project)?,
                fresh: false,
            };
            let Response::Board(board) = daemon.send(request, BOARD_TIMEOUT)? else {
                return Err(AppError::new("work", "Unexpected Work board response"));
            };
            let items = items
                .into_iter()
                .map(|item| named(&board.items, &item_argument(item)).map(ItemRef::of))
                .collect::<Result<_, _>>()?;
            let mode = if merge { Mode::Merge } else { Mode::Soft };
            ("work.steward.add", QueueRequest::Mark { items, mode })
        }
        Some(WorkStewardCommand::Move {
            item,
            first,
            last: _,
            before,
        }) => {
            let queue = daemon.steward(context, QueueRequest::Read)?;
            let id = entry(&queue, &item_argument(item))?.id;
            let before = match before {
                Some(before) => Some(entry(&queue, &item_argument(before))?.id),
                None if first => queue
                    .entries
                    .iter()
                    .find(|entry| entry.state == State::Queued)
                    .map(|entry| entry.id),
                None => None,
            };
            ("work.steward.move", QueueRequest::Move { id, before })
        }
        Some(WorkStewardCommand::Remove { items }) => {
            let queue = daemon.steward(context, QueueRequest::Read)?;
            let ids = items
                .into_iter()
                .map(|item| entry(&queue, &item_argument(item)).map(|entry| entry.id))
                .collect::<Result<_, _>>()?;
            ("work.steward.remove", QueueRequest::Remove { ids })
        }
    };
    let queue = daemon.steward(context, request)?;
    Ok(CommandOutput {
        command: name,
        human: human(&queue, cagents::chat::now_ms().unwrap_or_default()),
        data: json!({ "items": queue.entries }),
    })
}

impl Daemon {
    fn steward(
        &mut self,
        context: &ServiceRequestContext,
        request: QueueRequest,
    ) -> Result<Queue, AppError> {
        self.client
            .steward_queue(context.authority.clone(), request)
            .map_err(protocol_error)?
            .ok_or_else(|| {
                AppError::new(
                    "work_steward_unsupported",
                    "The running background service has no steward queue yet. Update cagents there first.",
                )
            })
    }
}

/// The one entry `name` stands for: by its branch, its worktree's path, its
/// pull request's number or address, or its ID as the listing
/// shortens it.
fn entry<'a>(queue: &'a Queue, name: &str) -> Result<&'a Entry, AppError> {
    let is_named = |entry: &&Entry| {
        let its_own = match &entry.item.key {
            ItemKey::Branch(identity) => branch_display(&branch_name(identity)) == name,
            ItemKey::Worktree(path) => path == Path::new(name),
        };
        let its_pull_request = entry.item.pull_request.as_deref().is_some_and(|address| {
            let number = name.strip_prefix('#').unwrap_or(name);
            same_pull_request(address, name.trim_end_matches('/'))
                || (number.parse::<u64>().is_ok() && address.rsplit('/').next() == Some(number))
        });
        its_own || its_pull_request
    };
    // An ID is only looked at when nothing is called that, and only by as much
    // of it as the listing prints: a pull request that has left the queue can
    // have a number of four digits or more.
    let mut found: Vec<_> = queue.entries.iter().filter(is_named).collect();
    if found.is_empty()
        && let Some(prefix) = id_prefix(name).filter(|id| id.len() >= MIN_ABBREVIATION)
    {
        found = queue
            .entries
            .iter()
            .filter(|entry| entry.id.to_string().starts_with(&prefix))
            .collect();
    }
    match found[..] {
        [entry] => Ok(entry),
        [] => Err(AppError::new(
            "work",
            format!(
                "Nothing in the steward queue is named {name}. `{} work steward` lists it.",
                program()
            ),
        )),
        _ => Err(AppError::new(
            "work",
            format!(
                "Several items in the steward queue are named {name}. Use its ID from `{} work steward`.",
                program()
            ),
        )),
    }
}

fn human(queue: &Queue, now_ms: u64) -> String {
    if queue.entries.is_empty() {
        return "The steward queue is empty".into();
    }
    let ids: Vec<_> = queue.entries.iter().map(|it| it.id.to_string()).collect();
    let digits = abbreviation(ids.iter().map(String::as_str));
    let mut out = String::new();
    let mut place = 0;
    for (entry, id) in queue.entries.iter().zip(&ids) {
        let state = match entry.state {
            State::Queued => {
                place += 1;
                format!("{place}. Queued")
            }
            state => state.label().to_owned(),
        };
        let when = match entry.finished_at_unix_ms {
            Some(at) => format!("finished {}", relative_time(at, now_ms)),
            None => format!("queued {}", relative_time(entry.queued_at_unix_ms, now_ms)),
        };
        let _ = writeln!(
            out,
            "{}  {state}  {}  {when}  {}",
            prefix(id, digits),
            entry.mode.label(),
            plain(&item_name(&entry.item)),
        );
        let taker = match (&entry.automation, entry.state) {
            (Some(taker), State::Queued) => Some(format!(
                "Waits for {}",
                cagents::hidden_text::shown_line(&taker.name)
            )),
            (Some(taker), _) => Some(format!(
                "Taken by {}",
                cagents::hidden_text::shown_line(&taker.name)
            )),
            (None, State::Queued) => Some(
                "No automation that is on takes it. PR merger can once you turn it on in the app"
                    .into(),
            ),
            (None, _) => None,
        };
        let by = entry
            .queued_by
            .map(|session| format!("Queued by session {session}"));
        for line in by.iter().chain(&taker).chain(&entry.note) {
            let _ = writeln!(out, "    {}", plain(line));
        }
    }
    out.truncate(out.trim_end().len());
    if let Some(steps) = next_steps(queue) {
        out.push('\n');
        out.push_str(&steps);
    }
    out
}

/// How to answer a run that waits for the person, or inspect one that failed
/// or ended needing them.
fn next_steps(queue: &Queue) -> Option<String> {
    let program = program();
    let mut steps = Vec::new();
    for entry in &queue.entries {
        match entry.state {
            State::NeedsMe if entry.is_held() => {
                let name = work_name(entry);
                if let Some(agent) = entry.agent {
                    steps.push((
                        format!("{program} agent requests {agent}"),
                        format!("lists what {name} asks"),
                    ));
                } else if let Some(firing) = entry.firing {
                    steps.push((
                        format!("{program} automation run {firing}"),
                        format!("shows {name}'s run"),
                    ));
                }
            }
            State::Failed | State::NeedsMe => {
                let name = work_name(entry);
                if let Some(firing) = entry.firing {
                    steps.push((
                        format!("{program} automation run {firing}"),
                        format!("shows {name}'s run"),
                    ));
                }
                if let Some(agent) = entry.agent {
                    steps.push((
                        format!("{program} transcript {agent}"),
                        format!("reads {name}'s chat"),
                    ));
                }
            }
            State::Queued | State::Running | State::Done => {}
        }
    }
    let steps: Vec<_> = steps
        .iter()
        .map(|(command, does)| (command, does.as_str()))
        .collect();
    (!steps.is_empty()).then(|| hint(&steps))
}

/// The branch or worktree an entry is about, without where it is.
fn work_name(entry: &Entry) -> String {
    plain(&match &entry.item.key {
        ItemKey::Branch(identity) => branch_display(&branch_name(identity)),
        ItemKey::Worktree(path) => path.display().to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cagents::candidates::steward::Taker;
    use uuid::Uuid;

    fn queued(id: u128, branch: &str, pull_request: Option<&str>) -> Entry {
        Entry {
            id: Uuid::from_u128(id),
            item: ItemRef {
                project: "/app/.git".into(),
                key: ItemKey::Branch(branch.into()),
                pull_request: pull_request.map(Into::into),
            },
            mode: Mode::Soft,
            state: State::Queued,
            queued_at_unix_ms: 0,
            queued_by: None,
            finished_at_unix_ms: None,
            automation: None,
            firing: None,
            agent: None,
            note: None,
        }
    }

    fn queue() -> Queue {
        Queue {
            entries: vec![
                queued(1 << 120, "fix", Some("https://github.com/me/app/pull/7")),
                queued(2 << 120, "other", None),
                queued(3 << 120, "other", Some("https://github.com/me/lib/pull/7")),
            ],
        }
    }

    #[test]
    fn an_entry_is_found_by_whatever_names_its_work() {
        let queue = queue();
        let found = |name: &str| entry(&queue, name).map(|entry| entry.id.as_u128() >> 120);
        assert_eq!(found("fix").unwrap(), 1);
        assert_eq!(found("https://github.com/Me/app/pull/7/").unwrap(), 1);
        assert_eq!(found("02000000").unwrap(), 2);
        // The start of an entry's ID, but as likely a pull request that left.
        for number in ["1", "02", "0200", "#0200"] {
            assert!(found(number).is_err(), "{number}");
        }
        assert!(found("7").is_err(), "two projects have a 7");
        assert!(found("other").is_err());
        assert!(found("").is_err());
        assert!(found("gone").is_err());
    }

    #[test]
    fn hints_name_the_device_the_queue_is_on() {
        crate::control::tests::on_a_named_device(|| {
            for name in ["gone", "other"] {
                let refusal = entry(&queue(), name).unwrap_err().message;
                assert!(
                    refusal.contains("`cagents --device local work steward`"),
                    "{refusal}"
                );
            }
        });
    }

    #[test]
    fn the_queue_says_its_order_and_what_would_take_each_item() {
        let mut queue = queue();
        queue.entries[0].automation = Some(Taker {
            id: Uuid::nil(),
            name: "Steward".into(),
        });
        queue.entries[2].state = State::Failed;
        queue.entries[2].note = Some("Its branch was gone before its turn".into());
        let shown = human(&queue, 60_000);
        let lines: Vec<_> = shown.lines().collect();
        assert!(lines[0].contains("1. Queued  Steward  "), "{shown}");
        assert_eq!(lines[1], "    Waits for Steward");
        assert!(lines[2].contains("2. Queued"), "{shown}");
        assert!(lines[3].starts_with("    No automation"), "{shown}");
        assert!(lines[4].contains("Failed"), "{shown}");
        assert_eq!(lines[5], "    Its branch was gone before its turn");
        assert_eq!(human(&Queue::default(), 0), "The steward queue is empty");
        assert!(!shown.contains("Queued by"), "{shown}");

        let session = Uuid::from_u128(9);
        queue.entries[0].queued_by = Some(session.into());
        let shown = human(&queue, 60_000);
        assert_eq!(
            shown.lines().nth(1).unwrap(),
            format!("    Queued by session {session}")
        );
    }

    #[test]
    fn the_queue_says_how_to_answer_a_run_that_waits() {
        let mut queue = queue();
        let agent = Uuid::from_u128(7);
        let entry = &mut queue.entries[0];
        entry.state = State::NeedsMe;
        entry.firing = Some(Uuid::nil());
        entry.agent = Some(agent.into());
        let shown = human(&queue, 60_000);
        assert!(
            shown.ends_with(&format!(
                "\nhint: `cagents agent requests {agent}` lists what fix asks"
            )),
            "{shown}"
        );
        let other = Uuid::from_u128(8);
        let mut second = queue.entries[0].clone();
        second.agent = Some(other.into());
        queue.entries.push(second);
        let shown = human(&queue, 60_000);
        assert!(shown.contains(&format!("requests {agent}`")), "{shown}");
        assert!(shown.contains(&format!("requests {other}`")), "{shown}");
        queue.entries.truncate(1);
        queue.entries[0].finished_at_unix_ms = Some(1);
        let shown = human(&queue, 60_000);
        assert!(!shown.contains("agent requests"), "{shown}");
        assert!(
            shown.ends_with(&format!(
                "\nhint: `cagents automation run {}` shows fix's run; \
                 `cagents transcript {agent}` reads fix's chat",
                Uuid::nil(),
            )),
            "{shown}"
        );
    }

    #[test]
    fn timestamps_say_whether_an_entry_was_queued_or_finished() {
        let mut queue = queue();
        queue.entries[0].queued_at_unix_ms = 0;
        queue.entries[1].state = State::Running;
        queue.entries[1].queued_at_unix_ms = 60_000;
        queue.entries[2].state = State::Done;
        queue.entries[2].queued_at_unix_ms = 0;
        queue.entries[2].finished_at_unix_ms = Some(90_000);

        let shown = human(&queue, 120_000);
        let lines: Vec<_> = shown.lines().collect();
        assert!(
            lines[0].contains("1. Queued  Steward  queued 2 min ago  "),
            "{shown}"
        );
        assert!(
            lines[2].contains("Running  Steward  queued 1 min ago  "),
            "{shown}"
        );
        assert!(
            lines[3].contains("Finished  Steward  finished 30 sec ago  "),
            "{shown}"
        );
    }

    #[test]
    fn failed_and_settled_entries_hint_how_to_inspect_their_run_and_chat() {
        let firing = Uuid::from_u128(0x10);
        let agent = Uuid::from_u128(0x20);

        // Failed before starting an agent: only the firing can be inspected.
        let mut queue = Queue {
            entries: vec![queued(1 << 120, "fix", None)],
        };
        queue.entries[0].state = State::Failed;
        queue.entries[0].firing = Some(firing);
        queue.entries[0].finished_at_unix_ms = Some(30_000);
        let shown = human(&queue, 60_000);
        assert!(
            shown.ends_with(&format!(
                "\nhint: `cagents automation run {firing}` shows fix's run"
            )),
            "{shown}"
        );
        assert!(!shown.contains("transcript"), "{shown}");

        // Failed after starting an agent: both the run and the chat can be read.
        queue.entries[0].agent = Some(agent.into());
        let shown = human(&queue, 60_000);
        assert!(
            shown.ends_with(&format!(
                "\nhint: `cagents automation run {firing}` shows fix's run; \
                 `cagents transcript {agent}` reads fix's chat"
            )),
            "{shown}"
        );

        // Settled NeedsMe whose firing left history: only its chat can be read.
        queue.entries[0].state = State::NeedsMe;
        queue.entries[0].firing = None;
        let shown = human(&queue, 60_000);
        assert!(
            shown.ends_with(&format!(
                "\nhint: `cagents transcript {agent}` reads fix's chat"
            )),
            "{shown}"
        );
        assert!(!shown.contains("agent requests"), "{shown}");
        assert!(!shown.contains("automation run"), "{shown}");

        // Done entries and entries without a run or agent emit no hint.
        queue.entries[0].state = State::Done;
        queue.entries[0].firing = Some(firing);
        assert!(!human(&queue, 60_000).contains("hint:"));
        queue.entries[0].state = State::Failed;
        queue.entries[0].firing = None;
        queue.entries[0].agent = None;
        assert!(!human(&queue, 60_000).contains("hint:"));
    }
}
