//! Worktree pull-request lookup caching, archived PR refresh, and sidebar badge matching.

use super::*;
use crate::github::polling::shared_instant;

pub(super) fn pull_request_head(
    projects: &[SidebarProject],
    project_id: ProjectId,
    worktree: Option<&Path>,
) -> String {
    projects
        .iter()
        .find(|project| project.id == project_id)
        .and_then(|project| match worktree {
            Some(path) => project
                .worktrees
                .iter()
                .find(|worktree| worktree.path == path)
                .and_then(|worktree| worktree.branch.clone()),
            // A project-level create has no worktree to bind to. The first
            // row's branch is not a choice the reader made.
            None => None,
        })
        .unwrap_or_default()
}

/// The GitHub base branch a comparison has already proved, or empty.
///
/// A remote-tracking ref is reduced with the remote names this worktree
/// actually configured, so `refs/remotes/origin/trunk` becomes `trunk` and a
/// remote whose name contains a slash is not split at the first one. Nothing
/// here invents `main`.
pub(super) fn proven_pull_request_base(
    changes: &sidebar::BranchChanges,
    remotes: &[String],
) -> String {
    let base = match changes {
        sidebar::BranchChanges::Ready(model) => &model.base_ref,
        sidebar::BranchChanges::Loading(base)
        | sidebar::BranchChanges::Error { base_ref: base, .. } => base,
        // The branch is the base: no pull request from it has one to propose.
        sidebar::BranchChanges::Unavailable(_) | sidebar::BranchChanges::OnBase => {
            return String::new();
        }
    };
    let name = base.as_str();
    if let Some(branch) = name.strip_prefix("refs/heads/") {
        return branch.to_owned();
    }
    let Some(rest) = name.strip_prefix("refs/remotes/") else {
        return String::new();
    };
    remotes
        .iter()
        .filter(|remote| {
            rest.strip_prefix(remote.as_str())
                .is_some_and(|tail| tail.starts_with('/'))
        })
        .max_by_key(|remote| remote.len())
        .map(|remote| rest[remote.len() + 1..].to_owned())
        .unwrap_or_default()
}

#[derive(Debug, Clone)]
pub struct LoadedRepository {
    pub(super) project: ProjectState,
    pub(super) name_from_checkout: bool,
    pub(super) repository: Option<RepositoryInfo>,
    /// The main checkout of a project whose key doesn't name it, or the key
    /// when it couldn't be found. See [`SidebarProject::primary`].
    ///
    /// [`SidebarProject::primary`]: crate::sidebar::SidebarProject::primary
    pub(super) primary: Option<PathBuf>,
    /// The main checkout another row of this window knows for the repository,
    /// when it wasn't there as this was read.
    pub(super) missing_checkout: Option<PathBuf>,
    pub(super) worktrees: Vec<(WorktreeRecord, Option<StatusSnapshot>)>,
    pub(super) canonical_paths: HashMap<PathBuf, Option<PathBuf>>,
    pub(super) github: GitHubAvailability,
    pub(super) review_binding: Option<review_request_ui::RepositoryBinding>,
    pub(super) head_repositories: HashMap<crate::model::WorktreeId, GitHubRepoKey>,
}

impl LoadedRepository {
    /// The main checkout, where it was found away from the project's key.
    pub(super) fn relocated_checkout(&self) -> Option<&Path> {
        self.primary
            .as_deref()
            .filter(|primary| *primary != self.project.repository)
    }
}

/// A branch's pull request, and when and as whom it was read.
pub(super) type BranchPullRequest = (crate::github::PullRequest, Option<crate::work::Read>);
pub(super) type WorktreePrCacheKey = (GitHubRepoKey, GitHubRepoKey, String, String);

/// A branch lookup's answer.
pub(super) struct WorktreePrLookup {
    /// When GitHub answered.
    pub(super) answered: Instant,
    /// When a refresh last needed it.
    pub(super) used: Instant,
    /// The newest change the listing showed, when the lookup was asked, to a
    /// pull request from the branch at another commit than the checkout's.
    pub(super) listed: Option<jiff::Timestamp>,
    pub(super) found: Option<BranchPullRequest>,
}
pub(super) static WORKTREE_PR_CACHE: LazyLock<
    Mutex<HashMap<WorktreePrCacheKey, WorktreePrLookup>>,
