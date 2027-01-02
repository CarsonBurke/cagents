use super::*;
use crate::{
    close_proof::{CONTINUED, agent_close_can_release, open_agent_refusal, unadopted_refusal},
    model::{HostIncarnation, HostSessionId, LaunchRecipe, TerminalContinuity, TerminalId},
    terminal::ipc::{
        ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ProtocolError, ProtocolErrorCode,
        ServerEnvelope, ServerMessage, ServerResponse, read_frame, write_frame,
    },
};
use std::{
    fs,
    fs::{File, OpenOptions},
    io,
    os::{
        fd::AsRawFd,
        unix::{fs::OpenOptionsExt, net::UnixListener},
    },
    thread,
};

fn proof(incarnation: &str) -> HostSessionProof {
    HostSessionProof {
        host_session_id: HostSessionId::new(incarnation),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: HostIncarnation::new(incarnation),
    }
}

fn session(path: &Path, proof: &HostSessionProof) -> TerminalSession {
    TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: LaunchRecipe::shell(path.to_owned()).unwrap(),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::DetachedSameBoot {
            host_session_id: proof.host_session_id.clone(),
            boot_id: proof.boot_id.clone(),
            host_incarnation: proof.host_incarnation.clone(),
        },
    }
}

fn lease(directory: &Path, proof: &HostSessionProof) -> File {
    let file = OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(directory.join("cagentsd.lock"))
        .unwrap();
    assert_eq!(
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    serde_json::to_writer(
        &file,
        &serde_json::json!({
            "pid": std::process::id(), "proof": proof,
        }),
    )
    .unwrap();
    file
}

/// A recovery that returns before the connection a test expected must fail
/// that test, not leave it waiting on the listener.
fn accept_within(listener: &UnixListener) -> std::os::unix::net::UnixStream {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    listener.set_nonblocking(true).unwrap();
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                return stream;
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "recovery never made the connection this test expected"
                );
                thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(error) => panic!("{error}"),
        }
    }
}

fn discovery(
    socket: &Path,
    proof: HostSessionProof,
    terminals: Vec<TerminalDescriptor>,
    probes: usize,
) -> thread::JoinHandle<()> {
    discovery_in(
        socket,
        proof,
        terminals,
        probes,
        crate::terminal::ipc::StartupState::Ready,
    )
}

/// [`discovery`] from a daemon that answers this startup state.
fn discovery_in(
    socket: &Path,
    proof: HostSessionProof,
    terminals: Vec<TerminalDescriptor>,
    probes: usize,
    state: crate::terminal::ipc::StartupState,
) -> thread::JoinHandle<()> {
    let listener = UnixListener::bind(socket).unwrap();
    thread::spawn(move || {
        let mut stream = accept_within(&listener);
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let connect: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        assert!(
            matches!(connect.request, ClientRequest::Connect { expected_host: None, ref resume } if resume.is_empty())
        );
        write_frame(
            &mut stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(connect.request_id),
                proof: proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: Vec::new(),
                    },
                },
            },
        )
        .unwrap();
        // Recovery lists, and a press asks whether the daemon admits it and
        // to reconnect the terminal if it is a held agent's console, which
        // none here is. No Spawn, Shutdown, or Input reaches this
        // connection, and a returned plan must use a fresh handle.
        while let Some(request) = read_frame::<ClientEnvelope>(&mut stream).unwrap() {
            assert_eq!(request.proof, Some(proof.clone()));
            let response = match request.request {
                ClientRequest::Attach { terminal_id, .. } => attached(&terminals, terminal_id),
                ClientRequest::Detach { .. } => Ok(ServerResponse::Detached),
                // A daemon lists in identity order.
                ClientRequest::ListPage { after: None } => Ok(ServerResponse::ListedPage {
                    terminals: {
                        let mut terminals = terminals.clone();
                        terminals.sort_by_key(|terminal| terminal.session.id);
                        terminals
                    },
                    complete: true,
                }),
                ClientRequest::StartupState => Ok(ServerResponse::StartupState(state.clone())),
                other => panic!("recovery sent {other:?}"),
            };
            answer(&mut stream, &proof, request.request_id, response);
        }
        for _ in 0..probes {
            accept_within(&listener);
        }
    })
}

/// How a daemon with these terminals answers an attach.
fn attached(
    terminals: &[TerminalDescriptor],
    id: TerminalId,
) -> Result<ServerResponse, ProtocolError> {
    terminals
        .iter()
        .find(|terminal| terminal.session.id == id)
        .map(|terminal| ServerResponse::Attached {
            terminal: terminal.clone(),
        })
        .ok_or_else(|| {
            ProtocolError::new(
                ProtocolErrorCode::TerminalNotFound,
                format!("terminal {id} does not exist"),
                false,
            )
        })
}

/// Sends `response`, and after an attach its end of an empty replay.
fn answer(
    stream: &mut impl io::Write,
    proof: &HostSessionProof,
    request: u64,
    response: Result<ServerResponse, ProtocolError>,
) {
    let replayed = match &response {
        Ok(ServerResponse::Attached { terminal }) => Some(ServerMessage::Synchronized {
            terminal_id: terminal.session.id,
            generation: 0,
            event_sequence: 0,
        }),
        _ => None,
    };
    let message = match response {
        Ok(response) => ServerMessage::Response { response },
        Err(error) => ServerMessage::Error(error),
    };
    for (request_id, message) in
        std::iter::once((Some(request), message)).chain(replayed.map(|message| (None, message)))
    {
        let envelope = ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id,
            proof: proof.clone(),
            message,
        };
        write_frame(stream, &envelope).unwrap();
    }
}

fn hosted(session: &TerminalSession) -> TerminalDescriptor {
    let mut descriptor = TerminalDescriptor::relaunchable(session.id, session.launch.clone(), None);
    descriptor.session = session.clone();
    descriptor
}

#[test]
fn a_shared_pane_says_what_retry_will_find_for_a_missing_terminal() {
    use super::super::terminal_failure::{
        TERMINAL_DAEMON_RESTARTED, TERMINAL_MOVED, TERMINAL_NOT_HOSTED, TERMINAL_RETIRED,
        TERMINAL_SUPERSEDED,
    };
    let directory = tempfile::tempdir().unwrap();
    let saved_on = proof("old");
    let replacement = proof("replacement");
    let daemon = HostSessionProof {
        boot_id: crate::model::BootId::new("a-later-boot"),
        ..proof("current")
    };
    let saved = session(directory.path(), &saved_on);
    let missing = |session: &TerminalSession, proof, terminals| {
        hosted_or_missing(session, proof, terminals).err().unwrap()
    };

    // Listed under its own identity: attach, whatever else is hosted.
    let same_id = session(directory.path(), &daemon);
    assert_eq!(
        hosted_or_missing(&same_id, &daemon, vec![hosted(&same_id)])
            .unwrap()
            .session,
        same_id
    );

    // Nothing carries it on: its daemon is gone, or still runs and ended it.
    assert_eq!(missing(&saved, &daemon, Vec::new()), TERMINAL_NOT_HOSTED);
    assert_eq!(missing(&saved, &saved_on, Vec::new()), TERMINAL_RETIRED);
    let unrelated = hosted(&session(directory.path(), &daemon));
    assert_eq!(
        missing(&saved, &daemon, vec![unrelated]),
        TERMINAL_NOT_HOSTED
    );

    // A replaced daemon on this boot: its process may have survived.
    assert_eq!(
        missing(&saved, &replacement, Vec::new()),
        TERMINAL_DAEMON_RESTARTED
    );

    // A committed upgrade or a live descendant: Retry attaches to it.
    let mut upgraded = hosted(&session(directory.path(), &daemon));
    upgraded.upgrade_sources = vec![saved.clone()];
    assert_eq!(missing(&saved, &daemon, vec![upgraded]), TERMINAL_MOVED);
    let mut descendant = session(directory.path(), &daemon);
    descendant.recovery_origin = Some(saved.id);
    assert_eq!(
        missing(&saved, &daemon, vec![hosted(&descendant)]),
        TERMINAL_MOVED
    );

    // A conflicting live claim: Retry refuses to disturb it.
    let mut other_descendant = descendant.clone();
    other_descendant.id = TerminalId::new();
    assert_eq!(
        missing(
            &saved,
            &daemon,
            vec![hosted(&descendant), hosted(&other_descendant)]
        ),
        TERMINAL_SUPERSEDED
    );
    let mut same_conversation = saved.clone();
    same_conversation.launch.program = "codex".into();
    same_conversation.launch.arguments = vec![
        "resume".into(),
        "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into(),
    ];
    let mut elsewhere = session(directory.path(), &daemon);
    elsewhere.launch = same_conversation.launch.clone();
    assert_eq!(
        missing(&same_conversation, &daemon, vec![hosted(&elsewhere)]),
        TERMINAL_SUPERSEDED
    );

    // Without a live proof Retry reconciles nothing and launches again.
    let mut ended = saved.clone();
    ended.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: ended.launch.clone(),
        last_exit: None,
    };
    let mut would_match = hosted(&session(directory.path(), &daemon));
    would_match.upgrade_sources = vec![ended.clone()];
    assert_eq!(
        missing(&ended, &daemon, vec![would_match]),
        TERMINAL_NOT_HOSTED
    );
}

#[test]
fn replaced_daemon_recovers_a_shell_with_fresh_identity_and_pinned_owner() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let original = session(directory.path(), &proof("old"));
    let replacement_proof = proof("replacement");
    let _lease = lease(directory.path(), &replacement_proof);
    let server = discovery(&socket, replacement_proof.clone(), Vec::new(), 2);
    let recovered = reconcile_at(original.clone(), false, &socket, directory.path()).unwrap();
    server.join().unwrap();
    assert_ne!(recovered.session.id, original.id);
    assert_eq!(recovered.session.recovery_origin, Some(original.id));
    assert_eq!(recovered.session.launch, original.launch);
    assert_eq!(recovered.expected_host, Some(replacement_proof));
    assert!(matches!(
        recovered.session.continuity,
        TerminalContinuity::RelaunchAvailable { .. }
    ));
    assert!(matches!(
        crate::daemon::RecoveryLease::acquire(&socket, Duration::ZERO),
        Err(crate::daemon::PlatformError::Io(error)) if error.kind() == io::ErrorKind::TimedOut
    ));
    drop(recovered);
    let _next_recovery = crate::daemon::RecoveryLease::acquire(&socket, Duration::ZERO).unwrap();
}

#[test]
fn exact_live_terminal_keeps_identity_without_relaunching() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let owner = proof("live");
    let original = session(directory.path(), &owner);
    let mut descriptor =
        TerminalDescriptor::relaunchable(original.id, original.launch.clone(), None);
    descriptor.session = original.clone();
    let server = discovery(&socket, owner.clone(), vec![descriptor], 0);
    let recovered = reconcile_at(original.clone(), false, &socket, directory.path()).unwrap();
    server.join().unwrap();
    assert_eq!(recovered.session, original);
    assert_eq!(recovered.expected_host, Some(owner));
}

#[test]
fn same_daemon_adopts_live_recovery_descendant_before_replay() {
    for explicit_retry in [false, true] {
        for retain_original in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let socket = directory.path().join("daemon.sock");
            let owner = proof("live");
            let original = session(directory.path(), &owner);
            let mut descendant = session(directory.path(), &owner);
            descendant.recovery_origin = Some(original.id);
            let mut descriptor =
                TerminalDescriptor::relaunchable(descendant.id, descendant.launch.clone(), None);
            descriptor.session = descendant.clone();
            let mut terminals = vec![descriptor];
            if retain_original {
                terminals.push(TerminalDescriptor::relaunchable(
                    original.id,
                    original.launch.clone(),
                    None,
                ));
            }
            let _lease = lease(directory.path(), &owner);
            let server = discovery(&socket, owner.clone(), terminals, 1);
            let recovered =
                reconcile_at(original, explicit_retry, &socket, directory.path()).unwrap();
            server.join().unwrap();
            assert_eq!(recovered.session, descendant);
            assert_eq!(recovered.expected_host, Some(owner));
            assert!(!recovered.attach_completed);
        }
    }
}

#[test]
fn same_daemon_recovery_rejects_conflicting_live_descendants() {
    for ambiguous in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let owner = proof("live");
        let original = session(directory.path(), &owner);
        let mut descendant = session(directory.path(), &owner);
        descendant.recovery_origin = Some(original.id);
        if !ambiguous {
            descendant
                .launch
                .arguments
                .push("--different-command".into());
        }
        let mut descriptor =
            TerminalDescriptor::relaunchable(descendant.id, descendant.launch.clone(), None);
        descriptor.session = descendant;
        let mut terminals = vec![descriptor.clone()];
        if ambiguous {
            descriptor.session.id = crate::model::TerminalId::new();
            terminals.push(descriptor);
        }
        let server = discovery(&socket, owner, terminals, 0);
        let error = reconcile_at(original, true, &socket, directory.path())
            .err()
            .unwrap();
        server.join().unwrap();
        assert!(error.contains(if ambiguous {
            "multiple live terminals"
        } else {
            "command or conversation differs"
        }));
    }
}

#[test]
fn committed_upgrade_lineage_adopts_restored_process_without_replaying() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let owner = proof("upgraded");
    let original = session(directory.path(), &proof("old"));
    let _lease = lease(directory.path(), &owner);
    let mut restored = session(directory.path(), &owner);
    restored.id = original.id;
    restored.launch.working_directory = directory.path().join("current-directory");
    let mut descriptor =
        TerminalDescriptor::relaunchable(restored.id, restored.launch.clone(), None);
    descriptor.session = restored.clone();
    let mut intermediate = original.clone();
    intermediate.continuity = session(directory.path(), &proof("intermediate")).continuity;
    descriptor.upgrade_sources = vec![original.clone(), intermediate];
    let server = discovery(&socket, owner.clone(), vec![descriptor], 1);
    let recovered = reconcile_at(original, false, &socket, directory.path()).unwrap();
    server.join().unwrap();
    assert_eq!(recovered.session, restored);
    assert_eq!(recovered.expected_host, Some(owner));
}

/// A daemon still restoring lists what it restored, so Retry adopts it
/// there without waiting for the rest.
#[test]
fn a_retry_adopts_a_restored_lineage_while_the_daemon_is_still_restoring() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let owner = proof("upgraded");
    let original = session(directory.path(), &proof("old"));
    let _lease = lease(directory.path(), &owner);
    let mut restored = session(directory.path(), &owner);
    restored.id = original.id;
    let mut descriptor =
        TerminalDescriptor::relaunchable(restored.id, restored.launch.clone(), None);
    descriptor.session = restored.clone();
    descriptor.upgrade_sources = vec![original.clone()];
    let server = discovery_in(
        &socket,
        owner.clone(),
        vec![descriptor],
        1,
        crate::terminal::ipc::StartupState::Restoring { awaiting: 1 },
    );
    let recovered = reconcile_at(original, true, &socket, directory.path()).unwrap();
    server.join().unwrap();
    assert_eq!(recovered.session, restored);
    assert_eq!(recovered.expected_host, Some(owner));
}

