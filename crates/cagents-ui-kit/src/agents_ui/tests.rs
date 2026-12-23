//! The Agents view, driven as the window drives it.

use std::collections::HashMap;

use super::{
    list::{DONE_SHOWN, Group},
    *,
};
use crate::{
    agent::{ActivityState, Provider},
    agent_execution::{
        Lineage, State as RunState,
        directory::{
            ContextUsage, Delegation, Entry, Member, Owner, PromptCache, Relation, Scope, Surface,
            TtlBasis, UsageLimit,
        },
    },
    chat::{RequestKind, RequestSummary},
    model::{AgentId, ChannelId},
    sidebar::AttentionState,
};

const NOW: u64 = 1_000_000_000;

fn session(id: u128) -> TerminalId {
    TerminalId::from_uuid(uuid::Uuid::from_u128(id))
}

/// A chat titled `title` that did something `minutes` ago.
fn chat(id: u128, title: &str, state: ActivityState, minutes: u64) -> Member {
    let id = session(id);
    Member {
        session: Entry {
            id,
            surface: Surface::Chat,
            provider: Some(Provider::Claude),
            title: Some(title.to_owned()),
            channel: None,
            view_scope: None,
            channel_repository: None,
            lineage_channel: None,
            state,
            directory: Some("/src/acme".into()),
            worktree: Some("/src/acme".into()),
            project: Some("/src/acme".into()),
            project_name: Some("acme".to_owned()),
            delegation: None,
            relation: Relation::Peer,
            lineage: Lineage(id),
        },
        exited: false,
        failure: None,
        active_at: None,
        limit: None,
        account: None,
        cache: Some(PromptCache {
            requested_at: NOW - minutes * 60_000,
            ttl_ms: 1,
            basis: TtlBasis::Assumed,
            context_tokens: 1,
        }),
        context: Some(ContextUsage {
            tokens: 1,
            budget: None,
        }),
        request: None,
        background: None,
    }
}

fn helper_of(parent: u128, mut member: Member) -> Member {
    member.session.delegation = Some(Delegation {
        agent: AgentId::new(),
        owner: Owner::Session(Lineage(session(parent))),
        run: None,
        run_state: Some(RunState::Running),
    });
    member
}

fn asks(mut member: Member, summary: &str) -> Member {
    member.request = Some(RequestSummary {
        kind: RequestKind::Question,
        summary: summary.to_owned(),
        id: String::new(),
        token: String::new(),
        quick: Vec::new(),
    });
    member
}

fn sessions(sessions: Vec<Member>) -> Sessions {
    Sessions {
        scope: Scope::All,
        caller: None,
        sessions,
    }
}

fn listing(members: Vec<Member>) -> State {
    let mut state = State::default();
    state.take(Read::of(sessions(members), NOW));
    state
}

/// A window with these sessions open.
fn window(panes: impl IntoIterator<Item = (u128, Pane)>) -> Window {
    Window {
        panes: panes
            .into_iter()
            .map(|(id, pane)| (session(id), pane))
            .collect(),
        ..Window::default()
    }
}

fn unread(ids: impl IntoIterator<Item = u128>) -> Window {
    window(ids.into_iter().map(|id| {
        (
            id,
            Pane {
                unread: true,
                ..Pane::default()
            },
        )
    }))
}

/// An arrow key the view answers with no row in focus.
fn step(by: isize) -> Action {
    Action::Step { from: None, by }
}

fn show_helpers(open: bool) -> Action {
    Action::ShowHelpers { from: None, open }
}

/// The list, a line each: a group and its count, or a title.
fn lines(state: &State) -> Vec<String> {
    state
        .items
        .iter()
        .map(|item| match item {
            Item::Heading { group, count } => format!("{} {count}", group.title()),
            Item::Agent { row, helpers, .. } if *helpers > 0 => {
                format!("{} +{helpers}", state.agents.rows[*row].title)
            }
            Item::Agent { row, .. } => state.agents.rows[*row].title.clone(),
            Item::Helper { row } => format!("> {}", state.agents.rows[*row].title),
            Item::Older { count, .. } => format!("{count} older"),
        })
        .collect()
}

fn row<'a>(state: &'a State, title: &str) -> &'a list::Row {
    state
        .agents
        .rows
        .iter()
        .find(|row| row.title == title)
        .unwrap()
}

/// What pressing `key` does while the row `on` has focus.
fn press(state: &State, on: Spot, key: iced::keyboard::key::Named) -> Vec<Action> {
    use cosmic::iced::advanced::{
        Layout, Shell, clipboard, layout,
        widget::{Tree, operation},
    };
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let health = crate::daemon_health::State::Responsive;
    let mut element = state.view(false, &shortcuts, &health);
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut tree = Tree::new(element.as_widget());
    let size = iced::Size::new(1200.0, 700.0);
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, size),
    );
    element.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &mut operation::focusable::focus::<()>(row_id(on)),
    );
    let mut actions = Vec::new();
    let key = iced::keyboard::Key::Named(key);
    element.as_widget_mut().update(
        &mut tree,
        &iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
            modified_key: key.clone(),
            key,
            physical_key: iced::keyboard::key::Physical::Unidentified(
                iced::keyboard::key::NativeCode::Unidentified,
            ),
            location: iced::keyboard::Location::Standard,
            modifiers: iced::keyboard::Modifiers::default(),
            text: None,
            repeat: false,
        }),
        Layout::new(&node),
        iced::mouse::Cursor::Unavailable,
        &renderer,
        &mut clipboard::Null,
        &mut Shell::new(&mut actions),
        &iced::Rectangle::with_size(size),
    );
    actions
}

