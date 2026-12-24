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

    /// Notes which of `files`, as GitHub just gave them, changed after they
    /// were marked viewed.
    pub(super) fn read_updated(&mut self, files: &[crate::github::PullRequestFile]) {
        for file in files {
            let Ok(path) = RepoPath::parse(&file.path) else {
                continue;
            };
            if file.viewer_viewed_state == FileViewedState::Dismissed {
                self.updated.insert(path);
            } else {
                self.updated.remove(&path);
            }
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
