//! An existing checkout is offered, reconciled on a worker, then opened from
//! a verified receipt. Merely finding a similarly named branch grants nothing.
use super::*;
use crate::repository::{
    CHECKOUT_CANCELLED, ExistingPrCheckoutPlan, PrCheckoutDisposition, VerifiedPrCheckout,
};

const STALE_EXISTING_CHECKOUT_NOTICE: &str =
    "The PR branch, source or head changed. Prepare checkout again.";
const STALE_EXISTING_CHECKOUT_CANCEL_NOTICE: &str =
    "Cancellation requested because the PR changed; waiting for the checkout outcome.";
const STALE_EXISTING_CHECKOUT_RUNNING_NOTICE: &str =
    "The PR changed; waiting for the checkout outcome.";
const STALE_EXISTING_CHECKOUT_SETTLED_NOTICE: &str = "The pull request changed while it was being checked out. The checkout was kept; prepare checkout again once the review updates.";
const STALE_EXISTING_CHECKOUT_OPEN_NOTICE: &str =
    "The checkout no longer matches this review. Prepare checkout again.";

#[derive(Debug, Clone)]
pub enum Action {
    Confirm,
    Cancel,
    Open,
    Finished {
        generation: u64,
        ticket: u64,
        result: Result<VerifiedPrCheckout, String>,
    },
}

#[derive(Default)]
pub(super) struct Confirmation {
    ticket: u64,
    target: Option<CheckoutTarget>,
    plan: Option<ExistingPrCheckoutPlan>,
    notice: Option<String>,
    cancellation: Option<CancellationToken>,
    /// Why the running checkout can't be cancelled, where its device is too
    /// old for it.
    runs_to_its_end: Option<String>,
    completed: Option<VerifiedPrCheckout>,
    error: Option<String>,
    accepted: bool,
}
impl Confirmation {
    pub(super) fn busy(&self) -> bool {
        self.cancellation.is_some()
    }
    /// Whether a checkout runs that Cancel checkout stops.
    pub(super) fn cancellable(&self) -> bool {
        self.busy() && self.runs_to_its_end.is_none()
    }
    /// Whether the checkout ended in a way that has to be looked into before
    /// it is tried again, unlike one cancelled in time.
    fn needs_inspection(&self) -> bool {
        self.accepted
            && !self.busy()
            && self.completed.is_none()
            && self.error.as_deref() != Some(CHECKOUT_CANCELLED)
    }
    pub(super) fn reset(&mut self) {
        if let Some(cancel) = self.cancellation.take() {
            cancel.cancel();
        }
        self.ticket = self.ticket.wrapping_add(1);
        self.target = None;
        self.plan = None;
        self.notice = None;
        self.runs_to_its_end = None;
        self.completed = None;
        self.error = None;
        self.accepted = false;
    }
}

