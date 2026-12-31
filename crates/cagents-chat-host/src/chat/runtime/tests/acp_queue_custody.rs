use super::{
    Inner, LocalHandle, Rejection, Update, preflight, prepare_python_provider_fixture, until,
};
use crate::{
    agent::Provider,
    agent_execution::{State, Update as RunUpdate},
    chat::{
        Attachment, Command, ItemContent, Launch, PromptMode, QueueDelivery, QueuedMessage,
        Snapshot,
        protocol::{self, ExecutionContext},
    },
    model::{LaunchRecipe, RunId},
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    io::{Read as _, Write as _},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::Path,
    sync::{Arc, OnceLock, Weak},
};

const PROMPT: &str = "Record the first result";
const REPLY: &str = "The first prompt completed.";
const FIRST_DRAFT_PREFIX: &str = "Keep this follow-up verbatim.";
const SECOND_DRAFT: &str = "Keep the second follow-up too.";
const SECOND_ITEM_FAILURE: &str = "injected second queued item failure";

#[derive(Clone, Copy)]
enum Successor {
    MovedWorktree,
    ReadOnlyStore,
    CloseDuringSettlement,
    SecondItem,
    BrokenStdin {
        after_prefix: bool,
        reject_removal: bool,
    },
    Accepted,
}

#[test]
fn a_moved_acp_worktree_preserves_completed_run_and_unsent_queue() {
    assert_successor(Successor::MovedWorktree);
}

#[test]
fn an_acp_projection_failure_preserves_completed_run_and_unsent_queue() {
    assert_successor(Successor::ReadOnlyStore);
}

#[test]
fn closing_acp_during_settlement_preserves_completed_run_and_unsent_queue() {
    assert_successor(Successor::CloseDuringSettlement);
}

#[test]
fn a_second_acp_item_failure_keeps_both_drafts_out_of_the_transcript() {
    assert_successor(Successor::SecondItem);
}

#[test]
fn a_broken_acp_stdin_returns_exact_drafts_and_retracts_their_rows() {
    assert_successor(Successor::BrokenStdin {
        after_prefix: false,
        reject_removal: false,
    });
}

#[cfg(target_os = "linux")]
#[test]
fn a_partial_acp_prompt_write_returns_exact_drafts_and_retracts_their_rows() {
    assert_successor(Successor::BrokenStdin {
        after_prefix: true,
        reject_removal: false,
    });
}

#[test]
fn a_rejected_acp_row_removal_warns_and_still_returns_the_drafts() {
    assert_successor(Successor::BrokenStdin {
        after_prefix: false,
        reject_removal: true,
    });
}

#[test]
fn acp_flushes_both_queued_drafts_in_one_successor_prompt() {
    assert_successor(Successor::Accepted);
}

/// An offline agent that waits at `root`'s gate before it answers its first
/// prompt, and records the prompts it reads in full.
fn custody_launch(root: &Path, worktree: &Path) -> Launch {
    prepare_python_provider_fixture(root);
    let provider = root.join("agy");
    fs::write(
        &provider,
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/fixtures/acp-queue-custody.py"
        )),
    )
    .unwrap();
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();
    let variable = |name: &str, path: &Path| -> (String, String) {
        (name.into(), path.to_str().unwrap().into())
    };
    Launch {
        provider: Provider::Antigravity,
        recipe: LaunchRecipe {
            program: provider.to_str().unwrap().into(),
            arguments: Vec::new(),
            working_directory: worktree.to_owned(),
            environment: BTreeMap::from([
                variable("HOME", root),
                variable("CAGENTS_ACP_QUEUE_CUSTODY_GATE", &root.join("gate")),
                variable(
                    "CAGENTS_ACP_QUEUE_CUSTODY_PROMPTS",
                    &root.join("prompts.jsonl"),
                ),
            ]),
            unset_environment: Default::default(),
        },
        session_id: None,
        draft_model: None,
    }
}

