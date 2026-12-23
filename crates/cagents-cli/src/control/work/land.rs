//! `cagents work land`, `open-pr` and `dismiss`: what the person decides about
//! a pull request, or about a branch without one. Each first shows what it is
//! about, and then has the daemon do it once, to exactly what was shown.
use super::super::{AppError, CommandOutput, ServiceRequestContext, format, protocol_error};
use super::{Daemon, HEAD_DIGITS, pull_request_standing, show::look_up};
use cagents::{
    control::ControlError,
    control::grammar::work::ShownArgs,
    github_identity::{GitHubRepoKey, PullRequestKey},
    work::{
        PullRequestState,
        act::{ANSWERED_WITHIN, Act, Outcome},
        show::{PullRequest, Shown, Subject, Unopened},
    },
};
use serde_json::json;
use std::path::PathBuf;

/// The fewest characters of a commit's ID that name it, as Git abbreviates.
const LEAST_DIGITS: usize = 7;
const REFUSED: &str = "work_refused";
const UNKNOWN: &str = "work_unknown";
const SHOWS_IT: &str = "shows how it stands, and how to merge it";

pub(super) fn land(
    subject: &str,
    ShownArgs {
        head,
        into,
        project,
    }: ShownArgs,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    let program = format::program();
    let shown = look_up(Subject::parse(subject), project, context)?;
    let pull = open_pull_request(&shown, &program)?;
    let goes_into = pull.into.ok_or_else(outdated)?;
    let again = format!(
        "{program} work land {} --head {} --into {}",
        format::shell_word(pull.url),
        short(pull.head),
        format::shell_word(goes_into)
    );
    let looked = preview(
        "work.land",
        &pull,
        (again.as_str(), "merges exactly this, if it is ready"),
    );
    let (Some(head), Some(into)) = (head, into) else {
        return Ok(looked);
    };
    as_shown(
        (head.as_str(), pull.head),
        Some((into.as_str(), goes_into)),
        &looked,
    )?;
    let act = Act::Merge {
        pull_request: pull.key.clone(),
        head: pull.head.to_owned(),
        into: goes_into.to_owned(),
    };
    let name = name(&pull.key);
    let into = format::plain(goes_into);
    let look = format!("{program} work show {}", format::shell_word(pull.url));
    answered(
        "work.land",
        send(context, act, &look)?,
        &format!("{name} wasn't merged"),
        &look,
        |_| format!("Merged {name} into {into}, at {}.", short(pull.head)),
    )
}

pub(super) fn dismiss(
    subject: &str,
    head: Option<String>,
    project: Option<PathBuf>,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    let program = format::program();
    let shown = look_up(Subject::parse(subject), project, context)?;
    let pull = open_pull_request(&shown, &program)?;
    let again = format!(
        "{program} work dismiss {} --head {}",
        format::shell_word(pull.url),
        short(pull.head)
    );
    let does = "closes it and keeps its branch";
    let looked = preview("work.dismiss", &pull, (again.as_str(), does));
    let Some(head) = head else {
        return Ok(looked);
    };
    as_shown((head.as_str(), pull.head), None, &looked)?;
    let act = Act::Close {
        pull_request: pull.key.clone(),
        head: pull.head.to_owned(),
    };
    let name = name(&pull.key);
    let look = format!("{program} work show {}", format::shell_word(pull.url));
    answered(
        "work.dismiss",
        send(context, act, &look)?,
        &format!("{name} wasn't closed"),
        &look,
        |_| format!("Closed {name}. Its branch stays."),
    )
}

