use super::*;
use cagents::{
    agent_execution::{HostedSession, Saved, Submitted, Surface, resume::Resumed},
    conversation_search::{Found, Hit, Search, Unsearched},
    model::{CardId, CardKind, LaunchRecipe, TerminalContinuity, TerminalSession},
    workspace_model::views::{Pane, View},
};

const CONVERSATION: &str = "f0e49307-af96-4edd-b23f-60b185fe4fea";
const LISTED: &str = "claude/system:f0e49307-af96-4edd-b23f-60b185fe4fea";
const KEY: &str = "5b8f2f0e-0c4b-4c12-9b5c-5a5c7b0c7f11";

pub(super) fn resume_params() -> serde_json::Value {
    json!({"conversation": LISTED, "prompt": "Now round the totals", "idempotency_key": KEY})
}

pub(super) fn resumed(session: &str) -> Resumed {
    Resumed {
        stopped: session.parse().unwrap(),
        session: TerminalId::new(),
        provider: Provider::Claude,
        title: None,
        agent: None,
        already_running: false,
        starting: true,
        note: None,
    }
}

fn hit(directory: &Path, place: usize) -> Hit {
    Hit {
        provider: Provider::Claude,
        account: Account::system(Provider::Claude).id(),
        conversation: CONVERSATION.into(),
        transcript: "/home/person/.claude/projects/shop/conversation.jsonl".into(),
        directory: directory.into(),
        directory_gone: false,
        place: Some(place),
        title: "Fix invoice rounding".into(),
        branch: Some("fix/rounding".into()),
        model: Some("claude-opus-5-6".into()),
        updated_at_unix_ms: 1_700_000_000_000,
        messages: 12,
        last_prompt: Some("Does it round half up?".into()),
        last_reply: Some("It does now.".into()),
        passage: None,
    }
}

fn found(hits: Vec<Hit>) -> Found {
    Found {
        matched: hits.len(),
        hits,
        reading: false,
        unsearched: None,
    }
}

/// The searches the daemon was asked for.
fn searches(asked: &[ClientRequest]) -> Vec<Search> {
    asked
        .iter()
        .filter_map(|request| match request {
            ClientRequest::DeviceOperation {
                operation: device_service::Operation::ConversationHistory(text),
            } => {
                let mut asked: serde_json::Value = serde_json::from_str(text).unwrap();
                Some(serde_json::from_value(asked["Search"].take()).unwrap())
            }
            _ => None,
        })
        .collect()
}

fn submitted(asked: &[ClientRequest]) -> Option<&Submit> {
    asked.iter().find_map(|request| match request {
        ClientRequest::Agent {
            operation: Operation::Submit(submit),
            ..
        } => Some(submit),
        _ => None,
    })
}

