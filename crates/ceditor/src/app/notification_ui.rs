//! Standalone editor routing for the shared daemon notification broker.
use super::*;
use cagents::notifications::{self, Target, review::ReviewRequest};
use cagents_ui_kit::notifications_ui;

#[derive(Debug, Clone)]
pub enum Action {
    Observed(notifications_ui::Action),
    /// The observer took in what is in front, or what was read.
    Focus,
    Verified {
        request: ReviewRequest,
        result: Result<(), String>,
    },
    Reported(Result<(), String>),
}

#[derive(Default)]
pub(super) struct State {
    pub observer: notifications_ui::Observer,
    snapshot: notifications::Snapshot,
    pending: Option<ReviewRequest>,
    verifying: bool,
    /// Failures in a row to pass on the review requests this window found.
    pub report_outage: notifications_ui::Outage,
}

impl Editor {
    pub(super) fn notification_action(&mut self, action: Action) -> Task<Message> {
        let next = if matches!(action, Action::Observed(_)) {
            self.notifications
                .observer
                .next()
                .map(|action| Message::Notification(Action::Observed(action)))
                .map(cosmic::Action::App)
        } else {
            Task::none()
        };
        let task = match action {
            Action::Observed(notifications_ui::Action::Snapshot(snapshot)) => {
                self.notifications.snapshot = snapshot;
                self.set_notice(NoticeSource::ReviewWatch, None);
                Task::none()
            }
            Action::Observed(notifications_ui::Action::Activated(Target::PullRequest(request))) => {
                self.notifications.pending = Some(request);
                self.notifications.verifying = false;
                self.set_notice(NoticeSource::RequestedReview, None);
                self.open_requested_review()
            }
            Action::Observed(notifications_ui::Action::Activated(
                Target::Session(_)
                | Target::SessionInbox(_)
                | Target::AgentRun(_)
                | Target::Automation { .. }
                | Target::MergedWorktree(_),
            )) => Task::none(),
            Action::Observed(notifications_ui::Action::ActivateWindow(token)) => {
                self.raise_window(token)
            }
            Action::Observed(notifications_ui::Action::Failed(error)) => {
                self.announce(NoticeSource::ReviewWatch, format!("Review alerts: {error}"));
                Task::none()
            }
            Action::Reported(Err(error)) => {
                // As for the watch: a restarting daemon is not worth a notice.
                tracing::warn!(%error, "review requests were not reported");
                if self
                    .notifications
                    .report_outage
                    .failed(std::time::Instant::now())
                {
                    self.set_notice(
                        NoticeSource::ReviewReport,
                        Some(format!("Review alerts: {error}")),
                    );
                }
                Task::none()
            }
            Action::Verified { request, result } => {
                if self.notifications.pending.as_ref() != Some(&request) {
                    return Task::none();
                }
                self.notifications.verifying = false;
                if let Err(error) = result {
                    self.notifications.pending = None;
                    self.set_notice(
                        NoticeSource::RequestedReview,
                        Some(format!("Review alerts: {error}")),
                    );
                    Task::none()
                } else {
                    self.open_verified_review(request)
                }
            }
            Action::Reported(Ok(())) => {
                self.notifications.report_outage = Default::default();
                self.set_notice(NoticeSource::ReviewReport, None);
                Task::none()
            }
            Action::Focus => Task::none(),
        };
        Task::batch([next, task])
    }

    fn requested_review_tab(&self, request: &ReviewRequest) -> Option<CardId> {
        self.tabs
            .iter()
            .find(|tab| {
                tab.review
                    .review_request_repository()
                    .is_some_and(|key| key.same_repository(&request.repository_key()))
            })
            .map(|tab| tab.id)
    }

    /// Dismissing the notice that a review alert waits for its repository
    /// gives up on the alert too, or opening that repository much later would
    /// jump to it.
    pub(super) fn dismiss_requested_review(&mut self) {
        if self
            .sourced_notices
            .remove(&NoticeSource::RequestedReview)
            .is_some()
        {
            self.notifications.pending = None;
        }
    }

