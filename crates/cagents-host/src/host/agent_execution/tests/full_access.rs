//! What an agent's own connection reaches beyond its lineage. One with Full
//! approvals runs as the person's user with nothing asking it, so it changes
//! other sessions and the workspace too, as the agent it is; one whose
//! approvals are limited does not, and is told why. Neither takes the
//! person's consent, and the person keeps everything.
use super::*;
use crate::{
    agent_execution::directory,
    host::{client::process_request, model::Widening},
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
/// A linked computer's session, whose own approvals are Full.
const LINKED: u64 = 4;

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
    // It removes a worktree, by the plan the person would confirm.
    let remove = ClientRequest::Work(crate::work::Request::Remove(Box::new(
        crate::work::Removal {
            scope: crate::work::Scope::All,
            item: "fix/login".into(),
            token: "token".into(),
            keep: crate::work::Keep::Snapshot,
            delete_branch: false,
        },
    )));
    for request in [&retitle, &rename, &resize, &close, &interrupt, &remove] {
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

    // The full one types there as well, though that can answer a permission
    // prompt. A limited one doesn't, so it can't have a session with Full
    // approvals act for it either, nor does a linked computer's session.
    host.lock().unwrap().register_client(LINKED);
    let token = host.lock().unwrap().peers.issue(
        LINKED,
        uuid::Uuid::new_v4(),
        crate::agent_execution::Lineage(TerminalId::new()),
        crate::agent_execution::permission::Ceiling::confirmed(
            crate::agent::Provider::Claude,
            Some("bypassPermissions"),
        ),
    );
    request_as(
        LINKED,
        ClientRequest::Authenticate {
            authority: Authority::session(token),
        },
    )
    .unwrap();
    for (terminal_id, clients) in [
        (worker.id, &[LIMITED, LINKED][..]),
        (lead.id, &[LIMITED, LINKED][..]),
        (limited.id, &[LINKED][..]),
    ] {
        for request in [
            ClientRequest::Input {
                terminal_id,
                bytes: b"y\n".to_vec(),
            },
            ClientRequest::Paste {
                terminal_id,
                text: "y".into(),
                origin: crate::terminal::PasteOrigin::Clipboard,
            },
        ] {
            admit(FULL, &request).unwrap();
            admit(USER, &request).unwrap();
            for &client in clients {
                let message = refusal(admit(client, &request));
                assert!(message.contains("belongs to another session"), "{message}");
                assert!(message.contains("`cagents send`"), "{message}");
            }
        }
    }
    // Neither answers for the person, speaks in the person's name, links a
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
            let message = refusal(admit(LINKED, &request));
            assert!(message.contains("only read terminals"), "{message}");
        }
    }
    // So are the provider accounts, and which one a conversation is on.
    let account: crate::account::AccountId = "claude/system".parse().unwrap();
    // Changing one has an admission of its own, which a linked computer's
    // session doesn't pass either.
    let message = refusal(
        request_as(
            LINKED,
            ClientRequest::DeviceOperation {
                operation: crate::device_service::Operation::AccountLifecycle {
                    operation: crate::account::remote::Operation::Remove {
                        id: account.clone(),
                    },
                },
            },
        )
        .map(|_| ()),
    );
    assert!(message.contains("only read terminals"), "{message}");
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
    // It may merge a pull request, ask about that, bring a removed worktree
    // back and approve a project's setup commands, as the person may.
    for client in [FULL, USER] {
        super::terminals::admit_person_or_full(&host, client).unwrap();
    }
    let message = refusal(super::terminals::admit_person_or_full(&host, LIMITED));
    assert!(
        message.contains("because its approvals are limited"),
        "{message}"
    );
    // It says what the person can do about it.
    assert!(
        message.contains("ask the person to do this, or to give this agent Full approvals"),
        "{message}"
    );
    // The log names each such act once, when it is over, with what came of it:
    // not the check before it, nor what the person does.
    let log = root.join("acts.log");
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(std::sync::Arc::new(std::fs::File::create(&log).unwrap()))
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        use super::terminals::{Act, Outcome};
        admit(FULL, &ClientRequest::ChatCapacityInspect).unwrap();
        admit(FULL, &remove).unwrap();
        super::terminals::admit_person_or_full(&host, FULL).unwrap();
        for outcome in [Outcome::Done, Outcome::Refused, Outcome::Unknown] {
            for client in [FULL, USER] {
                Act::begin(&host, client, "merge_pull_request", "o/r#7".into()).end(outcome);
            }
        }
    });
    let log = std::fs::read_to_string(log).unwrap();
    let lines = log.lines().collect::<Vec<_>>();
    assert_eq!(lines.len(), 3, "{log}");
    for (line, outcome) in lines.iter().zip(["done", "refused", "unknown"]) {
        for part in [
            "agent_lineage=",
            "request=\"merge_pull_request\"",
            "subject=\"o/r#7\"",
            &format!("outcome=\"{outcome}\""),
        ] {
            assert!(line.contains(part), "{line}");
        }
    }
    // Reading the person's notifications is open to it; acknowledging one,
    // which hides it from them, is not.
    admit(FULL, &ClientRequest::ReadNotifications).unwrap();
}

