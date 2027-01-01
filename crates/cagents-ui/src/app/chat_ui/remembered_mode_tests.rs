//! A new conversation starts in the permission mode last chosen for its
//! provider, as it starts on the model last chosen (#6600).
use super::tests::{chat_runtime, draft_chat_for_provider, live_chat_for_provider, settle, write};
use super::*;

/// Chooses `mode` in `card`'s mode menu.
fn choose_mode(app: &mut Cagents, card: CardId, mode: &str) {
    let target = chat_runtime(app, card).target;
    drop(app.update(Message::ChatUi(Action::PermissionPicker(target, true))));
    assert!(chat_runtime(app, card).permission_picker);
    drop(app.update(Message::ChatUi(Action::PermissionMode(
        target,
        mode.into(),
        true,
    ))));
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

/// Settles a pending off-thread draft permission read on `card`.
fn settle_draft_permission(app: &mut Cagents, card: CardId) {
    let runtime = chat_runtime(app, card);
    let target = runtime.target;
    let Some(read) = runtime.draft_permission.pending else {
        return;
    };
    let provider = runtime.session.launch.provider;
    let recipe = runtime.session.launch.recipe.clone();
    let reading = if let Some(inherited) = recipe.environment.get(REMEMBERED_DRAFT_PERMISSION) {
        let resolved = resolve_local_draft_permission(&recipe, provider, inherited);
        DraftPermissionReading::Device(
            cagents_conversation_history::wire::DraftPermissionResolution {
                mode: resolved.mode,
                apply_remembered: resolved.apply_remembered,
            },
        )
    } else {
        draft_permission_mode(&recipe, provider).into()
    };
    drop(app.handle_chat_ui(Action::DraftPermissionResolved(target, read, reading)));
}

/// The mode a draft's composer shows, and the mode its launch will start in
/// (explicit recipe override, or the off-thread remembered resolution).
fn draft_mode(app: &Cagents, card: CardId) -> (Option<String>, Option<String>) {
    let runtime = chat_runtime(app, card);
    assert!(runtime.is_draft());
    let provider = runtime.session.launch.provider;
    let recipe = &runtime.session.launch.recipe;
    let launch = match recipe_permission_mode(recipe, provider) {
        PermissionPreview::Known(mode) => mode,
        PermissionPreview::ReadConfig => {
            if let Some(remembered) = recipe.environment.get(REMEMBERED_DRAFT_PERMISSION) {
                runtime
                    .draft_permission
                    .matches(provider, recipe)
                    .then(|| runtime.draft_permission.mode.clone())
                    .flatten()
                    .or_else(|| resolve_local_draft_permission(recipe, provider, remembered).mode)
            } else {
                None
            }
        }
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
    settle_draft_permission(&mut app, untouched_codex);
    let codex_default = draft_mode(&app, untouched_codex);

    let first = draft_chat_for_provider(&mut app, Provider::Claude);
    choose_mode(&mut app, first, "bypassPermissions");
    assert_eq!(
        app.settings.chat_permission_mode(Provider::Claude),
        Some("bypassPermissions")
    );

    let next = draft_chat_for_provider(&mut app, Provider::Claude);
    assert_ne!(next, first);
    settle_draft_permission(&mut app, next);
    assert_eq!(draft_mode(&app, next), both("bypassPermissions"));

    // Another provider's new drafts keep their own default.
    assert_eq!(app.settings.chat_permission_mode(Provider::Codex), None);
    let codex = draft_chat_for_provider(&mut app, Provider::Codex);
    settle_draft_permission(&mut app, codex);
    assert_eq!(draft_mode(&app, codex), codex_default);

    // A later choice replaces the earlier one.
    choose_mode(&mut app, next, "acceptEdits");
    let latest = draft_chat_for_provider(&mut app, Provider::Claude);
    settle_draft_permission(&mut app, latest);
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
    settle_draft_permission(&mut app, draft);
    assert_eq!(draft_mode(&app, draft), both("yolo"));
    assert_eq!(
        chat_runtime(&app, draft)
            .session
            .launch
            .recipe
            .environment
            .get(REMEMBERED_DRAFT_PERMISSION)
            .map(String::as_str),
        Some("yolo")
    );
}

/// Presses `card`'s "Allow edits", which has to be there.
fn allow_edits(app: &mut Cagents, card: CardId) {
    let runtime = chat_runtime(app, card);
    assert!(runtime.offers_edits());
    let action = Action::AllowEdits(runtime.target);
    drop(app.update(Message::ChatUi(action)));
}

/// "Allow edits" is for its own chat: the next ones start as they did before,
/// whether a draft or a running chat takes it.
#[test]
fn allowing_edits_says_nothing_of_the_next_chats() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let live = live_codex(&mut app, "refused-edits", "readOnly");
    allow_edits(&mut app, live);
    assert!(!chat_runtime(&app, live).offers_edits(), "it is on its way");
    assert_eq!(app.settings.chat_permission_mode(Provider::Codex), None);
    settle(&mut app, live, Err("not allowed by requirements".into()));
    assert_eq!(app.settings.chat_permission_mode(Provider::Codex), None);
    allow_edits(&mut app, live);
    settle(&mut app, live, Ok(()));
    assert_eq!(app.settings.chat_permission_mode(Provider::Codex), None);

    let mut app = crate::app::tests::context_inspector_test_app(false);
    let draft = draft_chat_for_provider(&mut app, Provider::Codex);
    choose_mode(&mut app, draft, "readOnly");
    allow_edits(&mut app, draft);
    assert_eq!(draft_mode(&app, draft), both(EDITING_MODE));
    assert!(!chat_runtime(&app, draft).offers_edits());
    assert_eq!(
        app.settings.chat_permission_mode(Provider::Codex),
        Some("readOnly"),
        "the menu's choice stays"
    );
}

/// A project's command rules don't apply while it is off, so Codex asks there
/// before most commands. No press that is said to allow edits ends that.
#[test]
fn a_project_that_is_off_offers_no_edits_that_end_its_questions() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let project = root.join("project");
    let home = root.join("home");
    std::fs::create_dir_all(project.join(".codex/rules")).unwrap();
    std::fs::write(project.join(".codex/rules/default.rules"), "").unwrap();
    std::fs::create_dir(&home).unwrap();
    std::fs::write(
        home.join("config.toml"),
        "approval_policy = 'on-request'\nsandbox_mode = 'read-only'\n",
    )
    .unwrap();
    let made = std::process::Command::new("git")
        .args(["init", "-q"])
        .arg(&project)
        .status()
        .unwrap();
    assert!(made.success());

    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = live_codex(&mut app, "off-edits", "readOnly");
    let mut recipe = chat_runtime(&app, card).session.launch.recipe.clone();
    recipe.arguments.clear();
    recipe.working_directory.clone_from(&project);
    recipe
        .environment
        .insert("CODEX_HOME".into(), home.display().to_string());
    let mut settings = crate::settings::AppSettings::default();
    let folder = project.join(".git").display().to_string();
    for (off, offered) in [(false, true), (true, false)] {
        if off {
            settings.project_trust.insert(folder.clone(), false);
        }
        let mode = cagents_project_trust::draft_permission::draft_with(
            &recipe,
            Provider::Codex,
            &settings,
        );
        assert_eq!(
            mode.as_deref() == Some("untrusted/read-only"),
            off,
            "{mode:?}"
        );
        let target = chat_runtime(&app, card).target;
        let runtime = app.chat_runtime_mut(target).unwrap();
        Arc::make_mut(&mut runtime.snapshot).permission_mode = mode;
        assert_eq!(runtime.offers_edits(), offered);
    }
}

