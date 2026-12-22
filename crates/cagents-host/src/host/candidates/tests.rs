use super::*;
use crate::{
    candidates::{
        InlineComment, ListState, StewardMode,
        items::{ItemRef, ItemRequest},
    },
    host::state::ClientId,
    terminal_ipc::{ClientRequest, ServerResponse},
};

use std::process::Command;

#[test]
fn named_candidate_revision_changes_after_writes_and_git_observation() {
    use crate::control::ControlClient;
    use std::{os::unix::net::UnixStream, thread};

    let (_temp, host, _repo, worktree) = fixture();
    let handle = host.services().candidates().unwrap();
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
        named::{CandidateItems, CandidateRevision, NamedEnvelope, Operation},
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
    let revision = NamedEnvelope::new(
        PROTOCOL_VERSION,
        2,
        proof.clone(),
        CandidateRevision::CAPABILITY,
        CandidateRevision,
    );
    let items = NamedEnvelope::new(
        PROTOCOL_VERSION,
        3,
        proof.clone(),
        CandidateItems::CAPABILITY,
        CandidateItems {
            authority: Authority::default(),
            request: ItemRequest::Read { items: Vec::new() },
        },
    );
    for (id, named) in [(2, revision), (3, items)] {
        write_frame(&mut stream, &named.unwrap().wire()).unwrap();
        let answer: ServerEnvelope = read_frame(&mut stream).unwrap().unwrap();
        assert_eq!(answer.request_id, Some(id));
        assert!(
            matches!(answer.message, ServerMessage::Error(error) if error.code == ProtocolErrorCode::InvalidRequest)
        );
    }

    write_frame(
        &mut stream,
        &ClientEnvelope {
            version: PROTOCOL_VERSION,
            request_id: 4,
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
    assert_eq!(answer.request_id, Some(4));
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
    let handle = host.services().candidates().unwrap();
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

pub(in crate::host) fn fixture() -> (tempfile::TempDir, SharedHost, PathBuf, PathBuf) {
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
    state
        .services
        .set_candidates(Some(Handle::at(&db).unwrap()));
    state.register_client(USER);
    state.register_client(AGENT);
    state.record_client_peer(AGENT, None, true, None);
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

fn board_item() -> ItemRef {
    ItemRef {
        project: "/repo/.git".into(),
        key: crate::work::ItemKey::Branch("fix".into()),
        pull_request: None,
        worktree: None,
    }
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
    host.services().set_candidates(Some(reopened));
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
    let handle = host.services().candidates().unwrap();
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
    host.services().set_candidates(Some(migrated.clone()));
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
        let handle = host.services().candidates().unwrap();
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
    host.services()
        .set_candidates(Some(Handle::at(&file).unwrap()));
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

fn install_execution_registry(host: &SharedHost, path: &Path) {
    host.services()
        .set_execution_registry(Some(Arc::new(Mutex::new(Registry::at(path).unwrap()))));
}

fn install_feedback_author(
    host: &SharedHost,
    candidate: &Candidate,
) -> (
    crate::candidates::Author,
    crate::chat::runtime::courier_tests::RequestRaceFixture,
) {
    use crate::chat::runtime::courier_tests::RequestRaceFixture;
    let actor = RequestRaceFixture::new();
    let session = TerminalId::new();
    let mut recipe = crate::model::LaunchRecipe::shell(candidate.worktree.clone()).unwrap();
    recipe.program = "/bin/cat".into();
    recipe.arguments.clear();
    let author = crate::candidates::Author {
        session,
        lineage: Lineage(session),
        channel: None,
        transcript_item: None,
        identity: None,
    };
    let handle = {
        let mut state = host.lock().unwrap();
        state.chats.insert(session, {
            let __exec_instance = Uuid::new_v4();
            let __session = crate::chat::Session {
                id: session,
                proof: None,
                terminal: None,
                native_continuity: Default::default(),
                owned_codex_listener: None,
                launch: crate::chat::Launch {
                    provider: crate::agent::Provider::Omp,
                    recipe,
                    session_id: None,
                    draft_model: None,
                },
            };
            let __handle = actor.handle.clone();
            let __stream = crate::host::chat::presentation::ChatStream::shared(
                __handle.clone(),
                __exec_instance,
                &__session,
                Default::default(),
                Default::default(),
            );
            crate::host::chat::Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                completion_observed: false,
                stream: __stream,
            }
        });
        state.services.candidates().unwrap()
    };
    handle
        .store()
        .edit(candidate.id, |candidate| {
            candidate.author = Some(author.clone());
            Ok(vec![])
        })
        .unwrap();
    (author, actor)
}

#[test]
fn author_feedback_timeline_tracks_delivery_and_reposts_after_workspace_downgrade() {
    use crate::agent_execution::mailbox::{Receipt, State as MailboxState};

    let (temp, host, _repo, worktree) = fixture();
    let registry_path = temp.path().join("model.sqlite3");
    install_execution_registry(&host, &registry_path);
    let id = Uuid::new_v4();
    let candidate = create(&host, id, &worktree);
    let (author, mut actor) = install_feedback_author(&host, &candidate);
    let feedback_id = Uuid::new_v4();
    let message = MessageId::from_uuid(feedback_id);
    let request = Request::Feedback {
        id,
        feedback_id,
        feedback: Feedback::Comment("Please preserve ordering.".into()),
        destination: FeedbackDestination::Author,
    };
    let post = || {
        let Response::Feedback(receipt) = send(&host, request.clone()) else {
            panic!("expected feedback receipt");
        };
        assert_eq!(
            receipt.delivery,
            FeedbackDelivery::AuthorMailbox {
                message,
                state: Some(MailboxState::Pending),
            }
        );
        receipt.event
    };
    let first = post();
    let assert_delivery = |expected| {
        let events = timeline(&host, id, None, 50).events;
        assert_eq!(events.len(), 2);
        let event = &events[1];
        assert_eq!(event.sequence, first.sequence);
        assert!(matches!(
            event.kind,
            EventKind::Feedback {
                delivery: FeedbackDelivery::AuthorMailbox { message: found, state },
                ..
            } if found == message && state == expected
        ));
    };
    assert_delivery(Some(MailboxState::Pending));
    assert_eq!(post(), first);

    drop(host.services().take_execution_registry());
    Registry::downgrade_at(&registry_path, 44).unwrap().unwrap();
    install_execution_registry(&host, &registry_path);
    assert_delivery(None);
    assert_eq!(post(), first);
    assert_delivery(Some(MailboxState::Pending));

    let registry = agent_execution::registry(&host).unwrap();
    let now = agent_execution::now();
    {
        let mut registry = registry.lock().unwrap();
        let claim = registry
            .deliver_messages(&[message], author.session, now, Uuid::new_v4())
            .unwrap();
        assert_eq!(claim.ids, [message]);
        registry
            .settle_conversation_claim(&claim, crate::host::model::ClaimOutcome::KeepDelivered)
            .unwrap();
    }
    assert_delivery(Some(MailboxState::Delivered));
    registry
        .lock()
        .unwrap()
        .acknowledge_messages(
            Some(author.lineage),
            Some(author.session),
            &Receipt { ids: vec![message] },
            now,
        )
        .unwrap();
    assert_delivery(Some(MailboxState::Read));
    actor.close();
}

#[test]
fn startup_repairs_feedback_from_durable_handoffs_without_sending_again() {
    use crate::agent::Provider;
    use crate::agent_execution::{
        Destination, Placement, Spec, Submit, Surface, Target, mailbox::State as MailboxState,
    };

    let (temp, host, _repo, worktree) = fixture();
    install_execution_registry(&host, &temp.path().join("model.sqlite3"));
    let id = Uuid::new_v4();
    let candidate = create(&host, id, &worktree);
    let (author, mut actor) = install_feedback_author(&host, &candidate);
    let registry = agent_execution::registry(&host).unwrap();
    let channel = ChannelId::new();
    {
        let mut registry = registry.lock().unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: candidate.project.clone(),
                name: "Candidate fixture".into(),
                kind: ProjectKind::Git,
            })
            .unwrap();
        registry
            .apply(&ModelEdit::CreateChannel {
                id: channel,
                repository: candidate.project.clone(),
                title: candidate.title.clone(),
                title_source: ChannelTitleSource::Manual,
                checkout: None,
            })
            .unwrap();
    }
    let new_session = FeedbackDestination::NewSession {
        provider: Some(Provider::Claude),
        account: None,
    };
    let feedback = Feedback::Comment("Please preserve ordering.".into());
    let begin = |destination| {
        let handle = host.services().candidates().unwrap();
        let feedback_id = Uuid::new_v4();
        handle
            .store()
            .begin_feedback(
                id,
                feedback_id,
                EventKind::Feedback {
                    id: feedback_id,
                    feedback: feedback.clone(),
                    destination,
                    delivery: FeedbackDelivery::Pending,
                },
            )
            .unwrap();
        feedback_id
    };
    let posted = begin(FeedbackDestination::Author);
    let message = MessageId::from_uuid(posted);
    let interrupted = begin(FeedbackDestination::Author);
    let conflicting = begin(FeedbackDestination::Author);
    let started = begin(new_session.clone());
    let unstarted = begin(new_session);

    let text = feedback_text(&candidate, &feedback).unwrap();
    agent_execution::candidates::deliver_author(&host, &author, posted, text.clone()).unwrap();
    agent_execution::candidates::deliver_author(
        &host,
        &author,
        conflicting,
        "An unrelated message using that ID".into(),
    )
    .unwrap();
    let accepted = registry
        .lock()
        .unwrap()
        .submit_agent(
            &Origin::User,
            &Submit {
                name: None,
                destination: Destination::New(Spec {
                    provider: Provider::Claude,
                    account: None,
                    target: Target {
                        repository: candidate.project.clone(),
                        directory: candidate.worktree.clone(),
                        placement: Some(Placement::Channel(channel)),
                    },
                    surface: Surface::Chat,
                    model: None,
                    permission_mode: None,
                    reasoning_effort: None,
                }),
                prompt: text,
                idempotency_key: format!("cagents-candidate-feedback:{id}:{started}"),
            },
            agent_execution::now(),
        )
        .unwrap();

    // The candidate can be renamed after the workspace side accepts the
    // feedback, but before the candidate side settles it.
    show(
        &host,
        Request::Update {
            id,
            title: Some("Updated candidate".into()),
            description: None,
        },
    );
    host.services().set_candidates(Some(
        Handle::at(&temp.path().join("candidates.sqlite3")).unwrap(),
    ));
    repair_pending_feedback(&host);
    let repaired = timeline(&host, id, None, 50);
    let deliveries: HashMap<_, _> = repaired
        .events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Feedback { id, delivery, .. } => Some((*id, delivery)),
            _ => None,
        })
        .collect();
    assert_eq!(
        deliveries[&posted],
        &FeedbackDelivery::AuthorMailbox {
            message,
            state: Some(MailboxState::Pending),
        }
    );
    assert_eq!(
        deliveries[&started],
        &FeedbackDelivery::Started {
            agent: accepted.agent.id,
            session: None,
        }
    );
    for missing in [interrupted, unstarted] {
        assert!(matches!(deliveries[&missing], FeedbackDelivery::Failed(_)));
    }
    assert_eq!(
        deliveries[&conflicting],
        &FeedbackDelivery::Failed("This feedback ID already belongs to another message".into()),
    );
    assert_eq!(
        repaired
            .events
            .iter()
            .filter(|event| matches!(event.kind, EventKind::SessionLinked { .. }))
            .count(),
        1
    );
    assert_eq!(
        registry
            .lock()
            .unwrap()
            .latest_agent_run(accepted.agent.id)
            .unwrap()
            .id,
        accepted.run.id
    );
    assert_eq!(actor.prompt_count(), 0);
    repair_pending_feedback(&host);
    assert_eq!(timeline(&host, id, None, 50), repaired);
    actor.close();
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
    let handle = host.services().candidates().unwrap();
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
fn a_feedback_session_can_update_and_promote_only_its_candidate() {
    use crate::{
        agent::Provider,
        agent_execution::{Destination, HostedSession, Placement, Spec, Submit, Surface, Target},
        chat::{self, runtime::Handle as ChatHandle},
        host::chat::Record,
        model::{CardId, CardKind, LaunchRecipe},
        workspace_model::views::{Change, Pane, Scope},
    };

    let (temp, host, _repo, worktree) = fixture();
    host.lock().unwrap().install_model(
        crate::host::model::Registry::at(&temp.path().join("workspace.sqlite3")).unwrap(),
    );
    let (id, other) = (Uuid::new_v4(), Uuid::new_v4());
    let candidate = create(&host, id, &worktree);
    create(&host, other, &worktree);
    let channel = show(&host, Request::EnsureChannel { id }).channel.unwrap();
    show(&host, Request::EnsureChannel { id: other });

    // New-session feedback binds a managed session before any window adopts
    // its pane. Use the daemon's acceptance, binding and authority records.
    let session = chat::Session {
        id: TerminalId::new(),
        launch: chat::Launch {
            provider: Provider::Claude,
            recipe: LaunchRecipe {
                program: "claude".into(),
                arguments: vec![],
                working_directory: worktree,
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: None,
            draft_model: None,
        },
        proof: Some(host.lock().unwrap().proof().clone()),
        terminal: None,
        native_continuity: Default::default(),
        owned_codex_listener: None,
    };
    let request = Submit {
        name: None,
        destination: Destination::New(Spec {
            provider: Provider::Claude,
            account: None,
            target: Target {
                repository: candidate.project.clone(),
                directory: candidate.worktree.clone(),
                placement: Some(Placement::Channel(channel)),
            },
            surface: Surface::Chat,
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        }),
        prompt: "Revise this candidate".into(),
        idempotency_key: "candidate-feedback-fixture".into(),
    };
    let hosted = HostedSession::Chat(session.clone());
    let authority = {
        let registry = agent_execution::registry(&host).unwrap();
        let mut registry = registry.lock().unwrap();
        let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        registry
            .bind_agent(accepted.agent.id, None, hosted.clone())
            .unwrap();
        registry.register_agent_authority(&hosted).unwrap()
    };
    host.lock().unwrap().chats.insert(session.id, {
        let __exec_instance = Uuid::new_v4();
        let __session = session.clone();
        let __handle = ChatHandle::fixture_waiting_remote();
        let __stream = crate::host::chat::presentation::ChatStream::shared(
            __handle.clone(),
            __exec_instance,
            &__session,
            Default::default(),
            Default::default(),
        );
        Record {
            console_recipe: None,
            paired_terminal: None,
            source_process: None,
            completion_observed: false,
            stream: __stream,
        }
    });
    let send_as_agent = |request| {
        client::process_request(
            &host,
            AGENT,
            ClientRequest::Candidates {
                authority: authority.clone(),
                request,
            },
        )
    };
    let update = |id| Request::Update {
        id,
        title: Some("Revised candidate".into()),
        description: None,
    };
    let pull_request = "https://example.invalid/project/pull/42";
    let promote = |id| Request::Promote {
        id,
        pull_request: pull_request.into(),
    };

    for request in [update(other), promote(other), Request::Discard { id }] {
        assert!(send_as_agent(request).is_err());
    }
    send_as_agent(update(id)).unwrap();
    assert_eq!(show(&host, Request::Show { id }).title, "Revised candidate");

    // A saved pane takes precedence over the placement of the managed agent.
    // Legacy workspace data can still show the session in a worktree view.
    let strip = Scope::Worktree {
        repository: candidate.project,
        path: candidate.worktree,
    };
    let pane = CardId::new();
    let registry = agent_execution::registry(&host).unwrap();
    registry
        .lock()
        .unwrap()
        .apply(&ModelEdit::SeedView {
            scope: strip.clone(),
            panes: vec![Pane {
                id: pane,
                title: "Review session".into(),
                user_title: None,
                agent_title: None,
                pending_terminal_start: false,
                width_fraction: 1.0,
                scope: None,
                kind: CardKind::Chat(session),
            }],
            closed: vec![],
        })
        .unwrap();
    assert!(send_as_agent(promote(id)).is_err());
    let mut registry = registry.lock().unwrap();
    let expected_revision = registry.view_revision(&strip).unwrap();
    registry
        .apply(&ModelEdit::ChangeView {
            expected_revision,
            scope: strip,
            operation: Uuid::new_v4(),
            change: Change::Transfer {
                id: pane,
                destination: Scope::Channel(channel),
                before: None,
            },
        })
        .unwrap();
    drop(registry);

    send_as_agent(promote(id)).unwrap();
    assert_eq!(
        show(&host, Request::Show { id }).state,
        State::Promoted {
            pull_request: pull_request.into(),
        }
    );
    assert_eq!(show(&host, Request::Show { id: other }).state, State::Open);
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
    let handle = host.services().candidates().unwrap();
    let gate = client::control_gate(&host);
    let running = gate.shared();
    assert!(gate.exit_exclusive(true).is_none());

    std::thread::scope(|scope| {
        let (send, receipt) = std::sync::mpsc::sync_channel(1);
        let host = &host;
        scope.spawn(move || {
            let user = Authority::default();
            let seen = ItemRequest::Seen {
                item: board_item(),
                head: None,
                at_unix_ms: None,
            };
            send.send([
                handle
                    .process(host, user.clone(), Request::Discard { id })
                    .map(drop),
                handle.process_items(host, user, seen).map(drop),
            ])
            .unwrap();
        });
        let refused = receipt.recv_timeout(std::time::Duration::from_secs(2));
        drop(running);
        drop(gate.exit_exclusive(false));
        for refused in refused.expect("the candidate writer stalled behind daemon exit") {
            assert_eq!(
                refused.unwrap_err(),
                ProtocolError::daemon_shutdown_committed()
            );
        }
    });
}

/// A shell the daemon hosts, and the authority processes in it have.
pub(super) fn hosted_shell(
    host: &SharedHost,
    directory: &Path,
    registry: &Path,
) -> (TerminalId, Authority) {
    install_execution_registry(host, registry);
    let id = TerminalId::new();
    let shell = crate::model::LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: vec![],
        working_directory: directory.to_owned(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let session = crate::model::TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id,
        launch: shell.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: crate::model::TerminalContinuity::RelaunchAvailable {
            recipe: shell,
            last_exit: None,
        },
    };
    client::process_request(
        host,
        USER,
        ClientRequest::Spawn {
            session,
            options: crate::terminal_ipc::TerminalSpawnOptions::default(),
        },
    )
    .unwrap();
    let authority = agent_execution::registry(host)
        .unwrap()
        .lock()
        .unwrap()
        .retained_agent_authority(id)
        .unwrap();
    (id, authority)
}

pub(super) fn close_shell(host: &SharedHost, terminal_id: TerminalId) {
    let _ = client::process_request(host, USER, ClientRequest::ShutdownTerminal { terminal_id });
}

#[test]
fn person_shell_acts_as_user_for_candidate_writes() {
    let (temp, host, _repo, worktree) = fixture();
    let (shell_id, authority) = hosted_shell(&host, &worktree, &temp.path().join("model.sqlite3"));

    let mut as_agent = authority.clone();
    as_agent.presented_by(Arc::new(crate::agent_execution::Presenter {
        terminal: shell_id,
        agents: vec![],
        root_is_agent: false,
        person: false,
    }));
    assert!(matches!(
        actor(&host, &as_agent).unwrap(),
        Actor::Session { session, .. } if session == shell_id
    ));

    let mut mismatched = authority.clone();
    mismatched.presented_by(Arc::new(crate::agent_execution::Presenter {
        terminal: TerminalId::new(),
        agents: vec![],
        root_is_agent: false,
        person: true,
    }));
    assert!(matches!(
        actor(&host, &mismatched).unwrap(),
        Actor::Session { session, .. } if session == shell_id
    ));
    assert!(
        agent_execution::candidates::author(&host, &mismatched)
            .unwrap()
            .is_some()
    );

    let mut as_person = authority;
    as_person.presented_by(Arc::new(crate::agent_execution::Presenter {
        terminal: shell_id,
        agents: vec![],
        root_is_agent: false,
        person: true,
    }));
    assert!(matches!(actor(&host, &as_person).unwrap(), Actor::User));
    assert!(
        agent_execution::candidates::author(&host, &as_person)
            .unwrap()
            .is_none(),
        "a person's own shell must not stamp agent author metadata"
    );

    close_shell(&host, shell_id);
}

#[test]
fn candidates_changed_pushes_on_store_mutations_and_refresh_observations_not_noops() {
    use crate::control::ControlClient;
    use std::{os::unix::net::UnixStream, thread};

    let (_temp, host, _repo, worktree) = fixture();
    let handle = host.services().candidates().unwrap();
    handle.0.refresh.lock().unwrap().next = Some(Instant::now() + Duration::from_secs(60));

    let (stream, peer) = UnixStream::pair().unwrap();
    let mut reader = stream.try_clone().unwrap();
    let daemon_host = Arc::clone(&host);
    let daemon = thread::spawn(move || client::serve_fixture_user(peer, 11, daemon_host));
    let mut watcher = ControlClient::from_stream(stream).unwrap();
    watcher
        .watch_notifications(crate::notifications::Presence {
            window: "candidates-push-test".into(),
            ..Default::default()
        })
        .unwrap();

    let expect_push = |reader: &mut UnixStream| {
        reader
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let update: crate::terminal_ipc::ServerEnvelope =
            crate::terminal_ipc::read_frame(reader).unwrap().unwrap();
        assert_eq!(update.request_id, None);
        assert_eq!(update.message, ServerMessage::CandidatesChanged);
    };
    let expect_silent = |reader: &mut UnixStream| {
        reader
            .set_read_timeout(Some(Duration::from_millis(120)))
            .unwrap();
        let error = crate::terminal_ipc::read_frame::<crate::terminal_ipc::ServerEnvelope>(reader)
            .unwrap_err();
        assert!(
            matches!(
                error,
                crate::terminal_ipc::FrameError::Io(ref io)
                    if matches!(
                        io.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    )
            ),
            "expected no CandidatesChanged push, got {error:?}"
        );
    };

    // 1. Store creation pushes CandidatesChanged.
    let id = Uuid::new_v4();
    let candidate = create(&host, id, &worktree);
    assert_eq!(candidate.id, id);
    expect_push(&mut reader);

    // 2. Read-only Show and idempotent repeat Create push nothing.
    send(&host, Request::Show { id });
    expect_silent(&mut reader);
    let _ = create(&host, id, &worktree);
    expect_silent(&mut reader);

    // 3. Comment pushes CandidatesChanged.
    send(
        &host,
        Request::Comment {
            id,
            text: "Looks ready".into(),
        },
    );
    expect_push(&mut reader);

    // 4. MarkViewed pushes once; repeating the same through_ms is a no-op.
    let viewed_request = Request::MarkViewed {
        id,
        through_ms: u64::MAX,
    };
    send(&host, viewed_request.clone());
    expect_push(&mut reader);
    send(&host, viewed_request);
    expect_silent(&mut reader);

    // 5. Background refresh discovering a new Git commit pushes immediately;
    // a second refresh with no new changes pushes nothing.
    git(&worktree, &["commit", "--allow-empty", "-m", "Push check"]);
    handle.refresh_observations(&host);
    expect_push(&mut reader);
    handle.refresh_observations(&host);
    expect_silent(&mut reader);

    // 6. Closing a candidate (Discard) pushes CandidatesChanged.
    send(&host, Request::Discard { id });
    expect_push(&mut reader);

    // 7. So does a comment kept on a board item, once.
    let comment = ItemRequest::Comment {
        item: board_item(),
        id: Uuid::new_v4(),
        text: "Why?".into(),
        place: None,
    };
    let keep = || handle.process_items(&host, Authority::default(), comment.clone());
    let kept = keep().unwrap();
    expect_push(&mut reader);
    assert_eq!(keep().unwrap(), kept);
    expect_silent(&mut reader);

    drop(reader);
    drop(watcher);
    daemon.join().unwrap();
}

#[test]
fn steward_queue_orders_by_event_sequence_enforces_user_authority_and_handles_backlog_cancel_retry()
{
    use crate::automations::{DirectoryIdentity, PromptScope, SessionMode, When, builtin};
    use crate::candidates::{
        StewardMode, StewardRequest, StewardResponse, StewardStatus, StewardWaitReason,
    };

    let (temp, host, repo, worktree) = fixture();
    install_execution_registry(&host, &temp.path().join("model.sqlite3"));

    // Create a second worktree in the same repo so we can test FIFO ordering
    // across multiple candidates.
    let worktree2 = temp.path().join("wt2");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "candidate-two",
            worktree2.to_str().unwrap(),
        ],
    );
    git(
        &worktree2,
        &["commit", "--allow-empty", "-m", "Second candidate"],
    );

    let c1 = Uuid::new_v4();
    let c2 = Uuid::new_v4();
    create(&host, c1, &worktree);
    create(&host, c2, &worktree2);

    // Create and enable a project-scoped CandidateSteward automation.
    let auto_id = {
        let registry = agent_execution::registry(&host).unwrap();
        let mut guard = registry.lock().unwrap();
        guard
            .apply(&ModelEdit::OpenProject {
                repository: repo.clone(),
                name: "Steward repo".into(),
                kind: ProjectKind::Git,
            })
            .unwrap();
        let target = crate::agent_execution::Target {
            repository: repo.clone(),
            directory: repo.clone(),
            placement: None,
        };
        let mut def = builtin::default(builtin::CANDIDATE_STEWARD, target).unwrap();
        // Validation rejects non-Fresh session mode and prechecks.
        let mut bad_reuse = def.clone();
        bad_reuse.session_mode = SessionMode::Reuse;
        assert!(bad_reuse.validate().is_err());
        def.when = When::CandidateSteward {
            scope: PromptScope::Project,
        };
        assert!(def.validate().is_ok());
        let created = guard
            .create_automation(
                def,
                100,
                DirectoryIdentity {
                    device: 1,
                    inode: 1,
                },
            )
            .unwrap();
        guard
            .set_event_automation_enabled(created.id, created.revision, true, true, 101)
            .unwrap()
            .id
    };

    let handle = host.services().candidates().unwrap();

    // 1. Non-user (agent session) authority is refused for steward mutations.
    let agent_auth = Authority::session("agent-session-token".into());
    let refused = handle.process_steward(
        &host,
        agent_auth,
        StewardRequest::Queue {
            candidate: c1,
            mode: StewardMode::Soft,
            attempt: Uuid::new_v4(),
            automation: auto_id,
        },
    );
    assert!(
        refused.is_err(),
        "agent session must not queue steward work"
    );

    // 2. Legacy Request::Queue creates a PendingBacklog row needing explicit consent.
    let backlog_attempt = Uuid::new_v4();
    show(
        &host,
        Request::Queue {
            id: c1,
            mode: StewardMode::Soft,
            attempt: backlog_attempt,
        },
    );
    let StewardResponse::Status(status) = handle
        .process_steward(
            &host,
            Authority::default(),
            StewardRequest::Status {
                project: Some(repo.clone()),
            },
        )
        .unwrap()
    else {
        panic!("expected Status");
    };
    assert_eq!(status.len(), 1);
    assert_eq!(status[0].attempt.attempt, backlog_attempt);
    assert_eq!(status[0].attempt.status, StewardStatus::PendingBacklog);
    assert_eq!(
        status[0].wait_reason,
        Some(StewardWaitReason::NeedsBacklogConsent)
    );
    let backlog_order = status[0].attempt.queue_order;

    // 3. Queue c2 directly bound to the steward automation.
    let a2 = Uuid::new_v4();
    let StewardResponse::Attempt(queued2) = handle
        .process_steward(
            &host,
            Authority::default(),
            StewardRequest::Queue {
                candidate: c2,
                mode: StewardMode::Merge,
                attempt: a2,
                automation: auto_id,
            },
        )
        .unwrap()
    else {
        panic!("expected Attempt");
    };
    assert_eq!(queued2.status, StewardStatus::Queued);
    assert_eq!(queued2.automation, Some(auto_id));
    assert!(queued2.checkout_identity.is_some());
    assert!(!queued2.reviewed_commit.is_empty());
    assert!(queued2.queue_order > backlog_order);
    // queue_order matches the StewardingQueued event's sequence exactly.
    let c2_timeline = timeline(&host, c2, None, 50);
    let queued_seq = c2_timeline
        .events
        .iter()
        .find(|ev| {
            matches!(
                ev.kind,
                EventKind::StewardingQueued { attempt, .. } if attempt == a2
            )
        })
        .map(|ev| ev.sequence)
        .expect("StewardingQueued event recorded");
    assert_eq!(queued2.queue_order, queued_seq);

    // Idempotent retry returns the same attempt; conflicting attempt ID fails.
    let StewardResponse::Attempt(idem) = handle
        .process_steward(
            &host,
            Authority::default(),
            StewardRequest::Queue {
                candidate: c2,
                mode: StewardMode::Merge,
                attempt: a2,
                automation: auto_id,
            },
        )
        .unwrap()
    else {
        panic!("expected Attempt");
    };
    assert_eq!(idem.queue_order, queued2.queue_order);
    assert!(
        handle
            .process_steward(
                &host,
                Authority::default(),
                StewardRequest::Queue {
                    candidate: c2,
                    mode: StewardMode::Soft,
                    attempt: a2,
                    automation: auto_id,
                },
            )
            .is_err()
    );

    // 4. Explicitly ApplyToBacklog binds c1 while preserving its earlier queue_order,
    // so c1 runs ahead of c2 and c2 reports AheadInQueue { position: 1 }.
    let StewardResponse::Applied(applied) = handle
        .process_steward(
            &host,
            Authority::default(),
            StewardRequest::ApplyToBacklog {
                automation: auto_id,
                candidates: vec![c1],
            },
        )
        .unwrap()
    else {
        panic!("expected Applied");
    };
    assert_eq!(applied.len(), 1);
    assert_eq!(applied[0].queue_order, backlog_order);
    assert_eq!(applied[0].status, StewardStatus::Queued);
    assert_eq!(applied[0].automation, Some(auto_id));

    let StewardResponse::Status(status) = handle
        .process_steward(
            &host,
            Authority::default(),
            StewardRequest::Status {
                project: Some(repo.clone()),
            },
        )
        .unwrap()
    else {
        panic!("expected Status");
    };
    assert_eq!(status.len(), 2);
    assert_eq!(status[0].attempt.candidate, c1);
    assert_eq!(status[0].wait_reason, None);
    assert_eq!(status[1].attempt.candidate, c2);
    assert_eq!(
        status[1].wait_reason,
        Some(StewardWaitReason::AheadInQueue { position: 1 })
    );

    // 5. Cancel c1 returns it to Open, fences late FinishStewarding, and Retry
    // creates a new attempt with a later queue_order while History retains both.
    let StewardResponse::Attempt(cancelled) = handle
        .process_steward(
            &host,
            Authority::default(),
            StewardRequest::Cancel {
                candidate: c1,
                attempt: backlog_attempt,
            },
        )
        .unwrap()
    else {
        panic!("expected Attempt");
    };
    assert_eq!(cancelled.status, StewardStatus::Cancelled);
    assert_eq!(show(&host, Request::Show { id: c1 }).state, State::Open);

    let retry_attempt = Uuid::new_v4();
    let StewardResponse::Attempt(retried) = handle
        .process_steward(
            &host,
            Authority::default(),
            StewardRequest::Retry {
                candidate: c1,
                previous_attempt: backlog_attempt,
                new_attempt: retry_attempt,
                automation: None,
            },
        )
        .unwrap()
    else {
        panic!("expected Attempt");
    };
    assert_eq!(retried.status, StewardStatus::Queued);
    assert_eq!(retried.automation, Some(auto_id));
    assert!(retried.queue_order > queued2.queue_order);

    // Late FinishStewarding for the cancelled attempt cannot touch the successor.
    assert!(
        client::process_request(
            &host,
            USER,
            ClientRequest::Candidates {
                authority: Authority::default(),
                request: Request::FinishStewarding {
                    id: c1,
                    attempt: backlog_attempt,
                    detail: Some("late result".into()),
                    pull_request: None,
                },
            },
        )
        .is_err()
    );
    assert_eq!(
        show(&host, Request::Show { id: c1 }).state,
        State::Queued {
            mode: StewardMode::Soft,
            attempt: retry_attempt,
        }
    );

    let StewardResponse::History(history) = handle
        .process_steward(
            &host,
            Authority::default(),
            StewardRequest::History { candidate: c1 },
        )
        .unwrap()
    else {
        panic!("expected History");
    };
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].attempt, retry_attempt);
    assert_eq!(history[1].attempt, backlog_attempt);

    // 6. Discarding a queued candidate atomically cancels its steward attempt
    // so it disappears from Status.
    show(&host, Request::Discard { id: c2 });
    let StewardResponse::Status(after_discard) = handle
        .process_steward(
            &host,
            Authority::default(),
            StewardRequest::Status {
                project: Some(repo.clone()),
            },
        )
        .unwrap()
    else {
        panic!("expected Status");
    };
    assert_eq!(after_discard.len(), 1);
    assert_eq!(after_discard[0].attempt.candidate, c1);
    assert_eq!(after_discard[0].attempt.attempt, retry_attempt);
    assert_eq!(after_discard[0].wait_reason, None);

    // 7. Legacy Soft FinishStewarding records Succeeded (not Failed) and
    // clears Status atomically.
    show(
        &host,
        Request::FinishStewarding {
            id: c1,
            attempt: retry_attempt,
            detail: Some("Soft checks passed".into()),
            pull_request: None,
        },
    );
    let StewardResponse::History(after_soft) = handle
        .process_steward(
            &host,
            Authority::default(),
            StewardRequest::History { candidate: c1 },
        )
        .unwrap()
    else {
        panic!("expected History");
    };
    assert_eq!(after_soft[0].attempt, retry_attempt);
    assert_eq!(after_soft[0].status, StewardStatus::Succeeded);
}

