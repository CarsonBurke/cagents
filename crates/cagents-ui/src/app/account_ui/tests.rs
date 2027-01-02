use super::*;
use crate::account::{SignInName, WindowKind};
use crate::app::tests::context_inspector_test_app;

/// A window that shows no accounts until a test has it show some: with a
/// project to choose, its start page lists no agents.
fn app_without_accounts_shown() -> Cagents {
    let mut app = context_inspector_test_app(false);
    app.sidebar_model = sidebar::test_support::panel_model();
    app
}

const NOW: Millis = 1_790_000_000_000;

#[test]
fn accounts_that_share_a_home_each_get_its_models() {
    let provider = Provider::Claude;
    let system = Account::system(provider).id();
    let managed = Account::managed(provider, uuid::Uuid::from_u128(1), "/shared".into()).id();
    let listed = CatalogObservation::from(crate::account::cache::Catalog {
        models: Vec::new(),
        observed_at: 10,
        default_model: None,
        reasoning_defaults: Default::default(),
    });
    let cached = BTreeMap::from([("claude:/shared".to_owned(), listed.clone())]);
    let catalogs = account_catalogs(
        &cached,
        [
            (provider, system.clone(), Some("claude:/shared")),
            (provider, managed.clone(), Some("claude:/shared")),
        ],
    );
    assert_eq!(
        catalogs[&provider],
        BTreeMap::from([(system, listed.clone()), (managed, listed)])
    );
}

#[test]
fn hidden_explicit_account_policy_waits_for_the_authoritative_startup_read() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path());
    store
        .update(|registry| {
            for provider in Account::PROVIDERS {
                registry.set_default(&Account::system(provider));
            }
        })
        .unwrap();
    let mut app = app_without_accounts_shown();
    app.account_ui = State::new(None, Some(store.clone()), None).into();
    app.settings.show_status_bar = false;
    app.refresh_ui.focused = true;
    assert!(!app.account_ui.registry_ready);
    assert!(
        app.account_ui.registry.automatic(Provider::Codex),
        "constructor policy is only a placeholder"
    );
    assert!(app.utility_card(&CardKind::Accounts).is_none());
    // These are the actual focus and tick scheduling paths. Their returned
    // provider/registry futures remain unpolled in this regression.
    drop(app.accounts_focus_changed(true, true));
    drop(app.update(Message::AccountUi(Action::Tick)));
    assert!(
        app.account_ui
            .accounts
            .iter()
            .all(|state| !state.schedule().in_flight(now_ms()) && state.queued.is_none())
    );
    let registry = store.load().unwrap();
    drop(
        app.update(Message::AccountUi(Action::Loaded(Box::new(Loaded {
            generation: app.account_ui.discovery_generation,
            registry: Ok(registry.clone()),
            restored: Account::PROVIDERS
                .into_iter()
                .map(|provider| Restored {
                    id: Account::system(provider).id(),
                    present: true,
                    entry: None,
                })
                .collect(),
            catalogs: BTreeMap::new(),
            account_catalogs: BTreeMap::new(),
            installed: BTreeMap::new(),
            provisional: false,
        })))),
    );
    assert!(app.account_ui.registry_ready);
    assert_eq!(app.account_ui.registry, registry);
    assert!(!app.accounts_surface_visible());
    drop(app.accounts_focus_changed(true, true));
    drop(app.update(Message::AccountUi(Action::Tick)));
    assert!(
        app.account_ui
            .accounts
            .iter()
            .all(|state| !state.schedule().in_flight(now_ms()) && state.queued.is_none())
    );
    let id = Account::system(Provider::Codex).id();
    drop(app.update(Message::AccountUi(Action::Refresh(id.clone()))));
    app.settle_discovery_for_test();
    assert!(
        app.account_ui
            .account(&id)
            .unwrap()
            .schedule()
            .in_flight(now_ms()),
        "explicit refresh remains available under hidden explicit defaults"
    );
}

#[test]
fn antigravity_automatic_usage_checks_need_a_visible_chat_and_an_enabled_cli() {
    for (show_chat, installed, enabled) in [
        (false, true, true),
        (true, false, true),
        (true, true, false),
        (true, true, true),
    ] {
        let mut app = app_without_accounts_shown();
        app.settings.show_status_bar = false;
        app.refresh_ui.focused = true;
        app.account_ui
            .add_managed_fixture(Provider::Antigravity, 109);
        app.account_ui.registry_ready = true;
        for provider in [Provider::Claude, Provider::Codex] {
            app.account_ui
                .registry
                .set_default(&Account::system(provider));
        }
        app.account_ui
            .installed
            .insert(Provider::Antigravity, installed);
        app.settings
            .set_uses_provider(Provider::Antigravity, enabled);
        app.account_ui.set_turned_off(&app.settings);
        assert!(app.account_ui.registry.automatic(Provider::Antigravity));

        if show_chat {
            app.workspace.resize_viewport(1_600.0);
            let draft = app
                .new_draft_session(Provider::Antigravity, "/fixture".into())
                .unwrap();
            drop(app.insert_chat_card(draft, None, None));
            let card = app.workspace.focused().unwrap();
            assert_eq!(
                app.workspace.visibility(card),
                Some(VisibilityClass::Visible)
            );
        }

        drop(app.probe_accounts(Trigger::Focus));
        assert_eq!(
            app.account_ui.accounts.iter().any(|state| {
                state.account.provider == Provider::Antigravity
                    && (state.probe.pending_for_test().is_some() || state.queued.is_some())
            }),
            show_chat && installed && enabled,
            "visible chat: {show_chat}, installed: {installed}, enabled: {enabled}"
        );
        assert!(
            app.account_ui
                .accounts
                .iter()
                .filter(|state| state.account.provider != Provider::Antigravity)
                .all(|state| state.probe.pending_for_test().is_none() && state.queued.is_none())
        );
    }
}

#[test]
fn antigravity_limit_reports_only_probe_visible_enabled_accounts() {
    let provider = Provider::Antigravity;
    for (visible, installed, enabled) in [
        (true, true, true),
        (false, true, true),
        (true, false, true),
        (true, true, false),
    ] {
        let mut app = app_without_accounts_shown();
        app.settings.show_status_bar = visible;
        app.settings.set_uses_provider(provider, enabled);
        app.account_ui.set_turned_off(&app.settings);
        app.account_ui.set_cli_for_test(provider, installed);
        app.refresh_ui.focused = true;
        let id = app.account_ui.add_managed_fixture(provider, 111);
        app.account_ui.registry_ready = true;
        let account = &app.account_ui.account(&id).unwrap().account;
        let session = crate::chat::fresh_session(
            provider,
            crate::model::TerminalId::new(),
            "/fixture".into(),
            account,
        )
        .unwrap();

        drop(app.account_limit_reported(provider, &session.launch.recipe));
        let state = app.account_ui.account(&id).unwrap();
        assert_eq!(
            state.probe.pending_for_test().is_some(),
            visible && installed && enabled
        );
        assert!(state.queued.is_none());
        assert!(state.limit_refresh_identity.is_none());
        assert!(state.limit_wake.is_none());
        assert!(
            app.account_ui
                .pending_probe_for_test(&Account::system(provider).id())
                .is_none()
        );

        if !visible {
            assert!(app.probe_account(&id, Trigger::Manual, now_ms()).is_some());
        }
    }
}

#[test]
fn an_antigravity_limit_wake_rechecks_visibility_and_provider_availability() {
    let provider = Provider::Antigravity;
    for (visible, installed, enabled) in [
        (true, true, true),
        (false, true, true),
        (true, false, true),
        (true, true, false),
    ] {
        let mut app = app_without_accounts_shown();
        app.settings.show_status_bar = true;
        app.account_ui.set_cli_for_test(provider, true);
        app.refresh_ui.focused = true;
        let id = app.account_ui.add_managed_fixture(provider, 112);
        app.account_ui.registry_ready = true;
        let account = &app.account_ui.account(&id).unwrap().account;
        let session = crate::chat::fresh_session(
            provider,
            crate::model::TerminalId::new(),
            "/fixture".into(),
            account,
        )
        .unwrap();
        let now = now_ms();
        let state = app.account_ui.account_mut(&id).unwrap();
        state.schedule_for_test().start(Trigger::Limit, now);
        state.schedule_for_test().succeed(now);
        drop(app.account_limit_reported(provider, &session.launch.recipe));

        let state = app.account_ui.account_mut(&id).unwrap();
        let (generation, _) = state.limit_wake.expect("the rejected account has a retry");
        let owner = state.owner;
        state
            .schedule_for_test()
            .start(Trigger::Limit, now - schedule::LIMIT_DEBOUNCE);
        state.schedule_for_test().succeed(now);
        app.settings.show_status_bar = visible;
        app.settings.set_uses_provider(provider, enabled);
        app.account_ui.set_turned_off(&app.settings);
        app.account_ui.set_cli_for_test(provider, installed);
        drop(app.update_account_ui(Action::LimitReady {
            id: id.clone(),
            owner,
            generation,
        }));

        let state = app.account_ui.account(&id).unwrap();
        assert_eq!(
            state.probe.pending_for_test().is_some(),
            visible && installed && enabled
        );
        assert!(state.queued.is_none());
        assert!(state.limit_refresh_identity.is_none());
        assert!(state.limit_wake.is_none());
    }
}

#[test]
fn an_antigravity_probe_completion_drops_background_checks_after_the_surface_closes() {
    let mut app = app_without_accounts_shown();
    let provider = Provider::Antigravity;
    app.settings.show_status_bar = true;
    app.settings.set_uses_provider(provider, true);
    app.refresh_ui.focused = true;
    app.account_ui.add_managed_fixture(provider, 110);
    app.account_ui.registry_ready = true;
    app.account_ui.set_cli_for_test(provider, true);

    drop(app.probe_accounts(Trigger::Focus));
    let ticket = app
        .account_ui
        .of(provider)
        .find_map(|state| state.probe.pending_for_test())
        .expect("one Antigravity account starts a probe");
    let queued = app
        .account_ui
        .of(provider)
        .find(|state| state.queued == Some(Trigger::Focus))
        .expect("the other account is queued while the provider is busy")
        .id
        .clone();

    app.settings.show_status_bar = false;
    drop(app.update(Message::AccountUi(Action::ProbeFinished(
        ticket.answered(Outcome::Busy, false),
    ))));
    let state = app.account_ui.account(&queued).unwrap();
    assert!(state.probe.pending_for_test().is_none() && state.queued.is_none());
}

#[test]
fn a_successful_empty_registry_read_releases_normal_automatic_probes() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path());
    let mut app = context_inspector_test_app(false);
    app.account_ui = State::new(None, Some(store.clone()), None).into();
    app.settings.show_status_bar = false;
    app.refresh_ui.focused = true;
    let id = Account::system(Provider::Codex).id();
    let owner = app.account_ui.account(&id).unwrap().owner;
    drop(app.accounts_focus_changed(true, true));
    drop(app.update(Message::AccountUi(Action::Tick)));
    assert!(
        !app.account_ui
            .account(&id)
            .unwrap()
            .schedule()
            .in_flight(now_ms())
    );
    // A genuinely absent private registry file is an authoritative default,
    // unlike the equal-valued in-memory constructor placeholder.
    let registry = store.load().unwrap();
    assert_eq!(registry, Registry::default());
    drop(
        app.update(Message::AccountUi(Action::Loaded(Box::new(Loaded {
            generation: app.account_ui.discovery_generation,
            registry: Ok(registry),
            restored: Vec::new(),
            catalogs: BTreeMap::new(),
            account_catalogs: BTreeMap::new(),
            installed: BTreeMap::new(),
            provisional: false,
        })))),
    );
    assert!(app.account_ui.registry_ready);
    assert_eq!(app.account_ui.account(&id).unwrap().owner, owner);
    assert!(
        app.account_ui
            .accounts
            .iter()
            .filter(|state| state.account.provider != Provider::Antigravity)
            .all(|state| state.schedule().in_flight(now_ms())),
        "eligible automatic accounts resume after policy admission"
    );
    let mut replaced = ProbeOwner::new(Account::system(Provider::Codex));
    let stale = replaced.start_for_test(Trigger::Manual, now_ms());
    drop(app.update(Message::AccountUi(Action::ProbeFinished(
        stale.answered(Outcome::Failed("stale owner".into()), false),
    ))));
    let account = app.account_ui.account(&id).unwrap();
    assert!(account.usage().failure.is_none());
    assert!(
        account.schedule().in_flight(now_ms()),
        "readiness does not relax stale-owner fencing"
    );
}

#[test]
fn a_startup_read_finishing_after_newer_discovery_still_releases_probes() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path());
    let mut app = context_inspector_test_app(false);
    app.account_ui = State::new(None, Some(store.clone()), None).into();
    app.settings.show_status_bar = false;
    let startup = app.account_ui.discovery_generation;
    app.refresh_ui.focused = true;
    // Focus rediscovers before the startup read answers; that newer
    // discovery completes while registry policy is still unknown.
    drop(app.accounts_focus_changed(true, true));
    assert_ne!(app.account_ui.discovery_generation, startup);
    app.settle_discovery_for_test();
    assert!(
        app.account_ui
            .accounts
            .iter()
            .all(|state| !state.schedule().in_flight(now_ms()))
    );
    drop(
        app.update(Message::AccountUi(Action::Loaded(Box::new(Loaded {
            generation: startup,
            registry: Ok(store.load().unwrap()),
            restored: Vec::new(),
            catalogs: BTreeMap::new(),
            account_catalogs: BTreeMap::new(),
            installed: BTreeMap::new(),
            provisional: false,
        })))),
    );
    assert!(app.account_ui.registry_ready);
    assert!(
        app.account_ui
            .accounts
            .iter()
            .filter(|state| state.account.provider != Provider::Antigravity)
            .all(|state| state.schedule().in_flight(now_ms())),
        "the stale startup read still admits the probes discovery held back"
    );
}

