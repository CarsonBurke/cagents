//! Real `LocalHandle` / `Actor` WebSocket lifecycle tests for Codex locally
//! buffered queued prompts: sign-in recovery (`LoginRecovered`) with reader
//! Stop precedence, crash-safe pre- and post-flush WebSocket custody
//! (`HeldPrompt::Turn`), and busy close deferral during turn settlement.

use super::{Inner, LocalHandle, Update, preflight, until};
use crate::{
    agent::Provider,
    chat::{Command, ItemContent, Launch, PromptMode, protocol},
    model::LaunchRecipe,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    net::Shutdown,
    sync::{Arc, Mutex, OnceLock, Weak},
    thread,
    time::Duration,
};
use tungstenite::Message;

#[derive(Clone, Copy)]
enum Turn1Behavior {
    AuthFail,
    PreFlushDrop,
    PostFlushCrash,
    CompleteNormally,
}

struct CodexWsFixture {
    _dir: tempfile::TempDir,
    handle: LocalHandle,
    prompts: Arc<Mutex<Vec<String>>>,
    turn1_started: crossbeam_channel::Receiver<()>,
    release_turn1: crossbeam_channel::Sender<()>,
    finish_server: crossbeam_channel::Sender<()>,
    server: Option<thread::JoinHandle<()>>,
}

impl CodexWsFixture {
    fn prompts(&self) -> Vec<String> {
        self.prompts.lock().unwrap().clone()
    }

    fn shutdown(mut self) {
        let _ = self.finish_server.try_send(());
        let _ = self.handle.close();
        if let Some(server) = self.server.take() {
            server.join().unwrap();
        }
    }
}

fn send_json(
    socket: &mut tungstenite::WebSocket<std::os::unix::net::UnixStream>,
    value: Value,
) -> bool {
    socket.send(Message::Text(value.to_string().into())).is_ok()
}