fn draw(state: &State, width: f32) -> Vec<String> {
    use cosmic::iced::advanced::{Layout, layout, widget::Tree};
    struct Texts<'a>(&'a mut Vec<String>);
    impl iced::advanced::widget::Operation for Texts<'_> {
        fn traverse(
            &mut self,
            operate: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation<()>),
        ) {
            operate(self);
        }
        fn text(
            &mut self,
            _id: Option<&iced::advanced::widget::Id>,
            _bounds: iced::Rectangle,
            text: &str,
        ) {
            self.0.push(text.to_owned());
        }
    }
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let health = crate::daemon_health::State::Responsive;
    let mut element = state.view(false, &shortcuts, &health);
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, iced::Size::new(width, 700.0)),
    );
    let mut texts = Vec::new();
    element.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &mut Texts(&mut texts),
    );
    texts
}

#[test]
fn each_agent_is_listed_once_under_what_it_needs() {
    let mut limited = chat(3, "Export taxes", ActivityState::Idle, 20);
    limited.limit = Some(UsageLimit {
        summary: "Weekly limit reached".into(),
        reset: Some("6pm".into()),
        resets_at: None,
    });
    limited.failure = Some("Weekly limit reached".into());
    let mut failed = chat(4, "Prorate", ActivityState::Idle, 10);
    failed.failure = Some("The provider is overloaded".into());
    let state = listing(vec![
        chat(1, "Offline mode", ActivityState::Idle, 8),
        asks(
            chat(2, "Rank results", ActivityState::Question, 4),
            "Should recency win?",
        ),
        limited,
        failed,
        chat(5, "Renew certificates", ActivityState::Working, 0),
        // The same session listed twice is one agent.
        chat(5, "Renew certificates", ActivityState::Working, 0),
        chat(6, "Fix login", ActivityState::Approval, 11),
    ]);
    assert_eq!(
        lines(&state),
        [
            "Needs you 2",
            // The one that has waited longest.
            "Fix login",
            "Rank results",
            "Not finished 2",
            "Prorate",
            "Export taxes",
            "Working 1",
            "Renew certificates",
            "Done 1",
            "Offline mode",
        ]
    );
    let text = |title| row(&state, title).text.as_deref();
    assert_eq!(text("Rank results"), Some("Should recency win?"));
    // It says what it waits for even when the listing has no request.
    assert_eq!(text("Fix login"), Some("Waiting for your permission"));
    assert_eq!(
        text("Export taxes"),
        Some("Ran out of usage. Claude Code said it resets 6pm.")
    );
    assert_eq!(text("Prorate"), Some("The provider is overloaded"));
    assert_eq!(text("Renew certificates"), None);
    assert_eq!(
        row(&state, "Export taxes").mark,
        Some(AttentionState::Limited)
    );
    assert_eq!(row(&state, "Offline mode").mark, None);
}

#[test]
fn every_agent_has_a_name_and_a_shell_is_not_one() {
    let mut shell = chat(1, "vim", ActivityState::Unknown, 1);
    shell.session.surface = Surface::Terminal;
    shell.session.provider = None;
    let mut terminal = chat(2, "", ActivityState::Idle, 1);
    terminal.session.surface = Surface::Terminal;
    terminal.session.title = None;
    // The listing titles a chat with no name after its channel, which may
    // have none either. Neither that nor a missing reading, as after a
    // resume, says it was never used.
    let mut resumed = chat(3, "", ActivityState::Idle, 2);
    resumed.context = None;
    resumed.cache = None;
    let state = listing(vec![shell, terminal, resumed]);
    assert_eq!(
        lines(&state),
        ["Done 2", "Claude Code in a terminal", "New chat"]
    );
}

#[test]
fn an_agent_in_a_terminal_that_does_not_say_what_it_does_is_not_done() {
    let mut quiet = chat(1, "Migrate", ActivityState::Unknown, 0);
    quiet.session.surface = Surface::Terminal;
    let state = listing(vec![
        quiet.clone(),
        chat(2, "Lead", ActivityState::Idle, 1),
        helper_of(2, {
            quiet.session.id = session(3);
            quiet.session.lineage = Lineage(session(3));
            quiet
        }),
    ]);
    // It holds up nobody, as it may well have nothing to do.
    assert_eq!(lines(&state), ["Working 1", "Migrate", "Done 1", "Lead +1"]);
    assert_eq!(row(&state, "Migrate").mark, None);
}

#[test]
fn a_helper_with_no_name_is_not_called_what_its_channel_is() {
    let channel = ChannelId::new();
    let within = |mut member: Member| {
        member.session.channel = Some(channel);
        member
    };
    let mut state = listing(vec![
        within(chat(1, "Search chores", ActivityState::Idle, 1)),
        within(helper_of(
            1,
            chat(2, "Search chores", ActivityState::Idle, 2),
        )),
        within(helper_of(1, chat(3, "Survey", ActivityState::Idle, 3))),
    ]);
    state.set_window(Window {
        channels: HashMap::from([(channel, "Search chores".to_owned())]),
        ..Window::default()
    });
    state.update(Action::ToggleHelpers(session(1)));
    assert_eq!(
        lines(&state),
        ["Done 1", "Search chores +2", "> New chat", "> Survey"]
    );
}