#[test]
fn allowing_edits_during_a_turn_is_sent_at_once() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = live_codex(&mut app, "busy-edits", "readOnly");
    let target = chat_runtime(&app, card).target;
    Arc::make_mut(&mut app.chat_runtime_mut(target).unwrap().snapshot).busy = true;
    allow_edits(&mut app, card);
    let runtime = chat_runtime(&app, card);
    assert_eq!(runtime.composer_note(), None);
    assert!(runtime.commands.in_flight().unwrap().is_only_edits());
    assert_eq!(runtime.mode_to_remember, None);
    assert_eq!(runtime.chosen_permission_mode(), Some(EDITING_MODE));
    assert_eq!(app.settings.chat_permission_mode(Provider::Codex), None);
}

/// A button that was drawn for one mode may be pressed in the next, where it
/// would change more than edits.
#[test]
fn allowing_edits_checks_the_mode_it_is_pressed_in() {
    for (mode, says) in [
        ("untrusted/read-only", true),
        ("never/read-only", true),
        (EDITING_MODE, false),
    ] {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_codex(&mut app, "late-edits", "readOnly");
        let target = chat_runtime(&app, card).target;
        assert!(chat_runtime(&app, card).offers_edits());
        Arc::make_mut(&mut app.chat_runtime_mut(target).unwrap().snapshot).permission_mode =
            Some(mode.into());
        drop(app.update(Message::ChatUi(Action::AllowEdits(target))));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.commands.is_idle(), "{mode}");
        assert_eq!(runtime.chosen_permission_mode(), Some(mode));
        assert_eq!(runtime.composer_note().is_some(), says, "{mode}");
    }
}

/// Pressed in a chat at rest, it goes with the next message, by when the chat
/// may be in another mode. The message then stays unsent.
#[test]
fn allowing_edits_checks_the_mode_a_parked_chat_wakes_in() {
    for (mode, goes) in [
        ("readOnly", true),
        ("untrusted/read-only", false),
        ("never/read-only", false),
    ] {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_codex(&mut app, "parked-edits", "readOnly");
        let runtime = chat_runtime(&app, card);
        let target = runtime.target;
        let handle = runtime.handle().unwrap().clone();
        let mut snapshot = (*runtime.snapshot).clone();
        snapshot.generation += 1;
        snapshot.ready = false;
        snapshot.exited = true;
        snapshot.provider_parked = true;
        handle.publish_snapshot_for_test(snapshot.clone());
        drop(app.handle_chat_ui(Action::Wake(target, Wake::Changed)));
        assert!(chat_runtime(&app, card).can_send_after_idle_resume());

        allow_edits(&mut app, card);
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.chosen_permission_mode(), Some(EDITING_MODE));
        assert!(runtime.idle_resume.is_none() && runtime.commands.is_idle());
        assert!(!app.chat_start_pending(card), "choosing starts nothing");
        write(&mut app, card, "Fix it");
        drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));

        let attempt = app.chat_ui.attempt(card).expect("the parked chat wakes");
        let (attempted, session) = (attempt.target, attempt.session.clone());
        snapshot.generation += 1;
        snapshot.ready = true;
        snapshot.exited = false;
        snapshot.provider_parked = false;
        snapshot.permission_mode = Some(mode.into());
        let handle = Arc::new(ClientHandle::fixture(session, snapshot));
        super::tests::answer_start(&mut app, attempted, Ok(handle));

        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.holds_until_connected(), goes, "{mode}");
        let mut commands = runtime.commands.iter();
        assert_eq!(commands.any(|sent| sent.is_only_edits()), goes, "{mode}");
        assert_eq!(!runtime.commands.is_idle(), goes, "{mode}");
        assert_eq!(runtime.composer.text().trim().is_empty(), goes, "{mode}");
        let expected = if goes { EDITING_MODE } else { mode };
        assert_eq!(runtime.chosen_permission_mode(), Some(expected));
        assert_eq!(runtime.composer_note().is_none(), goes, "{mode}");
        assert_eq!(runtime.mode_to_remember, None);
    }
}

/// Someone who made "Read only" the default isn't asked to leave it, and
/// leaving it in one chat changes no default.
#[test]
fn allowing_edits_leaves_a_made_default_alone() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = live_codex(&mut app, "default-edits", "readOnly");
    assert!(!app.read_only_is_default(chat_runtime(&app, card)));
    app.settings
        .set_chat_permission_mode(Provider::Codex, "readOnly");
    assert!(
        !app.read_only_is_default(chat_runtime(&app, card)),
        "used last is no default"
    );
    set_defaults(&mut app, |_| {});
    assert!(app.read_only_is_default(chat_runtime(&app, card)));

    let defaults = app.new_chat_defaults();
    allow_edits(&mut app, card);
    settle(&mut app, card, Ok(()));
    assert_eq!(app.new_chat_defaults(), defaults);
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
    settle_draft_permission(&mut app, next);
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
        false,
    ))));
    settle(&mut app, live, Ok(()));
    assert_eq!(app.settings.chat_permission_mode(Provider::Codex), None);
}

