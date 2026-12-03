//! Proofs for the older CLIs the daemon actually admits.

use super::*;
use crate::terminal_ipc::wire_contract::{
    older_client_differences, recorded, traced, variant_count,
};

/// By full name, because other enums are also called `Response`.
const WORK_RESPONSE: &str = "cagents::work::Response";
const AGENT_REPLY: &str = "cagents::agent_execution::Reply";
const DEVICE_REPLY: &str = "cagents::device_service::Reply";
const AUTOMATION_RESPONSE: &str = "cagents::automations::Response";
const SERVER_MESSAGE: &str = "cagents::terminal::ipc::ServerMessage";

/// Channel work, which protocol 185 retired. Its variants keep their
/// positions without their payloads: the daemon refuses the request, refuses
/// the edit, and never sends the response, so no older client relies on what
/// they carried.
const RETIRED_CHANNEL_WORK: [(&str, &[&str]); 3] = [
    ("cagents::terminal::ipc::ClientRequest", &["ChannelWork"]),
    ("cagents::terminal::ipc::ServerResponse", &["channel_work"]),
    (
        "cagents::workspace_model::ModelEdit",
        &["ChannelWorkChanged"],
    ),
];

#[test]
fn asking_restart_is_refused_by_every_older_peer() {
    use crate::{
        agent::Provider,
        chat::{Launch, Session},
        model::{LaunchRecipe, TerminalId},
    };

    let source = Session {
        id: TerminalId::new(),
        launch: Launch {
            provider: Provider::Antigravity,
            recipe: LaunchRecipe {
                program: "agy".into(),
                arguments: Vec::new(),
                working_directory: "/work".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: Some("fixture-conversation".into()),
            draft_model: None,
        },
        proof: None,
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    };
    let restart = ClientRequest::ChatRestartAntigravityAsking {
        source: Box::new(source),
        idle_generation: 41,
    };
    assert!(older_client(266).is_none());
    for peer in OLDER_CLIENTS {
        assert!(!peer.admits_request(&restart), "protocol {}", peer.protocol);
        assert_eq!(peer.refusal().code, ProtocolErrorCode::UnsupportedVersion);
    }
}

#[test]
fn every_older_client_is_proven_against_its_recorded_format() {
    let current = traced();
    for client in OLDER_CLIENTS {
        assert_eq!(
            client.proven_at, PROTOCOL_VERSION,
            "protocol {} clients were proven compatible with protocol {}, not {PROTOCOL_VERSION}. \
             After a bump, check that its requests still mean what they did, then update \
             `proven_at`, or remove it from OLDER_CLIENTS.",
            client.protocol, client.proven_at
        );
        let older = recorded(client.protocol);
        assert_eq!(
            (
                client.client_requests,
                client.server_messages,
                client.server_responses,
                client.work_responses,
                client.agent_replies,
                client.device_replies
            ),
            (
                variant_count(&older, "ClientRequest"),
                variant_count(&older, "ServerMessage"),
                variant_count(&older, "ServerResponse"),
                variant_count(&older, WORK_RESPONSE),
                variant_count(&older, AGENT_REPLY),
                variant_count(&older, DEVICE_REPLY),
            ),
            "protocol {}'s variant counts",
            client.protocol
        );
        let differences = older_client_differences(
            &older,
            &current,
            client.protocol,
            vec![
                ("ServerMessage", client.server_messages as usize),
                ("ServerResponse", client.server_responses as usize),
                (WORK_RESPONSE, client.work_responses as usize),
                (AGENT_REPLY, client.agent_replies as usize),
                (DEVICE_REPLY, client.device_replies as usize),
            ],
            RETIRED_CHANNEL_WORK
                .into_iter()
                .map(Some)
                .chain([
                    (client.protocol < FIRING_WITH_SKIPPED_OCCURRENCES)
                        .then_some((AUTOMATION_RESPONSE, FIRING_REPLIES)),
                    (client.protocol < MODEL_EDGES_WITH_EFFECTS)
                        .then_some((SERVER_MESSAGE, MODEL_EDGES)),
                    (client.protocol < WORK_CHECK_COUNTS)
                        .then_some((WORK_RESPONSE, WORK_CHECK_REPLIES)),
                    (client.protocol < WORK_CHECK_COUNTS)
                        .then_some((SERVER_MESSAGE, WORK_BOARD_MESSAGES)),
                ])
                .flatten()
                .collect(),
        );
        assert!(
            differences.is_empty(),
            "protocol {} clients would misread this daemon. Adapt or refuse what changed for \
             them, or remove them from OLDER_CLIENTS:\n{}",
            client.protocol,
            differences.join("\n")
        );
    }
}

#[test]
fn older_clis_cannot_read_newer_unsolicited_messages() {
    let chat_id = crate::model::TerminalId::new();
    for (message, introduced_at) in [
        (
            ServerMessage::ChatAgentAddresses {
                chat_id,
                addresses: Vec::new(),
            },
            173,
        ),
        (
            ServerMessage::AutomationProposalsChanged {
                repository: "/fixture".into(),
            },
            178,
        ),
        (
            ServerMessage::ChatActiveModel {
                chat_id,
                revision: 1,
                model: None,
            },
            182,
        ),
    ] {
        let index = variant_index(&message).unwrap();
        for client in OLDER_CLIENTS
            .iter()
            .filter(|client| client.protocol < introduced_at)
        {
            assert!(
                variant_count(&recorded(client.protocol), "ServerMessage") <= index,
                "protocol {} already had a message at its position",
                client.protocol
            );
            assert!(!client.admits_message(&message));
        }
    }
    let marker = ServerMessage::TerminalWorker {
        terminal_id: crate::model::TerminalId::new(),
        instance: uuid::Uuid::new_v4(),
    };
    for client in OLDER_CLIENTS {
        assert!(!client.admits_message(&marker));
    }
}
