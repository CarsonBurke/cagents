//! `cagents work show`: one pull request or card, who holds it, and who else
//! worked on it.
use super::super::{
    AppError, CommandOutput, ServiceRequestContext,
    budget::{self, Fit},
    fields::{Detail, Row},
    format, human_output, older_service, protocol_error, sessions,
};
use super::{
    Daemon,
    holders::{doing, holder_json, met_cache},
    item_argument, pull_request_conflicts, pull_request_standing,
};
use cagents::{
    agent::Provider,
    work::{
        Board, PullRequestState, Request, Response, Scope,
        holders::{Contributor, Standing},
        show::{Asked, Occupant, Shown, Subject},
    },
};
use cagents_work_client::{BOARD_TIMEOUT, FRESH_BOARD_TIMEOUT};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// Said where nobody's work is known.
const NOBODY: &str = "No chat or terminal on this computer is known to have worked on it.";
/// Said there instead when it could not be looked up by all of its names.
const UNSURE: &str = "The lookup of who worked on it was incomplete, and found nobody.";
/// Said beneath a table that lists only chats open in the worktree, before
/// any edits, commits, pushes or pull request activity have been recorded.
const NO_RECORDED_WORK: &str =
    "No edits, commits, pushes or pull request activity have been recorded yet.";

pub(super) fn show(
    subject: &str,
    project: Option<PathBuf>,
    limit: Option<usize>,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    let program = format::program();
    let show_all = show_all_command(&program, subject, project.as_deref());
    let mut daemon = Daemon::connect(context, false)?;
    let shown = read(&mut daemon, Subject::parse(subject), project, context)?;
    let mergeable = read_mergeable(&mut daemon, &shown);
    let now_ms = cagents::chat::now_ms().unwrap_or_default();
    Ok(format::listing_output(
        "work.show",
        shown,
        human_output(),
        |shown| {
            show_human(
                &shown,
                mergeable,
                &program,
                &show_all,
                budget::line_width(),
                limit,
                now_ms,
            )
        },
        |shown| show_json(&shown, mergeable, now_ms),
    ))
}

/// The command that lists every session that worked on `subject`.
fn show_all_command(program: &str, subject: &str, project: Option<&Path>) -> String {
    let mut command = format!("{program} work show");
    if let Some(project) = project {
        let project = project.display().to_string();
        let separator = if project.starts_with('-') { '=' } else { ' ' };
        command.push_str(&format!(
            " --project{separator}{}",
            format::shell_word(&project)
        ));
    }
    if subject.starts_with('-') {
        command.push_str(" --limit 0 -- ");
        command.push_str(&format::shell_word(subject));
    } else {
        command.push(' ');
        command.push_str(&format::shell_word(subject));
        command.push_str(" --limit 0");
    }
    command
}

/// Whether the shown open pull request merges cleanly, read from the project's
/// cached Work board without rescanning. Returns `None` for closed or merged
/// pull requests, pull requests off the board, or if the board could not be
/// read.
fn read_mergeable(daemon: &mut Daemon, shown: &Shown) -> Option<bool> {
    let place = shown.project.as_ref()?;
    let pull = shown.pull_request.as_ref()?;
    if pull.state != Some(PullRequestState::Open) {
        return None;
    }
    let Response::Board(board) = daemon
        .send(
            Request::Board {
                scope: Scope::Project(place.repository.clone()),
                fresh: false,
            },
            BOARD_TIMEOUT,
        )
        .ok()?
    else {
        return None;
    };
    board_mergeable(&board, &place.repository, pull.number)
}

fn board_mergeable(board: &Board, project: &Path, number: u64) -> Option<bool> {
    board.items.iter().find_map(|item| {
        let pull = item.pull_request.as_ref()?;
        if item.project.as_path() != project
            || pull.number != number
            || pull.state != PullRequestState::Open
        {
            return None;
        }
        pull.mergeable
    })
}

