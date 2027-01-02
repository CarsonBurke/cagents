//! A window on another computer reads and changes the settings this computer's
//! daemon goes by, for the person alone.
use super::{worktree_creation::connect, *};
use crate::{
    agent_execution::{Authority, permission::Ceiling},
    control::ControlError,
    device_service::daemon_settings::{Change, Reply, Request},
    host::fixture_test,
    process::CommandSpec,
    settings::{self, AppSettings},
};

const WITHIN: Duration = Duration::from_secs(5);

#[test]
fn only_the_person_reads_and_changes_the_daemons_settings() {
    const ROOT: &str = "CAGENTS_TEST_DEVICE_DAEMON_SETTINGS";
    if std::env::var_os(ROOT).is_none() {
        let directory = fixture_test::root("daemon-settings-", &std::env::temp_dir());
        let root = directory.path();
        let name = fixture_test::libtest_name(concat!(
            module_path!(),
            "::only_the_person_reads_and_changes_the_daemons_settings"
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
    let mut ask = |request| match person.daemon_settings(request, WITHIN).unwrap().unwrap() {
        Reply::Settings(settings) => settings,
        Reply::Unusable => panic!("the settings can be read"),
    };
    let before = ask(Request::Read);
    assert_eq!(before.work_stale_after_days, kept.work_stale_after_days);
    assert!(!before.resume_sessions_after_reboot);
    assert_eq!(before.outdated_git, crate::agent::coauthor::outdated_git());
    let after = ask(Request::Change(Change::ResumeSessionsAfterReboot(true)));
    assert!(after.resume_sessions_after_reboot);
    assert_eq!(ask(Request::Read), after);
    let invalid = person
        .daemon_settings(Request::Change(Change::WorkStaleAfterDays(0)), WITHIN)
        .unwrap_err();
    assert!(matches!(
        invalid,
        ControlError::Remote {
            code: ProtocolErrorCode::InvalidRequest,
            ..
        }
    ));
    drop(person);
    server.join().unwrap();
    let saved = settings::load(&path).unwrap();
    assert!(saved.resume_sessions_after_reboot);
    assert_eq!(saved.terminal_font_size, kept.terminal_font_size);

    const LINKED: u64 = 3;
    let before = std::fs::read(&path).unwrap();
    for (client, says) in [
        (
            AGENT,
            "Only the person changes cagents’ settings from another computer",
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
            Request::Change(Change::NotifyMergedWorktrees(true)),
            Request::Change(Change::ManagedWorktreeDirectory("/elsewhere".into())),
            Request::Change(Change::WorkStaleAfterDays(1)),
            Request::Change(Change::CreditCagentsInCommits(true)),
            Request::Change(Change::SendProblemsBack(false)),
            Request::Change(Change::ResumeSessionsAfterReboot(false)),
        ] {
            let refused = agent.daemon_settings(request, WITHIN).unwrap_err();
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
