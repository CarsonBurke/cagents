use super::super::tests::window_restore::{fixture, restart, terminal};
use super::*;
use crate::automation_ui::{Effect, test_support::automation};
use crate::automations::{FiringState, Response, Summary};
use crate::model::{ProjectChannel, WorkspaceDestination};
use crate::sidebar::SelectionRow;
use repository_widget::Travel;

fn bot(name: &str) -> Summary {
    let mut row = automation().summary(None);
    row.id = Uuid::new_v4();
    row.name = name.into();
    row.directory = format!("/fixture/bots/{}", row.id).into();
    row.project_agnostic = true;
    row.pinned = true;
    row.channel = None;
    row.own_channel = false;
    row
}

pub(in crate::app) fn list(app: &mut Cagents, bots: &[Summary]) {
    app.automation_ui.make_way();
    let Some(Effect::Request { sequence, .. }) = app.automation_ui.update(Action::ReadList) else {
        panic!("the list is read");
    };
    drop(app.update(Message::AutomationReceived {
        sequence,
        result: Arc::new(Ok(Response::Listed(bots.to_vec()))),
        receipt_source: None,
        open_from: None,
    }));
    assert_eq!(app.automation_ui.summaries().len(), bots.len());
}

/// A window on a channel with two panes, the second one focused.
fn on_a_channel(root: &Path) -> (Cagents, ChannelId, [CardId; 2]) {
    let mut app = fixture(root);
    let panes = [(); 2].map(|()| terminal(&root.join("alpha")));
    let ids = [panes[0].id, panes[1].id];
    let channel = add_channel(&mut app, "Release", panes.to_vec());
    app.workspace.resize_viewport(1_000.0);
    drop(app.handle_channel_ui(channel_ui::Action::Open(channel)));
    drop(app.update(Message::FocusCard(ids[1])));
    assert_eq!(app.workspace.focused(), Some(ids[1]));
    (app, channel, ids)
}

fn add_channel(app: &mut Cagents, title: &str, panes: Vec<CardState>) -> ChannelId {
    let id = ChannelId::new();
    let project_id = app.sidebar_model.projects[0].id;
    let durable = Arc::make_mut(&mut app.durable);
    let ordinal = durable.channels.len() as _;
    durable.channels.push(ProjectChannel {
        title_source: Default::default(),
        id,
        project_id,
        title: title.into(),
        ordinal,
        shared: false,
        focused: panes.first().map(|card| card.id),
        cards: panes.iter().map(|card| card.id).collect(),
        checkout: None,
    });
    for pane in panes {
        durable.cards.push(pane);
    }
    id
}

/// Puts a pane in the strip of `bot`, as one opened there is.
fn add_pane(app: &mut Cagents, bot: Uuid) -> CardId {
    let pane = terminal(Path::new("/fixture"));
    let id = pane.id;
    let durable = Arc::make_mut(&mut app.durable);
    durable.cards.push(pane);
    durable.card_scopes.insert(id, BotPlace::Bot(bot).strip());
    id
}

fn shown(app: &Cagents) -> Vec<CardId> {
    app.workspace.shown().collect()
}

fn page(app: &Cagents) -> CardId {
    app.utility_card(&CardKind::Automations).unwrap()
}

fn marked(app: &Cagents) -> Vec<Uuid> {
    let bots = app.sidebar_model.bots.iter();
    bots.filter(|bot| bot.selected).map(|bot| bot.id).collect()
}

#[test]
fn going_to_a_bot_and_back_leaves_the_channel_as_it_was() {
    let root = tempfile::tempdir().unwrap();
    let (mut app, channel, panes) = on_a_channel(root.path());
    let bot = bot("WhatsApp");
    list(&mut app, std::slice::from_ref(&bot));
    let _ = app.workspace.native_scroll(150.0, 1_000.0);
    let kept = app.durable.channels.clone();
    let scrolled = app.workspace.camera().offset();

    drop(app.update(Message::Sidebar(SidebarAction::OpenBot(bot.id))));
    assert_eq!(app.shown_bot_place(), Some(BotPlace::Bot(bot.id)));
    assert_eq!(app.durable.active_channel, None);
    // It never ran, so its page stands there, alone.
    assert_eq!(shown(&app), [page(&app)]);
    assert_eq!(app.automation_ui.page_bot(), Some(bot.id));
    assert_eq!(marked(&app), [bot.id]);
    assert_eq!(app.durable.channels, kept);

    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: channel,
    })));
    assert_eq!(app.shown_bot_place(), None);
    assert_eq!(shown(&app), panes);
    assert_eq!(app.workspace.focused(), Some(panes[1]));
    assert_eq!(app.workspace.camera().offset(), scrolled);
    assert_eq!(app.durable.channels, kept);
    assert_eq!(marked(&app), [] as [Uuid; 0]);
}

#[test]
fn a_bots_strip_and_focus_come_back_and_belong_to_it_alone() {
    let root = tempfile::tempdir().unwrap();
    let (mut app, channel, panes) = on_a_channel(root.path());
    let [one, other] = ["One", "Other"].map(bot);
    list(&mut app, &[one.clone(), other.clone()]);
    let theirs = [(); 2].map(|()| add_pane(&mut app, one.id));

    drop(app.open_bot(one.id));
    assert_eq!(shown(&app), theirs);
    drop(app.update(Message::FocusCard(theirs[1])));
    drop(app.open_bot(other.id));
    assert_eq!(shown(&app), [page(&app)]);

    drop(app.open_bot(one.id));
    assert_eq!(shown(&app), theirs);
    assert_eq!(app.workspace.focused(), Some(theirs[1]));

    let database = root.path().join("state.sqlite3");
    let mut app = restart(app, &database, false);
    list(&mut app, &[one.clone(), other]);
    assert_eq!(app.shown_bot_place(), Some(BotPlace::Bot(one.id)));
    assert_eq!(shown(&app), theirs);
    assert_eq!(app.workspace.focused(), Some(theirs[1]));
    drop(app.handle_channel_ui(channel_ui::Action::Open(channel)));
    assert_eq!(shown(&app), panes);
}

#[test]
fn closing_the_last_pane_of_a_bot_shows_its_page() {
    let root = tempfile::tempdir().unwrap();
    let (mut app, ..) = on_a_channel(root.path());
    let bot = bot("One");
    list(&mut app, std::slice::from_ref(&bot));
    let pane = add_pane(&mut app, bot.id);
    drop(app.open_bot(bot.id));
    assert_eq!(shown(&app), [pane]);

    app.card_state_mut(pane).unwrap().existence =
        super::super::project_ui::removed_existence("closed");
    let removed = app.workspace.remove_cards(&HashSet::from([pane]));
    drop(app.apply_viewport(removed, true, DurableChange::Navigation));
    drop(app.update(Message::Sidebar(SidebarAction::ExitBotMode)));
    assert_eq!(shown(&app), [page(&app)]);
    assert_eq!(app.automation_ui.page_bot(), Some(bot.id));
}

/// A bot without a project, in a window on a channel with the chat `Runs`
/// models its runs on.
struct Runs {
    model: crate::workspace_model::WorkspaceModel,
    bot: Summary,
}

