use super::{
    super::{
        test_support::{a11y_nodes, laid_out},
        tests::{chat_runtime, limited_automatic_chat, report_codex_quota},
    },
    *,
};
use account::routing::Hold;

fn keep_account(app: &mut Cagents, target: Target) {
    let recipe = &mut app.chat_runtime_mut(target).unwrap().session.launch.recipe;
    Hold::Pinned.record(recipe);
}

/// The daemon's refusal, which leaves the chat as it was.
fn refused(why: &str) -> NoAnswer {
    NoAnswer {
        why: why.into(),
        may_have_moved: false,
    }
}

/// The names of the buttons in `element`.
fn buttons(mut element: Element<'_, Message>) -> Vec<String> {
    let renderer = crate::app::tests::headless_renderer();
    let (tree, node) = laid_out(&mut element, &renderer, iced::Size::new(600.0, 800.0));
    let accessible = element.as_widget().a11y_nodes(
        iced::advanced::Layout::new(&node),
        &tree,
        iced::mouse::Cursor::Unavailable,
    );
    a11y_nodes(&accessible)
        .map(iced_accessibility::A11yNode::node)
        .filter(|node| node.role() == iced_accessibility::accesskit::Role::Button)
        .map(|node| node.label().unwrap_or_default().to_owned())
        .collect()
}

/// The buttons of the control and its open list.
fn labels(app: &Cagents, target: Target) -> Vec<String> {
    let Some(offer) = app.accounts_to_continue_on(chat_runtime(app, target.card)) else {
        return Vec::new();
    };
    let mut labels = buttons(offer.button(target, true, true));
    labels.extend(offer.list(target, true).into_iter().flat_map(buttons));
    labels
}

fn others(app: &Cagents) -> Vec<(AccountId, String)> {
    let system = Account::system(Provider::Codex).id();
    app.automation_account_choices()
        .into_iter()
        .filter(|choice| choice.provider == Provider::Codex && choice.id != system)
        .map(|choice| {
            let label = app.account_label(&choice.id).unwrap();
            (choice.id, label)
        })
        .collect()
}

/// A chat that keeps its account offers the move cagents doesn't make by
/// itself, and says how it ended where the chat doesn't.
#[test]
fn a_chat_that_keeps_its_account_can_continue_on_another() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (card, target) = limited_automatic_chat(&mut app, "");
    let (other, label) = others(&app).remove(0);
    assert!(labels(&app, target).is_empty(), "cagents moves this one");

    keep_account(&mut app, target);
    let offered = vec![format!("Continue on {label}")];
    assert_eq!(labels(&app, target), offered);

    let system = Account::system(Provider::Codex).id();
    drop(app.handle_chat_ui(Action::ContinueOn(target, system)));
    assert!(
        app.chat_ui.continuing_on.is_empty(),
        "only what is offered is asked for"
    );
    drop(app.handle_chat_ui(Action::ContinueOn(target, other.clone())));
    let going = app.chat_ui.continuing_on.get(&card);
    assert_eq!(going.map(|going| &going.account), Some(&other));
    assert_eq!(labels(&app, target), [format!("Continuing on {label}…")]);

    let refusal = "That account has no usage left right now.";
    drop(app.handle_chat_ui(Action::ContinuedOn(card, Err(refused(refusal)))));
    assert_eq!(chat_runtime(&app, card).composer_note(), Some(refusal));
    assert_eq!(labels(&app, target), offered, "it can be asked for again");

    // The process the chat came back in can be replaced once more, in a pane
    // that starts anew.
    let session = chat_runtime(&app, card).session.clone();
    app.await_shared_chat_admission(card, session.clone());
    app.settle_composer_notes();
    assert_eq!(chat_runtime(&app, card).composer_note(), Some(refusal));
    app.chat_runtime_mut(chat_runtime(&app, card).target)
        .unwrap()
        .replace_draft(text_editor::Content::with_text("Something else"));
    app.settle_composer_notes();
    assert!(app.chat_ui.move_notes.is_empty(), "answered");
    app.await_shared_chat_admission(card, session);
    assert_eq!(chat_runtime(&app, card).composer_note(), None);
}

/// A move that something else came before says that the chat stays, unless the
/// person took it back.
#[test]
fn a_move_that_did_not_begin_says_so_unless_it_was_cancelled() {
    for cancelling in [false, true] {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let (card, target) = limited_automatic_chat(&mut app, "");
        keep_account(&mut app, target);
        let (other, _) = others(&app).remove(0);
        drop(app.handle_chat_ui(Action::ContinueOn(target, other)));
        app.chat_ui.continuing_on.get_mut(&card).unwrap().cancelling = cancelling;
        let reply = ChatContinueOnReply::Withdrawn { moved: false };
        drop(app.handle_chat_ui(Action::ContinuedOn(card, Ok(reply))));
        assert_eq!(
            chat_runtime(&app, card).composer_note(),
            (!cancelling).then_some(STAYS)
        );
    }
}

