use cagents::account::{WindowKind, history::Point};

use super::*;
use crate::forecast::{Pace, Verdict};

const T: u64 = 1_800_000_000;
const HOUR: u64 = 3_600;
const DAY: u64 = 24 * HOUR;

fn history(points: &[(u64, u64, f32, u64)]) -> WindowHistory {
    WindowHistory {
        kind: WindowKind::Weekly,
        label: "Weekly".into(),
        span_secs: Some(7 * DAY),
        points: points
            .iter()
            .map(|&(from, until, used, reset)| Point {
                from,
                until,
                used: (used * 10_000.0).round() as u32,
                resets_at: Some(reset as i64),
            })
            .collect(),
    }
}

fn forecast(left: f64, reset: u64, pace: Pace) -> WindowForecast {
    WindowForecast {
        kind: WindowKind::Weekly,
        left,
        observed_at: T,
        resets_at: Some(reset),
        period: 7 * DAY,
        pace,
        verdict: Verdict::LastsUntilReset {
            resets_at: Some(reset),
        },
    }
}

fn close(left: f32, right: f32) -> bool {
    (left - right).abs() < 1e-3
}

#[test]
fn a_reading_holds_toward_the_next_until_a_gap_or_a_reset() {
    let reset = T + HOUR / 2;
    let series = history(&[
        (T - HOUR, T, 0.4, reset),
        (T + 2 * GAP, T + 3 * GAP, 0.1, reset + 7 * DAY),
    ]);
    assert_eq!(left_observed(&series, T - 2 * HOUR), None);
    assert!(close(left_observed(&series, T - HOUR / 2).unwrap(), 0.6));
    assert!(close(left_observed(&series, T + GAP / 2).unwrap(), 0.6));
    assert_eq!(left_observed(&series, T + GAP + 1), None);
    // The window reset while nothing looked: what it held is unknown.
    assert_eq!(left_observed(&series, reset + 60), None);
    // After the latest reading, nothing is known yet.
    assert!(close(left_observed(&series, T + 3 * GAP).unwrap(), 0.9));
    assert_eq!(left_observed(&series, T + 3 * GAP + 60), None);
    // Use beyond the allowance is nothing left, not less than nothing.
    let over = history(&[(T - HOUR, T, 1.2, reset)]);
    assert_eq!(left_observed(&over, T - 60), Some(0.0));
}

#[test]
fn the_pool_counts_an_account_only_once_its_history_began_and_breaks_at_a_gap() {
    let reset = T + 3 * DAY;
    let early = history(&[
        (T - 2 * DAY, T - DAY, 0.2, reset),
        // Unobserved for six hours, then again until now.
        (T - DAY + 6 * HOUR, T, 0.4, reset),
    ]);
    let late = history(&[(T - 12 * HOUR, T, 0.6, reset)]);
    let pace = Pace::Estimated {
        central: 0.1 / DAY as f64,
        slow: 0.05 / DAY as f64,
        fast: 0.2 / DAY as f64,
    };
    let (one, other) = (forecast(0.6, reset, pace), forecast(0.4, reset, pace));
    let members = [
        Member {
            history: Some(&early),
            forecast: &one,
        },
        Member {
            history: Some(&late),
            forecast: &other,
        },
    ];
    let plot = plot(&members, T, 2 * DAY, 2 * DAY);
    let at = |moment: u64| {
        plot.samples
            .iter()
            .min_by_key(|(at, _)| at.abs_diff(moment))
            .map(|(_, sample)| sample.clone())
            .unwrap()
    };
    match at(T - 36 * HOUR) {
        Sample::Observed { left, members } => {
            assert!(close(left, 0.8));
            assert_eq!(members[1], None);
        }
        sample => panic!("{sample:?}"),
    }
    assert_eq!(at(T - DAY + 3 * HOUR), Sample::Unobserved);
    match at(T - 6 * HOUR) {
        Sample::Observed { left, .. } => assert!(close(left, 0.5)),
        sample => panic!("{sample:?}"),
    }
    // Split at the gap, and where the later account's history begins,
    // since the mean is of different accounts on either side.
    let stretches = plot.observed();
    assert_eq!(stretches.len(), 3);
    assert!(stretches[2].first().unwrap().0 >= T - 12 * HOUR);
    assert!(plot.has_history());
    // The projection starts where the line ends, from the same accounts.
    assert_eq!(plot.projected()[0], (T, 0.5));
    assert!(!plot.band().is_empty());
}

