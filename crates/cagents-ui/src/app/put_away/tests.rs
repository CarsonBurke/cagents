use super::*;
use crate::app::chat_ui::tests::{
    answer_on_its_way, chat_runtime_mut, live_chat, texts, working_chat, write,
};
use crate::app::decision_inbox::tests::sample_request;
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

/// Clicks the sidebar row of channel `id`.
fn press_row(app: &mut Cagents, id: ChannelId) {
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: id,
    })));
}

/// Has the chat `card` ask the person something.
fn ask(app: &mut Cagents, card: CardId) {
    app.sidebar_state.set_card_activity(
        card,
        crate::agent::Activity::new(crate::agent::Provider::Claude, ActivityState::Question),
    );
}

fn press(app: &mut Cagents, command: Command) {
    drop(app.update(Message::RunCommand(command)));
}

/// Closing the tab of a chat at work leaves the chat, silently, and undo puts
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
    assert!(app.notices.is_empty(), "the tab closes silently");
    // Built again, as on returning to the channel, the strip keeps it hidden.
    app.rehide_closing_panes();
    assert!(!has_tab(&app, working));

    press(&mut app, Command::ReopenPane);
    assert!(has_tab(&app, working));
    assert_eq!(app.workspace.focused(), Some(working));
}

/// Holds the turn of the chat `card` up until the person answers, for what
/// the chat then says it waits for.
fn hold_up(app: &mut Cagents, card: CardId, kind: Option<crate::chat::RequestKind>) {
    let handle = chat_runtime_mut(app, card).handle().unwrap().clone();
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.ready = true;
    snapshot.busy = true;
    snapshot.waiting = kind.is_none();
    snapshot.requests = kind
        .map(|kind| sample_request(kind, "asked", "Which one?", ""))
        .into_iter()
        .collect();
    let activity = snapshot.activity();
    assert!(activity.waits_on_user());
    handle.publish_snapshot_for_test(snapshot);
    app.sidebar_state.set_card_activity(
        card,
        crate::agent::Activity::new(crate::agent::Provider::Claude, activity),
    );
}

/// How many agents Next decision counts as waiting for the person.
fn awaited(app: &Cagents) -> usize {
    let queue = app.decision_queue();
    queue.pending_count() + queue.needs_refresh_count()
}

/// Closing the tab of a chat that waits for the person ends it, whatever it
/// waits for, in front or not. Hidden with its tab, it still counted as
/// waiting, and Next decision brought back what the person had closed.
#[test]
fn closing_a_chat_that_waits_for_the_person_ends_it() {
    use crate::chat::RequestKind::{Approval, Consent, Plan, Question};
    let kinds = [
        Some(Question),
        Some(Approval),
        Some(Plan),
        Some(Consent),
        None,
    ];
    for (kind, in_front) in kinds
        .into_iter()
        .flat_map(|kind| [(kind, true), (kind, false)])
    {
        let mut app = context_inspector_test_app(false);
        let asking = working_chat(&mut app, "asking");
        let other = live_chat(&mut app, Some("other"));
        in_channels(&mut app, &[asking, other], &[]);
        hold_up(&mut app, asking, kind);
        drop(app.focus_workspace_card(if in_front { asking } else { other }));
        assert_eq!(awaited(&app), 1, "{kind:?}");

        drop(app.update(Message::CloseCard(asking)));
        assert!(app.chat_close_asked(asking), "{kind:?}");
        assert!(has_tab(&app, asking) && !app.put_away.holds(asking));
        drop(app.update(Message::CancelChatClose));
        assert!(is_open(&app, asking) && has_tab(&app, asking));
        assert_eq!(awaited(&app), 1, "{kind:?}");

        drop(app.update(Message::CloseCard(asking)));
        drop(app.update(Message::ConfirmChatClose));
        assert!(!is_open(&app, asking), "{kind:?}");
        assert!(app.put_away.cards.is_empty());
        assert_eq!(awaited(&app), 0, "{kind:?}");
        drop(app.focus_workspace_card(other));
        press(&mut app, Command::NextDecision);
        assert_eq!(app.workspace.focused(), Some(other), "{kind:?}");
    }
}