#[test]
fn helpers_fold_into_the_agent_they_work_for() {
    let mut state = State::default();
    state.set_window(unread([1]));
    state.take(Read::of(
        sessions(vec![
            chat(1, "Lead", ActivityState::Idle, 5),
            helper_of(1, chat(2, "Survey", ActivityState::Working, 0)),
            // A helper's own helper folds into the same agent.
            helper_of(2, chat(3, "Lookup", ActivityState::Idle, 3)),
            // One that asks something is listed by itself, naming who it helps.
            helper_of(1, chat(4, "Migrate", ActivityState::Question, 2)),
            // One whose parent isn't listed is an agent like any other.
            helper_of(9, chat(5, "Orphan", ActivityState::Idle, 1)),
        ]),
        NOW,
    ));
    // Work a helper is still doing comes back to its parent, which isn't
    // done until then.
    assert_eq!(
        lines(&state),
        [
            "Needs you 1",
            "Migrate",
            "Working 1",
            "Lead +2",
            "Done 1",
            "Orphan"
        ]
    );
    // What it already said can still be news.
    assert!(row(&state, "Lead").unread);
    assert_eq!(row(&state, "Migrate").helps.as_deref(), Some("Lead"));
    assert_eq!(row(&state, "Orphan").helps, None);

    state.update(Action::ToggleHelpers(session(1)));
    assert_eq!(
        lines(&state)[2..6],
        ["Working 1", "Lead +2", "> Survey", "> Lookup"]
    );
    state.update(Action::ToggleHelpers(session(1)));
    assert_eq!(lines(&state).len(), 6);
}

#[test]
fn an_agent_waits_for_a_helper_that_asks_and_says_when_one_stopped() {
    let mut failed = helper_of(1, chat(2, "Survey", ActivityState::Idle, 3));
    failed.failure = Some("The provider is overloaded".into());
    let mut members = vec![
        chat(1, "Lead", ActivityState::Idle, 5),
        failed,
        helper_of(1, chat(3, "Migrate", ActivityState::Approval, 2)),
    ];
    let state = listing(members.clone());
    assert_eq!(
        lines(&state),
        ["Needs you 1", "Migrate", "Working 1", "Lead +1"]
    );
    assert!(
        draw(&state, 1200.0)
            .iter()
            .any(|text| text == "1 helper, 1 not finished")
    );
    // A pane with no room for the words shows the icon for them.
    assert!(draw(&state, 480.0).iter().any(|text| text == "1 helper"));
    // Answered and finished, nothing is left to wait for.
    members[2].session.state = ActivityState::Idle;
    assert_eq!(lines(&listing(members)), ["Done 1", "Lead +2"]);
}

#[test]
fn agents_that_name_each_other_as_parent_are_all_listed() {
    let state = listing(vec![
        helper_of(2, chat(1, "One", ActivityState::Idle, 1)),
        helper_of(1, chat(2, "Two", ActivityState::Idle, 2)),
        helper_of(3, chat(3, "Self", ActivityState::Idle, 3)),
    ]);
    assert_eq!(lines(&state), ["Done 3", "One", "Two", "Self"]);
}

#[test]
fn done_lists_unread_then_recent_and_folds_the_rest() {
    let members: Vec<_> = (1..=20_u128)
        .map(|id| chat(id, &format!("Chat {id:02}"), ActivityState::Idle, id as u64))
        .collect();
    let mut state = State::default();
    state.set_window(unread([15, 18]));
    state.take(Read::of(sessions(members), NOW));
    let shown = lines(&state);
    assert_eq!(shown[..4], ["Done 20", "Chat 15", "Chat 18", "Chat 01"]);
    assert_eq!(shown.len(), 1 + DONE_SHOWN + 1);
    assert_eq!(shown.last().unwrap(), "10 older");
    let before = shown.len();
    state.update(Action::ToggleOlder);
    let open = lines(&state);
    assert_eq!(open.len(), 1 + 20 + 1);
    // The line that opened them has not moved.
    assert_eq!(open[before - 1], "10 older");

    // Unread rows never fold.
    let mut state = listing(
        (1..=20_u128)
            .map(|id| chat(id, &format!("Chat {id:02}"), ActivityState::Idle, id as u64))
            .collect(),
    );
    state.set_window(unread(1..=15));
    assert_eq!(lines(&state).last().unwrap(), "5 older");

    // A single row isn't folded behind a line of the same height.
    let state = listing(
        (0..=DONE_SHOWN as u128)
            .map(|id| chat(id, &format!("Chat {id:02}"), ActivityState::Idle, id as u64))
            .collect(),
    );
    assert_eq!(state.items.len(), 1 + DONE_SHOWN + 1);
    assert!(!matches!(state.items.last(), Some(Item::Older { .. })));
}

#[test]
fn a_row_has_its_pane_s_name_and_reads_unread_until_it_is_read() {
    let mut state = listing(vec![chat(1, "Provider title", ActivityState::Idle, 1)]);
    let named = |unread| {
        window([(
            1,
            Pane {
                name: Some("Given name".into()),
                unread,
                ..Pane::default()
            },
        )])
    };
    state.set_window(named(true));
    assert!(row(&state, "Given name").unread);
    state.set_window(named(false));
    assert!(!row(&state, "Given name").unread);
}

