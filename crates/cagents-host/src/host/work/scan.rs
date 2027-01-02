//! One project's local facts, read from Git alone. A scan reads only what its
//! change can have moved: the worktree list after a topology change, the ref
//! census after a ref change, and the status of each worktree that changed or
//! whose head moved. Ahead and behind counts are cached by commit pair, and
//! ignored trees such as `node_modules` are never read. A scan woken by an
//! edit in one worktree runs one `git status`.
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ffi::OsStr,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use crate::{
    git_watch,
    github::{GitHubRepoKey, remote_repository_key},
    linear::context::LinkedIssue,
    model::{ProjectId, WorktreeId},
    repository::{
        CancellationToken, HeadState, ProcessExecutor, RepositoryService, StatusSnapshot,
        WorktreeRecord,
    },
    work::{Comparison, Dirty, Head, branch_identity},
};

use super::{
    census::{Census, Divergence, RefTip},
    own::{self, OwnCommits},
    steady_now, store,
};

/// Dirty paths whose modification time is read per scan. A worktree with more
/// changes than this is being worked on, and the newest of a sample still dates
/// the activity closely enough for a board.
const MAX_TIMED_PATHS: usize = 2048;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Base {
    pub refname: String,
    pub oid: String,
}

#[derive(Debug, Clone)]
pub(super) struct Worktree {
    pub id: WorktreeId,
    pub path: PathBuf,
    pub primary: bool,
    pub locked: bool,
    pub created_at_unix_ms: Option<u64>,
    pub branch: Option<String>,
    pub head: Option<Head>,
    pub comparison: Option<Comparison>,
    pub dirty: Option<Dirty>,
    pub link: Option<LinkedIssue>,
    /// Why this worktree's status could not be read; its siblings still were.
    pub error: Option<String>,
    /// When `dirty` was last read from Git, so a poll can re-read only the
    /// worktrees that are due.
    pub status_read_at: Option<Instant>,
    /// When its status was last asked for, whether or not Git could say, by
    /// the [steady clock](steady_now): what it says gets older while the
    /// computer sleeps or is off too.
    pub status_asked_at: Duration,
}