fn start_fixture(
    behavior: Turn1Behavior,
    notify: impl Fn(Update) + Send + Sync + 'static,
) -> CodexWsFixture {
    let dir = crate::test_fixture::tempdir().unwrap();
    let socket_path = dir.path().join("codex.sock");
    let listener = crate::descriptor::bind(&socket_path).unwrap();
    let codex_home = dir.path().to_str().unwrap().to_owned();
    let prompts = Arc::new(Mutex::new(Vec::<String>::new()));
    let server_prompts = prompts.clone();
    let (started_tx, started_rx) = crossbeam_channel::bounded(1);
    let (release_tx, release_rx) = crossbeam_channel::bounded(1);
    let (finish_tx, finish_rx) = crossbeam_channel::bounded(1);

    let server = thread::spawn(move || {
        let (stream, _) = crate::descriptor::accept(&listener).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut socket = tungstenite::accept(stream).unwrap();
        let mut turn_number = 0usize;
        while let Ok(message) = socket.read() {
            if message.is_close() {
                break;
            }
            let Message::Text(text) = message else {
                continue;
            };
            let frame: Value = serde_json::from_str(&text).unwrap();
            let Some(id) = frame.get("id").cloned() else {
                continue;
            };
            let method = frame["method"].as_str().unwrap_or_default();
            match method {
                "initialize" => {
                    if !send_json(
                        &mut socket,
                        json!({
                            "id": id,
                            "result": {
                                "userAgent": "codex-queue-fixture/0.159.3",
                                "codexHome": codex_home,
                            }
                        }),
                    ) {
                        break;
                    }
                }
                "config/read" => {
                    if !send_json(
                        &mut socket,
                        json!({ "id": id, "result": { "config": {}, "layers": [] } }),
                    ) {
                        break;
                    }
                }
                "thread/start" => {
                    if !send_json(
                        &mut socket,
                        json!({
                            "id": id,
                            "result": {
                                "thread": {
                                    "id": "thread-queue",
                                    "canAcceptDirectInput": true,
                                    "status": { "type": "idle" },
                                },
                                "model": "fixture-model",
                                "initialTurnsPage": { "data": [], "nextCursor": null },
                            }
                        }),
                    ) {
                        break;
                    }
                }
                "account/read" => {
                    if !send_json(
                        &mut socket,
                        json!({
                            "id": id,
                            "result": {
                                "account": {
                                    "type": "chatgpt",
                                    "email": "fixture@example.test",
                                },
                                "requiresOpenaiAuth": false,
                            }
                        }),
                    ) {
                        break;
                    }
                }
                "account/rateLimits/read" => {
                    if !send_json(
                        &mut socket,
                        json!({ "id": id, "result": { "rateLimits": null } }),
                    ) {
                        break;
                    }
                }
                "thread/goal/get" => {
                    if !send_json(&mut socket, json!({ "id": id, "result": { "goal": null } })) {
                        break;
                    }
                }
                "thread/prediction/request" | "turn/interrupt" => {
                    if !send_json(&mut socket, json!({ "id": id, "result": {} })) {
                        break;
                    }
                }
                "model/list"
                | "skills/list"
                | "thread/list"
                | "thread/turns/list"
                | "thread/backgroundTerminals/list"
                | "thread/queue/list" => {
                    if !send_json(
                        &mut socket,
                        json!({ "id": id, "result": { "data": [], "nextCursor": null } }),
                    ) {
                        break;
                    }
                }
                "turn/start" => {
                    turn_number += 1;
                    let turn_id = format!("turn-{turn_number}");
                    let prompt_text = frame["params"]["input"]
                        .as_array()
                        .and_then(|parts| parts.first())
                        .and_then(|part| part["text"].as_str())
                        .unwrap_or_default()
                        .to_owned();
                    server_prompts.lock().unwrap().push(prompt_text.clone());

                    if turn_number == 2 && matches!(behavior, Turn1Behavior::PostFlushCrash) {
                        // P1 was completely flushed and read from the WebSocket;
                        // crash immediately before replying or confirming P1.
                        break;
                    }

                    let turn_in_progress = json!({
                        "id": turn_id,
                        "status": "inProgress",
                        "items": [],
                    });
                    if !send_json(
                        &mut socket,
                        json!({ "id": id, "result": { "turn": turn_in_progress } }),
                    ) {
                        break;
                    }
                    if !send_json(
                        &mut socket,
                        json!({
                            "method": "turn/started",
                            "params": {
                                "threadId": "thread-queue",
                                "turn": turn_in_progress,
                            }
                        }),
                    ) {
                        break;
                    }

                    if turn_number == 1 {
                        let _ = started_tx.send(());
                        if release_rx.recv_timeout(Duration::from_secs(10)).is_err() {
                            break;
                        }
                        match behavior {
                            Turn1Behavior::AuthFail => {
                                let _ = send_json(
                                    &mut socket,
                                    json!({
                                        "method": "turn/completed",
                                        "params": {
                                            "threadId": "thread-queue",
                                            "turn": {
                                                "id": turn_id,
                                                "status": "failed",
                                                "items": [],
                                                "error": {
                                                    "message": "Your access token could not be refreshed because your refresh token has expired.",
                                                    "codexErrorInfo": "unauthorized",
                                                }
                                            }
                                        }
                                    }),
                                );
                                let _ = send_json(
                                    &mut socket,
                                    json!({
                                        "method": "thread/status/changed",
                                        "params": {
                                            "threadId": "thread-queue",
                                            "status": { "type": "idle" },
                                        }
                                    }),
                                );
                                continue;
                            }
                            Turn1Behavior::PreFlushDrop => {
                                // Shut down the server's read half BEFORE sending
                                // turn/completed so any client write of P1 fails
                                // deterministically with EPIPE before flush completes.
                                let _ = socket.get_ref().shutdown(Shutdown::Read);
                                let _ = send_json(
                                    &mut socket,
                                    json!({
                                        "method": "turn/completed",
                                        "params": {
                                            "threadId": "thread-queue",
                                            "turn": {
                                                "id": turn_id,
                                                "status": "completed",
                                                "items": [],
                                            }
                                        }
                                    }),
                                );
                                let _ = send_json(
                                    &mut socket,
                                    json!({
                                        "method": "thread/status/changed",
                                        "params": {
                                            "threadId": "thread-queue",
                                            "status": { "type": "idle" },
                                        }
                                    }),
                                );
                                let _ = finish_rx.recv_timeout(Duration::from_secs(10));
                                break;
                            }
                            Turn1Behavior::PostFlushCrash | Turn1Behavior::CompleteNormally => {}
                        }
                    }

                    let reply_item = json!({
                        "type": "agentMessage",
                        "id": format!("reply-{turn_number}"),
                        "text": format!("Reply to {prompt_text}"),
                        "phase": "final_answer",
                    });
                    if !send_json(
                        &mut socket,
                        json!({
                            "method": "item/completed",
                            "params": {
                                "threadId": "thread-queue",
                                "turnId": turn_id,
                                "item": reply_item,
                            }
                        }),
                    ) {
                        break;
                    }
                    if !send_json(
                        &mut socket,
                        json!({
                            "method": "turn/completed",
                            "params": {
                                "threadId": "thread-queue",
                                "turn": {
                                    "id": turn_id,
                                    "status": "completed",
                                    "items": [],
                                }
                            }
                        }),
                    ) {
                        break;
                    }
                    if !send_json(
                        &mut socket,
                        json!({
                            "method": "thread/status/changed",
                            "params": {
                                "threadId": "thread-queue",
                                "status": { "type": "idle" },
                            }
                        }),
                    ) {
                        break;
                    }
                }
                other => panic!("unexpected Codex request {other}"),
            }
        }
    });

    let launch = Launch {
        provider: Provider::Codex,
        session_id: None,
        recipe: LaunchRecipe {
            program: "/nonexistent/codex".into(),
            arguments: vec!["--sock".into(), socket_path.to_string_lossy().into_owned()],
            working_directory: dir.path().into(),
            environment: BTreeMap::from([(
                "CODEX_HOME".into(),
                dir.path().to_str().unwrap().into(),
            )]),
            unset_environment: Default::default(),
        },
        draft_model: None,
    };
    let (spec, mut adapter) = protocol::codex::create(&launch).unwrap();
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, notify).unwrap();
    until(&handle, |snapshot| {
        snapshot.ready && snapshot.capabilities.queue
    });
    CodexWsFixture {
        _dir: dir,
        handle,
        prompts,
        turn1_started: started_rx,
        release_turn1: release_tx,
        finish_server: finish_tx,
        server: Some(server),
    }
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
fn codex_login_recovered_stages_queue_once_and_respects_reader_stop() {
    // Case A: Turn 1 fails with unauthorized while [P1, P2] are queued ->
    // ResumeAfterLogin -> LoginRecovered releases ForSignIn and runs [P1, P2]
    // once each in order over the WebSocket.
    let fixture = start_fixture(Turn1Behavior::AuthFail, |_| {});
    send_prompt(&fixture.handle, "Turn 1", PromptMode::Send);
    fixture
        .turn1_started
        .recv_timeout(Duration::from_secs(10))
        .unwrap();
    until(&fixture.handle, |snapshot| {
        snapshot.busy && snapshot.turn_confirmed
    });
    send_prompt(&fixture.handle, "P1", PromptMode::Queue);
    send_prompt(&fixture.handle, "P2", PromptMode::Queue);
    until(&fixture.handle, |snapshot| {
        snapshot.queued_messages.len() == 2
    });
    fixture.release_turn1.send(()).unwrap();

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
    assert_eq!(fixture.prompts(), ["Turn 1", "P1", "P2"]);
    fixture.shutdown();

    // Case B: Reader Stop before Turn 1 finishes with unauthorized puts the
    // queue in ForReader, which outranks ForSignIn so ResumeAfterLogin clears
    // the sign-in error without releasing [P1, P2].
    let fixture = start_fixture(Turn1Behavior::AuthFail, |_| {});
    send_prompt(&fixture.handle, "Turn 1", PromptMode::Send);
    fixture
        .turn1_started
        .recv_timeout(Duration::from_secs(10))
        .unwrap();
    until(&fixture.handle, |snapshot| {
        snapshot.busy && snapshot.turn_confirmed
    });
    send_prompt(&fixture.handle, "P1", PromptMode::Queue);
    send_prompt(&fixture.handle, "P2", PromptMode::Queue);
    until(&fixture.handle, |snapshot| {
        snapshot.queued_messages.len() == 2
    });
    fixture.handle.command(Command::Interrupt).unwrap();
    fixture.release_turn1.send(()).unwrap();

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
    let held: Vec<&str> = recovered
        .queued_messages
        .iter()
        .map(|message| message.text.as_str())
        .collect();
    assert_eq!(held, ["P1", "P2"]);
    assert_eq!(fixture.prompts(), ["Turn 1"]);
    fixture.shutdown();
}

