use super::*;

fn opening_item(id: &str, text: &str) -> Item {
    Item {
        role: Role::User,
        ..history_item(id, text)
    }
}

#[test]
fn a_delivery_rewritten_live_keeps_its_place_and_when_it_arrived() {
    let report = |body: &str, at| Item {
        id: "turn/subagent-completed-child-turn".into(),
        role: Role::User,
        content: ItemContent::Delivery {
            kind: crate::chat::DeliveryKind::Report,
            from: String::new(),
            sender: "child".into(),
            summary: String::new(),
            body: body.into(),
        },
        started_at: None,
        at,
    };
    let mut store = Store::new().unwrap();
    store
        .apply(Event::LatestHistory {
            items: vec![
                history_item("before", "Started the review"),
                report("", Some(1_000)),
                history_item("after", "Read the report"),
            ],
            has_earlier: false,
            unfetched: None,
        })
        .unwrap();
    store
        .apply(Event::Item(report("Fixed the leak.", None)))
        .unwrap();
    let window = store.window().unwrap();
    let ids: Vec<_> = window.items.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(
        ids,
        ["before", "turn/subagent-completed-child-turn", "after"]
    );
    let filled = &window.items[1];
    assert_eq!(filled.at, Some(1_000));
    assert!(
        matches!(&filled.content, ItemContent::Delivery { body, .. } if body == "Fixed the leak.")
    );
}

