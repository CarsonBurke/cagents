use cagents::account::{
    AccountHome, LiveReport, SignInName, UsageStatus,
    claude::LiveUpdate,
    codex::LoginUpdate,
    observations::{Catalog, CatalogObservation, Entry, Failure},
};

use super::*;

const NOW: Millis = 1_800_000_000_000;

fn request(owner: &mut ProbeOwner, trigger: Trigger, now: Millis) -> Request {
    let Admission::Read(request) = owner.admit(trigger, now, true, false) else {
        panic!("expected an admitted read")
    };
    request
}

fn answer(request: Request, snapshot: UsageSnapshot, identity: Option<Identity>) -> Reply {
    request.answered(
        Outcome::Answered {
            identity,
            snapshot: Box::new(snapshot),
            catalog: None,
        },
        false,
    )
}

fn ok(at: Millis) -> UsageSnapshot {
    UsageSnapshot::state(UsageStatus::Ok, "", at)
}

#[test]
fn cached_usage_cannot_rewind_a_codex_window_advanced_without_the_account_clock() {
    use cagents::account::{UsageWindow, WindowKind, codex::LimitsUpdate};

    let mut owner = ProbeOwner::new(Account::system(Provider::Codex));
    let window = |used| UsageWindow {
        key: "codex:primary".into(),
        label: "Session".into(),
        kind: WindowKind::Session,
        used,
        resets_at: None,
        span_secs: None,
        binding: false,
    };
    let reading = |at, used| {
        let mut snapshot = ok(at);
        snapshot.ordinary_usage_allowed = Some(true);
        snapshot.windows.push(window(used));
        Entry {
            identity: Some(Identity {
                email: Some("codex@example.invalid".into()),
                ..Identity::default()
            }),
            snapshot,
            inventory_observed_at: Some(at),
        }
    };
    let initial = NOW - 3_000;
    owner.restore(true, Some(reading(initial, 0.2)), NOW);
    let update = LimitsUpdate {
        windows: vec![window(0.8)],
        credits: None,
        plan: None,
        limited: false,
    };
    assert!(
        owner
            .report([(LiveReport::CodexLimits(update), NOW)], Some(true), NOW)
            .save_usage
    );
    let live = owner.snapshot().unwrap().clone();
    assert_eq!(live.observed_at, initial);
    assert_eq!(live.windows[0].used, 0.8);

    owner.restore(true, Some(reading(NOW - 1_000, 0.2)), NOW);
    assert_eq!(owner.snapshot(), Some(&live));

    // Another window can have opened on the same sparse observation.
    let mut reopened = ProbeOwner::new(Account::system(Provider::Codex));
    reopened.restore(
        true,
        Some(Entry {
            snapshot: live,
            ..reading(initial, 0.2)
        }),
        NOW,
    );
    reopened.restore(true, Some(reading(NOW - 1_000, 0.2)), NOW);
    assert_eq!(reopened.snapshot().unwrap().windows[0].used, 0.8);

    let mut next = reading(NOW + 1, 0.9);
    next.identity.as_mut().unwrap().email = Some("new-login@example.invalid".into());
    for target in [&mut owner, &mut reopened] {
        target.restore(true, Some(next.clone()), NOW + 1);
        assert_eq!(target.snapshot().unwrap().windows[0].used, 0.9);
        assert!(target.has_fresh_cached_usage(NOW + 1));
    }

    let mut older_login = ProbeOwner::new(Account::system(Provider::Codex));
    older_login.restore(true, Some(reading(initial, 0.2)), NOW);
    assert!(
        older_login
            .report(
                [(
                    LiveReport::CodexLimits(LimitsUpdate {
                        windows: vec![window(0.1)],
                        credits: None,
                        plan: None,
                        limited: false,
                    }),
                    NOW + 2
                )],
                Some(true),
                NOW + 2,
            )
            .save_usage
    );
    reopened.restore(
        true,
        Some(Entry {
            snapshot: older_login.snapshot().unwrap().clone(),
            ..reading(initial, 0.2)
        }),
        NOW + 2,
    );
    assert_eq!(reopened.identity(), next.identity.as_ref());
    assert_eq!(reopened.snapshot().unwrap().windows[0].used, 0.9);
}

