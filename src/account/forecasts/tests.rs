use super::*;
use crate::account::history::{AccountHistory, WindowHistory};

/// A plausible moment, in Unix milliseconds, on a whole second.
const T: u64 = 1_800_000_000_000;
const MINUTE: u64 = 60_000;
const HOUR: u64 = 60 * MINUTE;
const ACCOUNT: &str = "claude:/home/a";
const OTHER: &str = "claude:/home/b";
const KEY: &str = "five_hour";
/// When the period the tests forecast resets.
const RESET: u64 = T + 4 * HOUR;

fn moments(mean: f64, sd: f64) -> Moments {
    Moments::new(Demand {
        mean,
        variance: sd * sd,
    })
}

/// A five-hour window read at `T` with `remaining` left, resetting at
/// [`RESET`], forecast to spend `mean` give or take `sd` with the proposed
/// conversation, and half that without.
fn window(remaining: f64, mean: f64, sd: f64) -> WindowForecast {
    WindowForecast {
        key: KEY.into(),
        window: ScoredWindow::Session,
        span_ms: 5 * HOUR,
        remaining_ppm: ppm(remaining),
        observed_at: T,
        reset_ms: Some(RESET),
        committed: moments(mean / 2.0, sd / 2.0),
        with_proposed: moments(mean, sd),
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

fn recorded(decisions: Vec<Decision>) -> Forecasts {
    let mut forecasts = Forecasts::default();
    forecasts.record(decisions, T);
    forecasts
}

/// A usage history in which each account's five-hour window was read at the
/// given `(Unix ms, fraction used)` pairs, all in the period resetting at
/// [`RESET`].
fn history(readings: &[(&str, &[(u64, f64)])]) -> UsageHistory {
    let mut history = UsageHistory::default();
    for (key, readings) in readings {
        let mut account = AccountHistory::default();
        account.windows.insert(
            KEY.into(),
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
                        resets_at: Some((RESET / 1_000) as i64),
                    })
                    .collect(),
            },
        );
        history.accounts.insert((*key).into(), account);
    }
    history
}

fn only(scores: &Scores) -> &Outcome {
    let [outcome] = scores.outcomes.as_slice() else {
        panic!("{scores:?}");
    };
    outcome
}

#[test]
fn forecasts_are_filed_by_the_period_they_predict() {
    let forecasts = recorded(vec![
        decision(
            T,
            vec![
                prediction(ACCOUNT, true, window(0.8, 0.3, 0.1)),
                prediction(OTHER, false, window(0.9, 0.2, 0.1)),
            ],
        ),
        // The same periods, their reset reported a few seconds off; the
        // account passed over again in the same stretch of its period.
        decision(
            T + MINUTE,
            vec![
                prediction(
                    ACCOUNT,
                    false,
                    WindowForecast {
                        reset_ms: Some(RESET + 5_000),
                        ..window(0.8, 0.3, 0.1)
                    },
                ),
                prediction(OTHER, false, window(0.9, 0.2, 0.1)),
            ],
        ),
        // A window with no known reset can't be scored.
        decision(
            T,
            vec![prediction(
                ACCOUNT,
                true,
                WindowForecast {
                    key: "monthly".into(),
                    reset_ms: None,
                    ..window(0.8, 0.3, 0.1)
                },
            )],
        ),
    ]);
    let target = |key: &str| {
        forecasts
            .targets
            .iter()
            .find(|target| target.account == key)
            .unwrap()
    };
    assert_eq!(forecasts.targets.len(), 2);
    let routed = &target(ACCOUNT).forecasts;
    assert_eq!(routed.len(), 2);
    // Where the conversation went, the forecast with it; elsewhere, without.
    assert_eq!(
        (routed[0].routed, routed[0].expected),
        (true, moments(0.3, 0.1))
    );
    assert_eq!(
        (routed[1].routed, routed[1].expected),
        (false, moments(0.15, 0.05))
    );
    assert_eq!(target(ACCOUNT).reset_ms, RESET);
    let [passed_over] = target(OTHER).forecasts.as_slice() else {
        panic!("{forecasts:?}");
    };
    assert_eq!(passed_over.stands_for, 2);
}

