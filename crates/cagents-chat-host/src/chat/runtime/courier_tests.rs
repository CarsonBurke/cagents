//! Real local actor admission with a deterministic adapter barrier. This
//! exercises command dequeue, event reduction and actual `/bin/cat` pipe I/O;
//! it does not claim native Codex or Claude protocol qualification.
// The host crate's tests share these fixtures; no single build uses each.
#![cfg_attr(not(test), allow(dead_code))]
use super::*;
use crate::chat;
use crossbeam_channel::{Receiver, Sender};
use serde_json::{Value, json};

const REQUEST: &str = "courier-race-request";
const TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Observed {
    prompts: Mutex<Vec<String>>,
    /// What was steered into a running turn.
    steered: Mutex<Vec<String>>,
    compactions: std::sync::atomic::AtomicUsize,
    echoed: Mutex<Vec<String>>,
    /// How many times the actor told the daemon the courier may try again.
    prompt_available: std::sync::atomic::AtomicUsize,
}

struct GatedAdapter {
    entered: Sender<()>,
    release: Receiver<()>,
    observed: Arc<Observed>,
    fail_after_input: bool,
    compact_supported: bool,
    compaction_pending: bool,
    stop_unconfirmed: bool,
    /// Whether the running turn takes a courier's steer as it is sent.
    steerable: bool,
    /// Whether the provider refuses a steer the actor sends it, as one
    /// reaching a turn the provider has not yet named is.
    refuses_steer: bool,
    /// Whether the provider answers a steer only after receiving it, as
    /// Codex answers `turn/steer`, and whether that answer refuses it.
    defers_steer: Option<bool>,
    /// Whether the provider, having received a steer, holds its answer until
    /// the test gives it, as a stalled app-server does.
    holds_answer: bool,
    /// A deferred steer the provider has yet to answer.
    steer_pending: bool,
    /// The steer a provider that holds its answer has received.
    held_steer: Option<String>,
    held_steer_received: Sender<()>,
    /// The answer given before the held steer reached the provider: whether
    /// it refuses it.
    held_answer: Option<bool>,
    steer_outcome: Option<Result<(), String>>,
    /// Whether the provider, like Claude Code, drops at close a steer it has
    /// yet to answer, having never started it.
    unrun_at_close: bool,
    /// The turn ended before taking the steer, which the provider holds to
    /// start a turn of its own: busy, with no turn a Stop could end.
    awaiting_courier: bool,
}

impl Adapter for GatedAdapter {
    fn initialize(&mut self) -> Result<Step, String> {
        Ok(Step {
            events: vec![
                Event::Ready(true),
                Event::Capabilities(chat::Capabilities {
                    compact: self.compact_supported,
                    ..Default::default()
                }),
                Event::Usage(chat::Usage {
                    context_tokens: 42_000,
                    context_limit: 200_000,
                    compact_limit: Some(168_000),
                    ..Default::default()
                }),
            ],
            ..Step::default()
        })
    }

    fn command(&mut self, command: Command) -> Result<Step, String> {
        let events = match command {
            Command::Compact => {
                self.observed.compactions.fetch_add(1, Ordering::Relaxed);
                self.compaction_pending = true;
                Vec::new()
            }
            Command::Slash { command } if command == "fixture-request" => {
                self.entered.send(()).map_err(|error| error.to_string())?;
                self.release
                    .recv_timeout(TIMEOUT)
                    .map_err(|error| format!("request barrier was not released: {error}"))?;
                vec![Event::Request(super::super::Request {
                    kind: super::super::RequestKind::Question,
                    id: REQUEST.into(),
                    title: "An explicit answer is required".into(),
                    description: String::new(),
                    fields: Vec::new(),
                    actions: ["resolve", "cancel"]
                        .into_iter()
                        .map(|action| super::super::Choice {
                            id: action.into(),
                            label: action.into(),
                            description: String::new(),
                        })
                        .collect(),
                    subject: None,
                })]
            }
            Command::Answer {
                request_id,
                action,
                answers,
            } if request_id == REQUEST
                && matches!(action.as_str(), "resolve" | "cancel")
                && answers.is_empty() =>
            {
                vec![Event::RequestResolved { id: request_id }]
            }
            // No turn runs to be stopped.
            Command::Interrupt if self.awaiting_courier => Vec::new(),
            Command::Interrupt => vec![
                Event::Status {
                    busy: false,
                    detail: String::new(),
                },
                Event::Waiting(false),
            ],
            Command::SetModel { model, .. } => match model.as_str() {
                "busy" => vec![Event::Status {
                    busy: true,
                    detail: String::new(),
                }],
                "unready" => vec![Event::Ready(false)],
                // A compaction the provider holds pending, as one the person
                // asked for mid-turn is.
                "compacting" => {
                    self.compaction_pending = true;
                    Vec::new()
                }
                "compacted" => {
                    self.compaction_pending = false;
                    return Ok(Step {
                        compaction: Some(crate::agent_execution::CompactionOutcome::Completed),
                        ..Step::default()
                    });
                }
                // A stop the provider has yet to answer, and its answer.
                "stopping" | "stopped" => {
                    self.stop_unconfirmed = model == "stopping";
                    Vec::new()
                }
                "waiting" => vec![Event::Waiting(true)],
                "courier-awaited" => {
                    self.awaiting_courier = true;
                    Vec::new()
                }
                // A turn that answers a correlated run, such as a delegated
                // agent's prompt.
                "correlated" => vec![Event::Execution {
                    run: crate::model::RunId::new(),
                    event: crate::agent_execution::ProviderEvent::Started {
                        key: "fixture-run".into(),
                    },
                }],
                // What the person queued with the provider during a turn, and
                // the provider taking it.
                "queued" => vec![Event::QueueChanged(vec![super::super::QueuedMessage::new(
                    "person-1".into(),
                    "the person's next message".into(),
                )])],
                "dequeued" => vec![Event::QueueChanged(Vec::new())],
                // The answer a provider that holds it gives at last, taking
                // the steer or refusing it as one that missed its turn,
                // after which the turn takes no other.
                "answer-steer" | "refuse-steer" => {
                    self.held_answer = Some(model == "refuse-steer");
                    self.answer_held_steer();
                    Vec::new()
                }
                // An agent that takes messages mid-turn, as ACP's
                // Antigravity does, and one that holds a steer in the
                // person's queue until it admits it, as Claude does.
                "steerable"
                | "steer-held"
                | "steer-refused"
                | "steer-deferred"
                | "steer-deferred-refused"
                | "steer-late" => {
                    self.steerable = model != "steer-held";
                    self.refuses_steer = model == "steer-refused";
                    self.holds_answer = model == "steer-late";
                    self.defers_steer = if self.holds_answer {
                        Some(false)
                    } else {
                        model
                            .strip_prefix("steer-deferred")
                            .map(|refused| !refused.is_empty())
                    };
                    vec![Event::Capabilities(chat::Capabilities {
                        compact: self.compact_supported,
                        steer: true,
                        ..Default::default()
                    })]
                }
                _ => return Err("unknown fixture state".into()),
            },
            Command::Prompt {
                text,
                attachments,
                mode: super::super::PromptMode::Send,
            } if attachments.is_empty() => {
                // Count entry before returning any write. A rejected courier
                // cannot pass this assertion merely because I/O is delayed.
                self.observed.prompts.lock().unwrap().push(text.clone());
                return Ok(Step {
                    writes: vec![json!({"courier_fixture_prompt": text})],
                    events: if self.fail_after_input {
                        vec![Event::Error {
                            message: "fixture failure after queuing input".into(),
                            fatal: true,
                        }]
                    } else {
                        Vec::new()
                    },
                    ..Step::default()
                });
            }
            Command::Prompt {
                text,
                attachments,
                mode: super::super::PromptMode::Steer,
            } if attachments.is_empty() => {
                if self.refuses_steer {
                    return Err("fixture refuses the steer".into());
                }
                self.observed.steered.lock().unwrap().push(text.clone());
                return Ok(Step {
                    writes: vec![json!({"courier_fixture_prompt": text})],
                    ..Step::default()
                });
            }
            // As ACP does, a removal empties the queue in the command's own
            // step, with no provider frame after it.
            Command::RemoveQueued { .. } => vec![Event::QueueChanged(Vec::new())],
            _ => return Err("unsupported fixture command".into()),
        };
        Ok(Step {
            events,
            ..Step::default()
        })
    }

