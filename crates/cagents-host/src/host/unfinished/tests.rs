use super::*;

const NOW: u64 = 1_700_000_000_000;

fn session(conversation: Option<&str>) -> Session {
    Session {
        id: TerminalId::new(),
        launch: crate::chat::Launch {
            provider: Provider::Claude,
            recipe: crate::model::LaunchRecipe {
                program: "/bin/cat".into(),
                arguments: Vec::new(),
                working_directory: "/".into(),
                environment: BTreeMap::new(),
                unset_environment: Default::default(),
            },
            session_id: conversation.map(str::to_owned),
            draft_model: None,
        },
        proof: None,
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    }
}

/// One chat in the record of one daemon.
struct Daemon(Record, Session);

impl Daemon {
    fn new() -> Self {
        Self(Record::default(), session(Some("conversation")))
    }

    fn works(&mut self) -> bool {
        self.0.observe(&self.1, Some(true), None, NOW)
    }

    fn rests(&mut self) -> bool {
        self.0.observe(&self.1, Some(false), None, NOW)
    }

    fn runs(&mut self, commands: &[&str]) -> bool {
        let commands = commands.iter().map(|&command| command.to_owned()).collect();
        self.0.observe(&self.1, None, Some(commands), NOW)
    }

    /// The provider says its turn failed.
    fn fails(&mut self) -> bool {
        self.0.failed(&self.1, NOW)
    }

    fn starts(&mut self, turn: u64) -> bool {
        self.0.turn_started(self.1.id, turn, NOW)
    }

    fn ends(&mut self, asked: bool) -> bool {
        self.0.ended(self.1.id, asked, None, NOW + 1)
    }

    /// Ends by itself, its actor saying what it was doing then.
    fn ends_at(&mut self, working: bool, commands: &[&str]) -> bool {
        let commands = commands.iter().map(|&command| command.to_owned()).collect();
        let at_exit = AtExit { working, commands };
        self.0.ended(self.1.id, false, Some(at_exit), NOW + 1)
    }

    /// The daemon is gone, and the next one finds what was on disk. The
    /// chats `hosted` names outlived it.
    fn restarts(self, hosted: &[TerminalId]) -> Self {
        let mut next = Record {
            entries: self
                .0
                .entries
                .into_iter()
                .filter(|(_, entry)| entry.remembered())
                .collect(),
            ..Record::default()
        };
        next.restored(|id| hosted.contains(&id), |id| hosted.contains(&id));
        Self(next, self.1)
    }

    fn shown(&self) -> Option<(&'static str, Option<String>)> {
        let fact = self.0.entries.get(&self.1.id)?.fact(self.0.booted_at)?;
        assert!(fact.unfinished);
        let words = match fact.kind.as_str() {
            CUT_OFF => "cut off",
            CRASHED => "crashed",
            FAILED => "failed",
            other => panic!("unexpected fact {other}"),
        };
        assert_eq!(fact.words, words);
        Some((words, fact.detail))
    }
}

#[test]
fn a_daemon_lost_at_work_cuts_the_chat_off() {
    let mut chat = Daemon::new();
    chat.works();
    let chat = chat.restarts(&[]);
    assert_eq!(chat.shown(), Some(("cut off", None)));
    // And so it stays until something settles it.
    assert_eq!(chat.restarts(&[]).shown(), Some(("cut off", None)));
}

/// Its provider had gone on to the end of the turn without the daemon, which
/// brings back no command it had left running.
#[test]
fn a_chat_whose_turn_was_completed_after_all_was_not_cut_off() {
    let mut chat = Daemon::new();
    chat.works();
    let mut chat = chat.restarts(&[]);
    // It was opened again before that was found, in another session.
    assert!(!chat.0.completed(&session(Some("another conversation"))));
    assert!(chat.0.completed(&session(Some("conversation"))));
    assert_eq!(chat.shown(), None);
    assert!(!chat.0.completed(&chat.1));

    chat.works();
    chat.runs(&["Run the suite"]);
    let mut chat = chat.restarts(&[]);
    let lost = chat.shown();
    assert!(lost.is_some());
    assert!(!chat.0.completed(&chat.1));
    assert_eq!(chat.shown(), lost);
}

/// Only a computer that started after the chat stopped ended all it had
/// running there.
#[test]
fn a_chat_cut_off_says_when_the_computer_restarted_since() {
    let mut chat = Daemon::new();
    chat.works();
    let mut chat = chat.restarts(&[]);
    let restarted = |chat: &Daemon| {
        let entry = &chat.0.entries[&chat.1.id];
        entry.fact(chat.0.booted_at).unwrap().restarted_at_ms
    };
    let stopped = chat.0.entries[&chat.1.id].changed_at;
    for (booted_at, expected) in [
        (None, None),
        (Some(stopped - 1), None),
        (Some(stopped + 1), Some(stopped + 1)),
    ] {
        chat.0.booted_at = booted_at;
        assert_eq!(restarted(&chat), expected);
    }

    // One that failed or was settled before the restart and worked again
    // after it lost that later work, on a computer that was running.
    for settled in [false, true] {
        let mut chat = Daemon::new();
        chat.works();
        chat.fails();
        chat.rests();
        if settled {
            assert!(chat.0.settle(&[chat.1.id]));
        }
        let mut chat = chat.restarts(&[]);
        chat.0.observe(&chat.1, Some(true), None, NOW + 2);
        chat.0.turn_started(chat.1.id, 1, NOW + 3);
        let mut chat = chat.restarts(&[]);
        chat.0.booted_at = Some(NOW + 1);
        assert_eq!(chat.shown(), Some(("cut off", None)));
        assert_eq!(restarted(&chat), None, "settled: {settled}");
    }
}

#[test]
fn a_chat_at_rest_is_finished_however_the_daemon_ends() {
    let mut chat = Daemon::new();
    chat.works();
    chat.rests();
    assert_eq!(chat.restarts(&[]).shown(), None);
}

#[test]
fn a_chat_that_outlives_the_daemon_was_not_cut_off() {
    let mut chat = Daemon::new();
    chat.works();
    let id = chat.1.id;
    let mut chat = chat.restarts(&[id]);
    assert_eq!(chat.shown(), None);
    // Lost with the next one, it was.
    chat.works();
    assert_eq!(chat.restarts(&[]).shown(), Some(("cut off", None)));
}

#[test]
fn a_provider_that_ends_itself_at_work_crashed() {
    let mut chat = Daemon::new();
    chat.works();
    assert!(chat.ends(false));
    assert_eq!(chat.shown(), Some(("crashed", None)));
    // Leaving the daemon's list keeps it.
    chat.0.removed(chat.1.id);
    assert_eq!(chat.shown(), Some(("crashed", None)));
}

