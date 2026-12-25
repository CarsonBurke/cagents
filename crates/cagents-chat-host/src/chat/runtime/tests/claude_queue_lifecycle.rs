//! Real `LocalHandle` / `Actor` lifecycle tests for Claude queued prompts:
//! sign-in recovery release (`LoginRecovered`), pre- and post-stdin-write
//! custody (`HeldPrompt::Turn`), retained disconnect/reattach, busy close
//! deferral, and autonomous background-task turns arriving in the same stdout
//! chunk as a turn's `result`.

use super::{
    Inner, LocalHandle, RetainedObserver, Update, preflight, prepare_python_provider_fixture, until,
};
use crate::{
    agent::Provider,
    chat::{Command, ItemContent, Launch, PromptMode, protocol},
    model::LaunchRecipe,
};
use std::{
    collections::BTreeMap,
    fs,
    io::Write as _,
    os::unix::{fs::PermissionsExt as _, net::UnixListener},
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

const FAKE_CLAUDE: &str = r#"#!/usr/bin/env python3
import json
import os
import socket
import sys

gate = os.environ["FAKE_CLAUDE_GATE"]
log_path = os.environ["FAKE_CLAUDE_LOG"]

def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def log_prompt(text):
    with open(log_path, "a", encoding="utf-8") as handle:
        handle.write(json.dumps(text) + "\n")
        handle.flush()

def wait_gate():
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.connect(gate)
    return sock

init_req = json.loads(sys.stdin.readline())
assert init_req["type"] == "control_request"
assert init_req["request"]["subtype"] == "initialize"
emit({
    "type": "control_response",
    "response": {
        "subtype": "success",
        "request_id": init_req["request_id"],
        "response": {
            "claude_code_version": "2.1.325",
            "commands": [{"name": "compact", "description": "Compact conversation"}],
            "models": [],
        },
    },
})
emit({
    "type": "system",
    "subtype": "init",
    "claude_code_version": "2.1.325",
    "capabilities": ["interrupt_send_now_v1"],
    "commands": [{"name": "compact", "description": "Compact conversation"}],
})

turn_count = 0
while True:
    raw = sys.stdin.readline()
    if not raw:
        break
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    if msg.get("type") == "control_request":
        subtype = msg["request"]["subtype"]
        if subtype == "get_usage":
            emit({
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": msg["request_id"],
                    "response": {"rate_limits_available": False},
                },
            })
        elif subtype == "interrupt":
            emit({
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": msg["request_id"],
                    "response": {},
                },
            })
        continue
    if msg.get("type") != "user":
        continue
    turn_count += 1
    uid = msg["uuid"]
    text = msg["message"]["content"][0]["text"]
    log_prompt(text)
    if turn_count == 1:
        sock = wait_gate()
        emit({"type": "command_lifecycle", "command_uuid": uid, "state": "started"})
        action = sock.recv(1)
        sock.close()
        if action == b"f":
            auth = "Failed to authenticate: this login reached its time limit and cannot be renewed. Run `claude auth login` to sign in again"
            emit({
                "type": "assistant",
                "uuid": f"a-{uid}",
                "error": "authentication_failed",
                "message": {
                    "id": f"a-{uid}",
                    "role": "assistant",
                    "model": "<synthetic>",
                    "content": [{"type": "text", "text": auth}],
                },
            })
            emit({
                "type": "result",
                "uuid": f"r-{uid}",
                "command_uuid": uid,
                "subtype": "success",
                "is_error": True,
                "result": auth,
            })
        elif action == b"0":
            # Pre-stdin-write crash: close stdin before sending Turn 1's result
            # so P1 can never be accepted by stdin.
            os.close(0)
            emit({
                "type": "result",
                "uuid": f"r-{uid}",
                "command_uuid": uid,
                "subtype": "success",
                "is_error": False,
            })
            sys.exit(1)
        elif action == b"1":
            # Post-stdin-write crash: emit Turn 1's result, read P1 completely
            # from stdin so queued_turn_written fires, then crash before confirming P1.
            emit({
                "type": "result",
                "uuid": f"r-{uid}",
                "command_uuid": uid,
                "subtype": "success",
                "is_error": False,
            })
            p1_raw = sys.stdin.readline()
            if p1_raw:
                p1_msg = json.loads(p1_raw)
                if p1_msg.get("type") == "user":
                    log_prompt(p1_msg["message"]["content"][0]["text"])
            sys.exit(1)
        elif action == b"a":
            # Emit Turn 1's result AND an autonomous background-task turn start
            # in a single stdout write.
            sock2 = wait_gate()
            chunk = (
                json.dumps({
                    "type": "result",
                    "uuid": f"r-{uid}",
                    "command_uuid": uid,
                    "subtype": "success",
                    "is_error": False,
                })
                + "\n"
                + json.dumps({
                    "type": "user",
                    "uuid": "tn-same-chunk",
                    "origin": {"kind": "task-notification"},
                    "message": {
                        "role": "user",
                        "content": "<task-notification><task-id>bg-1</task-id><status>completed</status><summary>Background job done</summary></task-notification>",
                    },
                })
                + "\n"
                + json.dumps({
                    "type": "system",
                    "subtype": "session_state_changed",
                    "state": "running",
                })
                + "\n"
            ).encode("utf-8")
            os.write(1, chunk)
            sock2.recv(1)
            sock2.close()
            emit({
                "type": "assistant",
                "uuid": "auto-a",
                "message": {
                    "id": "auto-a",
                    "role": "assistant",
                    "content": [{"type": "text", "text": "Autonomous reply"}],
                },
            })
            emit({
                "type": "result",
                "uuid": "auto-r",
                "subtype": "success",
                "is_error": False,
            })
        else:
            emit({
                "type": "assistant",
                "uuid": f"a-{uid}",
                "command_uuid": uid,
                "message": {
                    "id": f"a-{uid}",
                    "role": "assistant",
                    "content": [{"type": "text", "text": f"Reply to {text}"}],
                },
            })
            emit({
                "type": "result",
                "uuid": f"r-{uid}",
                "command_uuid": uid,
                "subtype": "success",
                "is_error": False,
            })
        continue

    emit({"type": "command_lifecycle", "command_uuid": uid, "state": "started"})
    emit({
        "type": "assistant",
        "uuid": f"a-{uid}",
        "command_uuid": uid,
        "message": {
            "id": f"a-{uid}",
            "role": "assistant",
            "content": [{"type": "text", "text": f"Reply to {text}"}],
        },
    })
    emit({
        "type": "result",
        "uuid": f"r-{uid}",
        "command_uuid": uid,
        "subtype": "success",
        "is_error": False,
    })