#[test]
fn failed_initial_registry_reads_stay_unready_until_a_successful_retry() {
    let mut app = context_inspector_test_app(false);
    app.account_ui = State::new(None, None, None).into();
    app.refresh_ui.focused = true;
    let id = Account::system(Provider::Claude).id();
    drop(app.update(Message::AccountUi(Action::RemoteLoaded(
        app.account_ui.discovery_generation,
        Err("device unavailable".into()),
    ))));
    assert!(!app.account_ui.registry_ready);
    drop(
        app.update(Message::AccountUi(Action::Loaded(Box::new(Loaded {
            generation: app.account_ui.discovery_generation,
            registry: Err("registry unreadable".into()),
            restored: Vec::new(),
            catalogs: BTreeMap::new(),
            account_catalogs: BTreeMap::new(),
            installed: BTreeMap::new(),
            provisional: false,
        })))),
    );
    assert!(!app.account_ui.registry_ready);
    let notices: Vec<_> = app
        .notices
        .recent()
        .filter(|entry| {
            entry.notice.message == "Couldn't read your added accounts, so they aren't listed yet."
                && entry.notice.details.as_deref() == Some("registry unreadable")
        })
        .collect();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].notice.severity, NoticeSeverity::Error);
    assert_eq!(notices[0].repeats, 1);
    assert!(app.status.is_none(), "the reducer drains the write channel");
    drop(app.accounts_focus_changed(true, true));
    drop(app.update(Message::AccountUi(Action::Tick)));
    drop(app.update(Message::AccountUi(Action::Popover(Some(id.clone())))));
    assert!(
        app.account_ui
            .accounts
            .iter()
            .all(|state| !state.schedule().in_flight(now_ms()) && state.queued.is_none())
    );
    drop(app.update(Message::AccountUi(Action::Refresh(id.clone()))));
    app.settle_discovery_for_test();
    assert!(
        app.account_ui
            .account(&id)
            .unwrap()
            .schedule()
            .in_flight(now_ms()),
        "an explicit manual request does not silently admit default policy"
    );
    assert!(!app.account_ui.registry_ready);
    let count = app.account_ui.accounts.len();
    drop(app.update(Message::AccountUi(Action::RegistryLoaded(Err(
        "still unreadable".into(),
    )))));
    assert!(!app.account_ui.registry_ready);
    assert!(app.notices.has(NoticeKey::AccountsRead));
    drop(app.update(Message::AccountUi(Action::RegistryLoaded(Ok(
        Box::default(),
    )))));
    assert_eq!(app.account_ui.accounts.len(), count);
    assert!(app.account_ui.registry_ready);
    assert!(
        !app.notices.has(NoticeKey::AccountsRead),
        "the accounts are listed now"
    );
    let other = Account::system(Provider::Codex).id();
    assert!(
        app.account_ui
            .account(&other)
            .unwrap()
            .schedule()
            .in_flight(now_ms()),
        "a successful retry admits eligible probes even with unchanged account count"
    );
}

#[test]
fn saved_local_link_removal_and_sign_in_withdraw_unread_accounts_notice() {
    let fail_read = |app: &mut Cagents| {
        drop(
            app.update(Message::AccountUi(Action::Loaded(Box::new(Loaded {
                generation: app.account_ui.discovery_generation,
                registry: Err("registry unreadable".into()),
                restored: Vec::new(),
                catalogs: BTreeMap::new(),
                account_catalogs: BTreeMap::new(),
                installed: BTreeMap::new(),
                provisional: false,
            })))),
        );
        assert!(app.notices.has(NoticeKey::AccountsRead));
    };
    let push_login = |app: &mut Cagents, key_num: u128, phase: LoginPhase| {
        let key = uuid::Uuid::from_u128(key_num);
        let mut login = Login::new(
            Provider::Claude,
            key,
            PathBuf::from("/cagents-fixture/accounts/claude").join(key.to_string()),
        );
        login.phase = phase;
        app.account_ui.logins.push(login);
        key
    };

    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("home");
    std::fs::create_dir(&home).unwrap();
    let home = home.canonicalize().unwrap();

    // LinkReady after an initial read failure clears AccountsRead only on Ok.
    let mut app = context_inspector_test_app(false);
    app.account_ui = State::new(None, None, None).into();
    fail_read(&mut app);
    assert!(!app.account_ui.registry_ready);
    let mut linked = app.account_ui.registry.clone();
    let linked_key = linked
        .link(Provider::Codex, uuid::Uuid::new_v4(), home, None, None, 1)
        .unwrap();
    drop(app.update(Message::AccountUi(Action::LinkReady {
        key: linked_key,
        result: Err(RequestError::Failed("not linked".into())),
    })));
    assert!(app.notices.has(NoticeKey::AccountsRead));
    drop(app.update(Message::AccountUi(Action::LinkReady {
        key: linked_key,
        result: Ok(Box::new(linked)),
    })));
    assert!(app.account_ui.registry_ready);
    assert!(!app.notices.has(NoticeKey::AccountsRead));
    assert!(app.notices.has(NoticeKey::AccountLink));

    // Removed after a refresh read failure clears AccountsRead on Ok (with or
    // without left-behind files), and leaves it standing on Err.
    let linked_id = app
        .account_ui
        .accounts
        .iter()
        .find(|state| state.account.registry_key() == Some(linked_key))
        .unwrap()
        .id
        .clone();
    fail_read(&mut app);
    drop(app.update(Message::AccountUi(Action::Removed {
        id: linked_id.clone(),
        result: Err(RequestError::Refused(Refusal::Busy)),
    })));
    assert!(app.notices.has(NoticeKey::AccountsRead));
    let mut after_remove = app.account_ui.registry.clone();
    let _ = after_remove.unregister(linked_key);
    assert!(after_remove.find(linked_key).is_none());
    drop(app.update(Message::AccountUi(Action::Removed {
        id: linked_id.clone(),
        result: Ok(Box::new((after_remove, None))),
    })));
    assert!(app.account_ui.account(&linked_id).is_none());
    assert!(!app.notices.has(NoticeKey::AccountsRead));

    let extra_id = app.account_ui.add_managed_fixture(Provider::Claude, 1000);
    fail_read(&mut app);
    let mut without_extra = app.account_ui.registry.clone();
    let _ = without_extra.unregister(uuid::Uuid::from_u128(1000));
    drop(app.update(Message::AccountUi(Action::Removed {
        id: extra_id.clone(),
        result: Ok(Box::new((without_extra, Some("files kept".into())))),
    })));
    assert!(!app.notices.has(NoticeKey::AccountsRead));
    assert!(app.notices.has(NoticeKey::AccountRemove(extra_id)));

    // LoginSettled clears AccountsRead when a saved registry is returned.
    let mut app = context_inspector_test_app(false);
    app.account_ui = State::new(None, None, None).into();
    fail_read(&mut app);
    let reg_key = push_login(&mut app, 1001, LoginPhase::Settling);
    let mut registered = app.account_ui.registry.clone();
    registered
        .register(
            registry::Registered {
                key: reg_key,
                provider: Provider::Claude,
                linked_home: None,
                label: None,
                email: Some("new@example.com".into()),
                organization: None,
                added_at: NOW,
            },
            &[],
        )
        .unwrap();
    drop(app.update(Message::AccountUi(Action::LoginSettled {
        key: reg_key,
        result: Ok(Box::new(Settled::Registered {
            registry: registered,
            identity: None,
            snapshot: None,
        })),
    })));
    assert!(app.account_ui.registry_ready);
    assert!(!app.notices.has(NoticeKey::AccountsRead));

    fail_read(&mut app);
    let existing = Account::system(Provider::Claude).id();
    let dup_none = push_login(&mut app, 1002, LoginPhase::Settling);
    drop(app.update(Message::AccountUi(Action::LoginSettled {
        key: dup_none,
        result: Ok(Box::new(Settled::Duplicate {
            existing: existing.clone(),
            registry: None,
        })),
    })));
    assert!(app.notices.has(NoticeKey::AccountsRead));

    let dup_some = push_login(&mut app, 1003, LoginPhase::Settling);
    let saved = app.account_ui.registry.clone();
    drop(app.update(Message::AccountUi(Action::LoginSettled {
        key: dup_some,
        result: Ok(Box::new(Settled::Duplicate {
            existing,
            registry: Some(saved),
        })),
    })));
    assert!(!app.notices.has(NoticeKey::AccountsRead));

    fail_read(&mut app);
    let abandoned_none = push_login(&mut app, 1004, LoginPhase::Discarding);
    drop(app.update(Message::AccountUi(Action::LoginSettled {
        key: abandoned_none,
        result: Ok(Box::new(Settled::Abandoned(None))),
    })));
    assert!(app.notices.has(NoticeKey::AccountsRead));

    let abandoned_some = push_login(&mut app, 1005, LoginPhase::Discarding);
    let saved = app.account_ui.registry.clone();
    drop(app.update(Message::AccountUi(Action::LoginSettled {
        key: abandoned_some,
        result: Ok(Box::new(Settled::Abandoned(Some(saved)))),
    })));
    assert!(!app.notices.has(NoticeKey::AccountsRead));
}

#[test]
fn an_explicit_login_can_finish_while_unrelated_initial_probes_wait() {
    let mut app = context_inspector_test_app(false);
    app.account_ui = State::new(None, None, None).into();
    app.refresh_ui.focused = true;
    let id = Account::system(Provider::Codex).id();
    let other = Account::system(Provider::Claude).id();
    let before = app.account_ui.probe_owner(&id).unwrap();
    let stale = app
        .account_ui
        .begin_probe_for_test(&id, Trigger::Focus, now_ms());
    // Real existing-account login admission; the terminal task is unpolled.
    drop(app.open_login(&id, Provider::Codex, true, Ok("/tools/codex".into())));
    let state = app.account_ui.account(&id).unwrap();
    let owner = state.owner;
    assert_ne!(owner, before);
    assert!(state.sign_in_terminal.is_some());
    assert!(
        !state.probe.profile_pending(),
        "Codex login does not enter Claude profile verification"
    );
    assert!(state.schedule().awaiting_login(now_ms()));
    drop(app.accounts_focus_changed(true, true));
    drop(app.update(Message::AccountUi(Action::Tick)));
    assert!(!app.account_ui.registry_ready);
    assert!(
        app.account_ui
            .account(&id)
            .unwrap()
            .schedule()
            .in_flight(now_ms())
    );
    let unrelated = app.account_ui.account(&other).unwrap();
    assert!(!unrelated.schedule().in_flight(now_ms()) && unrelated.queued.is_none());
    let ticket = app
        .account_ui
        .pending_probe_for_test(&id)
        .expect("the explicit sign-in admitted this probe");
    drop(app.update(Message::AccountUi(Action::ProbeFinished(
        stale.answered(Outcome::Failed("stale pre-login reply".into()), false),
    ))));
    assert!(
        app.account_ui
            .account(&id)
            .unwrap()
            .schedule()
            .awaiting_login(now_ms())
    );
    drop(
        app.update(Message::AccountUi(Action::ProbeFinished(ticket.answered(
            Outcome::Answered {
                catalog: None,
                identity: Some(Identity {
                    email: Some("signed-in@example.com".into()),
                    ..Identity::default()
                }),
                snapshot: Box::new(UsageSnapshot::state(UsageStatus::Ok, "signed in", now_ms())),
            },
            false,
        )))),
    );
    let state = app.account_ui.account(&id).unwrap();
    assert!(state.sign_in_terminal.is_none());
    assert!(
        !state.probe.profile_pending(),
        "Codex completion keeps its existing sign-in lifecycle"
    );
    assert!(!state.schedule().awaiting_login(now_ms()));
    assert_eq!(
        state.usage().identity.as_ref().unwrap().email.as_deref(),
        Some("signed-in@example.com")
    );
    assert!(
        !app.account_ui.registry_ready,
        "explicit intent never promotes unknown registry policy"
    );
    drop(app.accounts_focus_changed(true, true));
    drop(app.update(Message::AccountUi(Action::Tick)));
    assert!(
        app.account_ui
            .accounts
            .iter()
            .all(|state| !state.schedule().in_flight(now_ms()) && state.queued.is_none())
    );
}

#[test]
fn provider_status_does_not_treat_retained_signed_out_identity_as_available() {
    for provider in [Provider::Claude, Provider::Codex] {
        let mut state = State::new(None, None, None);
        state.now_ms = NOW;
        state.installed.insert(provider, true);
        let system = Account::system(provider).id();
        let account = state.account_mut(&system).unwrap();
        account.usage_for_test().identity = Some(Identity {
            email: Some("retained@example.com".into()),
            ..Identity::default()
        });
        account.usage_for_test().snapshot =
            Some(UsageSnapshot::state(UsageStatus::NeedsLogin, "", NOW));
        assert_eq!(state.provider_status(provider), "Signed out");
        assert_eq!(
            state
                .account(&system)
                .unwrap()
                .usage()
                .identity
                .as_ref()
                .unwrap()
                .email
                .as_deref(),
            Some("retained@example.com")
        );

        let managed = state.add_managed_fixture(provider, 910);
        let account = state.account_mut(&managed).unwrap();
        account.usage_for_test().identity = Some(Identity::default());
        account.usage_for_test().snapshot = Some(UsageSnapshot::state(UsageStatus::Ok, "", NOW));
        assert_eq!(state.provider_status(provider), "Ready");

        state.installed.insert(provider, false);
        assert_eq!(state.provider_status(provider), "Not installed");
    }
}

