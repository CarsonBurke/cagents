//! What of the person's changes to the shared sidebar is still on its way to
//! the background service. The publisher keeps them in memory until they are
//! answered, so a window that closes first loses them, and says so.

use super::*;
use std::sync::Weak;
use std::sync::atomic::{AtomicU8, Ordering};

/// How long a change may take to be answered before it counts as held up. A
/// window closed right after a change that is going through asks nothing.
const ANSWERED_WITHIN: Duration = Duration::from_secs(2);

/// How many changes the question names before it only counts them.
const NAMED: usize = 5;

/// How much of a name is shown, so that a long one leaves room for others.
const NAME_CHARS: usize = 80;

/// Ends the refusal of an update that would lose changes. The window that
/// shows it finds it by this, and can be another build than the one that
/// refused, so it stays as released.
pub(in crate::app) const CLOSE_TO_UPDATE: &str =
    "To update without that, close the window it was done in.";

fn shown_name(name: &str) -> Cow<'_, str> {
    match name.char_indices().nth(NAME_CHARS) {
        Some((end, _)) => format!("{}…", &name[..end]).into(),
        None => name.into(),
    }
}

/// What ends the window, and with it what only its publisher holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum LeavingBy {
    Close,
    Update,
    SwitchDevice,
}

impl LeavingBy {
    fn verb(self) -> &'static str {
        match self {
            Self::Close => "close",
            Self::Update => "update",
            Self::SwitchDevice => "switch",
        }
    }

    pub(in crate::app) fn mark(self) -> u8 {
        1 << self as u8
    }
}

/// A change the person made that only its request holds: the request carries
/// this wherever it waits, and drops it once the registry took or refused it.
#[derive(Debug)]
pub(super) struct UnsentChange {
    change: Change,
    queued: Instant,
    /// The [ways](LeavingBy::mark) of leaving the person chose knowing it goes.
    /// An update or a switch may not happen after all, so a close still asks.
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

