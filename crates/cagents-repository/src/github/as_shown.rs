//! Merging or closing a pull request as the person was shown it: once, now,
//! and at that commit, or not at all.

use super::*;

/// What the commit of a merge is.
#[derive(Debug, Clone, Copy)]
pub enum MergeCommit<'a> {
    /// What the person was shown, word for word. A merge that makes no commit
    /// of its own has no message.
    Shown {
        method: MergeMethod,
        message: Option<&'a MergeMessage>,
    },
    /// What GitHub proposes, without the lines that credit an AI.
    Proposed,
}

/// What came of asking once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecisionOutcome {
    Done,
    /// It wasn't done, and why.
    Refused(String),
    /// GitHub's answer was lost, so it may have been.
    Unknown,
}

/// Merges `key` into `into` if GitHub finds it ready at `head`, which is asked
/// first: what the person was shown may be a while old. GitHub itself refuses
/// nothing over a check its rules don't require, and may let an administrator
/// past the rules it has. So only what it said is ready is merged, and not what
/// it is still working out.
pub fn merge_as_shown(
    api: &dyn GitHubReviewApi,
    key: &PullRequestKey,
    head: &str,
    into: &str,
    commit: MergeCommit<'_>,
    cancellation: &CancellationToken,
) -> DecisionOutcome {
    let refused = |reason: &str| DecisionOutcome::Refused(reason.into());
    let now = match read_as_shown(api, key, head, cancellation) {
        Ok(now) => now,
        Err(reason) => return DecisionOutcome::Refused(reason),
    };
    let (Some(ready), Some(pull_request)) = (now.merge, &now.metadata) else {
        return refused("GitHub didn't say whether it can be");
    };
    if pull_request.base_ref_name != into {
        return DecisionOutcome::Refused(format!(
            "it goes into {} by now, not {into}",
            pull_request.base_ref_name
        ));
    }
    if let Some(reason) = ready.held_back(pull_request) {
        return DecisionOutcome::Refused(reason);
    }
    let id = &now.context.pull_request_id;
    let proposed;
    let (method, message) = match commit {
        MergeCommit::Shown { method, message } => (method, message),
        MergeCommit::Proposed => {
            let method = ready.method;
            proposed = match api.proposed_merge_message(&key.repository, id, method, cancellation) {
                Ok(message) => message.map(|message| MergeMessage {
                    body: ai_credit::left_out(&message.body).0,
                    ..message
                }),
                Err(error) => return DecisionOutcome::Refused(error.reported_detail()),
            };
            (method, proposed.as_ref())
        }
    };
    outcome(api.merge_pull_request(&key.repository, id, head, method, message, cancellation))
}

/// Closes `key` without merging it, and keeps its branch, if its last commit
/// is still `head`.
pub fn close_as_shown(
    api: &dyn GitHubReviewApi,
    key: &PullRequestKey,
    head: &str,
    cancellation: &CancellationToken,
) -> DecisionOutcome {
    match read_as_shown(api, key, head, cancellation) {
        Ok(now) => outcome(api.close_pull_request(
            &key.repository,
            &now.context.pull_request_id,
            cancellation,
        )),
        Err(reason) => DecisionOutcome::Refused(reason),
    }
}

/// How `key` stands now, unless it is over or has commits the person wasn't
/// shown.
fn read_as_shown(
    api: &dyn GitHubReviewApi,
    key: &PullRequestKey,
    head: &str,
    cancellation: &CancellationToken,
) -> Result<ReviewRefresh, String> {
    key.validate().map_err(|error| error.to_string())?;
    let now = api
        .review_refresh(key, cancellation)
        .map_err(|error| error.reported_detail())?;
    match now.metadata.as_ref().map(|it| it.state.0.as_str()) {
        None | Some("OPEN") => {}
        Some("MERGED") => return Err("it had already been merged".into()),
        Some(_) => return Err("it had been closed".into()),
    }
    if now.context.head_oid != head {
        return Err("its branch has new commits, which you haven't seen yet".into());
    }
    Ok(now)
}

fn outcome(answer: Result<ReviewMutationOutcome<()>, GitHubError>) -> DecisionOutcome {
    match answer {
        Ok(ReviewMutationOutcome::Applied(())) => DecisionOutcome::Done,
        Ok(ReviewMutationOutcome::NotApplied { failure }) => DecisionOutcome::Refused(
            failure
                .message
                .strip_prefix("GitHub refused: ")
                .map_or_else(|| failure.to_string(), str::to_owned),
        ),
        Ok(ReviewMutationOutcome::OutcomeUnknown { .. }) => DecisionOutcome::Unknown,
        Err(error) => DecisionOutcome::Refused(error.reported_detail()),
    }
}