#[test]
fn new_work_leaves_an_account_that_is_signed_out_for_a_fresh_signed_in_plan() {
    let mut app = context_inspector_test_app(false);
    let system = Account::system(Provider::Codex);
    let managed = app.account_ui.add_managed_fixture(Provider::Codex, 101);
    let now = now_ms();
    app.account_ui
        .account_mut(&system.id())
        .unwrap()
        .usage_for_test()
        .snapshot = Some(UsageSnapshot::state(
        UsageStatus::NeedsLogin,
        "signed out",
        now,
    ));
    app.account_ui
        .account_mut(&managed)
        .unwrap()
        .usage_for_test()
        .snapshot = Some(account::codex::parse_rate_limits(
        &serde_json::json!({"ordinaryUsageAllowed": true}),
        now,
    ));
    assert_eq!(app.default_account(Provider::Codex).id(), managed);
    app.account_ui
        .account_mut(&system.id())
        .unwrap()
        .usage_for_test()
        .snapshot = Some(UsageSnapshot::state(
        UsageStatus::Unavailable,
        "Codex has not been set up",
        now,
    ));
    assert_eq!(app.default_account(Provider::Codex).id(), managed);
    // The reader's default comes first, and is left just the same.
    app.account_ui.registry.set_default(&system);
    assert_eq!(app.default_account(Provider::Codex).id(), managed);
    app.account_ui.registry.set_automatic(Provider::Codex);
    app.account_ui
        .account_mut(&managed)
        .unwrap()
        .usage_for_test()
        .snapshot
        .as_mut()
        .unwrap()
        .observed_at = now - schedule::DISPLAY_STALE_AFTER - 1;
    assert_eq!(app.default_account(Provider::Codex), system);
}

#[test]
fn device_system_home_is_preserved_in_defaults_and_resuming() {
    let mut app = context_inspector_test_app(false);
    app.account_ui
        .remote_system_homes
        .insert(Provider::Codex, "/device/home/.codex".into());
    app.account_ui.sync_accounts();
    let account = app.default_account(Provider::Codex);
    assert!(account.is_system());
    assert_eq!(account.id(), Account::system(Provider::Codex).id());
    assert_eq!(
        account.resolved_home().unwrap(),
        PathBuf::from("/device/home/.codex")
    );
    let resumed = app
        .resume_catalog_accounts()
        .into_iter()
        .find(|account| account.provider == Provider::Codex && account.is_system())
        .unwrap();
    assert_eq!(resumed.resolved_home(), account.resolved_home());
}

#[test]
fn provider_installation_probe_includes_omp_without_any_registered_accounts() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join(Provider::Omp.executable());
    std::fs::write(&path, b"#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    let installations = probe::provider_installations(Some(directory.path().as_os_str()));
    assert_eq!(installations.len(), Provider::ALL.len());
    assert_eq!(installations.get(&Provider::Omp), Some(&true));
    assert_eq!(installations.get(&Provider::Claude), Some(&false));
    assert_eq!(installations.get(&Provider::Codex), Some(&false));
    assert_eq!(installations.get(&Provider::Muse), Some(&false));
    let upstream = directory.path().join("muse-upstream");
    std::fs::write(&upstream, b"#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&upstream, std::fs::Permissions::from_mode(0o700)).unwrap();
    let installations = probe::provider_installations(Some(directory.path().as_os_str()));
    assert_eq!(installations.get(&Provider::Muse), Some(&true));
}

#[test]
fn browser_login_preflight_allows_normal_startup_after_a_stale_socket() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("daemon.sock");
    assert!(check_browser_login_host(&path).is_ok());
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    crate::daemon::shut_down_test_listener(listener);
    assert!(path.exists());
    assert!(check_browser_login_host(&path).is_ok());
}

fn state_with(snapshot: Option<UsageSnapshot>) -> AccountState {
    let mut state = AccountState::new(Account::system(Provider::Claude));
    state.usage_for_test().present = true;
    state.usage_for_test().snapshot = snapshot;
    state
}

fn window(used: f32, resets_at: Option<i64>) -> UsageWindow {
    UsageWindow {
        key: "session".into(),
        kind: WindowKind::Session,
        label: "Session".into(),
        used,
        resets_at,
        span_secs: Some(5 * 3_600),
        binding: false,
    }
}

fn snapshot(windows: Vec<UsageWindow>, observed_at: Millis) -> UsageSnapshot {
    let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", observed_at);
    snapshot.detail = None;
    snapshot.windows = windows;
    snapshot.refresh_status(false, false);
    snapshot
}

/// A report that renews one limit leaves the other as old as it was, so the
/// account's figures are dated by the older one.
#[test]
fn old_figures_are_dated_by_the_oldest_limit() {
    let mut weekly = window(0.7, None);
    weekly.key = "weekly".into();
    weekly.kind = WindowKind::Weekly;
    let mut usage = snapshot(vec![window(0.3, None), weekly], NOW);
    assert_eq!(old_since(&usage, NOW), None);

    let old = NOW - schedule::DISPLAY_STALE_AFTER - 1;
    usage
        .codex_partial_observations
        .windows
        .insert("weekly".into(), old);
    assert_eq!(old_since(&usage, NOW), Some(old));

    // Every limit renewed since the last full check is current.
    let mut usage = snapshot(vec![window(0.3, None)], old);
    usage
        .codex_partial_observations
        .windows
        .insert("session".into(), NOW);
    assert_eq!(old_since(&usage, NOW), None);

    let usage = snapshot(vec![], old);
    assert_eq!(
        old_since(&usage, NOW),
        Some(old),
        "it has no limits to date"
    );
}

#[test]
fn usage_preview_rows_are_ticked_only_where_chosen_and_keep_identity() {
    let mut weekly = window(0.7, None);
    weekly.key = "seven_day".into();
    weekly.label = "Weekly".into();
    weekly.kind = WindowKind::Weekly;
    let mut fable = window(0.95, None);
    fable.key = "seven_day_fable".into();
    fable.label = "Fable".into();
    fable.kind = WindowKind::Scoped;
    let state = state_with(Some(snapshot(vec![window(0.1, None), weekly, fable], NOW)));
    assert!(!preview_row_included(None, "window:seven_day"));
    assert_eq!(
        preview_chips(&state, "Claude", NOW, None, AccountUsageDisplay::Left),
        vec![chip(&state, "Claude", NOW, AccountUsageDisplay::Left)]
    );
    let selected = vec![
        "window:session".into(),
        "window:seven_day".into(),
        "window:seven_day_fable".into(),
    ];
    assert!(preview_row_included(Some(&selected), "window:seven_day"));
    let chips = preview_chips(
        &state,
        "Claude",
        NOW,
        Some(&selected),
        AccountUsageDisplay::Left,
    );
    assert_eq!(chips.len(), 3);
    assert!(chips[0].text.starts_with("Weekly:"));
    assert!(chips[1].text.starts_with("5-hour:"));
    assert!(chips[2].text.starts_with("Fable:"));
    let empty = Vec::new();
    assert!(
        preview_chips(
            &state,
            "Claude",
            NOW,
            Some(&empty),
            AccountUsageDisplay::Left
        )
        .is_empty()
    );
    assert!(!preview_row_included(Some(&empty), "window:seven_day"));
}

/// A selection the account no longer reports - a Fable window saved
/// under a key since renamed, say - keeps the account's headline in the
/// bar, in its usual tone, and the tooltip says what is missing.
#[test]
fn an_unreported_selection_falls_back_to_the_headline() {
    let mut weekly = window(0.84, Some(unix_seconds(NOW) + 2 * 86_400));
    weekly.key = "weekly_all".into();
    weekly.label = "Weekly".into();
    weekly.kind = WindowKind::Weekly;
    let state = state_with(Some(snapshot(vec![window(0.2, None), weekly], NOW)));
    let selected = vec!["window:weekly_overage".to_owned()];
    let chips = preview_chips(
        &state,
        "Claude",
        NOW,
        Some(&selected),
        AccountUsageDisplay::Left,
    );
    assert_eq!(chips.len(), 1);
    let headline = chip(&state, "Claude", NOW, AccountUsageDisplay::Left);
    assert_eq!(chips[0].text, format!("Weekly: {}", headline.text));
    assert_eq!(chips[0].tone, headline.tone);
    assert_eq!(chips[0].usage_fraction, headline.usage_fraction);
    assert!(
        chips[0]
            .tooltip
            .plain()
            .ends_with("\nWeekly overage is not reported for this account"),
        "{}",
        chips[0].tooltip.plain()
    );

    // A reported selection stays as chosen; only what is missing is named.
    let selected = vec![
        "window:session".to_owned(),
        "window:weekly_scoped:Opus".to_owned(),
        "credits".to_owned(),
    ];
    let chips = preview_chips(
        &state,
        "Claude",
        NOW,
        Some(&selected),
        AccountUsageDisplay::Left,
    );
    assert_eq!(chips.len(), 1);
    assert!(chips[0].text.starts_with("5-hour:"), "{}", chips[0].text);
    assert!(
        chips[0]
            .tooltip
            .plain()
            .ends_with("\nWeekly · Opus, Extra usage are not reported for this account"),
        "{}",
        chips[0].tooltip.plain()
    );

    // A versioned Fable scope is the window a live report keys `Fable`.
    let mut fable = window(0.5, None);
    fable.key = "weekly_scoped:Fable 5.1".into();
    fable.label = "Weekly · Fable 5.1".into();
    fable.kind = WindowKind::Scoped;
    let state = state_with(Some(snapshot(vec![window(0.2, None), fable], NOW)));
    let selected = vec!["window:weekly_scoped:Fable".to_owned()];
    let chips = preview_chips(
        &state,
        "Claude",
        NOW,
        Some(&selected),
        AccountUsageDisplay::Left,
    );
    assert_eq!(chips.len(), 1);
    assert!(chips[0].text.starts_with("Weekly · Fable 5.1:"));
    assert!(!chips[0].tooltip.plain().contains("not reported"));
}

#[test]
fn usage_preview_selection_does_not_hide_sign_in_or_unavailable_states() {
    let empty = Vec::new();
    let state = state_with(Some(UsageSnapshot::state(UsageStatus::NeedsLogin, "", NOW)));
    assert_eq!(
        preview_chips(
            &state,
            "Claude",
            NOW,
            Some(&empty),
            AccountUsageDisplay::Left
        )[0]
        .text,
        "Signed out"
    );
    let state = state_with(Some(UsageSnapshot::state(
        UsageStatus::Unavailable,
        "",
        NOW,
    )));
    assert_eq!(
        preview_chips(
            &state,
            "Claude",
            NOW,
            Some(&empty),
            AccountUsageDisplay::Left
        )[0]
        .text,
        "Unavailable"
    );
}

/// Codex on an API key works, and has no usage to report.
#[test]
fn an_account_that_works_without_usage_is_not_called_unavailable() {
    let mut state = state_with(Some(UsageSnapshot::state(
        UsageStatus::Unavailable,
        "",
        NOW,
    )));
    state.usage_for_test().identity = Some(Identity::default());
    assert_eq!(
        preview_chips(&state, "Codex", NOW, None, AccountUsageDisplay::Left)[0].text,
        "No usage reported"
    );
    state
        .usage_for_test()
        .snapshot
        .as_mut()
        .unwrap()
        .charge_to_setting("ANTHROPIC_API_KEY");
    assert_eq!(
        preview_chips(&state, "Claude", NOW, None, AccountUsageDisplay::Left)[0].text,
        "Uses an API key"
    );
}

#[test]
fn usage_figures_round_toward_caution_and_match_their_gauges() {
    for (used, left_percent, used_percent) in [
        (0.43, 57, 43),
        (0.424, 57, 43),
        (0.0, 100, 0),
        (1.0, 0, 100),
        (1.3, 0, 130),
        (1.304, 0, 131),
        (-0.1, 100, 0),
        (0.001, 99, 1),
    ] {
        for (mode, percent, suffix) in [
            (AccountUsageDisplay::Left, left_percent, "left"),
            (AccountUsageDisplay::Used, used_percent, "used"),
        ] {
            let figure = usage_figure(used, mode);
            assert_eq!(figure.text, format!("{percent}% {suffix}"));
            assert_eq!(figure.fraction, percent as f32 / 100.0);
        }
    }
}

#[test]
fn account_rings_match_both_usage_modes_without_changing_tones() {
    for (used, left_percent, used_percent, tone) in [
        (1.0, 0, 100, ChipTone::Exhausted),
        (0.63, 37, 63, ChipTone::Current),
        (0.01, 99, 1, ChipTone::Current),
        (0.37, 63, 37, ChipTone::Current),
        (0.99, 1, 99, ChipTone::Exhausted),
        (0.9, 10, 90, ChipTone::Low),
        (0.999, 0, 100, ChipTone::Exhausted),
        (0.424, 57, 43, ChipTone::Current),
        (0.001, 99, 1, ChipTone::Current),
        (0.0, 100, 0, ChipTone::Current),
        (1.3, 0, 130, ChipTone::Exhausted),
    ] {
        let state = state_with(Some(snapshot(vec![window(used, None)], NOW)));
        for (mode, percent, suffix) in [
            (AccountUsageDisplay::Left, left_percent, "left"),
            (AccountUsageDisplay::Used, used_percent, "used"),
        ] {
            let summary = chip(&state, "Claude", NOW, mode);
            // An account with nothing left says so rather than counting it.
            assert_eq!(
                summary.text,
                if used >= 1.0 {
                    "Out of usage".to_owned()
                } else {
                    format!("{percent}% {suffix}")
                }
            );
            assert_eq!(summary.usage_fraction, Some(percent as f32 / 100.0));
            assert_eq!(summary.tone, tone);
            assert!(
                summary
                    .tooltip
                    .plain()
                    .contains(&format!("5-hour: {percent}% {suffix}"))
            );
            let previews = preview_chips(
                &state,
                "Claude",
                NOW,
                Some(&vec![preview_window_key(
                    Provider::Claude,
                    &state.usage().snapshot.as_ref().unwrap().windows[0],
                )]),
                mode,
            );
            assert_eq!(previews[0].usage_fraction, summary.usage_fraction);
            assert_eq!(previews[0].text, format!("5-hour: {}", summary.text));
        }
    }
}

