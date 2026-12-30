use super::*;

#[test]
fn pages_belong_to_one_connection_source_receipt_and_offset() {
    let mut transfers = Transfers::default();
    let now = Instant::now();
    let source = TerminalId::new();
    let bytes = vec![1; EXITED_QUEUE_PAGE_BYTES + 1];
    let first = transfers.begin(1, source, bytes, now).unwrap();
    assert_eq!(first.offset, 0);
    assert_eq!(first.bytes.len(), EXITED_QUEUE_PAGE_BYTES);
    let next = EXITED_QUEUE_PAGE_BYTES as u32;
    for (client, source, receipt, offset) in [
        (2, source, first.receipt, next),
        (1, TerminalId::new(), first.receipt, next),
        (1, source, Uuid::new_v4(), next),
        (1, source, first.receipt, 0),
    ] {
        assert!(
            transfers
                .read(client, source, receipt, offset, now)
                .is_err()
        );
    }
    let last = transfers.read(1, source, first.receipt, next, now).unwrap();
    assert_eq!(last.bytes, [1]);
    assert_eq!(last.total, first.total);
    assert!(transfers.read(1, source, first.receipt, next, now).is_err());
}

#[test]
fn the_daemon_rejects_a_queue_page_from_another_daemons_proof() {
    use crate::{
        host::{
            client,
            state::{HostLock, HostState},
        },
        model::HostSessionProof,
        terminal_ipc::{
            ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ProtocolErrorCode, ServerEnvelope,
            ServerMessage, ServerResponse, read_frame, write_frame,
        },
    };
    use std::{os::unix::net::UnixStream, sync::Arc, thread};

    let client_id = 13;
    let source = TerminalId::new();
    let proof = HostSessionProof {
        host_session_id: "queue-transfer".into(),
        boot_id: "fixture-boot".into(),
        host_incarnation: "current-incarnation".into(),
    };
    let host = HostState::new(proof.clone());
    let first = host
        .exited_queue_transfers
        .begin(
            client_id,
            source,
            vec![1; EXITED_QUEUE_PAGE_BYTES * 2 + 1],
            Instant::now(),
        )
        .unwrap();
    let host = Arc::new(HostLock::new(host));
    let (mut request_stream, server_stream) = UnixStream::pair().unwrap();
    request_stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let worker = thread::spawn(move || client::serve(server_stream, client_id, host));
    let mut request = |request_id, proof, request| {
        write_frame(
            &mut request_stream,
            &ClientEnvelope {
                version: PROTOCOL_VERSION,
                request_id,
                proof,
                request,
            },
        )
        .unwrap();
        let reply: ServerEnvelope = read_frame(&mut request_stream).unwrap().unwrap();
        assert_eq!(reply.request_id, Some(request_id));
        reply.message
    };
    assert!(matches!(
        request(
            1,
            None,
            ClientRequest::Connect {
                expected_host: None,
                resume: Vec::new(),
            }
        ),
        ServerMessage::Response {
            response: ServerResponse::Connected { .. }
        }
    ));
    let read = |offset| ClientRequest::ChatReadExitedQueuePage {
        source,
        receipt: first.receipt,
        offset: offset as u32,
    };
    assert!(matches!(
        request(
            2,
            Some(proof.clone()),
            read(EXITED_QUEUE_PAGE_BYTES)
        ),
        ServerMessage::Response { response: ServerResponse::ChatExitedQueuePage { source: actual, page } }
            if actual == source && page.offset == EXITED_QUEUE_PAGE_BYTES as u32
    ));
    assert!(matches!(
        request(
            3,
            Some(HostSessionProof {
                host_incarnation: "different-incarnation".into(),
                ..proof
            }),
            read(EXITED_QUEUE_PAGE_BYTES * 2)
        ),
        ServerMessage::Error(ProtocolError {
            code: ProtocolErrorCode::ProofMismatch,
            ..
        })
    ));
    drop(request_stream);
    worker.join().unwrap();
}

#[test]
fn reconnect_recovers_the_prior_exact_queue_while_its_replacement_runs() {
    use crate::{
        chat::{
            QueuedMessage,
            client::{ClientHandle, Wake},
        },
        control::ControlClient,
        host::{
            chat::tests::{completion_wake_host, completion_wake_record, direct_completion_actor},
            client,
        },
        model::ChatDraftModel,
        terminal_ipc::{
            ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
            ServerResponse, read_frame, write_frame,
        },
    };
    use std::{os::unix::net::UnixStream, sync::Arc, thread};

    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let host = completion_wake_host();
    let id = TerminalId::new();
    let replacement = Uuid::new_v4();
    let (handle, launch) = direct_completion_actor("exec /bin/cat", root.path(), |_| {});
    let original = completion_wake_record(&host, id, replacement, handle.clone(), launch);
    let (source, archive) = {
        let state = host.lock().unwrap();
        let archive = Arc::new(Archive::new(root.path(), state.proof().boot_id.clone()));
        state.exited_queue_archive.replace(Arc::clone(&archive));
        (state.chats[&id].current_session(), archive)
    };
    let execution = Uuid::new_v4();
    let message = QueuedMessage {
        id: "prior-input".into(),
        text: "The previous provider died while this was held.".into(),
        editable: true,
        delivery: Default::default(),
        attachments: vec![],
    };
    let queue = ExitedQueue {
        messages: vec![message.clone()],
        account_scope: None,
        confirmed_session: source.launch.session_id.clone(),
    };
    archive
        .retain(
            original.clone(),
            source.clone(),
            execution,
            crate::chat::exited_queue_fingerprint([message.id.as_str()]),
            &encode(&queue).unwrap(),
        )
        .unwrap();
    let connect = |id| {
        let (window, daemon) = UnixStream::pair().unwrap();
        let host = Arc::clone(&host);
        (
            window,
            thread::spawn(move || client::serve(daemon, id, host)),
        )
    };
    // Lose a window after it read the bytes but before its save/ACK.
    let (window, worker) = connect(91);
    let mut lost = ControlClient::from_stream(window).unwrap();
    assert_eq!(
        lost.read_exited_chat_queue(original).unwrap(),
        Some(queue.clone())
    );
    drop(lost);
    worker.join().unwrap();

    // Normal attachment ignores a stale draft preference. It may still
    // return the hosted descriptor but must not announce a prior receipt.
    let mut altered = source.clone();
    altered.launch.draft_model = Some(Box::new(ChatDraftModel {
        session: id,
        provider: source.launch.provider,
        model: Some("stale-draft-choice".into()),
        reasoning: None,
    }));
    let (mut window, worker) = connect(94);
    window
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    for (request_id, proof, request) in [
        (
            1,
            None,
            ClientRequest::Connect {
                expected_host: None,
                resume: Vec::new(),
            },
        ),
        (
            2,
            source.proof.clone(),
            ClientRequest::ChatAttach { session: altered },
        ),
    ] {
        write_frame(
            &mut window,
            &ClientEnvelope {
                version: PROTOCOL_VERSION,
                request_id,
                proof,
                request,
            },
        )
        .unwrap();
        let reply: ServerEnvelope = read_frame(&mut window).unwrap().unwrap();
        assert_eq!(reply.request_id, Some(request_id));
        assert!(matches!(
            reply.message,
            ServerMessage::Response {
                response: ServerResponse::Connected { .. } | ServerResponse::ChatAttached { .. }
            }
        ));
    }
    drop(window);
    worker.join().unwrap();

    let (window, worker) = connect(92);
    let (send, receive) = crossbeam_channel::bounded(1);
    let native = ClientHandle::fixture_restore_on(window, source.clone(), move |wake| {
        if let Wake::CompletedQueue {
            source,
            messages,
            current,
        } = wake
        {
            let _ = send.try_send((*source, messages, current));
        }
    })
    .unwrap();
    assert_eq!(
        receive.recv_timeout(Duration::from_secs(5)).unwrap(),
        (source.clone(), vec![message.clone()], false)
    );

    let (window, history_worker) = connect(93);
    let mut history = ControlClient::from_stream(window).unwrap();
    let mut mismatch = source.clone();
    mismatch
        .launch
        .recipe
        .arguments
        .push("different exact launch".into());
    assert!(history.read_exited_chat_queue(mismatch).unwrap().is_none());
    assert_eq!(
        history.read_exited_chat_queue(source.clone()).unwrap(),
        Some(queue)
    );
    history
        .commit_exited_chat_queue(source.clone(), vec!["different-id".into()])
        .unwrap();
    assert!(matches!(
        archive.read(&source, Some(execution)).unwrap(),
        ReceiptLookup::Found(_)
    ));
    history
        .commit_exited_chat_queue(source.clone(), vec![message.id])
        .unwrap();
    assert!(history.read_exited_chat_queue(source).unwrap().is_none());
    assert_eq!(archive.state.lock().unwrap().bytes, 0);
    assert_eq!(
        host.lock().unwrap().chats[&id].execution_instance(),
        replacement
    );
    assert!(!handle.is_completed());
    drop(history);
    history_worker.join().unwrap();
    drop(native);
    worker.join().unwrap();
    handle.close().unwrap();
}