#[test]
fn completed_holder_lineage_attaches_the_result_instead_of_replaying_the_recipe() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let owner = proof("replacement");
    let original = session(directory.path(), &proof("old"));
    let _lease = lease(directory.path(), &owner);
    let mut descriptor =
        TerminalDescriptor::relaunchable(original.id, original.launch.clone(), None);
    descriptor.upgrade_sources = vec![original.clone()];
    // The final worker grid may precede the asynchronously delivered exit
    // event. Its completed descriptor still authorizes attachment only.
    let server = discovery(&socket, owner.clone(), vec![descriptor], 1);
    let recovered = reconcile_at(original, false, &socket, directory.path()).unwrap();
    server.join().unwrap();
    assert!(recovered.attach_completed);
    assert_eq!(recovered.expected_host, Some(owner));
}

#[test]
fn saved_agent_adopts_a_live_descendant_after_multiple_handoffs() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let owner = proof("latest");
    let mut original = session(directory.path(), &proof("old"));
    original.launch.program = "omp".into();
    original.launch.arguments = vec![
        "--resume".into(),
        "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into(),
    ];
    let mut descendant = session(directory.path(), &owner);
    descendant.recovery_origin = Some(original.id);
    descendant.launch = original.launch.clone();
    let mut descriptor =
        TerminalDescriptor::relaunchable(descendant.id, descendant.launch.clone(), None);
    descriptor.session = descendant.clone();
    // The latest upgrade receipt knows only its immediate predecessor.
    descriptor.upgrade_sources = vec![session(directory.path(), &proof("intermediate"))];
    let _lease = lease(directory.path(), &owner);
    let server = discovery(&socket, owner.clone(), vec![descriptor], 1);
    let recovered = reconcile_at(original, false, &socket, directory.path()).unwrap();
    server.join().unwrap();
    assert_eq!(recovered.session, descendant);
    assert_eq!(recovered.expected_host, Some(owner));
}

#[test]
fn recognition_only_hint_on_either_side_blocks_stale_resume_lineage() {
    let directory = tempfile::tempdir().unwrap();
    let old = proof("old");
    let current = proof("current");
    let mut saved = session(directory.path(), &old);
    saved.launch.program = "claude".into();
    let observed = saved.launch.clone();
    let hint = crate::model::agent_recovery::observed_hint_from_launch(&observed).unwrap();
    saved.launch.arguments = vec![
        "--resume".into(),
        "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into(),
    ];
    let mut descendant = session(directory.path(), &current);
    descendant.recovery_origin = Some(saved.id);
    descendant.launch = saved.launch.clone();

    for (saved_hint, hosted_hint) in [(true, false), (false, true)] {
        saved.resume_hint = saved_hint.then(|| hint.clone());
        descendant.resume_hint = hosted_hint.then(|| hint.clone());
        let mut descriptor =
            TerminalDescriptor::relaunchable(descendant.id, descendant.launch.clone(), None);
        descriptor.session = descendant.clone();
        let result = adoptable_lineage(&saved, &old, &current, std::slice::from_ref(&descriptor));
        assert!(
            matches!(result, Err(detail) if detail.contains("shares this recovery lineage")),
            "the unconfirmed conversation must preserve the live descendant: {result:?}"
        );
    }
}

#[test]
fn saved_shell_adopts_a_live_descendant_after_multiple_handoffs() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let owner = proof("latest");
    let original = session(directory.path(), &proof("old"));
    let mut descendant = session(directory.path(), &owner);
    descendant.recovery_origin = Some(original.id);
    let mut descriptor =
        TerminalDescriptor::relaunchable(descendant.id, descendant.launch.clone(), None);
    descriptor.session = descendant.clone();
    let _lease = lease(directory.path(), &owner);
    let server = discovery(&socket, owner.clone(), vec![descriptor], 1);
    let recovered = reconcile_at(original, false, &socket, directory.path()).unwrap();
    server.join().unwrap();
    assert_eq!(recovered.session, descendant);
    assert_eq!(recovered.expected_host, Some(owner));
}

#[test]
fn generic_agent_and_ambiguous_shell_hint_do_not_identify_a_descendant() {
    let directory = tempfile::tempdir().unwrap();
    let mut saved = session(directory.path(), &proof("old"));
    let mut hosted = session(directory.path(), &proof("latest"));
    hosted.recovery_origin = Some(saved.id);
    saved.launch.program = "claude".into();
    hosted.launch = saved.launch.clone();
    assert!(!same_recovery_content(&saved, &hosted));

    saved.launch.program = "/bin/sh".into();
    hosted.launch = saved.launch.clone();
    saved.resume_hint = Some("unconfirmed agent identity".into());
    assert!(!same_recovery_content(&saved, &hosted));
}

#[test]
fn recovery_origin_without_the_exact_conversation_cannot_retarget_an_agent() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let owner = proof("latest");
    let mut original = session(directory.path(), &proof("old"));
    original.launch.program = "omp".into();
    original.launch.arguments = vec![
        "--resume".into(),
        "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into(),
    ];
    let mut descendant = session(directory.path(), &owner);
    descendant.recovery_origin = Some(original.id);
    descendant.launch.program = "omp".into();
    descendant.launch.arguments = vec![
        "--resume".into(),
        "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb".into(),
    ];
    let mut descriptor =
        TerminalDescriptor::relaunchable(descendant.id, descendant.launch.clone(), None);
    descriptor.session = descendant;
    let _lease = lease(directory.path(), &owner);
    let server = discovery(&socket, owner, vec![descriptor], 0);
    let result = reconcile_at(original, false, &socket, directory.path());
    server.join().unwrap();
    assert!(result.err().unwrap().contains("conversation differs"));
}

#[test]
fn upgrade_id_without_matching_source_proof_cannot_retarget_card() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let owner = proof("upgraded");
    let original = session(directory.path(), &proof("old"));
    let mut restored = session(directory.path(), &owner);
    restored.id = original.id;
    let mut wrong_source = session(directory.path(), &proof("unrelated"));
    wrong_source.id = original.id;
    let mut descriptor =
        TerminalDescriptor::relaunchable(restored.id, restored.launch.clone(), None);
    descriptor.session = restored;
    descriptor.upgrade_sources = vec![wrong_source];
    let server = discovery(&socket, owner, vec![descriptor], 0);
    assert!(reconcile_at(original, false, &socket, directory.path()).is_err());
    server.join().unwrap();
}

#[test]
fn lost_spawn_reply_rediscovers_the_same_recovery_candidate() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let owner = proof("replacement");
    let original = session(directory.path(), &proof("old"));
    let _lease = lease(directory.path(), &owner);
    let server = discovery(&socket, owner.clone(), Vec::new(), 2);
    let planned = reconcile_at(original.clone(), false, &socket, directory.path()).unwrap();
    server.join().unwrap();
    let mut running = session(directory.path(), &owner);
    running.id = planned.session.id;
    drop(planned);
    fs::remove_file(&socket).unwrap();
    let mut descriptor = TerminalDescriptor::relaunchable(running.id, running.launch.clone(), None);
    descriptor.session = running.clone();
    let server = discovery(&socket, owner.clone(), vec![descriptor], 1);
    let recovered = reconcile_at(original, false, &socket, directory.path()).unwrap();
    server.join().unwrap();
    assert_eq!(recovered.session, running);
    assert_eq!(recovered.expected_host, Some(owner));
}

#[test]
fn agent_without_exact_identity_reopens_its_resume_picker_not_its_shell() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let owner = proof("replacement");
    let mut original = session(directory.path(), &proof("old"));
    // The shell's argv names nothing; the observation saw Claude inside it
    // without establishing which conversation it held.
    let agent = LaunchRecipe {
        unset_environment: Default::default(),
        program: "claude".into(),
        arguments: vec![
            "--model".into(),
            "sonnet".into(),
            "--resume".into(),
            "12345678-1234-4234-8234-123456789abc".into(),
        ],
        working_directory: directory.path().to_owned(),
        environment: Default::default(),
    };
    original.resume_hint = Some(serde_json::json!({ "version": 2, "recipe": agent }).to_string());
    assert!(original.agent_resume_recipe().is_none());
    let _lease = lease(directory.path(), &owner);
    let server = discovery(&socket, owner.clone(), Vec::new(), 2);
    let recovered = reconcile_at(original.clone(), false, &socket, directory.path()).unwrap();
    server.join().unwrap();
    assert_eq!(recovered.session.launch.program, "claude");
    assert_eq!(
        recovered.session.launch.arguments,
        ["--model", "sonnet", "--resume"]
    );
    assert_eq!(recovered.session.resume_hint, None);
    assert_eq!(recovered.expected_host, Some(owner));
}

#[test]
fn authenticated_exit_allows_only_explicit_relaunch() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let owner = proof("same-owner");
    let original = session(directory.path(), &owner);
    let _lease = lease(directory.path(), &owner);
    let descriptor = TerminalDescriptor::relaunchable(original.id, original.launch.clone(), None);
    let server = discovery(&socket, owner.clone(), vec![descriptor.clone()], 0);
    assert!(reconcile_at(original.clone(), false, &socket, directory.path()).is_err());
    server.join().unwrap();
    fs::remove_file(&socket).unwrap();
    let server = discovery(&socket, owner.clone(), vec![descriptor], 2);
    let recovered = reconcile_at(original.clone(), true, &socket, directory.path()).unwrap();
    server.join().unwrap();
    assert_ne!(recovered.session.id, original.id);
    assert_eq!(recovered.session.launch, original.launch);
    assert_eq!(recovered.expected_host, Some(owner));
}

#[test]
fn replacement_cannot_adopt_a_matching_id_from_another_owner() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let original = session(directory.path(), &proof("old"));
    let mut descriptor =
        TerminalDescriptor::relaunchable(original.id, original.launch.clone(), None);
    descriptor.session = session(directory.path(), &proof("replacement"));
    descriptor.session.id = original.id;
    let server = discovery(&socket, proof("replacement"), vec![descriptor], 0);
    assert!(reconcile_at(original, false, &socket, directory.path()).is_err());
    server.join().unwrap();
}

#[test]
fn socket_response_without_exclusive_ownership_cannot_authorize_relaunch() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let original = session(directory.path(), &proof("old"));
    let server = discovery(&socket, proof("replacement"), Vec::new(), 0);
    assert!(reconcile_at(original, false, &socket, directory.path()).is_err());
    server.join().unwrap();
}

#[test]
fn a_replacement_records_its_transcript_under_its_own_identity() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let owner = proof("same-owner");
    let original = session(directory.path(), &owner);
    let _lease = lease(directory.path(), &owner);
    let descriptor = TerminalDescriptor::relaunchable(original.id, original.launch.clone(), None);
    let server = discovery(&socket, owner, vec![descriptor], 2);
    let recovered = reconcile_at(original.clone(), true, &socket, directory.path()).unwrap();
    server.join().unwrap();
    assert_ne!(recovered.session.id, original.id);
    assert!(recovered.session.transcript_path.is_some());
    assert_eq!(
        recovered.session.transcript_path,
        super::super::terminal_transcript_path(recovered.session.id)
    );
}

#[test]
fn side_effecting_commands_require_explicit_retry() {
    let directory = tempfile::tempdir().unwrap();
    let mut original = session(directory.path(), &proof("old"));
    original.launch.arguments = vec!["-c".into(), "touch important-file".into()];
    assert!(crate::upgrade::recovery_plan(&original).is_err());
}

#[test]
fn explicit_retry_replays_command_only_after_replacement_is_authenticated() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let mut original = session(directory.path(), &proof("old"));
    original.launch.arguments = vec!["-c".into(), "touch important-file".into()];
    let replacement_proof = proof("replacement");
    let _lease = lease(directory.path(), &replacement_proof);
    let server = discovery(&socket, replacement_proof.clone(), Vec::new(), 2);
    let recovered = reconcile_at(original.clone(), true, &socket, directory.path()).unwrap();
    server.join().unwrap();
    assert_eq!(recovered.session.launch, original.launch);
    assert_ne!(recovered.session.id, original.id);
    assert_eq!(recovered.expected_host, Some(replacement_proof));
}

/// Close points away from Retry here because Retry would start a second
/// copy beside the process it can't see.
#[test]
fn retry_starts_nothing_beside_a_live_holder() {
    // The last is a replacement whose spawn reply was lost, with a holder of
    // its own.
    let cases: [fn(bool) -> Result<Option<i32>, String>; 3] = [
        |original| Ok(original.then_some(4242)),
        |original| {
            if original {
                Err("the record can't be read".to_owned())
            } else {
                Ok(None)
            }
        },
        |original| Ok((!original).then_some(4242)),
    ];
    for holder in cases {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let original = session(directory.path(), &proof("old"));
        let id = original.id;
        let replacement_proof = proof("replacement");
        let _lease = lease(directory.path(), &replacement_proof);
        let server = discovery(&socket, replacement_proof, Vec::new(), 1);
        let result = reconcile_with(original, true, &socket, directory.path(), |terminal, _| {
            holder(terminal == id)
        });
        server.join().unwrap();
        assert!(result.is_err());
    }
}

#[test]
fn retry_checks_holders_of_skipped_replacements() {
    use crate::daemon::holder_registry::Kind;

    for (holder_exited, kind, blocks_retry) in [
        (false, Kind::Terminal, true),
        (true, Kind::Native, true),
        (true, Kind::Terminal, false),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let owner = proof("replacement");
        let original = session(directory.path(), &proof("old"));
        let first = recovery::recovery_terminal_id(original.id, &owner);
        let second = recovery::recovery_terminal_id(first, &owner);
        let next = recovery::recovery_terminal_id(second, &owner);
        let terminals = vec![
            exited(first, &original.launch),
            TerminalDescriptor::relaunchable(second, original.launch.clone(), None),
        ];
        let held = if holder_exited { first } else { second };
        let _lease = lease(directory.path(), &owner);
        let server = discovery(&socket, owner, terminals, if blocks_retry { 1 } else { 2 });
        let result = reconcile_with(
            original,
            true,
            &socket,
            directory.path(),
            |terminal, holder_kind| Ok((terminal == held && holder_kind == kind).then_some(4242)),
        );
        if blocks_retry {
            let reason = result
                .err()
                .expect("Try again must preserve the skipped holder");
            assert!(reason.contains("PID 4242"), "{reason}");
        } else {
            assert_eq!(result.unwrap().session.id, next);
        }
        server.join().unwrap();
    }
}

/// A finished terminal's holder stays up to keep its output. The daemon lists
/// that terminal as ready to run again, so its holder isn't a hidden process.
#[test]
fn retry_restarts_a_finished_terminal_the_daemon_lists_despite_its_holder() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let owner = proof("live");
    let original = session(directory.path(), &owner);
    let id = original.id;
    let listed = exited(id, &original.launch);
    let _lease = lease(directory.path(), &owner);
    let server = discovery(&socket, owner, vec![listed], 2);
    let recovered = reconcile_with(
        original,
        true,
        &socket,
        directory.path(),
        |terminal, kind| {
            Ok(
                (terminal == id && kind == crate::daemon::holder_registry::Kind::Terminal)
                    .then_some(4242),
            )
        },
    );
    // Checked first: a refusal never makes the probes the server waits for.
    let recovered = recovered.unwrap();
    server.join().unwrap();
    assert_ne!(recovered.session.id, id);
}

