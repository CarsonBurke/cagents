//! A new conversation starts in the permission mode last chosen for its
//! provider, as it starts on the model last chosen (#6600).
use super::tests::{chat_runtime, draft_chat_for_provider, live_chat_for_provider};
use super::*;

fn choose_mode(app: &mut Cagents, card: CardId, mode: &str) {
    let target = chat_runtime(app, card).target;
    drop(app.update(Message::ChatUi(Action::PermissionMode(target, mode.into()))));
}

/// The mode a draft's composer shows, and the mode its launch will start in.
fn draft_mode(app: &Cagents, card: CardId) -> (Option<String>, Option<String>) {
    let runtime = chat_runtime(app, card);
    assert!(runtime.is_draft());
    let launch = match recipe_permission_mode(
        &runtime.session.launch.recipe,
        runtime.session.launch.provider,
    ) {
        PermissionPreview::Known(mode) => mode,
        PermissionPreview::ReadConfig => None,
    };
    (runtime.snapshot.permission_mode.clone(), launch)
}

fn both(mode: &str) -> (Option<String>, Option<String>) {
    (Some(mode.to_owned()), Some(mode.to_owned()))
}

#[test]
fn a_mode_chosen_in_a_draft_starts_the_next_draft_of_its_provider_only() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let untouched_codex = draft_chat_for_provider(&mut app, Provider::Codex);
    let codex_default = draft_mode(&app, untouched_codex);

    let first = draft_chat_for_provider(&mut app, Provider::Claude);
    choose_mode(&mut app, first, "bypassPermissions");
    assert_eq!(
        app.settings.chat_permission_mode(Provider::Claude),
        Some("bypassPermissions")
    );

    let next = draft_chat_for_provider(&mut app, Provider::Claude);
    assert_ne!(next, first);
    assert_eq!(draft_mode(&app, next), both("bypassPermissions"));

    // Another provider's new drafts keep their own default.
    assert_eq!(app.settings.chat_permission_mode(Provider::Codex), None);
    let codex = draft_chat_for_provider(&mut app, Provider::Codex);
    assert_eq!(draft_mode(&app, codex), codex_default);

    // A later choice replaces the earlier one.
    choose_mode(&mut app, next, "acceptEdits");
    let latest = draft_chat_for_provider(&mut app, Provider::Claude);
    assert_eq!(draft_mode(&app, latest), both("acceptEdits"));
}

#[test]
fn a_mode_chosen_in_a_running_conversation_starts_new_drafts() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = live_chat_for_provider(&mut app, Provider::Codex, Some("remembered-mode"));
    let target = chat_runtime(&app, card).target;
    let snapshot = Arc::make_mut(&mut app.chat_runtime_mut(target).unwrap().snapshot);
    snapshot.ready = true;
    snapshot.capabilities.permission_modes = ["readOnly", "workspaceWrite", "yolo"]
        .map(String::from)
        .to_vec();
    snapshot.permission_mode = Some("workspaceWrite".into());
    choose_mode(&mut app, card, "yolo");
    assert_eq!(
        app.settings.chat_permission_mode(Provider::Codex),
        Some("yolo")
    );

    let draft = draft_chat_for_provider(&mut app, Provider::Codex);
    assert_eq!(draft_mode(&app, draft), both("yolo"));
    assert!(
        chat_runtime(&app, draft)
            .session
            .launch
            .recipe
            .arguments
            .iter()
            .any(|argument| argument == "--yolo")
    );
}

/// Plan mode is taken for one task; leaving it returns to the mode it
/// replaced, so it is never where a new conversation starts.
#[test]
fn plan_mode_is_not_remembered() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = draft_chat_for_provider(&mut app, Provider::Claude);
    choose_mode(&mut app, card, "acceptEdits");
    choose_mode(&mut app, card, PLAN_MODE);
    assert_eq!(draft_mode(&app, card), both(PLAN_MODE));
    assert_eq!(
        app.settings.chat_permission_mode(Provider::Claude),
        Some("acceptEdits")
    );
    let next = draft_chat_for_provider(&mut app, Provider::Claude);
    assert_eq!(draft_mode(&app, next), both("acceptEdits"));
}

#[test]
fn a_remembered_mode_the_provider_does_not_offer_leaves_its_default() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let untouched = draft_chat_for_provider(&mut app, Provider::Claude);
    let default = chat_runtime(&app, untouched).session.launch.recipe.clone();
    let default_mode = draft_mode(&app, untouched);

    for retired in ["retiredMode", "yolo", ""] {
        app.settings
            .chat_permission_modes
            .insert(Provider::Claude.executable().into(), retired.into());
        let card = draft_chat_for_provider(&mut app, Provider::Claude);
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.session.launch.recipe, default, "{retired:?}");
        assert_eq!(draft_mode(&app, card), default_mode, "{retired:?}");
        assert!(runtime.error.is_none());
    }

    // A provider without permission modes starts as it always does.
    app.settings
        .chat_permission_modes
        .insert(Provider::Omp.executable().into(), "yolo".into());
    let mut session = chat_runtime(&app, untouched).session.clone();
    session.launch.provider = Provider::Omp;
    let before = session.clone();
    app.start_in_remembered_permission_mode(&mut session);
    assert_eq!(session, before);
}

/// A draft that already names its mode keeps it: one reopened from what
/// was saved, or moved off to another provider and given that provider's.
#[test]
fn a_draft_with_its_own_mode_keeps_it() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let own = draft_chat_for_provider(&mut app, Provider::Claude);
    choose_mode(&mut app, own, "acceptEdits");
    let other = draft_chat_for_provider(&mut app, Provider::Claude);
    choose_mode(&mut app, other, "bypassPermissions");

    app.chat_forget(own);
    let CardRuntime::Chat(runtime) = app.cards.remove(&own).unwrap() else {
        unreachable!()
    };
    drop(app.open_chat_draft(own, runtime.session.clone()));
    assert_eq!(draft_mode(&app, own), both("acceptEdits"));

    // Moving a draft to another provider starts it as a new draft of that
    // provider would.
    app.settings
        .set_chat_permission_mode(Provider::Codex, "readOnly");
    let target = chat_runtime(&app, other).target;
    drop(app.choose_draft_model(target, Provider::Codex, None));
    assert_eq!(
        chat_runtime(&app, other).session.launch.provider,
        Provider::Codex
    );
    assert_eq!(draft_mode(&app, other), both("readOnly"));
}

/// The choice lives in the settings file, so it outlasts the window and
/// reaches the others.
#[test]
fn a_remembered_mode_survives_a_restart() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = draft_chat_for_provider(&mut app, Provider::Claude);
    choose_mode(&mut app, card, "dontAsk");

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.toml");
    crate::settings::save(&path, &app.settings).unwrap();
    let mut restarted = crate::app::tests::context_inspector_test_app(false);
    restarted.settings = crate::settings::load(&path).unwrap();
    let next = draft_chat_for_provider(&mut restarted, Provider::Claude);
    assert_eq!(draft_mode(&restarted, next), both("dontAsk"));
}
