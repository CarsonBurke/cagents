use super::*;
use crate::chat::protocol::saved::{self, Fact, Scope, file_name};
use serde::{Deserialize, Serialize};
use std::{
    cell::Cell,
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::{OpenOptionsExt, symlink},
    path::PathBuf,
    sync::mpsc,
};

const CLAUDE: &str = "4590b66d-d8d1-47f1-87ce-9c3dad11817e";
const AGY: &str = "4590b66d-d8d1-47f1-87ce-9c3dad11817f";
const QUESTION: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SECOND_QUESTION: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Question(String);

impl Fact for Question {
    const KIND: &'static str = QUESTIONS;
    const LABEL: &'static str = "fixture question";

    fn validate_scope(scope: &str) -> Result<(), String> {
        if Provider::Antigravity.valid_scope(scope) {
            Ok(())
        } else {
            Err("Invalid scope".into())
        }
    }

    fn identity(&self) -> String {
        self.0.clone()
    }
}

fn prune(path: &Path, now: SystemTime, budget: Usage) -> io::Result<()> {
    prune_at(path, wall(now), budget).map(drop)
}

fn prune_at(path: &Path, time: PassTime, budget: Usage) -> io::Result<TranscriptPrune> {
    super::prune(path, time, budget, None, || {
        Some((HostedTranscriptSessions::default(), ()))
    })
}

fn wall(wall: SystemTime) -> PassTime {
    PassTime { wall, boot: None }
}

fn stamp_pass(path: &Path, time: &PassTime) {
    let root = data_root(path, false).unwrap();
    let locks = locks(&root).unwrap();
    publish(
        &locks,
        OsStr::new(LAST_PASS),
        &serde_json::to_vec(time).unwrap(),
        true,
    )
    .unwrap();
}

fn stamp_access(fact: &Path, time: SystemTime) {
    private(&fact.parent().unwrap().join(ACCESSED), b"", time);
}

fn private(path: &Path, bytes: &[u8], modified: SystemTime) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .unwrap();
    file.write_all(bytes).unwrap();
    file.set_modified(modified).unwrap();
}

fn legacy(root: &Path, kind: &str, scope: &str, id: &str, modified: SystemTime) -> PathBuf {
    let path = root.join(kind).join(scope).join(file_name(id));
    private(
        &path,
        &serde_json::to_vec(&Question(id.into())).unwrap(),
        modified,
    );
    path
}

fn transcript_file(config: &Path, project: &str) -> PathBuf {
    config
        .join("projects")
        .join(project)
        .join(format!("{CLAUDE}.jsonl"))
}

#[test]
fn an_upgrade_starts_legacy_clocks_even_under_quota_pressure() {
    let data = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    let path = legacy(data.path(), QUESTIONS, QUESTION, "answer", now - MAX_AGE);
    let mode = legacy(
        data.path(),
        "antigravity-permission-modes",
        QUESTION,
        "mode",
        now - MAX_AGE,
    );

    prune(data.path(), now, Usage::default()).unwrap();
    assert!(path.exists());
    let accessed = path.parent().unwrap().join(ACCESSED);
    assert_eq!(fs::metadata(&accessed).unwrap().modified().unwrap(), now);
    prune(data.path(), now + ORPHAN_GRACE, BUDGET).unwrap();
    assert_eq!(
        saved::find::<Question>(data.path(), QUESTION, "answer").unwrap(),
        Some(Question("answer".into()))
    );

    let expiry = now + MAX_AGE;
    stamp_pass(data.path(), &wall(expiry - ORPHAN_GRACE));
    prune(data.path(), expiry, BUDGET).unwrap();
    assert!(!path.exists());
    assert!(mode.exists());
}

#[test]
fn default_claude_projects_keep_legacy_facts_after_their_grace_period() {
    let data = tempfile::tempdir().unwrap();
    let provider = tempfile::tempdir().unwrap();
    let config = provider.path().join(".claude");
    let now = SystemTime::now();
    let old = now - MAX_AGE - ORPHAN_GRACE;
    private(
        &transcript_file(&config, "some-other-project"),
        b"history",
        old,
    );
    let blocked = legacy(data.path(), BLOCKED_CALLS, CLAUDE, "blocked", old);
    let orphan = legacy(data.path(), STOP_MARKERS, AGY, "stop", old);
    stamp_access(&blocked, old);
    stamp_access(&orphan, old);

    super::prune(data.path(), wall(now), BUDGET, Some(&config), || {
        Some((HostedTranscriptSessions::default(), ()))
    })
    .unwrap();
    assert!(blocked.exists());
    assert!(!orphan.exists());
}

#[test]
fn a_persistent_forward_jump_rebases_without_aging_older_records() {
    let data = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    let old = legacy(data.path(), QUESTIONS, QUESTION, "old", now);
    stamp_access(&old, now);
    let upgrading = legacy(
        data.path(),
        QUESTIONS,
        SECOND_QUESTION,
        "legacy",
        now - MAX_AGE,
    );
    stamp_pass(data.path(), &wall(now));
    let future = now + MAX_AGE + CLOCK_JUMP;

    prune(data.path(), future, BUDGET).unwrap();
    let locks = locks(&data_root(data.path(), false).unwrap()).unwrap();
    let anchor = last_pass(&locks).unwrap().unwrap();
    assert_eq!(anchor.trusted.wall, now);
    assert_eq!(anchor.rebased.map(|pass| pass.wall), Some(future));
    assert_eq!(anchor.age_floor, Some(future));
    assert_eq!(
        fs::metadata(upgrading.parent().unwrap().join(ACCESSED))
            .unwrap()
            .modified()
            .unwrap(),
        now
    );

    prune(data.path(), future + ORPHAN_GRACE, BUDGET).unwrap();
    assert!(old.exists() && upgrading.exists());
    let anchor = last_pass(&locks).unwrap().unwrap();
    assert_eq!(anchor.trusted.wall, future + ORPHAN_GRACE);
    assert!(anchor.rebased.is_none());
    assert_eq!(anchor.age_floor, Some(future));
}

