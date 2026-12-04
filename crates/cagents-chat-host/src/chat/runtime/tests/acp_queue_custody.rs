use super::{LocalHandle, Store, Update, preflight, prepare_python_provider_fixture, until};
use crate::{
    agent::Provider,
    agent_execution::{State, Update as RunUpdate},
    chat::{
        Attachment, Command, ItemContent, Launch, PromptMode, QueueDelivery, QueuedMessage,
        protocol::{self, ExecutionContext},
    },
    model::{LaunchRecipe, RunId},
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    io::Write as _,
    os::unix::{fs::PermissionsExt, net::UnixListener},
    sync::{Arc, Mutex, OnceLock},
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
fn acp_flushes_both_queued_drafts_in_one_successor_prompt() {
    assert_successor(Successor::Accepted);
}

fn assert_successor(successor: Successor) {
    let fixture = crate::test_fixture::tempdir().unwrap();
    let root = fixture.path();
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
    let worktree = root.join("worktree");
    fs::create_dir(&worktree).unwrap();
    let attachment = root.join("notes.txt");
    fs::write(&attachment, "Notes for the queued prompt.\n").unwrap();
    let prompts = root.join("prompts.jsonl");
    let socket = root.join("gate");
    let barrier = UnixListener::bind(&socket).unwrap();
    barrier.set_nonblocking(true).unwrap();

    let launch = Launch {
        provider: Provider::Antigravity,
        recipe: LaunchRecipe {
            program: provider.to_str().unwrap().into(),
            arguments: Vec::new(),
            working_directory: worktree.clone(),
            environment: BTreeMap::from([
                ("HOME".into(), root.to_str().unwrap().into()),
                (
                    "CAGENTS_ACP_QUEUE_CUSTODY_GATE".into(),
                    socket.to_str().unwrap().into(),
                ),
                (
                    "CAGENTS_ACP_QUEUE_CUSTODY_PROMPTS".into(),
                    prompts.to_str().unwrap().into(),
                ),
            ]),
            unset_environment: Default::default(),
        },
        session_id: None,
        draft_model: None,
    };
    let (mut spec, mut adapter) = protocol::create(&launch).unwrap();
    let execution = Arc::new(ExecutionContext::capture(&worktree).unwrap());
    spec.execution = Some(execution.clone());
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let (send, receive) = crossbeam_channel::unbounded();
    let (release_settlement, settlement_released) = crossbeam_channel::bounded(1);
    let store_fault = Arc::new(OnceLock::<Arc<Mutex<Store>>>::new());
    let notify_store = store_fault.clone();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, move |update| {
        if let Update::Execution { run, update } = update {
            if matches!(&update, RunUpdate::Finished { .. }) {
                let mut store = notify_store.get().unwrap().lock().unwrap();
                match successor {
                    Successor::MovedWorktree
                    | Successor::CloseDuringSettlement
                    | Successor::Accepted => {}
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
    assert!(store_fault.set(handle.0.store.clone()).is_ok());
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

    let held = format!(
        "{FIRST_DRAFT_PREFIX}\n{}\nEnd of held input.",
        "λ".repeat(10_000)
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
    release.write_all(b"1").unwrap();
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
    if let Some(reason) = match successor {
        Successor::MovedWorktree | Successor::CloseDuringSettlement | Successor::Accepted => None,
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
    if accepted {
        assert!(final_snapshot.ready && !final_snapshot.exited);
        assert!(handle.failure().is_none());
        assert_eq!(prompts.len(), 2);
        let blocks = prompts[1]["params"]["prompt"].as_array().unwrap();
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0]["text"], expected[0].text);
        assert_eq!(blocks[1]["type"], "resource_link");
        assert_eq!(blocks[2]["text"], SECOND_DRAFT);
        assert!(final_snapshot.queued_messages.is_empty());
        assert!(recovered.is_empty());
        let [original, reply, first, second] = transcript.as_slice() else {
            panic!("expected four transcript items, got {}", transcript.len());
        };
        assert_eq!([*original, *reply, *second], [PROMPT, REPLY, SECOND_DRAFT]);
        assert!(first.starts_with(&expected[0].text));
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
        assert!(
            transcript == [PROMPT, REPLY],
            "only the first prompt was sent, but the transcript contains {} text items",
            transcript.len()
        );
        assert_eq!(final_snapshot.turn_generation, turn_generation);
        assert_eq!(final_snapshot.queued_messages, snapshot.queued_messages);
    }
}
