//! `cagents work merge`: what merging a pull request would do, and the merge.
//! The daemon asks GitHub, judges and merges, by the same rules as for the
//! window: see [`cagents::github::merging`].
use super::*;
use cagents::{
    github::merging::{self, Asked, Confirmed, MergeMethod, Question, Reply},
    github_identity::PullRequestKey,
    work::show::Subject,
};

pub(super) fn merge(
    arguments: MergeArgs,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    let mut daemon = Daemon::connect_to_change(context)?;
    let key = pull_request(&mut daemon, &arguments, context)?;
    let ask = merging::Request::Ask(Asked {
        pull_request: key.clone(),
        shown: None,
    });
    let reply = daemon
        .client
        .merge_pull_request(ask)
        .map_err(protocol_error)?;
    let mut question = match reply.ok_or_else(too_old)? {
        Reply::Question(question) => *question,
        Reply::Failed(reason) | Reply::Unknown(reason) => {
            return Err(AppError::new("work_merge_refused", reason));
        }
        Reply::Merged { .. } => {
            return Err(AppError::new("work", "Unexpected answer about merging"));
        }
    };
    if let Some(message) = &mut question.message {
        if let Some(title) = &arguments.title {
            message.title = title.trim().to_owned();
        }
        if let Some(body) = &arguments.body {
            message.body = body.trim_end().to_owned();
        }
    }
    let described = question_human(&question);
    if arguments.dry_run {
        still_at(&question.standing.head, &arguments).map_err(|reason| {
            AppError::new("work_merge_refused", format!("{described}\n\n{reason}"))
        })?;
        return Ok(CommandOutput {
            command: "work.merge",
            data: json!({ "plan": question_json(&question), "merged": false }),
            human: described,
        });
    }
    // The plan ends by saying what holds it back.
    if question.standing.held.is_some() {
        return Err(AppError::new("work_merge_refused", described));
    }
    let confirmed = confirmed(key, &question, &arguments).map_err(|reason| {
        AppError::new("work_merge_refused", format!("{described}\n\n{reason}"))
    })?;
    if !arguments.yes {
        return Err(AppError::new(
            "work_merge_unconfirmed",
            format!("{described}\n\nPass --yes to merge it, or --dry-run to only see this plan"),
        ));
    }
    let request = merging::Request::Merge(Box::new(confirmed));
    let reply = match daemon.client.merge_pull_request(request) {
        Ok(reply) => reply.ok_or_else(too_old)?,
        Err(error) if may_have_arrived(&error) => {
            return Err(AppError::new(
                "work_merge_unknown",
                format!(
                    "The answer was lost. It may have merged all the same: look on GitHub before you try again. ({})",
                    error.told()
                ),
            ));
        }
        Err(error) => return Err(protocol_error(error)),
    };
    match reply {
        Reply::Merged { pull_request, .. } => Ok(CommandOutput {
            command: "work.merge",
            data: json!({ "plan": question_json(&question), "merged": true }),
            human: format!(
                "Merged #{} into {}",
                pull_request.number,
                super::super::format::plain(&pull_request.base_ref_name)
            ),
        }),
        Reply::Failed(reason) => Err(AppError::new("work_merge_refused", reason)),
        Reply::Unknown(reason) => Err(AppError::new("work_merge_unknown", reason)),
        Reply::Question(_) => Err(AppError::new(
            "work_merge_unknown",
            "The answer didn't say whether it merged. Look on GitHub before you try again",
        )),
    }
}

/// The pull request `arguments` name. Only one named without its repository,
/// or by its card, is looked up.
fn pull_request(
    daemon: &mut Daemon,
    arguments: &MergeArgs,
    context: &ServiceRequestContext,
) -> Result<PullRequestKey, AppError> {
    let subject = match Subject::parse(&arguments.subject) {
        Subject::PullRequest {
            repository: Some(repository),
            number,
        } => {
            return PullRequestKey::new(repository, number)
                .map_err(|error| AppError::new("work", error));
        }
        subject => subject,
    };
    let shown = show::read(daemon, subject, arguments.project.clone(), context)?;
    let found = shown.pull_request.and_then(|pull_request| pull_request.url);
    match (found, shown.forge_error) {
        (Some(url), _) => {
            PullRequestKey::from_url(&url).map_err(|error| AppError::new("work", error))
        }
        (None, Some(error)) => Err(AppError::new("work_merge_refused", error)),
        (None, None) => Err(AppError::new(
            "work_merge_refused",
            format!(
                "{} has no pull request",
                super::super::format::plain(&arguments.subject)
            ),
        )),
    }
}

