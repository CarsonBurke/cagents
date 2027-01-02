use super::*;

const CHAT: &str = "11111111-1111-4111-8111-111111111111";
const DAY: i64 = 86_400_000;

fn used(id: u64, at_ms: i64, output: u64) -> Used {
    Used {
        id,
        at_ms,
        conversation: CHAT.into(),
        directory: "/shop".into(),
        model: "claude-opus-5-6".into(),
        speed: Speed::Standard,
        context: Context::Short,
        helper: false,
        tokens: Response {
            input: 100,
            output,
            ..Response::default()
        },
        reported: None,
    }
}

fn place(offset: u64) -> Place {
    let mut place = Place::default();
    place.offset = offset;
    place
}

fn open() -> (tempfile::TempDir, Store) {
    let folder = tempfile::tempdir().unwrap();
    let store = Store::open(&folder.path().join("usage.sqlite3")).unwrap();
    (folder, store)
}

fn advance(store: &mut Store, account: &str, path: &str, used: &[Used]) {
    store
        .advance(Provider::Claude, account, Path::new(path), used, &place(9))
        .unwrap();
    store.flush().unwrap();
}

fn turn(now: Live) -> Turn<'static> {
    Turn {
        provider: Provider::Claude,
        session: CHAT,
        account: "claude:a",
        directory: Path::new("/shop"),
        model: "",
        counted: true,
        since: None,
        now,
    }
}

#[test]
fn a_response_counts_once_for_the_account_that_was_read_first() {
    let (_folder, mut store) = open();
    advance(&mut store, "claude:a", "/a/chat", &[used(1, 5, 10)]);
    // Continued on another account, which copies what came before.
    advance(
        &mut store,
        "claude:b",
        "/b/chat",
        &[used(1, 5, 10), used(2, 6, 20)],
    );
    // A later record of the same response only adds what its output grew by.
    advance(&mut store, "claude:b", "/b/chat", &[used(2, 6, 25)]);
    let recorded = store.read(0, DAY).unwrap();
    let mut rows: Vec<_> = recorded
        .rows
        .iter()
        .map(|row| {
            (
                recorded.accounts[&row.account].as_str(),
                row.responses,
                row.tokens.input,
                row.tokens.output,
            )
        })
        .collect();
    rows.sort_unstable();
    assert_eq!(rows, [("claude:a", 1, 100, 10), ("claude:b", 1, 100, 25)]);
    assert_eq!(recorded.conversations.len(), 1);
}

/// All that is counted, by name.
fn described(store: &mut Store) -> Vec<String> {
    let recorded = store.read(0, i64::MAX).unwrap();
    let chat = |id: &i64| {
        let chat = &recorded.conversations[id];
        (chat.provider, chat.session.clone())
    };
    let rows = recorded.rows.iter().map(|row| {
        let counts = Row {
            conversation: 0,
            account: 0,
            directory: 0,
            model: 0,
            ..row.clone()
        };
        let account = &recorded.accounts[&row.account];
        let directory = &recorded.directories[&row.directory];
        let model = &recorded.models[&row.model];
        format!(
            "{:?}",
            (chat(&row.conversation), account, directory, model, counts)
        )
    });
    let reported = recorded.reported.iter().map(|reported| {
        let account = &recorded.accounts[&reported.account];
        let cost = (reported.until_ms, reported.microusd);
        format!("{:?}", (chat(&reported.conversation), account, cost))
    });
    let chats = recorded
        .conversations
        .values()
        .map(|chat| format!("{chat:?}"));
    let mut lines: Vec<_> = rows.chain(reported).chain(chats).collect();
    lines.sort_unstable();
    lines
}