> = LazyLock::new(|| Mutex::new(HashMap::new()));
pub(super) static WORKTREE_PR_LOOKUP_LOCK: Mutex<()> = Mutex::new(());
/// The pushes of a branch that have been seen, so an answer asked for before
/// one is not kept as the answer after it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct WorktreePrPushes {
    count: u64,
    /// When the last was seen, in Unix seconds.
    last_at: Option<u64>,
}

pub(super) static WORKTREE_PR_PUSHES: LazyLock<
    Mutex<HashMap<(GitHubRepoKey, String), WorktreePrPushes>>,
> = LazyLock::new(|| Mutex::new(HashMap::new()));

pub(super) fn worktree_pr_pushes(
    head_repository: &GitHubRepoKey,
    branch: &str,
) -> WorktreePrPushes {
    WORKTREE_PR_PUSHES
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&(head_repository.clone(), branch.to_owned()))
        .copied()
        .unwrap_or_default()
}
/// How long an open pull request, whose state can still change, or a
/// branch's lack of one stands when nothing local says otherwise. A new pull
/// request at the checkout's commit is the newest, so the listing shows it
/// before a lookup would. A push asks again at once
/// ([`worktree_pr_pushed`]), as does a change the listing shows to one at
/// another commit. Checks move without either, so while the listing shows
/// the pull request, its row there is the one shown.
pub(super) const WORKTREE_PR_CACHE_TTL: Duration = Duration::from_secs(30 * 60);
/// How long an open pull request stands while GitHub calls its checks
/// failing. That can be over a check replaced since, or one whose own checks
/// couldn't be read in time, and neither is a change the listing shows.
pub(super) const WORKTREE_PR_FAILING_TTL: Duration = Duration::from_secs(5 * 60);

/// How long a closed pull request stands: someone may reopen it without a
/// push, and the listing need not show it.
pub(super) const WORKTREE_PR_CLOSED_TTL: Duration = Duration::from_secs(6 * 60 * 60);
/// How long a lookup no refresh needs is kept, such as one for a checkout
/// that has gone or whose pull request the listing now shows.
pub(super) const WORKTREE_PR_UNUSED_TTL: Duration = Duration::from_secs(24 * 60 * 60);

pub(super) fn worktree_pr_merged(lookup: &WorktreePrLookup) -> bool {
    lookup
        .found
        .as_ref()
        .is_some_and(|(pr, _)| pr.work_state() == crate::work::PullRequestState::Merged)
}

/// Whether a branch lookup still stands by age. A merged pull request found
/// at a commit stays that commit's: a later change moves the commit.
pub(super) fn worktree_pr_current(lookup: &WorktreePrLookup) -> bool {
    use crate::work::PullRequestState;
    let age = lookup.answered.elapsed();
    let Some((pr, _)) = &lookup.found else {
        return age < WORKTREE_PR_CACHE_TTL;
    };
    match pr.work_state() {
        PullRequestState::Merged => true,
        PullRequestState::Closed => age < WORKTREE_PR_CLOSED_TTL,
        PullRequestState::Open if github_calls_failing(pr) => age < WORKTREE_PR_FAILING_TTL,
        PullRequestState::Open => age < WORKTREE_PR_CACHE_TTL,
    }
}

/// Whether GitHub's own verdict on its checks is a failure, whatever those
/// listed come to.
fn github_calls_failing(pr: &crate::github::PullRequest) -> bool {
    pr.status_check_state
        .as_ref()
        .is_some_and(|state| state.0 == "FAILURE")
        || pr.check_outcome() == Some(crate::work::CheckOutcome::Failing)
}

