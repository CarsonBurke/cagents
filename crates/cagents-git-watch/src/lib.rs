//! Bounded filesystem invalidation for Git state. The watcher never runs Git or
//! GitHub; its coalesced edges ask the owner's cancellable reader to do so. The
//! window's sidebar and the daemon's Work board each own one.
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    ffi::OsStr,
    io,
    ops::Bound::{Included, Unbounded},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use notify::{
    Event, EventKind, PathOp, RecommendedWatcher, RecursiveMode, WatchPathConfig, Watcher,
    event::{ModifyKind, RemoveKind},
};

use cagents::{
    fs_watch::filesystem::Filesystem,
    model::{ProjectId, WorktreeId},
    process::ProcessExecutor,
    project_location::{GitDirectories, git_directories},
    repository::{CancellationToken, RepositoryService, WorktreeRecord},
};

mod census;
mod configuration;
mod index;
mod link_probe;

use census::{
    Census, Directories, FileIdentity, LinkedAdministration, Tracked,
    WORKTREE_METADATA_DIRECTORIES, WorktreeMetadata, directory_identity,
};
pub use census::{Interest, StatusRead, Worktree, checkout_removed};
use configuration::{Bearing, Moved, Settings};
#[cfg(test)]
use link_probe::{
    FIRST_LINK_CHECK, LINK_PROBE_TIMEOUT, LinkProbe, LinkProbeUnavailable, MAX_LINK_CHECK_INTERVAL,
    MAX_LINK_PROBES,
};
use link_probe::{LinkChecks, LinkProbeRegistry};

const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

cagents::test_binary_setup!();

const DEFAULT_DIRECTORY_BUDGET: usize = 8192;
#[cfg(any(target_os = "linux", test))]
const MAX_DIRECTORY_BUDGET: usize = 32_768;
const MAX_LINKED_ADMIN_ENTRIES: usize = 8192;
/// How long metadata that evicting every content watch could not admit waits
/// before evicting for it again. Capacity can return in another process
/// meanwhile, but every eviction rewatches and rescans all content.
const EVICTION_RETRY: Duration = Duration::from_secs(10 * 60);
/// How often a watched worktree that is not [`Interest::Inspected`] reports
/// paths the index does not track (such as an ignored log written beside
/// tracked files). Only `git status` tells untracked and ignored files apart,
/// so pacing inside the monitor keeps noisy writes from running Git or waking
/// the owner on every write.
pub const UNTRACKED_PACE: Duration = Duration::from_secs(15);

#[cfg(target_os = "linux")]
fn directory_budget() -> usize {
    watch_budget(
        std::fs::read_to_string("/proc/sys/fs/inotify/max_user_watches")
            .ok()
            .and_then(|limit| limit.trim().parse().ok()),
    )
}

/// FSEvents harms a process that watches more directories than about a tenth
/// of its open-descriptor limit, so notify refuses more than a twelfth, over
/// all of the process's watchers. A quarter of that is left for the others.
#[cfg(not(target_os = "linux"))]
fn directory_budget() -> usize {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a live rlimit for the call to fill in.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return DEFAULT_DIRECTORY_BUDGET;
    }
    usize::try_from(limit.rlim_cur / 16)
        .unwrap_or(usize::MAX)
        .min(DEFAULT_DIRECTORY_BUDGET)
}

