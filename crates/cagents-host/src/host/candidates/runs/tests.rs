use std::path::PathBuf;

use super::*;
use crate::{
    account::Account,
    agent::Provider,
    agent_execution::HostedSession,
    candidates::runs::{ItemState, PartState},
    chat::{Command, PromptMode},
    host::{
        agent_execution::tests::{eventually, fixture, isolated},
        candidates::run_store::{MAX_RUNS, TAKEN_BACK},
    },
    model::TerminalId,
    terminal_ipc::ClientRequest,
};

fn item(branch: &str) -> ItemRef {
    ItemRef {
        project: "/app/.git".into(),
        key: ItemKey::Branch(branch.into()),
        pull_request: None,
    }
}

fn request(prompt: &str, items: &[ItemRef]) -> Start {
    Start {
        id: Uuid::new_v4(),
        prompt: prompt.into(),
        attachments: Vec::new(),
        items: items.to_vec(),
        each: true,
        fresh: true,
        launch: Launch {
            provider: Provider::Claude,
            account: None,
            model: None,
            effort: None,
            permission_mode: None,
        },
    }
}

/// A board with one project, whose items are given by their branch, folder
/// and pull request.
fn board(items: &[(&str, Option<&str>, Option<u64>)]) -> Board {
    let items: Vec<_> = items
        .iter()
        .map(|(branch, folder, pull_request)| {
            serde_json::json!({
                "project": "/app/.git",
                "project_name": "app",
                "key": {"branch": branch},
                "branch": branch,
                "worktree": folder.map(|path| serde_json::json!({
                    "path": path,
                    "primary": path == "/app",
                    "locked": false,
                    "created_at_unix_ms": null
                })),
                "head": {"oid": "local", "committed_at_unix_ms": null},
                "comparison": null,
                "dirty": null,
                "pull_request": pull_request.map(|number| serde_json::json!({
                    "number": number,
                    "title": format!("Change {number}"),
                    "url": format!("https://github.com/me/app/pull/{number}"),
                    "state": "open",
                    "draft": false,
                    "head_oid": "pushed",
                    "contains_local_head": true,
                    "checks": null,
                    "review": null,
                    "updated_at": ""
                })),
                "linear": null,
                "sessions": [],
                "last_activity": null,
                "error": null,
                "column": "active",
                "derived": "active",
                "pinned": false
            })
        })
        .collect();
    serde_json::from_value(serde_json::json!({
        "generated_at_unix_ms": 1,
        "stale_after_days": 7,
        "projects": [{
            "repository": "/app/.git",
            "name": "app",
            "root": "/app",
            "base": "origin/main",
            "scanned_at_unix_ms": 1,
            "scan_error": null,
            "forge": "not_git_hub"
        }],
        "items": items,
        "linear_unavailable": null
    }))
    .unwrap()
}

fn planned(board: &Board, start: &Start) -> Result<Vec<NewPart>, String> {
    let found = Shown::of(board).find_all(&start.items);
    plan(start, found, &Makers::default())
}

/// The folder each part starts in, what it is called and what its agent is
/// told after the prompt, or why it doesn't start.
fn told(parts: &[NewPart]) -> Vec<String> {
    parts
        .iter()
        .map(|part| match &part.opening {
            Ok((opening, list)) => format!(
                "{} [{}] {}",
                opening.directory.display(),
                opening.title.as_deref().unwrap_or_default(),
                list.replace('\n', " ")
            ),
            Err(reason) => reason.clone(),
        })
        .collect()
}