#[test]
fn a_search_lists_what_it_finds_and_opens_an_agent_for_its_helpers() {
    let mut other = chat(3, "Offline mode", ActivityState::Idle, 1);
    other.session.project_name = Some("journal".into());
    let mut state = listing(vec![
        chat(1, "Lead", ActivityState::Working, 5),
        helper_of(1, chat(2, "Survey", ActivityState::Idle, 1)),
        helper_of(1, chat(4, "Draft", ActivityState::Idle, 1)),
        other,
    ]);
    // Typing with no field focused opens the field and searches.
    let Some(Effect::Focus(field)) = state.update(Action::Type("S".into())) else {
        panic!("typing focuses the search field");
    };
    assert_eq!(field, widget::Id::new(FILTER_ID));
    state.update(Action::Type("urv".into()));
    assert_eq!(state.filter.query(), "Surv");
    assert_eq!(lines(&state), ["Working 1", "Lead", "> Survey"]);

    state.update(Action::Filter(SearchEvent::Input("journal".into())));
    assert_eq!(lines(&state), ["Done 1", "Offline mode"]);
    // Enter in the field opens the first result.
    let enter = || Action::Filter(SearchEvent::Submit);
    assert_eq!(
        state.update(enter()),
        Some(Effect::FocusSession(session(3)))
    );
    // That is the helper it found, not the agent listed for it, which has
    // nothing more to open meanwhile.
    state.update(Action::Filter(SearchEvent::Input("surv".into())));
    assert_eq!(lines(&state), ["Working 1", "Lead", "> Survey"]);
    assert_eq!(
        state.update(enter()),
        Some(Effect::FocusSession(session(2)))
    );

    // The arrows start from the top of what a new search finds, not from the
    // row they were on.
    state.update(Action::Filter(SearchEvent::Input("s".into())));
    assert_eq!(
        state.update(step(1)),
        Some(Effect::Focus(row_id(Spot::Agent(session(1)))))
    );

    state.update(Action::Filter(SearchEvent::Input("nothing".into())));
    assert!(state.items.is_empty());
    assert!(
        draw(&state, 1200.0)
            .iter()
            .any(|text| text == "No agents match")
    );
    state.update(Action::Filter(SearchEvent::Close));
    assert_eq!(lines(&state).len(), 4);
}

#[test]
fn the_keyboard_walks_rows_and_keeps_its_agent_when_the_list_moves() {
    let first = || chat(1, "First", ActivityState::Idle, 1);
    let second = || chat(2, "Second", ActivityState::Idle, 2);
    let mut state = listing(vec![first(), second()]);
    // Nothing is chosen until a key chooses it.
    assert_eq!(state.update(Action::OpenCurrent), None);
    let reveals = |id| Some(Effect::Focus(row_id(Spot::Agent(session(id)))));
    assert_eq!(state.update(step(1)), reveals(1));
    assert_eq!(state.update(step(1)), reveals(2));
    assert_eq!(state.update(step(1)), reveals(2));

    // It moves to another group, and Enter still opens it.
    let mut asking = second();
    asking.session.state = ActivityState::Question;
    state.take(Read::of(sessions(vec![first(), asking]), NOW + 3_000));
    assert_eq!(lines(&state)[1], "Second");
    assert_eq!(
        state.update(Action::OpenCurrent),
        Some(Effect::FocusSession(session(2)))
    );
    assert_eq!(state.update(step(1)), reveals(1));

    // Closed elsewhere, it is no longer there to open.
    state.take(Read::of(sessions(vec![second()]), NOW + 6_000));
    assert_eq!(state.update(Action::OpenCurrent), None);
    assert_eq!(state.update(step(-1)), reveals(2));

    // From a row that has gone, the arrows go to the ones around it.
    let all = |ids: &[u128]| {
        sessions(
            ids.iter()
                .map(|id| chat(*id, &format!("Chat {id}"), ActivityState::Idle, *id as u64))
                .collect(),
        )
    };
    for (by, next) in [(1, 4), (-1, 2)] {
        let mut state = State::default();
        state.take(Read::of(all(&[1, 2, 3, 4]), NOW));
        state.update(Action::FocusSession(session(3)));
        state.take(Read::of(all(&[1, 2, 4]), NOW + 3_000));
        // Another read changes nothing of that.
        state.take(Read::of(all(&[1, 2, 4, 5]), NOW + 6_000));
        assert_eq!(state.update(step(by)), reveals(next));
    }
}

#[test]
fn the_arrows_start_from_the_row_that_has_focus() {
    use iced::keyboard::key::Named;
    let mut state = listing(vec![
        chat(1, "First", ActivityState::Idle, 1),
        chat(2, "Second", ActivityState::Idle, 2),
        chat(3, "Third", ActivityState::Idle, 3),
        helper_of(3, chat(4, "Survey", ActivityState::Idle, 4)),
    ]);
    let spot = |id| Spot::Agent(session(id));
    state.update(step(1));
    assert_eq!(state.cursor, Some(spot(1)));
    // Tab moved focus on, which the view isn't told.
    let mut on_third = |key| {
        let actions = press(&state, spot(3), key);
        assert_eq!(actions.len(), 1, "{actions:?}");
        actions.into_iter().find_map(|action| state.update(action))
    };
    assert_eq!(on_third(Named::ArrowRight), None);
    assert_eq!(
        on_third(Named::ArrowUp),
        Some(Effect::Focus(row_id(spot(2))))
    );
    assert_eq!(
        on_third(Named::ArrowDown),
        Some(Effect::Focus(row_id(spot(4))))
    );
    assert_eq!(lines(&state)[3..], ["Third +1", "> Survey"]);
}

