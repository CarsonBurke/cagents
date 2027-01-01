//! A window on another computer reads and changes automatic finished-worktree
//! deletion settings here, for the person alone.
use super::{worktree_creation::connect, *};
use crate::{
    agent_execution::{Authority, permission::Ceiling},
    control::ControlError,
    device_service::worktree_cleanup::{Policy, Reply, Request},
    host::fixture_test,
    process::CommandSpec,
    settings::{self, AppSettings},
};

const WITHIN: Duration = Duration::from_secs(5);

#[test]
fn only_the_person_reads_and_changes_worktree_cleanup_settings() {
    const ROOT: &str = "CAGENTS_TEST_DEVICE_WORKTREE_CLEANUP";
    if std::env::var_os(ROOT).is_none() {
        let directory = fixture_test::root("worktree-cleanup-", &std::env::temp_dir());
        let root = directory.path();
        let name = fixture_test::libtest_name(concat!(
            module_path!(),
            "::only_the_person_reads_and_changes_worktree_cleanup_settings"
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
    let mut ask = |request| person.worktree_cleanup(request, WITHIN).unwrap().unwrap();
    if cfg!(target_os = "linux") {
        assert_eq!(
            ask(Request::Read),
            Reply::Policy(Policy {
                supported: true,
                enabled: false,
                after_hours: 24,
            })
        );
        assert_eq!(
            ask(Request::SetAfterHours(12)),
            Reply::Policy(Policy {
                supported: true,
                enabled: false,
                after_hours: 12,
            })
        );
        assert_eq!(
            ask(Request::SetEnabled(true)),
            Reply::Policy(Policy {
                supported: true,
                enabled: true,
                after_hours: 12,
            })
        );
        assert_eq!(
            ask(Request::Apply {
                enabled: true,
                after_hours: 72,
            }),
            Reply::Policy(Policy {
                supported: true,
                enabled: true,
                after_hours: 72,
            })
        );
        let invalid = person
            .worktree_cleanup(Request::SetAfterHours(2), WITHIN)
            .unwrap_err();
        assert!(matches!(
            invalid,
            ControlError::Remote {
                code: ProtocolErrorCode::InvalidRequest,
                ..
            }
        ));
    } else {
        assert_eq!(
            ask(Request::Read),
            Reply::Policy(Policy {
                supported: false,
                enabled: false,
                after_hours: 24,
            })
        );
    }
    drop(person);
    server.join().unwrap();

    if cfg!(target_os = "linux") {
        let saved = settings::load(&path).unwrap();
        assert!(saved.delete_finished_worktrees);
        assert_eq!(saved.delete_finished_worktrees_after_hours, 72);
        assert_eq!(saved.terminal_font_size, kept.terminal_font_size);
    }

    const LINKED: u64 = 3;
    let before = std::fs::read(&path).unwrap();
    for (client, says) in [
        (
            AGENT,
            "Only the person changes whether finished worktrees are deleted automatically",
        ),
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
            Request::SetEnabled(true),
            Request::SetAfterHours(6),
            Request::Apply {
                enabled: true,
                after_hours: 6,
            },
        ] {
            let refused = agent.worktree_cleanup(request, WITHIN).unwrap_err();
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