    fn tracked_compaction(&mut self) -> Result<Step, String> {
        let mut step = self.command(Command::Compact)?;
        step.writes
            .push(json!({"courier_fixture_compaction": true}));
        Ok(step)
    }

    fn compaction_pending(&self) -> bool {
        self.compaction_pending
    }

    fn stop_unconfirmed(&self) -> bool {
        self.stop_unconfirmed
    }

    fn courier_steers(&self) -> bool {
        self.steerable && !self.steer_pending
    }

    fn takes_courier_steers(&self) -> bool {
        self.steerable
    }

    fn courier_steer(&mut self, command: Command) -> Result<Step, String> {
        let Some(_) = self.defers_steer else {
            return self.command(command);
        };
        let Command::Prompt { text, .. } = command else {
            return Err("unsupported fixture courier steer".into());
        };
        self.steer_pending = true;
        Ok(Step {
            writes: vec![json!({"courier_fixture_steer": text})],
            ..Step::default()
        })
    }

    fn courier_steer_pending(&self) -> bool {
        self.steer_pending
    }

    fn take_courier_steer(&mut self) -> Option<Result<(), Rejection>> {
        self.steer_outcome
            .take()
            .map(|outcome| outcome.map_err(Rejection::Refused))
    }

    fn courier_steer_unrun_at_close(&self) -> bool {
        self.unrun_at_close && self.steer_pending
    }

    fn busy_only_for_courier(&self) -> bool {
        self.awaiting_courier && self.steer_pending
    }

    fn receive(&mut self, frame: Value) -> Result<Step, String> {
        if frame["courier_fixture_compaction"] == true {
            return Ok(Step::default());
        }
        if frame["courier_fixture_steer_held"] == true {
            let _ = self.held_steer_received.try_send(());
            return Ok(Step::default());
        }
        // The provider's answer, once the steer has reached it.
        if let Some(text) = frame["courier_fixture_steer"].as_str() {
            if self.holds_answer {
                self.held_steer = Some(text.into());
                self.answer_held_steer();
                if self.held_steer.is_some() {
                    let _ = self.held_steer_received.try_send(());
                }
                return Ok(Step::default());
            }
            self.steer_pending = false;
            self.steer_outcome = Some(if self.defers_steer == Some(true) {
                Err("fixture refuses the steer it received".into())
            } else {
                self.observed.steered.lock().unwrap().push(text.into());
                Ok(())
            });
            return Ok(Step::default());
        }
        let text = frame["courier_fixture_prompt"]
            .as_str()
            .ok_or("unexpected fixture pipe frame")?;
        self.observed.echoed.lock().unwrap().push(text.into());
        Ok(Step::default())
    }
}

impl GatedAdapter {
    /// Gives the held answer once both it and the steer are in hand.
    fn answer_held_steer(&mut self) {
        if self.held_steer.is_none() || self.held_answer.is_none() {
            return;
        }
        let text = self.held_steer.take().unwrap();
        self.steer_pending = false;
        self.steer_outcome = Some(if self.held_answer.take() == Some(true) {
            self.steerable = false;
            Err("fixture refuses the steer late".into())
        } else {
            self.observed.steered.lock().unwrap().push(text);
            Ok(())
        });
    }
}

/// What [`RequestRaceFixture::holding_steer`] writes of the steer it holds
/// as cagents closes it.
#[derive(Clone, Copy, Debug)]
pub enum AtClose {
    Holds,
    Starts,
    Cut,
}