/// An answer comes once, so what is open over the chat, or an update being
/// prepared, holds what the person does there and never the answer.
#[test]
fn how_a_move_ended_is_heard_whatever_is_open() {
    let open: [fn(&mut Cagents, CardId); 4] = [
        |app, _| app.settings_ui.reset_confirm = true,
        |app, _| drop(app.update_chrome(chrome_ui::Action::ToggleNewTab)),
        |app, card| drop(app.update_chrome(chrome_ui::Action::Rename(card))),
        |app, _| app.window_exit.update_prepared = true,
    ];
    for open in open {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let (card, target) = limited_automatic_chat(&mut app, "Kept");
        keep_account(&mut app, target);
        let (other, _) = others(&app).remove(0);
        drop(app.handle_chat_ui(Action::ContinueOn(target, other)));
        open(&mut app, card);
        let covered = (app.modal_is_open(), app.chrome_ui.is_open());

        let typed = text_editor::Action::Edit(text_editor::Edit::Insert('x'));
        drop(app.update(Message::ChatUi(Action::Composer(target, typed))));
        assert_eq!(chat_runtime(&app, card).composer.text().trim_end(), "Kept");

        let reply = ChatContinueOnReply::Withdrawn { moved: false };
        drop(app.update(Message::ChatUi(Action::ContinuedOn(card, Ok(reply)))));
        assert!(app.chat_ui.continuing_on.is_empty());
        assert_eq!(chat_runtime(&app, card).composer_note(), Some(STAYS));
        assert_eq!(
            (app.modal_is_open(), app.chrome_ui.is_open()),
            covered,
            "what was open stays open"
        );
    }
}

/// A chat between two processes has no composer to say it at. It waits for
/// one, rather than being said of whichever chat is in front.
#[test]
fn how_a_move_ended_waits_for_its_own_chat() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (card, target) = limited_automatic_chat(&mut app, "");
    keep_account(&mut app, target);
    let (other, label) = others(&app).remove(0);
    drop(app.handle_chat_ui(Action::ContinueOn(target, other)));
    let session = chat_runtime(&app, card).session.clone();
    app.cards.insert(card, CardRuntime::Loading);
    let reply = ChatContinueOnReply::Withdrawn { moved: true };
    drop(app.handle_chat_ui(Action::ContinuedOn(card, Ok(reply))));
    assert!(app.status.is_none());

    app.await_shared_chat_admission(card, session);
    app.settle_composer_notes();
    let moved = format!("This chat is on {label} now. It wasn't asked to go on.");
    assert_eq!(
        chat_runtime(&app, card).composer_note(),
        Some(moved.as_str())
    );
}

/// A chat that did move says so where it doesn't have the message to go on
/// with.
#[test]
fn a_chat_that_moved_without_its_message_asks_for_it_again() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (card, target) = limited_automatic_chat(&mut app, "");
    keep_account(&mut app, target);
    let (other, label) = others(&app).remove(0);
    app.chat_ui.continuing_on.insert(
        card,
        Continuing {
            account: other.clone(),
            refused: Refused::default(),
            cancelling: false,
        },
    );
    let reply = ChatContinueOnReply::Moved(Unsaved {
        known: LastMessage::Missing,
        messages: Vec::new(),
    });
    drop(app.handle_chat_ui(Action::ContinuedOn(card, Ok(reply))));
    let moved = format!("This chat is on {label} now. Send your message again to go on.");
    assert_eq!(
        chat_runtime(&app, card).composer_note(),
        Some(moved.as_str())
    );

    report_codex_quota(&mut app, &other, false);
    assert!(labels(&app, target).is_empty(), "no account has usage left");
}

#[test]
fn several_accounts_are_chosen_from_a_list() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (_, target) = limited_automatic_chat(&mut app, "");
    let third = app.account_ui.add_managed_fixture(Provider::Codex, 106);
    report_codex_quota(&mut app, &third, true);
    keep_account(&mut app, target);
    assert_eq!(labels(&app, target), ["Choose another account"]);
    drop(app.handle_chat_ui(Action::ToggleContinueOn(target)));
    let open = labels(&app, target);
    assert_eq!(open.len(), 3, "{open:?}");
    for (_, label) in others(&app) {
        assert!(
            open.iter()
                .any(|shown| shown.starts_with(&format!("Continue on {label}"))),
            "{label} in {open:?}"
        );
    }
}
