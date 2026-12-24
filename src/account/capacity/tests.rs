use std::cmp::Ordering;

use super::*;

const NOW: u64 = 1_000 * 3_600_000;
const MINUTE: u64 = 60_000;
const HOUR: u64 = 60 * MINUTE;
const SESSION_SPAN: u64 = 5 * HOUR;
const WEEK_SPAN: u64 = 7 * 24 * HOUR;

fn window(remaining: f64, reset_in: u64, span: u64) -> Window {
    Window {
        remaining,
        observed_at: NOW,
        reset_ms: Some(NOW + reset_in),
        span_ms: span,
        rate: Rate::prior(span),
        background_per_hour: 0.0,
        weight: if span == WEEK_SPAN {
            1.0
        } else {
            PACING_WEIGHT
        },
    }
}

fn working() -> Session {
    Session {
        working: true,
        began_at: None,
        finished_at: None,
        autonomous: false,
        subagents: 0,
    }
}

fn idle(for_ms: u64) -> Session {
    Session {
        working: false,
        began_at: None,
        finished_at: Some(NOW - for_ms),
        autonomous: false,
        subagents: 0,
    }
}

fn outlook(windows: &[Window], sessions: &[Session]) -> Outlook {
    Outlook::new(
        windows,
        sessions,
        Session::proposed(NOW, false),
        &Behavior::default(),
        NOW,
    )
}

