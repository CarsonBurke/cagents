//! Chats whose agent ended, read on from generated conversations.
use super::*;
use crate::{agent::Provider, model::TerminalId, terminal_ipc::ServerResponse};
use std::fmt::Write as _;

const SESSION: &str = "12345678-1234-4234-8234-123456789abc";
const THREAD: &str = "01a1b0ba-e200-7000-8000-000000000002";

struct Saved {
    root: tempfile::TempDir,
    source: chat::Session,
    file: PathBuf,
}

impl Saved {
    fn new(provider: Provider, records: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let mut source = fixture_source();
        source.launch.provider = provider;
        let recipe = &mut source.launch.recipe;
        recipe.working_directory = root.path().join("project");
        for (name, folder) in [
            ("HOME", ""),
            ("CLAUDE_CONFIG_DIR", "claude"),
            ("CODEX_HOME", "codex"),
        ] {
            let folder = root.path().join(folder);
            recipe
                .environment
                .insert(name.into(), folder.to_str().unwrap().into());
        }
        let file = if provider == Provider::Codex {
            source.launch.session_id = Some(THREAD.into());
            root.path()
                .join("codex/sessions/2026/11/06")
                .join(format!("rollout-2026-11-06T12-00-00-{THREAD}.jsonl"))
        } else {
            source.launch.session_id = Some(SESSION.into());
            let project = recipe
                .working_directory
                .to_str()
                .unwrap()
                .replace(|c: char| !c.is_ascii_alphanumeric(), "-");
            root.path()
                .join("claude/projects")
                .join(project)
                .join(format!("{SESSION}.jsonl"))
        };
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, records).unwrap();
        Self { root, source, file }
    }
    /// The conversation as an agent that has read `pages` of it back shows it.
    fn agent(&self, pages: usize) -> Store {
        let (spec, mut adapter) =
            chat::protocol::create_saved_pages(&self.source.launch, None).unwrap();
        let mut initial = adapter.initialize_for_start().unwrap();
        let mut store = preflight_for_start(&spec, &mut initial).unwrap();
        for _ in 1..pages {
            if !store.has_provider_earlier() {
                break;
            }
            for event in adapter.command(Command::LoadEarlier).unwrap().events {
                store.apply(event).unwrap();
            }
        }
        store
    }
    fn all(&self) -> Vec<String> {
        let mut store = self.agent(usize::MAX);
        let mut all = ids(&at(&mut store, 0));
        while all.len() < store.len() as usize {
            let next = ids(&at(&mut store, all.len() as u64));
            let from = next.iter().position(|id| id == all.last().unwrap());
            all.extend_from_slice(&next[from.map_or(0, |at| at + 1)..]);
        }
        all
    }
    /// The chat after its agent ended with `last` shown.
    fn ended(&self, last: Snapshot, newest: Option<Snapshot>) -> Ended {
        let (told, notices) = mpsc::channel();
        let actor = RemoteActor::ended_saved_fixture(self.source.clone(), last, newest, {
            let told = Mutex::new(told);
            move |update| {
                if matches!(update, Update::Presentation) {
                    let _ = told.lock().unwrap().send(());
                }
            }
        });
        Ended { actor, notices }
    }
}

struct Ended {
    actor: RemoteActor,
    notices: mpsc::Receiver<()>,
}
impl Ended {
    fn shown(&self) -> Snapshot {
        self.actor.snapshot(None).unwrap()
    }
    /// The window once `command` has moved it.
    fn go(&self, command: Command) -> Snapshot {
        self.actor.submit(None, command).unwrap();
        loop {
            let shown = self.shown();
            if !shown.history_loading {
                return shown;
            }
            self.notices.recv_timeout(Duration::from_secs(20)).unwrap();
        }
    }
    /// Why `command` moves nothing. A reader that took its time to say so has
    /// the window ask once more, which is answered at once.
    fn refused(&self, command: Command) -> String {
        for _ in 0..5 {
            match self.actor.submit(None, command.clone()) {
                Err(Rejection::Refused(reason)) => return reason,
                Err(_) => panic!("{command:?} failed"),
                Ok(_) => {}
            }
            let shown = self.shown();
            while self.shown().history_loading {
                self.notices.recv_timeout(Duration::from_secs(20)).unwrap();
            }
            assert_eq!(
                ids(&self.shown()),
                ids(&shown),
                "{command:?} was not refused"
            );
        }
        panic!("{command:?} was not refused");
    }
}