#[test]
fn the_projection_refills_on_the_reset_minute() {
    let reset = T + DAY + 1_234;
    let pace = Pace::Rough(0.3 / DAY as f64);
    let member = forecast(0.5, reset, pace);
    let plot = plot(
        &[Member {
            history: None,
            forecast: &member,
        }],
        T,
        3 * DAY,
        3 * DAY,
    );
    let projected = plot.projected();
    // Now is taken at its last whole step, and the projection starts there.
    assert!(plot.now <= T && T - plot.now < 6 * DAY / SAMPLES);
    assert_eq!(projected[0], (plot.now, 0.5));
    let before = projected.iter().find(|(at, _)| *at == reset - 1).unwrap();
    let after = projected.iter().find(|(at, _)| *at == reset).unwrap();
    assert!(close(
        before.1,
        0.5 - 0.3 * (DAY + 1_233) as f32 / DAY as f32
    ));
    assert!(close(after.1, 1.0));
    // A rough pace has no range, and no history leaves nothing observed.
    assert!(plot.band().is_empty());
    assert!(!plot.has_history());
    assert!(projected.len() as u64 <= SAMPLES + 3);
}

#[test]
fn a_member_without_a_pace_leaves_the_pool_unprojected() {
    let reset = T + DAY;
    let known = forecast(0.5, reset, Pace::Rough(0.1 / DAY as f64));
    let mut unknown = forecast(
        0.5,
        reset,
        Pace::Unknown {
            covered: HOUR,
            needed: 12 * HOUR,
        },
    );
    unknown.verdict = Verdict::Unknown {
        covered: HOUR,
        needed: 12 * HOUR,
    };
    let members = [
        Member {
            history: None,
            forecast: &known,
        },
        Member {
            history: None,
            forecast: &unknown,
        },
    ];
    assert!(plot(&members, T, DAY, DAY).projected().is_empty());
}

#[test]
fn the_projection_averages_the_accounts_the_line_ends_with() {
    let reset = T + 3 * DAY;
    let pace = Pace::Rough(0.1 / DAY as f64);
    let observed = history(&[(T - DAY, T, 0.2, reset)]);
    let (one, other) = (forecast(0.8, reset, pace), forecast(0.2, reset, pace));
    let members = [
        Member {
            history: Some(&observed),
            forecast: &one,
        },
        // Linked a moment ago: no history yet.
        Member {
            history: None,
            forecast: &other,
        },
    ];
    let plot = plot(&members, T, 2 * DAY, 2 * DAY);
    assert_eq!(plot.observed().last().unwrap().last(), Some(&(T, 0.8)));
    assert_eq!(plot.projected()[0], (T, 0.8));
}

#[test]
fn a_chart_recomputed_within_a_step_is_the_same_chart() {
    let reset = T + 3 * DAY;
    let pace = Pace::Rough(0.1 / DAY as f64);
    let series = history(&[(T - DAY, T, 0.2, reset)]);
    let member = forecast(0.8, reset, pace);
    let members = [Member {
        history: Some(&series),
        forecast: &member,
    }];
    assert_eq!(
        plot(&members, T, 2 * DAY, 2 * DAY),
        plot(&members, T + 60, 2 * DAY, 2 * DAY)
    );
}