/// A terminal handed over to another owner lists as ready to run again with
/// no recorded exit, while its process is still running.
#[test]
fn retry_refuses_beside_the_holder_of_a_terminal_with_no_recorded_exit() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let owner = proof("live");
    let original = session(directory.path(), &owner);
    let id = original.id;
    let listed = TerminalDescriptor::relaunchable(id, original.launch.clone(), None);
    let _lease = lease(directory.path(), &owner);
    let server = discovery(&socket, owner, vec![listed], 1);
    let recovered = reconcile_with(original, true, &socket, directory.path(), |terminal, _| {
        Ok((terminal == id).then_some(4242))
    });
    server.join().unwrap();
    let Err(reason) = recovered else {
        panic!("nothing should start beside the holder");
    };
    assert!(reason.contains("PID 4242"), "{reason}");
}

/// An unreadable holder record is unknown, and its OS error isn't for the reader.
#[test]
fn retry_says_plainly_when_it_cannot_read_a_holder_record() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let original = session(directory.path(), &proof("old"));
    let replacement_proof = proof("replacement");
    let _lease = lease(directory.path(), &replacement_proof);
    let server = discovery(&socket, replacement_proof, Vec::new(), 1);
    let recovered = reconcile_with(original, true, &socket, directory.path(), |_, _| {
        Err("Permission denied (os error 13)".to_owned())
    });
    server.join().unwrap();
    let Err(reason) = recovered else {
        panic!("an unreadable record is not an absent one");
    };
    assert!(is_retry_refusal(&reason), "{reason}");
    assert!(!reason.contains("os error"), "{reason}");
}

/// A completed terminal can still own a native provider, under the same ID.
#[test]
fn retry_refuses_beside_a_native_holder_of_a_terminal_that_exited() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let owner = proof("live");
    let original = session(directory.path(), &owner);
    let id = original.id;
    let listed = exited(id, &original.launch);
    let _lease = lease(directory.path(), &owner);
    let server = discovery(&socket, owner, vec![listed], 1);
    let recovered = reconcile_with(
        original,
        true,
        &socket,
        directory.path(),
        |terminal, kind| {
            Ok(
                (terminal == id && kind == crate::daemon::holder_registry::Kind::Native)
                    .then_some(4242),
            )
        },
    );
    server.join().unwrap();
    let Err(reason) = recovered else {
        panic!("nothing should start beside the holder");
    };
    assert!(reason.contains("PID 4242"), "{reason}");
}

/// A terminal listed with no exit was handed over and may still be running in
/// its holder, so only a recorded exit lets Retry pass over that holder.
#[test]
fn retry_refuses_beside_the_holder_of_a_terminal_listed_without_an_exit() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let owner = proof("live");
    let original = session(directory.path(), &owner);
    let id = original.id;
    let listed = TerminalDescriptor::relaunchable(id, original.launch.clone(), None);
    assert!(matches!(
        listed.session.continuity,
        TerminalContinuity::RelaunchAvailable {
            last_exit: None,
            ..
        }
    ));
    let _lease = lease(directory.path(), &owner);
    let server = discovery(&socket, owner, vec![listed], 1);
    let recovered = reconcile_with(
        original,
        true,
        &socket,
        directory.path(),
        |terminal, kind| {
            Ok(
                (terminal == id && kind == crate::daemon::holder_registry::Kind::Terminal)
                    .then_some(4242),
            )
        },
    );
    server.join().unwrap();
    let Err(reason) = recovered else {
        panic!("nothing should start beside the holder");
    };
    assert!(reason.contains("PID 4242"), "{reason}");
}

/// The refusal is shown on the pane, so it names the process to stop and not
/// the identifiers behind it.
#[test]
fn retry_refuses_beside_a_marked_process_in_words_a_reader_can_act_on() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let original = session(directory.path(), &proof("old"));
    let id = original.id;
    let process = directory.path().join("42");
    fs::create_dir(&process).unwrap();
    fs::write(process.join("stat"), b"42 (sleep) S 1 42 42").unwrap();
    fs::write(process.join("cmdline"), b"/bin/sleep\0").unwrap();
    fs::write(
        process.join("environ"),
        format!("CAGENTS_TERMINAL_ID={id}\0"),
    )
    .unwrap();
    std::os::unix::fs::symlink(directory.path(), process.join("cwd")).unwrap();
    let replacement_proof = proof("replacement");
    let _lease = lease(directory.path(), &replacement_proof);
    let server = discovery(&socket, replacement_proof, Vec::new(), 1);
    let error = reconcile_at(original, true, &socket, directory.path())
        .err()
        .unwrap();
    server.join().unwrap();
    assert!(is_retry_refusal(&error), "{error}");
    assert!(error.contains("PID 42"), "{error}");
    assert!(!error.contains(&id.to_string()), "{error}");
}

#[cfg(target_os = "macos")]
#[test]
fn retry_refuses_beside_a_live_darwin_conversation_writer() {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let executable = directory.path().join("codex");
    fs::copy("/bin/bash", &executable).unwrap();
    fs::write(
        directory.path().join("resume"),
        b"printf '%s\\n' \"$$\" > \"$2\"\nIFS= read -r barrier\n",
    )
    .unwrap();
    let marker = directory.path().join("writer.pid");
    let mut original = session(directory.path(), &proof("old"));
    let conversation = uuid::Uuid::new_v4().to_string();
    original.launch.program = "codex".into();
    original.launch.arguments = vec!["resume".into(), conversation.clone()];

    // The scripted replacement serves in this test process. Let the
    // writer outlive its short-lived launcher so it is outside that
    // replacement's process tree. Its inherited stdin owns its lifetime.
    let mut launcher = Command::new("/usr/bin/python3")
        .current_dir(directory.path())
        .arg("-c")
        .arg(
            r#"import os, sys
if os.fork():
    os._exit(0)
os.setsid()
os.execl(sys.argv[1], 'codex', 'resume', sys.argv[2], sys.argv[3])
"#,
        )
        .arg(executable)
        .arg(conversation)
        .arg(&marker)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let writer_input = launcher.stdin.take().unwrap();
    assert!(launcher.wait().unwrap().success());
    let deadline = Instant::now() + Duration::from_secs(5);
    let pid = loop {
        if let Some(pid) = fs::read_to_string(&marker)
            .ok()
            .and_then(|text| text.trim().parse().ok())
        {
            break pid;
        }
        assert!(Instant::now() < deadline, "writer did not start");
        std::thread::sleep(Duration::from_millis(10));
    };
    let writer = crate::daemon::PinnedProcess::open(pid).unwrap();

    let replacement_proof = proof("replacement");
    let _lease = lease(directory.path(), &replacement_proof);
    let server = discovery(&socket, replacement_proof, Vec::new(), 1);
    let error = reconcile_at(original, true, &socket, Path::new("/proc"))
        .err()
        .unwrap();
    server.join().unwrap();
    assert!(is_retry_refusal(&error), "{error}");
    assert!(error.contains(&format!("PID {pid}")), "{error}");
    assert!(!writer.exited().unwrap());
    drop(writer_input);
}

/// A process that stays unreadable is unknown, and the reader gets words about
/// what to do, not the scan's own error.
#[test]
fn retry_says_plainly_when_it_cannot_check_every_process() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let original = session(directory.path(), &proof("old"));
    let process = directory.path().join("42");
    fs::create_dir(&process).unwrap();
    fs::write(process.join("stat"), b"42 (sleep) R 1 42 42").unwrap();
    fs::write(process.join("cmdline"), b"").unwrap();
    let replacement_proof = proof("replacement");
    let _lease = lease(directory.path(), &replacement_proof);
    let server = discovery(&socket, replacement_proof, Vec::new(), 1);
    let error = reconcile_at(original, true, &socket, directory.path())
        .err()
        .unwrap();
    server.join().unwrap();
    assert!(is_retry_refusal(&error), "{error}");
    assert!(!error.contains("cannot inspect"), "{error}");
    assert!(!error.contains("42"), "{error}");
}

/// A process whose environment the kernel won't show, as for ssh-agent.
/// Its PID is beyond any real one, so the user-manager check can't match it.
fn unreadable_process(proc_root: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    let pid = u32::MAX - 1;
    let process = proc_root.join(pid.to_string());
    fs::create_dir(&process).unwrap();
    let mut fields = vec!["0"; 20];
    fields[0] = "S";
    fields[1] = "1";
    fields[19] = "100";
    let session = pid.to_string();
    fields[3] = &session;
    fs::write(
        process.join("stat"),
        format!("{pid} (ssh-agent) {}", fields.join(" ")),
    )
    .unwrap();
    fs::write(process.join("comm"), b"ssh-agent\n").unwrap();
    fs::write(process.join("cmdline"), b"ssh-agent\0").unwrap();
    fs::write(process.join("environ"), b"PATH=/bin\0").unwrap();
    fs::set_permissions(process.join("environ"), fs::Permissions::from_mode(0o000)).unwrap();
    assert!(fs::read(process.join("environ")).is_err());
    pid
}

/// #7017: an ambiguous process may be from another login. Keep Retry
/// conservative and explain the Close option without naming the process.
#[test]
fn retry_offers_close_without_naming_an_unreadable_process() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let original = session(directory.path(), &proof("old"));
    let pid = unreadable_process(directory.path());
    let replacement_proof = proof("replacement");
    let _lease = lease(directory.path(), &replacement_proof);
    let server = discovery(&socket, replacement_proof, Vec::new(), 1);
    let error = reconcile_at(original, true, &socket, directory.path())
        .err()
        .unwrap();
    server.join().unwrap();
    assert!(is_retry_refusal(&error), "{error}");
    assert!(!error.contains("ssh-agent"), "{error}");
    assert!(!error.contains(&pid.to_string()), "{error}");
    assert!(error.contains("Use Close"), "{error}");
    assert!(
        error.contains("leave any remaining processes running"),
        "{error}"
    );
}

/// Close names what it couldn't read, and closes beside exactly those once
/// the person chooses to leave them running. Nothing is signaled either way.
#[test]
fn close_can_leave_running_only_the_processes_it_named() {
    let directory = tempfile::tempdir().unwrap();
    let saved = session(directory.path(), &proof("before-restart"));
    let pid = unreadable_process(directory.path());
    let attempt = |name: &str, owner_probes, leave: &[UnreadableProcess]| {
        let socket = directory.path().join(name);
        let current = proof("after-restart");
        // Each attempt is answered by a daemon of its own.
        match fs::remove_file(directory.path().join("cagentsd.lock")) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => panic!("{error}"),
            _ => {}
        }
        let _lease = lease(directory.path(), &current);
        let served = Inventory {
            owner_probes,
            ..Default::default()
        };
        let server = inventory(&socket, current, served);
        let result = prove_not_hosted_at(&saved, &socket, directory.path(), no_holder, leave);
        server.join().unwrap();
        result
    };
    let kept = attempt("first.sock", 1, &[]).unwrap_err();
    assert_eq!(
        kept.unreadable
            .iter()
            .map(|process| process.pid)
            .collect::<Vec<_>>(),
        [pid]
    );
    let reason = &kept.reason;
    assert!(
        reason.contains(&format!("ssh-agent (PID {pid})")),
        "{reason}"
    );
    assert!(reason.contains("Close anyway removes the pane"), "{reason}");
    assert!(reason.contains("won't stop or signal it"), "{reason}");
    assert!(reason.contains("no pane to show it"), "{reason}");
    assert_eq!(
        reason.matches("ssh-agent").count(),
        1,
        "named once: {reason}"
    );
    assert_eq!(attempt("second.sock", 2, &kept.unreadable), Ok(()));

    // A process that is this terminal's own still keeps the pane, and isn't
    // something Close may leave running.
    fs::create_dir(directory.path().join("4242")).unwrap();
    fs::write(
        directory.path().join("4242/stat"),
        "4242 (sh) S 1 4242 4242 0",
    )
    .unwrap();
    fs::write(directory.path().join("4242/cmdline"), "sh\0").unwrap();
    fs::write(
        directory.path().join("4242/environ"),
        format!("CAGENTS_TERMINAL_ID={}\0", saved.id),
    )
    .unwrap();
    let kept = attempt("third.sock", 1, &kept.unreadable).unwrap_err();
    assert!(kept.unreadable.is_empty());
    assert!(kept.reason.contains("PID 4242"), "{}", kept.reason);
    fs::remove_dir_all(directory.path().join("4242")).unwrap();

    // Without a start time, a PID could name a later process by the time
    // Close anyway runs, so it isn't offered: the button could never work.
    fs::write(
        directory.path().join(pid.to_string()).join("stat"),
        format!("{pid} (ssh-agent) S 1 {pid} {pid} 0"),
    )
    .unwrap();
    let kept = attempt("fourth.sock", 1, &[]).unwrap_err();
    assert!(kept.unreadable.is_empty());
    assert!(
        kept.reason.contains("Close the pane again once it exits"),
        "{}",
        kept.reason
    );
}

#[test]
fn explicit_retry_does_not_override_missing_daemon_ownership() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let mut original = session(directory.path(), &proof("old"));
    original.launch.arguments = vec!["-c".into(), "touch important-file".into()];
    let server = discovery(&socket, proof("replacement"), Vec::new(), 0);
    let result = reconcile_at(original, true, &socket, directory.path());
    server.join().unwrap();
    assert!(
        result
            .err()
            .unwrap()
            .contains("cannot establish replacement daemon ownership")
    );
}

#[test]
fn explicit_retry_does_not_override_uncertain_process_evidence() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let mut original = session(directory.path(), &proof("old"));
    original.launch.arguments = vec!["-c".into(), "touch important-file".into()];
    let replacement_proof = proof("replacement");
    let _lease = lease(directory.path(), &replacement_proof);
    let process = directory.path().join("42");
    fs::create_dir(&process).unwrap();
    fs::write(process.join("stat"), b"unknown process identity").unwrap();
    let server = discovery(&socket, replacement_proof, Vec::new(), 1);
    let result = reconcile_at(original, true, &socket, directory.path());
    server.join().unwrap();
    assert!(
        result
            .err()
            .unwrap()
            .contains("couldn't check every running process")
    );
}

