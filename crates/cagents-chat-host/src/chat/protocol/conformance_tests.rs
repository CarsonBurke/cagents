//! Parameterized protocol conformance test suite.
//!
//! Exercises real `Box<dyn Adapter>` instances for every supported provider
//! profile (`Claude`, `Codex`, `Acp(Antigravity)`, `Acp(Muse)`, `Acp(OpenCode)`, `Acp(Vibe)`, and `Omp`)
//! through a shared [`ProviderDriver`] abstraction across 7 canonical protocol
//! invariants:
//! 1. Init & readiness (`initialization_pending`, pre-ready command rejection)
//! 2. Plain turn lifecycle (`TurnStarted` / busy -> reply -> `TurnSettled`/`TurnFinished` -> idle)
//! 3. Correlated run contract (`command_for_run`, `Started` first, concurrency/mode guards, settlement)
//! 4. Stop attribution & close drain (normal stop, `interrupt_for_close`, late-stop non-leakage)
//! 5. Buffered queue custody & hold (FIFO, unwritten `recovery_queue`, holds after a sign-in failure and a reader's Stop, Claude's across correlated runs)
//! 6. Courier steer contract (`takes_courier_steers`, single-flight `courier_steer_pending`, accept/refuse, `courier_steer_unrun_at_close`)
//! 7. Permission / answer classification consistency (`answer_declines`, `answer_lasts`, `only_a_person_answers`, `plain_answer`)

use super::{Adapter, HeldPrompt, Step, session_core::StopAttribution};
use crate::agent::Provider;
use crate::agent_execution::ProviderEvent;
use crate::chat::{
    self, Command, Event, ItemContent, Launch, PlainAnswer, PromptMode, Request, StopCause,
};
use crate::model::{LaunchRecipe, RunId};
use crate::notifications::Kind;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use tempfile::TempDir;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Profile {
    Claude,
    Codex,
    AcpAntigravity,
    AcpMuse,
    AcpOpenCode,
    AcpVibe,
    Omp,
}

fn prompt_command(text: &str, mode: PromptMode) -> Command {
    Command::Prompt {
        text: text.into(),
        attachments: Vec::new(),
        mode,
    }
}

fn last_busy(events: &[Event]) -> Option<bool> {
    events.iter().rev().find_map(|event| match event {
        Event::Status { busy, .. } => Some(*busy),
        _ => None,
    })
}

fn has_assistant_text(events: &[Event], expected: &str) -> bool {
    events.iter().any(|event| match event {
        Event::Item(item) => matches!(
            &item.content,
            ItemContent::Text { text, .. } if text.contains(expected)
        ),
        Event::TextDelta { delta, .. } => delta.contains(expected),
        _ => false,
    })
}

struct PermissionProbe {
    request: Request,
    allow_once: Option<&'static str>,
    decline: &'static str,
    decline_plain: Option<PlainAnswer>,
    lasting: Option<&'static str>,
}

trait ProviderDriver {
    fn profile(&self) -> Profile;
    fn adapter(&self) -> &dyn Adapter;
    fn adapter_mut(&mut self) -> &mut dyn Adapter;

    fn supports_buffered_queue(&self) -> bool {
        false
    }
    /// Whether `prepare_queued_turn` sends every buffered prompt in one batch
    /// (ACP) rather than popping a single FIFO prompt per turn (Claude, OMP).
    fn batches_queued_turn(&self) -> bool {
        false
    }
    fn releases_sign_in_hold_on_login(&self) -> bool {
        false
    }
    /// Whether a correlated run may work while the reader's queue is held, and
    /// the reader's next prompt goes first and lets the held ones follow
    /// (Claude), rather than joining the end of the queue (OMP).
    fn keeps_hold_across_runs(&self) -> bool {
        false
    }
    fn supports_courier_steer(&self) -> bool {
        false
    }
    fn expects_courier_unrun_at_close(&self) -> bool {
        false
    }
    fn emits_stop_marker_on_interrupt(&self) -> bool {
        false
    }

    fn complete_handshake(&mut self, initial: Step) -> Vec<Event>;

    fn confirm_turn_started(&mut self, prompt_step: &Step) -> (String, Vec<Event>);

    fn deliver_assistant_reply(&mut self, turn: &str, text: &str) -> Vec<Event>;

    fn finish_turn(&mut self, turn: &str) -> Vec<Event>;

    fn finish_interrupted_turn(&mut self, turn: &str, interrupt_step: &Step) -> Vec<Event>;

    fn deliver_unattributed_stop_turn(&mut self) -> Vec<Event>;

    fn fail_turn_for_sign_in(&mut self, _turn: &str) -> Vec<Event> {
        Vec::new()
    }

    fn accept_courier_steer(&mut self, _turn: &mut String, _steer_step: &Step) -> Vec<Event> {
        Vec::new()
    }

    fn refuse_courier_steer(&mut self, _turn: &str, _steer_step: &Step) -> Vec<Event> {
        Vec::new()
    }

    fn deliver_permission_request(&mut self) -> PermissionProbe;
}

fn new_driver(profile: Profile) -> Box<dyn ProviderDriver> {
    match profile {
        Profile::Claude => Box::new(ClaudeDriver::new()),
        Profile::Codex => Box::new(CodexDriver::new()),
        Profile::AcpAntigravity => Box::new(AcpDriver::new(Profile::AcpAntigravity)),
        Profile::AcpMuse => Box::new(AcpDriver::new(Profile::AcpMuse)),
        Profile::AcpOpenCode => Box::new(AcpDriver::new(Profile::AcpOpenCode)),
        Profile::AcpVibe => Box::new(AcpDriver::new(Profile::AcpVibe)),
        Profile::Omp => Box::new(OmpDriver::new()),
    }
}

fn ready_driver(profile: Profile) -> Box<dyn ProviderDriver> {
    let mut driver = new_driver(profile);
    assert_eq!(driver.profile(), profile);
    let initial = driver.adapter_mut().initialize().unwrap();
    assert!(
        driver.adapter().initialization_pending(),
        "{profile:?} must report initialization_pending before handshake completes"
    );
    driver.complete_handshake(initial);
    assert!(
        !driver.adapter().initialization_pending(),
        "{profile:?} must clear initialization_pending after handshake completes"
    );
    driver
}

// ---------------------------------------------------------------------------
// Claude driver
// ---------------------------------------------------------------------------

struct ClaudeDriver {
    _home: TempDir,
    adapter: Box<dyn Adapter>,
    session_id: String,
    seq: u64,
}

impl ClaudeDriver {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let home_str = home.path().to_string_lossy().into_owned();
        let launch = Launch {
            provider: Provider::Claude,
            recipe: LaunchRecipe {
                program: "claude".into(),
                arguments: Vec::new(),
                working_directory: home.path().to_path_buf(),
                environment: BTreeMap::from([
                    ("CLAUDE_CONFIG_DIR".into(), home_str.clone()),
                    ("HOME".into(), home_str),
                ]),
                unset_environment: Default::default(),
            },
            session_id: None,
            draft_model: None,
        };
        let (_, adapter) = super::claude::create(&launch).unwrap();
        let session_id = adapter
            .provider_metadata()
            .prepared_claude_identity()
            .and_then(|identity| serde_json::to_value(identity).ok())
            .and_then(|value| value["session_id"].as_str().map(str::to_owned))
            .expect("claude prepared session_id");
        Self {
            _home: home,
            adapter,
            session_id,
            seq: 0,
        }
    }

    fn next_id(&mut self, prefix: &str) -> String {
        self.seq += 1;
        format!("{prefix}-{}", self.seq)
    }
}

impl ProviderDriver for ClaudeDriver {
    fn profile(&self) -> Profile {
        Profile::Claude
    }
    fn adapter(&self) -> &dyn Adapter {
        self.adapter.as_ref()
    }
    fn adapter_mut(&mut self) -> &mut dyn Adapter {
        self.adapter.as_mut()
    }
    /// Only a `PromptMode::Queue` prompt stays in the adapter. A steer is still
    /// written to Claude Code at once, which may queue it itself.
    fn supports_buffered_queue(&self) -> bool {
        true
    }
    /// Claude Code reads its sign-in again for each turn, so what waited for it
    /// can go without another process.
    fn releases_sign_in_hold_on_login(&self) -> bool {
        true
    }
    fn keeps_hold_across_runs(&self) -> bool {
        true
    }
    fn supports_courier_steer(&self) -> bool {
        true
    }
    fn expects_courier_unrun_at_close(&self) -> bool {
        true
    }
    fn emits_stop_marker_on_interrupt(&self) -> bool {
        true
    }

