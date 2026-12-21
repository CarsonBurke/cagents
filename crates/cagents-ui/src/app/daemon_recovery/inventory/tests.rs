use super::*;
use crate::{
    model::{HostIncarnation, HostSessionId, LaunchRecipe, TerminalContinuity},
    terminal::ipc::{
        ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ProtocolError, ServerEnvelope,
        ServerMessage, ServerResponse, StartupState, TerminalLineage, TerminalLineageEvidence,
        read_frame, write_frame,
    },
};
use std::{
    io,
    os::unix::net::{UnixListener, UnixStream},
    sync::atomic::{AtomicBool, AtomicUsize},
    thread,
    time::Duration,
};

struct DaemonCounters {
    connects: AtomicUsize,
    inventory_starts: AtomicUsize,
    list_pages: AtomicUsize,
    lineage_requests: AtomicUsize,
    startup_state_requests: AtomicUsize,
    build_info_requests: AtomicUsize,
}

impl DaemonCounters {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            connects: AtomicUsize::new(0),
            inventory_starts: AtomicUsize::new(0),
            list_pages: AtomicUsize::new(0),
            lineage_requests: AtomicUsize::new(0),
            startup_state_requests: AtomicUsize::new(0),
            build_info_requests: AtomicUsize::new(0),
        })
    }

    fn snapshot(&self) -> (usize, usize, usize, usize, usize, usize) {
        (
            self.connects.load(Ordering::SeqCst),
            self.inventory_starts.load(Ordering::SeqCst),
            self.list_pages.load(Ordering::SeqCst),
            self.lineage_requests.load(Ordering::SeqCst),
            self.startup_state_requests.load(Ordering::SeqCst),
            self.build_info_requests.load(Ordering::SeqCst),
        )
    }
}

struct FakeDaemonState {
    proof: HostSessionProof,
    startup_state: StartupState,
    terminals: Vec<TerminalDescriptor>,
    /// Historical upgrade sources keyed by terminal ID for `ReadTerminalLineage`.
    lineage_sources: HashMap<TerminalId, Vec<TerminalSession>>,
    page_size: usize,
    /// Number of initial `ReadTerminalLineage` calls that fail with `TERMINAL_INVENTORY_CHANGED`.
    fail_lineage_once: usize,
}

struct FakeDaemon {
    socket: PathBuf,
    counters: Arc<DaemonCounters>,
    state: Arc<Mutex<FakeDaemonState>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl FakeDaemon {
    fn start(socket: PathBuf, initial: FakeDaemonState) -> Self {
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let counters = DaemonCounters::new();
        let state = Arc::new(Mutex::new(initial));
        let stop = Arc::new(AtomicBool::new(false));

        let counters_thread = Arc::clone(&counters);
        let state_thread = Arc::clone(&state);
        let stop_thread = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            let mut workers = Vec::new();
            while !stop_thread.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let counters = Arc::clone(&counters_thread);
                        let state = Arc::clone(&state_thread);
                        let stop = Arc::clone(&stop_thread);
                        workers.push(thread::spawn(move || {
                            serve_connection(stream, counters, state, stop);
                        }));
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
            for worker in workers {
                let _ = worker.join();
            }
        });

        Self {
            socket,
            counters,
            state,
            stop,
            handle: Some(handle),
        }
    }

    fn connect(&self) -> Result<ReadyDaemon, String> {
        ControlClient::connect(&self.socket)
            .map(|client| ReadyDaemon {
                socket: self.socket.clone(),
                client,
            })
            .map_err(|error| error.to_string())
    }
}

