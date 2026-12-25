//! PR checkout preparation uses the loaded review's identity. The shared
//! creation dialog and journal remain the owners of new-worktree effects.
use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrCheckoutOrigin {
    pub(super) card: CardId,
    pub(super) project: ProjectId,
    pub(super) generation: u64,
    pub(super) target: pull_request_review::CheckoutTarget,
    pub(super) consent: crate::repository::PrWorktreeCreationConsent,
    pub(super) notice: String,
}

/// A checkout being prepared for the review a pane shows.
pub(super) struct PreparingPrCheckout {
    pub(super) id: crate::model::OperationId,
    /// The review it is for, by its pane's
    /// [`selection_generation`](pull_request_review::State::selection_generation).
    generation: u64,
    pub(super) cancellation: CancellationToken,
}

impl PreparingPrCheckout {
    pub(super) fn new(generation: u64) -> Self {
        Self {
            id: crate::model::OperationId::new(),
            generation,
            cancellation: CancellationToken::new(),
        }
    }
}

impl Cagents {
    pub(super) fn has_review_checkout_blocker(&self, card: CardId) -> bool {
        matches!(self.cards.get(&card), Some(CardRuntime::PullRequests(pane)) if pane.review.restart_blocker().is_some())
            || self
                .worktree_operations
                .values()
                .any(|operation| operation.pr_creation_running(card))
    }

    pub(super) fn review_checkout_blocker(&self, card: CardId) -> Option<String> {
        let reason = if let Some(CardRuntime::PullRequests(pane)) = self.cards.get(&card)
            && let Some(reason) = pane.review.restart_blocker()
        {
            Some(reason)
        } else {
            self.worktree_operations
                .values()
                .any(|operation| operation.pr_creation_running(card))
                .then_some("This pull request's worktree is still being created. Try again once it's done.")
        }?;
        Some(match self.notice_pane_name(card) {
            Some(pane) => format!("{pane}: {reason}"),
            None => reason.to_owned(),
        })
    }

    pub(super) fn pr_creation_origin_is_current(&self, origin: &PrCheckoutOrigin) -> bool {
        !self.window_exit.update_prepared
            && !self.project_ui.closing.contains_key(&origin.project)
            && self.sidebar_model.project(origin.project).is_some()
            && matches!(self.cards.get(&origin.card), Some(CardRuntime::PullRequests(pane))
                if pane.project(&self.sidebar_model) == Some(origin.project)
                    && pane.review.selection_generation() == origin.generation
                    && pane.review.checkout_target_is_current(&origin.target))
    }

    /// Stops the checkouts, prepared or being created, of reviews their panes
    /// have left.
    pub(super) fn cancel_stale_pr_checkouts(&mut self) {
        self.cancel_stale_pr_preparations();
        let stale = self
            .worktree_operations
            .iter()
            .filter_map(|(id, operation)| {
                operation
                    .pr_origin()
                    .filter(|origin| !self.pr_creation_origin_is_current(origin))
                    .map(|origin| (*id, self.cards.contains_key(&origin.card)))
            })
            .collect::<Vec<_>>();
        for (id, changed) in stale {
            let goes_on = self
                .worktree_operations
                .get_mut(&id)
                .is_some_and(|operation| operation.outlive_pull_request(changed));
            if !goes_on {
                drop(self.cancel_worktree_operation(id));
            }
        }
    }

    /// Nothing would come of preparing the checkout of a review its pane has
    /// left, and it would keep Check out pull request from the next one.
    fn cancel_stale_pr_preparations(&mut self) {
        let stale = self
            .preparing_pr_checkouts
            .iter()
            .filter(|(card, preparing)| {
                !matches!(self.cards.get(*card), Some(CardRuntime::PullRequests(pane))
                    if pane.review.selection_generation() == preparing.generation)
            })
            .map(|(card, _)| *card)
            .collect::<Vec<_>>();
        for card in stale {
            self.stop_preparing_pr_checkout(card);
        }
    }

