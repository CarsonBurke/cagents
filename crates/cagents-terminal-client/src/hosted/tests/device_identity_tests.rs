use std::{fs, os::unix::net::UnixListener, path::PathBuf, time::Duration};

use cagents::{
    device::{Device, DeviceId},
    terminal::{
        CellSnapshot, CellText, RenderSnapshot, RowSnapshot, TerminalEvent, TerminalSpawnOptions,
        ipc::{
            ClientEnvelope, ClientRequest, MAX_FRAME_BYTES, PROTOCOL_VERSION, ProtocolError,
            ProtocolErrorCode, ResumeCursor, ServerEnvelope, ServerMessage, ServerResponse,
            TerminalDescriptor, TerminalSnapshot, WireTerminalEvent,
            capabilities::{Capabilities, Capability, read_hello},
            read_frame, write_frame,
        },
    },
    test_fixture::terminal::{accept_connection, proof},
};

use super::{HostedTerminalHandle, session};

struct BoundBridge {
    _root: tempfile::TempDir,
    config: PathBuf,
    socket: PathBuf,
    listener: UnixListener,
}

impl BoundBridge {
    fn new(name: &str, device_id: Option<DeviceId>) -> Self {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("devices.json");
        let entry = match device_id {
            Some(id) => serde_json::json!({
                "name": name,
                "host": name,
                "executable": "cagents",
                "device_id": id,
            }),
            None => serde_json::json!({
                "name": name,
                "host": name,
                "executable": "cagents",
            }),
        };
        fs::write(
            &config,
            serde_json::to_vec(&serde_json::json!({ "devices": [entry] })).unwrap(),
        )
        .unwrap();

        let token = &uuid::Uuid::new_v4().simple().to_string()[..12];
        let directory = root.path().join(format!("device-{token}"));
        fs::create_dir(&directory).unwrap();
        let socket = directory.join("daemon.sock");
        let listener = cagents::descriptor::bind(&socket).unwrap();
        cagents::device::register_test_bridge(config.clone(), name, directory).unwrap();
        Self {
            _root: root,
            config,
            socket,
            listener,
        }
    }
}

fn device_id() -> DeviceId {
    uuid::Uuid::new_v4().to_string().parse().unwrap()
}

fn attached_descriptor(session: cagents::model::TerminalSession) -> TerminalDescriptor {
    let mut descriptor = TerminalDescriptor::relaunchable(session.id, session.launch, None);
    descriptor.attached = true;
    descriptor
}

#[test]
fn bound_device_initial_attach_refuses_older_daemon_before_resuming() {
    let expected = device_id();
    let bridge = BoundBridge::new("older-attach", Some(expected));
    let session = session();
    let handle =
        HostedTerminalHandle::connect_at(bridge.socket.clone(), session.id, None, |_| {}).unwrap();
    handle
        .input(b"must-not-reach-older-daemon".to_vec())
        .unwrap();

    let mut stream = accept_connection(&bridge.listener);
    let hello = read_hello::<ClientEnvelope>(&mut stream, MAX_FRAME_BYTES)
        .unwrap()
        .unwrap();
    assert_eq!(
        hello.capabilities.unwrap(),
        Some(Capabilities::only(Capability::DeviceIdentity))
    );
    assert_eq!(hello.device_id, Some(expected));
    assert!(matches!(
        &hello.envelope.request,
        ClientRequest::Connect {
            expected_host: None,
            resume,
        } if resume.is_empty()
    ));

    // Simulate a pre-identity same-protocol daemon: ignores the identity offer
    // and answers with a plain Connected frame carrying no device ID.
    let older_proof = proof("older-daemon");
    write_frame(
        &mut stream,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(hello.envelope.request_id),
            proof: older_proof.clone(),
            message: ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: older_proof,
                    resumed: Vec::new(),
                },
            },
        },
    )
    .unwrap();

    let error = handle
        .wait_until_attached(Duration::from_secs(2))
        .unwrap_err();
    assert!(error.contains(&expected.to_string()), "{error}");
    assert_eq!(handle.proof(), None);
    assert!(read_frame::<ClientEnvelope>(&mut stream).unwrap().is_none());
}