fn assert_successor(successor: Successor) {
    let reject_removal = matches!(
        successor,
        Successor::BrokenStdin {
            reject_removal: true,
            ..
        }
    );
    let fixture = crate::test_fixture::tempdir().unwrap();
    let root = fixture.path();
    let worktree = root.join("worktree");
    fs::create_dir(&worktree).unwrap();
    let attachment = root.join("notes.txt");
    fs::write(&attachment, "Notes for the queued prompt.\n").unwrap();
    let prompts = root.join("prompts.jsonl");
    let socket = root.join("gate");
    let barrier = UnixListener::bind(&socket).unwrap();
    barrier.set_nonblocking(true).unwrap();

    let launch = custody_launch(root, &worktree);
    let (mut spec, mut adapter) = protocol::create(&launch).unwrap();
    let execution = Arc::new(ExecutionContext::capture(&worktree).unwrap());
    spec.execution = Some(execution.clone());
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let transcript_db = store.directory().join("transcript.sqlite");
    let (send, receive) = crossbeam_channel::unbounded();
    let (release_settlement, settlement_released) = crossbeam_channel::bounded(1);
    let (sample, samples) = crossbeam_channel::unbounded();
    let self_handle = Arc::new(OnceLock::<Weak<Inner>>::new());
    let notify_handle = self_handle.clone();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, move |update| {
        // Activity is still published if close wins before prompt admission.
        if matches!(update, Update::FailureChanged | Update::Activity { .. })
            && let Some(inner) = notify_handle.get().and_then(Weak::upgrade)
        {
            let snapshot = LocalHandle(inner).snapshot(None).unwrap();
            let _ = sample.send(snapshot);
        }
        if let Update::Execution { run, update } = update {
            if matches!(&update, RunUpdate::Finished { .. }) {
                let inner = notify_handle.get().unwrap().upgrade().unwrap();
                let mut store = inner.store.lock().unwrap();
                // Commits what the store gathered, which gives this thread's
                // own connection the write lock.
                store.reader().unwrap();
                match successor {
                    Successor::BrokenStdin {
                        reject_removal: true,
                        ..
                    } => {
                        let db =
                            rusqlite::Connection::open(store.directory().join("transcript.sqlite"))
                                .unwrap();
                        db.execute_batch(&format!(
                            "CREATE TRIGGER reject_draft_removal BEFORE DELETE ON items
                             WHEN OLD.len0={}
                             BEGIN SELECT RAISE(ABORT, 'injected draft removal failure'); END;",
                            SECOND_DRAFT.len(),
                        ))
                        .unwrap();
                    }
                    Successor::MovedWorktree
                    | Successor::CloseDuringSettlement
                    | Successor::BrokenStdin { .. } => {}
                    Successor::Accepted => {
                        // An earlier error edge could call a snapshot reader
                        // between committing the rows and applying TurnStarted.
                        store.defer_text_warning_for_test("injected queued turn cache warning");
                    }
                    Successor::ReadOnlyStore => store.read_only_for_test().unwrap(),
                    Successor::SecondItem => {
                        let db =
                            rusqlite::Connection::open(store.directory().join("transcript.sqlite"))
                                .unwrap();
                        // The second insert must see the first item's body on
                        // the writer, whether or not readers can see it yet.
                        db.execute_batch(&format!(
                            "CREATE TRIGGER reject_second_draft BEFORE INSERT ON items
                             WHEN NEW.len0={} BEGIN
                               SELECT CASE WHEN EXISTS (
                                 SELECT 1 FROM chunks WHERE field=0 AND position=0
                                 AND substr(CAST(data AS TEXT),1,{})='{FIRST_DRAFT_PREFIX}'
                               ) THEN RAISE(ABORT, '{SECOND_ITEM_FAILURE}')
                                 ELSE RAISE(ABORT, 'first queued item never written') END;
                             END;",
                            SECOND_DRAFT.len(),
                            FIRST_DRAFT_PREFIX.len(),
                        ))
                        .unwrap();
                    }
                }
            }
            let closing = matches!(successor, Successor::CloseDuringSettlement)
                && matches!(&update, RunUpdate::Finished { .. });
            let _ = send.send((run, update));
            if closing {
                // Hold the actor inside predecessor delivery, before it can
                // consider the queued successor or return to poll.
                settlement_released
                    .recv_timeout(crate::test_timing::EVENTUALLY)
                    .unwrap();
            }
        }
    })
    .unwrap();
    assert!(self_handle.set(Arc::downgrade(&handle.0)).is_ok());
    execution.installed();
    until(&handle, |snapshot| snapshot.ready);

    let run = RunId::new();
    handle
        .command_for_run(
            run,
            Command::Prompt {
                text: PROMPT.into(),
                attachments: Vec::new(),
                mode: PromptMode::Send,
            },
        )
        .unwrap();
    let (started, update) = receive
        .recv_timeout(crate::test_timing::EVENTUALLY)
        .unwrap();
    assert_eq!(started, run);
    assert!(matches!(update, RunUpdate::Started { .. }));
    // The peer connects to the gate before emitting the answer. It cannot
    // send the successful terminal reply until this test opens the gate.
    until(&handle, |snapshot| {
        snapshot.busy
            && snapshot.items.iter().any(
                |item| matches!(&item.content, ItemContent::Text { text, .. } if text == REPLY),
            )
    });
    let (mut release, _) = barrier.accept().unwrap();

    let draft_characters = match successor {
        Successor::BrokenStdin {
            after_prefix: true, ..
        } => 48 * 1024,
        _ => 10_000,
    };
    let held = format!(
        "{FIRST_DRAFT_PREFIX}\n{}\nEnd of held input.",
        "λ".repeat(draft_characters)
    );
    let drafts = [
        (held, vec![Attachment::file(attachment)]),
        (SECOND_DRAFT.into(), Vec::new()),
    ];
    for (text, attachments) in &drafts {
        handle
            .command(Command::Prompt {
                text: text.clone(),
                attachments: attachments.clone(),
                mode: PromptMode::Queue,
            })
            .unwrap();
    }
    let snapshot = until(&handle, |snapshot| {
        snapshot.queued_messages.len() == drafts.len()
    });
    let turn_generation = snapshot.turn_generation;
    assert!(
        snapshot.queued_messages[0]
            .text
            .ends_with("[Queue preview truncated]")
    );
    let expected: Vec<_> = drafts
        .into_iter()
        .zip(&snapshot.queued_messages)
        .map(|((text, attachments), preview)| QueuedMessage {
            id: preview.id.clone(),
            text,
            editable: true,
            delivery: QueueDelivery::NextTurn,
            attachments,
        })
        .collect();
    if matches!(successor, Successor::MovedWorktree) {
        fs::rename(&worktree, root.join("moved-worktree")).unwrap();
    }
    let release_byte = match successor {
        Successor::BrokenStdin {
            after_prefix: true, ..
        } => b"p",
        Successor::BrokenStdin {
            after_prefix: false,
            ..
        } => b"0",
        _ => b"1",
    };
    release.write_all(release_byte).unwrap();
    drop(release);

    let (completed_run, completed) = receive
        .recv_timeout(crate::test_timing::EVENTUALLY)
        .unwrap();
    let closing = matches!(successor, Successor::CloseDuringSettlement);
    if closing {
        handle.request_stop();
        release_settlement.send(()).unwrap();
    }
    let accepted = matches!(successor, Successor::Accepted);
    let final_snapshot = if accepted {
        until(&handle, |snapshot| {
            snapshot.turn_generation > turn_generation && !snapshot.busy
        })
    } else {
        // Let a refusal happen before close, which can also hold the queue.
        until(&handle, |snapshot| snapshot.exited)
    };
    handle.close().unwrap();
    assert!(handle.is_completed());
    let broken_stdin = matches!(successor, Successor::BrokenStdin { .. });
    if broken_stdin || matches!(successor, Successor::SecondItem) {
        let db = rusqlite::Connection::open_with_flags(
            &transcript_db,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        )
        .unwrap();
        let rows: u64 = db
            .query_row("SELECT count(*) FROM items", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            rows,
            // The held draft's file is an item of its own.
            if reject_removal { 5 } else { 2 },
            "the retraction must delete every undelivered row or leave the transaction intact"
        );
        // An untouched savepoint can hide its rows from this connection
        // while still holding the writer lock on the retained Store.
        db.execute_batch("BEGIN IMMEDIATE; ROLLBACK").unwrap();
    }
    if let Some(reason) = match successor {
        Successor::MovedWorktree
        | Successor::CloseDuringSettlement
        | Successor::BrokenStdin { .. }
        | Successor::Accepted => None,
        Successor::ReadOnlyStore => Some("readonly"),
        Successor::SecondItem => Some(SECOND_ITEM_FAILURE),
    } {
        let failure = handle.failure();
        assert!(
            failure
                .as_deref()
                .is_some_and(|error| error.contains(reason)),
            "expected the successor projection to fail with {reason:?}, got {failure:?}",
        );
    }
    if broken_stdin {
        let failure = handle.failure();
        // Exit readiness can arrive before the poll pass sees the broken pipe.
        assert!(
            failure.as_deref().is_some_and(|error| {
                error.contains("Provider stdin:")
                    || error.contains("Provider exited before accepting queued input")
            }),
            "expected an incomplete send, got {failure:?}",
        );
    }
    assert!(
        receive.try_iter().next().is_none(),
        "the tracked run settled twice"
    );
    let prompts: Vec<Value> = fs::read_to_string(prompts)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(prompts[0]["params"]["prompt"][0]["text"], PROMPT);
    assert_eq!(completed_run, run);
    assert!(
        matches!(completed,
        RunUpdate::Finished { state: State::Succeeded, ref result }
        if result.text == REPLY && result.usage.output_tokens == 5),
        "the predecessor must finish successfully: {completed:?}"
    );
    if closing {
        assert_eq!(handle.failure(), None);
    }
    let transcript: Vec<_> = final_snapshot
        .items
        .iter()
        .filter_map(|item| match &item.content {
            ItemContent::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let recovered = handle.exited_recovery_queue().unwrap();
    let projected = accepted || broken_stdin;
    if projected {
        assert!(final_snapshot.queued_messages.is_empty());
        assert_eq!(final_snapshot.turn_generation, turn_generation + 1);
        let mut observed = false;
        for sample in samples.try_iter().filter(|sample| {
            sample.items.iter().any(|item| {
                matches!(&item.content, ItemContent::Text { text, .. } if text == SECOND_DRAFT)
            })
        }) {
            observed = true;
            assert_eq!(sample.turn_generation, turn_generation + 1);
            assert!(sample.queued_messages.is_empty());
        }
        assert!(observed, "a reader should observe the successor projection");
    }
    if accepted || reject_removal {
        let [original, reply, first, second] = transcript.as_slice() else {
            panic!("expected four transcript items, got {}", transcript.len());
        };
        assert_eq!([*original, *reply, *second], [PROMPT, REPLY, SECOND_DRAFT]);
        assert!(first.starts_with(&expected[0].text));
        assert!(
            final_snapshot.items.iter().any(|item| item
                .content
                .attached_file()
                .is_some_and(|path| path.ends_with("/notes.txt"))),
            "the held draft's file shows as the file"
        );
    }
    if accepted {
        assert!(final_snapshot.ready && !final_snapshot.exited);
        assert!(handle.failure().is_none());
        assert_eq!(prompts.len(), 2);
        let blocks = prompts[1]["params"]["prompt"].as_array().unwrap();
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0]["text"], expected[0].text);
        assert_eq!(blocks[1]["type"], "resource_link");
        assert_eq!(blocks[2]["text"], format!("\n\n{SECOND_DRAFT}"));
        assert!(recovered.is_empty());
    } else {
        assert_eq!(
            prompts.len(),
            1,
            "the refusal must prevent the successor write"
        );
        assert!(
            recovered.as_ref() == expected.as_slice(),
            "exact queued input must be recoverable"
        );
        if reject_removal {
            let error = final_snapshot.error.as_deref().unwrap();
            let (warning, cause) = error.split_once("\n\n").unwrap();
            assert_eq!(
                warning,
                "The transcript may still show queued messages that did not reach the agent."
            );
            assert!(cause.starts_with(&handle.failure().unwrap()));
        } else {
            assert_eq!(transcript, [PROMPT, REPLY]);
        }
        if !projected {
            assert_eq!(final_snapshot.turn_generation, turn_generation);
            assert_eq!(final_snapshot.queued_messages, snapshot.queued_messages);
        }
    }
}

