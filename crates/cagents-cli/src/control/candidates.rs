//! Explicit filing and feedback for candidate pull requests.
use super::{
    AppError, CommandOutput, ServiceRequestContext, absolute_working_directory, agents::read_text,
    format, human_output, protocol_error,
};
use cagents::{
    agent_execution::mailbox::State as MailboxState,
    candidates::{
        Candidate, CandidateId, Event, EventKind, Feedback, FeedbackDelivery, FeedbackDestination,
        FeedbackReceipt, ListPage, MAX_LIMIT, MAX_TEXT_BYTES, Request, Response, SessionStatus,
        State, StewardMode, TimelinePage,
    },
    control::{
        ControlClient, ControlError,
        grammar::candidates::{CandidateCommand, Description, FeedbackArgs},
    },
    model::{MIN_ID_PREFIX, id_prefix},
};
use serde_json::json;
use std::fmt::Write as _;
use std::path::PathBuf;
use uuid::Uuid;

/// A JSON review file may include escapes and anchor fields in addition to its text.
const MAX_REVIEW_FILE_BYTES: usize = 8 * MAX_TEXT_BYTES;

struct Connection<'a> {
    client: Option<ControlClient>,
    context: &'a ServiceRequestContext,
}

impl Connection<'_> {
    fn client(&mut self) -> Result<&mut ControlClient, AppError> {
        if self.client.is_none() {
            self.client = Some(self.context.connect()?);
        }
        Ok(self.client.as_mut().expect("connected above"))
    }

    fn resolve_id(&mut self, raw: &str) -> Result<CandidateId, AppError> {
        resolve_candidate_id(raw, |before| {
            let authority = self.context.authority.clone();
            let response = self
                .client()?
                .candidates(
                    authority,
                    Request::List {
                        project: None,
                        before,
                        limit: MAX_LIMIT,
                    },
                )
                .map_err(protocol_error)?;
            match response {
                Response::List(page) => Ok(page),
                _ => Err(unexpected()),
            }
        })
    }
}

pub(super) fn execute(
    command: CandidateCommand,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    let mut connection = Connection {
        client: None,
        context,
    };
    // The command that reads the page before this one, but for its cursor.
    let mut again = format!("{} candidates", format::program());
    let (name, request) = match command {
        CandidateCommand::Create {
            id,
            title,
            description: markdown,
            directory,
            base_branch,
        } => {
            let directory = match directory {
                // This computer's directory names nothing on another device,
                // whoever asks.
                None if cagents::device::is_remote() => {
                    return Err(AppError::new(
                        "candidate_directory",
                        "Give --directory with an absolute path on the selected device",
                    ));
                }
                // The work an agent files is where it runs the command, not
                // where it launched.
                None if context.scoped() => std::env::current_dir().ok(),
                directory => Some(absolute_path(directory)?),
            };
            (
                "candidates.create",
                Request::Create {
                    id: id.unwrap_or_else(Uuid::new_v4),
                    title,
                    description: description(markdown)?.unwrap_or_default(),
                    directory,
                    base_branch,
                },
            )
        }
        CandidateCommand::Update {
            id,
            title,
            description: markdown,
        } => {
            let description = description(markdown)?;
            let id = connection.resolve_id(&id)?;
            (
                "candidates.update",
                Request::Update {
                    id,
                    title,
                    description,
                },
            )
        }
        CandidateCommand::List { project, page } => {
            again.push_str(" list");
            if let Some(project) = &project {
                let project = format::shell_word(&project.to_string_lossy());
                let _ = write!(again, " --project {project}");
            }
            let _ = write!(again, " --limit {}", page.limit);
            (
                "candidates.list",
                Request::List {
                    project: project.map(|path| absolute_path(Some(path))).transpose()?,
                    before: page.before,
                    limit: page.limit,
                },
            )
        }
        CandidateCommand::Show { id, page } => {
            let id = connection.resolve_id(&id)?;
            let _ = write!(again, " show {id} --limit {}", page.limit);
            let client = connection.client()?;
            let authority = &context.authority;
            let Response::Timeline(timeline) = client
                .candidates(
                    authority.clone(),
                    Request::Timeline {
                        id,
                        before: page.before,
                        limit: page.limit,
                    },
                )
                .map_err(protocol_error)?
            else {
                return Err(unexpected());
            };
            let Response::Candidate(candidate) = client
                .candidates(authority.clone(), Request::Show { id })
                .map_err(protocol_error)?
            else {
                return Err(unexpected());
            };
            let human = if human_output() {
                show_human(&candidate, &timeline, &again)
            } else {
                String::new()
            };
            return Ok(CommandOutput {
                command: "candidates.show",
                data: json!({ "candidate": candidate, "timeline": timeline }),
                human,
            });
        }
        CandidateCommand::Comment { id, message } => {
            let text = read_text(
                message.text,
                message.file,
                "candidate_comment",
                "Give a comment or --file FILE",
                MAX_TEXT_BYTES,
            )?;
            let id = connection.resolve_id(&id)?;
            ("candidates.comment", Request::Comment { id, text })
        }
        CandidateCommand::Close { id, pull_request } => {
            let id = connection.resolve_id(&id)?;
            ("candidates.close", Request::Promote { id, pull_request })
        }
        CandidateCommand::Discard { id } => {
            let id = connection.resolve_id(&id)?;
            ("candidates.discard", Request::Discard { id })
        }
        CandidateCommand::Feedback(arguments) => (
            "candidates.feedback",
            feedback(arguments, |id| connection.resolve_id(id))?,
        ),
    };
    let authority = &context.authority;
    let retry = match &request {
        Request::Create { id, .. } => Some(("--id", *id)),
        Request::Feedback { feedback_id, .. } => Some(("--feedback-id", *feedback_id)),
        _ => None,
    };
    let response = connection
        .client()?
        .candidates(authority.clone(), request)
        .map_err(|error| unanswered(error, retry))?;
    let (data, human) = match response {
        Response::Candidate(candidate) => {
            let human = format!(
                "{}  {}  {}",
                candidate.id,
                state(&candidate.state),
                format::visible(&candidate.title)
            );
            (json!({"candidate": candidate}), human)
        }
        Response::List(list) => {
            let human = if human_output() {
                list_human(&list, &again)
            } else {
                String::new()
            };
            (json!(list), human)
        }
        Response::Feedback(receipt) => {
            let (outcome, human) = feedback_human(&receipt, retry.map(|(_, id)| id));
            (json!({"feedback": receipt, "outcome": outcome}), human)
        }
        _ => return Err(unexpected()),
    };
    Ok(CommandOutput {
        command: name,
        data,
        human,
    })
}