#[test]
fn bound_device_initial_spawn_refuses_older_daemon_before_resuming() {
    let expected = device_id();
    let bridge = BoundBridge::new("older-spawn", Some(expected));
    let session = session();
    let handle = HostedTerminalHandle::attach_or_spawn_at(
        bridge.socket.clone(),
        session,
        TerminalSpawnOptions::default(),
        None,
        |_| {},
    )
    .unwrap();
    handle
        .input(b"must-not-reach-older-daemon".to_vec())
        .unwrap();

    let mut stream = accept_connection(&bridge.listener);
    let hello = read_hello::<ClientEnvelope>(&mut stream, MAX_FRAME_BYTES)
        .unwrap()
        .unwrap();
    assert_eq!(
        hello.capabilities.unwrap(),
        Some(Capabilities::only(Capability::DeviceIdentity))
    );
    assert_eq!(hello.device_id, Some(expected));
    assert!(matches!(
        &hello.envelope.request,
        ClientRequest::Connect {
            expected_host: None,
            resume,
        } if resume.is_empty()
    ));

    let older_proof = proof("older-spawn-daemon");
    write_frame(
        &mut stream,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(hello.envelope.request_id),
            proof: older_proof.clone(),
            message: ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: older_proof,
                    resumed: Vec::new(),
                },
            },
        },
    )
    .unwrap();

    let error = handle
        .wait_until_attached(Duration::from_secs(2))
        .unwrap_err();
    assert!(error.contains(&expected.to_string()), "{error}");
    assert_eq!(handle.proof(), None);
    assert!(read_frame::<ClientEnvelope>(&mut stream).unwrap().is_none());
}

