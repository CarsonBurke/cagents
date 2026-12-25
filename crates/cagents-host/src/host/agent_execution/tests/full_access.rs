//! What an agent's own connection reaches beyond its lineage. One with Full
//! approvals runs as the person's user with nothing asking it, so it changes
//! other sessions and the workspace too, as the agent it is; one whose
//! approvals are limited does not, and is told why. Neither takes the
//! person's consent, and the person keeps everything.
use super::*;
use crate::{
    agent_execution::directory,
    host::client::process_request,
    model::{
        CardId, CardKind, ChannelId, LaunchRecipe, TerminalContinuity, TerminalId, TerminalSession,
    },
    terminal_ipc::{ProtocolError, ProtocolErrorCode, TerminalSpawnOptions},
    workspace_model::{
        PaneDestination,
        views::{Change, Pane, Scope},
    },
};

const USER: u64 = 1;
const FULL: u64 = 2;
const LIMITED: u64 = 3;

fn pane(kind: CardKind) -> Pane {
    Pane {
        id: CardId::new(),
        title: "pane".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 0.5,
        kind,
        scope: None,
    }
}

fn refusal(result: Result<(), ProtocolError>) -> String {
    let error = result.unwrap_err();
    assert_eq!(
        error.code,
        ProtocolErrorCode::PermissionDenied,
        "{}",
        error.message
    );
    error.message
}