impl Worktree {
    /// When it last changed, as far as Git and its files say: when it was
    /// made, its head was committed or a file with uncommitted changes was
    /// edited, whichever came last.
    pub fn changed_at_unix_ms(&self) -> Option<u64> {
        [
            self.created_at_unix_ms,
            self.head
                .as_ref()
                .and_then(|head| head.committed_at_unix_ms),
            self.dirty
                .as_ref()
                .and_then(|dirty| dirty.newest_modified_at_unix_ms),
        ]
        .into_iter()
        .flatten()
        .max()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Branch {
    pub oid: String,
    pub committed_at_unix_ms: Option<u64>,
    pub comparison: Option<Comparison>,
}

/// What the forge already knows, so the scan measures the branches it names.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct ForgeHints {
    /// Branches the user's pull requests come from.
    pub branches: BTreeSet<String>,
    /// Branch to the head commits of its merged pull requests.
    pub merged: BTreeMap<String, BTreeSet<String>>,
    /// Branch to the head commits of its open pull requests, each with the
    /// repository the pull request comes from.
    pub open: BTreeMap<String, BTreeMap<String, GitHubRepoKey>>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct Local {
    pub scanned_at_unix_ms: u64,
    pub root: Option<PathBuf>,
    pub base: Option<Base>,
    pub worktrees: Vec<Worktree>,
    /// Branches checked out in worktrees or named by the user's pull requests:
    /// the branches that can earn a card.
    pub branches: BTreeMap<String, Branch>,
    /// Every local branch name, for telling remote-only pull requests apart.
    pub branch_names: BTreeSet<String>,
    /// What the commits those branches and worktrees add say about them.
    pub own: Arc<OwnCommits>,
    /// Whether a pull request holds a local branch's commit, by (local
    /// commit, pull request head). Its head holds it when that head is the
    /// commit or a descendant of it. When Git lacks an open pull request's
    /// head, the evidence is the branch as a remote naming the pull
    /// request's repository last fetched it: its remote-tracking ref holding
    /// the commit. A missing entry is no.
    pub ancestry: BTreeMap<(String, String), bool>,
    /// Whether an open pull request's head has commits a local branch's
    /// commit lacks, by (local commit, pull request head): pushed from
    /// elsewhere, and not pulled here. A head Git does not have is. A
    /// missing entry is not known.
    pub behind: BTreeMap<(String, String), bool>,
    /// Git's answers to whether one commit is the other or its ancestor,
    /// by (ancestor, descendant), which never change.
    reachable: HashMap<(String, String), bool>,
    /// Commits Git could not answer for when last asked, such as a pull
    /// request head it does not have, not asked again until the refs move.
    unreadable: BTreeSet<String>,
    pub plan: Option<Arc<git_watch::Project>>,
    pub plan_error: Option<String>,
    /// Checkouts a failed plan read was asked to re-read. A retry re-reads
    /// them again while reusing every other retained census.
    plan_retry: BTreeSet<WorktreeId>,
    divergence: HashMap<(String, String), Divergence>,
    /// The worktree list and ref census as last read, reused until a
    /// topology or ref change says they moved.
    records: Arc<[WorktreeRecord]>,
    /// Successful status reads and the metadata each one started with.
    status_reads: HashMap<WorktreeId, git_watch::StatusRead>,
    base_ref: Option<String>,
    tips: Arc<[RefTip]>,
    /// The open pull requests' branches and repositories the census read
    /// remote-tracking branches for, and those branches' full ref names.
    tracked: Vec<(String, GitHubRepoKey)>,
    tracking: BTreeMap<String, Vec<String>>,
    /// When the worktree list was last read; a project the watcher cannot
    /// see re-reads it on a timer.
    pub listed_at: Option<Instant>,
}

impl Local {
    /// The name of the default branch, whichever remote it was read from.
    pub fn default_branch(&self) -> Option<&str> {
        let refname = self.base.as_ref()?.refname.as_str();
        refname.strip_prefix("refs/heads/").or_else(|| {
            let (_, branch) = refname.strip_prefix("refs/remotes/")?.split_once('/')?;
            Some(branch)
        })
    }

    /// When the commits its worktrees and branches are at were made.
    fn commit_times(&self) -> HashMap<String, u64> {
        self.worktrees
            .iter()
            .filter_map(|worktree| worktree.head.as_ref())
            .map(|head| (&head.oid, head.committed_at_unix_ms))
            .chain(
                self.branches
                    .values()
                    .map(|branch| (&branch.oid, branch.committed_at_unix_ms)),
            )
            .filter_map(|(oid, at)| Some((oid.clone(), at?)))
            .collect()
    }

    /// Whether a worktree without uncommitted changes `before` has some now.
    pub fn edited_since(&self, before: &Self) -> bool {
        let edited = |worktree: &Worktree| worktree.dirty.as_ref().map(|dirty| dirty.paths > 0);
        let clean = before
            .worktrees
            .iter()
            .filter(|worktree| edited(worktree) == Some(false))
            .map(|worktree| worktree.id)
            .collect::<HashSet<_>>();
        self.worktrees
            .iter()
            .any(|worktree| edited(worktree) == Some(true) && clean.contains(&worktree.id))
    }

    /// What a first scan can go by instead of asking Git for the status of
    /// every worktree: `statuses`, as an earlier daemon read them. The scan has
    /// to compare each with its checkout, as a rescan does, and knows nothing
    /// else of the project yet.
    pub fn kept(statuses: Vec<store::Status>) -> Self {
        let now = steady_now();
        let mut kept = Self::default();
        for status in statuses {
            let id = crate::repository::stable_worktree_id(&status.worktree);
            let asked_at = Duration::from_millis(status.asked_at_unix_ms);
            kept.status_reads
                .insert(id, git_watch::StatusRead::kept(status.evidence));
            kept.worktrees.push(Worktree {
                id,
                path: status.worktree,
                primary: false,
                locked: false,
                created_at_unix_ms: None,
                branch: status.branch,
                head: status.head.map(|oid| Head {
                    oid,
                    committed_at_unix_ms: None,
                }),
                comparison: None,
                dirty: Some(status.dirty),
                link: None,
                error: None,
                status_read_at: Some(Instant::now()),
                // A time to come was told by a clock that has been set back
                // since. How old the status is isn't known then.
                status_asked_at: if asked_at <= now {
                    asked_at
                } else {
                    Duration::ZERO
                },
            });
        }
        kept
    }

    /// The status of `worktree`, one of these, as a later daemon can go by it.
    /// `None` where Git couldn't say, or nothing would tell whether it still
    /// holds then.
    pub fn status(&self, worktree: &Worktree) -> Option<store::Status> {
        let dirty = worktree
            .dirty
            .clone()
            .filter(|_| worktree.error.is_none())?;
        let evidence = self.status_reads.get(&worktree.id)?.digest()?;
        Some(store::Status {
            worktree: worktree.path.clone(),
            asked_at_unix_ms: u64::try_from(worktree.status_asked_at.as_millis()).ok()?,
            evidence,
            branch: worktree.branch.clone(),
            head: worktree.head.as_ref().map(|head| head.oid.clone()),
            dirty,
        })
    }
}

pub(super) struct Input<'a> {
    pub id: ProjectId,
    pub repository: &'a Path,
    pub previous: Option<&'a Local>,
    /// What changed since `previous`: which worktrees to re-read, and
    /// whether the worktree list or the refs moved.
    pub change: &'a git_watch::Change,
    /// Re-read every worktree's status whatever changed, as a first scan
    /// or a request for a fresh board does.
    pub full: bool,
    /// Worktrees someone works in now: a live session runs in them. Their
    /// files are watched first; the rest are watched for Git's bookkeeping
    /// alone, apart from the primary checkout.
    pub in_use: &'a BTreeSet<PathBuf>,
    pub hints: &'a ForgeHints,
    pub now_unix_ms: u64,
    pub cancellation: &'a CancellationToken,
}

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

pub(super) fn scan(input: Input<'_>) -> Result<Local, String> {
    scan_with(input, &RepositoryService::system("git"))
}

fn scan_with<E: ProcessExecutor>(
    input: Input<'_>,
    git: &RepositoryService<E>,
) -> Result<Local, String> {
    let census = Census::new(git);
    let Input {
        id,
        repository,
        previous,
        change,
        full,
        in_use,
        hints,
        now_unix_ms,
        cancellation,
    } = input;
    let full = full || previous.is_none();
    let repository = &*super::git_directory(repository)?;

    // The worktree list moves only with Git's worktree bookkeeping, which
    // the watcher reports as a topology change, as it does when it cannot
    // see the bookkeeping at all.
    let listed = match previous {
        Some(previous) if !full && !change.topology => None,
        _ => Some(
            git.list_worktrees(repository, cancellation)
                .map_err(text)?
                .into_iter()
                .collect::<Arc<[_]>>(),
        ),
    };
    let listed_at = match &listed {
        Some(_) => Some(Instant::now()),
        None => previous.and_then(|previous| previous.listed_at),
    };
    let records = match (&listed, previous) {
        (Some(records), _) => records.clone(),
        (None, Some(previous)) => previous.records.clone(),
        (None, None) => unreachable!("a first scan lists its worktrees"),
    };
    let listed = listed.is_some();
    let primary_path = records
        .first()
        .filter(|record| !record.bare)
        .map(|record| record.path.clone());
    // The default branch and the branch tips move only with the refs, and
    // with the configuration that names a remote's default branch.
    // An open pull request's branch is also read as each remote that names
    // its repository last fetched it, which remotes the configuration says.
    let tracked = tracked_branches(hints);
    let (base_ref, tips, tracking) = match previous {
        Some(previous)
            if !listed
                && !change.references
                && !change.configuration
                && previous.tracked == tracked =>
        {
            (
                previous.base_ref.clone(),
                previous.tips.clone(),
                previous.tracking.clone(),
            )
        }
        _ => {
            let base_ref = git
                .default_branch_ref(repository, cancellation)
                .map_err(text)?;
            // Which remotes name a repository moves only with the
            // configuration.
            let tracking = match previous {
                Some(previous)
                    if !listed && !change.configuration && previous.tracked == tracked =>
                {
                    previous.tracking.clone()
                }
                _ => tracking_refs(git, repository, &tracked, cancellation),
            };
            let mut patterns = vec!["refs/heads"];
            if let Some(base) = &base_ref {
                patterns.push(base);
            }
            patterns.extend(tracking.values().flatten().map(String::as_str));
            let tips = census
                .ref_tips(repository, &patterns, cancellation)
                .map_err(text)?
                .into();
            (base_ref, tips, tracking)
        }
    };
    let base = base_ref.as_ref().and_then(|refname| {
        tips.iter()
            .find(|tip| tip.refname.as_os_str() == OsStr::new(refname))
            .map(|tip| Base {
                refname: refname.clone(),
                oid: tip.oid.clone(),
            })
    });
    let local_tips = tips
        .iter()
        .filter_map(|tip| {
            let name = tip
                .refname
                .as_encoded_bytes()
                .strip_prefix(b"refs/heads/")?;
            Some((branch_identity(OsStr::from_bytes(name)), tip))
        })
        .collect::<BTreeMap<_, _>>();

    // Earlier facts by worktree, and the Git directory the retained watch
    // plan read for each: looked up once per record, not searched for.
    let retained = previous
        .into_iter()
        .flat_map(|previous| &previous.worktrees)
        .map(|old| (old.id, old))
        .collect::<HashMap<_, _>>();
    let planned = previous
        .and_then(|previous| previous.plan.as_ref())
        .into_iter()
        .flat_map(|plan| &plan.worktrees)
        .map(|worktree| (worktree.id, worktree.git_dir.as_path()))
        .collect::<HashMap<_, _>>();
    let mut worktrees = Vec::new();
    let mut status_reads = HashMap::with_capacity(records.len());
    let mut rescanned = BTreeSet::new();
    for record in records
        .iter()
        .filter(|record| !record.bare && record.prunable_reason.is_none())
    {
        let old = retained.get(&record.id).copied();
        let primary = primary_path.as_ref() == Some(&record.path);
        // Git may still list a linked worktree whose marker was removed.
        // Suppress its row and watch entry while retaining the listed
        // candidate so a repaired marker can come back on a selective scan.
        if !primary && (listed || old.is_none()) && git_watch::checkout_removed(&record.path) {
            continue;
        }
        let prior_status = previous.and_then(|previous| previous.status_reads.get(&record.id));
        let listed_branch = record
            .branch
            .as_deref()
            .map(|branch| branch.strip_prefix("refs/heads/").unwrap_or(branch));
        let symbolic_branch = || {
            census
                .symbolic_branch(&record.path, cancellation)
                .map(|branch| branch.as_deref().map(branch_identity))
        };
        let listed_branch = if listed && listed_branch.is_some_and(|name| name.contains('\u{fffd}'))
        {
            symbolic_branch().map(|branch| branch.map(Cow::Owned))
        } else {
            Ok(listed_branch.map(Cow::Borrowed))
        };
        // A shared ref change names no worktree; a commit, reset or branch
        // switch moves the head or branch `git worktree list` reports, or the
        // tip of the branch checked out. A detached head moves only with
        // the worktree's own `HEAD`, which names it.
        let moved = |old: &Worktree| {
            let head = old.head.as_ref().map(|head| &head.oid);
            if listed {
                old.path != record.path
                    || head != record.head_oid.as_ref()
                    || !listed_branch
                        .as_ref()
                        .is_ok_and(|branch| old.branch.as_deref() == branch.as_deref())
            } else {
                old.branch
                    .as_deref()
                    .is_some_and(|branch| local_tips.get(branch).map(|tip| &tip.oid) != head)
            }
        };
        let reread = full
            || change.worktrees.contains(&record.id)
            || change.untracked.contains(&record.id)
            || old.is_none_or(|old| old.error.is_some() || moved(old))
            || (change.rescan && git_watch::StatusRead::needs_rescan(prior_status, &record.path));
        if !reread && let Some(read) = prior_status {
            status_reads.insert(record.id, read.clone());
        }
        if !reread
            && !listed
            && !change.rescan
            && let Some(old) = old
        {
            // Nothing this scan read can have moved it.
            let mut worktree = old.clone();
            worktree.comparison = None;
            worktrees.push(worktree);
            continue;
        }
        let mut worktree = Worktree {
            id: record.id,
            path: record.path.clone(),
            primary,
            locked: record.lock.locked,
            created_at_unix_ms: record
                .created_at_unix_ms
                .and_then(|at| u64::try_from(at).ok()),
            branch: listed_branch.ok().flatten().map(Cow::into_owned),
            head: record.head_oid.clone().map(|oid| Head {
                oid,
                committed_at_unix_ms: None,
            }),
            comparison: None,
            dirty: None,
            link: None,
            error: None,
            status_read_at: None,
            status_asked_at: match old {
                Some(old) if !reread => old.status_asked_at,
                _ => steady_now(),
            },
        };
        if !listed && let Some(old) = old {
            // The list was not read again: the head and branch last read
            // stand until this worktree's status replaces them.
            worktree.branch = old.branch.clone();
            worktree.head = old.head.clone();
        }
        if reread {
            if change.rescan {
                rescanned.insert(record.id);
            }
            match git_watch::StatusRead::read(&record.path, || {
                census.activity_status(&record.path, cancellation)
            }) {
                Ok((status, read)) => {
                    worktree.status_read_at = Some(read.completed_at);
                    apply_status(&mut worktree, &status);
                    status_reads.insert(record.id, read);
                }
                // Its own removal is often what the scan was woken for, and
                // one missing checkout must not fail its siblings.
                Err(_) if git_watch::checkout_removed(&record.path) => continue,
                Err(error) => worktree.error = Some(error.to_string()),
            }
        } else if let Some(old) = old {
            worktree.dirty = old.dirty.clone();
            worktree.status_read_at = old.status_read_at;
            if worktree.head.is_none() {
                worktree.head = old.head.clone();
            }
        }
        // Status also decodes names for display. Resolve its ambiguous
        // replacement character before using it as a branch identity.
        if (reread || !listed)
            && worktree
                .branch
                .as_deref()
                .is_some_and(|branch| branch.contains('\u{fffd}'))
        {
            match symbolic_branch() {
                Ok(branch) => worktree.branch = branch,
                Err(error) => {
                    worktree.branch = None;
                    worktree.error = Some(error.to_string());
                }
            }
        }
        // A missed event could have changed the link without changing status.
        // Its small local file can be read independently of Git status.
        worktree.link = match old {
            Some(old) if !reread && !change.rescan => old.link.clone(),
            _ => (!change.rescan)
                .then(|| planned.get(&record.id))
                .flatten()
                .map(|git_dir| git_dir.to_path_buf())
                .or_else(|| {
                    crate::project_location::git_directories(&record.path)
                        .map(|directories| directories.private)
                })
                .and_then(|git_dir| crate::linear::context::linked_in_git_dir(&git_dir).ok())
                .flatten(),
        };
        worktrees.push(worktree);
    }

    // Only checked-out branches or those named by pull requests might earn a
    // card, regardless of name encoding. Measuring every branch of a large
    // repository costs seconds; these are a handful.
    let checked_out = worktrees
        .iter()
        .filter_map(|worktree| worktree.branch.as_deref())
        .collect::<BTreeSet<_>>();
    let mut branches = BTreeMap::new();
    for (name, tip) in &local_tips {
        if checked_out.contains(name.as_str()) || hints.branches.contains(name) {
            branches.insert(
                name.to_owned(),
                Branch {
                    oid: tip.oid.clone(),
                    committed_at_unix_ms: None,
                    comparison: None,
                },
            );
        }
    }

    // When each of their commits was made, which never changes: read for those
    // the last scan had none of. One that is not here, or that Git cannot
    // read, only goes without its time.
    let mut times = previous.map(Local::commit_times).unwrap_or_default();
    let undated = worktrees
        .iter()
        .filter_map(|worktree| worktree.head.as_ref())
        .map(|head| head.oid.as_str())
        .chain(branches.values().map(|branch| branch.oid.as_str()))
        .filter(|oid| !times.contains_key(*oid))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    times.extend(census.commit_times(repository, &undated, cancellation));
    for head in worktrees
        .iter_mut()
        .filter_map(|worktree| worktree.head.as_mut())
    {
        head.committed_at_unix_ms = times.get(&head.oid).copied();
    }
    for branch in branches.values_mut() {
        branch.committed_at_unix_ms = times.get(&branch.oid).copied();
    }

    let mut divergence = HashMap::new();
    if let Some(base) = &base {
        let cached = |oid: &str| {
            previous.and_then(|previous| {
                previous
                    .divergence
                    .get(&(oid.to_owned(), base.oid.clone()))
                    .copied()
            })
        };
        // Counted by commit, never by ref: one that moved since the tips were
        // read would be counted where it is now, and whether the commit read
        // here has landed is decided, and remembered, from these counts.
        let oids = branches
            .values()
            .map(|branch| branch.oid.as_str())
            .chain(
                worktrees
                    .iter()
                    .filter_map(|worktree| Some(worktree.head.as_ref()?.oid.as_str())),
            )
            .collect::<BTreeSet<_>>();
        let mut unmeasured = Vec::new();
        let mut counts = HashMap::new();
        for oid in oids {
            match cached(oid) {
                Some(known) => {
                    counts.insert(oid.to_owned(), known);
                }
                None => unmeasured.push(oid),
            }
        }
        // One that cannot be counted is only uncompared.
        counts.extend(census.revisions_divergence(
            repository,
            &base.oid,
            &unmeasured,
            cancellation,
        ));
        let compared = |oid: &str| Some(comparison(base, *counts.get(oid)?));
        for branch in branches.values_mut() {
            branch.comparison = compared(&branch.oid);
        }
        for worktree in &mut worktrees {
            worktree.comparison = worktree.head.as_ref().and_then(|head| compared(&head.oid));
        }
        divergence.extend(
            counts
                .into_iter()
                .map(|(oid, counts)| ((oid, base.oid.clone()), counts)),
        );
    }

    // The words a card goes by come from the commits its branch adds. A
    // detached checkout adds some too, but may only be a look at part of a
    // branch, so no branch is said to be built on it.
    let own = base.as_ref().map_or_else(Arc::default, |base| {
        let adds = |comparison: &Option<Comparison>| {
            comparison
                .as_ref()
                .is_some_and(|comparison| (1..=own::MOST_COMMITS).contains(&comparison.ahead))
        };
        let detached = worktrees
            .iter()
            .filter(|worktree| adds(&worktree.comparison))
            .filter_map(|worktree| Some((worktree.head.as_ref()?.oid.as_str(), false)));
        let named = branches
            .values()
            .filter(|branch| adds(&branch.comparison))
            .map(|branch| (branch.oid.as_str(), true));
        OwnCommits::read(
            previous.map(|previous| &previous.own),
            &base.oid,
            detached.chain(named).collect(),
            |heads| census.commits_beyond(repository, &base.oid, heads, cancellation),
        )
    });

    // Git's answers are kept by commit, so a rescan asks only about commits
    // that moved. A commit Git could not answer for, such as a pull request
    // head it was never sent, is asked about again once the refs move, as a
    // fetch that brings it moves them.
    let census_kept = previous.is_some_and(|previous| Arc::ptr_eq(&previous.tips, &tips));
    let mut reachable = HashMap::new();
    // A busy project has over a hundred pull requests whose heads were never
    // fetched. They are found in one process, rather than by one that fails
    // for each.
    let new_heads = hints
        .merged
        .iter()
        .flat_map(|(name, heads)| heads.iter().map(move |head| (name, head)))
        .chain(
            hints
                .open
                .iter()
                .flat_map(|(name, heads)| heads.keys().map(move |head| (name, head))),
        )
        .filter(|(name, head)| {
            let Some(branch) = branches.get(*name) else {
                return false;
            };
            let answered = previous.is_some_and(|previous| {
                let key = (branch.oid.clone(), (*head).clone());
                previous.reachable.contains_key(&key)
                    || census_kept && previous.unreadable.contains(*head)
            });
            branch.oid != **head && !answered
        })
        .map(|(_, head)| head.as_str())
        .collect::<BTreeSet<_>>();
    let mut unreadable = census
        .missing(repository, new_heads.iter().copied(), cancellation)
        .unwrap_or_else(|error| {
            tracing::debug!(%error, "which pull request heads are here could not be read at once");
            BTreeSet::new()
        });
    let tracking_tips = tracking
        .values()
        .flatten()
        .filter_map(|refname| {
            let tip = tips
                .iter()
                .find(|tip| tip.refname.as_os_str() == OsStr::new(refname))?;
            Some((refname.as_str(), tip.oid.as_str()))
        })
        .collect::<BTreeMap<_, _>>();
    // Pre-batch uncached local `(ancestor, descendant)` reachability queries
    // into a single `git rev-list --topo-order --parents --stdin` pass instead
    // of spawning one `git merge-base --is-ancestor` per pull request head.
    {
        let is_unreadable = |oid: &str| {
            unreadable.contains(oid)
                || (census_kept
                    && previous.is_some_and(|previous| previous.unreadable.contains(oid)))
        };
        let mut batch_pairs: Vec<(&str, &str)> = Vec::new();
        let mut seen_pairs: HashSet<(&str, &str)> = HashSet::new();
        fn push_pair<'a>(
            ancestor: &'a str,
            descendant: &'a str,
            is_unreadable: &impl Fn(&str) -> bool,
            previous: Option<&Local>,
            seen_pairs: &mut HashSet<(&'a str, &'a str)>,
            batch_pairs: &mut Vec<(&'a str, &'a str)>,
        ) {
            if ancestor == descendant || is_unreadable(ancestor) || is_unreadable(descendant) {
                return;
            }
            if previous.is_some_and(|previous| {
                previous
                    .reachable
                    .contains_key(&(ancestor.to_owned(), descendant.to_owned()))
            }) {
                return;
            }
            if seen_pairs.insert((ancestor, descendant)) {
                batch_pairs.push((ancestor, descendant));
            }
        }
        for (name, heads) in &hints.merged {
            let Some(branch) = branches.get(name) else {
                continue;
            };
            for head in heads {
                if !is_unreadable(head) {
                    push_pair(
                        &branch.oid,
                        head,
                        &is_unreadable,
                        previous,
                        &mut seen_pairs,
                        &mut batch_pairs,
                    );
                } else if branch.comparison.is_none()
                    && let Some(base) = &base
                {
                    push_pair(
                        &branch.oid,
                        &base.oid,
                        &is_unreadable,
                        previous,
                        &mut seen_pairs,
                        &mut batch_pairs,
                    );
                }
            }
        }
        for (name, heads) in &hints.open {
            let Some(branch) = branches.get(name) else {
                continue;
            };
            for head in heads.keys() {
                if !is_unreadable(head) {
                    push_pair(
                        &branch.oid,
                        head,
                        &is_unreadable,
                        previous,
                        &mut seen_pairs,
                        &mut batch_pairs,
                    );
                    push_pair(
                        head,
                        &branch.oid,
                        &is_unreadable,
                        previous,
                        &mut seen_pairs,
                        &mut batch_pairs,
                    );
                } else if let Some(refs) = tracking.get(name) {
                    for refname in refs {
                        if let Some(&fetched) = tracking_tips.get(refname.as_str()) {
                            push_pair(
                                &branch.oid,
                                fetched,
                                &is_unreadable,
                                previous,
                                &mut seen_pairs,
                                &mut batch_pairs,
                            );
                        }
                    }
                }
            }
        }
        if batch_pairs.len() >= 2 && !cancellation.is_cancelled() {
            match census.batch_is_ancestor(repository, &batch_pairs, cancellation) {
                Ok(batched) => reachable.extend(batched),
                Err(error) if cancellation.is_cancelled() => return Err(error.to_string()),
                Err(error) => {
                    tracing::debug!(%error, pairs = batch_pairs.len(), "batched ancestry check fell back to individual queries");
                }
            }
        }
    }
    let mut contains = |ancestor: &str, descendant: &str| -> Option<bool> {
        if ancestor == descendant {
            return Some(true);
        }
        if cancellation.is_cancelled() {
            return None;
        }
        let key = (ancestor.to_owned(), descendant.to_owned());
        let known = reachable
            .get(&key)
            .or_else(|| previous.and_then(|previous| previous.reachable.get(&key)))
            .copied();
        if let Some(contained) = known {
            reachable.insert(key, contained);
            return Some(contained);
        }
        if unreadable.contains(descendant)
            || census_kept
                && previous.is_some_and(|previous| previous.unreadable.contains(descendant))
        {
            unreadable.insert(descendant.to_owned());
            return None;
        }
        match census.is_ancestor(repository, ancestor, descendant, cancellation) {
            Ok(contained) => {
                reachable.insert(key, contained);
                Some(contained)
            }
            Err(_) => {
                unreadable.insert(descendant.to_owned());
                None
            }
        }
    };