#[test]
fn cached_usage_cannot_cross_a_newer_codex_login_change() {
    let mut owner = ProbeOwner::new(Account::system(Provider::Codex));
    let reading = |at, email: &str| Entry {
        identity: Some(Identity {
            email: Some(email.into()),
            ..Identity::default()
        }),
        snapshot: UsageSnapshot {
            ordinary_usage_allowed: Some(true),
            ..ok(at)
        },
        inventory_observed_at: Some(at),
    };
    let original = reading(NOW - 2_000, "old@example.invalid");
    owner.restore(true, Some(original.clone()), NOW);
    assert!(
        owner
            .report(
                [(
                    LiveReport::CodexLogin(LoginUpdate {
                        chatgpt: false,
                        plan: None,
                    }),
                    NOW,
                )],
                Some(true),
                NOW,
            )
            .refresh
    );

    for at in [NOW - 1_000, NOW] {
        owner.restore(true, Some(reading(at, "old@example.invalid")), NOW);
        assert_eq!(
            owner.snapshot().unwrap().observed_at,
            original.snapshot.observed_at
        );
        assert!(owner.usage_invalidated(NOW));
        assert!(!owner.has_fresh_cached_usage(NOW));
    }

    let signed_in = reading(NOW + 1, "new@example.invalid");
    owner.restore(true, Some(signed_in.clone()), NOW + 1);
    assert_eq!(owner.identity(), signed_in.identity.as_ref());
    assert!(!owner.usage_invalidated(NOW + 1));
    assert!(owner.has_fresh_cached_usage(NOW + 1));
}

#[test]
fn quota_free_cached_usage_restores_muse_sign_in() {
    let mut owner = ProbeOwner::new(Account::system(Provider::Muse));
    owner.restore(
        true,
        Some(Entry {
            identity: None,
            snapshot: ok(NOW),
            inventory_observed_at: Some(NOW),
        }),
        NOW,
    );
    assert_eq!(owner.snapshot().unwrap().status, UsageStatus::Ok);
    assert!(!owner.has_fresh_cached_usage(NOW));
}

#[test]
fn cached_muse_limits_are_shown_though_they_name_no_login() {
    let entry = |observed_at, used| {
        let mut snapshot = ok(observed_at);
        snapshot.windows = vec![cagents::account::UsageWindow {
            key: "muse:weekly".into(),
            kind: cagents::account::WindowKind::Weekly,
            label: "Weekly".into(),
            used,
            resets_at: None,
            span_secs: None,
            binding: false,
        }];
        Entry {
            identity: None,
            snapshot,
            inventory_observed_at: Some(observed_at),
        }
    };
    let used = |owner: &ProbeOwner| {
        let windows = owner.snapshot().map(|snapshot| &snapshot.windows);
        windows
            .and_then(|windows| windows.first())
            .map(|window| window.used)
    };
    let mut owner = ProbeOwner::new(Account::system(Provider::Muse));
    owner.restore(true, Some(entry(NOW, 0.2)), NOW);
    assert_eq!(used(&owner), Some(0.2));
    // What its sign-in is called, where that is known, only names the account.
    let name = SignInName::Address("me@example.test".into());
    let mut named = entry(NOW, 0.3);
    named.identity = Some(Identity {
        sign_in_name: Some(name.clone()),
        ..Identity::default()
    });
    let mut owner = ProbeOwner::new(Account::system(Provider::Muse));
    owner.restore(true, Some(named), NOW);
    assert_eq!(used(&owner), Some(0.3));
    assert_eq!(owner.usage().sign_in_name, Some(name));
    let mut owner = ProbeOwner::new(Account::system(Provider::Claude));
    owner.restore(true, Some(entry(NOW, 0.2)), NOW);
    assert_eq!(used(&owner), None, "another login's, for all that is known");
}

/// A reset used from a terminal or in another window changes only its row in
/// the cache, dated by the request. A window takes that on, and doesn't let a
/// report that repeats older resets bring it back.
#[test]
fn a_reset_used_elsewhere_leaves_this_window_without_a_new_reading() {
    use cagents::account::{ResetKind, ResetScope, UsageReset};
    let identity = |email: &str| Identity {
        email: Some(email.into()),
        ..Identity::default()
    };
    let read = |observed_at, count, read_at| {
        let mut snapshot = UsageSnapshot::state(UsageStatus::Limited, "", observed_at);
        snapshot.source = cagents::account::UsageSource::Probe;
        snapshot.resets = vec![UsageReset {
            id: "weekly".into(),
            kind: ResetKind::Granted,
            scopes: vec![ResetScope::AccountWeekly],
            available_count: count,
            expires_at: None,
            usable: true,
            unused_limit_hold: None,
            restriction: None,
            claude_usage: None,
            read_at,
        }];
        snapshot
    };
    for (email, left) in [("me@example.test", 0), ("other@example.test", 1)] {
        let mut owner = ProbeOwner::new(Account::system(Provider::Claude));
        owner.usage.reading.identity = Some(identity("me@example.test"));
        owner.usage.reading.snapshot = Some(read(NOW, 1, None));
        owner.full_observed_at = Some(NOW);
        let count = |owner: &ProbeOwner| owner.snapshot().unwrap().resets[0].available_count;
        let used = Entry {
            identity: Some(identity(email)),
            snapshot: read(NOW, 0, Some(NOW + 10)),
            inventory_observed_at: Some(NOW),
        };
        owner.restore(true, Some(used), NOW + 20);
        assert_eq!(count(&owner), left, "{email}");
        if left == 0 {
            let repeated = Entry {
                identity: Some(identity(email)),
                snapshot: read(NOW + 30, 1, None),
                inventory_observed_at: Some(NOW),
            };
            owner.restore(true, Some(repeated), NOW + 40);
            assert_eq!(count(&owner), 0);
            let reported = Entry {
                identity: Some(identity(email)),
                snapshot: read(NOW + 50, 1, None),
                inventory_observed_at: Some(NOW + 50),
            };
            owner.restore(true, Some(reported), NOW + 60);
            assert_eq!(count(&owner), 1);
        }
    }
}