    /// Those still held, oldest first.
    fn held(&self) -> impl Iterator<Item = Arc<UnsentChange>> + '_ {
        self.0.iter().filter_map(Weak::upgrade)
    }

    /// Those the person hasn't given up by `leaving`, oldest first.
    fn lost_by(&self, leaving: LeavingBy) -> impl Iterator<Item = Arc<UnsentChange>> + '_ {
        self.held()
            .filter(move |change| change.given_up.load(Ordering::Relaxed) & leaving.mark() == 0)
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
        self.unsent_changes_lost_by(LeavingBy::Close)
    }

    /// Whether closing the window would currently lose unsent changes, without
    /// allocating their formatted names.
    #[cfg(any(target_os = "macos", test))]
    pub(in crate::app) fn has_unsent_changes_at_close(&self) -> bool {
        if self.deletions_cut_short_by(LeavingBy::Close).is_some() {
            return true;
        }
        let mut unsent = self.workspace_model_tx.unsent.lost_by(LeavingBy::Close);
        let Some(first) = unsent.next() else {
            return false;
        };
        if self.daemon_health_ui.health.unavailable() {
            return true;
        }
        let now = Instant::now();
        now.saturating_duration_since(first.queued) >= ANSWERED_WITHIN
            || unsent.any(|change| now.saturating_duration_since(change.queued) >= ANSWERED_WITHIN)
    }

    /// The same for any way of `leaving`.
    pub(in crate::app) fn unsent_changes_lost_by(&self, leaving: LeavingBy) -> Option<String> {
        let changes = self.unsent_changes_at(Instant::now(), leaving);
        match (changes, self.deletions_cut_short_by(leaving)) {
            (Some(changes), Some(deletions)) => Some(format!("{changes} {deletions}")),
            (Some(changes), None) => Some(changes),
            (None, deletions) => deletions.map(str::to_owned),
        }
    }

    /// Whether deletions are all that `leaving` would cut short.
    pub(in crate::app) fn loses_only_deletions(&self, leaving: LeavingBy) -> bool {
        self.deletions_cut_short_by(leaving).is_some()
            && self.unsent_changes_at(Instant::now(), leaving).is_none()
    }

    /// Says that the window is still deleting, which it asks for step by step.
    /// An update isn't let begin meanwhile, so it cuts none short.
    fn deletions_cut_short_by(&self, leaving: LeavingBy) -> Option<&'static str> {
        // A dismissal's worktrees go once the daemon has answered it.
        let worktrees = self.project_ui.deletion_lost_by(leaving)
            || self.candidates_selection_ui.deletions_wait();
        let channels = self.channel_ui.deletion_lost_by(leaving);
        match (leaving, worktrees, channels) {
            (LeavingBy::Update, _, _) | (_, false, false) => None,
            (LeavingBy::Close, true, false) => Some(
                "Worktrees are still being deleted. Deletions that haven't started won't happen if you close now.",
            ),
            (LeavingBy::SwitchDevice, true, false) => Some(
                "Worktrees are still being deleted. Deletions that haven't started won't happen if you switch now.",
            ),
            (LeavingBy::Close, false, true) => Some(
                "Channels are still being deleted. Those that aren't done will stay if you close now.",
            ),
            (LeavingBy::SwitchDevice, false, true) => Some(
                "Channels are still being deleted. Those that aren't done will stay if you switch now.",
            ),
            (LeavingBy::Close, true, true) => Some(
                "Worktrees and channels are still being deleted. Deletions that haven't started won't happen, and channels that aren't done will stay, if you close now.",
            ),
            (LeavingBy::SwitchDevice, true, true) => Some(
                "Worktrees and channels are still being deleted. Deletions that haven't started won't happen, and channels that aren't done will stay, if you switch now.",
            ),
        }
    }

    /// Whether a change the person made here is on its way.
    pub(in crate::app) fn changes_under_way(&self) -> bool {
        (self.workspace_model_tx.unsent.lost_by(LeavingBy::Update))
            .next()
            .is_some()
    }

    fn unsent_changes_at(&self, now: Instant, leaving: LeavingBy) -> Option<String> {
        name_lost(&self.changes_lost_at(now, leaving), NAMED, leaving)
    }

    /// Answers an update that would lose changes, and that nobody was asked
    /// about here: it was started in another window or a terminal, or they
    /// were made since. Where it is read there is no question to look at, so
    /// it names every change, or as many as fit the one line of an answer.
    pub(in crate::app) fn unsent_changes_refusing_update(&self) -> Option<String> {
        let lost = self.changes_lost_at(Instant::now(), LeavingBy::Update);
        let refusal = |named| {
            let lost = name_lost(&lost, named, LeavingBy::Update)?.replace(['\n', '\r'], " ");
            Some(format!("error: {lost} {CLOSE_TO_UPDATE}"))
        };
        (2..=lost.len())
            .map_while(refusal)
            .take_while(|refusal| refusal.len() <= crate::instance::MAX_UPDATE_ANSWER_BYTES)
            .last()
            .or_else(|| refusal(1))
    }

    /// What leaving now loses, oldest first, without what a later change
    /// replaces. Nothing while the changes are going through.
    fn changes_lost_at(&self, now: Instant, leaving: LeavingBy) -> Vec<Arc<UnsentChange>> {
        let unsent: Vec<_> = self.workspace_model_tx.unsent.lost_by(leaving).collect();
        // They go in order, so one held up holds up those behind it.
        let held_up = self.daemon_health_ui.health.unavailable()
            || unsent
                .iter()
                .any(|change| now.saturating_duration_since(change.queued) >= ANSWERED_WITHIN);
        if !held_up {
            return Vec::new();
        }
        let mut lost: Vec<Arc<UnsentChange>> = Vec::new();
        for unsent in unsent {
            lost.retain(|earlier| !unsent.change.replaces(&earlier.change));
            lost.push(unsent);
        }
        lost
    }

    /// The person goes on `leaving` although it loses these. A change made
    /// after this asks again.
    pub(in crate::app) fn give_up_unsent_changes(&mut self, leaving: LeavingBy) {
        self.project_ui.give_up_deletions(leaving);
        self.candidates_selection_ui.give_up_deletions(leaving);
        self.channel_ui.give_up_deletions(leaving);
        for change in self.workspace_model_tx.unsent.lost_by(leaving) {
            change.given_up.fetch_or(leaving.mark(), Ordering::Relaxed);
        }
    }

    /// The window stays after all, so the next time the person is `leaving`
    /// asks about these again, and about what they wrote and gave up with it.
    /// A worktree's deletion that hadn't begun stays given up, as they were
    /// told.
    pub(in crate::app) fn keep_unsent_changes(&mut self, leaving: LeavingBy) -> Task<Message> {
        self.channel_ui.keep_deletions(leaving);
        let saved = if leaving == LeavingBy::Close {
            pull_request_review::issues::keep_unposted();
            self.automation_ui.keep_draft();
            self.commands.pane.keep_draft();
            self.candidates_ui.keep_unsent();
            // The window had been saved without them.
            self.save_unsent_text_soon()
        } else {
            Task::none()
        };
        for change in self.workspace_model_tx.unsent.held() {
            change
                .given_up
                .fetch_and(!leaving.mark(), Ordering::Relaxed);
        }
        Task::batch([saved, self.keep_worktree_deletions(leaving)])
    }
}

