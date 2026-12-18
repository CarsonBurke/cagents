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
        "Update installed; cagents 0.2.16 verified its terminal service"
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