#[test]
fn each_item_goes_to_an_agent_where_its_work_is() {
    let board = board(&[
        ("fix", Some("/app/fix"), Some(7)),
        ("tidy", None, None),
        ("main", Some("/app"), None),
    ]);
    let by_url = ItemRef {
        pull_request: Some("https://GitHub.com/me/app/pull/7".into()),
        ..item("gone")
    };
    let unknown = ItemRef {
        pull_request: Some("https://github.com/me/app/pull/9".into()),
        ..item("theirs")
    };
    let elsewhere = ItemRef {
        project: "/other/.git".into(),
        ..item("fix")
    };
    let asked = [
        item("tidy"),
        item("fix"),
        by_url,
        unknown,
        elsewhere,
        item("gone"),
    ];
    let mut start = request("/check", &asked);
    let parts = planned(&board, &start).unwrap();
    assert_eq!(
        told(&parts),
        [
            "/app [check, tidy] - Branch tidy",
            "/app/fix [check, Change 7] - https://github.com/me/app/pull/7, \
             checked out in /app/fix",
            "/app [check, #9] - https://github.com/me/app/pull/9",
            "Open its project to run a prompt on it",
            "This branch is no longer there",
        ],
        "the pull request was asked for twice"
    );
    let (opening, _) = parts[1].opening.as_ref().unwrap();
    assert_eq!(
        opening.items,
        [AtStart {
            folder: Some("/app/fix".into()),
            linked: true,
            head: Some("pushed".into()),
        }]
    );

    start.each = false;
    let parts = planned(&board, &start).unwrap();
    assert_eq!(
        told(&parts)[0],
        "/app [check, 3 candidates] - Branch tidy \
         - https://github.com/me/app/pull/7, checked out in /app/fix \
         - https://github.com/me/app/pull/9"
    );
    assert_eq!(parts.len(), 3);
}

#[test]
fn a_run_nobody_could_do_is_refused() {
    let board = board(&[("fix", None, None)]);
    let refused = |start: &Start| planned(&board, start).err().unwrap();
    assert_eq!(
        refused(&request("/check", &[item("gone")])),
        "This branch is no longer there"
    );
    assert_eq!(
        refused(&request("/check", &[item("gone"), item("old")])),
        "No agent can be given any of these. This branch is no longer there"
    );
    assert_eq!(refused(&request(" ", &[item("fix")])), "Say what to do");
    for (start, reason) in [
        (request("/check", &[]), "Choose at least one candidate"),
        (
            request("/check", &vec![item("fix"); MAX_ITEMS + 1]),
            "Choose at most 200 candidates at once",
        ),
    ] {
        assert_eq!(check(&start), Err(reason.into()));
    }
    assert_eq!(check(&request("/check", &[item("fix")])), Ok(()));
}

/// A daemon with a project, a fake Claude and the candidates.
fn daemon() -> (SharedHost, Handle, PathBuf) {
    let (host, _, registry) = fixture();
    let root = registry.parent().unwrap().to_owned();
    let handle = Handle::at(&root.join("candidates.sqlite3")).unwrap();
    host.services().set_candidates(Some(handle.clone()));
    (host, handle, root)
}

/// Saves a run with a part for each of `items`.
fn save(handle: &Handle, root: &Path, prompt: &str, items: &[ItemRef]) -> Uuid {
    let start = request(prompt, items);
    let parts: Vec<_> = items
        .iter()
        .map(|item| {
            let entry = message::Entry {
                item,
                folder: None,
                head: None,
                comments: &[],
            };
            let opening = Opening {
                repository: root.join("project"),
                directory: root.join("project"),
                title: Some("Check the fix".into()),
                items: vec![AtStart::default()],
            };
            NewPart {
                items: vec![(item.clone(), Vec::new())],
                opening: Ok((opening, message::list(&[entry]))),
            }
        })
        .collect();
    handle.store().save_run(&start, 1, &parts).unwrap();
    start.id
}

fn read(handle: &Handle, run: Uuid) -> Run {
    handle.store().saved_run(run).unwrap().unwrap().1
}

fn until_over(handle: &Handle, run: Uuid) -> Run {
    eventually(|| read(handle, run).is_over(), "the run was never over");
    read(handle, run)
}

fn lines(path: &Path) -> usize {
    std::fs::read_to_string(path).map_or(0, |text| text.lines().count())
}