    fn complete_handshake(&mut self, initial: Step) -> Vec<Event> {
        let mut events = initial.events;
        let init_req_id = initial
            .writes
            .iter()
            .find(|w| w["request"]["subtype"] == "initialize")
            .expect("claude initialize control_request")["request_id"]
            .clone();
        let step = self
            .adapter
            .receive(json!({
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": init_req_id,
                    "response": {
                        "commands": [{"name": "compact"}],
                        "models": [{"value": "claude-sonnet-4-6", "displayName": "Sonnet 4.6"}]
                    }
                }
            }))
            .unwrap();
        events.extend(step.events);
        let init_system = self
            .adapter
            .receive(json!({
                "type": "system",
                "subtype": "init",
                "session_id": self.session_id,
                "claude_code_version": "2.1.325",
                "permissionMode": "default",
                "capabilities": ["interrupt_send_now_v1"]
            }))
            .unwrap();
        events.extend(init_system.events);
        events
    }

    fn confirm_turn_started(&mut self, prompt_step: &Step) -> (String, Vec<Event>) {
        let uuid = prompt_step
            .writes
            .iter()
            .find(|w| w["type"] == "user")
            .and_then(|w| w["uuid"].as_str())
            .expect("claude user prompt uuid")
            .to_owned();
        let started = self
            .adapter
            .receive(json!({
                "type": "command_lifecycle",
                "command_uuid": uuid,
                "state": "started"
            }))
            .unwrap();
        let msg_id = self.next_id("claude-stream");
        let confirmed = self
            .adapter
            .receive(json!({
                "type": "stream_event",
                "event": {"type": "message_start", "message": {"id": msg_id}}
            }))
            .unwrap();
        let mut events = started.events;
        events.extend(confirmed.events);
        (uuid, events)
    }

    fn deliver_assistant_reply(&mut self, _turn: &str, text: &str) -> Vec<Event> {
        let uuid = self.next_id("claude-asst");
        let msg_id = self.next_id("claude-msg");
        self.adapter
            .receive(json!({
                "type": "assistant",
                "uuid": uuid,
                "message": {
                    "id": msg_id,
                    "role": "assistant",
                    "content": [{"type": "text", "text": text}]
                }
            }))
            .unwrap()
            .events
    }

    fn finish_turn(&mut self, _turn: &str) -> Vec<Event> {
        let uuid = self.next_id("claude-result");
        self.adapter
            .receive(json!({
                "type": "result",
                "subtype": "success",
                "is_error": false,
                "uuid": uuid
            }))
            .unwrap()
            .events
    }

    fn finish_interrupted_turn(&mut self, _turn: &str, interrupt_step: &Step) -> Vec<Event> {
        let mut events = Vec::new();
        for write in &interrupt_step.writes {
            if write["type"] == "control_request" {
                let req_id = write["request_id"].clone();
                let ack = self
                    .adapter
                    .receive(json!({
                        "type": "control_response",
                        "response": {
                            "subtype": "success",
                            "request_id": req_id,
                            "response": {}
                        }
                    }))
                    .unwrap();
                events.extend(ack.events);
            }
        }
        let marker_uuid = self.next_id("claude-stop-marker");
        let stop_marker = self
            .adapter
            .receive(json!({
                "type": "user",
                "uuid": marker_uuid,
                "message": {
                    "role": "user",
                    "content": [{"type": "text", "text": "[Request interrupted by user]"}]
                }
            }))
            .unwrap();
        events.extend(stop_marker.events);
        let result_uuid = self.next_id("claude-stop-result");
        let ended = self
            .adapter
            .receive(json!({
                "type": "result",
                "subtype": "error_during_execution",
                "is_error": true,
                "uuid": result_uuid,
                "terminal_reason": "aborted_tools"
            }))
            .unwrap();
        events.extend(ended.events);
        events
    }

    fn deliver_unattributed_stop_turn(&mut self) -> Vec<Event> {
        let marker_uuid = self.next_id("claude-later-stop");
        let mut events = vec![Event::TurnStarted];
        let step = self
            .adapter
            .receive(json!({
                "type": "user",
                "uuid": marker_uuid,
                "message": {
                    "role": "user",
                    "content": [{"type": "text", "text": "[Request interrupted by user]"}]
                }
            }))
            .unwrap();
        events.extend(step.events);
        events
    }

    fn fail_turn_for_sign_in(&mut self, _turn: &str) -> Vec<Event> {
        const ERROR: &str = "Not logged in · Please run /login";
        let uuid = self.next_id("claude-auth");
        let msg_id = self.next_id("claude-msg");
        let mut events = self
            .adapter
            .receive(json!({
                "type": "assistant",
                "uuid": uuid,
                "error": "authentication_failed",
                "message": {
                    "id": msg_id,
                    "role": "assistant",
                    "model": "<synthetic>",
                    "content": [{"type": "text", "text": ERROR}]
                }
            }))
            .unwrap()
            .events;
        let result_uuid = self.next_id("claude-auth-result");
        let ended = self
            .adapter
            .receive(json!({
                "type": "result",
                "subtype": "success",
                "is_error": true,
                "uuid": result_uuid,
                "result": ERROR
            }))
            .unwrap();
        events.extend(ended.events);
        events
    }

    fn accept_courier_steer(&mut self, _turn: &mut String, steer_step: &Step) -> Vec<Event> {
        let uuid = steer_step
            .writes
            .iter()
            .find(|w| w["type"] == "user")
            .and_then(|w| w["uuid"].as_str())
            .expect("claude courier steer uuid")
            .to_owned();
        let queued = self
            .adapter
            .receive(json!({
                "type": "command_lifecycle",
                "command_uuid": uuid,
                "state": "queued"
            }))
            .unwrap();
        let started = self
            .adapter
            .receive(json!({
                "type": "command_lifecycle",
                "command_uuid": uuid,
                "state": "started"
            }))
            .unwrap();
        let mut events = queued.events;
        events.extend(started.events);
        events
    }

    fn refuse_courier_steer(&mut self, _turn: &str, steer_step: &Step) -> Vec<Event> {
        let uuid = steer_step
            .writes
            .iter()
            .find(|w| w["type"] == "user")
            .and_then(|w| w["uuid"].as_str())
            .expect("claude courier steer uuid")
            .to_owned();
        self.adapter
            .receive(json!({
                "type": "command_lifecycle",
                "command_uuid": uuid,
                "state": "cancelled"
            }))
            .unwrap()
            .events
    }

    fn deliver_permission_request(&mut self) -> PermissionProbe {
        let req_id = self.next_id("claude-perm");
        let step = self
            .adapter
            .receive(json!({
                "type": "control_request",
                "request_id": req_id,
                "request": {
                    "subtype": "can_use_tool",
                    "tool_name": "Bash",
                    "tool_use_id": "tool-1",
                    "input": {"command": "echo hi"}
                }
            }))
            .unwrap();
        let request = step
            .events
            .into_iter()
            .find_map(|event| match event {
                Event::Request(request) => Some(request),
                _ => None,
            })
            .expect("claude permission request");
        PermissionProbe {
            request,
            allow_once: Some("allow"),
            decline: "deny",
            decline_plain: Some(PlainAnswer::Refuse),
            lasting: Some("allow_session"),
        }
    }
}

// ---------------------------------------------------------------------------
// Codex driver
// ---------------------------------------------------------------------------

struct CodexDriver {
    home: TempDir,
    adapter: Box<dyn Adapter>,
    thread_id: String,
    seq: u64,
}

impl CodexDriver {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let home_str = home.path().to_string_lossy().into_owned();
        let launch = Launch {
            provider: Provider::Codex,
            recipe: LaunchRecipe {
                program: home
                    .path()
                    .join("never-executed-codex")
                    .to_string_lossy()
                    .into_owned(),
                arguments: vec!["--remote".into(), "unix://".into()],
                working_directory: home.path().to_path_buf(),
                environment: BTreeMap::from([
                    ("CODEX_HOME".into(), home_str.clone()),
                    ("HOME".into(), home_str),
                ]),
                unset_environment: Default::default(),
            },
            session_id: None,
            draft_model: None,
        };
        let socket = home.path().join("codex.sock");
        let (_, adapter) = super::codex::create_with_listener(&launch, socket).unwrap();
        Self {
            home,
            adapter,
            thread_id: "thread-conformance".into(),
            seq: 0,
        }
    }

    fn next_id(&mut self, prefix: &str) -> String {
        self.seq += 1;
        format!("{prefix}-{}", self.seq)
    }

    fn answer_startup_request(&self, frame: &Value) -> Option<Value> {
        let id = frame.get("id")?;
        let method = frame["method"].as_str()?;
        let result = match method {
            "initialize" => json!({
                "userAgent": "codex-conformance",
                "codexHome": self.home.path().to_string_lossy()
            }),
            "thread/start" => json!({
                "thread": {
                    "id": self.thread_id,
                    "canAcceptDirectInput": true,
                    "status": {"type": "idle"}
                },
                "approvalPolicy": "on-request",
                "sandbox": {"type": "workspaceWrite"},
                "model": "gpt-5.3-codex",
                "reasoningEffort": "medium",
                "initialTurnsPage": {"data": [], "nextCursor": null}
            }),
            "config/read" => json!({"config": {}, "layers": []}),
            "skills/list" => json!({"data": []}),
            "model/list" => json!({
                "data": [{
                    "id": "gpt-5.3-codex",
                    "model": "gpt-5.3-codex",
                    "displayName": "GPT-5.3 Codex",
                    "isDefault": true,
                    "supportedReasoningEfforts": [{"reasoningEffort": "medium", "description": "Medium"}]
                }]
            }),
            "thread/list" => json!({"data": []}),
            "thread/turns/list" => json!({"data": [], "nextCursor": null}),
            "thread/queue/list" => json!({"items": [], "nextCursor": null}),
            "account/rateLimits/read" => json!({}),
            "thread/goal/get" => json!({"goal": null}),
            _ => json!({}),
        };
        Some(json!({"id": id, "result": result}))
    }
}

impl ProviderDriver for CodexDriver {
    fn profile(&self) -> Profile {
        Profile::Codex
    }
    fn adapter(&self) -> &dyn Adapter {
        self.adapter.as_ref()
    }
    fn adapter_mut(&mut self) -> &mut dyn Adapter {
        self.adapter.as_mut()
    }
    fn emits_stop_marker_on_interrupt(&self) -> bool {
        true
    }
    fn supports_courier_steer(&self) -> bool {
        true
    }
    fn expects_courier_unrun_at_close(&self) -> bool {
        false
    }

    fn complete_handshake(&mut self, initial: Step) -> Vec<Event> {
        let mut events = initial.events;
        let mut pending_writes = initial.writes;
        let mut rounds = 0;
        while !pending_writes.is_empty() {
            rounds += 1;
            assert!(rounds < 32, "codex handshake did not converge");
            let mut next_writes = Vec::new();
            for frame in pending_writes {
                if let Some(reply) = self.answer_startup_request(&frame) {
                    let step = self.adapter.receive(reply).unwrap();
                    events.extend(step.events);
                    next_writes.extend(step.writes);
                }
            }
            pending_writes = next_writes;
        }
        events
    }

    fn confirm_turn_started(&mut self, prompt_step: &Step) -> (String, Vec<Event>) {
        let req = prompt_step
            .writes
            .iter()
            .find(|w| w["method"] == "turn/start")
            .expect("codex turn/start request");
        let turn_id = self.next_id("codex-turn");
        let ack = self
            .adapter
            .receive(json!({
                "id": req["id"],
                "result": {"turn": {"id": turn_id}}
            }))
            .unwrap();
        let started = self
            .adapter
            .receive(json!({
                "method": "turn/started",
                "params": {
                    "threadId": self.thread_id,
                    "turn": {"id": turn_id, "status": "inProgress", "items": []}
                }
            }))
            .unwrap();
        let mut events = ack.events;
        events.extend(started.events);
        (turn_id, events)
    }

    fn deliver_assistant_reply(&mut self, turn: &str, text: &str) -> Vec<Event> {
        let item_id = self.next_id("codex-item");
        let started = self
            .adapter
            .receive(json!({
                "method": "item/started",
                "params": {
                    "threadId": self.thread_id,
                    "turnId": turn,
                    "item": {"id": item_id, "type": "agentMessage", "text": ""}
                }
            }))
            .unwrap();
        let completed = self
            .adapter
            .receive(json!({
                "method": "item/completed",
                "params": {
                    "threadId": self.thread_id,
                    "turnId": turn,
                    "item": {"id": item_id, "type": "agentMessage", "text": text}
                }
            }))
            .unwrap();
        let mut events = started.events;
        events.extend(completed.events);
        events
    }

