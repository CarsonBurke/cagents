//! Background terminal transcript pruning in the daemon.
//!
//! A window prunes `transcripts/<terminal>.log` when it opens its store, but a
//! computer used only through the CLI or as a device of another computer opens
//! no window. This service applies the same [`TranscriptRetention`] policy and
//! grace window from the daemon, once after startup settles and periodically
//! thereafter, using the same ownership proof:
//! - list `transcripts/` first so files created after the scan are untouched;
//! - snapshot resident daemon terminals before and after reading stores
//!   (`resident_before ∪ resident_after`);
//! - read every saved window database (if any exist) and the shared workspace
//!   model read-only, refusing orphan removal whenever any store is unreadable,
//!   incomplete, or still has a kept damaged copy.

use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Weak},
    thread::JoinHandle,
    time::Duration,
};

use crate::persistence::{
    TRANSCRIPT_PRUNE_GRACE, TranscriptListing, TranscriptOwners, TranscriptPruneReport,
    TranscriptRetention, collect_window_transcript_owners, transcript_name,
};

use super::{
    service,
    state::{HostLock, SharedHost},
    wake,
};

enum PassOutcome {
    Complete(TranscriptPruneReport),
    Deferred,
}

enum ResidentCensus {
    Ready(HashSet<String>),
    Deferred,
}

pub(super) fn start(host: Weak<HostLock>, wake: Arc<wake::Wake>) -> io::Result<()> {
    start_with(
        host,
        wake,
        super::DEFERRED_MAINTENANCE_DELAY,
        super::DAILY_COLLECTION_INTERVAL,
        super::TRANSCRIPT_COLLECTION_RETRY,
        prune_installed,
    )
    .map(drop)
}

fn start_with(
    host: Weak<HostLock>,
    wake: Arc<wake::Wake>,
    initial_delay: Duration,
    interval: Duration,
    retry: Duration,
    mut prune: impl FnMut(&SharedHost) -> Result<PassOutcome, String> + Send + 'static,
) -> io::Result<JoinHandle<()>> {
    let mut next_wait = initial_delay;
    let mut failures = service::Backoff::new(retry);
    service::spawn("cagents-terminal-transcript-prune", retry, move || {
        if !super::wait_for_deferred_maintenance(&wake, next_wait) {
            return service::Next::Stop;
        }
        let Some(host) = host.upgrade() else {
            return service::Next::Stop;
        };
        if host.is_shutting_down() {
            return service::Next::Stop;
        }
        let result = service::attempt("terminal transcript pruning", || prune(&host));
        drop(host);
        next_wait = match result {
            Ok(PassOutcome::Complete(report)) => {
                failures.succeed();
                if report.removed() > 0 || report.refused > 0 {
                    tracing::info!(
                        orphaned = report.removed_orphaned,
                        oversized = report.removed_oversized,
                        over_budget = report.removed_for_budget,
                        refused = report.refused,
                        retained = report.retained,
                        retained_bytes = report.retained_bytes,
                        "pruned terminal transcripts"
                    );
                }
                interval
            }
            Ok(PassOutcome::Deferred) => {
                failures.succeed();
                retry
            }
            Err(error) => {
                tracing::warn!(%error, "terminal transcripts were not pruned");
                failures.fail()
            }
        };
        service::Next::Continue
    })
}

fn prune_installed(host: &SharedHost) -> Result<PassOutcome, String> {
    let directories = crate::instance::project_dirs()
        .ok_or_else(|| "the data directory is unavailable".to_owned())?;
    let data_dir = directories.data_dir();
    let transcripts = data_dir.join("transcripts");
    let workspace_model = data_dir.join(super::model::FILE_NAME);
    prune_with(
        &transcripts,
        || resident_transcript_names(host),
        crate::instance::window_database_paths,
        Some(&workspace_model),
        TranscriptRetention::default(),
        TRANSCRIPT_PRUNE_GRACE,
    )
}

