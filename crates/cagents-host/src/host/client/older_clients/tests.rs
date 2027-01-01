use super::*;
use crate::model::TerminalId;
use crate::terminal_ipc::{
    ANTIGRAVITY_AND_MUSE, MERGED_WORKTREE_NOTICES, SHUTDOWN_VERSION, ShutdownOperation,
    TerminalCloseResult, decoding_from,
};

#[test]
fn variant_index_is_the_declaration_position_at_every_payload_shape() {
    assert_eq!(variant_index(&ClientRequest::List), Some(1));
    assert_eq!(
        variant_index(&ClientRequest::Connect {
            expected_host: None,
            resume: Vec::new(),
        }),
        Some(0)
    );
    let response = ServerResponse::Detached;
    let detached = variant_index(&response).unwrap();
    assert_eq!(
        variant_index(&ServerMessage::Response { response }),
        Some(0)
    );
    assert_eq!(detached, 4);
    assert_eq!(variant_index(&ServerMessage::HostShuttingDown), Some(5));
    assert_eq!(variant_index(&TerminalCloseResult::Closed), Some(0));
    assert_eq!(variant_index("not an enum"), None);
    assert_eq!(variant_index(&Some(ClientRequest::List)), None);
}

#[test]
fn a_device_reply_after_the_older_protocol_is_refused() {
    use crate::device_service::Reply;
    let client = older_client(CANDIDATE_LINE_PROTOCOL).unwrap();
    let reply = |reply| ServerMessage::Response {
        response: ServerResponse::DeviceOperation { reply },
    };
    assert!(client.admits_message(&reply(Reply::Saved)));
    assert!(!client.admits_message(&reply(Reply::AccountReset(serde_json::Value::Null))));
}

#[test]
fn an_active_model_detail_is_withheld_from_the_candidate_cli() {
    let model = crate::chat::ActiveModel {
        id: "claude-opus-5-5".into(),
        label: "Opus 5.5".into(),
        reasoning: Some("high".into()),
        default_reasoning: None,
        aliases: vec!["opusplan".into()],
    };
    let message = ServerMessage::ChatActiveModel {
        chat_id: TerminalId::new(),
        revision: 3,
        model: Some(model),
    };
    assert!(
        !older_client(CANDIDATE_LINE_PROTOCOL)
            .unwrap()
            .admits_message(&message)
    );
}

#[test]
fn only_the_cli_executable_is_served_as_an_older_client() {
    let command = b"cagents\0agent\0list\0";
    for cli in [
        "/home/user/.local/share/cagents/versions/0.1.3/bin/cagents",
        "/usr/bin/cagents",
        "/home/user/.local/share/cagents/versions/0.1.3/bin/cagents (deleted)",
    ] {
        assert!(is_cli_peer(Path::new(cli), command), "{cli}");
    }
    for other in [
        "/usr/bin/cagents-ui",
        "/usr/bin/cagentsd",
        "/usr/bin/cagents-ui (deleted)",
        "/usr/bin/python3",
        "/",
    ] {
        assert!(!is_cli_peer(Path::new(other), command), "{other}");
    }
    // A bridge relays a remote window, whatever protocol it speaks.
    let cli = Path::new("/usr/bin/cagents");
    assert!(!is_cli_peer(cli, b"cagents\0daemon\0bridge\0"));
    assert!(!is_cli_peer(cli, b"/usr/bin/cagents\0daemon\0bridge"));
    // A message that merely mentions it is still the CLI.
    assert!(is_cli_peer(cli, b"cagents\0send\0abcd\0daemon bridge\0"));
    assert!(is_cli_peer(cli, b""));
}

#[test]
fn the_range_and_the_listed_older_protocols_are_served() {
    assert_eq!(older_client(PROTOCOL_VERSION), None);
    for listed in OLDER_CLIENTS {
        assert_eq!(older_client(listed.protocol), Some(*listed));
        assert!(listed.only_cli(), "{} is in the range", listed.protocol);
    }
    assert!(
        (OLDEST_PROTOCOL..PROTOCOL_VERSION)
            .filter(|&protocol| crate::terminal_ipc::speaks_protocol(protocol))
            .all(|protocol| {
                older_client(protocol)
                    .is_some_and(|client| client.protocol == protocol && !client.only_cli())
            })
    );
    for protocol in [
        0,
        77,
        119,
        127,
        317,
        333,
        OLDEST_PROTOCOL - 1,
        PROTOCOL_VERSION + 1,
        u16::MAX,
    ] {
        assert_eq!(older_client(protocol), None, "{protocol}");
    }
}