/// Reusable by the HOST mailbox fixture. The fixture owns only its own
/// request/idle-command workers; callers must retain their mailbox worker.
pub struct RequestRaceFixture {
    pub handle: Handle,
    entered: Receiver<()>,
    release: Sender<()>,
    held_steer_received: Receiver<()>,
    request: Option<JoinHandle<Result<(), String>>>,
    attempts: Vec<JoinHandle<()>>,
    observed: Arc<Observed>,
    _directory: tempfile::TempDir,
}

impl RequestRaceFixture {
    #[allow(
        clippy::new_without_default,
        reason = "it starts request threads and a directory, which is no default value"
    )]
    pub fn new() -> Self {
        Self::with_input_failure(false)
    }

    pub fn with_input_failure(fail_after_input: bool) -> Self {
        Self::start(fail_after_input, true, false)
    }

    pub fn without_compaction() -> Self {
        Self::start(false, false, false)
    }

    /// A provider that, like Claude Code, drops at close a steer it has not
    /// started, and exits on reading the courier's steer: having started it
    /// first when `starts_it`, as a close that races the start does.
    pub fn closing_at_steer(starts_it: bool) -> Self {
        let script = r#"while IFS= read -r line; do
            case $line in *courier_fixture_steer*)
                [ "$1" = start ] && printf '%s\n' "$line"
                exit 0
            esac
            printf '%s\n' "$line"
        done"#;
        let arguments = ["-c", script, "sh", if starts_it { "start" } else { "hold" }];
        Self::launch(
            false,
            true,
            "/bin/sh",
            arguments.map(Into::into).into(),
            true,
        )
    }

    /// A provider that, like Claude Code, holds the courier's steer for
    /// its turn's next step, and drops it unstarted when cagents closes the
    /// conversation. As the close reaches it, it says it started the steer
    /// for [`AtClose::Starts`], or only begins to for [`AtClose::Cut`].
    pub fn holding_steer(at_close: AtClose) -> Self {
        // The actor closes stdin before terminating the provider. Let EOF
        // alone trigger its final output so TERM cannot interrupt that write.
        let script = r#"trap '' TERM
            held=
            while IFS= read -r line; do
                case $line in
                    *courier_fixture_steer*)
                        held=$line
                        printf '%s\n' '{"courier_fixture_steer_held":true}'
                        ;;
                    *) printf '%s\n' "$line" ;;
                esac
            done
            if [ -n "$held" ]; then
                case $1 in
                    start) printf '%s\n' "$held" ;;
                    cut) printf '%s' "$held" ;;
                esac
            fi"#;
        let arguments = [
            "-c",
            script,
            "bash",
            match at_close {
                AtClose::Holds => "hold",
                AtClose::Starts => "start",
                AtClose::Cut => "cut",
            },
        ];
        Self::launch(
            false,
            true,
            "/bin/bash",
            arguments.map(Into::into).into(),
            true,
        )
    }

    fn start(fail_after_input: bool, compact_supported: bool, exit_on_input: bool) -> Self {
        if exit_on_input {
            let arguments = vec!["-c".into(), "IFS= read -r command; exit 7".into()];
            Self::launch(
                fail_after_input,
                compact_supported,
                "/bin/sh",
                arguments,
                false,
            )
        } else {
            Self::launch(
                fail_after_input,
                compact_supported,
                "/bin/cat",
                Vec::new(),
                false,
            )
        }
    }

    fn launch(
        fail_after_input: bool,
        compact_supported: bool,
        program: &str,
        arguments: Vec<String>,
        unrun_at_close: bool,
    ) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        let cache = directory.path().join("cache");
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir(&cache).unwrap();
        let spec = ProcessSpec {
            stdout_noise: None,
            followed: false,
            execution: None,
            messages: None,
            unset_environment: Default::default(),
            transport: TransportSpec::JsonLines,
            program: program.into(),
            arguments,
            working_directory: directory.path().into(),
            environment: BTreeMap::from([
                ("HOME".into(), home.to_string_lossy().into_owned()),
                (
                    "XDG_CACHE_HOME".into(),
                    cache.to_string_lossy().into_owned(),
                ),
            ]),
        };
        let (entered_tx, entered) = crossbeam_channel::bounded(1);
        let (release, release_rx) = crossbeam_channel::bounded(1);
        let (held_steer_tx, held_steer_received) = crossbeam_channel::bounded(1);
        let observed = Arc::new(Observed::default());
        let mut adapter = GatedAdapter {
            entered: entered_tx,
            release: release_rx,
            observed: observed.clone(),
            fail_after_input,
            compact_supported,
            compaction_pending: false,
            stop_unconfirmed: false,
            steerable: false,
            refuses_steer: false,
            defers_steer: None,
            holds_answer: false,
            steer_pending: false,
            held_steer: None,
            held_steer_received: held_steer_tx,
            held_answer: None,
            steer_outcome: None,
            unrun_at_close,
            awaiting_courier: false,
        };
        let mut initial = adapter.initialize().unwrap();
        // Follow real preflight. Its cfg(test) Store owns a unique private
        // temporary cache; ProcessSpec does not override that cache's root.
        let store = preflight(&spec, &mut initial).unwrap();
        let available = observed.clone();
        let handle = Handle::start(
            spec,
            Box::new(adapter),
            initial,
            store,
            None,
            move |update| {
                if matches!(update, Update::PromptAvailable) {
                    available
                        .prompt_available
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            },
        )
        .unwrap();
        let fixture = Self {
            handle,
            entered,
            release,
            held_steer_received,
            request: None,
            attempts: Vec::new(),
            observed,
            _directory: directory,
        };
        assert_eq!(
            fixture.handle.check_update_readiness().unwrap(),
            UpdateReadiness::Idle,
            "the real actor must reduce its initial Ready event"
        );
        assert!(fixture.handle.is_idle());
        fixture
    }

    /// Return only once the command is dequeued and blocked inside the adapter.
    /// The Request event is emitted by its Step after release, not by a test
    /// mutating a resident snapshot.
    pub fn begin_request(&mut self) {
        assert!(self.request.is_none());
        let handle = self.handle.clone();
        self.request = Some(thread::spawn(move || {
            handle.command(Command::Slash {
                command: "fixture-request".into(),
            })
        }));
        self.entered.recv_timeout(TIMEOUT).unwrap();
        assert!(self.handle.is_idle());
        assert!(self.handle.requests().is_empty());
    }

    /// Under the held gate, the actor cannot consume another command.
    /// This observes the actual queue after the courier caller submitted work.
    pub fn wait_for_queued_prompt(&self) {
        assert!(self.request.is_some(), "request barrier must be held");
        let deadline = Instant::now() + TIMEOUT;
        while self.handle.local_command_queue_is_empty() {
            assert!(Instant::now() < deadline, "courier command was not queued");
            thread::yield_now();
        }
    }

    pub fn release_request(&mut self) {
        self.release.try_send(()).unwrap();
        self.request
            .take()
            .expect("request barrier must be held")
            .join()
            .unwrap()
            .unwrap();
        assert_eq!(self.handle.requests().len(), 1);
        assert!(!self.handle.is_idle());
    }

    pub fn clear_request(&self) {
        self.resolve_request("resolve");
    }

    fn resolve_request(&self, action: &str) {
        self.handle
            .command(Command::Answer {
                request_id: self.handle.requests()[0].id.clone(),
                action: action.into(),
                answers: Vec::new(),
            })
            .unwrap();
        assert!(self.handle.requests().is_empty());
    }

    /// Has the provider hold a message the person queued, or let it go.
    pub fn set_persons_queue(&self, queued: bool) {
        self.handle
            .command(Command::SetModel {
                model: if queued { "queued" } else { "dequeued" }.into(),
                reasoning: None,
            })
            .unwrap();
        assert_eq!(
            self.handle
                .snapshot(None)
                .unwrap()
                .queued_messages
                .is_empty(),
            !queued
        );
    }

    pub fn prompt_available_count(&self) -> usize {
        self.observed
            .prompt_available
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn compaction_count(&self) -> usize {
        self.observed.compactions.load(Ordering::Relaxed)
    }

    pub fn finish_compaction(&self) {
        self.handle
            .command(Command::SetModel {
                model: "compacted".into(),
                reasoning: None,
            })
            .unwrap();
    }

    pub fn prompt_count(&self) -> usize {
        self.observed.prompts.lock().unwrap().len()
    }

    pub fn prompt_texts(&self) -> Vec<String> {
        self.observed.prompts.lock().unwrap().clone()
    }

    pub fn steered_texts(&self) -> Vec<String> {
        self.observed.steered.lock().unwrap().clone()
    }

    /// Wait for the fixture provider to read the steer and acknowledge it
    /// through the pipe without reporting that it started.
    pub fn wait_for_held_steer(&self) {
        self.held_steer_received
            .recv_timeout(TIMEOUT)
            .expect("the provider did not receive the held steer");
    }

    /// Sets the fixture's state as the provider would report it: `busy`,
    /// `waiting`, `steerable` and the rest the adapter knows.
    pub fn set_state(&self, state: &str) {
        self.handle
            .command(Command::SetModel {
                model: state.into(),
                reasoning: None,
            })
            .unwrap();
    }

    /// Ends the running turn, as an interrupt does.
    pub fn settle(&self) {
        self.handle.command(Command::Interrupt).unwrap();
    }

    pub(crate) fn provider_write_count(&self) -> usize {
        self.observed.echoed.lock().unwrap().len()
    }

    pub fn close(&mut self) {
        assert!(self.request.is_none(), "release the request barrier first");
        self.handle.close().unwrap();
        for attempt in self.attempts.drain(..) {
            attempt.join().unwrap();
        }
        assert!(self.handle.is_completed());
    }

    fn wait_for_provider_writes(&self, expected: usize) {
        let deadline = Instant::now() + TIMEOUT;
        while self.provider_write_count() < expected {
            assert!(
                Instant::now() < deadline,
                "provider did not echo the prompt"
            );
            thread::yield_now();
        }
        assert_eq!(self.provider_write_count(), expected);
    }

    fn queue_idle_prompt(&mut self, text: &str) -> Receiver<Result<(), Rejection>> {
        let handle = self.handle.clone();
        let text = text.to_owned();
        let (reply, result) = crossbeam_channel::bounded(1);
        self.attempts.push(thread::spawn(move || {
            let _ = reply.send(handle.try_courier_prompt(text, CourierEntry::Prompt));
        }));
        result
    }
}

