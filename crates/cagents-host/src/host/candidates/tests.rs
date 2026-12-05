use super::*;
use crate::{
    candidates::{InlineComment, StewardMode},
    host::state::ClientId,
    terminal_ipc::{ClientRequest, ServerResponse},
};

use std::process::Command;

const USER: ClientId = 1;
const AGENT: ClientId = 2;

fn fixture() -> (tempfile::TempDir, SharedHost, PathBuf, PathBuf) {
    let temp = tempfile::Builder::new()
        .prefix("cagents-candidates-")
        .tempdir_in("/var/tmp")
        .unwrap();
    let repo = temp.path().join("main");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "--initial-branch=main"]);
    git(&repo, &["commit", "--allow-empty", "-m", "Base"]);
    let worktree = temp.path().join("work");
    git(
        &repo,
        &["worktree", "add", "-b", "work", worktree.to_str().unwrap()],
    );
    let db = temp.path().join("candidates.sqlite3");
    let host = crate::host::service::test_host();
    let mut state = host.lock().unwrap();
    state.candidates = Some(Handle::at(&db).unwrap());
    state.register_client(USER);
    state.register_client(AGENT);
    state.record_client_peer(AGENT, None, true);
    drop(state);
    (temp, host, repo, worktree)
}

fn git(directory: &Path, arguments: &[&str]) -> String {
    let output = Command::new("git")
        .args([
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "user.name=Candidate Fixture",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(arguments)
        .current_dir(directory)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn send(host: &SharedHost, request: Request) -> Response {
    let (response, _, _) = client::process_request(
        host,
        USER,
        ClientRequest::Candidates {
            authority: Authority::default(),
            request,
        },
    )
    .unwrap();
    let ServerResponse::Candidates(response) = response else {
        panic!("expected a candidate response");
    };
    *response
}

fn show(host: &SharedHost, request: Request) -> Candidate {
    let Response::Candidate(candidate) = send(host, request) else {
        panic!("expected a candidate");
    };
    *candidate
}

fn create(host: &SharedHost, id: CandidateId, worktree: &Path) -> Candidate {
    show(
        host,
        Request::Create {
            id,
            title: "Review this change".into(),
            description: "## Context\nReview notes".into(),
            directory: Some(worktree.to_owned()),
            base_branch: Some("main".into()),
        },
    )
}

fn timeline(
    host: &SharedHost,
    id: CandidateId,
    before: Option<i64>,
    limit: u16,
) -> crate::candidates::TimelinePage {
    let Response::Timeline(page) = send(host, Request::Timeline { id, before, limit }) else {
        panic!("expected a timeline");
    };
    page
}

#[test]
fn candidate_history_survives_git_removal_and_a_daemon_restart() {
    let (temp, host, repo, worktree) = fixture();
    let id = Uuid::new_v4();
    let created = create(&host, id, &worktree);
    assert_eq!(created.state, State::Open);
    assert_eq!(created.channel, None);
    assert_eq!(created.branch, "work");
    assert_eq!(created.project, repo.join(".git"));

    let viewed = show(
        &host,
        Request::MarkViewed {
            id,
            through_ms: created.updated_ms,
        },
    );
    assert_eq!(viewed.updated_ms, created.updated_ms);
    git(
        &worktree,
        &["commit", "--allow-empty", "-m", "Candidate work"],
    );
    let oid = git(&worktree, &["rev-parse", "HEAD"]);
    let observed = timeline(&host, id, None, 50);
    assert!(
        matches!(&observed.events.last().unwrap().kind, EventKind::Commit { oid: observed } if *observed == oid)
    );
    assert_eq!(timeline(&host, id, None, 50), observed);

    let attempt = Uuid::new_v4();
    let queued = show(
        &host,
        Request::Queue {
            id,
            mode: StewardMode::Soft,
            attempt,
        },
    );
    assert_eq!(
        queued.state,
        State::Queued {
            mode: StewardMode::Soft,
            attempt
        }
    );
    let url = "https://example.invalid/project/pull/1".to_owned();
    let promoted = show(
        &host,
        Request::FinishStewarding {
            id,
            attempt,
            detail: Some("Reviewed".into()),
            pull_request: Some(url.clone()),
        },
    );
    assert_eq!(promoted.state, State::Promoted { pull_request: url });
    assert!(promoted.updated_ms > promoted.last_viewed_ms.unwrap());
    // A delayed view never acknowledges later work and a create replay never
    // replaces the edited state.
    assert_eq!(
        show(
            &host,
            Request::MarkViewed {
                id,
                through_ms: created.updated_ms
            }
        )
        .last_viewed_ms,
        viewed.last_viewed_ms
    );
    assert_eq!(create(&host, id, &worktree).state, promoted.state);

    git(&repo, &["worktree", "remove", worktree.to_str().unwrap()]);
    git(&repo, &["branch", "-D", "work"]);
    let reopened = Handle::at(&temp.path().join("candidates.sqlite3")).unwrap();
    host.lock().unwrap().candidates = Some(reopened);
    let Response::List(page) = send(
        &host,
        Request::List {
            project: Some(repo),
            before: None,
            limit: 1,
        },
    ) else {
        panic!("expected a list");
    };
    assert_eq!(page.candidates.len(), 1);
    assert!(page.candidates[0].worktree_gone);
    assert_eq!(page.candidates[0].state, promoted.state);
    let newest = timeline(&host, id, None, 2);
    assert!(matches!(
        newest.events[0].kind,
        EventKind::PullRequestOpened { .. }
    ));
    let older = timeline(&host, id, newest.earlier, 50);
    assert!(older.events.iter().any(
        |event| matches!(&event.kind, EventKind::Commit { oid: observed } if *observed == oid)
    ));
    assert!(
        older
            .events
            .iter()
            .any(|event| matches!(event.kind, EventKind::StewardingFinished { .. }))
    );
}

fn list(host: &SharedHost) -> Vec<Candidate> {
    let Response::List(page) = send(
        host,
        Request::List {
            project: None,
            before: None,
            limit: 50,
        },
    ) else {
        panic!("expected a list");
    };
    page.candidates
}

#[test]
fn listing_marks_a_candidate_with_new_commits_updated_since_it_was_viewed() {
    let (_temp, host, _repo, worktree) = fixture();
    let id = Uuid::new_v4();
    let created = create(&host, id, &worktree);
    let viewed = show(
        &host,
        Request::MarkViewed {
            id,
            through_ms: created.updated_ms,
        },
    );
    // Unmoved tips leave the candidate as it was viewed.
    assert_eq!(list(&host)[0].updated_ms, viewed.updated_ms);

    git(
        &worktree,
        &["commit", "--allow-empty", "-m", "Candidate work"],
    );
    let oid = git(&worktree, &["rev-parse", "HEAD"]);
    let listed = list(&host);
    assert!(listed[0].updated_ms > viewed.last_viewed_ms.unwrap());
    // The list recorded the commit; the timeline finds it without moving
    // the candidate again.
    let page = timeline(&host, id, None, 50);
    assert!(
        matches!(&page.events.last().unwrap().kind, EventKind::Commit { oid: observed } if *observed == oid)
    );
    assert_eq!(list(&host)[0].updated_ms, listed[0].updated_ms);
}

#[test]
fn feedback_failure_is_retryable_with_one_anchored_timeline_event() {
    let (_temp, host, _repo, worktree) = fixture();
    let id = Uuid::new_v4();
    let candidate = create(&host, id, &worktree);
    let feedback_id = Uuid::new_v4();
    let commit = git(&worktree, &["rev-parse", "HEAD"]);
    let feedback = Feedback::Review(vec![InlineComment {
        file: "src/lib.rs".into(),
        line: 17,
        commit: commit.clone(),
        text: "Could this preserve ordering?".into(),
    }]);
    assert_eq!(
        feedback_text(&candidate, &feedback).unwrap(),
        format!(
            "Feedback on candidate \"Review this change\" ({id})\n\nsrc/lib.rs:17 ({commit})\nCould this preserve ordering?"
        )
    );
    let request = Request::Feedback {
        id,
        feedback_id,
        feedback,
        destination: FeedbackDestination::Author,
    };
    assert!(matches!(
        send(&host, request.clone()),
        Response::Feedback(FeedbackReceipt {
            delivery: FeedbackDelivery::Failed(_),
            ..
        })
    ));
    let replay = send(&host, request);
    let Response::Feedback(receipt) = replay else {
        panic!("expected receipt");
    };
    let events = timeline(&host, id, None, 50).events;
    assert_eq!(events.len(), 2);
    assert_eq!(events.last(), Some(&receipt.event));
}

#[test]
fn hosted_peer_cannot_use_user_feedback_or_mark_viewed_without_a_credential() {
    let (_temp, host, _repo, worktree) = fixture();
    let id = Uuid::new_v4();
    let candidate = create(&host, id, &worktree);
    for request in [
        Request::Feedback {
            id,
            feedback_id: Uuid::new_v4(),
            feedback: Feedback::Comment("Please revise".into()),
            destination: FeedbackDestination::Author,
        },
        Request::MarkViewed {
            id,
            through_ms: candidate.updated_ms,
        },
        Request::Discard { id },
    ] {
        assert_eq!(
            client::process_request(
                &host,
                AGENT,
                ClientRequest::Candidates {
                    authority: Authority::default(),
                    request
                }
            )
            .unwrap_err()
            .code,
            ProtocolErrorCode::PermissionDenied
        );
    }
    assert_eq!(timeline(&host, id, None, 50).events.len(), 1);
}

#[test]
fn a_newer_store_is_left_intact_for_reupgrade() {
    let temp = tempfile::Builder::new()
        .prefix("cagents-candidate-schema-")
        .tempdir_in("/var/tmp")
        .unwrap();
    let file = temp.path().join("candidates.sqlite3");
    drop(Handle::at(&file).unwrap());
    let db = rusqlite::Connection::open(&file).unwrap();
    db.execute_batch("PRAGMA user_version=19; CREATE TABLE future(data TEXT); INSERT INTO future VALUES ('keep');").unwrap();
    assert!(Handle::at(&file).err().unwrap().contains("newer version"));
    assert_eq!(
        db.query_row("SELECT data FROM future", [], |row| row.get::<_, String>(0))
            .unwrap(),
        "keep"
    );
    assert_eq!(
        db.pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))
            .unwrap(),
        19
    );
}

#[test]
fn lazy_channel_links_both_ways_and_reopens_a_closed_project() {
    let (temp, host, _repo, worktree) = fixture();
    host.lock().unwrap().install_model(
        crate::host::model::Registry::at(&temp.path().join("workspace.sqlite3")).unwrap(),
    );
    let id = Uuid::new_v4();
    let candidate = create(&host, id, &worktree);
    let handle = host.lock().unwrap().candidates.clone().unwrap();
    assert_eq!(candidate.channel, None);

    // A reservation survives dying between the SQLite and workspace writes.
    let reserved = ChannelId::new();
    handle.store().reserve_channel(id, reserved).unwrap();
    assert_eq!(
        send(&host, Request::ByChannel { channel: reserved }),
        Response::ByChannel(None)
    );
    assert_eq!(
        show(&host, Request::EnsureChannel { id }).channel,
        Some(reserved)
    );
    assert_eq!(
        show(&host, Request::EnsureChannel { id }).channel,
        Some(reserved)
    );
    let Response::ByChannel(Some(linked)) = send(&host, Request::ByChannel { channel: reserved })
    else {
        panic!("expected the workspace channel to point back to its candidate");
    };
    assert_eq!(linked.id, id);
    assert_eq!(linked.channel, Some(reserved));

    let (response, _, _) = client::process_request(
        &host,
        USER,
        ClientRequest::EditWorkspaceModel {
            edit: ModelEdit::CloseProject {
                repository: candidate.project.clone(),
            },
        },
    )
    .unwrap();
    assert!(matches!(response, ServerResponse::WorkspaceModel { .. }));
    assert_eq!(show(&host, Request::Show { id }).channel, None);
    let replacement = show(&host, Request::EnsureChannel { id }).channel.unwrap();
    assert_ne!(replacement, reserved);
    assert!(matches!(
        send(
            &host,
            Request::ByChannel {
                channel: replacement
            }
        ),
        Response::ByChannel(Some(_))
    ));
}

#[test]
fn a_late_stewarding_result_cannot_finish_the_current_attempt() {
    let (_temp, host, _repo, worktree) = fixture();
    let id = Uuid::new_v4();
    create(&host, id, &worktree);
    let first = Uuid::new_v4();
    show(
        &host,
        Request::Queue {
            id,
            mode: StewardMode::Soft,
            attempt: first,
        },
    );
    let finish = Request::FinishStewarding {
        id,
        attempt: first,
        detail: None,
        pull_request: None,
    };
    assert_eq!(show(&host, finish.clone()).state, State::Open);
    let second = Uuid::new_v4();
    let active = show(
        &host,
        Request::Queue {
            id,
            mode: StewardMode::Merge,
            attempt: second,
        },
    );
    assert!(
        client::process_request(
            &host,
            USER,
            ClientRequest::Candidates {
                authority: Authority::default(),
                request: finish
            },
        )
        .is_err()
    );
    assert_eq!(show(&host, Request::Show { id }).state, active.state);
}

#[test]
fn candidate_writes_decline_readmission_once_exit_is_reserved() {
    let (_temp, host, _repo, worktree) = fixture();
    let id = Uuid::new_v4();
    create(&host, id, &worktree);
    let handle = host.lock().unwrap().candidates.clone().unwrap();
    let gate = client::control_gate(&host);
    let running = gate.shared();
    assert!(gate.exit_exclusive(true).is_none());

    std::thread::scope(|scope| {
        let (send, receipt) = std::sync::mpsc::sync_channel(1);
        let host = &host;
        scope.spawn(move || {
            send.send(handle.process(host, Authority::default(), Request::Discard { id }))
                .unwrap();
        });
        let refused = receipt.recv_timeout(std::time::Duration::from_secs(2));
        drop(running);
        drop(gate.exit_exclusive(false));
        let error = refused
            .expect("the candidate writer stalled behind daemon exit")
            .unwrap_err();
        assert_eq!(error, ProtocolError::daemon_shutdown_committed());
    });
}