#[test]
fn composer_account_rings_match_both_usage_modes_and_tones() {
    let mut app = context_inspector_test_app(false);
    app.account_ui.now_ms = NOW;
    let id = app.account_ui.add_managed_fixture(Provider::Codex, 2736);
    let recipe = LaunchRecipe {
        unset_environment: Default::default(),
        program: "codex".into(),
        arguments: Vec::new(),
        working_directory: PathBuf::from("/w"),
        environment: BTreeMap::new(),
    };
    for (used, left_percent, used_percent, status, tone) in [
        (1.0, 0, 100, UsageStatus::Ok, ChipTone::Exhausted),
        (0.9, 10, 90, UsageStatus::Ok, ChipTone::Low),
        (0.63, 37, 63, UsageStatus::Ok, ChipTone::Current),
        (0.01, 99, 1, UsageStatus::Ok, ChipTone::Current),
        (0.0, 100, 0, UsageStatus::Ok, ChipTone::Current),
        (1.3, 0, 130, UsageStatus::Ok, ChipTone::Exhausted),
        (0.5, 50, 50, UsageStatus::Warning, ChipTone::Low),
    ] {
        let mut weekly = window(used, None);
        weekly.kind = WindowKind::Weekly;
        weekly.key = "weekly".into();
        // The window with the least left leads, here the weekly one.
        let mut reading = snapshot(vec![window(0.0, None), weekly], NOW);
        reading.status = status;
        app.account_ui
            .account_mut(&id)
            .unwrap()
            .usage_for_test()
            .snapshot = Some(reading);
        for (mode, percent, suffix) in [
            (AccountUsageDisplay::Left, left_percent, "left"),
            (AccountUsageDisplay::Used, used_percent, "used"),
        ] {
            app.settings.account_usage_display = mode;
            let accounts = app.chat_accounts(Provider::Codex, &recipe).unwrap();
            let choice = accounts
                .choices
                .iter()
                .find(|choice| *choice.id == id)
                .unwrap();
            assert!(choice.detail.contains(&format!("{percent}% {suffix}")));
            assert_eq!(choice.usage_fraction, Some(percent as f32 / 100.0));
            assert_eq!(choice.tone, tone);
        }
    }
}

/// Claude can refuse an account without saying which limit it is at, while
/// the figures read before still show some left.
#[test]
fn a_refused_account_is_out_of_usage_wherever_it_is_named() {
    let mut app = context_inspector_test_app(false);
    app.account_ui.now_ms = NOW;
    let id = app.account_ui.add_managed_fixture(Provider::Claude, 4);
    let mut reading = snapshot(vec![window(0.9, None)], NOW);
    reading.status = UsageStatus::Limited;
    app.account_ui
        .account_mut(&id)
        .unwrap()
        .usage_for_test()
        .snapshot = Some(reading);
    let account = app.account_ui.account(&id).unwrap();
    let mode = AccountUsageDisplay::Left;
    let bar = chip(account, "Claude", NOW, mode);
    assert_eq!(
        (bar.text.as_str(), bar.usage_fraction, bar.tone),
        ("Out of usage", None, ChipTone::Exhausted)
    );
    assert_eq!(choice_chip(account, NOW, mode).text, "Out of usage");
    let gauge = account_gauge(account, NOW, mode).unwrap();
    assert!(gauge.label.starts_with("Out of usage"), "{}", gauge.label);
    let choice = app.account_ui.choices(mode).0[&Provider::Claude]
        .accounts
        .iter()
        .find(|choice| choice.id == id)
        .unwrap();
    assert!(choice.detail.ends_with("Out of usage"), "{}", choice.detail);
    assert_eq!(choice.usage_fraction, None);
}

/// The bar, the ring and the pickers all give the time an account is back, not
/// that of the first of its limits to reset. A model's limit chosen for the
/// bar gives the time that model is back.
#[test]
fn an_account_that_is_out_says_everywhere_when_it_is_back() {
    let now = unix_seconds(NOW);
    let limit = |key: &str, kind, label: &str, resets_in: i64| UsageWindow {
        key: key.into(),
        kind,
        label: label.into(),
        span_secs: None,
        ..window(1.0, Some(now + resets_in))
    };
    let (session, weekly) = (WindowKind::Session, WindowKind::Weekly);
    let pool = |label: &str, resets_in| {
        limit(
            &format!("agy:{label}"),
            WindowKind::Scoped,
            label,
            resets_in,
        )
    };
    for (provider, windows, lead, back, chosen, model_back) in [
        (
            Provider::Claude,
            vec![
                limit("session", session, "Session", 7_200),
                limit("weekly", weekly, "Weekly", 259_200),
                limit("weekly_scoped:fable", WindowKind::Scoped, "Fable", 3_600),
            ],
            "Weekly",
            259_200,
            2,
            259_200,
        ),
        (
            Provider::Antigravity,
            vec![
                pool("Gemini · 5-hour", 7_200),
                pool("Gemini · Weekly", 259_200),
                pool("Others · Weekly", 172_800),
            ],
            "Gemini · Weekly",
            172_800,
            0,
            259_200,
        ),
    ] {
        let selected = vec![preview_window_key(provider, &windows[chosen])];
        let chosen = account::summary_label(&windows[chosen]).to_owned();
        let mut app = context_inspector_test_app(false);
        app.account_ui.now_ms = NOW;
        let id = app.account_ui.add_managed_fixture(provider, 6);
        let mut reading = snapshot(windows, NOW);
        reading.status = UsageStatus::Limited;
        app.account_ui
            .account_mut(&id)
            .unwrap()
            .usage_for_test()
            .snapshot = Some(reading);
        let account = app.account_ui.account(&id).unwrap();
        let mode = AccountUsageDisplay::Left;
        let until = format!(
            "Out of usage until {}",
            account::format_local_moment(now + back, now)
        );
        assert_eq!(account.headline(NOW).unwrap().label, lead);
        let bar = chip(account, "Fixture", NOW, mode);
        assert!(bar.text.ends_with(&until), "{}", bar.text);
        assert_eq!(
            preview_chips(account, "Fixture", NOW, Some(&selected), mode)[0].text,
            format!(
                "{chosen}: Out of usage until {}",
                account::format_local_moment(now + model_back, now)
            )
        );
        let gauge = account_gauge(account, NOW, mode).unwrap();
        assert!(gauge.label.starts_with(&until), "{}", gauge.label);
        let choice = app.account_ui.choices(mode).0[&provider]
            .accounts
            .iter()
            .find(|choice| choice.id == id)
            .unwrap();
        assert!(choice.detail.ends_with(&until), "{}", choice.detail);
        // That stands in for the countdown its leading limit would have.
        assert!(account.headline(NOW).unwrap().resets_at > Some(now));
        assert_eq!(choice.resets_in, None);
    }
}

/// The countdown is of whichever limit leads, which its tip names: a plan may
/// have no week, only a shorter limit or a longer one.
#[test]
fn the_reset_countdown_names_the_limit_it_is_of() {
    let mut app = context_inspector_test_app(false);
    app.account_ui.now_ms = NOW;
    let id = app.account_ui.add_managed_fixture(Provider::Codex, 11_549);
    let now = unix_seconds(NOW);
    let session = window(0.2, Some(now + 2 * 3_600 + 14 * 60));
    let monthly = UsageWindow {
        key: "monthly".into(),
        kind: WindowKind::Other,
        label: "Monthly".into(),
        span_secs: Some(30 * 86_400),
        ..window(0.2, Some(now + 12 * 86_400))
    };
    let moment = |ahead: i64| account::format_local_moment(now + ahead, now);
    for (limit, text, tip) in [
        (
            session,
            "resets in 2h 14m",
            format!("5-hour: resets {}", moment(2 * 3_600 + 14 * 60)),
        ),
        (
            monthly,
            "resets in 12d",
            format!("Monthly: resets {}", moment(12 * 86_400)),
        ),
    ] {
        app.account_ui
            .account_mut(&id)
            .unwrap()
            .usage_for_test()
            .snapshot = Some(snapshot(vec![limit], NOW));
        let choices = app.account_ui.choices(AccountUsageDisplay::Left);
        let choice = choices.0[&Provider::Codex]
            .accounts
            .iter()
            .find(|choice| choice.id == id)
            .unwrap();
        let countdown = choice.resets_in.as_ref().unwrap();
        assert_eq!(
            (countdown.text.as_str(), countdown.tip.as_str()),
            (text, tip.as_str())
        );
    }
}

#[test]
fn an_account_to_choose_says_how_old_its_figure_is_once_it_is_old() {
    let mut app = context_inspector_test_app(false);
    app.account_ui.now_ms = NOW;
    let id = app.account_ui.add_managed_fixture(Provider::Codex, 5);
    let detail = |app: &mut Cagents, observed_at| {
        app.account_ui
            .account_mut(&id)
            .unwrap()
            .usage_for_test()
            .snapshot = Some(snapshot(vec![window(0.43, None)], observed_at));
        app.account_ui.choices(AccountUsageDisplay::Left).0[&Provider::Codex]
            .accounts
            .iter()
            .find(|choice| choice.id == id)
            .unwrap()
            .detail
            .clone()
    };
    let fresh = detail(&mut app, NOW);
    assert!(fresh.ends_with("5-hour: 57% left"), "{fresh}");
    let old = detail(&mut app, NOW - schedule::DISPLAY_STALE_AFTER - 1);
    assert!(old.contains("5-hour: 57% left · updated "), "{old}");
}

#[test]
fn composer_account_tones_do_not_warn_on_stale_failed_or_unknown_usage() {
    let mut app = context_inspector_test_app(false);
    app.account_ui.now_ms = NOW;
    let id = app.account_ui.add_managed_fixture(Provider::Codex, 2770);
    let recipe = LaunchRecipe {
        unset_environment: Default::default(),
        program: "codex".into(),
        arguments: Vec::new(),
        working_directory: PathBuf::from("/w"),
        environment: BTreeMap::new(),
    };
    let current = snapshot(vec![window(1.0, None)], NOW);
    let old = snapshot(
        vec![window(1.0, None)],
        NOW - schedule::DISPLAY_STALE_AFTER - 1,
    );
    let reset = snapshot(vec![window(1.0, Some(unix_seconds(NOW) - 1))], NOW - 2_000);
    let mut unavailable = current.clone();
    unavailable.status = UsageStatus::Unavailable;
    for (reading, failure, has_ring) in [
        (Some(old), None, true),
        (Some(reset), None, true),
        (Some(current), Some("Check failed".into()), true),
        (Some(unavailable), None, false),
        (None, None, false),
    ] {
        let account = app.account_ui.account_mut(&id).unwrap();
        account.usage_for_test().snapshot = reading;
        account.usage_for_test().failure = failure;
        for mode in [AccountUsageDisplay::Left, AccountUsageDisplay::Used] {
            app.settings.account_usage_display = mode;
            let accounts = app.chat_accounts(Provider::Codex, &recipe).unwrap();
            let choice = accounts
                .choices
                .iter()
                .find(|choice| *choice.id == id)
                .unwrap();
            assert_eq!(choice.tone, ChipTone::Stale);
            assert_eq!(choice.usage_fraction.is_some(), has_ring);
        }
    }
}

#[test]
fn used_mode_formats_model_limits_and_multiple_previews_consistently() {
    let mut weekly = window(0.63, None);
    weekly.kind = WindowKind::Weekly;
    weekly.key = "weekly".into();
    weekly.label = "Weekly".into();
    let mut scoped = window(0.99, None);
    scoped.kind = WindowKind::Scoped;
    scoped.key = "model".into();
    scoped.label = "Model".into();
    scoped.binding = true;
    let state = state_with(Some(snapshot(vec![weekly, scoped], NOW)));
    let summary = chip(&state, "Claude", NOW, AccountUsageDisplay::Used);
    assert_eq!(summary.text, "63% used");
    assert_eq!(summary.usage_fraction, Some(0.63));
    assert!(summary.tooltip.plain().contains("Weekly: 63% used"));
    assert!(summary.tooltip.plain().contains("Model: 99% used"));
    assert!(!summary.tooltip.plain().contains("% left"));
    let previews = preview_chips(
        &state,
        "Claude",
        NOW,
        Some(&vec!["window:weekly".into(), "window:model".into()]),
        AccountUsageDisplay::Used,
    );
    assert_eq!(previews[0].text, "Weekly: 63% used");
    assert_eq!(previews[0].usage_fraction, Some(0.63));
    assert_eq!(previews[1].text, "Model: 99% used");
    assert_eq!(previews[1].usage_fraction, Some(0.99));
}

#[test]
fn a_current_chip_states_what_is_left_and_when_it_resets() {
    let reset = unix_seconds(NOW) + 2 * 3_600 + 14 * 60;
    let chip = chip(
        &state_with(Some(snapshot(vec![window(0.38, Some(reset))], NOW))),
        "Claude",
        NOW,
        AccountUsageDisplay::Left,
    );
    assert_eq!(chip.words(), "62% left · resets in 2h 14m");
    assert_eq!(chip.usage_fraction, Some(0.62));
    assert_eq!(chip.tone, ChipTone::Current);
    assert!(chip.tooltip.plain().contains("5-hour: 62% left"));
    assert_eq!(
        reset_countdown(&window(0.38, Some(reset)), NOW).as_deref(),
        Some("2h 14m")
    );
}

/// The footer's ring leads with the account's main week whatever is marked
/// binding, and lists the week first, then the shorter limit, then special
/// allowances (#3634).
#[test]
fn the_account_gauge_leads_with_the_main_week_whatever_is_marked_binding() {
    let now = unix_seconds(NOW);
    let mut session = window(0.95, Some(now + 3_600));
    session.binding = true;
    let mut weekly = window(0.52, Some(now + 2 * 86_400));
    weekly.key = "seven_day".into();
    weekly.kind = WindowKind::Weekly;
    weekly.label = "Weekly".into();
    weekly.span_secs = Some(7 * 86_400);
    let mut fable = window(1.0, Some(now + 2 * 86_400));
    fable.key = "seven_day_fable".into();
    fable.kind = WindowKind::Scoped;
    fable.label = "Fable".into();
    fable.span_secs = Some(7 * 86_400);
    let state = state_with(Some(snapshot(vec![session, weekly, fable], NOW)));
    for (mode, fraction, figure, shorter_figure) in [
        (AccountUsageDisplay::Left, 0.48, "48% left", "5% left"),
        (AccountUsageDisplay::Used, 0.52, "52% used", "95% used"),
    ] {
        let gauge = account_gauge(&state, NOW, mode).expect("current figures have a gauge");
        // The week leads even while session is at 5% left and Fable is 0%.
        assert_eq!(
            gauge.label,
            format!("Weekly usage: {figure}, 5-hour: {shorter_figure} · 1h 00m")
        );
        assert_eq!(gauge.fraction, fraction);
        assert_eq!(gauge.tone, ChipTone::Current);
        assert_eq!(
            gauge.shorter_warning,
            Some((format!("5-hour: {shorter_figure} · 1h 00m"), ChipTone::Low))
        );
        let text = gauge.text();
        let lines: Vec<&str> = text.lines().collect();
        assert!(
            lines[0].starts_with(&format!("Weekly: {figure}, resets ")),
            "{lines:?}"
        );
        assert!(lines[1].starts_with("5-hour: "), "{lines:?}");
        assert!(lines[2].starts_with("Fable: "), "{lines:?}");
    }
}