#[test]
fn a_run_starts_an_agent_for_each_part_once_and_keeps_what_it_said() {
    if isolated(
        "host::candidates::runs::tests::a_run_starts_an_agent_for_each_part_once_and_keeps_what_it_said",
    )
    .is_some()
    {
        return;
    }
    let (host, handle, root) = daemon();
    std::fs::write(root.join("capture-user-frames"), "").unwrap();
    let run = save(&handle, &root, "Check this", &[item("fix"), item("tidy")]);
    let watching = runner::start(&host).unwrap();
    let over = until_over(&handle, run);
    for part in &over.parts {
        assert!(matches!(part.state, PartState::Done { .. }), "{part:?}");
        let ItemState::Back {
            words: Some(words), ..
        } = &part.items[0].state
        else {
            panic!("{part:?}");
        };
        assert!(words.starts_with("SERVICE_RESULT"), "{words}");
        let conversation = part.conversation.as_ref().unwrap();
        assert!(conversation.session.is_some() && conversation.agent.is_some());
    }
    let told = std::fs::read_to_string(root.join("user-frames")).unwrap();
    for branch in ["fix", "tidy"] {
        let message = format!(r"Check this\n\n- Branch {branch}");
        assert_eq!(told.matches(&message).count(), 1, "{told}");
    }

    // The next daemon has nothing left to do of it.
    drop(watching);
    let watching = runner::start(&host).unwrap();
    let next = save(&handle, &root, "Check again", &[item("fix")]);
    runner::runs_changed(&host);
    until_over(&handle, next);
    assert_eq!(read(&handle, run), over);
    assert_eq!(lines(&root.join("spawns")), 3);
    drop(watching);
}

#[test]
fn an_agent_accepted_just_before_the_daemon_stopped_is_not_started_again() {
    if isolated(
        "host::candidates::runs::tests::an_agent_accepted_just_before_the_daemon_stopped_is_not_started_again",
    )
    .is_some()
    {
        return;
    }
    let (host, handle, root) = daemon();
    let run = save(&handle, &root, "Check this", &[item("fix"), item("tidy")]);
    let parts = handle.store().open_parts().unwrap();
    // The daemon stopped before it asked for one agent, and before it saved
    // that it had asked for the other.
    for part in &parts {
        assert!(handle.store().claim_part(part.id).unwrap());
        assert!(!handle.store().claim_part(part.id).unwrap());
    }
    let (start, list) = handle.store().part_request(parts[1].id).unwrap();
    let submit = submission(&start, &parts[1].opening, &list, run_key(run, parts[1].id));
    let accepted = agent_execution::submit(&host, &Authority::default(), submit).unwrap();

    let watching = runner::start(&host).unwrap();
    let over = until_over(&handle, run);
    drop(watching);
    let agents: Vec<_> = over
        .parts
        .iter()
        .map(|part| part.conversation.as_ref().unwrap().agent.unwrap())
        .collect();
    assert_eq!(agents[1], accepted.agent.id);
    assert_ne!(agents[0], agents[1]);
    assert_eq!(lines(&root.join("spawns")), 2);
    assert_eq!(lines(&root.join("prompts")), 2);
}

