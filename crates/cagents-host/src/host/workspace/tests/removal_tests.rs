use super::*;
use crate::{terminal::RenderStreamFixture, workspace_model::views::TerminalRemovalBasis};

fn prepared() -> (
    tempfile::TempDir,
    SharedHost,
    RenderStreamFixture,
    Pane,
    ModelEdit,
) {
    let (directory, host, _) = fixture();
    let root = directory.path().canonicalize().unwrap();
    edit(&host, 1, open_project(&root)).unwrap();
    let launch = LaunchRecipe::shell(root.clone()).unwrap();
    let session = TerminalSession {
        id: TerminalId::new(),
        launch: launch.clone(),
        transcript_path: None,
        resume_hint: None,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe: launch,
            last_exit: None,
        },
    };
    // No PTY, process, provider or worker thread is created by this fixture.
    let worker = RenderStreamFixture::new(|_| {});
    let descriptor = host
        .lock()
        .unwrap()
        .finish_spawn(1, session, worker.handle.clone(), false)
        .unwrap();
    let pane = Pane {
        id: CardId::new(),
        title: "Shared fixture".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 0.5,
        scope: None,
        kind: CardKind::Terminal(descriptor.session),
    };
    let scope = Scope::Worktree {
        repository: root.clone(),
        path: root.clone(),
    };
    let model = edit(
        &host,
        1,
        ModelEdit::SeedView {
            scope: scope.clone(),
            panes: vec![pane.clone()],
            closed: vec![],
        },
    )
    .unwrap();
    let removal = ModelEdit::ChangeView {
        scope: scope.clone(),
        expected_revision: model.views[0].revision,
        operation: uuid::Uuid::new_v4(),
        change: Change::RemoveSource {
            registry: model.identity,
            repository: root.clone(),
            before: pane.clone(),
            terminal: Some(TerminalRemovalBasis::Worker {
                owner: host.lock().unwrap().proof().clone(),
                instance: worker.handle.execution_instance(),
            }),
            capture: Some(crate::workspace_model::views::CapturedTerminalSource {
                registry: model.identity,
                repository: root.clone(),
                scope,
                view_revision: model.views[0].revision,
                model_sequence: model.sequence,
                before: Box::new(pane.clone()),
            }),
        },
    };
    (directory, host, worker, pane, removal)
}

fn terminal(pane: &Pane) -> TerminalSession {
    let CardKind::Terminal(session) = &pane.kind else {
        panic!("terminal")
    };
    session.clone()
}

fn assert_refused(host: &SharedHost, removal: &ModelEdit) {
    let before = snapshot(host, None).unwrap();
    assert!(edit(host, 1, removal.clone()).is_err());
    assert_eq!(snapshot(host, None).unwrap(), before);
    let ModelEdit::ChangeView { operation, .. } = removal else {
        unreachable!()
    };
    assert!(
        !writer(host)
            .unwrap()
            .lock()
            .unwrap()
            .view_operation_seen(*operation)
            .unwrap()
    );
}