#[test]
fn bound_device_matching_daemon_attaches_and_preserves_reconnect_cursors() {
    let expected = device_id();
    let bridge = BoundBridge::new("match-attach", Some(expected));
    let session = session();
    let terminal_id = session.id;
    let handle =
        HostedTerminalHandle::connect_at(bridge.socket.clone(), terminal_id, None, |_| {}).unwrap();

    let daemon_proof = proof("matching-daemon");
    let identity = Capabilities::only(Capability::DeviceIdentity);

    // Initial connection: Connect withholds resume until identity is verified,
    // then Attach replays from (0, 0).
    let mut stream = accept_connection(&bridge.listener);
    let hello = read_hello::<ClientEnvelope>(&mut stream, MAX_FRAME_BYTES)
        .unwrap()
        .unwrap();
    assert_eq!(hello.capabilities.unwrap(), Some(identity));
    assert_eq!(hello.device_id, Some(expected));
    assert!(matches!(
        &hello.envelope.request,
        ClientRequest::Connect {
            expected_host: None,
            resume,
        } if resume.is_empty()
    ));
    write_frame(
        &mut stream,
        &identity.with_device_id(
            ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(hello.envelope.request_id),
                proof: daemon_proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: daemon_proof.clone(),
                        resumed: Vec::new(),
                    },
                },
            },
            Some(expected),
        ),
    )
    .unwrap();

    let attach: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert_eq!(attach.proof, Some(daemon_proof.clone()));
    assert!(matches!(
        attach.request,
        ClientRequest::Attach {
            terminal_id: id,
            after_generation: 0,
            after_event_sequence: 0,
        } if id == terminal_id
    ));
    let visibility: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert!(matches!(
        visibility.request,
        ClientRequest::SetVisibility { terminal_id: id, .. } if id == terminal_id
    ));

    let mut descriptor = attached_descriptor(session.clone());
    descriptor.generation = 3;
    descriptor.event_sequence = 5;
    write_frame(
        &mut stream,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(attach.request_id),
            proof: daemon_proof.clone(),
            message: ServerMessage::Response {
                response: ServerResponse::Attached {
                    terminal: descriptor.clone(),
                },
            },
        },
    )
    .unwrap();
    let grid = RenderSnapshot {
        generation: 3,
        columns: 1,
        rows: 1,
        lines: vec![std::sync::Arc::new(RowSnapshot {
            wrapped: false,
            hyperlinks: Vec::new(),
            cells: vec![CellSnapshot {
                text: CellText::new("ok"),
                ..CellSnapshot::default()
            }],
        })]
        .into(),
        ..RenderSnapshot::empty()
    };
    write_frame(
        &mut stream,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: None,
            proof: daemon_proof.clone(),
            message: ServerMessage::Snapshot {
                terminal_id,
                snapshot: TerminalSnapshot::full(&grid),
            },
        },
    )
    .unwrap();
    write_frame(
        &mut stream,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: None,
            proof: daemon_proof.clone(),
            message: ServerMessage::Event {
                terminal_id,
                sequence: 5,
                event: WireTerminalEvent::Bell,
            },
        },
    )
    .unwrap();
    write_frame(
        &mut stream,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: None,
            proof: daemon_proof.clone(),
            message: ServerMessage::Synchronized {
                terminal_id,
                generation: 3,
                event_sequence: 5,
            },
        },
    )
    .unwrap();
    write_frame(
        &mut stream,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(visibility.request_id),
            proof: daemon_proof.clone(),
            message: ServerMessage::Response {
                response: ServerResponse::Accepted,
            },
        },
    )
    .unwrap();

    handle.wait_until_attached(Duration::from_secs(2)).unwrap();
    assert_eq!(handle.proof(), Some(daemon_proof.clone()));
    loop {
        if handle
            .events()
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            == TerminalEvent::Bell
        {
            break;
        }
    }
    assert_eq!(handle.generation(), 3);

    // Drop the transport to trigger reconnect: now the proof is pinned, so
    // Connect resumes directly with the existing replay cursors (3, 5).
    drop(stream);
    let mut reconnect = accept_connection(&bridge.listener);
    let hello = read_hello::<ClientEnvelope>(&mut reconnect, MAX_FRAME_BYTES)
        .unwrap()
        .unwrap();
    assert_eq!(hello.capabilities.unwrap(), Some(identity));
    assert_eq!(hello.device_id, Some(expected));
    assert_eq!(
        hello.envelope.request,
        ClientRequest::Connect {
            expected_host: Some(daemon_proof.clone()),
            resume: vec![ResumeCursor {
                terminal_id,
                generation: 3,
                event_sequence: 5,
            }],
        }
    );
    write_frame(
        &mut reconnect,
        &identity.with_device_id(
            ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(hello.envelope.request_id),
                proof: daemon_proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: daemon_proof.clone(),
                        resumed: vec![descriptor],
                    },
                },
            },
            Some(expected),
        ),
    )
    .unwrap();
    let visibility: ClientEnvelope = read_frame(&mut reconnect).unwrap().unwrap();
    assert!(matches!(
        visibility.request,
        ClientRequest::SetVisibility { terminal_id: id, .. } if id == terminal_id
    ));
    drop(handle);
}