impl Drop for FakeDaemon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn serve_connection(
    mut stream: UnixStream,
    counters: Arc<DaemonCounters>,
    state: Arc<Mutex<FakeDaemonState>>,
    stop: Arc<AtomicBool>,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

    let connect = loop {
        if stop.load(Ordering::Acquire) {
            return;
        }
        match read_frame::<ClientEnvelope>(&mut stream) {
            Ok(Some(envelope)) => break envelope,
            Ok(None) => return,
            Err(crate::terminal::ipc::FrameError::Io(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(_) => return,
        }
    };
    assert!(matches!(connect.request, ClientRequest::Connect { .. }));
    counters.connects.fetch_add(1, Ordering::SeqCst);
    let pinned_proof = state.lock().unwrap().proof.clone();
    if write_frame(
        &mut stream,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(connect.request_id),
            proof: pinned_proof.clone(),
            message: ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: pinned_proof.clone(),
                    resumed: Vec::new(),
                },
            },
        },
    )
    .is_err()
    {
        return;
    }

    while !stop.load(Ordering::Acquire) {
        let request = match read_frame::<ClientEnvelope>(&mut stream) {
            Ok(Some(request)) => request,
            Ok(None) => return,
            Err(crate::terminal::ipc::FrameError::Io(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                // If the fake daemon's proof changed (simulating a restart),
                // notify and close this old connection just as a real daemon does.
                if state.lock().unwrap().proof != pinned_proof {
                    let _ = write_frame(
                        &mut stream,
                        &ServerEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id: None,
                            proof: pinned_proof.clone(),
                            message: ServerMessage::HostShuttingDown,
                        },
                    );
                    return;
                }
                continue;
            }
            Err(_) => return,
        };
        assert_eq!(request.proof.as_ref(), Some(&pinned_proof));
        let message = {
            let mut guard = state.lock().unwrap();
            match request.request {
                ClientRequest::ListPage { after } => {
                    counters.list_pages.fetch_add(1, Ordering::SeqCst);
                    if after.is_none() {
                        counters.inventory_starts.fetch_add(1, Ordering::SeqCst);
                    }
                    let mut sorted = guard.terminals.clone();
                    sorted.sort_by_key(|terminal| terminal.session.id);
                    let remaining: Vec<_> = sorted
                        .into_iter()
                        .filter(|terminal| after.is_none_or(|cursor| terminal.session.id > cursor))
                        .collect();
                    let page_size = guard.page_size.max(1);
                    let complete = remaining.len() <= page_size;
                    let page = remaining.into_iter().take(page_size).collect();
                    ServerMessage::Response {
                        response: ServerResponse::ListedPage {
                            terminals: page,
                            complete,
                        },
                    }
                }
                ClientRequest::ReadTerminalLineage { lineage, source } => {
                    counters.lineage_requests.fetch_add(1, Ordering::SeqCst);
                    if guard.fail_lineage_once > 0 {
                        guard.fail_lineage_once -= 1;
                        ServerMessage::Error(ProtocolError::new(
                            ProtocolErrorCode::NotAdmitted,
                            TERMINAL_INVENTORY_CHANGED,
                            true,
                        ))
                    } else {
                        let lineage_matches = guard.terminals.iter().any(|row| {
                            row.session.id == source.id
                                && row.lineage.is_some_and(|item| item.token == lineage)
                        });
                        if !lineage_matches {
                            ServerMessage::Error(ProtocolError::new(
                                ProtocolErrorCode::NotAdmitted,
                                TERMINAL_INVENTORY_CHANGED,
                                true,
                            ))
                        } else {
                            let matched =
                                guard.lineage_sources.get(&source.id).and_then(|sources| {
                                    sources
                                        .iter()
                                        .filter_map(|issued| {
                                            TerminalLineageEvidence::source_match(&source, issued)
                                                .map(|rank| (rank, issued))
                                        })
                                        .max_by_key(|(rank, _)| *rank)
                                        .map(|(_, issued)| issued.clone())
                                });
                            ServerMessage::Response {
                                response: ServerResponse::TerminalLineage(
                                    TerminalLineageEvidence {
                                        source: matched,
                                        relaunch: None,
                                    },
                                ),
                            }
                        }
                    }
                }
                ClientRequest::StartupState => {
                    counters
                        .startup_state_requests
                        .fetch_add(1, Ordering::SeqCst);
                    ServerMessage::Response {
                        response: ServerResponse::StartupState(guard.startup_state.clone()),
                    }
                }
                ClientRequest::BuildInfo => {
                    counters.build_info_requests.fetch_add(1, Ordering::SeqCst);
                    if matches!(guard.startup_state, StartupState::Ready) {
                        ServerMessage::Response {
                            response: ServerResponse::BuildInfo {
                                version: "test-daemon".into(),
                            },
                        }
                    } else {
                        ServerMessage::Error(ProtocolError::new(
                            ProtocolErrorCode::NotAdmitted,
                            "startup recovery retained original ownership",
                            true,
                        ))
                    }
                }
                other => panic!("unexpected recovery request: {other:?}"),
            }
        };
        if write_frame(
            &mut stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(request.request_id),
                proof: pinned_proof.clone(),
                message,
            },
        )
        .is_err()
        {
            return;
        }
    }
}

fn proof(incarnation: &str) -> HostSessionProof {
    HostSessionProof {
        host_session_id: HostSessionId::new(incarnation),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: HostIncarnation::new(incarnation),
    }
}

fn live_session(index: usize, proof: &HostSessionProof) -> TerminalSession {
    TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: LaunchRecipe {
            program: "/bin/sh".into(),
            arguments: vec!["-c".into(), format!("echo pane-{index}")],
            working_directory: PathBuf::from(format!("/tmp/project-{index}")),
            environment: Default::default(),
            unset_environment: Default::default(),
        },
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::DetachedSameBoot {
            host_session_id: proof.host_session_id.clone(),
            boot_id: proof.boot_id.clone(),
            host_incarnation: proof.host_incarnation.clone(),
        },
    }
}

fn descriptor(session: &TerminalSession) -> TerminalDescriptor {
    let mut descriptor = TerminalDescriptor::relaunchable(session.id, session.launch.clone(), None);
    descriptor.session = session.clone();
    descriptor
}

#[test]
fn twenty_live_initial_panes_share_one_connection_and_one_paged_inventory() {
    let dir = tempfile::tempdir().unwrap();
    let current = proof("retained");
    let sources: Vec<_> = (0..20).map(|i| live_session(i, &current)).collect();
    let terminals: Vec<_> = sources.iter().map(descriptor).collect();
    let daemon = FakeDaemon::start(
        dir.path().join("daemon.sock"),
        FakeDaemonState {
            proof: current.clone(),
            startup_state: StartupState::Ready,
            terminals,
            lineage_sources: HashMap::new(),
            page_size: 7,
            fail_lineage_once: 0,
        },
    );
    let inventory = RecoveryInventory::default();

    let mut attached_ids = Vec::new();
    for source in &sources {
        let (session, resolved_proof) =
            crate::app::terminal_launch::initial_terminal_from_inventory(
                source,
                &daemon.socket,
                &inventory,
                &sources,
            )
            .unwrap();
        assert_eq!(session, *source);
        assert_eq!(resolved_proof, current);
        attached_ids.push(session.id);
    }

    let expected_ids: Vec<_> = sources.iter().map(|s| s.id).collect();
    assert_eq!(attached_ids, expected_ids, "attachment order preserved");
    let (connects, inventory_starts, list_pages, lineage, startup_state, build_info) =
        daemon.counters.snapshot();
    assert_eq!(connects, 1, "one control connection shared across 20 panes");
    assert_eq!(
        inventory_starts, 1,
        "one paged inventory read across 20 panes"
    );
    assert_eq!(list_pages, 3, "20 panes at 7 per page = 3 pages total");
    assert_eq!(
        lineage, 0,
        "no lineage lookups for retained same-host panes"
    );
    assert_eq!(startup_state, 0);
    assert_eq!(build_info, 0);
}

