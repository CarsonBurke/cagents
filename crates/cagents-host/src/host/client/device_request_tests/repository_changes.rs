//! A window on another computer cancels a commit it started here.
use super::{
    worktree_creation::{connect, git, isolated},
    *,
};
use crate::{
    control::{ControlClient, ControlError},
    device_service::repository_change::{Cancel, Reply as Changed, Request},
    host::client::control_gate,
    repository::{CommitOutcome, CommitRequest, RepositoryReply, RepositoryRequest},
};
use uuid::Uuid;

/// Long before a request that should be answered isn't.
const SOON: Duration = Duration::from_secs(60);

/// Has commits in `root` run `script` first, with something staged for one.
fn staged_behind_hook(root: &Path, script: &str) {
    use std::os::unix::fs::PermissionsExt;

    git(root, &["config", "user.name", "Test"]);
    git(root, &["config", "user.email", "test@example.invalid"]);
    std::fs::write(root.join("file"), "one\n").unwrap();
    git(root, &["add", "file"]);
    let hook = root.join(".git/hooks/pre-commit");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, format!("#!/bin/sh\ntouch .git/hook-ran\n{script}\n")).unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn commit(root: &Path, operation: Uuid) -> Request {
    let request = RepositoryRequest::Commit {
        request: CommitRequest {
            worktree: root.to_owned(),
            message: "second".into(),
        },
        amend: false,
        amends: None,
        shown: None,
    };
    Request::Run {
        operation,
        request: serde_json::to_string(&request).unwrap(),
    }
}

fn ask(
    client: &mut ControlClient,
    request: &Request,
    within: Duration,
) -> Result<Changed, ControlError> {
    let reply = client
        .repository_change(request.encode().unwrap(), within)?
        .expect("this daemon makes changes a window can cancel");
    Ok(Changed::decode(&reply).unwrap())
}

fn outcome(reply: Changed) -> CommitOutcome {
    let Changed::Answered(reply) = reply else {
        panic!("expected what became of the commit, got {reply:?}");
    };
    serde_json::from_str::<RepositoryReply>(&reply)
        .unwrap()
        .into_commit()
        .unwrap()
}

/// A shutdown waits for the commit, and the cancel must not wait for that.
#[test]
fn a_window_cancels_its_commit_from_another_connection_while_a_shutdown_waits() {
    isolated(|window| {
        let root = window.root.clone();
        staged_behind_hook(&root, "exec sleep 600");
        let before = git(&root, &["rev-parse", "HEAD"]);
        let operation = Uuid::new_v4();
        let (mut other, server) = connect(&window.host, 4);
        let gate = control_gate(&window.host);
        std::thread::scope(|scope| {
            let committing = scope
                .spawn(|| ask(&mut window.client, &commit(&root, operation), SOON).map(outcome));
            wait_until(|| root.join(".git/hook-ran").exists() || committing.is_finished());
            let shutdown = scope.spawn(|| gate.exclusive_until(Instant::now() + SOON).is_some());
            assert!(gate.wait_for_queued_exclusive(SOON));

            let stranger = Request::Cancel {
                operation: Uuid::new_v4(),
            };
            assert_eq!(
                ask(&mut other, &stranger, SOON).unwrap(),
                Changed::Cancel(Cancel::NotRunning)
            );
            assert!(!committing.is_finished());
            assert_eq!(
                ask(&mut other, &Request::Cancel { operation }, SOON).unwrap(),
                Changed::Cancel(Cancel::Stopping)
            );
            let committed = committing.join().unwrap().unwrap();
            assert!(
                matches!(committed, CommitOutcome::NotCreated { .. }),
                "{committed:?}"
            );
            assert!(shutdown.join().unwrap());
        });
        assert_eq!(git(&root, &["rev-parse", "HEAD"]), before);
        assert_eq!(git(&root, &["diff", "--cached", "--name-only"]), "file");
        assert!(!root.join(".git/index.lock").exists());
        drop(other);
        server.join().unwrap();
    });
}

/// Closing the window, or losing the link, leaves Git to finish.
#[test]
fn a_connection_that_ends_cancels_nothing() {
    isolated(|window| {
        let root = window.root.clone();
        staged_behind_hook(&root, "while [ ! -e .git/go ]; do sleep 0.05; done");
        let before = git(&root, &["rev-parse", "HEAD"]);
        let (mut client, server) = connect(&window.host, 4);
        let lost = ask(
            &mut client,
            &commit(&root, Uuid::new_v4()),
            Duration::from_secs(2),
        );
        assert!(
            matches!(lost, Err(ControlError::ReplyTimeout { .. })),
            "{lost:?}"
        );
        drop(client);
        std::fs::write(root.join(".git/go"), "").unwrap();
        server.join().unwrap();
        assert_ne!(git(&root, &["rev-parse", "HEAD"]), before);
    });
}

#[test]
fn a_cancel_that_overtakes_its_commit_keeps_it_from_starting() {
    isolated(|window| {
        let root = window.root.clone();
        staged_behind_hook(&root, "exit 0");
        let before = git(&root, &["rev-parse", "HEAD"]);
        let operation = Uuid::new_v4();
        assert_eq!(
            ask(&mut window.client, &Request::Cancel { operation }, SOON).unwrap(),
            Changed::Cancel(Cancel::NotRunning)
        );
        let refused = ask(&mut window.client, &commit(&root, operation), SOON);
        assert!(
            matches!(
                refused,
                Err(ControlError::Remote {
                    code: ProtocolErrorCode::InvalidRequest,
                    ..
                })
            ),
            "{refused:?}"
        );
        assert!(!root.join(".git/hook-ran").exists());
        assert_eq!(git(&root, &["rev-parse", "HEAD"]), before);
    });
}

#[test]
fn an_agent_neither_makes_such_a_change_nor_cancels_one() {
    isolated(|window| {
        const AGENT: u64 = 4;
        let root = window.root.clone();
        staged_behind_hook(&root, "exit 0");
        let (mut agent, server) = connect(&window.host, AGENT);
        window
            .host
            .client_standing()
            .lock()
            .agent_clients
            .insert(AGENT, Lineage(TerminalId::new()));
        let operation = Uuid::new_v4();
        for request in [Request::Cancel { operation }, commit(&root, operation)] {
            let denied = ask(&mut agent, &request, SOON);
            assert!(
                matches!(
                    denied,
                    Err(ControlError::Remote {
                        code: ProtocolErrorCode::PermissionDenied,
                        ..
                    })
                ),
                "{denied:?}"
            );
        }
        assert!(!root.join(".git/hook-ran").exists());
        // Nor did the agent's cancel leave anything behind.
        let running = window.host.services().repository_changes().begin(operation);
        assert!(!running.unwrap().cancellation().is_cancelled());
        drop(agent);
        server.join().unwrap();
    });
}