#[test]
fn codex_websocket_crash_pre_and_post_flush_custody() {
    // Pre-flush WebSocket failure: P1 never flushes to the server, so
    // queued_turn_written does not fire and exited_recovery_queue returns [P1, P2].
    let fixture = start_fixture(Turn1Behavior::PreFlushDrop, |_| {});
    send_prompt(&fixture.handle, "Turn 1", PromptMode::Send);
    fixture
        .turn1_started
        .recv_timeout(Duration::from_secs(10))
        .unwrap();
    until(&fixture.handle, |snapshot| {
        snapshot.busy && snapshot.turn_confirmed
    });
    send_prompt(&fixture.handle, "P1", PromptMode::Queue);
    send_prompt(&fixture.handle, "P2", PromptMode::Queue);
    until(&fixture.handle, |snapshot| {
        snapshot.queued_messages.len() == 2
    });
    fixture.release_turn1.send(()).unwrap();

    until(&fixture.handle, |snapshot| snapshot.exited);
    let _ = fixture.finish_server.try_send(());
    fixture.handle.close().unwrap();
    let recovered: Vec<String> = fixture
        .handle
        .exited_recovery_queue()
        .unwrap()
        .iter()
        .map(|message| message.text.clone())
        .collect();
    assert_eq!(recovered, ["P1", "P2"]);
    assert_eq!(fixture.prompts(), ["Turn 1"]);
    fixture.shutdown();

    // Post-flush WebSocket crash: P1 flushed and reached the server before the
    // socket dropped, so queued_turn_written fired and exited_recovery_queue
    // returns only [P2] (P1 is never duplicated).
    let fixture = start_fixture(Turn1Behavior::PostFlushCrash, |_| {});
    send_prompt(&fixture.handle, "Turn 1", PromptMode::Send);
    fixture
        .turn1_started
        .recv_timeout(Duration::from_secs(10))
        .unwrap();
    until(&fixture.handle, |snapshot| {
        snapshot.busy && snapshot.turn_confirmed
    });
    send_prompt(&fixture.handle, "P1", PromptMode::Queue);
    send_prompt(&fixture.handle, "P2", PromptMode::Queue);
    until(&fixture.handle, |snapshot| {
        snapshot.queued_messages.len() == 2
    });
    fixture.release_turn1.send(()).unwrap();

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
    assert_eq!(fixture.prompts(), ["Turn 1", "P1"]);
    fixture.shutdown();
}