#[test]
fn a_mode_nothing_offered_is_as_strict_as_waits_for_the_person_to_choose() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let storage = tempfile::tempdir().unwrap();
    let (writer, _) = crate::session::SessionRuntime::open(
        storage.path().join("state.sqlite3"),
        crate::model::BootId::new("choose-permissions"),
    )
    .unwrap();
    app.session = Some(writer);
    let untouched = draft_chat_for_provider(&mut app, Provider::Claude);

    for retired in ["retiredMode", "yolo"] {
        app.settings
            .chat_permission_modes
            .insert(Provider::Claude.executable().into(), retired.into());
        let card = draft_chat_for_provider(&mut app, Provider::Claude);
        // The provider's own default could allow more than was chosen.
        assert_eq!(chat_runtime(&app, card).chosen_permission_mode(), None);
        let target = chat_runtime(&app, card).target;
        super::tests::assert_send_refusal(
            target,
            SendRefusal::PermissionModeChanged,
            "Hello",
            || {
                app.chat_runtime_mut(target)
                    .unwrap()
                    .replace_draft(text_editor::Content::with_text("Hello"));
                drop(app.start_chat_draft_on(target, None, None));
            },
        );
        assert_eq!(
            chat_runtime(&app, card).composer_note(),
            Some(CHOOSE_PERMISSION_MODE)
        );
        choose_mode(&mut app, card, "manual");
        assert_eq!(draft_mode(&app, card), both("manual"), "{retired:?}");
        app.settings
            .chat_permission_modes
            .remove(Provider::Claude.executable());
    }

    // An older name for a mode it offers is that mode.
    app.settings
        .chat_permission_modes
        .insert(Provider::Claude.executable().into(), "default".into());
    let card = draft_chat_for_provider(&mut app, Provider::Claude);
    settle_draft_permission(&mut app, card);
    assert_eq!(draft_mode(&app, card), both("manual"));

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
fn a_blocked_mode_gives_way_to_the_nearest_stricter_one() {
    use crate::account::{AccountHome, registry::Registry};
    use std::fs;

    let mut app = crate::app::tests::context_inspector_test_app(false);
    let fixture = tempfile::tempdir().unwrap();
    let provider = Provider::Claude;
    let path = fixture.path().canonicalize().unwrap();
    let settings = path.join("settings.json");
    fs::write(
        &settings,
        r#"{"permissions":{"defaultMode":"acceptEdits","disableBypassPermissionsMode":"disable"},"disableAutoMode":"disable"}"#,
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
    settle_draft_permission(&mut app, blocked);
    assert_eq!(draft_mode(&app, blocked), both("acceptEdits"));
    assert_eq!(
        app.settings.chat_permission_mode(provider),
        Some("bypassPermissions")
    );

    // A fresh draft on the same home can use the preference again once its
    // policy allows it. The draft already open keeps the mode it started in.
    fs::write(settings, r#"{"permissions":{"defaultMode":"acceptEdits"}}"#).unwrap();
    let allowed = draft_chat_for_provider(&mut app, provider);
    settle_draft_permission(&mut app, allowed);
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
        r#"{"permissions":{"defaultMode":"acceptEdits","disableBypassPermissionsMode":"disable"},"disableAutoMode":"disable"}"#,
    );
    registry.set_default(&available);
    app.account_ui.set_registry(registry);
    app.settings
        .set_chat_permission_mode(provider, "bypassPermissions");

    let inherited = draft_chat_for_provider(&mut app, provider);
    settle_draft_permission(&mut app, inherited);
    assert_eq!(draft_mode(&app, inherited), both("bypassPermissions"));
    let target = chat_runtime(&app, inherited).target;
    drop(app.choose_chat_account(target, restricted.id()));
    settle_draft_permission(&mut app, inherited);
    assert_eq!(draft_mode(&app, inherited), both("acceptEdits"));
    drop(app.choose_chat_account(target, available.id()));
    settle_draft_permission(&mut app, inherited);
    assert_eq!(draft_mode(&app, inherited), both("bypassPermissions"));

    let explicit = draft_chat_for_provider(&mut app, provider);
    choose_mode(&mut app, explicit, "bypassPermissions");
    let target = chat_runtime(&app, explicit).target;
    drop(app.choose_chat_account(target, restricted.id()));
    settle_draft_permission(&mut app, explicit);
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
    settle_draft_permission(&mut app, other);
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
    let saves = app.settings_persistence.save_generation;
    choose_mode(&mut app, card, "dontAsk");
    assert_eq!(
        app.settings_persistence.save_generation,
        saves + 1,
        "choosing saves"
    );
    // An explicit reselection owns the preference even while a peer edit is unseen.
    choose_mode(&mut app, card, "dontAsk");
    assert_eq!(app.settings_persistence.save_generation, saves + 2);

    crate::settings::save(&path, &app.settings).unwrap();
    let mut restarted = crate::app::tests::context_inspector_test_app(false);
    restarted.settings = crate::settings::load(&path).unwrap();
    let next = draft_chat_for_provider(&mut restarted, Provider::Claude);
    settle_draft_permission(&mut restarted, next);
    assert_eq!(draft_mode(&restarted, next), both("dontAsk"));

    // Another window chose for Codex; this one starts there too.
    let mut shared = restarted.settings.clone();
    shared.set_chat_permission_mode(Provider::Codex, "readOnly");
    let generation = restarted.settings_persistence.ack_generation;
    drop(restarted.update(Message::SharedPreferencesObserved {
        generation,
        settings: Box::new(shared),
    }));
    let codex = draft_chat_for_provider(&mut restarted, Provider::Codex);
    settle_draft_permission(&mut restarted, codex);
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
        app.settings_persistence.base = Arc::new(app.settings.clone());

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
        assert!(app.settings_persistence.pending_chat_preferences.is_empty());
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
    app.settings_persistence.base = Arc::new(app.settings.clone());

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
    assert!(app.settings_persistence.reset_generation.is_none());
}

#[tokio::test]
async fn draft_permission_reads_stay_off_ui_thread_and_enforce_policy_on_send() {
    use crate::account::{AccountHome, registry::Registry};
    use iced::futures::StreamExt;
    use std::fs;

    async fn collect_messages(task: Task<Message>) -> Vec<Message> {
        let Some(mut stream) = iced::runtime::task::into_stream(task) else {
            return Vec::new();
        };
        let mut messages = Vec::new();
        while let Some(action) = stream.next().await {
            if let iced::runtime::Action::Output(cosmic::Action::App(message)) = action {
                messages.push(message);
            }
        }
        messages
    }

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let home = root.join("claude-home");
    fs::create_dir(&home).unwrap();
    let settings = home.join("settings.json");
    fs::write(
        &settings,
        r#"{"permissions":{"defaultMode":"acceptEdits"}}"#,
    )
    .unwrap();

    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (writer, _) = crate::session::SessionRuntime::open(
        root.join("state.sqlite3"),
        crate::model::BootId::new("perm-test"),
    )
    .unwrap();
    app.session = Some(writer);

    let provider = Provider::Claude;
    let mut registry = Registry::default();
    let key = registry
        .link(provider, uuid::Uuid::new_v4(), home.clone(), None, None, 1)
        .unwrap();
    registry.set_default(&Account {
        provider,
        home: AccountHome::Linked {
            key,
            path: home.clone(),
        },
    });
    app.account_ui.set_registry(registry);
    app.settings
        .set_chat_permission_mode(provider, "bypassPermissions");

    // Opening a draft with a remembered preference must perform zero
    // synchronous config reads on the UI thread.
    UI_DRAFT_PERMISSION_CONFIG_READS.with(|reads| reads.set(0));
    let opened = app.new_native_chat(provider, Some(root.clone()));
    assert_eq!(
        UI_DRAFT_PERMISSION_CONFIG_READS.with(|reads| reads.get()),
        0,
        "creating a draft must not read provider permission config on the UI thread"
    );
    let card = app.workspace.focused().unwrap();
    let target = chat_runtime(&app, card).target;
    for message in collect_messages(opened).await {
        if matches!(
            message,
            Message::ChatUi(Action::DraftPermissionResolved(..))
        ) {
            drop(app.update(message));
        }
    }
    assert_eq!(
        UI_DRAFT_PERMISSION_CONFIG_READS.with(|reads| reads.get()),
        0,
        "delivering the off-thread permission preview must not read config on the UI thread"
    );
    assert_eq!(
        chat_runtime(&app, card).chosen_permission_mode(),
        Some("bypassPermissions")
    );

    // Repeated draft updates for the same recipe read config at most once.
    for _ in 0..5 {
        assert_eq!(app.load_draft_permission(target).units(), 0);
    }
    assert_eq!(
        UI_DRAFT_PERMISSION_CONFIG_READS.with(|reads| reads.get()),
        0
    );

    // Now restrict bypassPermissions on disk before Send. Pressing Send must
    // still do zero UI-thread config reads, resolve off-thread, and downgrade
    // the launch to the account's allowed fallback (`acceptEdits`).
    fs::write(
        &settings,
        r#"{"permissions":{"defaultMode":"acceptEdits","disableBypassPermissionsMode":"disable"},"disableAutoMode":"disable"}"#,
    )
    .unwrap();
    app.chat_runtime_mut(target)
        .unwrap()
        .replace_draft(text_editor::Content::with_text("Check policy off-thread"));
    let send_task = app.handle_chat_ui(Action::Submit(target, PromptMode::Send));
    assert_eq!(
        UI_DRAFT_PERMISSION_CONFIG_READS.with(|reads| reads.get()),
        0,
        "pressing Send must not read permission policy synchronously on the UI thread"
    );
    assert!(
        chat_runtime(&app, card)
            .draft_permission
            .checking_start
            .is_some(),
        "Send awaits off-thread permission policy verification"
    );
    assert!(!app.chat_ui.draft_checkpoints.contains_key(&card));

    for message in collect_messages(send_task).await {
        if matches!(
            message,
            Message::ChatUi(Action::LocalDraftStartPermissionChecked(..))
        ) {
            drop(app.update(message));
        }
    }
    assert_eq!(
        UI_DRAFT_PERMISSION_CONFIG_READS.with(|reads| reads.get()),
        0
    );
    let checkpoint = app
        .chat_ui
        .draft_checkpoints
        .get(&card)
        .expect("verified local send proceeds to checkpoint");
    assert_eq!(
        recipe_permission_mode(&checkpoint.candidate.launch.recipe, provider),
        PermissionPreview::Known(Some("acceptEdits".into()))
    );
    assert!(
        !checkpoint
            .candidate
            .launch
            .recipe
            .environment
            .contains_key(REMEMBERED_DRAFT_PERMISSION)
    );
}

#[tokio::test]
async fn claude_non_remembered_automatic_routing_refuses_unsettled_preview_and_pins_source_mode() {
    use super::tests::assert_send_refusal;
    use crate::account::{AccountHome, registry::Registry};
    use iced::futures::StreamExt;
    use std::fs;

    let now = crate::chat::now_ms().unwrap();
    let observe_usage = |app: &mut Cagents, id: &AccountId, status| {
        let ticket =
            app.account_ui
                .begin_probe_for_test(id, crate::account::schedule::Trigger::Focus, now);
        let mut snapshot = account::UsageSnapshot::state(status, "", now);
        snapshot.ordinary_usage_allowed = Some(status == account::UsageStatus::Ok);
        drop(
            app.update(Message::AccountUi(account_ui::Action::ProbeFinished(
                ticket.answered(
                    account::probe::Outcome::Answered {
                        identity: None,
                        catalog: None,
                        snapshot: Box::new(snapshot),
                    },
                    false,
                ),
            ))),
        );
    };

    async fn collect_messages(task: Task<Message>) -> Vec<Message> {
        let Some(mut stream) = iced::runtime::task::into_stream(task) else {
            return Vec::new();
        };
        let mut messages = Vec::new();
        while let Some(action) = stream.next().await {
            if let iced::runtime::Action::Output(cosmic::Action::App(message)) = action {
                messages.push(message);
            }
        }
        messages
    }

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let provider = Provider::Claude;
    let mut registry = Registry::default();
    let mut linked = |label, settings| {
        let path = root.join(label);
        fs::create_dir(&path).unwrap();
        fs::write(path.join("settings.json"), settings).unwrap();
        let key = registry
            .link(provider, uuid::Uuid::new_v4(), path.clone(), None, None, 1)
            .unwrap();
        Account {
            provider,
            home: AccountHome::Linked { key, path },
        }
    };
    let source_account = linked("source", r#"{"permissions":{"defaultMode":"acceptEdits"}}"#);
    let backup_account = linked(
        "backup",
        r#"{"permissions":{"defaultMode":"bypassPermissions"}}"#,
    );

    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (writer, _) = crate::session::SessionRuntime::open(
        root.join("state.sqlite3"),
        crate::model::BootId::new("auto-route-claude"),
    )
    .unwrap();
    app.session = Some(writer);
    app.account_ui.set_registry(registry);
    // No remembered permission mode is set in app.settings.
    assert_eq!(app.settings.chat_permission_mode(provider), None);
    observe_usage(
        &mut app,
        &Account::system(provider).id(),
        account::UsageStatus::NeedsLogin,
    );
    observe_usage(&mut app, &source_account.id(), account::UsageStatus::Ok);

    let _opened = app.new_native_chat(provider, Some(root.clone()));
    let card = app.workspace.focused().unwrap();
    let target = chat_runtime(&app, card).target;
    assert_eq!(
        app.chat_account(provider, &chat_runtime(&app, card).session.launch.recipe),
        Some(source_account.id())
    );
    assert_eq!(chat_runtime(&app, card).chosen_permission_mode(), None);

    // Account A becomes exhausted while Account B's UI reading is stale; Send
    // routes through the daemon (`capacity_routes`) rather than unreserved
    // window-side `automatic_chat_account`.
    observe_usage(
        &mut app,
        &source_account.id(),
        account::UsageStatus::NeedsLogin,
    );
    let stale_at = crate::chat::now_ms().unwrap() - account::schedule::DISPLAY_STALE_AFTER - 1;
    let ticket = app.account_ui.begin_probe_for_test(
        &backup_account.id(),
        account::schedule::Trigger::Focus,
        stale_at,
    );
    let mut stale_snapshot = account::UsageSnapshot::state(account::UsageStatus::Ok, "", stale_at);
    stale_snapshot.ordinary_usage_allowed = Some(true);
    drop(app.update(Message::AccountUi(
        crate::app::account_ui::Action::ProbeFinished(ticket.answered(
            account::probe::Outcome::Answered {
                identity: None,
                catalog: None,
                snapshot: Box::new(stale_snapshot),
            },
            false,
        )),
    )));
    let prompt = "Keep source mode on backup account";
    app.chat_runtime_mut(target)
        .unwrap()
        .replace_draft(text_editor::Content::with_text(prompt));
    assert!(app.draft_routes_through_daemon(target));
    assert!(
        app.automatic_chat_account(target, PromptMode::Send)
            .is_none(),
        "local drafts must route through the daemon instead of unreserved window switching"
    );

    // Sending before read_draft_permission settles must refuse rather than
    // spawning Account B in its own bypassPermissions default. The refused
    // Send reads Account A's settings again, in place of the first read.
    let mut checked = Task::none();
    assert_send_refusal(target, SendRefusal::PermissionModeChanged, prompt, || {
        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        let receipt = Arc::clone(&app.chat_ui.capacity_routes[&target].receipt);
        checked = app.handle_chat_ui(Action::CapacityRouted(
            target,
            receipt,
            CapacityRouteOutcome::Routed(crate::terminal_ipc::named::ChatAccountRouteReply {
                account: backup_account.id(),
                reason: crate::commands::RoutingReason::SelectedAccount,
            }),
        ));
    });
    assert!(!app.chat_ui.draft_checkpoints.contains_key(&card));

    // Once Account A's preview settles to acceptEdits, Send routes through the
    // daemon and verifies/pins acceptEdits onto Account B off-thread even when
    // the window's own cached reading for Account B is still stale.
    for message in collect_messages(checked).await {
        if matches!(
            message,
            Message::ChatUi(Action::DraftPermissionResolved(..))
        ) {
            drop(app.update(message));
        }
    }
    assert_eq!(
        chat_runtime(&app, card).chosen_permission_mode(),
        Some("acceptEdits")
    );
    drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
    let receipt = Arc::clone(&app.chat_ui.capacity_routes[&target].receipt);
    let send_task = app.handle_chat_ui(Action::CapacityRouted(
        target,
        receipt,
        CapacityRouteOutcome::Routed(crate::terminal_ipc::named::ChatAccountRouteReply {
            account: backup_account.id(),
            reason: crate::commands::RoutingReason::SelectedAccount,
        }),
    ));
    assert!(
        chat_runtime(&app, card)
            .draft_permission
            .checking_start
            .is_some()
    );
    for message in collect_messages(send_task).await {
        if matches!(
            message,
            Message::ChatUi(Action::LocalDraftStartPermissionChecked(..))
        ) {
            drop(app.update(message));
        }
    }
    let checkpoint = app
        .chat_ui
        .draft_checkpoints
        .get(&card)
        .expect("verified automatic routing proceeds to checkpoint");
    assert_eq!(
        app.chat_account(provider, &checkpoint.candidate.launch.recipe),
        Some(backup_account.id())
    );
    assert_eq!(
        recipe_permission_mode(&checkpoint.candidate.launch.recipe, provider),
        PermissionPreview::Known(Some("acceptEdits".into()))
    );
}

#[tokio::test]
async fn draft_permission_resolved_is_frozen_during_local_start_check_and_fallback_clears_pending()
{
    use crate::account::{AccountHome, registry::Registry};
    use iced::futures::StreamExt;
    use std::fs;

    async fn collect_messages(task: Task<Message>) -> Vec<Message> {
        let Some(mut stream) = iced::runtime::task::into_stream(task) else {
            return Vec::new();
        };
        let mut messages = Vec::new();
        while let Some(action) = stream.next().await {
            if let iced::runtime::Action::Output(cosmic::Action::App(message)) = action {
                messages.push(message);
            }
        }
        messages
    }

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let home = root.join("claude-home");
    fs::create_dir(&home).unwrap();
    let settings = home.join("settings.json");
    fs::write(
        &settings,
        r#"{"permissions":{"defaultMode":"acceptEdits"}}"#,
    )
    .unwrap();

    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (writer, _) = crate::session::SessionRuntime::open(
        root.join("state.sqlite3"),
        crate::model::BootId::new("freeze-race"),
    )
    .unwrap();
    app.session = Some(writer);
    let provider = Provider::Claude;
    let mut registry = Registry::default();
    let key = registry
        .link(provider, uuid::Uuid::new_v4(), home.clone(), None, None, 1)
        .unwrap();
    registry.set_default(&Account {
        provider,
        home: AccountHome::Linked {
            key,
            path: home.clone(),
        },
    });
    app.account_ui.set_registry(registry);
    app.settings
        .set_chat_permission_mode(provider, "bypassPermissions");

    // Case A: DraftPermissionResolved arrives while check_local_draft_start is
    // in flight. It must stay frozen so Send does not falsely fail.
    let _opened = app.new_native_chat(provider, Some(root.clone()));
    let card = app.workspace.focused().unwrap();
    let target = chat_runtime(&app, card).target;
    let read = chat_runtime(&app, card)
        .draft_permission
        .pending
        .expect("preview read is in flight");
    app.chat_runtime_mut(target)
        .unwrap()
        .replace_draft(text_editor::Content::with_text("Fast send"));
    let send_task = app.handle_chat_ui(Action::Submit(target, PromptMode::Send));
    assert!(
        chat_runtime(&app, card)
            .draft_permission
            .checking_start
            .is_some()
    );
    drop(app.handle_chat_ui(Action::DraftPermissionResolved(
        target,
        read,
        DraftPermissionReading::Device(
            cagents_conversation_history::wire::DraftPermissionResolution {
                mode: Some("bypassPermissions".into()),
                apply_remembered: true,
            },
        ),
    )));
    assert_eq!(
        chat_runtime(&app, card).chosen_permission_mode(),
        None,
        "preview must stay frozen while checking_start is active"
    );
    for message in collect_messages(send_task).await {
        if matches!(
            message,
            Message::ChatUi(Action::LocalDraftStartPermissionChecked(..))
        ) {
            drop(app.update(message));
        }
    }
    assert!(
        app.chat_ui.draft_checkpoints.contains_key(&card),
        "racing DraftPermissionResolved must not cause a false PermissionModeChanged refusal"
    );

    // Case B: Policy forbids bypassPermissions before Send while preview is
    // still pending. Updating the fallback clears pending so a slower stale
    // DraftPermissionResolved cannot overwrite the fallback.
    fs::write(
        &settings,
        r#"{"permissions":{"defaultMode":"acceptEdits","disableBypassPermissionsMode":"disable"},"disableAutoMode":"disable"}"#,
    )
    .unwrap();
    let _opened2 = app.new_native_chat(provider, Some(root.clone()));
    let card2 = app.workspace.focused().unwrap();
    let target2 = chat_runtime(&app, card2).target;
    let stale_read = chat_runtime(&app, card2)
        .draft_permission
        .pending
        .expect("preview read is in flight");
    app.chat_runtime_mut(target2)
        .unwrap()
        .replace_draft(text_editor::Content::with_text("Policy restricted"));
    let send_task2 = app.handle_chat_ui(Action::Submit(target2, PromptMode::Send));
    for message in collect_messages(send_task2).await {
        if matches!(
            message,
            Message::ChatUi(Action::LocalDraftStartPermissionChecked(..))
        ) {
            drop(app.update(message));
        }
    }
    assert!(!app.chat_ui.draft_checkpoints.contains_key(&card2));
    assert_eq!(
        chat_runtime(&app, card2).chosen_permission_mode(),
        Some("acceptEdits")
    );
    assert_eq!(chat_runtime(&app, card2).draft_permission.pending, None);
    drop(app.handle_chat_ui(Action::DraftPermissionResolved(
        target2,
        stale_read,
        DraftPermissionReading::Device(
            cagents_conversation_history::wire::DraftPermissionResolution {
                mode: Some("bypassPermissions".into()),
                apply_remembered: true,
            },
        ),
    )));
    assert_eq!(
        chat_runtime(&app, card2).chosen_permission_mode(),
        Some("acceptEdits"),
        "stale DraftPermissionResolved must not overwrite policy fallback"
    );
}

#[tokio::test]
async fn a_forbidden_mode_s_stricter_stand_in_starts_whatever_the_project_sets() {
    use crate::account::{AccountHome, registry::Registry};
    use iced::futures::StreamExt;
    use std::fs;

    async fn collect_messages(task: Task<Message>) -> Vec<Message> {
        let Some(mut stream) = iced::runtime::task::into_stream(task) else {
            return Vec::new();
        };
        let mut messages = Vec::new();
        while let Some(action) = stream.next().await {
            if let iced::runtime::Action::Output(cosmic::Action::App(message)) = action {
                messages.push(message);
            }
        }
        messages
    }

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let home = root.join("claude-home");
    let project = root.join("project");
    fs::create_dir(&home).unwrap();
    fs::create_dir_all(project.join(".claude")).unwrap();
    let settings = home.join("settings.json");
    fs::write(
        &settings,
        r#"{"permissions":{"disableBypassPermissionsMode":"disable"},"disableAutoMode":"disable"}"#,
    )
    .unwrap();
    fs::write(
        project.join(".claude/settings.json"),
        r#"{"permissions":{"defaultMode":"plan"}}"#,
    )
    .unwrap();

    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (writer, _) = crate::session::SessionRuntime::open(
        root.join("state.sqlite3"),
        crate::model::BootId::new("project-claude-settings"),
    )
    .unwrap();
    app.session = Some(writer);
    let provider = Provider::Claude;
    let mut registry = Registry::default();
    let key = registry
        .link(provider, uuid::Uuid::new_v4(), home.clone(), None, None, 1)
        .unwrap();
    registry.set_default(&Account {
        provider,
        home: AccountHome::Linked {
            key,
            path: home.clone(),
        },
    });
    app.account_ui.set_registry(registry);
    app.settings
        .set_chat_permission_mode(provider, "bypassPermissions");

    let opened = app.new_native_chat(provider, Some(project.clone()));
    let card = app.workspace.focused().unwrap();
    let target = chat_runtime(&app, card).target;
    for message in collect_messages(opened).await {
        if matches!(
            message,
            Message::ChatUi(Action::DraftPermissionResolved(..))
        ) {
            drop(app.update(message));
        }
    }
    assert_eq!(
        chat_runtime(&app, card).chosen_permission_mode(),
        Some("acceptEdits")
    );

    // What the composer shows is what runs, as it is for the mode the person
    // chose where policy allows it.
    app.chat_runtime_mut(target)
        .unwrap()
        .replace_draft(text_editor::Content::with_text("Start as shown"));
    let send_task = app.handle_chat_ui(Action::Submit(target, PromptMode::Send));
    for message in collect_messages(send_task).await {
        if matches!(
            message,
            Message::ChatUi(Action::LocalDraftStartPermissionChecked(..))
        ) {
            drop(app.update(message));
        }
    }
    let checkpoint = app
        .chat_ui
        .draft_checkpoints
        .get(&card)
        .expect("the stand-in sends cleanly");
    assert_eq!(
        recipe_permission_mode(&checkpoint.candidate.launch.recipe, provider),
        PermissionPreview::Known(Some("acceptEdits".into())),
    );

    // If policy later relaxes to allow bypassPermissions while another open
    // draft still shows "acceptEdits", non-routed Send must decline instead of
    // silently escalating from "acceptEdits" to "bypassPermissions".
    let opened2 = app.new_native_chat(provider, Some(project));
    let card2 = app.workspace.focused().unwrap();
    let target2 = chat_runtime(&app, card2).target;
    for message in collect_messages(opened2).await {
        if matches!(
            message,
            Message::ChatUi(Action::DraftPermissionResolved(..))
        ) {
            drop(app.update(message));
        }
    }
    assert_eq!(
        chat_runtime(&app, card2).chosen_permission_mode(),
        Some("acceptEdits")
    );
    fs::write(&settings, r#"{}"#).unwrap();
    app.chat_runtime_mut(target2)
        .unwrap()
        .replace_draft(text_editor::Content::with_text("Do not escalate"));
    let send_task2 = app.handle_chat_ui(Action::Submit(target2, PromptMode::Send));
    for message in collect_messages(send_task2).await {
        if matches!(
            message,
            Message::ChatUi(Action::LocalDraftStartPermissionChecked(..))
        ) {
            drop(app.update(message));
        }
    }
    assert!(!app.chat_ui.draft_checkpoints.contains_key(&card2));
    assert!(
        chat_runtime(&app, card2)
            .composer_note()
            .is_some_and(|note| note.contains("permission policy changed"))
    );
}

/// Sets every default for new chats, as the settings of an older cagents did.
fn set_defaults(app: &mut Cagents, set: impl FnOnce(&mut AppSettings)) {
    let before = app.new_chat_defaults();
    app.settings.new_agents.start_with = crate::settings::StartWith::Fixed;
    set(&mut app.settings);
    drop(app.new_chat_defaults_changed(&before));
}

fn chosen_model(app: &Cagents, card: CardId) -> (Provider, Option<&str>, Option<&str>) {
    let runtime = chat_runtime(app, card);
    (
        runtime.session.launch.provider,
        runtime.snapshot.selected_model.as_deref(),
        runtime.snapshot.reasoning.as_deref(),
    )
}

/// With defaults set, a chat's own changes stay in that chat, and the next
/// one starts on the defaults, whatever the chat it was opened from runs.
#[test]
fn a_change_in_a_chat_leaves_set_defaults_alone() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    set_defaults(&mut app, |settings| {
        settings.set_new_agent_harness(Some(Provider::Claude));
        settings.set_chat_model_preference(
            Provider::Claude,
            Some("default-model".into()),
            Some("high".into()),
        );
        settings.set_chat_permission_mode(Provider::Claude, "acceptEdits");
        settings.set_chat_permission_mode(Provider::Codex, "readOnly");
    });
    let defaults = app.new_chat_defaults();

    let card = draft_chat_for_provider(&mut app, Provider::Claude);
    settle_draft_permission(&mut app, card);
    assert_eq!(
        chosen_model(&app, card),
        (Provider::Claude, Some("default-model"), Some("high"))
    );
    assert_eq!(draft_mode(&app, card), both("acceptEdits"));
    choose_mode(&mut app, card, "bypassPermissions");
    let target = chat_runtime(&app, card).target;
    drop(app.update(Message::ChatUi(Action::DraftModel(
        target,
        Provider::Codex,
        Some("other-model".into()),
    ))));
    settle_draft_permission(&mut app, card);
    assert_eq!(draft_mode(&app, card), both("readOnly"));
    choose_mode(&mut app, card, "yolo");
    live_codex(&mut app, "open-elsewhere", "yolo");
    assert_eq!(app.new_chat_defaults(), defaults);

    assert_eq!(app.preferred_chat_provider(), Provider::Claude);
    let next = draft_chat_for_provider(&mut app, Provider::Claude);
    settle_draft_permission(&mut app, next);
    assert_eq!(
        chosen_model(&app, next),
        (Provider::Claude, Some("default-model"), Some("high"))
    );
    assert_eq!(draft_mode(&app, next), both("acceptEdits"));
}

fn permission_footer(app: &mut Cagents, card: CardId) -> make_default::DefaultFooter {
    let target = chat_runtime(app, card).target;
    drop(app.handle_chat_ui(Action::PermissionPicker(target, true)));
    app.default_footer(chat_runtime(app, card)).unwrap()
}

/// The permission menu makes the chat's mode the default, which another
/// choice leaves alone, and removes it again.
#[test]
fn a_default_made_in_the_permission_menu_stays_until_it_is_removed_there() {
    use make_default::Press;
    let provider = Provider::Claude;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = draft_chat_for_provider(&mut app, provider);
    settle_draft_permission(&mut app, card);
    let target = chat_runtime(&app, card).target;
    let part = DefaultPart::PermissionMode;
    choose_mode(&mut app, card, "acceptEdits");
    let footer = permission_footer(&mut app, card);
    assert_eq!(footer.press, Some(Press::Make));
    assert_eq!(
        footer.text,
        "New Claude Code chats start with what you used last."
    );
    drop(app.handle_chat_ui(Action::MakeDefault(target, part)));
    let footer = permission_footer(&mut app, card);
    assert_eq!(footer.press, Some(Press::Remove));
    assert!(
        footer
            .text
            .starts_with("Default for new Claude Code chats\n")
    );
    assert!(!footer.warns);

    choose_mode(&mut app, card, "manual");
    assert_eq!(
        app.settings.chat_permission_mode(provider),
        Some("acceptEdits")
    );
    assert_eq!(permission_footer(&mut app, card).press, Some(Press::Make));
    // No default was made of the model, or for another agent.
    let defaults = app.new_chat_defaults();
    assert!(!defaults.sets_start() && !defaults.sets_permission_mode(Provider::Codex));

    choose_mode(&mut app, card, "acceptEdits");
    drop(app.handle_chat_ui(Action::RemoveDefault(target, part)));
    assert!(!app.new_chat_defaults().are_set());
    choose_mode(&mut app, card, "manual");
    assert_eq!(app.settings.chat_permission_mode(provider), Some("manual"));
}

/// Before and after, the menu says that new chats here skip approval checks
/// and that none started elsewhere does.
#[test]
fn a_default_that_skips_approvals_says_where_it_holds() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = draft_chat_for_provider(&mut app, Provider::Claude);
    settle_draft_permission(&mut app, card);
    choose_mode(&mut app, card, "bypassPermissions");
    let target = chat_runtime(&app, card).target;
    let footer = permission_footer(&mut app, card);
    assert!(footer.warns);
    assert_eq!(
        footer.text,
        "New Claude Code chats you start here will skip approval checks, but not those from your phone, the command line or automations."
    );
    drop(app.handle_chat_ui(Action::MakeDefault(target, DefaultPart::PermissionMode)));
    let footer = permission_footer(&mut app, card);
    assert!(footer.warns);
    assert!(footer.text.contains("not those from your phone"));
    let elsewhere = crate::new_agents::Defaults::elsewhere(&app.settings);
    assert_eq!(elsewhere.chosen_permission_mode(Provider::Claude), None);
    assert!(!elsewhere.sets_permission_mode(Provider::Claude));

    // Chosen in the settings of an older cagents, it does reach them.
    let mut app = crate::app::tests::context_inspector_test_app(false);
    set_defaults(&mut app, |settings| {
        settings.set_chat_permission_mode(Provider::Claude, "bypassPermissions");
    });
    let card = draft_chat_for_provider(&mut app, Provider::Claude);
    settle_draft_permission(&mut app, card);
    let footer = permission_footer(&mut app, card);
    assert!(footer.warns);
    assert_eq!(
        footer.text,
        "New Claude Code chats skip approval checks, also from your phone and the command line."
    );
}

/// The model menu makes the agent, its model and effort one default.
#[test]
fn a_default_made_in_the_model_menu_is_where_new_chats_start() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = draft_chat_for_provider(&mut app, Provider::Claude);
    let target = chat_runtime(&app, card).target;
    let choose = |app: &mut Cagents, provider, model: &str| {
        drop(app.handle_chat_ui(Action::DraftModel(target, provider, Some(model.into()))));
    };
    choose(&mut app, Provider::Claude, "default-model");
    drop(app.handle_chat_ui(Action::MakeDefault(target, DefaultPart::Model)));
    choose(&mut app, Provider::Codex, "other-model");
    assert_eq!(app.settings.new_agent_harness(), Some(Provider::Claude));
    assert_eq!(app.preferred_chat_provider(), Provider::Claude);
    assert_eq!(
        app.settings
            .chat_model_preference(Provider::Claude)
            .map(|(model, _)| model),
        Some("default-model")
    );
    drop(app.handle_chat_ui(Action::RemoveDefault(target, DefaultPart::Model)));
    assert!(!app.new_chat_defaults().are_set());
}