#[test]
fn a_limit_is_told_in_words_that_stay_true_after_it_resets() {
    let resets_at = i64::try_from(NOW / 1_000).unwrap() + 3_600;
    let stopped = |resets_at: Option<i64>, reset: Option<&str>| {
        let mut member = chat(1, "Export taxes", ActivityState::Idle, 20);
        member.failure = Some(match reset {
            Some(reset) => format!("Claude weekly limit reached · resets {reset}"),
            None => "Claude weekly limit reached".to_owned(),
        });
        member.limit = Some(UsageLimit {
            summary: "Claude weekly limit reached".into(),
            reset: reset.map(Into::into),
            resets_at,
        });
        member
    };
    let says = |member: Member, now| {
        let mut state = State::default();
        state.take(Read::of(sessions(vec![member]), now));
        let row = row(&state, "Export taxes");
        assert_eq!(row.group, list::Group::NotFinished);
        row.text.clone().unwrap()
    };
    // A reset the daemon can date is lifted once it passes.
    let dated = says(stopped(Some(resets_at), Some("6pm")), NOW);
    assert!(dated.starts_with("Out of usage until "), "{dated}");
    let lifted = "Claude weekly limit reached, since lifted";
    assert_eq!(
        says(stopped(Some(resets_at), Some("6pm")), NOW + 3_600_000),
        lifted
    );
    let mut dropped = stopped(None, Some("6pm"));
    dropped.limit = None;
    assert_eq!(says(dropped, NOW), lifted);
    // One it can't date is only what the provider said at the time.
    assert_eq!(
        says(stopped(None, Some("6pm")), NOW),
        "Ran out of usage. Claude Code said it resets 6pm."
    );
    assert_eq!(says(stopped(None, None), NOW), "Out of usage");
    // Helpers still at work make its chat look busy, not able to go on.
    for state in [ActivityState::Working, ActivityState::Background] {
        let mut busy = stopped(None, None);
        busy.session.state = state;
        assert_eq!(says(busy, NOW), "Out of usage");
    }
}

/// The listing says a chat failed until its next turn, so what the person
/// marked as done is known from the window. A limit is nothing to mark: it
/// shows until it resets.
#[test]
fn a_chat_marked_as_done_is_done_until_it_goes_wrong_again() {
    let mut failed = chat(1, "Export taxes", ActivityState::Idle, 20);
    failed.failure = Some("The provider refused the request".into());
    let mut limited = chat(2, "Rank results", ActivityState::Idle, 30);
    limited.limit = Some(UsageLimit {
        summary: "Claude weekly limit reached".into(),
        reset: None,
        resets_at: None,
    });
    let mut state = listing(vec![failed, limited]);
    let groups = |state: &State| ["Export taxes", "Rank results"].map(|t| row(state, t).group);
    assert_eq!(groups(&state), [Group::NotFinished; 2]);
    state.set_window(Window {
        settled: [session(1), session(2)].into(),
        ..Window::default()
    });
    assert_eq!(groups(&state), [Group::Done, Group::NotFinished]);
    assert_eq!(row(&state, "Export taxes").mark, None);
    state.set_window(Window::default());
    assert_eq!(groups(&state), [Group::NotFinished; 2]);
}

#[test]
fn right_and_left_show_and_hide_what_folds_into_a_row() {
    let mut state = listing(vec![
        chat(1, "Lead", ActivityState::Idle, 1),
        helper_of(1, chat(2, "Survey", ActivityState::Idle, 2)),
        chat(3, "Alone", ActivityState::Idle, 3),
    ]);
    // Nothing is chosen yet.
    assert_eq!(state.update(show_helpers(true)), None);
    assert_eq!(lines(&state), ["Done 2", "Lead +1", "Alone"]);
    state.update(step(1));
    state.update(show_helpers(true));
    assert_eq!(lines(&state), ["Done 2", "Lead +1", "> Survey", "Alone"]);
    // Left on a helper goes to its agent, and on that hides them.
    state.update(step(1));
    assert_eq!(
        state.update(show_helpers(false)),
        Some(Effect::Focus(row_id(Spot::Agent(session(1)))))
    );
    state.update(show_helpers(false));
    assert_eq!(lines(&state), ["Done 2", "Lead +1", "Alone"]);
    // One with no helpers has nothing to remember.
    state.update(step(1));
    state.update(show_helpers(true));
    assert!(state.helpers_open.is_empty());
}

#[test]
fn a_narrow_pane_gives_up_the_project_then_the_text() {
    let mut asking = asks(
        chat(1, "Rank results", ActivityState::Question, 4),
        "Should recency win?",
    );
    asking.session.project_name = Some("atlas".into());
    let state = listing(vec![asking]);
    let has = |width, text: &str| draw(&state, width).iter().any(|drawn| drawn == text);
    for width in [1200.0, 700.0, 400.0] {
        assert!(has(width, "Rank results"), "{width}");
        assert!(has(width, "4m"), "{width}");
    }
    assert!(has(1200.0, "atlas") && has(1200.0, "Should recency win?"));
    assert!(!has(700.0, "atlas") && has(700.0, "Should recency win?"));
    assert!(!has(400.0, "atlas") && !has(400.0, "Should recency win?"));
}

#[test]
fn a_helper_that_asks_gives_up_whose_it_is_before_what_it_asks() {
    let state = listing(vec![
        chat(1, "Lead", ActivityState::Working, 5),
        helper_of(
            1,
            asks(
                chat(2, "Migrate", ActivityState::Question, 2),
                "Keep the old table?",
            ),
        ),
    ]);
    let has = |width, text: &str| draw(&state, width).iter().any(|drawn| drawn == text);
    for width in [1200.0, 700.0, 630.0, 400.0] {
        assert!(has(width, "Migrate"), "{width}");
    }
    assert!(has(700.0, "helper of Lead") && has(700.0, "Keep the old table?"));
    // The narrowest window leaves the view about 630 beside the sidebar.
    assert!(!has(630.0, "helper of Lead") && has(630.0, "Keep the old table?"));
    assert!(!has(400.0, "helper of Lead") && !has(400.0, "Keep the old table?"));
}