impl Runs {
    fn new() -> (Cagents, Self, CardId, ChannelId) {
        let (mut app, model, pane, channel) =
            super::super::workspace_model_sync::tests::mounted_automation_chat();
        let mut bot = bot("WhatsApp");
        list(&mut app, std::slice::from_ref(&bot));
        bot.last_state = Some(FiringState::Running);
        (app, Self { model, bot }, pane.id, channel)
    }

    /// Lists the bot as having run, each time in a new chat.
    fn list(&self, app: &mut Cagents) {
        list(app, std::slice::from_ref(&self.bot));
    }

    /// Begins the bot's next run, in a chat of its own.
    fn start(&mut self, app: &mut Cagents) -> CardId {
        use crate::agent_execution::{HostedSession, Origin, Placement};

        let mut agent = self.model.agents[0].clone();
        agent.id = crate::model::AgentId::new();
        agent.created_ms += self.model.agents.len() as u64;
        agent.origin = Origin::Automation { id: self.bot.id };
        agent.spec.target.directory.clone_from(&self.bot.directory);
        agent.spec.target.repository.clone_from(&self.bot.directory);
        agent.placement = Placement::Worktree {
            repository: self.bot.directory.clone(),
            path: self.bot.directory.clone(),
        };
        if let Some(HostedSession::Chat(session)) = &mut agent.session {
            session.id = crate::model::TerminalId::new();
            session
                .launch
                .recipe
                .working_directory
                .clone_from(&self.bot.directory);
        }
        let card = CardId::from_uuid(agent.id.as_uuid());
        self.model.agents.push(agent);
        self.publish(app);
        card
    }

    /// The person wrote in the chat `card`, which is theirs from then on.
    fn take_over(&mut self, app: &mut Cagents, card: CardId) {
        let mut agents = self.model.agents.iter_mut();
        let agent = agents.find(|agent| agent.id.as_uuid() == card.as_uuid());
        agent.unwrap().origin = crate::agent_execution::Origin::User;
        self.publish(app);
    }

    /// The run in `card` ends, and its agent with it.
    fn end(&mut self, app: &mut Cagents, card: CardId) {
        let mut agents = self.model.agents.iter_mut();
        let agent = agents.find(|agent| agent.id.as_uuid() == card.as_uuid());
        agent.unwrap().closed = true;
        self.publish(app);
    }

    fn publish(&mut self, app: &mut Cagents) {
        self.model.sequence += 1;
        let update = super::super::workspace_model_sync::ModelUpdate::Read(self.model.clone());
        drop(app.apply_workspace_model_update(update));
        settle(app);
    }
}

/// The daemon says that the automation keeps the run in `card`, which the
/// person only looked at.
fn only_read(app: &mut Cagents, card: CardId) {
    let registry = app.workspace_model.identity;
    let interaction = &app.shared_views.automation_interaction;
    let mut opened = interaction.reply(card, registry).unwrap();
    opened.kept = true;
    drop(app.automation_pane_opened(opened));
}

/// Ends an update, as whatever else the person does would.
fn settle(app: &mut Cagents) {
    drop(app.update(Message::Sidebar(SidebarAction::ExitBotMode)));
}

fn open(app: &Cagents, card: CardId) -> bool {
    app.card_state(card)
        .is_some_and(|card| card.existence.is_open())
}

fn press(app: &mut Cagents, bot: Uuid) {
    drop(app.update(Message::Sidebar(SidebarAction::OpenBot(bot))));
}

fn act(app: &mut Cagents, action: Action) {
    drop(app.update(Message::AutomationUi(action)));
}

/// Takes `pane` out of the strip on screen, as closing it does.
fn close(app: &mut Cagents, pane: CardId) {
    app.card_state_mut(pane).unwrap().existence =
        super::super::project_ui::removed_existence("closed");
    let removed = app.workspace.remove_cards(&HashSet::from([pane]));
    drop(app.apply_viewport(removed, true, DurableChange::Navigation));
    settle(app);
}

/// Opens the form of `bot` on its page, with a change that isn't saved.
fn write_in_form(app: &mut Cagents, bot: &Summary) {
    // What was still being read of it is there.
    app.automation_ui.make_way();
    let mut definition = automation();
    definition.id = bot.id;
    definition.definition.name.clone_from(&bot.name);
    assert!(app.automation_ui.edit_automation(definition));
    act(
        app,
        Action::Field(crate::automation_ui::Field::Name, "Renamed".into()),
    );
    assert!(app.automation_ui.draft_dirty());
}

#[test]
fn a_run_opens_nothing_elsewhere_and_shows_where_its_bot_is() {
    let (mut app, mut runs, pane, channel) = Runs::new();
    let bot = runs.bot.clone();
    let missed = runs.start(&mut app);
    assert_eq!(app.card_bot_place(missed), Some(bot.id));
    let card = runs.start(&mut app);
    assert_eq!(app.durable.active_channel, Some(channel));
    assert_eq!(shown(&app), [pane]);
    // It waits in its bot's place, where the last one that nobody opened was.
    assert_eq!(app.card_bot_place(card), Some(bot.id));
    assert!(open(&app, card) && !open(&app, missed));

    runs.list(&mut app);
    drop(app.update(Message::Sidebar(SidebarAction::OpenBot(bot.id))));
    assert_eq!(shown(&app), [card]);
    assert_eq!(app.workspace.focused(), Some(card));

    // While the person is there each new run's chat appears, in place of the
    // last one that did and beside the one they are in.
    let second = runs.start(&mut app);
    assert_eq!(shown(&app), [card, second]);
    let third = runs.start(&mut app);
    assert_eq!(shown(&app), [card, third]);
    assert_eq!(app.workspace.focused(), Some(card));
}

#[test]
fn panes_from_before_bots_were_places_go_to_their_bot_once() {
    let root = tempfile::tempdir().unwrap();
    let (mut app, channel, panes) = on_a_channel(root.path());
    let bot = bot("One");
    list(&mut app, std::slice::from_ref(&bot));
    let chat = terminal(&bot.directory);
    let mut old_page = terminal(root.path());
    old_page.kind = CardKind::Automations;
    let moved = [chat.id, old_page.id];
    let durable = Arc::make_mut(&mut app.durable);
    for card in [chat, old_page] {
        durable.channels[0].cards.push(card.id);
        durable.cards.push(card);
    }
    durable.channels[0].focused = Some(moved[0]);
    let open = app.durable.cards.len();

    app.settle_bot_panes();
    assert_eq!(app.durable.cards.len(), open);
    assert_eq!(app.durable.channels[0].cards, panes);
    assert_eq!(app.durable.channels[0].focused, Some(panes[0]));
    let scopes = &app.durable.card_scopes;
    assert_eq!(scopes.get(&moved[0]), Some(&BotPlace::Bot(bot.id).strip()));
    assert_eq!(scopes.get(&moved[1]), Some(&BotPlace::Shared.strip()));

    let settled = app.durable.clone();
    app.settle_bot_panes();
    assert_eq!(app.durable, settled);

    drop(app.handle_channel_ui(channel_ui::Action::Open(channel)));
    drop(app.open_bot(bot.id));
    assert_eq!(shown(&app), [moved[0]]);
}

