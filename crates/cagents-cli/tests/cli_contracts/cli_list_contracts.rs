#![cfg(target_os = "linux")]
//! Real CLI formatting against bounded private framed peers, without providers.
use cagents::{
    account::info::Report,
    agent::Provider,
    agent_execution::{self, Agent, Operation, Origin, Placement, Spec, State, Surface, Target},
    automations, commands, device_service,
    model::{BootId, ChannelId, HostIncarnation, HostSessionId, HostSessionProof},
    process::{CancellationToken, CommandSpec, ProcessExecutor, SystemProcessExecutor},
    terminal::ipc::{
        ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
        ServerResponse, read_frame, write_frame,
    },
    workspace_model::{ModelChannel, ModelProject, WorkspaceModel, metadata},
};
use std::{
    fs, io,
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::Path,
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

const ACCOUNT_DETAIL_SENTINEL: &str = "fixture-account-detail-must-stay-out-of-listings-4f58c12e";

#[derive(Clone, Copy, Debug)]
enum Listing {
    Accounts,
    Agents,
    Channels,
    Automations,
    AutomationProposals,
    History,
    Terminals,
    TerminalShow,
    Sessions,
    /// An ordinary automation's session beside the built-in Permission
    /// reviewer's, read with the daemon widening the scope.
    AutomationSessions,
    /// Sessions on accounts with and without labels, some alike.
    AccountSessions,
    /// A busy machine's sessions, read outside every open project.
    LargeSessions,
    Compact,
    Work,
    Projects,
    Commands,
    CommandHistory,
    CommandProposals,
}

/// One of what a saved command listing asks for, or none.
fn saved_commands(operation: commands::Request, populated: bool) -> commands::Response {
    use commands::{Request, Response};
    let lineage = agent_execution::Lineage("00000000-0000-4000-8000-000000000001".parse().unwrap());
    match operation {
        Request::List { .. } => Response::Listed(
            populated
                .then(|| commands::Summary {
                    id: Uuid::from_u128(1),
                    revision: 1,
                    name: "Fixture command".into(),
                    description: String::new(),
                    accepts: commands::Accepts::PullRequest,
                    input_label: None,
                    providers: vec![Provider::Claude],
                    created_by: commands::CreatedBy::Agent {
                        lineage,
                        name: "Fixture agent".into(),
                    },
                    updated_at: 1,
                    last_run_at: None,
                })
                .into_iter()
                .collect(),
        ),
        Request::History { command, .. } => Response::History(
            populated
                .then(|| commands::RunSummary {
                    id: Uuid::from_u128(2).into(),
                    agent: Uuid::from_u128(3).into(),
                    provenance: commands::CommandRun {
                        command,
                        revision: 1,
                        hook: None,
                        cause_chain: Default::default(),
                    },
                    origin: Origin::User,
                    subject: None,
                    input: Some("Fixture input".into()),
                    project: "/fixture/.git".into(),
                    session: commands::Session::Foreground,
                    routing: None,
                    accepted_ms: 1,
                    state: State::Succeeded,
                    waits: None,
                    slots: None,
                    unlisted: None,
                })
                .into_iter()
                .collect(),
        ),
        Request::Proposals { .. } => Response::Proposals(
            populated
                .then(|| commands::ProposalSummary {
                    id: Uuid::from_u128(4),
                    revision: 1,
                    owner: lineage,
                    change: commands::Change::Create,
                    name: "Fixture proposal".into(),
                    state: commands::ProposalState::Pending,
                })
                .into_iter()
                .collect(),
        ),
        operation => panic!("Unexpected command operation {operation:?}"),
    }
}

impl Listing {
    fn arguments(self) -> &'static [&'static str] {
        match self {
            Self::Accounts => &["account", "list"],
            Self::Agents => &["agent", "list"],
            Self::Channels => &["channel", "list"],
            Self::Automations => &["automation", "list"],
            Self::AutomationProposals => &["automation", "proposals"],
            Self::History => &["automation", "history"],
            Self::Terminals => &["terminal", "list"],
            Self::TerminalShow => &["terminal", "show", "00000000-0000-4000-8000-000000000001"],
            Self::Sessions
            | Self::AutomationSessions
            | Self::AccountSessions
            | Self::LargeSessions => &["sessions"],
            Self::Compact => &["compact", "fixture", "--wait"],
            // The noun alone lists, as `work ls` does.
            Self::Work => &["work"],
            Self::Projects => &["project", "list"],
            Self::Commands => &["command", "list"],
            Self::CommandHistory => &["command", "history", "00000000-0000-0000-0000-000000000001"],
            Self::CommandProposals => &["command", "proposals"],
        }
    }

    fn reply(self, request: ClientRequest, populated: bool) -> ServerResponse {
        match (self, request) {
            (Self::Compact, ClientRequest::Agent { operation, .. }) => {
                use agent_execution::{Compaction, CompactionState, Reply, TrackedCompaction};
                let receipt = Uuid::from_u128(42);
                let state = match operation {
                    Operation::CompactTracked(target) => {
                        assert_eq!(target, "fixture");
                        CompactionState::Queued
                    }
                    Operation::CompactionStatus(request) => {
                        assert_eq!(request, receipt);
                        CompactionState::Completed
                    }
                    _ => panic!("Unexpected compaction operation {operation:?}"),
                };
                ServerResponse::Agent(Reply::TrackedCompaction(TrackedCompaction {
                    request: Some(receipt),
                    compaction: Compaction {
                        session: "00000000-0000-4000-8000-000000000001".parse().unwrap(),
                        state,
                    },
                }))
            }
            (
                Self::Sessions
                | Self::AutomationSessions
                | Self::AccountSessions
                | Self::LargeSessions,
                ClientRequest::Agent { operation, .. },
            ) => {
                let (scope, annotated) = match operation {
                    Operation::SessionsWithPlacement(scope) => (scope, true),
                    Operation::Context {
                        scope,
                        standing: true,
                    } => (scope, false),
                    operation => panic!("Unexpected sessions operation {operation:?}"),
                };
                assert!(
                    matches!(&scope, agent_execution::directory::Scope::Containing(path) if path.is_absolute())
                        || matches!(self, Self::Sessions | Self::AutomationSessions)
                            && scope == agent_execution::directory::Scope::All
                );
                let mut sessions = if matches!(self, Self::AccountSessions) {
                    account_sessions()
                } else if matches!(self, Self::LargeSessions) {
                    large_sessions()
                } else if populated {
                    let id = "00000000-0000-4000-8000-000000000001".parse().unwrap();
                    vec![agent_execution::directory::Member {
                        session: agent_execution::directory::Entry {
                            id,
                            surface: agent_execution::directory::Surface::Chat,
                            provider: Some(Provider::Claude),
                            title: Some("Fixture session".into()),
                            channel: None,
                            view_scope: None,
                            channel_repository: None,
                            lineage_channel: None,
                            state: cagents::agent::ActivityState::Working,
                            directory: Some("/fixture".into()),
                            worktree: Some("/fixture".into()),
                            project: Some("/fixture/.git".into()),
                            project_name: Some("Fixture".into()),
                            delegation: None,
                            relation: agent_execution::directory::Relation::Peer,
                            lineage: agent_execution::Lineage(id),
                        },
                        exited: false,
                        failure: None,
                        active_at: None,
                        limit: None,
                        account: None,
                        cache: None,
                        context: Some(agent_execution::directory::ContextUsage {
                            tokens: 42_000,
                            budget: Some(168_000),
                        }),
                        request: None,
                        background: None,
                        standing: None,
                    }]
                } else {
                    vec![]
                };
                if matches!(self, Self::AutomationSessions)
                    && let Some(ordinary) = sessions.first_mut()
                {
                    use agent_execution::directory::{Delegation, Owner};
                    let delegation = |number, owner| Delegation {
                        agent: Uuid::from_u128(number).into(),
                        owner: Owner::Automation(owner),
                        run: None,
                        run_state: None,
                    };
                    ordinary.session.delegation = Some(delegation(2, Uuid::from_u128(4)));
                    let mut reviewer = ordinary.clone();
                    reviewer.session.id = "00000000-0000-4000-8000-000000000003".parse().unwrap();
                    reviewer.session.lineage = agent_execution::Lineage(reviewer.session.id);
                    reviewer.session.title = Some("Permission reviewer".into());
                    reviewer.session.delegation = Some(delegation(
                        5,
                        cagents::automations::builtin::PERMISSION_REVIEWER_ID,
                    ));
                    reviewer.active_at = Some(1_000);
                    sessions.push(reviewer);
                }
                let sessions = agent_execution::directory::Sessions {
                    caller: None,
                    scope: agent_execution::directory::Scope::All,
                    sessions,
                };
                let context = agent_execution::directory::Context {
                    sessions,
                    lineage_channel: None,
                };
                if annotated {
                    // A busy machine shows its sessions in panes.
                    let unshown = !matches!(self, Self::LargeSessions);
                    let placement = context
                        .sessions
                        .sessions
                        .iter()
                        .filter(|_| unshown)
                        .map(|member| {
                            (
                                member.session.id,
                                agent_execution::directory::PanePlacement::Unshown,
                            )
                        })
                        .collect();
                    ServerResponse::Agent(agent_execution::Reply::SessionsWithPlacement(
                        agent_execution::directory::SessionsWithPlacement { context, placement },
                    ))
                } else {
                    ServerResponse::Agent(agent_execution::Reply::Context(context))
                }
            }
            (
                Self::Accounts,
                ClientRequest::Agent {
                    operation: Operation::AccountInfo(query),
                    ..
                },
            ) => {
                assert!(!query.refresh);
                assert_eq!(query.provider, None);
                let accounts = if populated {
                    vec![serde_json::from_value(serde_json::json!({
                        "id": "claude/system", "provider": "Claude", "label": "Fixture account",
                        "registered_identity": null, "observed_identity": null, "identity_conflict": false,
                        "selected_by_caller": true, "default_for_new_chats": true, "archived": false,
                        "usage": null, "remaining": [], "credits": null,
                        "credits_remaining_fraction": null, "credits_remaining": null,
                        "age_ms": null, "stale": true, "detail": ACCOUNT_DETAIL_SENTINEL
                    })).unwrap()]
                } else {
                    vec![]
                };
                ServerResponse::Agent(agent_execution::Reply::AccountInfo(Report {
                    sampled_at: 123,
                    caller: None,
                    accounts,
                    diagnostics: vec![],
                }))
            }
            // The agent's own session, whose run left a command going.
            (
                Self::Agents,
                ClientRequest::Agent {
                    operation: Operation::Sessions(scope),
                    ..
                },
            ) => {
                use agent_execution::directory::{Delegation, Owner, Relation};
                use cagents::agent::background::{Background, Task, Tasks};
                let id = "00000000-0000-4000-8000-000000000003".parse().unwrap();
                ServerResponse::Agent(agent_execution::Reply::Sessions(
                    agent_execution::directory::Sessions {
                        caller: None,
                        scope,
                        sessions: vec![agent_execution::directory::Member {
                            session: agent_execution::directory::Entry {
                                id,
                                surface: agent_execution::directory::Surface::Chat,
                                provider: Some(Provider::Claude),
                                title: None,
                                channel: None,
                                view_scope: None,
                                channel_repository: None,
                                lineage_channel: None,
                                state: cagents::agent::ActivityState::LeftRunning,
                                directory: Some("/fixture".into()),
                                worktree: Some("/fixture".into()),
                                project: Some("/fixture/.git".into()),
                                project_name: Some("Fixture".into()),
                                delegation: Some(Delegation {
                                    agent: "abcdef00-0000-4000-8000-000000000001".parse().unwrap(),
                                    owner: Owner::User,
                                    run: None,
                                    run_state: None,
                                }),
                                relation: Relation::Child,
                                lineage: agent_execution::Lineage(id),
                            },
                            exited: false,
                            failure: None,
                            active_at: None,
                            limit: None,
                            account: None,
                            cache: None,
                            context: None,
                            request: None,
                            background: Some(Background {
                                tasks: Tasks::new([Task::new(None, "npm run dev", true)]),
                                ..Default::default()
                            }),
                            standing: None,
                        }],
                    },
                ))
            }
            (
                Self::Agents,
                ClientRequest::Agent {
                    operation: Operation::List,
                    ..
                },
            ) => {
                let entries = if populated {
                    vec![agent_execution::Summary {
                        agent: Agent {
                            id: "abcdef00-0000-4000-8000-000000000001".parse().unwrap(),
                            name: Some("Fixture reviewer".into()),
                            origin: Origin::User,
                            spec: Spec {
                                provider: Provider::Claude,
                                account: None,
                                target: Target {
                                    repository: "/fixture/.git".into(),
                                    directory: "/fixture".into(),
                                    placement: None,
                                },
                                surface: Surface::Chat,
                                model: None,
                                permission_mode: None,
                                reasoning_effort: None,
                            },
                            placement: Placement::Channel(ChannelId::new()),
                            session: None,
                            // The daemon's record holds the console's whole
                            // recipe, environment included.
                            console: Some(
                                cagents::terminal::ipc::TerminalDescriptor::relaunchable(
                                    "00000000-0000-4000-8000-000000000002".parse().unwrap(),
                                    cagents::model::LaunchRecipe {
                                        program: "/fixture/cagents".into(),
                                        arguments: vec!["agent".into(), "console".into()],
                                        working_directory: "/fixture".into(),
                                        environment: std::collections::BTreeMap::from([(
                                            "PROVIDER_TOKEN".into(),
                                            ENVIRONMENT_SENTINEL.into(),
                                        )]),
                                        unset_environment: Default::default(),
                                    },
                                    None,
                                )
                                .session,
                            ),
                            created_ms: 0,
                            closed: false,
                        },
                        run: "12345678-0000-4000-8000-000000000001".parse().unwrap(),
                        state: State::Waiting,
                    }]
                } else {
                    vec![]
                };
                ServerResponse::Agent(agent_execution::Reply::Listed(entries))
            }
            (Self::Projects, ClientRequest::ReadWorkspaceModel) => ServerResponse::WorkspaceModel {
                model: WorkspaceModel {
                    identity: Uuid::new_v4(),
                    projects: populated
                        .then(|| ModelProject {
                            repository: "/fixture/.git".into(),
                            name: "Fixture project".into(),
                            kind: Default::default(),
                            ordinal: 1,
                        })
                        .into_iter()
                        .collect(),
                    ..Default::default()
                },
            },
            (
                Self::Commands | Self::CommandHistory | Self::CommandProposals,
                ClientRequest::Command { operation, .. },
            ) => ServerResponse::Command(saved_commands(operation, populated)),
            (Self::Channels, ClientRequest::ReadWorkspaceModel) => {
                let channels = if populated {
                    vec![ModelChannel {
                        id: ChannelId::new(),
                        repository: "/fixture/.git".into(),
                        title: "Fixture channel".into(),
                        title_source: Default::default(),
                        ordinal: 1,
                        checkout: None,
                        internal: false,
                        agent_title: None,
                    }]
                } else {
                    vec![]
                };
                ServerResponse::WorkspaceModel {
                    model: WorkspaceModel {
                        identity: Uuid::new_v4(),
                        channels,
                        ..Default::default()
                    },
                }
            }
            (
                Self::Automations,
                ClientRequest::Automation {
                    operation: automations::Request::List { .. },
                    ..
                },
            ) => {
                let entries = if populated {
                    vec![automations::Summary {
                        id: Uuid::from_u128(1),
                        revision: 1,
                        name: "Fixture schedule".into(),
                        provider: Provider::Claude,
                        directory: "/fixture".into(),
                        enabled: true,
                        next: None,
                        active_firing: None,
                        last_state: None,
                        waiting: None,
                        blocked: None,
                        paused_because: None,
                        failed_because: None,
                        trigger_notes: Vec::new(),
                        visibility: automations::Visibility::Headless,
                        event: None,
                        command: None,
                        builtin: None,
                        pinned: false,
                        project_agnostic: false,
                        trigger_label: None,
                        trigger_count: 0,
                        other_triggers: Vec::new(),
                        own_channel: false,
                        runs_by_hand: None,
                        channel: None,
                        reuse_agent: None,
                    }]
                } else {
                    vec![]
                };
                ServerResponse::Automation(automations::Response::Listed(entries))
            }
            (
                Self::AutomationProposals,
                ClientRequest::ReadWorkspaceMetadata {
                    query: metadata::Query::Projects,
                },
            ) => ServerResponse::WorkspaceMetadata(metadata::Reply::Projects {
                identity: Uuid::nil(),
                projects: populated
                    .then(|| ModelProject {
                        repository: "/fixture/.git".into(),
                        name: "Fixture project".into(),
                        kind: Default::default(),
                        ordinal: 1,
                    })
                    .into_iter()
                    .collect(),
            }),
            // None of the bots has a folder to itself, with requests of its own.
            (
                Self::AutomationProposals,
                ClientRequest::Automation {
                    operation: automations::Request::List { .. },
                    ..
                },
            ) => ServerResponse::Automation(automations::Response::Listed(vec![])),
            (
                Self::AutomationProposals,
                ClientRequest::Automation {
                    operation:
                        automations::Request::PendingProposals {
                            repository,
                            after: None,
                            ..
                        },
                    ..
                },
            ) => ServerResponse::Automation(automations::Response::Proposals(vec![
                automations::ProposalSummary {
                    id: Uuid::from_u128(4),
                    revision: 1,
                    repository,
                    name: "Fixture request".into(),
                    changes: None,
                },
            ])),
            (
                Self::History,
                ClientRequest::Automation {
                    operation: automations::Request::History { .. },
                    ..
                },
            ) => {
                let firings = if populated {
                    vec![automations::Firing {
                        id: Uuid::from_u128(1),
                        automation: Uuid::from_u128(2),
                        name: "Fixture history".into(),
                        revision: 1,
                        trigger: automations::Trigger::Manual {
                            request: Uuid::from_u128(3),
                        },
                        state: automations::FiringState::Skipped,
                        release_pending: false,
                        cancel_requested: false,
                        created_ms: 0,
                        started_ms: None,
                        finished_ms: Some(1),
                        agent: None,
                        run: None,
                        skip: Some(automations::SkipReason::Capacity),
                        diagnostic: None,
                        skipped_occurrences: None,
                        account: None,
                        said: None,
                        stopped_by: None,
                        command: None,
                        agreed_command: None,
                        trigger_source: None,
                        trigger_id: None,
                    }]
                } else {
                    vec![]
                };
                ServerResponse::Automation(automations::Response::History(
                    automations::HistoryPage {
                        firings,
                        next: None,
                    },
                ))
            }
            (Self::Terminals | Self::TerminalShow, ClientRequest::ListPage { after: None }) => {
                let terminals = if populated {
                    let mut terminal = cagents::terminal::ipc::TerminalDescriptor::relaunchable(
                        "00000000-0000-4000-8000-000000000001".parse().unwrap(),
                        cagents::model::LaunchRecipe {
                            program: "/bin/sh".into(),
                            arguments: vec!["-l".into()],
                            working_directory: "/fixture".into(),
                            environment: std::collections::BTreeMap::from([(
                                "FIXTURE_VALUE".into(),
                                "show only".into(),
                            )]),
                            unset_environment: Default::default(),
                        },
                        None,
                    );
                    terminal.title = Some("Fixture terminal".into());
                    terminal.session.resume_hint = Some("fixture recovery metadata".into());
                    terminal.session.continuity =
                        cagents::model::TerminalContinuity::DetachedSameBoot {
                            host_session_id: HostSessionId::new("list-peer"),
                            boot_id: BootId::new("private-boot"),
                            host_incarnation: HostIncarnation::new("private-incarnation"),
                        };
                    vec![terminal]
                } else {
                    vec![]
                };
                ServerResponse::ListedPage {
                    terminals,
                    complete: true,
                }
            }
            // The board is scoped to the open Git project containing the
            // current directory, which this fixture's projects do not.
            (
                Self::Work | Self::Agents,
                ClientRequest::ReadWorkspaceMetadata {
                    query: cagents::workspace_model::metadata::Query::Projects,
                },
            ) => ServerResponse::WorkspaceMetadata(
                cagents::workspace_model::metadata::Reply::Projects {
                    identity: Uuid::from_u128(1),
                    projects: vec![cagents::workspace_model::ModelProject {
                        repository: "/fixture/.git".into(),
                        name: "Fixture".into(),
                        kind: cagents::model::ProjectKind::Git,
                        ordinal: 0,
                    }],
                },
            ),
            (
                Self::Work,
                ClientRequest::Work(cagents::work::Request::Board {
                    scope: cagents::work::Scope::All,
                    fresh: false,
                }),
            ) => {
                let items = if populated {
                    serde_json::json!([{
                        "project": "/fixture/.git",
                        "project_name": "Fixture",
                        "key": {"branch": "fixture/branch"},
                        "branch": "fixture/branch",
                        "worktree": {
                            "path": "/fixture/.worktrees/branch",
                            "primary": false,
                            "locked": false,
                            "created_at_unix_ms": null
                        },
                        "head": null,
                        "comparison": {"base": "origin/main", "ahead": 2, "behind": 0},
                        "dirty": {"paths": 0, "conflicted": 0, "newest_modified_at_unix_ms": null},
                        "pull_request": null,
                        "linear": null,
                        "sessions": [],
                        "last_activity": null,
                        "error": null,
                        "column": "in_progress",
                        "derived": "in_progress",
                        "pinned": false
                    }])
                } else {
                    serde_json::json!([])
                };
                let board = serde_json::from_value(serde_json::json!({
                    "generated_at_unix_ms": 0,
                    "stale_after_days": 7,
                    "projects": [{
                        "repository": "/fixture/.git",
                        "name": "Fixture",
                        "root": "/fixture",
                        "base": "origin/main",
                        "scanned_at_unix_ms": 0,
                        "scan_error": null,
                        "forge": "not_git_hub"
                    }],
                    "items": items,
                    "linear_unavailable": null
                }))
                .unwrap();
                ServerResponse::Work(cagents::work::Response::Board(board))
            }
            _ => panic!("CLI sent a request outside its expected read contract"),
        }
    }
}