/// Starting with what was used last, the agent a draft was moved to is the
/// one a chat with no other open starts on.
#[test]
fn the_agent_used_last_starts_the_next_chat_once_none_is_open() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    assert_eq!(app.preferred_chat_provider(), Provider::Codex);
    let card = draft_chat_for_provider(&mut app, Provider::Codex);
    let target = chat_runtime(&app, card).target;
    drop(app.update(Message::ChatUi(Action::DraftModel(
        target,
        Provider::Claude,
        None,
    ))));
    assert_eq!(app.settings.new_agent_harness(), Some(Provider::Claude));
    let empty = {
        let mut empty = crate::app::tests::context_inspector_test_app(false);
        empty.settings = app.settings.clone();
        empty
    };
    assert_eq!(empty.preferred_chat_provider(), Provider::Claude);
}

/// A new chat nobody has touched starts with defaults as they are set. One
/// whose text, model, permissions or account are the person's keeps them.
#[test]
fn only_an_untouched_new_chat_takes_defaults_set_later() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let untouched = draft_chat_for_provider(&mut app, Provider::Codex);
    let picked = draft_chat_for_provider(&mut app, Provider::Codex);
    choose_mode(&mut app, picked, "readOnly");
    let written = draft_chat_for_provider(&mut app, Provider::Codex);
    let target = chat_runtime(&app, written).target;
    app.chat_runtime_mut(target)
        .unwrap()
        .replace_draft(text_editor::Content::with_text("Fix the build"));
    let on_account = draft_chat_for_provider(&mut app, Provider::Codex);
    let target = chat_runtime(&app, on_account).target;
    let account = app.default_account(Provider::Codex).id();
    drop(app.choose_chat_account(target, account));

    set_defaults(&mut app, |settings| {
        settings.set_new_agent_harness(Some(Provider::Claude));
        settings.set_chat_permission_mode(Provider::Claude, "manual");
    });
    settle_draft_permission(&mut app, untouched);
    assert_eq!(
        chat_runtime(&app, untouched).session.launch.provider,
        Provider::Claude
    );
    assert_eq!(draft_mode(&app, untouched), both("manual"));
    assert_eq!(draft_mode(&app, picked), both("readOnly"));
    assert_eq!(
        chat_runtime(&app, written).session.launch.provider,
        Provider::Codex
    );
    let launch = &chat_runtime(&app, on_account).session.launch;
    assert_eq!(launch.provider, Provider::Codex);
    assert_eq!(
        crate::account::routing::Hold::recorded(&launch.recipe),
        Some(crate::account::routing::Hold::Pinned)
    );
}

