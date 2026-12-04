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

fn pace(decision: &RoutingDecision) -> &RoutingScore {
    let Ok(RoutingBasis::Pace(score)) = &decision.chosen().unwrap().outcome else {
        panic!("Expected a measured choice: {decision:?}");
    };
    score
}

fn close(actual: f32, expected: f32) {
    assert!((actual - expected).abs() < 1e-6, "{actual} != {expected}");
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
            WindowKind::Weekly,
            0.62,
            1.0 / 7.0,
        ),
        // No weekly window. The short period is comparable to Claude's week.
        (
            vec![window(WindowKind::Session, 0.50, Some(HOUR))],
            &codex,
            WindowKind::Session,
            0.50,
            0.20,
        ),
        // A low-scoring eligible account still beats an unmeasured login.
        (
            vec![window(WindowKind::Weekly, 0.20, None)],
            &codex,
            WindowKind::Weekly,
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
            WindowKind::Weekly,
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
        close(score.remaining, remaining);
        close(score.time_fraction, time_fraction);
        close(score.surplus, remaining - time_fraction);
        if codex_usage.windows[0].resets_at.is_none() {
            assert_eq!(score.time_left, None);
        }
        if chosen == &codex && score.time_left == Some(Duration::from_secs(DAY)) {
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
fn checks_each_applicable_window_and_deducts_only_session_use() {
    let id = Account::system(Provider::Claude).id();
    let variants = [variant(Provider::Claude)];
    for (kind, used, reset, runs, expected) in [
        (WindowKind::Session, 0.85, Some(HOUR), 1, Some(0.10)),
        (WindowKind::Session, 0.85, Some(HOUR), 2, None),
        (WindowKind::Session, 1.10, Some(HOUR), 0, None),
        (WindowKind::Session, 0.95, None, 0, None),
        (WindowKind::Weekly, 0.90, None, 0, Some(0.10)),
        (WindowKind::Weekly, 0.89, None, 3, Some(0.11)),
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
                close(pace(&decision).remaining, remaining);
                assert!(decision.quota_override().is_none());
                if remaining == 0.10 {
                    assert!(decision.to_string().contains("10%"));
                }
            }
            None => {
                assert!(decision.chosen().is_none());
                let (choice, reset) = decision.quota_override().unwrap();
                assert_eq!(reset, window_reset_ms(&usage.windows[0]));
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
                observed_at: NOW - schedule::DISPLAY_STALE_AFTER,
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
        observed_at: NOW - schedule::DISPLAY_STALE_AFTER + 1,
        ..reading([window(WindowKind::Session, 0.15, Some(HOUR))])
    };
    let accounts = [
        account(&muse, Provider::Muse, None),
        account(&claude, Provider::Claude, Some(&almost_stale)),
    ];
    let decision = route_command(&variants, &accounts, None, NOW);
    close(pace(&decision).remaining, 0.85);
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
            close(pace(&decision).remaining, 0.62);
            assert_eq!(pace(&decision).window, WindowKind::Weekly);
        } else {
            assert!(decision.chosen().is_none());
            let reason = decision.alternatives().next().unwrap().1;
            let refusal = match reason {
                RoutingAlternative::Refused(RoutingRefusal::ModelNotOffered) => "model",
                RoutingAlternative::Refused(RoutingRefusal::LowAllowance { .. }) => "quota",
                RoutingAlternative::Refused(RoutingRefusal::PoolUnconfirmed(
                    UsageGap::Incomplete,
                )) => "evidence",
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
        observed_at: NOW - schedule::DISPLAY_STALE_AFTER,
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
            RoutingAlternative::Refused(&RoutingRefusal::PoolUnconfirmed(gap)),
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
            assert_eq!(decision.chosen().unwrap().variant, 0);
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
fn suggests_the_earliest_quota_reset_even_when_another_window_is_stale() {
    let claude = Account::system(Provider::Claude).id();
    let codex = Account::system(Provider::Codex).id();
    let muse = Account::system(Provider::Muse).id();
    let omp = Account::system(Provider::Omp).id();
    let slow = reading([window(WindowKind::Weekly, 0.95, Some(DAY))]);
    let fast = reading([
        window(WindowKind::Other, 0.98, None),
        window(WindowKind::Weekly, 0.91, Some(HOUR)),
        window(WindowKind::Session, 0.99, Some(0)),
    ]);
    let variants = [
        variant(Provider::Claude),
        variant(Provider::Codex),
        variant(Provider::Muse),
        variant(Provider::Omp),
    ];
    let accounts = [
        account(&claude, Provider::Claude, Some(&slow)),
        account(&codex, Provider::Codex, Some(&fast)),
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
    let (suggestion, reset) = decision.quota_override().unwrap();
    assert_eq!(suggestion.account, codex);
    assert_eq!(reset, Some(NOW + HOUR * 1_000));
    let mut alternatives = decision.alternatives().skip(2);
    assert_eq!(
        alternatives.next().unwrap().1,
        RoutingAlternative::Refused(&RoutingRefusal::Disabled)
    );
    assert_eq!(
        alternatives.next().unwrap().1,
        RoutingAlternative::Refused(&RoutingRefusal::NeedsLogin)
    );
}

#[test]
fn a_reset_does_not_clear_explicit_provider_denial() {
    let id = Account::system(Provider::Codex).id();
    let variants = [variant(Provider::Codex)];
    let mut snapshot = UsageSnapshot {
        status: UsageStatus::Limited,
        ordinary_usage_allowed: Some(false),
        ..reading([window(WindowKind::Session, 1.0, Some(0))])
    };
    snapshot.observed_at -= 1;
    for (allowed, expected) in [
        (Some(false), Err(RoutingRefusal::ProviderLimited)),
        (None, Ok(RoutingBasis::Unmeasured(UsageGap::Stale))),
    ] {
        snapshot.ordinary_usage_allowed = allowed;
        let accounts = [account(&id, Provider::Codex, Some(&snapshot))];
        let decision = route_command(&variants, &accounts, None, NOW);
        let (candidate, _) = decision
            .quota_override()
            .unwrap_or_else(|| (decision.chosen().unwrap(), None));
        assert_eq!(candidate.outcome, expected);
    }
}
