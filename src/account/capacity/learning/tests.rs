use super::*;
use crate::account::capacity::Behavior;
use crate::account::{
    WindowKind,
    history::Point,
    workload::{Load, Series},
};

/// A plausible moment, in Unix milliseconds, on a whole second.
const T: u64 = 1_800_000_000_000;
const MINUTE: u64 = 60_000;
const HOUR: u64 = 60 * MINUTE;
const PERIOD: u64 = 5 * HOUR;
const STEP: u64 = 5 * MINUTE;

/// A simulated account on a five-hour window, read every five minutes and
/// shown in whole percents, as providers do.
struct Simulated {
    window: WindowHistory,
    workload: Workload,
    series: Series,
    end: u64,
}

impl Simulated {
    fn evidence(&self) -> Evidence {
        window_evidence(
            &self.window,
            &self.workload,
            Some(&self.series),
            Behavior::default().subagent_load,
            self.end,
        )
    }

    fn rate(&self) -> Rate {
        self.evidence().rate(Rate::prior(PERIOD))
    }
}

/// `periods` five-hour periods in which one conversation works from the
/// first hour to `work_hours` later, spending `rate` of the window per hour
/// of work, while use outside cagents spends `background` per hour.
fn simulate(periods: u64, work_hours: f64, rate: f64, background: f64) -> Simulated {
    simulate_late(periods, work_hours, rate, background, 0)
}

/// [`simulate`], with the provider showing use `lag` milliseconds late.
fn simulate_late(periods: u64, work_hours: f64, rate: f64, background: f64, lag: u64) -> Simulated {
    let work_ms = (work_hours * HOUR as f64) as u64;
    let mut window = WindowHistory {
        kind: WindowKind::Session,
        label: "5-hour".into(),
        span_secs: Some(PERIOD / 1_000),
        points: Vec::new(),
    };
    let mut workload = Workload::default();
    let mut series = Series::default();
    let end = T + periods * PERIOD;
    workload.cover(T - HOUR, end);
    let mut worked_before = 0u64;
    for period in 0..periods {
        let start = T + period * PERIOD;
        let resets_at = Some(((start + PERIOD) / 1_000) as i64);
        let (work_from, work_until) = (start + HOUR, start + HOUR + work_ms);
        series.advance(
            start,
            work_from,
            0,
            0,
            None,
            Load {
                working: 1,
                subagents: 0,
            },
        );
        series.advance(work_from, work_until, work_ms, 0, None, Load::default());
        let mut at = start;
        while at < start + PERIOD {
            let shown = at.saturating_sub(lag).max(start);
            let worked = shown.clamp(work_from, work_until) - work_from;
            let spent = rate * worked as f64 / HOUR as f64
                + background * (shown - start) as f64 / HOUR as f64;
            let used = ((spent * 100.0).floor() * 100.0) as u32;
            let seconds = at / 1_000;
            match window.points.last_mut() {
                Some(last) if last.used == used && last.resets_at == resets_at => {
                    last.until = seconds;
                }
                _ => window.points.push(Point {
                    from: seconds,
                    until: seconds,
                    used,
                    resets_at,
                }),
            }
            at += STEP;
        }
        worked_before += work_ms;
    }
    assert_eq!(series.knots.last().unwrap().worked, worked_before);
    Simulated {
        window,
        workload,
        series,
        end,
    }
}

#[test]
fn a_lighter_account_is_learned_from_its_work_and_trusted_more_with_more_of_it() {
    let prior = Rate::prior(PERIOD);
    let true_rate = prior.per_hour / 5.0;
    let day = simulate(5, 2.0, true_rate, 0.0).rate();
    let week = simulate(33, 2.0, true_rate, 0.0).rate();
    assert!(day.per_hour < 0.6 * prior.per_hour, "{day:?}");
    assert!(week.per_hour < day.per_hour, "{week:?} {day:?}");
    // Still shrunk toward the prior, on the side of caution.
    assert!(
        week.per_hour > true_rate && week.per_hour < 1.6 * true_rate,
        "{week:?} against {true_rate}"
    );
    assert!(week.shared_cv < day.shared_cv && day.shared_cv < prior.shared_cv);
    assert!(week.shared_cv >= MIN_SHARED_CV);
    assert_eq!(week.session_cv, prior.session_cv);
}