/// Resetting every setting takes the defaults for new chats back from the ones
/// nobody has touched, and a reset that couldn't be saved gives them back.
#[test]
fn an_untouched_new_chat_follows_a_reset_and_its_undoing() {
    let provider = Provider::Claude;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.toml");
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.settings_path = Some(path.clone());
    app.settings_write_blocked = false;
    let starts_with = |app: &Cagents, card| {
        let (provider, model, reasoning) = chosen_model(app, card);
        (
            provider,
            model.map(str::to_owned),
            reasoning.map(str::to_owned),
            draft_mode(app, card),
        )
    };
    let untouched = draft_chat_for_provider(&mut app, provider);
    settle_draft_permission(&mut app, untouched);
    let built_in = starts_with(&app, untouched);

    set_defaults(&mut app, |settings| {
        settings.set_new_agent_harness(Some(provider));
        settings.set_chat_model_preference(
            provider,
            Some("default-model".into()),
            Some("high".into()),
        );
        settings.set_chat_permission_mode(provider, "acceptEdits");
    });
    settle_draft_permission(&mut app, untouched);
    let set = starts_with(&app, untouched);
    assert_eq!(
        set,
        (
            provider,
            Some("default-model".into()),
            Some("high".into()),
            both("acceptEdits"),
        )
    );
    assert_ne!(set, built_in);

    let picked = draft_chat_for_provider(&mut app, provider);
    settle_draft_permission(&mut app, picked);
    choose_mode(&mut app, picked, "bypassPermissions");
    let picked_start = starts_with(&app, picked);
    assert_eq!(picked_start.3, both("bypassPermissions"));
    let written = draft_chat_for_provider(&mut app, provider);
    settle_draft_permission(&mut app, written);
    let target = chat_runtime(&app, written).target;
    app.chat_runtime_mut(target)
        .unwrap()
        .replace_draft(text_editor::Content::with_text("Fix the build"));

    // Nothing can be saved where a folder is.
    std::fs::create_dir(&path).unwrap();
    drop(app.reset_settings_keeping(None));
    settle_draft_permission(&mut app, untouched);
    assert_eq!(starts_with(&app, untouched), built_in);
    assert_eq!(starts_with(&app, picked), picked_start);
    assert_eq!(starts_with(&app, written), set);

    // The reset's own save, whose task was dropped above.
    app.settings_persistence.mark_reset_pending();
    let save = app.capture_settings_save().unwrap();
    let generation = save.generation;
    let result = save.run();
    assert!(result.is_err());
    drop(app.update(Message::SettingsSaved { generation, result }));
    settle_draft_permission(&mut app, untouched);
    assert_eq!(starts_with(&app, untouched), set);
    assert_eq!(starts_with(&app, picked), picked_start);
    assert_eq!(starts_with(&app, written), set);
}

