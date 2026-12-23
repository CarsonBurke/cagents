//! What the person decides about a pull request, or about a branch without
//! one; see [`crate::work::act`]. Each is carried out here once, while the
//! request waits, and nothing of it is kept.

mod branch;

pub(super) use branch::home;
use branch::{Branch, Pushed};

use super::Handle;
use crate::{
    github::{
        CreatePullRequestRequest, DecisionOutcome, GitHubError, GitHubService, MergeCommit,
        PullRequestCreationOutcome, close_as_shown, merge_as_shown,
    },
    host::state::SharedHost,
    process::{CancellationToken, ProcessExecutor},
    repository::RepositoryService,
    work::{
        Forge, Scope,
        act::{Act, Outcome, PUSHED_WITHIN},
    },
};

impl Handle {
    /// Does `act`, which may take as long as a push and its hooks do. An
    /// error means that nothing was tried.
    pub(in crate::host) fn act(&self, host: &SharedHost, mut act: Act) -> Result<Outcome, String> {
        if let Act::Open { project, .. } = &mut act {
            let mut named = self.resolve(host, &Scope::Project(project.clone()))?;
            *project = named.remove(0).repository;
        }
        let outcome = carry_out(
            &act,
            &GitHubService::system("gh"),
            &RepositoryService::system("git").gives_hooks(PUSHED_WITHIN),
            &self.0.cancellation,
        );
        self.read_again(&act);
        Ok(outcome)
    }

    /// Has GitHub read soon for the projects `act` is about, whatever came of
    /// it: a refusal says that the board shows something older too.
    fn read_again(&self, act: &Act) {
        let mut shared = self.shared();
        for (path, tracked) in &mut shared.projects {
            let is_about_it = match act {
                Act::Open { project, .. } => path == project,
                Act::Merge { pull_request, .. } | Act::Close { pull_request, .. } => {
                    tracked.snapshot.as_ref().is_some_and(|snapshot| {
                        snapshot
                            .repository
                            .same_repository(&pull_request.repository)
                    })
                }
            };
            if is_about_it && tracked.forge != Forge::NotGitHub {
                tracked.poll_requested = true;
                tracked.fresh_requested = true;
            }
        }
        drop(shared);
        self.0.forge.notify();
    }
}

/// Does `act` once. A project is named by its repository.
fn carry_out<E: ProcessExecutor, G: ProcessExecutor>(
    act: &Act,
    gh: &GitHubService<E>,
    git: &RepositoryService<G>,
    cancellation: &CancellationToken,
) -> Outcome {
    match act {
        Act::Merge {
            pull_request,
            head,
            into,
        } => decided(
            merge_as_shown(
                gh,
                pull_request,
                head,
                into,
                MergeCommit::Proposed,
                cancellation,
            ),
            Outcome::Merged,
        ),
        Act::Close { pull_request, head } => decided(
            close_as_shown(gh, pull_request, head, cancellation),
            Outcome::Closed,
        ),
        Act::Open {
            project,
            branch,
            head,
            into,
            repository,
            pushed_to,
        } => Branch::of(project, branch, into, gh, git, cancellation)
            .and_then(|branch| {
                branch.goes(repository, pushed_to)?;
                open(&branch, head, into, gh, git, cancellation)
            })
            .unwrap_or_else(|reason| Outcome::Refused { reason }),
    }
}

fn decided(outcome: DecisionOutcome, done: Outcome) -> Outcome {
    match outcome {
        DecisionOutcome::Done => done,
        DecisionOutcome::Refused(reason) => Outcome::Refused { reason },
        DecisionOutcome::Unknown => Outcome::Unknown { reason: None },
    }
}

/// Pushes `head` and opens a pull request for it. An error says why nothing
/// was opened.
fn open<E: ProcessExecutor, G: ProcessExecutor>(
    branch: &Branch,
    head: &str,
    into: &str,
    gh: &GitHubService<E>,
    git: &RepositoryService<G>,
    cancellation: &CancellationToken,
) -> Result<Outcome, String> {
    let text = branch.text(head, git, cancellation)?;
    // Looked for before anything is pushed, which would add to a pull request
    // that the person was never shown.
    let there = branch.open_pull_requests(gh, cancellation).map_err(why)?;
    if let Some(pull) = there.first() {
        return Err(format!(
            "#{} is already open for it, into {}",
            pull.number, pull.base_ref_name
        ));
    }
    match branch.push(head, git, cancellation)? {
        Pushed::Done => {}
        Pushed::Unsure(reason) => {
            let reason = format!(
                "It isn't known whether the branch was pushed, so no pull request was opened: {reason}"
            );
            return Ok(Outcome::Unknown {
                reason: Some(reason),
            });
        }
    }
    let request = CreatePullRequestRequest {
        repository: branch.base.clone(),
        base: into.to_owned(),
        head: branch.selector(),
        title: text.title,
        body: text.body,
        draft: false,
        labels: Vec::new(),
        reviewers: Vec::new(),
    };
    let only_pushed = |reason: String| format!("the branch was pushed, but {reason}");
    let failure = match gh.create(&request, cancellation) {
        Ok(PullRequestCreationOutcome::Created { key, url, .. }) => {
            return Ok(Outcome::Opened {
                number: key.number,
                url: url.to_string(),
            });
        }
        Ok(PullRequestCreationOutcome::NotCreated { failure }) => {
            return Err(only_pushed(failure.reported_detail()));
        }
        Ok(PullRequestCreationOutcome::OutcomeUnknown { failure }) => failure,
        Err(error) => return Err(only_pushed(why(error))),
    };
    // `gh` fails in the same way when GitHub refuses and when its answer is
    // lost, so what is there says which it was.
    let its_own = branch
        .open_pull_requests(gh, cancellation)
        .map(|pulls| {
            pulls
                .into_iter()
                .find(|pull| pull.head_ref_oid == head && pull.base_ref_name == into)
        })
        .ok();
    match its_own {
        Some(Some(pull)) => Ok(Outcome::Opened {
            number: pull.number,
            url: pull.url.to_string(),
        }),
        Some(None) if says_no(&failure.reported_detail()) => {
            Err(only_pushed(failure.reported_detail()))
        }
        Some(None) | None => Ok(Outcome::Unknown {
            reason: Some(format!(
                "GitHub's answer was lost, so a pull request may have been opened: {}",
                failure.reported_detail()
            )),
        }),
    }
}

/// Whether what `gh pr create` failed with is a refusal, rather than a
/// gateway or a connection that failed after GitHub may have done it.
fn says_no(detail: &str) -> bool {
    ["GraphQL: ", "HTTP 4", "already exists"]
        .iter()
        .any(|refusal| detail.contains(refusal))
        && !detail.contains("Something went wrong")
}

fn why(error: GitHubError) -> String {
    error.reported_detail()
}

#[cfg(test)]
mod tests;