fn output(listing: Listing, populated: bool, json: bool) -> String {
    output_with(listing, populated, json, &[])
}

/// [`output`], with `extra` arguments after the listing's own.
fn output_with(listing: Listing, populated: bool, json: bool, extra: &[&str]) -> String {
    let home = PrivateHome::new();
    let listener = home.listen();
    let selected_fields = extra
        .iter()
        .any(|arg| *arg == "--fields" || arg.starts_with("--fields="));
    let peer = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(8);
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("list-peer"),
            boot_id: BootId::new("private-boot"),
            host_incarnation: HostIncarnation::new("private-incarnation"),
        };
        for _ in 0..4 {
            let mut stream = accept(&listener, deadline);
            let connect: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
            assert!(matches!(connect.request, ClientRequest::Connect { .. }));
            write_frame(
                &mut stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(connect.request_id),
                    proof: proof.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof: proof.clone(),
                            resumed: vec![],
                        },
                    },
                },
            )
            .unwrap();
            // Existing-daemon readiness may connect and handshake before the
            // command itself. A probe must close without asking for effects.
            let Some(mut request) = read_frame::<ClientEnvelope>(&mut stream).unwrap() else {
                continue;
            };
            loop {
                assert_eq!(request.proof.as_ref(), Some(&proof));
                // A read that only chooses what a Work or request listing covers
                // precedes it on the same connection, a populated agent
                // listing follows with those that name its projects and say
                // what its agents left going, and a
                // populated session listing with the model, to mark a chat no
                // pane shows. A field selection does not need that metadata.
                let preliminary = match listing {
                    Listing::Work => {
                        matches!(request.request, ClientRequest::ReadWorkspaceMetadata { .. })
                    }
                    Listing::AutomationProposals => matches!(
                        request.request,
                        ClientRequest::ReadWorkspaceMetadata { .. }
                            | ClientRequest::Automation {
                                operation: automations::Request::List { .. },
                                ..
                            }
                    ),
                    Listing::Agents => {
                        populated
                            && matches!(
                                request.request,
                                ClientRequest::Agent {
                                    operation: Operation::List,
                                    ..
                                } | ClientRequest::ReadWorkspaceMetadata { .. }
                            )
                    }
                    Listing::Compact => matches!(
                        request.request,
                        ClientRequest::Agent {
                            operation: Operation::CompactTracked(_),
                            ..
                        }
                    ),
                    Listing::Sessions
                    | Listing::AutomationSessions
                    | Listing::AccountSessions
                    | Listing::LargeSessions => {
                        populated
                            && !selected_fields
                            && matches!(
                                request.request,
                                ClientRequest::Agent {
                                    operation: Operation::Context { .. },
                                    ..
                                }
                            )
                    }
                    _ => false,
                };
                let response = listing.reply(request.request, populated);
                write_frame(
                    &mut stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(request.request_id),
                        proof: proof.clone(),
                        message: ServerMessage::Response { response },
                    },
                )
                .unwrap();
                let next = read_frame::<ClientEnvelope>(&mut stream).unwrap();
                match next {
                    Some(next) if preliminary => request = next,
                    next => {
                        assert!(
                            next.is_none(),
                            "{listing:?} sent a request after its reply: {:?}",
                            next.map(|next| next.request)
                        );
                        return;
                    }
                }
            }
        }
        panic!("CLI never issued its expected metadata read");
    });
    let result = home.run(listing.arguments(), extra, json);
    peer.join().unwrap();
    result()
}

