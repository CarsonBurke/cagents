//! The built-in Permission reviewer's switches: the Automations pane's
//! card, and a session's own switch beside its prompt.
use super::*;
use crate::permission_review_ui::{Action, Effect};

impl Cagents {
    pub(super) fn update_permission_reviewer(&mut self, action: Action) -> Task<Message> {
        let Some(Effect { sequence, request }) = self.permission_reviewer.update(action) else {
            return Task::none();
        };
        let context = super::automation_ui::transport::Context::capture();
        iced::Task::future(async move {
            tokio::task::spawn_blocking(move || {
                let activity = super::request_failure::Activity::ReviewPermissions;
                let scoped = context.is_scoped();
                context
                    .connect(activity)?
                    .permission_reviewer(request)
                    .map_err(|error| super::request_failure::message(error, activity, scoped))
            })
            .await
            .unwrap_or_else(|error| Err(error.to_string()))
        })
        .then(move |result| {
            cosmic::task::message(Message::PermissionReviewer(Action::Received {
                sequence,
                result: Arc::new(result),
            }))
        })
    }

    /// Whether the reviewer answers the prompts of the conversation `target`
    /// shows, as its prompt says: `None` while the reviewer is off.
    pub(super) fn permission_reviewer_for(
        &self,
        session: crate::model::TerminalId,
    ) -> Option<crate::permission_review_ui::SessionReview> {
        self.permission_reviewer.reviews(session)
    }

    /// Reads the reviewer's status again while an open conversation waits
    /// on a prompt it may answer, so the prompt says when it was left for
    /// the person, and the status stays current while it decides.
    pub(super) fn permission_reviewer_subscription(&self) -> Subscription<Message> {
        if !self.refresh_ui.focused {
            return Subscription::none();
        }
        let waiting = self.cards.values().filter_map(|runtime| match runtime {
            CardRuntime::Chat(runtime) => Some((runtime.session.id, runtime.waiting_requests())),
            _ => None,
        });
        if !self.permission_reviewer.deciding(waiting) {
            return Subscription::none();
        }
        cosmic::iced::time::every(REFRESH).map(|_| Message::PermissionReviewer(Action::Refresh))
    }
}

/// How often a waiting prompt's reviewer status is read again: well within
/// the minute the reviewer has to decide it.
const REFRESH: Duration = Duration::from_secs(5);