#[cfg(any(target_os = "linux", test))]
fn watch_budget(user_limit: Option<usize>) -> usize {
    // The daemon and window have separate monitors, and the quota is shared
    // with the user's other processes. Cap the planning work even on hosts
    // with much higher kernel limits.
    user_limit.map_or(DEFAULT_DIRECTORY_BUDGET, |limit| {
        (limit / 4).min(MAX_DIRECTORY_BUDGET)
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub id: ProjectId,
    pub common_dir: PathBuf,
    pub worktrees: Vec<Worktree>,
    /// Git still lists these checkouts. Keep detecting their return while
    /// the owner leaves them out of status reads and displayed rows.
    unavailable_checkouts: BTreeMap<PathBuf, Option<(u64, u64)>>,
    administration: Option<LinkedAdministration>,
    /// An owner that discarded its status asks for a new baseline even when
    /// removal and re-addition of its watch plan coalesce.
    baseline_generation: u64,
    /// Why the shared metadata itself may change without an event. A reason
    /// confined to one worktree's files is that worktree's own.
    polling: Option<String>,
}

/// Result of refreshing a [`Project`] watch plan while carrying forward any
/// worktree IDs from an earlier failed attempt so a subsequent retry refreshes
/// them without discarding unaffected censuses.
pub struct PlanRefresh {
    pub plan: Option<Project>,
    pub error: Option<String>,
    pub retry: BTreeSet<WorktreeId>,
}

impl Project {
    /// Identifies the owner's status baseline independently of its watch paths.
    pub fn set_baseline_generation(&mut self, generation: u64) {
        self.baseline_generation = generation;
    }

    pub fn with_unavailable_checkouts(mut self, paths: BTreeSet<PathBuf>) -> Self {
        // A directory can return before its Git marker. That changes which
        // watch can see the marker arrive, even while the row stays hidden.
        self.unavailable_checkouts = paths
            .into_iter()
            .map(|path| {
                let identity = directory_identity(&path).ok().flatten();
                (path, identity)
            })
            .collect();
        self
    }

    /// The watch plan for `records`, re-reading only what may have moved: a
    /// worktree `changed` names, or one `previous` does not hold at the same
    /// root. A re-read runs Git only for an index that was rewritten since
    /// `previous` read it, so polling every worktree costs no Git process
    /// where nothing changed. Every worktree's files are watched while the
    /// budget lasts.
    pub fn read_changed(
        id: ProjectId,
        common_dir: PathBuf,
        records: &[WorktreeRecord],
        cancellation: &CancellationToken,
        previous: Option<&Self>,
        changed: &BTreeSet<WorktreeId>,
    ) -> Result<Self, String> {
        Self::read_changed_with_interest(
            id,
            common_dir,
            records,
            cancellation,
            previous,
            changed,
            &|_| Interest::default(),
        )
    }

    /// [`read_changed`](Self::read_changed), with each worktree's files
    /// watched as `interest` says. A worktree of [`Interest::Metadata`] has
    /// no census, so its index is never read to plan it.
    pub fn read_changed_with_interest(
        id: ProjectId,
        common_dir: PathBuf,
        records: &[WorktreeRecord],
        cancellation: &CancellationToken,
        previous: Option<&Self>,
        changed: &BTreeSet<WorktreeId>,
        interest: &dyn Fn(WorktreeId) -> Interest,
    ) -> Result<Self, String> {
        Self::read_changed_with(
            &RepositoryService::system("git"),
            &Filesystem::of,
            id,
            common_dir,
            records,
            cancellation,
            previous,
            changed,
            interest,
        )
    }

    /// Refreshes a watch plan while preserving `prior_retry` worktree IDs if
    /// planning fails, so a retry refreshes every checkout that changed during
    /// the outage without discarding unaffected censuses.
    #[allow(clippy::too_many_arguments)]
    pub fn refresh_plan(
        id: ProjectId,
        common_dir: PathBuf,
        records: &[WorktreeRecord],
        unavailable: BTreeSet<PathBuf>,
        cancellation: &CancellationToken,
        previous: Option<&Self>,
        prior_retry: &BTreeSet<WorktreeId>,
        changed: impl IntoIterator<Item = WorktreeId>,
        interest: &dyn Fn(WorktreeId) -> Interest,
    ) -> PlanRefresh {
        let merged = prior_retry
            .iter()
            .copied()
            .chain(changed)
            .collect::<BTreeSet<_>>();
        match Self::read_changed_with_interest(
            id,
            common_dir,
            records,
            cancellation,
            previous,
            &merged,
            interest,
        ) {
            Ok(plan) => PlanRefresh {
                plan: Some(plan.with_unavailable_checkouts(unavailable)),
                error: None,
                retry: BTreeSet::new(),
            },
            Err(error) => PlanRefresh {
                plan: None,
                error: Some(error),
                retry: merged,
            },
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn read_changed_with<E: ProcessExecutor>(
        git: &RepositoryService<E>,
        filesystem: &dyn Fn(&Path) -> std::io::Result<Filesystem>,
        id: ProjectId,
        common_dir: PathBuf,
        records: &[WorktreeRecord],
        cancellation: &CancellationToken,
        previous: Option<&Self>,
        changed: &BTreeSet<WorktreeId>,
        interest: &dyn Fn(WorktreeId) -> Interest,
    ) -> Result<Self, String> {
        let common_fs = filesystem(&common_dir).map_err(|error| error.to_string())?;
        let polling = common_fs.omits_events().then(|| REMOTE_EVENTS.to_owned());
        let common_reports_rewrites = common_fs.reports_rewrites();
        let retained = previous
            .into_iter()
            .flat_map(|previous| &previous.worktrees)
            .map(|worktree| (worktree.id, worktree))
            .collect::<HashMap<_, _>>();
        // Looked up by what is in them, and so gathered only once an index is
        // actually read.
        let mut directories: Option<Directories> = None;
        let mut worktrees = Vec::new();
        for record in records.iter().filter(|record| !record.bare) {
            let interest = interest(record.id);
            let old = retained
                .get(&record.id)
                .copied()
                .filter(|old| old.root == record.path);
            if let Some(old) = old
                && !changed.contains(&record.id)
                && old.interest.watches_files() == interest.watches_files()
            {
                worktrees.push(Worktree {
                    interest,
                    ..old.clone()
                });
                continue;
            }
            // The marker names both directories; Git answers only for a
            // checkout whose marker cannot be read the way Git reads it.
            let GitDirectories {
                private: git_dir,
                common: actual_common,
            } = match git_directories(&record.path) {
                Some(directories) => directories,
                None => GitDirectories {
                    common: git
                        .common_dir(&record.path, cancellation)
                        .map_err(|error| error.to_string())?,
                    private: git
                        .git_dir(&record.path, cancellation)
                        .map_err(|error| error.to_string())?,
                },
            };
            if actual_common != common_dir {
                return Err(format!(
                    "{} now belongs to another repository",
                    record.path.display()
                ));
            }
            let metadata = WorktreeMetadata::read(&git_dir).map_err(|error| error.to_string())?;
            if !interest.watches_files() {
                worktrees.push(Worktree {
                    id: record.id,
                    root: record.path.clone(),
                    git_dir,
                    metadata,
                    interest,
                    census: Census::default(),
                    index: None,
                    polling: None,
                });
                continue;
            }
            let remote = filesystem(&record.path)
                .map_err(|error| error.to_string())?
                .omits_events();
            let index_path = git_dir.join("index");
            let index = if filesystem(&git_dir)
                .map_err(|error| error.to_string())?
                .reports_rewrites()
            {
                FileIdentity::of(&index_path)
            } else {
                None
            };
            let unchanged_index = old.filter(|old| {
                old.git_dir == git_dir
                    && old.interest.watches_files()
                    && index.is_some()
                    && old.index == index
            });
            let census = if let Some(old) = unchanged_index {
                old.census.clone()
            } else {
                let prior = old
                    .filter(|old| old.git_dir == git_dir && old.interest.watches_files())
                    .map(|old| &old.census);
                match index.and_then(|identity| {
                    index::read_census(
                        &index_path,
                        identity,
                        index::oid_bytes(record.head_oid.as_deref(), &common_dir)?,
                        prior,
                        &mut directories,
                        || Directories::of(retained.values().map(|worktree| &worktree.census)),
                    )
                }) {
                    Some(index::IndexCensus::Unchanged) => prior
                        .expect("unchanged index census requires a prior census")
                        .clone(),
                    Some(index::IndexCensus::Built(census)) => census,
                    None => {
                        let paths = git
                            .index_paths(&record.path, cancellation)
                            .map_err(|error| error.to_string())?;
                        Census::new(
                            paths.paths.iter().map(|path| path.as_os_str().as_bytes()),
                            paths.gitlinks,
                            directories.get_or_insert_with(|| {
                                Directories::of(retained.values().map(|worktree| &worktree.census))
                            }),
                        )
                    }
                }
            };
            let worktree_polling = if census.submodules {
                Some("submodule contents require a periodic local Git check".into())
            } else {
                remote.then(|| REMOTE_EVENTS.to_owned())
            };
            worktrees.push(Worktree {
                id: record.id,
                root: record.path.clone(),
                git_dir,
                metadata,
                interest,
                census,
                index,
                polling: worktree_polling,
            });
        }
        let administration = LinkedAdministration::read_or_reuse(
            &common_dir,
            &worktrees,
            previous.map(|project| project.worktrees.as_slice()),
            previous.and_then(|project| project.administration.as_ref()),
            common_reports_rewrites,
        )
        .map_err(|error| error.to_string())?;
        Ok(Self {
            id,
            common_dir,
            worktrees,
            unavailable_checkouts: BTreeMap::new(),
            administration,
            baseline_generation: previous.map_or(0, |project| project.baseline_generation),
            polling,
        })
    }

    /// Git's own bookkeeping: the directories whose entries change when a
    /// worktree is added, removed, locked, or moved to another commit. A
    /// handful per worktree, so they are registered ahead of any content.
    fn metadata_paths(&self) -> BTreeMap<PathBuf, RecursiveMode> {
        let mut paths = BTreeMap::from([(self.common_dir.clone(), RecursiveMode::NonRecursive)]);
        paths.extend(
            self.recovery_anchors()
                .chain(self.unavailable_checkouts.keys().map(PathBuf::as_path))
                .map(|path| (path.to_owned(), RecursiveMode::NonRecursive)),
        );
        paths.insert(self.common_dir.join("refs"), RecursiveMode::Recursive);
        paths.insert(
            self.common_dir.join("worktrees"),
            RecursiveMode::NonRecursive,
        );
        if let Some(administration) = &self.administration {
            for path in administration.pending.keys() {
                paths.insert(path.clone(), RecursiveMode::NonRecursive);
            }
        }
        // A reftable repository keeps its refs here instead.
        let reftable = self.common_dir.join("reftable");
        if reftable.is_dir() {
            paths.insert(reftable, RecursiveMode::NonRecursive);
        }
        for worktree in &self.worktrees {
            // A linked checkout's .git file can move while its directory
            // and private Git files stay put, including in idle checkouts.
            paths
                .entry(worktree.root.clone())
                .or_insert(RecursiveMode::NonRecursive);
            paths.insert(worktree.git_dir.clone(), RecursiveMode::NonRecursive);
            for &name in worktree.metadata.directories.keys() {
                let mode = if name == "reftable" {
                    RecursiveMode::NonRecursive
                } else {
                    RecursiveMode::Recursive
                };
                paths.insert(worktree.git_dir.join(name), mode);
            }
        }
        paths
    }

    fn recovery_anchors(&self) -> impl Iterator<Item = &Path> {
        self.common_dir
            .parent()
            .into_iter()
            .chain(self.worktrees.iter().filter_map(|tree| tree.root.parent()))
            .chain(
                self.unavailable_checkouts
                    .keys()
                    .filter_map(|root| root.parent()),
            )
    }

    fn catch_up_administrative_watches(
        &self,
        before: Option<&Self>,
        registered: &BTreeMap<PathBuf, RegisteredPath>,
        change: &mut Change,
    ) {
        let acquired = |path: &Path| registered.get(path).is_some_and(|watch| watch.acquired);
        let mut discovery = acquired(&self.common_dir.join("worktrees"))
            || self.administration.as_ref().is_some_and(|administration| {
                administration.pending.iter().any(|(path, identity)| {
                    // Compare pending identities only across two plans.
                    acquired(path)
                        || before.is_some_and(|previous| {
                            previous
                                .administration
                                .as_ref()
                                .and_then(|admin| admin.pending.get(path))
                                != Some(identity)
                        })
                })
            });
        for worktree in &self.worktrees {
            if worktree.git_dir != self.common_dir
                && (acquired(&worktree.git_dir) || acquired(&worktree.root))
            {
                change.worktrees.insert(worktree.id);
                discovery = true;
            }
        }
        // Completion files or operation directories may have appeared after
        // the scan and before their administrative directory was watched.
        change.topology |= discovery;
        change.membership |= discovery;
    }

    /// Checkouts whose files are covered by installed content watches (leaving
    /// out worktrees in `unwatched`, such as those beyond the watch budget).
    /// Limiting the search to newly acquired watches identifies which
    /// checkouts need a catch-up read after an ordinary plan change.
    fn watched_files(
        &self,
        registered: &BTreeMap<PathBuf, RegisteredPath>,
        unwatched: &BTreeSet<WorktreeId>,
        only_acquired: bool,
    ) -> BTreeSet<WorktreeId> {
        self.worktrees
            .iter()
            .filter(|worktree| {
                worktree.interest.watches_files()
                    && !unwatched.contains(&worktree.id)
                    && (registered
                        .range(worktree.root.clone()..)
                        .take_while(|(path, _)| path.starts_with(&worktree.root))
                        .any(|(path, watch)| {
                            (!only_acquired || watch.acquired)
                                && worktree.tracks(path) == Some(Tracked::Directory)
                        })
                        || worktree.tracks(&worktree.root) == Some(Tracked::Directory)
                            && worktree.root.ancestors().skip(1).any(|ancestor| {
                                registered.get(ancestor).is_some_and(|watch| {
                                    (!only_acquired || watch.acquired)
                                        && watch.mode == RecursiveMode::Recursive
                                })
                            }))
            })
            .map(|worktree| worktree.id)
            .collect()
    }

    /// Which watched worktrees of this project could have missed events
    /// because the watch at `watch` was retired:
    ///
    /// - A content watch inside a worktree (`worktree.tracks(watch) == Some(Tracked::Directory)`)
    ///   affects only that worktree, never siblings or an enclosing checkout
    ///   whose census does not track it (such as `.worktrees/<name>`).
    /// - A watch at or above a worktree's root (`worktree.root.starts_with(watch)`)
    ///   affects the watched worktrees beneath it (such as a renamed parent
    ///   directory or a retired enclosing recursive root).
    /// - A worktree's private metadata watch (such as `git_dir/rebase-merge`
    ///   or `common_dir/worktrees/<name>`) affects only that worktree, never
    ///   siblings or shared metadata paths (`refs`, `reftable`, `worktrees`).
    fn worktrees_affected_by_watch(
        &self,
        watch: &Path,
        watched: &BTreeSet<WorktreeId>,
    ) -> BTreeSet<WorktreeId> {
        let mut affected = BTreeSet::new();
        for worktree in &self.worktrees {
            if !watched.contains(&worktree.id) {
                continue;
            }
            if worktree.tracks(watch) == Some(Tracked::Directory)
                || worktree.root.starts_with(watch)
            {
                affected.insert(worktree.id);
            }
        }
        let shared_metadata = watch
            .strip_prefix(&self.common_dir)
            .ok()
            .is_some_and(|rel| {
                rel.starts_with("refs")
                    || rel.starts_with("reftable")
                    || rel == Path::new("worktrees")
            });
        if !shared_metadata
            && let Some(owner) = self
                .worktrees
                .iter()
                .filter(|worktree| watch.starts_with(&worktree.git_dir))
                .max_by_key(|worktree| worktree.git_dir.components().count())
                .map(|worktree| worktree.id)
            && watched.contains(&owner)
        {
            affected.insert(owner);
        }
        affected
    }

    /// What `event` changed. `moved` compares the shared configuration with
    /// what it last held; it is asked only about an event that touched it.
    fn changed_by(&self, event: &Event, mut moved: impl FnMut() -> Moved) -> Option<Change> {
        if matches!(event.kind, EventKind::Access(_)) {
            return None;
        }
        let mut change = Change::default();
        for path in &event.paths {
            if self.unavailable_checkouts.contains_key(path)
                || path.file_name() == Some(OsStr::new(".git"))
                    && path
                        .parent()
                        .is_some_and(|parent| self.unavailable_checkouts.contains_key(parent))
            {
                change.topology = true;
                change.membership = true;
            }
            if path == &self.common_dir {
                change.topology = true;
                change.membership = true;
            }
            if self.administration.as_ref().is_some_and(|admin| {
                !admin.pending.is_empty()
                    && (admin.pending.contains_key(path)
                        || path
                            .parent()
                            .is_some_and(|parent| admin.pending.contains_key(parent))
                            && matches!(
                                path.file_name().and_then(OsStr::to_str),
                                Some("gitdir" | "HEAD" | "commondir" | "locked")
                            ))
            }) {
                change.topology = true;
                change.membership = true;
            }
            // A checkout kept inside the repository's own directory, as in
            // `repo.git/main`, holds a person's files, not Git's.
            let common = path.strip_prefix(&self.common_dir).ok().filter(|_| {
                !self.worktrees.iter().any(|worktree| {
                    worktree.root != self.common_dir
                        && worktree.root.starts_with(&self.common_dir)
                        && path.starts_with(&worktree.root)
                })
            });
            if common.is_some_and(common_metadata_noise) {
                continue;
            }
            if common.is_some_and(|relative| {
                relative == Path::new("config")
                    || relative == Path::new("packed-refs")
                    || relative.starts_with("refs")
                    || relative.starts_with("reftable")
            }) {
                change.references = true;
                if common == Some(Path::new("config")) {
                    match moved() {
                        // Shared settings such as core.fileMode can change
                        // status in every checkout without touching its HEAD
                        // or index.
                        Moved::Shared => {
                            change.configuration = true;
                            change
                                .worktrees
                                .extend(self.worktrees.iter().map(|tree| tree.id));
                        }
                        // Every branch created or pushed with an upstream
                        // rewrites the file, but its settings say only what
                        // that branch is compared with.
                        Moved::Branches(branches) if !branches.is_empty() => {
                            change.worktrees.extend(
                                self.worktrees
                                    .iter()
                                    .filter(|tree| {
                                        configuration::checked_out(&tree.git_dir, &self.common_dir)
                                            .is_none_or(|branch| branches.contains(&branch))
                                    })
                                    .map(|tree| tree.id),
                            );
                        }
                        Moved::Branches(_) => {}
                    }
                }
                change.membership |= common == Some(Path::new("refs"));
                continue;
            }
            if common.is_some_and(|relative| relative.starts_with("worktrees"))
                && !self.worktrees.iter().any(|worktree| {
                    worktree.git_dir != self.common_dir
                        && path != &worktree.git_dir
                        && path.starts_with(&worktree.git_dir)
                })
            {
                change.topology = true;
                change.membership = true;
            }
            let metadata_owner = self
                .worktrees
                .iter()
                .filter(|worktree| path.starts_with(&worktree.git_dir))
                .max_by_key(|worktree| worktree.git_dir.components().count())
                .map(|worktree| worktree.id);
            for worktree in &self.worktrees {
                // A checkout removed or moved without Git is seen from its
                // parent, whether or not its files are watched.
                if path == &worktree.root
                    && matches!(
                        event.kind,
                        EventKind::Any
                            | EventKind::Other
                            | EventKind::Create(_)
                            | EventKind::Remove(_)
                            | EventKind::Modify(notify::event::ModifyKind::Name(_))
                    )
                {
                    change.topology = true;
                    change.membership = true;
                    change.worktrees.insert(worktree.id);
                }
                if path == &worktree.root.join(".git") {
                    change.topology = true;
                    change.membership = true;
                    change.worktrees.insert(worktree.id);
                }
                if metadata_owner == Some(worktree.id) {
                    let relative = path.strip_prefix(&worktree.git_dir).unwrap();
                    if metadata_noise(relative) {
                        continue;
                    }
                    change.worktrees.insert(worktree.id);
                    let topology = relative.as_os_str().is_empty()
                        || matches!(relative.to_str(), Some("locked" | "gitdir" | "commondir"));
                    change.topology |= topology;
                    // HEAD and operation-state updates invalidate status, but
                    // only index changes can change the tracked-path census.
                    change.membership |= topology
                        || relative == Path::new("index")
                        || relative
                            .to_str()
                            .is_some_and(|name| WORKTREE_METADATA_DIRECTORIES.contains(&name))
                        || relative.as_os_str().as_bytes().starts_with(b"sharedindex.");
                } else if let Some(tracked) = worktree.tracks(path) {
                    change.worktrees.insert(worktree.id);
                    // A removed/recreated ancestor needs new directory watches;
                    // simple file edits keep the existing tracked-path census.
                    if tracked == Tracked::Directory {
                        let appeared = matches!(
                            event.kind,
                            EventKind::Any
                                | EventKind::Other
                                | EventKind::Create(_)
                                | EventKind::Modify(notify::event::ModifyKind::Any)
                                | EventKind::Modify(notify::event::ModifyKind::Name(_))
                        );
                        change.directories |= appeared;
                        change.membership |= appeared || matches!(event.kind, EventKind::Remove(_));
                    }
                    change.topology |= path == &worktree.root;
                } else if worktree.interest.watches_files()
                    && path
                        .parent()
                        .is_some_and(|parent| worktree.tracks(parent) == Some(Tracked::Directory))
                {
                    // Watches are on tracked directories, so this is a file
                    // created, edited or removed directly in one: untracked,
                    // or ignored, which only a read can tell apart.
                    change.untracked.insert(worktree.id);
                }
            }
        }
        (change.topology
            || change.references
            || !change.worktrees.is_empty()
            || !change.untracked.is_empty())
        .then_some(change)
    }
}

/// Git writes temporary locks and bookkeeping during status/refresh too.
/// Classify paths individually: a rename may contain both index.lock and index.
fn metadata_noise(relative: &Path) -> bool {
    relative.starts_with("objects")
        || relative.starts_with("logs")
        || relative
            .file_name()
            .is_some_and(|name| name.as_bytes().ends_with(b".lock"))
}

fn common_metadata_noise(relative: &Path) -> bool {
    // Linked worktree administrative directories share this shape even before
    // the next topology read discovers their owner. Strip the directory name,
    // not a suffix: a legitimate worktree can itself be named `checkout.lock`.
    if let Ok(relative) = relative.strip_prefix("worktrees") {
        let mut components = relative.components();
        components.next();
        metadata_noise(components.as_path())
    } else {
        metadata_noise(relative)
    }
}

fn access_only(event: &Event) -> bool {
    matches!(event.kind, EventKind::Access(_)) && !event.need_rescan()
}

#[derive(Debug, Clone, Default)]
pub struct Change {
    /// Worktrees whose own files, index or `HEAD` changed.
    pub worktrees: BTreeSet<WorktreeId>,
    /// Watched worktrees where a path the index does not track changed in a
    /// tracked directory. Nothing the index or `HEAD` describes moved, so
    /// status without untracked files stands. Worktrees other than
    /// [`Interest::Inspected`] are paced at [`UNTRACKED_PACE`].
    pub untracked: BTreeSet<WorktreeId>,
    /// Shared refs changed: a commit, fetch or branch update. Any
    /// worktree's comparison may have moved, but its status only where its
    /// own `HEAD` did, which a consumer can tell from the refs.
    pub references: bool,
    /// The shared configuration changed beyond single branches' settings, so
    /// what any branch resolves to through it — its remote's URLs, say — may
    /// have moved even where no ref did. Where only a branch's own settings
    /// changed, the worktrees it is checked out in are named instead.
    pub configuration: bool,
    /// Metadata events may have been lost. Compare the index and the settings
    /// that bear on each checkout with the last status read, as well as the
    /// freshly listed branches and heads.
    pub rescan: bool,
    pub topology: bool,
    pub membership: bool,
    /// A tracked directory came into place, or may have while events were
    /// lost. One that was absent when its plan was registered isn't watched,
    /// so the plan is worth registering again even when it reads the same.
    pub directories: bool,
    pub error: Option<String>,
    pub coverage: Option<bool>,
    /// With `coverage: Some(false)`, whether registering the same plan again
    /// may restore coverage: a native registration failed or the backend
    /// reported a fault. A plan that asks to be polled or exceeds the watch
    /// budget stays uncovered however often it is registered.
    pub recoverable: bool,
    /// Reported with `coverage`: the worktrees whose own files no watch
    /// covers, because their owner did not ask for it, the budget ran out, or
    /// they need periodic checks anyway. `Some` says that the project's
    /// metadata is watched, so `coverage: Some(false)` with it leaves only
    /// these worktrees' file edits unseen. `None` with `coverage` reported
    /// says that the metadata is not watched either.
    pub unwatched: Option<BTreeSet<WorktreeId>>,
}

impl Change {
    fn recovering(worktrees: BTreeSet<WorktreeId>) -> Self {
        Self {
            worktrees,
            references: true,
            configuration: true,
            rescan: true,
            topology: true,
            membership: true,
            ..Self::default()
        }
    }

    /// Whether this reports nothing but untracked paths: no status read
    /// without untracked files, ref, configuration or watch coverage moved,
    /// so only a reader of untracked files has anything to do.
    pub fn untracked_only(&self) -> bool {
        // Destructured so a new field must be judged here.
        let Self {
            worktrees,
            untracked,
            references,
            configuration,
            rescan,
            topology,
            membership,
            directories,
            error,
            coverage,
            recoverable: _,
            unwatched,
        } = self;
        !untracked.is_empty()
            && worktrees.is_empty()
            && !references
            && !configuration
            && !rescan
            && !topology
            && !membership
            && !directories
            && error.is_none()
            && coverage.is_none()
            && unwatched.is_none()
    }

    fn is_empty(&self) -> bool {
        // Destructured so a new field must be judged here.
        let Self {
            worktrees,
            untracked,
            references,
            configuration,
            rescan,
            topology,
            membership,
            directories,
            error,
            coverage,
            recoverable: _,
            unwatched,
        } = self;
        worktrees.is_empty()
            && untracked.is_empty()
            && !references
            && !configuration
            && !rescan
            && !topology
            && !membership
            && !directories
            && error.is_none()
            && coverage.is_none()
            && unwatched.is_none()
    }

    pub fn merge(&mut self, other: Self) {
        self.worktrees.extend(other.worktrees);
        self.untracked.extend(other.untracked);
        self.references |= other.references;
        self.configuration |= other.configuration;
        self.rescan |= other.rescan;
        self.topology |= other.topology;
        self.membership |= other.membership;
        self.directories |= other.directories;
        if let Some(coverage) = other.coverage {
            self.coverage = Some(coverage);
            self.recoverable = other.recoverable;
            self.unwatched = other.unwatched;
            if coverage {
                self.error = None;
            }
        }
        if other.error.is_some() {
            self.error = other.error;
        }
    }
}

/// Per-worktree pacing state for untracked events in watched worktrees that
/// are not [`Interest::Inspected`].
#[derive(Debug, Clone, Copy)]
struct UntrackedPace {
    /// When this worktree was last notified to its owner (for an untracked
    /// change, or a tracked change that superseded a deferred untracked one).
    last_emitted: Instant,
    /// When an untracked event suppressed during the pace window is due to
    /// be delivered.
    due: Option<Instant>,
}

struct Pending {
    projects: BTreeMap<ProjectId, Arc<Project>>,
    roots: BTreeMap<PathBuf, BTreeSet<ProjectId>>,
    watched_files: BTreeMap<ProjectId, BTreeSet<WorktreeId>>,
    changes: BTreeMap<ProjectId, Change>,
    /// Each project's shared configuration as its last event left it.
    settings: BTreeMap<ProjectId, Settings>,
    faulted: bool,
    // Only desired recursive roots are retained, never an unbounded list of
    // failed descendants. A quota error no recursive root accounts for leaves
    // coverage unknown until the next registration rearms every watch.
    watches: WatchOwners,
    quota_rearm: BTreeSet<PathBuf>,
    quota_unknown: BTreeSet<ProjectId>,
    retired: BTreeSet<PathBuf>,
    untracked_pace: Duration,
    untracked_paced: BTreeMap<(ProjectId, WorktreeId), UntrackedPace>,
}

impl Default for Pending {
    fn default() -> Self {
        Self::with_untracked_pace(UNTRACKED_PACE)
    }
}

impl Pending {
    fn with_untracked_pace(untracked_pace: Duration) -> Self {
        Self {
            projects: BTreeMap::new(),
            roots: BTreeMap::new(),
            watched_files: BTreeMap::new(),
            changes: BTreeMap::new(),
            settings: BTreeMap::new(),
            faulted: false,
            watches: WatchOwners::default(),
            quota_rearm: BTreeSet::new(),
            quota_unknown: BTreeSet::new(),
            retired: BTreeSet::new(),
            untracked_pace,
            untracked_paced: BTreeMap::new(),
        }
    }
}

type OwnersByPath = BTreeMap<PathBuf, BTreeSet<ProjectId>>;

#[derive(Default)]
struct WatchOwners {
    paths: Arc<OwnersByPath>,
    recursive: BTreeSet<PathBuf>,
    /// Directory claims supplied by a surviving recursive registration.
    covered: BTreeMap<PathBuf, PathBuf>,
}

impl WatchOwners {
    fn new(
        desired: &BTreeMap<PathBuf, RecursiveMode>,
        paths: Arc<OwnersByPath>,
        covered: BTreeMap<PathBuf, PathBuf>,
    ) -> Self {
        let recursive = desired
            .iter()
            .filter(|(_, mode)| **mode == RecursiveMode::Recursive)
            .map(|(path, _)| path.clone())
            .collect();
        Self {
            paths,
            recursive,
            covered,
        }
    }

    fn invalidated_by<'a>(&'a self, path: &'a Path) -> impl Iterator<Item = &'a PathBuf> + 'a {
        let bound = (Included(path), Unbounded);
        let direct = self
            .paths
            .range::<Path, _>(bound)
            .take_while(move |(watch, _)| watch.starts_with(path))
            .map(|(watch, _)| watch);
        let covered = self
            .covered
            .range::<Path, _>(bound)
            .take_while(move |(claim, _)| claim.starts_with(path))
            .map(|(_, watch)| watch);
        direct.chain(covered)
    }
}

#[derive(Default)]
struct Configuration {
    projects: Vec<Arc<Project>>,
    reconfigure: bool,
    stopped: bool,
}

impl Pending {
    fn project_roots(projects: &BTreeMap<ProjectId, Arc<Project>>) -> OwnersByPath {
        let mut roots = OwnersByPath::new();
        for (&id, project) in projects {
            roots
                .entry(project.common_dir.clone())
                .or_default()
                .insert(id);
            for path in project.unavailable_checkouts.keys() {
                roots.entry(path.clone()).or_default().insert(id);
            }
            if let Some(admin) = &project.administration {
                for path in admin
                    .pending
                    .keys()
                    .filter(|path| !path.starts_with(&project.common_dir))
                {
                    roots.entry(path.clone()).or_default().insert(id);
                }
            }
            for worktree in &project.worktrees {
                roots.entry(worktree.root.clone()).or_default().insert(id);
                // Git can resolve a linked worktree's administrative directory
                // outside both roots. Its direct watch reports that path.
                if !worktree.git_dir.starts_with(&project.common_dir)
                    && !worktree.git_dir.starts_with(&worktree.root)
                {
                    roots
                        .entry(worktree.git_dir.clone())
                        .or_default()
                        .insert(id);
                }
            }
        }
        roots
    }

    fn replace_projects(
        &mut self,
        projects: BTreeMap<ProjectId, Arc<Project>>,
        roots: OwnersByPath,
    ) -> (BTreeMap<ProjectId, Arc<Project>>, OwnersByPath) {
        self.changes.retain(|id, _| projects.contains_key(id));
        self.settings.retain(|id, _| projects.contains_key(id));
        self.watched_files.retain(|id, _| projects.contains_key(id));
        self.untracked_paced.retain(|(id, worktree_id), _| {
            projects.get(id).is_some_and(|project| {
                project.worktrees.iter().any(|worktree| {
                    worktree.id == *worktree_id
                        && worktree.interest.watches_files()
                        && worktree.interest != Interest::Inspected
                })
            })
        });
        (
            std::mem::replace(&mut self.projects, projects),
            std::mem::replace(&mut self.roots, roots),
        )
    }

    fn next_untracked_deadline(&self) -> Option<Instant> {
        self.untracked_paced
            .values()
            .filter_map(|pace| pace.due)
            .min()
    }

    /// Updates pacing when `worktrees` are already being emitted to the owner
    /// (for example after registration or a tracked change), cancelling any
    /// deferred untracked notification for them.
    fn note_emitted(&mut self, project: ProjectId, worktrees: &BTreeSet<WorktreeId>, now: Instant) {
        for &worktree in worktrees {
            if let Some(pace) = self.untracked_paced.get_mut(&(project, worktree)) {
                pace.last_emitted = now;
                pace.due = None;
            }
        }
    }

    /// Applies [`UNTRACKED_PACE`] to non-[`Interest::Inspected`] entries of
    /// `change.untracked`. Returns whether a newly deferred entry moved the
    /// earliest untracked deadline earlier so the coordinator loop must wake.
    fn pace_untracked(
        &mut self,
        id: ProjectId,
        project: &Project,
        change: &mut Change,
        now: Instant,
    ) -> bool {
        let before_deadline = self.next_untracked_deadline();
        for &worktree in &change.worktrees {
            change.untracked.remove(&worktree);
            if let Some(pace) = self.untracked_paced.get_mut(&(id, worktree)) {
                pace.last_emitted = now;
                pace.due = None;
            }
        }
        if change.untracked.is_empty() {
            return false;
        }
        let pending_already = self.changes.get(&id);
        let untracked = std::mem::take(&mut change.untracked);
        for worktree_id in untracked {
            let Some(worktree) = project
                .worktrees
                .iter()
                .find(|worktree| worktree.id == worktree_id)
            else {
                continue;
            };
            if worktree.interest == Interest::Inspected {
                change.untracked.insert(worktree_id);
                self.untracked_paced.remove(&(id, worktree_id));
                continue;
            }
            if !worktree.interest.watches_files() {
                continue;
            }
            // If an undrained read for this worktree is already waiting, this
            // write will be seen by that read without arming a trailing timer
            // or waking the owner again.
            if pending_already.is_some_and(|pending| {
                pending.worktrees.contains(&worktree_id) || pending.untracked.contains(&worktree_id)
            }) {
                if let Some(pace) = self.untracked_paced.get_mut(&(id, worktree_id)) {
                    pace.last_emitted = now;
                }
                continue;
            }
            match self.untracked_paced.get_mut(&(id, worktree_id)) {
                Some(pace) if now < pace.last_emitted + self.untracked_pace => {
                    pace.due
                        .get_or_insert(pace.last_emitted + self.untracked_pace);
                }
                _ => {
                    change.untracked.insert(worktree_id);
                    self.untracked_paced.insert(
                        (id, worktree_id),
                        UntrackedPace {
                            last_emitted: now,
                            due: None,
                        },
                    );
                }
            }
        }
        let after_deadline = self.next_untracked_deadline();
        after_deadline.is_some_and(|after| before_deadline.is_none_or(|before| after < before))
    }

    /// Emits deferred untracked notifications whose pace window has elapsed,
    /// pruning expired idle entries. Returns whether any change was queued.
    fn flush_untracked(&mut self, now: Instant) -> bool {
        let mut flushed = false;
        let pace_window = self.untracked_pace;
        let projects = &self.projects;
        let changes = &mut self.changes;
        self.untracked_paced.retain(|&(id, worktree_id), pace| {
            if !projects.contains_key(&id) {
                return false;
            }
            if pace.due.is_some_and(|due| due <= now) {
                changes.entry(id).or_default().untracked.insert(worktree_id);
                pace.last_emitted = now;
                pace.due = None;
                flushed = true;
                return true;
            }
            pace.due.is_some() || now < pace.last_emitted + pace_window
        });
        flushed
    }

    fn retire_watches(&mut self, event: &Event, now: Instant) -> bool {
        if !matches!(
            event.kind,
            EventKind::Remove(RemoveKind::Any | RemoveKind::Folder | RemoveKind::Other)
                | EventKind::Modify(ModifyKind::Name(_))
        ) {
            return false;
        }
        let mut affected: BTreeMap<ProjectId, Vec<PathBuf>> = BTreeMap::new();
        for path in &event.paths {
            for watch in self.watches.invalidated_by(path) {
                if self.retired.insert(watch.clone()) {
                    for &id in &self.watches.paths[watch] {
                        affected.entry(id).or_default().push(watch.clone());
                    }
                }
            }
        }
        let mut changed = false;
        for (id, watches) in affected {
            let worktrees = {
                let Some(project) = self.projects.get(&id) else {
                    continue;
                };
                let mut worktrees = BTreeSet::new();
                if let Some(watched) = self.watched_files.get(&id) {
                    for watch in &watches {
                        worktrees.extend(project.worktrees_affected_by_watch(watch, watched));
                    }
                }
                worktrees
            };
            self.note_emitted(id, &worktrees, now);
            let mut change = Change::recovering(worktrees);
            change.coverage = Some(false);
            change.recoverable = true;
            self.changes.entry(id).or_default().merge(change);
            changed = true;
        }
        changed
    }

    #[cfg(test)]
    fn event(&mut self, event: notify::Result<Event>) -> bool {
        self.event_at(event, Instant::now()).0
    }

    /// Handles a watcher event at `now`. Returns `(notify_owner, wake_loop)`:
    /// `notify_owner` says whether changes are ready to drain, and `wake_loop`
    /// says whether an earlier untracked pace deadline needs the coordinator
    /// thread to adjust its sleep timeout.
    fn event_at(&mut self, event: notify::Result<Event>, now: Instant) -> (bool, bool) {
        if event.as_ref().is_ok_and(access_only) {
            return (false, false);
        }
        if let Err(error) = &event {
            if matches!(error.kind, notify::ErrorKind::MaxFilesWatch) {
                // notify's inotify backend stops the whole pending expansion
                // batch at the first quota error. Other recursive roots may
                // have skipped descendants without appearing in error.paths.
                // Recheck those roots too, preserving nonrecursive watches.
                if self.quota_rearm.is_empty() {
                    self.quota_rearm
                        .extend(self.watches.recursive.iter().cloned());
                }
                let mut unknown = error.paths.is_empty();
                for path in &error.paths {
                    if !path
                        .ancestors()
                        .any(|root| self.watches.recursive.contains(root))
                    {
                        unknown = true;
                    }
                }
                if unknown {
                    self.quota_unknown.extend(self.projects.keys());
                }
            } else {
                self.faulted = true;
            }
        }
        let mut changed = event
            .as_ref()
            .is_ok_and(|event| self.retire_watches(event, now));
        let mut wake_loop = false;
        let affected = match &event {
            Ok(event) if !event.need_rescan() => event
                .paths
                .iter()
                .flat_map(|path| path.ancestors())
                .filter_map(|path| self.roots.get(path))
                .flatten()
                .copied()
                .collect::<BTreeSet<_>>(),
            _ => self.projects.keys().copied().collect(),
        };
        for id in affected {
            let Some(project) = self.projects.get(&id).cloned() else {
                continue;
            };
            let change = if let Ok(event) = &event
                && !event.need_rescan()
            {
                project
                    .changed_by(event, || {
                        Settings::moved(&project.common_dir, self.settings.entry(id))
                    })
                    .and_then(|mut change| {
                        wake_loop |= self.pace_untracked(id, &project, &mut change, now);
                        (!change.is_empty()).then_some(change)
                    })
            } else {
                // Writes it doesn't know of may lie between what the
                // configuration was and what the next event finds.
                self.settings.remove(&id);
                let mut change =
                    Change::recovering(self.watched_files.get(&id).cloned().unwrap_or_default());
                self.note_emitted(id, &change.worktrees, now);
                if let Err(error) = &event {
                    // Its owner registers the plan again for this, no faster
                    // than it retries any failure.
                    change.error = Some(error.to_string());
                    change.coverage = Some(false);
                    change.recoverable = true;
                } else {
                    change.directories = true;
                }
                Some(change)
            };
            if let Some(change) = change {
                self.changes.entry(id).or_default().merge(change);
                changed = true;
            }
        }
        (changed, wake_loop)
    }

    fn rearm(&mut self, watches: WatchOwners) -> (Rearm, WatchOwners) {
        let old = std::mem::replace(&mut self.watches, watches);
        self.quota_rearm
            .retain(|path| self.watches.recursive.contains(path));
        // Which watches an unattributed quota error cost is unknown, so the
        // next registration rebuilds them all, metadata first, rather than
        // leaving every project polled until it is closed.
        let unknown = !std::mem::take(&mut self.quota_unknown).is_empty();
        let mut paths = std::mem::take(&mut self.retired);
        paths.append(&mut self.quota_rearm);
        (
            Rearm {
                all: std::mem::take(&mut self.faulted) || unknown,
                paths,
            },
            old,
        )
    }

    fn retain_failures(&self, failures: &mut BTreeMap<ProjectId, String>) {
        // Native operations run without the Pending mutex: the backend calls
        // back on its own thread. A new fault during rearm must win over that
        // operation's success, including another error for the same root.
        for &id in &self.quota_unknown {
            failures.insert(
                id,
                "file watch limit reached; coverage remains unknown".into(),
            );
        }
        for id in self
            .quota_rearm
            .iter()
            .filter_map(|root| self.watches.paths.get(root))
            .flatten()
        {
            failures.insert(
                *id,
                "file watch limit reached; recursive rearm required".into(),
            );
        }
        for id in self
            .retired
            .iter()
            .filter_map(|path| self.watches.paths.get(path))
            .flatten()
        {
            failures.insert(*id, "watched directory changed during registration".into());
        }
        if self.faulted {
            for &id in self.projects.keys() {
                failures.insert(id, "file watcher recovery required".into());
            }
        }
    }
}

#[derive(Default)]
struct Rearm {
    all: bool,
    paths: BTreeSet<PathBuf>,
}

struct RegisteredPath {
    mode: RecursiveMode,
    identity: (u64, u64),
    acquired: bool,
}

/// What the watcher should hold for a set of projects, and which of them it
/// could not cover in full.
#[derive(Default)]
struct Registrations {
    desired: BTreeMap<PathBuf, RecursiveMode>,
    metadata: BTreeSet<PathBuf>,
    owners: OwnersByPath,
    /// Projects whose metadata is not covered: their owner must poll them.
    failures: BTreeMap<ProjectId, String>,
    /// An absent directory whose return cannot be seen by a surviving watch.
    missing_anchors: BTreeSet<ProjectId>,
    /// Projects whose metadata is covered but whose wanted file watches are
    /// not all in place, with why.
    content_failures: BTreeMap<ProjectId, String>,
    /// Per project, the worktrees whose own files no watch covers.
    unwatched: BTreeMap<ProjectId, BTreeSet<WorktreeId>>,
}

/// What one registration claim found.
enum Claim {
    Watched,
    /// Absent, not a directory: nothing beneath it to watch.
    Absent,
    Unreadable(String),
    /// The watch or filesystem-work budget is spent.
    Exhausted,
}

const WATCH_LIMIT: &str = "directory watch limit reached";

impl Registrations {
    /// Metadata gets first claim on the watch and filesystem-work budgets,
    /// then worktrees' files in [`Interest`] order. Content traversal also
    /// has a candidate budget: missing or symlinked directories cannot make a
    /// large census an unbounded planning job. Projects left short of
    /// metadata coverage retain the existing polling fallback; a worktree
    /// left short of file coverage is reported unwatched.
    fn within(projects: &BTreeMap<ProjectId, Arc<Project>>, limit: usize) -> Self {
        Self::within_with(projects, limit, |path| std::fs::symlink_metadata(path))
    }

    fn within_with(
        projects: &BTreeMap<ProjectId, Arc<Project>>,
        limit: usize,
        mut inspect: impl FnMut(&Path) -> std::io::Result<std::fs::Metadata>,
    ) -> Self {
        let mut registrations = Self::default();
        let mut checks = limit;
        let mut absent_metadata = Vec::new();
        for (&id, project) in projects {
            if let Some(reason) = &project.polling {
                registrations.failures.insert(id, reason.clone());
            }
            let anchors = project.recovery_anchors().collect::<BTreeSet<_>>();
            for (path, mode) in project.metadata_paths() {
                match registrations.claim(id, path.clone(), mode, limit, &mut checks, &mut inspect)
                {
                    Claim::Watched => {
                        registrations.metadata.insert(path);
                    }
                    Claim::Absent => {
                        // The return of a parent outside the project roots
                        // does not route a topology event to this project.
                        if anchors.contains(path.as_path()) {
                            registrations.missing_anchors.insert(id);
                        }
                        absent_metadata.push((id, path));
                    }
                    Claim::Unreadable(error) => {
                        registrations.failures.insert(id, error);
                    }
                    Claim::Exhausted => {
                        registrations.failures.insert(id, WATCH_LIMIT.to_owned());
                    }
                }
            }
        }
        let mut roots: BTreeMap<&Path, Vec<(ProjectId, &Worktree)>> = BTreeMap::new();
        let mut wanted = Vec::new();
        for (&id, project) in projects {
            for worktree in &project.worktrees {
                roots
                    .entry(&worktree.root)
                    .or_default()
                    .push((id, worktree));
                if worktree.interest.watches_files() {
                    wanted.push((worktree.interest, id, worktree));
                } else {
                    registrations.unwatched(id, worktree.id);
                }
            }
        }
        // Stable: within one interest, projects and their worktrees keep
        // their order, so the same plan spends the budget the same way.
        wanted.sort_by_key(|(interest, ..)| *interest);
        let mut candidates = limit;
        let mut exhausted = false;
        for (_, id, worktree) in wanted {
            if !exhausted {
                exhausted = !registrations.content(
                    id,
                    worktree,
                    limit,
                    &mut candidates,
                    &mut checks,
                    &mut inspect,
                );
            } else {
                registrations.content_failure(id, worktree.id, WATCH_LIMIT);
            }
            if let Some(reason) = &worktree.polling {
                registrations.content_failure(id, worktree.id, reason);
            }
        }
        // A project may share already-registered content after the traversal
        // budget is spent. Route the bounded desired paths through their root
        // ancestors, without scanning every project's entire census or every
        // unrelated worktree for each watch. Paths sort after the roots that
        // hold them and beside each other, so one walk over both finds them.
        let mut roots = roots.into_iter().peekable();
        let mut holding: Vec<(&Path, Vec<(ProjectId, &Worktree)>)> = Vec::new();
        for (path, owners) in &mut registrations.owners {
            while holding
                .last()
                .is_some_and(|(root, _)| !path.starts_with(root))
            {
                holding.pop();
            }
            while let Some(root) = roots.next_if(|(root, _)| *root <= path.as_path()) {
                if path.starts_with(root.0) {
                    holding.push(root);
                }
            }
            for &(id, worktree) in holding.iter().flat_map(|(_, worktrees)| worktrees) {
                if worktree.tracks(path) == Some(Tracked::Directory) {
                    owners.insert(id);
                }
            }
        }
        let absent_paths = absent_metadata
            .iter()
            .map(|(_, path)| path.as_path())
            .collect::<BTreeSet<_>>();
        for (id, path) in &absent_metadata {
            // Optional directories such as refs and rebase state can appear
            // under a live parent watch. An arbitrary recursive ancestor
            // might only report the return of an intermediate directory
            // outside this project's event routes. Require a claimed parent
            // of the first missing component before dropping polling.
            let common_dir = &projects[id].common_dir;
            let parent = path.ancestors().skip(1).find(|ancestor| {
                !ancestor.starts_with(common_dir) || !absent_paths.contains(ancestor)
            });
            let recovery = parent.filter(|parent| registrations.desired.contains_key(*parent));
            if let Some(recovery) = recovery {
                registrations
                    .owners
                    .entry(recovery.to_owned())
                    .or_default()
                    .insert(*id);
                registrations.metadata.insert(recovery.to_owned());
            } else {
                registrations.missing_anchors.insert(*id);
            }
        }
        registrations
    }

    fn combine_overlapping_watches(&mut self) -> BTreeMap<PathBuf, PathBuf> {
        // Choose the outermost recursive root, which is the one that actually
        // survives pruning. Its priority and recovery include every owner
        // whose own registration is replaced by that watch. Everything
        // beneath a root directly follows it in path order.
        let mut overlaps = BTreeMap::new();
        let mut outermost: Option<&Path> = None;
        for (path, &mode) in &self.desired {
            if let Some(root) = outermost.filter(|root| path.starts_with(root)) {
                overlaps.insert(path.clone(), root.to_owned());
            } else {
                outermost = (mode == RecursiveMode::Recursive).then_some(path.as_path());
            }
        }
        for (path, root) in &overlaps {
            self.desired.remove(path);
            if self.metadata.remove(path) {
                self.metadata.insert(root.clone());
            }
            if let Some(owners) = self.owners.remove(path) {
                self.owners.entry(root.clone()).or_default().extend(owners);
            }
        }
        overlaps
    }

    fn unwatched(&mut self, project: ProjectId, worktree: WorktreeId) {
        self.unwatched.entry(project).or_default().insert(worktree);
    }

    fn content_failure(&mut self, project: ProjectId, worktree: WorktreeId, reason: &str) {
        self.unwatched(project, worktree);
        self.content_failures
            .entry(project)
            .or_insert_with(|| reason.to_owned());
    }

    /// Watches `worktree`'s tracked directories. False when the budget ran
    /// out on the way; the worktree is then unwatched, as is one whose
    /// directories could not all be read.
    fn content(
        &mut self,
        id: ProjectId,
        worktree: &Worktree,
        limit: usize,
        candidates: &mut usize,
        checks: &mut usize,
        inspect: &mut impl FnMut(&Path) -> std::io::Result<std::fs::Metadata>,
    ) -> bool {
        // One no-follow check per directory suffices. What is in one that is
        // missing, or is none, is never looked at.
        let root = worktree.census.root.as_deref();
        let mut next = Vec::from_iter(root.map(|root| (worktree.root.clone(), root)));
        while let Some((path, directory)) = next.pop() {
            if *candidates == 0 {
                self.content_failure(id, worktree.id, WATCH_LIMIT);
                return false;
            }
            *candidates -= 1;
            match self.claim(
                id,
                path.clone(),
                RecursiveMode::NonRecursive,
                limit,
                checks,
                inspect,
            ) {
                Claim::Watched => {
                    let inside = directory.directories().rev();
                    next.extend(inside.map(|(name, inside)| (path.join(name), inside)));
                }
                Claim::Absent => {}
                Claim::Unreadable(error) => self.content_failure(id, worktree.id, &error),
                Claim::Exhausted => {
                    self.content_failure(id, worktree.id, WATCH_LIMIT);
                    return false;
                }
            }
        }
        true
    }

    fn claim(
        &mut self,
        id: ProjectId,
        path: PathBuf,
        mode: RecursiveMode,
        limit: usize,
        checks: &mut usize,
        inspect: &mut impl FnMut(&Path) -> std::io::Result<std::fs::Metadata>,
    ) -> Claim {
        if let Some(registered) = self.desired.get_mut(&path) {
            if mode == RecursiveMode::Recursive {
                *registered = mode;
            }
            self.owners.entry(path).or_default().insert(id);
            return Claim::Watched;
        }
        if self.desired.len() >= limit || *checks == 0 {
            return Claim::Exhausted;
        }
        *checks -= 1;
        match inspect(&path) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Claim::Absent,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Claim::Absent,
            Err(error) => return Claim::Unreadable(error.to_string()),
        }
        self.owners.entry(path.clone()).or_default().insert(id);
        self.desired.insert(path, mode);
        Claim::Watched
    }
}

/// One native watcher for its owner, with at most one pending change set
/// regardless of event rate. Registration happens on its coordinator, never on
/// the owner's thread.
pub struct Monitor {
    commands: mpsc::SyncSender<()>,
    configuration: Arc<Mutex<Configuration>>,
    pending: Arc<Mutex<Pending>>,
    thread: Option<JoinHandle<()>>,
}

impl Monitor {
    /// `wake` runs on the watcher's threads whenever changes are pending to
    /// [`drain`](Self::drain). It may run for every event, so it must only
    /// signal (a bounded `try_send`, a condvar notify) and never block.
    pub fn start(wake: impl Fn() + Send + Sync + 'static) -> std::io::Result<Self> {
        // Every open of a watched file or directory, by Git status or a build,
        // would otherwise wake this watcher only to be discarded: ask the
        // kernel for changes alone.
        Self::with_watcher(wake, None, |handler| {
            RecommendedWatcher::new(
                handler,
                notify::Config::default().with_event_kinds(notify::EventKindMask::CORE),
            )
        })
    }

    #[cfg(feature = "test-support")]
    pub fn start_for_test<W: Watcher + Send + 'static>(
        wake: impl Fn() + Send + Sync + 'static,
        create: impl FnMut(Box<dyn FnMut(notify::Result<Event>) + Send>) -> notify::Result<W>
        + Send
        + 'static,
    ) -> std::io::Result<Self> {
        Self::with_watcher(wake, Some(DEFAULT_DIRECTORY_BUDGET), create)
    }

    #[cfg(feature = "test-support")]
    pub fn pending_registration_for_test(&self, id: ProjectId) -> Option<(bool, Option<String>)> {
        self.pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .changes
            .get(&id)
            .and_then(|change| Some((change.coverage?, change.error.clone())))
    }

    fn with_watcher<W: Watcher + Send + 'static>(
        wake: impl Fn() + Send + Sync + 'static,
        budget: Option<usize>,
        create: impl FnMut(Box<dyn FnMut(notify::Result<Event>) + Send>) -> notify::Result<W>
        + Send
        + 'static,
    ) -> std::io::Result<Self> {
        Self::with_watcher_and_link_probe(
            wake,
            budget,
            create,
            LinkProbeRegistry::default(),
            |path| std::fs::metadata(path).is_ok_and(|target| target.is_dir()),
        )
    }

    #[cfg(test)]
    fn with_watcher_and_pace<W: Watcher + Send + 'static>(
        wake: impl Fn() + Send + Sync + 'static,
        budget: Option<usize>,
        untracked_pace: Duration,
        create: impl FnMut(Box<dyn FnMut(notify::Result<Event>) + Send>) -> notify::Result<W>
        + Send
        + 'static,
    ) -> std::io::Result<Self> {
        Self::with_watcher_options(
            wake,
            budget,
            untracked_pace,
            create,
            LinkProbeRegistry::default(),
            |path| std::fs::metadata(path).is_ok_and(|target| target.is_dir()),
        )
    }

    fn with_watcher_and_link_probe<W: Watcher + Send + 'static>(
        wake: impl Fn() + Send + Sync + 'static,
        budget: Option<usize>,
        create: impl FnMut(Box<dyn FnMut(notify::Result<Event>) + Send>) -> notify::Result<W>
        + Send
        + 'static,
        probes: LinkProbeRegistry,
        is_directory: impl Fn(&Path) -> bool + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        Self::with_watcher_options(wake, budget, UNTRACKED_PACE, create, probes, is_directory)
    }

    fn with_watcher_options<W: Watcher + Send + 'static>(
        wake: impl Fn() + Send + Sync + 'static,
        budget: Option<usize>,
        untracked_pace: Duration,
        mut create: impl FnMut(Box<dyn FnMut(notify::Result<Event>) + Send>) -> notify::Result<W>
        + Send
        + 'static,
        probes: LinkProbeRegistry,
        is_directory: impl Fn(&Path) -> bool + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        let (commands, requests) = mpsc::sync_channel(1);
        let wake_loop = commands.clone();
        let configuration = Arc::new(Mutex::new(Configuration::default()));
        let desired_configuration = configuration.clone();
        let wake = Arc::new(wake);
        let pending = Arc::new(Mutex::new(Pending::with_untracked_pace(untracked_pace)));
        let state = pending.clone();
        let is_directory = Arc::new(is_directory);
        let thread = thread::Builder::new()
            .name("git-watch".into())
            .spawn(move || {
                let mut create_watcher = || {
                    let events = state.clone();
                    let signal = wake.clone();
                    let wake_loop = wake_loop.clone();
                    create(Box::new(move |event: notify::Result<Event>| {
                        let mut pending = events.lock().unwrap_or_else(|p| p.into_inner());
                        let (notify_owner, wake_coordinator) =
                            pending.event_at(event, Instant::now());
                        drop(pending);
                        if wake_coordinator {
                            let _ = wake_loop.try_send(());
                        }
                        if notify_owner {
                            signal();
                        }
                    }))
                };
                let mut watcher = create_watcher();
                let budget = budget.unwrap_or_else(directory_budget);
                let mut registered = BTreeMap::new();
                let mut unadmitted = BTreeMap::new();
                // What the last registration left unwatched, per project: a
                // worktree that leaves this set gained watches only now.
                let mut was_unwatched: BTreeMap<ProjectId, BTreeSet<WorktreeId>> = BTreeMap::new();
                let mut was_metadata_blind = BTreeSet::new();
                let mut links = LinkChecks::default();
                loop {
                    // A stream of configuration messages must still leave
                    // time for due probes and paced untracked changes. Always
                    // receive again after a batch.
                    if links
                        .deadline()
                        .is_some_and(|deadline| deadline <= Instant::now())
                    {
                        let ready = links.check_due(Instant::now, |project, path, identity| {
                            let is_directory = is_directory.clone();
                            probes.start(project, path, identity, move |path| is_directory(path))
                        });
                        if !ready.is_empty() {
                            let mut pending = state.lock().unwrap_or_else(|p| p.into_inner());
                            for project in ready {
                                let change = pending.changes.entry(project).or_default();
                                change.topology = true;
                                change.membership = true;
                            }
                            drop(pending);
                            wake();
                        }
                    }
                    let (flushed_untracked, untracked_deadline) = {
                        let mut pending = state.lock().unwrap_or_else(|p| p.into_inner());
                        let flushed = pending.flush_untracked(Instant::now());
                        let next = pending.next_untracked_deadline();
                        (flushed, next)
                    };
                    if flushed_untracked {
                        wake();
                    }
                    let deadline = match (links.deadline(), untracked_deadline) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (a, b) => a.or(b),
                    };
                    let request = match deadline {
                        Some(deadline) => requests
                            .recv_timeout(deadline.saturating_duration_since(Instant::now())),
                        None => requests
                            .recv()
                            .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
                    };
                    match request {
                        Ok(()) => {}
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                    let projects = {
                        let mut configuration = desired_configuration
                            .lock()
                            .unwrap_or_else(|p| p.into_inner());
                        if configuration.stopped {
                            break;
                        }
                        if !std::mem::take(&mut configuration.reconfigure) {
                            continue;
                        }
                        configuration.projects.clone()
                    };
                    let projects = projects
                        .into_iter()
                        .map(|project: Arc<Project>| (project.id, project))
                        .collect::<BTreeMap<_, _>>();
                    links.configure(&projects, Instant::now());
                    if watcher.is_err() {
                        watcher = create_watcher();
                    }
                    let roots = Pending::project_roots(&projects);
                    let new_projects = projects.clone();
                    let (old, old_roots) = state
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .replace_projects(new_projects, roots);
                    drop(old_roots);
                    let mut registrations = Registrations::within(&projects, budget);
                    let covered = registrations.combine_overlapping_watches();
                    let Registrations {
                        desired,
                        metadata,
                        owners,
                        mut failures,
                        missing_anchors,
                        mut content_failures,
                        mut unwatched,
                    } = registrations;
                    // The plan's own refusals: registering it again cannot
                    // cover these projects.
                    let planned_metadata = failures.keys().copied().collect::<BTreeSet<_>>();
                    let planned_content = content_failures.keys().copied().collect::<BTreeSet<_>>();
                    let owners = Arc::new(owners);
                    let watches = WatchOwners::new(&desired, owners.clone(), covered);
                    let (rearm, old_watches) = state
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .rearm(watches);
                    for id in missing_anchors {
                        failures
                            .entry(id)
                            .or_insert_with(|| "a Git watch recovery directory is missing".into());
                    }
                    match &mut watcher {
                        Ok(watcher) => reconcile(
                            watcher,
                            &mut registered,
                            &mut unadmitted,
                            &desired,
                            &metadata,
                            &owners,
                            &rearm,
                            &mut failures,
                        ),
                        Err(error) => {
                            failures.extend(projects.keys().map(|id| (*id, error.to_string())));
                        }
                    }
                    let acquired_shared = registered
                        .iter()
                        .filter(|(path, watch)| {
                            watch.acquired
                                && (watch.mode == RecursiveMode::Recursive
                                    || old_watches.covered.contains_key(*path))
                        })
                        .map(|(path, _)| path);
                    let rearmed_projects = rearm
                        .paths
                        .iter()
                        // Switching between direct and recursive coverage
                        // can leave a gap during acquisition in either direction.
                        .chain(acquired_shared)
                        .flat_map(|path| [owners.get(path), old_watches.paths.get(path)])
                        .flatten()
                        .flatten()
                        .copied()
                        .collect::<BTreeSet<_>>();
                    drop(old_watches);
                    let empty = BTreeSet::new();
                    let mut watched_files = projects
                        .iter()
                        .map(|(&id, project)| {
                            let planned_unwatched = unwatched.get(&id).unwrap_or(&empty);
                            (
                                id,
                                (
                                    project.watched_files(&registered, planned_unwatched, false),
                                    project.watched_files(&registered, planned_unwatched, true),
                                ),
                            )
                        })
                        .collect::<BTreeMap<_, _>>();
                    let mut pending = state.lock().unwrap_or_else(|p| p.into_inner());
                    pending.retain_failures(&mut failures);
                    for (&id, project) in &projects {
                        let metadata_covered = !failures.contains_key(&id);
                        let coverage = metadata_covered && !content_failures.contains_key(&id);
                        let now_unwatched = if metadata_covered {
                            unwatched.remove(&id).unwrap_or_default()
                        } else {
                            project
                                .worktrees
                                .iter()
                                .map(|worktree| worktree.id)
                                .collect()
                        };
                        let before = old
                            .get(&id)
                            .map(Arc::as_ref)
                            .filter(|old| old.baseline_generation == project.baseline_generation);
                        let (watched, mut acquired) = watched_files.remove(&id).unwrap_or_default();
                        if rearm.all
                            && let Some(previous) = pending.watched_files.get(&id)
                        {
                            // A checkout can lose coverage during the rebuild.
                            // Catch up changes made before it becomes polled.
                            acquired.extend(previous);
                        }
                        let restoring_metadata =
                            metadata_covered && was_metadata_blind.contains(&id);
                        let recovering = before.is_none()
                            || restoring_metadata
                            || rearm.all
                            || rearmed_projects.contains(&id);
                        let mut change = reads_after_registration(
                            project,
                            before,
                            was_unwatched.get(&id),
                            &now_unwatched,
                            &acquired,
                        );
                        if before.is_some_and(|old| {
                            old.unavailable_checkouts != project.unavailable_checkouts
                        }) {
                            // A checkout can return before its recovery
                            // paths join the event index, even if the
                            // recovery watch itself was already installed.
                            change.topology = true;
                        }
                        if recovering {
                            // The listing and bookkeeping could have moved
                            // before these watches were installed.
                            change = Change::recovering(change.worktrees);
                            if metadata_covered {
                                // Nobody can take this change before the
                                // record is made, and its rescan compares the
                                // file with what each status read found. So a
                                // write is either in the record and caught by
                                // that, or reported as an event.
                                Settings::record(&project.common_dir, &mut pending.settings, id);
                            }
                        }
                        if metadata_covered {
                            project.catch_up_administrative_watches(
                                before,
                                &registered,
                                &mut change,
                            );
                        }
                        // Acknowledge coverage even when the paths did not change:
                        // this settles fallback after a successful retry.
                        change.coverage = Some(coverage);
                        change.recoverable = if metadata_covered {
                            !coverage && !planned_content.contains(&id)
                        } else {
                            !planned_metadata.contains(&id)
                        };
                        change.error = failures
                            .remove(&id)
                            .or_else(|| content_failures.remove(&id));
                        change.unwatched = metadata_covered.then(|| now_unwatched.clone());
                        let now = Instant::now();
                        pending.note_emitted(id, &change.worktrees, now);
                        pending.note_emitted(id, &change.untracked, now);
                        pending.changes.entry(id).or_default().merge(change);
                        pending.watched_files.insert(id, watched);
                        was_unwatched.insert(id, now_unwatched);
                        if metadata_covered {
                            was_metadata_blind.remove(&id);
                        } else {
                            was_metadata_blind.insert(id);
                        }
                    }
                    was_unwatched.retain(|id, _| projects.contains_key(id));
                    was_metadata_blind.retain(|id| projects.contains_key(id));
                    if !pending.changes.is_empty() {
                        wake();
                    }
                }
            })?;
        Ok(Self {
            commands,
            configuration,
            pending,
            thread: Some(thread),
        })
    }

    pub fn configure(&self, projects: Vec<Arc<Project>>) {
        let mut configuration = self.configuration.lock().unwrap_or_else(|p| p.into_inner());
        configuration.projects = projects;
        configuration.reconfigure = true;
        drop(configuration);
        let _ = self.commands.try_send(());
    }

    pub fn drain(&self) -> BTreeMap<ProjectId, Change> {
        std::mem::take(
            &mut self
                .pending
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .changes,
        )
    }
}