/// A window whose reset passed since its figures were read has been
/// refilled: its old figure neither leads nor reads as current (#3635).
#[test]
fn the_account_gauge_does_not_present_a_refilled_window_as_current() {
    let now = unix_seconds(NOW);
    let observed = NOW - 120_000;
    let mut weekly = window(0.98, Some(now - 60));
    weekly.key = "seven_day".into();
    weekly.kind = WindowKind::Weekly;
    weekly.label = "Weekly".into();
    let state = state_with(Some(snapshot(
        vec![window(0.3, Some(now + 3_600)), weekly],
        observed,
    )));
    let gauge = account_gauge(&state, NOW, AccountUsageDisplay::Left).unwrap();
    assert_eq!(gauge.label, "5-hour usage: 70% left");
    // The limit was the refilled week's, so it no longer colours the ring.
    assert_eq!(gauge.tone, ChipTone::Current);
    assert!(
        gauge
            .text()
            .contains("Weekly: Refilled, since the last check"),
        "{}",
        gauge.text()
    );

    // With every window refilled there is no current figure, but the
    // ring stays, as full and out of date, rather than vanishing.
    let mut all = state;
    all.usage_for_test()
        .snapshot
        .as_mut()
        .unwrap()
        .windows
        .remove(0);
    let gauge = account_gauge(&all, NOW, AccountUsageDisplay::Left).unwrap();
    assert_eq!(gauge.label, "Usage refilled since last checked");
    assert_eq!(gauge.fraction, 1.0);
    assert_eq!(gauge.tone, ChipTone::Stale);
}

/// A provider that says the account can't be used is believed, figures
/// or not, as the status bar's chip believes it; and figures that are
/// out of date say so to a reader who hears the ring.
#[test]
fn the_account_gauge_says_when_it_is_limited_or_out_of_date() {
    let now = unix_seconds(NOW);
    let mut usage = snapshot(vec![window(0.3, Some(now + 3_600))], NOW);
    usage.ordinary_usage_allowed = Some(false);
    let gauge = account_gauge(&state_with(Some(usage)), NOW, AccountUsageDisplay::Left).unwrap();
    assert_eq!(gauge.tone, ChipTone::Exhausted);
    assert!(gauge.label.starts_with("Out of usage"), "{}", gauge.label);
    assert!(
        gauge.label.ends_with(", 5-hour usage: 70% left"),
        "{}",
        gauge.label
    );
    assert!(
        gauge
            .text()
            .contains("This account can't be used until a limit resets."),
        "{}",
        gauge.text()
    );

    // The exhausted weekly window refilled, so it can explain why the
    // provider's earlier denial no longer applies.
    let mut weekly = window(1.0, Some(now - 60));
    weekly.kind = WindowKind::Weekly;
    weekly.label = "Weekly".into();
    let mut usage = snapshot(vec![window(0.3, Some(now + 3_600)), weekly], NOW - 120_000);
    usage.ordinary_usage_allowed = Some(false);
    let gauge = account_gauge(&state_with(Some(usage)), NOW, AccountUsageDisplay::Left).unwrap();
    assert_ne!(gauge.tone, ChipTone::Exhausted);
    assert!(!gauge.label.starts_with("Out of usage"), "{}", gauge.label);

    let mut usage = snapshot(vec![], NOW);
    usage.status = UsageStatus::Limited;
    let gauge = account_gauge(&state_with(Some(usage)), NOW, AccountUsageDisplay::Used).unwrap();
    assert_eq!(
        (gauge.label.as_str(), gauge.fraction),
        ("Out of usage", 1.0)
    );
    assert_eq!(gauge.tone, ChipTone::Exhausted);

    let observed = NOW - schedule::DISPLAY_STALE_AFTER - 1;
    let usage = snapshot(vec![window(0.3, Some(now + 3_600))], observed);
    let gauge = account_gauge(&state_with(Some(usage)), NOW, AccountUsageDisplay::Left).unwrap();
    assert_eq!(gauge.tone, ChipTone::Stale);
    assert_eq!(gauge.label, "5-hour usage: 70% left, not current");
    assert!(gauge.text().contains("\nUpdated "), "{}", gauge.text());
}

#[test]
fn the_account_gauge_lists_available_limit_resets_and_needs_figures() {
    let now = unix_seconds(NOW);
    let mut usage = snapshot(vec![window(0.5, Some(now + 3_600))], NOW);
    usage.resets = vec![account::resets::UsageReset {
        id: "grant".into(),
        kind: account::resets::ResetKind::Granted,
        scopes: vec![account::resets::ResetScope::AccountWeekly],
        available_count: 2,
        expires_at: None,
        usable: true,
        unused_limit_hold: None,
        restriction: None,
        claude_usage: None,
        read_at: None,
    }];
    let mut kept = usage.clone();
    let gauge = account_gauge(&state_with(Some(usage)), NOW, AccountUsageDisplay::Left).unwrap();
    assert!(
        gauge.text().lines().any(|line| line == "Weekly resets: 2"),
        "{}",
        gauge.text()
    );
    // Kept from an earlier check, it says when that was.
    kept.resets[0].read_at = Some(NOW - 120_000);
    let gauge = account_gauge(&state_with(Some(kept)), NOW, AccountUsageDisplay::Left).unwrap();
    let read = account::format_local_moment(unix_seconds(NOW - 120_000), now);
    let expected = format!("Weekly resets: 2, last checked {read}");
    assert!(
        gauge.text().lines().any(|line| line == expected),
        "{}",
        gauge.text()
    );
    assert_eq!(
        account_gauge(&state_with(None), NOW, AccountUsageDisplay::Left),
        None
    );
    let signed_out = UsageSnapshot::state(UsageStatus::NeedsLogin, "signed out", NOW);
    assert_eq!(
        account_gauge(
            &state_with(Some(signed_out)),
            NOW,
            AccountUsageDisplay::Left
        ),
        None
    );
}

#[test]
fn the_account_gauge_says_why_a_reset_cannot_be_spent_and_when_it_expires() {
    let now = unix_seconds(NOW);
    let mut usage = snapshot(vec![window(0.5, Some(now + 3_600))], NOW);
    let paused = account::resets::UsageReset {
        id: "paused".into(),
        kind: account::resets::ResetKind::Granted,
        scopes: vec![account::resets::ResetScope::AccountWeekly],
        available_count: 1,
        expires_at: Some(now + 7200),
        usable: false,
        unused_limit_hold: None,
        restriction: Some(account::resets::ResetRestriction::Paused),
        claude_usage: None,
        read_at: None,
    };
    let held = account::resets::UsageReset {
        id: "held".into(),
        scopes: vec![account::resets::ResetScope::Model("Fable".into())],
        available_count: 2,
        expires_at: None,
        unused_limit_hold: Some(account::resets::UnusedLimitHold::Held),
        restriction: None,
        ..paused.clone()
    };
    usage.resets = vec![paused, held];
    let gauge = account_gauge(&state_with(Some(usage)), NOW, AccountUsageDisplay::Left).unwrap();
    let text = gauge.text();
    assert!(
        text.lines()
            .any(|line| line.starts_with("Weekly reset: 1, paused by Claude · expires ")),
        "{text}"
    );
    assert!(
        text.lines()
            .any(|line| line == "Fable resets: 2, nothing to refill yet"),
        "{text}"
    );
}

/// The footer's ring, the status bar's chip, the composer's picker rows
/// and the status bar's switcher rows all lead with the main week, even when
/// the shorter window is tighter, and show the shorter window's warning
/// without changing the week's ring.
#[test]
fn every_summary_of_an_account_leads_with_its_main_week() {
    let mut app = context_inspector_test_app(false);
    app.account_ui.now_ms = NOW;
    let id = app.account_ui.add_managed_fixture(Provider::Codex, 3710);
    let recipe = LaunchRecipe {
        unset_environment: Default::default(),
        program: "codex".into(),
        arguments: Vec::new(),
        working_directory: PathBuf::from("/w"),
        environment: BTreeMap::new(),
    };
    let now = unix_seconds(NOW);
    for (session_used, weekly_used, left, reset, expected_shorter_warns) in
        [(0.95, 0.2, 80, "5d", true), (0.03, 0.9, 10, "5d", false)]
    {
        let session = window(session_used, Some(now + 2 * 3_600 + 14 * 60));
        let mut weekly = window(weekly_used, Some(now + 5 * 86_400));
        weekly.key = "weekly".into();
        weekly.kind = WindowKind::Weekly;
        weekly.label = "Weekly".into();
        weekly.span_secs = Some(7 * 86_400);
        // The provider's binding mark does not override the weekly lead.
        weekly.binding = false;
        app.account_ui
            .account_mut(&id)
            .unwrap()
            .usage_for_test()
            .snapshot = Some(snapshot(vec![session, weekly], NOW));
        let account = app.account_ui.account(&id).unwrap();
        let fraction = Some(left as f32 / 100.0);

        let ring = account_gauge(account, NOW, AccountUsageDisplay::Left).unwrap();
        assert!(
            ring.label
                .starts_with(&format!("Weekly usage: {left}% left")),
            "{}",
            ring.label
        );
        assert_eq!(ring.fraction, left as f32 / 100.0);
        assert_eq!(ring.shorter_warning.is_some(), expected_shorter_warns);

        let bar = chip(account, "Codex", NOW, AccountUsageDisplay::Left);
        assert_eq!(bar.words(), format!("{left}% left · resets in {reset}"));
        assert_eq!(bar.usage_fraction, fraction);

        let row = choice_chip(account, NOW, AccountUsageDisplay::Left);
        assert_eq!(
            row.words(),
            format!("Weekly: {left}% left · resets in {reset}")
        );
        assert_eq!(row.usage_fraction, fraction);

        let accounts = app.chat_accounts(Provider::Codex, &recipe).unwrap();
        let choice = accounts
            .choices
            .iter()
            .find(|choice| *choice.id == id)
            .unwrap();
        assert!(
            choice.detail.contains(&format!("Weekly: {left}% left")),
            "{}",
            choice.detail
        );
        assert_eq!(choice.usage_fraction, fraction);
        assert_eq!(
            choice.resets_in,
            Some(&ResetCountdown {
                text: format!("resets in {reset}"),
                tip: format!(
                    "Weekly: resets {}",
                    account::format_local_moment(now + 5 * 86_400, now)
                ),
            })
        );
        assert_eq!(
            choice.shorter.is_some_and(|shorter| shorter.warns),
            expected_shorter_warns
        );
        app.settings.show_reset_countdown = false;
        let accounts = app.chat_accounts(Provider::Codex, &recipe).unwrap();
        assert!(
            accounts
                .choices
                .iter()
                .all(|choice| choice.resets_in.is_none())
        );
        app.settings.show_reset_countdown = true;
    }
}