/// What the phone's request has the daemon start for the conversation titled
/// `title`.
fn start_of(computer: &Computer, title: &str) -> Submit {
    Submit {
        name: None,
        destination: Destination::Saved(
            Spec {
                provider: Provider::Claude,
                account: Some(Account::system(Provider::Claude).id()),
                target: Target {
                    repository: computer.checkout.repository.clone(),
                    directory: computer.checkout.main.clone(),
                    placement: None,
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            },
            Saved {
                conversation: CONVERSATION.into(),
                transcript: "/home/person/.claude/projects/shop/conversation.jsonl".into(),
                title: Some(title.into()),
            },
        ),
        prompt: "Now round the totals".into(),
        idempotency_key: KEY.into(),
    }
}

/// The agent started for `submit` once the daemon carried it out: with its
/// session, or failed for `reason`.
fn carried_out(submit: Submit, reason: Option<&str>) -> (Agent, Run) {
    let Accepted {
        mut agent, mut run, ..
    } = accepted(submit);
    match reason {
        Some(reason) => {
            run.state = State::Failed;
            run.result.diagnostic = Some(reason.into());
        }
        None => {
            run.state = State::Running;
            agent.session = Some(HostedSession::Chat(
                crate::mobile_bridge::conversation::tests::session(),
            ));
        }
    }
    (agent, run)
}

/// Opens the conversation in a chat pane of a new channel of `repository`.
fn open_pane(computer: &mut Computer, repository: &Path) -> TerminalId {
    let mut session = crate::mobile_bridge::conversation::tests::session();
    let id = session.id;
    session.launch.session_id = Some(CONVERSATION.into());
    show(computer, repository, CardKind::Chat(session));
    id
}

fn show(computer: &mut Computer, repository: &Path, kind: CardKind) {
    let channel = computer.channel(repository, None, false);
    let mut view = View::empty(Placement::Channel(channel));
    view.panes.push(Pane {
        id: CardId::new(),
        title: "Fix invoice rounding".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 1.0,
        kind,
        scope: None,
    });
    computer.model.views.push(view);
}

#[test]
fn a_search_covers_the_open_projects_and_names_where_each_conversation_ran() {
    let mut computer = Computer::new();
    let linked = computer.checkout.linked.clone();
    computer.histories = vec![Found {
        matched: 45,
        reading: true,
        ..found(vec![
            hit(&computer.checkout.main, 0),
            Hit {
                conversation: "gone".into(),
                directory_gone: true,
                ..hit(&linked, 1)
            },
        ])
    }];
    let (done, asked) = computer.ask("history.search", json!({"query": "invoice", "from": 3}));
    let Ok(Done::Saved(saved)) = done else {
        panic!("{done:?}");
    };

    let [search] = searches(&asked).try_into().unwrap();
    assert_eq!((search.query.as_str(), search.from), ("invoice", 3));
    assert!(search.placed_only && search.exact.is_none());
    let roots: Vec<_> = search
        .places
        .iter()
        .map(|place| place.root.as_path())
        .collect();
    assert_eq!(
        roots,
        [
            computer.checkout.main.as_path(),
            linked.as_path(),
            computer.folder.path()
        ]
    );
    assert!(submitted(&asked).is_none());

    assert!(saved.more && saved.reading);
    let [here, gone] = saved.conversations.try_into().unwrap();
    assert_eq!(here.id, LISTED);
    assert_eq!(here.project_id, computer.project_id());
    assert_eq!(here.model.as_deref(), Some("Opus 5.6"));
    assert_eq!(
        (here.worktree, here.session, here.unavailable),
        (None, None, None)
    );
    let worktree = gone.worktree.expect("the linked worktree's name");
    assert_eq!(search.places[1].name, format!("project {worktree}"));
    assert!(gone.unavailable.unwrap().contains("Restore the folder"));
}

#[test]
fn a_search_says_why_what_was_said_was_not_all_looked_through() {
    let mut computer = Computer::new();
    for (why, told) in [
        (None, None),
        (Some(Unsearched::Reading), Some(api::Unsearched::Reading)),
        (Some(Unsearched::Latest), Some(api::Unsearched::Latest)),
        (Some(Unsearched::Partly), Some(api::Unsearched::Partly)),
        (Some(Unsearched::Failed), Some(api::Unsearched::Failed)),
        // One this version doesn't know doesn't fail the search.
        (
            Some(serde_json::from_value(json!("Elsewhere")).unwrap()),
            Some(api::Unsearched::Unknown),
        ),
    ] {
        computer.histories = vec![Found {
            unsearched: why,
            ..found(Vec::new())
        }];
        let (done, _) = computer.ask("history.search", json!({"query": "invoice"}));
        let Ok(Done::Saved(saved)) = done else {
            panic!("{done:?}");
        };
        // An installed phone asks again at once while this is set.
        assert!(!saved.reading);
        assert_eq!(saved.unsearched, told);
    }
}

#[test]
fn a_conversation_from_a_removed_worktree_names_it() {
    let mut computer = Computer::new();
    let (main, linked) = (
        computer.checkout.main.clone(),
        computer.checkout.linked.clone(),
    );
    let gone = |directory: PathBuf, place| Hit {
        directory_gone: true,
        ..hit(&directory, place)
    };
    computer.histories = vec![found(vec![
        gone(main.join(".worktrees/rounding/crates"), 0),
        gone(main.join(".claude/worktrees/totals"), 0),
        gone(linked.join(".worktrees/inner"), 1),
        // A folder deleted from a checkout, and one that is there.
        gone(main.join("docs"), 0),
        hit(&main.join(".worktrees/rounding"), 0),
    ])];
    let (done, _) = computer.ask("history.search", json!({}));
    let Ok(Done::Saved(saved)) = done else {
        panic!("{done:?}");
    };
    let named: Vec<_> = saved
        .conversations
        .iter()
        .map(|conversation| conversation.worktree.as_deref())
        .collect();
    assert_eq!(
        named,
        [Some("rounding"), Some("totals"), Some("inner"), None, None]
    );
}

#[test]
fn a_search_of_one_project_looks_only_there_and_only_while_it_is_open() {
    let mut computer = Computer::new();
    computer.histories = vec![found(Vec::new())];
    let folder = computer.folder.path().to_string_lossy().into_owned();
    let (done, asked) = computer.ask("history.search", json!({ "project": folder }));
    assert_eq!(done, Ok(Done::Saved(api::SavedConversations::default())));
    let [search] = searches(&asked).try_into().unwrap();
    assert_eq!(search.places.len(), 1);
    assert_eq!(search.places[0].root, computer.folder.path());
    // What the other projects hold isn't this one's, wherever they are.
    assert_eq!(
        search.elsewhere,
        [
            Path::new("/closed/project"),
            computer.checkout.main.as_path(),
            computer.checkout.linked.as_path(),
        ]
    );

    let (refused, asked) = code(computer.ask("history.search", json!({ "project": CLOSED })));
    assert_eq!(refused, api::ErrorCode::NotFound);
    assert!(searches(&asked).is_empty());
}

#[test]
fn searching_and_going_on_leave_closed_projects_out_of_the_open_ones_around_them() {
    let mut computer = Computer::new();
    let folder = computer.folder.path().join("notes");
    // The registry forgets a closed project but for its repository.
    computer
        .model
        .projects
        .retain(|project| project.kind == ProjectKind::Folder);
    computer.model.closed_projects = vec![computer.checkout.repository.clone(), folder.clone()];
    let elsewhere = [
        computer.checkout.main.clone(),
        computer.checkout.linked.clone(),
        folder,
    ];
    for (op, params) in [
        ("history.search", json!({})),
        ("history.resume", resume_params()),
    ] {
        computer.histories = vec![found(Vec::new())];
        let (_, asked) = computer.ask(op, params);
        let [search] = searches(&asked).try_into().unwrap();
        assert_eq!(search.places.len(), 1, "{op}");
        assert_eq!(search.elsewhere, elsewhere, "{op}");
        assert!(submitted(&asked).is_none(), "{op}");
    }
}

#[test]
fn a_conversation_goes_on_as_an_agent_where_it_ran_once_the_histories_are_read() {
    let mut computer = Computer::new();
    let linked = computer.checkout.linked.clone();
    let inside = linked.join("crates/billing");
    computer.histories = vec![
        Found {
            reading: true,
            ..found(Vec::new())
        },
        found(vec![hit(&inside, 1)]),
    ];
    // It is accepted before it has a session, which the phone waits for.
    let (agent, run) = carried_out(start_of(&computer, "Fix invoice rounding"), None);
    let session = agent.session.as_ref().unwrap().id().to_string();
    computer.runs = vec![
        (
            Agent {
                session: None,
                ..agent.clone()
            },
            run.clone(),
        ),
        (agent, run),
    ];
    let (done, asked) = computer.ask("history.resume", resume_params());
    let Ok(Done::Started {
        session: started, ..
    }) = done
    else {
        panic!("{done:?}");
    };
    assert_eq!(started, Some(session));
    for search in searches(&asked) {
        assert_eq!(
            search.exact,
            Some((Account::system(Provider::Claude).id(), CONVERSATION.into()))
        );
    }
    assert_eq!(
        submitted(&asked).unwrap(),
        &Submit {
            name: None,
            destination: Destination::Saved(
                Spec {
                    provider: Provider::Claude,
                    account: Some(Account::system(Provider::Claude).id()),
                    target: Target {
                        repository: computer.checkout.repository.clone(),
                        directory: inside,
                        placement: Some(Placement::Worktree {
                            repository: computer.checkout.repository.clone(),
                            path: linked,
                        }),
                    },
                    surface: Surface::Chat,
                    model: None,
                    permission_mode: None,
                    reasoning_effort: None,
                },
                Saved {
                    conversation: CONVERSATION.into(),
                    transcript: "/home/person/.claude/projects/shop/conversation.jsonl".into(),
                    title: Some("Fix invoice rounding".into()),
                },
            ),
            prompt: "Now round the totals".into(),
            idempotency_key: KEY.into(),
        }
    );
}

#[test]
fn a_conversation_that_left_the_history_or_lost_its_folder_starts_nothing() {
    let mut computer = Computer::new();
    computer.histories = vec![found(Vec::new())];
    let (refused, asked) = code(computer.ask("history.resume", resume_params()));
    assert_eq!(refused, api::ErrorCode::NotFound);
    assert!(submitted(&asked).is_none());

    computer.histories = vec![found(vec![Hit {
        directory_gone: true,
        ..hit(&computer.checkout.main, 0)
    }])];
    let (refused, asked) = code(computer.ask("history.resume", resume_params()));
    assert_eq!(refused, api::ErrorCode::BadRequest);
    assert!(submitted(&asked).is_none());
}

#[test]
fn going_on_needs_a_listed_id_a_message_and_a_uuid_key() {
    let computer = Computer::new();
    for (field, value) in [
        ("conversation", CONVERSATION),
        ("conversation", "claude/system:"),
        ("prompt", "  "),
        ("idempotency_key", "again"),
    ] {
        let mut params = resume_params();
        params[field] = value.into();
        let (refused, asked) = code(computer.ask("history.resume", params));
        assert_eq!(refused, api::ErrorCode::BadRequest, "{field}: {value}");
        assert!(asked.is_empty());
    }
}

#[test]
fn a_conversation_a_pane_has_is_opened_there_and_reopened_when_it_stopped() {
    let mut computer = Computer::new();
    let repository = computer.checkout.repository.clone();
    let session = open_pane(&mut computer, &repository);
    // One in a project the person closed isn't the phone's to open.
    let closed = open_pane(&mut computer, Path::new(CLOSED));
    computer.histories = vec![found(vec![hit(&computer.checkout.main, 0)])];
    let (done, _) = computer.ask("history.search", json!({}));
    let Ok(Done::Saved(saved)) = done else {
        panic!("{done:?}");
    };
    assert_eq!(
        saved.conversations[0].session.as_deref(),
        Some(session.to_string().as_str())
    );

    let (done, asked) = computer.ask("history.reopen", json!({"session": session.to_string()}));
    let Ok(Done::Reopened(reopened)) = done else {
        panic!("{done:?}");
    };
    assert_ne!(reopened, session);
    assert!(asked.iter().any(|request| matches!(
        request,
        ClientRequest::Agent { operation: Operation::Resume(named), .. }
            if *named == session.to_string()
    )));

    for other in [closed, TerminalId::new()] {
        let (refused, asked) =
            code(computer.ask("history.reopen", json!({"session": other.to_string()})));
        assert_eq!(refused, api::ErrorCode::NotFound);
        assert!(only_reads(&asked));
    }
}

#[test]
fn a_conversation_open_in_a_closed_project_says_where_instead_of_offering_to_go_on() {
    let mut computer = Computer::new();
    // Closing it took its name, its channels and their panes: all that is
    // left is the agent, placed in a channel that is gone.
    computer
        .model
        .projects
        .retain(|project| project.repository != Path::new(CLOSED));
    let mut submit = start_of(&computer, "Fix invoice rounding");
    let Destination::Saved(spec, _) = &mut submit.destination else {
        unreachable!("a saved conversation");
    };
    spec.target.repository = CLOSED.into();
    let (mut agent, _) = carried_out(submit, None);
    let Some(HostedSession::Chat(session)) = &mut agent.session else {
        unreachable!("a chat");
    };
    session.launch.session_id = Some(CONVERSATION.into());
    computer.model.agents = vec![agent];
    computer.histories = vec![found(vec![hit(&computer.checkout.main, 0)])];
    let (done, _) = computer.ask("history.search", json!({}));
    let Ok(Done::Saved(saved)) = done else {
        panic!("{done:?}");
    };
    let [listed] = saved.conversations.try_into().unwrap();
    assert_eq!(listed.session, None);
    let reason = listed.unavailable.expect("why it can't go on");
    assert!(reason.contains("Open project there"), "{reason}");

    // Asked all the same, as by a list from before it was opened there.
    let (done, asked) = computer.ask("history.resume", resume_params());
    let error = done.expect_err("a chat open elsewhere");
    assert_eq!(
        (error.code, error.message),
        (api::ErrorCode::BadRequest, reason)
    );
    assert!(submitted(&asked).is_none());
}

#[test]
fn a_conversation_in_a_terminal_opens_there_and_goes_on_there_once_it_stopped() {
    let mut computer = Computer::new();
    let repository = computer.checkout.repository.clone();
    let recipe = LaunchRecipe {
        program: "claude".into(),
        arguments: vec!["--resume".into(), CONVERSATION.into()],
        working_directory: computer.checkout.main.clone(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let session = TerminalId::new();
    show(
        &mut computer,
        &repository,
        CardKind::Terminal(TerminalSession {
            id: session,
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            launch: recipe.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe,
                last_exit: None,
            },
        }),
    );
    computer.histories = vec![found(vec![hit(&computer.checkout.main, 0)])];
    let (done, _) = computer.ask("history.search", json!({}));
    let Ok(Done::Saved(saved)) = done else {
        panic!("{done:?}");
    };
    let [listed] = saved.conversations.try_into().unwrap();
    assert_eq!(listed.session, Some(session.to_string()));
    assert!(
        listed
            .unavailable
            .unwrap()
            .contains("terminal on the computer")
    );

    let (refused, asked) =
        code(computer.ask("history.reopen", json!({"session": session.to_string()})));
    assert_eq!(refused, api::ErrorCode::BadRequest);
    assert!(only_reads(&asked));
}

#[test]
fn a_start_whose_answer_was_lost_is_found_whatever_became_of_the_conversation() {
    let mut computer = Computer::new();
    // The history lists it under another title since, so the request the
    // bridge would build now isn't the one that started it.
    let request = start_of(&computer, "An earlier title");
    let (agent, run) = carried_out(request.clone(), None);
    let id = agent.id.to_string();
    computer.submitted = Some(Submitted {
        request,
        accepted: Accepted {
            agent,
            run,
            created: false,
        },
    });
    let (done, asked) = computer.ask("history.resume", resume_params());
    let Ok(Done::Started { agent, session }) = done else {
        panic!("{done:?}");
    };
    assert_eq!(agent, id);
    assert!(session.is_some());
    assert!(submitted(&asked).is_none() && searches(&asked).is_empty());

    // The same key with another message isn't that start.
    let mut other = resume_params();
    other["prompt"] = "Round the shipping".into();
    let (refused, asked) = code(computer.ask("history.resume", other));
    assert_eq!(refused, api::ErrorCode::OutcomeUnknown);
    assert!(submitted(&asked).is_none());
}

#[test]
fn an_agent_that_could_not_start_says_why() {
    let mut computer = Computer::new();
    computer.histories = vec![found(vec![hit(&computer.checkout.main, 0)])];
    computer.runs = vec![carried_out(
        start_of(&computer, "Fix invoice rounding"),
        Some("Claude Code isn't signed in."),
    )];
    let (done, asked) = computer.ask("history.resume", resume_params());
    let error = done.expect_err("a start that failed");
    assert_eq!(error.code, api::ErrorCode::StartFailed);
    assert_eq!(
        error.message,
        "The agent couldn't start: Claude Code isn't signed in."
    );
    assert!(submitted(&asked).is_some());
}

#[test]
fn of_the_searches_that_wait_only_the_newest_runs() {
    use super::super::super::{Bridge, Outbox, Outgoing};
    let mut computer = Computer::new();
    computer.histories = vec![found(Vec::new())];
    let root = tempfile::tempdir().unwrap();
    let socket = root.path().join("daemon");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let (bridge_end, daemon_end) = UnixStream::pair().unwrap();
    let main = computer.daemon(daemon_end);
    let control = ControlClient::from_stream(bridge_end).unwrap();
    let (outbox, lines) = Outbox::new();
    let mut bridge = Bridge::new(socket, ALL, control, outbox, None);
    let settings = computer.settings.clone();
    bridge.settings = Arc::new(move || Ok(settings.clone()));
    for (id, query) in [(1, "inv"), (2, "invoi"), (3, "invoice")] {
        let line = json!({
            "type": "request", "id": id, "op": "history.search", "params": {"query": query},
        })
        .to_string();
        assert_eq!(bridge.handle(line.as_bytes()), None);
    }
    let answered = || {
        let Outgoing::Line(told) = lines
            .outgoing
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
        else {
            panic!("expected a line for the phone");
        };
        let told = serde_json::to_value(told).unwrap();
        (told["type"].clone(), told["id"].clone())
    };
    // The second gave way to the third while the first was under way.
    assert_eq!(answered(), (json!("error"), json!(2)));
    for (id, query) in [(1, "inv"), (3, "invoice")] {
        let (stream, _) = listener.accept().unwrap();
        let asked = computer.daemon(stream).join().unwrap();
        assert_eq!(searches(&asked)[0].query, query);
        assert_eq!(answered(), (json!("ok"), json!(id)));
    }
    drop(bridge);
    assert!(main.join().unwrap().is_empty());
}