#[test]
fn age_cleanup_resumes_after_a_long_power_off_without_pre_boot_writes() {
    let data = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    let off = now - MAX_AGE - 2 * CLOCK_JUMP;
    let old = legacy(data.path(), QUESTIONS, QUESTION, "old", off - MAX_AGE);
    stamp_access(&old, off - MAX_AGE);
    stamp_pass(
        data.path(),
        &PassTime {
            wall: off,
            boot: Some((crate::model::BootId::from("previous"), ORPHAN_GRACE)),
        },
    );
    let back = off + 2 * CLOCK_JUMP;
    let boot = crate::model::BootId::from("current");
    let pass = |elapsed: Duration| PassTime {
        wall: back + elapsed,
        boot: Some((boot.clone(), ORPHAN_GRACE + elapsed)),
    };

    // Nothing corroborates the gap, so age cleanup restarts from this pass.
    prune_at(data.path(), pass(Duration::ZERO), BUDGET).unwrap();
    prune_at(data.path(), pass(ORPHAN_GRACE), BUDGET).unwrap();
    assert!(old.exists());
    prune_at(data.path(), pass(MAX_AGE), BUDGET).unwrap();
    assert!(!old.exists());
}

#[test]
fn a_pre_boot_write_does_not_confirm_a_gap_from_a_rebased_clock() {
    let data = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    // A clock that ran far behind rebased the anchor and dated a record.
    let behind = now - 2 * CLOCK_JUMP - MAX_AGE;
    let dated = legacy(data.path(), QUESTIONS, QUESTION, "dated", behind);
    stamp_access(&dated, behind);
    let pre_boot = legacy(data.path(), QUESTIONS, SECOND_QUESTION, "pre boot", now);
    stamp_access(&pre_boot, now);
    let later = now + ORPHAN_GRACE;
    let root = data_root(data.path(), false).unwrap();
    let locks = locks(&root).unwrap();
    let boot = |name: &str| Some((crate::model::BootId::from(name), ORPHAN_GRACE / 2));
    save_clock_anchor(
        &locks,
        &ClockAnchor {
            trusted: PassTime {
                wall: now - 2 * ORPHAN_GRACE,
                boot: boot("trusted"),
            },
            rebased: Some(PassTime {
                wall: behind,
                boot: boot("behind"),
            }),
            age_floor: Some(behind),
        },
    )
    .unwrap();

    prune_at(
        data.path(),
        PassTime {
            wall: later,
            boot: boot("corrected"),
        },
        BUDGET,
    )
    .unwrap();
    assert!(dated.exists());
    let anchor = last_pass(&locks).unwrap().unwrap();
    assert_eq!(anchor.rebased.map(|pass| pass.wall), Some(later));
    assert_eq!(anchor.age_floor, Some(later));
}

#[test]
fn a_clock_anchor_stays_readable_by_older_daemons() {
    let boot = crate::model::BootId::from("8c5f0a5e-0f6c-4a59-9d3e-7e2c4b1f9a01");
    let time = |wall| PassTime {
        wall,
        boot: Some((
            boot.clone(),
            Duration::new(u64::from(u32::MAX), 999_999_999),
        )),
    };
    let now = SystemTime::now();
    let bytes = serde_json::to_vec(&ClockAnchor {
        trusted: time(now),
        rebased: Some(time(now + MAX_AGE)),
        age_floor: Some(now + MAX_AGE),
    })
    .unwrap();
    assert!(bytes.len() < 512, "{} bytes", bytes.len());
    let older: PassTime = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(older.wall, now);
}

#[test]
fn time_elapsed_on_the_same_boot_confirms_a_long_gap_between_passes() {
    let data = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    let old = legacy(data.path(), QUESTIONS, QUESTION, "old", now);
    stamp_access(&old, now);
    let boot = crate::model::BootId::from("fixture-boot");
    let previous = PassTime {
        wall: now,
        boot: Some((boot.clone(), ORPHAN_GRACE)),
    };
    let jumped = PassTime {
        wall: now + MAX_AGE,
        boot: Some((boot.clone(), 2 * ORPHAN_GRACE)),
    };
    let anchor = ClockAnchor {
        trusted: previous,
        rebased: None,
        age_floor: None,
    };
    assert!(matches!(
        jumped.age_evidence(Some(&anchor)),
        AgeEvidence::Untrusted
    ));
    assert!(matches!(
        wall(now - MAX_AGE).age_evidence(Some(&anchor)),
        AgeEvidence::Untrusted
    ));
    stamp_pass(data.path(), &anchor.trusted);
    prune_at(
        data.path(),
        PassTime {
            wall: now + MAX_AGE,
            boot: Some((boot, ORPHAN_GRACE + MAX_AGE)),
        },
        BUDGET,
    )
    .unwrap();
    assert!(!old.exists());
}

#[test]
fn a_post_boot_write_does_not_validate_a_forward_jump() {
    let data = tempfile::tempdir().unwrap();
    let before = SystemTime::now();
    let old = legacy(data.path(), QUESTIONS, QUESTION, "old", before);
    stamp_access(&old, before);
    stamp_pass(
        data.path(),
        &PassTime {
            wall: before,
            boot: Some((crate::model::BootId::from("previous"), ORPHAN_GRACE)),
        },
    );
    let jumped = before + MAX_AGE + CLOCK_JUMP;
    let fresh = legacy(data.path(), QUESTIONS, SECOND_QUESTION, "new", jumped);
    stamp_access(&fresh, jumped);
    prune_at(
        data.path(),
        PassTime {
            wall: jumped,
            boot: Some((crate::model::BootId::from("current"), ORPHAN_GRACE)),
        },
        BUDGET,
    )
    .unwrap();

    assert!(old.exists() && fresh.exists());
    let locks = locks(&data_root(data.path(), false).unwrap()).unwrap();
    assert_eq!(last_pass(&locks).unwrap().unwrap().trusted.wall, before);
}

