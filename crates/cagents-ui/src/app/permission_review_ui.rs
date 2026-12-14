//! The built-in Permission reviewer's switches: the Automations pane's
//! card, and a session's own switch beside its prompt.
use super::*;
use crate::permission_review_ui::{Action, Effect};

impl Cagents {
    pub(super) fn update_permission_reviewer(&mut self, action: Action) -> Task<Message> {
        if let Action::OpenSession(session) = action {
            return self.open_session_link(session.to_string());
        }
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

    /// The reviewer's card, naming the sessions open in this window.
    pub(super) fn permission_reviewer_view(&self) -> Element<'_, Message> {
        let titles: HashMap<crate::model::TerminalId, &str> = self
            .durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open())
            .filter_map(|card| {
                Some((
                    super::notification_ui::card_session(card)?,
                    self.card_display_title(card),
                ))
            })
            .collect();
        self.permission_reviewer
            .view(
                |session| titles.get(&session).map(|title| (*title).to_owned()),
                crate::chat::now_ms().unwrap_or(0),
            )
            .map(Message::PermissionReviewer)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ChannelId, ProjectChannel};

    fn rows(app: &Cagents) -> Vec<ChannelId> {
        app.sidebar_model.projects[0]
            .channels
            .iter()
            .map(|channel| channel.id)
            .collect()
    }

    #[test]
    fn exit_leaves_time_for_queued_permission_switches() {
        let (mut app, _) = super::super::tests::alt_tab_test_app();
        let window = window::Id::unique();
        app.core.set_main_window_id(Some(window));
        let first = app
            .permission_reviewer
            .update(Action::Session {
                session: crate::model::TerminalId::new(),
                enabled: false,
            })
            .unwrap();
        assert!(
            app.permission_reviewer
                .update(Action::Session {
                    session: crate::model::TerminalId::new(),
                    enabled: false,
                })
                .is_none()
        );

        drop(app.close_application(None));
        assert_eq!(app.core.main_window_id(), None);
        drop(app.update(Message::WindowClosed(window)));
        drop(app.update(Message::LanguageServersReaped));
        assert!(!app.exit.unwrap().is_complete());

        // A settled request releases the next one, even after the window closes.
        for sequence in [first.sequence, first.sequence + 1] {
            drop(app.update(Message::PermissionReviewer(Action::Received {
                sequence,
                result: Arc::new(Err("offline".into())),
            })));
            assert_eq!(app.exit.unwrap().is_complete(), sequence != first.sequence);
        }
    }

    /// An internal channel, such as the reviewer's, gets no sidebar row, and
    /// a workspace left in one moves to a channel the person works in.
    #[test]
    fn an_internal_channel_has_no_row_and_is_never_left_selected() {
        let (mut app, person) = super::super::tests::alt_tab_test_app();
        let reviewer = ChannelId::new();
        let durable = Arc::make_mut(&mut app.durable);
        let project = durable.channels[0].project_id;
        durable.channels.push(ProjectChannel {
            title_source: crate::model::ChannelTitleSource::Manual,
            id: reviewer,
            project_id: project,
            title: crate::permission_review::NAME.into(),
            ordinal: 1,
            shared: false,
            cards: Vec::new(),
            focused: None,
            checkout: None,
        });
        durable.active_channel = Some(reviewer);
        let repository = app.sidebar_model.projects[0].repository.clone();
        app.workspace_model
            .channels
            .push(crate::workspace_model::ModelChannel {
                id: reviewer,
                repository,
                title: crate::permission_review::NAME.into(),
                title_source: crate::model::ChannelTitleSource::Manual,
                ordinal: 1,
                checkout: None,
                internal: false,
                agent_title: None,
            });
        app.refresh_sidebar_channels();
        assert_eq!(rows(&app).len(), 2, "an ordinary channel until marked");
        drop(app.leave_internal_channel());
        assert_eq!(app.durable.active_channel, Some(reviewer));

        app.workspace_model.channels.last_mut().unwrap().internal = true;
        app.refresh_sidebar_channels();
        assert_eq!(rows(&app), vec![person]);
        drop(app.leave_internal_channel());
        assert_eq!(
            app.durable.active_channel,
            Some(person),
            "the workspace leaves the channel it can no longer show"
        );
    }

    /// A window restored with the reviewer's channel selected, from before
    /// the daemon marked it, leaves it on the snapshot that marks it, though
    /// absorbing the mark changes nothing else the window keeps.
    #[test]
    fn a_window_in_the_reviewers_channel_leaves_it_on_the_snapshot_that_marks_it() {
        let (mut app, person) = super::super::tests::alt_tab_test_app();
        let reviewer = ChannelId::new();
        let durable = Arc::make_mut(&mut app.durable);
        let project = durable.channels[0].project_id;
        durable.channels.push(ProjectChannel {
            title_source: crate::model::ChannelTitleSource::Manual,
            id: reviewer,
            project_id: project,
            title: crate::permission_review::NAME.into(),
            ordinal: 1,
            shared: true,
            cards: Vec::new(),
            focused: None,
            checkout: None,
        });
        durable.active_channel = Some(reviewer);
        app.refresh_sidebar_channels();
        assert_eq!(rows(&app).len(), 2, "restored as an ordinary channel");

        let repository = app.sidebar_model.projects[0].repository.clone();
        let mut model = crate::workspace_model::WorkspaceModel {
            identity: uuid::Uuid::new_v4(),
            ..Default::default()
        };
        model.projects.push(crate::workspace_model::ModelProject {
            repository: repository.clone(),
            name: app.sidebar_model.projects[0].name.clone(),
            kind: crate::model::ProjectKind::Git,
            ordinal: 0,
        });
        model
            .channels
            .extend(app.durable.channels.iter().map(|channel| {
                crate::workspace_model::ModelChannel {
                    id: channel.id,
                    repository: repository.clone(),
                    title: channel.title.clone(),
                    title_source: channel.title_source,
                    ordinal: channel.ordinal,
                    checkout: None,
                    internal: false,
                    agent_title: None,
                }
            }));
        // Settled on what the daemon published before marking the channel,
        // so the mark is all the next snapshot changes.
        app.workspace_model = model.clone().into();
        drop(app.reconcile_workspace_model());
        assert_eq!(rows(&app).len(), 2);
        assert_eq!(app.durable.active_channel, Some(reviewer));

        for channel in &mut model.channels {
            channel.internal = channel.id == reviewer;
        }
        app.workspace_model = model.into();
        drop(app.reconcile_workspace_model());
        assert_eq!(rows(&app), vec![person]);
        assert_eq!(app.durable.active_channel, Some(person));
    }
}