/// A branch was pushed, or its remote-tracking branch otherwise moved:
/// whatever GitHub said of its pull request may have changed, so its next
/// refresh asks again. A merged answer stands, being its commit's.
pub(crate) fn worktree_pr_pushed(head_repository: &GitHubRepoKey, branch: &str) {
    {
        let mut pushes = WORKTREE_PR_PUSHES.lock().unwrap_or_else(|p| p.into_inner());
        let pushes = pushes
            .entry((head_repository.clone(), branch.to_owned()))
            .or_default();
        pushes.count += 1;
        pushes.last_at = Some(unix_ms() / 1000);
    }
    WORKTREE_PR_CACHE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .retain(|(_, head, name, _), lookup| {
            head != head_repository || name != branch || worktree_pr_merged(lookup)
        });
}

/// A historical association is authoritative only for the worktree and local
/// commit whose ancestry was checked. A reused branch name does not preserve
/// that proof, and another checkout of the branch has its own.
#[derive(Debug, Clone)]
pub struct ArchivedWorktreePr {
    pub(super) pull_request: crate::github::PullRequest,
    pub(super) worktree: crate::model::WorktreeId,
    pub(super) validated_head: String,
    /// When and as whom the pull request was read.
    pub(super) read: Option<crate::work::Read>,
}

impl ArchivedWorktreePr {
    pub(super) fn seen(&self) -> (&crate::github::PullRequest, Option<crate::work::Read>) {
        (&self.pull_request, self.read)
    }

    /// Keeps association selection deterministic across resolver workers.
    pub(super) fn sort_key(&self) -> (u64, crate::model::WorktreeId, &str) {
        (
            self.pull_request.number,
            self.worktree,
            self.validated_head.as_str(),
        )
    }

    pub(super) fn matches(&self, record: &WorktreeRecord, head_repository: &GitHubRepoKey) -> bool {
        record.id == self.worktree
            && !record.detached
            && !record.bare
            && record
                .branch
                .as_deref()
                .and_then(|branch| branch.strip_prefix("refs/heads/"))
                == Some(self.pull_request.head_ref_name.as_str())
            && self.pull_request.belongs_to_head(head_repository)
    }
}

#[derive(Debug, Clone, Default)]
pub struct ArchivedPrRefresh {
    pub(super) associations: Vec<ArchivedWorktreePr>,
    pub(super) unanswered: HashMap<crate::model::WorktreeId, ArchivedPrLookup>,
}

impl ArchivedPrRefresh {
    pub(super) fn seen(
        &self,
    ) -> impl Iterator<Item = (&crate::github::PullRequest, Option<crate::work::Read>)> {
        self.associations.iter().map(ArchivedWorktreePr::seen)
    }
}

/// The exact checkout query that returned no usable answer.
#[derive(Debug, Clone)]
pub(super) struct ArchivedPrLookup {
    pub(super) source: GitHubRepoKey,
    pub(super) branch: String,
    pub(super) head: String,
}