#[test]
fn partial_history_does_not_turn_a_live_prompt_into_the_opening() {
    use crate::chat::OpeningTitle;

    let mut store = Store::new().unwrap();
    assert_eq!(
        store
            .apply(Event::LatestHistory {
                items: vec![opening_item("recent", "Check the sidebar layout")],
                has_earlier: true,
                unfetched: None,
            })
            .unwrap(),
        [Event::HistoryRecovered]
    );
    assert!(
        store
            .apply(Event::Item(opening_item("live", "Now run the tests")))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .apply(Event::History {
                items: vec![history_item("old", "Earlier assistant message")],
                has_earlier: false,
                unfetched: None,
            })
            .unwrap(),
        [
            Event::OpeningTitle(OpeningTitle::Prompt("Check the sidebar layout".into())),
            Event::HistoryRecovered
        ]
    );
    assert!(
        store
            .apply(Event::Item(opening_item("next", "Commit the changes")))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_corrupt_courier_candidate_does_not_block_its_batch() {
    let mut store = Store::new().unwrap();
    for id in ["bad-metadata", "bad-length", "missing-text", "healthy"] {
        store
            .put(opening_item(id, "Release approved."), false)
            .unwrap();
    }
    store
        .db
        .execute(
            "UPDATE items SET metadata=x'FF' WHERE id='bad-metadata'",
            [],
        )
        .unwrap();
    store
        .db
        .execute(
            "UPDATE items SET len0=?1 WHERE id='bad-length'",
            [super::super::FRAME_LIMIT + 1],
        )
        .unwrap();
    store
        .db
        .execute("DELETE FROM chunks WHERE id='missing-text'", [])
        .unwrap();
    let pending = [
        "bad-metadata",
        "bad-length",
        "missing-text",
        "healthy",
        "missing",
    ]
    .map(String::from)
    .into_iter()
    .collect();
    let mut checked = Vec::new();
    let items = store
        .reader()
        .unwrap()
        .receipt_candidates(&pending, &mut checked)
        .unwrap();
    assert_eq!(checked.into_iter().collect::<HashSet<_>>(), pending);
    let [healthy] = items.as_slice() else {
        panic!("expected only the healthy candidate, got {items:?}");
    };
    assert_eq!(healthy.id, "healthy");
    assert_eq!(
        healthy.content,
        opening_item("healthy", "Release approved.").content,
    );
}

#[test]
fn live_opening_requires_coverage_for_the_current_session() {
    use crate::chat::OpeningTitle;

    let session = |id: &str| Event::Session {
        id: id.into(),
        title: None,
    };
    let mut store = Store::new().unwrap();
    assert!(
        store
            .apply(Event::OpeningHistoryComplete)
            .unwrap()
            .is_empty()
    );
    store.apply(session("new")).unwrap();
    assert_eq!(
        store
            .apply(Event::Item(opening_item("first", "Design the sidebar")))
            .unwrap(),
        [Event::OpeningTitle(OpeningTitle::Prompt(
            "Design the sidebar".into()
        ))]
    );
    store.apply(session("resumed")).unwrap();
    assert!(
        store
            .apply(Event::Item(opening_item("unknown", "Now run the tests")))
            .unwrap()
            .is_empty()
    );
    store
        .apply(Event::LatestHistory {
            items: vec![],
            has_earlier: false,
            unfetched: None,
        })
        .unwrap();
    assert_eq!(
        store
            .apply(Event::Item(opening_item("known", "Review the design")))
            .unwrap(),
        [Event::OpeningTitle(OpeningTitle::Prompt(
            "Review the design".into()
        ))]
    );
    store
        .apply(Event::Reset {
            reason: "New conversation".into(),
        })
        .unwrap();
    assert!(
        store
            .apply(Event::Item(opening_item("after-reset", "Run the checks")))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn startup_cache_write_failure_retries_the_same_event_after_repair() {
    let mut store = Store::new().unwrap();
    let event = Event::History {
        items: vec![history_item("saved", "The exact saved body")],
        has_earlier: false,
        unfetched: None,
    };
    store.read_only_for_test().unwrap();
    assert!(matches!(
        store.apply_for_start(event.clone()),
        Err(crate::chat::protocol::SetupError::Unavailable(_))
    ));
    store.db.pragma_update(None, "query_only", false).unwrap();
    store.apply_for_start(event).unwrap();
    assert_eq!(store.window().unwrap().items[0].id, "saved");
    assert_copy(&store, "saved", "The exact saved body");
}

#[test]
fn startup_invalid_delta_and_sqlite_constraint_are_not_resource_failures() {
    let mut store = Store::new().unwrap();
    store
        .apply(Event::Item(history_item("text", "saved")))
        .unwrap();
    store
        .apply(Event::Item(Item {
            id: "tool".into(),
            role: Role::Assistant,
            started_at: None,
            at: None,
            content: ItemContent::Tool {
                name: "exec".into(),
                input: String::new(),
                output: String::new(),
                status: crate::chat::ToolStatus::Running,
            },
        }))
        .unwrap();
    for (id, offset) in [("text", 0), ("tool", 1)] {
        assert!(matches!(
            store.apply_for_start(Event::OutputDelta {
                id: id.into(),
                offset,
                delta: "invalid continuation".into(),
            }),
            Err(crate::chat::protocol::SetupError::Invalid(_))
        ));
    }
    store
        .db
        .execute_batch(
            "CREATE TRIGGER refuse_item BEFORE INSERT ON items BEGIN
                 SELECT RAISE(ABORT, 'fixture constraint'); END;",
        )
        .unwrap();
    assert!(matches!(
        store.apply_for_start(Event::Item(history_item("rejected", "body"))),
        Err(crate::chat::protocol::SetupError::Invalid(_))
    ));
}

use crate::chat::Role;
use std::os::unix::fs::PermissionsExt;

fn wal_bytes(store: &Store) -> u64 {
    match fs::metadata(store.directory().join("transcript.sqlite-wal")) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => panic!("WAL observation failed: {error}"),
    }
}

#[test]
#[cfg(target_os = "linux")]
#[ignore = "I/O measurement; run individually with a disk-backed /var/tmp"]
fn measure_disk_writes_per_streamed_turn() {
    fn io_bytes() -> (u64, u64) {
        let contents = fs::read_to_string("/proc/thread-self/io").unwrap();
        let value = |key| {
            contents
                .lines()
                .find_map(|line| line.strip_prefix(key))
                .unwrap()
                .trim()
                .parse::<u64>()
                .unwrap()
        };
        (value("wchar:"), value("write_bytes:"))
    }

    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let delta = "A streamed fragment of an answer";
    for gathers in [false, true] {
        for visible in [false, true] {
            let mut store = Store::at(root.path().to_owned()).unwrap();
            store.gathers = gathers;
            let synchronous: u32 = store
                .db
                .pragma_query_value(None, "synchronous", |row| row.get(0))
                .unwrap();
            assert_eq!(synchronous, 0);
            store.settle().unwrap();
            let before = io_bytes();
            // Eight provider deltas per 50 ms presentation tick, 128 ticks.
            // A hidden window does not request intermediate presentations.
            for _ in 0..128 {
                for _ in 0..8 {
                    store
                        .apply(Event::TextDelta {
                            id: "answer".into(),
                            role: Role::Assistant,
                            thinking: false,
                            delta: delta.into(),
                        })
                        .unwrap();
                }
                if visible {
                    store.window().unwrap();
                }
            }
            store
                .apply(Event::TurnFinished {
                    key: None,
                    outcome: crate::notifications::Kind::Succeeded,
                })
                .unwrap();
            let after = io_bytes();
            assert_eq!(wal_bytes(&store), 0);
            let expected = delta.repeat(1024);
            assert_eq!(
                store.field("answer", 0, 0, expected.len()).unwrap(),
                expected.as_bytes()
            );
            eprintln!(
                "gathers={gathers} visible={visible}: {} transcript bytes, {} write syscall bytes, {} write_bytes",
                delta.len() * 1024,
                after.0 - before.0,
                after.1 - before.1,
            );
        }
    }
}

fn assert_copy(store: &Store, id: &str, expected: &str) {
    let source = store.copy_parent_source(id).unwrap().unwrap();
    let mut copied = String::new();
    loop {
        let page = store.text_copy(&source, copied.len() as u64).unwrap();
        copied.push_str(&page.text);
        if page.done {
            break;
        }
    }
    assert_eq!(copied, expected);
}

#[test]
fn repeated_large_rewrites_bound_retained_wal_without_changing_transcript() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::at(root.path().to_owned()).unwrap();
    for revision in 0..64 {
        let body = format!("{revision}:{}", "x".repeat(1024 * 1024));
        store
            .apply(Event::Item(history_item("same", &body)))
            .unwrap();
        let bytes = wal_bytes(&store);
        assert!(
            bytes <= WAL_LIMIT,
            "rewrite {revision} retained {bytes} WAL bytes"
        );
        assert_eq!(
            store.field("same", 0, 0, body.len()).unwrap(),
            body.as_bytes()
        );
        assert_copy(&store, "same", &body);
    }
    for (pragma, expected) in [
        ("synchronous", 0),
        ("cache_size", -PAGE_CACHE_BYTES / 1024),
        ("wal_autocheckpoint", 256),
        ("journal_size_limit", WAL_LIMIT as i64),
        ("temp_store", 2),
    ] {
        let actual: i64 = store
            .db
            .pragma_query_value(None, pragma, |row| row.get(0))
            .unwrap();
        assert_eq!(actual, expected, "{pragma}");
    }
}

fn page_cache_bytes(store: &Store) -> i64 {
    let (mut current, mut highwater) = (0, 0);
    // SAFETY: the handle belongs to the store's open connection, which
    // outlives this call.
    let status = unsafe {
        rusqlite::ffi::sqlite3_db_status(
            store.db.handle(),
            rusqlite::ffi::SQLITE_DBSTATUS_CACHE_USED,
            &mut current,
            &mut highwater,
            0,
        )
    };
    assert_eq!(status, rusqlite::ffi::SQLITE_OK);
    i64::from(current)
}

#[test]
fn a_finished_turn_empties_the_wal_and_the_page_cache() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::at(root.path().to_owned()).unwrap();
    store
        .apply(Event::Item(history_item("answer", &"text ".repeat(4096))))
        .unwrap();
    assert!(wal_bytes(&store) > 0);
    let finished = || Event::TurnFinished {
        key: None,
        outcome: crate::notifications::Kind::Succeeded,
    };
    // A reader's snapshot keeps the WAL; finishing the turn still succeeds.
    let reader = Connection::open(store.directory().join("transcript.sqlite")).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    reader
        .query_row("SELECT count(*) FROM chunks", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap();
    let events = store.apply(finished()).unwrap();
    assert!(matches!(events.as_slice(), [Event::TurnFinished { .. }]));
    assert!(wal_bytes(&store) > 0);
    drop(reader);
    store.apply(finished()).unwrap();
    assert_eq!(wal_bytes(&store), 0);
    store
        .apply(Event::Item(history_item(
            "more",
            &"more ".repeat(256 * 1024),
        )))
        .unwrap();
    let written = page_cache_bytes(&store);
    store.apply(finished()).unwrap();
    // Other tests' connections share the cache and may shrink it too, so
    // only the settled size is pinned.
    let settled = page_cache_bytes(&store);
    eprintln!("page cache: {written} bytes after writing, {settled} after the turn");
    assert!(settled <= 64 * 1024, "{settled}");
    assert_copy(&store, "answer", &"text ".repeat(4096));
}

#[test]
fn streamed_text_is_written_once_its_turn_or_provider_ends() {
    let turn_ends = |store: &mut Store| {
        let finished = Event::TurnFinished {
            key: None,
            outcome: crate::notifications::Kind::Succeeded,
        };
        store.apply(finished).unwrap();
    };
    let provider_ends = |store: &mut Store| store.stop_gathering().unwrap();
    for end in [turn_ends, provider_ends] {
        let mut store = Store::new().unwrap();
        store.settle().unwrap();
        for _ in 0..200 {
            store
                .apply(Event::TextDelta {
                    id: "answer".into(),
                    role: Role::Assistant,
                    thinking: false,
                    delta: "word ".into(),
                })
                .unwrap();
            // As someone who watches the answer has it written.
            store.flush_pending().unwrap();
        }
        assert_eq!(wal_bytes(&store), 0);
        end(&mut store);
        assert!(store.db.is_autocommit(), "a transaction is left open");
        assert_eq!(wal_bytes(&store), 0);
        let expected = "word ".repeat(200);
        assert_eq!(
            store.field("answer", 0, 0, expected.len()).unwrap(),
            expected.as_bytes()
        );
    }
}

#[test]
fn large_commit_wal_held_by_a_reader_is_trimmed_when_a_pending_write_flushes() {
    let more = Event::TextDelta {
        id: "pinned".into(),
        role: Role::Assistant,
        thinking: false,
        delta: " more".into(),
    };
    for (pending, added) in [(more, " more"), (running_command("call", "ls -l"), "")] {
        let root = tempfile::tempdir().unwrap();
        let mut store = Store::at(root.path().to_owned()).unwrap();
        store.apply(running_command("call", "ls")).unwrap();
        let large = "large 🦀\n".repeat(1024 * 1024);
        store
            .apply(Event::Item(history_item("large", &large)))
            .unwrap();
        assert!(wal_bytes(&store) <= WAL_LIMIT);
        // A reader snapshot keeps the checkpoint from resetting the WAL.
        let reader = Connection::open(store.directory().join("transcript.sqlite")).unwrap();
        reader.execute_batch("BEGIN").unwrap();
        reader
            .query_row("SELECT count(*) FROM chunks", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
        let mut pinned = "p".repeat(2 * 1024 * 1024);
        store
            .apply(Event::Item(history_item("pinned", &pinned)))
            .unwrap();
        let held = wal_bytes(&store);
        assert!(held > WAL_LIMIT);
        drop(reader);
        store.apply(pending).unwrap();
        assert_eq!(wal_bytes(&store), held);
        store.flush_pending().unwrap();
        assert!(store.pending_warning.is_none());
        assert!(wal_bytes(&store) <= WAL_LIMIT);
        pinned.push_str(added);
        assert_copy(&store, "large", &large);
        assert_copy(&store, "pinned", &pinned);
    }
}

#[test]
fn buffered_oversized_text_records_notice_without_error_regardless_of_who_flushes() {
    let reloaded = Store::at(std::env::temp_dir()).unwrap();
    let readers: [fn(&mut Store, &Store); 4] = [
        |_, _| {}, // The next apply flushes the text.
        |store, _| {
            store.unread(&[]).unwrap();
        },
        |store, _| {
            store.window().unwrap();
        },
        |store, reloaded| {
            store.is_covered_by(reloaded).unwrap();
        },
    ];
    for read in readers {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        let delta = Event::TextDelta {
            id: "x".repeat(METADATA_LIMIT + 1),
            role: Role::Assistant,
            thinking: false,
            delta: "text".into(),
        };
        assert!(store.apply(delta).unwrap().is_empty());
        read(&mut store, &reloaded);

        assert!(
            store
                .apply(Event::OpeningHistoryComplete)
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .apply(Event::OpeningHistoryComplete)
                .unwrap()
                .is_empty()
        );
        let window = store.window().unwrap();
        assert_eq!(window.items.len(), 1);
        assert_eq!(window.items[0].role, Role::System);
        assert!(
            matches!(
                &window.items[0].content,
                ItemContent::Delivery {
                    kind: DeliveryKind::Notice,
                    from,
                    sender,
                    summary,
                    body,
                } if from.is_empty()
                    && sender.is_empty()
                    && summary == "A message here was too large to show"
                    && body.is_empty()
            ),
            "{:?}",
            window.items[0]
        );
    }
}

#[test]
fn buffered_deferred_warning_is_published_once_on_next_apply() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    store.defer_text_warning_for_test("buffered cache warning");
    let events = store.apply(Event::OpeningHistoryComplete).unwrap();
    assert!(matches!(
        events.as_slice(),
        [Event::Error { message, fatal: false }] if message == "buffered cache warning"
    ));
    assert!(
        store
            .apply(Event::OpeningHistoryComplete)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn diagnostic_backing_keeps_aggregate_disk_and_cache_limits_across_writes() {
    let mut store = Store::diagnostic_backing().unwrap();
    for revision in 0..4 {
        let body = format!("{revision}:{}", "x".repeat(1024 * 1024));
        store.put(history_item("same", &body), false).unwrap();
    }
    let mode: String = store
        .db
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "delete");
    for (pragma, expected) in [
        ("page_size", 4096i64),
        ("max_page_count", 3072),
        ("cache_size", -256),
        ("mmap_size", 0),
        ("journal_size_limit", 0),
        ("temp_store", 2),
    ] {
        let actual: i64 = store
            .db
            .pragma_query_value(None, pragma, |row| row.get(0))
            .unwrap();
        assert_eq!(actual, expected, "{pragma}");
    }
    assert!(!store.directory().join("transcript.sqlite-wal").exists());
    assert!(!store.directory().join("transcript.sqlite-shm").exists());
}

#[test]
fn dropping_a_store_removes_ordinary_cache_but_preserves_unretired_actor_evidence() {
    use std::fs::OpenOptions;

    let root = tempfile::tempdir().unwrap();
    let ordinary = Store::at(root.path().to_owned()).unwrap();
    let ordinary_directory = ordinary.directory().to_owned();
    drop(ordinary);
    assert!(!ordinary_directory.exists());

    let runtime = tempfile::tempdir().unwrap();
    let mut retained = Store::at(root.path().to_owned()).unwrap();
    let transcript_directory = retained.directory().to_owned();
    let retained_directory = retained
        .retained_directory_at(runtime.path())
        .unwrap()
        .to_owned();
    assert!(transcript_directory.join("transcript.sqlite").is_file());
    assert!(!retained_directory.join("transcript.sqlite").exists());
    for directory in [&transcript_directory, &retained_directory] {
        assert_eq!(
            directory.metadata().unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    let mut journal = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(retained_directory.join("actor-journal.sqlite"))
        .unwrap();
    let retention =
        crate::transcript_cache::ActorJournalRetention::create(&retained_directory, &journal)
            .unwrap();
    journal
        .write_all(b"accepted input and unacknowledged outcome")
        .unwrap();
    journal.sync_all().unwrap();
    drop(journal);
    // An unrelated fork duplicates the lease description until exec. It
    // cannot extend Store ownership after the reducer has been dropped.
    let unrelated_fork = retained
        .retained_directory
        .as_ref()
        .unwrap()
        ._lease
        .try_clone()
        .unwrap();
    drop(retained);
    assert!(!transcript_directory.exists());
    assert_eq!(
        fs::read(retained_directory.join("actor-journal.sqlite")).unwrap(),
        b"accepted input and unacknowledged outcome"
    );
    assert_eq!(
        crate::transcript_cache::sweep(runtime.path())
            .unwrap()
            .count,
        0
    );

    // Only the journal owner can assert retirement/drain. Dropping Store
    // releases the lease, so its exact permit allows a later sweep.
    retention.allow_removal().unwrap();
    assert_eq!(
        crate::transcript_cache::sweep(runtime.path())
            .unwrap()
            .count,
        1
    );
    assert!(!retained_directory.exists());
    drop(unrelated_fork);
}

#[test]
fn dropping_a_store_reclaims_an_exactly_retired_actor_journal() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::at(root.path().to_owned()).unwrap();
    let directory = store.retained_directory_at(root.path()).unwrap().to_owned();
    let journal = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(directory.join("actor-journal.sqlite"))
        .unwrap();
    let retention =
        crate::transcript_cache::ActorJournalRetention::create(&directory, &journal).unwrap();
    retention.allow_removal().unwrap();
    drop(journal);
    drop(store);
    assert!(!directory.exists());
}

#[test]
fn history_coverage_checks_hidden_rows_and_every_chunk_not_only_the_window() {
    let old = history_item("old-page", "older cached page");
    let large = history_item("large-tail", &"x".repeat(4 * 1024 * 1024));
    let mut resident = Store::new().unwrap();
    resident
        .apply(Event::History {
            items: vec![old.clone(), large.clone()],
            has_earlier: false,
            unfetched: None,
        })
        .unwrap();
    let window = resident.window().unwrap();
    assert!(
        window
            .items
            .iter()
            .all(|item| !item.id.starts_with("old-page"))
    );
    let empty = Store::new().unwrap();
    assert!(!resident.is_covered_by(&empty).unwrap());
    let mut missing_old = Store::new().unwrap();
    missing_old
        .apply(Event::History {
            items: vec![large.clone()],
            has_earlier: false,
            unfetched: None,
        })
        .unwrap();
    assert!(!resident.is_covered_by(&missing_old).unwrap());
    let mut changed = large.clone();
    if let ItemContent::Text { text, .. } = &mut changed.content {
        text.replace_range(..1, "y");
    }
    let mut changed_hidden_chunk = Store::new().unwrap();
    changed_hidden_chunk
        .apply(Event::History {
            items: vec![old.clone(), changed],
            has_earlier: false,
            unfetched: None,
        })
        .unwrap();
    assert!(!resident.is_covered_by(&changed_hidden_chunk).unwrap());
    let mut reordered = Store::new().unwrap();
    reordered
        .apply(Event::History {
            items: vec![large.clone(), old.clone()],
            has_earlier: false,
            unfetched: None,
        })
        .unwrap();
    assert!(!resident.is_covered_by(&reordered).unwrap());
    let mut unchanged = Store::new().unwrap();
    unchanged
        .apply(Event::History {
            items: vec![
                old,
                large,
                history_item("additional", "new provider history"),
            ],
            has_earlier: false,
            unfetched: None,
        })
        .unwrap();
    assert!(resident.is_covered_by(&unchanged).unwrap());
}

#[test]
fn history_coverage_preserves_child_payload_outside_parent_sql_rows() {
    let parent = history_item("parent", "saved parent body");
    let mut resident = Store::new().unwrap();
    let mut reloaded = Store::new().unwrap();
    for store in [&mut resident, &mut reloaded] {
        store
            .apply(Event::History {
                items: vec![parent.clone()],
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
    }
    assert!(resident.is_covered_by(&reloaded).unwrap());
    assert!(!resident.child_files_seen);
    assert!(!resident.file_index_incomplete);
    resident.presented_children.insert(
        "retained-child".into(),
        vec![std::sync::Arc::new(history_item(
            "child-item",
            "child payload is outside the parent SQL coverage",
        ))],
    );
    assert!(!resident.is_covered_by(&reloaded).unwrap());
}

#[test]
fn output_for_an_uncacheable_identity_records_notice_without_error() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    let id = "x".repeat(METADATA_LIMIT + 1);
    let item = Item {
        id: id.clone(),
        role: Role::Assistant,
        started_at: None,
        at: None,
        content: ItemContent::Tool {
            name: "tool".into(),
            input: String::new(),
            output: "begin".into(),
            status: crate::chat::ToolStatus::Running,
        },
    };
    assert!(store.apply(Event::Item(item.clone())).unwrap().is_empty());
    assert!(
        store
            .apply(Event::OutputDelta {
                id: id.clone(),
                offset: 5,
                delta: " tail".into()
            })
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .apply(Event::ToolInputDelta {
                id: id.clone(),
                offset: 0,
                delta: "{}".into()
            })
            .unwrap()
            .is_empty()
    );
    // Re-applying the same oversized item flushes the buffered input delta
    // without duplicating the inline notice or reporting an error.
    assert!(store.apply(Event::Item(item)).unwrap().is_empty());
    assert!(
        store
            .apply(Event::Item(history_item("later", "provider still alive")))
            .unwrap()
            .is_empty()
    );
    let window = store.window().unwrap();
    assert_eq!(window.items.len(), 2);
    assert_eq!(window.items[0].role, Role::System);
    assert!(
        matches!(
            &window.items[0].content,
            ItemContent::Delivery {
                kind: DeliveryKind::Notice,
                from,
                sender,
                summary,
                body,
            } if from.is_empty()
                && sender.is_empty()
                && summary == "A tool call here was too large to show"
                && body.is_empty()
        ),
        "{:?}",
        window.items[0]
    );
    assert_eq!(window.items[1].id, "later");
    // Removing the original oversized ID also removes its inline notice.
    assert!(
        store
            .apply(Event::ItemsRemoved { ids: vec![id] })
            .unwrap()
            .is_empty()
    );
    let window = store.window().unwrap();
    assert_eq!(window.items.len(), 1);
    assert_eq!(window.items[0].id, "later");
}

/// Gives a store the events of each frame a fresh Claude conversation in
/// `folder` streams.
fn claude_stream(folder: &std::path::Path) -> impl FnMut(&mut Store, serde_json::Value) {
    use crate::chat::protocol::claude;
    use serde_json::json;

    let (spec, mut adapter) = claude::create(&crate::chat::Launch {
        provider: crate::agent::Provider::Claude,
        recipe: crate::model::LaunchRecipe {
            program: "claude".into(),
            arguments: Vec::new(),
            working_directory: folder.into(),
            environment: [(
                "CLAUDE_CONFIG_DIR".into(),
                folder.to_string_lossy().into_owned(),
            )]
            .into(),
            unset_environment: Default::default(),
        },
        session_id: None,
        draft_model: None,
    })
    .unwrap();
    let initialize = adapter.initialize().unwrap();
    let response = adapter
        .receive(json!({"type":"control_response","response":{
            "subtype":"success","request_id":initialize.writes[0]["request_id"],"response":{}
        }}))
        .unwrap();
    assert!(response.events.contains(&Event::Ready(true)));
    let session_id = spec
        .arguments
        .iter()
        .find_map(|argument| argument.strip_prefix("--session-id="))
        .expect("fresh Claude launch must specify its session")
        .to_owned();
    move |store, event| {
        let frame = json!({"type":"stream_event","session_id":session_id,"event":event});
        let step = adapter.receive(frame).unwrap();
        assert!(step.events.iter().any(|event| matches!(event,
            Event::Session { id, title: None } if *id == session_id
        )));
        for event in step.events {
            store.apply(event).unwrap();
        }
    }
}

fn replay_claude_tool_input(bytes: usize) {
    use serde_json::json;

    let mut store = Store::new().unwrap();
    let fixture = tempfile::tempdir().unwrap();
    let mut apply = claude_stream(fixture.path());
    let input = format!(r#"{{"text":"{}"}}"#, "x".repeat(bytes - 11));
    assert_eq!(input.len(), bytes);
    apply(
        &mut store,
        json!({"type":"message_start","message":{"id":"m"}}),
    );
    apply(
        &mut store,
        json!({"type":"content_block_start","index":0,
        "content_block":{"type":"tool_use","id":"call","name":"mcp__notes__save"}}),
    );
    store
        .db
        .execute_batch(
            "CREATE TEMP TABLE writes (
                     bytes INTEGER NOT NULL, inserted INTEGER NOT NULL,
                     replaced INTEGER NOT NULL
                 );
                 INSERT INTO writes VALUES (0, 0, 0);
                 CREATE TEMP TRIGGER counted_insert AFTER INSERT ON chunks BEGIN
                     UPDATE writes SET bytes=bytes+length(new.data), inserted=inserted+1;
                 END;
                 CREATE TEMP TRIGGER counted_delete AFTER DELETE ON chunks BEGIN
                     UPDATE writes SET replaced=replaced+length(old.data);
                 END;
                 CREATE TEMP TRIGGER counted_update AFTER UPDATE ON chunks BEGIN
                     UPDATE writes SET replaced=replaced+length(old.data);
                 END;",
        )
        .unwrap();
    for part in input.as_bytes().chunks(50) {
        apply(
            &mut store,
            json!({"type":"content_block_delta","index":0,
            "delta":{"type":"input_json_delta","partial_json":std::str::from_utf8(part).unwrap()}}),
        );
    }
    store.window().unwrap();
    let (inserted_bytes, inserted, replaced): (usize, usize, usize) = store
        .db
        .query_row("SELECT bytes, inserted, replaced FROM writes", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .unwrap();
    assert_eq!(inserted_bytes, bytes);
    assert_eq!(replaced, 0);
    assert!(inserted <= bytes.div_ceil(APPEND_BATCH_BYTES - 49));
    assert_eq!(store.field("call", 0, 0, bytes).unwrap(), input.as_bytes());

    apply(&mut store, json!({"type":"content_block_stop","index":0}));
    assert_eq!(store.field("call", 0, 0, bytes).unwrap(), input.as_bytes());
    let total: usize = store
        .db
        .query_row("SELECT bytes FROM writes", [], |row| row.get(0))
        .unwrap();
    assert!(
        total <= 2 * bytes,
        "completion may write one canonical body"
    );
    let mut item: Item = store
        .db
        .query_row("SELECT metadata FROM items WHERE id='call'", [], |row| {
            row.get::<_, Vec<u8>>(0)
        })
        .map(|bytes| postcard::from_bytes(&bytes).unwrap())
        .unwrap();
    item.content = ItemContent::Tool {
        name: "mcp__notes__save".into(),
        input,
        output: String::new(),
        status: crate::chat::ToolStatus::Running,
    };
    let mut whole = Store::new().unwrap();
    whole
        .apply(Event::History {
            items: vec![item],
            has_earlier: false,
            unfetched: None,
        })
        .unwrap();
    assert!(store.is_covered_by(&whole).unwrap());
}

#[test]
fn claude_tool_input_writes_each_fragment_once() {
    replay_claude_tool_input(200_000);
    replay_claude_tool_input(1_000_000);
}

/// How often a store that nobody reads meanwhile writes the row of `block`
/// for all its `fragments`. It must then show what one that was read after
/// each of them does.
fn row_writes(block: &serde_json::Value, fragments: &[serde_json::Value]) -> i64 {
    use serde_json::json;

    let shown = |store: &mut Store| -> Vec<Item> {
        let items = store.window().unwrap().items;
        items
            .iter()
            .map(|item| Item {
                started_at: None,
                at: None,
                ..Item::clone(item)
            })
            .collect()
    };
    let (mut hidden, mut read) = (Store::new().unwrap(), Store::new().unwrap());
    let fixture = tempfile::tempdir().unwrap();
    let mut to_hidden = claude_stream(fixture.path());
    let mut to_read = claude_stream(fixture.path());
    for event in [
        json!({"type":"message_start","message":{"id":"m"}}),
        json!({"type":"content_block_start","index":0,"content_block":block}),
    ] {
        to_hidden(&mut hidden, event.clone());
        to_read(&mut read, event);
    }
    hidden
        .db
        .execute_batch(
            "CREATE TEMP TABLE writes(id TEXT NOT NULL);
             CREATE TEMP TRIGGER counted_insert AFTER INSERT ON items BEGIN
                 INSERT INTO writes VALUES(new.id);
             END;
             CREATE TEMP TRIGGER counted_update AFTER UPDATE ON items BEGIN
                 INSERT INTO writes VALUES(new.id);
             END;",
        )
        .unwrap();
    for delta in fragments {
        let event = json!({"type":"content_block_delta","index":0,"delta":delta});
        to_hidden(&mut hidden, event.clone());
        to_read(&mut read, event);
        read.window().unwrap();
    }
    let items = shown(&mut hidden);
    assert_eq!(items.len(), 1);
    assert_eq!(items, shown(&mut read));
    let writes = hidden
        .db
        .query_row("SELECT count(*) FROM writes", [], |row| row.get(0))
        .unwrap();
    let stop = json!({"type":"content_block_stop","index":0});
    to_hidden(&mut hidden, stop.clone());
    to_read(&mut read, stop);
    assert_eq!(shown(&mut hidden), shown(&mut read));
    writes
}

#[test]
fn a_streamed_row_is_written_when_it_is_read_rather_than_for_each_fragment() {
    use serde_json::json;

    let input = |input: serde_json::Value| -> Vec<_> {
        let input = input.to_string();
        let parts = input.as_bytes().chunks(14);
        parts
            .map(|part| {
                json!({"type":"input_json_delta",
                    "partial_json":std::str::from_utf8(part).unwrap()})
            })
            .collect()
    };
    let call = |name: &str| json!({"type":"tool_use","id":"call","name":name});
    let long = "echo line; ".repeat(200);
    assert_eq!(
        row_writes(&call("Bash"), &input(json!({"command":long}))),
        1
    );
    assert_eq!(
        row_writes(
            &call("Write"),
            &input(json!({"file_path":"/tmp/notes","content":long}))
        ),
        1
    );
    let text = vec![json!({"type":"text_delta","text":"a few words "}); 200];
    assert_eq!(row_writes(&json!({"type":"text","text":""}), &text), 1);
}

fn running_command(id: &str, command: &str) -> Event {
    Event::Item(Item {
        id: id.into(),
        role: Role::Assistant,
        started_at: None,
        at: None,
        content: ItemContent::Command {
            label: command.into(),
            command: command.into(),
            working_directory: String::new(),
            output: String::new(),
            status: ToolStatus::Running,
            exit_code: None,
            duration_ms: None,
            action: CommandAction::Run,
        },
    })
}

#[test]
fn a_pending_row_keeps_its_place_and_when_it_was_seen() {
    let mut store = Store::new().unwrap();
    store.apply(running_command("first", "ls")).unwrap();
    store.apply(running_command("first", "ls -l")).unwrap();
    let seen = observed_at();
    std::thread::sleep(std::time::Duration::from_millis(5));
    store.apply(running_command("second", "pwd")).unwrap();
    store
        .apply(Event::Item(history_item("reply", "done")))
        .unwrap();
    let items = store.window().unwrap().items;
    let ids: Vec<_> = items.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(ids, ["first", "second", "reply"]);
    assert!(matches!(
        &items[0].content,
        ItemContent::Command { command, .. } if command == "ls -l"
    ));
    assert!(items[0].at <= seen);

    store
        .apply(Event::TextDelta {
            id: "streamed".into(),
            role: Role::Assistant,
            thinking: false,
            delta: "a few words".into(),
        })
        .unwrap();
    let seen = observed_at();
    std::thread::sleep(std::time::Duration::from_millis(5));
    let items = store.window().unwrap().items;
    let streamed = items.last().unwrap();
    assert_eq!(streamed.id, "streamed");
    assert!(streamed.at.is_some() && streamed.at <= seen);
    assert!(streamed.started_at.is_some() && streamed.started_at <= seen);
}

/// Fragments are written together, but a row says when its first and its
/// latest arrived: how long the agent thought is the time between them.
#[test]
fn prose_written_together_says_when_it_began() {
    for thinking in [true, false] {
        let mut store = Store::new().unwrap();
        // Applies one fragment, giving the time it arrived within.
        let arrive = |store: &mut Store, delta: &str| {
            std::thread::sleep(std::time::Duration::from_millis(5));
            let before = observed_at().unwrap();
            store
                .apply(Event::TextDelta {
                    id: "prose".into(),
                    role: Role::Assistant,
                    thinking,
                    delta: delta.into(),
                })
                .unwrap();
            before..=observed_at().unwrap()
        };
        let read = |store: &mut Store| {
            let item = store.window().unwrap().items.last().unwrap().clone();
            (item.started_at.unwrap(), item.at.unwrap())
        };

        let first = arrive(&mut store, "one ");
        arrive(&mut store, "two ");
        let third = arrive(&mut store, "three ");
        let (began, at) = read(&mut store);
        assert!(first.contains(&began), "{began} not in {first:?}");
        assert!(third.contains(&at), "{at} not in {third:?}");

        // It goes on after its row was written.
        arrive(&mut store, "four ");
        let last = arrive(&mut store, "five");
        let (still_began, at) = read(&mut store);
        assert_eq!(still_began, began);
        assert!(last.contains(&at), "{at} not in {last:?}");

        // The whole item that ends it, with more of it still held.
        arrive(&mut store, ".");
        store
            .apply(Event::Item(Item {
                id: "prose".into(),
                role: Role::Assistant,
                content: ItemContent::Text {
                    text: "one two three four five.".into(),
                    thinking,
                    phase: Phase::Final,
                },
                started_at: None,
                at: None,
            }))
            .unwrap();
        let (still_began, _) = read(&mut store);
        assert_eq!(still_began, began);
    }
}

/// The whole item can arrive before anything has read, and so written, the
/// fragments ahead of it.
#[test]
fn a_whole_item_keeps_when_its_unwritten_prose_began() {
    let mut store = Store::new().unwrap();
    let fragment = |delta: &str| Event::TextDelta {
        id: "prose".into(),
        role: Role::Assistant,
        thinking: true,
        delta: delta.into(),
    };
    store.apply(fragment("one ")).unwrap();
    let first = observed_at().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    store.apply(fragment("two")).unwrap();
    store
        .apply(Event::Item(Item {
            id: "prose".into(),
            role: Role::Assistant,
            content: ItemContent::Text {
                text: "one two".into(),
                thinking: true,
                phase: Phase::Final,
            },
            started_at: None,
            at: None,
        }))
        .unwrap();
    let item = store.window().unwrap().items.pop().unwrap();
    assert!(item.started_at.unwrap() <= first, "{item:?}");
    assert!(item.at.unwrap() > first, "{item:?}");
}

#[test]
fn restarted_tool_input_replaces_its_prefix_and_flushes_before_stopping() {
    let mut store = Store::new().unwrap();
    store
        .apply(Event::Item(Item {
            id: "call".into(),
            role: Role::Assistant,
            started_at: None,
            at: None,
            content: ItemContent::Tool {
                name: "tool".into(),
                input: "discarded input".into(),
                output: "output so far".into(),
                status: crate::chat::ToolStatus::Running,
            },
        }))
        .unwrap();
    for (offset, delta) in [(0, "α"), (2, "β")] {
        store
            .apply(Event::ToolInputDelta {
                id: "call".into(),
                offset,
                delta: delta.into(),
            })
            .unwrap();
    }
    store.stop_running_steps().unwrap();
    assert!(matches!(
        &store.window().unwrap().items[0].content,
        ItemContent::Tool { input, output, status: crate::chat::ToolStatus::Stopped, .. }
            if input == "αβ" && output == "output so far"
    ));
}

#[test]
fn output_appends_preserve_existing_chunks_and_final_rewrites() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    let item = Item {
        id: "tool".into(),
        role: Role::Assistant,
        started_at: None,
        at: None,
        content: ItemContent::Tool {
            name: "shell".into(),
            input: "args".into(),
            output: "α".into(),
            status: crate::chat::ToolStatus::Running,
        },
    };
    store.apply(Event::Item(item.clone())).unwrap();
    for offset in [2, 4, 6] {
        store
            .apply(Event::OutputDelta {
                id: "tool".into(),
                offset,
                delta: "β".into(),
            })
            .unwrap();
    }
    assert!(
        store
            .apply(Event::OutputDelta {
                id: "tool".into(),
                offset: 1,
                delta: "bad".into()
            })
            .is_err()
    );
    let chunks: usize = store
        .db
        .query_row(
            "SELECT COUNT(*) FROM chunks WHERE id='tool' AND field=1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        chunks, 2,
        "the original chunk survives batched appends without rewriting"
    );
    let window = store.window().unwrap();
    assert!(
        matches!(&window.items[0].content, ItemContent::Tool { input, output, .. } if input == "args" && output == "αβββ")
    );
    let mut rewritten = item;
    if let ItemContent::Tool { output, status, .. } = &mut rewritten.content {
        *output = "final replacement".into();
        *status = crate::chat::ToolStatus::Succeeded;
    }
    store.apply(Event::Item(rewritten)).unwrap();
    assert!(
        matches!(&store.window().unwrap().items[0].content, ItemContent::Tool { output, .. } if output == "final replacement")
    );
}

#[test]
fn resident_window_reuses_unchanged_bodies_and_pages_resynchronize() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    store
        .apply(Event::Item(history_item(
            "fixed",
            &"x".repeat(PART_BYTES / 2),
        )))
        .unwrap();
    store
        .apply(Event::Item(history_item("live", "begin")))
        .unwrap();
    let mut previous = store.window().unwrap().items;
    let fixed = previous[0].clone();
    let live = previous[1].clone();
    store
        .apply(Event::TextDelta {
            id: "live".into(),
            role: Role::Assistant,
            thinking: false,
            delta: " tail".into(),
        })
        .unwrap();
    let window = store.window_reusing(&mut previous).unwrap();
    assert!(
        previous.is_empty(),
        "a successful window transfers the resident view"
    );
    assert!(std::sync::Arc::ptr_eq(&fixed, &window.items[0]));
    assert!(!std::sync::Arc::ptr_eq(&live, &window.items[1]));
    assert!(matches!(&live.content, ItemContent::Text { text, .. } if text == "begin"));
    assert_eq!(window.changes.len(), 1);
    assert!(
        matches!(&window.changes[0], crate::chat::presentation::ItemChange::Append { offset: 5, suffix, .. } if suffix == " tail")
    );
    previous = window.items;
    store
        .apply(Event::Item(history_item(
            "huge",
            &"λ".repeat(PART_BYTES * 16),
        )))
        .unwrap();
    let mut latest = store.window_reusing(&mut previous).unwrap();
    assert!(
        latest
            .items
            .iter()
            .any(|item| item.id.contains(":native-part:"))
    );
    let baseline = crate::chat::Snapshot {
        generation: 1,
        items: latest.items.clone(),
        ..Default::default()
    };
    store.earlier().unwrap();
    let earlier = store.window_reusing(&mut latest.items).unwrap();
    let replayed = crate::chat::presentation::Presentation {
        file_changes_unchanged: false,
        children: Vec::new(),
        base_generation: 1,
        metadata: crate::chat::Snapshot {
            generation: 2,
            ..Default::default()
        },
        order: earlier.items.iter().map(|item| item.id.clone()).collect(),
        changes: earlier.changes,
    }
    .apply(&baseline)
    .unwrap();
    assert_eq!(replayed.items, earlier.items);
}
#[test]
fn unchanged_paged_window_preserves_every_retained_item() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    store
        .apply(Event::Item(history_item("paged", &"λ".repeat(PART_BYTES))))
        .unwrap();
    let mut previous = store.window().unwrap().items;
    let retained = previous.clone();
    assert!(retained.len() > 1);
    let window = store.window_reusing(&mut previous).unwrap();
    assert!(previous.is_empty());
    assert!(window.changes.is_empty());
    assert_eq!(retained.len(), window.items.len());
    for (before, after) in retained.iter().zip(&window.items) {
        assert!(std::sync::Arc::ptr_eq(before, after));
    }
}

#[test]
fn rejected_window_preserves_residents_after_an_unchanged_item() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    for id in ["older", "newer"] {
        store.apply(Event::Item(history_item(id, id))).unwrap();
    }
    let mut previous = store.window().unwrap().items;
    let retained = previous.clone();
    // Descending iteration first reuses the newer item, then encounters
    // malformed older metadata. No partial result may consume residents.
    store
        .db
        .execute(
            "UPDATE items SET metadata=?1 WHERE id='older'",
            [vec![0xff_u8]],
        )
        .unwrap();
    store.changed("older");
    assert!(store.window_reusing(&mut previous).is_err());
    assert_eq!(retained.len(), previous.len());
    for (before, after) in retained.iter().zip(&previous) {
        assert!(std::sync::Arc::ptr_eq(before, after));
    }
}

fn history_item(id: &str, body: &str) -> Item {
    Item {
        id: id.into(),
        role: Role::Assistant,
        content: ItemContent::Text {
            text: body.into(),
            thinking: false,
            phase: Phase::Final,
        },
        started_at: None,
        at: None,
    }
}
fn ids(store: &mut Store) -> Vec<String> {
    store
        .window()
        .unwrap()
        .items
        .into_iter()
        .map(|item| item.id.clone())
        .collect()
}

/// The prompt the daemon sends to carry on a turn an update stopped is
/// stored as cagents' note, whether it arrives live or as history, so
/// no reader shows it as the person's message. The person's own prompt
/// beside it stays theirs.
#[test]
fn the_prompt_cagents_sent_is_kept_as_its_note() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    store
        .apply(Event::History {
            items: vec![
                opening_item("asked", "Fix the login bug"),
                opening_item("replayed", crate::chat::CONTINUE_AFTER_UPDATE),
            ],
            has_earlier: false,
            unfetched: None,
        })
        .unwrap();
    store
        .apply(Event::Item(opening_item(
            "live",
            crate::chat::CONTINUE_AFTER_UPDATE,
        )))
        .unwrap();
    let items = store.window().unwrap().items;
    let content = |id: &str| {
        items
            .iter()
            .find(|item| item.id == id)
            .map(|item| item.content.clone())
            .unwrap()
    };
    assert!(matches!(
        content("asked"),
        ItemContent::Text { text, .. } if text == "Fix the login bug"
    ));
    for id in ["replayed", "live"] {
        assert_eq!(
            content(id),
            ItemContent::Delivery {
                kind: crate::chat::DeliveryKind::Notice,
                from: String::new(),
                sender: String::new(),
                summary: crate::chat::CONTINUED_AFTER_UPDATE_NOTICE.into(),
                body: crate::chat::CONTINUE_AFTER_UPDATE.into(),
            },
            "{id}"
        );
    }
}

/// The provider's marker says no one stopped the turn until the prompt that
/// carries the turn on shows cagents stopped it, whichever arrives first.
#[test]
fn a_turn_an_update_stopped_says_cagents_stopped_it() {
    use crate::chat::{
        CONTINUE_AFTER_CUT, CONTINUE_AFTER_UPDATE, CUT_OFF_NOTICE, STOPPED_BY_UPDATE_NOTICE,
        STOPPED_UNATTRIBUTED_NOTICE, stopped_notice,
    };
    let says = |store: &mut Store, id: &str| {
        let items = store.window().unwrap().items;
        let item = items.iter().find(|item| item.id == id).unwrap();
        match &item.content {
            ItemContent::Delivery { summary, .. } => summary.clone(),
            other => panic!("{id} is no marker: {other:?}"),
        }
    };
    let history = |items, has_earlier| Event::History {
        items,
        has_earlier,
        unfetched: None,
    };
    let marker = |id: &str| Item {
        at: Some(7),
        ..stopped_notice(id.into())
    };

    // Read back together, beside a stop of the person's own.
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    store
        .apply(history(
            vec![
                marker("theirs"),
                opening_item("asked", "Try the other way"),
                marker("updated"),
                opening_item("carried-on", CONTINUE_AFTER_UPDATE),
                marker("cut"),
                opening_item("resumed", CONTINUE_AFTER_CUT),
                marker("last"),
            ],
            true,
        ))
        .unwrap();
    assert_eq!(says(&mut store, "theirs"), STOPPED_UNATTRIBUTED_NOTICE);
    assert_eq!(says(&mut store, "updated"), STOPPED_BY_UPDATE_NOTICE);
    assert_eq!(says(&mut store, "cut"), CUT_OFF_NOTICE);
    assert_eq!(says(&mut store, "last"), STOPPED_UNATTRIBUTED_NOTICE);

    // Carried on live, after a notice of the provider's own.
    store
        .apply(Event::Item(Item {
            role: Role::System,
            ..history_item("note", "The model changed")
        }))
        .unwrap();
    store
        .apply(Event::Item(opening_item("live", CONTINUE_AFTER_UPDATE)))
        .unwrap();
    assert_eq!(says(&mut store, "last"), STOPPED_BY_UPDATE_NOTICE);
    let items = store.window().unwrap().items;
    let last = items.iter().find(|item| item.id == "last").unwrap();
    assert_eq!(last.at, Some(7), "the marker keeps when the turn stopped");

    // A reread of the provider's plain marker doesn't take it back.
    store
        .apply(Event::LatestHistory {
            items: vec![marker("last")],
            has_earlier: true,
            unfetched: None,
        })
        .unwrap();
    store.apply(Event::Item(marker("last"))).unwrap();
    assert_eq!(says(&mut store, "last"), STOPPED_BY_UPDATE_NOTICE);

    // The marker ends an earlier page than the prompt that explains it.
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    store
        .apply(history(
            vec![opening_item("carried-on", CONTINUE_AFTER_UPDATE)],
            true,
        ))
        .unwrap();
    store
        .apply(history(vec![marker("updated")], false))
        .unwrap();
    assert_eq!(says(&mut store, "updated"), STOPPED_BY_UPDATE_NOTICE);
}

/// Paging slides the window by half: the half a reader paging that way
/// is in stays loaded, so what is on screen never leaves the window.
#[test]
fn bounded_history_pages_slide_by_half_and_continue_in_both_directions() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    for n in 0..400 {
        store
            .apply(Event::Item(history_item(&format!("row-{n:03}"), "message")))
            .unwrap();
    }
    let latest = store.window().unwrap();
    assert_eq!(latest.items.len(), WINDOW_ITEMS);
    assert!(!latest.has_later);
    let mut page = latest.items;
    for _ in 0..2 {
        store.earlier().unwrap();
        let older = store.window().unwrap();
        assert!(older.items.ends_with(&page[..=page.len() / 2]));
        assert_eq!(older.items.len(), WINDOW_ITEMS);
        assert!(older.items[0].id < page[0].id);
        assert!(older.has_later);
        page = older.items;
    }
    assert_eq!(page[0].id, "row-146");
    for _ in 0..4 {
        store.later().unwrap();
        let next = store.window().unwrap();
        assert!(next.items.starts_with(&page[page.len() / 2..]));
        assert!(next.items.len() <= WINDOW_ITEMS);
        page = next.items;
        if !next.has_later {
            assert_eq!(page.last().unwrap().id, "row-399");
            return;
        }
    }
    panic!("forward paging never reached cached live end");
}