/// A window of another device starts chats with the defaults set on it, and
/// leaves this computer's own choices alone while it does.
#[test]
fn a_device_s_set_defaults_start_its_windows_chats() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.settings
        .set_chat_permission_mode(Provider::Claude, "acceptEdits");
    let here = app.settings.clone();
    let mut there = AppSettings::default();
    there.new_agents.start_with = crate::settings::StartWith::Fixed;
    there.set_new_agent_harness(Some(Provider::Claude));
    there.set_chat_permission_mode(Provider::Claude, "manual");
    drop(app.take_device_new_agents(Some(crate::new_agents::Defaults::of(&there))));

    assert_eq!(app.preferred_chat_provider(), Provider::Claude);
    let card = draft_chat_for_provider(&mut app, Provider::Claude);
    settle_draft_permission(&mut app, card);
    assert_eq!(draft_mode(&app, card), both("manual"));
    choose_mode(&mut app, card, "bypassPermissions");
    assert_eq!(app.settings, here);

    drop(app.take_device_new_agents(None));
    let card = draft_chat_for_provider(&mut app, Provider::Claude);
    settle_draft_permission(&mut app, card);
    assert_eq!(draft_mode(&app, card), both("acceptEdits"));
}

/// Permissions to choose before a chat can start are told over a model its
/// account doesn't list, which waits its turn.
#[test]
fn permissions_to_choose_are_told_before_an_unlisted_model() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = draft_chat_for_provider(&mut app, Provider::Claude);
    let target = chat_runtime(&app, card).target;
    let runtime = app.chat_runtime_mut(target).unwrap();
    let account = Account::system(Provider::Claude).id();
    let unlisted = || {
        Some((
            composer_note::Standing::Unlisted {
                account: account.clone(),
                model: "early".into(),
                kept: true,
            },
            "Work doesn't list early.".to_owned(),
        ))
    };
    Arc::make_mut(&mut runtime.snapshot).selected_model = Some("early".into());
    let choose = crate::new_agents::Replaced::Permission {
        provider: Provider::Claude,
        chosen: "retired".into(),
        used: None,
    };
    let said = choose.sentence();

    runtime.note_unlisted_model(unlisted());
    runtime.note_replaced(vec![choose.clone()]);
    runtime.note_unlisted_model(unlisted());
    assert_eq!(runtime.composer_note(), Some(said.as_str()));
    assert_eq!(runtime.noted_replacement(), Some(&choose));

    runtime.note_replaced(Vec::new());
    runtime.note_unlisted_model(unlisted());
    assert_eq!(runtime.composer_note(), Some("Work doesn't list early."));
    assert_eq!(runtime.noted_replacement(), None);
}

