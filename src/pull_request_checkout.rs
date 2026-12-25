//! Checking a pull request out into a worktree: what the checkout needs, the
//! plan a person confirms, and the creation or reconciliation that follows.
//! The app runs it on this computer and the daemon for a window on another.

use crate::{
    github::{GitHubRepoKey, GitHubService, PullRequestKey},
    repository::{
        CancellationToken, CommandSpec, CreateWorktreeRequest, ExistingPrCheckoutPlan,
        ExistingPrCheckoutRequest, LocalRefRecord, Oid, PrCheckoutDisposition, PrCheckoutTracking,
        PrWorktreeCreationConsent, ProcessExecutor, RefListing, RemoteRecord, RepositoryError,
        RepositoryService, SystemProcessExecutor, ValidatedBranchName, VerifiedPrCheckout,
        WorktreeInput, WorktreeOperationReport, WorktreeOperationStore, WorktreeProgress,
        WorktreeRecord,
    },
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// A checkout always starts from the exact commit shown by the review. The
/// private fetch ref can move when another window refreshes the same PR.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutTarget {
    pub repository: PathBuf,
    pub number: u64,
    pub head: Oid,
    pub pull_request: Option<PullRequestKey>,
    pub head_ref_name: String,
    pub head_repository: Option<GitHubRepoKey>,
}

impl CheckoutTarget {
    /// A caller without a forge identity can still request a local commit checkout.
    pub fn read_only(repository: PathBuf, number: u64, head: Oid) -> Self {
        Self {
            repository,
            number,
            head,
            pull_request: None,
            head_ref_name: String::new(),
            head_repository: None,
        }
    }

    pub fn suggested_branch(&self) -> String {
        if self.head_ref_name.is_empty() {
            format!("pr/{}", self.number)
        } else {
            self.head_ref_name.clone()
        }
    }
}

/// Executes an already confirmed immutable request. The journal records every
/// effect before Git starts and reconciles an interrupted checkout on reopen.
pub fn create(
    store: &impl WorktreeOperationStore,
    request: &CreateWorktreeRequest,
    consent: Option<&PrWorktreeCreationConsent>,
    cancellation: &CancellationToken,
) -> WorktreeOperationReport {
    create_with_progress(store, request, consent, 1, cancellation, &())
}

/// Executes an already confirmed immutable worktree request while streaming
/// progress updates to `progress` (shared between `cagents-ui` and `ceditor`).
pub fn create_with_progress(
    store: &impl WorktreeOperationStore,
    request: &CreateWorktreeRequest,
    consent: Option<&PrWorktreeCreationConsent>,
    generation: u64,
    cancellation: &CancellationToken,
    progress: &impl WorktreeProgress,
) -> WorktreeOperationReport {
    let service = RepositoryService::system("git");
    match consent {
        Some(consent) => service.create_worktree_journaled_for_pr(
            store,
            request,
            consent,
            generation,
            cancellation,
            progress,
        ),
        None => {
            service.create_worktree_journaled(store, request, generation, cancellation, progress)
        }
    }
}