/// A released version reads the strip as a folder's and knows no bot among
/// the places the window was at.
#[test]
fn what_is_stored_of_a_bots_place_names_no_bot_to_an_older_version() {
    let root = tempfile::tempdir().unwrap();
    let (mut app, channel, _) = on_a_channel(root.path());
    let bot = bot("One");
    list(&mut app, std::slice::from_ref(&bot));
    app.capture_workspace_history();
    drop(app.open_bot(bot.id));
    app.capture_workspace_history();
    let recent = app.workspace_history.recent();
    assert_eq!(recent[0], WorkspaceDestination::Bot(bot.id));
    assert_eq!(
        app.durable.workspace_history,
        [WorkspaceDestination::Channel(channel)]
    );
    assert_eq!(
        app.persistent_workspace().active_worktree,
        Some(BotPlace::Bot(bot.id).strip())
    );
}

#[test]
fn a_bots_own_channel_is_its_place_and_no_ordinary_channel() {
    let root = tempfile::tempdir().unwrap();
    let (mut app, channel, _) = on_a_channel(root.path());
    let run = terminal(&root.path().join("alpha"));
    let chat = run.id;
    let runs = add_channel(&mut app, "Nightly", vec![run]);
    let mut bot = bot("Nightly");
    bot.project_agnostic = false;
    bot.directory = root.path().join("alpha");
    list(&mut app, std::slice::from_ref(&bot));
    // Something was open with it before its first run gave it the channel.
    drop(app.open_bot(bot.id));
    let own = add_pane(&mut app, bot.id);

    let listed = |app: &Cagents| -> Vec<_> {
        let rows = app.sidebar_model.projects[0].channels.iter();
        rows.map(|row| row.id).collect()
    };
    app.refresh_sidebar_channels();
    assert_eq!(listed(&app), [channel, runs]);

    bot.channel = Some(runs);
    bot.own_channel = true;
    list(&mut app, std::slice::from_ref(&bot));
    assert_eq!(listed(&app), [channel]);
    assert_eq!(app.durable.active_channel, Some(runs));
    assert_eq!(app.shown_bot_place(), Some(BotPlace::Bot(bot.id)));
    assert!(app.sidebar_state.among_bots());
    let there = shown(&app);
    assert!(there.contains(&chat) && there.contains(&own), "{there:?}");
    assert!(app.durable.local_only_cards.contains(&own));
    assert_eq!(marked(&app), [bot.id]);

    // That was no step: the mouse's back button leaves the bot, and its
    // forward button returns to the channel.
    drop(app.update(Message::Travel(Travel::Back)));
    assert_eq!(app.durable.active_channel, Some(channel));
    drop(app.update(Message::Travel(Travel::Forward)));
    assert_eq!(app.durable.active_channel, Some(runs));

    // A channel the person chose for its runs stays theirs.
    bot.own_channel = false;
    list(&mut app, &[bot]);
    assert_eq!(listed(&app), [channel, runs]);
}

/// The key of a project that was opened as a folder, and again once that was a
/// repository, differs from the one a bot was saved with.
#[test]
fn a_bot_is_listed_under_the_project_of_its_main_checkout() {
    let root = tempfile::tempdir().unwrap();
    let folder = root.path().join("alpha");
    let repository = folder.join(".git");
    for (project, saved) in [(&repository, &folder), (&folder, &repository)] {
        let (mut app, ..) = on_a_channel(root.path());
        app.sidebar_model.projects[0].repository = project.clone();
        let id = app.sidebar_model.projects[0].id;
        let mut bots = ["Same", "Other"].map(bot);
        for (bot, saved) in bots.iter_mut().zip([saved, &root.path().join("beta/.git")]) {
            bot.project_agnostic = false;
            bot.repository = Some(saved.clone());
        }
        list(&mut app, &bots);
        let listed = |id| {
            let mut rows = app.sidebar_model.bots.iter();
            rows.find(|row| row.id == id).unwrap().project
        };
        assert_eq!(listed(bots[0].id), Some(id), "{saved:?} in {project:?}");
        assert_eq!(listed(bots[1].id), None);
    }
}

#[test]
fn the_switcher_goes_between_channels_and_bots() {
    use crate::workspace::FocusDirection;

    let root = tempfile::tempdir().unwrap();
    let (mut app, channel, _) = on_a_channel(root.path());
    let [kept, mut other] = ["Kept", "Other"].map(bot);
    other.pinned = false;
    list(&mut app, &[kept.clone(), other]);
    app.refresh_sidebar_channels();
    app.capture_workspace_history();
    drop(app.open_bot(kept.id));
    app.capture_workspace_history();

    let action = app.next_workspace(FocusDirection::Right).unwrap();
    let there: Vec<_> = app
        .chrome_ui
        .workspace_switcher_rows
        .iter()
        .map(|row| row.destination)
        .collect();
    assert_eq!(
        there[..2],
        [
            WorkspaceDestination::Bot(kept.id),
            WorkspaceDestination::Channel(channel)
        ]
    );
    assert_eq!(
        there
            .iter()
            .filter(|row| matches!(row, WorkspaceDestination::Bot(_)))
            .count(),
        1
    );
    drop(app.update(Message::Sidebar(action)));
    assert_eq!(app.durable.active_channel, Some(channel));
}

#[test]
fn a_file_of_bots_is_reviewed_apart_from_any_bot() {
    use crate::automation_ui::import_review::Message as Review;
    let root = tempfile::tempdir().unwrap();
    let (mut app, _, _) = on_a_channel(root.path());
    let bot = bot("WhatsApp");
    list(&mut app, std::slice::from_ref(&bot));
    let open = Message::Sidebar(SidebarAction::OpenBot(bot.id));
    drop(app.update(open.clone()));
    app.automation_ui.review_import(Vec::new(), Vec::new(), &[]);
    drop(app.open_automations());
    assert_eq!(app.shown_bot_place(), Some(BotPlace::Shared));
    assert_eq!(marked(&app), [] as [Uuid; 0]);

    // What was chosen there is asked about where it is.
    drop(
        app.update(Message::AutomationUi(Action::Import(Review::ChooseAll(
            true,
        )))),
    );
    drop(app.update(open.clone()));
    assert!(app.automation_ui.reviews_import());
    assert_eq!(app.shown_bot_place(), Some(BotPlace::Shared));
    assert_eq!(shown(&app), [page(&app)]);

    let question = app.automation_ui.draft_question().unwrap();
    drop(app.update(Message::AutomationUi(Action::DiscardDraft(question))));
    assert!(!app.automation_ui.reviews_import());
    assert_eq!(app.shown_bot_place(), Some(BotPlace::Bot(bot.id)));

    // One left untouched makes way.
    app.automation_ui.review_import(Vec::new(), Vec::new(), &[]);
    drop(app.open_automations());
    assert_eq!(app.shown_bot_place(), Some(BotPlace::Shared));
    drop(app.update(open));
    assert!(!app.automation_ui.reviews_import());
    assert_eq!(app.shown_bot_place(), Some(BotPlace::Bot(bot.id)));
}

