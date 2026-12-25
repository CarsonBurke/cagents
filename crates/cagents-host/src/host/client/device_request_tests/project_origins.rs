//! A window learns which repositories the projects here come from, and nobody
//! else does.
use super::{
    worktree_creation::{connect, git, isolated},
    *,
};
use crate::{
    control::{ControlClient, ControlError},
    project_origins::{Origin, Reply, Request},
    workspace_model::ModelEdit,
};
use std::sync::mpsc;

fn ask(client: &mut ControlClient, request: &Request) -> Result<Reply, ControlError> {
    let reply = client
        .project_origins(request.encode().unwrap(), Duration::from_secs(60))?
        .expect("this daemon tells where its projects come from");
    Ok(Reply::decode(&reply).unwrap())
}

fn open(client: &mut ControlClient, repository: &Path) {
    client
        .edit_workspace_model(ModelEdit::OpenProject {
            repository: repository.into(),
            name: "app".into(),
            kind: Default::default(),
        })
        .unwrap();
}

#[test]
fn a_held_request_is_answered_when_a_project_opens() {
    isolated(|window| {
        let address = "https://person:s3cret@github.com/acme/app";
        git(&window.root, &["remote", "add", "origin", address]);
        // Asked for the first time, it isn't held.
        let nothing = ask(&mut window.client, &Request::default()).unwrap();
        assert!(nothing.projects.is_empty());

        let (mut waiting, server) = connect(&window.host, 5);
        let (answer, answered) = mpsc::channel();
        let held = std::thread::spawn(move || {
            let request = Request {
                seen: Some(nothing.token),
                hold_seconds: 60,
                ..Request::default()
            };
            answer.send(ask(&mut waiting, &request).unwrap()).unwrap();
        });
        assert!(answered.recv_timeout(Duration::from_millis(300)).is_err());
        // Nobody else waits for it.
        open(&mut window.client, &window.root);
        let told = answered.recv_timeout(Duration::from_secs(30)).unwrap();
        held.join().unwrap();
        server.join().unwrap();
        assert_eq!(told.projects.len(), 1);
        assert_eq!(told.projects[0].path, window.root);
        assert_eq!(
            told.projects[0].origin,
            Origin::Address("https://github.com/acme/app".into())
        );
        assert!(!told.encode().unwrap().contains("s3cret"));

        // Held for as long as asked while nothing changes.
        let same = Request {
            seen: Some(told.token.clone()),
            hold_seconds: 1,
            ..Request::default()
        };
        assert_eq!(ask(&mut window.client, &same).unwrap(), told);
    });
}

#[test]
fn an_agent_cannot_ask_for_origins() {
    isolated(|window| {
        const AGENT_CONTROL: u64 = 4;
        let (mut agent, server) = connect(&window.host, AGENT_CONTROL);
        window
            .host
            .client_standing()
            .lock()
            .agent_clients
            .insert(AGENT_CONTROL, Lineage(TerminalId::new()));
        assert!(matches!(
            ask(&mut agent, &Request::default()),
            Err(ControlError::Remote {
                code: ProtocolErrorCode::PermissionDenied,
                ..
            })
        ));
        drop(agent);
        server.join().unwrap();
    });
}
