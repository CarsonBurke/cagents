//! Viewed marks on their way to GitHub.
//!
//! The person can press a mark again before GitHub has answered for the last
//! press, and can leave the review or close its card. The task that sends the
//! marks therefore reads what was last asked for from [`Sending`], which it
//! shares with the review, and goes on until GitHub has it. A review opened
//! again meanwhile takes its [`Sending`] back and shows those marks as pending.

use super::*;
use std::{
    collections::VecDeque,
    sync::{
        Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

/// Why a file has no viewed mark to change.
pub(super) const UNLISTED: &str = "GitHub doesn’t list this file, so it can’t be marked viewed";

/// Why the file on screen can't be marked viewed yet.
pub(super) const STILL_READ: &str = "This file changed, and what is new in it is still being read.";

/// What a mark is made on, and by whom. The base branch moving on by itself
/// leaves it the same, and a pull request given another base only where that
/// leaves what is compared the same.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Revision {
    pull_request_id: String,
    viewer: String,
    head: String,
    merge_base: Oid,
}

impl Revision {
    pub(super) fn of(context: &ReviewContext, range: &PullRequestRange) -> Self {
        Self {
            pull_request_id: context.pull_request_id.clone(),
            viewer: context.viewer.clone(),
            head: context.head_oid.clone(),
            merge_base: range.merge_base.clone(),
        }
    }
}

/// The marks of one pull request revision that GitHub hasn't answered for.
#[derive(Clone)]
pub(super) struct Sending {
    /// Which marks an answer is about, whatever is open by then.
    id: u64,
    /// The revision and account the marks are for, once one loaded.
    revision: Option<Revision>,
    wanted: Arc<Mutex<BTreeMap<RepoPath, bool>>>,
    cancellation: CancellationToken,
}

impl Default for Sending {
    fn default() -> Self {
        static ID: AtomicU64 = AtomicU64::new(1);
        Self {
            id: ID.fetch_add(1, Ordering::Relaxed),
            revision: None,
            wanted: Arc::default(),
            cancellation: CancellationToken::new(),
        }
    }
}

impl Sending {
    pub(super) fn of(revision: Revision) -> Self {
        Self {
            revision: Some(revision),
            ..Self::default()
        }
    }

    pub(super) fn id(&self) -> u64 {
        self.id
    }

    fn is_of(&self, revision: &Revision) -> bool {
        self.revision.as_ref() == Some(revision)
    }

    pub(super) fn is_idle(&self) -> bool {
        self.marks().is_empty()
    }

    /// Sends nothing more: the marks were about a revision that is gone.
    pub(super) fn cancel(&self) {
        self.cancellation.cancel();
    }

    #[cfg(test)]
    pub(super) fn is_cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }

    /// The mark last asked for on `path`, while GitHub hasn't answered for it.
    pub(super) fn wanted(&self, path: &RepoPath) -> Option<bool> {
        self.marks().get(path).copied()
    }

    /// Asks for a mark, and says whether it has to be sent: one asked for
    /// while the last is on its way is sent by the task that awaits that one.
    fn want(&self, path: &RepoPath, viewed: bool) -> bool {
        self.marks().insert(path.clone(), viewed).is_none()
    }

    /// Takes GitHub's answers, and returns the files that were asked to be
    /// the other way since. A mark GitHub refused left its file that way.
    pub(super) fn settle(&self, results: &[(RepoPath, bool, ViewedOutcome)]) -> Vec<RepoPath> {
        let mut marks = self.marks();
        results
            .iter()
            .filter_map(|(path, sent, outcome)| {
                let changed = marks.get(path).is_some_and(|wanted| wanted != sent)
                    && !matches!(outcome, ViewedOutcome::NotApplied(_));
                if !changed {
                    marks.remove(path);
                }
                changed.then(|| path.clone())
            })
            .collect()
    }

    fn marks(&self) -> MutexGuard<'_, BTreeMap<RepoPath, bool>> {
        self.wanted.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A version of the pull request.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    head: Oid,
    merge_base: Oid,
}

impl Version {
    pub(super) fn of(range: &PullRequestRange) -> Self {
        Self {
            head: range.head.clone(),
            merge_base: range.merge_base.clone(),
        }
    }
}

/// Which part of a file's changes its diff shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShownPart {
    /// An earlier version, until what is new in this one is known.
    Comparing,
    SinceViewed,
    Whole,
    /// All of a file that changed since, as what is new can't be shown by
    /// itself, and why.
    OnlyWhole(&'static str),
    /// Changes of a version since replaced, as going back can show.
    Earlier,
}

/// The version each file was at when one account marked it viewed.
#[derive(Default)]
pub(super) struct Seen {
    viewer: String,
    files: BTreeMap<RepoPath, Arc<Version>>,
}

impl Seen {
    pub(super) fn restored(viewer: &str, kept: &[cache::ViewedAt]) -> Self {
        let files = kept
            .iter()
            .flat_map(|at| {
                let version = Arc::new(Version {
                    head: at.head.clone(),
                    merge_base: at.merge_base.clone(),
                });
                at.paths
                    .iter()
                    .map(move |path| (path.clone(), Arc::clone(&version)))
            })
            .collect();
        Self {
            viewer: viewer.to_owned(),
            files,
        }
    }

    /// What `viewer` saw, as the cache keeps it.
    pub(super) fn of_viewer(&self, viewer: &str) -> Vec<cache::ViewedAt> {
        if self.viewer != viewer {
            return Vec::new();
        }
        self.by_version()
            .into_iter()
            .map(|(version, paths)| cache::ViewedAt {
                head: version.head.clone(),
                merge_base: version.merge_base.clone(),
                paths: paths.into_iter().cloned().collect(),
            })
            .collect()
    }

    /// The versions there are, those of the most files first.
    pub(super) fn versions(&self) -> Vec<Version> {
        let mut versions: Vec<_> = self.by_version().into_iter().collect();
        versions.sort_by_key(|(_, paths)| std::cmp::Reverse(paths.len()));
        versions
            .into_iter()
            .map(|(version, _)| version.clone())
            .collect()
    }

    fn by_version(&self) -> BTreeMap<&Version, Vec<&RepoPath>> {
        let mut versions = BTreeMap::<_, Vec<_>>::new();
        for (path, version) in &self.files {
            versions.entry(&**version).or_default().push(path);
        }
        versions
    }

    fn of(&self, path: &RepoPath) -> Option<&Arc<Version>> {
        self.files.get(path)
    }

    fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub(super) fn is_of(&self, viewer: &str) -> bool {
        self.viewer == viewer
    }

    fn belong_to(&mut self, viewer: &str) {
        if self.viewer != viewer {
            self.files.clear();
            viewer.clone_into(&mut self.viewer);
        }
    }

    // Each says whether it changed anything.

    fn insert(&mut self, path: RepoPath, version: &Arc<Version>) -> bool {
        self.files.insert(path, Arc::clone(version)).as_ref() != Some(version)
    }

    fn remove(&mut self, path: &RepoPath) -> bool {
        self.files.remove(path).is_some()
    }

    fn retain(&mut self, keep: impl Fn(&RepoPath) -> bool) -> bool {
        let before = self.files.len();
        self.files.retain(|path, _| keep(path));
        self.files.len() != before
    }
}

/// What was known of a file before the last mark made here on it.
pub(super) struct Before {
    viewed: bool,
    seen: Option<Arc<Version>>,
    updated: bool,
}

/// What the marks made here on one revision replaced.
#[derive(Default)]
pub(super) struct Replaced {
    before: BTreeMap<RepoPath, Before>,
    /// Marks refused while there was no review to put it back in.
    refused: BTreeSet<RepoPath>,
}

/// A review that was left before GitHub answered for its marks.
pub(super) struct Left {
    repository: GitHubRepoKey,
    number: u64,
    sending: Sending,
    replaced: Replaced,
}

/// How the version under review compares with those its files were seen at.
pub(super) struct Comparisons {
    /// Which version's an answer is, whatever is under review by then.
    id: u64,
    known: BTreeMap<Version, Arc<Compared>>,
    running: BTreeMap<Version, CancellationToken>,
    /// Those of `running` with no task yet.
    planned: Vec<Version>,
    /// How often a version couldn't be compared.
    failed: BTreeMap<Version, u8>,
}

impl Default for Comparisons {
    fn default() -> Self {
        static ID: AtomicU64 = AtomicU64::new(1);
        Self {
            id: ID.fetch_add(1, Ordering::Relaxed),
            known: BTreeMap::new(),
            running: BTreeMap::new(),
            planned: Vec::new(),
            failed: BTreeMap::new(),
        }
    }
}

/// The files that differ between two versions.
#[derive(Debug, PartialEq, Eq)]
pub struct Compared {
    /// What the head changed, under either name of a rename.
    head: BTreeSet<RepoPath>,
    /// What the base changed, under either name a file has there.
    base: BTreeSet<RepoPath>,
}

impl Compared {
    fn base_changed(&self, entry: &DiffEntry) -> bool {
        std::iter::once(&entry.path)
            .chain(&entry.old_path)
            .any(|path| self.base.contains(path))
    }
}

/// How many earlier versions a head is compared with.
const COMPARED_VERSIONS: usize = 8;
/// How often one of them is tried. Git can have dropped it, as some time after
/// a force push; a device can also have been out of reach for a moment.
const COMPARE_ATTEMPTS: u8 = 3;
/// How long a file waits to open on what changed since it was viewed.
const COMPARE_WITHIN: Duration = Duration::from_secs(10);

/// The wait of the selected file for GitHub's mark on it.
#[derive(Debug, Default)]
pub(super) struct MarkWait {
    /// The last one whose time began to run.
    id: u64,
    running: bool,
    /// The mark took too long, so the file opens without it.
    over: bool,
}