#[test]
fn a_lost_close_reply_does_not_make_the_exact_receipt_unreadable() {
    use crate::{
        agent::Provider,
        chat::{Launch, Session},
        host::state::{HostLock, HostState},
        model::{HostSessionProof, LaunchRecipe},
        terminal_ipc::ProtocolErrorCode,
    };
    use std::sync::Arc;

    let proof = HostSessionProof {
        host_session_id: "completed-archive".into(),
        boot_id: "test-boot".into(),
        host_incarnation: "current".into(),
    };
    let source = Session {
        id: TerminalId::new(),
        launch: Launch {
            provider: Provider::Antigravity,
            session_id: Some("ended-thread".into()),
            recipe: LaunchRecipe {
                program: "offline-provider".into(),
                arguments: vec![],
                working_directory: "/".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            draft_model: None,
        },
        proof: Some(proof.clone()),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    };
    let execution = Uuid::new_v4();
    let queue = ExitedQueue {
        messages: vec![crate::chat::QueuedMessage {
            id: "held-before-exit".into(),
            text: "Keep this after the original socket closes. ".repeat(1024),
            editable: true,
            delivery: Default::default(),
            attachments: vec![],
        }],
        account_scope: None,
        confirmed_session: source.launch.session_id.clone(),
    };
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let state = HostState::new(proof.clone());
    let archive = Arc::new(Archive::new(root.path(), proof.boot_id.clone()));
    state.exited_queue_archive.replace(Arc::clone(&archive));
    let host = Arc::new(HostLock::new(state));
    archive
        .retain(
            source.clone(),
            source.clone(),
            execution,
            crate::chat::exited_queue_fingerprint(["held-before-exit"]),
            &encode(&queue).unwrap(),
        )
        .unwrap();
    // The old connection and its record are gone. A new connection reads
    // the exact completed source without depending on the Close reply.
    let recovered = super::super::completed_queue_page(&host, 7, &source, Some(execution))
        .unwrap()
        .unwrap();
    assert_eq!(
        postcard::from_bytes::<ExitedQueue>(&recovered.bytes).unwrap(),
        queue
    );
    // A late completion wake can still name the old execution even when
    // the daemon has installed a different worker at the same pane ID.
    host.lock().unwrap().chats.insert(source.id, {
        let __exec_instance = Uuid::new_v4();
        let __session = source.clone();
        let __handle = crate::chat::runtime::Handle::fixture_failed_remote();
        let __stream = crate::host::chat::presentation::ChatStream::shared(
            __handle.clone(),
            __exec_instance,
            &__session,
            Default::default(),
            Default::default(),
        );
        super::super::Record {
            console_recipe: None,
            paired_terminal: None,
            source_process: None,
            completion_observed: false,
            stream: __stream,
        }
    });
    let prior = super::super::completed_queue_page(&host, 7, &source, Some(execution))
        .unwrap()
        .unwrap();
    assert_eq!(
        postcard::from_bytes::<ExitedQueue>(&prior.bytes).unwrap(),
        queue
    );
    let removed = host.lock().unwrap().remove_chat(source.id);
    drop(removed);

    assert!(
        super::super::completed_queue_page(&host, 8, &source, Some(Uuid::new_v4()))
            .unwrap()
            .is_none()
    );
    let mut mismatched = source.clone();
    mismatched.launch.recipe.arguments.push("changed".into());
    assert!(
        super::super::completed_queue_page(&host, 8, &mismatched, None)
            .unwrap()
            .is_none()
    );
    // A delayed acknowledgement for a different set of input IDs
    // must neither reclaim quota nor mark this receipt returned.
    super::super::commit_completed_queue(&host, &source, vec!["older-id".into()]).unwrap();
    assert!(matches!(
        archive.read(&source, Some(execution)).unwrap(),
        ReceiptLookup::Found(_)
    ));
    for _ in 0..2 {
        super::super::commit_completed_queue(&host, &source, vec!["held-before-exit".into()])
            .unwrap();
    }
    assert_eq!(
        archive.read(&source, Some(execution)).unwrap(),
        ReceiptLookup::MissingSource
    );
    assert_eq!(archive.state.lock().unwrap().bytes, 0);
    let mut newer = queue;
    newer.messages[0].id = "new-input".into();
    let newer_execution = Uuid::new_v4();
    let newer_identity = crate::chat::exited_queue_fingerprint(["new-input"]);
    archive.mark_returned(newer_execution);
    let retain_newer = || {
        archive
            .retain(
                source.clone(),
                source.clone(),
                newer_execution,
                newer_identity,
                &encode(&newer).unwrap(),
            )
            .unwrap();
    };
    retain_newer();
    assert_eq!(
        archive.read(&source, Some(newer_execution)).unwrap(),
        ReceiptLookup::MissingSource
    );
    archive.forget_resident(newer_execution);
    retain_newer();
    super::super::commit_completed_queue(&host, &source, vec!["held-before-exit".into()]).unwrap();
    assert!(matches!(
        archive.read(&source, Some(newer_execution)).unwrap(),
        ReceiptLookup::Found(_)
    ));

    mismatched = source;
    mismatched.proof = Some(HostSessionProof {
        host_incarnation: "foreign".into(),
        ..proof.clone()
    });
    assert_eq!(
        super::super::completed_queue_page(&host, 8, &mismatched, Some(newer_execution))
            .unwrap_err()
            .code,
        ProtocolErrorCode::ProofMismatch
    );
    mismatched.proof = Some(HostSessionProof {
        boot_id: "another-boot".into(),
        ..proof
    });
    assert_eq!(
        super::super::completed_queue_page(&host, 8, &mismatched, None)
            .unwrap_err()
            .code,
        ProtocolErrorCode::ProofMismatch
    );
}

fn archived_source() -> Session {
    use crate::{
        agent::Provider,
        chat::Launch,
        model::{HostSessionProof, LaunchRecipe},
    };
    Session {
        id: TerminalId::from_uuid(Uuid::from_u128(1)),
        launch: Launch {
            provider: Provider::Antigravity,
            session_id: None,
            recipe: LaunchRecipe {
                program: "p".into(),
                arguments: vec![],
                working_directory: "/".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            draft_model: None,
        },
        proof: Some(HostSessionProof {
            host_session_id: "h".into(),
            boot_id: "b".into(),
            host_incarnation: "i".into(),
        }),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    }
}

#[test]
fn archive_reloads_only_published_private_receipts_for_this_boot() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let original = archived_source();
    let boot = original.proof.as_ref().unwrap().boot_id.clone();
    let mut current = original.clone();
    current.launch.session_id = Some("confirmed-offline-thread".into());
    let execution = Uuid::new_v4();
    let bytes = b"opaque queue payload";
    let archive = Archive::new(root.path(), boot.clone());
    archive
        .retain(original.clone(), current.clone(), execution, [1; 32], bytes)
        .unwrap();
    let directory = archive.storage.as_ref().unwrap().directory.clone();
    let path = directory.join(format!("{execution}.receipt"));
    assert_eq!(
        directory.metadata().unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    let interrupted = directory.join(format!("{STAGING_PREFIX}interrupted"));
    fs::write(&interrupted, b"partial").unwrap();
    drop(archive);

    let successor = Archive::new(root.path(), boot);
    for source in [&original, &current] {
        assert_eq!(
            successor.read(source, Some(execution)).unwrap(),
            ReceiptLookup::Found(bytes.to_vec())
        );
        assert_eq!(
            successor.read(source, Some(Uuid::new_v4())).unwrap(),
            ReceiptLookup::MissingExecution
        );
    }
    assert!(!interrupted.exists());
    drop(successor);

    let rebooted = Archive::new(root.path(), BootId::new("different-boot"));
    assert_eq!(
        rebooted.read(&current, Some(execution)).unwrap(),
        ReceiptLookup::MissingSource
    );
    assert!(!path.exists());
}

/// A chat is described anew as it settles after its agent exits. Its receipt,
/// saved at the exit, then names the later description alone.
#[test]
fn an_executions_receipt_is_replaced_when_its_chat_is_described_anew() {
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let original = archived_source();
    let described = |name: &str| {
        let mut current = original.clone();
        current.launch.session_id = Some(name.into());
        current
    };
    let (exited, closed) = (described("at-exit"), described("at-close"));
    let execution = Uuid::new_v4();
    let archive = Archive::new(root.path(), "b".into());
    let retain = |current: &Session, execution, identity| {
        archive.retain(
            original.clone(),
            current.clone(),
            execution,
            identity,
            b"held",
        )
    };
    retain(&exited, execution, [1; 32]).unwrap();
    retain(&closed, execution, [1; 32]).unwrap();
    // Another queue, or another execution's, never displaces it.
    assert!(retain(&closed, execution, [2; 32]).is_err());
    assert!(retain(&closed, Uuid::new_v4(), [1; 32]).is_err());
    {
        let state = archive.state.lock().unwrap();
        assert_eq!(state.entries.len(), 1);
        assert_eq!(state.bytes, state.entries[0].disk_bytes());
    }
    archive.preserve_on_exit().unwrap();

    for archive in [&archive, &Archive::new(root.path(), "b".into())] {
        for source in [&original, &closed] {
            assert_eq!(
                archive.read(source, Some(execution)).unwrap(),
                ReceiptLookup::Found(b"held".to_vec())
            );
        }
        assert_eq!(
            archive.read(&exited, Some(execution)).unwrap(),
            ReceiptLookup::MissingSource
        );
    }
}

/// A resumed Codex chat keeps its conversation, though little else of how it
/// was described when it crashed.
#[test]
fn a_crashed_codex_chats_receipt_is_found_once_it_runs_again() {
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let mut crashed = archived_source();
    crashed.launch.provider = crate::agent::Provider::Codex;
    crashed.launch.session_id = Some("thread".into());
    let mut resumed = crashed.clone();
    resumed.launch.recipe.arguments.push("resumed".into());
    resumed.proof.as_mut().unwrap().host_incarnation = "a later daemon".into();
    let execution = Uuid::new_v4();
    let archive = Archive::new(root.path(), "b".into());
    archive
        .retain(crashed.clone(), crashed, execution, [1; 32], b"held")
        .unwrap();

    let restarted = Archive::new(root.path(), "b".into());
    assert_eq!(
        restarted.prior_execution(&resumed, &resumed, Uuid::new_v4()),
        Some(execution)
    );
    // Under another account, or closed and reopened, the chat has a new ID.
    let mut successor = resumed.clone();
    successor.id = TerminalId::new();
    assert_eq!(
        restarted.prior_execution(&successor, &successor, Uuid::new_v4()),
        Some(execution)
    );
    assert_eq!(
        restarted.read(&successor, Some(execution)).unwrap(),
        ReceiptLookup::Found(b"held".to_vec())
    );
    let mut other = resumed.clone();
    other.launch.session_id = Some("another thread".into());
    assert_eq!(
        restarted.prior_execution(&other, &other, Uuid::new_v4()),
        None
    );
    restarted.commit(&successor, None, [1; 32]).unwrap();
    assert_eq!(
        restarted.read(&resumed, Some(execution)).unwrap(),
        ReceiptLookup::MissingSource
    );
}

/// A move can leave a receipt that no window has taken yet when the helper it
/// moved to ends with other messages. Neither hides the other.
#[test]
fn a_receipt_takes_only_its_own_messages_out_of_a_later_queue() {
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let mut moved = archived_source();
    moved.launch.provider = crate::agent::Provider::Claude;
    moved.launch.session_id = Some("conversation".into());
    let mut successor = moved.clone();
    successor.id = TerminalId::new();
    let queue = |ids: &[&str]| ExitedQueue {
        messages: ids
            .iter()
            .map(|id| QueuedMessage::new((*id).into(), format!("text of {id}")))
            .collect(),
        account_scope: None,
        confirmed_session: None,
    };
    let ids = |queue: ExitedQueue| {
        queue
            .messages
            .into_iter()
            .map(|message| message.id)
            .collect::<Vec<_>>()
    };
    let execution = Uuid::new_v4();
    Archive::new(root.path(), "b".into())
        .retain_after_earlier(moved.clone(), moved.clone(), execution, queue(&["P3"]))
        .unwrap();

    // Also from a daemon that has yet to read its receipts.
    let archive = Archive::new(root.path(), "b".into());
    let left = |ended: &[&str]| archive.without_archived(&successor, queue(ended)).map(ids);
    assert_eq!(left(&["P2"]), Some(vec!["P2".to_owned()]));
    assert_eq!(left(&["P2", "P3"]), Some(vec!["P2".to_owned()]));
    assert_eq!(left(&["P3"]), None);
    assert_eq!(
        archive.read_for_test(&successor, None).unwrap().map(ids),
        Some(vec!["P3".to_owned()])
    );

    // Another conversation's messages are its own.
    let mut other = successor.clone();
    other.launch.session_id = Some("another conversation".into());
    assert_eq!(
        archive.without_archived(&other, queue(&["P3"])).map(ids),
        Some(vec!["P3".to_owned()])
    );
}

/// A provider that ends while a move of its conversation still sends messages
/// has its own saved, and leaves the move's receipt to the move.
#[test]
fn an_ended_queue_is_saved_beside_what_a_move_still_sends() {
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let mut moved = archived_source();
    moved.launch.provider = crate::agent::Provider::Claude;
    moved.launch.session_id = Some("conversation".into());
    let mut successor = moved.clone();
    successor.id = TerminalId::new();
    let queue = |id: &str| ExitedQueue {
        messages: vec![QueuedMessage::new(id.into(), format!("text of {id}"))],
        account_scope: None,
        confirmed_session: None,
    };
    let archive = Arc::new(Archive::new(root.path(), "b".into()));
    let [moving, ended] = [Uuid::new_v4(), Uuid::new_v4()];
    let hold = Arc::clone(&archive).hold_for_move(moving);
    archive
        .retain_after_earlier(moved.clone(), moved, moving, queue("P3"))
        .unwrap();
    archive
        .retain_after_earlier(successor.clone(), successor.clone(), ended, queue("P2"))
        .unwrap();
    drop(hold);
    assert!(!archive.is_held_for_move(moving));
    for (execution, id) in [(moving, "P3"), (ended, "P2")] {
        let kept = archive
            .read_for_test(&successor, Some(execution))
            .unwrap()
            .expect("the queue was not kept");
        assert_eq!(kept.messages.len(), 1);
        assert_eq!(kept.messages[0].id, id);
    }
}

/// A move that panics doesn't keep the messages it held from every window until
/// the daemon ends.
#[test]
fn a_move_that_panics_lets_go_of_what_it_held() {
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let archive = Arc::new(Archive::new(root.path(), "b".into()));
    let moving = Uuid::new_v4();
    let moved = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _hold = Arc::clone(&archive).hold_for_move(moving);
        assert!(archive.is_held_for_move(moving));
        std::panic::resume_unwind(Box::new("fixture"));
    }));
    assert!(moved.is_err());
    assert!(!archive.is_held_for_move(moving));
}

