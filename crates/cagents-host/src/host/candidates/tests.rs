use super::*;
use crate::{
    candidates::{InlineComment, ListState, StewardMode},
    host::state::ClientId,
    terminal_ipc::{ClientRequest, ServerResponse},
};

use std::process::Command;

#[test]
fn named_candidate_revision_changes_after_writes_and_git_observation() {
    use crate::control::ControlClient;
    use std::{os::unix::net::UnixStream, thread};

    let (_temp, host, _repo, worktree) = fixture();
    let handle = host.lock().unwrap().candidates.clone().unwrap();
    handle.0.refresh.lock().unwrap().next = Some(Instant::now() + Duration::from_secs(60));
    let (stream, peer) = UnixStream::pair().unwrap();
    let daemon_host = Arc::clone(&host);
    let daemon = thread::spawn(move || client::serve_fixture_user(peer, 9, daemon_host));
    let mut client = ControlClient::from_stream(stream).unwrap();
    let read = |client: &mut ControlClient| client.candidate_revision().unwrap().unwrap();
    let initial = read(&mut client);
    let id = Uuid::new_v4();
    let candidate = create(&host, id, &worktree);
    let filed = read(&mut client);
    assert_eq!(filed.epoch, initial.epoch);
    assert!(filed.sequence > initial.sequence);
    assert_eq!(read(&mut client), filed);

    let page = client
        .list_candidates(
            ListFilter {
                state: Some(ListState::Active),
                ..ListFilter::default()
            },
            None,
            MAX_LIMIT,
        )
        .unwrap()
        .unwrap();
    assert_eq!(page.rows.len(), 1);
    assert_eq!(page.rows[0].candidate, candidate);
    assert_eq!(
        page.rows[0].diff_stat,
        Some(crate::candidates::DiffStat::default())
    );
    assert_eq!(page.earlier, None);
    assert_eq!(read(&mut client), filed);

    let request = Request::MarkViewed {
        id,
        through_ms: candidate.updated_ms,
    };
    send(&host, request.clone());
    let viewed = read(&mut client);
    assert!(viewed.sequence > filed.sequence);
    send(&host, request);
    assert_eq!(read(&mut client), viewed);

    git(&worktree, &["commit", "--allow-empty", "-m", "Follow-up"]);
    handle.refresh_observations(&host);
    let changed = read(&mut client);
    assert!(changed.sequence > viewed.sequence);
    assert_eq!(read(&mut client), changed);

    drop(client);
    daemon.join().unwrap();
}

#[test]
fn named_candidate_reads_require_negotiation() {
    use crate::terminal_ipc::{
        ClientEnvelope, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
        named::{CandidateRevision, NamedEnvelope, Operation},
        read_frame, write_frame,
    };
    use std::{os::unix::net::UnixStream, thread};

    let (_temp, host, _repo, _worktree) = fixture();
    let proof = host.lock().unwrap().proof().clone();
    let (mut stream, peer) = UnixStream::pair().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let daemon = thread::spawn(move || client::serve_fixture_user(peer, 9, host));
    write_frame(
        &mut stream,
        &ClientEnvelope {
            version: PROTOCOL_VERSION,
            request_id: 1,
            proof: None,
            request: ClientRequest::Connect {
                expected_host: Some(proof.clone()),
                resume: Vec::new(),
            },
        },
    )
    .unwrap();
    let connected: ServerEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert!(matches!(
        connected.message,
        ServerMessage::Response {
            response: ServerResponse::Connected { .. }
        }
    ));
    let named = NamedEnvelope::new(
        PROTOCOL_VERSION,
        2,
        proof.clone(),
        CandidateRevision::CAPABILITY,
        CandidateRevision,
    )
    .unwrap();
    write_frame(&mut stream, &named.wire()).unwrap();
    let answer: ServerEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert_eq!(answer.request_id, Some(2));
    assert!(
        matches!(answer.message, ServerMessage::Error(error) if error.code == ProtocolErrorCode::InvalidRequest)
    );

    write_frame(
        &mut stream,
        &ClientEnvelope {
            version: PROTOCOL_VERSION,
            request_id: 3,
            proof: Some(proof),
            request: ClientRequest::Candidates {
                authority: Authority::default(),
                request: Request::List {
                    project: None,
                    before: None,
                    limit: 1,
                },
            },
        },
    )
    .unwrap();
    let answer: ServerEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert_eq!(answer.request_id, Some(3));
    assert!(matches!(answer.message, ServerMessage::Response {
        response: ServerResponse::Candidates(response)
    } if matches!(*response, Response::List(_))));
    drop(stream);
    daemon.join().unwrap();
}