pub(super) fn open(
    branch: &str,
    ShownArgs {
        head,
        into,
        project,
    }: ShownArgs,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    let program = format::program();
    // A branch may be named like the number of a pull request.
    let shown = look_up(Subject::Card(branch.to_owned()), project, context)?;
    let without = without_pull_request(&shown, &program)?;
    let looked = preview_branch(&without, &program);
    let look = without.command(&program, "show");
    let (Some(head), Some(into)) = (head, into) else {
        return Ok(looked);
    };
    let Without {
        project,
        branch,
        unopened,
        repository,
        pushed_to,
        ..
    } = without;
    as_shown(
        (head.as_str(), unopened.head.as_str()),
        Some((into.as_str(), unopened.into.as_str())),
        &looked,
    )?;
    let act = Act::Open {
        project,
        branch: branch.to_owned(),
        head: unopened.head.clone(),
        into: unopened.into.clone(),
        repository: repository.clone(),
        pushed_to: pushed_to.clone(),
    };
    let name = format::plain(branch);
    answered(
        "work.open-pr",
        send(context, act, &look)?,
        &format!("No pull request was opened for {name}"),
        &look,
        |outcome| match outcome {
            Outcome::Opened { number, url } => {
                let next = format!("{program} work land {}", format::shell_word(url));
                format!(
                    "Opened #{number} for {name}, into {}.\n{}\n{}",
                    format::plain(&unopened.into),
                    format::plain(url),
                    format::hint(&[(next, SHOWS_IT)])
                )
            }
            _ => format!("Opened a pull request for {name}."),
        },
    )
}

/// An open pull request, with what GitHub said that an act needs.
#[derive(Debug)]
struct Open<'a> {
    pull: &'a PullRequest,
    key: PullRequestKey,
    url: &'a str,
    /// The full ID of its last commit.
    head: &'a str,
    into: Option<&'a str>,
}

/// The pull request of `shown`, if it can still be merged or closed.
fn open_pull_request<'a>(shown: &'a Shown, program: &str) -> Result<Open<'a>, AppError> {
    let refused = |reason: String| Err(AppError::new(REFUSED, reason));
    let unread = shown.forge_error.as_deref().map(format::plain);
    // One that is over isn't what its branch has now.
    let over = shown
        .pull_request
        .as_ref()
        .filter(|_| shown.unopened.is_none());
    let Some(pull) = over else {
        if let Some(error) = unread {
            return refused(format!("GitHub couldn't be read: {error}"));
        }
        let Ok(without) = without_pull_request(shown, program) else {
            return refused("It has no pull request.".into());
        };
        return refused(format!(
            "{} has no open pull request.\n{}",
            format::plain(without.branch),
            format::hint(&[(
                without.command(program, "open-pr"),
                "shows what one would have"
            )])
        ));
    };
    let number = pull.number;
    match pull.state {
        Some(PullRequestState::Open) => {}
        Some(PullRequestState::Merged) => {
            return refused(format!("#{number} is already merged."));
        }
        Some(PullRequestState::Closed) => {
            return refused(format!("#{number} is already closed."));
        }
        None => {
            return refused(match unread {
                Some(error) => format!("GitHub couldn't be asked about #{number}: {error}"),
                None => format!("GitHub shows no pull request #{number}."),
            });
        }
    }
    let url = pull.url.as_deref();
    let key = url.and_then(|url| PullRequestKey::from_url(url).ok());
    match (key, url, pull.head.as_deref()) {
        (Some(key), Some(url), Some(head)) => Ok(Open {
            pull,
            key,
            url,
            head,
            into: pull.into.as_deref(),
        }),
        _ => Err(outdated()),
    }
}

/// A branch and what of it has no pull request.
#[derive(Debug)]
struct Without<'a> {
    /// The repository of the open project it is in.
    project: PathBuf,
    /// What names that project to a command: a second one may have the same
    /// name.
    project_argument: String,
    branch: &'a str,
    unopened: &'a Unopened,
    /// Where the pull request would be.
    repository: &'a GitHubRepoKey,
    pushed_to: &'a GitHubRepoKey,
}

impl Without<'_> {
    /// `cagents work` with `verb` for it. It names the project, as this shell
    /// may be in another by then.
    fn command(&self, program: &str, verb: &str) -> String {
        format!(
            "{program} work {verb} {} --project {}",
            format::shell_word(self.branch),
            format::shell_word(&self.project_argument)
        )
    }
}

