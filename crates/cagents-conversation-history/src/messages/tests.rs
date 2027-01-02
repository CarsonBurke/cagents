use super::*;
use crate::wire::Heard;
use serde_json::{Value, json};
use std::io::Write as _;

/// An account of `provider` at `home`, and the folder its transcripts are in.
fn account(home: &Path, provider: Provider) -> (chat::Launch, PathBuf) {
    std::fs::create_dir_all(home).unwrap();
    let account = crate::account::Account {
        provider,
        home: crate::account::AccountHome::Linked {
            key: uuid::Uuid::new_v4(),
            path: home.to_owned(),
        },
    };
    let mut launch = chat::fresh_session(
        provider,
        crate::model::TerminalId::new(),
        PathBuf::from("/"),
        &account,
    )
    .unwrap()
    .launch;
    if provider == Provider::Omp {
        launch.recipe.environment.insert(
            "PI_CODING_AGENT_DIR".into(),
            home.to_string_lossy().into_owned(),
        );
    }
    let folder =
        provider
            .session_root(&launch.recipe)
            .unwrap()
            .join(if provider == Provider::Claude {
                "projects/project"
            } else {
                "sessions/native"
            });
    std::fs::create_dir_all(&folder).unwrap();
    (launch, folder)
}

fn id(number: usize) -> String {
    format!("f0e49307-af96-4edd-b23f-{number:012}")
}

fn lines(records: &[Value]) -> String {
    records.iter().map(|record| format!("{record}\n")).collect()
}

fn asks(text: &str) -> Value {
    json!({"type":"user","sessionId":id(0),"cwd":"/work","message":{"content":text}})
}

fn answers(text: &str) -> Value {
    json!({"type":"assistant","sessionId":id(0),"cwd":"/work","message":{"content":[
        {"type":"thinking","thinking":"privately pondering"},{"type":"text","text":text}]}})
}

/// Reads everything `accounts` have, `length` bytes at a time.
fn read(store: &Path, accounts: &[chat::Launch], length: u64) -> usize {
    let cancel = AtomicBool::new(false);
    let mut store = Store::open(store).unwrap();
    let (left, _) = look_over(&mut store, accounts, &cancel).unwrap();
    for unread in &left {
        while read_on(&mut store, unread, length, &cancel).unwrap() == Reached::More {}
    }
    left.len()
}

fn heard(store: &Path, query: &str) -> Vec<Heard> {
    let deadline = Instant::now() + Duration::from_secs(600);
    let (heard, whole) = store::search(store, &Query::new(query), deadline).unwrap();
    assert!(whole);
    heard
}

/// What `heard` tells was said, and whether the person said it.
fn told(heard: &Heard) -> Vec<(bool, &str)> {
    let passages = heard.passages.iter();
    passages
        .map(|passage| (passage.by_reader, passage.text.as_str()))
        .collect()
}

fn found(store: &Path, query: &str) -> Vec<String> {
    heard(store, query)
        .into_iter()
        .map(|heard| heard.conversation)
        .collect()
}

#[test]
fn every_message_is_found_and_nothing_else_a_transcript_records() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("cache/messages.sqlite3");
    let (claude, folder) = account(&root.path().join("claude"), Provider::Claude);
    let mut records = vec![
        asks("Fix the token refresh race"),
        answers("It is in the retry path."),
    ];
    // Far more than the picker keeps of what was asked.
    records.extend((0..200).map(|number| asks(&format!("Look at case {number} in detail"))));
    records.extend([
        asks("Mind the marmalade clause"),
        answers("The Clementine branch had it."),
        asks("Thanks"),
        answers("Glad to help."),
    ]);
    let with = |mut record: Value, key: &str| {
        record[key] = json!(true);
        record
    };
    records.extend([
        with(asks("hidden-meta"), "isMeta"),
        with(asks("hidden-sidechain"), "isSidechain"),
        with(answers("hidden-sidechain"), "isSidechain"),
        with(asks("hidden-summary"), "isCompactSummary"),
        with(answers("hidden-error"), "isApiErrorMessage"),
        asks("<system-reminder>hidden-reminder</system-reminder>"),
        json!({"type":"user","sessionId":id(0),"cwd":"/work","message":{"content":[
            {"type":"tool_result","tool_use_id":"t","content":"hidden-output"}]}}),
    ]);
    std::fs::write(folder.join(format!("{}.jsonl", id(0))), lines(&records)).unwrap();

    let (codex, folder) = account(&root.path().join("codex"), Provider::Codex);
    let item = |kind: &str, text: &str| {
        json!({"type":"event_msg","payload":{"type":"item_completed","item":{
            "type":kind,"content":[{"type":"text","text":text}]}}})
    };
    let codex_records = |id: &str, source: Value| {
        lines(&[
            json!({"type":"session_meta","payload":{"id":id,"cwd":"/work","source":source}}),
            item("UserMessage", "Where does the marmalade go?"),
            item("AgentMessage", "On the toast."),
            json!({"type":"event_msg","payload":{"type":"task_complete","last_agent_message":"hidden-repeat"}}),
        ])
    };
    std::fs::write(folder.join("a.jsonl"), codex_records(&id(1), json!("cli"))).unwrap();
    // A subagent's rollout repeats its parent's messages.
    std::fs::write(
        folder.join("b.jsonl"),
        codex_records(&id(2), json!({"subagent":"review"})),
    )
    .unwrap();

    let (omp, folder) = account(&root.path().join("omp"), Provider::Omp);
    std::fs::write(
        folder.join("a.jsonl"),
        lines(&[
            json!({"type":"session","id":id(3),"cwd":"/work"}),
            json!({"type":"message","message":{"role":"user","content":"Sort the oranges"}}),
            json!({"type":"message","message":{"role":"assistant","content":[
                {"type":"text","text":"Sorted by marmalade yield."}]}}),
        ]),
    )
    .unwrap();

    assert_eq!(read(&store, &[claude, codex, omp], STRETCH), 4);
    let mut all = found(&store, "MARMALADE");
    all.sort();
    assert_eq!(all, [id(0), id(1), id(3)]);
    assert_eq!(found(&store, "clementine"), [id(0)]);
    assert_eq!(found(&store, "toast"), [id(1)]);
    assert_eq!(found(&store, "oranges"), [id(3)]);
    assert!(found(&store, "hidden").is_empty());
    assert!(found(&store, "pondering").is_empty());
    assert!(heard(&store, "  ").is_empty());

    let clause = &heard(&store, "marmalade  clause")[0];
    assert_eq!(clause.provider, Provider::Claude);
    assert!(clause.whole && clause.together);
    assert_eq!(told(clause), [(true, "Mind the marmalade clause")]);
    assert_eq!(clause.words, 0b11);
}

