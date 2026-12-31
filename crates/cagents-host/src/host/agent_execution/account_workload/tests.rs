use super::*;

const T: u64 = 1_800_000_000_000;
const TICK_MS: u64 = 15_000;
const KEY: &str = "claude:/home/a";

fn on(id: TerminalId, working: bool) -> Observation {
    Observation {
        id,
        account: Resolved::Account(KEY.into()),
        working,
        subagents: 0,
        finished_at: None,
    }
}

/// Samples every tick from `from` through `until`, writing whenever due.
fn run(
    sampler: &mut Sampler,
    workload: &mut Workload,
    from: u64,
    until: u64,
    observe: impl Fn(u64) -> Vec<Observation>,
) {
    let mut at = from;
    while at <= until {
        sampler.observe(at, observe(at));
        if sampler.due(at) {
            sampler.flush(workload);
        }
        at += TICK_MS;
    }
}

fn worked(workload: &Workload) -> u64 {
    workload.accounts[KEY].knots.last().unwrap().worked
}

#[test]
fn working_time_is_integrated_between_samples() {
    let (a, b) = (TerminalId::new(), TerminalId::new());
    let mut sampler = Sampler::default();
    let mut workload = Workload::default();
    sampler.observe(T, vec![on(a, true)]);
    assert!(sampler.due(T));
    sampler.flush(&mut workload);
    // Working at both samples: the whole step.
    sampler.observe(T + TICK_MS, vec![on(a, true)]);
    // Finished five seconds into the next step, and said when.
    sampler.observe(
        T + 2 * TICK_MS,
        vec![Observation {
            finished_at: Some(T + TICK_MS + 5_000),
            ..on(a, false)
        }],
    );
    // Another started some time within the next: half of it.
    sampler.observe(T + 3 * TICK_MS, vec![on(a, false), on(b, true)]);
    // It went away without saying when it stopped: half again.
    sampler.observe(T + 4 * TICK_MS, vec![on(a, false)]);
    assert!(sampler.flush(&mut workload));
    assert_eq!(worked(&workload), TICK_MS + 5_000 + TICK_MS);
    assert!(workload.covers(T, T + 4 * TICK_MS));
    assert!(workload.accounts[KEY].load.is_idle());
}

#[test]
fn writes_follow_heartbeats_rather_than_every_load_change() {
    let a = TerminalId::new();
    let mut sampler = Sampler::default();
    let mut workload = Workload::default();
    // Idle on startup: no immediate boot write, only the idle heartbeat.
    sampler.observe(T, vec![on(a, false)]);
    assert!(!sampler.due(T));
    sampler.observe(T + TICK_MS, vec![on(a, false)]);
    assert!(!sampler.due(T + TICK_MS));
    assert!(sampler.due(T + workload::IDLE_HEARTBEAT_MS));
    sampler.flush(&mut workload);

    // A conversation starts after an earlier write: staged in memory rather
    // than rewriting the whole file every 30 s, then flushed at HEARTBEAT_MS.
    let mut at = T + 2 * TICK_MS;
    sampler.observe(at, vec![on(a, true)]);
    assert!(!sampler.due(at));
    while at < T + TICK_MS + HEARTBEAT_MS {
        at += TICK_MS;
        sampler.observe(at, vec![on(a, true)]);
    }
    assert!(sampler.due(at));
    sampler.flush(&mut workload);
    assert!(!sampler.has_unflushed());
}

#[test]
fn churning_load_writes_at_heartbeat_cadence_without_losing_knot_fidelity() {
    let (a, b) = (TerminalId::new(), TerminalId::new());
    let mut sampler = Sampler::default();
    let mut workload = Workload::default();
    let hour = 3_600_000;
    let mut flushes = 0usize;
    let mut at = T;
    let mut tick = 0u64;
    while at <= T + hour {
        // Alternate active load every 15 s (the worst case that previously
        // triggered a full file rewrite every 30 s -> 121 writes/hour).
        let obs = match tick % 3 {
            0 => vec![on(a, true), on(b, false)],
            1 => vec![on(a, true), on(b, true)],
            _ => vec![on(a, false), on(b, true)],
        };
        sampler.observe(at, obs);
        if sampler.due(at) {
            sampler.flush(&mut workload);
            flushes += 1;
        }
        at += TICK_MS;
        tick += 1;
    }
    if sampler.has_unflushed() {
        sampler.flush(&mut workload);
        flushes += 1;
    }
    // 1 initial active write + 20 3-minute heartbeats (vs 121 writes/hr before).
    assert!(
        flushes <= 22,
        "expected <= 22 writes over 1 h of churning load, got {flushes}"
    );
    let series = &workload.accounts[KEY];
    // Intermediate per-minute knots were staged in memory and preserved.
    assert!(
        series.knots.len() >= 30,
        "expected per-minute knots preserved across 3-min flushes, got {}",
        series.knots.len()
    );
    assert!(workload.covers(T, T + hour));
    // Average active load across the 3-tick cycle is (1 + 2 + 1) / 3 = 4/3.
    let measured = series.hours_at(T + hour, 0.6);
    assert!(
        (measured - 4.0 / 3.0).abs() < 0.05,
        "expected ~1.333 conversation-hours, got {measured}"
    );
}