#[test]
fn a_heavier_account_raises_the_rate_above_the_prior() {
    let prior = Rate::prior(PERIOD);
    let learned = simulate(10, 1.0, prior.per_hour * 3.0, 0.0).rate();
    assert!(learned.per_hour > 1.8 * prior.per_hour, "{learned:?}");
}

#[test]
fn an_hour_of_work_moves_the_prior_only_partway() {
    let prior = Rate::prior(PERIOD);
    let learned = simulate(1, 1.0, prior.per_hour / 10.0, 0.0).rate();
    assert!(learned.per_hour < prior.per_hour, "{learned:?}");
    assert!(learned.per_hour > prior.per_hour / 2.0, "{learned:?}");
}

#[test]
fn use_outside_cagents_is_learned_as_background_not_as_the_rate_of_work() {
    let prior = Rate::prior(PERIOD);
    let true_rate = prior.per_hour / 4.0;
    let background = 0.03;
    let without = simulate(20, 2.0, true_rate, 0.0);
    let with = simulate(20, 2.0, true_rate, background);
    let learned = with.evidence().background_per_hour();
    assert!(
        learned > 0.6 * background && learned < 1.2 * background,
        "{learned}"
    );
    assert!(without.evidence().background_per_hour() < 0.002);
    let (clean, mixed) = (without.rate().per_hour, with.rate().per_hour);
    assert!(
        (mixed - clean).abs() < 0.25 * clean,
        "{mixed} against {clean}"
    );
}

#[test]
fn work_the_provider_shows_late_is_not_taken_for_background() {
    let prior = Rate::prior(PERIOD);
    let prompt = simulate(20, 2.0, prior.per_hour / 4.0, 0.0);
    let late = simulate_late(20, 2.0, prior.per_hour / 4.0, 0.0, 5 * MINUTE);
    assert!(late.evidence().background_per_hour() < 0.002);
    let (prompt, late) = (prompt.rate().per_hour, late.rate().per_hour);
    assert!(
        (late - prompt).abs() < 0.1 * prompt,
        "{late} against {prompt}"
    );
}

#[test]
fn time_nothing_measured_teaches_nothing() {
    let mut simulated = simulate(10, 2.0, 0.01, 0.0);
    simulated.workload.coverage.clear();
    assert_eq!(simulated.evidence(), Evidence::default());
    assert_eq!(simulated.rate(), Rate::prior(PERIOD));
}

#[test]
fn older_evidence_counts_less() {
    let simulated = simulate(10, 2.0, 0.05, 0.0);
    let fresh = simulated.evidence();
    let later = window_evidence(
        &simulated.window,
        &simulated.workload,
        Some(&simulated.series),
        Behavior::default().subagent_load,
        simulated.end + HALF_LIFE_MS as u64,
    );
    assert!((later.work_hours - fresh.work_hours / 2.0).abs() < 1e-6 * fresh.work_hours);
    assert_eq!(later.stretches, fresh.stretches);
}

#[test]
fn evidence_is_keyed_by_account_and_window_and_leaves_out_windows_with_none() {
    let simulated = simulate(4, 2.0, 0.05, 0.0);
    let mut history = UsageHistory::default();
    let account = history.accounts.entry("claude:/h".into()).or_default();
    account
        .windows
        .insert("five_hour".into(), simulated.window.clone());
    let mut lonely = simulated.window.clone();
    lonely.points.truncate(1);
    lonely.points[0].until = lonely.points[0].from;
    account.windows.insert("seven_day".into(), lonely);
    let mut opus = simulated.window.clone();
    opus.kind = WindowKind::Scoped;
    account.windows.insert("seven_day_opus".into(), opus);
    let mut workload = simulated.workload.clone();
    workload
        .accounts
        .insert("claude:/h".into(), simulated.series.clone());
    let learned = evidence(
        &history,
        &workload,
        Behavior::default().subagent_load,
        simulated.end,
    );
    assert_eq!(
        learned["claude:/h"].keys().collect::<Vec<_>>(),
        ["five_hour"]
    );
    assert_eq!(learned["claude:/h"]["five_hour"], simulated.evidence());
}