#[test]
fn a_busy_period_keeps_one_forecast_a_stretch_standing_for_the_rest() {
    let mut forecasts = Forecasts::default();
    // Routed every minute across the whole five-hour period, which began an
    // hour before `T`, the account chosen every third time.
    let start = RESET - 5 * HOUR;
    let count = 5 * 60;
    forecasts.record(
        (0..count).map(|index| {
            decision(
                start + index * MINUTE,
                vec![prediction(ACCOUNT, index % 3 == 0, window(0.8, 0.3, 0.1))],
            )
        }),
        T,
    );
    let target = &forecasts.targets[0];
    let kept = &target.forecasts;
    assert_eq!(kept.len(), MAX_FORECASTS);
    // Every stretch keeps one of each kind, chosen from within it.
    for slot in 0..SLOTS {
        for routed in [true, false] {
            let [one] = kept
                .iter()
                .filter(|forecast| forecast.routed == routed && target.slot(forecast.at) == slot)
                .collect::<Vec<_>>()[..]
            else {
                panic!("slot {slot}, routed {routed}: {kept:?}");
            };
            assert!(one.stands_for >= 1);
        }
    }
    let total: u64 = kept
        .iter()
        .map(|forecast| u64::from(forecast.stands_for))
        .sum();
    assert_eq!(total, count);
    assert!(kept.windows(2).all(|pair| pair[0].at <= pair[1].at));
    // The kept one is any of its stretch's, not always the first or last.
    let firsts = kept
        .iter()
        .filter(|forecast| {
            target.slot(forecast.at.saturating_sub(MINUTE)) != target.slot(forecast.at)
                || forecast.at == start
        })
        .count();
    assert!(firsts < kept.len() / 2, "{kept:?}");
}

#[test]
fn periods_are_forgotten_after_retention_and_past_the_bound() {
    let mut forecasts = recorded(vec![decision(
        T,
        vec![prediction(ACCOUNT, true, window(0.8, 0.3, 0.1))],
    )]);
    assert!(!forecasts.prune(RESET + RETENTION_MS));
    assert!(forecasts.prune(RESET + RETENTION_MS + 1));
    assert!(forecasts.targets.is_empty());

    forecasts.record(
        (0..MAX_TARGETS as u64 + 2).map(|index| {
            decision(
                T,
                vec![prediction(
                    ACCOUNT,
                    true,
                    WindowForecast {
                        reset_ms: Some(RESET + index * 5 * HOUR),
                        ..window(0.8, 0.3, 0.1)
                    },
                )],
            )
        }),
        T,
    );
    assert_eq!(forecasts.targets.len(), MAX_TARGETS);
    // Those that reset earliest went.
    assert_eq!(
        forecasts.targets.iter().map(|target| target.reset_ms).min(),
        Some(RESET + 10 * HOUR)
    );
}

#[test]
fn a_period_is_scored_once_reset_against_its_last_reading() {
    let forecasts = recorded(vec![decision(
        T + MINUTE,
        vec![prediction(ACCOUNT, true, window(0.8, 0.3, 0.1))],
    )]);
    // Read with 20% used, then 50% shortly before the reset: 30% spent, the
    // forecast's mean.
    let usage = history(&[(ACCOUNT, &[(T, 0.2), (RESET - 10 * MINUTE, 0.5)])]);

    let before = score(&forecasts, &usage, RESET - MINUTE);
    assert_eq!((before.outcomes.len(), before.pending), (0, 1));

    let scores = score(&forecasts, &usage, RESET + HOUR);
    assert_eq!((scores.pending, scores.unscorable), (0, 0));
    let outcome = only(&scores);
    assert!(!outcome.exhausted);
    let [scored] = outcome.forecasts.as_slice() else {
        panic!("{outcome:?}");
    };
    assert!((scored.consumed - 0.3).abs() < 1e-6, "{scored:?}");
    assert!(scored.risk < 0.001, "{scored:?}");
    // The readings' rounding leaves a range of percentiles around the
    // mean's, which for a gamma sits a little above the median.
    let (low, high) = scored.percentiles;
    assert!(
        low > 0.4 && low < 0.55 && high > 0.55 && high < 0.7,
        "{scored:?}"
    );
    // Half of that range lies below its middle.
    assert!((scored.below((low + high) / 2.0) - 0.5).abs() < 1e-12);
}