impl State {
    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture_existing_checkout_pending(&mut self) -> u64 {
        self.existing_checkout.ticket = self.existing_checkout.ticket.wrapping_add(1);
        self.existing_checkout.accepted = true;
        self.existing_checkout.cancellation = Some(CancellationToken::new());
        self.existing_checkout.ticket
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn existing_checkout_offered(&self) -> bool {
        self.existing_checkout.plan.is_some()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn existing_checkout_cancellation(&self) -> Option<CancellationToken> {
        self.existing_checkout.cancellation.clone()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn existing_checkout_completed(&self) -> Option<&VerifiedPrCheckout> {
        self.existing_checkout.completed.as_ref()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn existing_checkout_error(&self) -> Option<&str> {
        self.existing_checkout.error.as_deref()
    }

    pub(super) fn invalidate_stale_existing_checkout(&mut self) {
        let stale = match (&self.existing_checkout.target, &self.existing_checkout.plan) {
            (Some(target), Some(plan)) => !self.existing_checkout_plan_is_current(target, plan),
            _ => false,
        };
        if !stale {
            return;
        }
        let busy = self.existing_checkout.busy();
        let cancellable = self.existing_checkout.cancellable();
        if let Some(cancel) = &self.existing_checkout.cancellation {
            cancel.cancel();
        }
        let had_completed = self.existing_checkout.completed.take().is_some();
        if busy {
            let notice = if cancellable {
                STALE_EXISTING_CHECKOUT_CANCEL_NOTICE
            } else {
                STALE_EXISTING_CHECKOUT_RUNNING_NOTICE
            };
            self.existing_checkout.error = Some(notice.into());
        } else if had_completed
            || !self.existing_checkout.accepted
            || self.existing_checkout.error.is_none()
        {
            self.existing_checkout.error = Some(STALE_EXISTING_CHECKOUT_NOTICE.into());
        }
    }

    pub fn checkout_target_is_current(&self, target: &CheckoutTarget) -> bool {
        self.range
            .as_ref()
            .is_some_and(|range| range.head == target.head)
            && self.target.as_ref().is_some_and(|review| {
                review.worktree == target.repository
                    && review.pull_request.number == target.number
                    && review.pull_request.head_ref_name == target.head_ref_name
                    && review.pull_request.head_ref_oid == target.head.as_str()
                    && target
                        .head_repository
                        .as_ref()
                        .zip(review.pull_request.head_repository_key().as_ref())
                        .is_some_and(|(original, current)| original.same_repository(current))
                    && target.pull_request.as_ref()
                        == PullRequestKey::new(review.repository.clone(), target.number)
                            .ok()
                            .as_ref()
            })
    }

    /// Verifies that the active review still owns `original` at `generation`
    /// and matches `target`. Shared between hosts that guard PR checkout flows
    /// across asynchronous preparation and confirmation steps.
    pub fn checkout_origin_is_current(
        &self,
        generation: u64,
        original: &ReviewTarget,
        target: &CheckoutTarget,
    ) -> bool {
        self.selection_generation() == generation
            && self.checkout_target_is_current(target)
            && self.target.as_ref().is_some_and(|current| {
                original.repository.same_repository(&current.repository)
                    && original.worktree == current.worktree
                    && original.pull_request.id == current.pull_request.id
                    && original.pull_request.number == current.pull_request.number
                    && original.pull_request.head_ref_name == current.pull_request.head_ref_name
                    && original.pull_request.head_ref_oid == current.pull_request.head_ref_oid
                    && original
                        .pull_request
                        .head_repository_key()
                        .zip(current.pull_request.head_repository_key())
                        .is_some_and(|(orig, curr)| orig.same_repository(&curr))
            })
    }

    pub fn existing_checkout_plan_is_current(
        &self,
        target: &CheckoutTarget,
        plan: &ExistingPrCheckoutPlan,
    ) -> bool {
        self.checkout_target_is_current(target)
            && plan.request().expected_head == target.head
            && plan.request().repository == target.repository
            && plan.request().head_branch.as_str() == target.head_ref_name
            && self
                .target
                .as_ref()
                .and_then(|review| review.pull_request.head_repository_key())
                .is_some_and(|source| source.same_repository(&plan.request().head_repository))
    }

    /// Verifies that a prepared checkout (including any existing-worktree
    /// reconciliation plan) still matches `target` and the currently loaded PR.
    pub fn prepared_checkout_is_current(
        &self,
        target: &CheckoutTarget,
        prepared: &checkout::PreparedCheckout,
    ) -> bool {
        self.checkout_target_is_current(target)
            && prepared.repository == target.repository
            && prepared
                .reconciliation
                .as_ref()
                .is_none_or(|plan| self.existing_checkout_plan_is_current(target, plan))
    }

    /// Offers to reconcile the existing checkout `plan` describes, and
    /// returns the task moving the keyboard to where its question opens, for
    /// the pane to run if the person is still in it. An offer it can't make
    /// returns none.
    pub fn offer_existing_checkout(
        &mut self,
        target: CheckoutTarget,
        plan: ExistingPrCheckoutPlan,
        notice: String,
    ) -> ActionTask {
        if self.existing_checkout.busy() {
            return ActionTask::none();
        }
        if !self.existing_checkout_plan_is_current(&target, &plan) {
            self.keep_notice(
                Pressed::Checkout,
                "The PR branch, source or head changed. Check it out again once the review updates."
                    .into(),
            );
            return ActionTask::none();
        }
        self.existing_checkout.reset();
        self.existing_checkout.target = Some(target);
        self.existing_checkout.plan = Some(plan);
        self.existing_checkout.notice = Some(notice);
        // Preparing goes to GitHub and Git first, so the person may have moved
        // on by the time the offer arrives.
        Question::UseExistingCheckout.focus_task_after(
            self.question_ids.checkout.clone(),
            self.question_ids.offer_dismiss.clone(),
            self.question_ids.offer_confirm.clone(),
        )
    }

    /// The question the pane asks where Escape answers it, and its
    /// dismissal: the review popover's while the popover is open in front of
    /// the pane, asking or not, or else the existing-checkout offer's.
    pub fn pane_question(&self) -> Option<(Question, super::Action)> {
        if let Some(dismiss) = self.review_escape() {
            return self.review_question().map(|question| (question, dismiss));
        }
        let question = self.existing_checkout_question()?;
        Some((
            question,
            self.fenced(super::Action::ExistingCheckout(Action::Cancel)),
        ))
    }

    /// The existing-checkout offer's dismissal and committing action, and
    /// Check out pull request, which asks it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn existing_checkout_ids(&self) -> (widget::Id, widget::Id, widget::Id) {
        (
            self.question_ids.offer_dismiss.clone(),
            self.question_ids.offer_confirm.clone(),
            self.question_ids.checkout.clone(),
        )
    }

    /// The question the existing-checkout offer asks, until it is answered:
    /// once accepted, it reports the reconciliation and its outcome instead.
    pub(super) fn existing_checkout_question(&self) -> Option<Question> {
        (self.existing_checkout.plan.is_some() && !self.existing_checkout.accepted)
            .then_some(Question::UseExistingCheckout)
    }

    pub(super) fn update_existing_checkout(&mut self, action: Action) -> ActionTask {
        match action {
            Action::Cancel => {
                if self.existing_checkout.runs_to_its_end.is_some() && self.existing_checkout.busy()
                {
                    return ActionTask::none();
                }
                if let Some(cancel) = &self.existing_checkout.cancellation {
                    cancel.cancel();
                    self.existing_checkout.error =
                        Some("Cancellation requested; waiting for the checkout outcome.".into());
                } else {
                    self.existing_checkout.reset();
                    // Back to Check out pull request, which asked, so the next
                    // key lands somewhere rather than on a control now gone.
                    return iced::widget::operation::focus(self.question_ids.checkout.clone());
                }
            }
            Action::Confirm => {
                let Some(target) = self.existing_checkout.target.as_ref() else {
                    return ActionTask::none();
                };
                if self.refreshing
                    || self.existing_checkout.cancellation.is_some()
                    || self.existing_checkout.accepted
                    || !self.checkout_target_is_current(target)
                {
                    return ActionTask::none();
                }
                let Some(plan) = self.existing_checkout.plan.clone() else {
                    return ActionTask::none();
                };
                if !self.existing_checkout_plan_is_current(target, &plan) {
                    return ActionTask::none();
                }
                let cancellation = CancellationToken::new();
                self.existing_checkout.cancellation = Some(cancellation.clone());
                self.existing_checkout.runs_to_its_end =
                    crate::worktree_creation::checkout_runs_to_its_end();
                self.existing_checkout.completed = None;
                self.existing_checkout.error = None;
                self.existing_checkout.accepted = true;
                self.existing_checkout.ticket = self.existing_checkout.ticket.wrapping_add(1);
                let ticket = self.existing_checkout.ticket;
                let generation = self.generation;
                return ActionTask::perform(
                    async move {
                        let result = tokio::task::spawn_blocking(move || {
                            crate::worktree_creation::reconcile_confirmed_pull_request(
                                &plan,
                                &cancellation,
                            )
                        })
                        .await
                        .map_err(|error| error.to_string())
                        .and_then(|result| result);
                        Action::Finished {
                            generation,
                            ticket,
                            result,
                        }
                    },
                    super::Action::ExistingCheckout,
                );
            }
            Action::Finished {
                generation,
                ticket,
                result,
            } => {
                if generation != self.generation || ticket != self.existing_checkout.ticket {
                    return ActionTask::none();
                }
                let cancelled = self
                    .existing_checkout
                    .cancellation
                    .take()
                    .is_some_and(|token| token.is_cancelled());
                let current = self
                    .existing_checkout
                    .target
                    .as_ref()
                    .zip(self.existing_checkout.plan.as_ref())
                    .is_some_and(|(target, plan)| {
                        self.existing_checkout_plan_is_current(target, plan)
                    });
                match result {
                    Ok(_receipt) if !current => {
                        self.existing_checkout.completed = None;
                        self.existing_checkout.error =
                            Some(STALE_EXISTING_CHECKOUT_SETTLED_NOTICE.into());
                    }
                    Ok(receipt) => {
                        self.existing_checkout.completed = Some(receipt);
                        self.existing_checkout.error = cancelled.then(|| {
                            "The checkout finished before it could be cancelled. Look at it before opening it."
                                .into()
                        });
                    }
                    Err(error) => self.existing_checkout.error = Some(error),
                }
            }
            Action::Open => {
                let (Some(target), Some(plan), Some(receipt)) = (
                    &self.existing_checkout.target,
                    &self.existing_checkout.plan,
                    &self.existing_checkout.completed,
                ) else {
                    return ActionTask::none();
                };
                if self.refreshing || !self.existing_checkout_plan_is_current(target, plan) {
                    self.existing_checkout.error = Some(STALE_EXISTING_CHECKOUT_OPEN_NOTICE.into());
                    return ActionTask::none();
                }
                let path = match checkout::verified_existing_path(target, plan, receipt) {
                    Ok(path) => path,
                    Err(error) => {
                        self.existing_checkout.error = Some(error);
                        return ActionTask::none();
                    }
                };
                self.existing_checkout.reset();
                self.effects.push(Effect::OpenCheckout(path));
            }
        }
        ActionTask::none()
    }

    pub(super) fn existing_checkout_view(
        &self,
        modal_open: bool,
    ) -> Option<Element<'_, super::Action>> {
        let plan = self.existing_checkout.plan.as_ref()?;
        let busy = self.existing_checkout.cancellation.is_some();
        let current = self
            .existing_checkout
            .target
            .as_ref()
            .is_some_and(|target| self.existing_checkout_plan_is_current(target, plan));
        let action = |action| self.fenced(super::Action::ExistingCheckout(action));
        let mut rows = vec![
            design::caption(
                self.existing_checkout
                    .notice
                    .as_deref()
                    .unwrap_or_else(|| plan.notice()),
            )
            .into(),
        ];
        if !current
            && !matches!(
                self.existing_checkout.error.as_deref(),
                Some(
                    STALE_EXISTING_CHECKOUT_NOTICE
                        | STALE_EXISTING_CHECKOUT_CANCEL_NOTICE
                        | STALE_EXISTING_CHECKOUT_RUNNING_NOTICE
                        | STALE_EXISTING_CHECKOUT_SETTLED_NOTICE
                        | STALE_EXISTING_CHECKOUT_OPEN_NOTICE
                )
            )
        {
            rows.push(design::caption(STALE_EXISTING_CHECKOUT_NOTICE).into());
        }
        if busy && let Some(reason) = &self.existing_checkout.runs_to_its_end {
            rows.push(design::caption(reason).into());
        }
        if let Some(error) = &self.existing_checkout.error {
            rows.push(design::caption(error).into());
        }
        if self.existing_checkout.needs_inspection() {
            rows.push(
                design::caption(
                    "Inspect this outcome, then prepare checkout again before retrying.",
                )
                .into(),
            );
        }
        let completed = self.existing_checkout.completed.is_some();
        let label = match plan.disposition() {
            PrCheckoutDisposition::OpenPreservingLocal => "Keep existing local work",
            PrCheckoutDisposition::RepairTrackingPreservingLocal => {
                "Configure upstream and open local work"
            }
            PrCheckoutDisposition::AlreadyCurrent => "Verify existing checkout",
            PrCheckoutDisposition::FastForward => "Update checkout",
            PrCheckoutDisposition::RepairTracking => "Set PR upstream",
            PrCheckoutDisposition::FastForwardAndRepair => "Update checkout and set PR upstream",
        };
        // One control from the offer to the outcome, so Dismiss beside it
        // stays put while the checkout reconciles and once it is done.
        let primary = crate::ui_controls::button::secondary(label)
            .id(self.question_ids.offer_confirm.clone())
            .instead("Open existing worktree", completed)
            .instead("Checking out…", busy)
            .on_press_maybe(if completed {
                (!modal_open && !busy && current && !self.refreshing).then(|| action(Action::Open))
            } else {
                (!modal_open
                    && !busy
                    && !self.refreshing
                    && current
                    && !self.existing_checkout.accepted)
                    .then(|| action(Action::Confirm))
            });
        rows.push(
            widget::row::with_children(vec![
                primary.into(),
                crate::ui_controls::button::quiet("Dismiss")
                    .id(self.question_ids.offer_dismiss.clone())
                    .instead("Cancel checkout", busy)
                    .on_press_maybe(
                        (!modal_open && (!busy || self.existing_checkout.cancellable()))
                            .then(|| action(Action::Cancel)),
                    )
                    .into(),
            ])
            .spacing(space::S)
            .wrap()
            .into(),
        );
        let rows = widget::column::with_children(rows).spacing(space::S);
        Some(match self.existing_checkout_question() {
            Some(question) => crate::question::inline_question(question, rows),
            None => rows.into(),
        })
    }
}

/// Fixtures the application's tests share with this module's.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support {
    use super::*;
    use crate::repository::{ExistingPrCheckoutRequest, PrCheckoutTracking, ValidatedRefName};

    pub fn git(directory: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(directory)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
            ])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "Git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    /// A repository whose `existing` worktree already holds pull request
    /// #7's branch, `feature`, at the reviewed head but tracks nothing: the
    /// checkout a review of #7 offers to reconcile by setting its upstream.
    /// Its plan runs Git, so its test runs under [`isolated_fixture_case`](crate::repository::test_fixture::isolated_fixture_case).
    pub struct ExistingCheckout {
        /// Holds the repositories until the fixture is dropped.
        pub _directory: tempfile::TempDir,
        pub repository: PathBuf,
        pub remote: PathBuf,
        pub worktree: PathBuf,
        pub head: Oid,
        pub key: GitHubRepoKey,
    }

