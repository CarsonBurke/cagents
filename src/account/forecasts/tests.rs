use super::*;
use crate::account::history::{AccountHistory, WindowHistory};

/// A plausible moment, in Unix milliseconds, on a whole second.
const T: u64 = 1_800_000_000_000;
const MINUTE: u64 = 60_000;
const HOUR: u64 = 60 * MINUTE;
const ACCOUNT: &str = "claude:/home/a";
const OTHER: &str = "claude:/home/b";

fn moments(mean: f64, sd: f64) -> Moments {
    Moments::new(Demand {
        mean,
        variance: sd * sd,
    })
}

/// A five-hour window read at `T` with `remaining` left, resetting at
/// `T + 4h`, forecast to spend `mean` give or take `sd` with the proposed
/// conversation, and half that without.
fn forecast(remaining: f64, mean: f64, sd: f64) -> WindowForecast {
    WindowForecast {
        key: "five_hour".into(),
        window: ScoredWindow::Session,
        remaining_ppm: WindowForecast::ppm(remaining),
        observed_at: T,
        reset_ms: Some(T + 4 * HOUR),
        committed: moments(mean / 2.0, sd / 2.0),
        with_proposed: moments(mean, sd),
        rate_ppm_per_hour: WindowForecast::ppm(0.25),
    }
}

fn decision(at: u64, accounts: Vec<Prediction>) -> Decision {
    Decision {
        at,
        autonomous: false,
        accounts,
    }
}

fn prediction(key: &str, chosen: bool, window: WindowForecast) -> Prediction {
    Prediction {
        key: key.into(),
        chosen,
        windows: vec![window],
    }
}

/// A usage history in which `key`'s five-hour window was read at the given
/// `(Unix ms, fraction used)` pairs, all in the period resetting at
/// `T + 4h`.
fn history(readings: &[(&str, &[(u64, f64)])]) -> UsageHistory {
    let mut history = UsageHistory::default();
    for (key, readings) in readings {
        let mut account = AccountHistory::default();
        account.windows.insert(
            "five_hour".into(),
            WindowHistory {
                kind: WindowKind::Session,
                label: "Current session".into(),
                span_secs: Some(5 * 3_600),
                points: readings
                    .iter()
                    .map(|(at, used)| Point {
                        from: at / 1_000,
                        until: at / 1_000,
                        used: (used * 10_000.0).round() as u32,
                        resets_at: Some(((T + 4 * HOUR) / 1_000) as i64),
                    })
                    .collect(),
            },
        );
        history.accounts.insert((*key).into(), account);
    }
    history
}

#[test]
fn a_forecast_is_scored_once_its_window_has_reset_against_the_last_reading() {
    let forecasts = Forecasts {
        decisions: vec![decision(
            T + MINUTE,
            vec![prediction(ACCOUNT, true, forecast(0.8, 0.3, 0.1))],
        )],
        ..Forecasts::default()
    };
    // Read at the decision with 20% used, then 50% shortly before the reset:
    // 30% spent, the forecast's mean.
    let usage = history(&[(ACCOUNT, &[(T, 0.2), (T + 4 * HOUR - 10 * MINUTE, 0.5)])]);

    let before_reset = score(&forecasts, &usage, T + 3 * HOUR);
    assert!(before_reset.outcomes.is_empty());
    assert_eq!(before_reset.unresolved, 1);

    let scores = score(&forecasts, &usage, T + 5 * HOUR);
    assert_eq!(scores.unresolved, 0);
    let [outcome] = scores.outcomes.as_slice() else {
        panic!("{scores:?}");
    };
    assert!(!outcome.exhausted);
    assert!((outcome.consumed - 0.3).abs() < 1e-6, "{outcome:?}");
    assert!((outcome.forecast.mean - 0.3).abs() < 1e-6);
    // A gamma's median sits a little below its mean.
    assert!(
        outcome.percentile > 0.5 && outcome.percentile < 0.65,
        "{outcome:?}"
    );
    assert!(outcome.risk < 0.001, "{outcome:?}");
}