impl MarkWait {
    pub(super) fn end(&mut self) {
        self.running = false;
        self.over = false;
    }
}

impl Comparisons {
    fn plan(&mut self, now: &Version, seen: impl IntoIterator<Item = Version>) {
        for version in seen.into_iter().take(COMPARED_VERSIONS) {
            if version.head == now.head
                || self.known.contains_key(&version)
                || self.running.contains_key(&version)
                || self.failed.get(&version) >= Some(&COMPARE_ATTEMPTS)
            {
                continue;
            }
            self.running
                .insert(version.clone(), CancellationToken::new());
            self.planned.push(version);
        }
    }

    /// Whether the difference from `seen` is what the pull request changed in
    /// the file since.
    fn shows(&self, seen: &Version, entry: &DiffEntry) -> bool {
        self.known.get(seen).is_some_and(|compared| {
            compared.head.contains(&entry.path) && !compared.base_changed(entry)
        })
    }
}

impl Drop for Comparisons {
    fn drop(&mut self) {
        for cancellation in self.running.values() {
            cancellation.cancel();
        }
    }
}

fn compare(
    git: &dyn crate::repository::PullRequestGit,
    worktree: &Path,
    seen: &Version,
    now: &Version,
    cancellation: &CancellationToken,
) -> Result<Compared, RepositoryError> {
    let entries = |old, new| git.range_diff_entries(worktree, old, new, cancellation);
    let head = entries(&seen.head, &now.head)?;
    let base = if seen.merge_base == now.merge_base {
        Vec::new()
    } else {
        entries(&seen.merge_base, &now.merge_base)?
    };
    let changed = |entries: Vec<DiffEntry>| -> BTreeSet<RepoPath> {
        entries
            .into_iter()
            .flat_map(|entry| {
                let moved = entry.kind != ChangeKind::Copied;
                [Some(entry.path), entry.old_path.filter(|_| moved)]
            })
            .flatten()
            .collect()
    };
    Ok(Compared {
        head: changed(head),
        base: changed(base),
    })
}

/// What the task has yet to send, and how it went so far.
#[derive(Default)]
struct Progress {
    queue: VecDeque<(bool, Vec<RepoPath>)>,
    /// Why nothing more is sent.
    refused: Option<String>,
    shortfall: ViewedShortfall,
    summarized: bool,
}

/// What it takes to send marks without the review they were made in.
struct Sender {
    api: Arc<dyn GitHubReviewApi>,
    git: ReviewGit,
    authority: discussion::Authority,
    sending: Sending,
}

impl Sender {
    /// Sends one batch, on the blocking pool. It checks first that the pull
    /// request is still at the revision the marks were made on; GitHub can't
    /// make that read and the mutation atomic.
    fn send(
        &self,
        paths: Vec<RepoPath>,
        viewed: bool,
        mut refused: Option<String>,
    ) -> (Vec<(RepoPath, bool, ViewedOutcome)>, Option<String>) {
        let cancellation = &self.sending.cancellation;
        let repository = &self.authority.target.repository;
        if cancellation.is_cancelled() {
            refused =
                Some("The pull request or signed-in account changed before it was sent.".into());
        }
        if refused.is_none()
            && let Err(failure) = discussion::verify_authority(
                self.api.as_ref(),
                self.git.as_ref(),
                &self.authority,
                cancellation,
            )
        {
            refused = Some(match failure {
                discussion::Outcome::Refused(message)
                | discussion::Outcome::Declined(message)
                | discussion::Outcome::Unsent(message)
                | discussion::Outcome::Unknown(message) => message,
                discussion::Outcome::Applied => unreachable!(),
            });
        }
        if refused.is_none() && !self.api.polling_ready(&repository.authority(), false) {
            refused = Some(
                "GitHub polling is paused after a failure or rate limit. Retry after the reset."
                    .into(),
            );
        }
        if let Some(message) = &refused {
            let results = paths
                .into_iter()
                .map(|path| (path, viewed, ViewedOutcome::NotApplied(message.clone())))
                .collect();
            return (results, refused);
        }
        let names: Vec<String> = paths
            .iter()
            .map(|path| path.display().into_owned())
            .collect();
        let mut outcomes: HashMap<_, _> = self
            .api
            .set_files_viewed(
                repository,
                &self.authority.context.pull_request_id,
                &names,
                viewed,
                cancellation,
            )
            .into_iter()
            .collect();
        let results = paths
            .into_iter()
            .map(|path| {
                let outcome = outcomes.remove(path.display().as_ref()).map_or_else(
                    || {
                        ViewedOutcome::Unknown(
                            "GitHub omitted this file from the batch response".into(),
                        )
                    },
                    viewed_outcome,
                );
                (path, viewed, outcome)
            })
            .collect();
        (results, None)
    }
}

impl State {
    /// Whether the selected file waits to open and is one of these, as what
    /// is on the screen then isn't what would be marked.
    pub(super) fn refuses_unread(&mut self, indices: &[usize]) -> bool {
        let refused = self.opening_waits
            && self
                .selected
                .as_ref()
                .and_then(|path| self.file_index(path))
                .is_some_and(|index| indices.contains(&index));
        if refused {
            self.notice = Some(STILL_READ.into());
        }
        refused
    }

    /// Whether the selected file waits to open on what is new in it.
    pub fn waits_to_open(&self) -> bool {
        self.opening_waits
    }

    /// Marks files at once and sends the marks in bounded batches, each of
    /// which reports its own answer.
    pub(super) fn set_viewed(&mut self, mut indices: Vec<usize>, viewed: bool) -> ActionTask {
        if viewed && self.refuses_unread(&indices) {
            return ActionTask::none();
        }
        let asked = indices.len();
        indices.retain(|index| self.files[*index].sync != ViewedSync::Unlisted);
        if indices.is_empty() && asked > 0 {
            self.notice = Some(format!("{UNLISTED}."));
            return ActionTask::none();
        }
        if indices
            .iter()
            .any(|index| self.files[*index].sync == ViewedSync::Unknown)
        {
            self.notice = Some(
                "Viewed state is still loading. Wait for the remaining files, then try again."
                    .into(),
            );
            self.pages.error = None;
            self.pages.hydrate_all = true;
            return ActionTask::none();
        }
        let (Some(target), Some(context)) = (&self.target, &self.context) else {
            return ActionTask::none();
        };
        let (target, context) = (target.clone(), context.clone());
        let now = self
            .range
            .as_ref()
            .map(|range| Arc::new(Version::of(range)));
        let mut paths = Vec::new();
        for index in indices {
            if self.files[index].viewed == viewed {
                continue;
            }
            // Noted now, as the answer can come after the review was left.
            let path = self.files[index].entry.path.clone();
            self.clear_mark_notice(&path);
            self.note_mark(&path, now.as_ref().filter(|_| viewed));
            let file = &mut self.files[index];
            file.viewed = viewed;
            file.sync = ViewedSync::Pending;
            self.cache_dirty = true;
            if viewed {
                // The next changes to it are news again.
                self.show_whole.remove(&file.entry.path);
            }
            self.pages.revalidate.remove(&file.entry.path);
            if self.viewed.want(&file.entry.path, viewed) {
                paths.push(file.entry.path.clone());
            }
        }
        if paths.is_empty() {
            return ActionTask::none();
        }
        let number = target.pull_request.number;
        let sender = Arc::new(Sender {
            api: Arc::clone(&self.api),
            git: self.git.clone(),
            authority: discussion::Authority {
                target,
                context,
                merge_base: self.range.as_ref().map(|range| range.merge_base.clone()),
            },
            sending: self.viewed.clone(),
        });
        let id = self.viewed.id();
        let total = paths.len();
        let progress = Progress {
            queue: paths
                .chunks(crate::github::VIEWED_BATCH_SIZE)
                .map(|chunk| (viewed, chunk.to_vec()))
                .collect(),
            ..Progress::default()
        };
        let stream = iced::futures::stream::unfold(progress, move |mut progress| {
            let sender = Arc::clone(&sender);
            async move {
                let Some((viewed, paths)) = progress.queue.pop_front() else {
                    // A single file's own notice already says it all.
                    if total == 1 || progress.shortfall.is_empty() || progress.summarized {
                        return None;
                    }
                    progress.summarized = true;
                    return Some((
                        Action::ViewedBatchSummary {
                            sending: id,
                            number,
                            shortfall: progress.shortfall.clone(),
                            total,
                        },
                        progress,
                    ));
                };
                let lost = paths.clone();
                let refused = progress.refused.take();
                let worker = Arc::clone(&sender);
                let (results, refused) =
                    tokio::task::spawn_blocking(move || worker.send(paths, viewed, refused))
                        .await
                        .unwrap_or_else(|error| {
                            let message = error.to_string();
                            (
                                lost.into_iter()
                                    .map(|path| {
                                        (path, viewed, ViewedOutcome::Unknown(message.clone()))
                                    })
                                    .collect(),
                                Some(message),
                            )
                        });
                progress.refused = refused;
                let changed = sender.sending.settle(&results);
                for (path, _, outcome) in &results {
                    if !changed.contains(path) {
                        progress.shortfall.record(outcome);
                    }
                }
                if !changed.is_empty() {
                    progress.queue.push_front((!viewed, changed));
                }
                Some((
                    Action::ViewedApplied {
                        sending: id,
                        number,
                        results,
                    },
                    progress,
                ))
            }
        });
        ActionTask::run(stream, |action| action)
    }

    /// Notes that `path` was marked viewed at `now`, or as not viewed, which
    /// after a mark made here puts back what was known before that one.
    fn note_mark(&mut self, path: &RepoPath, now: Option<&Arc<Version>>) {
        let viewed = now.is_some();
        let known = Before {
            viewed: !viewed,
            seen: self.seen.of(path).cloned(),
            updated: self.updated.contains(path),
        };
        let before = self.replaced.before.insert(path.clone(), known);
        self.know(
            path,
            before
                .filter(|before| !viewed && !before.viewed)
                .unwrap_or(Before {
                    viewed,
                    seen: now.cloned(),
                    updated: false,
                }),
        );
    }

