//! What of the person's changes to the shared sidebar is still on its way to
//! the background service. The publisher keeps them in memory until they are
//! answered, so a window that goes first loses them, and says so.

use super::*;
use std::sync::Weak;
use std::sync::atomic::{AtomicU8, Ordering};

/// How long a change may take to be answered before it counts as held up. A
/// window closed right after a change that is going through asks nothing.
const ANSWERED_WITHIN: Duration = Duration::from_secs(2);

/// How many changes the question names before it only counts them.
const NAMED: usize = 5;

/// How much of the question an update that is refused passes on: the updater
/// reads at most 4 KiB.
const REFUSAL_CHARS: usize = 800;

/// How much of a name the question shows, so that it fits all it names.
const NAME_CHARS: usize = 80;

/// Ends the refusal of an update that would lose changes. The window that
/// shows it finds it by this, and can be another build than the one that
/// refused, so it stays as released.
pub(in crate::app) const START_UPDATE_AGAIN: &str = "To go ahead anyway, start the update again.";

fn shown_name(name: &str) -> std::borrow::Cow<'_, str> {
    match name.char_indices().nth(NAME_CHARS) {
        Some((end, _)) => format!("{}…", &name[..end]).into(),
        None => name.into(),
    }
}

/// A change the person made that only its request holds: the request carries
/// this wherever it waits, and drops it once the registry took or refused it.
#[derive(Debug)]
pub(super) struct UnsentChange {
    change: Change,
    queued: Instant,
    /// The [`Leaving::bit`]s the person chose knowing it goes. One that then
    /// fails to happen settles nothing for another.
    given_up: AtomicU8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Change {
    ChannelNamed {
        id: ChannelId,
        name: String,
    },
    ChannelNameRemoved {
        id: ChannelId,
        name: String,
    },
    ChannelDeleted {
        id: ChannelId,
        name: String,
    },
    ProjectsReordered,
    SidebarReordered {
        repository: PathBuf,
        project: String,
    },
}

impl Change {
    /// Whether this leaves nothing of `earlier` to lose.
    fn replaces(&self, earlier: &Self) -> bool {
        match (self, earlier) {
            (
                Self::SidebarReordered { repository, .. },
                Self::SidebarReordered {
                    repository: other, ..
                },
            ) => repository == other,
            (Self::ProjectsReordered, Self::ProjectsReordered) => true,
            _ => self
                .channel()
                .is_some_and(|id| earlier.channel() == Some(id)),
        }
    }

    fn channel(&self) -> Option<ChannelId> {
        match self {
            Self::ChannelNamed { id, .. }
            | Self::ChannelNameRemoved { id, .. }
            | Self::ChannelDeleted { id, .. } => Some(*id),
            Self::ProjectsReordered | Self::SidebarReordered { .. } => None,
        }
    }

    fn describe(&self) -> String {
        match self {
            Self::ChannelNamed { name, .. } => format!("naming a channel “{}”", shown_name(name)),
            Self::ChannelNameRemoved { name, .. } if name.is_empty() => {
                "removing a channel's name".into()
            }
            Self::ChannelNameRemoved { name, .. } => {
                format!("removing the channel name “{}”", shown_name(name))
            }
            Self::ChannelDeleted { name, .. } if name.is_empty() => {
                "deleting an unnamed channel".into()
            }
            Self::ChannelDeleted { name, .. } => {
                format!("deleting the channel “{}”", shown_name(name))
            }
            Self::ProjectsReordered => "reordering the projects".into(),
            Self::SidebarReordered { project, .. } => {
                format!("reordering the contents of “{}”", shown_name(project))
            }
        }
    }
}

/// The window's side of the changes its publisher still holds.
#[derive(Default)]
pub(super) struct UnsentChanges(Vec<Weak<UnsentChange>>);

impl UnsentChanges {
    pub(super) fn queued(&mut self, change: Weak<UnsentChange>) {
        self.0.retain(|change| change.strong_count() > 0);
        self.0.push(change);
    }

    /// Oldest first.
    fn iter(&self) -> impl Iterator<Item = Arc<UnsentChange>> + '_ {
        self.0.iter().filter_map(Weak::upgrade)
    }

    /// Those the person hasn't given up for the [`Leaving::bit`] `bit`.
    fn lost_by(&self, bit: u8) -> impl Iterator<Item = Arc<UnsentChange>> + '_ {
        self.iter()
            .filter(move |change| change.given_up.load(Ordering::Relaxed) & bit == 0)
    }
}