/// Words can be spread over a conversation: it says which it has, and the
/// message with most of them is the one shown.
#[test]
fn a_conversation_says_which_words_were_said_in_it_and_the_closest_ranks_first() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("messages.sqlite3");
    let (claude, folder) = account(&root.path().join("claude"), Provider::Claude);
    let chats: [&[Value]; 5] = [
        &[asks("the invoice"), answers("no more to say")],
        &[
            asks("an invoice"),
            answers("its rounding of invoice totals"),
        ],
        &[asks("so much text\nabout invoice\n  rounding"), asks("bye")],
        &[asks("nothing of the kind")],
        // The latest, but each word is in a message of its own.
        &[asks("an invoice"), answers("some rounding")],
    ];
    for (number, records) in chats.iter().enumerate() {
        let path = folder.join(format!("{}.jsonl", id(number)));
        std::fs::write(path, lines(records)).unwrap();
    }
    read(&store, &[claude], STRETCH);
    let heard = heard(&store, "Invoice rounding");
    let said: Vec<_> = heard
        .iter()
        .map(|heard| {
            let as_typed = (heard.whole, heard.together);
            (heard.conversation.as_str(), heard.words, as_typed)
        })
        .collect();
    assert_eq!(
        said,
        [
            (id(2).as_str(), 0b11, (true, true)),
            (id(1).as_str(), 0b11, (false, true)),
            (id(4).as_str(), 0b11, (false, false)),
            (id(0).as_str(), 0b01, (false, false)),
        ]
    );
    assert_eq!(
        told(&heard[0]),
        [(true, "so much text about invoice rounding")]
    );
    // The latest message with both words says enough of each.
    assert_eq!(told(&heard[1]), [(false, "its rounding of invoice totals")]);
    assert_eq!(
        told(&heard[2]),
        [(true, "an invoice"), (false, "some rounding")]
    );
    assert_eq!(told(&heard[3]), [(true, "the invoice")]);
}

/// A title may have one of the words already, so each is told on its own.
#[test]
fn words_said_apart_are_each_told_with_who_said_them() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("messages.sqlite3");
    let (claude, folder) = account(&root.path().join("claude"), Provider::Claude);
    std::fs::write(
        folder.join(format!("{}.jsonl", id(0))),
        lines(&[
            asks("send an invoice"),
            answers("the rounding is off"),
            asks("invoice them again"),
        ]),
    )
    .unwrap();
    read(&store, &[claude], STRETCH);
    let [heard] = heard(&store, "invoice rounding missing")
        .try_into()
        .unwrap();
    assert_eq!((heard.words, heard.whole), (0b011, false));
    assert_eq!(
        told(&heard),
        [(true, "invoice them again"), (false, "the rounding is off")]
    );
}

#[test]
fn a_match_deep_in_a_long_message_is_shown_with_the_words_around_it() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("messages.sqlite3");
    let (claude, folder) = account(&root.path().join("claude"), Provider::Claude);
    let long = format!(
        "{}a remarkable préalable needle here {}",
        "é filler ".repeat(12_000),
        "tail ".repeat(5_000)
    );
    std::fs::write(
        folder.join(format!("{}.jsonl", id(0))),
        lines(&[asks("Start"), answers(&long)]),
    )
    .unwrap();
    read(&store, &[claude], STRETCH);
    let [heard] = heard(&store, "needle").try_into().unwrap();
    let passage = &heard.passages[0].text;
    assert!(passage.starts_with('…') && passage.ends_with('…'));
    assert!(passage.contains("remarkable préalable needle here tail"));
    assert!(passage.chars().count() < 250);
}