/// What the daemon says of `subject`, in the project a command covers.
pub(super) fn read(
    daemon: &mut Daemon,
    subject: Subject,
    project: Option<PathBuf>,
    context: &ServiceRequestContext,
) -> Result<Shown, AppError> {
    let subject = match subject {
        Subject::Card(name) => Subject::Card(item_argument(name)),
        pull_request => pull_request,
    };
    let scope = match project {
        None if names_its_project(&subject) => Scope::All,
        project => daemon.scope(project)?,
    };
    daemon
        .client
        .work_show(
            context.authority.clone(),
            Asked { scope, subject },
            FRESH_BOARD_TIMEOUT,
        )
        .map_err(protocol_error)?
        .ok_or_else(|| {
            AppError::new(
                "unsupported",
                older_service(
                    "The running cagents background service predates `cagents work show`.",
                ),
            )
        })
}

/// Whether `subject` says which repository or worktree it is, wherever this
/// shell is.
fn names_its_project(subject: &Subject) -> bool {
    match subject {
        Subject::PullRequest { repository, .. } => repository.is_some(),
        Subject::Card(name) => std::path::Path::new(name).is_absolute(),
    }
}

/// What was asked for as `--json` reports it: its project, branch, worktree
/// and column, its pull request with its state once GitHub said it, the
/// session that holds it, and the `others` who worked on it, each as a card's
/// holder is reported. `in_worktree` are agents there that aren't known to
/// have worked on it. The asking session's own row says so in `relation`, as
/// `cagents ls` does.
fn show_json(shown: &Shown, mergeable: Option<bool>, now_ms: u64) -> Value {
    let session = |contributor: &Contributor| {
        let mut row = holder_json(contributor, now_ms, Detail::Sparse);
        if shown.asker == Some(contributor.lineage) {
            row["relation"] = json!("me");
        }
        row
    };
    let pull_request = shown.pull_request.as_ref().map(|pull| {
        Row::new(Detail::Sparse)
            .put("number", pull.number)
            .put("title", &pull.title)
            .put("url", &pull.url)
            .put("state", pull.state)
            .put("draft", pull.draft)
            .put(
                "conflicts",
                pull.state
                    .and_then(|state| pull_request_conflicts(state, mergeable)),
            )
            .put("checks", pull.checks)
            .put("review", pull.review)
            .into_value()
    });
    Row::new(Detail::Sparse)
        .put(
            "project",
            shown.project.as_ref().map(|project| &project.name),
        )
        .put("branch", &shown.branch)
        .put("worktree", &shown.worktree)
        .put("column", shown.column)
        .put("pull_request", pull_request)
        .put("holder", shown.holder.as_ref().map(session))
        .put(
            "others",
            shown.others.iter().map(session).collect::<Vec<_>>(),
        )
        .put(
            "in_worktree",
            shown
                .present
                .iter()
                .map(|occupant| {
                    Row::new(Detail::Sparse)
                        .put("id", occupant.session)
                        .put(
                            "relation",
                            (shown.asker == Some(occupant.lineage)).then_some("me"),
                        )
                        .put("provider", occupant.provider.map(|it| it.executable()))
                        .put("title", &occupant.title)
                        .put("state", super::holders::state_json(occupant.state))
                        .into_value()
                })
                .collect::<Vec<_>>(),
        )
        .put("holders_incomplete", incomplete(shown))
        .put("reading_holders", shown.reading)
        .put("forge_error", &shown.forge_error)
        .into_value()
}

/// Whether someone who worked on it may not have been found: until GitHub
/// says what its pull request is, only some of its names are known.
fn incomplete(shown: &Shown) -> bool {
    shown.forge_error.is_some()
        && shown
            .pull_request
            .as_ref()
            .is_none_or(|pull| pull.state.is_none())
}

