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

    pub(super) fn cancel_stale_pr_creations(&mut self) {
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

    pub(super) fn prepare_pr_checkout(
        &mut self,
        card: CardId,
        project: ProjectId,
        target: pull_request_review::CheckoutTarget,
    ) -> Task<Message> {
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
        let preparation = crate::model::OperationId::new();
        self.preparing_pr_checkouts.insert(card, preparation);
        self.status = Some(TransientNotice::progress(
            Raised::Asked,
            NoticeKey::PrCheckout(card),
            "Preparing PR checkout…",
        ));
        let store = self
            .session
            .as_ref()
            .map(|session| session.operation_store());
        cosmic::task::future(async move {
            let work = target.clone();
            let result = tokio::task::spawn_blocking(move || {
                crate::worktree_creation::prepare_pull_request(
                    store.as_deref(),
                    &work,
                    &CancellationToken::new(),
                )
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
        if self.preparing_pr_checkouts.get(&card) != Some(&preparation) {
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
    use crate::model::OperationId;
    use crate::pull_request_review::{Action, test_support};

    #[test]
    fn only_the_active_checkout_preparation_can_end_its_notice() {
        let (mut app, project) = super::super::tests::pull_request_test_app(&[1, 2]);
        let (card, _) = app.add_pull_requests_card("/repo".into());
        let review = |app: &mut Cagents, number| {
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
        };
        let checkout = || Message::PullRequestReview {
            card,
            action: Action::Checkout,
        };
        let finished = |preparation, generation, number| Message::PullRequestCheckoutReady {
            card,
            preparation,
            project,
            generation,
            target: Box::new(pull_request_review::CheckoutTarget::read_only(
                "/repo".into(),
                number,
                crate::repository::Oid::parse("a".repeat(40)).unwrap(),
            )),
            result: Err("the fixture preparation ended".into()),
        };

        let notice = |app: &Cagents| match app.cards.get(&card) {
            Some(CardRuntime::PullRequests(pane)) => {
                test_support::notice_text(&pane.review).map(str::to_owned)
            }
            _ => panic!("review pane"),
        };

        let first_generation = review(&mut app, 1);
        drop(app.update(checkout()));
        let first = app.preparing_pr_checkouts[&card];
        assert!(app.notices.has(NoticeKey::PrCheckout(card)));
        drop(app.update(checkout()));
        assert_eq!(app.preparing_pr_checkouts[&card], first);

        let second_generation = review(&mut app, 2);
        drop(app.update(checkout()));
        assert_eq!(app.preparing_pr_checkouts[&card], first);
        drop(app.update(finished(first, first_generation, 1)));
        assert!(!app.notices.has(NoticeKey::PrCheckout(card)));
        assert_eq!(notice(&app), None, "it was for the review left behind");

        drop(app.update(checkout()));
        let second = app.preparing_pr_checkouts[&card];
        assert_ne!(second, first);
        assert!(app.notices.has(NoticeKey::PrCheckout(card)));
        drop(app.update(finished(first, first_generation, 1)));
        assert_eq!(app.preparing_pr_checkouts[&card], second);
        assert!(app.notices.has(NoticeKey::PrCheckout(card)));
        drop(app.update(finished(second, second_generation, 2)));
        assert!(!app.preparing_pr_checkouts.contains_key(&card));
        assert!(!app.notices.has(NoticeKey::PrCheckout(card)));
        // What was prepared is no longer what this review is of.
        assert_eq!(
            notice(&app).as_deref(),
            Some(
                "Could not prepare PR checkout. The pull request changed while it was being prepared. Check it out again."
            )
        );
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
            "Preparing PR checkout…",
        ));
        assert_eq!(app.notices.severity(), Some(NoticeSeverity::Progress));
        let target = pull_request_review::CheckoutTarget::read_only(
            PathBuf::from("/nonexistent/repository"),
            7,
            crate::repository::Oid::parse("a".repeat(40)).unwrap(),
        );
        let preparation = OperationId::new();
        app.preparing_pr_checkouts.insert(card, preparation);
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