#[test]
fn pending_close_can_retire_its_reservation_but_not_a_started_or_replaced_one() {
    use crate::workspace_model::views::CapturedTerminalSource;

    let (directory, host, _) = fixture();
    let root = directory.path().canonicalize().unwrap();
    edit(&host, 1, open_project(&root)).unwrap();
    let launch = LaunchRecipe::shell(root.clone()).unwrap();
    let terminal = TerminalSession {
        id: TerminalId::new(),
        launch: launch.clone(),
        transcript_path: None,
        resume_hint: None,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe: launch,
            last_exit: None,
        },
    };
    let scope = Scope::Worktree {
        repository: root.clone(),
        path: root.clone(),
    };
    let pending = Pane {
        id: CardId::new(),
        title: "Pending terminal".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: true,
        width_fraction: 0.5,
        scope: None,
        kind: CardKind::Terminal(terminal.clone()),
    };
    let original = edit(
        &host,
        1,
        ModelEdit::SeedView {
            scope: scope.clone(),
            panes: vec![pending.clone()],
            closed: vec![],
        },
    )
    .unwrap();
    let removal = |basis: &WorkspaceModel, revision| ModelEdit::ChangeView {
        scope: scope.clone(),
        expected_revision: revision,
        operation: uuid::Uuid::new_v4(),
        change: Change::RemoveSource {
            registry: basis.identity,
            repository: root.clone(),
            before: pending.clone(),
            terminal: None,
            capture: Some(CapturedTerminalSource {
                registry: basis.identity,
                repository: root.clone(),
                scope: scope.clone(),
                view_revision: basis.views[0].revision,
                model_sequence: basis.sequence,
                before: Box::new(pending.clone()),
            }),
        },
    };
    host.lock().unwrap().reserve_spawn(terminal.id).unwrap();
    assert_refused(&host, &removal(&original, original.views[0].revision));
    host.lock().unwrap().cancel_spawn(terminal.id);

    let update = |model: &WorkspaceModel, before, pane| {
        edit(
            &host,
            1,
            ModelEdit::ChangeView {
                scope: scope.clone(),
                expected_revision: model.views[0].revision,
                operation: uuid::Uuid::new_v4(),
                change: Change::Update { before, pane },
            },
        )
        .unwrap()
    };
    let mut started = pending.clone();
    started.pending_terminal_start = false;
    let published = update(&original, pending.clone(), started.clone());
    assert_refused(&host, &removal(&original, published.views[0].revision));
    let replacement = update(&published, started, pending.clone());
    assert_refused(&host, &removal(&original, replacement.views[0].revision));
    let current = removal(&replacement, replacement.views[0].revision);
    let retired = edit(&host, 1, current.clone()).unwrap();
    assert!(retired.views[0].panes.is_empty());
    assert_eq!(retired.views[0].retired, [pending.id]);
    assert_eq!(edit(&host, 1, current).unwrap(), retired);
}

#[test]
fn a_shared_absence_cannot_commit_during_retry_discovery() {
    let (directory, host, _worker, pane, mut removal) = prepared();
    let source = terminal(&pane);
    let socket = directory.path().join("fixture.sock");
    let ModelEdit::ChangeView {
        change: Change::RemoveSource { terminal, .. },
        ..
    } = &mut removal
    else {
        unreachable!()
    };
    {
        let mut state = host.lock().unwrap();
        state.recovery_socket = Some(socket.clone());
        state.retire_terminal(source.id).unwrap();
        *terminal = Some(state.terminal_removal_basis(&source).unwrap());
    }
    let retry = crate::daemon::RecoveryLease::acquire(&socket, Duration::ZERO).unwrap();
    assert_refused(&host, &removal);
    drop(retry);

    assert!(edit(&host, 1, removal).unwrap().views[0].panes.is_empty());
}

#[test]
fn shared_close_and_canonical_retry_serialize_before_worker_start() {
    use crate::host::state::AFTER_SPAWN_RESERVATION;

    for close_first in [true, false] {
        let (directory, host, _worker, pane, mut removal) = prepared();
        let source = terminal(&pane);
        let ModelEdit::ChangeView {
            change: Change::RemoveSource {
                terminal, capture, ..
            },
            ..
        } = &mut removal
        else {
            unreachable!()
        };
        let capture = Box::new(capture.clone().unwrap());
        {
            let mut state = host.lock().unwrap();
            state.retire_terminal(source.id).unwrap();
            *terminal = Some(state.terminal_removal_basis(&source).unwrap());
        }

        let launch = LaunchRecipe {
            program: directory.path().join("never-starts").display().to_string(),
            ..source.launch.clone()
        };
        let replacement = TerminalSession {
            id: TerminalId::new(),
            predecessor: Some(source.id),
            recovery_origin: Some(source.recovery_origin.unwrap_or(source.id)),
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe: launch.clone(),
                last_exit: None,
            },
            launch,
            ..source
        };
        let request = ClientRequest::SpawnTerminalRetry {
            capture,
            session: replacement,
            options: Default::default(),
        };

        if close_first {
            assert!(edit(&host, 1, removal).unwrap().views[0].panes.is_empty());
            AFTER_SPAWN_RESERVATION.with(|slot| {
                slot.replace(Some(Box::new(|| {
                    panic!("Retry reached spawn after its shared pane closed");
                })));
            });
        } else {
            let closing_host = Arc::clone(&host);
            AFTER_SPAWN_RESERVATION.with(|slot| {
                slot.replace(Some(Box::new(move || {
                    assert_refused(&closing_host, &removal);
                })));
            });
        }
        let result = process_request(&host, 2, request);
        let hook = AFTER_SPAWN_RESERVATION.with(|slot| slot.take());

        if close_first {
            let refusal = result.unwrap_err();
            assert_eq!(
                refusal.code,
                crate::terminal_ipc::ProtocolErrorCode::ViewConflict
            );
            assert!(hook.is_some());
        } else {
            assert!(
                hook.is_none(),
                "Retry must reach the actual host reservation"
            );
            assert_eq!(snapshot(&host, None).unwrap().views[0].panes, [pane]);
        }
    }
}