#[test]
fn lost_commands_are_named_though_the_turn_had_ended() {
    let mut chat = Daemon::new();
    chat.works();
    chat.runs(&["Run host tests", "Watch CI"]);
    chat.rests();
    let detail = Some("2 commands were still running: Run host tests, Watch CI".to_owned());
    assert_eq!(chat.restarts(&[]).shown(), Some(("cut off", detail)));

    let mut chat = Daemon::new();
    chat.works();
    chat.runs(&["Run host tests"]);
    chat.rests();
    assert!(chat.ends(false));
    let detail = Some("1 command was still running: Run host tests".to_owned());
    assert_eq!(chat.shown(), Some(("cut off", detail)));
}

#[test]
fn commands_that_finished_are_not_lost() {
    let mut chat = Daemon::new();
    chat.works();
    chat.runs(&["Run host tests"]);
    chat.rests();
    chat.runs(&[]);
    assert!(!chat.ends(false));
    assert_eq!(chat.restarts(&[]).shown(), None);
}

#[test]
fn what_the_provider_was_doing_at_its_end_is_its_actors_to_say() {
    // It finished, which the daemon had yet to hear.
    let mut chat = Daemon::new();
    chat.works();
    chat.runs(&["Run host tests"]);
    assert!(!chat.ends_at(false, &[]));
    assert_eq!(chat.shown(), None);

    let mut chat = Daemon::new();
    chat.works();
    chat.runs(&["Run host tests"]);
    assert!(chat.ends_at(true, &["Watch CI"]));
    let detail = Some("1 command was still running: Watch CI".to_owned());
    assert_eq!(chat.shown(), Some(("crashed", detail)));

    // Who asked for it is not.
    let mut chat = Daemon::new();
    chat.works();
    assert!(chat.0.stop(chat.1.id, 1));
    assert!(!chat.ends_at(true, &[]));
    assert_eq!(chat.shown(), None);
}

#[test]
fn an_end_someone_asked_for_leaves_nothing() {
    // Closed.
    let mut chat = Daemon::new();
    chat.works();
    chat.runs(&["Run host tests"]);
    assert!(!chat.ends(true));
    assert_eq!(chat.shown(), None);
    assert_eq!(chat.restarts(&[]).shown(), None);

    // Stopped, whatever becomes of the provider or the daemon before the
    // turn has ended.
    let mut chat = Daemon::new();
    chat.works();
    chat.0.stop(chat.1.id, 1);
    assert!(!chat.ends(false));
    assert_eq!(chat.shown(), None);
    let mut chat = Daemon::new();
    chat.works();
    chat.0.stop(chat.1.id, 1);
    chat.works();
    assert_eq!(chat.restarts(&[]).shown(), None);
}

#[test]
fn stopping_a_turn_covers_neither_the_next_nor_its_commands() {
    let mut chat = Daemon::new();
    chat.works();
    chat.0.stop(chat.1.id, 1);
    chat.0.not_stopping(chat.1.id);
    assert!(chat.ends(false));
    assert_eq!(chat.shown(), Some(("crashed", None)));

    let mut chat = Daemon::new();
    chat.works();
    chat.runs(&["Run host tests"]);
    chat.0.stop(chat.1.id, 1);
    assert_eq!(chat.restarts(&[]).shown().unwrap().0, "cut off");
}

#[test]
fn an_exit_the_person_confirmed_leaves_nothing_and_any_other_does() {
    let mut chat = Daemon::new();
    chat.works();
    chat.0.exit_confirmed();
    // The provider still reports while the daemon goes.
    chat.works();
    assert_eq!(chat.restarts(&[]).shown(), None);

    let mut chat = Daemon::new();
    chat.works();
    chat.0.exiting = true;
    // Its providers end before it does, by its own doing.
    chat.rests();
    chat.ends(true);
    chat.0.removed(chat.1.id);
    assert_eq!(chat.restarts(&[]).shown(), Some(("cut off", None)));
}

#[test]
fn an_exit_the_person_confirmed_keeps_what_was_already_left() {
    let mut chat = Daemon::new();
    chat.works();
    chat.ends(false);
    chat.0.exit_confirmed();
    assert_eq!(chat.restarts(&[]).shown(), Some(("crashed", None)));
}

#[test]
fn only_new_work_takes_up_what_was_left() {
    let mut chat = Daemon::new();
    chat.works();
    let mut chat = chat.restarts(&[]);
    // Opened again, and read.
    assert!(!chat.rests());
    assert!(!chat.runs(&[]));
    assert_eq!(chat.shown(), Some(("cut off", None)));
    // Continued.
    assert!(chat.works());
    assert_eq!(chat.shown(), None);
    chat.rests();
    assert_eq!(chat.restarts(&[]).shown(), None);
}

#[test]
fn a_conversation_carried_on_in_another_chat_is_taken_up() {
    let mut lost = Daemon::new();
    lost.works();
    let mut lost = lost.restarts(&[]);
    let elsewhere = session(Some("another conversation"));
    assert!(!lost.0.observe(&elsewhere, Some(true), None, NOW));
    let unnamed = session(None);
    assert!(!lost.0.observe(&unnamed, Some(true), None, NOW));
    assert!(lost.shown().is_some());

    let resumed = session(Some("conversation"));
    assert!(!lost.0.observe(&resumed, Some(false), None, NOW));
    assert!(lost.shown().is_some());
    assert!(lost.0.observe(&resumed, Some(true), None, NOW));
    assert_eq!(lost.shown(), None);
}

/// A new conversation is named only once it runs.
#[test]
fn a_conversation_named_while_at_work_is_taken_up_by_that_name() {
    let mut lost = Daemon(Record::default(), session(None));
    let id = lost.1.id;
    lost.works();
    assert!(!lost.0.named(id, Some("conversation".into())));
    // A report from before the name says nothing of it.
    lost.works();
    let mut lost = lost.restarts(&[]);
    assert!(!lost.0.named(id, Some("another conversation".into())));
    assert!(lost.shown().is_some());

    let resumed = session(Some("conversation"));
    assert!(lost.0.observe(&resumed, Some(true), None, NOW));
    assert_eq!(lost.shown(), None);
}

#[test]
fn the_person_settles_what_was_left_but_not_what_is_at_work() {
    let mut chat = Daemon::new();
    chat.works();
    assert!(!chat.0.settle(&[chat.1.id]));
    let mut chat = chat.restarts(&[]);
    assert!(chat.0.settle(&[TerminalId::new(), chat.1.id]));
    assert_eq!(chat.shown(), None);
    assert!(!chat.0.settle(&[chat.1.id]));
}