#[test]
fn records_from_before_a_rejected_clock_jump_age_only_from_the_jump() {
    let data = tempfile::tempdir().unwrap();
    let jumped = SystemTime::now();
    let trusted = jumped - MAX_AGE - CLOCK_JUMP;
    let old = legacy(data.path(), QUESTIONS, QUESTION, "old", trusted);
    stamp_access(&old, trusted);
    stamp_pass(
        data.path(),
        &PassTime {
            wall: trusted,
            boot: Some((crate::model::BootId::from("trusted"), ORPHAN_GRACE)),
        },
    );
    prune_at(
        data.path(),
        PassTime {
            wall: jumped,
            boot: Some((crate::model::BootId::from("jumped"), ORPHAN_GRACE / 2)),
        },
        BUDGET,
    )
    .unwrap();

    let locks = locks(&data_root(data.path(), false).unwrap()).unwrap();
    let bytes = read_bytes(&locks, OsStr::new(LAST_PASS), 512).unwrap();
    let downgrade: PassTime = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(downgrade.wall, trusted);
    assert_eq!(last_pass(&locks).unwrap().unwrap().age_floor, Some(jumped));
    let recent = legacy(
        data.path(),
        QUESTIONS,
        SECOND_QUESTION,
        "written after jump",
        jumped,
    );
    stamp_access(&recent, jumped);
    prune_at(
        data.path(),
        PassTime {
            wall: jumped + ORPHAN_GRACE,
            boot: Some((crate::model::BootId::from("rebooted"), ORPHAN_GRACE / 2)),
        },
        BUDGET,
    )
    .unwrap();
    assert!(old.exists() && recent.exists());
    assert_eq!(
        last_pass(&locks).unwrap().unwrap().trusted.wall,
        jumped + ORPHAN_GRACE
    );

    // Correcting the clock back rebases again rather than aging from the jump.
    prune_at(
        data.path(),
        PassTime {
            wall: trusted + ORPHAN_GRACE,
            boot: Some((crate::model::BootId::from("rebooted"), ORPHAN_GRACE)),
        },
        BUDGET,
    )
    .unwrap();
    assert!(old.exists() && recent.exists());
    let anchor = last_pass(&locks).unwrap().unwrap();
    assert_eq!(anchor.trusted.wall, jumped + ORPHAN_GRACE);
    assert_eq!(anchor.age_floor, Some(trusted + ORPHAN_GRACE));
}

#[test]
fn a_fresh_pre_boot_file_allows_age_cleanup_after_a_long_gap() {
    let data = tempfile::tempdir().unwrap();
    let recent = SystemTime::now();
    let before = recent - MAX_AGE;
    let old = legacy(data.path(), QUESTIONS, QUESTION, "old", before);
    stamp_access(&old, before);
    let pre_boot = legacy(data.path(), QUESTIONS, SECOND_QUESTION, "pre boot", recent);
    stamp_access(&pre_boot, recent);
    let now = recent + ORPHAN_GRACE;
    let post_boot = legacy(data.path(), QUESTIONS, SECOND_QUESTION, "post boot", now);
    stamp_pass(
        data.path(),
        &PassTime {
            wall: before,
            boot: Some((crate::model::BootId::from("previous"), ORPHAN_GRACE)),
        },
    );
    prune_at(
        data.path(),
        PassTime {
            wall: now,
            boot: Some((crate::model::BootId::from("current"), ORPHAN_GRACE / 2)),
        },
        BUDGET,
    )
    .unwrap();

    assert!(!old.exists());
    assert!(pre_boot.exists() && post_boot.exists());
    let locks = locks(&data_root(data.path(), false).unwrap()).unwrap();
    assert_eq!(last_pass(&locks).unwrap().unwrap().trusted.wall, now);
}

#[test]
fn a_backdated_access_marker_written_on_this_boot_is_not_clock_evidence() {
    let data = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    let before = now - MAX_AGE - ORPHAN_GRACE;
    let old = legacy(data.path(), QUESTIONS, QUESTION, "old", before);
    stamp_access(&old, before);
    let renewed = legacy(data.path(), QUESTIONS, SECOND_QUESTION, "old", before);
    stamp_access(&renewed, now - 2 * ORPHAN_GRACE);
    stamp_pass(
        data.path(),
        &PassTime {
            wall: before,
            boot: Some((crate::model::BootId::from("previous"), ORPHAN_GRACE)),
        },
    );
    prune_at(
        data.path(),
        PassTime {
            wall: now,
            boot: Some((crate::model::BootId::from("current"), ORPHAN_GRACE)),
        },
        BUDGET,
    )
    .unwrap();

    assert!(old.exists());
}

#[test]
fn missing_backing_sessions_expire_after_grace_and_linked_locations_are_ambiguous() {
    let data = tempfile::tempdir().unwrap();
    let provider = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    let config = provider.path().join("claude");
    let transcript = transcript_file(&config, "-my-project");
    private(&transcript, b"provider transcript", now);
    let blocked = legacy(data.path(), BLOCKED_CALLS, CLAUDE, "blocked", now);
    let stop = legacy(data.path(), STOP_MARKERS, CLAUDE, "stopped", now);
    saved::remember_claude(
        data.path(),
        CLAUDE,
        &Source::claude(config.clone(), PathBuf::from("/my/project")),
    );

    let home = provider.path().join("agy");
    let db = home.join("conversations").join(format!("{AGY}.db"));
    private(&db, b"provider database", now);
    let answer = Question("answered".into());
    saved::save(
        data.path(),
        QUESTION,
        &answer,
        Some(&Source::Antigravity {
            home: home.clone(),
            inode: fs::metadata(&home).unwrap().ino(),
            device: Some(fs::metadata(&home).unwrap().dev()),
            session: uuid::Uuid::try_parse(AGY).unwrap(),
        }),
    )
    .unwrap();
    assert_eq!(
        saved::find(data.path(), QUESTION, "answered").unwrap(),
        Some(answer)
    );
    let later = SystemTime::now() + ORPHAN_GRACE;
    let hidden_config = provider.path().join("hidden-claude");
    let hidden_home = provider.path().join("hidden-agy");
    fs::rename(&config, &hidden_config).unwrap();
    fs::rename(&home, &hidden_home).unwrap();
    prune(data.path(), later, BUDGET).unwrap();
    assert!(blocked.exists() && stop.exists());
    assert!(data.path().join(QUESTIONS).join(QUESTION).exists());
    fs::create_dir(&config).unwrap();
    prune(data.path(), later, BUDGET).unwrap();
    assert!(blocked.exists() && stop.exists());
    fs::remove_dir(&config).unwrap();
    fs::rename(hidden_config, config).unwrap();
    fs::rename(hidden_home, home).unwrap();

    fs::remove_file(&transcript).unwrap();
    fs::remove_file(db).unwrap();
    symlink("another-session", &transcript).unwrap();
    prune(data.path(), later, BUDGET).unwrap();
    assert!(blocked.exists() && stop.exists());
    assert!(
        saved::find::<Question>(data.path(), QUESTION, "answered")
            .unwrap()
            .is_none()
    );

    fs::remove_file(&transcript).unwrap();
    prune(data.path(), now, BUDGET).unwrap();
    assert!(blocked.exists() && stop.exists());
    prune(data.path(), later, BUDGET).unwrap();
    assert!(!blocked.exists() && !stop.exists());
}