/// Resolve branches missing from the recent PR page within their source
/// repository. Historical results must name this head or an ancestor of it;
/// branch names alone are shared by forks and can be reused after closure.
pub(super) fn attached_worktree_pull_requests(
    github: &GitHubService,
    key: &GitHubRepoKey,
    worktrees: &[(WorktreeRecord, Option<StatusSnapshot>)],
    recent: &[crate::github::PullRequest],
    head_repositories: &HashMap<crate::model::WorktreeId, GitHubRepoKey>,
    cancellation: &CancellationToken,
) -> ArchivedPrRefresh {
    // One repository lookup wave at a time keeps a global refresh from
    // asking about a branch again while another project's wave still is.
    let _lookup_guard = WORKTREE_PR_LOOKUP_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if cancellation.is_cancelled() {
        return ArchivedPrRefresh::default();
    }
    // Checkouts sharing a branch and HEAD share one lookup; each still
    // receives its own proof.
    let mut unique = HashMap::new();
    let mut missing = Vec::<(
        String,
        String,
        PathBuf,
        GitHubRepoKey,
        Vec<crate::model::WorktreeId>,
    )>::new();
    for (record, _) in worktrees {
        if record.detached || record.bare {
            continue;
        }
        let Some(branch) = record
            .branch
            .as_deref()
            .and_then(|branch| branch.strip_prefix("refs/heads/"))
        else {
            continue;
        };
        let (Some(oid), Some(head_repository)) = (
            record.head_oid.as_deref(),
            head_repositories.get(&record.id),
        ) else {
            continue;
        };
        if matching_attached_pr(record, head_repository, recent).is_some() {
            continue;
        }
        let index = *unique
            .entry((head_repository.clone(), branch.to_owned(), oid.to_owned()))
            .or_insert_with(|| {
                missing.push((
                    branch.to_owned(),
                    oid.to_owned(),
                    record.path.clone(),
                    head_repository.clone(),
                    Vec::new(),
                ));
                missing.len() - 1
            });
        missing[index].4.push(record.id);
    }
    let mut cache = WORKTREE_PR_CACHE.lock().unwrap_or_else(|p| p.into_inner());
    // Merged ones never expire, so a lookup goes once no project's refresh
    // has needed it for a while.
    cache.retain(|_, lookup| {
        worktree_pr_current(lookup) && lookup.used.elapsed() < WORKTREE_PR_UNUSED_TTL
    });
    let mut refresh = ArchivedPrRefresh::default();
    let mut ask = Vec::new();
    // The newest change the listing shows to a pull request from each
    // branch. One at the checkout's commit matched above, so these are at
    // another commit, or ambiguous.
    let listed = missing
        .iter()
        .map(|(branch, _, _, head_repository, _)| {
            recent
                .iter()
                .filter(|pr| pr.head_ref_name == *branch && pr.belongs_to_head(head_repository))
                .filter_map(|pr| pr.updated_at.parse::<jiff::Timestamp>().ok())
                .max()
        })
        .collect::<Vec<_>>();
    for (index, (branch, oid, _, head_repository, ids)) in missing.iter().enumerate() {
        match cache.get_mut(&(
            key.clone(),
            head_repository.clone(),
            branch.clone(),
            oid.clone(),
        )) {
            // A pull request the listing shows changed since: ask again,
            // unless the answer is a merged one, which stays its commit's.
            Some(lookup) if worktree_pr_merged(lookup) || listed[index] <= lookup.listed => {
                lookup.used = Instant::now();
                refresh.associate(lookup.found.as_ref(), oid, ids);
            }
            _ => ask.push(index),
        }
    }
    drop(cache);
    if ask.is_empty() {
        return refresh.sorted();
    }
    let heads = ask
        .iter()
        .map(|&index| {
            let (branch, oid, _, head_repository, _) = &missing[index];
            crate::github::BranchHead {
                head_repository: head_repository.clone(),
                branch: branch.clone(),
                head_oid: oid.clone(),
            }
        })
        .collect::<Vec<_>>();
    let pushes = heads
        .iter()
        .map(|head| worktree_pr_pushes(&head.head_repository, &head.branch))
        .collect::<Vec<_>>();
    // Other processes share their answers, and one from before what is known
    // of a branch here would only repeat it.
    let changed = ask
        .iter()
        .zip(&pushes)
        .map(|(&index, pushes)| {
            listed[index]
                .and_then(|at| u64::try_from(at.as_second()).ok())
                .max(pushes.last_at)
        })
        .collect::<Vec<_>>();
    let reading = crate::github::Reading::start();
    let mut answers = github.resolve_changed_branch_heads(key, &heads, &changed, cancellation);
    github.list_failing_checks(
        key,
        answers.iter_mut().filter_map(|(answer, _)| match answer {
            crate::github::BranchPullRequest::Found(pr) => Some(pr.as_mut()),
            _ => None,
        }),
        crate::github::REFRESH_CHECKS_WAIT,
        cancellation,
    );
    let read = reading.finish();
    for ((index, (answer, shared_at)), pushes) in ask.into_iter().zip(answers).zip(pushes) {
        let (branch, oid, path, head_repository, ids) = &missing[index];
        let read = shared_at.map_or(read, |at| read.map(|read| read.shared_at(at)));
        let found = match answer {
            crate::github::BranchPullRequest::Found(pr) => (pr.head_ref_oid == *oid
                || pr_head_is_ancestor(path, &pr.head_ref_oid, oid))
            .then_some((*pr, read)),
            crate::github::BranchPullRequest::Missing => None,
            crate::github::BranchPullRequest::Unanswered => {
                refresh.unanswered.extend(ids.iter().map(|&id| {
                    (
                        id,
                        ArchivedPrLookup {
                            source: head_repository.clone(),
                            branch: branch.clone(),
                            head: oid.clone(),
                        },
                    )
                }));
                continue;
            }
        };
        refresh.associate(found.as_ref(), oid, ids);
        // Pushed while GitHub was answering: the next refresh asks again.
        if worktree_pr_pushes(head_repository, branch) != pushes {
            continue;
        }
        WORKTREE_PR_CACHE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                (
                    key.clone(),
                    head_repository.clone(),
                    branch.clone(),
                    oid.clone(),
                ),
                {
                    let now = Instant::now();
                    WorktreePrLookup {
                        answered: shared_at.map_or(now, |at| shared_instant(now, unix_ms(), at)),
                        used: now,
                        listed: listed[index],
                        found,
                    }
                },
            );
    }
    refresh.sorted()
}

