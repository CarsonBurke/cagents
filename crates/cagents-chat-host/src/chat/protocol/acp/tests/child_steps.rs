//! A subagent's transcript, read from its own conversation.
use super::super::saved_history::fixture::{answers, bytes, count, runs};
use super::*;

const SESSION: &str = "c25e32a9-5629-4617-889f-844d0916b3ff";

fn antigravity(home: &std::path::Path, session: Option<&str>) -> Acp {
    let mut launch = launch(&[], session);
    launch.provider = crate::agent::Provider::Antigravity;
    launch
        .recipe
        .environment
        .insert("HOME".into(), home.to_str().unwrap().into());
    prepare(&TEST_PROFILE, &launch).unwrap().1
}

/// Writes the child's step `index`, which is under way unless `done`.
fn write(records: &AgyRecords, index: i64, (kind, payload): (i64, Vec<u8>), done: bool) {
    records
        .conversation(CHILD)
        .execute(
            "INSERT OR REPLACE INTO steps VALUES (?1, ?2, ?3, ?4, 0, NULL)",
            rusqlite::params![index, kind, if done { DONE } else { RUNNING }, payload],
        )
        .unwrap();
}

/// What a step changes in the subagents' transcripts, as rows of text.
fn rows(events: &[Event]) -> Vec<String> {
    let mut rows = Vec::new();
    for event in events {
        if let Event::ToolSettlement { id, status, .. } = event {
            rows.push(format!("{id} settled {status:?}"));
        }
        for item in event.subagent_items().map_or(&[][..], |(_, items)| items) {
            rows.push(match &item.content {
                ItemContent::Text { text, thinking, .. } if *thinking => format!("Thought: {text}"),
                ItemContent::Text { text, .. } => text.clone(),
                ItemContent::Command {
                    command, status, ..
                } => format!("{command} {status:?}"),
                other => panic!("not expected: {other:?}"),
            });
        }
    }
    rows
}

fn looked(acp: &mut Acp) -> Vec<String> {
    let at = acp.observation_deadline().expect("subagents are watched");
    acp.observe(at)
        .map_or(Vec::new(), |step| rows(&step.events))
}

fn with_a_subagent(acp: &mut Acp) -> (String, Value) {
    let session = ready(acp);
    let turn = prompt(acp, "Have a subagent check the changes.");
    acp.receive(update(
        &session,
        invoke("call_1", "Checker", "Check the changes", "completed"),
    ))
    .unwrap();
    (session, turn)
}

#[test]
fn a_subagent_shows_what_its_conversation_has_as_it_works() {
    let home = tempfile::tempdir().unwrap();
    let mut acp = antigravity(home.path(), None);
    let (session, turn) = with_a_subagent(&mut acp);
    let records = AgyRecords::new(home.path(), &session);
    records.spawn(3, "call_1", Some(CHILD));
    let said = [bytes(3, "What changed?"), bytes(1, "I'll look first.")].concat();
    let said = (15, [count(4, 3), bytes(20, said)].concat());
    write(&records, 0, said, true);
    write(&records, 1, runs("a", "git log", "", 2), false);
    assert_eq!(
        looked(&mut acp),
        [
            "Thought: What changed?",
            "I'll look first.",
            "git log Running"
        ]
    );
    // Nothing is told twice.
    assert_eq!(looked(&mut acp), Vec::<String>::new());

    // The stream tells one call, as it needs an answer. The conversation says
    // where it belongs, and what came before it.
    write(&records, 1, runs("a", "git log", "plum", 3), true);
    write(&records, 2, answers("Now the tests."), true);
    write(&records, 3, runs("b", "make check", "", 2), false);
    let asked = acp
        .receive(asks(
            &session,
            "approval",
            child_command(CHILD, "b", "make check", "pending"),
        ))
        .unwrap();
    assert_eq!(child_steps(&asked)[0].0, "tool:call_1");
    assert_eq!(
        looked(&mut acp),
        ["git log Succeeded", "Now the tests.", "make check Running"]
    );

    // The parent replies before another look, and what came last is shown.
    write(&records, 4, answers("All of it passes."), true);
    write(&records, 5, runs("c", "sleep 100", "", 2), false);
    let step = acp
        .receive(reply(&turn, json!({"stopReason": "cancelled"})))
        .unwrap();
    let rows = rows(&step.events);
    assert!(rows.contains(&"All of it passes.".to_owned()), "{rows:?}");
    assert!(
        rows.contains(&format!("tool:{CHILD}:c settled Stopped")),
        "{rows:?}"
    );
}