#[test]
fn twenty_live_shared_panes_share_one_connection_and_one_paged_inventory() {
    let dir = tempfile::tempdir().unwrap();
    let current = proof("retained");
    let sources: Vec<_> = (0..20).map(|i| live_session(i, &current)).collect();
    let terminals: Vec<_> = sources.iter().map(descriptor).collect();
    let daemon = FakeDaemon::start(
        dir.path().join("daemon.sock"),
        FakeDaemonState {
            proof: current.clone(),
            startup_state: StartupState::Ready,
            terminals,
            lineage_sources: HashMap::new(),
            page_size: 6,
            fail_lineage_once: 0,
        },
    );
    let inventory = RecoveryInventory::default();

    for source in &sources {
        let (recovered, mode) = crate::app::terminal_launch::hosted_shared_terminal_from_inventory(
            &daemon.socket,
            source,
            &inventory,
            &sources,
            || daemon.connect(),
        )
        .unwrap();
        assert_eq!(recovered.session, *source);
        assert_eq!(recovered.expected_host.as_ref(), Some(&current));
        assert_eq!(mode, crate::app::TerminalStartMode::Attach(current.clone()));
    }

    let (connects, inventory_starts, list_pages, lineage, startup_state, build_info) =
        daemon.counters.snapshot();
    assert_eq!(connects, 1);
    assert_eq!(inventory_starts, 1);
    assert_eq!(list_pages, 4, "20 panes at 6 per page = 4 pages total");
    assert_eq!(lineage, 0);
    assert_eq!(startup_state, 0);
    assert_eq!(build_info, 0);
}

#[test]
fn upgraded_daemon_batches_inventory_and_lineage_lookups_once() {
    let dir = tempfile::tempdir().unwrap();
    let old = proof("before-upgrade");
    let current = proof("after-upgrade");

    let mut saved_sources = Vec::new();
    let mut terminals = Vec::new();
    let mut lineage_sources = HashMap::new();

    // 20 upgraded panes carrying the old proof; the daemon hosts them under `current`.
    for i in 0..20 {
        let saved = live_session(i, &old);
        let mut hosted = saved.clone();
        hosted.continuity = TerminalContinuity::DetachedSameBoot {
            host_session_id: current.host_session_id.clone(),
            boot_id: current.boot_id.clone(),
            host_incarnation: current.host_incarnation.clone(),
        };
        let mut desc = descriptor(&hosted);
        desc.lineage = Some(
            TerminalLineage::from_history(uuid::Uuid::new_v4(), std::slice::from_ref(&saved), &[])
                .unwrap(),
        );
        lineage_sources.insert(saved.id, vec![saved.clone()]);
        saved_sources.push(saved);
        terminals.push(desc);
    }

    // Add 1 pane already on `current` proof (with lineage metadata from an older
    // upgrade) and 1 proofless pane — neither should trigger `ReadTerminalLineage`.
    let already_current = live_session(100, &current);
    let mut already_desc = descriptor(&already_current);
    already_desc.lineage =
        Some(TerminalLineage::from_history(uuid::Uuid::new_v4(), &[], &[]).unwrap());
    terminals.push(already_desc);

    let mut proofless = live_session(101, &current);
    proofless.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: proofless.launch.clone(),
        last_exit: None,
    };
    let mut proofless_desc = descriptor(&live_session(101, &current));
    proofless_desc.session.id = proofless.id;
    proofless_desc.session.launch = proofless.launch.clone();
    proofless_desc.lineage =
        Some(TerminalLineage::from_history(uuid::Uuid::new_v4(), &[], &[]).unwrap());
    terminals.push(proofless_desc);

    // Include a duplicate of saved_sources[0] to verify deduplication.
    let mut window_sources = saved_sources.clone();
    window_sources.push(saved_sources[0].clone());
    window_sources.push(already_current.clone());
    window_sources.push(proofless.clone());

    let daemon = FakeDaemon::start(
        dir.path().join("daemon.sock"),
        FakeDaemonState {
            proof: current.clone(),
            startup_state: StartupState::Ready,
            terminals,
            lineage_sources,
            page_size: 8,
            fail_lineage_once: 0,
        },
    );
    let inventory = RecoveryInventory::default();

    for saved in &saved_sources {
        let snapshot = inventory
            .snapshot_for_sources(&daemon.socket, false, &window_sources, true, || {
                daemon.connect()
            })
            .unwrap();
        let expected = saved.continuity.live_proof().unwrap();
        let restored =
            recovery::adoptable_lineage(saved, &expected, &snapshot.proof, &snapshot.terminals)
                .unwrap()
                .expect("upgraded lineage resolved");
        assert_eq!(restored.session.id, saved.id);
        assert_eq!(
            restored.session.continuity.live_proof().as_ref(),
            Some(&current)
        );
    }

    // Exact proof checks remain intact: a forged/changed recipe on the same ID is refused.
    let mut tampered = saved_sources[0].clone();
    tampered.launch.working_directory = PathBuf::from("/tmp/tampered");
    let snapshot = inventory
        .snapshot_for_sources(&daemon.socket, false, &window_sources, true, || {
            daemon.connect()
        })
        .unwrap();
    let expected = tampered.continuity.live_proof().unwrap();
    assert!(
        recovery::adoptable_lineage(&tampered, &expected, &snapshot.proof, &snapshot.terminals)
            .is_err()
    );

    let (connects, inventory_starts, _pages, lineage, _startup, _build) =
        daemon.counters.snapshot();
    assert_eq!(connects, 1);
    assert_eq!(inventory_starts, 1);
    assert_eq!(
        lineage, 20,
        "exactly 20 lineage lookups: deduplicated, skipping current-proof and proofless sources"
    );
}