#[test]
fn bound_device_attach_or_spawn_attaches_existing_after_identity_verification() {
    let expected = device_id();
    let bridge = BoundBridge::new("spawn-existing", Some(expected));
    let session = session();
    let terminal_id = session.id;
    let handle = HostedTerminalHandle::attach_or_spawn_at(
        bridge.socket.clone(),
        session.clone(),
        TerminalSpawnOptions::default(),
        None,
        |_| {},
    )
    .unwrap();
    handle.input(b"after-attach".to_vec()).unwrap();

    let daemon_proof = proof("matching-spawn-existing");
    let identity = Capabilities::only(Capability::DeviceIdentity);
    let mut stream = accept_connection(&bridge.listener);
    let hello = read_hello::<ClientEnvelope>(&mut stream, MAX_FRAME_BYTES)
        .unwrap()
        .unwrap();
    assert_eq!(hello.device_id, Some(expected));
    assert!(matches!(
        &hello.envelope.request,
        ClientRequest::Connect {
            expected_host: None,
            resume,
        } if resume.is_empty()
    ));
    write_frame(
        &mut stream,
        &identity.with_device_id(
            ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(hello.envelope.request_id),
                proof: daemon_proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: daemon_proof.clone(),
                        resumed: Vec::new(),
                    },
                },
            },
            Some(expected),
        ),
    )
    .unwrap();

    let probe: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert!(matches!(
        probe.request,
        ClientRequest::Attach {
            terminal_id: id,
            after_generation: 0,
            after_event_sequence: 0,
        } if id == terminal_id
    ));

    // SetVisibility and queued input wait until the attach probe resolves.
    stream
        .set_read_timeout(Some(Duration::from_millis(80)))
        .unwrap();
    let premature = read_frame::<ClientEnvelope>(&mut stream);
    assert!(
        matches!(
            premature,
            Err(cagents::terminal::ipc::FrameError::Io(ref error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                )
        ),
        "unexpected frame before attach probe resolved: {premature:?}"
    );
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();

    write_frame(
        &mut stream,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(probe.request_id),
            proof: daemon_proof.clone(),
            message: ServerMessage::Response {
                response: ServerResponse::Attached {
                    terminal: attached_descriptor(session),
                },
            },
        },
    )
    .unwrap();

    handle.wait_until_attached(Duration::from_secs(2)).unwrap();
    assert_eq!(handle.proof(), Some(daemon_proof));
    let visibility: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert!(matches!(
        visibility.request,
        ClientRequest::SetVisibility { terminal_id: id, .. } if id == terminal_id
    ));
    let input: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert!(matches!(
        input.request,
        ClientRequest::Input { terminal_id: id, bytes } if id == terminal_id && bytes == *b"after-attach"
    ));
    drop(handle);
}

#[test]
fn bound_device_attach_or_spawn_spawns_when_probe_returns_not_found() {
    let expected = device_id();
    let bridge = BoundBridge::new("spawn-new", Some(expected));
    let session = session();
    let terminal_id = session.id;
    let handle = HostedTerminalHandle::attach_or_spawn_at(
        bridge.socket.clone(),
        session.clone(),
        TerminalSpawnOptions::default(),
        None,
        |_| {},
    )
    .unwrap();
    handle.input(b"after-spawn".to_vec()).unwrap();

    let daemon_proof = proof("matching-spawn-new");
    let identity = Capabilities::only(Capability::DeviceIdentity);
    let mut stream = accept_connection(&bridge.listener);
    let hello = read_hello::<ClientEnvelope>(&mut stream, MAX_FRAME_BYTES)
        .unwrap()
        .unwrap();
    assert_eq!(hello.device_id, Some(expected));
    assert!(matches!(
        &hello.envelope.request,
        ClientRequest::Connect {
            expected_host: None,
            resume,
        } if resume.is_empty()
    ));
    write_frame(
        &mut stream,
        &identity.with_device_id(
            ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(hello.envelope.request_id),
                proof: daemon_proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: daemon_proof.clone(),
                        resumed: Vec::new(),
                    },
                },
            },
            Some(expected),
        ),
    )
    .unwrap();

    let probe: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert!(matches!(
        probe.request,
        ClientRequest::Attach { terminal_id: id, .. } if id == terminal_id
    ));
    write_frame(
        &mut stream,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(probe.request_id),
            proof: daemon_proof.clone(),
            message: ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::TerminalNotFound,
                "terminal not found",
                false,
            )),
        },
    )
    .unwrap();

    let spawn: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert!(matches!(
        &spawn.request,
        ClientRequest::Spawn { session: requested, .. } if requested.id == terminal_id
    ));
    let visibility: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert!(matches!(
        visibility.request,
        ClientRequest::SetVisibility { terminal_id: id, .. } if id == terminal_id
    ));
    let input: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert!(matches!(
        input.request,
        ClientRequest::Input { terminal_id: id, bytes } if id == terminal_id && bytes == *b"after-spawn"
    ));

    write_frame(
        &mut stream,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(spawn.request_id),
            proof: daemon_proof.clone(),
            message: ServerMessage::Response {
                response: ServerResponse::Spawned {
                    terminal: attached_descriptor(session),
                },
            },
        },
    )
    .unwrap();

    handle.wait_until_attached(Duration::from_secs(2)).unwrap();
    assert_eq!(handle.proof(), Some(daemon_proof));
    assert!(
        handle
            .events()
            .try_iter()
            .all(|event| !matches!(event, TerminalEvent::Error { .. }))
    );
    drop(handle);
}

