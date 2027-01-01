//! The rows that show what stopped chats left unfinished, from what the
//! daemon says of them.
use super::*;
use crate::{
    chat::{
        Session,
        unfinished::{CONSOLE_DISCONNECTED, CUT_OFF, Chat, FAILED, Fact, Reply},
    },
    model::WorktreeId,
    sidebar::{AttentionState, ChatRow, Failure, SelectionRow, SidebarFilter, SidebarWorktree},
};

const CONVERSATION: &str = "0199a2b4-5c6d-7e8f-9a0b-1c2d3e4f5a6b";

/// A window with one chat, in a channel of its project or, without one, in
/// the project's checkout.
struct Window {
    app: Cagents,
    card: CardId,
    project: ProjectId,
    checkout: WorktreeId,
}

impl Window {
    fn new() -> Self {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = crate::app::chat_ui::tests::live_chat_for_provider(
            &mut app,
            Provider::Codex,
            Some(CONVERSATION),
        );
        let (project, checkout) = (ProjectId::new(), WorktreeId::new());
        let mut window = Self {
            app,
            card,
            project,
            checkout,
        };
        let directory = window.session().launch.recipe.working_directory;
        window.app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "project".into(),
            directory.clone(),
            vec![SidebarWorktree::from_durable(
                checkout,
                directory.clone(),
                Some("main".into()),
            )],
            Vec::new(),
        ));
        let durable = Arc::make_mut(&mut window.app.durable);
        durable.card_scopes.insert(card, directory);
        durable.channels = vec![ProjectChannel {
            id: ChannelId::new(),
            project_id: project,
            title: "Fix sign-in".into(),
            title_source: Default::default(),
            ordinal: 0,
            shared: false,
            cards: vec![card],
            focused: Some(card),
            checkout: None,
        }];
        drop(window.app.update(Message::Sidebar(SidebarAction::SetFilter(
            SidebarFilter::All,
        ))));
        window
    }

    fn session(&self) -> Session {
        match &self.app.card_state(self.card).unwrap().kind {
            CardKind::Chat(session) => session.clone(),
            _ => unreachable!("the card is a chat"),
        }
    }

    fn told(&mut self, chats: Vec<Chat>) {
        drop(self.app.update_notifications(Action::Unfinished(Reply {
            chats,
            ..Reply::default()
        })));
    }

    fn channel(&self) -> Option<&str> {
        self.app.sidebar_model.projects[0].channels[0]
            .unfinished
            .as_ref()
            .map(|left| &*left.described)
    }

    fn outside(&self) -> [Option<&str>; 2] {
        [
            ChatRow::Worktree(self.project, self.checkout),
            ChatRow::Project(self.project),
        ]
        .map(|row| {
            self.app
                .sidebar_state
                .row_unfinished(row)
                .map(|left| &*left.described)
        })
    }

    fn settled(&self) -> BTreeSet<TerminalId> {
        self.app
            .notification_ui
            .pending
            .lock()
            .unwrap()
            .settled
            .keys()
            .copied()
            .collect()
    }
}

fn cut_off(session: TerminalId, provider: Provider, conversation: Option<&str>) -> Chat {
    Chat {
        session,
        provider,
        conversation: conversation.map(str::to_owned),
        title: None,
        fact: Fact {
            kind: CUT_OFF.into(),
            words: "cut off".into(),
            unfinished: true,
            at_ms: Some(1),
            detail: None,
            restarted_at_ms: None,
            pull_request: None,
        },
    }
}

/// A chat's row shows what the chat, or an earlier session of the same
/// conversation, left unfinished: its channel's, or outside the channels its
/// checkout's. Another provider's conversation is not the same one.
#[test]
fn a_chats_row_shows_what_it_left_unfinished() {
    let mut window = Window::new();
    let session = window.session();
    let provider = session.launch.provider;
    window.told(vec![cut_off(session.id, provider, None)]);
    assert_eq!(window.channel(), Some("Cut off"));
    assert_eq!(window.outside(), [None, Some("Cut off")]);

    window.told(vec![cut_off(TerminalId::new(), provider, None)]);
    assert_eq!(window.channel(), None);
    assert_eq!(window.outside(), [None, None]);

    window.told(vec![cut_off(
        TerminalId::new(),
        provider,
        session.launch.session_id.as_deref(),
    )]);
    assert_eq!(session.launch.session_id.as_deref(), Some(CONVERSATION));
    assert_eq!(window.channel(), Some("Cut off"));
    window.told(vec![cut_off(
        TerminalId::new(),
        Provider::Claude,
        Some(CONVERSATION),
    )]);
    assert_eq!(window.channel(), None);

    Arc::make_mut(&mut window.app.durable).channels.clear();
    window.told(vec![cut_off(session.id, provider, None)]);
    assert_eq!(window.outside(), [Some("Cut off"), Some("Cut off")]);
    window.told(Vec::new());
    assert_eq!(window.outside(), [None, None]);
}