/// The person's word can reach the daemon late, as after it restarts. By then
/// the chat may have failed again, which nobody has seen.
#[test]
fn only_the_failure_the_person_saw_is_settled() {
    let seen = |chat: &Daemon| {
        let fact = chat.0.entries[&chat.1.id].fact(chat.0.booted_at).unwrap();
        [Seen {
            session: chat.1.id,
            kind: fact.kind,
            at_ms: fact.at_ms,
        }]
    };
    let mut chat = Daemon::new();
    chat.works();
    chat.fails();
    chat.rests();
    let first = seen(&chat);
    chat.starts(2);
    assert!(chat.0.failed(&chat.1, NOW + 1));
    let mut chat = chat.restarts(&[]);
    assert!(!chat.0.settle_seen(&first));
    assert_eq!(chat.shown(), Some(("failed", None)));
    let second = seen(&chat);
    assert!(chat.0.settle_seen(&second));
    assert_eq!(chat.shown(), None);

    // What the failed turn left running was lost since, at the same time as
    // far as the daemon knows.
    let mut chat = Daemon::new();
    chat.works();
    chat.runs(&["Run host tests"]);
    chat.fails();
    let failure = seen(&chat);
    let mut chat = chat.restarts(&[]);
    assert_eq!(seen(&chat)[0].at_ms, failure[0].at_ms);
    assert!(!chat.0.settle_seen(&failure));
    assert_eq!(chat.shown().unwrap().0, "cut off");
}

/// A session listing still says the chat failed, so that the person settled
/// it is remembered until it does something else.
#[test]
fn a_settled_chat_stays_settled_until_its_next_turn() {
    let settled = |chat: &Daemon| chat.0.entries.get(&chat.1.id).is_some_and(|e| e.settled);
    let failed = || {
        let mut chat = Daemon::new();
        chat.works();
        chat.fails();
        chat.rests();
        assert!(!settled(&chat));
        assert!(chat.0.settle(&[chat.1.id]));
        chat
    };
    let mut chat = failed();
    // Read, closed and opened by the next daemon.
    chat.rests();
    chat.0.removed(chat.1.id);
    let mut chat = chat.restarts(&[]);
    assert!(settled(&chat));
    assert_eq!(chat.shown(), None);
    // The windows are told that its next turn takes it up.
    assert!(chat.starts(2));
    assert!(!settled(&chat));

    // What it left running can still be lost.
    let mut chat = failed();
    chat.runs(&["Run host tests"]);
    assert!(settled(&chat));
    let chat = chat.restarts(&[]);
    assert!(!settled(&chat));
    assert_eq!(chat.shown().unwrap().0, "cut off");

    let mut chat = failed();
    assert!(chat.fails());
    assert!(!settled(&chat));
    assert_eq!(chat.shown(), Some(("failed", None)));

    let mut chat = Daemon::new();
    chat.works();
    chat.ends(false);
    assert!(chat.0.settle(&[chat.1.id]));
    assert!(settled(&chat));
}

#[test]
fn a_failed_turn_shows_until_the_next_one_or_the_person_settles_it() {
    let failed = Some(("failed", None));
    let mut chat = Daemon::new();
    chat.works();
    assert!(chat.fails());
    chat.rests();
    assert_eq!(chat.shown(), failed);
    // Told again, read, and named.
    assert!(!chat.fails());
    assert!(!chat.rests());
    assert!(!chat.0.named(chat.1.id, Some("another".into())));
    // The next daemon still knows, whether or not the chat outlived it, and
    // so does one that takes over after a confirmed exit.
    let id = chat.1.id;
    let mut chat = chat.restarts(&[id]).restarts(&[]);
    assert_eq!(chat.shown(), failed);
    chat.0.exit_confirmed();
    let mut chat = chat.restarts(&[]);
    assert_eq!(chat.shown(), failed);
    // Tried again.
    assert!(chat.starts(2));
    assert_eq!(chat.shown(), None);
    chat.works();
    chat.rests();
    assert_eq!(chat.restarts(&[]).shown(), None);

    let mut chat = Daemon::new();
    chat.works();
    chat.fails();
    chat.rests();
    assert!(chat.0.settle(&[chat.1.id]));
    assert_eq!(chat.shown(), None);
    assert_eq!(chat.restarts(&[]).shown(), None);
}

/// A subagent or command the turn started can outlive it.
#[test]
fn work_left_by_a_failed_turn_neither_clears_the_failure_nor_is_forgotten() {
    let mut chat = Daemon::new();
    chat.works();
    chat.runs(&["Run host tests"]);
    chat.fails();
    chat.rests();
    assert!(!chat.works());
    chat.rests();
    chat.runs(&["Run host tests", "Watch CI"]);
    assert_eq!(chat.shown(), Some(("failed", None)));
    // Its commands hold back what a helper of it left, as before.
    assert!(chat.0.at_work(chat.1.id));

    // Lost with the daemon, they are what there is to say.
    let detail = Some("2 commands were still running: Run host tests, Watch CI".to_owned());
    assert_eq!(chat.restarts(&[]).shown(), Some(("cut off", detail)));
}

#[test]
fn a_failed_chats_next_turn_still_knows_its_commands() {
    let mut chat = Daemon::new();
    chat.works();
    chat.runs(&["Run host tests"]);
    chat.fails();
    chat.rests();
    chat.starts(2);
    chat.works();
    chat.rests();
    let detail = Some("1 command was still running: Run host tests".to_owned());
    assert_eq!(chat.restarts(&[]).shown(), Some(("cut off", detail)));
}

#[test]
fn a_failed_chat_closed_at_rest_or_on_request_stays_failed() {
    let mut chat = Daemon::new();
    chat.works();
    chat.runs(&["Run host tests"]);
    chat.fails();
    assert!(!chat.ends(true));
    chat.0.removed(chat.1.id);
    assert_eq!(chat.shown(), Some(("failed", None)));
    assert!(!chat.0.at_work(chat.1.id));

    // A provider that fails its turn as it ends crashed.
    let mut chat = Daemon::new();
    chat.works();
    chat.fails();
    assert!(chat.ends(false));
    assert!(!chat.fails());
    assert_eq!(chat.shown(), Some(("crashed", None)));
}

/// Providers can say how a stopped turn ended once the chat is at rest, and
/// that it had started after it was stopped.
#[test]
fn a_turn_the_person_stopped_never_failed() {
    let mut chat = Daemon::new();
    chat.works();
    chat.0.stop(chat.1.id, 3);
    chat.rests();
    chat.starts(3);
    assert!(!chat.fails());
    assert_eq!(chat.shown(), None);
    // The next one was not stopped.
    chat.starts(4);
    chat.works();
    assert!(chat.fails());

    // Neither was one whose stop was refused.
    let mut chat = Daemon::new();
    chat.works();
    chat.0.stop(chat.1.id, 3);
    chat.0.not_stopping(chat.1.id);
    assert!(chat.fails());
}

#[test]
fn a_failed_conversation_carried_on_in_another_chat_is_taken_up() {
    let mut failed = Daemon::new();
    failed.works();
    failed.fails();
    failed.rests();
    let resumed = session(Some("conversation"));
    assert!(failed.0.observe(&resumed, Some(true), None, NOW));
    assert_eq!(failed.shown(), None);
}