/// The items `shown` has, by ID.
fn ids(shown: &Snapshot) -> Vec<String> {
    let mut ids: Vec<_> = shown
        .items
        .iter()
        .map(|item| whole(&item.id).to_owned())
        .collect();
    ids.dedup();
    ids
}
fn window(store: &mut Store) -> Snapshot {
    let window = store.window().unwrap();
    let mut snapshot = Snapshot {
        generation: 7,
        exited: true,
        provider_parked: true,
        items: window.items,
        has_earlier: window.has_earlier,
        has_later: window.has_later,
        history: window.history,
        ..Default::default()
    };
    store.publish_copy_sources(&mut snapshot);
    snapshot
}
fn at(store: &mut Store, index: u64) -> Snapshot {
    store.latest();
    store.seek(index).unwrap();
    window(store)
}
fn newest(store: &mut Store) -> Snapshot {
    store.latest();
    window(store)
}

/// Exchanges with steps between them, a compaction, a message sent again from
/// further back, and one answer longer than a window.
fn claude(turns: usize) -> String {
    let mut records: Vec<Value> = Vec::new();
    let mut parent = Value::Null;
    let mut say = |id: String, parent: &mut Value, message: Value| {
        records.push(json!({"type":message["role"],"uuid":id,"parentUuid":parent,
            "sessionId":SESSION,"timestamp":"2026-11-06T12:00:00.000Z","message":message}));
        *parent = json!(id);
    };
    for turn in 0..turns {
        if turn == turns / 3 {
            say(
                "dropped".into(),
                &mut parent.clone(),
                json!({"role":"user","content":"Sent again from here"}),
            );
        }
        say(
            format!("ask-{turn}"),
            &mut parent,
            json!({"role":"user","content":format!("Question {turn} about needle-{turn}.")}),
        );
        let step = format!("step-{turn}");
        say(
            format!("call-{turn}"),
            &mut parent,
            json!({"id":format!("m-call-{turn}"),"role":"assistant","content":[
                {"type":"tool_use","id":step,"name":"Bash",
                    "input":{"command":format!("echo {turn}")}}]}),
        );
        say(
            format!("result-{turn}"),
            &mut parent,
            json!({"role":"user","content":[
                {"type":"tool_result","tool_use_id":step,"content":format!("{turn}")}]}),
        );
        let text = if turn == turns / 2 {
            format!("Long {}", "words and more of them. ".repeat(180_000))
        } else {
            format!("Answer {turn}.")
        };
        say(
            format!("answer-{turn}"),
            &mut parent,
            json!({"id":format!("m-answer-{turn}"),"role":"assistant",
                "content":[{"type":"text","text":text}]}),
        );
    }
    let compacted = records
        .iter()
        .position(|record| record["uuid"] == format!("ask-{}", turns * 2 / 3))
        .unwrap();
    let before = std::mem::replace(&mut records[compacted]["parentUuid"], json!("compacted"));
    records.insert(
        compacted,
        json!({"type":"system","subtype":"compact_boundary","uuid":"compacted",
            "parentUuid":null,"logicalParentUuid":before,"sessionId":SESSION,
            "timestamp":"2026-11-06T12:00:00.000Z","content":"Conversation compacted",
            "compactMetadata":{"trigger":"auto","preTokens":1000}}),
    );
    records.iter().map(|record| format!("{record}\n")).collect()
}

fn codex(turns: usize) -> String {
    let mut records = format!(
        "{}\n",
        json!({"type":"session_meta","payload":{"id":THREAD,"cwd":"/tmp"}})
    );
    for turn in 0..turns {
        records.push_str("{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\"}}\n");
        for (role, kind, text) in [
            (
                "user",
                "input_text",
                format!("Question {turn} about needle-{turn}."),
            ),
            (
                "assistant",
                "output_text",
                format!("Answer {turn}. {}", "x".repeat(8 * 1024)),
            ),
        ] {
            writeln!(
                records,
                "{}",
                json!({"type":"response_item","payload":{"type":"message","role":role,
                    "content":[{"type":kind,"text":text}]}})
            )
            .unwrap();
        }
    }
    records
}

/// What an agent leaves as it ends after its reader went `up` items back.
fn left(saved: &Saved, up: u64) -> (Snapshot, Snapshot, Vec<String>) {
    let mut agent = saved.agent(6);
    let from = agent.len() - up;
    assert!(
        from > 64,
        "the window starts after the first item it counts"
    );
    (at(&mut agent, from), newest(&mut agent), saved.all())
}