    /// Puts back what was known of the files whose marks were refused.
    pub(super) fn put_back_refused(&mut self) {
        for path in std::mem::take(&mut self.replaced.refused) {
            if let Some(before) = self.replaced.before.remove(&path) {
                self.know(&path, before);
                self.cache_dirty = true;
            }
        }
    }

    fn know(&mut self, path: &RepoPath, Before { seen, updated, .. }: Before) {
        match &seen {
            Some(version) => self.seen.insert(path.clone(), version),
            None => self.seen.remove(path),
        };
        if updated {
            self.updated.insert(path.clone());
        } else {
            self.updated.remove(path);
        }
    }

    /// Shows GitHub's answers for the open review's marks. The task that
    /// brought them has already seen to marks changed since.
    pub(super) fn viewed_applied(
        &mut self,
        sending: u64,
        number: u64,
        results: Vec<(RepoPath, bool, ViewedOutcome)>,
    ) {
        if sending != self.viewed.id() {
            if let Some(left) =
                (self.left_viewed.iter_mut()).find(|left| left.sending.id == sending)
            {
                let refused = results.iter().filter(|(path, _, outcome)| {
                    matches!(outcome, ViewedOutcome::NotApplied(_))
                        && left.sending.wanted(path).is_none()
                });
                left.replaced
                    .refused
                    .extend(refused.map(|(path, ..)| path.clone()));
            }
            // Several are summed up once all of them are answered.
            if let [(path, sent, ViewedOutcome::NotApplied(message))] = &results[..] {
                let said = refused_mark(path, *sent, message);
                self.refused_since(number, Pressed::Mark(path.clone(), *sent), said);
            }
            return;
        }
        let reading = self.refreshing || self.load == LoadState::Loading || self.pages.loading;
        let mut shortfall = ViewedShortfall::default();
        let total = results.len();
        for (path, sent, outcome) in results {
            self.pages.revalidate.remove(&path);
            let index = self.file_index(&path);
            let (viewed, sync) = if let Some(wanted) = self.viewed.wanted(&path) {
                (wanted, ViewedSync::Pending)
            } else {
                shortfall.record(&outcome);
                match outcome {
                    ViewedOutcome::Applied => (sent, ViewedSync::Settled),
                    // The message may be a local refusal sent before GitHub
                    // was asked, so the notice names no actor.
                    ViewedOutcome::NotApplied(message) => {
                        if index.is_some_and(|index| self.files[index].viewed == sent) {
                            let said = refused_mark(&path, sent, &message);
                            self.keep_notice(Pressed::Mark(path.clone(), sent), said);
                        }
                        // The review can still be on its way after coming back.
                        self.replaced.refused.insert(path.clone());
                        if self.context.is_some() {
                            self.put_back_refused();
                        }
                        (!sent, ViewedSync::Settled)
                    }
                    ViewedOutcome::Unknown(message) => {
                        if index.is_some() {
                            self.notice = Some(format!(
                                "The viewed mark on {} could not be confirmed yet and is checked again shortly. {message}",
                                path.display()
                            ));
                        }
                        (sent, ViewedSync::Unverified)
                    }
                }
            };
            if let Some(index) = index {
                let file = &mut self.files[index];
                file.viewed = viewed;
                file.sync = sync;
            }
            if reading {
                self.viewed_after_load.insert(path, (viewed, sync));
            }
        }
        if total > 1 {
            self.report_shortfall(&shortfall, total);
        }
        self.cache_dirty = true;
    }

    /// Says what a change of several marks couldn't do, if anything. What
    /// could only not be confirmed is answered by the next read.
    pub(super) fn report_shortfall(&mut self, shortfall: &ViewedShortfall, total: usize) {
        if shortfall.refused > 0 {
            self.keep_notice(Pressed::Marks, shortfall.summary(total));
        } else if !shortfall.is_empty() {
            self.notice = Some(shortfall.summary(total));
        }
    }

    /// Notes what GitHub just said of `files`: which changed after they were
    /// marked viewed, and what was seen of those that are.
    pub(super) fn read_marks(
        &mut self,
        files: &[crate::github::PullRequestFile],
        range: &PullRequestRange,
    ) {
        let now = Arc::new(Version::of(range));
        for file in files {
            let Ok(path) = RepoPath::parse(&file.path) else {
                continue;
            };
            // What the person did since says more than a read that may have
            // been on its way by then.
            if self.viewed.wanted(&path).is_some() || self.viewed_after_load.contains_key(&path) {
                continue;
            }
            match file.viewer_viewed_state {
                FileViewedState::Viewed => {
                    let marked_again = self.updated.remove(&path);
                    // Just after a push GitHub can still say viewed of a file
                    // that has changed, so what was seen of it stands.
                    if marked_again || self.seen.of(&path).is_none() {
                        self.cache_dirty |= self.seen.insert(path, &now);
                    }
                }
                FileViewedState::Dismissed => {
                    if self.seen.of(&path) == Some(&now) {
                        // It wasn't this version, whichever it was.
                        self.cache_dirty |= self.seen.remove(&path);
                    }
                    self.updated.insert(path);
                }
                FileViewedState::Unknown => {
                    self.updated.remove(&path);
                }
                FileViewedState::Unviewed => {
                    // One marked again and then taken back here still changed
                    // since it was viewed.
                    if !self.updated.contains(&path) {
                        self.cache_dirty |= self.seen.remove(&path);
                    }
                }
            }
        }
    }

    /// Forgets what another account saw, and files no longer in the changes.
    pub(super) fn keep_seen_of(&mut self, viewer: &str) {
        self.seen.belong_to(viewer);
        if !self.seen.is_empty() {
            let listed: BTreeSet<&RepoPath> =
                self.files.iter().map(|file| &file.entry.path).collect();
            self.cache_dirty |= self.seen.retain(|path| listed.contains(path));
        }
    }

    /// Sees to it that `range` is compared with what was seen before, the file
    /// being read first.
    pub(super) fn plan_comparisons(&mut self, range: &PullRequestRange) {
        let reading = self
            .selected
            .as_ref()
            .or(self.restore_selection.as_ref())
            .and_then(|path| self.seen.of(path))
            .map(|version| (**version).clone());
        let mut versions = self.seen.versions();
        if let Some(reading) = reading {
            versions.retain(|version| *version != reading);
            versions.insert(0, reading);
        }
        self.comparisons.plan(&Version::of(range), versions);
    }

    /// Starts the comparisons planned. They come after the review itself, which
    /// can be read without them.
    pub(super) fn start_comparisons(&mut self) -> ActionTask {
        let planned = std::mem::take(&mut self.comparisons.planned);
        let (Some(target), Some(range)) = (&self.target, &self.range) else {
            return ActionTask::none();
        };
        let comparisons = self.comparisons.id;
        let tasks: Vec<_> = planned
            .into_iter()
            .filter_map(|seen| {
                let cancellation = self.comparisons.running.get(&seen)?.clone();
                let git = self.git.clone();
                let worktree = target.worktree.clone();
                let now = Version::of(range);
                Some(ActionTask::perform(
                    async move {
                        let read = tokio::task::spawn_blocking({
                            let seen = seen.clone();
                            let cancellation = cancellation.clone();
                            move || compare(git.as_ref(), &worktree, &seen, &now, &cancellation)
                        });
                        let read = tokio::time::timeout(COMPARE_WITHIN, read).await;
                        if read.is_err() {
                            cancellation.cancel();
                        }
                        let compared = read.ok().and_then(Result::ok).and_then(Result::ok);
                        Action::Compared {
                            comparisons,
                            seen,
                            compared: compared.map(Arc::new),
                        }
                    },
                    |action| action,
                ))
            })
            .collect();
        ActionTask::batch(tasks)
    }

    pub(super) fn compared(
        &mut self,
        comparisons: u64,
        seen: Version,
        compared: Option<Arc<Compared>>,
    ) {
        if comparisons != self.comparisons.id || self.comparisons.running.remove(&seen).is_none() {
            return;
        }
        let Some(range) = &self.range else {
            return;
        };
        if let Some(compared) = compared {
            let base_changed: BTreeSet<&RepoPath> = if compared.base.is_empty() {
                BTreeSet::new()
            } else {
                self.files
                    .iter()
                    .filter(|file| compared.base_changed(&file.entry))
                    .map(|file| &file.entry.path)
                    .collect()
            };
            // A file that is as it was then has been seen as it is now.
            let same: Vec<RepoPath> = self
                .seen
                .files
                .iter()
                .filter(|(path, version)| {
                    ***version == seen
                        && !compared.head.contains(*path)
                        && !compared.base.contains(*path)
                        && !base_changed.contains(*path)
                        && !self.updated.contains(*path)
                })
                .map(|(path, _)| path.clone())
                .collect();
            let now = Arc::new(Version::of(range));
            for path in same {
                self.cache_dirty |= self.seen.insert(path, &now);
            }
            self.comparisons.known.insert(seen, compared);
        } else {
            *self.comparisons.failed.entry(seen).or_default() += 1;
        }
    }

    /// Opens the selected file if it waits for nothing any more.
    pub(super) fn open_if_known(&mut self) {
        if self.opening_waits
            && let Some(index) = self
                .selected
                .as_ref()
                .and_then(|path| self.file_index(path))
        {
            self.open_when_compared(index);
        }
    }

