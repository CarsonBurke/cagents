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
            && self.pr_creation_project_is_open(origin.project)
            && matches!(self.cards.get(&origin.card), Some(CardRuntime::PullRequests(pane))
                if pane.project(&self.sidebar_model) == Some(origin.project)
                    && pane.review.selection_generation() == origin.generation
                    && pane.review.checkout_target_is_current(&origin.target))
    }

    fn pr_creation_project_is_open(&self, project_id: ProjectId) -> bool {
        let Some(project) = self.sidebar_model.project(project_id) else {
            return false;
        };
        !self.project_ui.closing.contains_key(&project_id)
            && !self.project_ui.removing.contains_key(&project.repository)
            && !self.project_ui.closed.contains(&project.repository)
    }

    pub(super) fn register_created_worktree(
        &mut self,
        project_id: ProjectId,
        worktree: &WorktreeRecord,
    ) {
        if let Some(session) = &self.session {
            session.save_worktrees([WorktreeState {
                id: worktree.id,
                project_id,
                generation: 0,
                path: worktree.path.clone(),
                branch: worktree.branch.as_deref().map(|branch| {
                    branch
                        .strip_prefix("refs/heads/")
                        .unwrap_or(branch)
                        .to_owned()
                }),
                existence: Existence::Open,
            }]);
        }
        if let Some(project) = self
            .sidebar_model
            .projects
            .iter_mut()
            .find(|project| project.id == project_id)
        {
            // A read of the repository can list it first.
            if project
                .worktrees
                .iter()
                .all(|row| row.id != worktree.id && row.path != worktree.path)
            {
                project
                    .worktrees
                    .push(SidebarWorktree::from_repository(worktree, None));
            }
        }
        self.sync_worktree_operation_rows();
    }

    pub(super) fn finish_stale_pr_worktree(
        &mut self,
        origin: &PrCheckoutOrigin,
        worktree: &WorktreeRecord,
        warnings: &[crate::process::ProcessFailure],
    ) -> Task<Message> {
        let mut notice = TransientNotice::warning(
            Raised::Asked,
            format!(
                "The checkout is ready, but the pull request changed while it was being made. Look it over before you use it: {}",
                worktree.path.display()
            ),
        );
        if !warnings.is_empty() {
            let details = warnings
                .iter()
                .map(|warning| match warning.stderr_reason() {
                    Some(line) => format!("{}: {line}", warning.message),
                    None => warning.message.clone(),
                })
                .collect::<Vec<_>>()
                .join("\n");
            notice = notice.with_details(details);
        }
        self.status = Some(notice);
        if !self.pr_creation_project_is_open(origin.project) {
            return Task::none();
        }
        let Some(repository) = self
            .sidebar_model
            .project(origin.project)
            .map(|project| project.repository.clone())
        else {
            return Task::none();
        };
        if crate::device::is_remote() {
            if self.window_exit.update_prepared {
                return Task::none();
            }
            if let Some(project) = self
                .sidebar_model
                .projects
                .iter_mut()
                .find(|project| project.id == origin.project)
            {
                project.reloading = true;
            }
            return self.repository_load_task(repository, Some(origin.project), false);
        }
        self.register_created_worktree(origin.project, worktree);
        if self.window_exit.update_prepared {
            return Task::none();
        }
        self.repository_load_task(repository, Some(origin.project), false)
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

    fn open_pr_for_checkout(app: &mut Cagents, card: CardId, number: u64) -> u64 {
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

    fn checkout_origin_for_current_pr(
        app: &mut Cagents,
        card: CardId,
        project: ProjectId,
        generation: u64,
    ) -> PrCheckoutOrigin {
        let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&card) else {
            panic!("review pane");
        };
        drop(pane.review.update(Action::Checkout));
        let effects = pane.review.take_effects();
        let [pull_request_review::Effect::Checkout(target)] = effects.as_slice() else {
            panic!("checkout effect");
        };
        let target = target.clone();
        PrCheckoutOrigin {
            card,
            project,
            generation,
            consent: crate::repository::PrWorktreeCreationConsent::new(
                target.head_repository.clone().unwrap(),
                crate::repository::ValidatedBranchName::parse(&target.head_ref_name).unwrap(),
                target.head.clone(),
                "origin".into(),
                true,
            )
            .unwrap(),
            target,
            notice: "Reviewed PR".into(),
        }
    }

    fn created_worktree_record(
        id: crate::model::WorktreeId,
        path: PathBuf,
        branch: &str,
    ) -> WorktreeRecord {
        WorktreeRecord {
            id,
            path,
            created_at_unix_ms: None,
            head_oid: Some("a".repeat(40)),
            branch: Some(branch.into()),
            detached: false,
            bare: false,
            lock: crate::repository::WorktreeLock {
                locked: false,
                reason: None,
            },
            prunable_reason: None,
        }
    }

    fn attach_test_session(app: &mut Cagents, project: ProjectId, directory: &Path) {
        let repository = app
            .sidebar_model
            .project(project)
            .map(|row| row.repository.clone())
            .unwrap_or_else(|| PathBuf::from("/repo"));
        let (session, _) = SessionRuntime::open(
            directory.join("state.sqlite3"),
            crate::model::BootId::new("test"),
        )
        .unwrap();
        session.save_project(ProjectState {
            id: project,
            generation: 0,
            name: "project".into(),
            repository,
            kind: ProjectKind::Git,
            existence: Existence::Open,
        });
        app.session = Some(session);
    }

    #[test]
    fn stale_pr_worktree_registers_and_reloads_without_hijacking_focus() {
        let state = tempfile::tempdir().unwrap();
        let (mut app, project) = super::super::tests::pull_request_test_app(&[1, 2]);
        app.active_workspace = Some(PathBuf::from("/repo"));
        let (card, _) = app.add_pull_requests_card("/repo".into());
        attach_test_session(&mut app, project, state.path());

        let g1 = open_pr_for_checkout(&mut app, card, 1);
        let origin = checkout_origin_for_current_pr(&mut app, card, project, g1);
        assert!(app.pr_creation_origin_is_current(&origin));

        // Reviewer steps to PR #2 before PR #1's worktree creation finishes.
        let g2 = open_pr_for_checkout(&mut app, card, 2);
        assert_ne!(g2, g1);
        assert!(!app.pr_creation_origin_is_current(&origin));

        let active_before = app.active_workspace.clone();
        let focused_before = app.workspace.focused();
        assert_eq!(focused_before, Some(card));
        let load_generation_before = app
            .repository_load
            .generations
            .get(&project)
            .copied()
            .unwrap_or(0);
        let worktree_id = crate::model::WorktreeId::new();
        let worktree_path = PathBuf::from("/worktrees/pr-1");

        drop(app.update(Message::PrWorktreeCreated {
            origin: Box::new(origin),
            repository: PathBuf::from("/repo"),
            worktree: created_worktree_record(
                worktree_id,
                worktree_path.clone(),
                "refs/heads/pr-1",
            ),
            warnings: Vec::new(),
        }));

        // Focus and review state stay on PR #2.
        assert_eq!(app.workspace.focused(), focused_before);
        assert_eq!(app.active_workspace, active_before);
        let Some(CardRuntime::PullRequests(pane)) = app.cards.get(&card) else {
            panic!("review pane");
        };
        assert_eq!(pane.review.selection_generation(), g2);
        assert_eq!(
            pane.review
                .target()
                .map(|target| target.pull_request.number),
            Some(2)
        );

        // The new worktree is registered in the sidebar and triggers a reload.
        let project_row = app.sidebar_model.project(project).unwrap();
        assert!(project_row.worktrees.iter().any(|row| {
            row.id == worktree_id
                && row.path == worktree_path
                && row.branch.as_deref() == Some("pr-1")
        }));
        assert!(project_row.reloading);
        assert!(
            app.repository_load
                .generations
                .get(&project)
                .copied()
                .unwrap_or(0)
                > load_generation_before
        );

        let session = app.session.as_ref().unwrap();
        session.flush(Duration::from_secs(5)).unwrap();
        let saved = session
            .operation_store()
            .load_worktree(worktree_id)
            .unwrap()
            .expect("stale PR worktree persisted");
        assert_eq!(saved.project_id, project);
        assert_eq!(saved.path, worktree_path);
        assert_eq!(saved.branch.as_deref(), Some("pr-1"));
        assert!(saved.existence.is_open());

        let notice = &app.notices.recent().next().unwrap().notice;
        assert_eq!(notice.severity, NoticeSeverity::Warning);
        assert!(
            notice.message.contains("changed while it was being made"),
            "{}",
            notice.message
        );
        assert!(
            notice.message.contains("/worktrees/pr-1"),
            "{}",
            notice.message
        );
    }

    #[test]
    fn stale_pr_worktree_drops_safely_when_origin_project_was_closed() {
        // Case 1: origin project already removed from the sidebar.
        let state = tempfile::tempdir().unwrap();
        let (mut app, project) = super::super::tests::pull_request_test_app(&[1]);
        app.active_workspace = Some(PathBuf::from("/repo"));
        let (card, _) = app.add_pull_requests_card("/repo".into());
        attach_test_session(&mut app, project, state.path());

        let g1 = open_pr_for_checkout(&mut app, card, 1);
        let origin = checkout_origin_for_current_pr(&mut app, card, project, g1);

        app.sidebar_model.projects.clear();
        app.project_ui.closed.insert(PathBuf::from("/repo"));
        assert!(!app.pr_creation_origin_is_current(&origin));

        let active_before = app.active_workspace.clone();
        let focused_before = app.workspace.focused();
        let worktree_id = crate::model::WorktreeId::new();
        drop(app.update(Message::PrWorktreeCreated {
            origin: Box::new(origin),
            repository: PathBuf::from("/repo"),
            worktree: created_worktree_record(
                worktree_id,
                PathBuf::from("/worktrees/pr-closed"),
                "refs/heads/pr-closed",
            ),
            warnings: Vec::new(),
        }));

        assert!(app.sidebar_model.projects.is_empty());
        assert!(app.sidebar_model.project(project).is_none());
        assert_eq!(app.repository_load.generations.get(&project), None);
        assert_eq!(app.active_workspace, active_before);
        assert_eq!(app.workspace.focused(), focused_before);
        let session = app.session.as_ref().unwrap();
        session.flush(Duration::from_secs(5)).unwrap();
        assert!(
            session
                .operation_store()
                .load_worktree(worktree_id)
                .unwrap()
                .is_none()
        );
        let notice = &app.notices.recent().next().unwrap().notice;
        assert_eq!(notice.severity, NoticeSeverity::Warning);
        assert!(
            notice.message.contains("changed while it was being made"),
            "{}",
            notice.message
        );
        drop(app);
        drop(state);

        // Case 2: origin project is still settling its close in the sidebar.
        let state = tempfile::tempdir().unwrap();
        let (mut app, project) = super::super::tests::pull_request_test_app(&[1]);
        app.active_workspace = Some(PathBuf::from("/repo"));
        let (card, _) = app.add_pull_requests_card("/repo".into());
        attach_test_session(&mut app, project, state.path());

        let g1 = open_pr_for_checkout(&mut app, card, 1);
        let origin = checkout_origin_for_current_pr(&mut app, card, project, g1);

        app.project_ui
            .closing
            .insert(project, PathBuf::from("/repo"));
        assert!(!app.pr_creation_origin_is_current(&origin));

        let worktrees_before = app.sidebar_model.project(project).unwrap().worktrees.len();
        let load_generation_before = app
            .repository_load
            .generations
            .get(&project)
            .copied()
            .unwrap_or(0);
        let closing_worktree_id = crate::model::WorktreeId::new();
        drop(app.update(Message::PrWorktreeCreated {
            origin: Box::new(origin),
            repository: PathBuf::from("/repo"),
            worktree: created_worktree_record(
                closing_worktree_id,
                PathBuf::from("/worktrees/pr-closing"),
                "refs/heads/pr-closing",
            ),
            warnings: Vec::new(),
        }));

        assert_eq!(
            app.sidebar_model.project(project).unwrap().worktrees.len(),
            worktrees_before
        );
        assert_eq!(
            app.repository_load
                .generations
                .get(&project)
                .copied()
                .unwrap_or(0),
            load_generation_before
        );
        let session = app.session.as_ref().unwrap();
        session.flush(Duration::from_secs(5)).unwrap();
        assert!(
            session
                .operation_store()
                .load_worktree(closing_worktree_id)
                .unwrap()
                .is_none()
        );
        drop(app);
        drop(state);

        // Case 3: origin project has a confirmed removal in flight.
        let state = tempfile::tempdir().unwrap();
        let (mut app, project) = super::super::tests::pull_request_test_app(&[1]);
        app.active_workspace = Some(PathBuf::from("/repo"));
        let (card, _) = app.add_pull_requests_card("/repo".into());
        attach_test_session(&mut app, project, state.path());

        let g1 = open_pr_for_checkout(&mut app, card, 1);
        let origin = checkout_origin_for_current_pr(&mut app, card, project, g1);

        app.project_ui
            .removing
            .insert(PathBuf::from("/repo"), Vec::new());
        assert!(!app.pr_creation_origin_is_current(&origin));

        let active_before = app.active_workspace.clone();
        let focused_before = app.workspace.focused();
        let worktrees_before = app.sidebar_model.project(project).unwrap().worktrees.len();
        let load_generation_before = app
            .repository_load
            .generations
            .get(&project)
            .copied()
            .unwrap_or(0);
        let removing_worktree_id = crate::model::WorktreeId::new();
        drop(app.update(Message::PrWorktreeCreated {
            origin: Box::new(origin),
            repository: PathBuf::from("/repo"),
            worktree: created_worktree_record(
                removing_worktree_id,
                PathBuf::from("/worktrees/pr-removing"),
                "refs/heads/pr-removing",
            ),
            warnings: Vec::new(),
        }));

        assert_eq!(app.active_workspace, active_before);
        assert_eq!(app.workspace.focused(), focused_before);
        assert_eq!(
            app.sidebar_model.project(project).unwrap().worktrees.len(),
            worktrees_before
        );
        assert_eq!(
            app.repository_load
                .generations
                .get(&project)
                .copied()
                .unwrap_or(0),
            load_generation_before
        );
        let session = app.session.as_ref().unwrap();
        session.flush(Duration::from_secs(5)).unwrap();
        assert!(
            session
                .operation_store()
                .load_worktree(removing_worktree_id)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn stale_pr_worktree_reloads_canonical_project_repository_not_request_path() {
        use cosmic::iced::futures::StreamExt;

        let temp = tempfile::tempdir().unwrap();
        let repo_root = temp.path().join("repo");
        std::fs::create_dir(&repo_root).unwrap();
        let init = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo_root)
            .args(["init", "--template=", "-b", "main"])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            init.status.success(),
            "{}",
            String::from_utf8_lossy(&init.stderr)
        );
        let canonical_root = repo_root.canonicalize().unwrap();
        let canonical_common_dir = canonical_root.join(".git");

        let (mut app, project) = super::super::tests::pull_request_test_app(&[1, 2]);
        app.sidebar_model.projects[0].repository = canonical_common_dir.clone();
        app.sidebar_model.projects[0].worktrees[0].path = canonical_root.clone();
        app.active_workspace = Some(canonical_root.clone());
        let (card, _) = app.add_pull_requests_card(canonical_common_dir.clone());
        attach_test_session(&mut app, project, temp.path());

        let g1 = open_pr_for_checkout(&mut app, card, 1);
        let origin = checkout_origin_for_current_pr(&mut app, card, project, g1);
        assert!(app.pr_creation_origin_is_current(&origin));

        let g2 = open_pr_for_checkout(&mut app, card, 2);
        assert_ne!(g2, g1);
        assert!(!app.pr_creation_origin_is_current(&origin));

        // Simulate a creation whose request.repository was a linked worktree
        // that has since been removed; reload must target the canonical
        // project.repository rather than the gone linked checkout.
        let deleted_linked = temp.path().join("deleted-linked-worktree");
        assert!(!deleted_linked.exists());

        let worktree_id = crate::model::WorktreeId::new();
        let worktree_path = temp.path().join("pr-1-worktree");
        let task = app.update(Message::PrWorktreeCreated {
            origin: Box::new(origin),
            repository: deleted_linked,
            worktree: created_worktree_record(worktree_id, worktree_path, "refs/heads/pr-1"),
            warnings: Vec::new(),
        });

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (loaded_project, result) = runtime.block_on(async move {
            tokio::time::timeout(Duration::from_secs(10), async move {
                let mut stream =
                    iced::runtime::task::into_stream(task).expect("reload task must run");
                while let Some(action) = stream.next().await {
                    if let iced::runtime::Action::Output(cosmic::Action::App(
                        Message::RepositoryLoaded {
                            project_id, result, ..
                        },
                    )) = action
                    {
                        return (project_id, result);
                    }
                }
                panic!("stale PR worktree update must emit RepositoryLoaded");
            })
            .await
            .expect("repository reload finishes promptly")
        });

        assert_eq!(loaded_project, project);
        let loaded = result
            .expect("reload must read canonical project.repository, not deleted linked checkout");
        assert_eq!(loaded.project.repository, canonical_common_dir);
    }

    #[test]
    fn stale_pr_worktree_persists_without_reloading_when_update_prepared() {
        let state = tempfile::tempdir().unwrap();
        let (mut app, project) = super::super::tests::pull_request_test_app(&[1]);
        app.active_workspace = Some(PathBuf::from("/repo"));
        let (card, _) = app.add_pull_requests_card("/repo".into());
        attach_test_session(&mut app, project, state.path());

        let g1 = open_pr_for_checkout(&mut app, card, 1);
        let origin = checkout_origin_for_current_pr(&mut app, card, project, g1);
        app.window_exit.update_prepared = true;
        assert!(!app.pr_creation_origin_is_current(&origin));

        let active_before = app.active_workspace.clone();
        let focused_before = app.workspace.focused();
        let load_generation_before = app
            .repository_load
            .generations
            .get(&project)
            .copied()
            .unwrap_or(0);
        let worktree_id = crate::model::WorktreeId::new();
        let worktree_path = PathBuf::from("/worktrees/pr-update");

        drop(app.update(Message::PrWorktreeCreated {
            origin: Box::new(origin),
            repository: PathBuf::from("/repo"),
            worktree: created_worktree_record(
                worktree_id,
                worktree_path.clone(),
                "refs/heads/pr-update",
            ),
            warnings: Vec::new(),
        }));

        assert_eq!(app.active_workspace, active_before);
        assert_eq!(app.workspace.focused(), focused_before);
        let project_row = app.sidebar_model.project(project).unwrap();
        assert!(
            project_row
                .worktrees
                .iter()
                .any(|row| row.id == worktree_id && row.path == worktree_path)
        );
        assert!(!project_row.reloading);
        assert_eq!(
            app.repository_load
                .generations
                .get(&project)
                .copied()
                .unwrap_or(0),
            load_generation_before
        );

        let session = app.session.as_ref().unwrap();
        session.flush(Duration::from_secs(5)).unwrap();
        let saved = session
            .operation_store()
            .load_worktree(worktree_id)
            .unwrap()
            .expect("stale PR worktree persisted while update prepared");
        assert_eq!(saved.project_id, project);
        assert_eq!(saved.path, worktree_path);
    }
}