fn reads_back_and_forth(saved: &Saved) {
    let mut agent = saved.agent(1);
    let end = newest(&mut agent);
    let all = saved.all();
    assert!(all.len() > 400, "{}", all.len());
    let chat = saved.ended(end.clone(), None);
    let mut seen = ids(&chat.shown());
    assert_eq!(seen, all[all.len() - seen.len()..]);
    let mut pages = 0;
    while chat.shown().has_earlier {
        let shown = chat.go(Command::LoadEarlier);
        let page = ids(&shown);
        let start = all.iter().position(|id| *id == page[0]).unwrap();
        assert_eq!(page, all[start..start + page.len()], "no row is missing");
        assert_eq!(
            shown.history.after,
            (all.len() - start - page.len()) as u64,
            "what comes after is counted"
        );
        let held = all.iter().position(|id| *id == seen[0]).unwrap();
        assert!(start + page.len() >= held, "nothing is passed over");
        seen.splice(0..0, all[start.min(held)..held].iter().cloned());
        assert_eq!((shown.exited, shown.provider_parked), (true, true));
        pages += 1;
        assert!(pages < 200);
    }
    assert_eq!(seen, all);
    let first = chat.shown();
    assert_eq!(first.history.before, 0);
    while chat.shown().has_later {
        chat.go(Command::LoadLater);
        pages += 1;
        assert!(pages < 400);
    }
    let last = chat.shown();
    assert_eq!(ids(&last).last(), all.last());
    // Rows are those of the agent, not only their names.
    assert!(
        end.items
            .iter()
            .rev()
            .zip(last.items.iter().rev())
            .all(|(left, read)| left == read)
    );
}

#[test]
fn a_paused_claude_chat_is_read_to_its_start_and_back() {
    reads_back_and_forth(&Saved::new(Provider::Claude, &claude(300)));
}

#[test]
fn a_paused_codex_chat_is_read_to_its_start_and_back() {
    reads_back_and_forth(&Saved::new(Provider::Codex, &codex(600)));
}

/// The window counts places from the oldest message its agent had loaded.
#[test]
fn a_reader_goes_straight_to_any_place_between_what_was_left() {
    for (provider, records) in [
        (Provider::Claude, claude(300)),
        (Provider::Codex, codex(1500)),
    ] {
        let saved = Saved::new(provider, &records);
        let (last, end, all) = left(&saved, 290);
        let counted = end.history.before + ids(&end).len() as u64;
        let unread = all.len() as u64 - counted;
        assert!(unread > 0, "the agent had not read all of it");
        let chat = saved.ended(last, Some(end));
        for index in [0, 1, 70, counted / 2, counted - 140, counted - 1, 5, 40] {
            let shown = chat.go(Command::Seek { index });
            let page = ids(&shown);
            assert_eq!(
                page[(index - shown.history.before) as usize],
                all[(index + unread) as usize],
                "{provider:?} at {index}"
            );
            assert_eq!(
                shown.history.before + page.len() as u64 + shown.history.after,
                counted
            );
            assert!(shown.has_earlier);
        }
        let shown = chat.go(Command::Refresh);
        assert!(!shown.has_later);
        assert_eq!(ids(&shown).last(), all.last());
        // From there it goes on as if it had never moved.
        let shown = chat.go(Command::LoadEarlier);
        let page = ids(&shown);
        let counted = shown.history.before + page.len() as u64 + shown.history.after;
        let from = all.len() - counted as usize + shown.history.before as usize;
        assert_eq!(all[from..from + page.len()], page);
    }
}

fn search(query: &str, known: Option<&str>, from: Start) -> FindRequest {
    FindRequest {
        chat: TerminalId::new(),
        query: query.into(),
        from,
        directory: String::new(),
        home: None,
        retry: false,
        known: known.map(str::to_owned),
        words: false,
        message: None,
    }
}

