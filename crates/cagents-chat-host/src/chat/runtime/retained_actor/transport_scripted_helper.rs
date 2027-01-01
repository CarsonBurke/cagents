//! A scripted retained helper for daemon tests. It serves semantic outcomes
//! and cached reads through the real proxy and socket exchange, without a
//! provider or a helper process. A held reply leaves other connections free.
use super::*;
use crate::terminal_ipc::ServerResponse;
use std::sync::{atomic::AtomicBool, mpsc};

type PendingReply<T> = mpsc::Sender<mpsc::Sender<T>>;
type PendingInputDecision = Result<Option<mpsc::Receiver<()>>, String>;

/// What the scripted helper reports and what the daemon asked of it.
#[derive(Default)]
pub struct Script {
    pub confirmed_session: Option<String>,
    pub continuity_loss: Option<ContinuityLoss>,
    pub retained_runs: Vec<crate::model::RunId>,
    /// What the provider names its conversation, once it does.
    pub session_id: Option<String>,
    /// What the provider does now; idle until the test says otherwise.
    pub activity: Option<crate::agent::ActivityState>,
    /// The provider has yet to come up.
    pub starting: bool,
    /// The turn the agent itself is in, rather than only a subagent of its,
    /// or was in last.
    pub busy: bool,
    pub turn: u64,
    /// How often the agent became free for a message.
    pub prompts: u64,
    pub failure: Option<String>,
    pub finished_at: Option<u64>,
    pub prompt_cache: chat::prompt_cache::Activity,
    /// The conversation's context as of its latest usage reading.
    pub context_tokens: Option<u64>,
    pub latest: chat::latest::Latest,
    /// What goes on for the agent while it does nothing itself.
    pub background: Option<crate::agent::background::Background>,
    pub background_commands: Vec<String>,
    /// What a helper that shows its provider's own ids says the provider
    /// asks, and how it reads each; none for one that makes its own.
    pub unbound_requests: Option<(Vec<chat::Request>, BTreeMap<String, chat::RequestReading>)>,
    /// The provider's process ended by itself.
    pub exited: bool,
    /// What a helper that records it says of that end, from when it begins
    /// to take the provider down.
    pub worked_at_exit: Option<bool>,
    /// What its provider process was started to keep to beyond its mode.
    pub delegation_restrictions: Vec<Restriction>,
    /// It runs without the sandbox its provider otherwise keeps. None where
    /// the helper is of a version that doesn't say.
    pub sandbox_lifted: Option<bool>,
    /// The helper is of a version that says nothing of them.
    pub predates_restrictions: bool,
    /// The conversation it gives a reader; none while there is nothing new.
    pub snapshot: Option<Snapshot>,
    /// Unacknowledged outcomes, in sequence order.
    pub outbox: Vec<OutboxEntry>,
    pub outbox_ack: u64,
    /// The latest turn's count, and the outcome sequence it started after.
    pub attention_turn: Option<(u64, u64)>,
    /// The helper is of a version that predates `takes_once`.
    pub predates_takes_once: bool,
    /// The helper is of a version that predates `"taken_or_pending"` and only
    /// serves `"taken"`.
    pub predates_taken_or_pending: bool,
    /// Whether the helper reports [`chat::Capabilities::stops_schedule`].
    pub stops_schedule: bool,
    /// Override for [`Resident::scheduled_turn`] when set.
    pub scheduled_turn: Option<bool>,
    /// Names settled as taken on the scripted helper.
    pub taken_names: Vec<String>,
    /// Names still admitted and awaiting settlement on the scripted helper.
    pub pending_names: Vec<String>,
    /// When set, `"taken_or_pending"` returns this error.
    pub fail_taken_or_pending: Option<String>,
    /// When set, `"input"` refuses [`chat::Command::RunScheduled`] with this
    /// reason after checking `ALREADY_TAKEN`.
    pub refuse_scheduled_runs: Option<String>,
    /// When set, `"input"` settles [`chat::Command::RunScheduled`] as
    /// [`InputState::Unknown`] with this reason after checking `ALREADY_TAKEN`.
    pub unacknowledged_scheduled_runs: Option<String>,
    /// Accepted [`chat::Command::RunScheduled`] inputs as `(names, prompt)`.
    pub scheduled_runs: Vec<(Vec<String>, String)>,
    /// Accepted `IdlePrompt` inputs as `(names, text)`.
    pub idle_prompts: Vec<(Vec<String>, String)>,
    /// Names carried by each `"input"` request, in arrival order.
    pub input_names_received: Vec<Vec<String>>,
    /// Number of `"input"` requests accepted (excluding `ALREADY_TAKEN` refusals).
    pub inputs_executed: usize,
    /// Every method the daemon called, in order.
    pub calls: Vec<String>,
    changed: u64,
    pending_presentation: Option<PendingReply<ServerResponse>>,
    pending_input: Option<PendingReply<PendingInputDecision>>,
    pending_json: BTreeMap<&'static str, PendingReply<Value>>,
}