#[test]
fn steps_saved_together_count_as_ones_saved_apart() {
    let helper = |id| Used {
        helper: true,
        ..used(id, 7, 1)
    };
    let live = |cost, at_ms| {
        turn(Live {
            cost: Some(cost),
            at_ms,
            ..Live::default()
        })
    };
    let count = |apart: bool| {
        let (_folder, mut store) = open();
        let step = |store: &mut Store, provider, account, path, used: &[Used]| {
            let place = place(used.len() as u64);
            store
                .advance(provider, account, Path::new(path), used, &place)
                .unwrap();
            if apart {
                store.flush().unwrap();
            }
        };
        let (claude, codex) = (Provider::Claude, Provider::Codex);
        let first = [used(1, 5, 10), used(2, 6, 20), used(2, 6, 25)];
        step(&mut store, claude, "claude:a", "/a/chat", &first);
        // Another account's copy goes on, and corrects a response.
        let copy = [used(1, 5, 10), used(2, 6, 30), used(3, DAY, 1)];
        step(&mut store, claude, "claude:b", "/b/chat", &copy);
        // Another provider can use the same ID for a conversation.
        step(&mut store, codex, "codex:a", "/c/chat", &[used(4, 5, 1)]);
        step(&mut store, claude, "claude:a", "/a/helper", &[helper(5)]);
        store.settle(&live(900, 1_000)).unwrap();
        store.settle(&live(1_400, 2_000)).unwrap();
        let after = [
            used(6, 1_500, 2),
            used(7, 2_500, 2),
            Used {
                conversation: "another".into(),
                directory: "/elsewhere".into(),
                reported: Some(5),
                ..used(8, 1_500, 2)
            },
        ];
        step(&mut store, claude, "claude:a", "/a/chat", &after);
        let helpers = [helper(5), helper(9)];
        step(&mut store, claude, "claude:a", "/a/helper", &helpers);
        step(&mut store, claude, "claude:b", "/b/helper", &helpers);
        (described(&mut store), store.places().unwrap())
    };
    let (together, places) = count(false);
    assert_eq!((together, places.clone()), count(true));
    assert_eq!(places.len(), 5);
}

#[test]
fn a_save_that_fails_loses_nothing() {
    let (folder, mut store) = open();
    store
        .advance(
            Provider::Claude,
            "claude:a",
            Path::new("/a/chat"),
            &[used(1, 5, 10)],
            &place(9),
        )
        .unwrap();
    let other = Connection::open(folder.path().join("usage.sqlite3")).unwrap();
    store
        .db
        .busy_timeout(std::time::Duration::from_millis(1))
        .unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert!(store.save(Progress::default()).is_err());
    other.execute_batch("ROLLBACK").unwrap();
    assert!(store.places().unwrap().is_empty());
    store.save(Progress::default()).unwrap();
    assert_eq!(store.places().unwrap().len(), 1);
    assert_eq!(store.read(0, DAY).unwrap().rows[0].tokens.output, 10);
}

#[test]
fn a_restart_keeps_the_counts_and_the_places() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("usage.sqlite3");
    assert!(Store::open_to_read(&path).unwrap().is_none());
    {
        let mut store = Store::open(&path).unwrap();
        advance(&mut store, "claude:a", "/a/chat", &[used(1, 5, 10)]);
    }
    let store = Store::open(&path).unwrap();
    assert_eq!(
        store.places().unwrap(),
        HashMap::from([(PathBuf::from("/a/chat"), place(9))])
    );
    let mut reader = Store::open_to_read(&path).unwrap().unwrap();
    assert_eq!(reader.read(0, DAY).unwrap().rows.len(), 1);
}

#[test]
fn only_what_was_used_in_the_period_is_read() {
    let (_folder, mut store) = open();
    advance(
        &mut store,
        "claude:a",
        "/a/chat",
        &[used(1, DAY - 1, 1), used(2, DAY, 2), used(3, 2 * DAY, 3)],
    );
    let rows = store.read(DAY, 2 * DAY).unwrap().rows;
    assert_eq!(
        rows.iter().map(|row| row.tokens.output).collect::<Vec<_>>(),
        [2]
    );
}

#[test]
fn forgetting_a_transcript_keeps_what_it_said() {
    let (_folder, mut store) = open();
    advance(&mut store, "claude:a", "/a/chat", &[used(1, 5, 10)]);
    store.forget([Path::new("/a/chat")]).unwrap();
    assert!(store.places().unwrap().is_empty());
    assert_eq!(store.read(0, DAY).unwrap().rows.len(), 1);
}