#[test]
fn unidentified_cached_usage_does_not_satisfy_refocus() {
    for identity in [
        None,
        Some(Identity {
            plan: Some("plus".into()),
            ..Identity::default()
        }),
    ] {
        let mut owner = ProbeOwner::new(Account::system(Provider::Claude));
        owner.restore(
            true,
            Some(Entry {
                identity,
                snapshot: UsageSnapshot::state(UsageStatus::Limited, "", NOW),
                inventory_observed_at: Some(NOW),
            }),
            NOW,
        );
        assert!(owner.snapshot().is_none());
        assert!(!owner.has_fresh_cached_usage(NOW));
    }

    let mut owner = ProbeOwner::new(Account::system(Provider::Claude));
    let probe = request(&mut owner, Trigger::Manual, NOW);
    let identity = Identity {
        email: Some("claude@example.invalid".into()),
        ..Identity::default()
    };
    applied(
        &mut owner,
        answer(probe, ok(NOW), Some(identity.clone())),
        NOW,
    );
    let next = NOW + schedule::REFRESH_INTERVAL;
    let probe = request(&mut owner, Trigger::Focus, next);
    let mut cached = UsageSnapshot::state(UsageStatus::Limited, "", next);
    cached.source = cagents::account::UsageSource::Cache;
    applied(&mut owner, answer(probe, cached, None), next);
    assert_eq!(owner.identity(), Some(&identity));
    assert_eq!(owner.snapshot().unwrap().observed_at, NOW);
    assert!(owner.usage_invalidated(next));
    assert!(!owner.has_fresh_cached_usage(next));
}

#[test]
fn newer_unidentified_cached_quota_invalidates_verified_usage() {
    for provider in [Provider::Claude, Provider::Codex] {
        let mut owner = ProbeOwner::new(Account::system(provider));
        let verified_at = NOW - 6 * 60_000;
        owner.restore(
            true,
            Some(Entry {
                identity: Some(Identity {
                    email: Some("known@example.invalid".into()),
                    ..Identity::default()
                }),
                snapshot: ok(verified_at),
                inventory_observed_at: Some(verified_at),
            }),
            NOW,
        );
        let unidentified = |at| Entry {
            identity: None,
            snapshot: UsageSnapshot::state(UsageStatus::Limited, "", at),
            inventory_observed_at: Some(at),
        };
        owner.restore(true, Some(unidentified(verified_at)), NOW);
        assert!(owner.has_fresh_cached_usage(NOW));

        owner.restore(true, Some(unidentified(NOW - 1)), NOW);
        let current = owner.snapshot().unwrap();
        assert_eq!(current.observed_at, verified_at);
        assert_eq!(current.status, UsageStatus::Ok);
        assert!(!owner.has_fresh_cached_usage(NOW));
        assert!(request(&mut owner, Trigger::Focus, NOW).force());
    }
}

#[test]
fn unidentified_cached_quota_cannot_supply_the_first_reading_for_a_known_login() {
    let mut owner = ProbeOwner::new(Account::system(Provider::Claude));
    let identity = Identity {
        email: Some("known@example.invalid".into()),
        ..Identity::default()
    };
    owner.registered_login(Some(identity.clone()), None, NOW);
    owner.restore(
        true,
        Some(Entry {
            identity: None,
            snapshot: UsageSnapshot::state(UsageStatus::Limited, "", NOW - 1),
            inventory_observed_at: Some(NOW - 1),
        }),
        NOW,
    );
    assert!(owner.snapshot().is_none());
    assert_eq!(owner.identity(), Some(&identity));
}

fn applied(owner: &mut ProbeOwner, reply: Reply, now: Millis) -> Effects {
    let Some(Completion::Applied(effects)) =
        owner.complete(reply, Some(true), LoginWatch::NoTerminal, now)
    else {
        panic!("expected the current reply to settle")
    };
    *effects
}