/// Two Codex homes don't have to trust the same projects. A draft that shows
/// what its own home allows starts there, rather than coming back from the
/// other on every Send.
#[test]
fn a_codex_draft_stays_where_its_permissions_hold() {
    use super::tests::{assert_send_refusal, report_codex_quota};
    use crate::account::{AccountHome, registry::Registry};

    let provider = Provider::Codex;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let project = root.join("project");
    std::fs::create_dir(&project).unwrap();
    let trusted = format!(
        "[projects.\"{}\"]\ntrust_level = \"trusted\"\n",
        project.display()
    );
    let mut registry = Registry::default();
    let mut linked = |label, config: &str| {
        let path = root.join(label);
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("config.toml"), config).unwrap();
        let key = registry
            .link(provider, uuid::Uuid::new_v4(), path.clone(), None, None, 1)
            .unwrap();
        Account {
            provider,
            home: AccountHome::Linked { key, path },
        }
    };
    let shown = linked("shown", &trusted);
    let other = linked("other", "");
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let (writer, _) = crate::session::SessionRuntime::open(
        root.join("state.sqlite3"),
        crate::model::BootId::new("codex-permissions-elsewhere"),
    )
    .unwrap();
    app.session = Some(writer);
    app.account_ui.set_registry(registry);
    let card = draft_chat_for_provider(&mut app, provider);
    let target = chat_runtime(&app, card).target;
    let runtime = app.chat_runtime_mut(target).unwrap();
    let recipe = &mut runtime.session.launch.recipe;
    recipe.working_directory.clone_from(&project);
    recipe
        .environment
        .insert(account::routing::AUTOMATIC_MARKER.into(), "1".into());
    bind_chat_account(recipe, &shown).unwrap();
    let mode = cagents_project_trust::draft_permission::draft(recipe, provider);
    assert_eq!(mode.as_deref(), Some("workspaceWrite"));
    runtime
        .draft_permission
        .select(provider, &runtime.session.launch.recipe, mode.clone());
    Arc::make_mut(&mut runtime.snapshot).permission_mode = mode;
    let prompt = "Edit where this project is trusted";
    runtime.replace_draft(text_editor::Content::with_text(prompt));
    let session = runtime.session.clone();
    app.replace_chat_conversation(card, session);
    assert!(app.draft_routes_through_daemon(target));

    let elsewhere = |app: &Cagents| app.permissions_elsewhere(chat_runtime(app, card));
    assert!(!elsewhere(&app).unwrap().kept_on(&other.id()));
    assert!(elsewhere(&app).unwrap().kept_on(&shown.id()));
    let configure_other =
        |config: &str| std::fs::write(root.join("other").join("config.toml"), config).unwrap();
    configure_other(&trusted);
    assert!(elsewhere(&app).unwrap().kept_on(&other.id()));
    let set_mode = |app: &mut Cagents, mode: &str| {
        let runtime = app.chat_runtime_mut(target).unwrap();
        Arc::make_mut(&mut runtime.snapshot).permission_mode = Some(mode.into());
    };
    // Naming a read-only sandbox narrows what allows changes and leaves the
    // approval policy, and won't stand in for permissions nobody can tell.
    let untrusted = format!(
        "[projects.\"{}\"]\ntrust_level = \"untrusted\"\n",
        project.display()
    );
    set_mode(&mut app, "readOnly");
    for (config, kept) in [
        ("", true),
        (trusted.as_str(), true),
        (untrusted.as_str(), false),
        (
            "approval_policy = \"untrusted\"\nsandbox_mode = \"read-only\"\n",
            false,
        ),
        ("default_permissions = \":read-only\"\n", false),
    ] {
        configure_other(config);
        assert_eq!(
            elsewhere(&app).unwrap().kept_on(&other.id()),
            kept,
            "{config}"
        );
    }
    set_mode(&mut app, "never/read-only");
    configure_other(&trusted);
    assert!(!elsewhere(&app).unwrap().kept_on(&other.id()));
    set_mode(&mut app, "workspaceWrite");

    let send = |app: &mut Cagents| {
        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        let receipt = Arc::clone(&app.chat_ui.capacity_routes[&target].receipt);
        drop(app.handle_chat_ui(Action::CapacityRouted(
            target,
            receipt,
            CapacityRouteOutcome::OtherPermissions,
        )));
    };
    // The account shown is out, so nothing starts and the message stays.
    report_codex_quota(&mut app, &shown.id(), false);
    assert_send_refusal(target, SendRefusal::PermissionModeChanged, prompt, || {
        send(&mut app);
    });
    assert!(!app.chat_ui.draft_checkpoints.contains_key(&card));

    report_codex_quota(&mut app, &shown.id(), true);
    send(&mut app);
    let checkpoint = &app.chat_ui.draft_checkpoints[&card];
    assert_eq!(
        app.chat_account(provider, &checkpoint.candidate.launch.recipe),
        Some(shown.id())
    );
    assert!(!checkpoint.automatic_account);
}