/// What `sessions` prints from a daemon that can list the sessions on linked
/// devices and has none linked, and whether it was asked for them.
fn output_with_no_device_linked(json: bool, extra: &[&str]) -> (String, bool) {
    use agent_execution::directory;
    use cagents::{
        device_trust::{Sessions, SessionsReply},
        terminal::ipc::{
            FrameCodec, MAX_FRAME_BYTES,
            capabilities::Capabilities,
            named::{
                Frame, NamedEnvelope, Operation as _, Recorded, SessionListing, SessionListingV2,
            },
        },
    };

    let home = PrivateHome::new();
    let listener = home.listen();
    let peer = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(8);
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("list-peer"),
            boot_id: BootId::new("private-boot"),
            host_incarnation: HostIncarnation::new("private-incarnation"),
        };
        for _ in 0..4 {
            let mut stream = accept(&listener, deadline);
            let connect: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
            assert!(matches!(connect.request, ClientRequest::Connect { .. }));
            let welcome = ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(connect.request_id),
                proof: proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: vec![],
                    },
                },
            };
            let offer = Capabilities::only(SessionListingV2::CAPABILITY).with(Sessions::CAPABILITY);
            write_frame(&mut stream, &offer.with_frame(welcome)).unwrap();
            let (mut listed, mut asked) = (false, false);
            while let Some(frame) = FrameCodec::new(MAX_FRAME_BYTES)
                .read_decoding(&mut stream, Frame::<ClientEnvelope>::decode)
                .unwrap()
            {
                let Frame::Named(request) = frame else {
                    panic!("this daemon offered the listing itself");
                };
                let respond = |stream: &mut _, reply: NamedEnvelope| {
                    write_frame(stream, &reply.wire()).unwrap();
                };
                let capability = request.capability().unwrap();
                if capability == SessionListingV2::CAPABILITY {
                    let SessionListingV2(SessionListing {
                        authority,
                        listed: directory::Listed::Scope(scope),
                        ..
                    }) = request.decode_payload().unwrap()
                    else {
                        panic!("no channel was named");
                    };
                    let baseline = ClientRequest::Agent {
                        authority,
                        operation: Operation::SessionsWithPlacement(scope),
                    };
                    let ServerResponse::Agent(agent_execution::Reply::SessionsWithPlacement(
                        sessions,
                    )) = Listing::Sessions.reply(baseline, true)
                    else {
                        unreachable!("the fixture answers in kind");
                    };
                    let reply: <SessionListingV2 as cagents::terminal::ipc::named::Operation>::Reply =
                        Recorded(directory::ListingWithAnswerers {
                            listing: directory::Listing::Sessions(sessions),
                            answerers_left_out: 0,
                        });
                    let reply = NamedEnvelope::new(
                        PROTOCOL_VERSION,
                        request.request_id,
                        proof.clone(),
                        capability,
                        reply,
                    );
                    respond(&mut stream, reply.unwrap());
                    listed = true;
                } else {
                    assert_eq!(capability, Sessions::CAPABILITY);
                    let Sessions::Elsewhere { .. } = request.decode_payload().unwrap() else {
                        panic!("the CLI relays no mail");
                    };
                    let reply = NamedEnvelope::new(
                        PROTOCOL_VERSION,
                        request.request_id,
                        proof.clone(),
                        capability,
                        SessionsReply::Elsewhere(Vec::new()),
                    );
                    respond(&mut stream, reply.unwrap());
                    asked = true;
                }
            }
            // A probe of the daemon asks for nothing.
            if listed {
                return asked;
            }
        }
        panic!("the CLI never listed the sessions");
    });
    let result = home.run(Listing::Sessions.arguments(), extra, json);
    let asked = peer.join().unwrap();
    (result(), asked)
}

