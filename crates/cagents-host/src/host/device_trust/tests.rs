use super::*;
use crate::model::TerminalId;

fn key(byte: u8) -> LinkKey {
    LinkKey::from_bytes([byte; SECRET_BYTES])
}

/// A session that asks before edits, as a Claude session in its default mode.
fn claim(lineage: Lineage) -> Claim {
    Claim {
        lineage,
        ceiling: crate::agent_execution::permission::StatedCeiling {
            provider: Some(crate::agent::Provider::Claude),
            mode: Some("default".into()),
        },
    }
}

/// A Claude session's claim in `mode`.
fn claim_in(lineage: Lineage, mode: &str) -> Claim {
    let mut claim = claim(lineage);
    claim.ceiling.mode = Some(mode.into());
    claim
}

/// Proves `client` for `session` of `peer`, whose key is `key`.
fn prove(
    path: &Path,
    host: &SharedHost,
    client: ClientId,
    peer: uuid::Uuid,
    key: &LinkKey,
    claim: &Claim,
) -> Result<Authority, ProtocolError> {
    let nonce = challenge(host, client).unwrap();
    let proof = crate::device_trust::proof(key, &nonce, peer, claim);
    authenticate_at(path, host, client, peer, claim, &proof)
}

/// Waits, briefly, for the daemon to close `delivery`'s connection.
fn closes(delivery: &crate::host::delivery::DeliveryQueue) -> bool {
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    while !delivery.is_closed() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    true
}

fn refused(host: &SharedHost, client: ClientId, request: crate::terminal::ipc::ClientRequest) {
    let Err(error) = super::super::agent_execution::terminals::admit(host, client, &request) else {
        panic!("an ended device connection must be refused {request:?}");
    };
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
}

/// Reviewing a candidate and settling it, asked with `authority`.
fn reviews(authority: &Authority) -> Vec<crate::terminal::ipc::ClientRequest> {
    use crate::candidates::{Feedback, FeedbackDestination, Request as Candidates};
    let id = uuid::Uuid::new_v4();
    [
        Candidates::Feedback {
            id,
            feedback_id: uuid::Uuid::new_v4(),
            feedback: Feedback::Comment("Please revise".into()),
            destination: FeedbackDestination::Author,
        },
        Candidates::EnsureChannel { id },
        Candidates::Discard { id },
        Candidates::MarkViewed { id, through_ms: 1 },
    ]
    .into_iter()
    .map(|request| crate::terminal::ipc::ClientRequest::Candidates {
        authority: authority.clone(),
        request,
    })
    .collect()
}

fn store() -> (tempfile::TempDir, PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("data").join("device-trust.json");
    (directory, path)
}

fn register(path: &Path, peer: uuid::Uuid, key: LinkKey) {
    assert_eq!(
        process_at(
            path,
            Request::RegisterPeer {
                peer,
                label: "laptop".into(),
                key,
            },
        )
        .unwrap(),
        Reply::Registered
    );
}

fn save_link(path: &Path, device: &str, peer: uuid::Uuid, key: LinkKey, allowed: bool) -> Reply {
    process_at(
        path,
        Request::SaveLink {
            device: device.into(),
            peer,
            key,
            agents_allowed: allowed,
        },
    )
    .unwrap()
}

#[test]
fn links_persist_privately_without_listing_their_keys() {
    use std::os::unix::fs::PermissionsExt;
    let (_directory, path) = store();
    let peer = uuid::Uuid::new_v4();
    assert_eq!(
        save_link(&path, "fw16", peer, key(4), false),
        Reply::Saved { replaced: None }
    );
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let Reply::Links(links) = process_at(&path, Request::Links).unwrap() else {
        panic!("expected links");
    };
    assert_eq!(links.len(), 1);
    assert_eq!((links[0].device.as_str(), links[0].peer), ("fw16", peer));
    assert!(!links[0].agents_allowed);

    process_at(
        &path,
        Request::SetAgentsAllowed {
            device: "fw16".into(),
            allowed: true,
        },
    )
    .unwrap();
    let Reply::Links(links) = process_at(&path, Request::Links).unwrap() else {
        panic!("expected links");
    };
    assert!(links[0].agents_allowed);
}

#[test]
fn relinking_replaces_the_key_and_keeps_the_peer() {
    let (_directory, path) = store();
    let peer = uuid::Uuid::new_v4();
    save_link(&path, "fw16", peer, key(1), true);
    assert_eq!(
        save_link(&path, "fw16", peer, key(2), true),
        Reply::Saved {
            replaced: Some(peer)
        }
    );
    assert_eq!(
        Store::load(&path).unwrap().link("fw16").unwrap().key.0,
        key(2)
    );

    register(&path, peer, key(1));
    register(&path, peer, key(2));
    let device = Store::load(&path).unwrap();
    assert_eq!(device.peers.len(), 1);
    assert_eq!(device.peer(peer).unwrap().key.0, key(2));
    assert_eq!(
        process_at(&path, Request::ForgetPeer { peer }).unwrap(),
        Reply::Forgotten { existed: true }
    );
}

#[test]
fn granting_an_unlinked_device_is_refused_with_how_to_link_it() {
    let (_directory, path) = store();
    let error = process_at(
        &path,
        Request::SetAgentsAllowed {
            device: "fw16".into(),
            allowed: true,
        },
    )
    .unwrap_err();
    assert!(
        error.message.contains("cagents device link fw16"),
        "{error:?}"
    );
    assert!(!path.exists());
}

#[test]
fn a_link_needs_a_valid_device_name() {
    let (_directory, path) = store();
    let error = process_at(
        &path,
        Request::SaveLink {
            device: "../fw16".into(),
            peer: uuid::Uuid::new_v4(),
            key: key(1),
            agents_allowed: true,
        },
    )
    .unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::InvalidRequest);
}

#[test]
fn a_peer_label_drops_control_characters() {
    let mut store = Store::default();
    store
        .apply(Request::RegisterPeer {
            peer: uuid::Uuid::new_v4(),
            label: format!("lap\u{1b}[31mtop{}", "x".repeat(200)),
            key: key(1),
        })
        .unwrap();
    assert!(store.peers[0].label.starts_with("lap[31mtop"));
    assert_eq!(store.peers[0].label.chars().count(), MAX_LABEL_CHARS);
}

#[test]
fn a_store_key_round_trips_as_hex_and_rejects_other_text() {
    let (_directory, path) = store();
    let peer = uuid::Uuid::new_v4();
    save_link(&path, "fw16", peer, key(0xab), true);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains(&"ab".repeat(SECRET_BYTES)));
    let loaded = Store::load(&path).unwrap();
    assert_eq!(loaded.link("fw16").unwrap().key.0, key(0xab));

    std::fs::write(&path, text.replace(&"ab".repeat(SECRET_BYTES), "zz")).unwrap();
    assert!(Store::load(&path).is_err());
}