/// Each window says how much cached history lies on either side of it,
/// and a seek moves it straight to an item anywhere in that history.
#[test]
fn windows_count_the_history_around_them_and_seek_reaches_any_item() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    for n in 0..400 {
        store
            .apply(Event::Item(history_item(&format!("row-{n:03}"), "message")))
            .unwrap();
    }
    let latest = store.window().unwrap();
    assert_eq!(
        latest.history,
        crate::chat::HistoryExtent {
            before: 400 - WINDOW_ITEMS as u64,
            after: 0,
            // Items cached live have no provider history before them.
            unfetched: Some(0),
        }
    );
    store.seek(100).unwrap();
    let middle = store.window().unwrap();
    let first = 100 - WINDOW_ITEMS / 4;
    assert_eq!(middle.items[0].id, format!("row-{first:03}"));
    assert!(middle.items.iter().any(|item| item.id == "row-100"));
    assert!(middle.has_later);
    assert_eq!(middle.history.before, first as u64);
    assert_eq!(
        middle.history.total(middle.items.len()),
        400,
        "the window and the history around it are the whole conversation"
    );
    // Paging on from a seek slides as from any other window.
    store.earlier().unwrap();
    let earlier = store.window().unwrap();
    assert!(earlier.history.before < middle.history.before);
    assert_eq!(earlier.history.total(earlier.items.len()), 400);
    store.seek(0).unwrap();
    let start = store.window().unwrap();
    assert_eq!(start.items[0].id, "row-000");
    assert_eq!(start.history.before, 0);
    // Near the end, a seek is the latest window.
    store.seek(390).unwrap();
    let end = store.window().unwrap();
    assert!(!end.has_later);
    assert_eq!(end.items.last().unwrap().id, "row-399");
    assert_eq!(end.history.after, 0);
}

/// A reader who scrolled up into the newest window of a live turn, which
/// the UI says with a seek there, keeps what they are reading while items
/// keep arriving: the window stops following until the reader returns to
/// the end. Following, it pushed their rows out into the space standing
/// for unloaded history, where no gesture asked for them back.
#[test]
fn a_reader_away_from_the_end_keeps_their_window_as_the_turn_grows() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    for n in 0..300 {
        store
            .apply(Event::Item(history_item(&format!("row-{n:03}"), "step")))
            .unwrap();
    }
    let shown = store.window().unwrap();
    let first = shown.items[0].id.clone();
    assert_eq!(first, format!("row-{:03}", 300 - WINDOW_ITEMS));
    // The reader scrolled up within it.
    assert_eq!(store.seek(299).unwrap(), PageResult::Cached);
    assert!(!store.dirty, "holding the window shown rebuilds nothing");
    for n in 300..340 {
        store
            .apply(Event::Item(history_item(&format!("row-{n:03}"), "step")))
            .unwrap();
    }
    let held = store.window().unwrap();
    assert_eq!(held.items[0].id, first, "what the reader read stays");
    assert_eq!(held.items.last().unwrap().id, "row-299");
    assert!(held.has_later);
    assert_eq!(held.history.before, 300 - WINDOW_ITEMS as u64);
    assert_eq!(held.history.after, 40);
    assert_eq!(held.history.total(held.items.len()), 340);
    // Paging on toward the end reaches it, and stays where that page
    // starts as more arrives.
    assert_eq!(store.later().unwrap(), PageResult::Cached);
    let reached = store.window().unwrap();
    assert!(!reached.has_later);
    assert_eq!(reached.items.last().unwrap().id, "row-339");
    let start = reached.items[0].id.clone();
    // That page has room, which what arrives fills, and then it holds.
    for n in 340..340 + WINDOW_ITEMS {
        store
            .apply(Event::Item(history_item(&format!("row-{n:03}"), "step")))
            .unwrap();
        let grown = store.window().unwrap();
        assert!(
            grown.items[0].id <= start,
            "{} dropped what the reader was shown",
            grown.items[0].id
        );
    }
    let outgrown = store.window().unwrap();
    assert!(outgrown.has_later);
    // Back at the end, the window follows again.
    store.latest();
    let latest = store.window().unwrap();
    assert!(!latest.has_later);
    let newest = format!("row-{:03}", 339 + WINDOW_ITEMS);
    assert_eq!(latest.items.last().unwrap().id, newest);
    store
        .apply(Event::Item(history_item("row-999", "step")))
        .unwrap();
    let following = store.window().unwrap();
    assert!(!following.has_later);
    assert_eq!(following.items.last().unwrap().id, "row-999");
}

#[test]
fn the_newest_rows_are_read_while_the_window_stays_with_its_reader() {
    let shown = |window: &Window| {
        window
            .items
            .iter()
            .map(|item| item.id.clone())
            .collect::<Vec<_>>()
    };
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    store
        .apply(Event::History {
            items: rows(0, 400),
            has_earlier: true,
            unfetched: None,
        })
        .unwrap();
    store.window().unwrap();
    store.seek(100).unwrap();
    let held = store.window().unwrap();
    assert!(held.has_later);

    let mut newest = crate::chat::Snapshot::default();
    store.newest_into(&mut newest).unwrap();
    assert_eq!(newest.items.len(), WINDOW_ITEMS);
    assert_eq!(newest.items.last().unwrap().id, "row-399");
    assert!(newest.has_earlier);
    assert!(!newest.has_later);
    assert_eq!(newest.history.before, 400 - WINDOW_ITEMS as u64);
    assert_eq!(newest.history.after, 0);
    assert_eq!(
        newest.text_copy_sources.conversation.len(),
        newest.items.len()
    );
    assert!(!store.dirty, "the reader's window is still current");
    assert_eq!(shown(&store.window().unwrap()), shown(&held));

    // A message arrives before the reader's window is read again.
    store
        .apply(Event::Item(history_item("row-400", "message")))
        .unwrap();
    store.newest_into(&mut newest).unwrap();
    assert_eq!(newest.items.last().unwrap().id, "row-400");
    assert!(store.dirty, "the reader's window is still to be read");
    let after = store.window().unwrap();
    assert_eq!(shown(&after), shown(&held));
    assert!(after.has_later);

    // The reader pages back from where they are.
    assert_eq!(store.earlier().unwrap(), PageResult::Cached);
    store.newest_into(&mut newest).unwrap();
    assert_eq!(newest.items.last().unwrap().id, "row-400");
    let earlier = store.window().unwrap();
    assert!(earlier.history.before < held.history.before);
    assert!(earlier.items.iter().any(|item| item.id == held.items[0].id));

    // The page a reader waits for still slides their full window once it
    // comes.
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    store
        .apply(Event::History {
            items: rows(100, 100 + WINDOW_ITEMS),
            has_earlier: true,
            unfetched: None,
        })
        .unwrap();
    store.window().unwrap();
    assert_eq!(store.earlier().unwrap(), PageResult::AskProvider);
    let waiting = (store.pending_earlier, store.pending_pivot);
    assert!(waiting.0.is_some());
    store.newest_into(&mut newest).unwrap();
    assert_eq!((store.pending_earlier, store.pending_pivot), waiting);
}

fn own(rows: u32) -> crate::chat::own_window::Ask {
    crate::chat::own_window::Ask {
        chat: crate::model::TerminalId::new(),
        rows,
        from: None,
        before: None,
        after: None,
        more: false,
        held: None,
    }
}

fn item_ids(items: &[std::sync::Arc<Item>]) -> Vec<&str> {
    items.iter().map(|item| item.id.as_str()).collect()
}

fn with_rows(count: usize, has_earlier: bool) -> Store {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    store
        .apply(Event::History {
            items: rows(0, count),
            has_earlier,
            unfetched: None,
        })
        .unwrap();
    store
}

/// What a reader loaded before the newest messages stays with them while
/// more arrive, and the window that other readers share is not touched.
#[test]
fn a_window_of_ones_own_keeps_the_rows_loaded_before_the_newest() {
    let mut store = with_rows(600, false);
    store.window().unwrap();
    store.seek(100).unwrap();
    let held = store.window().unwrap();

    let mut mine = crate::chat::Snapshot::default();
    let (full, earlier) = store.own_into(&mut mine, &own(256), true).unwrap();
    assert!(!full);
    assert_eq!(earlier, crate::chat::find::Earlier::None);
    assert_eq!(mine.items.len(), 256);
    assert_eq!(mine.items[0].id, "row-344");
    assert_eq!(mine.items[255].id, "row-599");
    assert!(mine.has_earlier);
    assert!(!mine.has_later);
    assert_eq!(mine.history.before, 344);
    assert_eq!(mine.text_copy_sources.conversation.len(), 256);
    assert!(!store.dirty, "the shared window is still current");

    for number in 600..603 {
        store
            .apply(Event::Item(history_item(
                &format!("row-{number}"),
                "message",
            )))
            .unwrap();
    }
    let kept = crate::chat::own_window::Ask {
        from: Some("row-344".into()),
        ..own(256)
    };
    store.own_into(&mut mine, &kept, true).unwrap();
    assert_eq!(mine.items.len(), 259);
    assert_eq!(mine.items[0].id, "row-344");
    assert_eq!(mine.items[258].id, "row-602");
    assert!(store.dirty, "the shared window is still to be read");
    assert_eq!(
        item_ids(&store.window().unwrap().items),
        item_ids(&held.items)
    );
}

/// A window that can hold no more keeps the first of its rows as messages
/// arrive, and leaves out the newest. That holds for its rows and its bytes.
#[test]
fn a_full_window_of_ones_own_keeps_its_first_row_as_messages_arrive() {
    let large = "message ".repeat(8 * 1024);
    for (body, count) in [("message", OWN_WINDOW_ITEMS), (large.as_str(), 40)] {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        let arrive = |numbers: std::ops::Range<usize>, store: &mut Store| {
            for number in numbers {
                store
                    .apply(Event::Item(history_item(&format!("row-{number}"), body)))
                    .unwrap();
            }
        };
        arrive(0..2 * count, &mut store);
        let first = format!("row-{count}");
        let kept = crate::chat::own_window::Ask {
            from: Some(first.clone()),
            ..own(count as u32)
        };
        let mut mine = crate::chat::Snapshot::default();
        store.own_into(&mut mine, &kept, true).unwrap();
        assert_eq!(mine.items[0].id, first);
        assert_eq!(mine.items.len(), count);
        assert!(!mine.has_later);
        arrive(2 * count..4 * count, &mut store);
        let (full, earlier) = store.own_into(&mut mine, &kept, true).unwrap();
        assert!(full);
        assert_eq!(earlier, crate::chat::find::Earlier::None);
        assert_eq!(mine.items[0].id, first, "the reader's rows stay");
        assert!(mine.items.len() >= count);
        assert!(mine.has_earlier && mine.has_later);
        assert!(mine.history.after > 0);
        assert_eq!(mine.history.before, count as u64);
    }
}

