use super::*;

const T: u64 = 1_800_000_000;

fn series(kind: WindowKind, readings: &[(u64, f32, i64)]) -> WindowHistory {
    let mut history = cagents::account::history::UsageHistory::default();
    let mut snapshot =
        cagents::account::UsageSnapshot::state(cagents::account::UsageStatus::Ok, "", 0);
    for &(at, used, resets_at) in readings {
        snapshot.observed_at = at * 1_000;
        snapshot.windows = vec![window(kind, used, resets_at)];
        let entry = cagents::account::observations::Entry {
            identity: None,
            snapshot: snapshot.clone(),
            inventory_observed_at: None,
        };
        history.record("k", &entry, (at + 1) * 1_000);
    }
    history.accounts["k"].windows["w"].clone()
}

fn window(kind: WindowKind, used: f32, resets_at: i64) -> UsageWindow {
    UsageWindow {
        key: "w".into(),
        kind,
        label: "w".into(),
        used,
        resets_at: Some(resets_at),
        span_secs: Some(default_span(kind)),
        binding: false,
    }
}

/// Readings every `every` seconds over `hours`, gaining `per_hour` of the
/// window each hour, ending at `T` with `end_used`.
fn steady(
    kind: WindowKind,
    hours: u64,
    every: u64,
    per_hour: f32,
    end_used: f32,
    reset: i64,
) -> WindowHistory {
    let count = hours * HOUR / every;
    let readings: Vec<_> = (0..=count)
        .map(|step| {
            let at = T - (count - step) * every;
            let used = end_used - per_hour * ((T - at) as f32 / HOUR as f32);
            (at, used.max(0.0), reset)
        })
        .collect();
    series(kind, &readings)
}

fn close(left: f64, right: f64) -> bool {
    (left - right).abs() <= right.abs() * 0.02 + 1e-12
}

#[test]
fn a_steady_weekly_drain_is_estimated_across_spans() {
    let history = steady(
        WindowKind::Weekly,
        96,
        600,
        0.004,
        0.5,
        (T + 3 * DAY) as i64,
    );
    let Pace::Estimated {
        central,
        slow,
        fast,
    } = pace(&history)
    else {
        panic!("{:?}", pace(&history));
    };
    let per_hour = 0.004 / HOUR as f64;
    assert!(close(central, per_hour), "{central} vs {per_hour}");
    assert!(close(slow, per_hour) && close(fast, per_hour));
}

#[test]
fn too_little_history_has_no_pace_and_says_how_much_it_has() {
    let history = steady(WindowKind::Weekly, 2, 600, 0.01, 0.2, (T + DAY) as i64);
    assert_eq!(
        pace(&history),
        Pace::Unknown {
            covered: 2 * HOUR,
            needed: 12 * HOUR
        }
    );
    // Six busy hours qualify the shortest span, which only ever widens a
    // range: a burst is no weekly pace.
    let history = steady(WindowKind::Weekly, 6, 600, 0.01, 0.2, (T + DAY) as i64);
    assert_eq!(
        pace(&history),
        Pace::Unknown {
            covered: 6 * HOUR,
            needed: 12 * HOUR
        }
    );
    // The middle span alone, from readings too sparse for the shortest: a
    // rough figure, no range. It appears just as the needed history does.
    let sparse: Vec<_> = (0..=4)
        .map(|step| {
            (
                T - (16 - 4 * step) * HOUR,
                0.02 * step as f32,
                (T + DAY) as i64,
            )
        })
        .collect();
    assert!(matches!(
        pace(&series(WindowKind::Weekly, &sparse)),
        Pace::Rough(_)
    ));
    let history = steady(WindowKind::Weekly, 12, 600, 0.01, 0.2, (T + DAY) as i64);
    assert!(matches!(pace(&history), Pace::Estimated { .. }));
}