    fn finish_turn(&mut self, turn: &str) -> Vec<Event> {
        self.adapter
            .receive(json!({
                "method": "turn/completed",
                "params": {
                    "threadId": self.thread_id,
                    "turn": {"id": turn, "status": "completed", "items": []}
                }
            }))
            .unwrap()
            .events
    }

    fn finish_interrupted_turn(&mut self, turn: &str, interrupt_step: &Step) -> Vec<Event> {
        let mut events = Vec::new();
        for write in &interrupt_step.writes {
            if let Some(id) = write.get("id") {
                let ack = self
                    .adapter
                    .receive(json!({"id": id, "result": {}}))
                    .unwrap();
                events.extend(ack.events);
            }
        }
        let ended = self
            .adapter
            .receive(json!({
                "method": "turn/completed",
                "params": {
                    "threadId": self.thread_id,
                    "turn": {"id": turn, "status": "interrupted", "items": []}
                }
            }))
            .unwrap();
        events.extend(ended.events);
        events
    }

    fn deliver_unattributed_stop_turn(&mut self) -> Vec<Event> {
        let turn_id = self.next_id("codex-later");
        let started = self
            .adapter
            .receive(json!({
                "method": "turn/started",
                "params": {
                    "threadId": self.thread_id,
                    "turn": {"id": turn_id, "status": "inProgress", "items": []}
                }
            }))
            .unwrap();
        let ended = self
            .adapter
            .receive(json!({
                "method": "turn/completed",
                "params": {
                    "threadId": self.thread_id,
                    "turn": {"id": turn_id, "status": "interrupted", "items": []}
                }
            }))
            .unwrap();
        let mut events = started.events;
        events.extend(ended.events);
        events.push(Event::Item(chat::stopped_notice(format!(
            "codex-unattributed:{turn_id}"
        ))));
        events
    }

    fn accept_courier_steer(&mut self, turn: &mut String, steer_step: &Step) -> Vec<Event> {
        let req = steer_step
            .writes
            .iter()
            .find(|w| w["method"] == "turn/steer")
            .expect("codex turn/steer request");
        let client_id = req["params"]["clientUserMessageId"]
            .as_str()
            .expect("codex courier clientUserMessageId");
        let mut events = self
            .adapter
            .receive(json!({"id": req["id"], "result": {}}))
            .unwrap()
            .events;
        let item_id = self.next_id("codex-steered-user");
        let recorded = self
            .adapter
            .receive(json!({
                "method": "item/started",
                "params": {
                    "threadId": self.thread_id,
                    "turnId": turn.as_str(),
                    "item": {
                        "id": item_id,
                        "type": "userMessage",
                        "clientId": client_id,
                        "content": []
                    }
                }
            }))
            .unwrap();
        events.extend(recorded.events);
        events
    }

    fn refuse_courier_steer(&mut self, _turn: &str, steer_step: &Step) -> Vec<Event> {
        let req = steer_step
            .writes
            .iter()
            .find(|w| w["method"] == "turn/steer")
            .expect("codex turn/steer request");
        self.adapter
            .receive(json!({
                "id": req["id"],
                "error": {"code": -32603, "message": "Turn no longer accepts steering"}
            }))
            .unwrap()
            .events
    }

    fn deliver_permission_request(&mut self) -> PermissionProbe {
        self.seq += 1;
        let id = 100 + self.seq;
        let step = self
            .adapter
            .receive(json!({
                "id": id,
                "method": "item/commandExecution/requestApproval",
                "params": {
                    "threadId": self.thread_id,
                    "turnId": "turn-perm",
                    "itemId": "tool-perm",
                    "command": "echo hi",
                    "availableDecisions": ["accept", "acceptForSession", "decline"]
                }
            }))
            .unwrap();
        let request = step
            .events
            .into_iter()
            .find_map(|event| match event {
                Event::Request(request) => Some(request),
                _ => None,
            })
            .expect("codex approval request");
        PermissionProbe {
            request,
            allow_once: Some("decision-0"),
            decline: "decision-2",
            decline_plain: Some(PlainAnswer::Refuse),
            lasting: Some("decision-1"),
        }
    }
}

// ---------------------------------------------------------------------------
// ACP driver (Antigravity & Muse)
// ---------------------------------------------------------------------------

struct AcpDriver {
    _home: TempDir,
    profile: Profile,
    adapter: Box<dyn Adapter>,
    session_id: String,
    seq: u64,
}

impl AcpDriver {
    fn new(profile: Profile) -> Self {
        let home = tempfile::tempdir().unwrap();
        let home_str = home.path().to_string_lossy().into_owned();
        let env = BTreeMap::from([
            ("HOME".into(), home_str.clone()),
            (
                "XDG_CONFIG_HOME".into(),
                home.path().join("config").to_string_lossy().into_owned(),
            ),
            (
                "XDG_DATA_HOME".into(),
                home.path().join("data").to_string_lossy().into_owned(),
            ),
            (
                "GEMINI_CLI_HOME".into(),
                home.path().join("gemini").to_string_lossy().into_owned(),
            ),
        ]);
        let (adapter, session_id) = match profile {
            Profile::AcpAntigravity => {
                let launch = Launch {
                    provider: Provider::Antigravity,
                    recipe: LaunchRecipe {
                        program: "agy".into(),
                        arguments: vec!["--mode".into(), "default".into()],
                        working_directory: home.path().to_path_buf(),
                        environment: env,
                        unset_environment: Default::default(),
                    },
                    session_id: None,
                    draft_model: None,
                };
                let (_, adapter) =
                    super::acp::create(&super::acp::antigravity::PROFILE, &launch).unwrap();
                (adapter, "98608bab-5eb6-4cf5-8f9b-46019bf29df7".into())
            }
            Profile::AcpMuse => {
                let launch = Launch {
                    provider: Provider::Muse,
                    recipe: LaunchRecipe {
                        program: "muse".into(),
                        arguments: Vec::new(),
                        working_directory: home.path().to_path_buf(),
                        environment: env,
                        unset_environment: Default::default(),
                    },
                    session_id: None,
                    draft_model: None,
                };
                let (_, adapter) = super::acp::create(&super::acp::muse::PROFILE, &launch).unwrap();
                (adapter, "01a1f155-1f9e-7081-b35f-88ead0a9187d".into())
            }
            Profile::AcpOpenCode => {
                let launch = Launch {
                    provider: Provider::OpenCode,
                    recipe: LaunchRecipe {
                        program: "opencode".into(),
                        arguments: Vec::new(),
                        working_directory: home.path().to_path_buf(),
                        environment: env,
                        unset_environment: Default::default(),
                    },
                    session_id: None,
                    draft_model: None,
                };
                let (_, adapter) =
                    super::acp::create(&super::acp::opencode::PROFILE, &launch).unwrap();
                (adapter, "ses_0195f1a2b3c4d5e6f7a8b9c0".into())
            }
            Profile::AcpVibe => {
                let mut vibe_env = env;
                vibe_env.insert(
                    "VIBE_HOME".into(),
                    home.path().join("vibe").to_string_lossy().into_owned(),
                );
                let launch = Launch {
                    provider: Provider::Vibe,
                    recipe: LaunchRecipe {
                        program: "vibe".into(),
                        arguments: Vec::new(),
                        working_directory: home.path().to_path_buf(),
                        environment: vibe_env,
                        unset_environment: Default::default(),
                    },
                    session_id: None,
                    draft_model: None,
                };
                let (_, adapter) = super::acp::create(&super::acp::vibe::PROFILE, &launch).unwrap();
                (adapter, "2b7a9c10-6f2d-4c8e-9b13-4d7e8a901234".into())
            }
            _ => unreachable!("AcpDriver only serves Antigravity, Muse, OpenCode, and Vibe"),
        };
        Self {
            _home: home,
            profile,
            adapter,
            session_id,
            seq: 0,
        }
    }

    fn initialize_result(&self) -> Value {
        match self.profile {
            Profile::AcpAntigravity => json!({
                "protocolVersion": 1,
                "agentCapabilities": {
                    "loadSession": true,
                    "promptCapabilities": {"image": true, "audio": false, "embeddedContext": true},
                    "sessionCapabilities": {"resume": {}, "close": {}, "load": {}, "list": {}}
                },
                "agentInfo": {"name": "Antigravity ACP Server", "version": "1.5.12"}
            }),
            Profile::AcpMuse => json!({
                "protocolVersion": 1,
                "agentCapabilities": {
                    "loadSession": true,
                    "promptCapabilities": {"image": true, "audio": false, "embeddedContext": true},
                    "sessionCapabilities": {"list": {}, "resume": {}, "additionalDirectories": {}}
                },
                "agentInfo": {"name": "muse", "version": "1.5.5"}
            }),
            Profile::AcpOpenCode => json!({
                "protocolVersion": 1,
                "agentCapabilities": {
                    "loadSession": true,
                    "mcpCapabilities": {"http": true, "sse": true},
                    "promptCapabilities": {"image": true, "audio": false, "embeddedContext": true},
                    "sessionCapabilities": {"close": {}, "fork": {}, "list": {}, "resume": {}}
                },
                "agentInfo": {"name": "OpenCode", "version": "1.17.13"}
            }),
            Profile::AcpVibe => json!({
                "protocolVersion": 1,
                "agentCapabilities": {
                    "auth": {"logout": {}},
                    "loadSession": true,
                    "mcpCapabilities": {"http": true, "sse": false},
                    "promptCapabilities": {"image": true, "audio": false, "embeddedContext": true},
                    "sessionCapabilities": {
                        "close": {},
                        "delete": {},
                        "list": {},
                        "fork": {},
                        "resume": {},
                        "title": {}
                    }
                },
                "agentInfo": {
                    "name": "@mistralai/mistral-vibe",
                    "title": "Mistral Vibe",
                    "version": "3.2.10"
                }
            }),
            _ => unreachable!(),
        }
    }