/// The rows of a window that left out the newest messages stand while
/// messages arrive after them, and until any of them can have changed.
#[test]
fn rows_a_reader_holds_stand_until_one_of_them_changes() {
    use crate::chat::own_window::Held;
    let mut store = with_rows(600, false);
    let ask = crate::chat::own_window::Ask {
        before: Some("row-300".into()),
        ..own(128)
    };
    let mut mine = crate::chat::Snapshot::default();
    let mut read = |store: &mut Store| {
        store.own_into(&mut mine, &ask, true).unwrap();
        Held {
            last: mine.items.last().unwrap().id.clone(),
            rows: store.own_rows(),
        }
    };
    let arrives = |store: &mut Store, id: &str, body: &str| {
        store.apply(Event::Item(history_item(id, body))).unwrap();
    };
    let mut held = read(&mut store);
    assert_eq!(held.last, "row-299");
    assert!(store.still_holds(&held).unwrap());
    arrives(&mut store, "row-600", "message");
    arrives(&mut store, "row-600", "and more of it");
    arrives(&mut store, "row-450", "rewritten after them");
    assert!(store.still_holds(&held).unwrap());

    arrives(&mut store, "row-250", "rewritten");
    assert!(!store.still_holds(&held).unwrap());
    held = read(&mut store);
    assert!(store.still_holds(&held).unwrap());
    // Earlier messages change what is before them, and a row can go.
    store
        .apply(Event::History {
            items: vec![history_item("before", "message")],
            has_earlier: false,
            unfetched: None,
        })
        .unwrap();
    assert!(!store.still_holds(&held).unwrap());
    held = read(&mut store);
    assert!(
        !store
            .still_holds(&Held {
                rows: 0,
                ..held.clone()
            })
            .unwrap()
    );
    assert!(
        !with_rows(600, false).still_holds(&held).unwrap(),
        "nothing of one conversation's cache stands for another's"
    );
    store
        .apply(Event::Reset {
            reason: "another session".into(),
        })
        .unwrap();
    assert!(!store.still_holds(&held).unwrap());
}

/// More changes than are told apart count as a change to every row.
#[test]
fn changes_past_what_is_told_apart_leave_no_row_standing() {
    let mut edits = edits::Edits::new();
    let read = edits.revision();
    for number in 0..256 {
        edits.changed(&format!("row-{number}"));
    }
    edits.changed("row-0");
    assert_eq!(edits.since(read).unwrap().count(), 256);
    let later = edits.revision();
    assert_eq!(edits.since(later).unwrap().count(), 0);
    edits.changed("row-256");
    assert!(edits.since(read).is_none());
    assert!(edits.since(later).is_none());
    assert_eq!(edits.since(edits.revision()).unwrap().count(), 0);
}

/// Going back does not end where a window is full: it moves, always to
/// messages before those it held, until the conversation's first one.
#[test]
fn a_full_window_of_ones_own_moves_back_to_the_first_message() {
    let mut store = with_rows(2600, false);
    let mut mine = crate::chat::Snapshot::default();
    let (full, _) = store.own_into(&mut mine, &own(u32::MAX), true).unwrap();
    assert!(full);
    assert_eq!(mine.items.len(), OWN_WINDOW_ITEMS);
    assert_eq!(mine.items.last().unwrap().id, "row-2599");

    let mut moves = 0;
    while mine.has_earlier {
        let (first, middle) = (mine.items[0].id.clone(), mine.items.len() / 2);
        let earlier = mine.history.before;
        let before = mine.items[middle].id.clone();
        let last = mine.items[middle - 1].id.clone();
        store
            .own_into(
                &mut mine,
                &crate::chat::own_window::Ask {
                    before: Some(before),
                    ..own(u32::MAX)
                },
                true,
            )
            .unwrap();
        assert!(mine.history.before < earlier);
        assert!(mine.items.iter().any(|item| item.id == first));
        assert_eq!(mine.items.last().unwrap().id, last);
        assert!(mine.has_later);
        moves += 1;
        assert!(moves < 10);
    }
    assert_eq!(mine.items[0].id, "row-000");
    assert_eq!(mine.history.before, 0);

    // The row it ended before can be gone. The newest messages are what is
    // left to show then.
    let gone = crate::chat::own_window::Ask {
        before: Some("gone".into()),
        ..own(128)
    };
    store.own_into(&mut mine, &gone, true).unwrap();
    assert_eq!(mine.items.last().unwrap().id, "row-2599");
    assert!(!mine.has_later);
}

/// A window of one's own can end inside a message too long for one, and
/// goes on from exactly there.
#[test]
fn a_window_of_ones_own_moves_within_a_long_message() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    store
        .apply(Event::Item(history_item(
            "long",
            &"0123456789abcdef".repeat((OWN_WINDOW_BYTES + 1024 * 1024) / 16),
        )))
        .unwrap();
    let mut mine = crate::chat::Snapshot::default();
    let (full, _) = store.own_into(&mut mine, &own(u32::MAX), true).unwrap();
    assert!(full, "its bytes are all it can hold");
    assert!(mine.has_earlier);
    let middle = mine.items.len() / 2;
    let before = mine.items[middle].id.clone();
    let last = mine.items[middle - 1].id.clone();
    store
        .own_into(
            &mut mine,
            &crate::chat::own_window::Ask {
                before: Some(before),
                ..own(u32::MAX)
            },
            true,
        )
        .unwrap();
    assert_eq!(mine.items.last().unwrap().id, last);
    assert_eq!(mine.items[0].id, "long");
    assert!(!mine.has_earlier);
}

/// A window of one's own that runs out of cached history has the provider's
/// earlier page read, one for each time it is read, whatever the shared
/// window waits for.
#[test]
fn a_short_window_of_ones_own_asks_for_one_earlier_page() {
    use crate::chat::find::Earlier;
    let mut store = with_rows(200, true);
    store.window().unwrap();
    assert!(!store.fill(), "the shared window is full");
    let mut mine = crate::chat::Snapshot::default();
    let mut read = |store: &mut Store, ask: &crate::chat::own_window::Ask, live| {
        store.own_into(&mut mine, ask, live).unwrap().1
    };
    assert_eq!(read(&mut store, &own(128), true), Earlier::None);
    assert!(!store.fill(), "it holds what was asked for");
    assert_eq!(read(&mut store, &own(256), false), Earlier::NeedsResume);
    assert!(!store.fill());

    store
        .apply(Event::Item(history_item("row-200", "message")))
        .unwrap();
    assert!(store.dirty);
    assert_eq!(read(&mut store, &own(256), true), Earlier::Loading);
    assert!(store.fill());
    assert!(!store.fill(), "one page for one read");
    store.history_failed();
    assert_eq!(read(&mut store, &own(256), true), Earlier::Failed);
    assert!(!store.fill());
    let again = crate::chat::own_window::Ask {
        more: true,
        ..own(256)
    };
    assert_eq!(read(&mut store, &again, true), Earlier::Loading);
    assert!(store.fill());
    // A provider that ends its request without the page, or an error, gave
    // none either.
    store.apply(Event::HistoryLoading(false)).unwrap();
    assert_eq!(read(&mut store, &own(256), true), Earlier::Failed);
    assert_eq!(read(&mut store, &again, true), Earlier::Loading);
    assert!(store.fill());
    assert_eq!(read(&mut store, &own(256), true), Earlier::Loading);
    store
        .apply(Event::History {
            items: vec![history_item("nearer", "message")],
            has_earlier: true,
            unfetched: None,
        })
        .unwrap();
    assert!(!store.fill(), "a read that waits asks for no page more");
    assert_eq!(read(&mut store, &own(256), true), Earlier::Loading);
    assert!(store.fill());
    store
        .apply(Event::History {
            items: vec![history_item("before", "message")],
            has_earlier: false,
            unfetched: None,
        })
        .unwrap();
    assert_eq!(read(&mut store, &own(256), true), Earlier::None);
    assert!(!store.fill());
    assert_eq!(mine.items[0].id, "before");
}

/// A conversation that starts anew is not asked for the earlier page that a
/// reader of the one before it wanted.
#[test]
fn a_conversation_that_starts_anew_is_asked_for_no_page_wanted_before() {
    let mut store = with_rows(100, true);
    let mut mine = crate::chat::Snapshot::default();
    store.own_into(&mut mine, &own(1024), true).unwrap();
    assert!(store.own_short);
    store
        .apply(Event::Reset {
            reason: "another session".into(),
        })
        .unwrap();
    store
        .apply(Event::History {
            items: rows(0, WINDOW_ITEMS + 1),
            has_earlier: true,
            unfetched: None,
        })
        .unwrap();
    store.window().unwrap();
    assert!(!store.fill());
}

/// How long the largest window of one's own takes to build at the end of a
/// long conversation while messages arrive. Run it on its own, optimized:
/// `-- --ignored --nocapture the_largest_window`.
#[test]
#[ignore = "a measurement"]
fn the_largest_window_of_ones_own_while_messages_arrive() {
    let mut store = with_rows(20_000, false);
    store.window().unwrap();
    let mut mine = crate::chat::Snapshot::default();
    let mut times = Vec::new();
    for number in 20_000..20_100 {
        store
            .apply(Event::Item(history_item(
                &format!("row-{number}"),
                &"message ".repeat(128),
            )))
            .unwrap();
        let started = std::time::Instant::now();
        store.own_into(&mut mine, &own(1024), true).unwrap();
        times.push(started.elapsed());
        assert_eq!(mine.items.len(), OWN_WINDOW_ITEMS);
    }
    times.sort_unstable();
    println!(
        "1,024 rows of {}: median {:?}, slowest {:?}",
        store.item_count, times[50], times[99]
    );
}

/// A reader who scrolls up within a message too long for one window, at
/// the end of the conversation, keeps the part they are reading. Rebuilt
/// around that message, the window went back to its start and ended
/// inside it, so newer history was left unloaded below the reader.
#[test]
fn a_seek_within_a_long_newest_message_holds_the_window_shown() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    for n in 0..10 {
        store
            .apply(Event::Item(history_item(&format!("row-{n:03}"), "step")))
            .unwrap();
    }
    let long = "a long line of output\n".repeat(WINDOW_BYTES / 16);
    store
        .apply(Event::Item(history_item("long", &long)))
        .unwrap();
    let shown = store.window().unwrap();
    assert!(!shown.has_later);
    assert_eq!(shown.history.before, 10, "only the long message is shown");
    let ids: Vec<_> = shown.items.iter().map(|item| item.id.clone()).collect();
    assert_ne!(
        ids[0], "long",
        "the window ends with the message's last parts"
    );
    // The UI holds the window on its newest item when the reader leaves
    // the end.
    assert_eq!(store.seek(10).unwrap(), PageResult::Cached);
    assert!(!store.dirty, "holding the window shown rebuilds nothing");
    let held = store.window().unwrap();
    assert_eq!(
        held.items
            .iter()
            .map(|item| item.id.clone())
            .collect::<Vec<_>>(),
        ids
    );
    assert!(!held.has_later);
    assert_eq!(held.history.after, 0);
    // A window read on from before the message ends inside it. The rest
    // of the message is later history the UI leaves space for, though no
    // later item is left to count.
    assert_eq!(store.seek(0).unwrap(), PageResult::Cached);
    let start = store.window().unwrap();
    assert_eq!(start.history.before, 0);
    assert!(start.has_later);
    assert_eq!(start.history.after, 0);
}

/// A reader who asks for the newest history and moves on before it is
/// built is not shown the window they left: the window that is built is
/// the one around where they went.
#[test]
fn a_seek_before_the_newest_window_is_built_goes_where_the_reader_went() {
    for (sought, newest) in [(200, false), (300, true)] {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        for n in 0..400 {
            store
                .apply(Event::Item(history_item(&format!("row-{n:03}"), "step")))
                .unwrap();
        }
        store.window().unwrap();
        assert_eq!(store.seek(10).unwrap(), PageResult::Cached);
        let early = store.window().unwrap();
        assert!(early.has_later);
        assert!(early.items.iter().any(|item| item.id == "row-010"));
        store.latest();
        assert_eq!(store.seek(sought).unwrap(), PageResult::Cached);
        let window = store.window().unwrap();
        let id = format!("row-{sought:03}");
        assert!(
            window.items.iter().any(|item| item.id == id),
            "the window shows item {sought}"
        );
        assert_eq!(!window.has_later, newest);
    }
}

/// A held window with room for what arrives shows it, and the reader's
/// place survives the ordinal rebalance a crowded insert forces.
#[test]
fn a_held_window_with_room_grows_and_survives_rebalancing() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    for n in 0..20 {
        store
            .apply(Event::Item(history_item(&format!("row-{n:03}"), "step")))
            .unwrap();
    }
    store.window().unwrap();
    assert_eq!(store.seek(5).unwrap(), PageResult::Cached);
    for n in 20..30 {
        store
            .apply(Event::Item(history_item(&format!("row-{n:03}"), "step")))
            .unwrap();
    }
    let grown = store.window().unwrap();
    assert_eq!(grown.items.len(), 30);
    assert!(!grown.has_later);
    store.rebalance().unwrap();
    for n in 30..WINDOW_ITEMS + 10 {
        store
            .apply(Event::Item(history_item(&format!("row-{n:03}"), "step")))
            .unwrap();
    }
    let full = store.window().unwrap();
    assert_eq!(full.items[0].id, "row-000");
    assert!(full.has_later);
    assert_eq!(
        full.history.total(full.items.len()),
        WINDOW_ITEMS as u64 + 10
    );
}

#[test]
fn deleting_the_tail_reanchors_a_forward_window() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    store
        .put(history_item("completed", "The previous reply"), false)
        .unwrap();
    store
        .put(
            history_item("undelivered", &"x".repeat(WINDOW_BYTES * 4)),
            false,
        )
        .unwrap();
    store.window().unwrap();
    for _ in 0..2 {
        store.earlier().unwrap();
        store.window().unwrap();
    }
    store.later().unwrap();
    let draft = store.window().unwrap();
    assert!(draft.has_later);
    assert_eq!(
        store.forward.unwrap().0,
        store.ordinal("undelivered").unwrap().unwrap()
    );

    store
        .apply(Event::ItemsRemoved {
            ids: vec!["undelivered".into()],
        })
        .unwrap();
    let remaining = store.window().unwrap();
    assert_eq!(remaining.items.len(), 1);
    assert_eq!(remaining.items[0].id, "completed");
    assert!(!remaining.has_earlier && !remaining.has_later);
}

#[test]
fn history_extents_follow_inserts_removals_and_ordinal_rebalancing() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    for index in 0..300 {
        store
            .put(history_item(&format!("row-{index:03}"), "message"), false)
            .unwrap();
    }
    store
        .apply(Event::History {
            items: vec![history_item("row-041", "overlap")],
            has_earlier: true,
            unfetched: Some(100),
        })
        .unwrap();
    assert_eq!(store.window().unwrap().history.unfetched, Some(59));
    store.seek(100).unwrap();
    let before = store.window().unwrap();
    store.put(history_item("older", "older"), true).unwrap();
    store.put(history_item("newer", "newer"), false).unwrap();
    store
        .apply(Event::ItemsRemoved {
            ids: vec!["row-003".into(), "row-299".into(), "missing".into()],
        })
        .unwrap();
    let edited = store.window().unwrap();
    assert_eq!(edited.history, before.history);
    store.rebalance().unwrap();
    let remapped = store.window().unwrap();
    assert_eq!(remapped.history, edited.history);
    assert_eq!(remapped.items, edited.items);
    store
        .apply(Event::Reset {
            reason: "reset".into(),
        })
        .unwrap();
    assert!(store.seek(0).is_err());
    assert_eq!(store.window().unwrap().history.total(0), 0);
}

#[test]
fn repeating_a_seek_keeps_a_single_row_window_on_the_requested_item() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    for index in 0..3 {
        store
            .put(image(&format!("image-{index}"), 16, 2_500_000), false)
            .unwrap();
    }
    for _ in 0..2 {
        assert_eq!(store.seek(0).unwrap(), PageResult::Cached);
        let window = store.window().unwrap();
        assert_eq!(window.items.len(), 1);
        assert_eq!(window.items[0].id, "image-0");
        assert_eq!(window.history.after, 2);
    }
}

/// Inline images just before the sought item count against the quarter
/// of the window that goes before it, as the window charges them.
#[test]
fn a_seek_past_large_images_reaches_its_item() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    for n in 0..200 {
        let id = format!("row-{n:03}");
        let item = match n {
            100 | 105 | 110 => image(&id, 5, 1_200_000 + n * 1_000),
            // Newest images the latest window cannot reach past, so the
            // seek places the window itself.
            190 | 195 => image(&id, 5, 1_600_000),
            _ => history_item(&id, "message"),
        };
        store.apply(Event::Item(item)).unwrap();
    }
    store.seek(120).unwrap();
    let window = store.window().unwrap();
    assert!(
        window.items.iter().any(|item| item.id == "row-120"),
        "{:?}",
        window.items.iter().map(|item| &item.id).collect::<Vec<_>>()
    );
    assert_eq!(window.items[0].id, "row-111", "the images stay before it");
}

fn image(id: &str, description: usize, data: usize) -> Item {
    Item {
        id: id.into(),
        role: Role::Assistant,
        at: None,
        started_at: None,
        content: ItemContent::Image {
            path: "x".repeat(data),
            description: "d".repeat(description),
            reference: None,
            steered: false,
        },
    }
}

/// The items before a sought one leave room for it: one nearly as large
/// as a window is in the window, after as many of them as fit beside it.
#[test]
fn a_seek_leaves_room_for_a_large_sought_item() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    let body = "x".repeat(24 * 1024);
    for n in 0..60 {
        let id = format!("row-{n:03}");
        let item = match n {
            50 => image(&id, 16, 2_400_000),
            // Newest images the latest window cannot reach past, so the
            // seek places the window itself.
            58 | 59 => image(&id, 16, 1_600_000),
            _ => history_item(&id, &body),
        };
        store.apply(Event::Item(item)).unwrap();
    }
    store.seek(50).unwrap();
    let window = store.window().unwrap();
    let ids: Vec<_> = window.items.iter().map(|item| item.id.as_str()).collect();
    let at = ids.iter().position(|id| *id == "row-050");
    let at = at.unwrap_or_else(|| panic!("{ids:?}"));
    assert!(at > 0, "the items that fit beside it go before it: {ids:?}");
    let ItemContent::Image { path, .. } = &window.items[at].content else {
        panic!("{:?}", window.items[at]);
    };
    assert_eq!(path.len(), 2_400_000, "its image is shown whole");
}

/// An image whose description is paged repeats its attachment in each of
/// its rows, and a seek counts it in each: counted once, the image before
/// the sought one would fit the quarter of the window that goes before it.
#[test]
fn a_seek_counts_a_paged_images_attachment_in_each_of_its_rows() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    for n in 0..60 {
        let id = format!("row-{n:03}");
        let item = match n {
            49 => image(&id, 4 * PART_BYTES, 200_000),
            50 => image(&id, 16, 1_750_000),
            // Newest images the latest window cannot reach past, so the
            // seek places the window itself.
            58 | 59 => image(&id, 16, 1_600_000),
            _ => history_item(&id, "message"),
        };
        store.apply(Event::Item(item)).unwrap();
    }
    store.seek(50).unwrap();
    let window = store.window().unwrap();
    let ids: Vec<_> = window.items.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(ids.first(), Some(&"row-050"), "{ids:?}");
}

/// Near the end, a seek is answered by the latest window only when that
/// window holds the item: newest items too large for it to reach back
/// that far leave the item to an ordinary seek.
#[test]
fn a_seek_near_the_end_takes_the_latest_window_only_where_it_reaches() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    let body = "x".repeat(64 * 1024);
    for n in 0..150 {
        store
            .apply(Event::Item(history_item(&format!("row-{n:03}"), &body)))
            .unwrap();
    }
    let latest = store.window().unwrap();
    assert!(latest.items.len() < WINDOW_ITEMS / 2, "the bytes bound it");
    let reached = 150 - latest.items.len();
    // Within the last half-window of items, but before the latest window.
    let sought = 150 - WINDOW_ITEMS / 2 + 4;
    assert!(sought < reached);
    store.seek(sought as u64).unwrap();
    let window = store.window().unwrap();
    assert!(
        window
            .items
            .iter()
            .any(|item| item.id == format!("row-{sought:03}"))
    );
    assert!(window.has_later);
    // One the latest window holds is answered by it.
    store.seek(reached as u64 + 1).unwrap();
    let window = store.window().unwrap();
    assert!(!window.has_later);
    assert_eq!(window.items.last().unwrap().id, "row-149");
}