impl Drop for RequestRaceFixture {
    fn drop(&mut self) {
        // Release before either joining or closing, including assertion panic.
        let _ = self.release.try_send(());
        if let Some(request) = self.request.take() {
            let _ = request.join();
        }
        let _ = self.handle.close();
        for attempt in self.attempts.drain(..) {
            let _ = attempt.join();
        }
    }
}

fn refused(result: Result<(), Rejection>) {
    assert!(
        matches!(result, Err(Rejection::Refused(_))),
        "a safe refusal is required, got {result:?}"
    );
}

#[test]
fn courier_prompt_rechecks_request_published_after_idle_observation() {
    let mut fixture = RequestRaceFixture::new();
    fixture.begin_request();
    assert!(fixture.handle.is_idle(), "the initial observation is stale");
    let delivery = fixture.queue_idle_prompt("courier delivery");
    fixture.wait_for_queued_prompt();
    fixture.release_request();
    refused(delivery.recv_timeout(TIMEOUT).unwrap());
    assert_eq!(fixture.prompt_count(), 0);
    assert!(fixture.prompt_texts().is_empty());
    assert_eq!(fixture.provider_write_count(), 0);
    assert_eq!(fixture.handle.requests().len(), 1);
    fixture.close();
}

/// A courier that stops waiting before the actor reaches its prompt learns
/// that it was not yet admitted, and still gets the answer.
#[test]
fn a_courier_prompt_the_actor_has_yet_to_reach_is_answered_later_as_unwritten() {
    let mut fixture = RequestRaceFixture::new();
    fixture.begin_request();
    let answer = fixture
        .handle
        .begin_courier_prompt(
            "courier delivery".into(),
            CourierEntry::Prompt,
            None,
            Vec::new(),
            std::time::Duration::from_millis(50),
        )
        .unwrap();
    assert!(!answer.admitted());
    fixture.release_request();
    refused(answer.within(TIMEOUT).unwrap());
    assert_eq!(fixture.prompt_count(), 0);
    fixture.clear_request();
    fixture.close();
}