/// Resolves a worktree creation draft through the PR-consent path when
/// `consent` is present, or the ordinary worktree resolution path otherwise.
pub fn resolve_request(
    input: &WorktreeInput,
    consent: Option<&PrWorktreeCreationConsent>,
    cancellation: &CancellationToken,
) -> Result<CreateWorktreeRequest, RepositoryError> {
    let service = RepositoryService::system("git");
    match consent {
        Some(consent) => service.resolve_worktree_request_for_pr(input, consent, cancellation),
        None => service.resolve_worktree_request(input, cancellation),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedCheckout {
    pub repository: PathBuf,
    /// Remote-qualified input lets the shared journal fetch and set upstream.
    pub branch_input: String,
    pub base: String,
    pub existing_worktree: Option<PathBuf>,
    /// Existing checkouts are reconciled only after an explicit confirmation.
    pub reconciliation: Option<ExistingPrCheckoutPlan>,
    pub creation_consent: Option<PrWorktreeCreationConsent>,
    existing_request: Option<ExistingPrCheckoutRequest>,
    pub notice: String,
}

/// Validated next step produced by [`PreparedCheckout::into_plan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreparedPlan {
    ReconcileExisting {
        reconciliation: Box<ExistingPrCheckoutPlan>,
        notice: String,
    },
    CreateNew {
        repository: PathBuf,
        branch_input: String,
        base: String,
        creation_consent: Option<Box<PrWorktreeCreationConsent>>,
        notice: String,
    },
}

impl PreparedCheckout {
    /// Enforces that an existing worktree carries a verified reconciliation
    /// plan and (when `require_pr_consent` is set) a new PR checkout carries
    /// reviewed creation consent.
    pub fn validate(&self, require_pr_consent: bool) -> Result<(), String> {
        if self.reconciliation.is_some() {
            return Ok(());
        }
        if self.existing_worktree.is_some() {
            return Err("Prepare the existing worktree again before opening it.".into());
        }
        if require_pr_consent && self.creation_consent.is_none() {
            return Err(
                "New PR checkout has no reviewed creation consent. Prepare it again.".into(),
            );
        }
        Ok(())
    }

    /// Consumes this prepared checkout into its validated [`PreparedPlan`].
    pub fn into_plan(self, require_pr_consent: bool) -> Result<PreparedPlan, String> {
        self.validate(require_pr_consent)?;
        if let Some(reconciliation) = self.reconciliation {
            return Ok(PreparedPlan::ReconcileExisting {
                reconciliation: Box::new(reconciliation),
                notice: self.notice,
            });
        }
        Ok(PreparedPlan::CreateNew {
            repository: self.repository,
            branch_input: self.branch_input,
            base: self.base,
            creation_consent: self.creation_consent.map(Box::new),
            notice: self.notice,
        })
    }
}

#[cfg(any(test, feature = "test-support"))]
impl PreparedCheckout {
    /// What [`prepare`] reports when a worktree already holds the pull
    /// request's branch: `reconciliation`, offered for confirmation. Tests
    /// build it here because [`prepare`] asks GitHub for the head first.
    pub fn reconciling(reconciliation: ExistingPrCheckoutPlan, branch: &str) -> Self {
        let request = reconciliation.request().clone();
        Self {
            repository: request.repository.clone(),
            branch_input: branch.to_owned(),
            base: String::new(),
            existing_worktree: Some(request.worktree.clone()),
            creation_consent: None,
            notice: format!(
                "Open the existing worktree for PR branch {branch}. {}",
                reconciliation.notice()
            ),
            existing_request: Some(request),
            reconciliation: Some(reconciliation),
        }
    }
}

/// Both shells fence the backend's completed receipt to the review that the
/// user confirmed. No filesystem lookup or Git command runs on the UI thread.
pub fn verified_existing_path(
    target: &CheckoutTarget,
    plan: &ExistingPrCheckoutPlan,
    receipt: &VerifiedPrCheckout,
) -> Result<PathBuf, String> {
    let request = plan.request();
    let expected_local_head = if matches!(
        plan.disposition(),
        PrCheckoutDisposition::OpenPreservingLocal
            | PrCheckoutDisposition::RepairTrackingPreservingLocal
    ) {
        plan.local_head()
    } else {
        &request.expected_head
    };
    let upstream = match request.tracking {
        PrCheckoutTracking::RemoteBranch => Some(format!(
            "refs/remotes/{}/{}",
            request.remote,
            request.head_branch.as_str()
        )),
        PrCheckoutTracking::ReadOnly => None,
    };
    if request.repository != target.repository
        || request.expected_head != target.head
        || request.head_branch.as_str() != target.head_ref_name
        || !target
            .head_repository
            .as_ref()
            .is_some_and(|source| source.same_repository(&request.head_repository))
        || receipt.path() != plan.path()
        || receipt.disposition() != plan.disposition()
        || receipt.head() != expected_local_head
        || receipt.branch() != &request.branch
        || receipt.upstream() != upstream.as_deref()
    {
        return Err("The worktree no longer matches this review. Prepare it again.".into());
    }
    Ok(receipt.path().to_owned())
}

pub trait CheckoutGit {
    fn remotes(&self) -> Result<Vec<RemoteRecord>, String>;
    fn refs(&self) -> Result<RefListing, String>;
    fn worktrees(&self) -> Result<Vec<WorktreeRecord>, String>;
    fn add_remote(&self, name: &str, url: &str) -> Result<(), String>;
    /// Whether `commit` is known to have history that `head` doesn't.
    fn holds_other_commits(&self, commit: &Oid, head: &Oid) -> Result<bool, String>;
}

struct LocalGit<'a> {
    repository: &'a Path,
    cancellation: &'a CancellationToken,
}
impl CheckoutGit for LocalGit<'_> {
    fn remotes(&self) -> Result<Vec<RemoteRecord>, String> {
        RepositoryService::system("git")
            .remotes(self.repository, self.cancellation)
            .map_err(|error| error.to_string())
    }
    fn refs(&self) -> Result<RefListing, String> {
        let command = RepositoryService::system("git").refs_command(self.repository);
        let output = SystemProcessExecutor
            .execute(&command, self.cancellation)
            .map_err(|error| error.to_string())?;
        let output = output
            .require_success(Path::new("git"))
            .map_err(|error| error.to_string())?;
        crate::repository::parse_refs(&output.stdout).map_err(|error| error.to_string())
    }
    fn worktrees(&self) -> Result<Vec<WorktreeRecord>, String> {
        RepositoryService::system("git")
            .list_worktrees(self.repository, self.cancellation)
            .map_err(|error| error.to_string())
    }
    fn add_remote(&self, name: &str, url: &str) -> Result<(), String> {
        if self.cancellation.is_cancelled() {
            return Err("The checkout was cancelled.".into());
        }
        let command = CommandSpec::new("git")
            .args(["-c", "core.fsmonitor=false", "remote", "add", name, url])
            .cwd(self.repository)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR");
        let output = SystemProcessExecutor
            // Git writes the address and what to fetch one after the other. A
            // cancel in between would leave a remote that later checkouts take
            // for a whole one, so this short command always finishes.
            .execute(&command, &CancellationToken::default())
            .map_err(|error| error.to_string())?;
        output
            .require_success(Path::new("git"))
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
    fn holds_other_commits(&self, commit: &Oid, head: &Oid) -> Result<bool, String> {
        let service = RepositoryService::system("git");
        let command = service.git_read(
            self.repository,
            [
                "merge-base",
                "--is-ancestor",
                commit.as_str(),
                head.as_str(),
            ],
        );
        // Any other failure is a head that isn't here yet. Creating the
        // worktree fetches it and asks again.
        service
            .run(&command, self.cancellation)
            .map(|output| output.exit_code == Some(1))
            .map_err(|error| error.to_string())
    }
}

