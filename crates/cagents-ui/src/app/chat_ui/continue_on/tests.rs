use super::{
    super::tests::{chat_runtime, limited_automatic_chat, recovery_labels, report_codex_quota},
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

/// What the control and its open list say.
fn labels(app: &Cagents, target: Target) -> Vec<String> {
    let Some(offer) = app.accounts_to_continue_on(chat_runtime(app, target.card)) else {
        return Vec::new();
    };
    let mut labels = recovery_labels(offer.button(target));
    labels.extend(offer.list(target).into_iter().flat_map(recovery_labels));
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