/// How far the list is scrolled in `ui`, once it has settled.
fn scrolled(
    ui: &mut iced::runtime::UserInterface<'_, Action, cosmic::Theme, cosmic::Renderer>,
    renderer: &mut cosmic::Renderer,
) -> f32 {
    use cosmic::iced::advanced::{clipboard, widget::operation};
    struct Offset(f32);
    impl iced::advanced::widget::Operation for Offset {
        fn traverse(
            &mut self,
            operate: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation<()>),
        ) {
            operate(self);
        }
        fn scrollable(
            &mut self,
            id: Option<&widget::Id>,
            _bounds: iced::Rectangle,
            _content_bounds: iced::Rectangle,
            translation: iced::Vector,
            _state: &mut dyn operation::Scrollable,
        ) {
            if id == Some(&widget::Id::new(LIST_ID)) {
                self.0 = translation.y;
            }
        }
    }
    let redraw = iced::Event::Window(iced::window::Event::RedrawRequested(
        iced::time::Instant::now(),
    ));
    for _ in 0..3 {
        let _ = ui.update(
            std::slice::from_ref(&redraw),
            iced::mouse::Cursor::Unavailable,
            renderer,
            &mut clipboard::Null,
            &mut Vec::new(),
        );
    }
    let mut offset = Offset(f32::NAN);
    ui.operate(renderer, &mut offset);
    offset.0
}

#[test]
fn a_changed_search_and_a_cleared_one_show_the_list_from_its_top() {
    use cosmic::iced::{
        advanced::widget::operation,
        runtime::{UserInterface, user_interface::Cache},
    };
    let mut state = listing(
        (0..200)
            .map(|id| {
                chat(
                    id,
                    &format!("Chat {id:03}"),
                    ActivityState::Question,
                    id as u64,
                )
            })
            .collect(),
    );
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let health = crate::daemon_health::State::Responsive;
    let size = iced::Size::new(1200.0, 700.0);
    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut cache = Cache::new();
    // Every search finds every agent, so the row at the top of the view
    // before it is still listed.
    for (event, query) in [
        (SearchEvent::Input("c".into()), "c"),
        (SearchEvent::Input("ch".into()), "ch"),
        (SearchEvent::Close, ""),
    ] {
        let mut ui = UserInterface::build(
            state.view(false, &shortcuts, &health),
            size,
            cache,
            &mut renderer,
        );
        scrolled(&mut ui, &mut renderer);
        ui.operate(
            &renderer,
            &mut operation::scrollable::scroll_to(
                widget::Id::new(LIST_ID),
                operation::scrollable::AbsoluteOffset {
                    x: None,
                    y: Some(2_000.0),
                },
            ),
        );
        assert_eq!(scrolled(&mut ui, &mut renderer), 2_000.0);
        cache = ui.into_cache();

        state.update(Action::Filter(event));
        assert_eq!(state.filter.query(), query);
        let mut ui = UserInterface::build(
            state.view(false, &shortcuts, &health),
            size,
            cache,
            &mut renderer,
        );
        assert_eq!(scrolled(&mut ui, &mut renderer), 0.0, "{query:?}");
        cache = ui.into_cache();
    }
}

/// What the daemon says each of `chats` was asked, last said, and when it set
/// to work and finished.
fn words(all: bool, change: u64, chats: &[(u128, &str, &str, u64, Option<u64>)]) -> latest::Reply {
    latest::Reply {
        mark: Mark {
            daemon: uuid::Uuid::from_u128(1),
            change,
        },
        all,
        chats: chats
            .iter()
            .map(|(id, asked, said, started, finished)| latest::Chat {
                session: session(*id),
                latest: Latest {
                    asked: (*asked).to_owned(),
                    said: (*said).to_owned(),
                    started_at: Some(*started),
                    finished_at: *finished,
                },
            })
            .collect(),
    }
}

#[test]
fn a_row_says_what_a_working_agent_is_doing_and_how_a_finished_one_answers() {
    let members = vec![
        chat(1, "Renew certificates", ActivityState::Working, 0),
        chat(2, "Offline mode", ActivityState::Idle, 8),
        chat(3, "Lead", ActivityState::Idle, 5),
        helper_of(3, chat(4, "Survey", ActivityState::Working, 0)),
    ];
    let mut state = State::default();
    let read = |latest| Read {
        sessions: sessions(members.clone()),
        latest,
        now_ms: NOW,
    };
    state.take(read(Some(words(
        true,
        3,
        &[
            (1, "Renew them before Friday", "", NOW - 60_000, None),
            (2, "Make it work offline", "Offline mode is in.", 1, Some(2)),
            (3, "Survey the parsers", "I asked a helper.", 3, Some(4)),
        ],
    ))));
    let said = |state: &State, title| {
        let row = row(state, title);
        (row.text.clone(), row.at)
    };
    // It has said nothing yet, so its row has what it was asked.
    assert_eq!(
        said(&state, "Renew certificates"),
        (Some("Renew them before Friday".into()), Some(NOW - 60_000))
    );
    assert_eq!(
        said(&state, "Offline mode"),
        (Some("Offline mode is in.".into()), Some(2))
    );
    // While its helper works, so does it, as it last said.
    assert_eq!(
        said(&state, "Lead"),
        (Some("I asked a helper.".into()), Some(3))
    );

    // Only what changed comes with the next read, and nothing is worked out
    // again when nothing did.
    let builds = state.builds;
    assert_eq!(state.mark().unwrap().change, 3);
    state.take(read(Some(words(false, 3, &[]))));
    assert_eq!(state.builds, builds);
    state.take(read(Some(words(
        false,
        4,
        &[(1, "Renew them today", "Reading the renewal job.", NOW, None)],
    ))));
    assert_eq!(
        said(&state, "Renew certificates").0.as_deref(),
        Some("Reading the renewal job.")
    );
    assert_eq!(
        said(&state, "Offline mode").0.as_deref(),
        Some("Offline mode is in.")
    );
    // A daemon that keeps none, as one from before it did.
    state.take(read(None));
    assert_eq!(said(&state, "Offline mode").0, None);
    assert_eq!(state.mark(), None);
}