#[test]
fn a_window_that_ran_out_counts_as_exhausted_above_its_allowance() {
    let forecasts = Forecasts {
        decisions: vec![decision(
            T,
            vec![prediction(ACCOUNT, true, forecast(0.3, 0.2, 0.1))],
        )],
        ..Forecasts::default()
    };
    // Ran out two hours before the reset, and wasn't read again.
    let usage = history(&[(ACCOUNT, &[(T, 0.7), (T + 2 * HOUR, 1.0)])]);
    let scores = score(&forecasts, &usage, T + 5 * HOUR);
    let [outcome] = scores.outcomes.as_slice() else {
        panic!("{scores:?}");
    };
    assert!(outcome.exhausted);
    assert!(outcome.risk > 0.1 && outcome.risk < 0.5, "{outcome:?}");
    let allowance = 1.0 - outcome.forecast.exceeds(0.3);
    assert!((outcome.percentile - (allowance + 1.0) / 2.0).abs() < 1e-9);
}

#[test]
fn a_window_last_read_long_before_its_reset_is_left_unresolved() {
    let forecasts = Forecasts {
        decisions: vec![decision(
            T,
            vec![prediction(ACCOUNT, true, forecast(0.8, 0.3, 0.1))],
        )],
        ..Forecasts::default()
    };
    // Last read two hours before the reset, still well short of running out:
    // what was spent after is unknown.
    let usage = history(&[(ACCOUNT, &[(T, 0.2), (T + 2 * HOUR, 0.4)])]);
    let scores = score(&forecasts, &usage, T + 5 * HOUR);
    assert!(scores.outcomes.is_empty());
    assert_eq!(scores.unresolved, 1);
    // Nor does a reading of another period count.
    let mut later = history(&[(ACCOUNT, &[(T, 0.2), (T + 4 * HOUR - MINUTE, 0.5)])]);
    for point in &mut later
        .accounts
        .get_mut(ACCOUNT)
        .unwrap()
        .windows
        .get_mut("five_hour")
        .unwrap()
        .points
    {
        point.resets_at = Some(((T + 9 * HOUR) / 1_000) as i64);
    }
    assert!(score(&forecasts, &later, T + 5 * HOUR).outcomes.is_empty());
}

#[test]
fn an_account_passed_over_again_with_the_same_forecast_is_scored_once() {
    let passed_over = prediction(OTHER, false, forecast(0.9, 0.2, 0.1));
    let forecasts = Forecasts {
        decisions: (0..3)
            .map(|index| {
                decision(
                    T + index * MINUTE,
                    vec![
                        prediction(ACCOUNT, true, forecast(0.8, 0.3, 0.1)),
                        passed_over.clone(),
                    ],
                )
            })
            .collect(),
        ..Forecasts::default()
    };
    let usage = history(&[
        (ACCOUNT, &[(T, 0.2), (T + 4 * HOUR - MINUTE, 0.8)]),
        (OTHER, &[(T, 0.1), (T + 4 * HOUR - MINUTE, 0.15)]),
    ]);
    let scores = score(&forecasts, &usage, T + 5 * HOUR);
    let count = |key: &str| {
        scores
            .outcomes
            .iter()
            .filter(|outcome| outcome.account == key)
            .count()
    };
    assert_eq!((count(ACCOUNT), count(OTHER)), (3, 1));
    let other = scores
        .outcomes
        .iter()
        .find(|outcome| outcome.account == OTHER)
        .unwrap();
    // The account passed over is held to the forecast without the
    // conversation.
    assert!((other.forecast.mean - 0.1).abs() < 1e-6, "{other:?}");
}

#[test]
fn calibration_compares_forecast_risks_and_percentiles_with_what_happened() {
    let outcome = |risk: f64, exhausted: bool, percentile: f64| Outcome {
        at: T,
        account: ACCOUNT.into(),
        window_key: "five_hour".into(),
        window: ScoredWindow::Session,
        chosen: true,
        forecast: Demand {
            mean: 0.2,
            variance: 0.01,
        },
        remaining: 0.5,
        risk,
        exhausted,
        consumed: 0.1,
        percentile,
    };
    let outcomes = [
        outcome(0.01, false, 0.05),
        outcome(0.02, false, 0.3),
        outcome(0.3, true, 0.95),
        outcome(0.6, false, 0.7),
    ];
    let calibration = Calibration::new(&outcomes);
    assert_eq!((calibration.forecasts, calibration.exhausted), (4, 1));
    let expected_brier =
        (0.01f64.powi(2) + 0.02f64.powi(2) + 0.7f64.powi(2) + 0.6f64.powi(2)) / 4.0;
    assert!((calibration.brier - expected_brier).abs() < 1e-12);
    let counts: Vec<(u32, u32)> = calibration
        .bins
        .iter()
        .map(|bin| (bin.forecasts, bin.exhausted))
        .collect();
    assert_eq!(counts, [(2, 0), (0, 0), (0, 0), (1, 1), (1, 0)]);
    assert!((calibration.bins[0].mean_risk - 0.015).abs() < 1e-12);
    assert_eq!(calibration.below, [0.25, 0.5, 0.75]);

    let empty = Calibration::new(std::iter::empty());
    assert_eq!(empty.forecasts, 0);
    assert_eq!(empty.brier, 0.0);
}

