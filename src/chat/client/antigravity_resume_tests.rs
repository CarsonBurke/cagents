use super::{fixture::host_proof, *};
use crate::{
    agent::{
        Provider,
        antigravity::{BYPASS_SWITCH, TERMINAL_REVIEW_SETTINGS, TERMINAL_STRICT_SETTINGS},
    },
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

fn accounts_reply(capability: Option<bool>) -> ServerMessage {
    let mut snapshot = serde_json::to_value(AccountSnapshot {
        registry: Default::default(),
        homes: None,
        system_homes: Default::default(),
        entries: Default::default(),
        cache_keys: Default::default(),
        catalogs: Default::default(),
        account_catalogs: Default::default(),
        installed: BTreeMap::from([(Provider::Antigravity, true)]),
        antigravity_bypass_accounts: Default::default(),
        supports_antigravity_resume_policy: capability.unwrap_or(false),
        new_agents: None,
        signed_out: Default::default(),
        turned_off: Default::default(),
        proven: Default::default(),
    })
    .unwrap();
    if capability.is_none() {
        snapshot
            .as_object_mut()
            .unwrap()
            .remove("supports_antigravity_resume_policy");
    }
    ServerMessage::Response {
        response: ServerResponse::DeviceOperation {
            reply: Reply::Accounts(snapshot),
        },
    }
}

#[test]
fn old_linked_daemons_cannot_reopen_a_chat_with_ambient_approval() {
    let proof = host_proof("linked-device");
    let unnamed = saved_session(&proof);
    verify_start_probe(start(unnamed.clone(), None), &proof);
    for mode in ["default", "auto", "accept-edits", "plan"] {
        let mut named = unnamed.clone();
        named
            .launch
            .recipe
            .arguments
            .extend(["--mode".into(), mode.into()]);
        verify_start_probe(start(named, None), &proof);
    }
    let mut saved_bypass = unnamed.clone();
    saved_bypass.proof = None;
    saved_bypass
        .launch
        .recipe
        .arguments
        .push(BYPASS_SWITCH.into());
    verify_start_probe(start(saved_bypass, None), &proof);
    verify_start_probe(
        ClientRequest::ChatStartInPane {
            pane: ipc::PaneChatStart {
                registry: crate::workspace_model::NO_REGISTRY,
                card: crate::model::CardId::new(),
                source: unnamed.clone(),
                allow_local: true,
            },
            session: unnamed.clone(),
            execution_environment: Default::default(),
        },
        &proof,
    );

    // The old daemon resolves the exact terminal's own argv before launching.
    // Its recipe can omit the claimed bypass even with a valid source proof.
    let mut terminal = unnamed;
    terminal.launch.session_id = None;
    let mut protected_terminal = terminal.clone();
    protected_terminal
        .launch
        .recipe
        .arguments
        .extend(["--settings".into(), TERMINAL_REVIEW_SETTINGS.into()]);
    terminal.launch.recipe.arguments.push(BYPASS_SWITCH.into());
    verify_start_probe(start(terminal, Some(proof.clone())), &proof);
    verify_start_probe(start(protected_terminal, Some(proof.clone())), &proof);
}

fn verify_start_probe(request: ClientRequest, proof: &HostSessionProof) {
    for capability in [None, Some(true)] {
        verify_start_reply(
            &request,
            proof,
            proof.clone(),
            accounts_reply(capability),
            capability
                .is_none()
                .then_some("Update cagents on the device"),
        );
    }
}

fn verify_start_reply(
    request: &ClientRequest,
    proof: &HostSessionProof,
    reply_proof: HostSessionProof,
    reply: ServerMessage,
    refusal: Option<&str>,
) {
    let (mut client, mut server) = UnixStream::pair().unwrap();
    let server_proof = proof.clone();
    let expected_start = refusal.is_none().then(|| request.clone());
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
                    proof: reply_proof,
                    message: reply,
                },
            )
            .unwrap();
        let second: Option<ClientEnvelope> = codec.read(&mut server).unwrap();
        assert_eq!(second.map(|envelope| envelope.request), expected_start);
    });

    let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
    let mut next = 1;
    let result =
        require_antigravity_resume_policy(&mut client, &mut codec, &mut next, proof, request);
    if let Some(refusal) = refusal {
        let failure = result.unwrap_err();
        assert!(failure.message.contains(refusal), "{}", failure.message);
    } else {
        result.unwrap();
        codec
            .write(
                &mut client,
                &ClientEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: next,
                    proof: Some(proof.clone()),
                    request: request.clone(),
                },
            )
            .unwrap();
    }
    drop(client);
    peer.join().unwrap();
}

#[test]
fn disabled_foreign_and_failed_account_replies_cannot_authorize_a_start() {
    let proof = host_proof("linked-device");
    let request = start(saved_session(&proof), None);
    for (reply_proof, reply, refusal) in [
        (
            proof.clone(),
            accounts_reply(Some(false)),
            "Update cagents on the device",
        ),
        (
            host_proof("different-device"),
            accounts_reply(Some(true)),
            "Daemon proof changed",
        ),
        (
            proof.clone(),
            ServerMessage::Error(ipc::ProtocolError::new(
                ipc::ProtocolErrorCode::InvalidRequest,
                "Cannot read the account registry",
                false,
            )),
            "Cannot read the account registry",
        ),
    ] {
        verify_start_reply(&request, &proof, reply_proof, reply, Some(refusal));
    }
}

#[test]
fn attachments_and_already_protected_launches_need_no_resume_probe() {
    let proof = host_proof("linked-device");
    let unnamed = saved_session(&proof);
    let mut bypass = unnamed.clone();
    bypass.launch.session_id = None;
    bypass.launch.recipe.arguments.push(BYPASS_SWITCH.into());
    let protected = |settings: &str| {
        let mut session = unnamed.clone();
        session.launch.recipe.arguments.extend([
            "--mode".into(),
            "default".into(),
            "--settings".into(),
            settings.into(),
        ]);
        session
    };
    let mut draft = unnamed.clone();
    draft.launch.session_id = None;
    let mut other_provider = unnamed.clone();
    other_provider.launch.provider = Provider::Muse;

    let (mut client, peer) = UnixStream::pair().unwrap();
    drop(peer);
    let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
    let mut next = 1;
    for request in [
        ClientRequest::ChatAttach {
            session: unnamed.clone(),
        },
        start(bypass, None),
        start(protected(TERMINAL_REVIEW_SETTINGS), None),
        start(protected(TERMINAL_STRICT_SETTINGS), None),
        start(draft, None),
        start(other_provider, None),
    ] {
        require_antigravity_resume_policy(&mut client, &mut codec, &mut next, &proof, &request)
            .unwrap();
    }
    assert_eq!(next, 1);
}