impl ArchivedPrRefresh {
    /// Proves a found pull request for each checkout at this branch and head.
    pub(super) fn associate(
        &mut self,
        found: Option<&BranchPullRequest>,
        head: &str,
        worktrees: &[crate::model::WorktreeId],
    ) {
        let Some((pr, read)) = found else {
            return;
        };
        self.associations
            .extend(worktrees.iter().map(|&worktree| ArchivedWorktreePr {
                pull_request: pr.clone(),
                worktree,
                validated_head: head.to_owned(),
                read: *read,
            }));
    }

    /// Keeps association selection deterministic.
    pub(super) fn sorted(mut self) -> Self {
        self.associations
            .sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
        self
    }
}

/// Shows each of the `associations` as a listing read at `read` does. An
/// association proves whose pull request it is, but what it says of the checks
/// can be far older than the listing. A listing from before its last change is
/// the older one, though, and a finished pull request comes there without its
/// checks and review. One whose checks the listing left unread keeps its own,
/// as does one that read them after the listing did.
pub(super) fn show_as_listed<'a>(
    associations: &mut [ArchivedWorktreePr],
    listed: impl Iterator<Item = &'a crate::github::PullRequest> + Clone,
    read: Option<crate::work::Read>,
) {
    let updated = |pr: &crate::github::PullRequest| pr.updated_at.parse::<jiff::Timestamp>().ok();
    for association in associations {
        let own = &association.pull_request;
        let Some(listed) = listed.clone().find(|pr| {
            pr.number == own.number
                && pr.url == own.url
                && pr.head_ref_oid == own.head_ref_oid
                && pr.work_state() == crate::work::PullRequestState::Open
                && updated(pr) >= updated(own)
        }) else {
            continue;
        };
        let mut shown = listed.clone();
        shown.keep_newer_checks(read, own, association.read);
        association.pull_request = shown;
        association.read = read;
    }
}

pub(super) fn matching_attached_pr<'a>(
    record: &WorktreeRecord,
    head_repository: &GitHubRepoKey,
    pull_requests: impl IntoIterator<Item = &'a crate::github::PullRequest>,
) -> Option<&'a crate::github::PullRequest> {
    if record.detached || record.bare {
        return None;
    }
    let branch = record.branch.as_deref()?.strip_prefix("refs/heads/")?;
    let oid = record.head_oid.as_deref()?;
    let mut exact = pull_requests.into_iter().filter(|pr| {
        pr.head_ref_name == branch && pr.head_ref_oid == oid && pr.belongs_to_head(head_repository)
    });
    let first = exact.next()?;
    exact.next().is_none().then_some(first)
}