#[test]
fn a_reset_counts_the_new_periods_use_and_not_the_drop() {
    let reset = T - 2 * HOUR;
    let readings = [
        (T - 4 * HOUR, 0.80, reset as i64),
        (T - 3 * HOUR, 0.90, reset as i64),
        (T - HOUR, 0.05, (reset + 5 * HOUR) as i64),
        (T - HOUR / 2, 0.10, (reset + 5 * HOUR) as i64),
        (T, 0.15, (reset + 5 * HOUR) as i64),
    ];
    let history = series(WindowKind::Session, &readings);
    // The last hour gained 0.10; the four hours before it 0.10 up to the
    // reset, 0.05 between the reset and the next reading, then 0.10.
    let central = pace(&history).central().unwrap();
    assert!(close(central, 0.10 / HOUR as f64), "{central}");
    let longest = span_pace(&readings_of(&history), 4 * HOUR).0.unwrap();
    assert!(close(longest, 0.25 / (4 * HOUR) as f64), "{longest}");
}

fn readings_of(history: &WindowHistory) -> Vec<Reading> {
    readings(&history.points)
}

#[test]
fn a_flat_stretch_with_no_new_figure_still_counts_its_time() {
    // Equal readings half an hour apart extend one run; its two ends are
    // both real readings.
    let mut readings: Vec<_> = (0..=24)
        .map(|step| (T - 24 * HOUR + step * HOUR / 2, 0.10, (T + DAY) as i64))
        .collect();
    readings.extend([
        (T - 6 * HOUR, 0.20, (T + DAY) as i64),
        (T, 0.30, (T + DAY) as i64),
    ]);
    let history = series(WindowKind::Weekly, &readings);
    assert_eq!(history.points.len(), 3);
    let central = pace(&history).central().unwrap();
    assert!(close(central, 0.20 / DAY as f64), "{central}");
}

fn forecast(history: &WindowHistory, used: f32, reset: u64) -> WindowForecast {
    WindowForecast::new(
        &window(history.kind, used, reset as i64),
        T,
        Some(history),
        T,
        20 * 60,
    )
}

#[test]
fn verdicts_compare_the_run_out_with_the_reset() {
    // 0.4% an hour with half left: about 125 hours.
    let history = steady(
        WindowKind::Weekly,
        96,
        600,
        0.004,
        0.5,
        (T + 6 * DAY) as i64,
    );
    let at = T + 125 * HOUR;
    match forecast(&history, 0.5, T + 6 * DAY).verdict {
        Verdict::RunsOut {
            at: runs_out,
            resets_at,
            ..
        } => {
            assert!(runs_out.abs_diff(at) < 2 * HOUR, "{runs_out} vs {at}");
            assert_eq!(resets_at, Some(T + 6 * DAY));
        }
        verdict => panic!("{verdict:?}"),
    }
    assert_eq!(
        forecast(&history, 0.5, T + 2 * DAY).verdict,
        Verdict::LastsUntilReset {
            resets_at: Some(T + 2 * DAY)
        }
    );
    assert_eq!(
        forecast(&history, 1.0, T + 2 * DAY).verdict,
        Verdict::Exhausted {
            resets_at: Some(T + 2 * DAY)
        }
    );
}

#[test]
fn a_range_that_straddles_the_reset_may_run_out() {
    // Slow for days, fast for the last six hours.
    let mut readings: Vec<_> = (0..=66)
        .map(|hour| {
            (
                T - 72 * HOUR + hour * HOUR,
                0.001 * hour as f32,
                (T + 2 * DAY) as i64,
            )
        })
        .collect();
    let base = 0.066;
    readings.extend((1..=6).map(|hour| {
        (
            T - 6 * HOUR + hour * HOUR,
            base + 0.02 * hour as f32,
            (T + 2 * DAY) as i64,
        )
    }));
    let history = series(WindowKind::Weekly, &readings);
    let used = base + 0.12;
    let verdict = forecast(&history, used, T + 2 * DAY).verdict;
    assert!(matches!(verdict, Verdict::MayRunOut { .. }), "{verdict:?}");
}

#[test]
fn an_old_reading_is_not_projected() {
    let history = steady(
        WindowKind::Weekly,
        96,
        600,
        0.004,
        0.5,
        (T + 6 * DAY) as i64,
    );
    let window = window(WindowKind::Weekly, 0.5, (T + 6 * DAY) as i64);
    let forecast = WindowForecast::new(&window, T, Some(&history), T + HOUR, 20 * 60);
    assert_eq!(forecast.verdict, Verdict::Stale);
    assert!(!forecast.projects());
}

