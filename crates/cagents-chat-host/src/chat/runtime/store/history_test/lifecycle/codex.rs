use super::*;
use serde_json::json;

fn reply(request: &Value, result: Value) -> Value {
    json!({"id":request["id"], "result":result})
}

/// `history` is the thread's `historyMode`. New threads are `paginated` since
/// Codex 0.151.0; one that names no mode is taken for `legacy`.
fn open(
    replay: &mut Replay,
    directory: &Path,
    method: &str,
    history: Option<&str>,
    turns: &[Value],
) {
    let initialize = replay.initialize();
    let mut attach = replay.receive(reply(
        request(&initialize, "method", "initialize"),
        json!({"userAgent":"codex fixture", "codexHome":directory}),
    ));
    if method == "thread/resume" {
        for (asked, answer) in [
            ("thread/goal/get", json!({"goal":null})),
            ("config/read", json!({"config":{}, "layers":[]})),
        ] {
            let answered = replay.receive(reply(request(&attach, "method", asked), answer));
            attach.extend(answered);
        }
    }
    let running = turns.iter().any(|turn| turn["status"] == "inProgress");
    let mut thread = json!({"id":SESSION, "canAcceptDirectInput":true,
        "status":{"type":if running { "active" } else { "idle" }}});
    if let Some(history) = history {
        thread["historyMode"] = json!(history);
    }
    let mut result = json!({"thread":thread});
    // Codex answers only a resume with turns.
    if method == "thread/resume" {
        result["initialTurnsPage"] = json!({"data":turns, "nextCursor":null});
    }
    replay.receive(reply(request(&attach, "method", method), result));
    let ready = replay.receive(reply(
        request(&attach, "method", "skills/list"),
        json!({"data":[]}),
    ));
    // Until its queue is known, a chat takes no compaction.
    replay.receive(reply(
        request(&ready, "method", "thread/queue/list"),
        json!({"data":[], "nextCursor":null}),
    ));
    assert!(replay.stored.ready);
}

#[test]
fn tracked_codex_turn_matches_saved_page_after_the_bound_turn_completes() {
    let directory = tempfile::tempdir().unwrap();
    let mut live = Replay::new(Provider::Codex, directory.path(), None);
    open(&mut live, directory.path(), "thread/start", None, &[]);

    let run = RunId::new();
    let writes = live.start_run(run, FIRST_PROMPT);
    let request = request(&writes, "method", "turn/start");
    assert_eq!(request["params"]["input"][0]["text"], FIRST_PROMPT);
    let key = format!(
        "codex:{}",
        request["params"]["clientUserMessageId"].as_str().unwrap()
    );
    const TURN: &str = "fixture-turn";
    let announced = json!({"id":TURN, "status":"inProgress", "items":[]});
    live.receive(reply(request, json!({"turn":announced})));
    live.receive(json!({"method":"turn/started", "params":{"threadId":SESSION, "turn":announced}}));

    let user = json!({"id":"user", "type":"userMessage", "content":[{"type":"text", "text":FIRST_PROMPT}]});
    live.receive(
        json!({"method":"item/completed", "params":{"threadId":SESSION,
        "turnId":TURN, "item":user}}),
    );
    let (answer_start, answer_end) = FIRST_ANSWER.split_at(3);
    for delta in [answer_start, answer_end] {
        live.receive(
            json!({"method":"item/agentMessage/delta", "params":{"threadId":SESSION,
            "turnId":TURN, "itemId":"answer", "delta":delta}}),
        );
    }
    live.receive(
        json!({"method":"turn/completed", "params":{"threadId":SESSION,
        "turn":{"id":"earlier-turn", "status":"completed", "items":[]}}}),
    );
    assert!(live.stored.busy);
    assert!(live.stored.completions.is_empty());
    assert_eq!(
        live.execution,
        [(run, ProviderEvent::Started { key: key.clone() })]
    );

    let turn = json!({"id":TURN, "status":"completed", "items":[
        user, {"id":"answer", "type":"agentMessage", "text":FIRST_ANSWER},
    ]});
    let finished = json!({"method":"turn/completed", "params":{"threadId":SESSION, "turn":turn}});
    live.receive(finished.clone());
    live.receive(finished);
    assert!(matches!(live.stored.completions.as_slice(), [
        Event::TurnFinished { key: Some(key), outcome: Kind::Succeeded },
        Event::Execution { .. },
    ] if key == &format!("codex:{SESSION}:{TURN}")));

    let mut saved = Replay::new(Provider::Codex, directory.path(), Some(SESSION));
    open(&mut saved, directory.path(), "thread/resume", None, &[turn]);
    live.assert_plain_success(run, &key, &mut saved);
}