impl Script {
    pub fn calls_of(&self, method: &str) -> usize {
        self.calls.iter().filter(|call| *call == method).count()
    }
}

pub struct ScriptedHelper {
    pub script: Arc<Mutex<Script>>,
    actor_instance: uuid::Uuid,
    socket: PathBuf,
    stop: Arc<AtomicBool>,
    server: Option<thread::JoinHandle<()>>,
    _root: tempfile::TempDir,
}

impl ScriptedHelper {
    /// A proxy for `source`'s retained actor, whose helper is this script.
    pub(crate) fn start(
        source: &chat::Session,
        scope: Result<crate::account::scope::LaunchAccountScope, String>,
        notify: Arc<dyn Fn(Update) + Send + Sync>,
    ) -> (RemoteActor, Self) {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let socket = root.path().join("scripted-helper.sock");
        let listener = crate::descriptor::bind(&socket).unwrap();
        let actor = RemoteActor::scripted_fixture(socket.clone(), source.clone(), scope, notify);
        let template = actor.state().as_ref().clone();
        let script = Arc::new(Mutex::new(Script {
            changed: template.changed,
            ..Script::default()
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let server = thread::spawn({
            let script = script.clone();
            let stop = stop.clone();
            move || {
                thread::scope(|scope| {
                    for stream in listener.incoming() {
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        let Ok(stream) = stream else { continue };
                        let (template, script) = (&template, &script);
                        scope.spawn(move || serve_connection(stream, template, script));
                    }
                });
            }
        });
        let actor_instance = actor.identity().instance;
        (
            actor,
            Self {
                script,
                actor_instance,
                socket,
                stop,
                server: Some(server),
                _root: root,
            },
        )
    }

    /// Creates a fresh proxy attached to this same surviving helper socket and
    /// `actor_instance`, simulating a restarted daemon adopting the helper.
    pub(crate) fn reattach(
        &self,
        source: &chat::Session,
        scope: Result<crate::account::scope::LaunchAccountScope, String>,
    ) -> RemoteActor {
        let mut actor = RemoteActor::scripted_fixture(
            self.socket.clone(),
            source.clone(),
            scope,
            Arc::new(|_| {}),
        );
        actor.fixture_set_instance(self.actor_instance);
        actor
    }

    /// Hand the test a reply sender once the helper receives the next read.
    pub fn hold_next_presentation(&self) -> mpsc::Receiver<mpsc::Sender<ServerResponse>> {
        let (received, pending) = mpsc::channel();
        assert!(
            self.script
                .lock()
                .unwrap()
                .pending_presentation
                .replace(received)
                .is_none(),
            "a presentation is already scripted"
        );
        pending
    }

    /// Hand the test a JSON reply sender when the named method next arrives.
    pub fn hold_next_json(&self, method: &'static str) -> mpsc::Receiver<mpsc::Sender<Value>> {
        let (received, pending) = mpsc::channel();
        assert!(
            self.script
                .lock()
                .unwrap()
                .pending_json
                .insert(method, received)
                .is_none(),
            "a reply for {method} is already scripted"
        );
        pending
    }

    /// Holds the next `"input"` request before admission. Sending `Err(reason)`
    /// refuses it with a clean [`InputState::Acknowledged`] error without
    /// recording `taken`; sending `Ok(None)` admits and replies immediately;
    /// sending `Ok(Some(release))` admits first and waits for `release` before
    /// sending the receipt back to the daemon.
    pub fn hold_next_input(
        &self,
    ) -> mpsc::Receiver<mpsc::Sender<Result<Option<mpsc::Receiver<()>>, String>>> {
        let (received, pending) = mpsc::channel();
        assert!(
            self.script
                .lock()
                .unwrap()
                .pending_input
                .replace(received)
                .is_none(),
            "an input gate is already scripted"
        );
        pending
    }
}

fn serve_connection(stream: UnixStream, template: &Resident, state: &Mutex<Script>) {
    let Ok(request) = receive::<Invocation>(&stream, TIMEOUT) else {
        return;
    };
    let mut script = state.lock().unwrap();
    script.changed += 1;
    script.calls.push(request.method.clone());
    if request.method == "presentation_binary" {
        let pending = script.pending_presentation.take();
        drop(script);
        let reply = pending
            .ok_or_else(|| "The scripted helper has no presentation reply".to_string())
            .and_then(held_reply)
            .map(Box::new);
        let _ = deadline_io::send_binary_until(&stream, &reply, Instant::now() + TIMEOUT);
    } else if request.method == "input"
        && let Some(pending) = script.pending_input.take()
    {
        drop(script);
        let reply = match held_reply(pending) {
            Ok(Ok(after_admit)) => {
                let reply = {
                    let mut script = state.lock().unwrap();
                    answer(template, &mut script, request)
                };
                if let Some(release) = after_admit {
                    let _ = release.recv_timeout(crate::test_timing::EVENTUALLY);
                }
                reply
            }
            Ok(Err(reason)) => {
                let (identity, _payload): (InputIdentity, Value) =
                    serde_json::from_value(request.args).unwrap();
                let receipt = InputReceipt {
                    identity,
                    state: InputState::Acknowledged(Err(reason)),
                };
                Ok(serde_json::to_value(receipt).unwrap())
            }
            Err(error) => Err(error),
        };
        let _ = send(&stream, &reply, TIMEOUT);
    } else {
        let reply = if let Some(pending) = script.pending_json.remove(request.method.as_str()) {
            drop(script);
            held_reply(pending)
        } else {
            let reply = answer(template, &mut script, request);
            drop(script);
            reply
        };
        let _ = send(&stream, &reply, TIMEOUT);
    }
}

/// Waits for the test's reply as long as a test waits for anything, so a
/// held request outlasts every deadline the daemon puts on it.
fn held_reply<T>(pending: PendingReply<T>) -> Result<T, String> {
    let (reply, response) = mpsc::channel();
    pending.send(reply).map_err(|error| error.to_string())?;
    response
        .recv_timeout(crate::test_timing::EVENTUALLY)
        .map_err(|error| error.to_string())
}

fn answer(template: &Resident, script: &mut Script, request: Invocation) -> Result<Value, String> {
    match request.method.as_str() {
        "presentation_codec" => Ok(json!(true)),
        "own_window_codec" => Err(super::UNKNOWN_METHOD.into()),
        "state" => {
            let mut resident = template.clone();
            resident.changed = script.changed;
            resident.confirmed_session = script.confirmed_session.clone();
            resident.continuity_loss = script.continuity_loss.clone();
            resident.retained_runs = script.retained_runs.clone();
            if script.session_id.is_some() {
                resident.session_id.clone_from(&script.session_id);
            }
            if let Some(activity) = script.activity {
                resident.activity = activity;
            }
            resident.ready &= !script.starting;
            resident.busy |= script.busy;
            resident.close.turn_generation = resident.close.turn_generation.max(script.turn);
            resident.prompt_revision = script.prompts;
            if script.failure.is_some() {
                resident.failure.clone_from(&script.failure);
            }
            if script.finished_at.is_some() {
                resident.finished_at = script.finished_at;
            }
            if let Some(tokens) = script.context_tokens {
                resident.usage.context_tokens = tokens;
            }
            if script.prompt_cache != chat::prompt_cache::Activity::default() {
                resident.prompt_cache = script.prompt_cache.clone();
            }
            if !script.latest.is_empty() {
                resident.latest = Arc::new(script.latest.clone());
            }
            resident.background = script.background.clone();
            resident.background_commands = script.background_commands.clone();
            resident.worked_at_exit = script.worked_at_exit;
            if let Some((requests, readings)) = &script.unbound_requests {
                resident.requests.clone_from(requests);
                resident.request_readings.clone_from(readings);
                resident.binds_requests = false;
            }
            if script.exited {
                resident.activity = crate::agent::ActivityState::Unknown;
                resident.completed = true;
                resident.owns_work = false;
                resident.close.exited = true;
                resident.close.completed = true;
                resident.close.owns_work = false;
            }
            resident.delegation_restrictions =
                (!script.predates_restrictions).then(|| script.delegation_restrictions.clone());
            resident.sandbox_lifted = script.sandbox_lifted;
            if script.predates_takes_once {
                resident.takes_once = false;
            }
            resident.stops_schedule |= script.stops_schedule;
            if let Some(scheduled_turn) = script.scheduled_turn {
                resident.scheduled_turn = Some(scheduled_turn);
            }
            resident.outbox_ack = script.outbox_ack;
            resident.attention_turn = script.attention_turn;
            resident.outbox_latest = script
                .outbox
                .last()
                .map_or(script.outbox_ack, |entry| entry.sequence);
            Ok(serde_json::to_value(Some(resident)).unwrap())
        }
        "snapshot" => Ok(serde_json::to_value(&script.snapshot).unwrap()),
        "recognize_sources" | "preserve" | "retire_acknowledged_inputs" => Ok(Value::Null),
        "taken" if script.predates_taken_or_pending => {
            let (names,): (Vec<String>,) = serde_json::from_value(request.args).unwrap();
            let taken: Vec<String> = names
                .into_iter()
                .filter(|name| script.taken_names.contains(name))
                .collect();
            Ok(serde_json::to_value(taken).unwrap())
        }
        "taken_or_pending" => {
            if script.predates_taken_or_pending {
                return Err(super::UNKNOWN_METHOD.into());
            }
            if let Some(error) = &script.fail_taken_or_pending {
                return Err(error.clone());
            }
            let (names,): (Vec<String>,) = serde_json::from_value(request.args).unwrap();
            let taken: Vec<String> = names
                .iter()
                .filter(|name| script.taken_names.contains(name))
                .cloned()
                .collect();
            let pending: Vec<String> = names
                .into_iter()
                .filter(|name| script.pending_names.contains(name))
                .collect();
            Ok(serde_json::to_value((taken, pending)).unwrap())
        }
        "input" => {
            let (identity, payload): (InputIdentity, Value) =
                serde_json::from_value(request.args).unwrap();
            let parsed = serde_json::from_value::<InputPayload>(payload)
                .map_err(|error| error.to_string())?;
            let (names, inner) = match parsed {
                InputPayload::Once { names, input } => (names, *input),
                other => (Vec::new(), other),
            };
            script.input_names_received.push(names.clone());
            if names.iter().any(|name| {
                script.taken_names.contains(name) || script.pending_names.contains(name)
            }) {
                let receipt = InputReceipt {
                    identity,
                    state: InputState::Acknowledged(Err(ALREADY_TAKEN.into())),
                };
                return Ok(serde_json::to_value(receipt).unwrap());
            }
            if let InputPayload::Command {
                command: chat::Command::RunScheduled { prompt, .. },
                ..
            } = &inner
            {
                if let Some(reason) = &script.refuse_scheduled_runs {
                    let receipt = InputReceipt {
                        identity,
                        state: InputState::Acknowledged(Err(reason.clone())),
                    };
                    return Ok(serde_json::to_value(receipt).unwrap());
                }
                if let Some(reason) = &script.unacknowledged_scheduled_runs {
                    let receipt = InputReceipt {
                        identity,
                        state: InputState::Unknown(reason.clone()),
                    };
                    return Ok(serde_json::to_value(receipt).unwrap());
                }
                script.scheduled_runs.push((names.clone(), prompt.clone()));
            }
            if let InputPayload::IdlePrompt { text, .. } = &inner {
                script.idle_prompts.push((names.clone(), text.clone()));
            }
            let run = match &inner {
                InputPayload::Command { run, .. } | InputPayload::Mailbox { run, .. } => *run,
                _ => None,
            };
            for name in names {
                if !script.taken_names.contains(&name) {
                    script.taken_names.push(name);
                }
            }
            if let Some(run) = run
                && !script.retained_runs.contains(&run)
            {
                script.retained_runs.push(run);
            }
            script.inputs_executed += 1;
            let receipt = InputReceipt {
                identity,
                state: InputState::Acknowledged(Ok(())),
            };
            Ok(serde_json::to_value(receipt).unwrap())
        }
        "outbox_unacked" => Ok(serde_json::to_value(&script.outbox).unwrap()),
        "ack_outbox" => {
            let (through,): (u64,) = serde_json::from_value(request.args).unwrap();
            script.outbox.retain(|entry| entry.sequence > through);
            script.outbox_ack = script.outbox_ack.max(through);
            Ok(Value::Null)
        }
        "ack_loss" => {
            let (id,): (uuid::Uuid,) = serde_json::from_value(request.args).unwrap();
            let loss = script
                .continuity_loss
                .as_mut()
                .filter(|loss| loss.id == id)
                .ok_or("Continuity loss acknowledgement names another incident")?;
            loss.acknowledged = true;
            Ok(Value::Null)
        }
        method => Err(format!("The scripted helper does not serve {method}")),
    }
}

impl Drop for ScriptedHelper {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Wake the blocking accept so the server sees the stop.
        let _ = UnixStream::connect(&self.socket);
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
    }
}