    /// Cancels the checkout `card` is preparing, if any, and withdraws its
    /// notice: its answer, should it still come, is no longer waited for.
    pub(super) fn stop_preparing_pr_checkout(&mut self, card: CardId) {
        if let Some(preparing) = self.preparing_pr_checkouts.remove(&card) {
            preparing.cancellation.cancel();
            self.resolve_notice(NoticeKey::PrCheckout(card));
        }
    }

    pub(super) fn prepare_pr_checkout(
        &mut self,
        card: CardId,
        project: ProjectId,
        target: pull_request_review::CheckoutTarget,
    ) -> Task<Message> {
        self.cancel_stale_pr_preparations();
        if self.preparing_pr_checkouts.contains_key(&card) {
            return Task::none();
        }
        let Some(CardRuntime::PullRequests(pane)) = self.cards.get(&card) else {
            return Task::none();
        };
        let generation = pane.review.selection_generation();
        if !pane.review.checkout_target_is_current(&target) {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "The reviewed PR branch or source is unavailable or changed. Check it out again once the review updates.",
            ));
            return Task::none();
        }
        let preparing = PreparingPrCheckout::new(generation);
        let preparation = preparing.id;
        let cancellation = preparing.cancellation.clone();
        self.preparing_pr_checkouts.insert(card, preparing);
        self.status = Some(TransientNotice::progress(
            Raised::Asked,
            NoticeKey::PrCheckout(card),
            format!("Fetching pull request #{} to check it out…", target.number),
        ));
        cosmic::task::future(async move {
            let work = target.clone();
            let result = tokio::task::spawn_blocking(move || {
                crate::worktree_creation::prepare_pull_request(&work, &cancellation)
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            Message::PullRequestCheckoutReady {
                card,
                preparation,
                project,
                generation,
                target: Box::new(target),
                result: result.map(Box::new),
            }
        })
    }

    pub(super) fn pr_checkout_ready(
        &mut self,
        card: CardId,
        preparation: crate::model::OperationId,
        project: ProjectId,
        generation: u64,
        target: pull_request_review::CheckoutTarget,
        result: Result<pull_request_review::checkout::PreparedCheckout, String>,
    ) -> Task<Message> {
        if self
            .preparing_pr_checkouts
            .get(&card)
            .is_none_or(|preparing| preparing.id != preparation)
        {
            return Task::none();
        }
        self.preparing_pr_checkouts.remove(&card);
        self.resolve_notice(NoticeKey::PrCheckout(card));
        // A close owns the pane before the focus handoff retires its runtime.
        if self.pane_close_owned(card) {
            return Task::none();
        }
        let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card) else {
            return Task::none();
        };
        if pane.project(&self.sidebar_model) != Some(project)
            || pane.review.selection_generation() != generation
        {
            return Task::none();
        }
        if !pane.review.checkout_target_is_current(&target) {
            pane.review.report_checkout_error(
                "The pull request changed while it was being prepared. Check it out again.".into(),
            );
            return Task::none();
        }
        if self.window_exit.update_prepared {
            if let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card) {
                pane.review.report_checkout_error(
                    "Checkout preparation paused for the update. Prepare it again after cancelling the update."
                        .into(),
                );
            }
            return Task::none();
        }
        match result.and_then(|plan| plan.into_plan(true)) {
            Ok(pull_request_review::checkout::PreparedPlan::ReconcileExisting {
                reconciliation,
                notice,
            }) => {
                let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card) else {
                    return Task::none();
                };
                let focus = pane
                    .review
                    .offer_existing_checkout(target, *reconciliation, notice);
                // The offer arrives after preparing; it takes the keyboard
                // only from someone still in its pane, where it shows, with
                // nothing over it, such as the review popover.
                if self.workspace.focused() != Some(card)
                    || self.pane_content_inputs_blocked(card)
                    || !matches!(self.cards.get(&card), Some(CardRuntime::PullRequests(pane))
                        if self.review_summary_shown(card, pane)
                            && pane.review.review_escape().is_none())
                {
                    return Task::none();
                }
                focus
                    .map(move |action| Message::PullRequestReview { card, action })
                    .map(cosmic::Action::App)
            }
            Ok(pull_request_review::checkout::PreparedPlan::CreateNew {
                repository,
                branch_input,
                base,
                creation_consent,
                notice,
            }) => {
                let consent = *creation_consent.expect("into_plan(true) enforces PR consent");
                let origin = PrCheckoutOrigin {
                    card,
                    project,
                    generation,
                    target,
                    consent,
                    notice: notice.clone(),
                };
                let task = self.open_worktree_dialog(
                    project,
                    repository,
                    WorktreeDraft {
                        branch: branch_input,
                        base,
                        destination: String::new(),
                        pr_checkout: Some(origin),
                        ..WorktreeDraft::default()
                    },
                    None,
                );
                if let Some(dialog) = &mut self.dialogs.worktree {
                    dialog.set_checkout_notice(notice);
                }
                task
            }
            Err(error) => {
                if let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card) {
                    pane.review.report_checkout_error(error);
                }
                Task::none()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pull_request_review::{Action, test_support};

    fn review(app: &mut Cagents, card: CardId, number: u64) -> u64 {
        let mut loaded = test_support::loaded(Vec::new(), Vec::new());
        loaded.pull_request = test_support::pull_request(number);
        loaded.pull_request.head_repository =
            Some(crate::github::GitHubHeadRepository { name: "r".into() });
        loaded.pull_request.head_repository_owner = Some(crate::github::GitHubActor {
            login: "o".into(),
            name: None,
            is_bot: false,
        });
        loaded.range.number = number;
        let target = pull_request_review::ReviewTarget {
            pull_request: Arc::new(loaded.pull_request.clone()),
            ..test_support::target(number)
        };
        let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&card) else {
            panic!("review pane");
        };
        drop(pane.review.update(Action::Open(target)));
        let generation = pane.review.selection_generation();
        drop(pane.review.update(Action::Loaded {
            generation,
            load: 1,
            result: Ok(Arc::new(loaded)),
        }));
        drop(pane.review.take_effects());
        generation
    }

    fn notice(app: &Cagents, card: CardId) -> Option<String> {
        match app.cards.get(&card) {
            Some(CardRuntime::PullRequests(pane)) => {
                test_support::notice_text(&pane.review).map(str::to_owned)
            }
            _ => panic!("review pane"),
        }
    }

    fn target(number: u64) -> pull_request_review::CheckoutTarget {
        pull_request_review::CheckoutTarget::read_only(
            "/repo".into(),
            number,
            crate::repository::Oid::parse("a".repeat(40)).unwrap(),
        )
    }

    #[test]
    fn only_the_active_checkout_preparation_can_end_its_notice() {
        let (mut app, project) = super::super::tests::pull_request_test_app(&[1, 2]);
        let (card, _) = app.add_pull_requests_card("/repo".into());
        let checkout = || Message::PullRequestReview {
            card,
            action: Action::Checkout,
        };
        let finished = |preparation, generation, number| Message::PullRequestCheckoutReady {
            card,
            preparation,
            project,
            generation,
            target: Box::new(target(number)),
            result: Err("the fixture preparation ended".into()),
        };

        let first_generation = review(&mut app, card, 1);
        drop(app.update(checkout()));
        let first = app.preparing_pr_checkouts[&card].id;
        let first_work = app.preparing_pr_checkouts[&card].cancellation.clone();
        assert!(app.notices.has(NoticeKey::PrCheckout(card)));
        drop(app.update(checkout()));
        assert_eq!(app.preparing_pr_checkouts[&card].id, first);
        assert!(!first_work.is_cancelled(), "asking again changes nothing");

        let second_generation = review(&mut app, card, 2);
        drop(app.update(checkout()));
        let second = app.preparing_pr_checkouts[&card].id;
        assert_ne!(second, first, "the review shown now is prepared at once");
        assert!(first_work.is_cancelled());
        assert!(app.notices.has(NoticeKey::PrCheckout(card)));
        drop(app.update(finished(first, first_generation, 1)));
        assert_eq!(app.preparing_pr_checkouts[&card].id, second);
        assert!(app.notices.has(NoticeKey::PrCheckout(card)));
        assert_eq!(
            notice(&app, card),
            None,
            "it was for the review left behind"
        );
        drop(app.update(finished(second, second_generation, 2)));
        assert!(!app.preparing_pr_checkouts.contains_key(&card));
        assert!(!app.notices.has(NoticeKey::PrCheckout(card)));
        // What was prepared is no longer what this review is of.
        assert_eq!(
            notice(&app, card).as_deref(),
            Some(
                "Could not prepare PR checkout. The pull request changed while it was being prepared. Check it out again."
            )
        );

        // Leaving the review stops the work and its notice, and leaves the
        // control free for the next review.
        drop(app.update(checkout()));
        let left = app.preparing_pr_checkouts[&card].cancellation.clone();
        drop(app.update(Message::PullRequestReview {
            card,
            action: Action::Close,
        }));
        assert!(left.is_cancelled());
        assert!(!app.preparing_pr_checkouts.contains_key(&card));
        assert!(!app.notices.has(NoticeKey::PrCheckout(card)));
    }

    /// Cancel stands with the notice, in the row and in Notices, stops the
    /// work itself, and leaves the control ready to be pressed again.
    #[test]
    fn fetching_a_pull_request_to_check_out_can_be_cancelled() {
        let (mut app, project) = super::super::tests::pull_request_test_app(&[1]);
        app.settings.show_status_bar = true;
        app.notices.clear();
        let (card, _) = app.add_pull_requests_card("/repo".into());
        drop(app.workspace.focus(card));
        let generation = review(&mut app, card, 1);
        let checkout = || Message::PullRequestReview {
            card,
            action: Action::Checkout,
        };
        for listed in [false, true] {
            drop(app.update(checkout()));
            let preparing = &app.preparing_pr_checkouts[&card];
            let (preparation, work) = (preparing.id, preparing.cancellation.clone());
            assert_eq!(
                app.notice_row_says(),
                Some((
                    "Fetching pull request #1 to check it out…".into(),
                    vec!["Cancel".into()],
                    0
                ))
            );
            if listed {
                drop(app.update(Message::ChromeUi(chrome_ui::Action::ToggleNotices)));
            }
            let entry = app.notices.recent().next().unwrap();
            let [cancel] = &app.entry_actions(entry)[..] else {
                panic!("Cancel alone: its pane is in front");
            };
            let cancel = cancel.message.clone();
            assert!(!work.is_cancelled());
            drop(app.update(cancel.clone()));
            assert!(work.is_cancelled());
            assert!(!app.preparing_pr_checkouts.contains_key(&card));
            assert!(!app.notices.has(NoticeKey::PrCheckout(card)));
            assert_eq!(app.notice_row_says(), None);
            // Nor does its late answer, or a second press, say anything.
            drop(app.update(cancel));
            drop(app.update(Message::PullRequestCheckoutReady {
                card,
                preparation,
                project,
                generation,
                target: Box::new(target(1)),
                result: Err("The checkout was cancelled.".into()),
            }));
            assert_eq!(app.notice_row_says(), None);
            assert_eq!(notice(&app, card), None);
        }
    }

    /// Preparing shows as work under way until it ends, however it ends:
    /// here for a review that was left behind meanwhile, whose outcome shows
    /// nowhere.
    #[test]
    fn a_finished_preparation_withdraws_its_progress_notice() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = CardId::new();
        app.report_notice(TransientNotice::progress(
            Raised::Background,
            NoticeKey::PrCheckout(card),
            "Fetching pull request #7 to check it out…",
        ));
        assert_eq!(app.notices.severity(), Some(NoticeSeverity::Progress));
        let target = pull_request_review::CheckoutTarget::read_only(
            PathBuf::from("/nonexistent/repository"),
            7,
            crate::repository::Oid::parse("a".repeat(40)).unwrap(),
        );
        let preparing = PreparingPrCheckout::new(0);
        let preparation = preparing.id;
        app.preparing_pr_checkouts.insert(card, preparing);
        drop(app.pr_checkout_ready(
            card,
            preparation,
            ProjectId::new(),
            0,
            target,
            Err("refused".into()),
        ));
        assert!(!app.notices.has(NoticeKey::PrCheckout(card)));
    }
}