impl Cagents {
    /// What the person loses if `edit`, about to be queued, is never answered.
    /// `None` for what the window sends by itself.
    pub(super) fn unsent_change(&self, edit: &ModelEdit) -> Option<Arc<UnsentChange>> {
        let shared_name = |id| {
            self.workspace_model
                .channel(id)
                .map(|channel| channel.title.clone())
        };
        let change = match edit {
            ModelEdit::RetitleChannel { id, title } if title.is_empty() => {
                Change::ChannelNameRemoved {
                    id: *id,
                    name: shared_name(*id).unwrap_or_default(),
                }
            }
            ModelEdit::RetitleChannel { id, title } => Change::ChannelNamed {
                id: *id,
                name: title.clone(),
            },
            ModelEdit::DeleteChannel { id } if self.channel_ui.deletion_requested_here(*id) => {
                Change::ChannelDeleted {
                    id: *id,
                    // One the registry doesn't list doesn't come back.
                    name: shared_name(*id)?,
                }
            }
            ModelEdit::ReorderProjects { .. } => Change::ProjectsReordered,
            ModelEdit::ReorderNavigation { repository, .. }
            | ModelEdit::ResetNavigation { repository } => Change::SidebarReordered {
                repository: repository.clone(),
                project: self.workspace_model.project(repository).map_or_else(
                    || super::super::file_ui::file_name(repository),
                    |project| project.name.clone(),
                ),
            },
            _ => return None,
        };
        Some(Arc::new(UnsentChange {
            change,
            queued: Instant::now(),
            given_up: AtomicU8::new(0),
        }))
    }

    /// Names the changes that closing the window loses, while there are any:
    /// the background service can't take them, or is taking too long to.
    pub(in crate::app) fn unsent_changes_at_close(&self) -> Option<String> {
        self.unsent_changes_lost_by(&Leaving::Close)
    }

    /// As [`Self::unsent_changes_at_close`], for any way this window goes.
    pub(in crate::app) fn unsent_changes_lost_by(&self, leaving: &Leaving) -> Option<String> {
        self.unsent_changes_at(leaving, Instant::now())
    }

    fn unsent_changes_at(&self, leaving: &Leaving, now: Instant) -> Option<String> {
        let unsent: Vec<_> = self
            .workspace_model_tx
            .unsent
            .lost_by(leaving.bit())
            .collect();
        // They go in order, so one held up holds up those behind it.
        let held_up = self.daemon_health_ui.health.unavailable()
            || unsent
                .iter()
                .any(|change| now.saturating_duration_since(change.queued) >= ANSWERED_WITHIN);
        if !held_up {
            return None;
        }
        let mut lost: Vec<&Change> = Vec::new();
        for UnsentChange { change, .. } in unsent.iter().map(|unsent| &**unsent) {
            lost.retain(|earlier| !change.replaces(earlier));
            lost.push(change);
        }
        let mut named: Vec<_> = lost
            .iter()
            .take(NAMED)
            .map(|change| change.describe())
            .collect();
        if lost.len() > NAMED {
            named.push(format!("{} more", lost.len() - NAMED));
        }
        let last = named.pop()?;
        let (these, have, named) = if named.is_empty() {
            ("This change", "hasn't", last)
        } else {
            (
                "These changes",
                "haven't",
                format!("{} and {last}", named.join(", ")),
            )
        };
        let place = crate::device::selected()
            .map_or("the background service", |device| device.name.as_str());
        let leave = leaving.verb();
        Some(format!(
            "{these} {have} reached {place} and will be lost if you {leave} now: {named}."
        ))
    }

    /// The person leaves although it loses these. A change made after this
    /// asks again.
    pub(in crate::app) fn give_up_unsent_changes(&self, leaving: &Leaving) {
        for change in self.workspace_model_tx.unsent.iter() {
            change.given_up.fetch_or(leaving.bit(), Ordering::Relaxed);
        }
    }