#[test]
fn shared_close_fences_same_id_worker_replacement_even_after_retirement() {
    let (_directory, host, _original, pane, removal) = prepared();
    let replacement = RenderStreamFixture::new(|_| {});
    let source = terminal(&pane);
    let before = snapshot(&host, None).unwrap();
    host.lock()
        .unwrap()
        .finish_spawn(2, source.clone(), replacement.handle.clone(), false)
        .unwrap();
    assert_eq!(
        snapshot(&host, None).unwrap(),
        before,
        "the replacement preceded its pane publication"
    );
    assert_refused(&host, &removal);
    host.lock().unwrap().terminals.remove(&source.id);
    assert_refused(&host, &removal);
}

#[test]
fn shared_close_fences_pending_terminal_and_native_starts() {
    for native in [false, true] {
        let (_directory, host, _worker, pane, removal) = prepared();
        let source = terminal(&pane);
        if native {
            let proof = host.lock().unwrap().proof().clone();
            host.lock().unwrap().chat_spawning.insert(
                source.id,
                crate::chat::Session {
                    id: source.id,
                    launch: crate::chat::Launch {
                        provider: crate::agent::Provider::Claude,
                        recipe: source.launch.clone(),
                        session_id: None,
                        draft_model: None,
                    },
                    proof: Some(proof),
                    terminal: None,
                    owned_codex_listener: None,
                    native_continuity: Default::default(),
                },
            );
        } else {
            let mut state = host.lock().unwrap();
            state.terminals.remove(&source.id);
            state.reserve_spawn(source.id).unwrap();
        }
        assert_refused(&host, &removal);
    }
}

#[test]
fn proven_absence_is_fenced_against_publish_retire_and_daemon_change() {
    let (_directory, host, _worker, pane, mut removal) = prepared();
    let source = terminal(&pane);
    host.lock().unwrap().terminals.remove(&source.id);
    let absence = host
        .lock()
        .unwrap()
        .terminal_removal_basis(&source)
        .unwrap();
    let ModelEdit::ChangeView {
        change: Change::RemoveSource { terminal, .. },
        ..
    } = &mut removal
    else {
        unreachable!()
    };
    *terminal = Some(absence);
    let replacement = RenderStreamFixture::new(|_| {});
    host.lock()
        .unwrap()
        .finish_spawn(2, source.clone(), replacement.handle.clone(), false)
        .unwrap();
    host.lock().unwrap().terminals.remove(&source.id);
    assert_refused(&host, &removal);
    let mut fresh = host
        .lock()
        .unwrap()
        .terminal_removal_basis(&source)
        .unwrap();
    if let TerminalRemovalBasis::Absent { owner, .. } = &mut fresh {
        owner.host_incarnation = "another-daemon".into();
    }
    let ModelEdit::ChangeView {
        change: Change::RemoveSource { terminal, .. },
        ..
    } = &mut removal
    else {
        unreachable!()
    };
    *terminal = Some(fresh);
    assert_refused(&host, &removal);
    let fresh = host
        .lock()
        .unwrap()
        .terminal_removal_basis(&source)
        .unwrap();
    let ModelEdit::ChangeView {
        change: Change::RemoveSource { terminal, .. },
        ..
    } = &mut removal
    else {
        unreachable!()
    };
    *terminal = Some(fresh);
    let removed = edit(&host, 1, removal.clone()).unwrap();
    assert!(removed.views[0].panes.is_empty());
    // A lost acknowledgement replays the receipt without acquiring authority
    // over a later worker or changing the already committed model sequence.
    let id = source.id;
    let later_worker = RenderStreamFixture::new(|_| {});
    host.lock()
        .unwrap()
        .finish_spawn(2, source, later_worker.handle.clone(), false)
        .unwrap();
    assert_eq!(edit(&host, 1, removal).unwrap(), removed);
    assert_eq!(
        host.lock().unwrap().terminals[&id]
            .handle
            .execution_instance(),
        later_worker.handle.execution_instance(),
    );
}