/// Regression for the owner's picture: three Antigravity accounts whose
/// third-party pool or 5-hour window is nearly empty while every account has
/// weeks of Gemini left. All three rings show the Gemini week in its own
/// color, without a "Gemini Models ·" prefix; the 5-hour window appears
/// second (quiet while healthy, warning with countdown past BUDGET_CRITICAL,
/// destructive "out until …" when used up). A chat on a Claude model through
/// Antigravity shows the third-party pool's week instead.
#[test]
fn three_antigravity_accounts_lead_with_their_gemini_week_and_show_5h_second() {
    let mut app = context_inspector_test_app(false);
    app.account_ui.now_ms = NOW;
    let now = unix_seconds(NOW);
    let agy =
        |pool: &str, bucket: &str, period: &str, used: f32, span: u64, reset_in: i64| UsageWindow {
            key: format!("agy:{pool}:{bucket}"),
            kind: WindowKind::Scoped,
            label: format!("{pool} · {period}"),
            used,
            resets_at: Some(now + reset_in),
            span_secs: Some(span),
            binding: false,
        };
    const H5: u64 = 5 * 3_600;
    const W7: u64 = 7 * 86_400;
    let make = |g_week: f32, g_5h: f32, tp_week: f32, tp_5h: f32| {
        let mut reading = snapshot(
            vec![
                agy("Gemini Models", "gemini-5h", "5-hour", g_5h, H5, 55 * 60),
                agy(
                    "Gemini Models",
                    "gemini-weekly",
                    "Weekly",
                    g_week,
                    W7,
                    6 * 86_400 + 16 * 3_600,
                ),
                agy(
                    "Claude and GPT models",
                    "3p-5h",
                    "5-hour",
                    tp_5h,
                    H5,
                    2 * 3_600,
                ),
                agy(
                    "Claude and GPT models",
                    "3p-weekly",
                    "Weekly",
                    tp_week,
                    W7,
                    6 * 86_400 + 16 * 3_600,
                ),
            ],
            NOW,
        );
        reading.status = UsageStatus::Warning;
        reading
    };

    let own = Account::system(Provider::Antigravity).id();
    let acc1 = app.account_ui.add_managed_fixture(Provider::Antigravity, 1);
    let acc2 = app.account_ui.add_managed_fixture(Provider::Antigravity, 2);
    // Own login: 3p Weekly 4% left, Gemini Weekly 68% left, Gemini 5h 80% left.
    app.account_ui
        .account_mut(&own)
        .unwrap()
        .usage_for_test()
        .present = true;
    app.account_ui
        .account_mut(&own)
        .unwrap()
        .usage_for_test()
        .snapshot = Some(make(0.32, 0.20, 0.96, 0.80));
    // Account 1: 3p Weekly 0% left, Gemini Weekly 31% left, Gemini 5h 75% left.
    app.account_ui
        .account_mut(&acc1)
        .unwrap()
        .usage_for_test()
        .snapshot = Some(make(0.69, 0.25, 1.00, 1.00));
    // Account 2: Gemini 5h 6% left (55m), Gemini Weekly 54% left, 3p Weekly 40% left.
    app.account_ui
        .account_mut(&acc2)
        .unwrap()
        .usage_for_test()
        .snapshot = Some(make(0.46, 0.94, 0.60, 0.50));

    let mode = AccountUsageDisplay::Left;
    for (id, expected_left, expected_shorter_text, expected_shorter_tone, expected_warns) in [
        (&own, 68, "5-hour: 80% left", ChipTone::Stale, false),
        (&acc1, 31, "5-hour: 75% left", ChipTone::Stale, false),
        (&acc2, 54, "5-hour: 6% left · 55m", ChipTone::Low, true),
    ] {
        let account = app.account_ui.account(id).unwrap();
        let (window_label, summary) = choice_figure(account, NOW, mode);
        assert_eq!(window_label, Some("Weekly"));
        assert_eq!(summary.text, format!("{expected_left}% left"));
        assert_eq!(summary.usage_fraction, Some(expected_left as f32 / 100.0));
        assert_eq!(summary.tone, ChipTone::Current);
        let shorter = shorter_summary(account, NOW, mode).unwrap();
        assert_eq!(shorter.text, expected_shorter_text);
        assert_eq!(shorter.tone, expected_shorter_tone);
        assert_eq!(shorter.warns, expected_warns);
        let gauge = account_gauge(account, NOW, mode).unwrap();
        assert_eq!(gauge.fraction, expected_left as f32 / 100.0);
        assert_eq!(gauge.tone, ChipTone::Current);
        assert_eq!(gauge.shorter_warning.is_some(), expected_warns);
        // Tooltip order: Gemini Weekly, Gemini 5-hour, Claude & GPT Weekly, 5-hour.
        let lines: Vec<_> = gauge.text().lines().map(str::to_owned).collect();
        assert!(lines[0].starts_with("Gemini Models · Weekly:"), "{lines:?}");
        assert!(lines[1].starts_with("Gemini Models · 5-hour:"), "{lines:?}");
        assert!(
            lines[2].starts_with("Claude and GPT models · Weekly:"),
            "{lines:?}"
        );
        assert!(
            lines[3].starts_with("Claude and GPT models · 5-hour:"),
            "{lines:?}"
        );
    }

    // Used-up 5-hour with 48% of the week left: ring stays at 48% in Current
    // color, and 5-hour says "out until …".
    app.account_ui
        .account_mut(&acc2)
        .unwrap()
        .usage_for_test()
        .snapshot = Some(make(0.52, 1.0, 0.20, 0.20));
    let account2 = app.account_ui.account(&acc2).unwrap();
    let gauge2 = account_gauge(account2, NOW, mode).unwrap();
    assert_eq!(gauge2.fraction, 0.48);
    assert_eq!(gauge2.tone, ChipTone::Current);
    assert!(!gauge2.out);
    let expected_until = format!(
        "5-hour: out until {}",
        account::format_local_moment(now + 55 * 60, now)
    );
    assert_eq!(
        gauge2.shorter_warning,
        Some((expected_until.clone(), ChipTone::Exhausted))
    );
    let shorter2 = shorter_summary(account2, NOW, mode).unwrap();
    assert_eq!(shorter2.text, expected_until);
    assert_eq!(shorter2.tone, ChipTone::Exhausted);
    assert!(shorter2.warns);

    // Chat on a Claude model through Antigravity shows the third-party pool's
    // week (0% left on account 1) instead of Gemini's 31% week.
    let mut recipe = LaunchRecipe {
        unset_environment: Default::default(),
        program: "agy".into(),
        arguments: Vec::new(),
        working_directory: PathBuf::from("/w"),
        environment: BTreeMap::new(),
    };
    app.account_ui
        .account(&acc1)
        .unwrap()
        .account
        .bind_home(&mut recipe)
        .unwrap();
    let on_gemini = app
        .chat_accounts_for_model(Provider::Antigravity, &recipe, Some("gemini-3.8-flash"))
        .unwrap();
    assert_eq!(on_gemini.gauge.unwrap().fraction, 0.31);
    assert_eq!(on_gemini.gauge.unwrap().tone, ChipTone::Current);
    let on_claude = app
        .chat_accounts_for_model(Provider::Antigravity, &recipe, Some("claude-sonnet-4-5"))
        .unwrap();
    assert_eq!(on_claude.gauge.unwrap().fraction, 0.0);
    assert_eq!(on_claude.gauge.unwrap().tone, ChipTone::Exhausted);
    assert!(
        on_claude
            .gauge
            .unwrap()
            .label
            .contains("Claude and GPT models · Weekly usage: 0% left"),
        "{}",
        on_claude.gauge.unwrap().label
    );
}

/// A window whose reset time has passed since its figure was read no
/// longer leads; with every window refilled, each summary says so
/// rather than showing the old figure.
#[test]
fn every_summary_passes_over_refilled_windows() {
    let now = unix_seconds(NOW);
    // Read two minutes ago; the session reset a minute ago.
    let read = NOW - 120_000;
    let mut weekly = window(0.3, Some(now + 86_400));
    weekly.key = "weekly".into();
    weekly.kind = WindowKind::Weekly;
    weekly.label = "Weekly".into();
    let refilled_session = window(0.99, Some(now - 60));
    let some = state_with(Some(snapshot(vec![refilled_session.clone(), weekly], read)));
    assert_eq!(some.headline(NOW).unwrap().label, "Weekly");
    assert_eq!(
        account_gauge(&some, NOW, AccountUsageDisplay::Left)
            .unwrap()
            .label,
        "Weekly usage: 70% left"
    );
    assert_eq!(
        chip(&some, "Claude", NOW, AccountUsageDisplay::Left).usage_fraction,
        Some(0.7)
    );
    assert!(!some.refilled(NOW));

    let all = state_with(Some(snapshot(vec![refilled_session.clone()], read)));
    assert_eq!(all.headline(NOW), None);
    assert!(all.refilled(NOW));
    let gauge = account_gauge(&all, NOW, AccountUsageDisplay::Left).unwrap();
    assert_eq!(gauge.fraction, 1.0);
    // One model's allowance still running does not stand in for the
    // account's refilled windows.
    let mut fable = window(0.6, Some(now + 86_400));
    fable.key = "weekly_scoped:fable".into();
    fable.kind = WindowKind::Scoped;
    fable.label = "Weekly · Fable".into();
    let mut refilled_weekly = window(0.5, Some(now - 30));
    refilled_weekly.key = "weekly".into();
    refilled_weekly.kind = WindowKind::Weekly;
    let account_wide = state_with(Some(snapshot(
        vec![refilled_session.clone(), refilled_weekly, fable.clone()],
        read,
    )));
    for state in [&all, &account_wide] {
        assert_eq!(state.headline(NOW), None);
        assert!(state.refilled(NOW));
        for summary in [
            chip(state, "Claude", NOW, AccountUsageDisplay::Left),
            choice_chip(state, NOW, AccountUsageDisplay::Left),
        ] {
            assert_eq!(summary.text, "Refilled");
            assert_eq!(summary.usage_fraction, Some(1.0));
            assert_eq!(summary.tone, ChipTone::Stale);
        }
    }

    // Nor does that allowance refilling lift a limit on the account.
    let mut refilled_fable = fable;
    refilled_fable.used = 1.0;
    refilled_fable.resets_at = Some(now - 30);
    let mut limited = snapshot(vec![window(0.2, Some(now + 3_600)), refilled_fable], read);
    limited.ordinary_usage_allowed = Some(false);
    let limited = state_with(Some(limited));
    assert_eq!(
        chip(&limited, "Claude", NOW, AccountUsageDisplay::Left).text,
        "Out of usage"
    );
    assert_eq!(
        account_gauge(&limited, NOW, AccountUsageDisplay::Left)
            .unwrap()
            .tone,
        ChipTone::Exhausted
    );
}

#[test]
fn an_expired_limiting_window_stops_coloring_current_usage_as_exhausted() {
    let now = unix_seconds(NOW);
    let mut session = window(1.0, Some(now));
    session.binding = true;
    let mut weekly = window(0.2, Some(now + 3_600));
    weekly.key = "weekly".into();
    weekly.kind = WindowKind::Weekly;
    weekly.label = "Weekly".into();
    weekly.span_secs = Some(7 * 86_400);
    let mut lifted = snapshot(vec![session, weekly], NOW - 120_000);
    assert_eq!(lifted.status, UsageStatus::Limited);
    lifted.ordinary_usage_allowed = Some(false);

    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.account_ui.now_ms = NOW;
    let id = Account::system(Provider::Codex).id();
    let usage = app.account_ui.account_mut(&id).unwrap().usage_for_test();
    usage.present = true;
    usage.snapshot = Some(lifted);
    let account = app.account_ui.account(&id).unwrap();
    let mode = AccountUsageDisplay::Left;
    let before = NOW - 1;
    // Before the session resets, the week keeps its own color and figure,
    // while the spent session says so beside it.
    assert_eq!(chip(account, "Codex", before, mode).text, "80% left");
    assert_eq!(chip(account, "Codex", before, mode).tone, ChipTone::Current);
    let before_shorter = shorter_summary(account, before, mode).unwrap();
    assert_eq!(
        before_shorter.text,
        format!(
            "5-hour: out until {}",
            account::format_local_moment(now, unix_seconds(before))
        )
    );
    assert_eq!(before_shorter.tone, ChipTone::Exhausted);
    let before_gauge = account_gauge(account, before, mode).unwrap();
    assert_eq!(before_gauge.tone, ChipTone::Current);
    assert_eq!(before_gauge.fraction, 0.8);
    assert_eq!(
        before_gauge.shorter_warning,
        Some((before_shorter.text, ChipTone::Exhausted))
    );
    let gauge = account_gauge(account, NOW, mode).unwrap();
    assert_eq!(gauge.label, "Weekly usage: 80% left");
    assert_eq!(gauge.tone, ChipTone::Current);
    assert_eq!(gauge.shorter_warning, None);
    for summary in [
        chip(account, "Codex", NOW, mode),
        choice_chip(account, NOW, mode),
    ] {
        assert_eq!(summary.usage_fraction, Some(0.8));
        assert_eq!(summary.tone, ChipTone::Current);
        let tooltip = summary.tooltip.plain();
        assert!(tooltip.contains("5-hour: Refilled"), "{tooltip}");
        assert!(!tooltip.contains("Limited until it resets"), "{tooltip}");
    }
    let selected = vec!["window:session".to_owned()];
    let preview = preview_chips(account, "Codex", NOW, Some(&selected), mode);
    assert_eq!(preview[0].text, "5-hour: Refilled");
    assert_eq!(preview[0].tone, ChipTone::Stale);
    let choices = app
        .account_ui
        .choices(mode)
        .0
        .get(&Provider::Codex)
        .unwrap();
    let choice = choices
        .accounts
        .iter()
        .find(|choice| choice.id == id)
        .unwrap();
    assert!(
        choice.detail.contains("Weekly: 80% left"),
        "{}",
        choice.detail
    );
    assert_eq!(choice.tone, ChipTone::Current);
}

#[test]
fn only_an_exhausted_account_window_refilling_can_clear_an_explicit_denial() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.account_ui.now_ms = NOW;
    let id = Account::system(Provider::Codex).id();
    let now = unix_seconds(NOW);
    for (kind, used, still_current) in [
        (WindowKind::Session, 0.1, false),
        (WindowKind::Session, 0.1, true),
        (WindowKind::Scoped, 1.0, false),
    ] {
        let mut expired = window(used, Some(now));
        expired.kind = kind;
        let mut windows = vec![expired];
        if still_current {
            let mut weekly = window(0.2, Some(now + 3_600));
            weekly.key = "weekly".into();
            weekly.kind = WindowKind::Weekly;
            windows.push(weekly);
        }
        let mut denied = snapshot(windows, NOW - 120_000);
        denied.ordinary_usage_allowed = Some(false);
        denied.refresh_status(true, false);
        let usage = app.account_ui.account_mut(&id).unwrap().usage_for_test();
        usage.present = true;
        usage.snapshot = Some(denied);
        let account = app.account_ui.account(&id).unwrap();
        let mode = AccountUsageDisplay::Left;
        assert!(!account.refilled(NOW));
        assert!(
            chip(account, "Codex", NOW, mode)
                .text
                .starts_with("Out of usage")
        );
        assert!(
            choice_chip(account, NOW, mode)
                .text
                .starts_with("Out of usage")
        );
        let gauge = account_gauge(account, NOW, mode).unwrap();
        assert!(gauge.label.starts_with("Out of usage"), "{}", gauge.label);
        assert_eq!(gauge.tone, ChipTone::Exhausted);
        let choices = app
            .account_ui
            .choices(mode)
            .0
            .get(&Provider::Codex)
            .unwrap();
        let choice = choices
            .accounts
            .iter()
            .find(|choice| choice.id == id)
            .unwrap();
        assert!(choice.detail.contains("Out of usage"), "{}", choice.detail);
        assert_eq!(choice.usage_fraction, None);
    }
}