/// `unadmitted` holds, across registrations, the metadata paths that did not
/// fit even with every content watch evicted, and when that was found.
/// Evicting again at once would only churn every content watch and rescan
/// its projects, so later passes retry the watch alone until
/// [`EVICTION_RETRY`] has passed, a full rearm, or success.
fn reconcile<W: Watcher>(
    watcher: &mut W,
    registered: &mut BTreeMap<PathBuf, RegisteredPath>,
    unadmitted: &mut BTreeMap<PathBuf, Instant>,
    desired: &BTreeMap<PathBuf, RecursiveMode>,
    metadata: &BTreeSet<PathBuf>,
    owners: &BTreeMap<PathBuf, BTreeSet<ProjectId>>,
    rearm: &Rearm,
    failures: &mut BTreeMap<ProjectId, String>,
) {
    if rearm.all {
        unadmitted.clear();
    } else {
        unadmitted.retain(|path, at| metadata.contains(path) && at.elapsed() < EVICTION_RETRY);
    }
    let mut backend = Ok(());
    let released = registered
        .extract_if(.., |path, watch| {
            watch.acquired = false;
            rearm.all
                || rearm.paths.contains(path)
                || desired.get(path) != Some(&watch.mode)
                || !std::fs::symlink_metadata(path)
                    .is_ok_and(|metadata| (metadata.dev(), metadata.ino()) == watch.identity)
        })
        .map(|(path, _)| path);
    unwatch_directories(watcher, released, &mut backend);
    // Once this pass has evicted all content, metadata that still meets the
    // quota cannot be helped by evicting what the content pass re-adds.
    let mut evicted = false;
    // Planning priority must survive the path-sorted map: content from an
    // earlier project must not consume native capacity before later metadata.
    // Content is chosen after metadata may have evicted some of it.
    for priority in [true, false] {
        let mut wanted = Vec::new();
        let mut want = |(path, &mode): (&PathBuf, &RecursiveMode)| {
            if !registered.contains_key(path) {
                wanted.push((path.clone(), mode));
            }
        };
        if priority {
            metadata
                .iter()
                .filter_map(|path| desired.get_key_value(path))
                .for_each(&mut want);
        } else {
            let mut skipped = metadata.iter().peekable();
            desired
                .iter()
                .filter(|(path, _)| {
                    while skipped.next_if(|next| next < path).is_some() {}
                    skipped.peek() != Some(path)
                })
                .for_each(&mut want);
        }
        let results = watch_directories(watcher, wanted, &mut backend, |watcher, path| {
            if !priority || unadmitted.contains_key(path) {
                return false;
            }
            // Existing content may occupy all native capacity when a new
            // project's metadata arrives. Only quota refusal can preempt it;
            // every evicted path is admitted again in the content pass.
            let content = registered
                .extract_if(.., |path, _| !metadata.contains(path))
                .map(|(path, _)| path)
                .collect::<Vec<_>>();
            if !content.is_empty() {
                // The retried watch reports whether the backend still runs.
                unwatch_directories(watcher, content, &mut Ok(()));
                evicted = true;
                return true;
            }
            if evicted {
                unadmitted.insert(path.to_owned(), Instant::now());
            }
            false
        });
        for (path, (mode, result)) in results {
            match result {
                Ok(identity) => {
                    unadmitted.remove(&path);
                    registered.insert(
                        path,
                        RegisteredPath {
                            mode,
                            identity,
                            acquired: true,
                        },
                    );
                }
                Err(error) => {
                    for &id in owners.get(&path).into_iter().flatten() {
                        failures.insert(id, error.to_string());
                    }
                }
            }
        }
    }
    if let Err(error) = backend {
        // Nothing is delivered for any path, not only for those of the batch
        // that stopped the backend. Register them all again on the retry,
        // from none: a project may have closed by then.
        let lost = std::mem::take(registered).into_keys();
        unwatch_directories(watcher, lost, &mut Ok(()));
        for &id in desired.keys().filter_map(|path| owners.get(path)).flatten() {
            failures.insert(id, error.to_string());
        }
    }
}