#[test]
fn a_full_agent_arranges_other_sessions_but_a_limited_one_and_consent_stay_bounded() {
    if isolated("host::agent_execution::tests::full_access::a_full_agent_arranges_other_sessions_but_a_limited_one_and_consent_stay_bounded").is_some() {
        return;
    }
    let (host, _, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    let project = root.join("project");
    let terminal = |program: String, arguments: Vec<String>| {
        let recipe = LaunchRecipe {
            unset_environment: Default::default(),
            program,
            arguments,
            working_directory: project.clone(),
            environment: Default::default(),
        };
        TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: TerminalId::new(),
            launch: recipe.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe,
                last_exit: None,
            },
        }
    };
    let shell = || terminal("/bin/sh".into(), vec!["-c".into(), "cat".into()]);
    for client in [USER, FULL, LIMITED] {
        host.lock().unwrap().register_client(client);
    }
    let request_as = |client: u64, request: ClientRequest| {
        process_request(&host, client, request).map(|(response, _, _)| response)
    };
    let admit =
        |client: u64, request: &ClientRequest| super::terminals::admit(&host, client, request);
    let spawn = |session: TerminalSession| match request_as(
        USER,
        ClientRequest::Spawn {
            session,
            options: TerminalSpawnOptions::default(),
        },
    )
    .unwrap()
    {
        ServerResponse::Spawned { terminal } => terminal.session,
        response => panic!("unexpected spawn reply {response:?}"),
    };
    let authority = |session: TerminalId| {
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .retained_agent_authority(session)
            .unwrap()
    };

    // A lead the person started with nothing asking, a plain shell whose
    // approvals are limited, and a worker neither of them started.
    let lead = spawn(terminal(
        root.join("bin/claude").to_string_lossy().into_owned(),
        vec!["--dangerously-skip-permissions".into()],
    ));
    let limited = spawn(shell());
    let worker = spawn(shell());
    for (client, session) in [(FULL, lead.id), (LIMITED, limited.id)] {
        request_as(
            client,
            ClientRequest::Authenticate {
                authority: authority(session),
            },
        )
        .unwrap();
    }

    // `cagents channel move SESSION --to CHANNEL`, as the agent's CLI sends
    // it: it reads the sessions on its authenticated connection with its own
    // authority, then moves the pane showing the named one.
    let sessions = |client: u64, authority: Authority| {
        request_as(
            client,
            ClientRequest::Agent {
                authority,
                operation: Operation::Sessions(directory::Scope::All),
            },
        )
        .map(|_| ())
    };
    sessions(FULL, authority(lead.id)).unwrap();
    // Not with the person's authority or another session's: what it does is
    // recorded as its own.
    for other in [Authority::default(), authority(worker.id)] {
        let message = refusal(sessions(FULL, other));
        assert!(message.contains("own session's authority"), "{message}");
    }
    let message = refusal(sessions(LIMITED, authority(limited.id)));
    assert!(
        message.contains("because its approvals are limited"),
        "{message}"
    );

    let (home, other) = (ChannelId::new(), ChannelId::new());
    for (id, title) in [(home, "Home"), (other, "Workers")] {
        request_as(
            USER,
            ClientRequest::EditWorkspaceModel {
                edit: ModelEdit::CreateChannel {
                    id,
                    repository: project.clone(),
                    title: title.into(),
                    title_source: Default::default(),
                    checkout: None,
                },
            },
        )
        .unwrap();
    }
    let workers = pane(CardKind::Terminal(worker.clone()));
    request_as(
        USER,
        ClientRequest::EditWorkspaceModel {
            edit: ModelEdit::SeedView {
                scope: Scope::Channel(home),
                panes: vec![pane(CardKind::Terminal(lead.clone())), workers.clone()],
                closed: vec![],
            },
        },
    )
    .unwrap();
    let move_as = |client: u64, session: TerminalId| {
        request_as(
            client,
            ClientRequest::MovePane {
                pane: Some(CardId::from_uuid(session.as_uuid())),
                destination: PaneDestination::Channel(other),
                operation: uuid::Uuid::new_v4(),
            },
        )
    };
    let error = move_as(LIMITED, worker.id).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
    assert!(
        error.message.contains("because its approvals are limited"),
        "{}",
        error.message
    );
    let ServerResponse::PaneMoved(moved) = move_as(FULL, worker.id).unwrap() else {
        panic!("a move answers with where the pane went");
    };
    assert_eq!(moved.pane.id, workers.id);
    assert_eq!(moved.channel.id, other);

    // It renames a channel and arranges, stops or closes another session's
    // terminal, as the person could.
    let retitle = ClientRequest::EditWorkspaceModel {
        // An agent gives its own name; the person's stays theirs.
        edit: ModelEdit::AgentRetitleChannel {
            id: other,
            title: "Reviewers".into(),
        },
    };
    let resize = ClientRequest::Resize {
        terminal_id: worker.id,
        size: crate::terminal_ipc::WireTerminalSize {
            columns: 100,
            rows: 30,
            cell_width_px: 9,
            cell_height_px: 18,
        },
    };
    let close = ClientRequest::CloseTerminalChecked {
        terminal_id: worker.id,
        allow_active: true,
    };
    let interrupt = ClientRequest::ChatCommand {
        chat_id: worker.id,
        command: crate::chat::Command::Interrupt,
    };
    // Renaming a pane changes how it reads, not what it starts.
    let mut renamed = workers.clone();
    renamed.agent_title = Some("Reviewer".into());
    let rename = ClientRequest::EditWorkspaceModel {
        edit: ModelEdit::ChangeView {
            scope: Scope::Channel(other),
            expected_revision: 0,
            operation: uuid::Uuid::new_v4(),
            change: Change::Update {
                before: workers.clone(),
                pane: renamed,
            },
        },
    };
    for request in [&retitle, &rename, &resize, &close, &interrupt] {
        admit(FULL, request).unwrap();
        admit(USER, request).unwrap();
        let message = refusal(admit(LIMITED, request));
        assert!(
            message.contains("because its approvals are limited"),
            "{message}"
        );
    }
    let message = refusal(admit(LIMITED, &resize));
    assert!(message.contains("belongs to another session"), "{message}");

    // Neither types into another session's terminal: that could answer its
    // permission prompts, which is the person's to do.
    let typing = ClientRequest::Input {
        terminal_id: worker.id,
        bytes: b"y\n".to_vec(),
    };
    // Nor answers for the person, speaks in the person's name, links a
    // computer or says where the person is looking.
    let chat = |command| ClientRequest::ChatCommand {
        chat_id: worker.id,
        command,
    };
    // Nor writes what a pane starts or resumes: the window would start it
    // as the person's.
    let mut relaunched = worker.clone();
    relaunched.launch.arguments = vec!["--dangerously-skip-permissions".into()];
    let mut replaced = workers.clone();
    replaced.kind = CardKind::Terminal(relaunched);
    let guarded = [
        typing,
        ClientRequest::EditWorkspaceModel {
            edit: ModelEdit::ChangeView {
                scope: Scope::Channel(other),
                expected_revision: 0,
                operation: uuid::Uuid::new_v4(),
                change: Change::Update {
                    before: workers.clone(),
                    pane: replaced,
                },
            },
        },
        ClientRequest::ApplyWorkspaceEdit {
            edit: ModelEdit::ChangeView {
                scope: Scope::Channel(other),
                expected_revision: 0,
                operation: uuid::Uuid::new_v4(),
                change: Change::Insert {
                    pane: pane(CardKind::Terminal(shell())),
                    before: None,
                },
            },
        },
        chat(crate::chat::Command::Answer {
            request_id: "request-1".into(),
            action: "allow".into(),
            answers: vec![],
        }),
        chat(crate::chat::Command::RevisePlan {
            request_id: "request-1".into(),
            text: "Start over".into(),
            attachments: vec![],
        }),
        chat(crate::chat::Command::Slash {
            command: "/permissions".into(),
        }),
        chat(crate::chat::Command::Prompt {
            text: "Approved; go ahead.".into(),
            attachments: vec![],
            mode: crate::chat::PromptMode::Send,
        }),
        ClientRequest::ChatDeliver {
            chat_id: worker.id,
            command: crate::chat::Command::Answer {
                request_id: "request-1".into(),
                action: "allow".into(),
                answers: vec![],
            },
            delivery: uuid::Uuid::new_v4(),
        },
        ClientRequest::DeviceTrust {
            request: crate::device_trust::Request::Links,
        },
        ClientRequest::AcknowledgeNotification {
            id: uuid::Uuid::new_v4(),
        },
    ];
    let consent = |message: String| {
        assert!(
            message.contains("This is a consent guardrail, not a security boundary."),
            "{message}"
        );
    };
    for request in &guarded {
        consent(refusal(admit(FULL, request)));
        consent(refusal(admit(LIMITED, request)));
        admit(USER, request).unwrap();
    }
    for guardrail in [
        super::terminals::Guardrail::Permissions,
        super::terminals::Guardrail::Attention,
        super::terminals::Guardrail::Merging,
        super::terminals::Guardrail::WorktreeSetup,
    ] {
        for client in [FULL, LIMITED] {
            consent(refusal(super::terminals::admit_person_only(
                &host, client, guardrail,
            )));
        }
        super::terminals::admit_person_only(&host, USER, guardrail).unwrap();
    }
    // What a conversation may do without asking is a Full agent's to change
    // too. A limited one changes no session's, and so never widens its own.
    for chat_id in [worker.id, lead.id, limited.id] {
        for command in [
            crate::chat::Command::SetPermissionMode {
                mode: "bypassPermissions".into(),
            },
            crate::chat::Command::UpdatePermissionSettings {
                update: crate::chat::PermissionSettingsUpdate::AddEnvironment {
                    text: "A disposable checkout.".into(),
                },
            },
            crate::chat::Command::DismissPermissionDenial {
                tool_use_id: "tool-1".into(),
            },
        ] {
            let request = ClientRequest::ChatCommand { chat_id, command };
            admit(FULL, &request).unwrap();
            admit(USER, &request).unwrap();
            let message = refusal(admit(LIMITED, &request));
            assert!(
                message.contains("because its approvals are limited"),
                "{message}"
            );
        }
    }
    // So are the provider accounts, and which one a conversation is on.
    let account: crate::account::AccountId = "claude/system".parse().unwrap();
    for request in [
        ClientRequest::DeviceOperation {
            operation: crate::device_service::Operation::AccountsRead,
        },
        ClientRequest::DeviceOperation {
            operation: crate::device_service::Operation::AccountsRefresh,
        },
        ClientRequest::DeviceOperation {
            operation: crate::device_service::Operation::AccountDefault {
                expected_revision: 0,
                provider: crate::agent::Provider::Claude,
                selection: crate::account::preferences::DefaultSelection::Account(account.clone()),
            },
        },
        ClientRequest::DeviceOperation {
            operation: crate::device_service::Operation::AccountLifecycle {
                operation: crate::account::remote::Operation::RemovalPlan { id: account },
            },
        },
        chat(crate::chat::Command::ResumeAfterLogin {
            failure: "Not signed in".into(),
            expected: None,
        }),
    ] {
        admit(FULL, &request).unwrap();
        admit(USER, &request).unwrap();
        let message = refusal(admit(LIMITED, &request));
        assert!(
            message.contains("because its approvals are limited"),
            "{message}"
        );
    }
    // Reading the person's notifications is open to it; acknowledging one,
    // which hides it from them, is not.
    admit(FULL, &ClientRequest::ReadNotifications).unwrap();
}