/// What one daemon wrote, the next reads, through the real store.
#[test]
fn the_record_outlives_the_daemon() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("chats.sqlite3");
    let (lost, resting, crashed) = (session(Some("lost")), session(None), session(None));
    let failed = session(Some("failed"));
    {
        let (handle, writer) = Handle::at(&path).unwrap();
        for chat in [&lost, &resting, &crashed, &failed] {
            let _ = handle.observe(chat, Some(true), None);
        }
        let _ = handle.observe(&lost, None, Some(vec!["Run host tests".into()]));
        let _ = handle.observe(&resting, Some(false), None);
        assert!(handle.ended(crashed.id, false, None));
        assert!(handle.failed(&failed));
        let _ = handle.observe(&failed, Some(false), None);
        drop(writer);
    }
    let (handle, writer) = Handle::at(&path).unwrap();
    handle.restored(|_| false, |_| false);
    let host = crate::host::service::test_host();
    let chats = handle.chats(&host);
    let mut found: Vec<_> = chats
        .iter()
        .map(|chat| (chat.session, chat.fact.kind.as_str()))
        .collect();
    found.sort_unstable();
    let mut expected = [
        (lost.id, CUT_OFF),
        (crashed.id, CRASHED),
        (failed.id, FAILED),
    ];
    expected.sort_unstable();
    assert_eq!(found, expected);
    let lost_chat = chats.iter().find(|chat| chat.session == lost.id).unwrap();
    assert_eq!(lost_chat.conversation.as_deref(), Some("lost"));
    assert_eq!(
        lost_chat.fact.detail.as_deref(),
        Some("1 command was still running: Run host tests")
    );

    let reply = handle.serve(&host, Request::Settle(vec![lost.id]));
    assert_eq!(reply.chats.len(), 2);
    assert_eq!(reply.settled, [lost.id]);
    assert_eq!(handle.serve(&host, Request::Read), reply);
    drop(writer);
    let (handle, _writer) = Handle::at(&path).unwrap();
    assert_eq!(handle.serve(&host, Request::Read), reply);
}

/// A disk full for a moment, and a chat that changes nothing afterwards.
#[test]
fn a_change_that_could_not_be_written_is_written_later() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("chats.sqlite3");
    let (handle, _writer) = Handle::at(&path).unwrap();
    let other = rusqlite::Connection::open(&path).unwrap();
    other
        .execute_batch(
            "CREATE TRIGGER refused BEFORE INSERT ON unfinished
             BEGIN SELECT RAISE(ABORT, 'no space'); END;",
        )
        .unwrap();
    let _ = handle.observe(&session(Some("conversation")), Some(true), None);
    // The writer is refused.
    handle.keep();
    let written = || -> i64 {
        other
            .query_row("SELECT count(*) FROM unfinished", [], |row| row.get(0))
            .unwrap()
    };
    assert_eq!(written(), 0);
    other
        .busy_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    other.execute_batch("DROP TRIGGER refused;").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while written() == 0 {
        assert!(std::time::Instant::now() < deadline, "never written again");
        std::thread::sleep(WRITE_AGAIN);
    }
}

#[test]
fn what_nobody_went_back_to_is_forgotten_after_a_month() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("chats.sqlite3");
    let mut chat = Daemon::new();
    chat.works();
    chat.ends(false);
    let mut store = store::Store::open(&path).unwrap();
    let entry = chat.0.entries.get(&chat.1.id).cloned();
    store
        .write(&[(chat.1.id, entry)], &[], &[], &[], &[], NOW)
        .unwrap();
    let day = 24 * 60 * 60 * 1000;
    assert_eq!(store.load(NOW + 29 * day).unwrap().len(), 1);
    assert_eq!(store.load(NOW + 31 * day).unwrap().len(), 0);
    // A start only passes over it, so that it doesn't wait for the disk.
    assert_eq!(on_disk(&path, "unfinished"), 1);
    drop(store);
    drop(Handle::at(&path).unwrap());
    assert_eq!(on_disk(&path, "unfinished"), 0);
}

/// A daemon restart keeps what each chat was asked and said.
#[test]
fn the_latest_exchange_outlives_the_daemon() {
    use crate::chat::latest::Latest;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("chats.sqlite3");
    let chat = session(None).id;
    let latest = Latest {
        asked: "Rank the results".into(),
        said: "Recency wins.".into(),
        started_at: Some(1),
        finished_at: Some(2),
    };
    let first = {
        let (handle, writer) = Handle::at(&path).unwrap();
        handle.latest(chat, &latest);
        drop(writer);
        handle.latest_since(Default::default())
    };
    assert_eq!(first.chats.len(), 1);
    let (handle, writer) = Handle::at(&path).unwrap();
    let restarted = handle.latest_since(crate::chat::latest::Request {
        since: Some(first.mark),
    });
    assert!(restarted.all, "another daemon's count means nothing here");
    assert_eq!(restarted.chats, first.chats);

    // It goes with the chat.
    handle.closed(&[chat].into());
    drop(writer);
    let (handle, _writer) = Handle::at(&path).unwrap();
    assert!(handle.latest_since(Default::default()).chats.is_empty());
}

/// A chat told to stop is not set to work again by itself, whichever daemon
/// looks, until whoever stopped it writes to it.
#[test]
fn a_stop_outlives_the_daemon_until_whoever_did_it_writes() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("chats.sqlite3");
    let (chat, successor) = (session(None), session(None));
    let halted = |handle: &Handle, id| handle.is_halted(&[id].into());
    {
        let (handle, writer) = Handle::at(&path).unwrap();
        handle.halt(chat.id, Who::Person);
        // The person's exit of cagents, and the chat's leaving it, are no
        // reason to go on.
        handle.exit_confirmed();
        let _ = handle.removed(chat.id);
        handle.exiting();
        drop(writer);
    }
    {
        let (handle, _writer) = Handle::at(&path).unwrap();
        assert!(halted(&handle, chat.id));
        // Neither a turn something else starts there nor what its owner says
        // or stops changes that.
        let _ = handle.turn_started(chat.id, 1);
        handle.not_halted(&[chat.id].into(), Who::Owner, handle.stops());
        handle.halt(chat.id, Who::Owner);
    }
    {
        let (handle, _writer) = Handle::at(&path).unwrap();
        assert!(halted(&handle, chat.id));
        // Its conversation is in the session that succeeded it.
        handle.not_halted(&[chat.id, successor.id].into(), Who::Person, handle.stops());
        assert!(!halted(&handle, chat.id));
        handle.halt(chat.id, Who::Owner);
    }
    {
        let (handle, _writer) = Handle::at(&path).unwrap();
        assert!(halted(&handle, chat.id));
        handle.not_halted(&[chat.id].into(), Who::Owner, handle.stops());
    }
    let (handle, _writer) = Handle::at(&path).unwrap();
    assert!(!halted(&handle, chat.id));
}