"#;

struct Fixture {
    _dir: tempfile::TempDir,
    barrier: UnixListener,
    prompts_log: PathBuf,
    handle: LocalHandle,
}

fn start_fixture(
    retained: Option<RetainedObserver>,
    notify: impl Fn(Update) + Send + Sync + 'static,
) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    prepare_python_provider_fixture(&root);
    let provider = root.join("claude");
    fs::write(&provider, FAKE_CLAUDE).unwrap();
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();
    let gate = root.join("gate.sock");
    let barrier = UnixListener::bind(&gate).unwrap();
    let prompts_log = root.join("prompts.jsonl");
    fs::write(&prompts_log, "").unwrap();
    let launch = Launch {
        provider: Provider::Claude,
        recipe: LaunchRecipe {
            program: provider.to_string_lossy().into_owned(),
            arguments: Vec::new(),
            working_directory: root.clone(),
            environment: BTreeMap::from([
                ("HOME".into(), root.to_string_lossy().into_owned()),
                (
                    "FAKE_CLAUDE_GATE".into(),
                    gate.to_string_lossy().into_owned(),
                ),
                (
                    "FAKE_CLAUDE_LOG".into(),
                    prompts_log.to_string_lossy().into_owned(),
                ),
            ]),
            unset_environment: Default::default(),
        },
        session_id: None,
        draft_model: None,
    };
    let (spec, mut adapter) = protocol::claude::create(&launch).unwrap();
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = if let Some(observer) = retained {
        LocalHandle::start_with_scope(
            spec,
            adapter,
            initial,
            store,
            None,
            None,
            None,
            Some(observer),
            Default::default(),
            move |update, _| notify(update),
        )
        .unwrap()
    } else {
        LocalHandle::start(spec, adapter, initial, store, None, notify).unwrap()
    };
    until(&handle, |snapshot| {
        snapshot.ready && snapshot.capabilities.queue
    });
    Fixture {
        _dir: dir,
        barrier,
        prompts_log,
        handle,
    }
}