    /// Runs after every message, so that the alert opens as soon as its
    /// repository does.
    pub(super) fn open_requested_review(&mut self) -> Task<Message> {
        let Some(request) = self.notifications.pending.as_ref() else {
            return Task::none();
        };
        if self.modal_open() || self.notifications.verifying {
            return Task::none();
        }
        if self.requested_review_tab(request).is_none() {
            // The saved tabs may be about to bring it back.
            if !self.restoring_session {
                self.announce(NoticeSource::RequestedReview, "Open this review's repository to continue. The alert will be checked against your current GitHub account before opening.".into());
            }
            return Task::none();
        }
        let request = request.clone();
        self.notifications.verifying = true;
        self.set_notice(NoticeSource::RequestedReview, None);
        let checked = request.clone();
        iced::Task::perform(notifications::review::verify(checked), move |result| {
            Message::Notification(Action::Verified {
                request: request.clone(),
                result: result.map(|_| ()),
            })
        })
        .map(cosmic::Action::App)
    }

    fn open_verified_review(&mut self, request: ReviewRequest) -> Task<Message> {
        if self.modal_open() {
            return Task::none();
        }
        let Some(id) = self.requested_review_tab(&request) else {
            return Task::none();
        };
        self.notifications.pending = None;
        self.sidebar_open = true;
        self.sidebar_panel = WorktreePanel::PullRequests;
        let focus = self.select_tab(id);
        let review =
            self.handle_review(id, pull_request_review::Action::OpenNumber(request.number));
        let ids = self
            .notifications
            .snapshot
            .notices
            .iter()
            .filter(|notice| notice.event.target == Target::PullRequest(request.clone()))
            .map(|notice| notice.id)
            .collect::<Vec<_>>();
        let acknowledge = self
            .notifications
            .observer
            .acknowledge(ids)
            .map(|_| Message::Notification(Action::Focus))
            .map(cosmic::Action::App);
        Task::batch([
            focus,
            review,
            acknowledge,
            iced::Task::done(cosmic::Action::Cosmic(cosmic::app::Action::Activate(
                String::new(),
            ))),
        ])
    }

    pub(super) fn report_review_requests(&mut self) -> Task<Message> {
        let requests = self.review_requests.take_observed();
        if !self.settings.notifications.enabled || !self.settings.notifications.review_requests {
            return self.open_requested_review();
        }
        if let Err(error) = self.notifications.observer.start() {
            self.announce(NoticeSource::ReviewWatch, format!("Review alerts: {error}"));
            return self.open_requested_review();
        }
        let report = if requests.is_empty() {
            Task::none()
        } else {
            iced::Task::perform(
                notifications::review::report(notifications::review::StampedRequests {
                    destination: self.notifications.observer.destination(),
                    requests,
                }),
                |result| Message::Notification(Action::Reported(result)),
            )
            .map(cosmic::Action::App)
        };
        Task::batch([
            report,
            self.notification_focus(),
            self.open_requested_review(),
        ])
    }

    pub(super) fn notification_focus(&self) -> Task<Message> {
        let target = self
            .window_focused
            .then_some(self.active)
            .flatten()
            .and_then(|id| {
                let tab = self.tabs.iter().find(|tab| tab.id == id)?;
                if !self.sidebar_open || self.sidebar_panel != WorktreePanel::PullRequests {
                    return None;
                }
                let target = tab.review.target()?;
                self.review_requests
                    .target(&target.repository, target.pull_request.number)
            });
        let changed = self.notifications.observer.focused_target() != target;
        let read = notifications::focused_notice_ids(
            &self.notifications.snapshot,
            target.as_ref(),
            None,
            changed,
            self.settings.notifications.while_focused,
        );
        iced::Task::batch([
            self.notifications.observer.focus(target),
            self.notifications.observer.acknowledge(read),
        ])
        .map(|_| Message::Notification(Action::Focus))
        .map(cosmic::Action::App)
    }
}