/// A home and runtime directory of the CLI's own.
struct PrivateHome {
    root: tempfile::TempDir,
    runtime: std::path::PathBuf,
}

impl PrivateHome {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join("run");
        Self { root, runtime }
    }

    /// Listens where the CLI looks for its daemon.
    fn listen(&self) -> UnixListener {
        let service = self.runtime.join(cagents::instance::RUNTIME_SUBDIRECTORY);
        fs::create_dir_all(&service).unwrap();
        for directory in [&self.runtime, &service] {
            fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let listener =
            UnixListener::bind(service.join(cagents::terminal::ipc::SOCKET_FILE_NAME)).unwrap();
        listener.set_nonblocking(true).unwrap();
        listener
    }

    /// Runs the CLI, giving what it printed once its daemon is known to have
    /// been asked as expected.
    fn run(&self, arguments: &[&str], extra: &[&str], json: bool) -> impl FnOnce() -> String {
        let executable = Path::new(env!("CARGO_BIN_EXE_cagents"));
        let root = self.root.path();
        let mut command = CommandSpec::new(executable)
            .args(["--device", "local"])
            .args(arguments.iter().copied())
            .args(extra.iter().copied())
            .env("HOME", root)
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env_remove("COLUMNS")
            .timeout(Duration::from_secs(10))
            .output_limits(64 * 1024, 64 * 1024);
        if json {
            command = command.arg("--json");
        }
        let result = SystemProcessExecutor.execute(&command, &CancellationToken::new());
        move || {
            let result = result.unwrap().require_success(executable).unwrap();
            String::from_utf8(result.stdout).unwrap()
        }
    }
}

/// The CLI's next connection, which must come by `deadline`.
fn accept(listener: &UnixListener, deadline: Instant) -> UnixStream {
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(5))
            }
            Err(error) => panic!("bounded private accept: {error}"),
        }
    };
    let remaining = deadline.saturating_duration_since(Instant::now());
    assert!(!remaining.is_zero());
    let limit = Some(remaining.min(Duration::from_secs(3)));
    stream.set_read_timeout(limit).unwrap();
    stream.set_write_timeout(limit).unwrap();
    stream
}

#[derive(Clone, Copy)]
enum AcceptedWait {
    CodedError,
    Disconnect,
    DisconnectThenFinish,
    WrongStatus,
    Running,
    QueuedInterrupt,
}

fn accepted_wait_output(
    spawn: bool,
    supplied_key: Option<&str>,
    json: bool,
    behavior: AcceptedWait,
) -> (cagents::process::ProcessOutput, serde_json::Value) {
    use agent_execution::{Accepted, Reply, ResultSummary, Run};
    use cagents::terminal::ipc::{ProtocolError, ProtocolErrorCode};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let root = tempfile::tempdir().unwrap();
    let runtime = root.path().join("run");
    let service = runtime.join(cagents::instance::RUNTIME_SUBDIRECTORY);
    fs::create_dir_all(&service).unwrap();
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&service, fs::Permissions::from_mode(0o700)).unwrap();
    let listener =
        UnixListener::bind(service.join(cagents::terminal::ipc::SOCKET_FILE_NAME)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let agent_id = "abcdef00-0000-4000-8000-000000000001".parse().unwrap();
    let run_id = "12345678-0000-4000-8000-000000000001".parse().unwrap();
    let accepted = Accepted {
        agent: Agent {
            id: agent_id,
            name: Some("accepted-fixture".into()),
            origin: Origin::User,
            spec: Spec {
                provider: Provider::Claude,
                account: None,
                target: Target {
                    repository: root.path().join(".git"),
                    directory: root.path().into(),
                    placement: None,
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            },
            placement: Placement::Channel(ChannelId::new()),
            session: None,
            console: None,
            created_ms: 123,
            closed: false,
        },
        run: Run {
            id: run_id,
            agent: agent_id,
            state: State::Accepted,
            revision: 7,
            accepted_ms: 456,
            started_ms: None,
            finished_ms: None,
            provider_key: None,
            result: ResultSummary::default(),
        },
        created: supplied_key.is_none(),
    };
    let queued_interrupt = matches!(behavior, AcceptedWait::QueuedInterrupt);
    let done = Arc::new(AtomicBool::new(false));
    let peer_done = done.clone();
    let peer = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(8);
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("accepted-wait-peer"),
            boot_id: BootId::new("private-boot"),
            host_incarnation: HostIncarnation::new("private-incarnation"),
        };
        let mut submits = 0;
        let mut run_reads = 0;
        let mut receipt = None;
        loop {
            let mut stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if peer_done.load(Ordering::Acquire) {
                        assert_eq!(submits, 1, "post-accept failure must never resubmit");
                        assert_eq!(run_reads > 0, !queued_interrupt);
                        return receipt.expect("original acceptance");
                    }
                    assert!(Instant::now() < deadline, "bounded private accept");
                    thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(error) => panic!("private accept: {error}"),
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let connect: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
            assert!(matches!(connect.request, ClientRequest::Connect { .. }));
            let respond = |stream: &mut _, request_id, message| {
                write_frame(
                    stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(request_id),
                        proof: proof.clone(),
                        message,
                    },
                )
                .unwrap();
            };
            respond(
                &mut stream,
                connect.request_id,
                ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: vec![],
                    },
                },
            );
            while let Some(request) = read_frame::<ClientEnvelope>(&mut stream).unwrap() {
                assert_eq!(request.proof.as_ref(), Some(&proof));
                if matches!(&request.request, ClientRequest::ReadWorkspaceModel) {
                    respond(
                        &mut stream,
                        request.request_id,
                        ServerMessage::Response {
                            response: ServerResponse::WorkspaceModel {
                                model: WorkspaceModel {
                                    channels: vec![ModelChannel {
                                        id: accepted.agent.channel().unwrap(),
                                        repository: accepted.agent.spec.target.repository.clone(),
                                        title: "Fixture accepted agents".into(),
                                        title_source: Default::default(),
                                        ordinal: 0,
                                        checkout: None,
                                        internal: false,
                                        agent_title: None,
                                    }],
                                    ..Default::default()
                                },
                            },
                        },
                    );
                    continue;
                }
                // This daemon says it can't start agents on the person's
                // defaults, so a spawn reads them first. They fixed none.
                if matches!(
                    &request.request,
                    ClientRequest::DeviceOperation {
                        operation: device_service::Operation::AccountsRead
                    }
                ) {
                    respond(
                        &mut stream,
                        request.request_id,
                        ServerMessage::Response {
                            response: ServerResponse::DeviceOperation {
                                reply: device_service::Reply::Accounts(serde_json::json!({})),
                            },
                        },
                    );
                    continue;
                }
                let ClientRequest::Agent { operation, .. } = request.request else {
                    panic!("request outside private agent contract");
                };
                if let Operation::Prompt { interrupt, .. } = &operation {
                    assert_eq!(*interrupt, queued_interrupt);
                }
                let reply = match operation {
                    Operation::Context {
                        standing: false, ..
                    } => Reply::Context(agent_execution::directory::Context {
                        sessions: agent_execution::directory::Sessions {
                            caller: None,
                            scope: agent_execution::directory::Scope::Project(
                                accepted.agent.spec.target.repository.clone(),
                            ),
                            sessions: vec![],
                        },
                        lineage_channel: None,
                    }),
                    // The agent's usage limit and account, read beside its run.
                    Operation::Sessions(scope) => {
                        Reply::Sessions(agent_execution::directory::Sessions {
                            caller: None,
                            scope,
                            sessions: vec![],
                        })
                    }
                    Operation::List => Reply::Listed(vec![]),
                    Operation::Inbox(_) | Operation::PeekInbox(_) => Reply::Inbox(vec![]),
                    // A spawn submits; a follow-up asks for a prompt.
                    Operation::Submit(submit)
                    | Operation::Prompt {
                        request: submit, ..
                    } => {
                        submits += 1;
                        assert_eq!(submits, 1, "no duplicate submission after Accepted");
                        let prompted = match submit.destination {
                            agent_execution::Destination::New(_) => {
                                assert!(spawn);
                                false
                            }
                            agent_execution::Destination::Existing(id) => {
                                assert!(!spawn);
                                assert_eq!(id, accepted.agent.id);
                                true
                            }
                            agent_execution::Destination::Saved(..) => {
                                panic!("the CLI resumed a saved conversation")
                            }
                        };
                        receipt = Some(serde_json::json!({
                            "agent": accepted.agent,
                            "run": accepted.run,
                            "created": accepted.created,
                            "idempotency_key": submit.idempotency_key,
                            "device": "local",
                        }));
                        if prompted {
                            Reply::Prompted {
                                accepted: accepted.clone(),
                                start: if queued_interrupt {
                                    agent_execution::Start::Queued { behind: None }
                                } else {
                                    agent_execution::Start::Sent { resumed: false }
                                },
                            }
                        } else {
                            Reply::Accepted(accepted.clone())
                        }
                    }
                    Operation::Run(id) => {
                        assert_eq!(id, accepted.run.id);
                        run_reads += 1;
                        match behavior {
                            AcceptedWait::Disconnect => break,
                            AcceptedWait::DisconnectThenFinish if run_reads == 1 => break,
                            AcceptedWait::DisconnectThenFinish => {
                                let mut run = accepted.run.clone();
                                run.state = State::Succeeded;
                                run.finished_ms = Some(789);
                                Reply::Status {
                                    agent: accepted.agent.clone(),
                                    run,
                                }
                            }
                            AcceptedWait::CodedError => {
                                respond(
                                    &mut stream,
                                    request.request_id,
                                    ServerMessage::Error(ProtocolError::new(
                                        ProtocolErrorCode::InvalidRequest,
                                        "fixture run observation failed",
                                        true,
                                    )),
                                );
                                continue;
                            }
                            AcceptedWait::WrongStatus => Reply::Listed(vec![]),
                            AcceptedWait::Running => {
                                let mut run = accepted.run.clone();
                                run.state = State::Running;
                                Reply::Status {
                                    agent: accepted.agent.clone(),
                                    run,
                                }
                            }
                            AcceptedWait::QueuedInterrupt => {
                                panic!("a queued receipt should not wait for its run")
                            }
                        }
                    }
                    _ => panic!("operation outside private accepted-wait contract"),
                };
                respond(
                    &mut stream,
                    request.request_id,
                    ServerMessage::Response {
                        response: ServerResponse::Agent(reply),
                    },
                );
            }
        }
    });
    let executable = Path::new(env!("CARGO_BIN_EXE_cagents"));
    let mut command = CommandSpec::new(executable).args(["--device", "local", "agent"]);
    if spawn {
        command = command.args(["spawn", "--provider", "claude"]);
    } else {
        command = command.args(["send", &agent_id.to_string()]);
    }
    command = if queued_interrupt {
        command.arg("--interrupt")
    } else {
        command.args(["--wait", "--timeout", "0.15"])
    };
    command = command
        .arg("private accepted-wait fixture")
        .cwd(root.path())
        .env("HOME", root.path())
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("XDG_CONFIG_HOME", root.path().join("config"))
        .env("XDG_DATA_HOME", root.path().join("data"))
        .env("XDG_CACHE_HOME", root.path().join("cache"))
        .timeout(Duration::from_secs(6))
        .output_limits(64 * 1024, 64 * 1024);
    if let Some(key) = supplied_key {
        command = command.args(["--idempotency-key", key]);
    }
    if json {
        command = command.arg("--json");
    }
    let result = SystemProcessExecutor.execute(&command, &CancellationToken::new());
    done.store(true, Ordering::Release);
    let receipt = peer.join().unwrap();
    (result.unwrap(), receipt)
}