#[test]
fn stopping_a_run_interrupts_its_agent_and_takes_back_what_waited() {
    if isolated(
        "host::candidates::runs::tests::stopping_a_run_interrupts_its_agent_and_takes_back_what_waited",
    )
    .is_some()
    {
        return;
    }
    let (host, handle, root) = daemon();
    let _watching = runner::start(&host).unwrap();
    let first = save(&handle, &root, "HOLD_UNTIL_INTERRUPT", &[item("fix")]);
    let second = save(&handle, &root, "Check this", &[item("fix")]);
    runner::runs_changed(&host);
    eventually(
        || read(&handle, first).parts[0].state == PartState::Working,
        "the first agent never worked",
    );
    eventually(
        || {
            read(&handle, second).parts[0].state
                == PartState::Waiting {
                    reason: Some("An agent is still at work on it".into()),
                }
        },
        "two agents would be on one item",
    );
    let person = Authority::default;
    let put_away = |id| handle.process_run(&host, person(), RunRequest::PutAway { id });
    assert!(put_away(first).is_err());
    let stop = |id| handle.process_run(&host, person(), RunRequest::Stop { id });
    let RunResponse::Run(stopped) = stop(second).unwrap() else {
        panic!("a stop is answered with the run");
    };
    assert_eq!(
        stopped.parts[0].state,
        PartState::NotStarted {
            reason: TAKEN_BACK.into()
        }
    );
    stop(first).unwrap();
    let over = until_over(&handle, first);
    assert!(
        matches!(over.parts[0].state, PartState::Stopped { .. }),
        "{over:?}"
    );
    assert_eq!(over.parts[0].items[0].state, ItemState::Unfinished);
    assert_eq!(lines(&root.join("spawns")), 1);

    put_away(first).unwrap();
    let RunResponse::Runs(runs) = handle
        .process_run(&host, person(), RunRequest::List)
        .unwrap()
    else {
        panic!("a list is answered with runs");
    };
    assert_eq!(runs.iter().map(|run| run.id).collect::<Vec<_>>(), [second]);
}

/// Runs `prompt` until its agent rests, with a command still running in the
/// background.
fn until_at_rest(host: &SharedHost, handle: &Handle, root: &Path, prompt: &str) -> Uuid {
    let id = save(handle, root, prompt, &[item("fix")]);
    runner::runs_changed(host);
    let session = || {
        let conversation = read(handle, id).parts[0].conversation.clone()?;
        let agent = agent_execution::registry(host).unwrap();
        let agent = agent.lock().unwrap().agent(conversation.agent?).unwrap();
        match agent.session? {
            HostedSession::Chat(session) => host.chat_presentation().live_chat_handle(&session),
            _ => None,
        }
    };
    let rests = || {
        session().is_some_and(|chat| {
            chat.is_idle() && chat.finished_at().is_some() && chat.background_tasks() == Some(1)
        })
    };
    eventually(rests, "the agent never came to rest");
    eventually(
        || {
            let registry = agent_execution::registry(host).unwrap();
            let run = handle.store().open_parts().unwrap()[0].agent_run.unwrap();
            let run = registry.lock().unwrap().agent_run(run).unwrap();
            run.state.is_terminal()
        },
        "the agent's run never ended",
    );
    eventually(
        || read(handle, id).parts[0].state == PartState::Working,
        "the part never waited for what its agent left running",
    );
    id
}

/// Stops the run of [`until_at_rest`].
fn stop_at_rest(host: &SharedHost, handle: &Handle, root: &Path, prompt: &str) -> Run {
    let id = until_at_rest(host, handle, root, prompt);
    let stop = RunRequest::Stop { id };
    handle
        .process_run(host, Authority::default(), stop)
        .unwrap();
    until_over(handle, id)
}

/// A conversation can go on under another account. The part names the one it
/// is on now, not the one it started with.
#[test]
fn a_part_names_the_account_its_conversation_moved_to() {
    if isolated("host::candidates::runs::tests::a_part_names_the_account_its_conversation_moved_to")
        .is_some()
    {
        return;
    }
    let (host, handle, root) = daemon();
    let _watching = runner::start(&host).unwrap();
    let id = until_at_rest(&host, &handle, &root, "LEAVE_RUNNING");
    let conversation = || read(&handle, id).parts[0].conversation.clone().unwrap();
    let before = conversation();
    let moved_to = Account::linked(Provider::Claude, Uuid::new_v4(), root.join("other")).id();
    assert_ne!(before.account.as_ref(), Some(&moved_to));

    // What the daemon records once another process has the conversation.
    let successor = {
        let registry = agent_execution::registry(&host).unwrap();
        let mut registry = registry.lock().unwrap();
        let source = registry
            .agent(before.agent.unwrap())
            .unwrap()
            .session
            .unwrap();
        let HostedSession::Chat(previous) = &source else {
            panic!("a part has a chat");
        };
        registry
            .stop_agent_process(&source, items::now_ms())
            .unwrap();
        let mut successor = previous.clone();
        successor.id = TerminalId::new();
        assert!(
            registry
                .adopt_successor(previous, &successor, Some(moved_to.clone()))
                .unwrap()
        );
        successor.id
    };
    runner::runs_changed(&host);
    eventually(
        || conversation().account.as_ref() == Some(&moved_to),
        "the part still names the account it started with",
    );
    let after = conversation();
    assert_eq!(after.agent, before.agent);
    assert_eq!(after.session, Some(successor));
}