/// A stopped Codex command is kept with its conversation, and goes once that
/// is gone and nobody has opened it for the whole window.
#[test]
fn stopped_codex_commands_last_as_long_as_their_conversation() {
    let data = tempfile::tempdir().unwrap();
    let provider = tempfile::tempdir().unwrap();
    let home = provider.path().canonicalize().unwrap();
    let name = format!("rollout-2026-12-24T10-00-00-{CLAUDE}.jsonl");
    let rollout = home.join("sessions/2026/12/24").join(&name);
    private(&rollout, b"history", SystemTime::now());
    let stopped = legacy(
        data.path(),
        STOPPED_COMMANDS,
        CLAUDE,
        "call_one",
        SystemTime::now(),
    );
    let scope = Scope::open(data.path(), STOPPED_COMMANDS, CLAUDE, false, libc::LOCK_EX).unwrap();
    saved::remember(&scope.directory, &Source::Codex { home: home.clone() });
    drop(scope);

    let later = SystemTime::now() + MAX_AGE;
    prune(data.path(), later, BUDGET).unwrap();
    assert!(stopped.exists());
    let archived = home.join("archived_sessions").join(&name);
    fs::create_dir(archived.parent().unwrap()).unwrap();
    fs::rename(rollout, &archived).unwrap();
    prune(data.path(), later, BUDGET).unwrap();
    assert!(stopped.exists());

    fs::remove_file(archived).unwrap();
    super::prune(data.path(), wall(later), BUDGET, None, || {
        let mut roster = HostedTranscriptSessions::default();
        roster.include(crate::agent::Provider::Codex, Some(CLAUDE));
        Some((roster, ()))
    })
    .unwrap();
    assert!(stopped.exists(), "its conversation is open");
    prune(data.path(), later, BUDGET).unwrap();
    assert!(!stopped.parent().unwrap().exists());
}

#[test]
fn claude_long_project_keys_require_absence_across_matching_projects() {
    let provider = tempfile::tempdir().unwrap();
    let config = provider.path().join("config");
    let cwd = PathBuf::from(format!("/{}", "a".repeat(220)));
    let project = format!("-{}-hash", "a".repeat(199));
    let actual = transcript_file(&config, &project);
    private(&actual, b"history", SystemTime::now());
    let config = data_root(&config, false).unwrap();
    let presence = || crate::agent::claude::transcript_presence(&config, &cwd, CLAUDE);
    assert_eq!(presence(), TranscriptPresence::Present);
    fs::remove_file(&actual).unwrap();
    assert_eq!(presence(), TranscriptPresence::Missing);
    symlink("missing-provider-file", &actual).unwrap();
    assert_eq!(presence(), TranscriptPresence::Unknown);
    private(
        &transcript_file(config.path(), &format!("-{}-other", "a".repeat(199))),
        b"history",
        SystemTime::now(),
    );
    assert_eq!(presence(), TranscriptPresence::Present);
}

#[test]
fn byte_and_entry_budgets_evict_oldest_conversations_across_kinds() {
    let data = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    let old = now - Duration::from_secs(10);
    let blocked = legacy(data.path(), BLOCKED_CALLS, CLAUDE, "blocked", old);
    let stopped = legacy(data.path(), STOP_MARKERS, CLAUDE, "stopped", now);
    let question = legacy(data.path(), QUESTIONS, QUESTION, "answer", old);

    stamp_access(&blocked, old);
    stamp_access(&stopped, now);
    stamp_access(&question, old);
    // A newer stop keeps Claude's older blocked call with it.
    prune(
        data.path(),
        now,
        Usage {
            bytes: u64::MAX,
            entries: 6,
        },
    )
    .unwrap();
    assert!(blocked.exists() && stopped.exists());
    assert!(!question.exists());

    let large = data
        .path()
        .join(QUESTIONS)
        .join(SECOND_QUESTION)
        .join(file_name("large"));
    private(&large, &vec![b'x'; 64 * 1024], old);
    stamp_access(&large, old);
    prune(
        data.path(),
        now,
        Usage {
            bytes: 32 * 1024,
            entries: u64::MAX,
        },
    )
    .unwrap();
    assert!(blocked.exists() && stopped.exists());
    assert!(!large.exists());
}

#[test]
fn quota_prefers_provider_evidence_before_age() {
    let data = tempfile::tempdir().unwrap();
    let provider = tempfile::tempdir().unwrap();
    let home = provider.path().join("antigravity-cli");
    let now = SystemTime::now();
    let present_id = uuid::Uuid::from_u128(1);
    let missing_id = uuid::Uuid::from_u128(2);
    private(
        &home.join("conversations").join(format!("{present_id}.db")),
        b"history",
        now,
    );
    let metadata = fs::metadata(&home).unwrap();
    let inode = metadata.ino();
    let device = Some(metadata.dev());
    let present = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    let unknown = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
    let missing = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    for (scope, source, seconds_ago) in [
        (
            present,
            Source::Antigravity {
                home: home.clone(),
                inode,
                device,
                session: present_id,
            },
            30,
        ),
        (
            unknown,
            Source::Antigravity {
                home: home.join("unavailable"),
                inode,
                device,
                session: missing_id,
            },
            20,
        ),
        (
            missing,
            Source::Antigravity {
                home: home.clone(),
                inode,
                device,
                session: missing_id,
            },
            0,
        ),
    ] {
        saved::save(
            data.path(),
            scope,
            &Question("answer".into()),
            Some(&source),
        )
        .unwrap();
        for entry in fs::read_dir(data.path().join(QUESTIONS).join(scope)).unwrap() {
            fs::File::open(entry.unwrap().path())
                .unwrap()
                .set_modified(now - Duration::from_secs(seconds_ago))
                .unwrap();
        }
    }
    let absent = legacy(
        data.path(),
        QUESTIONS,
        QUESTION,
        "no source",
        now - Duration::from_secs(10),
    );
    stamp_access(&absent, now - Duration::from_secs(10));

    for (entries, evicted) in [(9, missing), (6, QUESTION), (3, unknown)] {
        prune(
            data.path(),
            now,
            Usage {
                bytes: u64::MAX,
                entries,
            },
        )
        .unwrap();
        assert!(!data.path().join(QUESTIONS).join(evicted).exists());
        assert!(data.path().join(QUESTIONS).join(present).exists());
    }
}

