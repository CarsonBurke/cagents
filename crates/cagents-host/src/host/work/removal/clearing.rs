//! Whether a landed worktree may be cleared together with others. The person
//! sees a list and not each worktree's plan, so whatever one might miss is
//! left for a decision about that worktree alone.
use std::time::Duration;

use super::{Handle, SharedHost, Subject, analysis};
use crate::{
    repository::{CancellationToken, RepositoryService, ignored_beyond},
    work::{
        ACTIVE_WINDOW_MS, ActivitySource, ClearingPlan, Item, PlanClearing, PullRequestState,
        RemovalPlan,
    },
    worktree_content::{Inspection, Verdict},
};

/// Names listed in one line before "and N more".
const NAMED: usize = 3;

impl Handle {
    pub(in crate::host) fn clearing_plan(
        &self,
        host: &SharedHost,
        request: &PlanClearing,
    ) -> Result<ClearingPlan, String> {
        let subject = self.subject(host, &request.scope, &request.item)?;
        let (plan, stays) = self.clearing_plan_of(host, &subject, &self.0.cancellation)?;
        Ok(ClearingPlan {
            plan,
            stays: stays.map(|stays| stays.to_string()),
        })
    }

    /// [`Self::clearing_plan`] for a card already found, with why it stays.
    pub(in crate::host::work) fn clearing_plan_of(
        &self,
        host: &SharedHost,
        subject: &Subject,
        cancellation: &CancellationToken,
    ) -> Result<(RemovalPlan, Option<Stays>), String> {
        let path = &subject.request.path;
        let inspection =
            analysis::inspect(&subject.request, cancellation).map_err(|error| error.to_string())?;
        let plan = subject.plan(inspection);
        let repository = RepositoryService::system("git");
        let now_ms = crate::chat::now_ms().unwrap_or_default();
        let default = repository
            .default_branch_ref(path, cancellation)
            .map_err(|error| error.to_string())?;
        let stays = super::restore::lock_of(&subject.item.project, &plan.inspection, cancellation)?
            .or_else(|| {
                self.landing_ref(subject, &plan.inspection, default, cancellation)
                    .map_or_else(Some, |landing| loses(&plan, landing.as_deref()))
            })
            .map(Stays::Lasting)
            .or_else(|| stashed(&repository, &plan.inspection, cancellation).map(Stays::Lasting))
            .or_else(|| in_recent_use(&subject.item, now_ms).map(Stays::Passing))
            .or_else(
                || match repository.disposable_ignored_directories(path, cancellation) {
                    Ok(disposable) => holds_ignored(&plan, &disposable).map(Stays::Lasting),
                    Err(error) => Some(Stays::Lasting(format!(
                        "the project's list of disposable folders can't be read: {error}"
                    ))),
                },
            )
            // Last, since it reads every process.
            .or_else(|| {
                super::super::super::worktree_removal::ensure_removable_now(host, path)
                    .err()
                    .map(Stays::Passing)
            });
        Ok((plan, stays))
    }
}

/// Why a landed worktree stays.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::host::work) enum Stays {
    /// Something uses it, or may.
    Passing(String),
    /// Something in it changed within the last day, which is over after this.
    Until(Duration),
    /// Its removal would lose what it holds, or it couldn't be read or
    /// removed.
    Lasting(String),
}

impl std::fmt::Display for Stays {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Passing(reason) | Self::Lasting(reason) => reason,
            Self::Until(_) => "something in it changed within the last day",
        })
    }
}

/// What removing the planned worktree, and perhaps its branch, would lose.
fn loses(plan: &RemovalPlan, default: Option<&str>) -> Option<String> {
    let inspection = &plan.inspection;
    if inspection.verdict != Verdict::Landed {
        return Some(plan.summary());
    }
    // Merged into another pull request's branch, it may never reach the
    // default one, and that branch may go.
    if let Some(landed) = inspection.landed_in.as_deref()
        && Some(landed) != default
    {
        return Some(format!(
            "it landed in {}, not in the default branch",
            landed
                .strip_prefix("refs/remotes/")
                .or_else(|| landed.strip_prefix("refs/heads/"))
                .unwrap_or(landed)
        ));
    }
    (inspection.token.is_none() || !inspection.nested.is_empty() || !inspection.filtered.is_empty())
        .then(|| "removal would delete files Git doesn't hold".to_owned())
}

/// Whether changes made in the inspected worktree wait in the stash, where
/// nobody might think to look once it is gone.
fn stashed(
    repository: &RepositoryService,
    inspection: &Inspection,
    cancellation: &CancellationToken,
) -> Option<String> {
    let been_at = crate::project_location::git_directories(&inspection.path)
        .ok_or_else(|| "its Git directory can't be found".to_owned())
        .and_then(|git| analysis::been_at(&git.private));
    let mut been_at = match been_at {
        Ok(been_at) => been_at,
        Err(error) => return Some(format!("the commits it was at can't be read: {error}")),
    };
    been_at.extend(
        inspection
            .head
            .as_ref()
            .map(|head| head.clone().into_bytes()),
    );
    match repository.has_stashed_work(
        &inspection.path,
        inspection.branch.as_deref(),
        &been_at,
        cancellation,
    ) {
        Ok(false) => None,
        Ok(true) => Some("it has changes stashed on its branch".to_owned()),
        Err(error) => Some(format!("the stash can't be read: {error}")),
    }
}

/// Work goes on in a worktree its agent only reaches from outside, where no
/// process or session shows it.
fn in_recent_use(item: &Item, now_ms: u64) -> Option<String> {
    let local = item
        .last_activity
        .filter(|activity| match activity.source {
            ActivitySource::Commit | ActivitySource::Files | ActivitySource::Session => true,
            ActivitySource::Created | ActivitySource::PullRequest => false,
        })
        .map(|activity| activity.at_unix_ms);
    // After a merge commit the branch has no commits of its own, so its last
    // one doesn't count as its activity.
    let merged = item
        .pull_request
        .as_ref()
        .filter(|pull_request| pull_request.state == PullRequestState::Merged)
        .and(item.head.as_ref())
        .and_then(|head| head.committed_at_unix_ms);
    let at = local.max(merged)?;
    (now_ms.saturating_sub(at) <= ACTIVE_WINDOW_MS).then(|| {
        format!(
            "it was worked in within the last {} hours",
            ACTIVE_WINDOW_MS / (60 * 60 * 1000)
        )
    })
}

/// The ignored files that go with the planned worktree and that no tool is
/// known to make again.
fn holds_ignored(plan: &RemovalPlan, disposable: &[String]) -> Option<String> {
    let inspection = &plan.inspection;
    let (made, unlisted) =
        ignored_beyond(disposable, &inspection.ignored, inspection.ignored_total);
    if made.is_empty() && unlisted == 0 {
        return None;
    }
    let more = made.len().saturating_sub(NAMED) + unlisted;
    let mut names = made
        .into_iter()
        .take(NAMED)
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if more > 0 {
        names.push(format!("{more} more"));
    }
    Some(format!("it holds ignored files: {}", names.join(", ")))
}

#[cfg(test)]
mod tests;