#[test]
fn attachment_worker_marker_identifies_the_attached_handle() {
    let (_directory, host, worker, pane, _) = prepared();
    let (_, extras, _) = process_request(
        &host,
        2,
        ClientRequest::Attach {
            terminal_id: terminal(&pane).id,
            after_generation: 0,
            after_event_sequence: 0,
        },
    )
    .unwrap();
    assert!(
        matches!(extras.first(), Some(ServerMessage::TerminalWorker { terminal_id, instance })
        if *terminal_id == terminal(&pane).id && *instance == worker.handle.execution_instance())
    );
    assert!(matches!(
        extras.last(),
        Some(ServerMessage::Synchronized { .. })
    ));
}

#[test]
fn completed_pane_without_a_surface_can_read_the_exact_worker_receipt() {
    let (_directory, host, worker, pane, _) = prepared();
    let mut ended = terminal(&pane);
    ended.continuity = TerminalContinuity::Exited {
        last_exit: crate::model::TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 1,
        },
    };
    let basis = host.lock().unwrap().terminal_removal_basis(&ended).unwrap();
    assert!(
        matches!(basis, TerminalRemovalBasis::Worker { instance, .. } if instance == worker.handle.execution_instance())
    );
    ended.launch.arguments.push("foreign-source".into());
    assert!(host.lock().unwrap().terminal_removal_basis(&ended).is_err());
}

#[test]
fn observed_metadata_uses_the_worker_receipt_after_the_host_descriptor_advances() {
    let (_directory, host, worker, before, removal) = prepared();
    let mut pane = before.clone();
    let CardKind::Terminal(source) = &mut pane.kind else {
        unreachable!()
    };
    source.resume_hint = Some("observed-fixture-session".into());
    host.lock()
        .unwrap()
        .terminals
        .get_mut(&source.id)
        .unwrap()
        .session
        .resume_hint = source.resume_hint.clone();
    let ModelEdit::ChangeView {
        scope,
        expected_revision,
        ..
    } = removal
    else {
        unreachable!()
    };
    let change = ModelEdit::ChangeView {
        scope,
        expected_revision,
        operation: uuid::Uuid::new_v4(),
        change: Change::UpdateTerminalSource {
            before,
            pane: pane.clone(),
            worker: TerminalRemovalBasis::Worker {
                owner: host.lock().unwrap().proof().clone(),
                instance: worker.handle.execution_instance(),
            },
        },
    };
    let model = edit(&host, 1, change).unwrap();
    assert_eq!(model.views[0].panes[0].kind, pane.kind);
}

#[test]
fn same_revision_with_a_stale_source_keeps_the_removal_refusal() {
    let (directory, host, _) = fixture();
    let root = directory.path().canonicalize().unwrap();
    edit(&host, 1, open_project(&root)).unwrap();
    let browser = crate::model::BrowserId::new();
    let kind = |address: &str| {
        let url: url::Url = address.parse().unwrap();
        CardKind::Browser(crate::model::BrowserSession {
            id: browser,
            current_url: url.clone(),
            history: vec![url],
            history_index: 0,
            scroll_x: 0.0,
            scroll_y: 0.0,
            fidelity: crate::model::BrowserRestoreFidelity::UrlOnly,
        })
    };
    let pane = Pane {
        id: CardId::new(),
        title: "Saved page".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 0.5,
        scope: None,
        kind: kind("https://example.invalid/current"),
    };
    let scope = Scope::Worktree {
        repository: root.clone(),
        path: root.clone(),
    };
    let model = edit(
        &host,
        1,
        ModelEdit::SeedView {
            scope: scope.clone(),
            panes: vec![pane.clone()],
            closed: Vec::new(),
        },
    )
    .unwrap();
    let operation = uuid::Uuid::new_v4();
    let removal = ModelEdit::ChangeView {
        scope,
        expected_revision: model.views[0].revision,
        operation,
        change: Change::RemoveSource {
            registry: model.identity,
            repository: root,
            before: Pane {
                kind: kind("https://example.invalid/earlier"),
                ..pane
            },
            terminal: None,
            capture: None,
        },
    };

    let refusal = process_request(
        &host,
        1,
        ClientRequest::EditWorkspaceModel { edit: removal },
    )
    .unwrap_err();
    assert_eq!(refusal.code, ProtocolErrorCode::InvalidRequest);
    assert!(!refusal.retryable);
    assert_eq!(refusal.message, Registry::VIEW_REMOVAL_CONFLICT);
    assert_eq!(snapshot(&host, None).unwrap(), model);
    assert!(
        !writer(&host)
            .unwrap()
            .lock()
            .unwrap()
            .view_operation_seen(operation)
            .unwrap()
    );
}

