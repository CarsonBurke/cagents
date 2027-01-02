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
    // It links a computer, says whether agents may use it, and manages the
    // person's accounts: it could do all of that outside cagents.
    let device = |operation| ClientRequest::DeviceOperation { operation };
    let links = ClientRequest::DeviceTrust {
        request: crate::device_trust::Request::Links,
    };
    let allow = ClientRequest::DeviceTrust {
        request: crate::device_trust::Request::SetAgentsAllowed {
            device: "build-host".into(),
            allowed: true,
        },
    };
    let accounts = device(crate::device_service::Operation::AccountsRead);
    let default = device(crate::device_service::Operation::AccountDefault {
        expected_revision: 0,
        provider: crate::agent::Provider::Claude,
        selection: crate::account::preferences::DefaultSelection::Automatic,
    });
    let test = ClientRequest::SendTestMobileNotification;
    for request in [
        &retitle, &rename, &resize, &close, &interrupt, &remove, &links, &allow, &accounts,
        &default, &test,
    ] {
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

    // Neither answers for the person, changes what a conversation may do without
    // asking, speaks in the person's name or says where the person is
    // looking.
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
        chat(crate::chat::Command::SetPermissionMode {
            mode: "bypassPermissions".into(),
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
        ClientRequest::AcknowledgeNotification {
            id: uuid::Uuid::new_v4(),
        },
    ];
    let consent = |message: String| {
        // It says what to do instead, not that Full approvals would do.
        assert!(
            message.contains("`cagents ") || message.contains("Ask the person"),
            "{message}"
        );
        assert!(!message.contains("approvals are limited"), "{message}");
    };
    for request in &guarded {
        consent(refusal(admit(FULL, request)));
        consent(refusal(admit(LIMITED, request)));
        admit(USER, request).unwrap();
    }
    for guardrail in [
        super::terminals::Guardrail::Permissions,
        super::terminals::Guardrail::Attention,
        super::terminals::Guardrail::ProjectTrust,
        super::terminals::Guardrail::WorktreeCleanup,
        super::terminals::Guardrail::DaemonSettings,
        super::terminals::Guardrail::ProjectNames,
        super::terminals::Guardrail::LinkedAnswerers,
    ] {
        for client in [FULL, LIMITED] {
            consent(refusal(super::terminals::admit_person_only(
                &host, client, guardrail,
            )));
        }
        super::terminals::admit_person_only(&host, USER, guardrail).unwrap();
    }
    // It says which phones may act for the person, though it is never one.
    let phones = |client, request| crate::host::phone_access::process(&host, client, request);
    let named = "SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU".to_owned();
    for request in [
        crate::mobile::access::Request::List,
        crate::mobile::access::Request::Remove {
            phone: named.clone(),
        },
    ] {
        for client in [FULL, USER] {
            // This host keeps no record of phones to read or change.
            let error = phones(client, request.clone()).unwrap_err();
            assert_eq!(error.code, ProtocolErrorCode::Internal, "{}", error.message);
        }
        let message = refusal(phones(LIMITED, request).map(|_| ()));
        assert!(
            message.contains("because its approvals are limited"),
            "{message}"
        );
    }
    for client in [FULL, LIMITED] {
        let bridge = crate::mobile::access::Request::Connect {
            claim: crate::mobile::access::Claim::Phone(named.clone()),
        };
        consent(refusal(phones(client, bridge).map(|_| ())));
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

/// An agent with Full approvals types into the terminals other sessions'
/// agents run in, as itself. It never types where that would act as the
/// person or go on record as somebody else's words, and nobody else gets to
/// type in another session's terminal at all.
#[test]
fn a_full_agent_types_into_agents_terminals_but_never_as_someone_else() {
    if isolated("host::agent_execution::tests::full_access::a_full_agent_types_into_agents_terminals_but_never_as_someone_else").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    let project = root.join("project");
    for client in [USER, FULL, LIMITED, LINKED] {
        host.lock().unwrap().register_client(client);
    }
    let request_as = |client: u64, request: ClientRequest| {
        process_request(&host, client, request).map(|(response, _, _)| response)
    };
    let connect = |client: u64, authority: Authority| {
        request_as(client, ClientRequest::Authenticate { authority }).unwrap();
    };
    let start = |key: &str, mode: &str| {
        let mut request = request.clone();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.permission_mode = Some(mode.into());
        request.idempotency_key = key.into();
        let accepted = submit(&host, &Authority::default(), request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        accepted.agent.id
    };
    let lead = start("lead", "bypassPermissions");
    let limited = start("limited", "default");
    connect(FULL, agent_authority(&host, lead));
    connect(LIMITED, agent_authority(&host, limited));
    // It asks nothing on its own computer, which gives it no more here.
    connect(LINKED, linked_session(&host, LINKED));

    // Which computers answer the prompts here is for the person and an agent
    // with Full approvals to read, and only the person's to change.
    let answerers = |client: u64, request| {
        use crate::terminal_ipc::named::DeviceAnswerers;
        crate::host::client::ask_fixture(&host, client, DeviceAnswerers(request)).map(|_| ())
    };
    use crate::automations::prompts::remote::Answering;
    let stop = Answering::Stop {
        peer: uuid::Uuid::from_u128(1),
    };
    for client in [USER, FULL] {
        answerers(client, Answering::Read).unwrap();
    }
    host.services().prompt_offers().long_started();
    answerers(USER, stop.clone()).unwrap();
    for client in [LIMITED, LINKED] {
        refusal(answerers(client, Answering::Read));
    }
    for client in [FULL, LIMITED, LINKED] {
        refusal(answerers(client, stop.clone()));
    }

    let spawn = |program: String, arguments: &[&str]| {
        let recipe = LaunchRecipe {
            unset_environment: Default::default(),
            program,
            arguments: arguments.iter().map(|&argument| argument.into()).collect(),
            working_directory: project.clone(),
            environment: Default::default(),
        };
        let session = TerminalSession {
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
        };
        let options = TerminalSpawnOptions::default();
        match request_as(USER, ClientRequest::Spawn { session, options }).unwrap() {
            ServerResponse::Spawned { terminal } => terminal.session,
            response => panic!("unexpected spawn reply {response:?}"),
        }
    };
    let claude = || root.join("bin/claude").to_string_lossy().into_owned();
    let worker = spawn(claude(), &[]);
    let started = spawn("/bin/sh".into(), &["-c", "cat"]);
    registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .own_terminal(Lineage(started.id), Lineage(TerminalId::new()))
        .unwrap();
    let shell = spawn("/bin/sh".into(), &[]);
    let program = spawn("/bin/sh".into(), &["-c", "cat"]);
    // The console's recipe is what tells it, wherever it runs.
    let console = spawn(
        "/bin/cat".into(),
        &["agent", "console", &AgentId::new().to_string()],
    );
    // A conversation shown both as a chat and in its CLI.
    let view = spawn(claude(), &[]);
    // The same while its CLI is still opening: only their shared ID says so.
    let opening = spawn(claude(), &[]);
    let bound = spawn(claude(), &[]);
    let ended = spawn(claude(), &[]);
    {
        let store = registry(&host).unwrap();
        let mut store = store.lock().unwrap();
        let mut request = request.clone();
        request.idempotency_key = "bound".into();
        let accepted = store.submit_agent(&Origin::User, &request, now()).unwrap();
        store
            .bind_agent(
                accepted.agent.id,
                None,
                HostedSession::Terminal(bound.clone()),
            )
            .unwrap();
    }
    let mut shown = chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        project.clone(),
        &Account::system(Provider::Claude),
    )
    .unwrap();
    let host_chat = |session: &chat::Session| {
        let stream = crate::host::chat::presentation::ChatStream::shared(
            chat::runtime::Handle::fixture_waiting_remote(),
            uuid::Uuid::new_v4(),
            session,
            Default::default(),
            Default::default(),
        );
        host.lock().unwrap().chats.insert(
            session.id,
            crate::host::chat::Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                completion_observed: true,
                stream,
            },
        );
    };
    let mut half_open = shown.clone();
    half_open.id = opening.id;
    host_chat(&half_open);
    shown.terminal = Some(Box::new(view.clone()));
    host_chat(&shown);
    // One the lead started itself is no exception.
    let own_view = spawn(claude(), &[]);
    let lineage = session_id(&host, lead);
    registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .own_terminal(Lineage(own_view.id), Lineage(lineage))
        .unwrap();
    let mut own_shown = shown.clone();
    own_shown.id = TerminalId::new();
    own_shown.terminal = Some(Box::new(own_view.clone()));
    host_chat(&own_shown);

    let typing = |terminal: &TerminalSession| {
        [
            ClientRequest::Input {
                terminal_id: terminal.id,
                bytes: b"y\n".to_vec(),
            },
            ClientRequest::Paste {
                terminal_id: terminal.id,
                text: "y".into(),
                origin: crate::terminal::PasteOrigin::Clipboard,
            },
        ]
    };
    let types = |client: u64, terminal: &TerminalSession| {
        for request in typing(terminal) {
            super::terminals::admit(&host, client, &request)?;
        }
        Ok(())
    };

    let log = root.join("typing.log");
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(std::sync::Arc::new(std::fs::File::create(&log).unwrap()))
        .finish();
    for (client, terminal) in [
        (FULL, &worker),
        (FULL, &started),
        (FULL, &ended),
        (USER, &worker),
    ] {
        request_as(
            client,
            ClientRequest::Attach {
                terminal_id: terminal.id,
                after_generation: 0,
                after_event_sequence: 0,
            },
        )
        .unwrap();
    }
    request_as(
        USER,
        ClientRequest::ShutdownTerminal {
            terminal_id: ended.id,
        },
    )
    .unwrap();
    eventually(
        || {
            let [input, _] = typing(&ended);
            request_as(FULL, input).is_err()
        },
        "the ended terminal still takes input",
    );
    tracing::subscriber::with_default(subscriber, || {
        for (client, terminal) in [(FULL, &worker), (FULL, &started), (USER, &worker)] {
            for request in typing(terminal) {
                request_as(client, request).unwrap();
            }
        }
        // A program can ask to be told of this too.
        for client in [FULL, USER] {
            let focus = ClientRequest::Focus {
                terminal_id: worker.id,
                focused: true,
            };
            request_as(client, focus).unwrap();
        }
        let [input, _] = typing(&ended);
        request_as(FULL, input).unwrap_err();
        // A retry of what the terminal has already is no second act.
        let writer = uuid::Uuid::new_v4();
        let handle = host.presentation().surface_handle(FULL, worker.id).unwrap();
        let execution = handle.begin_typing(writer, 1).unwrap().execution;
        for _ in 0..2 {
            let (_, taken) = crate::host::client::type_in(
                &host,
                FULL,
                worker.id,
                crate::terminal::typing::TypedInput::Bytes(b"y\n".to_vec()),
                Some(crate::terminal::InputNumber {
                    execution: Some(execution),
                    writer,
                    number: 1,
                    after: 0,
                    first: 1,
                }),
            )
            .unwrap();
            assert!(taken);
        }
        for (terminal, instead) in [
            (&shell, "`cagents terminal spawn`"),
            (&program, "`cagents terminal spawn`"),
            (&console, "`cagents agent answer`"),
            (&bound, "`cagents agent answer`"),
            (&view, "`cagents send`"),
            (&opening, "`cagents send`"),
            (&own_view, "`cagents send`"),
        ] {
            let message = refusal(types(FULL, terminal));
            assert!(message.contains(instead), "{message}");
        }
    });
    // The log says which agent typed and where, and never what. Admitting it
    // logs nothing, and neither does what the terminal didn't get.
    let log = std::fs::read_to_string(log).unwrap();
    let lines = log.lines().collect::<Vec<_>>();
    let done = lines
        .iter()
        .filter(|line| line.contains("outcome=\"done\""))
        .collect::<Vec<_>>();
    assert_eq!(done.len(), 6, "{log}");
    assert!(
        !done.iter().any(|line| line.contains(&ended.id.to_string())),
        "{log}"
    );
    for (line, (request, terminal)) in done.iter().zip([
        ("type_in_terminal", &worker),
        ("type_in_terminal", &worker),
        ("type_in_terminal", &started),
        ("type_in_terminal", &started),
        ("focus_terminal", &worker),
        ("type_in_terminal", &worker),
    ]) {
        assert!(line.contains(request), "{line}");
        assert!(line.contains(&format!("agent_lineage={lineage}")), "{line}");
        assert!(line.contains(&terminal.id.to_string()), "{line}");
    }

    for terminal in [&worker, &started, &shell, &program, &console, &bound, &view] {
        let message = refusal(types(LIMITED, terminal));
        assert!(message.contains("approvals are limited"), "{message}");
        let message = refusal(types(LINKED, terminal));
        assert!(message.contains("belongs to another session"), "{message}");
    }

    // What counts is what its approvals are as it types.
    let handle = host
        .chat_presentation()
        .handle(session_id(&host, lead))
        .unwrap();
    let choose = |mode: &str, full: bool| {
        handle
            .command(Command::SetPermissionMode { mode: mode.into() })
            .unwrap();
        eventually(
            || (handle.permission_mode().as_deref() == Some("bypassPermissions")) == full,
            "the lead's mode never changed",
        );
    };
    choose("manual", false);
    let message = refusal(types(FULL, &worker));
    assert!(message.contains("approvals are limited"), "{message}");
    choose("bypassPermissions", true);
    types(FULL, &worker).unwrap();
    // Once its session is closed, its capability types nowhere.
    close(&host, &Authority::default(), lead).unwrap();
    refusal(types(FULL, &worker));
}

fn session_id(host: &SharedHost, agent: AgentId) -> TerminalId {
    registry(host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(agent)
        .unwrap()
        .session
        .unwrap()
        .id()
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
    assert!(message.contains("`cagents agent interrupt`"), "{message}");
    assert!(!interactive(), "the agent's connection took the agent over");
    interrupt(USER).unwrap();
    assert!(interactive());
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
    let (worker, _) = answerable_status(&host, &lead, worker.agent.id).unwrap();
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

/// An agent another one let do more than its owner could takes no more prompts,
/// saved commands or answers from that owner, until the person chooses its
/// mode. An answer the owner could have given takes nothing from it, what it
/// had waiting still goes, and an owner with Full approvals goes on.
#[test]
fn a_limited_owner_directs_no_agent_that_another_agent_let_do_more() {
    use crate::commands::{
        Accepts, Accounts, Definition, Request, Response, RunError, RunRequest, Session, Variant,
    };
    if isolated("host::agent_execution::tests::full_access::a_limited_owner_directs_no_agent_that_another_agent_let_do_more").is_some() {
        return;
    }
    let (host, request, _path) = fixture();
    host.lock().unwrap().register_client(USER);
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
        agent_authority(&host, accepted.agent.id)
    };
    let lead = session("lead", "bypassPermissions");
    let limited = session("limited", "default");
    let full = session("full", "bypassPermissions");
    // It starts what waits once a run ends.
    let courier = mailbox::Courier::start(&host).unwrap();
    let follow_up = |authority: &Authority, agent, prompt: &str| {
        let request = Submit {
            name: None,
            destination: Destination::Existing(agent),
            prompt: prompt.into(),
            idempotency_key: uuid::Uuid::new_v4().to_string(),
        };
        submit(&host, authority, request).map_err(|error| error.to_string())
    };
    let answer = |authority: &Authority, agent, action: &str| {
        let asked = pending(&host, &person, agent).remove(0);
        let command = Control::Answer {
            request_id: asked.id,
            action: action.into(),
            answers: Vec::new(),
        };
        process(
            &host,
            authority.clone(),
            Operation::Control { agent, command },
        )
    };
    let succeeds = |run| {
        let run = settled(&host, run);
        assert_eq!(run.state, State::Succeeded, "{run:?}");
    };
    let withheld = |error: &str| {
        assert!(error.contains("no more prompts or answers"), "{error}");
        assert!(error.contains("`cagents agent spawn`"), "{error}");
    };

    let command = uuid::Uuid::new_v4();
    let saved = |authority: &Authority, operation| {
        let request = ClientRequest::Command {
            authority: authority.clone(),
            operation,
        };
        let ServerResponse::Command(response) = process_request(&host, USER, request).unwrap().0
        else {
            panic!("expected a saved command reply");
        };
        response
    };
    let definition = Definition {
        name: "Go on".into(),
        description: String::new(),
        accepts: Accepts::Nothing,
        prompt: "Go on".into(),
        input_label: None,
        variants: vec![Variant {
            provider: Provider::Claude,
            model: None,
            reasoning_effort: None,
            permission_mode: None,
        }],
        accounts: Accounts::Auto,
        session: Session::Background,
    };
    let created = saved(
        &person,
        Request::Create {
            request: command,
            definition,
        },
    );
    assert!(matches!(created, Response::Command(_)), "{created:?}");
    let run_saved = |agent| {
        saved(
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

    for (asks, action, more) in [
        ("ASK_PERMISSION", "allow", false),
        ("ASK_LASTING", "deny", false),
        ("ASK_LASTING", "allow_session", true),
        ("ASK_PLAN", "approve:manual", false),
        ("ASK_PLAN", "approve:acceptEdits", true),
    ] {
        let child = start(&limited, &format!("{asks} {action}"), "default", asks);
        let agent = child.agent.id;
        pending(&host, &limited, agent);
        let waiting = follow_up(&limited, agent, "ASK_PERMISSION next").unwrap();
        answer(&lead, agent, action).unwrap();
        succeeds(child.run.id);
        if more {
            withheld(&follow_up(&limited, agent, "Go on").unwrap_err());
        }

        let asked = pending(&host, &limited, agent).remove(0);
        assert_eq!(asked.actions.is_empty(), more, "{action}: {asked:?}");
        if !more {
            answer(&limited, agent, "deny").unwrap();
            succeeds(waiting.run.id);
            succeeds(follow_up(&limited, agent, "Go on").unwrap().run.id);
            let response = run_saved(agent);
            assert!(matches!(response, Response::Run(_)), "{response:?}");
            continue;
        }
        withheld(&asked.description);
        withheld(&answer(&limited, agent, "deny").unwrap_err());
        let response = run_saved(agent);
        let Response::Refused(RunError::PermissionDenied(why)) = response else {
            panic!("the agent takes no saved command of its owner's: {response:?}");
        };
        withheld(&why);
        answer(&person, agent, "deny").unwrap();
        succeeds(waiting.run.id);

        // The person's choice settles it.
        let (current, _) = status(&host, &limited, agent).unwrap();
        let Some(HostedSession::Chat(session)) = current.session else {
            panic!("expected the agent's chat");
        };
        let chat_id = session.id;
        crate::host::chat::process(&host, USER, ClientRequest::ChatAttach { session }).unwrap();
        crate::host::agent_execution::interactive(
            &host,
            USER,
            ClientRequest::ChatCommand {
                chat_id,
                command: Command::SetPermissionMode {
                    mode: "default".into(),
                },
            },
            |_| Ok(ServerResponse::Accepted),
        )
        .unwrap();
        succeeds(follow_up(&limited, agent, "Go on").unwrap().run.id);
    }

    let child = start(&full, "kept", "default", "ASK_LASTING");
    let agent = child.agent.id;
    answer(&lead, agent, "allow_session").unwrap();
    succeeds(child.run.id);
    succeeds(follow_up(&full, agent, "Go on").unwrap().run.id);
    drop(courier);
}

/// An answer that surely wasn't given leaves an agent as its owner had it. One
/// that may have been counts, and so does what it would have taken away.
#[test]
fn an_answer_that_may_have_been_given_counts_as_given() {
    use crate::host::model::Widening::{Lasting, Mode};
    if isolated("host::agent_execution::tests::full_access::an_answer_that_may_have_been_given_counts_as_given").is_some() {
        return;
    }
    let (host, request, _path) = fixture();
    let owner = submit(&host, &Authority::default(), request.clone()).unwrap();
    assert_eq!(settled(&host, owner.run.id).state, State::Succeeded);
    let mut request = request;
    request.idempotency_key = "child".into();
    let owner = agent_authority(&host, owner.agent.id);
    let child = submit(&host, &owner, request).unwrap();
    assert_eq!(settled(&host, child.run.id).state, State::Succeeded);
    let refused = || Err(Rejection::Refused("refused".into()));
    let unknown = || Err(Rejection::Unacknowledged("no answer".into()));
    let (edits, asks) = (|| Mode("acceptEdits".into()), || Mode("manual".into()));
    for (given, answer, kept) in [
        (edits(), refused(), None),
        (edits(), unknown(), Some(edits())),
        (asks(), refused(), Some(edits())),
        (asks(), Ok(()), Some(asks())),
        (edits(), unknown(), Some(Lasting)),
        (asks(), Ok(()), Some(Lasting)),
    ] {
        let expected = answer.is_ok();
        let answered = ownership::widen(&host, &child.agent, given.clone(), || answer);
        assert_eq!(answered.is_ok(), expected);
        let registry = registry(&host).unwrap();
        let recorded = registry.lock().unwrap().agent_widening(child.agent.id);
        assert_eq!(recorded.unwrap(), kept, "{given:?}");
    }
}
