//! A window on another computer reads and changes which projects chats here
//! trust, for the person alone.
use super::{worktree_creation::connect, *};
use crate::{
    agent_execution::{Authority, permission::Ceiling},
    control::ControlError,
    device_service::project_trust::{Answers, InForce, Reply, Request},
    host::fixture_test,
    process::CommandSpec,
    settings::{self, AppSettings},
};

const WITHIN: Duration = Duration::from_secs(5);

fn set(project: &str, trusted: bool) -> Request {
    Request::SetProject {
        project: project.into(),
        trusted,
    }
}

#[test]
fn only_the_person_reads_and_changes_which_projects_chats_here_trust() {
    const ROOT: &str = "CAGENTS_TEST_DEVICE_PROJECT_TRUST";
    if std::env::var_os(ROOT).is_none() {
        let directory = fixture_test::root("project-trust-", &std::env::temp_dir());
        let root = directory.path();
        let name = fixture_test::libtest_name(concat!(
            module_path!(),
            "::only_the_person_reads_and_changes_which_projects_chats_here_trust"
        ));
        let command = fixture_test::exact(CommandSpec::new(std::env::current_exe().unwrap()), name);
        let command = fixture_test::retain_env(command, fixture_test::DELEGATED_ENV);
        let command = fixture_test::private_paths(command, root, &root.join("run"))
            .env(ROOT, root)
            .timeout(Duration::from_secs(15));
        fixture_test::run(&command);
        return;
    }

    let path = crate::instance::settings_path().unwrap();
    let kept = AppSettings {
        terminal_font_size: 15.0,
        ..AppSettings::default()
    };
    settings::save(&path, &kept).unwrap();
    let host = fixture();

    let (mut person, server) = connect(&host, USER);
    let mut ask = |request| person.project_trust(request, WITHIN).unwrap().unwrap();
    let answers = |automatic, projects: &[(&str, bool)]| {
        Reply::Answers(Answers {
            automatic,
            projects: projects
                .iter()
                .map(|(project, trusted)| {
                    let answer = InForce {
                        trusted: Some(*trusted),
                        off_with: None,
                    };
                    ((*project).to_owned(), answer)
                })
                .collect(),
        })
    };
    assert_eq!(ask(Request::Read), answers(true, &[]));
    assert_eq!(
        ask(set("/work/example", false)),
        answers(true, &[("/work/example", false)])
    );
    assert_eq!(
        ask(Request::SetAutomatic(false)),
        answers(false, &[("/work/example", false)])
    );
    drop(person);
    server.join().unwrap();
    let saved = settings::load(&path).unwrap();
    assert!(!saved.trust_projects_in_chats);
    assert_eq!(
        saved.trusts_project(Path::new("/work/example")),
        Some(false)
    );
    assert_eq!(saved.terminal_font_size, kept.terminal_font_size);

    // An agent on this computer, as an app it opened is, and a session of a
    // linked one.
    const LINKED: u64 = 3;
    let before = std::fs::read(&path).unwrap();
    for (client, says) in [
        (AGENT, "Only the person says which projects chats trust"),
        (LINKED, "An agent session's connection"),
    ] {
        let (mut agent, server) = connect(&host, client);
        let session = Lineage(TerminalId::new());
        let token = if client == LINKED {
            let peer = uuid::Uuid::new_v4();
            host.peers()
                .issue(client, peer, session, Ceiling::unknown())
        } else {
            "fixture".into()
        };
        {
            let mut standing = host.client_standing().lock();
            standing.agent_clients.insert(client, session);
            standing
                .agent_client_authorities
                .insert(client, Authority::session(token));
        }
        for request in [
            Request::Read,
            Request::SetAutomatic(true),
            set("/work/example", true),
        ] {
            let refused = agent.project_trust(request, WITHIN).unwrap_err();
            let ControlError::Remote { code, message, .. } = refused else {
                panic!("{refused:?}");
            };
            assert_eq!(code, ProtocolErrorCode::PermissionDenied);
            assert!(message.starts_with(says), "{message}");
        }
        drop(agent);
        server.join().unwrap();
    }
    assert_eq!(std::fs::read(&path).unwrap(), before);
}
