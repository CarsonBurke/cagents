//! A conversation's activity reads, over the wire: the person's window reads
//! them, an agent connection only its own lineage's, and a daemon without them
//! answers a window as having none to show.
use super::{ProtocolErrorCode, SharedHost};
use crate::{
    agent::Provider,
    agent_execution::{Authority, Destination, Lineage, Origin, Spec, Submit, Surface, Target},
    control::{ControlClient, ControlError},
    host::{
        model::Registry,
        state::{HostLock, HostState},
    },
    model::{BootId, HostIncarnation, HostSessionId, HostSessionProof, ProjectKind, TerminalId},
    terminal_ipc::capabilities::Capability,
    workspace_model::ModelEdit,
};
use std::{os::unix::net::UnixStream, sync::Arc, thread};

const USER: u64 = 1;
const AGENT: u64 = 2;

fn host(directory: &std::path::Path) -> (SharedHost, TerminalId, crate::model::AgentId) {
    let mut registry = Registry::at(&directory.join("registry.sqlite3")).unwrap();
    let repository = directory.to_owned();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: repository.clone(),
            name: "Activity".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let chat = TerminalId::new();
    let request = Submit {
        name: Some("reviewer".into()),
        destination: Destination::New(Spec {
            provider: Provider::Claude,
            account: None,
            target: Target {
                repository: repository.clone(),
                directory: repository,
                placement: None,
            },
            surface: Surface::Chat,
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        }),
        prompt: "Review the race fix".into(),
        idempotency_key: "child".into(),
    };
    let child = registry
        .submit_agent(
            &Origin::Child {
                parent: Lineage(chat),
            },
            &request,
            1,
        )
        .unwrap()
        .agent
        .id;
    let mut state = HostState::new(HostSessionProof {
        host_session_id: HostSessionId::new("chat-activity"),
        boot_id: BootId::new("chat-activity-boot"),
        host_incarnation: HostIncarnation::new("chat-activity-incarnation"),
    });
    state.install_model(registry);
    // As Authenticate leaves an agent session's connection.
    state
        .agent_clients
        .insert(AGENT, Lineage(TerminalId::new()));
    (Arc::new(HostLock::new(state)), chat, child)
}

fn connect(host: &SharedHost, client: u64) -> (ControlClient, thread::JoinHandle<()>) {
    let (stream, peer) = UnixStream::pair().unwrap();
    let daemon_host = Arc::clone(host);
    let daemon = thread::spawn(move || super::serve_fixture_user(peer, client, daemon_host));
    let client = ControlClient::from_stream(stream).unwrap();
    assert!(client.supports(Capability::ChatChildren));
    assert!(client.supports(Capability::ChatAutomations));
    (client, daemon)
}

#[test]
fn the_persons_window_reads_a_conversations_children_and_automations() {
    let directory = crate::fixture_tempdir().unwrap();
    let (host, chat, child) = host(directory.path());

    let (mut client, daemon) = connect(&host, USER);
    let children = client
        .chat_children(Authority::default(), chat, 50)
        .unwrap()
        .unwrap();
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].agent, child);
    assert_eq!(children[0].name.as_deref(), Some("reviewer"));
    assert_eq!(children[0].task.as_deref(), Some("Review the race fix"));
    assert!(!children[0].closed);
    assert!(
        client
            .chat_children(Authority::default(), TerminalId::new(), 50)
            .unwrap()
            .unwrap()
            .is_empty()
    );
    assert!(
        client
            .chat_automations(Authority::default(), chat)
            .unwrap()
            .unwrap()
            .is_empty()
    );
    drop(client);
    daemon.join().unwrap();

    // An agent session's connection reads only with its own authority,
    // which the service then holds to its own lineage.
    let (mut client, daemon) = connect(&host, AGENT);
    for refused in [
        client
            .chat_children(Authority::default(), chat, 50)
            .map(drop),
        client
            .chat_automations(Authority::default(), chat)
            .map(drop),
    ] {
        assert!(
            matches!(
                refused,
                Err(ControlError::Remote {
                    code: ProtocolErrorCode::PermissionDenied,
                    ..
                })
            ),
            "{refused:?}"
        );
    }
    drop(client);
    daemon.join().unwrap();
}