#[test]
fn the_projection_falls_floors_and_refills_at_each_reset() {
    let history = steady(WindowKind::Session, 3, 300, 0.2, 0.5, (T + 2 * HOUR) as i64);
    let forecast = forecast(&history, 0.5, T + 2 * HOUR);
    let pace = 0.375 / HOUR as f64;
    assert!(close(forecast.left_at(T + HOUR, pace), 0.125));
    assert_eq!(forecast.left_at(T + 2 * HOUR - 1, pace), 0.0);
    assert_eq!(forecast.left_at(T + 2 * HOUR, pace), 1.0);
    assert!(close(forecast.left_at(T + 4 * HOUR, pace), 0.25));
    // The next period begins five hours after the reset.
    assert_eq!(forecast.left_at(T + 7 * HOUR, pace), 1.0);
}

#[test]
fn a_pool_runs_out_only_when_every_account_is_spent_at_once() {
    let fast = steady(WindowKind::Weekly, 96, 600, 0.01, 0.9, (T + 6 * DAY) as i64);
    let slow = steady(
        WindowKind::Weekly,
        96,
        600,
        0.001,
        0.1,
        (T + 6 * DAY) as i64,
    );
    let soon = forecast(&fast, 0.9, T + 6 * DAY);
    let later = forecast(&slow, 0.1, T + 6 * DAY);
    let pool = PoolForecast::new(&[Some(&soon), None, Some(&later)], T, WEEK);
    assert_eq!((pool.measured, pool.unmeasured), (2, 1));
    assert!(close(pool.left, 0.5));
    assert!(matches!(
        pool.verdict,
        PoolVerdict::NextRunsOut { account: 0, .. }
    ));
    // Both run dry before their resets: the pool does too, when the later
    // one does.
    let both = PoolForecast::new(&[Some(&soon), Some(&soon)], T, WEEK);
    let PoolVerdict::RunsOut { at } = both.verdict else {
        panic!("{:?}", both.verdict);
    };
    let Verdict::RunsOut { at: single, .. } = soon.verdict else {
        panic!();
    };
    assert!(at.abs_diff(single) <= WEEK / 672 + 60);
}

#[test]
fn paces_and_moments_read_in_the_readers_terms() {
    assert_eq!(
        describe_pace(WindowKind::Weekly, 0.09 / DAY as f64),
        "≈\u{a0}9% of the weekly usage limit a day"
    );
    assert_eq!(
        describe_pace(WindowKind::Session, 0.001 / HOUR as f64),
        "under 1% of the session usage limit an hour"
    );
    assert_eq!(
        describe_pace(WindowKind::Other, 0.12 / DAY as f64),
        "≈\u{a0}12% of the usage limit a day"
    );
    assert_eq!(
        pace_rate(WindowKind::Weekly, 0.43 / DAY as f64),
        "≈\u{a0}43% a day"
    );
    assert_eq!(
        pace_rate(WindowKind::Session, 0.001 / HOUR as f64),
        "under 1% an hour"
    );
    assert_eq!(approximate_moment(T + 40 * 60, T), "in ≈\u{a0}40\u{a0}min");
    assert_eq!(
        approximate_moment(T + 3 * HOUR + 1_000, T),
        "in ≈\u{a0}3\u{a0}h"
    );
    let later = approximate_moment(T + 3 * DAY, T);
    assert!(
        ["morning", "afternoon", "evening", "night"]
            .iter()
            .any(|part| later.ends_with(part)),
        "{later}"
    );
}

#[test]
fn a_reading_whose_reset_passed_describes_nothing_now() {
    let history = steady(
        WindowKind::Weekly,
        96,
        600,
        0.004,
        0.5,
        (T + 10 * 60) as i64,
    );
    // Spent, fresh, and reset five minutes ago: not "spent until" a past
    // moment.
    let spent = window(WindowKind::Weekly, 1.0, (T + 10 * 60) as i64);
    let forecast = WindowForecast::new(&spent, T, Some(&history), T + 15 * 60, 20 * 60);
    assert_eq!(forecast.verdict, Verdict::Stale);
    // An old spent reading is not stated either.
    let spent = window(WindowKind::Weekly, 1.0, (T + DAY) as i64);
    let forecast = WindowForecast::new(&spent, T, Some(&history), T + HOUR, 20 * 60);
    assert_eq!(forecast.verdict, Verdict::Stale);
}