/// Codex can crash again before any window has taken what it left the first
/// time. One receipt then holds all of it, each message once.
#[test]
fn a_second_crash_keeps_its_queue_behind_the_first() {
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let mut first = archived_source();
    first.launch.provider = crate::agent::Provider::Codex;
    first.launch.session_id = Some("thread".into());
    let mut second = first.clone();
    second.id = TerminalId::new();
    let message = |id: &str| QueuedMessage::new(id.into(), format!("text of {id}"));
    let queue = |ids: &[&str]| ExitedQueue {
        messages: ids.iter().map(|id| message(id)).collect(),
        account_scope: None,
        confirmed_session: None,
    };
    let archive = Archive::new(root.path(), "b".into());
    let keep = |chat: &Session, execution, queue| {
        archive.retain_after_earlier(chat.clone(), chat.clone(), execution, queue)
    };
    let kept = |archive: &Archive, execution| {
        let ReceiptLookup::Found(bytes) = archive.read(&second, Some(execution)).unwrap() else {
            panic!("the queue was not kept");
        };
        let queue: ExitedQueue = postcard::from_bytes(&bytes).unwrap();
        queue
            .messages
            .into_iter()
            .map(|message| message.id)
            .collect::<Vec<_>>()
    };
    let [one, two, three] = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
    keep(&first, one, queue(&["a", "b"])).unwrap();
    // An attempt that did not start is made again.
    for _ in 0..2 {
        keep(&second, two, queue(&["b", "c"])).unwrap();
        assert_eq!(kept(&archive, two), ["a", "b", "c"]);
    }
    assert_eq!(archive.state.lock().unwrap().entries.len(), 1);
    assert_eq!(archive.prior_execution(&second, &second, three), Some(two));

    // Too many together: nothing changes.
    let many: Vec<String> = (0..QueuedMessage::LIMIT)
        .map(|index| format!("m{index}"))
        .collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    let refused = keep(&second, three, queue(&many)).unwrap_err();
    assert!(!refused.retryable, "{refused:?}");
    let restarted = Archive::new(root.path(), "b".into());
    assert_eq!(kept(&restarted, two), ["a", "b", "c"]);
    assert_eq!(restarted.state.lock().unwrap().entries.len(), 1);

    // The daemon ended before it removed the earlier receipt.
    let bytes = encode(&queue(&["a", "b", "c", "d"])).unwrap();
    let storage = restarted.writable().unwrap();
    restarted
        .retain_beside(
            storage,
            second.clone(),
            second.clone(),
            three,
            [3; 32],
            &bytes,
            &[two],
        )
        .unwrap();
    assert_eq!(restarted.state.lock().unwrap().entries.len(), 2);
    assert_eq!(
        restarted.prior_execution(&second, &second, Uuid::new_v4()),
        Some(three)
    );
    assert_eq!(kept(&restarted, three), ["a", "b", "c", "d"]);
    assert_eq!(kept(&restarted, two), ["a", "b", "c"]);
}