#[test]
fn an_agent_of_a_stopped_run_does_not_go_on_by_itself() {
    if isolated("host::candidates::runs::tests::an_agent_of_a_stopped_run_does_not_go_on_by_itself")
        .is_some()
    {
        return;
    }
    let (host, handle, root) = daemon();
    let watching = runner::start(&host).unwrap();
    let over = stop_at_rest(&host, &handle, &root, "LEAVE_RUNNING_AND_WAKE");
    assert!(!root.join("interrupts").exists());
    // The next daemon sees to it as well.
    drop(watching);
    let _watching = runner::start(&host).unwrap();
    std::fs::write(root.join("resume-turn"), "").unwrap();
    eventually(
        || lines(&root.join("interrupts")) > 0,
        "the agent went on after its run was stopped",
    );
    assert_eq!(read(&handle, over.id), over);
}

#[test]
fn stopping_a_run_leaves_alone_what_the_person_told_its_agent() {
    if isolated(
        "host::candidates::runs::tests::stopping_a_run_leaves_alone_what_the_person_told_its_agent",
    )
    .is_some()
    {
        return;
    }
    let (host, handle, root) = daemon();
    let _watching = runner::start(&host).unwrap();
    let over = stop_at_rest(&host, &handle, &root, "LEAVE_RUNNING");
    assert!(handle.store().open_parts().unwrap()[0].guarded);
    let agent = over.parts[0].conversation.as_ref().unwrap().agent.unwrap();
    let registry = agent_execution::registry(&host).unwrap();
    let agent = registry.lock().unwrap().agent(agent).unwrap();
    let Some(HostedSession::Chat(session)) = agent.session else {
        panic!("a part has a chat");
    };
    let chat_id = session.id;
    let command = Command::Prompt {
        text: "HOLD_UNTIL_INTERRUPT".into(),
        attachments: Vec::new(),
        mode: PromptMode::Send,
    };
    for request in [
        ClientRequest::ChatAttach { session },
        ClientRequest::ChatCommand { chat_id, command },
    ] {
        crate::host::chat::process(&host, 17, request).unwrap();
    }
    eventually(
        || root.join("turn-open").exists(),
        "the person's prompt never arrived",
    );
    eventually(
        || handle.store().open_parts().unwrap().is_empty(),
        "the conversation was never left to the person",
    );
    assert!(!root.join("interrupts").exists());
}

#[test]
fn a_part_that_cant_be_read_keeps_no_other_waiting() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("candidates.sqlite3");
    let handle = Handle::at(&path).unwrap();
    let items = [item("fix"), item("tidy")];
    save(&handle, directory.path(), "Check this", &items);
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE item_run_parts SET opening='{}' WHERE sequence=1",
            [],
        )
        .unwrap();
    let open = handle.store().open_parts().unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].part.items[0].item, items[1]);
}

#[test]
fn a_run_that_is_not_over_never_leaves_the_list() {
    let directory = tempfile::tempdir().unwrap();
    let handle = Handle::at(&directory.path().join("candidates.sqlite3")).unwrap();
    let save = |prompt| save(&handle, directory.path(), prompt, &[item("fix")]);
    let first = save("Check this");
    for _ in 0..MAX_RUNS {
        let run = save("Check again");
        handle.store().stop_run(run).unwrap();
    }
    let runs = handle.store().runs().unwrap();
    assert_eq!(runs.len(), MAX_RUNS);
    assert_eq!(runs.last().unwrap().id, first);
}