#[test]
fn omission_during_daemon_restoration_checks_admission_and_relists_once_ready() {
    let dir = tempfile::tempdir().unwrap();
    let current = proof("restoring");
    let sources: Vec<_> = (0..20).map(|i| live_session(i, &current)).collect();
    let initial_terminals: Vec<_> = sources[..18].iter().map(descriptor).collect();
    let daemon = FakeDaemon::start(
        dir.path().join("daemon.sock"),
        FakeDaemonState {
            proof: current.clone(),
            startup_state: StartupState::Restoring { awaiting: 2 },
            terminals: initial_terminals,
            lineage_sources: HashMap::new(),
            page_size: 10,
            fail_lineage_once: 0,
        },
    );
    let inventory = RecoveryInventory::default();

    // Panes 0..18 are listed and attach immediately even while daemon is restoring.
    for source in &sources[..18] {
        let (session, resolved_proof) =
            crate::app::terminal_launch::initial_terminal_from_inventory(
                source,
                &daemon.socket,
                &inventory,
                &sources,
            )
            .unwrap();
        assert_eq!(session, *source);
        assert_eq!(resolved_proof, current);
    }
    assert_eq!(daemon.counters.snapshot().0, 1, "1 connect");
    assert_eq!(daemon.counters.snapshot().1, 1, "1 initial inventory");
    assert_eq!(
        daemon.counters.snapshot().4,
        0,
        "0 StartupState checks so far"
    );

    // Pane 18 is omitted during restoration: must NOT prove absence!
    let err = crate::app::terminal_launch::initial_terminal_from_inventory(
        &sources[18],
        &daemon.socket,
        &inventory,
        &sources,
    )
    .unwrap_err();
    assert_eq!(
        err,
        crate::app::terminal_launch::RestoredAttachError::Retryable(
            recovery::TERMINALS_RESTORING.into()
        )
    );
    assert_eq!(daemon.counters.snapshot().4, 1, "checked StartupState");
    assert_eq!(
        daemon.counters.snapshot().1,
        1,
        "did not re-list while daemon still restoring"
    );

    // Daemon finishes restoring and now hosts all 20 panes.
    {
        let mut guard = daemon.state.lock().unwrap();
        guard.startup_state = StartupState::Ready;
        guard.terminals = sources.iter().map(descriptor).collect();
    }

    // Pane 19 sees omission in pre-admission cache -> checks admission -> Ready ->
    // refreshes post-admission inventory -> attaches Pane 19 on the same connection!
    let (session_19, _) = crate::app::terminal_launch::initial_terminal_from_inventory(
        &sources[19],
        &daemon.socket,
        &inventory,
        &sources,
    )
    .unwrap();
    assert_eq!(session_19, sources[19]);

    // Pane 18 retries and now attaches immediately from the refreshed post-admission inventory.
    let (session_18, _) = crate::app::terminal_launch::initial_terminal_from_inventory(
        &sources[18],
        &daemon.socket,
        &inventory,
        &sources,
    )
    .unwrap();
    assert_eq!(session_18, sources[18]);

    let (connects, inventory_starts, _pages, _lineage, startup_state, _build) =
        daemon.counters.snapshot();
    assert_eq!(connects, 1, "still 1 control connection");
    assert_eq!(
        inventory_starts, 2,
        "1 pre-admission inventory + 1 post-admission refresh"
    );
    assert_eq!(startup_state, 2, "1 Restoring + 1 Ready");
}

