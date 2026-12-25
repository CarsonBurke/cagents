//! An expired Claude sign-in, from the failure to the message sent again.
use super::super::blocked_recovery_tests::buttons;
use super::super::test_support::{announced, bring_in_sight};
use super::super::tests::{
    chat_runtime, history_app_for, item, presentation_text, publish, report_codex_quota, republish,
    text, visible_text,
};
use super::*;
use crate::{
    account::UsageStatus,
    app::terminal_close::CompletedCloseOutcome,
    terminal_ipc::named::{ChatContinueOnReply, LastMessage, Unsaved},
};
use continue_on::NoAnswer;

const EXPIRED: &str = "Failed to authenticate: this login reached its time limit and cannot be renewed. Run `claude auth login` to sign in again";

fn asked(id: &str, body: &str) -> Arc<chat::Item> {
    item(format!("{id}:0"), chat::Role::User, text(body))
}

fn refused(id: &str) -> Arc<chat::Item> {
    let mut said = (*item(id, chat::Role::Assistant, text(EXPIRED))).clone();
    assert!(chat::failure::mark_provider_error(
        Provider::Claude,
        &mut said
    ));
    Arc::new(said)
}

fn report() -> String {
    chat::failure::claude_error_report("authentication_failed", EXPIRED)
}

/// A live Claude chat whose only message was refused for its sign-in, with
/// its account read as signed out for it.
fn expired() -> (
    Cagents,
    CardId,
    Target,
    Arc<ClientHandle>,
    account::AccountId,
) {
    let (mut app, card, target, handle) = history_app_for(Provider::Claude);
    // No other window shows a pane, which closing one waits to know.
    app.shared_views.registry_unavailable = true;
    // Only a chat on screen asks whether its sign-in works again.
    app.workspace.resize_viewport(1_600.0);
    assert_eq!(
        app.workspace.visibility(card),
        Some(VisibilityClass::Visible)
    );
    publish(&mut app, target, &handle, |snapshot| {
        snapshot.has_earlier = false;
        snapshot.turn_generation = 1;
        snapshot.items = vec![asked("ask", "Tidy the notes"), refused("refused")];
        snapshot.error = Some(report());
        snapshot.finished_at = chat::now_ms();
    });
    let id = Account::system(Provider::Claude).id();
    drop(app.check_signed_in_chats());
    read(&mut app, &id, UsageStatus::NeedsLogin);
    (app, card, target, handle, id)
}

/// Settles a reading of the account, as `App::update` ends one.
fn read(app: &mut Cagents, id: &account::AccountId, status: UsageStatus) {
    let read = app.account_ui.reading_for_test(id, status);
    drop(app.update(Message::AccountUi(read)));
}

/// Whether the chat's provider is being asked if the sign-in works.
fn checking(app: &Cagents, card: CardId) -> bool {
    let check = Command::ResumeAfterLogin {
        failure: report(),
        expected: app.expected_account_login(&Account::system(Provider::Claude)),
    };
    chat_runtime(app, card).commands.repeats(&check)
}

/// Answers the question [`checking`] says is on its way.
fn check_answered(app: &mut Cagents, card: CardId, target: Target, result: Result<(), String>) {
    assert!(checking(app, card));
    let command = chat_runtime(app, card).next_command_for_test();
    drop(app.update(Message::ChatUi(Action::CommandFinished(
        target,
        command,
        result.map_err(Into::into),
    ))));
}

/// Whether the notice of an unanswered message offers to send it again. The
/// transcript it stands in exposes nothing until it has been revealed.
fn offers_to_send_again(app: &Cagents, card: CardId) -> bool {
    use super::super::test_support::{button_bounds, laid_out};
    let mut notice = chat_runtime(app, card).unanswered_notice().unwrap();
    let renderer = crate::app::tests::headless_renderer();
    let (tree, node) = laid_out(&mut notice, &renderer, iced::Size::new(640.0, 400.0));
    let nodes = notice.as_widget().a11y_nodes(
        iced::advanced::Layout::new(&node),
        &tree,
        iced::mouse::Cursor::Unavailable,
    );
    button_bounds(&nodes, "Send again").is_some()
}

fn labels(app: &Cagents, card: CardId) -> Vec<String> {
    buttons(app, card)
        .into_iter()
        .map(|(label, _)| label)
        .collect()
}

#[test]
fn an_expired_sign_in_is_said_once_in_plain_words() {
    let (app, card, ..) = expired();
    let shown = visible_text(&app, card);
    let said = shown.join("\n");
    assert_eq!(said.matches("Claude sign-in expired").count(), 1, "{said}");
    assert!(!said.contains("claude auth login"), "{said}");
    assert!(!said.contains("Finished"), "{said}");
    let labels = labels(&app, card);
    assert!(labels.iter().any(|label| label == "Sign in again"));
    for absent in ["Resume chat", "Open Accounts", "Send again"] {
        assert!(!labels.iter().any(|label| label == absent), "{absent}");
    }
}

#[test]
fn a_confirmed_sign_in_is_checked_once_and_never_sends_the_message() {
    let (mut app, card, target, _, id) = expired();
    assert!(!checking(&app, card));
    read(&mut app, &id, UsageStatus::Ok);
    assert!(checking(&app, card));
    assert_eq!(chat_runtime(&app, card).commands.outgoing().count(), 0);

    // The check fails, and reading the same sign-in again asks nothing.
    check_answered(&mut app, card, target, Ok(()));
    read(&mut app, &id, UsageStatus::Ok);
    assert!(!checking(&app, card));
    // A new sign-in is another reason to.
    read(&mut app, &id, UsageStatus::NeedsLogin);
    read(&mut app, &id, UsageStatus::Ok);
    assert!(checking(&app, card));
}

/// Another window can mend the conversation first, which refuses this one's.
#[test]
fn a_refused_automatic_check_says_nothing_and_leaves_the_reader_a_way_on() {
    let (mut app, card, target, _, id) = expired();
    read(&mut app, &id, UsageStatus::Ok);
    let notes = chat_runtime(&app, card).failures.len();
    let refusal = "The sign-in failure changed or the chat is no longer idle";
    check_answered(&mut app, card, target, Err(refusal.into()));
    let runtime = chat_runtime(&app, card);
    assert_eq!(runtime.failures.len(), notes);
    assert_eq!(runtime.error, None);
    assert!(
        labels(&app, card)
            .iter()
            .any(|label| label == "Resume chat")
    );
}