fn logged_prompts(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str::<String>(line).unwrap())
        .collect()
}

fn send_prompt(handle: &LocalHandle, text: &str, mode: PromptMode) {
    handle
        .command(Command::Prompt {
            text: text.into(),
            attachments: Vec::new(),
            mode,
        })
        .unwrap();
}

#[test]
fn claude_login_recovered_stages_queue_only_without_unanswered_user_prompt() {
    // Case A: non-user turn (`/compact`) fails sign-in -> LoginRecovered
    // releases ForSignIn and stages [P1, P2] in order once each.
    let fixture = start_fixture(None, |_| {});
    fixture.handle.command(Command::Compact).unwrap();
    until(&fixture.handle, |snapshot| {
        snapshot.busy && snapshot.turn_confirmed
    });
    let (mut gate, _) = fixture.barrier.accept().unwrap();
    send_prompt(&fixture.handle, "P1", PromptMode::Queue);
    send_prompt(&fixture.handle, "P2", PromptMode::Queue);
    until(&fixture.handle, |snapshot| {
        snapshot.queued_messages.len() == 2
    });
    gate.write_all(b"f").unwrap();
    drop(gate);

    let failed = until(&fixture.handle, |snapshot| {
        !snapshot.busy && snapshot.error.is_some() && snapshot.capabilities.queue_holds
    });
    let failure = failed.error.clone().unwrap();
    fixture
        .handle
        .command(Command::ResumeAfterLogin {
            failure,
            expected: None,
        })
        .unwrap();
    let done = until(&fixture.handle, |snapshot| {
        !snapshot.busy
            && snapshot.error.is_none()
            && snapshot.queued_messages.is_empty()
            && !snapshot.capabilities.queue_holds
            && snapshot.items.iter().any(|item| {
                matches!(&item.content, ItemContent::Text { text, .. } if text == "Reply to P2")
            })
    });
    assert!(done.error.is_none());
    assert_eq!(
        logged_prompts(&fixture.prompts_log),
        ["/compact", "P1", "P2"]
    );
    fixture.handle.close().unwrap();

    // Case B: user prompt fails sign-in -> LoginRecovered clears error while
    // keeping [P1, P2] held until Turn 1 is replayed and succeeds.
    let fixture = start_fixture(None, |_| {});
    send_prompt(&fixture.handle, "Turn 1", PromptMode::Send);
    until(&fixture.handle, |snapshot| {
        snapshot.busy && snapshot.turn_confirmed
    });
    let (mut gate, _) = fixture.barrier.accept().unwrap();
    send_prompt(&fixture.handle, "P1", PromptMode::Queue);
    send_prompt(&fixture.handle, "P2", PromptMode::Queue);
    until(&fixture.handle, |snapshot| {
        snapshot.queued_messages.len() == 2
    });
    gate.write_all(b"f").unwrap();
    drop(gate);

    let failed = until(&fixture.handle, |snapshot| {
        !snapshot.busy && snapshot.error.is_some() && snapshot.capabilities.queue_holds
    });
    let failure = failed.error.clone().unwrap();
    fixture
        .handle
        .command(Command::ResumeAfterLogin {
            failure,
            expected: None,
        })
        .unwrap();
    let recovered = until(&fixture.handle, |snapshot| snapshot.error.is_none());
    assert!(!recovered.busy);
    assert!(recovered.capabilities.queue_holds);
    assert_eq!(
        recovered
            .queued_messages
            .iter()
            .map(|message| message.text.as_str())
            .collect::<Vec<_>>(),
        ["P1", "P2"]
    );
    assert_eq!(logged_prompts(&fixture.prompts_log), ["Turn 1"]);

    // Replay Turn 1 -> once it succeeds, [P1, P2] run once each in order.
    send_prompt(&fixture.handle, "Turn 1 again", PromptMode::Send);
    until(&fixture.handle, |snapshot| {
        !snapshot.busy
            && snapshot.queued_messages.is_empty()
            && !snapshot.capabilities.queue_holds
            && snapshot.items.iter().any(|item| {
                matches!(&item.content, ItemContent::Text { text, .. } if text == "Reply to P2")
            })
    });
    assert_eq!(
        logged_prompts(&fixture.prompts_log),
        ["Turn 1", "Turn 1 again", "P1", "P2"]
    );
    fixture.handle.close().unwrap();
}