    fn session_new_result(&self) -> Value {
        match self.profile {
            Profile::AcpAntigravity => json!({
                "sessionId": self.session_id,
                "models": {
                    "availableModels": [
                        {"modelId": "gemini-4-neon-high", "name": "Gemini 4 Neon (High)"}
                    ],
                    "currentModelId": "gemini-4-neon-high"
                },
                "modes": {
                    "currentModeId": "default",
                    "availableModes": [
                        {"id": "default", "name": "Default", "description": "Ask before edits and commands."},
                        {"id": "auto", "name": "Auto", "description": "Approve safe actions."}
                    ]
                },
                "configOptions": [
                    {
                        "id": "model",
                        "name": "Model",
                        "category": "model",
                        "type": "select",
                        "currentValue": "gemini-4-neon",
                        "options": [{"value": "gemini-4-neon", "name": "Gemini 4 Neon"}]
                    },
                    {
                        "id": "mode",
                        "name": "Mode",
                        "category": "mode",
                        "type": "select",
                        "currentValue": "default",
                        "options": [
                            {"value": "default", "name": "Default"},
                            {"value": "auto", "name": "Auto"}
                        ]
                    }
                ]
            }),
            Profile::AcpMuse => json!({
                "sessionId": self.session_id,
                "modes": {
                    "currentModeId": "onRequest",
                    "availableModes": [
                        {"id": "promptUnmatched", "name": "Ask before unmatched actions", "description": "Ask when no rule covers the action."},
                        {"id": "onRequest", "name": "Ask on request", "description": "Ask before actions."},
                        {"id": "denyUnmatched", "name": "Deny unmatched actions", "description": "Refuse unmatched actions."},
                        {"id": "allowAll", "name": "Allow all", "description": "Run without asking."}
                    ]
                },
                "configOptions": [
                    {
                        "id": "mode",
                        "name": "Mode",
                        "category": "mode",
                        "type": "select",
                        "currentValue": "onRequest",
                        "options": [
                            {"value": "promptUnmatched", "name": "Ask before unmatched actions"},
                            {"value": "onRequest", "name": "Ask on request"},
                            {"value": "denyUnmatched", "name": "Deny unmatched actions"},
                            {"value": "allowAll", "name": "Allow all"}
                        ]
                    },
                    {
                        "id": "model",
                        "name": "Model",
                        "category": "model",
                        "type": "select",
                        "currentValue": "muse-wonder-full-1.0",
                        "options": [
                            {"value": "muse-spark-1.2", "name": "muse-spark-1.2"},
                            {"value": "muse-wonder-full-1.0", "name": "muse-wonder-full-1.0"}
                        ]
                    }
                ]
            }),
            Profile::AcpOpenCode => json!({
                "sessionId": self.session_id,
                "modes": {
                    "currentModeId": "build",
                    "availableModes": [
                        {"id": "build", "name": "Build", "description": "Default interactive coding agent."},
                        {"id": "plan", "name": "Plan", "description": "Read-only exploration and planning mode."}
                    ]
                },
                "configOptions": [
                    {
                        "id": "mode",
                        "name": "Mode",
                        "category": "mode",
                        "type": "select",
                        "currentValue": "build",
                        "options": [
                            {"value": "build", "name": "Build"},
                            {"value": "plan", "name": "Plan"}
                        ]
                    },
                    {
                        "id": "model",
                        "name": "Model",
                        "category": "model",
                        "type": "select",
                        "currentValue": "opencode/big-pickle",
                        "options": [
                            {"value": "opencode/big-pickle", "name": "Big Pickle"},
                            {"value": "openai/gpt-5", "name": "GPT-5"}
                        ]
                    }
                ]
            }),
            Profile::AcpVibe => json!({
                "sessionId": self.session_id,
                "modes": {
                    "currentModeId": "accept-edits",
                    "availableModes": [
                        {"id": "ask", "name": "Ask", "description": "Ask before edits and commands."},
                        {"id": "accept-edits", "name": "Accept edits", "description": "Approve file edits without asking."},
                        {"id": "smart-approve", "name": "Smart approve", "description": "Approve safe actions automatically."},
                        {"id": "auto-approve", "name": "Auto-approve", "description": "Approve every action without asking."}
                    ]
                },
                "configOptions": [
                    {
                        "id": "mode",
                        "name": "Mode",
                        "category": "mode",
                        "type": "select",
                        "currentValue": "accept-edits",
                        "options": [
                            {"value": "ask", "name": "Ask"},
                            {"value": "accept-edits", "name": "Accept edits"},
                            {"value": "smart-approve", "name": "Smart approve"},
                            {"value": "auto-approve", "name": "Auto-approve"}
                        ]
                    },
                    {
                        "id": "model",
                        "name": "Model",
                        "category": "model",
                        "type": "select",
                        "currentValue": "devstral-2",
                        "options": [
                            {"value": "devstral-2", "name": "Devstral 2"}
                        ]
                    },
                    {
                        "id": "thinking",
                        "name": "Thinking",
                        "category": "thought_level",
                        "type": "select",
                        "currentValue": "medium",
                        "options": [
                            {"value": "off", "name": "Off"},
                            {"value": "low", "name": "Low"},
                            {"value": "medium", "name": "Medium"},
                            {"value": "high", "name": "High"}
                        ]
                    }
                ]
            }),
            _ => unreachable!(),
        }
    }

    fn update_frame(&self, update: Value) -> Value {
        json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": self.session_id,
                "update": update
            }
        })
    }
}

impl ProviderDriver for AcpDriver {
    fn profile(&self) -> Profile {
        self.profile
    }
    fn adapter(&self) -> &dyn Adapter {
        self.adapter.as_ref()
    }
    fn adapter_mut(&mut self) -> &mut dyn Adapter {
        self.adapter.as_mut()
    }
    fn supports_buffered_queue(&self) -> bool {
        true
    }
    fn batches_queued_turn(&self) -> bool {
        true
    }
    fn releases_sign_in_hold_on_login(&self) -> bool {
        self.profile == Profile::AcpAntigravity
    }
    fn supports_courier_steer(&self) -> bool {
        self.profile == Profile::AcpAntigravity
    }
    fn expects_courier_unrun_at_close(&self) -> bool {
        self.profile == Profile::AcpAntigravity
    }

    fn complete_handshake(&mut self, initial: Step) -> Vec<Event> {
        let mut events = initial.events;
        let init_req = initial.writes[0].clone();
        let opened = self
            .adapter
            .receive(json!({
                "jsonrpc": "2.0",
                "id": init_req["id"],
                "result": self.initialize_result()
            }))
            .unwrap();
        events.extend(opened.events);
        let new_req = opened.writes[0].clone();
        let new_result = self.session_new_result();
        let config_options = new_result["configOptions"].clone();
        let mut step = self
            .adapter
            .receive(json!({
                "jsonrpc": "2.0",
                "id": new_req["id"],
                "result": new_result
            }))
            .unwrap();
        events.extend(step.events);
        while let Some(setting) = step.writes.first().cloned() {
            step = self
                .adapter
                .receive(json!({
                    "jsonrpc": "2.0",
                    "id": setting["id"],
                    "result": {"configOptions": config_options}
                }))
                .unwrap();
            events.extend(step.events);
        }
        events
    }

    fn confirm_turn_started(&mut self, prompt_step: &Step) -> (String, Vec<Event>) {
        let req_id = prompt_step
            .writes
            .iter()
            .find(|w| w["method"] == "session/prompt")
            .and_then(|w| w["id"].as_u64())
            .expect("acp session/prompt id");
        // Confirm the agent took up the turn via a first non-empty chunk update.
        let step = self
            .adapter
            .receive(self.update_frame(json!({
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "Working"}
            })))
            .unwrap();
        (req_id.to_string(), step.events)
    }

    fn deliver_assistant_reply(&mut self, _turn: &str, text: &str) -> Vec<Event> {
        self.adapter
            .receive(self.update_frame(json!({
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": text}
            })))
            .unwrap()
            .events
    }

    fn finish_turn(&mut self, turn: &str) -> Vec<Event> {
        let id: u64 = turn.parse().unwrap();
        self.adapter
            .receive(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"stopReason": "end_turn"}
            }))
            .unwrap()
            .events
    }

    fn finish_interrupted_turn(&mut self, turn: &str, _interrupt_step: &Step) -> Vec<Event> {
        let id: u64 = turn.parse().unwrap();
        self.adapter
            .receive(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"stopReason": "cancelled"}
            }))
            .unwrap()
            .events
    }

    fn deliver_unattributed_stop_turn(&mut self) -> Vec<Event> {
        self.seq += 1;
        vec![
            Event::TurnStarted,
            Event::Item(chat::stopped_notice(format!(
                "acp-unattributed:{}",
                self.seq
            ))),
        ]
    }

    fn fail_turn_for_sign_in(&mut self, turn: &str) -> Vec<Event> {
        let id: u64 = turn.parse().unwrap();
        let error_message = match self.profile {
            Profile::AcpAntigravity => "Authentication required: please log in to Antigravity",
            Profile::AcpMuse => "Authentication required: please log in to Muse",
            Profile::AcpOpenCode => "Authentication required: run `opencode auth login`",
            Profile::AcpVibe => "Authentication required: please log in to Mistral Vibe",
            _ => unreachable!(),
        };
        self.adapter
            .receive(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32000, "message": error_message}
            }))
            .unwrap()
            .events
    }

    fn accept_courier_steer(&mut self, turn: &mut String, steer_step: &Step) -> Vec<Event> {
        if let Some(HeldPrompt::Steer(req_id)) = steer_step.held_prompt {
            self.adapter.queued_turn_written(req_id);
        }
        let prior_id: u64 = turn.parse().unwrap();
        let steer_id = steer_step
            .writes
            .iter()
            .find(|w| w["method"] == "session/prompt")
            .and_then(|w| w["id"].as_u64())
            .expect("acp steered session/prompt id");
        // End the in-progress model response so the next response reads the steer.
        let mut events = self
            .adapter
            .receive(self.update_frame(json!({
                "sessionUpdate": "usage_update",
                "used": 100,
                "size": 1000
            })))
            .unwrap()
            .events;
        let ended_prior = self
            .adapter
            .receive(json!({
                "jsonrpc": "2.0",
                "id": prior_id,
                "result": {"stopReason": "end_turn"}
            }))
            .unwrap();
        events.extend(ended_prior.events);
        let read = self
            .adapter
            .receive(self.update_frame(json!({
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "Steered reply"}
            })))
            .unwrap();
        events.extend(read.events);
        *turn = steer_id.to_string();
        events
    }

    fn refuse_courier_steer(&mut self, _turn: &str, steer_step: &Step) -> Vec<Event> {
        if let Some(HeldPrompt::Steer(req_id)) = steer_step.held_prompt {
            self.adapter.queued_turn_written(req_id);
        }
        let steer_id = steer_step
            .writes
            .iter()
            .find(|w| w["method"] == "session/prompt")
            .and_then(|w| w["id"].as_u64())
            .expect("acp steered session/prompt id");
        self.adapter
            .receive(json!({
                "jsonrpc": "2.0",
                "id": steer_id,
                "error": {"code": -32603, "message": "Could not steer"}
            }))
            .unwrap()
            .events
    }

    fn deliver_permission_request(&mut self) -> PermissionProbe {
        self.seq += 1;
        let id = format!("acp-perm-{}", self.seq);
        let step = self
            .adapter
            .receive(json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "session/request_permission",
                "params": {
                    "sessionId": self.session_id,
                    "toolCall": {
                        "toolCallId": "run-1",
                        "title": "Run command",
                        "kind": "execute",
                        "status": "pending",
                        "rawInput": {"command": "echo hi"}
                    },
                    "options": [
                        {"optionId": "once", "name": "Allow once", "kind": "allow_once"},
                        {"optionId": "always", "name": "Allow always", "kind": "allow_always"},
                        {"optionId": "deny", "name": "Deny", "kind": "reject_once"}
                    ]
                }
            }))
            .unwrap();
        let request = step
            .events
            .into_iter()
            .find_map(|event| match event {
                Event::Request(request) => Some(request),
                _ => None,
            })
            .expect("acp permission request");
        PermissionProbe {
            request,
            allow_once: Some("once"),
            decline: "deny",
            decline_plain: Some(PlainAnswer::Refuse),
            lasting: Some("always"),
        }
    }
}

