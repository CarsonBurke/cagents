use super::*;
use crate::usage::store::Live;
use std::io::Write as _;

const CHAT: &str = "11111111-1111-4111-8111-111111111111";
const DAY: i64 = 86_400_000;
/// 2026-12-01T10:00:00Z.
const START: i64 = 1_796_119_200_000;

struct Fixture {
    folder: tempfile::TempDir,
    roots: Vec<Root>,
}

impl Fixture {
    fn new() -> Self {
        let folder = tempfile::tempdir().unwrap();
        let roots = ["a", "b"]
            .map(|name| Root {
                provider: Provider::Claude,
                account: format!("claude:{name}").into(),
                path: folder.path().join(name),
            })
            .to_vec();
        for root in &roots {
            std::fs::create_dir_all(root.path.join("projects/-shop")).unwrap();
        }
        Self { folder, roots }
    }

    fn counter(&self) -> Counter {
        Counter::open(&self.folder.path().join("usage.sqlite3")).unwrap()
    }

    fn transcript(&self, account: usize, name: &str) -> PathBuf {
        self.roots[account].path.join("projects/-shop").join(name)
    }

    /// Writes a response made `second` seconds after [`START`].
    fn respond(&self, account: usize, name: &str, id: &str, second: u32) {
        let path = self.transcript(account, name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut file = std::fs::File::options()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        writeln!(
            file,
            "{}",
            serde_json::json!({
                "type": "assistant",
                "timestamp": format!("2026-12-01T10:00:{second:02}.000Z"),
                "sessionId": CHAT,
                "cwd": "/shop",
                "message": {
                    "id": id,
                    "model": "claude-opus-5-6",
                    "usage": {"input_tokens": 1, "output_tokens": 10},
                },
            })
        )
        .unwrap();
    }

    fn sweep(&self, counter: &mut Counter, running: &[(&str, i64)], now_ms: i64) -> u64 {
        counter
            .sweep(
                Sweep {
                    roots: &self.roots,
                    running: running
                        .iter()
                        .map(|(session, seen)| ((*session).to_owned(), *seen))
                        .collect(),
                    now_ms,
                },
                &AtomicBool::new(false),
            )
            .unwrap();
        read(counter, now_ms)
    }
}

/// Reads all that waits, and answers how many bytes that took.
fn read(counter: &mut Counter, now_ms: i64) -> u64 {
    let mut bytes = 0;
    while let Some(read) = counter.step(now_ms, &AtomicBool::new(false)).unwrap() {
        bytes += read;
    }
    bytes
}

fn responses(counter: &mut Counter) -> u64 {
    let rows = counter.store().read(START - DAY, START + DAY).unwrap().rows;
    rows.iter().map(|row| row.responses).sum()
}

const LATER: i64 = START + 3_600_000;

#[test]
fn only_what_is_new_is_read_also_after_a_restart() {
    let fixture = Fixture::new();
    fixture.respond(0, "chat.jsonl", "one", 1);
    fixture.respond(0, "chat.jsonl", "two", 2);
    let mut counter = fixture.counter();
    assert!(fixture.sweep(&mut counter, &[], LATER) > 0);
    assert_eq!(fixture.sweep(&mut counter, &[], LATER), 0);
    assert_eq!(responses(&mut counter), 2);
    drop(counter);

    let mut counter = fixture.counter();
    let before = std::fs::metadata(fixture.transcript(0, "chat.jsonl"))
        .unwrap()
        .len();
    fixture.respond(0, "chat.jsonl", "six", 3);
    let after = std::fs::metadata(fixture.transcript(0, "chat.jsonl"))
        .unwrap()
        .len();
    assert_eq!(fixture.sweep(&mut counter, &[], LATER), after - before);
    assert_eq!(responses(&mut counter), 3);
}

#[test]
fn a_count_cut_off_between_saves_goes_on_from_the_last() {
    let fixture = Fixture::new();
    for name in ["one.jsonl", "two.jsonl", "six.jsonl"] {
        fixture.respond(0, name, name, 1);
    }
    let each = std::fs::metadata(fixture.transcript(0, "one.jsonl"))
        .unwrap()
        .len();
    let begin = |steps: &[i64]| {
        let mut counter = fixture.counter();
        counter
            .sweep(
                Sweep {
                    roots: &fixture.roots,
                    now_ms: LATER,
                    ..Sweep::default()
                },
                &AtomicBool::new(false),
            )
            .unwrap();
        for now_ms in steps {
            let read = counter.step(*now_ms, &AtomicBool::new(false)).unwrap();
            assert_eq!(read, Some(each));
        }
        counter.store().places().unwrap().len()
    };
    assert_eq!(begin(&[LATER]), 0);
    // Nothing of that was saved, so it is read again. A minute later it is
    // saved, before the next is read.
    assert_eq!(begin(&[LATER, LATER + SAVE_MS]), 1);
    let mut counter = fixture.counter();
    assert_eq!(fixture.sweep(&mut counter, &[], LATER), 2 * each);
    assert_eq!(responses(&mut counter), 3);
}

#[test]
fn a_deleted_transcript_stays_counted() {
    let fixture = Fixture::new();
    fixture.respond(0, "chat.jsonl", "one", 1);
    let mut counter = fixture.counter();
    fixture.sweep(&mut counter, &[], LATER);
    std::fs::remove_file(fixture.transcript(0, "chat.jsonl")).unwrap();
    fixture.sweep(&mut counter, &[], LATER);
    assert_eq!(responses(&mut counter), 1);
    assert!(counter.store().places().unwrap().is_empty());
}

#[test]
fn what_is_still_to_be_read_is_said() {
    let fixture = Fixture::new();
    for name in ["one.jsonl", "two.jsonl"] {
        fixture.respond(0, name, name, 1);
    }
    let mut counter = fixture.counter();
    counter
        .sweep(
            Sweep {
                roots: &fixture.roots,
                now_ms: LATER,
                ..Sweep::default()
            },
            &AtomicBool::new(false),
        )
        .unwrap();
    let progress = counter.store().progress().unwrap();
    assert_eq!((progress.left, progress.at_ms), (2, Some(LATER)));
    assert!(progress.since_ms.is_some());
    read(&mut counter, LATER);
    assert_eq!(
        counter.store().progress().unwrap(),
        Progress {
            since_ms: None,
            left: 0,
            at_ms: Some(LATER)
        }
    );
}

#[test]
fn a_copy_counts_for_the_account_it_was_made_from() {
    let fixture = Fixture::new();
    let name = format!("{CHAT}.jsonl");
    fixture.respond(0, &name, "one", 1);
    // Continued on the second account.
    fixture.respond(1, &name, "one", 1);
    fixture.respond(1, &name, "two", 2);
    let modified = |account: usize, seconds: u64| {
        std::fs::File::options()
            .append(true)
            .open(fixture.transcript(account, &name))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds))
            .unwrap();
    };
    modified(0, 1_000);
    modified(1, 2_000);
    let mut counter = fixture.counter();
    fixture.sweep(&mut counter, &[], LATER);
    let recorded = counter.store().read(START - DAY, START + DAY).unwrap();
    let mut accounts: Vec<_> = recorded
        .rows
        .iter()
        .map(|row| (recorded.accounts[&row.account].as_str(), row.responses))
        .collect();
    accounts.sort_unstable();
    assert_eq!(accounts, [("claude:a", 1), ("claude:b", 1)]);
}