/// Claude marks one model's exhausted weekly allowance as the binding
/// limit while the account keeps working on every other model.
#[test]
fn a_chip_leads_with_the_account_not_one_models_allowance() {
    let mut scoped = window(1.0, None);
    scoped.key = "weekly_scoped:fable".into();
    scoped.kind = WindowKind::Scoped;
    scoped.label = "Weekly · Fable".into();
    scoped.binding = true;
    let mut weekly = window(0.95, None);
    weekly.key = "weekly_all".into();
    weekly.kind = WindowKind::Weekly;
    weekly.label = "Weekly".into();
    let state = state_with(Some(snapshot(
        vec![window(0.43, None), weekly, scoped],
        NOW,
    )));
    let chip = chip(&state, "Claude", NOW, AccountUsageDisplay::Left);
    assert_eq!(chip.text, "5% left");
    assert!(
        chip.tooltip.plain().contains("Weekly · Fable: 0% left"),
        "{}",
        chip.tooltip.plain()
    );
}

#[test]
fn a_chip_takes_the_warning_or_error_tone_as_its_account_runs_out() {
    let tone = |used: f32, status: UsageStatus| {
        let mut snapshot = snapshot(vec![window(used, None)], NOW);
        snapshot.status = status;
        chip(
            &state_with(Some(snapshot)),
            "Claude",
            NOW,
            AccountUsageDisplay::Left,
        )
    };
    assert_eq!(tone(0.05, UsageStatus::Ok).tone, ChipTone::Current);
    assert_eq!(tone(0.8, UsageStatus::Ok).tone, ChipTone::Low);
    // The provider's own verdict counts even below the local thresholds.
    assert_eq!(tone(0.5, UsageStatus::Warning).tone, ChipTone::Low);
    let exhausted = tone(1.0, UsageStatus::Limited);
    assert_eq!(exhausted.tone, ChipTone::Exhausted);
    assert_eq!(exhausted.text, "Out of usage");
    assert_eq!(tone(0.95, UsageStatus::Ok).tone, ChipTone::Exhausted);
    // However little is left, its ring looks like any other current one.
    for tone in [
        ChipTone::Current,
        ChipTone::Low,
        ChipTone::Exhausted,
        ChipTone::Attention,
    ] {
        assert!(tone.ring_tone().is_none(), "{tone:?}");
    }
    assert!(ChipTone::Stale.ring_tone().is_some());

    // Old figures stay muted however low they were.
    let mut old = snapshot(
        vec![window(1.0, None)],
        NOW - schedule::DISPLAY_STALE_AFTER - 1,
    );
    old.status = UsageStatus::Limited;
    assert_eq!(
        chip(
            &state_with(Some(old)),
            "Claude",
            NOW,
            AccountUsageDisplay::Left
        )
        .tone,
        ChipTone::Stale
    );
}

#[test]
fn a_limit_without_a_window_reads_as_limited_not_unlimited() {
    // Muse reports a login with no subscription usage this way.
    let mut limited = snapshot(Vec::new(), NOW);
    limited.status = UsageStatus::Limited;
    limited.detail = Some("This Muse login has no subscription usage".into());
    let summary = chip(
        &state_with(Some(limited)),
        "Muse",
        NOW,
        AccountUsageDisplay::Left,
    );
    assert_eq!(summary.text, "Out of usage");
    assert_eq!(summary.tone, ChipTone::Attention);
    assert_eq!(
        summary.tooltip.plain(),
        "This Muse login has no subscription usage"
    );

    let unlimited = chip(
        &state_with(Some(snapshot(Vec::new(), NOW))),
        "Muse",
        NOW,
        AccountUsageDisplay::Left,
    );
    assert_eq!(unlimited.text, "No limits");

    // As Muse's own account shows it: a login with no subscription usage at all,
    // not a limit that will reset, and a check that failed before any
    // answer, which its popover offers Sign in for.
    let mut muse = AccountState::new(Account::system(Provider::Muse));
    muse.usage_for_test().present = true;
    let mut limited = snapshot(Vec::new(), NOW);
    limited.status = UsageStatus::Limited;
    muse.usage_for_test().snapshot = Some(limited);
    assert_eq!(
        chip(&muse, "Muse", NOW, AccountUsageDisplay::Left).text,
        "No usage available"
    );
    assert_eq!(
        account_gauge(&muse, NOW, AccountUsageDisplay::Left)
            .unwrap()
            .label,
        "No usage available"
    );
    assert_eq!(
        LoginConflict::SameLogin {
            with: "Work".into()
        }
        .detail(),
        "Signed in to the same login as Work. Both share one usage limit. Use Archive duplicate in the extra home's menu to keep its files, or sign it in to another login."
    );
    muse.usage_for_test().snapshot = None;
    muse.usage_for_test().failure = Some("Muse did not answer within 30 seconds".into());
    assert_eq!(
        chip(&muse, "Muse", NOW, AccountUsageDisplay::Left).text,
        "Check failed"
    );
}

#[test]
fn old_figures_and_figures_from_before_a_reset_are_shown_as_of_when_they_were_read() {
    let observed = NOW - schedule::DISPLAY_STALE_AFTER - 1;
    let old = chip(
        &state_with(Some(snapshot(vec![window(0.5, None)], observed))),
        "Claude",
        NOW,
        AccountUsageDisplay::Left,
    );
    assert_eq!(old.tone, ChipTone::Stale);
    assert!(
        old.words().starts_with("50% left · updated "),
        "{}",
        old.words()
    );

    let reset = unix_seconds(NOW) - 60;
    let before_reset = snapshot(vec![window(0.9, Some(reset))], NOW - 5 * 60_000);
    assert!(reset_since(&before_reset, NOW));
    assert_eq!(
        chip(
            &state_with(Some(before_reset)),
            "Claude",
            NOW,
            AccountUsageDisplay::Left
        )
        .tone,
        ChipTone::Stale
    );
}

#[test]
fn codex_status_and_tooltip_age_the_windows_a_partial_report_omits() {
    use serde_json::json;

    let mut reading = account::codex::parse_rate_limits(
        &json!({"rateLimits": {
            "primary": {"usedPercent": 30, "resetsAt": unix_seconds(NOW) + 3600},
            "secondary": {"usedPercent": 99, "resetsAt": unix_seconds(NOW) - 60},
        }}),
        NOW - 120_000,
    );
    let update = account::codex::parse_update(&json!({"rateLimits": {
        "primary": {"usedPercent": 35, "resetsAt": unix_seconds(NOW) + 3600},
    }}))
    .unwrap();
    assert!(LiveReport::CodexLimits(update).apply(&mut reading, NOW, NOW));

    let mut state = AccountState::new(Account::system(Provider::Codex));
    state.usage_for_test().present = true;
    state.usage_for_test().snapshot = Some(reading);
    let summary = chip(&state, "Codex", NOW, AccountUsageDisplay::Left);
    assert!(summary.text.starts_with("65% left"), "{}", summary.text);
    assert!(summary.tooltip.plain().contains("Refilled"));
}

#[test]
fn a_signed_out_account_asks_for_a_sign_in_and_an_unanswered_one_says_so() {
    let signed_out = UsageSnapshot::state(UsageStatus::NeedsLogin, "signed out", NOW);
    let chip_for_login = chip(
        &state_with(Some(signed_out)),
        "Claude",
        NOW,
        AccountUsageDisplay::Left,
    );
    assert_eq!(chip_for_login.text, "Signed out");
    assert_eq!(chip_for_login.tone, ChipTone::Attention);
    assert!(chip_for_login.known);

    assert_eq!(
        chip(&state_with(None), "Claude", NOW, AccountUsageDisplay::Left).text,
        "Checking…"
    );
    let mut failed = state_with(None);
    failed.usage_for_test().failure = Some("Claude Code did not answer".into());
    let failed = chip(&failed, "Claude", NOW, AccountUsageDisplay::Left);
    assert_eq!(failed.text, "Check failed");
    assert_eq!(failed.tone, ChipTone::Stale);
    assert!(!failed.known);
    let tooltip = failed.tooltip.plain();
    assert!(tooltip.contains("Claude Code did not answer"), "{tooltip}");
    assert!(tooltip.contains("try again"), "{tooltip}");
}

#[test]
fn a_failed_check_keeps_figures_but_marks_the_status_bar_stale() {
    let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", NOW);
    snapshot.windows = vec![window(0.42, None)];
    let mut state = state_with(Some(snapshot));
    let current = chip(&state, "Codex", NOW, AccountUsageDisplay::Left);
    assert_ne!(current.tone, ChipTone::Stale);
    assert!(!current.tooltip.plain().contains("Last check failed"));
    state.usage_for_test().failure = Some("Codex could not read usage just now".into());
    let failed = chip(&state, "Codex", NOW, AccountUsageDisplay::Left);
    assert_eq!(failed.text, current.text);
    assert_eq!(failed.tone, ChipTone::Stale);
    assert!(
        failed
            .tooltip
            .plain()
            .ends_with("\nLast check failed: Codex could not read usage just now")
    );
}

#[test]
fn a_login_terminal_runs_the_probed_cli_at_home_and_is_not_an_agent() {
    let launch = login_launch(
        &Account::system(Provider::Claude),
        Path::new("/opt/bin/claude"),
        PathBuf::from("/home/reader"),
        false,
    )
    .expect("Claude has a login command");
    assert_eq!(launch.program, "/opt/bin/claude");
    assert_eq!(launch.arguments, ["auth", "login", "--claudeai"]);
    assert_eq!(launch.working_directory, Path::new("/home/reader"));
    assert_eq!(
        launch
            .environment
            .get("CLAUDE_CONFIG_DIR")
            .map(String::as_str),
        // The home every system launch exports: none unless cagents was
        // started with one, since an explicit default would move the
        // login's record out of `~/.claude.json`.
        Account::system(Provider::Claude)
            .launch_home()
            .as_deref()
            .and_then(Path::to_str)
    );
    // Unset when not exported, so the daemon's own value is not inherited.
    assert_eq!(
        launch.unset_environment.contains("CLAUDE_CONFIG_DIR"),
        Account::system(Provider::Claude).launch_home().is_none()
    );
    assert!(signs_in(&Account::system(Provider::Claude), &launch));
    assert_eq!(Provider::recognize_launch(&launch), None);
    assert!(is_sign_in(&launch));

    let managed = Account::managed(
        Provider::Codex,
        uuid::Uuid::from_u128(1),
        PathBuf::from("/accounts/work"),
    );
    for (device, arguments) in [
        (false, &["login"][..]),
        (true, &["login", "--device-auth"][..]),
    ] {
        let launch = login_launch(
            &managed,
            Path::new("/usr/bin/codex"),
            PathBuf::from("/h"),
            device,
        )
        .expect("Codex logs in");
        assert_eq!(launch.arguments, arguments);
        assert_eq!(Provider::recognize_launch(&launch), None);
        assert_eq!(
            launch.environment.get("CODEX_HOME").map(String::as_str),
            Some("/accounts/work")
        );
        assert!(is_sign_in(&launch));
    }
}

/// Antigravity's account is an option of its login command, so the
/// sign-in is matched by the home the command names.
#[test]
fn an_antigravity_sign_in_signs_in_the_account_whose_home_it_names() {
    let work = Account::managed(
        Provider::Antigravity,
        uuid::Uuid::from_u128(7),
        PathBuf::from("/accounts/antigravity/work"),
    );
    let other = Account::managed(
        Provider::Antigravity,
        uuid::Uuid::from_u128(8),
        PathBuf::from("/accounts/antigravity/other"),
    );
    let system = Account::system(Provider::Antigravity);
    let launch = login_launch(&work, Path::new("/usr/bin/agy"), PathBuf::from("/h"), false)
        .expect("Antigravity logs in");
    assert_eq!(
        launch.arguments,
        [
            "acp",
            "--gemini_dir",
            "/accounts/antigravity/work",
            "--login",
            "--disable-telemetry"
        ]
    );
    assert_eq!(Provider::recognize_launch(&launch), None);
    assert!(is_sign_in(&launch));
    assert!(signs_in(&work, &launch));
    assert!(!signs_in(&other, &launch));
    assert!(!signs_in(&system, &launch));
    assert!(!signs_in(&Account::system(Provider::Claude), &launch));
    assert!(!names_home(Provider::Claude, &launch));
    assert!(names_home(Provider::Antigravity, &launch));

    // The system account's sign-in names no home.
    let launch = login_launch(
        &system,
        Path::new("/usr/bin/agy"),
        PathBuf::from("/h"),
        false,
    )
    .expect("Antigravity logs in");
    assert_eq!(launch.arguments, ["acp", "--login", "--disable-telemetry"]);
    assert!(is_sign_in(&launch));
    assert!(signs_in(&system, &launch));
    assert!(!signs_in(&work, &launch));

    // Only the login command is a sign-in, whatever home it names.
    let mut chat =
        login_launch(&work, Path::new("/usr/bin/agy"), PathBuf::from("/h"), false).unwrap();
    chat.arguments = ["acp", "--gemini_dir", "/accounts/antigravity/work"]
        .map(str::to_owned)
        .into();
    assert!(!is_sign_in(&chat));
    chat.arguments = [
        "acp",
        "--gemini_dir",
        "relative",
        "--login",
        "--disable-telemetry",
    ]
    .map(str::to_owned)
    .into();
    assert!(!is_sign_in(&chat), "an unreadable home is no sign-in");
}

/// Adds an Antigravity account as signing in to one records it, which is
/// without an address.
fn add_antigravity(app: &mut Cagents, key: u128) -> AccountId {
    let provider = Provider::Antigravity;
    let key = uuid::Uuid::from_u128(key);
    let homes = app
        .account_ui
        .homes
        .get_or_insert_with(|| Homes::at("/cagents-fixture/accounts"))
        .clone();
    let mut registry = app.account_ui.registry.clone();
    registry
        .register(
            registry::Registered {
                key,
                provider,
                linked_home: None,
                label: None,
                email: None,
                organization: None,
                added_at: 0,
            },
            &[],
        )
        .unwrap();
    app.account_ui.set_registry(registry);
    Account::managed(provider, key, homes.path(provider, key)).id()
}