#[test]
fn list_filters_before_paging_through_closed_history() {
    let (_temp, host, repo, worktree) = fixture();
    let original = create(&host, Uuid::new_v4(), &worktree);
    let handle = host.lock().unwrap().candidates.clone().unwrap();
    let mut stored = handle.store();
    let queued = Candidate {
        id: Uuid::new_v4(),
        state: State::Queued {
            mode: StewardMode::Soft,
            attempt: Uuid::new_v4(),
        },
        ..original.clone()
    };
    stored.create(queued.clone(), "queued").unwrap();
    let elsewhere = Candidate {
        id: Uuid::new_v4(),
        project: repo.join("elsewhere"),
        ..original.clone()
    };
    stored.create(elsewhere.clone(), "elsewhere").unwrap();
    let promoted = Candidate {
        id: Uuid::new_v4(),
        worktree: repo.join("old"),
        state: State::Promoted {
            pull_request: "https://example.invalid/pull/1".into(),
        },
        ..original.clone()
    };
    stored.create(promoted.clone(), "promoted").unwrap();
    for _ in 0..1001 {
        stored
            .create(
                Candidate {
                    id: Uuid::new_v4(),
                    state: State::Discarded,
                    ..original.clone()
                },
                "discarded",
            )
            .unwrap();
    }
    drop(stored);

    let mut filter = ListFilter {
        project: Some(repo.clone()),
        state: Some(ListState::Active),
        has_pull_request: Some(false),
    };
    let first = handle
        .list_filtered(&host, filter.clone(), None, 1)
        .unwrap();
    assert_eq!(first.rows[0].candidate.id, queued.id);
    let second = handle
        .list_filtered(&host, filter.clone(), first.earlier, 1)
        .unwrap();
    assert_eq!(second.rows[0].candidate.id, original.id);
    assert_eq!(second.earlier, None);

    filter.project = Some(original.project.clone());
    filter.has_pull_request = Some(true);
    let worktrees = [(original.project.clone(), worktree, original.branch.clone())];
    let page = handle
        .store()
        .list_filtered(&filter, None, 50, &worktrees)
        .unwrap();
    assert_eq!(
        page.candidates.iter().map(|row| row.id).collect::<Vec<_>>(),
        [queued.id, original.id]
    );
    filter.state = Some(ListState::Closed);
    let page = handle
        .store()
        .list_filtered(&filter, None, 50, &[])
        .unwrap();
    assert_eq!(page.candidates[0].id, promoted.id);
    assert_eq!(page.earlier, None);
}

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
fn candidate_list_counts_the_latest_diff_and_backfills_archived_rows() {
    use crate::candidates::DiffStat;

    let (temp, host, repo, worktree) = fixture();
    std::fs::write(repo.join("notes"), "Remove this\nKeep this\n").unwrap();
    git(&repo, &["add", "notes"]);
    git(&repo, &["commit", "-m", "Notes"]);
    git(&worktree, &["merge", "--ff-only", "main"]);

    let id = Uuid::new_v4();
    create(&host, id, &worktree);
    let handle = host.lock().unwrap().candidates.clone().unwrap();
    let read = || {
        handle
            .project_list_rows(&host, list(&host))
            .unwrap()
            .pop()
            .unwrap()
    };
    assert_eq!(read().diff_stat, Some(DiffStat::default()));

    std::fs::write(worktree.join("notes"), "New one\nNew two\nKeep this\n").unwrap();
    git(&worktree, &["commit", "-am", "Revise notes"]);
    assert_eq!(
        read().diff_stat,
        Some(DiffStat {
            files: 1,
            additions: 2,
            deletions: 1
        })
    );

    std::fs::write(
        worktree.join("notes"),
        "New one\nNew two\nNew three\nKeep this\n",
    )
    .unwrap();
    git(&worktree, &["commit", "-am", "Finish notes"]);
    show(&host, Request::Discard { id });
    let archived = Some(DiffStat {
        files: 1,
        additions: 3,
        deletions: 1,
    });
    assert_eq!(read().diff_stat, archived);

    // A v1 store already had the observed object IDs, but no count yet.
    let database = rusqlite::Connection::open(temp.path().join("candidates.sqlite3")).unwrap();
    database
        .execute_batch("DROP TABLE candidate_diff_stats; DROP TABLE candidate_author_identity;")
        .unwrap();
    let migrated = Handle::at(&temp.path().join("candidates.sqlite3")).unwrap();
    host.lock().unwrap().candidates = Some(migrated.clone());
    git(&repo, &["worktree", "remove", worktree.to_str().unwrap()]);
    git(&repo, &["branch", "-D", "work"]);
    let read_migrated = || {
        migrated
            .project_list_rows(&host, list(&host))
            .unwrap()
            .pop()
            .unwrap()
    };
    let row = read_migrated();
    assert!(row.candidate.worktree_gone);
    assert_eq!(row.diff_stat, None);
    migrated.backfill_closed_stats(&host);
    assert_eq!(read_migrated().diff_stat, archived);
    assert!(migrated.store().row_metadata(std::iter::once(id)).unwrap()[&id].diff_checked);
}

