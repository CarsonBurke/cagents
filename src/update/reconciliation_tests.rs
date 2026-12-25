use super::*;
use std::time::SystemTime;

fn proof() -> crate::model::HostSessionProof {
    crate::model::HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("target"),
        boot_id: crate::model::BootId::new("boot"),
        host_incarnation: crate::model::HostIncarnation::new("target"),
    }
}

fn evidence(worker: Worker, receipt: recovery::Reading, recorded: SystemTime) -> TargetEvidence {
    TargetEvidence {
        worker,
        receipt,
        recorded,
    }
}

/// A window opened while the older worker's verifier runs reads its
/// placeholder. It waits, then settles on the receipt the worker leaves.
#[test]
fn a_pending_placeholder_settles_on_the_verifiers_receipt() {
    let start = SystemTime::now();
    let pending = recovery::Reading::Pending { since: start };
    let at = |seconds| start + Duration::from_secs(seconds);
    for worker in [Worker::Running, Worker::Unknown] {
        assert_eq!(
            judge_target_failure(&evidence(worker, pending.clone(), start), at(5)),
            TargetFailure::Finishing,
            "{worker:?}"
        );
    }
    // The worker finished and replaced the placeholder with its verdict.
    assert_eq!(
        judge_target_failure(
            &evidence(Worker::Finished, recovery::Reading::Usable(proof()), start),
            at(6)
        ),
        TargetFailure::Reached(proof())
    );
    assert_eq!(
        judge_target_failure(
            &evidence(Worker::Finished, recovery::Reading::Unusable, start),
            at(6)
        ),
        TargetFailure::Unproven
    );
    // A finished worker that left the placeholder ran no verifier to
    // its end; nothing proved the service.
    assert_eq!(
        judge_target_failure(&evidence(Worker::Finished, pending.clone(), start), at(1)),
        TargetFailure::Unproven
    );
}

#[test]
fn a_pending_placeholder_times_out_into_the_failure() {
    let start = SystemTime::now();
    let pending = recovery::Reading::Pending { since: start };
    for worker in [Worker::Running, Worker::Unknown] {
        assert_eq!(
            judge_target_failure(
                &evidence(worker, pending.clone(), start),
                start + PENDING_RECEIPT_PATIENCE
            ),
            TargetFailure::Unproven,
            "{worker:?}"
        );
    }
    // A clock that went back cannot keep a window waiting.
    assert_eq!(
        judge_target_failure(
            &evidence(
                Worker::Running,
                recovery::Reading::Pending {
                    since: start + Duration::from_secs(3600)
                },
                start
            ),
            start
        ),
        TargetFailure::Unproven
    );
}

/// Between recording the failure and its last verification the worker
/// reopens windows; the earlier receipt is not its final word.
#[test]
fn a_running_worker_is_waited_for_within_its_bound() {
    let recorded = SystemTime::now();
    for receipt in [
        recovery::Reading::Usable(proof()),
        recovery::Reading::Unusable,
    ] {
        assert_eq!(
            judge_target_failure(
                &evidence(Worker::Running, receipt.clone(), recorded),
                recorded + Duration::from_secs(60)
            ),
            TargetFailure::Finishing
        );
        // A worker that holds the lease past its bound is stuck, not
        // done: its failure stands, whatever its receipt says.
        assert_eq!(
            judge_target_failure(
                &evidence(Worker::Running, receipt, recorded),
                recorded + FINISHING_WORKER_PATIENCE
            ),
            TargetFailure::Unproven
        );
    }
    assert_eq!(
        judge_target_failure(
            &evidence(
                Worker::Unknown,
                recovery::Reading::Usable(proof()),
                recorded
            ),
            recorded
        ),
        TargetFailure::Reached(proof()),
        "only a held lease or a placeholder says the worker is still busy"
    );
}

fn failed_with(message: &str) -> UpdateJob {
    UpdateJob {
        id: uuid::Uuid::new_v4().to_string(),
        version: "0.2.16".into(),
        phase: UpdatePhase::Failed,
        message: message.into(),
        log_path: "/nonexistent/update.log".into(),
        confirmation: None,
        refusal: None,
        in_flight: Vec::new(),
        recorded_by: None,
    }
}

/// `cagents daemon reopen-update-windows` opens them from what they saved.
#[test]
fn a_failed_update_names_its_windows_until_it_is_settled() {
    let state = tempfile::tempdir().unwrap();
    let named = || windows::slots_to_reopen_in(state.path());
    assert!(named().unwrap().is_empty(), "no update yet");
    let mut job = failed_with("Some saved windows did not reopen");
    write_job(state.path(), &job).unwrap();
    assert!(named().unwrap().is_empty(), "it closed no windows");
    let slots = vec!["primary".to_owned(), "device-w0123456789abcde".to_owned()];
    windows::remember_slots(
        state.path(),
        &job,
        slots.clone(),
        None,
        #[cfg(target_os = "linux")]
        None,
    )
    .unwrap();
    assert_eq!(named().unwrap(), slots);

    let record = state.path().join(format!("{}.saved-windows.json", job.id));
    let saved = fs::read(&record).unwrap();
    fs::write(&record, b"not valid json").unwrap();
    assert!(named().is_err(), "which windows is unknown, not none");
    fs::write(&record, saved).unwrap();

    job.phase = UpdatePhase::Complete;
    write_job(state.path(), &job).unwrap();
    assert!(named().unwrap().is_empty());
}