fn user(id: &str, text: &str) -> Value {
    json!({"id":id, "type":"userMessage", "content":[{"type":"text", "text":text}]})
}

fn answer(id: &str, text: &str) -> Value {
    json!({"id":id, "type":"agentMessage", "text":text})
}

fn turn(id: &str, status: &str, items: &[Value]) -> Value {
    json!({"id":id, "status":status, "items":items})
}

fn turn_started(replay: &mut Replay, id: &str) {
    replay.receive(
        json!({"method":"turn/started", "params":{"threadId":SESSION,
        "turn":turn(id, "inProgress", &[])}}),
    );
}

fn completed_item(replay: &mut Replay, turn: &str, item: Value) {
    replay.receive(
        json!({"method":"item/completed", "params":{"threadId":SESSION,
        "turnId":turn, "item":item}}),
    );
}

fn turn_completed(replay: &mut Replay, id: &str) {
    replay.receive(
        json!({"method":"turn/completed", "params":{"threadId":SESSION,
        "turn":turn(id, "completed", &[])}}),
    );
}

/// One whole turn, as its notifications tell of it.
fn live_turn(replay: &mut Replay, id: &str, items: &[Value]) {
    turn_started(replay, id);
    for item in items {
        completed_item(replay, id, item.clone());
    }
    turn_completed(replay, id);
}

/// Answers the page of turns that `command` asks for, newest first.
fn read_turns(replay: &mut Replay, command: Command, turns: &[Value], next: Option<&str>) {
    let compact = command == Command::Compact;
    let step = replay.adapter.command(command).unwrap();
    let mut writes = replay.apply(step);
    if compact {
        let accepted = reply(
            request(&writes, "method", "thread/compact/start"),
            json!({}),
        );
        writes = replay.receive(accepted);
    }
    replay.receive(reply(
        request(&writes, "method", "thread/turns/list"),
        json!({"data":turns, "nextCursor":next}),
    ));
}

fn texts(replay: &mut Replay) -> Vec<String> {
    replay
        .stored
        .items()
        .into_iter()
        .map(|item| match item.content {
            ItemContent::Text { text, .. } => text,
            ItemContent::Changes { changes, .. } => changes[0].path.clone(),
            other => panic!("unexpected row {other:?}"),
        })
        .collect()
}

#[test]
fn an_older_codex_chat_shows_a_turn_once_after_its_newest_turns_are_read_again() {
    for history in [Some("legacy"), None] {
        for command in [Command::Compact, Command::Refresh, Command::ListBranches] {
            let directory = tempfile::tempdir().unwrap();
            let mut chat = Replay::new(Provider::Codex, directory.path(), None);
            open(&mut chat, directory.path(), "thread/start", history, &[]);
            live_turn(
                &mut chat,
                "first",
                &[user("sent", "Question"), answer("msg_1", "Answer")],
            );
            let saved = turn(
                "first",
                "completed",
                &[user("item-3", "Question"), answer("item-4", "Answer")],
            );
            read_turns(&mut chat, command.clone(), &[saved], None);
            assert_eq!(
                texts(&mut chat),
                ["Question", "Answer"],
                "{history:?}, {command:?}"
            );
        }
    }
}