#[test]
#[cfg(target_os = "linux")]
fn orphaned_terminal_process_blocks_recovery_without_being_killed() {
    use std::io::Read;
    use std::process::Stdio;

    // This fixture links a real Linux procfs entry into the synthetic
    // census. The planted-marker and unreadable-census tests below also
    // run where process entries are not available through procfs.
    let directory = tempfile::tempdir().unwrap();
    let original = session(directory.path(), &proof("old"));
    for marker in [
        None,
        Some(recovery::recovery_terminal_id(original.id, &proof("intermediate")).to_string()),
    ] {
        let mut command = std::process::Command::new("/bin/sh");
        command
            // Publish readiness from the executed child before scanning its
            // proc files. Keep it alive on an open input pipe: neither a
            // scheduling delay nor the suite's duration ends the fixture.
            .args(["-c", "printf ready; read -r release"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .current_dir(directory.path())
            .env("CAGENTS_RECOVERY_ORIGIN", original.id.to_string())
            .env("TERM_PROGRAM", "cagents");
        if let Some(marker) = marker {
            command.env("CAGENTS_TERMINAL_ID", marker);
        } else {
            command.env_remove("CAGENTS_TERMINAL_ID");
        }
        let mut child = command.spawn().unwrap();
        let mut ready = [0; 5];
        child.stdout.take().unwrap().read_exact(&mut ready).unwrap();
        assert_eq!(&ready, b"ready");
        std::os::unix::fs::symlink(
            format!("/proc/{}", child.id()),
            directory.path().join(child.id().to_string()),
        )
        .unwrap();
        let result = ensure_no_surviving_process(&original, u32::MAX, directory.path());
        let alive = child.try_wait().unwrap().is_none();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(result.is_err());
        assert!(alive, "discovery must never signal an existing process");
        fs::remove_file(directory.path().join(child.id().to_string())).unwrap();
    }
}

#[test]
fn incomplete_process_evidence_does_not_authorize_recovery() {
    let directory = tempfile::tempdir().unwrap();
    let pid_directory = directory.path().join("42");
    fs::create_dir(&pid_directory).unwrap();
    fs::write(pid_directory.join("stat"), b"unreadable process identity").unwrap();
    let launch = LaunchRecipe::shell(directory.path().to_owned()).unwrap();
    let session = TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: crate::model::TerminalId::new(),
        launch: launch.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: crate::model::TerminalContinuity::RelaunchAvailable {
            recipe: launch,
            last_exit: None,
        },
    };
    assert!(ensure_no_surviving_process(&session, u32::MAX, directory.path()).is_err());
}

#[test]
fn exact_terminal_marker_protects_a_survivor_after_directory_change() {
    let directory = tempfile::tempdir().unwrap();
    let launch = LaunchRecipe::shell(directory.path().join("old-directory")).unwrap();
    let session = TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: crate::model::TerminalId::new(),
        launch: launch.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: crate::model::TerminalContinuity::RelaunchAvailable {
            recipe: launch,
            last_exit: None,
        },
    };
    let process = directory.path().join("42");
    fs::create_dir(&process).unwrap();
    fs::write(process.join("stat"), b"42 (sleep) S 1 42 42").unwrap();
    fs::write(process.join("cmdline"), b"/bin/sleep\0").unwrap();
    fs::write(process.join("environ"), b"PATH=/bin\0").unwrap();
    std::os::unix::fs::symlink(directory.path(), process.join("cwd")).unwrap();
    assert!(ensure_no_surviving_process(&session, u32::MAX, directory.path()).is_ok());
    fs::write(
        process.join("environ"),
        format!("CAGENTS_TERMINAL_ID={}\0", session.id),
    )
    .unwrap();
    assert!(ensure_no_surviving_process(&session, u32::MAX, directory.path()).is_err());
}

#[test]
fn distinct_cards_cannot_resume_the_same_hosted_conversation_with_different_flags() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let mut original = session(directory.path(), &proof("old"));
    original.launch.program = "codex".into();
    original.launch.arguments = vec![
        "resume".into(),
        id.into(),
        "--model".into(),
        "old-model".into(),
    ];
    let mut hosted = session(directory.path(), &proof("replacement"));
    hosted.launch.program = "/usr/bin/codex".into();
    hosted.launch.arguments = vec![
        "resume".into(),
        id.to_uppercase(),
        "--model".into(),
        "new-model".into(),
    ];
    let mut descriptor = TerminalDescriptor::relaunchable(hosted.id, hosted.launch.clone(), None);
    descriptor.session = hosted;
    let _lease = lease(directory.path(), &proof("replacement"));
    let server = discovery(&socket, proof("replacement"), vec![descriptor], 1);
    let result = reconcile_at(original, true, &socket, directory.path());
    server.join().unwrap();
    assert!(
        result
            .err()
            .unwrap()
            .contains("conversation is already hosted")
    );
}

#[test]
fn unrelated_uuid_shaped_flags_do_not_identify_a_hosted_conversation() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let other_id = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    let mut original = session(directory.path(), &proof("old"));
    original.launch.program = "codex".into();
    original.launch.arguments = vec!["resume".into(), id.into()];
    let replacement_proof = proof("replacement");
    let mut hosted = session(directory.path(), &replacement_proof);
    hosted.launch.program = "codex".into();
    hosted.launch.arguments = vec![
        "resume".into(),
        other_id.into(),
        "--model".into(),
        id.into(),
    ];
    let mut descriptor = TerminalDescriptor::relaunchable(hosted.id, hosted.launch.clone(), None);
    descriptor.session = hosted;
    let _lease = lease(directory.path(), &replacement_proof);
    let server = discovery(&socket, replacement_proof, vec![descriptor], 2);
    let recovered = reconcile_at(original.clone(), false, &socket, directory.path()).unwrap();
    server.join().unwrap();
    assert_eq!(
        recovered.session.agent_resume_recipe(),
        original.agent_resume_recipe()
    );
    assert_ne!(recovered.session.id, original.id);
}

#[test]
fn exact_omp_session_filepath_protects_an_orphan_writer() {
    let directory = tempfile::tempdir().unwrap();
    let id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let mut original = session(directory.path(), &proof("old"));
    original.launch.program = "omp".into();
    original.launch.arguments = vec!["--resume".into(), id.into()];
    let process = directory.path().join("42");
    fs::create_dir(&process).unwrap();
    fs::write(process.join("stat"), b"42 (omp) S 1").unwrap();
    fs::write(
        process.join("cmdline"),
        format!("omp\0--session\0/tmp/2026-09-09_{id}.jsonl\0"),
    )
    .unwrap();
    std::os::unix::fs::symlink("/usr/bin/omp", process.join("exe")).unwrap();
    let result = ensure_no_surviving_process(&original, u32::MAX, directory.path());
    assert!(
        result
            .unwrap_err()
            .contains("agent session still has a live process (42)")
    );
}

/// What a Close proof sees. It only ever reads: Spawn, Input or any close
/// request panics here instead. A pane's Open or Retry also asks a ready
/// daemon to reconnect the terminal it did not list.
#[derive(Default)]
struct Inventory {
    terminals: Vec<TerminalDescriptor>,
    chats: Vec<crate::chat::Session>,
    agents: Vec<crate::agent_execution::Agent>,
    /// Startup recovery is in progress, and inventory reads still succeed.
    recovery_only: bool,
    /// A daemon whose startup failed and kept original ownership, which
    /// waiting doesn't resolve.
    retained: Option<String>,
    /// What it lists once it has answered that it is ready.
    listed_once_ready: Option<Vec<TerminalDescriptor>>,
    /// The console of an agent it holds, listed once asked to reconnect it,
    /// or why that fails.
    held: Option<Result<TerminalDescriptor, String>>,
    /// Owner authentication connects once before and once after the scan.
    owner_probes: usize,
}

fn inventory(
    socket: &Path,
    proof: HostSessionProof,
    mut inventory: Inventory,
) -> thread::JoinHandle<()> {
    let listener = UnixListener::bind(socket).unwrap();
    thread::spawn(move || {
        let mut stream = accept_within(&listener);
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        while let Some(request) = read_frame::<ClientEnvelope>(&mut stream).unwrap() {
            let response = match request.request {
                ClientRequest::Attach { terminal_id, .. } => match inventory.held.take() {
                    Some(Ok(console)) => {
                        inventory.terminals.push(console);
                        attached(&inventory.terminals, terminal_id)
                    }
                    Some(Err(reason)) => Err(ProtocolError::new(
                        ProtocolErrorCode::TerminalUnavailable,
                        reason,
                        false,
                    )),
                    None => attached(&inventory.terminals, terminal_id),
                },
                request => Ok(match request {
                    ClientRequest::Connect { .. } => ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: Vec::new(),
                    },
                    ClientRequest::BuildInfo => ServerResponse::BuildInfo {
                        version: "fixture".into(),
                    },
                    ClientRequest::Detach { .. } => ServerResponse::Detached,
                    ClientRequest::StartupState => {
                        use crate::terminal::ipc::StartupState;
                        ServerResponse::StartupState(if inventory.recovery_only {
                            StartupState::Restoring { awaiting: 1 }
                        } else if let Some(detail) = inventory.retained.clone() {
                            StartupState::Retained { detail }
                        } else {
                            if let Some(listed) = inventory.listed_once_ready.take() {
                                inventory.terminals = listed;
                            }
                            StartupState::Ready
                        })
                    }
                    // A daemon lists in identity order.
                    ClientRequest::ListPage { after: None } => ServerResponse::ListedPage {
                        terminals: {
                            let mut terminals = inventory.terminals.clone();
                            terminals.sort_by_key(|terminal| terminal.session.id);
                            terminals
                        },
                        complete: true,
                    },
                    ClientRequest::ReadTerminalRemovalBasis { .. }
                    | ClientRequest::ReadCapturedTerminalRemovalBasis { .. } => {
                        ServerResponse::TerminalRemovalBasis(TerminalRemovalBasis::Absent {
                            owner: proof.clone(),
                            latest_worker: None,
                            history_epoch: 0,
                        })
                    }
                    ClientRequest::ChatList => ServerResponse::ChatListed {
                        sessions: inventory.chats.clone(),
                    },
                    ClientRequest::ReadWorkspaceMetadata {
                        query: crate::workspace_model::metadata::Query::Agents,
                    } => ServerResponse::WorkspaceMetadata(
                        crate::workspace_model::metadata::Reply::Agents {
                            identity: uuid::Uuid::nil(),
                            agents: inventory.agents.clone(),
                        },
                    ),
                    other => panic!("a Close proof sent {other:?}"),
                }),
            };
            answer(&mut stream, &proof, request.request_id, response);
        }
        for _ in 0..inventory.owner_probes {
            accept_within(&listener);
        }
    })
}

fn no_holder(_: crate::model::TerminalId) -> Result<Option<i32>, String> {
    Ok(None)
}

/// A fixture daemon at `socket`, connected as readiness connects it.
fn ready_at(socket: &Path) -> Result<ReadyDaemon, String> {
    Ok(ReadyDaemon {
        socket: socket.to_owned(),
        client: ControlClient::connect(socket).map_err(|error| error.to_string())?,
    })
}

fn reconcile_at(
    session: TerminalSession,
    explicit_retry: bool,
    socket: &Path,
    proc_root: &Path,
) -> Result<RecoveredTerminal, String> {
    reconcile_with(session, explicit_retry, socket, proc_root, |_, _| Ok(None))
}

/// What a pane says Retry will do has to be what Retry does, so both get the
/// same saved terminal and the same inventory.
#[test]
fn what_a_pane_says_is_what_retry_does() {
    use super::super::terminal_failure::{
        TERMINAL_DAEMON_RESTARTED, TERMINAL_MOVED, TERMINAL_NOT_HOSTED, TERMINAL_RETIRED,
        TERMINAL_SUPERSEDED, missing_terminal_message,
    };
    #[derive(Debug, PartialEq)]
    enum Press {
        Launches,
        Adopts,
        Refuses,
    }
    let held = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let descendant = |directory: &Path, of: &TerminalSession, on: &HostSessionProof| {
        let mut live = session(directory, on);
        live.recovery_origin = Some(of.id);
        hosted(&live)
    };
    type Case<'a> = (
        &'static str,
        Press,
        &'a dyn Fn(&Path) -> (TerminalSession, HostSessionProof, Vec<TerminalDescriptor>),
    );
    let cases: [Case; 6] = [
        (TERMINAL_NOT_HOSTED, Press::Launches, &|directory| {
            let saved = session(directory, &other_boot("old"));
            (saved, proof("current"), Vec::new())
        }),
        (TERMINAL_DAEMON_RESTARTED, Press::Launches, &|directory| {
            (
                session(directory, &proof("old")),
                proof("current"),
                Vec::new(),
            )
        }),
        (TERMINAL_RETIRED, Press::Refuses, &|directory| {
            (
                session(directory, &proof("current")),
                proof("current"),
                Vec::new(),
            )
        }),
        (TERMINAL_MOVED, Press::Adopts, &|directory| {
            let saved = session(directory, &proof("current"));
            let live = descendant(directory, &saved, &proof("current"));
            (saved, proof("current"), vec![live])
        }),
        (TERMINAL_SUPERSEDED, Press::Refuses, &|directory| {
            let saved = session(directory, &proof("current"));
            let first = descendant(directory, &saved, &proof("current"));
            let second = descendant(directory, &saved, &proof("current"));
            (saved, proof("current"), vec![first, second])
        }),
        (TERMINAL_SUPERSEDED, Press::Refuses, &|directory| {
            let mut saved = session(directory, &proof("old"));
            saved.launch.program = "/usr/bin/codex".into();
            saved.launch.arguments = vec!["resume".into(), held.into()];
            let mut live = session(directory, &proof("current"));
            live.launch = saved.launch.clone();
            (saved, proof("current"), vec![hosted(&live)])
        }),
    ];
    for (message, press, case) in cases {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let (saved, daemon, terminals) = case(directory.path());
        assert_eq!(
            missing_terminal_message(&saved, &daemon, &terminals),
            message
        );
        let _lease = lease(directory.path(), &daemon);
        // A launch checks ownership twice and an adoption once. A refusal
        // that gets as far as the conversation has checked it once too.
        let probes = match (&press, terminals.len(), saved.launch.arguments.is_empty()) {
            (Press::Launches, _, _) => 2,
            (Press::Adopts, _, _) => 1,
            (Press::Refuses, _, false) => 1,
            (Press::Refuses, _, true) => 0,
        };
        let server = discovery(&socket, daemon.clone(), terminals, probes);
        let id = saved.id;
        let result = reconcile_at(saved, true, &socket, directory.path());
        server.join().unwrap();
        let actual = match result {
            Err(_) => Press::Refuses,
            Ok(recovered)
                if recovered.session.recovery_origin == Some(id)
                    && matches!(
                        recovered.session.continuity,
                        TerminalContinuity::RelaunchAvailable { .. }
                    ) =>
            {
                Press::Launches
            }
            Ok(_) => Press::Adopts,
        };
        assert_eq!(actual, press, "{message}");
    }
}

#[test]
fn a_retry_with_no_proof_does_not_start_a_conversation_a_live_terminal_holds() {
    let id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    for held in [true, false] {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let daemon = proof("current");
        let mut saved = session(directory.path(), &daemon);
        saved.launch.program = "/usr/bin/codex".into();
        saved.launch.arguments = vec!["resume".into(), id.into()];
        saved.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: saved.launch.clone(),
            last_exit: None,
        };
        let mut live = session(directory.path(), &daemon);
        if held {
            live.launch = saved.launch.clone();
        }
        let server = discovery(&socket, daemon, vec![hosted(&live)], 0);
        let result = reconcile_without_proof(saved, false, || ready_at(&socket));
        server.join().unwrap();
        assert_eq!(result.is_err(), held);
    }
    // A plain shell has no conversation to protect, so no daemon is asked.
    let directory = tempfile::tempdir().unwrap();
    let mut saved = session(directory.path(), &proof("current"));
    saved.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: saved.launch.clone(),
        last_exit: None,
    };
    let result = reconcile_without_proof(saved, false, || panic!("no daemon is needed"));
    assert!(result.is_ok());
}