    /// Why this window refuses an update that would lose changes nobody was
    /// asked about here: it was started in another window or a terminal, or
    /// they were made since. It does so once. The person who starts the update
    /// again has read why, so nothing more is held until all of them are sent.
    pub(in crate::app) fn refuse_update_for_unsent_changes(&mut self) -> Option<String> {
        if self.workspace_model_tx.unsent.iter().next().is_none() {
            self.window_exit.update_refused_for_unsent = false;
            return None;
        }
        let lost = self.unsent_changes_lost_by(&Leaving::Update)?;
        if std::mem::replace(&mut self.window_exit.update_refused_for_unsent, true) {
            return None;
        }
        self.give_up_unsent_changes(&Leaving::Update);
        // The answer to the update is one short line.
        let mut lost = lost.replace(['\n', '\r'], " ");
        if let Some((end, _)) = lost.char_indices().nth(REFUSAL_CHARS) {
            lost.truncate(end);
            lost.push('…');
        }
        Some(format!("{lost} {START_UPDATE_AGAIN}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::DAEMON_OUTAGE;
    use crate::app::tests::window_close::{chat_window, close_save_reply};

    /// A window whose registry lists `Parser` in `project`, and whose
    /// publisher holds what is taken from the returned queue.
    fn fixture() -> (
        Cagents,
        window::Id,
        ChannelId,
        TestModelRequests,
        tempfile::TempDir,
    ) {
        let (mut app, window, _card, directory) = chat_window();
        let (publisher, requests) = test_model_channel();
        app.workspace_model_tx = publisher;
        let channel = ChannelId::new();
        app.workspace_model.channels.push(ModelChannel {
            id: channel,
            repository: "/repo/project".into(),
            title: "Parser".into(),
            title_source: Default::default(),
            ordinal: 1,
            checkout: None,
            internal: false,
            agent_title: None,
        });
        (app, window, channel, requests, directory)
    }

    fn rename(app: &mut Cagents, id: ChannelId, title: &str) {
        assert!(app.publish_model_edit(ModelEdit::RetitleChannel {
            id,
            title: title.into(),
        }));
    }

    #[tokio::test]
    async fn closing_names_a_rename_the_unreachable_service_never_took() {
        let (mut app, window, channel, requests, _directory) = fixture();
        app.daemon_health_ui.health = DAEMON_OUTAGE;
        rename(&mut app, channel, "Lexer");

        drop(app.update(Message::WindowCloseRequested(window)));
        assert_eq!(app.dialogs.transient_work_close, Some(window));
        assert!(app.window_exit.window_close_save.is_none());
        assert_eq!(
            app.unsent_changes_at_close().as_deref(),
            Some(
                "This change hasn't reached the background service and will be lost if you \
                 close now: naming a channel “Lexer”."
            )
        );
        drop(app.update(Message::CancelTransientWorkClose));
        assert!(app.dialogs.transient_work_close.is_none());

        // The publisher took it and is still trying.
        let trying = requests.try_recv_request().unwrap();
        drop(app.update(Message::WindowCloseRequested(window)));
        assert_eq!(app.dialogs.transient_work_close, Some(window));
        let asked = app.dialogs.automation_close_generation;
        drop(app.update(Message::DiscardUnsentChangesAndLeave(asked - 1)));
        assert_eq!(
            app.dialogs.transient_work_close,
            Some(window),
            "an answer to an earlier question gives nothing up"
        );
        drop(app.update(Message::DiscardUnsentChangesAndLeave(asked)));
        assert!(app.dialogs.transient_work_close.is_none());

        let saving = app.update(Message::WindowCloseRequested(window));
        assert!(app.dialogs.transient_work_close.is_none(), "asked once");
        drop(app.update(close_save_reply(saving).await));
        assert_eq!(app.window_exit.exit.unwrap().closing, Some(window));
        drop(trying);
    }

    #[tokio::test]
    async fn closing_asks_nothing_when_no_change_is_lost() {
        let (mut app, window, channel, requests, _directory) = fixture();
        app.daemon_health_ui.health = DAEMON_OUTAGE;
        // Sent by the window itself, not a change the person would miss.
        assert!(app.publish_model_edit(ModelEdit::SuggestChannelTitle {
            id: channel,
            title: "Suggested".into(),
            source: Default::default(),
        }));
        assert!(app.publish_model_edit(ModelEdit::DeleteChannel { id: channel }));
        assert_eq!(app.unsent_changes_at_close(), None);

        // Answered, whether taken or refused.
        rename(&mut app, channel, "Lexer");
        assert!(app.unsent_changes_at_close().is_some());
        while requests.try_recv_request().is_ok() {}
        assert_eq!(app.unsent_changes_at_close(), None);

        let saving = app.update(Message::WindowCloseRequested(window));
        assert!(app.dialogs.transient_work_close.is_none());
        drop(app.update(close_save_reply(saving).await));
        assert_eq!(app.window_exit.exit.unwrap().closing, Some(window));
    }

    /// A change on its way to a service that answers isn't lost by closing
    /// right after it, but one that waits is, whatever the health says.
    #[test]
    fn a_change_counts_once_its_answer_is_overdue() {
        let (mut app, _window, channel, _requests, _directory) = fixture();
        rename(&mut app, channel, "Lexer");
        let made = Instant::now();
        assert_eq!(app.unsent_changes_at(&Leaving::Close, made), None);
        assert!(
            app.unsent_changes_at(&Leaving::Close, made + ANSWERED_WITHIN)
                .is_some()
        );
    }

    #[test]
    fn the_question_names_each_lost_change_once_as_it_was_left() {
        let (mut app, _window, channel, _requests, _directory) = fixture();
        app.daemon_health_ui.health = DAEMON_OUTAGE;
        rename(&mut app, channel, "Lexer");
        rename(&mut app, channel, "");
        for _ in 0..2 {
            assert!(app.publish_model_edit(ModelEdit::ReorderProjects {
                source: "/repo/project".into(),
                before: None,
                fallback: Vec::new(),
            }));
        }
        assert!(app.publish_model_edit(ModelEdit::ResetNavigation {
            repository: "/repo/project".into(),
        }));
        assert_eq!(
            app.unsent_changes_at_close().as_deref(),
            Some(
                "These changes haven't reached the background service and will be lost if you \
                 close now: removing the channel name “Parser”, reordering the projects and \
                 reordering the contents of “project”."
            )
        );

        // A change made after the others were given up asks again, alone.
        app.give_up_unsent_changes(&Leaving::Close);
        assert_eq!(app.unsent_changes_at_close(), None);
        for name in 0..NAMED + 2 {
            rename(&mut app, ChannelId::new(), &format!("Channel {name}"));
        }
        let lost = app.unsent_changes_at_close().unwrap();
        assert!(!lost.contains("reordering"), "{lost}");
        assert!(
            lost.ends_with("naming a channel “Channel 4” and 2 more."),
            "{lost}"
        );
    }

    fn prepare_update(app: &mut Cagents) -> Option<String> {
        let (response, answer) = std::sync::mpsc::sync_channel(1);
        drop(
            app.update(Message::UiUpdate(crate::instance::UiUpdateRequest {
                action: crate::instance::UiUpdateAction::Prepare,
                response,
            })),
        );
        answer.try_recv().ok()
    }

    /// The person agreed in this window, so the update they then start isn't
    /// held for what they gave up.
    #[tokio::test]
    async fn updating_asks_first_and_then_goes_through() {
        let (mut app, window, channel, requests, _directory) = fixture();
        app.daemon_health_ui.health = DAEMON_OUTAGE;
        app.update_ui.superseded = Some("/nonexistent/current/bin/cagents-ui".into());
        rename(&mut app, channel, "Lexer");

        let reopen = || Message::UpdateUi(update_ui::Action::Restart);
        drop(app.update(reopen()));
        assert_eq!(app.dialogs.transient_work_close, Some(window));
        assert_eq!(app.dialogs.leaving, Leaving::Reopen);
        assert!(!app.update_ui.updating());
        assert!(
            app.unsent_changes_lost_by(&Leaving::Reopen)
                .unwrap()
                .contains("will be lost if you reopen now: naming a channel “Lexer”")
        );
        let asked = app.dialogs.automation_close_generation;
        drop(app.update(Message::DiscardUnsentChangesAndLeave(asked)));
        assert!(app.dialogs.transient_work_close.is_none());
        drop(app.update(reopen()));
        assert!(app.dialogs.transient_work_close.is_none(), "asked once");

        // An update that then goes wrong leaves closing to ask for itself.
        assert!(app.unsent_changes_at_close().is_some());
        assert_eq!(prepare_update(&mut app), None, "it is saving the window");
        assert!(app.window_exit.update_prepared);
        drop(requests);
    }

    /// An update started elsewhere reads what this window would lose, and is
    /// held for it a single time, whatever is changed meanwhile.
    #[tokio::test]
    async fn an_update_started_elsewhere_is_refused_once() {
        let (mut app, _window, channel, requests, _directory) = fixture();
        app.daemon_health_ui.health = DAEMON_OUTAGE;
        rename(&mut app, channel, "Lexer");

        let refused = prepare_update(&mut app).unwrap();
        assert_eq!(
            refused,
            "error: This change hasn't reached the background service and will be lost if you \
             update now: naming a channel “Lexer”. To go ahead anyway, start the update again."
        );
        assert!(!app.window_exit.update_prepared);
        assert!(app.dialogs.transient_work_close.is_none());

        rename(&mut app, ChannelId::new(), "Later");
        assert_eq!(prepare_update(&mut app), None);
        assert!(app.window_exit.update_prepared);
        app.window_exit.cancel_update_prepare();

        // Once they were all sent, new ones are news again.
        while requests.try_recv_request().is_ok() {}
        assert_eq!(app.refuse_update_for_unsent_changes(), None);
        rename(&mut app, channel, "Tokens");
        assert!(app.refuse_update_for_unsent_changes().is_some());
    }

    #[test]
    fn a_refused_update_answers_in_one_short_line() {
        let (mut app, _window, _channel, _requests, _directory) = fixture();
        app.daemon_health_ui.health = DAEMON_OUTAGE;
        for _ in 0..NAMED {
            rename(&mut app, ChannelId::new(), &"长\n".repeat(400));
        }
        let refused = app.refuse_update_for_unsent_changes().unwrap();
        assert!(refused.len() < 4096 && !refused.contains('\n'));
        assert!(refused.ends_with(START_UPDATE_AGAIN));
        assert_eq!(refused.matches("naming a channel").count(), NAMED);
        assert!(!refused.contains("……"), "{refused}");
    }
}
