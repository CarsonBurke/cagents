//! Merging or closing a pull request as the person was shown it: once, now,
//! and at that commit, or not at all.

use super::*;

/// What came of asking once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecisionOutcome {
    Done,
    /// It wasn't done, and why.
    Refused(String),
    /// GitHub's answer was lost, so it may have been.
    Unknown,
}

/// Merges `key` into `into` if GitHub still finds it ready at `head`, which
/// is asked first: what the person was shown may be a while old, and GitHub
/// itself refuses nothing over a check its rules don't require.
pub fn merge_as_shown(
    api: &dyn GitHubReviewApi,
    key: &PullRequestKey,
    head: &str,
    into: &str,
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
    // It is often still working it out right after another merge moved the
    // base. It finishes before it merges, and refuses what its rules don't
    // allow; checks they don't require are left to this.
    let judged = Mergeability {
        status: match (ready.status, ready.checks) {
            (MergeStatus::Unknown, None | Some(ChecksOutcome::Passed)) => MergeStatus::Ready,
            (MergeStatus::Unknown, Some(_)) => MergeStatus::ChecksUnmet,
            (status, _) => status,
        },
        ..ready
    };
    if let Some(reason) = judged.held_back(pull_request) {
        return DecisionOutcome::Refused(reason);
    }
    outcome(api.merge_pull_request(
        &key.repository,
        &now.context.pull_request_id,
        head,
        ready.method,
        cancellation,
    ))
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