/// Reading stops and goes on between any two records without repeating or
/// leaving out a message, and then reads only what is added.
#[test]
fn a_transcript_is_read_in_stretches_then_only_as_it_grows() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("messages.sqlite3");
    let (claude, folder) = account(&root.path().join("claude"), Provider::Claude);
    let path = folder.join(format!("{}.jsonl", id(0)));
    let records: Vec<_> = (0..60).map(|n| asks(&format!("message-{n:03}"))).collect();
    std::fs::write(&path, lines(&records)).unwrap();
    let kept = || -> i64 {
        rusqlite::Connection::open(&store)
            .unwrap()
            .query_row("SELECT count(*) FROM messages", [], |row| row.get(0))
            .unwrap()
    };
    let accounts = [claude];
    assert_eq!(read(&store, &accounts, 300), 1);
    assert_eq!(kept(), 60);
    assert_eq!(read(&store, &accounts, 300), 0, "nothing changed");

    let mut file = std::fs::File::options().append(true).open(&path).unwrap();
    // The last record is still being written.
    let added = lines(&[asks("message-060"), asks("message-061")]);
    let (whole, rest) = added.split_at(added.len() - 9);
    file.write_all(whole.as_bytes()).unwrap();
    assert_eq!(read(&store, &accounts, 300), 1);
    assert_eq!(kept(), 61);
    file.write_all(rest.as_bytes()).unwrap();
    assert_eq!(read(&store, &accounts, 300), 1);
    assert_eq!(kept(), 62);
    assert_eq!(found(&store, "message-061"), [id(0)]);

    // Rewritten in place, it says only what it says now.
    std::fs::write(&path, lines(&[asks("rewritten")])).unwrap();
    assert_eq!(read(&store, &accounts, 300), 1);
    assert_eq!(kept(), 1);
    assert!(found(&store, "message").is_empty());
}

/// An editor puts another file in its place or writes over it, and what it
/// then holds can be as long and end alike.
#[test]
fn a_transcript_edited_near_its_start_says_only_what_it_says_now() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("messages.sqlite3");
    let (claude, folder) = account(&root.path().join("claude"), Provider::Claude);
    let path = folder.join(format!("{}.jsonl", id(0)));
    let text = |first: &str| lines(&[asks(first), asks(&"the same ending ".repeat(50))]);
    std::fs::write(&path, text("secret-plan")).unwrap();
    let accounts = [claude];
    read(&store, &accounts, STRETCH);
    assert_eq!(found(&store, "secret-plan"), [id(0)]);

    let edited = folder.join("edited");
    std::fs::write(&edited, text("public-plan")).unwrap();
    std::fs::rename(&edited, &path).unwrap();
    assert_eq!(read(&store, &accounts, STRETCH), 1);
    assert!(found(&store, "secret-plan").is_empty());
    assert_eq!(found(&store, "public-plan"), [id(0)]);
    assert!(!holds(&store, "secret-plan"));

    std::fs::write(&path, text("dinner-plan")).unwrap();
    // Not within the same tick of the clock, however fast this runs.
    let later = std::time::SystemTime::now() + Duration::from_secs(1);
    let file = std::fs::File::options().write(true).open(&path).unwrap();
    file.set_modified(later).unwrap();
    assert_eq!(read(&store, &accounts, STRETCH), 1);
    assert!(found(&store, "public-plan").is_empty());
    assert_eq!(found(&store, "dinner-plan"), [id(0)]);
    assert!(!holds(&store, "public-plan"));
}

/// Reading can stop just where a transcript ends, and is then done with it.
#[test]
fn a_stretch_that_stops_at_the_end_is_the_last() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("messages.sqlite3");
    let (claude, folder) = account(&root.path().join("claude"), Provider::Claude);
    let path = folder.join(format!("{}.jsonl", id(0)));
    std::fs::write(&path, lines(&[asks("one"), asks("two")])).unwrap();
    let accounts = [claude];
    // Each record is a stretch of its own.
    assert_eq!(read(&store, &accounts, 1), 1);
    assert_eq!(read(&store, &accounts, 1), 0);
    assert_eq!(heard(&store, "two").len(), 1);
}

/// A Codex rollout in which the person set `goal`, too long for the note
/// about it, so that its words are in the record after.
fn sets_long_goal(goal: &str) -> String {
    lines(&[
        json!({"type":"session_meta","payload":{"id":id(0),"cwd":"/work","source":"cli"}}),
        json!({"type":"response_item","payload":{"type":"message","role":"user","content":[
            {"type":"input_text","text":"<codex_internal_context source=\"user_goal\">\nUser set the goal: [objective omitted; exceeds the evidence limit].\n</codex_internal_context>"}]}}),
        json!({"type":"event_msg","payload":{"type":"thread_goal_updated","goal":{
            "objective":format!("{goal} {}", "and more ".repeat(100))}}}),
    ])
}