#[test]
fn unbound_legacy_profile_preserves_initial_connect_resume_with_older_daemon() {
    let bridge = BoundBridge::new("legacy-unbound", None);
    let session = session();
    let terminal_id = session.id;
    let handle =
        HostedTerminalHandle::connect_at(bridge.socket.clone(), terminal_id, None, |_| {}).unwrap();

    let mut stream = accept_connection(&bridge.listener);
    let hello = read_hello::<ClientEnvelope>(&mut stream, MAX_FRAME_BYTES)
        .unwrap()
        .unwrap();
    assert_eq!(
        hello.capabilities.unwrap(),
        Some(Capabilities::only(Capability::DeviceIdentity))
    );
    assert_eq!(hello.device_id, None);
    assert_eq!(
        hello.envelope.request,
        ClientRequest::Connect {
            expected_host: None,
            resume: vec![ResumeCursor {
                terminal_id,
                generation: 0,
                event_sequence: 0,
            }],
        }
    );

    let older_proof = proof("legacy-daemon");
    write_frame(
        &mut stream,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(hello.envelope.request_id),
            proof: older_proof.clone(),
            message: ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: older_proof.clone(),
                    resumed: vec![attached_descriptor(session)],
                },
            },
        },
    )
    .unwrap();

    handle.wait_until_attached(Duration::from_secs(2)).unwrap();
    assert_eq!(handle.proof(), Some(older_proof));
    drop(handle);
}