#[test]
fn structural_settlement_checks_older_worker_no_refusal_and_no_restore_failure() {
    let state = tempfile::tempdir().unwrap();
    // Legacy worker without recorded_by or older worker (e.g. 0.2.15 -> 0.2.16)
    // is structurally eligible once current + live daemon + Usable receipt agree.
    let mut job = failed_with("The ready daemon's identity or inventory differs");
    assert!(failure_can_settle_for_target(state.path(), &job));
    job.recorded_by = Some("0.2.15".into());
    assert!(failure_can_settle_for_target(state.path(), &job));

    // A worker of the target version itself reports its own verdict.
    job.recorded_by = Some("0.2.16".into());
    assert!(!failure_can_settle_for_target(state.path(), &job));
    job.recorded_by = Some("0.2.15".into());

    // Intentional refusals never settle to Complete.
    job.refusal = Some(impact::Refusal {
        sessions: vec![],
        blockers: vec!["active turn refused".into()],
        expired: false,
    });
    assert!(!failure_can_settle_for_target(state.path(), &job));
    job.refusal = None;

    // A recorded window restore failure stays Failed until reopened.
    windows::remember_slots(
        state.path(),
        &job,
        vec!["primary".into()],
        None,
        #[cfg(target_os = "linux")]
        None,
    )
    .unwrap();
    assert!(failure_can_settle_for_target(state.path(), &job));
    let _ = windows::reopen_failure(state.path(), &job, "no display");
    // Write restore_failed directly when current symlink is absent in tempdir.
    fs::write(
        state.path().join(format!("{}.saved-windows.json", job.id)),
        serde_json::json!({
            "version": job.version,
            "slots": ["primary"],
            "restore_failed": true
        })
        .to_string(),
    )
    .unwrap();
    assert!(!failure_can_settle_for_target(state.path(), &job));

    // Corrupt/unreadable saved-windows.json fails closed (never settles to Complete).
    fs::write(
        state.path().join(format!("{}.saved-windows.json", job.id)),
        b"not valid json",
    )
    .unwrap();
    assert!(!failure_can_settle_for_target(state.path(), &job));

    // What 0.2.3 workers record is read without recorded_by.
    let recorded: UpdateJob = serde_json::from_value(serde_json::json!({
        "id": uuid::Uuid::new_v4().to_string(), "version": "0.2.4", "phase": "Failed", "message": "",
        "log_path": "/nonexistent/update.log",
    }))
    .unwrap();
    assert_eq!(recorded.recorded_by, None);
}

#[cfg(any(feature = "ui", feature = "host"))]
#[test]
fn a_settled_update_presents_clean_completion_notice() {
    let mut job = failed_with("stale old-worker failure");
    job.recorded_by = Some("0.2.15".into());
    let completed = completed_presentation(job);
    assert_eq!(completed.phase, UpdatePhase::Complete);
    assert_eq!(
        completed.message,
        "Update installed; cagents 0.2.16 verified its background service"
    );
    assert!(completed.refusal.is_none());
}

#[cfg(feature = "ui")]
mod settled {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const JOB: &str = "467204f6-b633-4600-b92d-afd4a95547f8";

    struct State {
        _directory: tempfile::TempDir,
        path: PathBuf,
        fixture: PathBuf,
    }

    impl State {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join(".update");
            fs::create_dir(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            let state = Self {
                _directory: directory,
                path,
                fixture: Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/update-e8bbb84f2-reached-target"),
            };
            state.write(
                recovery::census_path(&state.path, JOB),
                &fs::read(state.fixture.join("census.json")).unwrap(),
            );
            state
        }
        fn write(&self, path: PathBuf, bytes: &[u8]) {
            fs::write(&path, bytes).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        fn receipt(&self, name: &str) {
            self.write(
                recovery::outcome_path(&self.path, JOB),
                &fs::read(self.fixture.join(name)).unwrap(),
            );
        }
        fn recorded(&self) -> UpdateJob {
            serde_json::from_slice(&fs::read(self.path.join("status.json")).unwrap()).unwrap()
        }
        fn serving(&self) -> crate::model::HostSessionProof {
            let recovery::Reading::Usable(proof) = recovery::read_receipt(&self.path, JOB).unwrap()
            else {
                panic!("the fixture receipt is usable");
            };
            proof
        }
    }

    fn failed() -> UpdateJob {
        UpdateJob {
            id: JOB.into(),
            version: "0.2.4".into(),
            phase: UpdatePhase::Failed,
            message: "The confirmed successor does not serve this update's matched protocol".into(),
            log_path: "/nonexistent/update.log".into(),
            confirmation: None,
            refusal: None,
            in_flight: Vec::new(),
            recorded_by: None,
        }
    }