/// Whom a person let answer the prompts here is gone, never someone else, once
/// a cagents that doesn't know of it wrote the store or the computer was linked
/// again.
#[test]
fn whom_a_person_let_answer_prompts_is_forgotten_rather_than_guessed() {
    let (_directory, path) = store();
    let peer = uuid::Uuid::new_v4();
    register(&path, peer, key(5));
    let before = std::fs::read_to_string(&path).unwrap();
    // A store nobody was allowed in is written as it always was.
    assert!(!before.contains("prompt_deciders"));

    let decider = Decider {
        automation: uuid::Uuid::from_u128(3),
        name: "Permission reviewer".into(),
        choice: uuid::Uuid::from_u128(4),
    };
    let allow = || {
        let mut store = Store::load(&path).unwrap();
        store.peers[0].prompt_deciders = vec![decider.clone()];
        store.save(&path).unwrap();
    };
    let deciders = || Store::load(&path).unwrap().peers[0].prompt_deciders.clone();
    allow();
    assert_eq!(deciders(), [decider.clone()]);
    // A cagents from before this reads the store and writes what it knows.
    #[derive(serde::Serialize, serde::Deserialize)]
    struct Older {
        peer: uuid::Uuid,
        label: String,
        key: String,
        linked_at: u64,
    }
    let mut written: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let older: Older = serde_json::from_value(written["peers"][0].clone()).unwrap();
    written["peers"][0] = serde_json::to_value(older).unwrap();
    std::fs::write(&path, written.to_string()).unwrap();
    assert!(deciders().is_empty());

    allow();
    register(&path, peer, key(6));
    assert!(deciders().is_empty());
}

/// The latest choices that ended are known after a restart, however many there
/// were.
#[test]
fn the_latest_ended_choices_of_a_computer_are_kept() {
    let (_directory, path) = store();
    let peer = uuid::Uuid::new_v4();
    register(&path, peer, key(5));
    let choice = |choice: usize| Decider {
        automation: uuid::Uuid::from_u128(3),
        name: "Permission reviewer".into(),
        choice: uuid::Uuid::from_u128(choice as u128),
    };
    // Each ends the one before it.
    for next in 0..=MAX_ENDED + 1 {
        let mut store = Store::load(&path).unwrap();
        store.peers[0].let_answer(vec![choice(next)]);
        store.save(&path).unwrap();
    }
    let ended = |of| {
        !Store::load(&path).unwrap().peers[0]
            .ended(&[choice(of)])
            .is_empty()
    };
    assert!(!ended(0), "the oldest is forgotten");
    assert!((1..=MAX_ENDED).all(ended));
    assert!(!ended(MAX_ENDED + 1), "it still answers");

    // They outlast another link too, which ends the last.
    register(&path, peer, key(6));
    assert!((2..=MAX_ENDED + 1).all(ended));
}

/// A computer that let a bot go, and whose person chose it again before someone
/// stopped that computer here, only says so afterwards. The stop holds.
#[test]
fn a_stop_also_ends_what_a_computer_let_go_before() {
    let (_directory, path) = store();
    let peer = uuid::Uuid::new_v4();
    register(&path, peer, key(5));
    let decider = |automation, choice| Decider {
        automation: uuid::Uuid::from_u128(automation),
        name: "Permission reviewer".into(),
        choice: uuid::Uuid::from_u128(choice),
    };
    let (one, other) = (decider(1, 10), decider(2, 20));
    let change = |act: &dyn Fn(&mut StoredPeer)| {
        let mut store = Store::load(&path).unwrap();
        act(&mut store.peers[0]);
        store.save(&path).unwrap();
    };
    let ended = |decider: &Decider| {
        let store = Store::load(&path).unwrap();
        !store.peers[0]
            .ended(std::slice::from_ref(decider))
            .is_empty()
    };
    change(&|peer| peer.let_answer(vec![one.clone(), other.clone()]));
    change(&|peer| peer.let_answer(vec![other.clone()]));
    assert!(!ended(&one), "it may take it up again");
    change(&|peer| peer.let_answer(Vec::new()));
    let kept = std::fs::read_to_string(&path).unwrap();
    assert!(kept.contains(&one.choice.to_string()));
    assert!(!kept.contains(&one.name), "nor what it is called: {kept}");
    change(&|peer| peer.let_answer(vec![one.clone(), other.clone()]));
    change(&|peer| peer.let_answer(vec![other.clone()]));
    change(&StoredPeer::stop_answering);
    assert!(ended(&one) && ended(&other));

    // So does another choice for the same bot, which leaves the rest.
    let (third, fourth) = (decider(1, 11), decider(1, 12));
    change(&|peer| peer.let_answer(vec![third.clone()]));
    change(&|peer| peer.let_answer(Vec::new()));
    change(&|peer| peer.let_answer(vec![fourth.clone()]));
    assert!(ended(&third) && !ended(&fourth));

    // However many it let go, a stop ends each that is kept.
    let many: Vec<_> = (100..200).map(|id| decider(id, id)).collect();
    for next in &many {
        change(&|peer| peer.let_answer(vec![next.clone()]));
    }
    change(&StoredPeer::stop_answering);
    assert!(many[100 - MAX_LET_GO..].iter().all(ended));
}

/// A store too large to be read again would take every link with it.
#[test]
fn a_store_that_could_not_be_read_again_is_not_written() {
    let (_directory, path) = store();
    let peer = uuid::Uuid::new_v4();
    register(&path, peer, key(5));
    let mut large = Store::load(&path).unwrap();
    large.peers[0].label = "x".repeat(256 * 1024);
    assert!(large.save(&path).is_err());
    assert_eq!(Store::load(&path).unwrap().peers[0].label, "laptop");
}

