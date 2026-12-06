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
        runs_since_reading: 0,
    }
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

fn pace(decision: &RoutingEvaluation) -> &RoutingScore {
    let Ok(RoutingBasis::Pace(score)) = &decision.chosen().unwrap().outcome else {
        panic!("Expected a measured choice: {decision:?}");
    };
    score
}

fn basis_points(value: f64) -> u16 {
    (value * f64::from(FULL_ALLOWANCE)).round() as u16
}

#[test]
fn ranks_weekly_and_session_pace_across_providers() {
    let variants = [
        variant(Provider::Claude),
        variant(Provider::Codex),
        variant(Provider::Omp),
    ];
    let claude = Account::system(Provider::Claude).id();
    let codex = Account::system(Provider::Codex).id();
    let omp = Account::system(Provider::Omp).id();

    for (windows, chosen, score_window, remaining, time_fraction) in [
        // Claude has more headroom, but Codex is closer to its reset.
        (
            vec![window(WindowKind::Weekly, 0.38, Some(DAY))],
            &codex,
            ScoredWindow::Weekly,
            0.62,
            1.0 / 7.0,
        ),
        // No weekly window. The short period is comparable to Claude's week.
        (
            vec![window(WindowKind::Session, 0.50, Some(HOUR))],
            &codex,
            ScoredWindow::Session,
            0.50,
            0.20,
        ),
        // A low-scoring eligible account still beats an unmeasured login.
        (
            vec![window(WindowKind::Weekly, 0.20, None)],
            &codex,
            ScoredWindow::Weekly,
            0.80,
            1.0,
        ),
        // Weekly pace takes precedence over a more favorable session pace.
        (
            vec![
                window(WindowKind::Session, 0.0, Some(HOUR)),
                window(WindowKind::Weekly, 0.80, Some(6 * DAY)),
            ],
            &claude,
            ScoredWindow::Weekly,
            0.85,
            5.0 / 7.0,
        ),
    ] {
        let codex_usage = reading(windows);
        let claude_usage = reading([window(WindowKind::Weekly, 0.15, Some(5 * DAY))]);
        let accounts = [
            CommandAccount {
                label: Some("work"),
                ..account(&codex, Provider::Codex, Some(&codex_usage))
            },
            account(&omp, Provider::Omp, None),
            account(&claude, Provider::Claude, Some(&claude_usage)),
        ];
        let selected = if codex_usage.windows[0].resets_at.is_none() {
            // The account with unknown timing can route when it's the best
            // measured candidate, even if its surplus is negative.
            route_command(&variants[1..], &accounts, None, NOW)
        } else {
            route_command(&variants, &accounts, None, NOW)
        };
        assert_eq!(&selected.chosen().unwrap().account, chosen);
        let score = pace(&selected);
        assert_eq!(score.window, score_window);
        assert_eq!(score.remaining_basis_points, basis_points(remaining));
        assert_eq!(
            score.window_remaining_basis_points,
            basis_points(time_fraction)
        );
        assert_eq!(
            score.surplus_basis_points(),
            i32::from(basis_points(remaining)) - i32::from(basis_points(time_fraction))
        );
        if codex_usage.windows[0].resets_at.is_none() {
            assert_eq!(score.reset_ms, None);
        }
        if chosen == &codex && score.reset_ms == Some(NOW + DAY * 1_000) {
            assert_eq!(
                selected.to_string(),
                "Routed to Codex · work — 62% of the weekly allowance left, resets in 1d"
            );
            assert!(
                selected
                    .alternatives()
                    .any(|(candidate, reason)| candidate.account == claude
                        && reason == RoutingAlternative::LessSurplus)
            );
        }
    }
}