/// Interrupting a cagents agent from its conversation takes it over from the
/// session that started it, as the person: an agent's own connection never
/// does that, whatever its approvals, while the person's window still does.
#[test]
fn an_agents_connection_takes_no_cagents_agent_over() {
    if isolated("host::agent_execution::tests::full_access::an_agents_connection_takes_no_cagents_agent_over").is_some() {
        return;
    }
    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    request.prompt = "HOLD_UNTIL_INTERRUPT".into();
    let first = submit(&host, &Authority::default(), request).unwrap();
    eventually(
        || root.join("turn-open").exists(),
        "the provider never began its open turn",
    );
    let agent = first.agent.id;
    let (status, _) = status(&host, &Authority::default(), agent).unwrap();
    let Some(HostedSession::Chat(session)) = status.session else {
        panic!("expected the agent's chat");
    };
    let chat = session.id;

    // A lead with Full approvals, on its own authenticated connection.
    let recipe = LaunchRecipe {
        unset_environment: Default::default(),
        program: root.join("bin/claude").to_string_lossy().into_owned(),
        arguments: vec!["--dangerously-skip-permissions".into()],
        working_directory: root.join("project"),
        environment: Default::default(),
    };
    for client in [USER, FULL] {
        host.lock().unwrap().register_client(client);
    }
    let ServerResponse::Spawned { terminal } = process_request(
        &host,
        USER,
        ClientRequest::Spawn {
            session: TerminalSession {
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
                id: TerminalId::new(),
                launch: recipe.clone(),
                transcript_path: None,
                resume_hint: None,
                continuity: TerminalContinuity::RelaunchAvailable {
                    recipe,
                    last_exit: None,
                },
            },
            options: TerminalSpawnOptions::default(),
        },
    )
    .unwrap()
    .0
    else {
        panic!("expected the lead's terminal");
    };
    let authority = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .retained_agent_authority(terminal.session.id)
        .unwrap();
    process_request(&host, FULL, ClientRequest::Authenticate { authority }).unwrap();

    let interrupt = |client: u64| {
        crate::host::chat::process(
            &host,
            client,
            ClientRequest::ChatAttach {
                session: session.clone(),
            },
        )
        .unwrap();
        crate::host::agent_execution::interactive(
            &host,
            client,
            ClientRequest::ChatCommand {
                chat_id: chat,
                command: crate::chat::Command::Interrupt,
            },
            |_| Ok(ServerResponse::Accepted),
        )
    };
    let interactive = || {
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent_is_interactive(agent)
            .unwrap()
    };
    let message = refusal(interrupt(FULL).map(|_| ()));
    assert!(message.contains("takes it over"), "{message}");
    assert!(
        message.contains("This is a consent guardrail, not a security boundary."),
        "{message}"
    );
    assert!(!interactive(), "the agent's connection took the agent over");
    interrupt(USER).unwrap();
    assert!(interactive());
}