#[test]
fn profile_bound_on_disk_after_load_defers_initial_resume_against_older_daemon() {
    let bridge = BoundBridge::new("bound-on-disk", None);
    let expected = device_id();
    let updated = Device {
        name: "bound-on-disk".into(),
        host: "bound-on-disk".into(),
        executable: "cagents".into(),
    };
    fs::write(
        &bridge.config,
        serde_json::to_vec(&serde_json::json!({
            "devices": [{
                "name": updated.name,
                "host": updated.host,
                "executable": updated.executable,
                "device_id": expected,
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    let session = session();
    let handle =
        HostedTerminalHandle::connect_at(bridge.socket.clone(), session.id, None, |_| {}).unwrap();

    let mut stream = accept_connection(&bridge.listener);
    let hello = read_hello::<ClientEnvelope>(&mut stream, MAX_FRAME_BYTES)
        .unwrap()
        .unwrap();
    assert_eq!(hello.device_id, Some(expected));
    assert!(matches!(
        &hello.envelope.request,
        ClientRequest::Connect {
            expected_host: None,
            resume,
        } if resume.is_empty()
    ));

    let older_proof = proof("older-after-disk-bind");
    write_frame(
        &mut stream,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(hello.envelope.request_id),
            proof: older_proof.clone(),
            message: ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: older_proof,
                    resumed: Vec::new(),
                },
            },
        },
    )
    .unwrap();

    let error = handle
        .wait_until_attached(Duration::from_secs(2))
        .unwrap_err();
    assert!(error.contains(&expected.to_string()), "{error}");
    assert_eq!(handle.proof(), None);
    assert!(read_frame::<ClientEnvelope>(&mut stream).unwrap().is_none());
}

#[test]
fn bound_device_rejects_unsolicited_resume_in_connected() {
    let expected = device_id();
    let bridge = BoundBridge::new("extra-resume", Some(expected));
    let session = session();
    let handle =
        HostedTerminalHandle::connect_at(bridge.socket.clone(), session.id, None, |_| {}).unwrap();

    let mut stream = accept_connection(&bridge.listener);
    let hello = read_hello::<ClientEnvelope>(&mut stream, MAX_FRAME_BYTES)
        .unwrap()
        .unwrap();
    assert!(matches!(
        &hello.envelope.request,
        ClientRequest::Connect {
            expected_host: None,
            resume,
        } if resume.is_empty()
    ));

    let daemon_proof = proof("unsolicited-resume-daemon");
    let identity = Capabilities::only(Capability::DeviceIdentity);
    write_frame(
        &mut stream,
        &identity.with_device_id(
            ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(hello.envelope.request_id),
                proof: daemon_proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: daemon_proof,
                        resumed: vec![attached_descriptor(session)],
                    },
                },
            },
            Some(expected),
        ),
    )
    .unwrap();

    let error = handle
        .wait_until_attached(Duration::from_secs(2))
        .unwrap_err();
    assert!(
        error.contains("before its device identity was verified"),
        "{error}"
    );
    assert_eq!(handle.proof(), None);
    assert!(read_frame::<ClientEnvelope>(&mut stream).unwrap().is_none());
}

#[test]
fn bound_device_with_caller_proof_still_defers_initial_resume_against_older_daemon() {
    let expected = device_id();
    let bridge = BoundBridge::new("caller-proof", Some(expected));
    let session = session();
    let stale_proof = proof("older-with-caller-proof");
    let handle = HostedTerminalHandle::connect_at(
        bridge.socket.clone(),
        session.id,
        Some(stale_proof.clone()),
        |_| {},
    )
    .unwrap();

    let mut stream = accept_connection(&bridge.listener);
    let hello = read_hello::<ClientEnvelope>(&mut stream, MAX_FRAME_BYTES)
        .unwrap()
        .unwrap();
    assert_eq!(hello.device_id, Some(expected));
    assert!(matches!(
        &hello.envelope.request,
        ClientRequest::Connect {
            expected_host: Some(pinned),
            resume,
        } if pinned == &stale_proof && resume.is_empty()
    ));

    // Even if an older daemon matched the caller-supplied proof, empty resume
    // prevents prepare_resume from running before the client refuses missing ID.
    write_frame(
        &mut stream,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(hello.envelope.request_id),
            proof: stale_proof.clone(),
            message: ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: stale_proof,
                    resumed: Vec::new(),
                },
            },
        },
    )
    .unwrap();

    let error = handle
        .wait_until_attached(Duration::from_secs(2))
        .unwrap_err();
    assert!(error.contains(&expected.to_string()), "{error}");
    assert_eq!(handle.proof(), None);
    assert!(read_frame::<ClientEnvelope>(&mut stream).unwrap().is_none());
}