#[test]
fn a_reply_is_bound_to_the_account_and_home_that_admitted_it() {
    let on_device = |path: &str| Account {
        provider: Provider::Codex,
        home: AccountHome::SystemAt { path: path.into() },
    };
    let mut original = ProbeOwner::new(on_device("/fixture/old"));
    let mut replacement = ProbeOwner::new(on_device("/fixture/new"));
    let mut other = ProbeOwner::new(Account::system(Provider::Claude));
    let old = request(&mut original, Trigger::Manual, NOW);
    assert_eq!(old.account(), original.account());
    let reply = answer(old, ok(NOW), None);
    assert_eq!(reply.account_id(), replacement.account_id());
    assert_ne!(reply.account_id(), other.account_id());

    let fresh = request(&mut replacement, Trigger::Manual, NOW);
    let other_request = request(&mut other, Trigger::Manual, NOW);
    assert!(
        replacement
            .complete(reply.clone(), Some(true), LoginWatch::NoTerminal, NOW)
            .is_none()
    );
    assert!(
        other
            .complete(reply, Some(true), LoginWatch::NoTerminal, NOW)
            .is_none()
    );
    assert!(replacement.snapshot().is_none());
    assert!(other.snapshot().is_none());

    applied(&mut replacement, answer(fresh, ok(NOW), None), NOW);
    applied(&mut other, answer(other_request, ok(NOW), None), NOW);
}

#[test]
fn a_blocked_admission_keeps_the_receipt_and_a_duplicate_leaves_the_watch_alone() {
    let mut owner = ProbeOwner::new(Account::system(Provider::Claude));
    let due = request(&mut owner, Trigger::Manual, NOW);
    assert!(matches!(
        owner.admit(Trigger::Manual, NOW + 1, true, false),
        Admission::Idle
    ));
    let reply = answer(due, ok(NOW), None);
    applied(&mut owner, reply.clone(), NOW + 2);

    assert!(
        owner
            .complete(
                reply,
                Some(true),
                LoginWatch::Ended { succeeded: true },
                NOW + 2
            )
            .is_none()
    );
    assert!(!owner.schedule().awaiting_login(NOW + 2));
    assert!(!owner.profile_pending);
    assert!(!owner.record_finished_login);
}

#[test]
fn waiting_for_another_account_does_not_spend_manual_admission() {
    let mut owner = ProbeOwner::new(Account::system(Provider::Codex));
    assert!(matches!(
        owner.admit(Trigger::Manual, NOW, true, true),
        Admission::Queue(Trigger::Manual)
    ));
    assert!(owner.schedule().started().is_none());
    assert_eq!(
        request(&mut owner, Trigger::Manual, NOW).trigger(),
        Trigger::Manual
    );
}

#[test]
fn an_expired_reply_cannot_consume_the_read_that_replaces_it() {
    let mut owner = ProbeOwner::new(Account::system(Provider::Codex));
    let old = request(&mut owner, Trigger::Manual, NOW)
        .answered(Outcome::Failed("old failure".into()), false);
    let later = NOW + schedule::IN_FLIGHT_LIMIT;
    let fresh = request(&mut owner, Trigger::Manual, later);

    assert!(
        owner
            .complete(old, Some(true), LoginWatch::NoTerminal, later)
            .is_none()
    );
    assert_eq!(owner.schedule().started(), Some(later));
    assert_eq!(owner.schedule().failures(), 0);
    applied(&mut owner, answer(fresh, ok(later), None), later);
}

#[test]
fn accepted_usage_and_failures_keep_the_schedule_and_limit_backoff() {
    let mut owner = ProbeOwner::new(Account::system(Provider::Claude));
    let due = request(&mut owner, Trigger::Manual, NOW);
    applied(&mut owner, answer(due, ok(NOW), None), NOW);
    assert!(matches!(
        owner.admit(Trigger::Tick, NOW + 1, true, false),
        Admission::Idle
    ));

    let later = NOW + schedule::MANUAL_DEBOUNCE;
    let failed = request(&mut owner, Trigger::Manual, later)
        .answered(Outcome::Failed("fixture".into()), false);
    applied(&mut owner, failed, later);
    assert_eq!(owner.failure(), Some("fixture"));
    assert_eq!(owner.schedule().failures(), 1);
    assert!(matches!(
        owner.admit(Trigger::Limit, later + 1, true, false),
        Admission::RetryLimit
    ));
}