// ---------------------------------------------------------------------------
// OMP driver
// ---------------------------------------------------------------------------

struct OmpDriver {
    _home: TempDir,
    adapter: Box<dyn Adapter>,
    session_id: String,
    seq: u64,
}

impl OmpDriver {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let home_str = home.path().to_string_lossy().into_owned();
        let launch = Launch {
            provider: Provider::Omp,
            recipe: LaunchRecipe {
                program: "omp".into(),
                arguments: Vec::new(),
                working_directory: home.path().to_path_buf(),
                environment: BTreeMap::from([
                    ("HOME".into(), home_str),
                    (
                        "PI_CODING_AGENT_DIR".into(),
                        home.path().join("omp").to_string_lossy().into_owned(),
                    ),
                ]),
                unset_environment: Default::default(),
            },
            session_id: None,
            draft_model: None,
        };
        let (_, adapter) = super::omp::create_unread(&launch).unwrap();
        Self {
            _home: home,
            adapter,
            session_id: "omp-conformance".into(),
            seq: 0,
        }
    }

    fn next_id(&mut self, prefix: &str) -> String {
        self.seq += 1;
        format!("{prefix}-{}", self.seq)
    }

    fn answer_omp_write(&self, frame: &Value) -> Option<Value> {
        let id = frame["id"].as_str()?;
        let kind = frame["type"].as_str()?;
        let response = match kind {
            "negotiate_protocol" => json!({
                "type": "response",
                "id": id,
                "command": "negotiate_protocol",
                "success": true,
                "data": {"protocolVersion": 2}
            }),
            "get_state" => json!({
                "type": "response",
                "id": id,
                "command": "get_state",
                "success": true,
                "data": {
                    "sessionId": self.session_id,
                    "isStreaming": false,
                    "isCompacting": false,
                    "isSettled": true
                }
            }),
            "get_messages_page" => json!({
                "type": "response",
                "id": id,
                "command": "get_messages_page",
                "success": true,
                "data": {"messages": [], "nextCursor": null, "totalMessages": 0}
            }),
            "get_available_models" => json!({
                "type": "response",
                "id": id,
                "command": "get_available_models",
                "success": true,
                "data": {"models": []}
            }),
            "get_session_stats" => json!({
                "type": "response",
                "id": id,
                "command": "get_session_stats",
                "success": true,
                "data": {"tokens": {"input": 0, "output": 0}, "cost": 0.0}
            }),
            "set_subagent_subscription" => json!({
                "type": "response",
                "id": id,
                "command": "set_subagent_subscription",
                "success": true
            }),
            _ => return None,
        };
        Some(response)
    }
}

impl ProviderDriver for OmpDriver {
    fn profile(&self) -> Profile {
        Profile::Omp
    }
    fn adapter(&self) -> &dyn Adapter {
        self.adapter.as_ref()
    }
    fn adapter_mut(&mut self) -> &mut dyn Adapter {
        self.adapter.as_mut()
    }
    fn supports_buffered_queue(&self) -> bool {
        true
    }

    fn complete_handshake(&mut self, initial: Step) -> Vec<Event> {
        let mut events = initial.events;
        let ready = self.adapter.receive(json!({"type": "ready"})).unwrap();
        events.extend(ready.events);
        let mut pending_writes = ready.writes;
        let mut rounds = 0;
        while !pending_writes.is_empty() {
            rounds += 1;
            assert!(rounds < 32, "omp handshake did not converge");
            let mut next_writes = Vec::new();
            for frame in pending_writes {
                if let Some(reply) = self.answer_omp_write(&frame) {
                    let step = self.adapter.receive(reply).unwrap();
                    events.extend(step.events);
                    next_writes.extend(step.writes);
                }
            }
            pending_writes = next_writes;
        }
        events
    }

    fn confirm_turn_started(&mut self, prompt_step: &Step) -> (String, Vec<Event>) {
        let req_id = prompt_step
            .writes
            .iter()
            .find(|w| w["type"] == "prompt")
            .and_then(|w| w["id"].as_str())
            .expect("omp prompt request id")
            .to_owned();
        let ack = self
            .adapter
            .receive(json!({
                "type": "response",
                "id": req_id,
                "command": "prompt",
                "success": true
            }))
            .unwrap();
        let started = self
            .adapter
            .receive(json!({"type": "agent_start"}))
            .unwrap();
        let mut events = ack.events;
        events.extend(started.events);
        (req_id, events)
    }

    fn deliver_assistant_reply(&mut self, _turn: &str, text: &str) -> Vec<Event> {
        self.adapter
            .receive(json!({
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "timestamp": 100,
                    "stopReason": "stop",
                    "content": [{"type": "text", "text": text}]
                }
            }))
            .unwrap()
            .events
    }

    fn finish_turn(&mut self, turn: &str) -> Vec<Event> {
        let mut events = self
            .adapter
            .receive(json!({
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "timestamp": 101,
                    "stopReason": "stop",
                    "content": [{"type": "text", "text": "Done"}]
                }
            }))
            .unwrap()
            .events;
        let result = self
            .adapter
            .receive(json!({
                "type": "prompt_result",
                "id": turn,
                "status": "completed",
                "agentInvoked": true,
                "sessionSettled": true
            }))
            .unwrap();
        events.extend(result.events);
        let ended = self
            .adapter
            .receive(json!({"type": "agent_end", "messages": []}))
            .unwrap();
        events.extend(ended.events);
        events
    }

    fn finish_interrupted_turn(&mut self, turn: &str, interrupt_step: &Step) -> Vec<Event> {
        let mut events = Vec::new();
        for write in &interrupt_step.writes {
            if write["type"] == "abort" {
                let ack = self
                    .adapter
                    .receive(json!({
                        "type": "response",
                        "id": write["id"],
                        "command": "abort",
                        "success": true
                    }))
                    .unwrap();
                events.extend(ack.events);
            }
        }
        let aborted = self
            .adapter
            .receive(json!({
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "timestamp": 102,
                    "stopReason": "aborted",
                    "content": []
                }
            }))
            .unwrap();
        events.extend(aborted.events);
        let result = self
            .adapter
            .receive(json!({
                "type": "prompt_result",
                "id": turn,
                "status": "aborted",
                "agentInvoked": true,
                "sessionSettled": true
            }))
            .unwrap();
        events.extend(result.events);
        let ended = self
            .adapter
            .receive(json!({"type": "agent_end", "messages": []}))
            .unwrap();
        events.extend(ended.events);
        events
    }

    fn deliver_unattributed_stop_turn(&mut self) -> Vec<Event> {
        let id = self.next_id("omp-unattributed");
        vec![Event::TurnStarted, Event::Item(chat::stopped_notice(id))]
    }

    fn fail_turn_for_sign_in(&mut self, turn: &str) -> Vec<Event> {
        let mut events = self
            .adapter
            .receive(json!({
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "timestamp": 103,
                    "stopReason": "error",
                    "errorMessage": "401 Unauthorized: API key expired, please sign in again",
                    "content": []
                }
            }))
            .unwrap()
            .events;
        let result = self
            .adapter
            .receive(json!({
                "type": "prompt_result",
                "id": turn,
                "status": "error",
                "agentInvoked": true,
                "sessionSettled": true,
                "error": {"message": "401 Unauthorized: API key expired, please sign in again"}
            }))
            .unwrap();
        events.extend(result.events);
        let ended = self
            .adapter
            .receive(json!({"type": "agent_end", "messages": []}))
            .unwrap();
        events.extend(ended.events);
        events
    }

    fn deliver_permission_request(&mut self) -> PermissionProbe {
        let id = self.next_id("omp-perm");
        let step = self
            .adapter
            .receive(json!({
                "type": "extension_ui_request",
                "id": id,
                "method": "confirm",
                "title": "Allow write?",
                "message": "src/main.rs"
            }))
            .unwrap();
        let request = step
            .events
            .into_iter()
            .find_map(|event| match event {
                Event::Request(request) => Some(request),
                _ => None,
            })
            .expect("omp confirm request");
        PermissionProbe {
            request,
            allow_once: Some("submit"),
            decline: "cancel",
            // Cancelling a dialog is never classified as a one-tap plain refusal.
            decline_plain: None,
            lasting: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Matrix Scenario 1: Init & Readiness (All 5 profiles)
// ---------------------------------------------------------------------------

fn check_init_and_readiness(profile: Profile) {
    let mut driver = new_driver(profile);
    let initial = driver.adapter_mut().initialize().unwrap();
    assert!(
        driver.adapter().initialization_pending(),
        "{profile:?}: initialization_pending must be true before handshake completes"
    );
    assert!(
        driver
            .adapter_mut()
            .command(prompt_command("too early", PromptMode::Send))
            .is_err(),
        "{profile:?}: direct prompt must be rejected pre-ready"
    );

    let events = driver.complete_handshake(initial);
    assert!(
        !driver.adapter().initialization_pending(),
        "{profile:?}: initialization_pending must be false after handshake"
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::Ready(true))),
        "{profile:?}: handshake must emit Event::Ready(true)"
    );
}

// ---------------------------------------------------------------------------
// Matrix Scenario 2: Plain Turn Lifecycle (All 5 profiles)
// ---------------------------------------------------------------------------

fn check_plain_turn_lifecycle(profile: Profile) {
    let mut driver = ready_driver(profile);
    let prompt_step = driver
        .adapter_mut()
        .command(prompt_command("Hello", PromptMode::Send))
        .unwrap();
    let (turn, start_events) = driver.confirm_turn_started(&prompt_step);

    let mut turn_start_all = prompt_step.events;
    turn_start_all.extend(start_events);
    assert!(
        turn_start_all.contains(&Event::TurnStarted),
        "{profile:?}: prompt + start must emit TurnStarted"
    );
    assert_eq!(
        last_busy(&turn_start_all),
        Some(true),
        "{profile:?}: conversation must be busy while turn runs"
    );

    let reply_events = driver.deliver_assistant_reply(&turn, "World");
    assert!(
        has_assistant_text(&reply_events, "World"),
        "{profile:?}: assistant reply must appear in events"
    );

    let end_events = driver.finish_turn(&turn);
    assert!(
        end_events.contains(&Event::TurnSettled),
        "{profile:?}: turn end must emit TurnSettled"
    );
    assert!(
        end_events.iter().any(|event| matches!(
            event,
            Event::TurnFinished {
                outcome: Kind::Succeeded,
                ..
            }
        )),
        "{profile:?}: turn end must emit TurnFinished(Succeeded)"
    );
    assert_eq!(
        last_busy(&end_events),
        Some(false),
        "{profile:?}: conversation must return to idle after turn end"
    );
}