#[test]
fn archive_v1_receipt_golden_bytes() {
    use crate::digest::hex;

    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let source = archived_source();
    let archive = Archive::new(root.path(), "b".into());
    let execution = Uuid::from_u128(2);
    let bytes = encode(&ExitedQueue {
        messages: vec![crate::chat::QueuedMessage::new("q".into(), "x".into())],
        account_scope: None,
        confirmed_session: None,
    })
    .unwrap();
    archive
        .retain(source.clone(), source.clone(), execution, [3; 32], &bytes)
        .unwrap();
    let path = archive
        .storage
        .as_ref()
        .unwrap()
        .directory
        .join(format!("{execution}.receipt"));
    assert_eq!(
        hex(&fs::read(&path).unwrap()),
        concat!(
            "4341475155455545010000007c10000000000000000000000000000000010301",
            "7000012f00000000010168016201690000001000000000000000000000000000",
            "00000103017000012f0000000001016801620169000000100000000000000000",
            "0000000000000002030303030303030303030303030303030303030303030303",
            "03030303030303030a010171017801010000006c2427def189e527",
            "29b57c9005a356f232a3d73e2edf661ea54be28ad0e548ec",
        )
    );
    let successor = Archive::new(root.path(), "b".into());
    assert_eq!(
        successor.read(&source, Some(execution)).unwrap(),
        ReceiptLookup::Found(bytes)
    );
}