    /// Whether GitHub is still to say if `file`, viewed at another version,
    /// changed since: past the first files it says so page by page.
    fn awaits_mark(&self, file: &ReviewFile) -> bool {
        let (Some(target), Some(range)) = (&self.target, &self.range) else {
            return false;
        };
        !self.mark_wait.over
            && file.sync == ViewedSync::Unknown
            && self
                .seen
                .of(&file.entry.path)
                .is_some_and(|seen| **seen != Version::of(range))
            && self.pages.cursor.is_some()
            && self.pages.error.is_none()
            && (self.pages.loading
                || self
                    .api
                    .polling_ready(&target.repository.authority(), false))
    }

    /// Starts the time a file has to wait for its mark, where one just began.
    pub(super) fn limit_mark_wait(&mut self) -> ActionTask {
        let waits = self.opening_waits
            && self
                .selected
                .as_ref()
                .and_then(|path| self.file_index(path))
                .is_some_and(|index| self.awaits_mark(&self.files[index]));
        if !waits || self.mark_wait.running {
            self.mark_wait.running = waits;
            return ActionTask::none();
        }
        self.mark_wait.running = true;
        self.mark_wait.id += 1;
        let wait = self.mark_wait.id;
        ActionTask::perform(
            async move {
                tokio::time::sleep(COMPARE_WITHIN).await;
                Action::MarkOverdue(wait)
            },
            |action| action,
        )
    }

    /// Has the file whose wait this was open without its mark.
    pub(super) fn mark_overdue(&mut self, wait: u64) {
        if self.mark_wait.running && self.mark_wait.id == wait {
            self.mark_wait.over = true;
        }
    }

    /// Opens the selected file without having been asked to, as after a push.
    /// It waits to know what changed since the file was viewed, rather than
    /// showing the one comparison and then the other.
    pub(super) fn open_when_compared(&mut self, index: usize) {
        let file = &self.files[index];
        let path = &file.entry.path;
        let compares = || {
            self.updated_since_viewed(file)
                && self
                    .seen
                    .of(path)
                    .is_some_and(|seen| self.comparisons.running.contains_key(&**seen))
        };
        let waits = !self.show_whole.contains(path)
            && !self.writes_on_old_line_of(path)
            && (self.awaits_mark(file) || compares());
        if waits {
            self.opening_waits = true;
        } else {
            self.emit_open(index);
        }
    }

    /// The head `file` was viewed at, where what it changed since can be shown
    /// by itself: the base hasn't changed the file too, and no comment is
    /// being written on a line only the whole changes have.
    pub(super) fn viewed_head(&self, file: &ReviewFile) -> Option<&Oid> {
        if !self.updated_since_viewed(file) || self.writes_on_old_line_of(&file.entry.path) {
            return None;
        }
        let seen = self.seen.of(&file.entry.path)?;
        self.comparisons
            .shows(seen, &file.entry)
            .then_some(&seen.head)
    }

    /// Whether `basis` compares the head under review, whose lines can take a
    /// comment.
    pub fn is_current(&self, basis: &DiffBasis) -> bool {
        self.range.as_ref().is_some_and(|range| match basis {
            DiffBasis::PullRequestSince { number, head, .. } => {
                *number == range.number && *head == range.head
            }
            _ => *basis == range.basis(),
        })
    }

    /// Which part of the changes in `path` a viewer comparing `basis` shows,
    /// where the file was viewed before or `basis` is an earlier one.
    pub fn shown_part(&self, path: &Path, basis: &DiffBasis) -> Option<ShownPart> {
        let (DiffBasis::PullRequest { number, .. } | DiffBasis::PullRequestSince { number, .. }) =
            basis
        else {
            return None;
        };
        if *number != self.range.as_ref()?.number {
            return None;
        }
        let file = self
            .files
            .iter()
            .find(|file| file.entry.path.as_path() == path)?;
        if !self.is_current(basis) {
            return if !self.opening_waits {
                Some(ShownPart::Earlier)
            } else if self.selected.as_ref() == Some(&file.entry.path) {
                Some(ShownPart::Comparing)
            } else {
                None
            };
        }
        if matches!(basis, DiffBasis::PullRequestSince { .. }) {
            return Some(ShownPart::SinceViewed);
        }
        if !self.updated_since_viewed(file) {
            return None;
        }
        if self.viewed_head(file).is_some() {
            return Some(ShownPart::Whole);
        }
        self.why_only_whole(file).map(ShownPart::OnlyWhole)
    }

    /// Why what is new in `file` can't be shown by itself, once that is known.
    fn why_only_whole(&self, file: &ReviewFile) -> Option<&'static str> {
        const UNKNOWN: &str = "Changed since you viewed it. These are all of its changes.";
        let Some(seen) = self.seen.of(&file.entry.path) else {
            return Some(UNKNOWN);
        };
        if let Some(compared) = self.comparisons.known.get(&**seen) {
            return if compared.base_changed(&file.entry) {
                Some(
                    "Changed since you viewed it, by the base branch too. These are all of its changes.",
                )
            } else if compared.head.contains(&file.entry.path) {
                // Without the comment being written on an old line it can.
                self.writes_on_old_line_of(&file.entry.path).then_some(
                    "Changed since you viewed it. Your comment is on a line that only all of its changes have.",
                )
            } else {
                Some(UNKNOWN)
            };
        }
        if self.comparisons.failed.contains_key(&**seen) {
            return Some(
                "Changed since you viewed it. The version you viewed can’t be read, so these are all of its changes.",
            );
        }
        (!self.comparisons.running.contains_key(&**seen)).then_some(UNKNOWN)
    }

    /// Whether `file` changed after it was marked viewed and hasn't been
    /// marked again.
    pub(super) fn updated_since_viewed(&self, file: &ReviewFile) -> bool {
        !file.viewed && self.updated.contains(&file.entry.path)
    }

    /// How many files have to be looked at again, if any do.
    pub(super) fn updated_notice(&self) -> Option<String> {
        let updated = self
            .files
            .iter()
            .filter(|file| self.updated_since_viewed(file))
            .count();
        match updated {
            0 => None,
            1 => Some("1 file changed since you viewed it".to_owned()),
            _ => Some(format!("{updated} files changed since you viewed them")),
        }
    }

    /// Lets the marks still on their way finish without the review.
    pub(super) fn leave_viewed(&mut self) {
        let settled = |sending: &Sending, replaced: &Replaced| {
            sending.is_idle() && replaced.refused.is_empty()
        };
        self.left_viewed
            .retain(|left| !settled(&left.sending, &left.replaced));
        let sending = std::mem::take(&mut self.viewed);
        let replaced = std::mem::take(&mut self.replaced);
        if let Some(target) = &self.target
            && !settled(&sending, &replaced)
        {
            self.left_viewed.push(Left {
                repository: target.repository.clone(),
                number: target.pull_request.number,
                sending,
                replaced,
            });
        }
        self.viewed_after_load.clear();
    }

    /// Says that marks were refused which the review no longer shows: here if
    /// the pull request is still open and only changed since, and through the
    /// shell if it was left. One that may have landed is read again with the
    /// review.
    pub(super) fn refused_since(&mut self, number: u64, pressed: Pressed, said: String) {
        let open = self.target.as_ref();
        if open.is_some_and(|target| target.pull_request.number == number) {
            self.keep_notice(pressed, said);
        } else {
            self.effects
                .push(Effect::Refused(refused_in(number, &said)));
        }
    }

    /// Takes back the marks still on their way for the review being opened.
    pub(super) fn return_to_viewed(&mut self) {
        if let Some(target) = &self.target
            && let Some(index) = self.left_viewed.iter().position(|left| {
                left.repository.same_repository(&target.repository)
                    && left.number == target.pull_request.number
            })
        {
            let left = self.left_viewed.swap_remove(index);
            self.viewed = left.sending;
            self.replaced = left.replaced;
        }
    }

    /// Drops marks made on another revision or as another account, once
    /// `revision` is the one under review.
    pub(super) fn keep_viewed_of(&mut self, revision: Revision) {
        if !self.viewed.is_of(&revision) {
            self.viewed.cancel();
            self.viewed = Sending::of(revision);
            self.replaced = Replaced::default();
            self.viewed_after_load.clear();
        }
    }
}

impl Action {
    /// What to say of the marks this answer refused, for a shell whose pane
    /// closed before the answer came.
    pub fn refused_marks(&self) -> Option<String> {
        let (number, said) = match self {
            Self::ViewedApplied {
                number, results, ..
            } => {
                // Several are summed up once all of them are answered.
                let [(path, sent, ViewedOutcome::NotApplied(message))] = &results[..] else {
                    return None;
                };
                (number, refused_mark(path, *sent, message))
            }
            Self::ViewedBatchSummary {
                number,
                shortfall,
                total,
                ..
            } if shortfall.refused > 0 => (number, shortfall.summary(*total)),
            _ => return None,
        };
        Some(refused_in(*number, &said))
    }
}

/// `said` of pull request `number`, where that isn't the one on show.
fn refused_in(number: u64, said: &str) -> String {
    format!("Pull request #{number}: {said}")
}

fn refused_mark(path: &RepoPath, viewed: bool, message: &str) -> String {
    format!(
        "Could not mark {} as {}. {message}",
        path.display(),
        if viewed { "viewed" } else { "not viewed" }
    )
}

#[cfg(test)]
mod tests {
    use super::super::{checkout_ui::test_support::git, test_support::*, tests::open_with};
    use super::*;
    use cosmic::iced::widget::text_editor;

    fn oid(digit: &str) -> Oid {
        Oid::parse(digit.repeat(40)).unwrap()
    }

    fn marked(name: &str, state: FileViewedState) -> crate::github::PullRequestFile {
        crate::github::PullRequestFile {
            viewer_viewed_state: state,
            ..remote_file(name, false)
        }
    }