#[test]
fn claude_provider_crash_pre_and_post_stdin_write_custody() {
    // Pre-stdin-write crash: uncommitted P1 item is retracted from transcript
    // and exited_recovery_queue returns [P1, P2] in order.
    let fixture = start_fixture(None, |_| {});
    send_prompt(&fixture.handle, "Turn 1", PromptMode::Send);
    until(&fixture.handle, |snapshot| {
        snapshot.busy && snapshot.turn_confirmed
    });
    let (mut gate, _) = fixture.barrier.accept().unwrap();
    send_prompt(&fixture.handle, "P1", PromptMode::Queue);
    send_prompt(&fixture.handle, "P2", PromptMode::Queue);
    until(&fixture.handle, |snapshot| {
        snapshot.queued_messages.len() == 2
    });
    gate.write_all(b"0").unwrap();
    drop(gate);

    until(&fixture.handle, |snapshot| snapshot.exited);
    fixture.handle.close().unwrap();
    let recovered: Vec<String> = fixture
        .handle
        .exited_recovery_queue()
        .unwrap()
        .iter()
        .map(|message| message.text.clone())
        .collect();
    assert_eq!(recovered, ["P1", "P2"]);
    let final_snapshot = fixture.handle.snapshot(None).unwrap();
    assert!(!final_snapshot.items.iter().any(|item| {
        matches!(
            &item.content,
            ItemContent::Text { text, .. } if text == "P1" || text == "P2"
        )
    }));
    assert_eq!(logged_prompts(&fixture.prompts_log), ["Turn 1"]);

    // Post-stdin-write crash: P1 reached stdin and queued_turn_written fired,
    // so exited_recovery_queue returns only [P2] (P1 is never sent twice).
    let fixture = start_fixture(None, |_| {});
    send_prompt(&fixture.handle, "Turn 1", PromptMode::Send);
    until(&fixture.handle, |snapshot| {
        snapshot.busy && snapshot.turn_confirmed
    });
    let (mut gate, _) = fixture.barrier.accept().unwrap();
    send_prompt(&fixture.handle, "P1", PromptMode::Queue);
    send_prompt(&fixture.handle, "P2", PromptMode::Queue);
    until(&fixture.handle, |snapshot| {
        snapshot.queued_messages.len() == 2
    });
    gate.write_all(b"1").unwrap();
    drop(gate);

    until(&fixture.handle, |snapshot| snapshot.exited);
    fixture.handle.close().unwrap();
    let recovered: Vec<String> = fixture
        .handle
        .exited_recovery_queue()
        .unwrap()
        .iter()
        .map(|message| message.text.clone())
        .collect();
    assert_eq!(recovered, ["P2"]);
    assert_eq!(logged_prompts(&fixture.prompts_log), ["Turn 1", "P1"]);
}

#[test]
fn claude_retained_helper_preserves_queue_across_disconnect_and_reattach() {
    let connected = Arc::new(AtomicBool::new(true));
    let observer_connected = connected.clone();
    let fixture = start_fixture(
        Some(RetainedObserver {
            changed: Box::new(|| {}),
            connected: Box::new(move || observer_connected.load(Ordering::Acquire)),
        }),
        |_| {},
    );
    send_prompt(&fixture.handle, "Turn 1", PromptMode::Send);
    until(&fixture.handle, |snapshot| {
        snapshot.busy && snapshot.turn_confirmed
    });
    let (mut gate, _) = fixture.barrier.accept().unwrap();
    send_prompt(&fixture.handle, "P1", PromptMode::Queue);
    send_prompt(&fixture.handle, "P2", PromptMode::Queue);
    until(&fixture.handle, |snapshot| {
        snapshot.queued_messages.len() == 2
    });

    // Daemon disconnects during Turn 1; the retained actor keeps running and
    // delivers [P1, P2] once each in order when Turn 1 finishes.
    connected.store(false, Ordering::Release);
    gate.write_all(b"s").unwrap();
    drop(gate);

    until(&fixture.handle, |snapshot| {
        !snapshot.busy
            && snapshot.queued_messages.is_empty()
            && snapshot.items.iter().any(|item| {
                matches!(&item.content, ItemContent::Text { text, .. } if text == "Reply to P2")
            })
    });
    connected.store(true, Ordering::Release);
    assert_eq!(logged_prompts(&fixture.prompts_log), ["Turn 1", "P1", "P2"]);
    fixture.handle.close().unwrap();
}

