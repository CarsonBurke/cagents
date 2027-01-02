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
        // It is reached through a link on macOS.
        let path = folder.path().canonicalize().unwrap();
        let roots = ["a", "b"]
            .map(|name| Root {
                provider: Provider::Claude,
                account: format!("claude:{name}").into(),
                path: path.join(name),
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
        self.look(counter, running, now_ms);
        read(counter, now_ms)
    }

    /// Looks for what is new, and reads none of it yet.
    fn look(&self, counter: &mut Counter, running: &[(&str, i64)], now_ms: i64) {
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
    }

    fn modified(&self, account: usize, name: &str, seconds: u64) {
        std::fs::File::options()
            .append(true)
            .open(self.transcript(account, name))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds))
            .unwrap();
    }

    /// Ends a turn of the chat, which goes on as `account`.
    fn settle(&self, counter: &mut Counter, account: usize) {
        let root = &self.roots[account];
        let path = self.transcript(account, &format!("{CHAT}.jsonl"));
        let turn = Turn {
            provider: Provider::Claude,
            session: CHAT,
            account: &root.account,
            directory: Path::new("/shop"),
            model: "",
            counted: true,
            since: None,
            now: Live {
                cost: Some(1_000),
                at_ms: START + 20_000,
                ..Live::default()
            },
        };
        counter
            .settle(&turn, Some(&path), &self.roots, &AtomicBool::new(false))
            .unwrap();
    }
}

/// How many responses each account made.
fn by_account(counter: &mut Counter) -> Vec<(String, u64)> {
    let recorded = counter.store().read(START - DAY, START + DAY).unwrap();
    let mut accounts: Vec<_> = recorded
        .rows
        .iter()
        .map(|row| (recorded.accounts[&row.account].clone(), row.responses))
        .collect();
    accounts.sort_unstable();
    accounts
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
    fixture.modified(0, &name, 1_000);
    fixture.modified(1, &name, 2_000);
    let each = [("claude:a".to_owned(), 1), ("claude:b".to_owned(), 1)];
    let mut counter = fixture.counter();
    fixture.sweep(&mut counter, &[], LATER);
    assert_eq!(by_account(&mut counter), each);

    // Also where the chat ends a turn before the first is read.
    let path = fixture.folder.path().join("another.sqlite3");
    let mut counter = Counter::open(&path).unwrap();
    fixture.look(&mut counter, &[(CHAT, START)], LATER);
    fixture.settle(&mut counter, 1);
    read(&mut counter, LATER);
    assert_eq!(by_account(&mut counter), each);
}

#[test]
fn a_turn_that_moved_to_another_account_counts_for_both() {
    let fixture = Fixture::new();
    let name = format!("{CHAT}.jsonl");
    fixture.respond(0, &name, "one", 1);
    let mut counter = fixture.counter();
    fixture.sweep(&mut counter, &[(CHAT, START)], LATER);
    assert_eq!(responses(&mut counter), 0);
    assert!(counter.idle());

    fixture.respond(1, &name, "one", 1);
    fixture.respond(1, &name, "two", 2);
    fixture.settle(&mut counter, 1);
    read(&mut counter, LATER);
    let each = [("claude:a".to_owned(), 1), ("claude:b".to_owned(), 1)];
    assert_eq!(by_account(&mut counter), each);
}