#[test]
fn steward_backfill_needs_decision_retry_and_per_automation_queue_isolation() {
    use crate::automations::{DirectoryIdentity, PromptScope, When, builtin};
    use crate::candidates::{
        StewardMode, StewardRequest, StewardResponse, StewardStatus, StewardWaitReason,
    };

    let (temp, host, repo, worktree) = fixture();
    install_execution_registry(&host, &temp.path().join("model.sqlite3"));

    // Create a second independent git repo + worktree so we can verify
    // cross-project ordering on an Everywhere steward automation and isolation
    // from a disabled automation.
    let repo2 = temp.path().join("repo2");
    std::fs::create_dir_all(&repo2).unwrap();
    git(&repo2, &["init", "-b", "main"]);
    git(&repo2, &["config", "user.email", "test@example.invalid"]);
    git(&repo2, &["config", "user.name", "Test"]);
    git(&repo2, &["commit", "--allow-empty", "-m", "Init repo2"]);
    let wt2 = temp.path().join("repo2-wt");
    git(
        &repo2,
        &["worktree", "add", "-b", "feat-two", wt2.to_str().unwrap()],
    );
    git(&wt2, &["commit", "--allow-empty", "-m", "Repo2 change"]);

    let wt1b = temp.path().join("repo1-wtb");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "feat-one-b",
            wt1b.to_str().unwrap(),
        ],
    );
    git(&wt1b, &["commit", "--allow-empty", "-m", "Repo1 B change"]);

    let c1 = Uuid::new_v4();
    let c2 = Uuid::new_v4();
    let c3 = Uuid::new_v4();
    create(&host, c1, &worktree);
    create(&host, c2, &wt2);
    create(&host, c3, &wt1b);

    let (everywhere_auto, disabled_auto) = {
        let registry = agent_execution::registry(&host).unwrap();
        let mut guard = registry.lock().unwrap();
        guard
            .apply(&ModelEdit::OpenProject {
                repository: repo.clone(),
                name: "Repo 1".into(),
                kind: ProjectKind::Git,
            })
            .unwrap();
        let target = crate::agent_execution::Target {
            repository: repo.clone(),
            directory: repo.clone(),
            placement: None,
        };
        let mut def_all = builtin::default(builtin::CANDIDATE_STEWARD, target.clone()).unwrap();
        def_all.when = When::CandidateSteward {
            scope: PromptScope::Everywhere,
        };
        let a_all = guard
            .create_automation(
                def_all,
                100,
                DirectoryIdentity {
                    device: 1,
                    inode: 1,
                },
            )
            .unwrap();
        let a_all = guard
            .set_event_automation_enabled(a_all.id, a_all.revision, true, true, 101)
            .unwrap();

        let mut def_proj = builtin::default(builtin::CANDIDATE_STEWARD, target).unwrap();
        def_proj.name = "Project-only steward".into();
        def_proj.builtin = None;
        def_proj.when = When::CandidateSteward {
            scope: PromptScope::Project,
        };
        let a_proj = guard
            .create_automation(
                def_proj,
                102,
                DirectoryIdentity {
                    device: 1,
                    inode: 1,
                },
            )
            .unwrap();
        let a_proj = guard
            .set_event_automation_enabled(a_proj.id, a_proj.revision, true, true, 103)
            .unwrap();
        (a_all, a_proj)
    };

    let handle = host.services().candidates().unwrap();

    // Queue c3 on project-only automation, then disable that automation.
    let a3 = Uuid::new_v4();
    handle
        .process_steward(
            &host,
            Authority::default(),
            StewardRequest::Queue {
                candidate: c3,
                mode: StewardMode::Soft,
                attempt: a3,
                automation: disabled_auto.id,
            },
        )
        .unwrap();
    {
        let registry = agent_execution::registry(&host).unwrap();
        let mut guard = registry.lock().unwrap();
        guard
            .set_event_automation_enabled(
                disabled_auto.id,
                disabled_auto.revision,
                false,
                true,
                105,
            )
            .unwrap();
    }

    // Queue c1 (repo 1) and c2 (repo 2) on the Everywhere automation.
    let a1 = Uuid::new_v4();
    let a2 = Uuid::new_v4();
    handle
        .process_steward(
            &host,
            Authority::default(),
            StewardRequest::Queue {
                candidate: c1,
                mode: StewardMode::Merge,
                attempt: a1,
                automation: everywhere_auto.id,
            },
        )
        .unwrap();
    handle
        .process_steward(
            &host,
            Authority::default(),
            StewardRequest::Queue {
                candidate: c2,
                mode: StewardMode::Merge,
                attempt: a2,
                automation: everywhere_auto.id,
            },
        )
        .unwrap();

    // Transport retry of a1 still succeeds even after the automation is paused.
    {
        let registry = agent_execution::registry(&host).unwrap();
        let mut guard = registry.lock().unwrap();
        let cur = guard.automation(everywhere_auto.id).unwrap();
        guard
            .set_event_automation_enabled(cur.id, cur.revision, false, true, 110)
            .unwrap();
    }
    let StewardResponse::Attempt(idem) = handle
        .process_steward(
            &host,
            Authority::default(),
            StewardRequest::Queue {
                candidate: c1,
                mode: StewardMode::Merge,
                attempt: a1,
                automation: everywhere_auto.id,
            },
        )
        .unwrap()
    else {
        panic!("expected Attempt");
    };
    assert_eq!(idem.attempt, a1);
    {
        let registry = agent_execution::registry(&host).unwrap();
        let mut guard = registry.lock().unwrap();
        let cur = guard.automation(everywhere_auto.id).unwrap();
        guard
            .set_event_automation_enabled(cur.id, cur.revision, true, true, 111)
            .unwrap();
    }

    // Disabled c3 (even with an earlier queue_order) must NOT mark c1 as AheadInQueue.
    // Filtering Status by repo2 must STILL report c2 as AheadInQueue { position: 1 }
    // because c1 (repo1) is ahead on the same Everywhere automation.
    let StewardResponse::Status(all_status) = handle
        .process_steward(
            &host,
            Authority::default(),
            StewardRequest::Status { project: None },
        )
        .unwrap()
    else {
        panic!("expected Status");
    };
    assert_eq!(all_status.len(), 3);
    assert_eq!(all_status[0].attempt.candidate, c3);
    assert_eq!(
        all_status[0].wait_reason,
        Some(StewardWaitReason::AutomationDisabled)
    );
    assert_eq!(all_status[1].attempt.candidate, c1);
    assert_eq!(all_status[1].wait_reason, None);
    assert_eq!(all_status[2].attempt.candidate, c2);
    assert_eq!(
        all_status[2].wait_reason,
        Some(StewardWaitReason::AheadInQueue { position: 1 })
    );

    let StewardResponse::Status(repo2_status) = handle
        .process_steward(
            &host,
            Authority::default(),
            StewardRequest::Status {
                project: Some(repo2.clone()),
            },
        )
        .unwrap()
    else {
        panic!("expected Status");
    };
    assert_eq!(repo2_status.len(), 1);
    assert_eq!(repo2_status[0].attempt.candidate, c2);
    assert_eq!(
        repo2_status[0].wait_reason,
        Some(StewardWaitReason::AheadInQueue { position: 1 })
    );

    // Retrying a NeedsDecision attempt supersedes it out of Status.
    {
        let store = handle.store();
        store
            .connection()
            .execute(
                "UPDATE candidate_steward_attempts SET status='needs_decision' WHERE attempt=?1",
                [a1.to_string()],
            )
            .unwrap();
    }
    assert!(
        handle
            .process_steward(
                &host,
                Authority::default(),
                StewardRequest::Retry {
                    candidate: c1,
                    previous_attempt: a1,
                    new_attempt: a1,
                    automation: None,
                },
            )
            .is_err(),
        "retry with previous_attempt == new_attempt must be rejected"
    );
    let a1_retry = Uuid::new_v4();
    let StewardResponse::Attempt(retried) = handle
        .process_steward(
            &host,
            Authority::default(),
            StewardRequest::Retry {
                candidate: c1,
                previous_attempt: a1,
                new_attempt: a1_retry,
                automation: None,
            },
        )
        .unwrap()
    else {
        panic!("expected Attempt");
    };
    assert_eq!(retried.attempt, a1_retry);
    let StewardResponse::Status(after_retry) = handle
        .process_steward(
            &host,
            Authority::default(),
            StewardRequest::Status {
                project: Some(repo.clone()),
            },
        )
        .unwrap()
    else {
        panic!("expected Status");
    };
    assert!(
        after_retry.iter().all(|item| item.attempt.attempt != a1),
        "superseded NeedsDecision attempt must not remain in Status"
    );
    assert!(after_retry.iter().any(
        |item| item.attempt.attempt == a1_retry && item.attempt.status == StewardStatus::Queued
    ));

    // Pre-existing State::Queued rows without a candidate_steward_attempts row
    // are backfilled as PendingBacklog on reopen.
    let legacy_path = temp.path().join("legacy-candidates.sqlite3");
    let legacy_attempt = Uuid::new_v4();
    let legacy_id = Uuid::new_v4();
    {
        let db = rusqlite::Connection::open(&legacy_path).unwrap();
        db.execute_batch(
            "CREATE TABLE candidates (
                 sequence INTEGER PRIMARY KEY,
                 id TEXT NOT NULL UNIQUE,
                 project TEXT NOT NULL,
                 record TEXT NOT NULL,
                 create_key TEXT NOT NULL,
                 channel TEXT UNIQUE,
                 head TEXT,
                 base TEXT
             );
             CREATE INDEX candidates_project ON candidates(project, sequence);
             CREATE TABLE events (
                 sequence INTEGER PRIMARY KEY,
                 candidate TEXT NOT NULL REFERENCES candidates(id),
                 at_ms INTEGER NOT NULL,
                 kind TEXT NOT NULL,
                 commit_oid TEXT,
                 feedback_id TEXT UNIQUE,
                 UNIQUE(candidate, commit_oid)
             );
             CREATE INDEX events_candidate ON events(candidate, sequence);
             PRAGMA user_version = 1;",
        )
        .unwrap();
        let candidate = Candidate {
            id: legacy_id,
            title: "Legacy queued".into(),
            description: String::new(),
            project: repo.join(".git"),
            worktree: worktree.clone(),
            branch: "candidate-branch".into(),
            base_branch: "main".into(),
            author: None,
            created_ms: 100,
            updated_ms: 105,
            state: State::Queued {
                mode: StewardMode::Soft,
                attempt: legacy_attempt,
            },
            channel: None,
            last_viewed_ms: None,
            worktree_gone: false,
            session_ended: false,
        };
        let record = serde_json::to_string(&candidate).unwrap();
        db.execute(
            "INSERT INTO candidates(id, project, record, create_key, channel, head, base)
             VALUES (?1, ?2, ?3, ?4, NULL, NULL, NULL)",
            rusqlite::params![
                legacy_id.to_string(),
                candidate.project.to_str().unwrap(),
                record,
                format!("legacy:{legacy_id}"),
            ],
        )
        .unwrap();
        let ev_kind = serde_json::to_string(&EventKind::StewardingQueued {
            mode: StewardMode::Soft,
            attempt: legacy_attempt,
        })
        .unwrap();
        db.execute(
            "INSERT INTO events(candidate, at_ms, kind) VALUES (?1, 105, ?2)",
            rusqlite::params![legacy_id.to_string(), ev_kind],
        )
        .unwrap();
    }
    let reopened = Handle::at(&legacy_path).unwrap();
    let rows = reopened.store().steward_status_rows(None).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].attempt.candidate, legacy_id);
    assert_eq!(rows[0].attempt.attempt, legacy_attempt);
    assert_eq!(rows[0].attempt.status, StewardStatus::PendingBacklog);
    assert_eq!(rows[0].attempt.queue_order, 1);
}