#[test]
fn an_older_codex_chat_shows_a_turn_it_missed_when_the_newest_turns_are_read_again() {
    let directory = tempfile::tempdir().unwrap();
    let mut chat = Replay::new(Provider::Codex, directory.path(), None);
    open(
        &mut chat,
        directory.path(),
        "thread/start",
        Some("legacy"),
        &[],
    );
    live_turn(
        &mut chat,
        "first",
        &[user("sent", "Question"), answer("msg_1", "Answer")],
    );
    let known = turn(
        "first",
        "completed",
        &[user("item-1", "Question"), answer("item-2", "Answer")],
    );
    let missed = turn(
        "second",
        "completed",
        &[user("item-3", "Question"), answer("item-4", "Answer")],
    );
    read_turns(&mut chat, Command::Refresh, &[missed, known], None);
    // Two turns that say the same are still two turns.
    assert_eq!(
        texts(&mut chat),
        ["Question", "Answer", "Question", "Answer"]
    );
}

fn change(id: &str, path: &str) -> Value {
    json!({"id":id, "type":"fileChange", "status":"completed", "changes":[
        {"path":path, "kind":{"type":"update"}, "diff":"@@ -1 +1 @@\n-old\n+new\n"}]})
}

#[test]
fn an_older_codex_turn_gains_a_file_change_its_live_items_missed() {
    let directory = tempfile::tempdir().unwrap();
    let mut chat = Replay::new(Provider::Codex, directory.path(), None);
    open(
        &mut chat,
        directory.path(),
        "thread/start",
        Some("legacy"),
        &[],
    );
    live_turn(
        &mut chat,
        "first",
        &[
            user("sent", "Question"),
            change("call-1", "/work/a.rs"),
            answer("msg_1", "Answer"),
        ],
    );
    let saved = turn(
        "first",
        "completed",
        &[
            user("item-1", "Question"),
            change("call-1", "/work/a.rs"),
            change("call-2", "/work/b.rs"),
            answer("item-2", "Answer"),
        ],
    );
    for _ in 0..2 {
        read_turns(
            &mut chat,
            Command::Refresh,
            std::slice::from_ref(&saved),
            None,
        );
        assert_eq!(
            texts(&mut chat),
            ["Question", "/work/a.rs", "/work/b.rs", "Answer"]
        );
    }
}

/// Only the file changes place a missed turn: the messages around them have
/// no row to be matched with, so it may stand among a neighbour's.
#[test]
fn a_missed_older_codex_turn_is_shown_once_between_its_neighbours_file_changes() {
    let directory = tempfile::tempdir().unwrap();
    let mut chat = Replay::new(Provider::Codex, directory.path(), None);
    open(
        &mut chat,
        directory.path(),
        "thread/start",
        Some("legacy"),
        &[],
    );
    live_turn(
        &mut chat,
        "first",
        &[
            user("sent-1", "One"),
            change("call-1", "/work/a.rs"),
            answer("msg_1", "Done one"),
        ],
    );
    live_turn(
        &mut chat,
        "third",
        &[
            user("sent-3", "Three"),
            change("call-3", "/work/c.rs"),
            answer("msg_3", "Done three"),
        ],
    );
    let saved = [
        turn(
            "third",
            "completed",
            &[
                user("item-5", "Three"),
                change("call-3", "/work/c.rs"),
                answer("item-6", "Done three"),
            ],
        ),
        turn(
            "second",
            "completed",
            &[user("item-3", "Two"), answer("item-4", "Done two")],
        ),
        turn(
            "first",
            "completed",
            &[
                user("item-1", "One"),
                change("call-1", "/work/a.rs"),
                answer("item-2", "Done one"),
            ],
        ),
    ];
    for _ in 0..2 {
        read_turns(&mut chat, Command::Refresh, &saved, None);
        let rows = texts(&mut chat);
        assert_eq!(rows.len(), 8, "{rows:?}");
        let place = |text: &str| rows.iter().position(|row| row == text).unwrap();
        assert!(place("/work/a.rs") < place("Two"), "{rows:?}");
        assert_eq!(place("Two") + 1, place("Done two"), "{rows:?}");
        assert!(place("Done two") < place("/work/c.rs"), "{rows:?}");
    }
}