#[test]
fn weekly_debit_flips_the_choice_and_preserves_the_reported_allowance() {
    let work = Account::system(Provider::Codex).id();
    let peer: AccountId = "codex/ffffffff-ffff-ffff-ffff-ffffffffffff"
        .parse()
        .unwrap();
    let work_usage = reading([window(WindowKind::Weekly, 0.25, Some(DAY + 23 * HOUR))]);
    let peer_usage = reading([window(WindowKind::Weekly, 0.28, Some(DAY + 23 * HOUR))]);
    let variants = [variant(Provider::Codex)];
    let mut accounts = [
        account(&work, Provider::Codex, Some(&work_usage)),
        account(&peer, Provider::Codex, Some(&peer_usage)),
    ];
    let decision = route_command(&variants, &accounts, None, NOW);
    assert_eq!(decision.chosen().unwrap().account, work);
    accounts[0].runs_since_reading = 1;
    let decision = route_command(&variants, &accounts, None, NOW);
    assert_eq!(decision.chosen().unwrap().account, peer);
    let (candidate, reason) = decision.alternatives().next().unwrap();
    assert_eq!(candidate.account, work);
    assert_eq!(reason, RoutingAlternative::LessSurplus);
    let Ok(RoutingBasis::Pace(score)) = &candidate.outcome else {
        panic!("work should still be eligible");
    };
    assert_eq!(score.remaining_basis_points, 7_500);
    assert_eq!(score.in_flight_debit_basis_points, 500);
    assert_eq!(score.effective_remaining_basis_points(), 7_000);
    let estimate = route_command(&variants, &accounts[..1], None, NOW).to_string();
    assert!(estimate.contains("about 70%"));
    assert!(estimate.contains("estimate includes runs in progress"));
    assert!(estimate.ends_with("resets in 1d 23h"));
}

#[test]
fn the_lowest_surplus_within_the_preferred_period_binds_in_either_order() {
    let work = Account::system(Provider::Omp).id();
    let peer = Account::system(Provider::Claude).id();
    let variants = [variant(Provider::Omp), variant(Provider::Claude)];
    for (kind, first_span, second_span) in [
        (WindowKind::Weekly, WEEK, 30 * DAY),
        (WindowKind::Session, 5 * HOUR, 5 * HOUR),
    ] {
        let first = UsageWindow {
            span_secs: Some(first_span),
            ..window(kind, 0.40, Some(first_span / 10))
        };
        let second = UsageWindow {
            span_secs: Some(second_span),
            ..window(kind, 0.20, Some(second_span * 9 / 10))
        };
        let peer_usage = reading([window(kind, 0.50, Some(first_span / 2))]);
        for windows in [
            [first.clone(), second.clone()],
            [second.clone(), first.clone()],
        ] {
            let usage = reading(windows);
            let accounts = [
                account(&work, Provider::Omp, Some(&usage)),
                account(&peer, Provider::Claude, Some(&peer_usage)),
            ];
            let decision = route_command(&variants, &accounts, None, NOW);
            assert_eq!(decision.chosen().unwrap().account, peer);
            let (candidate, reason) = decision.alternatives().next().unwrap();
            assert_eq!(reason, RoutingAlternative::LessSurplus);
            let Ok(RoutingBasis::Pace(score)) = &candidate.outcome else {
                panic!("both windows have allowance");
            };
            assert_eq!(score.reset_ms, second.reset_ms());
            assert_eq!(score.surplus_basis_points(), -1_000);
        }
    }
}