/// The person takes a cagents agent over by interrupting it from its
/// conversation. An agent with Full approvals interrupts it too, and leaves it
/// with the session that started it; no other agent's connection does.
#[test]
fn a_full_agent_operates_a_cagents_agent_without_taking_it_over() {
    if isolated("host::agent_execution::tests::full_access::a_full_agent_operates_a_cagents_agent_without_taking_it_over").is_some() {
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
    for client in [USER, FULL, LIMITED, LINKED] {
        host.lock().unwrap().register_client(client);
    }
    let asking = LaunchRecipe {
        arguments: vec!["--permission-mode".into(), "default".into()],
        ..recipe.clone()
    };
    for (client, recipe) in [(FULL, recipe), (LIMITED, asking)] {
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
            panic!("expected the agent's terminal");
        };
        let authority = registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .retained_agent_authority(terminal.session.id)
            .unwrap();
        process_request(&host, client, ClientRequest::Authenticate { authority }).unwrap();
    }
    let token = host.lock().unwrap().peers.issue(
        LINKED,
        uuid::Uuid::new_v4(),
        crate::agent_execution::Lineage(TerminalId::new()),
        crate::agent_execution::permission::Ceiling::confirmed(
            crate::agent::Provider::Claude,
            Some("bypassPermissions"),
        ),
    );
    process_request(
        &host,
        LINKED,
        ClientRequest::Authenticate {
            authority: Authority::session(token),
        },
    )
    .unwrap();

    let operate = |client: u64, command: crate::chat::Command| {
        crate::host::agent_execution::interactive(
            &host,
            client,
            ClientRequest::ChatCommand {
                chat_id: chat,
                command,
            },
            |_| Ok(ServerResponse::Accepted),
        )
        .map(|_| ())
    };
    let interactive = || {
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent_is_interactive(agent)
            .unwrap()
    };
    let owner = || {
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent(agent)
            .unwrap()
            .origin
    };
    let commands = || {
        [
            crate::chat::Command::SetPermissionMode {
                mode: "plan".into(),
            },
            crate::chat::Command::Interrupt,
        ]
    };
    // Only what the connection is attached to, as for the person's window.
    let error = operate(FULL, crate::chat::Command::Interrupt).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::TerminalUnavailable);
    for client in [USER, FULL, LIMITED, LINKED] {
        crate::host::chat::process(
            &host,
            client,
            ClientRequest::ChatAttach {
                session: session.clone(),
            },
        )
        .unwrap();
    }
    for command in commands() {
        let message = refusal(operate(LIMITED, command.clone()));
        assert!(
            message.contains("because its approvals are limited"),
            "{message}"
        );
        let message = refusal(operate(LINKED, command.clone()));
        assert!(message.contains("only read terminals"), "{message}");
        operate(FULL, command).unwrap();
        assert!(!interactive(), "the agent's connection took the agent over");
        assert_eq!(owner(), Origin::User);
    }
    // Its owner's controls still work, and the person's stop takes it over.
    process(
        &host,
        Authority::default(),
        Operation::Control {
            agent,
            command: Control::Interrupt {
                including_subagents: false,
            },
        },
    )
    .unwrap();
    assert!(!interactive());
    operate(USER, crate::chat::Command::Interrupt).unwrap();
    assert!(interactive());
}