#[test]
fn codex_busy_close_during_settlement_defers_and_recovers_both_prompts() {
    let self_handle = Arc::new(OnceLock::<Weak<Inner>>::new());
    let notify_handle = self_handle.clone();
    let fixture = start_fixture(Turn1Behavior::CompleteNormally, move |update| {
        if let Update::AttentionContext { evidence, .. } = update
            && evidence.kind == crate::notifications::Kind::Succeeded
            && let Some(inner) = notify_handle.get().and_then(Weak::upgrade)
        {
            LocalHandle(inner).request_stop();
        }
    });
    assert!(self_handle.set(Arc::downgrade(&fixture.handle.0)).is_ok());

    send_prompt(&fixture.handle, "Turn 1", PromptMode::Send);
    fixture
        .turn1_started
        .recv_timeout(Duration::from_secs(10))
        .unwrap();
    until(&fixture.handle, |snapshot| {
        snapshot.busy && snapshot.turn_confirmed
    });
    send_prompt(&fixture.handle, "P1", PromptMode::Queue);
    send_prompt(&fixture.handle, "P2", PromptMode::Queue);
    until(&fixture.handle, |snapshot| {
        snapshot.queued_messages.len() == 2
    });
    fixture.release_turn1.send(()).unwrap();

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
    assert_eq!(fixture.prompts(), ["Turn 1"]);
    fixture.shutdown();
}
