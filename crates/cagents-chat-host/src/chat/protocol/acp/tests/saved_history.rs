//! Conversations read from databases as Antigravity leaves them. Those in
//! `saved_steps.json` were made up for Antigravity 1.6.6 and a scripted model:
//! what it saved, cut down to the fields that are read, and what it then
//! replayed on `session/load`.
use super::{fixture::*, *};
use base64::Engine as _;
use std::collections::BTreeMap;

const SESSION: &str = "5b0c0a52-6a0e-4a5e-9d0b-0a4c8f0f7d11";

#[derive(serde::Deserialize)]
struct Recordings {
    conversations: Vec<Recording>,
}
#[derive(serde::Deserialize)]
struct Recording {
    steps: Vec<(i64, i64, String)>,
    updates: Vec<Value>,
}
impl Recording {
    fn all() -> Vec<Self> {
        let recorded = include_str!("saved_steps.json");
        serde_json::from_str::<Recordings>(recorded)
            .unwrap()
            .conversations
    }
    fn saved(&self) -> Vec<(i64, i64, Vec<u8>)> {
        let decode = |payload| base64::engine::general_purpose::STANDARD.decode(payload);
        self.steps
            .iter()
            .map(|(index, kind, payload)| (*index, *kind, decode(payload).unwrap()))
            .collect()
    }
    /// What a chat resumed by its agent shows.
    fn replayed(&self) -> Vec<Item> {
        let mut parser = Acp {
            session: Some(SESSION.into()),
            resume: Some(SESSION.into()),
            replay: Some(history::Replay::default()),
            ..Acp::new(&antigravity::PROFILE)
        };
        for update in &self.updates {
            parser.update(&json!({ "update": update }), &mut Step::default());
        }
        parser.replay.unwrap().finish().0
    }
}

struct Account {
    root: tempfile::TempDir,
    launch: Launch,
}
impl Account {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().to_str().unwrap().to_owned();
        let launch = Launch {
            provider: crate::agent::Provider::Antigravity,
            recipe: crate::model::LaunchRecipe {
                program: "/usr/bin/agy".into(),
                arguments: Vec::new(),
                working_directory: "/work/plums".into(),
                environment: BTreeMap::from([("HOME".into(), home)]),
                unset_environment: Default::default(),
            },
            session_id: Some(SESSION.into()),
            draft_model: None,
        };
        Self { root, launch }
    }
    fn folder(&self) -> PathBuf {
        let home = crate::agent::Provider::Antigravity.session_root(&self.launch.recipe);
        home.unwrap().join("conversations")
    }
    fn database(&self) -> PathBuf {
        self.folder().join(format!("{SESSION}.db"))
    }
    fn agent(&self) -> Connection {
        agent(&self.database())
    }
    fn saved(&self, steps: impl IntoIterator<Item = (i64, i64, Vec<u8>)>) {
        write(&self.agent(), steps);
    }
    fn reader(&self) -> SavedHistory {
        reader(&self.launch).unwrap()
    }
}
fn page(reader: &mut SavedHistory) -> (Vec<Item>, bool) {
    match reader.page().unwrap() {
        Event::History {
            items, has_earlier, ..
        } => (items, has_earlier),
        other => panic!("{other:?}"),
    }
}
fn whole(reader: &mut SavedHistory) -> Vec<Item> {
    let mut items = Vec::new();
    loop {
        let (mut earlier, more) = page(reader);
        earlier.append(&mut items);
        items = earlier;
        if !more {
            return items;
        }
    }
}
fn ids(items: &[Item]) -> Vec<&str> {
    items.iter().map(|item| item.id.as_str()).collect()
}
fn files(folder: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let files = std::fs::read_dir(folder).unwrap();
    files
        .map(|file| file.unwrap().path())
        .map(|path| (path.clone(), std::fs::read(path).unwrap()))
        .collect()
}

#[test]
fn a_saved_conversation_reads_as_its_agent_replays_it() {
    for (number, recording) in Recording::all().into_iter().enumerate() {
        let account = Account::new();
        account.saved(recording.saved());
        let replayed = recording.replayed();
        assert!(!replayed.is_empty());
        // Wherever its pages join, the rows are the same.
        for steps in [1, 2, 3, 7, PAGE_STEPS] {
            let mut reader = account.reader();
            reader.page_steps = steps;
            let read = whole(&mut reader);
            assert_eq!(
                read.len(),
                replayed.len(),
                "conversation {number} by {steps}"
            );
            for (read, replayed) in read.iter().zip(&replayed) {
                assert_eq!(read, replayed, "conversation {number} by {steps}");
            }
        }
    }
}

