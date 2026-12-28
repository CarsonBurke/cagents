use super::super::tests::{job, offer, outcome, session_id};
use super::*;
use crate::{
    agent::Provider,
    app::chat_ui::{
        test_support::{a11y_nodes, laid_out, texts},
        tests::{chat_runtime_mut, held, live_chat_for_provider, sent},
    },
    update::{UpdatePhase, in_flight::Fate},
};

const BANNER: iced::Size = iced::Size::new(900.0, 900.0);

fn wait(chat: TerminalId, state: LimitWaitState) -> LimitWaitView {
    LimitWaitView {
        chat,
        state,
        until_ms: Some(1_796_225_400_000),
        back: true,
        own: false,
        account: None,
    }
}

fn chats<'a>(waits: impl Iterator<Item = &'a LimitWaitView>) -> Vec<TerminalId> {
    waits.map(|wait| wait.chat).collect()
}

/// An app with a chat for each of `names`.
fn app_with<const N: usize>(names: [&str; N]) -> (Cagents, [CardId; N], [TerminalId; N]) {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let cards = names.map(|name| live_chat_for_provider(&mut app, Provider::Claude, Some(name)));
    let ids = cards.map(|card| session_id(&app, card));
    (app, cards, ids)
}

fn stopped_by_an_update(app: &mut Cagents, ids: &[TerminalId]) {
    let in_flight = ids
        .iter()
        .map(|id| outcome(*id, Fate::Interrupted, |work| work.turn = true))
        .collect();
    offer(app, &job(UpdatePhase::Complete, in_flight), &[]);
}

/// The names of the banner's buttons.
fn buttons(app: &Cagents) -> Vec<String> {
    let mut banner = app.update_resume_banner();
    let renderer = crate::app::tests::headless_renderer();
    let (tree, node) = laid_out(&mut banner, &renderer, BANNER);
    let accessible = banner.as_widget().a11y_nodes(
        iced::advanced::Layout::new(&node),
        &tree,
        iced::mouse::Cursor::Unavailable,
    );
    a11y_nodes(&accessible)
        .map(iced_accessibility::A11yNode::node)
        .filter(|node| node.role() == iced_accessibility::accesskit::Role::Button)
        .filter_map(|node| node.label().map(str::to_owned))
        .collect()
}

#[test]
fn resume_all_starts_what_was_long_out_of_usage_but_nothing_to_look_at_first() {
    let (mut app, cards, ids) = app_with(["stopped", "overdue", "unsure"]);
    let [stopped, overdue, unsure] = ids;
    stopped_by_an_update(&mut app, &[stopped]);
    app.limit_waits_told(vec![
        wait(overdue, LimitWaitState::Overdue),
        wait(unsure, LimitWaitState::Unsure),
        // One another window shows.
        wait(TerminalId::new(), LimitWaitState::Overdue),
    ]);
    assert_eq!(chats(app.overdue_here()), [overdue]);
    assert_eq!(chats(app.unsure_here()), [unsure]);

    let said = texts(&mut app.update_resume_banner(), BANNER);
    for heading in [
        "The update stopped work in 1 chat",
        "1 chat has had its usage back for over a day",
        "Look at 1 chat before you start it again",
    ] {
        assert!(said.iter().any(|text| text == heading), "{said:?}");
    }
    let names = buttons(&app);
    let count = |is: fn(&str) -> bool| names.iter().filter(|name| is(name)).count();
    assert_eq!(
        count(|name| name == "Resume every chat listed"),
        1,
        "{names:?}"
    );
    assert_eq!(
        count(|name| name.starts_with("Resume ")),
        3,
        "all, and each of two: {names:?}"
    );
    assert_eq!(
        count(|name| name.ends_with(" to look at its last messages")),
        1,
        "{names:?}"
    );

    drop(app.update_update_resume(Action::ResumeAll));
    assert_eq!(
        app.update_resume.waits.asking,
        [(overdue, LimitWaitChange::Start)]
    );
    assert!(sent(&app, cards[0]).is_some());
    for card in &cards[1..] {
        assert_eq!(sent(&app, *card), None, "the daemon asks it to go on");
        assert_eq!(held(&app, *card), None);
    }
    assert_eq!(chats(app.overdue_here()), [], "the row goes at once");
    assert_eq!(chats(app.unsure_here()), [unsure]);

    drop(app.limit_waits_changed(Answer {
        chats: vec![overdue],
        refused: Vec::new(),
        waits: Some(vec![wait(unsure, LimitWaitState::Unsure)]),
    }));
    assert!(app.update_resume.waits.asking.is_empty());
    assert_eq!(chats(app.overdue_here()), []);
    assert_eq!(chats(app.unsure_here()), [unsure]);
    assert!(app.status.is_none());
}