// ---------------------------------------------------------------------------
// Matrix Scenario 3: Correlated Run Contract (All 5 profiles)
// ---------------------------------------------------------------------------

fn check_correlated_run_contract(profile: Profile) {
    let mut driver = ready_driver(profile);

    // Non-Send prompt modes and non-prompt commands are rejected.
    for bad in [
        prompt_command("queued", PromptMode::Queue),
        prompt_command("steered", PromptMode::Steer),
        Command::Compact,
        Command::Interrupt,
    ] {
        assert!(
            driver
                .adapter_mut()
                .command_for_run(RunId::new(), bad)
                .is_err(),
            "{profile:?}: command_for_run must reject non-Send / non-prompt commands"
        );
    }

    // First correlated run starts cleanly with ProviderEvent::Started first.
    let run1 = RunId::new();
    let start_step = driver
        .adapter_mut()
        .command_for_run(run1, prompt_command("run work", PromptMode::Send))
        .unwrap();
    assert!(
        matches!(
            start_step.events.first(),
            Some(Event::Execution {
                run,
                event: ProviderEvent::Started { key }
            }) if *run == run1 && !key.is_empty()
        ),
        "{profile:?}: command_for_run must emit ProviderEvent::Started as its first event, got {:?}",
        start_step.events.first()
    );

    // Concurrent run is rejected before and after turn confirmation.
    assert!(
        driver
            .adapter_mut()
            .command_for_run(RunId::new(), prompt_command("concurrent", PromptMode::Send))
            .is_err(),
        "{profile:?}: concurrent command_for_run must be rejected while submitted"
    );
    let (turn1, _) = driver.confirm_turn_started(&start_step);
    assert!(
        driver
            .adapter_mut()
            .command_for_run(RunId::new(), prompt_command("concurrent", PromptMode::Send))
            .is_err(),
        "{profile:?}: concurrent command_for_run must be rejected while running"
    );

    let _ = driver.deliver_assistant_reply(&turn1, "done");
    let end_events = driver.finish_turn(&turn1);
    assert!(
        end_events.iter().any(|event| matches!(
            event,
            Event::Execution {
                run,
                event: ProviderEvent::Settled
            } if *run == run1
        )),
        "{profile:?}: correlated run must emit ProviderEvent::Settled"
    );
    assert!(
        end_events.iter().any(|event| matches!(
            event,
            Event::Execution {
                run,
                event: ProviderEvent::Finished {
                    outcome: Kind::Succeeded
                }
            } if *run == run1
        )),
        "{profile:?}: correlated run must emit ProviderEvent::Finished(Succeeded)"
    );

    // Once settled, a subsequent correlated run can be admitted.
    let run2 = RunId::new();
    let second = driver
        .adapter_mut()
        .command_for_run(run2, prompt_command("second run", PromptMode::Send))
        .unwrap();
    assert!(matches!(
        second.events.first(),
        Some(Event::Execution {
            run,
            event: ProviderEvent::Started { .. }
        }) if *run == run2
    ));
    let (turn2, _) = driver.confirm_turn_started(&second);
    let _ = driver.finish_turn(&turn2);
}

// ---------------------------------------------------------------------------
// Matrix Scenario 4: Stop Attribution & Close Drain (All 5 profiles)
// ---------------------------------------------------------------------------

fn check_stop_attribution_and_close_drain(profile: Profile) {
    let mut driver = ready_driver(profile);
    let mut stops = StopAttribution::default();

    // 1. Normal reader interrupt + stop attribution.
    let prompt_step = driver
        .adapter_mut()
        .command(prompt_command("work to stop", PromptMode::Send))
        .unwrap();
    stops.note_turn_started();
    let (turn, _) = driver.confirm_turn_started(&prompt_step);

    let stop_step = driver.adapter_mut().interrupt_by_reader().unwrap();
    assert!(
        !stop_step.writes.is_empty(),
        "{profile:?}: interrupt_by_reader must write a stop frame"
    );
    stops.note_stop(Some(StopCause::Person), true);

    let mut end_events = driver.finish_interrupted_turn(&turn, &stop_step);
    let mut remembered = Vec::new();
    let reach = driver.adapter().stop_reach();
    stops.attribute_events(&mut end_events, reach, |marker, cause| {
        remembered.push((marker.to_owned(), cause.clone()));
        driver.adapter_mut().remember_stop(marker, cause);
    });
    assert!(
        end_events.contains(&Event::TurnSettled),
        "{profile:?}: interrupted turn must emit TurnSettled"
    );
    assert!(
        end_events.iter().any(|event| matches!(
            event,
            Event::TurnFinished {
                outcome: Kind::Cancelled | Kind::Interrupted,
                ..
            }
        )),
        "{profile:?}: interrupted turn must emit Cancelled or Interrupted"
    );
    if driver.emits_stop_marker_on_interrupt() {
        assert_eq!(
            remembered.len(),
            1,
            "{profile:?}: reader stop must attribute and remember the stop marker"
        );
        assert_eq!(remembered[0].1, StopCause::Person);
    }

    // 2. Late / post-settled stop must never leak onto the next turn (#11513).
    stops.note_stop(Some(StopCause::agent("lead")), false);
    let mut later_events = driver.deliver_unattributed_stop_turn();
    let mut leaked = Vec::new();
    let reach = driver.adapter().stop_reach();
    stops.attribute_events(&mut later_events, reach, |marker, cause| {
        leaked.push((marker.to_owned(), cause.clone()));
    });
    assert!(
        leaked.is_empty(),
        "{profile:?}: late post-settled stop must never leak onto the next turn"
    );
    for event in &later_events {
        if let Event::Item(item) = event
            && chat::is_unattributed_stop(item)
        {
            assert_eq!(
                chat::stop_cause(&item.content),
                None,
                "{profile:?}: later turn stop marker must stay unattributed"
            );
        }
    }

    // 3. Close drain (`interrupt_for_close`) cleanly interrupts an active turn.
    let mut close_driver = ready_driver(profile);
    let prompt_step = close_driver
        .adapter_mut()
        .command(prompt_command("work before close", PromptMode::Send))
        .unwrap();
    let (close_turn, _) = close_driver.confirm_turn_started(&prompt_step);
    let close_stop = close_driver.adapter_mut().interrupt_for_close().unwrap();
    assert!(
        !close_stop.writes.is_empty(),
        "{profile:?}: interrupt_for_close must write a stop frame"
    );
    let close_end = close_driver.finish_interrupted_turn(&close_turn, &close_stop);
    assert!(
        close_end.contains(&Event::TurnSettled),
        "{profile:?}: close drain must settle the interrupted turn"
    );
    assert_eq!(
        last_busy(&close_end),
        Some(false),
        "{profile:?}: close drain must leave the conversation idle"
    );
}

// ---------------------------------------------------------------------------
// Matrix Scenario 5: Buffered Queue Custody & Hold
//   (Claude, ACP Antigravity, ACP Muse, OMP + Codex non-buffered contract)
// ---------------------------------------------------------------------------

fn check_buffered_queue_custody_and_hold(profile: Profile) {
    let mut driver = ready_driver(profile);

    if driver.supports_buffered_queue() {
        // 1. FIFO enqueue + recovery_queue custody across prepare / write.
        let prompt_step = driver
            .adapter_mut()
            .command(prompt_command("active", PromptMode::Send))
            .unwrap();
        let (turn, _) = driver.confirm_turn_started(&prompt_step);

        let q1 = driver
            .adapter_mut()
            .command(prompt_command("first", PromptMode::Queue))
            .unwrap();
        assert!(
            q1.writes.is_empty(),
            "{profile:?}: buffered queue must not write immediately while busy"
        );
        assert!(
            q1.events
                .iter()
                .any(|event| matches!(event, Event::QueueChanged(list) if list.len() == 1 && list[0].text == "first")),
            "{profile:?}: first queue must publish QueueChanged([first])"
        );
        let q2 = driver
            .adapter_mut()
            .command(prompt_command("second", PromptMode::Queue))
            .unwrap();
        assert!(
            q2.writes.is_empty(),
            "{profile:?}: second buffered queue must not write immediately while busy"
        );
        assert!(
            q2.events
                .iter()
                .any(|event| matches!(event, Event::QueueChanged(list) if list.len() == 2 && list[0].text == "first" && list[1].text == "second")),
            "{profile:?}: second queue must publish FIFO QueueChanged([first, second])"
        );

        let texts = |adapter: &dyn Adapter| -> Vec<String> {
            adapter
                .recovery_queue()
                .expect("buffered queue adapter must report recovery_queue")
                .into_iter()
                .map(|m| m.text)
                .collect()
        };
        assert_eq!(texts(driver.adapter()), vec!["first", "second"]);

        // Clean turn end reserves the next queued turn.
        let _ = driver.finish_turn(&turn);
        assert!(
            driver.adapter().queued_turn_pending(),
            "{profile:?}: clean end with waiting queue must reserve next turn"
        );
        assert_eq!(texts(driver.adapter()), vec!["first", "second"]);

        // Preparing stages "first" as unwritten; recovery_queue keeps it until written.
        let prepared = driver.adapter_mut().prepare_queued_turn().unwrap();
        let Some(HeldPrompt::Turn(req_id)) = prepared.held_prompt else {
            panic!("{profile:?}: prepare_queued_turn must hold its Turn prompt");
        };
        assert_eq!(
            texts(driver.adapter()),
            vec!["first", "second"],
            "{profile:?}: unwritten prepared prompt must stay in recovery_queue"
        );
        driver.adapter_mut().queued_turn_written(req_id);
        let expected_after_write: Vec<&str> = if driver.batches_queued_turn() {
            Vec::new()
        } else {
            vec!["second"]
        };
        assert_eq!(
            texts(driver.adapter()),
            expected_after_write,
            "{profile:?}: written prompt(s) must leave recovery_queue"
        );

        // 2. Held for the reader: interrupting holds the queue and login_recovered does not release it.
        let (first_turn, _) = driver.confirm_turn_started(&prepared);
        let held_text = if driver.batches_queued_turn() {
            driver
                .adapter_mut()
                .command(prompt_command("held-by-stop", PromptMode::Queue))
                .unwrap();
            "held-by-stop"
        } else {
            "second"
        };
        let stop_step = driver.adapter_mut().interrupt_by_reader().unwrap();
        let _ = driver.finish_interrupted_turn(&first_turn, &stop_step);
        assert!(
            !driver.adapter().queued_turn_pending(),
            "{profile:?}: reader stop must hold remaining queue"
        );
        assert_eq!(texts(driver.adapter()), vec![held_text]);

        driver.adapter_mut().login_recovered();
        assert!(
            !driver.adapter().queued_turn_pending(),
            "{profile:?}: login_recovered must not release what a Stop holds"
        );

        // Reader explicitly releasing queue starts "second".
        let released = driver
            .adapter_mut()
            .command(Command::SendQueuedNow)
            .unwrap();
        if let Some(HeldPrompt::Turn(id)) = released.held_prompt {
            driver.adapter_mut().queued_turn_written(id);
        }
        let (second_turn, _) = driver.confirm_turn_started(&released);
        let _ = driver.finish_turn(&second_turn);
        assert!(texts(driver.adapter()).is_empty());

        // 3. Held for sign-in: a sign-in failure holds the queue; login_recovered
        //    releases it only on providers that reread sign-in.
        let p3 = driver
            .adapter_mut()
            .command(prompt_command("before-auth", PromptMode::Send))
            .unwrap();
        let (auth_turn, _) = driver.confirm_turn_started(&p3);
        driver
            .adapter_mut()
            .command(prompt_command("after-login", PromptMode::Queue))
            .unwrap();
        let _ = driver.fail_turn_for_sign_in(&auth_turn);
        assert!(
            !driver.adapter().queued_turn_pending(),
            "{profile:?}: sign-in failure must hold queue"
        );
        assert_eq!(texts(driver.adapter()), vec!["after-login"]);

        driver.adapter_mut().login_recovered();
        assert_eq!(
            driver.adapter().queued_turn_pending(),
            driver.releases_sign_in_hold_on_login(),
            "{profile:?}: login_recovered SignIn hold release mismatch"
        );
        if driver.releases_sign_in_hold_on_login() {
            // It goes as any other queued turn does, and only once.
            let resumed = driver.adapter_mut().prepare_queued_turn().unwrap();
            let Some(HeldPrompt::Turn(id)) = resumed.held_prompt else {
                panic!("{profile:?}: a released queue must hold its Turn prompt");
            };
            assert_eq!(texts(driver.adapter()), vec!["after-login"]);
            driver.adapter_mut().queued_turn_written(id);
            let (turn, _) = driver.confirm_turn_started(&resumed);
            let _ = driver.finish_turn(&turn);
            assert!(!driver.adapter().queued_turn_pending());
            assert!(texts(driver.adapter()).is_empty());
        }

        if driver.keeps_hold_across_runs() {
            check_hold_across_runs(profile);
        }
    } else {
        // Server-queued providers (Codex) do not claim adapter-buffered turn reservations.
        assert!(!driver.adapter().queued_turn_pending());
        assert!(driver.adapter_mut().prepare_queued_turn().is_err());
    }
}