#[test]
fn pictures_show_with_the_message_they_came_with() {
    let recording = &Recording::all()[1];
    let steps = recording.saved();
    let sent = steps.into_iter().find(|step| step.0 == 23).unwrap();
    let step = SavedStep {
        index: sent.0,
        kind: sent.1,
        payload: sent.2,
    };
    let home = Path::new("/home/me/.gemini/antigravity-cli");
    let pictures = step.pictures(home);
    assert_eq!(pictures.len(), 1);
    assert!(Path::new(&pictures[0]).starts_with(home.join("brain")));
    // Only from the account that the chat is of.
    assert!(step.pictures(Path::new("/home/you")).is_empty());

    let account = Account::new();
    let picture = account.folder().with_file_name("brain").join("dot.png");
    let media = |path: &str| bytes(9, [bytes(1, "image/png"), bytes(5, path)].concat());
    let input = [
        bytes(3, bytes(1, "Look")),
        media(picture.to_str().unwrap()),
        media("/etc/dot.png"),
    ];
    let sent = (14, [count(4, 3), bytes(19, input.concat())].concat());
    account.saved(numbered([sent, answers("A dot."), asks("Yes")]));
    let read = whole(&mut account.reader());
    assert_eq!(
        ids(&read),
        ["acp:1", "acp-image:step-0:0", "acp-message:step-1", "acp:2"]
    );
}

#[test]
fn a_long_conversation_is_read_to_its_start_in_pages() {
    let account = Account::new();
    account.saved(exchanges(500));
    let mut reader = account.reader();
    let (first, more) = page(&mut reader);
    assert!(more);
    assert_eq!(first.len(), PAGE_STEPS);
    let mut all = whole(&mut reader);
    all.extend(first);
    assert_eq!(all.len(), 2000);
    assert_eq!(all[0].id, "acp:1");
    assert_eq!(all[1996].id, "acp:500");
    let mut once: Vec<_> = ids(&all);
    once.sort_unstable();
    once.dedup();
    assert_eq!(once.len(), all.len());
    // What comes after the agent's own words stands apart from them, which a
    // page that starts between them has to know.
    for (index, item) in all.iter().enumerate().filter(|(index, _)| index % 4 == 3) {
        let ItemContent::Text { text, .. } = &item.content else {
            panic!("{item:?}");
        };
        assert_eq!(text, &format!("\n\nAnswer {}", index / 4));
    }
}

/// An agent that was killed leaves its latest steps in the log.
#[test]
fn steps_left_in_the_log_are_read_and_nothing_is_written() {
    let account = Account::new();
    let agent = account.agent();
    agent
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    write(&agent, exchanges(20));
    // As the files are without the agent, which would tidy up as it closes.
    let left = Account::new();
    std::fs::create_dir_all(left.folder()).unwrap();
    for name in [format!("{SESSION}.db"), format!("{SESSION}.db-wal")] {
        std::fs::copy(account.folder().join(&name), left.folder().join(&name)).unwrap();
    }
    let before = files(&left.folder());
    assert_eq!(before.len(), 2);
    let mut reader = left.reader();
    assert_eq!(whole(&mut reader).len(), 80);
    assert!(files(&left.folder()) == before);
    drop(reader);
    assert!(files(&left.folder()) == before);

    // Nor where all of it is in the database.
    drop(agent);
    let before = files(&account.folder());
    assert_eq!(before.len(), 1);
    assert_eq!(whole(&mut account.reader()).len(), 80);
    assert!(files(&account.folder()) == before);
}

/// The agent can take every lock while its conversation is read, and moves its
/// log under the reader, who goes on where they were.
#[test]
fn a_reader_is_never_in_the_agents_way() {
    let account = Account::new();
    let agent = account.agent();
    write(&agent, exchanges(100));
    let mut reader = account.reader();
    let (newest, more) = page(&mut reader);
    assert!(more);

    let start = 400;
    let more = numbered([asks("One more"), answers("Done")]);
    write(
        &agent,
        more.map(|(index, kind, payload)| (start + index, kind, payload)),
    );
    let (busy, moved): (i64, i64) = agent
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!((busy, moved), (0, 0));
    agent
        .execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE;")
        .unwrap();
    let mut read = whole(&mut reader);
    read.extend(newest);
    // What was added since isn't mixed in.
    assert_eq!(read.len(), 400);
    assert_eq!(read[399].id, "acp-message:step-399");
    let mut anew = whole(&mut account.reader());
    assert_eq!(anew.len(), 402);
    anew.truncate(400);
    assert_eq!(ids(&anew), ids(&read));
}

