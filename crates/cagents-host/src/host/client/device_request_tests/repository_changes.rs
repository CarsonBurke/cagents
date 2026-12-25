//! A window on another computer cancels a commit it started here.
use super::{
    worktree_creation::{connect, git, isolated},
    *,
};
use crate::{
    agent_execution::Authority,
    control::{ControlClient, ControlError},
    device_service::repository_change::{Cancel, Reply as Changed, Request},
    host::client::control_gate,
    repository::{CommitOutcome, CommitRequest, RepositoryReply, RepositoryRequest},
};
use std::sync::atomic::{AtomicBool, Ordering};
use uuid::Uuid;

/// Long before a request that should be answered isn't.
pub(super) const SOON: Duration = Duration::from_secs(60);

/// Outlasts anything a test waits for, and ends by itself before the test's
/// own process is given up on.
const LONG_HOOK: &str = "exec sleep 90";

/// Has commits in `root` run `script` first, with something staged for one.
/// The hook writes down its process as it starts, complete once it is there.
fn staged_behind_hook(root: &Path, script: &str) {
    use std::os::unix::fs::PermissionsExt;

    git(root, &["config", "user.name", "Test"]);
    git(root, &["config", "user.email", "test@example.invalid"]);
    std::fs::write(root.join("file"), "one\n").unwrap();
    git(root, &["add", "file"]);
    let hook = root.join(".git/hooks/pre-commit");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(
        &hook,
        format!(
            "#!/bin/sh\necho $$ > .git/hook-ran.new\nmv .git/hook-ran.new .git/hook-ran\n{script}\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// [`wait_until`] for what a loaded machine may take long to do.
pub(super) fn eventually(ready: impl Fn() -> bool) {
    let deadline = Instant::now() + SOON;
    while !ready() {
        assert!(Instant::now() < deadline, "it never happened");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Waits for the process whose number `written` holds to have ended.
pub(super) fn ended(written: &Path) {
    let process = std::fs::read_to_string(written).unwrap();
    // Whoever adopted it may not have reaped it yet.
    eventually(|| {
        std::fs::read_to_string(format!("/proc/{}/stat", process.trim()))
            .map_or(true, |stat| stat.contains(") Z "))
    });
}

fn hook_ran(root: &Path) -> bool {
    root.join(".git/hook-ran").exists()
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

pub(super) fn ask(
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

/// A shutdown waits for the commit, and so does whoever authenticates after
/// it. The cancel, which comes later still, must not.
#[test]
fn a_window_cancels_its_commit_from_another_connection_while_a_shutdown_waits() {
    isolated(|window| {
        let root = window.root.clone();
        staged_behind_hook(&root, LONG_HOOK);
        let before = git(&root, &["rev-parse", "HEAD"]);
        let operation = Uuid::new_v4();
        let host = Arc::clone(&window.host);
        let gate = control_gate(&host);
        let let_in = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let committing = scope
                .spawn(|| ask(&mut window.client, &commit(&root, operation), SOON).map(outcome));
            eventually(|| hook_ran(&root) || committing.is_finished());
            let shutdown = scope.spawn(|| gate.exclusive_until(Instant::now() + SOON).is_some());
            assert!(gate.wait_for_queued_exclusive(SOON));

            let (mut authenticating, authenticating_server) = connect(&host, 5);
            let let_in = &let_in;
            let authenticating = scope.spawn(move || {
                let answer = authenticating.authenticate(Authority::default());
                let_in.store(answer.is_ok(), Ordering::SeqCst);
            });
            // As the window connects to cancel.
            let (mut other, server) = connect(&host, 4);
            let stranger = Request::Cancel {
                operation: Uuid::new_v4(),
            };
            assert_eq!(
                ask(&mut other, &stranger, SOON).unwrap(),
                Changed::Cancel(Cancel::NotRunning)
            );
            assert!(!committing.is_finished());
            assert!(!let_in.load(Ordering::SeqCst), "it waits for the commit");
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
            authenticating.join().unwrap();
            drop(other);
            server.join().unwrap();
            authenticating_server.join().unwrap();
        });
        ended(&root.join(".git/hook-ran"));
        assert_eq!(git(&root, &["rev-parse", "HEAD"]), before);
        assert_eq!(git(&root, &["diff", "--cached", "--name-only"]), "file");
        assert!(!root.join(".git/index.lock").exists());
    });
}

/// Closing the window, or losing the link, leaves Git to finish.
#[test]
fn a_connection_that_ends_cancels_nothing() {
    isolated(|window| {
        let root = window.root.clone();
        staged_behind_hook(
            &root,
            "tries=0\nwhile [ ! -e .git/go ] && [ $tries -lt 900 ]; do sleep 0.1; tries=$((tries + 1)); done",
        );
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
        eventually(|| hook_ran(&root));
        drop(client);
        // Long enough for a commit that did end with it to have ended.
        std::thread::sleep(Duration::from_millis(500));
        std::fs::write(root.join(".git/go"), "").unwrap();
        server.join().unwrap();
        eventually(|| git(&root, &["rev-parse", "HEAD"]) != before);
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
        assert!(!hook_ran(&root));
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
        assert!(!hook_ran(&root));
        // Nor did the agent's cancel leave anything behind.
        let running = window.host.services().repository_changes().begin(operation);
        assert!(!running.unwrap().cancellation().is_cancelled());
        drop(agent);
        server.join().unwrap();
    });
}

/// As for a change that can't be cancelled: a slow link may have held it.
#[test]
fn a_cancellable_change_is_dated_from_what_its_window_heard_last() {
    use crate::process::clock::BootInstant;

    isolated(|window| {
        let heard = BootInstant::now();
        std::thread::sleep(Duration::from_millis(20));
        let request = Request::Cancel {
            operation: Uuid::new_v4(),
        };
        ask(&mut window.client, &request, SOON).unwrap();
        assert!(window.host.client_standing().asked(3) <= heard);
    });
}