pub(super) fn pr_head_is_ancestor(worktree: &Path, pr_head: &str, local_head: &str) -> bool {
    if !pr_head.bytes().all(|byte| byte.is_ascii_hexdigit())
        || !local_head.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return false;
    }
    std::process::Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args(["merge-base", "--is-ancestor", pr_head, local_head])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

pub(super) fn apply_attached_worktree_prs(
    project: &mut SidebarProject,
    worktrees: &[(WorktreeRecord, Option<StatusSnapshot>)],
    archived: &[ArchivedWorktreePr],
) {
    let records = worktrees
        .iter()
        .map(|(record, _)| (record.id, record))
        .collect::<HashMap<_, _>>();
    let recent = if project.github_ready {
        project.pull_requests.as_slice()
    } else {
        &[]
    };
    for row in &mut project.worktrees {
        let Some(record) = records.get(&row.id).copied() else {
            continue;
        };
        let Some(head_repository) = row.head_repository.as_ref() else {
            row.clear_pull_request();
            continue;
        };
        if record.detached || record.bare {
            row.clear_pull_request();
            continue;
        }

        let candidates = || {
            archived
                .iter()
                .filter(|association| association.matches(record, head_repository))
        };
        let valid_archived = || {
            candidates().filter(|association| {
                record.head_oid.as_deref() == Some(association.validated_head.as_str())
            })
        };
        let mut exact_archived = valid_archived().filter(|association| {
            record.head_oid.as_deref() == Some(association.pull_request.head_ref_oid.as_str())
        });
        let mut exact_recent = recent.iter().filter(|pr| {
            pr.head_oid.is_some() && pr.head_oid == record.head_oid && pr.matches_worktree(row)
        });
        let first_recent = exact_recent.next();
        let first_archived = exact_archived.next();
        let mut exact_numbers = first_recent
            .into_iter()
            .chain(exact_recent)
            .map(|pr| pr.number)
            .chain(
                first_archived
                    .into_iter()
                    .chain(exact_archived)
                    .map(|association| association.pull_request.number),
            );
        let ambiguous = exact_numbers
            .next()
            .is_some_and(|first| exact_numbers.any(|number| number != first));

        if ambiguous {
            row.clear_pull_request();
        } else if let Some(pr) = first_recent {
            row.set_pull_request(pr.clone());
        } else if let Some(association) = first_archived.or_else(|| valid_archived().next()) {
            let mut found = SidebarPullRequest::from_github(project.id, &association.pull_request)
                .read_by(association.read);
            // A review request is marked on the rows, not on what was read.
            if let Some(shown) = row.pull_request().filter(|pr| pr.url == found.url) {
                (found.needs_review, found.review_requested_again) =
                    (shown.needs_review, shown.review_requested_again);
            }
            row.set_archived_pull_request(found);
        } else if row.archived_pull_request().is_some_and(|shown| {
            candidates().any(|association| association.pull_request.url == shown.url)
        }) {
            // A remote result proved this PR against an older HEAD. Keep its
            // badge until the queued local ancestry check settles the proof.
        } else if let Some(pr) =
            sidebar::matching_pull_request(row, recent).filter(|pr| !pr.is_terminal())
        {
            // A recent open PR can still match a branch with unpushed commits.
            row.set_pull_request(pr.clone());
        } else if project.github_ready || row.archived_pull_request().is_some() {
            row.clear_pull_request();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_branch_whose_pull_request_github_calls_failing_is_asked_about_sooner() {
        let rollup = |checks: serde_json::Value| Some(serde_json::from_value(checks).unwrap());
        let summary = |state: &str| {
            let mut pr = crate::github::fixture_pull_request(7);
            pr.status_check_rollup = rollup(serde_json::json!([
                {"__typename": "StatusContext", "context": "All checks", "state": state},
            ]));
            pr
        };
        // Its checks were listed: the one that failed GitHub's was replaced.
        let mut replaced = summary("SUCCESS");
        replaced.status_check_state = Some(crate::github::RemoteValue("FAILURE".into()));
        for (pr, stands) in [
            (summary("SUCCESS"), true),
            (summary("FAILURE"), false),
            (replaced, false),
        ] {
            let answered = Instant::now().checked_sub(WORKTREE_PR_FAILING_TTL).unwrap();
            let lookup = WorktreePrLookup {
                answered,
                used: answered,
                listed: None,
                found: Some((pr, None)),
            };
            assert_eq!(worktree_pr_current(&lookup), stands);
        }
    }

    /// A checkout with a commit it hasn't pushed keeps its branch's lookup
    /// while checks finish, which the listing shows.
    #[test]
    fn a_checkout_ahead_of_its_pull_request_shows_the_listings_checks() {
        use crate::sidebar::{CheckStatus, WorktreePullRequestState as State};
        let pull_request = |state: &str, updated: &str, checks: Option<&str>| {
            let mut pr = crate::github::fixture_pull_request(7);
            pr.state.0 = state.into();
            pr.updated_at = updated.into();
            pr.head_repository = Some(crate::github::GitHubHeadRepository { name: "r".into() });
            pr.head_repository_owner = Some(crate::github::GitHubActor {
                login: "o".into(),
                name: None,
                is_bot: false,
            });
            pr.status_check_rollup = checks.map(|state| {
                serde_json::from_value(serde_json::json!([
                    {"__typename": "StatusContext", "context": "All checks", "state": state},
                ]))
                .unwrap()
            });
            pr
        };
        let record = WorktreeRecord {
            id: crate::model::WorktreeId::new(),
            path: "/repo/feature".into(),
            created_at_unix_ms: None,
            head_oid: Some("b".repeat(40)),
            branch: Some("refs/heads/feature".into()),
            detached: false,
            bare: false,
            lock: Default::default(),
            prunable_reason: None,
        };
        let listing = crate::work::Read::new("me", 2_000);
        let shown_as = |found: crate::github::PullRequest,
                        listed: &[crate::github::PullRequest],
                        listing: crate::work::Read| {
            let project_id = ProjectId::new();
            let mut row = SidebarWorktree::from_repository(&record, None);
            row.head_repository = found.head_repository_key();
            let mut project = SidebarProject::new(
                project_id,
                RepositoryId::new(),
                "repo".into(),
                "/repo".into(),
                vec![row],
                listed
                    .iter()
                    .map(|pr| {
                        SidebarPullRequest::from_github(project_id, pr).read_by(Some(listing))
                    })
                    .collect(),
            );
            project.github_ready = true;
            let mut associations = [ArchivedWorktreePr {
                pull_request: found,
                worktree: record.id,
                validated_head: record.head_oid.clone().unwrap(),
                read: Some(crate::work::Read::new("me", 1_000)),
            }];
            show_as_listed(&mut associations, listed.iter(), Some(listing));
            apply_attached_worktree_prs(&mut project, &[(record.clone(), None)], &associations);
            let pr = project.worktrees[0].pull_request().unwrap();
            (pr.state.unwrap(), pr.checks, pr.read_at)
        };
        let shown = |found, listed: &[_]| shown_as(found, listed, listing);
        let (before, after) = ("2026-12-01T10:00:00Z", "2026-12-01T11:00:00Z");
        let pending = || pull_request("OPEN", before, Some("PENDING"));
        let own = (State::Open, CheckStatus::Pending, Some(1_000));

        // CI finishing doesn't change when it was last updated.
        let failed = pull_request("OPEN", before, Some("FAILURE"));
        assert_eq!(
            shown(pending(), &[failed]),
            (State::Open, CheckStatus::Failing, Some(2_000))
        );
        // Not listed, or only another one, it has its own answer.
        let mut other = pull_request("OPEN", before, Some("FAILURE"));
        other.number = 8;
        other.url = "https://github.com/o/r/pull/8".parse().unwrap();
        assert_eq!(shown(pending(), &[]), own);
        assert_eq!(shown(pending(), &[other]), own);
        // A listing from before it merged is the older one, and one that shows
        // it merged leaves out its checks.
        let merged = pull_request("MERGED", after, Some("SUCCESS"));
        let kept = (State::Merged, CheckStatus::Passing, Some(1_000));
        assert_eq!(shown(merged.clone(), &[pending()]), kept);
        let sparse = pull_request("MERGED", after, None);
        assert_eq!(shown(merged, &[sparse]), kept);
        // Nor does one at another commit say anything of the checks here.
        let mut pushed = pull_request("OPEN", after, Some("FAILURE"));
        pushed.head_ref_oid = "c".repeat(40);
        assert_eq!(shown(pending(), &[pushed]), own);

        // Checks the listing took from an earlier read are as old as that.
        let mut remembered = pull_request("OPEN", before, Some("SUCCESS"));
        remembered.checks_read_at = Some(1_500);
        assert_eq!(
            shown(pending(), &[remembered.clone()]),
            (State::Open, CheckStatus::Passing, Some(1_500))
        );
        // Those from before the branch's own are the older ones.
        remembered.checks_read_at = Some(500);
        assert_eq!(shown(pending(), &[remembered]), own);
        // So are those of a listing GitHub only confirmed since: a rerun that
        // failed didn't change it.
        let confirmed = crate::work::Read {
            checks_at_unix_ms: 500,
            ..listing
        };
        let passed = pull_request("OPEN", before, Some("SUCCESS"));
        let rerun = pull_request("OPEN", before, Some("FAILURE"));
        assert_eq!(
            shown_as(rerun.clone(), &[passed], confirmed),
            (State::Open, CheckStatus::Failing, Some(1_000))
        );
        // One the listing only calls failing, having read others' checks, keeps
        // those that show the failure was replaced.
        let mut replaced = pull_request("OPEN", before, None);
        let run = |conclusion: &str, minute: u8| {
            let at = format!("2026-12-01T09:{minute:02}:00Z");
            serde_json::json!({
                "__typename": "CheckRun", "name": "test", "status": "COMPLETED",
                "conclusion": conclusion, "startedAt": at, "completedAt": at,
                "workflowName": "CI", "event": "push",
            })
        };
        replaced.status_check_rollup = Some(
            serde_json::from_value(serde_json::json!([run("CANCELLED", 1), run("SUCCESS", 5)]))
                .unwrap(),
        );
        replaced.status_check_state = Some(crate::github::RemoteValue("FAILURE".into()));
        replaced.merge_state_status = Some(crate::github::RemoteValue("UNSTABLE".into()));
        let unread = pull_request("OPEN", before, Some("FAILURE"));
        assert_eq!(
            shown(replaced.clone(), &[unread]),
            (State::Open, CheckStatus::Passing, Some(1_000))
        );
        // Nor does a later answer that only calls it failing undo those the
        // listing has.
        replaced.checks_read_at = Some(500);
        assert_eq!(
            shown_as(rerun, &[replaced], confirmed),
            (State::Open, CheckStatus::Passing, Some(500))
        );
    }

    #[test]
    fn a_shared_answer_is_as_old_as_its_read() {
        let read = crate::work::Read::new("me", 900_000).shared_at(700);
        assert_eq!(read, crate::work::Read::new("me", 700_000));
        // The lookup expires as if this process had asked then.
        let now = Instant::now();
        let answered = shared_instant(now, 900_500, 700);
        assert_eq!(now - answered, Duration::from_millis(200_500));
        // One dated ahead of this clock is no older than now.
        assert_eq!(shared_instant(now, 900_500, 901), now);
    }

    #[test]
    fn a_push_is_dated_so_an_answer_from_before_it_isnt_reused() {
        let key = GitHubRepoKey::new("github.com", None, "acme", "dated-push").unwrap();
        assert_eq!(worktree_pr_pushes(&key, "feature").last_at, None);
        let before = unix_ms() / 1000;
        worktree_pr_pushed(&key, "feature");
        let pushes = worktree_pr_pushes(&key, "feature");
        assert_eq!(pushes.count, 1);
        assert!(pushes.last_at >= Some(before));
        assert_eq!(worktree_pr_pushes(&key, "other").count, 0);
    }
}