/// What a chat out of sight said of its request stands still, while what its
/// agent does is still reported. One answered elsewhere works again and only
/// loses its tab. One that began to ask since is asked about, whatever it was
/// last seen doing.
#[test]
fn closing_a_chat_out_of_sight_goes_by_what_its_agent_does_now() {
    let mut app = context_inspector_test_app(false);
    let answered = working_chat(&mut app, "answered elsewhere");
    let asking = live_chat(&mut app, Some("asks since"));
    let shown = live_chat(&mut app, Some("shown"));
    in_channels(&mut app, &[answered, asking, shown], &[]);
    hold_up(&mut app, answered, Some(crate::chat::RequestKind::Approval));
    drop(app.focus_workspace_card(shown));
    for (card, state) in [
        (answered, ActivityState::Working),
        (asking, ActivityState::Question),
    ] {
        let handle = chat_runtime_mut(&mut app, card).handle().unwrap().clone();
        assert!(handle.observe_activity_for_test(state));
        assert_ne!(handle.snapshot().activity(), state);
        app.sidebar_state.set_card_activity(
            card,
            crate::agent::Activity::new(crate::agent::Provider::Claude, state),
        );
    }

    drop(app.update(Message::CloseCard(answered)));
    assert!(app.is_put_away(answered) && is_open(&app, answered));
    drop(app.update(Message::CloseCard(asking)));
    assert!(app.chat_close_asked(asking) && !app.is_put_away(asking));
    let lines = texts(app.chat_close_dialog(), iced::Size::new(900.0, 980.0)).join("\n");
    assert!(lines.contains("It is waiting for your answer"), "{lines}");
    drop(app.update(Message::ConfirmChatClose));
    assert!(!is_open(&app, asking) && is_open(&app, answered));
}

/// A chat goes on with what it was just told, though it still says that it
/// waits: closing its tab before the answer is there doesn't end it and throw
/// the answer away. That also holds while its connection comes back. One that
/// still asks something else waits all the same.
#[test]
fn closing_a_chat_just_answered_lets_it_go_on() {
    use crate::chat::{RequestKind::Approval, client::Wake};
    for reconnects in [false, true] {
        let mut app = context_inspector_test_app(false);
        let card = working_chat(&mut app, "answered");
        let other = live_chat(&mut app, Some("other"));
        in_channels(&mut app, &[card, other], &[]);
        hold_up(&mut app, card, Some(Approval));
        let handle = chat_runtime_mut(&mut app, card).handle().unwrap().clone();
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.generation += 1;
        snapshot
            .requests
            .push(sample_request(Approval, "second", "And this?", ""));
        handle.publish_snapshot_for_test(snapshot);
        answer_on_its_way(&mut app, card, "asked");
        assert!(app.agent_waits_on_person(card), "it asks something else");
        answer_on_its_way(&mut app, card, "second");
        if reconnects {
            let target = chat_runtime_mut(&mut app, card).target;
            drop(app.update(Message::ChatUi(chat_ui::Action::Wake(
                target,
                Wake::Disconnected("fixture: the daemon went away".into()),
            ))));
        }
        assert!(!app.agent_waits_on_person(card));

        drop(app.end_chat_asking(card));
        assert!(app.chat_close_asked(card));
        let lines = texts(app.chat_close_dialog(), iced::Size::new(900.0, 980.0)).join("\n");
        assert!(!lines.contains("waiting for your answer"), "{lines}");
        drop(app.update(Message::CancelChatClose));

        drop(app.update(Message::CloseCard(card)));
        assert!(!app.chat_close_asked(card), "reconnects: {reconnects}");
        assert!(app.is_put_away(card) && is_open(&app, card));
    }
}

/// A chat whose tab closed while it worked comes back once it asks something.
/// Closing it then ends it.
#[test]
fn a_chat_next_decision_brings_back_ends_when_closed_again() {
    let mut app = context_inspector_test_app(false);
    let card = working_chat(&mut app, "asks later");
    let other = live_chat(&mut app, Some("other"));
    in_channels(&mut app, &[card, other], &[]);
    drop(app.update(Message::CloseCard(card)));
    assert!(app.is_put_away(card));

    hold_up(&mut app, card, Some(crate::chat::RequestKind::Question));
    press(&mut app, Command::NextDecision);
    assert!(has_tab(&app, card));
    drop(app.update(Message::CloseCard(card)));
    drop(app.update(Message::ConfirmChatClose));
    assert!(!is_open(&app, card));
    assert_eq!(awaited(&app), 0);
}

/// Of several tabs closed together, the chats that wait end, each asked
/// about, and the ones at work go on.
#[test]
fn closing_other_panes_ends_the_chats_that_wait() {
    let mut app = context_inspector_test_app(false);
    let kept = live_chat(&mut app, Some("kept"));
    let working = working_chat(&mut app, "working");
    let asking = working_chat(&mut app, "asking");
    in_channels(&mut app, &[kept, working, asking], &[]);
    hold_up(&mut app, asking, Some(crate::chat::RequestKind::Approval));
    drop(app.focus_workspace_card(kept));

    drop(app.update(Message::ChromeUi(chrome_ui::Action::CloseOthers(kept))));
    assert!(app.is_put_away(working));
    assert!(app.chat_close_asked(asking));
    drop(app.update(Message::ConfirmChatClose));
    assert!(!is_open(&app, asking) && is_open(&app, working));
}