#[test]
fn a_chat_the_person_took_over_stays_when_the_next_run_starts() {
    let (mut app, mut runs, ..) = Runs::new();
    let theirs = runs.start(&mut app);
    runs.take_over(&mut app, theirs);
    let next = runs.start(&mut app);
    assert!(open(&app, theirs) && open(&app, next));
    // The one nobody wrote in goes, whoever else is there.
    let last = runs.start(&mut app);
    assert!(open(&app, theirs) && open(&app, last) && !open(&app, next));
}

/// Nothing tells the window which runs it showed by itself but what it stored.
#[test]
fn a_run_shown_before_a_restart_gives_way_to_the_next() {
    let (mut app, mut runs, ..) = Runs::new();
    let before = runs.start(&mut app);
    let stored = app.persistent_workspace().bot_runs.clone();
    assert_eq!(Vec::from_iter(stored), [before]);
    app.bot_places = State::default();
    let after = runs.start(&mut app);
    assert!(open(&app, after) && !open(&app, before));
}

/// A window started again counts every chat as shared with the others, and no
/// view ever lists one in a bot's place to say otherwise.
#[test]
fn a_bots_chat_closes_at_the_first_try_after_the_window_started_again() {
    let (mut app, mut runs, ..) = Runs::new();
    let chat = runs.start(&mut app);
    runs.list(&mut app);
    press(&mut app, runs.bot.id);
    app.shared_views = shared_views::State::for_workspace(&app.durable);
    runs.publish(&mut app);
    assert!(app.durable.local_only_cards.contains(&chat));
    assert!(app.shared_views.attached.contains(&chat));

    drop(app.request_chat_close(chat));
    if app.dialogs.chat_close_confirm.is_some() {
        drop(app.confirm_chat_close());
    }
    assert!(!open(&app, chat));
    assert!(!app.notice_stands(notices::NoticeKey::CloseKept(chat)));
    assert!(app.terminal_close_state.held_chats.is_empty());
}

/// What an earlier version took for the title of a chat a bot is asked in.
const HEADING: &str = "[cagents permission request from session c50f9174]";

#[test]
fn a_chat_titled_with_what_heads_a_permission_request_goes_by_its_bot() {
    let (mut app, mut runs, ..) = Runs::new();
    runs.list(&mut app);
    let chat = runs.start(&mut app);
    // As an earlier daemon calls its agent.
    let id = crate::model::AgentId::from_uuid(chat.as_uuid());
    let labels = vec![(id, HEADING.to_owned())];
    let labels = super::super::workspace_model_sync::ModelUpdate::AgentLabels(labels);
    drop(app.apply_workspace_model_update(labels));
    app.card_state_mut(chat).unwrap().title = HEADING.into();
    let shown = |app: &Cagents| {
        let card = app.card_state(chat).unwrap();
        app.card_display_title(card).to_owned()
    };
    assert_eq!(shown(&app), "WhatsApp");
    assert_eq!(app.notice_pane_name(chat).as_deref(), Some("“WhatsApp”"));
    // Closed, or in a window that no longer knows the run's agent.
    runs.model
        .agents
        .retain(|agent| agent.id.as_uuid() != chat.as_uuid());
    runs.publish(&mut app);
    assert_eq!(shown(&app), "WhatsApp");
    // A title of its own stays, and a bot no longer listed has no name.
    app.card_state_mut(chat).unwrap().title = "Which tests to allow".into();
    assert_eq!(shown(&app), "Which tests to allow");
    app.card_state_mut(chat).unwrap().title = HEADING.into();
    list(&mut app, &[]);
    assert_eq!(shown(&app), crate::workspace_model::NEW_CHAT);
}

/// A run goes by what the daemon says it is called, and not by what its
/// provider makes of it, also in a window that was started again.
#[test]
fn a_run_keeps_its_name_when_the_window_is_started_again() {
    let (mut app, mut runs, ..) = Runs::new();
    runs.list(&mut app);
    let chat = runs.start(&mut app);
    let id = crate::model::AgentId::from_uuid(chat.as_uuid());
    let label = |app: &mut Cagents| {
        let labels = vec![(id, "WhatsApp".to_owned())];
        let labels = super::super::workspace_model_sync::ModelUpdate::AgentLabels(labels);
        drop(app.apply_workspace_model_update(labels));
    };
    label(&mut app);
    app.card_state_mut(chat).unwrap().title = "Review of a command".into();
    app.chrome_ui.agent_labels.clear();
    app.chrome_ui.agent_title_sources.clear();
    let shown = |app: &Cagents| {
        let card = app.card_state(chat).unwrap();
        app.card_display_title(card).to_owned()
    };
    assert_eq!(shown(&app), "Review of a command");
    label(&mut app);
    app.chrome_ui.agent_title_sources.clear();
    assert_eq!(shown(&app), "WhatsApp");
    // Another conversation in its pane has a name of its own.
    let CardKind::Chat(session) = &mut app.card_state_mut(chat).unwrap().kind else {
        panic!("a run's chat")
    };
    session.id = crate::model::TerminalId::new();
    session.launch.session_id = Some("another".into());
    session.proof = None;
    assert_eq!(shown(&app), "Review of a command");
}

#[test]
fn a_place_left_on_a_run_comes_back_on_the_one_that_replaced_it() {
    let (mut app, mut runs, _, channel) = Runs::new();
    let own = add_pane(&mut app, runs.bot.id);
    let first = runs.start(&mut app);
    runs.list(&mut app);
    press(&mut app, runs.bot.id);
    drop(app.update(Message::FocusCard(first)));
    only_read(&mut app, first);
    drop(app.handle_channel_ui(channel_ui::Action::Open(channel)));
    settle(&mut app);
    let next = runs.start(&mut app);
    assert!(!open(&app, first));
    press(&mut app, runs.bot.id);
    assert_eq!(shown(&app), [own, next]);
    assert_eq!(app.workspace.focused(), Some(next));
}

#[test]
fn a_page_gives_way_only_to_a_chat_of_its_bot_that_was_asked_for() {
    let (mut app, mut runs, _, channel) = Runs::new();
    let id = runs.bot.id;
    press(&mut app, id);
    let page = page(&app);
    assert_eq!(shown(&app), [page]);

    // A terminal opened beside it, even in the bot's folder, is no run of it.
    let mut beside = terminal(&runs.bot.directory);
    let terminal = beside.id;
    beside.title = "Terminal".into();
    let durable = Arc::make_mut(&mut app.durable);
    durable.cards.push(beside);
    durable
        .card_scopes
        .insert(terminal, BotPlace::Bot(id).strip());
    drop(app.show_bot_strip(BotPlace::Bot(id), DurableChange::None));
    settle(&mut app);
    assert_eq!(shown(&app), [page, terminal]);
    drop(app.handle_channel_ui(channel_ui::Action::Open(channel)));
    settle(&mut app);
    press(&mut app, id);
    assert_eq!(shown(&app), [page, terminal]);
    close(&mut app, terminal);
    assert_eq!(shown(&app), [page]);

    // Neither does a run that a schedule began take it from under them.
    press(&mut app, id);
    let run = runs.start(&mut app);
    assert_eq!(shown(&app), [page, run]);
    assert_eq!(app.workspace.focused(), Some(page));
    settle(&mut app);
    close(&mut app, run);

    // Nor does one after a run they asked for was refused.
    assert_eq!(shown(&app), [page]);
    app.expect_bot_chat(id);
    app.no_bot_chat_comes(id);
    let run = runs.start(&mut app);
    assert_eq!(shown(&app), [page, run]);
    settle(&mut app);
    close(&mut app, run);

    // The run they ask for does.
    assert_eq!(shown(&app), [page]);
    app.expect_bot_chat(id);
    let asked = runs.start(&mut app);
    assert_eq!(shown(&app), [asked]);
}