/// The row of an agent whose console is disconnected says so and why. Only
/// reconnecting it ends that, so nothing marks it as done.
#[test]
fn a_disconnected_consoles_row_says_so_until_it_reconnects() {
    let mut window = Window::new();
    let session = window.session();
    let mut told = cut_off(session.id, session.launch.provider, None);
    told.fact.kind = CONSOLE_DISCONNECTED.into();
    told.fact.words = "console disconnected".into();
    told.fact.unfinished = false;
    told.fact.detail = Some("It did not start".into());
    Arc::make_mut(&mut window.app.durable)
        .cards
        .iter_mut()
        .find(|card| card.id == window.card)
        .unwrap()
        .kind = CardKind::Terminal(
        crate::terminal_ipc::TerminalDescriptor::relaunchable(
            session.id,
            session.launch.recipe.clone(),
            None,
        )
        .session,
    );
    // Only a disconnected console is a terminal pane's to say.
    window.told(vec![cut_off(session.id, session.launch.provider, None)]);
    assert_eq!(window.channel(), None);

    window.told(vec![told]);
    assert_eq!(
        window.channel(),
        Some("Console disconnected. It did not start")
    );
    let left = window.app.sidebar_model.projects[0].channels[0]
        .unfinished
        .clone()
        .unwrap();
    assert!(!left.settles);
    let channel = SelectionRow::Channel(window.app.durable.channels[0].id);
    drop(
        window
            .app
            .update(Message::Sidebar(SidebarAction::MarkDone(channel))),
    );
    assert!(window.channel().is_some());
    assert!(window.settled().is_empty());

    window.told(Vec::new());
    assert_eq!(window.channel(), None);
}

/// Reading a chat settles nothing; "Mark as done" does at once, and tells
/// the daemon which session it settled.
#[test]
fn only_mark_as_done_settles_what_a_row_shows() {
    let mut window = Window::new();
    let provider = window.session().launch.provider;
    // An earlier session of the conversation left it.
    let earlier = TerminalId::new();
    let left = vec![cut_off(earlier, provider, Some(CONVERSATION))];
    window.told(left.clone());
    let channel = window.app.durable.channels[0].id;
    drop(
        window
            .app
            .update(Message::Sidebar(SidebarAction::MarkChannelRead(channel))),
    );
    assert_eq!(window.channel(), Some("Cut off"));
    assert_eq!(window.settled(), BTreeSet::new());

    let done = |window: &mut Window, row| {
        drop(
            window
                .app
                .update(Message::Sidebar(SidebarAction::MarkDone(row))),
        );
    };
    done(&mut window, SelectionRow::Channel(channel));
    assert_eq!(window.channel(), None);
    assert_eq!(window.settled(), BTreeSet::from([earlier]));
    // And which of its failures that was.
    let pending = window.app.notification_ui.pending.lock().unwrap();
    assert_eq!(pending.settled[&earlier], left[0].seen());
    drop(pending);

    Arc::make_mut(&mut window.app.durable).channels.clear();
    window.told(left);
    assert_eq!(window.outside(), [Some("Cut off"), Some("Cut off")]);
    let checkout = SelectionRow::Worktree(window.project, window.checkout);
    done(&mut window, checkout);
    assert_eq!(window.outside(), [None, None]);
}

