use super::*;

/// A plausible moment, in Unix milliseconds.
const T: u64 = 1_800_000_000_000;
const MINUTE: u64 = 60_000;
const HOUR: u64 = 60 * MINUTE;

fn load(working: u16, subagents: u16) -> Load {
    Load { working, subagents }
}

#[test]
fn a_steady_load_moves_one_knot_and_a_change_of_load_adds_one() {
    let mut series = Series::default();
    // Nothing worked yet: nothing to record.
    assert!(!series.advance(T, T + MINUTE, 0, 0, None, Load::default()));
    assert!(series.knots.is_empty());

    // Two conversations start; the stretch before them worked nothing.
    assert!(series.advance(T, T + MINUTE, 30_000, 0, None, load(2, 0)));
    assert_eq!(series.knots.len(), 2);
    assert_eq!(series.knots[0].worked, 0);
    // They keep working: the first steady stretch adds a knot, every later
    // one at the same load moves it.
    for step in 2..=5 {
        series.advance(
            T + (step - 1) * MINUTE,
            T + step * MINUTE,
            2 * MINUTE,
            0,
            Some(load(2, 0)),
            load(2, 0),
        );
    }
    assert_eq!(series.knots.len(), 3);
    let last = *series.knots.last().unwrap();
    assert_eq!(
        (last.at, last.worked),
        (T + 5 * MINUTE, 30_000 + 8 * MINUTE)
    );
    // One stops: a new stretch begins.
    series.advance(T + 5 * MINUTE, T + 6 * MINUTE, 90_000, 0, None, load(1, 0));
    assert_eq!(series.knots.len(), 4);
    // A knot never moves back.
    assert!(!series.advance(T, T + MINUTE, MINUTE, 0, None, load(1, 0)));
}

#[test]
fn the_count_interpolates_between_knots_and_holds_its_load_briefly_past_the_last() {
    let mut series = Series::default();
    series.advance(T, T + HOUR, HOUR, 2 * HOUR, None, load(1, 1));
    let half = 0.5;
    assert_eq!(series.hours_at(T - HOUR, half), 0.0);
    assert!((series.hours_at(T + HOUR / 2, half) - 1.0).abs() < 1e-9);
    assert!((series.hours_at(T + HOUR, half) - 2.0).abs() < 1e-9);
    // Past the last knot, the measured load of one conversation and one
    // subagent holds for at most the hold.
    let held = HOLD_MS as f64 / 3_600_000.0;
    assert!((series.hours_at(T + HOUR + HOLD_MS, half) - (2.0 + 1.5 * held)).abs() < 1e-9);
    assert_eq!(
        series.hours_at(T + 3 * HOUR, half),
        series.hours_at(T + HOUR + HOLD_MS, half)
    );
}

#[test]
fn thinning_keeps_the_series_bounded_and_every_kept_knot_exact() {
    let mut series = Series::default();
    let mut expected = BTreeMap::new();
    for step in 0..(3 * MAX_KNOTS as u64) {
        // Alternate loads so no stretch extends the previous one.
        let working = 1 + (step % 2) as u16;
        series.advance(
            T + step * MINUTE,
            T + (step + 1) * MINUTE,
            u64::from(working) * MINUTE,
            0,
            None,
            load(working, 0),
        );
        expected.insert(T + (step + 1) * MINUTE, series.knots.last().unwrap().worked);
    }
    assert!(series.knots.len() <= MAX_KNOTS);
    assert_eq!(series.knots[0].at, T);
    assert_eq!(
        series.knots.last().unwrap().at,
        T + 3 * MAX_KNOTS as u64 * MINUTE
    );
    for knot in &series.knots[1..] {
        assert_eq!(expected[&knot.at], knot.worked);
    }
    assert!(series.knots.windows(2).all(|pair| pair[0].at < pair[1].at));
}

#[test]
fn coverage_extends_only_where_measuring_was_uninterrupted() {
    let mut workload = Workload::default();
    assert!(workload.cover(T, T + HOUR));
    assert!(workload.cover(T + HOUR, T + 2 * HOUR));
    assert!(!workload.cover(T + HOUR, T + 2 * HOUR));
    // The computer slept: measuring starts again later.
    assert!(workload.cover(T + 3 * HOUR, T + 4 * HOUR));
    assert_eq!(workload.coverage.len(), 2);
    assert!(workload.covers(T + 10 * MINUTE, T + 2 * HOUR));
    assert!(!workload.covers(T + HOUR, T + 3 * HOUR + MINUTE));
    assert!(workload.covers(T + 3 * HOUR, T + 4 * HOUR));
    assert!(!workload.covers(T - MINUTE, T + MINUTE));
    assert!(!workload.covers(T + 4 * HOUR, T + 5 * HOUR));
}

#[test]
fn pruning_forgets_old_work_but_keeps_the_count_known_across_the_cutoff() {
    let mut workload = Workload::default();
    let now = T + RETENTION_MS + 10 * HOUR;
    workload.cover(T, T + HOUR);
    workload.cover(now - HOUR, now);
    let mut busy = Series::default();
    for step in 0..20u64 {
        busy.advance(
            T + step * HOUR,
            T + (step + 1) * HOUR,
            HOUR,
            0,
            None,
            load(1 + (step % 2) as u16, 0),
        );
    }
    busy.advance(now - HOUR, now, HOUR, 0, None, load(1, 0));
    let mut stale = Series::default();
    stale.advance(T, T + HOUR, HOUR, 0, None, Load::default());
    workload.accounts.insert("busy".into(), busy.clone());
    workload.accounts.insert("stale".into(), stale);
    workload.accounts.insert("removed".into(), busy);

    let keep = BTreeSet::from(["busy".to_owned(), "stale".to_owned()]);
    assert!(workload.prune(Some(&keep), now));
    assert_eq!(workload.accounts.keys().collect::<Vec<_>>(), ["busy"]);
    assert_eq!(workload.coverage.len(), 1);
    let kept = &workload.accounts["busy"];
    let cutoff = now - RETENTION_MS;
    assert!(kept.knots[0].at < cutoff);
    assert!(kept.knots[1].at >= cutoff);
    assert!(!workload.prune(Some(&keep), now));
}