#[test]
fn twenty_disconnected_panes_confirm_absence_after_gate_without_per_pane_relisting() {
    let dir = tempfile::tempdir().unwrap();
    let current = proof("ready-empty");
    let sources: Vec<_> = (0..20).map(|i| live_session(i, &current)).collect();
    let daemon = FakeDaemon::start(
        dir.path().join("daemon.sock"),
        FakeDaemonState {
            proof: current.clone(),
            startup_state: StartupState::Ready,
            terminals: Vec::new(),
            lineage_sources: HashMap::new(),
            page_size: 10,
            fail_lineage_once: 0,
        },
    );

    // Case 1: StartupState gate (`initial_terminal_from_inventory`).
    let inventory = RecoveryInventory::default();
    for source in &sources {
        let outcome = crate::app::terminal_launch::initial_terminal_from_inventory(
            source,
            &daemon.socket,
            &inventory,
            &sources,
        );
        assert!(matches!(
            outcome,
            Err(crate::app::terminal_launch::RestoredAttachError::Unhosted { .. })
        ));
    }
    let (connects, inventory_starts, _pages, _lineage, startup_state, build_info) =
        daemon.counters.snapshot();
    assert_eq!(connects, 1);
    assert_eq!(inventory_starts, 2, "1 initial + 1 post-gate across all 20");
    assert_eq!(
        startup_state, 1,
        "1 StartupState check shared across all 20"
    );
    assert_eq!(build_info, 0);

    // Case 2: BuildInfo gate (saved_terminal post-gate confirmation).
    let inventory2 = RecoveryInventory::default();
    for source in &sources {
        let initial = inventory2
            .snapshot_for_sources(&daemon.socket, false, &sources, true, || daemon.connect())
            .unwrap();
        assert_eq!(
            crate::app::saved_terminal::attachment(source, &initial.terminals, &initial.proof)
                .unwrap(),
            None
        );
        let refreshed = inventory2
            .admitted_snapshot(
                &daemon.socket,
                Some(&initial.proof),
                false,
                AdmissionGate::BuildInfo,
                &sources,
                true,
                || daemon.connect(),
            )
            .unwrap();
        assert_eq!(
            crate::app::saved_terminal::attachment(source, &refreshed.terminals, &refreshed.proof)
                .unwrap(),
            None
        );
        assert_eq!(refreshed.proof, current);
    }
    let (connects2, inventory_starts2, _pages2, _lineage2, startup_state2, build_info2) =
        daemon.counters.snapshot();
    assert_eq!(connects2 - connects, 1);
    assert_eq!(
        inventory_starts2 - inventory_starts,
        2,
        "1 initial + 1 post-BuildInfo across all 20"
    );
    assert_eq!(startup_state2 - startup_state, 0);
    assert_eq!(build_info2 - build_info, 1);
}

#[test]
fn reconnect_invalidation_and_changed_proof_discard_earlier_observation() {
    let dir = tempfile::tempdir().unwrap();
    let old = proof("daemon-v1");
    let replacement = proof("daemon-v2");
    let source = live_session(0, &old);
    let daemon = FakeDaemon::start(
        dir.path().join("daemon.sock"),
        FakeDaemonState {
            proof: old.clone(),
            startup_state: StartupState::Ready,
            terminals: vec![descriptor(&source)],
            lineage_sources: HashMap::new(),
            page_size: 10,
            fail_lineage_once: 0,
        },
    );
    let inventory = RecoveryInventory::default();

    let snap1 = inventory
        .snapshot_for_sources(
            &daemon.socket,
            false,
            std::slice::from_ref(&source),
            true,
            || daemon.connect(),
        )
        .unwrap();
    assert_eq!(snap1.proof, old);
    assert_eq!(daemon.counters.snapshot().0, 1);
    assert_eq!(daemon.counters.snapshot().1, 1);

    // Same proof and same terminal IDs do not invalidate.
    inventory.invalidate_socket_for_snapshot(&daemon.socket, &[descriptor(&source)]);
    let snap_cached = inventory
        .snapshot_for_sources(
            &daemon.socket,
            false,
            std::slice::from_ref(&source),
            true,
            || daemon.connect(),
        )
        .unwrap();
    assert_eq!(snap_cached.proof, old);
    assert_eq!(daemon.counters.snapshot().0, 1);
    assert_eq!(daemon.counters.snapshot().1, 1);

    // Explicit reconnect / invalidation discards the earlier observation.
    inventory.invalidate();
    let snap2 = inventory
        .snapshot_for_sources(
            &daemon.socket,
            false,
            std::slice::from_ref(&source),
            true,
            || daemon.connect(),
        )
        .unwrap();
    assert_eq!(snap2.proof, old);
    assert_eq!(daemon.counters.snapshot().0, 2);
    assert_eq!(daemon.counters.snapshot().1, 2);

    // Simulate daemon restart with a new HostSessionProof. The fake daemon
    // sends `HostShuttingDown` and closes the old connection, making `is_quiet()` false.
    {
        let mut guard = daemon.state.lock().unwrap();
        guard.proof = replacement.clone();
        guard.terminals.clear();
    }
    // Give the old server connection loop time to notice the proof change and emit HostShuttingDown.
    thread::sleep(Duration::from_millis(300));

    // A pinned post-gate check against the old proof must refuse the changed service.
    let mismatch = inventory.admitted_snapshot(
        &daemon.socket,
        Some(&old),
        false,
        AdmissionGate::BuildInfo,
        std::slice::from_ref(&source),
        true,
        || daemon.connect(),
    );
    assert!(
        mismatch.is_err(),
        "proof change must refuse a pinned post-gate confirmation"
    );

    // An unpinned snapshot reconnects and observes the replacement daemon cleanly.
    let snap3 = inventory
        .snapshot_for_sources(
            &daemon.socket,
            false,
            std::slice::from_ref(&source),
            true,
            || daemon.connect(),
        )
        .unwrap();
    assert_eq!(snap3.proof, replacement);
    assert!(snap3.terminals.is_empty());

    // An observer snapshot with a different proof invalidates only that socket.
    let mut replacement_source = source.clone();
    replacement_source.continuity = TerminalContinuity::DetachedSameBoot {
        host_session_id: old.host_session_id.clone(),
        boot_id: old.boot_id.clone(),
        host_incarnation: old.host_incarnation.clone(),
    };
    inventory.invalidate_socket_for_snapshot(&daemon.socket, &[descriptor(&replacement_source)]);
    let connects_before = daemon.counters.snapshot().0;
    let snap4 = inventory
        .snapshot_for_sources(
            &daemon.socket,
            false,
            std::slice::from_ref(&source),
            true,
            || daemon.connect(),
        )
        .unwrap();
    assert_eq!(snap4.proof, replacement);
    assert_eq!(daemon.counters.snapshot().0, connects_before + 1);
}

