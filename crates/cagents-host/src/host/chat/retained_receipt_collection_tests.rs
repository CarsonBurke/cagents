//! The runtime collector releases the final transcripts of exactly the actors
//! whose retirement the daemon committed and whose receipts prove it, across
//! every page of the actor census. No helper or provider runs: each actor's
//! receipts are published by the writers a helper uses, over processes that
//! have ended or, where a stage needs one, the test process itself.
use super::*;
use crate::{
    chat::runtime::retained_receipt_fixture::{self as fixture, Stage},
    process::{CancellationToken, CommandSpec, ProcessExecutor, SystemProcessExecutor},
};
use std::{fs, path::PathBuf};

/// Where an actor stands with the daemon and its receipts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Case {
    /// Committed retirement and verified receipts: the only case compacted.
    Retired,
    /// Verified receipts whose retirement the daemon has not committed.
    Uncommitted,
    /// Committed, while the helper is still running.
    Running,
    /// Committed; the helper ended but its provider may still run.
    ExitedUnproved,
    /// Committed; both ended, but the helper's discovery is still published.
    DiscoveryPending,
    /// Committed and compacted by an earlier pass.
    Compacted,
    /// Verified receipts whose committed retirement row cannot be read.
    Unreadable,
}

const INELIGIBLE: [Case; 6] = [
    Case::Uncommitted,
    Case::Running,
    Case::ExitedUnproved,
    Case::DiscoveryPending,
    Case::Compacted,
    Case::Unreadable,
];

/// The census in actor order, which is the order it is paged in 128s.
///
/// Pages one and two interleave ineligible actors with retired ones, and a
/// retired actor sits on each side of their boundary, so a page that drops its
/// first or last row leaves a retired actor uncompacted. Page three holds no
/// retired actor at all, and page four is a partial page that starts with one,
/// so a pass that stops at an empty page, or skips the row after one, falls
/// short of all 300.
fn census() -> Vec<Case> {
    let mut ineligible = INELIGIBLE.iter().copied().cycle();
    let mut cases = (0..256)
        .map(|row| match row % 4 {
            1 => ineligible.next().unwrap(),
            _ => Case::Retired,
        })
        .collect::<Vec<_>>();
    cases.extend((0..128).map(|_| ineligible.next().unwrap()));
    let retired = cases.iter().filter(|case| **case == Case::Retired).count();
    cases.extend(std::iter::repeat_n(Case::Retired, 300 - retired));
    cases
}

fn reaped_process() -> crate::daemon::holder_registry::Process {
    let mut child = std::process::Command::new("/bin/cat")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let identity = crate::daemon::holder_registry::Process::read(child.id() as i32).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    identity
}

const ROOT: &str = "CAGENTS_RECEIPT_COLLECTION_FIXTURE";