/// A window of large items holds fewer than the quarter of a window a
/// seek would otherwise start before its item, and still reaches it.
#[test]
fn a_seek_among_large_items_reaches_its_item() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    let body = "x".repeat(100 * 1024);
    for n in 0..110 {
        store
            .apply(Event::Item(history_item(&format!("row-{n:03}"), &body)))
            .unwrap();
    }
    store.seek(40).unwrap();
    let window = store.window().unwrap();
    assert!(
        window.items.len() <= WINDOW_ITEMS / 4,
        "the bytes bound the window"
    );
    assert!(window.items.iter().any(|item| item.id == "row-040"));
    assert!(window.history.before > 40 - WINDOW_ITEMS as u64 / 4);
    assert_eq!(window.history.total(window.items.len()), 110);
}

/// History the provider has not handed over is counted as it reported
/// it, after what the cache already holds of it from an earlier run.
#[test]
fn windows_count_the_history_the_provider_still_holds() {
    let messages = |start, end| {
        (start..end)
            .map(|n| history_item(&format!("row-{n:03}"), "message"))
            .collect::<Vec<_>>()
    };
    let page = |items, unfetched| Event::History {
        items,
        has_earlier: true,
        unfetched,
    };
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    store.apply(page(messages(300, 400), Some(300))).unwrap();
    let newest = store.window().unwrap();
    assert_eq!(newest.history.unfetched, Some(300));
    assert_eq!(
        newest.history.earlier(),
        newest.history.before + 300,
        "the history before the window is what is cached and what is not"
    );
    // A provider that cannot tell still says that there is more.
    store.apply(page(messages(250, 300), None)).unwrap();
    let unknown = store.window().unwrap();
    assert_eq!(unknown.history.unfetched, None);
    assert!(unknown.has_earlier);
    store.apply(page(messages(200, 250), Some(200))).unwrap();
    assert_eq!(store.window().unwrap().history.unfetched, Some(200));

    // A later run of the provider starts again from its newest page,
    // and counts the history this cache already holds as not handed over.
    store.apply(page(messages(300, 400), Some(300))).unwrap();
    store.latest();
    let resumed = store.window().unwrap();
    assert_eq!(
        resumed.history.unfetched,
        Some(200),
        "the 100 rows before the newest page that are cached are not counted twice"
    );
    assert_eq!(
        resumed.history.earlier() + resumed.items.len() as u64,
        400,
        "the window and the history before it are the whole conversation"
    );
    // A provider that says it has nothing more holds nothing unfetched,
    // and neither does one that is reset.
    store
        .apply(Event::History {
            items: messages(0, 200),
            has_earlier: false,
            unfetched: Some(7),
        })
        .unwrap();
    assert_eq!(store.window().unwrap().history.unfetched, Some(0));
    store
        .apply(Event::Reset {
            reason: String::new(),
        })
        .unwrap();
    assert_eq!(store.window().unwrap().history.unfetched, Some(0));
}

/// A slide whose kept half fills the byte budget would hold nothing new,
/// so it pages from the old edge instead and still reaches earlier rows.
#[test]
fn a_slide_with_no_room_beside_its_kept_half_still_makes_progress() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    store
        .apply(Event::Item(history_item("older", &"o".repeat(PART_BYTES))))
        .unwrap();
    store
        .apply(Event::Item(history_item(
            "big",
            &"b".repeat(23 * PART_BYTES),
        )))
        .unwrap();
    for n in 0..30 {
        store
            .apply(Event::Item(history_item(&format!("small-{n:02}"), "s")))
            .unwrap();
    }
    let latest = store.window().unwrap();
    assert_eq!(latest.items[0].id, "big");
    assert!(latest.has_earlier);
    store.earlier().unwrap();
    let older = store.window().unwrap();
    assert_eq!(older.items[0].id, "older");
    assert_eq!(older.items[1].id, "big");
    assert!(older.has_later);
}

#[test]
fn later_at_live_end_is_idempotent_without_replacing_the_displayed_window() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    for id in ["older", "newer"] {
        store.apply(Event::Item(history_item(id, id))).unwrap();
    }
    let page = store.window().unwrap();
    assert_eq!(store.later().unwrap(), PageResult::AlreadyAtEdge);
    assert!(!store.dirty);
    assert_eq!(store.window().unwrap().items, page.items);
}

#[test]
fn earlier_at_start_is_idempotent_without_replacing_the_displayed_window() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    for id in ["older", "newer"] {
        store.apply(Event::Item(history_item(id, id))).unwrap();
    }
    let page = store.window().unwrap();
    assert!(!page.has_earlier);
    assert_eq!(store.earlier().unwrap(), PageResult::AlreadyAtEdge);
    assert!(!store.dirty);
    assert_eq!(store.window().unwrap().items, page.items);
}

#[test]
fn window_sized_attachment_does_not_stall_pagination_overlap() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    store
        .apply(Event::Item(history_item("older", &"o".repeat(PART_BYTES))))
        .unwrap();
    store
        .apply(Event::Item(Item {
            id: "image".into(),
            role: Role::Assistant,
            at: None,
            started_at: None,
            content: ItemContent::Image {
                path: "x".repeat(WINDOW_BYTES - 32 * 1024),
                description: "image".into(),
                reference: None,
                steered: false,
            },
        }))
        .unwrap();
    store
        .apply(Event::Item(history_item("newer", &"n".repeat(PART_BYTES))))
        .unwrap();
    assert_eq!(store.window().unwrap().items[0].id, "newer");
    store.earlier().unwrap();
    assert_eq!(store.window().unwrap().items[0].id, "image");
    store.earlier().unwrap();
    assert_eq!(store.window().unwrap().items[0].id, "older");
    store.later().unwrap();
    assert_eq!(store.window().unwrap().items[0].id, "image");
    store.later().unwrap();
    assert_eq!(store.window().unwrap().items[0].id, "newer");
}

#[test]
fn forward_page_rebuild_and_reverse_preserve_both_cursors() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    for n in 0..500 {
        store
            .apply(Event::Item(history_item(&format!("row-{n:03}"), "message")))
            .unwrap();
    }
    store.window().unwrap();
    for _ in 0..3 {
        store.earlier().unwrap();
        store.window().unwrap();
    }
    store.later().unwrap();
    let page = store.window().unwrap();
    let cursors = (store.first, store.newest);
    let mut residents = page.items.clone();
    let rebuilt = store.window_reusing(&mut residents).unwrap();
    assert_eq!(rebuilt.items, page.items);
    assert_eq!((store.first, store.newest), cursors);
    store.earlier().unwrap();
    let previous = store.window().unwrap();
    assert!(
        previous
            .items
            .ends_with(&page.items[..=page.items.len() / 2])
    );
    assert!(previous.items.first().unwrap().id < page.items.first().unwrap().id);
}

fn rows(start: usize, end: usize) -> Vec<Item> {
    (start..end)
        .map(|n| history_item(&format!("row-{n:03}"), "message"))
        .collect()
}

/// A window with room keeps everything it shows and grows into the
/// provider's earlier page. Only a full window slides by half, and the
/// live tail survives paging back and forth.
#[test]
fn provider_history_grows_a_window_with_room_and_live_tail_survives_forward_navigation() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    store
        .apply(Event::History {
            items: rows(200, 250),
            has_earlier: true,
            unfetched: None,
        })
        .unwrap();
    let initial = store.window().unwrap();
    assert_eq!(store.earlier().unwrap(), PageResult::AskProvider);
    assert!(store.pending_earlier.is_none(), "a window with room grows");
    store
        .apply(Event::History {
            items: rows(0, 200),
            has_earlier: false,
            unfetched: None,
        })
        .unwrap();
    let grown = store.window().unwrap();
    assert!(grown.items.ends_with(&initial.items));
    assert_eq!(grown.items.len(), WINDOW_ITEMS);
    assert_eq!(grown.items[0].id, "row-122");
    assert!(grown.has_earlier);
    assert!(!grown.has_later);
    // Full now, so the cached history before it slides it by half.
    assert_eq!(store.earlier().unwrap(), PageResult::Cached);
    let older = store.window().unwrap();
    assert!(
        older
            .items
            .ends_with(&grown.items[..=grown.items.len() / 2])
    );
    assert_eq!(older.items[0].id, "row-059");
    store
        .apply(Event::Item(history_item(
            "row-250",
            "live arrived while reading history",
        )))
        .unwrap();
    let held = store.window().unwrap();
    assert_eq!(held.items, older.items);
    store.later().unwrap();
    let recent = store.window().unwrap();
    assert!(
        recent
            .items
            .starts_with(&older.items[older.items.len() / 2..])
    );
    assert_eq!(recent.items.last().unwrap().id, "row-250");
    assert!(!recent.has_later);
    assert!(store.forward.is_none());
    store
        .apply(Event::Item(history_item("row-251", "live resumes")))
        .unwrap();
    assert_eq!(store.window().unwrap().items.last().unwrap().id, "row-251");
}

/// A provider's page can amount to a few rows, as when its records are
/// mostly tool calls and bookkeeping the transcript does not show. The
/// window asks for earlier pages itself until its budget is met: one at a
/// time, only once the window has been read, and not again after a
/// request fails.
#[test]
fn a_window_with_room_asks_for_earlier_pages_until_its_budget_is_met() {
    const PAGE: usize = 10;
    const TOTAL: usize = 300;
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    store
        .apply(Event::History {
            items: rows(TOTAL - PAGE, TOTAL),
            has_earlier: true,
            unfetched: None,
        })
        .unwrap();
    assert!(!store.fill(), "nothing is asked before the window is read");
    assert_eq!(store.window().unwrap().items.len(), PAGE);
    let mut start = TOTAL - PAGE;
    let mut pages = 0;
    while store.fill() {
        assert!(!store.fill(), "one page at a time");
        assert!(!store.wants_fill());
        pages += 1;
        start -= PAGE;
        store
            .apply(Event::History {
                items: rows(start, start + PAGE),
                has_earlier: start > 0,
                unfetched: None,
            })
            .unwrap();
        assert!(!store.fill(), "a page waits for the window to be read");
        let window = store.window().unwrap();
        assert_eq!(window.items.last().unwrap().id, "row-299");
        assert!(!window.has_later);
    }
    // Until the cache holds more than the window can show.
    assert_eq!(pages, (WINDOW_ITEMS + 1).div_ceil(PAGE) - 1);
    let window = store.window().unwrap();
    assert_eq!(window.items.len(), WINDOW_ITEMS);
    assert_eq!(
        window.items[0].id,
        format!("row-{:03}", TOTAL - WINDOW_ITEMS)
    );
    assert!(window.has_earlier);
    assert!(!store.fill(), "a full window asks for nothing more");

    // A request that fails is not retried until a page arrives.
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    store
        .apply(Event::History {
            items: rows(290, 300),
            has_earlier: true,
            unfetched: None,
        })
        .unwrap();
    store.window().unwrap();
    assert!(store.fill());
    store.apply(Event::HistoryLoading(false)).unwrap();
    store.window().unwrap();
    assert!(!store.fill());
    assert!(!store.adopt_fill(), "nothing is on its way for a reader");
    // A page the reader asked for clears it.
    assert_eq!(store.earlier().unwrap(), PageResult::AskProvider);
    store
        .apply(Event::History {
            items: rows(280, 290),
            has_earlier: true,
            unfetched: None,
        })
        .unwrap();
    assert_eq!(store.window().unwrap().items.len(), 20);
    assert!(store.fill());
    // A provider that answers later ends a failed request, then reports
    // its error. Nobody asked for this page, so nobody is shown it.
    store.apply(Event::HistoryLoading(true)).unwrap();
    store.apply(Event::HistoryLoading(false)).unwrap();
    assert!(
        store
            .apply(Event::HistoryError("refused".into()))
            .unwrap()
            .is_empty()
    );
    assert!(!store.fill());
    // The next error is someone else's.
    assert_eq!(
        store.apply(Event::HistoryError("later".into())).unwrap(),
        [Event::HistoryError("later".into())]
    );
    // A page that a reader adopts while it is on its way is theirs: its
    // failure is shown.
    store
        .apply(Event::History {
            items: rows(270, 280),
            has_earlier: true,
            unfetched: None,
        })
        .unwrap();
    store.window().unwrap();
    assert!(store.fill());
    assert!(store.adopt_fill());
    assert!(!store.adopt_fill());
    assert_eq!(
        store.apply(Event::HistoryError("refused".into())).unwrap(),
        [Event::HistoryError("refused".into())]
    );
    store
        .apply(Event::Reset {
            reason: "replaced".into(),
        })
        .unwrap();
    store.window().unwrap();
    assert!(!store.fill(), "a reset conversation has no earlier history");
}

#[test]
fn chunked_output_pages_continue_without_losing_or_duplicating_bytes() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    let text = "x".repeat(WINDOW_BYTES * 3);
    store
        .apply(Event::Item(history_item("large", &text)))
        .unwrap();
    let mut page = store.window().unwrap();
    while page.has_earlier {
        store.earlier().unwrap();
        page = store.window().unwrap();
    }
    let mut seen = std::collections::HashSet::new();
    let mut bytes = 0;
    loop {
        for item in &page.items {
            if seen.insert(item.id.clone())
                && let ItemContent::Text { text, .. } = &item.content
            {
                bytes += text.len();
            }
        }
        if !page.has_later {
            break;
        }
        let kept = page.items[page.items.len() / 2..].to_vec();
        let boundary = page.items.last().unwrap().id.clone();
        store.later().unwrap();
        page = store.window().unwrap();
        assert!(page.items.starts_with(&kept));
        assert_ne!(page.items.last().unwrap().id, boundary);
    }
    assert_eq!(bytes, text.len());
}

#[test]
fn overlapping_history_inserts_prefix_middle_and_suffix_without_replacing_live_output() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    for id in ["A", "C"] {
        store.apply(Event::Item(history_item(id, "live"))).unwrap();
    }
    store
        .apply(Event::History {
            items: ["prefix", "A", "B", "C", "D"]
                .map(|id| history_item(id, "replay"))
                .to_vec(),
            has_earlier: false,
            unfetched: None,
        })
        .unwrap();
    assert_eq!(ids(&mut store), ["prefix", "A", "B", "C", "D"]);
    store
        .apply(Event::TextDelta {
            id: "C".into(),
            role: Role::Assistant,
            thinking: false,
            delta: " update".into(),
        })
        .unwrap();
    store
        .apply(Event::LatestHistory {
            items: ["B", "C", "D", "E"]
                .map(|id| history_item(id, "stale"))
                .to_vec(),
            has_earlier: false,
            unfetched: None,
        })
        .unwrap();
    assert_eq!(ids(&mut store), ["prefix", "A", "B", "C", "D", "E"]);
    assert!(
        matches!(&store.window().unwrap().items[3].content, ItemContent::Text { text, .. } if text == "live update")
    );
}

#[test]
fn local_notice_keeps_its_position_through_progress_and_history_refresh() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    let prompt = history_item("prompt", "Start");
    let mut notice = history_item("codex-retry:test", "Reconnecting... 1/2");
    notice.role = Role::System;
    let answer = history_item("answer", "Recovered");
    for item in [prompt.clone(), notice, answer.clone()] {
        assert!(store.apply(Event::Item(item)).unwrap().is_empty());
    }
    store
        .apply(Event::LatestHistory {
            items: vec![prompt, answer],
            has_earlier: false,
            unfetched: None,
        })
        .unwrap();
    assert_eq!(ids(&mut store), ["prompt", "codex-retry:test", "answer"]);
    let snapshot = store.window().unwrap();
    assert_eq!(snapshot.items[1].role, Role::System);
    assert!(snapshot.items[1].at.is_some());
}

#[test]
fn disjoint_latest_appends_and_disjoint_earlier_prepends() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    for id in ["A", "B"] {
        store.apply(Event::Item(history_item(id, id))).unwrap();
    }
    store
        .apply(Event::LatestHistory {
            items: ["D", "E"].map(|id| history_item(id, id)).to_vec(),
            has_earlier: true,
            unfetched: None,
        })
        .unwrap();
    store
        .apply(Event::History {
            items: ["Y", "Z"].map(|id| history_item(id, id)).to_vec(),
            has_earlier: false,
            unfetched: None,
        })
        .unwrap();
    assert_eq!(ids(&mut store), ["Y", "Z", "A", "B", "D", "E"]);
}

#[test]
fn latest_history_does_not_satisfy_an_older_cursor_left_after_failure() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    // A full window slides to show an earlier page.
    store
        .apply(Event::History {
            items: rows(0, WINDOW_ITEMS),
            has_earlier: true,
            unfetched: None,
        })
        .unwrap();
    store.window().unwrap();
    assert_eq!(store.earlier().unwrap(), PageResult::AskProvider);
    assert!(store.pending_earlier.is_some());
    store
        .apply(Event::LatestHistory {
            items: vec![history_item("B", "B")],
            has_earlier: false,
            unfetched: None,
        })
        .unwrap();
    assert!(store.pending_earlier.is_none());
    assert!(!store.window().unwrap().has_later);
    let ids = ids(&mut store);
    assert_eq!(ids.len(), WINDOW_ITEMS);
    assert_eq!(ids[WINDOW_ITEMS - 2..], ["row-127", "B"]);
}

#[test]
fn latest_history_response_preserves_newer_live_items_after_its_request_boundary() {
    for with_cached_items in [false, true] {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        if with_cached_items {
            store.apply(Event::Item(history_item("A", "A"))).unwrap();
            // Capture must include buffered text, not just flushed items.
            store
                .apply(Event::TextDelta {
                    id: "B".into(),
                    role: Role::Assistant,
                    thinking: false,
                    delta: "B".into(),
                })
                .unwrap();
        }
        store.apply(Event::LatestHistoryStarted).unwrap();
        store.apply(Event::Item(history_item("F", "live"))).unwrap();
        store
            .apply(Event::LatestHistory {
                items: ["D", "E"].map(|id| history_item(id, id)).to_vec(),
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        assert_eq!(
            ids(&mut store),
            if with_cached_items {
                vec!["A", "B", "D", "E", "F"]
            } else {
                vec!["D", "E", "F"]
            }
        );
        assert!(store.latest_boundary.is_none());
    }
}

#[test]
fn latest_history_boundary_survives_rebalance_and_keeps_the_held_page() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    for id in ["A", "B"] {
        store.apply(Event::Item(history_item(id, id))).unwrap();
    }
    store
        .db
        .execute(
            "UPDATE items SET ordinal=CASE id WHEN 'A' THEN 1 ELSE 2 END",
            [],
        )
        .unwrap();
    store.end = Some((2, 0));
    store.apply(Event::LatestHistoryStarted).unwrap();
    store.apply(Event::Item(history_item("F", "live"))).unwrap();
    store
        .db
        .execute("UPDATE items SET ordinal=3 WHERE id='F'", [])
        .unwrap();
    store
        .apply(Event::LatestHistory {
            items: ["D", "E"].map(|id| history_item(id, id)).to_vec(),
            has_earlier: false,
            unfetched: None,
        })
        .unwrap();
    assert_eq!(store.end, Some((2 * ORDINAL_STRIDE, 0)));
    assert_eq!(ids(&mut store), ["A"]);
    store.latest();
    assert_eq!(ids(&mut store), ["A", "B", "D", "E", "F"]);
}

#[test]
fn latest_history_boundary_uses_the_predecessor_if_its_item_is_removed() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    for id in ["A", "B"] {
        store.apply(Event::Item(history_item(id, id))).unwrap();
    }
    store.apply(Event::LatestHistoryStarted).unwrap();
    store.apply(Event::Item(history_item("F", "live"))).unwrap();
    store
        .apply(Event::ItemsRemoved {
            ids: vec!["B".into()],
        })
        .unwrap();
    store
        .apply(Event::LatestHistory {
            items: vec![history_item("D", "D")],
            has_earlier: false,
            unfetched: None,
        })
        .unwrap();
    assert_eq!(ids(&mut store), ["A", "D", "F"]);
}

#[test]
fn latest_history_boundary_clears_on_failure_reset_and_exit() {
    for event in [
        Event::HistoryLoading(false),
        Event::Reset {
            reason: "reset".into(),
        },
        Event::Exited { code: None },
        Event::Error {
            message: "failed".into(),
            fatal: true,
        },
    ] {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        store.apply(Event::LatestHistoryStarted).unwrap();
        assert!(store.latest_boundary.is_some());
        store.apply(event).unwrap();
        assert!(store.latest_boundary.is_none());
    }
}