#[test]
fn a_future_mtime_ranks_the_same_as_now() {
    let data = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    let future = legacy(data.path(), QUESTIONS, QUESTION, "future", now + MAX_AGE);
    stamp_access(&future, now);
    let current = legacy(data.path(), QUESTIONS, SECOND_QUESTION, "current", now);
    stamp_access(&current, now);
    prune(
        data.path(),
        now,
        Usage {
            bytes: u64::MAX,
            entries: 3,
        },
    )
    .unwrap();
    // Once their ages tie, the scope name is the deterministic tie breaker.
    assert!(!future.exists());
    assert!(current.exists());
}

#[test]
fn a_reopen_after_inventory_is_seen_under_the_eviction_lock() {
    let data = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    let blocked = legacy(data.path(), BLOCKED_CALLS, CLAUDE, "blocked", now);
    stamp_access(&blocked, now);
    let root = data_root(data.path(), false).unwrap();
    let locks = locks(&root).unwrap();
    let checked = Cell::new(false);

    super::prune(data.path(), wall(now), Usage::default(), None, || {
        if !checked.replace(true) {
            return Some((HostedTranscriptSessions::default(), ()));
        }
        assert!(try_lock(&locks, &lock_name(CLAUDE)).unwrap().is_none());
        Some((
            HostedTranscriptSessions {
                claude: HashSet::from([CLAUDE.into()]),
                ..HostedTranscriptSessions::default()
            },
            (),
        ))
    })
    .unwrap();

    assert!(blocked.exists());
}

#[test]
fn eviction_keeps_registration_excluded_until_the_facts_are_gone() {
    struct Registration<'a>(Option<&'a Path>);
    impl Drop for Registration<'_> {
        fn drop(&mut self) {
            if let Some(fact) = self.0 {
                assert!(!fact.exists());
            }
        }
    }

    let data = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    let blocked = legacy(data.path(), BLOCKED_CALLS, CLAUDE, "blocked", now);
    stamp_access(&blocked, now);
    let checked = Cell::new(false);
    super::prune(data.path(), wall(now), Usage::default(), None, || {
        assert!(blocked.exists());
        let fact = checked.replace(true).then_some(blocked.as_path());
        Some((HostedTranscriptSessions::default(), Registration(fact)))
    })
    .unwrap();

    assert!(!blocked.exists());
}

fn claude_facts(path: &Path, kind: &str, count: usize, now: SystemTime) -> Vec<PathBuf> {
    let facts: Vec<_> = (0..count)
        .map(|index| legacy(path, kind, CLAUDE, &index.to_string(), now))
        .collect();
    let scope = facts[0].parent().unwrap();
    let source = Source::claude(path.join("provider-home"), path.to_owned());
    private(
        &scope.join(SOURCE),
        &serde_json::to_vec(&source).unwrap(),
        now,
    );
    stamp_access(&facts[0], now);
    facts
}

#[test]
fn reopening_between_batches_protects_remaining_facts_in_both_scopes() {
    let data = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    let blocked = claude_facts(data.path(), BLOCKED_CALLS, EVICTION_BATCH * 3 / 2, now);
    let stopped = claude_facts(data.path(), STOP_MARKERS, EVICTION_BATCH / 2, now);
    let calls = Cell::new(0);
    super::prune(data.path(), wall(now), Usage::default(), None, || {
        let call = calls.get();
        calls.set(call + 1);
        let mut roster = HostedTranscriptSessions::default();
        if call >= 2 {
            roster.include(crate::agent::Provider::Claude, Some(CLAUDE));
        }
        Some((roster, ()))
    })
    .unwrap();

    assert_eq!(calls.get(), 3);
    for facts in [&blocked, &stopped] {
        assert_eq!(
            facts.iter().filter(|fact| fact.exists()).count(),
            EVICTION_BATCH / 2
        );
        let scope = facts[0].parent().unwrap();
        assert!(scope.join(SOURCE).is_file());
        assert!(scope.join(ACCESSED).is_file());
    }
}

#[test]
fn a_failed_second_scope_keeps_source_and_access_markers_for_both() {
    let data = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    let blocked = claude_facts(data.path(), BLOCKED_CALLS, 1, now);
    let stopped = claude_facts(data.path(), STOP_MARKERS, 1, now);
    let moved = data.path().join("pending-stop-fact");
    let inventoried = Cell::new(false);
    super::prune(data.path(), wall(now), Usage::default(), None, || {
        if inventoried.replace(true) {
            fs::rename(&stopped[0], &moved).unwrap();
            fs::create_dir(&stopped[0]).unwrap();
        }
        Some((HostedTranscriptSessions::default(), ()))
    })
    .unwrap();

    assert!(!blocked[0].exists());
    fs::remove_dir(&stopped[0]).unwrap();
    fs::rename(moved, &stopped[0]).unwrap();
    for facts in [&blocked, &stopped] {
        let scope = facts[0].parent().unwrap();
        assert!(scope.join(SOURCE).is_file());
        assert!(scope.join(ACCESSED).is_file());
    }
    prune(data.path(), now, Usage::default()).unwrap();
    assert!(!stopped[0].exists());
}