/// Stretches part at a time nothing observed and where the accounts counted
/// change, and the time before anything was observed begins none.
#[test]
fn stretches_part_at_gaps_and_where_the_accounts_counted_change() {
    let observed = |members: Vec<Option<f32>>| Sample::Observed { left: 0.5, members };
    let plot = Plot {
        start: 0,
        now: 70,
        end: 100,
        resets: Vec::new(),
        samples: vec![
            (0, Sample::Unobserved),
            (10, observed(vec![Some(0.5), None])),
            (20, observed(vec![Some(0.5), None])),
            // An account joins: a new stretch, at once.
            (30, observed(vec![Some(0.5), Some(0.5)])),
            (40, Sample::Unobserved),
            (50, Sample::Unobserved),
            (60, observed(vec![Some(0.5), Some(0.5)])),
            (
                80,
                Sample::Projected {
                    left: 0.4,
                    range: None,
                },
            ),
        ],
    };
    assert_eq!(
        plot.observed(),
        vec![vec![(10, 0.5), (20, 0.5)], vec![(30, 0.5)], vec![(60, 0.5)],]
    );
}

/// The span runs past the latest of the members' next resets, so the refill
/// and the start of the next period show, however short the asked span; a
/// reset already passed counts from the next one.
#[test]
fn the_span_runs_through_the_latest_reset() {
    let pace = Pace::Rough(0.1 / DAY as f64);
    let soon = forecast(0.6, T + DAY, pace);
    let late = forecast(0.4, T + 5 * DAY, pace);
    // Reported a period ago: its next reset is a week on.
    let mut stale = forecast(0.4, T - 2 * DAY, pace);
    stale.observed_at = T - 3 * DAY;
    let member = |forecast| Member {
        history: None,
        forecast,
    };
    let plot = super::plot(&[member(&soon), member(&late)], T, 3 * DAY, 3 * DAY);
    assert_eq!(plot.resets, vec![T + DAY, T + 5 * DAY]);
    assert!(plot.end > T + 5 * DAY);
    assert_eq!(plot.end - (T + 5 * DAY), (T + 5 * DAY - plot.start) / 10);
    let projected = plot.projected();
    let at = |moment| projected.iter().find(|(at, _)| *at == moment).unwrap().1;
    // Both refill, and the projection runs on after the last.
    assert!(at(T + DAY) > at(T + DAY - 1));
    assert!(at(T + 5 * DAY) > at(T + 5 * DAY - 1));
    let last = projected.last().unwrap().0;
    assert!(last > T + 5 * DAY && plot.end - last < 6 * DAY / SAMPLES);

    let plot = super::plot(&[member(&stale)], T, 3 * DAY, 3 * DAY);
    assert_eq!(plot.resets, vec![T + 5 * DAY]);
    // Where one account's next reset is the latest, another's second one
    // inside the span is marked too.
    let early = forecast(0.6, T + 6 * HOUR, pace);
    let latest = forecast(0.4, T + 6 * DAY + 23 * HOUR, pace);
    let plot = super::plot(&[member(&early), member(&latest)], T, 7 * DAY, 7 * DAY);
    assert_eq!(
        plot.resets,
        vec![
            T + 6 * HOUR,
            T + 6 * DAY + 23 * HOUR,
            T + 7 * DAY + 6 * HOUR
        ]
    );
    // A reset reported far off does not stretch the chart.
    let far = forecast(0.4, T + 90 * DAY, pace);
    let plot = super::plot(&[member(&far)], T, 3 * DAY, 3 * DAY);
    assert!(plot.resets.is_empty());
    assert_eq!(plot.end, plot.now + 3 * DAY);
    // With no reset known, the span reaches as far ahead as asked.
    let unknown = WindowForecast {
        resets_at: None,
        ..late
    };
    let open = super::plot(&[member(&unknown)], T, 3 * DAY, 3 * DAY);
    assert!(open.resets.is_empty());
    assert_eq!(open.end, open.now + 3 * DAY);
}