#[test]
fn the_message_is_sent_again_with_one_press_after_signing_in() {
    let (mut app, card, target, handle, id) = expired();
    drop(app.handle_chat_ui(Action::SendUnanswered(target)));
    assert_eq!(chat_runtime(&app, card).commands.outgoing().count(), 0);
    // An account read as signed out would have the message go elsewhere.
    read(&mut app, &id, UsageStatus::Ok);
    check_answered(&mut app, card, target, Ok(()));
    publish(&mut app, target, &handle, |snapshot| snapshot.error = None);

    let said = visible_text(&app, card).join("\n");
    assert!(
        said.contains("Signed in. Your last message wasn't answered."),
        "{said}"
    );
    assert!(!said.contains("Sign in again"), "{said}");
    assert!(!said.contains("Finished"), "{said}");
    assert!(offers_to_send_again(&app, card));

    // A draft is the reader's: it is not set aside for the old message.
    app.chat_runtime_mut(target)
        .unwrap()
        .replace_draft(text_editor::Content::with_text("Something else"));
    assert!(!offers_to_send_again(&app, card));
    drop(app.handle_chat_ui(Action::SendUnanswered(target)));
    assert_eq!(
        chat_runtime(&app, card).composer.text().trim(),
        "Something else"
    );
    app.chat_runtime_mut(target)
        .unwrap()
        .replace_draft(text_editor::Content::new());

    // So is a file that still waits for its device.
    app.leave_attachment_unsent(card);
    assert!(!offers_to_send_again(&app, card));
    drop(app.handle_chat_ui(Action::SendUnanswered(target)));
    assert_eq!(chat_runtime(&app, card).commands.outgoing().count(), 0);
    drop(app.handle_chat_ui(Action::DiscardUnsentAttachments(target)));

    drop(app.handle_chat_ui(Action::SendUnanswered(target)));
    let runtime = chat_runtime(&app, card);
    let sent: Vec<_> = runtime
        .commands
        .outgoing()
        .map(|outgoing| outgoing.prompt.text().to_owned())
        .collect();
    assert_eq!(sent, ["Tidy the notes"], "{:?}", runtime.composer_note());
    assert!(runtime.composer_is_untouched());
    assert_eq!(runtime.unanswered(), None);
}

/// Someone who can't see the card hears the sign-in expire, then that it works,
/// and then what is left to do, with nothing of the old words in between.
#[test]
fn a_sign_in_is_heard_to_expire_and_then_to_work() {
    let (mut app, card, target, handle, id) = expired();
    bring_in_sight(&mut app, target);
    let hears = |app: &Cagents, words: &str| {
        announced(app, card)
            .iter()
            .filter(|said| said.contains(words))
            .count()
    };
    assert_eq!(hears(&app, "sign-in expired"), 0, "it was so already");
    publish(&mut app, target, &handle, |snapshot| {
        snapshot.turn_generation = 2;
        snapshot.busy = true;
        snapshot.error = None;
        snapshot
            .items
            .push(asked("again", "Tidy the notes, please"));
    });
    assert_eq!(hears(&app, "sign-in expired"), 0);
    publish(&mut app, target, &handle, |snapshot| {
        snapshot.busy = false;
        snapshot.items.push(refused("refused-again"));
        snapshot.error = Some(report());
        snapshot.finished_at = chat::now_ms();
    });
    assert_eq!(hears(&app, "sign-in expired"), 1);
    drop(app.check_signed_in_chats());
    read(&mut app, &id, UsageStatus::NeedsLogin);
    assert_eq!(hears(&app, "sign-in expired"), 1);

    read(&mut app, &id, UsageStatus::Ok);
    assert!(checking(&app, card));
    assert_eq!(hears(&app, "Signed in · "), 1);
    assert_eq!(hears(&app, "sign-in expired"), 0);
    // The agent has taken the question, and answers it later.
    check_answered(&mut app, card, target, Ok(()));
    assert_eq!(hears(&app, "sign-in expired"), 0);
    publish(&mut app, target, &handle, |snapshot| snapshot.error = None);
    assert_eq!(hears(&app, "Your last message wasn't answered."), 1);
    assert_eq!(hears(&app, "Signed in"), 0, "that was heard");
}

/// Signing in puts the keyboard on Send again, so this is where Enter leads.
#[test]
fn a_key_that_sends_it_again_leaves_the_keyboard_in_the_message_box() {
    let (mut app, card, target, handle, id) = expired();
    read(&mut app, &id, UsageStatus::Ok);
    check_answered(&mut app, card, target, Ok(()));
    publish(&mut app, target, &handle, |snapshot| snapshot.error = None);
    let sent = app.handle_chat_ui(Action::SendUnanswered(target));
    assert!(chat_runtime(&app, card).composer_keys_rest());
    let composer = card_control_id(card, "chat-composer");
    assert!(crate::app::tests::task_focuses(sent, &composer).0);
}

#[test]
fn a_reopened_chat_knows_its_message_was_not_answered() {
    let (mut app, card, target, handle) = history_app_for(Provider::Claude);
    let mut show = |items: Vec<Arc<chat::Item>>| {
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.has_earlier = false;
            snapshot.items = items;
        });
        chat_runtime(&app, card).unanswered()
    };
    use unanswered::Unanswered::{Unfinished, Untouched};
    let ask = || asked("ask", "Tidy the notes");
    assert_eq!(show(vec![ask(), refused("refused")]), Some(Untouched));
    // Work came first: it is not repeated.
    assert_eq!(
        show(vec![
            ask(),
            presentation_text("work", "I renamed the file."),
            refused("refused")
        ]),
        Some(Unfinished)
    );
    // Answered since, or a failure of another kind.
    assert_eq!(
        show(vec![
            ask(),
            refused("refused"),
            presentation_text("work", "Done.")
        ]),
        None
    );
    assert_eq!(show(vec![ask()]), None);
    // Sent into work already under way, which it doesn't answer for.
    let steer = item(
        "more:0",
        chat::Role::User,
        ItemContent::Text {
            text: "And sort them".into(),
            thinking: false,
            phase: chat::Phase::Steer,
        },
    );
    assert_eq!(
        show(vec![
            ask(),
            presentation_text("work", "I renamed the file."),
            steer,
            refused("refused")
        ]),
        Some(Unfinished)
    );
    // An agent that quotes the words was not refused.
    assert_eq!(show(vec![ask(), presentation_text("quote", EXPIRED)]), None);
}