#[test]
fn a_proof_answers_one_challenge_and_its_capability_ends_with_the_connection() {
    let (_directory, path) = store();
    let host = super::super::service::test_host();
    let (peer, session) = (uuid::Uuid::new_v4(), Lineage(TerminalId::new()));
    register(&path, peer, key(5));
    let client: ClientId = 7;

    let nonce = challenge(&host, client).unwrap();
    let proof = crate::device_trust::proof(&key(5), &nonce, peer, &claim(session));
    let authority = authenticate_at(&path, &host, client, peer, &claim(session), &proof).unwrap();
    assert!(is_peer_capability(&authority));
    let expected = crate::device_trust::peer_lineage(peer, session);
    assert_eq!(
        peer_origin(&host, &authority).unwrap().unwrap(),
        Origin::Child { parent: expected }
    );

    assert_eq!(host.client_standing().acting_for(client), Some(expected));
    assert_eq!(
        peer_ceiling(&host, &authority).unwrap().unwrap(),
        Ceiling::from_stated(&claim(session).ceiling).unwrap()
    );
    assert_eq!(
        host.client_standing().authority(client),
        Some(authority.clone())
    );

    // The nonce was spent: the same proof cannot be presented again.
    let replay = authenticate_at(&path, &host, client, peer, &claim(session), &proof).unwrap_err();
    assert_eq!(replay.code, ProtocolErrorCode::PermissionDenied);

    // It has no session here, so it moves none of the device's panes.
    let Err(error) = super::super::agent_execution::terminals::mover(&host, client) else {
        panic!("a peer connection must not move panes");
    };
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);

    // Nor can another connection present it in a request without
    // authenticating, as if any connection could hold it.
    let foreign = [
        crate::terminal::ipc::ClientRequest::Agent {
            authority: authority.clone(),
            operation: crate::agent_execution::Operation::List,
        },
        crate::terminal::ipc::ClientRequest::Automation {
            authority: authority.clone(),
            operation: crate::automations::Request::List {
                after: None,
                limit: 1,
            },
        },
    ];
    for request in &foreign {
        let Err(error) =
            super::super::agent_execution::terminals::admit(&host, client + 1, request)
        else {
            panic!("an unbound connection must not act with another's capability");
        };
        assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
    }
    // The connection it was issued to still may.
    let own = crate::terminal::ipc::ClientRequest::Agent {
        authority: authority.clone(),
        operation: crate::agent_execution::Operation::List,
    };
    super::super::agent_execution::terminals::admit(&host, client, &own).unwrap();

    // Another connection cannot act with it.
    let elsewhere =
        super::super::agent_execution::terminals::authenticate(&host, client + 1, &authority)
            .unwrap_err();
    assert_eq!(elsewhere.code, ProtocolErrorCode::PermissionDenied);
    assert!(!host.client_standing().is_agent(client + 1));
    super::super::agent_execution::terminals::authenticate(&host, client, &authority).unwrap();

    // Proving the connection again replaces its capability.
    let nonce = challenge(&host, client).unwrap();
    let proof = crate::device_trust::proof(&key(5), &nonce, peer, &claim(session));
    let again = authenticate_at(&path, &host, client, peer, &claim(session), &proof).unwrap();
    assert!(peer_origin(&host, &authority).unwrap().is_err());
    assert!(peer_origin(&host, &again).unwrap().is_ok());
    assert_eq!(host.peers().lock().connections.len(), 1);

    host.peers().disconnect(client);
    assert!(peer_origin(&host, &again).unwrap().is_err());
    assert!(peer_ceiling(&host, &again).unwrap().is_err());
}

#[test]
fn a_proof_whose_ceiling_was_raised_or_cannot_be_read_is_refused() {
    let (_directory, path) = store();
    let host = super::super::service::test_host();
    let (peer, session) = (uuid::Uuid::new_v4(), Lineage(TerminalId::new()));
    register(&path, peer, key(5));

    // Signed as asking, presented as bypassing permissions.
    let nonce = challenge(&host, 1).unwrap();
    let proof = crate::device_trust::proof(&key(5), &nonce, peer, &claim(session));
    let mut raised = claim(session);
    raised.ceiling.mode = Some("bypassPermissions".into());
    let error = authenticate_at(&path, &host, 1, peer, &raised, &proof).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);

    // Signed, but naming a mode this daemon cannot rank.
    let mut unreadable = claim(session);
    unreadable.ceiling.mode = Some("yolo".into());
    let nonce = challenge(&host, 1).unwrap();
    let proof = crate::device_trust::proof(&key(5), &nonce, peer, &unreadable);
    let error = authenticate_at(&path, &host, 1, peer, &unreadable, &proof).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
    assert!(host.peers().lock().connections.is_empty());
}

#[test]
fn a_proof_for_another_key_lineage_or_connection_is_refused() {
    let (_directory, path) = store();
    let host = super::super::service::test_host();
    let (peer, session) = (uuid::Uuid::new_v4(), Lineage(TerminalId::new()));
    register(&path, peer, key(5));

    let nonce = challenge(&host, 1).unwrap();
    let wrong_key = crate::device_trust::proof(&key(6), &nonce, peer, &claim(session));
    assert!(authenticate_at(&path, &host, 1, peer, &claim(session), &wrong_key).is_err());

    let nonce = challenge(&host, 1).unwrap();
    let proof = crate::device_trust::proof(&key(5), &nonce, peer, &claim(session));
    let other = Lineage(TerminalId::new());
    assert!(authenticate_at(&path, &host, 1, peer, &claim(other), &proof).is_err());

    // Another connection's challenge does not stand in for this one's.
    let nonce = challenge(&host, 1).unwrap();
    let proof = crate::device_trust::proof(&key(5), &nonce, peer, &claim(session));
    assert!(authenticate_at(&path, &host, 2, peer, &claim(session), &proof).is_err());

    let unknown = uuid::Uuid::new_v4();
    let nonce = challenge(&host, 3).unwrap();
    let proof = crate::device_trust::proof(&key(5), &nonce, unknown, &claim(session));
    let error = authenticate_at(&path, &host, 3, unknown, &claim(session), &proof).unwrap_err();
    assert!(error.message.contains("not linked"), "{error:?}");
}

#[test]
fn only_a_session_of_this_computer_has_a_challenge_signed() {
    let (_directory, path) = store();
    let host = super::super::service::test_host();
    save_link(&path, "fw16", uuid::Uuid::new_v4(), key(1), true);
    let nonce = [9; SECRET_BYTES];

    let person = sign_at(&path, &host, &Authority::default(), "fw16", &nonce).unwrap_err();
    assert_eq!(person.code, ProtocolErrorCode::PermissionDenied);

    let peer = Authority::session(format!(
        "{CAPABILITY_PREFIX}{}",
        uuid::Uuid::new_v4().simple()
    ));
    let forwarded = sign_at(&path, &host, &peer, "fw16", &nonce).unwrap_err();
    assert!(
        forwarded.message.contains("another computer"),
        "{forwarded:?}"
    );

    let unknown = Authority::session(uuid::Uuid::new_v4().to_string());
    let error = sign_at(&path, &host, &unknown, "fw16", &nonce).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
}

#[test]
fn a_connection_acting_for_another_session_cannot_prove_a_peer() {
    let (_directory, path) = store();
    let host = super::super::service::test_host();
    let (peer, session) = (uuid::Uuid::new_v4(), Lineage(TerminalId::new()));
    register(&path, peer, key(5));
    let local = Lineage(TerminalId::new());
    host.client_standing().lock().agent_clients.insert(4, local);

    let nonce = challenge(&host, 4).unwrap();
    let proof = crate::device_trust::proof(&key(5), &nonce, peer, &claim(session));
    let error = authenticate_at(&path, &host, 4, peer, &claim(session), &proof).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
    assert_eq!(host.client_standing().acting_for(4), Some(local));
    assert!(host.peers().lock().connections.is_empty());
}