#[test]
fn a_running_chat_is_counted_when_its_turn_ends() {
    let fixture = Fixture::new();
    let name = format!("{CHAT}.jsonl");
    fixture.respond(0, &name, "one", 10);
    fixture.respond(0, &format!("{CHAT}/subagents/agent-a.jsonl"), "two", 11);
    let mut counter = fixture.counter();
    fixture.sweep(&mut counter, &[(CHAT, START)], LATER);
    assert_eq!(responses(&mut counter), 0);

    let path = fixture.transcript(0, &name);
    counter
        .settle(
            &Turn {
                provider: Provider::Claude,
                session: CHAT,
                account: "claude:a",
                directory: Path::new("/shop"),
                model: "",
                counted: true,
                since: Some(Live {
                    at_ms: START,
                    ..Live::default()
                }),
                now: Live {
                    cost: Some(1_000),
                    at_ms: START + 20_000,
                    ..Live::default()
                },
            },
            Some((&fixture.roots[0], &path)),
            &AtomicBool::new(false),
        )
        .unwrap();
    read(&mut counter, LATER);
    let recorded = counter.store().read(START - DAY, START + DAY).unwrap();
    assert_eq!(recorded.rows.len(), 2);
    assert!(recorded.rows.iter().all(|row| row.reported));
    assert_eq!(recorded.reported[0].microusd, 1_000);

    // The next turn waits again.
    fixture.respond(0, &name, "six", 30);
    fixture.sweep(&mut counter, &[(CHAT, START)], LATER);
    assert_eq!(responses(&mut counter), 2);
    // Once it no longer runs, what it used is counted as it is.
    fixture.sweep(&mut counter, &[], LATER);
    assert_eq!(responses(&mut counter), 3);
}

#[test]
fn a_response_made_just_now_is_counted_a_little_later() {
    let fixture = Fixture::new();
    fixture.respond(0, "chat.jsonl", "one", 1);
    let mut counter = fixture.counter();
    fixture.sweep(&mut counter, &[], START + 2_000);
    assert_eq!(responses(&mut counter), 0);
    fixture.sweep(&mut counter, &[], START + 2_000 + SETTLING_MS);
    assert_eq!(responses(&mut counter), 1);
}

#[test]
fn an_account_whose_folder_is_missing_is_not_forgotten() {
    let fixture = Fixture::new();
    fixture.respond(0, "chat.jsonl", "one", 1);
    let mut counter = fixture.counter();
    fixture.sweep(&mut counter, &[], LATER);
    let away = fixture.folder.path().join("away");
    std::fs::rename(&fixture.roots[0].path, &away).unwrap();
    fixture.sweep(&mut counter, &[], LATER);
    std::fs::rename(&away, &fixture.roots[0].path).unwrap();
    assert_eq!(fixture.sweep(&mut counter, &[], LATER), 0);
}