#[test]
fn archive_reaps_corrupt_receipts_and_old_quarantine() {
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let source = archived_source();
    let archive = Archive::new(root.path(), "b".into());
    let storage = archive.storage.as_ref().unwrap();
    let good = Uuid::new_v4();
    archive
        .retain(source.clone(), source.clone(), good, [0; 32], b"good")
        .unwrap();
    let damaged: Vec<_> = [0, 1, 2, 3]
        .into_iter()
        .map(|case| {
            let mut other = source.clone();
            other.id = TerminalId::new();
            let receipt = Receipt {
                original: other.clone(),
                current: other.clone(),
                execution: Uuid::new_v4(),
                queue_identity: [0; 32],
                size: if case == 3 { usize::MAX } else { 1 },
            };
            let (staged, offset) = storage.stage(&receipt, b"x").unwrap();
            let path = storage
                .directory
                .join(format!("{}.receipt", receipt.execution));
            let file = staged.persist(&path).unwrap();
            match case {
                0 => file.write_all_at(&[0], RECEIPT_MAGIC.len() as u64).unwrap(),
                1 => file.write_all_at(b"y", offset).unwrap(),
                2 => file.set_len(2).unwrap(),
                _ => (),
            }
            (path, other)
        })
        .collect();
    let quarantined = storage.directory.join("old.invalid");
    fs::write(&quarantined, b"previously quarantined").unwrap();
    drop(archive);
    let successor = Archive::new(root.path(), "b".into());
    for (path, other) in damaged {
        assert_eq!(
            successor.read(&other, None).unwrap(),
            ReceiptLookup::MissingSource
        );
        assert!(!path.exists());
        assert!(!path.with_extension("invalid").exists());
    }
    assert!(!quarantined.exists());
    assert_eq!(
        successor.read(&source, Some(good)).unwrap(),
        ReceiptLookup::Found(b"good".to_vec())
    );
    successor.commit(&source, None, [0; 32]).unwrap();
    assert_eq!(
        successor.read(&source, None).unwrap(),
        ReceiptLookup::MissingSource
    );
}

/// The conversation's description can change between its exit and the window
/// taking its queue back, as when its paired terminal is released. The
/// receipt still goes, by the execution that wrote it, so a restarted daemon
/// doesn't return the queue again.
#[test]
fn a_returned_queues_receipt_goes_though_its_chat_is_described_anew() {
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let archive = Archive::new(root.path(), "b".into());
    let source = archived_source();
    let execution = Uuid::new_v4();
    archive
        .retain(
            source.clone(),
            source.clone(),
            execution,
            [1; 32],
            b"queued",
        )
        .unwrap();
    let mut described_anew = source.clone();
    described_anew
        .launch
        .recipe
        .arguments
        .push("changed".into());
    for (execution, identity) in [
        (None, [1; 32]),
        (Some(Uuid::new_v4()), [1; 32]),
        (Some(execution), [2; 32]),
    ] {
        archive
            .commit(&described_anew, execution, identity)
            .unwrap();
        assert!(matches!(
            archive.read(&source, None).unwrap(),
            ReceiptLookup::Found(_)
        ));
    }
    archive
        .commit(&described_anew, Some(execution), [1; 32])
        .unwrap();
    let successor = Archive::new(root.path(), "b".into());
    assert_eq!(
        successor.read(&source, None).unwrap(),
        ReceiptLookup::MissingSource
    );
}

#[test]
fn archive_restores_newer_receipts_quarantined_by_an_older_daemon() {
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let archive = Archive::new(root.path(), "b".into());
    let storage = archive.storage.as_ref().unwrap();
    crate::secure_file::prepare_private_directory(&storage.directory).unwrap();
    let future = [&RECEIPT_MAGIC[..], &[RECEIPT_V1 + 1], b"future layout"].concat();
    let receipt = storage
        .directory
        .join(format!("{}.receipt", Uuid::new_v4()));
    let quarantine = receipt.with_extension("invalid");
    let mut staged = storage.temporary().unwrap();
    staged.write_all(&future).unwrap();
    staged.persist(&quarantine).unwrap();

    // A newer file may already occupy the canonical name. Keep both.
    let mut staged = storage.temporary().unwrap();
    staged.write_all(&future).unwrap();
    let collision = storage
        .directory
        .join(format!("{}.receipt", Uuid::new_v4()));
    let conflicting_quarantine = collision.with_extension("invalid");
    staged.persist(&conflicting_quarantine).unwrap();
    let mut staged = storage.temporary().unwrap();
    let other = [&future[..], b" more"].concat();
    staged.write_all(&other).unwrap();
    staged.persist(&collision).unwrap();

    assert!(storage.load(MAX_PENDING_BYTES).unwrap().is_empty());
    assert_eq!(fs::read(&receipt).unwrap(), future);
    assert!(!quarantine.exists());
    assert_eq!(fs::read(&collision).unwrap(), other);
    assert_eq!(fs::read(&conflicting_quarantine).unwrap(), future);
}