/// A provider takes a moment to accept what someone writes. A Stop pressed
/// meanwhile is for that too, and stands.
#[test]
fn what_was_written_before_a_stop_does_not_lift_it() {
    let directory = tempfile::tempdir().unwrap();
    let (handle, _writer) = Handle::at(&directory.path().join("chats.sqlite3")).unwrap();
    let chat = session(None).id;
    let halted = || handle.is_halted(&[chat].into());
    let wrote = |before| handle.not_halted(&[chat].into(), Who::Person, before);

    let before = handle.stops();
    handle.halt(chat, Who::Person);
    wrote(before);
    assert!(halted());

    // Stopped once more while what would have lifted the first is on its way.
    let between = handle.stops();
    handle.halt(chat, Who::Person);
    wrote(between);
    assert!(halted());

    wrote(handle.stops());
    assert!(!halted());
}

/// An agent whose console is disconnected is told of once, by that, until it
/// reconnects; marking it as done changes nothing. One whose helper is gone
/// has nothing to reconnect to.
#[test]
fn an_agent_without_its_console_is_told_of_until_it_reconnects() {
    use crate::daemon::holder_registry::Process;
    let directory = tempfile::tempdir().unwrap();
    let (handle, _writer) = Handle::at(&directory.path().join("chats.sqlite3")).unwrap();
    let (failed, gone) = (session(Some("failed")), session(None));
    let _ = handle.observe(&failed, Some(true), None);
    assert!(handle.failed(&failed));
    let _ = handle.observe(&failed, Some(false), None);
    let host = crate::host::service::test_host();
    let running = Process::read(std::process::id() as i32).unwrap();
    let ended = Process {
        pid: i32::MAX - 1,
        start: 1,
    };
    for (source, helper) in [(&failed, running), (&gone, ended)] {
        host.lock().unwrap().hold_agent(
            source.id,
            crate::host::state::HeldAgent {
                agent: None,
                title: Some("Fix sign-in".into()),
                reason: "the console did not start".into(),
                helper,
                sources: vec![source.clone()],
                runs: None,
            },
        );
    }
    let told = handle.serve(&host, Request::Settle(vec![failed.id])).chats;
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0].session, failed.id);
    assert_eq!(told[0].conversation.as_deref(), Some("failed"));
    assert_eq!(told[0].title.as_deref(), Some("Fix sign-in"));
    assert_eq!(told[0].fact.kind, CONSOLE_DISCONNECTED);
    assert_eq!(
        told[0].fact.detail.as_deref(),
        Some("the console did not start")
    );
    host.lock().unwrap().settle_native_adoption(failed.id);
    assert!(handle.chats(&host).is_empty());
}

/// A chat the person stopped isn't set to work again because the disk lost
/// something else about it.
#[test]
fn a_damaged_record_opens_with_what_can_be_read() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join(FILE_NAME);
    let chat = TerminalId::new();
    let latest = crate::chat::latest::Latest {
        asked: "Read the fixture".into(),
        said: "Done".into(),
        ..Default::default()
    };
    let mut store = store::Store::open(&path).unwrap();
    store
        .write(
            &[],
            &[(chat, Some(Who::Person))],
            &[(chat, Some(4))],
            &[(chat, Some(latest))],
            &[],
            now(),
        )
        .unwrap();
    drop(store);
    crate::host::damaged::tests::with_each_part_damaged(&path, |part, path| {
        drop(Handle::at(path).unwrap_or_else(|error| panic!("{part} is damaged: {error}")));
        let mut store = store::Store::open(path).unwrap();
        let halted = store.load_halted().unwrap().contains_key(&chat);
        let stopped = store.load_stopped().unwrap().get(&chat).copied();
        let latest = store.load_latest(now()).unwrap().len();
        let expected = match part {
            "halted" => (false, Some(4), 1),
            "stopped" => (true, None, 1),
            "latest" => (true, Some(4), 0),
            "sqlite_schema" => (false, None, 0),
            _ => (true, Some(4), 1),
        };
        assert_eq!((halted, stopped, latest), expected, "{part}");
    });
}

/// Does `act` while something else keeps the record from being written for a
/// moment, so that what is there right after was waited for.
pub(in crate::host) fn on_a_busy_disk<T>(path: &Path, act: impl FnOnce() -> T) -> T {
    let other = rusqlite::Connection::open(path).unwrap();
    other
        .busy_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let freed = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(200));
        other.execute_batch("COMMIT").unwrap();
    });
    let done = act();
    freed.join().unwrap();
    done
}

/// How many rows a daemon that started now would find of those `rows` names,
/// a table and what follows it.
pub(in crate::host) fn on_disk(path: &Path, rows: &str) -> i64 {
    rusqlite::Connection::open(path)
        .unwrap()
        .query_row(&format!("SELECT count(*) FROM {rows}"), [], |row| {
            row.get(0)
        })
        .unwrap()
}

/// The daemon can be killed as soon as it answered.
#[test]
fn what_someone_says_of_a_chat_is_on_disk_when_it_is_answered() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join(FILE_NAME);
    let (handle, _writer) = Handle::at(&path).unwrap();
    let host = crate::host::service::test_host();
    host.services().set_unfinished(Some(handle.clone()));
    let chat = session(None);
    on_a_busy_disk(&path, || {
        interrupted(&host, chat.id, Who::Person);
        assert_eq!(on_disk(&path, "halted"), 1);
    });
    on_a_busy_disk(&path, || {
        wrote(&host, chat.id, Who::Person, stops(&host));
        assert_eq!(on_disk(&path, "halted"), 0);
    });

    let _ = handle.observe(&chat, Some(true), None);
    assert!(handle.ended(chat.id, false, None));
    handle.keep();
    assert_eq!(on_disk(&path, "unfinished WHERE state = 'crashed'"), 1);
    on_a_busy_disk(&path, || {
        handle.serve(&host, Request::Settle(vec![chat.id]));
        assert_eq!(on_disk(&path, "unfinished WHERE state = 'settled'"), 1);
    });
}

/// A chat that takes up its work, or is done, says so in several changes.
#[test]
fn what_a_chat_reports_in_a_row_is_written_once() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join(FILE_NAME);
    let an_hour = Duration::from_secs(60 * 60);
    let (handle, writer) = Handle::gathering(&path, an_hour).unwrap();
    let chat = session(None);
    let mut latest = crate::chat::latest::Latest {
        asked: "Rank the results".into(),
        started_at: Some(1),
        ..Default::default()
    };
    let _ = handle.observe(&chat, Some(true), None);
    // As long as a writer that doesn't wait for more needs.
    std::thread::sleep(Duration::from_millis(50));
    handle.latest(chat.id, &latest);
    assert_eq!(handle.lock().taken, 0);
    // Whoever waits for it has it written then.
    handle.keep();
    assert_eq!(handle.lock().tried, 1);
    assert_eq!(on_disk(&path, "unfinished"), 1);
    assert_eq!(
        on_disk(&path, "latest WHERE finished_at_unix_ms IS NULL"),
        1
    );

    // So has a daemon that ends.
    let _ = handle.observe(&chat, Some(false), None);
    latest.finished_at = Some(2);
    handle.latest(chat.id, &latest);
    drop(writer);
    assert_eq!(handle.lock().tried, 2);
    assert_eq!(on_disk(&path, "unfinished"), 0);
    assert_eq!(on_disk(&path, "latest WHERE finished_at_unix_ms = 2"), 1);
}