#[test]
fn a_queued_interrupt_receipt_reports_only_that_the_follow_up_waits() {
    for key in [None, Some("existing acceptance")] {
        let (output, _) = accepted_wait_output(false, key, false, AcceptedWait::QueuedInterrupt);
        assert_eq!(output.exit_code, Some(0));
        let text = String::from_utf8(output.stdout).unwrap();
        let receipt = text.lines().next().unwrap();
        assert!(
            receipt.ends_with("it waits, unsent, and starts once the agent can take it"),
            "{receipt}"
        );
    }
}

#[test]
fn accepted_wait_errors_retain_original_receipts_without_resubmission() {
    for spawn in [false, true] {
        for supplied_key in [
            None,
            Some("same key 'quoted' \"double\" $(literal); `data`"),
        ] {
            let (output, acceptance) =
                accepted_wait_output(spawn, supplied_key, true, AcceptedWait::CodedError);
            assert_eq!(output.exit_code, Some(1));
            assert!(output.stdout.is_empty());
            let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
            assert_eq!(error["ok"], false);
            assert_eq!(error["error"]["details"]["acceptance"], acceptance);
            assert_eq!(error["error"]["details"]["code"], "invalid_request");
            assert_eq!(error["error"]["details"]["retryable"], true);
            assert_eq!(error["error"]["kind"], "protocol");
        }
    }
}

/// Losing the connection through the wait deadline reports a connection
/// failure with the original acceptance receipt rather than a false exit-3
/// timeout. Regaining the connection before the deadline reads the real
/// finished state and succeeds.
#[test]
fn an_accepted_wait_that_loses_its_daemon_reports_connection_loss_or_recovers() {
    for spawn in [false, true] {
        let (output, acceptance) =
            accepted_wait_output(spawn, None, true, AcceptedWait::Disconnect);
        assert_eq!(output.exit_code, Some(1));
        assert!(output.stdout.is_empty());
        let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["ok"], false);
        assert_eq!(error["error"]["kind"], "connection");
        assert_eq!(error["error"]["details"]["acceptance"], acceptance);

        let (output, acceptance) =
            accepted_wait_output(spawn, None, true, AcceptedWait::DisconnectThenFinish);
        assert_eq!(output.exit_code, Some(0));
        assert!(output.stderr.is_empty());
        let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(response["data"]["timed_out"], false);
        assert_eq!(response["data"]["run"]["state"], "Succeeded");
        assert_eq!(response["data"]["run"]["id"], acceptance["run"]["id"]);
        assert_eq!(
            response["data"]["idempotency_key"],
            acceptance["idempotency_key"]
        );
    }
}

#[test]
fn accepted_final_status_errors_retain_original_receipts_without_resubmission() {
    for spawn in [false, true] {
        for supplied_key in [None, Some("same supplied key")] {
            let (output, acceptance) =
                accepted_wait_output(spawn, supplied_key, true, AcceptedWait::WrongStatus);
            assert_eq!(output.exit_code, Some(1));
            assert!(output.stdout.is_empty());
            let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
            assert_eq!(error["ok"], false);
            assert_eq!(error["error"]["kind"], "agent.status");
            assert_eq!(error["error"]["details"]["acceptance"], acceptance);
        }
    }
}

#[test]
fn accepted_wait_recovery_is_readable_and_normal_timeout_stays_distinct() {
    for spawn in [false, true] {
        let key = "same key 'quoted' \"double\" $(literal); `data`";
        let (output, receipt) =
            accepted_wait_output(spawn, Some(key), false, AcceptedWait::CodedError);
        assert_eq!(output.exit_code, Some(1));
        assert!(output.stdout.is_empty());
        let human = String::from_utf8(output.stderr).unwrap();
        for field in ["agent", "run"] {
            assert!(
                human.contains(receipt[field]["id"].as_str().unwrap()),
                "{human}"
            );
        }
        assert!(
            human.contains(&format!("idempotency key {key:?}")),
            "{human}"
        );
        assert!(
            human.contains(&format!(
                "cagents --device=local agent wait {}",
                receipt["run"]["id"].as_str().unwrap()
            )),
            "{human}"
        );
        let (output, receipt) = accepted_wait_output(spawn, None, true, AcceptedWait::Running);
        assert_eq!(output.exit_code, Some(3));
        assert!(output.stderr.is_empty());
        let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(response["ok"], true);
        assert_eq!(response["data"]["ended_by"], "timeout");
        assert_eq!(response["data"]["timed_out"], true);
        assert_eq!(
            response["data"]["idempotency_key"],
            receipt["idempotency_key"]
        );
        assert_eq!(response["data"]["run"]["state"], "Running");
        if spawn {
            let agent: Agent = serde_json::from_value(receipt["agent"].clone()).unwrap();
            assert_eq!(
                response["data"]["placed_in"]["channel"],
                serde_json::json!(agent.channel().unwrap())
            );
            assert_eq!(
                response["data"]["placed_in"]["title"],
                "Fixture accepted agents"
            );
        }
    }
}