#[test]
fn a_read_leaves_out_what_a_clock_since_set_back_stamped() {
    let mut workload = Workload::default();
    workload.cover(T, T + 2 * HOUR);
    let mut series = Series::default();
    series.advance(T, T + 2 * HOUR, HOUR, 0, None, load(1, 0));
    workload.accounts.insert("a".into(), series);
    workload.hide_future(T + HOUR);
    assert_eq!(workload.coverage[0].until, T + HOUR + CLOCK_SLACK);
    assert_eq!(workload.accounts["a"].knots.len(), 1);
}

#[cfg(any(feature = "ui", feature = "host"))]
#[test]
fn the_file_round_trips_and_a_damaged_one_reads_as_empty() {
    let directory = tempfile::tempdir().unwrap();
    let mut workload = Workload::default();
    workload.cover(T, T + HOUR);
    let mut series = Series::default();
    series.advance(T, T + HOUR, HOUR, 0, None, load(1, 0));
    workload.accounts.insert("claude:/h".into(), series);
    write(directory.path(), &mut workload).unwrap();
    assert_eq!(read(&path(directory.path())), workload);
    let mode = std::os::unix::fs::PermissionsExt::mode(
        &std::fs::metadata(path(directory.path()))
            .unwrap()
            .permissions(),
    );
    assert_eq!(mode & 0o777, 0o600);

    std::fs::write(path(directory.path()), b"\x02garbage").unwrap();
    assert_eq!(read(&path(directory.path())), Workload::default());
}

#[test]
fn changes_of_load_within_a_minute_move_the_last_knot_and_keep_counts_exact() {
    let mut series = Series::default();
    series.advance(T, T + 10 * MINUTE, 10 * MINUTE, 0, None, load(1, 0));
    // A change well after the knot before it adds a knot, even with two.
    series.advance(
        T + 10 * MINUTE,
        T + 10 * MINUTE + 20_000,
        20_000,
        0,
        None,
        load(2, 0),
    );
    assert_eq!(series.knots.len(), 3);
    // Another change within a minute of that knot's predecessor moves the
    // last knot instead, and no steady line continues across the merge.
    series.advance(
        T + 10 * MINUTE + 20_000,
        T + 10 * MINUTE + 40_000,
        40_000,
        0,
        Some(load(2, 0)),
        load(1, 0),
    );
    assert_eq!(series.knots.len(), 3);
    let last = *series.knots.last().unwrap();
    assert_eq!(
        (last.at, last.worked),
        (T + 10 * MINUTE + 40_000, 10 * MINUTE + 60_000)
    );
    assert_eq!(series.knots[1].worked, 10 * MINUTE);
    series.advance(
        T + 10 * MINUTE + 40_000,
        T + 12 * MINUTE,
        80_000,
        0,
        Some(load(1, 0)),
        load(1, 0),
    );
    assert_eq!(series.knots.len(), 4);
}

#[test]
fn work_after_an_idle_stretch_starts_where_the_stretch_ended() {
    let mut series = Series::default();
    series.advance(T, T + HOUR, HOUR, 0, None, Load::default());
    // Idle for hours; then a minute of work measured from `since`.
    series.advance(
        T + 5 * HOUR,
        T + 5 * HOUR + MINUTE,
        MINUTE,
        0,
        None,
        load(1, 0),
    );
    assert_eq!(series.hours_at(T + 3 * HOUR, 0.6), 1.0);
    assert_eq!(series.hours_at(T + 5 * HOUR, 0.6), 1.0);
    assert!(series.hours_at(T + 5 * HOUR + MINUTE, 0.6) > 1.0);
}

#[test]
fn a_series_last_measured_working_is_still_forgotten_with_age() {
    let mut workload = Workload::default();
    let mut series = Series::default();
    series.advance(T, T + HOUR, HOUR, 0, None, load(3, 0));
    workload.accounts.insert("a".into(), series);
    assert!(workload.prune(None, T + HOUR + RETENTION_MS + 1));
    assert!(workload.accounts.is_empty());
}

#[test]
fn delegation_is_known_for_each_account_that_worked_and_over_all() {
    let mut workload = Workload::default();
    assert_eq!(workload.delegation(), Delegation::default());
    for (key, worked, delegated) in [("a", HOUR, 8 * HOUR), ("b", 3 * HOUR, 0)] {
        let series = workload.accounts.entry(key.to_owned()).or_default();
        series.advance(T, T + 3 * HOUR, worked, delegated, None, Load::default());
    }
    let delegation = workload.delegation();
    assert_eq!(delegation.on("a"), Some(8.0));
    assert_eq!(delegation.on("b"), Some(0.0));
    assert_eq!(delegation.on("c"), None);
    assert_eq!(delegation.overall, Some(2.0));
}