/// A message can be refused before it reaches the conversation. The turn
/// before it was answered, and must not read as cut short.
#[test]
fn a_message_that_never_reached_the_chat_leaves_the_turn_before_it_answered() {
    let (mut app, card, target, handle) = history_app_for(Provider::Codex);
    let error = "Your access token could not be refreshed. Please log out and sign in again.";
    assert!(chat::requires_sign_in(Provider::Codex, error));
    publish(&mut app, target, &handle, |snapshot| {
        snapshot.has_earlier = false;
        snapshot.turn_generation = 1;
        snapshot.items = vec![
            asked("ask", "Tidy the notes"),
            presentation_text("work", "Done."),
        ];
        snapshot.error = Some(error.into());
    });
    publish(&mut app, target, &handle, |snapshot| snapshot.error = None);
    let runtime = chat_runtime(&app, card);
    assert_eq!(runtime.signed_in_turn, Some(1));
    assert_eq!(runtime.unanswered(), None);
}

/// Presses "Sign in again" in `target` and opens the terminal it runs in,
/// as finding the provider's program does, answering its card.
fn open_sign_in(app: &mut Cagents, target: Target, id: &account::AccountId) -> CardId {
    let account = Account::system(Provider::Claude);
    drop(app.update(Message::ChatUi(Action::SignIn(target, account))));
    let owner = app.account_ui.probe_owner(id).unwrap();
    drop(
        app.update(Message::AccountUi(account_ui::Action::LoginReady {
            owner,
            id: id.clone(),
            provider: Provider::Claude,
            device: false,
            program: Ok(("/tools/claude".into(), None)),
        })),
    );
    let sign_in = app.workspace.focused().unwrap();
    assert_eq!(app.card_signs_in_to(sign_in), Some(Provider::Claude));
    sign_in
}

/// Ends the terminal `sign_in` runs in, and what the window then does.
fn end_sign_in(app: &mut Cagents, sign_in: CardId, code: u32) {
    // It started before it ended. A close still waiting for the start would
    // begin over instead of taking the tab.
    drop(app.finish_terminal_start(sign_in));
    assert!(!app.pending_terminal_spawn(sign_in));
    app.retire_ended_terminal(sign_in, code, None, false);
    let taken_up = app.sync_sign_ins().units();
    assert_eq!(
        taken_up,
        usize::from(code == 0),
        "only one that worked is taken up"
    );
    assert_eq!(app.sync_sign_ins().units(), 0, "and only once");
    if code == 0 {
        drop(
            app.update(Message::AccountUi(account_ui::Action::SignInWorked(
                sign_in,
            ))),
        );
    }
}

fn is_open(app: &Cagents, card: CardId) -> bool {
    app.card_state(card)
        .is_some_and(|state| state.existence.is_open())
        && !app.closes_out_of_sight(card)
        && app
            .workspace
            .pending_close()
            .is_none_or(|close| close.unmounting != card)
}

/// Answers the release that closing `sign_in`'s tab waits for.
fn released(app: &mut Cagents, sign_in: CardId, result: Result<(), String>) {
    release_answered(app, sign_in, result.map(|()| CompletedCloseOutcome::Closed));
}

fn release_answered(
    app: &mut Cagents,
    sign_in: CardId,
    result: Result<CompletedCloseOutcome, String>,
) {
    assert_eq!(
        app.terminal_close_state.completed_release,
        Some(sign_in),
        "the tab is closing"
    );
    let session = app.ended_terminal(sign_in).unwrap().clone();
    drop(app.update(Message::CompletedTerminalClosed {
        card: sign_in,
        session: Box::new(session),
        allow_active: false,
        result: result.map(Box::new),
    }));
}

fn offers_relaunch(app: &Cagents, card: CardId) -> &'static str {
    let session = app.ended_terminal(card).unwrap();
    app.terminal_relaunch(card, session).label()
}

/// Signing in from a chat ends in that chat, with the keyboard on what sends
/// its message again.
#[test]
fn a_finished_sign_in_goes_back_to_the_chat_it_was_started_from() {
    let (mut app, card, target, handle, id) = expired();
    let sign_in = open_sign_in(&mut app, target, &id);
    // Its program names itself and where it runs, which isn't what it's for.
    assert!(!app.apply_reported_title(sign_in, "bash · home".into()));
    assert_eq!(app.card_state(sign_in).unwrap().title, "Sign in to Claude");
    assert_eq!(
        app.workspace.card(sign_in).unwrap().accessible_name,
        "Sign in to Claude"
    );
    assert_eq!(app.card_chrome[&sign_in].title, "Sign in to Claude");

    end_sign_in(&mut app, sign_in, 0);
    assert_eq!(app.workspace.focused(), Some(card));
    released(&mut app, sign_in, Ok(()));
    assert!(!is_open(&app, sign_in));
    assert_eq!(app.workspace.focused(), Some(card));
    assert_eq!(
        app.settle_sign_in_return().units(),
        0,
        "nothing to press yet"
    );

    read(&mut app, &id, UsageStatus::Ok);
    check_answered(&mut app, card, target, Ok(()));
    publish(&mut app, target, &handle, |snapshot| snapshot.error = None);
    assert!(offers_to_send_again(&app, card));
    // Until the transcript has drawn it.
    assert_eq!(app.settle_sign_in_return().units(), 1);
    assert_eq!(app.settle_sign_in_return().units(), 1);
    let shown = account_ui::Action::SendAgainShown(Some(card));
    assert_eq!(app.update_account_ui(shown).units(), 1);
    assert_eq!(app.settle_sign_in_return().units(), 0);
}

/// What the reader began meanwhile keeps the keyboard.
#[test]
fn a_draft_begun_after_signing_in_keeps_the_keyboard() {
    let (mut app, card, target, handle, id) = expired();
    let sign_in = open_sign_in(&mut app, target, &id);
    end_sign_in(&mut app, sign_in, 0);
    app.chat_runtime_mut(target)
        .unwrap()
        .replace_draft(text_editor::Content::with_text("Something else"));
    read(&mut app, &id, UsageStatus::Ok);
    check_answered(&mut app, card, target, Ok(()));
    publish(&mut app, target, &handle, |snapshot| snapshot.error = None);
    assert_eq!(app.settle_sign_in_return().units(), 0);
}