    // A merged pull request lands a card only when nothing local remains
    // beyond its head. A head that is not present locally (GitHub's "Update
    // branch", say) is not an answer; the default branch containing the local
    // head is one. It does exactly when the head adds no commit to it, which
    // was just measured for every branch together: asking Git for each took a
    // process per such pull request whenever the default branch moved.
    let mut ancestry = BTreeMap::new();
    let mut behind = BTreeMap::new();
    for (name, heads) in &hints.merged {
        let Some(branch) = branches.get(name) else {
            continue;
        };
        for head in heads {
            let contained = contains(&branch.oid, head).or_else(|| {
                let base = base.as_ref()?;
                let landed = match &branch.comparison {
                    Some(comparison) => comparison.ahead == 0,
                    None => contains(&branch.oid, &base.oid)?,
                };
                landed.then_some(true)
            });
            if let Some(contained) = contained {
                ancestry.insert((branch.oid.clone(), head.clone()), contained);
            }
        }
    }
    // An open pull request lacks unpushed commits when its head contains the
    // local branch, which is then behind it or at it. A head Git does not
    // have (a push from another machine, a suggestion committed on GitHub) is
    // not an answer; the branch as its remote last fetched it containing the
    // local commit says that commit was pushed there.
    for (name, heads) in &hints.open {
        let Some(branch) = branches.get(name) else {
            continue;
        };
        let fetched = tracking
            .get(name)
            .into_iter()
            .flatten()
            .filter_map(|refname| tracking_tips.get(refname.as_str()).copied())
            .collect::<Vec<_>>();
        for head in heads.keys() {
            let held = contains(&branch.oid, head);
            let contained = held.unwrap_or_else(|| {
                fetched
                    .iter()
                    .any(|fetched| contains(&branch.oid, fetched) == Some(true))
            });
            ancestry.insert((branch.oid.clone(), head.clone()), contained);
            // A head Git could not answer for, as one it was never sent, is
            // ahead of everything here; one it has is unless the branch
            // holds it.
            let ahead = match held {
                Some(_) => contains(head, &branch.oid).map(|pulled| !pulled),
                None => Some(true),
            };
            if let Some(ahead) = ahead {
                behind.insert((branch.oid.clone(), head.clone()), ahead);
            }
        }
    }

    // A periodic scan also repairs topology events the watcher missed. Compare
    // the plan with the checkouts this scan actually accepted, rather than
    // only looking for vanished records: newly discovered or moved checkouts
    // otherwise get cards without ever joining the watch plan. Comparing the
    // retained plan also retries a membership change whose plan read failed.
    let roots = worktrees
        .iter()
        .map(|worktree| (worktree.id, &worktree.path))
        .collect::<BTreeMap<_, _>>();
    let previous_plan = previous.and_then(|previous| previous.plan.clone());
    let membership_changed = previous_plan.as_ref().is_none_or(|plan| {
        plan.worktrees.len() != roots.len()
            || plan
                .worktrees
                .iter()
                .any(|worktree| roots.get(&worktree.id).copied() != Some(&worktree.root))
    });
    let retry_plan = previous.is_some_and(|previous| previous.plan_error.is_some());
    // Files are watched first in the worktrees someone works in and the
    // primary checkout, then, within the budget, in those with uncommitted
    // changes or recent work, where an agent elsewhere may be editing by
    // path. Git's bookkeeping is watched in every one.
    let recent = |worktree: &Worktree| {
        worktree.dirty.as_ref().is_some_and(|dirty| dirty.paths > 0)
            || worktree
                .changed_at_unix_ms()
                .is_some_and(|at| now_unix_ms.saturating_sub(at) <= crate::work::ACTIVE_WINDOW_MS)
    };
    let interests = worktrees
        .iter()
        .map(|worktree| {
            let interest = if in_use.contains(&worktree.path) {
                git_watch::Interest::Active
            } else if worktree.primary {
                git_watch::Interest::Shown
            } else if recent(worktree) {
                git_watch::Interest::Background
            } else {
                git_watch::Interest::Metadata
            };
            (worktree.id, interest)
        })
        .collect::<HashMap<_, _>>();
    let interest = |id: WorktreeId| {
        interests
            .get(&id)
            .copied()
            .unwrap_or(git_watch::Interest::Metadata)
    };
    let interest_changed = previous_plan.as_ref().is_some_and(|plan| {
        plan.worktrees
            .iter()
            .any(|worktree| worktree.interest() != interest(worktree.id))
    });
    let mut plan_retry = BTreeSet::new();
    let (plan, plan_error) = if membership_changed
        || change.membership
        || change.topology
        || retry_plan
        || interest_changed
    {
        let checkouts = records
            .iter()
            .filter(|record| roots.contains_key(&record.id))
            .cloned()
            .collect::<Vec<_>>();
        let unavailable = records
            .iter()
            .filter(|record| !record.bare && !roots.contains_key(&record.id))
            .map(|record| record.path.clone())
            .collect();
        let prior_retry = previous.map(|previous| &previous.plan_retry);
        let empty = BTreeSet::new();
        let refresh = git_watch::Project::refresh_plan(
            id,
            repository.to_path_buf(),
            &checkouts,
            unavailable,
            cancellation,
            previous_plan.as_deref(),
            prior_retry.unwrap_or(&empty),
            change.worktrees.iter().chain(&rescanned).copied(),
            &interest,
        );
        plan_retry = refresh.retry;
        match refresh.plan {
            Some(plan) => (Some(Arc::new(plan)), None),
            // Without a plan the project is polled; its cards still stand.
            None => (previous_plan, refresh.error),
        }
    } else {
        (
            previous_plan,
            previous.and_then(|previous| previous.plan_error.clone()),
        )
    };

    Ok(Local {
        scanned_at_unix_ms: now_unix_ms,
        root: primary_path,
        base,
        worktrees,
        branches,
        branch_names: local_tips.into_keys().collect(),
        own,
        ancestry,
        behind,
        reachable,
        unreadable,
        plan,
        plan_error,
        plan_retry,
        divergence,
        records,
        status_reads,
        base_ref,
        tips,
        tracked,
        tracking,
        listed_at,
    })
}

/// Each open pull request's branch with the repository it comes from, once.
fn tracked_branches(hints: &ForgeHints) -> Vec<(String, GitHubRepoKey)> {
    let mut tracked = Vec::<(String, GitHubRepoKey)>::new();
    for (name, heads) in &hints.open {
        for repository in heads.values() {
            if !tracked
                .iter()
                .any(|(known, key)| known == name && key.same_repository(repository))
            {
                tracked.push((name.clone(), repository.clone()));
            }
        }
    }
    tracked
}

/// Each tracked branch's remote-tracking refs: the branch under every remote
/// that names the repository its pull request comes from. A configuration
/// Git cannot read names none.
fn tracking_refs<E: ProcessExecutor>(
    git: &RepositoryService<E>,
    repository: &Path,
    tracked: &[(String, GitHubRepoKey)],
    cancellation: &CancellationToken,
) -> BTreeMap<String, Vec<String>> {
    let mut tracking = BTreeMap::<String, Vec<String>>::new();
    if tracked.is_empty() {
        return tracking;
    }
    let remotes = match git.remotes(repository, cancellation) {
        Ok(remotes) => remotes,
        Err(error) => {
            tracing::debug!(%error, "reading remotes for pull request branches");
            return tracking;
        }
    };
    for remote in &remotes {
        let keys = [remote.fetch_url.as_deref(), remote.push_url.as_deref()]
            .into_iter()
            .flatten()
            .filter_map(remote_repository_key)
            .collect::<Vec<_>>();
        for (name, repository) in tracked {
            if keys.iter().any(|key| key.same_repository(repository)) {
                let refs = tracking.entry(name.clone()).or_default();
                let refname = format!("refs/remotes/{}/{name}", remote.name);
                if !refs.contains(&refname) {
                    refs.push(refname);
                }
            }
        }
    }
    tracking
}

fn comparison(base: &Base, counts: Divergence) -> Comparison {
    Comparison {
        base: base
            .refname
            .strip_prefix("refs/remotes/")
            .or_else(|| base.refname.strip_prefix("refs/heads/"))
            .unwrap_or(&base.refname)
            .to_owned(),
        ahead: counts.ahead,
        behind: counts.behind,
    }
}

fn apply_status(worktree: &mut Worktree, status: &StatusSnapshot) {
    match &status.head {
        HeadState::Branch { name, oid } => {
            worktree.branch = Some(name.clone());
            worktree.head = Some(Head {
                oid: oid.clone(),
                committed_at_unix_ms: None,
            });
        }
        HeadState::Unborn { branch } => {
            worktree.branch = branch.clone();
            worktree.head = None;
        }
        HeadState::Detached { oid } => {
            worktree.branch = None;
            worktree.head = Some(Head {
                oid: oid.clone(),
                committed_at_unix_ms: None,
            });
        }
        HeadState::Unknown => {}
    }
    worktree.dirty = Some(dirty(&worktree.path, status));
}

/// Changed paths counted once each, whichever areas they changed in, and the
/// newest of their modification times. A deleted path dates by its directory,
/// whose entry list changed when it went.
fn dirty(root: &Path, status: &StatusSnapshot) -> Dirty {
    let paths = status
        .entries
        .iter()
        .map(|entry| entry.path.as_bytes())
        .collect::<BTreeSet<_>>();
    let conflicted = status
        .entries
        .iter()
        .filter(|entry| entry.conflict.is_some())
        .map(|entry| entry.path.as_bytes())
        .collect::<BTreeSet<_>>();
    let newest = status
        .entries
        .iter()
        .take(MAX_TIMED_PATHS)
        .filter_map(|entry| {
            let path = entry.path.resolve(root);
            std::fs::symlink_metadata(&path)
                .ok()
                .or_else(|| std::fs::metadata(path.parent()?).ok())?
                .modified()
                .ok()
        })
        .max()
        .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok());
    Dirty {
        paths: u32::try_from(paths.len()).unwrap_or(u32::MAX),
        conflicted: u32::try_from(conflicted.len()).unwrap_or(u32::MAX),
        newest_modified_at_unix_ms: newest,
    }
}