#[test]
fn a_form_with_changes_stays_with_its_bot() {
    let root = tempfile::tempdir().unwrap();
    let (mut app, channel, _) = on_a_channel(root.path());
    let [one, other] = ["One", "Other"].map(bot);
    list(&mut app, &[one.clone(), other.clone()]);
    press(&mut app, one.id);
    write_in_form(&mut app, &one);

    // Going back to it only shows it.
    drop(app.handle_channel_ui(channel_ui::Action::Open(channel)));
    settle(&mut app);
    press(&mut app, one.id);
    assert_eq!(app.automation_ui.draft_question(), None);
    assert!(app.automation_ui.draft_dirty());
    assert_eq!(shown(&app), [page(&app)]);

    // Going to another asks first, where the form is.
    for keeps in [true, false] {
        press(&mut app, other.id);
        let question = app.automation_ui.draft_question().unwrap();
        assert_eq!(app.shown_bot_place(), Some(BotPlace::Bot(one.id)));
        assert_eq!(marked(&app), [one.id]);
        act(
            &mut app,
            if keeps {
                Action::KeepDraft(question)
            } else {
                Action::DiscardDraft(question)
            },
        );
        assert_eq!(app.automation_ui.draft_dirty(), keeps);
        let bot = if keeps { one.id } else { other.id };
        assert_eq!(app.shown_bot_place(), Some(BotPlace::Bot(bot)));
        assert_eq!(marked(&app), [bot]);
        assert_eq!(shown(&app), [page(&app)]);
    }
}

#[test]
fn a_bot_that_ran_out_of_sight_has_its_latest_chat_looked_for() {
    use super::super::{bot_chat, steward_ui::OpenedRun};
    let (mut app, mut runs, _, channel) = Runs::new();
    let id = runs.bot.id;
    let earlier = runs.start(&mut app);
    runs.bot.last_state = Some(FiringState::Succeeded);
    runs.end(&mut app, earlier);
    // Its later runs reach this window only as history.
    runs.bot.visibility = crate::automations::Visibility::Headless;
    runs.list(&mut app);
    let latest = runs.start(&mut app);
    assert!(open(&app, earlier) && !open(&app, latest));

    press(&mut app, id);
    assert_eq!(shown(&app), [earlier]);
    assert_eq!(app.bot_chat_sought, Some(id));
    let agent = runs.model.agents.last().unwrap().clone();
    let found = bot_chat::Found::on_arrival(
        &app,
        id,
        OpenedRun::Run {
            agent: Box::new(agent),
            active: true,
        },
    );
    drop(app.update(Message::BotChatFound(found)));
    assert_eq!(shown(&app), [latest]);

    // One the person wrote in is what they come back to.
    runs.take_over(&mut app, latest);
    drop(app.handle_channel_ui(channel_ui::Action::Open(channel)));
    settle(&mut app);
    press(&mut app, id);
    assert_eq!(shown(&app), [latest]);
    assert_eq!(app.bot_chat_sought, None);
}

#[test]
fn closing_the_only_page_returns_to_where_the_person_was() {
    use crate::sidebar::{BotsAction, BotsPage};
    let root = tempfile::tempdir().unwrap();
    let (mut app, channel, panes) = on_a_channel(root.path());
    app.refresh_sidebar_channels();
    let [one, other] = ["One", "Other"].map(bot);
    list(&mut app, &[one.clone(), other.clone()]);

    let pages = [
        SidebarAction::OpenBot(one.id),
        SidebarAction::Bots(BotsAction::Open(BotsPage::History)),
        SidebarAction::Bots(BotsAction::Open(BotsPage::Commands)),
        SidebarAction::NewBot { project: None },
    ];
    for open in pages {
        drop(app.update(Message::Sidebar(open.clone())));
        assert_eq!(shown(&app), [page(&app)], "{open:?}");
        let only = page(&app);
        app.automation_ui.discard_draft_before_close();
        close(&mut app, only);
        assert_eq!(app.durable.active_channel, Some(channel), "{open:?}");
        assert_eq!(shown(&app), panes);
    }

    // Each is left once, or two of them would only lead to each other.
    press(&mut app, one.id);
    press(&mut app, other.id);
    let only = page(&app);
    close(&mut app, only);
    assert_eq!(app.shown_bot_place(), Some(BotPlace::Bot(one.id)));
    settle(&mut app);
    let only = page(&app);
    close(&mut app, only);
    assert_eq!(app.durable.active_channel, Some(channel));

    // So does a new bot given up, but not where they were among the bots.
    drop(app.update(Message::Sidebar(SidebarAction::NewBot { project: None })));
    act(&mut app, Action::CancelEdit);
    assert_eq!(app.durable.active_channel, Some(channel));
    drop(
        app.update(Message::Sidebar(SidebarAction::Bots(BotsAction::Open(
            BotsPage::History,
        )))),
    );
    drop(app.update(Message::Sidebar(SidebarAction::NewBot { project: None })));
    act(&mut app, Action::CancelEdit);
    assert_eq!(app.shown_bot_place(), Some(BotPlace::Shared));
}

#[test]
fn a_bot_that_is_gone_is_left_and_not_asked_for() {
    let root = tempfile::tempdir().unwrap();
    let (mut app, channel, panes) = on_a_channel(root.path());
    app.refresh_sidebar_channels();
    let [one, other] = ["One", "Other"].map(bot);
    list(&mut app, &[one.clone(), other.clone()]);
    press(&mut app, one.id);
    let database = root.path().join("state.sqlite3");
    let mut app = restart(app, &database, false);
    settle(&mut app);
    assert_eq!(app.shown_bot_place(), Some(BotPlace::Bot(one.id)));

    app.refresh_sidebar_channels();
    list(&mut app, &[other]);
    settle(&mut app);
    assert_eq!(app.durable.active_channel, Some(channel));
    assert_eq!(shown(&app), panes);
    assert_ne!(app.automation_ui.page_bot(), Some(one.id));
}