/// A reader who has gone elsewhere isn't fetched back; the tab says that it
/// worked, and leads back when asked to.
#[test]
fn a_sign_in_that_finishes_out_of_view_leaves_the_focus_alone() {
    let (mut app, card, target, _, id) = expired();
    let sign_in = open_sign_in(&mut app, target, &id);
    drop(app.open_utility_card(CardKind::Settings));
    let elsewhere = app.workspace.focused().unwrap();
    assert!(elsewhere != sign_in && elsewhere != card);

    end_sign_in(&mut app, sign_in, 0);
    assert_eq!(app.workspace.focused(), Some(elsewhere));
    assert!(is_open(&app, sign_in));
    assert_eq!(offers_relaunch(&app, sign_in), "Back to chat");
    assert_eq!(
        crate::app::terminal_end_ui::terminal_end_report(app.ended_terminal(sign_in).unwrap())
            .headline,
        "Signed in to Claude"
    );

    drop(app.update(Message::AccountUi(account_ui::Action::LeaveSignIn(sign_in))));
    assert_eq!(app.workspace.focused(), Some(card));
    released(&mut app, sign_in, Ok(()));
    assert!(!is_open(&app, sign_in));
}

/// The chat a sign-in was started from comes back with its tab, if that was
/// closed meanwhile.
#[test]
fn a_finished_sign_in_brings_back_a_chat_without_a_tab() {
    let (mut app, card, target, _, id) = expired();
    let sign_in = open_sign_in(&mut app, target, &id);
    app.sidebar_state.observe_card_update(card);
    assert!(app.put_away(card).is_some());
    assert!(app.workspace.is_hidden(card));

    end_sign_in(&mut app, sign_in, 0);
    drop(app.update(Message::AccountUi(account_ui::Action::LeaveSignIn(sign_in))));
    assert!(!app.workspace.is_hidden(card));
    assert_eq!(app.workspace.focused(), Some(card));
}

/// A sign-in that failed or was called off stays where it is and offers to
/// start over, and leads back to the chat once that works.
#[test]
fn a_sign_in_that_did_not_finish_stays_and_offers_to_start_over() {
    let (mut app, card, target, _, id) = expired();
    let sign_in = open_sign_in(&mut app, target, &id);
    app.status = None;
    end_sign_in(&mut app, sign_in, 1);
    assert_eq!(app.workspace.focused(), Some(sign_in));
    assert!(app.status.is_none(), "its tab already says so");
    assert_eq!(offers_relaunch(&app, sign_in), "Try signing in again");
    assert_eq!(
        crate::app::terminal_end_ui::terminal_end_report(app.ended_terminal(sign_in).unwrap())
            .headline,
        "Signing in to Claude didn't finish"
    );
    assert!(app.sign_in_origin_chat(sign_in) == Some(card));
}

/// Nobody pressed Close, so a tab that can't close yet stays without a
/// question or a notice, and the reader stays in the chat.
#[test]
fn a_finished_sign_in_that_cannot_close_stays_quietly_behind_the_chat() {
    let (mut app, card, target, _, id) = expired();
    let sign_in = open_sign_in(&mut app, target, &id);
    app.status = None;
    app.notices.clear();
    end_sign_in(&mut app, sign_in, 0);
    released(&mut app, sign_in, Err("the daemon went away".into()));
    assert!(is_open(&app, sign_in));
    assert_eq!(crate::app::tests::last_notice(&app), None);
    assert!(!app.terminal_close_dialog_visible());
    assert_eq!(app.workspace.focused(), Some(card));
    assert_eq!(offers_relaunch(&app, sign_in), "Back to chat");
}

/// Between a sign-in that worked and the account's next reading, the chat
/// no longer says that it expired; a reading that disagrees says so again.
#[test]
fn a_chat_says_it_is_checking_until_the_new_sign_in_is_read() {
    let (mut app, card, target, _, id) = expired();
    let sign_in = open_sign_in(&mut app, target, &id);
    end_sign_in(&mut app, sign_in, 0);
    let said = visible_text(&app, card).join("\n");
    assert!(said.contains("Signed in · "), "{said}");
    assert!(!said.contains("expired"), "{said}");

    read(&mut app, &id, UsageStatus::NeedsLogin);
    let said = visible_text(&app, card).join("\n");
    assert!(said.contains("Claude sign-in expired"), "{said}");
}

/// A second sign-in soon after the first, as when that one was for the wrong
/// account, is read as soon as it works too.
#[test]
fn a_second_sign_in_is_read_at_once() {
    let (mut app, _, target, _, id) = expired();
    for _ in 0..2 {
        let sign_in = open_sign_in(&mut app, target, &id);
        assert!(!app.account_ui.is_reading_for_test(&id));
        end_sign_in(&mut app, sign_in, 0);
        assert!(app.account_ui.is_reading_for_test(&id));
        released(&mut app, sign_in, Ok(()));
        // Its tab is gone before the next one opens.
        drop(app.update(Message::CommitClose(sign_in)));
        assert!(!is_open(&app, sign_in));
        read(&mut app, &id, UsageStatus::NeedsLogin);
    }
}

/// A reading that began before the sign-in worked may still say signed out,
/// so the chat waits for the one that follows it.
#[test]
fn a_reading_from_before_the_sign_in_worked_is_not_its_answer() {
    let (mut app, card, target, _, id) = expired();
    let sign_in = open_sign_in(&mut app, target, &id);
    let earlier = app
        .account_ui
        .reading_for_test(&id, UsageStatus::NeedsLogin);
    end_sign_in(&mut app, sign_in, 0);
    drop(app.update(Message::AccountUi(earlier)));
    assert!(
        app.account_ui.is_reading_for_test(&id),
        "another reading follows"
    );
    let said = visible_text(&app, card).join("\n");
    assert!(!said.contains("expired"), "{said}");
}