/// A Full agent that stops an agent whose provider still starts withdraws its
/// prompt, as the owner's interrupt does, and leaves the agent usable to its
/// owner.
#[test]
fn a_full_agents_interrupt_withdraws_a_prompt_its_provider_has_not_taken() {
    if isolated("host::agent_execution::tests::full_access::a_full_agents_interrupt_withdraws_a_prompt_its_provider_has_not_taken").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    hold_provider_initialization(&root);
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    await_undelivered(&host, &accepted);
    let agent = accepted.agent.id;
    let (status, _) = status(&host, &Authority::default(), agent).unwrap();
    let Some(HostedSession::Chat(session)) = status.session else {
        panic!("expected the agent's chat");
    };
    host.lock().unwrap().register_client(FULL);
    let recipe = LaunchRecipe {
        unset_environment: Default::default(),
        program: root.join("bin/claude").to_string_lossy().into_owned(),
        arguments: vec!["--dangerously-skip-permissions".into()],
        working_directory: root.join("project"),
        environment: Default::default(),
    };
    let lead = TerminalId::new();
    process_request(
        &host,
        USER,
        ClientRequest::Spawn {
            session: TerminalSession {
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
                id: lead,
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
    .unwrap();
    let authority = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .retained_agent_authority(lead)
        .unwrap();
    process_request(&host, FULL, ClientRequest::Authenticate { authority }).unwrap();
    crate::host::chat::process(
        &host,
        FULL,
        ClientRequest::ChatAttach {
            session: session.clone(),
        },
    )
    .unwrap();
    crate::host::agent_execution::interactive(
        &host,
        FULL,
        ClientRequest::ChatCommand {
            chat_id: session.id,
            command: crate::chat::Command::Interrupt,
        },
        |_| -> Result<ServerResponse, ProtocolError> {
            panic!("a withdrawn prompt has no turn to interrupt")
        },
    )
    .unwrap();
    assert_withdrawn(&host, accepted.run.id);
    assert!(
        !registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent_is_interactive(agent)
            .unwrap()
    );
    std::fs::write(root.join("initialize-release"), "").unwrap();
}

/// Starts an agent in `mode` with `prompt`, as `request` says otherwise.
fn started(
    host: &SharedHost,
    request: &Submit,
    authority: &Authority,
    key: &str,
    mode: &str,
    prompt: &str,
) -> Accepted {
    let mut request = request.clone();
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.permission_mode = Some(mode.into());
    request.prompt = prompt.into();
    request.idempotency_key = key.into();
    submit(host, authority, request).unwrap()
}

/// Starts an agent in `mode` that is done with its task, to act as.
fn at_rest(host: &SharedHost, request: &Submit, key: &str, mode: &str) -> Accepted {
    let accepted = started(host, request, &Authority::default(), key, mode, "At rest");
    assert_eq!(settled(host, accepted.run.id).state, State::Succeeded);
    accepted
}

/// Connects the person, and an agent with Full approvals that owns nothing.
/// Returns that agent's own authority.
fn connect_a_full_agent(host: &SharedHost, request: &Submit) -> Authority {
    for client in [USER, FULL] {
        host.lock().unwrap().register_client(client);
    }
    let widener = at_rest(host, request, "widener", "bypassPermissions");
    let authority = agent_authority(host, widener.agent.id);
    process_request(
        host,
        FULL,
        ClientRequest::Authenticate {
            authority: authority.clone(),
        },
    )
    .unwrap();
    authority
}

fn follow_up(
    host: &SharedHost,
    authority: &Authority,
    agent: AgentId,
    key: &str,
) -> Result<Accepted, crate::agent_execution::AcceptanceError> {
    submit(
        host,
        authority,
        Submit {
            name: None,
            destination: Destination::Existing(agent),
            prompt: "Go on".into(),
            idempotency_key: key.into(),
        },
    )
}

fn agent_chat(host: &SharedHost, agent: AgentId) -> crate::chat::Session {
    let session = registry(host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(agent)
        .unwrap()
        .session;
    let Some(HostedSession::Chat(session)) = session else {
        panic!("expected the agent's chat");
    };
    session
}

/// `client` gives the conversation of `agent` `command`, which the
/// conversation answers with `answer`.
fn change(
    host: &SharedHost,
    client: u64,
    agent: AgentId,
    command: crate::chat::Command,
    answer: Result<(), &str>,
) {
    let session = agent_chat(host, agent);
    let chat_id = session.id;
    crate::host::chat::process(host, client, ClientRequest::ChatAttach { session }).unwrap();
    let refused = answer.is_err();
    let answered = crate::host::agent_execution::interactive(
        host,
        client,
        ClientRequest::ChatCommand { chat_id, command },
        |_| {
            answer.map(|()| ServerResponse::Accepted).map_err(|why| {
                ProtocolError::new(ProtocolErrorCode::TerminalUnavailable, why, true)
            })
        },
    );
    assert_eq!(answered.is_err(), refused, "{answered:?}");
}

fn choose_mode(host: &SharedHost, client: u64, agent: AgentId, mode: &str) {
    let mode = crate::chat::Command::SetPermissionMode { mode: mode.into() };
    change(host, client, agent, mode, Ok(()));
}

fn widening_of(host: &SharedHost, agent: AgentId) -> Option<Widening> {
    registry(host)
        .unwrap()
        .lock()
        .unwrap()
        .agent_widening(agent)
        .unwrap()
}

fn answer(host: &SharedHost, authority: &Authority, agent: AgentId, id: &str, action: &str) {
    process(
        host,
        authority.clone(),
        Operation::Control {
            agent,
            command: Control::Answer {
                request_id: id.into(),
                action: action.into(),
                answers: Vec::new(),
            },
        },
    )
    .unwrap();
}

fn assert_takes_nothing(error: &str) {
    // True as well of an owner whose approvals can't be read.
    assert!(error.contains("aren't known to cover"), "{error}");
    assert!(error.contains("no more prompts or answers"), "{error}");
}

/// A session that may do less than an agent of its own does nothing through
/// it: once an agent with Full approvals widens it, its owner's next prompt and
/// its answers are refused, until the person chooses its mode. What the owner
/// had waiting by then still goes. An owner with Full approvals goes on.
#[test]
fn a_limited_owner_directs_no_agent_that_another_agent_widened() {
    if isolated("host::agent_execution::tests::full_access::a_limited_owner_directs_no_agent_that_another_agent_widened").is_some() {
        return;
    }
    let (host, request, _path) = fixture();
    let spawn = |authority: &Authority, key: &str, mode: &str, prompt: &str| {
        started(&host, &request, authority, key, mode, prompt)
    };
    let follow_up =
        |authority: &Authority, agent, key: &str| follow_up(&host, authority, agent, key);
    let owner =
        |key: &str, mode| agent_authority(&host, at_rest(&host, &request, key, mode).agent.id);
    let limited = owner("limited", "default");
    let full = owner("full", "bypassPermissions");
    let lead = connect_a_full_agent(&host, &request);
    let choose = |client, agent, mode: &str| choose_mode(&host, client, agent, mode);
    let widened = |agent| widening_of(&host, agent).is_some();

    let child = spawn(&limited, "child", "default", "ASK_PERMISSION");
    let agent = child.agent.id;
    let asked = pending(&host, &limited, agent);
    let waiting = follow_up(&limited, agent, "waiting").unwrap();
    // A mode the owner may give takes nothing from it.
    choose(FULL, agent, "plan");
    assert!(!widened(agent));
    choose(FULL, agent, "bypassPermissions");
    assert!(widened(agent));

    let error = follow_up(&limited, agent, "next").unwrap_err();
    assert_takes_nothing(&format!("{error:?}"));
    let deny = |authority: &Authority| {
        process(
            &host,
            authority.clone(),
            Operation::Control {
                agent,
                command: Control::Answer {
                    request_id: asked[0].id.clone(),
                    action: "deny".into(),
                    answers: Vec::new(),
                },
            },
        )
    };
    assert_takes_nothing(&deny(&limited).unwrap_err());
    deny(&Authority::default()).unwrap();
    assert_eq!(settled(&host, child.run.id).state, State::Succeeded);
    let waited = settled(&host, waiting.run.id);
    assert_eq!(waited.state, State::Succeeded, "{waited:?}");
    // Nothing of it reads as the person's doing.
    assert!(
        !registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent_is_interactive(agent)
            .unwrap()
    );

    // The person's choice of its mode is theirs, and its owner goes on.
    choose(USER, agent, "default");
    assert!(!widened(agent));
    let next = follow_up(&limited, agent, "after").unwrap();
    assert_eq!(settled(&host, next.run.id).state, State::Succeeded);

    // An approved plan leaves the agent in the mode it was approved into, so
    // that answer widens it as choosing the mode does.
    for (action, widens) in [("approve:manual", false), ("approve:acceptEdits", true)] {
        let planning = spawn(&limited, action, "default", "ASK_PLAN");
        let agent = planning.agent.id;
        let plan = pending(&host, &limited, agent).remove(0);
        process(
            &host,
            lead.clone(),
            Operation::Control {
                agent,
                command: Control::Answer {
                    request_id: plan.id,
                    action: action.into(),
                    answers: Vec::new(),
                },
            },
        )
        .unwrap();
        assert_eq!(widened(agent), widens, "{action}");
        assert_eq!(settled(&host, planning.run.id).state, State::Succeeded);
        let key = format!("after {action}");
        assert_eq!(follow_up(&limited, agent, &key).is_err(), widens);
        if widens {
            // Any agent that may choose its mode gives it back too.
            choose(FULL, agent, "default");
            let next = follow_up(&limited, agent, "given back").unwrap();
            assert_eq!(settled(&host, next.run.id).state, State::Succeeded);
        }
    }

    let kept = spawn(&full, "kept", "default", "ASK_PERMISSION");
    let agent = kept.agent.id;
    let asked = pending(&host, &full, agent).remove(0);
    choose(FULL, agent, "bypassPermissions");
    assert!(widened(agent));
    answer(&host, &full, agent, &asked.id, "deny");
    assert_eq!(settled(&host, kept.run.id).state, State::Succeeded);
    let next = follow_up(&full, agent, "kept again").unwrap();
    assert_eq!(settled(&host, next.run.id).state, State::Succeeded);
}

/// An answer that lasts as long as the conversation, and a rule added to it,
/// widen a limited owner's agent whatever mode it is given later. One that
/// ends with its request, or takes away, does not.
#[test]
fn a_lasting_answer_or_rule_from_another_agent_widens_a_limited_owners_child() {
    use crate::chat::{Command, PermissionBehavior, PermissionSettingsUpdate};
    if isolated("host::agent_execution::tests::full_access::a_lasting_answer_or_rule_from_another_agent_widens_a_limited_owners_child").is_some() {
        return;
    }
    let (host, request, _path) = fixture();
    let limited = agent_authority(
        &host,
        at_rest(&host, &request, "limited", "default").agent.id,
    );
    let lead = connect_a_full_agent(&host, &request);
    let directed_by_its_owner = |agent: AgentId, widened: bool| {
        // The rules stay where another mode is chosen, so what they allow does.
        choose_mode(&host, FULL, agent, "default");
        let rules = widened.then_some(Widening::Rules);
        assert_eq!(widening_of(&host, agent), rules);
        let next = follow_up(&host, &limited, agent, &format!("next for {agent}"));
        match next {
            Ok(next) => {
                assert!(!widened);
                assert_eq!(settled(&host, next.run.id).state, State::Succeeded);
            }
            Err(error) => {
                assert!(widened, "{error:?}");
                assert_takes_nothing(&format!("{error:?}"));
            }
        }
    };

    for (action, widens) in [("allow", false), ("deny", false), ("allow_session", true)] {
        let child = started(
            &host,
            &request,
            &limited,
            action,
            "default",
            "ASK_LASTING_PERMISSION",
        );
        let agent = child.agent.id;
        let asked = pending(&host, &limited, agent).remove(0);
        answer(&host, &lead, agent, &asked.id, action);
        assert_eq!(
            widening_of(&host, agent),
            widens.then_some(Widening::Rules),
            "{action}"
        );
        assert_eq!(settled(&host, child.run.id).state, State::Succeeded);
        directed_by_its_owner(agent, widens);
    }

    for (behavior, widens) in [
        (PermissionBehavior::Deny, false),
        (PermissionBehavior::Allow, true),
    ] {
        let key = format!("rule {behavior:?}");
        let child = started(&host, &request, &limited, &key, "default", "Ruled");
        assert_eq!(settled(&host, child.run.id).state, State::Succeeded);
        let agent = child.agent.id;
        let update = PermissionSettingsUpdate::AddRule {
            behavior,
            rule: "Bash(true)".into(),
        };
        let command = Command::UpdatePermissionSettings { update };
        change(&host, FULL, agent, command, Ok(()));
        assert_eq!(widening_of(&host, agent).is_some(), widens, "{key}");
        directed_by_its_owner(agent, widens);
    }
}

/// A saved command run on an agent is its owner's prompt like any other. What
/// another agent let that agent do shows in no mode, and still ends them.
#[test]
fn a_limited_owner_runs_no_saved_command_on_an_agent_that_was_given_rules() {
    use crate::{
        chat::{Command, PermissionBehavior, PermissionSettingsUpdate},
        commands::{
            Accepts, Accounts, Definition, Request, Response, RunError, RunOutcome, RunRequest,
            Session, Variant,
        },
    };
    if isolated("host::agent_execution::tests::full_access::a_limited_owner_runs_no_saved_command_on_an_agent_that_was_given_rules").is_some() {
        return;
    }
    let (host, request, _path) = fixture();
    let limited = agent_authority(
        &host,
        at_rest(&host, &request, "limited", "default").agent.id,
    );
    connect_a_full_agent(&host, &request);
    let child = started(&host, &request, &limited, "child", "default", "Child");
    assert_eq!(settled(&host, child.run.id).state, State::Succeeded);
    let agent = child.agent.id;

    let ask = |authority: &Authority, operation| {
        let authority = authority.clone();
        let asked = ClientRequest::Command {
            authority,
            operation,
        };
        let ServerResponse::Command(response) = process_request(&host, USER, asked).unwrap().0
        else {
            panic!("expected a saved command reply");
        };
        response
    };
    let command = uuid::Uuid::new_v4();
    let definition = Definition {
        name: "Go on".into(),
        description: String::new(),
        accepts: Accepts::Nothing,
        prompt: "Go on".into(),
        input_label: None,
        variants: vec![Variant {
            provider: crate::agent::Provider::Claude,
            model: None,
            reasoning_effort: None,
            permission_mode: None,
        }],
        accounts: Accounts::Auto,
        session: Session::Background,
    };
    let created = ask(
        &Authority::default(),
        Request::Create {
            request: command,
            definition,
        },
    );
    assert!(matches!(created, Response::Command(_)), "{created:?}");
    let run = || {
        ask(
            &limited,
            Request::Run(RunRequest {
                command,
                revision: 1,
                subject: None,
                input: None,
                project: None,
                agent: Some(agent),
                idempotency_key: uuid::Uuid::new_v4(),
                account: None,
            }),
        )
    };

    let response = run();
    let Response::Run(outcome) = response else {
        panic!("the owner may run it on its own agent: {response:?}");
    };
    let RunOutcome::Started(first) = *outcome else {
        panic!("expected the command to start");
    };
    assert_eq!(settled(&host, first.id).state, State::Succeeded);

    let update = PermissionSettingsUpdate::AddRule {
        behavior: PermissionBehavior::Allow,
        rule: "Bash(true)".into(),
    };
    let command = Command::UpdatePermissionSettings { update };
    change(&host, FULL, agent, command, Ok(()));
    let response = run();
    let Response::Refused(RunError::PermissionDenied(why)) = response else {
        panic!("the agent takes no more commands from its owner: {response:?}");
    };
    assert_takes_nothing(&why);
}

/// An agent another one widened goes on with what the person, other sessions
/// and its owner asked of it while that owner is away. Only what the owner asks
/// next is held to the approvals it then has.
#[test]
fn a_widened_agent_goes_on_while_its_owner_is_away() {
    use crate::agent_execution::{
        mailbox::{Handoff, Outgoing, To},
        permission::{Ceiling, Restriction},
    };
    if isolated("host::agent_execution::tests::full_access::a_widened_agent_goes_on_while_its_owner_is_away").is_some() {
        return;
    }
    let (host, request, _path) = fixture();
    let lead = connect_a_full_agent(&host, &request);
    host.lock().unwrap().register_client(LINKED);
    let peer = uuid::Uuid::new_v4();
    let lineage = crate::agent_execution::Lineage(TerminalId::new());
    registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .note_peer_lineage(peer, lineage, lineage, now())
        .unwrap();
    let connect = |ceiling| Authority::session(host.peers().issue(LINKED, peer, lineage, ceiling));
    let in_mode = |mode| Ceiling::confirmed(crate::agent::Provider::Claude, Some(mode));
    let succeeds = |run| {
        let run = settled(&host, run);
        assert_eq!(run.state, State::Succeeded, "{run:?}");
    };

    let owner = connect(in_mode("default"));
    let child = started(
        &host,
        &request,
        &owner,
        "child",
        "default",
        "ASK_PERMISSION",
    );
    let agent = child.agent.id;
    let asked = pending(&host, &Authority::default(), agent).remove(0);
    let waiting = follow_up(&host, &owner, agent, "waiting").unwrap();
    host.peers().lapse_now(LINKED);
    choose_mode(&host, FULL, agent, "bypassPermissions");
    assert!(widening_of(&host, agent).is_some());

    answer(&host, &Authority::default(), agent, &asked.id, "deny");
    succeeds(child.run.id);
    succeeds(waiting.run.id);
    let Reply::Handed(handed) = process(
        &host,
        lead,
        Operation::Deliver(Outgoing {
            to: To::Session(agent.to_string()),
            body: "From another session".into(),
            wait_ms: None,
        }),
    )
    .unwrap() else {
        panic!("expected a handed receipt");
    };
    let Some(Handoff::Run { run, .. }) = handed.agent else {
        panic!("a settled agent takes the message as a run: {handed:?}");
    };
    succeeds(run);

    let sandboxed = in_mode("bypassPermissions").restricted(Restriction::Sandbox);
    for (ceiling, key) in [(in_mode("default"), "limited"), (sandboxed, "sandboxed")] {
        let error = follow_up(&host, &connect(ceiling), agent, key).unwrap_err();
        assert_takes_nothing(&format!("{error:?}"));
    }
    let full = connect(in_mode("bypassPermissions"));
    succeeds(follow_up(&host, &full, agent, "full").unwrap().run.id);
    host.peers().lapse_now(LINKED);
    let person = Authority::default();
    succeeds(follow_up(&host, &person, agent, "person").unwrap().run.id);
    assert!(widening_of(&host, agent).is_some());
}

/// A change its conversation refused leaves an agent as its owner had it. One
/// that gave no answer may have been made, so what it gave counts, and what it
/// would have taken away counts too.
#[test]
fn a_change_that_gave_no_answer_counts_as_made_where_that_gives_more() {
    use crate::chat::failure::COMMAND_UNACKNOWLEDGED;
    if isolated("host::agent_execution::tests::full_access::a_change_that_gave_no_answer_counts_as_made_where_that_gives_more").is_some() {
        return;
    }
    let (host, request, _path) = fixture();
    let limited = agent_authority(
        &host,
        at_rest(&host, &request, "limited", "default").agent.id,
    );
    connect_a_full_agent(&host, &request);
    let child = started(&host, &request, &limited, "child", "default", "Child");
    assert_eq!(settled(&host, child.run.id).state, State::Succeeded);
    let agent = child.agent.id;
    let bypass = || Some(Widening::Mode("bypassPermissions".into()));
    for (mode, answer, kept) in [
        ("bypassPermissions", Err("The provider refused it"), None),
        ("bypassPermissions", Err(COMMAND_UNACKNOWLEDGED), bypass()),
        ("default", Err("The provider refused it"), bypass()),
        ("default", Err(COMMAND_UNACKNOWLEDGED), bypass()),
        ("default", Ok(()), Some(Widening::Mode("default".into()))),
    ] {
        let command = crate::chat::Command::SetPermissionMode { mode: mode.into() };
        change(&host, FULL, agent, command, answer);
        assert_eq!(widening_of(&host, agent), kept, "{mode} {answer:?}");
    }
}

/// Only a connection that is the person's or an agent's operates an agent as
/// one: not a process that hasn't said which session it is, one that relays a
/// linked computer's mail, or cagents' own work.
#[test]
fn a_connection_that_is_nobodys_operates_no_agent() {
    use crate::host::agent_execution::{
        EXECUTION_CLIENT,
        ownership::{Operator, operator},
    };
    const UNPROVED: u64 = 5;
    const RELAY: u64 = 6;
    let host = crate::host::service::test_host();
    {
        let mut state = host.lock().unwrap();
        for client in [USER, UNPROVED, RELAY] {
            state.register_client(client);
        }
        state.record_client_peer(UNPROVED, None, true, None);
    }
    host.peers().lock().issue_relay(RELAY, uuid::Uuid::new_v4());
    assert_eq!(operator(&host, USER).unwrap(), Operator::Person);
    for client in [UNPROVED, RELAY, EXECUTION_CLIENT] {
        let error = operator(&host, client).unwrap_err();
        assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
    }
}

/// With Full approvals an agent reads, answers, stops and closes an agent of
/// another session, also once a person took that one over, and leaves it its
/// owner's. One whose approvals are limited does none of it, and neither does
/// one whose own session ended.
#[test]
fn a_full_agent_answers_stops_and_closes_any_sessions_agent() {
    if isolated("host::agent_execution::tests::full_access::a_full_agent_answers_stops_and_closes_any_sessions_agent").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    let person = Authority::default();
    let start = |authority: &Authority, key: &str, mode: &str, prompt: &str| {
        let mut request = request.clone();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.permission_mode = Some(mode.into());
        request.prompt = prompt.into();
        request.idempotency_key = key.into();
        submit(&host, authority, request).unwrap()
    };
    let session = |key: &str, mode: &str| {
        let accepted = start(&person, key, mode, key);
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        (accepted.agent.id, agent_authority(&host, accepted.agent.id))
    };
    let (lead_agent, lead) = session("lead", "bypassPermissions");
    let (limited_agent, limited) = session("limited", "default");
    let (_, owner) = session("owner", "default");
    let courier = mailbox::Courier::start(&host).unwrap();

    let turn_opens = || {
        eventually(
            || root.join("turn-open").exists(),
            "the provider never began its open turn",
        );
    };
    let worker = start(&owner, "worker", "default", "HOLD_UNTIL_INTERRUPT");
    turn_opens();
    let agent = worker.agent.id;
    let origin = worker.agent.origin.clone();
    let prompt = |text: &str| {
        submit(
            &host,
            &owner,
            Submit {
                name: None,
                destination: Destination::Existing(agent),
                prompt: text.into(),
                idempotency_key: text.into(),
            },
        )
        .unwrap()
        .run
        .id
    };
    let waiting = prompt("ASK_PERMISSION next");

    let stop = || Operation::Control {
        agent,
        command: Control::Interrupt {
            including_subagents: false,
        },
    };
    for operation in [
        Operation::Status(agent),
        Operation::Run(worker.run.id),
        Operation::Requests(agent),
        Operation::Close(agent),
        stop(),
    ] {
        let error = process(&host, limited.clone(), operation).unwrap_err();
        assert!(
            error.contains("does not own") && error.contains("approvals are limited"),
            "{error}"
        );
    }
    for operation in [Operation::Status(agent), Operation::Run(worker.run.id)] {
        let reply = process(&host, lead.clone(), operation);
        assert!(matches!(reply, Ok(Reply::Status { .. })), "{reply:?}");
    }

    // Its stop ends the turn alone, as the person's in the pane does: what
    // the owner had waiting runs next, and the owner reads who stopped it.
    let interrupted = interrupt(&host, &lead, agent, false).unwrap();
    assert!(interrupted.withdrawn.is_empty(), "{interrupted:?}");
    assert_eq!(interrupted.next, Some(waiting));
    let stopped = settled(&host, worker.run.id);
    assert_eq!(stopped.state, State::Cancelled, "{stopped:?}");
    let said = stopped.result.diagnostic.unwrap_or_default();
    assert!(said.contains("Another agent stopped this run"), "{said}");

    let asked = pending(&host, &lead, agent);
    let allow = || Operation::Control {
        agent,
        command: Control::Answer {
            request_id: asked[0].id.clone(),
            action: "allow".into(),
            answers: Vec::new(),
        },
    };
    let error = process(&host, limited.clone(), allow()).unwrap_err();
    assert!(error.contains("does not own"), "{error}");
    process(&host, lead.clone(), allow()).unwrap();
    assert_eq!(settled(&host, waiting).state, State::Succeeded);
    // It is answered once.
    process(&host, lead.clone(), allow()).unwrap_err();
    assert_eq!(
        std::fs::read_to_string(root.join("decisions")).unwrap(),
        "allow\n"
    );

    // Taken over by a person, it is out of its limited owner's hands, not
    // out of the lead's, whose stop leaves it with the person.
    let interactive = || {
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent_is_interactive(agent)
            .unwrap()
    };
    assert!(!interactive(), "answering is no takeover");
    std::fs::remove_file(root.join("turn-open")).unwrap();
    let held = prompt("HOLD_UNTIL_INTERRUPT again");
    turn_opens();
    registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .claim_agent_interaction(agent, None)
        .unwrap();
    let error = process(&host, owner.clone(), stop()).unwrap_err();
    assert!(error.contains("took this agent over"), "{error}");
    process(&host, lead.clone(), stop()).unwrap();
    assert!(settled(&host, held).state.is_terminal());
    assert!(interactive());

    let closed = close(&host, &lead, agent).unwrap();
    assert!(closed.closed);
    assert_eq!(closed.origin, origin, "it stays its owner's");

    // Once its own session is closed, its capability reaches nothing.
    close(&host, &person, lead_agent).unwrap();
    for operation in [
        Operation::Status(limited_agent),
        Operation::Requests(limited_agent),
        Operation::Close(limited_agent),
    ] {
        process(&host, lead.clone(), operation).unwrap_err();
    }
    drop(courier);
}

/// A chat the person started has no agent record: its session ID names it to
/// an agent with Full approvals, which also closes any session, and a channel
/// with what is in it.
#[test]
fn a_full_agent_answers_a_persons_chat_and_closes_any_session_and_channel() {
    if isolated("host::agent_execution::tests::full_access::a_full_agent_answers_a_persons_chat_and_closes_any_session_and_channel").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    let project = root.join("project");
    for client in [USER, FULL, LIMITED] {
        host.lock().unwrap().register_client(client);
    }
    let request_as = |client: u64, request: ClientRequest| {
        process_request(&host, client, request).map(|(response, _, _)| response)
    };
    let connect = |client: u64, key: &str, mode: &str| {
        let mut request = request.clone();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.permission_mode = Some(mode.into());
        request.idempotency_key = key.into();
        let accepted = submit(&host, &Authority::default(), request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let authority = agent_authority(&host, accepted.agent.id);
        request_as(
            client,
            ClientRequest::Authenticate {
                authority: authority.clone(),
            },
        )
        .unwrap();
        authority
    };
    let lead = connect(FULL, "lead", "bypassPermissions");
    let limited = connect(LIMITED, "limited", "default");

    let session = chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        project.clone(),
        &Account::system(Provider::Claude),
    )
    .unwrap();
    let ServerResponse::ChatAttached { session, .. } = request_as(
        USER,
        ClientRequest::ChatStart {
            session,
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        },
    )
    .unwrap() else {
        panic!("the chat did not start");
    };
    let handle = host.lock().unwrap().chats[&session.id].handle();
    eventually(|| handle.is_ready(), "the chat never became ready");
    let prompt = |text: &str| {
        request_as(
            USER,
            ClientRequest::ChatCommand {
                chat_id: session.id,
                command: Command::Prompt {
                    text: text.into(),
                    attachments: Vec::new(),
                    mode: chat::PromptMode::Send,
                },
            },
        )
        .unwrap();
    };
    let named = AgentId::from_uuid(session.id.as_uuid());
    prompt("ASK_PERMISSION");
    let asked = pending(&host, &lead, named);
    let answer = |authority: &Authority| {
        process(
            &host,
            authority.clone(),
            Operation::Control {
                agent: named,
                command: Control::Answer {
                    request_id: asked[0].id.clone(),
                    action: "allow".into(),
                    answers: Vec::new(),
                },
            },
        )
    };
    process(&host, limited.clone(), Operation::Requests(named)).unwrap_err();
    answer(&limited).unwrap_err();
    // In the conversation itself it would be the person's answer.
    let raw = ClientRequest::ChatCommand {
        chat_id: session.id,
        command: Command::Answer {
            request_id: asked[0].id.clone(),
            action: "allow".into(),
            answers: Vec::new(),
        },
    };
    let message = refusal(super::terminals::admit(&host, FULL, &raw));
    assert!(message.contains("`cagents agent answer`"), "{message}");
    answer(&lead).unwrap();
    eventually(|| handle.is_idle(), "the answered turn never ended");
    assert_eq!(
        std::fs::read_to_string(root.join("decisions")).unwrap(),
        "allow\n"
    );
    let error = interrupt(&host, &lead, named, false).unwrap_err();
    assert!(error.contains("isn't working"), "{error}");
    prompt("HOLD_UNTIL_INTERRUPT");
    eventually(
        || root.join("turn-open").exists(),
        "the provider never began its open turn",
    );
    interrupt(&host, &limited, named, false).unwrap_err();
    interrupt(&host, &lead, named, false).unwrap();
    eventually(|| handle.is_idle(), "the turn went on");

    // The sessions a channel or project closes with, whoever started them,
    // and then the channel or project itself.
    let mut worker = request.clone();
    worker.idempotency_key = "worker".into();
    let worker = submit(&host, &limited, worker).unwrap();
    assert_eq!(settled(&host, worker.run.id).state, State::Succeeded);
    let (worker, _) = status(&host, &Authority::default(), worker.agent.id).unwrap();
    let Some(HostedSession::Chat(delegated)) = worker.session else {
        panic!("expected the agent's chat");
    };
    for closed in [&session, &delegated] {
        for request in closing_requests(closed, &project) {
            super::terminals::admit(&host, FULL, &request).unwrap();
        }
    }
    for request in closing_requests(&session, &project) {
        let message = refusal(super::terminals::admit(&host, LIMITED, &request));
        assert!(message.contains("approvals are limited"), "{message}");
    }
    let channel = ChannelId::new();
    request_as(
        USER,
        ClientRequest::EditWorkspaceModel {
            edit: ModelEdit::CreateChannel {
                id: channel,
                repository: project.clone(),
                title: "Done".into(),
                title_source: Default::default(),
                checkout: None,
            },
        },
    )
    .unwrap();
    for closed in [&session, &delegated] {
        request_as(
            FULL,
            ClientRequest::ChatAttach {
                session: closed.clone(),
            },
        )
        .unwrap();
        request_as(FULL, ClientRequest::ChatClose { chat_id: closed.id }).unwrap();
    }
    assert!(!host.lock().unwrap().chats.contains_key(&session.id));
    request_as(
        FULL,
        ClientRequest::ApplyWorkspaceEdit {
            edit: ModelEdit::DeleteChannel { id: channel },
        },
    )
    .unwrap();
}