#[test]
fn uses_the_nominal_span_for_a_known_reset_with_no_reported_span() {
    let unknown = Account::system(Provider::Codex).id();
    let timed = Account::system(Provider::Claude).id();
    let variants = [variant(Provider::Codex), variant(Provider::Claude)];
    for (kind, nominal) in [(WindowKind::Session, 5 * HOUR), (WindowKind::Weekly, WEEK)] {
        let timed_usage = reading([window(kind, 0.35, Some(nominal / 2))]);
        for (reset, winner, expected_time) in [
            (None, &timed, FULL_ALLOWANCE),
            (Some(nominal / 5), &unknown, 2_000),
        ] {
            let unknown_window = UsageWindow {
                span_secs: None,
                ..window(kind, 0.05, reset)
            };
            let reset_ms = unknown_window.reset_ms();
            let unknown_usage = reading([unknown_window]);
            let accounts = [
                account(&unknown, Provider::Codex, Some(&unknown_usage)),
                account(&timed, Provider::Claude, Some(&timed_usage)),
            ];
            let decision = route_command(&variants, &accounts, None, NOW);
            assert_eq!(&decision.chosen().unwrap().account, winner);
            let unknown_candidate = if winner == &unknown {
                decision.chosen().unwrap()
            } else {
                decision.alternatives().next().unwrap().0
            };
            let Ok(RoutingBasis::Pace(score)) = &unknown_candidate.outcome else {
                panic!("unknown timing does not erase reported allowance");
            };
            assert_eq!(score.window_remaining_basis_points, expected_time);
            assert_eq!(score.reset_ms, reset_ms);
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
            route_command(&variants, &accounts, None, NOW - 1)
                .chosen()
                .is_none()
        );

        let decision = route_command(&variants, &accounts, None, NOW);
        let score = pace(&decision);
        assert_eq!(score.window, ScoredWindow::Weekly);
        assert_eq!(score.remaining_basis_points, 8_000);
        assert_eq!(score.reset_ms, Some(NOW + DAY * 1_000));
    }

    let usage = read(Some(false), 20);
    let accounts = [account(&id, Provider::Codex, Some(&usage))];
    let decision = route_command(&variants, &accounts, None, NOW);
    assert!(decision.chosen().is_none());
    let (candidate, reset) = decision.quota_override().unwrap();
    assert_eq!(reset, None);
    assert_eq!(
        candidate.outcome,
        Err(RoutingRefusal::Limited { reset_ms: None })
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
    let result = route_command(&variants, &accounts, None, NOW);
    assert_eq!(
        result.chosen().unwrap().outcome,
        Ok(RoutingBasis::Unmeasured(UsageGap::Stale))
    );

    let refresh = codex::parse_update(&json!({"rateLimits": {"secondary": weekly}})).unwrap();
    assert!(codex::merge_update(&mut usage, refresh, NOW, NOW));
    let accounts = [account(&id, Provider::Codex, Some(&usage))];
    let result = route_command(&variants, &accounts, None, NOW);
    assert_eq!(pace(&result).remaining_basis_points, 8_000);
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
            Some(7_600),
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
        let decision = route_command(&variants, &accounts, None, NOW);
        if let Some(remaining) = expected {
            assert_eq!(
                pace(&decision).remaining_basis_points,
                remaining,
                "{model:?}"
            );
        } else {
            let (candidate, _) = decision.quota_override().unwrap();
            assert!(
                matches!(
                    candidate.outcome,
                    Err(RoutingRefusal::LowAllowance {
                        remaining_basis_points: 300,
                        ..
                    })
                ),
                "{model:?}: {:?}",
                candidate.outcome
            );
        }
    }
}