/// A reader who moves on while the account is read keeps their place.
#[test]
fn going_elsewhere_after_signing_in_ends_the_way_back() {
    let (mut app, card, target, handle, id) = expired();
    let sign_in = open_sign_in(&mut app, target, &id);
    end_sign_in(&mut app, sign_in, 0);
    assert_eq!(app.workspace.focused(), Some(card));
    drop(app.open_utility_card(CardKind::Settings));
    let elsewhere = app.workspace.focused();
    assert_ne!(elsewhere, Some(card));
    assert_eq!(app.settle_sign_in_return().units(), 0);
    read(&mut app, &id, UsageStatus::Ok);
    publish(&mut app, target, &handle, |snapshot| snapshot.error = None);
    assert_eq!(app.settle_sign_in_return().units(), 0);
    assert_eq!(app.workspace.focused(), elsewhere);
}

/// Pressing in the chat, as to write in its empty message box, keeps the
/// keyboard there once the message can be sent again.
#[test]
fn a_press_in_the_chat_after_signing_in_keeps_the_keyboard() {
    let (mut app, card, target, handle, id) = expired();
    let sign_in = open_sign_in(&mut app, target, &id);
    end_sign_in(&mut app, sign_in, 0);
    drop(app.focus_pane_keyboard_after_press(card));
    read(&mut app, &id, UsageStatus::Ok);
    check_answered(&mut app, card, target, Ok(()));
    publish(&mut app, target, &handle, |snapshot| snapshot.error = None);
    assert!(offers_to_send_again(&app, card));
    assert_eq!(app.settle_sign_in_return().units(), 0);
}

/// A sign-in made in another terminal is first found by the conversation. Its
/// message goes out on the account just signed in to, though that was last
/// read as signed out and another account has room.
#[test]
fn a_chat_that_works_again_keeps_its_account_before_that_is_read() {
    let (mut app, card, target, handle, id) = expired();
    let other = app.account_ui.add_managed_fixture(Provider::Claude, 105);
    read(&mut app, &other, UsageStatus::Ok);
    account::routing::Hold::Preferred
        .record(&mut app.chat_runtime_mut(target).unwrap().session.launch.recipe);
    // The failure asks for a check, which a window without focus puts off.
    app.account_ui.check_made_for_test(&id);
    republish(&handle, |snapshot| snapshot.error = None);
    drop(app.update(Message::ChatUi(Action::Wake(target, Wake::Changed))));
    let runtime = chat_runtime(&app, card);
    assert!(runtime.signed_in_at.is_some(), "the chat noticed");
    let launch = &runtime.session.launch;
    assert_eq!(
        app.chat_account(launch.provider, &launch.recipe).as_ref(),
        Some(&id)
    );
    assert!(
        app.account_ui.is_reading_for_test(&id),
        "the account is read again"
    );

    drop(app.handle_chat_ui(Action::SendUnanswered(target)));
    let runtime = chat_runtime(&app, card);
    let sent: Vec<_> = runtime
        .commands
        .outgoing()
        .map(|outgoing| outgoing.prompt.text().to_owned())
        .collect();
    assert_eq!(sent, ["Tidy the notes"], "{:?}", runtime.composer_note());
    assert!(!app.chat_start_pending(card), "it stays where it is");
}

/// A reading of the account that ends without an answer.
fn failed_reading(app: &mut Cagents, id: &account::AccountId) -> account_ui::Action {
    let reading = app.account_ui.begin_probe_for_test(
        id,
        account::schedule::Trigger::Manual,
        chat::now_ms().unwrap(),
    );
    account_ui::Action::ProbeFinished(reading.answered(
        account::probe::Outcome::Failed("It took too long".into()),
        false,
    ))
}

/// Only a reading made since a sign-in worked, and that found something,
/// answers for it: the chat asks its provider once, and then.
#[test]
fn a_reading_that_says_nothing_of_a_new_sign_in_does_not_use_up_its_check() {
    for earlier in [false, true] {
        let (mut app, card, target, _, id) = expired();
        read(&mut app, &id, UsageStatus::Ok);
        check_answered(&mut app, card, target, Ok(()));
        let sign_in = open_sign_in(&mut app, target, &id);
        let reading = if earlier {
            let reading = app.account_ui.reading_for_test(&id, UsageStatus::Ok);
            end_sign_in(&mut app, sign_in, 0);
            reading
        } else {
            end_sign_in(&mut app, sign_in, 0);
            failed_reading(&mut app, &id)
        };
        drop(app.update(Message::AccountUi(reading)));
        assert!(!checking(&app, card), "earlier: {earlier}");
        read(&mut app, &id, UsageStatus::Ok);
        assert!(checking(&app, card), "earlier: {earlier}");
    }
}

/// Adds an account with usage left beside the one that is signed out.
fn another_account(app: &mut Cagents) -> (account::AccountId, String) {
    let other = app.account_ui.add_managed_fixture(Provider::Claude, 105);
    report_codex_quota(app, &other, true);
    let label = app.account_label(&other).unwrap();
    (other, label)
}

fn offers(app: &Cagents, card: CardId, wanted: &str) -> bool {
    labels(app, card).iter().any(|label| label == wanted)
}

/// Signing in isn't the only way on, whether or not the chat keeps its
/// account, and nothing moves until the person says so.
#[test]
fn a_chat_whose_sign_in_expired_can_continue_on_another_account() {
    use account::routing::Hold;

    for hold in [Hold::Pinned, Hold::Preferred] {
        let (mut app, card, target, ..) = expired();
        hold.record(&mut app.chat_runtime_mut(target).unwrap().session.launch.recipe);
        assert!(
            !labels(&app, card)
                .iter()
                .any(|label| label.starts_with("Continue on"))
        );
        let (other, label) = another_account(&mut app);
        let go = format!("Continue on {label}");
        assert!(offers(&app, card, "Sign in again"));
        assert!(offers(&app, card, &go));
        assert!(app.chat_ui.continuing_on.is_empty());

        drop(app.handle_chat_ui(Action::ContinueOn(target, other)));
        assert!(offers(&app, card, &format!("Continuing on {label}…")));
        assert!(!offers(&app, card, &go));
        assert!(!app.chat_ui.continuing_on.is_empty());

        // On its way, it can still be called off.
        assert!(offers(&app, card, "Cancel"));
        let stop = crate::terminal_ipc::named::LimitWaitChange::Stop;
        drop(app.handle_chat_ui(Action::ChangeLimitWait(target, stop)));
        assert!(!offers(&app, card, "Cancel"));
        assert!(offers(&app, card, "Cancelling…"));
    }
}