#[test]
fn a_long_steady_stretch_costs_one_knot() {
    let a = TerminalId::new();
    let mut sampler = Sampler::default();
    let mut workload = Workload::default();
    let hour = 3_600_000;
    run(&mut sampler, &mut workload, T, T + hour, |_| {
        vec![on(a, true)]
    });
    let series = &workload.accounts[KEY];
    assert!(series.knots.len() <= 3, "{:?}", series.knots);
    let measured = series.hours_at(T + hour, 0.6);
    assert!((measured - 1.0).abs() < 0.01, "{measured}");
}

#[test]
fn an_interruption_counts_nothing_and_starts_coverage_again() {
    let a = TerminalId::new();
    let mut sampler = Sampler::default();
    let mut workload = Workload::default();
    let until = T + HEARTBEAT_MS + 2 * TICK_MS;
    run(&mut sampler, &mut workload, T, until, |_| vec![on(a, true)]);
    let before = worked(&workload);
    let paused = workload.accounts[KEY].knots.last().unwrap().at;
    let measured = workload.accounts[KEY].hours_at(paused, 0.6);
    let resumed = until + 3_600_000;
    sampler.observe(resumed, vec![on(a, true)]);
    sampler.flush(&mut workload);
    // Only what was measured before it, never the hour away.
    assert!(worked(&workload) - before <= 2 * TICK_MS);
    assert_eq!(workload.coverage.len(), 2);
    assert!(!workload.covers(until + TICK_MS, resumed));
    // The work before the pause stays where it was measured, rather than
    // being spread across the time away.
    assert_eq!(workload.accounts[KEY].hours_at(paused, 0.6), measured);
}

#[test]
fn staged_overflow_across_interruption_preserves_coverage_gap() {
    let a = TerminalId::new();
    let mut sampler = Sampler::default();
    let mut workload = Workload::default();
    let mut at = T;
    // Fill `MAX_STAGED` intervals without flushing (e.g. repeated disk write
    // errors), then trigger an interruption gap and another staged interval.
    sampler.observe(at, vec![on(a, true)]);
    sampler.flush(&mut workload);
    for step in 1..=(MAX_STAGED as u64 + 2) {
        // Alternate load every minute so each minute stages an interval.
        for tick in 1..=4u64 {
            at += TICK_MS;
            let working = if tick == 4 { step % 2 == 0 } else { true };
            sampler.observe(at, vec![on(a, working)]);
        }
    }
    let before_gap = at;
    let after_gap = before_gap + 3_600_000;
    sampler.observe(after_gap, vec![on(a, true)]);
    sampler.observe(after_gap + TICK_MS, vec![on(a, true)]);
    let after_second_gap = after_gap + TICK_MS + 3_600_000;
    sampler.observe(after_second_gap, vec![on(a, true)]);
    sampler.flush(&mut workload);

    assert!(!workload.covers(before_gap + TICK_MS, after_gap));
    assert!(!workload.covers(after_gap + 2 * TICK_MS, after_second_gap));
}

#[test]
fn conversations_without_an_account_count_for_none_and_unknown_ones_are_looked_up_again() {
    let (keyless, unread) = (TerminalId::new(), TerminalId::new());
    let mut sampler = Sampler::default();
    let mut workload = Workload::default();
    let observations = |_| {
        vec![
            Observation {
                account: Resolved::None,
                ..on(keyless, true)
            },
            Observation {
                account: Resolved::Unknown,
                ..on(unread, true)
            },
        ]
    };
    run(
        &mut sampler,
        &mut workload,
        T,
        T + 10 * TICK_MS,
        observations,
    );
    assert!(workload.accounts.is_empty());
    assert_eq!(sampler.known_account(keyless), Some(Resolved::None));
    assert_eq!(sampler.known_account(unread), None);
}

#[test]
fn routing_decisions_are_written_in_batches_and_when_stopping() {
    let decision = |at| Decision {
        at,
        autonomous: false,
        accounts: Vec::new(),
    };
    let mut queue = Decisions::default();
    assert!(queue.take_due(T, true).is_empty());
    queue.push(decision(T));
    // Not yet due: one decision, briefly waiting.
    assert!(queue.take_due(T + TICK_MS, false).is_empty());
    assert_eq!(queue.take_due(T + TICK_MS, true).len(), 1);
    // Due once the oldest has waited long enough.
    queue.push(decision(T));
    queue.push(decision(T + DECISIONS_FLUSH_MS));
    assert_eq!(queue.take_due(T + DECISIONS_FLUSH_MS, false).len(), 2);
    // Or once there are enough of them.
    for _ in 0..DECISIONS_BATCH {
        queue.push(decision(T));
    }
    assert_eq!(queue.take_due(T, false).len(), DECISIONS_BATCH);
    // Nothing writing them keeps the newest.
    for index in 0..2 * MAX_QUEUED_DECISIONS as u64 {
        queue.push(decision(T + index));
    }
    let kept = queue.take_due(T, true);
    assert_eq!(kept.len(), MAX_QUEUED_DECISIONS);
    assert_eq!(kept[0].at, T + MAX_QUEUED_DECISIONS as u64);
}