#[test]
fn a_chat_that_was_cut_off_is_not_finished_even_when_it_is_no_longer_listed() {
    let stopped = |unfinished| Pane {
        stopped: Some(crate::chat::unfinished::Fact {
            kind: crate::chat::unfinished::CUT_OFF.into(),
            words: "cut off".into(),
            unfinished,
            at_ms: Some(NOW - 60_000),
            detail: Some("1 command was still running: Build".into()),
            pull_request: None,
        }),
        chat: Some(Chat {
            provider: Provider::Claude,
            title: "Export taxes".into(),
            project: Some("acme".into()),
        }),
        ..Pane::default()
    };
    let mut state = listing(vec![chat(1, "Prorate", ActivityState::Idle, 5)]);
    state.set_window(window([
        (1, stopped(true)),
        (2, stopped(true)),
        // A draft pull request is no work cut short, nor is a chat that has
        // only ended. One nobody has asked anything isn't an agent yet.
        (
            3,
            Pane {
                name: Some("Audit".into()),
                ..stopped(false)
            },
        ),
        (4, Pane::default()),
    ]));
    assert_eq!(
        lines(&state),
        [
            "Not finished 2",
            "Export taxes",
            "Prorate",
            "Done 1",
            "Audit"
        ]
    );
    for title in ["Export taxes", "Prorate"] {
        assert_eq!(
            row(&state, title).text.as_deref(),
            Some("Cut off. 1 command was still running: Build")
        );
    }
    // Back at work, it is that.
    state.take(Read::of(
        sessions(vec![chat(1, "Prorate", ActivityState::Working, 0)]),
        NOW,
    ));
    assert_eq!(row(&state, "Prorate").group, list::Group::Working);
}

/// The states the sidebar and the daemon tell apart, each with the sidebar's
/// mark and the words every view uses.
#[test]
fn an_agent_with_something_in_the_background_says_what_and_whether_it_waits_for_it() {
    use crate::{
        agent::background::{Background, Task, Tasks},
        sidebar::AttentionState,
    };
    let running = |id, title: &str, state| {
        let mut member = chat(id, title, state, 1);
        member.background = Some(Background {
            tasks: Tasks::new([Task::new(None, "cargo build", true)]),
            ..Background::default()
        });
        member
    };
    let mut loops = chat(3, "Loops", ActivityState::Scheduled, 1);
    loops.background = Some(Background::default());
    let state = listing(vec![
        running(1, "Waits", ActivityState::Background),
        running(2, "Left it on", ActivityState::LeftRunning),
        loops,
        chat(4, "Asked for it", ActivityState::Idle, 2),
        helper_of(4, running(5, "Helps", ActivityState::Background)),
    ]);
    let waits = row(&state, "Waits");
    assert_eq!(waits.group, Group::Working);
    assert_eq!(waits.mark, Some(AttentionState::Background));
    assert_eq!(
        waits.text.as_deref(),
        Some("Waiting for a background command: cargo build")
    );
    // One that finished is done, whatever it left on; its line is kept for
    // its answer.
    let left = row(&state, "Left it on");
    assert_eq!(left.group, Group::Done);
    assert_eq!(left.mark, Some(AttentionState::Background));
    assert_eq!(left.text, None);
    assert_eq!(
        left.goes_on.as_deref(),
        Some("A background command is still running: cargo build")
    );
    assert_eq!(
        left.goes_on_brief.as_deref(),
        Some("Still running: cargo build")
    );
    let shows = |width, text: &str| draw(&state, width).iter().any(|drawn| drawn == text);
    assert!(shows(700.0, "Still running: cargo build"));
    assert!(shows(700.0, "Runs again by itself"));
    assert!(!shows(400.0, "Still running: cargo build"));
    let loops = row(&state, "Loops");
    assert_eq!((loops.group, loops.mark), (Group::Done, None));
    assert_eq!(loops.goes_on.as_deref(), Some("Runs again by itself"));
    // What its helper waits for comes back to it.
    let asked = row(&state, "Asked for it");
    assert_eq!(asked.group, Group::Working);
    assert_eq!(asked.mark, Some(AttentionState::Working));
}