/// Says that `leaving` loses these changes, if there are any: names the first
/// `named` of them, and counts the rest.
fn name_lost(lost: &[Arc<UnsentChange>], named: usize, leaving: LeavingBy) -> Option<String> {
    let mut names: Vec<_> = lost
        .iter()
        .take(named)
        .map(|unsent| unsent.change.describe())
        .collect();
    if lost.len() > named {
        names.push(format!("{} more", lost.len() - named));
    }
    let last = names.pop()?;
    let (these, have, names) = if names.is_empty() {
        ("This change", "hasn't", last)
    } else {
        (
            "These changes",
            "haven't",
            format!("{} and {last}", names.join(", ")),
        )
    };
    let place = crate::device::selected().map_or("the background service".into(), |device| {
        shown_name(&device.name)
    });
    Some(format!(
        "{these} {have} reached {place} and will be lost if you {} now: {names}.",
        leaving.verb()
    ))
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
        drop(app.update(Message::DiscardUnsentChangesAndClose(asked - 1)));
        assert_eq!(
            app.dialogs.transient_work_close,
            Some(window),
            "an answer to an earlier question gives nothing up"
        );
        drop(app.update(Message::DiscardUnsentChangesAndClose(asked)));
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
        assert_eq!(app.unsent_changes_at(made, LeavingBy::Close), None);
        assert!(
            app.unsent_changes_at(made + ANSWERED_WITHIN, LeavingBy::Close)
                .is_some()
        );
    }

    /// Switching devices closes this window too.
    #[test]
    fn a_device_switch_waits_for_a_rename_or_the_persons_word() {
        use crate::app::device_ui::{Action, OpenedSwitch};

        let (mut app, window, channel, _requests, _directory) = fixture();
        app.daemon_health_ui.health = DAEMON_OUTAGE;
        rename(&mut app, channel, "Lexer");
        let (opened, slot) = OpenedSwitch::fixture("fixture-device");

        drop(app.update(Message::Device(Action::DeviceOpened {
            device: "fixture-device".into(),
            result: Ok(Some(opened)),
            replace: true,
            source_token: None,
        })));
        assert!(app.window_exit.exit.is_none());
        drop(app.update(Message::Device(Action::FinishSwitch)));
        assert!(!app.device_ui.busy(), "the banner asks first");
        let (_, said) = app.device_switch_said();
        assert_eq!(
            said.as_deref(),
            Some(
                "This change hasn't reached the background service and will be lost if you \
                 switch now: naming a channel “Lexer”."
            ),
            "a screen reader hears what the banner shows"
        );

        drop(app.update(Message::Device(Action::SwitchAnyway)));
        assert!(app.device_ui.busy());
        assert_eq!(app.core.main_window_id(), Some(window));
        drop(
            app.update(Message::Device(Action::SwitchDestinationChecked {
                slot,
                result: Ok(true),
                source_token: None,
            })),
        );
        assert!(app.window_exit.exit.is_some());
    }

    /// Restarting into an installed version is what brings back a service of
    /// another version, so the rename must not stand in its way for good.
    #[test]
    fn an_update_asks_before_it_loses_a_rename() {
        use crate::app::update_ui::Action;

        let (mut app, window, channel, _requests, _directory) = fixture();
        app.daemon_health_ui.health = DAEMON_OUTAGE;
        rename(&mut app, channel, "Lexer");
        app.update_ui.superseded = Some("/nonexistent/current/bin/cagents-ui".into());

        drop(app.update(Message::UpdateUi(Action::Restart)));
        assert!(!app.update_ui.restarting);
        assert_eq!(app.dialogs.transient_work_close, Some(window));
        drop(app.update(Message::CancelTransientWorkClose));

        // What began meanwhile holds the update up, and says so.
        drop(app.update(Message::UpdateUi(Action::Restart)));
        app.settings_ui.reset_confirm = true;
        let asked = app.dialogs.automation_close_generation;
        drop(app.update(Message::DiscardUnsentChangesAndClose(asked)));
        assert!(!app.update_ui.restarting);
        assert!(app.status.is_some() || app.notices.recent().count() > 0);
        assert!(app.unsent_changes_lost_by(LeavingBy::Update).is_some());
        app.settings_ui.reset_confirm = false;

        // The question of a close that follows is the close's own.
        drop(app.update(Message::WindowCloseRequested(window)));
        assert!(app.dialogs.update_losing_changes.is_none());
        drop(app.update(Message::CancelTransientWorkClose));

        drop(app.update(Message::UpdateUi(Action::Restart)));
        let asked = app.dialogs.automation_close_generation;
        drop(app.update(Message::DiscardUnsentChangesAndClose(asked)));
        assert!(app.dialogs.transient_work_close.is_none());
        assert_eq!(app.unsent_changes_lost_by(LeavingBy::Update), None);
        assert!(
            app.unsent_changes_at_close().is_some(),
            "an update that fails leaves the window open, and the change in it"
        );
        assert!(app.update_ui.restarting);
        assert!(
            app.window_exit.window_close_save.is_none(),
            "the update closes the window, not the answer"
        );
    }

    /// The window stays open when the update is held up, and while one that
    /// goes ahead is fetched. The control it was asked for from may be gone,
    /// as one in a popover is, so the answer gives the pane the keyboard.
    #[test]
    fn answering_before_an_update_gives_the_keyboard_back() {
        use crate::app::tests::{Keyboard, context_inspector_test_app};
        use crate::app::update_ui::Action;

        for held_up in [false, true] {
            let mut app = context_inspector_test_app(false);
            app.core.set_main_window_id(Some(window::Id::unique()));
            let (publisher, _requests) = test_model_channel();
            app.workspace_model_tx = publisher;
            drop(app.update(Message::Sidebar(SidebarAction::OpenSettings)));
            drop(app.workspace.resize_viewport(1600.0));
            app.daemon_health_ui.health = DAEMON_OUTAGE;
            rename(&mut app, ChannelId::new(), "Lexer");
            app.update_ui.superseded = Some("/nonexistent/current/bin/cagents-ui".into());

            let mut window = Keyboard::new(&mut app);
            window.update(Message::UpdateUi(Action::Restart));
            let question = window
                .app
                .modal_focus_target(ModalLayer::TransientWorkClose)
                .unwrap();
            assert_eq!(window.focused(), Some(question));

            // Nothing to install any more, so the test starts no update.
            window.app.update_ui.superseded = None;
            if held_up {
                let typed = (1, "1.25".to_owned());
                let pending = &mut window.app.settings_ui.pending;
                pending.insert(SettingsField::UiScale, typed);
            }
            let asked = window.app.dialogs.automation_close_generation;
            window.update(Message::DiscardUnsentChangesAndClose(asked));
            assert!(window.app.dialogs.transient_work_close.is_none());
            let kept = window.app.unsent_changes_lost_by(LeavingBy::Update);
            assert_eq!(kept.is_some(), held_up);
            assert_eq!(
                window.focused(),
                Some(crate::settings_widgets::search_id()),
                "held up: {held_up}"
            );
        }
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
        app.give_up_unsent_changes(LeavingBy::Close);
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

    /// Who started the update elsewhere sees no question, so the refusal names
    /// more than one does, and holds until the changes are settled here.
    #[tokio::test]
    async fn an_update_started_elsewhere_is_refused_with_every_change() {
        let (mut app, _window, _channel, requests, _directory) = fixture();
        app.daemon_health_ui.health = DAEMON_OUTAGE;
        for name in 0..NAMED + 2 {
            rename(&mut app, ChannelId::new(), &format!("Channel {name}"));
        }
        let refused = prepare_update(&mut app).unwrap();
        assert!(
            refused.starts_with("error: These changes haven't reached the background service"),
            "{refused}"
        );
        assert!(
            refused.ends_with(&format!(
                "“Channel 5” and naming a channel “Channel 6”. {CLOSE_TO_UPDATE}"
            )),
            "{refused}"
        );
        assert_eq!(refused.matches("naming a channel").count(), NAMED + 2);
        assert_eq!(prepare_update(&mut app), Some(refused));
        assert!(!app.window_exit.update_prepared);
        assert!(app.dialogs.transient_work_close.is_none());

        while requests.try_recv_request().is_ok() {}
        assert_eq!(prepare_update(&mut app), None, "it is saving the window");
        assert!(app.window_exit.update_prepared);
    }

    /// The updater reads one line of a limited length.
    #[test]
    fn a_refused_update_counts_the_changes_that_do_not_fit() {
        const LONG: usize = 40;
        let (mut app, _window, _channel, _requests, _directory) = fixture();
        app.daemon_health_ui.health = DAEMON_OUTAGE;
        for name in 0..LONG {
            let name = format!("{name:02}{}", "长\n".repeat(400));
            rename(&mut app, ChannelId::new(), &name);
        }
        let refused = prepare_update(&mut app).unwrap();
        assert!(refused.len() <= crate::instance::MAX_UPDATE_ANSWER_BYTES);
        assert!(!refused.contains('\n'));
        assert!(refused.ends_with(CLOSE_TO_UPDATE));
        let named = refused.matches("naming a channel “").count();
        assert!(named > NAMED, "{refused}");
        assert!(
            refused.contains(&format!(" and {} more.", LONG - named)),
            "{refused}"
        );
    }
}