    impl ExistingCheckout {
        #[allow(
            clippy::new_without_default,
            reason = "it creates repositories on disk, which is no default value"
        )]
        pub fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let repository = directory.path().join("repository");
            let remote = directory.path().join("remote.git");
            let worktree = directory.path().join("existing");
            git(
                directory.path(),
                &["init", "--bare", remote.to_str().unwrap()],
            );
            git(
                directory.path(),
                &[
                    "init",
                    "--initial-branch=main",
                    repository.to_str().unwrap(),
                ],
            );
            git(&repository, &["config", "user.name", "Fixture"]);
            git(
                &repository,
                &["config", "user.email", "fixture@example.invalid"],
            );
            std::fs::write(repository.join("README"), "Reviewed content\n").unwrap();
            git(&repository, &["add", "README"]);
            git(&repository, &["commit", "-m", "Initial fixture"]);
            git(
                &repository,
                &["push", remote.to_str().unwrap(), "HEAD:refs/heads/feature"],
            );
            git(
                &repository,
                &[
                    "worktree",
                    "add",
                    "--no-track",
                    "-b",
                    "feature",
                    worktree.to_str().unwrap(),
                    "HEAD",
                ],
            );
            let url = "https://fixture.invalid/owner/repo.git";
            git(&repository, &["remote", "add", "origin", url]);
            git(
                &repository,
                &[
                    "config",
                    &format!("url.{}.insteadOf", remote.display()),
                    url,
                ],
            );
            git(
                &repository,
                &["config", "fixture.keep", "unrelated configuration"],
            );
            let head = Oid::parse(git(&repository, &["rev-parse", "HEAD"])).unwrap();
            let key = GitHubRepoKey::new("fixture.invalid", None, "owner", "repo").unwrap();
            Self {
                _directory: directory,
                repository,
                remote,
                worktree,
                head,
                key,
            }
        }

        /// The plan preparing #7's checkout finds: set the upstream.
        pub fn plan(&self) -> ExistingPrCheckoutPlan {
            let request = ExistingPrCheckoutRequest {
                repository: self.repository.clone(),
                worktree: self.worktree.clone(),
                branch: ValidatedBranchName::parse("feature").unwrap(),
                head_repository: self.key.clone(),
                head_branch: ValidatedBranchName::parse("feature").unwrap(),
                head_branch_deleted: false,
                expected_head: self.head.clone(),
                remote: "origin".into(),
                tracking: PrCheckoutTracking::RemoteBranch,
            };
            RepositoryService::system("git")
                .prepare_existing_pr_checkout(&request, &CancellationToken::new())
                .unwrap()
        }

        /// What Check out pull request asks to check out.
        pub fn target(&self) -> CheckoutTarget {
            CheckoutTarget {
                repository: self.repository.clone(),
                number: 7,
                head: self.head.clone(),
                pull_request: Some(PullRequestKey::new(self.key.clone(), 7).unwrap()),
                head_ref_name: "feature".into(),
                head_repository: Some(self.key.clone()),
            }
        }

        pub fn pull_request(&self) -> PullRequest {
            serde_json::from_value(serde_json::json!({
                "number": 7,
                "title": "Fixture",
                "state": "OPEN",
                "headRefName": "feature",
                "headRefOid": self.head.as_str(),
                "headRepository": {"name": "repo"},
                "headRepositoryOwner": {"login": "owner"},
                "baseRefName": "main",
                "updatedAt": "2026-10-15T00:00:00Z",
                "url": "https://fixture.invalid/owner/repo/pull/7"
            }))
            .unwrap()
        }

        pub fn range(&self) -> crate::repository::PullRequestRange {
            crate::repository::PullRequestRange {
                number: 7,
                base_branch: ValidatedBranchName::parse("main").unwrap(),
                head_mirror: ValidatedRefName::parse("refs/cagents/fixture/head").unwrap(),
                base_mirror: ValidatedRefName::parse("refs/cagents/fixture/base").unwrap(),
                head: self.head.clone(),
                base_tip: self.head.clone(),
                merge_base: self.head.clone(),
            }
        }

        /// Shows the review of #7, which changes `src/main.rs`, in `state`,
        /// loaded as the pane loads it, so Check out pull request can ask for
        /// this checkout.
        pub fn open_review(&self, state: &mut State) {
            drop(state.update(super::super::Action::Open(ReviewTarget {
                repository: self.key.clone(),
                worktree: self.repository.clone(),
                pull_request: Arc::new(self.pull_request()),
            })));
            let file = super::super::test_support::entry("src/main.rs", ChangeKind::Modified);
            let mut loaded = super::super::test_support::loaded(vec![file], Vec::new());
            loaded.pull_request = self.pull_request();
            loaded.context.head_oid = self.head.as_str().to_owned();
            loaded.range = self.range();
            super::super::test_support::finish_load(state, loaded);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::test_support::*;
    use super::*;
    use crate::repository::test_fixture::isolated_fixture_case;
    use crate::repository::{ExistingPrCheckoutRequest, PrCheckoutTracking, ValidatedRefName};
    use cosmic::iced::futures::StreamExt as _;

    #[test]
    fn existing_checkout_tracking_changes_only_after_confirmation_and_opens_only_after_verified_receipt()
     {
        if isolated_fixture_case(concat!(
            module_path!(),
            "::",
            "existing_checkout_tracking_changes_only_after_confirmation_and_opens_only_after_verified_receipt"
        )) {
            return;
        }
        let fixture = ExistingCheckout::new();
        let (repository, remote, worktree, head) = (
            &fixture.repository,
            &fixture.remote,
            &fixture.worktree,
            fixture.head.clone(),
        );
        let config = std::fs::read(repository.join(".git/config")).unwrap();
        let plan = fixture.plan();
        assert_eq!(plan.disposition(), PrCheckoutDisposition::RepairTracking);
        let mut state = State::new(
            Arc::new(crate::github::GitHubService::system("gh")),
            RepositoryService::system("git"),
        );
        state.target = Some(ReviewTarget {
            repository: fixture.key.clone(),
            worktree: repository.clone(),
            pull_request: Arc::new(fixture.pull_request()),
        });
        state.range = Some(fixture.range());
        state.load = LoadState::Ready;
        drop(state.offer_existing_checkout(
            fixture.target(),
            plan,
            "Set the existing PR branch upstream.".into(),
        ));
        assert_eq!(
            std::fs::read(repository.join(".git/config")).unwrap(),
            config
        );
        assert!(
            git(
                repository,
                &["for-each-ref", "--format=%(upstream)", "refs/heads/feature"]
            )
            .is_empty()
        );
        assert!(
            state.take_effects().is_empty(),
            "offering reconciliation does not open an untracked checkout"
        );
        let task = state.update(super::super::Action::ExistingCheckout(Action::Confirm));
        assert!(state.restart_blocker().is_some());
        assert!(state.take_effects().is_empty());
        let reply = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let mut stream = iced::runtime::task::into_stream(task).unwrap();
                while let Some(action) = stream.next().await {
                    if let iced::runtime::Action::Output(
                        action @ super::super::Action::ExistingCheckout(Action::Finished { .. }),
                    ) = action
                    {
                        return action;
                    }
                }
                panic!("confirmed checkout produced no receipt");
            });
        drop(state.update(reply));
        assert!(
            state.existing_checkout.completed.is_some(),
            "{:?}",
            state.existing_checkout.error
        );
        assert_eq!(
            git(
                repository,
                &["for-each-ref", "--format=%(upstream)", "refs/heads/feature"]
            ),
            "refs/remotes/origin/feature"
        );
        assert_eq!(
            git(repository, &["config", "fixture.keep"]),
            "unrelated configuration"
        );
        assert!(
            state.take_effects().is_empty(),
            "the user decides when to open the verified result"
        );
        state.range.as_mut().unwrap().head = Oid::parse("b".repeat(40)).unwrap();
        drop(state.update(super::super::Action::ExistingCheckout(Action::Open)));
        assert!(
            state.take_effects().is_empty(),
            "a moved review cannot open the earlier receipt"
        );
        state.range.as_mut().unwrap().head = head;
        drop(state.update(super::super::Action::ExistingCheckout(Action::Open)));
        assert_eq!(
            state.take_effects(),
            vec![Effect::OpenCheckout(worktree.canonicalize().unwrap())]
        );
        assert!(state.restart_blocker().is_none());
        std::fs::write(worktree.join("README"), "Reviewed content\nA local fix\n").unwrap();
        git(worktree, &["add", "README"]);
        git(worktree, &["commit", "-m", "Fix after checkout"]);
        git(worktree, &["push"]);
        assert_eq!(
            git(remote, &["rev-parse", "refs/heads/feature"]),
            git(worktree, &["rev-parse", "HEAD"]),
            "ordinary git push must publish the existing checkout's fix to its PR head branch"
        );
    }

    #[test]
    fn preserving_ahead_and_dirty_local_work_requires_confirmation_and_a_matching_typed_receipt() {
        if isolated_fixture_case(concat!(
            module_path!(),
            "::",
            "preserving_ahead_and_dirty_local_work_requires_confirmation_and_a_matching_typed_receipt"
        )) {
            return;
        }
        preserve_ahead_and_dirty_local_work(false);
    }

    #[test]
    fn configuring_missing_upstream_while_preserving_local_work_requires_explicit_confirmation() {
        if isolated_fixture_case(concat!(
            module_path!(),
            "::",
            "configuring_missing_upstream_while_preserving_local_work_requires_explicit_confirmation"
        )) {
            return;
        }
        preserve_ahead_and_dirty_local_work(true);
    }

    fn preserve_ahead_and_dirty_local_work(repair_tracking: bool) {
        let directory = tempfile::tempdir().unwrap();
        let repository = directory.path().join("repository");
        let remote = directory.path().join("remote.git");
        git(
            directory.path(),
            &["init", "--bare", remote.to_str().unwrap()],
        );
        git(
            directory.path(),
            &[
                "init",
                "--initial-branch=main",
                repository.to_str().unwrap(),
            ],
        );
        git(&repository, &["config", "user.name", "Fixture"]);
        git(
            &repository,
            &["config", "user.email", "fixture@example.invalid"],
        );
        std::fs::write(repository.join("README"), "Reviewed content\n").unwrap();
        git(&repository, &["add", "README"]);
        git(&repository, &["commit", "-m", "Reviewed fixture"]);
        let reviewed = Oid::parse(git(&repository, &["rev-parse", "HEAD"])).unwrap();
        git(&repository, &["checkout", "-b", "feature"]);
        let url = "https://fixture.invalid/owner/repo.git";
        git(&repository, &["remote", "add", "origin", url]);
        git(
            &repository,
            &[
                "config",
                &format!("url.{}.insteadOf", remote.display()),
                url,
            ],
        );
        git(
            &repository,
            &["push", "--set-upstream", "origin", "feature"],
        );
        if repair_tracking {
            git(
                &repository,
                &["config", "--remove-section", "branch.feature"],
            );
        }
        std::fs::write(repository.join("README"), "A committed local fix\n").unwrap();
        git(&repository, &["add", "README"]);
        git(&repository, &["commit", "-m", "Unpublished local fix"]);
        let local = Oid::parse(git(&repository, &["rev-parse", "HEAD"])).unwrap();
        std::fs::write(repository.join("README"), "Staged local work\n").unwrap();
        git(&repository, &["add", "README"]);
        std::fs::write(repository.join("README"), "Unstaged local work\n").unwrap();
        let config = std::fs::read(repository.join(".git/config")).unwrap();
        let config_values = git(&repository, &["config", "--local", "--list"]);
        let index = std::fs::read(repository.join(".git/index")).unwrap();
        let key = GitHubRepoKey::new("fixture.invalid", None, "owner", "repo").unwrap();
        let request = ExistingPrCheckoutRequest {
            repository: repository.clone(),
            worktree: repository.clone(),
            branch: ValidatedBranchName::parse("feature").unwrap(),
            head_repository: key.clone(),
            head_branch: ValidatedBranchName::parse("feature").unwrap(),
            head_branch_deleted: false,
            expected_head: reviewed.clone(),
            remote: "origin".into(),
            tracking: PrCheckoutTracking::RemoteBranch,
        };
        let service = RepositoryService::system("git");
        let cancel = CancellationToken::new();
        assert!(
            service
                .prepare_existing_pr_checkout(&request, &cancel)
                .is_err()
        );
        let plan = checkout::prepare_existing_confirmation(&service, &request, &cancel).unwrap();
        let disposition = if repair_tracking {
            PrCheckoutDisposition::RepairTrackingPreservingLocal
        } else {
            PrCheckoutDisposition::OpenPreservingLocal
        };
        assert_eq!(plan.disposition(), disposition);
        assert_eq!(plan.local_head(), &local);
        let target = CheckoutTarget {
            repository: repository.clone(),
            number: 7,
            head: reviewed.clone(),
            pull_request: Some(PullRequestKey::new(key.clone(), 7).unwrap()),
            head_ref_name: "feature".into(),
            head_repository: Some(key.clone()),
        };
        let pr: PullRequest = serde_json::from_value(serde_json::json!({
            "number":7,"title":"Fixture","state":"OPEN","headRefName":"feature","headRefOid":reviewed.as_str(),
            "headRepository":{"name":"repo"},"headRepositoryOwner":{"login":"owner"},"baseRefName":"main","updatedAt":"2026-10-15T00:00:00Z","url":"https://fixture.invalid/owner/repo/pull/7"
        })).unwrap();
        let mut state = State::new(
            Arc::new(crate::github::GitHubService::system("gh")),
            RepositoryService::system("git"),
        );
        state.target = Some(ReviewTarget {
            repository: key,
            worktree: repository.clone(),
            pull_request: Arc::new(pr),
        });
        state.range = Some(crate::repository::PullRequestRange {
            number: 7,
            base_branch: ValidatedBranchName::parse("main").unwrap(),
            head_mirror: ValidatedRefName::parse("refs/cagents/fixture/head").unwrap(),
            base_mirror: ValidatedRefName::parse("refs/cagents/fixture/base").unwrap(),
            head: reviewed.clone(),
            base_tip: reviewed.clone(),
            merge_base: reviewed,
        });
        state.load = LoadState::Ready;
        drop(state.offer_existing_checkout(target.clone(), plan.clone(), plan.notice().into()));
        assert_eq!(
            std::fs::read(repository.join(".git/config")).unwrap(),
            config,
            "offering the explicit upstream repair does not authorize configuration writes"
        );
        drop(state.update(super::super::Action::ExistingCheckout(Action::Open)));
        assert!(
            state.take_effects().is_empty(),
            "preparing or opening before confirmation grants no navigation"
        );
        let original_pr = Arc::clone(&state.target.as_ref().unwrap().pull_request);
        for source_change in [false, true] {
            let current = Arc::make_mut(&mut state.target.as_mut().unwrap().pull_request);
            if source_change {
                current.head_repository_owner.as_mut().unwrap().login = "different-owner".into();
            } else {
                current.head_ref_name = "renamed-branch".into();
            }
            drop(state.update(super::super::Action::ExistingCheckout(Action::Confirm)));
            assert!(
                !state.existing_checkout.busy(),
                "known branch/source changes cannot authorize an old plan at the same OID"
            );
            state.target.as_mut().unwrap().pull_request = Arc::clone(&original_pr);
        }
        let task = state.update(super::super::Action::ExistingCheckout(Action::Confirm));
        let reply = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let mut stream = iced::runtime::task::into_stream(task).unwrap();
                while let Some(action) = stream.next().await {
                    if let iced::runtime::Action::Output(
                        action @ super::super::Action::ExistingCheckout(Action::Finished { .. }),
                    ) = action
                    {
                        return action;
                    }
                }
                panic!("confirmation produced no receipt");
            });
        drop(state.update(reply));
        assert!(
            state.existing_checkout.completed.is_some(),
            "checkout did not produce a verified receipt: {:?}",
            state.existing_checkout.error
        );
        let receipt = state.existing_checkout.completed.as_ref().unwrap();
        assert_eq!(receipt.head(), &local);
        assert_eq!(receipt.disposition(), disposition);
        let mut writer_request = request;
        writer_request.expected_head = local.clone();
        let writer_plan = service
            .prepare_existing_pr_checkout(&writer_request, &cancel)
            .unwrap();
        let mut writer_target = target;
        writer_target.head = local.clone();
        assert!(
            checkout::verified_existing_path(&writer_target, &writer_plan, receipt).is_err(),
            "a preserve-local receipt cannot masquerade as a strict writer receipt even with the same head"
        );
        assert!(state.take_effects().is_empty());
        Arc::make_mut(&mut state.target.as_mut().unwrap().pull_request).head_ref_name =
            "renamed-branch".into();
        drop(state.update(super::super::Action::ExistingCheckout(Action::Open)));
        assert!(
            state.take_effects().is_empty(),
            "a verified receipt cannot override a newly observed PR branch identity"
        );
        state.target.as_mut().unwrap().pull_request = original_pr;
        drop(state.update(super::super::Action::ExistingCheckout(Action::Open)));
        assert_eq!(
            state.take_effects(),
            vec![Effect::OpenCheckout(repository.canonicalize().unwrap())]
        );
        assert_eq!(git(&repository, &["rev-parse", "HEAD"]), local.as_str());
        if repair_tracking {
            assert_eq!(
                git(
                    &repository,
                    &["config", "--local", "--get", "branch.feature.remote"]
                ),
                "origin"
            );
            assert_eq!(
                git(
                    &repository,
                    &["config", "--local", "--get", "branch.feature.merge"]
                ),
                "refs/heads/feature"
            );
            let after = git(&repository, &["config", "--local", "--list"]);
            let unrelated = after
                .lines()
                .filter(|line| {
                    !line.starts_with("branch.feature.remote=")
                        && !line.starts_with("branch.feature.merge=")
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(unrelated, config_values);
        } else {
            assert_eq!(
                std::fs::read(repository.join(".git/config")).unwrap(),
                config
            );
        }
        assert_eq!(std::fs::read(repository.join(".git/index")).unwrap(), index);
        assert_eq!(
            std::fs::read_to_string(repository.join("README")).unwrap(),
            "Unstaged local work\n"
        );
    }

    #[test]
    fn stale_checkout_receipts_and_cancel_requests_do_not_retire_an_accepted_new_operation() {
        let mut state = State::new(
            Arc::new(crate::github::GitHubService::system("gh")),
            RepositoryService::system("git"),
        );
        let ticket = state.fixture_existing_checkout_pending();
        let generation = state.generation;
        drop(
            state.update(super::super::Action::ExistingCheckout(Action::Finished {
                generation,
                ticket: ticket.wrapping_sub(1),
                result: Err("older checkout".into()),
            })),
        );
        assert!(state.existing_checkout.busy());
        assert!(state.restart_blocker().is_some());
        drop(state.update(super::super::Action::ExistingCheckout(Action::Cancel)));
        assert!(
            state
                .existing_checkout
                .cancellation
                .as_ref()
                .unwrap()
                .is_cancelled()
        );
        assert!(
            state.restart_blocker().is_some(),
            "a cancellation request does not certify Git settlement"
        );
        drop(
            state.update(super::super::Action::ExistingCheckout(Action::Finished {
                generation,
                ticket,
                result: Err("Current checkout preserved; reconciliation refused.".into()),
            })),
        );
        assert!(!state.existing_checkout.busy());
        assert!(state.restart_blocker().is_none());
        assert!(
            state
                .existing_checkout
                .error
                .as_deref()
                .unwrap()
                .contains("preserved")
        );
        assert!(
            state.take_effects().is_empty(),
            "refused or stale receipts never open a worktree"
        );
    }

    fn pending_checkout(runs_to_its_end: Option<&str>) -> (State, u64) {
        let mut state = State::new(
            Arc::new(crate::github::GitHubService::system("gh")),
            RepositoryService::system("git"),
        );
        let ticket = state.fixture_existing_checkout_pending();
        state.existing_checkout.runs_to_its_end = runs_to_its_end.map(Into::into);
        (state, ticket)
    }

    fn finish(state: &mut State, ticket: u64, error: &str) {
        let generation = state.generation;
        drop(
            state.update(super::super::Action::ExistingCheckout(Action::Finished {
                generation,
                ticket,
                result: Err(error.into()),
            })),
        );
    }

    /// Cancel checkout never claims to stop one that its device runs to its
    /// end, nor does what waits for it send the person to that button.
    #[test]
    fn a_checkout_its_device_cannot_stop_is_not_cancelled() {
        let (mut state, _) = pending_checkout(None);
        assert!(state.existing_checkout.cancellable());
        assert!(state.block_discussion_navigation());
        assert!(state.notice.as_deref().unwrap().contains("Cancel checkout"));

        let (mut state, ticket) = pending_checkout(Some("too old"));
        assert!(!state.existing_checkout.cancellable());
        assert!(state.block_discussion_navigation());
        let blocked = state.notice.as_deref().unwrap();
        assert!(blocked.contains("still being checked out"), "{blocked}");
        assert!(!blocked.contains("Cancel checkout"), "{blocked}");
        drop(state.update(super::super::Action::ExistingCheckout(Action::Cancel)));
        assert!(
            !state
                .existing_checkout_cancellation()
                .unwrap()
                .is_cancelled()
        );
        assert_eq!(state.existing_checkout_error(), None);

        // Over, it is dismissed as any other is.
        finish(&mut state, ticket, "refused");
        drop(state.update(super::super::Action::ExistingCheckout(Action::Cancel)));
        assert_eq!(state.existing_checkout_error(), None);
    }

    #[test]
    fn a_cancelled_checkout_is_told_as_its_device_reported_it() {
        for (outcome, inspect) in [
            (CHECKOUT_CANCELLED, false),
            (
                "The daemon closed the connection. The checkout may or may not have finished.",
                true,
            ),
        ] {
            let (mut state, ticket) = pending_checkout(None);
            drop(state.update(super::super::Action::ExistingCheckout(Action::Cancel)));
            let waiting = state.existing_checkout_error().unwrap().to_owned();
            assert!(waiting.contains("waiting"), "{waiting}");
            assert!(state.existing_checkout.busy());
            finish(&mut state, ticket, outcome);
            assert_eq!(state.existing_checkout_error(), Some(outcome));
            assert_eq!(state.existing_checkout.needs_inspection(), inspect);
        }
    }

    #[test]
    fn adopt_cancels_inflight_existing_checkout_and_rejects_stale_receipt_on_same_head_identity_change()
     {
        if isolated_fixture_case(concat!(
            module_path!(),
            "::",
            "adopt_cancels_inflight_existing_checkout_and_rejects_stale_receipt_on_same_head_identity_change"
        )) {
            return;
        }
        let fixture = ExistingCheckout::new();
        let plan = fixture.plan();
        let service = RepositoryService::system("git");
        let receipt = service
            .reconcile_existing_pr_checkout(&plan, &CancellationToken::new())
            .unwrap();
        for changed_source in [false, true] {
            for phase in 0..3 {
                let mut state = State::new(
                    Arc::new(crate::github::GitHubService::system("gh")),
                    RepositoryService::system("git"),
                );
                fixture.open_review(&mut state);
                let _ = state.take_effects();
                drop(state.offer_existing_checkout(
                    fixture.target(),
                    plan.clone(),
                    "Set upstream.".into(),
                ));
                let ticket = if phase == 1 {
                    Some(state.fixture_existing_checkout_pending())
                } else {
                    if phase == 2 {
                        let ticket = state.fixture_existing_checkout_pending();
                        let generation = state.generation;
                        drop(state.update(super::super::Action::ExistingCheckout(
                            Action::Finished {
                                generation,
                                ticket,
                                result: Ok(receipt.clone()),
                            },
                        )));
                        assert!(state.existing_checkout_completed().is_some());
                    }
                    None
                };
                let token = state.existing_checkout_cancellation();
                let mut refreshed = super::super::test_support::loaded(Vec::new(), Vec::new());
                refreshed.pull_request = fixture.pull_request();
                refreshed.context.head_oid = fixture.head.as_str().to_owned();
                refreshed.range = fixture.range();
                if changed_source {
                    refreshed
                        .pull_request
                        .head_repository_owner
                        .as_mut()
                        .unwrap()
                        .login = "other".into();
                } else {
                    refreshed.pull_request.head_ref_name = "renamed".into();
                }
                super::super::test_support::finish_load(&mut state, refreshed);
                if let Some(token) = token {
                    assert!(
                        token.is_cancelled(),
                        "in-flight reconciliation must cancel when PR branch/source changes"
                    );
                }
                match phase {
                    0 => {
                        drop(state.update(super::super::Action::ExistingCheckout(Action::Confirm)));
                    }
                    1 => {
                        let generation = state.generation;
                        drop(state.update(super::super::Action::ExistingCheckout(
                            Action::Finished {
                                generation,
                                ticket: ticket.unwrap(),
                                result: Ok(receipt.clone()),
                            },
                        )));
                        assert_eq!(
                            state.existing_checkout_error(),
                            Some(STALE_EXISTING_CHECKOUT_SETTLED_NOTICE),
                        );
                        // A subsequent refresh must not clobber the settled outcome notice.
                        let mut later = super::super::test_support::loaded(Vec::new(), Vec::new());
                        later.pull_request = fixture.pull_request();
                        later.context.head_oid = fixture.head.as_str().to_owned();
                        later.range = fixture.range();
                        later.pull_request.head_ref_name = "renamed-again".into();
                        super::super::test_support::finish_load(&mut state, later);
                        assert_eq!(
                            state.existing_checkout_error(),
                            Some(STALE_EXISTING_CHECKOUT_SETTLED_NOTICE),
                        );
                    }
                    _ => {
                        drop(state.update(super::super::Action::ExistingCheckout(Action::Open)));
                    }
                }
                assert!(!state.existing_checkout.busy());
                assert!(state.existing_checkout_completed().is_none());
                assert!(state.existing_checkout_error().is_some());
                assert!(state.take_effects().is_empty());
            }
        }
        // A settled reconciliation failure is preserved across later stale refreshes.
        let mut state = State::new(
            Arc::new(crate::github::GitHubService::system("gh")),
            RepositoryService::system("git"),
        );
        fixture.open_review(&mut state);
        let _ = state.take_effects();
        drop(state.offer_existing_checkout(fixture.target(), plan, "Set upstream.".into()));
        let ticket = state.fixture_existing_checkout_pending();
        let generation = state.generation;
        drop(
            state.update(super::super::Action::ExistingCheckout(Action::Finished {
                generation,
                ticket,
                result: Err("git refused fast-forward".into()),
            })),
        );
        let mut refreshed = super::super::test_support::loaded(Vec::new(), Vec::new());
        refreshed.pull_request = fixture.pull_request();
        refreshed.context.head_oid = fixture.head.as_str().to_owned();
        refreshed.range = fixture.range();
        refreshed.pull_request.head_ref_name = "renamed-after-error".into();
        super::super::test_support::finish_load(&mut state, refreshed);
        assert_eq!(
            state.existing_checkout_error(),
            Some("git refused fast-forward"),
        );
    }
}
