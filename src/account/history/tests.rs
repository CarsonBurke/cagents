#[cfg(any(feature = "ui", feature = "host"))]
use std::{fs, os::unix::fs::PermissionsExt};

use super::*;
#[cfg(any(feature = "ui", feature = "host"))]
use crate::account::cache::Cache;
use crate::account::{UsageSource, UsageStatus, UsageWindow};

/// A plausible moment, in Unix seconds, far enough from zero that
/// retention never reaches back past the epoch.
const T: u64 = 1_800_000_000;
const WEEK: u64 = 7 * 86_400;

/// Bytes `tests/fixtures/account-history.py` writes for [`golden`]; its
/// own test pins the same, so the seeder and this reader agree on the
/// format.
const GOLDEN: &str = "010108636f6465783a2f6801046140780a02077072696d6172790002356801d08c0102e807c00cc41301f0a802a40da40d000105097365636f6e6461727901065765656b6c790001e807e807845200";

fn golden() -> UsageHistory {
    let window = |kind, label: &str, span_secs, points| WindowHistory {
        kind,
        label: label.into(),
        span_secs,
        points,
    };
    let point = |from, until, used, resets_at| Point {
        from,
        until,
        used,
        resets_at,
    };
    UsageHistory {
        version: VERSION,
        accounts: BTreeMap::from([(
            "codex:/h".into(),
            AccountHistory {
                login: Some("a@x\n".into()),
                windows: BTreeMap::from([
                    (
                        "primary".into(),
                        window(
                            WindowKind::Session,
                            "5h",
                            Some(18_000),
                            vec![
                                point(1_000, 1_600, 2_500, Some(19_000)),
                                point(1_700, 1_700, 0, Some(-3)),
                            ],
                        ),
                    ),
                    (
                        "secondary".into(),
                        window(
                            WindowKind::Weekly,
                            "Weekly",
                            None,
                            vec![point(1_000, 1_000, 10_500, None)],
                        ),
                    ),
                ]),
            },
        )]),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[test]
fn the_format_matches_the_fixture_seeder() {
    let bytes = postcard::to_allocvec(&golden()).unwrap();
    assert_eq!(hex(&bytes), GOLDEN);
    assert_eq!(
        postcard::from_bytes::<UsageHistory>(&bytes).unwrap(),
        golden()
    );
}

fn window(key: &str, kind: WindowKind, used: f32, resets_at: i64) -> UsageWindow {
    UsageWindow {
        key: key.into(),
        kind,
        label: key.into(),
        used,
        resets_at: Some(resets_at),
        span_secs: Some(7 * 86_400),
        binding: false,
    }
}

fn entry(email: &str, at: u64, windows: Vec<UsageWindow>) -> Entry {
    let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", at * 1_000);
    snapshot.detail = None;
    snapshot.source = UsageSource::Live;
    snapshot.windows = windows;
    Entry {
        identity: Some(Identity {
            email: Some(email.into()),
            organization: Some("Org".into()),
            plan: None,
            disputed_by: None,
        }),
        snapshot,
        inventory_observed_at: None,
    }
}

fn weekly(at: u64, used: f32) -> Entry {
    entry(
        "User@Example.com",
        at,
        vec![window(
            "weekly",
            WindowKind::Weekly,
            used,
            (T + 86_400) as i64,
        )],
    )
}

fn points(history: &UsageHistory, key: &str, window: &str) -> Vec<(u64, u64, u32)> {
    history.accounts[key].windows[window]
        .points
        .iter()
        .map(|point| (point.from, point.until, point.used))
        .collect()
}

#[test]
fn equal_readings_extend_a_run_and_a_new_figure_starts_one() {
    let mut history = UsageHistory::default();
    let now = (T + 10_000) * 1_000;
    assert!(history.record("k", &weekly(T, 0.10), now));
    assert!(history.record("k", &weekly(T + 600, 0.1003), now));
    // A reading no later than the last is already accounted for.
    assert!(!history.record("k", &weekly(T + 300, 0.50), now));
    assert!(history.record("k", &weekly(T + 1_200, 0.25), now));
    assert_eq!(
        points(&history, "k", "weekly"),
        [(T, T + 600, 1_000), (T + 1_200, T + 1_200, 2_500)]
    );
    assert_eq!(
        history.accounts["k"].login.as_deref(),
        Some("user@example.com\norg")
    );
    // Past a gap nobody observed, the same figure starts a run of its own.
    assert!(history.record("k", &weekly(T + 1_200 + GAP + 1, 0.25), now));
    assert_eq!(points(&history, "k", "weekly").len(), 3);
}

#[test]
fn a_reset_starts_a_new_run_even_at_the_same_figure() {
    let mut history = UsageHistory::default();
    let now = (T + 10_000) * 1_000;
    history.record("k", &weekly(T, 0.0), now);
    let mut next = weekly(T + 600, 0.0);
    next.snapshot.windows[0].resets_at = Some((T + 8 * 86_400) as i64);
    history.record("k", &next, now);
    assert_eq!(points(&history, "k", "weekly").len(), 2);
}

#[test]
fn another_login_starts_a_new_history_but_naming_the_first_keeps_it() {
    let mut history = UsageHistory::default();
    let now = (T + 10_000) * 1_000;
    let mut unnamed = weekly(T, 0.1);
    unnamed.identity = None;
    history.record("k", &unnamed, now);
    history.record("k", &weekly(T + 600, 0.2), now);
    assert_eq!(points(&history, "k", "weekly").len(), 2);
    let other = entry(
        "other@example.com",
        T + 1_200,
        vec![window("weekly", WindowKind::Weekly, 0.7, T as i64)],
    );
    assert!(history.record("k", &other, now));
    assert_eq!(
        points(&history, "k", "weekly"),
        [(T + 1_200, T + 1_200, 7_000)]
    );
}

#[test]
fn an_absurd_figure_is_kept_capped() {
    let mut history = UsageHistory::default();
    let now = (T + 600) * 1_000;
    history.record("k", &weekly(T, 1e9), now);
    history.record("k", &weekly(T + 60, 2e9), now);
    assert_eq!(points(&history, "k", "weekly"), [(T, T + 60, MAX_USED)]);
}

#[test]
fn unusable_and_future_readings_are_skipped() {
    let mut history = UsageHistory::default();
    let now = T * 1_000;
    let mut reading = weekly(T + 10 * CLOCK_SLACK, 0.1);
    assert!(!history.record("k", &reading, now));
    reading.snapshot.observed_at = T * 1_000;
    reading.snapshot.windows[0].used = f32::NAN;
    reading.identity = None;
    assert!(!history.record("k", &reading, now));
    assert!(history.accounts.is_empty());
}

#[test]
fn a_full_series_merges_its_oldest_runs_but_keeps_gaps_and_resets() {
    let mut series = WindowHistory {
        kind: WindowKind::Weekly,
        label: "Weekly".into(),
        span_secs: None,
        points: Vec::new(),
    };
    // Every reading a new figure; a gap and a reset among the oldest.
    let mut at = T;
    for index in 0..(MAX_POINTS as u32 + 1) {
        at += if index == 10 { GAP + 60 } else { 60 };
        let reset = if index < 20 {
            T as i64
        } else {
            (T + WEEK) as i64
        };
        // Ten ten-thousandths apart, past what counts as the same figure.
        series.record(at, index * 10, Some(reset));
    }
    assert!(series.points.len() <= MAX_POINTS);
    assert_eq!(series.points.last().unwrap().used, MAX_POINTS as u32 * 10);
    for pair in series.points.windows(2) {
        assert!(pair[0].until < pair[1].from);
    }
    let gap = series
        .points
        .windows(2)
        .any(|pair| pair[1].from - pair[0].until > GAP);
    assert!(gap, "the gap survives merging");
    let resets = series
        .points
        .windows(2)
        .filter(|pair| pair[0].resets_at != pair[1].resets_at)
        .count();
    assert_eq!(resets, 1, "no run spans the reset");
}

#[test]
fn merging_keeps_a_fall_the_window_did_not_announce_as_a_reset() {
    let mut series = WindowHistory {
        kind: WindowKind::Other,
        label: "Other".into(),
        span_secs: None,
        points: Vec::new(),
    };
    let mut at = T;
    for index in 0..(MAX_POINTS as u32 + 1) {
        at += 60;
        // Rising, then falling once, early, with no reset ever named.
        let used = if index < 20 {
            5_000 + index * 10
        } else {
            index * 10
        };
        series.record(at, used, None);
    }
    assert!(series.points.len() <= MAX_POINTS);
    let falls = series
        .points
        .windows(2)
        .filter(|pair| pair[1].used < pair[0].used)
        .count();
    assert_eq!(falls, 1, "the fall survives merging");
}

#[test]
fn pruning_forgets_old_runs_future_runs_and_unlisted_accounts() {
    let mut history = UsageHistory::default();
    let now = (T + RETENTION + 5_000) * 1_000;
    history.record("old", &weekly(T, 0.1), now);
    history.record("kept", &weekly(T, 0.1), now);
    history.record("kept", &weekly(T + 5_000, 0.2), now);
    history.record("gone", &weekly(T + 5_000, 0.2), now);
    let keep = BTreeSet::from(["old".to_owned(), "kept".to_owned()]);
    assert!(history.prune(Some(&keep), now));
    assert_eq!(
        history
            .accounts
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["kept"]
    );
    assert_eq!(points(&history, "kept", "weekly").len(), 1);
    assert!(!history.prune(Some(&keep), now));
    // A clock since set back keeps the runs ahead of it, which a read
    // leaves out.
    assert!(!history.prune(None, T * 1_000));
    let mut read = history.clone();
    read.hide_future(T * 1_000);
    assert!(read.accounts.is_empty());
    let mut read = history.clone();
    read.hide_future(now);
    assert_eq!(read, history);
}

#[cfg(any(feature = "ui", feature = "host"))]
#[test]
fn the_file_round_trips_privately_and_a_bad_one_reads_as_empty() {
    let directory = tempfile::tempdir().unwrap();
    let mut history = golden();
    write(directory.path(), &mut history).unwrap();
    let file = path(directory.path());
    assert_eq!(read(&file), golden());
    let mode = fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);

    fs::write(&file, b"\x02garbage").unwrap();
    assert_eq!(read(&file), UsageHistory::default());
    // Sparse: an oversized file costs no memory in a RAM-backed temporary
    // directory.
    fs::File::create(&file)
        .unwrap()
        .set_len(MAX_BYTES + 1)
        .unwrap();
    assert_eq!(read(&file), UsageHistory::default());

    let elsewhere = directory.path().join("elsewhere");
    write(directory.path(), &mut golden()).unwrap();
    fs::rename(&file, &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &file).unwrap();
    assert_eq!(read(&file), UsageHistory::default());
}

#[cfg(any(feature = "ui", feature = "host"))]
fn now_ms() -> u64 {
    crate::chat::now_ms().unwrap()
}

#[cfg(any(feature = "ui", feature = "host"))]
#[test]
fn every_reading_the_cache_accepts_is_recorded() {
    let directory = tempfile::tempdir().unwrap();
    let cache = Cache::at(directory.path());
    let now = now_ms() / 1_000;
    cache.store("claude:/a", weekly(now - 1_200, 0.1)).unwrap();
    cache.store("claude:/a", weekly(now - 600, 0.3)).unwrap();
    // An older reading the cache refuses adds nothing.
    cache.store("claude:/a", weekly(now - 900, 0.9)).unwrap();
    cache.store("codex:/b", weekly(now - 600, 0.5)).unwrap();
    let history = cache.history(now_ms());
    assert_eq!(
        points(&history, "claude:/a", "weekly"),
        [
            (now - 1_200, now - 1_200, 1_000),
            (now - 600, now - 600, 3_000)
        ]
    );
    assert_eq!(points(&history, "codex:/b", "weekly").len(), 1);
}

#[cfg(any(feature = "ui", feature = "host"))]
#[test]
fn a_partial_codex_update_records_each_window_at_its_own_time() {
    let directory = tempfile::tempdir().unwrap();
    let cache = Cache::at(directory.path());
    let now = now_ms() / 1_000;
    let mut reading = entry(
        "user@example.com",
        now - 60,
        vec![
            window("primary", WindowKind::Session, 0.4, (now + 3_600) as i64),
            window("secondary", WindowKind::Weekly, 0.2, (now + 86_400) as i64),
        ],
    );
    reading.snapshot.codex_partial_observations.baseline = Some((now - 3_000) * 1_000);
    reading
        .snapshot
        .codex_partial_observations
        .windows
        .insert("primary".into(), (now - 60) * 1_000);
    cache.store("codex:/c", reading).unwrap();
    let history = cache.history(now_ms());
    assert_eq!(points(&history, "codex:/c", "primary")[0].0, now - 60);
    assert_eq!(points(&history, "codex:/c", "secondary")[0].0, now - 3_000);
}

#[cfg(any(feature = "ui", feature = "host"))]
#[test]
fn a_history_that_cannot_be_written_costs_only_itself() {
    let directory = tempfile::tempdir().unwrap();
    let cache = Cache::at(directory.path());
    fs::create_dir(path(directory.path())).unwrap();
    let now = now_ms() / 1_000;
    cache.store("claude:/a", weekly(now - 60, 0.1)).unwrap();
    assert!(cache.load(now_ms()).contains_key("claude:/a"));
    assert!(cache.history(now_ms()).accounts.is_empty());
}

#[cfg(any(feature = "ui", feature = "host"))]
#[test]
fn a_cache_that_cannot_be_read_takes_no_history_with_it() {
    let directory = tempfile::tempdir().unwrap();
    let cache = Cache::at(directory.path());
    let now = now_ms() / 1_000;
    cache.store("claude:/a", weekly(now - 600, 0.1)).unwrap();
    fs::write(directory.path().join("account-usage.json"), b"{").unwrap();
    cache.store("codex:/b", weekly(now - 60, 0.5)).unwrap();
    let history = cache.history(now_ms());
    assert_eq!(
        history
            .accounts
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["claude:/a", "codex:/b"]
    );
}

#[cfg(any(feature = "ui", feature = "host"))]
#[test]
fn pruning_the_cache_prunes_the_history_with_it() {
    let directory = tempfile::tempdir().unwrap();
    let cache = Cache::at(directory.path());
    let now = now_ms();
    let seconds = now / 1_000;
    cache.store("kept", weekly(seconds - 60, 0.1)).unwrap();
    // Old enough for the cache to forget, young enough for history.
    cache
        .store("removed", weekly(seconds - 8 * 86_400, 0.1))
        .unwrap();
    assert_eq!(cache.history(now).accounts.len(), 2);
    cache
        .prune(&BTreeSet::from(["kept".to_owned()]), now)
        .unwrap();
    assert_eq!(
        cache
            .history(now)
            .accounts
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["kept"]
    );
}
