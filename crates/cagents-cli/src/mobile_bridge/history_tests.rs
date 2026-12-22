use super::*;
use cagents::{
    agent_execution::{Saved, Surface, resume::Resumed},
    conversation_search::{Found, Hit, Search},
    model::{CardId, CardKind},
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
        model: Some("opus".into()),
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

/// Opens the conversation in a pane of a new channel of `repository`.
fn open_pane(computer: &mut Computer, repository: &Path) -> TerminalId {
    let channel = computer.channel(repository, None, false);
    let mut session = crate::mobile_bridge::conversation::tests::session();
    let id = session.id;
    session.launch.session_id = Some(CONVERSATION.into());
    let mut view = View::empty(Placement::Channel(channel));
    view.panes.push(Pane {
        id: CardId::new(),
        title: "Fix invoice rounding".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 1.0,
        kind: CardKind::Chat(session),
        scope: None,
    });
    computer.model.views.push(view);
    id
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
    assert_eq!(
        (here.worktree, here.session, here.unavailable),
        (None, None, None)
    );
    let worktree = gone.worktree.expect("the linked worktree's name");
    assert_eq!(search.places[1].name, format!("project {worktree}"));
    assert!(
        gone.unavailable
            .unwrap()
            .contains("no longer on the computer")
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

    let (refused, asked) = code(computer.ask("history.search", json!({ "project": CLOSED })));
    assert_eq!(refused, api::ErrorCode::NotFound);
    assert!(searches(&asked).is_empty());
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
    let (done, asked) = computer.ask("history.resume", resume_params());
    assert!(matches!(done, Ok(Done::Started { .. })), "{done:?}");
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