#[test]
fn another_conversation_in_its_place_is_not_read_on() {
    let account = Account::new();
    account.saved(exchanges(100));
    let mut reader = account.reader();
    page(&mut reader);
    std::fs::remove_file(account.database()).unwrap();
    let others = (0..400).map(|index| answers(&format!("Another {index}")));
    account.saved(numbered(others));
    assert_eq!(reader.page().unwrap_err(), REPLACED);
}

#[test]
fn only_the_chats_own_account_is_looked_in() {
    let account = Account::new();
    assert_eq!(
        saved_transcript(&account.launch).unwrap(),
        SavedTranscript::Missing
    );
    account.saved(exchanges(1));
    let database = account.database();
    assert_eq!(
        saved_transcript(&account.launch).unwrap(),
        SavedTranscript::Database(database.canonicalize().unwrap())
    );
    // An added account has a folder of its own.
    let mut added = account.launch.clone();
    let folder = account.root.path().join("added");
    added.recipe.arguments = vec!["--gemini_dir".into(), folder.to_str().unwrap().into()];
    assert_eq!(saved_transcript(&added).unwrap(), SavedTranscript::Missing);
    // A link leads somewhere else.
    let real = account.root.path().join("elsewhere.db");
    std::fs::rename(&database, &real).unwrap();
    std::os::unix::fs::symlink(&real, &database).unwrap();
    assert!(account.reader_fails());
    for id in ["../settings", "not-an-id"] {
        let mut launch = account.launch.clone();
        launch.session_id = Some(id.into());
        assert!(saved_transcript(&launch).is_err());
    }
}
impl Account {
    fn reader_fails(&self) -> bool {
        reader(&self.launch).map_or(true, |mut reader| reader.page().is_err())
    }
}

/// A compaction lets go of steps that `session/load` then leaves out. They
/// were said all the same.
#[test]
fn what_a_compaction_let_go_of_still_shows() {
    let account = Account::new();
    account.saved(numbered([
        asks("Say plum"),
        runs("call", "echo plum", "plum", 5),
        answers("Plum."),
    ]));
    let read = whole(&mut account.reader());
    assert_eq!(ids(&read), ["acp:1", "tool:call", "acp-message:step-2"]);
    let ItemContent::Command { output, status, .. } = &read[1].content else {
        panic!("{:?}", read[1]);
    };
    assert_eq!((output.as_str(), *status), ("plum", ToolStatus::Succeeded));
}

#[test]
fn steps_saved_in_another_way_are_refused() {
    let account = Account::new();
    account.saved(exchanges(2));
    let agent = account.agent();
    agent
        .execute_batch("UPDATE steps SET step_format = 1 WHERE idx = 6")
        .unwrap();
    drop(agent);
    assert!(account.reader().page().is_err());
}

/// `cargo test … -- --ignored --nocapture`
#[test]
#[ignore = "takes a while to write; says how long pages take"]
fn how_long_pages_of_a_large_conversation_take() {
    let account = Account::new();
    let output = "plum pear fig ".repeat(1200);
    let agent = account.agent();
    write(
        &agent,
        (0..24_000).map(|index| {
            let (kind, payload) = match index % 12 {
                0 => asks(&format!("Question {index}")),
                odd if odd % 2 == 1 => answers(&format!("Looking {index}")),
                _ => runs(&format!("call-{index}"), "cat plums", &output, 3),
            };
            (index, kind, payload)
        }),
    );
    drop(agent);
    let length = std::fs::metadata(account.database()).unwrap().len();
    let started = Instant::now();
    let mut reader = account.reader();
    page(&mut reader);
    let first = started.elapsed();
    let started = Instant::now();
    page(&mut reader);
    let next = started.elapsed();
    let rest = whole(&mut reader).len();
    println!(
        "{} MiB: first page {first:?}, next {next:?}, {rest} items to the start {:?}",
        length >> 20,
        started.elapsed()
    );
}
