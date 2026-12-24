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

/// The marks of one pull request revision that GitHub hasn't answered for.
#[derive(Clone)]
pub(super) struct Sending {
    /// Which marks an answer is about, whatever is open by then.
    id: u64,
    /// The revision and account the marks are for, once one loaded.
    context: Option<ReviewContext>,
    wanted: Arc<Mutex<BTreeMap<RepoPath, bool>>>,
    cancellation: CancellationToken,
}

impl Default for Sending {
    fn default() -> Self {
        static ID: AtomicU64 = AtomicU64::new(1);
        Self {
            id: ID.fetch_add(1, Ordering::Relaxed),
            context: None,
            wanted: Arc::default(),
            cancellation: CancellationToken::new(),
        }
    }
}

impl Sending {
    pub(super) fn of(context: ReviewContext) -> Self {
        Self {
            context: Some(context),
            ..Self::default()
        }
    }

    pub(super) fn id(&self) -> u64 {
        self.id
    }

    pub(super) fn is_of(&self, context: &ReviewContext) -> bool {
        self.context
            .as_ref()
            .is_some_and(|own| same_diff_authority(own, context))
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
    fn of(range: &PullRequestRange) -> Self {
        Self {
            head: range.head.clone(),
            merge_base: range.merge_base.clone(),
        }
    }
}

/// Which part of a file's changes its diff shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShownPart {
    SinceViewed,
    Whole,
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

/// How the head under review compares with versions seen before.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Comparisons(BTreeMap<Version, Option<Compared>>);

/// The files that differ between two versions.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Compared {
    /// Files at both heads that differ.
    head: BTreeSet<RepoPath>,
    /// What the base changed, under either name a file has there.
    base: BTreeSet<RepoPath>,
}

impl Comparisons {
    /// As if `range` had been compared with the head `seen`, which had the
    /// merge base `base`.
    #[cfg(test)]
    pub(super) fn of(seen: Oid, base: Oid, head: &[&str], based: &[&str]) -> Self {
        let paths = |names: &[&str]| {
            names
                .iter()
                .map(|name| RepoPath::parse(name).unwrap())
                .collect()
        };
        let seen = Version {
            head: seen,
            merge_base: base,
        };
        let compared = Compared {
            head: paths(head),
            base: paths(based),
        };
        Self(BTreeMap::from([(seen, Some(compared))]))
    }

    fn with(&self, seen: &Version) -> Option<&Compared> {
        self.0.get(seen)?.as_ref()
    }

    /// Whether `path` is known to be as it was in `seen`.
    fn unchanged(&self, seen: &Version, path: &RepoPath) -> bool {
        self.with(seen)
            .is_some_and(|compared| !compared.head.contains(path))
    }

    /// Whether the difference from `seen` is what the pull request changed in
    /// the file since.
    fn shows(&self, seen: &Version, entry: &DiffEntry) -> bool {
        self.with(seen).is_some_and(|compared| {
            compared.head.contains(&entry.path)
                && !std::iter::once(&entry.path)
                    .chain(&entry.old_path)
                    .any(|path| compared.base.contains(path))
        })
    }
}

/// How many earlier versions one load compares its head with.
const COMPARED_VERSIONS: usize = 8;