/// The branch of `shown`, if a pull request can be opened for it. GitHub must
/// have said that it has none.
fn without_pull_request<'a>(shown: &'a Shown, program: &str) -> Result<Without<'a>, AppError> {
    let refused = |reason: String| Err(AppError::new(REFUSED, reason));
    if let Some(error) = &shown.forge_error {
        return refused(format!("GitHub couldn't be read: {}", format::plain(error)));
    }
    if let Some(pull) = &shown.pull_request
        && pull.state == Some(PullRequestState::Open)
    {
        let url = pull.url.as_deref().unwrap_or_default();
        let next = format!("{program} work land {}", format::shell_word(url));
        return refused(format!(
            "#{} is already open for it.\n{}",
            pull.number,
            format::hint(&[(next, SHOWS_IT)])
        ));
    }
    match (&shown.project, &shown.branch, &shown.unopened) {
        (Some(project), Some(branch), Some(unopened)) => {
            let Some(repository) = &unopened.repository else {
                return Err(outdated());
            };
            let Some(pushed_to) = &unopened.pushed_to else {
                return refused(format!(
                    "{} has no remote on GitHub to be pushed to.",
                    format::plain(branch)
                ));
            };
            Ok(Without {
                project: project.repository.clone(),
                project_argument: match &project.root {
                    Some(root) => root.display().to_string(),
                    None => project.name.clone(),
                },
                branch,
                unopened,
                repository,
                pushed_to,
            })
        }
        (Some(_), Some(branch), None) => refused(format!(
            "{} has no commits that need a pull request.",
            format::plain(branch)
        )),
        _ => refused("It isn't a branch of an open project.".into()),
    }
}

/// Refuses unless `head` and `into`, each as it was given and as it is now,
/// are the same; `looked` then says what it is now.
fn as_shown(
    (given, head): (&str, &str),
    into: Option<(&str, &str)>,
    looked: &CommandOutput,
) -> Result<(), AppError> {
    let is_hex = given.bytes().all(|byte| byte.is_ascii_hexdigit());
    let is_it = head
        .get(..given.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(given));
    let reason = if given.len() < LEAST_DIGITS || !is_hex {
        format!("Give the commit by its ID, or at least its first {LEAST_DIGITS} characters.")
    } else if !is_it {
        format!("Its last commit isn't {given}.")
    } else if let Some((given, now)) = into.filter(|(given, now)| given != now) {
        format!(
            "It goes into {}, not {}.",
            format::plain(now),
            format::plain(given)
        )
    } else {
        return Ok(());
    };
    Err(AppError::new(
        REFUSED,
        format!("{reason}\n\n{}", looked.human),
    ))
}

fn short(head: &str) -> &str {
    head.get(..HEAD_DIGITS).unwrap_or(head)
}

/// `owner/repo#7`.
fn name(key: &PullRequestKey) -> String {
    format!("{}#{}", slug(&key.repository), key.number)
}

/// `owner/repo`.
fn slug(repository: &GitHubRepoKey) -> String {
    format!("{}/{}", repository.owner, repository.name)
}

/// The pull request, and the command that does what was asked, with what that
/// does.
fn preview(command: &'static str, open: &Open, next: (&str, &str)) -> CommandOutput {
    let pull = open.pull;
    let title = pull.title.as_deref().map(format::plain).unwrap_or_default();
    let standing = pull
        .state
        .map(|state| pull_request_standing(state, pull.draft, pull.checks, pull.review))
        .unwrap_or_default();
    let into = open
        .into
        .map(|into| format!(", into {}", format::plain(into)))
        .unwrap_or_default();
    let human = format!(
        "#{} {title}\n{standing}; at {}{into}\n{}\n\nNothing was changed yet.\n{}",
        pull.number,
        short(open.head),
        format::plain(open.url),
        format::hint(&[next]),
    );
    CommandOutput {
        command,
        data: json!({ "done": false, "pull_request": pull }),
        human,
    }
}