/// A chat this window isn't attached to waits when the daemon says so, or
/// said so before the connection was lost, as Next decision counts it. One it
/// gave up getting back says so in its pane, so closing it asks nothing.
#[test]
fn a_chat_last_heard_to_wait_ends_when_closed() {
    use crate::chat::client::Wake;
    #[derive(Debug, PartialEq)]
    enum Attachment {
        NotYet,
        Retrying,
        GivenUp,
    }
    for attachment in [
        Attachment::NotYet,
        Attachment::Retrying,
        Attachment::GivenUp,
    ] {
        let mut app = context_inspector_test_app(false);
        let card = working_chat(&mut app, "asking");
        let other = live_chat(&mut app, Some("other"));
        in_channels(&mut app, &[card, other], &[]);
        hold_up(&mut app, card, Some(crate::chat::RequestKind::Question));
        let target = chat_runtime_mut(&mut app, card).target;
        match attachment {
            Attachment::NotYet => {
                app.cards.insert(card, CardRuntime::Loading);
            }
            Attachment::Retrying => drop(app.update(Message::ChatUi(chat_ui::Action::Wake(
                target,
                Wake::Disconnected("fixture: the daemon went away".into()),
            )))),
            Attachment::GivenUp => {
                let CardKind::Chat(session) = &app.card_state(card).unwrap().kind else {
                    panic!("the card holds a chat");
                };
                let session = session.id;
                app.decision_inbox
                    .note_disconnected(session, Some(ActivityState::Question));
                app.sidebar_state.clear_agent_activity(card);
                chat_runtime_mut(&mut app, card).set_disconnected_for_test(true);
            }
        }
        assert_eq!(awaited(&app), 1, "{attachment:?}");

        drop(app.update(Message::CloseCard(card)));
        assert!(app.put_away.cards.is_empty(), "{attachment:?}");
        if attachment != Attachment::GivenUp {
            assert!(app.chat_close_asked(card), "{attachment:?}");
            let lines = texts(app.chat_close_dialog(), iced::Size::new(900.0, 980.0)).join("\n");
            assert!(lines.contains("when cagents last heard from it"), "{lines}");
            drop(app.update(Message::ConfirmChatClose));
        }
        assert!(!is_open(&app, card), "{attachment:?}");
        assert_eq!(awaited(&app), 0, "{attachment:?}");
    }
}

/// An agent's terminal goes by the same rule.
#[test]
fn closing_an_agents_terminal_keeps_it_only_while_it_works() {
    let mut app = context_inspector_test_app(false);
    let launch = LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/sh".into(),
        arguments: Vec::new(),
        working_directory: PathBuf::from("/"),
        environment: BTreeMap::new(),
    };
    drop(app.insert_terminal_card(fresh_terminal_session(launch), None));
    let terminal = app.workspace.focused().unwrap();
    in_channels(&mut app, &[terminal], &[]);
    for (state, keeps) in [
        (ActivityState::Working, true),
        (ActivityState::Waiting, false),
        (ActivityState::Approval, false),
        (ActivityState::Question, false),
    ] {
        app.sidebar_state.set_card_activity(
            terminal,
            crate::agent::Activity::new(crate::agent::Provider::Claude, state),
        );
        assert_eq!(app.keeps_going(terminal), keeps, "{state:?}");
    }
}