#[test]
fn a_bot_whose_runs_are_in_a_chosen_channel_goes_straight_there() {
    let root = tempfile::tempdir().unwrap();
    let (mut app, release, _) = on_a_channel(root.path());
    let pane = terminal(&root.path().join("alpha"));
    let there = pane.id;
    let chosen = add_channel(&mut app, "Nightly", vec![pane]);
    let mut bot = bot("Nightly");
    bot.project_agnostic = false;
    bot.channel = Some(chosen);
    list(&mut app, std::slice::from_ref(&bot));
    // Before its first run nothing of it is there.
    press(&mut app, bot.id);
    assert_eq!(app.shown_bot_place(), Some(BotPlace::Bot(bot.id)));

    bot.last_state = Some(FiringState::Succeeded);
    list(&mut app, std::slice::from_ref(&bot));
    press(&mut app, bot.id);
    assert_eq!(app.durable.active_channel, Some(chosen));
    assert_eq!(shown(&app), [there]);

    // Its own place is still one they were at, and the one before it too.
    drop(app.update(Message::Travel(Travel::Back)));
    assert_eq!(app.shown_bot_place(), Some(BotPlace::Bot(bot.id)));
    drop(app.update(Message::Travel(Travel::Back)));
    assert_eq!(app.durable.active_channel, Some(release));
    drop(app.update(Message::Travel(Travel::Forward)));
    drop(app.update(Message::Travel(Travel::Forward)));
    assert_eq!(app.durable.active_channel, Some(chosen));
}

/// Tells the window that a scheduled run of `bot` was skipped.
fn skip(app: &mut Cagents, bot: Uuid) {
    use crate::notifications::{Event, Evidence, Kind, Notice, Snapshot, Target};
    let notice = Notice {
        id: Uuid::new_v4(),
        delivered: false,
        acknowledged: false,
        window: None,
        event: Event {
            target: Target::Automation {
                id: bot,
                sequence: 1,
            },
            source_session: None,
            provider: None,
            directory: None,
            destination: None,
            content: None,
            evidence: Evidence {
                key: format!("automation:{bot}:missed:1"),
                kind: Kind::Failed,
            },
        },
    };
    let snapshot = Snapshot {
        notices: vec![notice],
        diagnostic: None,
    };
    drop(app.update_notifications(notification_ui::Action::Snapshot(snapshot)));
}

#[test]
fn a_bot_whose_run_was_skipped_shows_its_chat_and_says_so_in_passing() {
    let (mut app, mut runs, _, channel) = Runs::new();
    let id = runs.bot.id;
    let chat = runs.start(&mut app);
    // It keeps to that chat, so there is nothing to look for.
    runs.bot.reuse_agent = Some(crate::model::AgentId::from_uuid(chat.as_uuid()));
    runs.list(&mut app);
    assert_eq!(app.durable.active_channel, Some(channel));
    skip(&mut app, id);
    assert!(app.sidebar_model.bots[0].notice.is_some());

    press(&mut app, id);
    assert_eq!(app.shown_bot_place(), Some(BotPlace::Bot(id)));
    assert_eq!(app.workspace.focused(), Some(chat));
    assert_eq!(shown(&app), [chat]);
    // It has been looked at now.
    assert_eq!(app.sidebar_model.bots[0].notice, None);
    let key = NoticeKey::BotRunMissed(id);
    let said = "A scheduled run of WhatsApp was skipped.";
    assert!(app.notices.says(key.clone(), said));
    let entry = app.notices.recent().next().unwrap();
    assert!(entry.expires_at.is_some(), "and it passes");
    let why = app.logged_actions(entry).remove(0);
    drop(app.update(why.message));
    assert_eq!(app.workspace.focused(), Some(page(&app)));
    assert_eq!(app.automation_ui.page_bot(), Some(id));
    assert!(!app.notices.has(key));
}

/// Its page says it all.
#[test]
fn a_bot_without_a_chat_whose_run_was_skipped_shows_its_page_alone() {
    let root = tempfile::tempdir().unwrap();
    let (mut app, ..) = on_a_channel(root.path());
    let mut bot = bot("One");
    bot.paused_because = Some("Its project was closed.".into());
    list(&mut app, std::slice::from_ref(&bot));
    skip(&mut app, bot.id);
    press(&mut app, bot.id);
    assert_eq!(shown(&app), [page(&app)]);
    assert!(!app.notices.has(NoticeKey::BotRunMissed(bot.id)));
    // What holds the bot up stays on its row.
    let row = &app.sidebar_model.bots[0];
    assert_eq!(row.notice, None);
    assert!(row.warning.is_some());
}

/// The folder of a bot without a project is its place's own path, and no
/// project lists it.
#[test]
fn a_chat_the_person_opens_in_a_bots_place_is_the_bots_and_can_start_after_a_restart() {
    let root = tempfile::tempdir().unwrap();
    let (mut app, ..) = on_a_channel(root.path());
    let bot = bot("One");
    list(&mut app, std::slice::from_ref(&bot));
    press(&mut app, bot.id);
    let folder = BotPlace::Bot(bot.id).strip();
    let chat = super::super::chat_ui::tests::draft_chat_in(
        &mut app,
        crate::agent::Provider::Codex,
        &folder,
    );
    assert_eq!(app.card_bot_place(chat), Some(bot.id));
    assert!(app.bot_place_holds_panes(bot.id));
    app.sidebar_state.set_approval_requests([chat].into());
    assert_eq!(app.bot_news().get(&bot.id).unwrap().chats.state(), {
        Some(crate::sidebar::AttentionState::Approval)
    });

    let mut app = restart(app, &root.path().join("state.sqlite3"), false);
    settle(&mut app);
    assert!(open(&app, chat));
    assert_eq!(app.card_bot_place(chat), Some(bot.id));
    assert!(!app.shared_chat_creation_revoked(chat, None));

    // Nor is one that an older version left without a place.
    Arc::make_mut(&mut app.durable).card_scopes.remove(&chat);
    app.settle_bot_panes();
    assert_eq!(app.card_bot_place(chat), Some(bot.id));
    assert!(!app.shared_chat_creation_revoked(chat, None));
}

/// A chat may ask something after its run ended, or under a bot that is off.
#[test]
fn a_bots_row_says_what_the_chats_in_its_place_do() {
    use crate::sidebar::AttentionSummary;
    use cagents_ui_kit::bot::End;
    let root = tempfile::tempdir().unwrap();
    let (mut app, ..) = on_a_channel(root.path());
    let mut bot = bot("One");
    bot.enabled = false;
    list(&mut app, std::slice::from_ref(&bot));
    let mut row = |waiting, unread| {
        let news = AttentionSummary {
            waiting,
            unread,
            ..AttentionSummary::default()
        };
        let news = super::News {
            chats: news,
            running: None,
        };
        app.bot_places.news.insert(bot.id, news);
        app.sync_sidebar_bots();
        let row = &app.sidebar_model.bots[0];
        (row.end, row.unread)
    };
    assert_eq!(row(0, 0), (Some(End::Off), false));
    assert_eq!(row(0, 1), (Some(End::Off), true));
    assert_eq!(
        row(1, 0),
        (
            Some(End::Asks(crate::sidebar::AttentionState::Waiting)),
            false
        )
    );
}