#[test]
fn a_reported_cost_covers_what_was_used_since_the_last_one() {
    let (_folder, mut store) = open();
    let live = |cost, at_ms| Live {
        cost: Some(cost),
        at_ms,
        ..Live::default()
    };
    // Nothing is known of what came before the first totals.
    store.settle(&turn(live(900, 1_000))).unwrap();
    store.settle(&turn(live(1_400, 2_000))).unwrap();
    // The process started over, and with it the total.
    store.settle(&turn(live(300, 3_000))).unwrap();
    advance(
        &mut store,
        "claude:a",
        "/a/chat",
        &[used(1, 500, 1), used(2, 1_500, 2), used(3, 2_500, 4)],
    );
    let recorded = store.read(0, DAY).unwrap();
    assert_eq!(
        recorded
            .reported
            .iter()
            .map(|reported| (reported.until_ms, reported.microusd))
            .collect::<Vec<_>>(),
        [(2_000, 500), (3_000, 300)]
    );
    let mut rows: Vec<_> = recorded
        .rows
        .iter()
        .map(|row| (row.reported, row.tokens.output))
        .collect();
    rows.sort_unstable();
    assert_eq!(rows, [(false, 1), (true, 6)]);
    assert!(recorded.conversations.values().all(|chat| chat.hosted));
    assert_eq!(store.settled().unwrap()[CHAT], 3_000);
}

#[test]
fn a_chat_seen_from_its_start_claims_its_first_turn() {
    let (_folder, mut store) = open();
    // It was first seen at 0.
    let since = Some(Live {
        at_ms: -SETTLING_MS,
        ..Live::default()
    });
    store
        .settle(&Turn {
            since,
            ..turn(Live {
                cost: Some(700),
                at_ms: 1_000,
                ..Live::default()
            })
        })
        .unwrap();
    // Later turns, and one that is settled again, add only what is new.
    for (cost, at_ms, since) in [
        (700, 1_000, since),
        (900, 2_000, None),
        (1_000, 3_000, None),
    ] {
        store
            .settle(&Turn {
                since,
                ..turn(Live {
                    cost: Some(cost),
                    at_ms,
                    ..Live::default()
                })
            })
            .unwrap();
    }
    let costs: Vec<u64> = store
        .read(0, DAY)
        .unwrap()
        .reported
        .iter()
        .map(|reported| reported.microusd)
        .collect();
    assert_eq!(costs, [700, 200, 100]);
}

#[test]
fn a_process_started_right_after_a_turn_claims_all_of_its_own_first_turn() {
    let (_folder, mut store) = open();
    let live = |cost, at_ms| Live {
        cost: Some(cost),
        at_ms,
        ..Live::default()
    };
    // Nothing is known of what came before, so this turn's cost isn't claimed.
    store.settle(&turn(live(500, 100_000))).unwrap();
    // The next process is seen five seconds later. Its totals begin at nothing.
    store
        .settle(&Turn {
            since: Some(Live {
                at_ms: 105_000 - SETTLING_MS,
                ..Live::default()
            }),
            ..turn(live(800, 130_000))
        })
        .unwrap();
    advance(
        &mut store,
        "claude:a",
        "/a/chat",
        &[used(1, 90_000, 1), used(2, 110_000, 2)],
    );
    let recorded = store.read(0, DAY).unwrap();
    assert_eq!(recorded.reported[0].microusd, 800);
    // That covers nothing the turn before it used.
    let mut rows: Vec<_> = recorded
        .rows
        .iter()
        .map(|row| (row.reported, row.tokens.output))
        .collect();
    rows.sort_unstable();
    assert_eq!(rows, [(false, 1), (true, 2)]);

    // Exact SETTLING_MS boundary: recorded_ms == since.at_ms + SETTLING_MS
    // still claims the new process's turn in full, while 1 ms earlier rejects it.
    let (_folder2, mut boundary) = open();
    boundary.settle(&turn(live(500, 100_000))).unwrap();
    boundary
        .settle(&Turn {
            since: Some(Live {
                at_ms: 100_000 - SETTLING_MS,
                ..Live::default()
            }),
            ..turn(live(400, 110_000))
        })
        .unwrap();
    // 110_000 > (110_000 - SETTLING_MS - 1) + SETTLING_MS -> `since` is rejected
    // so cost 600 vs prior 400 adds only the 200 delta.
    boundary
        .settle(&Turn {
            since: Some(Live {
                at_ms: 110_000 - SETTLING_MS - 1,
                ..Live::default()
            }),
            ..turn(live(600, 120_000))
        })
        .unwrap();
    let boundary_costs: Vec<u64> = boundary
        .read(0, DAY)
        .unwrap()
        .reported
        .iter()
        .map(|reported| reported.microusd)
        .collect();
    assert_eq!(boundary_costs, [400, 200]);
}