#[test]
fn unbound_reconnect_defers_resume_after_another_process_binds_profile_on_disk() {
    let bridge = BoundBridge::new("rebind-reconn", None);
    let session = session();
    let terminal_id = session.id;
    let handle =
        HostedTerminalHandle::connect_at(bridge.socket.clone(), terminal_id, None, |_| {}).unwrap();

    let older_proof = proof("legacy-then-bound");
    let mut first = accept_connection(&bridge.listener);
    let hello = read_hello::<ClientEnvelope>(&mut first, MAX_FRAME_BYTES)
        .unwrap()
        .unwrap();
    assert!(matches!(
        &hello.envelope.request,
        ClientRequest::Connect {
            expected_host: None,
            resume,
        } if resume.len() == 1 && resume[0].terminal_id == terminal_id
    ));
    write_frame(
        &mut first,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(hello.envelope.request_id),
            proof: older_proof.clone(),
            message: ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: older_proof.clone(),
                    resumed: vec![attached_descriptor(session)],
                },
            },
        },
    )
    .unwrap();
    let _visibility: ClientEnvelope = read_frame(&mut first).unwrap().unwrap();
    handle.wait_until_attached(Duration::from_secs(2)).unwrap();

    // Another process binds the profile on disk before the next reconnect.
    let expected = device_id();
    fs::write(
        &bridge.config,
        serde_json::to_vec(&serde_json::json!({
            "devices": [{
                "name": "rebind-reconn",
                "host": "rebind-reconn",
                "executable": "cagents",
                "device_id": expected,
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    drop(first);
    let mut second = accept_connection(&bridge.listener);
    let hello = read_hello::<ClientEnvelope>(&mut second, MAX_FRAME_BYTES)
        .unwrap()
        .unwrap();
    assert_eq!(hello.device_id, Some(expected));
    assert!(matches!(
        &hello.envelope.request,
        ClientRequest::Connect {
            expected_host: Some(pinned),
            resume,
        } if pinned == &older_proof && resume.is_empty()
    ));
    write_frame(
        &mut second,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(hello.envelope.request_id),
            proof: older_proof.clone(),
            message: ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: older_proof,
                    resumed: Vec::new(),
                },
            },
        },
    )
    .unwrap();

    assert!(read_frame::<ClientEnvelope>(&mut second).unwrap().is_none());
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(failure) = handle.attachment_failure() {
            assert!(failure.contains(&expected.to_string()), "{failure}");
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "expected missing device ID refusal on reconnect"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn unreadable_profile_config_defers_resume_and_refuses_without_attaching() {
    let bridge = BoundBridge::new("missing-cfg", None);
    fs::remove_file(&bridge.config).unwrap();

    let session = session();
    let handle =
        HostedTerminalHandle::connect_at(bridge.socket.clone(), session.id, None, |_| {}).unwrap();

    let mut stream = accept_connection(&bridge.listener);
    let hello = read_hello::<ClientEnvelope>(&mut stream, MAX_FRAME_BYTES)
        .unwrap()
        .unwrap();
    assert_eq!(hello.device_id, None);
    assert!(matches!(
        &hello.envelope.request,
        ClientRequest::Connect {
            expected_host: None,
            resume,
        } if resume.is_empty()
    ));

    let older_proof = proof("missing-cfg-daemon");
    write_frame(
        &mut stream,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(hello.envelope.request_id),
            proof: older_proof.clone(),
            message: ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: older_proof,
                    resumed: Vec::new(),
                },
            },
        },
    )
    .unwrap();

    let error = handle
        .wait_until_attached(Duration::from_secs(2))
        .unwrap_err();
    assert!(error.contains("Could not verify"), "{error}");
    assert_eq!(handle.proof(), None);
    assert!(read_frame::<ClientEnvelope>(&mut stream).unwrap().is_none());
}

#[test]
fn bound_device_attach_or_spawn_fails_on_non_not_found_probe_error() {
    let expected = device_id();
    let bridge = BoundBridge::new("probe-unavail", Some(expected));
    let session = session();
    let terminal_id = session.id;
    let handle = HostedTerminalHandle::attach_or_spawn_at(
        bridge.socket.clone(),
        session,
        TerminalSpawnOptions::default(),
        None,
        |_| {},
    )
    .unwrap();

    let daemon_proof = proof("probe-unavail-daemon");
    let identity = Capabilities::only(Capability::DeviceIdentity);
    let mut stream = accept_connection(&bridge.listener);
    let hello = read_hello::<ClientEnvelope>(&mut stream, MAX_FRAME_BYTES)
        .unwrap()
        .unwrap();
    write_frame(
        &mut stream,
        &identity.with_device_id(
            ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(hello.envelope.request_id),
                proof: daemon_proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: daemon_proof.clone(),
                        resumed: Vec::new(),
                    },
                },
            },
            Some(expected),
        ),
    )
    .unwrap();

    let probe: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert!(matches!(
        probe.request,
        ClientRequest::Attach { terminal_id: id, .. } if id == terminal_id
    ));
    write_frame(
        &mut stream,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(probe.request_id),
            proof: daemon_proof,
            message: ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                "terminal account lifecycle blocked",
                false,
            )),
        },
    )
    .unwrap();

    let error = handle
        .wait_until_attached(Duration::from_secs(2))
        .unwrap_err();
    assert!(
        error.contains("terminal account lifecycle blocked"),
        "{error}"
    );
    assert!(read_frame::<ClientEnvelope>(&mut stream).unwrap().is_none());
}