/// What was asked for and how it stands, a row for each session that worked
/// on it, its holder first, and each that is in its worktree, and then what
/// may be missing from that.
fn show_human(
    shown: &Shown,
    mergeable: Option<bool>,
    program: &str,
    show_all: &str,
    width: usize,
    limit: Option<usize>,
    now_ms: u64,
) -> String {
    let contributors: Vec<&Contributor> = shown.holder.iter().chain(&shown.others).collect();
    let ids: Vec<String> = contributors
        .iter()
        .map(|contributor| contributor.session)
        .chain(shown.present.iter().map(|occupant| occupant.session))
        .map(|session| session.to_string())
        .collect();
    let length = format::abbreviation(ids.iter().map(String::as_str));
    let provider = |provider: Option<Provider>| {
        provider
            .map_or("-", |provider| provider.executable())
            .to_owned()
    };
    let unworked = contributors.is_empty();
    let incomplete = incomplete(shown);
    let nobody = if incomplete { UNSURE } else { NOBODY };
    let rows = contributors
        .iter()
        .map(|contributor| {
            [
                provider(contributor.provider),
                doing(contributor, now_ms).unwrap_or_else(|| "-".to_owned()),
                last_did(contributor, now_ms),
                context(shown, contributor, now_ms),
            ]
        })
        .chain(shown.present.iter().map(|occupant| {
            [
                provider(occupant.provider),
                match occupant.state {
                    Standing::Unknown => "-".to_owned(),
                    state => state.label().to_owned(),
                },
                "-".to_owned(),
                there(shown, occupant),
            ]
        }))
        .zip(&ids)
        .map(|([provider, state, did, context], id)| {
            [
                format::prefix(id, length).to_owned(),
                provider,
                state,
                did,
                context,
            ]
        })
        .collect::<Vec<_>>();
    let (rows, omitted) = budget::page(rows, limit);
    let mut sessions = budget::fitted_table(
        ["SESSION", "PROVIDER", "STATE", "LAST DID", "CONTEXT"],
        rows,
        Fit::flex(4),
        width,
        nobody,
    );
    if let Some(more) = budget::more(omitted, budget::CHATS_AND_TERMINALS, "") {
        sessions.push('\n');
        sessions.push_str(&more);
    }
    let unheld = if unworked && !shown.present.is_empty() {
        Some(NO_RECORDED_WORK.to_owned())
    } else if !unworked && shown.holder.is_none() {
        Some(
            "No chat or terminal is known to have opened it, pushed to its branch or edited files there."
                .to_owned(),
        )
    } else {
        None
    };
    // Nobody is waited for while a turn runs, so its work shows once it is
    // read, within a minute.
    let working = (shown.holder.is_none()
        && shown
            .present
            .iter()
            .any(|occupant| occupant.state.at_work()))
    .then(|| "What an agent does shows here within a minute.".to_owned());
    let reading = shown.reading.then(|| {
        "The background service is still reading what earlier chats did, so someone may be missing."
            .to_owned()
    });
    let unread = shown.forge_error.as_deref().map(|error| {
        let so = if incomplete {
            "so someone may be missing"
        } else {
            "so this may be out of date"
        };
        format!("GitHub could not be read, {so}: {}", format::plain(error))
    });
    let unseen = shown
        .pull_request
        .as_ref()
        .filter(|pull| pull.state.is_none() && shown.forge_error.is_none())
        .map(|pull| {
            format!(
                "GitHub shows no pull request #{}, whose repository may be renamed or private.",
                pull.number
            )
        });
    let notes: Vec<String> = [unheld, working, reading, unread, unseen]
        .into_iter()
        .flatten()
        .collect();
    let mut human = format!("{}\n\n{sessions}", heading(shown, mergeable).join("\n"));
    if !notes.is_empty() {
        human.push_str("\n\n");
        human.push_str(&notes.join("\n"));
    }
    let mut steps = Vec::new();
    if omitted > 0 {
        steps.push((show_all.to_owned(), "lists them all"));
    }
    if let Some(step) = next_step(shown, program, length) {
        steps.push(step);
    }
    if !steps.is_empty() {
        human.push('\n');
        human.push_str(&format::hint(&steps));
    }
    human
}