#[test]
fn a_failed_check_keeps_the_login_and_models_it_read() {
    let identity = |email: &str| Identity {
        email: Some(email.into()),
        plan: Some("max".into()),
        ..Identity::default()
    };
    let models = CatalogObservation {
        catalog: Catalog {
            models: Vec::new(),
            observed_at: NOW,
            default_model: None,
            reasoning_defaults: Default::default(),
            effort_descriptions: Default::default(),
        },
        reasoning_observed_at: None,
        probed: true,
    };
    let failed = |email: &str| {
        Outcome::Failed(Failure::after(
            "fixture",
            Some(identity(email)),
            Some(models.clone()),
        ))
    };

    let mut owner = ProbeOwner::new(Account::system(Provider::Claude));
    let first = request(&mut owner, Trigger::Manual, NOW).answered(failed("first@x.test"), false);
    let effects = applied(&mut owner, first, NOW);
    assert_eq!(effects.catalog.as_ref(), Some(&models));
    assert_eq!(owner.failure(), Some("fixture"));
    assert!(owner.snapshot().is_none());
    assert_eq!(owner.identity(), Some(&identity("first@x.test")));

    // Figures on record keep the login they were read for.
    let later = NOW + schedule::IN_FLIGHT_LIMIT;
    let answered = request(&mut owner, Trigger::Manual, later);
    let answered = answer(answered, ok(later), Some(identity("first@x.test")));
    applied(&mut owner, answered, later);
    let last = later + schedule::IN_FLIGHT_LIMIT;
    let other = request(&mut owner, Trigger::Manual, last).answered(failed("other@x.test"), false);
    applied(&mut owner, other, last);
    assert_eq!(owner.failure(), Some("fixture"));
    assert_eq!(owner.identity(), Some(&identity("first@x.test")));
}

#[test]
fn resetting_usage_abandons_the_pre_reset_read() {
    let mut owner = ProbeOwner::new(Account::system(Provider::Claude));
    let old = request(&mut owner, Trigger::Manual, NOW);
    owner.abandon();
    assert!(!owner.schedule().in_flight(NOW));
    assert!(
        owner
            .complete(
                answer(old, ok(NOW), None),
                Some(true),
                LoginWatch::NoTerminal,
                NOW
            )
            .is_none()
    );
    assert!(request(&mut owner, Trigger::Manual, NOW).force());
}

#[test]
fn finishing_a_claude_sign_in_invalidates_the_profile_on_an_in_flight_reply() {
    let mut owner = ProbeOwner::new(Account::system(Provider::Claude));
    owner.begin_sign_in(NOW);
    let old = request(&mut owner, Trigger::Manual, NOW);
    owner.begin_sign_in(NOW + 1);
    let current = request(&mut owner, Trigger::Manual, NOW + 1);
    assert!(current.refresh_profile());
    assert!(
        owner
            .complete(
                old.answered(Outcome::Busy, true),
                Some(true),
                LoginWatch::NoTerminal,
                NOW
            )
            .is_none()
    );

    let with_plan = |plan: &str, at| UsageSnapshot {
        plan: Some(plan.into()),
        ..ok(at)
    };
    let profile_answer = |request: Request, plan: &str, at| {
        request.answered(
            Outcome::Answered {
                identity: None,
                snapshot: Box::new(with_plan(plan, at)),
                catalog: None,
            },
            true,
        )
    };
    let Some(Completion::Applied(effects)) = owner.complete(
        profile_answer(current, "previous", NOW + 1),
        Some(true),
        LoginWatch::Ended { succeeded: true },
        NOW + 1,
    ) else {
        panic!("expected the current reply to settle")
    };
    assert!(effects.clear_login_terminal);
    assert!(owner.snapshot().unwrap().plan.is_none());
    let later = NOW + schedule::MANUAL_DEBOUNCE + 1;
    let next = request(&mut owner, Trigger::Manual, later);
    assert!(next.refresh_profile());
    assert!(next.record_finished_login());
    applied(&mut owner, profile_answer(next, "current", later), later);
    assert_eq!(owner.snapshot().unwrap().plan.as_deref(), Some("current"));
}

/// Only Claude's profile is invalidated by a sign-in, but anybody may have
/// signed in to any provider's account.
#[test]
fn the_check_after_a_finished_sign_in_expects_another_login() {
    for provider in [Provider::Claude, Provider::Codex, Provider::Antigravity] {
        for (succeeded, expected) in [(true, true), (false, provider == Provider::Claude)] {
            let mut owner = ProbeOwner::new(Account::system(provider));
            owner.discover(true, Some(true), false);
            let first = request(&mut owner, Trigger::Manual, NOW);
            assert!(!first.after_sign_in(), "{provider:?}");
            applied(&mut owner, answer(first, ok(NOW), None), NOW);

            owner.begin_sign_in(NOW + 1);
            assert!(owner.watch_login(LoginWatch::Ended { succeeded }, NOW + 2));
            let later = NOW + schedule::MANUAL_DEBOUNCE + 1;
            let next = request(&mut owner, Trigger::Manual, later);
            assert_eq!(next.after_sign_in(), expected, "{provider:?} {succeeded}");
        }
    }
}