#[test]
fn a_subagent_whose_conversation_cannot_be_read_says_what_is_missing() {
    for has_a_conversation in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let mut acp = antigravity(home.path(), None);
        let (session, turn) = with_a_subagent(&mut acp);
        let records = AgyRecords::new(home.path(), &session);
        records.spawn(3, "call_1", Some(CHILD));
        if has_a_conversation {
            write(&records, 0, runs("a", "make check", "plum", 3), true);
        }
        acp.receive(update(
            &session,
            child_command(CHILD, "a", "make check", "completed"),
        ))
        .unwrap();
        let step = acp
            .receive(reply(&turn, json!({"stopReason": "end_turn"})))
            .unwrap();
        let said = rows(&step.events)
            .iter()
            .any(|row| row == subagents::STEPS_MISSING);
        assert_eq!(said, !has_a_conversation);
    }
}

#[test]
fn a_reopened_conversation_shows_what_its_subagents_did() {
    let home = tempfile::tempdir().unwrap();
    let records = AgyRecords::new(home.path(), SESSION);
    records.spawn(3, "call_1", Some(CHILD));
    write(&records, 0, runs("a", "make check", "plum", 3), true);
    write(&records, 1, answers("All of it passes."), true);
    let mut acp = antigravity(home.path(), Some(SESSION));
    let initialize = acp.initialize().unwrap();
    let step = acp
        .receive(reply(only_write(&initialize), muse_initialize()))
        .unwrap();
    let load = only_write(&step).clone();
    acp.receive(update(
        SESSION,
        invoke("call_1", "Checker", "Check the changes", "completed"),
    ))
    .unwrap();
    let step = acp.receive(reply(&load, muse_new())).unwrap();
    assert_eq!(
        rows(&step.events),
        ["make check Succeeded", "All of it passes."]
    );
    assert!(
        listed(&step).iter().any(
            |(id, _, status, _)| *id == "tool:call_1" && *status == Some(ToolStatus::Succeeded)
        )
    );
}

/// Until the child that asks is known to be the call's, both are listed.
#[test]
fn a_subagent_listed_twice_is_read_for_one_listing() {
    let home = tempfile::tempdir().unwrap();
    let mut acp = antigravity(home.path(), None);
    let session = ready(&mut acp);
    let turn = prompt(&mut acp, "Have two subagents check the changes.");
    for (call, role) in [("call_1", "Checker"), ("call_2", "Reader")] {
        acp.receive(update(
            &session,
            invoke(call, role, "Check the changes", "completed"),
        ))
        .unwrap();
    }
    let records = AgyRecords::new(home.path(), &session);
    write(&records, 0, answers("I'll look first."), true);
    acp.receive(update(
        &session,
        child_command(CHILD, "a", "git log", "in_progress"),
    ))
    .unwrap();
    // Only now does the parent's conversation name its child.
    records.spawn(3, "call_1", Some(CHILD));
    records.record(CHILD, 3, "ALIVE");
    let under = |events: &[Event]| -> Vec<String> {
        let told = events.iter().filter_map(Event::subagent_items);
        told.map(|(id, _)| id.to_owned()).collect()
    };
    let at = acp.observation_deadline().unwrap();
    let step = acp.observe(at).unwrap();
    assert_eq!(under(&step.events), [CHILD]);

    write(&records, 1, answers("All of it passes."), true);
    let step = acp
        .receive(reply(&turn, json!({"stopReason": "end_turn"})))
        .unwrap();
    assert!(step.events.iter().any(|event| matches!(event,
        Event::SubagentMerged { from, into } if from == CHILD && into == "tool:call_1")));
    let read = step
        .events
        .iter()
        .filter(|event| matches!(event, Event::SubagentHistory { .. }))
        .cloned()
        .collect::<Vec<_>>();
    // Read on from where it was, for the call's listing.
    assert_eq!(under(&read), ["tool:call_1"]);
    assert_eq!(rows(&read), ["All of it passes."]);
}