/// Applies `operations` in order, as one batch while none fails. FSEvents
/// replaces its whole stream for every change, so registering a repository's
/// directories one at a time costs a stream of every earlier directory for
/// each one. An operation that fails goes to `refused`, which may return it to
/// be tried again. A failure also hands back all that followed it, so batches
/// then start again from one operation and double: a run of failures stays
/// linear. `backend` holds why the watcher runs no more, if it doesn't.
fn update_watches<W: Watcher>(
    watcher: &mut W,
    operations: Vec<PathOp>,
    backend: &mut notify::Result<()>,
    mut refused: impl FnMut(&mut W, PathOp, notify::Error) -> Option<PathOp>,
) {
    let mut operations = VecDeque::from(operations);
    let mut size = operations.len();
    while !operations.is_empty() {
        let batch = operations.drain(..size.min(operations.len())).collect();
        match watcher.update_paths(batch) {
            Ok(()) => {
                *backend = Ok(());
                size = size.saturating_mul(2);
            }
            Err(error) => {
                let Some(operation) = error.origin else {
                    *backend = Err(error.source);
                    if error.remaining.is_empty() {
                        // It took these, and a later batch may start it.
                        continue;
                    }
                    return;
                };
                for next in error.remaining.into_iter().rev() {
                    operations.push_front(next);
                }
                if let Some(again) = refused(watcher, operation, error.source) {
                    operations.push_front(again);
                }
                size = 1;
            }
        }
    }
}