#[test]
fn a_probe_started_before_a_missing_home_retains_history_without_reviving_it() {
    let mut owner = ProbeOwner::new(Account::system(Provider::Claude));
    owner.discover(true, Some(true), false);
    let due = request(&mut owner, Trigger::Manual, NOW);
    owner.discover(false, Some(true), false);
    owner.restore(false, None, NOW + 1);
    applied(&mut owner, answer(due, ok(NOW + 2), None), NOW + 2);
    assert_eq!(owner.snapshot().unwrap().observed_at, NOW + 2);
    assert!(!owner.present());

    let later = NOW + schedule::MANUAL_DEBOUNCE;
    let fresh = request(&mut owner, Trigger::Manual, later);
    applied(&mut owner, answer(fresh, ok(later), None), later);
    assert!(owner.present());
}

#[test]
fn an_older_full_reply_preserves_live_rejection_and_its_catalog_still_arrives() {
    let mut owner = ProbeOwner::new(Account::system(Provider::Claude));
    let initial = request(&mut owner, Trigger::Manual, NOW - schedule::MANUAL_DEBOUNCE);
    let identity = Identity {
        email: Some("person@fixture.invalid".into()),
        ..Identity::default()
    };
    applied(
        &mut owner,
        answer(initial, ok(NOW - 1), Some(identity.clone())),
        NOW - 1,
    );
    let due = request(&mut owner, Trigger::Manual, NOW);
    assert!(
        owner
            .report(
                [(
                    LiveReport::Claude(LiveUpdate {
                        windows: vec![],
                        status: Some(UsageStatus::Limited)
                    }),
                    NOW + 2
                )],
                Some(true),
                NOW + 2
            )
            .save_usage
    );
    let catalog = CatalogObservation::from(Catalog {
        models: vec![],
        observed_at: NOW + 1,
        default_model: None,
        reasoning_defaults: Default::default(),
        effort_descriptions: Default::default(),
    });
    let result = due.answered(
        Outcome::Answered {
            identity: Some(identity),
            snapshot: Box::new(ok(NOW + 1)),
            catalog: Some(Box::new(catalog.clone())),
        },
        false,
    );
    let effects = applied(&mut owner, result, NOW + 2);
    assert_eq!(owner.snapshot().unwrap().status, UsageStatus::Limited);
    assert_eq!(owner.snapshot().unwrap().observed_at, NOW + 2);
    assert_eq!(owner.inventory_observed_at(), Some(NOW + 1));
    assert!(effects.save_usage);
    assert_eq!(effects.catalog, Some(catalog));
}

#[test]
fn a_codex_plan_report_can_be_verified_by_its_in_flight_forced_read() {
    let mut owner = ProbeOwner::new(Account::system(Provider::Codex));
    let identity = |plan: &str| Identity {
        email: Some("person@fixture.invalid".into()),
        plan: Some(plan.into()),
        ..Identity::default()
    };
    let snapshot = |plan: &str, at| UsageSnapshot {
        plan: Some(plan.into()),
        codex_partial_observations: Default::default(),
        codex_plan_observed_at: Some(at),
        ..ok(at)
    };
    let initial = request(&mut owner, Trigger::Manual, NOW - schedule::MANUAL_DEBOUNCE);
    applied(
        &mut owner,
        answer(initial, snapshot("plus", NOW - 1), Some(identity("plus"))),
        NOW - 1,
    );
    let due = request(&mut owner, Trigger::Manual, NOW);
    let plan_report = |plan: &str| {
        LiveReport::CodexLogin(LoginUpdate {
            chatgpt: true,
            plan: Some(plan.into()),
        })
    };
    assert!(
        owner
            .report(
                [
                    (plan_report("pro"), NOW + 1),
                    (plan_report("team"), NOW + 2)
                ],
                Some(true),
                NOW + 2
            )
            .refresh
    );
    applied(
        &mut owner,
        answer(due, snapshot("team", NOW + 3), Some(identity("team"))),
        NOW + 3,
    );
    assert_eq!(owner.inventory_observed_at(), Some(NOW + 3));

    let later = NOW + schedule::MANUAL_DEBOUNCE;
    let interrupted = request(&mut owner, Trigger::Manual, later);
    owner.invalidate_inventory();
    assert!(
        owner
            .report([(plan_report("plus"), later + 1)], Some(true), later + 1)
            .refresh
    );
    applied(
        &mut owner,
        answer(
            interrupted,
            snapshot("plus", later + 2),
            Some(identity("plus")),
        ),
        later + 2,
    );
    assert_eq!(owner.inventory_observed_at(), None);
}