/// What a reader's Stop left waiting stays theirs while an agent's run works,
/// and follows what they send next, in order, a turn each.
fn check_hold_across_runs(profile: Profile) {
    let mut driver = ready_driver(profile);
    let active = driver
        .adapter_mut()
        .command(prompt_command("active", PromptMode::Send))
        .unwrap();
    let (turn, _) = driver.confirm_turn_started(&active);
    for text in ["held-1", "held-2"] {
        let queued = driver
            .adapter_mut()
            .command(prompt_command(text, PromptMode::Queue))
            .unwrap();
        assert!(queued.writes.is_empty(), "{profile:?}: {text} was written");
    }
    let stop = driver.adapter_mut().interrupt_by_reader().unwrap();
    let _ = driver.finish_interrupted_turn(&turn, &stop);

    let waiting = |adapter: &dyn Adapter| -> Vec<String> {
        adapter
            .recovery_queue()
            .expect("a held queue must be recoverable")
            .into_iter()
            .map(|message| message.text)
            .collect()
    };
    assert_eq!(waiting(driver.adapter()), ["held-1", "held-2"]);

    let run = driver
        .adapter_mut()
        .command_for_run(RunId::new(), prompt_command("agent run", PromptMode::Send))
        .unwrap();
    let (run_turn, _) = driver.confirm_turn_started(&run);
    let _ = driver.finish_turn(&run_turn);
    assert!(
        !driver.adapter().queued_turn_pending(),
        "{profile:?}: the end of a run must not send what waits for the reader"
    );
    assert_eq!(waiting(driver.adapter()), ["held-1", "held-2"]);

    let written = |step: &Step| -> Vec<String> {
        step.writes
            .iter()
            .filter(|write| write["type"] == "user")
            .map(|write| {
                let content = &write["message"]["content"];
                content
                    .as_str()
                    .or_else(|| content[0]["text"].as_str())
                    .unwrap()
                    .to_owned()
            })
            .collect()
    };
    let next = driver
        .adapter_mut()
        .command(prompt_command("third", PromptMode::Send))
        .unwrap();
    assert_eq!(written(&next), ["third"]);
    let (turn, _) = driver.confirm_turn_started(&next);
    let _ = driver.finish_turn(&turn);
    for (text, left) in [("held-1", vec!["held-2"]), ("held-2", vec![])] {
        assert!(
            driver.adapter().queued_turn_pending(),
            "{profile:?}: {text} must follow the reader's message"
        );
        let step = driver.adapter_mut().prepare_queued_turn().unwrap();
        assert_eq!(written(&step), [text]);
        let Some(HeldPrompt::Turn(id)) = step.held_prompt else {
            panic!("{profile:?}: {text} must stay held until written");
        };
        driver.adapter_mut().queued_turn_written(id);
        let (turn, _) = driver.confirm_turn_started(&step);
        assert_eq!(waiting(driver.adapter()), left);
        let _ = driver.finish_turn(&turn);
    }
    assert!(!driver.adapter().queued_turn_pending());
}

// ---------------------------------------------------------------------------
// Matrix Scenario 6: Courier Steer Contract (All 5 profiles)
// ---------------------------------------------------------------------------

fn check_courier_steer_contract(profile: Profile) {
    let mut driver = ready_driver(profile);
    assert_eq!(
        driver.adapter().takes_courier_steers(),
        driver.supports_courier_steer(),
        "{profile:?}: takes_courier_steers capability mismatch"
    );

    if !driver.supports_courier_steer() {
        assert!(!driver.adapter().courier_steers());
        assert!(!driver.adapter().courier_steer_pending());
        assert!(!driver.adapter().courier_steer_unrun_at_close());
        assert!(driver.adapter_mut().take_courier_steer().is_none());
        return;
    }

    // Idle conversation cannot be courier-steered.
    assert!(
        !driver.adapter().courier_steers(),
        "{profile:?}: idle conversation must not accept courier steers"
    );
    assert!(
        driver
            .adapter_mut()
            .courier_steer(prompt_command("too early", PromptMode::Steer))
            .is_err(),
        "{profile:?}: courier_steer while idle must fail"
    );

    // Start and confirm a turn -> courier steering becomes available.
    let prompt_step = driver
        .adapter_mut()
        .command(prompt_command("running work", PromptMode::Send))
        .unwrap();
    let (mut turn, _) = driver.confirm_turn_started(&prompt_step);
    assert!(
        driver.adapter().courier_steers(),
        "{profile:?}: confirmed active turn must allow courier steer"
    );

    // Non-Steer command is rejected.
    assert!(
        driver
            .adapter_mut()
            .courier_steer(prompt_command("wrong mode", PromptMode::Send))
            .is_err(),
        "{profile:?}: courier_steer must reject PromptMode::Send"
    );

    // First steer: single-flight pending + unrun_at_close contract.
    let steer1 = driver
        .adapter_mut()
        .courier_steer(prompt_command("steer-accept", PromptMode::Steer))
        .unwrap();
    assert!(
        driver.adapter().courier_steer_pending(),
        "{profile:?}: courier_steer_pending must be true while in flight"
    );
    assert_eq!(
        driver.adapter().courier_steer_unrun_at_close(),
        driver.expects_courier_unrun_at_close(),
        "{profile:?}: courier_steer_unrun_at_close mismatch while in flight"
    );
    assert!(
        !driver.adapter().courier_steers(),
        "{profile:?}: single-flight must disallow a second concurrent courier steer"
    );
    assert!(
        driver
            .adapter_mut()
            .courier_steer(prompt_command("second-in-flight", PromptMode::Steer))
            .is_err(),
        "{profile:?}: second concurrent courier_steer must fail"
    );

    // Accept first steer -> outcome delivered once, pending cleared.
    let _ = driver.accept_courier_steer(&mut turn, &steer1);
    assert!(!driver.adapter().courier_steer_pending());
    assert!(!driver.adapter().courier_steer_unrun_at_close());
    assert_eq!(
        driver.adapter_mut().take_courier_steer(),
        Some(Ok(())),
        "{profile:?}: accepted courier steer must yield Some(Ok(()))"
    );
    assert!(
        driver.adapter_mut().take_courier_steer().is_none(),
        "{profile:?}: take_courier_steer must consume the outcome"
    );

    // Second steer -> refused -> outcome is Some(Err(..)) consumed once.
    let steer2 = driver
        .adapter_mut()
        .courier_steer(prompt_command("steer-refuse", PromptMode::Steer))
        .unwrap();
    assert!(driver.adapter().courier_steer_pending());
    let _ = driver.refuse_courier_steer(&turn, &steer2);
    assert!(!driver.adapter().courier_steer_pending());
    assert!(
        matches!(driver.adapter_mut().take_courier_steer(), Some(Err(_))),
        "{profile:?}: refused courier steer must yield Some(Err(_))"
    );
    assert!(driver.adapter_mut().take_courier_steer().is_none());

    let _ = driver.finish_turn(&turn);
}

// ---------------------------------------------------------------------------
// Matrix Scenario 7: Permission / Answer Classification Consistency
//   (All 5 profiles)
// ---------------------------------------------------------------------------