#[test]
fn inventory_changed_during_lineage_lookup_retries_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let old = proof("before");
    let current = proof("after");
    let saved = live_session(0, &old);
    let mut hosted = saved.clone();
    hosted.continuity = TerminalContinuity::DetachedSameBoot {
        host_session_id: current.host_session_id.clone(),
        boot_id: current.boot_id.clone(),
        host_incarnation: current.host_incarnation.clone(),
    };
    let mut desc = descriptor(&hosted);
    desc.lineage = Some(
        TerminalLineage::from_history(uuid::Uuid::new_v4(), std::slice::from_ref(&saved), &[])
            .unwrap(),
    );
    let mut lineage_sources = HashMap::new();
    lineage_sources.insert(saved.id, vec![saved.clone()]);
    let daemon = FakeDaemon::start(
        dir.path().join("daemon.sock"),
        FakeDaemonState {
            proof: current.clone(),
            startup_state: StartupState::Ready,
            terminals: vec![desc],
            lineage_sources,
            page_size: 10,
            fail_lineage_once: 1,
        },
    );
    let inventory = RecoveryInventory::default();

    let snapshot = inventory
        .snapshot_for_sources(
            &daemon.socket,
            false,
            std::slice::from_ref(&saved),
            true,
            || daemon.connect(),
        )
        .unwrap();
    let expected = saved.continuity.live_proof().unwrap();
    let restored =
        recovery::adoptable_lineage(&saved, &expected, &snapshot.proof, &snapshot.terminals)
            .unwrap()
            .expect("lineage resolved after clean retry");
    assert_eq!(restored.session.id, saved.id);
    let (connects, inventory_starts, _pages, lineage, _startup, _build) =
        daemon.counters.snapshot();
    assert_eq!(connects, 1, "reused the same connection across retry");
    assert_eq!(
        inventory_starts, 2,
        "retried listing after inventory change"
    );
    assert_eq!(lineage, 2, "1 failed + 1 succeeded");
}

#[test]
fn recovery_sources_for_card_collects_same_device_unattached_terminals_only() {
    use crate::app::{CardRuntime, tests::context_inspector_test_app};
    use crate::model::{CardId, CardKind, Existence};

    let mut app = context_inspector_test_app(true);
    let first = app.durable.cards[0].clone();
    let CardKind::Terminal(first_session) = first.kind.clone() else {
        unreachable!();
    };
    app.cards.insert(first.id, CardRuntime::Loading);

    // Second open loading terminal on the same device: MUST be included.
    let mut second = first.clone();
    second.id = CardId::new();
    let mut second_session = first_session.clone();
    second_session.id = TerminalId::new();
    second.kind = CardKind::Terminal(second_session.clone());
    app.cards.insert(second.id, CardRuntime::Loading);

    // Closed terminal card: must be excluded.
    let mut closed = first.clone();
    closed.id = CardId::new();
    closed.existence = Existence::Closed {
        tombstone: crate::model::Tombstone {
            operation_id: None,
            closed_at_unix_ms: 1,
            reason: None,
        },
    };
    let mut closed_session = first_session.clone();
    closed_session.id = TerminalId::new();
    closed.kind = CardKind::Terminal(closed_session);

    // Ended terminal card: must be excluded.
    let mut ended = first.clone();
    ended.id = CardId::new();
    let mut ended_session = first_session.clone();
    ended_session.id = TerminalId::new();
    ended_session.continuity = TerminalContinuity::Exited {
        last_exit: crate::model::TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 1,
        },
    };
    ended.kind = CardKind::Terminal(ended_session);

    // Terminal on another device: must be excluded.
    let mut remote = first.clone();
    remote.id = CardId::new();
    let mut remote_session = first_session.clone();
    remote_session.id = TerminalId::new();
    remote.kind = CardKind::Terminal(remote_session);
    app.cards.insert(remote.id, CardRuntime::Loading);

    Arc::make_mut(&mut app.durable)
        .cards
        .extend([second.clone(), closed, ended, remote.clone()]);
    crate::app::device_keys::place_card_on(&mut app, remote.id, crate::app::device_keys::away());

    let sources = app.recovery_sources_for_card(first.id, &first_session);
    assert_eq!(sources, vec![first_session, second_session]);
}