/// Signed in again, the chat stays on its account, also while nothing says
/// whether that can be used.
#[test]
fn a_chat_signed_in_again_is_not_offered_another_account() {
    let (mut app, card, target, _, id) = expired();
    let (_, label) = another_account(&mut app);
    let go = format!("Continue on {label}");
    assert!(offers(&app, card, &go));

    let sign_in = open_sign_in(&mut app, target, &id);
    end_sign_in(&mut app, sign_in, 0);
    let again = account_ui::Action::ReadSignInAgain {
        id: id.clone(),
        owner: app.account_ui.probe_owner(&id).unwrap(),
    };
    let failed = failed_reading(&mut app, &id);
    drop(app.update(Message::AccountUi(failed)));
    drop(app.update(Message::AccountUi(again)));
    let failed = failed_reading(&mut app, &id);
    drop(app.update(Message::AccountUi(failed)));
    let said = visible_text(&app, card).join("\n");
    assert!(said.contains("couldn't be checked"), "{said}");
    assert!(!said.contains("another account"), "{said}");
    assert!(offers(&app, card, "Resume chat"));
    assert!(!offers(&app, card, &go));
}

/// The chat may be on the other account, with the refused message on screen,
/// before it is asked to go on with it.
#[test]
fn a_message_is_not_sent_again_while_its_chat_moves() {
    let (mut app, card, target, handle, id) = expired();
    let (other, _) = another_account(&mut app);
    drop(app.handle_chat_ui(Action::ContinueOn(target, other)));
    publish(&mut app, target, &handle, |snapshot| snapshot.error = None);
    read(&mut app, &id, UsageStatus::Ok);
    drop(app.card_view(card, true, false));
    assert!(!offers_to_send_again(&app, card));
    drop(app.handle_chat_ui(Action::SendUnanswered(target)));
    assert_eq!(chat_runtime(&app, card).commands.outgoing().count(), 0);

    let reply = ChatContinueOnReply::Withdrawn { moved: false };
    drop(app.handle_chat_ui(Action::ContinuedOn(card, Ok(reply))));
    drop(app.card_view(card, true, false));
    assert!(offers_to_send_again(&app, card));
}

/// What names the messages of [`moving`] in every process of their chat.
const FIRST: &str = "11111111-1111-4111-8111-111111111111";
const SECOND: &str = "22222222-2222-4222-8222-222222222222";

fn unsaved(known: LastMessage, messages: &[&str]) -> Unsaved {
    Unsaved {
        known,
        messages: messages.iter().map(|&id| id.to_owned()).collect(),
    }
}

/// The person asks for the chat to go on elsewhere, and writes `draft` while
/// it moves.
fn moving(draft: &str) -> (Cagents, CardId, Target, Arc<ClientHandle>) {
    moving_with(
        vec![asked(FIRST, "Tidy the notes"), refused("refused")],
        draft,
    )
}

/// [`moving`], where the chat showed `items`.
fn moving_with(
    items: Vec<Arc<chat::Item>>,
    draft: &str,
) -> (Cagents, CardId, Target, Arc<ClientHandle>) {
    let (mut app, card, target, handle, _) = expired();
    publish(&mut app, target, &handle, |snapshot| snapshot.items = items);
    let (other, _) = another_account(&mut app);
    drop(app.handle_chat_ui(Action::ContinueOn(target, other)));
    app.chat_runtime_mut(target)
        .unwrap()
        .replace_draft(text_editor::Content::with_text(draft));
    (app, card, target, handle)
}

/// Its answer to the move arrives.
fn answer(app: &mut Cagents, card: CardId, result: Result<ChatContinueOnReply, NoAnswer>) {
    drop(app.handle_chat_ui(Action::ContinuedOn(card, result)));
}

fn composer(app: &Cagents, card: CardId) -> (String, String) {
    let runtime = chat_runtime(app, card);
    assert_eq!(runtime.commands.outgoing().count(), 0, "nothing is sent");
    (
        runtime.composer.text().trim().to_owned(),
        runtime.composer_note().unwrap_or_default().to_owned(),
    )
}

/// A conversation that may not have the refused message can't go on with it,
/// so the person has it back to send, ahead of what they wrote meanwhile.
#[test]
fn a_message_the_chat_does_not_have_any_more_is_back_in_the_composer() {
    let stayed = |known, why: Option<&str>| ChatContinueOnReply::Stayed {
        unsaved: unsaved(known, &[FIRST]),
        why: why.map(str::to_owned),
    };
    for (reply, says) in [
        (
            ChatContinueOnReply::Moved(unsaved(LastMessage::Missing, &[FIRST])),
            "now. It doesn't have your last message, which is back here to send.",
        ),
        (
            ChatContinueOnReply::Moved(unsaved(LastMessage::Unknown, &[FIRST])),
            "now. It may not have your last message, which is back here. Check before",
        ),
        (
            stayed(LastMessage::Missing, Some("It couldn't move.")),
            "It couldn't move. It doesn't have your last message",
        ),
        (
            stayed(LastMessage::Missing, None),
            "This chat stays on the account it had. It doesn't have your last message",
        ),
    ] {
        for (draft, left) in [
            ("", "Tidy the notes"),
            ("Something else", "Tidy the notes\nSomething else"),
        ] {
            let (mut app, card, ..) = moving(draft);
            answer(&mut app, card, Ok(reply.clone()));
            let (text, note) = composer(&app, card);
            assert_eq!(text, left);
            assert!(note.contains(says), "{note}");
            assert!(app.chat_ui.kept_messages.is_empty());
        }
    }
}

/// Two in a row were refused. What comes back is what the daemon names, in
/// the order it was sent.
#[test]
fn only_the_messages_the_chat_lost_come_back_and_in_order() {
    for (lost, left, says) in [
        (
            &[FIRST, SECOND][..],
            "Tidy the notes\nSort them too\nMore",
            "doesn't have your last messages, which are back here",
        ),
        (
            &[SECOND][..],
            "Sort them too\nMore",
            "doesn't have your last message, which is back here",
        ),
        // The one refused last never showed in the chat, and the ones that
        // did are saved.
        (&[][..], "More", "now. Send your message again to go on."),
    ] {
        let items = vec![
            asked(FIRST, "Tidy the notes"),
            refused("refused"),
            asked(SECOND, "Sort them too"),
            refused("refused again"),
        ];
        let (mut app, card, ..) = moving_with(items, "More");
        let reply = ChatContinueOnReply::Moved(unsaved(LastMessage::Missing, lost));
        answer(&mut app, card, Ok(reply));
        let (text, note) = composer(&app, card);
        assert_eq!(text, left);
        assert!(note.contains(says), "{note}");
    }
}