/// Where the agent stops taking the prompt a person sends, by its frame.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Lost {
    Before,
    #[cfg(target_os = "linux")]
    Inside,
    After,
}

/// The ways a person starts a turn with drafts a stopped turn left queued.
#[derive(Clone, Copy, Debug)]
enum ManualSend {
    QueuedNow,
    OneQueued,
    NewPrompt,
}

#[test]
fn acp_drafts_sent_by_hand_come_back_when_the_agent_reads_none_of_them() {
    for send in [
        ManualSend::QueuedNow,
        ManualSend::OneQueued,
        ManualSend::NewPrompt,
    ] {
        assert_manual_send(send, Lost::Before);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn acp_drafts_sent_by_hand_come_back_when_the_agent_reads_part_of_them() {
    for send in [
        ManualSend::QueuedNow,
        ManualSend::OneQueued,
        ManualSend::NewPrompt,
    ] {
        assert_manual_send(send, Lost::Inside);
    }
}

#[test]
fn acp_drafts_sent_by_hand_never_come_back_once_the_agent_has_them() {
    for send in [
        ManualSend::QueuedNow,
        ManualSend::OneQueued,
        ManualSend::NewPrompt,
    ] {
        assert_manual_send(send, Lost::After);
    }
}

#[test]
fn acp_drafts_steered_into_a_closed_agent_come_back() {
    assert_steer_recovered(Lost::Before);
}

#[cfg(target_os = "linux")]
#[test]
fn acp_drafts_come_back_when_a_response_begins_inside_their_steer() {
    assert_steer_recovered(Lost::Inside);
}

/// An agent holding its first turn at the gate with two drafts queued.
struct HeldTurn {
    handle: LocalHandle,
    gate: UnixStream,
    drafts: Vec<QueuedMessage>,
    fixture: tempfile::TempDir,
}

impl HeldTurn {
    fn start(draft_characters: usize) -> Self {
        let fixture = crate::test_fixture::tempdir().unwrap();
        let root = fixture.path();
        let worktree = root.join("worktree");
        fs::create_dir(&worktree).unwrap();
        let attachment = root.join("notes.txt");
        fs::write(&attachment, "Notes for the queued prompt.\n").unwrap();
        let barrier = UnixListener::bind(root.join("gate")).unwrap();
        barrier.set_nonblocking(true).unwrap();
        let (mut spec, mut adapter) = protocol::create(&custody_launch(root, &worktree)).unwrap();
        let execution = Arc::new(ExecutionContext::capture(&worktree).unwrap());
        spec.execution = Some(execution.clone());
        let mut initial = adapter.initialize().unwrap();
        let store = preflight(&spec, &mut initial).unwrap();
        let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
        execution.installed();
        until(&handle, |snapshot| snapshot.ready);
        prompt(&handle, PROMPT, Vec::new(), PromptMode::Send);
        until(&handle, |snapshot| transcript(snapshot).contains(&REPLY));
        let (gate, _) = barrier.accept().unwrap();
        gate.set_nonblocking(false).unwrap();
        gate.set_read_timeout(Some(crate::test_timing::EVENTUALLY))
            .unwrap();
        let body = "λ".repeat(draft_characters);
        let drafts = [
            (
                format!("{FIRST_DRAFT_PREFIX}\n{body}"),
                vec![Attachment::file(attachment)],
            ),
            (format!("{SECOND_DRAFT}\n{body}"), Vec::new()),
        ];
        for (text, attachments) in &drafts {
            prompt(&handle, text, attachments.clone(), PromptMode::Queue);
        }
        let snapshot = until(&handle, |snapshot| {
            snapshot.queued_messages.len() == drafts.len()
        });
        let drafts = drafts
            .into_iter()
            .zip(&snapshot.queued_messages)
            .map(|((text, attachments), preview)| QueuedMessage {
                id: preview.id.clone(),
                text,
                editable: true,
                delivery: QueueDelivery::NextTurn,
                attachments,
            })
            .collect();
        Self {
            handle,
            gate,
            drafts,
            fixture,
        }
    }

    /// The text of each prompt the agent read in full.
    fn prompts(&self) -> Vec<Vec<String>> {
        fs::read_to_string(self.fixture.path().join("prompts.jsonl"))
            .unwrap()
            .lines()
            .map(|line| {
                let request: Value = serde_json::from_str(line).unwrap();
                request["params"]["prompt"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|block| block["text"].as_str().map(str::to_owned))
                    .collect()
            })
            .collect()
    }
}

fn prompt(handle: &LocalHandle, text: &str, attachments: Vec<Attachment>, mode: PromptMode) {
    handle
        .command(Command::Prompt {
            text: text.into(),
            attachments,
            mode,
        })
        .unwrap();
}

fn transcript(snapshot: &Snapshot) -> Vec<&str> {
    snapshot
        .items
        .iter()
        .filter_map(|item| match &item.content {
            ItemContent::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// Above what the pipe and the agent's one read of it can take, or little.
fn draft_characters(lost: Lost) -> usize {
    match lost {
        #[cfg(target_os = "linux")]
        Lost::Inside => 48 * 1024,
        Lost::Before | Lost::After => 16,
    }
}

fn assert_manual_send(send: ManualSend, lost: Lost) {
    const NEW_PROMPT: &str = "Then this new message.";
    let mut turn = HeldTurn::start(draft_characters(lost));
    turn.gate
        .write_all(match lost {
            Lost::Before => b"b",
            #[cfg(target_os = "linux")]
            Lost::Inside => b"i",
            Lost::After => b"a",
        })
        .unwrap();
    let parked = until(&turn.handle, |snapshot| !snapshot.busy);
    assert_eq!(parked.queued_messages.len(), 2, "{send:?} {lost:?}");
    let texts = |messages: &[QueuedMessage]| -> Vec<String> {
        messages
            .iter()
            .map(|message| message.text.clone())
            .collect()
    };
    let mut sent = turn.drafts.clone();
    let mut left = Vec::new();
    let submitted = match send {
        ManualSend::QueuedNow => turn.handle.try_command(Command::SendQueuedNow),
        ManualSend::OneQueued => {
            left.push(sent.remove(0));
            turn.handle.try_command(Command::StartQueued {
                id: sent[0].id.clone(),
            })
        }
        ManualSend::NewPrompt => turn.handle.try_command(Command::Prompt {
            text: NEW_PROMPT.into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        }),
    };
    if lost == Lost::After {
        submitted.unwrap();
    } else {
        assert!(
            matches!(submitted, Err(Rejection::Unacknowledged(_))),
            "{send:?} {lost:?}: {submitted:?}"
        );
    }
    // An agent that has read its prompt can have closed the gate already.
    let _ = turn.gate.shutdown(std::net::Shutdown::Both);
    let handle = &turn.handle;
    let exited = until(handle, |snapshot| snapshot.exited);
    handle.close().unwrap();
    assert!(handle.is_completed());

    let recovered = handle.exited_recovery_queue().unwrap();
    let mut sent_texts = texts(&sent);
    if matches!(send, ManualSend::NewPrompt) {
        sent_texts.push(NEW_PROMPT.into());
    }
    let shown = transcript(&exited);
    assert_eq!(shown[..2], [PROMPT, REPLY]);
    if lost == Lost::After {
        // The agent has them: only what was not sent is left to send.
        assert_eq!(recovered.as_ref(), left.as_slice(), "{send:?}");
        assert_eq!(shown[2..], sent_texts, "{send:?}");
        for text in &mut sent_texts[1..] {
            text.insert_str(0, "\n\n");
        }
        assert_eq!(turn.prompts(), [vec![PROMPT.to_owned()], sent_texts]);
        return;
    }
    assert_eq!(shown.len(), 2, "{send:?} {lost:?}: undelivered rows stayed");
    assert_eq!(turn.prompts(), [[PROMPT]], "{send:?} {lost:?}");
    if matches!(send, ManualSend::NewPrompt) {
        let new = recovered.last().unwrap();
        assert_eq!(new.text, NEW_PROMPT);
        assert_eq!(new.delivery, QueueDelivery::NextTurn);
        sent.push(new.clone());
    }
    sent.append(&mut left);
    // Drafts can be large, so a failure names the case alone.
    assert!(
        recovered.as_ref() == sent.as_slice(),
        "{send:?} {lost:?}: exact input must come back once"
    );
}

fn assert_steer_recovered(lost: Lost) {
    let mut turn = HeldTurn::start(draft_characters(lost));
    let inside = lost != Lost::Before;
    turn.gate
        .write_all(if inside { b"t" } else { b"s" })
        .unwrap();
    turn.gate.read_exact(&mut [0]).unwrap();
    let handle = turn.handle.clone();
    let submitted = std::thread::spawn(move || handle.try_command(Command::SendQueuedNow));
    if inside {
        let snapshot = until(&turn.handle, |snapshot| {
            transcript(snapshot).contains(&"Another response began.")
        });
        assert_eq!(snapshot.queued_messages.len(), 2);
        assert_eq!(transcript(&snapshot).len(), 3);
        assert!(
            !submitted.is_finished(),
            "a partially written steer must not acknowledge before flushing"
        );
        turn.gate.shutdown(std::net::Shutdown::Both).unwrap();
        assert!(matches!(
            submitted.join().unwrap(),
            Err(Rejection::Unacknowledged(_))
        ));
    } else {
        assert!(matches!(
            submitted.join().unwrap(),
            Err(Rejection::Unacknowledged(_))
        ));
        turn.gate.shutdown(std::net::Shutdown::Both).unwrap();
    }
    let exited = until(&turn.handle, |snapshot| snapshot.exited);
    turn.handle.close().unwrap();
    assert_eq!(transcript(&exited).len(), if inside { 3 } else { 2 });
    assert_eq!(turn.prompts(), [[PROMPT]]);
    let recovered = turn.handle.exited_recovery_queue().unwrap();
    assert!(
        recovered.as_ref() == turn.drafts.as_slice(),
        "exact input must come back once"
    );
}