/// Lets go of what an interrupted checkout of `target`, recorded in `store`,
/// still holds, or says why it can't. For a person who asks for the pull
/// request again, before [`prepare`].
pub fn release_interrupted(
    store: &impl WorktreeOperationStore,
    target: &CheckoutTarget,
    cancellation: &CancellationToken,
) -> Result<(), String> {
    let (Some(_), Some(head_repository)) = (&target.pull_request, &target.head_repository) else {
        return Ok(());
    };
    match RepositoryService::system("git").release_interrupted_pr_creations(
        store,
        &target.repository,
        head_repository,
        &target.head_ref_name,
        cancellation,
    ) {
        Ok(None) => Ok(()),
        Ok(Some(kept)) => Err(kept),
        // A worktree that is still locked is refused with a reason later.
        Err(error) => {
            tracing::warn!(%error, "could not look for interrupted pull request checkouts");
            Ok(())
        }
    }
}

pub fn prepare(
    target: &CheckoutTarget,
    cancellation: &CancellationToken,
) -> Result<PreparedCheckout, String> {
    if target.pull_request.is_none() {
        return Ok(PreparedCheckout {
            repository: target.repository.clone(),
            branch_input: target.suggested_branch(),
            base: target.head.as_str().to_owned(),
            existing_worktree: None,
            reconciliation: None,
            creation_consent: None,
            existing_request: None,
            notice: "Read-only commit checkout; no PR branch upstream is known.".into(),
        });
    }
    let head = GitHubService::system("gh")
        .checkout_head(
            target
                .pull_request
                .as_ref()
                .ok_or("No forge checkout identity")?,
            cancellation,
        )
        .map_err(|error| error.to_string())?;
    let mut prepared = plan(
        target,
        &head,
        &LocalGit {
            repository: &target.repository,
            cancellation,
        },
    )?;
    if let Some(request) = &prepared.existing_request {
        let reconciliation = prepare_existing_confirmation(
            &RepositoryService::system("git"),
            request,
            cancellation,
        )?;
        prepared.notice = format!("{} {}", prepared.notice, reconciliation.notice());
        prepared.reconciliation = Some(reconciliation);
    }
    Ok(prepared)
}

/// All alternatives only prepare a confirmation. Opening preserved local work
/// must remain an explicit decision and still needs a verified worker receipt.
pub fn prepare_existing_confirmation<E: ProcessExecutor>(
    service: &RepositoryService<E>,
    request: &ExistingPrCheckoutRequest,
    cancellation: &CancellationToken,
) -> Result<ExistingPrCheckoutPlan, String> {
    match service.prepare_existing_pr_checkout(request, cancellation) {
        Ok(plan) => Ok(plan),
        Err(error) if cancellation.is_cancelled() => Err(error.to_string()),
        Err(error) => match service.prepare_existing_pr_checkout_preserving_local(request, cancellation) {
            Ok(plan) => Ok(plan),
            Err(preserve) if cancellation.is_cancelled() => Err(preserve.to_string()),
            // Nothing about local work stands in the way, so nor would it for
            // the last way.
            Err(preserve) if preserve.to_string() == error.to_string() => Err(error.to_string()),
            Err(preserve) => service.prepare_existing_pr_checkout_repairing_tracking_and_preserving_local(request, cancellation)
                .map_err(|repair| format!("{error} Opening without changes is unavailable: {preserve} Configuring only the missing upstream while keeping local work is also unavailable: {repair}")),
        },
    }
}