fn unwatch_directories<W: Watcher>(
    watcher: &mut W,
    paths: impl IntoIterator<Item = PathBuf>,
    backend: &mut notify::Result<()>,
) {
    let operations = paths.into_iter().map(PathOp::Unwatch).collect();
    // A directory that is gone may have taken its watch with it.
    update_watches(watcher, operations, backend, |_, _, _| None);
}

/// Watches `wanted` in order, and says for each which directory is watched or
/// why none is. A path refused for want of capacity is tried again if
/// `make_room` finds some.
fn watch_directories<W: Watcher>(
    watcher: &mut W,
    wanted: Vec<(PathBuf, RecursiveMode)>,
    backend: &mut notify::Result<()>,
    mut make_room: impl FnMut(&mut W, &Path) -> bool,
) -> BTreeMap<PathBuf, (RecursiveMode, notify::Result<(u64, u64)>)> {
    let changed = || notify::Error::generic("watched directory changed during registration");
    let mut operations = Vec::with_capacity(wanted.len());
    let mut results = BTreeMap::new();
    for (path, mode) in wanted {
        let identity = directory_identity(&path)
            .map_err(notify::Error::io)
            .and_then(|identity| identity.ok_or_else(changed));
        if identity.is_ok() {
            operations.push(PathOp::Watch(path.clone(), WatchPathConfig::new(mode)));
        }
        results.insert(path, (mode, identity));
    }
    update_watches(watcher, operations, backend, |watcher, operation, error| {
        let path = operation.as_path();
        if matches!(error.kind, notify::ErrorKind::MaxFilesWatch) && make_room(watcher, path) {
            return Some(operation);
        }
        // Recursive watch can fail after installing a partial subtree.
        // Remove that subtree before a later retry, not unrelated roots.
        let _ = watcher.unwatch(path);
        if let Some((_, result)) = results.get_mut(path) {
            *result = Err(error);
        }
        None
    });
    // Also retire a watch whose post-watch identity is unavailable.
    let mut replaced = Vec::new();
    for (path, (_, result)) in &mut results {
        if let Ok(identity) = result {
            match directory_identity(path) {
                Ok(Some(now)) if now == *identity => continue,
                Ok(_) => *result = Err(changed()),
                Err(error) => *result = Err(notify::Error::io(error)),
            }
            replaced.push(path.clone());
        }
    }
    unwatch_directories(watcher, replaced, backend);
    results
}