/// A conversation is offered once, and never by the update where it is to be
/// looked at first.
#[test]
fn a_conversation_an_update_stopped_too_is_listed_once() {
    let (mut app, _, [overdue, unsure]) = app_with(["overdue", "unsure"]);
    stopped_by_an_update(&mut app, &[overdue, unsure]);
    app.limit_waits_told(vec![
        wait(overdue, LimitWaitState::Overdue),
        wait(unsure, LimitWaitState::Unsure),
    ]);
    let offered: Vec<_> = app.offered_here().map(|outcome| outcome.work.id).collect();
    assert_eq!(offered, [overdue]);
    assert_eq!(chats(app.overdue_here()), []);
    assert_eq!(chats(app.unsure_here()), [unsure]);

    drop(app.update_update_resume(Action::ResumeAll));
    assert_eq!(chats(app.overdue_here()), [], "one press resumes it");
    assert!(app.update_resume.waits.asking.is_empty());
    assert_eq!(chats(app.unsure_here()), [unsure]);
}

#[test]
fn dismissing_a_conversation_an_update_stopped_too_takes_one_press() {
    let (mut app, _, [overdue]) = app_with(["overdue"]);
    stopped_by_an_update(&mut app, &[overdue]);
    app.limit_waits_told(vec![wait(overdue, LimitWaitState::Overdue)]);
    drop(app.update_update_resume(Action::Dismiss));
    assert_eq!(
        app.update_resume.waits.asking,
        [(overdue, LimitWaitChange::Stop)]
    );
    assert!(buttons(&app).is_empty());
}

#[test]
fn what_is_dismissed_stays_stopped() {
    let (mut app, _, [overdue, unsure]) = app_with(["overdue", "unsure"]);
    app.limit_waits_told(vec![
        wait(overdue, LimitWaitState::Overdue),
        wait(unsure, LimitWaitState::Unsure),
    ]);
    drop(app.update_update_resume(Action::Dismiss));
    assert_eq!(
        app.update_resume.waits.asking,
        [(overdue, LimitWaitChange::Stop)]
    );
    drop(app.update_update_resume(Action::DismissUnsure));
    assert_eq!(
        app.update_resume.waits.asking[1..],
        [(unsure, LimitWaitChange::Stop)]
    );
    assert!(buttons(&app).is_empty());
}

/// One the daemon refused to start is offered again, with the reason.
#[test]
fn a_conversation_that_was_not_started_stays_offered() {
    let (mut app, cards, [first, second]) = app_with(["first", "second"]);
    for card in cards {
        chat_runtime_mut(&mut app, card).hold_followup("next task".into());
    }
    app.limit_waits_told(
        [first, second]
            .map(|chat| wait(chat, LimitWaitState::Overdue))
            .into(),
    );
    drop(app.update_update_resume(Action::ResumeAll));
    drop(app.dispatch_followups_held_for_update());
    for card in cards {
        assert_eq!(sent(&app, card), None, "the stopped turn goes first");
    }
    let why = "The daemon is not ready.";
    drop(app.limit_waits_changed(Answer {
        chats: vec![first, second],
        refused: vec![(second, why.into())],
        waits: None,
    }));
    assert_eq!(chats(app.overdue_here()), [second]);
    let notice = app.status.as_ref().map(|notice| notice.message.clone());
    let expected = format!("{} wasn’t resumed. {why}", app.resting_label(second));
    assert_eq!(notice, Some(expected));
    // Only where no turn comes does what is queued go by itself.
    assert_eq!(sent(&app, cards[0]), None);
    assert!(sent(&app, cards[1]).is_some());
}

/// What a pane hears of its own chat counts here too.
#[test]
fn a_panes_own_answer_updates_the_offer() {
    let (mut app, _, [chat]) = app_with(["chat"]);
    app.limit_wait_told(chat, Some(wait(chat, LimitWaitState::Overdue)));
    assert_eq!(chats(app.overdue_here()), [chat]);
    app.limit_wait_told(chat, Some(wait(chat, LimitWaitState::Unsure)));
    assert_eq!(chats(app.overdue_here()), []);
    assert_eq!(chats(app.unsure_here()), [chat]);
    app.limit_wait_told(chat, Some(wait(chat, LimitWaitState::Waiting)));
    assert_eq!(chats(app.unsure_here()), []);
    assert!(buttons(&app).is_empty());
}