#[test]
fn resume_hint_changed_without_attached_windows_publishes_to_shared_view() {
    let (_directory, host, _worker, before, removal) = prepared();
    super::super::terminal_metadata::install(&host);
    let source = terminal(&before);
    // Fire ResumeHintChanged directly on the host with zero attached windows.
    crate::host::state::record_event(
        &std::sync::Arc::downgrade(&host),
        source.id,
        crate::terminal::TerminalEvent::ResumeHintChanged(Some("codex resume detached-42".into())),
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let model = snapshot(&host, None).unwrap();
        let updated = matches!(
            &model.views[0].panes[0].kind,
            CardKind::Terminal(session)
                if session.resume_hint.as_deref() == Some("codex resume detached-42")
        );
        if updated && host.services().terminal_metadata().unwrap().idle() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "daemon metadata publisher did not propagate resume_hint to shared view"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    // The pre-existing Close capture remains valid because birth_sequence was
    // preserved across the self-reported metadata update.
    let ModelEdit::ChangeView {
        scope,
        operation,
        change,
        ..
    } = removal
    else {
        unreachable!()
    };
    let current = snapshot(&host, None).unwrap();
    let rebased = ModelEdit::ChangeView {
        scope,
        expected_revision: current.views[0].revision,
        operation,
        change,
    };
    let after_close = edit(&host, 1, rebased).unwrap();
    assert!(after_close.views[0].panes.is_empty());
}

#[test]
fn stale_window_update_terminal_source_cannot_regress_live_hint_and_merges_exit() {
    let (_directory, host, worker, before, removal) = prepared();
    let source = terminal(&before);
    let basis = TerminalRemovalBasis::Worker {
        owner: host.lock().unwrap().proof().clone(),
        instance: worker.handle.execution_instance(),
    };
    // Daemon learns a newer resume_hint and publishes it to the shared view.
    host.lock()
        .unwrap()
        .terminals
        .get_mut(&source.id)
        .unwrap()
        .session
        .resume_hint = Some("codex resume live-newer".into());
    // The host is locked for this commit, but not while it reaches the disk.
    let host_was_free = std::rc::Rc::new(std::cell::Cell::new(false));
    crate::host::model::pause_at(crate::host::model::Pause::BeforeSync, {
        let (host, host_was_free) = (host.clone(), host_was_free.clone());
        move || host_was_free.set(host.try_lock().is_some())
    });
    super::super::terminal_metadata::refresh(&host, source.id).unwrap();
    assert!(host_was_free.get());

    let ModelEdit::ChangeView { scope, .. } = removal else {
        unreachable!()
    };
    let current = snapshot(&host, None).unwrap();
    let rev = current.views[0].revision;

    // A stale window trying to write an older resume_hint is refused.
    let mut stale_hint = before.clone();
    if let CardKind::Terminal(session) = &mut stale_hint.kind {
        session.resume_hint = Some("codex resume stale-older".into());
    }
    let stale = ModelEdit::ChangeView {
        scope: scope.clone(),
        expected_revision: rev,
        operation: uuid::Uuid::new_v4(),
        change: Change::UpdateTerminalSource {
            before: before.clone(),
            pane: stale_hint,
            worker: basis.clone(),
        },
    };
    let stale_err =
        process_request(&host, 1, ClientRequest::EditWorkspaceModel { edit: stale }).unwrap_err();
    assert_eq!(stale_err.code, ProtocolErrorCode::ViewConflict);
    assert!(stale_err.retryable);

    // A window reporting Exited (without changing resume_hint) against the
    // earlier base merges cleanly and preserves the daemon's newer resume_hint.
    let mut ended = before.clone();
    if let CardKind::Terminal(session) = &mut ended.kind {
        session.continuity = TerminalContinuity::Exited {
            last_exit: crate::model::TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 99,
            },
        };
    }
    let end_edit = ModelEdit::ChangeView {
        scope,
        expected_revision: rev,
        operation: uuid::Uuid::new_v4(),
        change: Change::UpdateTerminalSource {
            before,
            pane: ended,
            worker: basis,
        },
    };
    let merged = edit(&host, 1, end_edit).unwrap();
    let CardKind::Terminal(saved) = &merged.views[0].panes[0].kind else {
        unreachable!()
    };
    assert_eq!(
        saved.resume_hint.as_deref(),
        Some("codex resume live-newer")
    );
    assert!(matches!(
        saved.continuity,
        TerminalContinuity::Exited { .. }
    ));
}