#[test]
fn claude_busy_close_during_settlement_defers_and_recovers_both_prompts() {
    let self_handle = Arc::new(OnceLock::<Weak<Inner>>::new());
    let notify_handle = self_handle.clone();
    let fixture = start_fixture(None, move |update| {
        if let Update::AttentionContext { evidence, .. } = update
            && evidence.kind == crate::notifications::Kind::Succeeded
            && let Some(inner) = notify_handle.get().and_then(Weak::upgrade)
        {
            LocalHandle(inner).request_stop();
        }
    });
    assert!(self_handle.set(Arc::downgrade(&fixture.handle.0)).is_ok());

    send_prompt(&fixture.handle, "Turn 1", PromptMode::Send);
    until(&fixture.handle, |snapshot| {
        snapshot.busy && snapshot.turn_confirmed
    });
    let (mut gate, _) = fixture.barrier.accept().unwrap();
    send_prompt(&fixture.handle, "P1", PromptMode::Queue);
    send_prompt(&fixture.handle, "P2", PromptMode::Queue);
    until(&fixture.handle, |snapshot| {
        snapshot.queued_messages.len() == 2
    });
    gate.write_all(b"s").unwrap();
    drop(gate);

    until(&fixture.handle, |snapshot| snapshot.exited);
    fixture.handle.close().unwrap();
    assert_eq!(fixture.handle.failure(), None);
    let recovered: Vec<String> = fixture
        .handle
        .exited_recovery_queue()
        .unwrap()
        .iter()
        .map(|message| message.text.clone())
        .collect();
    assert_eq!(recovered, ["P1", "P2"]);
    assert_eq!(logged_prompts(&fixture.prompts_log), ["Turn 1"]);
}

#[test]
fn claude_autonomous_turn_in_same_stdout_chunk_as_result_defers_p1_then_runs_p1_and_p2() {
    let fixture = start_fixture(None, |_| {});
    send_prompt(&fixture.handle, "Turn 1", PromptMode::Send);
    until(&fixture.handle, |snapshot| {
        snapshot.busy && snapshot.turn_confirmed
    });
    let (mut gate1, _) = fixture.barrier.accept().unwrap();
    send_prompt(&fixture.handle, "P1", PromptMode::Queue);
    send_prompt(&fixture.handle, "P2", PromptMode::Queue);
    until(&fixture.handle, |snapshot| {
        snapshot.queued_messages.len() == 2
    });
    gate1.write_all(b"a").unwrap();
    drop(gate1);

    let (mut gate2, _) = fixture.barrier.accept().unwrap();
    let mid = until(&fixture.handle, |snapshot| {
        snapshot
            .items
            .iter()
            .any(|item| matches!(&item.content, ItemContent::Delivery { .. }))
    });
    assert!(mid.busy);
    assert_eq!(
        mid.queued_messages
            .iter()
            .map(|message| message.text.as_str())
            .collect::<Vec<_>>(),
        ["P1", "P2"]
    );
    assert_eq!(logged_prompts(&fixture.prompts_log), ["Turn 1"]);

    // Let the autonomous turn finish; then P1 and P2 run once each in order.
    gate2.write_all(b"g").unwrap();
    drop(gate2);

    let done = until(&fixture.handle, |snapshot| {
        !snapshot.busy
            && snapshot.queued_messages.is_empty()
            && snapshot.items.iter().any(|item| {
                matches!(&item.content, ItemContent::Text { text, .. } if text == "Reply to P2")
            })
    });
    assert_eq!(logged_prompts(&fixture.prompts_log), ["Turn 1", "P1", "P2"]);
    let texts: Vec<&str> = done
        .items
        .iter()
        .filter_map(|item| match &item.content {
            ItemContent::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let auto_pos = texts.iter().position(|t| *t == "Autonomous reply").unwrap();
    let p1_pos = texts.iter().position(|t| *t == "P1").unwrap();
    let p2_pos = texts.iter().position(|t| *t == "P2").unwrap();
    assert!(auto_pos < p1_pos && p1_pos < p2_pos, "{texts:?}");
    fixture.handle.close().unwrap();
}