#[test]
fn a_period_needs_a_reading_near_its_reset_whether_or_not_it_ran_out() {
    let forecasts = recorded(vec![decision(
        T,
        vec![prediction(ACCOUNT, true, window(0.3, 0.2, 0.1))],
    )]);
    let scored = |readings: &[(u64, f64)]| {
        let scores = score(&forecasts, &history(&[(ACCOUNT, readings)]), RESET + HOUR);
        (scores.outcomes.len(), scores.unscorable)
    };
    // Last read two hours before the reset: what came after is unknown,
    // even where the window had run out by then.
    assert_eq!(scored(&[(T, 0.7), (T + 2 * HOUR, 0.9)]), (0, 1));
    assert_eq!(scored(&[(T, 0.7), (T + 2 * HOUR, 1.0)]), (0, 1));
    assert_eq!(
        scored(&[(T, 0.7), (T + 2 * HOUR, 1.0), (RESET - MINUTE, 1.0)]),
        (1, 0)
    );
    // Readings of another period don't count.
    let mut later = history(&[(ACCOUNT, &[(T, 0.7), (RESET - MINUTE, 0.8)])]);
    let series = later
        .accounts
        .get_mut(ACCOUNT)
        .and_then(|account| account.windows.get_mut(KEY))
        .unwrap();
    for point in &mut series.points {
        point.resets_at = Some(((RESET + 5 * HOUR) / 1_000) as i64);
    }
    assert_eq!(score(&forecasts, &later, RESET + HOUR).unscorable, 1);
}

#[test]
fn a_window_that_ran_out_lies_anywhere_above_its_allowance() {
    let forecasts = recorded(vec![decision(
        T,
        vec![prediction(ACCOUNT, true, window(0.3, 0.2, 0.1))],
    )]);
    let usage = history(&[(
        ACCOUNT,
        &[(T, 0.7), (T + 2 * HOUR, 1.0), (RESET - MINUTE, 1.0)],
    )]);
    let scores = score(&forecasts, &usage, RESET + HOUR);
    let outcome = only(&scores);
    assert!(outcome.exhausted);
    let scored = &outcome.forecasts[0];
    assert!(scored.risk > 0.1 && scored.risk < 0.5, "{scored:?}");
    assert!((scored.consumed - 0.3).abs() < 1e-6);
    // Below the allowance's percentile it counts for nothing; above, for
    // the share of the tail beneath.
    let allowance = 1.0 - scored.risk;
    assert_eq!(scored.percentiles, (allowance, 1.0));
    assert_eq!(scored.below(allowance - 0.01), 0.0);
    assert!((scored.below(0.95) - (0.95 - allowance) / scored.risk).abs() < 1e-12);
}

#[test]
fn a_forecast_of_next_to_nothing_counts_toward_the_risk_but_not_the_percentiles() {
    let idle = WindowForecast {
        committed: Moments::default(),
        ..window(0.9, 0.2, 0.1)
    };
    let forecasts = recorded(vec![decision(T, vec![prediction(OTHER, false, idle)])]);
    let usage = history(&[(OTHER, &[(T, 0.1), (RESET - MINUTE, 0.1)])]);
    let scores = score(&forecasts, &usage, RESET + HOUR);
    let scored = &only(&scores).forecasts[0];
    // Anything from nothing to the rounding of the readings: any
    // percentile would look right, so none is scored.
    assert_eq!(scored.percentiles, (0.0, 1.0));
    let calibration = Calibration::new(&scores.outcomes, |_| true);
    assert_eq!(calibration.below, None);
    assert_eq!(calibration.brier, Some(0.0));
}

#[test]
fn spending_after_the_last_reading_widens_the_range_by_what_was_expected_of_it() {
    let forecasts = recorded(vec![decision(
        T,
        vec![prediction(ACCOUNT, true, window(0.8, 0.4, 0.1))],
    )]);
    // The four-hour forecast, last read a quarter of the way short of the
    // reset, as the coverage allows for a longer window.
    let usage = history(&[(ACCOUNT, &[(T, 0.2), (RESET - HOUR, 0.5)])]);
    let mut target = forecasts.targets[0].clone();
    target.span_ms = 20 * HOUR;
    let widened = Forecasts {
        targets: vec![target],
        ..Forecasts::default()
    };
    let scores = score(&widened, &usage, RESET + HOUR);
    let scored = &only(&scores).forecasts[0];
    let expected = moments(0.4, 0.1).demand();
    let below = |amount: f64| 1.0 - expected.exceeds(amount);
    // 30% read, and a quarter of the 40% expected after it.
    assert!(
        (scored.percentiles.0 - below(0.29)).abs() < 1e-9,
        "{scored:?}"
    );
    assert!(
        (scored.percentiles.1 - below(0.41)).abs() < 1e-9,
        "{scored:?}"
    );
}