/// Compares `loaded` with the versions its files were `seen` at. One that Git
/// can't read any more, as after a force push long ago, offers nothing: the
/// whole changes are there to read.
pub(super) fn compare(
    git: &dyn crate::repository::PullRequestGit,
    worktree: &Path,
    loaded: &mut Loaded,
    seen: Vec<Version>,
    cancellation: &CancellationToken,
) {
    let range = &loaded.range;
    let known = &mut loaded.compared.0;
    for version in seen.into_iter().take(COMPARED_VERSIONS) {
        if version.head == range.head || known.contains_key(&version) {
            continue;
        }
        let entries = |old, new| git.range_diff_entries(worktree, old, new, cancellation);
        let read = || {
            let head = entries(&version.head, &range.head)?;
            let base = if version.merge_base == range.merge_base {
                Vec::new()
            } else {
                entries(&version.merge_base, &range.merge_base)?
            };
            Ok::<_, RepositoryError>(Compared {
                head: head
                    .into_iter()
                    .filter(|entry| entry.old_path.is_none())
                    .map(|entry| entry.path)
                    .collect(),
                base: base
                    .into_iter()
                    .flat_map(|entry| [Some(entry.path), entry.old_path])
                    .flatten()
                    .collect(),
            })
        };
        let compared = read().ok();
        known.insert(version, compared);
    }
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
            refused = Some("The review revision changed before this chunk was sent.".into());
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
    /// Marks files at once and sends the marks in bounded batches, each of
    /// which reports its own answer.
    pub(super) fn set_viewed(&mut self, indices: Vec<usize>, viewed: bool) -> ActionTask {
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
        let mut paths = Vec::new();
        for index in indices {
            let file = &mut self.files[index];
            if file.viewed == viewed {
                continue;
            }
            file.viewed = viewed;
            file.sync = ViewedSync::Pending;
            self.cache_dirty = true;
            self.pages.revalidate.remove(&file.entry.path);
            if self.viewed.want(&file.entry.path, viewed) {
                paths.push(file.entry.path.clone());
            }
        }
        if paths.is_empty() {
            return ActionTask::none();
        }
        let sender = Arc::new(Sender {
            api: Arc::clone(&self.api),
            git: self.git.clone(),
            authority: discussion::Authority {
                target: target.clone(),
                context: context.clone(),
                merge_base: self.range.as_ref().map(|range| range.merge_base.clone()),
            },
            sending: self.viewed.clone(),
        });
        let id = self.viewed.id();
        let number = target.pull_request.number;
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

    /// Shows GitHub's answers for the open review's marks. The task that
    /// brought them has already seen to marks changed since.
    pub(super) fn viewed_applied(
        &mut self,
        sending: u64,
        number: u64,
        results: Vec<(RepoPath, bool, ViewedOutcome)>,
    ) {
        if sending != self.viewed.id() {
            // Several are summed up once all of them are answered.
            if let [(path, sent, ViewedOutcome::NotApplied(message))] = &results[..] {
                self.refused_after_leaving(number, &refused_mark(path, *sent, message));
            }
            return;
        }
        let reading = self.refreshing || self.load == LoadState::Loading;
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
                    ViewedOutcome::Applied => {
                        self.updated.remove(&path);
                        match &self.range {
                            Some(range) if sent => {
                                let now = Arc::new(Version::of(range));
                                self.seen.insert(path.clone(), &now);
                            }
                            _ => {
                                self.seen.remove(&path);
                            }
                        }
                        (sent, ViewedSync::Settled)
                    }
                    // The message may be a local refusal sent before GitHub
                    // was asked, so the notice names no actor.
                    ViewedOutcome::NotApplied(message) => {
                        if index.is_some_and(|index| self.files[index].viewed == sent) {
                            self.notice = Some(refused_mark(&path, sent, &message));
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
        if total > 1 && !shortfall.is_empty() {
            self.notice = Some(shortfall.summary(total));
        }
        self.cache_dirty = true;
    }

    /// Notes what GitHub just said of `files`: which changed after they were
    /// marked viewed, and what was seen of those that are. `reread` says it
    /// had answered for this head before, and may not have been behind.
    pub(super) fn read_marks(
        &mut self,
        files: &[crate::github::PullRequestFile],
        loaded: &Loaded,
        reread: bool,
    ) {
        let now = Arc::new(Version::of(&loaded.range));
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
                    let behind = !reread
                        && !marked_again
                        && self
                            .seen
                            .of(&path)
                            .is_some_and(|seen| !loaded.compared.unchanged(seen, &path));
                    if !behind {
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
                    self.updated.remove(&path);
                    self.cache_dirty |= self.seen.remove(&path);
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

    /// The head `file` was viewed at, where what it changed since can be shown
    /// by itself: the base hasn't changed the file too, and no comment is
    /// being written on a line only the whole changes have.
    pub(super) fn viewed_head(&self, file: &ReviewFile) -> Option<&Oid> {
        if !self.updated_since_viewed(file) || self.writes_on_old_line_of(&file.entry.path) {
            return None;
        }
        let seen = self.seen.of(&file.entry.path)?;
        self.loaded_snapshot
            .as_ref()?
            .compared
            .shows(seen, &file.entry)
            .then_some(&seen.head)
    }

    /// Which part of the changes in `path` a viewer comparing `basis` shows,
    /// where there is a choice.
    pub fn shown_part(&self, path: &Path, basis: &DiffBasis) -> Option<ShownPart> {
        let selected = self.selected.as_ref()?;
        if selected.as_path() != path {
            return None;
        }
        match basis {
            DiffBasis::PullRequestSince { .. } => Some(ShownPart::SinceViewed),
            DiffBasis::PullRequest { .. } => {
                let file = &self.files[self.file_index(selected)?];
                self.viewed_head(file).map(|_| ShownPart::Whole)
            }
            _ => None,
        }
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
        self.left_viewed.retain(|(_, _, left)| !left.is_idle());
        let sending = std::mem::take(&mut self.viewed);
        if let Some(target) = &self.target
            && !sending.is_idle()
        {
            self.left_viewed.push((
                target.repository.clone(),
                target.pull_request.number,
                sending,
            ));
        }
        self.viewed_after_load.clear();
    }

    /// Has the shell say that marks of a review since left were refused, as
    /// nothing shows them any more. One that may have landed is read again
    /// when that review is opened.
    pub(super) fn refused_after_leaving(&mut self, number: u64, said: &str) {
        let open = self.target.as_ref();
        if open.is_none_or(|target| target.pull_request.number != number) {
            let said = format!("Pull request #{number}: {said}");
            self.effects.push(Effect::MarksRefused(said));
        }
    }

    /// Takes back the marks still on their way for the review being opened.
    pub(super) fn return_to_viewed(&mut self) {
        if let Some(target) = &self.target
            && let Some(index) = self.left_viewed.iter().position(|(repository, number, _)| {
                repository.same_repository(&target.repository)
                    && *number == target.pull_request.number
            })
        {
            self.viewed = self.left_viewed.swap_remove(index).2;
        }
    }

    /// Drops marks made on another revision or as another account, once
    /// `context` is the one under review.
    pub(super) fn keep_viewed_of(&mut self, context: &ReviewContext) {
        if !self.viewed.is_of(context) {
            self.viewed.cancel();
            self.viewed = Sending::of(context.clone());
            self.viewed_after_load.clear();
        }
    }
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

    /// It once more after a push, which changed `changed` and the base `based`.
    fn pushed(files: &[(&str, FileViewedState)], changed: &[&str], based: &[&str]) -> Loaded {
        Loaded {
            compared: Comparisons::of(oid("a"), oid("c"), changed, based),
            ..at("d", files)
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
        finish_load(
            &mut state,
            pushed(&[("a.rs", Dismissed), ("b.rs", Viewed)], &["a.rs"], &[]),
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
        // nothing more to offer once that is all of the changes.
        drop(state.update(Action::ToggleViewed(path("a.rs"))));
        assert_eq!(shown(&state, &since), Some(ShownPart::SinceViewed));
        assert_eq!(show(&mut state, true), None);
        assert_eq!(shown(&state, &whole), None);
    }

    #[test]
    fn changes_the_base_made_too_are_shown_whole() {
        for (changed, based) in [(&["a.rs"][..], &["a.rs"][..]), (&[][..], &[][..])] {
            let (mut state, _) = state();
            open_with(&mut state, at("a", &[("a.rs", Viewed)]));
            finish_load(&mut state, pushed(&[("a.rs", Dismissed)], changed, based));
            assert_eq!(select(&mut state, "a.rs"), None, "{changed:?} {based:?}");
        }
        // Git no longer has the version viewed.
        let (mut state, _) = state();
        open_with(&mut state, at("a", &[("a.rs", Viewed)]));
        finish_load(&mut state, at("d", &[("a.rs", Dismissed)]));
        assert_eq!(select(&mut state, "a.rs"), None);
    }

    #[test]
    fn a_mark_made_here_remembers_the_version_it_was_made_on() {
        let push = |state: &mut State| {
            finish_load(state, pushed(&[("a.rs", Dismissed)], &["a.rs"], &[]));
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
            let mut next = pushed(&[("a.rs", Dismissed)], &["a.rs"], &[]);
            next.context.viewer = viewer.into();
            finish_load(&mut state, next);
            assert_eq!(select(&mut state, "a.rs"), since, "{viewer}");
        }
    }

    /// GitHub takes a moment to unmark files after a push.
    #[test]
    fn a_mark_github_has_yet_to_take_back_keeps_the_version_viewed() {
        let (mut state, _) = state();
        open_with(&mut state, at("a", &[("a.rs", Viewed)]));
        finish_load(&mut state, pushed(&[("a.rs", Viewed)], &["a.rs"], &[]));
        assert_eq!(select(&mut state, "a.rs"), None);
        finish_load(&mut state, pushed(&[("a.rs", Dismissed)], &["a.rs"], &[]));
        assert_eq!(select(&mut state, "a.rs"), Some(oid("a")));
        // Marked on GitHub's own page since, it was seen as it is now.
        finish_load(&mut state, pushed(&[("a.rs", Viewed)], &["a.rs"], &[]));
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
        finish_load(
            &mut state,
            pushed(&[("a.rs", Dismissed), ("b.rs", Unviewed)], &["a.rs"], &[]),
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

        let mut loaded = at("d", &[]);
        loaded.range.head = head.clone();
        loaded.range.merge_base = next_base;
        let seen = Version {
            head: viewed,
            merge_base: base,
        };
        let gone = Version {
            head: oid("e"),
            ..seen.clone()
        };
        let now = Version::of(&loaded.range);
        compare(
            &RepositoryService::system("git"),
            root,
            &mut loaded,
            vec![seen.clone(), gone.clone(), now],
            &CancellationToken::new(),
        );
        let compared = &loaded.compared;
        let shows = |name| compared.shows(&seen, &entry(name, ChangeKind::Modified));
        assert!(shows("a.rs"));
        assert!(!shows("b.rs"), "the base changed it too");
        assert!(!shows("c.rs"), "it is as it was");
        assert!(compared.unchanged(&seen, &path("c.rs")));
        assert!(!compared.unchanged(&gone, &path("c.rs")), "nobody knows");
        assert_eq!(compared.0.len(), 2, "its own version isn't compared");
    }
}