/// A worktree's row reads the news it shows, which a channel's panes show
/// elsewhere, and "Mark all as read" reads all of it. Neither settles a
/// failure.
#[test]
fn a_worktrees_row_and_the_palette_mark_news_as_read() {
    let mut window = Window::new();
    let session = window.session();
    window.told(vec![cut_off(session.id, session.launch.provider, None)]);
    let news = |window: &mut Window, action: Option<SidebarAction>| {
        if let Some(action) = action {
            drop(window.app.update(Message::Sidebar(action)));
        } else {
            window.app.sidebar_state.observe_card_update(window.card);
            window.app.refresh_sidebar_channels();
        }
        window.app.sidebar_state.has_card_update(window.card)
    };
    let worktree = SidebarAction::MarkWorktreeRead(window.project, window.checkout);
    assert!(news(&mut window, None));
    assert!(news(&mut window, Some(worktree.clone())), "a channel's");
    assert!(!news(&mut window, Some(SidebarAction::MarkAllRead)));
    assert_eq!(window.channel(), Some("Cut off"));

    Arc::make_mut(&mut window.app.durable).channels.clear();
    assert!(news(&mut window, None));
    assert!(!news(&mut window, Some(worktree)));
    assert_eq!(window.outside(), [Some("Cut off"), Some("Cut off")]);
}

/// The Candidates list is told of every stopped chat, open here or not, and
/// marks what it left as done where the record is an earlier session's.
#[test]
fn stopped_chats_are_known_by_their_sessions_and_settled_by_their_records() {
    let mut window = Window::new();
    let session = window.session();
    let (earlier, elsewhere) = (TerminalId::new(), TerminalId::new());
    window.told(vec![
        cut_off(earlier, session.launch.provider, Some(CONVERSATION)),
        cut_off(elsewhere, Provider::Claude, None),
    ]);
    let known: BTreeSet<_> = window
        .app
        .unfinished_chats()
        .map(|(chat, _)| chat)
        .collect();
    assert_eq!(known, BTreeSet::from([earlier, elsewhere, session.id]));

    drop(window.app.mark_chats_done(&[session.id]));
    assert!(window.settled().contains(&earlier));
    let left: Vec<_> = window
        .app
        .unfinished_chats()
        .map(|(chat, _)| chat)
        .collect();
    assert_eq!(left, [elsewhere]);
}

/// The turn a usage limit stopped is recorded as failed, which outlasts a
/// restart where the process that met the limit doesn't. While the chat waits
/// for usage its row is marked out of usage, and says until when in its
/// tooltip, not that it failed.
#[test]
fn a_reopened_chat_that_waits_for_usage_is_not_shown_as_failed() {
    use crate::{
        agent::{Activity, ActivityState},
        terminal_ipc::named::{LimitWaitState, LimitWaitView},
    };
    let mut window = Window::new();
    let session = window.session();
    let mut fact = cut_off(session.id, session.launch.provider, None);
    fact.fact.kind = FAILED.into();
    fact.fact.words = "failed".into();
    window.told(vec![fact]);
    let shown = |window: &Window| {
        let row = &window.app.sidebar_model.projects[0].channels[0];
        let tab = window.app.sidebar_state.card_attention(window.card);
        assert_eq!(row.attention.state(), tab.state(), "row and tab agree");
        assert_eq!(
            window.app.sidebar_state.decisions().failed,
            usize::from(tab.failure().is_some()),
        );
        let described = row
            .unfinished
            .as_ref()
            .map(|left| left.described.to_string())
            .unwrap_or_default();
        (tab.state(), described)
    };
    let (state, _) = shown(&window);
    assert_eq!(state, Some(AttentionState::Failed));

    let now = crate::chat::now_ms().unwrap();
    let waiting = LimitWaitView {
        chat: session.id,
        state: LimitWaitState::Waiting,
        until_ms: Some(now + 3_600_000),
        back: false,
        own: false,
        account: None,
    };
    window.app.limit_waits_told(vec![waiting.clone()]);
    let (state, described) = shown(&window);
    assert_eq!(state, Some(AttentionState::UsageWait));
    assert!(described.starts_with("Out of usage until "), "{described}");
    let left = window.app.sidebar_model.projects[0].channels[0]
        .unfinished
        .clone()
        .unwrap();
    assert!(!left.settles, "it goes on by itself");
    assert!(!left.described.contains("ailed"), "{}", left.described);
    assert_eq!(
        window.app.channel_ui.schedules_change_at(),
        waiting.until_ms,
        "the row is said again once that has passed"
    );

    for (until_ms, said) in [(None, "Out of usage"), (Some(now - 1), "Usage is due back")] {
        window.app.limit_wait_told(
            session.id,
            Some(LimitWaitView {
                until_ms,
                ..waiting.clone()
            }),
        );
        let (state, described) = shown(&window);
        assert_eq!(state, Some(AttentionState::UsageWait));
        assert!(described.starts_with(said), "{described}");
    }

    window.app.observe_agent_activity_for_card(
        window.card,
        Some(Activity::new(Provider::Codex, ActivityState::Working)),
    );
    window.app.refresh_sidebar_channels();
    assert_eq!(shown(&window).0, Some(AttentionState::Working));
    window.app.observe_agent_activity_for_card(
        window.card,
        Some(Activity::new(Provider::Codex, ActivityState::Idle)),
    );
    // The person said it doesn't go on, in whichever window.
    window.app.limit_waits_told(vec![LimitWaitView {
        state: LimitWaitState::Ended,
        ..waiting
    }]);
    let (state, _) = shown(&window);
    assert_eq!(state, Some(AttentionState::Failed));
}