/// A failed request. One without an answer may still have been carried out,
/// and repeating it under the ID it had, which `retry` names with its option,
/// doesn't file the candidate or start an agent on the feedback twice.
fn unanswered(error: ControlError, retry: Option<(&str, Uuid)>) -> AppError {
    let lost = error.may_have_been_carried_out().then(|| error.to_string());
    let mut error = protocol_error(error);
    if let Some((option, id)) = retry
        && let Some(lost) = lost
    {
        error.message = format!(
            "{lost}. The request may have been carried out all the same. To try again without doing it twice, run the same command with {option} {id}"
        );
        error.details = Some(json!({ "retry": { "option": option, "id": id } }));
    }
    error
}

fn absolute_path(path: Option<PathBuf>) -> Result<PathBuf, AppError> {
    absolute_working_directory(path).map_err(|error| AppError::new("candidate_directory", error))
}

fn unexpected() -> AppError {
    AppError::new(
        "protocol",
        "Unexpected candidate response from the background service",
    )
}

fn description(arguments: Description) -> Result<Option<String>, AppError> {
    if arguments.description.is_none() && arguments.description_file.is_none() {
        return Ok(None);
    }
    read_text(
        arguments.description,
        arguments.description_file,
        "candidate_description",
        "Give --description or --description-file",
        MAX_TEXT_BYTES,
    )
    .map(Some)
}