/// While the daemon restores, every path that would read its inventory or
/// ask it to start something says so, rather than relaying its refusal of
/// the request or concluding from a partial inventory. Build information
/// remains available during recovery, so these paths must check startup state.
#[test]
fn every_path_that_would_rely_on_a_restoring_daemon_says_it_is_restoring() {
    use super::super::terminal_failure::{TERMINAL_NOT_HOSTED, TERMINALS_RESTORING};
    let restoring = || Inventory {
        recovery_only: true,
        ..Default::default()
    };
    let ready = Inventory::default;
    let served = |directory: &Path, served: Inventory| {
        let socket = directory.join("daemon.sock");
        (inventory(&socket, proof("current"), served), socket)
    };
    let saved_shell = |directory: &Path, live: bool| {
        let mut saved = session(directory, &other_boot("old"));
        if !live {
            saved.continuity = TerminalContinuity::RelaunchAvailable {
                recipe: saved.launch.clone(),
                last_exit: None,
            };
        }
        saved
    };
    for (daemon, expected) in [
        (restoring(), TERMINALS_RESTORING),
        (ready(), TERMINAL_NOT_HOSTED),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let saved = saved_shell(directory.path(), true);
        let (server, socket) = served(directory.path(), daemon);
        let mut client = ControlClient::connect(&socket).unwrap();
        // A shared pane's open.
        assert_eq!(
            hosted_proving_absence(&saved, &mut client).map(|_| ()),
            Err(expected.into())
        );
        // An initial pane's attach at startup.
        assert_eq!(
            super::super::initial_terminal_from_daemon(&saved, &mut client)
                .map_err(|failure| failure.into_reason()),
            Err(expected.into())
        );
        drop(client);
        server.join().unwrap();
    }
    // Retry on a pane with a live proof, and on one without.
    for live in [true, false] {
        let directory = tempfile::tempdir().unwrap();
        let saved = saved_shell(directory.path(), live);
        let (server, socket) = served(directory.path(), restoring());
        let result = if live {
            reconcile_at(saved, true, &socket, directory.path())
        } else {
            reconcile_without_proof(saved, true, || ready_at(&socket))
        };
        server.join().unwrap();
        assert_eq!(
            result.err(),
            Some(TERMINALS_RESTORING.to_owned()),
            "live {live}"
        );
    }
    // A restoring daemon still lists and attaches, so a press reaches a
    // terminal it lists without waiting for the restore to finish.
    let directory = tempfile::tempdir().unwrap();
    let saved = session(directory.path(), &proof("current"));
    let (server, socket) = served(
        directory.path(),
        Inventory {
            terminals: vec![hosted(&saved)],
            ..restoring()
        },
    );
    let result = reconcile_at(saved.clone(), true, &socket, directory.path());
    server.join().unwrap();
    let recovered = result.unwrap();
    assert_eq!(recovered.session.id, saved.id);
    assert!(!recovered.attach_completed);
    // A retained daemon also lists and attaches, so the same press reaches
    // a listed terminal, and one it doesn't list keeps that daemon's detail.
    for listed in [true, false] {
        let directory = tempfile::tempdir().unwrap();
        let saved = session(directory.path(), &proof("current"));
        let (server, socket) = served(
            directory.path(),
            Inventory {
                terminals: if listed {
                    vec![hosted(&saved)]
                } else {
                    Vec::new()
                },
                retained: Some("holder 7 did not answer".into()),
                ..Default::default()
            },
        );
        let result = reconcile_at(saved.clone(), true, &socket, directory.path());
        server.join().unwrap();
        match result {
            Ok(recovered) => {
                assert!(listed);
                assert_eq!(recovered.session.id, saved.id);
            }
            Err(refusal) => {
                assert!(!listed);
                assert!(refusal.contains("holder 7 did not answer"), "{refusal}");
            }
        }
    }
    // A terminal listed only once the daemon is ready is reached from
    // the inventory read after it answered.
    let directory = tempfile::tempdir().unwrap();
    let saved = session(directory.path(), &proof("current"));
    let (server, socket) = served(
        directory.path(),
        Inventory {
            listed_once_ready: Some(vec![hosted(&saved)]),
            ..Default::default()
        },
    );
    let result = reconcile_at(saved.clone(), true, &socket, directory.path());
    server.join().unwrap();
    assert_eq!(result.unwrap().session.id, saved.id);
    // The console of a held agent is listed once the press has the daemon
    // reconnect it. When that fails, the pane says what the daemon says.
    let failure = "Press Try again on its pane to reconnect it: the console did not start";
    for reconnects in [true, false] {
        for retry in [true, false] {
            let directory = tempfile::tempdir().unwrap();
            let saved = session(directory.path(), &proof("current"));
            let (server, socket) = served(
                directory.path(),
                Inventory {
                    held: Some(if reconnects {
                        Ok(hosted(&saved))
                    } else {
                        Err(failure.into())
                    }),
                    ..Default::default()
                },
            );
            let result = if retry {
                reconcile_at(saved.clone(), true, &socket, directory.path())
                    .map(|recovered| recovered.session.id)
            } else {
                let mut client = ControlClient::connect(&socket).unwrap();
                hosted_proving_absence(&saved, &mut client).map(|_| saved.id)
            };
            server.join().unwrap();
            let expected = if reconnects {
                Ok(saved.id)
            } else {
                Err(failure.to_owned())
            };
            assert_eq!(result, expected, "retry {retry}");
        }
    }
    // Once restored, a Retry without a proof goes ahead.
    let directory = tempfile::tempdir().unwrap();
    let saved = saved_shell(directory.path(), false);
    let (server, socket) = served(directory.path(), ready());
    let result = reconcile_without_proof(saved, true, || ready_at(&socket));
    server.join().unwrap();
    assert!(result.is_ok());
}

#[test]
fn a_partial_inventory_during_startup_does_not_prove_a_terminal_is_gone() {
    struct Daemon {
        ready: bool,
        before_ready: Vec<TerminalDescriptor>,
        after_ready: Vec<TerminalDescriptor>,
        admits: bool,
    }
    let list = |daemon: &mut Daemon| {
        Ok(if daemon.ready {
            daemon.after_ready.clone()
        } else {
            daemon.before_ready.clone()
        })
    };
    let ready = |daemon: &mut Daemon| {
        if daemon.admits {
            daemon.ready = true;
            Ok(())
        } else {
            Err("the daemon is still recovering".to_owned())
        }
    };
    let directory = tempfile::tempdir().unwrap();
    let saved = session(directory.path(), &proof("old"));
    let listed = hosted(&saved);
    // Listed at once: attach without asking anything more.
    let mut daemon = Daemon {
        ready: false,
        before_ready: vec![listed.clone()],
        after_ready: Vec::new(),
        admits: false,
    };
    let found = inventory_proving_absence(&saved, &mut daemon, list, ready).unwrap();
    assert_eq!(found.len(), 1);
    assert!(!daemon.ready);
    // Listed only once startup finished: that second inventory decides.
    let mut daemon = Daemon {
        ready: false,
        before_ready: Vec::new(),
        after_ready: vec![listed],
        admits: true,
    };
    let found = inventory_proving_absence(&saved, &mut daemon, list, ready).unwrap();
    assert_eq!(found.len(), 1);
    // Still starting up: no answer, rather than an absence.
    let mut daemon = Daemon {
        ready: false,
        before_ready: Vec::new(),
        after_ready: Vec::new(),
        admits: false,
    };
    assert!(inventory_proving_absence(&saved, &mut daemon, list, ready).is_err());
}

#[test]
fn only_a_ready_daemon_can_show_that_a_terminal_is_gone() {
    use crate::terminal::ipc::StartupState;
    assert_eq!(admitted(StartupState::Ready), Ok(()));
    // Restoring ends on its own, so the pane says that in its own words.
    assert_eq!(
        admitted(StartupState::Restoring { awaiting: 2 }),
        Err(super::super::terminal_failure::TERMINALS_RESTORING.to_owned())
    );
    // A retained failure doesn't, so its detail is kept.
    let retained = admitted(StartupState::Retained {
        detail: "holder 7 did not answer".into(),
    })
    .unwrap_err();
    assert!(retained.contains("holder 7 did not answer"), "{retained}");
}

fn other_boot(incarnation: &str) -> HostSessionProof {
    HostSessionProof {
        boot_id: crate::model::BootId::new("a-previous-boot"),
        ..proof(incarnation)
    }
}

fn exited(id: crate::model::TerminalId, launch: &LaunchRecipe) -> TerminalDescriptor {
    let mut listed = TerminalDescriptor::relaunchable(id, launch.clone(), None);
    listed.session.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: launch.clone(),
        last_exit: Some(crate::model::TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 1,
        }),
    };
    listed
}

fn descriptor(session: &TerminalSession) -> TerminalDescriptor {
    let mut descriptor = TerminalDescriptor::relaunchable(session.id, session.launch.clone(), None);
    descriptor.session = session.clone();
    descriptor
}

/// One process outside the daemon's tree that carries this marker.
fn process_with(proc_root: &Path, marker: String) {
    let process = proc_root.join("4242");
    fs::create_dir(&process).unwrap();
    fs::write(process.join("stat"), "4242 (sh) S 1 4242 4242 0").unwrap();
    fs::write(process.join("cmdline"), "sh\0").unwrap();
    fs::write(process.join("environ"), format!("{marker}\0")).unwrap();
}

/// Serves `served`, and returns what a Close proof says about `saved`.
fn prove(
    saved: &TerminalSession,
    current: HostSessionProof,
    served: Inventory,
    proc_root: &Path,
) -> Result<(), String> {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let _lease = lease(directory.path(), &current);
    let server = inventory(&socket, current, served);
    let result =
        prove_not_hosted_at(saved, &socket, proc_root, no_holder, &[]).map_err(|kept| kept.reason);
    server.join().unwrap();
    result
}

#[test]
fn the_device_must_prove_the_terminal_named_by_the_capture() {
    use crate::workspace_model::{
        removal::TerminalCleanupAuthority,
        views::{CapturedTerminalSource, Pane, Scope},
    };
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let socket = root.join("daemon.sock");
    let current = proof("current");
    let _lease = lease(root, &current);
    let source = session(root, &proof("old"));
    let another = session(root, &proof("old"));
    let authority = TerminalCleanupAuthority::Shared {
        basis: None,
        capture: Some(CapturedTerminalSource {
            registry: uuid::Uuid::new_v4(),
            repository: root.to_owned(),
            scope: Scope::Worktree {
                repository: root.to_owned(),
                path: root.to_owned(),
            },
            view_revision: 1,
            model_sequence: 1,
            before: Box::new(Pane {
                id: crate::model::CardId::new(),
                title: "Another terminal".into(),
                user_title: None,
                agent_title: None,
                width_fraction: 0.5,
                scope: None,
                pending_terminal_start: false,
                kind: crate::model::CardKind::Terminal(another),
            }),
        }),
    };
    let server = inventory(&socket, current, Inventory::default());
    let reply = crate::close_proof::answer(
        CloseProofRequest {
            session: source,
            leave: Vec::new(),
            authority,
        },
        Evidence {
            socket: &socket,
            proc_root: root,
            holder: |_| panic!("the supplied terminal did not match the captured source"),
            lease_wait: TEST_LEASE_WAIT,
            hosted_native: &|_, _| false,
        },
    );
    server.join().unwrap();
    assert!(matches!(reply, CloseProofReply::Kept(_)));
}

#[test]
fn a_completed_source_can_prove_absence_but_still_checks_surviving_descendants() {
    for survivor in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let mut saved = session(directory.path(), &proof("old"));
        saved.continuity = crate::model::TerminalContinuity::Exited {
            last_exit: crate::model::TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 1,
            },
        };
        if survivor {
            process_with(
                directory.path(),
                format!("CAGENTS_TERMINAL_ID={}", saved.id),
            );
        }
        let result = prove(
            &saved,
            proof("current"),
            Inventory {
                owner_probes: if survivor { 1 } else { 2 },
                ..Default::default()
            },
            directory.path(),
        );
        if survivor {
            assert!(result.unwrap_err().contains("4242"));
        } else {
            assert_eq!(result, Ok(()));
        }
    }
}

#[test]
fn a_reboot_proves_an_unlisted_terminal_gone() {
    let directory = tempfile::tempdir().unwrap();
    let saved = session(directory.path(), &other_boot("old"));
    let served = Inventory {
        owner_probes: 2,
        ..Default::default()
    };
    assert_eq!(
        prove(&saved, proof("current"), served, directory.path()),
        Ok(())
    );
}

#[test]
fn a_reboot_does_not_excuse_a_replacement_running_on_this_boot() {
    let directory = tempfile::tempdir().unwrap();
    let saved = session(directory.path(), &other_boot("old"));
    // Started on this boot, then lost by a daemon that didn't adopt it.
    process_with(
        directory.path(),
        format!("CAGENTS_RECOVERY_ORIGIN={}", saved.id),
    );
    let served = Inventory {
        owner_probes: 1,
        ..Default::default()
    };
    let refusal = prove(&saved, proof("current"), served, directory.path()).unwrap_err();
    assert!(refusal.contains("4242"), "{refusal}");
}

/// A saved agent terminal from before a reboot whose conversation another
/// pane resumed: Retry refuses it while that pane holds the conversation,
/// so Close must not keep it for that pane's writer, which a daemon that
/// adopted it after a restart doesn't count as its own process, while the
/// daemon still lists that pane's terminal.
#[test]
fn a_conversation_another_terminal_resumed_does_not_keep_the_pane() {
    use std::os::unix::fs::symlink;

    let directory = tempfile::tempdir().unwrap();
    let conversation = "12345678-1234-4234-8234-123456789abc";
    let mut saved = session(directory.path(), &other_boot("old"));
    saved.launch.program = "claude".into();
    saved.launch.arguments = vec!["--resume".into(), conversation.into()];
    let mut resumed = session(directory.path(), &proof("current"));
    resumed.launch = saved.launch.clone();
    let current = proof("current");
    resumed.continuity = TerminalContinuity::Live {
        host_session_id: current.host_session_id.clone(),
        boot_id: current.boot_id.clone(),
        host_incarnation: current.host_incarnation.clone(),
    };
    let writer = |environment: String| {
        let root = tempfile::tempdir().unwrap();
        process_with(root.path(), environment);
        let process = root.path().join("4242");
        symlink("/usr/bin/claude", process.join("exe")).unwrap();
        fs::write(
            process.join("cmdline"),
            format!("claude\0--resume\0{conversation}\0"),
        )
        .unwrap();
        root
    };
    let served = |owner_probes| Inventory {
        terminals: vec![descriptor(&resumed)],
        owner_probes,
        ..Default::default()
    };

    let theirs = writer(format!("CAGENTS_TERMINAL_ID={}", resumed.id));
    assert_eq!(
        prove(&saved, current.clone(), served(2), theirs.path()),
        Ok(())
    );

    // Once the daemon no longer lists that terminal, no pane claims its
    // writer, which may as well be this terminal's.
    let unlisted = Inventory {
        owner_probes: 1,
        ..Default::default()
    };
    let refusal = prove(&saved, current.clone(), unlisted, theirs.path()).unwrap_err();
    assert!(
        refusal.contains("still running this terminal's conversation"),
        "{refusal}"
    );

    // One no Cagents terminal started may be what this one left running.
    let unknown = writer("PATH=/bin".into());
    let refusal = prove(&saved, current, served(1), unknown.path()).unwrap_err();
    assert!(
        refusal.contains("still running this terminal's conversation"),
        "{refusal}"
    );
}