#[test]
fn standalone_lists_show_headers_or_explicit_empty_states_without_debug_values() {
    for (listing, header, empty, content) in [
        (
            Listing::Accounts,
            "PROVIDER  ACCOUNT",
            "No accounts",
            "Fixture account",
        ),
        (
            Listing::Agents,
            "AGENT",
            "No open agents",
            "Waiting for input",
        ),
        (
            Listing::Channels,
            "CHANNEL",
            "No channels",
            "/fixture    Fixture channel",
        ),
        (
            Listing::Automations,
            "AUTOMATION",
            "No automations",
            "Fixture schedule",
        ),
        (
            Listing::AutomationProposals,
            "PROPOSAL",
            "No agent waits for your answer about a bot",
            "Fixture request  /fixture\nhint: `cagents --device local automation proposals ",
        ),
        (
            Listing::History,
            "FIRING",
            "No automation history",
            "Too many automations were running their first command at once",
        ),
        (
            Listing::Terminals,
            "TERMINAL",
            "No running terminals",
            "Fixture terminal",
        ),
        (
            Listing::Sessions,
            "SESSION",
            "No live chats or terminals",
            "Fixture session",
        ),
        (
            Listing::Work,
            "STARTED (1)\nCARD ",
            "No cards in project Fixture",
            "fixture/branch",
        ),
        (
            Listing::Projects,
            "PROJECT   NAME",
            "No projects",
            "/fixture  Fixture project",
        ),
        (
            Listing::Commands,
            "COMMAND",
            "No saved commands",
            "Pull request",
        ),
        (
            Listing::CommandHistory,
            "RUN",
            "No command runs",
            "Fixture input",
        ),
        (
            Listing::CommandProposals,
            "PROPOSAL",
            "No pending proposals",
            "Awaiting user approval",
        ),
    ] {
        assert_eq!(output(listing, false, false).trim(), empty);
        let human = output(listing, true, false);
        assert!(human.starts_with(header), "{human}");
        assert!(human.contains(content), "{human}");
        assert!(
            !human.contains(ACCOUNT_DETAIL_SENTINEL),
            "account detail leaked into public listing: {human}"
        );
        for raw in ["Some(", "None", "{ ", "created_ms", "at_unix_ms"] {
            assert!(!human.contains(raw), "raw value {raw}: {human}");
        }
    }
}

#[test]
fn agent_list_names_its_project_and_the_next_step() {
    let human = output(Listing::Agents, true, false);
    // The daemon's project name labels the one checkout the agents share,
    // and the next steps keep the selected device and shortest agent handle.
    assert!(
        human.contains("\n(project Fixture at /fixture)\n"),
        "{human}"
    );
    assert!(!human.contains("PROJECT"), "{human}");
    // Its run says nothing of what the agent left going.
    assert!(
        human.contains("A background command is still running: npm run dev"),
        "{human}"
    );
    assert!(
        human.trim_end().ends_with(
            "hint: `cagents --device local agent status abcdef00` shows its latest result; \
             `cagents --device local agent requests abcdef00` lists what it asks"
        ),
        "{human}"
    );
}

#[test]
fn agent_list_fields_select_from_a_compact_row() {
    let value: serde_json::Value = serde_json::from_str(&output_with(
        Listing::Agents,
        true,
        false,
        &["--fields", "name,state,project,provider"],
    ))
    .unwrap();
    assert_eq!(value["command"], "agent.list");
    let agents = value["data"]["agents"].as_array().unwrap();
    assert!(!agents.is_empty());
    for agent in agents {
        let keys: Vec<&str> = agent
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert!(
            keys.iter()
                .all(|key| ["name", "state", "project", "provider"].contains(key)),
            "{agent}"
        );
        assert_eq!(agent["project"], "Fixture", "{agent}");
    }
}

#[test]
fn agent_list_json_reports_compact_rows() {
    let value: serde_json::Value =
        serde_json::from_str(&output(Listing::Agents, true, true)).unwrap();
    assert_eq!(value["command"], "agent.list");
    let channel = value["data"]["agents"][0]["channel"].clone();
    assert!(channel.is_string(), "{value}");
    // Each fact once, by ID and name: no launch recipe, no repository beside
    // the project, and nothing unknown, such as a model or account.
    assert_eq!(
        value["data"],
        serde_json::json!({"agents": [{
            "id": "abcdef00-0000-4000-8000-000000000001",
            "name": "Fixture reviewer",
            "provider": "claude",
            "state": "waiting",
            "run": "12345678-0000-4000-8000-000000000001",
            "project": "Fixture",
            "directory": "/fixture",
            "channel": channel,
            "console": "00000000-0000-4000-8000-000000000002",
            "created_at": 0,
            "background": "A background command is still running: npm run dev"
        }]})
    );
}

#[test]
fn work_alone_lists_the_board_in_its_json_envelope() {
    let human = output(Listing::Work, true, false);
    // One project's cards name it once, with the checkout their worktrees
    // are relative to, and an empty column is no column.
    assert!(
        human.ends_with(
            "\n(project Fixture at /fixture)\n\
             hint: `cagents --device local work show CARD` shows one and who worked on it\n"
        ),
        "{human}"
    );
    // The fixture's daemon predates the read of who holds each card.
    assert!(
        human.contains("Who holds each card could not be looked up: "),
        "{human}"
    );
    assert!(!human.contains("PROJECT"), "{human}");
    assert!(human.contains(".worktrees/branch"), "{human}");
    let value: serde_json::Value =
        serde_json::from_str(&output(Listing::Work, true, true)).unwrap();
    assert_eq!(value["ok"], true);
    assert_eq!(value["command"], "work.list");
    // Each project is described once and each card is a compact row: the
    // project's base is not repeated, and facts a card lacks are left out.
    assert_eq!(
        value["data"],
        serde_json::json!({
            // The scope says what the board covers: here every project, since
            // none of them contains this directory.
            "scope": "all",
            "projects": [{
                "name": "Fixture",
                "root": "/fixture",
                "base": "origin/main",
                "forge": "not_github"
            }],
            "stale_after_days": 7,
            "holders_unavailable": "the running background service is older than this command.",
            "cards": [{
                "card": "fixture/branch",
                "project": "Fixture",
                "column": "in_progress",
                "worktree": "/fixture/.worktrees/branch",
                "ahead": 2
            }]
        })
    );
    // Naming fields asks for JSON and keeps only them.
    let selected: serde_json::Value = serde_json::from_str(&output_with(
        Listing::Work,
        true,
        false,
        &["--fields", "column,card"],
    ))
    .unwrap();
    assert_eq!(
        selected["data"],
        serde_json::json!({"cards": [{"column": "in_progress", "card": "fixture/branch"}]})
    );
}

#[test]
fn session_listings_report_compact_rows_and_selected_fields() {
    let value: serde_json::Value =
        serde_json::from_str(&output(Listing::Sessions, true, true)).unwrap();
    assert_eq!(value["command"], "sessions");
    // The checkout is the directory, the project its name, and nothing
    // unknown or default is spelled out. No pane shows the session;
    // `channel move` would give it one.
    assert_eq!(
        value["data"],
        serde_json::json!({
            "scope": "all",
            "sessions": [{
                "id": "00000000-0000-4000-8000-000000000001",
                "provider": "claude",
                "state": "working",
                "title": "Fixture session",
                "project": "Fixture",
                "directory": "/fixture",
                "no_pane": true,
                "context": {"tokens": 42_000, "budget": 168_000, "used_fraction": 0.25}
            }]
        })
    );
    let selected: serde_json::Value = serde_json::from_str(&output_with(
        Listing::Sessions,
        true,
        false,
        &["--fields", "id,context"],
    ))
    .unwrap();
    assert_eq!(
        selected["data"],
        serde_json::json!({"sessions": [{
            "id": "00000000-0000-4000-8000-000000000001",
            "context": {"tokens": 42_000, "budget": 168_000, "used_fraction": 0.25}
        }]})
    );
}

