//! The rows that show what stopped chats left unfinished, from what the
//! daemon says of them.
use super::*;
use crate::{
    chat::{
        Session,
        unfinished::{CUT_OFF, Chat, Fact},
    },
    model::WorktreeId,
    sidebar::{ChatRow, SelectionRow, SidebarFilter, SidebarWorktree},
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
        drop(self.app.update_notifications(Action::Unfinished(chats)));
    }

    fn channel(&self) -> Option<&str> {
        self.app.sidebar_model.projects[0].channels[0]
            .unfinished
            .as_ref()
            .map(|left| &*left.words)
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
                .map(|left| &*left.words)
        })
    }

    fn settled(&self) -> BTreeSet<TerminalId> {
        self.app
            .notification_ui
            .pending
            .lock()
            .unwrap()
            .settled
            .clone()
    }
}

fn cut_off(session: TerminalId, provider: Provider, conversation: Option<&str>) -> Chat {
    Chat {
        session,
        provider,
        conversation: conversation.map(str::to_owned),
        fact: Fact {
            kind: CUT_OFF.into(),
            words: "cut off".into(),
            unfinished: true,
            at_ms: Some(1),
            detail: None,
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
    assert_eq!(window.channel(), Some("cut off"));
    assert_eq!(window.outside(), [None, Some("cut off")]);

    window.told(vec![cut_off(TerminalId::new(), provider, None)]);
    assert_eq!(window.channel(), None);
    assert_eq!(window.outside(), [None, None]);

    window.told(vec![cut_off(
        TerminalId::new(),
        provider,
        session.launch.session_id.as_deref(),
    )]);
    assert_eq!(session.launch.session_id.as_deref(), Some(CONVERSATION));
    assert_eq!(window.channel(), Some("cut off"));
    window.told(vec![cut_off(
        TerminalId::new(),
        Provider::Claude,
        Some(CONVERSATION),
    )]);
    assert_eq!(window.channel(), None);

    Arc::make_mut(&mut window.app.durable).channels.clear();
    window.told(vec![cut_off(session.id, provider, None)]);
    assert_eq!(window.outside(), [Some("cut off"), Some("cut off")]);
    window.told(Vec::new());
    assert_eq!(window.outside(), [None, None]);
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
    assert_eq!(window.channel(), Some("cut off"));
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

    Arc::make_mut(&mut window.app.durable).channels.clear();
    window.told(left);
    assert_eq!(window.outside(), [Some("cut off"), Some("cut off")]);
    let checkout = SelectionRow::Worktree(window.project, window.checkout);
    done(&mut window, checkout);
    assert_eq!(window.outside(), [None, None]);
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