    /// Pull request 1 at `head` with these files.
    fn at(head: &str, files: &[(&str, FileViewedState)]) -> Loaded {
        let mut loaded = loaded(
            files
                .iter()
                .map(|(name, _)| entry(name, ChangeKind::Modified))
                .collect(),
            files
                .iter()
                .map(|(name, state)| marked(name, *state))
                .collect(),
        );
        loaded.context.head_oid = head.repeat(40);
        loaded.pull_request.head_ref_oid = head.repeat(40);
        loaded.range.head = oid(head);
        loaded
    }

    /// Loads it once more after a push, which changed `changed` since `a` and
    /// the base `based`.
    fn push(
        state: &mut State,
        files: &[(&str, FileViewedState)],
        changed: &[&str],
        based: &[&str],
    ) {
        finish_load(state, at("d", files));
        answer(state, Some((changed, based)));
    }

    /// Git's answer to every comparison under way.
    fn answer(state: &mut State, compared: Option<(&[&str], &[&str])>) {
        let paths = |names: &[&str]| names.iter().map(|name| path(name)).collect();
        for seen in state
            .comparisons
            .running
            .keys()
            .cloned()
            .collect::<Vec<_>>()
        {
            drop(state.update(Action::Compared {
                comparisons: state.comparisons.id,
                seen,
                compared: compared.map(|(head, base)| {
                    Arc::new(Compared {
                        head: paths(head),
                        base: paths(base),
                    })
                }),
            }));
        }
    }

    /// The head the diff that opened last starts from, where it is one the
    /// file was viewed at; `None` where it is all of the changes.
    fn opened_since(state: &mut State) -> Option<Oid> {
        let effects = state.take_effects();
        let Some(Effect::OpenFile {
            basis, old_path, ..
        }) = effects.last()
        else {
            panic!("a file opens: {effects:?}");
        };
        match basis {
            DiffBasis::PullRequestSince {
                number: 1,
                head,
                viewed,
            } => {
                assert_eq!(*head, oid("d"));
                assert_eq!(*old_path, None);
                Some(viewed.clone())
            }
            DiffBasis::PullRequest { .. } => None,
            basis => panic!("not the pull request's: {basis:?}"),
        }
    }

    fn select(state: &mut State, name: &str) -> Option<Oid> {
        drop(state.update(Action::SelectFile(path(name))));
        opened_since(state)
    }

    use FileViewedState::{Dismissed, Unviewed, Viewed};

    #[test]
    fn a_file_changed_since_it_was_viewed_opens_on_what_changed() {
        let (mut state, _) = state();
        open_with(&mut state, at("a", &[("a.rs", Viewed), ("b.rs", Viewed)]));
        assert_eq!(select(&mut state, "a.rs"), None);
        push(
            &mut state,
            &[("a.rs", Dismissed), ("b.rs", Viewed)],
            &["a.rs"],
            &[],
        );
        assert_eq!(
            opened_since(&mut state),
            Some(oid("a")),
            "the file being read follows the push"
        );
        let shown = |state: &State, basis: &DiffBasis| state.shown_part(Path::new("a.rs"), basis);
        let whole = state.range.as_ref().unwrap().basis();
        let since = DiffBasis::PullRequestSince {
            number: 1,
            head: oid("d"),
            viewed: oid("a"),
        };
        assert_eq!(shown(&state, &since), Some(ShownPart::SinceViewed));

        let show = |state: &mut State, whole| {
            drop(state.update(Action::ShowWhole {
                path: path("a.rs"),
                whole,
            }));
            opened_since(state)
        };
        assert_eq!(show(&mut state, true), None);
        assert_eq!(shown(&state, &whole), Some(ShownPart::Whole));
        assert_eq!(select(&mut state, "b.rs"), None, "it is as it was");
        assert_eq!(select(&mut state, "a.rs"), None, "as it was left");
        assert_eq!(show(&mut state, false), Some(oid("a")));

        // Viewed again, it still says what is on the screen, and there is
        // nothing more to offer once that is all of the changes. The next push
        // starts over.
        drop(state.update(Action::ToggleViewed(path("a.rs"))));
        assert_eq!(shown(&state, &since), Some(ShownPart::SinceViewed));
        assert_eq!(show(&mut state, true), None);
        assert_eq!(shown(&state, &whole), None);
        drop(state.update(Action::ToggleViewed(path("a.rs"))));
        assert_eq!(shown(&state, &whole), Some(ShownPart::Whole));
        drop(state.update(Action::ToggleViewed(path("a.rs"))));
        assert!(state.show_whole.is_empty());
    }

    /// Going on from a file's last change opens the next as choosing it does:
    /// on what is new since it was viewed.
    #[test]
    fn a_step_to_the_next_file_shows_what_changed_since_it_was_viewed() {
        use crate::repository_widget::{RepositoryRuntime, test_support::finish_comparison};

        let card = crate::model::CardId::new();
        let mut runtime = RepositoryRuntime::new(crate::model::RepositoryView {
            project: crate::model::ProjectId::new(),
            repository: "/repo".into(),
            worktree: "/repo".into(),
            selected_file: None,
            reveal: None,
        });
        let (mut state, _) = state();
        open_with(&mut state, at("a", &[("a.rs", Unviewed), ("b.rs", Viewed)]));
        let files = [("a.rs", Unviewed), ("b.rs", Dismissed)];
        push(&mut state, &files, &["b.rs"], &[]);
        let _ = state.apply_action(card, Action::SelectFile(path("a.rs")), &mut runtime);
        finish_comparison(&mut runtime, "old\n", "new\n");
        let _ = state.apply_action(card, Action::NextChange, &mut runtime);
        assert_eq!(runtime.selected_path(), Some(Path::new("b.rs")));
        assert_eq!(
            *runtime.selected_diff_basis(),
            DiffBasis::PullRequestSince {
                number: 1,
                head: oid("d"),
                viewed: oid("a"),
            }
        );
    }

    #[test]
    fn changes_the_base_made_too_are_shown_whole() {
        for (changed, based) in [(&["a.rs"][..], &["a.rs"][..]), (&[][..], &[][..])] {
            let (mut state, _) = state();
            open_with(&mut state, at("a", &[("a.rs", Viewed)]));
            push(&mut state, &[("a.rs", Dismissed)], changed, based);
            assert_eq!(select(&mut state, "a.rs"), None, "{changed:?} {based:?}");
            let whole = state.range.as_ref().unwrap().basis();
            let Some(ShownPart::OnlyWhole(why)) = state.shown_part(Path::new("a.rs"), &whole)
            else {
                panic!("it says why");
            };
            assert_eq!(why.contains("base branch"), !based.is_empty(), "{why}");
        }
    }

    #[test]
    fn a_file_being_read_waits_for_the_comparison_and_one_asked_for_does_not() {
        let files = [("a.rs", Dismissed), ("b.rs", Unviewed)];
        let opened = || {
            let (mut state, _) = state();
            open_with(&mut state, at("a", &[("a.rs", Viewed), ("b.rs", Unviewed)]));
            select(&mut state, "a.rs");
            finish_load(&mut state, at("d", &files));
            assert!(state.take_effects().is_empty(), "it opens once, not twice");
            // Until then the version on the screen isn't the one to mark.
            let earlier = at("a", &[]).range.basis();
            assert_eq!(
                state.shown_part(Path::new("a.rs"), &earlier),
                Some(ShownPart::Comparing)
            );
            drop(state.update(Action::MarkViewedAndAdvance));
            assert_eq!(state.selected, Some(path("a.rs")));
            assert!(state.viewed.is_idle());
            state
        };
        let mut state = opened();
        assert_eq!(select(&mut state, "a.rs"), None);
        answer(&mut state, Some((&["a.rs"][..], &[][..])));
        assert!(state.take_effects().is_empty(), "it stays as it opened");
        let whole = state.range.as_ref().unwrap().basis();
        assert_eq!(
            state.shown_part(Path::new("a.rs"), &whole),
            Some(ShownPart::Whole)
        );

        // A device out of reach for a moment is asked again; a version Git no
        // longer has isn't for ever.
        let mut state = opened();
        answer(&mut state, None);
        assert_eq!(opened_since(&mut state), None);
        assert!(matches!(
            state.shown_part(Path::new("a.rs"), &whole),
            Some(ShownPart::OnlyWhole(why)) if why.contains("can’t be read")
        ));
        for asked in [true, true, false] {
            finish_load(&mut state, at("d", &files));
            assert_eq!(!state.comparisons.running.is_empty(), asked);
            answer(&mut state, None);
        }
    }

    #[test]
    fn a_file_waiting_to_open_is_not_marked_and_stops_waiting_when_it_goes() {
        let (mut state, _) = state();
        open_with(&mut state, at("a", &[("a.rs", Viewed), ("b.rs", Unviewed)]));
        select(&mut state, "a.rs");
        finish_load(
            &mut state,
            at("d", &[("a.rs", Dismissed), ("b.rs", Unviewed)]),
        );
        assert!(state.waits_to_open());
        drop(state.update(Action::ToggleViewed(path("a.rs"))));
        assert!(state.viewed.is_idle());
        assert!(!state.files[0].viewed);
        assert!(
            state
                .notice
                .as_ref()
                .is_some_and(|said| said.contains("still being read"))
        );
        drop(state.update(Action::ToggleViewed(path("b.rs"))));
        assert!(state.files[1].viewed, "another file can be marked");

        finish_load(&mut state, at("e", &[("b.rs", Unviewed)]));
        assert_eq!(state.selected, None);
        assert!(!state.waits_to_open());
        assert!(matches!(
            state.take_effects().as_slice(),
            [.., Effect::CloseFile]
        ));
    }