/// Where no other computer is linked, `ls` and `ls --all` print exactly
/// what they did before a listing could show another computer's sessions: no
/// column, line or key is added for one. That holds for a daemon that can't
/// tell of any and for one that says there are none.
#[test]
fn session_listings_without_linked_devices_name_no_device() {
    // One listing, one project: `--all` differs only in what it asks for.
    for extra in [&[][..], &["--all"]] {
        // Without `--all` the daemon says it widened to every project.
        let scope = if extra.is_empty() {
            "(project Fixture at /fixture; not run in an open project, so listing all of them)"
        } else {
            "(project Fixture at /fixture)"
        };
        let human = output_with(Listing::Sessions, true, false, extra);
        assert_eq!(
            human.trim_end_matches('\n'),
            [
                "SESSION   PROVIDER  STATE    CONTEXT",
                "00000000  claude    working  \"Fixture session\"; no pane",
                scope,
                "hint: `cagents --device local transcript SESSION` reads one; `cagents --device local send SESSION MESSAGE` messages one;",
                "      `cagents --device local work show 123` says who holds pull request 123;",
                "      `cagents --device local channel move SESSION --to CHANNEL` shows one with no pane in a channel",
            ]
            .join("\n"),
            "{extra:?}"
        );
        // Only `--all` asks which sessions run elsewhere.
        let asks = !extra.is_empty();
        assert_eq!(
            output_with_no_device_linked(false, extra),
            (human, asks),
            "{extra:?}"
        );
        let json = output_with(Listing::Sessions, true, true, extra);
        assert_eq!(
            output_with_no_device_linked(true, extra),
            (json.clone(), asks),
            "{extra:?}"
        );
        assert_eq!(
            json.trim_end_matches('\n'),
            serde_json::json!({
                "ok": true,
                "command": "sessions",
                "data": {
                    "scope": "all",
                    "sessions": [{
                        "id": "00000000-0000-4000-8000-000000000001",
                        "provider": "claude",
                        "state": "working",
                        "title": "Fixture session",
                        "project": "Fixture",
                        "directory": "/fixture",
                        "no_pane": true,
                        "context": {"tokens": 42_000, "budget": 168_000, "used_fraction": 0.25}
                    }]
                }
            })
            .to_string(),
            "{extra:?}"
        );
        let empty = output_with(Listing::Sessions, false, false, extra);
        assert_eq!(
            empty.lines().next(),
            Some("No live chats or terminals"),
            "{empty}"
        );
    }
}

/// The CLI lists every session the daemon sends, a built-in automation's
/// like any other; the daemon decides which sessions only `--all` shows.
#[test]
fn session_listings_show_every_session_the_daemon_sends() {
    let default: serde_json::Value =
        serde_json::from_str(&output(Listing::AutomationSessions, true, true)).unwrap();
    assert_eq!(
        default["data"]["scope"], "all",
        "the daemon widened the scope"
    );
    let titles: Vec<_> = default["data"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["title"].clone())
        .collect();
    assert_eq!(titles.len(), 2);
    assert!(titles.contains(&serde_json::json!("Fixture session")));
    assert!(titles.contains(&serde_json::json!("Permission reviewer")));
    // This daemon predates the count of what a listing left out.
    assert!(
        default["data"].get("answerers_left_out").is_none(),
        "{default}"
    );
}

/// Sessions on five accounts: one without a label, one with its own, two
/// whose labels read alike, and one whose label is longer than a listing
/// shows. Each has a weekly window that resets in two days.
fn account_sessions() -> Vec<agent_execution::directory::Member> {
    use cagents::account::{UsageStatus, UsageWindow, WindowKind, info::RemainingWindow};
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    [
        ("claude/b31315e3-0d3c-4b5e-9d6f-2f0c3f0e9a11", None, 0.88),
        (
            "claude/a84362d7-c93d-4130-af49-34e6fd23b531",
            Some("work"),
            0.06,
        ),
        (
            "claude/c9d2a4f1-1b2c-4d3e-8f4a-5b6c7d8e9f00",
            Some("personal"),
            0.41,
        ),
        (
            "codex/09f8da2b-1b2c-4d3e-8f4a-5b6c7d8e9f00",
            Some("personal"),
            0.73,
        ),
        (
            "codex/d0e1f2a3-1b2c-4d3e-8f4a-5b6c7d8e9f00",
            Some("Team plan shared with the design group"),
            0.5,
        ),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (account, label, remaining))| {
        let id = format!("{}0000000-0000-4000-8000-000000000001", index + 1)
            .parse()
            .unwrap();
        let provider = if account.starts_with("codex/") {
            Provider::Codex
        } else {
            Provider::Claude
        };
        agent_execution::directory::Member {
            session: agent_execution::directory::Entry {
                id,
                surface: agent_execution::directory::Surface::Chat,
                provider: Some(provider),
                title: None,
                channel: None,
                view_scope: None,
                channel_repository: None,
                lineage_channel: None,
                state: cagents::agent::ActivityState::Idle,
                directory: Some("/fixture".into()),
                worktree: Some("/fixture".into()),
                project: Some("/fixture/.git".into()),
                project_name: Some("Fixture".into()),
                delegation: None,
                relation: agent_execution::directory::Relation::Peer,
                lineage: agent_execution::Lineage(id),
            },
            exited: false,
            failure: None,
            active_at: None,
            limit: None,
            account: Some(agent_execution::directory::SessionAccount {
                id: account.parse().unwrap(),
                label: label.map(str::to_owned),
                // Running low, so the listing tables each.
                status: Some(UsageStatus::Warning),
                remaining: vec![RemainingWindow {
                    window: UsageWindow {
                        key: "weekly".into(),
                        kind: WindowKind::Weekly,
                        label: "Weekly".into(),
                        used: 1.0 - remaining,
                        resets_at: Some(now + 2 * 86_400 + 3_600),
                        span_secs: None,
                        binding: true,
                    },
                    remaining_fraction: remaining,
                    reset_elapsed: false,
                }],
                stale: false,
                observed_at: None,
                ordinary_usage_allowed: None,
            }),
            cache: None,
            context: None,
            request: None,
            background: None,
            standing: None,
        }
    })
    .collect()
}

/// What a busy machine's daemon reports outside every open project: 150
/// sessions across six projects, most of them idle chats whose prompt caches
/// went cold, each titled by a long first prompt; a few working, waiting,
/// limited, failed or exited; on eight accounts whose readings are stale but
/// for one that is limited.
fn large_sessions() -> Vec<agent_execution::directory::Member> {
    use agent_execution::directory::{
        Entry, Member, PromptCache, Relation, SessionAccount, TtlBasis, UsageLimit,
    };
    use cagents::account::{UsageStatus, UsageWindow, WindowKind, info::RemainingWindow};
    const HOUR: u64 = 3600 * 1000;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let projects = [
        "repositories",
        "trading_bot_0",
        "bitlearn",
        "redact",
        "dotfiles",
        "notes",
    ];
    let account = |index: usize| SessionAccount {
        id: format!("claude/a84362d7-c93d-4130-af49-34e6fd23b5{index:02}")
            .parse()
            .unwrap(),
        label: Some(format!("person{index}@example.com")),
        status: Some(if index == 0 {
            UsageStatus::Limited
        } else {
            UsageStatus::Warning
        }),
        remaining: vec![RemainingWindow {
            window: UsageWindow {
                key: "weekly".into(),
                kind: WindowKind::Weekly,
                label: "Weekly".into(),
                used: if index == 0 { 1.0 } else { 0.5 },
                resets_at: Some((now / 1000 + 3 * 86_400) as i64),
                span_secs: None,
                binding: true,
            },
            remaining_fraction: if index == 0 { 0.0 } else { 0.5 },
            reset_elapsed: false,
        }],
        stale: index != 0,
        observed_at: None,
        ordinary_usage_allowed: None,
    };
    (0..150u64)
        .map(|index| {
            let project = projects[index as usize % projects.len()];
            let id = format!("{index:08x}-0000-4000-8000-000000000001")
                .parse()
                .unwrap();
            let directory = format!("/home/person/{project}/.worktrees/task-{index}");
            Member {
                session: Entry {
                    id,
                    surface: agent_execution::directory::Surface::Chat,
                    provider: Some(if index % 3 == 0 {
                        Provider::Antigravity
                    } else {
                        Provider::Claude
                    }),
                    title: Some(format!(
                        "first prompt {index}: please look into why the nightly job keeps \
                         failing on the integration lane and fix whatever is wrong with it"
                    )),
                    channel: None,
                    view_scope: None,
                    channel_repository: None,
                    lineage_channel: None,
                    state: match index {
                        0..4 => cagents::agent::ActivityState::Working,
                        4..6 => cagents::agent::ActivityState::Question,
                        _ => cagents::agent::ActivityState::Idle,
                    },
                    directory: Some(directory.clone().into()),
                    worktree: Some(directory.into()),
                    project: Some(format!("/home/person/{project}/.git").into()),
                    project_name: Some(project.into()),
                    delegation: None,
                    relation: Relation::Peer,
                    lineage: agent_execution::Lineage(id),
                },
                exited: matches!(index, 8 | 9),
                failure: (index == 7).then(|| "provider exited with status 1".into()),
                active_at: Some(now - HOUR - index * 7 * 60 * 1000),
                limit: (index == 6).then(|| UsageLimit {
                    summary: "Claude weekly limit reached".into(),
                    reset: None,
                    resets_at: Some((now / 1000 + 5 * 3600) as i64),
                }),
                account: Some(account(if index == 6 { 0 } else { index as usize % 8 })),
                cache: Some(PromptCache {
                    requested_at: now - 2 * HOUR - index * 60 * 1000,
                    ttl_ms: HOUR,
                    basis: TtlBasis::Assumed,
                    context_tokens: 553_000,
                }),
                context: None,
                request: None,
                background: None,
                standing: None,
            }
        })
        .collect()
}

