//! Offline command control from framed request through durable admission.

use super::*;
use crate::{
    agent::Provider,
    agent_execution::{Authority, Destination, Origin, Spec, Submit, Surface, Target},
    commands::{
        Accepts, Accounts, Definition, Request, Response, RunError, RunOutcome, RunRequest,
        Session, Variant,
    },
    control::ControlClient,
    host::{
        model::Registry,
        state::{HostLock, HostState},
    },
    model::{BootId, HostIncarnation, HostSessionId, ProjectKind},
    workspace_model::ModelEdit,
};
use uuid::Uuid;

#[test]
fn command_run_accepts_and_replays_an_exact_existing_agent_receipt() {
    let directory = crate::fixture_tempdir().unwrap();
    let project = directory.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let mut registry = Registry::at(&directory.path().join("registry.sqlite3")).unwrap();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: project.clone(),
            name: "Saved project".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let agent = registry
        .submit_agent(
            &Origin::User,
            &Submit {
                name: None,
                destination: Destination::New(Spec {
                    provider: Provider::Claude,
                    account: None,
                    target: Target {
                        repository: project.clone(),
                        directory: project.clone(),
                        placement: None,
                    },
                    surface: Surface::Chat,
                    model: None,
                    reasoning_effort: None,
                    permission_mode: None,
                }),
                prompt: "Earlier fixture prompt".into(),
                idempotency_key: Uuid::new_v4().to_string(),
            },
            1,
        )
        .unwrap()
        .agent;
    let mut state = HostState::new(HostSessionProof {
        host_session_id: HostSessionId::new("commands-framed"),
        boot_id: BootId::new("commands-boot"),
        host_incarnation: HostIncarnation::new("commands-host"),
    });
    // No provider or courier is started. Verify what it will find in the queue.
    assert!(state.install_model(registry));
    let host = Arc::new(HostLock::new(state));
    let (stream, peer) = UnixStream::pair().unwrap();
    let command_host = Arc::clone(&host);
    let server = thread::spawn(move || serve(peer, 1, command_host));
    let mut client = ControlClient::from_stream(stream).unwrap();
    let mut request = |operation| client.command(Authority::default(), operation).unwrap();
    let command = Uuid::new_v4();
    let mut definition = Definition {
        name: "Summarize".into(),
        description: String::new(),
        accepts: Accepts::Nothing,
        prompt: "Summarize {{input}} in {{project}}".into(),
        input_label: Some("Topic".into()),
        variants: vec![Variant {
            provider: Provider::Claude,
            model: None,
            reasoning_effort: None,
            permission_mode: None,
        }],
        accounts: Accounts::Auto,
        session: Session::Foreground,
    };
    assert!(
        matches!(request(Request::Create { request: command, definition: definition.clone() }),
        Response::Command(saved) if saved.revision == 1)
    );

    let (window_stream, window_peer) = UnixStream::pair().unwrap();
    let mut window_reader = window_stream.try_clone().unwrap();
    let window_server = thread::spawn(move || serve(window_peer, 2, host));
    let mut window = ControlClient::from_stream(window_stream).unwrap();
    window
        .watch_notifications(crate::notifications::Presence {
            window: "commands-test".into(),
            // Keep the foreground fallback while subscribing to updates.
            application: crate::notifications::Application::Ceditor,
            ..Default::default()
        })
        .unwrap();
    window_reader
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut assert_commands_changed = || {
        let update: crate::terminal_ipc::ServerEnvelope =
            crate::terminal_ipc::read_frame(&mut window_reader)
                .unwrap()
                .unwrap();
        assert_eq!(update.request_id, None);
        assert!(matches!(update.message, ServerMessage::CommandsChanged));
    };

    let run = RunRequest {
        command,
        revision: 1,
        subject: None,
        input: Some("the tests".into()),
        project: None,
        agent: Some(agent.id),
        idempotency_key: Uuid::new_v4(),
        account: None,
    };
    let Response::Run(outcome) = request(Request::Run(run.clone())) else {
        panic!("expected a command run receipt");
    };
    let RunOutcome::ContinuedInBackground(started) = *outcome else {
        panic!("expected a foreground run to continue in the background");
    };
    assert_eq!(started.agent, agent.id);
    assert_eq!(started.project, project);
    assert_eq!(started.origin, Origin::User);
    assert_eq!(started.session, Session::Background);
    assert_eq!(started.input.as_deref(), Some("the tests"));
    assert_eq!(started.provenance.command, command);
    assert_commands_changed();
    assert!(matches!(request(Request::List { after: None, limit: 1 }),
        Response::Listed(commands) if commands[0].last_run_at == Some(started.accepted_ms)
    ));
    assert!(matches!(request(Request::Run(RunRequest {
        idempotency_key: Uuid::new_v4(), ..run.clone()
    })), Response::Run(outcome) if *outcome == RunOutcome::AlreadyRunning(started.clone())));

    assert!(matches!(
        request(Request::Find { name: "SUMMARIZE".into() }),
        Response::Command(saved) if saved.id == command
    ));
    definition.description = "Updated description".into();
    assert!(matches!(request(Request::Edit {
        request: Uuid::new_v4(), id: command, revision: 1, definition,
    }), Response::Command(saved) if saved.revision == 2));
    assert_commands_changed();
    assert_eq!(
        request(Request::Run(RunRequest {
            idempotency_key: Uuid::new_v4(),
            ..run.clone()
        })),
        Response::Refused(RunError::CommandChanged {
            current_revision: 2
        })
    );
    assert!(matches!(request(Request::Run(run)), Response::Run(outcome)
        if *outcome == RunOutcome::Replayed(started.clone())));
    assert!(
        matches!(request(Request::History { command, before: None, limit: 20 }),
        Response::History(runs) if runs == vec![started])
    );
    drop(window_reader);
    drop(window);
    window_server.join().unwrap();
    drop(client);
    server.join().unwrap();
}

