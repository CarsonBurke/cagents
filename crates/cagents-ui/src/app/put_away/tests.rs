use super::*;
use crate::app::chat_ui::tests::{live_chat, working_chat};
use crate::app::tests::context_inspector_test_app;
use workspace_widget::GlobalShortcut as Command;

/// A window showing a project's channel "Tokens", which holds `cards`, beside
/// an empty-handed channel "Orders" holding `beside`.
fn in_channels(app: &mut Cagents, cards: &[CardId], beside: &[CardId]) -> [ChannelId; 2] {
    let project = ProjectId::new();
    let ids = [ChannelId::new(), ChannelId::new()];
    let durable = Arc::make_mut(&mut app.durable);
    durable.channels = [("Tokens", cards), ("Orders", beside)]
        .into_iter()
        .zip(ids)
        .enumerate()
        .map(|(ordinal, ((title, cards), id))| ProjectChannel {
            title_source: Default::default(),
            id,
            project_id: project,
            title: title.into(),
            ordinal: u32::try_from(ordinal).unwrap(),
            shared: true,
            cards: cards.to_vec(),
            focused: cards.first().copied(),
            checkout: None,
        })
        .collect();
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "project".into(),
        "/repo".into(),
        vec![crate::sidebar::SidebarWorktree::from_durable(
            crate::model::WorktreeId::new(),
            "/repo".into(),
            Some("main".into()),
        )],
        Vec::new(),
    ));
    app.refresh_sidebar_channels();
    drop(app.navigate_to_channel(ids[0]));
    assert_eq!(app.durable.active_channel, Some(ids[0]));
    ids
}

fn is_open(app: &Cagents, card: CardId) -> bool {
    app.card_state(card)
        .is_some_and(|state| state.existence.is_open())
}

fn has_tab(app: &Cagents, card: CardId) -> bool {
    app.workspace.shown().any(|shown| shown == card)
}

fn press(app: &mut Cagents, command: Command) {
    drop(app.update(Message::RunCommand(command)));
}

/// Closing the tab of a chat at work leaves the chat, says so, and undo puts
/// the same live tab back.
#[test]
fn closing_a_working_chats_tab_leaves_the_chat_and_undo_brings_it_back() {
    let mut app = context_inspector_test_app(false);
    let working = working_chat(&mut app, "working");
    let done = live_chat(&mut app, Some("done"));
    in_channels(&mut app, &[working, done], &[]);

    drop(app.update(Message::CloseCard(working)));
    assert!(is_open(&app, working));
    assert!(!has_tab(&app, working));
    assert!(
        app.dialogs.chat_close_confirm.is_none(),
        "nothing stops, so nothing is asked"
    );
    assert!(app.notices.has(NoticeKey::PutAway));
    assert_eq!(app.put_away_actions().len(), 2);
    assert_eq!(app.put_away_here().collect::<Vec<_>>(), [working]);
    // The channel's row goes to the tab that is left, so the notice names the
    // button.
    assert!(app.way_back(working).contains("1 more chat"));
    // Built again, as on returning to the channel, the strip keeps it hidden.
    app.rehide_closing_panes();
    assert!(!has_tab(&app, working));

    press(&mut app, Command::ReopenPane);
    assert!(has_tab(&app, working));
    assert_eq!(app.workspace.focused(), Some(working));
    assert!(!app.notices.has(NoticeKey::PutAway), "the tab is back");
}

/// A notice about a chat without a tab, in another channel, leads to it and
/// puts its tab back.
#[test]
fn a_notice_leads_to_a_chat_whose_tab_was_closed() {
    let mut app = context_inspector_test_app(false);
    let working = working_chat(&mut app, "working");
    let done = live_chat(&mut app, Some("done"));
    let [tokens, orders] = in_channels(&mut app, &[working], &[done]);
    drop(app.update(Message::CloseCard(working)));
    drop(app.navigate_to_channel(orders));
    assert!(!has_tab(&app, working));

    let action = app
        .open_pane_action(&NoticeKey::ChatAttach(working), "open".into())
        .expect("the chat is still open");
    assert_eq!(action.label, "Open chat");
    drop(app.update(action.message));
    assert_eq!(app.durable.active_channel, Some(tokens));
    assert!(has_tab(&app, working));
    assert_eq!(app.workspace.focused(), Some(working));
}

/// A finished chat that left a command running is not said to be working,
/// even before the sidebar has heard of it.
#[test]
fn a_chat_that_left_a_command_running_is_not_said_to_work() {
    use crate::agent::background::{Task, Tasks};
    let mut app = context_inspector_test_app(false);
    let card = live_chat(&mut app, Some("done"));
    in_channels(&mut app, &[card], &[]);
    let Some(CardRuntime::Chat(runtime)) = app.cards.get(&card) else {
        panic!("the card holds a chat");
    };
    let handle = runtime.handle().unwrap().clone();
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.ready = true;
    snapshot.left_running = Tasks::new([Task::new(None, "npm run dev", true)]);
    handle.publish_snapshot_for_test(snapshot);
    app.sidebar_state.clear_agent_activity(card);

    assert_eq!(app.keeps_going(card), Some(Keeps::LeftRunning));
}

/// A chat whose messages still wait to be sent keeps them when its tab
/// closes. Ending it asks nothing for them, as reopening it brings them back.
#[test]
fn a_chat_with_messages_waiting_keeps_going_without_its_tab() {
    let mut app = context_inspector_test_app(false);
    let card = live_chat(&mut app, Some("waiting"));
    in_channels(&mut app, &[card], &[]);
    let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) else {
        panic!("the card holds a chat");
    };
    runtime.hold_followup("next task".into());
    app.sidebar_state.clear_agent_activity(card);

    assert_eq!(app.keeps_going(card), Some(Keeps::Queued));
    drop(app.update(Message::EndCard(card)));
    assert!(app.dialogs.chat_close_confirm.is_none());
    assert!(!is_open(&app, card));
    assert_eq!(app.durable.kept_chat_drafts[&card].text, "next task");
}