#[test]
fn exhausted_ordinal_gap_rebalances_without_moving_chunk_cursors() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    store
        .apply(Event::Item(history_item("A", &"x".repeat(3 * PART_BYTES))))
        .unwrap();
    store.apply(Event::Item(history_item("C", "live"))).unwrap();
    store
        .db
        .execute(
            "UPDATE items SET ordinal=CASE id WHEN 'A' THEN 1 ELSE 2 END",
            [],
        )
        .unwrap();
    store.end = Some((1, 2));
    store.first = Some((1, 0));
    store.pending_earlier = Some((2, 0));
    store
        .merge_history(
            vec![
                history_item("A", "stale"),
                history_item("B", "middle"),
                history_item("C", "stale"),
            ],
            true,
            None,
            ItemOrigin::History,
        )
        .unwrap();
    assert_eq!(store.end, Some((ORDINAL_STRIDE, 2)));
    assert_eq!(store.first, Some((ORDINAL_STRIDE, 0)));
    assert_eq!(store.pending_earlier, Some((2 * ORDINAL_STRIDE, 0)));
    let page = store.window().unwrap();
    assert_eq!(page.items.len(), 2);
    assert!(page.has_later);
    assert_eq!(
        page.items
            .iter()
            .map(|item| item.content.byte_len())
            .sum::<usize>(),
        2 * PART_BYTES
    );
    store.latest();
    let page = store.window().unwrap();
    assert_eq!(page.items.last().unwrap().id, "C");
    assert_eq!(page.items[3].id, "B");
}

#[test]
fn latest_or_failed_request_prevents_a_late_history_response_from_repinning() {
    let cancellations: [fn(&mut Store); 3] = [Store::latest, Store::history_failed, |store| {
        store.apply(Event::HistoryLoading(false)).unwrap();
    }];
    for cancel in cancellations {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        let text = |id: &str| Item {
            id: id.into(),
            role: Role::Assistant,
            content: ItemContent::Text {
                text: id.into(),
                thinking: false,
                phase: Phase::Final,
            },
            started_at: None,
            at: None,
        };
        // A full window slides to show an earlier page.
        let mut items = rows(1, WINDOW_ITEMS);
        items.push(text("current"));
        store
            .apply(Event::History {
                items,
                has_earlier: true,
                unfetched: None,
            })
            .unwrap();
        assert!(store.window().unwrap().has_earlier);
        assert_eq!(store.earlier().unwrap(), PageResult::AskProvider);
        assert!(store.pending_earlier.is_some());
        cancel(&mut store);
        assert!(store.pending_earlier.is_none());
        store
            .apply(Event::History {
                items: vec![text("older")],
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        let window = store.window().unwrap();
        assert!(!window.has_later);
        assert_eq!(window.items.last().unwrap().id, "current");
    }
}

#[test]
fn oversized_unicode_item_pages_without_losing_bytes() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    let original = "abcé🙂".repeat(600_000);
    store
        .apply(Event::Item(Item {
            id: "large".into(),
            role: Role::Assistant,
            content: ItemContent::Text {
                text: original.clone(),
                thinking: false,
                phase: Phase::Final,
            },
            started_at: None,
            at: None,
        }))
        .unwrap();
    let mut pages = Vec::new();
    loop {
        let page = store.window().unwrap();
        let bytes: usize = page
            .items
            .iter()
            .map(|item| match &item.content {
                ItemContent::Text { text, .. } => text.len(),
                _ => panic!("unexpected content"),
            })
            .sum();
        assert!(bytes <= WINDOW_BYTES);
        pages.push(page.items);
        if !page.has_earlier {
            break;
        }
        assert_eq!(store.earlier().unwrap(), PageResult::Cached);
    }
    pages.reverse();
    let mut seen = std::collections::HashSet::new();
    let mut restored = String::new();
    for item in pages.into_iter().flatten() {
        if seen.insert(item.id.clone())
            && let ItemContent::Text { text, .. } = &item.content
        {
            restored.push_str(text);
        }
    }
    assert!(
        restored == original,
        "overlapping Unicode pages must reconstruct every original byte once"
    );
    store.latest();
    assert!(!store.window().unwrap().has_later);
}
#[test]
fn delivery_round_trips_with_its_body_paged_like_prose() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    let delivery = ItemContent::Delivery {
        kind: crate::chat::DeliveryKind::Report,
        from: "general-purpose".into(),
        sender: "a17925ac2cee519e2".into(),
        summary: String::new(),
        body: "## Findings\n".repeat(16),
    };
    store
        .apply(Event::Item(Item {
            id: "report".into(),
            role: Role::User,
            content: delivery.clone(),
            started_at: None,
            at: None,
        }))
        .unwrap();
    let window = store.window().unwrap();
    assert_eq!(window.items.len(), 1);
    assert_eq!(window.items[0].content, delivery);
}

/// A 2 MiB screenshot used to be rejected by the 64 KiB identity guard, which
/// killed the provider and prevented the session from reopening.
#[test]
fn inline_image_far_past_the_identity_budget_round_trips() {
    use crate::chat::OpeningTitle;

    let mut store = Store::at(std::env::temp_dir()).unwrap();
    store.apply(Event::OpeningHistoryComplete).unwrap();
    let payload = format!("data:image/png;base64,{}", "QUJD".repeat(512 * 1024));
    let events = store
        .apply(Event::Item(Item {
            id: "shot".into(),
            role: Role::User,
            content: ItemContent::Image {
                path: payload,
                description: "screenshot".into(),
                reference: None,
                steered: false,
            },
            started_at: None,
            at: None,
        }))
        .unwrap();
    assert_eq!(events, [Event::OpeningTitle(OpeningTitle::Image)]);
    let window = store.window().unwrap();
    assert_eq!(window.items.len(), 1);
    match &window.items[0].content {
        ItemContent::Image {
            path, description, ..
        } => {
            assert!(path.starts_with(store.directory().to_str().unwrap()));
            assert!(crate::chat::is_cached_inline_image(std::path::Path::new(
                path
            )));
            assert_eq!(fs::read(path).unwrap(), b"ABC".repeat(512 * 1024));
            assert_eq!(description, "screenshot");
        }
        other => panic!("unexpected content {other:?}"),
    }
    // The session stays usable: later items still apply and page.
    store
        .apply(Event::Item(Item {
            id: "after".into(),
            role: Role::Assistant,
            content: ItemContent::Text {
                text: "ok".into(),
                thinking: false,
                phase: Phase::Final,
            },
            started_at: None,
            at: None,
        }))
        .unwrap();
    assert_eq!(store.window().unwrap().items.len(), 2);
}
#[test]
fn image_payloads_share_one_file_and_invalid_payloads_do_not_end_history() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    for id in ["a", "b", "invalid"] {
        let warnings = store
            .apply(Event::Item(Item {
                id: id.into(),
                role: Role::Assistant,
                started_at: None,
                at: None,
                content: ItemContent::Image {
                    path: if id == "invalid" {
                        "data:image/png;base64,%%%".into()
                    } else {
                        "data:image/png;base64,QUJD".into()
                    },
                    description: id.into(),
                    reference: None,
                    steered: false,
                },
            }))
            .unwrap();
        assert_eq!(warnings.is_empty(), id != "invalid");
    }
    let window = store.window().unwrap();
    assert_eq!(window.items.len(), 3);
    let path = |index: usize| match &window.items[index].content {
        ItemContent::Image { path, .. } => path,
        _ => unreachable!(),
    };
    assert_eq!(path(0), path(1));
    assert!(path(2).is_empty());
    let image_path = PathBuf::from(path(0));
    assert_eq!(
        fs::metadata(&image_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(postcard::to_stdvec(&window.items).unwrap().len() < 1024);
    drop(store);
    assert!(!image_path.exists());
}
/// Unbounded identity metadata shortens display fields in place without
/// marking the chat as failed.
#[test]
fn oversized_identity_metadata_shortens_without_failing() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    let events = store
        .apply(Event::Item(Item {
            id: "call".into(),
            role: Role::Assistant,
            content: ItemContent::Tool {
                name: "n".repeat(128 * 1024),
                input: "{}".into(),
                output: String::new(),
                status: crate::chat::ToolStatus::Running,
            },
            started_at: None,
            at: None,
        }))
        .unwrap();
    assert!(events.is_empty(), "{events:?}");
    let events = store
        .apply(Event::Item(Item {
            id: "toolu_01long_cmd".into(),
            role: Role::Assistant,
            content: ItemContent::Command {
                label: "Run script".into(),
                command: format!("echo {}", "a".repeat(128 * 1024)),
                working_directory: "/repo".into(),
                action: CommandAction::Run,
                status: ToolStatus::Succeeded,
                exit_code: Some(0),
                duration_ms: Some(12),
                output: "ok\n".into(),
            },
            started_at: None,
            at: None,
        }))
        .unwrap();
    assert!(events.is_empty(), "{events:?}");
    let window = store.window().unwrap();
    assert_eq!(window.items.len(), 2);
    match &window.items[0].content {
        ItemContent::Tool { name, input, .. } => {
            assert!(name.len() <= NAME_BYTES);
            assert!(name.ends_with(SHORTENED), "{name:?}");
            assert_eq!(input, "{}");
        }
        other => panic!("unexpected content {other:?}"),
    }
    match &window.items[1].content {
        ItemContent::Command {
            label,
            command,
            working_directory,
            output,
            ..
        } => {
            assert_eq!(label, "Run script");
            assert!(command.len() <= NAME_BYTES);
            assert!(command.ends_with(SHORTENED), "{command:?}");
            assert_eq!(working_directory, "/repo");
            assert_eq!(output, "ok\n");
        }
        other => panic!("unexpected content {other:?}"),
    }
}

/// Replaying history with a shortened item and an uncacheable item places each
/// inline without emitting a chat error or duplicating notices on replay.
#[test]
fn history_with_oversized_items_places_notice_inline_without_error() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    let items = vec![
        history_item("before", "Checking the build."),
        Item {
            id: "toolu_short".into(),
            role: Role::Assistant,
            content: ItemContent::Command {
                label: "Run build".into(),
                command: format!("cargo test {}", "x".repeat(80 * 1024)),
                working_directory: "/repo".into(),
                action: CommandAction::Run,
                status: ToolStatus::Succeeded,
                exit_code: Some(0),
                duration_ms: None,
                output: "passed\n".into(),
            },
            started_at: None,
            at: None,
        },
        Item {
            id: "u".repeat(METADATA_LIMIT + 1),
            role: Role::Assistant,
            content: ItemContent::Tool {
                name: "Bash".into(),
                input: "{}".into(),
                output: String::new(),
                status: ToolStatus::Succeeded,
            },
            started_at: None,
            at: None,
        },
        history_item("after", "Done."),
    ];
    for _ in 0..2 {
        let events = store
            .apply(Event::History {
                items: items.clone(),
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        assert_eq!(events, [Event::HistoryRecovered]);
    }
    let window = store.window().unwrap();
    assert_eq!(window.items.len(), 4);
    assert_eq!(window.items[0].id, "before");
    assert_eq!(window.items[1].id, "toolu_short");
    assert!(matches!(
        &window.items[1].content,
        ItemContent::Command { command, output, .. }
            if command.len() <= NAME_BYTES && command.ends_with(SHORTENED) && output == "passed\n"
    ));
    assert_eq!(window.items[2].role, Role::System);
    assert!(matches!(
        &window.items[2].content,
        ItemContent::Delivery {
            kind: DeliveryKind::Notice,
            summary,
            body,
            ..
        } if summary == "A tool call here was too large to show" && body.is_empty()
    ));
    assert_eq!(window.items[3].id, "after");
}

#[test]
fn short_id_uncached_notice_handles_removal_deltas_and_bidirectional_updates() {
    let oversized_image = |id: &str| Item {
        id: id.into(),
        role: Role::Assistant,
        content: ItemContent::Image {
            path: String::new(),
            description: String::new(),
            reference: Some(crate::chat::ImageReference {
                id: uuid::Uuid::nil(),
                number: 1,
                device: uuid::Uuid::nil(),
                name: "n".repeat(METADATA_LIMIT + 1),
                sha256: String::new(),
                extension: "png".into(),
            }),
            steered: false,
        },
        started_at: None,
        at: None,
    };

    // Event::ItemsRemoved removes an uncached notice even for a short provider ID.
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    store
        .apply(Event::Item(history_item("before", "Before")))
        .unwrap();
    assert!(
        store
            .apply(Event::Item(oversized_image("img-1")))
            .unwrap()
            .is_empty()
    );
    store
        .apply(Event::Item(history_item("after", "After")))
        .unwrap();
    let notice_id = uncached_notice_id("img-1");
    let ids: Vec<_> = store
        .window()
        .unwrap()
        .items
        .iter()
        .map(|item| item.id.clone())
        .collect();
    assert_eq!(ids, ["before", notice_id.as_str(), "after"]);
    assert!(
        store
            .apply(Event::ItemsRemoved {
                ids: vec!["img-1".into()]
            })
            .unwrap()
            .is_empty()
    );
    let ids: Vec<_> = store
        .window()
        .unwrap()
        .items
        .iter()
        .map(|item| item.id.clone())
        .collect();
    assert_eq!(ids, ["before", "after"]);
    assert_eq!(store.item_count, 2);

    // Updating a previously cached item to an uncacheable payload replaces it
    // at the same ordinal under its notice ID, keeps later deltas nonfatal,
    // and lets a subsequent smaller update reclaim the slot without duplicates.
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    store
        .apply(Event::Item(history_item("before", "Before")))
        .unwrap();
    store
        .apply(Event::Item(Item {
            id: "slot".into(),
            role: Role::Assistant,
            content: ItemContent::Tool {
                name: "Bash".into(),
                input: String::new(),
                output: "start".into(),
                status: ToolStatus::Running,
            },
            started_at: None,
            at: None,
        }))
        .unwrap();
    store
        .apply(Event::Item(history_item("after", "After")))
        .unwrap();

    assert!(
        store
            .apply(Event::Item(oversized_image("slot")))
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .apply(Event::OutputDelta {
                id: "slot".into(),
                offset: 5,
                delta: " more".into(),
            })
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .apply(Event::ToolInputDelta {
                id: "slot".into(),
                offset: 0,
                delta: "{}".into(),
            })
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .apply(Event::TextDelta {
                id: "slot".into(),
                role: Role::Assistant,
                thinking: false,
                delta: "frag".into(),
            })
            .unwrap()
            .is_empty()
    );
    let slot_notice = uncached_notice_id("slot");
    let window = store.window().unwrap();
    let ids: Vec<_> = window.items.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(ids, ["before", slot_notice.as_str(), "after"]);
    assert_eq!(store.item_count, 3);
    assert!(matches!(
        &window.items[1].content,
        ItemContent::Delivery {
            kind: DeliveryKind::Notice,
            summary,
            body,
            ..
        } if summary == "An image here was too large to show" && body.is_empty()
    ));

    // Reverse transition: a smaller update replaces the notice in place.
    assert!(
        store
            .apply(Event::Item(history_item("slot", "Recovered text")))
            .unwrap()
            .is_empty()
    );
    let window = store.window().unwrap();
    let ids: Vec<_> = window.items.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(ids, ["before", "slot", "after"]);
    assert_eq!(store.item_count, 3);
    assert!(matches!(
        &window.items[1].content,
        ItemContent::Text { text, .. } if text == "Recovered text"
    ));
}

#[test]
fn overlapping_history_anchored_on_an_uncacheable_item_preserves_order() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    let anchor = Item {
        id: "u".repeat(METADATA_LIMIT + 1),
        role: Role::Assistant,
        content: ItemContent::Tool {
            name: "Bash".into(),
            input: "{}".into(),
            output: String::new(),
            status: ToolStatus::Succeeded,
        },
        started_at: None,
        at: None,
    };
    let anchor_notice = uncached_notice_id(&anchor.id);

    let events = store
        .apply(Event::LatestHistory {
            items: vec![anchor.clone(), history_item("d", "D")],
            has_earlier: true,
            unfetched: None,
        })
        .unwrap();
    assert_eq!(events, [Event::HistoryRecovered]);
    assert!(store.provider_floor.is_some());
    assert!(store.opening_history_end.is_some());

    // Earlier page overlaps on the uncacheable anchor and places a, b before it.
    let events = store
        .apply(Event::History {
            items: vec![
                history_item("a", "A"),
                history_item("b", "B"),
                anchor.clone(),
            ],
            has_earlier: false,
            unfetched: None,
        })
        .unwrap();
    assert_eq!(events, [Event::HistoryRecovered]);

    // Overlapping page places c strictly between the uncacheable anchor and d.
    let events = store
        .apply(Event::History {
            items: vec![anchor, history_item("c", "C"), history_item("d", "D")],
            has_earlier: false,
            unfetched: None,
        })
        .unwrap();
    assert_eq!(events, [Event::HistoryRecovered]);

    let window = store.window().unwrap();
    let ids: Vec<_> = window.items.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(ids, ["a", "b", anchor_notice.as_str(), "c", "d"]);
    assert_eq!(store.item_count, 5);
}
fn change_set(changes: Vec<crate::chat::FileChange>) -> Event {
    Event::Item(Item {
        id: "edit".into(),
        role: Role::Assistant,
        content: ItemContent::Changes {
            changes,
            status: crate::chat::ToolStatus::Succeeded,
        },
        started_at: None,
        at: None,
    })
}
fn change(path: &str, diff: String) -> crate::chat::FileChange {
    crate::chat::FileChange {
        lines: crate::chat::LineOrigin::File,
        path: path.into(),
        kind: crate::chat::ChangeKind::Updated,
        diff,
        patch_too_large: false,
    }
}
/// Each part's changes, as `(path, patch)`.
fn patches(store: &mut Store) -> Vec<Vec<(String, String)>> {
    store
        .window()
        .unwrap()
        .items
        .iter()
        .map(|item| match &item.content {
            ItemContent::Changes { changes, .. } => changes
                .iter()
                .map(|change| (change.path.clone(), change.diff.clone()))
                .collect(),
            other => panic!("unexpected content {other:?}"),
        })
        .collect()
}
/// A write's patch is the whole file, so a patch is paged like any other
/// body: one far past the identity budget comes back complete and without
/// a warning, where it used to come back as its first 32 KiB.
#[test]
fn a_patch_past_the_identity_budget_round_trips() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    let mut diff = String::from("@@ -0,0 +1,2500 @@\n");
    for line in 0..2500 {
        diff.push_str(&format!("+line {line} of a file λ the provider wrote\n"));
    }
    assert!(diff.len() > METADATA_LIMIT && diff.len() < PART_BYTES);
    let events = store
        .apply(change_set(vec![change("src/app.rs", diff.clone())]))
        .unwrap();
    assert!(events.is_empty(), "{events:?}");
    assert_eq!(patches(&mut store), [[("src/app.rs".to_owned(), diff)]]);
    // A single line longer than the old bound is a line like any other.
    let line = format!(
        "@@ -1 +1 @@\n-{}\n+{}\n",
        "a".repeat(40_000),
        "b".repeat(40_000)
    );
    let events = store
        .apply(change_set(vec![change("min.js", line.clone())]))
        .unwrap();
    assert!(events.is_empty(), "{events:?}");
    assert_eq!(patches(&mut store), [[("min.js".to_owned(), line)]]);
}
/// A change set larger than a part is shown in parts, each naming the
/// files it holds lines of and starting where a line does: the first byte
/// of a patch line says whether it was added or removed, so a part that
/// began inside one would show an edit nobody made.
#[test]
fn a_change_set_pages_on_line_boundaries_without_losing_a_file() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    let patch = |name: &str, lines: usize| {
        let mut diff = format!("@@ -1 +1,{lines} @@\n-gone from {name}\n");
        for line in 0..lines {
            diff.push_str(&format!("+line {line} of {name} → added\n"));
        }
        diff
    };
    let changes = vec![
        change("empty-first", String::new()),
        change("a.rs", patch("a.rs", 9000)),
        change("mode-only", String::new()),
        change("b.rs", patch("b.rs", 40)),
        change("c.rs", patch("c.rs", 7000)),
        change("empty-last", String::new()),
    ];
    let total: usize = changes.iter().map(|change| change.diff.len()).sum();
    assert!(total > 3 * PART_BYTES);
    let events = store.apply(change_set(changes.clone())).unwrap();
    assert!(events.is_empty(), "{events:?}");
    let parts = patches(&mut store);
    assert_eq!(parts.len(), total.div_ceil(PART_BYTES));
    let mut restored: Vec<(String, String)> = Vec::new();
    for part in &parts {
        for (path, diff) in part {
            assert!(
                diff.is_empty() || diff.starts_with(['@', '+', '-']),
                "a part of {path} starts inside a line: {:?}",
                &diff[..diff.len().min(32)]
            );
            assert!(diff.is_empty() || diff.ends_with('\n'));
            match restored.last_mut() {
                Some((last, whole)) if last == path => whole.push_str(diff),
                _ => restored.push((path.clone(), diff.clone())),
            }
        }
    }
    assert_eq!(
        restored,
        changes
            .into_iter()
            .map(|change| (change.path, change.diff))
            .collect::<Vec<_>>()
    );
    // A part past the first is another item to the view, under an id
    // that says which lines it is.
    let window = store.window().unwrap();
    assert_eq!(window.items[0].id, "edit");
    assert!(
        window.items[1]
            .id
            .starts_with("edit:native-part:1:changes:")
    );
    // A result that replaces the patch replaces every part of it.
    store
        .apply(change_set(vec![change(
            "a.rs",
            "@@ -1 +1 @@\n-a\n+b\n".into(),
        )]))
        .unwrap();
    assert_eq!(
        patches(&mut store),
        [[("a.rs".to_owned(), "@@ -1 +1 @@\n-a\n+b\n".to_owned())]]
    );
}
/// What cannot be paged is the list of paths, so a change set naming more
/// of them than fit keeps its first files, each with the whole of its own
/// patch and none of a dropped file's.
#[test]
fn a_change_set_of_too_many_paths_keeps_its_first_files_whole() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    let changes: Vec<_> = (0..200)
        .map(|index| {
            change(
                &format!("{index:04}/{}", "p".repeat(NAME_BYTES - 5)),
                format!("@@ -1 +1 @@\n-old {index}\n+new {index}\n"),
            )
        })
        .collect();
    let events = store.apply(change_set(changes.clone())).unwrap();
    assert!(events.is_empty(), "{events:?}");
    let [kept] = &patches(&mut store)[..] else {
        panic!("the paths that fit are one part");
    };
    assert!(!kept.is_empty() && kept.len() < changes.len());
    for ((path, diff), change) in kept.iter().zip(&changes) {
        assert_eq!((path, diff), (&change.path, &change.diff));
    }
}
/// A finished command that printed `output`.
fn command(id: &str, output: &str) -> Item {
    Item {
        id: id.into(),
        role: Role::Assistant,
        content: ItemContent::Command {
            label: "Run cargo".into(),
            command: "cargo test".into(),
            working_directory: "/repo".into(),
            action: crate::chat::CommandAction::Run,
            status: crate::chat::ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: Some(12),
            output: output.into(),
        },
        started_at: None,
        at: None,
    }
}
/// The serialized bytes a window would send, which is what its budget is
/// for.
fn window_bytes(window: &Window) -> usize {
    window
        .items
        .iter()
        .map(|item| postcard::to_stdvec(item.as_ref()).unwrap().len())
        .sum()
}
/// A numbered build log of `lines` lines, so that where an excerpt cut
/// it can be checked line by line.
fn build_log(prefix: &str, lines: usize) -> String {
    (0..lines)
        .map(|line| format!("{prefix} line {line:07}: compiling crate number {line}\n"))
        .collect()
}

