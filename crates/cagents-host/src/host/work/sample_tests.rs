//! What the sampler reads of the live sessions.

use super::{
    holders::tests::{Daemon, FIRST},
    *,
};
use crate::{
    agent::Provider,
    agent_execution::{Destination, HostedSession, Origin, Spec, Submit, Surface, Target},
};

#[test]
fn a_board_nobody_watches_only_notes_where_agents_work() {
    let daemon = Daemon::new();
    daemon.open_in(Provider::Claude, FIRST, &daemon.login());
    let mut scanner = Scanner::default();
    scanner.sample(&daemon.work, &daemon.host);
    let [session] = scanner.sessions.as_slice() else {
        panic!("one session is live: {:?}", scanner.sessions);
    };
    assert_eq!((session.title.as_ref(), session.standing), (None, None));
    let shared = daemon.work.shared();
    assert!(shared.in_use.contains(&daemon.login()));
    assert!(shared.session_activity.contains_key(&daemon.login()));
}

#[test]
fn a_watched_board_is_sampled_in_full() {
    let daemon = Daemon::new();
    daemon.work.shared().set_watching(true);
    daemon.open_in(Provider::Claude, FIRST, &daemon.login());
    let mut scanner = Scanner::default();
    scanner.sample(&daemon.work, &daemon.host);
    assert!(scanner.sessions[0].standing.is_some());
    assert_eq!(scanner.sessions, live_sessions(&daemon.host, true));
}

/// What answers permission prompts for the person is not their work.
#[test]
fn a_session_that_answers_permission_prompts_is_left_out() {
    let daemon = Daemon::new();
    let answering = daemon.open_in(Provider::Claude, FIRST, &daemon.login());
    let source = daemon.host.lock().unwrap().chats[&answering].session();
    {
        let registry = agent_execution::registry(&daemon.host).unwrap();
        let mut registry = registry.lock().unwrap();
        let accepted = registry
            .submit_agent(
                &Origin::Automation {
                    id: crate::automations::builtin::PERMISSION_REVIEWER_ID,
                },
                &Submit {
                    name: None,
                    destination: Destination::New(Spec {
                        provider: Provider::Claude,
                        account: None,
                        target: Target {
                            repository: daemon.repository(),
                            directory: daemon.login(),
                            placement: None,
                        },
                        surface: Surface::Chat,
                        model: None,
                        permission_mode: None,
                        reasoning_effort: None,
                    }),
                    prompt: "Answer".into(),
                    idempotency_key: "answering".into(),
                },
                1,
            )
            .unwrap();
        registry
            .bind_agent(accepted.agent.id, None, HostedSession::Chat(source))
            .unwrap();
    }
    for shown in [false, true] {
        assert!(live_sessions(&daemon.host, shown).is_empty());
    }
}