#[test]
fn compaction_rechecks_actor_admission_and_blocks_courier_until_acknowledged() {
    let mut fixture = RequestRaceFixture::new();
    fixture.begin_request();
    let (reply, result) = crossbeam_channel::bounded(1);
    let handle = fixture.handle.clone();
    fixture.attempts.push(thread::spawn(move || {
        let _ = reply.send(handle.try_idle_compact());
    }));
    fixture.wait_for_queued_prompt();
    fixture.release_request();
    assert_eq!(
        result.recv_timeout(TIMEOUT).unwrap(),
        Ok(IdleCompaction::Busy)
    );
    assert_eq!(fixture.compaction_count(), 0);
    fixture.clear_request();

    assert_eq!(
        fixture.handle.try_idle_compact(),
        Ok(IdleCompaction::Submitted)
    );
    assert!(!fixture.handle.takes_courier());
    assert_eq!(fixture.handle.try_idle_compact(), Ok(IdleCompaction::Retry));
    refused(
        fixture
            .handle
            .try_courier_prompt("mail during compact".into(), CourierEntry::Prompt),
    );
    assert_eq!(fixture.compaction_count(), 1);
    assert_eq!(fixture.prompt_count(), 0);

    let announced = fixture.prompt_available_count();
    fixture.finish_compaction();
    assert!(fixture.handle.takes_courier());
    assert_eq!(fixture.prompt_available_count(), announced + 1);
    fixture.close();
}

/// The provider can have begun a turn that the stop still ends, along with
/// what joined it.
#[test]
fn an_unconfirmed_stop_holds_the_courier_and_a_run_until_it_is_answered() {
    let mut fixture = RequestRaceFixture::new();
    fixture.set_state("stopping");
    assert!(!fixture.handle.is_idle());
    assert!(!fixture.handle.takes_courier());
    refused(
        fixture
            .handle
            .try_courier_prompt("mail during the stop".into(), CourierEntry::Prompt),
    );
    let run = fixture.handle.command_for_run(
        crate::model::RunId::new(),
        Command::Prompt {
            text: "run during the stop".into(),
            attachments: Vec::new(),
            mode: super::super::PromptMode::Send,
        },
    );
    assert!(run.unwrap_err().run_busy());
    assert_eq!(fixture.prompt_count(), 0);
    // Nor does an account switch or an update close it yet.
    assert_eq!(
        fixture.handle.check_update_readiness().unwrap(),
        UpdateReadiness::Unready
    );
    let generation = fixture.handle.snapshot(None).unwrap().generation;
    assert_eq!(
        fixture.handle.try_close_if_idle(generation).unwrap(),
        IdleCloseOutcome::Unready
    );

    let announced = fixture.prompt_available_count();
    fixture.set_state("stopped");
    assert_eq!(
        fixture.handle.check_update_readiness().unwrap(),
        UpdateReadiness::Idle
    );
    assert!(fixture.handle.takes_courier());
    assert_eq!(fixture.prompt_available_count(), announced + 1);

    fixture.set_state("busy");
    fixture.set_state("steerable");
    assert_eq!(fixture.handle.courier_entry(), Some(CourierEntry::Steer));
    fixture.set_state("stopping");
    assert_eq!(fixture.handle.courier_entry(), None);
    // A turn that never ends can still be updated past, like any other.
    assert_eq!(
        fixture.handle.check_update_readiness().unwrap(),
        UpdateReadiness::Busy
    );
    fixture.close();
}

#[test]
fn unanswered_request_rejects_retries_until_resolve_or_cancel_then_admits_once() {
    for action in ["resolve", "cancel"] {
        let mut fixture = RequestRaceFixture::new();
        fixture.begin_request();
        fixture.release_request();
        for _ in 0..3 {
            refused(
                fixture
                    .handle
                    .try_courier_prompt("deferred courier".into(), CourierEntry::Prompt),
            );
        }
        assert_eq!(fixture.prompt_count(), 0);
        assert_eq!(fixture.provider_write_count(), 0);
        fixture.resolve_request(action);
        assert!(fixture.handle.is_idle());
        fixture
            .handle
            .try_courier_prompt("deferred courier".into(), CourierEntry::Prompt)
            .unwrap();
        fixture.wait_for_provider_writes(1);
        assert_eq!(fixture.prompt_texts(), ["deferred courier"]);
        refused(
            fixture
                .handle
                .try_courier_prompt("duplicate while busy".into(), CourierEntry::Prompt),
        );
        assert_eq!(fixture.prompt_count(), 1);
        fixture.close();
    }
}

#[test]
fn ordinary_human_prompt_keeps_adapter_admission_while_request_is_pending() {
    let mut fixture = RequestRaceFixture::new();
    fixture.begin_request();
    fixture.release_request();
    fixture
        .handle
        .command(Command::Prompt {
            text: "human follow-up".into(),
            attachments: Vec::new(),
            mode: super::super::PromptMode::Send,
        })
        .unwrap();
    fixture.wait_for_provider_writes(1);
    assert_eq!(fixture.prompt_texts(), ["human follow-up"]);
    assert_eq!(fixture.handle.requests().len(), 1);
    fixture.close();
}