    #[test]
    fn another_account_does_not_keep_what_the_first_one_viewed_on_screen() {
        let (mut state, _) = state();
        open_with(&mut state, at("a", &[("a.rs", Viewed)]));
        push(&mut state, &[("a.rs", Dismissed)], &["a.rs"], &[]);
        assert_eq!(select(&mut state, "a.rs"), Some(oid("a")));
        let mut other = at("d", &[("a.rs", Unviewed)]);
        other.context.viewer = "other-account".into();
        finish_load(&mut state, other);
        assert_eq!(opened_since(&mut state), None);
        let whole = state.range.as_ref().unwrap().basis();
        assert_eq!(state.shown_part(Path::new("a.rs"), &whole), None);
    }

    #[test]
    fn a_comparison_gone_back_to_says_it_is_an_earlier_one() {
        let (mut state, _) = state();
        open_with(&mut state, at("a", &[("a.rs", Viewed)]));
        let whole = state.range.as_ref().unwrap().basis();
        assert!(state.is_current(&whole));
        push(&mut state, &[("a.rs", Dismissed)], &["a.rs"], &[]);
        let since = |head: &str| DiffBasis::PullRequestSince {
            number: 1,
            head: oid(head),
            viewed: oid("a"),
        };
        assert!(state.is_current(&since("d")));
        for earlier in [whole, since("b")] {
            assert!(!state.is_current(&earlier));
            assert_eq!(
                state.shown_part(Path::new("a.rs"), &earlier),
                Some(ShownPart::Earlier)
            );
        }
    }

    #[test]
    fn a_mark_made_here_remembers_the_version_it_was_made_on() {
        let push = |state: &mut State| {
            push(state, &[("a.rs", Dismissed)], &["a.rs"], &[]);
            select(state, "a.rs")
        };
        let mark = |state: &mut State, viewed| {
            drop(state.update(Action::ToggleViewed(path("a.rs"))));
            let answer = viewed_answer(state, vec![(path("a.rs"), viewed, ViewedOutcome::Applied)]);
            drop(state.update(answer));
        };
        let (mut state, _) = state();
        open_with(&mut state, at("a", &[("a.rs", Unviewed)]));
        mark(&mut state, true);
        assert_eq!(push(&mut state), Some(oid("a")));

        let (mut state, _) = super::super::test_support::state();
        open_with(&mut state, at("a", &[("a.rs", Viewed)]));
        mark(&mut state, false);
        assert_eq!(push(&mut state), None, "taken back");
    }

    /// GitHub's answer can come after the review was left.
    #[test]
    fn a_mark_is_kept_from_the_press_and_put_back_when_refused_or_undone() {
        let (mut state, _) = state();
        open_with(&mut state, at("a", &[("a.rs", Viewed)]));
        push(&mut state, &[("a.rs", Dismissed)], &["a.rs"], &[]);
        let toggle = |state: &mut State| drop(state.update(Action::ToggleViewed(path("a.rs"))));
        let seen = |state: &State| state.snapshot().unwrap().viewed_at[0].head.clone();

        toggle(&mut state);
        assert_eq!(seen(&state), oid("d"));
        toggle(&mut state);
        assert_eq!(seen(&state), oid("a"), "marked by mistake");
        assert_eq!(select(&mut state, "a.rs"), Some(oid("a")));

        toggle(&mut state);
        let refused = ViewedOutcome::NotApplied("GitHub refused.".into());
        let answer = viewed_answer(&state, vec![(path("a.rs"), true, refused)]);
        drop(state.update(answer));
        assert_eq!(seen(&state), oid("a"));
        assert_eq!(select(&mut state, "a.rs"), Some(oid("a")));

        // GitHub says of one marked again and taken back only that it isn't
        // viewed.
        let range = state.range.clone().unwrap();
        state.read_marks(&[marked("a.rs", Unviewed)], &range);
        assert_eq!(select(&mut state, "a.rs"), Some(oid("a")));
    }

    /// The review can have been left when GitHub refuses, or be on its way
    /// again.
    #[test]
    fn a_mark_refused_after_leaving_puts_back_the_version_viewed() {
        for returned in [false, true] {
            let (mut state, _) = state();
            open_with(&mut state, at("a", &[("a.rs", Viewed)]));
            push(&mut state, &[("a.rs", Dismissed)], &["a.rs"], &[]);
            drop(state.update(Action::ToggleViewed(path("a.rs"))));
            let kept = state.snapshot().unwrap();
            let sending = state.viewed.clone();
            let results = vec![(
                path("a.rs"),
                true,
                ViewedOutcome::NotApplied("GitHub refused.".into()),
            )];
            let again = |state: &mut State| {
                let mut target = target(1);
                Arc::make_mut(&mut target.pull_request).head_ref_oid = "d".repeat(40);
                drop(state.update(Action::Open(target)));
            };

            drop(state.update(Action::Open(target(2))));
            if returned {
                again(&mut state);
            }
            sending.settle(&results);
            drop(state.update(Action::ViewedApplied {
                sending: sending.id(),
                number: 1,
                results,
            }));
            if !returned {
                again(&mut state);
            }
            state.adopt_cache(kept);
            finish_load(&mut state, at("d", &[("a.rs", Dismissed)]));
            answer(&mut state, Some((&["a.rs"][..], &[][..])));
            let since = select(&mut state, "a.rs");
            assert_eq!(since, Some(oid("a")), "returned: {returned}");
        }
    }

    /// The rows from before a push stay until the new ones are read.
    #[test]
    fn a_version_not_on_screen_yet_is_not_marked() {
        use crate::repository_widget::{RepositoryRuntime, test_support::finish_comparison};

        let card = crate::model::CardId::new();
        let mut runtime = RepositoryRuntime::new(crate::model::RepositoryView {
            project: crate::model::ProjectId::new(),
            repository: "/repo".into(),
            worktree: "/repo".into(),
            selected_file: None,
            reveal: None,
        });
        let (mut state, _) = state();
        let files = [("src/a.rs", Unviewed), ("src/b.rs", Unviewed)];
        open_with(&mut state, at("a", &files));
        let shown = path("src/a.rs");
        let _ = state.apply_action(card, Action::SelectFile(shown.clone()), &mut runtime);
        finish_comparison(&mut runtime, "old\n", "new\n");
        finish_load(&mut state, at("d", &files));
        let _ = state.apply_repository_effects(card, &mut runtime);
        assert!(runtime.shows_earlier_rows());

        let toggle = Action::ToggleViewed(shown.clone());
        for mark in [
            Action::MarkViewedAndAdvance,
            state.fenced(toggle.clone()),
            Action::SetDirectoryViewed {
                directory: path("src"),
                viewed: true,
            },
        ] {
            state.notice = None;
            let _ = state.apply_action(card, mark, &mut runtime);
            assert!(state.viewed.is_idle());
            assert_eq!(state.selected.as_ref(), Some(&shown));
            assert_eq!(state.notice.as_deref(), Some(STILL_READ));
        }
        drop(state.changes_read(card, &runtime));
        assert_eq!(state.notice.as_deref(), Some(STILL_READ));
        let other = Action::ToggleViewed(path("src/b.rs"));
        let _ = state.apply_action(card, other, &mut runtime);
        assert_eq!(state.progress().0, 1, "another file can be marked");

        state.notice = Some(STILL_READ.into());
        finish_comparison(&mut runtime, "old\n", "newer\n");
        drop(state.changes_read(card, &runtime));
        assert_eq!(state.notice, None);
        let _ = state.apply_action(card, toggle, &mut runtime);
        assert_eq!(state.progress().0, 2);
    }

    /// Version `head`, in which GitHub gives the mark of `z.rs` on a later page.
    fn paged(head: &str) -> Loaded {
        let mut loaded = at(head, &[("a.rs", Unviewed)]);
        loaded.entries.push(entry("z.rs", ChangeKind::Modified));
        loaded.next_file_cursor = Some("page-2".into());
        loaded
    }

    /// A page that never comes doesn't keep the file closed, and the time one
    /// file had says nothing of the next one's.
    #[test]
    fn a_file_waits_only_so_long_for_its_mark() {
        let (mut state, _) = state();
        open_with(&mut state, paged("a"));
        select(&mut state, "z.rs");
        page(&mut state, Some(Viewed));
        finish_load(&mut state, paged("d"));
        assert!(state.waits_to_open());
        let first = state.mark_wait.id;
        select(&mut state, "a.rs");
        drop(state.update(Action::MarkOverdue(first)));
        assert!(state.take_effects().is_empty(), "it was left");

        state.go_on_to_file(path("z.rs"));
        drop(state.update(Action::DismissNotice));
        assert!(state.waits_to_open());
        let second = state.mark_wait.id;
        assert_ne!(second, first);
        drop(state.update(Action::MarkOverdue(first)));
        assert!(state.waits_to_open());
        drop(state.update(Action::MarkOverdue(second)));
        assert!(!state.waits_to_open());
        assert_eq!(opened_since(&mut state), None, "on all of its changes");
        page(&mut state, Some(Dismissed));
        assert!(state.take_effects().is_empty(), "it stays as it opened");
    }

    /// GitHub's answer to the page with `z.rs` on it.
    fn page(state: &mut State, mark: Option<FileViewedState>) {
        assert!(state.pages.loading);
        let context = state.context.as_ref().unwrap();
        let page = mark.map(|mark| {
            Arc::new(crate::github::PullRequestFilePage {
                files: vec![marked("z.rs", mark)],
                next_cursor: None,
                viewer: context.viewer.clone(),
                pull_request_id: context.pull_request_id.clone(),
                head_oid: context.head_oid.clone(),
                base_oid: context.base_oid.clone(),
            })
        });
        drop(
            state.update(Action::FilePage(file_pages::PageAction::Loaded {
                generation: state.generation,
                load: state.load_generation,
                cursor: "page-2".into(),
                result: page.ok_or_else(|| "The connection was lost.".to_owned()),
            })),
        );
    }