/// What it is, how it stands and where it is: the pull request, or else the
/// branch or the worktree of a card that has none.
fn heading(shown: &Shown, mergeable: Option<bool>) -> Vec<String> {
    let branch = shown.branch.as_deref().map(format::plain);
    let worktree = shown
        .worktree
        .as_deref()
        .map(|path| format::plain(&format::location(path, None)));
    let Some(pull) = &shown.pull_request else {
        let in_worktree = branch
            .is_some()
            .then(|| worktree.as_ref().map(|worktree| format!("in {worktree}")))
            .flatten();
        let column = shown.column.map(|column| column.label().to_lowercase());
        let none = shown
            .forge_error
            .is_none()
            .then(|| "no pull request found".to_owned());
        let facts = [column, none, in_worktree]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        return branch
            .or(worktree)
            .into_iter()
            .chain((!facts.is_empty()).then(|| facts.join(", ")))
            .collect();
    };
    let title = match &pull.title {
        Some(title) => format!("#{} {}", pull.number, format::plain(title)),
        None => format!("#{}", pull.number),
    };
    let standing = pull
        .state
        .map(|state| pull_request_standing(state, pull.draft, mergeable, pull.checks, pull.review));
    let place = match (branch, worktree) {
        (Some(branch), Some(worktree)) => Some(format!("{branch} in {worktree}")),
        (branch, worktree) => branch.or(worktree),
    };
    let facts = standing.into_iter().chain(place).collect::<Vec<_>>();
    std::iter::once(title)
        .chain((!facts.is_empty()).then(|| facts.join("; ")))
        .chain(pull.url.as_deref().map(format::plain))
        .collect()
}

/// The last thing a session did to it: "pushed 12 min ago".
fn last_did(contributor: &Contributor, now_ms: u64) -> String {
    format!(
        "{} {}",
        contributor.relation.label().to_lowercase(),
        format::relative_time(contributor.last_at_unix_ms, now_ms)
    )
}

/// Whether a session holds it or is the one asking, what a message to it
/// would meet, and its title, which is cut first.
fn context(shown: &Shown, contributor: &Contributor, now_ms: u64) -> String {
    let me = shown.asker == Some(contributor.lineage);
    let holds = shown
        .holder
        .as_ref()
        .is_some_and(|holder| holder.lineage == contributor.lineage);
    let cache = met_cache(contributor).filter(|_| !me).map(|cache| {
        let expires_at = cache.expires_at();
        if now_ms < expires_at {
            format!(
                "cache goes cold {}",
                format::relative_time(expires_at, now_ms)
            )
        } else {
            format!(
                "cache cold ({} tokens)",
                sessions::token_count(cache.context_tokens)
            )
        }
    });
    let when = |applies: bool, says: &str| applies.then(|| says.to_owned());
    [
        when(me, "me"),
        when(holds, "holds it"),
        cache,
        when(contributor.moved_on, "has since started another chat"),
        when(contributor.by_subagent, "through a subagent"),
        titled(contributor.title.as_deref()),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("; ")
}

/// That an agent is only in the worktree, whether it is the one asking, and
/// its title, which is cut first.
fn there(shown: &Shown, occupant: &Occupant) -> String {
    let me = (shown.asker == Some(occupant.lineage)).then(|| "me".to_owned());
    me.into_iter()
        .chain(["in its worktree".to_owned()])
        .chain(titled(occupant.title.as_deref()))
        .collect::<Vec<_>>()
        .join("; ")
}

fn titled(title: Option<&str>) -> Option<String> {
    title
        .filter(|title| !title.is_empty())
        .map(|title| format!("\"{}\"", format::plain(title)))
}

/// How to reach who holds it: what it asks while it waits, its conversation
/// once it failed, crashed, was cut off or exited (where that provider's
/// chat can be read), and otherwise a message. A closed session's can't be
/// read, and one that moved on has another conversation.
fn next_step(shown: &Shown, program: &str, length: usize) -> Option<(String, &'static str)> {
    let holder = shown
        .holder
        .as_ref()
        .filter(|holder| !holder.moved_on && shown.asker != Some(holder.lineage))?;
    let id = holder.session.to_string();
    let id = format::prefix(&id, length);
    match holder.state {
        Standing::Closed => None,
        Standing::Waiting => Some((
            format!("{program} agent requests {id}"),
            "lists what its holder asks",
        )),
        Standing::Exited | Standing::Failed | Standing::Crashed | Standing::CutOff => {
            // Omp conversations cannot be read back yet.
            (holder.provider != Some(Provider::Omp)).then(|| {
                (
                    format!("{program} transcript {id}"),
                    "reads its holder's chat",
                )
            })
        }
        _ => Some((
            format!("{program} send {id} MESSAGE"),
            "messages its holder",
        )),
    }
}

#[cfg(test)]
mod tests;