fn resident_transcript_names(host: &SharedHost) -> ResidentCensus {
    let state = host.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if state.shutting_down() {
        return ResidentCensus::Deferred;
    }
    if state.startup_state() != crate::terminal_ipc::StartupState::Ready {
        return ResidentCensus::Deferred;
    }
    #[cfg(target_os = "macos")]
    if state.has_parked_update() {
        return ResidentCensus::Deferred;
    }
    let (terminals, transcripts) = state.resident_terminals();
    ResidentCensus::Ready(
        terminals
            .iter()
            .map(ToString::to_string)
            .chain(
                transcripts
                    .iter()
                    .filter_map(|path| transcript_name(path))
                    .map(str::to_owned),
            )
            .collect(),
    )
}

fn collect_workspace_model_claims(path: &Path, owners: &mut TranscriptOwners) {
    if crate::damaged_database::is_kept(path) {
        owners.every_window_read = false;
    }
    match std::fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return,
        Err(error) => {
            tracing::warn!(
                database = %path.display(),
                %error,
                "could not inspect workspace model database; \
                 keeping every unclaimed transcript"
            );
            owners.every_window_read = false;
            return;
        }
    }
    match super::model::ReadonlyRegistry::read_snapshot(path, |snapshot| {
        snapshot.claimed_transcript_names()
    }) {
        Ok((names, complete)) => {
            owners.saved.extend(names);
            owners.every_window_read &= complete;
        }
        Err(error) => {
            tracing::warn!(
                database = %path.display(),
                %error,
                "could not read workspace model transcripts; \
                 keeping every unclaimed transcript"
            );
            owners.every_window_read = false;
        }
    }
}