#[test]
fn a_long_goal_is_found_when_reading_stops_before_its_words() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("messages.sqlite3");
    let (codex, folder) = account(&root.path().join("codex"), Provider::Codex);
    std::fs::write(folder.join("a.jsonl"), sets_long_goal("Sort marmalade")).unwrap();
    // Each record is a stretch of its own.
    assert_eq!(read(&store, &[codex], 1), 1);
    let [heard] = heard(&store, "marmalade").try_into().unwrap();
    assert!(heard.passages[0].by_reader);
}

#[test]
fn a_store_from_before_goals_were_read_is_made_again() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("messages.sqlite3");
    let (codex, folder) = account(&root.path().join("codex"), Provider::Codex);
    std::fs::write(folder.join("a.jsonl"), sets_long_goal("Sort marmalade")).unwrap();
    let accounts = [codex];
    read(&store, &accounts, STRETCH);
    // It had read the transcript to its end and heard nothing.
    rusqlite::Connection::open(&store)
        .unwrap()
        .execute_batch("DELETE FROM messages; PRAGMA user_version=1;")
        .unwrap();
    assert_eq!(read(&store, &accounts, STRETCH), 1);
    assert_eq!(found(&store, "marmalade"), [id(0)]);
    assert_eq!(read(&store, &accounts, STRETCH), 0);
}

/// A long history takes many minutes to read, and what is read of a transcript
/// is what it says when its turn comes.
#[test]
fn a_transcript_replaced_while_it_waits_to_be_read_is_read_once() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("messages.sqlite3");
    let (claude, folder) = account(&root.path().join("claude"), Provider::Claude);
    let path = folder.join(format!("{}.jsonl", id(0)));
    std::fs::write(&path, lines(&[asks("one"), asks("two")])).unwrap();
    let cancel = AtomicBool::new(false);
    let accounts = [claude];
    let mut open = Store::open(&store).unwrap();
    let (left, _) = look_over(&mut open, &accounts, &cancel).unwrap();
    let other = folder.join("other");
    let records: Vec<_> = (0..4).map(|n| asks(&format!("message-{n}"))).collect();
    std::fs::write(&other, lines(&records)).unwrap();
    std::fs::rename(&other, &path).unwrap();
    let reached: Vec<_> = (0..4)
        .map(|_| read_on(&mut open, &left[0], 1, &cancel).unwrap())
        .collect();
    assert_eq!(
        reached,
        [Reached::More, Reached::More, Reached::More, Reached::End]
    );
    assert_eq!(found(&store, "message-0"), [id(0)]);
    assert_eq!(found(&store, "message-3"), [id(0)]);
    assert_eq!(read(&store, &accounts, 1), 0);
}

/// An update can tell the versions of a file apart by something else, which
/// changes every stamp and nothing that was said.
#[test]
fn a_transcript_that_was_not_written_to_is_not_read_again() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("messages.sqlite3");
    let (claude, folder) = account(&root.path().join("claude"), Provider::Claude);
    let path = folder.join(format!("{}.jsonl", id(0)));
    std::fs::write(&path, lines(&[asks("marmalade")])).unwrap();
    let accounts = [claude];
    read(&store, &accounts, STRETCH);
    let db = rusqlite::Connection::open(&store).unwrap();
    db.execute_batch("UPDATE transcripts SET stamp = x'00'; UPDATE messages SET id = 7;")
        .unwrap();
    assert_eq!(read(&store, &accounts, STRETCH), 1);
    let kept: i64 = db
        .query_row("SELECT min(id) FROM messages", [], |row| row.get(0))
        .unwrap();
    assert_eq!(kept, 7, "it is the same row");
    assert_eq!(read(&store, &accounts, STRETCH), 0);
}

/// Whether `text` is anywhere in the file at `store`, or beside it.
fn holds(store: &Path, text: &str) -> bool {
    ["", "-wal"].into_iter().any(|suffix| {
        let mut name = store.as_os_str().to_owned();
        name.push(suffix);
        std::fs::read(name).is_ok_and(|kept| memchr::memmem::find(&kept, text.as_bytes()).is_some())
    })
}