#[test]
fn courier_prompt_refuses_busy_unready_waiting_and_exited_actors() {
    for state in ["busy", "unready", "waiting"] {
        let mut fixture = RequestRaceFixture::new();
        fixture
            .handle
            .command(Command::SetModel {
                model: state.into(),
                reasoning: None,
            })
            .unwrap();
        assert!(!fixture.handle.is_idle());
        refused(
            fixture
                .handle
                .try_courier_prompt("courier delivery".into(), CourierEntry::Prompt),
        );
        assert_eq!(fixture.prompt_count(), 0);
        assert_eq!(fixture.provider_write_count(), 0);
        fixture.close();
    }
    let mut fixture = RequestRaceFixture::new();
    fixture.close();
    assert!(fixture.handle.is_completed());
    refused(
        fixture
            .handle
            .try_courier_prompt("courier delivery".into(), CourierEntry::Prompt),
    );
    assert_eq!(fixture.prompt_count(), 0);
}

#[test]
fn courier_prompt_waits_behind_a_message_the_person_queued_with_the_provider() {
    let mut fixture = RequestRaceFixture::new();
    fixture.set_persons_queue(true);
    // Idle for the person, who may still send or start what they queued,
    // but not for the courier.
    assert!(fixture.handle.is_idle());
    assert!(!fixture.handle.takes_courier());
    refused(
        fixture
            .handle
            .try_courier_prompt("courier delivery".into(), CourierEntry::Prompt),
    );
    assert_eq!(fixture.prompt_count(), 0);
    assert_eq!(fixture.provider_write_count(), 0);
    let announced = fixture.prompt_available_count();
    fixture.set_persons_queue(false);
    assert!(fixture.handle.takes_courier());
    // The conversation stayed idle throughout, so only this announcement
    // tells the courier that the mail it left can go now.
    assert_eq!(fixture.prompt_available_count(), announced + 1);
    fixture
        .handle
        .try_courier_prompt("courier delivery".into(), CourierEntry::Prompt)
        .unwrap();
    fixture.wait_for_provider_writes(1);
    assert_eq!(fixture.prompt_texts(), ["courier delivery"]);
    fixture.close();
}

#[test]
fn removing_the_persons_last_queued_message_announces_the_idle_conversation() {
    let mut fixture = RequestRaceFixture::new();
    fixture.set_persons_queue(true);
    assert!(fixture.handle.is_idle());
    assert!(!fixture.handle.takes_courier());
    let announced = fixture.prompt_available_count();
    fixture
        .handle
        .command(Command::RemoveQueued {
            id: "person-1".into(),
        })
        .unwrap();
    // The step is applied, and announced, before the command returns.
    assert_eq!(fixture.prompt_available_count(), announced + 1);
    assert!(fixture.handle.takes_courier());
    assert_eq!(fixture.provider_write_count(), 0);
    fixture.close();
}

#[test]
fn courier_steers_only_a_running_turn_its_agent_takes_messages_into() {
    let mut fixture = RequestRaceFixture::new();
    fixture.set_state("busy");
    // An agent that cannot be steered keeps the message for its next turn,
    // and so does one that would hold it in the person's queue.
    for state in ["busy", "steer-held"] {
        fixture.set_state(state);
        assert_eq!(fixture.handle.courier_entry(), None, "{state}");
        refused(
            fixture
                .handle
                .try_courier_prompt("into the turn".into(), CourierEntry::Steer),
        );
    }
    // The turn coming to take messages wakes the courier.
    let announced = fixture.prompt_available_count();
    fixture.set_state("steerable");
    assert_eq!(fixture.prompt_available_count(), announced + 1);
    assert_eq!(fixture.handle.courier_entry(), Some(CourierEntry::Steer));
    // The courier is told how it arrives: a busy turn starts no prompt.
    refused(
        fixture
            .handle
            .try_courier_prompt("as a prompt".into(), CourierEntry::Prompt),
    );
    fixture
        .handle
        .try_courier_prompt("into the turn".into(), CourierEntry::Steer)
        .unwrap();
    fixture.wait_for_provider_writes(1);
    assert_eq!(fixture.steered_texts(), ["into the turn"]);
    assert!(fixture.prompt_texts().is_empty());

    // A pending compaction takes none, as the courier is told.
    fixture.set_state("compacting");
    assert_eq!(fixture.handle.courier_entry(), None);
    refused(
        fixture
            .handle
            .try_courier_prompt("before the compaction".into(), CourierEntry::Steer),
    );
    fixture.set_state("compacted");
    assert_eq!(fixture.handle.courier_entry(), Some(CourierEntry::Steer));
    assert_eq!(fixture.steered_texts(), ["into the turn"]);

    // What the person queued, or must answer, goes first.
    fixture.set_persons_queue(true);
    assert_eq!(fixture.handle.courier_entry(), None);
    refused(
        fixture
            .handle
            .try_courier_prompt("ahead of the person".into(), CourierEntry::Steer),
    );
    // The provider taking what the person queued, mid-turn, wakes it again.
    let announced = fixture.prompt_available_count();
    fixture.set_persons_queue(false);
    assert_eq!(fixture.prompt_available_count(), announced + 1);
    assert_eq!(fixture.handle.courier_entry(), Some(CourierEntry::Steer));
    fixture.set_state("waiting");
    assert_eq!(fixture.handle.courier_entry(), None);
    refused(
        fixture
            .handle
            .try_courier_prompt("over a question".into(), CourierEntry::Steer),
    );

    // Once the turn ends, the courier prompts instead, and steers nothing.
    fixture.settle();
    assert_eq!(fixture.handle.courier_entry(), Some(CourierEntry::Prompt));
    refused(
        fixture
            .handle
            .try_courier_prompt("into no turn".into(), CourierEntry::Steer),
    );
    assert_eq!(fixture.steered_texts(), ["into the turn"]);
    assert_eq!(fixture.provider_write_count(), 1);
    fixture.close();
}

#[test]
fn courier_prompt_step_failure_after_queuing_input_is_uncertain() {
    let mut fixture = RequestRaceFixture::with_input_failure(true);
    let result = fixture
        .handle
        .try_courier_prompt("courier delivery".into(), CourierEntry::Prompt);
    assert!(
        matches!(&result, Err(Rejection::Unacknowledged(error)) if error.contains("fixture failure after queuing input")),
        "queued input must never authorize replay: {result:?}"
    );
    assert_eq!(fixture.prompt_count(), 1);
    fixture.close();
}