/// A `--separate-git-dir` project is keyed by a directory that holds only
/// Git's own data, and nothing there names its checkout.
#[test]
fn a_command_is_refused_where_only_gits_own_data_is_known() {
    let directory = crate::fixture_tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let output = std::process::Command::new("git")
        .current_dir(&root)
        .args(["init", "--template=", "--separate-git-dir", "kept", "work"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let project = root.join("kept");
    let mut registry = Registry::at(&root.join("registry.sqlite3")).unwrap();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: project.clone(),
            name: "work".into(),
            kind: ProjectKind::Git,
        })
        .unwrap();
    let mut state = HostState::new(HostSessionProof {
        host_session_id: HostSessionId::new("commands-separate"),
        boot_id: BootId::new("commands-separate-boot"),
        host_incarnation: HostIncarnation::new("commands-separate-host"),
    });
    assert!(state.install_model(registry));
    let host = Arc::new(HostLock::new(state));
    let (stream, peer) = UnixStream::pair().unwrap();
    let server = thread::spawn(move || serve(peer, 1, host));
    let mut client = ControlClient::from_stream(stream).unwrap();
    let mut request = |operation| client.command(Authority::default(), operation).unwrap();
    let command = Uuid::new_v4();
    let definition = Definition {
        name: "Summarize".into(),
        description: String::new(),
        accepts: Accepts::Nothing,
        prompt: "Summarize this project".into(),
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
    assert!(matches!(
        request(Request::Create {
            request: command,
            definition
        }),
        Response::Command(_)
    ));
    assert_eq!(
        request(Request::Run(RunRequest {
            command,
            revision: 1,
            subject: None,
            input: None,
            project: Some(project),
            agent: None,
            idempotency_key: Uuid::new_v4(),
            account: None,
        })),
        Response::Refused(RunError::InvalidRequest(
            crate::project_location::NO_MAIN_CHECKOUT.into()
        ))
    );
    drop(client);
    server.join().unwrap();
}