/// Until the writer has written as many times without being asked to.
fn written(handle: &Handle, writes: u64) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while handle.lock().tried < writes {
        assert!(Instant::now() < deadline, "never written");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// An update may leave no time to wait for a write that begins at its end.
#[test]
fn a_daemon_that_leaves_writes_everything_at_once() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join(FILE_NAME);
    let an_hour = Duration::from_secs(60 * 60);
    let (handle, _writer) = Handle::gathering(&path, an_hour).unwrap();
    let chat = session(None);
    let _ = handle.observe(&chat, Some(true), None);
    handle.stop_gathering();
    written(&handle, 1);
    assert_eq!(on_disk(&path, "unfinished"), 1);
    // What still happens until it is gone doesn't wait either.
    let _ = handle.observe(&chat, Some(false), None);
    written(&handle, 2);
    assert_eq!(on_disk(&path, "unfinished"), 0);
}

/// Nobody has to wait for a change for it to be written.
#[test]
fn what_nobody_waits_for_is_written_all_the_same() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join(FILE_NAME);
    let chat = session(Some("conversation"));
    {
        let soon = Duration::from_millis(20);
        let (handle, _writer) = Handle::gathering(&path, soon).unwrap();
        let _ = handle.observe(&chat, Some(true), None);
        written(&handle, 1);
        assert_eq!(on_disk(&path, "unfinished"), 1);
    }
    // A mode somebody picks doesn't wait for anything else to change.
    let an_hour = Duration::from_secs(60 * 60);
    let (handle, _writer) = Handle::gathering(&path, an_hour).unwrap();
    handle.pick_mode(chat.id, "conversation", "acceptEdits");
    written(&handle, 1);
    assert_eq!(
        on_disk(&path, "picked_modes WHERE asked = 'acceptEdits'"),
        1
    );
}

/// A Stop on the thread that reads a connection waits for one write.
#[test]
fn a_stop_is_written_together_with_what_it_ends() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join(FILE_NAME);
    let (handle, _writer) = Handle::at(&path).unwrap();
    let host = crate::host::service::test_host();
    host.services().set_unfinished(Some(handle.clone()));
    let chat = session(None);
    let _ = handle.observe(&chat, Some(true), None);
    handle.keep();
    let writes = handle.lock().taken;
    interrupting(&host, chat.id, Who::Person);
    assert!(!handle.lock().pending, "it waits for the turn's stop");
    assert!(handle.stop(chat.id, 1));
    handle.keep();
    assert_eq!(handle.lock().taken, writes + 1);
    assert_eq!(on_disk(&path, "halted"), 1);
    assert_eq!(on_disk(&path, "stopped"), 1);
    assert_eq!(on_disk(&path, "unfinished"), 0);
}

/// Nobody waits for a record that is written no more.
#[test]
fn nothing_waits_once_the_writer_is_gone() {
    let directory = tempfile::tempdir().unwrap();
    let (handle, writer) = Handle::at(&directory.path().join(FILE_NAME)).unwrap();
    drop(writer);
    handle.halt(TerminalId::new(), Who::Person);
    let asked = std::time::Instant::now();
    handle.keep();
    assert!(asked.elapsed() < KEEP_WAIT);
}

/// A daemon lost while someone closes a chat cut nothing off, and one whose
/// close failed still can be.
#[test]
fn a_chat_being_closed_is_at_work_on_disk_only_if_it_stays() {
    let mut chat = Daemon::new();
    chat.works();
    chat.runs(&["Run host tests"]);
    let id = chat.1.id;
    chat.0.unwritten.clear();
    chat.0.set_closing(id, true);
    assert!(chat.0.unwritten.contains(&id));
    assert_eq!(chat.0.on_disk(id), None);
    chat.0.unwritten.clear();
    chat.0.set_closing(id, false);
    assert!(chat.0.unwritten.contains(&id));
    assert_eq!(chat.0.on_disk(id).as_ref(), chat.0.entries.get(&id));
}
/// The stopped turn persists across daemon restarts without swallowing failures
/// from refused stops or later unstopped turns on a halted chat.
#[test]
fn a_stopped_turn_outlives_the_daemon_without_swallowing_refusals_or_later_turns() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join(FILE_NAME);
    let chat = session(None);

    // Stop turn 4, persist, and reopen in a new daemon: turn 4 stays stopped.
    {
        let (handle, _writer) = Handle::at(&path).unwrap();
        let _ = handle.observe(&chat, Some(true), None);
        handle.halt(chat.id, Who::Person);
        assert!(handle.stop(chat.id, 4));
        handle.keep();
        assert_eq!(on_disk(&path, "stopped"), 1);
    }
    {
        let (handle, _writer) = Handle::at(&path).unwrap();
        assert_eq!(handle.known()[&chat.id].stopped, Some(4));
        assert!(!handle.failed(&chat));
        // A later unstopped turn clears `stopped` even while `halted` stays set.
        let _ = handle.turn_started(chat.id, 5);
        handle.keep();
        assert_eq!(on_disk(&path, "stopped"), 0);
        assert!(handle.is_halted(&[chat.id].into()));
        assert!(handle.failed(&chat));
        // A refused Stop clears `stopped` even while `halted` stays set.
        let _ = handle.turn_started(chat.id, 6);
        let _ = handle.observe(&chat, Some(true), None);
        assert!(handle.stop(chat.id, 6));
        handle.keep();
        assert_eq!(on_disk(&path, "stopped"), 1);
        handle.not_stopping(chat.id);
        handle.keep();
        assert_eq!(on_disk(&path, "stopped"), 0);
        assert!(handle.failed(&chat));
        // Removing the chat clears `stopped` on disk.
        let _ = handle.turn_started(chat.id, 7);
        let _ = handle.observe(&chat, Some(true), None);
        assert!(handle.stop(chat.id, 7));
        handle.keep();
        assert_eq!(on_disk(&path, "stopped"), 1);
        let _ = handle.removed(chat.id);
        handle.keep();
        assert_eq!(on_disk(&path, "stopped"), 0);
    }

    // Live upgrade / shutdown teardown (`exit_confirmed` + `removed` while
    // `exiting`) preserves `stopped` on disk; `restored` prunes dead rows while
    // keeping live and ending ones, and a subsequent `Working` observation
    // after `Unknown` still initializes `stopping = true`.
    let (live, ending, dead) = (session(None), session(None), session(None));
    {
        let (handle, _writer) = Handle::at(&path).unwrap();
        for chat in [&live, &ending, &dead] {
            let _ = handle.observe(chat, Some(true), None);
            assert!(handle.stop(chat.id, 8));
        }
        handle.keep();
        assert_eq!(on_disk(&path, "stopped"), 3);
        handle.exit_confirmed();
        for chat in [&live, &ending, &dead] {
            let _ = handle.removed(chat.id);
        }
        handle.keep();
        assert_eq!(on_disk(&path, "stopped"), 3);
    }
    let (handle, _writer) = Handle::at(&path).unwrap();
    handle.restored(|id| id == live.id, |id| id == live.id || id == ending.id);
    handle.keep();
    assert_eq!(on_disk(&path, "stopped"), 2);
    assert_eq!(handle.known()[&live.id].stopped, Some(8));
    assert_eq!(handle.known()[&ending.id].stopped, Some(8));
    assert!(!handle.known().contains_key(&dead.id));

    // A stopped turn that came to rest does not mark a later turn's `Working`
    // observation (before `turn_started`) as `stopping`.
    let mut next_turn = Daemon::new();
    next_turn.works();
    assert!(next_turn.0.stop(next_turn.1.id, 4));
    next_turn.rests();
    next_turn.works();
    assert!(next_turn.ends(false));
    assert_eq!(next_turn.shown(), Some(("crashed", None)));

    // One-shot `reattaching_stopped` survives a commands-only observation while
    // `ActivityState::Unknown`, then applies to the first `Working` observation.
    let mut reattached = Daemon::new();
    reattached.0.reattaching_stopped.insert(reattached.1.id);
    reattached.runs(&["Watch CI"]);
    assert!(reattached.0.reattaching_stopped.contains(&reattached.1.id));
    reattached.works();
    assert!(!reattached.0.reattaching_stopped.contains(&reattached.1.id));
    reattached.runs(&[]);
    assert!(!reattached.ends(false));
    assert_eq!(reattached.shown(), None);
}