#[test]
fn tracked_compaction_fails_when_the_provider_exits_after_receiving_it() {
    use crate::agent_execution::CompactionOutcome;
    let fixture = RequestRaceFixture::start(false, true, true);
    let request = uuid::Uuid::new_v4();
    assert_eq!(
        fixture.handle.try_tracked_compaction(request),
        Ok(IdleCompaction::Submitted)
    );
    let deadline = Instant::now() + TIMEOUT;
    while !fixture.handle.is_completed() {
        assert!(Instant::now() < deadline, "fixture provider did not exit");
        thread::sleep(Duration::from_millis(10));
    }
    assert!(matches!(
        fixture.handle.compaction_outcome(request).unwrap(),
        Some(CompactionOutcome::Failed(reason)) if reason.contains("exited")
    ));
    assert_eq!(
        fixture
            .handle
            .compaction_outcome(uuid::Uuid::new_v4())
            .unwrap(),
        None
    );
}

#[test]
fn a_steer_the_provider_refuses_is_the_couriers_to_retry_not_the_conversations_error() {
    let mut fixture = RequestRaceFixture::new();
    fixture.set_state("busy");
    fixture.set_state("steer-refused");
    assert_eq!(fixture.handle.courier_entry(), Some(CourierEntry::Steer));
    refused(
        fixture
            .handle
            .try_courier_prompt("into the turn".into(), CourierEntry::Steer),
    );
    let state = fixture.handle.snapshot(None).unwrap();
    assert!(state.error.is_none(), "{:?}", state.error);
    // The turn still looks steerable, so the courier tries again.
    assert_eq!(fixture.handle.courier_entry(), Some(CourierEntry::Steer));
    assert!(fixture.steered_texts().is_empty());
    assert_eq!(fixture.provider_write_count(), 0);
    fixture.close();
}

#[test]
fn courier_steers_a_turn_that_answers_a_correlated_run() {
    let mut fixture = RequestRaceFixture::new();
    fixture.set_state("busy");
    // The run starts with no way in, as before its provider confirms it.
    fixture.set_state("correlated");
    assert!(!fixture.handle.takes_courier_steers());
    let announced = fixture.prompt_available_count();
    fixture.set_state("steerable");
    assert_eq!(fixture.prompt_available_count(), announced + 1);
    assert!(fixture.handle.takes_courier_steers());
    assert_eq!(fixture.handle.courier_entry(), Some(CourierEntry::Steer));
    fixture
        .handle
        .try_courier_prompt("into the run".into(), CourierEntry::Steer)
        .unwrap();
    fixture.wait_for_provider_writes(1);
    assert_eq!(fixture.steered_texts(), ["into the run"]);
    assert!(fixture.prompt_texts().is_empty());
    // A question the run waits on goes first. The conversation still says
    // its turns take messages, so one waits for the answer and not the end.
    fixture.set_state("waiting");
    assert_eq!(fixture.handle.courier_entry(), None);
    assert!(fixture.handle.takes_courier_steers());
    fixture.close();
}

#[test]
fn a_steer_the_provider_answers_later_is_delivered_only_once_it_is_taken() {
    let mut fixture = RequestRaceFixture::new();
    fixture.set_state("busy");
    fixture.set_state("steer-deferred");
    assert_eq!(fixture.handle.courier_entry(), Some(CourierEntry::Steer));
    // The courier hears back only after the provider received the steer
    // and said it took it.
    fixture
        .handle
        .try_courier_prompt("into the turn".into(), CourierEntry::Steer)
        .unwrap();
    assert_eq!(fixture.steered_texts(), ["into the turn"]);
    assert_eq!(fixture.handle.courier_entry(), Some(CourierEntry::Steer));

    // One it refuses on receipt is refused to the courier, quietly.
    fixture.set_state("steer-deferred-refused");
    refused(
        fixture
            .handle
            .try_courier_prompt("refused".into(), CourierEntry::Steer),
    );
    assert_eq!(fixture.steered_texts(), ["into the turn"]);
    let state = fixture.handle.snapshot(None).unwrap();
    assert!(state.error.is_none(), "{:?}", state.error);
    fixture.close();
}

#[test]
fn a_steer_the_provider_exits_without_answering_is_unacknowledged_not_refused() {
    // The provider reads the steer and exits before it answers.
    let fixture = RequestRaceFixture::start(false, true, true);
    fixture.set_state("busy");
    fixture.set_state("steer-deferred");
    assert_eq!(fixture.handle.courier_entry(), Some(CourierEntry::Steer));
    let result = fixture
        .handle
        .try_courier_prompt("into the turn".into(), CourierEntry::Steer);
    // It was written, so it may have been taken: the courier must not give
    // it again, as it would after a refusal.
    assert!(
        matches!(&result, Err(Rejection::Unacknowledged(error)) if error.contains("closed")),
        "{result:?}"
    );
    assert!(fixture.steered_texts().is_empty());
}

#[test]
fn a_steer_the_provider_closes_without_starting_is_refused_to_the_courier() {
    // Its output read to the end, the provider never said it started the
    // steer, which it drops as it closes: the courier delivers it again.
    let fixture = RequestRaceFixture::closing_at_steer(false);
    fixture.set_state("busy");
    fixture.set_state("steer-deferred");
    let result = fixture
        .handle
        .try_courier_prompt("into the turn".into(), CourierEntry::Steer);
    assert!(
        matches!(&result, Err(Rejection::Refused(error)) if error.contains("before it started")),
        "{result:?}"
    );
    assert!(fixture.steered_texts().is_empty());
    let state = fixture.handle.snapshot(None).unwrap();
    assert!(state.error.is_none(), "{:?}", state.error);
}