/// A window or command from a release in the range works until it changes
/// over, but an update is prepared only by the version that installs it.
#[test]
fn a_client_in_the_range_may_do_all_but_prepare_an_update() {
    let client = OlderClient::in_range(OLDEST_PROTOCOL);
    for request in [
        ClientRequest::List,
        ClientRequest::Shutdown,
        ClientRequest::ShutdownV1 {
            version: SHUTDOWN_VERSION,
            operation: ShutdownOperation::Preflight,
        },
        ClientRequest::WatchWorkspaceModel,
        ClientRequest::WatchWork,
    ] {
        assert!(client.admits_request(&request), "{request:?}");
    }
    assert!(!client.admits_request(&ClientRequest::UpgradeImpact {
        policy: crate::update::impact::Policy::WhenIdle,
    }));
    assert!(!client.admits_request(&ClientRequest::Agent {
        authority: crate::agent_execution::Authority::default(),
        operation: Operation::SuspendForUpdate {
            chat: TerminalId::new(),
        },
    }));
    let named = client.may_name(Capabilities::supported());
    assert!(!named.contains(Capability::UpdateInterruptionImpact));
    assert!(named.contains(Capability::AutomationJson));
    assert!(client.admits_message(&ServerMessage::CandidatesChanged));
    // Read by a person at a window as well as at a command.
    assert!(!client.refusal().message.contains("CLI"));
}

/// 0.2.19's commands that wait, and the tool servers of its running chats,
/// outlive the update.
#[test]
fn a_command_of_the_last_release_before_the_range_keeps_working() {
    use crate::agent_execution::{Authority, Operation};
    let client = older_client(RELEASE_0_2_19.protocol).unwrap();
    assert!(client.only_cli());
    assert!(client.admits_request(&ClientRequest::Agent {
        authority: Authority::default(),
        operation: Operation::Compact("1234".into()),
    }));
    assert!(client.admits_message(&ServerMessage::CandidatesChanged));
    assert!(!client.admits_request(&ClientRequest::Shutdown));
}

/// How a provider addresses a chat's subagents reaches only a client of
/// protocol 173 on: no earlier one could decode it, so it is withheld
/// rather than sent, and a card there names such an agent only as "an agent".
#[test]
fn a_chats_agent_addresses_are_withheld_from_clients_before_them() {
    let addresses = ServerMessage::ChatAgentAddresses {
        chat_id: crate::model::TerminalId::new(),
        addresses: vec![crate::chat::AgentAddress {
            address: "a1892b93e88999a7d".into(),
            subagent: "toolu_agent".into(),
        }],
    };
    for client in OLDER_CLIENTS {
        assert_eq!(
            client.admits_message(&addresses),
            client.protocol >= 173,
            "protocol {}",
            client.protocol
        );
    }
    // Appended after every message the oldest listed client knows.
    assert!(variant_index(&addresses).unwrap() >= CANDIDATE_LINE.server_messages);
}

#[test]
fn merged_worktree_notices_and_activations_are_withheld_from_clients_before_them() {
    use crate::notifications::{
        Event, MergedWorktree, MergedWorktreeReason, Notice, Snapshot, Target,
    };
    let target = MergedWorktree {
        repository: "/repo".into(),
        worktree: "/repo/.worktrees/fix".into(),
        pull_request_repository: "acme/repo".into(),
        number: 42,
        branch: "fix".into(),
        reason: MergedWorktreeReason::Uncommitted,
    };
    let snapshot_reply = ServerMessage::Response {
        response: ServerResponse::Notifications {
            snapshot: Snapshot {
                notices: vec![Notice {
                    id: uuid::Uuid::new_v4(),
                    event: Event::merged_worktree(target.clone(), "fp-1".into(), None),
                    delivered: true,
                    acknowledged: false,
                    window: None,
                }],
                diagnostic: None,
            },
        },
    };
    let activation = ServerMessage::NotificationActivated {
        target: Target::MergedWorktree(target),
    };
    for client in OLDER_CLIENTS {
        let reads = client.protocol >= MERGED_WORKTREE_NOTICES;
        for message in [&snapshot_reply, &activation] {
            assert_eq!(
                client.admits_message(message),
                reads,
                "protocol {}: {message:?}",
                client.protocol
            );
        }
    }
}