#[test]
fn an_unreadable_archive_entry_does_not_block_other_receipts() {
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let archive = Archive::new(root.path(), "b".into());
    let source = archived_source();
    let execution = Uuid::new_v4();
    archive
        .retain(source.clone(), source.clone(), execution, [0; 32], b"held")
        .unwrap();
    let bad_path = archive
        .storage
        .as_ref()
        .unwrap()
        .directory
        .join(format!("{}.receipt", Uuid::new_v4()));
    let _socket = std::os::unix::net::UnixListener::bind(bad_path).unwrap();
    drop(archive);

    let successor = Archive::new(root.path(), "b".into());
    assert_eq!(
        successor.read(&source, Some(execution)).unwrap(),
        ReceiptLookup::Found(b"held".to_vec())
    );
    let mut another = source;
    another.id = TerminalId::new();
    successor
        .retain(another.clone(), another, Uuid::new_v4(), [0; 32], b"next")
        .unwrap();
}

#[test]
fn archive_recreates_a_removed_directory_and_republishes_open_receipts() {
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let source = archived_source();
    let archive = Archive::new(root.path(), "b".into());
    let previous = Uuid::new_v4();
    archive
        .retain(
            source.clone(),
            source.clone(),
            previous,
            [0; 32],
            b"held earlier",
        )
        .unwrap();
    let directory = &archive.storage.as_ref().unwrap().directory;
    fs::remove_dir_all(directory).unwrap();
    // Another process may already have re-created the path between writes.
    crate::secure_file::prepare_private_directory(directory).unwrap();
    let mut other = source.clone();
    other.id = TerminalId::new();
    let execution = Uuid::new_v4();
    archive
        .retain(other.clone(), other.clone(), execution, [0; 32], b"x")
        .unwrap();
    drop(archive);
    let successor = Archive::new(root.path(), "b".into());
    assert_eq!(
        successor.read(&source, Some(previous)).unwrap(),
        ReceiptLookup::Found(b"held earlier".to_vec())
    );
    assert_eq!(
        successor.read(&other, Some(execution)).unwrap(),
        ReceiptLookup::Found(b"x".to_vec())
    );
}

#[test]
fn graceful_shutdown_preserves_unlinked_queues_without_another_publication() {
    use crate::host::state::{HostLock, HostState};
    use std::sync::Arc;

    for remove_directory in [true, false] {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let source = archived_source();
        let proof = source.proof.as_ref().unwrap().clone();
        let execution = Uuid::new_v4();
        let archive = Arc::new(Archive::new(root.path(), proof.boot_id.clone()));
        archive
            .retain(
                source.clone(),
                source.clone(),
                execution,
                [0; 32],
                b"return this after daemon replacement",
            )
            .unwrap();
        let directory = &archive.storage.as_ref().unwrap().directory;
        let path = directory.join(format!("{execution}.receipt"));
        if remove_directory {
            fs::remove_dir_all(directory).unwrap();
        } else {
            fs::remove_file(&path).unwrap();
        }
        let state = HostState::new(proof.clone());
        state.exited_queue_archive.replace(Arc::clone(&archive));
        let host = Arc::new(HostLock::new(state));

        if !remove_directory {
            // An unrelated file at the receipt path cannot be overwritten
            // or accepted as our durable copy. Closing the last descriptor
            // now would leave the successor with neither copy.
            fs::write(&path, b"unrelated file").unwrap();
            let mut failure = None;
            assert!(!crate::host::finish_shutdown_owners(
                &host,
                &mut failure,
                false
            ));
            assert!(failure.unwrap().to_string().contains("queued chat input"));
            assert_eq!(fs::read(&path).unwrap(), b"unrelated file");
            fs::remove_file(path).unwrap();
        }
        let mut failure = None;
        assert!(crate::host::finish_shutdown_owners(
            &host,
            &mut failure,
            false
        ));
        assert!(failure.is_none());
        drop((host, archive));

        let successor = Archive::new(root.path(), proof.boot_id);
        assert_eq!(
            successor.read(&source, Some(execution)).unwrap(),
            ReceiptLookup::Found(b"return this after daemon replacement".to_vec())
        );
    }
}

#[test]
fn preservation_requires_a_receipt_the_successor_can_open() {
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let source = archived_source();
    let boot = source.proof.as_ref().unwrap().boot_id.clone();
    let archive = Archive::new(root.path(), boot.clone());
    let execution = Uuid::new_v4();
    let bytes = b"retained across shutdown";
    archive
        .retain(source.clone(), source.clone(), execution, [0; 32], bytes)
        .unwrap();
    let directory = &archive.storage.as_ref().unwrap().directory;
    let path = directory.join(format!("{execution}.receipt"));
    let other_name = directory.join("another-link");
    fs::hard_link(&path, &other_name).unwrap();

    let refusal = archive.preserve_on_exit().unwrap_err();
    assert!(refusal.to_string().contains("singly linked private file"));
    assert_eq!(
        archive.read(&source, Some(execution)).unwrap(),
        ReceiptLookup::Found(bytes.to_vec())
    );
    fs::remove_file(other_name).unwrap();
    archive.preserve_on_exit().unwrap();
    drop(archive);

    assert_eq!(
        Archive::new(root.path(), boot)
            .read(&source, Some(execution))
            .unwrap(),
        ReceiptLookup::Found(bytes.to_vec())
    );
}