#[test]
fn an_open_connection_proves_itself_again_or_loses_its_capability_and_closes() {
    use crate::terminal::ipc::ClientRequest;
    let (_directory, path) = store();
    let host = super::super::service::test_host();
    let (peer, session) = (uuid::Uuid::new_v4(), Lineage(TerminalId::new()));
    register(&path, peer, key(5));
    let client: ClientId = 7;
    let delivery = host.lock().unwrap().register_client(client);

    let first = prove(
        &path,
        &host,
        client,
        peer,
        &key(5),
        &claim_in(session, "acceptEdits"),
    )
    .unwrap();
    // A person lowered the session's mode on the linked computer, which then
    // vouches for the lower ceiling: proving the open connection again holds
    // it to that ceiling, and the capability it held before is dead.
    let lowered = prove(&path, &host, client, peer, &key(5), &claim(session)).unwrap();
    assert_eq!(
        peer_ceiling(&host, &lowered).unwrap().unwrap(),
        Ceiling::from_stated(&claim(session).ceiling).unwrap()
    );
    assert!(peer_ceiling(&host, &first).unwrap().is_err());
    assert!(peer_origin(&host, &first).unwrap().is_err());
    super::super::agent_execution::terminals::admit(
        &host,
        client,
        &ClientRequest::Agent {
            authority: lowered.clone(),
            operation: crate::agent_execution::Operation::List,
        },
    )
    .unwrap();
    assert!(!delivery.is_closed());

    // Unproved for its lifetime, as when the linked computer stops vouching
    // for the session, the capability lapses: the connection may do nothing,
    // not even prove itself again, and the daemon closes it.
    host.lock().unwrap().peers.lapse_now(client);
    let error = peer_origin(&host, &lowered).unwrap().unwrap_err();
    assert!(error.contains("capability has ended"), "{error}");
    assert!(peer_ceiling(&host, &lowered).unwrap().is_err());
    for request in [
        ClientRequest::Agent {
            authority: lowered.clone(),
            operation: crate::agent_execution::Operation::List,
        },
        ClientRequest::List,
        ClientRequest::ReadWorkspaceModel,
        ClientRequest::PeerChallenge,
    ] {
        refused(&host, client, request);
    }
    // Nor what a local agent with Full approvals may do as the person does.
    let error =
        super::super::agent_execution::terminals::admit_person_or_full(&host, client).unwrap_err();
    assert!(error.message.contains("capability has ended"), "{error:?}");
    assert!(
        super::super::agent_execution::terminals::authenticate(&host, client, &lowered).is_err()
    );
    // Still bound to the session until it closes, never a person's connection.
    assert!(host.client_standing().is_agent(client));
    assert!(closes(&delivery), "the lapsed connection must be closed");

    // With nothing live, the watcher stops; the next proof starts another.
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    while host.peers().lock().reaper.is_some() {
        assert!(Instant::now() < deadline, "the watcher must stop when idle");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    host.peers().disconnect(client);
    let other = host.lock().unwrap().register_client(8);
    prove(&path, &host, 8, peer, &key(5), &claim(session)).unwrap();
    assert!(host.peers().lock().reaper.is_some());
    host.peers().lapse_now(8);
    assert!(closes(&other));

    // Nor does a proof already on its way when the capability lapsed revive it.
    let late = host.lock().unwrap().register_client(9);
    prove(&path, &host, 9, peer, &key(5), &claim(session)).unwrap();
    let nonce = challenge(&host, 9).unwrap();
    let proof = crate::device_trust::proof(&key(5), &nonce, peer, &claim(session));
    host.peers().lapse_now(9);
    let error = authenticate_at(&path, &host, 9, peer, &claim(session), &proof).unwrap_err();
    assert!(error.message.contains("capability has ended"), "{error:?}");
    assert!(host.peers().ended(9));
    assert!(closes(&late));
}

#[test]
fn a_capability_lasts_its_lifetime_from_the_latest_proof() {
    let (_directory, path) = store();
    let host = super::super::service::test_host();
    let (peer, session) = (uuid::Uuid::new_v4(), Lineage(TerminalId::new()));
    register(&path, peer, key(5));
    let before = Instant::now();
    prove(&path, &host, 1, peer, &key(5), &claim(session)).unwrap();
    let expires = host.peers().lock().connections[&1].expires;
    assert!(expires >= before + CAPABILITY_LIFETIME);
    assert!(expires <= Instant::now() + CAPABILITY_LIFETIME);
    assert!(crate::device_trust::CAPABILITY_RENEWAL < CAPABILITY_LIFETIME);
}

#[test]
fn forgetting_or_rekeying_a_peer_ends_its_open_connections_at_once() {
    let (_directory, path) = store();
    let host = super::super::service::test_host();
    let (unlinked, rekeyed) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let session = Lineage(TerminalId::new());
    register(&path, unlinked, key(5));
    register(&path, rekeyed, key(6));
    let deliveries: Vec<_> = (1..=3)
        .map(|client| host.lock().unwrap().register_client(client))
        .collect();
    let a = prove(&path, &host, 1, unlinked, &key(5), &claim(session)).unwrap();
    let b = prove(&path, &host, 2, unlinked, &key(5), &claim(session)).unwrap();
    let c = prove(&path, &host, 3, rekeyed, &key(6), &claim(session)).unwrap();

    // Unlinking from the linked computer forgets it here: both of its open
    // connections end and close, and the other peer's does not.
    assert_eq!(
        process_with(&host, &path, Request::ForgetPeer { peer: unlinked }).unwrap(),
        Reply::Forgotten { existed: true }
    );
    for (client, authority, delivery) in [(1, &a, &deliveries[0]), (2, &b, &deliveries[1])] {
        assert!(peer_origin(&host, authority).unwrap().is_err());
        assert!(delivery.is_closed(), "closed at once, not when it lapses");
        refused(&host, client, crate::terminal::ipc::ClientRequest::List);
        for request in reviews(authority) {
            refused(&host, client, request);
        }
    }
    assert!(peer_origin(&host, &c).unwrap().is_ok());
    assert!(!deliveries[2].is_closed());
    // Nor can it prove a new connection.
    assert!(prove(&path, &host, 4, unlinked, &key(5), &claim(session)).is_err());

    // Linking again replaces the key: connections proved with the old one end.
    assert_eq!(
        process_with(
            &host,
            &path,
            Request::RegisterPeer {
                peer: rekeyed,
                label: "laptop".into(),
                key: key(7),
            },
        )
        .unwrap(),
        Reply::Registered
    );
    assert!(peer_origin(&host, &c).unwrap().is_err());
    assert!(deliveries[2].is_closed());
    assert!(prove(&path, &host, 5, rekeyed, &key(6), &claim(session)).is_err());
    prove(&path, &host, 5, rekeyed, &key(7), &claim(session)).unwrap();

    // A person's other requests end nothing.
    let d = prove(&path, &host, 6, rekeyed, &key(7), &claim(session)).unwrap();
    process_with(&host, &path, Request::Links).unwrap();
    assert!(peer_origin(&host, &d).unwrap().is_ok());
}

fn remove_worktree() -> crate::terminal::ipc::ClientRequest {
    crate::terminal::ipc::ClientRequest::Work(crate::work::Request::Remove(Box::new(
        crate::work::Removal {
            scope: crate::work::Scope::All,
            item: "fix/login".into(),
            token: "token".into(),
            keep: crate::work::Keep::Snapshot,
            delete_branch: false,
        },
    )))
}

/// A linked computer's session runs on that computer, not as this one's
/// user, so Full approvals there reach no further here: it is refused what
/// a local agent with Full approvals may do, and told who can.
#[test]
fn a_linked_session_with_full_approvals_still_changes_only_its_own() {
    use crate::terminal::ipc::ClientRequest;
    let (_directory, path) = store();
    let host = super::super::service::test_host();
    let (peer, session) = (uuid::Uuid::new_v4(), Lineage(TerminalId::new()));
    register(&path, peer, key(5));
    let client: ClientId = 7;
    let authority = prove(
        &path,
        &host,
        client,
        peer,
        &key(5),
        &claim_in(session, "bypassPermissions"),
    )
    .unwrap();
    assert!(
        peer_ceiling(&host, &authority)
            .unwrap()
            .unwrap()
            .may_approve()
    );
    for request in [
        ClientRequest::EditWorkspaceModel {
            edit: crate::workspace_model::ModelEdit::RetitleChannel {
                id: crate::model::ChannelId::new(),
                title: "Elsewhere".into(),
            },
        },
        ClientRequest::ChatList,
        remove_worktree(),
        ClientRequest::Shutdown,
        ClientRequest::DeviceTrust {
            request: Request::Links,
        },
        ClientRequest::Agent {
            authority: Authority::default(),
            operation: crate::agent_execution::Operation::List,
        },
    ]
    .into_iter()
    .chain(reviews(&Authority::default()))
    {
        let error =
            super::super::agent_execution::terminals::admit(&host, client, &request).unwrap_err();
        assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
        assert_eq!(
            error.message,
            "An agent session's connection may only read terminals and change its own. Ask the person to do this in cagents.",
            "{request:?}"
        );
    }
    // Full approvals there make it no agent with Full approvals here, so what
    // it asks with its own capability is refused where candidates are kept.
    let candidates = path.with_file_name("candidates.sqlite3");
    let candidates = super::super::candidates::Handle::at(&candidates).unwrap();
    host.services().set_candidates(Some(candidates.clone()));
    for request in reviews(&authority) {
        let error =
            super::super::client::process_request(&host, client, request.clone()).unwrap_err();
        assert_eq!(
            error.code,
            ProtocolErrorCode::PermissionDenied,
            "{request:?}"
        );
    }
    let given = crate::candidates::items::ItemRequest::Give {
        comments: Vec::new(),
        session: None,
    };
    let error = candidates
        .process_items(&host, authority.clone(), given)
        .unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
    assert_eq!(
        super::super::agent_execution::terminals::full_agent(&host, &authority),
        Ok(false)
    );
    // Nor are this computer's bots its to read, and its words name neither
    // computer "this" one, which it would take for its own.
    let error = crate::host::automations::service::process_under_control(
        &host,
        authority.clone(),
        crate::automations::Request::List {
            after: None,
            limit: 1,
        },
    )
    .unwrap_err()
    .into_protocol();
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
    assert!(
        !error.message.contains("this computer"),
        "{}",
        error.message
    );
    assert!(
        error
            .message
            .ends_with(". Ask the person to run `cagents bot list`."),
        "{}",
        error.message
    );
    // Nor does the connection that relays its mail, or it itself, merge, remove
    // or restore a worktree, or approve a project's setup commands.
    let relay: ClientId = 8;
    host.peers().lock().issue_relay(relay, peer);
    for request in reviews(&authority) {
        refused(&host, relay, request);
    }
    for client in [client, relay] {
        let error = super::super::agent_execution::terminals::admit_person_or_full(&host, client)
            .unwrap_err();
        assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
        let error =
            super::super::agent_execution::terminals::admit(&host, client, &remove_worktree())
                .unwrap_err();
        assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
    }
}

#[test]
fn peer_checks_and_challenges_do_not_block_on_host_mutex() {
    let (_directory, path) = store();
    let host = super::super::service::test_host();
    let (peer, session) = (uuid::Uuid::new_v4(), Lineage(TerminalId::new()));
    register(&path, peer, key(5));
    let client: ClientId = 41;
    let authority = prove(&path, &host, client, peer, &key(5), &claim(session)).unwrap();

    // Hold HostMutex<HostState> on this thread while verifying that peer
    // challenges, capability lookups, and relay checks never acquire it.
    let _guard = host.lock().unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let host_clone = std::sync::Arc::clone(&host);
    let authority_clone = authority.clone();
    std::thread::spawn(move || {
        let _nonce = challenge(&host_clone, 42).unwrap();
        assert!(peer_ceiling(&host_clone, &authority_clone).unwrap().is_ok());
        assert!(peer_origin(&host_clone, &authority_clone).unwrap().is_ok());
        assert!(!host_clone.peers().relays(client));
        assert!(
            host_clone
                .peers()
                .issued_to(authority_clone.token().unwrap(), client)
        );
        // Client standing reads and peer authentication must also never block on HostMutex.
        assert_eq!(
            host_clone.client_standing().acting_for(client),
            Some(crate::device_trust::peer_lineage(peer, session))
        );
        assert_eq!(
            host_clone.client_standing().authority(client),
            Some(authority_clone.clone())
        );
        assert_eq!(host_clone.client_standing().peer_pid(client), None);
        assert!(host_clone.client_standing().presenter(client).is_none());
        let _ = done_tx.send(());
    });
    done_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .expect("peer checks and challenges must not block on HostMutex");
}

/// However many connections a linked computer asks over, it has one turn at
/// a time, and only the first of a run of failures is told of.
#[test]
fn a_linked_computers_lists_keep_one_pace_and_their_failures_are_told_once() {
    let (peer, other) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let pace = Duration::from_secs(2);
    let now = Instant::now();
    let mut peers = Peers::default();
    assert_eq!(peers.take_listing_turn(peer, now, pace), Ok(()));
    let next = now + pace;
    assert_eq!(peers.take_listing_turn(peer, now, pace), Err(next));
    assert_eq!(peers.take_listing_turn(other, now, pace), Ok(()));
    assert_eq!(peers.take_listing_turn(peer, next, pace), Ok(()));

    assert!(!peers.listing_began_failing(peer, false));
    assert!(peers.listing_began_failing(peer, true));
    assert!(!peers.listing_began_failing(peer, true));
    assert!(!peers.listing_began_failing(peer, false));
    assert!(peers.listing_began_failing(peer, true));

    // Forgetting the computer forgets its turns.
    peers.revoke(peer);
    assert!(!peers.listing_began_failing(peer, true));
    assert_eq!(peers.take_listing_turn(peer, now, pace), Ok(()));
}

#[test]
fn a_peer_without_a_readable_label_is_named_another_computer() {
    let (_directory, path) = store();
    let peer = uuid::Uuid::new_v4();

    // Missing trust store and unknown peer both fall back to "another computer".
    assert_eq!(computer_at(&path, peer), ANOTHER_COMPUTER);

    for blank in ["", "   ", "; []"] {
        process_at(
            &path,
            Request::RegisterPeer {
                peer,
                label: blank.into(),
                key: key(1),
            },
        )
        .unwrap();
        assert_eq!(computer_at(&path, peer), ANOTHER_COMPUTER, "{blank:?}");
    }

    register(&path, peer, key(1));
    assert_eq!(computer_at(&path, peer), "laptop");

    process_at(&path, Request::ForgetPeer { peer }).unwrap();
    assert_eq!(computer_at(&path, peer), ANOTHER_COMPUTER);

    // An unreadable or corrupt trust store also falls back rather than failing.
    register(&path, peer, key(1));
    std::fs::write(&path, "{not json").unwrap();
    assert_eq!(computer_at(&path, peer), ANOTHER_COMPUTER);
}

fn wait_until_lapsed(host: &SharedHost, client: ClientId) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while host
        .peers()
        .lock()
        .connections
        .get(&client)
        .is_none_or(|capability| capability.state != CapabilityState::Lapsed)
    {
        assert!(
            Instant::now() < deadline,
            "the watcher must mark the lapsed capability"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn send_envelope(
    stream: &mut std::os::unix::net::UnixStream,
    proof: Option<&crate::model::HostSessionProof>,
    request_id: u64,
    request: crate::terminal_ipc::ClientRequest,
) {
    crate::terminal_ipc::write_frame(
        stream,
        &crate::terminal_ipc::ClientEnvelope {
            version: crate::terminal_ipc::PROTOCOL_VERSION,
            request_id,
            proof: proof.cloned(),
            request,
        },
    )
    .unwrap();
}

fn connect_and_prove(
    stream: &mut std::os::unix::net::UnixStream,
    proof: &crate::model::HostSessionProof,
    peer: uuid::Uuid,
    secret: &LinkKey,
    claimed: &Claim,
) -> Authority {
    use crate::terminal_ipc::{
        ClientRequest, ServerEnvelope, ServerMessage, ServerResponse, read_frame,
    };

    send_envelope(
        stream,
        None,
        1,
        ClientRequest::Connect {
            expected_host: Some(proof.clone()),
            resume: Vec::new(),
        },
    );
    let connected: ServerEnvelope = read_frame(stream).unwrap().unwrap();
    assert_eq!(connected.request_id, Some(1));
    assert!(matches!(
        connected.message,
        ServerMessage::Response {
            response: ServerResponse::Connected { .. }
        }
    ));

    send_envelope(stream, Some(proof), 2, ClientRequest::PeerChallenge);
    let challenged: ServerEnvelope = read_frame(stream).unwrap().unwrap();
    assert_eq!(challenged.request_id, Some(2));
    let ServerMessage::Response {
        response: ServerResponse::PeerChallenge { nonce },
    } = challenged.message
    else {
        panic!("expected a peer challenge, got {:?}", challenged.message);
    };

    let signed = crate::device_trust::proof(secret, &nonce, peer, claimed);
    send_envelope(
        stream,
        Some(proof),
        3,
        ClientRequest::PeerAuthenticate {
            peer,
            claim: claimed.clone(),
            proof: signed,
        },
    );
    let authenticated: ServerEnvelope = read_frame(stream).unwrap().unwrap();
    assert_eq!(authenticated.request_id, Some(3));
    let ServerMessage::Response {
        response: ServerResponse::PeerAuthenticated { authority },
    } = authenticated.message
    else {
        panic!(
            "expected a peer capability, got {:?}",
            authenticated.message
        );
    };
    authority
}

#[test]
fn a_lapsed_capability_lets_an_accepted_inflight_request_finish_and_then_closes() {
    use crate::{
        agent_execution::{Operation, Reply as AgentReply},
        terminal_ipc::{ClientRequest, ServerEnvelope, ServerMessage, ServerResponse, read_frame},
    };
    use std::{
        os::unix::net::UnixStream,
        sync::{
            atomic::{AtomicUsize, Ordering},
            mpsc,
        },
    };

    let (_directory, path) = store();
    let host = super::super::service::test_host();
    let proof = host.proof().clone();
    let (peer, session) = (uuid::Uuid::new_v4(), Lineage(TerminalId::new()));
    register(&path, peer, key(5));
    let client: ClientId = 71;

    let (mut client_stream, server_stream) = UnixStream::pair().unwrap();
    client_stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let handled = Arc::new(AtomicUsize::new(0));

    let server_host = Arc::clone(&host);
    let server_path = path.clone();
    let server_handled = Arc::clone(&handled);
    let server = std::thread::spawn(move || {
        super::super::client::serve_with_handler(
            server_stream,
            client,
            server_host,
            move |host, client_id, request| {
                super::super::agent_execution::terminals::admit(host, client_id, &request)?;
                match request {
                    ClientRequest::PeerChallenge => {
                        let nonce = challenge(host, client_id)?;
                        Ok((ServerResponse::PeerChallenge { nonce }, Vec::new(), false))
                    }
                    ClientRequest::PeerAuthenticate { peer, claim, proof } => {
                        let authority =
                            authenticate_at(&server_path, host, client_id, peer, &claim, &proof)?;
                        Ok((
                            ServerResponse::PeerAuthenticated { authority },
                            Vec::new(),
                            false,
                        ))
                    }
                    ClientRequest::Agent { .. } => {
                        server_handled.fetch_add(1, Ordering::SeqCst);
                        let _ = entered_tx.send(());
                        release_rx
                            .recv_timeout(Duration::from_secs(5))
                            .expect("test must release the in-flight request");
                        Ok((
                            ServerResponse::Agent(AgentReply::Listed(Vec::new())),
                            Vec::new(),
                            false,
                        ))
                    }
                    other => panic!("unexpected request: {other:?}"),
                }
            },
        );
    });

    let authority = connect_and_prove(&mut client_stream, &proof, peer, &key(5), &claim(session));
    let delivery = host.watchers().delivery(client).unwrap();

    send_envelope(
        &mut client_stream,
        Some(&proof),
        4,
        ClientRequest::Agent {
            authority: authority.clone(),
            operation: Operation::List,
        },
    );
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the accepted request must enter the handler");

    // Prepare a renewal proof before the lapse so we can also confirm it
    // cannot revive the capability once it lapses mid-flight.
    let renewal_nonce = challenge(&host, client).unwrap();
    let renewal_proof = crate::device_trust::proof(&key(5), &renewal_nonce, peer, &claim(session));

    host.peers().lapse_now(client);
    wait_until_lapsed(&host, client);
    let deadline = Instant::now() + Duration::from_secs(5);
    while host.peers().lock().reaper.is_some() {
        assert!(
            Instant::now() < deadline,
            "the watcher must finish after marking the lapsed capability"
        );
        std::thread::sleep(Duration::from_millis(2));
    }

    // While the already-accepted request is still running, the connection
    // stays open to deliver its reply, yet no further request or renewal may
    // be accepted.
    assert!(
        !delivery.is_closed(),
        "passive lapse must not abort an accepted in-flight request"
    );
    assert!(host.peers().ended(client));
    assert!(peer_origin(&host, &authority).unwrap().is_err());
    assert!(peer_ceiling(&host, &authority).unwrap().is_err());
    for request in [
        ClientRequest::Agent {
            authority: authority.clone(),
            operation: Operation::List,
        },
        ClientRequest::List,
        ClientRequest::PeerChallenge,
    ] {
        refused(&host, client, request);
    }
    let late_renewal =
        authenticate_at(&path, &host, client, peer, &claim(session), &renewal_proof).unwrap_err();
    assert!(
        late_renewal.message.contains("capability has ended"),
        "{late_renewal:?}"
    );

    // Once the in-flight request finishes, its reply arrives intact and the
    // connection then closes cleanly.
    release_tx.send(()).unwrap();
    let reply: ServerEnvelope = read_frame(&mut client_stream)
        .unwrap()
        .expect("the in-flight request reply must be delivered before close");
    assert_eq!(reply.request_id, Some(4));
    assert!(
        matches!(
            reply.message,
            ServerMessage::Response {
                response: ServerResponse::Agent(AgentReply::Listed(ref agents))
            } if agents.is_empty()
        ),
        "{:?}",
        reply.message
    );
    assert_eq!(
        read_frame::<ServerEnvelope>(&mut client_stream).unwrap(),
        None,
        "the lapsed connection must close cleanly after draining the reply"
    );
    server.join().unwrap();
    assert!(delivery.is_closed());
    assert_eq!(handled.load(Ordering::SeqCst), 1);
}

#[test]
fn a_pipelined_request_does_not_run_after_passive_lapse_while_earlier_request_finishes() {
    use crate::{
        agent_execution::{Operation, Reply as AgentReply},
        terminal_ipc::{ClientRequest, ServerResponse},
    };
    use std::{
        os::unix::net::UnixStream,
        sync::{
            atomic::{AtomicUsize, Ordering},
            mpsc,
        },
    };

    let (_directory, path) = store();
    let host = super::super::service::test_host();
    let proof = host.proof().clone();
    let (peer, session) = (uuid::Uuid::new_v4(), Lineage(TerminalId::new()));
    register(&path, peer, key(5));
    let client: ClientId = 72;

    let (mut client_stream, server_stream) = UnixStream::pair().unwrap();
    client_stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let handled = Arc::new(AtomicUsize::new(0));

    let server_host = Arc::clone(&host);
    let server_path = path.clone();
    let server_handled = Arc::clone(&handled);
    let server = std::thread::spawn(move || {
        super::super::client::serve_with_handler(
            server_stream,
            client,
            server_host,
            move |host, client_id, request| {
                super::super::agent_execution::terminals::admit(host, client_id, &request)?;
                match request {
                    ClientRequest::PeerChallenge => {
                        let nonce = challenge(host, client_id)?;
                        Ok((ServerResponse::PeerChallenge { nonce }, Vec::new(), false))
                    }
                    ClientRequest::PeerAuthenticate { peer, claim, proof } => {
                        let authority =
                            authenticate_at(&server_path, host, client_id, peer, &claim, &proof)?;
                        Ok((
                            ServerResponse::PeerAuthenticated { authority },
                            Vec::new(),
                            false,
                        ))
                    }
                    ClientRequest::Agent { .. } => {
                        server_handled.fetch_add(1, Ordering::SeqCst);
                        let _ = entered_tx.send(());
                        release_rx
                            .recv_timeout(Duration::from_secs(5))
                            .expect("test must release the in-flight request");
                        Ok((
                            ServerResponse::Agent(AgentReply::Listed(Vec::new())),
                            Vec::new(),
                            false,
                        ))
                    }
                    other => panic!("unexpected request: {other:?}"),
                }
            },
        );
    });

    let authority = connect_and_prove(&mut client_stream, &proof, peer, &key(5), &claim(session));
    let delivery = host.watchers().delivery(client).unwrap();

    send_envelope(
        &mut client_stream,
        Some(&proof),
        4,
        ClientRequest::Agent {
            authority: authority.clone(),
            operation: Operation::List,
        },
    );
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the first request must enter the handler");

    // Pipeline a second request before the first finishes.
    send_envelope(
        &mut client_stream,
        Some(&proof),
        5,
        ClientRequest::Agent {
            authority,
            operation: Operation::List,
        },
    );

    host.peers().lapse_now(client);
    wait_until_lapsed(&host, client);
    release_tx.send(()).unwrap();
    server.join().unwrap();

    assert!(delivery.is_closed());
    assert_eq!(
        handled.load(Ordering::SeqCst),
        1,
        "a pipelined request must not execute after the capability passively lapsed"
    );
}

#[test]
fn an_idle_connection_closes_at_once_on_passive_lapse_after_an_earlier_request() {
    use crate::{
        agent_execution::{Operation, Reply as AgentReply},
        terminal_ipc::{ClientRequest, ServerEnvelope, ServerMessage, ServerResponse, read_frame},
    };
    use std::os::unix::net::UnixStream;

    let (_directory, path) = store();
    let host = super::super::service::test_host();
    let proof = host.proof().clone();
    let (peer, session) = (uuid::Uuid::new_v4(), Lineage(TerminalId::new()));
    register(&path, peer, key(5));
    let client: ClientId = 73;

    let (mut client_stream, server_stream) = UnixStream::pair().unwrap();
    client_stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let server_host = Arc::clone(&host);
    let server_path = path.clone();
    let server = std::thread::spawn(move || {
        super::super::client::serve_with_handler(
            server_stream,
            client,
            server_host,
            move |host, client_id, request| {
                super::super::agent_execution::terminals::admit(host, client_id, &request)?;
                match request {
                    ClientRequest::PeerChallenge => {
                        let nonce = challenge(host, client_id)?;
                        Ok((ServerResponse::PeerChallenge { nonce }, Vec::new(), false))
                    }
                    ClientRequest::PeerAuthenticate { peer, claim, proof } => {
                        let authority =
                            authenticate_at(&server_path, host, client_id, peer, &claim, &proof)?;
                        Ok((
                            ServerResponse::PeerAuthenticated { authority },
                            Vec::new(),
                            false,
                        ))
                    }
                    ClientRequest::Agent { .. } => Ok((
                        ServerResponse::Agent(AgentReply::Listed(Vec::new())),
                        Vec::new(),
                        false,
                    )),
                    other => panic!("unexpected request: {other:?}"),
                }
            },
        );
    });

    let authority = connect_and_prove(&mut client_stream, &proof, peer, &key(5), &claim(session));
    let delivery = host.watchers().delivery(client).unwrap();

    send_envelope(
        &mut client_stream,
        Some(&proof),
        4,
        ClientRequest::Agent {
            authority,
            operation: Operation::List,
        },
    );
    let reply: ServerEnvelope = read_frame(&mut client_stream).unwrap().unwrap();
    assert_eq!(reply.request_id, Some(4));
    assert!(matches!(
        reply.message,
        ServerMessage::Response {
            response: ServerResponse::Agent(AgentReply::Listed(_))
        }
    ));

    // Wait for the connection loop to return to idle after queuing the reply.
    let deadline = Instant::now() + Duration::from_secs(5);
    while host
        .peers()
        .lock()
        .connections
        .get(&client)
        .is_some_and(|capability| capability.in_flight > 0)
    {
        assert!(Instant::now() < deadline, "in-flight count must clear");
        std::thread::sleep(Duration::from_millis(2));
    }

    host.peers().lapse_now(client);
    assert!(
        closes(&delivery),
        "an idle peer connection must still close at once on passive lapse"
    );
    assert_eq!(
        read_frame::<ServerEnvelope>(&mut client_stream).unwrap(),
        None
    );
    server.join().unwrap();
}

#[test]
fn explicit_revocation_aborts_inflight_requests_at_once() {
    use crate::{
        agent_execution::{Operation, Reply as AgentReply},
        terminal_ipc::{ClientRequest, ServerEnvelope, ServerResponse, read_frame},
    };
    use std::{os::unix::net::UnixStream, sync::mpsc};

    for (client, rekey_after_lapse) in [(74, false), (75, true)] {
        let (_directory, path) = store();
        let host = super::super::service::test_host();
        let proof = host.proof().clone();
        let (peer, session) = (uuid::Uuid::new_v4(), Lineage(TerminalId::new()));
        register(&path, peer, key(5));

        let (mut client_stream, server_stream) = UnixStream::pair().unwrap();
        client_stream
            .set_read_timeout(Some(crate::test_timing::EVENTUALLY))
            .unwrap();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        let server_host = Arc::clone(&host);
        let server_path = path.clone();
        let server = std::thread::spawn(move || {
            super::super::client::serve_with_handler(
                server_stream,
                client,
                server_host,
                move |host, client_id, request| {
                    super::super::agent_execution::terminals::admit(host, client_id, &request)?;
                    match request {
                        ClientRequest::PeerChallenge => {
                            let nonce = challenge(host, client_id)?;
                            Ok((ServerResponse::PeerChallenge { nonce }, Vec::new(), false))
                        }
                        ClientRequest::PeerAuthenticate { peer, claim, proof } => {
                            let authority = authenticate_at(
                                &server_path,
                                host,
                                client_id,
                                peer,
                                &claim,
                                &proof,
                            )?;
                            Ok((
                                ServerResponse::PeerAuthenticated { authority },
                                Vec::new(),
                                false,
                            ))
                        }
                        ClientRequest::Agent { .. } => {
                            let _ = entered_tx.send(());
                            release_rx
                                .recv_timeout(crate::test_timing::EVENTUALLY)
                                .expect("test must release the in-flight request");
                            Ok((
                                ServerResponse::Agent(AgentReply::Listed(Vec::new())),
                                Vec::new(),
                                false,
                            ))
                        }
                        other => panic!("unexpected request: {other:?}"),
                    }
                },
            );
        });

        let authority =
            connect_and_prove(&mut client_stream, &proof, peer, &key(5), &claim(session));
        let delivery = host.watchers().delivery(client).unwrap();

        send_envelope(
            &mut client_stream,
            Some(&proof),
            4,
            ClientRequest::Agent {
                authority,
                operation: Operation::List,
            },
        );
        entered_rx
            .recv_timeout(crate::test_timing::EVENTUALLY)
            .expect("the accepted request must enter the handler");

        if rekey_after_lapse {
            // Even when a passive lapse already deferred closing, re-keying
            // the peer must still abort the connection immediately.
            host.peers().lapse_now(client);
            wait_until_lapsed(&host, client);
            assert!(!delivery.is_closed());
            assert_eq!(
                process_with(
                    &host,
                    &path,
                    Request::RegisterPeer {
                        peer,
                        label: "laptop".into(),
                        key: key(9),
                    },
                )
                .unwrap(),
                Reply::Registered
            );
        } else {
            assert_eq!(
                process_with(&host, &path, Request::ForgetPeer { peer }).unwrap(),
                Reply::Forgotten { existed: true }
            );
        }

        // Before the in-flight handler is even released, the connection is
        // already aborted and the peer sees EOF at once.
        assert!(
            delivery.is_closed(),
            "explicit revocation must abort an in-flight connection immediately"
        );
        assert_eq!(
            read_frame::<ServerEnvelope>(&mut client_stream).unwrap(),
            None,
            "explicit revocation must close the socket without waiting for the in-flight reply"
        );

        release_tx.send(()).unwrap();
        server.join().unwrap();
    }
}

#[test]
fn finishing_an_inflight_request_after_expiry_drains_its_reply_even_before_reaper_runs() {
    use crate::terminal_ipc::{PROTOCOL_VERSION, ServerEnvelope, ServerMessage, ServerResponse};

    let (_directory, path) = store();
    let host = super::super::service::test_host();
    let (peer, session) = (uuid::Uuid::new_v4(), Lineage(TerminalId::new()));
    register(&path, peer, key(5));
    let client: ClientId = 76;
    let delivery = host.lock().unwrap().register_client(client);
    let _authority = prove(&path, &host, client, peer, &key(5), &claim(session)).unwrap();

    let guard = begin_request(&host, client, &delivery).expect("live peer request guard");
    // Expire without waking the reaper thread, simulating a request finishing
    // right after `expires` before the reaper runs.
    host.peers()
        .lock()
        .connections
        .get_mut(&client)
        .unwrap()
        .expires = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .unwrap_or_else(Instant::now);
    delivery
        .push(ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(9),
            proof: host.proof().clone(),
            message: ServerMessage::Response {
                response: ServerResponse::Accepted,
            },
        })
        .unwrap();

    assert!(guard.finish());
    assert!(delivery.is_closed());
    assert_eq!(
        host.peers().lock().connections[&client].state,
        CapabilityState::Lapsed
    );
    // Wake the reaper and confirm it does not abort the already-draining reply.
    let reaper = host.peers().lock().reaper.clone();
    if let Some(reaper) = reaper {
        reaper.unpark();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while host.peers().lock().reaper.is_some() {
        assert!(Instant::now() < deadline, "the watcher must exit when idle");
        std::thread::sleep(Duration::from_millis(2));
    }
    let popped = delivery
        .pop()
        .expect("close_after_drain must preserve the queued reply for the writer");
    assert_eq!(
        popped.into_message(),
        ServerMessage::Response {
            response: ServerResponse::Accepted
        }
    );
    assert!(delivery.pop().is_none());
}