#[test]
fn recording_keeps_two_weeks_and_at_most_the_bound() {
    let mut forecasts = Forecasts::default();
    let now = T + RETENTION_MS + HOUR;
    forecasts.record(
        [decision(T, Vec::new()), decision(now - HOUR, Vec::new())],
        now,
    );
    assert_eq!(forecasts.decisions.len(), 1);
    forecasts.record(
        (0..MAX_DECISIONS as u64).map(|index| decision(now - HOUR + index, Vec::new())),
        now,
    );
    assert_eq!(forecasts.decisions.len(), MAX_DECISIONS);
    // The oldest went.
    assert_eq!(forecasts.decisions[0].at, now - HOUR);
    assert_eq!(
        forecasts.decisions.last().unwrap().at,
        now - HOUR + MAX_DECISIONS as u64 - 1
    );
}

#[test]
fn the_report_scores_by_account_and_window_and_shows_learned_rates() {
    let forecasts = Forecasts {
        decisions: vec![
            decision(
                T,
                vec![
                    prediction(ACCOUNT, true, forecast(0.8, 0.3, 0.1)),
                    prediction(OTHER, false, forecast(0.9, 0.2, 0.1)),
                ],
            ),
            // Not yet reset.
            decision(
                T + 3 * HOUR,
                vec![prediction(
                    ACCOUNT,
                    true,
                    WindowForecast {
                        reset_ms: Some(T + 9 * HOUR),
                        ..forecast(0.5, 0.3, 0.1)
                    },
                )],
            ),
        ],
        ..Forecasts::default()
    };
    let usage = history(&[
        (ACCOUNT, &[(T, 0.2), (T + 4 * HOUR - MINUTE, 0.5)]),
        (OTHER, &[(T, 0.1), (T + 4 * HOUR - MINUTE, 0.2)]),
    ]);
    let evidence = BTreeMap::from([(
        ACCOUNT.to_owned(),
        BTreeMap::from([(
            "five_hour".to_owned(),
            capacity::learning::Evidence {
                work_hours: 10.0,
                busy_hours: 8.0,
                busy_used: 1.0,
                idle_hours: 0.0,
                idle_used: 0.0,
                stretches: 4,
            },
        )]),
    )]);
    let report = Report::new(&forecasts, &usage, &evidence, T + 5 * HOUR);
    assert_eq!(report.decisions, 2);
    assert_eq!(report.since, Some(T));
    assert_eq!(report.unresolved, 1);
    assert_eq!((report.overall.forecasts, report.routed.forecasts), (2, 1));
    assert_eq!(
        report
            .windows
            .iter()
            .map(|window| (window.account.as_str(), window.label.as_str()))
            .collect::<Vec<_>>(),
        [(ACCOUNT, "Current session"), (OTHER, "Current session")]
    );
    let [rate] = report.rates.as_slice() else {
        panic!("{report:?}");
    };
    let prior = capacity::Rate::prior(5 * HOUR).per_hour;
    assert_eq!(rate.prior_per_hour, prior);
    // 10 conversation-hours spending 1/8 of the window an hour pull the rate
    // from the prior toward it.
    assert!(
        rate.learned_per_hour < prior && rate.learned_per_hour > 0.1,
        "{rate:?}"
    );
}

#[test]
fn the_file_reads_back_and_a_damaged_one_reads_as_empty() {
    let directory = tempfile::tempdir().unwrap();
    let file = path(directory.path());
    assert_eq!(read(&file), Forecasts::default());
    std::fs::write(&file, b"\x01garbage").unwrap();
    assert_eq!(read(&file), Forecasts::default());
    let mut forecasts = Forecasts::default();
    forecasts.record(
        [decision(
            T,
            vec![prediction(ACCOUNT, true, forecast(0.8, 0.3, 0.1))],
        )],
        T,
    );
    write(directory.path(), &mut forecasts).unwrap();
    assert_eq!(read(&file), forecasts);
    let mode =
        std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&file).unwrap().permissions());
    assert_eq!(mode & 0o777, 0o600);
}