fn best<'a>(candidates: &'a [(&'a str, Outlook)]) -> &'a str {
    candidates
        .iter()
        .max_by(|(_, left), (_, right)| preference(left, right))
        .unwrap()
        .0
}

#[test]
fn moment_matched_gamma_reproduces_the_exponential() {
    // Mean one and variance one is the unit exponential.
    let demand = Demand {
        mean: 1.0,
        variance: 1.0,
    };
    assert!((demand.exceeds(2.0) - (-2f64).exp()).abs() < 1e-9);
    // E[(2 - X)⁺] = 2 - E[min(X, 2)] = 2 - (1 - e⁻²).
    assert!((demand.expected_leftover(2.0) - (1.0 + (-2f64).exp())).abs() < 1e-9);
    // A certain demand is a step.
    let certain = Demand {
        mean: 0.3,
        variance: 0.0,
    };
    assert_eq!(certain.exceeds(0.29), 1.0);
    assert_eq!(certain.exceeds(0.31), 0.0);
    assert!((certain.expected_leftover(0.5) - 0.2).abs() < 1e-12);
    assert_eq!(Demand::NONE.exceeds(0.0), 0.0);
    assert_eq!(Demand::NONE.exceeds(0.1), 0.0);
}

#[test]
fn a_loaded_account_with_most_left_can_be_worse_than_a_nearly_spent_idle_one() {
    // The illustrative accounts: the five-hour window is the one at stake.
    let a = outlook(&[window(0.80, 4 * HOUR, SESSION_SPAN)], &[working(); 6]);
    let b = outlook(&[window(0.35, 45 * MINUTE, SESSION_SPAN)], &[]);
    let c = outlook(&[window(0.15, 5 * MINUTE, SESSION_SPAN)], &[working()]);
    assert!(
        !a.safe(),
        "six agents for four hours outrun 80%: {}",
        a.risk()
    );
    assert!(b.safe(), "{}", b.risk());
    assert!(
        c.safe(),
        "15% five minutes before its reset needs no reserve: {}",
        c.risk()
    );
    let candidates = [("A", a), ("B", b), ("C", c)];
    // B saves the most allowance from expiring: about 45 minutes of work
    // from 35% that would otherwise be lost, against C's five minutes.
    assert_eq!(best(&candidates), "B");
}

/// The least allowance at which an account still counts as safe.
fn reserve(sessions: &[Session], reset_in: u64, span: u64) -> f64 {
    let (mut low, mut high) = (0.0, 10.0);
    for _ in 0..60 {
        let middle = (low + high) / 2.0;
        if outlook(&[window(middle, reset_in, span)], sessions).safe() {
            high = middle;
        } else {
            low = middle;
        }
    }
    high
}

#[test]
fn the_effective_reserve_grows_with_load_and_time_and_shrinks_toward_the_reset() {
    let loads = [0, 1, 3, 6].map(|count| reserve(&vec![working(); count], 3 * HOUR, SESSION_SPAN));
    assert!(loads.windows(2).all(|pair| pair[0] < pair[1]), "{loads:?}");
    let horizons = [5 * MINUTE, 30 * MINUTE, 2 * HOUR, 4 * HOUR]
        .map(|reset_in| reserve(&[working(); 2], reset_in, SESSION_SPAN));
    assert!(
        horizons.windows(2).all(|pair| pair[0] < pair[1]),
        "{horizons:?}"
    );
    // Minutes before its reset an account needs less than a fixed 20% reserve.
    assert!(horizons[0] < 0.2, "{horizons:?}");

    // More uncertainty in the account's rate demands more margin.
    let uncertain = |shared_cv| {
        let mut window = window(0.0, 3 * HOUR, SESSION_SPAN);
        window.rate.shared_cv = shared_cv;
        let (mut low, mut high) = (0.0, 10.0);
        for _ in 0..60 {
            window.remaining = (low + high) / 2.0;
            if outlook(&[window], &[working(); 3]).safe() {
                high = window.remaining;
            } else {
                low = window.remaining;
            }
        }
        high
    };
    assert!(uncertain(0.1) < uncertain(0.6));
}

#[test]
fn a_fresh_reading_removes_only_the_unobserved_spending() {
    let sessions = [working(); 3];
    let fresh = outlook(&[window(0.6, 4 * HOUR, SESSION_SPAN)], &sessions);
    let mut old = window(0.6, 4 * HOUR, SESSION_SPAN);
    old.observed_at = NOW - 90 * MINUTE;
    let old = outlook(&[old], &sessions);
    let (fresh, old) = (&fresh.windows[0], &old.windows[0]);
    // An hour and a half of three agents' work is unaccounted for.
    let unobserved = 3.0 * 1.5 * Rate::prior(SESSION_SPAN).per_hour;
    assert!((old.committed.mean - fresh.committed.mean - unobserved).abs() < 1e-9);
    assert!(old.risk_after > fresh.risk_after);
    // The proposed conversation's own cost doesn't depend on the reading.
    let marginal = |window: &WindowOutlook| window.with_proposed.mean - window.committed.mean;
    assert!((marginal(fresh) - marginal(old)).abs() < 1e-9);
}

#[test]
fn an_idle_chat_releases_its_reservation_gradually() {
    let committed = |sessions: &[Session]| {
        outlook(&[window(1.0, 4 * HOUR, SESSION_SPAN)], sessions).windows[0]
            .committed
            .mean
    };
    let busy = committed(&[working()]);
    let just_idle = committed(&[idle(MINUTE)]);
    let idle_hour = committed(&[idle(HOUR)]);
    let idle_day = committed(&[idle(24 * HOUR)]);
    assert!(busy > just_idle && just_idle > idle_hour && idle_hour > idle_day);
    assert!(idle_day < 1e-6 * busy);
}

#[test]
fn subagents_and_autonomy_raise_a_conversations_reservation() {
    let committed = |session: Session| {
        outlook(&[window(1.0, 4 * HOUR, SESSION_SPAN)], &[session]).windows[0]
            .committed
            .mean
    };
    let alone = committed(working());
    assert!(
        committed(Session {
            subagents: 3,
            ..working()
        }) > alone
    );
    assert!(
        committed(Session {
            autonomous: true,
            ..working()
        }) > alone
    );
}

#[test]
fn among_safe_accounts_perishable_allowance_is_used_first() {
    // Weekly pacing: 30% due to reset tomorrow is at more risk of expiring
    // unused than 90% with six days to go.
    let soon = outlook(&[window(0.30, 24 * HOUR, WEEK_SPAN)], &[]);
    let later = outlook(&[window(0.90, 6 * 24 * HOUR, WEEK_SPAN)], &[]);
    assert!(soon.safe() && later.safe());
    assert_eq!(preference(&soon, &later), Ordering::Greater);

    // Committed work already claims an account's spare allowance: the same
    // reading with agents on it has less left to save.
    let claimed = outlook(&[window(0.30, 24 * HOUR, WEEK_SPAN)], &[working(); 4]);
    assert!(claimed.safe());
    assert!(claimed.windows[0].leftover_before < soon.windows[0].leftover_before);
}

#[test]
fn when_every_account_is_risky_the_fewest_warm_conversations_are_put_at_risk() {
    let spent_quiet = outlook(&[window(0.04, 3 * HOUR, SESSION_SPAN)], &[]);
    let loaded = outlook(&[window(0.20, 3 * HOUR, SESSION_SPAN)], &[working(); 6]);
    assert!(!spent_quiet.safe() && !loaded.safe());
    assert!(spent_quiet.added_disruption() < loaded.added_disruption());
    assert_eq!(preference(&spent_quiet, &loaded), Ordering::Greater);
    // And any safe account beats both.
    let safe = outlook(&[window(0.9, 3 * HOUR, SESSION_SPAN)], &[]);
    assert_eq!(preference(&safe, &spent_quiet), Ordering::Greater);
}

#[test]
fn the_tightest_window_decides_the_risk() {
    let both = outlook(
        &[
            window(0.9, 5 * 24 * HOUR, WEEK_SPAN),
            window(0.05, 4 * HOUR, SESSION_SPAN),
        ],
        &[working()],
    );
    assert!(!both.safe());
    assert_eq!(both.binding().unwrap().remaining, 0.05);
    assert_eq!(both.budget().unwrap().remaining, 0.9);
}

#[test]
fn the_prior_rate_matches_its_anchors() {
    assert!((Rate::prior(SESSION_SPAN).per_hour - 0.25).abs() < 1e-9);
    assert!((Rate::prior(WEEK_SPAN).per_hour - 0.025).abs() < 1e-9);
    let day = Rate::prior(24 * HOUR).per_hour;
    assert!(day < 0.25 && day > 0.025);
}

#[test]
fn only_the_risk_an_account_adds_counts_against_it() {
    let windows = [
        window(1.0, SESSION_SPAN, SESSION_SPAN),
        window(1.0, WEEK_SPAN, WEEK_SPAN),
    ];
    let fresh = Outlook::new(
        &windows,
        &[],
        Session::proposed(NOW, true),
        &Behavior::default(),
        NOW,
    );
    // A long autonomous run can outlast even a full session allowance...
    assert!(fresh.risk() > 0.0);
    // ...but that is the conversation's, not the account's.
    assert!(fresh.avoidable_risk() < 1e-9, "{fresh:?}");
    assert!(fresh.safe());
    // Spending and load still make it risky.
    let mut spent = windows;
    spent[0].remaining = 0.3;
    let spent = Outlook::new(
        &spent,
        &[working(); 2],
        Session::proposed(NOW, true),
        &Behavior::default(),
        NOW,
    );
    assert!(!spent.safe(), "{spent:?}");
    assert_eq!(spent.binding().unwrap().remaining, 0.3);
}

#[test]
fn work_at_its_present_pace_uses_a_window_up_only_before_its_reset() {
    let behavior = Behavior::default();
    let at = |window: Window, sessions: &[Session]| window.used_up_at(sessions, &behavior, NOW);
    // Four hours of one conversation's work spend a whole session.
    let half = window(0.5, 4 * HOUR, SESSION_SPAN);
    let near = |found: Option<u64>, expected: u64| {
        assert!(
            found.is_some_and(|found| found.abs_diff(expected) < MINUTE),
            "{found:?} rather than {expected}"
        );
    };
    near(at(half, &[working()]), NOW + 2 * HOUR);
    near(at(half, &[working(); 2]), NOW + HOUR);
    // Subagents spend as well, each most of what a conversation does.
    let delegating = Session {
        subagents: 5,
        ..working()
    };
    near(at(half, &[delegating]), NOW + HOUR / 2);
    // So does use outside cagents, and work the reading doesn't show yet.
    let shared = Window {
        background_per_hour: half.rate.per_hour,
        ..half
    };
    near(at(shared, &[working()]), NOW + HOUR);
    let read_earlier = Window {
        observed_at: NOW - HOUR,
        ..half
    };
    near(at(read_earlier, &[working()]), NOW + HOUR);

    assert_eq!(at(half, &[]), None);
    assert_eq!(at(half, &[idle(MINUTE)]), None, "nothing is at work");
    let lasts = window(0.5, HOUR, SESSION_SPAN);
    assert_eq!(at(lasts, &[working()]), None, "it is back before then");
    let unknown = Window {
        reset_ms: None,
        ..half
    };
    assert_eq!(at(unknown, &[working()]), None, "no reset to be before");
}