#[test]
fn an_older_codex_prompt_is_shown_once_when_a_page_overtakes_its_turn_start() {
    let directory = tempfile::tempdir().unwrap();
    let mut chat = Replay::new(Provider::Codex, directory.path(), None);
    open(
        &mut chat,
        directory.path(),
        "thread/start",
        Some("legacy"),
        &[],
    );
    let writes = chat.start_run(RunId::new(), "Question");
    chat.receive(reply(
        request(&writes, "method", "turn/start"),
        json!({"turn":turn("first", "inProgress", &[])}),
    ));
    let saved = turn("first", "inProgress", &[user("item-1", "Question")]);
    read_turns(&mut chat, Command::Refresh, &[saved], None);
    turn_started(&mut chat, "first");
    completed_item(&mut chat, "first", user("sent", "Question"));
    assert_eq!(texts(&mut chat), ["Question"]);
}

#[test]
fn an_older_codex_turn_joined_while_it_ran_keeps_its_rows_when_read_again() {
    let directory = tempfile::tempdir().unwrap();
    let mut chat = Replay::new(Provider::Codex, directory.path(), Some(SESSION));
    let begun = turn(
        "running",
        "inProgress",
        &[user("item-1", "Question"), answer("item-2", "Looking")],
    );
    open(
        &mut chat,
        directory.path(),
        "thread/resume",
        Some("legacy"),
        &[begun],
    );
    completed_item(&mut chat, "running", answer("msg_2", "Answer"));
    turn_completed(&mut chat, "running");
    assert_eq!(texts(&mut chat), ["Question", "Looking", "Answer"]);

    let saved = turn(
        "running",
        "completed",
        &[
            user("item-7", "Question"),
            answer("item-8", "Looking"),
            answer("item-9", "Answer"),
        ],
    );
    read_turns(&mut chat, Command::Refresh, &[saved], None);
    assert_eq!(texts(&mut chat), ["Question", "Looking", "Answer"]);
}

/// A new chat reads its first page only when asked to, so the pages before
/// that one hold turns it showed live.
#[test]
fn an_older_codex_chat_shows_a_live_turn_once_after_an_earlier_page_is_read() {
    let directory = tempfile::tempdir().unwrap();
    let mut chat = Replay::new(Provider::Codex, directory.path(), None);
    open(
        &mut chat,
        directory.path(),
        "thread/start",
        Some("legacy"),
        &[],
    );
    live_turn(&mut chat, "first", &[user("sent-1", "One")]);
    live_turn(&mut chat, "second", &[user("sent-2", "Two")]);
    let first = turn("first", "completed", &[user("item-1", "One")]);
    let second = turn("second", "completed", &[user("item-2", "Two")]);
    read_turns(&mut chat, Command::Refresh, &[second], Some("older"));
    read_turns(&mut chat, Command::LoadEarlier, &[first], None);
    assert_eq!(texts(&mut chat), ["One", "Two"]);
}

#[test]
fn an_older_codex_turn_known_only_from_pages_gains_what_a_later_page_adds() {
    let directory = tempfile::tempdir().unwrap();
    let mut chat = Replay::new(Provider::Codex, directory.path(), Some(SESSION));
    let question = user("item-1", "Question");
    open(
        &mut chat,
        directory.path(),
        "thread/resume",
        Some("legacy"),
        &[turn("saved", "completed", std::slice::from_ref(&question))],
    );
    let whole = turn(
        "saved",
        "completed",
        &[question, answer("item-2", "Answer")],
    );
    read_turns(&mut chat, Command::Refresh, &[whole], None);
    assert_eq!(texts(&mut chat), ["Question", "Answer"]);
}

#[test]
fn a_codex_turn_that_keeps_its_ids_gains_a_row_its_live_items_missed() {
    let directory = tempfile::tempdir().unwrap();
    let mut chat = Replay::new(Provider::Codex, directory.path(), None);
    open(
        &mut chat,
        directory.path(),
        "thread/start",
        Some("paginated"),
        &[],
    );
    live_turn(
        &mut chat,
        "first",
        &[user("sent", "Question"), answer("msg_2", "Answer")],
    );
    let saved = turn(
        "first",
        "completed",
        &[
            user("sent", "Question"),
            answer("msg_1", "Looking"),
            answer("msg_2", "Answer"),
        ],
    );
    read_turns(&mut chat, Command::Refresh, &[saved], None);
    assert_eq!(texts(&mut chat), ["Question", "Looking", "Answer"]);
}
