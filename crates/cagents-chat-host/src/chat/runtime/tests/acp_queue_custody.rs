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

#[derive(Clone, Copy)]
enum SuccessorRefusal {
    MovedWorktree,
    ReadOnlyStore,
    CloseDuringSettlement,
}

#[test]
fn a_moved_acp_worktree_preserves_completed_run_and_unsent_queue() {
    assert_successor_refusal(SuccessorRefusal::MovedWorktree);
}

#[test]
fn an_acp_projection_failure_preserves_completed_run_and_unsent_queue() {
    assert_successor_refusal(SuccessorRefusal::ReadOnlyStore);
}

#[test]
fn closing_acp_during_settlement_preserves_completed_run_and_unsent_queue() {
    assert_successor_refusal(SuccessorRefusal::CloseDuringSettlement);
}

fn assert_successor_refusal(refusal: SuccessorRefusal) {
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
            if matches!(refusal, SuccessorRefusal::ReadOnlyStore)
                && matches!(&update, RunUpdate::Finished { .. })
            {
                // The actor has stored the predecessor while holding the
                // successor. Refuse its first transcript write after staging.
                notify_store
                    .get()
                    .unwrap()
                    .lock()
                    .unwrap()
                    .read_only_for_test()
                    .unwrap();
            }
            let closing = matches!(refusal, SuccessorRefusal::CloseDuringSettlement)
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
        "Keep this follow-up verbatim.\n{}\nEnd of held input.",
        "λ".repeat(10_000)
    );
    let attachments = vec![Attachment::file(attachment)];
    handle
        .command(Command::Prompt {
            text: held.clone(),
            attachments: attachments.clone(),
            mode: PromptMode::Queue,
        })
        .unwrap();
    let snapshot = until(&handle, |snapshot| snapshot.queued_messages.len() == 1);
    assert!(
        snapshot.queued_messages[0]
            .text
            .ends_with("[Queue preview truncated]")
    );
    let expected = QueuedMessage {
        id: snapshot.queued_messages[0].id.clone(),
        text: held,
        editable: true,
        delivery: QueueDelivery::NextTurn,
        attachments,
    };
    if matches!(refusal, SuccessorRefusal::MovedWorktree) {
        fs::rename(&worktree, root.join("moved-worktree")).unwrap();
    }
    release.write_all(b"1").unwrap();
    drop(release);

    let (completed_run, completed) = receive
        .recv_timeout(crate::test_timing::EVENTUALLY)
        .unwrap();
    if matches!(refusal, SuccessorRefusal::CloseDuringSettlement) {
        handle.request_stop();
        release_settlement.send(()).unwrap();
    } else {
        // Let the refusal happen before close, which can also hold the queue.
        until(&handle, |snapshot| snapshot.exited);
    }
    handle.close().unwrap();
    assert!(handle.is_completed());
    if matches!(refusal, SuccessorRefusal::ReadOnlyStore) {
        let failure = handle.failure();
        assert!(
            failure
                .as_deref()
                .is_some_and(|error| error.contains("readonly")),
            "expected the successor projection to fail on the read-only store, got {failure:?}",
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
    assert_eq!(
        prompts.len(),
        1,
        "the local refusal must prevent the successor write"
    );
    assert_eq!(prompts[0]["params"]["prompt"][0]["text"], PROMPT);
    let exact_success = completed_run == run
        && matches!(completed,
        RunUpdate::Finished { state: State::Succeeded, ref result }
        if result.text == REPLY && result.usage.output_tokens == 5);
    let recovered = handle.exited_recovery_queue();
    let exact_queue = recovered.as_deref() == Some(std::slice::from_ref(&expected));
    assert!(
        exact_success && exact_queue,
        "expected the original run’s successful result and full queued input, got {completed:?} and {} recovery entries (exact {exact_queue})",
        recovered.as_ref().map_or(0, |queue| queue.len())
    );
    if matches!(refusal, SuccessorRefusal::CloseDuringSettlement) {
        assert_eq!(handle.failure(), None);
        let closed = handle.snapshot(None).unwrap();
        assert_eq!(closed.turn_generation, snapshot.turn_generation);
        assert_eq!(closed.queued_messages, snapshot.queued_messages);
    }
}