/// #7377: listed outside every open project, a busy machine's sessions fit
/// a page an agent can afford to read: the ones that need attention first,
/// each on one line, the rest counted with how to list them. Scripts still
/// get every row, or as many as they ask for.
#[test]
fn a_busy_machines_sessions_list_in_a_bounded_page() {
    let human = output(Listing::LargeSessions, true, false);
    let lines: Vec<&str> = human.lines().collect();
    assert!(
        lines.len() <= 31 && human.len() <= 3_300,
        "{} lines, {} bytes:\n{human}",
        lines.len(),
        human.len()
    );
    // Every line keeps to the width, the hint's too (#7395).
    for line in &lines {
        assert!(
            unicode_width::UnicodeWidthStr::width(*line) <= 120,
            "{line}"
        );
    }
    assert!(
        human.contains("not run in an open project, so listing all of them"),
        "{human}"
    );
    assert!(
        human.contains("\n+130 more chats and terminals (idle 130; "),
        "{human}"
    );
    assert!(!human.contains("(stale)"), "{human}");
    assert!(
        human.contains("`cagents --device local ls --limit 0` lists them all"),
        "{human}"
    );

    let all = output_with(Listing::LargeSessions, true, false, &["--limit", "0"]);
    let rows = all
        .lines()
        .filter(|line| {
            line.get(..10).is_some_and(|id| {
                id[..8].bytes().all(|byte| byte.is_ascii_hexdigit()) && id.ends_with("  ")
            })
        })
        .count();
    assert_eq!(rows, 150, "{all}");
    assert!(!all.contains(" more chat"), "{all}");

    let ids: serde_json::Value = serde_json::from_str(&output_with(
        Listing::LargeSessions,
        true,
        false,
        &["--fields", "id"],
    ))
    .unwrap();
    assert_eq!(ids["data"]["sessions"].as_array().unwrap().len(), 150);
    assert!(ids["data"].get("omitted").is_none());

    let page: serde_json::Value = serde_json::from_str(&output_with(
        Listing::LargeSessions,
        true,
        true,
        &["--limit", "5"],
    ))
    .unwrap();
    let rows = page["data"]["sessions"].as_array().unwrap();
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[0]["state"], "waiting");
    assert_eq!(page["data"]["omitted"], 145);
}

/// A labelled account is named by its label, cut short when long; labels
/// that read alike keep their provider, or within one provider their key,
/// beside them. `--json` still names each
/// account by its ID and gives its whole label.
#[test]
fn session_listings_name_accounts_by_their_labels() {
    let human = output(Listing::AccountSessions, true, false);
    let lines: Vec<&str> = human.lines().map(str::trim_end).collect();
    assert_eq!(
        lines[..10],
        [
            "SESSION   PROVIDER  STATE  ACCOUNT                   CONTEXT",
            "10000000  claude    idle   b31315e3                  no pane",
            "20000000  claude    idle   work                      no pane",
            "30000000  claude    idle   personal (claude)         no pane",
            "40000000  codex     idle   personal (codex)          no pane",
            "50000000  codex     idle   Team plan shared with t…  no pane",
            "(project Fixture at /fixture; not run in an open project, so listing all of them)",
            "",
            "ACCOUNT                   LEFT           RESETS",
            "b31315e3                  88% of Weekly  in 2 days",
        ],
        "{human}"
    );
    assert_eq!(
        lines[10..14],
        [
            "work                      6% of Weekly   in 2 days",
            "personal (claude)         41% of Weekly  in 2 days",
            "personal (codex)          73% of Weekly  in 2 days",
            "Team plan shared with t…  50% of Weekly  in 2 days",
        ],
        "{human}"
    );

    let value: serde_json::Value =
        serde_json::from_str(&output(Listing::AccountSessions, true, true)).unwrap();
    let accounts = value["data"]["accounts"].as_object().unwrap();
    assert_eq!(
        accounts["codex/d0e1f2a3-1b2c-4d3e-8f4a-5b6c7d8e9f00"]["label"],
        "Team plan shared with the design group"
    );
    assert!(
        accounts["claude/b31315e3-0d3c-4b5e-9d6f-2f0c3f0e9a11"]
            .get("label")
            .is_none()
    );
    assert_eq!(
        value["data"]["sessions"][2]["account"],
        "claude/c9d2a4f1-1b2c-4d3e-8f4a-5b6c7d8e9f00"
    );
}

#[test]
fn standalone_account_list_json_is_metadata_only_and_lowercase() {
    let rendered = output(Listing::Accounts, true, true);
    assert!(
        !rendered.contains(ACCOUNT_DETAIL_SENTINEL),
        "account detail leaked into public JSON: {rendered}"
    );
    let value: serde_json::Value = serde_json::from_str(&rendered).unwrap();
    assert_eq!(value["command"], "account.list");
    let row = &value["data"]["accounts"][0];
    assert_eq!(row["provider"], "claude");
    assert_eq!(row["name"], "Fixture account");
    assert_eq!(row["default"], true);
    assert_eq!(row["current"], true);
    for removed in ["usage", "environment", "launch", "recipe", "detail"] {
        assert!(row.get(removed).is_none(), "unexpected field {removed}");
    }
}

/// A launch environment value in the fixture daemon's agent records.
const ENVIRONMENT_SENTINEL: &str = "ENVIRONMENT_CREDENTIAL_SENTINEL";

#[test]
fn agent_list_json_prints_no_launch_recipe() {
    // `agent status` prints the record, recipes without their environments.
    for arguments in [&[][..], &["--fields", "id,console,session"]] {
        let rendered = output_with(Listing::Agents, true, true, arguments);
        assert!(!rendered.contains(ENVIRONMENT_SENTINEL), "{rendered}");
        assert!(!rendered.contains("/fixture/cagents"), "{rendered}");
    }
}

#[test]
fn standalone_terminal_list_omits_recipes_and_show_preserves_them() {
    let listed: serde_json::Value =
        serde_json::from_str(&output(Listing::Terminals, true, true)).unwrap();
    let row = &listed["data"]["terminals"][0];
    assert_eq!(row["state"], "running");
    assert_eq!(row["title"], "Fixture terminal");
    for field in ["session", "launch", "environment", "recipe", "resume_hint"] {
        assert!(row.get(field).is_none());
    }
    let rendered = output(Listing::TerminalShow, true, true);
    // Show keeps the recipe but never its environment's values.
    assert!(!rendered.contains("show only"), "{rendered}");
    let shown: serde_json::Value = serde_json::from_str(&rendered).unwrap();
    let launch = &shown["data"]["terminal"]["session"]["launch"];
    assert_eq!(launch["program"], "/bin/sh");
    assert!(launch.get("environment").is_none(), "{launch}");
    assert_eq!(
        shown["data"]["terminal"]["session"]["resume_hint"],
        "fixture recovery metadata"
    );
}

#[test]
fn unconfirmed_account_removal_is_rejected_before_device_preparation() {
    let root = tempfile::tempdir().unwrap();
    let runtime = root.path().join("runtime-must-not-be-created");
    let command = CommandSpec::new(Path::new(env!("CARGO_BIN_EXE_cagents")))
        .args([
            "--json",
            "--device",
            "not-a-configured-device",
            "account",
            "remove",
            "claude/00000000-0000-4000-8000-000000000001",
        ])
        .env("HOME", root.path())
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("XDG_CONFIG_HOME", root.path().join("config"))
        .env("XDG_DATA_HOME", root.path().join("data"))
        .env("XDG_CACHE_HOME", root.path().join("cache"))
        .timeout(Duration::from_secs(5))
        .output_limits(64 * 1024, 64 * 1024);
    let output = SystemProcessExecutor
        .execute(&command, &CancellationToken::new())
        .unwrap();
    assert_eq!(output.exit_code, Some(2), "{output:?}");
    let value: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(value["error"]["kind"], "usage", "{value}");
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("--yes")
    );
    assert!(output.stdout.is_empty());
    assert!(!runtime.exists());
}

#[test]
fn an_unknown_field_is_a_json_usage_error_naming_the_fields() {
    let root = tempfile::tempdir().unwrap();
    let runtime = root.path().join("runtime-must-not-be-created");
    let command = CommandSpec::new(Path::new(env!("CARGO_BIN_EXE_cagents")))
        .args(["ls", "--fields=id,bogus"])
        .env("HOME", root.path())
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("XDG_CONFIG_HOME", root.path().join("config"))
        .env("XDG_DATA_HOME", root.path().join("data"))
        .env("XDG_CACHE_HOME", root.path().join("cache"))
        .timeout(Duration::from_secs(5))
        .output_limits(64 * 1024, 64 * 1024);
    let output = SystemProcessExecutor
        .execute(&command, &CancellationToken::new())
        .unwrap();
    assert_eq!(output.exit_code, Some(2), "{output:?}");
    // `--fields` asks for JSON, its errors included.
    let value: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(value["error"]["kind"], "usage", "{value}");
    let message = value["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("bogus") && message.contains("state"),
        "{message}"
    );
    assert!(output.stdout.is_empty());
    assert!(!runtime.exists());
}

#[test]
fn compact_wait_reports_completion_for_the_queued_receipt() {
    let result: serde_json::Value =
        serde_json::from_str(&output(Listing::Compact, false, true)).unwrap();
    assert_eq!(result["data"]["outcome"], "succeeded");
    assert_eq!(result["data"]["sessions"][0]["state"], "completed");
    assert_eq!(
        result["data"]["sessions"][0]["session"],
        "00000000-0000-4000-8000-000000000001"
    );
}