/// Whether a failed read is explained by the directory no longer being a
/// checkout, as during `git worktree remove`; a permission or transient I/O
/// failure is not evidence of that.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::work::census::MOST_COUNTED_TOGETHER;
    use crate::repository::{CommandSpec, ProcessFailure, ProcessOutput, SystemProcessExecutor};
    use std::sync::Mutex;

    struct Fixture {
        _directory: tempfile::TempDir,
        root: PathBuf,
        linked: PathBuf,
    }

    fn git(root: &Path, arguments: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["-c", "user.name=Test", "-c", "commit.gpgsign=false"])
            .args(["-c", "init.defaultBranch=main"])
            .args(arguments)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .output()
            .unwrap();
        assert!(output.status.success(), "git {arguments:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    fn fixture() -> Fixture {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q"]);
        // What Git starts after a commit removes the records of worktrees it
        // finds unfinished, also of one that is just being added.
        git(&root, &["config", "maintenance.auto", "false"]);
        git(&root, &["config", "user.email", "me@example.com"]);
        std::fs::write(root.join("README"), "one\n").unwrap();
        std::fs::write(root.join(".gitignore"), "node_modules/\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "one"]);
        git(&root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(
            &root,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        );
        let linked = directory.path().join("linked");
        git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                linked.to_str().unwrap(),
            ],
        );
        std::fs::write(linked.join("README"), "two\n").unwrap();
        git(&linked, &["commit", "-q", "-am", "two"]);
        // A branch a pull request names and one nothing names.
        git(&root, &["branch", "mine", "feature"]);
        git(&root, &["branch", "theirs", "feature"]);
        Fixture {
            root: root.canonicalize().unwrap(),
            linked: linked.canonicalize().unwrap(),
            _directory: directory,
        }
    }

    fn scan_key(key: &Path) -> Result<Local, String> {
        scan(Input {
            id: ProjectId::new(),
            repository: key,
            previous: None,
            change: &git_watch::Change::default(),
            full: true,
            in_use: &BTreeSet::new(),
            hints: &ForgeHints::default(),
            now_unix_ms: crate::chat::now_ms().unwrap(),
            cancellation: &CancellationToken::new(),
        })
    }

    /// A folder keeps its key when Git is set up in it.
    #[test]
    fn a_folder_key_is_scanned_as_its_own_repository_only() {
        let fixture = fixture();
        let under_git = scan_key(&fixture.root.join(".git")).unwrap();
        let under_folder = scan_key(&fixture.root).unwrap();
        let paths = |local: &Local| {
            local
                .worktrees
                .iter()
                .map(|worktree| (worktree.path.clone(), worktree.branch.clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(paths(&under_folder), paths(&under_git));
        assert_eq!(under_folder.branch_names, under_git.branch_names);
        assert!(under_folder.plan_error.is_none());

        let notes = fixture.root.join("notes");
        std::fs::create_dir(&notes).unwrap();
        git(&notes, &["init", "-q"]);
        assert_eq!(scan_key(&notes).unwrap().worktrees.len(), 1);
        std::fs::write(notes.join(".git/HEAD"), "broken\n").unwrap();
        assert!(scan_key(&notes).is_err());
        std::fs::remove_dir_all(notes.join(".git")).unwrap();
        assert!(scan_key(&notes).is_err());
    }

    fn run(fixture: &Fixture, previous: Option<&Local>, change: &git_watch::Change) -> Local {
        run_with(fixture, previous, change, false, &BTreeSet::new())
    }

    fn run_with(
        fixture: &Fixture,
        previous: Option<&Local>,
        change: &git_watch::Change,
        full: bool,
        in_use: &BTreeSet<PathBuf>,
    ) -> Local {
        run_at(
            fixture,
            previous,
            change,
            full,
            in_use,
            crate::chat::now_ms().unwrap(),
        )
    }

    fn run_at(
        fixture: &Fixture,
        previous: Option<&Local>,
        change: &git_watch::Change,
        full: bool,
        in_use: &BTreeSet<PathBuf>,
        now_unix_ms: u64,
    ) -> Local {
        let hints = ForgeHints {
            branches: BTreeSet::from(["mine".to_owned()]),
            merged: BTreeMap::from([(
                "feature".to_owned(),
                BTreeSet::from([git(&fixture.root, &["rev-parse", "feature"])
                    .trim()
                    .to_owned()]),
            )]),
            open: BTreeMap::new(),
        };
        run_hinted(fixture, previous, change, full, in_use, now_unix_ms, &hints)
    }

    fn run_hinted(
        fixture: &Fixture,
        previous: Option<&Local>,
        change: &git_watch::Change,
        full: bool,
        in_use: &BTreeSet<PathBuf>,
        now_unix_ms: u64,
        hints: &ForgeHints,
    ) -> Local {
        let repository = fixture.root.join(".git");
        // A project keeps its ID across scans, as the board's does.
        let id = previous
            .and_then(|previous| previous.plan.as_ref())
            .map_or_else(ProjectId::new, |plan| plan.id);
        scan(Input {
            id,
            repository: &repository,
            previous,
            change,
            full,
            in_use,
            hints,
            now_unix_ms,
            cancellation: &CancellationToken::new(),
        })
        .unwrap()
    }

    #[test]
    fn a_branch_goes_by_the_commits_it_adds_and_is_read_again_only_when_it_moves() {
        let fixture = fixture();
        let rev = |revision: &str| {
            git(&fixture.root, &["rev-parse", revision])
                .trim()
                .to_owned()
        };
        let subject = |local: &Local, revision: &str| {
            local
                .own
                .of(&rev(revision))
                .and_then(|own| own.subject.clone())
        };
        let everything = git_watch::Change {
            membership: true,
            topology: true,
            references: true,
            ..Default::default()
        };
        let first = run(&fixture, None, &everything);
        assert_eq!(subject(&first, "feature").as_deref(), Some("two"));
        assert_eq!(subject(&first, "main"), None);
        let again = run(&fixture, Some(&first), &everything);
        assert!(Arc::ptr_eq(&first.own, &again.own));

        // A checkout of an earlier commit is no branch, so the branch still
        // goes by its first.
        std::fs::write(fixture.linked.join("README"), "three\n").unwrap();
        git(&fixture.linked, &["commit", "-q", "-am", "three"]);
        let looking = fixture.root.with_file_name("looking");
        git(
            &fixture.root,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                looking.to_str().unwrap(),
                "feature^",
            ],
        );
        // Its pull request's branches go too, or they would end where it was.
        git(&fixture.root, &["branch", "-D", "mine", "theirs"]);
        let moved = run(&fixture, Some(&again), &everything);
        assert_eq!(subject(&moved, "feature").as_deref(), Some("two"));
        assert_eq!(subject(&moved, "feature^").as_deref(), Some("two"));

        // One built on it goes by what it adds.
        git(&looking, &["switch", "-q", "-c", "stacked", "feature"]);
        git(&looking, &["commit", "-q", "--allow-empty", "-m", "four"]);
        let stacked = run(&fixture, Some(&moved), &everything);
        assert_eq!(subject(&stacked, "stacked").as_deref(), Some("four"));
        assert_eq!(subject(&stacked, "feature").as_deref(), Some("two"));
    }

    #[test]
    fn an_open_pull_request_contains_a_branch_it_is_ahead_of() {
        let fixture = fixture();
        let rev = |revision: &str| {
            git(&fixture.root, &["rev-parse", revision])
                .trim()
                .to_owned()
        };
        let commit_on = |parent: &str, message: &str| {
            git(
                &fixture.root,
                &["commit-tree", "feature^{tree}", "-p", parent, "-m", message],
            )
            .trim()
            .to_owned()
        };
        let local = rev("feature");
        let parent = rev("feature^");
        // A suggestion committed on GitHub and fetched, but not pulled.
        let behind = commit_on("feature", "suggestion");
        // The local commit amended, and another pushed in its place.
        let diverged = commit_on("feature^", "elsewhere");
        // A head Git does not have: the suggestion, not yet fetched.
        let unfetched = "0123456789abcdef0123456789abcdef01234567".to_owned();
        let repository = GitHubRepoKey::new("github.com", None, "me", "repo").unwrap();
        let hints = ForgeHints {
            branches: BTreeSet::from(["feature".to_owned()]),
            merged: BTreeMap::new(),
            open: BTreeMap::from([(
                "feature".to_owned(),
                [&behind, &parent, &diverged, &unfetched]
                    .into_iter()
                    .map(|head| (head.clone(), repository.clone()))
                    .collect(),
            )]),
        };
        let scan = |previous: Option<&Local>, change: &git_watch::Change| {
            run_hinted(
                &fixture,
                previous,
                change,
                false,
                &BTreeSet::new(),
                crate::chat::now_ms().unwrap(),
                &hints,
            )
        };
        let contains = |scanned: &Local, head: &str| {
            scanned
                .ancestry
                .get(&(local.clone(), head.to_owned()))
                .copied()
        };
        let fetched = |oid: &str| {
            git(
                &fixture.root,
                &["update-ref", "refs/remotes/origin/feature", oid],
            );
        };
        let moved = git_watch::Change {
            references: true,
            configuration: true,
            ..git_watch::Change::default()
        };

        git(
            &fixture.root,
            &["remote", "add", "origin", "https://github.com/me/repo.git"],
        );
        // A fork's same-named branch is not the pull request's.
        git(
            &fixture.root,
            &[
                "remote",
                "add",
                "fork",
                "https://github.com/someone/repo.git",
            ],
        );
        git(
            &fixture.root,
            &["update-ref", "refs/remotes/fork/feature", &local],
        );
        let first = scan(None, &git_watch::Change::default());
        assert_eq!(
            contains(&first, &behind),
            Some(true),
            "a branch behind its pull request has nothing unpushed"
        );
        assert_eq!(
            contains(&first, &parent),
            Some(false),
            "a branch ahead of its pull request has unpushed commits"
        );
        assert_eq!(contains(&first, &diverged), Some(false));
        assert_eq!(
            contains(&first, &unfetched),
            Some(false),
            "a branch never pushed to the pull request's repository is unpushed"
        );
        let ahead = |head: &str| first.behind.get(&(local.clone(), head.to_owned())).copied();
        assert_eq!(
            ahead(&behind),
            Some(true),
            "a suggestion not pulled is ahead of the branch"
        );
        assert_eq!(ahead(&parent), Some(false));
        assert_eq!(ahead(&diverged), Some(true));
        assert_eq!(
            ahead(&unfetched),
            Some(true),
            "a head Git does not have is ahead of the branch"
        );

        // Pushed before the suggestion, with no upstream configured: the
        // branch as the remote last fetched it holds the local commit.
        fetched(&local);
        let pushed = scan(Some(&first), &moved);
        assert_eq!(contains(&pushed, &unfetched), Some(true));
        assert_eq!(contains(&pushed, &behind), Some(true));
        assert_eq!(contains(&pushed, &parent), Some(false));

        // `git worktree add -b feature PATH origin/main` tracks main, which
        // the branch is not pushed to.
        git(
            &fixture.root,
            &["config", "branch.feature.remote", "origin"],
        );
        git(
            &fixture.root,
            &["config", "branch.feature.merge", "refs/heads/main"],
        );
        let tracking_main = scan(Some(&pushed), &moved);
        assert_eq!(contains(&tracking_main, &unfetched), Some(true));

        // Committed on after the push, or rewritten since.
        fetched(&parent);
        let ahead = scan(Some(&tracking_main), &moved);
        assert_eq!(contains(&ahead, &unfetched), Some(false));
        fetched(&diverged);
        let rewritten = scan(Some(&ahead), &moved);
        assert_eq!(contains(&rewritten, &unfetched), Some(false));
        assert_eq!(contains(&rewritten, &behind), Some(true));

        // Git's answers are by commit: a rescan, even after the refs move,
        // asks Git again only about commits it did not answer for.
        let mut answered = rewritten.clone();
        answered
            .reachable
            .insert((local.clone(), behind.clone()), false);
        let unchanged = scan(Some(&answered), &git_watch::Change::default());
        assert_eq!(contains(&unchanged, &behind), Some(false));
        assert!(unchanged.unreadable.contains(&unfetched));
        let refetched = scan(Some(&unchanged), &moved);
        assert_eq!(contains(&refetched, &behind), Some(false));
        assert_eq!(contains(&refetched, &unfetched), Some(false));
    }

    /// Runs Git, and keeps what it was asked and whether it failed.
    #[derive(Default)]
    struct Asked(std::sync::Mutex<Vec<(Vec<String>, bool)>>);

    impl ProcessExecutor for Asked {
        fn execute(
            &self,
            command: &CommandSpec,
            cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            let answer = SystemProcessExecutor.execute(command, cancellation);
            let failed = !answer
                .as_ref()
                .is_ok_and(|output| matches!(output.exit_code, Some(0 | 1)));
            let arguments = command
                .arguments
                .iter()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect();
            self.0.lock().unwrap().push((arguments, failed));
            answer
        }
    }

    /// Most of a busy project's pull requests come from elsewhere, so Git
    /// lacks their heads. Each used to cost a failed command after every
    /// change of the refs or of the open pull requests.
    #[test]
    fn heads_git_does_not_have_are_found_in_one_command() {
        let fixture = fixture();
        let head = git(&fixture.root, &["rev-parse", "feature"])
            .trim()
            .to_owned();
        let absent = |count: u32| {
            (1..=count)
                .map(|index| format!("{index:040x}"))
                .collect::<Vec<_>>()
        };
        let theirs = GitHubRepoKey::new("github.com", None, "me", "repo").unwrap();
        let here = git(
            &fixture.root,
            &[
                "commit-tree",
                "feature^{tree}",
                "-p",
                "feature",
                "-m",
                "here",
            ],
        )
        .trim()
        .to_owned();
        let hints = |merged: u32, open: u32| ForgeHints {
            branches: BTreeSet::from(["mine".to_owned(), "theirs".to_owned()]),
            merged: BTreeMap::from([("mine".to_owned(), absent(merged).into_iter().collect())]),
            open: BTreeMap::from([(
                "theirs".to_owned(),
                absent(open)
                    .into_iter()
                    .chain([here.clone()])
                    .map(|head| (head, theirs.clone()))
                    .collect(),
            )]),
        };
        let repository = fixture.root.join(".git");
        let asked = Arc::new(Asked::default());
        let service = RepositoryService::new("git", asked.clone());
        let id = ProjectId::new();
        let scan = |previous: Option<&Local>, references: bool, hints: &ForgeHints| {
            let change = git_watch::Change {
                references,
                ..git_watch::Change::default()
            };
            let local = scan_with(
                Input {
                    id,
                    repository: &repository,
                    previous,
                    change: &change,
                    full: false,
                    in_use: &BTreeSet::new(),
                    hints,
                    now_unix_ms: crate::chat::now_ms().unwrap(),
                    cancellation: &CancellationToken::new(),
                },
                &service,
            )
            .unwrap();
            let commands = std::mem::take(&mut *asked.0.lock().unwrap());
            let named = |name: &str| {
                commands
                    .iter()
                    .filter(|(arguments, _)| arguments.iter().any(|argument| argument == name))
                    .count()
            };
            for head in absent(30) {
                assert_eq!(named(&head), 0, "no command is spent on one absent head");
            }
            let failed = commands
                .iter()
                .filter(|(_, failed)| *failed)
                .map(|(arguments, _)| arguments)
                .collect::<Vec<_>>();
            assert!(failed.is_empty(), "{failed:?}");
            (local, named("--batch-check=%(objectname)"))
        };

        let few = hints(20, 20);
        let (first, looks) = scan(None, false, &few);
        assert_eq!(looks, 2, "one for these and one for what is compared");
        for absent in absent(20) {
            let key = (head.clone(), absent);
            assert_eq!(first.behind.get(&key), Some(&true));
            assert_eq!(first.ancestry.get(&key), Some(&false));
        }
        let key = (head.clone(), here.clone());
        assert_eq!(first.ancestry.get(&key), Some(&true));
        assert_eq!(first.behind.get(&key), Some(&true));

        let (same, looks) = scan(Some(&first), false, &few);
        assert_eq!(looks, 0, "nothing new to ask");
        let (more, looks) = scan(Some(&same), false, &hints(20, 30));
        assert_eq!(looks, 1, "one more look for the new ones");
        let (moved, looks) = scan(Some(&more), true, &hints(20, 30));
        assert_eq!(looks, 1, "a fetch may have brought some");
        assert_eq!(moved.ancestry, more.ancestry);
        assert_eq!(moved.behind, more.behind);
    }

    /// Runs Git unless the check, which sees each command's arguments and then
    /// the lines it is to read first, says that one is to fail.
    struct Checked<F>(F);

    /// The command's arguments, then the lines it is to read.
    fn words(command: &CommandSpec) -> Vec<String> {
        command
            .arguments
            .iter()
            .map(|argument| argument.to_string_lossy().into_owned())
            .chain(
                String::from_utf8_lossy(command.stdin.as_deref().unwrap_or_default())
                    .lines()
                    .map(str::to_owned),
            )
            .collect()
    }

    impl<F: Fn(&[String]) -> bool + Send + Sync> ProcessExecutor for Checked<F> {
        fn execute(
            &self,
            command: &CommandSpec,
            cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            let arguments = words(command);
            if (self.0)(&arguments) {
                // Not a plain exit 1, which is an answer to some questions.
                let fails = CommandSpec::new("git").args(["--no-such-option"]);
                return SystemProcessExecutor.execute(&fails, cancellation);
            }
            SystemProcessExecutor.execute(command, cancellation)
        }
    }

    /// The branches `mine` and `feature` with merged pull requests whose heads
    /// Git was never sent, so that only the default branch can say whether
    /// their commits landed. Returns those that did.
    fn landed(
        fixture: &Fixture,
        previous: Option<&Local>,
        fails: impl Fn(&[String]) -> bool + Send + Sync,
    ) -> (Local, Vec<String>) {
        let absent = "1".repeat(40);
        let branches = ["feature", "mine"];
        let hints = ForgeHints {
            branches: branches.map(str::to_owned).into(),
            merged: branches
                .map(|branch| (branch.to_owned(), BTreeSet::from([absent.clone()])))
                .into(),
            open: BTreeMap::new(),
        };
        let local = scan_with(
            Input {
                id: ProjectId::new(),
                repository: &fixture.root.join(".git"),
                previous,
                change: &git_watch::Change {
                    references: true,
                    ..git_watch::Change::default()
                },
                full: false,
                in_use: &BTreeSet::new(),
                hints: &hints,
                now_unix_ms: crate::chat::now_ms().unwrap(),
                cancellation: &CancellationToken::new(),
            },
            &RepositoryService::new("git", Arc::new(Checked(fails))),
        )
        .unwrap();
        let landed = local
            .branches
            .iter()
            .filter(|(name, _)| branches.contains(&name.as_str()))
            .filter(|(_, branch)| {
                let answer = local.ancestry.get(&(branch.oid.clone(), absent.clone()));
                assert_ne!(answer, Some(&false), "an absent head is not an answer");
                answer.is_some()
            })
            .map(|(name, _)| name.clone())
            .collect();
        (local, landed)
    }

    fn asks(arguments: &[String], words: &str) -> bool {
        arguments.iter().any(|argument| argument.contains(words))
    }

    /// Each such branch used to cost a `git merge-base` whenever the default
    /// branch moved: 162 of them, and 12 seconds of CPU, in one busy project.
    #[test]
    fn what_landed_costs_no_command_of_its_own_as_the_default_branch_moves() {
        let fixture = fixture();
        let base = |revision: &str| {
            git(
                &fixture.root,
                &["update-ref", "refs/remotes/origin/main", revision],
            );
        };
        let commit = |message: &str, parent: &str| {
            let arguments = ["commit-tree", "main^{tree}", "-p", parent, "-m", message];
            git(&fixture.root, &arguments).trim().to_owned()
        };
        // Work beside `feature` that lands later than it.
        git(
            &fixture.root,
            &["update-ref", "refs/heads/mine", &commit("beside", "main")],
        );
        let no_command = |arguments: &[String]| {
            assert!(!asks(arguments, "--is-ancestor"), "{arguments:?}");
            false
        };
        let (first, none) = landed(&fixture, None, no_command);
        assert!(none.is_empty(), "{none:?}");
        base(&commit("next", "origin/main"));
        let (beside, none) = landed(&fixture, Some(&first), no_command);
        assert!(none.is_empty(), "{none:?}");
        base(&commit("landed", "feature"));
        let (one, names) = landed(&fixture, Some(&beside), no_command);
        assert_eq!(names, ["feature"]);
        // A default branch that is rewound takes the answer back.
        base("main");
        let (_, none) = landed(&fixture, Some(&one), no_command);
        assert!(none.is_empty(), "{none:?}");
    }

    #[test]
    fn what_landed_is_asked_another_way_when_the_counts_cannot_be_read() {
        let fixture = fixture();
        git(&fixture.root, &["update-ref", "refs/heads/mine", "main"]);
        // The default branch has gone on since `mine` landed.
        let next = ["commit-tree", "main^{tree}", "-p", "main", "-m", "next"];
        let next = git(&fixture.root, &next).trim().to_owned();
        git(
            &fixture.root,
            &["update-ref", "refs/remotes/origin/main", &next],
        );
        // Commits that cannot be counted together are counted one at a time.
        let (counted, names) = landed(&fixture, None, |arguments| {
            assert!(!asks(arguments, "--is-ancestor"), "{arguments:?}");
            asks(arguments, "--topo-order")
        });
        assert_eq!(names, ["mine"]);
        assert_eq!(
            counted.branches["feature"]
                .comparison
                .as_ref()
                .unwrap()
                .ahead,
            1
        );
        // Without counts, only Git's own answer will do.
        let uncounted = |arguments: &[String]| asks(arguments, "rev-list");
        let (local, names) = landed(&fixture, None, uncounted);
        assert_eq!(names, ["mine"]);
        assert_eq!(local.branches["mine"].comparison, None);
        let (_, none) = landed(&fixture, None, |arguments| {
            uncounted(arguments) || asks(arguments, "merge-base")
        });
        assert!(none.is_empty(), "no answer is not a yes: {none:?}");
    }

    /// Every detached checkout used to cost a `git rev-list` as well.
    #[test]
    fn detached_checkouts_are_counted_together_as_the_default_branch_moves() {
        let fixture = fixture();
        let directory = fixture.root.parent().unwrap();
        for (name, revision) in [("a", "main"), ("b", "feature"), ("c", "feature")] {
            let path = directory.join(name);
            let path = path.to_str().unwrap();
            git(
                &fixture.root,
                &["worktree", "add", "-q", "--detach", path, revision],
            );
        }
        let ahead_and_behind = |local: &Local| {
            ["a", "b", "c"].map(|name| {
                let path = directory.join(name).canonicalize().unwrap();
                let worktree = local.worktrees.iter().find(|one| one.path == path);
                let comparison = worktree.unwrap().comparison.as_ref().unwrap();
                (comparison.ahead, comparison.behind)
            })
        };
        let (first, _) = landed(&fixture, None, |_| false);
        assert_eq!(ahead_and_behind(&first), [(0, 0), (1, 0), (1, 0)]);
        let next = ["commit-tree", "main^{tree}", "-p", "main", "-m", "next"];
        let next = git(&fixture.root, &next).trim().to_owned();
        git(
            &fixture.root,
            &["update-ref", "refs/remotes/origin/main", &next],
        );
        let (moved, _) = landed(&fixture, Some(&first), |arguments| {
            assert!(!asks(arguments, "--left-right"), "{arguments:?}");
            false
        });
        assert_eq!(ahead_and_behind(&moved), [(0, 1), (1, 1), (1, 1)]);
        // One at a time is slower, and says the same.
        let (alone, _) = landed(&fixture, Some(&first), |arguments| {
            asks(arguments, "--octopus")
        });
        assert_eq!(ahead_and_behind(&alone), ahead_and_behind(&moved));
    }

    /// An agent may move a branch once its tip is read, also while Git counts,
    /// and Git looks up any ref it is given again. Counts of where the branch
    /// went must not say that the commit it left has landed, so Git is only
    /// ever asked about commits.
    #[test]
    fn a_branch_that_moves_during_the_scan_is_not_taken_for_landed() {
        let fixture = fixture();
        let left = git(&fixture.root, &["rev-parse", "mine"]).trim().to_owned();
        let counting = std::sync::atomic::AtomicUsize::new(0);
        let by_commit = |arguments: &[String]| {
            assert!(!asks(arguments, "ahead-behind:"), "{arguments:?}");
            if ["cat-file", "merge-base", "rev-list"]
                .iter()
                .any(|command| asks(arguments, command))
            {
                counting.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let named = arguments
                    .iter()
                    .flat_map(|argument| argument.split("..."))
                    .map(|revision| revision.trim_start_matches('^'))
                    .any(|revision| {
                        revision.contains("refs/")
                            || ["HEAD", "main", "origin/main", "mine", "feature"]
                                .contains(&revision)
                    });
                assert!(!named, "{arguments:?}");
                git(&fixture.root, &["update-ref", "refs/heads/mine", "main"]);
            }
            false
        };
        let (moved, none) = landed(&fixture, None, by_commit);
        assert!(counting.into_inner() > 0);
        assert!(none.is_empty(), "{none:?}");
        assert_eq!(moved.branches["mine"].oid, left);
        assert_eq!(moved.branches["mine"].comparison.as_ref().unwrap().ahead, 1);
        // The next scan finds it where it went.
        let (_, names) = landed(&fixture, Some(&moved), |_| false);
        assert_eq!(names, ["mine"]);
    }

    /// Adds this many branches, `many/0` and on, each a commit of its own
    /// ahead of `main`, and returns those commits.
    fn many(fixture: &Fixture, count: usize) -> Vec<String> {
        let main = git(&fixture.root, &["rev-parse", "main"]).trim().to_owned();
        let mut import = String::new();
        for index in 0..count {
            let message = format!("work {index}");
            import += &format!(
                "commit refs/heads/many/{index}\ncommitter A <a@example.com> {} +0000\ndata {}\n{message}\nfrom {main}\n\n",
                1_700_000_000 + index,
                message.len(),
            );
        }
        SystemProcessExecutor
            .execute(
                &CommandSpec::new("git")
                    .args(["fast-import", "--quiet"])
                    .cwd(&fixture.root)
                    .stdin(import),
                &CancellationToken::new(),
            )
            .unwrap();
        let tips = ["for-each-ref", "--format=%(objectname)", "refs/heads/many"];
        git(&fixture.root, &tips)
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// Git used to open the commit of every branch for its date each time a
    /// ref moved: 7,000 of them in one busy project.
    #[test]
    fn only_a_commit_new_to_the_board_is_opened_for_its_date() {
        let fixture = fixture();
        let made = many(&fixture, 3);
        let looking = fixture.root.with_file_name("looking");
        let path = looking.to_str().unwrap();
        for arguments in [
            &["update-ref", "refs/heads/mine", "many/0"][..],
            &["worktree", "add", "-q", "--detach", path, "many/1"],
        ] {
            git(&fixture.root, arguments);
        }
        let rev = |revision: &str| {
            git(&fixture.root, &["rev-parse", revision])
                .trim()
                .to_owned()
        };
        let asked = std::sync::Mutex::new(Vec::new());
        let note = |arguments: &[String]| {
            if asks(arguments, "for-each-ref") {
                assert!(!asks(arguments, "date:"), "{arguments:?}");
            }
            if asks(arguments, "%ct") {
                let commits = arguments.iter().skip_while(|word| *word != "--stdin");
                let commits = commits.skip(1).cloned().collect::<BTreeSet<_>>();
                asked.lock().unwrap().push(commits);
            }
            false
        };
        let opened = || std::mem::take(&mut *asked.lock().unwrap());
        // Those of `mine`, and of what is checked out at `looking`.
        let dates = |local: &Local| {
            let path = looking.canonicalize().unwrap();
            let worktree = local.worktrees.iter().find(|one| one.path == path);
            let head = worktree.unwrap().head.as_ref().unwrap();
            [
                local.branches["mine"].committed_at_unix_ms,
                head.committed_at_unix_ms,
            ]
        };
        let expected = [Some(1_700_000_000_000), Some(1_700_000_001_000)];

        let (first, _) = landed(&fixture, None, note);
        let shown = [
            rev("main"),
            rev("feature"),
            made[0].clone(),
            made[1].clone(),
        ];
        assert_eq!(opened(), [BTreeSet::from(shown)]);
        assert_eq!(dates(&first), expected);

        // A branch the board does not show moves, and one it shows goes to a
        // commit it has dated.
        for (branch, to) in [("many/2", "main"), ("mine", "many/1")] {
            let branch = format!("refs/heads/{branch}");
            git(&fixture.root, &["update-ref", &branch, to]);
        }
        let (second, _) = landed(&fixture, Some(&first), note);
        assert!(opened().is_empty());
        assert_eq!(second.branches["mine"].oid, made[1]);
        assert_eq!(dates(&second), [expected[1]; 2]);

        git(
            &fixture.linked,
            &["commit", "-q", "--allow-empty", "-m", "three"],
        );
        let (third, _) = landed(&fixture, Some(&second), note);
        assert_eq!(opened(), [BTreeSet::from([rev("feature")])]);
        assert!(third.branches["feature"].committed_at_unix_ms.is_some());
        assert_eq!(dates(&third), [expected[1]; 2]);
    }

    /// Git gives up on a read with such a commit in it. A crash can leave one,
    /// since Git does not wait for the disk when it writes a commit.
    #[test]
    fn a_damaged_commit_leaves_the_others_their_dates() {
        let fixture = fixture();
        let made = many(&fixture, 8);
        let (fan, file) = made[2].split_at(2);
        let object = fixture.root.join(".git/objects").join(fan).join(file);
        std::fs::remove_file(&object).unwrap();
        std::fs::write(&object, "").unwrap();

        let reads = Mutex::new(0);
        let service = RepositoryService::new(
            "git",
            Arc::new(Checked(|arguments: &[String]| {
                *reads.lock().unwrap() += usize::from(asks(arguments, "%ct"));
                false
            })),
        );
        let times = Census::new(&service).commit_times(
            &fixture.root,
            &made.iter().map(String::as_str).collect::<Vec<_>>(),
            &CancellationToken::new(),
        );
        let others = made.iter().enumerate().filter(|(index, _)| *index != 2);
        let others = others
            .map(|(index, oid)| (oid.clone(), 1_700_000_000_000 + 1000 * index as u64))
            .collect::<HashMap<_, _>>();
        assert_eq!(times, others);
        // All eight, then both fours, both twos of the bad four and both of
        // the bad two.
        assert_eq!(*reads.lock().unwrap(), 7);
    }

    #[test]
    fn more_commits_than_one_read_takes_are_counted_in_several() {
        let fixture = fixture();
        let count = MOST_COUNTED_TOGETHER + 1;
        many(&fixture, count);
        let hints = ForgeHints {
            branches: (0..count).map(|index| format!("many/{index}")).collect(),
            ..ForgeHints::default()
        };
        let lists = std::sync::atomic::AtomicUsize::new(0);
        let checked = Checked(|arguments: &[String]| {
            assert!(!asks(arguments, "--left-right"), "{arguments:?}");
            if asks(arguments, "--topo-order") {
                lists.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            false
        });
        let local = scan_with(
            Input {
                id: ProjectId::new(),
                repository: &fixture.root.join(".git"),
                previous: None,
                change: &git_watch::Change::default(),
                full: true,
                in_use: &BTreeSet::new(),
                hints: &hints,
                now_unix_ms: crate::chat::now_ms().unwrap(),
                cancellation: &CancellationToken::new(),
            },
            &RepositoryService::new("git", Arc::new(checked)),
        )
        .unwrap();
        assert_eq!(lists.into_inner(), 2);
        for name in &hints.branches {
            let comparison = local.branches[name].comparison.as_ref().unwrap();
            assert_eq!((comparison.ahead, comparison.behind), (1, 0), "{name}");
        }
    }

    /// One such checkout used to have every other counted alone as well, each
    /// time the default branch moved.
    #[test]
    fn a_damaged_checkout_leaves_the_others_counted_together() {
        let fixture = fixture();
        let directory = fixture.root.parent().unwrap();
        let commit = |message: &str, parent: &str| {
            let arguments = ["commit-tree", "main^{tree}", "-p", parent, "-m", message];
            git(&fixture.root, &arguments).trim().to_owned()
        };
        // Eight commits to count, with those `main` and `feature` are at.
        let good = ["a", "b", "c", "d", "e"];
        let lost = commit("lost", "main");
        for (name, head) in good
            .map(|name| (name, commit(name, "main")))
            .into_iter()
            .chain([("damaged", commit("damaged", &lost))])
        {
            let path = directory.join(name);
            let path = path.to_str().unwrap();
            git(
                &fixture.root,
                &["worktree", "add", "-q", "--detach", path, &head],
            );
        }
        let (fan, file) = lost.split_at(2);
        std::fs::remove_file(fixture.root.join(".git/objects").join(fan).join(file)).unwrap();

        let commands = Mutex::new(Vec::new());
        let (local, _) = landed(&fixture, None, |arguments| {
            commands.lock().unwrap().push(arguments.to_vec());
            false
        });
        let counts = |name: &str| {
            let path = directory.join(name).canonicalize().unwrap();
            let worktree = local.worktrees.iter().find(|one| one.path == path);
            let comparison = worktree.unwrap().comparison.as_ref()?;
            Some((comparison.ahead, comparison.behind))
        };
        for name in good {
            assert_eq!(counts(name), Some((1, 0)), "{name}");
        }
        assert_eq!(counts("damaged"), None);
        assert_eq!(local.branches["mine"].comparison.as_ref().unwrap().ahead, 1);

        let commands = commands.into_inner().unwrap();
        let ran = |words: &str| commands.iter().filter(|one| asks(one, words)).count();
        // All eight, then both fours, then both twos of the bad four. What is
        // left is the damaged one and the one beside it.
        assert_eq!(ran("--octopus"), 5);
        assert_eq!(ran("--left-right"), 2);
    }

    #[test]
    fn commits_that_never_count_together_are_split_only_so_often() {
        let fixture = fixture();
        let heads = many(&fixture, 128);
        let (together, alone) = (Mutex::new(0), Mutex::new(0));
        let service = RepositoryService::new(
            "git",
            Arc::new(Checked(|arguments: &[String]| {
                *alone.lock().unwrap() += usize::from(asks(arguments, "--left-right"));
                let shared = asks(arguments, "--octopus");
                *together.lock().unwrap() += usize::from(shared);
                shared
            })),
        );
        let counts = Census::new(&service).revisions_divergence(
            &fixture.root,
            "main",
            &heads.iter().map(String::as_str).collect::<Vec<_>>(),
            &CancellationToken::new(),
        );
        assert_eq!(counts.len(), heads.len());
        assert!(counts.values().all(|one| (one.ahead, one.behind) == (1, 0)));
        assert_eq!(*alone.lock().unwrap(), heads.len());
        // Splitting all the way would take 127.
        assert!(*together.lock().unwrap() < 64);
    }

    /// Runs Git with each command as changed by this.
    struct Limited<F>(F);

    impl<F: Fn(CommandSpec) -> CommandSpec + Send + Sync> ProcessExecutor for Limited<F> {
        fn execute(
            &self,
            command: &CommandSpec,
            cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            SystemProcessExecutor.execute(&(self.0)(command.clone()), cancellation)
        }
    }

    /// Such a read fails only once it has walked far, and would again for
    /// each half.
    #[test]
    fn a_read_that_lists_too_much_or_takes_too_long_is_not_split() {
        let fixture = fixture();
        let heads = many(&fixture, 8);
        type Limit = fn(CommandSpec) -> CommandSpec;
        // It is the read of all eight, or that of the first four once the
        // read of all eight has failed for another reason.
        let cases: [(Limit, bool, usize, usize); 4] = [
            (|command| command.output_limits(64, 1024), false, 1, 8),
            (|command| command.timeout(Duration::ZERO), false, 1, 8),
            (|command| command.output_limits(64, 1024), true, 3, 4),
            (|command| command.timeout(Duration::ZERO), true, 3, 4),
        ];
        for (limit, halves, together, alone) in cases {
            let commands = Mutex::new(Vec::<Vec<String>>::new());
            let service = RepositoryService::new(
                "git",
                Arc::new(Limited(|command: CommandSpec| {
                    let mut commands = commands.lock().unwrap();
                    let words = words(&command);
                    let listed = commands
                        .iter()
                        .filter(|one| asks(one, "--topo-order"))
                        .count();
                    let lists = asks(&words, "--topo-order");
                    commands.push(words);
                    match (lists, listed, halves) {
                        (true, 0, true) => command.arg("--no-such-option"),
                        (true, 0, false) | (true, 1, true) => limit(command),
                        _ => command,
                    }
                })),
            );
            let counts = Census::new(&service).revisions_divergence(
                &fixture.root,
                "main",
                &heads.iter().map(String::as_str).collect::<Vec<_>>(),
                &CancellationToken::new(),
            );
            assert_eq!(counts.len(), heads.len());
            assert!(counts.values().all(|one| (one.ahead, one.behind) == (1, 0)));
            let commands = commands.lock().unwrap();
            let ran = |words: &str| commands.iter().filter(|one| asks(one, words)).count();
            assert_eq!(ran("--octopus"), together);
            assert_eq!(ran("--left-right"), alone);
        }
    }

    #[test]
    fn cancelling_stops_counting_at_once() {
        let fixture = fixture();
        let heads = many(&fixture, 8);
        for last in ["--octopus", "--left-right"] {
            let cancellation = CancellationToken::new();
            let commands = Mutex::new(Vec::new());
            let service = RepositoryService::new(
                "git",
                Arc::new(Checked(|arguments: &[String]| {
                    commands.lock().unwrap().push(arguments.to_vec());
                    if asks(arguments, last) {
                        cancellation.cancel();
                    }
                    asks(arguments, "--octopus")
                })),
            );
            let counts = Census::new(&service).revisions_divergence(
                &fixture.root,
                "main",
                &heads.iter().map(String::as_str).collect::<Vec<_>>(),
                &cancellation,
            );
            assert!(counts.is_empty(), "{counts:?}");
            let commands = commands.lock().unwrap();
            assert_eq!(commands.iter().filter(|one| asks(one, last)).count(), 1);
            assert!(asks(commands.last().unwrap(), last), "{commands:?}");
        }
    }

    #[test]
    fn unchecked_out_branches_without_pull_requests_are_not_divergence_candidates() {
        let fixture = fixture();
        let head = git(
            &fixture.root,
            &[
                "commit-tree",
                "HEAD^{tree}",
                "-p",
                "HEAD",
                "-m",
                "unchecked-out",
            ],
        )
        .trim()
        .to_owned();
        git(&fixture.root, &["update-ref", "refs/heads/theirs", &head]);
        // APFS rejects non-UTF-8 ref filenames.
        #[cfg(target_os = "linux")]
        let invalid_name = {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(&fixture.root)
                .arg("update-ref")
                .arg(OsStr::from_bytes(b"refs/heads/theirs-\xff"))
                .arg(&head)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .output()
                .unwrap();
            assert!(output.status.success(), "git update-ref: {output:?}");
            branch_identity(OsStr::from_bytes(b"theirs-\xff"))
        };

        let local = run(&fixture, None, &git_watch::Change::default());
        let check_branch = |name| {
            assert!(
                local.branch_names.contains(name),
                "{name} stays in the census"
            );
            assert!(
                !local.branches.contains_key(name),
                "{name} has neither a checkout nor a pull request"
            );
        };
        check_branch("theirs");
        #[cfg(target_os = "linux")]
        check_branch(invalid_name.as_str());
        let base = local.base.as_ref().unwrap();
        assert!(!local.divergence.contains_key(&(head, base.oid.clone())));
    }

    #[test]
    fn scans_worktrees_candidate_branches_and_carry_unchanged_status_forward() {
        let fixture = fixture();
        std::fs::create_dir_all(fixture.linked.join("node_modules/pkg")).unwrap();
        std::fs::write(fixture.linked.join("node_modules/pkg/index.js"), "x").unwrap();
        std::fs::write(fixture.linked.join("new.txt"), "new").unwrap();
        let first = run(&fixture, None, &git_watch::Change::default());

        assert_eq!(first.root.as_deref(), Some(fixture.root.as_path()));
        assert_eq!(
            first.base,
            Some(Base {
                refname: "refs/remotes/origin/main".into(),
                oid: git(&fixture.root, &["rev-parse", "origin/main"])
                    .trim()
                    .into(),
            })
        );
        let linked = first
            .worktrees
            .iter()
            .find(|worktree| worktree.path == fixture.linked)
            .unwrap();
        assert!(!linked.primary);
        assert_eq!(linked.branch.as_deref(), Some("feature"));
        assert_eq!(
            linked.comparison,
            Some(Comparison {
                base: "origin/main".into(),
                ahead: 1,
                behind: 0
            })
        );
        let dirty = linked.dirty.as_ref().unwrap();
        assert_eq!(dirty.paths, 1, "ignored trees are never counted");
        assert!(dirty.newest_modified_at_unix_ms.is_some());
        assert!(linked.head.as_ref().unwrap().committed_at_unix_ms.is_some());
        assert!(first.worktrees.iter().any(|worktree| worktree.primary));

        assert_eq!(
            first
                .branches
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["feature", "main", "mine"],
            "a branch without a worktree or pull request is not a candidate"
        );
        assert_eq!(first.branches["mine"].comparison.as_ref().unwrap().ahead, 1);
        assert!(first.branch_names.contains("theirs"));
        let feature_head = first.branches["feature"].oid.clone();
        assert_eq!(
            first.ancestry.get(&(feature_head.clone(), feature_head)),
            Some(&true)
        );
        assert!(first.plan.is_some());

        // An unrelated edit re-reads only the worktree it names.
        std::fs::write(fixture.root.join("README"), "edited\n").unwrap();
        std::fs::remove_file(fixture.linked.join("new.txt")).unwrap();
        let primary = first
            .worktrees
            .iter()
            .find(|worktree| worktree.primary)
            .unwrap()
            .id;
        let change = git_watch::Change {
            worktrees: BTreeSet::from([primary]),
            ..git_watch::Change::default()
        };
        let second = run(&fixture, Some(&first), &change);
        let dirty = |local: &Local, path: &Path| {
            local
                .worktrees
                .iter()
                .find(|worktree| worktree.path == path)
                .unwrap()
                .dirty
                .clone()
                .unwrap()
                .paths
        };
        assert_eq!(dirty(&second, &fixture.root), 1);
        assert_eq!(dirty(&second, &fixture.linked), 1, "not re-read");
        // Nothing moved the worktree list or the refs, so neither is read.
        assert_eq!(second.listed_at, first.listed_at);
        assert!(Arc::ptr_eq(&second.records, &first.records));
        assert!(Arc::ptr_eq(&second.tips, &first.tips));
        // Each worktree remembers when its status was last read, by the clock
        // the board's polls are scheduled from and by the one that goes on
        // while the computer sleeps.
        let read_at = |local: &Local, path: &Path| {
            let worktree = local
                .worktrees
                .iter()
                .find(|worktree| worktree.path == path)
                .unwrap();
            (worktree.status_read_at.unwrap(), worktree.status_asked_at)
        };
        let read_again = |before: &Local, after: &Local, path: &Path| {
            let (before, after) = (read_at(before, path), read_at(after, path));
            after.0 > before.0 && after.1 > before.1
        };
        assert!(read_again(&first, &second, &fixture.root));
        assert_eq!(
            read_at(&second, &fixture.linked),
            read_at(&first, &fixture.linked),
            "carried forward with the status it dates"
        );
        // A topology change lists the worktrees again, but re-reads only one
        // that is new or whose head moved.
        let listed = run(
            &fixture,
            Some(&second),
            &git_watch::Change {
                topology: true,
                ..git_watch::Change::default()
            },
        );
        assert!(listed.listed_at > second.listed_at);
        assert_eq!(dirty(&listed, &fixture.linked), 1, "nothing moved it");
        assert_eq!(
            read_at(&listed, &fixture.linked),
            read_at(&second, &fixture.linked)
        );
        // A fresh board re-reads every worktree.
        let third = run_with(
            &fixture,
            Some(&listed),
            &git_watch::Change::default(),
            true,
            &BTreeSet::new(),
        );
        assert_eq!(dirty(&third, &fixture.linked), 0);
        assert!(read_again(&second, &third, &fixture.linked));

        // A shared ref change re-reads the worktree whose head it moved and
        // carries the others forward.
        std::fs::write(fixture.linked.join("new.txt"), "again").unwrap();
        std::fs::write(fixture.root.join("README"), "edited again\n").unwrap();
        git(&fixture.root, &["commit", "-q", "-am", "primary"]);
        std::fs::write(fixture.root.join("README"), "dirty\n").unwrap();
        let references = git_watch::Change {
            references: true,
            ..git_watch::Change::default()
        };
        let fourth = run(&fixture, Some(&third), &references);
        assert_eq!(dirty(&fourth, &fixture.root), 1, "its head moved");
        assert_eq!(dirty(&fourth, &fixture.linked), 0, "its head did not");
        assert_eq!(
            fourth.listed_at, third.listed_at,
            "refs alone move no worktree"
        );
        assert!(!Arc::ptr_eq(&fourth.tips, &third.tips));
    }

    #[test]
    fn files_are_watched_where_a_session_runs_or_work_is_recent() {
        let fixture = fixture();
        let interests = |local: &Local| {
            local
                .plan
                .as_ref()
                .unwrap()
                .worktrees
                .iter()
                .map(|worktree| (worktree.root.clone(), worktree.interest()))
                .collect::<BTreeMap<_, _>>()
        };
        let first = run(&fixture, None, &git_watch::Change::default());
        assert_eq!(
            interests(&first),
            BTreeMap::from([
                (fixture.root.clone(), git_watch::Interest::Shown),
                (fixture.linked.clone(), git_watch::Interest::Background),
            ]),
            "a worktree committed to just now is watched within the budget"
        );

        // A day later it is watched for Git's bookkeeping alone.
        let later = crate::chat::now_ms().unwrap() + 24 * 60 * 60 * 1000;
        let none = BTreeSet::new();
        let at = |previous: &Local, in_use: &BTreeSet<PathBuf>| {
            run_at(
                &fixture,
                Some(previous),
                &git_watch::Change::default(),
                false,
                in_use,
                later,
            )
        };
        let idle = at(&first, &none);
        assert_eq!(
            interests(&idle)[&fixture.linked],
            git_watch::Interest::Metadata
        );
        assert_eq!(interests(&idle)[&fixture.root], git_watch::Interest::Shown);

        // A session starting there re-plans it, with nothing else to read.
        let in_use = BTreeSet::from([fixture.linked.clone()]);
        let working = at(&idle, &in_use);
        assert_eq!(
            interests(&working)[&fixture.linked],
            git_watch::Interest::Active
        );
        assert_eq!(working.listed_at, first.listed_at);
        let again = at(&working, &in_use);
        assert!(Arc::ptr_eq(
            working.plan.as_ref().unwrap(),
            again.plan.as_ref().unwrap()
        ));

        // Once it ends, the worktree goes back to its bookkeeping alone.
        let ended = at(&again, &none);
        assert_eq!(
            interests(&ended)[&fixture.linked],
            git_watch::Interest::Metadata
        );
    }

    #[test]
    fn a_removed_worktree_leaves_the_scan_and_its_siblings_intact() {
        let fixture = fixture();
        // Keep Git listing the admin record even on versions that would
        // otherwise mark the missing marker prunable.
        git(
            &fixture.root,
            &["worktree", "lock", fixture.linked.to_str().unwrap()],
        );
        let first = run(&fixture, None, &git_watch::Change::default());
        // A sandbox placeholder at the removed marker does not keep the
        // checkout in the scan while Git's worktree list still names it.
        let marker = fixture.linked.join(".git");
        let gitfile = std::fs::read(&marker).unwrap();
        std::fs::remove_file(&marker).unwrap();
        std::fs::create_dir(&marker).unwrap();
        let second = run(
            &fixture,
            Some(&first),
            &git_watch::Change {
                topology: true,
                ..git_watch::Change::default()
            },
        );
        assert_eq!(second.worktrees.len(), 1);
        assert!(second.worktrees[0].primary);
        assert!(
            second
                .plan
                .as_ref()
                .unwrap()
                .worktrees
                .iter()
                .all(|worktree| worktree.root != fixture.linked)
        );

        std::fs::remove_dir(&marker).unwrap();
        std::fs::write(&marker, gitfile).unwrap();
        let restored = run(
            &fixture,
            Some(&second),
            &git_watch::Change {
                references: true,
                ..git_watch::Change::default()
            },
        );
        assert_eq!(restored.listed_at, second.listed_at);
        assert!(
            restored
                .worktrees
                .iter()
                .any(|worktree| worktree.path == fixture.linked)
        );
    }

    /// A first scan has what an earlier daemon wrote down to go by, and what
    /// Git's files say of the time since.
    #[test]
    fn a_first_scan_reads_only_statuses_that_moved_since_an_earlier_daemon() {
        let fixture = fixture();
        let add = |branch: &str| {
            let path = fixture.linked.with_file_name(branch);
            let checkout = path.to_str().unwrap();
            git(
                &fixture.root,
                &["worktree", "add", "-q", "-b", branch, checkout],
            );
            path
        };
        let (switched, alike) = (add("switched"), add("alike"));
        std::fs::write(alike.join("README"), "edited\n").unwrap();
        let first = || run(&fixture, None, &git_watch::Change::default());
        let earlier = first();
        let kept = earlier
            .worktrees
            .iter()
            .filter_map(|worktree| earlier.status(worktree))
            .collect::<Vec<_>>();
        if kept.is_empty() {
            // Nothing holds where the versions of a file can't be told apart.
            assert!(
                earlier
                    .status_reads
                    .values()
                    .all(|read| read.digest().is_none())
            );
            return;
        }
        assert_eq!(kept.len(), 4);

        std::fs::write(fixture.linked.join("README"), "staged\n").unwrap();
        git(&fixture.linked, &["add", "README"]);
        // Another branch at the same commit, which leaves the index alone.
        git(&fixture.root, &["branch", "same-tip", "switched"]);
        git(&switched, &["symbolic-ref", "HEAD", "refs/heads/same-tip"]);
        let made = add("made");
        let issue = crate::linear::context::link_at(&alike, "WORK-1", None).unwrap();

        let later = run(
            &fixture,
            Some(&Local::kept(kept.clone())),
            &git_watch::Change {
                rescan: true,
                ..super::super::full_change()
            },
        );
        // All but when Git was asked is as if it had been asked of each.
        let shown = |local: &Local| {
            local
                .worktrees
                .iter()
                .map(|worktree| {
                    let untimed = Worktree {
                        status_read_at: None,
                        status_asked_at: Duration::ZERO,
                        ..worktree.clone()
                    };
                    (worktree.path.clone(), format!("{untimed:?}"))
                })
                .collect::<BTreeMap<_, _>>()
        };
        assert_eq!(shown(&later), shown(&first()));
        let read_again = later
            .worktrees
            .iter()
            .filter(|worktree| {
                !kept.iter().any(|kept| {
                    kept.worktree == worktree.path
                        && Duration::from_millis(kept.asked_at_unix_ms) == worktree.status_asked_at
                })
            })
            .map(|worktree| worktree.path.as_path())
            .collect::<BTreeSet<_>>();
        assert_eq!(
            read_again,
            BTreeSet::from([&*fixture.linked, &*switched, &*made])
        );
        let alike = later
            .worktrees
            .iter()
            .find(|row| row.path == alike)
            .unwrap();
        assert_eq!(alike.dirty.as_ref().unwrap().paths, 1);
        assert_eq!(alike.link.as_ref(), Some(&issue));
    }

    #[test]
    fn a_status_from_a_time_to_come_counts_as_long_unread() {
        let status = |asked_at_unix_ms| store::Status {
            worktree: "/repo".into(),
            asked_at_unix_ms,
            evidence: 7,
            branch: None,
            head: None,
            dirty: Dirty::default(),
        };
        let hour = 60 * 60 * 1000;
        let now = u64::try_from(steady_now().as_millis()).unwrap();
        let asked_at = |at| Local::kept(vec![status(at)]).worktrees[0].status_asked_at;
        assert_eq!(asked_at(now - hour), Duration::from_millis(now - hour));
        // The clock has been set back since.
        assert_eq!(asked_at(now + hour), Duration::ZERO);
    }

    #[test]
    fn rescan_checks_metadata_only_worktrees_without_rereading_unchanged_status() {
        use std::os::unix::fs::PermissionsExt;

        fn at<'a>(local: &'a Local, path: &Path) -> &'a Worktree {
            local.worktrees.iter().find(|row| row.path == path).unwrap()
        }

        let fixture = fixture();
        let same_head = fixture.root.parent().unwrap().join("same-head");
        let link_only = fixture.root.parent().unwrap().join("link-only");
        let file_mode = fixture.root.parent().unwrap().join("file-mode");
        for (branch, path) in [
            ("same-head", &same_head),
            ("link-only", &link_only),
            ("file-mode", &file_mode),
        ] {
            git(
                &fixture.root,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    branch,
                    path.to_str().unwrap(),
                ],
            );
        }
        git(&fixture.root, &["branch", "same-tip", "same-head"]);
        git(
            &fixture.root,
            &["config", "extensions.worktreeConfig", "true"],
        );
        git(
            &file_mode,
            &["config", "--worktree", "core.fileMode", "false"],
        );
        std::fs::set_permissions(
            file_mode.join("README"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let now = crate::chat::now_ms().unwrap() + crate::work::ACTIVE_WINDOW_MS + 1;
        let scan = |previous: Option<&Local>, change: &git_watch::Change| {
            run_at(&fixture, previous, change, false, &BTreeSet::new(), now)
        };
        let first = scan(None, &git_watch::Change::default());
        let can_reuse_link_only_status = first
            .status_reads
            .get(&at(&first, &link_only).id)
            .is_some_and(|read| !read.metadata_changed(&link_only));
        assert_eq!(at(&first, &file_mode).dirty.as_ref().unwrap().paths, 0);
        assert!(
            first
                .plan
                .as_ref()
                .unwrap()
                .worktrees
                .iter()
                .filter(|row| row.root != fixture.root)
                .all(|row| row.interest() == git_watch::Interest::Metadata)
        );

        std::fs::write(fixture.linked.join("README"), "staged\n").unwrap();
        git(&fixture.linked, &["add", "README"]);
        // Switch between two branches at the same commit without a checkout
        // rewriting the index, so the worktree listing must detect the move.
        git(&same_head, &["symbolic-ref", "HEAD", "refs/heads/same-tip"]);
        let issue = crate::linear::context::link_at(&link_only, "WORK-1", None).unwrap();
        // A lost config.worktree event can change status without touching the
        // index, HEAD, or an actual worktree file.
        git(
            &file_mode,
            &["config", "--worktree", "core.fileMode", "true"],
        );

        let recovered = scan(
            Some(&first),
            &git_watch::Change {
                rescan: true,
                topology: true,
                membership: true,
                references: true,
                worktrees: BTreeSet::from([at(&first, &fixture.root).id]),
                ..git_watch::Change::default()
            },
        );
        assert_eq!(
            at(&recovered, &fixture.linked)
                .dirty
                .as_ref()
                .unwrap()
                .paths,
            1
        );
        assert!(
            at(&recovered, &fixture.linked).status_read_at
                > at(&first, &fixture.linked).status_read_at
        );
        assert_eq!(
            at(&recovered, &same_head).branch.as_deref(),
            Some("same-tip")
        );
        assert!(at(&recovered, &same_head).status_read_at > at(&first, &same_head).status_read_at);
        assert_eq!(at(&recovered, &file_mode).dirty.as_ref().unwrap().paths, 1);
        assert!(at(&recovered, &file_mode).status_read_at > at(&first, &file_mode).status_read_at);
        assert_eq!(at(&recovered, &link_only).link.as_ref(), Some(&issue));
        // Filesystems that cannot attest to metadata rewrites re-read status
        // conservatively on a rescan, even for a link-only change.
        let link_status = at(&recovered, &link_only).status_read_at;
        let original_link_status = at(&first, &link_only).status_read_at;
        if can_reuse_link_only_status {
            assert_eq!(link_status, original_link_status);
        } else {
            assert!(link_status > original_link_status);
        }
    }

    #[test]
    fn polling_discovers_new_worktrees_in_the_watch_plan_without_topology_events() {
        let fixture = fixture();
        let first = run(&fixture, None, &git_watch::Change::default());
        let added = fixture.root.parent().unwrap().join("added");
        git(
            &fixture.root,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "added",
                added.to_str().unwrap(),
            ],
        );
        // A project whose bookkeeping the watcher cannot see polls its
        // worktree list, which names a worktree no event announced.
        let poll = git_watch::Change {
            worktrees: first.worktrees.iter().map(|worktree| worktree.id).collect(),
            topology: true,
            ..git_watch::Change::default()
        };
        let second = run(&fixture, Some(&first), &poll);
        let added = added.canonicalize().unwrap();
        assert!(
            second
                .worktrees
                .iter()
                .any(|worktree| worktree.path == added)
        );
        let plan = second.plan.as_ref().unwrap();
        assert!(plan.worktrees.iter().any(|worktree| worktree.root == added));
        assert!(!Arc::ptr_eq(first.plan.as_ref().unwrap(), plan));

        // Ordinary scans must not change the plan once all discovered
        // checkouts belong to it, so the monitor is not reconfigured.
        let third = run(&fixture, Some(&second), &poll);
        assert_eq!(plan, third.plan.as_ref().unwrap());
    }

    #[test]
    fn polling_replaces_a_moved_checkout_root_in_the_watch_plan() {
        let fixture = fixture();
        let first = run(&fixture, None, &git_watch::Change::default());
        let moved = fixture.root.parent().unwrap().join("moved");
        git(
            &fixture.root,
            &[
                "worktree",
                "move",
                fixture.linked.to_str().unwrap(),
                moved.to_str().unwrap(),
            ],
        );
        let second = run(
            &fixture,
            Some(&first),
            &git_watch::Change {
                topology: true,
                ..git_watch::Change::default()
            },
        );
        let plan = second.plan.as_ref().unwrap();
        let moved = moved.canonicalize().unwrap();
        assert!(plan.worktrees.iter().any(|worktree| worktree.root == moved));
        assert!(
            !plan
                .worktrees
                .iter()
                .any(|worktree| worktree.root == fixture.linked)
        );
        assert_eq!(plan.worktrees.len(), second.worktrees.len());
    }

    #[test]
    fn worktree_still_listed_by_git_keeps_a_watch_for_its_return() {
        use super::super::watch_recovery_tests::WatchFixture;
        use notify::{
            EventKind,
            event::{CreateKind, ModifyKind, RenameMode},
        };

        let fixture = fixture();
        let first = run(&fixture, None, &git_watch::Change::default());
        let topic = fixture.linked.clone();
        let away = topic.with_file_name("temporarily-away");
        std::fs::rename(&topic, &away).unwrap();
        let absent = run(
            &fixture,
            Some(&first),
            &git_watch::Change {
                topology: true,
                ..Default::default()
            },
        );
        assert!(absent.records.iter().any(|record| record.path == topic));
        assert!(!absent.worktrees.iter().any(|row| row.path == topic));

        let (wake, changed) = std::sync::mpsc::sync_channel(1);
        let watcher = WatchFixture::default();
        let monitor = watcher.start(move || {
            let _ = wake.try_send(());
        });
        let plan = absent.plan.as_ref().unwrap();
        let next = |phase| {
            changed
                .recv_timeout(Duration::from_secs(5))
                .unwrap_or_else(|error| panic!("watch did not report {phase}: {error}"));
            monitor
                .drain()
                .remove(&plan.id)
                .unwrap_or_else(|| panic!("watch did not report {phase} for the project"))
        };
        monitor.configure(vec![plan.clone()]);
        let registration = next("recovery anchor registration");
        assert_eq!(registration.coverage, Some(true), "{registration:?}");
        std::fs::create_dir(&topic).unwrap();
        watcher.emit(EventKind::Create(CreateKind::Folder), topic.clone());
        let change = next("the checkout directory returning");
        assert!(change.topology && change.membership);
        let empty = run(&fixture, Some(&absent), &change);
        assert!(!empty.worktrees.iter().any(|row| row.path == topic));
        let empty_plan = empty.plan.as_ref().unwrap();
        assert_ne!(
            plan, empty_plan,
            "an empty checkout can now watch for its marker"
        );

        monitor.configure(vec![empty_plan.clone()]);
        let registration = next("checkout directory registration");
        assert_eq!(registration.coverage, Some(true), "{registration:?}");
        let marker = topic.join(".git");
        std::fs::rename(away.join(".git"), &marker).unwrap();
        watcher.emit(EventKind::Modify(ModifyKind::Name(RenameMode::To)), marker);
        let change = next("the checkout marker returning");
        assert!(change.topology && change.membership);
        let restored = run(&fixture, Some(&empty), &change);
        assert!(restored.worktrees.iter().any(|row| row.path == topic));
    }

    #[test]
    fn polling_retries_a_discovered_checkout_after_its_plan_read_failed() {
        let fixture = fixture();
        let first = run(&fixture, None, &git_watch::Change::default());
        let added = fixture.root.parent().unwrap().join("added");
        git(
            &fixture.root,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "added",
                added.to_str().unwrap(),
            ],
        );
        // The administrative worktree list still names this checkout, but
        // its temporarily invalid marker prevents reading its watch plan.
        let marker = added.join(".git");
        let original = std::fs::read(&marker).unwrap();
        std::fs::write(&marker, "gitdir: /nonexistent/cagents-work-scan\n").unwrap();
        let failed = run(
            &fixture,
            Some(&first),
            &git_watch::Change {
                topology: true,
                ..git_watch::Change::default()
            },
        );
        assert!(failed.plan_error.is_some());
        assert!(Arc::ptr_eq(
            first.plan.as_ref().unwrap(),
            failed.plan.as_ref().unwrap()
        ));
        assert!(
            failed
                .worktrees
                .iter()
                .any(|worktree| worktree.path == added)
        );

        // A later scan no longer has a new record relative to Local. Its
        // retained plan must remain the authority for detecting the mismatch.
        std::fs::write(&marker, original).unwrap();
        let recovered = run(&fixture, Some(&failed), &git_watch::Change::default());
        assert!(recovered.plan_error.is_none());
        assert!(
            recovered
                .plan
                .as_ref()
                .unwrap()
                .worktrees
                .iter()
                .any(|worktree| worktree.root == added)
        );
    }

    #[test]
    fn polling_retries_failed_plan_when_checkout_membership_is_unchanged() {
        let fixture = fixture();
        // A session in the linked worktree has its tracked files watched.
        let in_use = BTreeSet::from([fixture.linked.clone()]);
        let run = |previous: Option<&Local>, change: &git_watch::Change| {
            run_with(&fixture, previous, change, false, &in_use)
        };
        let first = run(None, &git_watch::Change::default());
        let added = fixture.linked.join("new-directory/added.rs");
        std::fs::create_dir_all(added.parent().unwrap()).unwrap();
        std::fs::write(&added, "new tracked file\n").unwrap();
        git(&fixture.linked, &["add", "new-directory/added.rs"]);
        let marker = fixture.linked.join(".git");
        let original = std::fs::read(&marker).unwrap();
        std::fs::write(&marker, "gitdir: /nonexistent/cagents-work-scan\n").unwrap();
        let failed = run(
            Some(&first),
            &git_watch::Change {
                membership: true,
                worktrees: first.worktrees.iter().map(|worktree| worktree.id).collect(),
                ..Default::default()
            },
        );
        assert!(failed.plan_error.is_some());
        assert!(Arc::ptr_eq(
            first.plan.as_ref().unwrap(),
            failed.plan.as_ref().unwrap()
        ));
        assert_eq!(
            failed
                .worktrees
                .iter()
                .map(|worktree| (&worktree.id, &worktree.path))
                .collect::<Vec<_>>(),
            first
                .worktrees
                .iter()
                .map(|worktree| (&worktree.id, &worktree.path))
                .collect::<Vec<_>>()
        );
        std::fs::write(&marker, original).unwrap();
        // Shared refs can wake the next scan without checkout IDs. The lost
        // membership edge still needs a fresh census before its error clears.
        let recovered = run(
            Some(&failed),
            &git_watch::Change {
                references: true,
                ..Default::default()
            },
        );
        assert!(recovered.plan_error.is_none());
        let plan = recovered.plan.as_ref().unwrap();
        assert!(!Arc::ptr_eq(first.plan.as_ref().unwrap(), plan));
        assert_ne!(first.plan.as_ref().unwrap().worktrees, plan.worktrees);
        let cancellation = CancellationToken::new();
        let repository = fixture.root.join(".git");
        let records = RepositoryService::system("git")
            .list_worktrees(&repository, &cancellation)
            .unwrap();
        let interest = |id| {
            plan.worktrees
                .iter()
                .find(|worktree| worktree.id == id)
                .unwrap()
                .interest()
        };
        let fresh = git_watch::Project::read_changed_with_interest(
            plan.id,
            repository,
            &records,
            &cancellation,
            None,
            &BTreeSet::new(),
            &interest,
        )
        .unwrap();
        assert_eq!(plan.worktrees, fresh.worktrees);
        let unchanged = run(Some(&recovered), &git_watch::Change::default());
        assert!(unchanged.plan_error.is_none());
        assert!(
            Arc::ptr_eq(plan, unchanged.plan.as_ref().unwrap()),
            "successful recovery restores ordinary reuse"
        );
    }

    #[test]
    fn persistent_plan_failure_retries_only_the_checkouts_it_could_not_read() {
        let fixture = fixture();
        let first = run(&fixture, None, &git_watch::Change::default());
        let linked = first
            .worktrees
            .iter()
            .find(|worktree| worktree.path == fixture.linked)
            .unwrap()
            .id;
        let marker = fixture.linked.join(".git");
        let original = std::fs::read(&marker).unwrap();
        std::fs::write(&marker, "gitdir: /nonexistent/cagents-work-scan\n").unwrap();
        let only_linked = git_watch::Change {
            membership: true,
            worktrees: BTreeSet::from([linked]),
            ..Default::default()
        };
        let failed = run(&fixture, Some(&first), &only_linked);
        assert!(failed.plan_error.is_some());
        assert_eq!(failed.plan_retry, BTreeSet::from([linked]));
        // Nothing was read, and still it isn't asked for again at once.
        let status = |local: &Local| {
            let mut worktrees = local.worktrees.iter();
            let worktree = worktrees.find(|worktree| worktree.id == linked).unwrap();
            (worktree.status_read_at.is_some(), worktree.status_asked_at)
        };
        assert!(status(&first).0 && !status(&failed).0);
        assert!(status(&failed).1 > status(&first).1);

        // While the checkout stays unreadable, unrelated scans retry it alone
        // rather than rebuilding every retained census each time.
        let still = run(&fixture, Some(&failed), &git_watch::Change::default());
        assert!(still.plan_error.is_some());
        assert_eq!(still.plan_retry, BTreeSet::from([linked]));

        std::fs::write(&marker, original).unwrap();
        let recovered = run(&fixture, Some(&still), &git_watch::Change::default());
        assert!(recovered.plan_error.is_none());
        assert!(recovered.plan_retry.is_empty());
    }
}