/// A chat that is done and seen closes as it always did.
#[test]
fn closing_a_finished_chat_ends_it() {
    let mut app = context_inspector_test_app(false);
    let done = live_chat(&mut app, Some("done"));
    let other = live_chat(&mut app, Some("other"));
    in_channels(&mut app, &[done, other], &[]);
    drop(app.focus_workspace_card(done));

    drop(app.update(Message::CloseCard(done)));
    assert!(!is_open(&app, done));
    assert!(!app.notices.has(NoticeKey::PutAway));
}

/// End chat asks before it stops a chat at work.
#[test]
fn ending_a_working_chat_asks_first() {
    let mut app = context_inspector_test_app(false);
    let working = working_chat(&mut app, "working");
    in_channels(&mut app, &[working], &[]);
    press(&mut app, Command::EndChat);
    assert!(app.dialogs.chat_close_confirm.is_some());
    drop(app.update(Message::ConfirmChatClose));
    assert!(!is_open(&app, working));
}

/// The channel's last tab leaves for the nearest channel that shows one. From
/// there the notice still stops the chat, and its row still opens it.
#[test]
fn the_last_tab_lands_on_the_next_channel_and_stays_in_reach() {
    let mut app = context_inspector_test_app(false);
    let working = working_chat(&mut app, "working");
    let beside = live_chat(&mut app, Some("beside"));
    let [tokens, orders] = in_channels(&mut app, &[working], &[beside]);

    drop(app.update(Message::CloseCard(working)));
    assert_eq!(app.durable.active_channel, Some(orders));
    assert!(app.notices.has(NoticeKey::PutAway));
    assert!(app.way_back(working).contains("row in the sidebar"));

    drop(app.update(Message::ChannelUi(channel_ui::Action::Open(tokens))));
    assert_eq!(app.durable.active_channel, Some(tokens));
    assert!(has_tab(&app, working), "the row is the way back");

    drop(app.update(Message::CloseCard(working)));
    assert_eq!(app.durable.active_channel, Some(orders));
    press(&mut app, Command::ReopenPane);
    assert_eq!(app.durable.active_channel, Some(tokens));
    assert!(has_tab(&app, working), "undo works from where it landed");

    drop(app.update(Message::CloseCard(working)));
    drop(app.update(Message::PutAway(Action::Stop(working))));
    assert!(!is_open(&app, working), "stopped from another channel");
    assert_eq!(app.durable.active_channel, Some(orders));
    assert!(!app.notices.has(NoticeKey::PutAway));
    assert!(
        app.recently_closed
            .iter()
            .any(|(card, _)| card.id == working),
        "it can be reopened"
    );
}

/// Closing several tabs gives one notice.
#[test]
fn closing_other_panes_says_once_how_many_carry_on() {
    let mut app = context_inspector_test_app(false);
    let kept = live_chat(&mut app, Some("kept"));
    let working = working_chat(&mut app, "working");
    let done = live_chat(&mut app, Some("done"));
    in_channels(&mut app, &[kept, working, done], &[]);
    // Seen, so nothing keeps it.
    app.read_card_update(done);
    drop(app.focus_workspace_card(kept));

    drop(app.update(Message::ChromeUi(chrome_ui::Action::CloseOthers(kept))));
    assert!(is_open(&app, working) && !has_tab(&app, working));
    assert!(!app.put_away.holds(done));
    assert_eq!(
        app.workspace.pending_close().map(|close| close.unmounting),
        Some(done),
        "the finished one is closing"
    );
    assert!(app.notices.has(NoticeKey::PutAway));
    assert!(app.put_away_actions().is_empty(), "it names no one chat");
}

/// Another window moving a pane out of this strip and back brings no tab that
/// was closed here.
#[test]
fn a_pane_another_window_puts_back_stays_without_a_tab() {
    use crate::workspace_model::views::Pane;
    let mut app = context_inspector_test_app(false);
    let working = working_chat(&mut app, "working");
    let other = live_chat(&mut app, Some("other"));
    in_channels(&mut app, &[working, other], &[]);
    drop(app.update(Message::CloseCard(working)));
    let [first, second] =
        [working, other].map(|card| Pane::from_card(app.card_state(card).unwrap(), None).unwrap());

    let none = HashSet::new();
    app.project_shared_strip(std::slice::from_ref(&second), &[other], &none, None);
    assert!(!app.workspace.order().any(|card| card == working));
    app.project_shared_strip(&[first, second], &[working, other], &none, None);
    assert!(app.workspace.order().any(|card| card == working));
    assert!(!has_tab(&app, working));
    assert_eq!(app.workspace.focused(), Some(other));
    assert_eq!(app.put_away_here().collect::<Vec<_>>(), [working]);
}

/// Which chats have no tab is saved with the window.
#[test]
fn a_window_remembers_which_chats_have_no_tab() {
    let mut app = context_inspector_test_app(false);
    let working = working_chat(&mut app, "working");
    let other = live_chat(&mut app, Some("other"));
    in_channels(&mut app, &[working, other], &[]);
    drop(app.update(Message::CloseCard(working)));
    let saved = serde_json::to_string(&app.capture_window_view()).unwrap();
    let view: WindowView = serde_json::from_str(&saved).unwrap();
    assert_eq!(view.put_away, [working]);

    app.put_away = State::default();
    app.put_away.restore(view.put_away);
    assert_eq!(app.put_away_here().collect::<Vec<_>>(), [working]);
    press(&mut app, Command::ReopenPane);
    assert!(has_tab(&app, working));
}