/// A change to a project's pending automation requests is told only to a
/// client from protocol 178 on. No earlier one could decode it, so it is
/// withheld, and such a client keeps finding requests by reading them.
#[test]
fn automation_request_changes_are_withheld_from_clients_before_them() {
    let changed = ServerMessage::AutomationProposalsChanged {
        repository: "/fixture".into(),
    };
    for client in OLDER_CLIENTS {
        assert_eq!(
            client.admits_message(&changed),
            client.protocol >= 178,
            "protocol {}",
            client.protocol
        );
    }
    assert!(variant_index(&changed).unwrap() >= CANDIDATE_LINE.server_messages);
}

#[test]
fn a_work_reply_after_the_older_protocol_is_refused() {
    let client = older_client(CANDIDATE_LINE_PROTOCOL).unwrap();
    let reply = |response| ServerMessage::Response {
        response: ServerResponse::Work(response),
    };
    assert!(client.admits_message(&reply(crate::work::Response::Snapshots(Vec::new()))));
    assert!(
        !client.admits_message(&reply(crate::work::Response::WatchingConversation {
            revision: 0,
            pull_requests: Box::new(crate::work::ConversationPullRequests {
                issues: Vec::new(),
                generated_at_unix_ms: 0,
                repository: None,
                pull_requests: Vec::new(),
                transcript: crate::work::TranscriptCoverage::Complete,
                forge_error: None,
                worktrees: Vec::new(),
            }),
        }))
    );
}