#[test]
fn find_reaches_the_first_message_and_says_where_it_is() {
    let saved = Saved::new(Provider::Claude, &claude(300));
    let (last, end, all) = left(&saved, 290);
    let known = last.items[0].id.clone();
    let chat = saved.ended(last, Some(end));
    let mut from = Start::Newest;
    let found = loop {
        let found = chat
            .actor
            .find(&search("needle-3.", Some(&known), from))
            .unwrap()
            .unwrap();
        if !found.matches.is_empty() {
            break found;
        }
        assert!(
            !found.done || found.earlier == Earlier::Loading,
            "not found"
        );
        from = Start::Before(found.next);
    };
    let found = &found.matches[0];
    assert_eq!(whole(&found.item), "ask-3:0");
    let shown = chat.go(Command::Seek { index: found.index });
    assert_eq!(
        ids(&shown)[(found.index - shown.history.before) as usize],
        found.item
    );
    // It counts from the oldest item read, which need not be the first.
    let counted = shown.history.before + ids(&shown).len() as u64 + shown.history.after;
    let unread = all.len() as u64 - counted;
    assert_eq!(all[(found.index + unread) as usize], found.item);
}

#[test]
fn a_phone_goes_back_from_the_end_the_agent_left() {
    let saved = Saved::new(Provider::Claude, &claude(300));
    let (last, end, all) = left(&saved, 290);
    let chat = saved.ended(last, Some(end.clone()));
    let ask = |rows, from: Option<String>, before: Option<String>| {
        let (scope, response) = chat
            .actor
            .own_window(&Ask {
                chat: saved.source.id,
                rows,
                from,
                before,
                after: None,
                more: rows > 128,
                held: None,
            })
            .unwrap();
        match response.decode().unwrap() {
            ServerResponse::ChatSnapshot {
                snapshot: Some(snapshot),
                ..
            } => (scope, snapshot),
            other => panic!("{other:?}"),
        }
    };
    let (scope, opened) = ask(128, None, None);
    assert!(matches!(scope, Scope::Own { full: false, .. }));
    assert_eq!(opened.items, end.items);
    let (scope, back) = ask(400, Some(opened.items[0].id.clone()), None);
    assert!(matches!(scope, Scope::Own { .. }));
    assert_eq!(ids(&back), all[all.len() - ids(&back).len()..]);
    assert!(back.items.len() >= 400);
    let (_, further) = ask(300, None, Some(back.items[0].id.clone()));
    let page = ids(&further);
    let start = all.iter().position(|id| *id == page[0]).unwrap();
    assert_eq!(page, all[start..start + page.len()]);
    assert_eq!(all[start + page.len()], whole(&back.items[0].id));
}

#[test]
fn a_message_is_copied_whole_after_its_reader_ended() {
    let saved = Saved::new(Provider::Claude, &claude(300));
    let (last, end, _) = left(&saved, 290);
    let chat = saved.ended(last, Some(end));
    let copies = |shown: &Snapshot, at: usize| {
        let source = shown.text_copy_sources.conversation[at].clone().unwrap();
        let page = chat.actor.text_copy(&source, 0).unwrap();
        assert_eq!(page.source, source);
        page.text
    };
    // The agent's own copy went with it.
    let shown = chat.shown();
    let at = shown
        .items
        .iter()
        .position(|item| item.id.starts_with("m-answer-"))
        .unwrap();
    assert!(copies(&shown, at).starts_with("Answer "));
    let shown = chat.go(Command::Seek { index: 1 });
    chat.actor.0.saved.leave();
    let at = shown
        .items
        .iter()
        .position(|item| item.id.starts_with("ask-"))
        .unwrap();
    assert!(copies(&shown, at).starts_with("Question "));
}

#[test]
fn a_chat_continued_elsewhere_is_shown_as_it_is_and_never_mixed() {
    let saved = Saved::new(Provider::Claude, &claude(300));
    let (last, end, all) = left(&saved, 290);
    let chat = saved.ended(last, Some(end));
    chat.go(Command::Seek { index: 3 });

    // It goes on in a terminal.
    use std::io::Write as _;
    let more: String = (0..3)
        .map(|n| {
            let parent = if n == 0 {
                "answer-299".into()
            } else {
                format!("later-{}", n - 1)
            };
            json!({"type":"user","uuid":format!("later-{n}"),"parentUuid":parent,
                "sessionId":SESSION,"message":{"role":"user","content":format!("Later {n}")}})
            .to_string()
                + "\n"
        })
        .collect();
    std::fs::OpenOptions::new()
        .append(true)
        .open(&saved.file)
        .unwrap()
        .write_all(more.as_bytes())
        .unwrap();
    let shown = chat.go(Command::Seek { index: 5 });
    assert!(all.contains(&ids(&shown)[0]));
    while chat.shown().has_later {
        chat.go(Command::LoadLater);
    }
    let grown = saved.all();
    assert_eq!(grown.len(), all.len() + 3);
    assert_eq!(ids(&chat.shown()).last(), grown.last());
    chat.go(Command::Seek { index: 5 });
    assert_eq!(ids(&chat.go(Command::Refresh)).last(), grown.last());

    // Another conversation takes its place under the same name.
    let other = claude(200).replace("Answer ", "Other ");
    let beside = saved.root.path().join("other");
    std::fs::write(&beside, other).unwrap();
    std::fs::rename(&beside, &saved.file).unwrap();
    let shown = chat.go(Command::Seek { index: 2 });
    for item in &shown.items {
        if let chat::ItemContent::Text { text, .. } = &item.content {
            assert!(!text.starts_with("Answer "), "{text}");
        }
    }
}