#[test]
fn a_copy_written_at_the_same_time_counts_for_the_account_it_was_made_from() {
    let fixture = Fixture::new();
    let name = format!("{CHAT}/subagents/agent-a.jsonl");
    // The account with the copy is looked through first.
    for account in [1, 0] {
        fixture.respond(account, &name, "one", 1);
        fixture.modified(account, &name, 1_000);
        // File systems tell apart when files were made by some milliseconds.
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let mut counter = fixture.counter();
    fixture.sweep(&mut counter, &[], LATER);
    assert_eq!(by_account(&mut counter), [("claude:b".to_owned(), 1)]);
}

#[test]
fn copies_restored_in_another_order_count_for_the_account_that_was_first() {
    let fixture = Fixture::new();
    let name = format!("{CHAT}.jsonl");
    fixture.respond(1, &name, "one", 1);
    fixture.respond(1, &name, "two", 2);
    fixture.modified(1, &name, 2_000);
    std::thread::sleep(std::time::Duration::from_millis(50));
    fixture.respond(0, &name, "one", 1);
    fixture.modified(0, &name, 1_000);
    let mut counter = fixture.counter();
    fixture.sweep(&mut counter, &[], LATER);
    let each = [("claude:a".to_owned(), 1), ("claude:b".to_owned(), 1)];
    assert_eq!(by_account(&mut counter), each);
}

#[test]
fn the_copy_that_was_there_first_is_read_first() {
    // When the original and its copy were made and last written.
    for (case, original, copy) in [
        ("went on in the copy", (10, 20), (30, 40)),
        ("went on in the original as well", (10, 50), (30, 40)),
        ("a helper's", (10, 20), (30, 20)),
        ("a helper's, written at once", (20, 20), (30, 20)),
        ("a helper's, whose original went on", (10, 50), (30, 20)),
        ("restored, the copy first", (70, 20), (60, 40)),
        ("restored, then went on in the copy", (70, 20), (60, 80)),
    ] {
        let transcript = |account: &str, (created_ms, modified_ms)| Transcript {
            provider: Provider::Claude,
            account: account.into(),
            path: Path::new(account).join("chat.jsonl"),
            created_ms,
            modified_ms,
            len: 1,
        };
        let (original, copy) = (transcript("original", original), transcript("copy", copy));
        for found in [[&original, &copy], [&copy, &original]] {
            let ordered = find::order(found.map(Clone::clone).to_vec());
            assert_eq!(ordered, [original.clone(), copy.clone()], "{case}");
        }
    }
}

#[test]
fn a_turn_is_saved_once_it_is_read_while_more_waits() {
    let fixture = Fixture::new();
    let name = format!("{CHAT}.jsonl");
    fixture.respond(0, &name, "one", 1);
    fixture.respond(0, "other.jsonl", "two", 2);
    fixture.modified(0, &name, 1_000);
    for swept_since in [false, true] {
        let path = fixture.folder.path().join(format!("{swept_since}.sqlite3"));
        let mut counter = Counter::open(&path).unwrap();
        fixture.look(&mut counter, &[(CHAT, START)], LATER);
        fixture.settle(&mut counter, 0);
        if swept_since {
            fixture.look(&mut counter, &[(CHAT, START)], LATER);
        }
        counter.step(LATER, &AtomicBool::new(false)).unwrap();
        assert!(!counter.idle());
        let saved: Vec<_> = counter.store().places().unwrap().into_keys().collect();
        assert_eq!(saved, [fixture.transcript(0, &name)], "{swept_since}");
    }
}

#[test]
fn a_turn_does_not_wait_for_another_chats_file_of_the_same_name() {
    let fixture = Fixture::new();
    let journal = |chat: &str| format!("{chat}/subagents/workflows/run/journal.jsonl");
    fixture.respond(0, &format!("{CHAT}.jsonl"), "one", 1);
    fixture.respond(0, &journal(CHAT), "two", 2);
    fixture.respond(0, &journal("other"), "six", 3);
    let mut counter = fixture.counter();
    fixture.look(&mut counter, &[(CHAT, START)], LATER);
    fixture.settle(&mut counter, 0);
    let own = [format!("{CHAT}.jsonl"), journal(CHAT)];
    let own = own.map(|name| fixture.transcript(0, &name));
    assert_eq!(counter.ended, HashSet::from(own));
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
            Some(&path),
            &fixture.roots,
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
fn a_chat_resumed_before_its_transcript_is_read_waits_for_its_turn() {
    let fixture = Fixture::new();
    let name = format!("{CHAT}.jsonl");
    fixture.respond(0, &name, "one", 1);
    let mut counter = fixture.counter();
    fixture.respond(0, &name, "two", 19);
    fixture.look(&mut counter, &[], LATER);
    // It is only now known to run. The first response was there before that.
    counter.resumed([(CHAT.to_owned(), START + 10_000 + SETTLING_MS)]);
    read(&mut counter, LATER);
    assert_eq!(responses(&mut counter), 1);

    let turn = Turn {
        provider: Provider::Claude,
        session: CHAT,
        account: "claude:a",
        directory: Path::new("/shop"),
        model: "",
        counted: true,
        since: Some(Live {
            at_ms: START + 10_000,
            ..Live::default()
        }),
        now: Live {
            cost: Some(1_000),
            at_ms: START + 20_000,
            ..Live::default()
        },
    };
    let path = fixture.transcript(0, &name);
    counter
        .settle(&turn, Some(&path), &fixture.roots, &AtomicBool::new(false))
        .unwrap();
    read(&mut counter, LATER);
    let recorded = counter.store().read(START - DAY, START + DAY).unwrap();
    let mut rows: Vec<_> = recorded
        .rows
        .iter()
        .map(|row| (row.reported, row.responses))
        .collect();
    rows.sort_unstable();
    assert_eq!(rows, [(false, 1), (true, 1)]);
}

#[test]
fn a_turn_is_read_when_it_ends_also_through_a_link() {
    for folder in [None, Some("projects")] {
        let fixture = Fixture::new();
        let mut linked = fixture.roots[0].path.clone();
        linked.extend(folder);
        let kept = fixture.folder.path().join("kept");
        std::fs::rename(&linked, &kept).unwrap();
        std::os::unix::fs::symlink(&kept, &linked).unwrap();

        fixture.respond(0, &format!("{CHAT}.jsonl"), "one", 1);
        let mut counter = fixture.counter();
        fixture.sweep(&mut counter, &[(CHAT, START)], LATER);
        assert_eq!(responses(&mut counter), 0);
        fixture.settle(&mut counter, 0);
        read(&mut counter, LATER);
        assert_eq!(responses(&mut counter), 1, "{folder:?}");
    }
}

#[test]
fn helpers_behind_a_link_count_only_where_they_are_kept() {
    let fixture = Fixture::new();
    fixture.respond(0, &format!("{CHAT}.jsonl"), "one", 1);
    fixture.respond(1, &format!("{CHAT}/subagents/agent-a.jsonl"), "two", 2);
    let [linked, kept] = [0, 1].map(|account| fixture.transcript(account, CHAT));
    std::os::unix::fs::symlink(kept, linked).unwrap();
    let mut counter = fixture.counter();
    fixture.look(&mut counter, &[(CHAT, START)], LATER);
    fixture.settle(&mut counter, 0);
    read(&mut counter, LATER);
    let each = [("claude:a".to_owned(), 1), ("claude:b".to_owned(), 1)];
    assert_eq!(by_account(&mut counter), each);
}

#[test]
fn a_folder_that_accounts_share_counts_for_the_first() {
    let fixture = Fixture::new();
    let [linked, kept] = [0, 1].map(|account| fixture.roots[account].path.join("projects"));
    std::fs::remove_dir_all(&linked).unwrap();
    std::os::unix::fs::symlink(kept, linked).unwrap();
    fixture.respond(1, &format!("{CHAT}.jsonl"), "one", 1);
    for ended in [false, true] {
        let path = fixture.folder.path().join(format!("{ended}.sqlite3"));
        let mut counter = Counter::open(&path).unwrap();
        if ended {
            fixture.sweep(&mut counter, &[(CHAT, START)], LATER);
            assert_eq!(responses(&mut counter), 0);
            fixture.settle(&mut counter, 1);
            read(&mut counter, LATER);
        } else {
            fixture.sweep(&mut counter, &[], LATER);
        }
        let first = [("claude:a".to_owned(), 1)];
        assert_eq!(by_account(&mut counter), first, "{ended}");
    }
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

#[test]
fn held_running_transcripts_are_not_reread_until_until_ms_advances() {
    let fixture = Fixture::new();
    let name = format!("{CHAT}.jsonl");
    let helper = format!("{CHAT}/subagents/agent-a.jsonl");
    fixture.respond(0, &name, "one", 1);
    fixture.respond(0, &helper, "two", 2);
    // Append ~256 KiB of additional lines after the held response so any
    // repeated read would read tens or hundreds of kilobytes per sweep.
    for index in 3..500u32 {
        fixture.respond(0, &name, &format!("extra-{index}"), 5);
    }

    let mut counter = fixture.counter();
    // First sweep discovers the held record once and stops.
    fixture.look(&mut counter, &[(CHAT, START)], LATER);
    assert!(!counter.idle());
    read(&mut counter, LATER);
    assert_eq!(responses(&mut counter), 0);

    // Subsequent sweeps while the chat is still running and unsettled must
    // schedule ZERO steps — even as the transcript grows further.
    for step in 0..10 {
        fixture.respond(0, &name, &format!("live-{step}"), 10);
        fixture.look(
            &mut counter,
            &[(CHAT, START)],
            LATER + step as i64 * 300_000,
        );
        assert!(
            counter.idle(),
            "held transcript was re-queued on sweep {step} before until_ms advanced"
        );
    }

    // Once the turn settles past the held records' timestamps, they are queued
    // and counted immediately.
    fixture.settle(&mut counter, 0);
    assert!(!counter.idle());
    read(&mut counter, LATER + 3_000_000);
    assert!(responses(&mut counter) > 0);

    // A later response past `settled` is held once, skipped on repeat sweeps,
    // and counted once the chat stops running.
    fixture.respond(0, &name, "after-settle", 30);
    fixture.look(&mut counter, &[(CHAT, START)], LATER + 3_300_000);
    assert!(!counter.idle());
    read(&mut counter, LATER + 3_300_000);
    fixture.look(&mut counter, &[(CHAT, START)], LATER + 3_600_000);
    assert!(counter.idle(), "held post-settle record must not re-queue");

    let before_stop = responses(&mut counter);
    fixture.sweep(&mut counter, &[], LATER + 3_900_000);
    assert_eq!(responses(&mut counter), before_stop + 1);
}

#[test]
fn held_large_transcript_reads_zero_bytes_on_subsequent_sweeps() {
    let fixture = Fixture::new();
    let name = format!("{CHAT}.jsonl");
    // Build a >2 MiB transcript (exceeding UNCACHE and the old 1 MiB CHUNK)
    // whose first record is already past `until_ms` for the running chat.
    fixture.respond(0, &name, "held-first", 1);
    let path = fixture.transcript(0, &name);
    {
        let mut file = std::fs::File::options().append(true).open(&path).unwrap();
        let padding = "x".repeat(4096);
        for index in 0..550u32 {
            writeln!(
                file,
                "{}",
                serde_json::json!({
                    "type": "user",
                    "timestamp": "2026-12-01T10:00:05.000Z",
                    "sessionId": CHAT,
                    "message": { "content": format!("{index}-{padding}") },
                })
            )
            .unwrap();
        }
    }
    assert!(std::fs::metadata(&path).unwrap().len() > 2 * 1024 * 1024);

    let mut counter = fixture.counter();
    // Initial sweep inspects at most one 64 KiB chunk (16x less than the old
    // 1 MiB chunk) and remembers the held timestamp.
    let initial_bytes = fixture.sweep(&mut counter, &[(CHAT, START)], LATER);
    assert_eq!(initial_bytes, 0);

    // 20 subsequent sweeps while the chat runs must not queue or open the file.
    #[cfg(target_os = "linux")]
    let rchar = || -> Option<u64> {
        let text = std::fs::read_to_string("/proc/self/io").ok()?;
        text.lines()
            .find_map(|line| line.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
    };
    #[cfg(target_os = "linux")]
    let before_rchar = rchar();

    for step in 1..=20 {
        fixture.look(&mut counter, &[(CHAT, START)], LATER + step * 300_000);
        assert!(
            counter.idle(),
            "sweep {step} re-queued held >2 MiB transcript"
        );
        assert_eq!(read(&mut counter, LATER + step * 300_000), 0);
    }

    #[cfg(target_os = "linux")]
    if let (Some(before), Some(after)) = (before_rchar, rchar()) {
        // Only tiny SQLite progress updates + directory reads occur; before the
        // fix, 20 sweeps of a 2 MiB held file read >20 MiB (>20_000_000 bytes).
        assert!(
            after.saturating_sub(before) < 256 * 1024,
            "unexpected rchar delta across 20 sweeps of held >2 MiB transcript: {} bytes",
            after.saturating_sub(before)
        );
    }

    // Also confirm `mark_hosted` only confirms indexed conversations.
    assert!(
        counter
            .store()
            .mark_hosted([(Provider::Claude, CHAT)])
            .unwrap()
            .is_empty(),
        "unindexed conversation must not be confirmed yet"
    );
    fixture.settle(&mut counter, 0);
    read(&mut counter, LATER + 7_000_000);
    assert_eq!(responses(&mut counter), 1);
    assert_eq!(
        counter
            .store()
            .mark_hosted([(Provider::Claude, CHAT)])
            .unwrap(),
        vec![(Provider::Claude, CHAT.to_owned())]
    );
}