/// A client from before a provider was appended cannot decode a value
/// naming it. Where absence means something it understands, as a
/// terminal's agent activity does, it is sent nothing in that place;
/// any other message naming the provider is refused. A current client
/// receives everything.
#[test]
fn older_clients_are_never_sent_a_provider_they_predate() {
    use crate::agent::{Activity, ActivityState, Provider};
    use crate::terminal_ipc::TerminalDescriptor;
    let client = older_client(CANDIDATE_LINE_PROTOCOL).unwrap();
    assert!(client.protocol < ANTIGRAVITY_AND_MUSE);
    let current = OlderClient {
        protocol: PROTOCOL_VERSION,
        ..client
    };
    for provider in Provider::ALL {
        let known = !matches!(
            provider,
            Provider::Antigravity | Provider::Muse | Provider::OpenCode | Provider::Vibe
        );
        let activity = Some(Activity::new(provider, ActivityState::Working));
        let mut terminal = TerminalDescriptor::relaunchable(
            crate::model::TerminalId::new(),
            crate::model::LaunchRecipe {
                program: provider.executable().into(),
                arguments: Vec::new(),
                working_directory: "/repo".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            None,
        );
        terminal.agent_activity = activity;
        let listed = ServerMessage::Response {
            response: ServerResponse::Listed {
                terminals: vec![terminal],
            },
        };
        assert!(client.admits_message(&listed), "{provider:?}");
        assert!(current.admits_message(&listed), "{provider:?}");
        let read_activity = |protocol| {
            let bytes = encoding_for(protocol, || postcard::to_allocvec(&listed)).unwrap();
            let message = decoding_from(protocol, || postcard::from_bytes(&bytes)).unwrap();
            match message {
                ServerMessage::Response {
                    response: ServerResponse::Listed { mut terminals },
                } => terminals.remove(0).agent_activity,
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(
            read_activity(client.protocol),
            activity.filter(|_| known),
            "{provider:?}"
        );
        assert_eq!(read_activity(PROTOCOL_VERSION), activity);
        // Nothing stands in for the provider of the one chat a reply is about.
        let chat = ServerMessage::Response {
            response: ServerResponse::UpgradeChatResolved {
                session: chat(provider),
            },
        };
        assert!(current.admits_message(&chat), "{provider:?}");
        assert_eq!(client.admits_message(&chat), known, "{provider:?}");
    }
}

fn chat(provider: crate::agent::Provider) -> crate::chat::Session {
    crate::chat::Session {
        id: TerminalId::new(),
        launch: crate::chat::Launch {
            provider,
            recipe: crate::model::LaunchRecipe {
                program: provider.executable().into(),
                arguments: Vec::new(),
                working_directory: "/repo".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: None,
            draft_model: None,
        },
        proof: None,
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    }
}

/// The protocol of 0.2.26, the last release from before OpenCode and Mistral
/// Vibe. Its windows, and its linked computers, meet this daemon.
const RELEASE_0_2_26: u16 = 334;

/// What a client of `protocol` reads of `reply`, through the steps the daemon
/// takes to send it.
fn read_by(protocol: u16, mut reply: ServerResponse) -> ServerResponse {
    let client = if protocol == PROTOCOL_VERSION {
        OlderClient::in_range(protocol)
    } else {
        older_client(protocol).unwrap()
    };
    client.leave_out_unknown_providers(&mut reply);
    let message = ServerMessage::Response { response: reply };
    assert!(
        client.admits_message(&message),
        "{protocol} is refused {message:?}"
    );
    let bytes = encoding_for(protocol, || postcard::to_allocvec(&message)).unwrap();
    match decoding_from(protocol, || postcard::from_bytes(&bytes)).unwrap() {
        ServerMessage::Response { response } => response,
        other => panic!("{other:?}"),
    }
}

/// One conversation, account or installation on a provider that an older
/// client predates costs it that entry, not the reply that lists it.
#[test]
fn an_older_client_is_sent_every_entry_but_those_of_a_provider_it_predates() {
    use crate::{
        account::provider_install::{ProviderInstallMethod, ProviderStatus},
        agent::Provider,
        agent_execution::{Agent, Reply as AgentReply, State, Summary},
        device_service::{AccountSnapshot, Reply as DeviceReply},
        model::{CardId, CardKind, ChannelId},
        terminal_ipc::{ChatCapacity, ChatCapacityResident},
        workspace_model::{
            WorkspaceModel,
            views::{Pane, Scope, View},
        },
    };
    use std::collections::{BTreeMap, BTreeSet};

    // In declaration order, which a map keyed by provider keeps.
    let mut all = Provider::ALL.to_vec();
    all.sort_unstable();
    let count = u32::try_from(all.len()).unwrap();
    let released: Vec<Provider> = all
        .iter()
        .copied()
        .filter(|provider| !matches!(provider, Provider::OpenCode | Provider::Vibe))
        .collect();
    assert_eq!(released.len() + 2, all.len());
    let device = |reply| ServerResponse::DeviceOperation { reply };
    let agent = |provider| {
        let mut agent = Agent::fixture_placed_in(ChannelId::new());
        agent.spec.provider = provider;
        agent
    };
    let by_provider = |providers: &[Provider]| -> BTreeMap<Provider, bool> {
        providers.iter().map(|provider| (*provider, true)).collect()
    };

    for (protocol, known) in [(RELEASE_0_2_26, &released), (PROTOCOL_VERSION, &all)] {
        let ServerResponse::DeviceOperation {
            reply: DeviceReply::Home { environment, .. },
        } = read_by(
            protocol,
            device(DeviceReply::Home {
                path: "/home/person".into(),
                shell: "/bin/sh".into(),
                environment: all
                    .iter()
                    .map(|provider| (*provider, BTreeMap::new()))
                    .collect(),
            }),
        )
        else {
            panic!("expected the home");
        };
        assert_eq!(&environment.into_keys().collect::<Vec<_>>(), known);

        let providers: BTreeSet<_> = all.iter().copied().collect();
        let ServerResponse::DeviceOperation {
            reply: DeviceReply::Accounts(snapshot),
        } = read_by(
            protocol,
            device(DeviceReply::Accounts(
                serde_json::to_value(AccountSnapshot {
                    registry: Default::default(),
                    homes: None,
                    system_homes: all
                        .iter()
                        .map(|provider| (*provider, "/home/person".into()))
                        .collect(),
                    entries: Default::default(),
                    cache_keys: Default::default(),
                    catalogs: Default::default(),
                    account_catalogs: Default::default(),
                    installed: by_provider(&all),
                    antigravity_bypass_accounts: Default::default(),
                    supports_antigravity_resume_policy: true,
                    new_agents: None,
                    signed_out: providers.clone(),
                    turned_off: providers.clone(),
                    proven: providers,
                })
                .unwrap(),
            )),
        )
        else {
            panic!("expected the accounts");
        };
        let snapshot: AccountSnapshot = serde_json::from_value(snapshot).unwrap();
        assert_eq!(snapshot.installed, by_provider(known));
        assert_eq!(
            &snapshot.system_homes.into_keys().collect::<Vec<_>>(),
            known
        );
        for set in [snapshot.signed_out, snapshot.turned_off, snapshot.proven] {
            assert_eq!(&set.into_iter().collect::<Vec<_>>(), known);
        }

        let ServerResponse::ProviderStatus(statuses) = read_by(
            protocol,
            ServerResponse::ProviderStatus(
                all.iter()
                    .map(|provider| ProviderStatus {
                        provider: *provider,
                        executable: None,
                        resolved_executable: None,
                        version: None,
                        install_method: ProviderInstallMethod::Missing,
                        last_checked_at: None,
                        last_result: None,
                        error: None,
                    })
                    .collect(),
            ),
        ) else {
            panic!("expected the installations");
        };
        assert_eq!(
            &statuses
                .into_iter()
                .map(|status| status.provider)
                .collect::<Vec<_>>(),
            known
        );

        let ServerResponse::Agent(AgentReply::Listed(agents)) = read_by(
            protocol,
            ServerResponse::Agent(AgentReply::Listed(
                all.iter()
                    .map(|provider| Summary {
                        agent: agent(*provider),
                        run: crate::model::RunId::new(),
                        state: State::Running,
                    })
                    .collect(),
            )),
        ) else {
            panic!("expected the agents");
        };
        assert_eq!(
            &agents
                .into_iter()
                .map(|listed| listed.agent.spec.provider)
                .collect::<Vec<_>>(),
            known
        );

        let ServerResponse::ChatCapacity { capacity, .. } = read_by(
            protocol,
            ServerResponse::ChatCapacity {
                capacity: ChatCapacity {
                    used: count,
                    resident: count,
                    spawning: 0,
                    limit: 16,
                    residents: all
                        .iter()
                        .map(|provider| ChatCapacityResident {
                            chat_id: TerminalId::new(),
                            provider: *provider,
                            status: "idle".into(),
                            release_blocked: None,
                        })
                        .collect(),
                    omitted_residents: 0,
                },
                persistence_warning: None,
            },
        ) else {
            panic!("expected the capacity");
        };
        // The counts still say how many there are.
        assert_eq!(capacity.resident, count);
        assert_eq!(
            capacity.omitted_residents,
            count - u32::try_from(known.len()).unwrap()
        );
        assert_eq!(
            &capacity
                .residents
                .into_iter()
                .map(|resident| resident.provider)
                .collect::<Vec<_>>(),
            known
        );

        // The sidebar: a project's other conversations stay where they were.
        let model = WorkspaceModel {
            views: vec![View {
                scope: Scope::Channel(ChannelId::new()),
                revision: 4,
                panes: all
                    .iter()
                    .map(|provider| Pane {
                        id: CardId::new(),
                        title: provider.label().into(),
                        user_title: None,
                        agent_title: None,
                        pending_terminal_start: false,
                        width_fraction: 0.5,
                        kind: CardKind::Chat(chat(*provider)),
                        scope: None,
                    })
                    .collect(),
                retired: Vec::new(),
                chat_pane_successions: Vec::new(),
            }],
            agents: all.iter().map(|provider| agent(*provider)).collect(),
            ..WorkspaceModel::default()
        };
        let ServerResponse::WorkspaceModel { model } =
            read_by(protocol, ServerResponse::WorkspaceModel { model })
        else {
            panic!("expected the workspace");
        };
        assert_eq!(
            &model
                .agents
                .iter()
                .map(|agent| agent.spec.provider)
                .collect::<Vec<_>>(),
            known
        );
        assert_eq!(model.views[0].revision, 4);
        assert_eq!(
            model.views[0]
                .panes
                .iter()
                .map(|pane| pane.title.as_str())
                .collect::<Vec<_>>(),
            known
                .iter()
                .map(|provider| provider.label())
                .collect::<Vec<_>>()
        );
    }
}

#[test]
fn older_cli_peers_do_not_register_or_receive_mobile_bridge_presence() {
    use crate::terminal::ipc::{MobileBridgeEndpoints, MobileWatch};

    let peer = older_client(CANDIDATE_LINE_PROTOCOL).unwrap();
    let endpoints = MobileBridgeEndpoints {
        from: std::net::Ipv4Addr::LOCALHOST.into(),
        to: std::net::Ipv4Addr::LOCALHOST.into(),
    };
    for request in [
        ClientRequest::RegisterMobileBridge(endpoints),
        ClientRequest::ReadMobileBridges {
            include_endpoints: false,
        },
        ClientRequest::WatchMobile {
            topic: MobileWatch::BridgePresence,
        },
    ] {
        assert!(!peer.admits_request(&request));
    }
    for message in [
        ServerMessage::MobileChanged {
            topic: MobileWatch::BridgePresence,
        },
        ServerMessage::Response {
            response: ServerResponse::MobileBridges {
                count: 0,
                endpoints: vec![],
            },
        },
    ] {
        assert!(!peer.admits_message(&message));
    }
}

#[test]
fn expanded_work_counts_require_a_matching_client_before_reading_or_pinning() {
    use crate::work::{Board, Request, Response, Scope};
    let client = older_client(CANDIDATE_LINE_PROTOCOL).unwrap();
    let current = OlderClient {
        protocol: WORK_CHECK_COUNTS,
        ..client
    };
    for request in [
        ClientRequest::WatchWork,
        ClientRequest::Work(Request::Board {
            scope: Scope::All,
            fresh: false,
        }),
        ClientRequest::Work(Request::Pin {
            scope: Scope::All,
            item: "branch".into(),
            column: None,
        }),
    ] {
        assert!(!client.admits_request(&request));
        assert!(current.admits_request(&request));
    }
    for request in [
        ClientRequest::Work(Request::RemovalPlan {
            scope: Scope::All,
            item: "branch".into(),
            fetch: false,
        }),
        ClientRequest::Work(Request::Snapshots { scope: Scope::All }),
    ] {
        assert!(client.admits_request(&request));
    }
    let board = Board {
        generated_at_unix_ms: 0,
        stale_after_days: 7,
        projects: Vec::new(),
        items: Vec::new(),
        linear_unavailable: None,
    };
    for message in [
        ServerMessage::WorkBoard {
            revision: 1,
            board: Box::new(board.clone()),
        },
        ServerMessage::Response {
            response: ServerResponse::Work(Response::Board(board.clone())),
        },
        ServerMessage::Response {
            response: ServerResponse::Work(Response::Watching {
                revision: 1,
                board: Box::new(board),
            }),
        },
    ] {
        assert!(!client.admits_message(&message));
        assert!(current.admits_message(&message));
    }
    assert!(!client.admits_message(&ServerMessage::Response {
        response: ServerResponse::Work(Response::Pinned(Box::new(crate::work::Item {
            project: "/repo".into(),
            project_name: "repo".into(),
            key: crate::work::ItemKey::Branch("branch".into()),
            branch: None,
            worktree: None,
            head: None,
            comparison: None,
            dirty: None,
            pull_request: None,
            linear: None,
            sessions: Vec::new(),
            last_activity: None,
            error: None,
            column: crate::work::Column::InProgress,
            derived: crate::work::Column::InProgress,
            pinned: false,
            head_comparison: None,
            subject: None,
            summary: None,
            size: None,
        }))),
    }));
}

#[test]
fn an_automation_reply_holding_a_firing_is_refused_before_it_changed() {
    use crate::automations::{HistoryPage, Response};

    let client = older_client(CANDIDATE_LINE_PROTOCOL).unwrap();
    let reply = |response| ServerMessage::Response {
        response: ServerResponse::Automation(response),
    };
    let history = || {
        Response::History(HistoryPage {
            firings: Vec::new(),
            next: None,
        })
    };
    assert!(!client.admits_message(&reply(history())));
    assert!(client.admits_message(&reply(Response::Listed(Vec::new()))));
    assert!(client.admits_message(&reply(Response::Removed)));
    assert!(client.admits_message(&reply(Response::Proposals(Vec::new()))));
    let changed = OlderClient {
        protocol: FIRING_WITH_SKIPPED_OCCURRENCES,
        ..client
    };
    assert!(changed.admits_message(&reply(history())));
}

#[test]
fn a_request_answered_with_a_firing_is_turned_away_before_it_changed() {
    use crate::{agent_execution::Authority, automations::Request};
    use uuid::Uuid;

    let client = older_client(CANDIDATE_LINE_PROTOCOL).unwrap();
    let asking = |operation| ClientRequest::Automation {
        authority: Authority::default(),
        operation,
    };
    assert!(!client.admits_request(&asking(Request::RunNow {
        id: Uuid::nil(),
        execution_revision: 0,
        request: Uuid::nil(),
        confirmed: true,
        shown_command: None,
        external: None,
    })));
    assert!(!client.admits_request(&asking(Request::History {
        id: None,
        before: None,
        limit: 1,
    })));
    assert!(!client.admits_request(&asking(Request::ShowFiring { id: Uuid::nil() })));
    assert!(!client.admits_request(&asking(Request::ShowRun {
        run: crate::model::RunId::new(),
    })));
    assert!(client.admits_request(&asking(Request::Cancel {
        id: Uuid::nil(),
        firing: Uuid::nil(),
    })));
    let changed = OlderClient {
        protocol: FIRING_WITH_SKIPPED_OCCURRENCES,
        ..client
    };
    assert!(changed.admits_request(&asking(Request::ShowFiring { id: Uuid::nil() })));
}

#[test]
fn model_edges_are_neither_watched_nor_sent_before_they_carried_effects() {
    let client = older_client(CANDIDATE_LINE_PROTOCOL).unwrap();
    let edge = ServerMessage::WorkspaceModelEdited {
        sequence: 1,
        edit: crate::workspace_model::ModelEdit::AgentsChanged,
        effects: Default::default(),
    };
    // Its index predates the older protocol; its shape does not.
    assert!(variant_index(&edge).unwrap() < client.server_messages);
    assert!(!client.admits_request(&ClientRequest::WatchWorkspaceModel));
    assert!(!client.admits_message(&edge));
    assert!(client.admits_request(&ClientRequest::ReadWorkspaceModel));
    assert!(client.admits_request(&ClientRequest::EditWorkspaceModel {
        edit: crate::workspace_model::ModelEdit::AgentsChanged,
    }));
    assert!(client.admits_message(&ServerMessage::Response {
        response: ServerResponse::WorkspaceModel {
            model: Default::default(),
        },
    }));
    // The legacy read and edit contract stays available, but none of the
    // new subscriber-only requests or replies may reach a carried CLI.
    let scope = crate::workspace_model::views::Scope::Channel(crate::model::ChannelId::new());
    assert!(!client.admits_request(&ClientRequest::ReadWorkspaceView { scope }));
    assert!(!client.admits_request(&ClientRequest::ReadWorkspaceSnapshot));
    assert!(
        !client.admits_request(&ClientRequest::ReadWorkspaceMetadata {
            query: crate::workspace_model::metadata::Query::Identity
        })
    );
    assert!(!client.admits_request(&ClientRequest::ApplyWorkspaceEdit {
        edit: crate::workspace_model::ModelEdit::AgentsChanged,
    }));
    for response in [
        ServerResponse::WorkspaceSnapshot {
            model: Default::default(),
            closed: Vec::new(),
        },
        ServerResponse::WorkspaceView {
            view: None,
            sequence: 0,
        },
        ServerResponse::WorkspaceEdit(crate::workspace_model::delta::EditReceipt {
            identity: uuid::Uuid::new_v4(),
            sequence: 0,
            effects: Default::default(),
        }),
    ] {
        assert!(!client.admits_message(&ServerMessage::Response { response }));
    }
    let changed = OlderClient {
        protocol: MODEL_EDGES_WITH_EFFECTS,
        ..client
    };
    assert!(changed.admits_request(&ClientRequest::WatchWorkspaceModel));
    assert!(changed.admits_message(&edge));
}

#[test]
fn an_agent_reply_after_the_older_protocol_is_refused() {
    use crate::agent_execution::{
        Authority, Operation, Reply,
        directory::{Directory, Members, Scope, Sessions},
    };
    let client = older_client(CANDIDATE_LINE_PROTOCOL).unwrap();
    let reply = |reply| ServerMessage::Response {
        response: ServerResponse::Agent(reply),
    };
    assert!(client.admits_message(&reply(Reply::Directory(Directory {
        caller: None,
        scope: Scope::All,
        sessions: Vec::new(),
    }))));
    assert!(client.admits_message(&reply(Reply::InboxAcknowledged)));
    assert!(!client.admits_request(&ClientRequest::Agent {
        authority: Authority::default(),
        operation: Operation::Compact("1234".into()),
    }));
    assert!(!client.admits_message(&reply(Reply::Members(Members {
        channel: crate::model::ChannelId::new(),
        caller: None,
        sessions: Vec::new(),
    }))));
    // A carried CLI lists sessions with the read it knows, which reports
    // no usage limit or account.
    assert!(!client.admits_message(&reply(Reply::Sessions(Sessions {
        caller: None,
        scope: Scope::All,
        sessions: Vec::new(),
    }))));
}

#[test]
fn variants_after_the_older_protocols_are_refused_or_withheld() {
    let detached = variant_index(&ServerResponse::Detached).unwrap();
    let list = variant_index(&ClientRequest::List).unwrap();
    let client = OlderClient {
        protocol: 1,
        proven_at: PROTOCOL_VERSION,
        client_requests: list,
        server_messages: 1,
        server_responses: detached,
        work_responses: u32::MAX,
        agent_replies: u32::MAX,
        device_replies: u32::MAX,
        automation_responses: u32::MAX,
    };
    assert!(!client.admits_request(&ClientRequest::List));
    assert!(client.admits_request(&ClientRequest::Connect {
        expected_host: None,
        resume: Vec::new(),
    }));
    assert!(!client.admits_message(&ServerMessage::Response {
        response: ServerResponse::Detached,
    }));
    let earlier = OlderClient {
        server_responses: detached + 1,
        ..client
    };
    assert!(earlier.admits_message(&ServerMessage::Response {
        response: ServerResponse::Detached,
    }));
    assert!(!earlier.admits_message(&ServerMessage::Error(earlier.refusal())));
    let shutdown = ClientRequest::ShutdownV1 {
        version: crate::terminal_ipc::SHUTDOWN_VERSION,
        operation: crate::terminal_ipc::ShutdownOperation::Preflight,
    };
    let every_request = OlderClient {
        client_requests: u32::MAX,
        ..client
    };
    assert!(every_request.admits_request(&ClientRequest::List));
    assert!(!every_request.admits_request(&shutdown));
    let refusal = client.refusal();
    assert_eq!(refusal.code, ProtocolErrorCode::UnsupportedVersion);
    assert!(!refusal.retryable);
    assert!(refusal.message.contains(&PROTOCOL_VERSION.to_string()));
}

#[test]
fn named_frames_cannot_be_admitted_as_baseline_requests() {
    use crate::terminal_ipc::{ClientEnvelope, capabilities::Capability, named::NamedEnvelope};

    let envelope = NamedEnvelope::new(
        PROTOCOL_VERSION,
        1,
        crate::model::HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        },
        Capability::WorkspaceSequenceNamed,
        (),
    )
    .unwrap();
    let bytes = postcard::to_stdvec(&envelope.wire()).unwrap();
    if let Ok(legacy) = postcard::from_bytes::<ClientEnvelope>(&bytes) {
        assert_eq!(legacy.version, 0);
        assert_ne!(legacy.version, PROTOCOL_VERSION);
        assert!(older_client(legacy.version).is_none());
    }
}