#[test]
fn a_deleted_conversation_is_forgotten_but_not_one_out_of_reach() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("messages.sqlite3");
    let (claude, folder) = account(&root.path().join("claude"), Provider::Claude);
    let write = |number: usize| {
        let path = folder.join(format!("{}.jsonl", id(number)));
        std::fs::write(&path, lines(&[asks("secret-plan")])).unwrap();
        path
    };
    let paths = [write(0), write(1), write(2)];
    let accounts = [claude];
    read(&store, &accounts, STRETCH);
    assert_eq!(found(&store, "secret-plan").len(), 3);

    std::fs::remove_file(&paths[0]).unwrap();
    read(&store, &accounts, STRETCH);
    assert_eq!(found(&store, "secret-plan").len(), 2);

    // Its account was set aside, but it is there.
    read(&store, &[], STRETCH);
    assert_eq!(found(&store, "secret-plan").len(), 2);

    // What is left of the way to one on a disk that isn't mounted is on
    // another file system than it was.
    rusqlite::Connection::open(&store)
        .unwrap()
        .execute("UPDATE transcripts SET device = device + 1", [])
        .unwrap();
    let away = root.path().join("away");
    std::fs::rename(root.path().join("claude"), &away).unwrap();
    read(&store, &accounts, STRETCH);
    assert_eq!(found(&store, "secret-plan").len(), 2);
    std::fs::rename(&away, root.path().join("claude")).unwrap();

    // One still there tells the number its file system has now, and isn't
    // read again for it.
    std::fs::remove_file(&paths[1]).unwrap();
    assert_eq!(read(&store, &accounts, STRETCH), 0);
    assert_eq!(found(&store, "secret-plan"), [id(2)]);

    // That number is kept, so all of the history can go at once.
    std::fs::remove_dir_all(root.path().join("claude")).unwrap();
    read(&store, &accounts, STRETCH);
    assert!(found(&store, "secret-plan").is_empty());
    assert!(!holds(&store, "secret-plan"));
}

#[test]
fn a_store_that_cannot_be_used_is_made_again_for_this_user_alone() {
    use std::os::unix::fs::PermissionsExt as _;
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("cache/messages.sqlite3");
    let (claude, folder) = account(&root.path().join("claude"), Provider::Claude);
    std::fs::write(
        folder.join(format!("{}.jsonl", id(0))),
        lines(&[asks("marmalade")]),
    )
    .unwrap();
    let accounts = [claude];
    assert!(heard(&store, "marmalade").is_empty(), "before any was kept");
    read(&store, &accounts, STRETCH);
    let mode = std::fs::metadata(&store).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);

    rusqlite::Connection::open(&store)
        .unwrap()
        .execute_batch("PRAGMA user_version=99")
        .unwrap();
    assert!(heard(&store, "marmalade").is_empty());
    assert_eq!(read(&store, &accounts, STRETCH), 1);
    assert_eq!(found(&store, "marmalade"), [id(0)]);

    std::fs::write(&store, "not a database ".repeat(4_096)).unwrap();
    assert_eq!(read(&store, &accounts, STRETCH), 1);
    assert_eq!(found(&store, "marmalade"), [id(0)]);
}

#[test]
fn a_search_says_whether_everything_was_looked_through() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("messages.sqlite3");
    let (claude, folder) = account(&root.path().join("claude"), Provider::Claude);
    for number in 0..3 {
        let path = folder.join(format!("{}.jsonl", id(number)));
        std::fs::write(path, lines(&[asks("marmalade")])).unwrap();
    }
    let keeper = Keeper::new(Status {
        due: Some(vec![claude]),
        running: true,
        ..Status::new()
    });
    let search = |time| keeper.search(&store, &Query::new("marmalade"), time);
    let long = Duration::from_secs(600);
    let before = search(long).unwrap();
    assert!(before.reading && before.heard.is_empty());
    keeper.run(&store);
    let after = search(long).unwrap();
    assert_eq!((after.read, after.total, after.heard.len()), (3, 3, 3));
    assert!(!after.reading && !after.failed);

    // Out of time, it says that it didn't look through everything.
    assert!(search(Duration::ZERO).unwrap().failed);
    assert!(!search(long).unwrap().failed);

    // What was kept is still searched when reading on fails.
    keeper.failed(&Trouble::Other("no accounts".into()));
    let failed = search(long).unwrap();
    assert_eq!(failed.heard.len(), 3);
    assert!(failed.failed && !failed.reading);
}

/// Damage can lie past what opening the file reads.
#[test]
fn a_store_found_damaged_while_searching_is_made_again() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("messages.sqlite3");
    let (claude, folder) = account(&root.path().join("claude"), Provider::Claude);
    let records: Vec<_> = (0..40).map(|_| asks(&"marmalade ".repeat(500))).collect();
    let path = folder.join(format!("{}.jsonl", id(0)));
    std::fs::write(path, lines(&records)).unwrap();
    let accounts = [claude];
    read(&store, &accounts, STRETCH);
    let mut bytes = std::fs::read(&store).unwrap();
    bytes[16_384..].fill(0xff);
    std::fs::write(&store, bytes).unwrap();

    let keeper = Keeper::new(Status::new());
    let search = || {
        let time = Duration::from_secs(600);
        keeper.search(&store, &Query::new("marmalade"), time)
    };
    assert!(matches!(search(), Err(Trouble::Damaged(_))));
    {
        let mut status = keeper.status();
        // Nothing keeps the next search from having it made again.
        assert!(status.damaged && status.failed.is_none());
        status.due = Some(accounts.to_vec());
        status.running = true;
    }
    keeper.run(&store);
    let mended = search().unwrap();
    assert_eq!(mended.heard.len(), 1);
    assert!(!mended.failed && !keeper.status().damaged);
}