fn check_permission_answer_classification(profile: Profile) {
    let mut driver = ready_driver(profile);
    let probe = driver.deliver_permission_request();
    let req = &probe.request;

    // Every profile recognizes its own pending request and does not treat
    // unknown requests or unknown action IDs as answerable.
    assert_eq!(
        driver.adapter().only_a_person_answers(req),
        Some(false),
        "{profile:?}: recognized permission request must classify as Some(false)"
    );
    assert_eq!(
        driver.adapter().answer_lasts("unknown-request-id", "allow"),
        None,
        "{profile:?}: unknown request ID must return None for answer_lasts"
    );
    assert_eq!(
        driver.adapter().answer_lasts(&req.id, "nonexistent-action"),
        None,
        "{profile:?}: unknown action ID must return None for answer_lasts"
    );
    assert_eq!(
        driver.adapter().plain_answer(req, "nonexistent-action"),
        None,
        "{profile:?}: unknown action ID must return None for plain_answer"
    );

    // Decline action invariants.
    assert!(
        driver.adapter().answer_declines(&req.id, probe.decline),
        "{profile:?}: decline action '{}' must satisfy answer_declines",
        probe.decline
    );
    assert_eq!(
        driver.adapter().answer_lasts(&req.id, probe.decline),
        Some(false),
        "{profile:?}: decline action must not last"
    );
    assert_eq!(
        driver.adapter().plain_answer(req, probe.decline),
        probe.decline_plain,
        "{profile:?}: decline action plain_answer mismatch"
    );

    // One-shot allow action invariants.
    if let Some(allow_once) = probe.allow_once {
        assert!(
            !driver.adapter().answer_declines(&req.id, allow_once),
            "{profile:?}: allow_once action '{allow_once}' must not decline"
        );
        assert_eq!(
            driver.adapter().answer_lasts(&req.id, allow_once),
            Some(false),
            "{profile:?}: allow_once action must not last"
        );
        assert_eq!(
            driver.adapter().plain_answer(req, allow_once),
            Some(PlainAnswer::Allow),
            "{profile:?}: allow_once action must classify as PlainAnswer::Allow"
        );
    }

    // Lasting grant invariants (never a one-tap plain answer).
    if let Some(lasting) = probe.lasting {
        assert!(
            !driver.adapter().answer_declines(&req.id, lasting),
            "{profile:?}: lasting allow '{lasting}' must not decline"
        );
        assert_eq!(
            driver.adapter().answer_lasts(&req.id, lasting),
            Some(true),
            "{profile:?}: lasting allow '{lasting}' must report answer_lasts == Some(true)"
        );
        assert_eq!(
            driver.adapter().plain_answer(req, lasting),
            None,
            "{profile:?}: lasting allow '{lasting}' must never classify as plain_answer"
        );
    }

    // Answering resolves the request and clears pending classification.
    let resolved = driver
        .adapter_mut()
        .command(Command::Answer {
            request_id: req.id.clone(),
            action: probe.decline.into(),
            answers: Vec::new(),
        })
        .unwrap();
    assert!(
        resolved
            .events
            .iter()
            .any(|event| matches!(event, Event::RequestResolved { id } if id == &req.id)),
        "{profile:?}: answering must emit Event::RequestResolved"
    );
    assert_eq!(
        driver.adapter().answer_lasts(&req.id, probe.decline),
        None,
        "{profile:?}: resolved request must return None for answer_lasts"
    );
}

macro_rules! profile_conformance_suite {
    ($module:ident, $profile:expr) => {
        mod $module {
            use super::*;

            #[test]
            fn init_and_readiness() {
                check_init_and_readiness($profile);
            }

            #[test]
            fn plain_turn_lifecycle() {
                check_plain_turn_lifecycle($profile);
            }

            #[test]
            fn correlated_run_contract() {
                check_correlated_run_contract($profile);
            }

            #[test]
            fn stop_attribution_and_close_drain() {
                check_stop_attribution_and_close_drain($profile);
            }

            #[test]
            fn buffered_queue_custody_and_hold() {
                check_buffered_queue_custody_and_hold($profile);
            }

            #[test]
            fn courier_steer_contract() {
                check_courier_steer_contract($profile);
            }

            #[test]
            fn permission_answer_classification() {
                check_permission_answer_classification($profile);
            }
        }
    };
}

profile_conformance_suite!(claude, Profile::Claude);
profile_conformance_suite!(codex, Profile::Codex);
profile_conformance_suite!(acp_antigravity, Profile::AcpAntigravity);
profile_conformance_suite!(acp_muse, Profile::AcpMuse);
profile_conformance_suite!(acp_opencode, Profile::AcpOpenCode);
profile_conformance_suite!(acp_vibe, Profile::AcpVibe);
profile_conformance_suite!(omp, Profile::Omp);

mod acp_muse_extensions {
    use super::*;

    #[test]
    fn muse_read_only_launch_and_no_auto_update_env() {
        let home = tempfile::tempdir().unwrap();
        let launch = Launch {
            provider: Provider::Muse,
            recipe: LaunchRecipe {
                program: "muse".into(),
                arguments: crate::agent::muse::READ_ONLY_OPTIONS
                    .map(str::to_owned)
                    .to_vec(),
                working_directory: home.path().to_path_buf(),
                environment: BTreeMap::new(),
                unset_environment: Default::default(),
            },
            session_id: None,
            draft_model: None,
        };
        let (spec, mut adapter) =
            super::super::acp::create(&super::super::acp::muse::PROFILE, &launch).unwrap();
        assert_eq!(
            spec.arguments,
            [
                "acp",
                "--contributor-mode",
                "off",
                "--disable-write",
                "--disable-shell"
            ]
        );
        assert_eq!(
            spec.environment
                .get("MUSE_NO_AUTO_UPDATE")
                .map(String::as_str),
            Some("1")
        );
        let init = adapter.initialize().unwrap();
        let opened = adapter
            .receive(json!({
                "jsonrpc": "2.0",
                "id": init.writes[0]["id"],
                "result": {
                    "protocolVersion": 1,
                    "agentCapabilities": {"loadSession": true, "sessionCapabilities": {"list": {}, "resume": {}}},
                    "agentInfo": {"name": "muse", "version": "1.5.5"}
                }
            }))
            .unwrap();
        let configured = adapter
            .receive(json!({
                "jsonrpc": "2.0",
                "id": opened.writes[0]["id"],
                "result": {
                    "sessionId": "01a1f155-1f9e-7081-b35f-88ead0a9187d",
                    "modes": {
                        "currentModeId": "onRequest",
                        "availableModes": [
                            {"id": "onRequest", "name": "Ask on request"},
                            {"id": "denyUnmatched", "name": "Deny unmatched actions"}
                        ]
                    },
                    "configOptions": [{
                        "id": "mode",
                        "name": "Mode",
                        "category": "mode",
                        "type": "select",
                        "currentValue": "onRequest",
                        "options": [
                            {"value": "onRequest", "name": "Ask on request"},
                            {"value": "denyUnmatched", "name": "Deny unmatched actions"}
                        ]
                    }]
                }
            }))
            .unwrap();
        assert_eq!(configured.writes[0]["method"], "session/set_config_option");
        assert_eq!(configured.writes[0]["params"]["configId"], "mode");
        assert_eq!(configured.writes[0]["params"]["value"], "denyUnmatched");
    }

    #[test]
    fn muse_handles_subagents_reports_usage_updates_and_dynamic_config_options() {
        let mut driver = AcpDriver::new(Profile::AcpMuse);
        let initial = driver.adapter_mut().initialize().unwrap();
        driver.complete_handshake(initial);

        // Dynamic configOption addition when switching to a model with thought_level.
        let switch = driver
            .adapter_mut()
            .command(Command::SetModel {
                model: "muse-spark-1.2".into(),
                reasoning: None,
            })
            .unwrap();
        let set_req = &switch.writes[0];
        let switched = driver
            .adapter_mut()
            .receive(json!({
                "jsonrpc": "2.0",
                "id": set_req["id"],
                "result": {
                    "configOptions": [
                        {
                            "id": "mode",
                            "name": "Mode",
                            "category": "mode",
                            "type": "select",
                            "currentValue": "onRequest",
                            "options": [{"value": "onRequest", "name": "Ask on request"}]
                        },
                        {
                            "id": "model",
                            "name": "Model",
                            "category": "model",
                            "type": "select",
                            "currentValue": "muse-spark-1.2",
                            "options": [{"value": "muse-spark-1.2", "name": "muse-spark-1.2"}]
                        },
                        {
                            "id": "thought_level",
                            "name": "Reasoning effort",
                            "category": "thought_level",
                            "type": "select",
                            "currentValue": "xhigh",
                            "options": [{"value": "xhigh", "name": "Deepest analysis"}]
                        }
                    ]
                }
            }))
            .unwrap();
        assert!(switched.events.iter().any(|event| matches!(
            event,
            Event::ActiveModel(Some(active))
                if active.id == "muse-spark-1.2" && active.reasoning.as_deref() == Some("xhigh")
        )));

        // Start a turn, spawn a subagent, receive usage_update & pushed subagent_result.
        let prompt_step = driver
            .adapter_mut()
            .command(prompt_command("Verify with a subagent", PromptMode::Send))
            .unwrap();
        let (turn, _) = driver.confirm_turn_started(&prompt_step);

        let sub_id = "01a2c8e9-7777-7000-8000-000000000099";
        let spawn_frame = driver.update_frame(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "spawn-1",
            "name": "subagent_spawn",
            "status": "completed",
            "rawInput": {"task_name": "checker", "objective": "Check build"},
            "rawOutput": {"subagent_id": sub_id}
        }));
        let spawned = driver.adapter_mut().receive(spawn_frame).unwrap();
        assert!(spawned.events.iter().any(|event| matches!(
            event,
            Event::Subagent { id, status: Some(chat::ToolStatus::Running), .. } if id == "tool:spawn-1"
        )));

        let usage_frame = driver.update_frame(json!({
            "sessionUpdate": "usage_update",
            "used": 4200,
            "size": 128000
        }));
        let usage = driver.adapter_mut().receive(usage_frame).unwrap();
        assert!(usage.events.iter().any(|event| matches!(
            event,
            Event::Usage(u) if u.context_tokens == 4200 && u.context_limit == 128000
        )));

        let report_frame = driver.update_frame(json!({
            "sessionUpdate": "user_message_chunk",
            "content": {
                "type": "text",
                "text": format!("<subagent_result subagent_id=\"{sub_id}\" task_name=\"checker\"><result>Build is green.</result></subagent_result>")
            },
            "_meta": {"dev.muse": {"source": "subagent_result", "subagent_id": sub_id}}
        }));
        let report = driver.adapter_mut().receive(report_frame).unwrap();
        assert!(report.events.iter().any(|event| matches!(
            event,
            Event::Item(item) if matches!(
                &item.content,
                ItemContent::Delivery {
                    kind: chat::DeliveryKind::Report,
                    sender,
                    body,
                    ..
                } if sender == "tool:spawn-1" && body == "Build is green."
            )
        )));

        let ended = driver.finish_turn(&turn);
        assert!(
            ended
                .iter()
                .any(|event| matches!(event, Event::TurnFinished { .. }))
        );
    }
}