#[test]
fn upgrade_refuses_until_every_archived_queue_remains_addressable() {
    use crate::host::state::{HostLock, HostState, prepare_upgrade_with};
    use crate::upgrade::handoff::Store;
    use std::sync::Arc;

    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let source = archived_source();
    let proof = source.proof.as_ref().unwrap().clone();
    let archive = Arc::new(Archive::new(root.path(), proof.boot_id.clone()));
    let other_source = Session {
        id: TerminalId::new(),
        ..source.clone()
    };
    let first = Uuid::new_v4();
    let later = Uuid::new_v4();
    for (source, execution, body) in [
        (&source, first, b"first receipt".as_slice()),
        (&other_source, later, b"later receipt"),
    ] {
        archive
            .retain(source.clone(), source.clone(), execution, [0; 32], body)
            .unwrap();
    }
    let directory = &archive.storage.as_ref().unwrap().directory;
    let first_path = directory.join(format!("{first}.receipt"));
    let later_path = directory.join(format!("{later}.receipt"));
    fs::remove_file(&later_path).unwrap();
    BEFORE_RECEIPT_REPUBLICATION.with(|hook| {
        hook.replace(Some(Box::new(move || fs::remove_file(first_path).unwrap())));
    });

    let state = HostState::new(proof.clone());
    state.exited_queue_archive.replace(Arc::clone(&archive));
    let host = Arc::new(HostLock::new(state));
    let checkpoint = root.path().join("checkpoint");
    let attempt = || {
        let capability = host
            .lock()
            .unwrap()
            .shutdown_preflight(Instant::now())
            .unwrap()
            .capability;
        prepare_upgrade_with(&host, capability, || Store::open(&checkpoint))
    };
    let failure = attempt().unwrap_err();
    assert!(
        failure
            .message
            .contains("completed queue receipt changed during recovery")
    );
    assert!(Store::open(&checkpoint).unwrap().load().unwrap().is_none());
    assert!(later_path.is_file());
    assert_eq!(
        archive.read(&source, Some(first)).unwrap(),
        ReceiptLookup::Found(b"first receipt".to_vec())
    );
    assert_eq!(attempt().unwrap(), (0, 0));
    assert!(Store::open(&checkpoint).unwrap().load().unwrap().is_some());
    drop((host, archive));

    let successor = Archive::new(root.path(), proof.boot_id);
    assert_eq!(
        successor.read(&source, Some(first)).unwrap(),
        ReceiptLookup::Found(b"first receipt".to_vec())
    );
    assert_eq!(
        successor.read(&other_source, Some(later)).unwrap(),
        ReceiptLookup::Found(b"later receipt".to_vec())
    );
}

#[test]
fn archive_evicts_returned_receipts_then_its_oldest_at_capacity() {
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let archive = Archive::new(root.path(), "b".into());
    let retain = |archive: &Archive, position| {
        let mut source = archived_source();
        source.id = TerminalId::from_uuid(Uuid::from_u128(position as u128 + 1));
        let execution = Uuid::new_v4();
        archive
            .retain(source.clone(), source.clone(), execution, [0; 32], b"x")
            .unwrap();
        let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(position as u64 + 1);
        let state = archive.state.lock().unwrap();
        let file = &state.entries.last().unwrap().file;
        file.set_times(fs::FileTimes::new().set_modified(modified))
            .unwrap();
        (source, execution)
    };
    let initial: Vec<_> = (0..MAX_ARCHIVED_RECEIPTS)
        .map(|i| retain(&archive, i))
        .collect();
    let storage = archive.storage.as_ref().unwrap();
    let future_id = Uuid::new_v4();
    let future = storage.directory.join(format!("{future_id}.receipt"));
    let future_bytes = [&RECEIPT_MAGIC[..], &[RECEIPT_V1 + 1], b"future layout"].concat();
    let mut staged = storage.temporary().unwrap();
    staged.write_all(&future_bytes).unwrap();
    let file = staged.persist(&future).unwrap();
    file.set_times(fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH))
        .unwrap();

    let over_limit = storage
        .directory
        .join(format!("{}.receipt", Uuid::new_v4()));
    let mut staged = storage.temporary().unwrap();
    staged.write_all(&RECEIPT_MAGIC).unwrap();
    staged.write_all(&[RECEIPT_V1]).unwrap();
    let file = staged.persist(&over_limit).unwrap();
    file.set_times(fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH))
        .unwrap();
    drop(archive);
    let successor = Archive::new(root.path(), "b".into());
    assert!(matches!(
        successor.read(&initial[0].0, None).unwrap(),
        ReceiptLookup::Found(_)
    ));
    assert!(!over_limit.exists());
    assert_eq!(fs::read(&future).unwrap(), future_bytes);
    let mut conflicting = archived_source();
    conflicting.id = TerminalId::new();
    assert!(
        successor
            .retain(conflicting.clone(), conflicting, future_id, [0; 32], b"x")
            .is_err()
    );
    assert_eq!(fs::read(&future).unwrap(), future_bytes);
    assert_eq!(
        successor.state.lock().unwrap().entries.len(),
        MAX_ARCHIVED_RECEIPTS
    );
    assert!(matches!(
        successor.read(&initial[0].0, None).unwrap(),
        ReceiptLookup::Found(_)
    ));
    successor.mark_returned(initial[1].1);
    retain(&successor, MAX_ARCHIVED_RECEIPTS);
    assert_eq!(
        successor.read(&initial[1].0, None).unwrap(),
        ReceiptLookup::MissingSource
    );
    assert!(matches!(
        successor.read(&initial[0].0, None).unwrap(),
        ReceiptLookup::Found(_)
    ));
    let (newest, _) = retain(&successor, MAX_ARCHIVED_RECEIPTS + 1);
    assert_eq!(
        successor.read(&initial[0].0, None).unwrap(),
        ReceiptLookup::MissingSource
    );
    assert!(matches!(
        successor.read(&newest, None).unwrap(),
        ReceiptLookup::Found(_)
    ));
    let newest_bytes = successor
        .state
        .lock()
        .unwrap()
        .entries
        .last()
        .unwrap()
        .disk_bytes();
    {
        let _writer = successor.writer.lock().unwrap();
        successor.trim(newest_bytes).unwrap();
    }
    assert_eq!(successor.state.lock().unwrap().entries.len(), 1);
    drop(successor);
    let restarted = Archive::new(root.path(), "b".into());
    assert_eq!(
        restarted.read(&initial[0].0, None).unwrap(),
        ReceiptLookup::MissingSource
    );
    assert!(matches!(
        restarted.read(&newest, None).unwrap(),
        ReceiptLookup::Found(_)
    ));
}

#[test]
fn restore_keeps_smaller_receipts_that_fit_after_a_byte_limit_eviction() {
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let archive = Archive::new(root.path(), "b".into());
    let mut ids = Vec::new();
    for (index, payload) in [
        &b"a"[..],
        &b"too large for the remaining budget"[..],
        &b"b"[..],
    ]
    .into_iter()
    .enumerate()
    {
        let mut source = archived_source();
        source.id = TerminalId::new();
        let execution = Uuid::new_v4();
        archive
            .retain(source.clone(), source, execution, [0; 32], payload)
            .unwrap();
        let state = archive.state.lock().unwrap();
        let entry = state.entries.last().unwrap();
        let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(index as u64 + 1);
        entry
            .file
            .set_times(fs::FileTimes::new().set_modified(modified))
            .unwrap();
        ids.push((execution, entry.disk_bytes()));
    }
    let storage = archive.storage.as_ref().unwrap();
    let restored = storage.load(ids[0].1 + ids[2].1).unwrap();
    assert_eq!(
        restored
            .iter()
            .map(|entry| entry.receipt.execution)
            .collect::<Vec<_>>(),
        [ids[0].0, ids[2].0]
    );
    assert!(
        !storage
            .directory
            .join(format!("{}.receipt", ids[1].0))
            .exists()
    );
}