/// Resolves a candidate ID argument: either a full UUID (without listing) or a
/// unique hex prefix of at least [`MIN_ID_PREFIX`] characters across filed
/// candidates.
fn resolve_candidate_id(
    raw: &str,
    mut list_page: impl FnMut(Option<i64>) -> Result<ListPage, AppError>,
) -> Result<CandidateId, AppError> {
    let trimmed = raw.trim();
    if let Ok(id) = Uuid::parse_str(trimmed) {
        return Ok(id);
    }
    if trimmed.is_empty() {
        return Err(AppError::new(
            "candidate_id",
            format!(
                "Candidate ID is empty; give a full UUID or at least {MIN_ID_PREFIX} characters of one from `{} candidates list`",
                format::program()
            ),
        ));
    }
    let Some(prefix) = id_prefix(trimmed) else {
        return Err(AppError::new(
            "candidate_id",
            format!(
                "Candidate ID {:?} must be a full UUID or at least {MIN_ID_PREFIX} characters of one; `{} candidates list` lists them",
                format::plain(trimmed),
                format::program()
            ),
        ));
    };
    let mut before = None;
    let mut matches = Vec::new();
    loop {
        let page = list_page(before)?;
        let empty = page.candidates.is_empty();
        for candidate in page.candidates {
            if candidate.id.to_string().starts_with(&prefix) && !matches.contains(&candidate.id) {
                matches.push(candidate.id);
                if matches.len() > 1 {
                    return Err(ambiguous_candidate_id(trimmed, &matches));
                }
            }
        }
        match page.earlier {
            Some(earlier)
                if !empty && earlier > 0 && before.is_none_or(|previous| earlier < previous) =>
            {
                before = Some(earlier);
            }
            _ => break,
        }
    }
    match matches.as_slice() {
        [id] => Ok(*id),
        [] => Err(AppError::new(
            "not_found",
            format!(
                "No candidate has an ID starting with {}; `{} candidates list` lists them",
                format::plain(trimmed),
                format::program()
            ),
        )),
        _ => Err(ambiguous_candidate_id(trimmed, &matches)),
    }
}

fn ambiguous_candidate_id(given: &str, matches: &[CandidateId]) -> AppError {
    let shown = matches
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    AppError::new(
        "ambiguous",
        format!(
            "More than one candidate ID starts with {} (including {shown}); give more of the ID",
            format::plain(given)
        ),
    )
}

fn feedback(
    arguments: FeedbackArgs,
    resolve_id: impl FnOnce(&str) -> Result<CandidateId, AppError>,
) -> Result<Request, AppError> {
    let feedback = if let Some(file) = arguments.review_file {
        let json = read_text(
            None,
            Some(file),
            "candidate_review",
            "Give --review-file FILE",
            MAX_REVIEW_FILE_BYTES,
        )?;
        let comments = serde_json::from_str(&json)
            .map_err(|error| AppError::new("candidate_review", error))?;
        Feedback::Review(comments)
    } else {
        let text = read_text(
            arguments.message.text,
            arguments.message.file,
            "candidate_feedback",
            "Give feedback, --file FILE, or --review-file FILE",
            MAX_TEXT_BYTES,
        )?;
        Feedback::Comment(text)
    };
    let destination = if arguments.author {
        FeedbackDestination::Author
    } else {
        FeedbackDestination::NewSession {
            provider: arguments.provider,
            account: super::accounts::reference::resolve_optional(
                arguments.account,
                arguments.provider,
            )?,
        }
    };
    let id = resolve_id(&arguments.id)?;
    Ok(Request::Feedback {
        id,
        feedback_id: arguments.feedback_id.unwrap_or_else(Uuid::new_v4),
        feedback,
        destination,
    })
}

fn state(state: &State) -> &'static str {
    match state {
        // A candidate queued before the steward queue took any branch or pull
        // request. That queue is gone, so it is as open as any other.
        State::Open | State::Queued { .. } => "Open",
        State::Promoted { .. } => "Promoted",
        State::Discarded => "Discarded",
    }
}