/// The question before a close says that another chat may be waiting for what
/// the chat was to do, and its dismissal leaves the chat open, not at work.
#[test]
fn ending_another_chats_agent_says_who_may_wait_for_it() {
    use crate::agent_execution::{Agent, Lineage, Origin};
    const HANDED_OUT: &str = "Another chat gave it this work";
    for (origin, says) in [
        (Origin::User, false),
        (
            Origin::Child {
                parent: Lineage(TerminalId::new()),
            },
            true,
        ),
    ] {
        let mut app = context_inspector_test_app(false);
        let card = working_chat(&mut app, "asking");
        in_channels(&mut app, &[card], &[]);
        let mut agent = Agent::fixture_placed_in(ChannelId::new());
        agent.id = crate::model::AgentId::from_uuid(card.as_uuid());
        agent.origin = origin;
        app.workspace_model.agents.push(agent);
        hold_up(&mut app, card, Some(crate::chat::RequestKind::Approval));

        drop(app.update(Message::CloseCard(card)));
        let lines = texts(app.chat_close_dialog(), iced::Size::new(900.0, 980.0)).join("\n");
        assert!(lines.contains("It is waiting for your answer"), "{lines}");
        assert!(lines.contains("Keep open"), "{lines}");
        assert_eq!(lines.contains(HANDED_OUT), says, "{lines}");
    }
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

/// A finished chat that left a command running keeps going, even before the
/// sidebar has heard of it.
#[test]
fn a_chat_that_left_a_command_running_keeps_going() {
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

    assert!(app.keeps_going(card));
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

    assert!(app.keeps_going(card));
    drop(app.update(Message::EndCard(card)));
    assert!(app.dialogs.chat_close_confirm.is_none());
    assert!(!is_open(&app, card));
    assert_eq!(app.durable.kept_chat_drafts[&card].text, "next task");
}

/// A chat whose connection was lost may be at work all the same, so its tab
/// closes alone while the window is getting it back (#2254). One whose agent
/// had stopped has nothing to keep.
#[test]
fn a_chat_that_lost_its_connection_keeps_going_unless_its_agent_had_stopped() {
    use crate::chat::client::Wake;
    for exited in [false, true] {
        let mut app = context_inspector_test_app(false);
        let card = live_chat(&mut app, Some("lost"));
        let other = live_chat(&mut app, Some("other"));
        in_channels(&mut app, &[card, other], &[]);
        drop(app.focus_workspace_card(card));
        let runtime = chat_runtime_mut(&mut app, card);
        let target = runtime.target;
        let handle = runtime.handle().unwrap().clone();
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.generation += 1;
        snapshot.exited = exited;
        handle.publish_snapshot_for_test(snapshot);
        drop(app.update(Message::ChatUi(chat_ui::Action::Wake(
            target,
            Wake::Disconnected("fixture: the daemon went away".into()),
        ))));

        assert_eq!(app.keeps_going(card), !exited, "exited {exited}");
        if !exited {
            drop(app.update(Message::CloseCard(card)));
            assert!(is_open(&app, card));
            assert!(!has_tab(&app, card));
        }
    }
}

/// A chat this window couldn't attach to closes, except while the daemon that
/// would know what it is doing can't be reached.
#[test]
fn a_chat_nobody_can_ask_about_keeps_going() {
    let mut app = context_inspector_test_app(false);
    let card = live_chat(&mut app, Some("unreached"));
    in_channels(&mut app, &[card], &[]);
    app.cards
        .insert(card, CardRuntime::Failed("fixture: no daemon".into()));
    app.sidebar_state.clear_agent_activity(card);
    assert!(!app.keeps_going(card));

    app.daemon_health_ui.health = crate::daemon_health::State::Unreachable {
        since: std::time::SystemTime::now(),
    };
    assert!(app.keeps_going(card));
}

/// Whether a chat can be asked about is for the service on its own device to
/// say, whichever way it can't answer: this computer's says nothing about a
/// chat on another one (#9818).
#[test]
fn a_chat_is_judged_by_the_service_on_its_own_device() {
    use crate::{app::device_keys, daemon_health::State as Health};
    for lost in [false, true] {
        let mut app = context_inspector_test_app(false);
        let card = live_chat(&mut app, Some("elsewhere"));
        in_channels(&mut app, &[card], &[]);
        if lost {
            // Its connection was lost before this window followed it.
            chat_runtime_mut(&mut app, card).set_disconnected_for_test(true);
        } else {
            app.cards
                .insert(card, CardRuntime::Failed("fixture: unreached".into()));
        }
        app.sidebar_state.clear_agent_activity(card);
        assert!(!app.keeps_going(card), "lost: {lost}");

        app.daemon_health_ui.health = Health::Incompatible {
            since: std::time::SystemTime::now(),
            actual: 1,
        };
        assert!(app.keeps_going(card), "lost: {lost}");

        app.daemon_health_ui.health = Health::Responsive;
        device_keys::place_card_on(&mut app, card, device_keys::away());
        assert!(app.keeps_going(card), "lost: {lost}");
        drop(app.update(Message::EndCard(card)));
        assert!(app.chat_close_asked(card), "lost: {lost}");
        assert!(is_open(&app, card));
    }
}

/// A chat that continues by itself once there is usage again looks idle until
/// then, and closing its tab doesn't call that off.
#[test]
fn a_chat_waiting_for_usage_keeps_going() {
    use crate::app::chat_ui::limit_wait::SaidOut;
    let mut app = context_inspector_test_app(false);
    let card = live_chat(&mut app, Some("limited"));
    in_channels(&mut app, &[card], &[]);
    assert!(!app.keeps_going(card));
    chat_runtime_mut(&mut app, card).wait_for_usage_for_test(SaidOut::Own);
    assert!(app.keeps_going(card));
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

/// The channel's last tab leaves for the nearest channel that shows one, and
/// its row still opens it.
#[test]
fn the_last_tab_lands_on_the_next_channel_and_stays_in_reach() {
    let mut app = context_inspector_test_app(false);
    let working = working_chat(&mut app, "working");
    let beside = live_chat(&mut app, Some("beside"));
    let [tokens, orders] = in_channels(&mut app, &[working], &[beside]);

    drop(app.update(Message::CloseCard(working)));
    assert_eq!(app.durable.active_channel, Some(orders));

    press_row(&mut app, tokens);
    assert_eq!(app.durable.active_channel, Some(tokens));
    assert!(has_tab(&app, working), "the row is the way back");

    drop(app.update(Message::CloseCard(working)));
    assert_eq!(app.durable.active_channel, Some(orders));
    press(&mut app, Command::ReopenPane);
    assert_eq!(app.durable.active_channel, Some(tokens));
    assert!(has_tab(&app, working), "undo works from where it landed");
}

/// Opens the page `kind` and closes it again.
fn close_page(app: &mut Cagents, kind: CardKind) -> CardId {
    drop(app.open_utility_card(kind.clone()));
    let page = app.utility_card(&kind).unwrap();
    drop(app.update(Message::CloseCard(page)));
    drop(app.update(Message::CommitClose(page)));
    assert!(!is_open(app, page));
    page
}

/// Undo brings back what closed last, also once a pane that had closed before
/// the tab was reopened by itself.
#[test]
fn undo_brings_back_the_pane_closed_after_a_tab_when_an_earlier_one_is_back() {
    let mut app = context_inspector_test_app(false);
    let working = working_chat(&mut app, "working");
    let kept = live_chat(&mut app, Some("kept"));
    in_channels(&mut app, &[working, kept], &[]);
    let settings = close_page(&mut app, CardKind::Settings);
    drop(app.update(Message::CloseCard(working)));
    close_page(&mut app, CardKind::Accounts);
    drop(app.reopen_closed_pane(settings));
    assert!(app.utility_card(&CardKind::Settings).is_some());

    press(&mut app, Command::ReopenPane);
    assert!(app.utility_card(&CardKind::Accounts).is_some());
    assert!(!has_tab(&app, working), "its tab closed before Accounts");

    press(&mut app, Command::ReopenPane);
    assert!(has_tab(&app, working));
}

/// However many panes close after a tab, undo starts with the last of them.
#[test]
fn undo_starts_with_the_last_pane_after_many_have_closed() {
    let mut app = context_inspector_test_app(false);
    let working = working_chat(&mut app, "working");
    let kept = live_chat(&mut app, Some("kept"));
    in_channels(&mut app, &[working, kept], &[]);
    let first = close_page(&mut app, CardKind::Settings);
    drop(app.update(Message::CloseCard(working)));
    for _ in 0..32 {
        close_page(&mut app, CardKind::Settings);
    }
    assert!(
        app.recently_closed.iter().all(|(card, _)| card.id != first),
        "the pane closed before the tab is no longer listed"
    );

    press(&mut app, Command::ReopenPane);
    assert!(app.utility_card(&CardKind::Settings).is_some());
    assert!(!has_tab(&app, working));
}

/// Which chats a press on the channel's row brings back, in turn.
fn back_in_turn(app: &mut Cagents, channel: ChannelId, presses: usize) -> Vec<CardId> {
    (0..presses)
        .map(|_| {
            let before: Vec<_> = app.workspace.shown().collect();
            press_row(app, channel);
            assert_eq!(app.durable.active_channel, Some(channel));
            let back: Vec<_> = app
                .workspace
                .shown()
                .filter(|card| !before.contains(card))
                .collect();
            assert_eq!(back.len(), 1, "one press brings back one tab");
            assert_eq!(app.workspace.focused(), Some(back[0]));
            back[0]
        })
        .collect()
}

/// Presses the row of `channel`, which brings no tab back.
fn press_changes_nothing(app: &mut Cagents, channel: ChannelId) {
    let before: Vec<_> = app.workspace.shown().collect();
    press_row(app, channel);
    assert_eq!(app.durable.active_channel, Some(channel));
    assert_eq!(app.workspace.shown().collect::<Vec<_>>(), before);
}

/// A channel is one row, however many of its chats lost their tab. With other
/// tabs there, each press brings back one that calls for the person: first
/// one that waits for them, then one with news. Those only at work stay
/// closed, until the row's menu brings them all back.
#[test]
fn a_press_on_the_row_brings_back_only_chats_that_call_for_the_person() {
    let mut app = context_inspector_test_app(false);
    let [first, last] = ["first", "last"].map(|name| working_chat(&mut app, name));
    let failed = live_chat(&mut app, Some("failed"));
    let asking = working_chat(&mut app, "asking");
    let kept = live_chat(&mut app, Some("kept"));
    let cards = [first, last, failed, asking, kept];
    let [tokens, _] = in_channels(&mut app, &cards, &[]);
    drop(app.focus_workspace_card(kept));
    app.sidebar_state.observe_card_update(failed);

    for card in [asking, failed, first, last] {
        drop(app.update(Message::CloseCard(card)));
        assert!(is_open(&app, card) && !has_tab(&app, card));
    }
    assert_eq!(app.durable.active_channel, Some(tokens));
    ask(&mut app, asking);
    assert_eq!(back_in_turn(&mut app, tokens, 2), [asking, failed]);
    press_changes_nothing(&mut app, tokens);
    assert!(app.is_put_away(first) && app.is_put_away(last));

    assert!(app.sidebar_state.offers_closed_tabs(tokens));
    drop(app.update(Message::Sidebar(SidebarAction::ReopenTabs(tokens))));
    assert!(has_tab(&app, first) && has_tab(&app, last));
    assert_eq!(app.workspace.focused(), Some(last), "it closed last");
    assert!(app.put_away.cards.is_empty());
    assert!(!app.sidebar_state.offers_closed_tabs(tokens));
}

/// A chat waiting for usage goes on by itself, asking nothing, so its tab
/// stays closed as the person comes and goes.
#[test]
fn a_chat_waiting_for_usage_stays_closed() {
    use crate::app::chat_ui::limit_wait::SaidOut;
    let mut app = context_inspector_test_app(false);
    let limited = live_chat(&mut app, Some("limited"));
    let kept = live_chat(&mut app, Some("kept"));
    let beside = live_chat(&mut app, Some("beside"));
    let [tokens, orders] = in_channels(&mut app, &[limited, kept], &[beside]);
    chat_runtime_mut(&mut app, limited).wait_for_usage_for_test(SaidOut::Own);
    drop(app.focus_workspace_card(limited));
    drop(app.update(Message::CloseCard(limited)));
    assert!(app.is_put_away(limited));

    press_changes_nothing(&mut app, tokens);
    press_row(&mut app, orders);
    press_row(&mut app, tokens);
    assert!(!has_tab(&app, limited));
    assert_eq!(app.workspace.focused(), Some(kept));
}

/// The menu of a channel elsewhere goes there with every tab back.
#[test]
fn reopening_closed_tabs_goes_to_their_channel() {
    let mut app = context_inspector_test_app(false);
    let [first, last] = ["first", "last"].map(|name| working_chat(&mut app, name));
    let kept = live_chat(&mut app, Some("kept"));
    let beside = live_chat(&mut app, Some("beside"));
    let [tokens, orders] = in_channels(&mut app, &[first, last, kept], &[beside]);
    for card in [first, last] {
        drop(app.focus_workspace_card(card));
        drop(app.update(Message::CloseCard(card)));
    }
    press_row(&mut app, orders);
    assert!(app.sidebar_state.offers_closed_tabs(tokens));
    assert!(!app.sidebar_state.offers_closed_tabs(orders));

    drop(app.update(Message::Sidebar(SidebarAction::ReopenTabs(tokens))));
    assert_eq!(app.durable.active_channel, Some(tokens));
    assert!(has_tab(&app, first) && has_tab(&app, last) && has_tab(&app, kept));
    assert_eq!(app.workspace.focused(), Some(last));
}

/// The row leads to a chat that asks from another channel too. Alt+Tab, which
/// returns to the pane last in front, leaves closed tabs closed.
#[test]
fn the_row_brings_a_chat_back_from_another_channel_and_alt_tab_does_not() {
    let mut app = context_inspector_test_app(false);
    let working = working_chat(&mut app, "working");
    let kept = live_chat(&mut app, Some("kept"));
    let beside = live_chat(&mut app, Some("beside"));
    let [tokens, orders] = in_channels(&mut app, &[working, kept], &[beside]);
    drop(app.focus_workspace_card(kept));
    drop(app.update(Message::CloseCard(working)));
    press_row(&mut app, orders);
    assert_eq!(app.durable.active_channel, Some(orders));
    ask(&mut app, working);

    app.cycle_right();
    drop(app.commit_workspace_preview());
    assert_eq!(app.durable.active_channel, Some(tokens));
    assert_eq!(app.workspace.focused(), Some(kept));
    assert!(!has_tab(&app, working));

    press_row(&mut app, orders);
    press_row(&mut app, tokens);
    assert_eq!(app.durable.active_channel, Some(tokens));
    assert!(has_tab(&app, working));
    assert_eq!(app.workspace.focused(), Some(working));
}

/// A shell in front, which the row leads from to the channel's conversation,
/// keeps no closed chat from coming back.
#[test]
fn the_row_brings_a_chat_back_past_a_shell_in_front() {
    let mut app = context_inspector_test_app(false);
    let working = working_chat(&mut app, "working");
    let kept = live_chat(&mut app, Some("kept"));
    let launch = LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/sh".into(),
        arguments: Vec::new(),
        working_directory: PathBuf::from("/"),
        environment: BTreeMap::new(),
    };
    drop(app.insert_terminal_card(fresh_terminal_session(launch), None));
    let shell = app.workspace.focused().unwrap();
    let [tokens, _] = in_channels(&mut app, &[working, kept, shell], &[]);
    drop(app.update(Message::CloseCard(working)));
    drop(app.choose_workspace_card(shell));
    assert_eq!(app.workspace.focused(), Some(shell));
    ask(&mut app, working);
    assert_eq!(back_in_turn(&mut app, tokens, 1), [working]);
}

/// Unsent text comes back with the tab.
#[test]
fn a_chat_with_unsent_text_comes_back_with_it() {
    let mut app = context_inspector_test_app(false);
    let working = working_chat(&mut app, "working");
    let kept = live_chat(&mut app, Some("kept"));
    let [tokens, _] = in_channels(&mut app, &[working, kept], &[]);
    write(&mut app, working, "and then the tests");
    drop(app.update(Message::CloseCard(working)));
    assert!(!has_tab(&app, working));
    ask(&mut app, working);
    assert_eq!(back_in_turn(&mut app, tokens, 1), [working]);
    let runtime = chat_runtime_mut(&mut app, working);
    assert_eq!(runtime.unsent_text().trim_end(), "and then the tests");
}

/// A chat outside every channel comes back from its worktree's row, or from
/// its own, which it has while the sidebar shows no worktrees.
#[test]
fn a_chat_in_no_channel_comes_back_from_the_sidebar() {
    let mut app = context_inspector_test_app(false);
    let working = working_chat(&mut app, "working");
    live_chat(&mut app, Some("kept"));
    assert_eq!(app.durable.active_channel, None);
    drop(app.update(Message::CloseCard(working)));
    assert!(is_open(&app, working) && !has_tab(&app, working));
    assert_eq!(app.put_away_behind_row(), None, "it only works");
    ask(&mut app, working);
    assert_eq!(app.put_away_behind_row(), Some(working));
    drop(app.update(Message::Sidebar(SidebarAction::OpenCard { card: working })));
    assert!(has_tab(&app, working));
    assert_eq!(app.workspace.focused(), Some(working));
}

/// Closing several tabs keeps the chats at work and ends the finished ones.
#[test]
fn closing_other_panes_leaves_the_chats_at_work() {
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
    assert!(app.notices.is_empty());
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
    assert!(app.is_put_away(working));
}

/// Which chats have no tab is saved with the window, and after a restart the
/// row and undo still bring them back.
#[test]
fn a_window_remembers_which_chats_have_no_tab() {
    let mut app = context_inspector_test_app(false);
    let [working, second] = ["working", "second"].map(|name| working_chat(&mut app, name));
    let other = live_chat(&mut app, Some("other"));
    let [tokens, _] = in_channels(&mut app, &[working, second, other], &[]);
    drop(app.update(Message::CloseCard(working)));
    drop(app.update(Message::CloseCard(second)));
    let saved = serde_json::to_string(&app.capture_window_view()).unwrap();
    let view: WindowView = serde_json::from_str(&saved).unwrap();
    assert_eq!(view.put_away, [working, second]);

    app.put_away = State::default();
    app.put_away.restore(view.put_away);
    ask(&mut app, second);
    assert_eq!(back_in_turn(&mut app, tokens, 1), [second]);
    press(&mut app, Command::ReopenPane);
    assert!(has_tab(&app, working));
}

/// A channel's row shows the icon and number of the tabs the channel shows.
/// A chat whose tab was closed still marks the row as at work, and is who the
/// row shows once no tab is left.
#[test]
fn a_row_counts_the_tabs_its_channel_shows() {
    use crate::agent::{Activity, Provider};
    use crate::sidebar::ChannelMember;
    let mut app = context_inspector_test_app(false);
    let working = working_chat(&mut app, "working");
    let kept = live_chat(&mut app, Some("kept"));
    let beside = live_chat(&mut app, Some("beside"));
    let [tokens, _] = in_channels(&mut app, &[working, kept], &[beside]);
    for (card, provider, state) in [
        (working, Provider::Claude, ActivityState::Working),
        (kept, Provider::Codex, ActivityState::Idle),
    ] {
        app.sidebar_state
            .set_card_activity(card, Activity::new(provider, state));
    }
    app.refresh_sidebar_channels();
    let row = |app: &Cagents| {
        let row = app.sidebar_model.projects[0]
            .channels
            .iter()
            .find(|row| row.id == tokens)
            .unwrap();
        let Some(ChannelMember::Agent(lead, _)) = row.members.lead() else {
            panic!("an agent leads the row");
        };
        (lead, row.members.len(), row.chats)
    };
    assert_eq!(row(&app), (Provider::Claude, 2, 2));

    drop(app.focus_workspace_card(kept));
    drop(app.update(Message::CloseCard(working)));
    assert!(app.is_put_away(working));
    assert_eq!(row(&app), (Provider::Codex, 1, 1));
    assert_eq!(
        app.sidebar_model.projects[0].channels[0].activity,
        Some(ActivityState::Working),
        "the chat still marks the row"
    );
    assert!(app.sidebar_state.offers_closed_tabs(tokens));

    drop(app.update(Message::Sidebar(SidebarAction::ReopenTabs(tokens))));
    assert_eq!(row(&app), (Provider::Claude, 2, 2));

    // With no tab left, the row shows the chat that pressing it brings back.
    drop(app.focus_workspace_card(working));
    drop(app.update(Message::CloseCard(working)));
    Arc::make_mut(&mut app.durable).channels[0].cards = vec![working];
    drop(app.navigate_to_channel(app.durable.channels[1].id));
    app.refresh_sidebar_channels();
    assert_eq!(row(&app), (Provider::Claude, 1, 1));
}

/// A channel with one tab shows it where it belongs on every visit. A closed
/// tab whose chat works on, on either side of it, makes no difference.
#[test]
fn a_channel_with_one_tab_is_at_rest_on_every_visit() {
    enum Closed {
        None,
        Before,
        After,
    }
    for closed in [Closed::None, Closed::Before, Closed::After] {
        let mut app = context_inspector_test_app(false);
        app.workspace.resize_viewport(1_000.0);
        let (kept, cards) = match closed {
            Closed::None => {
                let kept = live_chat(&mut app, Some("kept"));
                (kept, vec![kept])
            }
            Closed::Before => {
                let working = working_chat(&mut app, "working");
                let kept = live_chat(&mut app, Some("kept"));
                (kept, vec![working, kept])
            }
            Closed::After => {
                let kept = live_chat(&mut app, Some("kept"));
                (kept, vec![kept, working_chat(&mut app, "working")])
            }
        };
        let beside = live_chat(&mut app, Some("beside"));
        let [tokens, orders] = in_channels(&mut app, &cards, &[beside]);
        drop(app.focus_workspace_card(kept));
        for card in cards.iter().copied().filter(|card| *card != kept) {
            drop(app.update(Message::CloseCard(card)));
            assert!(!has_tab(&app, card) && app.workspace.is_hidden(card));
        }

        for visit in ["first", "second", "third"] {
            press_row(&mut app, orders);
            assert_eq!(app.workspace.focused(), Some(beside));
            assert!(!app.workspace.is_animating(), "{visit}");
            if visit == "first" {
                app.channel_offsets.clear();
            }
            press_row(&mut app, tokens);
            assert_eq!(app.workspace.focused(), Some(kept));
            assert!(!app.workspace.is_animating(), "{visit}");
            assert_eq!(app.workspace.camera().offset(), 0.0);
            assert_eq!(
                app.workspace.presentation_geometry(),
                app.workspace.geometry(),
                "{visit}"
            );
        }
    }
}

/// With every tab closed, the row shows the one chat that pressing it brings
/// back, and its tooltip counts the others.
#[test]
fn a_row_without_tabs_counts_only_the_chat_pressing_it_brings_back() {
    use crate::agent::{Activity, Provider};
    use crate::sidebar::ChannelMember;
    let mut app = context_inspector_test_app(false);
    let first = live_chat(&mut app, Some("first"));
    let asking = working_chat(&mut app, "asking");
    let beside = live_chat(&mut app, Some("beside"));
    let [tokens, orders] = in_channels(&mut app, &[first, asking], &[beside]);
    app.sidebar_state.set_card_activity(
        first,
        Activity::new(Provider::Codex, ActivityState::Working),
    );
    drop(app.update(Message::CloseCard(asking)));
    drop(app.update(Message::CloseCard(first)));
    assert_eq!(app.durable.active_channel, Some(orders));
    ask(&mut app, asking);
    app.refresh_sidebar_channels();

    let row = &app.sidebar_model.projects[0].channels[0];
    assert_eq!(row.id, tokens);
    assert!(matches!(
        row.members.lead(),
        Some(ChannelMember::Agent(Provider::Claude, _))
    ));
    assert_eq!((row.members.len(), row.chats, row.without_a_tab), (1, 1, 1));
    assert!(
        row.tooltip_for_test().contains("; 1 chat without a tab"),
        "{}",
        row.tooltip_for_test()
    );

    press_row(&mut app, tokens);
    assert!(has_tab(&app, asking) && !has_tab(&app, first));
    let row = &app.sidebar_model.projects[0].channels[0];
    assert_eq!((row.members.len(), row.chats, row.without_a_tab), (1, 1, 1));
}

/// The mouse's back button finds a channel as its row does: with every tab
/// there closed, the chat still at work comes back.
#[test]
fn going_back_to_a_channel_brings_back_its_only_chat() {
    let mut app = context_inspector_test_app(false);
    let working = working_chat(&mut app, "working");
    let beside = live_chat(&mut app, Some("beside"));
    let [tokens, orders] = in_channels(&mut app, &[working], &[beside]);
    press_row(&mut app, tokens);
    drop(app.update(Message::CloseCard(working)));
    press_row(&mut app, orders);
    assert!(app.is_put_away(working));
    drop(app.update(Message::Travel(repository_widget::Travel::Back)));
    assert_eq!(app.durable.active_channel, Some(tokens));
    assert!(has_tab(&app, working));
}