#[test]
fn archive_acknowledgement_and_resident_return_race_publication() {
    for mark_resident in [false, true] {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let archive = Archive::new(root.path(), "b".into());
        let source = archived_source();
        let execution = Uuid::new_v4();
        let receipt = Receipt {
            original: source.clone(),
            current: source.clone(),
            execution,
            queue_identity: [0; 32],
            size: 1,
        };
        let storage = archive.storage.as_ref().unwrap();
        let path = storage.directory.join(format!("{execution}.receipt"));
        let writer = archive.writer.lock().unwrap();
        archive.load().unwrap();
        let (staged, offset) = storage.stage(&receipt, b"x").unwrap();
        std::thread::scope(|scope| {
            let (started, ready) = std::sync::mpsc::channel();
            let archive = &archive;
            let source = &source;
            scope.spawn(move || {
                if mark_resident {
                    archive.mark_returned(execution);
                }
                assert!(archive.writer.try_lock().is_err());
                started.send(()).unwrap();
                archive.commit(source, None, [0; 32]).unwrap();
            });
            ready.recv().unwrap();
            archive.publish(storage, staged, receipt, offset).unwrap();
            assert_eq!(path.exists(), !mark_resident);
            drop(writer);
        });
        assert!(!path.exists());
        let successor = Archive::new(root.path(), "b".into());
        assert_eq!(
            successor.read(&source, None).unwrap(),
            ReceiptLookup::MissingSource
        );
    }
}

#[test]
fn a_reconnected_resume_gets_a_new_transfer_after_disconnect_or_timeout() {
    let mut transfers = Transfers::default();
    let now = Instant::now();
    let source = TerminalId::new();
    let bytes = || vec![1; EXITED_QUEUE_PAGE_BYTES + 1];
    let first = transfers.begin(1, source, bytes(), now).unwrap();
    transfers.remove(1);
    let next = EXITED_QUEUE_PAGE_BYTES as u32;
    assert!(transfers.read(1, source, first.receipt, next, now).is_err());

    let second = transfers.begin(2, source, bytes(), now).unwrap();
    assert_ne!(second.receipt, first.receipt);
    let expired = now + PAGE_TIMEOUT;
    assert!(
        transfers
            .read(2, source, second.receipt, next, expired)
            .unwrap_err()
            .retryable
    );
    assert!(transfers.active.is_empty());
    let third = transfers.begin(2, source, bytes(), expired).unwrap();
    assert_ne!(third.receipt, second.receipt);
    assert_eq!(third.bytes, first.bytes);
    assert!(
        transfers
            .read(2, source, third.receipt, next, expired)
            .is_ok()
    );
}

#[test]
fn exited_queue_archive_and_predecessor_commit_do_not_block_on_host_mutex() {
    use crate::host::state::{HostLock, HostState, SharedHost};
    use crate::model::{HostIncarnation, HostSessionId, HostSessionProof};
    use std::sync::Arc;

    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("archive-nonblocking"),
        boot_id: "boot-current".into(),
        host_incarnation: HostIncarnation::new("inc-current"),
    };
    let state = HostState::new(proof.clone());
    let archive = Arc::new(Archive::new(root.path(), proof.boot_id.clone()));
    state.exited_queue_archive.replace(Arc::clone(&archive));
    let host: SharedHost = Arc::new(HostLock::new(state));

    let mut predecessor = archived_source();
    predecessor.proof = Some(HostSessionProof {
        host_session_id: HostSessionId::new("archive-predecessor"),
        boot_id: proof.boot_id,
        host_incarnation: HostIncarnation::new("inc-old"),
    });
    let queue_ids = vec!["msg-1".to_string()];
    let identity = crate::chat::exited_queue_fingerprint(queue_ids.iter().map(String::as_str));
    let execution = Uuid::new_v4();
    archive
        .retain(
            predecessor.clone(),
            predecessor.clone(),
            execution,
            identity,
            b"payload",
        )
        .unwrap();

    // Hold HostMutex<HostState> on this thread while verifying that accessing
    // the lifted archive and committing a predecessor's receipt never acquire it.
    let _guard = host.lock().unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let host_clone = Arc::clone(&host);
    let predecessor_clone = predecessor.clone();
    std::thread::spawn(move || {
        assert!(!host_clone.exited_queue_archive().returned(execution));
        crate::host::chat::commands::commit_completed_queue(
            &host_clone,
            &predecessor_clone,
            queue_ids,
        )
        .unwrap();
        assert_eq!(
            host_clone
                .exited_queue_archive()
                .read(&predecessor_clone, Some(execution))
                .unwrap(),
            ReceiptLookup::MissingSource
        );
        let _ = done_tx.send(());
    });
    done_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("exited_queue_archive and predecessor commit must not block on HostMutex");
}

#[test]
fn lifted_queue_and_inventory_transfers_do_not_block_on_host_mutex() {
    use crate::terminal_ipc::{PROTOCOL_VERSION, ServerResponse};
    use std::sync::Arc;

    let host = crate::host::service::test_host();
    let client_id = 77;
    let source = TerminalId::new();
    let first = host
        .exited_queue_transfers()
        .begin(
            client_id,
            source,
            vec![7; EXITED_QUEUE_PAGE_BYTES + 8],
            Instant::now(),
        )
        .unwrap();

    // Hold HostMutex<HostState> on this thread while verifying that paging
    // retired queues and formatting chat inventory replies never acquire it.
    let _guard = host.lock().unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let host_clone = Arc::clone(&host);
    std::thread::spawn(move || {
        let next = host_clone
            .exited_queue_transfers()
            .read(
                client_id,
                source,
                first.receipt,
                EXITED_QUEUE_PAGE_BYTES as u32,
                Instant::now(),
            )
            .unwrap();
        assert_eq!(next.bytes.len(), 8);
        let reply = crate::host::chat::inventory::reply(
            &host_clone,
            client_id,
            PROTOCOL_VERSION,
            host_clone.proof(),
            1,
            Vec::new(),
        )
        .unwrap();
        assert!(matches!(reply, ServerResponse::ChatListed { sessions } if sessions.is_empty()));
        let _ = done_tx.send(());
    });
    done_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("queue and inventory transfers must not block on HostMutex");
}