    #[test]
    fn a_file_on_a_later_page_waits_for_its_mark_after_a_push() {
        for (mark, since) in [(Some(Dismissed), Some(oid("a"))), (None, None)] {
            let (mut state, _) = state();
            open_with(&mut state, paged("a"));
            assert_eq!(select(&mut state, "z.rs"), None);
            page(&mut state, Some(Viewed));

            finish_load(&mut state, paged("d"));
            assert!(state.waits_to_open());
            assert!(state.take_effects().is_empty(), "it opens once, not twice");
            page(&mut state, mark);
            if mark.is_some() {
                assert!(state.waits_to_open(), "for what changed in it");
                answer(&mut state, Some((&["z.rs"][..], &[][..])));
            }
            assert_eq!(opened_since(&mut state), since);
            assert!(!state.waits_to_open());
        }
    }

    /// The page was asked for before the mark was made.
    #[test]
    fn a_page_read_during_a_mark_leaves_the_version_viewed() {
        let (mut state, _) = state();
        open_with(&mut state, paged("a"));
        select(&mut state, "z.rs");
        page(&mut state, Some(Unviewed));
        finish_load(&mut state, paged("a"));
        assert!(state.pages.loading, "its mark is read again");
        drop(state.update(Action::ToggleViewed(path("z.rs"))));
        let applied = vec![(path("z.rs"), true, ViewedOutcome::Applied)];
        let answer = viewed_answer(&state, applied);
        drop(state.update(answer));
        page(&mut state, Some(Unviewed));
        assert_eq!(state.progress().0, 1);
        let now = Version::of(state.range.as_ref().unwrap());
        assert_eq!(state.seen.of(&path("z.rs")).map(|seen| &**seen), Some(&now));
    }

    #[test]
    fn an_updated_file_opens_on_what_changed_from_the_cache_too() {
        let (mut state, _) = state();
        open_with(&mut state, at("a", &[("a.rs", Viewed)]));
        push(&mut state, &[("a.rs", Dismissed)], &["a.rs"], &[]);
        select(&mut state, "a.rs");
        let kept = state.snapshot().unwrap();
        kept.validate().unwrap();

        let (mut state, _) = super::super::test_support::state();
        let mut target = target(1);
        Arc::make_mut(&mut target.pull_request).head_ref_oid = "d".repeat(40);
        drop(state.update(Action::Open(target)));
        drop(state.take_effects());
        let generation = state.generation;
        state.cache_loading = true;
        drop(state.update(Action::Cached {
            generation,
            result: Ok(Some(Arc::new(kept))),
        }));
        answer(&mut state, Some((&["a.rs"][..], &[][..])));
        assert_eq!(opened_since(&mut state), Some(oid("a")));
        // GitHub's answer for the same version asks Git nothing again.
        finish_load(&mut state, at("d", &[("a.rs", Dismissed)]));
        assert!(state.comparisons.running.is_empty());
        assert!(state.take_effects().is_empty(), "it stays as it opened");
    }

    #[test]
    fn what_was_viewed_survives_reopening_after_a_push_for_the_same_account() {
        let (mut state, _) = state();
        open_with(&mut state, at("a", &[("a.rs", Viewed)]));
        let kept = state.snapshot().unwrap();
        kept.validate().unwrap();
        for (viewer, since) in [("me", Some(oid("a"))), ("someone-else", None)] {
            let (mut state, _) = super::super::test_support::state();
            let mut target = target(1);
            Arc::make_mut(&mut target.pull_request).head_ref_oid = "d".repeat(40);
            drop(state.update(Action::Open(target)));
            state.adopt_cache(kept.clone());
            let mut next = at("d", &[("a.rs", Dismissed)]);
            next.context.viewer = viewer.into();
            finish_load(&mut state, next);
            answer(&mut state, Some((&["a.rs"][..], &[][..])));
            assert_eq!(select(&mut state, "a.rs"), since, "{viewer}");
        }
    }

    /// GitHub takes a moment to unmark files after a push.
    #[test]
    fn a_mark_github_has_yet_to_take_back_keeps_the_version_viewed() {
        let (mut state, _) = state();
        open_with(&mut state, at("a", &[("a.rs", Viewed)]));
        push(&mut state, &[("a.rs", Viewed)], &["a.rs"], &[]);
        assert_eq!(select(&mut state, "a.rs"), None);
        push(&mut state, &[("a.rs", Dismissed)], &["a.rs"], &[]);
        assert_eq!(select(&mut state, "a.rs"), Some(oid("a")));
        // Marked on GitHub's own page since, it was seen as it is now.
        push(&mut state, &[("a.rs", Viewed)], &["a.rs"], &[]);
        assert_eq!(
            state.seen.versions(),
            [Version {
                head: oid("d"),
                merge_base: oid("c"),
            }]
        );
    }

    #[test]
    fn a_comment_on_an_old_line_keeps_all_of_the_changes() {
        use discussion_ui::Action as Discussion;
        let (mut state, _) = state();
        open_with(&mut state, at("a", &[("a.rs", Viewed), ("b.rs", Unviewed)]));
        assert_eq!(select(&mut state, "a.rs"), None);
        let line = |file: &str, side| {
            Discussion::Begin(discussion::Anchor {
                path: file.into(),
                side,
                start_line: 3,
                line: 3,
            })
        };
        let begin = state.review_action(line("a.rs", crate::github::ReviewDiffSide::Left));
        drop(state.update(begin));
        let write = state.review_action(Discussion::Composer(text_editor::Action::Edit(
            text_editor::Edit::Insert('?'),
        )));
        drop(state.update(write));
        push(
            &mut state,
            &[("a.rs", Dismissed), ("b.rs", Unviewed)],
            &["a.rs"],
            &[],
        );
        assert_eq!(opened_since(&mut state), None);

        // Nor does a line of another file take what is written.
        assert_eq!(select(&mut state, "b.rs"), None);
        let begin = state.review_action(line("b.rs", crate::github::ReviewDiffSide::Right));
        drop(state.update(begin));
        assert_eq!(state.draft_path(), Some("a.rs"));
        assert_eq!(
            state.notice.as_deref(),
            Some("Save or cancel the open comment first.")
        );

        // Unless a push took its file away, which leaves it no line there.
        finish_load(&mut state, at("e", &[("b.rs", Unviewed)]));
        let begin = state.review_action(line("b.rs", crate::github::ReviewDiffSide::Right));
        drop(state.update(begin));
        assert_eq!(state.draft_path(), Some("b.rs"));
    }

    #[test]
    fn the_next_file_after_a_mark_is_one_not_viewed_yet() {
        let (mut state, _) = state();
        open_with(
            &mut state,
            at(
                "a",
                &[("a.rs", Unviewed), ("b.rs", Viewed), ("c.rs", Unviewed)],
            ),
        );
        select(&mut state, "a.rs");
        drop(state.update(Action::MarkViewedAndAdvance));
        assert_eq!(state.selected, Some(path("c.rs")));
        // On a viewed file it only goes on.
        select(&mut state, "b.rs");
        drop(state.update(Action::MarkViewedAndAdvance));
        assert_eq!(state.selected, Some(path("c.rs")));
        assert!(state.files[1].viewed);
        drop(state.update(Action::MarkViewedAndAdvance));
        assert_eq!(state.progress(), (3, 3));
        assert_eq!(state.selected, Some(path("c.rs")), "nothing is left");
        assert_eq!(state.notice.as_deref(), Some("Every file is viewed."));
    }

    #[test]
    fn versions_are_compared_by_what_each_side_changed() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        git(root, &["init", "--quiet", "--initial-branch=main"]);
        git(root, &["config", "user.name", "Fixture"]);
        git(root, &["config", "user.email", "fixture@example.invalid"]);
        let commit = |files: &[(&str, &str)]| {
            for (name, text) in files {
                std::fs::write(root.join(name), text).unwrap();
            }
            git(root, &["add", "--all"]);
            git(root, &["commit", "--quiet", "--message", "Change"]);
            Oid::parse(git(root, &["rev-parse", "HEAD"])).unwrap()
        };
        let base = commit(&[("a.rs", "a\n"), ("b.rs", "b\n"), ("c.rs", "c\n")]);
        let next_base = commit(&[("b.rs", "base\n")]);
        git(
            root,
            &["checkout", "--quiet", "-b", "change", base.as_str()],
        );
        let viewed = commit(&[("a.rs", "one\n"), ("b.rs", "one\n"), ("c.rs", "one\n")]);
        git(root, &["reset", "--quiet", "--hard", next_base.as_str()]);
        let head = commit(&[("a.rs", "two\n"), ("b.rs", "two\n"), ("c.rs", "one\n")]);