fn without_reset(history: &WindowHistory, used: f32) -> WindowForecast {
    let mut window = window(history.kind, used, 0);
    window.resets_at = None;
    WindowForecast::new(&window, T, Some(history), T, 20 * 60)
}

#[test]
fn with_no_reset_known_a_run_out_is_sought_within_one_period() {
    // 0.2% an hour with half left would take ten days; the week resets
    // before.
    let slow = steady(WindowKind::Weekly, 96, 600, 0.002, 0.5, (T + DAY) as i64);
    assert_eq!(
        without_reset(&slow, 0.5).verdict,
        Verdict::LastsUntilReset { resets_at: None }
    );
    // Nothing drawn for days, one long run: idle.
    let flat = steady(WindowKind::Weekly, 96, 600, 0.0, 0.5, (T + DAY) as i64);
    assert_eq!(without_reset(&flat, 0.5).verdict, Verdict::Idle);
    // A run-out inside the period still counts.
    let fast = steady(WindowKind::Weekly, 96, 600, 0.01, 0.5, (T + DAY) as i64);
    let Verdict::RunsOut {
        at,
        resets_at: None,
        ..
    } = without_reset(&fast, 0.5).verdict
    else {
        panic!("{:?}", without_reset(&fast, 0.5).verdict);
    };
    assert!(at.abs_diff(T + 50 * HOUR) < 2 * HOUR, "{at}");
}

#[test]
fn a_pool_names_a_spent_or_risky_account_before_saying_it_lasts() {
    let reset = T + 3 * DAY;
    let slow = steady(WindowKind::Weekly, 96, 600, 0.001, 0.2, reset as i64);
    let lasting = forecast(&slow, 0.2, reset);
    let spent = forecast(&slow, 1.0, reset);
    assert!(matches!(spent.verdict, Verdict::Exhausted { .. }));
    let pool = PoolForecast::new(&[Some(&lasting), Some(&spent)], T, WEEK);
    assert_eq!(
        pool.verdict,
        PoolVerdict::NextSpent {
            account: 1,
            until: Some(reset)
        }
    );
    // Every account spent is not "runs out in a minute".
    let pool = PoolForecast::new(&[Some(&spent), Some(&spent)], T, WEEK);
    assert_eq!(pool.verdict, PoolVerdict::Spent { until: Some(reset) });
    // An account that may run out is named rather than lasting.
    let mut risky = lasting.clone();
    risky.verdict = Verdict::MayRunOut {
        earliest: T + 2 * DAY,
        resets_at: Some(reset),
    };
    let pool = PoolForecast::new(&[Some(&lasting), Some(&risky)], T, WEEK);
    assert_eq!(
        pool.verdict,
        PoolVerdict::NextMayRunOut {
            account: 1,
            earliest: T + 2 * DAY
        }
    );
    assert_eq!(
        PoolForecast::new(&[Some(&lasting), Some(&lasting)], T, WEEK).verdict,
        PoolVerdict::Lasts
    );
    // An account with no forecast yet keeps the pool from claiming it lasts.
    let mut unknown = lasting.clone();
    unknown.verdict = Verdict::Unknown {
        covered: 0,
        needed: 12 * HOUR,
    };
    assert_eq!(
        PoolForecast::new(&[Some(&lasting), Some(&unknown)], T, WEEK).verdict,
        PoolVerdict::Unknown
    );
}

#[test]
fn a_window_named_as_a_second_long_does_not_reset_every_second() {
    let mut reported = window(WindowKind::Session, 0.4, T as i64 + 60);
    reported.span_secs = Some(1);
    let forecast = WindowForecast::new(&reported, T, None, T, HOUR);
    assert_eq!(forecast.period, HOUR);
}