#[test]
fn inspect_saved_with_batches_twenty_upgraded_panes_under_recovery_lease() {
    use std::{
        fs::OpenOptions,
        os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    };

    let dir = tempfile::tempdir().unwrap();
    let old = proof("before-lease-upgrade");
    let current = proof("after-lease-upgrade");

    // Hold a live daemon lock file for `current` so `replacement_owner` verifies it.
    let lock_file = OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(dir.path().join("cagentsd.lock"))
        .unwrap();
    assert_eq!(
        unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    serde_json::to_writer(
        &lock_file,
        &serde_json::json!({ "pid": std::process::id(), "proof": current }),
    )
    .unwrap();

    let mut saved_sources = Vec::new();
    let mut terminals = Vec::new();
    let mut lineage_sources = HashMap::new();
    for i in 0..20 {
        let saved = live_session(i, &old);
        let mut hosted = saved.clone();
        hosted.continuity = TerminalContinuity::DetachedSameBoot {
            host_session_id: current.host_session_id.clone(),
            boot_id: current.boot_id.clone(),
            host_incarnation: current.host_incarnation.clone(),
        };
        let mut desc = descriptor(&hosted);
        desc.lineage = Some(
            TerminalLineage::from_history(uuid::Uuid::new_v4(), std::slice::from_ref(&saved), &[])
                .unwrap(),
        );
        lineage_sources.insert(saved.id, vec![saved.clone()]);
        saved_sources.push(saved);
        terminals.push(desc);
    }

    let daemon = FakeDaemon::start(
        dir.path().join("daemon.sock"),
        FakeDaemonState {
            proof: current.clone(),
            startup_state: StartupState::Ready,
            terminals,
            lineage_sources,
            page_size: 7,
            fail_lineage_once: 0,
        },
    );
    let inventory = RecoveryInventory::default();

    for saved in &saved_sources {
        let recovered = crate::app::daemon_recovery::inspect_saved_with(
            saved.clone(),
            &daemon.socket,
            &inventory,
            &saved_sources,
        )
        .unwrap();
        assert_eq!(recovered.session.id, saved.id);
        assert_eq!(recovered.expected_host.as_ref(), Some(&current));
        assert!(recovered.recovery_lease.is_some());
        drop(recovered);
    }

    let (connects, inventory_starts, _pages, lineage, _startup, _build) =
        daemon.counters.snapshot();
    assert_eq!(
        connects, 1,
        "one connection across 20 inspect_saved_with calls"
    );
    assert_eq!(
        inventory_starts, 1,
        "one paged inventory read across 20 inspect_saved_with calls"
    );
    assert_eq!(lineage, 20, "one batched lineage read per upgraded pane");
    drop(lock_file);
}

#[test]
fn finish_terminal_start_closes_cached_recovery_connection_when_burst_drains() {
    use crate::app::tests::context_inspector_test_app;

    let dir = tempfile::tempdir().unwrap();
    let current = proof("drain-test");
    let source = live_session(0, &current);
    let daemon = FakeDaemon::start(
        dir.path().join("daemon.sock"),
        FakeDaemonState {
            proof: current.clone(),
            startup_state: StartupState::Ready,
            terminals: vec![descriptor(&source)],
            lineage_sources: HashMap::new(),
            page_size: 10,
            fail_lineage_once: 0,
        },
    );

    let mut app = context_inspector_test_app(true);
    let card = app.durable.cards[0].id;
    app.begin_terminal_start(card);
    let _ = app
        .recovery_inventory
        .snapshot_for_sources(
            &daemon.socket,
            false,
            std::slice::from_ref(&source),
            true,
            || daemon.connect(),
        )
        .unwrap();
    assert_eq!(daemon.counters.snapshot().0, 1);

    // While no more queued starts remain, finishing the last start invalidates
    // and closes the idle recovery connection immediately.
    drop(app.finish_terminal_start(card));
    assert_eq!(app.terminal_starts_in_flight(), 0);

    let _ = app
        .recovery_inventory
        .snapshot_for_sources(
            &daemon.socket,
            false,
            std::slice::from_ref(&source),
            true,
            || daemon.connect(),
        )
        .unwrap();
    assert_eq!(
        daemon.counters.snapshot().0,
        2,
        "burst drain invalidated and closed the previous recovery connection"
    );
}

#[test]
fn reconcile_batched_never_marks_omitted_pane_absent_while_daemon_restores() {
    use std::{
        fs::OpenOptions,
        os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    };

    let dir = tempfile::tempdir().unwrap();
    let old = proof("before-reconcile-restore");
    let current = proof("during-reconcile-restore");

    let lock_file = OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(dir.path().join("cagentsd.lock"))
        .unwrap();
    assert_eq!(
        unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    serde_json::to_writer(
        &lock_file,
        &serde_json::json!({ "pid": std::process::id(), "proof": current }),
    )
    .unwrap();

    let saved = live_session(0, &old);
    let mut restored_hosted = saved.clone();
    restored_hosted.continuity = TerminalContinuity::DetachedSameBoot {
        host_session_id: current.host_session_id.clone(),
        boot_id: current.boot_id.clone(),
        host_incarnation: current.host_incarnation.clone(),
    };
    let mut desc = descriptor(&restored_hosted);
    desc.lineage = Some(
        TerminalLineage::from_history(uuid::Uuid::new_v4(), std::slice::from_ref(&saved), &[])
            .unwrap(),
    );
    let mut lineage_sources = HashMap::new();
    lineage_sources.insert(saved.id, vec![saved.clone()]);

    let daemon = FakeDaemon::start(
        dir.path().join("daemon.sock"),
        FakeDaemonState {
            proof: current.clone(),
            startup_state: StartupState::Restoring { awaiting: 1 },
            terminals: Vec::new(),
            lineage_sources,
            page_size: 10,
            fail_lineage_once: 0,
        },
    );
    let inventory = RecoveryInventory::default();

    let proc_root = dir.path().join("proc");
    std::fs::create_dir(&proc_root).unwrap();

    // While the daemon is still restoring, an omission must return TERMINALS_RESTORING
    // rather than an unused Relaunch plan (which restored_attachment would treat as Absent).
    let err = crate::app::daemon_recovery::reconcile_batched_on(
        saved.clone(),
        &daemon.socket,
        true,
        true,
        &inventory,
        std::slice::from_ref(&saved),
        || daemon.connect(),
        &proc_root,
        |_, _| Ok(None),
    )
    .err()
    .expect("must not treat pre-admission omission as absent");
    assert_eq!(err, recovery::TERMINALS_RESTORING);

    // Once the daemon finishes restoring and lists the upgraded terminal, the
    // post-admission refresh finds and attaches it on the same connection.
    {
        let mut guard = daemon.state.lock().unwrap();
        guard.startup_state = StartupState::Ready;
        guard.terminals.push(desc);
    }
    let recovered = crate::app::daemon_recovery::reconcile_batched_on(
        saved.clone(),
        &daemon.socket,
        true,
        true,
        &inventory,
        std::slice::from_ref(&saved),
        || daemon.connect(),
        &proc_root,
        |_, _| Ok(None),
    )
    .unwrap();
    assert_eq!(recovered.session.id, saved.id);
    assert_eq!(recovered.expected_host.as_ref(), Some(&current));
    assert!(recovered.session.continuity.can_resume_live(&current));
    assert_eq!(daemon.counters.snapshot().0, 1, "reused 1 connection");
    drop(lock_file);
}

#[test]
fn snapshot_invalidation_isolates_multiple_sockets_and_detects_new_or_emptied_terminals() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let proof_a = proof("primary-daemon");
    let proof_b = proof("remote-daemon");
    let source_a = live_session(0, &proof_a);
    let source_b = live_session(1, &proof_b);
    let added_a = live_session(2, &proof_a);

    let daemon_a = FakeDaemon::start(
        dir_a.path().join("daemon.sock"),
        FakeDaemonState {
            proof: proof_a.clone(),
            startup_state: StartupState::Ready,
            terminals: vec![descriptor(&source_a)],
            lineage_sources: HashMap::new(),
            page_size: 10,
            fail_lineage_once: 0,
        },
    );
    let daemon_b = FakeDaemon::start(
        dir_b.path().join("daemon.sock"),
        FakeDaemonState {
            proof: proof_b.clone(),
            startup_state: StartupState::Ready,
            terminals: vec![descriptor(&source_b)],
            lineage_sources: HashMap::new(),
            page_size: 10,
            fail_lineage_once: 0,
        },
    );
    let inventory = RecoveryInventory::default();

    inventory
        .snapshot_for_sources(
            &daemon_a.socket,
            false,
            std::slice::from_ref(&source_a),
            true,
            || daemon_a.connect(),
        )
        .unwrap();
    inventory
        .snapshot_for_sources(
            &daemon_b.socket,
            false,
            std::slice::from_ref(&source_b),
            true,
            || daemon_b.connect(),
        )
        .unwrap();
    assert_eq!(daemon_a.counters.snapshot().0, 1);
    assert_eq!(daemon_b.counters.snapshot().0, 1);

    // Same-proof snapshot for socket A with same terminal IDs must not evict A or B.
    inventory.invalidate_socket_for_snapshot(&daemon_a.socket, &[descriptor(&source_a)]);
    inventory
        .snapshot_for_sources(
            &daemon_a.socket,
            false,
            std::slice::from_ref(&source_a),
            true,
            || daemon_a.connect(),
        )
        .unwrap();
    inventory
        .snapshot_for_sources(
            &daemon_b.socket,
            false,
            std::slice::from_ref(&source_b),
            true,
            || daemon_b.connect(),
        )
        .unwrap();
    assert_eq!(daemon_a.counters.snapshot().0, 1);
    assert_eq!(daemon_b.counters.snapshot().0, 1);

    // Same-proof snapshot for socket A carrying a newly observed terminal invalidates A ONLY.
    inventory.invalidate_socket_for_snapshot(
        &daemon_a.socket,
        &[descriptor(&source_a), descriptor(&added_a)],
    );
    inventory
        .snapshot_for_sources(
            &daemon_a.socket,
            false,
            std::slice::from_ref(&source_a),
            true,
            || daemon_a.connect(),
        )
        .unwrap();
    inventory
        .snapshot_for_sources(
            &daemon_b.socket,
            false,
            std::slice::from_ref(&source_b),
            true,
            || daemon_b.connect(),
        )
        .unwrap();
    assert_eq!(daemon_a.counters.snapshot().0, 2, "socket A invalidated");
    assert_eq!(daemon_b.counters.snapshot().0, 1, "socket B untouched");

    // Empty snapshot replacing non-empty cache on socket A invalidates A ONLY.
    inventory.invalidate_socket_for_snapshot(&daemon_a.socket, &[]);
    inventory
        .snapshot_for_sources(
            &daemon_a.socket,
            false,
            std::slice::from_ref(&source_a),
            true,
            || daemon_a.connect(),
        )
        .unwrap();
    inventory
        .snapshot_for_sources(
            &daemon_b.socket,
            false,
            std::slice::from_ref(&source_b),
            true,
            || daemon_b.connect(),
        )
        .unwrap();
    assert_eq!(
        daemon_a.counters.snapshot().0,
        3,
        "socket A invalidated on empty snapshot"
    );
    assert_eq!(
        daemon_b.counters.snapshot().0,
        1,
        "socket B still untouched"
    );
}