/// Text that was garbled where it lies leaves the file itself in order.
#[test]
fn a_store_with_garbled_text_is_damaged() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("messages.sqlite3");
    let (claude, folder) = account(&root.path().join("claude"), Provider::Claude);
    let path = folder.join(format!("{}.jsonl", id(0)));
    std::fs::write(path, lines(&[asks("marmalade")])).unwrap();
    read(&store, &[claude], STRETCH);
    rusqlite::Connection::open(&store)
        .unwrap()
        .execute_batch("UPDATE messages SET text = CAST(x'6dff' AS TEXT)")
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(600);
    let searched = store::search(&store, &Query::new("marmalade"), deadline);
    assert!(matches!(searched, Err(Trouble::Damaged(_))));
}

#[test]
fn fts5_trigram_search_matches_full_scan_and_handles_fallbacks() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("messages.sqlite3");
    let (claude, folder) = account(&root.path().join("claude"), Provider::Claude);
    let chats: [&[Value]; 4] = [
        &[
            asks("Check the \"quoted\" secret-plan for marmalade"),
            answers("Rounding invoice totals with a 2-letter io hint"),
        ],
        &[
            asks("Another invoice\n  rounding check"),
            answers("Unrelated filler text"),
        ],
        &[
            asks("Contains préalable accented word"),
            answers("Also uppercase PRÉALABLE later"),
        ],
        &[asks("Completely unrelated conversation")],
    ];
    for (number, records) in chats.iter().enumerate() {
        let path = folder.join(format!("{}.jsonl", id(number)));
        std::fs::write(path, lines(records)).unwrap();
    }
    read(&store, &[claude], STRETCH);

    let deadline = Instant::now() + Duration::from_secs(600);
    for query in [
        "marmalade",
        "RMALA",
        "secret-plan",
        "\"quoted\"",
        "invoice rounding",
        "io",
        "a invoice",
        "PRÉALABLE",
        "préalable",
        "nonexistent",
    ] {
        let parsed = Query::new(query);
        let (indexed, indexed_whole) = store::search(&store, &parsed, deadline).unwrap();
        let (scanned, scanned_whole) = store::search_full_scan(&store, &parsed, deadline).unwrap();
        assert_eq!(indexed_whole, scanned_whole, "query={query:?}");
        assert_eq!(indexed, scanned, "query={query:?}");
    }
}

#[test]
fn batched_transcript_and_passage_loading_matches_full_scan_and_wipes_rewrites() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("messages.sqlite3");
    let (claude, folder) = account(&root.path().join("claude"), Provider::Claude);
    let mut paths = Vec::new();
    for number in 0..15 {
        let path = folder.join(format!("{}.jsonl", id(number)));
        let records = match number % 4 {
            0 => vec![
                asks(&format!("alpha beta together in chat {number}")),
                answers("ordinary reply"),
            ],
            1 => vec![
                asks(&format!("first alpha secret-{number:02}-token")),
                answers("second beta across turns"),
            ],
            2 => vec![asks(&format!("only alpha appears in chat {number}"))],
            _ => vec![asks("completely unrelated conversation")],
        };
        std::fs::write(&path, lines(&records)).unwrap();
        paths.push(path);
    }
    let accounts = [claude];
    assert_eq!(read(&store, &accounts, STRETCH), 15);

    let deadline = Instant::now() + Duration::from_secs(600);
    for query in ["alpha beta", "alpha", "beta", "secret-05-token"] {
        let parsed = Query::new(query);
        let (indexed, indexed_whole) = store::search(&store, &parsed, deadline).unwrap();
        let (scanned, scanned_whole) = store::search_full_scan(&store, &parsed, deadline).unwrap();
        assert_eq!(indexed_whole, scanned_whole, "query={query:?}");
        assert_eq!(indexed, scanned, "query={query:?}");
    }

    // Rewrite multiple transcripts in one Store session (exercising repeated
    // `stretch.anew` incremental FTS5 merges + deferred optimize on drop) and
    // confirm every replaced secret is purged from both `.sqlite3` and `-wal`.
    let later = std::time::SystemTime::now() + Duration::from_secs(2);
    for idx in [1_usize, 5, 9] {
        let path = &paths[idx];
        std::fs::write(path, lines(&[asks("sanitized replacement content")])).unwrap();
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(later)
            .unwrap();
    }
    assert_eq!(read(&store, &accounts, STRETCH), 3);
    for secret in ["secret-01-token", "secret-05-token", "secret-09-token"] {
        assert!(found(&store, secret).is_empty(), "still indexed: {secret}");
        assert!(!holds(&store, secret), "still on disk: {secret}");
    }
    assert_eq!(found(&store, "sanitized replacement").len(), 3);
}