#[test]
fn a_call_the_stream_told_in_part_ends_as_the_conversation_has_it() {
    let home = tempfile::tempdir().unwrap();
    let mut acp = antigravity(home.path(), None);
    let (session, _turn) = with_a_subagent(&mut acp);
    let records = AgyRecords::new(home.path(), &session);
    records.spawn(3, "call_1", Some(CHILD));
    acp.receive(update(
        &session,
        child_command(CHILD, "a", "git log", "in_progress"),
    ))
    .unwrap();
    write(&records, 0, runs("a", "git log", "plum", 3), true);
    let at = acp.observation_deadline().unwrap();
    let step = acp.observe(at).unwrap();
    assert_eq!(rows(&step.events), ["git log Succeeded"]);
    let output = |events: &[Event]| {
        let items = events.iter().filter_map(Event::subagent_items);
        let mut items = items.flat_map(|(_, items)| items);
        items.find_map(|item| match &item.content {
            ItemContent::Command { output, .. } => Some(output.clone()),
            _ => None,
        })
    };
    assert_eq!(output(&step.events).as_deref(), Some("plum"));
    // What the stream says of it later is no more than that.
    let step = acp
        .receive(update(
            &session,
            json!({"sessionUpdate": "tool_call_update", "toolCallId": format!("{CHILD}:a"),
                "status": "completed"}),
        ))
        .unwrap();
    assert_eq!(rows(&step.events), Vec::<String>::new());
}

#[test]
fn a_step_taken_back_leaves_the_transcript() {
    let home = tempfile::tempdir().unwrap();
    let mut acp = antigravity(home.path(), None);
    let (session, _turn) = with_a_subagent(&mut acp);
    let records = AgyRecords::new(home.path(), &session);
    records.spawn(3, "call_1", Some(CHILD));
    write(&records, 0, runs("a", "git log", "", 2), false);
    assert_eq!(looked(&mut acp), ["git log Running"]);
    records
        .conversation(CHILD)
        .execute("DELETE FROM steps WHERE idx = 0", [])
        .unwrap();
    write(&records, 1, answers("Nothing to look at."), true);
    let at = acp.observation_deadline().unwrap();
    let step = acp.observe(at).unwrap();
    let row = format!("tool:{CHILD}:a");
    assert!(step.events.iter().any(|event| matches!(event,
        Event::SubagentItemsRemoved { id, ids } if id == "tool:call_1" && *ids == [row.clone()])));
}

/// Opening a database whose provider is gone must not make files beside it.
#[test]
fn a_subagents_conversation_is_read_without_a_trace() {
    let home = tempfile::tempdir().unwrap();
    let records = AgyRecords::new(home.path(), SESSION);
    records.spawn(3, "call_1", Some(CHILD));
    write(&records, 0, answers("All of it passes."), true);
    let folder = home.path().join(".gemini/antigravity-cli/conversations");
    for id in [SESSION, CHILD] {
        let journal = records
            .conversation(id)
            .query_row("PRAGMA journal_mode=WAL", [], |row| row.get::<_, String>(0));
        assert_eq!(journal.unwrap(), "wal");
    }
    let files = || {
        let mut files: Vec<_> = std::fs::read_dir(&folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        files.sort();
        files
    };
    let before = files();
    assert_eq!(before.len(), 2);
    let mut acp = antigravity(home.path(), Some(SESSION));
    let initialize = acp.initialize().unwrap();
    let step = acp
        .receive(reply(only_write(&initialize), muse_initialize()))
        .unwrap();
    let load = only_write(&step).clone();
    acp.receive(update(
        SESSION,
        invoke("call_1", "Checker", "Check the changes", "completed"),
    ))
    .unwrap();
    let step = acp.receive(reply(&load, muse_new())).unwrap();
    assert_eq!(rows(&step.events), ["All of it passes."]);
    assert_eq!(files(), before);
}

/// Its conversation can have the end of a refused call before the stream.
#[test]
fn a_refused_call_ends_as_the_stream_says() {
    let home = tempfile::tempdir().unwrap();
    let mut acp = antigravity(home.path(), None);
    let (session, _turn) = with_a_subagent(&mut acp);
    let records = AgyRecords::new(home.path(), &session);
    records.spawn(3, "call_1", Some(CHILD));
    let asked = acp
        .receive(asks(
            &session,
            "approval",
            child_command(CHILD, "a", "make check", "pending"),
        ))
        .unwrap();
    acp.command(Command::Answer {
        request_id: request(&asked).id.clone(),
        action: "deny".into(),
        answers: Vec::new(),
    })
    .unwrap();
    write(&records, 0, runs("a", "make check", "", 7), true);
    looked(&mut acp);
    let step = acp
        .receive(update(
            &session,
            child_command(CHILD, "a", "make check", "failed"),
        ))
        .unwrap();
    assert_eq!(rows(&step.events), ["make check Failed"]);
}