/// Refuses a pull request that isn't at the commit `--head` names.
fn still_at(head: &str, arguments: &MergeArgs) -> Result<(), String> {
    let Some(expected) = &arguments.head else {
        return Ok(());
    };
    let expected = expected.trim().to_ascii_lowercase();
    if expected.len() < 7 {
        return Err("Give --head at least 7 characters of the commit".into());
    }
    if !head.starts_with(&expected) {
        return Err(format!(
            "It isn't at {} any more. Review what changed, then try again",
            super::super::format::plain(&expected)
        ));
    }
    Ok(())
}

/// The merge of what `question` found, or why it isn't made.
fn confirmed(
    pull_request: PullRequestKey,
    question: &Question,
    arguments: &MergeArgs,
) -> Result<Confirmed, String> {
    let standing = &question.standing;
    if let Some(held) = &standing.held {
        return Err(held.reason(&standing.base));
    }
    still_at(&standing.head, arguments)?;
    if !standing.against.is_empty() && !arguments.anyway {
        return Err("Pass --anyway to merge it despite that".into());
    }
    let method = *standing
        .methods
        .first()
        .ok_or("GitHub's answer names no way of merging it")?;
    let message = if method.makes_a_commit() {
        let message = question.message.clone().unwrap_or_default();
        if message.title.is_empty() {
            return Err("The commit it makes needs a --title".into());
        }
        Some(message)
    } else if arguments.title.is_some() || arguments.body.is_some() {
        return Err("Its commits go in as they are, so leave out --title and --body".into());
    } else {
        None
    };
    Ok(Confirmed {
        pull_request,
        head: standing.head.clone(),
        base: standing.base.clone(),
        method,
        message,
        despite: standing.against.clone(),
    })
}

/// Whether a merge that failed so may have reached the daemon, and GitHub.
fn may_have_arrived(error: &ControlError) -> bool {
    match error {
        ControlError::Remote {
            code, retryable, ..
        } => *code == ProtocolErrorCode::Internal && !retryable,
        ControlError::NotSent(_) | ControlError::DeviceAccess(_) => false,
        _ => true,
    }
}

fn question_json(question: &Question) -> Value {
    let standing = &question.standing;
    json!({
        "number": question.pull_request.number,
        "title": question.pull_request.title,
        "url": question.pull_request.url.as_str(),
        "commit": standing.head,
        "base": standing.base,
        "method": standing.methods.first(),
        "message": question.message,
        "left_out": question.left_out,
        "against": merging::said(&standing.against),
        "held": standing.held.as_ref().map(|held| held.reason(&standing.base)),
    })
}

/// What merging it would do, what its commit would say, and what is against
/// it.
fn question_human(question: &Question) -> String {
    let plain = super::super::format::plain;
    let standing = &question.standing;
    let head = standing.head.get(..HEAD_DIGITS).unwrap_or(&standing.head);
    let verb = standing
        .methods
        .first()
        .copied()
        .map_or("Merge", MergeMethod::verb);
    let mut lines = vec![
        format!(
            "#{} {}: {}",
            question.pull_request.number,
            plain(&question.pull_request.title),
            question.pull_request.url
        ),
        format!("{verb} {head} into {}", plain(&standing.base)),
    ];
    let listed = |title: &str, items: &[String]| {
        (!items.is_empty()).then(|| {
            let items: Vec<String> = items
                .iter()
                .map(|item| format!("  {}", plain(item)).trim_end().to_owned())
                .collect();
            format!("{title}:\n{}", items.join("\n"))
        })
    };
    if let Some(message) = &question.message {
        let mut said = vec![message.title.clone()];
        if !message.body.is_empty() {
            said.push(String::new());
            said.extend(message.body.lines().map(str::to_owned));
        }
        lines.extend(listed("Its commit says", &said));
    }
    lines.extend(listed(
        "Left out of GitHub's proposed message",
        &question.left_out,
    ));
    lines.extend(listed("Against it", &merging::said(&standing.against)));
    if standing.without_checks {
        lines.push("No checks run on it.".into());
    }
    if let Some(held) = &standing.held {
        lines.push(format!(
            "Can't be merged now. {}",
            held.reason(&standing.base)
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests;