#[test]
fn a_busy_roster_defers_collection_at_either_check() {
    let data = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    let blocked = legacy(data.path(), BLOCKED_CALLS, CLAUDE, "blocked", now);
    stamp_access(&blocked, now);
    for initial_available in [false, true] {
        let available = Cell::new(initial_available);
        let status = super::prune(data.path(), wall(now), Usage::default(), None, || {
            available
                .replace(false)
                .then_some((HostedTranscriptSessions::default(), ()))
        })
        .unwrap();
        assert_eq!(status, TranscriptPrune::Deferred);
        assert!(blocked.exists());
    }
    assert_eq!(
        prune_at(data.path(), wall(now), Usage::default()).unwrap(),
        TranscriptPrune::Complete
    );
    assert!(!blocked.exists());
}

#[test]
fn quota_retries_a_deferred_candidate_before_deleting_newer_facts() {
    let data = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    let old_time = now - ORPHAN_GRACE / 2;
    let old = legacy(data.path(), QUESTIONS, QUESTION, "old", old_time);
    stamp_access(&old, old_time);
    let new = legacy(data.path(), QUESTIONS, SECOND_QUESTION, "new", now);
    stamp_access(&new, now);
    let checks = Cell::new(0);
    let budget = Usage {
        bytes: u64::MAX,
        entries: 3,
    };
    let result = super::prune(data.path(), wall(now), budget, None, || {
        let step = checks.get();
        checks.set(step + 1);
        (step != 1).then_some((HostedTranscriptSessions::default(), ()))
    })
    .unwrap();

    assert_eq!(result, TranscriptPrune::Deferred);
    assert!(old.exists() && new.exists());
    prune(data.path(), now, budget).unwrap();
    assert!(!old.exists() && new.exists());
}

#[test]
fn quota_retries_a_busy_session_lock_before_deleting_newer_facts() {
    let data = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    let earlier = now - ORPHAN_GRACE / 2;
    let old = legacy(data.path(), QUESTIONS, QUESTION, "old", earlier);
    stamp_access(&old, earlier);
    let fresh = legacy(data.path(), QUESTIONS, SECOND_QUESTION, "new", now);
    stamp_access(&fresh, now);
    let root = data_root(data.path(), false).unwrap();
    let locks = locks(&root).unwrap();
    let busy = try_lock(&locks, &lock_name(QUESTION)).unwrap().unwrap();
    let budget = Usage {
        bytes: u64::MAX,
        entries: 3,
    };
    assert_eq!(
        prune_at(data.path(), wall(now), budget).unwrap(),
        TranscriptPrune::Deferred
    );
    assert!(old.exists() && fresh.exists());
    drop(busy);
    prune(data.path(), now, budget).unwrap();
    assert!(!old.exists() && fresh.exists());
}

#[test]
fn another_pass_holding_the_maintenance_lock_defers_collection() {
    let data = tempfile::tempdir().unwrap();
    let root = data_root(data.path(), false).unwrap();
    let locks = locks(&root).unwrap();
    let guard = try_lock(&locks, "maintenance").unwrap().unwrap();
    let now = SystemTime::now();
    assert_eq!(
        super::prune(
            data.path(),
            wall(now),
            BUDGET,
            None,
            || -> Option<(HostedTranscriptSessions, ())> {
                panic!("no roster needed while collection is busy")
            },
        )
        .unwrap(),
        TranscriptPrune::Deferred
    );
    drop(guard);
    assert_eq!(
        prune_at(data.path(), wall(now), BUDGET).unwrap(),
        TranscriptPrune::Complete
    );
}

#[test]
fn collection_skips_locked_conversations_and_revalidates_its_snapshot() {
    let data = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    let blocked = legacy(data.path(), BLOCKED_CALLS, CLAUDE, "blocked", now - MAX_AGE);
    let root = data_root(data.path(), false).unwrap();
    let locks = locks(&root).unwrap();
    let guard = Scope::open(data.path(), BLOCKED_CALLS, CLAUDE, false, libc::LOCK_SH).unwrap();
    prune(data.path(), now, BUDGET).unwrap();
    assert!(blocked.exists());
    drop(guard);

    let mut candidate = Conversation {
        provider: Provider::Claude,
        name: CLAUDE.into(),
        scopes: Vec::new(),
        latest: SystemTime::UNIX_EPOCH,
        usage: Usage::default(),
        has_facts: false,
    };
    let (_, scope) = open_scope(&root, BLOCKED_CALLS, CLAUDE).unwrap();
    inventory(
        &scope,
        BLOCKED_CALLS,
        &mut candidate,
        now,
        &mut AgeEvidence::Trusted,
    )
    .unwrap();
    let stop = legacy(data.path(), STOP_MARKERS, CLAUDE, "stop", now);
    let after_other_kind = candidate
        .evict(&root, &locks, now, || Some((false, ())))
        .unwrap();
    assert!(!after_other_kind.deferred);
    assert_eq!(after_other_kind.removed.entries, 0);
    assert!(blocked.exists() && stop.exists());

    fs::remove_dir_all(stop.parent().unwrap()).unwrap();
    let new = legacy(data.path(), BLOCKED_CALLS, CLAUDE, "new block", now);
    let after_new_fact = candidate
        .evict(&root, &locks, now, || Some((false, ())))
        .unwrap();
    assert!(!after_new_fact.deferred);
    assert_eq!(after_new_fact.removed.entries, 0);
    assert!(blocked.exists() && new.exists());
}

#[test]
fn antigravity_replacement_home_does_not_prove_the_original_session_is_missing() {
    let data = tempfile::tempdir().unwrap();
    let provider = tempfile::tempdir().unwrap();
    let home = provider.path().join("antigravity-cli");
    fs::create_dir(&home).unwrap();
    let metadata = fs::metadata(&home).unwrap();
    let inode = metadata.ino();
    let device = Some(metadata.dev());
    let session = uuid::Uuid::try_parse(AGY).unwrap();
    let source = Source::Antigravity {
        home: home.clone(),
        inode,
        device,
        session,
    };
    saved::save(
        data.path(),
        QUESTION,
        &Question("answer".into()),
        Some(&source),
    )
    .unwrap();
    let now = SystemTime::now();

    fs::rename(&home, provider.path().join("original")).unwrap();
    fs::create_dir(&home).unwrap();
    assert_ne!(fs::metadata(&home).unwrap().ino(), inode);
    let system = Root::open(Path::new("/")).unwrap();
    assert_eq!(
        Provider::Antigravity.source_presence(&system, QUESTION, &source),
        TranscriptPresence::Unknown
    );
    prune(data.path(), now + ORPHAN_GRACE, BUDGET).unwrap();
    assert!(data.path().join(QUESTIONS).join(QUESTION).exists());
    let expiry = now + MAX_AGE;
    stamp_pass(data.path(), &wall(expiry - ORPHAN_GRACE));
    prune(data.path(), expiry, BUDGET).unwrap();
    assert!(!data.path().join(QUESTIONS).join(QUESTION).exists());
}