#[test]
fn pre_insert_resume_hint_and_transcript_catch_up_after_pane_is_seeded() {
    let (directory, host, _) = fixture();
    let root = directory.path().canonicalize().unwrap();
    edit(&host, 1, open_project(&root)).unwrap();
    super::super::terminal_metadata::install(&host);
    let launch = LaunchRecipe::shell(root.clone()).unwrap();
    let mut session = TerminalSession {
        id: TerminalId::new(),
        launch: launch.clone(),
        transcript_path: Some(root.join("daemon-transcript.log")),
        resume_hint: None,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe: launch,
            last_exit: None,
        },
    };
    let worker = RenderStreamFixture::new(|_| {});
    let descriptor = host
        .lock()
        .unwrap()
        .finish_spawn(1, session.clone(), worker.handle.clone(), false)
        .unwrap();
    // Fire ResumeHintChanged BEFORE any pane exists in SQLite.
    crate::host::state::record_event(
        &std::sync::Arc::downgrade(&host),
        session.id,
        crate::terminal::TerminalEvent::ResumeHintChanged(Some("codex resume pre-seed".into())),
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !host.services().terminal_metadata().unwrap().idle() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }

    // Window then seeds the pane with an older copy lacking transcript_path and resume_hint.
    session.transcript_path = None;
    session.resume_hint = None;
    session.continuity = descriptor.session.continuity;
    let pane = Pane {
        id: CardId::new(),
        title: "Pre-insert fixture".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 0.5,
        scope: None,
        kind: CardKind::Terminal(session),
    };
    let scope = Scope::Worktree {
        repository: root.clone(),
        path: root.clone(),
    };
    edit(
        &host,
        1,
        ModelEdit::SeedView {
            scope,
            panes: vec![pane],
            closed: Vec::new(),
        },
    )
    .unwrap();

    let expected_transcript = root.join("daemon-transcript.log");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let model = snapshot(&host, None).unwrap();
        let caught_up = matches!(
            &model.views[0].panes[0].kind,
            CardKind::Terminal(saved)
                if saved.resume_hint.as_deref() == Some("codex resume pre-seed")
                    && saved.transcript_path.as_deref() == Some(expected_transcript.as_path())
        );
        if caught_up && host.services().terminal_metadata().unwrap().idle() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "seeded pane did not catch up with pre-insert daemon metadata"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn headless_exit_persists_last_exit_via_terminal_metadata() {
    let (_directory, host, _worker, pane, _removal) = prepared();
    let session = terminal(&pane);
    super::super::terminal_metadata::install(&host);
    // Detach all clients so exit happens completely headless.
    host.lock().unwrap().detach(1, session.id).unwrap();
    crate::host::state::record_event(
        &std::sync::Arc::downgrade(&host),
        session.id,
        crate::terminal::TerminalEvent::Exited {
            exit_code: 9,
            signal: None,
            intentional: false,
        },
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let model = snapshot(&host, None).unwrap();
        let persisted = matches!(
            &model.views[0].panes[0].kind,
            CardKind::Terminal(saved)
                if matches!(
                    &saved.continuity,
                    TerminalContinuity::Exited { last_exit } if last_exit.code == Some(9)
                )
        );
        if persisted && host.services().terminal_metadata().unwrap().idle() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "headless Exited did not persist last_exit via terminal_metadata"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}