/// "Until tomorrow" is true for a day at most, so a row that says when usage is
/// back is said again at midnight, whether the daemon holds the chat or its own
/// process met the limit.
#[test]
fn a_row_that_names_the_day_usage_returns_is_said_again_at_midnight() {
    use crate::terminal_ipc::named::{LimitWaitState, LimitWaitView};
    let midnight = || {
        let midnight = jiff::Zoned::now().tomorrow().unwrap().start_of_day();
        u64::try_from(midnight.unwrap().timestamp().as_millisecond()).unwrap()
    };
    let due_at_midnight = |window: &Window, before: u64| {
        let due = window.app.channel_ui.schedules_change_at().unwrap();
        // The chat's clock is read a moment after the window's.
        assert!(
            due + 5_000 > before && due <= midnight(),
            "{due} isn't the midnight after {before}"
        );
    };
    let in_days = |days: u64| crate::chat::now_ms().unwrap() + days * 86_400_000;

    let mut window = Window::new();
    let chat = window.session().id;
    let before = midnight();
    window.app.limit_waits_told(vec![LimitWaitView {
        chat,
        state: LimitWaitState::Waiting,
        until_ms: Some(in_days(3)),
        back: false,
        own: false,
        account: None,
    }]);
    due_at_midnight(&window, before);

    window.app.limit_waits_told(Vec::new());
    assert_eq!(window.app.channel_ui.schedules_change_at(), None);

    let before = midnight();
    crate::app::chat_ui::tests::tell_usage_limit(&mut window.app, window.card, in_days(3) / 1_000);
    due_at_midnight(&window, before);
}

/// Looking at a failed chat leaves its mark, in the row and on its tab, and
/// "Next failed" keeps going to it. Trying again ends both, and the filter
/// keeps the row where it was; so does "Mark as done".
#[test]
fn a_failed_chat_stays_marked_until_it_is_dealt_with() {
    use crate::agent::{Activity, ActivityState};
    let mut window = Window::new();
    let session = window.session();
    let mut fact = cut_off(session.id, session.launch.provider, None);
    fact.fact.kind = FAILED.into();
    fact.fact.words = "failed".into();
    let marks = |window: &Window| {
        let attention = window.app.sidebar_state.card_attention(window.card);
        let row = window.app.sidebar_model.projects[0].channels[0].attention;
        assert_eq!(row.failure(), attention.failure(), "row and tab agree");
        assert_eq!(
            window.app.sidebar_state.decisions().failed,
            usize::from(attention.failure().is_some()),
        );
        attention.failure()
    };
    let channel = SelectionRow::Channel(window.app.durable.channels[0].id);
    for retry in [true, false] {
        drop(window.app.update(Message::Sidebar(SidebarAction::SetFilter(
            SidebarFilter::Attention,
        ))));
        assert!(!window.app.visible_sidebar_rows().contains(&channel));
        window.told(vec![fact.clone()]);
        assert_eq!(marks(&window), Some(Failure::Failed));

        drop(
            window
                .app
                .update(Message::Sidebar(SidebarAction::NextFailed)),
        );
        assert_eq!(window.app.workspace.focused(), Some(window.card));
        drop(window.app.mark_cards_read(vec![window.card]));
        assert_eq!(marks(&window), Some(Failure::Failed), "it was only read");
        assert!(window.app.visible_sidebar_rows().contains(&channel));

        if retry {
            window.app.observe_agent_activity_for_card(
                window.card,
                Some(Activity::new(Provider::Codex, ActivityState::Working)),
            );
            window.app.refresh_sidebar_channels();
            window.app.sync_decision_inbox_summary();
            assert_eq!(marks(&window), None, "it is being tried again");
            // The background service says so a moment later.
            window.told(Vec::new());
            window.app.observe_agent_activity_for_card(
                window.card,
                Some(Activity::new(Provider::Codex, ActivityState::Idle)),
            );
            window.app.refresh_sidebar_channels();
            let attention = window.app.sidebar_state.card_attention(window.card);
            assert_ne!(attention.state(), Some(AttentionState::Failed));
        } else {
            drop(
                window
                    .app
                    .update(Message::Sidebar(SidebarAction::MarkDone(channel))),
            );
            assert_eq!(window.settled(), BTreeSet::from([session.id]));
        }
        assert_eq!(marks(&window), None);
        assert!(
            window.app.visible_sidebar_rows().contains(&channel),
            "its row holds its place, retry={retry}"
        );
        drop(
            window
                .app
                .update(Message::Sidebar(SidebarAction::HideReadAttention)),
        );
    }
}