#[test]
fn an_inode_without_a_matching_device_cannot_prove_absence() {
    let provider = tempfile::tempdir().unwrap();
    let system = Root::open(Path::new("/")).unwrap();
    let home = provider.path();
    let metadata = fs::metadata(home).unwrap();
    let session = uuid::Uuid::try_parse(AGY).unwrap();
    for device in [None, Some(metadata.dev() ^ 1), Some(metadata.dev())] {
        let claude = Source::Claude {
            config: home.into(),
            cwd: "/my/project".into(),
            inode: Some(metadata.ino()),
            device,
        };
        let antigravity = Source::Antigravity {
            home: home.into(),
            inode: metadata.ino(),
            device,
            session,
        };
        for (provider, scope, source, path) in [
            (
                Provider::Claude,
                CLAUDE,
                claude,
                transcript_file(home, "-my-project"),
            ),
            (
                Provider::Antigravity,
                QUESTION,
                antigravity,
                home.join("conversations").join(format!("{session}.db")),
            ),
        ] {
            // With no device, this round trip uses the legacy source format.
            let source = serde_json::from_slice(&serde_json::to_vec(&source).unwrap()).unwrap();
            private(&path, b"history", SystemTime::now());
            assert_eq!(
                provider.source_presence(&system, scope, &source),
                TranscriptPresence::Present
            );
            fs::remove_file(path).unwrap();
            let expected = if device == Some(metadata.dev()) {
                TranscriptPresence::Missing
            } else {
                TranscriptPresence::Unknown
            };
            assert_eq!(provider.source_presence(&system, scope, &source), expected);
        }
    }
}

#[test]
fn age_and_quota_skip_hosted_conversations_for_both_providers() {
    use crate::agent::Provider as AgentProvider;

    let data = tempfile::tempdir().unwrap();
    let provider_home = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    let old = now - MAX_AGE;
    let blocked = legacy(data.path(), BLOCKED_CALLS, CLAUDE, "blocked", old);
    let stop = legacy(data.path(), STOP_MARKERS, CLAUDE, "stop", old);
    let metadata = fs::metadata(provider_home.path()).unwrap();
    for (scope, session) in [(QUESTION, AGY), (SECOND_QUESTION, CLAUDE)] {
        saved::save(
            data.path(),
            scope,
            &Question("answer".into()),
            Some(&Source::Antigravity {
                home: provider_home.path().into(),
                inode: metadata.ino(),
                device: Some(metadata.dev()),
                session: uuid::Uuid::try_parse(session).unwrap(),
            }),
        )
        .unwrap();
    }
    let question = data.path().join(QUESTIONS).join(QUESTION);
    let closed = data.path().join(QUESTIONS).join(SECOND_QUESTION);
    stamp_access(&blocked, old);
    stamp_access(&stop, old);
    super::prune(data.path(), wall(now), Usage::default(), None, || {
        let mut roster = HostedTranscriptSessions::default();
        roster.include(AgentProvider::Claude, Some(CLAUDE));
        roster.include(AgentProvider::Antigravity, Some(AGY));
        Some((roster, ()))
    })
    .unwrap();

    assert!(blocked.exists() && stop.exists() && question.exists());
    assert!(!closed.exists());
}

#[test]
fn antigravity_collection_keeps_pinned_legacy_scopes_and_reclaims_unrelated_facts() {
    use crate::chat::protocol::AntigravityTranscriptHome;

    let data = tempfile::tempdir().unwrap();
    let parent = tempfile::tempdir().unwrap();
    let home = parent.path().join("antigravity-cli");
    fs::create_dir(&home).unwrap();
    let pinned = AntigravityTranscriptHome::fixture(&home);
    fs::rename(&home, parent.path().join("original")).unwrap();
    fs::create_dir(&home).unwrap();
    let replacement = AntigravityTranscriptHome::fixture(&home);

    let now = SystemTime::now();
    let launch = legacy(
        data.path(),
        QUESTIONS,
        &pinned.scope(AGY).unwrap(),
        "launch",
        now,
    );
    let current = legacy(
        data.path(),
        QUESTIONS,
        &pinned.scope(CLAUDE).unwrap(),
        "current",
        now,
    );
    let other = legacy(
        data.path(),
        QUESTIONS,
        &replacement.scope(CLAUDE).unwrap(),
        "other",
        now,
    );
    for fact in [&launch, &current, &other] {
        stamp_access(fact, now);
    }

    super::prune(data.path(), wall(now), Usage::default(), None, || {
        let mut roster = HostedTranscriptSessions::default();
        roster.include_antigravity(None, None, Some(&pinned));
        Some((roster, ()))
    })
    .unwrap();
    assert!(launch.exists() && current.exists() && other.exists());

    super::prune(data.path(), wall(now), Usage::default(), None, || {
        let mut roster = HostedTranscriptSessions::default();
        roster.include_antigravity(Some(AGY), Some(CLAUDE), Some(&pinned));
        Some((roster, ()))
    })
    .unwrap();

    assert!(launch.exists());
    assert!(current.exists());
    assert!(
        !other.exists(),
        "an unrelated legacy scope should be reclaimable"
    );
}