/// Called off once the chat had moved, it is on the other account all the
/// same.
#[test]
fn a_move_called_off_too_late_says_where_the_chat_is() {
    for (moved, says) in [(true, "It wasn't asked to go on."), (false, "")] {
        let (mut app, card, target, _) = moving("");
        let stop = crate::terminal_ipc::named::LimitWaitChange::Stop;
        drop(app.handle_chat_ui(Action::ChangeLimitWait(target, stop)));
        answer(&mut app, card, Ok(ChatContinueOnReply::Withdrawn { moved }));
        let (text, note) = composer(&app, card);
        assert_eq!(text, "");
        assert_eq!(note.is_empty(), !moved, "{note}");
        assert!(note.ends_with(says), "{note}");
    }
}

/// "Go on" was said before, which doesn't show that the chat has the last one.
#[test]
fn the_same_words_sent_earlier_do_not_stand_for_a_lost_message() {
    let earlier = || {
        vec![
            asked("earlier", "Go on"),
            item("answer", chat::Role::Assistant, text("Done.")),
        ]
    };
    let mut items = earlier();
    items.extend([asked(FIRST, "Go on"), refused("refused")]);
    let (mut app, card, target, handle) = moving_with(items, "");
    let unknown = NoAnswer {
        why: "Couldn't continue this chat on another account.".into(),
        may_have_moved: true,
    };
    answer(&mut app, card, Err(unknown));
    assert_eq!(composer(&app, card).0, "", "the chat still shows both");
    publish(&mut app, target, &handle, |snapshot| {
        snapshot.ready = true;
        snapshot.items = earlier();
        snapshot.error = None;
    });
    drop(app.handle_chat_ui(Action::Wake(target, Wake::Changed)));
    assert_eq!(composer(&app, card).0, "Go on");
}

/// The daemon's own refusal leaves the message where it is, also for a second
/// window that asked for the same move.
#[test]
fn a_refused_move_leaves_the_message_in_the_chat() {
    let (mut app, card, target, handle) = moving("");
    let refusal = NoAnswer {
        why: "This chat is already changing accounts.".into(),
        may_have_moved: false,
    };
    answer(&mut app, card, Err(refusal));
    publish(&mut app, target, &handle, |snapshot| {
        snapshot.items.clear();
        snapshot.error = None;
    });
    drop(app.handle_chat_ui(Action::Wake(target, Wake::Changed)));
    assert_eq!(composer(&app, card).0, "");
}

/// Where the daemon's answer never came, the chat shows whether it still has
/// the message.
#[test]
fn a_message_lost_without_an_answer_comes_back_once_the_chat_shows_that() {
    let unknown = || NoAnswer {
        why: "Couldn't continue this chat on another account.".into(),
        may_have_moved: true,
    };
    for settled in [false, true] {
        let (mut app, card, target, handle) = moving("");
        answer(&mut app, card, Err(unknown()));
        let (text, note) = composer(&app, card);
        assert_eq!((text.as_str(), note), ("", unknown().why));
        assert_eq!(app.chat_ui.kept_messages.len(), 1, "it still shows it");

        publish(&mut app, target, &handle, |snapshot| {
            snapshot.ready = true;
            snapshot.history_loading = true;
            snapshot.items.clear();
            snapshot.error = None;
        });
        drop(app.handle_chat_ui(Action::Wake(target, Wake::Changed)));
        assert_eq!(composer(&app, card).0, "", "nothing is read yet");

        publish(&mut app, target, &handle, |snapshot| {
            snapshot.history_loading = false;
            if settled {
                snapshot.items = vec![asked("ask", "Tidy the notes"), asked("next", "Go on")];
            }
        });
        drop(app.handle_chat_ui(Action::Wake(target, Wake::Changed)));
        assert!(app.chat_ui.kept_messages.is_empty());
        let (text, note) = composer(&app, card);
        if settled {
            assert_eq!(text, "");
        } else {
            assert_eq!(text, "Tidy the notes");
            assert!(note.contains("may not have your last message"), "{note}");
        }
    }
}

/// An account that doesn't answer after a sign-in worked is asked once more.
/// When it still doesn't, the chat says that instead of that the sign-in
/// expired, and offers the one thing that can tell.
#[test]
fn an_account_that_does_not_answer_after_signing_in_is_asked_again_and_then_said_so() {
    let (mut app, card, target, handle, id) = expired();
    let sign_in = open_sign_in(&mut app, target, &id);
    end_sign_in(&mut app, sign_in, 0);
    let failed = failed_reading(&mut app, &id);
    drop(app.update(Message::AccountUi(failed)));
    assert!(!app.account_ui.is_reading_for_test(&id));
    let said = visible_text(&app, card).join("\n");
    assert!(said.contains("Signed in · "), "{said}");
    assert!(said.contains("Checking"), "{said}");

    let again = account_ui::Action::ReadSignInAgain {
        id: id.clone(),
        owner: app.account_ui.probe_owner(&id).unwrap(),
    };
    drop(app.update(Message::AccountUi(again.clone())));
    assert!(app.account_ui.is_reading_for_test(&id), "asked again");
    let failed = failed_reading(&mut app, &id);
    drop(app.update(Message::AccountUi(failed)));
    let said = visible_text(&app, card).join("\n");
    assert!(said.contains("Signed in · "), "{said}");
    assert!(said.contains("couldn't be checked"), "{said}");
    assert!(!said.contains("expired"), "{said}");
    assert!(!said.contains("Checking"), "{said}");
    let offered = labels(&app, card);
    let place = |label: &str| offered.iter().position(|offer| offer == label);
    assert!(place("Resume chat").is_some(), "{offered:?}");
    assert!(place("Resume chat") < place("Sign in again"), "{offered:?}");
    assert!(app.chat_auth_resume_enabled(target));

    // A failure since then is about the new sign-in.
    let since = chat::now_ms().unwrap() + 1;
    let before = chat_runtime(&app, card).snapshot.finished_at;
    publish(&mut app, target, &handle, |snapshot| {
        snapshot.finished_at = Some(since);
    });
    let said = visible_text(&app, card).join("\n");
    assert!(said.contains("Claude sign-in expired"), "{said}");
    publish(&mut app, target, &handle, |snapshot| {
        snapshot.finished_at = before;
    });

    // The account's next reading still mends the chat by itself.
    read(&mut app, &id, UsageStatus::Ok);
    assert!(checking(&app, card));
    // And nothing is left to ask for.
    drop(app.update(Message::AccountUi(again)));
    assert!(!app.account_ui.is_reading_for_test(&id));
}