/// A short output is shown whole, as before.
#[test]
fn short_command_output_is_one_row_shown_whole() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    let output = build_log("short", 100);
    assert!(output.len() < EXCERPT_BYTES);
    store.apply(Event::Item(command("exec", &output))).unwrap();
    let window = store.window().unwrap();
    assert_eq!(window.items.len(), 1);
    assert!(matches!(
        &window.items[0].content,
        ItemContent::Command { output: shown, label, .. } if *shown == output && label == "Run cargo"
    ));
}

/// An output of exactly the excerpt size is shown whole; one byte more is
/// excerpted.
#[test]
fn excerpting_starts_just_past_its_size() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    let whole = "x".repeat(EXCERPT_BYTES - 1) + "\n";
    let over = whole.clone() + "y";
    store.apply(Event::Item(command("whole", &whole))).unwrap();
    store.apply(Event::Item(command("over", &over))).unwrap();
    let window = store.window().unwrap();
    let shown: Vec<&str> = window
        .items
        .iter()
        .map(|item| match &item.content {
            ItemContent::Command { output, .. } => output.as_str(),
            _ => panic!("commands stay commands"),
        })
        .collect();
    assert_eq!(shown[0], whole);
    assert!(!crate::chat::is_excerpt(shown[0]));
    assert!(crate::chat::is_excerpt(shown[1]));
    assert!(shown[1].len() < over.len());
}

/// Output with no line breaks is cut between whole characters, so the
/// excerpt is still the output's own start and end.
#[test]
fn an_excerpt_of_one_long_line_cuts_between_characters() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    // Two- and three-byte characters, so no fixed offset is a boundary.
    let output = "\u{3bb}\u{2026}".repeat(30_000);
    store.apply(Event::Item(command("exec", &output))).unwrap();
    let window = store.window().unwrap();
    let ItemContent::Command { output: shown, .. } = &window.items[0].content else {
        panic!("the command is still a command");
    };
    assert!(crate::chat::is_excerpt(shown));
    let mut lines = shown.split('\n');
    let (head, gap, tail) = (
        lines.next().unwrap(),
        lines.next().unwrap(),
        lines.next().unwrap(),
    );
    assert_eq!(lines.next(), None);
    assert!(!head.is_empty() && !tail.is_empty());
    assert!(output.starts_with(head) && output.ends_with(tail));
    assert_eq!(
        format!("{gap}\n"),
        crate::chat::excerpt_gap((output.len() - head.len() - tail.len()) as u64)
    );
}

/// One enormous output is one row among the conversation around it,
/// showing its first and last lines and how much was left out between
/// them, while Copy still reads every byte.
#[test]
fn enormous_command_output_is_one_excerpted_row_beside_its_neighbours() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    let output = build_log("build", 100_000);
    assert!(output.len() > 4 * 1024 * 1024);
    store
        .apply(Event::Item(history_item("before", "Let me run the tests.")))
        .unwrap();
    store.apply(Event::Item(command("exec", &output))).unwrap();
    store
        .apply(Event::Item(history_item("after", "They all pass.")))
        .unwrap();
    let window = store.window().unwrap();
    let ids: Vec<_> = window.items.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(ids, ["before", "exec", "after"]);
    assert!(!window.has_earlier && !window.has_later);
    let ItemContent::Command {
        label,
        output: shown,
        ..
    } = &window.items[1].content
    else {
        panic!("the command is still a command");
    };
    assert_eq!(label, "Run cargo");
    assert!(shown.len() < EXCERPT_BYTES, "{}", shown.len());
    let lines: Vec<&str> = shown.lines().collect();
    let gap = lines
        .iter()
        .position(|line| line.ends_with(" not shown \u{22ef}"))
        .expect("the excerpt says what it left out");
    // Head and tail are whole lines of the output, in order.
    assert_eq!(lines[0], output.lines().next().unwrap());
    assert_eq!(lines.last(), output.lines().last().as_ref());
    let head = lines[..gap].join("\n") + "\n";
    let tail = lines[gap + 1..].join("\n") + "\n";
    assert!(output.starts_with(&head));
    assert!(output.ends_with(&tail));
    assert!(tail.len() > head.len(), "the end is the larger share");
    let omitted = output.len() - head.len() - tail.len();
    assert_eq!(
        format!("{}\n", lines[gap]),
        crate::chat::excerpt_gap(omitted as u64)
    );
    assert!(crate::chat::is_excerpt(shown));
    let source = store.copy_projection[1]
        .clone()
        .expect("output copy source");
    assert_eq!(source.bytes as usize, output.len());
    let mut copied = String::new();
    loop {
        let page = store.text_copy(&source, copied.len() as u64).unwrap();
        copied.push_str(&page.text);
        if page.done {
            break;
        }
    }
    assert_eq!(copied, output);
}

/// A tool's input and output are excerpted each on its own, and Copy of
/// its output reads the output, not the input.
#[test]
fn enormous_tool_input_and_output_are_excerpted_separately() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    let input = build_log("input", 3_000);
    let output = build_log("output", 30_000);
    assert!(input.len() > EXCERPT_BYTES && output.len() > EXCERPT_BYTES);
    store
        .apply(Event::Item(Item {
            id: "call".into(),
            role: Role::Assistant,
            content: ItemContent::Tool {
                name: "shell".into(),
                input: input.clone(),
                output: output.clone(),
                status: crate::chat::ToolStatus::Succeeded,
            },
            started_at: None,
            at: None,
        }))
        .unwrap();
    let window = store.window().unwrap();
    assert_eq!(window.items.len(), 1);
    let ItemContent::Tool {
        name,
        input: shown_input,
        output: shown_output,
        ..
    } = &window.items[0].content
    else {
        panic!("the tool is still a tool");
    };
    assert_eq!(name, "shell");
    for (shown, whole) in [(shown_input, &input), (shown_output, &output)] {
        assert!(shown.len() < EXCERPT_BYTES);
        assert!(whole.starts_with(shown.lines().next().unwrap()));
        assert!(whole.ends_with(&format!("{}\n", shown.lines().last().unwrap())));
    }
    let source = store.copy_projection[0].clone().unwrap();
    assert_eq!(source.bytes as usize, output.len());
    assert_eq!(
        store.text_copy(&source, 0).unwrap().text,
        output[..crate::chat::TEXT_COPY_PAGE_BYTES]
    );
}

/// A message opened by an item and extended by deltas, as ACP streams it,
/// keeps one copy source that covers every chunk.
#[test]
fn an_item_extended_by_deltas_copies_whole() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    store
        .apply(Event::Item(Item {
            id: "acp-message:1".into(),
            role: Role::Assistant,
            content: ItemContent::Text {
                text: "Hello".into(),
                thinking: false,
                phase: crate::chat::Phase::Final,
            },
            started_at: None,
            at: None,
        }))
        .unwrap();
    store
        .apply(Event::TextDelta {
            id: "acp-message:1".into(),
            role: Role::Assistant,
            thinking: false,
            delta: ", world".into(),
        })
        .unwrap();
    store.window().unwrap();
    let source = store.copy_projection[0].clone().expect("copyable");
    assert_eq!(source.bytes, 12);
    assert_eq!(store.text_copy(&source, 0).unwrap().text, "Hello, world");
}

/// Output streaming past the excerpt size keeps one row with the same ID,
/// so a reader who opened it keeps it open, and its copy source grows with
/// it rather than being replaced.
#[test]
fn streamed_output_keeps_one_row_and_its_copy_source_grows() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    let mut running = command("exec", "");
    if let ItemContent::Command { status, .. } = &mut running.content {
        *status = crate::chat::ToolStatus::Running;
    }
    store.apply(Event::Item(running)).unwrap();
    let first = store.copy_parent_source("exec").unwrap().unwrap();
    let mut output = String::new();
    for chunk in 0..60 {
        let delta = build_log(&format!("chunk {chunk}"), 100);
        store
            .apply(Event::OutputDelta {
                id: "exec".into(),
                offset: output.len(),
                delta: delta.clone(),
            })
            .unwrap();
        output.push_str(&delta);
    }
    assert!(output.len() > 4 * EXCERPT_BYTES);
    let window = store.window().unwrap();
    assert_eq!(window.items.len(), 1);
    assert_eq!(window.items[0].id, "exec");
    let ItemContent::Command { output: shown, .. } = &window.items[0].content else {
        panic!("the command is still a command");
    };
    assert!(shown.ends_with(&output[output.len() - 1000..]));
    let source = store.copy_projection[0].clone().unwrap();
    assert_eq!(
        (source.token, source.revision),
        (first.token, first.revision),
        "an append keeps the source"
    );
    assert_eq!(source.bytes as usize, output.len());
}

/// A step's copy source follows the field its output is kept in. A
/// rewrite that extends what it copied keeps the source, as an append
/// does, even when the step changes kind; one that changes those bytes
/// replaces it, so a pending copy cannot mix the two.
#[test]
fn a_step_copy_source_survives_only_a_rewrite_that_extends_it() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    let output = build_log("tool", 2_000);
    store
        .apply(Event::Item(Item {
            id: "step".into(),
            role: Role::Assistant,
            content: ItemContent::Tool {
                name: "shell".into(),
                input: "cargo test".into(),
                output: output.clone(),
                status: crate::chat::ToolStatus::Running,
            },
            started_at: None,
            at: None,
        }))
        .unwrap();
    let tool = store.copy_parent_source("step").unwrap().unwrap();
    assert_eq!(tool.bytes as usize, output.len());
    let extended = output.clone() + &build_log("command", 2_000);
    store
        .apply(Event::Item(command("step", &extended)))
        .unwrap();
    let kept = store.copy_parent_source("step").unwrap().unwrap();
    assert_eq!((kept.token, kept.revision), (tool.token, tool.revision));
    assert_eq!(kept.bytes as usize, extended.len());
    let rewritten = build_log("final", 4_000);
    store
        .apply(Event::Item(command("step", &rewritten)))
        .unwrap();
    let replaced = store.copy_parent_source("step").unwrap().unwrap();
    assert_ne!(
        (replaced.token, replaced.revision),
        (kept.token, kept.revision)
    );
    assert_eq!(replaced.bytes as usize, rewritten.len());
    let mut copied = String::new();
    loop {
        let page = store.text_copy(&replaced, copied.len() as u64).unwrap();
        copied.push_str(&page.text);
        if page.done {
            break;
        }
    }
    assert_eq!(copied, rewritten);
}

/// Paging through history holding several enormous outputs keeps whole
/// windows of conversation in both directions: each output costs a row,
/// not the window.
#[test]
fn paging_through_enormous_outputs_keeps_the_conversation_around_them() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    // Each output is larger than a part, which is what used to split it.
    let output = build_log("build", 6_000);
    assert!(output.len() > 2 * PART_BYTES);
    let mut expected = Vec::new();
    for turn in 0..50 {
        for (id, item) in [
            (
                format!("{turn:03}-ask"),
                history_item(&format!("{turn:03}-ask"), "Run it again."),
            ),
            (
                format!("{turn:03}-run"),
                command(&format!("{turn:03}-run"), &output),
            ),
            (
                format!("{turn:03}-answer"),
                history_item(&format!("{turn:03}-answer"), "Done."),
            ),
        ] {
            store.apply(Event::Item(item)).unwrap();
            expected.push(id);
        }
    }
    let whole = |page: &Window| {
        assert!(window_bytes(page) <= WINDOW_BYTES);
        assert!(page.items.len() > 3, "{}", page.items.len());
        assert!(
            page.items
                .iter()
                .all(|item| crate::chat::TranscriptPart::parse(&item.id).is_none()),
            "no output is cut into parts"
        );
    };
    let mut page = store.window().unwrap();
    whole(&page);
    // The item count bounds the latest window, not one output's bytes.
    assert_eq!(page.items.len(), WINDOW_ITEMS);
    let mut seen: std::collections::BTreeSet<String> =
        page.items.iter().map(|item| item.id.clone()).collect();
    let mut pages = 0;
    while page.has_earlier {
        let oldest = page.items[0].id.clone();
        store.earlier().unwrap();
        page = store.window().unwrap();
        assert!(page.items[0].id < oldest, "paging back made progress");
        whole(&page);
        seen.extend(page.items.iter().map(|item| item.id.clone()));
        pages += 1;
        assert!(pages < 20, "paging back never reached the start");
    }
    assert_eq!(page.items[0].id, expected[0]);
    assert_eq!(seen.len(), expected.len(), "every row was shown");
    while page.has_later {
        let newest = page.items.last().unwrap().id.clone();
        store.later().unwrap();
        page = store.window().unwrap();
        assert!(
            page.items.last().unwrap().id > newest,
            "paging on made progress"
        );
        whole(&page);
        pages += 1;
        assert!(pages < 40, "paging on never reached the end");
    }
    assert_eq!(&page.items.last().unwrap().id, expected.last().unwrap());
}

/// A part id is the key the view's disclosure state is held under, and a
/// provider rewrites a live item. A part that kept its old id would open
/// on its first paint because the reader had expanded what that id used
/// to name, so the id names the item's layout as well as its bytes.
#[test]
fn re_sliced_parts_do_not_reuse_the_ids_of_different_bytes() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    let body = "report line\n".repeat(30_000);
    assert!(body.len() > 2 * PART_BYTES);
    let parts = |window: Window| {
        window
            .items
            .into_iter()
            .map(|item| item.id.clone())
            .filter(|id| id.contains(":native-part:"))
            .collect::<Vec<_>>()
    };
    store
        .apply(Event::Item(history_item("report", &body)))
        .unwrap();
    let before = parts(store.window().unwrap());
    assert!(before.len() > 1, "{before:?}");
    // Nothing changed between the two windows, so every part keeps its id
    // and a reader who expands one and scrolls does not lose it.
    assert_eq!(parts(store.window().unwrap()), before);
    store
        .apply(Event::Item(Item {
            id: "report".into(),
            role: Role::Assistant,
            content: ItemContent::Delivery {
                kind: crate::chat::DeliveryKind::Report,
                from: "reviewer".into(),
                sender: String::new(),
                summary: String::new(),
                body,
            },
            started_at: None,
            at: None,
        }))
        .unwrap();
    let after = parts(store.window().unwrap());
    assert!(after.len() > 1, "{after:?}");
    for id in &after {
        assert!(
            !before.contains(id),
            "part id {id} was reused for different bytes"
        );
    }
}
#[test]
fn replayed_items_acquire_a_stable_start_on_the_first_live_delta() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    let text = Item {
        id: "text".into(),
        role: Role::Assistant,
        content: ItemContent::Text {
            text: String::new(),
            thinking: true,
            phase: Phase::Final,
        },
        started_at: None,
        at: None,
    };
    let tool = Item {
        id: "tool".into(),
        role: Role::Assistant,
        content: ItemContent::Tool {
            name: "exec".into(),
            input: "run".into(),
            output: String::new(),
            status: crate::chat::ToolStatus::Running,
        },
        started_at: None,
        at: None,
    };
    store
        .apply(Event::History {
            items: vec![text, tool],
            has_earlier: false,
            unfetched: None,
        })
        .unwrap();
    assert!(
        store
            .window()
            .unwrap()
            .items
            .iter()
            .all(|item| item.started_at.is_none())
    );
    let mut initial_starts = Vec::new();
    for offset in 0..2 {
        store
            .apply(Event::TextDelta {
                id: "text".into(),
                role: Role::Assistant,
                thinking: true,
                delta: "x".into(),
            })
            .unwrap();
        store
            .apply(Event::OutputDelta {
                id: "tool".into(),
                offset,
                delta: "x".into(),
            })
            .unwrap();
        let first = store.window().unwrap().items;
        let starts: Vec<_> = first.iter().map(|item| item.started_at.unwrap()).collect();
        if offset == 0 {
            initial_starts = starts.clone();
        } else {
            assert_eq!(starts, initial_starts);
        }
        // A same-ID replay must not replace the timing acquired by live work.
        store
            .apply(Event::History {
                items: first
                    .iter()
                    .map(|item| {
                        let mut replay = (**item).clone();
                        replay.started_at = None;
                        replay.at = None;
                        replay
                    })
                    .collect(),
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        let replayed = store.window().unwrap().items;
        assert_eq!(
            replayed
                .iter()
                .map(|item| item.started_at.unwrap())
                .collect::<Vec<_>>(),
            starts
        );
        if offset == 0 {
            // Set last observations apart from the starts deterministically;
            // the next delta must preserve the first start, not this later stamp.
            for item in first {
                let mut updated = (*item).clone();
                updated.at = Some(updated.started_at.unwrap() + 1_000);
                let metadata = postcard::to_stdvec(&updated).unwrap();
                store
                    .db
                    .execute(
                        "UPDATE items SET metadata=?2 WHERE id=?1",
                        params![updated.id, metadata],
                    )
                    .unwrap();
            }
        }
    }
    let items = store.window().unwrap().items;
    for item in items {
        assert!(item.started_at.is_some());
    }
}

#[test]
fn tool_start_survives_output_deltas_and_completion_replacement() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    let tool = |status| Item {
        id: "tool".into(),
        role: Role::Assistant,
        content: ItemContent::Tool {
            name: "exec".into(),
            input: "run".into(),
            output: String::new(),
            status,
        },
        started_at: None,
        at: None,
    };
    store
        .apply(Event::Item(tool(crate::chat::ToolStatus::Running)))
        .unwrap();
    let started = store.window().unwrap().items[0].started_at.unwrap();
    store
        .apply(Event::OutputDelta {
            id: "tool".into(),
            offset: 0,
            delta: "working".into(),
        })
        .unwrap();
    let streaming = store.window().unwrap().items[0].clone();
    assert_eq!(streaming.started_at, Some(started));
    assert!(streaming.at.unwrap() >= started);
    store
        .apply(Event::Item(tool(crate::chat::ToolStatus::Succeeded)))
        .unwrap();
    let completed = store.window().unwrap().items[0].clone();
    assert_eq!(completed.started_at, Some(started));
    assert!(completed.at.unwrap() >= streaming.at.unwrap());
}