#[test]
fn a_resumed_acp_chat_claims_what_its_conversation_cost_once() {
    let (_folder, mut store) = open();
    let mut settle = |cost, input, at_ms, first_seen: Option<i64>| {
        store
            .settle(&Turn {
                provider: Provider::OpenCode,
                counted: false,
                since: first_seen.map(|seen| Live {
                    at_ms: seen - SETTLING_MS,
                    ..Live::default()
                }),
                ..turn(Live {
                    cost,
                    input,
                    at_ms,
                    ..Live::default()
                })
            })
            .unwrap();
    };
    settle(Some(700), 100, 100_000, Some(0));
    // Resumed a moment later, and much later after a turn that was stopped
    // before the new process said a cost. The cost goes on from what it was,
    // and the tokens begin at nothing.
    settle(Some(900), 30, 130_000, Some(105_000));
    settle(None, 0, 500_000, Some(450_000));
    settle(Some(1_000), 40, 900_000, Some(800_000));
    let recorded = store.read(0, DAY).unwrap();
    let mut costs: Vec<_> = recorded
        .reported
        .iter()
        .map(|reported| reported.microusd)
        .collect();
    costs.sort_unstable();
    assert_eq!(costs, [100, 200, 700]);
    let input: u64 = recorded.rows.iter().map(|row| row.tokens.input).sum();
    assert_eq!(input, 170);
}

#[test]
fn a_chat_without_a_transcript_is_counted_from_its_totals() {
    let (_folder, mut store) = open();
    let live = |input, output, at_ms| Live {
        input,
        output,
        at_ms,
        ..Live::default()
    };
    for now in [live(100, 10, 1_000), live(250, 30, 2_000)] {
        store
            .settle(&Turn {
                provider: Provider::Antigravity,
                counted: false,
                ..turn(now)
            })
            .unwrap();
    }
    let recorded = store.read(0, DAY).unwrap();
    let [row] = &recorded.rows[..] else {
        panic!("one row: {:?}", recorded.rows);
    };
    assert_eq!((row.tokens.input, row.tokens.output), (150, 20));
    assert!(!row.reported);
    assert!(recorded.conversations[&row.conversation].counted);
    assert_eq!(recorded.ended, HashMap::from([(row.conversation, 2_000)]));
}

#[test]
fn a_chat_that_reports_nothing_is_known_to_have_no_figures() {
    let (_folder, mut store) = open();
    store
        .settle(&Turn {
            provider: Provider::Antigravity,
            counted: false,
            ..turn(Live {
                at_ms: 1_000,
                ..Live::default()
            })
        })
        .unwrap();
    let recorded = store.read(0, DAY).unwrap();
    assert!(recorded.rows.is_empty());
    let ended: Vec<_> = recorded
        .ended
        .iter()
        .map(|(id, at_ms)| (recorded.conversations[id].counted, *at_ms))
        .collect();
    assert_eq!(ended, [(false, 1_000)]);
    assert!(store.read(2_000, DAY).unwrap().ended.is_empty());
}

#[test]
fn each_helper_is_counted_once() {
    let (_folder, mut store) = open();
    let helper = |id| Used {
        helper: true,
        ..used(id, 5, 1)
    };
    advance(&mut store, "claude:a", "/a/one", &[helper(1)]);
    advance(&mut store, "claude:a", "/a/one", &[helper(2)]);
    advance(&mut store, "claude:a", "/a/two", &[helper(3)]);
    // A copy of one adds nothing.
    advance(&mut store, "claude:b", "/b/one", &[helper(1)]);
    let recorded = store.read(0, DAY).unwrap();
    let helpers: Vec<_> = recorded
        .conversations
        .values()
        .map(|chat| chat.helpers)
        .collect();
    assert_eq!(helpers, [2]);
}

#[test]
fn a_file_of_a_newer_version_is_left_alone() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("usage.sqlite3");
    drop(Store::open(&path).unwrap());
    Connection::open(&path)
        .unwrap()
        .pragma_update(None, "user_version", SCHEMA + 1)
        .unwrap();
    assert!(Store::open(&path).is_err());
    assert!(Store::open_to_read(&path).is_err());
}