/// Presses the chat's "Sign in again" after a first sign-in failed there, and
/// has the second one work, up to its own tab being gone.
fn settled_by_another(
    app: &mut Cagents,
    card: CardId,
    target: Target,
    id: &account::AccountId,
) -> CardId {
    let failed = open_sign_in(app, target, id);
    end_sign_in(app, failed, 1);
    drop(app.focus_pane(card));
    let worked = open_sign_in(app, target, id);
    assert_ne!(worked, failed);
    end_sign_in(app, worked, 0);
    released(app, worked, Ok(()));
    drop(app.update(Message::CommitClose(worked)));
    assert!(!is_open(app, worked));
    failed
}

fn footer_headline(app: &Cagents, card: CardId) -> String {
    app.ended_terminal_footer_props(card, app.ended_terminal(card).unwrap(), true)
        .report
        .headline
}

/// The tab of a sign-in that failed has nothing left to offer once another
/// one worked, so it closes too, after the daemon says that nothing in it
/// runs.
#[test]
fn a_failed_sign_in_closes_once_another_one_works() {
    let (mut app, card, target, _, id) = expired();
    let failed = settled_by_another(&mut app, card, target, &id);
    assert!(is_open(&app, failed), "the daemon hasn't answered");
    released(&mut app, failed, Ok(()));
    assert!(!is_open(&app, failed));
    assert_eq!(app.workspace.focused(), Some(card));
}

/// Something may still run in it, or nobody can say: then it stays, says that
/// it is settled, and isn't asked about again.
#[test]
fn a_failed_sign_in_that_may_still_run_something_stays_and_says_it_is_settled() {
    for kept in [
        Ok(CompletedCloseOutcome::SourceChanged),
        Err("the daemon went away".to_owned()),
    ] {
        let (mut app, card, target, _, id) = expired();
        let failed = settled_by_another(&mut app, card, target, &id);
        app.status = None;
        app.notices.clear();
        release_answered(&mut app, failed, kept);
        assert!(is_open(&app, failed));
        assert_eq!(crate::app::tests::last_notice(&app), None);
        assert!(!app.terminal_close_dialog_visible());
        assert_eq!(app.workspace.focused(), Some(card));
        assert_eq!(offers_relaunch(&app, failed), "Back to chat");
        assert_eq!(
            footer_headline(&app, failed),
            "You've since signed in to Claude"
        );
        drop(app.update(Message::AccountUi(account_ui::Action::Tick)));
        assert_eq!(app.terminal_close_state.completed_release, None);

        // Used again, the tab is no longer the sign-in that was settled.
        let CardKind::Terminal(session) = &mut app.card_state_mut(failed).unwrap().kind else {
            panic!("a terminal");
        };
        session.id = TerminalId::new();
        assert_eq!(offers_relaunch(&app, failed), "Try signing in again");
    }
}

/// A tab in front isn't taken from its reader.
#[test]
fn a_failed_sign_in_being_looked_at_stays_and_says_it_is_settled() {
    let (mut app, card, target, _, id) = expired();
    let failed = open_sign_in(&mut app, target, &id);
    end_sign_in(&mut app, failed, 1);
    drop(app.focus_pane(card));
    let worked = open_sign_in(&mut app, target, &id);
    drop(app.focus_pane(failed));
    end_sign_in(&mut app, worked, 0);
    assert_eq!(app.workspace.focused(), Some(failed));
    assert_eq!(app.terminal_close_state.completed_release, None);
    assert!(is_open(&app, failed));
    assert_eq!(offers_relaunch(&app, failed), "Back to chat");
    assert_eq!(
        footer_headline(&app, failed),
        "You've since signed in to Claude"
    );
}

/// In the workspace the chat takes its sign-in's slot back, which takes the
/// sign-in off the strip. The daemon is asked all the same, and only its word
/// that nothing runs closes the pane.
#[test]
fn a_sign_in_whose_slot_the_chat_took_back_closes_only_once_nothing_runs() {
    for (answer, closes) in [
        (Ok(CompletedCloseOutcome::Closed), true),
        (Ok(CompletedCloseOutcome::SourceChanged), false),
        (Err("the daemon went away".to_owned()), false),
    ] {
        let (mut app, card, target, _, id) = expired();
        app.settings
            .set_experiment(crate::settings::Experiment::WorkspaceView, true);
        app.slots_ui.ready = true;
        drop(app.update(Message::Slots(crate::app::slots::Action::Toggle)));
        assert!(app.slots_shown());
        let sign_in = open_sign_in(&mut app, target, &id);
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), [sign_in]);
        app.status = None;
        app.notices.clear();
        end_sign_in(&mut app, sign_in, 0);
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), [card]);
        assert!(is_open(&app, sign_in), "the daemon hasn't answered");
        release_answered(&mut app, sign_in, answer);
        assert_eq!(is_open(&app, sign_in), !closes);
        assert_eq!(crate::app::tests::last_notice(&app), None);
        assert_eq!(app.workspace.focused(), Some(card));
        assert_eq!(app.terminal_close_state.completed_release, None);
    }
}

/// What the shared views hold of a pane isn't known until they answer, so
/// nothing in it is ended meanwhile.
#[test]
fn a_finished_sign_in_stays_while_the_shared_views_have_not_answered() {
    let (mut app, card, target, _, id) = expired();
    let sign_in = open_sign_in(&mut app, target, &id);
    app.status = None;
    app.notices.clear();
    app.shared_views.registry_unavailable = false;
    assert!(app.shared_views_unanswered());
    end_sign_in(&mut app, sign_in, 0);
    assert_eq!(app.workspace.focused(), Some(card));
    assert_eq!(app.terminal_close_state.completed_release, None);
    assert!(is_open(&app, sign_in));
    assert_eq!(crate::app::tests::last_notice(&app), None);
}