#[test]
fn a_scoped_tool_settlement_preserves_the_existing_body() {
    use crate::chat::{CommandAction, Snapshot, ToolStatus};

    let mut store = Store::at(std::env::temp_dir()).unwrap();
    let mut snapshot = Snapshot::default();
    let command = Item {
        id: "step".into(),
        role: Role::Assistant,
        started_at: None,
        at: None,
        content: ItemContent::Command {
            command: "cargo test".into(),
            label: "Run tests".into(),
            working_directory: "/project".into(),
            action: CommandAction::Run,
            status: ToolStatus::Running,
            exit_code: None,
            duration_ms: None,
            output: "compiling".into(),
        },
    };
    for event in [
        Event::Item(command.clone()),
        Event::SubagentItem {
            id: "worker".into(),
            item: command,
        },
        Event::ToolSettlement {
            parent: Some("worker".into()),
            id: "step".into(),
            status: ToolStatus::Failed,
            exit_code: Some(7),
            detail: Some(ToolSettlementDetail::Output("tests failed".into())),
        },
        Event::ToolSettlement {
            parent: None,
            id: "step".into(),
            status: ToolStatus::Running,
            exit_code: None,
            detail: Some(ToolSettlementDetail::Output("still compiling".into())),
        },
        Event::ToolSettlement {
            parent: None,
            id: "step".into(),
            status: ToolStatus::Stopped,
            exit_code: None,
            detail: None,
        },
    ] {
        let projected = store.apply(event).unwrap();
        crate::chat::runtime::project_events_for_test(&mut snapshot, projected);
    }
    let parent = store.window().unwrap();
    for (item, status, exit_code, text) in [
        (
            &parent.items[0],
            ToolStatus::Stopped,
            None,
            "still compiling",
        ),
        (
            &snapshot.subagents[0].items[0],
            ToolStatus::Failed,
            Some(7),
            "tests failed",
        ),
    ] {
        assert!(matches!(
            &item.content,
            ItemContent::Command { command, output, status: found, exit_code: code, .. }
                if command == "cargo test" && output == text
                    && *found == status && *code == exit_code
        ));
    }

    let projected = store
        .apply(Event::ToolSettlement {
            parent: Some("worker".into()),
            id: "step".into(),
            status: ToolStatus::Succeeded,
            exit_code: Some(0),
            detail: Some(ToolSettlementDetail::Output("x".repeat(64 * 1024 + 1))),
        })
        .unwrap();
    crate::chat::runtime::project_events_for_test(&mut snapshot, projected);
    // Too long to keep, it is cut without losing what ran or how it ended.
    assert!(matches!(
        &snapshot.subagents[0].items[0].content,
        ItemContent::Command { command, output, status: ToolStatus::Succeeded, exit_code: Some(0), .. }
            if command == "cargo test" && crate::chat::is_excerpt(output)
    ));
}

#[test]
fn steps_left_running_at_exit_are_stopped_with_their_output_kept() {
    use crate::chat::ToolStatus;
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    let tool = |id: &str, status| Item {
        id: id.into(),
        role: Role::Assistant,
        content: ItemContent::Tool {
            name: "Bash".into(),
            input: "sleep 6001".into(),
            output: String::new(),
            status,
        },
        started_at: None,
        at: None,
    };
    store
        .apply(Event::Item(tool("running", ToolStatus::Running)))
        .unwrap();
    store
        .apply(Event::OutputDelta {
            id: "running".into(),
            offset: 0,
            delta: "epoch 1 of 40".into(),
        })
        .unwrap();
    store
        .apply(Event::Item(tool("done", ToolStatus::Succeeded)))
        .unwrap();
    store
        .apply(Event::Item(tool("waiting", ToolStatus::Waiting)))
        .unwrap();
    // The actor reuses its last window, so the stop must reach it as a
    // change, not only in a fresh read.
    let mut presented = store.window().unwrap().items;
    let (started, streamed) = (presented[0].started_at, presented[0].at);
    store.stop_running_steps().unwrap();
    let items = store.window_reusing(&mut presented).unwrap().items;
    // The step ended when its provider did, not at its last output.
    assert_eq!(items[0].started_at, started);
    assert!(items[0].at >= streamed && items[0].at.is_some());
    let steps: Vec<_> = items
        .iter()
        .map(|item| match &item.content {
            ItemContent::Tool { output, status, .. } => (output.as_str(), *status),
            other => panic!("unexpected item {other:?}"),
        })
        .collect();
    assert_eq!(
        steps,
        [
            ("epoch 1 of 40", ToolStatus::Stopped),
            ("", ToolStatus::Succeeded),
            ("", ToolStatus::Stopped)
        ]
    );
    // Nothing is left to stop the second time.
    store.dirty = false;
    store.stop_running_steps().unwrap();
    assert!(!store.dirty);
}

/// The stamp is read as the moment an item finished, and a running daemon
/// reaches its transcript through this cache, so the stamp has to survive
/// caching, streaming and paging back out.
#[test]
fn cached_items_are_stamped_and_replayed_history_is_not() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    let text = |id: &str, text: &str| Item {
        id: id.into(),
        role: Role::Assistant,
        content: ItemContent::Text {
            text: text.into(),
            thinking: false,
            phase: Phase::Final,
        },
        started_at: None,
        at: None,
    };
    store.apply(Event::Item(text("live", "first"))).unwrap();
    let created = store.window().unwrap().items[0]
        .at
        .expect("a cached observation carries a stamp");
    assert_eq!(store.window().unwrap().items[0].started_at, Some(created));
    store
        .apply(Event::TextDelta {
            id: "live".into(),
            role: Role::Assistant,
            thinking: false,
            delta: " more".into(),
        })
        .unwrap();
    let streamed = store.window().unwrap().items[0]
        .at
        .expect("accumulating a delta keeps the item stamped");
    assert!(streamed >= created);
    assert_eq!(store.window().unwrap().items[0].started_at, Some(created));
    store
        .apply(Event::History {
            items: vec![text("older", "replay")],
            has_earlier: false,
            unfetched: None,
        })
        .unwrap();
    let items = store.window().unwrap().items;
    assert_eq!(items[0].at, None);
    assert_eq!(items[0].started_at, None);
    assert_eq!(items[1].at, Some(streamed));
    assert_eq!(items[1].started_at, Some(created));
}

#[test]
fn recovered_history_classifies_only_an_exact_completed_fallback_once() {
    let mut store = Store::new().unwrap();
    let generic = Item {
        id: "edit".into(),
        role: Role::Assistant,
        started_at: None,
        at: None,
        content: ItemContent::Tool {
            name: "Tool".into(),
            input: String::new(),
            output: "done".into(),
            status: crate::chat::ToolStatus::Succeeded,
        },
    };
    store.apply(Event::Item(generic)).unwrap();
    let original = store.window().unwrap().items[0].clone();
    let ordinal = store.ordinal("edit").unwrap();
    let recovered = Item {
        id: "edit".into(),
        role: Role::Assistant,
        started_at: None,
        at: None,
        content: ItemContent::Changes {
            changes: vec![change("a.rs", "@@ -1 +1 @@\n-old\n+new\n".into())],
            status: crate::chat::ToolStatus::Succeeded,
        },
    };
    store
        .apply(Event::History {
            items: vec![recovered.clone()],
            has_earlier: false,
            unfetched: None,
        })
        .unwrap();
    let mut snapshot = crate::chat::Snapshot::default();
    store.publish_files(&mut snapshot).unwrap();
    assert_eq!(snapshot.file_changes.applied_files, 1);
    assert_eq!(snapshot.file_changes.files[0].succeeded, 1);
    let revision = snapshot.file_changes.revision;
    let upgraded = store.window().unwrap().items[0].clone();
    assert!(matches!(&upgraded.content, ItemContent::Changes { .. }));
    assert_eq!(upgraded.at, original.at);
    assert_eq!(upgraded.started_at, original.started_at);
    assert_eq!(store.ordinal("edit").unwrap(), ordinal);
    store
        .apply(Event::History {
            items: vec![recovered],
            has_earlier: false,
            unfetched: None,
        })
        .unwrap();
    store.publish_files(&mut snapshot).unwrap();
    assert_eq!(snapshot.file_changes.revision, revision);
    assert_eq!(snapshot.file_changes.files[0].succeeded, 1);
}
#[test]
fn recovered_history_cannot_replace_known_tools_roles_or_different_outcomes() {
    use crate::chat::ToolStatus;
    for (name, input, status, role, recovered_status) in [
        (
            "Tool",
            "",
            ToolStatus::Succeeded,
            Role::Assistant,
            ToolStatus::Failed,
        ),
        (
            "Bash",
            "",
            ToolStatus::Succeeded,
            Role::Assistant,
            ToolStatus::Succeeded,
        ),
        (
            "Tool",
            "{}",
            ToolStatus::Succeeded,
            Role::Assistant,
            ToolStatus::Succeeded,
        ),
        (
            "Tool",
            "",
            ToolStatus::Running,
            Role::Assistant,
            ToolStatus::Running,
        ),
        (
            "Tool",
            "",
            ToolStatus::Succeeded,
            Role::User,
            ToolStatus::Succeeded,
        ),
    ] {
        let mut store = Store::new().unwrap();
        let original = Item {
            id: "edit".into(),
            role,
            started_at: None,
            at: None,
            content: ItemContent::Tool {
                name: name.into(),
                input: input.into(),
                output: "original result".into(),
                status,
            },
        };
        store.apply(Event::Item(original)).unwrap();
        let before = store.window().unwrap().items[0].clone();
        let recovered = Item {
            id: "edit".into(),
            role: Role::Assistant,
            started_at: None,
            at: None,
            content: ItemContent::Changes {
                changes: vec![change("wrong.rs", "@@ -1 +1 @@\n-old\n+new\n".into())],
                status: recovered_status,
            },
        };
        store
            .apply(Event::History {
                items: vec![recovered],
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        let after = store.window().unwrap().items[0].clone();
        assert_eq!(after, before);
        let mut snapshot = crate::chat::Snapshot::default();
        store.publish_files(&mut snapshot).unwrap();
        assert_eq!(snapshot.file_changes.total_files, 0);
    }
    let mut store = Store::new().unwrap();
    store
        .apply(change_set(vec![change(
            "known.rs",
            "@@ -1 +1 @@\n-old\n+new\n".into(),
        )]))
        .unwrap();
    let original = store.window().unwrap().items[0].as_ref().clone();
    let mut replacement = original.clone();
    if let ItemContent::Changes { changes, .. } = &mut replacement.content {
        changes[0].path = "wrong.rs".into();
    }
    store
        .apply(Event::History {
            items: vec![replacement],
            has_earlier: false,
            unfetched: None,
        })
        .unwrap();
    assert_eq!(store.window().unwrap().items[0].as_ref(), &original);
}

#[test]
fn batched_output_deltas_coalesce_chunks_and_preserve_offset_errors() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    store
        .apply(Event::Item(Item {
            id: "cmd".into(),
            role: Role::Assistant,
            started_at: None,
            at: None,
            content: ItemContent::Command {
                command: "cargo test".into(),
                label: "Run tests".into(),
                working_directory: "/project".into(),
                action: crate::chat::CommandAction::Run,
                status: crate::chat::ToolStatus::Running,
                exit_code: None,
                duration_ms: None,
                output: "start\n".into(),
            },
        }))
        .unwrap();
    store
        .db
        .execute_batch(
            "CREATE TEMP TABLE out_writes (
                 bytes INTEGER NOT NULL, inserted INTEGER NOT NULL, replaced INTEGER NOT NULL
             );
             INSERT INTO out_writes VALUES (0, 0, 0);
             CREATE TEMP TRIGGER out_insert AFTER INSERT ON chunks BEGIN
                 UPDATE out_writes SET bytes=bytes+length(new.data), inserted=inserted+1;
             END;
             CREATE TEMP TRIGGER out_delete AFTER DELETE ON chunks BEGIN
                 UPDATE out_writes SET replaced=replaced+length(old.data);
             END;
             CREATE TEMP TRIGGER out_update AFTER UPDATE ON chunks BEGIN
                 UPDATE out_writes SET replaced=replaced+length(old.data);
             END;",
        )
        .unwrap();

    let line = format!("{}\n", "x".repeat(99));
    let mut offset = "start\n".len();
    let mut expected = String::from("start\n");
    for _ in 0..1_000 {
        store
            .apply(Event::OutputDelta {
                id: "cmd".into(),
                offset,
                delta: line.clone(),
            })
            .unwrap();
        offset += line.len();
        expected.push_str(&line);
    }
    // A bad offset while a batch is still buffered must flush the valid prefix
    // and synchronously reject the mismatch.
    assert!(
        store
            .apply(Event::OutputDelta {
                id: "cmd".into(),
                offset: offset - 1,
                delta: "bad".into(),
            })
            .is_err()
    );

    let (inserted_bytes, inserted, replaced): (usize, usize, usize) = store
        .db
        .query_row(
            "SELECT bytes, inserted, replaced FROM out_writes",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    let appended_bytes = expected.len() - "start\n".len();
    assert_eq!(inserted_bytes, appended_bytes);
    assert_eq!(replaced, 0);
    assert!(
        inserted <= appended_bytes.div_ceil(APPEND_BATCH_BYTES - line.len()),
        "1,000 output deltas should batch into ~2 chunks, got {inserted}"
    );
    let source = store.copy_parent_source("cmd").unwrap().unwrap();
    assert_eq!(source.bytes as usize, expected.len());
    assert_eq!(
        store.field("cmd", 0, 0, expected.len()).unwrap(),
        expected.as_bytes()
    );

    // Non-tool items still reject OutputDelta synchronously.
    store
        .apply(Event::Item(history_item("prose", "hello")))
        .unwrap();
    assert!(
        store
            .apply(Event::OutputDelta {
                id: "prose".into(),
                offset: 5,
                delta: "!".into(),
            })
            .is_err()
    );
}

#[test]
fn window_reusing_skips_redundant_decodes_and_preserves_multipart_changes() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    let long_prose = "word ".repeat(PART_BYTES / 5 + 200);
    store
        .apply(Event::Item(history_item("multi", &long_prose)))
        .unwrap();
    store
        .apply(Event::Item(Item {
            id: "diff".into(),
            role: Role::Assistant,
            started_at: None,
            at: None,
            content: ItemContent::Changes {
                changes: vec![crate::chat::FileChange {
                    path: "src/lib.rs".into(),
                    kind: crate::chat::ChangeKind::Updated,
                    diff: "@@ -1 +1 @@\n-old\n+new\n".into(),
                    lines: crate::chat::LineOrigin::default(),
                    patch_too_large: false,
                }],
                status: crate::chat::ToolStatus::Succeeded,
            },
        }))
        .unwrap();
    for index in 0..118 {
        store
            .apply(Event::Item(history_item(
                &format!("msg-{index:03}"),
                &format!("message body {index} with realistic text payload"),
            )))
            .unwrap();
    }
    store
        .apply(Event::Item(history_item("stream", "begin")))
        .unwrap();

    let mut presented = Vec::new();
    let initial = store.window_reusing(&mut presented).unwrap();
    presented = initial.items;
    let baseline: Vec<_> = presented[..presented.len() - 1]
        .iter()
        .map(std::sync::Arc::clone)
        .collect();

    for step in 0..100 {
        store
            .apply(Event::TextDelta {
                id: "stream".into(),
                role: Role::Assistant,
                thinking: false,
                delta: format!(" token-{step}"),
            })
            .unwrap();
        let next = store.window_reusing(&mut presented).unwrap();
        assert_eq!(next.changes.len(), 1);
        assert_eq!(next.items.len(), baseline.len() + 1);
        for (old, kept) in baseline.iter().zip(&next.items[..baseline.len()]) {
            assert!(
                std::sync::Arc::ptr_eq(old, kept),
                "unchanged item {} must reuse its resident Arc",
                old.id
            );
        }
        presented = next.items;
    }
    let reused_projection = store.copy_projection.clone();
    let cold = store.window().unwrap();
    assert_eq!(presented.len(), cold.items.len());
    for (reused, fresh) in presented.iter().zip(&cold.items) {
        assert_eq!(reused.as_ref(), fresh.as_ref());
    }
    assert_eq!(reused_projection, store.copy_projection);
}

#[test]
fn a_reused_window_is_what_a_new_one_would_be_after_any_change() {
    let mut store = Store::at(std::env::temp_dir()).unwrap();
    let paragraphs = |count: usize| "A paragraph of some words.\n\n".repeat(count);
    let command = |output: &str| {
        let mut item = history_item("command", "");
        item.content = ItemContent::Command {
            command: "cargo test".into(),
            label: "Run tests".into(),
            working_directory: "/project".into(),
            action: crate::chat::CommandAction::Run,
            status: crate::chat::ToolStatus::Running,
            exit_code: None,
            duration_ms: None,
            output: output.into(),
        };
        item
    };
    let long = PART_BYTES / 10;
    let output = "a line of output\n".repeat(PART_BYTES / 4);
    let mut presented = Vec::new();
    for event in [
        Event::Item(history_item("first", "First.")),
        Event::Item(history_item("parts", &paragraphs(long))),
        Event::Item(command("")),
        Event::Item(history_item("last", "Last.")),
        // Grows past what a row shows of it.
        Event::OutputDelta {
            id: "command".into(),
            offset: 0,
            delta: output.clone(),
        },
        Event::OutputDelta {
            id: "command".into(),
            offset: output.len(),
            delta: output.clone(),
        },
        // Comes to more parts, then to fewer.
        Event::Item(history_item("parts", &paragraphs(3 * long))),
        Event::Item(history_item("parts", &paragraphs(1))),
        Event::Item(command("done")),
        Event::TextDelta {
            id: "last".into(),
            role: Role::Assistant,
            thinking: false,
            delta: " More.".into(),
        },
    ] {
        store.apply(event).unwrap();
        presented = store.window_reusing(&mut presented).unwrap().items;
        let copies = store.copy_projection.clone();
        // Nothing that was counted for the rows before helps the new one.
        store.presented_cursors.clear();
        let new = store.window().unwrap();
        assert_eq!(presented, new.items);
        assert_eq!(copies, store.copy_projection);
    }
}

/// Wall time of what a working chat asks of its store, best of several rounds.
/// It uses nothing but the store's own calls, so it runs on an older revision
/// for comparison.
#[test]
#[ignore = "timing measurement; run optimized, on its own, with --ignored --nocapture"]
fn measure_streaming_beside_a_full_window() {
    const ROUNDS: usize = 15;
    let command = || {
        let mut item = history_item("cmd", "");
        item.content = ItemContent::Command {
            command: "cargo test".into(),
            label: "Run tests".into(),
            working_directory: "/project".into(),
            action: crate::chat::CommandAction::Run,
            status: crate::chat::ToolStatus::Running,
            exit_code: None,
            duration_ms: None,
            output: String::new(),
        };
        item
    };
    // How many deltas arrive between two presentations; none for a chat that
    // nobody looks at.
    for presented_every in [None, Some(8)] {
        for output in [false, true] {
            let mut best = std::time::Duration::MAX;
            let mut rows = 0;
            for _ in 0..ROUNDS {
                let root = tempfile::tempdir_in("/var/tmp").unwrap();
                let mut store = Store::at(root.path().to_owned()).unwrap();
                for index in 0..200 {
                    store
                        .apply(Event::Item(history_item(
                            &format!("message-{index}"),
                            &format!("A message of ordinary length, number {index}. ").repeat(8),
                        )))
                        .unwrap();
                }
                store.apply(Event::Item(command())).unwrap();
                let mut presented = store.window().unwrap().items;
                rows = presented.len();
                let delta = format!("{}\n", "x".repeat(99));
                let started = std::time::Instant::now();
                for step in 0..1_000 {
                    store
                        .apply(if output {
                            Event::OutputDelta {
                                id: "cmd".into(),
                                offset: step * delta.len(),
                                delta: delta.clone(),
                            }
                        } else {
                            Event::TextDelta {
                                id: "answer".into(),
                                role: Role::Assistant,
                                thinking: false,
                                delta: delta.clone(),
                            }
                        })
                        .unwrap();
                    if presented_every.is_some_and(|every| step % every == every - 1) {
                        presented = store.window_reusing(&mut presented).unwrap().items;
                    }
                }
                store.window_reusing(&mut presented).unwrap();
                best = best.min(started.elapsed());
            }
            eprintln!(
                "1,000 deltas, output={output}, presented every {presented_every:?}, {rows} rows: {best:?}"
            );
        }
    }
}