/// Clicks the notification of a run whose chat is in `session`.
fn open_noticed_run(
    app: &mut Cagents,
    session: Option<crate::model::TerminalId>,
) -> crate::model::RunId {
    use crate::notifications::{Event, Evidence, Kind, Notice, Snapshot, Target};
    let run = crate::model::RunId::new();
    let notice = Notice {
        id: Uuid::new_v4(),
        event: Event {
            target: Target::AgentRun(run),
            source_session: session,
            provider: None,
            directory: None,
            destination: None,
            evidence: Evidence {
                key: run.to_string(),
                kind: Kind::Succeeded,
            },
            content: None,
        },
        delivered: true,
        acknowledged: false,
        window: None,
    };
    drop(
        app.update_notifications(notification_ui::Action::Snapshot(Snapshot {
            notices: vec![notice],
            diagnostic: None,
        })),
    );
    let click = notification_ui::Action::Activated(Target::AgentRun(run));
    drop(app.update(Message::NotificationUi(click)));
    // The page reads the run, not a bot in its stead.
    assert_eq!(app.automation_ui.page_bot(), None);
    run
}

/// Presses "Try again" on the page as it is drawn.
fn try_again(app: &mut Cagents) {
    let view = || app.automation_ui.view();
    let pressed = crate::ui_controls::accessibility_probe::press_control(view, "Try again");
    assert_eq!(pressed.len(), 1);
    for action in pressed {
        drop(app.update(Message::AutomationUi(action)));
    }
}

/// Answers the page's read of `run`, a run of `bot`, or fails it.
fn answer_run(app: &mut Cagents, run: crate::model::RunId, bot: Option<Uuid>) {
    let (sequence, read) =
        crate::automation_ui::test_support::noticed_run(&app.automation_ui).expect("a run is read");
    assert_eq!(read, run);
    let result = bot.map(|bot| {
        let mut automation = automation();
        automation.id = bot;
        Response::Detail(Box::new(crate::automations::RunDetail {
            firing: crate::automation_ui::test_support::firing(&automation),
            definition: automation.definition,
            agent: None,
            run: None,
            chat_detached: false,
            prompt: None,
        }))
    });
    drop(app.update(Message::AutomationReceived {
        sequence,
        result: Arc::new(result.ok_or_else(|| "The background service didn't answer".into())),
        receipt_source: None,
        open_from: None,
    }));
}

#[test]
fn a_run_opened_from_a_notification_is_shown_in_its_bots_place() {
    // Its chat tells whose it is, unless the person took that over or it is
    // no longer known; then the run does, once it is read.
    for (known, taken) in [(true, false), (true, true), (false, false)] {
        let (mut app, mut runs, ..) = Runs::new();
        let bot = runs.bot.id;
        let card = runs.start(&mut app);
        let session = runs.model.agents.last().unwrap().session.as_ref();
        let session = session.map(|session| session.id()).filter(|_| known);
        if taken {
            runs.take_over(&mut app, card);
        }
        assert_eq!(app.shown_bot_place(), None);

        let run = open_noticed_run(&mut app, session);
        let place = if known && !taken {
            BotPlace::Bot(bot)
        } else {
            BotPlace::Shared
        };
        assert_eq!(app.shown_bot_place(), Some(place));
        let page = page(&app);
        assert_eq!(app.workspace.focused(), Some(page));

        answer_run(&mut app, run, Some(bot));
        assert_eq!(app.shown_bot_place(), Some(BotPlace::Bot(bot)));
        assert_eq!(app.workspace.focused(), Some(page));
        assert_eq!(app.automation_ui.page_bot(), Some(bot));
    }
}

#[test]
fn a_run_that_could_not_be_read_is_read_again_in_its_bots_place() {
    let (mut app, mut runs, ..) = Runs::new();
    let bot = runs.bot.id;
    runs.start(&mut app);
    let session = runs.model.agents.last().unwrap().session.as_ref();
    let session = session.map(|session| session.id());
    let run = open_noticed_run(&mut app, session);
    for _ in 0..2 {
        answer_run(&mut app, run, None);
        settle(&mut app);
        assert_eq!(app.shown_bot_place(), Some(BotPlace::Bot(bot)));
        assert!(app.automation_ui.shows_all_history());

        try_again(&mut app);
        settle(&mut app);
        assert_eq!(app.shown_bot_place(), Some(BotPlace::Bot(bot)));
        assert!(!app.automation_ui.shows_all_history());
        assert_eq!(app.automation_ui.page_bot(), None);
    }

    // Reading on in the history leaves the run where it was opened.
    answer_run(&mut app, run, None);
    drop(app.update(Message::AutomationUi(Action::MoreHistory)));
    if let Some((sequence, response)) =
        crate::automation_ui::test_support::nothing(&app.automation_ui)
    {
        drop(app.update(Message::AutomationReceived {
            sequence,
            result: Arc::new(Ok(response)),
            receipt_source: None,
            open_from: None,
        }));
    }
    settle(&mut app);
    assert_eq!(app.shown_bot_place(), Some(BotPlace::Bot(bot)));
    try_again(&mut app);
    settle(&mut app);
    assert_eq!(app.shown_bot_place(), Some(BotPlace::Bot(bot)));

    // What concerns every bot isn't shown in the place of one.
    answer_run(&mut app, run, None);
    drop(app.update(Message::AutomationUi(Action::AllHistory)));
    assert_eq!(app.shown_bot_place(), Some(BotPlace::Shared));

    // One left there isn't gone back to.
    let run = open_noticed_run(&mut app, session);
    answer_run(&mut app, run, None);
    assert!(app.bot_places.unread_run.is_some());
    drop(app.show_bot_place(BotPlace::Shared));
    settle(&mut app);
    assert_eq!(app.bot_places.unread_run, None);
}

/// It opens among all bots, and again there when it couldn't be read. Once it
/// is, it is shown in the place of its bot, which goes with it unless a chat of
/// the bot is still there.
#[test]
fn a_run_of_a_removed_bot_is_shown_until_it_is_closed() {
    for chat_left in [true, false] {
        let (mut app, mut runs, _, channel) = Runs::new();
        let bot = runs.bot.id;
        let session = chat_left.then(|| {
            runs.start(&mut app);
            let session = runs.model.agents.last().unwrap().session.as_ref();
            session.unwrap().id()
        });
        list(&mut app, &[]);
        settle(&mut app);
        assert!(app.bot_is_gone(bot));
        assert_eq!(app.durable.active_channel, Some(channel));

        let run = open_noticed_run(&mut app, session);
        assert_eq!(app.shown_bot_place(), Some(BotPlace::Shared));
        answer_run(&mut app, run, None);
        try_again(&mut app);
        settle(&mut app);
        assert_eq!(app.shown_bot_place(), Some(BotPlace::Shared));

        answer_run(&mut app, run, Some(bot));
        settle(&mut app);
        assert_eq!(app.shown_bot_place(), Some(BotPlace::Bot(bot)));
        assert_eq!(app.automation_ui.page_bot(), Some(bot));
        assert_eq!(app.workspace.focused(), Some(page(&app)));

        drop(app.update(Message::AutomationUi(Action::CloseRun)));
        settle(&mut app);
        assert_eq!(app.bot_place_holds_panes(bot), chat_left);
        assert_eq!(app.shown_bot_place() == Some(BotPlace::Bot(bot)), chat_left);
    }
}