#[test]
fn a_daemon_restart_on_the_same_boot_is_not_proof_while_a_process_survives() {
    let directory = tempfile::tempdir().unwrap();
    // New session and incarnation IDs, the same kernel boot.
    let saved = session(directory.path(), &proof("before-restart"));
    process_with(
        directory.path(),
        format!("CAGENTS_TERMINAL_ID={}", saved.id),
    );
    let current = proof("after-restart");
    assert_ne!(saved.continuity.live_proof().unwrap(), current);
    assert_eq!(
        saved.continuity.live_proof().unwrap().boot_id,
        current.boot_id
    );
    let served = Inventory {
        owner_probes: 1,
        ..Default::default()
    };
    let refusal = prove(&saved, current, served, directory.path()).unwrap_err();
    assert!(refusal.contains("PID 4242"), "{refusal}");
    assert!(refusal.contains("Stop it"), "{refusal}");
    assert!(!refusal.contains(&saved.id.to_string()), "{refusal}");
    assert!(!refusal.contains("automatic recovery"), "{refusal}");
}

/// The launch a recovery terminal saves: a named scope wrapping the provider.
fn in_named_scope(saved: &mut TerminalSession) {
    saved.launch.program = "/usr/bin/systemd-run".into();
    saved.launch.arguments = [
        "--user",
        "--scope",
        "--quiet",
        "--unit=recovered-1",
        "--slice=app.slice",
        "env",
        "claude",
    ]
    .map(String::from)
    .into();
}

#[test]
fn a_process_in_the_saved_scope_is_not_proof_even_with_its_markers_cleared() {
    let directory = tempfile::tempdir().unwrap();
    let mut saved = session(directory.path(), &proof("before-restart"));
    in_named_scope(&mut saved);
    process_with(directory.path(), "PATH=/usr/bin".into());
    fs::write(
        directory.path().join("4242/cgroup"),
        "0::/user.slice/app.slice/recovered-1.scope\n",
    )
    .unwrap();
    let served = Inventory {
        owner_probes: 1,
        ..Default::default()
    };
    fs::write(directory.path().join("4242/comm"), "claude\n").unwrap();
    let refusal = prove(&saved, proof("after-restart"), served, directory.path()).unwrap_err();
    assert!(refusal.starts_with("claude (PID 4242)"), "{refusal}");
    // The unit name is the only link here, and another launch can reuse it.
    assert!(refusal.contains("recovered-1"), "{refusal}");
    assert!(
        refusal.contains("If it came from this terminal"),
        "{refusal}"
    );
}

#[test]
fn a_marked_process_in_the_saved_scope_is_named_as_this_terminals_own() {
    let directory = tempfile::tempdir().unwrap();
    let mut saved = session(directory.path(), &proof("before-restart"));
    in_named_scope(&mut saved);
    process_with(
        directory.path(),
        format!("CAGENTS_TERMINAL_ID={}", saved.id),
    );
    fs::write(
        directory.path().join("4242/cgroup"),
        "0::/user.slice/app.slice/recovered-1.scope\n",
    )
    .unwrap();
    let served = Inventory {
        owner_probes: 1,
        ..Default::default()
    };
    let refusal = prove(&saved, proof("after-restart"), served, directory.path()).unwrap_err();
    assert!(refusal.contains("started by this terminal"), "{refusal}");
    assert!(!refusal.contains("If it came from"), "{refusal}");
}

#[test]
fn a_process_that_cannot_be_read_is_not_called_a_survivor() {
    let directory = tempfile::tempdir().unwrap();
    let saved = session(directory.path(), &proof("before-restart"));
    process_with(directory.path(), "PATH=/usr/bin".into());
    // An exec in progress briefly publishes no arguments.
    fs::write(directory.path().join("4242/cmdline"), "").unwrap();
    let served = Inventory {
        owner_probes: 1,
        ..Default::default()
    };
    let refusal = prove(&saved, proof("after-restart"), served, directory.path()).unwrap_err();
    assert!(refusal.contains("was kept"), "{refusal}");
    assert!(refusal.contains("in a moment"), "{refusal}");
    assert!(!refusal.contains("Stop"), "{refusal}");
}

#[test]
fn a_process_in_another_scope_does_not_keep_a_scoped_pane() {
    let directory = tempfile::tempdir().unwrap();
    let mut saved = session(directory.path(), &proof("before-restart"));
    in_named_scope(&mut saved);
    process_with(directory.path(), "PATH=/usr/bin".into());
    fs::write(
        directory.path().join("4242/cgroup"),
        "0::/user.slice/app.slice/recovered-10.scope\n",
    )
    .unwrap();
    let served = Inventory {
        owner_probes: 2,
        ..Default::default()
    };
    assert_eq!(
        prove(&saved, proof("after-restart"), served, directory.path()),
        Ok(())
    );
}

#[test]
fn a_daemon_restart_on_the_same_boot_proves_it_gone_once_nothing_survives() {
    let directory = tempfile::tempdir().unwrap();
    let saved = session(directory.path(), &proof("before-restart"));
    let served = Inventory {
        owner_probes: 2,
        ..Default::default()
    };
    assert_eq!(
        prove(&saved, proof("after-restart"), served, directory.path()),
        Ok(())
    );
}

#[test]
fn an_unadopted_holder_is_not_proof_even_with_no_visible_marker() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let saved = session(directory.path(), &proof("before-restart"));
    let current = proof("after-restart");
    let id = saved.id;
    let _lease = lease(directory.path(), &current);
    let served = Inventory {
        owner_probes: 1,
        ..Default::default()
    };
    let server = inventory(&socket, current, served);
    let kept = prove_not_hosted_at(
        &saved,
        &socket,
        directory.path(),
        |terminal| {
            assert_eq!(terminal, id);
            Ok(Some(4242))
        },
        &[],
    )
    .unwrap_err();
    server.join().unwrap();
    assert!(!crate::close_proof::kept_for_held_agent(&kept));
    assert_eq!(kept.reason, unadopted_refusal(4242));

    // Unreadable holder evidence is unknown, not absent.
    let socket = directory.path().join("unreadable.sock");
    let served = Inventory {
        owner_probes: 1,
        ..Default::default()
    };
    let server = inventory(&socket, proof("after-restart"), served);
    let refusal = prove_not_hosted_at(
        &saved,
        &socket,
        directory.path(),
        |_| Err("unreadable".into()),
        &[],
    )
    .unwrap_err()
    .reason;
    server.join().unwrap();
    assert!(refusal.contains("can't confirm"), "{refusal}");
}

#[test]
fn a_daemon_in_startup_recovery_cannot_prove_an_absence() {
    let directory = tempfile::tempdir().unwrap();
    let saved = session(directory.path(), &other_boot("old"));
    for served in [
        Inventory {
            recovery_only: true,
            ..Default::default()
        },
        Inventory {
            retained: Some("holder did not answer".into()),
            ..Default::default()
        },
    ] {
        let refusal = prove(&saved, proof("current"), served, directory.path()).unwrap_err();
        assert!(refusal.contains("Startup recovery"), "{refusal}");
        assert!(refusal.contains("The pane was kept"), "{refusal}");
    }
}

#[test]
fn the_same_daemon_forgetting_a_terminal_still_needs_no_surviving_process() {
    let directory = tempfile::tempdir().unwrap();
    let owner = proof("same");
    let saved = session(directory.path(), &owner);
    process_with(
        directory.path(),
        format!("CAGENTS_TERMINAL_ID={}", saved.id),
    );
    let served = Inventory {
        owner_probes: 1,
        ..Default::default()
    };
    assert!(prove(&saved, owner, served, directory.path()).is_err());
}

#[test]
fn any_listed_identity_keeps_the_pane_whatever_proof_or_boot_it_reports() {
    let directory = tempfile::tempdir().unwrap();
    let saved = session(directory.path(), &other_boot("old"));
    let served = Inventory {
        terminals: vec![descriptor(&saved)],
        ..Default::default()
    };
    assert_eq!(
        prove(&saved, proof("current"), served, directory.path()),
        Err(STILL_HOSTED.into())
    );
}

#[test]
fn a_running_continuation_keeps_the_pane_across_a_reboot() {
    let current = proof("current");
    let directory = tempfile::tempdir().unwrap();
    let saved = session(directory.path(), &other_boot("old"));

    let mut upgraded = session(directory.path(), &current);
    upgraded.id = TerminalId::new();
    let mut handed_off = descriptor(&upgraded);
    handed_off.upgrade_sources = vec![saved.clone()];

    let mut replaced = session(directory.path(), &current);
    replaced.id = TerminalId::new();
    replaced.recovery_origin = Some(saved.id);

    for hosted in [handed_off, descriptor(&replaced)] {
        let served = Inventory {
            terminals: vec![hosted],
            ..Default::default()
        };
        assert_eq!(
            prove(&saved, current.clone(), served, directory.path()),
            Err(CONTINUED.into())
        );
    }
}

#[test]
fn a_finished_descendant_does_not_keep_the_pane() {
    let current = proof("current");
    let directory = tempfile::tempdir().unwrap();
    let saved = session(directory.path(), &other_boot("old"));
    let mut replaced = session(directory.path(), &other_boot("older"));
    replaced.id = TerminalId::new();
    replaced.recovery_origin = Some(saved.id);
    let served = Inventory {
        terminals: vec![descriptor(&replaced)],
        owner_probes: 2,
        ..Default::default()
    };
    assert_eq!(prove(&saved, current, served, directory.path()), Ok(()));
}

fn chat(
    id: TerminalId,
    launch: &LaunchRecipe,
    terminal: Option<TerminalSession>,
) -> crate::chat::Session {
    crate::chat::Session {
        native_continuity: Default::default(),
        owned_codex_listener: None,
        id,
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Omp,
            recipe: launch.clone(),
            session_id: None,
            draft_model: None,
        },
        proof: None,
        terminal: terminal.map(Box::new),
    }
}

#[test]
fn a_conversation_using_the_terminal_keeps_the_pane_across_a_reboot() {
    let directory = tempfile::tempdir().unwrap();
    let saved = session(directory.path(), &other_boot("old"));
    for chat in [
        chat(saved.id, &saved.launch, None),
        chat(TerminalId::new(), &saved.launch, Some(saved.clone())),
    ] {
        let served = Inventory {
            chats: vec![chat],
            ..Default::default()
        };
        let refusal = prove(&saved, proof("current"), served, directory.path()).unwrap_err();
        assert!(refusal.contains("conversation"), "{refusal}");
    }
}

#[test]
fn only_an_open_agent_using_the_terminal_keeps_the_pane() {
    use crate::agent_execution::{Agent, HostedSession, Origin, Placement, Spec, Surface, Target};
    let directory = tempfile::tempdir().unwrap();
    let saved = session(directory.path(), &other_boot("old"));
    let agent = |session, console, closed| Agent {
        name: None,
        id: crate::model::AgentId::new(),
        origin: Origin::User,
        spec: Spec {
            provider: crate::agent::Provider::Claude,
            account: None,
            target: Target {
                repository: "/execution/.git".into(),
                directory: "/execution/cwd".into(),
                placement: None,
            },
            surface: Surface::Chat,
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        },
        placement: Placement::Channel(crate::model::ChannelId::new()),
        session,
        console,
        created_ms: 1,
        closed,
    };
    for open in [
        agent(Some(HostedSession::Terminal(saved.clone())), None, false),
        agent(None, Some(saved.clone()), false),
        agent(
            Some(HostedSession::Chat(chat(
                TerminalId::new(),
                &saved.launch,
                Some(saved.clone()),
            ))),
            None,
            false,
        ),
    ] {
        let served = Inventory {
            agents: vec![open],
            ..Default::default()
        };
        let refusal = prove(&saved, proof("current"), served, directory.path()).unwrap_err();
        assert!(refusal.contains("was kept"), "{refusal}");
    }
    let served = Inventory {
        agents: vec![agent(
            Some(HostedSession::Terminal(saved.clone())),
            None,
            true,
        )],
        owner_probes: 2,
        ..Default::default()
    };
    assert_eq!(
        prove(&saved, proof("current"), served, directory.path()),
        Ok(())
    );
}

/// #2102: the pane is an open agent's conversation whose provider the
/// daemon no longer hosts. Proof names the exact conversation for a
/// separate checked Close and does not retire it.
#[test]
fn a_lost_agents_pane_proof_names_the_retained_conversation_without_retiring_it() {
    use crate::agent_execution::{Agent, HostedSession, Origin, Placement, Spec, Surface, Target};
    let directory = tempfile::tempdir().unwrap();
    let saved = session(directory.path(), &proof("old"));
    let agent = |origin| Agent {
        name: None,
        id: crate::model::AgentId::new(),
        origin,
        spec: Spec {
            provider: crate::agent::Provider::Claude,
            account: None,
            target: Target {
                repository: "/execution/.git".into(),
                directory: "/execution/cwd".into(),
                placement: None,
            },
            surface: Surface::Chat,
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        },
        placement: Placement::Channel(crate::model::ChannelId::new()),
        session: Some(HostedSession::Chat(crate::chat::Session {
            native_continuity: crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 },
            ..chat(saved.id, &saved.launch, None)
        })),
        console: Some(saved.clone()),
        created_ms: 1,
        closed: false,
    };
    // The device's proof read may be abandoned even after the inventory
    // request was accepted. It must never send a retained Close itself.
    let runtime = tempfile::tempdir().unwrap();
    let socket = runtime.path().join("daemon.sock");
    let current = proof("current");
    let _lease = lease(runtime.path(), &current);
    let server = inventory(
        &socket,
        current,
        Inventory {
            agents: vec![agent(Origin::User)],
            owner_probes: 2,
            ..Default::default()
        },
    );
    let answer = crate::close_proof::answer(
        CloseProofRequest {
            session: saved.clone(),
            leave: Vec::new(),
            authority: super::super::shared_views::TerminalCleanupAuthority::Local,
        },
        Evidence {
            socket: &socket,
            proc_root: directory.path(),
            holder: no_holder,
            lease_wait: TEST_LEASE_WAIT,
            hosted_native: &|_, _| false,
        },
    );
    server.join().unwrap();
    assert!(
        matches!(answer, CloseProofReply::Retained { conversation, .. }
        if conversation.id == saved.id)
    );

    // #8982: its helper still runs without its console. That needs the
    // person's consent, and names what else ends the agent.
    for origin in [
        Origin::User,
        Origin::Child {
            parent: crate::agent_execution::Lineage(TerminalId::new()),
        },
    ] {
        let runtime = tempfile::tempdir().unwrap();
        let socket = runtime.path().join("daemon.sock");
        let current = proof("current");
        let _lease = lease(runtime.path(), &current);
        let held = agent(origin);
        let server = inventory(
            &socket,
            current,
            Inventory {
                agents: vec![held.clone()],
                owner_probes: 1,
                ..Default::default()
            },
        );
        let kept = prove_not_hosted_at(&saved, &socket, directory.path(), |_| Ok(Some(4242)), &[])
            .unwrap_err();
        server.join().unwrap();
        assert!(crate::close_proof::kept_for_held_agent(&kept), "{kept:?}");
        // An ID can hold these digits by chance.
        let reason = kept.reason.replace(&held.id.to_string(), "");
        assert!(!reason.contains("4242"), "{kept:?}");
        assert_eq!(
            kept.reason
                .contains(&format!("cagents agent close {}", held.id)),
            matches!(held.origin, Origin::User),
            "{kept:?}"
        );
    }

    // A scheduled agent is its automation's to end: nothing is asked.
    let served = Inventory {
        agents: vec![agent(Origin::Automation {
            id: uuid::Uuid::new_v4(),
        })],
        ..Default::default()
    };
    let refusal = prove(&saved, proof("current"), served, directory.path()).unwrap_err();
    assert!(refusal.contains("Only what started it"), "{refusal}");

    // A pane kept for another reason keeps its agent too: nothing is
    // closed until every check has let the pane go. The inventory panics
    // on any conversation Close.
    process_with(
        directory.path(),
        format!("CAGENTS_TERMINAL_ID={}", saved.id),
    );
    let served = Inventory {
        agents: vec![agent(Origin::User)],
        owner_probes: 1,
        ..Default::default()
    };
    let refusal = prove(&saved, proof("current"), served, directory.path()).unwrap_err();
    assert!(refusal.contains("4242"), "{refusal}");
}