/// Reading what is left can take minutes more, so what a transcript no longer
/// says doesn't wait for that.
#[test]
fn a_rewritten_transcript_is_erased_when_it_is_read_and_not_with_the_last_one() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("messages.sqlite3");
    let (claude, folder) = account(&root.path().join("claude"), Provider::Claude);
    let write = |number: usize, said: &str| {
        let path = folder.join(format!("{}.jsonl", id(number)));
        std::fs::write(&path, lines(&[asks(said), answers("reply")])).unwrap();
    };
    for number in 0..3 {
        write(number, &format!("quokka-{number}-secret"));
    }
    let accounts = [claude];
    assert_eq!(read(&store, &accounts, STRETCH), 3);
    for number in 0..3 {
        write(number, &format!("the sanitized words of {number}"));
    }

    let cancel = AtomicBool::new(false);
    let mut open = Store::open(&store).unwrap();
    let (left, _) = look_over(&mut open, &accounts, &cancel).unwrap();
    assert_eq!(left.len(), 3);
    let kept = || (0..3).filter(|number| holds(&store, &format!("quokka-{number}-secret")));
    for read in 1..=3 {
        assert_eq!(
            read_on(&mut open, &left[read - 1], STRETCH, &cancel).unwrap(),
            Reached::End
        );
        assert_eq!(kept().count(), 3 - read);
        if read == 1 {
            // Its trigrams went too, as nothing was written anew before.
            let marker: i32 = rusqlite::Connection::open(&store)
                .unwrap()
                .query_row("PRAGMA application_id", [], |row| row.get(0))
                .unwrap();
            assert_eq!(marker, 0);
        }
    }
}

#[test]
fn crash_before_wipe_rest_persists_fts_optimize_marker_until_next_open() {
    let root = tempfile::tempdir().unwrap();
    let store_path = root.path().join("messages.sqlite3");
    let (claude, folder) = account(&root.path().join("claude"), Provider::Claude);
    let path = folder.join(format!("{}.jsonl", id(0)));
    std::fs::write(
        &path,
        lines(&[asks("crash-durable-secret-token"), answers("reply")]),
    )
    .unwrap();
    let accounts = [claude];
    assert_eq!(read(&store_path, &accounts, STRETCH), 1);
    assert_eq!(found(&store_path, "crash-durable-secret-token"), [id(0)]);

    // Rewrite the transcript in place and read the first stretch of it, then
    // simulate a crash before its end is reached via `simulate_crash`.
    let later = std::time::SystemTime::now() + Duration::from_secs(2);
    std::fs::write(
        &path,
        lines(&[asks("replaced after crash"), answers("reply")]),
    )
    .unwrap();
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(later)
        .unwrap();
    let cancel = AtomicBool::new(false);
    {
        let mut open = Store::open(&store_path).unwrap();
        let (left, _) = look_over(&mut open, &accounts, &cancel).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(
            read_on(&mut open, &left[0], 1, &cancel).unwrap(),
            Reached::More
        );
        // `application_id` must be non-zero on disk before `wipe_rest` runs.
        let marker: i32 = rusqlite::Connection::open(&store_path)
            .unwrap()
            .query_row("PRAGMA application_id", [], |row| row.get(0))
            .unwrap();
        assert_ne!(marker, 0, "pending FTS optimize marker must be persisted");
        // Simulate abrupt process exit skipping `wipe_rest` without leaking the FD.
        open.simulate_crash();
    }

    // Reopening the store picks up the persisted marker; `wipe_rest` runs
    // full FTS5 optimize, clears `application_id`, and truncates the WAL so
    // the deleted secret is erased from disk.
    let mut reopened = Store::open(&store_path).unwrap();
    reopened.wipe_rest().unwrap();
    drop(reopened);

    let marker_after: i32 = rusqlite::Connection::open(&store_path)
        .unwrap()
        .query_row("PRAGMA application_id", [], |row| row.get(0))
        .unwrap();
    assert_eq!(marker_after, 0);
    assert!(found(&store_path, "crash-durable-secret-token").is_empty());
    assert!(!holds(&store_path, "crash-durable-secret-token"));
    assert_eq!(found(&store_path, "replaced after crash"), [id(0)]);
}

