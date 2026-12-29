//! A conversation's activity reads, over the wire: the person's window reads
//! them, an agent session only its own lineage's.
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
        .client_standing
        .lock()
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

fn refused<T: std::fmt::Debug>(result: Result<T, ControlError>) {
    assert!(
        matches!(
            result,
            Err(ControlError::Remote {
                code: ProtocolErrorCode::PermissionDenied,
                ..
            })
        ),
        "{result:?}"
    );
}

fn prompt_runs(
    client: &mut ControlClient,
    authority: Authority,
    agent: crate::model::AgentId,
) -> Result<Option<crate::automations::prompts::runs::Page>, ControlError> {
    let all = crate::automations::prompts::runs::Request::all(agent);
    client.prompt_runs(authority, all, std::time::Duration::from_secs(5))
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
    assert!(!children.truncated);
    let children = children.children;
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
            .children
            .is_empty()
    );
    assert!(
        client
            .chat_automations(Authority::default(), chat)
            .unwrap()
            .unwrap()
            .automations
            .is_empty()
    );
    // It may ask; this agent is just no bot's.
    assert!(matches!(
        prompt_runs(&mut client, Authority::default(), child),
        Err(ControlError::Remote { ref message, .. }) if message.contains("isn't an automation's")
    ));
    drop(client);
    daemon.join().unwrap();

    // An agent session's connection reads only with its own authority,
    // which the service then holds to its own lineage.
    let (mut client, daemon) = connect(&host, AGENT);
    refused(client.chat_children(Authority::default(), chat, 50));
    refused(client.chat_automations(Authority::default(), chat));
    refused(client.discard_found(Authority::default(), uuid::Uuid::nil(), "found".into()));
    refused(prompt_runs(&mut client, Authority::default(), child));
    drop(client);
    daemon.join().unwrap();
}

/// A live agent conversation's own token, sent by a connection that never
/// authenticated, reads that conversation's activity and no other's.
#[test]
fn an_agent_token_reads_its_own_conversation_and_no_other() {
    use crate::host::agent_execution::{self as execution, tests};
    let name =
        "host::client::chat_activity_tests::an_agent_token_reads_its_own_conversation_and_no_other";
    if tests::isolated(name).is_some() {
        return;
    }
    let (host, request, path) = tests::fixture();
    let root = path.parent().unwrap().to_owned();
    let parent = execution::submit(&host, &Authority::default(), request.clone()).unwrap();
    tests::settled(&host, parent.run.id);
    let registry = execution::registry(&host).unwrap();
    let (session, authority) = {
        let registry = registry.lock().unwrap();
        let session = registry
            .agent(parent.agent.id)
            .unwrap()
            .session
            .unwrap()
            .id();
        (session, registry.retained_agent_authority(session).unwrap())
    };
    // The conversation starts a helper with its own token.
    let mut helper = request.clone();
    helper.idempotency_key = "helper".into();
    let helper = execution::submit(&host, &authority, helper).unwrap();
    tests::settled(&host, helper.run.id);

    // It asked for two automations, the person approved both, and one of
    // them works in another project.
    let (here, elsewhere) = {
        let mut registry = registry.lock().unwrap();
        let lineage = registry.chat_lineage(session).unwrap();
        let other = root.join("other");
        std::fs::create_dir_all(&other).unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: other.clone(),
                name: "Other".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        let mut approve = |name: &str, project: &std::path::Path| {
            let Destination::New(mut agent) = request.destination.clone() else {
                unreachable!()
            };
            agent.target.repository = project.to_owned();
            agent.target.directory = project.to_owned();
            let definition = crate::automations::Definition {
                name: name.into(),
                prompt: "Summarize the project".into(),
                agent,
                when: crate::automations::When::Schedule(crate::automations::Schedule {
                    pattern: crate::automations::SchedulePattern::Daily { hour: 9, minute: 0 },
                    timezone: "UTC".into(),
                }),
                builtin: None,
                bot: Default::default(),
                session_mode: Default::default(),
                reuse_minutes: None,
                account_chosen: false,
                command: None,
                precheck: None,
                visibility: None,
            };
            let identity = crate::automations::DirectoryIdentity {
                device: 1,
                inode: 2,
            };
            let proposal = registry
                .propose_automation(
                    uuid::Uuid::new_v4(),
                    Origin::Child { parent: lineage },
                    definition.clone(),
                    definition,
                    identity.clone(),
                    None,
                    10,
                )
                .unwrap();
            let approved = registry
                .resolve_automation_proposal(
                    &proposal,
                    Some((
                        crate::automations::Occurrence {
                            due_ms: 2_000,
                            local: "2026-12-11T09:00".into(),
                        },
                        identity.into(),
                    )),
                    11,
                )
                .unwrap();
            let crate::automations::ProposalState::Approved {
                target: automation, ..
            } = approved.state
            else {
                panic!("{approved:?}")
            };
            automation
        };
        (
            approve("Here", &root.join("project")),
            approve("Elsewhere", &other),
        )
    };
    let related = |client: &mut ControlClient, authority: Authority| {
        let mut ids: Vec<_> = client
            .chat_automations(authority, session)
            .unwrap()
            .unwrap()
            .automations
            .iter()
            .map(|row| row.id)
            .collect();
        ids.sort();
        ids
    };

    let (mut client, daemon) = connect(&host, 7);
    // The conversation sees only its own project's; the person sees both.
    assert_eq!(related(&mut client, authority.clone()), [here]);
    let mut both = vec![here, elsewhere];
    both.sort();
    assert_eq!(related(&mut client, Authority::default()), both);
    let children = client
        .chat_children(authority.clone(), session, 50)
        .unwrap()
        .unwrap()
        .children;
    let ids: Vec<_> = children.iter().map(|child| child.agent).collect();
    assert_eq!(ids, [helper.agent.id]);
    assert_eq!(
        children[0].session,
        registry
            .lock()
            .unwrap()
            .agent(helper.agent.id)
            .unwrap()
            .session
            .map(|session| session.id())
    );
    // The helper's conversation is another lineage, as is the person's.
    let theirs = children[0].session.unwrap();
    refused(client.chat_children(authority.clone(), theirs, 50));
    refused(client.chat_automations(authority.clone(), theirs));
    refused(client.chat_children(authority.clone(), TerminalId::new(), 50));
    // What a bot's trigger found is the person's to give up.
    refused(client.discard_found(authority.clone(), here, "found".into()));
    // So is what a bot that answers prompts was asked, by any session.
    refused(prompt_runs(&mut client, authority.clone(), parent.agent.id));
    drop(client);
    daemon.join().unwrap();

    // Each agent is closed by whoever started it.
    for (owner, agent) in [
        (authority, helper.agent.id),
        (Authority::default(), parent.agent.id),
    ] {
        assert!(matches!(
            execution::process(
                &host,
                owner,
                crate::agent_execution::Operation::Close(agent)
            )
            .unwrap(),
            crate::agent_execution::Reply::Closed(_)
        ));
    }
}