fn availability(candidate: &Candidate) -> String {
    [
        candidate.worktree_gone.then_some("Worktree gone"),
        candidate.session_ended.then_some("Chat ended"),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(", ")
}

/// The hint that reads the page before `earlier` with the command `again`.
fn earlier_hint(again: &str, earlier: i64, what: &str) -> String {
    format::hint(&[(format!("{again} --before {earlier}"), what)])
}

fn list_human(page: &ListPage, again: &str) -> String {
    let mut human = format::sparse_table(
        ["CANDIDATE", "STATE", "BRANCH", "AVAILABILITY", "TITLE"],
        page.candidates
            .iter()
            .map(|candidate| {
                [
                    candidate.id.to_string(),
                    state(&candidate.state).into(),
                    format::visible(&candidate.branch),
                    availability(candidate),
                    format::visible(&candidate.title),
                ]
            })
            .collect(),
        "No candidates",
    );
    if let Some(earlier) = page.earlier {
        human.push('\n');
        human.push_str(&earlier_hint(again, earlier, "lists older ones"));
    }
    human
}

fn show_human(candidate: &Candidate, timeline: &TimelinePage, again: &str) -> String {
    let mut human = format!(
        "{}\n{}  {}\nProject     {}\nWorktree    {}\nBranch      {} → {}\n",
        format::visible(&candidate.title),
        candidate.id,
        state(&candidate.state),
        format::plain(&format::project_location(&candidate.project)),
        format::plain(&format::location(&candidate.worktree, None)),
        format::visible(&candidate.branch),
        format::visible(&candidate.base_branch),
    );
    let availability = availability(candidate);
    if !availability.is_empty() {
        let _ = writeln!(human, "{availability}");
    }
    if let State::Promoted { pull_request } = &candidate.state {
        let _ = writeln!(human, "PR          {}", format::plain(pull_request));
    }
    if let Some(author) = &candidate.author {
        let _ = writeln!(human, "Author      {}", author.session);
    }
    if let Some(channel) = &candidate.channel {
        let _ = writeln!(human, "Channel     {channel}");
    }
    if !candidate.description.is_empty() {
        let _ = writeln!(human, "\n{}", multiline(&candidate.description));
    }
    if !timeline.events.is_empty() {
        let _ = writeln!(human, "\nTimeline");
        let now = cagents::chat::now_ms().unwrap_or_default();
        for event in &timeline.events {
            let _ = writeln!(
                human,
                "{}  {}",
                format::relative_time(event.at_ms, now),
                event_human(event)
            );
        }
    }
    if let Some(earlier) = timeline.earlier {
        human.push_str(&earlier_hint(again, earlier, "shows earlier events"));
    }
    human.trim_end().to_owned()
}

fn multiline(text: &str) -> String {
    text.lines()
        .map(format::plain)
        .collect::<Vec<_>>()
        .join("\n")
}

fn event_human(event: &Event) -> String {
    match &event.kind {
        EventKind::Created => "Created".into(),
        EventKind::Edited => "Edited".into(),
        EventKind::StateChanged(next) => state(next).into(),
        EventKind::Commit { oid } => format!("Commit {}", format::plain(oid)),
        EventKind::Comment { session, text } => {
            let who = session.map_or("User".into(), |session| format!("Session {session}"));
            format!("{who} commented\n{}", multiline(text))
        }
        EventKind::Feedback {
            feedback,
            destination,
            delivery,
            ..
        } => {
            let destination = match destination {
                FeedbackDestination::Author => "author",
                FeedbackDestination::NewSession { .. } => "new chat",
            };
            let disposition = match delivery {
                FeedbackDelivery::Pending => "pending",
                FeedbackDelivery::Sent { .. } => "submitted",
                FeedbackDelivery::AuthorMailbox { state, .. } => match state {
                    Some(MailboxState::Pending) => "queued",
                    Some(MailboxState::Delivered) => "delivered",
                    Some(MailboxState::Read) => "read",
                    None => "message unavailable",
                },
                FeedbackDelivery::Started { .. } => "accepted",
                FeedbackDelivery::Failed(_) => "delivery failed",
                FeedbackDelivery::FailedToStart { .. } => "chat failed to start",
            };
            let mut human = format!("Feedback to {destination} ({disposition})");
            match feedback {
                Feedback::Comment(text) => {
                    let _ = write!(human, "\n{}", multiline(text));
                }
                Feedback::Review(comments) => {
                    for comment in comments {
                        let _ = write!(
                            human,
                            "\n{}:{} ({})\n{}",
                            format::plain(&comment.file.to_string_lossy()),
                            comment.line,
                            format::plain(&comment.commit),
                            multiline(&comment.text)
                        );
                    }
                }
            }
            human
        }
        EventKind::SessionLinked {
            agent,
            session,
            status,
        } => {
            let who = match (agent, session) {
                (_, Some(session)) => format!("Session {session}"),
                (Some(agent), None) => format!("Agent {agent}"),
                (None, None) => "Session".into(),
            };
            let status = match status {
                SessionStatus::Pending => "pending",
                SessionStatus::Running => "running",
                SessionStatus::Ended => "ended",
            };
            format!("{who} linked ({status})")
        }
        EventKind::StewardingQueued { mode, .. } => match mode {
            StewardMode::Soft => "Queued for stewarding",
            StewardMode::Merge => "Queued to merge",
        }
        .into(),
        EventKind::StewardingFinished { detail, .. } => match detail {
            Some(detail) => format!("Stewarding ended\n{}", multiline(detail)),
            None => "Stewarding ended".into(),
        },
        EventKind::PullRequestOpened { url } => {
            format!("Pull request opened  {}", format::plain(url))
        }
    }
}

fn feedback_human(receipt: &FeedbackReceipt, id: Option<Uuid>) -> (&'static str, String) {
    match &receipt.delivery {
        FeedbackDelivery::Sent { message } => (
            "succeeded",
            format!("Feedback submitted as message {message}"),
        ),
        FeedbackDelivery::AuthorMailbox { message, state } => match state {
            Some(MailboxState::Pending) => (
                "succeeded",
                format!("Feedback queued in the author’s mailbox as message {message}"),
            ),
            Some(MailboxState::Delivered) => (
                "succeeded",
                format!("Feedback delivered to the author as message {message}"),
            ),
            Some(MailboxState::Read) => ("succeeded", format!("The author read message {message}")),
            None => (
                "failed",
                format!(
                    "The mailbox no longer has message {message}{}",
                    feedback_retry(id)
                ),
            ),
        },
        FeedbackDelivery::Started {
            agent,
            session: Some(session),
        } => (
            "succeeded",
            format!(
                "Feedback accepted as the first message for agent {agent} in session {session}"
            ),
        ),
        FeedbackDelivery::Started {
            agent,
            session: None,
        } => (
            "succeeded",
            format!(
                "Feedback accepted as the first message for agent {agent}, which hasn’t started yet"
            ),
        ),
        FeedbackDelivery::Pending => (
            "pending",
            format!("Feedback delivery is pending{}", feedback_retry(id)),
        ),
        FeedbackDelivery::FailedToStart { agent, reason } => (
            "failed",
            format!(
                "Feedback saved. Agent {agent} could not start.\n{}\nSend the feedback again to start another chat.",
                format::plain(reason)
            ),
        ),
        FeedbackDelivery::Failed(error) => (
            "failed",
            format!(
                "Feedback saved. Delivery failed.\n{}{}",
                format::plain(error),
                feedback_retry(id)
            ),
        ),
    }
}

fn feedback_retry(id: Option<Uuid>) -> String {
    id.map_or_else(String::new, |id| {
        format!("\nRetry the same feedback with --feedback-id {id}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cagents::candidates::{Author, InlineComment};
    use cagents::control::grammar::{Cli, TopCommand};
    use clap::Parser;
    use std::path::Path;

    const ID: &str = "11111111-1111-4111-8111-111111111111";
    const FEEDBACK_ID: &str = "22222222-2222-4222-8222-222222222222";

    fn sample_candidate(id: &str, project: &str, worktree: &str) -> Candidate {
        Candidate {
            id: id.parse().unwrap(),
            title: "Prepared change".into(),
            description: String::new(),
            project: project.into(),
            worktree: worktree.into(),
            branch: "topic".into(),
            base_branch: "main".into(),
            author: None,
            created_ms: 1,
            updated_ms: 2,
            state: State::Open,
            channel: None,
            last_viewed_ms: None,
            worktree_gone: false,
            session_ended: false,
        }
    }

    fn parse(arguments: &[&str]) -> Result<CandidateCommand, clap::Error> {
        let cli = Cli::try_parse_from(
            ["cagents", "candidates"]
                .into_iter()
                .chain(arguments.iter().copied()),
        )?;
        let TopCommand::Candidates { command } = cli.command else {
            panic!("expected candidates command");
        };
        Ok(command)
    }

    #[test]
    fn candidate_cli_rejects_missing_or_ambiguous_inputs() {
        for command in [
            vec!["update", ID],
            vec![
                "update",
                ID,
                "--description",
                "one",
                "--description-file",
                "two",
            ],
            vec!["comment", ID, "hello", "--file", "comment.md"],
            vec!["close", ID],
            vec!["feedback", ID, "hello"],
            vec!["feedback", ID, "--author", "--new-session", "hello"],
            vec!["feedback", ID, "--author", "--provider", "codex", "hello"],
            vec![
                "feedback",
                ID,
                "--author",
                "--account",
                "codex/system",
                "hello",
            ],
            vec![
                "feedback",
                ID,
                "--author",
                "--review-file",
                "review.json",
                "hello",
            ],
            vec!["show", ID, "--before", "0"],
            vec!["list", "--limit", "0"],
        ] {
            assert!(parse(&command).is_err(), "{command:?}");
        }
        assert!(parse(&["list", "--limit", &MAX_LIMIT.to_string()]).is_ok());
        assert!(parse(&["list", "--limit", &(MAX_LIMIT + 1).to_string()]).is_err());
        assert!(parse(&["update", ID, "--title", "Changed", "--description", ""]).is_ok());
        let CandidateCommand::Feedback(arguments) = parse(&["feedback", ID, "--author"]).unwrap()
        else {
            panic!("expected feedback");
        };
        assert!(
            feedback(arguments, |_| unreachable!(
                "missing feedback fails before resolving id"
            ))
            .unwrap_err()
            .message
            .contains("--review-file")
        );
    }

    #[test]
    fn candidate_cli_accepts_short_prefixes_on_lookup_subcommands() {
        for command in [
            vec!["show", "1111"],
            vec!["update", "1111", "--title", "Changed"],
            vec!["comment", "1111", "Looks good"],
            vec![
                "close",
                "1111",
                "--pr",
                "https://github.com/org/repo/pull/1",
            ],
            vec!["discard", "1111"],
            vec!["feedback", "1111", "--author", "Please rebase"],
        ] {
            assert!(parse(&command).is_ok(), "{command:?}");
        }
        // Client-generated retry IDs still require full UUIDs.
        assert!(parse(&["create", "Title", "--id", "1111"]).is_err());
        assert!(
            parse(&[
                "feedback",
                "1111",
                "--author",
                "--feedback-id",
                "2222",
                "Please rebase",
            ])
            .is_err()
        );

        let CandidateCommand::Feedback(arguments) =
            parse(&["feedback", "1111", "--author", "Please rebase"]).unwrap()
        else {
            panic!("expected feedback");
        };
        let Request::Feedback { id, .. } = feedback(arguments, |prefix| {
            resolve_candidate_id(prefix, |_| {
                Ok(ListPage {
                    candidates: vec![sample_candidate(ID, "/projects/a/.git", "/projects/a")],
                    earlier: None,
                })
            })
        })
        .unwrap() else {
            panic!("expected feedback request");
        };
        assert_eq!(id, ID.parse::<Uuid>().unwrap());
    }

    #[test]
    fn resolve_candidate_id_handles_exact_unique_ambiguous_unknown_and_invalid() {
        let first = "1111aaaa-1111-4111-8111-111111111111";
        let second = "1111bbbb-2222-4222-8222-222222222222";
        let third = "3333cccc-3333-4333-8333-333333333333";

        // Full UUID (including uppercase and surrounding whitespace) skips listing.
        let exact = resolve_candidate_id(&format!("  {}  ", first.to_uppercase()), |_| {
            unreachable!("full UUID must not list candidates")
        })
        .unwrap();
        assert_eq!(exact, first.parse::<Uuid>().unwrap());

        // Unique prefix resolves across pages, case-insensitively and across hyphens.
        let mut seen_cursors = Vec::new();
        let resolved = resolve_candidate_id("3333CCCC-33", |before| {
            seen_cursors.push(before);
            Ok(match before {
                None => ListPage {
                    candidates: vec![sample_candidate(first, "/projects/a/.git", "/projects/a")],
                    earlier: Some(10),
                },
                Some(10) => ListPage {
                    candidates: vec![sample_candidate(third, "/projects/c/.git", "/projects/c")],
                    earlier: None,
                },
                other => panic!("unexpected cursor {other:?}"),
            })
        })
        .unwrap();
        assert_eq!(resolved, third.parse::<Uuid>().unwrap());
        assert_eq!(seen_cursors, [None, Some(10)]);

        // Ambiguous prefix colliding across two pages is rejected with both IDs.
        let ambiguous = resolve_candidate_id("1111", |before| {
            Ok(match before {
                None => ListPage {
                    candidates: vec![sample_candidate(first, "/projects/a/.git", "/projects/a")],
                    earlier: Some(5),
                },
                Some(5) => ListPage {
                    candidates: vec![sample_candidate(second, "/projects/b/.git", "/projects/b")],
                    earlier: None,
                },
                other => panic!("unexpected cursor {other:?}"),
            })
        })
        .unwrap_err();
        assert_eq!(ambiguous.kind, "ambiguous");
        assert!(ambiguous.message.contains(first), "{}", ambiguous.message);
        assert!(ambiguous.message.contains(second), "{}", ambiguous.message);

        // Longer prefix disambiguates the two candidates.
        let unique = resolve_candidate_id("1111bbbb", |_| {
            Ok(ListPage {
                candidates: vec![
                    sample_candidate(first, "/projects/a/.git", "/projects/a"),
                    sample_candidate(second, "/projects/b/.git", "/projects/b"),
                ],
                earlier: None,
            })
        })
        .unwrap();
        assert_eq!(unique, second.parse::<Uuid>().unwrap());

        // Unknown valid prefix reports not_found.
        let missing = resolve_candidate_id("9999", |_| {
            Ok(ListPage {
                candidates: vec![sample_candidate(first, "/projects/a/.git", "/projects/a")],
                earlier: None,
            })
        })
        .unwrap_err();
        assert_eq!(missing.kind, "not_found");
        assert!(
            missing.message.contains("candidates list"),
            "{}",
            missing.message
        );

        // Empty, too-short, or malformed inputs fail before listing.
        for bad in ["", "   ", "111", "not-a-uuid", "1111-aaaa"] {
            let error = resolve_candidate_id(bad, |_| {
                unreachable!("invalid candidate ID {bad:?} must not list candidates")
            })
            .unwrap_err();
            assert_eq!(error.kind, "candidate_id", "{bad:?}");
        }

        // Non-decreasing or non-positive cursors stop cleanly instead of looping.
        let mut calls = 0usize;
        let stuck = resolve_candidate_id("9999", |_| {
            calls += 1;
            Ok(ListPage {
                candidates: vec![sample_candidate(first, "/projects/a/.git", "/projects/a")],
                earlier: Some(10),
            })
        })
        .unwrap_err();
        assert_eq!(stuck.kind, "not_found");
        assert_eq!(calls, 2);
    }

    #[test]
    fn feedback_cli_preserves_inline_review_anchors_and_retries() {
        let directory = tempfile::tempdir().unwrap();
        let review = directory.path().join("review.json");
        let commit = "0123456789012345678901234567890123456789";
        let comments = vec![InlineComment {
            file: "src/some file.rs".into(),
            line: 81,
            commit: commit.into(),
            text: "Can these branches share the call?\n\nKeep the log.".into(),
        }];
        std::fs::write(&review, serde_json::to_vec(&comments).unwrap()).unwrap();
        let CandidateCommand::Feedback(arguments) = parse(&[
            "feedback",
            ID,
            "--new-session",
            "--review-file",
            review.to_str().unwrap(),
            "--provider",
            "codex",
            "--account",
            "codex/system",
            "--feedback-id",
            FEEDBACK_ID,
        ])
        .unwrap() else {
            panic!("expected review feedback");
        };
        assert_eq!(
            feedback(arguments, |id| {
                resolve_candidate_id(id, |_| unreachable!("full UUID needs no list"))
            })
            .unwrap(),
            Request::Feedback {
                id: ID.parse().unwrap(),
                feedback_id: FEEDBACK_ID.parse().unwrap(),
                feedback: Feedback::Review(comments),
                destination: FeedbackDestination::NewSession {
                    provider: Some(cagents::agent::Provider::Codex),
                    account: Some("codex/system".parse().unwrap())
                },
            }
        );
    }

    #[test]
    fn show_human_strips_dot_git_component_without_mutating_bare_repos_or_json() {
        let empty = TimelinePage {
            through_ms: None,
            earlier: None,
            events: Vec::new(),
        };

        let standard =
            sample_candidate(ID, "/projects/atlas/.git", "/projects/atlas/.worktrees/fix");
        let shown = show_human(&standard, &empty, "cagents candidates show ID --limit 20");
        assert!(
            shown.contains("Project     /projects/atlas\n"),
            "expected checkout path without /.git:\n{shown}"
        );
        assert!(
            !shown.contains("/projects/atlas/.git"),
            "leaked /.git in human output:\n{shown}"
        );
        assert!(shown.contains("Worktree    /projects/atlas/.worktrees/fix\n"));
        // Wire / JSON payload preserves the canonical repository key untouched.
        assert_eq!(
            json!({ "candidate": standard })["candidate"]["project"],
            json!("/projects/atlas/.git")
        );

        // Bare repositories, folder projects, and sibling names starting with `.git` stay intact.
        for project in [
            "/projects/atlas.git",
            "/projects/nongit",
            "/projects/atlas/.git-backup",
        ] {
            let candidate = sample_candidate(ID, project, "/projects/worktree");
            let shown = show_human(&candidate, &empty, "cagents candidates show ID --limit 20");
            assert!(
                shown.contains(&format!("Project     {project}\n")),
                "expected {project} unchanged:\n{shown}"
            );
        }

        if !cagents::device::is_remote()
            && let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
            && home.is_absolute()
            && home.as_path() != Path::new("/")
        {
            let candidate = sample_candidate(
                ID,
                &home.join("atlas/.git").to_string_lossy(),
                &home.join("atlas/.worktrees/fix").to_string_lossy(),
            );
            let shown = show_human(&candidate, &empty, "cagents candidates show ID --limit 20");
            assert!(shown.contains("Project     ~/atlas\n"), "{shown}");
            assert!(
                shown.contains("Worktree    ~/atlas/.worktrees/fix\n"),
                "{shown}"
            );
            assert!(!shown.contains(".git"), "{shown}");
        }
    }

    #[test]
    fn an_unanswered_request_names_the_id_that_makes_a_retry_safe() {
        use cagents::terminal_ipc::FrameError;
        let id: Uuid = FEEDBACK_ID.parse().unwrap();
        let timeout = || ControlError::ReplyTimeout {
            timeout: std::time::Duration::from_secs(30),
            error: FrameError::Io(std::io::ErrorKind::TimedOut.into()),
        };
        for lost in [timeout(), ControlError::ConnectionClosed] {
            let error = unanswered(lost, Some(("--feedback-id", id)));
            assert!(
                error
                    .message
                    .ends_with(&format!("the same command with --feedback-id {id}")),
                "{}",
                error.message
            );
            assert_eq!(error.details.unwrap()["retry"]["id"], FEEDBACK_ID);
        }
        let error = unanswered(timeout(), Some(("--id", id)));
        assert!(error.message.contains(&format!("--id {id}")));

        // Nothing was sent, so there is nothing to do twice; and what has no
        // ID can't be told to use one.
        let refused = ControlError::Connect(std::io::ErrorKind::ConnectionRefused.into());
        assert!(
            !unanswered(refused, Some(("--id", id)))
                .message
                .contains("--id")
        );
        assert!(!unanswered(timeout(), None).message.contains("same command"));
    }

    #[test]
    fn list_and_show_leave_a_gone_candidate_readable() {
        let session = cagents::model::TerminalId::new();
        let candidate = Candidate {
            id: ID.parse().unwrap(),
            title: "Prepared change".into(),
            description: "## Rationale\n\nKeep the staging fallback.".into(),
            project: "/projects/repository".into(),
            worktree: "/projects/deleted-checkout".into(),
            branch: "topic".into(),
            base_branch: "main".into(),
            author: Some(Author {
                session,
                lineage: cagents::agent_execution::Lineage(session),
                channel: None,
                transcript_item: None,
                identity: None,
            }),
            created_ms: 1,
            updated_ms: 2,
            state: State::Open,
            channel: None,
            last_viewed_ms: None,
            worktree_gone: true,
            session_ended: true,
        };
        let list = list_human(
            &ListPage {
                candidates: vec![candidate.clone()],
                earlier: Some(2),
            },
            "cagents candidates list --limit 1",
        );
        assert!(list.contains("Prepared change") && list.contains("Worktree gone, Chat ended"));
        assert!(
            list.ends_with(
                "\nhint: `cagents candidates list --limit 1 --before 2` lists older ones"
            )
        );
        let timeline = TimelinePage {
            through_ms: None,
            earlier: Some(3),
            events: vec![Event {
                sequence: 3,
                at_ms: 2,
                kind: EventKind::Comment {
                    session: Some(session),
                    text: "Reviewed against the fixture".into(),
                },
            }],
        };
        let show = show_human(
            &candidate,
            &timeline,
            "cagents candidates show ID --limit 1",
        );
        assert!(show.contains(&session.to_string()));
        assert!(show.contains(&candidate.description));
        assert!(show.contains("Reviewed against the fixture"));
        assert!(show.ends_with(
            "\nhint: `cagents candidates show ID --limit 1 --before 3` shows earlier events"
        ));
    }
}