/// The fixture root inside the isolated process that runs the calling test's
/// body, or `None` in the parent after that process passed. The receipts live
/// in the runtime directory and the reader must hold the daemon lease, so the
/// body runs in a process of its own.
fn isolated_root() -> Option<PathBuf> {
    if let Some(root) = std::env::var_os(ROOT) {
        return Some(PathBuf::from(root));
    }
    let directory = tempfile::tempdir_in("/var/tmp").unwrap();
    let root = directory.path().canonicalize().unwrap();
    for child in ["home", "run", "data", "config", "cache"] {
        fs::create_dir_all(root.join(child)).unwrap();
    }
    let exact = thread::current().name().unwrap().to_owned();
    let mut command = CommandSpec::new(std::env::current_exe().unwrap());
    for (key, _) in std::env::vars_os() {
        if key != std::ffi::OsStr::new(crate::retained_fixture::OWNER_ENV)
            && key != std::ffi::OsStr::new(crate::agent_execution::AUTHORITY_ENV)
        {
            command = command.env_remove(key);
        }
    }
    // The body only spawns and waits for a direct child. A bounded private
    // subprocess is sufficient even on systems without a subreaper.
    let command = command
        .args(["--exact", &exact, "--nocapture"])
        .env(ROOT, &root)
        .env("HOME", root.join("home"))
        .env("XDG_RUNTIME_DIR", root.join("run"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("PATH", "/usr/bin:/bin")
        .timeout(Duration::from_secs(90));
    let output = SystemProcessExecutor
        .execute(&command, &CancellationToken::new())
        .unwrap();
    assert!(
        output.success,
        "isolated receipt collection failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("test result: ok. 1 passed"),
        "the isolated body ran: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    None
}

#[test]
fn collection_compacts_every_committed_verified_retirement_and_nothing_else() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated_root() else {
        return;
    };
    let proof = HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("receipt-collection"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: crate::model::HostIncarnation::new("collector"),
    };
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let mut state = HostState::new(proof.clone());
    let store = root.join("registry.sqlite3");
    state.install_model(super::super::model::Registry::at(&store).unwrap());
    let host: SharedHost = Arc::new(HostLock::new(state));
    let registry = super::super::agent_execution::registry(&host).unwrap();
    let ended = reaped_process();
    let scope = "fixture has no account scope";
    let census = census();
    let mut actors = Vec::new();
    for (row, case) in census.iter().copied().enumerate() {
        // Actor ids in row order, so the census pages in exactly this layout.
        let instance = uuid::Uuid::from_u128(row as u128 + 1);
        let stage = match case {
            Case::Retired | Case::Uncommitted | Case::Unreadable => Stage::Verified,
            Case::Running => Stage::Running,
            Case::ExitedUnproved => Stage::ExitedUnproved,
            Case::DiscoveryPending => Stage::DiscoveryPending,
            Case::Compacted => Stage::Compacted,
        };
        let actor = fixture::publish(instance, &proof, &ended, stage);
        let mut registry = registry.lock().unwrap();
        registry
            .register_native_actor_ownership(instance, &actor.record, &actor.source, Err(scope))
            .unwrap();
        if case != Case::Uncommitted {
            registry
                .commit_native_actor_retirement(
                    instance,
                    &actor.record,
                    &actor.source,
                    Err(scope),
                    actor.source.launch.session_id.as_deref(),
                )
                .unwrap();
        }
        actors.push((instance, case, actor));
    }
    let raw = rusqlite::Connection::open(&store).unwrap();
    for (instance, _, _) in actors
        .iter()
        .filter(|(_, case, _)| *case == Case::Unreadable)
    {
        raw.execute(
            "UPDATE native_actor_retirements SET receipt = '{' WHERE actor = ?1",
            [instance.to_string()],
        )
        .unwrap();
        assert!(
            registry
                .lock()
                .unwrap()
                .native_actor_retirement(*instance)
                .is_err()
        );
    }
    drop(raw);
    let read = |actor: &fixture::Actor| {
        (
            fs::read(&actor.final_receipt).unwrap(),
            fs::read(&actor.retirement_receipt).unwrap(),
        )
    };
    let before = actors
        .iter()
        .map(|(_, _, actor)| read(actor))
        .collect::<Vec<_>>();

    let released = retained_actor::compact_retired_receipts(&host).unwrap();

    let mut freed = 0u64;
    let mut compacted = 0;
    for ((instance, case, actor), (final_before, retired_before)) in actors.iter().zip(&before) {
        let (final_after, retired_after) = read(actor);
        assert_eq!(
            &retired_after, retired_before,
            "{case:?} actor {instance}: the retirement proof is never rewritten"
        );
        if *case == Case::Retired {
            assert!(
                fixture::compacted(&actor.final_receipt),
                "actor {instance}: a committed, verified retirement is compacted"
            );
            assert!(final_after.len() < final_before.len());
            freed += (final_before.len() - final_after.len()) as u64;
            compacted += 1;
        } else {
            assert_eq!(
                &final_after, final_before,
                "{case:?} actor {instance}: the receipt stays byte for byte"
            );
        }
    }
    assert_eq!(compacted, 300, "every page of the census was visited");
    assert_eq!(released, freed, "the pass reports the bytes it released");
    assert!(
        Handle::inspect_retained_retirement(&actors[0].2.record, &proof).is_ok_and(
            |inspection| matches!(inspection, chat::runtime::RetirementInspection::Verified(_))
        ),
        "a compacted receipt still proves its retirement"
    );

    // A second pass finds nothing left to release and changes nothing.
    let after = actors
        .iter()
        .map(|(_, _, actor)| read(actor))
        .collect::<Vec<_>>();
    assert_eq!(retained_actor::compact_retired_receipts(&host).unwrap(), 0);
    for ((_, _, actor), previous) in actors.iter().zip(&after) {
        assert_eq!(&read(actor), previous);
    }
}

#[test]
fn census_layout_straddles_every_page_boundary() {
    let census = census();
    let page = |index: usize| &census[index * 128..((index + 1) * 128).min(census.len())];
    assert_eq!(
        census.iter().filter(|case| **case == Case::Retired).count(),
        300
    );
    assert_eq!(census.len().div_ceil(128), 4);
    for (row, retired) in [
        (127, true),
        (128, true),
        (255, true),
        (256, false),
        (383, false),
        (384, true),
    ] {
        assert_eq!(census[row] == Case::Retired, retired, "row {row}");
    }
    assert!(page(2).iter().all(|case| *case != Case::Retired));
    assert!(page(3).iter().all(|case| *case == Case::Retired));
    for case in INELIGIBLE {
        assert!(
            page(0).contains(&case) && page(1).contains(&case) && page(2).contains(&case),
            "{case:?} appears on every page before the last"
        );
    }
}

/// Where an ended actor stands for the collector of census rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ending {
    /// Committed and verified, and nothing saved names its allocation.
    Forgotten,
    /// As `Forgotten`, but an open agent still holds its allocation.
    Named,
    /// Committed, while the helper is still running.
    Running,
    /// Verified receipts whose retirement the daemon has not committed.
    Uncommitted,
    /// `Forgotten`, after an earlier removal deleted only its retirement.
    Interrupted,
}

#[test]
fn ended_actor_collection_removes_only_unnamed_verified_retirements() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated_root() else {
        return;
    };
    let proof = HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("ended-actor-collection"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: crate::model::HostIncarnation::new("collector"),
    };
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let mut state = HostState::new(proof.clone());
    let store = root.join("registry.sqlite3");
    state.install_model(super::super::model::Registry::at(&store).unwrap());
    let evidence = root.join("evidence");
    fs::create_dir_all(&evidence).unwrap();
    state.upgrade_evidence.replace(Some(Arc::new(
        crate::upgrade::handoff::Store::open(&evidence).unwrap(),
    )));
    let host: SharedHost = Arc::new(HostLock::new(state));
    let registry = super::super::agent_execution::registry(&host).unwrap();
    let model = registry.lock().unwrap().execution_connection().unwrap();
    let ended = reaped_process();
    let scope = "fixture has no account scope";
    let raw = rusqlite::Connection::open(&store).unwrap();
    let mut actors = Vec::new();
    for (row, ending) in [
        Ending::Forgotten,
        Ending::Named,
        Ending::Running,
        Ending::Uncommitted,
        Ending::Forgotten,
        Ending::Interrupted,
    ]
    .into_iter()
    .enumerate()
    {
        let instance = uuid::Uuid::from_u128(row as u128 + 1);
        let stage = match ending {
            Ending::Running => Stage::Running,
            _ => Stage::Verified,
        };
        let actor = fixture::publish(instance, &proof, &ended, stage);
        let mut registry = registry.lock().unwrap();
        registry
            .register_native_actor_ownership(instance, &actor.record, &actor.source, Err(scope))
            .unwrap();
        if ending != Ending::Uncommitted {
            registry
                .commit_native_actor_retirement(
                    instance,
                    &actor.record,
                    &actor.source,
                    Err(scope),
                    actor.source.launch.session_id.as_deref(),
                )
                .unwrap();
        }
        if ending == Ending::Named {
            raw.execute(
                "INSERT INTO agents(id,origin,record,session_id,closed)
                 VALUES(?1,'user','{}',?2,0)",
                rusqlite::params![
                    uuid::Uuid::new_v4().to_string(),
                    actor.source.id.to_string()
                ],
            )
            .unwrap();
        }
        if ending == Ending::Interrupted {
            fs::remove_file(&actor.retirement_receipt).unwrap();
        }
        actors.push((instance, ending, actor));
    }
    let receipts = |actor: &fixture::Actor| {
        [&actor.final_receipt, &actor.retirement_receipt].map(|path| fs::read(path).ok())
    };
    let before = actors
        .iter()
        .map(|(_, _, actor)| receipts(actor))
        .collect::<Vec<_>>();

    // An archive this version can't decode may name any of them, and a receipt
    // can hold the last copy of a transcript or of input never sent.
    use std::os::unix::fs::PermissionsExt;
    let undecodable = evidence.join("daemon-upgrade.abandoned.json");
    fs::write(&undecodable, r#"{"version":65535}"#).unwrap();
    fs::set_permissions(&undecodable, fs::Permissions::from_mode(0o600)).unwrap();
    let mut pass = retained_actor::EndedActorCollection::default();
    for _pass in 0..3 {
        assert_eq!(
            retained_actor::collect_ended_actors(&host, &model, &mut pass).unwrap(),
            0
        );
    }
    let census = || {
        registry
            .lock()
            .unwrap()
            .native_actor_ownerships_in(None, 16, crate::host::model::ActorCensus::Every)
            .unwrap()
            .len()
    };
    assert_eq!(census(), actors.len(), "every actor's row stays");
    for ((instance, ending, actor), before) in actors.iter().zip(&before) {
        assert_eq!(
            &receipts(actor),
            before,
            "{ending:?} actor {instance}: receipts stay"
        );
    }
    fs::remove_file(&undecodable).unwrap();

    let mut pass = retained_actor::EndedActorCollection::default();
    assert_eq!(
        retained_actor::collect_ended_actors(&host, &model, &mut pass).unwrap(),
        0,
        "the first pass that finds an actor unnamed only remembers it"
    );
    assert_eq!(
        retained_actor::collect_ended_actors(&host, &model, &mut pass).unwrap(),
        3
    );
    for ((instance, ending, actor), before) in actors.iter().zip(&before) {
        let row = registry
            .lock()
            .unwrap()
            .native_actor_ownerships_in(None, 16, crate::host::model::ActorCensus::Every)
            .unwrap()
            .iter()
            .any(|ownership| ownership.actor() == *instance);
        if matches!(ending, Ending::Forgotten | Ending::Interrupted) {
            assert!(!row, "actor {instance}: its census row is collected");
            assert!(
                registry
                    .lock()
                    .unwrap()
                    .native_actor_retirement(*instance)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                receipts(actor),
                [None, None],
                "actor {instance}: receipts removed"
            );
        } else {
            assert!(row, "{ending:?} actor {instance}: its census row stays");
            assert_eq!(
                &receipts(actor),
                before,
                "{ending:?} actor {instance}: receipts stay"
            );
        }
    }
    // Nothing is left to collect, and the remaining actors stay.
    assert_eq!(
        retained_actor::collect_ended_actors(&host, &model, &mut pass).unwrap(),
        0
    );
}

#[cfg(target_os = "linux")]
#[test]
fn final_snapshot_survives_replacement_rolls_back_and_reclaims_abandoned_bytes() {
    if isolated_root().is_none() {
        return;
    }
    let proof = HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("final-storage"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: crate::model::HostIncarnation::new("original"),
    };
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let original_lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let ended = reaped_process();
    let legacy = fixture::publish(uuid::Uuid::new_v4(), &proof, &ended, Stage::Verified);
    let runtime = legacy.final_receipt.parent().unwrap();

    chat::runtime::start_final_snapshot_storage(&proof).unwrap();
    let instance = uuid::Uuid::new_v4();
    let closed = fixture::publish(instance, &proof, &ended, Stage::Verified);
    // There is no retirement to reconstruct when the Close reply was lost.
    fs::remove_file(&closed.retirement_receipt).unwrap();
    let filename = closed.final_receipt.file_name().unwrap();
    let old_path = runtime.join(filename);
    assert!(!old_path.exists());
    let dirs = crate::instance::project_dirs().unwrap();
    assert!(closed.final_receipt.starts_with(dirs.cache_dir()));
    let disk = closed.final_receipt.parent().unwrap();
    let expected = fixture::recover_lost_close(instance, &closed, &proof).unwrap();
    let original_bytes = fs::read(&closed.final_receipt).unwrap();
    assert!(!expected.items.is_empty());

    // A daemon replacement in the same boot can still read a Close with the
    // attachment proof under which it was issued.
    let replacement = HostSessionProof {
        host_incarnation: crate::model::HostIncarnation::new("replacement"),
        ..proof.clone()
    };
    drop(original_lease);
    let replacement_lease = crate::daemon::HostLease::acquire(&paths, &replacement).unwrap();
    chat::runtime::start_final_snapshot_storage(&replacement).unwrap();
    assert!(fixture::recover_lost_close(instance, &closed, &replacement).is_err());
    assert_eq!(
        fixture::recover_lost_close(instance, &closed, &proof).unwrap(),
        expected
    );

    let interrupted = disk.join(format!(".actor-final-payload-{}", uuid::Uuid::new_v4()));
    fs::write(&interrupted, b"incomplete publication").unwrap();
    // Old boot payloads can have a different runtime path. A shared cache
    // may also hold a different machine's disk copies.
    let obsolete_name = format!("{}-{}", "1".repeat(64), "2".repeat(64));
    let previous_boot = disk.with_file_name(&obsolete_name);
    let another_machine = disk
        .parent()
        .unwrap()
        .with_file_name("3".repeat(64))
        .join(obsolete_name);
    crate::secure_file::prepare_private_directory(&another_machine).unwrap();
    crate::secure_file::prepare_private_directory(&previous_boot).unwrap();
    fs::write(previous_boot.join(filename), &original_bytes).unwrap();
    chat::runtime::collect_final_snapshot_storage(&replacement).unwrap();
    assert!(!interrupted.exists());
    assert!(!previous_boot.exists());
    assert!(another_machine.is_dir());
    assert!(!legacy.final_receipt.exists());
    let migrated = disk.join(legacy.final_receipt.file_name().unwrap());
    let migrated_bytes = fs::read(&migrated).unwrap();
    assert_eq!(fs::read(&closed.final_receipt).unwrap(), original_bytes);

    let retired = fixture::publish(uuid::Uuid::new_v4(), &replacement, &ended, Stage::Verified);
    assert!(Handle::compact_retired_receipt(&retired.record, &replacement).unwrap() > 0);
    assert!(fixture::compacted(&retired.final_receipt));
    fs::remove_file(&retired.retirement_receipt).unwrap();
    assert!(Handle::remove_retired_receipts(&retired.record, &replacement).unwrap() > 0);
    assert!(!retired.final_receipt.exists());
    assert_eq!(
        Handle::remove_retired_receipts(&retired.record, &replacement).unwrap(),
        0
    );

    // Model a rollback stopped after rename and before unlink. The retry
    // preserves the complete legacy copy and relinquishes the disk copy.
    fs::write(&old_path, &original_bytes).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&old_path, fs::Permissions::from_mode(0o600)).unwrap();
    drop(replacement_lease);
    chat::runtime::export_final_snapshots_for_downgrade().unwrap();
    assert!(!migrated.exists());
    assert_eq!(fs::read(&legacy.final_receipt).unwrap(), migrated_bytes);
    assert!(!closed.final_receipt.exists());
    assert_eq!(
        serde_json::from_reader::<_, serde_json::Value>(
            crate::secure_file::open_existing_private_file_readonly(&old_path).unwrap()
        )
        .unwrap()["snapshot"],
        serde_json::to_value(expected).unwrap()
    );

    // Helpers can finish after the export while the old daemon is starting.
    let after_export =
        fixture::publish(uuid::Uuid::new_v4(), &replacement, &ended, Stage::Verified);
    assert_eq!(after_export.final_receipt.parent(), Some(runtime));

    fs::remove_file(&old_path).unwrap();
    chat::runtime::start_final_snapshot_storage(&replacement).unwrap();
    assert!(fixture::recover_lost_close(instance, &closed, &proof).is_err());

    let location = runtime.join("final-snapshot-storage");
    let saved_location = fs::read(&location).unwrap();
    fs::write(&location, b"interrupted location").unwrap();
    let fallback = fixture::publish(uuid::Uuid::new_v4(), &replacement, &ended, Stage::Verified);
    assert_eq!(fallback.final_receipt.parent(), Some(runtime));

    fs::write(&location, saved_location).unwrap();
    fs::remove_dir(disk).unwrap();
    chat::runtime::start_final_snapshot_storage(&replacement).unwrap();
    let after_cache_loss =
        fixture::publish(uuid::Uuid::new_v4(), &replacement, &ended, Stage::Verified);
    assert_eq!(after_cache_loss.final_receipt.parent(), Some(disk));

    let substitute = runtime.with_file_name("substitute-holders");
    crate::secure_file::prepare_private_directory(&substitute).unwrap();
    let foreign_temp = substitute.join(interrupted.file_name().unwrap());
    fs::write(&foreign_temp, b"leave this file alone").unwrap();
    fs::rename(runtime, runtime.with_file_name("original-holders")).unwrap();
    std::os::unix::fs::symlink(&substitute, runtime).unwrap();
    assert!(chat::runtime::collect_final_snapshot_storage(&replacement).is_err());
    assert!(foreign_temp.exists());
    assert!(!substitute.join("final-snapshot.lock").exists());
}
