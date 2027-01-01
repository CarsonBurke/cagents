//! Chats whose agent ended, read on from generated conversations.
use super::*;
use crate::{
    agent::Provider, chat::protocol::saved_antigravity, model::TerminalId,
    terminal_ipc::ServerResponse,
};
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
        } else if provider == Provider::Antigravity {
            source.launch.session_id = Some(SESSION.into());
            let home = provider.session_root(recipe).unwrap();
            home.join(format!("conversations/{SESSION}.db"))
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
        if provider != Provider::Antigravity {
            std::fs::write(&file, records).unwrap();
        }
        Self { root, source, file }
    }
    fn antigravity(turns: usize) -> Self {
        let saved = Self::new(Provider::Antigravity, "");
        let mut steps = saved_antigravity::exchanges(turns);
        // One answer is longer than a window.
        let long = &mut steps[turns / 2 * 4 + 1];
        (long.1, long.2) = saved_antigravity::answers(&"words and more. ".repeat(200_000));
        saved_antigravity::write(&saved_antigravity::agent(&saved.file), steps);
        saved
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
    /// The next page takes a reader of its own, which opens the file anew.
    fn reader_ends(&self) {
        let desk = self.actor.0.saved.reader.lock().unwrap().clone();
        self.actor.0.saved.leave();
        crate::test_timing::eventually("the reader's end", || {
            desk.iter().all(|desk| desk.lock().closed)
        });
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

/// The answer to `question`, put again while it is still being read, as whoever
/// asks a chat does. Its reader may be waiting for those of other tests.
fn answer<T>(mut question: impl FnMut() -> Result<T, ReadFailure>) -> T {
    for _ in 0..5 {
        match question() {
            Ok(answer) => return answer,
            Err(failure) => assert!(failure.transient, "{}", failure.message),
        }
    }
    panic!("it is still being read");
}

/// The first page of a copy of `source`, asked for as [`answer`] does.
fn copied(chat: &Ended, source: &TextCopySource) -> Result<chat::TextCopyPage, String> {
    for _ in 0..5 {
        match chat.actor.text_copy(source, 0) {
            Err(message) if message == STILL_READING => {}
            answer => return answer,
        }
    }
    panic!("it is still being read");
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

#[test]
fn a_paused_antigravity_chat_is_read_to_its_start_and_back() {
    reads_back_and_forth(&Saved::antigravity(200));
}

/// Counts what the person wrote as an agent did that showed three things more
/// than it saved.
fn counted_otherwise(window: &mut Snapshot) {
    for item in &mut window.items {
        if let Some(counted) = item.id.strip_prefix("acp:") {
            let shifted = counted.parse::<u64>().unwrap() + 3;
            Arc::make_mut(item).id = format!("acp:{shifted}");
        }
    }
}
/// What the person wrote in `window`: each row's place, ID and text.
fn written(window: &Snapshot) -> Vec<(usize, String, String)> {
    let rows = window.items.iter().enumerate();
    rows.filter(|(_, item)| item.id.starts_with("acp:"))
        .map(|(at, item)| match &item.content {
            chat::ItemContent::Text { text, .. } => (at, item.id.clone(), text.clone()),
            other => panic!("{other:?}"),
        })
        .collect()
}

/// The messages are of equal length, so another one's text would do as well.
#[test]
fn messages_that_were_counted_otherwise_are_copied_found_and_read_from() {
    let saved = Saved::antigravity(200);
    let (mut last, mut end, all) = left(&saved, 290);
    counted_otherwise(&mut last);
    counted_otherwise(&mut end);
    let chat = saved.ended(last.clone(), Some(end.clone()));
    for window in [&last, &end] {
        let written = written(window);
        assert!(written.len() > 5);
        for (at, _, text) in &written {
            let source = window.text_copy_sources.conversation[*at].clone().unwrap();
            assert_eq!(copied(&chat, &source).unwrap().text, *text);
        }
    }

    let (_, id, text) = &written(&last)[2];
    let mut from = Start::Newest;
    let found = loop {
        let request = search(text, Some(id), from);
        let found = answer(|| chat.actor.find(&request)).unwrap();
        if !found.matches.is_empty() {
            break found;
        }
        assert!(
            !found.done || found.earlier == Earlier::Loading,
            "not found"
        );
        from = Start::Before(found.next);
    };
    assert_eq!(found.matches[0].item, *id);
    assert_eq!(found.known, Some(found.matches[0].index));

    let own = |from: Option<&String>, before: Option<&String>| {
        let ask = Ask {
            rows: 20,
            from: from.cloned(),
            before: before.cloned(),
            ..phone(&saved)
        };
        own_window(&chat, &ask).1
    };
    let (at, id, _) = &written(&end)[3];
    let back = own(Some(id), None);
    assert_eq!(back.items[0], end.items[*at]);
    assert_eq!(ids(&back)[..20], ids(&end)[*at..at + 20]);
    let back = own(None, Some(id));
    assert_eq!(back.items.last(), end.items.get(at - 1));
    // Further back they are as they were saved.
    let first = &written(&end)[0].1;
    let back = ids(&own(None, Some(first)));
    let shown = all.iter().position(|id| *id == back[0]).unwrap();
    assert_eq!(back, all[shown..shown + back.len()]);
}

/// What the person wrote is only counted, together with things that the agent
/// showed while it ran and didn't save.
#[test]
fn messages_that_were_counted_otherwise_while_the_agent_ran_keep_their_place() {
    let saved = Saved::antigravity(200);
    let (mut last, mut end, all) = left(&saved, 290);
    let before = last.history.before;
    counted_otherwise(&mut last);
    counted_otherwise(&mut end);
    let chat = saved.ended(last, Some(end));
    let mut from = before as usize;
    while chat.shown().has_earlier {
        let shown = chat.go(Command::LoadEarlier);
        let page = ids(&shown);
        let start = shown.history.before as usize;
        assert_eq!(page, all[start..start + page.len()]);
        assert!(start < from && start + page.len() >= from);
        from = start;
    }
    assert_eq!(from, 0);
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
        let request = search("needle-3.", Some(&known), from);
        let found = answer(|| chat.actor.find(&request)).unwrap();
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
        let ask = Ask {
            rows,
            from,
            before,
            more: rows > 128,
            ..phone(&saved)
        };
        own_window(&chat, &ask)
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
        let page = copied(&chat, &source).unwrap();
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

/// Appends `more` messages to the conversation [`claude`] made of `turns`.
fn goes_on_in_a_terminal(saved: &Saved, turns: usize, more: std::ops::Range<usize>) {
    use std::io::Write as _;
    let more: String = more
        .map(|n| {
            let parent = match n.checked_sub(1) {
                Some(before) => format!("later-{before}"),
                None => format!("answer-{}", turns - 1),
            };
            let record = json!({"type":"user","uuid":format!("later-{n}"),"parentUuid":parent,
                "sessionId":SESSION,"message":{"role":"user","content":format!("Later {n}")}});
            format!("{record}\n")
        })
        .collect();
    std::fs::OpenOptions::new()
        .append(true)
        .open(&saved.file)
        .unwrap()
        .write_all(more.as_bytes())
        .unwrap();
}

#[test]
fn a_chat_continued_elsewhere_is_shown_as_it_is_and_never_mixed() {
    let saved = Saved::new(Provider::Claude, &claude(300));
    let (last, end, all) = left(&saved, 290);
    let chat = saved.ended(last, Some(end));
    chat.go(Command::Seek { index: 3 });

    goes_on_in_a_terminal(&saved, 300, 0..3);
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

const NOTICE: &str = "codex-notice:only-the-running-chat";

/// `end` with a notice after it that its provider doesn't save.
fn with_a_notice(mut end: Snapshot) -> Snapshot {
    end.items.push(Arc::new(Item {
        id: NOTICE.into(),
        role: chat::Role::System,
        content: chat::ItemContent::Text {
            text: "Heads up".into(),
            thinking: false,
            phase: chat::Phase::Commentary,
        },
        started_at: None,
        at: None,
    }));
    end.text_copy_sources.conversation.push(None);
    end
}

/// What a phone asks for as it opens the chat.
fn phone(saved: &Saved) -> Ask {
    Ask {
        chat: saved.source.id,
        rows: 128,
        from: None,
        before: None,
        after: None,
        more: false,
        held: None,
    }
}
fn own_window(chat: &Ended, ask: &Ask) -> (Scope, Snapshot) {
    let (scope, response) = answer(|| chat.actor.own_window(ask));
    match response.decode().unwrap() {
        ServerResponse::ChatSnapshot {
            snapshot: Some(snapshot),
            ..
        } => (scope, snapshot),
        other => panic!("{other:?}"),
    }
}
fn opened(saved: &Saved, chat: &Ended) -> Snapshot {
    own_window(chat, &phone(saved)).1
}

/// Most chats are paused with their window at the end, which is then all
/// their helper leaves.
#[test]
fn a_chat_paused_at_its_end_keeps_it_once_its_reader_scrolls_back() {
    for (provider, records) in [
        (Provider::Claude, claude(300)),
        (Provider::Codex, codex(600)),
    ] {
        let saved = Saved::new(provider, &records);
        let end = with_a_notice(newest(&mut saved.agent(1)));
        let chat = saved.ended(end.clone(), None);
        for moved in 0..2 {
            let shown = chat.go(Command::LoadEarlier);
            assert!(shown.has_later);
            assert!(!ids(&shown).contains(&NOTICE.to_owned()));
            if moved == 1 {
                std::fs::remove_file(&saved.file).unwrap();
                chat.reader_ends();
            } else {
                let counted = |shown: &Snapshot| {
                    shown.history.before + ids(shown).len() as u64 + shown.history.after
                };
                assert_eq!(
                    counted(&shown) - shown.history.before,
                    {
                        let all = saved.all();
                        let start = all.iter().position(|id| *id == ids(&shown)[0]).unwrap();
                        (all.len() - start) as u64 + 1
                    },
                    "the notice is counted"
                );
                while chat.shown().has_later {
                    chat.go(Command::LoadLater);
                }
                assert_eq!(ids(&chat.shown()), ids(&end), "{provider:?}");
                chat.go(Command::LoadEarlier);
            }
            assert_eq!(chat.actor.newest().unwrap().items, end.items);
            assert_eq!(opened(&saved, &chat).items, end.items);
            assert!(chat.shown().has_later);
            chat.actor.show_end();
            let shown = chat.shown();
            assert_eq!((&shown.items, shown.has_later), (&end.items, false));
            if moved == 0 {
                chat.go(Command::LoadEarlier);
                assert_eq!(chat.go(Command::Refresh).items, end.items);
            }
        }
    }
}

/// The one saved after it has the same length and stands in its place.
#[test]
fn a_refused_message_is_not_copied_as_the_next_one() {
    let saved = Saved::antigravity(200);
    let (kind, payload) = saved_antigravity::asks("Go up");
    let agent = saved_antigravity::agent(&saved.file);
    saved_antigravity::write(&agent, [(800, kind, payload)]);
    drop(agent);
    let mut end = newest(&mut saved.agent(1));
    counted_otherwise(&mut end);
    let last = end.items.len() - 1;
    let mut refused = end.items[last].as_ref().clone();
    refused.id = "acp:refused".into();
    refused.content = chat::ItemContent::Text {
        text: "Go on".into(),
        thinking: false,
        phase: chat::Phase::Final,
    };
    let sources = &mut end.text_copy_sources.conversation;
    let next = sources[last].clone().unwrap();
    let source = TextCopySource {
        token: next.token + 1,
        ..next.clone()
    };
    sources.insert(last, Some(source.clone()));
    end.items.insert(last, Arc::new(refused));
    let mut noticed = end.clone();
    let chat = saved.ended(end, None);
    assert_eq!(copied(&chat, &next).unwrap().text, "Go up");
    assert_eq!(
        copied(&chat, &source).unwrap_err(),
        chat::TEXT_COPY_UNAVAILABLE
    );
    // Neither is one that is shown as a notice.
    let refused = Arc::make_mut(&mut noticed.items[last]);
    let chat::ItemContent::Text { text, .. } = &mut refused.content else {
        panic!("{refused:?}");
    };
    *text = chat::CONTINUE_AFTER_CUT.into();
    assert!(chat::recognize_internal_prompt(refused));
    noticed.text_copy_sources.conversation[last] = None;
    let chat = saved.ended(noticed, None);
    assert_eq!(copied(&chat, &next).unwrap().text, "Go up");
}

/// Its last message was refused, and counted otherwise than in the file. What
/// cagents asks is shown as a notice.
#[test]
fn an_antigravity_chat_paused_after_a_refused_message_keeps_its_end() {
    for (refused, notice) in [("Go on", false), (chat::CONTINUE_AFTER_CUT, true)] {
        let saved = Saved::antigravity(200);
        let (kind, payload) = saved_antigravity::asks(refused);
        let agent = saved_antigravity::agent(&saved.file);
        saved_antigravity::write(&agent, [(800, kind, payload)]);
        drop(agent);
        let mut end = newest(&mut saved.agent(1));
        let last = end.items.last().unwrap();
        assert!(last.id.starts_with("acp:"));
        let noticed = matches!(last.content, chat::ItemContent::Delivery { .. });
        assert_eq!(noticed, notice);
        counted_otherwise(&mut end);
        let end = with_a_notice(end);
        let chat = saved.ended(end.clone(), None);
        let shown = chat.go(Command::LoadEarlier);
        let all = saved.all();
        let start = all.iter().position(|id| *id == ids(&shown)[0]).unwrap();
        assert_eq!(
            shown.items.len() as u64 + shown.history.after,
            (all.len() - start) as u64 + 1,
            "each is counted once"
        );
        let mut pages = 0;
        while chat.shown().has_later {
            chat.go(Command::LoadLater);
            pages += 1;
            assert!(pages < 20, "the end is never reached");
        }
        assert_eq!(ids(&chat.shown()), ids(&end));
        chat.go(Command::LoadEarlier);
        assert_eq!(chat.go(Command::Refresh).items, end.items);
        assert_eq!(opened(&saved, &chat).items, end.items);
    }
}

/// A window can start at a later part of it.
#[test]
fn each_part_of_a_long_message_is_told_by_its_own_text() {
    let saved = Saved::antigravity(1);
    let agent = saved_antigravity::agent(&saved.file);
    let long: String = (0..40_000).map(|count| format!("{count} ")).collect();
    let (kind, payload) = saved_antigravity::asks(&long);
    saved_antigravity::write(&agent, [(800, kind, payload)]);
    drop(agent);
    let mut store = saved.agent(1);
    let end = newest(&mut store);
    let id = whole(&end.items.last().unwrap().id);
    let own = store.copy_source_of(id).unwrap().unwrap();
    let parts: Vec<_> = end
        .items
        .iter()
        .filter(|item| whole(&item.id) == id)
        .map(|item| match &item.content {
            chat::ItemContent::Text { text, .. } => (item.id.as_str(), text.as_str()),
            other => panic!("{other:?}"),
        })
        .collect();
    assert!(parts.len() > 1);
    for (row, text) in &parts {
        assert!(same_text(row, text, &store, &own), "{row}");
    }
    assert!(!same_text(parts[1].0, parts[0].1, &store, &own));
}

#[test]
fn a_chat_continued_elsewhere_is_read_past_what_only_the_running_chat_had() {
    let saved = Saved::new(Provider::Claude, &claude(300));
    let end = with_a_notice(newest(&mut saved.agent(1)));
    let chat = saved.ended(end.clone(), None);
    chat.go(Command::LoadEarlier);
    goes_on_in_a_terminal(&saved, 300, 0..3);
    while chat.shown().has_later {
        chat.go(Command::LoadLater);
    }
    let grown = saved.all();
    let last = grown.last().unwrap();
    assert_eq!(ids(&chat.shown()).last(), Some(last));
    chat.go(Command::LoadEarlier);
    assert_eq!(ids(&chat.go(Command::Refresh)).last(), Some(last));
    assert_eq!(ids(&opened(&saved, &chat)).last(), Some(last));
    // Without the file there is still the end its helper left.
    chat.go(Command::LoadEarlier);
    std::fs::remove_file(&saved.file).unwrap();
    chat.reader_ends();
    assert_eq!(chat.go(Command::Refresh).items, end.items);
}

/// The reader opens on the file's end, far from the one its helper left.
#[test]
fn what_comes_before_the_end_is_found_however_much_was_added_since() {
    let saved = Saved::new(Provider::Claude, &claude(300));
    let all = saved.all();
    let end = newest(&mut saved.agent(1));
    let chat = saved.ended(end.clone(), None);
    goes_on_in_a_terminal(&saved, 300, 0..1500);
    let page = ids(&chat.go(Command::LoadEarlier));
    let start = all.iter().position(|id| *id == page[0]).unwrap();
    assert_eq!(page, all[start..start + page.len()]);
    let left = all.iter().position(|id| *id == ids(&end)[0]).unwrap();
    assert!(start < left && start + page.len() >= left);
}

/// A terminal writes to it all the time.
#[test]
fn a_file_that_grows_is_not_read_anew_for_every_page() {
    let saved = Saved::new(Provider::Claude, &claude(300));
    let chat = saved.ended(newest(&mut saved.agent(1)), None);
    // What was added is read once a page reaches the end, so stay far from it.
    while chat.shown().history.after < 600 {
        chat.go(Command::LoadEarlier);
    }
    let mut reader = Reader {
        remote: Arc::downgrade(&chat.actor.0),
        open: None,
    };
    let mut page = || {
        let (reply, _) = mpsc::sync_channel(1);
        let page = Page {
            remote: Arc::downgrade(&chat.actor.0),
            number: chat.actor.0.saved.asked.load(Ordering::Acquire),
            reply,
            answered: false,
        };
        assert!(reader.page(&Command::LoadLater, &page).unwrap().has_later);
        reader.reading().unwrap().file.length()
    };
    let length = page();
    goes_on_in_a_terminal(&saved, 300, 0..3);
    assert!(std::fs::metadata(&saved.file).unwrap().len() > length);
    assert_eq!(page(), length);
}

/// What else is known of the chat goes on while a page of it is read.
#[test]
fn a_page_moves_only_which_messages_are_shown() {
    let saved = Saved::new(Provider::Claude, &claude(300));
    let end = newest(&mut saved.agent(1));
    let chat = saved.ended(end.clone(), None);
    let page = || {
        let (reply, _) = mpsc::sync_channel(1);
        let number = chat.actor.0.saved.asked.fetch_add(1, Ordering::AcqRel) + 1;
        Page {
            remote: Arc::downgrade(&chat.actor.0),
            number,
            reply,
            answered: false,
        }
    };
    let earlier = Snapshot {
        has_later: true,
        ..at(&mut saved.agent(6), 80)
    };
    let slow = page();
    {
        let mut shown = chat.actor.0.final_snapshot.lock().unwrap();
        Arc::make_mut(shown.as_mut().unwrap()).error = Some("Said meanwhile".into());
    }
    slow.answer(Ok(earlier.clone()));
    let shown = chat.shown();
    assert_eq!(shown.items, earlier.items);
    assert_eq!(shown.error.as_deref(), Some("Said meanwhile"));

    // Whoever opens a finished run is shown its end, and stays there.
    let slow = page();
    chat.actor.show_end();
    slow.answer(Ok(earlier));
    let shown = chat.shown();
    assert_eq!(shown.items, end.items);
    // Another reader isn't moved by it, unless they wait for a page.
    chat.actor.show_end();
    assert!(chat.actor.snapshot(Some(shown.generation)).is_none());
    {
        let mut shown = chat.actor.0.final_snapshot.lock().unwrap();
        Arc::make_mut(shown.as_mut().unwrap()).history_loading = true;
    }
    chat.actor.show_end();
    let told = chat.actor.snapshot(Some(shown.generation)).unwrap();
    assert!(!told.history_loading);
}

/// A phone asks again for what is read slowly.
#[test]
fn a_place_that_is_still_being_read_can_be_asked_for_again() {
    let saved = Saved::new(Provider::Claude, &claude(300));
    let end = newest(&mut saved.agent(1));
    let chat = saved.ended(end.clone(), None);
    // Its reader is at something else for good.
    *chat.actor.0.saved.reader.lock().unwrap() = Some(Arc::new(Desk::new()));
    let Err(failure) = chat.actor.own_window(&Ask {
        chat: saved.source.id,
        rows: 300,
        from: None,
        before: Some(end.items[0].id.clone()),
        after: None,
        more: true,
        held: None,
    }) else {
        panic!("nothing was read");
    };
    assert!(failure.transient, "{}", failure.message);
    assert_eq!(opened(&saved, &chat).items, end.items);
}

#[test]
fn a_reader_at_work_keeps_its_place() {
    let now = Instant::now();
    let desk = |busy, leaving, idle_since: u64| {
        let desk = Desk::new();
        {
            let mut queue = desk.lock();
            queue.busy = busy;
            queue.leaving = leaving;
            queue.used = now + Duration::from_secs(idle_since);
        }
        Arc::new(desk)
    };
    let given = |desks: &[Arc<Desk>]| {
        let given = gives_way(desks)?;
        desks.iter().position(|desk| Arc::ptr_eq(desk, given))
    };
    assert_eq!(
        given(&[
            desk(true, false, 0),
            desk(false, false, 9),
            desk(false, false, 5)
        ]),
        Some(2)
    );
    // Its chat was hidden, but it still has to answer.
    assert_eq!(
        given(&[desk(true, true, 0), desk(false, false, 5)]),
        Some(1)
    );
    // One that leaves already does.
    assert_eq!(
        given(&[desk(false, false, 0), desk(false, true, 5)]),
        Some(1)
    );
    assert_eq!(given(&[desk(true, false, 0), desk(true, true, 5)]), None);
}

#[test]
fn only_a_file_of_the_chats_own_is_opened() {
    let root = tempfile::tempdir().unwrap();
    let (file, link, pipe) = (
        root.path().join("file"),
        root.path().join("link"),
        root.path().join("pipe"),
    );
    std::fs::write(&file, "saved").unwrap();
    std::os::unix::fs::symlink(&file, &link).unwrap();
    let name = std::ffi::CString::new(pipe.to_str().unwrap()).unwrap();
    // SAFETY: `name` is a NUL-terminated path that outlives the call.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let reading = Text::of(&file).unwrap();
    assert_eq!(reading.change(&file), Change::None);
    // Nobody writes to the pipe, and opening it doesn't wait for that.
    for other in [&link, &pipe] {
        assert!(Text::of(other).is_err());
        std::fs::rename(other, &file).unwrap();
        assert_eq!(reading.change(&file), Change::Replaced);
    }
    std::fs::remove_file(&file).unwrap();
    assert_eq!(reading.change(&file), Change::None);
}

/// A chat whose agent runs: what the provider sends goes through the adapter
/// that shows a running chat.
struct Live {
    adapter: Box<dyn Adapter>,
    store: Store,
}
impl Live {
    fn start(saved: &Saved) -> (Self, Vec<Value>) {
        let mut launch = saved.source.launch.clone();
        launch.session_id = None;
        let (_, mut adapter) = chat::protocol::create(&launch).unwrap();
        let step = adapter.initialize().unwrap();
        let mut live = Self {
            adapter,
            store: Store::new().unwrap(),
        };
        let writes = live.take(step);
        (live, writes)
    }
    fn take(&mut self, step: chat::protocol::Step) -> Vec<Value> {
        for event in step.events {
            self.store.apply(event).unwrap();
        }
        step.writes
    }
    fn receive(&mut self, frame: Value) -> Vec<Value> {
        let step = self.adapter.receive(frame).unwrap();
        self.take(step)
    }
    fn prompt(&mut self, text: String) -> Vec<Value> {
        let step = self
            .adapter
            .command(Command::Prompt {
                text,
                attachments: Vec::new(),
                mode: chat::PromptMode::Send,
            })
            .unwrap();
        self.take(step)
    }
}
fn asked<'a>(writes: &'a [Value], field: &str, name: &str) -> &'a Value {
    (writes.iter().find(|frame| frame[field] == name))
        .unwrap_or_else(|| panic!("no {name} in {writes:?}"))
}

/// Pauses `live` at its end, then reads back to the start and down again. All
/// rows must be the running chat's own, in its order, `apart` of them last and
/// only there.
fn reads_what_ran(saved: &Saved, mut live: Live, apart: usize) {
    // A running chat shows when it saw things, a saved one when they were.
    let plain = |shown: &Snapshot| -> Vec<Item> {
        shown
            .items
            .iter()
            .map(|item| Item {
                started_at: None,
                at: None,
                ..item.as_ref().clone()
            })
            .collect()
    };
    let end = newest(&mut live.store);
    let all: Vec<Item> = {
        let mut all = plain(&at(&mut live.store, 0));
        while all.len() < live.store.len() as usize {
            let next = plain(&at(&mut live.store, all.len() as u64));
            let from = next
                .iter()
                .position(|item| item.id == all.last().unwrap().id)
                .unwrap();
            all.extend_from_slice(&next[from + 1..]);
        }
        all
    };
    assert!(end.has_earlier && all.len() > 300, "{}", all.len());
    let chat = saved.ended(end.clone(), None);
    let mut seen = plain(&chat.shown());
    while chat.shown().has_earlier {
        let shown = chat.go(Command::LoadEarlier);
        let page = plain(&shown);
        let start = all.iter().position(|item| *item == page[0]).unwrap();
        assert_eq!(page, all[start..start + page.len()]);
        assert_eq!(shown.history.after, (all.len() - start - page.len()) as u64);
        let held = all.len() - seen.len();
        assert!(start + page.len() >= held);
        seen.splice(0..0, all[start.min(held)..held].iter().cloned());
    }
    assert_eq!(seen, all);
    let mut below = Vec::new();
    while chat.shown().has_later {
        below = plain(&chat.go(Command::LoadLater));
    }
    assert_eq!(below, all[all.len() - below.len()..]);
    assert!(below.len() > apart);
    let saved_rows = saved.all();
    assert_eq!(saved_rows.len(), all.len() - apart);
    chat.go(Command::Seek { index: 0 });
    assert_eq!(chat.go(Command::Refresh).items, end.items);
}

#[test]
fn a_claude_chat_that_ran_is_read_on_under_the_ids_it_ran_with() {
    let mut saved = Saved::new(Provider::Claude, "");
    let (mut live, writes) = Live::start(&saved);
    let initialize = asked(&writes, "type", "control_request");
    live.receive(
        json!({"type":"control_response","response":{"subtype":"success",
        "request_id":initialize["request_id"],"response":{}}}),
    );
    let mut records: Vec<Value> = Vec::new();
    let mut session = String::new();
    for turn in 0..100 {
        let writes = live.prompt(format!("Question {turn}"));
        let user = asked(&writes, "type", "user").clone();
        session = user["session_id"].as_str().unwrap().to_owned();
        records.push(user.clone());
        live.receive(user);
        let step = format!("step-{turn}");
        for (message, blocks) in [
            (
                format!("m-work-{turn}"),
                vec![
                    json!({"type":"thinking","thinking":format!("Look at {turn}."),"signature":"s"}),
                    json!({"type":"text","text":format!("Checking {turn}.")}),
                    json!({"type":"tool_use","id":step,"name":"mcp__fixture__lookup",
                        "input":{"query":format!("{turn}")}}),
                ],
            ),
            (
                format!("m-answer-{turn}"),
                vec![json!({"type":"text","text":format!("Answer {turn}.")})],
            ),
        ] {
            let mut stream = |event: Value| {
                live.receive(json!({"type":"stream_event","session_id":session,"event":event}));
            };
            stream(json!({"type":"message_start","message":{"id":message}}));
            for (index, block) in blocks.iter().enumerate() {
                let (empty, delta) = match block["type"].as_str().unwrap() {
                    "thinking" => (
                        json!({"type":"thinking","thinking":""}),
                        json!({"type":"thinking_delta","thinking":block["thinking"]}),
                    ),
                    "text" => (
                        json!({"type":"text","text":""}),
                        json!({"type":"text_delta","text":block["text"]}),
                    ),
                    _ => (
                        json!({"type":"tool_use","id":block["id"],"name":block["name"],"input":{}}),
                        json!({"type":"input_json_delta",
                            "partial_json":block["input"].to_string()}),
                    ),
                };
                let mut stream = |event: Value| {
                    live.receive(json!({"type":"stream_event","session_id":session,"event":event}));
                };
                stream(json!({"type":"content_block_start","index":index,"content_block":empty}));
                stream(json!({"type":"content_block_delta","index":index,"delta":delta}));
                // Claude Code sends each finished block as a message of its
                // own, and saves it so.
                let record = json!({"type":"assistant","uuid":format!("{message}-{index}"),
                    "session_id":session,"message":{"id":message,"role":"assistant",
                        "content":[block]}});
                live.receive(record.clone());
                records.push(record);
                live.receive(json!({"type":"stream_event","session_id":session,
                    "event":{"type":"content_block_stop","index":index}}));
            }
            live.receive(json!({"type":"stream_event","session_id":session,
                "event":{"type":"message_stop"}}));
            if blocks.len() > 1 {
                let result = json!({"type":"user","uuid":format!("result-{turn}"),
                    "session_id":session,"message":{"role":"user","content":[
                        {"type":"tool_result","tool_use_id":step,"content":format!("Found {turn}")}]}});
                live.receive(result.clone());
                records.push(result);
            }
        }
        live.receive(
            json!({"type":"result","uuid":format!("done-{turn}"),"session_id":session,
            "subtype":"success","is_error":false,"result":format!("Answer {turn}.")}),
        );
    }
    let mut parent = Value::Null;
    let transcript: String = records
        .into_iter()
        .map(|mut record| {
            record["sessionId"] = json!(session);
            record["parentUuid"] = parent.take();
            record["timestamp"] = json!("2026-11-06T12:00:00.000Z");
            parent = record["uuid"].clone();
            format!("{record}\n")
        })
        .collect();
    std::fs::remove_file(&saved.file).unwrap();
    saved.file.set_file_name(format!("{session}.jsonl"));
    std::fs::write(&saved.file, transcript).unwrap();
    saved.source.launch.session_id = Some(session);
    reads_what_ran(&saved, live, 0);
}

#[test]
fn a_codex_chat_that_ran_is_read_on_under_the_ids_it_ran_with() {
    for mode in ["paginated", "legacy"] {
        let saved = Saved::new(Provider::Codex, "");
        let (mut live, mut asked) = Live::start(&saved);
        while let Some(request) = asked.pop() {
            let result = match request["method"].as_str() {
                Some("initialize") => json!({"userAgent":"codex fixture",
                    "codexHome":saved.root.path().join("codex")}),
                Some("thread/start") => json!({"thread":{"id":THREAD,"canAcceptDirectInput":true,
                    "historyMode":mode,"status":{"type":"idle"}}}),
                Some("thread/list" | "thread/queue/list" | "skills/list") => {
                    json!({"data":[],"nextCursor":null})
                }
                _ => continue,
            };
            asked.extend(live.receive(json!({"id":request["id"],"result":result})));
        }
        let mut records = vec![
            json!({"type":"session_meta","payload":{"id":THREAD,"cwd":"/tmp","history_mode":mode}}),
        ];
        let event = |payload: Value| json!({"type":"event_msg","payload":payload});
        for index in 0..110 {
            let turn = format!("turn-{index}");
            let (question, answer) = (format!("Question {index}"), format!("Answer {index}"));
            let (user, call, said) = (
                format!("user-{index}"),
                format!("call-{index}"),
                format!("msg-{index}"),
            );
            let tell = |live: &mut Live, method: &str, mut params: Value| {
                params["threadId"] = json!(THREAD);
                live.receive(json!({"method":method,"params":params}));
            };
            tell(
                &mut live,
                "turn/started",
                json!({"turn":{"id":turn,"status":"inProgress","items":[]}}),
            );
            let user_item = json!({"id":user,"type":"userMessage",
                "content":[{"type":"text","text":question}]});
            tell(
                &mut live,
                "item/completed",
                json!({"turnId":turn,"item":user_item}),
            );
            tell(
                &mut live,
                "item/started",
                json!({"turnId":turn,"item":{"id":call,"type":"commandExecution",
                    "command":format!("echo {index}"),"cwd":"/repo","status":"inProgress",
                    "aggregatedOutput":""}}),
            );
            tell(
                &mut live,
                "item/commandExecution/outputDelta",
                json!({"turnId":turn,"itemId":call,"delta":"o"}),
            );
            tell(
                &mut live,
                "item/completed",
                json!({"turnId":turn,"item":{"id":call,"type":"commandExecution",
                    "command":format!("echo {index}"),"cwd":"/repo","status":"completed",
                    "exitCode":0,"aggregatedOutput":"ok"}}),
            );
            tell(
                &mut live,
                "item/agentMessage/delta",
                json!({"turnId":turn,"itemId":said,"delta":"Ans"}),
            );
            tell(
                &mut live,
                "item/completed",
                json!({"turnId":turn,"item":{"id":said,"type":"agentMessage","text":answer}}),
            );
            tell(
                &mut live,
                "turn/completed",
                json!({"turn":{"id":turn,"status":"completed","items":[]}}),
            );

            let item = |item: Value| {
                event(
                    json!({"type":"item_completed","thread_id":THREAD,"turn_id":turn,
                    "item":item}),
                )
            };
            let message = |role: &str, id: Option<&str>, kind: &str, text: &str| {
                json!({"type":"response_item","payload":{"type":"message","role":role,"id":id,
                    "content":[{"type":kind,"text":text}]}})
            };
            records.extend([
                event(json!({"type":"task_started","turn_id":turn})),
                message("user", None, "input_text", &question),
                item(json!({"type":"UserMessage","id":user,
                    "content":[{"type":"text","text":question,"text_elements":[]}]})),
                json!({"type":"response_item","payload":{"type":"function_call",
                    "name":"exec_command","call_id":call,"arguments":"{}"}}),
                json!({"type":"response_item","payload":{"type":"function_call_output",
                    "call_id":call,"output":"ok"}}),
                item(json!({"type":"CommandExecution","id":call,
                    "command":["/bin/sh","-lc",format!("echo {index}")],"cwd":"/repo",
                    "status":"completed","exit_code":0,"aggregated_output":"ok"})),
                item(json!({"type":"AgentMessage","id":said,
                    "content":[{"type":"Text","text":answer}]})),
                message("assistant", Some(&said), "output_text", &answer),
                event(json!({"type":"task_complete","turn_id":turn})),
            ]);
        }
        // Codex says this of the running chat, and saves nothing of it.
        live.receive(json!({"method":"warning","params":{"threadId":THREAD,
            "message":"Long threads can make the model less accurate."}}));
        let last = newest(&mut live.store).items.last().unwrap().id.clone();
        assert!(last.starts_with("codex-notice:"), "{last}");
        let rollout: String = records.iter().map(|record| format!("{record}\n")).collect();
        std::fs::write(&saved.file, rollout).unwrap();
        reads_what_ran(&saved, live, 1);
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

#[test]
fn an_antigravity_chat_whose_database_is_gone_says_so() {
    let saved = Saved::antigravity(200);
    let (last, end, _) = left(&saved, 290);
    let chat = saved.ended(last.clone(), Some(end));
    std::fs::remove_file(&saved.file).unwrap();
    assert_eq!(chat.refused(Command::Seek { index: 0 }), HISTORY_NOT_SAVED);
    assert_eq!(chat.shown().items, last.items);
}

/// Neither starts its agent, and says what it said before.
#[test]
fn a_provider_whose_file_is_not_read_refuses_at_once() {
    let mut saved = Saved::new(Provider::Claude, &claude(300));
    let (last, end, _) = left(&saved, 290);
    saved.source.launch.provider = Provider::Muse;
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