/// What a pull request for a branch would have, and the command that opens it.
fn preview_branch(without: &Without, program: &str) -> CommandOutput {
    let Without {
        branch,
        unopened,
        repository,
        pushed_to,
        ..
    } = without;
    let fork = if repository.same_repository(pushed_to) {
        String::new()
    } else {
        format!(", by a push to {}", slug(pushed_to))
    };
    let commits = match unopened.commits {
        1 => "1 commit".to_owned(),
        commits => format!("{commits} commits"),
    };
    let left = match unopened.uncommitted {
        0 => String::new(),
        1 => "\n1 changed path isn't committed and would be left out".to_owned(),
        paths => format!("\n{paths} changed paths aren't committed and would be left out"),
    };
    let again = format!(
        "{} --head {} --into {}",
        without.command(program, "open-pr"),
        short(&unopened.head),
        format::shell_word(&unopened.into)
    );
    let human = format!(
        "{}\nno open pull request; {commits}, at {}, into {} of {}{fork}{left}\n\nNothing was changed yet.\n{}",
        format::plain(branch),
        short(&unopened.head),
        format::plain(&unopened.into),
        slug(repository),
        format::hint(&[(again, "pushes this commit and opens a pull request")]),
    );
    CommandOutput {
        command: "work.open-pr",
        data: json!({ "done": false, "branch": branch, "unopened": unopened }),
        human,
    }
}

/// Has the daemon do `act`. The command `look` shows what came of it.
fn send(context: &ServiceRequestContext, act: Act, look: &str) -> Result<Outcome, AppError> {
    Daemon::connect(context, false)?
        .client
        .work_act(context.authority.clone(), act, ANSWERED_WITHIN)
        .map_err(|error| unanswered(error, look))?
        .ok_or_else(outdated)
}

/// Why there is no outcome. Unless the daemon said itself that it didn't do
/// it, or never read the request, it may have.
fn unanswered(error: ControlError, look: &str) -> AppError {
    let was_not_done = matches!(
        error,
        ControlError::NotSent(_)
            | ControlError::Remote { .. }
            | ControlError::ConnectionRejected { .. }
            | ControlError::UnsupportedVersion { .. }
            | ControlError::DeviceAccess(_)
            | ControlError::DeviceIdentity(_)
    );
    let error = protocol_error(error);
    if was_not_done {
        return error;
    }
    AppError {
        kind: UNKNOWN,
        message: unsure(&format!("{}. It may have been done", error.message), look),
        ..error
    }
}

/// `outcome` in words: `done` where it was, or else that `not_done`.
fn answered(
    command: &'static str,
    outcome: Outcome,
    not_done: &str,
    look: &str,
    done: impl FnOnce(&Outcome) -> String,
) -> Result<CommandOutput, AppError> {
    match &outcome {
        Outcome::Refused { reason } => Err(AppError::new(
            REFUSED,
            format!("{not_done}: {}", format::plain(reason)),
        )),
        Outcome::Unknown { reason } => {
            let reason = reason
                .as_deref()
                .unwrap_or("GitHub's answer was lost, so it may have been done");
            Err(AppError::new(UNKNOWN, unsure(reason, look)))
        }
        Outcome::Merged | Outcome::Closed | Outcome::Opened { .. } => Ok(CommandOutput {
            command,
            human: done(&outcome),
            data: json!({ "done": true, "outcome": outcome }),
        }),
    }
}

fn unsure(reason: &str, look: &str) -> String {
    format!(
        "{}.\n{}",
        format::plain(reason).trim_end_matches('.'),
        format::hint(&[(look, "shows whether it was")])
    )
}

fn outdated() -> AppError {
    AppError::new(
        "unsupported",
        "The running cagents daemon is older than this command. Restart cagents to update it.",
    )
}

#[cfg(test)]
mod tests;
