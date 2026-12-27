use super::*;
use crate::account::Account;

const NOW: u64 = 1_000_000_000;
const HOUR: u64 = 3_600;
const DAY: u64 = 24 * HOUR;
const WEEK: u64 = 7 * DAY;

fn variant(provider: Provider) -> CommandVariant<'static> {
    CommandVariant {
        provider,
        model: None,
        effort: None,
    }
}

fn account<'a>(
    id: &'a AccountId,
    provider: Provider,
    usage: Option<&'a UsageSnapshot>,
) -> CommandAccount<'a> {
    CommandAccount {
        id,
        provider,
        label: None,
        enabled: true,
        signed_in: true,
        usage,
        antigravity_models: None,
        sessions: &[],
        expected_subagents: 0,
        evidence: None,
    }
}

/// Conversations at work on an account.
fn busy(count: usize) -> Vec<capacity::Session> {
    let working = capacity::Session {
        working: true,
        began_at: None,
        finished_at: None,
        autonomous: false,
        subagents: 0,
    };
    vec![working; count]
}

/// Routes an autonomous run, as commands do.
fn route(
    variants: &[CommandVariant<'_>],
    accounts: &[CommandAccount<'_>],
    pinned: Option<&[AccountId]>,
    now: u64,
) -> RoutingEvaluation {
    route_command(
        variants,
        accounts,
        pinned,
        Proposal { autonomous: true },
        now,
    )
}

fn window(kind: WindowKind, used: f32, time_left: Option<u64>) -> UsageWindow {
    let (label, span_secs) = match kind {
        WindowKind::Weekly => ("Weekly", Some(WEEK)),
        WindowKind::Session => ("5-hour", Some(5 * HOUR)),
        WindowKind::Other => ("Monthly", Some(30 * DAY)),
        WindowKind::Scoped => ("Model allowance", None),
    };
    UsageWindow {
        key: label.into(),
        kind,
        label: label.into(),
        used,
        resets_at: time_left.map(|seconds| (NOW / 1_000 + seconds) as i64),
        span_secs,
        binding: false,
    }
}

fn reading(windows: impl Into<Vec<UsageWindow>>) -> UsageSnapshot {
    UsageSnapshot {
        windows: windows.into(),
        ..UsageSnapshot::state(UsageStatus::Ok, "", NOW)
    }
}

fn capacity(decision: &RoutingEvaluation) -> &CapacityScore {
    let Ok(RoutingBasis::Capacity(score)) = &decision.chosen().unwrap().outcome else {
        panic!("Expected a measured choice: {decision:?}");
    };
    score
}

fn basis_points(value: f64) -> u16 {
    (value * f64::from(FULL_ALLOWANCE)).round() as u16
}

#[test]
fn an_untouched_account_is_safe_for_a_long_autonomous_run() {
    // One autonomous run may outlast a whole session allowance, but so it
    // would on any account: that alone must not make a full one risky, nor
    // put an unmeasured login ahead of it.
    let variants = [variant(Provider::Omp), variant(Provider::Claude)];
    let claude = Account::system(Provider::Claude).id();
    let omp = Account::system(Provider::Omp).id();
    let full = reading([
        window(WindowKind::Session, 0.0, Some(5 * HOUR)),
        window(WindowKind::Weekly, 0.0, Some(WEEK)),
    ]);
    let accounts = [
        account(&omp, Provider::Omp, None),
        account(&claude, Provider::Claude, Some(&full)),
    ];
    let decision = route(&variants, &accounts, None, NOW);
    assert_eq!(decision.chosen().unwrap().account, claude);
    let score = capacity(&decision);
    assert!(score.safe(), "{score:?}");
    assert!(score.avoidable_risk_basis_points < 100, "{score:?}");
    assert!(
        !decision.to_string().contains("likely to run out"),
        "{decision}"
    );
}

#[test]
fn perishable_allowance_wins_among_safe_accounts_across_providers() {
    let variants = [
        variant(Provider::Claude),
        variant(Provider::Codex),
        variant(Provider::Omp),
    ];
    let claude = Account::system(Provider::Claude).id();
    let codex = Account::system(Provider::Codex).id();
    let omp = Account::system(Provider::Omp).id();
    let claude_usage = reading([window(WindowKind::Weekly, 0.15, Some(5 * DAY))]);
    // Less left than Claude, but due to reset tomorrow: more of it would
    // expire unused.
    let codex_usage = reading([window(WindowKind::Weekly, 0.38, Some(DAY))]);
    let accounts = [
        CommandAccount {
            label: Some("work"),
            ..account(&codex, Provider::Codex, Some(&codex_usage))
        },
        account(&omp, Provider::Omp, None),
        account(&claude, Provider::Claude, Some(&claude_usage)),
    ];
    let decision = route(&variants, &accounts, None, NOW);
    assert_eq!(decision.chosen().unwrap().account, codex);
    let score = capacity(&decision);
    assert!(score.safe());
    assert_eq!(score.window, ScoredWindow::Weekly);
    assert_eq!(score.remaining_basis_points, 6_200);
    assert_eq!(score.committed_basis_points, 0);
    assert_eq!(score.time_left_basis_points(NOW), basis_points(1.0 / 7.0));
    assert_eq!(
        decision.to_string(),
        "Routed to Codex · work — 62% of the weekly usage limit left, resets in 1d"
    );
    assert_eq!(
        RoutingAlternative::LessToSpare.to_string(),
        "Less of its usage limit is at risk of going unused"
    );
    assert_eq!(
        RoutingRefusal::UsageUnconfirmed {
            gap: UsageGap::Missing,
        }
        .to_string(),
        "Model usage limit could not be verified because usage is unavailable"
    );
    for (candidate, reason) in decision.alternatives() {
        let expected = if candidate.account == claude {
            RoutingAlternative::LessToSpare
        } else {
            RoutingAlternative::Unmeasured(UsageGap::Missing)
        };
        assert_eq!(reason, expected);
    }

    // A safe measured account beats an unmeasured login, but an unmeasured
    // login comes before a measured account likely to run out.
    let nearly_spent = reading([window(WindowKind::Session, 0.99, Some(4 * HOUR))]);
    let crowded = busy(6);
    let accounts = [
        CommandAccount {
            sessions: &crowded,
            ..account(&codex, Provider::Codex, Some(&nearly_spent))
        },
        account(&omp, Provider::Omp, None),
    ];
    let decision = route(&variants[1..], &accounts, None, NOW);
    assert_eq!(decision.chosen().unwrap().account, omp);
    let (_, reason) = decision.alternatives().next().unwrap();
    assert!(
        matches!(reason, RoutingAlternative::Risky { risk_basis_points } if risk_basis_points > 9_000)
    );
}

#[test]
fn work_in_progress_claims_spare_allowance_and_moves_new_work_elsewhere() {
    let work = Account::system(Provider::Codex).id();
    let peer: AccountId = "codex/ffffffff-ffff-ffff-ffff-ffffffffffff"
        .parse()
        .unwrap();
    let work_usage = reading([
        window(WindowKind::Session, 0.25, Some(4 * HOUR)),
        window(WindowKind::Weekly, 0.25, Some(DAY + 23 * HOUR)),
    ]);
    let peer_usage = reading([
        window(WindowKind::Session, 0.28, Some(4 * HOUR)),
        window(WindowKind::Weekly, 0.28, Some(DAY + 23 * HOUR)),
    ]);
    let variants = [variant(Provider::Codex)];
    let idle = account(&work, Provider::Codex, Some(&work_usage));
    let accounts = [idle, account(&peer, Provider::Codex, Some(&peer_usage))];
    let decision = route(&variants, &accounts, None, NOW);
    assert_eq!(decision.chosen().unwrap().account, work);

    let agents = busy(3);
    let accounts = [
        CommandAccount {
            sessions: &agents,
            ..account(&work, Provider::Codex, Some(&work_usage))
        },
        account(&peer, Provider::Codex, Some(&peer_usage)),
    ];
    let decision = route(&variants, &accounts, None, NOW);
    assert_eq!(decision.chosen().unwrap().account, peer);
    let (candidate, _) = decision.alternatives().next().unwrap();
    assert_eq!(candidate.account, work);
    let Ok(RoutingBasis::Capacity(score)) = &candidate.outcome else {
        panic!("work should still be eligible");
    };
    // The reading stands as reported; the work in progress is an estimate
    // beside it.
    assert_eq!(score.remaining_basis_points, 7_500);
    assert!(score.committed_basis_points > 0);
    assert!(score.spare_basis_points() < 7_500);
    let alone = route(&variants, &accounts[..1], None, NOW).to_string();
    assert!(
        alone.contains("75% of the weekly usage limit left, about "),
        "{alone}"
    );
    assert!(
        alone.contains("% expected for work in progress, resets in 1d 23h"),
        "{alone}"
    );
}

#[test]
fn every_window_counts_toward_risk_in_either_order() {
    let id = Account::system(Provider::Omp).id();
    let variants = [variant(Provider::Omp)];
    let roomy = UsageWindow {
        key: "roomy".into(),
        ..window(WindowKind::Weekly, 0.20, Some(3 * DAY))
    };
    let tight = UsageWindow {
        key: "tight".into(),
        span_secs: Some(5 * HOUR),
        ..window(WindowKind::Session, 0.97, Some(4 * HOUR))
    };
    let mut scores = Vec::new();
    for windows in [
        [roomy.clone(), tight.clone()],
        [tight.clone(), roomy.clone()],
    ] {
        let usage = reading(windows);
        let accounts = [account(&id, Provider::Omp, Some(&usage))];
        let decision = route(&variants, &accounts, None, NOW);
        let score = capacity(&decision).clone();
        assert_eq!(score.window, ScoredWindow::Weekly);
        assert_eq!(score.remaining_basis_points, 8_000);
        assert_eq!(score.risk_window, ScoredWindow::Session);
        assert!(!score.safe());
        assert!(
            decision
                .to_string()
                .contains("likely to run out before the session usage limit resets")
        );
        scores.push(score);
    }
    assert_eq!(scores[0], scores[1]);
}

#[test]
fn uses_the_nominal_span_for_a_known_reset_with_no_reported_span() {
    let id = Account::system(Provider::Codex).id();
    let variants = [variant(Provider::Codex)];
    for (kind, nominal) in [(WindowKind::Session, 5 * HOUR), (WindowKind::Weekly, WEEK)] {
        for (reset, expected_time) in [(None, FULL_ALLOWANCE), (Some(nominal / 5), 2_000)] {
            let unknown_window = UsageWindow {
                span_secs: None,
                ..window(kind, 0.05, reset)
            };
            let reset_ms = unknown_window.reset_ms();
            let usage = reading([unknown_window]);
            let accounts = [account(&id, Provider::Codex, Some(&usage))];
            let decision = route(&variants, &accounts, None, NOW);
            let score = capacity(&decision);
            assert_eq!(score.span_ms, nominal * 1_000);
            assert_eq!(score.time_left_basis_points(NOW), expected_time);
            assert_eq!(score.reset_ms, reset_ms);
            assert_eq!(score.remaining_basis_points, 9_500);
        }
    }
}

#[test]
fn keeps_weekly_evidence_when_the_session_window_has_reset() {
    let id = Account::system(Provider::Codex).id();
    let variants = [variant(Provider::Codex)];
    let read = |allowed, primary_used| {
        codex::parse_rate_limits(
            &serde_json::json!({
                "ordinaryUsageAllowed": allowed,
                "rateLimits": {
                    "primary": {"usedPercent": primary_used, "resetsAt": NOW / 1_000},
                    "secondary": {"usedPercent": 20, "resetsAt": NOW / 1_000 + DAY},
                }
            }),
            NOW - 1,
        )
    };
    for allowed in [None, Some(false)] {
        let usage = read(allowed, 100);
        assert_eq!(usage.status, UsageStatus::Limited);
        assert_eq!(usage.ordinary_usage_allowed, allowed);
        let accounts = [account(&id, Provider::Codex, Some(&usage))];
        assert!(
            route(&variants, &accounts, None, NOW - 1)
                .chosen()
                .is_none()
        );

        let decision = route(&variants, &accounts, None, NOW);
        let score = capacity(&decision);
        assert_eq!(score.window, ScoredWindow::Weekly);
        assert_eq!(score.remaining_basis_points, 8_000);
        assert_eq!(score.reset_ms, Some(NOW + DAY * 1_000));
    }

    let usage = read(Some(false), 20);
    let accounts = [account(&id, Provider::Codex, Some(&usage))];
    let decision = route(&variants, &accounts, None, NOW);
    assert!(decision.chosen().is_none());
    let (candidate, reset) = decision.quota_override().unwrap();
    assert_eq!(reset, None);
    assert_eq!(
        candidate.outcome,
        Err(RoutingRefusal::Limited { reset_ms: None })
    );
    // Codex refused with most of the week left, so no limit is blamed.
    let (_, refusal) = decision.alternatives().next().unwrap();
    assert_eq!(
        refusal.to_string(),
        "The provider isn't taking work on this account right now"
    );
}

#[test]
fn a_sparse_codex_denial_does_not_refresh_the_weekly_evidence() {
    use serde_json::json;

    let id = Account::system(Provider::Codex).id();
    let variants = [variant(Provider::Codex)];
    let weekly = json!({"usedPercent": 20, "resetsAt": NOW / 1_000 + DAY});
    let mut usage = codex::parse_rate_limits(
        &json!({"rateLimits": {"secondary": weekly.clone()}}),
        NOW - schedule::DISPLAY_STALE_AFTER - 1,
    );
    let denial = codex::parse_update(&json!({"rateLimits": {
        "rateLimitReachedType": "primary",
        "primary": {"usedPercent": 100, "resetsAt": NOW / 1_000},
    }}))
    .unwrap();
    assert!(codex::merge_update(&mut usage, denial, NOW - 1_000, NOW));
    assert_eq!(usage.ordinary_usage_allowed, Some(false));
    let accounts = [account(&id, Provider::Codex, Some(&usage))];
    let result = route(&variants, &accounts, None, NOW);
    assert_eq!(
        result.chosen().unwrap().outcome,
        Ok(RoutingBasis::Unmeasured(UsageGap::Stale))
    );

    let refresh = codex::parse_update(&json!({"rateLimits": {"secondary": weekly}})).unwrap();
    assert!(codex::merge_update(&mut usage, refresh, NOW, NOW));
    let accounts = [account(&id, Provider::Codex, Some(&usage))];
    let result = route(&variants, &accounts, None, NOW);
    assert_eq!(capacity(&result).remaining_basis_points, 8_000);
}

#[test]
fn a_model_is_bound_by_matching_windows_only() {
    let claude = Account::system(Provider::Claude).id();
    let codex = Account::system(Provider::Codex).id();
    let omp = Account::system(Provider::Omp).id();
    let claude_usage = claude::parse_usage(
        &serde_json::json!({
            "rate_limits": {"limits": [
                {"kind": "weekly_all", "percent": 24},
                {"kind": "weekly_scoped", "percent": 97, "scope": {"model": {"display_name": "Opus 4.6"}}},
            {"kind": "weekly_scoped", "percent": 97, "scope": {"model": {"display_name": "Fable 5.1"}}},
                {"kind": "weekly_scoped", "percent": 30, "scope": {"model": {"display_name": "Sonnet"}}},
                {"kind": "weekly_surface", "group": "weekly", "percent": 100, "scope": {"surface": "Cowork"}}
            ]}
        }),
        NOW,
    );
    let codex_usage = reading([
        window(WindowKind::Weekly, 0.24, None),
        UsageWindow {
            key: "spark:secondary".into(),
            label: "Weekly · Spark".into(),
            ..window(WindowKind::Scoped, 0.97, None)
        },
    ]);
    let omp_usage = reading([
        window(WindowKind::Weekly, 0.24, None),
        UsageWindow {
            key: "sonnet:7d".into(),
            span_secs: Some(WEEK),
            ..window(WindowKind::Scoped, 0.30, None)
        },
    ]);
    for (id, provider, usage, model, expected) in [
        (
            &claude,
            Provider::Claude,
            &claude_usage,
            Some("claude-opus-4-6"),
            None,
        ),
        (
            &claude,
            Provider::Claude,
            &claude_usage,
            Some("claude-opus-4-6-20260205"),
            None,
        ),
        (
            &claude,
            Provider::Claude,
            &claude_usage,
            Some("claude-opus-4-7"),
            Some(7_600),
        ),
        (
            &claude,
            Provider::Claude,
            &claude_usage,
            Some("claude-fable-5-1"),
            None,
        ),
        (
            &claude,
            Provider::Claude,
            &claude_usage,
            Some("claude-fable-5-2"),
            None,
        ),
        (
            &claude,
            Provider::Claude,
            &claude_usage,
            Some("claude-fable-5-1[1m]"),
            None,
        ),
        (
            &claude,
            Provider::Claude,
            &claude_usage,
            Some("fable"),
            None,
        ),
        (
            &claude,
            Provider::Claude,
            &claude_usage,
            Some("claude-sonnet-4-6"),
            Some(7_000),
        ),
        (&claude, Provider::Claude, &claude_usage, None, Some(7_600)),
        (
            &codex,
            Provider::Codex,
            &codex_usage,
            Some("gpt-5.3-codex-spark"),
            None,
        ),
        (
            &codex,
            Provider::Codex,
            &codex_usage,
            Some("gpt-5.3-codex"),
            Some(7_600),
        ),
        (
            &omp,
            Provider::Omp,
            &omp_usage,
            Some("anthropic/claude-sonnet-4-6"),
            Some(7_000),
        ),
    ] {
        let variants = [CommandVariant {
            model,
            ..variant(provider)
        }];
        let accounts = [account(id, provider, Some(usage))];
        let decision = route(&variants, &accounts, None, NOW);
        let score = capacity(&decision);
        // A matching model allowance with 3% left binds the run; others
        // leave the account's own allowance to decide.
        match expected {
            Some(remaining) => {
                assert!(score.safe(), "{model:?}: {score:?}");
                assert_eq!(score.remaining_basis_points, remaining, "{model:?}");
            }
            None => assert!(!score.safe(), "{model:?}: {score:?}"),
        }
    }
}

/// Claude can name Fable's allowance by a version behind the one in use. Once
/// it is spent it refuses every Fable, and no other family.
#[test]
fn a_spent_fable_allowance_refuses_every_version_of_fable_alone() {
    let id = Account::system(Provider::Claude).id();
    let usage = claude::parse_usage(
        &serde_json::json!({"rate_limits": {"limits": [
            {"kind": "weekly_all", "percent": 24},
            {"kind": "weekly_scoped", "percent": 100, "scope": {"model": {"display_name": "Fable 5.1"}}},
        ]}}),
        NOW,
    );
    let accounts = [account(&id, Provider::Claude, Some(&usage))];
    for (model, refused) in [
        (Some("claude-fable-5-1"), true),
        (Some("claude-fable-5-2"), true),
        (Some("claude-fable-5-2[1m]"), true),
        (Some("fable"), true),
        (Some("claude-opus-5-1"), false),
        (Some("claude-sonnet-5-6"), false),
        (Some("claude-haiku-5-5"), false),
        (None, false),
    ] {
        let variants = [CommandVariant {
            model,
            ..variant(Provider::Claude)
        }];
        let decision = route(&variants, &accounts, None, NOW);
        assert_eq!(decision.chosen().is_none(), refused, "{model:?}");
        if refused {
            let (_, reason) = decision.alternatives().next().unwrap();
            assert_eq!(reason.to_string(), "0% left in Weekly · Fable 5.1");
        }
    }
}

#[test]
fn only_an_exhausted_window_refuses_and_load_raises_the_risk() {
    let id = Account::system(Provider::Claude).id();
    let variants = [variant(Provider::Claude)];
    // No fixed reserve: little left minutes before its reset is safe, and
    // the same allowance hours before its reset is not.
    for (used, reset, agents, safe) in [
        (0.85, 5 * 60, 0, true),
        (0.85, 4 * HOUR, 0, false),
        (0.0, HOUR, 0, true),
        (0.0, HOUR, 6, false),
    ] {
        let usage = reading([
            window(WindowKind::Session, used, Some(reset)),
            window(WindowKind::Weekly, 0.30, Some(3 * DAY)),
        ]);
        let sessions = busy(agents);
        let accounts = [CommandAccount {
            sessions: &sessions,
            ..account(&id, Provider::Claude, Some(&usage))
        }];
        let decision = route(&variants, &accounts, None, NOW);
        let score = capacity(&decision);
        assert_eq!(
            score.safe(),
            safe,
            "{used} used, resets in {reset}s, {agents} agents: {score:?}"
        );
        assert!(decision.quota_override().is_none());
    }
    for (kind, used) in [
        (WindowKind::Session, 1.0),
        (WindowKind::Session, 1.10),
        (WindowKind::Other, 1.0),
    ] {
        let usage = reading([
            window(kind, used, Some(HOUR)),
            window(WindowKind::Weekly, 0.30, Some(DAY)),
        ]);
        let accounts = [account(&id, Provider::Claude, Some(&usage))];
        let decision = route(&variants, &accounts, None, NOW);
        assert!(decision.chosen().is_none());
        let (choice, reset) = decision.quota_override().unwrap();
        assert_eq!(reset, usage.windows[0].reset_ms());
        assert!(matches!(
            choice.outcome,
            Err(RoutingRefusal::LowAllowance {
                remaining_basis_points: 0,
                ..
            })
        ));
    }
    // A model allowance the account isn't asked for refuses nothing.
    let usage = reading([
        window(WindowKind::Scoped, 1.05, Some(DAY)),
        window(WindowKind::Weekly, 0.30, Some(DAY)),
    ]);
    let accounts = [account(&id, Provider::Claude, Some(&usage))];
    let decision = route(&variants, &accounts, None, NOW);
    assert_eq!(capacity(&decision).remaining_basis_points, 7_000);
}

#[test]
fn orders_stale_and_missing_fallbacks_by_preference() {
    let claude = Account::system(Provider::Claude).id();
    let muse = Account::system(Provider::Muse).id();
    let variants = [variant(Provider::Claude), variant(Provider::Muse)];
    let cases = [
        (None, UsageGap::Missing),
        (
            Some(UsageSnapshot {
                observed_at: NOW - schedule::DISPLAY_STALE_AFTER - 1,
                ..reading([window(WindowKind::Session, 0.9, Some(HOUR))])
            }),
            UsageGap::Stale,
        ),
        (
            Some(reading([window(WindowKind::Session, 0.5, Some(0))])),
            UsageGap::Stale,
        ),
        (
            Some(reading([window(WindowKind::Other, 0.5, Some(DAY))])),
            UsageGap::Incomplete,
        ),
    ];
    for (snapshot, gap) in &cases {
        let accounts = [
            account(&muse, Provider::Muse, None),
            account(&claude, Provider::Claude, snapshot.as_ref()),
        ];
        let decision = route(&variants, &accounts, None, NOW);
        assert_eq!(decision.chosen().unwrap().account, claude);
        assert_eq!(
            decision.chosen().unwrap().outcome,
            Ok(RoutingBasis::Unmeasured(*gap))
        );
        assert_eq!(
            decision.alternatives().next().unwrap().1,
            RoutingAlternative::LowerPreference
        );
    }

    // One known to be spent until a reset still to come is the last resort,
    // whichever the person put first.
    let spent = UsageSnapshot {
        observed_at: NOW - schedule::DISPLAY_STALE_AFTER - 1,
        ..reading([window(WindowKind::Session, 1.0, Some(HOUR))])
    };
    let accounts = [
        account(&claude, Provider::Claude, Some(&spent)),
        account(&muse, Provider::Muse, None),
    ];
    let decision = route(&variants, &accounts, None, NOW);
    assert_eq!(decision.chosen().unwrap().account, muse);

    let almost_stale = UsageSnapshot {
        observed_at: NOW - schedule::DISPLAY_STALE_AFTER,
        ..reading([window(WindowKind::Session, 0.15, Some(HOUR))])
    };
    let accounts = [
        account(&muse, Provider::Muse, None),
        account(&claude, Provider::Claude, Some(&almost_stale)),
    ];
    let decision = route(&variants, &accounts, None, NOW);
    assert_eq!(capacity(&decision).remaining_basis_points, 8500);
}

#[test]
fn an_account_on_a_key_comes_after_every_plan_that_takes_the_work() {
    let system = Account::system(Provider::Claude).id();
    let plan = Account::managed(Provider::Claude, uuid::Uuid::from_u128(1), "/plan".into()).id();
    let variants = [variant(Provider::Claude)];
    let mut key = reading([]);
    key.charge_to_setting("ANTHROPIC_API_KEY");
    let draining = reading([window(WindowKind::Weekly, 0.97, Some(6 * DAY))]);
    let old = UsageSnapshot {
        observed_at: NOW - schedule::DISPLAY_STALE_AFTER - 1,
        ..reading([window(WindowKind::Weekly, 1.0, Some(DAY))])
    };
    for usage in [Some(&draining), Some(&old), None] {
        let accounts = [
            account(&system, Provider::Claude, Some(&key)),
            account(&plan, Provider::Claude, usage),
        ];
        for autonomous in [false, true] {
            let decision = route_command(&variants, &accounts, None, Proposal { autonomous }, NOW);
            assert_eq!(decision.chosen().unwrap().account, plan, "{usage:?}");
            // Named for the work, it takes it.
            let pinned = std::slice::from_ref(&system);
            let decision = route_command(
                &variants,
                &accounts,
                Some(pinned),
                Proposal { autonomous },
                NOW,
            );
            assert_eq!(decision.chosen().unwrap().account, system);
        }
    }
    let alone = [account(&system, Provider::Claude, Some(&key))];
    let decision = route(&variants, &alone, None, NOW);
    assert_eq!(decision.chosen().unwrap().account, system);

    // A plan's own token is a plan, as one not read is.
    let mut token = reading([]);
    token.charge_to_setting("CLAUDE_CODE_OAUTH_TOKEN");
    let mut profile = reading([]);
    profile.charge_to_setting("ANTHROPIC_PROFILE");
    for billed in [&key, &profile] {
        let accounts = [
            account(&system, Provider::Claude, Some(billed)),
            account(&plan, Provider::Claude, Some(&token)),
        ];
        let decision = route(&variants, &accounts, None, NOW);
        assert_eq!(decision.chosen().unwrap().account, plan);
    }
}

/// Codex says itself that its sign-in is a key.
#[test]
fn a_codex_account_off_its_plan_comes_after_every_plan() {
    let mut key = UsageSnapshot::state(UsageStatus::Unavailable, "", NOW);
    key.off_plan = true;
    assert_comes_after_a_plan(Provider::Codex, &key);
}

/// Where an account's settings send its requests elsewhere, what its login has
/// left doesn't tell who pays.
#[test]
fn an_account_that_goes_elsewhere_comes_after_every_plan() {
    for (provider, setting) in [
        (Provider::Claude, "ANTHROPIC_BASE_URL"),
        (Provider::Claude, "ANTHROPIC_CUSTOM_HEADERS"),
        (Provider::Claude, "customHeadersHelper"),
        (Provider::Claude, "forceLoginGatewayUrl"),
        (Provider::Codex, "openai_base_url"),
        (Provider::Codex, "model_provider"),
    ] {
        let mut elsewhere = reading([window(WindowKind::Weekly, 0.1, Some(6 * DAY))]);
        elsewhere.key_setting = Some(setting.into());
        assert!(
            elsewhere.payer_unknown() && !elsewhere.plan_unused(),
            "{setting}"
        );
        assert_comes_after_a_plan(provider, &elsewhere);
    }
}

/// An account read as `last` gets work after a plan that is nearly spent, and
/// gets it where it is named for the work or the only one.
fn assert_comes_after_a_plan(provider: Provider, last: &UsageSnapshot) {
    let system = Account::system(provider).id();
    let plan = Account::managed(provider, uuid::Uuid::from_u128(1), "/plan".into()).id();
    let draining = reading([window(WindowKind::Weekly, 0.97, Some(6 * DAY))]);
    let variants = [variant(provider)];
    let accounts = [
        account(&system, provider, Some(last)),
        account(&plan, provider, Some(&draining)),
    ];
    let setting = &last.key_setting;
    let decision = route(&variants, &accounts, None, NOW);
    assert_eq!(decision.chosen().unwrap().account, plan, "{setting:?}");
    for (accounts, pinned) in [
        (&accounts[..], Some(std::slice::from_ref(&system))),
        (&accounts[..1], None),
    ] {
        let decision = route(&variants, accounts, pinned, NOW);
        assert_eq!(decision.chosen().unwrap().account, system, "{setting:?}");
    }
}

#[test]
fn checks_antigravity_model_effort_and_only_its_pool() {
    fn bucket(id: &str, kind: WindowKind, used: f32, time_left: Option<u64>) -> UsageWindow {
        UsageWindow {
            key: format!("agy:{id}"),
            kind: WindowKind::Scoped,
            ..window(kind, used, time_left)
        }
    }
    let id = Account::system(Provider::Antigravity).id();
    let models = BTreeMap::from([
        ("gemini-flash".into(), vec!["low".into()]),
        ("claude-sonnet".into(), vec!["high".into()]),
        ("gpt-oss-120b".into(), vec!["medium".into(), "high".into()]),
        ("gpt-oss-120b-medium".into(), Vec::new()),
    ]);
    let base = reading([
        bucket("gemini:gemini-5h", WindowKind::Session, 1.0, Some(HOUR)),
        bucket("third:3p-weekly", WindowKind::Weekly, 0.38, Some(DAY)),
        bucket("third:3p-5h", WindowKind::Session, 0.30, Some(HOUR)),
    ]);
    let mut monthly = base.clone();
    monthly
        .windows
        .push(bucket("third:monthly", WindowKind::Other, 1.0, Some(WEEK)));
    let mut extra_session = base.clone();
    extra_session.windows.push(bucket(
        "third:another-5h",
        WindowKind::Session,
        1.0,
        Some(HOUR),
    ));
    let mut ambiguous = base.clone();
    ambiguous
        .windows
        .push(bucket("other:3p-weekly", WindowKind::Weekly, 0.0, None));
    for (model, effort, catalog, snapshot, runs, expected) in [
        (
            "claude-sonnet",
            Some("high"),
            Some(&models),
            &base,
            0,
            Ok(()),
        ),
        ("claude-sonnet-high", None, Some(&models), &base, 0, Ok(())),
        ("gpt-oss-120b-medium", None, Some(&models), &base, 0, Ok(())),
        (
            "gpt-oss-120b-medium",
            Some("high"),
            Some(&models),
            &base,
            0,
            Err("model"),
        ),
        (
            "claude-sonnet",
            Some("low"),
            Some(&models),
            &base,
            0,
            Err("model"),
        ),
        (
            "claude-missing",
            None,
            Some(&models),
            &base,
            0,
            Err("model"),
        ),
        (
            "gemini-flash",
            Some("low"),
            Some(&models),
            &base,
            0,
            Err("quota"),
        ),
        (
            "claude-sonnet",
            None,
            Some(&models),
            &base,
            13,
            Err("risky"),
        ),
        (
            "claude-sonnet",
            None,
            Some(&models),
            &monthly,
            0,
            Err("quota"),
        ),
        (
            "claude-sonnet",
            None,
            Some(&models),
            &extra_session,
            1,
            Err("quota"),
        ),
        (
            "claude-sonnet",
            None,
            Some(&models),
            &ambiguous,
            0,
            Err("evidence"),
        ),
        ("claude-sonnet", None, None, &base, 0, Err("evidence")),
    ] {
        let variants = [CommandVariant {
            model: Some(model),
            effort,
            ..variant(Provider::Antigravity)
        }];
        let sessions = busy(runs);
        let accounts = [CommandAccount {
            antigravity_models: catalog,
            sessions: &sessions,
            ..account(&id, Provider::Antigravity, Some(snapshot))
        }];
        let decision = route(&variants, &accounts, None, NOW);
        if expected == Err("risky") {
            assert!(!capacity(&decision).safe());
        } else if expected.is_ok() {
            assert!(capacity(&decision).safe());
            assert_eq!(capacity(&decision).remaining_basis_points, 6200);
            assert_eq!(capacity(&decision).window, ScoredWindow::Weekly);
            let choice = decision.chosen().unwrap();
            assert_eq!(choice.model.as_deref(), Some(model));
            assert_eq!(choice.effort.as_deref(), effort);
        } else {
            assert!(decision.chosen().is_none());
            let reason = decision.alternatives().next().unwrap().1;
            let refusal = match reason {
                RoutingAlternative::Refused(RoutingRefusal::ModelNotOffered) => "model",
                RoutingAlternative::Refused(RoutingRefusal::LowAllowance { .. }) => "quota",
                RoutingAlternative::Refused(RoutingRefusal::UsageUnconfirmed {
                    gap: UsageGap::Incomplete,
                }) => "evidence",
                _ => panic!("Unexpected refusal for {model}: {reason:?}"),
            };
            assert_eq!(Err(refusal), expected);
        }
    }

    let variants = [CommandVariant {
        model: Some("claude-sonnet"),
        ..variant(Provider::Antigravity)
    }];
    let stale = UsageSnapshot {
        observed_at: NOW - schedule::DISPLAY_STALE_AFTER - 1,
        ..base
    };
    for (usage, gap) in [(None, UsageGap::Missing), (Some(&stale), UsageGap::Stale)] {
        let accounts = [CommandAccount {
            antigravity_models: Some(&models),
            ..account(&id, Provider::Antigravity, usage)
        }];
        let decision = route(&variants, &accounts, None, NOW);
        assert!(decision.chosen().is_none());
        assert_eq!(
            decision.alternatives().next().unwrap().1,
            RoutingAlternative::Refused(&RoutingRefusal::UsageUnconfirmed { gap }),
        );
    }
}

#[test]
fn honors_pins_and_breaks_ties_by_variant_then_registry_order() {
    let claude = Account::system(Provider::Claude).id();
    let earlier: AccountId = "codex/ffffffff-ffff-ffff-ffff-ffffffffffff"
        .parse()
        .unwrap();
    let later = Account::system(Provider::Codex).id();
    let muse = Account::system(Provider::Muse).id();
    let usage = reading([window(WindowKind::Weekly, 0.50, Some(DAY))]);
    let variants = [
        variant(Provider::Codex),
        variant(Provider::Claude),
        variant(Provider::Codex),
        variant(Provider::Muse),
    ];
    let accounts = [
        account(&claude, Provider::Claude, Some(&usage)),
        account(&earlier, Provider::Codex, Some(&usage)),
        account(&later, Provider::Codex, Some(&usage)),
        account(&muse, Provider::Muse, None),
    ];
    for (pinned, chosen) in [
        (None, Some(&earlier)),
        (
            Some(vec![muse.clone(), claude.clone(), later.clone()]),
            Some(&later),
        ),
        (Some(vec![claude.clone()]), Some(&claude)),
        (Some(vec![muse.clone()]), Some(&muse)),
        (Some(Vec::new()), None),
    ] {
        let decision = route(&variants, &accounts, pinned.as_deref(), NOW);
        assert_eq!(decision.chosen().map(|choice| &choice.account), chosen);
        if chosen == Some(&later) {
            assert_eq!(decision.chosen().unwrap().variant_index, 0);
            for (candidate, reason) in decision.alternatives() {
                assert_eq!(
                    reason,
                    match &candidate.account {
                        id if id == &earlier =>
                            RoutingAlternative::Refused(&RoutingRefusal::OutsidePinnedSet),
                        id if id == &muse => RoutingAlternative::Unmeasured(UsageGap::Missing),
                        _ => RoutingAlternative::LowerPreference,
                    }
                );
            }
        }
    }
}

#[test]
fn suggests_the_earliest_reset_that_clears_every_low_window_on_one_account() {
    let claude = Account::system(Provider::Claude).id();
    let codex = Account::system(Provider::Codex).id();
    let muse = Account::system(Provider::Muse).id();
    let omp = Account::system(Provider::Omp).id();
    let variants = [
        variant(Provider::Claude),
        variant(Provider::Codex),
        variant(Provider::Muse),
        variant(Provider::Omp),
    ];
    for (other_reset, peer_reset, winner, override_reset) in [
        (Some(2 * DAY), Some(DAY), &claude, Some(DAY)),
        (Some(2 * HOUR), Some(DAY), &codex, Some(2 * HOUR)),
        (
            Some(HOUR / 2),
            Some(3 * HOUR / 4),
            &claude,
            Some(3 * HOUR / 4),
        ),
        (None, Some(DAY), &claude, Some(DAY)),
        (None, None, &claude, None),
    ] {
        let peer = reading([window(WindowKind::Weekly, 1.0, peer_reset)]);
        let two_lows = reading([
            window(WindowKind::Other, 1.0, other_reset),
            window(WindowKind::Weekly, 1.0, Some(HOUR)),
            window(WindowKind::Session, 0.99, Some(0)),
        ]);
        let accounts = [
            account(&claude, Provider::Claude, Some(&peer)),
            account(&codex, Provider::Codex, Some(&two_lows)),
            CommandAccount {
                enabled: false,
                ..account(&muse, Provider::Muse, None)
            },
            CommandAccount {
                signed_in: false,
                ..account(&omp, Provider::Omp, None)
            },
        ];
        let decision = route(&variants, &accounts, None, NOW);
        assert!(decision.chosen().is_none());
        let absolute = |seconds: u64| NOW + seconds * 1_000;
        let (suggestion, reset) = decision.quota_override().unwrap();
        assert_eq!(&suggestion.account, winner);
        assert_eq!(reset, override_reset.map(absolute));
        let mut alternatives = decision.alternatives().skip(1);
        assert_eq!(
            alternatives.next().unwrap().1,
            RoutingAlternative::Refused(&RoutingRefusal::LowAllowance {
                window: ScoredWindow::Other,
                label: "Monthly".into(),
                remaining_basis_points: 0,
                reset_ms: other_reset.map(|reset| absolute(reset.max(HOUR))),
            })
        );
        assert_eq!(
            alternatives.next().unwrap().1,
            RoutingAlternative::Refused(&RoutingRefusal::Disabled)
        );
        assert_eq!(
            alternatives.next().unwrap().1,
            RoutingAlternative::Refused(&RoutingRefusal::LoginNeeded)
        );
    }
}

#[test]
fn an_unconfigured_system_login_is_never_a_fallback() {
    let claude = Account::system(Provider::Claude).id();
    let omp = Account::system(Provider::Omp).id();
    let unavailable =
        UsageSnapshot::state(UsageStatus::Unavailable, "Claude has not been set up", NOW);
    let variants = [variant(Provider::Claude), variant(Provider::Omp)];
    let accounts = [
        CommandAccount {
            signed_in: false,
            ..account(&claude, Provider::Claude, Some(&unavailable))
        },
        account(&omp, Provider::Omp, None),
    ];
    let decision = route(&variants, &accounts, None, NOW);
    assert_eq!(decision.chosen().unwrap().account, omp);
    assert_eq!(
        decision.alternatives().next().unwrap().1,
        RoutingAlternative::Refused(&RoutingRefusal::LoginNeeded)
    );
}

#[test]
fn a_scoped_or_earlier_reset_does_not_clear_a_codex_account_denial() {
    let id = Account::system(Provider::Codex).id();
    let variants = [CommandVariant {
        model: Some("spark"),
        ..variant(Provider::Codex)
    }];
    let mut scoped = window(WindowKind::Scoped, 1.0, Some(0));
    scoped.key = "spark:primary".into();
    let mut earlier = window(WindowKind::Session, 1.0, Some(0));
    earlier.resets_at = Some((NOW / 1_000 - 1) as i64);
    for (observed_at, spent) in [
        (NOW, window(WindowKind::Session, 1.0, Some(0))),
        (NOW, earlier),
        (NOW - 1, scoped),
    ] {
        let snapshot = UsageSnapshot {
            observed_at,
            status: UsageStatus::Limited,
            ordinary_usage_allowed: Some(false),
            ..reading([spent, window(WindowKind::Weekly, 0.20, Some(DAY))])
        };
        let accounts = [account(&id, Provider::Codex, Some(&snapshot))];
        let decision = route(&variants, &accounts, None, NOW);
        assert!(decision.chosen().is_none());
        assert_eq!(
            decision.quota_override().unwrap().0.outcome,
            Err(RoutingRefusal::Limited { reset_ms: None })
        );
    }
}

#[test]
fn captured_command_routing_preserves_the_score_and_only_records_refusals() {
    use crate::commands::{RefusalReason, RoutingDecision, RoutingReason};

    let chosen = Account::system(Provider::Claude).id();
    let low = "claude/10000000-0000-0000-0000-000000000001"
        .parse()
        .unwrap();
    let disabled = Account::system(Provider::Codex).id();
    let unchecked = Account::system(Provider::Antigravity).id();
    let outside = Account::system(Provider::Muse).id();
    let fallback = Account::system(Provider::Omp).id();
    let variants = [
        variant(Provider::Muse),
        CommandVariant {
            model: Some("claude-sonnet-4-6"),
            effort: Some("high"),
            ..variant(Provider::Claude)
        },
        variant(Provider::Codex),
        CommandVariant {
            model: Some("gemini-2.5-pro"),
            ..variant(Provider::Antigravity)
        },
        variant(Provider::Omp),
    ];
    let weekly = reading([window(WindowKind::Weekly, 0.23, Some(DAY))]);
    let session = reading([window(WindowKind::Session, 1.0, Some(HOUR))]);
    let two = busy(2);
    let one = busy(1);
    let accounts = [
        CommandAccount {
            sessions: &two,
            ..account(&chosen, Provider::Claude, Some(&weekly))
        },
        CommandAccount {
            sessions: &one,
            ..account(&low, Provider::Claude, Some(&session))
        },
        CommandAccount {
            enabled: false,
            ..account(&disabled, Provider::Codex, None)
        },
        account(&unchecked, Provider::Antigravity, None),
        account(&outside, Provider::Muse, None),
        account(&fallback, Provider::Omp, None),
    ];
    let pinned = [
        chosen.clone(),
        low.clone(),
        disabled.clone(),
        unchecked.clone(),
        fallback.clone(),
    ];
    let evaluation = route(&variants, &accounts, Some(&pinned), NOW);
    let decision = RoutingDecision::from_evaluation(&evaluation).unwrap();
    assert_eq!(decision.account, chosen);
    assert_eq!(decision.variant_index, 1);
    assert_eq!(decision.model.as_deref(), Some("claude-sonnet-4-6"));
    assert_eq!(decision.effort.as_deref(), Some("high"));
    assert_eq!(decision.window, Some(ScoredWindow::Weekly));
    let RoutingReason::Capacity {
        remaining_basis_points: 7_700,
        committed_basis_points,
        safe: true,
        reset_ms,
        ..
    } = decision.reason
    else {
        panic!("Expected a capacity choice: {:?}", decision.reason);
    };
    assert!(committed_basis_points > 0);
    assert_eq!(reset_ms, Some(NOW + DAY * 1_000));
    assert_eq!(
        decision
            .refused
            .iter()
            .map(|candidate| &candidate.reason)
            .collect::<Vec<_>>(),
        [
            &RefusalReason::OutsidePinnedSet,
            &RefusalReason::LowAllowance {
                window: ScoredWindow::Session,
                remaining_basis_points: 0,
                reset_ms: Some(NOW + HOUR * 1_000),
            },
            &RefusalReason::Disabled,
            &RefusalReason::UsageUnconfirmed {
                gap: UsageGap::Missing
            },
        ]
    );
    assert_eq!(decision.refused[1].account.as_ref(), Some(&low));
    let bytes = postcard::to_stdvec(&decision).unwrap();
    assert_eq!(
        postcard::from_bytes::<RoutingDecision>(&bytes).unwrap(),
        decision
    );
}

#[test]
fn captured_command_routing_distinguishes_missing_stale_and_incomplete_usage() {
    use crate::commands::{RoutingDecision, RoutingReason};

    let id = Account::system(Provider::Claude).id();
    let mut stale = reading([window(WindowKind::Weekly, 0.2, Some(DAY))]);
    stale.observed_at = 0;
    let incomplete = reading([window(WindowKind::Other, 0.2, Some(DAY))]);
    for (usage, gap) in [
        (None, UsageGap::Missing),
        (Some(&stale), UsageGap::Stale),
        (Some(&incomplete), UsageGap::Incomplete),
    ] {
        let evaluation = route(
            &[variant(Provider::Claude)],
            &[account(&id, Provider::Claude, usage)],
            None,
            NOW,
        );
        let decision = RoutingDecision::from_evaluation(&evaluation).unwrap();
        assert_eq!(decision.window, None);
        assert_eq!(decision.reason, RoutingReason::MissingUsage { gap });
        let bytes = postcard::to_stdvec(&decision).unwrap();
        assert_eq!(
            postcard::from_bytes::<RoutingDecision>(&bytes).unwrap(),
            decision
        );
    }
    let no_route = route(&[variant(Provider::Claude)], &[], None, NOW);
    assert!(RoutingDecision::from_evaluation(&no_route).is_none());
}

#[test]
fn an_account_learned_to_spend_slowly_carries_more_work() {
    let light: AccountId = "codex/eeeeeeee-eeee-eeee-eeee-eeeeeeeeeeee"
        .parse()
        .unwrap();
    let assumed: AccountId = "codex/ffffffff-ffff-ffff-ffff-ffffffffffff"
        .parse()
        .unwrap();
    let usage = reading([
        window(WindowKind::Session, 0.25, Some(4 * HOUR)),
        window(WindowKind::Weekly, 0.25, Some(3 * DAY)),
    ]);
    // Forty hours of work spent `factor` of what the priors assume.
    let learned = |prior_per_hour: f64, factor: f64| capacity::learning::Evidence {
        work_hours: 40.0,
        busy_hours: 40.0,
        busy_used: 40.0 * prior_per_hour * factor,
        idle_hours: 0.0,
        idle_used: 0.0,
        stretches: 400,
    };
    let evidence = |factor| {
        capacity::learning::AccountEvidence::from([
            (
                "5-hour".to_owned(),
                learned(capacity::Rate::prior(5 * HOUR * 1_000).per_hour, factor),
            ),
            (
                "Weekly".to_owned(),
                learned(capacity::Rate::prior(WEEK * 1_000).per_hour, factor),
            ),
        ])
    };
    let (slow, fast) = (evidence(0.2), evidence(2.0));
    let agents = busy(3);
    let accounts = [
        CommandAccount {
            sessions: &agents,
            ..account(&assumed, Provider::Codex, Some(&usage))
        },
        CommandAccount {
            sessions: &agents,
            evidence: Some(&slow),
            ..account(&light, Provider::Codex, Some(&usage))
        },
    ];
    let decision = route(&[variant(Provider::Codex)], &accounts, None, NOW);
    assert_eq!(decision.chosen().unwrap().account, light);
    let chosen = capacity(&decision);
    let (_, reason) = decision.alternatives().next().unwrap();
    let Some(other) = decision.candidates.iter().find(|c| c.account == assumed) else {
        panic!("{decision:?}");
    };
    let Ok(RoutingBasis::Capacity(other)) = &other.outcome else {
        panic!("{reason:?}");
    };
    assert!(
        chosen.committed_basis_points * 3 < other.committed_basis_points,
        "{chosen:?} against {other:?}"
    );
    assert!(chosen.risk_basis_points < other.risk_basis_points);

    // One learned to spend faster than assumed carries less.
    let accounts = [
        CommandAccount {
            sessions: &agents,
            evidence: Some(&fast),
            ..account(&light, Provider::Codex, Some(&usage))
        },
        CommandAccount {
            sessions: &agents,
            ..account(&assumed, Provider::Codex, Some(&usage))
        },
    ];
    let decision = route(&[variant(Provider::Codex)], &accounts, None, NOW);
    assert_eq!(decision.chosen().unwrap().account, assumed);
    let Ok(RoutingBasis::Capacity(fast)) = &decision.candidates[0].outcome else {
        panic!("{decision:?}");
    };
    assert!(fast.committed_basis_points > other.committed_basis_points);
}

#[test]
fn only_windows_every_conversation_draws_on_take_learned_rates() {
    let session = window(WindowKind::Session, 0.2, Some(4 * HOUR));
    assert!(whole_account(Provider::Claude, None, &session));
    assert!(!whole_account(Provider::Claude, Some("gemini"), &session));
    // An unfamiliar Claude limit read as a session window still names the
    // models it limits.
    let named = UsageWindow {
        key: "five_hour_opus:claude-opus".into(),
        ..session.clone()
    };
    assert!(!whole_account(Provider::Claude, None, &named));
    let scoped = UsageWindow {
        kind: WindowKind::Scoped,
        ..session
    };
    assert!(!whole_account(Provider::Codex, None, &scoped));
}

#[test]
fn a_capacity_score_forecasts_every_window_that_binds_the_account() {
    let claude = Account::system(Provider::Claude).id();
    let usage = reading([
        window(WindowKind::Session, 0.4, Some(3 * HOUR)),
        window(WindowKind::Weekly, 0.2, Some(4 * DAY)),
    ]);
    let sessions = busy(2);
    let accounts = [CommandAccount {
        sessions: &sessions,
        ..account(&claude, Provider::Claude, Some(&usage))
    }];
    let decision = route(&[variant(Provider::Claude)], &accounts, None, NOW);
    let forecasts = &capacity(&decision).forecasts;
    assert_eq!(
        forecasts
            .iter()
            .map(|forecast| (forecast.key.as_str(), forecast.window))
            .collect::<Vec<_>>(),
        [
            ("5-hour", ScoredWindow::Session),
            ("Weekly", ScoredWindow::Weekly)
        ]
    );
    let session = &forecasts[0];
    assert_eq!(session.remaining_ppm, 600_000);
    assert_eq!(session.observed_at, NOW);
    assert_eq!(session.reset_ms, Some(NOW + 3 * HOUR * 1_000));
    // The two conversations already working spend something; the proposed
    // one adds to it.
    assert!(session.committed.mean_ppm > 0, "{session:?}");
    assert!(
        session.with_proposed.mean_ppm > session.committed.mean_ppm,
        "{session:?}"
    );
    assert!(session.with_proposed.sd_ppm >= session.committed.sd_ppm);
    assert_eq!(session.span_ms, 5 * HOUR * 1_000);
}

/// Three accounts of Codex.
fn codex_accounts() -> [AccountId; 3] {
    ["a", "b", "c"].map(|digit| {
        format!(
            "codex/{0}-{1}-{1}-{1}-{2}",
            digit.repeat(8),
            digit.repeat(4),
            digit.repeat(12)
        )
        .parse()
        .unwrap()
    })
}

/// Ten agents started one after another, each before any other has spent
/// anything, over accounts that lose what they have left at different times.
#[test]
fn ten_agents_use_first_what_is_lost_first_and_do_not_pile_up() {
    let ids = codex_accounts();
    // Its week ends within a day and its session within the hour; three
    // days; and just begun.
    let usage = [
        reading([
            window(WindowKind::Session, 0.3, Some(45 * 60)),
            window(WindowKind::Weekly, 0.4, Some(20 * HOUR)),
        ]),
        reading([
            window(WindowKind::Session, 0.1, Some(3 * HOUR)),
            window(WindowKind::Weekly, 0.2, Some(3 * DAY)),
        ]),
        reading([
            window(WindowKind::Session, 0.0, Some(5 * HOUR)),
            window(WindowKind::Weekly, 0.05, Some(150 * HOUR)),
        ]),
    ];
    // Plans on which an agent spends a fifth of what is assumed at first.
    let learned = |span: u64| capacity::learning::Evidence {
        work_hours: 40.0,
        busy_hours: 40.0,
        busy_used: 8.0 * capacity::Rate::prior(span * 1_000).per_hour,
        idle_hours: 0.0,
        idle_used: 0.0,
        stretches: 400,
    };
    let evidence = capacity::learning::AccountEvidence::from([
        ("5-hour".to_owned(), learned(5 * HOUR)),
        ("Weekly".to_owned(), learned(WEEK)),
    ]);
    let mut sessions: [Vec<capacity::Session>; 3] = Default::default();
    let mut order = Vec::new();
    for _ in 0..10 {
        // Listed last to first, so nothing is owed to their order.
        let accounts: Vec<_> = (0..3)
            .rev()
            .map(|index| CommandAccount {
                sessions: &sessions[index],
                evidence: Some(&evidence),
                ..account(&ids[index], Provider::Codex, Some(&usage[index]))
            })
            .collect();
        let decision = route(&[variant(Provider::Codex)], &accounts, None, NOW);
        let score = capacity(&decision);
        assert!(score.safe(), "{order:?}: {score:?}");
        if score.runs_out {
            for (other, _) in decision.alternatives() {
                let Ok(RoutingBasis::Capacity(other)) = &other.outcome else {
                    panic!("{other:?}");
                };
                assert!(
                    !other.safe() || other.runs_out,
                    "{order:?}: piled up while another had room"
                );
            }
        }
        let chosen = &decision.chosen().unwrap().account;
        let index = ids.iter().position(|id| id == chosen).unwrap();
        sessions[index].push(capacity::Session::proposed(NOW, true));
        order.push(index);
    }
    let first = |index| order.iter().position(|chosen| *chosen == index);
    assert!(order.starts_with(&[0, 0, 0]), "{order:?}");
    assert!(first(1) > first(0), "{order:?}");
    assert!(first(2) > first(1), "{order:?}");
}

#[test]
fn an_agent_goes_elsewhere_once_the_work_on_an_account_uses_it_up() {
    let [soon, later, _] = codex_accounts();
    // At the assumed pace one agent lasts for 32 hours on what is left.
    let tomorrow = reading([window(WindowKind::Weekly, 0.2, Some(DAY))]);
    let friday = reading([window(WindowKind::Weekly, 0.2, Some(5 * DAY))]);
    let agent = |subagents| {
        [capacity::Session {
            subagents,
            autonomous: true,
            ..busy(1)[0]
        }]
    };
    let choose = |sessions: &[capacity::Session], autonomous| {
        let accounts = [
            CommandAccount {
                sessions,
                ..account(&soon, Provider::Codex, Some(&tomorrow))
            },
            account(&later, Provider::Codex, Some(&friday)),
        ];
        let variants = [variant(Provider::Codex)];
        let decision = route_command(&variants, &accounts, None, Proposal { autonomous }, NOW);
        let (_, reason) = decision.alternatives().next().unwrap();
        (
            decision.chosen().unwrap().account.clone(),
            reason == RoutingAlternative::InUse,
        )
    };
    assert_eq!(choose(&agent(0), true), (soon.clone(), false));
    // Its helper spends too, and together they would run out.
    assert_eq!(choose(&agent(1), true), (later.clone(), true));
    // A chat someone starts goes where it always did.
    assert_eq!(choose(&agent(1), false), (soon, false));
}

#[test]
fn an_old_reading_is_used_once_no_current_one_has_room_and_a_missing_one_last() {
    let [unknown, measured, another] = codex_accounts();
    let old = UsageSnapshot {
        observed_at: NOW - 9 * HOUR * 1_000,
        ..reading([window(WindowKind::Weekly, 0.05, Some(DAY))])
    };
    // The work there uses it up in seven hours, but likely ends before.
    let in_use = reading([window(WindowKind::Weekly, 0.5, Some(DAY))]);
    // Likely to run out before its reset, though not for a while.
    let crowded = reading([window(WindowKind::Session, 0.4, Some(4 * HOUR))]);
    let spent = reading([window(WindowKind::Session, 0.99, Some(4 * HOUR))]);
    let sessions = busy(3);
    let choose = |usage, other, autonomous| {
        let accounts = [
            account(&unknown, Provider::Codex, usage),
            CommandAccount {
                sessions: &sessions,
                ..account(&measured, Provider::Codex, Some(other))
            },
        ];
        let variants = [variant(Provider::Codex)];
        let decision = route_command(&variants, &accounts, None, Proposal { autonomous }, NOW);
        decision.chosen().unwrap().account.clone()
    };
    for usage in [None, Some(&old)] {
        assert_eq!(choose(usage, &in_use, true), measured);
        assert_eq!(choose(usage, &spent, true), unknown, "it has no room");
        assert_eq!(
            choose(usage, &crowded, false),
            unknown,
            "a chat's rule stands"
        );
    }
    assert_eq!(choose(None, &crowded, true), measured);
    assert_eq!(choose(Some(&old), &crowded, true), unknown);
    // It was spent when it was read, and that has yet to reset.
    let mut out = old.clone();
    out.windows[0].used = 1.0;
    out.status = UsageStatus::Limited;
    assert_eq!(choose(Some(&out), &crowded, true), measured);
    assert_eq!(choose(Some(&out), &spent, true), measured, "that has some");

    // Work already there counts against one never read.
    for (there, chosen) in [(3, &unknown), (4, &measured)] {
        let there = busy(there);
        let accounts = [
            CommandAccount {
                sessions: &there,
                ..account(&unknown, Provider::Codex, None)
            },
            CommandAccount {
                sessions: &sessions,
                ..account(&measured, Provider::Codex, Some(&spent))
            },
        ];
        let decision = route(&[variant(Provider::Codex)], &accounts, None, NOW);
        assert_eq!(&decision.chosen().unwrap().account, chosen);
    }

    // Among several, the one with the least at work.
    let accounts = [
        CommandAccount {
            sessions: &sessions,
            ..account(&unknown, Provider::Codex, Some(&old))
        },
        CommandAccount {
            sessions: &sessions[..1],
            ..account(&another, Provider::Codex, Some(&old))
        },
    ];
    let decision = route(&[variant(Provider::Codex)], &accounts, None, NOW);
    assert_eq!(decision.chosen().unwrap().account, another);
}