#[test]
fn catalog_and_usage_compare_their_own_times_to_the_codex_login_change() {
    for (catalog_at, usage_at, keeps_catalog) in
        [(NOW + 1, NOW + 3, false), (NOW + 3, NOW + 1, true)]
    {
        let mut owner = ProbeOwner::new(Account::system(Provider::Codex));
        let initial = request(&mut owner, Trigger::Focus, NOW - 1);
        applied(&mut owner, answer(initial, ok(NOW - 1), None), NOW - 1);
        let due = request(&mut owner, Trigger::Manual, NOW);
        let login = |chatgpt| {
            LiveReport::CodexLogin(LoginUpdate {
                chatgpt,
                plan: None,
            })
        };
        let effects = owner.report(
            [(login(true), NOW), (login(false), NOW + 2)],
            Some(true),
            NOW + 2,
        );
        assert!(effects.refresh);
        let catalog = Catalog {
            models: vec![],
            observed_at: catalog_at,
            default_model: None,
            reasoning_defaults: Default::default(),
            effort_descriptions: Default::default(),
        };
        let effects = applied(
            &mut owner,
            due.answered(
                Outcome::Answered {
                    identity: None,
                    snapshot: Box::new(ok(usage_at)),
                    catalog: Some(Box::new(catalog.into())),
                },
                false,
            ),
            NOW + 3,
        );
        assert_eq!(effects.catalog.is_some(), keeps_catalog);
        if keeps_catalog {
            assert_eq!(owner.snapshot().unwrap().observed_at, NOW - 1);
        }
    }
}

/// Codex on an API key names no one and has no usage to report, and works.
#[test]
fn a_login_without_usage_to_report_keeps_its_place() {
    for (identity, present) in [(Some(Identity::default()), true), (None, false)] {
        let mut owner = ProbeOwner::new(Account::system(Provider::Codex));
        owner.discover(true, Some(true), false);
        let due = request(&mut owner, Trigger::Manual, NOW);
        let no_usage = UsageSnapshot::state(UsageStatus::Unavailable, "", NOW + 1);
        applied(&mut owner, answer(due, no_usage, identity), NOW + 1);
        assert_eq!(owner.present(), present);
    }
}

#[test]
fn antigravity_busy_releases_manual_refresh_and_signed_out_is_an_answer() {
    let mut owner = ProbeOwner::new(Account::system(Provider::Antigravity));
    let due = request(&mut owner, Trigger::Manual, NOW);
    applied(&mut owner, due.answered(Outcome::Busy, false), NOW + 1);
    let retry = request(&mut owner, Trigger::Manual, NOW + 1);
    let signed_out = UsageSnapshot::state(UsageStatus::NeedsLogin, "", NOW + 1);
    applied(&mut owner, answer(retry, signed_out, None), NOW + 1);
    assert_eq!(owner.snapshot().unwrap().status, UsageStatus::NeedsLogin);
    assert!(owner.present());
    assert_eq!(owner.schedule().failures(), 0);
    assert!(!owner.schedule().manual_ready(NOW + 2));
}

