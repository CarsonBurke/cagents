//! A new conversation starts in the permission mode last chosen for its
//! provider, as it starts on the model last chosen (#6600).
use super::tests::{chat_runtime, draft_chat_for_provider, live_chat_for_provider, settle};
use super::*;

/// Chooses `mode` in `card`'s mode menu.
fn choose_mode(app: &mut Cagents, card: CardId, mode: &str) {
    let target = chat_runtime(app, card).target;
    drop(app.update(Message::ChatUi(Action::PermissionPicker(target, true))));
    assert!(chat_runtime(app, card).permission_picker);
    drop(app.update(Message::ChatUi(Action::PermissionMode(target, mode.into()))));
}

/// Presses the `+` menu's plan row, which enters plan mode or leaves it.
fn toggle_plan(app: &mut Cagents, card: CardId) {
    let action = chat_runtime(app, card).composer_row_action(ComposerRow::Plan);
    drop(app.update(Message::ChatUi(action)));
}

/// A running Codex conversation in `mode`, offering Codex's modes.
fn live_codex(app: &mut Cagents, session: &str, mode: &str) -> CardId {
    let card = live_chat_for_provider(app, Provider::Codex, Some(session));
    let target = chat_runtime(app, card).target;
    let snapshot = Arc::make_mut(&mut app.chat_runtime_mut(target).unwrap().snapshot);
    snapshot.ready = true;
    snapshot.capabilities.permission_modes = ["readOnly", "workspaceWrite", "yolo"]
        .map(String::from)
        .to_vec();
    snapshot.permission_mode = Some(mode.into());
    card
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

/// A running conversation's choice counts once the conversation takes it;
/// one it refuses, as its account may, is not where new ones start.
#[test]
fn a_mode_a_running_conversation_takes_starts_new_drafts() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let refused = live_codex(&mut app, "refused-mode", "workspaceWrite");
    choose_mode(&mut app, refused, "readOnly");
    assert_eq!(app.settings.chat_permission_mode(Provider::Codex), None);
    settle(&mut app, refused, Err("not allowed by requirements".into()));
    assert_eq!(app.settings.chat_permission_mode(Provider::Codex), None);

    let card = live_codex(&mut app, "remembered-mode", "workspaceWrite");
    choose_mode(&mut app, card, "yolo");
    assert_eq!(app.settings.chat_permission_mode(Provider::Codex), None);
    settle(&mut app, card, Ok(()));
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

/// A Codex thread may run in an approval and sandbox pair that isn't one of
/// the modes a draft starts in. Choosing it is not where new conversations
/// start, so the mode chosen before stays.
#[test]
fn a_codex_pair_a_running_conversation_takes_is_not_remembered() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.settings
        .set_chat_permission_mode(Provider::Codex, "readOnly");
    let card = live_codex(&mut app, "pair-mode", "on-request/danger-full-access");
    let target = chat_runtime(&app, card).target;
    Arc::make_mut(&mut app.chat_runtime_mut(target).unwrap().snapshot)
        .capabilities
        .permission_modes
        .push("never/workspace-write".into());
    choose_mode(&mut app, card, "never/workspace-write");
    settle(&mut app, card, Ok(()));
    assert_eq!(
        app.settings.chat_permission_mode(Provider::Codex),
        Some("readOnly")
    );
}