/// Resolve identity before creating anything. Existing branches are never reset;
/// the durable worktree service later verifies and fast-forwards them safely.
pub fn plan(
    target: &CheckoutTarget,
    head: &crate::github::checkout::CheckoutHead,
    git: &impl CheckoutGit,
) -> Result<PreparedCheckout, String> {
    if head.oid != target.head.as_str()
        || head.branch != target.head_ref_name
        || !target
            .head_repository
            .as_ref()
            .is_some_and(|source| source.same_repository(&head.repository))
    {
        return Err(
            "The pull request branch, source or head changed. Check it out again once its review updates.".into(),
        );
    }
    let remotes = git.remotes()?;
    let RefListing {
        local: refs,
        remote: remote_refs,
        ..
    } = git.refs()?;
    let worktrees = git.worktrees()?;
    let matches_remote = |remote: &RemoteRecord| {
        let matches = |url: &str| {
            crate::github::remote_repository_key(url)
                .is_some_and(|repo| repo.same_repository(&head.repository))
        };
        remote.fetch_url.as_deref().is_some_and(matches)
            && remote.push_url.as_deref().is_none_or(matches)
    };
    let existing_remote = remotes.iter().find(|remote| matches_remote(remote));
    let remote = existing_remote
        .map(|remote| remote.name.clone())
        .unwrap_or_else(|| {
            let base = format!("pr-{}", head.repository.owner);
            let mut name = base.clone();
            let mut suffix = 2;
            while remotes.iter().any(|remote| remote.name == name) {
                name = format!("{base}-{suffix}");
                suffix += 1;
            }
            name
        });
    // The remote through which a local branch tracks the pull request's own.
    let tracked_remote = |local: &LocalRefRecord| {
        let upstream = local.upstream.as_ref()?;
        remotes
            .iter()
            .filter(|remote| matches_remote(remote))
            .find(|remote| {
                upstream.as_str() == format!("refs/remotes/{}/{}", remote.name, head.branch)
            })
            .map(|remote| remote.name.clone())
    };
    // A branch without an upstream is of the repository this clone fetches
    // from, so its name alone makes it the pull request's only there. Anywhere
    // else it can be one that has nothing to do with it, as `main` is.
    let default_remote = remotes
        .iter()
        .find(|remote| remote.name == "origin")
        .or_else(|| (remotes.len() == 1).then(|| &remotes[0]));
    let default_is_head = default_remote.is_some_and(matches_remote);
    let head_reference = format!("refs/heads/{}", head.branch);
    let is_head_branch = |local: &LocalRefRecord| {
        tracked_remote(local).is_some()
            || (default_is_head
                && local.upstream.is_none()
                && local.name.as_str() == head_reference)
    };
    let existing = refs
        .iter()
        .filter(|local| is_head_branch(local))
        .find_map(|local| {
            worktrees
                .iter()
                .find(|worktree| worktree.branch.as_deref() == Some(local.name.as_str()))
                .map(|worktree| (local, worktree))
        });
    let ensure_remote = || {
        if existing_remote.is_none() {
            let ssh = remotes
                .iter()
                .filter_map(|remote| remote.fetch_url.as_deref())
                .any(|url| url.starts_with("git@") || url.starts_with("ssh://"));
            git.add_remote(&remote, if ssh { &head.ssh_url } else { &head.clone_url })?;
        }
        Ok::<(), String>(())
    };
    if let Some((local, worktree)) = existing {
        ensure_remote()?;
        let tracking_remote = tracked_remote(local).unwrap_or_else(|| remote.clone());
        let branch = local
            .name
            .as_str()
            .strip_prefix("refs/heads/")
            .ok_or("The existing checkout does not name a local branch")?;
        return Ok(PreparedCheckout {
            repository: target.repository.clone(),
            branch_input: head.branch.clone(),
            base: String::new(),
            existing_worktree: Some(worktree.path.clone()),
            reconciliation: None,
            creation_consent: None,
            existing_request: Some(ExistingPrCheckoutRequest {
                repository: target.repository.clone(),
                worktree: worktree.path.clone(),
                branch: ValidatedBranchName::parse(branch).map_err(|e| e.to_string())?,
                head_repository: head.repository.clone(),
                head_branch: ValidatedBranchName::parse(&head.branch).map_err(|e| e.to_string())?,
                head_branch_deleted: head.branch_deleted,
                expected_head: target.head.clone(),
                remote: tracking_remote,
                tracking: if local.upstream.is_some() || (head.can_push && !head.branch_deleted) {
                    PrCheckoutTracking::RemoteBranch
                } else {
                    PrCheckoutTracking::ReadOnly
                },
            }),
            notice: format!(
                "Open the existing worktree for PR branch {}.{}",
                head.branch,
                if head.branch_deleted {
                    " The branch no longer exists on GitHub."
                } else if head.can_push {
                    ""
                } else {
                    " You do not have permission to push to the PR head."
                }
            ),
        });
    }
    let pushable = head.can_push && !head.branch_deleted;
    let named = refs
        .iter()
        .find(|local| local.name.as_str() == head_reference);
    let checked_out = |reference: &str| {
        worktrees
            .iter()
            .find(|worktree| worktree.branch.as_deref() == Some(reference))
    };
    // Another repository's branch of that name, which a new local one would
    // be mistaken for.
    let other_remote = || {
        remotes
            .iter()
            .filter(|remote| {
                !matches_remote(remote)
                    && default_remote.is_none_or(|default| default.name == remote.name)
            })
            .find(|remote| {
                let reference = format!("refs/remotes/{}/{}", remote.name, head.branch);
                remote_refs
                    .iter()
                    .any(|known| known.name.as_str() == reference)
            })
    };
    // Why commits can't be pushed from a branch of the pull request's name.
    let set_aside = match named {
        Some(local) if pushable && !is_head_branch(local) => Some(format!(
            "Your local branch {} doesn't track this pull request, so it stays as it is.",
            head.branch
        )),
        Some(local)
            if pushable
                && checked_out(local.name.as_str()).is_none()
                && git.holds_other_commits(&local.oid, &target.head)? =>
        {
            Some(format!(
                "Your local branch {} has commits that this pull request doesn't, so it stays as it is.",
                head.branch
            ))
        }
        None if pushable => other_remote().map(|remote| {
            format!(
                "{} has a branch {} of its own, so this pull request's doesn't take that name here.",
                remote.name, head.branch
            )
        }),
        _ => None,
    };
    if !pushable || set_aside.is_some() {
        let mut branch = format!("pr/{}", target.number);
        let mut suffix = 2;
        let (local, worktree) = loop {
            let local = ValidatedBranchName::parse(&branch).map_err(|e| e.to_string())?;
            let reference = local.full_ref();
            let worktree = checked_out(&reference);
            // A branch left from an earlier checkout is used again if it can
            // move forward.
            let taken = match refs.iter().find(|saved| saved.name.as_str() == reference) {
                Some(saved) if worktree.is_none() => {
                    saved.upstream.is_some() || git.holds_other_commits(&saved.oid, &target.head)?
                }
                _ => false,
            };
            if !taken {
                break (local, worktree);
            }
            branch = format!("pr/{}-{suffix}", target.number);
            suffix += 1;
        };
        let head_branch = ValidatedBranchName::parse(&head.branch).map_err(|e| e.to_string())?;
        ensure_remote()?;
        let (repository, commit) = (head.repository.clone(), target.head.clone());
        let creation_consent = match worktree {
            Some(_) => None,
            None if head.branch_deleted => Some(PrWorktreeCreationConsent::of_deleted_branch(
                repository,
                head_branch.clone(),
                commit,
                remote.clone(),
            )),
            None => Some(PrWorktreeCreationConsent::new(
                repository,
                head_branch.clone(),
                commit,
                remote.clone(),
                false,
            )),
        }
        .transpose()
        .map_err(|e| e.to_string())?;
        return Ok(PreparedCheckout {
            repository: target.repository.clone(),
            base: target.head.as_str().to_owned(),
            existing_worktree: worktree.map(|worktree| worktree.path.clone()),
            reconciliation: None,
            creation_consent,
            existing_request: worktree.map(|worktree| ExistingPrCheckoutRequest {
                repository: target.repository.clone(),
                worktree: worktree.path.clone(),
                branch: local,
                head_repository: head.repository.clone(),
                head_branch,
                head_branch_deleted: head.branch_deleted,
                expected_head: target.head.clone(),
                remote: remote.clone(),
                tracking: PrCheckoutTracking::ReadOnly,
            }),
            notice: if let Some(reason) = set_aside {
                format!(
                    "{reason} This checks out the reviewed commit on a separate local branch, {branch}; commits there cannot be pushed to the PR."
                )
            } else if head.branch_deleted {
                format!(
                    "The branch {} no longer exists on GitHub. This checks out the reviewed commit on a local branch, {branch}, that tracks nothing.",
                    head.branch
                )
            } else {
                "You do not have permission to push to the PR head. This checkout uses a read-only local branch; commits cannot be pushed to the PR.".into()
            },
            branch_input: branch,
        });
    }
    ensure_remote()?;
    let remote = named
        .and_then(tracked_remote)
        .unwrap_or_else(|| remote.clone());
    Ok(PreparedCheckout {
        repository: target.repository.clone(),
        branch_input: format!("{remote}/{}", head.branch),
        base: String::new(),
        existing_worktree: None,
        reconciliation: None,
        creation_consent: Some(
            PrWorktreeCreationConsent::new(
                head.repository.clone(),
                ValidatedBranchName::parse(&head.branch).map_err(|e| e.to_string())?,
                target.head.clone(),
                remote.clone(),
                true,
            )
            .map_err(|e| e.to_string())?,
        ),
        existing_request: None,
        notice: format!(
            "Checks out {} tracking {remote}/{}. Commits can be pushed back to PR #{}.",
            head.branch, head.branch, target.number
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        github::checkout::CheckoutHead,
        repository::{RemoteRefRecord, ValidatedRefName},
    };
    use std::cell::RefCell;
    struct FakeGit {
        remotes: Vec<RemoteRecord>,
        refs: Vec<LocalRefRecord>,
        remote_refs: Vec<RemoteRefRecord>,
        worktrees: Vec<WorktreeRecord>,
        added: RefCell<Vec<(String, String)>>,
        /// Commits with history the pull request lacks.
        others: Vec<Oid>,
    }
    impl CheckoutGit for FakeGit {
        fn remotes(&self) -> Result<Vec<RemoteRecord>, String> {
            Ok(self.remotes.clone())
        }
        fn refs(&self) -> Result<RefListing, String> {
            Ok(RefListing {
                local: self.refs.clone(),
                remote: self.remote_refs.clone(),
                ..RefListing::default()
            })
        }
        fn worktrees(&self) -> Result<Vec<WorktreeRecord>, String> {
            Ok(self.worktrees.clone())
        }
        fn add_remote(&self, name: &str, url: &str) -> Result<(), String> {
            self.added.borrow_mut().push((name.into(), url.into()));
            Ok(())
        }
        fn holds_other_commits(&self, commit: &Oid, _: &Oid) -> Result<bool, String> {
            Ok(self.others.contains(commit))
        }
    }
    #[test]
    fn a_cancelled_checkout_adds_no_remote() {
        let directory = tempfile::tempdir().unwrap();
        let repository = directory.path();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(repository)
                .args(args)
                .output()
                .unwrap()
        };
        assert!(git(&["init", "-q"]).status.success());
        let cancellation = CancellationToken::default();
        let local = LocalGit {
            repository,
            cancellation: &cancellation,
        };
        local
            .add_remote("one", "https://example.invalid/one.git")
            .unwrap();
        cancellation.cancel();
        assert!(
            local
                .add_remote("two", "https://example.invalid/two.git")
                .is_err()
        );
        assert_eq!(git(&["remote"]).stdout, b"one\n");
    }
    fn fixture() -> (CheckoutTarget, CheckoutHead, FakeGit) {
        let repo = GitHubRepoKey::new("github.com", None, "owner", "repo").unwrap();
        let mut target =
            CheckoutTarget::read_only("/repo".into(), 7, Oid::parse("a".repeat(40)).unwrap());
        target.pull_request = Some(PullRequestKey::new(repo.clone(), 7).unwrap());
        target.head_ref_name = "feature/x".into();
        target.head_repository = Some(repo.clone());
        let head = CheckoutHead {
            repository: repo,
            branch: "feature/x".into(),
            branch_deleted: false,
            oid: "a".repeat(40),
            clone_url: "https://github.com/owner/repo.git".into(),
            ssh_url: "git@github.com:owner/repo.git".into(),
            can_push: true,
        };
        let git = FakeGit {
            remotes: vec![RemoteRecord {
                name: "origin".into(),
                fetch_url: Some(head.clone_url.clone()),
                push_url: None,
                gh_resolved: None,
            }],
            refs: Vec::new(),
            remote_refs: Vec::new(),
            worktrees: Vec::new(),
            added: RefCell::new(Vec::new()),
            others: Vec::new(),
        };
        (target, head, git)
    }
    fn local_branch(name: &str, commit: char, upstream: Option<&str>) -> LocalRefRecord {
        LocalRefRecord {
            name: ValidatedRefName::parse(format!("refs/heads/{name}")).unwrap(),
            oid: Oid::parse(commit.to_string().repeat(40)).unwrap(),
            upstream: upstream.map(|name| ValidatedRefName::parse(name).unwrap()),
            head: false,
        }
    }
    #[test]
    fn same_oid_branch_or_source_change_requires_a_fresh_review_before_planning() {
        for changed in ["branch", "source", "head"] {
            let (target, mut head, git) = fixture();
            match changed {
                "branch" => head.branch = "renamed".into(),
                "source" => head.repository.owner = "other".into(),
                _ => head.oid = "b".repeat(40),
            }
            assert!(plan(&target, &head, &git).is_err(), "{changed}");
            assert!(git.added.borrow().is_empty(), "{changed}");
        }
    }

    #[test]
    fn same_repository_tracks_the_real_head_branch_without_a_new_remote() {
        let (target, head, git) = fixture();
        let plan = plan(&target, &head, &git).unwrap();
        assert_eq!(target.suggested_branch(), "feature/x");
        assert_eq!(plan.branch_input, "origin/feature/x");
        assert!(plan.base.is_empty());
        assert!(git.added.borrow().is_empty());
    }
    #[test]
    fn fork_remote_is_added_once_and_reused_by_identity() {
        let (mut target, mut head, mut git) = fixture();
        head.repository.owner = "contributor".into();
        target.head_repository = Some(head.repository.clone());
        head.clone_url = "https://github.com/contributor/repo.git".into();
        let first = plan(&target, &head, &git).unwrap();
        assert_eq!(first.branch_input, "pr-contributor/feature/x");
        assert_eq!(git.added.borrow().len(), 1);
        git.remotes.push(RemoteRecord {
            name: "their-fork".into(),
            fetch_url: Some(head.clone_url.clone()),
            push_url: None,
            gh_resolved: None,
        });
        assert_eq!(
            plan(&target, &head, &git).unwrap().branch_input,
            "their-fork/feature/x"
        );
        assert_eq!(git.added.borrow().len(), 1);
    }
    #[test]
    fn a_checked_out_tracking_branch_opens_its_existing_worktree() {
        let (target, head, mut git) = fixture();
        git.refs.push(LocalRefRecord {
            name: ValidatedRefName::parse("refs/heads/feature/x").unwrap(),
            oid: target.head.clone(),
            upstream: Some(ValidatedRefName::parse("refs/remotes/origin/feature/x").unwrap()),
            head: false,
        });
        git.worktrees = crate::repository::parse_worktree_list(
            format!(
                "worktree /existing\0HEAD {}\0branch refs/heads/feature/x\0\0",
                target.head.as_str()
            )
            .as_bytes(),
        )
        .unwrap();
        assert_eq!(
            plan(&target, &head, &git).unwrap().existing_worktree,
            Some(PathBuf::from("/existing"))
        );
        git.remotes.push(RemoteRecord {
            name: "same-repository".into(),
            fetch_url: Some(head.clone_url.clone()),
            push_url: None,
            gh_resolved: None,
        });
        git.refs[0].upstream =
            Some(ValidatedRefName::parse("refs/remotes/same-repository/feature/x").unwrap());
        assert_eq!(
            plan(&target, &head, &git).unwrap().existing_worktree,
            Some(PathBuf::from("/existing")),
            "remote aliases identify the same PR checkout"
        );
        git.worktrees.clear();
        assert_eq!(
            plan(&target, &head, &git).unwrap().branch_input,
            "same-repository/feature/x",
            "a branch left without a worktree keeps its upstream"
        );
    }

    /// Its `main` isn't the one here, whether or not that is checked out.
    #[test]
    fn a_forks_branch_never_takes_a_local_branch_that_shares_its_name() {
        for upstream in [None, Some("refs/remotes/origin/main")] {
            for checked_out in [true, false] {
                let (mut target, mut head, mut git) = fixture();
                head.repository.owner = "contributor".into();
                head.branch = "main".into();
                head.clone_url = "https://github.com/contributor/repo.git".into();
                target.head_repository = Some(head.repository.clone());
                target.head_ref_name = "main".into();
                git.refs.push(local_branch("main", 'b', upstream));
                if checked_out {
                    git.worktrees = crate::repository::parse_worktree_list(
                        format!(
                            "worktree /repo\0HEAD {}\0branch refs/heads/main\0\0",
                            "b".repeat(40)
                        )
                        .as_bytes(),
                    )
                    .unwrap();
                }
                for can_push in [true, false] {
                    head.can_push = can_push;
                    let prepared = plan(&target, &head, &git).unwrap();
                    assert_eq!(prepared.branch_input, "pr/7");
                    assert_eq!(prepared.existing_worktree, None);
                    assert_eq!(prepared.existing_request, None);
                    let consent = prepared.creation_consent.unwrap();
                    assert!(!consent.tracks_remote());
                    assert_eq!(consent.remote(), "pr-contributor");
                }
            }
        }

        let (mut target, mut head, mut git) = fixture();
        head.repository.owner = "contributor".into();
        head.clone_url = "https://github.com/contributor/repo.git".into();
        target.head_repository = Some(head.repository.clone());
        git.remotes.push(RemoteRecord {
            name: "pr-contributor".into(),
            fetch_url: Some(head.clone_url.clone()),
            push_url: None,
            gh_resolved: None,
        });
        let upstream = Some("refs/remotes/pr-contributor/feature/x");
        git.refs.push(local_branch("feature/x", 'b', upstream));
        assert_eq!(
            plan(&target, &head, &git).unwrap().branch_input,
            "pr-contributor/feature/x",
            "the branch an earlier checkout of the fork left is used again"
        );
    }

    /// `origin` is the person's own fork, and they pushed without `-u`.
    #[test]
    fn a_branch_of_the_clones_own_fork_is_its_pull_requests() {
        let (mut target, mut head, mut git) = fixture();
        head.repository.owner = "contributor".into();
        head.clone_url = "https://github.com/contributor/repo.git".into();
        target.head_repository = Some(head.repository.clone());
        git.remotes[0].fetch_url = Some(head.clone_url.clone());
        git.refs.push(local_branch("feature/x", 'b', None));
        let prepared = plan(&target, &head, &git).unwrap();
        assert_eq!(prepared.branch_input, "origin/feature/x");
        assert!(prepared.creation_consent.unwrap().tracks_remote());

        git.worktrees = crate::repository::parse_worktree_list(
            format!(
                "worktree /existing\0HEAD {}\0branch refs/heads/feature/x\0\0",
                "b".repeat(40)
            )
            .as_bytes(),
        )
        .unwrap();
        let request = plan(&target, &head, &git)
            .unwrap()
            .existing_request
            .unwrap();
        assert_eq!(request.worktree, PathBuf::from("/existing"));
        assert_eq!(request.remote, "origin");
        assert_eq!(request.tracking, PrCheckoutTracking::RemoteBranch);

        // The parent's branch of the same name isn't the fork's here.
        let (target, head, _) = fixture();
        let prepared = plan(&target, &head, &git).unwrap();
        assert_eq!(prepared.branch_input, "pr/7");
        assert_eq!(prepared.existing_worktree, None);
        assert!(prepared.notice.contains("doesn't track this pull request"));
    }

    /// A new `main` that tracks the fork would be taken for `origin`'s.
    #[test]
    fn a_forks_branch_never_takes_a_name_that_the_clones_own_remote_has() {
        let (mut target, mut head, mut git) = fixture();
        head.repository.owner = "contributor".into();
        head.clone_url = "https://github.com/contributor/repo.git".into();
        target.head_repository = Some(head.repository.clone());
        assert_eq!(
            plan(&target, &head, &git).unwrap().branch_input,
            "pr-contributor/feature/x"
        );
        git.remote_refs.push(RemoteRefRecord {
            name: ValidatedRefName::parse("refs/remotes/origin/feature/x").unwrap(),
            oid: Oid::parse("b".repeat(40)).unwrap(),
            remote: "origin".into(),
            branch: "feature/x".into(),
        });
        let prepared = plan(&target, &head, &git).unwrap();
        assert_eq!(prepared.branch_input, "pr/7");
        assert!(prepared.notice.starts_with("origin has a branch feature/x"));
    }

    /// As every rewritten pull request is to who has checked it out before.
    #[test]
    fn a_branch_with_other_commits_is_left_for_a_separate_one() {
        let (target, head, mut git) = fixture();
        let upstream = Some("refs/remotes/origin/feature/x");
        git.refs.push(local_branch("feature/x", 'b', upstream));
        assert_eq!(
            plan(&target, &head, &git).unwrap().branch_input,
            "origin/feature/x",
            "one that is only behind moves forward"
        );

        git.others.push(Oid::parse("b".repeat(40)).unwrap());
        for (saved, expected) in [
            (vec![], "pr/7"),
            (vec![("pr/7", 'c')], "pr/7"),
            (vec![("pr/7", 'b')], "pr/7-2"),
            (vec![("pr/7", 'b'), ("pr/7-2", 'b')], "pr/7-3"),
        ] {
            git.refs.truncate(1);
            git.refs.extend(
                saved
                    .into_iter()
                    .map(|(name, commit)| local_branch(name, commit, None)),
            );
            let prepared = plan(&target, &head, &git).unwrap();
            assert_eq!(prepared.branch_input, expected);
            assert_eq!(prepared.base, target.head.as_str());
            assert!(prepared.notice.contains("Your local branch feature/x"));
            let consent = prepared.creation_consent.unwrap();
            assert!(!consent.tracks_remote());
            assert_eq!(consent.expected_head(), &target.head);
        }
    }
    #[test]
    fn missing_push_permission_uses_a_stable_read_only_branch_and_explains_it() {
        let (target, mut head, git) = fixture();
        head.can_push = false;
        let prepared = plan(&target, &head, &git).unwrap();
        assert_eq!(prepared.branch_input, "pr/7");
        assert_eq!(prepared.base, target.head.as_str());
        assert!(prepared.notice.contains("do not have permission"));
        assert!(git.added.borrow().is_empty());
        let consent = prepared.creation_consent.as_ref().unwrap();
        assert_eq!(consent.expected_head(), &target.head);
        assert_eq!(consent.remote(), "origin");
        assert!(!consent.tracks_remote());

        let (target, mut head, mut git) = fixture();
        head.can_push = false;
        git.remotes.clear();
        let prepared = plan(&target, &head, &git).unwrap();
        assert_eq!(
            git.added.borrow().as_slice(),
            &[("pr-owner".into(), head.clone_url)]
        );
        assert_eq!(
            prepared.creation_consent.as_ref().unwrap().remote(),
            "pr-owner"
        );
    }

    /// Tracking a deleted branch would have Push create it again.
    #[test]
    fn a_deleted_branch_is_checked_out_at_its_commit_and_never_tracked() {
        let (target, mut head, mut git) = fixture();
        head.branch_deleted = true;
        let prepared = plan(&target, &head, &git).unwrap();
        assert_eq!(prepared.branch_input, "pr/7");
        assert_eq!(prepared.base, target.head.as_str());
        assert!(prepared.notice.contains("no longer exists on GitHub"));
        assert_eq!(
            prepared.creation_consent,
            Some(
                PrWorktreeCreationConsent::of_deleted_branch(
                    head.repository.clone(),
                    ValidatedBranchName::parse("feature/x").unwrap(),
                    target.head.clone(),
                    "origin".into(),
                )
                .unwrap()
            )
        );

        // A checkout of the person's own gets no upstream either.
        git.refs.push(LocalRefRecord {
            name: ValidatedRefName::parse("refs/heads/feature/x").unwrap(),
            oid: target.head.clone(),
            upstream: None,
            head: false,
        });
        git.worktrees = crate::repository::parse_worktree_list(
            format!(
                "worktree /existing\0HEAD {}\0branch refs/heads/feature/x\0\0",
                target.head.as_str()
            )
            .as_bytes(),
        )
        .unwrap();
        let request = plan(&target, &head, &git)
            .unwrap()
            .existing_request
            .unwrap();
        assert!(request.head_branch_deleted);
        assert_eq!(request.tracking, PrCheckoutTracking::ReadOnly);
    }

    #[test]
    fn untracked_and_old_existing_checkouts_require_reconciliation_before_opening() {
        for upstream in [None, Some("refs/remotes/origin/feature/x")] {
            let (target, head, mut git) = fixture();
            git.refs.push(LocalRefRecord {
                name: ValidatedRefName::parse("refs/heads/feature/x").unwrap(),
                oid: Oid::parse("b".repeat(40)).unwrap(),
                upstream: upstream.map(|value| ValidatedRefName::parse(value).unwrap()),
                head: false,
            });
            git.worktrees = crate::repository::parse_worktree_list(
                format!(
                    "worktree /existing\0HEAD {}\0branch refs/heads/feature/x\0\0",
                    "b".repeat(40)
                )
                .as_bytes(),
            )
            .unwrap();
            let planned = plan(&target, &head, &git).unwrap();
            let request = planned.existing_request.unwrap();
            assert_eq!(request.worktree, PathBuf::from("/existing"));
            assert_eq!(request.expected_head, target.head);
            assert_eq!(request.branch.as_str(), "feature/x");
            assert_eq!(request.tracking, PrCheckoutTracking::RemoteBranch);
            assert!(
                planned.reconciliation.is_none(),
                "planning alone cannot authorize opening"
            );
        }
    }

    #[test]
    fn an_old_readonly_pr_branch_requires_head_reconciliation_without_tracking() {
        let (target, mut head, mut git) = fixture();
        head.can_push = false;
        git.worktrees = crate::repository::parse_worktree_list(
            format!(
                "worktree /readonly\0HEAD {}\0branch refs/heads/pr/7\0\0",
                "b".repeat(40)
            )
            .as_bytes(),
        )
        .unwrap();
        let planned = plan(&target, &head, &git).unwrap();
        let request = planned.existing_request.unwrap();
        assert_eq!(request.branch.as_str(), "pr/7");
        assert_eq!(request.head_branch.as_str(), "feature/x");
        assert_eq!(request.tracking, PrCheckoutTracking::ReadOnly);
        assert_eq!(request.expected_head, target.head);
        assert!(planned.reconciliation.is_none());
    }

    #[test]
    fn prepared_plan_enforces_reconciliation_and_consent_invariants() {
        let base = PreparedCheckout {
            repository: PathBuf::from("/repo"),
            branch_input: "origin/feat".into(),
            base: "origin/feat".into(),
            existing_worktree: Some(PathBuf::from("/existing")),
            reconciliation: None,
            creation_consent: None,
            existing_request: None,
            notice: "notice".into(),
        };
        assert_eq!(
            base.clone().into_plan(true).unwrap_err(),
            "Prepare the existing worktree again before opening it."
        );

        let no_consent = PreparedCheckout {
            existing_worktree: None,
            ..base.clone()
        };
        assert_eq!(
            no_consent.clone().into_plan(true).unwrap_err(),
            "New PR checkout has no reviewed creation consent. Prepare it again."
        );
        assert!(matches!(
            no_consent.into_plan(false),
            Ok(PreparedPlan::CreateNew {
                creation_consent: None,
                ..
            })
        ));
    }
}