#[test]
fn antigravity_reopen_cannot_lose_a_source_less_scope_to_a_stale_home_hash() {
    let data = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    let question = legacy(data.path(), QUESTIONS, QUESTION, "answer", now);
    stamp_access(&question, now);
    let inventoried = Cell::new(false);
    super::prune(data.path(), wall(now), Usage::default(), None, || {
        let mut roster = HostedTranscriptSessions::default();
        if inventoried.replace(true) {
            roster.include(crate::agent::Provider::Antigravity, Some(AGY));
        }
        Some((roster, ()))
    })
    .unwrap();
    assert!(question.exists());
    prune(data.path(), now, Usage::default()).unwrap();
    assert!(!question.exists());
}

#[derive(Serialize, Deserialize)]
#[serde(transparent)]
struct PausedQuestion {
    answer: String,
    #[serde(skip)]
    pause: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
}

impl Fact for PausedQuestion {
    const KIND: &'static str = QUESTIONS;
    const LABEL: &'static str = "fixture question";

    fn validate_scope(scope: &str) -> Result<(), String> {
        Question::validate_scope(scope)
    }

    fn identity(&self) -> String {
        if let Some((locked, proceed)) = &self.pause {
            locked.send(()).unwrap();
            proceed
                .recv_timeout(crate::test_timing::EVENTUALLY)
                .unwrap();
        }
        self.answer.clone()
    }
}

#[test]
fn a_concurrent_save_defers_eviction_and_invalidates_the_old_inventory() {
    let data = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    let old = legacy(data.path(), QUESTIONS, QUESTION, "old", now - MAX_AGE);
    let root = data_root(data.path(), false).unwrap();
    let locks = locks(&root).unwrap();
    let (_, scope) = open_scope(&root, QUESTIONS, QUESTION).unwrap();
    let mut candidate = Conversation {
        provider: Provider::Antigravity,
        name: QUESTION.into(),
        scopes: Vec::new(),
        latest: SystemTime::UNIX_EPOCH,
        usage: Usage::default(),
        has_facts: false,
    };
    inventory(
        &scope,
        QUESTIONS,
        &mut candidate,
        now,
        &mut AgeEvidence::Trusted,
    )
    .unwrap();

    std::thread::scope(|thread| {
        let (locked, lock_observed) = mpsc::channel();
        let (proceed, resumed) = mpsc::channel();
        let path = data.path();
        let writer = thread.spawn(move || {
            saved::save(
                path,
                QUESTION,
                &PausedQuestion {
                    answer: "new".into(),
                    pause: Some((locked, resumed)),
                },
                None,
            )
        });
        lock_observed
            .recv_timeout(crate::test_timing::EVENTUALLY)
            .unwrap();
        let during_write = candidate.evict(&root, &locks, now, || Some((false, ())));
        proceed.send(()).unwrap();
        writer.join().unwrap().unwrap();
        let during_write = during_write.unwrap();
        assert!(during_write.deferred);
        assert_eq!(during_write.removed.entries, 0);
    });
    let stale = candidate
        .evict(&root, &locks, now, || Some((false, ())))
        .unwrap();
    assert!(!stale.deferred);
    assert_eq!(stale.removed.entries, 0);
    assert!(old.exists());
    assert_eq!(
        saved::find::<Question>(data.path(), QUESTION, "new").unwrap(),
        Some(Question("new".into()))
    );
}

#[test]
fn collection_cannot_follow_links_or_touch_another_instance() {
    let parent = tempfile::tempdir().unwrap();
    let instance = parent.path().join("primary");
    let sibling = parent.path().join("development");
    let now = SystemTime::now();
    let other = legacy(&sibling, BLOCKED_CALLS, CLAUDE, "other", now - MAX_AGE);
    let nested = legacy(&instance, QUESTIONS, SECOND_QUESTION, "own", now - MAX_AGE);
    let scope = nested.parent().unwrap();
    stamp_access(&nested, now - MAX_AGE);
    symlink(
        other.parent().unwrap(),
        instance.join(QUESTIONS).join(QUESTION),
    )
    .unwrap();
    symlink(sibling.join(BLOCKED_CALLS), instance.join(BLOCKED_CALLS)).unwrap();
    symlink(&other, scope.join(file_name("linked"))).unwrap();
    fs::hard_link(&other, scope.join(file_name("hard link"))).unwrap();
    let unknown = scope.join("unknown");
    private(&unknown, b"unmanaged", now - MAX_AGE);

    prune(&instance, now, BUDGET).unwrap();
    assert!(!nested.exists());
    assert_eq!(fs::read(&unknown).unwrap(), b"unmanaged");
    assert!(scope.join(file_name("linked")).is_symlink());
    assert!(scope.join(file_name("hard link")).exists());
    assert!(other.exists());

    let alias = parent.path().join("alias");
    symlink(&sibling, &alias).unwrap();
    assert!(prune(&alias, now, BUDGET).is_err());
    assert!(prune(&alias.join("child"), now, BUDGET).is_err());
    assert!(other.exists());
}

#[test]
fn collecting_abandoned_temporary_files_does_not_renew_old_facts() {
    let data = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    let fact = legacy(data.path(), QUESTIONS, QUESTION, "answer", now - MAX_AGE);
    stamp_access(&fact, now - MAX_AGE);
    let temp = fact.parent().unwrap().join(".tmpABC123");
    private(&temp, b"unfinished legacy publication", now);
    prune(data.path(), now, BUDGET).unwrap();
    assert!(fact.exists() && temp.exists());
    prune(data.path(), now + ORPHAN_GRACE, BUDGET).unwrap();
    assert!(!fact.exists() && !temp.exists());
}

#[test]
fn exclusive_publication_fallback_preserves_an_existing_fact() {
    let data = tempfile::tempdir().unwrap();
    let directory = data_root(data.path(), false).unwrap();
    let existing = OsStr::new("existing");
    let pending = OsStr::new("pending");
    let now = SystemTime::now();
    private(&data.path().join(existing), b"original", now);
    private(&data.path().join(pending), b"complete replacement", now);
    assert_eq!(
        saved::link_new(&directory, pending, existing)
            .unwrap_err()
            .kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(fs::read(data.path().join(existing)).unwrap(), b"original");
    let installed = OsStr::new("installed");
    saved::link_new(&directory, pending, installed).unwrap();
    fs_safety::unlink_within(&directory, pending).unwrap();
    assert_eq!(
        fs::read(data.path().join(installed)).unwrap(),
        b"complete replacement"
    );
}