    /// The old worker's lease and placeholder, then its usable receipt.
    #[test]
    fn the_placeholder_then_the_usable_receipt_settle_the_job_complete() {
        let state = State::new();
        let job = failed();
        write_job(&state.path, &job).unwrap();
        let worker = acquire_lock(&state.path).unwrap();
        state.receipt("pending.json");
        let read = target_evidence(&state.path, JOB).unwrap();
        assert_eq!(read.worker, Worker::Running);
        assert!(matches!(read.receipt, recovery::Reading::Pending { .. }));
        assert_eq!(
            judge_target_failure(&read, SystemTime::now()),
            TargetFailure::Finishing
        );
        let shown = present_for_ui(job.clone(), |_| Ok(Reconciled::Finishing)).unwrap();
        assert!(!shown.phase.is_terminal(), "the window keeps polling");

        state.receipt("recovery.json");
        drop(worker);
        let read = target_evidence(&state.path, JOB).unwrap();
        assert_eq!(read.worker, Worker::Finished);
        let TargetFailure::Reached(proof) = judge_target_failure(&read, SystemTime::now()) else {
            panic!("the usable receipt of a finished worker decides");
        };
        let settled = present_for_ui(job.clone(), |_| {
            Ok(Reconciled::Completed {
                proof: proof.clone(),
                state: state.path.clone(),
            })
        })
        .unwrap();
        assert_eq!(settled.phase, UpdatePhase::Complete);
        let recorded = state.recorded();
        assert_eq!(recorded.phase, UpdatePhase::Complete);
        assert_eq!(recorded.message, settled.message);
        assert!(recorded.refusal.is_none());
        assert!(state.path.join(format!("{JOB}.complete")).is_file());
        let history: serde_json::Value = serde_json::from_slice(
            &fs::read(state.path.join(format!("{JOB}.settled.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(history["recorded"]["phase"], "Failed");
        assert_eq!(history["recorded"]["message"], job.message.as_str());

        // Settled: the daemon that proved it may restart, the receipt
        // may no longer match; the record no longer depends on either.
        state.receipt("pending.json");
        let shown =
            present_for_ui(recorded, |_| panic!("a completed job is not re-judged")).unwrap();
        assert_eq!(shown.phase, UpdatePhase::Complete);
    }

    #[test]
    fn an_unproven_failure_stays_recorded_and_shown() {
        let state = State::new();
        let job = failed();
        write_job(&state.path, &job).unwrap();
        state.receipt("recovery.json");
        let proof = state.serving();
        // The proof did not hold: the daemon could not be confirmed.
        let shown = present_for_ui(job.clone(), |_| Err(invalid("no daemon"))).unwrap();
        assert_eq!(shown.phase, UpdatePhase::Failed);
        assert_eq!(shown.message, job.message);
        assert_eq!(state.recorded().phase, UpdatePhase::Failed);

        // A worker still holding the lease records its own verdict; a
        // window judged before it took the lease keeps asking.
        let worker = acquire_lock(&state.path).unwrap();
        assert!(!settle_as_completed(&state.path, &job, &proof).unwrap());
        let completed = || {
            Ok(Reconciled::Completed {
                proof: proof.clone(),
                state: state.path.clone(),
            })
        };
        let shown = present_for_ui(job.clone(), |_| completed()).unwrap();
        assert!(!shown.phase.is_terminal(), "{shown:?}");
        assert_eq!(state.recorded().phase, UpdatePhase::Failed);
        drop(worker);

        // A settlement that cannot be recorded is not shown.
        let gone = state.path.join("gone");
        let shown = present_for_ui(job.clone(), |_| {
            Ok(Reconciled::Completed {
                proof: proof.clone(),
                state: gone.clone(),
            })
        })
        .unwrap();
        assert_eq!(shown.phase, UpdatePhase::Failed);
        assert_eq!(shown.message, job.message);

        // A receipt that changed since the judgement proves nothing.
        state.receipt("pending.json");
        assert!(!settle_as_completed(&state.path, &job, &proof).unwrap());
        assert_eq!(state.recorded().phase, UpdatePhase::Failed);

        // Nor does a job rewritten since.
        state.receipt("recovery.json");
        let mut later = job.clone();
        later.message.push_str(" Retried.");
        write_job(&state.path, &later).unwrap();
        assert!(!settle_as_completed(&state.path, &job, &proof).unwrap());
        assert_eq!(state.recorded().message, later.message);
        assert!(!state.path.join(format!("{JOB}.complete")).exists());
    }
}

/// The target's daemon settles an older worker's false failure once that
/// worker finishes, from its own receipt, without a window.
#[cfg(feature = "host")]
#[test]
fn the_targets_daemon_settles_an_older_workers_failure() {
    use std::os::unix::fs::PermissionsExt;
    const JOB: &str = "467204f6-b633-4600-b92d-afd4a95547f8";
    let directory = tempfile::tempdir().unwrap();
    let prefix = directory.path().canonicalize().unwrap();
    fs::write(
        prefix.join(".cagents-install-root"),
        b"cagents install root\n",
    )
    .unwrap();
    let bin = prefix.join("versions/0.2.4/bin");
    fs::create_dir_all(&bin).unwrap();
    for executable in ["cagents", "cagents-ui", "cagentsd"] {
        fs::write(bin.join(executable), b"fixture").unwrap();
    }
    installed::write_dictation_fixture(&bin);
    std::os::unix::fs::symlink("versions/0.2.4", prefix.join("current")).unwrap();
    let layout = locate(&bin.join("cagentsd")).unwrap();
    let state = prefix.join(".update");
    fs::create_dir(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/update-e8bbb84f2-reached-target");
    let write = |path: PathBuf, name: &str| {
        fs::write(&path, fs::read(fixture.join(name)).unwrap()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    };
    write(recovery::census_path(&state, JOB), "census.json");
    write(recovery::outcome_path(&state, JOB), "pending.json");
    let mut job = UpdateJob {
        id: JOB.into(),
        version: "0.2.4".into(),
        phase: UpdatePhase::Installing,
        message: "Checkpointing sessions and switching the installation".into(),
        log_path: state.join(format!("{JOB}.log")),
        confirmation: None,
        refusal: None,
        in_flight: Vec::new(),
        recorded_by: None,
    };
    write_job(&state, &job).unwrap();
    let recorded = || -> UpdateJob {
        serde_json::from_slice(&fs::read(state.join("status.json")).unwrap()).unwrap()
    };
    write(recovery::outcome_path(&state, JOB), "recovery.json");
    let serving = match recovery::read_receipt(&state, JOB).unwrap() {
        recovery::Reading::Usable(serving) => serving,
        other => panic!("{other:?}"),
    };
    write(recovery::outcome_path(&state, JOB), "pending.json");

    let settle = |proof: &crate::model::HostSessionProof| {
        settle_after_worker(
            &layout,
            &state,
            proof,
            #[cfg(target_os = "macos")]
            CutoverStartupCheckpoint::Absent,
            #[cfg(target_os = "macos")]
            || unreachable!("legacy receipts do not inspect a cutover roster"),
        )
        .unwrap()
    };
    let step = || settle(&serving);
    job.phase = UpdatePhase::Failed;
    job.message = "The confirmed successor does not serve this update's matched protocol".into();
    write_job(&state, &job).unwrap();

    // The older worker left its placeholder: nothing proved the service.
    assert_eq!(step(), None);
    assert_eq!(recorded().phase, UpdatePhase::Failed);
    // Its receipt names a daemon that has since restarted.
    write(recovery::outcome_path(&state, JOB), "recovery.json");
    let mut restarted = serving.clone();
    restarted.host_incarnation = crate::model::HostIncarnation::new("restarted");
    assert_eq!(settle(&restarted), None);
    assert_eq!(recorded().phase, UpdatePhase::Failed);
    // A worker that records its own target release reports its own verdict.
    job.recorded_by = Some("0.2.4".into());
    write_job(&state, &job).unwrap();
    assert_eq!(step(), None);
    assert_eq!(recorded().phase, UpdatePhase::Failed);
    // An intentional refusal never settles to Complete.
    job.recorded_by = Some("0.2.3".into());
    job.refusal = Some(impact::Refusal {
        sessions: vec![],
        blockers: vec!["refused".into()],
        expired: false,
    });
    write_job(&state, &job).unwrap();
    assert_eq!(step(), None);
    assert_eq!(recorded().phase, UpdatePhase::Failed);
    job.refusal = None;
    // An older worker (e.g. 0.2.3 -> 0.2.4, with recorded_by set) DOES
    // settle structurally once current + live proof + Usable receipt match.
    job.message = "stale failure from older worker".into();
    write_job(&state, &job).unwrap();

    // An active worker can replace its placeholder with the exact
    // serving proof. The same waiter must use that final receipt.
    thread::scope(|scope| {
        let worker = acquire_lock(&state).unwrap();
        write(recovery::outcome_path(&state, JOB), "pending.json");
        let (waiting, started) = std::sync::mpsc::channel();
        let (settled, verdict) = std::sync::mpsc::channel();
        scope.spawn(move || {
            waiting.send(()).unwrap();
            settled.send(step()).unwrap();
        });
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(
            verdict.recv_timeout(Duration::from_millis(100)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        write(recovery::outcome_path(&state, JOB), "recovery.json");
        drop(worker);
        assert_eq!(
            verdict.recv_timeout(Duration::from_secs(5)).unwrap(),
            Some(JOB.into())
        );
    });
    let settled = recorded();
    assert_eq!(settled.phase, UpdatePhase::Complete);
    assert_eq!(settled.version, "0.2.4");
    assert!(settled.refusal.is_none());
    assert!(
        !serde_json::to_value(&settled)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("refusal")
    );
    let history: serde_json::Value =
        serde_json::from_slice(&fs::read(state.join(format!("{JOB}.settled.json"))).unwrap())
            .unwrap();
    assert_eq!(history["recorded"]["message"], job.message.as_str());
    assert!(state.join(format!("{JOB}.complete")).is_file());
    // Settled for good: a later daemon finds nothing to do.
    assert_eq!(settle(&restarted), None);
    assert_eq!(recorded().phase, UpdatePhase::Complete);
}

#[test]
fn pane_inspection_allows_benign_churn_and_rejects_newly_blocking_sessions() {
    let proof = crate::model::HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("host-1"),
        boot_id: crate::model::BootId::new("boot-1"),
        host_incarnation: crate::model::HostIncarnation::new("inc-1"),
    };
    let session = |id: crate::model::TerminalId,
                   disposition: impact::Disposition,
                   reason: impact::SessionCause| impact::SessionImpact {
        id,
        kind: impact::SessionKind::NativeChat,
        title: "chat".into(),
        identity: format!("ident-{id}"),
        disposition,
        reason,
        interrupted_subagents: vec![],
        paired_input_pending: false,
        input_only_consent: None,
    };
    let idle_id = crate::model::TerminalId::new();
    let active_id = crate::model::TerminalId::new();
    let base_preview =
        |sessions: Vec<impact::SessionImpact>, blockers: Vec<String>| impact::Preview {
            from_version: "0.2.15".into(),
            windows: 1,
            stopped: vec![],
            stopped_windows: vec![],
            labels: Default::default(),
            editors: vec![],
            candidate: impact::Candidate {
                version: "0.2.16".into(),
                protocol: 210,
                digest: "digest".into(),
            },
            replaces_daemon: true,
            daemon: Some(impact::DaemonImpact {
                policy: impact::Policy::WhenIdle,
                capability: crate::terminal_ipc::ShutdownCapability {
                    proof: proof.clone(),
                    token: "tok".into(),
                    inventory_generation: 1,
                    live_terminals: 0,
                    background_subagents: 0,
                    background_identity: String::new(),
                    expires_at_unix_ms: i64::MAX,
                },
                blockers,
                sessions,
            }),
        };

    let confirmed = base_preview(
        vec![
            session(
                idle_id,
                impact::Disposition::Resumes,
                impact::SessionCause::Detail("resumes".into()),
            ),
            session(
                active_id,
                impact::Disposition::WaitsForIdle,
                impact::SessionCause::PendingDelivery,
            ),
        ],
        vec![],
    );

    // Benign churn: idle chat retired and active turn finished (-> Resumes).
    let benign = base_preview(
        vec![
            session(
                active_id,
                impact::Disposition::Resumes,
                impact::SessionCause::Detail("resumes".into()),
            ),
            session(
                crate::model::TerminalId::new(),
                impact::Disposition::Continues,
                impact::SessionCause::Detail("continues".into()),
            ),
        ],
        vec![],
    );
    assert!(pane_inspection_remains_covered(&confirmed, &benign));

    // Newly blocking active session appeared -> MUST reject.
    let new_blocker_session = base_preview(
        vec![
            session(
                active_id,
                impact::Disposition::Resumes,
                impact::SessionCause::Detail("resumes".into()),
            ),
            session(
                crate::model::TerminalId::new(),
                impact::Disposition::WaitsForIdle,
                impact::SessionCause::PendingDelivery,
            ),
        ],
        vec![],
    );
    assert!(!pane_inspection_remains_covered(
        &confirmed,
        &new_blocker_session
    ));

    // New daemon blocker appeared -> MUST reject.
    let new_daemon_blocker = base_preview(
        vec![session(
            active_id,
            impact::Disposition::Resumes,
            impact::SessionCause::Detail("resumes".into()),
        )],
        vec!["new blocker".into()],
    );
    assert!(!pane_inspection_remains_covered(
        &confirmed,
        &new_daemon_blocker
    ));

    // Existing session gaining an unconfirmed agent-run warning -> MUST reject.
    let escalated_warning = base_preview(
        vec![session(
            active_id,
            impact::Disposition::Resumes,
            impact::SessionCause::AgentRunUnconfirmed {
                queued_prompts: impact::QueuedPrompts::None,
            },
        )],
        vec![],
    );
    assert!(!pane_inspection_remains_covered(
        &confirmed,
        &escalated_warning
    ));

    // Existing session whose process identity changed -> MUST reject.
    let mut changed_identity = session(
        active_id,
        impact::Disposition::Resumes,
        impact::SessionCause::Detail("resumes".into()),
    );
    changed_identity.identity = "different-process".into();
    assert!(!pane_inspection_remains_covered(
        &confirmed,
        &base_preview(vec![changed_identity], vec![])
    ));

    // Duplicate (id, kind) in observed sessions -> MUST reject.
    let dup = session(
        active_id,
        impact::Disposition::Resumes,
        impact::SessionCause::Detail("resumes".into()),
    );
    assert!(!pane_inspection_remains_covered(
        &confirmed,
        &base_preview(vec![dup.clone(), dup], vec![])
    ));
}

#[test]
fn preview_uncovered_names_top_level_and_session_gaps() {
    let proof = crate::model::HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("host-1"),
        boot_id: crate::model::BootId::new("boot-1"),
        host_incarnation: crate::model::HostIncarnation::new("inc-1"),
    };
    let chat_id = crate::model::TerminalId::new();
    let console_id = crate::model::TerminalId::new();
    let base = impact::Preview {
        from_version: "0.2.15".into(),
        windows: 1,
        stopped: vec![],
        stopped_windows: vec![],
        labels: source_inspection::ReviewInventory {
            names: [(console_id, "build shell".into())].into_iter().collect(),
            details: source_inspection::ReviewDetails {
                console_capabilities: [(
                    console_id,
                    source_inspection::ConsoleReview {
                        kind: impact::SessionKind::Terminal,
                        capability: source_inspection::ConsoleCapability::Reconnects,
                    },
                )]
                .into_iter()
                .collect(),
                ..Default::default()
            },
            ..Default::default()
        },
        editors: vec![],
        candidate: impact::Candidate {
            version: "0.2.16".into(),
            protocol: 210,
            digest: "digest-a".into(),
        },
        replaces_daemon: true,
        daemon: Some(impact::DaemonImpact {
            policy: impact::Policy::WhenIdle,
            capability: crate::terminal_ipc::ShutdownCapability {
                proof,
                token: "tok".into(),
                inventory_generation: 1,
                live_terminals: 0,
                background_subagents: 0,
                background_identity: String::new(),
                expires_at_unix_ms: i64::MAX,
            },
            blockers: vec![],
            sessions: vec![impact::SessionImpact {
                id: chat_id,
                kind: impact::SessionKind::NativeChat,
                title: "Release triage".into(),
                identity: "ident-1".into(),
                disposition: impact::Disposition::Resumes,
                reason: impact::SessionCause::Detail("resumes".into()),
                interrupted_subagents: vec![],
                paired_input_pending: false,
                input_only_consent: None,
            }],
        }),
    };
    assert_eq!(base.uncovered(&base), None);

    let mut stopped_pane = base.clone();
    stopped_pane.stopped.push(source_inspection::StoppedPane {
        pane: crate::model::TerminalId::new(),
        kind: source_inspection::StoppedKind::Terminal,
        label: "deploy shell".into(),
        reason: "cannot reconnect".into(),
        recovery: "reopen".into(),
    });
    let gap = base.uncovered(&stopped_pane).expect("stopped pane gap");
    assert!(gap.contains("deploy shell"), "gap: {gap}");

    let mut stopped_window = base.clone();
    stopped_window
        .stopped_windows
        .push(source_inspection::StoppedWindow {
            window: 2,
            reason: "unsaved state".into(),
            recovery: "reopen".into(),
        });
    let gap = base.uncovered(&stopped_window).expect("stopped window gap");
    assert!(gap.contains("window 2"), "gap: {gap}");

    let mut blocked_console = base.clone();
    blocked_console
        .labels
        .details
        .console_capabilities
        .get_mut(&console_id)
        .unwrap()
        .capability = source_inspection::ConsoleCapability::Blocked;
    let gap = base.uncovered(&blocked_console).expect("console gap");
    assert!(gap.contains("build shell"), "gap: {gap}");
    let gap = pane_inspection_gap(&base, &blocked_console).expect("pane gap");
    assert!(gap.contains("build shell"), "gap: {gap}");

    let mut changed_candidate = base.clone();
    changed_candidate.candidate.version = "0.2.17".into();
    let gap = base.uncovered(&changed_candidate).expect("candidate gap");
    assert!(gap.contains("0.2.17"), "gap: {gap}");

    let mut changed_session = base.clone();
    changed_session.daemon.as_mut().unwrap().sessions[0].identity = "ident-2".into();
    let gap = base.uncovered(&changed_session).expect("session gap");
    assert!(gap.contains("Release triage"), "gap: {gap}");
}

#[test]
fn widening_session_during_pane_inspection_returns_to_review_naming_the_session() {
    let state = tempfile::tempdir().unwrap();
    let job_id = uuid::Uuid::new_v4().to_string();
    let log_path = state.path().join(format!("{job_id}.log"));
    fs::write(&log_path, b"").unwrap();
    confirmation::initialize(state.path(), &job_id).unwrap();

    let mut job = UpdateJob {
        id: job_id.clone(),
        version: "0.2.16".into(),
        phase: UpdatePhase::Verifying,
        message: "Verifying".into(),
        log_path: log_path.clone(),
        confirmation: None,
        refusal: None,
        in_flight: Vec::new(),
        recorded_by: None,
    };
    write_job(state.path(), &job).unwrap();

    let proof = crate::model::HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("host-1"),
        boot_id: crate::model::BootId::new("boot-1"),
        host_incarnation: crate::model::HostIncarnation::new("inc-1"),
    };
    let alpha_id = crate::model::TerminalId::new();
    let beta_id = crate::model::TerminalId::new();
    let make_session =
        |id: crate::model::TerminalId,
         title: &str,
         disposition: impact::Disposition,
         reason: impact::SessionCause| impact::SessionImpact {
            id,
            kind: impact::SessionKind::NativeChat,
            title: title.into(),
            identity: format!("ident-{id}"),
            disposition,
            reason,
            interrupted_subagents: vec![],
            paired_input_pending: false,
            input_only_consent: None,
        };
    let make_preview = |sessions: Vec<impact::SessionImpact>| impact::Preview {
        from_version: "0.2.15".into(),
        windows: 1,
        stopped: vec![],
        stopped_windows: vec![],
        labels: Default::default(),
        editors: vec![],
        candidate: impact::Candidate {
            version: "0.2.16".into(),
            protocol: 210,
            digest: "digest".into(),
        },
        replaces_daemon: true,
        daemon: Some(impact::DaemonImpact {
            policy: impact::Policy::Interrupt,
            capability: crate::terminal_ipc::ShutdownCapability {
                proof: proof.clone(),
                token: "tok".into(),
                inventory_generation: 1,
                live_terminals: 0,
                background_subagents: 0,
                background_identity: String::new(),
                expires_at_unix_ms: i64::MAX,
            },
            blockers: vec![],
            sessions,
        }),
    };

    let initial = make_preview(vec![
        make_session(
            alpha_id,
            "Alpha research",
            impact::Disposition::Resumes,
            impact::SessionCause::Detail("resumes".into()),
        ),
        make_session(
            beta_id,
            "Beta deploy",
            impact::Disposition::Resumes,
            impact::SessionCause::Detail("resumes".into()),
        ),
    ]);
    let widened = make_preview(vec![
        make_session(
            alpha_id,
            "Alpha research",
            impact::Disposition::Resumes,
            impact::SessionCause::AgentRunUnconfirmed {
                queued_prompts: impact::QueuedPrompts::None,
            },
        ),
        make_session(
            beta_id,
            "Beta deploy",
            impact::Disposition::Resumes,
            impact::SessionCause::Detail("resumes".into()),
        ),
    ]);
    // After re-confirmation, Beta deploy retires cleanly (shrinking impact).
    let settled = make_preview(vec![make_session(
        alpha_id,
        "Alpha research",
        impact::Disposition::Resumes,
        impact::SessionCause::AgentRunUnconfirmed {
            queued_prompts: impact::QueuedPrompts::None,
        },
    )]);

    let released_guards = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    struct DropCounter(std::sync::Arc<std::sync::atomic::AtomicUsize>);
    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    let state_dir = state.path().to_path_buf();
    let released_for_worker = released_guards.clone();
    let worker = std::thread::spawn(move || {
        let mut attempt = 0usize;
        let current = std::cell::RefCell::new(initial);
        let result = confirm_and_inspect_panes(
            &state_dir,
            &mut job,
            true,
            &mut (),
            (),
            |_, _, _| Ok(current.borrow().clone()),
            |_, job, _confirmed, _drain| {
                attempt += 1;
                set_phase(
                    &state_dir,
                    job,
                    UpdatePhase::ClosingWindows,
                    "Saving and closing all application windows",
                )?;
                let guard = DropCounter(released_for_worker.clone());
                if attempt == 1 {
                    *current.borrow_mut() = widened.clone();
                    Ok((widened.clone(), (), guard))
                } else {
                    Ok((settled.clone(), (), guard))
                }
            },
        );
        (result.map(|(confirmed, _, _)| confirmed), attempt)
    });

    let wait_for_review = |seen_nonce: Option<&str>| -> (UpdateJob, String) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(Some(current)) = read_job(state.path())
                && current.phase == UpdatePhase::AwaitingConfirmation
                && let Some(confirmation) = current.active_confirmation()
                && seen_nonce != Some(confirmation.nonce.as_str())
            {
                let nonce = confirmation.nonce.clone();
                return (current, nonce);
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for review"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    };

    let (_first_job, first_nonce) = wait_for_review(None);
    confirmation::decide_at(
        state.path(),
        &job_id,
        &first_nonce,
        confirmation::Choice::Confirm,
    )
    .unwrap();

    let (second_job, second_nonce) = wait_for_review(Some(&first_nonce));
    assert_eq!(second_job.phase, UpdatePhase::AwaitingConfirmation);
    assert!(
        second_job.message.contains("Alpha research"),
        "renewed review message should name the changed session: {}",
        second_job.message
    );
    assert_eq!(
        released_guards.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "prepared window guard must be released before re-review"
    );
    let log_text = fs::read_to_string(&log_path).unwrap();
    assert!(
        log_text.contains("Alpha research"),
        "job log should name the changed session: {log_text}"
    );

    confirmation::decide_at(
        state.path(),
        &job_id,
        &second_nonce,
        confirmation::Choice::Confirm,
    )
    .unwrap();

    let (result, attempts) = worker.join().unwrap();
    let confirmed = result.expect("renewed review should succeed even when Beta retires");
    assert_eq!(attempts, 2);
    assert_eq!(confirmed.daemon.unwrap().sessions.len(), 2);
}

/// When the background service of [`update_reviewed_again`] runs. It always
/// does once windows are being saved.
#[derive(Clone, Copy, Debug)]
enum Service {
    Throughout,
    /// Not yet at the first review.
    StartsLate,
    /// Gone from the moment the update was told to wait.
    Restarts,
}

/// A review of an update for one chat, by who owns it, whether its background
/// service runs and whether the chat is working.
fn one_chat_review(
    chat: crate::model::TerminalId,
    owner: &str,
    policy: impact::Policy,
    served: bool,
    working: bool,
) -> impact::Preview {
    impact::Preview {
        from_version: "0.2.15".into(),
        windows: 1,
        stopped: vec![],
        stopped_windows: vec![],
        labels: Default::default(),
        editors: vec![],
        candidate: impact::Candidate {
            version: "0.2.16".into(),
            protocol: 210,
            digest: "digest".into(),
        },
        replaces_daemon: served,
        daemon: served.then(|| impact::DaemonImpact {
            policy,
            capability: crate::terminal_ipc::ShutdownCapability {
                proof: proof(),
                token: "tok".into(),
                inventory_generation: 1,
                live_terminals: 0,
                background_subagents: 0,
                background_identity: String::new(),
                expires_at_unix_ms: i64::MAX,
            },
            blockers: vec![],
            sessions: vec![impact::SessionImpact {
                id: chat,
                kind: impact::SessionKind::NativeChat,
                title: "Alpha research".into(),
                identity: owner.into(),
                disposition: match (working, policy) {
                    (false, _) => impact::Disposition::Resumes,
                    (true, impact::Policy::WhenIdle) => impact::Disposition::WaitsForIdle,
                    (true, impact::Policy::Interrupt) => impact::Disposition::Interrupted,
                },
                reason: impact::SessionCause::Detail("Finishing its turn".into()),
                interrupted_subagents: vec![],
                paired_input_pending: false,
                input_only_consent: None,
            }],
        }),
    }
}

/// An update whose chat starts working while its windows are being saved, and
/// finishes once the update waits for it. A file named `replaced` gives the
/// chat another owner, which renews the review shown.
fn update_reviewed_again(
    state: &Path,
    service: Service,
) -> (
    UpdateJob,
    std::thread::JoinHandle<(Result<impact::Preview, UpdateError>, usize)>,
) {
    let id = uuid::Uuid::new_v4().to_string();
    let log_path = state.join(format!("{id}.log"));
    fs::write(&log_path, b"").unwrap();
    confirmation::initialize(state, &id).unwrap();
    let initial = UpdateJob {
        id,
        version: "0.2.16".into(),
        phase: UpdatePhase::Verifying,
        message: "Verifying".into(),
        log_path,
        confirmation: None,
        refusal: None,
        in_flight: Vec::new(),
        recorded_by: None,
    };
    write_job(state, &initial).unwrap();
    let chat = crate::model::TerminalId::new();
    let replaced = state.join("replaced");
    let preview = move |policy: impact::Policy, served: bool, working: bool| {
        let owner = if replaced.exists() { "beta" } else { "alpha" };
        one_chat_review(chat, owner, policy, served, working)
    };
    let state = state.to_path_buf();
    let mut job = initial.clone();
    let worker = std::thread::spawn(move || {
        let working = std::cell::Cell::new(false);
        let mut attempts = 0;
        let result = confirm_and_inspect_panes(
            &state,
            &mut job,
            true,
            &mut (),
            (),
            |_, policy, _| {
                if read_job(&state)?
                    .is_some_and(|published| published.phase == UpdatePhase::WaitingForIdle)
                {
                    working.set(false);
                }
                let served = match service {
                    Service::Throughout => true,
                    Service::StartsLate => false,
                    Service::Restarts => policy == impact::Policy::Interrupt,
                } || state.join("attempted").exists();
                Ok(preview(policy, served, working.get()))
            },
            |_, job, confirmed, _drain| {
                attempts += 1;
                working.set(attempts == 1);
                set_phase(
                    &state,
                    job,
                    UpdatePhase::ClosingWindows,
                    "Saving and closing all application windows",
                )?;
                fs::write(state.join("attempted"), b"")?;
                let policy = confirmed
                    .daemon
                    .as_ref()
                    .map_or(impact::Policy::WhenIdle, |daemon| daemon.policy);
                Ok((preview(policy, true, working.get()), (), ()))
            },
        );
        job.phase = if result.is_ok() {
            UpdatePhase::Complete
        } else {
            UpdatePhase::Failed
        };
        job.confirmation = None;
        write_job(&state, &job).unwrap();
        (result.map(|(confirmed, (), ())| confirmed), attempts)
    });
    (initial, worker)
}

/// A review that opens again shows what the last answer chose, which waits
/// for the chat that started working, instead of offering to interrupt it.
#[test]
fn a_renewed_review_keeps_the_choice_to_wait() {
    let state = tempfile::tempdir().unwrap();
    let (job, worker) = update_reviewed_again(state.path(), Service::Throughout);
    let review = |seen: &[String]| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(Some(current)) = read_job(state.path())
                && current.phase == UpdatePhase::AwaitingConfirmation
                && let Some(confirmation) = current.active_confirmation()
                && !seen.contains(&confirmation.nonce)
            {
                let policy = confirmation.preview.daemon.as_ref().unwrap().policy;
                return (confirmation.nonce.clone(), policy);
            }
            assert!(Instant::now() < deadline, "timed out waiting for review");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let decide = |nonce: &str, choice| {
        confirmation::decide_at(state.path(), &job.id, nonce, choice).unwrap();
    };

    let (first, policy) = review(&[]);
    assert_eq!(policy, confirmation::DEFAULT_POLICY);
    decide(
        &first,
        confirmation::Choice::Policy(impact::Policy::WhenIdle),
    );
    let (chosen, policy) = review(std::slice::from_ref(&first));
    assert_eq!(policy, impact::Policy::WhenIdle);
    decide(&chosen, confirmation::Choice::Confirm);

    let (renewed, policy) = review(&[first, chosen]);
    assert_eq!(policy, impact::Policy::WhenIdle);
    decide(&renewed, confirmation::Choice::Confirm);
    let (result, attempts) = worker.join().unwrap();
    assert_eq!(attempts, 2);
    assert_eq!(
        result.unwrap().daemon.unwrap().policy,
        impact::Policy::WhenIdle
    );
}

/// `--yes --wait-for-idle` answers for a person who is not there, so it never
/// confirms a review that would interrupt a chat, however many it is shown.
#[test]
fn an_unattended_wait_never_confirms_an_interruption() {
    struct Terminal {
        state: PathBuf,
        output: Vec<u8>,
        confirmed: Vec<Option<impact::Policy>>,
        /// Renew the review just before the first choice to wait reaches it.
        renews: bool,
        deadline: Instant,
    }
    impl Write for Terminal {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.output.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl TerminalReview for Terminal {
        fn status(&mut self) -> Result<Option<UpdateJob>, UpdateError> {
            read_job(&self.state)
        }
        fn decide(
            &mut self,
            job: &str,
            nonce: &str,
            choice: UpdateChoice,
        ) -> Result<(), UpdateError> {
            if matches!(choice, UpdateChoice::Policy(_)) && std::mem::take(&mut self.renews) {
                fs::write(self.state.join("replaced"), b"")?;
                while self
                    .status()?
                    .unwrap()
                    .active_confirmation()
                    .is_some_and(|confirmation| confirmation.nonce == nonce)
                {
                    self.pause(self.deadline);
                }
                let refused = confirmation::decide_at(&self.state, job, nonce, choice);
                assert!(matches!(refused, Err(UpdateError::DecisionExpired)));
                return refused;
            }
            if matches!(choice, UpdateChoice::Confirm) {
                let shown = self.status()?.unwrap();
                let confirmation = shown.active_confirmation().unwrap();
                assert_eq!(confirmation.nonce, nonce);
                self.confirmed.push(
                    confirmation
                        .preview
                        .daemon
                        .as_ref()
                        .map(|daemon| daemon.policy),
                );
            }
            confirmation::decide_at(&self.state, job, nonce, choice)
        }
        fn cancel(&mut self, _: &str) -> Result<bool, UpdateError> {
            panic!("nobody cancelled")
        }
        fn read_line(&mut self, _: &mut String) -> io::Result<usize> {
            panic!("nobody is there to answer")
        }
        fn is_terminal(&self) -> bool {
            false
        }
        fn interrupted(&self) -> bool {
            false
        }
        fn pause(&mut self, _deadline: Instant) {
            assert!(Instant::now() < self.deadline, "the update stalled");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    // Without a background service the first review has no turns to treat
    // either way, nor has one it left; the choice still holds for the review
    // that finds it running, and for one that replaced the review it answered.
    for (service, renews) in [
        (Service::Throughout, false),
        (Service::StartsLate, false),
        (Service::Restarts, false),
        (Service::Throughout, true),
    ] {
        let state = tempfile::tempdir().unwrap();
        let (job, worker) = update_reviewed_again(state.path(), service);
        let mut terminal = Terminal {
            state: state.path().to_path_buf(),
            output: Vec::new(),
            confirmed: Vec::new(),
            renews,
            deadline: Instant::now() + Duration::from_secs(10),
        };
        drive_terminal_review_with(job, true, impact::Policy::WhenIdle, &mut terminal).unwrap();
        let (result, attempts) = worker.join().unwrap();
        result.unwrap();
        assert_eq!(attempts, 2);
        assert_eq!(
            terminal.confirmed,
            [
                matches!(service, Service::Throughout).then_some(impact::Policy::WhenIdle),
                Some(impact::Policy::WhenIdle)
            ],
            "{service:?}, renewed: {renews}: {}",
            String::from_utf8_lossy(&terminal.output)
        );
    }
}

/// A command beside the app may join a wait that someone confirmed there. With
/// no choice of its own it keeps theirs in the next review; told to wait, it
/// asks for that again after they chose to interrupt.
#[test]
fn a_wait_confirmed_elsewhere_settles_only_an_unmade_choice() {
    struct Terminal {
        reviews: std::collections::VecDeque<UpdateJob>,
        /// Each answer: a policy it chose, or none for a confirmation.
        answers: Vec<Option<impact::Policy>>,
    }
    impl Terminal {
        fn next(&mut self) {
            if self.reviews.len() > 1 {
                self.reviews.pop_front();
            }
        }
    }
    impl Write for Terminal {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl TerminalReview for Terminal {
        fn status(&mut self) -> Result<Option<UpdateJob>, UpdateError> {
            Ok(self.reviews.front().cloned())
        }
        fn decide(
            &mut self,
            _: &str,
            nonce: &str,
            choice: UpdateChoice,
        ) -> Result<(), UpdateError> {
            let shown = self.reviews[0].active_confirmation().unwrap();
            assert_eq!(shown.nonce, nonce);
            self.answers.push(match choice {
                UpdateChoice::Policy(policy) => Some(policy),
                UpdateChoice::Confirm => None,
                other => panic!("unexpected answer: {other:?}"),
            });
            self.next();
            Ok(())
        }
        fn cancel(&mut self, _: &str) -> Result<bool, UpdateError> {
            panic!("nobody cancelled")
        }
        fn read_line(&mut self, _: &mut String) -> io::Result<usize> {
            panic!("nobody is there to answer")
        }
        fn is_terminal(&self) -> bool {
            false
        }
        fn interrupted(&self) -> bool {
            false
        }
        fn pause(&mut self, _deadline: Instant) {
            self.next();
        }
    }

    use impact::Policy::{Interrupt, WhenIdle};
    let chat = crate::model::TerminalId::new();
    let job = |phase, nonce: &str, policy: Option<impact::Policy>| UpdateJob {
        id: "job".into(),
        version: "0.2.16".into(),
        phase,
        message: String::new(),
        log_path: PathBuf::new(),
        confirmation: policy.map(|policy| confirmation::Confirmation {
            nonce: nonce.into(),
            stop: None,
            terminal_command: None,
            preview: one_chat_review(chat, "alpha", policy, true, true),
            expires_at_unix_ms: confirmation::now_ms() + 60_000,
        }),
        refusal: None,
        in_flight: Vec::new(),
        recorded_by: None,
    };
    let waiting = |policy| job(UpdatePhase::WaitingForIdle, "elsewhere", Some(policy));
    let asked = |nonce, policy| job(UpdatePhase::AwaitingConfirmation, nonce, Some(policy));
    let complete = job(UpdatePhase::Complete, "", None);

    for (policy, reviews, answers) in [
        (
            Interrupt,
            vec![waiting(WhenIdle), asked("renewed", WhenIdle)],
            vec![None],
        ),
        (
            WhenIdle,
            vec![
                waiting(Interrupt),
                asked("renewed", Interrupt),
                asked("chosen", WhenIdle),
            ],
            vec![Some(WhenIdle), None],
        ),
    ] {
        let mut terminal = Terminal {
            reviews: reviews.into_iter().chain([complete.clone()]).collect(),
            answers: Vec::new(),
        };
        let initial = terminal.reviews[0].clone();
        drive_terminal_review_with(initial, true, policy, &mut terminal).unwrap();
        assert_eq!(terminal.answers, answers, "asked for {policy:?}");
    }
}
