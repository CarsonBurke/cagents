/// Antigravity's probe answers a working sign-in with its plan and each
/// model pool's quota. That system login is listed, with its plan; its
/// chip names the pool with least left, and says why when the quota
/// could not be read. Signed out, it asks for sign-in again.
#[test]
fn a_signed_in_antigravity_login_shows_its_model_pools_or_why_it_cannot() {
    const TIMED_OUT: &str = "Antigravity took too long to report its usage limits.";
    let mut app = context_inspector_test_app(false);
    let provider = Provider::Antigravity;
    let id = Account::system(provider).id();
    app.account_ui.installed.insert(provider, true);
    assert!(!table::row_ids_for_test(&app.account_ui, provider).contains(&id));
    let answer = |app: &mut Cagents, status, plan: Option<&str>, windows: Vec<UsageWindow>| {
        let now = app.account_ui.now_ms;
        let (_, ticket) = admit_actual_ticket(app, &id, now);
        let mut snapshot = UsageSnapshot::state(status, TIMED_OUT, now);
        snapshot.plan_display_name = plan.map(str::to_owned);
        if !windows.is_empty() {
            snapshot.detail = None;
        }
        snapshot.windows = windows;
        drop(
            app.update(Message::AccountUi(Action::ProbeFinished(ticket.answered(
                Outcome::Answered {
                    catalog: None,
                    identity: plan.map(|plan| Identity {
                        plan: Some(plan.into()),
                        ..Identity::default()
                    }),
                    snapshot: Box::new(snapshot),
                },
                false,
            )))),
        );
        app.account_ui.now_ms = now + schedule::MANUAL_DEBOUNCE + 1;
    };
    let shown = |app: &Cagents| {
        chip(
            app.account_ui.account(&id).unwrap(),
            "Antigravity",
            app.account_ui.now_ms,
            AccountUsageDisplay::Left,
        )
    };

    answer(&mut app, UsageStatus::Ok, Some("Google AI Pro"), Vec::new());
    assert!(table::row_ids_for_test(&app.account_ui, provider).contains(&id));
    let state = app.account_ui.account(&id).unwrap();
    let snapshot = state.usage().snapshot.as_ref().unwrap();
    assert_eq!(snapshot.plan_display_name.as_deref(), Some("Google AI Pro"));
    let unread = shown(&app);
    assert_eq!(unread.text, "Limits unavailable");
    assert_eq!(unread.usage_fraction, None);
    assert_eq!(unread.tone, ChipTone::Stale);
    assert!(
        unread.tooltip.plain().contains(TIMED_OUT),
        "{}",
        unread.tooltip.plain()
    );
    assert_eq!(
        unread_limits(provider, snapshot).as_deref(),
        Some(TIMED_OUT)
    );
    // Claude and Codex logins can have no limits at all, and say so.
    assert_eq!(unread_limits(Provider::Claude, snapshot), None);
    // A status-bar pick of pools saved earlier says why there are none,
    // not that each pick went unreported.
    let picked = vec![
        "window:agy:Gemini Models:gemini-5h".to_owned(),
        "window:agy:Claude and GPT models:3p-weekly".to_owned(),
    ];
    let previews = preview_chips(
        app.account_ui.account(&id).unwrap(),
        "Antigravity",
        app.account_ui.now_ms,
        Some(&picked),
        AccountUsageDisplay::Left,
    );
    assert_eq!(previews.len(), 1);
    assert_eq!(previews[0].text, "Limits unavailable");
    assert!(!previews[0].tooltip.plain().contains("not reported"));
    assert_eq!(
        picked
            .iter()
            .map(|row| preview_row_name(row))
            .collect::<Vec<_>>(),
        ["Gemini Models · 5-hour", "Claude and GPT models · Weekly"]
    );

    let now_seconds = unix_seconds(app.account_ui.now_ms);
    let pooled = |pool: &str, period: &str, used: f32, reset_in: i64| UsageWindow {
        key: format!("agy:{pool}:{period}"),
        kind: account::WindowKind::Scoped,
        label: format!("{pool} · {period}"),
        used,
        resets_at: Some(now_seconds + reset_in),
        span_secs: None,
        binding: false,
    };
    answer(
        &mut app,
        UsageStatus::Warning,
        Some("Google AI Pro"),
        vec![
            pooled("Gemini Models", "5-hour", 0.35, 2 * 3600),
            pooled("Gemini Models", "Weekly", 0.19, 4 * 86_400),
            pooled("Claude and GPT models", "5-hour", 0.86, 3 * 3600),
            pooled("Claude and GPT models", "Weekly", 0.58, 5 * 86_400),
        ],
    );
    let quota = shown(&app);
    // The main pool's week leads, without the pool prefix, and a warning on
    // the third-party pool does not tint the Gemini week.
    assert_eq!(quota.text, "81% left");
    let (window, figure) = choice_figure(
        app.account_ui.account(&id).unwrap(),
        app.account_ui.now_ms,
        AccountUsageDisplay::Left,
    );
    assert_eq!(window, Some("Weekly"));
    assert_eq!(figure.text, "81% left");
    assert!(
        quota
            .when
            .as_deref()
            .is_some_and(|when| when.starts_with("resets in ")),
        "{:?}",
        quota.when
    );
    assert_eq!(quota.tone, ChipTone::Current);
    // Every pool's windows are behind it in order: main week, main 5-hour,
    // then special pool week and 5-hour.
    let tip = quota.tooltip.plain();
    let lines: Vec<_> = tip.lines().collect();
    assert!(lines[1].starts_with("Gemini Models · Weekly:"), "{tip}");
    assert!(lines[2].starts_with("Gemini Models · 5-hour:"), "{tip}");
    assert!(
        lines[3].starts_with("Claude and GPT models · Weekly:"),
        "{tip}"
    );
    assert!(
        lines[4].starts_with("Claude and GPT models · 5-hour:"),
        "{tip}"
    );
    assert!(!tip.contains("Limits"), "{tip}");

    answer(&mut app, UsageStatus::NeedsLogin, None, Vec::new());
    assert_eq!(app.account_ui.provider_status(provider), "Signed out");
}

/// A check saved before cagents read Antigravity's quota does not
/// claim Antigravity cannot report one.
#[test]
fn a_saved_check_from_before_quota_says_it_is_not_checked_yet() {
    let mut snapshot = UsageSnapshot::state(
        UsageStatus::Ok,
        "Antigravity does not report usage limits",
        1,
    );
    assert_eq!(
        unread_limits(Provider::Antigravity, &snapshot).as_deref(),
        Some("Antigravity's usage limits haven't been checked yet.")
    );
    snapshot.detail = None;
    assert_eq!(
        unread_limits(Provider::Antigravity, &snapshot).as_deref(),
        Some("Antigravity didn't return any usage limits for this account.")
    );
    snapshot.status = UsageStatus::NeedsLogin;
    assert_eq!(unread_limits(Provider::Antigravity, &snapshot), None);
}

#[test]
fn codex_device_relogin_keeps_the_home_and_other_browser_preparation() {
    let mut app = context_inspector_test_app(false);
    let id = app.account_ui.add_managed_fixture(Provider::Codex, 513);
    let home = app
        .account_ui
        .account(&id)
        .unwrap()
        .account
        .resolved_home()
        .unwrap();
    app.account_ui.browser_preparing = true;
    let _ = app.open_login(&id, Provider::Codex, true, Ok("/tools/codex".into()));
    assert!(app.account_ui.browser_preparing);
    assert!(
        app.account_ui.logins.is_empty(),
        "re-login must not add another home"
    );
    let card = app.sign_in_card(Provider::Codex, &home).unwrap();
    let CardKind::Terminal(session) = &app.card_state(card).unwrap().kind else {
        panic!("sign-in terminal expected");
    };
    assert_eq!(session.launch.arguments, ["login", "--device-auth"]);
    assert_eq!(
        session.launch.environment["CODEX_HOME"],
        home.display().to_string()
    );
    let count = app.durable.cards.len();
    let _ = app.open_login(&id, Provider::Codex, true, Ok("/tools/codex".into()));
    assert_eq!(
        app.durable.cards.len(),
        count,
        "same-home login cannot race"
    );
    let _ = app.open_login(&id, Provider::Codex, true, Err("fixture".into()));
    assert!(app.account_ui.browser_preparing);
}

#[test]
fn a_slow_relogin_remains_intentional_until_verified_and_then_releases_intent() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let (key, id) = linked_logins(&mut app, directory.path(), &["work@example.com"])
        .pop()
        .unwrap();
    let reply = signed_in_as(&mut app, &id, "work@example.com");
    let _ = app.update(reply);
    let _ = app.open_login(&id, Provider::Codex, true, Ok("/tools/codex".into()));
    let state = app.account_ui.account_mut(&id).unwrap();
    state
        .schedule_for_test()
        .await_login(now_ms() - 2 * account::schedule::LOGIN_WATCH);
    assert!(!state.schedule().awaiting_login(now_ms()));
    assert!(state.sign_in_terminal.is_some());
    let reply = signed_in_as(&mut app, &id, "new@example.com");
    let _ = app.update(reply);
    assert_eq!(
        app.account_ui.registry.find(key).unwrap().email.as_deref(),
        Some("work@example.com")
    );
    accept_reported_login(&mut app, &id);
    assert_eq!(
        app.account_ui.registry.find(key).unwrap().email.as_deref(),
        Some("new@example.com")
    );
    let state = app.account_ui.account(&id).unwrap();
    assert!(state.sign_in_terminal.is_none());
    assert!(!state.schedule().awaiting_login(now_ms()));
    // Even if the auth terminal remains open, its completed intent cannot
    // authorize a later replacement of this home's credentials.
    let reply = signed_in_as(&mut app, &id, "unexpected@example.com");
    let _ = app.update(reply);
    assert_eq!(
        app.account_ui.registry.find(key).unwrap().email.as_deref(),
        Some("new@example.com")
    );
    assert!(matches!(
        app.account_ui
            .login_conflict(app.account_ui.account(&id).unwrap()),
        Some(LoginConflict::Changed { .. })
    ));
}

/// Only a sign-in whose CLI exited cleanly is taken to have written the
/// record its login is read from; a closed or failed one settles nothing.
#[test]
fn a_finished_sign_in_settles_the_next_disagreement_and_a_closed_one_does_not() {
    for (code, signal, settles) in [
        (Some(0), None, true),
        (Some(1), None, false),
        (None, Some("SIGHUP"), false),
    ] {
        let mut app = context_inspector_test_app(false);
        let id = app.account_ui.add_managed_fixture(Provider::Claude, 515);
        let home = app
            .account_ui
            .account(&id)
            .unwrap()
            .account
            .resolved_home()
            .unwrap();
        let _ = app.open_login(&id, Provider::Claude, false, Ok("/tools/claude".into()));
        let card = app.sign_in_card(Provider::Claude, &home).unwrap();
        let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
            unreachable!()
        };
        session.continuity = TerminalContinuity::Exited {
            last_exit: crate::model::TerminalExit {
                code,
                signal: signal.map(str::to_owned),
                occurred_at_unix_ms: 42,
            },
        };
        app.refresh_login_watch(&id, NOW);
        let state = app.account_ui.account(&id).unwrap();
        assert!(state.sign_in_terminal.is_none());
        assert_eq!(
            state.probe.record_finished_login_for_test(),
            settles,
            "{code:?} {signal:?}"
        );
        assert!(
            state.probe.profile_pending(),
            "every completed sign-in verifies fresh profile metadata, independently of settlement eligibility"
        );
    }
}

/// A conversation asks its provider again once for each sign-in, so a
/// reading that only finds the account as it was is not another.
#[test]
fn only_a_reading_after_a_sign_in_counts_as_one() {
    let mut app = context_inspector_test_app(false);
    let id = app.account_ui.add_managed_fixture(Provider::Claude, 516);
    let read = |app: &mut Cagents, status| {
        let reading = app.account_ui.reading_for_test(&id, status);
        drop(app.update(Message::AccountUi(reading)));
        let confirmed = app.account_login_confirmed(&id);
        (confirmed.readings, confirmed.sign_ins)
    };
    assert_eq!(read(&mut app, UsageStatus::Ok), (1, 1));
    assert_eq!(read(&mut app, UsageStatus::Ok), (2, 1));
    assert_eq!(read(&mut app, UsageStatus::NeedsLogin), (2, 1));
    assert_eq!(read(&mut app, UsageStatus::Ok), (3, 2));

    // Signed in again here while the account still read as signed in.
    let home = app
        .account_ui
        .account(&id)
        .unwrap()
        .account
        .resolved_home()
        .unwrap();
    let _ = app.open_login(&id, Provider::Claude, false, Ok("/tools/claude".into()));
    let card = app.sign_in_card(Provider::Claude, &home).unwrap();
    app.cards
        .insert(card, CardRuntime::Failed("fixture failure".into()));
    app.refresh_login_watch(&id, now_ms());
    assert_eq!(read(&mut app, UsageStatus::Ok), (4, 3));
    assert_eq!(read(&mut app, UsageStatus::Ok), (5, 3));
}

#[test]
fn failed_relogin_has_one_final_verification_grace() {
    let mut app = context_inspector_test_app(false);
    let id = app.account_ui.add_managed_fixture(Provider::Claude, 514);
    let home = app
        .account_ui
        .account(&id)
        .unwrap()
        .account
        .resolved_home()
        .unwrap();
    let _ = app.open_login(&id, Provider::Claude, false, Ok("/tools/claude".into()));
    let card = app.sign_in_card(Provider::Claude, &home).unwrap();
    app.cards
        .insert(card, CardRuntime::Failed("fixture failure".into()));
    app.refresh_login_watch(&id, NOW);
    let state = app.account_ui.account(&id).unwrap();
    assert!(state.sign_in_terminal.is_none());
    assert!(state.schedule().awaiting_login(NOW));
    app.refresh_login_watch(&id, NOW + 2 * account::schedule::LOGIN_WATCH);
    assert!(
        !app.account_ui
            .account(&id)
            .unwrap()
            .schedule()
            .awaiting_login(NOW + 2 * account::schedule::LOGIN_WATCH)
    );
}

#[test]
fn browser_add_is_fenced_before_async_home_creation_and_errors_release_it() {
    let mut app = context_inspector_test_app(false);
    app.account_ui.homes = Some(Homes::at("/cagents-fixture/accounts"));
    let _first = app.add_account(Provider::Codex, false);
    assert!(app.account_ui.browser_preparing);
    // Another one goes on with a code by itself, and says why.
    let _second = app.add_account(Provider::Codex, false);
    assert!(app.account_ui.logins.is_empty());
    assert!(app.status.as_ref().is_some_and(|notice| {
        notice
            .message
            .starts_with("Codex's browser sign-in is busy, so this sign-in uses a code.")
    }));
    // A device-code request is independent and cannot clear the browser fence.
    let _ = app.open_account_login(Provider::Codex, true, None, Err("fixture".into()));
    assert!(app.account_ui.browser_preparing);
    let _ = app.open_account_login(Provider::Codex, false, None, Err("fixture".into()));
    assert!(!app.account_ui.browser_preparing);
}

/// A browser found taken only once the home was made signs in with a code,
/// and lets the next browser sign-in through.
#[test]
fn a_new_account_whose_browser_is_taken_signs_in_with_a_code() {
    let mut app = context_inspector_test_app(false);
    app.account_ui.homes = Some(Homes::at("/cagents-fixture/accounts"));
    drop(app.add_account(Provider::Codex, false));
    let key = uuid::Uuid::from_u128(512);
    let home = PathBuf::from("/cagents-fixture/accounts/codex").join(key.to_string());
    let mut answered = |result| {
        // The older notice doesn't keep the reason from being said.
        app.status = Some(TransientNotice::success(Raised::Asked, "An older notice"));
        let _ = app.update(Message::AccountUi(Action::HomeReady {
            provider: Provider::Codex,
            device: false,
            recovery: None,
            left_out: Vec::new(),
            code_instead: true,
            result,
        }));
        app.status.as_ref().unwrap().message.to_string()
    };
    assert!(answered(Err("fixture".into())).starts_with("Couldn't add"));
    let said = answered(Ok((key, home.clone(), "/tools/codex".into(), None)));
    assert!(said.starts_with("Codex's browser sign-in is busy"));
    assert!(!app.account_ui.browser_preparing);
    let card = app.sign_in_card(Provider::Codex, &home).unwrap();
    assert!(matches!(
        &app.card_state(card).unwrap().kind,
        CardKind::Terminal(session) if session.launch.arguments == ["login", "--device-auth"]
    ));
    assert!(!app.signs_in_by_browser(&app.account_ui.logins[0]));
}

/// A sign-in waiting on the browser can go on with a code: the browser's is
/// cancelled, and the code gets a home of its own.
#[test]
fn a_waiting_browser_sign_in_is_given_up_for_a_code() {
    let mut app = app_in_repo();
    app.account_ui.homes = Some(Homes::at("/cagents-fixture/accounts"));
    let key = uuid::Uuid::from_u128(513);
    let home = PathBuf::from("/cagents-fixture/accounts/codex").join(key.to_string());
    let _ = app.open_account_login(
        Provider::Codex,
        false,
        None,
        Ok((key, home.clone(), "/tools/codex".into(), None)),
    );
    assert!(app.signs_in_by_browser(&app.account_ui.logins[0]));
    // Off the strip and never hosted, its tab closes without the daemon.
    let _ = app.select_worktree("/elsewhere".into(), false);
    let task = app.update(Message::AccountUi(Action::UseCodeInstead(key)));
    assert!(task.units() > 0);
    assert!(app.sign_in_card(Provider::Codex, &home).is_none());
    assert!(!app.account_ui.browser_preparing);
    // The one that is being checked has nothing left to give up.
    app.account_ui.logins[0].phase = LoginPhase::Verifying;
    let again = app.update(Message::AccountUi(Action::UseCodeInstead(key)));
    assert_eq!(again.units(), 0);
}

/// A folder whose files name no agent leaves the reader to say whose it is;
/// another path starts over.
#[test]
fn a_folder_that_tells_nothing_asks_whose_it_is() {
    let mut app = context_inspector_test_app(false);
    let _ = app.update(Message::AccountUi(Action::LinkStart));
    let _ = app.update(Message::AccountUi(Action::LinkInput(
        "/fixture/home".into(),
    )));
    let _ = app.update(Message::AccountUi(Action::LinkCommit));
    assert!(app.account_ui.table.linking);
    let _ = app.update(Message::AccountUi(Action::LinkTold {
        path: "/fixture/home".into(),
        result: Ok(None),
    }));
    let link = app.account_ui.table.link.clone().unwrap();
    assert!(link.ask && link.provider.is_none() && !app.account_ui.table.linking);
    let _ = app.update(Message::AccountUi(Action::LinkInput(
        "/fixture/other".into(),
    )));
    assert!(!app.account_ui.table.link.as_ref().unwrap().ask);
    // An answer to a question no longer asked adds nothing.
    let _ = app.update(Message::AccountUi(Action::LinkAgent(Provider::Codex)));
    assert!(!app.account_ui.table.linking);

    let _ = app.update(Message::AccountUi(Action::LinkInput(
        "/fixture/home".into(),
    )));
    let _ = app.update(Message::AccountUi(Action::LinkCommit));
    let _ = app.update(Message::AccountUi(Action::LinkTold {
        path: "/fixture/home".into(),
        result: Ok(None),
    }));
    let task = app.update(Message::AccountUi(Action::LinkAgent(Provider::Codex)));
    assert!(task.units() > 0 && app.account_ui.table.linking);
}

#[test]
fn callback_spawn_failure_retains_pending_row_and_device_choice() {
    let mut app = context_inspector_test_app(false);
    let key = uuid::Uuid::from_u128(511);
    let home = PathBuf::from("/cagents-fixture/accounts/codex").join(key.to_string());
    let _ = app.open_account_login(
        Provider::Codex,
        false,
        None,
        Ok((key, home, "/tools/codex".into(), None)),
    );
    let card = app
        .sign_in_card(Provider::Codex, &app.account_ui.logins[0].home)
        .unwrap();
    assert!(app.codex_browser_busy());
    app.cards
        .insert(card, CardRuntime::Failed(account::login::PORT_BUSY.into()));
    let _ = app.check_logins();
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::CallbackBlocked);
    assert!(!app.codex_browser_busy());
    let _ = app.check_logins();
    assert_eq!(
        app.account_ui.logins.len(),
        1,
        "failure is not silently discarded as signed out"
    );
    let launch = login_launch(
        &app.account_ui.logins[0].account(),
        Path::new("/tools/codex"),
        "/fixture".into(),
        true,
    )
    .unwrap();
    assert_eq!(launch.arguments, ["login", "--device-auth"]);
}

#[test]
fn callback_bind_race_answer_retains_row_until_dismissed() {
    let mut app = context_inspector_test_app(false);
    let key = pending_login(&mut app, 512);
    app.account_ui.logins[0].phase = LoginPhase::Verifying;
    let _ = app.update(Message::AccountUi(Action::LoginCallbackBlocked(key)));
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::CallbackBlocked);
    let _ = app.update(Message::AccountUi(Action::LoginTick));
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::CallbackBlocked);
}

use super::*;
use crate::account::{UsageSource, WindowKind};
use crate::app::tests::context_inspector_test_app;

#[test]
fn usage_preview_toggle_adds_only_that_row_and_rejects_unknown_rows() {
    let mut app = context_inspector_test_app(false);
    let account = app
        .account_ui
        .accounts
        .iter_mut()
        .find(|state| state.account.provider == Provider::Claude)
        .unwrap();
    account.usage_for_test().present = true;
    let mut usage = UsageSnapshot::state(UsageStatus::Ok, "", NOW);
    usage.windows = vec![
        UsageWindow {
            key: "five_hour".into(),
            kind: account::WindowKind::Session,
            label: "5 hour".into(),
            used: 0.8,
            resets_at: None,
            span_secs: None,
            binding: false,
        },
        UsageWindow {
            key: "weekly".into(),
            kind: account::WindowKind::Weekly,
            label: "Weekly".into(),
            used: 0.2,
            resets_at: None,
            span_secs: None,
            binding: false,
        },
    ];
    account.usage_for_test().snapshot = Some(usage);
    let id = account.id.clone();
    for _ in 0..2 {
        let _ = app.update_account_ui(Action::PreviewRow {
            id: id.clone(),
            key: "window:weekly".into(),
            included: true,
        });
    }
    assert_eq!(app.settings.usage_preview_rows["claude"], ["window:weekly"]);
    let _ = app.update_account_ui(Action::PreviewRow {
        id: id.clone(),
        key: "window:missing".into(),
        included: true,
    });
    assert_eq!(app.settings.usage_preview_rows["claude"].len(), 1);
    let _ = app.update_account_ui(Action::PreviewRow {
        id,
        key: "window:weekly".into(),
        included: false,
    });
    assert!(app.settings.usage_preview_rows["claude"].is_empty());
    assert!(!app.settings.usage_preview_rows.contains_key("codex"));
}

/// With no saved entry for an agent, its status-bar preview defaults to the
/// main weekly window: ticking 5-hour keeps Weekly instead of dropping it, and
/// unticking Weekly saves an explicit empty list ("Only when low").
#[test]
fn first_preview_row_tick_starts_from_the_week_and_unticking_week_saves_only_when_low() {
    let mut app = context_inspector_test_app(false);
    app.account_ui.now_ms = NOW;
    let seed = |app: &mut Cagents, provider: Provider| -> AccountId {
        let account = app
            .account_ui
            .accounts
            .iter_mut()
            .find(|state| state.account.provider == provider)
            .unwrap();
        account.usage_for_test().present = true;
        let mut usage = UsageSnapshot::state(UsageStatus::Ok, "", NOW);
        usage.windows = vec![
            UsageWindow {
                key: "five_hour".into(),
                kind: account::WindowKind::Session,
                label: "5 hour".into(),
                used: 0.4,
                resets_at: None,
                span_secs: Some(5 * 3_600),
                binding: false,
            },
            UsageWindow {
                key: "weekly".into(),
                kind: account::WindowKind::Weekly,
                label: "Weekly".into(),
                used: 0.2,
                resets_at: None,
                span_secs: Some(7 * 86_400),
                binding: false,
            },
        ];
        account.usage_for_test().snapshot = Some(usage);
        account.id.clone()
    };
    let claude = seed(&mut app, Provider::Claude);
    let codex = seed(&mut app, Provider::Codex);
    assert!(!app.settings.usage_preview_rows.contains_key("claude"));
    assert!(!app.settings.usage_preview_rows.contains_key("codex"));

    // First tick on Claude (ticking 5-hour) starts from Weekly so the week
    // does not vanish.
    let _ = app.update_account_ui(Action::PreviewRow {
        id: claude,
        key: "window:five_hour".into(),
        included: true,
    });
    assert_eq!(
        app.settings.usage_preview_rows["claude"],
        ["window:weekly", "window:five_hour"]
    );

    // Unticking Weekly on Codex with no entry yet saves an empty list
    // ("Only when low").
    let _ = app.update_account_ui(Action::PreviewRow {
        id: codex,
        key: "window:weekly".into(),
        included: false,
    });
    assert_eq!(
        app.settings.usage_preview_rows.get("codex"),
        Some(&Vec::new())
    );
}

fn signed_out(app: &mut Cagents) -> AccountId {
    let state = &mut app.account_ui.accounts[0];
    state.usage_for_test().present = true;
    state.usage_for_test().snapshot = Some(UsageSnapshot::state(
        UsageStatus::NeedsLogin,
        "signed out",
        NOW,
    ));
    state.id.clone()
}

const NOW: Millis = 1_790_000_000_000;

fn escape() -> keyboard::Event {
    crate::app::tests::KeyPress::named(keyboard::key::Named::Escape)
        .code(keyboard::key::Code::Escape)
        .event()
}

/// An app with one worktree, `/repo`, on screen.
fn app_in_repo() -> Cagents {
    let mut app = context_inspector_test_app(false);
    *app.sidebar_model.projects = vec![SidebarProject::new(
        crate::model::ProjectId::new(),
        crate::repository::RepositoryId::new(),
        "repo".into(),
        "/repo".into(),
        vec![SidebarWorktree::new(
            crate::model::WorktreeId::new(),
            "/repo".into(),
            None,
            false,
            false,
            None,
            None,
            None,
        )],
        Vec::new(),
    )];
    app.known_worktree_roots = [PathBuf::from("/repo")].into_iter().collect();
    let _ = app.select_worktree("/repo".into(), false);
    app
}

/// Opens a Claude sign-in terminal and returns its card and terminal.
fn open_sign_in(app: &mut Cagents) -> (CardId, TerminalId) {
    let launch = login_launch(
        &Account::system(Provider::Claude),
        Path::new("/opt/bin/claude"),
        PathBuf::from("/home/reader"),
        false,
    )
    .expect("Claude has a login command");
    let (_, terminal) = app.open_login_terminal(launch, "Sign in".into());
    let card = app
        .durable
        .cards
        .iter()
        .find(|card| matches!(&card.kind, CardKind::Terminal(session) if session.id == terminal))
        .map(|card| card.id)
        .expect("the login opens a card");
    (card, terminal)
}

#[test]
fn a_sign_in_stays_in_the_strip_it_was_opened_from() {
    let mut app = app_in_repo();
    let (card, _) = open_sign_in(&mut app);
    assert!(app.workspace.order().any(|id| id == card));

    // Rebuilding the scope re-derives every card's worktree; the login's
    // home directory belongs to none, so only its filing keeps it here.
    let _ = app.select_worktree("/repo".into(), false);
    assert!(
        app.workspace.order().any(|id| id == card),
        "the sign-in left the strip it was started from"
    );
}

#[test]
fn a_sign_in_off_the_strip_is_settled_on_the_daemons_word() {
    let mut app = app_in_repo();
    let key = uuid::Uuid::from_u128(21);
    let home = PathBuf::from("/cagents-fixture/accounts/claude").join(key.to_string());
    let launch = login_launch(
        &Account::managed(Provider::Claude, key, home.clone()),
        Path::new("/opt/bin/claude"),
        PathBuf::from("/home/reader"),
        false,
    )
    .expect("Claude has a login command");
    let (_, terminal) = app.open_login_terminal(launch, "Sign in".into());
    let card = app
        .durable
        .cards
        .iter()
        .find(|card| matches!(&card.kind, CardKind::Terminal(session) if session.id == terminal))
        .map(|card| card.id)
        .expect("the login opens a card");
    app.account_ui.logins.push(Login {
        provider: Provider::Claude,
        key,
        home,
        phase: LoginPhase::Waiting,
        attempts: 0,
        asked_of: None,
        next_check: 0,
        started_at: now_ms(),
        recovered: false,
        after_busy: false,
        duplicate_of: None,
        refusal_noticed: false,
        discard_failures: 0,
        discard_cancelled_code: false,
    });
    let phase = |app: &Cagents| app.account_ui.logins.first().map(|login| login.phase);

    // Until the daemon has taken the terminal on it has nothing to say,
    // and a card that has not started has not ended either.
    let _ = app.update(Message::AccountUi(Action::LoginTick));
    assert_eq!(phase(&app), Some(LoginPhase::Waiting));
    assert!(!app.account_ui.asking_host);

    if let Some(CardState {
        kind: CardKind::Terminal(session),
        ..
    }) = app.card_state_mut(card)
    {
        session.continuity = TerminalContinuity::DetachedSameBoot {
            host_session_id: crate::model::HostSessionId::new("host"),
            boot_id: crate::model::BootId::new("boot"),
            host_incarnation: crate::model::HostIncarnation::new("incarnation"),
        };
    }
    let _ = app.select_worktree("/elsewhere".into(), false);
    assert!(!app.workspace.order().any(|id| id == card));

    // The hidden card goes on showing a running terminal whatever
    // happens to it, so the daemon is asked instead.
    let _ = app.update(Message::AccountUi(Action::LoginTick));
    assert!(app.account_ui.asking_host);
    assert_eq!(phase(&app), Some(LoginPhase::Waiting));
    // An answer about a terminal the sign-in no longer runs is not one
    // about this sign-in.
    let _ = app.update(Message::AccountUi(Action::LoginsEnded(Ok(vec![(
        key,
        TerminalId::new(),
    )]))));
    assert!(!app.account_ui.asking_host);
    assert_eq!(phase(&app), Some(LoginPhase::Waiting));
    let _ = app.update(Message::AccountUi(Action::LoginsEnded(Ok(vec![(
        key, terminal,
    )]))));
    assert_eq!(phase(&app), Some(LoginPhase::Verifying));

    // Settling closes the terminal through the daemon, which no strip
    // on screen can do, and only a close the daemon confirmed retires
    // the card.
    // Nothing signed in, so its pending entry is being abandoned.
    app.account_ui.logins[0].phase = LoginPhase::Discarding;
    let _ = app.update(Message::AccountUi(Action::LoginSettled {
        key,
        result: Ok(Box::new(Settled::Abandoned(None))),
    }));
    assert!(app.account_ui.logins.is_empty());
    assert!(
        app.card_state(card)
            .is_some_and(|state| state.existence.is_open())
    );
    let CardKind::Terminal(source) = app.card_state(card).unwrap().kind.clone() else {
        panic!("the original sign-in terminal remains")
    };
    let _ = app.update(Message::AccountUi(Action::OffstripClosed {
        card,
        requested: false,
        source: Box::new(source.clone()),
        result: Err("unreachable".into()),
    }));
    assert!(
        app.card_state(card)
            .is_some_and(|state| state.existence.is_open())
    );
    let _ = app.update(Message::AccountUi(Action::OffstripClosed {
        card,
        requested: false,
        source: Box::new(source),
        result: Ok(()),
    }));
    assert!(
        app.card_state(card)
            .is_none_or(|state| !state.existence.is_open()),
        "the settled sign-in's card was left open"
    );
    assert!(!app.durable.card_scopes.contains_key(&card));
}

// No terminal or close task is polled: these are accepted-message identity
// controls using the real navigation, exit reducer and public Retry path.
fn offstrip_close_fixture() -> (Cagents, CardId, TerminalSession) {
    let mut app = app_in_repo();
    let key = uuid::Uuid::from_u128(923);
    let home = PathBuf::from("/cagents-fixture/accounts/claude").join(key.to_string());
    let launch = login_launch(
        &Account::managed(Provider::Claude, key, home.clone()),
        Path::new("/opt/bin/claude"),
        PathBuf::from("/home/reader"),
        false,
    )
    .unwrap();
    let (_, terminal) = app.open_login_terminal(launch, "Sign in".into());
    let card = app
        .durable
        .cards
        .iter()
        .find_map(|state| {
            matches!(&state.kind, CardKind::Terminal(session) if session.id == terminal)
                .then_some(state.id)
        })
        .unwrap();
    let CardKind::Terminal(source) = &mut app.card_state_mut(card).unwrap().kind else {
        panic!("sign-in terminal")
    };
    source.continuity = TerminalContinuity::DetachedSameBoot {
        host_session_id: crate::model::HostSessionId::new("original-host"),
        boot_id: crate::model::BootId::new("original-boot"),
        host_incarnation: crate::model::HostIncarnation::new("original-incarnation"),
    };
    let source = source.clone();
    app.account_ui.logins.push(Login {
        provider: Provider::Claude,
        key,
        home,
        phase: LoginPhase::Waiting,
        attempts: 0,
        asked_of: None,
        next_check: 0,
        started_at: now_ms(),
        recovered: false,
        after_busy: false,
        duplicate_of: None,
        refusal_noticed: false,
        discard_failures: 0,
        discard_cancelled_code: false,
    });
    drop(app.select_worktree("/elsewhere".into(), false));
    assert!(!app.workspace.order().any(|id| id == card));
    drop(app.close_offstrip_sign_in(card, false));
    (app, card, source)
}

#[test]
fn an_old_offstrip_close_cannot_retire_or_report_against_a_retried_sign_in() {
    let (mut app, card, source) = offstrip_close_fixture();
    drop(app.select_worktree("/repo".into(), false));
    assert!(app.workspace.order().any(|id| id == card));
    app.retire_ended_terminal(card, 7, None, true);
    assert!(matches!(&app.card_state(card).unwrap().kind,
        CardKind::Terminal(current) if current.id == source.id
            && matches!(current.continuity, TerminalContinuity::RelaunchAvailable { last_exit: Some(_), .. })));
    drop(app.update(Message::RetryCard(card)));
    let CardKind::Terminal(replacement) = &mut app.card_state_mut(card).unwrap().kind else {
        panic!("Retry retains the terminal card")
    };
    assert_ne!(
        replacement.id, source.id,
        "actual Retry creates a new terminal identity"
    );
    assert_eq!(replacement.predecessor, Some(source.id));
    assert_eq!(replacement.launch, source.launch);
    replacement.continuity = TerminalContinuity::DetachedSameBoot {
        host_session_id: crate::model::HostSessionId::new("replacement-host"),
        boot_id: crate::model::BootId::new("original-boot"),
        host_incarnation: crate::model::HostIncarnation::new("original-incarnation"),
    };
    drop(app.select_worktree("/elsewhere".into(), false));
    assert!(!app.workspace.order().any(|id| id == card));
    let replacement = app.card_state(card).unwrap().clone();
    let scopes = app.durable.card_scopes.clone();
    let lifecycle = app
        .lifecycle
        .state(card)
        .map(|(exposure, residency)| (*exposure, residency.clone()));
    assert!(matches!(app.cards.get(&card), Some(CardRuntime::Loading)));
    app.status = Some(TransientNotice::warning(
        Raised::Background,
        "replacement is current",
    ));
    for result in [Ok(()), Err("old close failed".into())] {
        let task = app.update(Message::AccountUi(Action::OffstripClosed {
            card,
            requested: false,
            source: Box::new(source.clone()),
            result,
        }));
        assert_eq!(
            task.units(),
            0,
            "no retirement, login check or follow-up task"
        );
        drop(task);
        assert_eq!(app.card_state(card), Some(&replacement));
        assert_eq!(app.durable.card_scopes, scopes);
        assert_eq!(
            app.lifecycle
                .state(card)
                .map(|(exposure, residency)| (*exposure, residency.clone())),
            lifecycle
        );
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Loading)));
        assert_eq!(app.account_ui.logins.len(), 1);
        assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Waiting);
        assert!(!app.account_ui.asking_host);
        // Updates hand the pending notice to the notices list; the stale
        // reply adds nothing after it.
        assert_eq!(
            app.notices
                .recent()
                .next()
                .map(|entry| entry.notice.message.as_str()),
            Some("replacement is current")
        );
        assert!(
            !app.notices
                .recent()
                .any(|entry| entry.notice.message.contains("old close failed"))
        );
    }
}

#[test]
fn offstrip_close_requires_original_source_but_allows_its_legitimate_exit() {
    for changed in ["proof", "launch", "kind", "closed"] {
        let (mut app, card, source) = offstrip_close_fixture();
        let state = app.card_state_mut(card).unwrap();
        match changed {
            "proof" => {
                let CardKind::Terminal(current) = &mut state.kind else {
                    unreachable!()
                };
                current.continuity = TerminalContinuity::Live {
                    host_session_id: crate::model::HostSessionId::new("different-host"),
                    boot_id: crate::model::BootId::new("original-boot"),
                    host_incarnation: crate::model::HostIncarnation::new("original-incarnation"),
                };
            }
            "launch" => {
                let CardKind::Terminal(current) = &mut state.kind else {
                    unreachable!()
                };
                current.launch.arguments.push("changed-command".into());
            }
            "kind" => {
                state.kind = CardKind::Settings;
                // Open settings read the projects' trust once.
                drop(app.refresh_project_trust_answers());
            }
            "closed" => {
                state.existence = Existence::Closed {
                    tombstone: crate::model::Tombstone {
                        operation_id: None,
                        closed_at_unix_ms: 1,
                        reason: None,
                    },
                }
            }
            _ => unreachable!(),
        }
        let current = app.card_state(card).unwrap().clone();
        app.status = Some(TransientNotice::warning(
            Raised::Background,
            "current state",
        ));
        for result in [Ok(()), Err("stale failure".into())] {
            let task = app.update(Message::AccountUi(Action::OffstripClosed {
                card,
                requested: false,
                source: Box::new(source.clone()),
                result,
            }));
            assert_eq!(task.units(), 0, "{changed}");
            drop(task);
            assert_eq!(app.card_state(card), Some(&current), "{changed}");
            assert!(!app.account_ui.asking_host, "{changed}");
            assert_eq!(
                app.notices
                    .recent()
                    .next()
                    .map(|entry| entry.notice.message.as_str()),
                Some("current state"),
                "{changed}"
            );
            assert!(
                !app.notices
                    .recent()
                    .any(|entry| entry.notice.message.contains("stale failure")),
                "{changed}"
            );
        }
    }
    // A still-original failure remains actionable, without checking logins.
    let (mut app, card, source) = offstrip_close_fixture();
    let task = app.update(Message::AccountUi(Action::OffstripClosed {
        card,
        requested: false,
        source: Box::new(source),
        result: Err("original unavailable".into()),
    }));
    assert_eq!(task.units(), 0);
    drop(task);
    assert!(app.card_state(card).unwrap().existence.is_open());
    assert!(!app.account_ui.asking_host);
    assert!(
        app.notices
            .recent()
            .any(|entry| entry.notice.details.as_deref() == Some("original unavailable"))
    );
    // An original close acknowledged after returning to its strip must
    // retain the visible card; normal strip close still owns its surface.
    let (mut app, card, source) = offstrip_close_fixture();
    drop(app.select_worktree("/repo".into(), false));
    assert!(app.workspace.order().any(|id| id == card));
    let task = app.update(Message::AccountUi(Action::OffstripClosed {
        card,
        requested: false,
        source: Box::new(source),
        result: Ok(()),
    }));
    drop(task);
    assert!(app.card_state(card).unwrap().existence.is_open());
    assert!(app.workspace.order().any(|id| id == card));
    assert!(app.durable.card_scopes.contains_key(&card));
    for ended in ["exited", "relaunch"] {
        let (mut app, card, source) = offstrip_close_fixture();
        let last_exit = crate::model::TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 42,
        };
        let CardKind::Terminal(current) = &mut app.card_state_mut(card).unwrap().kind else {
            unreachable!()
        };
        current.continuity = if ended == "exited" {
            TerminalContinuity::Exited { last_exit }
        } else {
            TerminalContinuity::RelaunchAvailable {
                recipe: current.launch.clone(),
                last_exit: Some(last_exit),
            }
        };
        assert_eq!(current.id, source.id);
        assert_eq!(current.launch, source.launch);
        let task = app.update(Message::AccountUi(Action::OffstripClosed {
            card,
            requested: false,
            source: Box::new(source),
            result: Ok(()),
        }));
        drop(task);
        assert!(
            app.card_state(card)
                .is_none_or(|state| !state.existence.is_open()),
            "{ended}"
        );
        assert!(!app.durable.card_scopes.contains_key(&card), "{ended}");
        assert!(!app.cards.contains_key(&card), "{ended}");
        assert_eq!(
            app.account_ui.logins[0].phase,
            LoginPhase::Verifying,
            "original exit can settle sign-in"
        );
    }
}

#[test]
fn cancelling_a_sign_in_off_the_strip_that_never_started_retires_it() {
    let mut app = app_in_repo();
    let key = uuid::Uuid::from_u128(22);
    let home = PathBuf::from("/cagents-fixture/accounts/claude").join(key.to_string());
    let launch = login_launch(
        &Account::managed(Provider::Claude, key, home.clone()),
        Path::new("/opt/bin/claude"),
        PathBuf::from("/home/reader"),
        false,
    )
    .expect("Claude has a login command");
    let (_, terminal) = app.open_login_terminal(launch, "Sign in".into());
    let card = app
        .durable
        .cards
        .iter()
        .find(|card| matches!(&card.kind, CardKind::Terminal(session) if session.id == terminal))
        .map(|card| card.id)
        .expect("the login opens a card");
    app.account_ui.logins.push(Login {
        provider: Provider::Claude,
        key,
        home,
        phase: LoginPhase::Waiting,
        attempts: 0,
        asked_of: None,
        next_check: 0,
        started_at: now_ms(),
        recovered: false,
        after_busy: false,
        duplicate_of: None,
        refusal_noticed: false,
        discard_failures: 0,
        discard_cancelled_code: false,
    });
    let _ = app.select_worktree("/elsewhere".into(), false);
    assert!(!app.workspace.order().any(|id| id == card));

    // No daemon ever hosted it, so nothing needs stopping: the card is
    // retired at once and the sign-in, left without one, is settled.
    let _ = app.update(Message::AccountUi(Action::CancelLogin(key)));
    assert!(
        app.card_state(card)
            .is_none_or(|state| !state.existence.is_open())
    );
    assert_eq!(
        app.account_ui.logins.first().map(|login| login.phase),
        Some(LoginPhase::Verifying)
    );
}

#[test]
fn a_conversation_open_on_a_turned_off_provider_keeps_its_limit_handling() {
    let mut app = context_inspector_test_app(false);
    app.refresh_ui.focused = true;
    let other = app.account_ui.add_managed_fixture(Provider::Claude, 1938);
    let current = Account::system(Provider::Claude);
    let now = now_ms();
    app.account_ui
        .account_mut(&current.id())
        .unwrap()
        .usage_for_test()
        .snapshot = Some(UsageSnapshot::state(UsageStatus::Limited, "", now));
    let key = app
        .account_ui
        .account(&other)
        .unwrap()
        .account
        .registry_key()
        .unwrap();
    let identity = app.account_ui.registry.find(key).unwrap().identity();
    let usage = account::claude::parse_usage(
        &serde_json::json!({
            "rate_limits": {"limits": [{"kind": "session", "percent": 20.0}]},
        }),
        now,
    );
    let state = app.account_ui.account_mut(&other).unwrap();
    state.usage_for_test().present = true;
    state.usage_for_test().identity = Some(identity);
    state.schedule_for_test().succeed(usage.observed_at);
    state.usage_for_test().snapshot = Some(usage);
    assert_eq!(app.automatic_account(&current).unwrap().id(), other);

    for provider in [Provider::Claude, Provider::Codex] {
        let _ = app.update(Message::SettingsChanged {
            field: SettingsField::UseProvider(provider),
            value: "false".into(),
        });
    }
    // Turned off, Claude is offered nowhere, but an automatic conversation
    // still open on it still switches to the account with usage left.
    assert!(!app.account_ui.offers(Provider::Claude));
    assert_eq!(app.automatic_account(&current).unwrap().id(), other);

    // When one reaches its limit, its account is still checked.
    let codex = Account::system(Provider::Codex).id();
    let recipe = recipe_on(&app, &codex);
    assert!(app.probe_account(&codex, Trigger::Focus, now).is_none());
    drop(app.account_limit_reported(Provider::Codex, &recipe));
    assert!(app.account_ui.pending_probe_for_test(&codex).is_some());

    // And while one is open, the provider's other accounts are kept
    // current, so Automatic still has figures to switch by.
    assert!(app.probe_account(&other, Trigger::Manual, now).is_none());
    let session = crate::chat::fresh_session(
        Provider::Claude,
        crate::model::TerminalId::new(),
        "/w".into(),
        &current,
    )
    .unwrap();
    drop(app.insert_chat_card(session, None, None));
    assert!(app.chat_open_on(Provider::Claude));
    assert!(app.probe_account(&other, Trigger::Manual, now).is_some());
}

#[test]
fn a_turned_off_provider_is_neither_listed_offered_nor_checked_until_turned_on() {
    let mut app = context_inspector_test_app(false);
    let muse = Account::system(Provider::Muse).id();
    let state = app.account_ui.account_mut(&muse).unwrap();
    state.usage_for_test().present = true;
    state.usage_for_test().snapshot = Some(UsageSnapshot::state(UsageStatus::Ok, "", NOW));
    assert!(app.account_ui.offers(Provider::Muse));
    let listed = |app: &Cagents| app.popup_accounts().any(|account| account.id == muse);
    assert!(listed(&app));
    assert!(table::providers_for_test(&app.account_ui).contains(&Provider::Muse));

    let _ = app.update(Message::SettingsChanged {
        field: SettingsField::UseProvider(Provider::Muse),
        value: "false".into(),
    });
    assert!(!app.settings.uses_provider(Provider::Muse));
    assert!(!app.account_ui.offers(Provider::Muse));
    assert!(!listed(&app));
    assert!(!table::providers_for_test(&app.account_ui).contains(&Provider::Muse));
    assert_eq!(
        app.account_ui.turned_off().collect::<Vec<_>>(),
        [Provider::Muse]
    );
    assert!(
        app.probe_account(&muse, Trigger::Manual, NOW).is_none(),
        "not even a manual check runs"
    );
    // What it last reported is kept for when it is turned back on.
    assert!(
        app.account_ui
            .account(&muse)
            .unwrap()
            .usage()
            .snapshot
            .is_some()
    );
    // Other providers are untouched.
    assert!(app.account_ui.of(Provider::Claude).count() > 0);

    let _ = app.update(Message::SettingsChanged {
        field: SettingsField::UseProvider(Provider::Muse),
        value: "true".into(),
    });
    assert!(app.settings.uses_provider(Provider::Muse));
    assert!(app.settings.providers.is_empty());
    assert!(app.account_ui.offers(Provider::Muse));
    assert!(table::providers_for_test(&app.account_ui).contains(&Provider::Muse));
    assert_eq!(app.account_ui.turned_off().count(), 0);
}

#[test]
fn device_connections_remain_available_without_provider_accounts() {
    let mut app = context_inspector_test_app(false);
    app.account_ui.accounts.clear();
    assert!(app.status_bar().is_some());
    drop(app.update_device(super::super::device_ui::Action::Menu(true)));
    assert!(app.device_menu_open());
    // Settings change once a press beyond the chooser has closed it; the
    // phone's popover, open by itself, leaves them the reader's.
    drop(app.update(Message::ChromeUi(super::super::chrome_ui::Action::Close)));
    assert!(app.open_chrome_popup_by_itself(super::super::chrome_ui::Popup::Phone));
    drop(app.update(Message::SettingsChanged {
        field: SettingsField::ShowStatusBar,
        value: "false".into(),
    }));
    assert!(app.status_bar().is_none());
    assert_eq!(
        app.chrome_ui.open_popup(),
        None,
        "hiding the bar closes its popover"
    );
    drop(app.update_device(super::super::device_ui::Action::Menu(true)));
    assert!(!app.device_menu_open());
}

#[test]
fn the_status_bar_follows_its_setting_and_hiding_it_closes_the_popover() {
    let mut app = context_inspector_test_app(false);
    let id = signed_out(&mut app);
    assert!(app.status_bar().is_some());
    let _ = app.update(Message::AccountUi(Action::Popover(Some(id.clone()))));
    assert_eq!(app.account_ui.popover.as_ref(), Some(&id));
    // The press on the setting, beyond the popover, closes it first.
    let _ = app.update(Message::ChromeUi(super::super::chrome_ui::Action::Close));
    let _ = app.update(Message::SettingsChanged {
        field: SettingsField::ShowStatusBar,
        value: "false".into(),
    });
    assert!(!app.settings.show_status_bar);
    assert!(app.status_bar().is_none());
    let _ = app.update(Message::AccountUi(Action::Popover(Some(id))));
    assert_eq!(app.account_ui.popover, None, "no hidden bar opens one");
    assert_eq!(app.chrome_ui.open_popup(), None);
}

#[test]
fn the_bar_toggles_its_popover_and_escape_closes_it_first() {
    let mut app = context_inspector_test_app(false);
    let id = signed_out(&mut app);
    let _ = app.update(Message::AccountUi(Action::Popover(Some(id.clone()))));
    assert_eq!(app.account_ui.popover.as_ref(), Some(&id));
    let _ = app.update(Message::AccountUi(Action::Popover(Some(id.clone()))));
    assert_eq!(app.account_ui.popover, None);
    let _ = app.update(Message::AccountUi(Action::Popover(Some(id))));
    // Captured by a focused terminal or not, Escape reaches the popover.
    let _ = app.update(Message::KeyEvent {
        event: escape(),
        captured: true,
    });
    assert_eq!(app.account_ui.popover, None);
    assert!(app.account_key_event(&escape()).is_none());
}

/// Pressed again, the bar's control closes its popover and keeps the
/// keyboard (#9081).
#[test]
fn closing_the_accounts_popover_by_its_control_keeps_the_keyboard_there() {
    use crate::app::tests::Keyboard;
    use cosmic::iced::keyboard::key::Named;
    let mut app = context_inspector_test_app(false);
    app.settings.show_status_bar = true;
    let id = signed_out(&mut app);
    // Opening it asks the provider for its usage: nothing here does.
    drop(app.update(Message::AccountUi(Action::Popover(Some(id)))));
    let mut keyboard = Keyboard::new(&mut app);
    let control = widget::Id::new(BAR_CONTROL_ID);
    assert!(keyboard.app.accounts_popup_is_open());
    keyboard.focus(&control);
    keyboard.press(Named::Enter);
    assert!(!keyboard.app.accounts_popup_is_open());
    assert_eq!(keyboard.focused(), Some(control));
}

#[test]
fn adding_a_provider_from_chat_opens_the_accounts_add_menu() {
    let mut app = context_inspector_test_app(false);
    drop(app.workspace.resize_viewport(1600.0));
    let _ = app.update(Message::AccountUi(Action::OpenAddMenu));
    assert!(app.accounts_pane_on_screen());
    assert!(app.account_ui.table.add_menu);
    let _ = app.update(Message::AccountUi(Action::AddMenu(false)));
    assert!(!app.account_ui.table.add_menu);
}

/// The accounts popup is a chrome popup: the one popup open at a time,
/// which a press beyond it or another popup closes, and which closes
/// once no account is left to show.
#[test]
fn the_accounts_popup_is_the_one_chrome_popup() {
    use super::super::chrome_ui::{self, Popup};
    let mut app = context_inspector_test_app(false);
    app.settings.show_status_bar = true;
    let id = signed_out(&mut app);
    let open = |app: &mut Cagents| {
        let _ = app.update(Message::AccountUi(Action::Popover(Some(id.clone()))));
        assert_eq!(
            app.chrome_ui.open_popup(),
            Some(Popup::Accounts(PopupScope::All))
        );
        assert!(app.chrome_ui.is_open(), "it holds the keyboard");
    };
    open(&mut app);
    // Its own actions go on while it holds the keyboard; the Accounts
    // pane's wait, as they do for any chrome popup.
    let _ = app.update(Message::AccountUi(Action::AddMenu(true)));
    assert!(!app.account_ui.table.add_menu, "the pane's menu waits");
    let _ = app.update(Message::AccountUi(Action::Refresh(id.clone())));
    assert_eq!(
        app.chrome_ui.open_popup(),
        Some(Popup::Accounts(PopupScope::All))
    );
    let _ = app.update(Message::ChromeUi(chrome_ui::Action::Close));
    assert_eq!(app.account_ui.popover, None, "a press beyond it closed it");
    open(&mut app);
    let _ = app.update(Message::Device(super::super::device_ui::Action::Menu(true)));
    assert_eq!(app.chrome_ui.open_popup(), Some(Popup::Device));
    assert_eq!(app.account_ui.popover, None, "the chooser took its place");
    // A press on the bar, beyond the chooser, closes it first.
    let _ = app.update(Message::ChromeUi(chrome_ui::Action::Close));
    open(&mut app);
    assert_eq!(
        app.chrome_ui.open_popup(),
        Some(Popup::Accounts(PopupScope::All))
    );
    app.account_ui.accounts.clear();
    let _ = app.update(Message::AccountUi(Action::SaveLive));
    assert_eq!(app.chrome_ui.open_popup(), None, "its accounts went");
}

/// Looking at an account changes nothing: only the button in its details
/// makes new chats start on it. Going back lists them all again.
#[test]
fn the_popover_opens_an_account_and_only_its_button_makes_it_the_default() {
    let mut app = context_inspector_test_app(false);
    let system = signed_out(&mut app);
    let managed = app.account_ui.add_managed_fixture(Provider::Claude, 3);
    assert_eq!(app.default_account(Provider::Claude).id(), system);
    let _ = app.update(Message::AccountUi(Action::AccountList(PopupScope::All)));
    assert!(app.accounts_popup_is_open());
    assert_eq!(app.account_ui.popover, None, "it opens on the list");
    let _ = app.update(Message::AccountUi(Action::Popover(Some(managed.clone()))));
    assert_eq!(app.account_ui.popover.as_ref(), Some(&managed));
    assert_eq!(app.default_account(Provider::Claude).id(), system);
    let _ = app.update(Message::AccountUi(Action::SetDefault(managed.clone())));
    assert_eq!(app.default_account(Provider::Claude).id(), managed);
    assert_eq!(app.account_ui.popover.as_ref(), Some(&managed));
    let _ = app.update(Message::AccountUi(Action::AccountList(PopupScope::All)));
    assert!(app.accounts_popup_is_open());
    assert_eq!(app.account_ui.popover, None);
    // An account that goes while it is open leaves the list in its place.
    let _ = app.update(Message::AccountUi(Action::Popover(Some(managed.clone()))));
    app.account_ui
        .accounts
        .retain(|account| account.id != managed);
    let _ = app.update(Message::AccountUi(Action::SaveLive));
    assert_eq!(app.account_ui.popover, None);
    assert!(app.accounts_popup_is_open());
}

#[test]
fn the_pop_out_opens_one_accounts_pane_and_closes_the_popover() {
    let mut app = context_inspector_test_app(false);
    let id = signed_out(&mut app);
    let _ = app.update(Message::AccountUi(Action::Popover(Some(id))));
    let _ = app.update(Message::AccountUi(Action::OpenPane));
    let pane = app
        .utility_card(&CardKind::Accounts)
        .expect("the pop-out opens the Accounts pane");
    assert_eq!(app.account_ui.popover, None);
    assert!(matches!(app.cards.get(&pane), Some(CardRuntime::Accounts)));
    let _ = app.update(Message::AccountUi(Action::OpenPane));
    assert_eq!(app.utility_card(&CardKind::Accounts), Some(pane));
    assert_eq!(
        app.durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open() && card.kind == CardKind::Accounts)
            .count(),
        1
    );
    // The pane renders at any width without panicking.
    let _ = app.accounts_pane();
}

/// Links a Codex home per login, each registered as signed in to it.
fn linked_logins(
    app: &mut Cagents,
    directory: &Path,
    logins: &[&str],
) -> Vec<(uuid::Uuid, AccountId)> {
    let mut registry = app.account_ui.registry.clone();
    let accounts = logins
        .iter()
        .enumerate()
        .map(|(index, email)| {
            let home = directory.join(format!("home-{index}"));
            std::fs::create_dir(&home).unwrap();
            let key = uuid::Uuid::new_v4();
            registry
                .link(Provider::Codex, key, home.clone(), None, None, 1)
                .unwrap();
            registry.observe_identity(
                key,
                &Identity {
                    email: Some((*email).into()),
                    ..Identity::default()
                },
            );
            (key, Account::linked(Provider::Codex, key, home).id())
        })
        .collect();
    app.account_ui.set_registry(registry);
    accounts
}

fn signed_in_as(app: &mut Cagents, id: &AccountId, email: &str) -> Message {
    let ticket = app.account_ui.begin_probe_for_test(id, Trigger::Focus, NOW);
    let refreshed = ticket.refresh_profile();
    Message::AccountUi(Action::ProbeFinished(ticket.answered(
        Outcome::Answered {
            catalog: None,
            identity: Some(Identity {
                email: Some(email.into()),
                ..Identity::default()
            }),
            snapshot: Box::new(UsageSnapshot::state(UsageStatus::Ok, "", NOW)),
        },
        refreshed,
    )))
}

fn accept_reported_login(app: &mut Cagents, id: &AccountId) {
    let action = app
        .account_ui
        .reported_login_action(app.account_ui.account(id).unwrap())
        .unwrap();
    let _ = app.update(Message::AccountUi(action));
}

#[test]
fn stale_account_home_replies_cannot_update_or_open_a_replacement() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let (_, id) = linked_logins(&mut app, directory.path(), &["work@example.com"])
        .pop()
        .unwrap();
    let original = app.account_ui.account(&id).unwrap().account.clone();
    let stale_probe = signed_in_as(&mut app, &id, "wrong@example.com");
    let old_owner = app.account_ui.account(&id).unwrap().owner;
    app.account_ui.preparing_logins.insert(old_owner);
    app.account_ui.preparing_browser_login = Some(old_owner);
    let key = original.registry_key().unwrap();
    let home_a = original.resolved_home().unwrap().to_path_buf();
    let home_b = directory.path().join("replacement");
    std::fs::create_dir(&home_b).unwrap();
    for home in [home_b, home_a] {
        let mut registry = app.account_ui.registry.clone();
        registry.unregister(key);
        registry
            .link(Provider::Codex, key, home, None, None, 2)
            .unwrap();
        app.account_ui.set_registry(registry);
    }
    // Even A→B→A is a different owner; path equality alone would accept the old reply.
    let owner = app.account_ui.account(&id).unwrap().owner;
    assert_ne!(owner, old_owner);
    app.account_ui.preparing_logins.insert(owner);
    let now = app.account_ui.now_ms;
    let cards = app.durable.cards.len();
    app.status = None;
    app.notices.clear();
    let _ = app.update(stale_probe);
    assert_eq!(app.account_ui.now_ms, now);
    assert!(
        app.account_ui
            .account(&id)
            .unwrap()
            .usage()
            .identity
            .is_none()
    );
    let _ = app.update(Message::AccountUi(Action::LoginReady {
        owner: old_owner,
        id: id.clone(),
        provider: Provider::Codex,
        device: false,
        program: Err("stale failure".into()),
    }));
    assert_eq!(crate::app::tests::last_notice(&app), None);
    assert_eq!(app.durable.cards.len(), cards);
    assert!(app.account_sign_in_running(&original));
    assert!(app.account_ui.preparing_logins.contains(&owner));
    assert!(!app.account_ui.preparing_logins.contains(&old_owner));
    assert!(app.account_ui.preparing_browser_login.is_none());
    let _ = app.update(Message::AccountUi(Action::RemoteLogin(
        id.clone(),
        old_owner,
        Err("stale remote failure".into()),
    )));
    assert_eq!(crate::app::tests::last_notice(&app), None);
    assert_eq!(app.durable.cards.len(), cards);
}

#[test]
fn a_pre_login_probe_cannot_confirm_a_later_sign_in_intent() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let (key, id) = linked_logins(&mut app, directory.path(), &["work@example.com"])
        .pop()
        .unwrap();
    let reply = signed_in_as(&mut app, &id, "work@example.com");
    let _ = app.update(reply);
    let old_owner = app.account_ui.probe_owner(&id).unwrap();
    let old_reply = signed_in_as(&mut app, &id, "other@example.com");
    app.account_ui
        .account_mut(&id)
        .unwrap()
        .schedule_for_test()
        .start(Trigger::Focus, now_ms());
    let _ = app.open_login(&id, Provider::Codex, true, Ok("/tools/codex".into()));
    let state = app.account_ui.account(&id).unwrap();
    assert_ne!(state.owner, old_owner);
    assert!(!state.schedule().in_flight(now_ms()));
    assert!(state.schedule().awaiting_login(now_ms()));
    let _ = app.update(old_reply);
    let state = app.account_ui.account(&id).unwrap();
    assert_eq!(
        state.usage().identity.as_ref().unwrap().email.as_deref(),
        Some("work@example.com")
    );
    assert!(state.schedule().awaiting_login(now_ms()));
    assert_eq!(
        app.account_ui.registry.find(key).unwrap().email.as_deref(),
        Some("work@example.com")
    );
    let reply = signed_in_as(&mut app, &id, "other@example.com");
    let _ = app.update(reply);
    assert_eq!(
        app.account_ui.registry.find(key).unwrap().email.as_deref(),
        Some("work@example.com")
    );
    accept_reported_login(&mut app, &id);
    assert_eq!(
        app.account_ui.registry.find(key).unwrap().email.as_deref(),
        Some("other@example.com")
    );
}

#[test]
fn sign_in_preparation_blocks_duplicates_and_releases_only_its_reservation() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let (_, id) = linked_logins(&mut app, directory.path(), &["work@example.com"])
        .pop()
        .unwrap();
    let account = app.account_ui.account(&id).unwrap().account.clone();
    let owner = app.account_ui.probe_owner(&id).unwrap();
    let _ = app.sign_in(id.clone(), true);
    assert!(app.account_sign_in_running(&account));
    assert!(app.account_ui.preparing_logins.contains(&owner));
    let cards = app.durable.cards.len();
    let _ = app.sign_in(id.clone(), true);
    assert_eq!(app.durable.cards.len(), cards);
    assert_eq!(app.account_ui.preparing_logins.len(), 1);
    // Another Add-account callback reservation is unrelated to this ready reply.
    app.account_ui.browser_preparing = true;
    let _ = app.update(Message::AccountUi(Action::LoginReady {
        owner,
        id,
        provider: Provider::Codex,
        device: true,
        program: Err("CLI unavailable".into()),
    }));
    assert!(!app.account_sign_in_running(&account));
    assert!(app.account_ui.browser_preparing);
}

/// Opens `id`'s sign-in terminal through the update that receives its
/// prepared CLI, returning the terminal's card.
fn sign_in_through_update(app: &mut Cagents, id: &AccountId) -> CardId {
    let owner = app.account_ui.probe_owner(id).unwrap();
    let _ = app.sign_in(id.clone(), true);
    let cards: BTreeSet<CardId> = app.durable.cards.iter().map(|card| card.id).collect();
    let _ = app.update(Message::AccountUi(Action::LoginReady {
        owner,
        id: id.clone(),
        provider: Provider::Codex,
        device: true,
        program: Ok(("/tools/codex".into(), None)),
    }));
    let card = app
        .durable
        .cards
        .iter()
        .find(|card| !cards.contains(&card.id))
        .expect("the sign-in opened a terminal")
        .id;
    assert!(!app.account_ui.preparing_logins.contains(&owner));
    card
}

/// Ends an update whose handler returns before owing a projection, so
/// only what every update runs at its end can bring the index up.
fn end_bare_update(app: &mut Cagents) {
    assert!(app.dialogs.transient_work_close.is_none());
    let _ = app.update(Message::ReturnToDeviceBeforeClose);
}

/// Asks after `account`'s sign-in before the update that changed what it
/// reads has ended, which passes over the cards rather than trust the
/// index.
fn running_mid_update(app: &Cagents, account: &Account) -> bool {
    let scans = sign_in_scans();
    let running = app.account_sign_in_running(account);
    assert_eq!(sign_in_scans(), scans + 1, "the stale index was not read");
    running
}

/// A frame asks after an account's sign-in on every draw. Once the update
/// that opened it ends, the answer is looked up: no pass over the cards
/// and no account's home resolved, for the account signing in or another.
#[test]
fn a_frame_looks_up_a_running_sign_in_without_scanning_the_cards() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let mut logins = linked_logins(
        &mut app,
        directory.path(),
        &["work@example.com", "home@example.com"],
    );
    let (_, other) = logins.pop().unwrap();
    let (_, id) = logins.pop().unwrap();
    let account = app.account_ui.account(&id).unwrap().account.clone();
    let other = app.account_ui.account(&other).unwrap().account.clone();
    sign_in_through_update(&mut app, &id);

    let (scans, homes) = (sign_in_scans(), home_resolutions());
    for _ in 0..3 {
        assert!(app.account_sign_in_running(&account));
        assert!(!app.account_sign_in_running(&other));
    }
    assert_eq!(sign_in_scans(), scans, "a frame passes over no card");
    assert_eq!(
        home_resolutions(),
        homes,
        "a frame resolves no account's home"
    );
}

/// The index follows its terminal: opening the sign-in, its process
/// ending, a relaunch, and the terminal's close each show from the end of
/// the update that made them. A failed runtime stops the sign-in at once.
#[test]
fn the_sign_in_index_follows_its_terminal_opening_ending_and_closing() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let (_, id) = linked_logins(&mut app, directory.path(), &["work@example.com"])
        .pop()
        .unwrap();
    let account = app.account_ui.account(&id).unwrap().account.clone();
    // Read from the index, never from a fallback pass over the cards.
    let running = |app: &Cagents| {
        let scans = sign_in_scans();
        let running = app.account_sign_in_running(&account);
        assert_eq!(sign_in_scans(), scans, "the index was current");
        running
    };
    end_bare_update(&mut app);
    assert!(!running(&app));

    let card = sign_in_through_update(&mut app, &id);
    assert!(running(&app), "opening the sign-in");

    let fresh = match &app.card_state(card).unwrap().kind {
        CardKind::Terminal(session) => session.clone(),
        _ => unreachable!(),
    };
    app.retire_ended_terminal(card, 1, None, false);
    assert!(!running_mid_update(&app, &account));
    end_bare_update(&mut app);
    assert!(!running(&app), "its process ending");

    app.card_state_mut(card).unwrap().kind = CardKind::Terminal(fresh);
    assert!(running_mid_update(&app, &account));
    end_bare_update(&mut app);
    assert!(running(&app), "a relaunch that started");

    let runtime = app.cards.remove(&card);
    app.cards.insert(card, CardRuntime::Failed("gone".into()));
    assert!(!running(&app), "a failed runtime, without an update");
    match runtime {
        Some(runtime) => app.cards.insert(card, runtime),
        None => app.cards.remove(&card),
    };
    assert!(running(&app));

    // Closing a running terminal waits on the daemon, so until it confirms
    // the sign-in runs on.
    let _ = app.close_card_unasked(card);
    end_bare_update(&mut app);
    assert!(running(&app), "a close the daemon has not confirmed");
    // Every close that lands retires the durable card.
    app.card_state_mut(card).unwrap().existence =
        super::super::project_ui::removed_existence("closed by user");
    assert!(!running_mid_update(&app, &account));
    end_bare_update(&mut app);
    assert!(!running(&app), "closing the terminal");
}

/// Accounts that change under a running sign-in are matched again: the
/// index follows the account list, not the one it was built against.
#[test]
fn a_running_sign_in_is_matched_again_when_its_account_changes() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let (key, id) = linked_logins(&mut app, directory.path(), &["work@example.com"])
        .pop()
        .unwrap();
    let original = app.account_ui.account(&id).unwrap().account.clone();
    sign_in_through_update(&mut app, &id);
    assert!(app.account_sign_in_running(&original));

    let elsewhere = directory.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let mut registry = app.account_ui.registry.clone();
    registry.unregister(key);
    registry
        .link(Provider::Codex, key, elsewhere, None, None, 2)
        .unwrap();
    app.account_ui.set_registry(registry);
    let moved = app.account_ui.account(&id).unwrap().account.clone();
    assert_ne!(moved, original);
    assert!(!running_mid_update(&app, &moved));
    assert!(running_mid_update(&app, &original));
    end_bare_update(&mut app);
    let scans = sign_in_scans();
    assert!(
        !app.account_sign_in_running(&moved),
        "the terminal signs in to the old home, not the account's new one"
    );
    assert!(
        app.account_sign_in_running(&original),
        "an unlisted account is still asked"
    );
    assert_eq!(sign_in_scans(), scans);
}

#[test]
fn accepting_a_reported_login_requires_current_owner_identity_and_registry() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let (key, id) = linked_logins(&mut app, directory.path(), &["expected@example.com"])
        .pop()
        .unwrap();
    let reply = signed_in_as(&mut app, &id, "actual@example.com");
    let _ = app.update(reply);
    let account = app.account_ui.account(&id).unwrap().account.clone();
    assert!(app.account_login_change(&account).is_some());
    let captured = app
        .account_ui
        .reported_login_action(app.account_ui.account(&id).unwrap())
        .unwrap();
    assert!(captured.blocked_while_modal());
    app.account_ui
        .account_mut(&id)
        .unwrap()
        .begin_sign_in(now_ms());
    let _ = app.update(Message::AccountUi(captured));
    assert_eq!(
        app.account_ui.registry.find(key).unwrap().email.as_deref(),
        Some("expected@example.com")
    );
    let captured = app
        .account_ui
        .reported_login_action(app.account_ui.account(&id).unwrap())
        .unwrap();
    let reply = signed_in_as(&mut app, &id, "latest@example.com");
    let _ = app.update(reply);
    let _ = app.update(Message::AccountUi(captured));
    assert_eq!(
        app.account_ui.registry.find(key).unwrap().email.as_deref(),
        Some("expected@example.com")
    );
    let captured = app
        .account_ui
        .reported_login_action(app.account_ui.account(&id).unwrap())
        .unwrap();
    let mut changed = app.account_ui.registry.clone();
    changed.set_label(&account, Some("Changed elsewhere".into()));
    app.account_ui.set_registry(changed);
    let _ = app.update(Message::AccountUi(captured));
    assert_eq!(
        app.account_ui.registry.find(key).unwrap().email.as_deref(),
        Some("expected@example.com")
    );
    // The blocking save closure checks again against durable metadata.
    let expected = app.account_ui.registry.find(key).unwrap().clone();
    let identity = app
        .account_ui
        .account(&id)
        .unwrap()
        .usage()
        .identity
        .clone()
        .unwrap();
    let mut durable = app.account_ui.registry.clone();
    durable.set_label(&account, Some("A later rename".into()));
    adopt_reported_login(&mut durable, &expected, &identity);
    assert_eq!(
        durable.find(key).unwrap().email.as_deref(),
        Some("expected@example.com")
    );
    accept_reported_login(&mut app, &id);
    assert_eq!(
        app.account_ui.registry.find(key).unwrap().email.as_deref(),
        Some("latest@example.com")
    );
    assert!(app.account_login_change(&account).is_none());
}

#[test]
fn evidence_address_aliases_are_task_local_and_preserve_fixture_addresses() {
    let display = AddressDisplay::Aliased([1; blake3::KEY_LEN]);
    let email = "customer@example.com";
    let alias = display.address(email);
    assert!(alias.starts_with("Account "));
    assert_eq!(alias, display.address(" CUSTOMER@EXAMPLE.COM "));
    assert_ne!(alias, display.address("another@example.com"));
    assert_eq!(
        display.text("Work (customer@example.com) or fixture@invalid"),
        format!("Work ({alias}) or fixture@invalid"),
    );
    assert_eq!(
        display.path("/linked/customer@example.com/home"),
        format!("/linked/{alias}/home"),
    );
    assert_ne!(
        alias,
        AddressDisplay::Aliased([2; blake3::KEY_LEN]).address(email)
    );
    assert_eq!(AddressDisplay::Original.address(email), email);
    assert!(!AddressDisplay::Hidden.address(email).contains(email));
    for fixture in [
        "fixture@example.test",
        "fixture@invalid",
        "fixture@host.EXAMPLE",
        "fixture@localhost",
        r#""Fixture @ work"@example.test"#,
        "$fixture@invalid",
    ] {
        assert_eq!(display.address(fixture), fixture);
        assert_eq!(AddressDisplay::Hidden.address(fixture), fixture);
        let label = format!("Work ({fixture})");
        assert_eq!(display.text(&label), label);
        assert_eq!(AddressDisplay::Hidden.text(&label), label);
    }
}

#[test]
fn evidence_embedded_mailboxes_use_the_standalone_alias() {
    let display = AddressDisplay::Aliased([1; blake3::KEY_LEN]);
    for mailbox in [
        r#""Sample @ work"@example.com"#,
        r#""An escaped \"quote\" and \\ slash"@example.com"#,
        "$sample@example.com",
        "!#$%&'*+-/=?^_~sample@example.com",
        "♥sample·work@example.com",
        "sample@[IPv6:2001:db8::1]",
    ] {
        let label = format!("Work <{mailbox}>, fixture@example.test");
        assert_eq!(
            display.text(&label),
            format!("Work <{}>, fixture@example.test", display.address(mailbox)),
        );
        assert_eq!(
            AddressDisplay::Hidden.text(&label),
            "Work <Account identity hidden>, fixture@example.test",
        );
        assert_eq!(AddressDisplay::Original.text(&label), label);
    }
}

#[test]
fn evidence_login_conflict_uses_aliases_for_display_and_real_identities_for_actions() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    app.account_ui.alias_addresses_for_test();
    let expected = "expected@example.com";
    let reported = "actual@example.com";
    let (key, id) = linked_logins(&mut app, directory.path(), &[expected])
        .pop()
        .unwrap();

    let reply = signed_in_as(&mut app, &id, reported);
    let _ = app.update(reply);
    let state = app.account_ui.account(&id).unwrap();
    let expected_alias = app.account_ui.display_address(expected).into_owned();
    let reported_alias = app.account_ui.display_address(reported).into_owned();
    assert_eq!(
        app.account_label(&id).as_deref(),
        Some(expected_alias.as_str())
    );
    assert_eq!(
        app.account_ui.login_conflict(state),
        Some(LoginConflict::Changed {
            added_as: expected_alias.clone(),
            now: reported_alias.clone(),
        }),
    );
    assert_eq!(
        app.account_ui.reported_login_label(state),
        format!("Use {reported_alias} for this account"),
    );
    match app.account_ui.reported_login_action(state).unwrap() {
        Action::UseReportedLogin {
            identity,
            expected: registration,
            ..
        } => {
            assert_eq!(identity.email.as_deref(), Some(reported));
            assert_eq!(registration.email.as_deref(), Some(expected));
            assert_eq!(registration.key, key);
        }
        _ => panic!("expected the reported login action"),
    }

    let disputed = "other@example.com";
    let other_alias = app.account_ui.display_address(disputed).into_owned();
    app.account_ui
        .account_mut(&id)
        .unwrap()
        .usage_for_test()
        .identity
        .as_mut()
        .unwrap()
        .disputed_by = Some(disputed.into());
    let state = app.account_ui.account(&id).unwrap();
    assert_eq!(
        app.account_label(&id).as_deref(),
        Some(format!("{expected_alias} or {other_alias}").as_str()),
    );
    assert_eq!(
        app.account_ui.login_conflict(state),
        Some(LoginConflict::Disputed {
            reported: reported_alias,
            other: other_alias,
        }),
    );
}

#[test]
fn a_linked_login_is_named_by_its_home_only_beside_another_with_its_address() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let logins = linked_logins(
        &mut app,
        directory.path(),
        &[
            "shared@example.com",
            "shared@example.com",
            "own@example.com",
        ],
    );
    let name = |index: usize| {
        app.account_ui
            .display_name(app.account_ui.account(&logins[index].1).unwrap())
    };
    assert_eq!(name(0), "home-0 · shared@example.com");
    assert_eq!(name(1), "home-1 · shared@example.com");
    assert_eq!(name(2), "own@example.com");
}

#[test]
fn account_conflict_presentation_distinguishes_origin_and_expected_login() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let (_, id) = linked_logins(&mut app, directory.path(), &["expected@example.com"])
        .pop()
        .unwrap();
    app.account_ui
        .account_mut(&id)
        .unwrap()
        .usage_for_test()
        .present = false;
    let unavailable = app.account_ui.account(&id).unwrap();
    assert!(!unavailable.usage().present);
    assert!(app.account_ui.shown_in_switcher(unavailable));
    let reply = signed_in_as(&mut app, &id, "actual@example.com");
    let _ = app.update(reply);
    let state = app.account_ui.account(&id).unwrap();
    assert!(
        app.account_details_origin(state)
            .as_deref()
            .is_some_and(|origin| origin.starts_with("Linked folder: ")),
        "{:?}",
        app.account_details_origin(state)
    );
    assert!(app.account_ui.shown_in_switcher(state));
    let system = AccountState::new(Account::system(Provider::Codex));
    // An unnamed system login needs no separate origin line in details.
    assert_eq!(app.account_details_origin(&system), None);
    // The address alone names a linked login the provider has only
    // once.
    assert_eq!(app.account_ui.display_name(state), "expected@example.com");
    let conflict = app.account_ui.login_conflict(state).unwrap();
    assert_eq!(conflict.label(), "Login changed");
    assert!(conflict.detail().contains("Added as expected@example.com"));
    assert!(
        conflict
            .detail()
            .contains("signed in to actual@example.com")
    );
    let previous = app.account_ui.registry.clone();
    let _ = app.update(Message::AccountUi(Action::SetDefault(id.clone())));
    assert_eq!(app.account_ui.registry, previous);
}

#[test]
fn a_home_signed_in_to_another_login_is_flagged_rather_than_renamed() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let (key, id) = linked_logins(&mut app, directory.path(), &["work@example.com"])
        .pop()
        .unwrap();
    let reply = signed_in_as(&mut app, &id, "work@example.com");
    let _ = app.update(reply);
    let state = app.account_ui.account(&id).unwrap();
    assert_eq!(app.account_ui.login_conflict(state), None);

    // Something replaced the credentials in its home.
    let reply = signed_in_as(&mut app, &id, "personal@example.com");
    let _ = app.update(reply);
    let recorded = |app: &Cagents| {
        app.account_ui
            .registry
            .find(key)
            .unwrap()
            .email
            .clone()
            .unwrap()
    };
    assert_eq!(recorded(&app), "work@example.com");
    let state = app.account_ui.account(&id).unwrap();
    assert_eq!(
        app.account_ui.login_conflict(state),
        Some(LoginConflict::Changed {
            added_as: "work@example.com".into(),
            now: "personal@example.com".into(),
        })
    );
    assert!(
        app.account_ui
            .display_name(state)
            .ends_with("work@example.com")
    );
    assert_eq!(login_changes_noticed(&app), 1, "reported, not absorbed");
    // Once per change, not on every probe.
    let reply = signed_in_as(&mut app, &id, "personal@example.com");
    let _ = app.update(reply);
    assert_eq!(login_changes_noticed(&app), 1);
    assert_eq!(recorded(&app), "work@example.com");

    // Signing the account in again is the reader choosing its login -
    // but an answer from before that sign-in finished is still the
    // replaced login, and chooses nothing.
    let sign_in_again = |app: &mut Cagents| {
        let state = app.account_ui.account_mut(&id).unwrap();
        state.schedule_for_test().await_login(now_ms());
        state.probe.set_signing_in_from_for_test();
    };
    sign_in_again(&mut app);
    let reply = signed_in_as(&mut app, &id, "personal@example.com");
    let _ = app.update(reply);
    assert_eq!(recorded(&app), "work@example.com");
    assert!(
        app.account_ui
            .account(&id)
            .unwrap()
            .schedule()
            .awaiting_login(now_ms()),
        "the sign-in is still watched for"
    );
    // Signed back in to the login it was added with: nothing to adopt.
    let reply = signed_in_as(&mut app, &id, "work@example.com");
    let _ = app.update(reply);
    assert_eq!(recorded(&app), "work@example.com");
    let state = app.account_ui.account(&id).unwrap();
    assert_eq!(app.account_ui.login_conflict(state), None);
    assert!(!state.schedule().awaiting_login(now_ms()));
    // A different login after sign-in still requires explicit acceptance.
    sign_in_again(&mut app);
    let reply = signed_in_as(&mut app, &id, "new@example.com");
    let _ = app.update(reply);
    assert_eq!(recorded(&app), "work@example.com");
    accept_reported_login(&mut app, &id);
    assert_eq!(recorded(&app), "new@example.com");
    let state = app.account_ui.account(&id).unwrap();
    assert_eq!(app.account_ui.login_conflict(state), None);
}

#[test]
fn signing_a_signed_out_account_back_in_to_its_login_ends_the_watch() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let (key, id) = linked_logins(&mut app, directory.path(), &["work@example.com"])
        .pop()
        .unwrap();
    let reply = signed_in_as(&mut app, &id, "work@example.com");
    let _ = app.update(reply);
    // Its token expired: signed out, still the account it was.
    let ticket = app
        .account_ui
        .begin_probe_for_test(&id, Trigger::Focus, now_ms());
    let _ = app.update(Message::AccountUi(Action::ProbeFinished(ticket.answered(
        Outcome::Answered {
            catalog: None,
            identity: None,
            snapshot: Box::new(UsageSnapshot::state(UsageStatus::NeedsLogin, "", NOW)),
        },
        false,
    ))));
    let state = app.account_ui.account_mut(&id).unwrap();
    assert_eq!(
        state
            .usage()
            .identity
            .as_ref()
            .and_then(|identity| identity.email.as_deref()),
        Some("work@example.com")
    );
    state.schedule_for_test().await_login(now_ms());
    state.probe.set_signing_in_from_for_test();

    // Signed back in to the same login: the sign-in is over.
    let reply = signed_in_as(&mut app, &id, "work@example.com");
    let _ = app.update(reply);
    let state = app.account_ui.account(&id).unwrap();
    assert!(!state.schedule().awaiting_login(now_ms()));
    assert_eq!(state.probe.signing_in_from_for_test(), None);
    assert_eq!(app.account_ui.login_conflict(state), None);

    // A login that replaces it afterwards is reported, not adopted.
    let reply = signed_in_as(&mut app, &id, "personal@example.com");
    let _ = app.update(reply);
    assert_eq!(
        app.account_ui.registry.find(key).unwrap().email.as_deref(),
        Some("work@example.com")
    );
    assert_eq!(login_changes_noticed(&app), 1);
    let reply = signed_in_as(&mut app, &id, "personal@example.com");
    let _ = app.update(reply);
    assert_eq!(login_changes_noticed(&app), 1, "once per login");
    // Replaced again, by yet another login: that is a change of its own.
    let reply = signed_in_as(&mut app, &id, "other@example.com");
    let _ = app.update(reply);
    assert_eq!(login_changes_noticed(&app), 2);
}

fn login_changes_noticed(app: &Cagents) -> usize {
    app.notices
        .entries
        .iter()
        .filter(|entry| {
            entry
                .notice
                .message
                .contains("signed in to a different login")
        })
        .count()
}

#[test]
fn a_login_change_is_confirmed_against_the_registry_on_disk() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    app.account_ui.store = Some(Store::at(directory.path().join("registry")));
    let (key, id) = linked_logins(&mut app, directory.path(), &["work@example.com"])
        .pop()
        .unwrap();
    let reply = signed_in_as(&mut app, &id, "work@example.com");
    let _ = app.update(reply);
    let changed = Identity {
        email: Some("personal@example.com".into()),
        ..Identity::default()
    };

    // Another window signed it in to the login it now reports: the
    // registry it saved says so, and there is nothing to report.
    let reply = signed_in_as(&mut app, &id, "personal@example.com");
    let _ = app.update(reply);
    assert_eq!(
        login_changes_noticed(&app),
        0,
        "reported only once confirmed"
    );
    let mut adopted = app.account_ui.registry.clone();
    adopted.adopt_identity(key, &changed);
    let _ = app.update(Message::AccountUi(Action::RegistryLoaded(Ok(Box::new(
        adopted,
    )))));
    assert_eq!(login_changes_noticed(&app), 0);
    let state = app.account_ui.account(&id).unwrap();
    assert_eq!(app.account_ui.login_conflict(state), None);

    // Replaced behind every window's back: the registry still records
    // the login it was last signed in to, so the change is reported -
    // once, however many probes answer while the registry is read.
    let reply = signed_in_as(&mut app, &id, "other@example.com");
    let _ = app.update(reply);
    let reply = signed_in_as(&mut app, &id, "other@example.com");
    let _ = app.update(reply);
    assert_eq!(app.account_ui.login_changes_unconfirmed.len(), 1);
    let on_disk = app.account_ui.registry.clone();
    let _ = app.update(Message::AccountUi(Action::RegistryLoaded(Ok(Box::new(
        on_disk,
    )))));
    assert_eq!(login_changes_noticed(&app), 1);
    let reply = signed_in_as(&mut app, &id, "other@example.com");
    let _ = app.update(reply);
    assert_eq!(login_changes_noticed(&app), 1);
}

/// `cagents account` can add an account from a terminal of this very window,
/// which never lost the focus that would have it look again.
#[tokio::test]
async fn an_account_added_from_a_terminal_joins_the_accounts_on_show() {
    use cosmic::iced::futures::StreamExt;

    let ways: [fn(&mut Cagents) -> Task<Message>; 2] = [
        |app| app.accounts_pane_shown_again(),
        |app| app.update(Message::AccountUi(Action::Tick)),
    ];
    for look in ways {
        let directory = tempfile::tempdir().unwrap();
        let mut app = context_inspector_test_app(false);
        let store = Store::at(directory.path().join("registry"));
        app.account_ui.store = Some(store.clone());
        let home = directory.path().join("work");
        std::fs::create_dir(&home).unwrap();
        let key = uuid::Uuid::from_u128(7);
        store
            .update(|registry| {
                registry
                    .link(Provider::Codex, key, home.clone(), None, None, 3)
                    .unwrap();
            })
            .unwrap();
        let added = |app: &Cagents| {
            app.account_ui
                .accounts
                .iter()
                .any(|state| state.account.resolved_home().as_deref() == Some(home.as_path()))
        };
        assert!(!added(&app));

        let mut stream =
            iced::runtime::task::into_stream(look(&mut app)).expect("the list is read again");
        let loaded = tokio::time::timeout(Duration::from_secs(60), async {
            while let Some(action) = stream.next().await {
                if let iced::runtime::Action::Output(cosmic::Action::App(message)) = action
                    && matches!(message, Message::AccountUi(Action::RegistryLoaded(_)))
                {
                    return message;
                }
            }
            panic!("the list wasn't read");
        })
        .await
        .expect("the list wasn't read within 60 seconds");
        drop(app.update(loaded));
        assert!(added(&app));
    }
}

/// The same for a device, whose list no tick reads: coming back to the pane
/// from the terminal reads it, though every figure is fresh.
#[test]
fn a_devices_accounts_are_read_again_as_their_pane_comes_into_view() {
    const CHILD: &str = "CAGENTS_TEST_DEVICE_ACCOUNTS_SHOWN";
    if std::env::var_os(CHILD).is_none() {
        let directory = tempfile::tempdir().unwrap();
        let (_, module) = module_path!().split_once("::").unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!(
                    "{module}::a_devices_accounts_are_read_again_as_their_pane_comes_into_view"
                ),
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("HOME", directory.path())
            .env("XDG_CONFIG_HOME", directory.path().join("config"))
            .env("XDG_DATA_HOME", directory.path().join("data"))
            .env("XDG_STATE_HOME", directory.path().join("state"))
            .env("XDG_CACHE_HOME", directory.path().join("cache"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let mut app = context_inspector_test_app(false);
    // Nothing is due for a check of its own.
    app.account_ui.accounts.clear();
    app.account_ui.registry_ready = false;
    let read = app.account_ui.discovery_generation;
    drop(app.accounts_pane_shown_again());
    assert_eq!(app.account_ui.discovery_generation, read);

    let configuration = crate::device::configuration_path().unwrap();
    std::fs::create_dir_all(configuration.parent().unwrap()).unwrap();
    std::fs::write(
        configuration,
        br#"{"devices":[{"name":"fixture","host":"fixture.invalid"}]}"#,
    )
    .unwrap();
    // Selection is configuration-only, and the read itself is dropped: no SSH
    // is started.
    crate::device::select(Some("fixture")).unwrap();
    drop(app.accounts_pane_shown_again());
    assert_ne!(app.account_ui.discovery_generation, read);
    // Coming back while the accounts are being looked for replaces that read,
    // so it must ask for no less: only this one looks for the agents anew.
    let refresh = Some(crate::device_service::Operation::AccountsRefresh);
    drop(app.locate_accounts());
    assert_eq!(app.account_ui.device_read, refresh);
    let read = app.account_ui.discovery_generation;
    drop(app.accounts_pane_shown_again());
    assert_ne!(app.account_ui.discovery_generation, read);
    assert_eq!(app.account_ui.device_read, refresh);
    let read = app.account_ui.discovery_generation;
    drop(app.update(Message::AccountUi(Action::Tick)));
    assert_eq!(app.account_ui.discovery_generation, read);
}

#[test]
fn a_login_change_the_registry_cannot_confirm_is_still_reported() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    app.account_ui.store = Some(Store::at(directory.path().join("registry")));
    let (_, id) = linked_logins(&mut app, directory.path(), &["work@example.com"])
        .pop()
        .unwrap();
    let reply = signed_in_as(&mut app, &id, "work@example.com");
    let _ = app.update(reply);
    let reply = signed_in_as(&mut app, &id, "personal@example.com");
    let _ = app.update(reply);
    assert_eq!(login_changes_noticed(&app), 0);
    let _ = app.update(Message::AccountUi(Action::RegistryLoaded(Err(
        "unreadable".into(),
    ))));
    assert_eq!(login_changes_noticed(&app), 1);
    assert!(app.account_ui.login_changes_unconfirmed.is_empty());
}

#[test]
fn two_homes_signed_in_to_one_login_are_both_flagged() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let accounts = linked_logins(
        &mut app,
        directory.path(),
        &["one@example.com", "two@example.com"],
    );
    for (_, id) in &accounts {
        let reply = signed_in_as(&mut app, id, "one@example.com");
        let _ = app.update(reply);
    }
    let state = |index: usize| app.account_ui.account(&accounts[index].1).unwrap();
    // The second home was added as another login: that is the louder
    // problem, and the one to name.
    assert!(matches!(
        app.account_ui.login_conflict(state(1)),
        Some(LoginConflict::Changed { .. })
    ));
    assert!(app.account_ui.duplicate_to_keep(state(0)).is_none());
    assert!(app.account_ui.duplicate_to_keep(state(1)).is_none());
    assert_eq!(
        app.account_ui.login_conflict(state(0)),
        Some(LoginConflict::SameLogin {
            with: app.account_ui.display_name(state(1)),
        })
    );
    // The pane renders the flags without panicking.
    let _ = app.accounts_pane();
}

/// The answer a probe of `id` gives: `identity`, with a weekly allowance
/// that resets at `weekly_reset`, in Unix seconds.
fn probe_answered(
    app: &mut Cagents,
    id: &AccountId,
    identity: Identity,
    weekly_reset: Option<i64>,
) -> Message {
    let ticket = app.account_ui.begin_probe_for_test(id, Trigger::Focus, NOW);
    let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", NOW);
    snapshot.detail = None;
    snapshot.windows = weekly_reset
        .map(|resets_at| UsageWindow {
            key: "weekly_all".into(),
            kind: account::WindowKind::Weekly,
            label: "Weekly".into(),
            used: 0.1,
            resets_at: Some(resets_at),
            span_secs: Some(7 * 86_400),
            binding: false,
        })
        .into_iter()
        .collect();
    Message::AccountUi(Action::ProbeFinished(ticket.answered(
        Outcome::Answered {
            catalog: None,
            identity: Some(identity),
            snapshot: Box::new(snapshot),
        },
        false,
    )))
}

fn email(address: &str) -> Identity {
    Identity {
        email: Some(address.into()),
        ..Identity::default()
    }
}

#[test]
fn a_login_whose_records_disagree_is_an_identity_conflict_and_never_a_duplicate() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let accounts = linked_logins(
        &mut app,
        directory.path(),
        &["same@example.com", "same@example.com"],
    );
    let disputed = Identity {
        disputed_by: Some("other@example.com".into()),
        ..email("same@example.com")
    };
    let reply = probe_answered(&mut app, &accounts[0].1, disputed, None);
    let _ = app.update(reply);
    let reply = probe_answered(&mut app, &accounts[1].1, email("same@example.com"), None);
    let _ = app.update(reply);
    let state = |index: usize| app.account_ui.account(&accounts[index].1).unwrap();
    assert_eq!(
        app.account_ui.login_conflict(state(0)),
        Some(LoginConflict::Disputed {
            reported: "same@example.com".into(),
            other: "other@example.com".into(),
        })
    );
    // Both names it might be are shown wherever the account is offered;
    // its own row lists the other beneath the address it reports.
    assert!(
        app.account_ui
            .display_name(state(0))
            .ends_with("same@example.com or other@example.com")
    );
    // The row reporting the same login is not taken for its duplicate.
    assert_eq!(
        app.account_ui.login_conflict(state(1)),
        Some(LoginConflict::Contradicted {
            with: app.account_ui.referred_name(state(0)),
            because: Contradiction::Disputed,
        })
    );
    // The other row's message names it by the address it reports; its
    // own message names both.
    let with = app.account_ui.referred_name(state(0));
    assert!(with.ends_with("same@example.com") && !with.contains(" or "));
    assert!(
        app.account_ui
            .login_conflict(state(1))
            .unwrap()
            .detail()
            .starts_with(&format!("Reports the same login as {with}, whose records"))
    );
    for index in [0, 1] {
        assert_eq!(
            app.account_ui.login_conflict(state(index)).unwrap().label(),
            "Identity conflict"
        );
        assert!(app.account_ui.duplicate_to_keep(state(index)).is_none());
    }
    let _ = app.accounts_pane();
}

#[test]
fn one_login_reported_by_homes_with_separate_weekly_limits_is_an_identity_conflict() {
    let directory = tempfile::tempdir().unwrap();
    let now = (NOW / 1000) as i64;
    for (second_reset, separate) in [
        (now + 5 * 86_400, true),
        // Rounded, or reported a moment apart: still one allowance.
        (now + 2 * 86_400 + 1_800, false),
    ] {
        let mut app = context_inspector_test_app(false);
        let root = directory.path().join(second_reset.to_string());
        std::fs::create_dir_all(&root).unwrap();
        let accounts = linked_logins(&mut app, &root, &["same@example.com", "same@example.com"]);
        let reply = probe_answered(
            &mut app,
            &accounts[0].1,
            email("same@example.com"),
            Some(now + 2 * 86_400),
        );
        let _ = app.update(reply);
        let reply = probe_answered(
            &mut app,
            &accounts[1].1,
            email("same@example.com"),
            Some(second_reset),
        );
        let _ = app.update(reply);
        app.account_ui.now_ms = NOW;
        let state = |index: usize| app.account_ui.account(&accounts[index].1).unwrap();
        let with = app.account_ui.referred_name(state(0));
        if separate {
            assert_eq!(
                app.account_ui.login_conflict(state(1)),
                Some(LoginConflict::Contradicted {
                    with,
                    because: Contradiction::SeparateAllowances,
                })
            );
            assert!(app.account_ui.duplicate_to_keep(state(1)).is_none());
        } else {
            assert_eq!(
                app.account_ui.login_conflict(state(1)),
                Some(LoginConflict::SameLogin { with })
            );
            assert!(app.account_ui.duplicate_to_keep(state(1)).is_some());
        }
    }
}

#[test]
fn an_accounts_file_written_from_scratch_replaces_the_one_the_window_held() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path().join("registry"));
    let mut app = context_inspector_test_app(false);
    for name in ["one", "two", "three"] {
        store
            .update(|registry| {
                registry.set_label(&Account::system(Provider::Codex), Some(name.into()))
            })
            .unwrap();
    }
    let held = store.load().unwrap();
    app.account_ui.set_registry(held.clone());
    assert_eq!(app.account_ui.registry.revision(), 3);
    let (earlier, ()) = store
        .update(|registry| {
            registry.set_label(&Account::system(Provider::Codex), Some("four".into()))
        })
        .unwrap();
    // An older copy of the same file, answered late, is left alone.
    app.account_ui.set_registry(earlier.clone());
    app.account_ui.set_registry(held.clone());
    assert_eq!(app.account_ui.registry, earlier);

    // The file is lost and written again from scratch, at a revision
    // below the one the window holds.
    let path = directory.path().join("registry").join("accounts.toml");
    std::fs::remove_file(&path).unwrap();
    let (replaced, ()) = store
        .update(|registry| {
            registry.set_label(&Account::system(Provider::Codex), Some("again".into()))
        })
        .unwrap();
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(std::time::SystemTime::now() + Duration::from_secs(60))
        .unwrap();
    let replaced_copy = store.load().unwrap();
    assert!(replaced.revision() < earlier.revision());
    app.account_ui.set_registry(replaced_copy.clone());
    assert_eq!(app.account_ui.registry, replaced_copy);
    assert_eq!(
        app.account_ui
            .registry
            .label(&Account::system(Provider::Codex)),
        Some("again")
    );
}

/// An older automation's runs may leave only the default account, and only
/// for another there is; a project's own account is the one place they go.
#[test]
fn older_automations_may_leave_the_default_account() {
    let directory = tempfile::tempdir().unwrap();
    let repository = directory.path().join("project");
    std::fs::create_dir(&repository).unwrap();
    let mut app = context_inspector_test_app(false);
    let left = |app: &Cagents| {
        let mut left = app.automation_accounts_left(&repository).to_vec();
        left.retain(|id| id.as_str().starts_with("codex/"));
        left
    };
    let system = Account::system(Provider::Codex);
    app.account_ui.registry.set_default(&system);
    app.account_ui
        .accounts
        .retain(|state| state.account.provider != Provider::Codex || state.account.is_system());
    assert!(left(&app).is_empty(), "there is no other");

    let accounts = linked_logins(
        &mut app,
        directory.path(),
        &["first@example.com", "second@example.com"],
    );
    assert_eq!(left(&app), [system.id()]);
    let own = app
        .account_ui
        .account(&accounts[0].1)
        .unwrap()
        .account
        .clone();
    app.account_ui.registry.set_default(&own);
    assert_eq!(left(&app), [own.id()]);
    app.account_ui.registry.set_automatic(Provider::Codex);
    assert!(left(&app).is_empty(), "without a default each was chosen");

    app.account_ui
        .registry
        .set_project_default(&repository, &own);
    let mut others = left(&app);
    others.sort();
    let mut expected = vec![system.id(), accounts[1].1.clone()];
    expected.sort();
    assert_eq!(others, expected);
}

/// Settings lists an account it can't start new chats on, says so beside
/// its name, and choosing it says why instead of doing nothing.
#[test]
fn choosing_a_default_with_a_conflicted_login_says_why() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let accounts = linked_logins(
        &mut app,
        directory.path(),
        &["same@example.com", "same@example.com"],
    );
    for (_, id) in &accounts {
        let reply = signed_in_as(&mut app, id, "same@example.com");
        let _ = app.update(reply);
    }
    let duplicate = &accounts[1].1;
    let standing = |app: &Cagents, id: &AccountId| {
        app.default_account_choices()
            .into_iter()
            .flat_map(|(_, choices)| choices)
            .find(|choice| &choice.id == id)
            .and_then(|choice| choice.standing)
    };
    assert_eq!(
        standing(&app, duplicate).as_deref(),
        Some("Same login, can't be chosen")
    );
    let before = app.default_account(Provider::Codex);
    let _ = app.update(Message::AccountUi(Action::SetDefault(duplicate.clone())));
    assert_eq!(app.default_account(Provider::Codex), before);
    assert!(
        app.notices.recent().any(|entry| {
            let notice = &entry.notice.message;
            notice.starts_with("New chats can't start on ")
                && notice.contains("Signed in to the same login as")
        }),
        "the refusal is explained"
    );
}

/// The choice of a default says what each account has left.
#[test]
fn default_account_choices_say_what_each_has_left() {
    let mut app = context_inspector_test_app(false);
    let id = app.account_ui.add_managed_fixture(Provider::Codex, 8);
    app.account_ui.set_session_usage_fixture(&id, Some(0.4));
    let standing = app
        .default_account_choices()
        .into_iter()
        .flat_map(|(_, choices)| choices)
        .find(|choice| choice.id == id)
        .and_then(|choice| choice.standing)
        .unwrap();
    assert!(standing.contains("60% left"), "{standing}");
}

/// Two accounts of a provider can't share a name: the field stays open with
/// what was typed, and a different name is then saved.
#[test]
fn a_name_another_account_has_is_not_saved() {
    let mut app = context_inspector_test_app(false);
    let first = app.account_ui.add_managed_fixture(Provider::Codex, 8);
    let second = app.account_ui.add_managed_fixture(Provider::Codex, 9);
    app.account_ui.set_fixture_label(&first, Some("Work"));
    let label = |app: &Cagents| {
        let account = &app.account_ui.account(&second).unwrap().account;
        app.account_ui.registry.label(account).map(str::to_owned)
    };
    let first_email = format!("{}@example.com", uuid::Uuid::from_u128(8));
    for taken in [" work ", first_email.as_str()] {
        let _ = app.update(Message::AccountUi(Action::Rename(second.clone())));
        let _ = app.update(Message::AccountUi(Action::RenameInput(taken.into())));
        let _ = app.update(Message::AccountUi(Action::RenameCommit));
        assert_eq!(label(&app), None, "{taken}");
        assert_eq!(
            app.account_ui.table.rename,
            Some((second.clone(), taken.to_owned()))
        );
    }
    let _ = app.update(Message::AccountUi(Action::RenameInput("Work 2".into())));
    let _ = app.update(Message::AccountUi(Action::RenameCommit));
    assert_eq!(label(&app).as_deref(), Some("Work 2"));
    assert_eq!(app.account_ui.table.rename, None);
    // The name an account already has is never refused, even one that was
    // shared before names had to differ.
    app.account_ui.set_fixture_label(&second, Some("Work"));
    let _ = app.update(Message::AccountUi(Action::Rename(second.clone())));
    let _ = app.update(Message::AccountUi(Action::RenameCommit));
    assert_eq!(app.account_ui.table.rename, None);
}

#[test]
fn archiving_a_duplicate_keeps_existing_session_resolution() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let accounts = linked_logins(
        &mut app,
        directory.path(),
        &["same@example.com", "same@example.com"],
    );
    for (_, id) in &accounts {
        let reply = signed_in_as(&mut app, id, "same@example.com");
        let _ = app.update(reply);
    }
    let (_, duplicate) = &accounts[1];
    let home = app
        .account_ui
        .account(duplicate)
        .unwrap()
        .account
        .resolved_home()
        .unwrap();
    let recipe = recipe_on(&app, duplicate);
    let _ = app.update(Message::AccountUi(Action::ArchiveDuplicate(
        duplicate.clone(),
    )));
    assert!(app.account_ui.registry.is_archived(accounts[1].0));
    assert!(app.account_ui.account(duplicate).is_some());
    assert_eq!(
        app.account_ui
            .of(Provider::Codex)
            .filter(|state| !state.account.is_system())
            .count(),
        1
    );
    assert!(home.is_dir());
    assert_eq!(
        app.chat_account(Provider::Codex, &recipe).as_ref(),
        Some(duplicate)
    );
    assert!(
        !app.automation_account_choices()
            .iter()
            .any(|choice| &choice.id == duplicate)
    );
    let retained = app.account_ui.account(&accounts[0].1).unwrap();
    assert_eq!(app.account_ui.login_conflict(retained), None);
    let _ = app.accounts_pane();
}

/// An archived account is listed under Archived and comes back as the same
/// account, unless a listed account uses the same files.
#[test]
fn an_archived_duplicate_can_be_restored_and_archived_again() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let accounts = linked_logins(
        &mut app,
        directory.path(),
        &["same@example.com", "same@example.com"],
    );
    for (_, id) in &accounts {
        let reply = signed_in_as(&mut app, id, "same@example.com");
        let _ = app.update(reply);
    }
    let (key, archived) = accounts[1].clone();
    let _ = app.update(Message::AccountUi(Action::ArchiveDuplicate(
        archived.clone(),
    )));
    let listed = |app: &Cagents| {
        app.account_ui
            .archived()
            .map(|account| account.id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(listed(&app), [archived.clone()]);

    // Its files are its own, so it comes back though the login is listed, and
    // the person can then archive the other one instead.
    let _ = app.update(Message::AccountUi(Action::Unarchive(archived.clone())));
    assert!(!app.account_ui.registry.is_archived(key));
    assert!(listed(&app).is_empty());
    let (_, kept) = &accounts[0];
    let _ = app.update(Message::AccountUi(Action::ArchiveDuplicate(kept.clone())));
    assert_eq!(listed(&app), [kept.clone()]);
}

#[test]
fn a_probe_answer_updates_the_account_and_a_failure_keeps_its_figures() {
    let mut app = context_inspector_test_app(false);
    let id = app.account_ui.accounts[0].id.clone();
    let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", NOW);
    snapshot.detail = None;
    snapshot.windows = vec![UsageWindow {
        key: "session".into(),
        kind: account::WindowKind::Session,
        label: "Session".into(),
        used: 0.4,
        resets_at: None,
        span_secs: None,
        binding: false,
    }];
    let ticket = app
        .account_ui
        .begin_probe_for_test(&id, Trigger::Focus, now_ms());
    let _ = app.update(Message::AccountUi(Action::ProbeFinished(ticket.answered(
        Outcome::Answered {
            catalog: None,
            identity: None,
            snapshot: Box::new(snapshot.clone()),
        },
        false,
    ))));
    let state = app.account_ui.account(&id).unwrap();
    assert!(state.usage().present);
    assert_eq!(state.usage().snapshot.as_ref(), Some(&snapshot));
    let ticket = app
        .account_ui
        .begin_probe_for_test(&id, Trigger::Focus, now_ms());
    let _ = app.update(Message::AccountUi(Action::ProbeFinished(
        ticket.answered(Outcome::Failed("timed out".into()), false),
    )));
    let state = app.account_ui.account(&id).unwrap();
    assert_eq!(state.usage().snapshot.as_ref(), Some(&snapshot));
    assert_eq!(state.usage().failure.as_deref(), Some("timed out"));
    assert_eq!(state.schedule().failures(), 1);
    // Another window's older answer, read back from the cache, changes
    // nothing - not the figures, and not who the account belongs to.
    let mut older = UsageSnapshot::state(UsageStatus::NeedsLogin, "signed out", NOW - 1);
    older.source = UsageSource::Cache;
    let ticket = app
        .account_ui
        .begin_probe_for_test(&id, Trigger::Focus, now_ms());
    let _ = app.update(Message::AccountUi(Action::ProbeFinished(ticket.answered(
        Outcome::Answered {
            catalog: None,
            identity: Some(account::Identity {
                email: Some("someone@example.com".into()),
                organization: None,
                plan: None,
                disputed_by: None,
            }),
            snapshot: Box::new(older),
        },
        false,
    ))));
    let state = app.account_ui.account(&id).unwrap();
    assert_eq!(state.usage().snapshot.as_ref(), Some(&snapshot));
    assert_eq!(state.usage().identity, None);
    assert!(!state.schedule().in_flight(NOW));
}

#[test]
fn a_delayed_probe_cannot_rewind_live_exhaustion_or_readmit_an_alternate() {
    // A delay longer than clock slack still cannot rewind a reading
    // stamped in the present; only a future current stamp signals rollback.
    for (source, delay) in [
        (UsageSource::Probe, 1_000),
        (UsageSource::Probe, schedule::CLOCK_SLACK + 1_000),
        (UsageSource::Cache, 1_000),
    ] {
        let mut app = context_inspector_test_app(false);
        let id = app.account_ui.add_managed_fixture(Provider::Claude, 1938);
        let recipe = recipe_on(&app, &id);
        let t2 = now_ms();
        let t1 = t2 - delay;
        let current = Account::system(Provider::Claude);
        app.account_ui
            .account_mut(&current.id())
            .unwrap()
            .usage_for_test()
            .snapshot = Some(UsageSnapshot::state(UsageStatus::Limited, "", t2));
        let key = app
            .account_ui
            .account(&id)
            .unwrap()
            .account
            .registry_key()
            .unwrap();
        let mut identity = app.account_ui.registry.find(key).unwrap().identity();
        identity.plan = Some("current plan".into());
        let previous = account::claude::parse_usage(
            &serde_json::json!({
                "subscription_type": "current quota plan",
                "rate_limits": {"limits": [{"kind": "session", "percent": 20.0}]},
            }),
            t1 - 1_000,
        );
        let (owner, ticket) = {
            let state = app.account_ui.account_mut(&id).unwrap();
            state.usage_for_test().identity = Some(identity.clone());
            state.usage_for_test().snapshot = Some(previous.clone());
            state.schedule_for_test().succeed(previous.observed_at);
            let ticket = state.start_probe(Trigger::Focus, t1);
            (state.owner, ticket)
        };
        assert_eq!(app.automatic_account(&current).unwrap().id(), id);
        let mut delayed = previous;
        delayed.source = source;
        delayed.observed_at = t1;
        let mut old_identity = identity.clone();
        old_identity.plan = Some("older plan".into());
        let held = Message::AccountUi(Action::ProbeFinished(ticket.answered(
            Outcome::Answered {
                catalog: None,
                identity: Some(old_identity),
                snapshot: Box::new(delayed),
            },
            false,
        )));
        let rejection = LiveReport::Claude(
            account::claude::parse_rate_limit_event(&serde_json::json!({
                "status": "rejected",
                "unifiedWindows": {"five_hour": {"utilization": 1.0}},
            }))
            .unwrap(),
        );
        // The real reducers run; returned tasks stay unpolled, so no
        // provider, daemon or durable account operation is executed.
        drop(app.account_reported(Provider::Claude, &recipe, vec![(rejection, t2)]));
        let state = app.account_ui.account(&id).unwrap();
        let live = state.usage().snapshot.clone().unwrap();
        assert_eq!(live.status, UsageStatus::Limited);
        assert_eq!(live.source, UsageSource::Live);
        assert_eq!(live.observed_at, t2);
        assert_eq!(state.owner, owner);
        assert!(state.schedule().in_flight(t2));
        assert!(app.automatic_account(&current).is_none());

        drop(app.update(held));

        let state = app.account_ui.account(&id).unwrap();
        assert_eq!(state.usage().snapshot.as_ref(), Some(&live), "{source:?}");
        assert_eq!(
            state.usage().identity.as_ref(),
            Some(&identity),
            "{source:?}"
        );
        assert!(state.usage().present);
        assert!(state.usage().failure.is_none());
        assert!(!state.schedule().in_flight(t2));
        assert!(!state.schedule().should_probe(
            Trigger::Tick,
            t2 + schedule::REFRESH_INTERVAL - 1,
            true,
        ));
        assert!(state.schedule().should_probe(
            Trigger::Tick,
            t2 + schedule::REFRESH_INTERVAL,
            true,
        ));
        assert!(app.automatic_account(&current).is_none(), "{source:?}");
    }
}

#[test]
fn delayed_inventory_cannot_hold_a_reset_released_by_newer_live_usage() {
    use serde_json::json;
    let cache_dir = tempfile::tempdir().unwrap();
    let scoped = json!({
        "rateLimitType":"seven_day_overage_included",
        "utilization":0.98
    });
    let reports = [
        (
            json!({
                "status":"allowed",
                "unifiedWindows":{
                    "seven_day":{"utilization":0.5},
                    "seven_day_overage_included":{"utilization":0.98}
                }
            }),
            0,
            false,
        ),
        (scoped.clone(), 1_000, false),
        (scoped, 1_000, true),
    ];

    for (report, account_age, inventory_usable) in reports {
        let mut app = context_inspector_test_app(false);
        app.account_ui.cache = Some(Cache::at(cache_dir.path()));
        let id = app.account_ui.add_managed_fixture(Provider::Claude, 1990);
        let recipe = recipe_on(&app, &id);
        let now = now_ms();
        let mut delayed = account::claude::parse_usage(
            &json!({"rate_limits":{
            "limits":[
                {"kind":"weekly_all","percent":50},
                {"kind":"weekly_scoped","scope":{"model":{"display_name":"Fable 5.1"}},"percent":0}
            ],
            "cedar_ember":{"eligible":true,"grants":[
                {"id":"fable","resets_left":2,"clears":["seven_day_overage_included"],
                 "usable_now":true,"use_requires_limit":false,
                 "percent_used":{"seven_day_overage_included":0}}
            ]}}}),
            now - 2_000,
        );
        assert!(!delayed.resets[0].is_available(unix_seconds(now)));
        let state = app.account_ui.account_mut(&id).unwrap();
        state.usage_for_test().snapshot = Some(delayed.clone());
        state.probe.set_inventory_time_for_test(delayed.observed_at);
        let ticket = state.start_probe(Trigger::Manual, now - 1_000);
        let identity = state.usage().identity.clone();
        delayed.observed_at = now - 1_000;
        if inventory_usable {
            delayed.resets[0].usable = true;
            delayed.resets[0].unused_limit_hold = None;
        }
        let live = LiveReport::Claude(account::claude::parse_rate_limit_event(&report).unwrap());
        drop(app.account_reported(Provider::Claude, &recipe, vec![(live, now)]));
        let current = app
            .account_ui
            .account(&id)
            .unwrap()
            .usage()
            .snapshot
            .as_ref()
            .unwrap();
        assert!(current.resets[0].is_available(unix_seconds(now)));
        assert!(app.account_ui.live_unsaved.remove(&id));

        drop(app.account_probed(ticket.answered(
            Outcome::Answered {
                identity,
                catalog: None,
                snapshot: Box::new(delayed),
            },
            false,
        )));
        let state = app.account_ui.account(&id).unwrap();
        assert!(app.account_ui.live_unsaved.contains(&id));
        assert_eq!(state.probe.inventory_observed_at(), Some(now - 1_000));
        let current = state.usage().snapshot.as_ref().unwrap();
        assert_eq!(current.observed_at, now - account_age);
        let fable = current
            .windows
            .iter()
            .find(|window| window.key == "weekly_scoped:Fable 5.1")
            .unwrap();
        assert_eq!(fable.used, 0.98);
        assert!(current.resets[0].is_available(unix_seconds(now)));
        if account_age != 0 {
            assert_eq!(current.status, UsageStatus::Warning);
        }
    }
}

fn assert_restored_inventory_admits_full_probe(inventory_observed_at: Option<Millis>) {
    for provider in [Provider::Claude, Provider::Codex] {
        let mut app = context_inspector_test_app(false);
        app.account_ui.set_registry(Registry::default());
        app.refresh_ui.focused = true;
        let id = Account::system(provider).id();
        let now = now_ms();
        app.account_ui.restore(vec![Restored {
            id: id.clone(),
            present: true,
            entry: Some(Entry {
                identity: Some(Identity {
                    email: Some("account@example.invalid".into()),
                    ..Identity::default()
                }),
                snapshot: UsageSnapshot::state(UsageStatus::Ok, "", now - 1_000),
                inventory_observed_at,
            }),
        }]);
        let state = app.account_ui.account(&id).unwrap();
        assert_eq!(
            state.probe.inventory_observed_at(),
            Some(inventory_observed_at.unwrap_or(0))
        );
        assert!(!state.schedule().should_probe(Trigger::Focus, now, true));
        let probe = app.probe_account(&id, Trigger::Focus, now);
        assert!(probe.is_some(), "{provider:?}");
        assert!(app.account_ui.pending_probe_is_forced_for_test(&id));
        drop(probe);
    }
}

#[test]
fn a_live_figure_cached_before_close_does_not_make_inventory_look_fresh() {
    assert_restored_inventory_admits_full_probe(Some(now_ms() - 2 * schedule::REFRESH_INTERVAL));
}

#[test]
fn restore_without_an_inventory_stamp_probes_in_full_on_first_focus() {
    assert_restored_inventory_admits_full_probe(None);
}

#[test]
fn a_refocused_window_adopts_shared_usage_without_starting_another_probe() {
    let mut app = context_inspector_test_app(false);
    app.account_ui.set_registry(Registry::default());
    app.refresh_ui.focused = false;
    let now = now_ms();
    let id = Account::system(Provider::Codex).id();
    let older = now - 2 * schedule::DISPLAY_STALE_AFTER;
    let cached_at = now - schedule::STALE_AFTER - 1_000;
    let state = app.account_ui.account_mut(&id).unwrap();
    state.usage_for_test().present = true;
    state.usage_for_test().snapshot = Some(UsageSnapshot::state(UsageStatus::Limited, "", older));
    state.probe.set_inventory_time_for_test(older);
    state.schedule_for_test().observe(older);
    assert!(state.schedule().should_probe(Trigger::Tick, now, true));
    assert!(app.accounts_surface_visible());

    app.refresh_ui.focused = true;
    drop(app.accounts_focus_changed(true, true));
    drop(app.update_account_ui(Action::Tick));
    assert!(app.account_ui.pending_probe_for_test(&id).is_none());

    drop(app.update_account_ui(Action::Located {
        generation: app.account_ui.discovery_generation,
        owners: app.account_ui.discovery_owners(),
        restored: vec![Restored {
            id: id.clone(),
            present: true,
            entry: Some(Entry {
                identity: Some(Identity {
                    email: Some("account@example.invalid".into()),
                    ..Identity::default()
                }),
                snapshot: UsageSnapshot::state(UsageStatus::Ok, "", cached_at),
                inventory_observed_at: Some(cached_at),
            }),
        }],
        installed: BTreeMap::from([(Provider::Codex, true)]),
    }));
    let state = app.account_ui.account(&id).unwrap();
    let reading = state.probe.snapshot().unwrap();
    assert_eq!(reading.observed_at, cached_at);
    assert_eq!(reading.status, UsageStatus::Ok);
    assert_eq!(reading.source, UsageSource::Cache);
    assert_eq!(state.probe.inventory_observed_at(), Some(cached_at));
    assert!(app.account_ui.pending_probe_for_test(&id).is_none());
    assert!(!app.account_ui.focus_discovery_pending);
}

#[test]
fn refocus_adopts_a_newer_login_or_sign_out_while_a_forced_probe_is_pending() {
    for provider in [Provider::Claude, Provider::Codex] {
        for signed_out in [false, true] {
            let mut app = context_inspector_test_app(false);
            app.account_ui.set_registry(Registry::default());
            let account = Account::system(provider);
            let id = account.id();
            let now = now_ms();
            let identity = |name| Identity {
                email: Some(format!("{name}@example.invalid")),
                ..Identity::default()
            };
            let quota = |observed_at, status, used| {
                let mut snapshot = UsageSnapshot::state(status, "", observed_at);
                snapshot.windows.push(UsageWindow {
                    key: "session".into(),
                    label: "Session".into(),
                    kind: account::WindowKind::Session,
                    used,
                    resets_at: None,
                    span_secs: None,
                    binding: false,
                });
                snapshot
            };
            let refocus = |app: &mut Cagents, identity, snapshot: UsageSnapshot| {
                app.refresh_ui.focused = true;
                drop(app.accounts_focus_changed(true, true));
                drop(app.update_account_ui(Action::Located {
                    generation: app.account_ui.discovery_generation,
                    owners: app.account_ui.discovery_owners(),
                    restored: vec![Restored {
                        id: id.clone(),
                        present: true,
                        entry: Some(Entry {
                            identity,
                            inventory_observed_at: Some(snapshot.observed_at),
                            snapshot,
                        }),
                    }],
                    installed: BTreeMap::from([(provider, true)]),
                }));
                app.refresh_ui.focused = false;
            };

            let login_a = identity("a");
            let original = quota(now - 6 * 60_000, UsageStatus::Ok, 0.5);
            refocus(&mut app, Some(login_a.clone()), original.clone());
            assert!(app.routing_account_available(&account));
            assert!(app.account_ui.pending_probe_for_test(&id).is_none());

            refocus(&mut app, None, quota(now - 10, UsageStatus::Ok, 0.2));
            let state = app.account_ui.account(&id).unwrap();
            assert_eq!(
                state.probe.snapshot().unwrap().observed_at,
                original.observed_at
            );
            assert_eq!(state.probe.identity(), Some(&login_a));
            assert!(state.probe.inventory_invalidated_for_test());
            assert!(!app.routing_account_available(&account));
            let forced = state.probe.pending_for_test().unwrap().clone();
            assert!(forced.force());

            let (expected_login, expected) = if signed_out {
                (None, UsageSnapshot::state(UsageStatus::NeedsLogin, "", now))
            } else {
                (Some(identity("b")), quota(now, UsageStatus::Limited, 1.0))
            };
            // The provider can report sign-out while still naming the old login.
            let reported_login = expected_login.clone().or_else(|| Some(login_a.clone()));
            refocus(&mut app, reported_login, expected.clone());
            let assert_adopted = |app: &Cagents| {
                let state = app.account_ui.account(&id).unwrap();
                let snapshot = state.probe.snapshot().unwrap();
                assert_eq!(state.probe.identity(), expected_login.as_ref());
                assert_eq!(snapshot.status, expected.status);
                assert_eq!(snapshot.observed_at, expected.observed_at);
                assert_eq!(snapshot.windows, expected.windows);
                assert_eq!(state.probe.inventory_observed_at(), Some(now));
                assert!(!state.probe.inventory_invalidated_for_test());
                assert_eq!(state.probe.has_fresh_cached_usage(now), !signed_out);
                assert!(!app.routing_account_available(&account));
            };
            assert_adopted(&app);

            drop(app.account_probed(forced.answered(
                Outcome::Answered {
                    identity: Some(login_a),
                    snapshot: Box::new(quota(now + 1, UsageStatus::Ok, 0.5)),
                    catalog: None,
                },
                false,
            )));
            assert_adopted(&app);
        }
    }
}

#[test]
fn a_fresh_restored_inventory_waits_for_its_schedule() {
    for provider in [Provider::Claude, Provider::Codex] {
        let mut app = context_inspector_test_app(false);
        app.account_ui.set_registry(Registry::default());
        app.refresh_ui.focused = true;
        let id = Account::system(provider).id();
        let now = now_ms();
        app.account_ui.restore(vec![Restored {
            id: id.clone(),
            present: true,
            entry: Some(Entry {
                identity: Some(Identity {
                    email: Some("account@example.invalid".into()),
                    ..Identity::default()
                }),
                snapshot: UsageSnapshot::state(UsageStatus::Ok, "", now - 1_000),
                inventory_observed_at: Some(now - 2_000),
            }),
        }]);
        let state = app.account_ui.account(&id).unwrap();
        assert_eq!(state.probe.inventory_observed_at(), Some(now - 2_000));
        assert!(
            app.probe_account(&id, Trigger::Focus, now).is_none(),
            "{provider:?}"
        );
    }
}

#[test]
fn probes_after_live_usage_accept_newer_readings_and_clock_rollback() {
    for clock_rolled_back in [false, true] {
        let mut app = context_inspector_test_app(false);
        let id = app.account_ui.add_managed_fixture(Provider::Claude, 1939);
        let recipe = recipe_on(&app, &id);
        let now = now_ms();
        let live_at = if clock_rolled_back {
            now + 10 * schedule::CLOCK_SLACK
        } else {
            now - 1_000
        };
        {
            let state = app.account_ui.account_mut(&id).unwrap();
            state.usage_for_test().snapshot =
                Some(UsageSnapshot::state(UsageStatus::Ok, "", live_at - 1));
            state.schedule_for_test().succeed(live_at - 1);
            state.start_probe(Trigger::Focus, now);
        }
        let rejection = LiveReport::Claude(
            account::claude::parse_rate_limit_event(&serde_json::json!({"status": "rejected"}))
                .unwrap(),
        );
        drop(app.account_reported(Provider::Claude, &recipe, vec![(rejection, live_at)]));
        let state = app.account_ui.account(&id).unwrap();
        assert_eq!(
            state.usage().snapshot.as_ref().unwrap().source,
            UsageSource::Live
        );
        assert_eq!(
            state.usage().snapshot.as_ref().unwrap().observed_at,
            live_at
        );
        let ticket = state.probe.pending_for_test().unwrap();
        let key = state.account.registry_key().unwrap();
        let mut identity = app.account_ui.registry.find(key).unwrap().identity();
        identity.plan = Some("fresh probe plan".into());
        let current = Account::system(Provider::Claude);
        app.account_ui
            .account_mut(&current.id())
            .unwrap()
            .usage_for_test()
            .snapshot = Some(UsageSnapshot::state(UsageStatus::Limited, "", now));
        app.account_ui
            .account_mut(&id)
            .unwrap()
            .usage_for_test()
            .failure = Some("previous failure".into());
        let fresh = account::claude::parse_usage(
            &serde_json::json!({
                "rate_limits": {"limits": [{"kind": "session", "percent": 30.0}]},
            }),
            now,
        );

        drop(
            app.update(Message::AccountUi(Action::ProbeFinished(ticket.answered(
                Outcome::Answered {
                    catalog: None,
                    identity: Some(identity.clone()),
                    snapshot: Box::new(fresh.clone()),
                },
                false,
            )))),
        );

        let state = app.account_ui.account(&id).unwrap();
        assert_eq!(
            state.usage().snapshot.as_ref(),
            Some(&fresh),
            "{clock_rolled_back}"
        );
        assert_eq!(state.usage().identity.as_ref(), Some(&identity));
        assert!(state.usage().present);
        assert!(state.usage().failure.is_none());
        assert!(!state.schedule().in_flight(now));
        assert_eq!(state.schedule().failures(), 0);
        assert!(!state.schedule().should_probe(
            Trigger::Tick,
            now + schedule::REFRESH_INTERVAL - 1,
            true,
        ));
        assert!(state.schedule().should_probe(
            Trigger::Tick,
            now + schedule::REFRESH_INTERVAL,
            true,
        ));
        assert_eq!(app.automatic_account(&current).unwrap().id(), id);
    }
}

#[derive(Clone, Copy, Debug)]
enum CollectedProbeCase {
    Delayed,
    DelayedPastSlackWithNewerCatalog,
    Newer,
    ClockRollback,
    SignedOut,
    MissingCatalog,
}

fn assert_collected_probe_pending<F: std::future::Future>(future: std::pin::Pin<&mut F>) {
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(future.poll(&mut context).is_pending());
}

async fn collected_quota_interleaving(provider: Provider, case: CollectedProbeCase) {
    use probe::collector_fixture::{Frames, held_outcome};
    use std::{cell::RefCell, collections::VecDeque};
    use tokio::sync::oneshot;

    let mut app = context_inspector_test_app(false);
    assert!(app.account_ui.cache.is_none());
    assert!(app.account_ui.store.is_none());
    let id = app.account_ui.add_managed_fixture(provider, 2017);
    let recipe = recipe_on(&app, &id);
    let account = app.account_ui.account(&id).unwrap().account.clone();
    let current = Account::system(provider);
    let now = now_ms();
    let delay = if matches!(case, CollectedProbeCase::DelayedPastSlackWithNewerCatalog) {
        schedule::CLOCK_SLACK + 1_000
    } else {
        1_000
    };
    let quota_at = if matches!(
        case,
        CollectedProbeCase::Newer | CollectedProbeCase::ClockRollback
    ) {
        now
    } else {
        now - delay
    };
    let live_at = match case {
        CollectedProbeCase::Newer => now - 1_000,
        CollectedProbeCase::ClockRollback => now + 10 * schedule::CLOCK_SLACK,
        _ => now,
    };
    let auth_at = now + 1_000;
    let models_at = auth_at + 1;
    let signed_out = matches!(case, CollectedProbeCase::SignedOut);
    let missing_catalog = matches!(case, CollectedProbeCase::MissingCatalog);
    let keep_live = matches!(
        case,
        CollectedProbeCase::Delayed
            | CollectedProbeCase::DelayedPastSlackWithNewerCatalog
            | CollectedProbeCase::MissingCatalog
    );
    app.account_ui
        .account_mut(&current.id())
        .unwrap()
        .usage_for_test()
        .snapshot = Some(UsageSnapshot::state(UsageStatus::Limited, "", now));
    let key = account.registry_key().unwrap();
    let mut identity = app.account_ui.registry.find(key).unwrap().identity();
    identity.plan = Some("retained plan".into());
    let email = identity.email.clone().unwrap();
    let quota = match provider {
        Provider::Claude => serde_json::json!({
            "subscription_type":"collected plan",
            "rate_limits":{"limits":[{"kind":"session","percent":20.0}]},
        }),
        Provider::Codex => serde_json::json!({
            "ordinaryUsageAllowed":true,
            "rateLimits":{"limitId":"codex","primary":{
                "usedPercent":20.0,"windowDurationMins":300}},
        }),
        _ => unreachable!("this fixture exercises the two real collectors"),
    };
    let previous = match provider {
        Provider::Claude => account::claude::parse_usage(&quota, quota_at - 1_000),
        Provider::Codex => account::codex::parse_rate_limits(&quota, quota_at - 1_000),
        _ => unreachable!(),
    };
    let (owner, ticket) = {
        let state = app.account_ui.account_mut(&id).unwrap();
        state.usage_for_test().identity = Some(identity.clone());
        state.usage_for_test().snapshot = Some(previous.clone());
        state.schedule_for_test().succeed(previous.observed_at);
        let ticket = state.start_probe(Trigger::Focus, quota_at);
        (state.owner, ticket)
    };
    assert_eq!(
        app.automatic_account(&current).unwrap().id(),
        id,
        "{case:?}"
    );
    let catalog = |observed_at, name: &str| Catalog {
        observed_at,
        models: vec![crate::chat::Model {
            id: name.into(),
            label: name.into(),
            reasoning: Vec::new(),
        }],
        default_model: None,
        reasoning_defaults: Default::default(),
    };
    let known_catalog = catalog(
        if matches!(case, CollectedProbeCase::DelayedPastSlackWithNewerCatalog) {
            models_at + 10
        } else {
            quota_at - 2
        },
        "fixture-known-model",
    );
    assert!(app.account_ui.take_catalog(
        provider,
        CatalogObservation {
            probed: true,
            ..known_catalog.clone().into()
        },
        now,
    ));
    let other_provider = if provider == Provider::Claude {
        Provider::Codex
    } else {
        Provider::Claude
    };
    let other_catalog = catalog(now, "fixture-unrelated-model");
    assert!(
        app.account_ui
            .take_catalog(other_provider, other_catalog.clone(), now)
    );
    let (frames, observations) = match provider {
        Provider::Claude => (
            Frames::Claude {
                initialize: serde_json::json!({"type":"control_response","response":{
                "subtype":"success","request_id":"cagents-usage-initialize",
                "response":{"models":if missing_catalog { serde_json::json!([]) } else {
                    serde_json::json!([{"value":"opus"}])
                }}}}),
                quota: serde_json::json!({"type":"control_response","response":{
                    "subtype":"success","request_id":"cagents-usage","response":quota}}),
                auth: serde_json::json!({"loggedIn":!signed_out,"email":email,
                    "subscriptionType":"collected auth plan"}),
            },
            vec![quota_at - 1, quota_at, auth_at],
        ),
        Provider::Codex => (
            Frames::Codex {
                quota: serde_json::json!({"id":3,"result":quota}),
                account: if signed_out {
                    serde_json::json!({"id":2,"result":{"account":null,"requiresOpenaiAuth":true}})
                } else {
                    serde_json::json!({"id":2,"result":{"account":{
                        "type":"chatgpt","email":email,"planType":"collected auth plan"},
                        "requiresOpenaiAuth":true}})
                },
                models: (!missing_catalog).then(|| {
                    serde_json::json!({"id":4,"result":{
                    "data":[{"model":"gpt-5"}]}})
                }),
            },
            if missing_catalog {
                vec![quota_at, auth_at]
            } else {
                vec![quota_at, auth_at, models_at]
            },
        ),
        _ => unreachable!(),
    };
    // Only actual matched collector observations consume this local clock.
    // No system/provider clock changes and no completion-time stamping.
    let clock = RefCell::new(VecDeque::from(observations));
    let (quota_seen, mut quota_observed) = oneshot::channel();
    let (nonquota_ready, nonquota_wait) = oneshot::channel();
    let (close_ready, close_wait) = oneshot::channel();
    let mut completion = Box::pin(held_outcome(
        account.clone(),
        frames,
        || {
            clock
                .borrow_mut()
                .pop_front()
                .expect("unexpected collector clock read")
        },
        quota_seen,
        nonquota_wait,
        close_wait,
    ));
    assert_collected_probe_pending(completion.as_mut());
    assert!(quota_observed.try_recv().is_ok());
    assert_eq!(
        clock.borrow().len(),
        if provider == Provider::Codex && !missing_catalog {
            2
        } else {
            1
        }
    );
    let rejection = match provider {
        Provider::Claude => LiveReport::Claude(
            account::claude::parse_rate_limit_event(
                &serde_json::json!({"status":"rejected","unifiedWindows":{
                "five_hour":{"utilization":1.0}}}),
            )
            .unwrap(),
        ),
        Provider::Codex => LiveReport::CodexLimits(
            account::codex::parse_update(&serde_json::json!({"rateLimits":{"limitId":"codex",
                "rateLimitReachedType":"fixture-exhausted",
                "primary":{"usedPercent":100.0,"windowDurationMins":300}}}))
            .unwrap(),
        ),
        _ => unreachable!(),
    };
    drop(app.account_reported(provider, &recipe, vec![(rejection, live_at)]));
    let state = app.account_ui.account(&id).unwrap();
    let live = state.usage().snapshot.clone().unwrap();
    assert_eq!(live.status, UsageStatus::Limited, "{case:?}");
    assert_eq!(live.source, UsageSource::Live);
    assert_eq!(live.observed_at, live_at);
    assert_eq!(state.owner, owner);
    assert!(state.schedule().in_flight(now));
    assert!(app.automatic_account(&current).is_none());

    nonquota_ready.send(()).unwrap();
    assert_collected_probe_pending(completion.as_mut());
    assert!(clock.borrow().is_empty());
    assert_eq!(
        app.account_ui
            .account(&id)
            .unwrap()
            .usage()
            .snapshot
            .as_ref(),
        Some(&live)
    );
    close_ready.send(()).unwrap();
    let outcome = completion.await.unwrap();
    let (produced_identity, produced_snapshot, produced_catalog) = match &outcome {
        Outcome::Answered {
            identity,
            snapshot,
            catalog,
        } => (
            identity.clone(),
            UsageSnapshot::clone(snapshot),
            catalog.clone(),
        ),
        _ => panic!("actual collector/finisher must build the answer"),
    };
    assert_eq!(produced_snapshot.source, UsageSource::Probe);
    assert_eq!(
        produced_snapshot.observed_at,
        if signed_out { auth_at } else { quota_at }
    );
    assert_eq!(
        produced_snapshot.status,
        if signed_out {
            UsageStatus::NeedsLogin
        } else {
            UsageStatus::Ok
        }
    );
    assert!(clock.borrow().is_empty());
    if signed_out {
        assert!(produced_identity.is_none());
    } else {
        assert_eq!(produced_identity.as_ref().unwrap().email, identity.email);
        assert!(!produced_snapshot.windows.is_empty());
    }
    if missing_catalog {
        assert!(produced_catalog.is_none());
    } else {
        let listed = produced_catalog.as_ref().unwrap();
        assert_eq!(
            listed.observed_at,
            if provider == Provider::Claude {
                quota_at - 1
            } else {
                models_at
            }
        );
        assert_eq!(
            listed.models[0].id,
            if provider == Provider::Claude {
                "opus"
            } else {
                "gpt-5"
            }
        );
    }
    // The Outcome is untouched: only the actual production finisher built
    // it. Returned UI/provider/cache Tasks remain unpolled.
    drop(app.update(Message::AccountUi(Action::ProbeFinished(
        ticket.answered(outcome, false),
    ))));
    let state = app.account_ui.account(&id).unwrap();
    assert_eq!(state.owner, owner);
    assert_eq!(state.account, account);
    assert!(state.usage().present);
    assert!(state.usage().failure.is_none());
    assert!(!state.schedule().in_flight(now));
    assert_eq!(state.schedule().failures(), 0);
    if keep_live {
        assert_eq!(state.usage().snapshot.as_ref(), Some(&live), "{case:?}");
        assert_eq!(state.usage().identity.as_ref(), Some(&identity));
        assert!(app.automatic_account(&current).is_none());
    } else {
        assert_eq!(
            state.usage().snapshot.as_ref(),
            Some(&produced_snapshot),
            "{case:?}"
        );
        assert_eq!(
            state.usage().identity.as_ref(),
            produced_identity.as_ref().or(Some(&identity))
        );
        if signed_out {
            assert!(app.automatic_account(&current).is_none());
        } else {
            assert_eq!(
                app.automatic_account(&current).unwrap().id(),
                id,
                "{case:?}"
            );
        }
    }
    let observed_at = if keep_live {
        live_at
    } else {
        produced_snapshot.observed_at
    };
    assert!(!state.schedule().should_probe(
        Trigger::Tick,
        observed_at + schedule::REFRESH_INTERVAL - 1,
        true
    ));
    assert!(state.schedule().should_probe(
        Trigger::Tick,
        observed_at + schedule::REFRESH_INTERVAL,
        true
    ));
    let expected_catalog = if missing_catalog
        || matches!(case, CollectedProbeCase::DelayedPastSlackWithNewerCatalog)
    {
        known_catalog
    } else {
        produced_catalog
            .expect("this case must publish its independently observed list")
            .catalog
    };
    assert_eq!(app.account_ui.catalog(provider), Some(&expected_catalog));
    assert_eq!(app.account_ui.catalog(other_provider), Some(&other_catalog));
}

#[tokio::test(flavor = "current_thread")]
async fn claude_collected_quota_does_not_rewind_newer_live_rejection() {
    for case in [
        CollectedProbeCase::Delayed,
        CollectedProbeCase::DelayedPastSlackWithNewerCatalog,
        CollectedProbeCase::Newer,
        CollectedProbeCase::ClockRollback,
        CollectedProbeCase::SignedOut,
        CollectedProbeCase::MissingCatalog,
    ] {
        collected_quota_interleaving(Provider::Claude, case).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn codex_collected_quota_does_not_rewind_newer_live_rejection() {
    for case in [
        CollectedProbeCase::Delayed,
        CollectedProbeCase::DelayedPastSlackWithNewerCatalog,
        CollectedProbeCase::Newer,
        CollectedProbeCase::ClockRollback,
        CollectedProbeCase::SignedOut,
        CollectedProbeCase::MissingCatalog,
    ] {
        collected_quota_interleaving(Provider::Codex, case).await;
    }
}

async fn collected_ticket_answer(
    app: &Cagents,
    id: &AccountId,
    quota_at: Millis,
    catalog_at: Millis,
) -> Outcome {
    use probe::collector_fixture::{Frames, held_outcome};
    use std::{cell::RefCell, collections::VecDeque};
    use tokio::sync::oneshot;

    let account = app.account_ui.account(id).unwrap().account.clone();
    let email = app
        .account_ui
        .registry
        .find(account.registry_key().unwrap())
        .unwrap()
        .identity()
        .email
        .unwrap();
    let (frames, observations) = match account.provider {
        Provider::Claude => (
            Frames::Claude {
                initialize: serde_json::json!({"type":"control_response","response":{
                "subtype":"success","request_id":"cagents-usage-initialize",
                "response":{"models":[{"value":"opus"}]}}}),
                quota: serde_json::json!({"type":"control_response","response":{
                "subtype":"success","request_id":"cagents-usage","response":{
                    "rate_limits":{"limits":[{"kind":"session","percent":20.0}]}}}}),
                auth: serde_json::json!({"loggedIn":true,"email":email.clone()}),
            },
            vec![catalog_at, quota_at, quota_at + 1],
        ),
        Provider::Codex => (
            Frames::Codex {
                quota: serde_json::json!({"id":3,"result":{"ordinaryUsageAllowed":true,
                "rateLimits":{"limitId":"codex","primary":{
                    "usedPercent":20.0,"windowDurationMins":300}}}}),
                account: serde_json::json!({"id":2,"result":{"account":{
                "type":"chatgpt","email":email.clone()},"requiresOpenaiAuth":true}}),
                models: Some(serde_json::json!({"id":4,"result":{
                "data":[{"model":"gpt-5"}]}})),
            },
            vec![quota_at, quota_at + 1, catalog_at],
        ),
        _ => unreachable!("the two scheduled CLI collectors"),
    };
    let clock = RefCell::new(VecDeque::from(observations));
    let (seen, mut observed) = oneshot::channel();
    let (ready, wait) = oneshot::channel();
    let (closed, close) = oneshot::channel();
    ready.send(()).unwrap();
    closed.send(()).unwrap();
    let outcome = held_outcome(
        account,
        frames,
        || {
            clock
                .borrow_mut()
                .pop_front()
                .expect("only matched observations read this clock")
        },
        seen,
        wait,
        close,
    )
    .await
    .unwrap();
    assert!(observed.try_recv().is_ok());
    assert!(clock.borrow().is_empty());
    let Outcome::Answered {
        identity,
        snapshot,
        catalog,
    } = &outcome
    else {
        panic!("the real collector and finisher must build the answer");
    };
    assert_eq!(
        identity.as_ref().unwrap().email.as_deref(),
        Some(email.as_str())
    );
    assert_eq!(snapshot.source, UsageSource::Probe);
    assert_eq!(snapshot.status, UsageStatus::Ok);
    assert_eq!(snapshot.observed_at, quota_at);
    assert!(!snapshot.windows.is_empty());
    assert_eq!(catalog.as_ref().unwrap().observed_at, catalog_at);
    outcome
}

async fn seed_ticket_account(app: &mut Cagents, id: &AccountId, now: Millis) {
    let Outcome::Answered {
        identity,
        snapshot,
        catalog,
    } = collected_ticket_answer(app, id, now, now - 1).await
    else {
        unreachable!()
    };
    let state = app.account_ui.account_mut(id).unwrap();
    state.usage_for_test().present = true;
    state.usage_for_test().identity = identity;
    state.schedule_for_test().succeed(snapshot.observed_at);
    state.usage_for_test().snapshot = Some(*snapshot);
    let provider = state.account.provider;
    app.account_ui.take_catalog(provider, catalog.unwrap(), now);
}

fn admit_actual_ticket(app: &mut Cagents, id: &AccountId, now: Millis) -> (u64, Request) {
    // This runs the actual gates and scheduling admission, but never polls
    // a provider, remote request, cache or process task.
    drop(
        app.probe_account(id, Trigger::Manual, now)
            .expect("actual probe admission"),
    );
    (
        app.account_ui.probe_owner(id).unwrap(),
        app.account_ui.pending_probe_for_test(id).unwrap(),
    )
}

type ProbeRowEffects = (
    AccountId,
    u64,
    Account,
    bool,
    Option<Identity>,
    Option<UsageSnapshot>,
    Schedule,
    Option<String>,
    Option<Trigger>,
    (Option<Identity>, Option<TerminalId>),
);
type ProbeReplyEffects = (
    Millis,
    Registry,
    BTreeMap<Provider, CatalogObservation>,
    Option<AccountId>,
    Vec<ProbeRowEffects>,
    (
        BTreeMap<AccountId, Identity>,
        BTreeSet<AccountId>,
        BTreeSet<AccountId>,
        BTreeSet<Provider>,
        bool,
    ),
);

fn probe_reply_effects(app: &Cagents) -> ProbeReplyEffects {
    let ui = &app.account_ui;
    (
        ui.now_ms,
        ui.registry.clone(),
        ui.catalogs.clone(),
        ui.popover.clone(),
        ui.accounts
            .iter()
            .map(|state| {
                (
                    state.id.clone(),
                    state.owner,
                    state.account.clone(),
                    state.usage().present,
                    state.usage().identity.clone(),
                    state.usage().snapshot.clone(),
                    state.schedule().clone(),
                    state.usage().failure.clone(),
                    state.queued,
                    (
                        state.probe.signing_in_from_for_test().cloned(),
                        state.sign_in_terminal,
                    ),
                )
            })
            .collect(),
        (
            ui.login_changes_reported.clone(),
            ui.login_changes_unconfirmed.clone(),
            ui.live_unsaved.clone(),
            ui.catalogs_unsaved.clone(),
            ui.saving_live,
        ),
    )
}

#[tokio::test(flavor = "current_thread")]
async fn expired_probe_replies_cannot_consume_a_successor_slot() {
    for provider in [Provider::Claude, Provider::Codex] {
        for completion in ["answered", "failed", "busy"] {
            let mut app = context_inspector_test_app(false);
            app.refresh_ui.focused = true;
            assert!(app.account_ui.cache.is_none() && app.account_ui.store.is_none());
            let id = app.account_ui.add_managed_fixture(provider, 1938001);
            let queued = app.account_ui.add_managed_fixture(provider, 1938002);
            let recipe = recipe_on(&app, &id);
            let now = now_ms();
            let first = now - schedule::IN_FLIGHT_LIMIT - 1;
            seed_ticket_account(&mut app, &id, first - 1_000).await;
            let current = Account::system(provider);
            app.account_ui
                .account_mut(&current.id())
                .unwrap()
                .usage_for_test()
                .snapshot = Some(UsageSnapshot::state(UsageStatus::Limited, "", now));
            let (owner, a) = admit_actual_ticket(&mut app, &id, first);
            // Rejected in-flight/busy admissions cannot replace a ticket.
            assert!(app.probe_account(&id, Trigger::Manual, first + 1).is_none());
            assert!(app.account_ui.pending_probe_for_test(&id).unwrap().same(&a));
            assert!(
                app.probe_account(&queued, Trigger::Manual, first + 1)
                    .is_none()
            );
            assert!(app.account_ui.pending_probe_for_test(&queued).is_none());
            let outcome = match completion {
                "answered" => collected_ticket_answer(&app, &id, first + 1, now + 10).await,
                "failed" => Outcome::Failed("original A failed".into()),
                "busy" => Outcome::Busy,
                _ => unreachable!(),
            };
            let old = Action::ProbeFinished(a.answered(outcome, false));
            let rejection = match provider {
                Provider::Claude => LiveReport::Claude(
                    account::claude::parse_rate_limit_event(
                        &serde_json::json!({"status":"rejected","unifiedWindows":{
                        "five_hour":{"utilization":1.0}}}),
                    )
                    .unwrap(),
                ),
                Provider::Codex => LiveReport::CodexLimits(
                    account::codex::parse_update(
                        &serde_json::json!({"rateLimits":{"limitId":"codex",
                        "rateLimitReachedType":"fixture-exhausted","primary":{
                            "usedPercent":100.0,"windowDurationMins":300}}}),
                    )
                    .unwrap(),
                ),
                _ => unreachable!(),
            };
            drop(app.account_reported(provider, &recipe, vec![(rejection, now - 1)]));
            assert!(app.automatic_account(&current).is_none());
            let (same_owner, b) = admit_actual_ticket(&mut app, &id, now);
            assert_eq!(same_owner, owner);
            let state = app.account_ui.account_mut(&id).unwrap();
            // A stale completion must not even refresh this login watch.
            state.schedule_for_test().await_login(now);
            state.probe.set_signing_in_from_for_test();
            state.sign_in_terminal = Some(TerminalId::new());
            state.usage_for_test().failure = Some("previous failure retained while B runs".into());
            app.account_ui.account_mut(&queued).unwrap().queued = Some(Trigger::Focus);
            let before = probe_reply_effects(&app);
            drop(app.update(Message::AccountUi(old.clone())));
            assert_eq!(
                probe_reply_effects(&app),
                before,
                "{provider:?} {completion}"
            );
            assert!(app.account_ui.pending_probe_for_test(&id).unwrap().same(&b));
            assert!(app.account_ui.pending_probe_for_test(&queued).is_none());
            assert!(app.automatic_account(&current).is_none());

            let outcome = collected_ticket_answer(&app, &id, now, now + 20).await;
            let expected = outcome.clone();
            let current_reply = Action::ProbeFinished(b.answered(outcome, false));
            drop(app.update(Message::AccountUi(current_reply.clone())));
            let Outcome::Answered {
                identity,
                snapshot,
                catalog,
            } = expected
            else {
                unreachable!()
            };
            let state = app.account_ui.account(&id).unwrap();
            assert_eq!(state.usage().snapshot.as_ref(), Some(&*snapshot));
            assert_eq!(state.usage().identity, identity);
            assert!(state.usage().failure.is_none());
            assert!(!state.schedule().in_flight(now));
            assert!(app.account_ui.pending_probe_for_test(&id).is_none());
            assert_eq!(app.account_ui.catalog(provider), catalog.as_deref());
            assert_eq!(app.automatic_account(&current).unwrap().id(), id);
            let queued_ticket = app.account_ui.pending_probe_for_test(&queued).unwrap();
            let settled = probe_reply_effects(&app);
            for duplicate in [old, current_reply] {
                drop(app.update(Message::AccountUi(duplicate)));
                assert_eq!(probe_reply_effects(&app), settled);
                assert!(
                    app.account_ui
                        .pending_probe_for_test(&queued)
                        .unwrap()
                        .same(&queued_ticket)
                );
            }
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn probe_completion_tickets_are_single_use_across_successor_and_owner_changes() {
    let mut app = context_inspector_test_app(false);
    app.refresh_ui.focused = true;
    let id = app.account_ui.add_managed_fixture(Provider::Codex, 1938003);
    let other = app
        .account_ui
        .add_managed_fixture(Provider::Claude, 1938004);
    let now = now_ms();
    let first = now - schedule::IN_FLIGHT_LIMIT - 1;
    seed_ticket_account(&mut app, &id, first - 1_000).await;
    seed_ticket_account(&mut app, &other, first - 1_000).await;
    let (owner, a) = admit_actual_ticket(&mut app, &id, first);
    let old = Action::ProbeFinished(a.answered(
        collected_ticket_answer(&app, &id, first + 1, first + 2).await,
        false,
    ));
    drop(app.update(Message::AccountUi(old.clone())));
    assert!(app.account_ui.pending_probe_for_test(&id).is_none());
    let settled = probe_reply_effects(&app);
    drop(app.update(Message::AccountUi(old.clone())));
    assert_eq!(probe_reply_effects(&app), settled);

    let (same_owner, b) = admit_actual_ticket(&mut app, &id, now);
    assert_eq!(same_owner, owner);
    let outcome = collected_ticket_answer(&app, &id, now, now + 1).await;
    let (_, c) = admit_actual_ticket(&mut app, &other, now);
    let current = probe_reply_effects(&app);
    drop(app.update(Message::AccountUi(old)));
    assert_eq!(probe_reply_effects(&app), current);
    assert!(app.account_ui.pending_probe_for_test(&id).unwrap().same(&b));
    assert!(
        app.account_ui
            .pending_probe_for_test(&other)
            .unwrap()
            .same(&c)
    );
    // Use the actual login lifecycle invalidation. A fresh admission on
    // the same home has a new owner and a new request identity.
    app.account_ui.account_mut(&id).unwrap().begin_sign_in(now);
    assert!(app.account_ui.pending_probe_for_test(&id).is_none());
    let (new_owner, d) = admit_actual_ticket(&mut app, &id, now);
    assert_ne!(new_owner, owner);
    let current = probe_reply_effects(&app);
    let rejected = Action::ProbeFinished(b.answered(outcome.clone(), false));
    drop(app.update(Message::AccountUi(rejected)));
    assert_eq!(probe_reply_effects(&app), current);
    assert!(app.account_ui.pending_probe_for_test(&id).unwrap().same(&d));
    let accepted = Action::ProbeFinished(d.answered(outcome, false));
    drop(app.update(Message::AccountUi(accepted.clone())));
    assert!(app.account_ui.pending_probe_for_test(&id).is_none());
    assert_eq!(
        app.account_ui
            .account(&id)
            .unwrap()
            .usage()
            .snapshot
            .as_ref()
            .unwrap()
            .observed_at,
        now
    );
    let settled = probe_reply_effects(&app);
    drop(app.update(Message::AccountUi(accepted)));
    assert_eq!(probe_reply_effects(&app), settled);
    assert!(
        app.account_ui
            .pending_probe_for_test(&other)
            .unwrap()
            .same(&c)
    );
}

fn quota_retention_frames(
    provider: Provider,
    quota: serde_json::Value,
) -> probe::collector_fixture::Frames {
    use probe::collector_fixture::Frames;
    match provider {
        Provider::Claude => Frames::Claude {
            initialize: serde_json::json!({"type":"control_response","response":{
                "subtype":"success","request_id":"cagents-usage-initialize",
                "response":{"models":[{"value":"opus"}]}}}),
            quota: serde_json::json!({"type":"control_response","response":{
                "subtype":"success","request_id":"cagents-usage","response":quota}}),
            auth: serde_json::json!({"loggedIn":true,"email":"system@fixture.invalid",
                "subscriptionType":"max"}),
        },
        Provider::Codex => Frames::Codex {
            quota: serde_json::json!({"id":3,"result":quota}),
            account: serde_json::json!({"id":2,"result":{"account":{
                "type":"chatgpt","email":"system@fixture.invalid","planType":"pro"},
                "requiresOpenaiAuth":true}}),
            models: Some(serde_json::json!({"id":4,"result":{"data":[{"model":"gpt-5"}]}})),
        },
        _ => unreachable!("the two scheduled quota providers"),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn sparse_quota_completions_retain_known_system_usage_and_recover_on_current_answer() {
    use probe::collector_fixture::held_completion;
    use std::{cell::RefCell, collections::VecDeque};
    use tokio::sync::oneshot;

    for provider in [Provider::Claude, Provider::Codex] {
        for case in ["known-unknown", "known-malformed", "empty-unknown"] {
            let known = case != "empty-unknown";
            let mut app = context_inspector_test_app(false);
            app.refresh_ui.focused = true;
            assert!(app.account_ui.cache.is_none() && app.account_ui.store.is_none());
            let exhausted = app.account_ui.add_managed_fixture(provider, 1938005);
            // This remains a SYSTEM row, with a literal synthetic host
            // path so routing checks never resolve the user's home.
            let system = Account {
                provider,
                home: account::AccountHome::SystemAt {
                    path: PathBuf::from(format!(
                        "/cagents-fixture/quota-retention/{}",
                        provider.executable()
                    )),
                },
            };
            let id = system.id();
            assert!(system.is_system());
            *app.account_ui.account_mut(&id).unwrap() = AccountState::new(system.clone());
            app.account_ui.registry.set_default(&system);
            app.account_ui.installed.insert(provider, true);
            assert!(
                !table::row_ids_for_test(&app.account_ui, provider).contains(&id),
                "an unobserved system account without an error stays hidden"
            );
            let now = now_ms();
            let first = now - schedule::MANUAL_DEBOUNCE - 1;
            let prior = now - schedule::STALE_AFTER - 1_000;
            app.account_ui
                .account_mut(&exhausted)
                .unwrap()
                .usage_for_test()
                .snapshot = Some(match provider {
                Provider::Claude => account::claude::parse_usage(
                    &serde_json::json!({
                        "rate_limits":{"limits":[{"kind":"session","percent":100.0}]},
                    }),
                    now,
                ),
                Provider::Codex => account::codex::parse_rate_limits(
                    &serde_json::json!({
                        "ordinaryUsageAllowed":false,"rateLimits":{"limitId":"codex",
                            "primary":{"usedPercent":100.0,"windowDurationMins":300}},
                    }),
                    now,
                ),
                _ => unreachable!(),
            });
            let current = app.account_ui.account(&exhausted).unwrap().account.clone();
            let valid = match provider {
                Provider::Claude => serde_json::json!({"subscription_type":"max",
                    "rate_limits_available":true,"rate_limits":{
                        "limits":[{"kind":"session","percent":20.0}],
                        "spend":{"enabled":true,"percent":25.0,
                            "used":{"amount_minor":250,"exponent":2,"currency":"USD"},
                            "limit":{"amount_minor":1000,"exponent":2,"currency":"USD"}}}}),
                Provider::Codex => serde_json::json!({"ordinaryUsageAllowed":true,
                    "rateLimits":{"limitId":"codex","planType":"pro",
                        "primary":{"usedPercent":20.0,"windowDurationMins":300},
                        "credits":{"hasCredits":true,"unlimited":false,"balance":"$12.34"}}}),
                _ => unreachable!(),
            };
            let malformed = match provider {
                Provider::Claude => serde_json::json!({"subscription_type":"unusable new plan",
                    "rate_limits":{"limits":[{"kind":"session","percent":"not a number"}],
                        "five_hour":{"utilization":"not a number"}}}),
                Provider::Codex => serde_json::json!({"rateLimits":{"limitId":"codex",
                    "planType":"unusable new plan","primary":{"usedPercent":"not a number"}}}),
                _ => unreachable!(),
            };
            // Seed and recovery also use actual collectors and the real
            // reducer. No Outcome::Failed/Answered is built in this test.
            for phase in [0, 1, 2].into_iter().filter(|phase| known || *phase != 0) {
                let admitted_at = match phase {
                    0 => prior - schedule::MANUAL_DEBOUNCE - 1,
                    1 => first,
                    _ => now_ms(),
                };
                let observed_at = match phase {
                    0 => prior,
                    1 => now - 200,
                    _ => admitted_at,
                };
                let quota = if phase != 1 {
                    valid.clone()
                } else if case == "known-malformed" {
                    malformed.clone()
                } else {
                    serde_json::json!({})
                };
                let (owner, ticket) = if phase == 2 {
                    assert!(table::row_ids_for_test(&app.account_ui, provider).contains(&id));
                    assert!(app.account_ui.pending_probe_for_test(&id).is_none());
                    assert!(
                        app.account_ui
                            .account(&id)
                            .unwrap()
                            .schedule()
                            .manual_ready(admitted_at)
                    );
                    // The row's real Refresh action admits recovery; its
                    // provider Task stays unpolled, as in the other phases.
                    drop(app.update(Message::AccountUi(Action::Refresh(id.clone()))));
                    app.settle_discovery_for_test();
                    (
                        app.account_ui.probe_owner(&id).unwrap(),
                        app.account_ui
                            .pending_probe_for_test(&id)
                            .expect("the visible row's Refresh admitted recovery"),
                    )
                } else {
                    admit_actual_ticket(&mut app, &id, admitted_at)
                };
                let state = app.account_ui.account(&id).unwrap();
                let retained = (
                    state.usage().snapshot.clone(),
                    state.usage().identity.clone(),
                    state.usage().present,
                );
                let waiting = probe_reply_effects(&app);
                let clock = RefCell::new(VecDeque::from(match provider {
                    Provider::Claude => vec![observed_at - 1, observed_at, observed_at + 1],
                    Provider::Codex => vec![observed_at, observed_at + 1, observed_at + 2],
                    _ => unreachable!(),
                }));
                let (seen, mut observed) = oneshot::channel();
                let (ready, wait) = oneshot::channel();
                let (closed, close) = oneshot::channel();
                let mut completion = Box::pin(held_completion(
                    system.clone(),
                    quota_retention_frames(provider, quota),
                    || {
                        clock
                            .borrow_mut()
                            .pop_front()
                            .expect("matched collector observation")
                    },
                    seen,
                    wait,
                    close,
                ));
                assert_collected_probe_pending(completion.as_mut());
                assert!(observed.try_recv().is_ok());
                assert_eq!(probe_reply_effects(&app), waiting);
                ready.send(()).unwrap();
                assert_collected_probe_pending(completion.as_mut());
                assert!(clock.borrow().is_empty());
                assert_eq!(probe_reply_effects(&app), waiting);
                closed.send(()).unwrap();
                let outcome = completion.await;
                let produced = outcome.clone();
                drop(app.update(Message::AccountUi(Action::ProbeFinished(
                    ticket.answered(outcome, false),
                ))));
                let finished = app.account_ui.now_ms;
                let state = app.account_ui.account(&id).unwrap();
                assert_eq!(state.account, system);
                assert_eq!(state.owner, owner);
                assert!(app.account_ui.pending_probe_for_test(&id).is_none());
                assert!(!state.schedule().in_flight(finished));
                assert!(
                    table::row_ids_for_test(&app.account_ui, provider).contains(&id),
                    "{provider:?} {case} phase {phase} keeps the system row discoverable"
                );
                assert_eq!(app.known_account(&id).as_ref(), Some(&system));
                assert_eq!(app.default_account(provider), system);
                assert!(
                    app.default_account_choices()
                        .iter()
                        .find(|(p, _)| *p == provider)
                        .unwrap()
                        .1
                        .iter()
                        .any(|choice| choice.id == id && choice.selected)
                );
                assert!(
                    app.automation_account_choices()
                        .iter()
                        .any(|choice| choice.id == id)
                );
                if phase == 1 {
                    let Outcome::Failed(account::observations::Failure { message, learned }) =
                        produced
                    else {
                        panic!("sparse/malformed quota must use the actual transient completion");
                    };
                    // The sign-in and models were read beside the quota.
                    let learned = learned.unwrap();
                    assert!(learned.identity.is_some() && learned.catalog.is_some());
                    assert!(!message.is_empty());
                    let (snapshot, identity, present) = retained;
                    assert_eq!(state.usage().snapshot, snapshot, "{provider:?} {case}");
                    // Figures on record keep the login they were read for.
                    let identity = if known { identity } else { learned.identity };
                    assert_eq!(state.usage().identity, identity, "{provider:?} {case}");
                    assert_eq!(state.usage().present, present, "{provider:?} {case}");
                    assert_eq!(state.usage().failure.as_deref(), Some(message.as_str()));
                    assert_eq!(state.schedule().failures(), 1);
                    assert!(!state.schedule().should_probe(
                        Trigger::Focus,
                        finished + schedule::BACKOFF_BASE - 1,
                        true
                    ));
                    assert!(state.schedule().should_probe(
                        Trigger::Focus,
                        finished + schedule::BACKOFF_BASE,
                        true
                    ));
                    assert!(state.schedule().manual_ready(finished));
                    assert_eq!(app.account_ui.catalog(provider), learned.catalog.as_deref());
                    assert!(app.automatic_account(&current).is_none());
                    if known {
                        let previous = state.usage().snapshot.as_ref().unwrap();
                        assert_eq!(previous.observed_at, prior);
                        assert!(!previous.windows.is_empty());
                        assert!(previous.plan.is_some() && previous.credits.is_some());
                        assert!(state.usage().identity.is_some() && state.usage().present);
                        assert!(app.account_ui.shown_in_switcher(state));
                        assert!(app.popup_accounts().any(|account| account.id == id));
                        assert!(
                            chip(state, "Fixture system", finished, AccountUsageDisplay::Left)
                                .usage_fraction
                                .is_some()
                        );
                    } else {
                        assert!(state.usage().snapshot.is_none() && !state.usage().present);
                    }
                } else {
                    let Outcome::Answered {
                        identity,
                        snapshot,
                        catalog,
                    } = produced
                    else {
                        panic!("current valid quota must recover through the real finisher");
                    };
                    assert_eq!(snapshot.status, UsageStatus::Ok);
                    assert_eq!(snapshot.source, UsageSource::Probe);
                    assert_eq!(snapshot.observed_at, observed_at);
                    assert!(!snapshot.windows.is_empty());
                    assert!(snapshot.plan.is_some() && snapshot.credits.is_some());
                    assert_eq!(state.usage().snapshot.as_ref(), Some(&*snapshot));
                    assert_eq!(state.usage().identity, identity);
                    assert!(state.usage().present && state.usage().failure.is_none());
                    assert_eq!(state.schedule().failures(), 0);
                    assert_eq!(app.account_ui.catalog(provider), catalog.as_deref());
                    assert!(app.account_ui.shown_in_switcher(state));
                    assert!(app.popup_accounts().any(|account| account.id == id));
                    assert_eq!(app.automatic_account(&current).unwrap().id(), id);
                }
            }
        }
    }
}

#[test]
fn figures_that_land_while_forecasting_are_forecast_again() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    app.account_ui.cache = Some(Cache::at(directory.path()));
    let id = app.account_ui.add_managed_fixture(Provider::Claude, 910);
    let recipe = recipe_on(&app, &id);
    let _ = app.update(Message::AccountUi(Action::OpenPane));
    assert!(app.account_ui.forecasting, "opening the pane forecasts");
    let _ = app.account_reported(
        Provider::Claude,
        &recipe,
        vec![(claude_report(0.43), now_ms())],
    );
    assert!(
        app.account_ui.forecast_again,
        "a reading during a round asks for another"
    );
    let _ = app.update(Message::AccountUi(Action::Forecasted(Arc::default())));
    assert!(app.account_ui.forecasting && !app.account_ui.forecast_again);
    let _ = app.update(Message::AccountUi(Action::Forecasted(Arc::default())));
    assert!(!app.account_ui.forecasting);
    // With no round in flight, a reading starts one.
    let _ = app.account_reported(
        Provider::Claude,
        &recipe,
        vec![(claude_report(0.5), now_ms())],
    );
    assert!(app.account_ui.forecasting);
}

/// The account choice of a composer says where each account is heading, which
/// is worked out only while it is open.
#[test]
fn an_open_account_choice_is_forecast() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    app.account_ui.cache = Some(Cache::at(directory.path()));
    let id = app.account_ui.add_managed_fixture(Provider::Claude, 911);
    let unread = app.account_ui.add_managed_fixture(Provider::Claude, 912);
    app.account_ui.set_session_usage_fixture(&id, Some(0.4));
    let recipe = recipe_on(&app, &id);
    let card = crate::app::chat_ui::tests::draft_chat_for_provider(&mut app, Provider::Claude);
    let _ = app.refresh_forecasts();
    assert!(!app.account_ui.forecasting, "nothing shows a forecast");
    let Some(CardRuntime::Chat(runtime)) = app.cards.get(&card) else {
        unreachable!("a draft is a chat");
    };
    let target = runtime.target;
    let _ = app.update(Message::ChatUi(crate::app::chat_ui::Action::AccountPicker(
        target, true,
    )));
    assert!(app.account_ui.forecasting);

    let snapshot = app.account_ui.snapshot_for_test(&id).unwrap();
    let session = &snapshot.windows[0];
    let observed_at = snapshot.window_observed_at(session) / 1_000;
    let resets_at = session.resets_at.unwrap() as u64;
    let mut forecasts = forecast::Forecasts::default();
    forecasts.accounts.insert(
        id.clone(),
        forecast::AccountForecast {
            weekly: None,
            session: Some(WindowForecast {
                kind: WindowKind::Session,
                left: f64::from(session.left()),
                observed_at,
                resets_at: Some(resets_at),
                period: 5 * 3_600,
                pace: cagents_ui_accounts::forecast::Pace::Rough(0.2),
                verdict: cagents_ui_accounts::forecast::Verdict::RunsOut {
                    at: observed_at + 1_800,
                    earliest: observed_at + 1_800,
                    latest: None,
                    resets_at: Some(resets_at),
                },
            }),
            chart: None,
        },
    );
    let _ = app.update(Message::AccountUi(Action::Forecasted(Arc::new(forecasts))));
    let choices = app
        .chat_accounts(Provider::Claude, &recipe)
        .unwrap()
        .choices;
    let choice = |id: &AccountId| choices.iter().find(|choice| choice.id == id).unwrap();
    let outlook = choice(&id).outlook().unwrap();
    assert!(outlook.runs_out.unwrap().starts_with("out in "));
    assert_eq!(choice(&id).unread, None);
    // One nothing is known of says why its ring is empty.
    assert_eq!(choice(&unread).usage_fraction, None);
    assert!(choice(&unread).unread.is_some());
    assert_eq!(choice(&unread).outlook(), None);
    let selected = app
        .chat_accounts(Provider::Claude, &recipe_on(&app, &unread))
        .unwrap();
    assert_eq!(selected.choices.current_unread(), choice(&unread).unread);
    assert_eq!(choices.current_unread(), None);

    // A weekly figure leads, but the session can run out long before it.
    let usage = app.account_ui.account_mut(&id).unwrap().usage_for_test();
    let reading = usage.snapshot.as_mut().unwrap();
    reading.windows.push(UsageWindow {
        key: "weekly".into(),
        kind: WindowKind::Weekly,
        label: "Weekly".into(),
        used: 0.1,
        resets_at: Some((observed_at + 5 * 86_400) as i64),
        span_secs: Some(7 * 86_400),
        binding: false,
    });
    let accounts = app.chat_accounts(Provider::Claude, &recipe).unwrap();
    let row = accounts.choices.iter().find(|row| row.id == &id).unwrap();
    assert!(row.detail.contains("Weekly"));
    assert_eq!(row.shorter.unwrap().figure(), "5-hour: 60% left");
    assert!(row.outlook().unwrap().shorter);

    // Never put the previous forecast beside a new figure, even when two
    // readings arrived in the same second.
    let usage = app.account_ui.account_mut(&id).unwrap().usage_for_test();
    usage.snapshot.as_mut().unwrap().windows[0].used = 0.05;
    let accounts = app.chat_accounts(Provider::Claude, &recipe).unwrap();
    let row = accounts.choices.iter().find(|row| row.id == &id).unwrap();
    assert_eq!(row.outlook(), None);
}

fn claude_report(used: f64) -> LiveReport {
    LiveReport::Claude(
        account::claude::parse_rate_limit_event(&serde_json::json!({
            "status": "allowed",
            "unifiedWindows": {"five_hour": {"utilization": used, "resetsAt": 1_790_119_800}},
        }))
        .unwrap(),
    )
}

/// A conversation launched on `account`, as its recipe records it.
fn recipe_on(app: &Cagents, account: &AccountId) -> LaunchRecipe {
    let state = app.account_ui.account(account).unwrap();
    let mut recipe = LaunchRecipe {
        unset_environment: Default::default(),
        program: state.account.provider.executable().into(),
        arguments: Vec::new(),
        working_directory: PathBuf::from("/w"),
        environment: BTreeMap::new(),
    };
    if let Some((variable, home)) = state.account.probe_environment() {
        recipe
            .environment
            .insert(variable.into(), home.display().to_string());
    }
    recipe
}

#[test]
fn model_catalog_clock_rollback_preserves_newer_current_observations() {
    let now: Millis = 1_000_000;
    let catalog = |observed_at, id: &str| Catalog {
        observed_at,
        models: vec![crate::chat::Model {
            id: id.into(),
            label: id.into(),
            reasoning: Vec::new(),
        }],
        default_model: None,
        reasoning_defaults: Default::default(),
    };
    for provider in [Provider::Claude, Provider::Codex, Provider::Omp] {
        let mut state = State::default();
        assert!(state.take_catalog(provider, catalog(now - 1, "newer"), now));
        assert!(!state.take_catalog(
            provider,
            catalog(now - schedule::CLOCK_SLACK - 2, "delayed"),
            now,
        ));
        assert_eq!(state.catalog(provider).unwrap().models[0].id, "newer");

        assert!(state.take_catalog(
            provider,
            catalog(now + schedule::CLOCK_SLACK, "within-slack"),
            now,
        ));
        assert!(!state.take_catalog(provider, catalog(now, "older"), now));
        assert_eq!(
            state.catalog(provider).unwrap().models[0].id,
            "within-slack"
        );

        assert!(state.take_catalog(
            provider,
            catalog(now + schedule::CLOCK_SLACK + 1, "pre-rollback"),
            now,
        ));
        assert!(state.take_catalog(provider, catalog(now, "current"), now));
        assert_eq!(state.catalog(provider).unwrap().models[0].id, "current");
    }
}

#[test]
fn model_catalog_clock_rollback_recovers_through_each_admitted_source() {
    let model = |id: &str| crate::chat::Model {
        id: id.into(),
        label: id.into(),
        reasoning: Vec::new(),
    };
    let catalog = |observed_at, id: &str| Catalog {
        observed_at,
        models: vec![model(id)],
        default_model: None,
        reasoning_defaults: Default::default(),
    };
    for provider in [Provider::Claude, Provider::Codex] {
        for source in ["loaded", "probe", "live"] {
            let mut app = context_inspector_test_app(false);
            assert!(app.account_ui.cache.is_none());
            assert!(app.account_ui.store.is_none());
            let id = app.account_ui.add_managed_fixture(provider, 1938);
            let now = now_ms();
            let before_rollback = now + 10 * schedule::CLOCK_SLACK;
            // The window's last event still belongs to the old clock;
            // every actual callback must supply its own fresh event time.
            app.account_ui.now_ms = before_rollback;
            assert!(app.account_ui.take_catalog(
                provider,
                catalog(before_rollback, "pre-rollback"),
                before_rollback,
            ));

            let task = match source {
                "loaded" => app.update(Message::AccountUi(Action::Loaded(Box::new(Loaded {
                    generation: app.account_ui.discovery_generation,
                    registry: Ok(app.account_ui.registry.clone()),
                    restored: Vec::new(),
                    catalogs: BTreeMap::from([(provider, catalog(now, "current").into())]),
                    account_catalogs: BTreeMap::new(),
                    installed: BTreeMap::new(),
                    provisional: false,
                })))),
                "probe" => {
                    let ticket = app
                        .account_ui
                        .begin_probe_for_test(&id, Trigger::Focus, now);
                    app.update(Message::AccountUi(Action::ProbeFinished(ticket.answered(
                        Outcome::Answered {
                            identity: None,
                            snapshot: Box::new(UsageSnapshot::state(
                                UsageStatus::Ok,
                                "probe after clock rollback",
                                now,
                            )),
                            catalog: Some(catalog(now, "current").into()),
                        },
                        false,
                    ))))
                }
                "live" => app.observe_listed_models(provider, vec![model("current")], None),
                _ => unreachable!(),
            };
            // Apply the actual reducers, but never poll a provider, cache,
            // registry or other asynchronous effect in this fixture.
            drop(task);
            assert_eq!(
                app.account_ui.catalog(provider).unwrap().models[0].id,
                "current",
                "{provider:?} {source}"
            );
        }
    }
}

#[test]
fn a_new_acp_conversation_keeps_other_models_reasoning_in_the_draft_catalog() {
    let directory = tempfile::tempdir().unwrap();
    let cache = Cache::at(directory.path());
    let mut app = context_inspector_test_app(false);
    app.account_ui.cache = Some(cache.clone());
    let provider = Provider::Muse;
    let spark = |levels: &[&str]| crate::chat::Model {
        id: "spark".into(),
        label: "Spark".into(),
        reasoning: levels.iter().map(|level| (*level).into()).collect(),
    };
    let wonder = crate::chat::Model {
        id: "wonder".into(),
        label: "Wonder".into(),
        reasoning: Vec::new(),
    };
    let snapshot = |spark, reported: &str, observed_at| crate::chat::Snapshot {
        models: vec![spark, wonder.clone()],
        reasoning_observed_at: Some(BTreeMap::from([(reported.into(), observed_at)]).into()),
        ..Default::default()
    };

    let _ = app.observe_chat_catalog(provider, &snapshot(spark(&["xhigh"]), "spark", 10));
    let _ = app.observe_chat_catalog(provider, &snapshot(spark(&[]), "wonder", 20));
    let draft_catalog = app.account_ui.catalog(provider).unwrap().clone();
    assert_eq!(draft_catalog.models, [spark(&["xhigh"]), wonder.clone()]);

    let pending = app.account_ui.take_live_catalogs();
    store_live(&cache, Vec::new(), pending);
    assert_eq!(cache.catalogs(now_ms())[&provider], draft_catalog);

    let _ = app.observe_chat_catalog(provider, &snapshot(spark(&[]), "spark", 30));
    assert_eq!(
        app.account_ui.catalog(provider).unwrap().models,
        [spark(&[]), wonder.clone()]
    );
}

/// The models each provider lists come from the cache at startup, from
/// probes and from running conversations; the newest list wins, and one a
/// conversation listed reaches other windows through the cache.
#[test]
fn listed_models_are_kept_newest_first_and_shared() {
    let directory = tempfile::tempdir().unwrap();
    let cache = Cache::at(directory.path());
    let mut app = context_inspector_test_app(false);
    app.account_ui.cache = Some(cache.clone());
    let managed = app.account_ui.add_managed_fixture(Provider::Codex, 3);
    let model = |id: &str| crate::chat::Model {
        id: id.into(),
        label: id.into(),
        reasoning: Vec::new(),
    };
    let catalog = |observed_at, id: &str| Catalog {
        models: vec![model(id)],
        observed_at,
        default_model: None,
        reasoning_defaults: Default::default(),
    };
    let now = now_ms();
    let _ = app.update(Message::AccountUi(Action::Loaded(Box::new(Loaded {
        generation: app.account_ui.discovery_generation,
        registry: Ok(app.account_ui.registry.clone()),
        restored: Vec::new(),
        catalogs: BTreeMap::from([(Provider::Codex, catalog(now - 10_000, "cached").into())]),
        account_catalogs: BTreeMap::new(),
        installed: BTreeMap::new(),
        provisional: false,
    }))));
    let listed = |app: &Cagents, provider| {
        app.account_ui
            .catalog(provider)
            .map(|catalog| catalog.models[0].id.clone())
    };
    assert_eq!(listed(&app, Provider::Codex).as_deref(), Some("cached"));

    // A probe's list replaces an older one, and is not written again:
    // the probe cached it.
    let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "ok", now - 5_000);
    snapshot.source = UsageSource::Probe;
    let ticket = app
        .account_ui
        .begin_probe_for_test(&managed, Trigger::Focus, now_ms());
    let _ = app.update(Message::AccountUi(Action::ProbeFinished(ticket.answered(
        Outcome::Answered {
            identity: None,
            snapshot: Box::new(snapshot.clone()),
            catalog: Some(catalog(now - 5_000, "probed").into()),
        },
        false,
    ))));
    assert_eq!(listed(&app, Provider::Codex).as_deref(), Some("probed"));
    assert!(app.account_ui.catalogs_unsaved.is_empty());
    // An older list, from another window's cache, does not rewind it.
    assert!(
        !app.account_ui
            .take_catalog(Provider::Codex, catalog(1, "older"), now)
    );

    // A conversation's list is newer still, and is queued for the cache.
    let _ = app.observe_listed_models(Provider::Omp, Vec::new(), None);
    assert!(app.account_ui.catalog(Provider::Omp).is_none(), "no list");
    let _ = app.observe_listed_models(Provider::Codex, vec![model("live")], None);
    assert_eq!(listed(&app, Provider::Codex).as_deref(), Some("live"));
    assert!(app.account_ui.saving_live);
    let catalogs = app.account_ui.take_live_catalogs();
    assert!(app.account_ui.catalogs_unsaved.is_empty());
    store_live(&cache, Vec::new(), catalogs);
    assert_eq!(
        cache.catalogs(now_ms())[&Provider::Codex].models,
        [model("live")]
    );
}

/// A Claude report about one model's allowance is not an answer from the
/// account: it neither renews the reading nor ends a sign-in watch while
/// the account still reads as signed out. An account-wide report does.
#[test]
fn a_claude_model_only_report_does_not_end_a_sign_in_watch() {
    let mut app = context_inspector_test_app(false);
    let managed = app.account_ui.add_managed_fixture(Provider::Claude, 7);
    let recipe = recipe_on(&app, &managed);
    let now = now_ms();
    let observed_at = now - 1_000;
    let state = app.account_ui.account_mut(&managed).unwrap();
    state.usage_for_test().snapshot = Some(UsageSnapshot::state(
        UsageStatus::NeedsLogin,
        "",
        observed_at,
    ));
    state.schedule_for_test().await_login(now);

    let fable = LiveReport::Claude(
        account::claude::parse_rate_limit_event(&serde_json::json!({
            "status": "rejected", "rateLimitType": "seven_day_overage_included",
            "utilization": 1.0, "resetsAt": 1_893_456_000_i64,
        }))
        .unwrap(),
    );
    let _ = app.account_reported(Provider::Claude, &recipe, vec![(fable, now)]);
    let state = app.account_ui.account(&managed).unwrap();
    let snapshot = state.usage().snapshot.as_ref().unwrap();
    assert_eq!(snapshot.status, UsageStatus::NeedsLogin);
    assert_eq!(snapshot.observed_at, observed_at);
    assert!(state.schedule().awaiting_login(now));

    let _ = app.account_reported(Provider::Claude, &recipe, vec![(claude_report(0.2), now)]);
    let state = app.account_ui.account(&managed).unwrap();
    assert_eq!(
        state.usage().snapshot.as_ref().unwrap().status,
        UsageStatus::Ok
    );
    assert!(!state.schedule().awaiting_login(now));
}

#[test]
fn live_codex_percentages_do_not_postpone_a_due_permission_probe() {
    for (allowed, used) in [(true, 100), (false, 10)] {
        for limit_id in ["codex", "codex_bengalfox"] {
            let mut app = context_inspector_test_app(false);
            let managed = app.account_ui.add_managed_fixture(Provider::Codex, 7);
            let recipe = recipe_on(&app, &managed);
            let now = now_ms();
            let observed_at = now - schedule::DISPLAY_STALE_AFTER - 1;
            let probed = account::codex::parse_rate_limits(
                &serde_json::json!({"ordinaryUsageAllowed": allowed, "rateLimits": {
                    "primary": {"usedPercent": used, "windowDurationMins": 300},
                }}),
                observed_at,
            );
            let state = app.account_ui.account_mut(&managed).unwrap();
            state.usage_for_test().snapshot = Some(probed);
            state.schedule_for_test().succeed(observed_at);
            let update = account::codex::parse_update(&serde_json::json!({"rateLimits": {
                "limitId": limit_id,
                "primary": {"usedPercent": used, "windowDurationMins": 300},
            }}))
            .unwrap();
            let _ = app.account_reported(
                Provider::Codex,
                &recipe,
                vec![(LiveReport::CodexLimits(update), now)],
            );
            let state = app.account_ui.account(&managed).unwrap();
            assert_eq!(
                state.usage().snapshot.as_ref().unwrap().observed_at,
                observed_at
            );
            assert!(state.schedule().should_probe(Trigger::Tick, now, true));
            assert!(state.schedule().should_probe(Trigger::Focus, now, true));
        }
    }
}

/// Figures a running conversation reports refine the reading of the
/// account its launch points at, count as a probe - a focused window's
/// tick asks every other account that is due, but not that one - and
/// reach other windows through the cache.
#[test]
fn a_conversations_live_figures_refresh_its_account_and_reach_the_cache() {
    let directory = tempfile::tempdir().unwrap();
    let cache = Cache::at(directory.path());
    let mut app = context_inspector_test_app(false);
    app.account_ui.cache = Some(cache.clone());
    app.refresh_ui.focused = true;
    let managed = app.account_ui.add_managed_fixture(Provider::Claude, 7);
    let system = Account::system(Provider::Claude).id();
    let recipe = recipe_on(&app, &managed);
    let now = now_ms();

    // Streamed windows alone are not a reading: the account without one
    // waits for its probe, and nothing is queued for the cache.
    let _ = app.account_reported(Provider::Claude, &recipe, vec![(claude_report(0.2), now)]);
    let state = app.account_ui.account(&managed).unwrap();
    assert!(state.usage().snapshot.is_none());
    assert!(app.account_ui.live_unsaved.is_empty());

    // A probe long enough ago that the account is due again.
    let mut probed =
        UsageSnapshot::state(UsageStatus::Ok, "", now - 2 * schedule::REFRESH_INTERVAL);
    probed.detail = None;
    probed.plan = Some("max".into());
    let ticket = app
        .account_ui
        .begin_probe_for_test(&managed, Trigger::Focus, now_ms());
    let _ = app.update(Message::AccountUi(Action::ProbeFinished(ticket.answered(
        Outcome::Answered {
            catalog: None,
            identity: None,
            snapshot: Box::new(probed),
        },
        false,
    ))));
    let _ = app.account_reported(Provider::Claude, &recipe, vec![(claude_report(0.43), now)]);
    let state = app.account_ui.account(&managed).unwrap();
    let snapshot = state.usage().snapshot.clone().unwrap();
    assert_eq!(snapshot.source, UsageSource::Live);
    assert_eq!(snapshot.observed_at, now);
    assert!((snapshot.windows[0].used - 0.43).abs() < 1e-6);
    assert_eq!(
        snapshot.plan.as_deref(),
        Some("max"),
        "the probe's plan is kept"
    );
    assert!(
        app.account_ui
            .account(&system)
            .unwrap()
            .usage()
            .snapshot
            .is_none()
    );
    let _ = app.update(Message::AccountUi(Action::Tick));
    let in_flight = |app: &Cagents, id: &AccountId| {
        app.account_ui
            .account(id)
            .unwrap()
            .schedule()
            .in_flight(now_ms())
    };
    assert!(in_flight(&app, &system), "a due account is probed");
    assert!(!in_flight(&app, &managed), "a reported one is not");

    // A report older than what the account shows does not rewind it.
    let _ = app.account_reported(
        Provider::Claude,
        &recipe,
        vec![(claude_report(0.9), now - 1_000)],
    );
    let state = app.account_ui.account(&managed).unwrap();
    assert!((state.usage().snapshot.as_ref().unwrap().windows[0].used - 0.43).abs() < 1e-6);

    // The write is coalesced: queued once, written when it comes due.
    let _ = app.account_reported(
        Provider::Claude,
        &recipe,
        vec![(claude_report(0.5), now + 1)],
    );
    assert!(app.account_ui.saving_live);
    assert_eq!(app.account_ui.live_unsaved.len(), 1);
    let entries = app.account_ui.take_live_entries();
    assert!(app.account_ui.live_unsaved.is_empty());
    store_live(&cache, entries, Vec::new());
    let key = app
        .account_ui
        .account(&managed)
        .unwrap()
        .account
        .cache_key()
        .unwrap();
    let cached = cache.load(now_ms()).remove(&key).unwrap();
    assert!((cached.snapshot.windows[0].used - 0.5).abs() < 1e-6);
    assert_eq!(cached.snapshot.observed_at, now + 1);
    assert_eq!(
        cached.inventory_observed_at,
        Some(now - 2 * schedule::REFRESH_INTERVAL)
    );
}

/// The startup load does not wait on the shell: an account whose CLI only
/// the shell's `PATH` finds is taken as absent at first, and gets its
/// cached figures once the shell answers - unless a probe answered in
/// between, which knows better.
#[test]
fn an_account_found_on_the_shells_path_gets_its_cached_figures_late() {
    let mut app = context_inspector_test_app(false);
    let claude = Account::system(Provider::Claude).id();
    let codex = Account::system(Provider::Codex).id();
    let now = now_ms();
    let cached = |used| Entry {
        identity: Some(Identity {
            email: Some("account@example.invalid".into()),
            ..Identity::default()
        }),
        inventory_observed_at: Some(now),
        snapshot: UsageSnapshot {
            resets: Vec::new(),
            windows: vec![UsageWindow {
                key: "five_hour".into(),
                kind: WindowKind::Session,
                label: "Session".into(),
                used,
                resets_at: None,
                span_secs: None,
                binding: false,
            }],
            credits: None,
            status: UsageStatus::Ok,
            ordinary_usage_allowed: None,
            observed_at: now,
            source: UsageSource::Probe,
            plan: None,
            codex_partial_observations: Default::default(),
            codex_plan_observed_at: None,
            plan_display_name: None,
            rate_limit_tier: None,
            detail: None,
            resets_unread: None,
            key_setting: None,
            off_plan: false,
            shell_key: None,
        },
    };
    let judged = |present| {
        vec![
            Restored {
                id: claude.clone(),
                present,
                entry: Some(cached(0.3)),
            },
            Restored {
                id: codex.clone(),
                present,
                entry: Some(cached(0.3)),
            },
        ]
    };
    let _ = app.update(Message::AccountUi(Action::Loaded(Box::new(Loaded {
        generation: app.account_ui.discovery_generation,
        registry: Ok(Registry::default()),
        restored: judged(false),
        catalogs: BTreeMap::new(),
        account_catalogs: BTreeMap::new(),
        installed: BTreeMap::new(),
        provisional: true,
    }))));
    for id in [&claude, &codex] {
        let state = app.account_ui.account(id).unwrap();
        assert!(state.usage().snapshot.is_none());
    }

    let mut probed = cached(0.8).snapshot;
    probed.observed_at = now + 1;
    let ticket = app
        .account_ui
        .begin_probe_for_test(&codex, Trigger::Focus, now_ms());
    let _ = app.update(Message::AccountUi(Action::ProbeFinished(ticket.answered(
        Outcome::Answered {
            catalog: None,
            identity: None,
            snapshot: Box::new(probed.clone()),
        },
        false,
    ))));
    let _ = app.update(Message::AccountUi(Action::Located {
        generation: app.account_ui.discovery_generation,
        owners: app.account_ui.discovery_owners(),
        restored: judged(true),
        installed: BTreeMap::new(),
    }));
    let state = app.account_ui.account(&claude).unwrap();
    assert!(state.usage().present);
    let restored = state.usage().snapshot.as_ref().unwrap();
    assert_eq!(restored.source, UsageSource::Cache);
    assert!((restored.windows[0].used - 0.3).abs() < 1e-6);
    assert_eq!(
        app.account_ui
            .account(&codex)
            .unwrap()
            .usage()
            .snapshot
            .as_ref(),
        Some(&probed)
    );
}

/// A CLI this process's own `PATH` misses may still be on the shell's, so
/// it isn't missing until the shell's `PATH` answers (#4377).
#[test]
fn a_cli_is_missing_only_once_the_shells_path_answers() {
    let mut app = context_inspector_test_app(false);
    let absent = BTreeMap::from([(Provider::Codex, false)]);
    let _ = app.update(Message::AccountUi(Action::Loaded(Box::new(Loaded {
        generation: app.account_ui.discovery_generation,
        registry: Ok(Registry::default()),
        restored: Vec::new(),
        catalogs: BTreeMap::new(),
        account_catalogs: BTreeMap::new(),
        installed: absent.clone(),
        provisional: true,
    }))));
    assert!(!app.account_ui.cli_missing(Provider::Codex));
    let _ = app.update(Message::AccountUi(Action::Located {
        generation: app.account_ui.discovery_generation,
        owners: app.account_ui.discovery_owners(),
        restored: Vec::new(),
        installed: absent,
    }));
    assert!(app.account_ui.cli_missing(Provider::Codex));
    assert!(!app.account_ui.cli_missing(Provider::Claude));
}

/// A CLI the interface's own `PATH` found but the shell's does not is
/// not there to ask after all, and a popover open on it closes.
#[test]
fn an_account_the_shells_path_rules_out_loses_its_popover() {
    let mut app = context_inspector_test_app(false);
    let claude = Account::system(Provider::Claude).id();
    let judged = |present| {
        vec![Restored {
            id: claude.clone(),
            present,
            entry: None,
        }]
    };
    let _ = app.update(Message::AccountUi(Action::Loaded(Box::new(Loaded {
        generation: app.account_ui.discovery_generation,
        registry: Ok(Registry::default()),
        restored: judged(true),
        catalogs: BTreeMap::new(),
        account_catalogs: BTreeMap::new(),
        installed: BTreeMap::new(),
        provisional: true,
    }))));
    let _ = app.update(Message::AccountUi(Action::Popover(Some(claude.clone()))));
    assert_eq!(app.account_ui.popover.as_ref(), Some(&claude));
    let _ = app.update(Message::AccountUi(Action::Located {
        generation: app.account_ui.discovery_generation,
        owners: app.account_ui.discovery_owners(),
        restored: judged(false),
        installed: BTreeMap::new(),
    }));
    assert!(!app.account_ui.account(&claude).unwrap().usage().present);
    assert_eq!(app.account_ui.popover, None);
}

/// A conversation says its account's login changed: the figures shown
/// no longer describe it, so the account is asked again at once.
#[test]
fn a_changed_login_reported_live_is_checked_at_once() {
    let mut app = context_inspector_test_app(false);
    drop(
        app.update(Message::AccountUi(Action::Loaded(Box::new(Loaded {
            generation: app.account_ui.discovery_generation,
            registry: Ok(Registry::default()),
            restored: Vec::new(),
            catalogs: BTreeMap::new(),
            account_catalogs: BTreeMap::new(),
            installed: BTreeMap::new(),
            provisional: false,
        })))),
    );
    app.refresh_ui.focused = true;
    let id = Account::system(Provider::Codex).id();
    let now = now_ms();
    let ticket = app
        .account_ui
        .begin_probe_for_test(&id, Trigger::Focus, now_ms());
    let _ = app.update(Message::AccountUi(Action::ProbeFinished(ticket.answered(
        Outcome::Answered {
            catalog: None,
            identity: None,
            snapshot: Box::new(UsageSnapshot::state(
                UsageStatus::NeedsLogin,
                "signed out",
                now,
            )),
        },
        false,
    ))));
    let recipe = recipe_on(&app, &id);
    let login = |chatgpt| {
        LiveReport::CodexLogin(account::codex::LoginUpdate {
            chatgpt,
            plan: None,
        })
    };
    // Still signed out: nothing to ask.
    let _ = app.account_reported(Provider::Codex, &recipe, vec![(login(false), now)]);
    assert!(
        !app.account_ui
            .account(&id)
            .unwrap()
            .schedule()
            .in_flight(now)
    );
    let _ = app.account_reported(Provider::Codex, &recipe, vec![(login(true), now)]);
    let state = app.account_ui.account(&id).unwrap();
    assert!(state.schedule().in_flight(now_ms()));
    assert!(
        state.probe.pending_for_test().unwrap().force(),
        "a changed login must bypass the recent cached identity and inventory"
    );
    assert_eq!(
        state.usage().snapshot.as_ref().unwrap().status,
        UsageStatus::NeedsLogin,
        "the login report is not itself a reading"
    );
}

/// An explicit check knows the moment its debounce lifts, and the wake
/// scheduled for that moment re-reads the clock, which is what re-enables
/// a failed check's Try again without waiting for the next tick.
#[test]
fn a_manual_refreshs_debounce_ends_in_a_wake_that_rereads_the_clock() {
    let mut app = context_inspector_test_app(false);
    let id = app.account_ui.accounts[0].id.clone();
    let _ = app.update(Message::AccountUi(Action::Refresh(id.clone())));
    finish_discovery(
        &mut app,
        BTreeMap::from([(Provider::Codex, true), (Provider::Claude, true)]),
    );
    let state = app.account_ui.account(&id).unwrap();
    let ready_at = state.schedule().manual_ready_at().unwrap();
    assert!(!state.schedule().manual_ready(app.account_ui.now_ms));
    app.account_ui.now_ms = 0;
    let _ = app.update(Message::AccountUi(Action::ManualReady));
    assert!(app.account_ui.now_ms >= ready_at - schedule::MANUAL_DEBOUNCE);
}

#[test]
fn the_default_account_is_chosen_renamed_and_offered_to_new_conversations() {
    let mut app = context_inspector_test_app(false);
    let system = Account::system(Provider::Codex);
    let managed = app.account_ui.add_managed_fixture(Provider::Codex, 8);
    assert_eq!(app.default_account(Provider::Codex), system);
    let _ = app.update(Message::AccountUi(Action::SetDefault(managed.clone())));
    assert_eq!(app.default_account(Provider::Codex).id(), managed);
    let choices = app.default_account_choices();
    let codex = &choices
        .iter()
        .find(|(p, _)| *p == Provider::Codex)
        .unwrap()
        .1;
    assert!(
        codex
            .iter()
            .any(|choice| choice.id == managed && choice.selected)
    );

    let _ = app.update(Message::AccountUi(Action::Rename(managed.clone())));
    let _ = app.update(Message::AccountUi(Action::RenameInput("  Work\n".into())));
    let _ = app.update(Message::AccountUi(Action::RenameCommit));
    let state = app.account_ui.account(&managed).unwrap();
    assert_eq!(app.account_ui.display_name(state), "Work");

    let recipe = LaunchRecipe {
        unset_environment: Default::default(),
        program: "codex".into(),
        arguments: Vec::new(),
        working_directory: PathBuf::from("/w"),
        environment: BTreeMap::new(),
    };
    let accounts = app
        .chat_accounts(Provider::Codex, &recipe)
        .expect("two accounts are a choice");
    assert_eq!(accounts.choices.len(), 2);
    assert!(accounts.choices.iter().any(|choice| choice.label == "Work"));
    assert!(
        app.chat_accounts(
            Provider::Claude,
            &LaunchRecipe {
                program: "claude".into(),
                ..recipe.clone()
            }
        )
        .is_none(),
        "one system account is nothing to choose"
    );

    // Its usage still stands where the account would, with no picker.
    let claude = Account::system(Provider::Claude).id();
    let now = app.account_ui.now_ms;
    let state = app
        .account_ui
        .accounts
        .iter_mut()
        .find(|state| state.account.id() == claude)
        .expect("the system Claude account is listed");
    let mut usage = UsageSnapshot::state(UsageStatus::Ok, "", now);
    usage.windows = vec![UsageWindow {
        key: "session".into(),
        kind: WindowKind::Session,
        label: "Session".into(),
        used: 0.4,
        resets_at: None,
        span_secs: None,
        binding: false,
    }];
    state.usage_for_test().snapshot = Some(usage);
    let accounts = app
        .chat_accounts(
            Provider::Claude,
            &LaunchRecipe {
                program: "claude".into(),
                ..recipe
            },
        )
        .expect("a sole account with usage shows it");
    assert!(!accounts.choosable);
    assert_eq!(accounts.gauge.unwrap().label, "5-hour usage: 60% left");
}

#[test]
fn a_new_shell_pins_the_selected_codex_home_and_keeps_it_after_default_changes() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("codex-home");
    std::fs::create_dir(&home).unwrap();
    let mut app = context_inspector_test_app(false);
    let key = uuid::Uuid::new_v4();
    let mut registry = app.account_ui.registry.clone();
    registry
        .link(
            Provider::Codex,
            key,
            home.clone(),
            None,
            app.account_ui.homes.as_ref(),
            1,
        )
        .unwrap();
    let linked = Account::linked(Provider::Codex, key, home.clone());
    let login = login_launch(
        &linked,
        Path::new("/usr/bin/codex"),
        directory.path().into(),
        false,
    )
    .unwrap();
    assert!(login.unset_environment.contains("CODEX_API_KEY"));
    let system_login = login_launch(
        &Account::system(Provider::Codex),
        Path::new("/usr/bin/codex"),
        directory.path().into(),
        false,
    )
    .unwrap();
    assert!(system_login.unset_environment.is_empty());
    registry.set_default(&linked);
    app.account_ui.set_registry(registry);
    let _ = app.add_terminal(directory.path().to_path_buf());
    let launch = app
        .durable
        .cards
        .iter()
        .find_map(|card| match &card.kind {
            CardKind::Terminal(session) => Some(session.launch.clone()),
            _ => None,
        })
        .expect("a new terminal was recorded");
    assert_eq!(
        launch.environment.get("CODEX_HOME"),
        Some(&home.display().to_string())
    );
    assert!(launch.unset_environment.contains("CODEX_API_KEY"));
    assert!(launch.unset_environment.contains("OPENAI_API_KEY"));
    assert!(!launch.unset_environment.contains("ANTHROPIC_API_KEY"));
    let mut registry = app.account_ui.registry.clone();
    registry.set_default(&Account::system(Provider::Codex));
    app.account_ui.set_registry(registry);
    assert_eq!(
        launch.environment.get("CODEX_HOME"),
        Some(&home.display().to_string())
    );
}

#[test]
fn project_choice_routes_new_shells_and_chats_without_changing_other_projects() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("linked-account-history");
    std::fs::create_dir(&home).unwrap();
    let mut app = app_in_repo();
    let key = uuid::Uuid::new_v4();
    let linked = Account::linked(Provider::Codex, key, home.clone());
    let mut registry = app.account_ui.registry.clone();
    registry
        .link(
            Provider::Codex,
            key,
            home.clone(),
            None,
            app.account_ui.homes.as_ref(),
            1,
        )
        .unwrap();
    registry.set_project_default(&app.sidebar_model.projects[0].repository, &linked);
    app.account_ui.set_registry(registry);
    assert_eq!(
        app.default_account_for_directory(Provider::Codex, Path::new("/repo/subdir")),
        linked
    );
    assert_eq!(
        app.default_account_for_directory(Provider::Codex, Path::new("/other")),
        Account::system(Provider::Codex)
    );

    let _ = app.add_terminal(PathBuf::from("/repo"));
    let shell = app
        .durable
        .cards
        .iter()
        .find_map(|card| match &card.kind {
            CardKind::Terminal(session) => Some(&session.launch),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        shell.environment.get("CODEX_HOME"),
        Some(&home.display().to_string())
    );

    let _ = app.new_native_chat(Provider::Codex, Some(PathBuf::from("/repo")));
    let chat = app
        .durable
        .cards
        .iter()
        .find_map(|card| match &card.kind {
            CardKind::Chat(session) => Some(&session.launch.recipe),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        chat.environment.get("CODEX_HOME"),
        Some(&home.display().to_string())
    );
    app.sidebar_model.projects[0].repository = PathBuf::from("/repo/.git");
    let mut registry = app.account_ui.registry.clone();
    registry.set_project_default(Path::new("/repo/.git"), &linked);
    app.account_ui.set_registry(registry);
    app.sidebar_model.projects[0].worktrees.clear();
    assert_eq!(
        app.default_account_for_directory(Provider::Codex, Path::new("/repo")),
        linked,
        "a channel at the repository root keeps its project choice when no worktree is listed"
    );
}

/// New work leaves the reader's default while it is out, but never the
/// account chosen for its project. Work saved for later keeps the account
/// chosen for it either way.
#[test]
fn only_the_readers_default_is_left_while_it_is_out() {
    let mut app = app_in_repo();
    app.account_ui.now_ms = now_ms();
    let provider = Provider::Codex;
    let [default, own, spare] = [120, 121, 122].map(|key| {
        let id = app.account_ui.add_managed_fixture(provider, key);
        app.account_ui.account(&id).unwrap().account.clone()
    });
    app.choose_accounts_for_test(|registry| {
        registry.set_default(&default);
        registry.set_project_default(Path::new("/repo"), &own);
    });
    for (account, used) in [(&default, 1.0), (&own, 1.0), (&spare, 0.1)] {
        app.account_ui
            .set_session_usage_fixture(&account.id(), Some(used));
    }
    let now = |app: &Cagents, directory: &str| {
        app.default_account_for_directory(provider, Path::new(directory))
    };
    let later = |app: &Cagents, repository: &str| {
        app.lasting_account_for_repository(provider, Path::new(repository))
    };
    assert_eq!(now(&app, "/other"), spare);
    assert_eq!(later(&app, "/other"), default);
    assert_eq!(now(&app, "/repo/subdir"), own);
    assert_eq!(later(&app, "/repo"), own);

    // With no default, it is what cagents would choose now.
    app.choose_accounts_for_test(|registry| registry.set_automatic(provider));
    assert_eq!(later(&app, "/other"), now(&app, "/other"));
}

#[test]
fn accounts_project_uses_the_selected_channel_when_its_workspace_path_is_stale() {
    let mut app = app_in_repo();
    let project = app.sidebar_model.projects[0].id;
    let channel = crate::model::ChannelId::new();
    Arc::make_mut(&mut app.durable)
        .channels
        .push(crate::model::ProjectChannel {
            title_source: Default::default(),
            id: channel,
            project_id: project,
            title: "discussion".into(),
            ordinal: 1,
            shared: true,
            cards: Vec::new(),
            focused: None,
            checkout: None,
        });
    Arc::make_mut(&mut app.durable).active_channel = Some(channel);
    app.active_workspace = Some(PathBuf::from("/unrelated"));

    assert_eq!(
        app.accounts_project(),
        Some((project, "repo", Path::new("/repo")))
    );

    Arc::make_mut(&mut app.durable).active_channel = None;
    assert_eq!(app.accounts_project(), None);
}

#[test]
fn first_account_load_migrates_a_saved_project_choice_before_new_work_starts() {
    let mut app = app_in_repo();
    let project = app.sidebar_model.projects[0].id;
    let old = format!("version = 3\n[project_defaults.\"{project}\"]\ncodex = \"system\"\n");
    let registry: Registry = toml::from_str(&old).unwrap();
    let _ = app.update(Message::AccountUi(Action::Loaded(Box::new(Loaded {
        generation: app.account_ui.discovery_generation,
        registry: Ok(registry),
        restored: Vec::new(),
        catalogs: BTreeMap::new(),
        account_catalogs: BTreeMap::new(),
        installed: BTreeMap::new(),
        provisional: false,
    }))));

    assert_eq!(
        app.account_ui
            .registry
            .project_choice(Path::new("/repo"), Provider::Codex),
        Some("system")
    );
}

#[test]
fn delayed_account_save_cannot_restore_an_older_choice_in_the_window() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path().join("config"));
    let first = store
        .update(|registry| {
            registry.set_project_default(Path::new("/repo"), &Account::system(Provider::Codex));
        })
        .unwrap()
        .0;
    let second = store
        .update(|registry| {
            registry.set_project_default(Path::new("/repo"), &Account::system(Provider::Claude));
        })
        .unwrap()
        .0;
    assert!(second.revision() > first.revision());
    let mut state = State::default();
    state.set_registry(second.clone());
    state.set_registry(first);
    assert_eq!(state.registry, second);
}

#[test]
fn linked_homes_with_the_same_login_have_distinct_picker_names() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let mut registry = app.account_ui.registry.clone();
    let mut ids = Vec::new();
    for name in ["codex-personal-1", "codex-personal-2"] {
        let home = directory.path().join(name);
        std::fs::create_dir(&home).unwrap();
        let key = uuid::Uuid::new_v4();
        registry
            .link(
                Provider::Codex,
                key,
                home,
                None,
                app.account_ui.homes.as_ref(),
                1,
            )
            .unwrap();
        registry.observe_identity(
            key,
            &Identity {
                email: Some("same@example.com".into()),
                ..Identity::default()
            },
        );
        ids.push(Account::linked(Provider::Codex, key, PathBuf::new()).id());
    }
    app.account_ui.set_registry(registry);
    let names: Vec<String> = ids
        .iter()
        .map(|id| {
            app.account_ui
                .display_name(app.account_ui.account(id).unwrap())
        })
        .collect();
    assert_ne!(names[0], names[1]);
    assert!(names[0].starts_with("codex-personal-1 · "));
    assert!(names[1].starts_with("codex-personal-2 · "));
    assert!(names.iter().all(|name| name.ends_with("same@example.com")));
}

#[test]
fn only_an_added_account_can_be_removed_and_only_after_confirming() {
    let mut app = context_inspector_test_app(false);
    let system = signed_out(&mut app);
    let _ = app.update(Message::AccountUi(Action::Remove(system)));
    assert_eq!(app.account_ui.table.confirm_remove, None);
    let managed = app.account_ui.add_managed_fixture(Provider::Antigravity, 4);
    let _ = app.update(Message::AccountUi(Action::Remove(managed.clone())));
    assert_eq!(app.account_ui.table.confirm_remove.as_ref(), Some(&managed));
    let _ = app.update(Message::AccountUi(Action::RemoveConfirm(managed.clone())));
    assert!(app.account_ui.removing.contains(&managed));
    let mut remaining = app.account_ui.registry.clone();
    remaining.unregister(uuid::Uuid::from_u128(4));
    // Its files could not all be deleted, but it is forgotten: the
    // table follows the registry, and the reader hears about the rest.
    let _ = app.update(Message::AccountUi(Action::Removed {
        id: managed.clone(),
        result: Ok(Box::new((
            remaining,
            Some("its files could not be deleted: busy".into()),
        ))),
    }));
    assert!(app.account_ui.account(&managed).is_none());
    assert!(app.account_ui.removing.is_empty());
    assert!(app.notices.entries.iter().any(|entry| {
        entry
            .notice
            .message
            .contains("some of its files were left behind")
    }));
}

/// A removal the busy daemon refused removed nothing: the account stays
/// listed and the notice says so, rather than that it was partly removed.
#[test]
fn a_busy_refusal_of_a_removal_keeps_the_account() {
    let mut app = context_inspector_test_app(false);
    let without = app.account_ui.registry.clone();
    let managed = app.account_ui.add_managed_fixture(Provider::Claude, 6);
    let registry = app.account_ui.registry.clone();
    let _ = app.update(Message::AccountUi(Action::Remove(managed.clone())));
    let _ = app.update(Message::AccountUi(Action::RemoveConfirm(managed.clone())));
    assert!(app.account_ui.removing.contains(&managed));
    let name = app
        .account_ui
        .account(&managed)
        .map(|state| app.account_ui.display_name(state))
        .unwrap();
    let _ = app.update(Message::AccountUi(Action::Removed {
        id: managed.clone(),
        result: Err(RequestError::Refused(Refusal::Busy)),
    }));
    assert!(app.account_ui.account(&managed).is_some());
    assert_eq!(app.account_ui.registry, registry);
    assert!(app.account_ui.removing.is_empty());
    let entries = app.notices.recent().collect::<Vec<_>>();
    assert!(
        matches!(entries.as_slice(), [entry] if entry.notice.severity == NoticeSeverity::Warning
            && entry.notice.message == format!("The background service was busy finishing another operation, so {name} was not removed. Try again in a moment.")),
        "{:?}",
        notice_messages(&app)
    );

    // Trying again once the daemon is free removes it and withdraws the
    // warning, which would otherwise contradict the list.
    let _ = app.update(Message::AccountUi(Action::Removed {
        id: managed.clone(),
        result: Ok(Box::new((without, None))),
    }));
    assert!(app.account_ui.account(&managed).is_none());
    assert!(
        notice_messages(&app).is_empty(),
        "{:?}",
        notice_messages(&app)
    );
}

/// The actions of an account go as its removal begins, and hand the keyboard
/// to the row beside it, which has it still once the account is gone.
#[test]
fn a_removal_hands_the_keyboard_to_the_account_beside_it() {
    use crate::app::tests::Keyboard;
    let mut app = context_inspector_test_app(false);
    for key in [25, 26, 27] {
        app.account_ui.add_managed_fixture(Provider::Codex, key);
    }
    let rows = table::row_ids_for_test(&app.account_ui, Provider::Codex);
    let [first, second, third] = &rows[..] else {
        panic!("the accounts added are listed");
    };
    drop(app.update(Message::AccountUi(Action::OpenPane)));
    drop(app.workspace.resize_viewport(1600.0));
    let mut keyboard = Keyboard::new(&mut app);
    for (removed, beside) in [(second, third), (third, first)] {
        keyboard.focus(&table::menu_id(removed));
        drop(
            keyboard
                .app
                .remove_account_via(removed.clone(), |_| unreachable!("the task isn't run")),
        );
        assert_eq!(keyboard.focused(), Some(table::menu_id(beside)));
    }
    let mut remaining = keyboard.app.account_ui.registry.clone();
    let key = keyboard
        .app
        .account_ui
        .account(third)
        .and_then(|state| state.account.registry_key())
        .expect("a managed account");
    remaining.unregister(key).unwrap();
    drop(keyboard.app.update(Message::AccountUi(Action::Removed {
        id: third.clone(),
        result: Ok(Box::new((remaining, None))),
    })));
    assert_eq!(keyboard.focused(), Some(table::menu_id(first)));
}

/// A row that goes, as the last account is removed, hands the keyboard to Add
/// account rather than leaving it nowhere.
#[test]
fn a_removed_account_hands_the_keyboard_to_add_account() {
    use crate::app::tests::Keyboard;
    let mut app = context_inspector_test_app(false);
    let account = app.account_ui.add_managed_fixture(Provider::Codex, 24);
    let mut remaining = app.account_ui.registry.clone();
    remaining.unregister(uuid::Uuid::from_u128(24)).unwrap();
    drop(app.update(Message::AccountUi(Action::OpenPane)));
    drop(app.workspace.resize_viewport(1600.0));
    let mut keyboard = Keyboard::new(&mut app);
    keyboard.focus(&table::menu_id(&account));
    drop(keyboard.app.update(Message::AccountUi(Action::Removed {
        id: account,
        result: Ok(Box::new((remaining, None))),
    })));
    assert_eq!(keyboard.focused(), Some(table::add_id()));
}

#[test]
fn removing_an_account_counts_the_cards_open_on_it() {
    let mut app = context_inspector_test_app(false);
    let managed = app.account_ui.add_managed_fixture(Provider::Claude, 5);
    let home = app
        .account_ui
        .account(&managed)
        .and_then(|state| state.account.resolved_home())
        .expect("a managed account has a home");
    let launch = LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/sh".into(),
        arguments: Vec::new(),
        working_directory: PathBuf::from("/"),
        environment: BTreeMap::from([(
            account::home_variable(Provider::Claude).unwrap().to_owned(),
            home.display().to_string(),
        )]),
    };
    let _ = app.insert_terminal_card(fresh_terminal_session(launch), None);
    let _ = app.update(Message::AccountUi(Action::Remove(managed.clone())));
    assert_eq!(app.account_ui.table.confirm_in_use, 1);
}

#[test]
fn only_a_provider_with_accounts_offers_a_choice_of_them() {
    let mut app = context_inspector_test_app(false);
    app.account_ui.add_managed_fixture(Provider::Claude, 6);
    let recipe = LaunchRecipe {
        unset_environment: Default::default(),
        program: "omp".into(),
        arguments: Vec::new(),
        working_directory: PathBuf::from("/w"),
        environment: BTreeMap::new(),
    };
    assert!(app.chat_accounts(Provider::Omp, &recipe).is_none());
    assert!(app.chat_accounts(Provider::Claude, &recipe).is_some());
}

fn pending_login(app: &mut Cagents, key: u128) -> uuid::Uuid {
    let key = uuid::Uuid::from_u128(key);
    app.account_ui.logins.push(Login {
        provider: Provider::Claude,
        key,
        home: PathBuf::from("/cagents-fixture/accounts/claude").join(key.to_string()),
        phase: LoginPhase::Waiting,
        attempts: 0,
        asked_of: None,
        next_check: 0,
        started_at: now_ms(),
        recovered: false,
        after_busy: false,
        duplicate_of: None,
        refusal_noticed: false,
        discard_failures: 0,
        discard_cancelled_code: false,
    });
    key
}

fn blocked_codex_login(app: &mut Cagents) -> uuid::Uuid {
    let key = uuid::Uuid::from_u128(618);
    let homes = Homes::at("/cagents-fixture/accounts");
    let mut login = Login::new(Provider::Codex, key, homes.path(Provider::Codex, key));
    login.phase = LoginPhase::CallbackBlocked;
    app.account_ui.logins.push(login);
    app.account_ui.homes = Some(homes);
    key
}

fn prepare_blocked_code(app: &mut Cagents, login: uuid::Uuid) -> BlockedCodeRecovery {
    // Keep the real asynchronous preparation unpolled.
    let task = app.update(Message::AccountUi(Action::UseCodeForBlockedLogin(login)));
    assert!(task.units() > 0);
    let LoginPhase::PreparingCode(request) = app.account_ui.logins[0].phase else {
        panic!("the blocked login did not reserve the preparation");
    };
    BlockedCodeRecovery { login, request }
}

fn code_home_ready(recovery: BlockedCodeRecovery, key: uuid::Uuid) -> Message {
    Message::AccountUi(Action::HomeReady {
        provider: Provider::Codex,
        device: true,
        recovery: Some(recovery),
        left_out: Vec::new(),
        code_instead: false,
        result: Ok((
            key,
            PathBuf::from("/cagents-fixture/accounts/codex").join(key.to_string()),
            "/tools/codex".into(),
            None,
        )),
    })
}

#[test]
fn blocked_code_preparation_belongs_to_one_click_and_one_completion() {
    let mut app = context_inspector_test_app(false);
    let original = blocked_codex_login(&mut app);
    let failure = |recovery| {
        Message::AccountUi(Action::HomeReady {
            provider: Provider::Codex,
            device: true,
            recovery: Some(recovery),
            left_out: Vec::new(),
            code_instead: false,
            result: Err("fixture preparation error".into()),
        })
    };
    let first = prepare_blocked_code(&mut app, original);
    let _ = app.update(Message::AccountUi(Action::AddMenu(true)));
    assert_eq!(
        app.update(Message::AccountUi(Action::UseCodeForBlockedLogin(original)))
            .units(),
        0
    );
    assert!(app.account_ui.table.add_menu);
    let _ = app.update(failure(first));
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::CallbackBlocked);
    assert!(notice_messages(&app)[0].starts_with("Couldn't add a Codex account"));
    assert!(
        app.notices
            .recent()
            .next()
            .and_then(|entry| entry.notice.details.as_deref())
            .is_some_and(|details| details.contains("fixture preparation error"))
    );
    let second = prepare_blocked_code(&mut app, original);
    assert_ne!(first.request, second.request);

    let created = uuid::Uuid::from_u128(619);
    assert_eq!(app.update(failure(first)).units(), 0);
    assert_eq!(app.update(code_home_ready(first, created)).units(), 0);
    assert_eq!(
        app.account_ui.logins[0].phase,
        LoginPhase::PreparingCode(second.request)
    );
    assert!(app.account_ui.table.add_menu);
    assert!(app.durable.cards.is_empty());

    let _ = app.update(code_home_ready(second, created));
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::CodeStarted);
    let code = app.account_ui.logins.last().unwrap();
    assert_eq!((code.key, code.phase), (created, LoginPhase::Waiting));
    let card = app.sign_in_card(code.provider, &code.home).unwrap();
    assert!(matches!(
        &app.card_state(card).unwrap().kind,
        CardKind::Terminal(session) if session.launch.arguments == ["login", "--device-auth"]
    ));
    assert_eq!(app.update(code_home_ready(second, created)).units(), 0);
    let _ = app.update(Message::AccountUi(Action::CancelLogin(original)));
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Discarding);
    assert_eq!(app.account_ui.logins[1].phase, LoginPhase::Waiting);
}

#[test]
fn dismissing_a_blocked_code_preparation_keeps_custody_of_its_late_home() {
    let mut app = context_inspector_test_app(false);
    let original = blocked_codex_login(&mut app);
    let recovery = prepare_blocked_code(&mut app, original);
    let _ = app.update(Message::AccountUi(Action::CancelLogin(original)));
    assert_eq!(
        app.update(Message::AccountUi(Action::CancelLogin(original)))
            .units(),
        0
    );
    assert_eq!(
        app.update(Message::AccountUi(Action::UseCodeForBlockedLogin(original)))
            .units(),
        0
    );
    let _ = app.update(Message::AccountUi(Action::LoginVerified {
        key: original,
        outcome: Outcome::Failed("stale verification".into()),
    }));
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Discarding);
    let _ = app.update(Message::AccountUi(Action::LoginSettled {
        key: original,
        result: Ok(Box::new(Settled::Abandoned(None))),
    }));
    assert!(app.account_ui.logins.is_empty());

    let created = uuid::Uuid::from_u128(620);
    let receipt = code_home_ready(recovery, created);
    assert!(app.update(receipt.clone()).units() > 0);
    assert!(app.durable.cards.is_empty());
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Discarding);
    assert_eq!(app.account_ui.logins[0].key, created);
    assert!(app.account_ui.cancelled_code_preparations.is_empty());
    assert_eq!(app.update(receipt.clone()).units(), 0);

    for expected_phase in [
        LoginPhase::DiscardWaiting,
        LoginPhase::DiscardWaiting,
        LoginPhase::DiscardFailed,
    ] {
        let _ = app.update(Message::AccountUi(Action::LoginSettled {
            key: created,
            result: Err(RequestError::Failed("fixture discard error".into())),
        }));
        assert_eq!(app.account_ui.logins[0].phase, expected_phase);
        if expected_phase == LoginPhase::DiscardWaiting {
            app.account_ui.logins[0].next_check = 0;
            let _ = app.update(Message::AccountUi(Action::LoginTick));
            assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Discarding);
        }
    }
    assert!(
        app.update(Message::AccountUi(Action::CancelLogin(created)))
            .units()
            > 0
    );
    assert_eq!(app.account_ui.logins[0].discard_failures, 0);
    let _ = app.update(Message::AccountUi(Action::LoginSettled {
        key: created,
        result: Ok(Box::new(Settled::Abandoned(None))),
    }));
    assert!(app.account_ui.logins.is_empty());
    assert_eq!(app.update(receipt).units(), 0);
    assert!(app.account_ui.logins.is_empty());
}

#[test]
fn a_blocked_code_receipt_keeps_its_source_retryable_if_the_card_cannot_open() {
    let mut app = context_inspector_test_app(false);
    let original = blocked_codex_login(&mut app);
    let recovery = prepare_blocked_code(&mut app, original);
    let created = uuid::Uuid::from_u128(621);
    app.set_workspace_reopening(Some(shared_views::WorkspaceReopening::Unverified));
    let _ = app.update(code_home_ready(recovery, created));
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::CallbackBlocked);
    assert_eq!(app.account_ui.logins[1].key, created);
    assert_eq!(app.account_ui.logins[1].phase, LoginPhase::Discarding);
    assert!(app.durable.cards.is_empty());
}

#[test]
fn a_transient_registration_failure_keeps_the_pending_login_for_retry() {
    let mut app = context_inspector_test_app(false);
    let key = pending_login(&mut app, 104);
    app.account_ui.logins[0].phase = LoginPhase::Settling;
    app.account_ui.logins[0].attempts = 1;
    let _ = app.update(Message::AccountUi(Action::LoginSettled {
        key,
        result: Err(RequestError::Failed(
            "auth terminal is still closing".into(),
        )),
    }));
    let login = &app.account_ui.logins[0];
    assert_eq!(login.key, key);
    assert_eq!(login.phase, LoginPhase::Waiting);
    assert!(login.next_check > now_ms());
}

fn notice_messages(app: &Cagents) -> Vec<String> {
    app.notices
        .recent()
        .map(|entry| entry.notice.message.clone())
        .collect()
}

/// A busy daemon refused before doing anything, so a sign-in that was
/// being saved or discarded is sent again as it stands soon, whatever its
/// attempts, without spending one or asking the home again. The notice
/// says which of the two waits, once while it waits.
#[test]
fn a_busy_refusal_repeats_a_sign_in_request_without_spending_attempts() {
    for (phase, waiting, expected) in [
        (
            LoginPhase::Settling,
            LoginPhase::SaveWaiting,
            "The background service was busy finishing another operation, so the new Claude Code account was not saved yet. cagents will try again.",
        ),
        (
            LoginPhase::Discarding,
            LoginPhase::DiscardWaiting,
            "The background service was busy finishing another operation, so the unfinished Claude Code sign-in was not discarded yet. cagents will try again.",
        ),
        // Cancelled while its browser callback was blocked.
        (
            LoginPhase::CallbackBlocked,
            LoginPhase::DiscardWaiting,
            "The background service was busy finishing another operation, so the unfinished Claude Code sign-in was not discarded yet. cagents will try again.",
        ),
    ] {
        let mut app = context_inspector_test_app(false);
        let key = pending_login(&mut app, 105);
        app.account_ui.logins[0].phase = phase;
        app.account_ui.logins[0].attempts = LOGIN_ATTEMPTS;
        for _ in 0..3 {
            let _ = app.update(Message::AccountUi(Action::LoginSettled {
                key,
                result: Err(RequestError::Refused(Refusal::Busy)),
            }));
            let login = &app.account_ui.logins[0];
            assert_eq!(login.key, key);
            assert_eq!(login.phase, waiting);
            assert_eq!(login.attempts, LOGIN_ATTEMPTS);
            let due = login.next_check - now_ms();
            assert!(due > 0 && due <= LOGIN_REFUSED_RETRY, "{due}");
            // Posted once: a dismissal stands while it waits.
            let entries = app.notices.recent().collect::<Vec<_>>();
            assert!(
                matches!(entries.as_slice(), [entry] if entry.notice.message == expected && entry.repeats == 1),
                "{:?}",
                notice_messages(&app)
            );
            // Once due, the same request is sent again as it stands.
            app.account_ui.logins[0].next_check = 0;
            let _ = app.check_logins();
            let sent = if waiting == LoginPhase::DiscardWaiting {
                LoginPhase::Discarding
            } else {
                LoginPhase::Settling
            };
            assert_eq!(app.account_ui.logins[0].phase, sent);
            assert_eq!(app.account_ui.logins[0].attempts, LOGIN_ATTEMPTS);
        }
    }
}

/// A save that found the login already listed only has the pending entry
/// left to abandon; a busy refusal sends that again as it stands rather
/// than asking the home who signed in.
#[test]
fn a_busy_refusal_of_a_duplicates_abandon_resends_it() {
    let mut app = context_inspector_test_app(false);
    let existing = app.account_ui.add_managed_fixture(Provider::Claude, 9);
    let key = pending_login(&mut app, 108);
    app.account_ui.logins[0].phase = LoginPhase::Settling;
    app.account_ui.logins[0].attempts = 1;
    for _ in 0..2 {
        let _ = app.update(Message::AccountUi(Action::LoginDuplicateRefused {
            key,
            existing: existing.clone(),
            refusal: Refusal::Busy,
        }));
        let login = &app.account_ui.logins[0];
        assert_eq!(login.phase, LoginPhase::SaveWaiting);
        assert_eq!(login.duplicate_of.as_ref(), Some(&existing));
        app.account_ui.logins[0].next_check = 0;
        let _ = app.check_logins();
        assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Settling);
        assert_eq!(app.account_ui.logins[0].attempts, 1);
    }
    let _ = app.update(Message::AccountUi(Action::LoginSettled {
        key,
        result: Ok(Box::new(Settled::Duplicate {
            existing,
            registry: None,
        })),
    }));
    assert!(app.account_ui.logins.is_empty());
    assert_eq!(
        notice_messages(&app).len(),
        1,
        "{:?}",
        notice_messages(&app)
    );
    assert!(
        notice_messages(&app)[0].starts_with("That login is already added as"),
        "{:?}",
        notice_messages(&app)
    );
}

/// A busy daemon that would not ask a remote home who signed in asked
/// nothing, so the question is repeated soon at no cost.
#[test]
fn a_busy_refusal_to_verify_a_sign_in_spends_no_attempt() {
    let mut app = context_inspector_test_app(false);
    let key = pending_login(&mut app, 107);
    app.account_ui.logins[0].phase = LoginPhase::Verifying;
    app.account_ui.logins[0].attempts = 2;
    let _ = app.update(Message::AccountUi(Action::LoginRefusedBusy(key)));
    let login = &app.account_ui.logins[0];
    assert_eq!(login.phase, LoginPhase::Waiting);
    assert!(login.after_busy);
    assert!(login.next_check <= now_ms() + LOGIN_REFUSED_RETRY);
    let _ = app.verify_login(key);
    assert_eq!(app.account_ui.logins[0].attempts, 2);
    assert!(!app.account_ui.logins[0].after_busy);
}

/// Discarding a sign-in that never signed in is not saving an account,
/// while it is retried or once it is given up.
#[test]
fn a_failed_discard_says_the_sign_in_was_not_discarded() {
    let mut app = context_inspector_test_app(false);
    let key = pending_login(&mut app, 106);
    app.account_ui.logins[0].phase = LoginPhase::Discarding;
    app.account_ui.logins[0].attempts = 1;
    let _ = app.update(Message::AccountUi(Action::LoginSettled {
        key,
        result: Err(RequestError::Failed("reply lost".into())),
    }));
    assert_eq!(
        notice_messages(&app),
        ["The unfinished Claude Code sign-in could not be discarded yet. cagents will try again."]
    );
    // The same discard is sent again once due, without asking the home.
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::DiscardWaiting);
    assert_eq!(app.account_ui.logins[0].discard_failures, 1);
    assert_eq!(app.account_ui.logins[0].attempts, 1);
    app.account_ui.logins[0].next_check = 0;
    let _ = app.check_logins();
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Discarding);
    app.account_ui.logins[0].discard_failures = LOGIN_ATTEMPTS - 1;
    let _ = app.update(Message::AccountUi(Action::LoginSettled {
        key,
        result: Err(RequestError::Failed("reply lost".into())),
    }));
    assert!(app.account_ui.logins.is_empty());
    assert_eq!(
        notice_messages(&app),
        ["The unfinished Claude Code sign-in could not be discarded."]
    );
}

/// Dismissing a sign-in whose browser callback was blocked discards it.
/// A failed discard is sent again, rather than returning the row to the
/// blocked state that needs the person to dismiss it again.
#[test]
fn a_failed_discard_of_a_blocked_sign_in_is_retried() {
    let mut app = context_inspector_test_app(false);
    let key = pending_login(&mut app, 109);
    app.account_ui.logins[0].phase = LoginPhase::CallbackBlocked;
    // However often it was asked before its callback was blocked.
    app.account_ui.logins[0].attempts = LOGIN_ATTEMPTS;
    let _ = app.update(Message::AccountUi(Action::CancelLogin(key)));
    // Dismissed once: it says it is discarding and offers no Dismiss, and
    // a second press sends nothing.
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Discarding);
    let _ = app.update(Message::AccountUi(Action::CancelLogin(key)));
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Discarding);
    let _ = app.update(Message::AccountUi(Action::LoginSettled {
        key,
        result: Err(RequestError::Failed("reply lost".into())),
    }));
    let login = &app.account_ui.logins[0];
    assert_eq!(login.phase, LoginPhase::DiscardWaiting);
    assert!(login.next_check > now_ms());
    app.account_ui.logins[0].next_check = 0;
    let _ = app.check_logins();
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Discarding);
    let _ = app.update(Message::AccountUi(Action::LoginSettled {
        key,
        result: Ok(Box::new(Settled::Abandoned(None))),
    }));
    assert!(app.account_ui.logins.is_empty());
    assert!(
        notice_messages(&app).is_empty(),
        "{:?}",
        notice_messages(&app)
    );
}

/// A reply for a sign-in that is no longer saving or discarding, such as
/// a duplicate of one already answered, changes nothing.
#[test]
fn a_stale_settle_reply_is_ignored() {
    let mut app = context_inspector_test_app(false);
    let key = pending_login(&mut app, 110);
    app.account_ui.logins[0].phase = LoginPhase::DiscardWaiting;
    app.account_ui.logins[0].next_check = now_ms() + LOGIN_RETRY;
    let _ = app.update(Message::AccountUi(Action::LoginSettled {
        key,
        result: Err(RequestError::Failed("reply lost".into())),
    }));
    let login = &app.account_ui.logins[0];
    assert_eq!(login.phase, LoginPhase::DiscardWaiting);
    assert_eq!(login.discard_failures, 0);
    assert!(
        notice_messages(&app).is_empty(),
        "{:?}",
        notice_messages(&app)
    );
}

#[test]
fn a_cached_identity_with_expired_credentials_keeps_its_home_pending() {
    let mut app = context_inspector_test_app(false);
    let key = pending_login(&mut app, 515);
    app.account_ui
        .registry
        .begin(Provider::Claude, key, now_ms());
    for attempt in 1..=LOGIN_ATTEMPTS {
        app.account_ui.logins[0].next_check = 0;
        let _ = app.check_logins();
        let _ = app.login_verified(
            key,
            Outcome::Answered {
                catalog: None,
                identity: Some(Identity {
                    email: Some("cached@example.com".into()),
                    ..Identity::default()
                }),
                snapshot: Box::new(UsageSnapshot::state(
                    UsageStatus::NeedsLogin,
                    "expired credentials",
                    NOW,
                )),
            },
        );
        assert!(app.account_ui.registry.find(key).is_none());
        assert!(
            app.account_ui
                .registry
                .pending()
                .iter()
                .any(|pending| pending.key == key)
        );
        if attempt < LOGIN_ATTEMPTS {
            assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Waiting);
        }
    }
    assert_eq!(
        app.account_ui.logins[0].phase,
        LoginPhase::Unconfirmed,
        "stop retrying without discarding the pending home"
    );
}

fn answered(identity: Option<&str>, status: UsageStatus) -> Outcome {
    Outcome::Answered {
        catalog: None,
        identity: identity.map(|email| Identity {
            email: Some(email.into()),
            ..Identity::default()
        }),
        snapshot: Box::new(UsageSnapshot::state(status, "fixture", NOW)),
    }
}

#[test]
fn a_signed_in_home_settles_a_sign_in_the_daemon_cannot_be_asked_about() {
    // The daemon holds only the terminal's account of a blocked callback.
    // It not answering says nothing about a home that did sign in.
    let unreachable = || Some("Resource temporarily unavailable".to_owned());
    let signed_in = answered(Some("new@example.com"), UsageStatus::Ok);
    assert_eq!(
        with_callback_unread(unreachable(), signed_in.clone()),
        signed_in
    );

    // A signed-out home is what a blocked callback leaves too, so it is
    // asked again rather than deleted as a cancelled sign-in.
    for signed_out in [
        answered(None, UsageStatus::NeedsLogin),
        answered(Some("cached@example.com"), UsageStatus::NeedsLogin),
    ] {
        assert_eq!(
            with_callback_unread(unreachable(), signed_out.clone()),
            Outcome::Failed("Resource temporarily unavailable".into())
        );
        assert_eq!(with_callback_unread(None, signed_out.clone()), signed_out);
    }
    assert_eq!(
        with_callback_unread(unreachable(), Outcome::Busy),
        Outcome::Busy
    );
}

#[test]
fn a_sign_in_that_cannot_be_confirmed_is_retried_then_offers_to_try_again() {
    let mut app = context_inspector_test_app(false);
    let key = pending_login(&mut app, 14);
    for attempt in 1..=LOGIN_ATTEMPTS {
        app.account_ui.logins[0].next_check = 0;
        let _ = app.update(Message::AccountUi(Action::LoginTick));
        assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Verifying);
        assert_eq!(app.account_ui.logins[0].attempts, attempt);
        let _ = app.update(Message::AccountUi(Action::LoginVerified {
            key,
            outcome: Outcome::Failed("not now".into()),
        }));
        if attempt < LOGIN_ATTEMPTS {
            let login = &app.account_ui.logins[0];
            assert_eq!(login.phase, LoginPhase::Waiting);
            assert!(login.next_check > now_ms(), "it waits before asking again");
        }
    }
    // Never discarded: its home may hold a login that simply could not
    // be confirmed. Nothing asks by itself any more, so its row and the
    // notice both offer to.
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Unconfirmed);
    let _ = app.update(Message::AccountUi(Action::LoginTick));
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Unconfirmed);
    let told = app.notices.recent().next().cloned().unwrap();
    assert_eq!(
        told.notice.message,
        "Claude Code could not say which account signed in. Choose Try again to check once more."
    );
    assert_eq!(told.notice.details.as_deref(), Some("not now"));
    let [again] = &app.logged_actions(&told)[..] else {
        panic!("one way on");
    };
    assert_eq!(again.label, "Try again");
    let _ = app.update(again.message.clone());
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Verifying);
    assert_eq!(app.account_ui.logins[0].attempts, 1);
    assert_eq!(
        notice_messages(&app),
        ["Checking which account signed in…"],
        "the report gives way to the check"
    );
    let _ = app.update(Message::AccountUi(Action::LoginVerified {
        key,
        outcome: answered(Some("new@example.com"), UsageStatus::Ok),
    }));
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Settling);
}

/// Opens the terminal of a Claude account being added, returning its card.
fn open_added_sign_in(app: &mut Cagents, key: uuid::Uuid) -> CardId {
    let home = PathBuf::from("/cagents-fixture/accounts/claude").join(key.to_string());
    let _ = app.open_account_login(
        Provider::Claude,
        false,
        None,
        Ok((key, home.clone(), "/opt/bin/claude".into(), None)),
    );
    app.sign_in_card(Provider::Claude, &home)
        .expect("the sign-in opens a terminal")
}

/// Ends `card`'s program with `code` and has its home say that nobody is
/// signed in.
fn end_signed_out(app: &mut Cagents, key: uuid::Uuid, card: CardId, code: u32) {
    app.retire_ended_terminal(card, code, None, false);
    let _ = app.update(Message::AccountUi(Action::LoginTick));
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Verifying);
    let _ = app.update(Message::AccountUi(Action::LoginVerified {
        key,
        outcome: answered(None, UsageStatus::NeedsLogin),
    }));
}

#[test]
fn a_new_accounts_failed_sign_in_can_be_tried_again_from_its_tab() {
    let mut app = app_in_repo();
    let key = uuid::Uuid::from_u128(701);
    let card = open_added_sign_in(&mut app, key);
    end_signed_out(&mut app, key, card, 1);
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Unfinished);
    assert!(
        app.card_state(card)
            .is_some_and(|state| state.existence.is_open()),
        "the tab stays to say what happened"
    );
    // It waits for the reader, however long that takes.
    let _ = app.update(Message::AccountUi(Action::LoginTick));
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Unfinished);

    let _ = app.retry_card(card);
    assert_eq!(
        app.sync_sign_ins().units(),
        1,
        "starting it over is noticed without a clock running for it"
    );
    let _ = app.update(Message::AccountUi(Action::LoginTick));
    let login = &app.account_ui.logins[0];
    assert_eq!((login.phase, login.attempts), (LoginPhase::Waiting, 0));

    app.retire_ended_terminal(card, 0, None, false);
    let _ = app.update(Message::AccountUi(Action::LoginTick));
    let _ = app.update(Message::AccountUi(Action::LoginVerified {
        key,
        outcome: answered(Some("new@example.com"), UsageStatus::Ok),
    }));
    assert_eq!(
        app.account_ui.logins[0].phase,
        LoginPhase::Settling,
        "the second try has its pending entry to save"
    );
}

#[test]
fn a_sign_in_started_over_while_its_home_is_asked_is_not_discarded() {
    for outcome in [
        answered(None, UsageStatus::NeedsLogin),
        Outcome::Failed("not now".into()),
    ] {
        let mut app = app_in_repo();
        let key = uuid::Uuid::from_u128(702);
        let card = open_added_sign_in(&mut app, key);
        app.retire_ended_terminal(card, 1, None, false);
        let _ = app.update(Message::AccountUi(Action::LoginTick));
        assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Verifying);
        app.account_ui.logins[0].attempts = LOGIN_ATTEMPTS;
        let _ = app.retry_card(card);
        let _ = app.update(Message::AccountUi(Action::LoginVerified { key, outcome }));
        let login = &app.account_ui.logins[0];
        assert_eq!((login.phase, login.attempts), (LoginPhase::Waiting, 0));
    }
}

#[test]
fn closing_a_failed_sign_ins_tab_gives_up_the_account() {
    let mut app = app_in_repo();
    let key = uuid::Uuid::from_u128(703);
    let card = open_added_sign_in(&mut app, key);
    end_signed_out(&mut app, key, card, 1);
    let _ = app.select_worktree("/elsewhere".into(), false);
    let _ = app.update(Message::AccountUi(Action::CancelLogin(key)));
    assert!(
        app.card_state(card)
            .is_none_or(|state| !state.existence.is_open())
    );
    // Its home is asked once more, in case it signed in after all.
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Verifying);
    let _ = app.update(Message::AccountUi(Action::LoginVerified {
        key,
        outcome: answered(None, UsageStatus::NeedsLogin),
    }));
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Discarding);
    let _ = app.update(Message::AccountUi(Action::LoginSettled {
        key,
        result: Ok(Box::new(Settled::Abandoned(None))),
    }));
    assert!(app.account_ui.logins.is_empty());
    assert!(
        notice_messages(&app)
            .iter()
            .all(|message| !message.contains("no account was added")),
        "the reader closed it"
    );
}

#[test]
fn a_failed_sign_in_restored_with_its_tab_can_still_be_tried_again() {
    let mut app = app_in_repo();
    app.account_ui.homes = Some(Homes::at("/cagents-fixture/accounts"));
    let key = uuid::Uuid::from_u128(704);
    let card = open_added_sign_in(&mut app, key);
    let mut registry = app.account_ui.registry.clone();
    registry.begin(Provider::Claude, key, now_ms() - 60_000);
    app.account_ui.set_registry(registry);
    // What a new window has: the pending entry and the tab, but no row.
    app.account_ui.logins.clear();
    let _ = app.recover_logins();
    assert_eq!(app.account_ui.logins.len(), 1);
    end_signed_out(&mut app, key, card, 1);
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Unfinished);
    let _ = app.retry_card(card);
    let _ = app.update(Message::AccountUi(Action::LoginTick));
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Waiting);
}

/// Its program says that it worked, so its tab offers nothing to try again
/// and closes; without a word the account would be missing for no reason.
#[test]
fn a_sign_in_that_ends_well_but_signs_nobody_in_says_so() {
    let mut app = app_in_repo();
    let key = uuid::Uuid::from_u128(705);
    let card = open_added_sign_in(&mut app, key);
    end_signed_out(&mut app, key, card, 0);
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Discarding);
    let _ = app.update(Message::AccountUi(Action::LoginSettled {
        key,
        result: Ok(Box::new(Settled::Abandoned(None))),
    }));
    assert!(app.account_ui.logins.is_empty());
    assert_eq!(
        notice_messages(&app),
        [
            "Signing in to Claude didn't finish, so no account was added. Choose Add account to try again."
        ]
    );
}

#[test]
fn an_account_that_cannot_be_saved_keeps_its_row_to_try_again() {
    let mut app = context_inspector_test_app(false);
    let key = pending_login(&mut app, 706);
    app.account_ui.logins[0].phase = LoginPhase::Settling;
    app.account_ui.logins[0].attempts = LOGIN_ATTEMPTS;
    let _ = app.update(Message::AccountUi(Action::LoginSettled {
        key,
        result: Err(RequestError::Failed("disk full".into())),
    }));
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::SaveFailed);
    assert_eq!(
        notice_messages(&app),
        ["The new Claude Code account could not be saved. Choose Try again to save it."]
    );
    let _ = app.update(Message::AccountUi(Action::CheckLogin(key)));
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Verifying);
    assert_eq!(app.account_ui.logins[0].attempts, 1);
    // A second press while it is checked changes nothing.
    let _ = app.update(Message::AccountUi(Action::CheckLogin(key)));
    assert_eq!(app.account_ui.logins[0].attempts, 1);
}

#[test]
fn an_unsettled_sign_in_can_be_left_for_the_next_start() {
    let mut app = context_inspector_test_app(false);
    let key = pending_login(&mut app, 708);
    app.account_ui
        .registry
        .begin(Provider::Claude, key, now_ms());
    app.account_ui.logins[0].phase = LoginPhase::Verifying;
    app.account_ui.logins[0].attempts = LOGIN_ATTEMPTS;
    let _ = app.update(Message::AccountUi(Action::LoginVerified {
        key,
        outcome: Outcome::Failed("not now".into()),
    }));
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Unconfirmed);
    let _ = app.update(Message::AccountUi(Action::CancelLogin(key)));
    assert!(app.account_ui.logins.is_empty());
    assert!(notice_messages(&app).is_empty());
    assert!(
        app.account_ui
            .registry
            .pending()
            .iter()
            .any(|pending| pending.key == key),
        "someone may have signed in there"
    );
}

/// A tab off the strip has yet to say how its program ended when its home
/// says that nobody signed in.
#[test]
fn an_unfinished_sign_in_whose_tab_turns_out_done_is_settled() {
    let mut app = app_in_repo();
    let key = uuid::Uuid::from_u128(709);
    let card = open_added_sign_in(&mut app, key);
    app.account_ui.logins[0].asked_of = sign_in_terminal(app.card_state(card));
    app.account_ui.logins[0].phase = LoginPhase::Verifying;
    let _ = app.update(Message::AccountUi(Action::LoginVerified {
        key,
        outcome: answered(None, UsageStatus::NeedsLogin),
    }));
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Unfinished);
    end_signed_out(&mut app, key, card, 0);
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Discarding);
}

#[test]
fn signing_in_again_uses_a_code_while_the_browser_sign_in_is_busy() {
    let directory = tempfile::tempdir().unwrap();
    let said = "Codex's browser sign-in is busy, so this sign-in uses a code. Follow the steps in its terminal.";
    // Known to be busy at once, or only once the host was asked.
    for known in [true, false] {
        let mut app = context_inspector_test_app(false);
        let directory = directory.path().join(known.to_string());
        std::fs::create_dir(&directory).unwrap();
        let (_, id) = linked_logins(&mut app, &directory, &["work@example.com"])
            .pop()
            .unwrap();
        let owner = app.account_ui.probe_owner(&id).unwrap();
        app.account_ui.browser_preparing = known;
        let _ = app.update(Message::AccountUi(Action::SignIn(id.clone())));
        assert!(app.account_ui.preparing_logins.contains(&owner));
        assert_eq!(app.account_ui.preparing_browser_login.is_none(), known);
        assert_eq!(notice_messages(&app).contains(&said.to_owned()), known);
        let _ = app.update(Message::AccountUi(Action::LoginReady {
            owner,
            id: id.clone(),
            provider: Provider::Codex,
            device: true,
            program: Ok(("/tools/codex".into(), None)),
        }));
        assert_eq!(notice_messages(&app), [said]);
        assert!(app.durable.cards.iter().any(|card| {
            matches!(&card.kind, CardKind::Terminal(session)
                if session.launch.arguments == ["login", "--device-auth"])
        }));
    }
}

#[test]
fn a_busy_browser_sign_in_names_the_code_control_of_its_own_account() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let (_, id) = linked_logins(&mut app, directory.path(), &["work@example.com"])
        .pop()
        .unwrap();
    let owner = app.account_ui.probe_owner(&id).unwrap();
    app.account_ui.preparing_logins.insert(owner);
    let _ = app.update(Message::AccountUi(Action::LoginReady {
        owner,
        id,
        provider: Provider::Codex,
        device: false,
        program: Ok(("/tools/codex".into(), None)),
    }));
    let listed = app
        .durable
        .cards
        .iter()
        .find(|card| {
            matches!(&card.kind, CardKind::Terminal(session)
                if account::login::is_codex_browser(&session.launch))
        })
        .expect("the sign-in opened a terminal")
        .id;
    let key = uuid::Uuid::from_u128(707);
    let home = PathBuf::from("/cagents-fixture/accounts/codex").join(key.to_string());
    let _ = app.open_account_login(
        Provider::Codex,
        false,
        None,
        Ok((key, home.clone(), "/tools/codex".into(), None)),
    );
    let added = app.sign_in_card(Provider::Codex, &home).unwrap();
    for (card, said) in [
        (listed, account::login::PORT_BUSY_AGAIN),
        (added, account::login::PORT_BUSY),
    ] {
        app.fail_terminal_creation(card, account::login::BUSY, true);
        let notice = app.status.take().expect("the failure is reported");
        assert_eq!(notice.details.as_deref(), Some(said));
        assert!(
            matches!(app.cards.get(&card), Some(CardRuntime::Failed(error))
                if account::login::callback_failed(error))
        );
    }
}

#[test]
fn sign_ins_left_pending_are_taken_up_only_when_no_window_can_still_run_them() {
    let mut app = context_inspector_test_app(false);
    app.account_ui.homes = Some(Homes::at("/cagents-fixture/accounts"));
    let now = now_ms();
    let (young, old) = (uuid::Uuid::from_u128(21), uuid::Uuid::from_u128(22));
    let mut registry = app.account_ui.registry.clone();
    registry.begin(Provider::Codex, young, now - 60_000);
    registry.begin(Provider::Claude, old, now - 2 * RECOVER_AFTER);
    app.account_ui.set_registry(registry);
    let _ = app.recover_logins();
    let keys: Vec<_> = app
        .account_ui
        .logins
        .iter()
        .map(|login| login.key)
        .collect();
    assert_eq!(keys, [old], "a recent sign-in may be another window's");
    assert!(app.account_ui.logins[0].recovered);

    // Signed out, but younger than a sign-in can last: left alone.
    let _ = app.update(Message::AccountUi(Action::LoginTick));
    let _ = app.update(Message::AccountUi(Action::LoginVerified {
        key: old,
        outcome: Outcome::Answered {
            catalog: None,
            identity: None,
            snapshot: Box::new(UsageSnapshot::state(
                UsageStatus::NeedsLogin,
                "signed out",
                now,
            )),
        },
    }));
    assert!(app.account_ui.logins.is_empty());
    assert_eq!(app.account_ui.registry.pending().len(), 2);
}

#[test]
fn a_sign_in_whose_terminal_is_gone_is_verified_and_a_failed_one_forgotten() {
    let mut app = context_inspector_test_app(false);
    let key = pending_login(&mut app, 11);
    // No card shows the login's terminal: it was closed.
    let _ = app.update(Message::AccountUi(Action::LoginTick));
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Verifying);
    let _ = app.update(Message::AccountUi(Action::LoginVerified {
        key,
        outcome: Outcome::Answered {
            catalog: None,
            identity: None,
            snapshot: Box::new(UsageSnapshot::state(
                UsageStatus::NeedsLogin,
                "signed out",
                NOW,
            )),
        },
    }));
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Discarding);
    let _ = app.update(Message::AccountUi(Action::LoginSettled {
        key,
        result: Ok(Box::new(Settled::Abandoned(None))),
    }));
    assert!(app.account_ui.logins.is_empty());
    assert!(app.account_ui.registry.registered().is_empty());
}

#[test]
fn a_verified_sign_in_joins_the_accounts_with_its_figures() {
    let mut app = context_inspector_test_app(false);
    app.account_ui.alias_addresses_for_test();
    let key = pending_login(&mut app, 12);
    let mut registry = app.account_ui.registry.clone();
    registry
        .register(
            registry::Registered {
                key,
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
    app.account_ui.homes = Some(Homes::at("/cagents-fixture/accounts"));
    let identity = Identity {
        email: Some("new@example.com".into()),
        organization: None,
        plan: Some("max".into()),
        disputed_by: None,
    };
    app.account_ui.logins[0].phase = LoginPhase::Settling;
    let _ = app.update(Message::AccountUi(Action::LoginSettled {
        key,
        result: Ok(Box::new(Settled::Registered {
            registry,
            identity: Some(identity.clone()),
            snapshot: Some(Box::new(UsageSnapshot::state(UsageStatus::Ok, "", NOW))),
        })),
    }));
    assert!(app.account_ui.logins.is_empty());
    let state = app
        .account_ui
        .accounts
        .iter()
        .find(|state| state.account.registry_key() == Some(key))
        .expect("the account is listed");
    assert!(state.usage().present);
    assert_eq!(state.usage().identity.as_ref(), Some(&identity));
    let alias = app.account_ui.display_address("new@example.com");
    assert_eq!(app.account_ui.display_name(state), alias);
    assert!(
        app.notices
            .recent()
            .any(|entry| entry.notice.message == format!("{alias} was added."))
    );
}

#[test]
fn relinking_a_chat_opens_accounts_with_the_saved_home_prefilled_and_focused() {
    let mut app = context_inspector_test_app(false);
    let home = "/fixture/accounts/agy/original".to_owned();
    let _ = app.update(Message::AccountUi(Action::RelinkAntigravityHome(
        home.clone(),
    )));
    assert!(app.utility_card(&CardKind::Accounts).is_some());
    assert_eq!(
        app.account_ui
            .table
            .link
            .as_ref()
            .map(|link| (link.provider, link.path.clone())),
        Some((Some(Provider::Antigravity), home))
    );
    // The pane's own focus operation must land on the path input. A
    // separate request would compete with the pane taking the keyboard.
    let focus = app.open_utility_card(CardKind::Accounts);
    assert_eq!(
        crate::app::tests::focused(&app, focus),
        Some(table::link_id())
    );
}

/// Repeating a link to a listed home closes the form without claiming to
/// have added another account.
#[test]
fn a_recovered_link_says_the_home_is_already_listed() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("home");
    std::fs::create_dir(&home).unwrap();
    let home = home.canonicalize().unwrap();
    let link = |registry: &mut Registry, key| {
        registry.link(Provider::Codex, key, home.clone(), None, None, 1)
    };
    let notice = |before: Registry, after: Registry, key| {
        let mut app = context_inspector_test_app(false);
        app.account_ui.set_registry(before);
        let _ = app.update(Message::AccountUi(Action::LinkStart));
        let _ = app.update(Message::AccountUi(Action::LinkReady {
            key,
            result: Ok(Box::new(after)),
        }));
        assert!(app.account_ui.table.link.is_none());
        app.notices
            .recent()
            .map(|entry| entry.notice.message.clone())
            .collect::<Vec<_>>()
    };
    let empty = Registry::default();
    let mut listed = empty.clone();
    let key = link(&mut listed, uuid::Uuid::new_v4()).unwrap();
    assert_eq!(
        notice(empty, listed.clone(), key),
        ["The folder was added as an account."]
    );
    let mut repeated = listed.clone();
    assert_eq!(link(&mut repeated, uuid::Uuid::new_v4()), Ok(key));
    assert_eq!(
        notice(listed.clone(), repeated, key),
        ["That folder is already added."]
    );
    // An archived home is hidden, so restoring it reads as added.
    let mut archived = listed;
    assert!(archived.archive_duplicate(key, &Account::system(Provider::Codex)));
    let mut restored = archived.clone();
    assert_eq!(link(&mut restored, uuid::Uuid::new_v4()), Ok(key));
    assert_eq!(
        notice(archived, restored, key),
        ["The folder was added as an account."]
    );
}

/// A failed link says why, and stops saying it once the reader gives up
/// on the link.
#[test]
fn cancelling_a_failed_link_withdraws_its_error() {
    let mut app = context_inspector_test_app(false);
    let _ = app.update(Message::AccountUi(Action::LinkStart));
    let _ = app.update(Message::AccountUi(Action::LinkReady {
        key: uuid::Uuid::new_v4(),
        result: Err(RequestError::Failed(
            "no credentials in that directory".into(),
        )),
    }));
    let notices = app
        .notices
        .recent()
        .map(|entry| entry.notice.message.as_str())
        .collect::<Vec<_>>();
    assert_eq!(notices, ["Couldn't add that folder."]);
    let _ = app.update(Message::AccountUi(Action::LinkCancel));
    assert!(app.notices.is_empty());
}

#[tokio::test]
async fn a_local_antigravity_link_checks_the_version_before_saving() {
    const CHILD: &str = "CAGENTS_LOCAL_ANTIGRAVITY_LINK_TEST";
    let Some(root) = std::env::var_os(CHILD).map(PathBuf::from) else {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let program = root.join("agy");
        std::fs::write(
            &program,
            "#!/bin/sh\n[ \"$1\" = --version ] && read -r version < \"$HOME/agy-version\" && printf '%s\\n' \"$version\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::account_ui::app_tests::a_local_antigravity_link_checks_the_version_before_saving",
            ])
            .env_clear()
            .env(CHILD, root)
            .env("HOME", root)
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("XDG_RUNTIME_DIR", root)
            .env("TMPDIR", root)
            .env("PATH", root)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    };
    probe::set_fixture_search_path(root.clone().into_os_string());
    let home = root.join("existing");
    std::fs::create_dir_all(home.join("antigravity-cli")).unwrap();
    let home = home.canonicalize().unwrap();
    let store = Store::at(root.join("registry"));
    let homes = Homes::at(root.join("accounts"));
    let before = store.load().unwrap();
    let mut app = context_inspector_test_app(false);
    app.account_ui = State::new(None, Some(store.clone()), Some(homes)).into();
    drop(app.update(Message::AccountUi(Action::LinkStart)));
    drop(app.update(Message::AccountUi(Action::LinkInput(
        home.to_str().unwrap().to_owned(),
    ))));
    // Its files say whose it is, so nobody is asked.
    let told = lifecycle_message(app.update(Message::AccountUi(Action::LinkCommit))).await;
    std::fs::write(root.join("agy-version"), "1.5.21\n").unwrap();
    let refused = lifecycle_message(app.update(told)).await;
    let draft = app.account_ui.table.link.clone();
    assert_eq!(
        draft.as_ref().and_then(|link| link.provider),
        Some(Provider::Antigravity)
    );
    drop(app.update(refused));
    assert_eq!(store.load().unwrap(), before);
    assert_eq!(app.account_ui.table.link, draft);
    assert!(!app.account_ui.table.linking);
    assert!(app.notices.recent().any(|entry| {
        entry.notice.details.as_deref() == Some(antigravity::ACCOUNT_HOME_UNSUPPORTED)
    }));

    std::fs::write(root.join("agy-version"), "1.5.22\n").unwrap();
    let linked = lifecycle_message(app.update(Message::AccountUi(Action::LinkCommit))).await;
    drop(app.update(linked));
    assert!(app.account_ui.table.link.is_none());
    assert!(store.load().unwrap().accounts(None).iter().any(|account| {
        account.provider == Provider::Antigravity
            && account.is_linked()
            && account.resolved_home().as_deref() == Some(home.as_path())
    }));
}

/// A link the busy daemon refused added and read nothing: the form stays
/// open to add it again, and the notice says so rather than that the
/// home could not be used.
#[test]
fn a_busy_refusal_of_a_link_keeps_the_form() {
    let mut app = context_inspector_test_app(false);
    let _ = app.update(Message::AccountUi(Action::LinkStart));
    let link = app.account_ui.table.link.clone();
    assert!(link.is_some());
    let _ = app.update(Message::AccountUi(Action::LinkReady {
        key: uuid::Uuid::new_v4(),
        result: Err(RequestError::Refused(Refusal::Busy)),
    }));
    assert_eq!(app.account_ui.table.link, link);
    assert!(!app.account_ui.table.linking);
    assert_eq!(
        notice_messages(&app),
        [
            "The background service was busy finishing another operation, so the folder was not added. Try again in a moment."
        ]
    );
}

/// Another window held the account list past the daemon's patience, so
/// nothing was added, removed or saved. Each notice says that, not that
/// the daemon was busy or that the request failed, and keeps the state a
/// retry needs.
#[test]
fn a_held_account_list_refusal_says_so_and_keeps_what_a_retry_needs() {
    use crate::account::remote::ListHeld;
    fn refused<T>(held: ListHeld) -> Result<T, RequestError> {
        Err(RequestError::Refused(Refusal::AccountList(held)))
    }

    let mut app = context_inspector_test_app(false);
    let managed = app.account_ui.add_managed_fixture(Provider::Claude, 6);
    let registry = app.account_ui.registry.clone();
    let name = app
        .account_ui
        .account(&managed)
        .map(|state| app.account_ui.display_name(state))
        .unwrap();
    let _ = app.update(Message::AccountUi(Action::Remove(managed.clone())));
    let _ = app.update(Message::AccountUi(Action::RemoveConfirm(managed.clone())));
    let _ = app.update(Message::AccountUi(Action::Removed {
        id: managed.clone(),
        result: refused(ListHeld::Registry),
    }));
    assert!(app.account_ui.account(&managed).is_some());
    assert_eq!(app.account_ui.registry, registry);
    let entries = app.notices.recent().collect::<Vec<_>>();
    assert!(
        matches!(entries.as_slice(), [entry] if entry.notice.severity == NoticeSeverity::Warning
            && entry.notice.message == format!("Another window was saving the account list, so {name} was not removed. Try again in a moment.")),
        "{:?}",
        notice_messages(&app)
    );

    let mut app = context_inspector_test_app(false);
    let _ = app.update(Message::AccountUi(Action::LinkStart));
    let link = app.account_ui.table.link.clone();
    let _ = app.update(Message::AccountUi(Action::LinkReady {
        key: uuid::Uuid::new_v4(),
        result: refused(ListHeld::Lifecycle),
    }));
    assert_eq!(app.account_ui.table.link, link);
    assert_eq!(
        notice_messages(&app),
        [
            "Another window was changing accounts, or an agent was starting on one, so the folder was not added. Try again in a moment."
        ]
    );

    let mut app = context_inspector_test_app(false);
    let _ = app.update(Message::AccountUi(Action::RemoteHomeReady(
        Provider::Codex,
        refused(ListHeld::Registry),
    )));
    let entries = app.notices.recent().collect::<Vec<_>>();
    assert!(
        matches!(entries.as_slice(), [entry] if entry.notice.severity == NoticeSeverity::Warning
            && entry.notice.message == "Another window was saving the account list, so no Codex account was added. Try again in a moment."),
        "{:?}",
        notice_messages(&app)
    );
    assert!(app.account_ui.logins.is_empty());

    // A save waits and is sent again as it stands, spending no attempt.
    let mut app = context_inspector_test_app(false);
    let key = pending_login(&mut app, 105);
    app.account_ui.logins[0].phase = LoginPhase::Settling;
    app.account_ui.logins[0].attempts = LOGIN_ATTEMPTS;
    let _ = app.update(Message::AccountUi(Action::LoginSettled {
        key,
        result: refused(ListHeld::Registry),
    }));
    let login = &app.account_ui.logins[0];
    assert_eq!(login.phase, LoginPhase::SaveWaiting);
    assert_eq!(login.attempts, LOGIN_ATTEMPTS);
    assert_eq!(
        notice_messages(&app),
        [
            "Another window was saving the account list, so the new Claude Code account was not saved yet. cagents will try again."
        ]
    );

    // A preference change, such as a default or a rename, keeps the
    // accounts as the device has them.
    let mut app = context_inspector_test_app(false);
    let registry = app.account_ui.registry.clone();
    let _ = app.update(Message::AccountUi(Action::Saved {
        origin: RegistrySaveOrigin::Requested,
        result: refused(ListHeld::Registry),
    }));
    assert_eq!(app.account_ui.registry, registry);
    let entries = app.notices.recent().collect::<Vec<_>>();
    assert!(
        matches!(entries.as_slice(), [entry] if entry.notice.severity == NoticeSeverity::Warning
            && entry.notice.message == "Another window was saving the account list, so the change to your accounts was not saved. Try again in a moment."),
        "{:?}",
        notice_messages(&app)
    );
}

#[test]
fn only_requested_account_save_failures_survive_the_daemon_health_banner() {
    let health = crate::daemon_health::State::Unreachable {
        since: std::time::SystemTime::UNIX_EPOCH,
    };
    let mut app = context_inspector_test_app(false);
    let reason = "the daemon closed the connection before responding";
    for (origin, expected) in [
        (RegistrySaveOrigin::Background, false),
        (RegistrySaveOrigin::Requested, true),
    ] {
        drop(app.update_account_ui(Action::Saved {
            origin,
            result: Err(RequestError::Failed(reason.into())),
        }));
        let notice = app.status.take().expect("the save outcome is reported");
        app.report_notice_under(notice, &health);
        assert_eq!(
            app.notices.recent().any(|entry| entry
                .notice
                .details
                .as_deref()
                .is_some_and(|d| d.contains(reason))),
            expected
        );
    }
}

/// A sign-in recovered from an earlier run is taken up quietly, but once
/// this run has reported on it, giving up on it says so rather than
/// leaving the report that cagents is still trying.
#[test]
fn a_recovered_sign_in_given_up_replaces_its_retry_warning() {
    for reported in [false, true] {
        let mut app = context_inspector_test_app(false);
        let key = pending_login(&mut app, 15);
        app.account_ui.logins[0].recovered = true;
        if reported {
            app.account_ui.logins[0].phase = LoginPhase::Settling;
            app.account_ui.logins[0].attempts = 1;
            let _ = app.update(Message::AccountUi(Action::LoginSettled {
                key,
                result: Err(RequestError::Failed("reply lost".into())),
            }));
            assert_eq!(app.notices.len(), 1);
        }
        app.account_ui.logins[0].attempts = LOGIN_ATTEMPTS - 1;
        app.account_ui.logins[0].next_check = 0;
        let _ = app.update(Message::AccountUi(Action::LoginTick));
        let _ = app.update(Message::AccountUi(Action::LoginVerified {
            key,
            outcome: Outcome::Failed("not now".into()),
        }));
        // One that was reported on stays, with a way to ask again.
        assert_eq!(app.account_ui.logins.len(), usize::from(reported));
        let notices = app
            .notices
            .recent()
            .map(|entry| entry.notice.message.as_str())
            .collect::<Vec<_>>();
        if reported {
            let gave_up = "Claude Code could not say which account signed in.";
            assert!(
                matches!(notices.as_slice(), [message] if message.starts_with(gave_up)),
                "{notices:?}"
            );
        } else {
            assert!(notices.is_empty(), "{notices:?}");
        }
    }
}

/// Each retry of a sign-in's save replaces the warning before it, and the
/// save that lands replaces the warning with a confirmation.
#[test]
fn a_saved_sign_in_replaces_its_retry_warning() {
    let mut app = context_inspector_test_app(false);
    // Confirmations count down only in the foreground window.
    app.refresh_ui.focused = true;
    let key = pending_login(&mut app, 14);
    for (attempt, error) in [(1, "auth terminal is still closing"), (2, "reply lost")] {
        app.account_ui.logins[0].phase = LoginPhase::Settling;
        app.account_ui.logins[0].attempts = attempt;
        let _ = app.update(Message::AccountUi(Action::LoginSettled {
            key,
            result: Err(RequestError::Failed(error.into())),
        }));
    }
    assert_eq!(
        app.notices.len(),
        1,
        "a retry replaces the warning before it"
    );
    let mut registry = app.account_ui.registry.clone();
    registry
        .register(
            registry::Registered {
                key,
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
    // The retry verified the home again and is saving it.
    app.account_ui.logins[0].phase = LoginPhase::Settling;
    let _ = app.update(Message::AccountUi(Action::LoginSettled {
        key,
        result: Ok(Box::new(Settled::Registered {
            registry,
            identity: None,
            snapshot: None,
        })),
    }));
    let notices = app
        .notices
        .recent()
        .map(|entry| (entry.notice.severity, entry.notice.message.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(
        notices,
        [(
            crate::app::NoticeSeverity::Success,
            "A Claude Code account was added."
        )]
    );
    // The confirmation retires on its own.
    let due = app
        .notices
        .next_expiry()
        .expect("a confirmation has a deadline");
    app.notices.expire(due);
    assert!(app.notices.is_empty());
}

#[test]
fn a_duplicate_sign_in_is_reported_and_not_listed() {
    let mut app = context_inspector_test_app(false);
    let system = signed_out(&mut app);
    let key = pending_login(&mut app, 13);
    app.account_ui.logins[0].phase = LoginPhase::Settling;
    let _ = app.update(Message::AccountUi(Action::LoginSettled {
        key,
        result: Ok(Box::new(Settled::Duplicate {
            existing: system.clone(),
            registry: None,
        })),
    }));
    assert!(app.account_ui.logins.is_empty());
    assert!(app.account_ui.registry.registered().is_empty());
    // The new sign-in went to a home of its own, so the account it
    // duplicates is as signed out as it was.
    let told = app.notices.recent().next().cloned().unwrap();
    assert!(
        told.notice
            .message
            .ends_with(" is already in cagents, but signed out. Choose Sign in again to use it."),
        "{}",
        told.notice.message
    );
    let [again] = &app.logged_actions(&told)[..] else {
        panic!("one way on");
    };
    assert_eq!(again.label, "Sign in again");
    assert!(matches!(
        &again.message,
        Message::AccountUi(Action::SignIn(id)) if *id == system
    ));
    let owner = app.account_ui.probe_owner(&system).unwrap();
    app.account_ui.preparing_logins.insert(owner);
    assert!(app.logged_actions(&told).is_empty(), "it is being opened");
}

/// What Omp would have recorded for one login's five-hour window.
fn recorded(service: &str, email: &str, used: f64, recorded_at: Millis) -> omp::Row {
    omp::Row {
        recorded_at: recorded_at as i64,
        service: service.into(),
        account_key: format!("oauth|email:{email}"),
        email: Some(email.into()),
        limit_id: "primary".into(),
        label: Some("5 Hour".into()),
        window_label: Some("5 Hours".into()),
        used_fraction: Some(used),
        status: Some("ok".into()),
        resets_at: None,
    }
}

fn brokered(app: &Cagents) -> Vec<&AccountState> {
    app.account_ui
        .accounts
        .iter()
        .filter(|state| state.account.is_brokered())
        .collect()
}

#[test]
fn omps_accounts_come_and_go_with_its_record_and_are_only_read() {
    let mut app = context_inspector_test_app(false);
    let now = now_ms();
    let both = omp::accounts(
        [
            recorded("openai-codex", "b@example.com", 0.5, now - 2_000),
            recorded("anthropic", "a@example.com", 0.25, now - 1_000),
        ],
        now,
    );
    let _ = app.update(Message::AccountUi(Action::OmpRead(History::Read(
        both.clone(),
    ))));
    let listed = brokered(&app);
    assert_eq!(listed.len(), 2);
    let (anthropic, codex) = (listed[0].id.clone(), listed[1].id.clone());
    // The login Omp used last leads, as the status bar's chip.
    assert_eq!(
        app.account_ui.display_name(listed[0]),
        "Anthropic · a@example.com"
    );
    assert!(listed.iter().all(|state| state.usage().present));
    let snapshot = listed[0].usage().snapshot.as_ref().unwrap();
    assert_eq!(snapshot.source, UsageSource::Recorded);
    assert_eq!(snapshot.windows[0].used, 0.25);
    assert!(app.status_bar().is_some());
    assert_eq!(
        app.popup_accounts()
            .filter(|account| account.account.provider == Provider::Omp)
            .count(),
        2
    );
    // Omp names and forgets its own accounts.
    let _ = app.update(Message::AccountUi(Action::Remove(anthropic.clone())));
    assert_eq!(app.account_ui.table.confirm_remove, None);
    let _ = app.update(Message::AccountUi(Action::Rename(anthropic.clone())));
    assert_eq!(app.account_ui.table.rename, None);
    // A record that cannot be read keeps what was read before it.
    let _ = app.update(Message::AccountUi(Action::OmpRead(History::Unreadable(
        "Omp's usage record is damaged".into(),
    ))));
    let state = app.account_ui.account(&anthropic).unwrap();
    assert!(state.usage().snapshot.is_some());
    assert_eq!(
        state.usage().failure.as_deref(),
        Some("Omp's usage record is damaged")
    );
    // A login the record no longer lists goes, and a read clears the
    // failure of those that stay.
    let _ = app.update(Message::AccountUi(Action::Popover(Some(codex.clone()))));
    let _ = app.update(Message::AccountUi(Action::OmpRead(History::Read(
        both.into_iter()
            .filter(|brokered| brokered.account.id() == anthropic)
            .collect(),
    ))));
    assert!(app.account_ui.account(&codex).is_none());
    assert_eq!(app.account_ui.popover, None);
    assert_eq!(
        app.account_ui.account(&anthropic).unwrap().usage().failure,
        None
    );
    let _ = app.update(Message::AccountUi(Action::OmpRead(History::Missing)));
    assert!(brokered(&app).is_empty());
    assert!(app.account_ui.omp.accounts.is_empty());
}

#[test]
fn omps_record_is_read_while_someone_looks_but_not_straight_after_a_read() {
    let now = 1_000_000;
    let mut record = OmpRecord::default();
    assert!(!record.due(Trigger::Manual, now, true), "nowhere to read");
    record.database = Some(PathBuf::from("/nonexistent/agent.db"));
    assert!(record.due(Trigger::Tick, now, true));
    assert!(!record.due(Trigger::Tick, now, false));
    assert!(record.due(Trigger::Manual, now, false));
    record.read_at = Some(now);
    assert!(!record.due(Trigger::Focus, now + OMP_REREAD - 1, true));
    assert!(record.due(Trigger::Tick, now + OMP_REREAD, true));
    assert!(record.due(Trigger::Manual, now + 1, true));
    record.reading = true;
    assert!(!record.due(Trigger::Manual, now + OMP_REREAD, true));
}

#[test]
fn refreshing_one_of_omps_accounts_reads_the_record_for_all_of_them() {
    let mut app = context_inspector_test_app(false);
    let now = now_ms();
    let _ = app.update(Message::AccountUi(Action::OmpRead(History::Read(
        omp::accounts(
            [
                recorded("anthropic", "a@example.com", 0.25, now - 1_000),
                recorded("xai-oauth", "c@example.com", 0.1, now - 3_000),
            ],
            now,
        ),
    ))));
    let id = brokered(&app)[0].id.clone();
    // A record that is no longer there is found out by the read.
    app.account_ui.omp.database = Some(PathBuf::from("/nonexistent/agent.db"));
    let _ = app.update(Message::AccountUi(Action::Refresh(id.clone())));
    assert!(app.account_ui.omp.reading);
    let later = now_ms();
    assert!(brokered(&app).iter().all(
        |state| state.schedule().in_flight(later) && !state.schedule().manual_ready(later)
    ));
    // A second request while the first is being read is the same read.
    let _ = app.update(Message::AccountUi(Action::Refresh(id)));
    assert!(app.account_ui.omp.reading);
    let _ = app.update(Message::AccountUi(Action::OmpRead(History::Missing)));
    assert!(!app.account_ui.omp.reading);
    assert!(brokered(&app).is_empty());
}

#[test]
fn a_record_omp_keeps_in_an_unknown_form_is_reported_before_any_account_is_read() {
    let mut app = context_inspector_test_app(false);
    let problem = "Omp's usage record is in a form cagents does not know";
    let _ = app.update(Message::AccountUi(Action::OmpRead(History::Unreadable(
        problem.into(),
    ))));
    assert!(brokered(&app).is_empty());
    assert_eq!(app.account_ui.omp_problem(), Some(problem));
    let _ = app.update(Message::AccountUi(Action::OmpRead(History::Missing)));
    assert_eq!(app.account_ui.omp_problem(), None);
}

/// A tick reads the record every few seconds, and a check that lands in
/// milliseconds is not worth showing that often.
#[test]
fn a_tick_reads_omps_record_without_showing_a_check_under_way() {
    let mut app = context_inspector_test_app(false);
    let now = now_ms();
    let _ = app.update(Message::AccountUi(Action::OmpRead(History::Read(
        omp::accounts(
            [recorded("anthropic", "a@example.com", 0.25, now - 1_000)],
            now,
        ),
    ))));
    app.refresh_ui.focused = true;
    app.account_ui.omp.database = Some(PathBuf::from("/nonexistent/agent.db"));
    app.account_ui.omp.read_at = None;
    assert!(app.read_omp(Trigger::Tick, now).is_some());
    assert!(app.account_ui.omp.reading);
    let state = brokered(&app)[0];
    assert!(!state.schedule().in_flight(now) && state.schedule().manual_ready(now));
}

#[test]
fn omps_record_is_read_at_start_apart_from_the_accounts_and_before_focus() {
    let mut app = context_inspector_test_app(false);
    app.refresh_ui.focused = false;
    app.account_ui.omp.database = Some(PathBuf::from("/nonexistent/agent.db"));
    let _ = app.load_accounts();
    assert!(app.account_ui.omp.reading);
    let _ = app.load_accounts();
    assert!(
        app.read_omp(Trigger::Manual, now_ms()).is_none(),
        "a read under way is not started again"
    );
}
#[test]
fn account_popover_header_reserves_actions_before_long_plan_metadata() {
    use iced::advanced::{clipboard, mouse};
    use iced::runtime::{UserInterface, user_interface::Cache};
    let mut renderer = crate::app::tests::headless_renderer();
    for plan in ["pro".to_owned(), "unrecognized_provider_plan_".repeat(64)] {
        let mut app = context_inspector_test_app(false);
        app.window_geometry.height = 600.0;
        let shown = app.account_ui.add_managed_fixture(Provider::Claude, 9913);
        let mut usage = UsageSnapshot::state(UsageStatus::Ok, "fixture", NOW);
        usage.plan = Some(plan.clone());
        app.account_ui
            .account_mut(&shown)
            .unwrap()
            .usage_for_test()
            .snapshot = Some(usage);
        let account = app.account_ui.account(&shown).unwrap();
        let content =
            app.account_popover_body(vec![app.account_details(account, NOW, Placement::Popover)]);
        let mut ui = UserInterface::build(
            content,
            iced::Size::new(320.0, 600.0),
            Cache::new(),
            &mut renderer,
        );
        ui.draw(
            &mut renderer,
            &cosmic::theme::active(),
            &iced::advanced::renderer::Style::default(),
            mouse::Cursor::Unavailable,
        );
        let tree = ui.a11y_nodes(mouse::Cursor::Unavailable);
        let control = |label: &str| {
            let found = tree
                .root()
                .iter()
                .chain(tree.children())
                .filter(|node| node.node().label() == Some(label))
                .collect::<Vec<_>>();
            assert_eq!(
                found.len(),
                1,
                "one actual {label} control for plan {plan:?}"
            );
            let bounds = found[0].node().bounds().expect("control geometry");
            iced::Rectangle {
                x: bounds.x0 as f32,
                y: bounds.y0 as f32,
                width: (bounds.x1 - bounds.x0) as f32,
                height: (bounds.y1 - bounds.y0) as f32,
            }
        };
        // Usage keeps itself current: the header offers no refresh.
        assert!(
            tree.root()
                .iter()
                .chain(tree.children())
                .all(|node| node.node().label() != Some("Check now")),
            "no refresh control for plan {plan:?}"
        );
        let popout = control("Open in the Accounts pane");
        {
            let bounds = popout;
            assert!(
                bounds.x.is_finite() && bounds.y.is_finite(),
                "finite target: {bounds:?}"
            );
            assert_eq!(
                bounds.width,
                design::COMPACT_CONTROL_SIZE,
                "full target for {plan:?}"
            );
            assert_eq!(bounds.height, design::COMPACT_CONTROL_SIZE);
            assert!(
                bounds.x >= 0.0
                    && bounds.x + bounds.width <= 320.0
                    && bounds.y >= 0.0
                    && bounds.y + bounds.height <= 600.0,
                "target stays inside actual320px popup: {bounds:?}"
            );
        }
        let point = popout.center();
        let mut messages = Vec::new();
        let _ = ui.update(
            &[
                iced::Event::Mouse(mouse::Event::CursorMoved { position: point }),
                iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            ],
            mouse::Cursor::Available(point),
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        assert!(
            matches!(messages.as_slice(), [Message::AccountUi(Action::OpenPane)]),
            "actual long-plan popout callbacks: {messages:?}"
        );
    }
}

/// The popover's figures keep themselves current, so its footer says how
/// old they are only once they are not. A failed check is the one place it
/// offers to ask again, and not while one runs.
#[test]
fn the_account_popover_says_how_old_figures_are_once_they_are_not_current() {
    use iced::advanced::{clipboard, mouse};
    use iced::runtime::{UserInterface, user_interface::Cache};
    let mut renderer = crate::app::tests::headless_renderer();
    let mut app = context_inspector_test_app(false);
    app.window_geometry.height = 600.0;
    let shown = app.account_ui.add_managed_fixture(Provider::Codex, 9914);
    let mut usage = UsageSnapshot::state(UsageStatus::Ok, "fixture", NOW - 3 * 60_000);
    usage.windows = vec![UsageWindow {
        key: "session".into(),
        kind: WindowKind::Session,
        label: "Session".into(),
        used: 0.4,
        resets_at: None,
        span_secs: None,
        binding: false,
    }];
    app.account_ui
        .account_mut(&shown)
        .unwrap()
        .usage_for_test()
        .snapshot = Some(usage);
    let mut render = |app: &Cagents| {
        let account = app.account_ui.account(&shown).unwrap();
        let content =
            app.account_popover_body(vec![app.account_details(account, NOW, Placement::Popover)]);
        let mut ui = UserInterface::build(
            content,
            iced::Size::new(320.0, 600.0),
            Cache::new(),
            &mut renderer,
        );
        ui.draw(
            &mut renderer,
            &cosmic::theme::active(),
            &iced::advanced::renderer::Style::default(),
            mouse::Cursor::Unavailable,
        );
        let tree = ui.a11y_nodes(mouse::Cursor::Unavailable);
        let labels = tree
            .root()
            .iter()
            .chain(tree.children())
            .filter_map(|node| {
                let bounds = node.node().bounds()?;
                Some((
                    node.node().label()?.to_owned(),
                    iced::Point::new(
                        ((bounds.x0 + bounds.x1) / 2.0) as f32,
                        ((bounds.y0 + bounds.y1) / 2.0) as f32,
                    ),
                ))
            })
            .collect::<Vec<_>>();
        let retry = labels
            .iter()
            .find(|(label, _)| label == "Try again")
            .map(|(_, point)| *point);
        let messages = retry.map(|point| {
            let mut messages = Vec::new();
            let _ = ui.update(
                &[
                    iced::Event::Mouse(mouse::Event::CursorMoved { position: point }),
                    iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                    iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                ],
                mouse::Cursor::Available(point),
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            messages
        });
        (
            labels
                .into_iter()
                .map(|(label, _)| label)
                .collect::<Vec<_>>(),
            messages,
        )
    };

    let (labels, retry) = render(&app);
    assert!(
        !labels.iter().any(|label| label.starts_with("Updated ")),
        "{labels:?}"
    );
    assert!(
        retry.is_none(),
        "current figures offer no check: {labels:?}"
    );
    assert!(!labels.iter().any(|label| label == "Check now"));

    let state = app.account_ui.account_mut(&shown).unwrap();
    state.usage_for_test().failure = Some("Codex did not answer".into());
    let (labels, retry) = render(&app);
    assert!(
        labels
            .iter()
            .any(|label| label == "Last check failed: Codex did not answer")
    );
    assert!(
        matches!(
            retry.as_deref(),
            Some([Message::AccountUi(Action::Refresh(id))]) if *id == shown
        ),
        "a failed check offers Try again: {labels:?} {retry:?}"
    );

    app.account_ui
        .account_mut(&shown)
        .unwrap()
        .schedule_for_test()
        .start(Trigger::Tick, NOW);
    let (labels, retry) = render(&app);
    assert!(
        labels
            .iter()
            .any(|label| label == "Updated 3 min ago · checking…"),
        "{labels:?}"
    );
    assert!(retry.is_none(), "no Try again while a check runs");

    // With no figures to date, the failure itself says a check runs.
    app.account_ui
        .account_mut(&shown)
        .unwrap()
        .usage_for_test()
        .snapshot = None;
    let (labels, retry) = render(&app);
    assert!(
        labels.iter().any(|label| label == "Checking again…"),
        "{labels:?}"
    );
    assert!(retry.is_none());
}

/// With no refresh control, an Accounts pane that comes back into view
/// in the focused window catches up as a return to the window does: it
/// finds the accounts again, then reads those whose figures are older
/// than a return accepts. One already in view, one whose figures are
/// fresh, and a window in the background read nothing.
#[test]
fn an_accounts_pane_coming_back_into_view_reads_what_a_return_would() {
    const MINUTE: Millis = 60_000;
    let mut app = context_inspector_test_app(false);
    app.settings.show_status_bar = false;
    app.active_workspace = Some("/repo".into());
    let registry = app.account_ui.registry.clone();
    drop(
        app.update(Message::AccountUi(Action::RegistryLoaded(Ok(Box::new(
            registry,
        ))))),
    );
    app.refresh_ui.focused = true;
    let installed = BTreeMap::from([(Provider::Codex, true), (Provider::Claude, true)]);
    let _ = app.update(Message::AccountUi(Action::OpenPane));
    finish_discovery(&mut app, installed.clone());
    // Every read under way answers with figures `age` old.
    let answer = |app: &mut Cagents, age: Millis| {
        let read_at = now_ms() - age;
        let ids = app
            .account_ui
            .accounts
            .iter()
            .map(|state| state.id.clone())
            .collect::<Vec<_>>();
        for id in ids {
            if let Some(request) = app.account_ui.pending_probe_for_test(&id) {
                drop(
                    app.update(Message::AccountUi(Action::ProbeFinished(request.answered(
                        Outcome::Answered {
                            identity: None,
                            catalog: None,
                            snapshot: Box::new(UsageSnapshot::state(
                                UsageStatus::Ok,
                                "fixture",
                                read_at,
                            )),
                        },
                        false,
                    )))),
                );
            }
            let state = app.account_ui.account_mut(&id).unwrap();
            state.queued = None;
            state.schedule_for_test().succeed(read_at);
        }
    };
    let reading = |app: &Cagents| {
        let now = now_ms();
        app.account_ui
            .accounts
            .iter()
            .filter(|state| state.schedule().in_flight(now))
            .count()
    };
    for _ in 0..3 {
        drop(app.new_native_chat(Provider::Codex, Some("/repo".into())));
    }
    let hide = |app: &mut Cagents| {
        app.workspace.resize_viewport(600.0);
        app.workspace.native_scroll(100_000.0, 600.0);
        assert!(!app.accounts_pane_on_screen());
        drop(app.catch_up_panes_shown_again());
    };
    let show = |app: &mut Cagents| {
        app.workspace.resize_viewport(2_400.0);
        app.workspace.native_scroll(0.0, 2_400.0);
        assert!(app.accounts_pane_on_screen());
        app.catch_up_panes_shown_again()
    };
    answer(&mut app, 6 * MINUTE);
    assert_eq!(reading(&app), 0);

    // A window in the background reads nothing while it stays there.
    hide(&mut app);
    app.refresh_ui.focused = false;
    let generation = app.account_ui.discovery_generation;
    assert!(show(&mut app).is_none());
    assert_eq!(app.account_ui.discovery_generation, generation);
    assert_eq!(reading(&app), 0);

    // Figures a return to the window would read are read once the pane
    // is in view in the focused window, after the accounts are found
    // again; not before, and not again while it stays in view.
    app.refresh_ui.focused = true;
    drop(
        app.catch_up_panes_shown_again()
            .expect("the pane catches up"),
    );
    assert!(app.account_ui.discovery_generation > generation);
    assert_eq!(reading(&app), 0, "found again before anything is read");
    finish_discovery(&mut app, installed.clone());
    assert!(reading(&app) > 0, "stale figures are read");
    assert!(
        app.catch_up_panes_shown_again().is_none(),
        "a pane already in view waits for its tick"
    );

    // Figures fresher than a return accepts are left alone, and with
    // nothing to read the accounts are not looked for either.
    answer(&mut app, 4 * MINUTE);
    hide(&mut app);
    let generation = app.account_ui.discovery_generation;
    drop(show(&mut app));
    assert_eq!(app.account_ui.discovery_generation, generation);
    assert_eq!(reading(&app), 0, "fresh figures are not read again");

    // Coming back to the window and so to the pane looks once, there.
    hide(&mut app);
    answer(&mut app, 6 * MINUTE);
    app.refresh_ui.focused = false;
    drop(app.accounts_focus_changed(false, false));
    drop(app.catch_up_panes_shown_again());
    app.refresh_ui.focused = true;
    drop(app.accounts_focus_changed(true, true));
    let generation = app.account_ui.discovery_generation;
    app.workspace.resize_viewport(2_400.0);
    app.workspace.native_scroll(0.0, 2_400.0);
    drop(app.catch_up_panes_shown_again());
    assert_eq!(app.account_ui.discovery_generation, generation);
    finish_discovery(&mut app, installed);
    assert!(reading(&app) > 0, "the return reads stale figures once");
}

#[test]
fn account_popover_scroll_reaches_last_account_inside_short_window() {
    use iced::advanced::{
        Layout, layout,
        widget::{Operation, Tree},
    };
    struct Metrics {
        bounds: iced::Rectangle,
        content: iced::Rectangle,
        y: f32,
    }
    impl Operation for Metrics {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn scrollable(
            &mut self,
            _: Option<&widget::Id>,
            bounds: iced::Rectangle,
            content: iced::Rectangle,
            translation: iced::Vector,
            _: &mut dyn iced::advanced::widget::operation::scrollable::Scrollable,
        ) {
            self.bounds = bounds;
            self.content = content;
            self.y = translation.y;
        }
    }
    let mut app = context_inspector_test_app(false);
    app.window_geometry.height = 600.0;
    let shown = app.account_ui.add_managed_fixture(Provider::Codex, 9910);
    for key in [9911, 9912] {
        app.account_ui.add_managed_fixture(Provider::Codex, key);
    }
    app.account_ui
        .account_mut(&shown)
        .unwrap()
        .usage_for_test()
        .identity = Some(Identity {
        email: Some("other-reported-login@example.test".into()),
        organization: None,
        plan: None,
        disputed_by: None,
    });
    let mut usage = UsageSnapshot::state(UsageStatus::Ok, "", NOW);
    usage.windows = [("session", 0.35), ("weekly", 0.55)]
        .into_iter()
        .map(|(key, used)| UsageWindow {
            key: key.into(),
            kind: account::WindowKind::Session,
            label: key.into(),
            used,
            resets_at: Some(i64::try_from(NOW + 86_400_000).unwrap()),
            span_secs: Some(5 * 3_600),
            binding: false,
        })
        .collect();
    app.account_ui
        .account_mut(&shown)
        .unwrap()
        .usage_for_test()
        .snapshot = Some(usage);
    let account = app.account_ui.account(&shown).unwrap();
    let mut element = app.account_popover_body(
        std::iter::once(app.account_details(account, NOW, Placement::Popover))
            .chain(app.account_popover_list(PopupScope::All))
            .collect(),
    );
    let renderer = crate::app::tests::headless_renderer();
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, iced::Size::new(1440.0, 600.0)),
    );
    assert!(node.size().height <= 600.0 - CHIP_HEIGHT);
    let mut measured = Metrics {
        bounds: iced::Rectangle::default(),
        content: iced::Rectangle::default(),
        y: 0.0,
    };
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut measured);
    assert!(
        measured.content.height > measured.bounds.height,
        "fixture exercises overflow"
    );
    let mut bottom = iced::advanced::widget::operation::scrollable::scroll_to::<()>(
        widget::Id::new("account-popover-list"),
        iced::widget::scrollable::AbsoluteOffset {
            x: None,
            y: Some(f32::MAX),
        },
    );
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut bottom);
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut measured);
    assert!(measured.y > 0.0);
    assert!(
        (measured.content.height - measured.y - measured.bounds.height).abs() < 1.0,
        "the final account reaches the visible viewport bottom"
    );
}

fn finish_discovery(app: &mut Cagents, installed: BTreeMap<Provider, bool>) {
    let restored = app
        .account_ui
        .accounts
        .iter()
        .filter(|state| !state.account.is_brokered())
        .map(|state| Restored {
            id: state.id.clone(),
            present: installed.get(&state.account.provider) == Some(&true),
            entry: None,
        })
        .collect();
    let _ = app.update(Message::AccountUi(Action::Located {
        generation: app.account_ui.discovery_generation,
        owners: app.account_ui.discovery_owners(),
        restored,
        installed,
    }));
}

#[test]
fn opening_and_returning_to_accounts_rediscovers_without_starting_a_probe_first() {
    let mut app = context_inspector_test_app(false);
    app.settings.show_status_bar = false;
    app.account_ui.installed.insert(Provider::Codex, false);
    // Startup's authoritative registry read admits automatic probes
    // before the window is focused.
    let registry = app.account_ui.registry.clone();
    drop(
        app.update(Message::AccountUi(Action::RegistryLoaded(Ok(Box::new(
            registry,
        ))))),
    );
    assert!(app.account_ui.registry_ready);
    app.refresh_ui.focused = true;
    let before = app.account_ui.discovery_generation;
    let _ = app.update(Message::AccountUi(Action::OpenPane));
    assert!(app.account_ui.discovery_generation > before);
    assert!(
        app.account_ui
            .accounts
            .iter()
            .all(|state| !state.schedule().in_flight(now_ms()))
    );
    finish_discovery(
        &mut app,
        BTreeMap::from([(Provider::Codex, true), (Provider::Claude, true)]),
    );
    assert_eq!(app.account_ui.provider_status(Provider::Codex), "Checking…");
    assert!(
        app.account_ui
            .accounts
            .iter()
            .any(|state| state.schedule().in_flight(now_ms()))
    );
    let generation = app.account_ui.discovery_generation;
    let _ = app.accounts_focus_changed(false, false);
    assert_eq!(app.account_ui.discovery_generation, generation);
    let _ = app.accounts_focus_changed(true, true);
    assert!(app.account_ui.discovery_generation > generation);
    finish_discovery(
        &mut app,
        BTreeMap::from([(Provider::Codex, false), (Provider::Claude, true)]),
    );
    assert_eq!(
        app.account_ui.provider_status(Provider::Codex),
        "Not installed"
    );
}

#[test]
fn explicit_refresh_waits_for_current_discovery_and_keeps_coalesced_manual_intent() {
    let mut app = context_inspector_test_app(false);
    app.refresh_ui.focused = true;
    let claude = Account::system(Provider::Claude).id();
    let codex = Account::system(Provider::Codex).id();
    for id in [&claude, &codex] {
        let state = app.account_ui.account_mut(id).unwrap();
        state.usage_for_test().present = true;
        state.usage_for_test().snapshot =
            Some(UsageSnapshot::state(UsageStatus::Ok, "history", now_ms()));
        state.schedule_for_test().observe(now_ms());
    }
    let _ = app.update(Message::AccountUi(Action::Refresh(claude.clone())));
    let older = app.account_ui.discovery_generation;
    let owners = app.account_ui.discovery_owners();
    let _ = app.update(Message::AccountUi(Action::Refresh(codex.clone())));
    assert!(app.account_ui.discovery_generation > older);
    assert_eq!(app.account_ui.discovery_manual.len(), 2);
    assert!(
        app.account_ui
            .accounts
            .iter()
            .all(|state| !state.schedule().in_flight(now_ms()))
    );
    let _ = app.update(Message::AccountUi(Action::Located {
        generation: older,
        owners,
        restored: Vec::new(),
        installed: BTreeMap::from([(Provider::Codex, false)]),
    }));
    assert_eq!(
        app.account_ui.discovery_manual.len(),
        2,
        "old read cannot spend either refresh"
    );
    finish_discovery(
        &mut app,
        BTreeMap::from([(Provider::Codex, true), (Provider::Claude, true)]),
    );
    assert!(app.account_ui.discovery_manual.is_empty());
    for id in [&claude, &codex] {
        let state = app.account_ui.account(id).unwrap();
        assert!(state.schedule().in_flight(now_ms()));
        assert!(
            !state.schedule().manual_ready(app.account_ui.now_ms),
            "current completion continues the manual, not a cache-eligible focus probe"
        );
        assert_eq!(
            state.usage().snapshot.as_ref().unwrap().detail.as_deref(),
            Some("history")
        );
    }
}

#[test]
fn queued_check_now_starts_when_the_running_account_is_forgotten() {
    let directory = tempfile::tempdir().unwrap();
    let provider = Provider::Codex;
    let key = uuid::Uuid::from_u128(2226);
    let running = Account::linked(provider, key, directory.path().to_path_buf()).id();
    let requested = Account::system(provider).id();

    for (visible, forgotten_here, another_refresh) in [
        (true, false, false),
        (false, false, false),
        (true, true, false),
        (false, true, false),
        (false, false, true),
    ] {
        let mut app = context_inspector_test_app(false);
        app.settings.show_status_bar = true;
        app.refresh_ui.focused = true;
        app.account_ui.set_cli_for_test(provider, true);
        let mut registry = app.account_ui.registry.clone();
        for provider in Account::PROVIDERS {
            registry.set_default(&Account::system(provider));
        }
        registry
            .link(provider, key, directory.path().to_path_buf(), None, None, 0)
            .unwrap();
        app.account_ui.set_registry(registry.clone());
        let now = now_ms();
        app.account_ui.now_ms = now;
        app.account_ui
            .set_session_usage_fixture(&requested, Some(20.0));
        app.account_ui
            .account_mut(&requested)
            .unwrap()
            .schedule_for_test()
            .observe(now);
        let installed = BTreeMap::from([(provider, true), (Provider::Claude, true)]);
        let task = app.probe_account(&running, Trigger::Manual, now).unwrap();
        drop(task);
        let old = app.account_ui.pending_probe_for_test(&running).unwrap();

        drop(app.update(Message::AccountUi(Action::Refresh(requested.clone()))));
        finish_discovery(&mut app, installed.clone());
        let state = app.account_ui.account(&requested).unwrap();
        assert_eq!(state.queued, Some(Trigger::Manual));
        assert!(state.probe.pending_for_test().is_none());

        app.settings.show_status_bar = visible;
        registry.unregister(key).unwrap();
        if forgotten_here {
            drop(app.update(Message::AccountUi(Action::Removed {
                id: running.clone(),
                result: Ok(Box::new((registry, None))),
            })));
        } else {
            drop(
                app.update(Message::AccountUi(Action::RegistryLoaded(Ok(Box::new(
                    registry,
                ))))),
            );
            if another_refresh {
                let claude = Account::system(Provider::Claude).id();
                drop(app.update(Message::AccountUi(Action::Refresh(claude.clone()))));
                assert!(app.account_ui.discovery_manual.contains_key(&claude));
            }
            finish_discovery(&mut app, installed);
        }
        assert!(app.account_ui.account(&running).is_none());
        let state = app.account_ui.account(&requested).unwrap();
        let check = state
            .probe
            .pending_for_test()
            .expect("the queued Try again starts even with fresh usage");
        assert_eq!(check.trigger(), Trigger::Manual);
        assert!(check.force());
        assert!(state.queued.is_none());

        drop(app.update(Message::AccountUi(Action::ProbeFinished(
            old.answered(Outcome::Busy, false),
        ))));
        assert!(
            app.account_ui
                .pending_probe_for_test(&requested)
                .unwrap()
                .same(&check)
        );
    }
}

#[test]
fn forgetting_a_running_account_does_not_start_a_hidden_automatic_check() {
    let directory = tempfile::tempdir().unwrap();
    let provider = Provider::Codex;
    let key = uuid::Uuid::from_u128(6869);
    let running = Account::linked(provider, key, directory.path().to_path_buf()).id();
    let waiting = Account::system(provider).id();
    let mut app = context_inspector_test_app(false);
    // With a project to choose, the start page lists no agents.
    app.sidebar_model = sidebar::test_support::panel_model();
    app.settings.show_status_bar = true;
    app.refresh_ui.focused = true;
    app.account_ui.set_cli_for_test(provider, true);
    let mut registry = app.account_ui.registry.clone();
    for provider in Account::PROVIDERS {
        registry.set_default(&Account::system(provider));
    }
    registry
        .link(provider, key, directory.path().to_path_buf(), None, None, 0)
        .unwrap();
    app.account_ui.set_registry(registry.clone());
    let now = now_ms();
    drop(app.probe_account(&running, Trigger::Manual, now).unwrap());
    assert!(app.probe_account(&waiting, Trigger::Focus, now).is_none());
    assert_eq!(
        app.account_ui.account(&waiting).unwrap().queued,
        Some(Trigger::Focus)
    );

    // With a second account, usage decides where new work starts, so it is
    // kept current whether or not it shows. A sole account decides nothing.
    app.settings.show_status_bar = false;
    assert!(app.accounts_surface_visible());
    registry.unregister(key).unwrap();
    drop(app.update(Message::AccountUi(Action::Removed {
        id: running.clone(),
        result: Ok(Box::new((registry, None))),
    })));
    assert!(!app.accounts_surface_visible());

    assert!(app.account_ui.account(&running).is_none());
    assert!(app.account_ui.pending_probe_for_test(&waiting).is_none());
    assert_eq!(
        app.account_ui.account(&waiting).unwrap().queued,
        Some(Trigger::Focus)
    );
}

#[test]
fn device_account_transport_failure_answers_a_queued_manual_refresh() {
    use crate::app::tests::{DAEMON_OUTAGE, DAEMON_OUTAGE_ERROR};

    for requested in [false, true] {
        let mut app = context_inspector_test_app(false);
        let id = Account::system(Provider::Codex).id();
        if requested {
            let owner = app.account_ui.account(&id).unwrap().owner;
            app.account_ui.discovery_manual.insert(id, owner);
        }
        let generation = app.account_ui.discovery_generation;
        drop(app.update_account_ui(Action::RemoteLoaded(
            generation,
            Err(DAEMON_OUTAGE_ERROR.into()),
        )));
        let notice = app.status.take().unwrap();
        assert!(
            notice
                .message
                .starts_with("Couldn't read the device's accounts")
        );
        assert_eq!(notice.replaced_by(&DAEMON_OUTAGE), !requested);
        assert!(app.account_ui.discovery_manual.is_empty());
    }
}

#[test]
fn offstrip_sign_in_transport_failure_answers_cancel_only() {
    use crate::app::tests::{DAEMON_OUTAGE, DAEMON_OUTAGE_ERROR};

    for requested in [false, true] {
        let (mut app, card, source) = offstrip_close_fixture();
        drop(app.update_account_ui(Action::OffstripClosed {
            card,
            requested,
            source: Box::new(source),
            result: Err(DAEMON_OUTAGE_ERROR.into()),
        }));
        let notice = app.status.take().unwrap();
        assert!(notice.message.starts_with("Couldn't stop the sign-in"));
        assert_eq!(notice.replaced_by(&DAEMON_OUTAGE), !requested);
        assert!(app.card_state(card).unwrap().existence.is_open());
    }
}

/// A change made to accounts that have changed on the device since is made
/// to those it has now, once, and undoes nothing there. One refused for
/// anything else is not sent again.
#[test]
fn a_change_to_a_devices_accounts_is_made_to_those_it_has_now() {
    use crate::device_service::{Operation, Reply};
    use std::cell::Cell;

    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path());
    let (theirs, mine) = (
        Account::system(Provider::Codex),
        Account::system(Provider::Claude),
    );
    let seen = store.load().unwrap();
    let updates = Cell::new(0);
    let refuses = Cell::new(false);
    let request = |operation| {
        let failed = |error: std::io::Error| RequestError::Failed(error.to_string());
        let now = store.load().map_err(failed)?;
        match operation {
            Operation::AccountsRead => {
                let snapshot = accounts_snapshot(now, BTreeMap::new());
                Ok(Reply::Accounts(serde_json::to_value(snapshot).unwrap()))
            }
            Operation::AccountsUpdate {
                expected_revision,
                registry,
            } => {
                updates.set(updates.get() + 1);
                if refuses.get() || expected_revision != now.revision() {
                    return Err(RequestError::Failed("not saved".into()));
                }
                let proposed: Registry = serde_json::from_value(registry).unwrap();
                let (saved, ()) = store
                    .update(|registry| *registry = proposed)
                    .map_err(failed)?;
                Ok(Reply::AccountRegistry(serde_json::to_value(saved).unwrap()))
            }
            _ => unreachable!(),
        }
    };
    let change = |registry: &mut Registry| registry.set_label(&mine, Some("Work".into()));

    store
        .update(|registry| registry.set_label(&theirs, Some("Home".into())))
        .unwrap();
    let saved = actions::save_on_device(seen, change, request).unwrap();
    assert_eq!(updates.get(), 2);
    assert_eq!(saved.label(&mine), Some("Work"));
    assert_eq!(saved.label(&theirs), Some("Home"));
    assert_eq!(saved, store.load().unwrap());

    refuses.set(true);
    assert_eq!(
        actions::save_on_device(saved, change, request).unwrap_err(),
        RequestError::Failed("not saved".into())
    );
    assert_eq!(updates.get(), 3);
}

fn accounts_snapshot(
    registry: Registry,
    installed: BTreeMap<Provider, bool>,
) -> crate::device_service::AccountSnapshot {
    crate::device_service::AccountSnapshot {
        registry,
        homes: None,
        system_homes: BTreeMap::new(),
        entries: BTreeMap::new(),
        cache_keys: BTreeMap::new(),
        catalogs: BTreeMap::new(),
        account_catalogs: BTreeMap::new(),
        installed,
        antigravity_bypass_accounts: Default::default(),
        supports_antigravity_resume_policy: true,
        new_agents: None,
        signed_out: Default::default(),
        turned_off: Default::default(),
        proven: Default::default(),
    }
}

#[test]
fn device_discovery_updates_cached_presence_before_releasing_manual_usage() {
    use crate::device_service::Operation;

    let mut app = context_inspector_test_app(false);
    app.refresh_ui.focused = true;
    let provider = Provider::Codex;
    let id = Account::system(provider).id();
    let state = app.account_ui.account_mut(&id).unwrap();
    state.usage_for_test().present = false;
    state.usage_for_test().failure =
        Some(format!("{} is not installed", probe::cli_name(provider)));
    state.usage_for_test().snapshot =
        Some(UsageSnapshot::state(UsageStatus::Ok, "cached", now_ms()));
    let owner = state.owner;
    app.account_ui.installed.insert(provider, false);
    app.account_ui.discovery_manual.insert(id.clone(), owner);
    let unavailable = Account::system(Provider::Claude).id();
    let state = app.account_ui.account_mut(&unavailable).unwrap();
    state.usage_for_test().present = false;
    state.usage_for_test().snapshot = Some(UsageSnapshot::state(
        UsageStatus::Unavailable,
        "no account home",
        now_ms(),
    ));
    app.account_ui.installed.insert(Provider::Claude, true);

    drop(app.load_device_accounts(Operation::AccountsRefresh));
    let generation = app.account_ui.discovery_generation;
    let snapshot = |installed| {
        accounts_snapshot(
            Registry::default(),
            BTreeMap::from([(provider, installed), (Provider::Claude, true)]),
        )
    };
    drop(app.update(Message::AccountUi(Action::RemoteLoaded(
        generation.wrapping_sub(1),
        Ok(Box::new(snapshot(false))),
    ))));
    assert_eq!(app.account_ui.discovery_manual.get(&id), Some(&owner));
    assert_eq!(app.account_ui.installed.get(&provider), Some(&false));

    drop(app.update(Message::AccountUi(Action::RemoteLoaded(
        generation,
        Ok(Box::new(snapshot(true))),
    ))));
    let state = app.account_ui.account(&id).unwrap();
    assert!(state.usage().present);
    assert!(state.usage().failure.is_none());
    assert_eq!(
        state.usage().snapshot.as_ref().unwrap().detail.as_deref(),
        Some("cached")
    );
    assert_eq!(app.account_ui.installed.get(&provider), Some(&true));
    assert!(app.account_ui.discovery_manual.is_empty());
    assert!(!state.schedule().manual_ready(app.account_ui.now_ms));

    let state = app.account_ui.account(&unavailable).unwrap();
    assert!(
        !state.usage().present,
        "installed CLI does not establish account presence"
    );
    assert!(!state.probe.inventory_invalidated_for_test());
    assert!(state.usage().absent_since.is_none());
    assert_eq!(
        state.usage().snapshot.as_ref().unwrap().status,
        UsageStatus::Unavailable
    );
}

#[test]
fn stale_startup_and_replaced_home_discovery_cannot_reverse_current_presence() {
    let root = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    let (key, id) = linked_logins(&mut app, root.path(), &["fixture@example.test"])
        .pop()
        .unwrap();
    let stale_registry = app.account_ui.registry.clone();
    let stale_generation = app.account_ui.discovery_generation;
    let _ = app.locate_accounts();
    finish_discovery(&mut app, BTreeMap::from([(Provider::Codex, true)]));
    let current = app.account_ui.discovery_generation;
    let _ = app.update(Message::AccountUi(Action::Loaded(Box::new(Loaded {
        generation: stale_generation,
        registry: Ok(stale_registry),
        restored: Vec::new(),
        catalogs: BTreeMap::new(),
        account_catalogs: BTreeMap::new(),
        installed: BTreeMap::from([(Provider::Codex, false)]),
        provisional: false,
    }))));
    assert_eq!(app.account_ui.discovery_generation, current);
    assert_eq!(app.account_ui.installed.get(&Provider::Codex), Some(&true));
    let owners = app.account_ui.discovery_owners();
    let old_owner = app.account_ui.account(&id).unwrap().owner;
    let replacement = root.path().join("replacement");
    std::fs::create_dir(&replacement).unwrap();
    let mut changed = app.account_ui.registry.clone();
    changed.unregister(key);
    changed
        .link(Provider::Codex, key, replacement, None, None, 2)
        .unwrap();
    let _ = app.update(Message::AccountUi(Action::RegistryLoaded(Ok(Box::new(
        changed,
    )))));
    assert_ne!(app.account_ui.account(&id).unwrap().owner, old_owner);
    // Equal generation cannot override the complete captured account/home owner vector.
    let _ = app.update(Message::AccountUi(Action::Located {
        generation: app.account_ui.discovery_generation,
        owners,
        restored: Vec::new(),
        installed: BTreeMap::from([(Provider::Codex, false)]),
    }));
    assert_eq!(app.account_ui.installed.get(&Provider::Codex), Some(&true));
    assert!(
        app.account_ui
            .account(&id)
            .unwrap()
            .usage()
            .snapshot
            .is_none()
    );

    // Persisted writes have increasing Store revisions. A delayed startup
    // snapshot must not restore the previous home or erase new pending work.
    let homes = Homes::at(root.path().join("managed"));
    let store = Store::at(root.path().join("registry"));
    let old_registry = app.account_ui.registry.clone();
    let (old_registry, ()) = store.update(|registry| *registry = old_registry).unwrap();
    app.account_ui.homes = Some(homes.clone());
    app.account_ui.set_registry(old_registry.clone());
    let old_generation = app.account_ui.discovery_generation;
    let newest_home = root.path().join("newest-home");
    std::fs::create_dir(&newest_home).unwrap();
    store
        .update(|registry| {
            registry.unregister(key);
            registry
                .link(Provider::Codex, key, newest_home.clone(), None, None, 3)
                .unwrap();
        })
        .unwrap();
    let (pending_key, _) = store
        .create_pending(&homes, Provider::Claude, 1, || {
            homes.create(Provider::Claude, None)
        })
        .unwrap();
    let current_registry = store.load().unwrap();
    assert!(current_registry.revision() > old_registry.revision());
    let _ = app.update(Message::AccountUi(Action::RegistryLoaded(Ok(Box::new(
        current_registry.clone(),
    )))));
    let current_owner = app.account_ui.account(&id).unwrap().owner;
    let _ = app.update(Message::AccountUi(Action::Loaded(Box::new(Loaded {
        generation: old_generation,
        registry: Ok(old_registry),
        restored: Vec::new(),
        catalogs: BTreeMap::new(),
        account_catalogs: BTreeMap::new(),
        installed: BTreeMap::from([(Provider::Codex, false)]),
        provisional: false,
    }))));
    assert_eq!(app.account_ui.registry, current_registry);
    assert_eq!(app.account_ui.registry, store.load().unwrap());
    assert_eq!(app.account_ui.account(&id).unwrap().owner, current_owner);
    assert_eq!(
        app.account_ui.account(&id).unwrap().account.resolved_home(),
        Some(newest_home)
    );
    assert!(
        app.account_ui
            .registry
            .pending()
            .iter()
            .any(|pending| pending.key == pending_key)
    );
    assert_eq!(app.account_ui.installed.get(&Provider::Codex), Some(&true));
}

#[test]
fn disappearing_cli_keeps_last_usage_but_late_probe_cannot_restore_availability() {
    let mut app = context_inspector_test_app(false);
    let id = app.account_ui.add_managed_fixture(Provider::Codex, 909);
    let old = UsageSnapshot::state(UsageStatus::Ok, "last known", now_ms());
    let owner = app.account_ui.account(&id).unwrap().owner;
    {
        let state = app.account_ui.account_mut(&id).unwrap();
        state.usage_for_test().present = true;
        state.usage_for_test().snapshot = Some(old.clone());
    }
    let ticket = app
        .account_ui
        .begin_probe_for_test(&id, Trigger::Focus, now_ms());
    let _ = app.locate_accounts();
    finish_discovery(&mut app, BTreeMap::from([(Provider::Codex, false)]));
    let state = app.account_ui.account(&id).unwrap();
    assert!(!state.usage().present);
    assert_eq!(state.usage().snapshot.as_ref(), Some(&old));
    assert_eq!(
        state.usage().failure.as_deref(),
        Some("Codex is not installed")
    );
    let _ = app.update(Message::AccountUi(Action::ProbeFinished(ticket.answered(
        Outcome::Answered {
            identity: Some(Identity::default()),
            catalog: None,
            snapshot: Box::new(UsageSnapshot::state(
                UsageStatus::Ok,
                "late old executable",
                now_ms(),
            )),
        },
        false,
    ))));
    let state = app.account_ui.account(&id).unwrap();
    assert!(!state.usage().present);
    assert_eq!(state.usage().snapshot.as_ref(), Some(&old));
    assert_eq!(
        state.usage().failure.as_deref(),
        Some("Codex is not installed")
    );
    assert!(!state.schedule().in_flight(now_ms()));
    let manual_before = state.schedule().manual_ready_at();
    app.refresh_ui.focused = true;
    for tick in 1..=3 {
        let now = now_ms() + tick * schedule::REFRESH_INTERVAL;
        assert!(app.probe_account(&id, Trigger::Tick, now).is_none());
        assert!(app.probe_account(&id, Trigger::Focus, now).is_none());
        assert!(app.probe_account(&id, Trigger::Manual, now).is_none());
        let state = app.account_ui.account(&id).unwrap();
        assert!(!state.schedule().in_flight(now));
        assert_eq!(state.schedule().manual_ready_at(), manual_before);
    }
    // An explicit request still refreshes discovery, but missing metadata
    // does not start/abandon a probe or manufacture a manual debounce.
    let _ = app.update(Message::AccountUi(Action::Refresh(id.clone())));
    finish_discovery(&mut app, BTreeMap::from([(Provider::Codex, false)]));
    assert_eq!(
        app.account_ui
            .account(&id)
            .unwrap()
            .schedule()
            .manual_ready_at(),
        manual_before
    );
    assert!(
        !app.account_ui
            .account(&id)
            .unwrap()
            .schedule()
            .in_flight(now_ms())
    );
    let _ = app.update(Message::AccountUi(Action::Refresh(id.clone())));
    finish_discovery(&mut app, BTreeMap::from([(Provider::Codex, true)]));
    let state = app.account_ui.account(&id).unwrap();
    assert!(state.usage().present);
    assert!(state.usage().failure.is_none());
    assert_eq!(state.usage().snapshot.as_ref(), Some(&old));
    assert!(
        state.schedule().in_flight(now_ms()),
        "reappearance continues the explicit manual request"
    );
    assert!(state.schedule().manual_ready_at().is_some());
    assert!(!state.schedule().manual_ready(app.account_ui.now_ms));
    assert_eq!(
        state.owner, owner,
        "CLI detection does not replace account ownership"
    );
}

#[test]
fn live_usage_during_cli_absence_keeps_discovery_authority_and_rejects_late_probes() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    app.account_ui.cache = Some(Cache::at(directory.path()));
    let id = app.account_ui.add_managed_fixture(Provider::Claude, 910);
    let recipe = recipe_on(&app, &id);
    let owner = app.account_ui.account(&id).unwrap().owner;
    let account = app.account_ui.account(&id).unwrap().account.clone();
    let registry = app.account_ui.registry.clone();
    let now = now_ms();
    {
        let state = app.account_ui.account_mut(&id).unwrap();
        state.usage_for_test().present = true;
        state.usage_for_test().snapshot = Some(UsageSnapshot::state(
            UsageStatus::Ok,
            "previous usage",
            now - 1,
        ));
    }
    let late = app
        .account_ui
        .begin_probe_for_test(&id, Trigger::Focus, now);
    app.account_ui
        .account_mut(&id)
        .unwrap()
        .schedule_for_test()
        .await_login(now);
    let _ = app.locate_accounts();
    finish_discovery(&mut app, BTreeMap::from([(Provider::Claude, false)]));
    let _ = app.account_reported(Provider::Claude, &recipe, vec![(claude_report(0.43), now)]);
    let state = app.account_ui.account(&id).unwrap();
    let live = state.usage().snapshot.clone().unwrap();
    assert_eq!(live.source, UsageSource::Live);
    assert_eq!(live.observed_at, now);
    assert!((live.windows[0].used - 0.43).abs() < 1e-6);
    assert!(
        !state.usage().present,
        "the still-running actor does not rediscover a CLI"
    );
    assert_eq!(
        state.usage().failure.as_deref(),
        Some("Claude Code is not installed")
    );
    assert!(
        !state.schedule().awaiting_login(now),
        "live figures still settle login watching"
    );
    assert!(app.account_ui.live_unsaved.contains(&id));
    assert!(app.account_ui.saving_live);
    assert_eq!(state.account, account);
    assert_eq!(app.account_ui.registry, registry);

    // Rejection depends on discovery, not mutable user-facing diagnostics.
    app.account_ui
        .account_mut(&id)
        .unwrap()
        .usage_for_test()
        .failure = Some("another diagnostic".into());
    let _ = app.update(Message::AccountUi(Action::ProbeFinished(
        late.clone().answered(
            Outcome::Answered {
                identity: Some(Identity::default()),
                catalog: None,
                snapshot: Box::new(UsageSnapshot::state(
                    UsageStatus::Ok,
                    "late old executable",
                    now + 1,
                )),
            },
            false,
        ),
    )));
    let state = app.account_ui.account(&id).unwrap();
    assert!(!state.usage().present);
    assert_eq!(state.usage().snapshot.as_ref(), Some(&live));
    assert_eq!(state.usage().failure.as_deref(), Some("another diagnostic"));
    assert!(state.usage().identity.is_none());
    assert!(!state.schedule().in_flight(now));
    assert_eq!(state.owner, owner);
    assert!(app.probe_account(&id, Trigger::Manual, now).is_none());

    // Fresh discovery can restore presence, but never admits another owner.
    let _ = app.locate_accounts();
    finish_discovery(&mut app, BTreeMap::from([(Provider::Claude, true)]));
    assert!(app.account_ui.account(&id).unwrap().usage().present);
    let fresh = UsageSnapshot::state(UsageStatus::Ok, "fresh executable", now + 2);
    let ticket = app
        .account_ui
        .begin_probe_for_test(&id, Trigger::Focus, now_ms());
    let answer = |request: Request| {
        Message::AccountUi(Action::ProbeFinished(request.answered(
            Outcome::Answered {
                identity: None,
                catalog: None,
                snapshot: Box::new(fresh.clone()),
            },
            false,
        )))
    };
    let _ = app.update(answer(late));
    assert_eq!(
        app.account_ui
            .account(&id)
            .unwrap()
            .usage()
            .snapshot
            .as_ref(),
        Some(&live)
    );
    let _ = app.update(answer(ticket));
    let state = app.account_ui.account(&id).unwrap();
    assert!(state.usage().present);
    assert!(state.usage().failure.is_none());
    assert_eq!(state.usage().snapshot.as_ref(), Some(&fresh));
    assert_eq!(state.owner, owner);
    assert_eq!(state.account, account);
    assert_eq!(app.account_ui.registry, registry);

    // Unknown or positive installation retains the established live-report behavior.
    for installed in [None, Some(true)] {
        let mut app = context_inspector_test_app(false);
        let id = app.account_ui.add_managed_fixture(Provider::Claude, 911);
        let recipe = recipe_on(&app, &id);
        app.account_ui.installed.remove(&Provider::Claude);
        if let Some(installed) = installed {
            app.account_ui.installed.insert(Provider::Claude, installed);
        }
        let state = app.account_ui.account_mut(&id).unwrap();
        state.usage_for_test().present = false;
        state.usage_for_test().failure = Some("previous failure".into());
        state.usage_for_test().snapshot = Some(UsageSnapshot::state(
            UsageStatus::Ok,
            "previous usage",
            now - 1,
        ));
        let _ = app.account_reported(Provider::Claude, &recipe, vec![(claude_report(0.5), now)]);
        let state = app.account_ui.account(&id).unwrap();
        assert!(state.usage().present);
        assert!(state.usage().failure.is_none());
        assert_eq!(
            state.usage().snapshot.as_ref().unwrap().source,
            UsageSource::Live
        );
    }
}

#[test]
fn live_usage_cannot_restore_an_account_whose_home_discovery_found_missing() {
    let mut app = context_inspector_test_app(false);
    let id = app.account_ui.add_managed_fixture(Provider::Claude, 912);
    let recipe = recipe_on(&app, &id);
    let now = now_ms();
    {
        // An earlier probe read this account's usage.
        let state = app.account_ui.account_mut(&id).unwrap();
        state.usage_for_test().present = true;
        let mut probed = UsageSnapshot::state(UsageStatus::Ok, "", now - 60_000);
        probed.detail = None;
        state.usage_for_test().snapshot = Some(probed);
    }
    // The CLI remains installed, but this account's home was moved aside.
    let _ = app.locate_accounts();
    let restored = app
        .account_ui
        .accounts
        .iter()
        .filter(|state| !state.account.is_brokered())
        .map(|state| Restored {
            id: state.id.clone(),
            present: state.id != id,
            entry: None,
        })
        .collect();
    let _ = app.update(Message::AccountUi(Action::Located {
        generation: app.account_ui.discovery_generation,
        owners: app.account_ui.discovery_owners(),
        restored,
        installed: BTreeMap::from([(Provider::Claude, true)]),
    }));
    assert!(!app.account_ui.account(&id).unwrap().usage().present);

    // A conversation still running from that home keeps reporting usage.
    let _ = app.account_reported(Provider::Claude, &recipe, vec![(claude_report(0.4), now)]);
    let state = app.account_ui.account(&id).unwrap();
    assert_eq!(
        state.usage().snapshot.as_ref().unwrap().source,
        UsageSource::Live
    );
    assert!(
        !state.usage().present,
        "live usage does not prove the home exists"
    );

    // Only a fresh discovery that finds the home again restores it.
    let _ = app.locate_accounts();
    finish_discovery(&mut app, BTreeMap::from([(Provider::Claude, true)]));
    assert!(app.account_ui.account(&id).unwrap().usage().present);
}

#[test]
fn a_failed_system_check_cannot_keep_a_missing_account_in_the_table() {
    let provider = Provider::Claude;
    let id = Account::system(provider).id();
    let mut app = context_inspector_test_app(false);
    let managed = app.account_ui.add_managed_fixture(provider, 2226);
    app.account_ui.set_cli_for_test(provider, true);
    let listed = |app: &Cagents| table::row_ids_for_test(&app.account_ui, provider);
    let fail = |ticket: Request| {
        Message::AccountUi(Action::ProbeFinished(ticket.answered(
            Outcome::Failed("The provider returned no usable quota".into()),
            false,
        )))
    };
    // The first failed check still gives the reader a row with a retry.
    let before = now_ms().saturating_sub(60_000);
    let initial = app
        .account_ui
        .begin_probe_for_test(&id, Trigger::Manual, before);
    drop(app.update(fail(initial)));
    assert!(listed(&app).contains(&id));

    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("claude-home");
    let account = Account {
        provider,
        home: account::AccountHome::SystemAt { path: home.clone() },
    };
    let discover = |app: &mut Cagents| {
        let installed = BTreeMap::from([(provider, true)]);
        let restored = restore(
            std::slice::from_ref(&account),
            None,
            now_ms(),
            &installed,
            false,
        );
        drop(app.locate_accounts());
        drop(app.update(Message::AccountUi(Action::Located {
            generation: app.account_ui.discovery_generation,
            owners: app.account_ui.discovery_owners(),
            restored,
            installed,
        })));
    };
    // A symlink loop deterministically represents a failed metadata
    // inspection even when the tests run as root.
    std::os::unix::fs::symlink("claude-home", &home).unwrap();
    discover(&mut app);
    assert!(listed(&app).contains(&id));
    assert!(
        app.account_ui
            .account(&id)
            .unwrap()
            .usage()
            .absent_since
            .is_none()
    );

    let pending = app
        .account_ui
        .begin_probe_for_test(&id, Trigger::Manual, before + 1_000);
    std::fs::remove_file(&home).unwrap();
    discover(&mut app);
    assert!(!listed(&app).contains(&id));
    drop(app.update(fail(pending)));
    assert!(!listed(&app).contains(&id));
    assert!(listed(&app).contains(&managed));

    std::fs::create_dir(&home).unwrap();
    discover(&mut app);
    assert!(listed(&app).contains(&id));

    let incomplete = BTreeMap::from([(provider, false)]);
    assert!(restore(&[account], None, now_ms(), &incomplete, true).is_empty());
    app.account_ui.installed = incomplete;
    app.account_ui.installed_provisional = true;
    assert!(listed(&app).contains(&id));
}

#[test]
fn only_a_probe_started_after_discovery_can_restore_a_missing_home() {
    let mut app = context_inspector_test_app(false);
    let id = app.account_ui.add_managed_fixture(Provider::Claude, 913);
    let answer = |ticket: Request, status| {
        Message::AccountUi(Action::ProbeFinished(ticket.answered(
            Outcome::Answered {
                catalog: None,
                identity: None,
                snapshot: Box::new(UsageSnapshot::state(status, "", now_ms())),
            },
            false,
        )))
    };
    let missing = |app: &mut Cagents| {
        let _ = app.locate_accounts();
        let restored = app
            .account_ui
            .accounts
            .iter()
            .filter(|state| !state.account.is_brokered())
            .map(|state| Restored {
                id: state.id.clone(),
                present: state.id != id,
                entry: None,
            })
            .collect();
        let _ = app.update(Message::AccountUi(Action::Located {
            generation: app.account_ui.discovery_generation,
            owners: app.account_ui.discovery_owners(),
            restored,
            installed: BTreeMap::from([(Provider::Claude, true)]),
        }));
    };

    // A probe already running when discovery found the home missing
    // describes the home as it was.
    let before = now_ms().saturating_sub(1_000);
    let probe = app
        .account_ui
        .begin_probe_for_test(&id, Trigger::Focus, before);
    missing(&mut app);
    let _ = app.update(answer(probe, UsageStatus::Ok));
    assert!(!app.account_ui.account(&id).unwrap().usage().present);

    // The probe discovery starts next confirms the home is not set up.
    let after = now_ms();
    let probe = app
        .account_ui
        .begin_probe_for_test(&id, Trigger::Focus, after);
    let _ = app.update(answer(probe, UsageStatus::Unavailable));
    assert!(!app.account_ui.account(&id).unwrap().usage().present);

    // Once the home is back, a later probe that reaches the CLI restores
    // it, and live usage can again clear a failure.
    let probe = app
        .account_ui
        .begin_probe_for_test(&id, Trigger::Focus, now_ms());
    let _ = app.update(answer(probe, UsageStatus::Ok));
    let state = app.account_ui.account(&id).unwrap();
    assert!(state.usage().present);
    assert_eq!(state.usage().absent_since, None);
    app.account_ui
        .account_mut(&id)
        .unwrap()
        .usage_for_test()
        .failure = Some("timed out".into());
    let recipe = recipe_on(&app, &id);
    let _ = app.account_reported(
        Provider::Claude,
        &recipe,
        vec![(claude_report(0.4), now_ms() + 1_000)],
    );
    assert_eq!(app.account_ui.account(&id).unwrap().usage().failure, None);
}

#[test]
fn a_manual_refresh_survives_account_changes_during_its_discovery() {
    let root = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    app.refresh_ui.focused = true;
    let mut linked = linked_logins(
        &mut app,
        root.path(),
        &["kept@example.test", "removed@example.test"],
    );
    let (removed_key, _) = linked.pop().unwrap();
    let (_, kept) = linked.pop().unwrap();
    {
        let state = app.account_ui.account_mut(&kept).unwrap();
        state.usage_for_test().present = true;
        state.usage_for_test().snapshot =
            Some(UsageSnapshot::state(UsageStatus::Ok, "history", now_ms()));
        state.schedule_for_test().observe(now_ms());
    }
    let _ = app.update(Message::AccountUi(Action::Refresh(kept.clone())));
    let generation = app.account_ui.discovery_generation;
    let owners = app.account_ui.discovery_owners();
    // Another account's removal lands before this discovery answers.
    let mut changed = app.account_ui.registry.clone();
    changed.unregister(removed_key);
    let _ = app.update(Message::AccountUi(Action::RegistryLoaded(Ok(Box::new(
        changed,
    )))));
    assert_ne!(owners, app.account_ui.discovery_owners());
    let _ = app.update(Message::AccountUi(Action::Located {
        generation,
        owners,
        restored: Vec::new(),
        installed: BTreeMap::from([(Provider::Codex, true)]),
    }));
    assert!(
        app.account_ui.discovery_generation > generation,
        "the outdated result asks again instead of being dropped"
    );
    assert!(app.account_ui.discovery_manual.contains_key(&kept));
    finish_discovery(&mut app, BTreeMap::from([(Provider::Codex, true)]));
    assert!(app.account_ui.discovery_manual.is_empty());
    assert!(
        app.account_ui
            .account(&kept)
            .unwrap()
            .schedule()
            .in_flight(now_ms()),
        "the retained Try again still probes the kept account"
    );
}

#[test]
fn a_prepared_login_keeps_the_path_that_selected_its_program() {
    let account = Account::system(Provider::Codex);
    let old = std::ffi::OsString::from("/old/node/bin:/old/cli/bin");
    let new = std::ffi::OsString::from("/new/node/bin:/new/cli/bin");
    let prepared = login_launch_with_path(
        &account,
        Path::new("/old/cli/bin/codex"),
        "/private/home".into(),
        true,
        Some(&old),
    )
    .unwrap();
    let later = login_launch_with_path(
        &account,
        Path::new("/new/cli/bin/codex"),
        "/private/home".into(),
        true,
        Some(&new),
    )
    .unwrap();
    assert_eq!(prepared.program, "/old/cli/bin/codex");
    assert_eq!(
        prepared.environment.get("PATH").map(String::as_str),
        old.to_str()
    );
    assert_eq!(
        later.environment.get("PATH").map(String::as_str),
        new.to_str()
    );
    assert_eq!(prepared.arguments, later.arguments);
    assert_eq!(prepared.unset_environment, later.unset_environment);
}

async fn lifecycle_message(task: Task<Message>) -> Message {
    use cosmic::iced::futures::StreamExt;
    // The local link test runs an `agy --version` subprocess with its own
    // deadline, then waits for registry work. Leave headroom for both on a
    // busy host so this guard only catches a stuck lifecycle task.
    tokio::time::timeout(Duration::from_secs(60), async {
        let mut stream = iced::runtime::task::into_stream(task).expect("lifecycle task");
        let action = stream.next().await.expect("one completion");
        assert!(
            stream.next().await.is_none(),
            "no hidden follow-up operation"
        );
        match action {
            iced::runtime::Action::Output(cosmic::Action::App(message)) => message,
            _ => panic!("only the captured account completion is emitted"),
        }
    })
    .await
    .expect("account lifecycle task did not finish within 60 seconds")
}

#[tokio::test]
async fn selected_daemon_removal_refusal_keeps_managed_history_and_linked_forget_keeps_files() {
    use std::os::unix::fs::MetadataExt;
    use std::sync::{Arc, Mutex};

    let directory = tempfile::tempdir().unwrap();
    let homes = Homes::at(directory.path().join("accounts"));
    let store = Store::at(directory.path().join("registry"));
    let (key, home) = store
        .create_pending(&homes, Provider::Codex, 1, || {
            homes.create(Provider::Codex, None)
        })
        .unwrap();
    std::fs::write(home.join("history.jsonl"), b"synthetic managed history").unwrap();
    let managed = Account::managed(Provider::Codex, key, home.clone());
    let (registry, registered) = store
        .update(|registry| {
            registry.register(
                registry::Registered {
                    key,
                    provider: Provider::Codex,
                    linked_home: None,
                    label: None,
                    email: Some("fixture@example.test".into()),
                    organization: None,
                    added_at: 1,
                },
                &[],
            )
        })
        .unwrap();
    registered.unwrap();
    assert!(registry.find(key).is_some());
    let linked_home = directory.path().join("linked");
    std::fs::create_dir(&linked_home).unwrap();
    std::fs::write(
        linked_home.join("history.jsonl"),
        b"synthetic linked history",
    )
    .unwrap();
    let linked_key = uuid::Uuid::new_v4();
    store
        .update(|registry| {
            registry.link(
                Provider::Codex,
                linked_key,
                linked_home.clone(),
                None,
                Some(&homes),
                2,
            )
        })
        .unwrap()
        .1
        .unwrap();
    store
        .update(|registry| {
            registry.set_default(&managed);
            registry.set_project_default(&directory.path().join("project"), &managed);
        })
        .unwrap();
    let linked = Account::linked(Provider::Codex, linked_key, linked_home.clone());
    let parked = home
        .parent()
        .unwrap()
        .join(format!(".removing-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&parked).unwrap();
    std::fs::write(parked.join("old-history"), b"unrelated interrupted removal").unwrap();
    let original = store.load().unwrap();
    let inode = home.metadata().unwrap().ino();
    let mut app = context_inspector_test_app(false);
    app.account_ui = State::new(None, Some(store.clone()), Some(homes.clone())).into();
    app.account_ui.set_registry(original.clone());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let expected = managed.id();
    let task = app.remove_account_via(managed.id(), move |operation| {
        assert_eq!(
            operation,
            account::remote::Operation::Remove { id: expected }
        );
        seen.lock().unwrap().push(operation);
        Err(RequestError::Failed(
            "File deletion is not available in this build. Your account and its files were kept."
                .into(),
        ))
    });
    assert!(
        requests.lock().unwrap().is_empty(),
        "no synchronous local deletion"
    );
    // Changing the open account cannot retarget the captured request.
    app.account_ui.popover = Some(linked.id());
    let message = lifecycle_message(task).await;
    assert!(
        matches!(&message, Message::AccountUi(Action::Removed { id, result: Err(RequestError::Failed(reason)) }) if *id == managed.id() && reason.contains("files were kept"))
    );
    drop(app.update(message));
    assert_eq!(app.account_ui.registry, original);
    assert_eq!(store.load().unwrap(), original);
    assert!(app.account_ui.account(&managed.id()).is_some());
    assert!(app.account_ui.removing.is_empty());
    assert_eq!(home.metadata().unwrap().ino(), inode);
    assert_eq!(
        std::fs::read(home.join("history.jsonl")).unwrap(),
        b"synthetic managed history"
    );
    assert_eq!(
        std::fs::read(parked.join("old-history")).unwrap(),
        b"unrelated interrupted removal"
    );

    // A linked home still requires admission; refusal keeps metadata and files.
    let seen = requests.clone();
    let task = app.remove_account_via(linked.id(), move |operation| {
        seen.lock().unwrap().push(operation);
        Err(RequestError::Failed(
            "This home still belongs to a hosted process".into(),
        ))
    });
    drop(app.update(lifecycle_message(task).await));
    assert_eq!(app.account_ui.registry, original);
    assert_eq!(store.load().unwrap(), original);
    assert!(app.account_ui.account(&linked.id()).is_some());
    // The synthetic metadata backend models a successful reserved forget;
    // real physical-owner admission is covered by the existing HOST tests.
    let backend = store.clone();
    let seen = requests.clone();
    let expected = linked.id();
    let task = app.remove_account_via(linked.id(), move |operation| {
        assert_eq!(
            operation,
            account::remote::Operation::Remove { id: expected }
        );
        seen.lock().unwrap().push(operation);
        let (registry, removed) = backend
            .update(|registry| registry.unregister(linked_key))
            .unwrap();
        assert!(removed.is_some());
        Ok((registry, None))
    });
    let message = lifecycle_message(task).await;
    assert!(
        matches!(&message, Message::AccountUi(Action::Removed { id, result: Ok(removed) }) if *id == linked.id() && removed.1.is_none())
    );
    drop(app.update(message));
    assert!(app.account_ui.account(&linked.id()).is_none());
    assert!(app.account_ui.account(&managed.id()).is_some());
    assert_eq!(app.account_ui.registry, store.load().unwrap());
    assert_eq!(
        app.account_ui
            .registry
            .default_account(Provider::Codex, Some(&homes))
            .id(),
        managed.id()
    );
    assert_eq!(
        app.account_ui
            .registry
            .project_choice(&directory.path().join("project"), Provider::Codex),
        Some(key.to_string().as_str())
    );
    assert_eq!(
        *requests.lock().unwrap(),
        vec![
            account::remote::Operation::Remove { id: managed.id() },
            account::remote::Operation::Remove { id: linked.id() },
            account::remote::Operation::Remove { id: linked.id() },
        ]
    );
    assert_eq!(
        std::fs::read(linked_home.join("history.jsonl")).unwrap(),
        b"synthetic linked history"
    );
    assert_eq!(
        std::fs::read(home.join("history.jsonl")).unwrap(),
        b"synthetic managed history"
    );
    assert_eq!(
        std::fs::read(parked.join("old-history")).unwrap(),
        b"unrelated interrupted removal"
    );
    assert!(
        iced::runtime::task::into_stream(app.remove_account_via(linked.id(), |_| panic!(
            "missing row cannot issue another request"
        )))
        .is_none()
    );
}

/// Removing an account cagents made asks what becomes of its saved chats,
/// then archives it, copying them to the account that was chosen.
#[tokio::test]
async fn a_managed_account_is_archived_with_its_chats_where_the_person_chose() {
    use crate::account::remote::{Archived, Operation, RemovalPlan};
    let mut app = context_inspector_test_app(false);
    let source = app.account_ui.add_managed_fixture(Provider::Claude, 71);
    let target = app.account_ui.add_managed_fixture(Provider::Claude, 72);
    let other = app.account_ui.add_managed_fixture(Provider::Codex, 73);
    let offered: Vec<AccountId> = {
        let state = &app.account_ui;
        state
            .copy_targets(state.account(&source).unwrap())
            .map(|account| account.id.clone())
            .collect()
    };
    assert!(offered.contains(&target));
    assert!(!offered.contains(&source) && !offered.contains(&other));

    drop(app.update(Message::AccountUi(Action::Remove(source.clone()))));
    assert_eq!(
        app.account_ui.table.confirm_chats,
        table::SavedChats::Counting
    );
    // A count that arrives for another account's question isn't this one's.
    drop(app.update(Message::AccountUi(Action::RemovalPlanned {
        id: target.clone(),
        result: Ok(RemovalPlan { conversations: 3 }),
    })));
    assert_eq!(
        app.account_ui.table.confirm_chats,
        table::SavedChats::Counting
    );
    drop(app.update(Message::AccountUi(Action::RemovalPlanned {
        id: source.clone(),
        result: Ok(RemovalPlan { conversations: 12 }),
    })));
    assert_eq!(
        app.account_ui.table.confirm_chats,
        table::SavedChats::Counted(12)
    );
    drop(app.update(Message::AccountUi(Action::RemoveCopyTo(Some(
        target.clone(),
    )))));

    let (id, move_to) = (source.clone(), Some(target.clone()));
    let task = app.archive_account_via(source.clone(), move |operation| {
        assert_eq!(operation, Operation::Archive { id, move_to });
        Ok(Archived {
            revision: 9,
            moved: 12,
            left_out: Vec::new(),
            left_out_more: 0,
        })
    });
    assert!(app.account_ui.removing.contains(&source));
    assert_eq!(app.account_ui.table.confirm_remove, None);
    drop(app.update(lifecycle_message(task).await));
    assert!(app.account_ui.removing.is_empty());
    let messages = notice_messages(&app);
    assert!(
        messages
            .iter()
            .any(|message| message.contains("Its 12 saved chats are now also on")),
        "{messages:?}"
    );

    // The choice made for one account doesn't carry over to the next, and
    // finishing an interrupted sign-out copies nothing.
    app.account_ui.table.confirm_copy_to = Some(source.clone());
    let id = target.clone();
    let task = app.archive_account_via(target.clone(), move |operation| {
        assert_eq!(operation, Operation::Archive { id, move_to: None });
        Err(RequestError::Failed(
            "An open pane still uses this account.".into(),
        ))
    });
    drop(app.update(lifecycle_message(task).await));
    assert!(app.account_ui.removing.is_empty());
    assert!(app.account_ui.account(&target).is_some());
}

#[tokio::test]
async fn account_removal_reports_left_out_files_timeout_and_plan_failure_reason() {
    use crate::account::remote::{Archived, LeftOutFile, LeftOutReason};

    let mut app = context_inspector_test_app(false);
    let source = app.account_ui.add_managed_fixture(Provider::Claude, 81);
    let target = app.account_ui.add_managed_fixture(Provider::Claude, 82);

    // A failed saved-chat count preserves the reason rather than dropping it.
    drop(app.update(Message::AccountUi(Action::Remove(source.clone()))));
    drop(app.update(Message::AccountUi(Action::RemovalPlanned {
        id: source.clone(),
        result: Err(RequestError::Failed(
            "An account history entry is a symbolic link".into(),
        )),
    })));
    assert_eq!(
        app.account_ui.table.confirm_chats,
        table::SavedChats::Unavailable("An account history entry is a symbolic link".into())
    );

    // Sidecar files left out of the copy are reported in a warning notice.
    drop(app.update(Message::AccountUi(Action::RemoveCopyTo(Some(
        target.clone(),
    )))));
    let task = app.archive_account_via(source.clone(), |_| {
        Ok(Archived {
            revision: 11,
            moved: 2,
            left_out: vec![
                LeftOutFile {
                    name: "tool-results/output.txt".into(),
                    reason: LeftOutReason::Unreadable,
                },
                LeftOutFile {
                    name: "subagents/agent-link.jsonl".into(),
                    reason: LeftOutReason::Link,
                },
            ],
            left_out_more: 0,
        })
    });
    drop(app.update(lifecycle_message(task).await));
    let entries = app.notices.recent().collect::<Vec<_>>();
    assert!(
        entries.iter().any(|entry| {
            entry.notice.severity == NoticeSeverity::Warning
                && entry.notice.message.contains("Left out of the copy:")
                && entry
                    .notice
                    .message
                    .contains("tool-results/output.txt (couldn't be read)")
                && entry
                    .notice
                    .message
                    .contains("subagents/agent-link.jsonl (symbolic link)")
        }),
        "{:?}",
        notice_messages(&app)
    );

    // A reply timeout says the removal is still running in the background,
    // not "Couldn't finish removing".
    drop(app.update(Message::AccountUi(Action::Remove(target.clone()))));
    drop(app.update(Message::AccountUi(Action::RemoveCopyTo(Some(
        source.clone(),
    )))));
    let task = app.archive_account_via(target.clone(), |_| {
        Err(RequestError::TimedOut(
            "the daemon did not answer within 1800 s".into(),
        ))
    });
    drop(app.update(lifecycle_message(task).await));
    let latest = app
        .notices
        .recent()
        .find(|entry| entry.notice.key == Some(NoticeKey::AccountRemove(target.clone())))
        .expect("timeout notice");
    assert_eq!(latest.notice.severity, NoticeSeverity::Warning);
    assert!(
        latest
            .notice
            .message
            .contains("still running in the background"),
        "{}",
        latest.notice.message
    );
    assert!(
        !latest.notice.message.contains("Couldn't finish removing"),
        "{}",
        latest.notice.message
    );
    assert_eq!(
        latest.notice.details.as_deref(),
        Some("the daemon did not answer within 1800 s")
    );
}

#[tokio::test]
async fn pending_abandon_keeps_original_key_home_and_unrelated_parked_history() {
    use std::os::unix::fs::MetadataExt;
    use std::sync::{Arc, Mutex};

    let directory = tempfile::tempdir().unwrap();
    let homes = Homes::at(directory.path().join("accounts"));
    let store = Store::at(directory.path().join("registry"));
    let (key, home) = store
        .create_pending(&homes, Provider::Codex, 1, || {
            homes.create(Provider::Codex, None)
        })
        .unwrap();
    std::fs::write(home.join("history.jsonl"), b"synthetic pending history").unwrap();
    let parked = home
        .parent()
        .unwrap()
        .join(format!(".removing-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&parked).unwrap();
    std::fs::write(
        parked.join("old-history"),
        b"keep original removal evidence",
    )
    .unwrap();
    let original = store.load().unwrap();
    let inode = home.metadata().unwrap().ino();
    let mut app = context_inspector_test_app(false);
    app.account_ui = State::new(None, Some(store.clone()), Some(homes.clone())).into();
    app.account_ui.set_registry(original.clone());
    app.account_ui.logins.push(Login {
        provider: Provider::Codex,
        key,
        home: home.clone(),
        phase: LoginPhase::Settling,
        attempts: 1,
        asked_of: None,
        next_check: 0,
        started_at: 1,
        recovered: false,
        after_busy: false,
        duplicate_of: None,
        refusal_noticed: false,
        discard_failures: 0,
        discard_cancelled_code: false,
    });
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let task = app.discard_home_via(key, Provider::Codex, move |operation| {
        seen.lock().unwrap().push(operation);
        Err(RequestError::Failed(
            "Synthetic lost reply; outcome unconfirmed".into(),
        ))
    });
    let message = lifecycle_message(task).await;
    assert!(
        matches!(&message, Message::AccountUi(Action::LoginSettled { key: received, result: Err(_) }) if *received == key)
    );
    // As `check_logins` does before sending a discard.
    app.account_ui.logins[0].phase = LoginPhase::Discarding;
    drop(app.update(message));
    assert_eq!(store.load().unwrap(), original);
    assert_eq!(app.account_ui.logins.len(), 1);
    assert_eq!(app.account_ui.logins[0].key, key);
    assert_eq!(app.account_ui.logins[0].phase, LoginPhase::DiscardWaiting);
    let seen = requests.clone();
    let task = app.discard_home_via(key, Provider::Codex, move |operation| {
        seen.lock().unwrap().push(operation);
        Ok(Settled::Duplicate {
            existing: Account::system(Provider::Codex).id(),
            registry: None,
        })
    });
    let message = lifecycle_message(task).await;
    assert!(
        matches!(&message, Message::AccountUi(Action::LoginSettled { key: received, result: Err(_) }) if *received == key)
    );
    // As `check_logins` does before sending a discard.
    app.account_ui.logins[0].phase = LoginPhase::Discarding;
    drop(app.update(message));
    assert_eq!(store.load().unwrap(), original);
    assert_eq!(app.account_ui.logins[0].key, key);
    let seen = requests.clone();
    let task = app.discard_home_via(key, Provider::Codex, move |operation| {
        seen.lock().unwrap().push(operation);
        Ok(Settled::Abandoned(None))
    });
    let message = lifecycle_message(task).await;
    assert!(
        matches!(&message, Message::AccountUi(Action::LoginSettled { key: received, result: Err(_) }) if *received == key)
    );
    // As `check_logins` does before sending a discard. This test walks
    // through every kind of unconfirmed reply, more than one sign-in's
    // discards allow; that bound is tested on its own.
    app.account_ui.logins[0].phase = LoginPhase::Discarding;
    app.account_ui.logins[0].discard_failures = 0;
    drop(app.update(message));
    assert_eq!(store.load().unwrap(), original);
    assert_eq!(app.account_ui.logins[0].key, key);
    let backend = store.clone();
    let seen = requests.clone();
    let task = app.discard_home_via(key, Provider::Codex, move |operation| {
        assert_eq!(
            operation,
            account::remote::Operation::Abandon {
                provider: Provider::Codex,
                key
            }
        );
        seen.lock().unwrap().push(operation);
        let (registry, ()) = backend.update(|registry| registry.abandon(key)).unwrap();
        Ok(Settled::Abandoned(Some(registry)))
    });
    let message = lifecycle_message(task).await;
    assert!(
        matches!(&message, Message::AccountUi(Action::LoginSettled { key: received, result: Ok(settled) }) if *received == key && matches!(**settled, Settled::Abandoned(Some(_))))
    );
    // As `check_logins` does before sending a discard.
    app.account_ui.logins[0].phase = LoginPhase::Discarding;
    drop(app.update(message));
    assert!(app.account_ui.logins.is_empty());
    assert_eq!(app.account_ui.registry, store.load().unwrap());
    assert!(app.account_ui.registry.pending().is_empty());
    assert_eq!(home.metadata().unwrap().ino(), inode);
    assert_eq!(
        std::fs::read(home.join("history.jsonl")).unwrap(),
        b"synthetic pending history"
    );
    assert_eq!(
        std::fs::read(parked.join("old-history")).unwrap(),
        b"keep original removal evidence"
    );
    assert_eq!(
        *requests.lock().unwrap(),
        vec![
            account::remote::Operation::Abandon {
                provider: Provider::Codex,
                key
            };
            4
        ]
    );
    // Already-settled/unknown metadata is not a fresh operation or a cleanup permit.
    assert!(
        abandon_home(Provider::Codex, key, |_| Err(RequestError::Failed(
            "The pending sign-in changed on the device".into()
        )))
        .is_err()
    );
    assert_eq!(
        std::fs::read(parked.join("old-history")).unwrap(),
        b"keep original removal evidence"
    );
}
#[test]
fn limit_refresh_waits_for_an_older_probe_and_preserves_policy_owner_and_login_fences() {
    let mut app = context_inspector_test_app(false);
    let id = Account::system(Provider::Codex).id();
    let recipe = recipe_on(&app, &id);
    let now = now_ms();
    let known_login = Identity {
        email: Some("fixture-old@example.invalid".into()),
        ..Identity::default()
    };
    app.refresh_ui.focused = true;
    app.account_ui.registry_ready = false;
    drop(app.account_limit_reported(Provider::Codex, &recipe));
    assert!(app.account_ui.pending_probe_for_test(&id).is_none());
    assert_eq!(
        app.account_ui.account(&id).unwrap().queued,
        Some(Trigger::Limit)
    );
    app.account_ui.registry_ready = true;
    let old = app.account_ui.begin_probe_for_test(&id, Trigger::Tick, now);
    drop(app.account_limit_reported(Provider::Codex, &recipe));
    drop(app.account_limit_reported(Provider::Codex, &recipe));
    assert!(
        app.account_ui
            .pending_probe_for_test(&id)
            .unwrap()
            .same(&old)
    );
    assert_eq!(
        app.account_ui.account(&id).unwrap().queued,
        Some(Trigger::Limit)
    );
    drop(app.account_probed(old.clone().answered(
        Outcome::Answered {
            identity: Some(known_login.clone()),
            catalog: None,
            snapshot: Box::new(UsageSnapshot::state(
                UsageStatus::Ok,
                "old cached answer",
                now,
            )),
        },
        false,
    )));
    let fresh = app.account_ui.pending_probe_for_test(&id).unwrap();
    assert!(!fresh.same(&old));
    assert!(
        fresh.force(),
        "an older cached result cannot satisfy the new rejection"
    );
    assert!(app.account_ui.account(&id).unwrap().queued.is_none());
    // A limit probe admitted under one login cannot replace another login's state.
    let state = app.account_ui.account_mut(&id).unwrap();
    state.usage_for_test().identity = Some(Identity {
        organization: Some("fixture-login-changed-during-read".into()),
        ..Identity::default()
    });
    drop(app.account_probed(fresh.answered(
        Outcome::Answered {
            identity: None,
            catalog: None,
            snapshot: Box::new(UsageSnapshot::state(
                UsageStatus::Limited,
                "changed login result",
                now + 1,
            )),
        },
        false,
    )));
    assert!(app.account_ui.pending_probe_for_test(&id).is_none());
    assert_eq!(
        app.account_ui
            .account(&id)
            .unwrap()
            .usage()
            .snapshot
            .as_ref()
            .unwrap()
            .detail
            .as_deref(),
        Some("old cached answer")
    );
    // A queued event from one login cannot force a read for its replacement.
    let state = app.account_ui.account_mut(&id).unwrap();
    state.probe.abandon();
    state.queued = Some(Trigger::Limit);
    state.limit_refresh_identity = Some(Some(known_login));
    state.usage_for_test().identity = Some(Identity {
        organization: Some("fixture-new-login".into()),
        ..Identity::default()
    });
    drop(app.probe_queued(Provider::Codex));
    assert!(app.account_ui.pending_probe_for_test(&id).is_none());
    assert!(app.account_ui.account(&id).unwrap().queued.is_none());
}
#[test]
fn plan_refreshes_keep_queued_and_in_flight_limit_probes() {
    let mut app = context_inspector_test_app(false);
    let id = Account::system(Provider::Codex).id();
    let recipe = recipe_on(&app, &id);
    let now = now_ms();
    app.refresh_ui.focused = true;
    app.account_ui.registry_ready = true;
    let mut identity = Identity {
        email: Some("fixture@example.test".into()),
        organization: Some("fixture-org".into()),
        ..Identity::default()
    };
    app.account_ui
        .account_mut(&id)
        .unwrap()
        .usage_for_test()
        .identity = Some(identity.clone());
    let older = app.account_ui.begin_probe_for_test(&id, Trigger::Tick, now);
    drop(app.account_limit_reported(Provider::Codex, &recipe));
    assert_eq!(
        app.account_ui.account(&id).unwrap().queued,
        Some(Trigger::Limit)
    );

    identity.plan = Some("plus".into());
    drop(app.account_probed(older.answered(
        Outcome::Answered {
            identity: Some(identity.clone()),
            catalog: None,
            snapshot: Box::new(UsageSnapshot::state(UsageStatus::Ok, "older probe", now)),
        },
        false,
    )));
    let limit = app
        .account_ui
        .pending_probe_for_test(&id)
        .expect("queued limit probe");
    assert!(limit.force());
    identity.plan = Some("pro".into());
    app.account_ui
        .account_mut(&id)
        .unwrap()
        .usage_for_test()
        .identity = Some(identity.clone());
    drop(app.account_probed(limit.answered(
        Outcome::Answered {
            identity: Some(identity),
            catalog: None,
            snapshot: Box::new(UsageSnapshot::state(
                UsageStatus::Limited,
                "forced limit probe",
                now + 1,
            )),
        },
        false,
    )));
    let state = app.account_ui.account(&id).unwrap();
    assert_eq!(
        state.usage().snapshot.as_ref().unwrap().detail.as_deref(),
        Some("forced limit probe")
    );
    assert!(state.probe.pending_for_test().is_none() && state.queued.is_none());
}
#[test]
fn a_live_denial_can_trigger_failover_while_the_new_plan_is_being_verified() {
    let mut app = context_inspector_test_app(false);
    let account = Account::system(Provider::Codex);
    let id = account.id();
    let recipe = recipe_on(&app, &id);
    let now = now_ms();
    let state = app.account_ui.account_mut(&id).unwrap();
    state.usage_for_test().snapshot = Some(UsageSnapshot {
        plan: Some("plus".into()),
        ..UsageSnapshot::state(UsageStatus::Ok, "", now - 1)
    });
    let limits = account::codex::parse_update(&serde_json::json!({"rateLimits": {
        "primary": {"usedPercent": 100, "windowDurationMins": 300},
        "planType": "pro",
        "rateLimitReachedType": "primary"
    }}))
    .unwrap();
    drop(app.account_reported(
        Provider::Codex,
        &recipe,
        vec![(LiveReport::CodexLimits(limits), now)],
    ));
    assert!(
        app.account_ui
            .account(&id)
            .unwrap()
            .probe
            .usage_invalidated(now)
    );
    assert!(app.account_ui.routing_blocked(&account, now));
}

#[test]
fn live_codex_plan_changes_can_keep_verified_in_flight_inventory() {
    let email = "fixture@example.test";
    for (reply_email, reply_plan, status, live_plan, signed_out, merged) in [
        (email, "pro", UsageStatus::Ok, None, false, true),
        (
            "other@example.test",
            "pro",
            UsageStatus::Ok,
            None,
            false,
            false,
        ),
        (email, "plus", UsageStatus::Ok, None, false, false),
        (email, "pro", UsageStatus::NeedsLogin, None, false, false),
        (email, "pro", UsageStatus::Ok, Some("team"), false, false),
        (email, "pro", UsageStatus::Ok, None, true, false),
    ] {
        let mut app = context_inspector_test_app(false);
        let id = Account::system(Provider::Codex).id();
        let recipe = recipe_on(&app, &id);
        let now = now_ms();
        app.refresh_ui.focused = true;
        app.account_ui.registry_ready = true;
        let state = app.account_ui.account_mut(&id).unwrap();
        let identity = Identity {
            email: Some(email.into()),
            plan: Some("plus".into()),
            ..Identity::default()
        };
        let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "previous", now);
        snapshot.plan = identity.plan.clone();
        snapshot.codex_plan_observed_at = Some(now);
        state.usage_for_test().identity = Some(identity.clone());
        state.usage_for_test().snapshot = Some(snapshot);
        state.probe.set_inventory_time_for_test(now);
        let ticket = app
            .account_ui
            .begin_probe_for_test(&id, Trigger::Limit, now);
        let login = |chatgpt, plan: Option<&str>| {
            LiveReport::CodexLogin(account::codex::LoginUpdate {
                chatgpt,
                plan: plan.map(str::to_owned),
            })
        };
        drop(app.account_reported(
            Provider::Codex,
            &recipe,
            vec![(login(true, Some("pro")), now + 1)],
        ));
        let limits = account::codex::parse_update(&serde_json::json!({"rateLimits": {
            "primary": {"usedPercent": 100, "windowDurationMins": 300},
            "planType": live_plan,
            "rateLimitReachedType": "primary"
        }}))
        .unwrap();
        drop(app.account_reported(
            Provider::Codex,
            &recipe,
            vec![(LiveReport::CodexLimits(limits), now + 3)],
        ));
        if signed_out {
            drop(app.account_reported(
                Provider::Codex,
                &recipe,
                vec![(login(false, None), now + 4)],
            ));
        }
        let state = app.account_ui.account(&id).unwrap();
        assert!(state.probe.inventory_invalidated_for_test());
        let mut full = UsageSnapshot::state(status, "forced", now + 2);
        if status == UsageStatus::Ok {
            full.plan = Some("pro".into());
            full.codex_plan_observed_at = Some(now + 2);
        }
        drop(app.account_probed(ticket.answered(
            Outcome::Answered {
                identity: Some(Identity {
                    email: Some(reply_email.into()),
                    plan: Some(reply_plan.into()),
                    ..identity
                }),
                catalog: None,
                snapshot: Box::new(full),
            },
            false,
        )));
        let state = app.account_ui.account(&id).unwrap();
        assert_eq!(
            state.probe.inventory_observed_at(),
            merged.then_some(now + 2)
        );
        assert_eq!(state.probe.inventory_invalidated_for_test(), !merged);
        let snapshot = state.usage().snapshot.as_ref().unwrap();
        assert_eq!(snapshot.windows[0].used, 1.0);
        assert_eq!(
            snapshot.plan.as_deref(),
            Some(if merged {
                "pro"
            } else {
                live_plan.unwrap_or("plus")
            })
        );
    }
}

#[test]
fn live_codex_plan_changes_keep_verification_due_after_an_older_sparse_reply() {
    for (latest_plan, newer_neutral_login) in [("team", true), ("plus", false)] {
        let mut app = context_inspector_test_app(false);
        let id = Account::system(Provider::Codex).id();
        let recipe = recipe_on(&app, &id);
        let now = now_ms() - 100;
        app.refresh_ui.focused = true;
        app.account_ui.registry_ready = true;
        let identity = Identity {
            email: Some("fixture@example.test".into()),
            plan: Some("plus".into()),
            ..Identity::default()
        };
        let reading = |plan, used, observed_at| {
            account::codex::parse_rate_limits(
                &serde_json::json!({"ordinaryUsageAllowed": true, "rateLimits": {
                    "planType": plan, "primary": {"usedPercent": used},
                }}),
                observed_at,
            )
        };
        let state = app.account_ui.account_mut(&id).unwrap();
        state.usage_for_test().identity = Some(identity.clone());
        state.usage_for_test().snapshot = Some(reading("plus", 10, now));
        state.probe.set_inventory_time_for_test(now);
        let ticket = app
            .account_ui
            .begin_probe_for_test(&id, Trigger::Limit, now);
        let login = || {
            LiveReport::CodexLogin(account::codex::parse_login_update(
                &serde_json::json!({"authMode": "chatgpt", "planType": "pro"}),
            ))
        };
        drop(app.account_reported(Provider::Codex, &recipe, vec![(login(), now + 1)]));
        if newer_neutral_login {
            let neutral = LiveReport::CodexLogin(account::codex::LoginUpdate {
                chatgpt: true,
                plan: None,
            });
            drop(app.account_reported(Provider::Codex, &recipe, vec![(neutral, now + 5)]));
        }
        let limits = account::codex::parse_update(&serde_json::json!({"rateLimits": {
            "planType": latest_plan, "primary": {"usedPercent": 30},
        }}))
        .unwrap();
        drop(app.account_reported(
            Provider::Codex,
            &recipe,
            vec![(LiveReport::CodexLimits(limits), now + 4)],
        ));
        drop(app.account_reported(Provider::Codex, &recipe, vec![(login(), now + 3)]));
        let state = app.account_ui.account(&id).unwrap();
        assert_eq!(
            state
                .probe
                .expected_codex_plan_for_test()
                .map(|(plan, _)| plan),
            Some(latest_plan)
        );
        assert_eq!(state.usage().snapshot.as_ref().unwrap().observed_at, now);
        assert_eq!(
            state
                .usage()
                .snapshot
                .as_ref()
                .unwrap()
                .codex_plan_observed_at,
            Some(now + 4)
        );
        drop(app.account_probed(ticket.clone().answered(
            Outcome::Answered {
                identity: Some(Identity {
                    plan: Some("pro".into()),
                    ..identity
                }),
                catalog: None,
                snapshot: Box::new(reading("pro", 20, now + 2)),
            },
            false,
        )));
        let state = app.account_ui.account(&id).unwrap();
        let snapshot = state.usage().snapshot.as_ref().unwrap();
        assert_eq!(snapshot.plan.as_deref(), Some(latest_plan));
        assert_eq!(snapshot.codex_plan_observed_at, Some(now + 4));
        assert_eq!(snapshot.observed_at, now + 2);
        assert!(state.probe.inventory_observed_at().is_none());
        assert!(state.probe.inventory_invalidated_for_test());
        let next = state.probe.pending_for_test().unwrap();
        assert!(next.force());
        assert!(!next.same(&ticket));
    }
}

#[test]
fn a_newer_planless_codex_login_does_not_mask_a_named_plan() {
    let mut app = context_inspector_test_app(false);
    let id = Account::system(Provider::Codex).id();
    let recipe = recipe_on(&app, &id);
    let now = now_ms() - 100;
    let state = app.account_ui.account_mut(&id).unwrap();
    state.usage_for_test().identity = Some(Identity {
        email: Some("fixture@example.test".into()),
        plan: Some("plus".into()),
        ..Identity::default()
    });
    state.usage_for_test().snapshot = Some(account::codex::parse_rate_limits(
        &serde_json::json!({"ordinaryUsageAllowed": true, "rateLimits": {"planType": "plus"}}),
        now + 10,
    ));
    state.probe.set_inventory_time_for_test(now + 10);
    app.account_ui
        .begin_probe_for_test(&id, Trigger::Limit, now + 10);
    let login = |chatgpt, plan: Option<&str>| {
        LiveReport::CodexLogin(account::codex::LoginUpdate {
            chatgpt,
            plan: plan.map(str::to_owned),
        })
    };
    drop(app.account_reported(
        Provider::Codex,
        &recipe,
        vec![
            (login(true, None), now + 40),
            (login(true, Some("team")), now + 30),
            (login(false, None), now + 35),
            (login(true, Some("plus")), now + 20),
        ],
    ));
    let state = app.account_ui.account(&id).unwrap();
    assert_eq!(
        state.probe.expected_codex_plan_for_test(),
        Some(("team", now + 30))
    );
    assert_eq!(
        state.probe.codex_auth_mode_for_test(),
        Some((now + 40, true))
    );
    assert!(state.probe.inventory_invalidated_for_test());
}

#[test]
fn a_limits_only_codex_probe_cannot_replace_plan_evidence_across_logins() {
    let mut app = context_inspector_test_app(false);
    let id = Account::system(Provider::Codex).id();
    let now = now_ms() - 100;
    let reading = |plan, observed_at| {
        account::codex::parse_rate_limits(
            &serde_json::json!({"ordinaryUsageAllowed": true, "rateLimits": {"planType": plan}}),
            observed_at,
        )
    };
    let identity = |email: &str| Identity {
        email: Some(email.into()),
        ..Identity::default()
    };
    let mut reply = |at, identity, snapshot| {
        let ticket = app
            .account_ui
            .begin_probe_for_test(&id, Trigger::Manual, at);
        drop(app.account_probed(ticket.answered(
            Outcome::Answered {
                identity,
                catalog: None,
                snapshot: Box::new(snapshot),
            },
            false,
        )));
        let state = app.account_ui.account(&id).unwrap();
        (
            state.usage().identity.clone(),
            state.usage().snapshot.clone().unwrap(),
            state.probe.inventory_observed_at(),
        )
    };
    let first = identity("first@example.test");
    let second = identity("second@example.test");
    let mut team = reading("team", now + 10);
    team.codex_plan_observed_at = Some(now + 40);
    let ambiguous = reading("plus", now + 30);
    let switched = reading("pro", now + 35);

    // A provider that previously reported no usage can start reporting
    // limits. A verified reading then supplies the account even when
    // its independent quota clock is older.
    reply(
        now,
        None,
        UsageSnapshot::state(UsageStatus::Unavailable, "", now),
    );
    assert_eq!(reply(now, None, ambiguous.clone()).1, ambiguous);
    assert_eq!(reply(now, Some(first.clone()), team.clone()).1, team);
    assert_eq!(
        reply(now, None, ambiguous),
        (Some(first), team, Some(now + 10)),
    );
    assert_eq!(
        reply(now, Some(second.clone()), switched.clone()).1,
        switched
    );
    assert_eq!(
        reply(now, None, reading("team", now + 45)),
        (Some(second), switched, Some(now + 35)),
    );
}

#[test]
fn verified_codex_probes_restore_auth_mode_after_a_sign_out_notification() {
    let mut app = context_inspector_test_app(false);
    let id = Account::system(Provider::Codex).id();
    let recipe = recipe_on(&app, &id);
    let now = now_ms() - 100;
    let identity = Identity {
        email: Some("fixture@example.test".into()),
        plan: Some("plus".into()),
        ..Identity::default()
    };
    let reading = |at| UsageSnapshot {
        plan: identity.plan.clone(),
        codex_partial_observations: Default::default(),
        codex_plan_observed_at: Some(at),
        ..UsageSnapshot::state(UsageStatus::Ok, "", at)
    };
    let state = app.account_ui.account_mut(&id).unwrap();
    state.usage_for_test().identity = Some(identity.clone());
    state.usage_for_test().snapshot = Some(reading(now + 10));
    state.probe.set_inventory_time_for_test(now + 10);
    let stale = app
        .account_ui
        .begin_probe_for_test(&id, Trigger::Manual, now + 10);
    let signed_out = || {
        LiveReport::CodexLogin(account::codex::LoginUpdate {
            chatgpt: false,
            plan: None,
        })
    };
    drop(app.account_reported(Provider::Codex, &recipe, vec![(signed_out(), now + 20)]));
    let mut straddled = reading(now + 15);
    straddled.codex_plan_observed_at = Some(now + 25);
    drop(app.account_probed(stale.answered(
        Outcome::Answered {
            identity: Some(identity.clone()),
            catalog: None,
            snapshot: Box::new(straddled),
        },
        false,
    )));
    let state = app.account_ui.account(&id).unwrap();
    assert_eq!(
        state.usage().snapshot.as_ref().unwrap().observed_at,
        now + 10
    );
    assert!(state.probe.inventory_invalidated_for_test());
    let limits = account::codex::parse_update(&serde_json::json!({
        "rateLimits": {"rateLimitReachedType": "primary"}
    }))
    .unwrap();
    drop(app.account_reported(
        Provider::Codex,
        &recipe,
        vec![(LiveReport::CodexLimits(limits), now + 35)],
    ));
    let fresh = app
        .account_ui
        .begin_probe_for_test(&id, Trigger::Manual, now + 30);
    drop(app.account_probed(fresh.answered(
        Outcome::Answered {
            identity: Some(identity.clone()),
            catalog: None,
            snapshot: Box::new(reading(now + 30)),
        },
        false,
    )));
    let state = app.account_ui.account(&id).unwrap();
    assert_eq!(
        state.probe.codex_auth_mode_for_test(),
        Some((now + 30, true))
    );
    assert_eq!(
        state.usage().snapshot.as_ref().unwrap().observed_at,
        now + 35
    );
    assert!(!state.probe.inventory_invalidated_for_test());
    drop(app.account_reported(Provider::Codex, &recipe, vec![(signed_out(), now + 40)]));
    let state = app.account_ui.account(&id).unwrap();
    assert_eq!(
        state.probe.codex_login_changed_at_for_test(),
        Some(now + 40)
    );
    assert!(state.probe.inventory_invalidated_for_test());
}

#[test]
fn an_unavailable_codex_probe_cannot_order_a_login_notification() {
    let mut app = context_inspector_test_app(false);
    let id = Account::system(Provider::Codex).id();
    let recipe = recipe_on(&app, &id);
    let now = now_ms() - 100;
    let ticket = app
        .account_ui
        .begin_probe_for_test(&id, Trigger::Manual, now);
    drop(app.account_probed(ticket.answered(
        Outcome::Answered {
            identity: None,
            catalog: None,
            snapshot: Box::new(UsageSnapshot::state(UsageStatus::Unavailable, "", now + 30)),
        },
        false,
    )));
    let login = LiveReport::CodexLogin(account::codex::LoginUpdate {
        chatgpt: true,
        plan: None,
    });
    drop(app.account_reported(Provider::Codex, &recipe, vec![(login, now + 20)]));
    let state = app.account_ui.account(&id).unwrap();
    assert_eq!(
        state.probe.codex_auth_mode_for_test(),
        Some((now + 20, true))
    );
    assert!(state.probe.inventory_invalidated_for_test());
}

#[test]
fn delayed_codex_notifications_from_another_conversation_keep_the_latest_expectation() {
    let mut app = context_inspector_test_app(false);
    let id = Account::system(Provider::Codex).id();
    let recipe = recipe_on(&app, &id);
    let other_recipe = LaunchRecipe {
        working_directory: recipe.working_directory.join("other-conversation"),
        ..recipe.clone()
    };
    let now = now_ms() - 100;
    let identity = Identity {
        email: Some("fixture@example.test".into()),
        plan: Some("plus".into()),
        ..Identity::default()
    };
    let reading = |plan, observed_at| {
        account::codex::parse_rate_limits(
            &serde_json::json!({"ordinaryUsageAllowed": true, "rateLimits": {"planType": plan}}),
            observed_at,
        )
    };
    let state = app.account_ui.account_mut(&id).unwrap();
    state.usage_for_test().identity = Some(identity.clone());
    state.usage_for_test().snapshot = Some(reading("plus", now));
    let ticket = app
        .account_ui
        .begin_probe_for_test(&id, Trigger::Limit, now);
    let login = |auth, plan| {
        LiveReport::CodexLogin(account::codex::parse_login_update(
            &serde_json::json!({"authMode": auth, "planType": plan}),
        ))
    };
    drop(app.account_reported(
        Provider::Codex,
        &recipe,
        vec![(login("chatgpt", Some("pro")), now + 3)],
    ));
    let delayed_limits =
        account::codex::parse_update(&serde_json::json!({"rateLimits": {"planType": "team"}}))
            .unwrap();
    drop(app.account_reported(
        Provider::Codex,
        &other_recipe,
        vec![
            (login("chatgpt", Some("plus")), now + 1),
            (login("apiKey", None), now + 2),
            (LiveReport::CodexLimits(delayed_limits), now + 2),
        ],
    ));
    let state = app.account_ui.account(&id).unwrap();
    assert_eq!(
        state.probe.codex_auth_mode_for_test(),
        Some((now + 3, true))
    );
    assert_eq!(state.probe.expected_codex_plan_for_test().unwrap().0, "pro");
    drop(app.account_probed(ticket.answered(
        Outcome::Answered {
            identity: Some(Identity {
                plan: Some("pro".into()),
                ..identity
            }),
            catalog: None,
            snapshot: Box::new(reading("pro", now + 4)),
        },
        false,
    )));
    let state = app.account_ui.account(&id).unwrap();
    assert_eq!(
        state.probe.codex_auth_mode_for_test(),
        Some((now + 4, true))
    );
    assert_eq!(state.probe.inventory_observed_at(), Some(now + 4));
    assert!(!state.probe.inventory_invalidated_for_test());
}

#[test]
fn delayed_codex_plans_cannot_cross_a_verified_login_change() {
    for signed_in in [true, false] {
        let mut app = context_inspector_test_app(false);
        let id = Account::system(Provider::Codex).id();
        let recipe = recipe_on(&app, &id);
        let now = now_ms() - 100;
        let state = app.account_ui.account_mut(&id).unwrap();
        state.usage_for_test().identity = Some(Identity {
            email: Some("previous@example.test".into()),
            plan: Some("plus".into()),
            ..Identity::default()
        });
        state.usage_for_test().snapshot = Some(account::codex::parse_rate_limits(
            &serde_json::json!({"ordinaryUsageAllowed": true, "rateLimits": {"planType": "plus"}}),
            now,
        ));
        let ticket = app
            .account_ui
            .begin_probe_for_test(&id, Trigger::Manual, now);
        let status = if signed_in {
            UsageStatus::Ok
        } else {
            UsageStatus::NeedsLogin
        };
        drop(app.account_probed(ticket.answered(
            Outcome::Answered {
                identity: signed_in.then(|| Identity {
                    email: Some("current@example.test".into()),
                    ..Identity::default()
                }),
                catalog: None,
                snapshot: Box::new(UsageSnapshot::state(status, "fixture", now + 2)),
            },
            false,
        )));
        let limits =
            account::codex::parse_update(&serde_json::json!({"rateLimits": {"planType": "team"}}))
                .unwrap();
        drop(app.account_reported(
            Provider::Codex,
            &recipe,
            vec![
                (LiveReport::CodexLimits(limits), now + 1),
                (
                    LiveReport::CodexLogin(account::codex::LoginUpdate {
                        chatgpt: true,
                        plan: Some("team".into()),
                    }),
                    now + 1,
                ),
            ],
        ));
        let state = app.account_ui.account(&id).unwrap();
        let snapshot = state.usage().snapshot.as_ref().unwrap();
        assert_eq!(snapshot.status, status);
        assert!(snapshot.plan.is_none());
        assert_eq!(state.probe.inventory_observed_at(), Some(now + 2));
        assert!(!state.probe.inventory_invalidated_for_test());
    }
}

#[test]
fn a_limit_intent_survives_unknown_policy_and_deadline_wakes_are_owned_and_coalesced() {
    let mut app = context_inspector_test_app(false);
    let id = Account::system(Provider::Codex).id();
    let recipe = recipe_on(&app, &id);
    let now = now_ms();
    app.refresh_ui.focused = true;
    app.settings.show_status_bar = false;
    app.account_ui.registry_ready = false;
    let state = app.account_ui.account_mut(&id).unwrap();
    state.usage_for_test().snapshot = Some(UsageSnapshot::state(
        UsageStatus::Ok,
        "recent cached zero",
        now,
    ));
    state.schedule_for_test().observe(now);
    drop(app.account_limit_reported(Provider::Codex, &recipe));
    assert!(app.account_ui.pending_probe_for_test(&id).is_none());
    assert_eq!(
        app.account_ui.account(&id).unwrap().queued,
        Some(Trigger::Limit)
    );
    app.account_ui.registry_ready = true;
    drop(app.probe_accounts(Trigger::Focus));
    assert!(app.account_ui.pending_probe_is_forced_for_test(&id));
    let state = app.account_ui.account_mut(&id).unwrap();
    state.probe.settle_for_test(now);
    drop(app.account_limit_reported(Provider::Codex, &recipe));
    let wake = app
        .account_ui
        .account(&id)
        .unwrap()
        .limit_wake
        .expect("throttle gets one exact deadline wake");
    drop(app.account_limit_reported(Provider::Codex, &recipe));
    assert_eq!(app.account_ui.account(&id).unwrap().limit_wake, Some(wake));
    let owner = app.account_ui.account(&id).unwrap().owner;
    drop(app.update_account_ui(Action::LimitReady {
        id: id.clone(),
        owner: owner + 1,
        generation: wake.0,
    }));
    assert_eq!(app.account_ui.account(&id).unwrap().limit_wake, Some(wake));
    // Move the scheduling clock past its throttle without sleeping or
    // polling the returned network/timer futures.
    let state = app.account_ui.account_mut(&id).unwrap();
    state
        .schedule_for_test()
        .start(Trigger::Limit, now - schedule::LIMIT_DEBOUNCE);
    state.schedule_for_test().succeed(now);
    drop(app.update_account_ui(Action::LimitReady {
        id: id.clone(),
        owner,
        generation: wake.0,
    }));
    let ticket = app.account_ui.pending_probe_for_test(&id).unwrap();
    assert!(ticket.force());
    assert!(app.account_ui.account(&id).unwrap().limit_wake.is_none());
    drop(app.update_account_ui(Action::LimitReady {
        id: id.clone(),
        owner,
        generation: wake.0,
    }));
    assert!(
        app.account_ui
            .pending_probe_for_test(&id)
            .unwrap()
            .same(&ticket)
    );
}
#[test]
fn a_blocked_queued_limit_does_not_starve_another_account_when_usage_views_are_closed() {
    let mut app = context_inspector_test_app(false);
    let blocked = Account::system(Provider::Codex).id();
    let eligible = app.account_ui.add_managed_fixture(Provider::Codex, 881201);
    let running = app.account_ui.add_managed_fixture(Provider::Codex, 881202);
    app.refresh_ui.focused = true;
    app.settings.show_status_bar = false;
    for provider in Account::PROVIDERS {
        app.account_ui
            .registry
            .set_default(&Account::system(provider));
    }
    let now = now_ms();
    let state = app.account_ui.account_mut(&blocked).unwrap();
    state.schedule_for_test().start(Trigger::Limit, now);
    state.schedule_for_test().succeed(now);
    state.queued = Some(Trigger::Limit);
    state.limit_refresh_identity = Some(state.usage().identity.clone());
    let state = app.account_ui.account_mut(&eligible).unwrap();
    state.queued = Some(Trigger::Limit);
    state.limit_refresh_identity = Some(state.usage().identity.clone());
    let old = app
        .account_ui
        .begin_probe_for_test(&running, Trigger::Tick, now);
    drop(app.account_probed(old.answered(
        Outcome::Answered {
            identity: None,
            catalog: None,
            snapshot: Box::new(UsageSnapshot::state(UsageStatus::Ok, "finished", now)),
        },
        false,
    )));
    assert!(
        app.account_ui
            .account(&blocked)
            .unwrap()
            .limit_wake
            .is_some(),
        "first row owns its throttle deadline"
    );
    assert!(app.account_ui.pending_probe_for_test(&blocked).is_none());
    assert!(
        app.account_ui.pending_probe_is_forced_for_test(&eligible),
        "eligible next row starts without any account-view tick"
    );
    assert_eq!(
        app.account_ui
            .of(Provider::Codex)
            .filter(|state| state.schedule().in_flight(now_ms()))
            .count(),
        1
    );
}
#[test]
fn profile_plan_name_preserves_reported_text_and_discloses_raw_tier_in_tooltip() {
    let mut state = AccountState::new(Account::system(Provider::Claude));
    let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", now_ms());
    snapshot.plan = Some("max".into());
    snapshot.plan_display_name = Some("mAX / EDU · Preview!".into());
    snapshot.rate_limit_tier = Some("default_claude_ultra_17x".into());
    state.usage_for_test().snapshot = Some(snapshot);
    assert_eq!(state.plan().as_deref(), Some("mAX / EDU · Preview!"));
    assert_eq!(
        state.plan_tooltip().map(|tip| tip.plain()).as_deref(),
        Some("Plan: mAX / EDU · Preview!\nReported rate-limit tier: default_claude_ultra_17x")
    );
    state
        .usage_for_test()
        .snapshot
        .as_mut()
        .unwrap()
        .plan_display_name = None;
    assert_eq!(state.plan().as_deref(), Some("Max"));
    assert_eq!(
        state.plan_tooltip().map(|tip| tip.plain()).as_deref(),
        Some("Plan: Max\nReported rate-limit tier: default_claude_ultra_17x")
    );
    state.usage_for_test().snapshot.as_mut().unwrap().plan = None;
    state.usage_for_test().identity = Some(Identity {
        plan: Some("pro".into()),
        ..Identity::default()
    });
    assert_eq!(state.plan().as_deref(), Some("Pro"));
    state
        .usage_for_test()
        .snapshot
        .as_mut()
        .unwrap()
        .plan_display_name = Some("   ".into());
    assert_eq!(state.plan().as_deref(), Some("Pro"));
}

#[test]
fn profile_plan_badges_share_matching_family_tiers_without_duplicating_suffixes() {
    let mut state = AccountState::new(Account::system(Provider::Claude));
    for (subscription, display, tier, expected) in [
        ("max", Some("Max"), "default_claude_max_5x", "Max 5x"),
        ("max", Some("Max"), "default_claude_max_20x", "Max 20x"),
        ("max", Some("Ultra"), "default_claude_max_20x", "Ultra"),
        ("max", Some("Max 20x"), "default_claude_max_20x", "Max 20x"),
        ("max", Some("Max 20x"), "default_claude_max_5x", "Max 20x"),
        (
            "future_subscription",
            Some("qUANTUM"),
            "default_claude_quantum_7x",
            "qUANTUM 7x",
        ),
        (
            "future_subscription",
            Some("qUANTUM 7x"),
            "default_claude_quantum_7x",
            "qUANTUM 7x",
        ),
        ("max", None, "default_claude_max_20x", "Max 20x"),
    ] {
        let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", now_ms());
        snapshot.plan = Some(subscription.into());
        snapshot.plan_display_name = display.map(str::to_owned);
        snapshot.rate_limit_tier = Some(tier.into());
        state.usage_for_test().snapshot = Some(snapshot);
        assert_eq!(
            state.plan().as_deref(),
            Some(expected),
            "{display:?} with {tier}"
        );
        assert_eq!(
            state.plan_tooltip().map(|tip| tip.plain()),
            Some(format!(
                "Plan: {expected}\nReported rate-limit tier: {tier}"
            ))
        );
    }
}

#[test]
fn non_claude_plan_badges_keep_legacy_labels_without_claude_tier_rules() {
    for (provider, subscription, expected) in [
        (Provider::Codex, "plus", "Plus"),
        (Provider::Omp, "pro", "Pro"),
    ] {
        let mut state = AccountState::new(Account::system(provider));
        let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", now_ms());
        snapshot.plan = Some(subscription.into());
        snapshot.plan_display_name = Some("Max".into());
        snapshot.rate_limit_tier = Some("default_claude_max_20x".into());
        state.usage_for_test().snapshot = Some(snapshot);
        assert_eq!(state.plan().as_deref(), Some(expected));
    }
}

#[test]
fn claude_sign_in_plan_invalidation_covers_system_managed_and_only_its_generation_can_complete_it()
{
    for managed in [false, true] {
        let mut app = context_inspector_test_app(false);
        let id = if managed {
            app.account_ui.add_managed_fixture(Provider::Claude, 919211)
        } else {
            Account::system(Provider::Claude).id()
        };
        let now = now_ms();
        let state = app.account_ui.account_mut(&id).unwrap();
        let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", now);
        snapshot.plan = Some("max".into());
        snapshot.plan_display_name = Some("Old display".into());
        snapshot.rate_limit_tier = Some("old-tier".into());
        state.usage_for_test().snapshot = Some(snapshot);
        state.begin_sign_in(now);
        assert!(state.probe.profile_pending());
        assert!(
            state.plan().is_none(),
            "sign-in must not fall back to an old profile-derived label"
        );
        assert!(
            state
                .usage()
                .snapshot
                .as_ref()
                .unwrap()
                .plan_display_name
                .is_none()
        );
        assert!(
            state
                .usage()
                .snapshot
                .as_ref()
                .unwrap()
                .rate_limit_tier
                .is_none()
        );
        let earlier = state.start_probe(Trigger::Focus, now);
        assert!(
            state
                .probe
                .watch_login(LoginWatch::Ended { succeeded: true }, now)
        );
        let mut old = UsageSnapshot::state(UsageStatus::Ok, "", now + 1);
        old.plan = Some("Ultra 200x".into());
        old.plan_display_name = Some("Superseded display".into());
        drop(app.account_probed(earlier.answered(
            Outcome::Answered {
                identity: None,
                catalog: None,
                snapshot: Box::new(old),
            },
            true,
        )));
        let state = app.account_ui.account_mut(&id).unwrap();
        assert!(
            state.probe.profile_pending(),
            "a read admitted before terminal completion cannot acknowledge its new profile invalidation"
        );
        assert!(
            state
                .usage()
                .snapshot
                .as_ref()
                .unwrap()
                .plan_display_name
                .is_none()
        );
        assert!(
            state.schedule().awaiting_login(now_ms()),
            "a newer pending profile generation keeps the existing verification watch alive"
        );
        let recipe = recipe_on(&app, &id);
        drop(app.account_reported(
            Provider::Claude,
            &recipe,
            vec![(claude_report(0.2), now + 2)],
        ));
        let state = app.account_ui.account_mut(&id).unwrap();
        assert!(
            state.schedule().awaiting_login(now_ms()),
            "partial quota events do not finish profile verification"
        );
        let failed = state.start_probe(Trigger::Focus, now + 2);
        drop(app.account_probed(failed.answered(
            Outcome::Failed("fixture invalidation failure".into()),
            false,
        )));
        let state = app.account_ui.account_mut(&id).unwrap();
        assert!(
            state.probe.profile_pending(),
            "failed invalidation remains pending"
        );
        let current = state.start_probe(Trigger::Focus, now + 3);
        let mut fresh = UsageSnapshot::state(UsageStatus::Ok, "", now + 4);
        fresh.plan_display_name = Some("Current DISPLAY / Preview".into());
        fresh.rate_limit_tier = Some("new-tier".into());
        drop(app.account_probed(current.answered(
            Outcome::Answered {
                identity: None,
                catalog: None,
                snapshot: Box::new(fresh),
            },
            true,
        )));
        let state = app.account_ui.account(&id).unwrap();
        assert!(!state.probe.profile_pending());
        assert_eq!(state.plan().as_deref(), Some("Current DISPLAY / Preview"));
    }
}
#[test]
fn restored_presence_invalidates_both_usage_ages_and_forces_a_fresh_queued_read() {
    let mut app = context_inspector_test_app(false);
    app.account_ui.set_registry(Registry::default());
    app.refresh_ui.focused = true;
    let id = Account::system(Provider::Codex).id();
    let other = app.account_ui.add_managed_fixture(Provider::Codex, 929311);
    let now = now_ms();
    let state = app.account_ui.account_mut(&id).unwrap();
    state.usage_for_test().present = false;
    state.usage_for_test().snapshot = Some(UsageSnapshot::state(
        UsageStatus::Ok,
        "recent cached answer",
        now,
    ));
    state.probe.set_inventory_time_for_test(now);
    state.schedule_for_test().observe(now);
    let busy = app
        .account_ui
        .begin_probe_for_test(&other, Trigger::Focus, now);
    drop(app.update_account_ui(Action::Located {
        generation: app.account_ui.discovery_generation,
        owners: app.account_ui.discovery_owners(),
        restored: vec![Restored {
            id: id.clone(),
            present: true,
            entry: None,
        }],
        installed: BTreeMap::from([(Provider::Codex, true)]),
    }));
    let state = app.account_ui.account(&id).unwrap();
    assert!(state.probe.inventory_invalidated_for_test());
    assert!(state.probe.inventory_observed_at().is_none());
    assert_eq!(state.queued, Some(Trigger::Focus));
    drop(app.account_probed(busy.answered(
        Outcome::Answered {
            identity: None,
            catalog: None,
            snapshot: Box::new(UsageSnapshot::state(UsageStatus::Ok, "finished", now)),
        },
        false,
    )));
    assert!(app.account_ui.pending_probe_for_test(&id).unwrap().force());
}
#[test]
fn usage_invalidation_survives_an_older_in_flight_reply_until_its_forced_successor_answers() {
    let mut app = context_inspector_test_app(false);
    app.account_ui.set_registry(Registry::default());
    app.refresh_ui.focused = true;
    let id = Account::system(Provider::Codex).id();
    let now = now_ms();
    let state = app.account_ui.account_mut(&id).unwrap();
    state.usage_for_test().present = true;
    state.usage_for_test().snapshot = Some(UsageSnapshot::state(UsageStatus::Ok, "original", now));
    state.probe.set_inventory_time_for_test(now);
    let old = state.start_probe(Trigger::Focus, now);
    state.probe.invalidate_inventory();
    drop(app.probe_account(&id, Trigger::Focus, now + 1));
    assert_eq!(
        app.account_ui.account(&id).unwrap().queued,
        Some(Trigger::Focus)
    );
    drop(app.account_probed(old.clone().answered(
        Outcome::Answered {
            identity: None,
            catalog: None,
            snapshot: Box::new(UsageSnapshot::state(
                UsageStatus::Ok,
                "older admitted read",
                now + 1,
            )),
        },
        false,
    )));
    let state = app.account_ui.account(&id).unwrap();
    assert!(state.probe.inventory_invalidated_for_test());
    assert!(
        state.probe.inventory_observed_at().is_none(),
        "an older read cannot renew the invalidated full-reading age"
    );
    let fresh = state.probe.pending_for_test().unwrap().clone();
    assert!(!fresh.same(&old));
    assert!(fresh.force());
    drop(app.account_probed(fresh.answered(
        Outcome::Answered {
            identity: None,
            catalog: None,
            snapshot: Box::new(UsageSnapshot::state(
                UsageStatus::Ok,
                "fresh current read",
                now + 2,
            )),
        },
        false,
    )));
    let state = app.account_ui.account(&id).unwrap();
    assert!(!state.probe.inventory_invalidated_for_test());
    assert_eq!(state.probe.inventory_observed_at(), Some(now + 2));
}

/// An item that closes its menu, and a rename that ends, return the keyboard
/// to the control it came from (#9081).
#[test]
fn a_menu_that_closes_and_a_rename_that_ends_give_the_keyboard_back() {
    use crate::app::tests::Keyboard;
    use cosmic::iced::keyboard::key::Named;
    let mut app = context_inspector_test_app(false);
    let account = app.account_ui.add_managed_fixture(Provider::Codex, 22);
    // Opening the pane asks the providers for their usage: nothing here does.
    drop(app.update(Message::AccountUi(Action::OpenPane)));
    drop(app.workspace.resize_viewport(1600.0));
    let mut keyboard = Keyboard::new(&mut app);

    let opener = table::provider_menu_id(Provider::Codex);
    keyboard.focus(&opener);
    keyboard.press(Named::Enter);
    assert_eq!(
        keyboard.app.account_ui.table.provider_menu,
        Some(Provider::Codex)
    );
    let item = keyboard.focused();
    assert!(item.is_some() && item.as_ref() != Some(&opener));
    let (chosen, answered) = keyboard.deliver(Named::Enter);
    assert!(matches!(
        chosen.as_slice(),
        [Message::SettingsChanged {
            field: SettingsField::UseProvider(Provider::Codex),
            ..
        }]
    ));
    // As the item's own answer does, which saves the settings besides.
    keyboard.app.account_ui.table.close_popups();
    keyboard.update(answered);
    assert_eq!(keyboard.focused(), Some(opener));

    keyboard.update(Message::AccountUi(Action::Rename(account.clone())));
    assert_eq!(keyboard.focused(), Some(table::rename_id()));
    keyboard.update(Message::AccountUi(Action::RenameCancel));
    assert_eq!(keyboard.focused(), Some(table::menu_id(&account)));
}

/// Giving up on an existing home returns the keyboard to Add account, whose
/// menu opened the form (#9081).
#[test]
fn cancelling_an_existing_home_returns_the_keyboard_to_add_account() {
    use crate::app::tests::Keyboard;
    use cosmic::iced::keyboard::key::Named;
    let mut app = context_inspector_test_app(false);
    drop(app.update(Message::AccountUi(Action::OpenPane)));
    drop(app.workspace.resize_viewport(1600.0));
    let mut keyboard = Keyboard::new(&mut app);
    keyboard.focus(&table::add_id());
    keyboard.press(Named::Enter);
    assert!(keyboard.app.account_ui.table.add_menu);
    keyboard.update(Message::AccountUi(Action::LinkStart));
    assert_eq!(keyboard.focused(), Some(table::link_id()));
    keyboard.update(Message::AccountUi(Action::LinkCancel));
    assert!(keyboard.app.account_ui.table.link.is_none());
    assert_eq!(keyboard.focused(), Some(table::add_id()));
}

/// Escape in the pane's rename or link form returns the keyboard to the
/// control that opened it, as Cancel does, and closes a menu before a rename.
/// A pane typed in beside it keeps the keyboard.
#[test]
fn escape_in_an_account_form_returns_the_keyboard() {
    use crate::app::tests::{Keyboard, task_focuses};
    use cosmic::iced::keyboard::key::Named;
    let mut app = context_inspector_test_app(false);
    let account = app.account_ui.add_managed_fixture(Provider::Codex, 23);
    drop(app.update(Message::AccountUi(Action::OpenPane)));
    drop(app.workspace.resize_viewport(1600.0));

    app.account_ui.table.menu = Some(account.clone());
    app.account_ui.table.rename = Some((account.clone(), "Work".into()));
    drop(app.account_key_event(&escape()));
    assert_eq!(app.account_ui.table.menu, None);
    assert!(app.account_ui.table.rename.is_some());
    let task = app
        .account_key_event(&escape())
        .expect("a rename answers Escape");
    assert_eq!(app.account_ui.table.rename, None);
    assert_eq!(
        task_focuses(task, &table::menu_id(&account)),
        (false, true),
        "the pane typed in keeps the keyboard"
    );

    let mut keyboard = Keyboard::new(&mut app);
    keyboard.update(Message::AccountUi(Action::Rename(account.clone())));
    assert_eq!(keyboard.focused(), Some(table::rename_id()));
    keyboard.press(Named::Escape);
    assert_eq!(keyboard.app.account_ui.table.rename, None);
    assert_eq!(keyboard.focused(), Some(table::menu_id(&account)));

    keyboard.update(Message::AccountUi(Action::LinkStart));
    assert_eq!(keyboard.focused(), Some(table::link_id()));
    keyboard.press(Named::Escape);
    assert!(keyboard.app.account_ui.table.link.is_none());
    assert_eq!(keyboard.focused(), Some(table::add_id()));
}

/// While a home is being added its form takes no other: one chosen meanwhile
/// leaves the form as it is, and the keyboard at Add account.
#[test]
fn choosing_another_home_keeps_the_form_of_the_one_being_added() {
    use crate::app::tests::Keyboard;
    use cosmic::iced::keyboard::key::Named;
    let mut app = context_inspector_test_app(false);
    drop(app.update(Message::AccountUi(Action::OpenPane)));
    drop(app.workspace.resize_viewport(1600.0));
    let mut keyboard = Keyboard::new(&mut app);
    keyboard.focus(&table::add_id());
    keyboard.press(Named::Enter);
    assert!(keyboard.app.account_ui.table.add_menu);

    let link = Some(table::Link {
        path: "/cagents-fixture/claude".into(),
        provider: Some(Provider::Claude),
        ..table::Link::default()
    });
    keyboard.app.account_ui.table.link = link.clone();
    keyboard.app.account_ui.table.linking = true;
    keyboard.update(Message::AccountUi(Action::LinkStart));
    assert_eq!(keyboard.app.account_ui.table.link, link);
    assert!(!keyboard.app.account_ui.table.add_menu);
    assert_eq!(keyboard.focused(), Some(table::add_id()));
}

/// Pressed again, Install goes to the tab it runs in, which another project's
/// page can't reach by focusing a pane of its own.
#[tokio::test]
async fn pressing_install_again_opens_the_install_wherever_it_is() {
    use cosmic::iced::futures::StreamExt;
    let mut app = context_inspector_test_app(false);
    app.account_ui.installed.insert(Provider::Claude, false);
    drop(app.update(Message::AccountUi(Action::Install(Provider::Claude))));
    let install = app.workspace.focused().expect("the install's terminal");
    let sent: Vec<_> = iced::runtime::task::into_stream(app.install_agent(Provider::Claude))
        .expect("a second press goes to the tab")
        .collect()
        .await;
    assert!(
        matches!(
            sent.as_slice(),
            [iced::runtime::Action::Output(cosmic::Action::App(Message::Sidebar(
                SidebarAction::OpenCard { card }
            )))] if *card == install
        ),
        "{} messages",
        sent.len()
    );
}

#[test]
fn an_account_added_without_a_key_from_the_settings_says_so() {
    let ready = |provider: Provider, left_out: &[&str]| {
        let key = uuid::Uuid::from_u128(901);
        let home = PathBuf::from("/cagents-fixture/accounts/claude").join(key.to_string());
        Message::AccountUi(Action::HomeReady {
            provider,
            device: false,
            recovery: None,
            left_out: left_out.iter().map(|name| (*name).to_owned()).collect(),
            code_instead: false,
            result: Ok((key, home, "/opt/bin/claude".into(), None)),
        })
    };
    let mut app = context_inspector_test_app(false);
    let _ = app.update(ready(
        Provider::Claude,
        &["ANTHROPIC_API_KEY", "ANTHROPIC_BASE_URL"],
    ));
    assert_eq!(app.account_ui.logins.len(), 1);
    assert_eq!(
        notice_messages(&app),
        [
            "Your Claude settings were copied without an API key and a gateway address (ANTHROPIC_API_KEY, ANTHROPIC_BASE_URL), so the account uses the sign-in you choose."
        ]
    );

    let mut app = context_inspector_test_app(false);
    let _ = app.update(ready(Provider::Claude, &[]));
    assert_eq!(app.account_ui.logins.len(), 1);
    assert!(notice_messages(&app).is_empty());

    let mut app = context_inspector_test_app(false);
    let _ = app.update(ready(Provider::Codex, &["model_provider"]));
    assert_eq!(
        notice_messages(&app),
        [
            "This account has its own copy of your Codex configuration without another model provider (model_provider), so it uses the sign-in you choose. Later changes to your config.toml don't reach the copy."
        ]
    );
}

#[test]
fn a_sign_in_taken_up_again_says_what_its_account_was_made_without() {
    let mut app = context_inspector_test_app(false);
    let key = pending_login(&mut app, 15);
    let _ = app.update(Message::AccountUi(Action::LoginLeftOut {
        key,
        left_out: vec!["ANTHROPIC_API_KEY".into()],
    }));
    let messages = notice_messages(&app);
    assert_eq!(messages.len(), 1);
    assert!(messages[0].contains("without an API key (ANTHROPIC_API_KEY)"));

    // Its terminal came back with the window, so its files are read again,
    // once.
    let mut app = context_inspector_test_app(false);
    let homes = Homes::at("/cagents-fixture/accounts");
    let home = homes.path(Provider::Claude, key);
    app.account_ui.homes = Some(homes);
    let _ = app.update(Message::AccountUi(Action::HomeReady {
        provider: Provider::Claude,
        device: false,
        recovery: None,
        left_out: Vec::new(),
        code_instead: false,
        result: Ok((key, home, "/opt/bin/claude".into(), None)),
    }));
    app.account_ui.logins.clear();
    let mut registry = app.account_ui.registry.clone();
    registry.begin(Provider::Claude, key, now_ms());
    app.account_ui.set_registry(registry);
    assert_eq!(app.recover_logins().units(), 1);
    assert_eq!(app.account_ui.logins.len(), 1);
    assert!(!app.account_ui.logins[0].recovered);
    assert_eq!(app.recover_logins().units(), 0);

    // Settled while its files were being read.
    let mut app = context_inspector_test_app(false);
    let _ = app.update(Message::AccountUi(Action::LoginLeftOut {
        key,
        left_out: vec!["ANTHROPIC_API_KEY".into()],
    }));
    assert!(notice_messages(&app).is_empty());
}

#[test]
fn a_cancelled_sign_in_says_nothing_of_what_its_account_was_made_without() {
    let mut app = context_inspector_test_app(false);
    let original = blocked_codex_login(&mut app);
    let recovery = prepare_blocked_code(&mut app, original);
    let _ = app.update(Message::AccountUi(Action::CancelLogin(original)));
    let before = notice_messages(&app);
    let key = uuid::Uuid::from_u128(621);
    let _ = app.update(Message::AccountUi(Action::HomeReady {
        provider: Provider::Codex,
        device: true,
        recovery: Some(recovery),
        left_out: vec!["model_provider".into()],
        code_instead: false,
        result: Ok((
            key,
            PathBuf::from("/cagents-fixture/accounts/codex").join(key.to_string()),
            "/tools/codex".into(),
            None,
        )),
    }));
    let login = app.account_ui.logins.last().unwrap();
    assert_eq!((login.key, login.phase), (key, LoginPhase::Discarding));
    assert_eq!(notice_messages(&app), before);
}

#[test]
fn settings_that_keep_an_account_from_being_added_are_to_be_corrected_first() {
    let error = "Codex's config.toml is not valid TOML, so it is refused";
    let correct = "Correct your config.toml, then add the account again.";
    let mut app = context_inspector_test_app(false);
    let _ = app.update(Message::AccountUi(Action::HomeReady {
        provider: Provider::Codex,
        device: true,
        recovery: None,
        left_out: Vec::new(),
        code_instead: false,
        result: Err(format!(
            "Its home could not be created and recorded: {error}"
        )),
    }));
    assert_eq!(notice_messages(&app), [correct]);

    let mut app = context_inspector_test_app(false);
    let _ = app.update(Message::AccountUi(Action::RemoteHomeReady(
        Provider::Codex,
        Err(RequestError::Failed(error.into())),
    )));
    assert_eq!(notice_messages(&app), [correct]);
}