fn prune_with<E: std::fmt::Display>(
    transcripts: &Path,
    mut resident: impl FnMut() -> ResidentCensus,
    window_databases: impl FnOnce() -> Result<Vec<PathBuf>, E>,
    workspace_model: Option<&Path>,
    retention: TranscriptRetention,
    grace: Duration,
) -> Result<PassOutcome, String> {
    let listing = TranscriptListing::scan(transcripts).map_err(|error| error.to_string())?;
    if listing.is_empty() {
        return Ok(PassOutcome::Complete(TranscriptPruneReport {
            refused: listing.refused(),
            ..TranscriptPruneReport::default()
        }));
    }
    let ResidentCensus::Ready(mut resident_names) = resident() else {
        return Ok(PassOutcome::Deferred);
    };
    let mut owners = collect_window_transcript_owners(window_databases, None);
    if let Some(workspace_model) = workspace_model {
        collect_workspace_model_claims(workspace_model, &mut owners);
    }
    let ResidentCensus::Ready(resident_after) = resident() else {
        return Ok(PassOutcome::Deferred);
    };
    resident_names.extend(resident_after);
    owners.resident = resident_names;
    Ok(PassOutcome::Complete(
        listing.prune_with_grace(&owners, retention, grace),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        collections::BTreeMap,
        fs::{self, File},
        sync::atomic::{AtomicUsize, Ordering},
        time::{Instant, SystemTime, UNIX_EPOCH},
    };

    use crate::{
        agent::Provider,
        chat::{Launch, NativeContinuity, Session},
        model::{
            BootId, CardId, CardKind, CardState, ChannelId, Existence, LaunchRecipe,
            TerminalContinuity, TerminalId, TerminalSession, WorkspaceState,
        },
        persistence::{SnapshotBase, StateStore},
        workspace_model::{
            ModelEdit,
            views::{Pane, Scope},
        },
    };

    fn write_transcript(directory: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = directory.join(format!("{name}.log"));
        fs::write(&path, bytes).unwrap();
        path
    }

    fn test_recipe() -> LaunchRecipe {
        LaunchRecipe {
            program: "/bin/sh".into(),
            arguments: Vec::new(),
            working_directory: PathBuf::from("/work"),
            environment: BTreeMap::new(),
            unset_environment: Default::default(),
        }
    }

    fn test_terminal(id: TerminalId, transcript_path: Option<PathBuf>) -> TerminalSession {
        let recipe = test_recipe();
        TerminalSession {
            id,
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            launch: recipe.clone(),
            transcript_path,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe,
                last_exit: None,
            },
        }
    }

    fn test_card(id: TerminalId, transcript_path: Option<PathBuf>) -> CardState {
        CardState {
            id: CardId::new(),
            generation: 0,
            title: "shell".into(),
            width_fraction: 0.5,
            existence: Existence::Open,
            kind: CardKind::Terminal(test_terminal(id, transcript_path)),
        }
    }

    fn unwrap_complete(outcome: Result<PassOutcome, String>) -> TranscriptPruneReport {
        match outcome.unwrap() {
            PassOutcome::Complete(report) => report,
            PassOutcome::Deferred => panic!("expected pruning pass to complete"),
        }
    }

    #[test]
    fn headless_pruning_enforces_orphans_and_caps_while_keeping_resident_terminals() {
        let root = tempfile::tempdir().unwrap();
        let transcripts = root.path().join("transcripts");
        fs::create_dir(&transcripts).unwrap();
        // `window_database_paths` always includes the primary path even when no
        // window has ever been opened on this machine.
        let missing_primary = root.path().join("sessions.sqlite3");
        let missing_workspace = root.path().join(super::super::model::FILE_NAME);

        let resident_id = TerminalId::new();
        let inherited_name = TerminalId::new();
        let exited_during_scan = TerminalId::new();
        let started_during_scan = TerminalId::new();
        let orphan_id = TerminalId::new();

        let resident_log = write_transcript(&transcripts, &resident_id.to_string(), &[b'r'; 2048]);
        let inherited_log =
            write_transcript(&transcripts, &inherited_name.to_string(), b"inherited");
        let exited_log = write_transcript(&transcripts, &exited_during_scan.to_string(), b"exited");
        let started_log =
            write_transcript(&transcripts, &started_during_scan.to_string(), b"started");
        let orphan_log = write_transcript(&transcripts, &orphan_id.to_string(), b"orphan");

        let mut calls = 0usize;
        let report = unwrap_complete(prune_with(
            &transcripts,
            || {
                calls += 1;
                if calls == 1 {
                    ResidentCensus::Ready(HashSet::from([
                        resident_id.to_string(),
                        inherited_name.to_string(),
                        exited_during_scan.to_string(),
                    ]))
                } else {
                    ResidentCensus::Ready(HashSet::from([
                        resident_id.to_string(),
                        inherited_name.to_string(),
                        started_during_scan.to_string(),
                    ]))
                }
            },
            || Ok::<_, io::Error>(vec![missing_primary.clone()]),
            Some(&missing_workspace),
            TranscriptRetention {
                max_file_bytes: 1024,
                max_total_bytes: 1024,
            },
            Duration::ZERO,
        ));

        assert_eq!(calls, 2);
        assert_eq!(report.removed_orphaned, 1);
        assert_eq!(report.removed_oversized, 0);
        assert_eq!(report.removed_for_budget, 0);
        assert_eq!(report.retained, 4);
        assert!(resident_log.is_file());
        assert!(inherited_log.is_file());
        assert!(exited_log.is_file());
        assert!(started_log.is_file());
        assert!(!orphan_log.exists());
    }

    #[test]
    fn mixed_machine_keeps_window_claims_and_honors_damaged_and_unreadable_stores() {
        let root = tempfile::tempdir().unwrap();
        let transcripts = root.path().join("transcripts");
        fs::create_dir(&transcripts).unwrap();
        let window_db = root.path().join("sessions.sqlite3");
        let store = StateStore::open(&window_db, BootId::new("boot-prune")).unwrap();

        let claimed_id = TerminalId::new();
        let inherited_id = TerminalId::new();
        let oversized_id = TerminalId::new();
        let older_id = TerminalId::new();
        let newer_id = TerminalId::new();
        let workspace = WorkspaceState {
            cards: vec![
                test_card(
                    claimed_id,
                    Some(transcripts.join(format!("{inherited_id}.log"))),
                ),
                test_card(
                    oversized_id,
                    Some(transcripts.join(format!("{oversized_id}.log"))),
                ),
                test_card(older_id, Some(transcripts.join(format!("{older_id}.log")))),
                test_card(newer_id, Some(transcripts.join(format!("{newer_id}.log")))),
            ]
            .into(),
            ..WorkspaceState::default()
        };
        let empty_cards = BTreeMap::new();
        store
            .save_workspace(
                &workspace,
                SnapshotBase {
                    workspace: 0,
                    cards: &empty_cards,
                },
            )
            .unwrap();
        drop(store);

        let claimed_log = write_transcript(&transcripts, &claimed_id.to_string(), b"kept");
        let inherited_log = write_transcript(&transcripts, &inherited_id.to_string(), b"kept");
        let orphan_log = write_transcript(&transcripts, &TerminalId::new().to_string(), b"orphan");
        let oversized_log =
            write_transcript(&transcripts, &oversized_id.to_string(), &[b'o'; 2048]);
        let older_log = write_transcript(&transcripts, &older_id.to_string(), &[b'a'; 512]);
        let newer_log = write_transcript(&transcripts, &newer_id.to_string(), &[b'b'; 512]);
        for (path, secs) in [
            (&claimed_log, 3_000),
            (&inherited_log, 3_000),
            (&older_log, 1_000),
            (&newer_log, 2_000),
        ] {
            File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(UNIX_EPOCH + Duration::from_secs(secs))
                .unwrap();
        }

        let report = unwrap_complete(prune_with(
            &transcripts,
            || ResidentCensus::Ready(HashSet::new()),
            || Ok::<_, io::Error>(vec![window_db.clone()]),
            None,
            TranscriptRetention {
                max_file_bytes: 1024,
                max_total_bytes: 600,
            },
            Duration::ZERO,
        ));
        assert_eq!(report.removed_orphaned, 1);
        assert_eq!(report.removed_oversized, 1);
        assert_eq!(report.removed_for_budget, 1);
        assert!(claimed_log.is_file());
        assert!(inherited_log.is_file());
        assert!(!orphan_log.exists());
        assert!(!oversized_log.exists());
        assert!(!older_log.exists());
        assert!(newer_log.is_file());

        // A kept damaged copy beside a window database prevents orphan deletion
        // while still removing oversized non-resident files.
        let uncertain =
            write_transcript(&transcripts, &TerminalId::new().to_string(), b"uncertain");
        let second_oversized =
            write_transcript(&transcripts, &TerminalId::new().to_string(), &[b'x'; 2048]);
        let damaged_copy = root.path().join("sessions.sqlite3.damaged");
        fs::write(&damaged_copy, b"damaged").unwrap();

        let report = unwrap_complete(prune_with(
            &transcripts,
            || ResidentCensus::Ready(HashSet::new()),
            || Ok::<_, io::Error>(vec![window_db.clone()]),
            None,
            TranscriptRetention {
                max_file_bytes: 1024,
                max_total_bytes: 128 << 20,
            },
            Duration::ZERO,
        ));
        assert_eq!(report.removed_orphaned, 0);
        assert_eq!(report.removed_oversized, 1);
        assert!(uncertain.is_file());
        assert!(!second_oversized.exists());

        // Even if the primary database itself is missing, a kept damaged copy
        // beside it still prevents orphan deletion.
        fs::remove_file(&window_db).unwrap();
        let report = unwrap_complete(prune_with(
            &transcripts,
            || ResidentCensus::Ready(HashSet::new()),
            || Ok::<_, io::Error>(vec![window_db.clone()]),
            None,
            TranscriptRetention::default(),
            Duration::ZERO,
        ));
        assert_eq!(report.removed_orphaned, 0);
        assert!(uncertain.is_file());

        // An unreadable/corrupt window database also prevents orphan deletion.
        fs::remove_file(&damaged_copy).unwrap();
        fs::write(&window_db, b"not a sqlite database").unwrap();
        let report = unwrap_complete(prune_with(
            &transcripts,
            || ResidentCensus::Ready(HashSet::new()),
            || Ok::<_, io::Error>(vec![window_db]),
            None,
            TranscriptRetention::default(),
            Duration::ZERO,
        ));
        assert_eq!(report.removed_orphaned, 0);
        assert!(uncertain.is_file());
    }

    #[test]
    fn workspace_model_protects_saved_panes_on_headless_device() {
        let root = tempfile::tempdir().unwrap();
        let transcripts = root.path().join("transcripts");
        fs::create_dir(&transcripts).unwrap();
        let missing_primary = root.path().join("sessions.sqlite3");
        let workspace_db = root.path().join(super::super::model::FILE_NAME);

        let mut registry = super::super::model::Registry::at(&workspace_db).unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: PathBuf::from("/work"),
                name: "work".into(),
                kind: Default::default(),
            })
            .unwrap();
        let channel = ChannelId::new();
        registry
            .apply(&ModelEdit::CreateChannel {
                id: channel,
                repository: PathBuf::from("/work"),
                title: "main".into(),
                title_source: Default::default(),
                checkout: None,
            })
            .unwrap();

        let terminal_id = TerminalId::new();
        let terminal_inherited = TerminalId::new();
        let chat_id = TerminalId::new();
        let paired_terminal_id = TerminalId::new();
        let paired_inherited = TerminalId::new();

        let terminal_pane = Pane {
            id: CardId::new(),
            title: "shell".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            scope: Some(PathBuf::from("/work")),
            kind: CardKind::Terminal(test_terminal(
                terminal_id,
                Some(transcripts.join(format!("{terminal_inherited}.log"))),
            )),
        };
        let chat_pane = Pane {
            id: CardId::new(),
            title: "chat".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            scope: Some(PathBuf::from("/work")),
            kind: CardKind::Chat(Session {
                id: chat_id,
                launch: Launch {
                    provider: Provider::Claude,
                    recipe: test_recipe(),
                    session_id: Some("conv-1".into()),
                    draft_model: None,
                },
                proof: None,
                terminal: Some(Box::new(test_terminal(
                    paired_terminal_id,
                    Some(transcripts.join(format!("{paired_inherited}.log"))),
                ))),
                owned_codex_listener: None,
                native_continuity: NativeContinuity::ReconnectOnly,
            }),
        };
        registry
            .apply(&ModelEdit::SeedView {
                scope: Scope::Channel(channel),
                panes: vec![terminal_pane, chat_pane],
                closed: Vec::new(),
            })
            .unwrap();
        drop(registry);

        let terminal_log = write_transcript(&transcripts, &terminal_id.to_string(), b"term");
        let terminal_inherited_log = write_transcript(
            &transcripts,
            &terminal_inherited.to_string(),
            b"term-inherited",
        );
        let paired_log = write_transcript(&transcripts, &paired_terminal_id.to_string(), b"paired");
        let paired_inherited_log = write_transcript(
            &transcripts,
            &paired_inherited.to_string(),
            b"paired-inherited",
        );
        let orphan_log = write_transcript(&transcripts, &TerminalId::new().to_string(), b"orphan");

        let report = unwrap_complete(prune_with(
            &transcripts,
            || ResidentCensus::Ready(HashSet::new()),
            || Ok::<_, io::Error>(vec![missing_primary.clone()]),
            Some(&workspace_db),
            TranscriptRetention::default(),
            Duration::ZERO,
        ));
        assert_eq!(report.removed_orphaned, 1);
        assert!(terminal_log.is_file());
        assert!(terminal_inherited_log.is_file());
        assert!(paired_log.is_file());
        assert!(paired_inherited_log.is_file());
        assert!(!orphan_log.exists());

        // A kept damaged copy of workspace-model.sqlite3 stops orphan deletion.
        let uncertain =
            write_transcript(&transcripts, &TerminalId::new().to_string(), b"uncertain");
        let damaged_workspace = root
            .path()
            .join(format!("{}.damaged", super::super::model::FILE_NAME));
        fs::write(&damaged_workspace, b"damaged").unwrap();

        let report = unwrap_complete(prune_with(
            &transcripts,
            || ResidentCensus::Ready(HashSet::new()),
            || Ok::<_, io::Error>(vec![missing_primary]),
            Some(&workspace_db),
            TranscriptRetention::default(),
            Duration::ZERO,
        ));
        assert_eq!(report.removed_orphaned, 0);
        assert!(uncertain.is_file());
    }

    #[test]
    fn grace_window_protects_recently_modified_unclaimed_transcripts() {
        let root = tempfile::tempdir().unwrap();
        let transcripts = root.path().join("transcripts");
        fs::create_dir(&transcripts).unwrap();
        let fresh = write_transcript(&transcripts, &TerminalId::new().to_string(), b"fresh");
        let stale = write_transcript(&transcripts, &TerminalId::new().to_string(), b"stale");
        File::options()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(60))
            .unwrap();

        let report = unwrap_complete(prune_with(
            &transcripts,
            || ResidentCensus::Ready(HashSet::new()),
            || Ok::<_, io::Error>(Vec::new()),
            None,
            TranscriptRetention::default(),
            TRANSCRIPT_PRUNE_GRACE,
        ));

        assert_eq!(report.removed_orphaned, 1);
        assert!(fresh.is_file());
        assert!(!stale.exists());
    }

    #[test]
    fn defers_while_startup_recovery_or_shutdown_is_active() {
        let root = tempfile::tempdir().unwrap();
        let transcripts = root.path().join("transcripts");
        fs::create_dir(&transcripts).unwrap();
        let orphan = write_transcript(&transcripts, &TerminalId::new().to_string(), b"orphan");

        let host = service::test_host();
        host.lock()
            .unwrap()
            .await_startup_for_test(TerminalId::new());
        assert!(matches!(
            prune_with(
                &transcripts,
                || resident_transcript_names(&host),
                || Ok::<_, io::Error>(Vec::new()),
                None,
                TranscriptRetention::default(),
                Duration::ZERO,
            )
            .unwrap(),
            PassOutcome::Deferred
        ));
        assert!(orphan.is_file());

        let host = service::test_host();
        host.lock().unwrap().request_shutdown();
        assert!(matches!(
            prune_with(
                &transcripts,
                || resident_transcript_names(&host),
                || Ok::<_, io::Error>(Vec::new()),
                None,
                TranscriptRetention::default(),
                Duration::ZERO,
            )
            .unwrap(),
            PassOutcome::Deferred
        ));
        assert!(orphan.is_file());
    }

    #[test]
    fn scheduler_retries_deferred_passes_and_stops_promptly_on_shutdown() {
        let host = service::test_host();
        let wake = Arc::new(wake::Wake::default());
        let ran = Arc::new(AtomicUsize::new(0));
        let ran_in_worker = Arc::clone(&ran);
        let worker = start_with(
            Arc::downgrade(&host),
            Arc::clone(&wake),
            Duration::from_secs(60),
            Duration::from_secs(60),
            Duration::from_secs(60),
            move |_| {
                ran_in_worker.fetch_add(1, Ordering::SeqCst);
                Ok(PassOutcome::Complete(TranscriptPruneReport::default()))
            },
        )
        .unwrap();
        let stopping = Instant::now();
        wake.stop();
        worker.join().unwrap();
        assert!(
            stopping.elapsed() < Duration::from_secs(5),
            "pruner did not stop promptly before initial delay"
        );
        assert_eq!(ran.load(Ordering::SeqCst), 0);

        let wake = Arc::new(wake::Wake::default());
        let (passes, passed) = std::sync::mpsc::channel();
        let mut attempt = 0usize;
        let worker = start_with(
            Arc::downgrade(&host),
            Arc::clone(&wake),
            Duration::from_millis(20),
            Duration::from_secs(60),
            Duration::from_millis(20),
            move |_| {
                attempt += 1;
                passes.send(attempt).unwrap();
                if attempt == 1 {
                    Ok(PassOutcome::Deferred)
                } else {
                    Ok(PassOutcome::Complete(TranscriptPruneReport::default()))
                }
            },
        )
        .unwrap();
        assert_eq!(passed.recv_timeout(Duration::from_secs(5)), Ok(1));
        assert_eq!(passed.recv_timeout(Duration::from_secs(5)), Ok(2));
        let stopping = Instant::now();
        wake.stop();
        worker.join().unwrap();
        assert!(
            stopping.elapsed() < Duration::from_secs(5),
            "pruner did not stop promptly during periodic interval"
        );
        assert_eq!(
            passed.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        );
    }
}