/// cagents closing the conversation reads what its provider wrote last
/// before it answers a held steer, and redelivers only one it knows never
/// started.
#[test]
fn a_held_steer_is_refused_to_the_courier_when_cagents_closes_the_conversation_first() {
    for at_close in [AtClose::Holds, AtClose::Starts, AtClose::Cut] {
        let mut fixture = RequestRaceFixture::holding_steer(at_close);
        fixture.set_state("busy");
        fixture.set_state("steer-deferred");
        let answer = fixture
            .handle
            .begin_courier_prompt(
                "into the turn".into(),
                CourierEntry::Steer,
                None,
                Vec::new(),
                Duration::from_millis(200),
            )
            .unwrap();
        fixture.wait_for_held_steer();
        assert_eq!(answer.within(Duration::ZERO), None);
        fixture.close();
        let outcome = answer.within(TIMEOUT).expect("answered at close");
        match at_close {
            AtClose::Starts => {
                assert_eq!(outcome, Ok(()));
                assert_eq!(fixture.steered_texts(), ["into the turn"]);
            }
            AtClose::Holds => {
                assert!(
                    matches!(&outcome, Err(Rejection::Refused(error)) if error.contains("before it started")),
                    "{outcome:?}"
                );
                assert!(fixture.steered_texts().is_empty());
            }
            // An unfinished last frame may have said it started.
            AtClose::Cut => assert!(
                matches!(&outcome, Err(Rejection::Unacknowledged(_))),
                "{outcome:?}"
            ),
        }
    }
}

/// Closing a conversation whose turn ended holding a courier message does
/// not wait for that message's own turn, nor the 30 s a Stop may take. What
/// the provider wrote last says whether it started the message.
#[test]
fn closing_a_conversation_that_holds_a_steer_for_its_next_turn_ends_promptly() {
    for at_close in [AtClose::Holds, AtClose::Starts] {
        let mut fixture = RequestRaceFixture::holding_steer(at_close);
        fixture.set_state("busy");
        fixture.set_state("steer-deferred");
        let answer = fixture
            .handle
            .begin_courier_prompt(
                "into the turn".into(),
                CourierEntry::Steer,
                None,
                Vec::new(),
                Duration::from_millis(200),
            )
            .unwrap();
        fixture.wait_for_held_steer();
        assert_eq!(answer.within(Duration::ZERO), None);
        fixture.set_state("courier-awaited");
        let closing = Instant::now();
        fixture.close();
        let outcome = answer.within(TIMEOUT).expect("answered at close");
        assert!(
            closing.elapsed() < Duration::from_secs(10),
            "{at_close:?}: {:?}",
            closing.elapsed()
        );
        if matches!(at_close, AtClose::Starts) {
            assert_eq!(outcome, Ok(()));
            assert_eq!(fixture.steered_texts(), ["into the turn"]);
        } else {
            // Never started, so the courier gives it again after a restart.
            assert!(
                matches!(&outcome, Err(Rejection::Refused(error)) if error.contains("before it started")),
                "{outcome:?}"
            );
            assert!(fixture.steered_texts().is_empty());
        }
        let state = fixture.handle.snapshot(None).unwrap();
        assert!(state.error.is_none(), "{:?}", state.error);
    }
}

#[test]
fn a_steer_the_provider_starts_as_it_closes_is_taken_once() {
    // The start reaches the actor ahead of the close: taken, not refused.
    let fixture = RequestRaceFixture::closing_at_steer(true);
    fixture.set_state("busy");
    fixture.set_state("steer-deferred");
    fixture
        .handle
        .try_courier_prompt("into the turn".into(), CourierEntry::Steer)
        .unwrap();
    assert_eq!(fixture.steered_texts(), ["into the turn"]);
}

#[test]
fn local_handle_deduplicates_named_courier_prompts_and_rolls_back_on_refusal() {
    let mut fixture = RequestRaceFixture::new();
    // A local handle has no surviving remote `Once` actor across restarts.
    assert_eq!(fixture.handle.surviving_once_actor(), None);

    let answer = fixture
        .handle
        .begin_courier_prompt(
            "first named".into(),
            CourierEntry::Prompt,
            None,
            vec!["message:1".into()],
            TIMEOUT,
        )
        .unwrap();
    assert_eq!(answer.within(TIMEOUT), Some(Ok(())));
    assert_eq!(fixture.prompt_texts(), ["first named"]);
    assert_eq!(
        fixture
            .handle
            .already_taken(&["message:1".into(), "message:2".into()])
            .unwrap(),
        vec!["message:1".to_owned()]
    );

    // A duplicate named prompt is refused with `ALREADY_TAKEN` without reaching
    // the provider a second time.
    let duplicate = fixture.handle.begin_courier_prompt(
        "duplicate named".into(),
        CourierEntry::Prompt,
        None,
        vec!["message:1".into()],
        TIMEOUT,
    );
    assert!(
        matches!(&duplicate, Err(Rejection::Refused(reason)) if reason == ALREADY_TAKEN),
        "{duplicate:?}"
    );
    assert_eq!(fixture.prompt_texts(), ["first named"]);

    // An explicit refusal rolls back its reserved name so a later retry succeeds.
    fixture.set_state("busy");
    fixture.set_state("steer-refused");
    let refused_answer = fixture
        .handle
        .begin_courier_prompt(
            "refused steer".into(),
            CourierEntry::Steer,
            None,
            vec!["message:3".into()],
            TIMEOUT,
        )
        .unwrap();
    assert!(matches!(
        refused_answer.within(TIMEOUT),
        Some(Err(Rejection::Refused(_)))
    ));
    assert!(
        fixture
            .handle
            .already_taken(&["message:3".into()])
            .unwrap()
            .is_empty()
    );

    fixture.set_state("steerable");
    let retried = fixture
        .handle
        .begin_courier_prompt(
            "retried steer".into(),
            CourierEntry::Steer,
            None,
            vec!["message:3".into()],
            TIMEOUT,
        )
        .unwrap();
    assert_eq!(retried.within(TIMEOUT), Some(Ok(())));
    assert_eq!(fixture.steered_texts(), ["retried steer"]);
    assert_eq!(
        fixture.handle.already_taken(&["message:3".into()]).unwrap(),
        vec!["message:3".to_owned()]
    );
    fixture.close();
}