#[test]
fn an_agent_gets_what_is_attached_and_its_own_name_for_a_skill() {
    if isolated(
        "host::candidates::runs::tests::an_agent_gets_what_is_attached_and_its_own_name_for_a_skill",
    )
    .is_some()
    {
        return;
    }
    let (host, handle, root) = daemon();
    let mut start = request("/steward-pr", &[item("fix")]);
    start.attachments = vec![Attachment::file(root.join("notes.txt"))];
    let opening = Opening {
        repository: root.join("project"),
        directory: root.join("project"),
        title: None,
        items: vec![AtStart::default()],
    };
    let part = NewPart {
        items: vec![(item("fix"), Vec::new())],
        opening: Ok((opening.clone(), "- Branch fix".into())),
    };
    handle.store().save_run(&start, 1, &[part]).unwrap();
    let id = handle.store().open_parts().unwrap()[0].id;
    let submit = submission(&start, &opening, "- Branch fix", run_key(start.id, id));
    let skills = || {
        Some(vec![Skill {
            name: "steward-pr".into(),
            description: String::new(),
            invocation: "$steward-pr".into(),
        }])
    };

    let mut sent = submit.clone();
    let attached = complete_prompt(&host, &Origin::User, &mut sent, skills).unwrap();
    assert_eq!(attached, start.attachments);
    assert_eq!(sent.prompt, "$steward-pr\n\n- Branch fix");

    let mut other = Submit {
        idempotency_key: "something else".into(),
        ..submit.clone()
    };
    let attached = complete_prompt(&host, &Origin::User, &mut other, skills).unwrap();
    assert!(attached.is_empty());
    assert_eq!(other.prompt, submit.prompt);
}

#[test]
fn a_comment_waits_again_when_nobody_got_its_item() {
    let directory = tempfile::tempdir().unwrap();
    let handle = Handle::at(&directory.path().join("candidates.sqlite3")).unwrap();
    let fix = item("fix");
    let subject = items::subject(&fix).unwrap();
    let comment = Comment {
        id: Uuid::new_v4(),
        at_unix_ms: 1,
        text: "Rename the flag".into(),
        revision: 0,
        place: None,
        head: None,
        pull_request: None,
        given: None,
    };
    let mut store = handle.store();
    store.keep_comment(&subject, &comment).unwrap();
    let start = request("/check", &[fix.clone()]);
    let opening = Opening {
        repository: "/app/.git".into(),
        directory: "/app".into(),
        title: None,
        items: vec![AtStart::default()],
    };
    let part = NewPart {
        items: vec![(
            fix,
            vec![GivenComment {
                id: comment.id,
                revision: 0,
            }],
        )],
        opening: Ok((opening, "- Branch fix".into())),
    };
    let run = store.save_run(&start, 2, &[part]).unwrap();
    assert_eq!(repeated(&store, &start).unwrap(), Some(run));
    let other = Start {
        prompt: "/other".into(),
        ..start.clone()
    };
    assert!(repeated(&store, &other).is_err());
    let given = |store: &Store| {
        let record = store.item_record(&subject).unwrap();
        record.comments[0].given.map(|given| given.at_unix_ms)
    };
    assert_eq!(given(&store), Some(2));

    // One that was stopped while it was about to be told why it waits stays
    // stopped.
    let mut open = store.open_parts().unwrap().remove(0);
    store.stop_run(start.id).unwrap();
    assert_eq!(given(&store), None);
    open.part.set_state(PartState::Waiting {
        reason: Some("An agent is still at work on it".into()),
    });
    store.update_part(&open, None).unwrap();
    let (_, run) = store.saved_run(start.id).unwrap().unwrap();
    assert!(run.is_over(), "{run:?}");
    assert!(!store.claim_part(open.id).unwrap());
    let left = store.remove_comment(&subject, comment.id, 0, 4).unwrap();
    assert!(left.comments.is_empty());
}