#[test]
fn the_agent_refusal_names_the_close_command_only_when_it_can_work() {
    use crate::agent_execution::{Agent, HostedSession, Origin, Placement, Spec, Surface, Target};
    use crate::chat::NativeContinuity;
    let launch = LaunchRecipe::shell("/execution/cwd".into()).unwrap();
    let chat_with = |continuity| crate::chat::Session {
        native_continuity: continuity,
        ..chat(TerminalId::new(), &launch, None)
    };
    let agent = |session| Agent {
        name: None,
        id: crate::model::AgentId::new(),
        origin: Origin::User,
        spec: Spec {
            provider: crate::agent::Provider::Claude,
            account: None,
            target: Target {
                repository: "/execution/.git".into(),
                directory: "/execution/cwd".into(),
                placement: None,
            },
            surface: Surface::Chat,
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        },
        placement: Placement::Channel(crate::model::ChannelId::new()),
        session,
        console: None,
        created_ms: 1,
        closed: false,
    };
    let boot = proof("current").boot_id;
    // A retained actor that died in this boot closes once the daemon
    // proves nothing of it runs; a conversation with no owner to prove
    // that by has no route.
    assert!(agent_close_can_release(
        &agent(Some(HostedSession::Chat(chat_with(
            NativeContinuity::RetainedClaudeActor { protocol: 2 }
        )))),
        &[],
        &boot
    ));
    let lost = chat_with(NativeContinuity::ReconnectOnly);
    assert!(!agent_close_can_release(
        &agent(Some(HostedSession::Chat(lost.clone()))),
        &[],
        &boot
    ));
    assert!(agent_close_can_release(
        &agent(Some(HostedSession::Chat(lost.clone()))),
        std::slice::from_ref(&lost),
        &boot
    ));
    assert!(!agent_close_can_release(
        &agent(Some(HostedSession::Chat(chat_with(
            NativeContinuity::ReconnectOnly
        )))),
        &[],
        &boot
    ));
    assert!(agent_close_can_release(
        &agent(Some(HostedSession::Chat(chat_with(
            NativeContinuity::Durable {
                provider_version: "1".into()
            }
        )))),
        &[],
        &boot
    ));
    assert!(agent_close_can_release(&agent(None), &[], &boot));

    let command = |agent: &Agent| format!("cagents agent close {}", agent.id);
    let own = agent(None);
    assert!(open_agent_refusal(&own, &[], &boot).contains(&command(&own)));
    let lost_session = lost.clone();
    let lost_agent = agent(Some(HostedSession::Chat(lost)));
    assert!(!open_agent_refusal(&lost_agent, &[], &boot).contains(&command(&lost_agent)));
    assert!(open_agent_refusal(&lost_agent, &[], &boot).contains("no way to close"));

    // A changed kernel boot gives the daemon a way to close a lost agent.
    let left_behind = crate::chat::Session {
        proof: Some(other_boot("old")),
        ..lost_session.clone()
    };
    let earlier = agent(Some(HostedSession::Chat(left_behind.clone())));
    let named = open_agent_refusal(&earlier, &[], &boot);
    assert!(named.contains(&command(&earlier)), "{named}");
    assert!(named.contains("outside Cagents"), "{named}");
    // Not from this boot's own proof, or from one that isn't complete.
    let this_boot = crate::chat::Session {
        proof: Some(proof("old")),
        ..lost_session.clone()
    };
    let incomplete = crate::chat::Session {
        proof: Some(HostSessionProof {
            host_incarnation: HostIncarnation::new(""),
            ..other_boot("old")
        }),
        ..lost_session
    };
    for session in [this_boot, incomplete] {
        let held = agent(Some(HostedSession::Chat(session)));
        assert!(open_agent_refusal(&held, &[], &boot).contains("no way to close"));
    }
    // Whoever started it decides, and an automation's agent has no route.
    let child = Agent {
        origin: Origin::Child {
            parent: crate::agent_execution::Lineage(TerminalId::new()),
        },
        ..earlier.clone()
    };
    let refusal = open_agent_refusal(&child, &[], &boot);
    assert!(!refusal.contains("cagents agent close"), "{refusal}");
    assert!(refusal.contains("Only what started it"), "{refusal}");
    let scheduled = Agent {
        origin: Origin::Automation {
            id: uuid::Uuid::new_v4(),
        },
        ..earlier
    };
    assert!(open_agent_refusal(&scheduled, &[], &boot).contains("no way to close"));

    // The daemon refuses a shell closing an agent it doesn't own.
    for origin in [
        Origin::Child {
            parent: crate::agent_execution::Lineage(TerminalId::new()),
        },
        Origin::Automation {
            id: uuid::Uuid::new_v4(),
        },
    ] {
        let other = Agent {
            origin,
            ..agent(None)
        };
        let refusal = open_agent_refusal(&other, &[], &boot);
        assert!(!refusal.contains("cagents agent close"), "{refusal}");
        assert!(refusal.contains("Only what started it"), "{refusal}");
    }
}

#[test]
fn an_unreachable_daemon_is_not_proof() {
    let directory = tempfile::tempdir().unwrap();
    let saved = session(directory.path(), &other_boot("old"));
    assert_eq!(
        prove_not_hosted_at(
            &saved,
            &directory.path().join("daemon.sock"),
            directory.path(),
            no_holder,
            &[],
        ),
        Err(UNREACHABLE.into())
    );
}

#[test]
fn a_socket_that_does_not_hold_the_daemon_lease_is_not_proof() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let saved = session(directory.path(), &other_boot("old"));
    // Nothing holds cagentsd.lock, whatever this listener claims to be.
    let server = inventory(&socket, proof("impostor"), Inventory::default());
    assert_eq!(
        prove_not_hosted_at(&saved, &socket, directory.path(), no_holder, &[]),
        Err(UNREACHABLE.into())
    );
    server.join().unwrap();
}

#[test]
fn a_recovery_in_progress_holds_the_proof_back_until_it_has_finished() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let saved = session(directory.path(), &other_boot("old"));
    let _recovering = crate::daemon::RecoveryLease::acquire(&socket, Duration::ZERO).unwrap();
    let refusal = prove_not_hosted_at(&saved, &socket, directory.path(), no_holder, &[])
        .unwrap_err()
        .reason;
    assert!(refusal.contains("being recovered"), "{refusal}");
}

#[test]
fn an_incomplete_saved_identity_is_not_proof() {
    let directory = tempfile::tempdir().unwrap();
    let mut incomplete = other_boot("old");
    incomplete.host_incarnation = HostIncarnation::new("");
    let saved = session(directory.path(), &incomplete);
    let refusal = prove_not_hosted_at(
        &saved,
        &directory.path().join("daemon.sock"),
        directory.path(),
        no_holder,
        &[],
    )
    .unwrap_err()
    .reason;
    assert!(refusal.contains("incomplete"), "{refusal}");
}

fn absent_basis() -> TerminalRemovalBasis {
    TerminalRemovalBasis::Absent {
        owner: proof("current"),
        latest_worker: None,
        history_epoch: 0,
    }
}

#[test]
fn a_window_asks_the_daemon_for_the_exact_close_proof() {
    let directory = tempfile::tempdir().unwrap();
    let saved = session(directory.path(), &other_boot("old"));
    let authority = super::super::shared_views::TerminalCleanupAuthority::Local;
    let left = UnreadableProcess::fixture(7, 70, "ssh-agent");
    let mut asked = None;
    let receipt = prove_removal_with(
        &saved,
        std::slice::from_ref(&left),
        &authority,
        false,
        |request| {
            asked = Some(request);
            Ok(CloseProofReply::Proven(absent_basis()))
        },
    )
    .expect("the device proved the terminal gone");
    assert_eq!(receipt.basis, absent_basis());
    let asked = asked.expect("the device was asked");
    assert_eq!(asked.session, saved);
    assert_eq!(asked.leave, [left]);
    assert_eq!(asked.authority, authority);
}

#[test]
fn what_a_device_keeps_a_device_window_keeps_with_the_processes_to_leave() {
    let directory = tempfile::tempdir().unwrap();
    let saved = session(directory.path(), &other_boot("old"));
    let authority = super::super::shared_views::TerminalCleanupAuthority::Local;
    let kept = KeptPane {
        reason: "Cagents can't check whether ssh-agent came from this terminal".into(),
        unreadable: vec![UnreadableProcess::fixture(7, 70, "ssh-agent")],
    };
    let refusal = prove_removal_with(&saved, &[], &authority, false, |_| {
        Ok(CloseProofReply::Kept(kept.clone()))
    })
    .unwrap_err();
    assert_eq!(refusal, kept, "Close anyway still names what to leave");
    // The device couldn't be asked at all: the pane stays, in its words.
    let refusal = prove_removal_with(&saved, &[], &authority, false, |_| {
        Err(KeptPane::from("Update that device."))
    })
    .unwrap_err();
    assert_eq!(refusal.reason, "Update that device.");
}

/// The device read the basis before it checked anything, but removing the
/// pane is still this window's Close deciding.
#[test]
fn a_basis_the_closes_authority_does_not_permit_keeps_the_pane_even_if_a_device_proved_it() {
    let directory = tempfile::tempdir().unwrap();
    let saved = session(directory.path(), &other_boot("old"));
    let authority = super::super::shared_views::TerminalCleanupAuthority::Shared {
        basis: Some(TerminalRemovalBasis::Worker {
            owner: proof("current"),
            instance: uuid::Uuid::new_v4(),
        }),
        capture: None,
    };
    for reply in [
        CloseProofReply::Proven(absent_basis()),
        CloseProofReply::Proven(TerminalRemovalBasis::Worker {
            owner: proof("current"),
            instance: uuid::Uuid::new_v4(),
        }),
    ] {
        let refusal =
            prove_removal_with(&saved, &[], &authority, false, |_| Ok(reply.clone())).unwrap_err();
        assert_eq!(refusal.reason, STILL_HOSTED);
    }
}

#[test]
fn a_session_scoped_close_is_refused_before_anything_is_proven_or_asked() {
    let directory = tempfile::tempdir().unwrap();
    let saved = session(directory.path(), &other_boot("old"));
    let authority = super::super::shared_views::TerminalCleanupAuthority::Local;
    let refusal = prove_removal_with(&saved, &[], &authority, true, |_| {
        panic!("an agent-scoped Close cannot request proof")
    })
    .unwrap_err();
    assert!(
        refusal.reason.contains("can't check whether the terminal"),
        "{refusal:?}"
    );
}

fn publish_closed_receipt(runtime: &Path, source: &TerminalSession) {
    let holders = runtime.join("holders");
    crate::secure_file::prepare_private_directory(&holders).unwrap();
    let current = crate::terminal::holder::Process::read(std::process::id() as i32).unwrap();
    let dead = crate::terminal::holder::Process {
        pid: current.pid,
        start: current.start.wrapping_add(1),
    };
    let boot = source
        .continuity
        .live_proof()
        .expect("closed receipt fixture requires live proof")
        .boot_id;
    let record = crate::terminal::holder::Record {
        version: 5,
        build: None,
        kind: crate::daemon::holder_registry::Kind::Terminal,
        application: crate::instance::APPLICATION_ID.into(),
        boot,
        terminal: source.id,
        holder: dead.clone(),
        root: dead,
    };
    let recovery = crate::terminal::holder::Recovery {
        source: source.clone(),
        previous_sources: Vec::new(),
        relaunches: Vec::new(),
        options: crate::terminal::TerminalSpawnOptions::default(),
        execution_environment: None,
        execution_recipe: None,
        archived_history: None,
        launched_ceiling: None,
    };
    crate::terminal::holder::cleanup::publish_in(&holders, &record, &recovery).unwrap();
}

#[test]
fn verified_closed_receipt_prevents_automatic_relaunch_while_allowing_explicit_retry() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let original = session(directory.path(), &proof("old"));
    let replacement_proof = proof("replacement");
    let _lease = lease(directory.path(), &replacement_proof);
    publish_closed_receipt(directory.path(), &original);

    // Automatic single-terminal recovery settles as already-closed / relaunch
    // available (unified with batched restore) rather than failing or spawning.
    let server = discovery(&socket, replacement_proof.clone(), Vec::new(), 2);
    let reconciled = reconcile_at(original.clone(), false, &socket, directory.path())
        .expect("verified closed receipt must offer relaunch instead of failing");
    server.join().unwrap();
    assert!(reconciled.already_closed);
    assert!(!reconciled.attach_completed);
    assert_eq!(reconciled.session.id, original.id);
    assert_eq!(reconciled.expected_host, Some(replacement_proof.clone()));
    assert!(matches!(
        reconciled.session.continuity,
        TerminalContinuity::RelaunchAvailable {
            last_exit: None,
            ..
        }
    ));
    assert_eq!(
        super::super::terminal_launch::recovered_start_mode(&reconciled),
        Ok(super::super::TerminalStartMode::AlreadyClosed)
    );
    drop(reconciled);

    // Read-only batched inspection produces the exact same already-closed
    // relaunch-available classification.
    fs::remove_file(&socket).unwrap();
    let server = discovery(&socket, replacement_proof.clone(), Vec::new(), 2);
    let batched_inventory = RecoveryInventory::default();
    let inspected = reconcile_batched_on(
        original.clone(),
        &socket,
        false,
        false,
        &batched_inventory,
        std::slice::from_ref(&original),
        || ready_at(&socket),
        directory.path(),
        |_, _| Ok(None),
    )
    .expect("read-only inspection should settle as absent rather than unavailable");
    drop(batched_inventory);
    server.join().unwrap();
    assert!(inspected.already_closed);
    assert!(!inspected.attach_completed);
    assert_eq!(inspected.session.id, original.id);
    assert_eq!(inspected.expected_host, Some(replacement_proof.clone()));
    assert!(matches!(
        inspected.session.continuity,
        TerminalContinuity::RelaunchAvailable {
            last_exit: None,
            ..
        }
    ));
    assert_eq!(
        super::super::terminal_launch::recovered_start_mode(&inspected),
        Ok(super::super::TerminalStartMode::AlreadyClosed)
    );
    drop(inspected);

    // Explicit Retry still launches cleanly even when a `.closed` receipt exists.
    fs::remove_file(&socket).unwrap();
    let server = discovery(&socket, replacement_proof.clone(), Vec::new(), 2);
    let retried = reconcile_at(original.clone(), true, &socket, directory.path()).unwrap();
    server.join().unwrap();
    assert!(!retried.already_closed);
    assert_ne!(retried.session.id, original.id);
    assert_eq!(retried.expected_host, Some(replacement_proof.clone()));
    drop(retried);

    // A prior-boot receipt must not suppress recovery after reboot.
    let reboot_dir = tempfile::tempdir().unwrap();
    let reboot_socket = reboot_dir.path().join("daemon.sock");
    let prior_boot = session(reboot_dir.path(), &other_boot("old"));
    let _reboot_lease = lease(reboot_dir.path(), &replacement_proof);
    publish_closed_receipt(reboot_dir.path(), &prior_boot);
    let server = discovery(&reboot_socket, replacement_proof, Vec::new(), 2);
    let recovered = reconcile_at(prior_boot.clone(), false, &reboot_socket, reboot_dir.path())
        .expect("prior-boot receipt must not suppress recovery");
    server.join().unwrap();
    assert!(!recovered.already_closed);
    assert_ne!(recovered.session.id, prior_boot.id);
}