#[test]
fn candidate_list_keeps_filed_author_identity_and_reports_live_activity() {
    use crate::{
        agent::{Activity as AgentActivity, ActivityState, Provider},
        agent_execution::HostedSession,
        candidates::{Activity, AuthorIdentity},
        model::{LaunchRecipe, TerminalContinuity},
        terminal::{RenderStreamFixture, TerminalEvent},
        terminal_ipc::TerminalDescriptor,
    };

    let (temp, host, _repo, worktree) = fixture();
    host.lock().unwrap().install_model(
        crate::host::model::Registry::at(&temp.path().join("workspace.sqlite3")).unwrap(),
    );
    let launch = |directory: PathBuf| {
        let terminal = TerminalId::new();
        let fixture = RenderStreamFixture::new(|_| {});
        let recipe = LaunchRecipe::shell(directory).unwrap();
        let mut state = host.lock().unwrap();
        let proof = state.proof();
        let mut session = TerminalDescriptor::relaunchable(terminal, recipe, None).session;
        session.continuity = TerminalContinuity::Live {
            host_session_id: proof.host_session_id.clone(),
            boot_id: proof.boot_id.clone(),
            host_incarnation: proof.host_incarnation.clone(),
        };
        state.reserve_spawn(terminal).unwrap();
        state
            .finish_spawn(USER, session.clone(), fixture.handle.clone(), false)
            .unwrap();
        (session, fixture)
    };

    let (author, working) = launch(worktree.clone());
    working.set_agent_activity(Some(AgentActivity::new(
        Provider::Claude,
        ActivityState::Working,
    )));
    crate::host::state::record_event(
        &Arc::downgrade(&host),
        author.id,
        TerminalEvent::ConversationTitleChanged("Review transport".into()),
    );
    let registry = agent_execution::registry(&host).unwrap();
    let authority = registry
        .lock()
        .unwrap()
        .register_agent_authority(&HostedSession::Terminal(author.clone()))
        .unwrap();
    let id = Uuid::new_v4();
    client::process_request(
        &host,
        AGENT,
        ClientRequest::Candidates {
            authority,
            request: Request::Create {
                id,
                title: "Transport patch".into(),
                description: String::new(),
                directory: None,
                base_branch: Some("main".into()),
            },
        },
    )
    .unwrap();

    let read = || {
        let handle = host.lock().unwrap().candidates.clone().unwrap();
        handle
            .project_list_rows(&host, list(&host))
            .unwrap()
            .pop()
            .unwrap()
    };
    let identity = Some(AuthorIdentity {
        title: Some("Review transport".into()),
        provider: Some(Provider::Claude),
    });
    assert_eq!(read().author_identity, identity);
    assert_eq!(read().activity, Some(Activity::Working));

    let nested = worktree.join("nested");
    std::fs::create_dir(&nested).unwrap();
    let (peer, waiting) = launch(nested);
    waiting.set_agent_activity(Some(AgentActivity::new(
        Provider::Codex,
        ActivityState::Question,
    )));
    assert_eq!(read().activity, Some(Activity::Waiting));

    // Both workers can leave the directory and a downgraded store can
    // rewrite the v1 record without losing the identity.
    {
        let mut state = host.lock().unwrap();
        state.terminals.remove(&author.id);
        state.terminals.remove(&peer.id);
    }
    let file = temp.path().join("candidates.sqlite3");
    let database = rusqlite::Connection::open(&file).unwrap();
    database
        .execute(
            "UPDATE candidates SET record = json_set(record, '$.title', 'Edited after downgrade')",
            [],
        )
        .unwrap();
    host.lock().unwrap().candidates = Some(Handle::at(&file).unwrap());
    let row = read();
    assert_eq!(row.candidate.title, "Edited after downgrade");
    assert!(row.candidate.session_ended);
    assert_eq!(row.author_identity, identity);
    assert_eq!(row.activity, None);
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