#[test]
fn bound_device_retry_shared_spawns_retry_when_probe_returns_not_found() {
    use cagents::{
        model::{CardId, CardKind, ChannelId},
        workspace_model::views::{CapturedTerminalSource, Pane, Scope},
    };

    let expected = device_id();
    let bridge = BoundBridge::new("retry-shared", Some(expected));
    let original = session();
    let mut replacement = session();
    replacement.predecessor = Some(original.id);
    replacement.recovery_origin = Some(original.id);
    let terminal_id = replacement.id;
    let capture = CapturedTerminalSource {
        registry: uuid::Uuid::new_v4(),
        repository: PathBuf::from("/repo"),
        scope: Scope::Channel(ChannelId::new()),
        view_revision: 1,
        model_sequence: 1,
        before: Box::new(Pane {
            id: CardId::new(),
            title: "Original".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            kind: CardKind::Terminal(original),
            scope: None,
        }),
    };
    let handle = HostedTerminalHandle::retry_shared_at(
        bridge.socket.clone(),
        replacement.clone(),
        TerminalSpawnOptions::default(),
        None,
        capture,
        |_| {},
    )
    .unwrap();

    let daemon_proof = proof("retry-shared-daemon");
    let identity = Capabilities::only(Capability::DeviceIdentity);
    let mut stream = accept_connection(&bridge.listener);
    let hello = read_hello::<ClientEnvelope>(&mut stream, MAX_FRAME_BYTES)
        .unwrap()
        .unwrap();
    assert!(matches!(
        &hello.envelope.request,
        ClientRequest::Connect {
            expected_host: None,
            resume,
        } if resume.is_empty()
    ));
    write_frame(
        &mut stream,
        &identity.with_device_id(
            ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(hello.envelope.request_id),
                proof: daemon_proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: daemon_proof.clone(),
                        resumed: Vec::new(),
                    },
                },
            },
            Some(expected),
        ),
    )
    .unwrap();

    let probe: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert!(matches!(
        probe.request,
        ClientRequest::Attach { terminal_id: id, .. } if id == terminal_id
    ));
    write_frame(
        &mut stream,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(probe.request_id),
            proof: daemon_proof.clone(),
            message: ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::TerminalNotFound,
                "terminal not found",
                false,
            )),
        },
    )
    .unwrap();

    let spawn: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert!(matches!(
        &spawn.request,
        ClientRequest::SpawnTerminalRetry { session: requested, .. } if requested.id == terminal_id
    ));
    let _visibility: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
    write_frame(
        &mut stream,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(spawn.request_id),
            proof: daemon_proof.clone(),
            message: ServerMessage::Response {
                response: ServerResponse::Spawned {
                    terminal: attached_descriptor(replacement),
                },
            },
        },
    )
    .unwrap();

    handle.wait_until_attached(Duration::from_secs(2)).unwrap();
    assert_eq!(handle.proof(), Some(daemon_proof));
    drop(handle);
}