/// Antigravity's cached figures are never taken, since nothing vouches for
/// whose they are. Its sign-in's address is, and only as a name.
#[test]
fn an_antigravity_address_names_the_account_and_changes_nothing_else() {
    let entry = |address: Option<&str>, status, at| {
        let mut snapshot = UsageSnapshot::state(status, "", at);
        snapshot.ordinary_usage_allowed = (status == UsageStatus::Ok).then_some(true);
        Entry {
            identity: Some(Identity {
                plan: Some("pro".into()),
                sign_in_name: address.map(|address| SignInName::Address(address.to_owned())),
                ..Identity::default()
            }),
            snapshot,
            inventory_observed_at: Some(at),
        }
    };
    // Far enough apart that each check is let through.
    let at = |minutes: Millis| NOW + minutes * schedule::MANUAL_DEBOUNCE;
    let address = |owner: &ProbeOwner| owner.usage().sign_in_name.clone();
    let [me, you] = ["me@example.test", "you@example.test"]
        .map(|name| Some(SignInName::Address(name.to_owned())));
    let mut owner = ProbeOwner::new(Account::managed(
        Provider::Antigravity,
        "00000000-0000-0000-0000-000000000001".parse().unwrap(),
        "/homes/agy".into(),
    ));
    let mut unnamed = ProbeOwner::new(owner.account().clone());
    owner.restore(
        true,
        Some(entry(Some("me@example.test"), UsageStatus::Ok, NOW)),
        NOW,
    );
    unnamed.restore(true, Some(entry(None, UsageStatus::Ok, NOW)), NOW);
    assert_eq!(address(&owner), me);
    for owner in [&owner, &unnamed] {
        assert_eq!(owner.identity(), None);
        assert_eq!(owner.snapshot(), None);
        assert!(!owner.has_fresh_cached_usage(NOW));
    }

    // An older release that wrote the entry since left the address out.
    owner.restore(true, Some(entry(None, UsageStatus::Ok, at(1))), at(1));
    assert_eq!(address(&owner), me);

    // A check's own answer is the latest word, and what it says of the login
    // is what it said before there was an address.
    let reported = |name: Option<SignInName>| Identity {
        plan: Some("pro".into()),
        sign_in_name: name,
        ..Identity::default()
    };
    let due = request(&mut owner, Trigger::Manual, at(2));
    let effects = applied(
        &mut owner,
        answer(due, ok(at(2)), Some(reported(you.clone()))),
        at(2),
    );
    assert_eq!(address(&owner), you);
    assert_eq!(owner.identity(), Some(&reported(None)));
    assert_eq!(effects.learned_identity, Some(reported(None)));
    assert_eq!(
        owner.usage().recorded_identity(),
        Some(reported(you.clone()))
    );

    // Signed out, it stays who it was, whether or not the answer says so.
    for (now, said) in [(at(3), None), (at(4), me.clone())] {
        let due = request(&mut owner, Trigger::Manual, now);
        let signed_out = UsageSnapshot::state(UsageStatus::NeedsLogin, "", now);
        let identity = said.clone().map(|name| Identity {
            sign_in_name: Some(name),
            ..Identity::default()
        });
        applied(&mut owner, answer(due, signed_out, identity), now);
        assert_eq!(address(&owner), said.or(you.clone()));
        assert_eq!(owner.identity(), Some(&reported(None)));
    }

    // A check whose figures could not be read still names the sign-in.
    let due = request(&mut owner, Trigger::Manual, at(5));
    let failure = Failure::after(
        "No figures",
        Some(Identity {
            sign_in_name: you.clone(),
            ..Identity::default()
        }),
        None,
    );
    applied(
        &mut owner,
        due.answered(Outcome::Failed(failure), false),
        at(5),
    );
    assert_eq!(address(&owner), you);
    assert_eq!(owner.identity(), Some(&reported(None)));

    // Signed in by an `agy` that says nothing of whose sign-in it is, the
    // account is not called by an address that may no longer be its.
    let due = request(&mut owner, Trigger::Manual, at(6));
    applied(
        &mut owner,
        answer(due, ok(at(6)), Some(reported(None))),
        at(6),
    );
    assert_eq!(address(&owner), None);
}

/// Coming back to a page that says an agent is signed out asks again at once,
/// without trusting the answer another window saved. A signed-in one waits as
/// usual.
#[test]
fn coming_back_rechecks_only_an_account_that_was_signed_out() {
    for (status, asks) in [(UsageStatus::NeedsLogin, true), (UsageStatus::Ok, false)] {
        let mut owner = ProbeOwner::new(Account::system(Provider::Codex));
        let first = request(&mut owner, Trigger::Focus, NOW);
        applied(
            &mut owner,
            answer(first, UsageSnapshot::state(status, "", NOW), None),
            NOW,
        );
        let back = NOW + schedule::LOGIN_RETURN;
        assert!(!owner.due(Trigger::Focus, back, true));
        owner.recheck_signed_out(back);
        assert_eq!(owner.due(Trigger::Focus, back, true), asks);
        if asks {
            assert!(request(&mut owner, Trigger::Focus, back).force());
        }
    }
}

#[test]
fn a_limit_reply_stays_with_the_organization_that_exhausted_its_quota() {
    let mut owner = ProbeOwner::new(Account::system(Provider::Codex));
    let login = Identity {
        email: Some("person@fixture.invalid".into()),
        organization: Some("original".into()),
        ..Identity::default()
    };
    owner.usage.reading.identity = Some(login.clone());
    let due = request(&mut owner, Trigger::Limit, NOW);
    owner.usage.reading.identity = Some(Identity {
        organization: Some("other".into()),
        ..login.clone()
    });
    let reply = answer(due, ok(NOW), Some(login.clone()));
    assert!(
        owner
            .complete(reply, Some(true), LoginWatch::NoTerminal, NOW)
            .is_none()
    );
    assert!(!owner.schedule().in_flight(NOW));

    let later = NOW + schedule::LIMIT_DEBOUNCE;
    owner.usage.reading.identity = Some(login.clone());
    let due = request(&mut owner, Trigger::Limit, later);
    let changed_plan = Identity {
        plan: Some("pro".into()),
        ..login
    };
    owner.usage.reading.identity = Some(changed_plan.clone());
    applied(
        &mut owner,
        answer(due, ok(later), Some(changed_plan)),
        later,
    );
}