/// A chat reopened by a restart hasn't hit its limit again, but its row still
/// says that it waits.
#[test]
fn a_row_says_that_a_reopened_chat_waits_for_usage() {
    let (mut app, [card], [chat]) = app_with(["chat"]);
    let soon = crate::chat::now_ms().unwrap() + 3_600_000;
    let waiting = LimitWaitView {
        until_ms: Some(soon),
        back: false,
        ..wait(chat, LimitWaitState::Waiting)
    };
    assert!(app.window_facts().is_empty());
    app.limit_waits_told(vec![waiting.clone()]);
    let facts = app.window_facts();
    let fact = &facts[&card];
    assert_eq!(fact.kind, crate::sidebar::OUT_OF_USAGE);
    assert!(fact.words.starts_with("Out of usage until "), "{fact:?}");
    // It went on, or the person stopped it.
    app.limit_waits_told(Vec::new());
    assert!(app.window_facts().is_empty());
    app.limit_wait_told(chat, Some(waiting));
    assert!(app.window_facts().contains_key(&card));
    app.limit_wait_told(chat, Some(wait(chat, LimitWaitState::Overdue)));
    assert!(app.window_facts().is_empty());
}

/// The wait is left out while a turn runs. The agent's report that it works
/// can come before the turn does, and then nothing else changes with the turn.
#[test]
fn a_turn_that_begins_or_ends_changes_what_the_row_says_of_the_wait() {
    use crate::{
        agent::ActivityState,
        app::{chat_ui::Action, projection_oracle::disable_settling},
        chat::{Snapshot, client::Wake},
    };
    let (mut app, [card], [chat]) = app_with(["chat"]);
    let runtime = chat_runtime_mut(&mut app, card);
    let (target, handle) = (runtime.target, runtime.handle().unwrap().clone());
    let shown = |busy, generation| Snapshot {
        session_id: Some("chat".into()),
        ready: true,
        busy,
        generation,
        ..Snapshot::default()
    };
    crate::app::chat_ui::show_chat_snapshot_for_test(&mut app, card, shown(false, 1));
    handle.observe_activity_for_test(ActivityState::Working);
    drop(app.update(Message::ChatUi(Action::Wake(target, Wake::Activity))));
    app.limit_waits_told(vec![wait(chat, LimitWaitState::Waiting)]);
    drop(app.project_workspace(false));
    disable_settling();
    let waits = |app: &Cagents| {
        app.sidebar_state
            .row_unfinished(crate::sidebar::ChatRow::Card(card))
            .is_some()
    };
    assert!(waits(&app));
    for (busy, generation) in [(true, 2), (false, 3)] {
        handle.publish_snapshot_for_test(shown(busy, generation));
        drop(app.update(Message::ChatUi(Action::Wake(target, Wake::Changed))));
        assert_eq!(waits(&app), !busy);
    }
}

/// A chat off screen isn't sent its turns, only what its agent does. The
/// candidates say the same of it as its row.
#[test]
fn a_turn_off_screen_changes_what_is_said_of_the_wait() {
    use crate::{
        agent::ActivityState,
        app::{chat_ui::Action, projection_oracle::disable_settling},
        candidates_ui::Halt,
        chat::{Snapshot, client::Wake},
        work_ui::Layout,
    };
    for turn_ran in [false, true] {
        let (mut app, [card], [chat]) = app_with(["chat"]);
        app.settings.candidates_enabled = true;
        drop(app.update_work_ui(crate::work_ui::Action::Layout(Layout::Candidates)));
        let snapshot = Snapshot {
            session_id: Some("chat".into()),
            ready: true,
            busy: turn_ran,
            generation: 1,
            ..Snapshot::default()
        };
        crate::app::chat_ui::show_chat_snapshot_for_test(&mut app, card, snapshot);
        let runtime = chat_runtime_mut(&mut app, card);
        let _ = runtime.set_visible(false);
        let (target, handle) = (runtime.target, runtime.handle().unwrap().clone());
        app.limit_waits_told(vec![wait(chat, LimitWaitState::Waiting)]);
        drop(app.project_workspace(false));
        disable_settling();
        for (state, waits) in [
            (ActivityState::Working, false),
            (ActivityState::Idle, true),
            (ActivityState::Approval, false),
            (ActivityState::LeftRunning, true),
        ] {
            handle.observe_activity_for_test(state);
            drop(app.update(Message::ChatUi(Action::Wake(target, Wake::Activity))));
            let row = crate::sidebar::ChatRow::Card(card);
            assert_eq!(
                app.sidebar_state.row_unfinished(row).is_some(),
                waits,
                "{state:?}, turn_ran: {turn_ran}"
            );
            assert_eq!(
                matches!(
                    app.candidates_ui.halted().get(&chat),
                    Some(Halt::OutOfUsage(_))
                ),
                waits,
                "{state:?}, turn_ran: {turn_ran}"
            );
        }
    }
}

#[test]
fn a_notice_names_every_conversation_that_was_not_started() {
    let labels = ["login", "ci", "notes"].map(str::to_owned);
    assert_eq!(
        not_started_notice(&labels[..1], "Try later."),
        "login wasn’t resumed. Try later."
    );
    assert_eq!(
        not_started_notice(&labels, "Try later."),
        "login, ci and notes weren’t resumed. Try later."
    );
}