/// Until an address is known of them, several Antigravity accounts are told
/// apart by the order they were added, unless the reader names them.
#[test]
fn several_antigravity_accounts_are_numbered_until_named() {
    let mut app = context_inspector_test_app(false);
    // An account with an address, which needs no number.
    let addressed = app
        .account_ui
        .add_managed_fixture(Provider::Antigravity, 9100);
    let name = |app: &Cagents, id: &AccountId| {
        app.account_ui
            .display_name(app.account_ui.account(id).unwrap())
    };
    let first = add_antigravity(&mut app, 9101);
    assert_eq!(name(&app, &first), "Antigravity account");
    let second = add_antigravity(&mut app, 9102);
    assert_eq!(name(&app, &first), "Antigravity account 1");
    assert_eq!(name(&app, &second), "Antigravity account 2");
    assert!(!name(&app, &addressed).contains("account"));
    app.account_ui.set_fixture_label(&second, Some("Work"));
    assert_eq!(name(&app, &first), "Antigravity account");
    assert_eq!(name(&app, &second), "Work");
}

/// OpenCode runs on logins to other services, and has none of its own.
#[test]
fn an_opencode_account_is_named_by_what_it_signs_in_to() {
    let mut app = context_inspector_test_app(false);
    let id = Account::system(Provider::OpenCode).id();
    let sign_in = |app: &mut Cagents, services: &[&str]| {
        let usage = app.account_ui.account_mut(&id).unwrap().usage_for_test();
        usage.present = true;
        usage.sign_in_name = (!services.is_empty())
            .then(|| SignInName::Services(services.iter().map(|id| (*id).to_owned()).collect()));
        usage.identity = Some(Identity::default());
        usage.snapshot = Some(UsageSnapshot::state(UsageStatus::Ok, "", NOW));
    };
    let names = |app: &Cagents| {
        let account = app.account_ui.account(&id).unwrap();
        let tip = app.account_tip(account, NOW).plain();
        (
            app.account_ui.short_name(account),
            app.account_ui.display_name(account),
            tip.lines()
                .find_map(|line| line.strip_prefix("Signed in to "))
                .map(str::to_owned),
        )
    };
    sign_in(&mut app, &[]);
    let own = ("Own login".into(), "OpenCode's own login".into(), None);
    assert_eq!(names(&app), own);
    let bar_name = |app: &Cagents| app.bar_name(app.account_ui.account(&id).unwrap());
    assert_eq!(bar_name(&app), (None, "OpenCode".into()));
    sign_in(&mut app, &["openai", "anthropic"]);
    let both = (
        "Anthropic, OpenAI".into(),
        "OpenCode (Anthropic, OpenAI)".into(),
        None,
    );
    assert_eq!(names(&app), both);
    assert_eq!(
        bar_name(&app),
        (Some("OpenCode"), "Anthropic, OpenAI".into())
    );
    // The rest are counted, and the tip says which they are.
    sign_in(&mut app, &["xai", "openai", "anthropic", "github-copilot"]);
    let (short, full, rest) = names(&app);
    assert_eq!(short, "Anthropic, GitHub Copilot +2");
    assert_eq!(full, "OpenCode (Anthropic, GitHub Copilot +2)");
    assert_eq!(
        rest.as_deref(),
        Some("Anthropic, GitHub Copilot, OpenAI, xAI")
    );
}

#[test]
fn antigravity_accounts_are_named_by_their_sign_ins_address() {
    let mut app = context_inspector_test_app(false);
    let own = Account::system(Provider::Antigravity).id();
    let first = add_antigravity(&mut app, 9101);
    let second = add_antigravity(&mut app, 9102);
    let sign_in = |app: &mut Cagents, id: &AccountId, address: Option<&str>| {
        let usage = app.account_ui.account_mut(id).unwrap().usage_for_test();
        usage.present = true;
        usage.sign_in_name = address.map(|address| SignInName::Address(address.to_owned()));
        usage.identity = Some(Identity::default());
        usage.snapshot = Some(UsageSnapshot::state(UsageStatus::Ok, "", NOW));
    };
    let names = |app: &Cagents| {
        [&own, &first, &second].map(|id| {
            app.account_ui
                .short_name(app.account_ui.account(id).unwrap())
        })
    };
    sign_in(&mut app, &own, Some("own@example.test"));
    sign_in(&mut app, &first, Some("work@example.test"));
    sign_in(&mut app, &second, None);
    // The one whose address isn't known keeps the name it had.
    assert_eq!(
        names(&app),
        ["own@example.test", "work@example.test", "Account"]
    );
    // Signed out, it is still that account.
    let usage = app.account_ui.account_mut(&first).unwrap().usage_for_test();
    usage.identity = None;
    usage.snapshot = Some(UsageSnapshot::state(UsageStatus::NeedsLogin, "", NOW));
    assert_eq!(names(&app)[1], "work@example.test");

    // One login in several homes says which each is, in whatever case, and
    // none of them is refused, hidden or counted as another for it.
    sign_in(&mut app, &own, Some("me@example.test"));
    sign_in(&mut app, &first, Some("Me@example.test"));
    assert_eq!(
        names(&app),
        ["Own login · me@example.test", "Me@example.test", "Account"]
    );
    sign_in(&mut app, &second, Some("me@example.test"));
    assert_eq!(
        names(&app),
        [
            "Own login · me@example.test",
            "Account 1 · Me@example.test",
            "Account 2 · me@example.test"
        ]
    );
    for id in [&own, &first, &second] {
        let state = &app.account_ui;
        assert_eq!(state.login_conflict(state.account(id).unwrap()), None);
    }
    assert_eq!(
        app.account_ui
            .referred_name(app.account_ui.account(&own).unwrap()),
        "Antigravity's own login (me@example.test)"
    );

    // A name the reader gave stands in front of the address, and leaves
    // nothing for the others to be told from.
    app.account_ui.set_fixture_label(&first, Some("Work"));
    app.account_ui.set_fixture_label(&second, Some("Side"));
    assert_eq!(names(&app), ["me@example.test", "Work", "Side"]);

    // Hidden as every address is, but for those on domains nobody has.
    sign_in(&mut app, &own, Some("me@tides.dev"));
    assert_eq!(names(&app)[0], "me@tides.dev");
    app.account_ui.alias_addresses_for_test();
    let hidden = names(&app);
    assert!(hidden[0].starts_with("Account "), "{hidden:?}");
    assert!(!hidden[0].contains("tides"), "{hidden:?}");
}

#[test]
fn linked_antigravity_homes_with_the_same_basename_are_distinguished_in_both_pickers() {
    let provider = Provider::Antigravity;
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let mut registry = app.account_ui.registry.clone();
    let homes = [
        ("work/config/.gemini", "Antigravity · work/config/.gemini"),
        (
            "personal/config/.gemini",
            "Antigravity · personal/config/.gemini",
        ),
        ("spare/separate", "Antigravity · separate"),
    ];
    let expected = homes.map(|(relative, label)| {
        let home = directory.path().join(relative);
        std::fs::create_dir_all(&home).unwrap();
        let key = registry
            .link(provider, uuid::Uuid::new_v4(), home.clone(), None, None, 0)
            .unwrap();
        (Account::linked(provider, key, home).id(), label)
    });
    app.account_ui.set_registry(registry);
    for (id, _) in &expected {
        app.account_ui
            .account_mut(id)
            .unwrap()
            .usage_for_test()
            .present = true;
    }
    let session = crate::chat::fresh_session(
        provider,
        crate::model::TerminalId::new(),
        "/fixture".into(),
        &Account::system(provider),
    )
    .unwrap();
    let choices = app.chat_accounts(provider, &session.launch.recipe).unwrap();
    let settings = app
        .default_account_choices()
        .into_iter()
        .find_map(|(agent, choices)| (agent == provider).then_some(choices))
        .unwrap();
    for (id, label) in expected {
        assert!(
            choices
                .choices
                .iter()
                .any(|choice| choice.id == &id && choice.label == label)
        );
        assert!(
            settings
                .iter()
                .any(|choice| choice.id == id && choice.label == label)
        );
    }
}

/// A chat's rejection is reported against the account it runs on, not
/// against the provider's system account.
#[test]
fn an_antigravity_rejection_is_reported_against_the_chats_own_account() {
    let mut app = context_inspector_test_app(false);
    let managed = app
        .account_ui
        .add_managed_fixture(Provider::Antigravity, 9001);
    let account = app.account_ui.account(&managed).unwrap().account.clone();
    let mut recipe = LaunchRecipe {
        program: "agy".into(),
        arguments: vec!["acp".into()],
        working_directory: PathBuf::from("/work"),
        environment: BTreeMap::new(),
        unset_environment: BTreeSet::new(),
    };
    account.bind_home(&mut recipe).unwrap();
    assert_eq!(
        app.reporting_account(Provider::Antigravity, &recipe),
        Some(managed.clone())
    );
    let system = Account::system(Provider::Antigravity).id();
    recipe.arguments = vec!["acp".into()];
    assert_eq!(
        app.reporting_account(Provider::Antigravity, &recipe),
        app.account_ui.account(&system).map(|_| system)
    );
    assert!(
        app.chat_accounts(Provider::Antigravity, &recipe).is_some(),
        "its chats offer an account picker"
    );
}

#[test]
fn a_muse_sign_in_signs_in_its_system_account() {
    let system = Account::system(Provider::Muse);
    let launch = login_launch(
        &system,
        Path::new("/opt/bin/muse-upstream"),
        PathBuf::from("/h"),
        false,
    )
    .expect("Muse logs in");
    assert_eq!(launch.arguments, ["login"]);
    assert_eq!(Provider::recognize_launch(&launch), None);
    assert!(is_sign_in(&launch));
    assert!(signs_in(&system, &launch));
    assert!(!signs_in(&Account::system(Provider::Codex), &launch));
    let claude = login_launch(
        &Account::system(Provider::Claude),
        Path::new("/opt/bin/claude"),
        PathBuf::from("/h"),
        false,
    )
    .expect("Claude logs in");
    assert!(!signs_in(&Account::system(Provider::Codex), &claude));
}

#[test]
fn only_a_providers_sign_in_is_kept_off_the_disk() {
    let recipe = |program: &str, arguments: &[&str]| LaunchRecipe {
        unset_environment: Default::default(),
        program: program.to_owned(),
        arguments: arguments
            .iter()
            .map(|argument| (*argument).to_owned())
            .collect(),
        working_directory: PathBuf::from("/h"),
        environment: BTreeMap::new(),
    };
    assert!(is_sign_in(&recipe("/opt/bin/claude", &["auth", "login"])));
    assert!(is_sign_in(&recipe(
        "claude",
        &["auth", "login", "--claudeai"]
    )));
    assert!(is_sign_in(&recipe("codex", &["login"])));
    assert!(is_sign_in(&recipe("codex", &["login", "--device-auth"])));
    // Muse's login runs through its upstream executable, as cagents
    // starts it, or through the `muse` a reader types.
    assert!(is_sign_in(&recipe("/opt/bin/muse-upstream", &["login"])));
    assert!(is_sign_in(&recipe("muse", &["login"])));
    assert!(!is_sign_in(&recipe("muse-upstream", &["acp"])));
    assert!(!is_sign_in(&recipe("agy", &["login"])));
    assert!(is_sign_in(&recipe(
        "/usr/bin/agy",
        &["acp", "--login", "--disable-telemetry"]
    )));
    assert!(!is_sign_in(&recipe("agy", &["acp"])));
    assert!(!is_sign_in(&recipe("claude", &[])));
    assert!(!is_sign_in(&recipe("claude", &["login"])));
    assert!(!is_sign_in(&recipe(
        "claude",
        &["auth", "login", "--console"]
    )));
    assert!(!is_sign_in(&recipe("codex", &["login", "--api-key"])));
    assert!(!is_sign_in(&recipe("/bin/fish", &["login"])));
}

#[test]
fn a_conversation_runs_on_the_account_its_recipe_points_at() {
    let mut state = State::default();
    let managed = state.add_managed_fixture(Provider::Claude, 5);
    let home = state
        .account(&managed)
        .unwrap()
        .account
        .resolved_home()
        .unwrap();
    let mut recipe = LaunchRecipe {
        unset_environment: Default::default(),
        program: "claude".into(),
        arguments: Vec::new(),
        working_directory: PathBuf::from("/w"),
        environment: BTreeMap::new(),
    };
    let choices = ProviderChoices::of(&state, Provider::Claude, AccountUsageDisplay::Left);
    let found = |recipe: &LaunchRecipe| {
        choices
            .running(recipe)
            .map(|index| choices.accounts[index].id.clone())
    };
    assert_eq!(found(&recipe), Some(Account::system(Provider::Claude).id()));
    recipe
        .environment
        .insert("CLAUDE_CONFIG_DIR".into(), home.display().to_string());
    assert_eq!(found(&recipe), Some(managed));
    recipe
        .environment
        .insert("CLAUDE_CONFIG_DIR".into(), "/somewhere/else".into());
    assert_eq!(found(&recipe), None);
    // An unset home is the CLI's default: the system login's, unless
    // this window's system account names a home of its own.
    recipe.environment.remove("CLAUDE_CONFIG_DIR");
    recipe.unset_environment.insert("CLAUDE_CONFIG_DIR".into());
    assert_eq!(
        found(&recipe),
        Account::system(Provider::Claude)
            .launch_home()
            .is_none()
            .then(|| Account::system(Provider::Claude).id())
    );
}

/// Escape returns the keyboard to the control that opened the account
/// menu; with none open, it leaves the keyboard alone.
#[test]
fn dismissing_an_account_menu_returns_to_its_control() {
    use crate::app::tests::task_focuses;
    let mut app = context_inspector_test_app(false);
    app.account_ui.table.add_menu = true;
    assert_eq!(app.account_escape_opener(), Some(table::add_id()));
    let task = app.update_account_ui(Action::Dismiss(table::add_id()));
    assert!(!app.account_ui.table.add_menu);
    assert_eq!(task_focuses(task, &table::add_id()), (true, false));
    assert_eq!(app.account_escape_opener(), None);
    let task = app.update_account_ui(Action::Dismiss(table::add_id()));
    assert_eq!(task_focuses(task, &table::add_id()), (false, true));
}