/// Plan mode is taken for one task; leaving it returns to the mode it
/// replaced, so neither is where a new conversation starts.
#[test]
fn plan_mode_and_leaving_it_are_not_remembered() {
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

    // A chat put in plan mode with no record of the mode it replaced, as
    // the provider can, leaves it for the default without making that
    // where new chats start.
    toggle_plan(&mut app, next);
    assert_eq!(draft_mode(&app, next), both(PLAN_MODE));
    let target = chat_runtime(&app, next).target;
    app.chat_runtime_mut(target).unwrap().mode_before_plan = None;
    toggle_plan(&mut app, next);
    assert_eq!(draft_mode(&app, next), both("manual"));
    assert_eq!(
        app.settings.chat_permission_mode(Provider::Claude),
        Some("acceptEdits")
    );

    // A running chat's plan row is no choice either.
    let live = live_codex(&mut app, "plan-row", "workspaceWrite");
    let target = chat_runtime(&app, live).target;
    drop(app.update(Message::ChatUi(Action::PermissionMode(
        target,
        "readOnly".into(),
    ))));
    settle(&mut app, live, Ok(()));
    assert_eq!(app.settings.chat_permission_mode(Provider::Codex), None);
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

#[test]
fn a_blocked_remembered_mode_leaves_the_selected_accounts_default() {
    use crate::account::{AccountHome, registry::Registry};
    use std::fs;

    let mut app = crate::app::tests::context_inspector_test_app(false);
    let fixture = tempfile::tempdir().unwrap();
    let provider = Provider::Claude;
    let path = fixture.path().canonicalize().unwrap();
    let settings = path.join("settings.json");
    fs::write(
        &settings,
        r#"{"permissions":{"defaultMode":"acceptEdits","disableBypassPermissionsMode":"disable"}}"#,
    )
    .unwrap();
    let mut registry = Registry::default();
    let key = registry
        .link(provider, uuid::Uuid::new_v4(), path.clone(), None, None, 1)
        .unwrap();
    registry.set_default(&Account {
        provider,
        home: AccountHome::Linked { key, path },
    });
    app.account_ui.set_registry(registry);
    app.settings
        .set_chat_permission_mode(provider, "bypassPermissions");

    let blocked = draft_chat_for_provider(&mut app, provider);
    assert_eq!(draft_mode(&app, blocked), both("acceptEdits"));
    assert_eq!(
        app.settings.chat_permission_mode(provider),
        Some("bypassPermissions")
    );

    // A fresh draft on the same home can use the preference again once its
    // policy allows it. The draft already open keeps the mode it started in.
    fs::write(settings, r#"{"permissions":{"defaultMode":"acceptEdits"}}"#).unwrap();
    let allowed = draft_chat_for_provider(&mut app, provider);
    assert_eq!(draft_mode(&app, allowed), both("bypassPermissions"));
    assert_eq!(draft_mode(&app, blocked), both("acceptEdits"));
}

#[test]
fn moving_a_claude_draft_rechecks_only_its_inherited_mode() {
    use crate::account::{AccountHome, registry::Registry};
    use std::fs;

    let mut app = crate::app::tests::context_inspector_test_app(false);
    let directory = tempfile::tempdir().unwrap();
    let provider = Provider::Claude;
    let mut registry = Registry::default();
    let mut account = |label, settings| {
        let path = directory.path().join(label);
        fs::create_dir(&path).unwrap();
        let path = path.canonicalize().unwrap();
        fs::write(path.join("settings.json"), settings).unwrap();
        let key = registry
            .link(provider, uuid::Uuid::new_v4(), path.clone(), None, None, 1)
            .unwrap();
        Account {
            provider,
            home: AccountHome::Linked { key, path },
        }
    };
    let available = account("available", "{}");
    let restricted = account(
        "restricted",
        r#"{"permissions":{"defaultMode":"acceptEdits","disableBypassPermissionsMode":"disable"}}"#,
    );
    registry.set_default(&available);
    app.account_ui.set_registry(registry);
    app.settings
        .set_chat_permission_mode(provider, "bypassPermissions");

    let inherited = draft_chat_for_provider(&mut app, provider);
    assert_eq!(draft_mode(&app, inherited), both("bypassPermissions"));
    let target = chat_runtime(&app, inherited).target;
    drop(app.choose_chat_account(target, restricted.id()));
    assert_eq!(draft_mode(&app, inherited), both("acceptEdits"));
    drop(app.choose_chat_account(target, available.id()));
    assert_eq!(draft_mode(&app, inherited), both("bypassPermissions"));

    let explicit = draft_chat_for_provider(&mut app, provider);
    choose_mode(&mut app, explicit, "bypassPermissions");
    let target = chat_runtime(&app, explicit).target;
    drop(app.choose_chat_account(target, restricted.id()));
    assert_eq!(draft_mode(&app, explicit), both("bypassPermissions"));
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

/// The choice is saved with the settings, so it outlasts the window, and
/// another window's choice reaches this one.
#[test]
fn a_remembered_mode_is_saved_and_shared() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.toml");
    app.settings_path = Some(path.clone());
    app.settings_write_blocked = false;
    let card = draft_chat_for_provider(&mut app, Provider::Claude);
    let saves = app.settings_save_generation;
    choose_mode(&mut app, card, "dontAsk");
    assert_eq!(app.settings_save_generation, saves + 1, "choosing saves");
    // An explicit reselection owns the preference even while a peer edit is unseen.
    choose_mode(&mut app, card, "dontAsk");
    assert_eq!(app.settings_save_generation, saves + 2);

    crate::settings::save(&path, &app.settings).unwrap();
    let mut restarted = crate::app::tests::context_inspector_test_app(false);
    restarted.settings = crate::settings::load(&path).unwrap();
    let next = draft_chat_for_provider(&mut restarted, Provider::Claude);
    assert_eq!(draft_mode(&restarted, next), both("dontAsk"));

    // Another window chose for Codex; this one starts there too.
    let mut shared = restarted.settings.clone();
    shared.set_chat_permission_mode(Provider::Codex, "readOnly");
    let generation = restarted.settings_ack_generation;
    drop(restarted.update(Message::SharedPreferencesObserved {
        generation,
        settings: Box::new(shared),
    }));
    let codex = draft_chat_for_provider(&mut restarted, Provider::Codex);
    assert_eq!(draft_mode(&restarted, codex), both("readOnly"));
}

#[test]
fn explicit_chat_reselection_overrides_an_unobserved_peer_save() {
    for desired in [Some("original-model"), None] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.toml");
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let provider = Provider::Claude;
        let effort = desired.map(|_| "low");
        app.settings.set_chat_model_preference(
            provider,
            desired.map(str::to_owned),
            effort.map(str::to_owned),
        );
        app.settings.set_chat_permission_mode(provider, "default");
        crate::settings::save(&path, &app.settings).unwrap();
        app.settings_path = Some(path.clone());
        app.settings_write_blocked = false;
        app.settings_base = Arc::new(app.settings.clone());

        let mut peer = app.settings.clone();
        peer.set_chat_model_preference(provider, Some("peer-model".into()), Some("high".into()));
        peer.set_chat_permission_mode(provider, "acceptEdits");
        peer.set_chat_model_preference(Provider::Codex, Some("codex-model".into()), None);
        crate::settings::save_merged(&path, &app.settings, &peer).unwrap();

        // The window still holds its original values when the user reselects
        // both. A newer capture retains those choices even if their original
        // save tasks have not entered the blocking pool.
        drop(app.remember_chat_model(
            provider,
            desired.map(str::to_owned),
            effort.map(str::to_owned),
        ));
        drop(app.remember_chat_permission_mode(provider, "default"));
        let selection = app.capture_settings_save().unwrap();
        app.settings.terminal_font_size = 20.0;
        let later = app.capture_settings_save().unwrap();
        let (first, delayed) = if desired.is_some() {
            (selection, later)
        } else {
            (later, selection)
        };
        let selected = first.run().unwrap();
        let committed = crate::settings::load(&path).unwrap();
        assert_eq!(
            committed.chat_model_preference(provider),
            desired.map(|model| (model, effort))
        );
        assert_eq!(committed.chat_permission_mode(provider), Some("default"));
        assert_eq!(
            committed.chat_model_preference(Provider::Codex),
            Some(("codex-model", None))
        );
        // The delayed save still holds both intent markers. Neither can replay
        // after the first task writes, even while its acknowledgment is queued.
        let mut subsequent = committed.clone();
        subsequent.set_chat_model_preference(provider, Some("later-model".into()), None);
        subsequent.set_chat_permission_mode(provider, "bypassPermissions");
        crate::settings::save_merged(&path, &committed, &subsequent).unwrap();
        let later = delayed.run().unwrap();
        app.acknowledge_settings_save(later);
        app.acknowledge_settings_save(selected);
        let merged = crate::settings::load(&path).unwrap();
        assert_eq!(
            merged.chat_model_preference(provider),
            Some(("later-model", None))
        );
        assert_eq!(
            merged.chat_permission_mode(provider),
            Some("bypassPermissions")
        );
        assert_eq!(merged.terminal_font_size, 20.0);
        assert!(app.pending_chat_preferences.is_empty());
    }
}

#[test]
fn explicit_chat_reselection_does_not_repeat_an_unacknowledged_reset() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.toml");
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let provider = Provider::Claude;
    app.settings
        .set_chat_model_preference(provider, Some("previous-model".into()), None);
    crate::settings::save(&path, &app.settings).unwrap();
    app.settings_path = Some(path.clone());
    app.settings_write_blocked = false;
    app.settings_base = Arc::new(app.settings.clone());

    app.settings = AppSettings::default();
    drop(app.save_settings_task(true));
    let reset = app.capture_settings_save().unwrap();
    drop(app.remember_chat_model(provider, None, None));
    let reselection = app.capture_settings_save().unwrap();
    let reset = reset.run().unwrap();

    let mut peer = AppSettings::clone(&reset.settings);
    peer.terminal_font_size = 22.0;
    peer.set_chat_model_preference(provider, Some("peer-model".into()), None);
    crate::settings::save_merged(&path, &reset.settings, &peer).unwrap();

    // The writer acknowledged the reset before the event loop did.
    let reselected = reselection.run().unwrap();
    app.acknowledge_settings_save(reselected);
    app.acknowledge_settings_save(reset);
    let saved = crate::settings::load(&path).unwrap();
    assert_eq!(saved.chat_model_preference(provider), None);
    assert_eq!(saved.terminal_font_size, 22.0);
    assert!(app.settings_reset_generation.is_none());
}