/// A chat's row says which command its resting agent left running, wherever
/// the row is, until the command ends or the agent is at work again.
#[test]
fn a_chats_row_says_what_its_agent_left_running() {
    use crate::agent::{
        Activity, ActivityState,
        background::{Background, Task, Tasks},
    };
    let mut window = Window::new();
    let left = Background {
        tasks: Tasks::new([Task::new(None, "cargo build", true)]),
        ..Default::default()
    };
    let observe = |window: &mut Window, state, background| {
        let activity = Activity::new(Provider::Codex, state);
        let card = window.card;
        window
            .app
            .observe_agent_status_for_card(card, Some(activity), background);
        window.app.refresh_sidebar_channels();
    };
    let says = |window: &Window| {
        let channels = &window.app.sidebar_model.projects[0].channels;
        let row = |row| {
            let state = &window.app.sidebar_state;
            state.row_background(row).map(str::to_owned)
        };
        (
            channels.first().and_then(|row| row.background.clone()),
            row(ChatRow::Worktree(window.project, window.checkout)),
            row(ChatRow::Project(window.project)),
        )
    };
    let waits = || Some("Waiting for a background command: cargo build".to_owned());
    observe(&mut window, ActivityState::Background, Some(left.clone()));
    assert_eq!(says(&window), (waits(), None, waits()));
    observe(&mut window, ActivityState::Working, None);
    assert_eq!(says(&window), (None, None, None));

    Arc::make_mut(&mut window.app.durable).channels.clear();
    observe(&mut window, ActivityState::LeftRunning, Some(left));
    let runs = || Some("A background command is still running: cargo build".to_owned());
    assert_eq!(says(&window), (None, runs(), runs()));
    observe(&mut window, ActivityState::Idle, None);
    assert_eq!(says(&window), (None, None, None));
}

/// A chat's row knows when the chat was last at work, from the daemon or from
/// this window's own watching, and says nothing of it while it is.
#[test]
fn a_chats_row_knows_when_it_was_last_active() {
    use crate::agent::{Activity, ActivityState};
    let mut window = Window::new();
    let observe = |window: &mut Window, state| {
        let card = window.card;
        window
            .app
            .observe_agent_activity_for_card(card, Some(Activity::new(Provider::Codex, state)));
        window.app.refresh_sidebar_channels();
    };
    let says = |window: &Window| {
        let row = ChatRow::Worktree(window.project, window.checkout);
        (
            window.app.sidebar_model.projects[0]
                .channels
                .first()
                .and_then(|row| row.last_active),
            window.app.sidebar_state.row_last_active(row),
        )
    };
    observe(&mut window, ActivityState::Idle);
    assert_eq!(says(&window), (None, None), "nobody knows");
    let session = window.session().id;
    let told = Action::LastActive(vec![(session, 1_000), (TerminalId::new(), 2_000)]);
    drop(window.app.update_notifications(told));
    assert_eq!(says(&window), (Some(1_000), None));

    observe(&mut window, ActivityState::Working);
    assert_eq!(says(&window), (None, None));
    Arc::make_mut(&mut window.app.durable).channels.clear();
    observe(&mut window, ActivityState::Idle);
    let (channel, checkout) = says(&window);
    assert_eq!(channel, None);
    assert!(checkout.is_some_and(|at| at > 1_000), "{checkout:?}");
}