#[test]
#[ignore = "measurement benchmark for FTS5 trigram vs full-table scan across 2,000 conversations"]
fn measure_fts5_vs_full_scan_two_thousand_conversations() {
    const CONVERSATIONS: usize = 2_000;
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let store = root.path().join("messages.sqlite3");
    let (claude, folder) = account(&root.path().join("claude"), Provider::Claude);
    let words = [
        "invoice",
        "rounding",
        "window",
        "opens",
        "store",
        "reads",
        "branch",
        "again",
        "tests",
        "conversation",
        "worktree",
        "daemon",
        "terminal",
        "session",
        "snapshot",
        "protocol",
    ];
    let said = |seed: usize, length: usize| -> String {
        (0..length)
            .map(|word| words[(seed * 31 + word * word * 7 + word) % words.len()])
            .collect::<Vec<_>>()
            .join(" ")
    };
    for number in 0..CONVERSATIONS {
        let turns = 4 + number % 6;
        let mut text = String::new();
        for turn in 0..turns {
            text += &lines(&[
                asks(&said(number + turn, 40)),
                answers(&said(number * 3 + turn, 120)),
            ]);
        }
        if number % 500 == 17 {
            text += &lines(&[asks("the rare_needle_token nobody else mentions")]);
        }
        if number % 200 == 5 {
            text += &lines(&[answers("authentication middleware retry backoff")]);
        }
        std::fs::write(folder.join(format!("{}.jsonl", id(number))), text).unwrap();
    }
    let began = Instant::now();
    assert_eq!(read(&store, &[claude], STRETCH), CONVERSATIONS);
    let index_ms = began.elapsed().as_secs_f64() * 1000.0;
    let size_mb = std::fs::metadata(&store).unwrap().len() as f64 / (1024.0 * 1024.0);
    let deadline = Instant::now() + Duration::from_secs(600);
    eprintln!("indexed {CONVERSATIONS} conversations in {index_ms:.1}ms (store={size_mb:.1} MiB)");
    for query in [
        "rare_needle_token",
        "authentication backoff",
        "zebra_absent",
        "invoice rounding",
        "io",
    ] {
        let parsed = Query::new(query);
        let mut full_times = Vec::new();
        let mut fts_times = Vec::new();
        let mut full_hits = 0;
        let mut fts_hits = 0;
        for _ in 0..5 {
            let t0 = Instant::now();
            let (full, _) = store::search_full_scan(&store, &parsed, deadline).unwrap();
            full_times.push(t0.elapsed().as_secs_f64() * 1000.0);
            full_hits = full.len();

            let t1 = Instant::now();
            let (fts, _) = store::search(&store, &parsed, deadline).unwrap();
            fts_times.push(t1.elapsed().as_secs_f64() * 1000.0);
            fts_hits = fts.len();
            assert_eq!(fts, full, "parity mismatch for {query:?}");
        }
        full_times.sort_by(f64::total_cmp);
        fts_times.sort_by(f64::total_cmp);
        let full_med = full_times[2];
        let fts_med = fts_times[2];
        eprintln!(
            "query={query:?}: hits={fts_hits} (parity={full_hits}) | full_scan={full_med:.2}ms | fts5={fts_med:.2}ms ({:.1}x)",
            full_med / fts_med
        );
    }
}

/// What a long history costs to read and to search. Run it alone, optimized:
/// `--ignored --exact --nocapture`.
#[test]
#[ignore = "writes and reads about a gigabyte"]
fn measure_a_history_of_twenty_thousand_conversations() {
    const CONVERSATIONS: usize = 20_000;
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let store = root.path().join("messages.sqlite3");
    let (claude, folder) = account(&root.path().join("claude"), Provider::Claude);
    let words = [
        "invoice",
        "rounding",
        "the",
        "a",
        "window",
        "opens",
        "when",
        "store",
        "reads",
        "branch",
        "again",
        "of",
        "and",
        "tests",
        "for",
        "each",
        "conversation",
        "in",
    ];
    let said = |seed: usize, length: usize| -> String {
        (0..length)
            .map(|word| words[(seed * 31 + word * word * 7 + word) % words.len()])
            .collect::<Vec<_>>()
            .join(" ")
    };
    let output = "x".repeat(4_000);
    let mut bytes = 0;
    let conversation = |number: usize, turns: usize| {
        let mut text = String::new();
        for turn in 0..turns {
            text += &lines(&[
                asks(&said(number + turn, 40)),
                json!({"type":"user","sessionId":id(0),"cwd":"/work","message":{"content":[
                    {"type":"tool_result","tool_use_id":"t","content":output}]}}),
                answers(&said(number * 3 + turn, 160)),
            ]);
        }
        if number % 5_000 == 17 {
            text += &lines(&[asks("the needle nobody else mentions")]);
        }
        text
    };
    for number in 0..CONVERSATIONS {
        // Most are short, and one is very long.
        let turns = if number == 0 { 40_000 } else { 1 + number % 8 };
        let text = conversation(number, turns);
        bytes += text.len();
        std::fs::write(folder.join(format!("{}.jsonl", id(number))), text).unwrap();
    }
    let accounts = [claude];
    let began = Instant::now();
    assert_eq!(read(&store, &accounts, STRETCH), CONVERSATIONS);
    println!("{} MB read in {:?}", bytes >> 20, began.elapsed());
    let began = Instant::now();
    assert_eq!(read(&store, &accounts, STRETCH), 0);
    println!("looked over again in {:?}", began.elapsed());
    let size = std::fs::metadata(&store).unwrap().len();
    println!("store {} MB", size >> 20);
    for query in ["needle", "invoice", "invoice rounding", "zebra", "a"] {
        let mut took: Vec<_> = (0..5)
            .map(|_| {
                let began = Instant::now();
                let heard = heard(&store, query).len();
                (began.elapsed(), heard)
            })
            .collect();
        took.sort();
        println!("{query:?}: {} chats in {:?}", took[2].1, took[2].0);
    }
}