#[test]
fn what_is_gone_is_said_and_the_rest_stays() {
    let saved = Saved::new(Provider::Claude, &claude(300));
    let (last, end, _) = left(&saved, 290);
    let chat = saved.ended(last.clone(), Some(end.clone()));
    // Another account's conversation of the same name is not this chat's.
    let claude = saved.root.path().join("claude");
    let other = saved.root.path().join(".claude");
    let copy = other.join(saved.file.strip_prefix(&claude).unwrap());
    std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
    std::fs::rename(&saved.file, copy).unwrap();
    let reason = chat.refused(Command::Seek { index: 0 });
    assert_eq!(reason, HISTORY_NOT_SAVED);
    assert!(chat::failure::history_not_kept(&reason));
    assert_eq!(chat.shown().items, last.items);
    assert_eq!(chat.go(Command::Refresh).items, end.items);
}

/// Neither starts its agent, and says what it said before.
#[test]
fn a_provider_whose_file_is_not_read_refuses_at_once() {
    let mut saved = Saved::new(Provider::Claude, &claude(300));
    let (last, end, _) = left(&saved, 290);
    saved.source.launch.provider = Provider::Antigravity;
    let chat = saved.ended(last, Some(end));
    assert_eq!(
        chat.refused(Command::Seek { index: 0 }),
        chat::failure::HISTORY_NOT_KEPT_PAUSED
    );
    assert!(chat.actor.0.saved.reader.lock().unwrap().is_none());
}

/// The host drops a chat with its own lock held, which what a reader tells
/// it takes.
#[test]
fn readers_are_few_and_a_chat_is_dropped_without_waiting_for_its_own() {
    let host = Arc::new(Mutex::new(()));
    let saved = Saved::new(Provider::Claude, &claude(300));
    let (last, end, _) = left(&saved, 290);
    let chats: Vec<_> = (0..READERS + 2)
        .map(|_| {
            let host = host.clone();
            RemoteActor::ended_saved_fixture(
                saved.source.clone(),
                last.clone(),
                Some(end.clone()),
                move |_| drop(host.lock().unwrap()),
            )
        })
        .collect();
    for chat in &chats {
        chat.submit(None, Command::Seek { index: 0 }).unwrap();
        assert!(running() <= READERS);
    }
    let desks: Vec<_> = chats
        .iter()
        .filter_map(|chat| chat.0.saved.reader.lock().unwrap().clone())
        .collect();
    for chat in &chats {
        chat.submit(None, Command::Seek { index: 2 }).unwrap();
    }
    {
        let _host = host.lock().unwrap();
        drop(chats);
    }
    crate::test_timing::eventually("the readers' end", || {
        desks.iter().all(|desk| desk.lock().closed)
    });
}

#[test]
#[ignore = "timing; run explicitly on fw16 with --ignored --nocapture"]
fn a_long_conversation_is_timed() {
    // Most of a long working chat is what its commands printed.
    let output = "what the command printed ".repeat(700);
    let records = claude(6_000).replace("\"echo ", &format!("\"echo {output}"));
    let saved = Saved::new(Provider::Claude, &records);
    eprintln!("{} MiB", records.len() >> 20);
    let mut agent = saved.agent(1);
    let end = newest(&mut agent);
    let chat = saved.ended(end, None);
    for (what, command) in [
        ("the page before", Command::LoadEarlier),
        ("the next one", Command::LoadEarlier),
    ] {
        let began = Instant::now();
        chat.go(command);
        eprintln!("{what}: {:?}", began.elapsed());
    }
    let began = Instant::now();
    let mut pages = 0;
    while chat.shown().has_earlier && pages < 400 {
        chat.go(Command::LoadEarlier);
        pages += 1;
    }
    eprintln!("{pages} pages further: {:?}", began.elapsed());
}