#[test]
fn a_finished_agent_says_which_pull_request_its_work_is_in() {
    use crate::ui_controls::WorktreePullRequestState::{Draft, Merged};
    let at = |checkout: &str, mut member: Member| {
        member.session.worktree = Some(checkout.into());
        member
    };
    let mut state = listing(vec![
        at("/src/fix", chat(1, "Fix", ActivityState::Idle, 1)),
        at("/src/fix", chat(2, "Review", ActivityState::Working, 1)),
        chat(3, "Steer", ActivityState::Idle, 2),
        chat(4, "Discuss", ActivityState::Idle, 3),
    ]);
    state.set_window(window([(
        3,
        Pane {
            pull_request: Some(PullRequest {
                number: 7,
                state: Some(Merged),
            }),
            ..Pane::default()
        },
    )]));
    let draft = || {
        HashMap::from([(
            "/src/fix".into(),
            PullRequest {
                number: 42,
                state: Some(Draft),
            },
        )])
    };
    state.set_pull_requests(1, draft);
    let says = |state: &State, title: &str| row(state, title).pull_request.clone();
    assert_eq!(says(&state, "Fix").as_deref(), Some("#42 draft"));
    // One at work is said by what it is doing.
    assert_eq!(says(&state, "Review"), None);
    assert_eq!(says(&state, "Steer").as_deref(), Some("#7 merged"));
    assert_eq!(says(&state, "Discuss"), None);
    assert!(draw(&state, 1200.0).iter().any(|text| text == "#42 draft"));

    // They are read again only once the projects changed.
    let builds = state.builds;
    state.set_pull_requests(1, || unreachable!("the projects are the same"));
    state.set_pull_requests(2, draft);
    assert_eq!(state.builds, builds, "it said the same");
    state.set_pull_requests(3, HashMap::new);
    assert_eq!(says(&state, "Fix"), None);
}

#[test]
fn hundreds_of_agents_are_worked_out_once_and_only_those_in_view_are_built() {
    let members: Vec<_> = (0..600_u128)
        .map(|id| {
            let state = if id % 3 == 0 {
                ActivityState::Question
            } else {
                ActivityState::Working
            };
            chat(id, &format!("Chat {id:03}"), state, id as u64)
        })
        .collect();
    let mut state = listing(members.clone());
    assert_eq!(state.builds, 1);
    let drawn = draw(&state, 1200.0)
        .iter()
        .filter(|text| text.starts_with("Chat "))
        .count();
    assert!((10..100).contains(&drawn), "{drawn} rows built");
    let _ = draw(&state, 500.0);
    state.update(step(1));
    state.update(Action::Filter(SearchEvent::Input("Chat 1".into())));
    assert_eq!(state.builds, 1, "drawing and searching reuse the agents");
    // Nor does a read that found nothing new.
    state.take(Read::of(sessions(members), NOW + 3_000));
    assert_eq!(state.builds, 1);
}

fn loaded(ticket: Ticket) -> Action {
    Action::Loaded {
        ticket,
        result: Ok(Box::new(Read::of(sessions(Vec::new()), 5_000))),
    }
}

#[test]
fn overlapping_reads_are_one_and_try_again_waits_for_it() {
    let mut state = State::default();
    let first = state
        .begin_fetch()
        .expect("the view coming on screen reads");
    assert_eq!(state.update(Action::Refresh), None);
    assert_eq!(state.update(Action::Due), None);
    state.update(loaded(first));
    assert!(state.directory.is_some());
    // A second answer to the same read changes nothing.
    state.update(Action::Loaded {
        ticket: first,
        result: Err("late".into()),
    });
    assert_eq!(state.read.0.error(), None);
}

#[test]
fn a_failed_read_keeps_the_directory_and_backs_off() {
    let mut state = State::default();
    let first = state.begin_fetch().unwrap();
    state.update(loaded(first));
    let Some(Effect::Fetch(second)) = state.update(Action::Refresh) else {
        panic!("Try again reads");
    };
    state.update(Action::Loaded {
        ticket: second,
        result: Err("The daemon isn't running".into()),
    });
    assert!(state.directory.is_some(), "the last good directory stays");
    assert_eq!(state.read.0.stale(), Some("The daemon isn't running"));
    // Not read again at the 3 s cadence while it fails, but a daemon
    // that answers again is read at once.
    assert_eq!(state.update(Action::Due), None);
    state.owe();
    let Some(Effect::Fetch(third)) = state.update(Action::Due) else {
        panic!("an owed read is due at once");
    };
    state.update(loaded(third));
    assert_eq!(state.read.0.stale(), None);
}

#[test]
fn an_answer_from_before_a_reset_is_dropped() {
    let mut state = State::default();
    let first = state.begin_fetch().unwrap();
    state.reset();
    state.update(loaded(first));
    assert!(state.directory.is_none());
}

#[test]
fn a_row_says_in_its_tooltip_what_it_has_no_room_to_show() {
    let mut asking = helper_of(
        2,
        asks(
            chat(1, "Certificates", ActivityState::Question, 1),
            "Renew staging too?",
        ),
    );
    asking.session.project_name = Some("acme".into());
    let mut quiet = chat(2, "Renew the certificates", ActivityState::Idle, 1);
    quiet.session.project_name = Some("acme".into());
    let state = listing(vec![asking, quiet]);
    let hidden = |width, title| {
        rows::Room::of(width)
            .hidden(row(&state, title))
            .describe(None)
    };
    assert_eq!(hidden(1_300.0, "Certificates"), "");
    // Its parent's name is cut short, and then neither fits.
    assert_eq!(
        hidden(800.0, "Certificates"),
        "Helper of Renew the certificates"
    );
    assert_eq!(
        hidden(640.0, "Certificates"),
        "Helper of Renew the certificates · acme"
    );
    // Without a text there is room for the project.
    assert_eq!(hidden(640.0, "Renew the certificates"), "");
}