/// The worktrees `project`'s owner must read once a registration has put
/// its watches in place, given the plan `before` it and which worktrees the
/// previous and this registration left without file watches:
///
/// - Every checkout when the owner has no registered baseline. Even a
///   checkout with only metadata watches may have changed since a status
///   read that ran before registration. The Work board, which reads them
///   first to decide what to watch, passes over those it asks no file
///   watches for.
/// - One whose plan asks for it ([`Worktree::needs_read_after`]).
/// - One whose files are watched only now, because the budget reached it:
///   an edit made while it was unwatched would otherwise never show.
/// - One whose file watches were acquired in this pass: events may have
///   been lost while they were down.
/// - An already watched checkout that starts reporting untracked paths.
///   A panel read may have finished before registration began reporting them,
///   so only the reader that includes untracked files needs to catch up.
fn reads_after_registration(
    project: &Project,
    before: Option<&Project>,
    was_unwatched: Option<&BTreeSet<WorktreeId>>,
    now_unwatched: &BTreeSet<WorktreeId>,
    acquired: &BTreeSet<WorktreeId>,
) -> Change {
    let before = before
        .into_iter()
        .flat_map(|project| &project.worktrees)
        .map(|worktree| (worktree.id, worktree))
        .collect::<HashMap<_, _>>();
    let mut change = Change::default();
    for worktree in &project.worktrees {
        let id = worktree.id;
        let old = before.get(&id).copied();
        if acquired.contains(&id)
            || worktree.needs_read_after(old)
            || (worktree.interest.watches_files()
                && !now_unwatched.contains(&id)
                && was_unwatched.is_some_and(|was| was.contains(&id)))
        {
            change.worktrees.insert(id);
        } else if worktree.interest == Interest::Inspected
            && !now_unwatched.contains(&id)
            && old.is_some_and(|old| old.interest != Interest::Inspected)
        {
            change.untracked.insert(id);
        }
    }
    change
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.configuration
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .stopped = true;
        let _ = self.commands.try_send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

const REMOTE_EVENTS: &str = "a shared, network or FUSE filesystem may omit native change events";

#[cfg(test)]
mod tests;