#[test]
fn already_closed_terminal_preserves_saved_transcript_and_offers_relaunch() {
    use cosmic::Application as _;

    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let mut original = session(directory.path(), &proof("old"));
    let transcript_path = directory.path().join(format!("{}.log", original.id));
    let saved_text = "saved terminal output before close\nsecond line\n";
    fs::write(&transcript_path, saved_text).unwrap();
    original.transcript_path = Some(transcript_path.clone());

    let replacement_proof = proof("replacement");
    let _lease = lease(directory.path(), &replacement_proof);
    publish_closed_receipt(directory.path(), &original);

    // Single-terminal reconcile preserves the original identity and transcript path.
    let server = discovery(&socket, replacement_proof.clone(), Vec::new(), 2);
    let single = reconcile_at(original.clone(), false, &socket, directory.path()).unwrap();
    server.join().unwrap();
    assert!(single.already_closed);
    assert!(!single.attach_completed);
    assert_eq!(single.session.id, original.id);
    assert_eq!(
        single.session.transcript_path,
        Some(transcript_path.clone())
    );
    assert_eq!(fs::read_to_string(&transcript_path).unwrap(), saved_text);
    drop(single);

    // Batched restore preserves the exact same identity and transcript path.
    fs::remove_file(&socket).unwrap();
    let server = discovery(&socket, replacement_proof, Vec::new(), 2);
    let batched_inventory = RecoveryInventory::default();
    let batched = reconcile_batched_on(
        original.clone(),
        &socket,
        false,
        false,
        &batched_inventory,
        std::slice::from_ref(&original),
        || ready_at(&socket),
        directory.path(),
        |_, _| Ok(None),
    )
    .unwrap();
    drop(batched_inventory);
    server.join().unwrap();
    assert!(batched.already_closed);
    assert!(!batched.attach_completed);
    assert_eq!(batched.session.id, original.id);
    assert_eq!(
        batched.session.transcript_path,
        Some(transcript_path.clone())
    );
    assert_eq!(fs::read_to_string(&transcript_path).unwrap(), saved_text);
    drop(batched);

    // In the UI, settling an already-closed terminal offers the dormant
    // relaunch presentation (never a blank failed pane) and keeps the original
    // terminal identity, saved transcript path, and transcript controls intact.
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.durable.cards[0].id;
    app.card_state_mut(card).unwrap().kind = crate::model::CardKind::Terminal(original.clone());
    app.cards.insert(card, super::super::CardRuntime::Loading);
    app.lifecycle.register(
        card,
        super::super::Exposure::Visible,
        super::super::Residency::Hydrating { epoch: 1 },
        std::time::Instant::now(),
    );
    app.begin_terminal_start(card);

    drop(app.update(super::super::Message::TerminalAlreadyClosed {
        card,
        terminal: original.id,
        directory: super::super::saved_terminal::Directory::Available,
    }));

    assert!(!matches!(
        app.cards.get(&card),
        Some(super::super::CardRuntime::Failed(_))
    ));
    assert!(app.saved_terminal_view(card).is_some());
    let entry = app
        .saved_terminals
        .entries
        .get_mut(&card)
        .expect("already-closed terminal should present saved-terminal relaunch controls");
    entry.allow_user_for_test();
    assert!(app.saved_terminal_ready(card));
    assert!(app.saved_terminal_diagnostics_allowed(card));
    assert!(matches!(
        &app.card_state(card).unwrap().kind,
        crate::model::CardKind::Terminal(saved)
            if saved.id == original.id && saved.transcript_path.as_ref() == Some(&transcript_path)
    ));
    assert_eq!(fs::read_to_string(&transcript_path).unwrap(), saved_text);
}

#[test]
fn intentionally_closed_terminal_never_resurrects_automatically() {
    use cosmic::Application as _;

    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let original = session(directory.path(), &proof("old"));
    let replacement_proof = proof("replacement");
    let _lease = lease(directory.path(), &replacement_proof);
    publish_closed_receipt(directory.path(), &original);

    // Neither single-terminal reconcile nor batched restore authorizes a spawn
    // for a terminal whose same-boot holder already published a `.closed` receipt.
    let server = discovery(&socket, replacement_proof, Vec::new(), 2);
    let recovered = reconcile_at(original.clone(), false, &socket, directory.path()).unwrap();
    server.join().unwrap();
    assert!(recovered.already_closed);
    let mode = super::super::terminal_launch::recovered_start_mode(&recovered).unwrap();
    assert_eq!(mode, super::super::TerminalStartMode::AlreadyClosed);

    // Even if `open_terminal` were ever invoked directly with `AlreadyClosed`,
    // it refuses to spawn a replacement process.
    let (wake_tx, _) = async_channel::unbounded();
    let err = super::super::terminal_launch::open_terminal(
        crate::device::DeviceEndpoint::LOCAL,
        None,
        crate::model::CardId::new(),
        recovered,
        mode,
        crate::terminal::TerminalConfig::default(),
        wake_tx,
        false,
        None,
    )
    .expect_err("open_terminal must refuse to spawn an already-closed terminal");
    assert!(err.contains("already closed"), "{err}");

    // Once a stale open pane settles as already-closed, subsequent automatic
    // starts (`Background` or `Open`) do nothing — no process is spawned until
    // the person explicitly asks to relaunch.
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.durable.cards[0].id;
    app.card_state_mut(card).unwrap().kind = crate::model::CardKind::Terminal(original.clone());
    app.cards.insert(card, super::super::CardRuntime::Loading);
    app.lifecycle.register(
        card,
        super::super::Exposure::Visible,
        super::super::Residency::Hydrating { epoch: 1 },
        std::time::Instant::now(),
    );
    app.begin_terminal_start(card);
    drop(app.update(super::super::Message::TerminalAlreadyClosed {
        card,
        terminal: original.id,
        directory: super::super::saved_terminal::Directory::Available,
    }));
    assert!(!app.terminal_start_in_flight(card));
    for intent in [
        super::super::TerminalStartIntent::Background,
        super::super::TerminalStartIntent::Open,
    ] {
        let task = app.start_terminal(card, original.clone(), true, intent);
        assert_eq!(
            task.units(),
            0,
            "automatic start ({intent:?}) must not resurrect an already-closed terminal"
        );
        assert!(!app.terminal_start_in_flight(card));
    }

    // A pane the person deliberately closed stays closed even if a late
    // already-closed notification arrives for its terminal.
    app.card_state_mut(card).unwrap().existence = crate::model::Existence::Closed {
        tombstone: crate::model::Tombstone {
            operation_id: None,
            closed_at_unix_ms: 1,
            reason: None,
        },
    };
    app.saved_terminals.entries.remove(&card);
    app.lifecycle.register(
        card,
        super::super::Exposure::Visible,
        super::super::Residency::Hydrating { epoch: 2 },
        std::time::Instant::now(),
    );
    app.begin_terminal_start(card);
    drop(app.update(super::super::Message::TerminalAlreadyClosed {
        card,
        terminal: original.id,
        directory: super::super::saved_terminal::Directory::Available,
    }));
    assert!(!app.durable.cards[0].existence.is_open());
    assert!(app.saved_terminal_view(card).is_none());
    assert!(!app.terminal_start_in_flight(card));
}

#[test]
fn closed_receipt_allows_close_past_lineage_unit_unreadable_but_keeps_conversation() {
    use std::os::unix::fs::symlink;

    let current = proof("after-restart");
    let prove_in = |runtime: &Path, saved: &TerminalSession, proc_root: &Path, probes: usize| {
        let socket = runtime.join("daemon.sock");
        let _ = fs::remove_file(&socket);
        let server = inventory(
            &socket,
            current.clone(),
            Inventory {
                owner_probes: probes,
                ..Default::default()
            },
        );
        let result = prove_not_hosted_at(saved, &socket, proc_root, no_holder, &[])
            .map_err(|kept| kept.reason);
        server.join().unwrap();
        result
    };

    // 1. Lingering lineage process on both live-proof and Exited sources.
    let runtime = tempfile::tempdir().unwrap();
    let _lease = lease(runtime.path(), &current);
    let proc_root = tempfile::tempdir().unwrap();
    let saved = session(runtime.path(), &proof("before-restart"));
    process_with(
        proc_root.path(),
        format!("CAGENTS_TERMINAL_ID={}", saved.id),
    );
    assert!(prove_in(runtime.path(), &saved, proc_root.path(), 1).is_err());
    publish_closed_receipt(runtime.path(), &saved);
    assert_eq!(
        prove_in(runtime.path(), &saved, proc_root.path(), 2),
        Ok(())
    );

    let mut ended = saved;
    ended.continuity = TerminalContinuity::Exited {
        last_exit: crate::model::TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 1,
        },
    };
    assert_eq!(
        prove_in(runtime.path(), &ended, proc_root.path(), 2),
        Ok(())
    );

    // 2. Lingering process in the saved systemd unit.
    let unit_runtime = tempfile::tempdir().unwrap();
    let _unit_lease = lease(unit_runtime.path(), &current);
    let unit_proc = tempfile::tempdir().unwrap();
    let mut scoped = session(unit_runtime.path(), &proof("before-restart"));
    in_named_scope(&mut scoped);
    process_with(unit_proc.path(), "PATH=/usr/bin".into());
    fs::write(
        unit_proc.path().join("4242/cgroup"),
        "0::/user.slice/app.slice/recovered-1.scope\n",
    )
    .unwrap();
    assert!(prove_in(unit_runtime.path(), &scoped, unit_proc.path(), 1).is_err());
    publish_closed_receipt(unit_runtime.path(), &scoped);
    assert_eq!(
        prove_in(unit_runtime.path(), &scoped, unit_proc.path(), 2),
        Ok(())
    );

    // 3. Unreadable process.
    let unreadable_runtime = tempfile::tempdir().unwrap();
    let _unreadable_lease = lease(unreadable_runtime.path(), &current);
    let unreadable_proc = tempfile::tempdir().unwrap();
    let unreadable_saved = session(unreadable_runtime.path(), &proof("before-restart"));
    let _ = unreadable_process(unreadable_proc.path());
    assert!(
        prove_in(
            unreadable_runtime.path(),
            &unreadable_saved,
            unreadable_proc.path(),
            1
        )
        .is_err()
    );
    publish_closed_receipt(unreadable_runtime.path(), &unreadable_saved);
    assert_eq!(
        prove_in(
            unreadable_runtime.path(),
            &unreadable_saved,
            unreadable_proc.path(),
            2
        ),
        Ok(())
    );

    // 4. Live conversation writer is STILL protected even with a verified
    // `.closed` receipt and even when a lower-PID lineage process appears first.
    let conv_runtime = tempfile::tempdir().unwrap();
    let _conv_lease = lease(conv_runtime.path(), &current);
    let conv_proc = tempfile::tempdir().unwrap();
    let conversation = "12345678-1234-4234-8234-123456789abc";
    let mut agent = session(conv_runtime.path(), &proof("before-restart"));
    agent.launch.program = "claude".into();
    agent.launch.arguments = vec!["--resume".into(), conversation.into()];
    publish_closed_receipt(conv_runtime.path(), &agent);

    let lineage_pid = u32::MAX - 3;
    let lineage_dir = conv_proc.path().join(lineage_pid.to_string());
    fs::create_dir(&lineage_dir).unwrap();
    fs::write(
        lineage_dir.join("stat"),
        format!("{lineage_pid} (sleep) S 1 {lineage_pid} {lineage_pid} 0"),
    )
    .unwrap();
    fs::write(lineage_dir.join("cmdline"), "sleep\0").unwrap();
    fs::write(
        lineage_dir.join("environ"),
        format!("CAGENTS_TERMINAL_ID={}\0", agent.id),
    )
    .unwrap();

    let conv_pid = u32::MAX - 2;
    let conv_dir = conv_proc.path().join(conv_pid.to_string());
    fs::create_dir(&conv_dir).unwrap();
    fs::write(
        conv_dir.join("stat"),
        format!("{conv_pid} (claude) S 1 {conv_pid} {conv_pid} 0"),
    )
    .unwrap();
    symlink("/usr/bin/claude", conv_dir.join("exe")).unwrap();
    fs::write(
        conv_dir.join("cmdline"),
        format!("claude\0--resume\0{conversation}\0"),
    )
    .unwrap();
    fs::write(conv_dir.join("environ"), "PATH=/bin\0").unwrap();

    let refusal = prove_in(conv_runtime.path(), &agent, conv_proc.path(), 1).unwrap_err();
    assert!(
        refusal.contains("still running this terminal's conversation"),
        "{refusal}"
    );
    assert!(refusal.contains(&conv_pid.to_string()), "{refusal}");

    // Even when another live terminal is listed and the conversation writer
    // carries both that terminal's ID and this session's recovery origin,
    // the conversation check must still fail closed and refuse Close.
    let other_hosted = session(conv_runtime.path(), &current);
    fs::write(
        conv_dir.join("environ"),
        format!(
            "CAGENTS_TERMINAL_ID={}\0CAGENTS_RECOVERY_ORIGIN={}\0",
            other_hosted.id, agent.id
        ),
    )
    .unwrap();
    let socket = conv_runtime.path().join("daemon.sock");
    let _ = fs::remove_file(&socket);
    let server = inventory(
        &socket,
        current.clone(),
        Inventory {
            terminals: vec![descriptor(&other_hosted)],
            owner_probes: 1,
            ..Default::default()
        },
    );
    let refusal = prove_not_hosted_at(&agent, &socket, conv_proc.path(), no_holder, &[])
        .unwrap_err()
        .reason;
    server.join().unwrap();
    assert!(
        refusal.contains("still running this terminal's conversation"),
        "{refusal}"
    );
    assert!(refusal.contains(&conv_pid.to_string()), "{refusal}");

    // Once the conversation writer exits, only the lingering lineage process
    // remains, which the verified `.closed` receipt allows Close to pass over.
    fs::remove_dir_all(&conv_dir).unwrap();
    assert_eq!(
        prove_in(conv_runtime.path(), &agent, conv_proc.path(), 2),
        Ok(())
    );
}