/// [`bot`] that works in `app`'s project.
fn project_bot(app: &Cagents, name: &str) -> Summary {
    let project = &app.sidebar_model.projects[0];
    Summary {
        project_agnostic: false,
        directory: project.worktrees[0].path.clone(),
        repository: Some(project.repository.clone()),
        ..bot(name)
    }
}

fn projects(app: &Cagents) -> Vec<Option<ProjectId>> {
    let bots = app.sidebar_model.bots.iter();
    bots.map(|bot| bot.project).collect()
}

#[test]
fn a_bot_is_listed_under_the_project_it_works_in_while_that_is_listed() {
    let root = tempfile::tempdir().unwrap();
    let (mut app, ..) = on_a_channel(root.path());
    let alpha = app.sidebar_model.projects[0].id;
    let ours = project_bot(&app, "1 ours");
    let untold = Summary {
        repository: None,
        ..project_bot(&app, "2 from a daemon that names no repository")
    };
    // Its project isn't open, though its folder is in one that is.
    let within = app.sidebar_model.projects[0].repository.join("other");
    let elsewhere = Summary {
        directory: within.clone(),
        repository: Some(within),
        ..project_bot(&app, "3 in a project that isn't open")
    };
    let general = bot("4 in none");
    list(&mut app, &[ours.clone(), untold, elsewhere, general]);
    assert_eq!(projects(&app), [Some(alpha), Some(alpha), None, None]);

    // Closing the project leaves the bot, which goes on running.
    let closed = std::mem::take(&mut *app.sidebar_model.projects);
    app.refresh_sidebar_channels();
    assert_eq!(projects(&app), [None; 4]);
    *app.sidebar_model.projects = closed;
    app.refresh_sidebar_channels();
    assert_eq!(projects(&app), [Some(alpha), Some(alpha), None, None]);
}

#[test]
fn the_keyboard_opens_a_projects_bot_and_its_panes_lead_back_to_its_row() {
    let root = tempfile::tempdir().unwrap();
    let (mut app, ..) = on_a_channel(root.path());
    let alpha = app.sidebar_model.projects[0].id;
    let ours = project_bot(&app, "Ours");
    list(&mut app, std::slice::from_ref(&ours));
    let pane = add_pane(&mut app, ours.id);
    let row = SelectionRow::Bot(ours.id);
    assert!(app.visible_sidebar_rows().contains(&row));

    drop(app.update(Message::Sidebar(SidebarAction::NavigateRow {
        row,
        key: cosmic::iced::keyboard::key::Named::Enter,
    })));
    assert_eq!(app.shown_bot_place(), Some(BotPlace::Bot(ours.id)));
    assert_eq!(marked(&app), [ours.id]);

    drop(app.update(Message::Sidebar(SidebarAction::ToggleProject(alpha))));
    assert!(!app.visible_sidebar_rows().contains(&row));
    assert_eq!(app.reveal_card_row(pane), Some(row));
    assert!(app.visible_sidebar_rows().contains(&row));
}

#[test]
fn a_projects_menu_starts_a_bot_that_works_in_it() {
    let root = tempfile::tempdir().unwrap();
    let (mut app, ..) = on_a_channel(root.path());
    let project = &app.sidebar_model.projects[0];
    let (id, repository) = (project.id, project.repository.clone());
    for (from, place) in [(Some(id), Some(&*repository)), (None, None)] {
        drop(app.update(Message::Sidebar(SidebarAction::NewBot { project: from })));
        assert!(app.automation_ui.has_draft());
        assert_eq!(app.automation_ui.draft_project_for_test(), place);
        app.automation_ui.discard_draft_before_close();
    }
}

#[test]
fn cached_bot_channel_index_matches_linear_lookup_and_invalidates_on_list_change() {
    let root = tempfile::tempdir().unwrap();
    let (mut app, ordinary_channel, _) = on_a_channel(root.path());
    let own_a = add_channel(&mut app, "Bot A", Vec::new());
    let own_b = add_channel(&mut app, "Bot B", Vec::new());
    let chosen_channel = add_channel(&mut app, "Shared channel", Vec::new());

    let mut bot_a = bot("Bot A");
    bot_a.channel = Some(own_a);
    bot_a.own_channel = true;
    let mut bot_b = bot("Bot B");
    bot_b.channel = Some(own_b);
    bot_b.own_channel = true;
    let mut bot_chosen = bot("Bot Chosen");
    bot_chosen.channel = Some(chosen_channel);
    bot_chosen.own_channel = false;

    list(
        &mut app,
        &[bot_a.clone(), bot_b.clone(), bot_chosen.clone()],
    );

    assert_eq!(app.channel_bot(ordinary_channel), None);
    assert_eq!(app.channel_bot(chosen_channel), None);
    assert_eq!(app.channel_bot(own_a), Some(bot_a.id));
    assert_eq!(app.channel_bot(own_b), Some(bot_b.id));
    assert_eq!(app.bot_channel(bot_a.id), Some(own_a));
    assert_eq!(app.bot_channel(bot_chosen.id), None);
    assert_eq!(app.bot_channels(), HashSet::from([own_a, own_b]));
    assert_eq!(app.bot_summary(bot_a.id).map(|row| row.id), Some(bot_a.id));

    // A pane in bot A's channel and a pane in bot B's strip report news only
    // when open and holding attention.
    let pane_a = terminal(Path::new("/fixture"));
    let pane_a_id = pane_a.id;
    {
        let durable = Arc::make_mut(&mut app.durable);
        durable.cards.push(pane_a);
        durable
            .channels
            .iter_mut()
            .find(|channel| channel.id == own_a)
            .unwrap()
            .cards
            .push(pane_a_id);
    }
    let pane_b = add_pane(&mut app, bot_b.id);
    app.sidebar_state.observe_card_update(pane_a_id);
    app.sidebar_state.observe_card_update(pane_b);
    let news = app.bot_news();
    assert_eq!(news.get(&bot_a.id).map(|n| n.chats.unread), Some(1));
    assert_eq!(news.get(&bot_b.id).map(|n| n.chats.unread), Some(1));

    // Closing a pane removes it from `bot_news`.
    Arc::make_mut(&mut app.durable)
        .cards
        .iter_mut()
        .find(|card| card.id == pane_a_id)
        .unwrap()
        .existence = crate::model::Existence::Closed {
        tombstone: crate::model::Tombstone {
            operation_id: None,
            closed_at_unix_ms: 0,
            reason: None,
        },
    };
    let news = app.bot_news();
    assert!(!news.contains_key(&bot_a.id));
    assert_eq!(news.get(&bot_b.id).map(|n| n.chats.unread), Some(1));

    // Updating the summaries list invalidates the cached index immediately.
    list(&mut app, &[bot_b.clone()]);
    assert_eq!(app.channel_bot(own_a), None);
    assert_eq!(app.channel_bot(own_b), Some(bot_b.id));
    assert_eq!(app.bot_channels(), HashSet::from([own_b]));
    assert!(app.bot_summary(bot_a.id).is_none());
}