#[test]
fn checks_each_applicable_window_and_estimates_in_flight_use() {
    let id = Account::system(Provider::Claude).id();
    let variants = [variant(Provider::Claude)];
    for (kind, used, reset, runs, expected) in [
        (WindowKind::Session, 0.85, Some(HOUR), 1, Some(0.10)),
        (WindowKind::Session, 0.85, Some(HOUR), 2, None),
        (WindowKind::Session, 1.10, Some(HOUR), 0, None),
        (WindowKind::Session, 0.95, None, 0, None),
        (WindowKind::Weekly, 0.90, None, 0, Some(0.10)),
        (WindowKind::Weekly, 0.89, None, 3, None),
        (WindowKind::Weekly, 0.69, None, 3, Some(0.16)),
        (WindowKind::Other, 0.95, Some(DAY), 0, None),
        (WindowKind::Scoped, 1.05, Some(DAY), 0, Some(0.70)),
    ] {
        let mut windows = vec![window(kind, used, reset)];
        if !matches!(kind, WindowKind::Weekly | WindowKind::Session) {
            windows.push(window(WindowKind::Weekly, 0.30, Some(DAY)));
        }
        let usage = reading(windows);
        let accounts = [CommandAccount {
            runs_since_reading: runs,
            ..account(&id, Provider::Claude, Some(&usage))
        }];
        let decision = route_command(&variants, &accounts, None, NOW);
        match expected {
            Some(remaining) => {
                assert_eq!(
                    pace(&decision).effective_remaining_basis_points(),
                    basis_points(remaining)
                );
                assert!(decision.quota_override().is_none());
                if remaining == 0.10 {
                    assert!(decision.to_string().contains("10%"));
                }
            }
            None => {
                assert!(decision.chosen().is_none());
                let (choice, reset) = decision.quota_override().unwrap();
                assert_eq!(reset, usage.windows[0].reset_ms());
                assert!(matches!(
                    choice.outcome,
                    Err(RoutingRefusal::LowAllowance { .. })
                ));
            }
        }
    }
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
                ..reading([window(WindowKind::Session, 1.0, Some(HOUR))])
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
        let decision = route_command(&variants, &accounts, None, NOW);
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

    let almost_stale = UsageSnapshot {
        observed_at: NOW - schedule::DISPLAY_STALE_AFTER,
        ..reading([window(WindowKind::Session, 0.15, Some(HOUR))])
    };
    let accounts = [
        account(&muse, Provider::Muse, None),
        account(&claude, Provider::Claude, Some(&almost_stale)),
    ];
    let decision = route_command(&variants, &accounts, None, NOW);
    assert_eq!(pace(&decision).remaining_basis_points, 8500);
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
        .push(bucket("third:monthly", WindowKind::Other, 0.91, Some(WEEK)));
    let mut extra_session = base.clone();
    extra_session.windows.push(bucket(
        "third:another-5h",
        WindowKind::Session,
        0.88,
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
            Err("quota"),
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
        let accounts = [CommandAccount {
            antigravity_models: catalog,
            runs_since_reading: runs,
            ..account(&id, Provider::Antigravity, Some(snapshot))
        }];
        let decision = route_command(&variants, &accounts, None, NOW);
        if expected.is_ok() {
            assert_eq!(pace(&decision).remaining_basis_points, 6200);
            assert_eq!(pace(&decision).window, ScoredWindow::Weekly);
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
        let decision = route_command(&variants, &accounts, None, NOW);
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
        let decision = route_command(&variants, &accounts, pinned.as_deref(), NOW);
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
        let peer = reading([window(WindowKind::Weekly, 0.95, peer_reset)]);
        let two_lows = reading([
            window(WindowKind::Other, 0.98, other_reset),
            window(WindowKind::Weekly, 0.91, Some(HOUR)),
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
        let decision = route_command(&variants, &accounts, None, NOW);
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
                remaining_basis_points: 200,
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
    let decision = route_command(&variants, &accounts, None, NOW);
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
        let decision = route_command(&variants, &accounts, None, NOW);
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
    let session = reading([window(WindowKind::Session, 0.86, Some(HOUR))]);
    let accounts = [
        CommandAccount {
            runs_since_reading: 2,
            ..account(&chosen, Provider::Claude, Some(&weekly))
        },
        CommandAccount {
            runs_since_reading: 1,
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
    let evaluation = route_command(&variants, &accounts, Some(&pinned), NOW);
    let decision = RoutingDecision::from_evaluation(&evaluation).unwrap();
    assert_eq!(decision.account, chosen);
    assert_eq!(decision.variant_index, 1);
    assert_eq!(decision.model.as_deref(), Some("claude-sonnet-4-6"));
    assert_eq!(decision.effort.as_deref(), Some("high"));
    assert_eq!(decision.window, Some(ScoredWindow::Weekly));
    assert_eq!(
        decision.reason,
        RoutingReason::PaceSurplus {
            remaining_basis_points: 7_700,
            window_remaining_basis_points: 1_429,
            in_flight_debit_basis_points: 1_000,
            reset_ms: Some(NOW + DAY * 1_000),
        }
    );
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
                remaining_basis_points: 900,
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
        let evaluation = route_command(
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
    let no_route = route_command(&[variant(Provider::Claude)], &[], None, NOW);
    assert!(RoutingDecision::from_evaluation(&no_route).is_none());
}