#[test]
fn each_period_counts_once_however_often_it_was_forecast() {
    let scored = |risk: f64, routed: bool, below_median: bool| Scored {
        forecast: Forecast {
            at: T,
            observed_at: T,
            remaining_ppm: ppm(0.5),
            expected: moments(0.2, 0.1),
            routed,
            autonomous: false,
            stands_for: 1,
        },
        risk,
        consumed: 0.25,
        percentiles: if below_median { (0.3, 0.3) } else { (0.7, 0.7) },
    };
    let outcome = |exhausted: bool, forecasts: Vec<Scored>| Outcome {
        account: ACCOUNT.into(),
        window_key: KEY.into(),
        window: ScoredWindow::Session,
        reset_ms: RESET,
        exhausted,
        forecasts,
    };
    let outcomes = [
        // Forecast three times at 2% and didn't run out.
        outcome(
            false,
            vec![
                scored(0.02, true, true),
                scored(0.02, false, true),
                scored(0.02, false, true),
            ],
        ),
        // Forecast once at 30% and ran out.
        outcome(true, vec![scored(0.3, true, false)]),
    ];
    let calibration = Calibration::new(&outcomes, |_| true);
    assert_eq!(
        (
            calibration.periods,
            calibration.exhausted,
            calibration.forecasts
        ),
        (2, 1, 4)
    );
    let brier = calibration.brier.unwrap();
    assert!((brier - (0.02f64.powi(2) + 0.7f64.powi(2)) / 2.0).abs() < 1e-12);
    let low = &calibration.bins[0];
    assert_eq!(low.forecasts, 3);
    assert!((low.weight - 1.0).abs() < 1e-12);
    assert!((low.expected - 0.02).abs() < 1e-12);
    assert_eq!(low.ran_out, 0.0);
    assert_eq!(
        (calibration.bins[3].forecasts, calibration.bins[3].ran_out),
        (1, 1.0)
    );
    assert_eq!(calibration.below.unwrap()[1], 0.5);

    // Only the forecasts where the conversation went: one of the first
    // period's carries all its weight.
    let routed = Calibration::new(&outcomes, |scored| scored.forecast.routed);
    assert_eq!((routed.periods, routed.forecasts), (2, 2));

    // A kept forecast weighs as much as the forecasts it stands for.
    let mut standing = scored(0.02, true, true);
    standing.forecast.stands_for = 3;
    let weighted = Calibration::new(
        &[outcome(false, vec![standing, scored(0.02, false, false)])],
        |_| true,
    );
    assert_eq!(weighted.forecasts, 4);
    assert_eq!(weighted.below.unwrap()[1], 0.75);

    let empty = Calibration::new(&[], |_| true);
    assert_eq!(empty.periods, 0);
    assert_eq!(
        (empty.brier, empty.below, empty.mean_consumed),
        (None, None, None)
    );
}

#[test]
fn the_report_scores_by_account_and_window_and_shows_learned_rates() {
    let forecasts = recorded(vec![
        decision(
            T,
            vec![
                prediction(ACCOUNT, true, window(0.8, 0.3, 0.1)),
                prediction(OTHER, false, window(0.9, 0.2, 0.1)),
            ],
        ),
        // Not yet reset.
        decision(
            T + 3 * HOUR,
            vec![prediction(
                ACCOUNT,
                true,
                WindowForecast {
                    reset_ms: Some(RESET + 5 * HOUR),
                    ..window(0.5, 0.3, 0.1)
                },
            )],
        ),
    ]);
    let usage = history(&[
        (ACCOUNT, &[(T, 0.2), (RESET - MINUTE, 0.5)]),
        (OTHER, &[(T, 0.1), (RESET - MINUTE, 0.2)]),
    ]);
    let evidence = BTreeMap::from([(
        ACCOUNT.to_owned(),
        BTreeMap::from([(
            KEY.to_owned(),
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
    let report = Report::new(&forecasts, &usage, &evidence, RESET + HOUR);
    assert_eq!(report.since, Some(T));
    assert_eq!(
        (report.forecasts, report.pending, report.unscorable),
        (3, 1, 0)
    );
    assert_eq!((report.overall.periods, report.routed.periods), (2, 1));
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
    // Ten conversation-hours spending an eighth of the window an hour pull
    // the rate from the prior toward it.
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
    let mut forecasts = recorded(vec![decision(
        T,
        vec![prediction(ACCOUNT, true, window(0.8, 0.3, 0.1))],
    )]);
    write(directory.path(), &mut forecasts).unwrap();
    assert_eq!(read(&file), forecasts);
    let mode =
        std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&file).unwrap().permissions());
    assert_eq!(mode & 0o777, 0o600);
}