        let seen = Version {
            head: viewed,
            merge_base: base,
        };
        let now = Version {
            head,
            merge_base: next_base,
        };
        let compared = |seen: &Version| {
            compare(
                &RepositoryService::system("git"),
                root,
                seen,
                &now,
                &CancellationToken::new(),
            )
        };
        assert!(
            compared(&Version {
                head: oid("e"),
                ..seen.clone()
            })
            .is_err(),
            "Git doesn't have it"
        );
        let mut comparisons = Comparisons::default();
        comparisons.plan(&now, [seen.clone(), now.clone()]);
        assert_eq!(comparisons.planned, [seen.clone()], "not with itself");
        comparisons
            .known
            .insert(seen.clone(), Arc::new(compared(&seen).unwrap()));
        let shows = |name| comparisons.shows(&seen, &entry(name, ChangeKind::Modified));
        assert!(shows("a.rs"));
        assert!(!shows("b.rs"), "the base changed it too");
        assert!(!shows("c.rs"), "it is as it was");
    }

    #[test]
    fn a_later_page_file_changed_by_the_base_keeps_the_version_viewed() {
        for (old_name, base_changed) in
            [(None, "file-0105.rs"), (Some("old-0105.rs"), "old-0105.rs")]
        {
            let paged_at = |head: &str, merge_base: &str| {
                let mut loaded = at(head, &[("a.rs", Unviewed)]);
                loaded.range.merge_base = oid(merge_base);
                let mut file_entry = entry(
                    "file-0105.rs",
                    if old_name.is_some() {
                        ChangeKind::Renamed
                    } else {
                        ChangeKind::Modified
                    },
                );
                file_entry.old_path = old_name.map(path);
                loaded.entries.push(file_entry);
                loaded.next_file_cursor = Some("page-2".into());
                loaded
            };
            let page_of = |state: &mut State, mark: FileViewedState| {
                assert!(state.pages.loading);
                let context = state.context.as_ref().unwrap();
                let page = Arc::new(crate::github::PullRequestFilePage {
                    files: vec![marked("file-0105.rs", mark)],
                    next_cursor: None,
                    viewer: context.viewer.clone(),
                    pull_request_id: context.pull_request_id.clone(),
                    head_oid: context.head_oid.clone(),
                    base_oid: context.base_oid.clone(),
                });
                drop(
                    state.update(Action::FilePage(file_pages::PageAction::Loaded {
                        generation: state.generation,
                        load: state.load_generation,
                        cursor: "page-2".into(),
                        result: Ok(page),
                    })),
                );
            };

            let (mut state, _) = super::super::test_support::state();
            open_with(&mut state, paged_at("a", "c"));
            assert_eq!(select(&mut state, "file-0105.rs"), None);
            page_of(&mut state, Viewed);
            let expected_seen = Version {
                head: oid("a"),
                merge_base: oid("c"),
            };
            assert_eq!(
                state.seen.of(&path("file-0105.rs")).map(|seen| &**seen),
                Some(&expected_seen)
            );

            finish_load(&mut state, paged_at("d", "e"));
            assert!(state.waits_to_open());
            answer(&mut state, Some((&[][..], &[base_changed][..])));
            assert_eq!(
                state.seen.of(&path("file-0105.rs")).map(|seen| &**seen),
                Some(&expected_seen),
                "base-changed file is not advanced before its mark arrives ({old_name:?})"
            );

            page_of(&mut state, Dismissed);
            assert_eq!(
                state.seen.of(&path("file-0105.rs")).map(|seen| &**seen),
                Some(&expected_seen),
                "Dismissed keeps the version viewed ({old_name:?})"
            );
            assert!(!state.waits_to_open());
            assert_eq!(opened_since(&mut state), None);
            let whole = state.range.as_ref().unwrap().basis();
            assert!(matches!(
                state.shown_part(Path::new("file-0105.rs"), &whole),
                Some(ShownPart::OnlyWhole(why)) if why.contains("base branch")
            ));
        }
    }

    #[test]
    fn renamed_files_between_heads_are_not_treated_as_unchanged() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        git(root, &["init", "--quiet", "--initial-branch=main"]);
        git(root, &["config", "user.name", "Fixture"]);
        git(root, &["config", "user.email", "fixture@example.invalid"]);
        let commit = |files: &[(&str, &str)], remove: &[&str]| {
            for name in remove {
                std::fs::remove_file(root.join(name)).unwrap();
            }
            for (name, text) in files {
                std::fs::write(root.join(name), text).unwrap();
            }
            git(root, &["add", "--all"]);
            git(root, &["commit", "--quiet", "--message", "Change"]);
            Oid::parse(git(root, &["rev-parse", "HEAD"])).unwrap()
        };
        let base = commit(
            &[
                (
                    "a.rs",
                    "base-a-1\nbase-a-2\nbase-a-3\nbase-a-4\nbase-a-5\nbase-a-6\n",
                ),
                (
                    "b.rs",
                    "base-b-1\nbase-b-2\nbase-b-3\nbase-b-4\nbase-b-5\nbase-b-6\n",
                ),
                ("unchanged.rs", "same\n"),
            ],
            &[],
        );
        let viewed = commit(
            &[
                (
                    "a.rs",
                    "viewed-a-1\nviewed-a-2\nviewed-a-3\nviewed-a-4\nviewed-a-5\nviewed-a-6\n",
                ),
                (
                    "d.rs",
                    "moved-1\nmoved-2\nmoved-3\nmoved-4\nmoved-5\nmoved-6\n",
                ),
                ("unchanged.rs", "pr-same\n"),
            ],
            &["b.rs"],
        );
        let head = commit(
            &[
                (
                    "c.rs",
                    "viewed-a-1\nviewed-a-2\nviewed-a-3\nviewed-a-4\nviewed-a-5\nviewed-a-7\n",
                ),
                (
                    "b.rs",
                    "moved-1\nmoved-2\nmoved-3\nmoved-4\nmoved-5\nmoved-6\n",
                ),
            ],
            &["a.rs", "d.rs"],
        );

        let seen = Version {
            head: viewed.clone(),
            merge_base: base.clone(),
        };
        let now = Version {
            head: head.clone(),
            merge_base: base.clone(),
        };
        let git_service = RepositoryService::system("git");
        let raw = git_service
            .range_diff_entries(root, &viewed, &head, &CancellationToken::new())
            .unwrap();
        assert!(
            raw.iter()
                .any(|entry| entry.path == path("c.rs") && entry.old_path == Some(path("a.rs"))),
            "expected rename a.rs -> c.rs: {raw:?}"
        );
        assert!(
            raw.iter()
                .any(|entry| entry.path == path("b.rs") && entry.old_path == Some(path("d.rs"))),
            "expected rename d.rs -> b.rs: {raw:?}"
        );

        let compared = compare(&git_service, root, &seen, &now, &CancellationToken::new()).unwrap();
        for name in ["a.rs", "b.rs", "c.rs", "d.rs"] {
            assert!(
                compared.head.contains(&path(name)),
                "rename endpoint {name} must be marked changed on head: {compared:?}"
            );
        }
        assert!(!compared.head.contains(&path("unchanged.rs")));

        let load_with = |commit_oid: &Oid, entries: Vec<DiffEntry>| {
            let mut loaded = loaded(entries, vec![marked("unchanged.rs", Viewed)]);
            loaded.context.head_oid = commit_oid.as_str().to_owned();
            loaded.pull_request.head_ref_oid = commit_oid.as_str().to_owned();
            loaded.range.head = commit_oid.clone();
            loaded.range.merge_base = base.clone();
            loaded.next_file_cursor = Some("page-2".into());
            loaded
        };
        let page_of = |state: &mut State, files: Vec<crate::github::PullRequestFile>| {
            assert!(state.pages.loading);
            let context = state.context.as_ref().unwrap();
            let page = Arc::new(crate::github::PullRequestFilePage {
                files,
                next_cursor: None,
                viewer: context.viewer.clone(),
                pull_request_id: context.pull_request_id.clone(),
                head_oid: context.head_oid.clone(),
                base_oid: context.base_oid.clone(),
            });
            drop(
                state.update(Action::FilePage(file_pages::PageAction::Loaded {
                    generation: state.generation,
                    load: state.load_generation,
                    cursor: "page-2".into(),
                    result: Ok(page),
                })),
            );
        };

        let (mut state, _) = super::super::test_support::state();
        open_with(
            &mut state,
            load_with(
                &viewed,
                vec![
                    entry("unchanged.rs", ChangeKind::Modified),
                    entry("a.rs", ChangeKind::Modified),
                    entry("b.rs", ChangeKind::Deleted),
                ],
            ),
        );
        drop(state.update(Action::SelectFile(path("a.rs"))));
        drop(state.take_effects());
        page_of(
            &mut state,
            vec![marked("a.rs", Viewed), marked("b.rs", Viewed)],
        );

        finish_load(
            &mut state,
            load_with(
                &head,
                vec![
                    entry("unchanged.rs", ChangeKind::Modified),
                    entry("a.rs", ChangeKind::Deleted),
                    entry("b.rs", ChangeKind::Modified),
                    entry("c.rs", ChangeKind::Added),
                ],
            ),
        );
        assert!(state.waits_to_open());
        drop(state.update(Action::Compared {
            comparisons: state.comparisons.id,
            seen: seen.clone(),
            compared: Some(Arc::new(compared)),
        }));
        assert_eq!(
            state.seen.of(&path("a.rs")).map(|v| &**v),
            Some(&seen),
            "renamed-away file stays at the version viewed"
        );
        assert_eq!(
            state.seen.of(&path("b.rs")).map(|v| &**v),
            Some(&seen),
            "renamed-into file stays at the version viewed"
        );
        assert_eq!(
            state.seen.of(&path("unchanged.rs")).map(|v| &**v),
            Some(&now),
            "unchanged file advances to the current version"
        );

        page_of(
            &mut state,
            vec![
                marked("a.rs", Dismissed),
                marked("b.rs", Dismissed),
                marked("c.rs", Unviewed),
            ],
        );
        assert_eq!(state.seen.of(&path("a.rs")).map(|v| &**v), Some(&seen));
        assert_eq!(state.seen.of(&path("b.rs")).map(|v| &**v), Some(&seen));

        let opened_since_head = |state: &mut State| {
            let effects = state.take_effects();
            match effects.last() {
                Some(Effect::OpenFile {
                    basis:
                        DiffBasis::PullRequestSince {
                            number: 1,
                            head: opened_head,
                            viewed: opened_viewed,
                        },
                    old_path: None,
                    ..
                }) => {
                    assert_eq!(*opened_head, head);
                    opened_viewed.clone()
                }
                other => panic!("expected PullRequestSince effect, got {other:?}"),
            }
        };
        assert_eq!(opened_since_head(&mut state), viewed);
        drop(state.update(Action::SelectFile(path("b.rs"))));
        assert_eq!(opened_since_head(&mut state), viewed);
    }
}
