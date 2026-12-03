use super::{fixture::host_proof, *};
use crate::{
    agent::Provider,
    device_service::{AccountSnapshot, Operation, Reply},
    model::LaunchRecipe,
};

fn saved_session(proof: &HostSessionProof) -> Session {
    Session {
        id: TerminalId::new(),
        proof: Some(proof.clone()),
        terminal: None,
        native_continuity: Default::default(),
        owned_codex_listener: None,
        launch: crate::chat::Launch {
            provider: Provider::Antigravity,
            recipe: LaunchRecipe {
                program: "agy".into(),
                working_directory: "/fixture".into(),
                arguments: vec!["--model".into(), "fixture-model".into()],
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: Some("saved-conversation".into()),
            draft_model: None,
        },
    }
}

fn start(session: Session, source: Option<HostSessionProof>) -> ClientRequest {
    ClientRequest::ChatStart {
        session,
        terminate_source: source.is_some(),
        source,
        execution_environment: Default::default(),
    }
}

fn accounts_reply(current: bool) -> Reply {
    let mut snapshot = serde_json::to_value(AccountSnapshot {
        registry: Default::default(),
        homes: None,
        system_homes: Default::default(),
        entries: Default::default(),
        cache_keys: Default::default(),
        catalogs: Default::default(),
        installed: BTreeMap::from([(Provider::Antigravity, true)]),
        antigravity_bypass_accounts: Default::default(),
        supports_antigravity_resume_policy: true,
    })
    .unwrap();
    if !current {
        snapshot
            .as_object_mut()
            .unwrap()
            .remove("supports_antigravity_resume_policy");
    }
    Reply::Accounts(snapshot)
}

#[test]
fn an_unnamed_saved_antigravity_launch_requires_policy_on_its_linked_connection() {
    for current in [false, true] {
        let proof = host_proof("linked-device");
        let request = start(saved_session(&proof), None);
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let server_proof = proof.clone();
        let expected_start = request.clone();
        let peer = thread::spawn(move || {
            server.set_read_timeout(Some(CHAT_IO_TIMEOUT)).unwrap();
            server.set_write_timeout(Some(CHAT_IO_TIMEOUT)).unwrap();
            let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
            let first: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            assert_eq!(first.version, PROTOCOL_VERSION);
            assert_eq!(first.proof.as_ref(), Some(&server_proof));
            assert_eq!(
                first.request,
                ClientRequest::DeviceOperation {
                    operation: Operation::AccountsRead,
                }
            );
            codec
                .write(
                    &mut server,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(first.request_id),
                        proof: server_proof,
                        message: ServerMessage::Response {
                            response: ServerResponse::DeviceOperation {
                                reply: accounts_reply(current),
                            },
                        },
                    },
                )
                .unwrap();
            let second: Option<ClientEnvelope> = codec.read(&mut server).unwrap();
            assert_eq!(
                second.map(|envelope| envelope.request),
                current.then_some(expected_start)
            );
        });

        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        let mut next = 1;
        let result =
            require_antigravity_resume_policy(&mut client, &mut codec, &mut next, &proof, &request);
        if current {
            result.unwrap();
            codec
                .write(
                    &mut client,
                    &ClientEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: next,
                        proof: Some(proof),
                        request,
                    },
                )
                .unwrap();
        } else {
            let failure = result.unwrap_err();
            assert!(failure.message.contains("Update cagents on the device"));
        }
        drop(client);
        peer.join().unwrap();
    }
}

#[test]
fn an_attachment_terminal_handoff_and_explicit_launch_need_no_resume_probe() {
    let proof = host_proof("linked-device");
    let unnamed = saved_session(&proof);
    let mut explicitly_named = unnamed.clone();
    explicitly_named
        .launch
        .recipe
        .arguments
        .extend(["--mode".into(), "plan".into()]);
    let mut draft = unnamed.clone();
    draft.launch.session_id = None;

    let (mut client, peer) = UnixStream::pair().unwrap();
    drop(peer);
    let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
    let mut next = 1;
    for request in [
        ClientRequest::ChatAttach {
            session: unnamed.clone(),
        },
        start(unnamed, Some(proof.clone())),
        start(explicitly_named, None),
        start(draft, None),
    ] {
        require_antigravity_resume_policy(&mut client, &mut codec, &mut next, &proof, &request)
            .unwrap();
    }
    assert_eq!(next, 1);
}