/// Stopping what was cut off waits until the settled state is on disk.
#[test]
fn stopped_after_cut_is_on_disk_before_it_returns() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join(FILE_NAME);
    let (handle, _writer) = Handle::at(&path).unwrap();
    let host = crate::host::service::test_host();
    host.services().set_unfinished(Some(handle.clone()));
    let chat = session(None);
    let _ = handle.observe(&chat, Some(true), None);
    handle.restored(|_| false, |_| false);
    handle.keep();
    assert_eq!(on_disk(&path, "unfinished WHERE state = 'cut_off'"), 1);
    on_a_busy_disk(&path, || {
        handle.stopped_after_cut(&host, &[chat.id]);
        assert_eq!(on_disk(&path, "unfinished WHERE state = 'settled'"), 1);
    });
}

/// What was picked for a chat outlives the daemon, by whichever name its
/// conversation had then. What was only seen is never taken for it.
#[test]
fn a_picked_mode_outlives_the_daemon() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("chats.sqlite3");
    let instance = uuid::Uuid::new_v4;
    let mut chat = session(None);
    {
        let (handle, writer) = Handle::at(&path).unwrap();
        handle.mode_seen(&chat, instance(), "bypassPermissions");
        assert!(!handle.has_pick(&chat));
        handle.pick_mode(chat.id, &chat.id.to_string(), "acceptEdits");
        assert!(handle.is_picked(&chat, "acceptEdits"));
        assert!(!handle.is_picked(&chat, "bypassPermissions"));
        assert_eq!(handle.picked_mode(&chat), None, "it isn't in it yet");
        drop(writer);
    }
    // Its provider names it later.
    chat.launch.session_id = Some("conversation".into());
    {
        let (handle, writer) = Handle::at(&path).unwrap();
        assert!(handle.is_picked(&chat, "acceptEdits"));
        handle.mode_seen(&chat, instance(), "acceptEdits");
        drop(writer);
    }
    // Another chat goes on with the conversation.
    let resumed = session(Some("conversation"));
    {
        let (handle, writer) = Handle::at(&path).unwrap();
        assert_eq!(handle.picked_mode(&resumed).as_deref(), Some("acceptEdits"));
        // A new process of Claude Code's starts in the mode of its launch, and
        // is given this one then.
        handle.mode_seen(&resumed, instance(), "manual");
        assert!(handle.is_picked(&resumed, "acceptEdits"));
        // Once it had it there, leaving it is its own doing.
        let process = instance();
        handle.mode_seen(&resumed, process, "acceptEdits");
        handle.mode_seen(&resumed, process, "manual");
        assert!(!handle.has_pick(&resumed));
        drop(writer);
    }
    let (handle, _writer) = Handle::at(&path).unwrap();
    assert!(!handle.has_pick(&resumed));
}

/// One pick that a later version left keeps nobody else's from being read, and
/// stays for that version.
#[test]
fn a_pick_that_can_not_be_read_is_left_alone() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join(FILE_NAME);
    let (known, unknown) = (session(Some("known")), session(Some("unknown")));
    {
        let (handle, writer) = Handle::at(&path).unwrap();
        handle.pick_mode(known.id, "known", "acceptEdits");
        handle.pick_mode(unknown.id, "unknown", "acceptEdits");
        drop(writer);
    }
    let database = rusqlite::Connection::open(&path).unwrap();
    database
        .execute_batch("UPDATE picked_modes SET asked = x'01' WHERE conversation = 'unknown'")
        .unwrap();

    let (handle, writer) = Handle::at(&path).unwrap();
    assert!(handle.is_picked(&known, "acceptEdits"));
    assert!(!handle.has_pick(&unknown));
    handle.mode_seen(&unknown, uuid::Uuid::new_v4(), "acceptEdits");
    drop(writer);

    let left: Vec<u8> = database
        .query_row(
            "SELECT asked FROM picked_modes WHERE conversation = 'unknown'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(left, [1]);
}

/// Planning is left for a mode again. Only the one that was picked stands.
#[test]
fn planning_neither_picks_nor_drops_a_mode() {
    let directory = tempfile::tempdir().unwrap();
    let (handle, _writer) = Handle::at(&directory.path().join("chats.sqlite3")).unwrap();
    let chat = session(Some("conversation"));
    let process = uuid::Uuid::new_v4();
    let pick = |mode| handle.pick_mode(chat.id, "conversation", mode);
    pick("plan");
    handle.mode_seen(&chat, process, "plan");
    assert!(!handle.has_pick(&chat));
    for (left_for, stands) in [("acceptEdits", true), ("auto", false)] {
        pick("acceptEdits");
        handle.mode_seen(&chat, process, "acceptEdits");
        pick("plan");
        handle.mode_seen(&chat, process, "plan");
        assert!(handle.is_picked(&chat, "acceptEdits"));
        handle.mode_seen(&chat, process, left_for);
        assert_eq!(handle.has_pick(&chat), stands, "{left_for}");
        assert!(!handle.is_picked(&chat, "auto"));
    }
}

/// The daemon looks at the chats' modes now and then, and a mode can be picked
/// and be there while it does.
#[test]
fn an_older_mode_noted_late_does_not_drop_the_picked_one() {
    let directory = tempfile::tempdir().unwrap();
    let (handle, _writer) = Handle::at(&directory.path().join("chats.sqlite3")).unwrap();
    let chat = session(Some("conversation"));
    let process = uuid::Uuid::new_v4();
    let looks = || handle.pick_of(&chat).unwrap();
    handle.pick_mode(chat.id, "conversation", "acceptEdits");
    let before = looks();
    handle.mode_seen(&chat, process, "acceptEdits");
    handle.mode_read(&chat, process, "manual", &before);
    assert_eq!(handle.picked_mode(&chat).as_deref(), Some("acceptEdits"));

    // Left for another one, and picked again.
    let before = looks();
    handle.pick_mode(chat.id, "conversation", "acceptEdits");
    handle.mode_seen(&chat, process, "acceptEdits");
    handle.mode_read(&chat, process, "manual", &before);
    assert_eq!(handle.picked_mode(&chat).as_deref(), Some("acceptEdits"));

    // Two picked in a row: that the first one came can be noted last.
    handle.pick_mode(chat.id, "conversation", "auto");
    handle.pick_mode(chat.id, "conversation", "bypassPermissions");
    for _ in 0..2 {
        handle.picked_mode_came(&chat, process, "auto");
    }
    assert!(handle.is_picked(&chat, "bypassPermissions"));
    handle.picked_mode_came(&chat, process, "bypassPermissions");
    handle.picked_mode_came(&chat, process, "auto");
    assert_eq!(
        handle.picked_mode(&chat).as_deref(),
        Some("bypassPermissions")
    );

    // With nothing picked since, the conversation has left it.
    handle.mode_read(&chat, process, "manual", &looks());
    assert!(!handle.has_pick(&chat));
}

/// The chat can be closed right after its first message, before the daemon
/// looked at its mode again, and another one goes on with the conversation.
#[test]
fn a_mode_picked_before_the_conversation_has_its_name_is_known_to_the_next_chat() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join(FILE_NAME);
    let (handle, writer) = Handle::at(&path).unwrap();
    let chat = session(None);
    let reopened = session(Some("conversation"));
    handle.pick_mode(chat.id, &chat.id.to_string(), "acceptEdits");
    assert!(!handle.has_pick(&reopened));
    handle.conversation_named(chat.id, "conversation");
    assert!(handle.is_picked(&reopened, "acceptEdits"));
    assert!(!handle.has_pick(&chat));

    // Told again, as with each new title, it leaves a later one.
    handle.pick_mode(reopened.id, "conversation", "auto");
    handle.conversation_named(chat.id, "conversation");
    assert!(handle.is_picked(&reopened, "auto"));
    drop(writer);
    let (handle, _writer) = Handle::at(&path).unwrap();
    assert!(handle.is_picked(&reopened, "auto"));
}

/// A mode can be picked before a chat's provider has named its conversation,
/// and another one right after.
#[test]
fn a_mode_picked_before_the_conversation_has_its_name_does_not_replace_a_later_one() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join(FILE_NAME);
    let (handle, writer) = Handle::at(&path).unwrap();
    let mut chat = session(None);
    let process = uuid::Uuid::new_v4();
    handle.pick_mode(chat.id, &chat.id.to_string(), "acceptEdits");
    handle.mode_seen(&chat, process, "acceptEdits");
    chat.launch.session_id = Some("conversation".into());

    // The first one stands again where the second is refused.
    let before = handle.pick_mode(chat.id, "conversation", "auto");
    assert!(handle.is_picked(&chat, "auto"));
    handle.unpick_mode("conversation", before);
    assert_eq!(handle.picked_mode(&chat).as_deref(), Some("acceptEdits"));

    handle.pick_mode(chat.id, "conversation", "bypassPermissions");
    for _ in 0..2 {
        handle.mode_seen(&chat, process, "bypassPermissions");
        assert_eq!(
            handle.picked_mode(&chat).as_deref(),
            Some("bypassPermissions")
        );
    }

    // One still picked under the chat's ID as the name came is the later one.
    handle.pick_mode(chat.id, &chat.id.to_string(), "auto");
    handle.mode_seen(&chat, process, "auto");
    assert_eq!(handle.picked_mode(&chat).as_deref(), Some("auto"));
    handle.pick_mode(chat.id, "conversation", "bypassPermissions");
    handle.mode_seen(&chat, process, "bypassPermissions");

    // Nor does the first one come back with the next start.
    drop(writer);
    let (handle, _writer) = Handle::at(&path).unwrap();
    assert_eq!(
        handle.picked_mode(&chat).as_deref(),
        Some("bypassPermissions")
    );
    chat.launch.session_id = None;
    assert!(!handle.has_pick(&chat));
}

/// One its provider never takes doesn't stay picked, and leaves the one before.
#[test]
fn a_mode_a_chat_never_takes_falls_away() {
    let directory = tempfile::tempdir().unwrap();
    let (handle, _writer) = Handle::at(&directory.path().join("chats.sqlite3")).unwrap();
    let mut chat = session(Some("conversation"));
    let process = uuid::Uuid::new_v4();
    handle.pick_mode(chat.id, "conversation", "acceptEdits");
    handle.mode_seen(&chat, process, "acceptEdits");
    let before = handle.pick_mode(chat.id, "conversation", "auto");
    assert!(handle.is_picked(&chat, "auto"));
    assert_eq!(handle.picked_mode(&chat), None);
    // It says no.
    handle.unpick_mode("conversation", before);
    assert!(!handle.is_picked(&chat, "auto"));
    assert_eq!(handle.picked_mode(&chat).as_deref(), Some("acceptEdits"));
    // Or nothing: the first look can come before it answers.
    handle.pick_mode(chat.id, "conversation", "auto");
    handle.mode_seen(&chat, process, "acceptEdits");
    assert!(handle.is_picked(&chat, "auto"));
    handle.mode_seen(&chat, process, "acceptEdits");
    assert!(!handle.is_picked(&chat, "auto"));
    assert_eq!(handle.picked_mode(&chat).as_deref(), Some("acceptEdits"));

    // In a terminal its mode can change unseen, so it has to be seen again.
    handle.mode_unsure(&chat);
    assert_eq!(handle.picked_mode(&chat), None);
    handle.mode_seen(&chat, uuid::Uuid::new_v4(), "acceptEdits");
    assert_eq!(handle.picked_mode(&chat).as_deref(), Some("acceptEdits"));

    // A Codex thread keeps its mode, so another process says as much.
    chat.launch.provider = Provider::Codex;
    handle.pick_mode(chat.id, "conversation", "yolo");
    handle.mode_seen(&chat, process, "yolo");
    handle.mode_seen(&chat, uuid::Uuid::new_v4(), "workspaceWrite");
    assert!(!handle.has_pick(&chat));
}
