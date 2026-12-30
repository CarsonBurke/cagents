use std::{sync::Arc, time::Duration};

use super::*;
use crate::{
    agent_execution::{Authority, Destination, Lineage, Submit},
    automations::{
        PromptScope, When,
        prompts::remote::{Answering, Verdict},
    },
    device_trust::{LinkKey, Relay, Request as Trust, relay_proof},
    host::{
        agent_execution::tests::{
            automation_fixture, eventually, fixture, fixture_after_a_restart, isolated,
        },
        automations::prompts::{Handle, Inner, person_writes, session::WROTE},
        sandbox_approvals::{SandboxApprovals, SandboxRequest},
    },
    terminal_ipc::named::DeviceAnswerers,
};

const MODULE: &str = "host::automations::prompts::remote::tests";
const CLIENT: ClientId = 71;
/// A connection of the person's own.
const PERSON: ClientId = 72;
const ALLOW: &str = "allow";

/// A device a linked laptop's daemon is connected to.
struct Device {
    host: SharedHost,
    submit: Submit,
    root: std::path::PathBuf,
    laptop: Uuid,
    /// The laptop's connection.
    client: ClientId,
    /// The key it was last linked with.
    key: LinkKey,
    _answering: Handle,
}

impl Device {
    /// One that lets the laptop's reviewer answer the prompts here, with one
    /// session that waits on a prompt.
    fn asking() -> (Self, TerminalId) {
        let device = Self::linked();
        device.allow();
        let session = device.ask("ASK_PERMISSION to fix the parser");
        (device, session)
    }

    fn linked() -> Self {
        let mut device = Self::of(fixture(), Uuid::new_v4(), LinkKey::generate().unwrap());
        device.link();
        device
    }

    fn of(
        (host, submit, path): (SharedHost, Submit, std::path::PathBuf),
        laptop: Uuid,
        key: LinkKey,
    ) -> Self {
        // As in a daemon that answers prompts with automations of its own.
        let answering = Handle(Arc::new(Inner {
            host: Arc::downgrade(&host),
            watching: std::sync::atomic::AtomicBool::new(false),
            wake: Default::default(),
            work: Default::default(),
            progress: Default::default(),
            asked: Default::default(),
            devices: Default::default(),
            folders: Mutex::default(),
        }));
        host.services()
            .set_prompt_answering(Some(answering.clone()));
        host.services().prompt_offers().long_started();
        Self {
            root: path.parent().unwrap().to_owned(),
            host,
            submit,
            laptop,
            client: CLIENT,
            key,
            _answering: answering,
        }
    }

    fn link(&mut self) {
        let trust = trust::trust_path().unwrap();
        let peer = self.laptop;
        self.key = LinkKey::generate().unwrap();
        trust::process_at(
            &trust,
            Trust::RegisterPeer {
                peer,
                label: "laptop".into(),
                key: self.key.clone(),
            },
        )
        .unwrap();
        self.connect();
    }

    /// Connects and proves itself as the laptop's daemon.
    fn connect(&self) {
        let trust = trust::trust_path().unwrap();
        let _delivery = self.host.lock().unwrap().register_client(self.client);
        let nonce = trust::challenge(&self.host, self.client).unwrap();
        let proof = relay_proof(&self.key, &nonce, self.laptop);
        let peer = self.laptop;
        let request = Relay::Authenticate { peer, proof };
        mailbox::relay::serve_at(&trust, &self.host, self.client, request).unwrap();
    }

    /// The same device as another linked computer has it.
    fn another_computers(&self) -> Self {
        let mut other = Self {
            host: self.host.clone(),
            submit: self.submit.clone(),
            root: self.root.clone(),
            laptop: Uuid::new_v4(),
            client: CLIENT + 10,
            key: self.key.clone(),
            _answering: self._answering.clone(),
        };
        other.link();
        other
    }

    /// The laptop's reviewer, as the record allows it now.
    fn asker(&self) -> Asker<'_> {
        let asker = Asker::proved(&self.host, self.client, reviewer().automation);
        asker.unwrap().unwrap()
    }

    fn registry(&self) -> agent_execution::SharedRegistry {
        agent_execution::registry(&self.host).unwrap()
    }

    fn set(&self, deciders: Vec<Decider>) {
        let set = set_allowed(&self.host, PERSON, self.laptop, deciders).unwrap();
        assert_eq!(set, Reply::Set);
    }

    /// As a person here stops `peer`, until none of its answers can land.
    fn stop(&self, peer: Uuid) {
        let stop = Answering::Stop { peer };
        crate::host::client::ask_fixture(&self.host, PERSON, DeviceAnswerers(stop)).unwrap();
    }

    /// As a person chooses the device anew.
    fn allow(&self) {
        self.set(vec![Decider {
            choice: Uuid::new_v4(),
            ..reviewer()
        }]);
    }

    /// Starts an agent and returns its session once it waits on a prompt.
    fn ask(&self, prompt: &str) -> TerminalId {
        let before = self.sessions();
        let mut submit = self.submit.clone();
        let Destination::New(spec) = &mut submit.destination else {
            unreachable!()
        };
        spec.permission_mode = Some("default".into());
        submit.prompt = prompt.into();
        submit.idempotency_key = Uuid::new_v4().to_string();
        agent_execution::submit(&self.host, &Authority::default(), submit).unwrap();
        let mut asked = None;
        eventually(
            || {
                let now = self.sessions();
                asked = now.difference(&before).next().copied();
                asked.is_some()
            },
            "the agent never asked",
        );
        asked.unwrap()
    }

    fn sessions(&self) -> BTreeSet<TerminalId> {
        let waiting = waiting_prompts(&self.host).into_iter();
        waiting
            .filter(|(_, _, requests)| !requests.is_empty())
            .map(|(session, _, _)| session)
            .collect()
    }

    fn serve(&self, request: Request) -> Reply {
        serve(&self.host, self.client, request).unwrap()
    }

    /// What the laptop is given that it hasn't `seen`.
    fn watch(&self, seen: Option<&str>) -> Waiting {
        // The tests ask more often than a computer would.
        let offers = self.host.services().prompt_offers();
        offers.paced.lock().unwrap().clear();
        let (by, seen) = (reviewer().automation, seen.map(str::to_owned));
        match self.serve(Request::Watch { by, seen }) {
            Reply::Waiting(waiting) => waiting,
            reply => panic!("{reply:?}"),
        }
    }

    fn offered(&self) -> Vec<TerminalId> {
        let prompts = self.watch(None).prompts.into_iter();
        prompts.map(|waits| waits.prompt.session).collect()
    }

    fn prompt(&self, session: TerminalId) -> Named {
        let prompts = self.watch(None).prompts.into_iter();
        let mut named = prompts.map(|waits| waits.prompt);
        named.find(|prompt| prompt.session == session).unwrap()
    }

    fn look(&self, prompt: &Named) -> Look {
        let mut look = None;
        eventually(
            || {
                let request = Request::Look {
                    by: reviewer().automation,
                    prompt: prompt.clone(),
                };
                match self.serve(request) {
                    Reply::Look(read) => look = Some(*read),
                    Reply::Unread => {}
                    reply => panic!("{reply:?}"),
                }
                look.is_some()
            },
            "the session was never read",
        );
        look.unwrap()
    }

    /// `verdict` on the prompt of `session`, as the laptop decides it now.
    fn decide(&self, session: TerminalId, verdict: Verdict) -> Answer {
        let prompt = self.prompt(session);
        // The agent may still be told of its first message.
        let look = self.look(&prompt).id;
        Answer {
            id: Uuid::new_v4(),
            by: reviewer().automation,
            prompt,
            look,
            verdict,
        }
    }

    fn answer(&self, answer: &Answer) -> Answered {
        match self.serve(Request::Answer(answer.clone())) {
            Reply::Answered(answered) => answered,
            reply => panic!("{reply:?}"),
        }
    }

    /// What the history here says linked computers did, oldest first.
    fn history(&self, session: TerminalId) -> Vec<(Outcome, String, String)> {
        let registry = self.registry();
        let registry = registry.lock().unwrap();
        let mut rows = registry
            .fixture_connection()
            .prepare(
                "SELECT json_extract(record, '$.outcome'),
                     json_extract(record, '$.linked.name'),
                     json_extract(record, '$.linked.computer')
                 FROM automation_prompt_decisions
                 WHERE session = ?1 AND automation IS NULL ORDER BY rowid",
            )
            .unwrap();
        let read = rows.query_map([session.to_string()], |row| {
            let outcome: String = row.get(0)?;
            let outcome = serde_json::from_value(outcome.into()).unwrap();
            Ok((outcome, row.get(1)?, row.get(2)?))
        });
        read.unwrap().collect::<Result<_, _>>().unwrap()
    }

    fn decisions(&self) -> String {
        std::fs::read_to_string(self.root.join("decisions")).unwrap_or_default()
    }

    fn write(&self, session: TerminalId, text: &str) {
        let command = chat::Command::Prompt {
            text: text.into(),
            attachments: Vec::new(),
            mode: chat::PromptMode::Steer,
        };
        person_writes(&self.host, PERSON, session, &command);
    }

    fn notes(&self, session: TerminalId) -> Vec<String> {
        let handle = self.host.lock().unwrap().chats[&session].handle();
        let snapshot = handle.snapshot(None).unwrap();
        snapshot
            .items
            .iter()
            .filter(|item| item.id.starts_with(shared::NOTE_ID_PREFIX))
            .filter_map(|item| match &item.content {
                chat::ItemContent::Delivery { summary, .. } => Some(summary.clone()),
                _ => None,
            })
            .collect()
    }

    /// The laptop is refused everything, as nobody the record here names.
    fn gives_nothing(&self, answer: &Answer) {
        let by = reviewer().automation;
        let prompt = answer.prompt.clone();
        for request in [
            Request::Watch { by, seen: None },
            Request::Look {
                by,
                prompt: prompt.clone(),
            },
            Request::Answer(answer.clone()),
            Request::Leave {
                by,
                prompt,
                why: None,
            },
        ] {
            assert_eq!(self.serve(request), Reply::NotAllowed);
        }
    }
}

fn reviewer() -> Decider {
    Decider {
        automation: Uuid::from_u128(3),
        name: "Permission reviewer".into(),
        choice: Uuid::from_u128(30),
    }
}

/// A decision as a linked computer of any release sends it.
fn verdict(decision: &str, action: Option<&str>) -> Verdict {
    serde_json::from_value(serde_json::json!({
        "ref": "P1",
        "decision": decision,
        "action": action,
        "reason": "It only runs the tests",
    }))
    .unwrap()
}

fn yes() -> Verdict {
    verdict("answer", Some(ALLOW))
}

fn denied_to(error: ProtocolError) {
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied, "{error:?}");
}

#[test]
fn a_linked_computers_automation_answers_a_prompt_here_once() {
    if isolated(&format!(
        "{MODULE}::a_linked_computers_automation_answers_a_prompt_here_once"
    ))
    .is_some()
    {
        return;
    }
    let (device, session) = Device::asking();
    let first = device.watch(None);
    assert_eq!(first.prompts.len(), 1);
    let told = device.look(&first.prompts[0].prompt).context;
    assert_eq!(told.request, first.prompts[0].request);
    assert_eq!(told.directory, device.root.join("project"));

    // Another prompt is given as soon as it waits, beside the first.
    std::thread::scope(|scope| {
        let next = scope.spawn(|| device.watch(Some(&first.seen)));
        device.ask("ASK_PERMISSION again");
        assert_eq!(next.join().unwrap().prompts.len(), 2);
    });

    let approval = device.decide(session, yes());
    // A prompt that changed since isn't the one decided.
    let mut stale = approval.clone();
    stale.id = Uuid::new_v4();
    stale.prompt.digest = "another prompt".into();
    assert_eq!(device.answer(&stale).outcome, Outcome::Superseded);
    assert_eq!(device.sessions().len(), 2);

    let answered = device.answer(&approval);
    assert_eq!(answered.outcome, Outcome::Approved, "{answered:?}");
    eventually(
        || device.decisions() == "allow\n",
        "the session never went on",
    );
    assert_eq!(
        device.notes(session),
        ["Allowed by Permission reviewer on laptop: It only runs the tests"]
    );
    // Its reply was lost, so the laptop sends it again; then another late one.
    assert_eq!(device.answer(&approval), answered);
    let late = Answer {
        id: Uuid::new_v4(),
        ..approval.clone()
    };
    assert_eq!(device.answer(&late).outcome, Outcome::Superseded);
    assert_eq!(device.decisions(), "allow\n");
    assert_eq!(device.offered().len(), 1);

    // Recorded here once, as the laptop's rather than one of its own.
    let [(outcome, name, computer)] = &device.history(session)[..] else {
        panic!("not recorded once");
    };
    assert_eq!(*outcome, Outcome::Approved);
    assert_eq!(
        (name.as_str(), computer.as_str()),
        (reviewer().name.as_str(), "laptop")
    );
    let registry = device.registry();
    let registry = registry.lock().unwrap();
    let shown = registry.prompt_decisions(None, Some(session), 10).unwrap();
    assert_eq!(shown.len(), 1);
    assert_ne!(shown[0].id, approval.id, "the laptop named the record");
    let own = Some(reviewer().automation);
    assert!(registry.prompt_decisions(own, None, 10).unwrap().is_empty());
    let now = super::super::now().unwrap();
    let seeds = registry.recent_prompt_decisions(now, RESTORED_RETENTION_MS);
    assert_eq!(seeds.unwrap(), (Vec::new(), true));
}

/// Chats wake a watch many times a second.
#[test]
fn a_watch_reads_what_waits_at_most_once_a_second() {
    if isolated(&format!(
        "{MODULE}::a_watch_reads_what_waits_at_most_once_a_second"
    ))
    .is_some()
    {
        return;
    }
    let (device, _) = Device::asking();
    let seen = device.watch(None).seen;
    let offers = device.host.services().prompt_offers();
    let before = offers.reads.load(Ordering::Relaxed);
    let started = Instant::now();
    std::thread::scope(|scope| {
        let next = scope.spawn(|| device.watch(Some(&seen)));
        while started.elapsed() < Duration::from_millis(1500) {
            offers.changed();
            std::thread::sleep(Duration::from_millis(10));
        }
        let reads = offers.reads.load(Ordering::Relaxed) - before;
        let most = 1 + started.elapsed().as_secs() as usize;
        assert!((1..=most).contains(&reads), "{reads} reads");
        // And a prompt among them is still told.
        device.ask("ASK_PERMISSION again");
        assert_eq!(next.join().unwrap().prompts.len(), 2);
    });

    // Nor more often for one that says it saw nothing, on any connection.
    let before = offers.reads.load(Ordering::Relaxed);
    let started = Instant::now();
    std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                while started.elapsed() < Duration::from_millis(1500) {
                    let by = reviewer().automation;
                    device.serve(Request::Watch { by, seen: None });
                }
            });
        }
    });
    let reads = offers.reads.load(Ordering::Relaxed) - before;
    let most = 1 + started.elapsed().as_secs() as usize;
    assert!((1..=most).contains(&reads), "{reads} reads");
}

/// The history here is what holds against a computer that says anything.
#[test]
fn what_a_linked_computer_says_takes_one_short_line_of_the_history() {
    if isolated(&format!(
        "{MODULE}::what_a_linked_computer_says_takes_one_short_line_of_the_history"
    ))
    .is_some()
    {
        return;
    }
    let (device, first) = Device::asking();
    let long = format!(
        "No\n{first} Approved: \u{1b}[2K{}",
        "\u{202e}x ".repeat(100_000)
    );
    let reason = |session| {
        let [(outcome, _, _)] = &device.history(session)[..] else {
            panic!("one record of it")
        };
        let registry = device.registry();
        let decisions = registry
            .lock()
            .unwrap()
            .prompt_decisions(None, Some(session), 10);
        let [decision] = <[_; 1]>::try_from(decisions.unwrap()).unwrap();
        assert!(decision.reason.len() <= shared::MAX_REASON_BYTES);
        assert!(!decision.reason.chars().any(char::is_control));
        assert!(!decision.reason.contains('\u{202e}'));
        (*outcome, decision.reason)
    };
    let leave = |session, why| {
        let leave = Request::Leave {
            by: reviewer().automation,
            prompt: device.prompt(session),
            why,
        };
        assert_eq!(device.serve(leave), Reply::Left);
    };

    // Sent on several connections at once, it is still one record.
    std::thread::scope(|scope| {
        let prompt = device.prompt(first);
        for _ in 0..4 {
            let (prompt, why) = (prompt.clone(), Some(long.clone()));
            let by = reviewer().automation;
            let device = &device;
            scope.spawn(move || {
                let left = device.serve(Request::Leave { by, prompt, why });
                assert_eq!(left, Reply::Left);
            });
        }
    });
    let (outcome, said) = reason(first);
    assert_eq!(outcome, Outcome::Failed);
    assert!(said.starts_with("No ") && said.contains("u{1b}"), "{said}");

    let second = device.ask("ASK_PERMISSION second");
    let answer = device.decide(second, verdict("answer", Some(&long)));
    let refused = device.answer(&answer);
    assert_eq!(reason(second), (Outcome::Failed, refused.reason));

    // One it says nothing about is recorded too.
    let third = device.ask("ASK_PERMISSION third");
    leave(third, None);
    assert_eq!(reason(third).0, Outcome::Deferred);
}

#[test]
fn what_it_may_not_or_could_not_decide_stays_the_persons() {
    if isolated(&format!(
        "{MODULE}::what_it_may_not_or_could_not_decide_stays_the_persons"
    ))
    .is_some()
    {
        return;
    }
    let (device, first) = Device::asking();
    let refused = device.answer(&device.decide(first, verdict("answer", Some("not offered"))));
    assert_eq!(refused.outcome, Outcome::Failed);
    assert!(device.offered().is_empty());

    let second = device.ask("ASK_PERMISSION second");
    let left = device.answer(&device.decide(second, verdict("defer", None)));
    assert_eq!(left.outcome, Outcome::Deferred);

    // One the laptop's run failed on, which its session says.
    let third = device.ask("ASK_PERMISSION third");
    let leave = Request::Leave {
        by: reviewer().automation,
        prompt: device.prompt(third),
        why: Some("Its run failed".into()),
    };
    assert_eq!(device.serve(leave), Reply::Left);
    eventually(
        || {
            device.notes(third).iter().any(|note| {
                note.contains("Permission reviewer on laptop") && note.contains("failed")
            })
        },
        "the session never said why",
    );

    // A permission that outlasts the prompt.
    let fourth = device.ask("ASK_LASTING");
    let lasting = verdict("answer", Some("allow_session"));
    let refused = device.answer(&device.decide(fourth, lasting));
    assert_eq!(refused.outcome, Outcome::Failed, "{refused:?}");
    assert!(device.offered().is_empty());

    // What a sandboxed agent asks to do outside its sandbox isn't one of the
    // session's prompts.
    let outside = SandboxRequest::Spawn {
        program: "rm".into(),
        arguments: Vec::new(),
        working_directory: "/".into(),
        environment: Vec::new(),
        unset_environment: Vec::new(),
    };
    let prepared = SandboxApprovals::prepare_prompt(&outside, "workspace-write").unwrap();
    let approvals = device.host.services().sandbox_approvals();
    approvals.begin(first, Lineage(first), prepared);
    assert!(approvals.has_pending(first));
    assert!(device.offered().is_empty());

    // Nor is any offered after the laptop was away for a week, while only the
    // daemon's own round looked.
    let registry = agent_execution::registry(&device.host).unwrap();
    let age = |days: i64| {
        registry
            .lock()
            .unwrap()
            .fixture_connection()
            .execute(
                "UPDATE automation_prompt_settled SET at_ms = at_ms - ?1",
                [days * 24 * 60 * 60 * 1000],
            )
            .unwrap()
    };
    age(7);
    assert!(device.offered().is_empty());
    age(7);
    let now = super::super::now().unwrap();
    keep_left(&device.host, &registry, now).unwrap();
    let (kept, _) = registry
        .lock()
        .unwrap()
        .settled_prompts(now, SETTLED_RETENTION_MS)
        .unwrap();
    assert_eq!(kept.len(), 4);
    assert_eq!(device.sessions().len(), 4);
    assert_eq!(device.decisions(), "");
}

#[test]
fn a_yes_decided_before_the_person_wrote_is_left_for_them() {
    if isolated(&format!(
        "{MODULE}::a_yes_decided_before_the_person_wrote_is_left_for_them"
    ))
    .is_some()
    {
        return;
    }
    let (device, session) = Device::asking();
    let approval = device.decide(session, yes());
    device.write(session, "Don't run anything yet");
    let left = device.answer(&approval);
    assert_eq!(
        (left.outcome, left.reason.as_str()),
        (Outcome::Deferred, WROTE)
    );
    assert_eq!(device.answer(&approval), left, "sent again, it is the same");
    assert!(device.offered().is_empty());
    assert_eq!(device.sessions().len(), 1);
    assert_eq!(device.decisions(), "");

    // A no is given whatever was written, and on whatever look.
    let other = device.ask("ASK_PERMISSION other");
    let mut refusal = device.decide(other, verdict("answer", Some("deny")));
    device.write(other, "Go on");
    refusal.look = Uuid::new_v4();
    assert_eq!(device.answer(&refusal).outcome, Outcome::Denied);
}

/// The laptop looks at a prompt only once its turn comes.
#[test]
fn a_yes_counts_what_the_person_wrote_since_the_prompt_was_offered() {
    if isolated(&format!(
        "{MODULE}::a_yes_counts_what_the_person_wrote_since_the_prompt_was_offered"
    ))
    .is_some()
    {
        return;
    }
    let (device, session) = Device::asking();
    assert_eq!(device.offered(), [session]);
    device.write(session, "Don't run anything yet");
    let left = device.answer(&device.decide(session, yes()));
    assert_eq!(
        (left.outcome, left.reason.as_str()),
        (Outcome::Deferred, WROTE)
    );
    assert_eq!(device.decisions(), "");
}

/// The laptop can be asleep for hours while a prompt waits here.
#[test]
fn a_yes_counts_what_the_person_wrote_before_the_prompt_was_offered() {
    if isolated(&format!(
        "{MODULE}::a_yes_counts_what_the_person_wrote_before_the_prompt_was_offered"
    ))
    .is_some()
    {
        return;
    }
    let (device, session) = Device::asking();
    let other = device.ask("ASK_PERMISSION other");
    device.write(session, "Don't run anything yet");
    let left = device.answer(&device.decide(session, yes()));
    assert_eq!(
        (left.outcome, left.reason.as_str()),
        (Outcome::Deferred, WROTE)
    );
    // Nobody wrote in the other session.
    let given = device.answer(&device.decide(other, yes()));
    assert_eq!(given.outcome, Outcome::Approved);
}

/// A run that failed or gave way is followed by another look, also after a
/// restart.
#[test]
fn a_yes_on_a_later_look_counts_what_the_person_wrote_since_the_first() {
    if isolated(&format!(
        "{MODULE}::a_yes_on_a_later_look_counts_what_the_person_wrote_since_the_first"
    ))
    .is_some()
    {
        return;
    }
    let (device, session) = Device::asking();
    let other = device.ask("ASK_PERMISSION other");
    device.decide(session, yes());
    device.decide(other, yes());
    device.write(session, "Don't run anything yet");
    let again = device.answer(&device.decide(session, yes()));
    assert_eq!(
        (again.outcome, again.reason.as_str()),
        (Outcome::Deferred, WROTE)
    );
    device.write(other, "Nor this");
    device.host.services().prompt_offers().looks().clear();
    device.host.services().written().restart();
    let restarted = device.answer(&device.decide(other, yes()));
    assert_eq!(restarted.reason, WROTE);
    assert_eq!(device.decisions(), "");
}

/// Nothing was written meanwhile, so it is decided again.
#[test]
fn a_yes_the_device_restarted_under_is_decided_on_a_new_look() {
    if isolated(&format!(
        "{MODULE}::a_yes_the_device_restarted_under_is_decided_on_a_new_look"
    ))
    .is_some()
    {
        return;
    }
    let (device, session) = Device::asking();
    let approval = device.decide(session, yes());
    // What a restart loses.
    let offers = device.host.services().prompt_offers();
    offers.looks().clear();
    device.host.services().written().restart();
    assert_eq!(device.serve(Request::Answer(approval)), Reply::DecideAgain);
    let again = device.decide(session, yes());
    assert_eq!(device.answer(&again).outcome, Outcome::Approved);
    // One already applied isn't applied twice.
    offers.answered.lock().unwrap().clear();
    assert_eq!(device.answer(&again).outcome, Outcome::Superseded);
    eventually(
        || device.decisions() == "allow\n",
        "the session never went on",
    );
}

#[test]
fn what_waits_as_it_is_allowed_stays_the_persons() {
    if isolated(&format!(
        "{MODULE}::what_waits_as_it_is_allowed_stays_the_persons"
    ))
    .is_some()
    {
        return;
    }
    let device = Device::linked();
    let waiting = device.ask("ASK_PERMISSION before");
    device.allow();
    assert!(device.offered().is_empty());
    let after = device.ask("ASK_PERMISSION after");
    assert_eq!(device.offered(), [after]);

    // Nor is what waited while answering was off for its session.
    let off = device.ask("ASK_PERMISSION off");
    let answered = |on| {
        super::super::process(
            &device.host,
            crate::automations::Request::SetSessionPrompts {
                session: off,
                answered: on,
            },
        )
        .unwrap()
    };
    answered(false);
    assert_eq!(device.offered(), [after]);
    answered(true);
    assert_eq!(device.offered(), [after]);
    assert_eq!(device.sessions(), BTreeSet::from([waiting, after, off]));
}

#[test]
fn an_automation_here_comes_first() {
    if isolated(&format!("{MODULE}::an_automation_here_comes_first")).is_some() {
        return;
    }
    let (device, session) = Device::asking();
    let approval = device.decide(session, yes());
    let covering = automation_fixture(&device.host, &device.submit);
    let registry = agent_execution::registry(&device.host).unwrap();
    let cover = |on: bool| {
        // Only Codex may answer prompts, so the fixture's automation is made
        // to in its stored definition rather than through validation.
        let registry = registry.lock().unwrap();
        let mut stored = registry.automation(covering.id).unwrap();
        stored.enabled = on;
        stored.definition.when = When::PermissionPrompt {
            scope: PromptScope::Everywhere,
        };
        registry
            .fixture_connection()
            .execute(
                "UPDATE automations SET record=?2, enabled=?3 WHERE id=?1",
                rusqlite::params![
                    covering.id.to_string(),
                    serde_json::to_string(&stored).unwrap(),
                    on
                ],
            )
            .unwrap();
    };
    cover(true);
    assert!(device.offered().is_empty());
    assert_eq!(device.answer(&approval).outcome, Outcome::Withdrawn);
    // Recorded once, however often it is answered.
    let again = Answer {
        id: Uuid::new_v4(),
        ..approval.clone()
    };
    assert_eq!(device.answer(&again).outcome, Outcome::Withdrawn);
    let withdrawn = device.history(session);
    assert_eq!(withdrawn.len(), 1);
    assert_eq!(withdrawn[0].0, Outcome::Withdrawn);
    cover(false);
    assert_eq!(device.offered(), [session]);
    assert_eq!(device.decisions(), "");
}

#[test]
fn a_linked_computer_is_given_nothing_until_a_person_allows_it() {
    if isolated(&format!(
        "{MODULE}::a_linked_computer_is_given_nothing_until_a_person_allows_it"
    ))
    .is_some()
    {
        return;
    }
    let (mut device, session) = Device::asking();
    let first = device.watch(None);
    let approval = device.decide(session, yes());

    // Stopping it ends what it watches at once, long before that would end by
    // itself.
    std::thread::scope(|scope| {
        let watching = scope.spawn(|| {
            device.serve(Request::Watch {
                by: reviewer().automation,
                seen: Some(first.seen.clone()),
            })
        });
        std::thread::sleep(Duration::from_millis(50));
        device.set(Vec::new());
        assert_eq!(watching.join().unwrap(), Reply::NotAllowed);
    });
    device.gives_nothing(&approval);
    // It can't allow itself, over the connection it relays with or by asking
    // as itself.
    let itself = || vec![reviewer()];
    denied_to(set_allowed(&device.host, CLIENT, device.laptop, itself()).unwrap_err());
    let request = Request::SetAllowed {
        peer: device.laptop,
        deciders: itself(),
    };
    denied_to(serve(&device.host, CLIENT, request).unwrap_err());
    device.gives_nothing(&approval);

    // Another of its automations being allowed doesn't let this one.
    device.set(vec![Decider {
        automation: Uuid::from_u128(4),
        name: "Another".into(),
        choice: Uuid::from_u128(40),
    }]);
    device.gives_nothing(&approval);
    device.allow();
    let session = device.ask("ASK_PERMISSION second");
    assert_eq!(device.offered(), [session]);

    // Linking it again starts over.
    device.link();
    device.gives_nothing(&approval);
    assert_eq!(device.sessions().len(), 2);
    assert_eq!(device.decisions(), "");

    // Only a linked computer can be allowed; any other already may not.
    let stranger = |deciders| set_allowed(&device.host, PERSON, Uuid::new_v4(), deciders);
    // Refusing one takes nothing from who is.
    device.allow();
    let session = device.ask("ASK_PERMISSION third");
    denied_to(stranger(itself()).unwrap_err());
    assert_eq!(device.offered(), [session]);
    assert_eq!(stranger(Vec::new()).unwrap(), Reply::Set);
    let many = vec![reviewer(); MAX_DECIDERS + 1];
    let error = set_allowed(&device.host, PERSON, device.laptop, many).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::InvalidRequest);
}

#[test]
fn a_computer_stopped_before_its_answer_is_applied_decides_nothing() {
    if isolated(&format!(
        "{MODULE}::a_computer_stopped_before_its_answer_is_applied_decides_nothing"
    ))
    .is_some()
    {
        return;
    }
    let (device, session) = Device::asking();
    let approval = device.decide(session, yes());
    let offers = device.host.services().prompt_offers();
    let other = device.ask("ASK_PERMISSION other");
    let quick = device.decide(other, yes());
    std::thread::scope(|scope| {
        // Another computer's answer to the same prompt is being applied, by a
        // session that is slow to take it.
        let slow = Arc::<Mutex<()>>::default();
        let applying = slow.lock().unwrap();
        let prompt = approval.prompt.clone();
        offers.applying.lock().unwrap().insert(prompt, slow.clone());
        let late = scope.spawn(|| device.serve(Request::Answer(approval)));
        // It holds up no other prompt's.
        assert_eq!(device.answer(&quick).outcome, Outcome::Approved);
        device.set(Vec::new());
        drop(applying);
        assert_eq!(late.join().unwrap(), Reply::NotAllowed);
    });
    assert_eq!(device.sessions(), BTreeSet::from([session]));
    eventually(
        || device.decisions() == "allow\n",
        "the other session never went on",
    );
}

/// A computer whose choice was recorded but never heard so says it again. By
/// then a person may have stopped it here, which only another choice undoes.
#[test]
fn a_choice_that_ended_here_is_never_taken_up_again() {
    if isolated(&format!(
        "{MODULE}::a_choice_that_ended_here_is_never_taken_up_again"
    ))
    .is_some()
    {
        return;
    }
    let (mut device, _) = Device::asking();
    let (host, laptop) = (device.host.clone(), device.laptop);
    let say = |deciders| set_allowed(&host, PERSON, laptop, deciders).unwrap();
    let id = reviewer().automation;
    assert_eq!(say(vec![reviewer()]), Reply::Set);
    // It is another choice than the one before, so what waited is the person's.
    assert!(device.offered().is_empty());
    // Said twice, it is as if said once: what it is offered stays offered.
    let waiting = device.ask("ASK_PERMISSION second");
    assert_eq!(say(vec![reviewer()]), Reply::Set);
    assert_eq!(device.offered(), [waiting]);
    let approval = device.decide(waiting, yes());
    // Its computer let it go and took it up again: nobody stopped it, and what
    // waited is the person's.
    device.set(Vec::new());
    device.gives_nothing(&approval);
    assert_eq!(say(vec![reviewer()]), Reply::Set);
    assert!(device.offered().is_empty());
    let waiting = device.ask("ASK_PERMISSION while allowed");
    let approval = device.decide(waiting, yes());
    device.stop(laptop);
    assert_eq!(say(vec![reviewer()]), Reply::Stopped(vec![id]));
    device.gives_nothing(&approval);

    // Nor if its computer had let it go by then, and only says now that it was
    // chosen again before the stop.
    let let_go = Decider {
        choice: Uuid::from_u128(34),
        ..reviewer()
    };
    assert_eq!(say(vec![let_go.clone()]), Reply::Set);
    device.set(Vec::new());
    device.stop(laptop);
    assert_eq!(say(vec![let_go]), Reply::Stopped(vec![id]));

    // Not along with one that is new, nor under another name.
    let renamed = Decider {
        name: "Renamed".into(),
        ..reviewer()
    };
    let another = Decider {
        automation: Uuid::from_u128(4),
        name: "Another".into(),
        choice: Uuid::from_u128(40),
    };
    let both = vec![another.clone(), renamed];
    assert_eq!(say(both), Reply::Stopped(vec![id]));
    assert_eq!(
        trust::prompt_deciders(device.laptop).unwrap(),
        Some(Vec::new())
    );
    // A refusal takes nothing from a computer that may answer.
    let other = device.another_computers();
    other.connect();
    other.allow();
    let offered = device.ask("ASK_PERMISSION third");
    assert_eq!(say(vec![reviewer()]), Reply::Stopped(vec![id]));
    assert_eq!(other.offered(), [offered]);
    other.set(Vec::new());

    // Another choice is, and it ends the one before it as a stop does.
    let choice = |choice| Decider {
        choice: Uuid::from_u128(choice),
        ..reviewer()
    };
    assert_eq!(say(vec![choice(31)]), Reply::Set);
    assert_eq!(say(vec![choice(32)]), Reply::Set);
    assert_eq!(say(vec![choice(31)]), Reply::Stopped(vec![id]));
    assert_eq!(
        trust::prompt_deciders(device.laptop).unwrap(),
        Some(vec![choice(32)])
    );
    // So does linking that computer again.
    device.link();
    assert_eq!(say(vec![choice(32)]), Reply::Stopped(vec![id]));
    // Also if that came between the look at what ended and the write.
    let late = trust::set_prompt_deciders(device.laptop, vec![choice(32)]);
    assert_eq!(late.unwrap(), [id]);
    assert_eq!(
        trust::prompt_deciders(device.laptop).unwrap(),
        Some(Vec::new())
    );
    assert_eq!(say(vec![choice(33)]), Reply::Set);
}

/// Stopping a computer here needs nothing of it. It holds against what that
/// computer still says without knowing, until a person there chose this device
/// again.
#[test]
fn a_computer_stopped_here_stays_stopped_until_it_is_chosen_again() {
    if isolated(&format!(
        "{MODULE}::a_computer_stopped_here_stays_stopped_until_it_is_chosen_again"
    ))
    .is_some()
    {
        return;
    }
    let (device, _) = Device::asking();
    let approval = device.decide(device.offered()[0], yes());
    let seen = device.watch(None).seen;
    let answerers = || trust::answerers().unwrap();
    assert_eq!(answerers()[0].peer, device.laptop);
    assert_eq!(answerers()[0].automations, [reviewer().name]);
    let allowed = trust::prompt_deciders(device.laptop).unwrap().unwrap();
    let stopped = allowed[0].clone();

    // It can't list, stop or start anyone over the connection it relays with.
    for request in [
        Answering::Read,
        Answering::Stop {
            peer: device.laptop,
        },
    ] {
        let asked =
            crate::host::client::ask_fixture(&device.host, CLIENT, DeviceAnswerers(request));
        denied_to(asked.unwrap_err());
    }
    denied_to(stop(&device.host, CLIENT, device.laptop).err().unwrap());
    std::thread::scope(|scope| {
        let watching = scope.spawn(|| {
            device.serve(Request::Watch {
                by: reviewer().automation,
                seen: Some(seen),
            })
        });
        std::thread::sleep(Duration::from_millis(50));
        device.stop(device.laptop);
        assert_eq!(watching.join().unwrap(), Reply::NotAllowed);
    });
    assert_eq!(answerers(), []);
    device.gives_nothing(&approval);

    // What that computer still says, not knowing, changes nothing. Nor does
    // letting nobody answer, or another of its bots, forget the stop.
    let say = |deciders| set_allowed(&device.host, PERSON, device.laptop, deciders).unwrap();
    let id = reviewer().automation;
    assert_eq!(say(vec![stopped.clone()]), Reply::Stopped(vec![id]));
    assert_eq!(say(Vec::new()), Reply::Set);
    let another = Decider {
        automation: Uuid::from_u128(4),
        name: "Another".into(),
        choice: Uuid::from_u128(40),
    };
    assert_eq!(say(vec![another]), Reply::Set);
    assert_eq!(say(vec![stopped]), Reply::Stopped(vec![id]));
    device.gives_nothing(&approval);

    // What waited meanwhile stays the person's, as whenever one is allowed.
    device.allow();
    assert_eq!(device.offered(), []);
    let session = device.ask("ASK_PERMISSION second");
    assert_eq!(device.offered(), [session]);
    // The next stop ends that choice as the first did the one before.
    let chosen = trust::prompt_deciders(device.laptop).unwrap().unwrap();
    device.stop(device.laptop);
    assert_eq!(say(chosen), Reply::Stopped(vec![id]));
    // Stopping one that isn't linked, or again, changes nothing.
    device.stop(device.laptop);
    device.stop(Uuid::new_v4());
}

/// A stop that was confirmed is one no answer lands after. It takes effect
/// before it is confirmed, and another computer's answers don't hold it up. Nor
/// does it hold up an update meanwhile, which would hold up every window.
#[test]
fn a_stop_waits_for_an_answer_being_handed_over() {
    if isolated(&format!(
        "{MODULE}::a_stop_waits_for_an_answer_being_handed_over"
    ))
    .is_some()
    {
        return;
    }
    let (device, session) = Device::asking();
    let approval = device.decide(session, yes());
    let offers = device.host.services().prompt_offers();
    let _others = offers.hand_over(Uuid::new_v4());
    let (reached, at_its_session) = std::sync::mpsc::channel();
    let (go_on, wait) = std::sync::mpsc::channel();
    *offers.slow.lock().unwrap() = Some((reached, wait));
    std::thread::scope(|scope| {
        // Dropped if anything here fails, so that the answer goes on.
        let go_on = go_on;
        let answering = scope.spawn(|| device.answer(&approval));
        at_its_session
            .recv_timeout(Duration::from_secs(10))
            .expect("the answer never got to its session");
        let stopping = scope.spawn(|| device.stop(device.laptop));
        eventually(
            || trust::answerers().unwrap().is_empty(),
            "the stop waited before it took effect",
        );
        let gate = crate::host::client::control_gate(&device.host);
        let update = gate.exclusive_until(Instant::now() + Duration::from_secs(2));
        drop(update.expect("the stop held up an update"));
        std::thread::sleep(Duration::from_millis(50));
        assert!(!stopping.is_finished());
        go_on.send(()).unwrap();
        stopping.join().unwrap();
        // It had landed by then.
        assert_eq!(device.sessions(), BTreeSet::new());
        assert_eq!(answering.join().unwrap().outcome, Outcome::Approved);
    });
    // Only the other computer's is left counted.
    assert_eq!(offers.handing.lock().unwrap().len(), 1);
}

/// It doesn't know what the one before was still handing over.
#[test]
fn a_stop_in_a_new_daemon_waits_for_the_answers_of_the_one_before() {
    let (within, peer) = (Duration::from_secs(1), Uuid::new_v4());
    let waited = |long: bool, stuck: bool| {
        let offers = Offers::default();
        if long {
            offers.long_started();
        }
        if stuck {
            offers.handing.lock().unwrap().insert(peer, 1);
        }
        let asked = Instant::now();
        offers.until_handed_over(peer, within);
        asked.elapsed()
    };
    let started = Instant::now();
    waited(false, false);
    assert!(started.elapsed() >= within);
    // One that has run for longer waits for nothing.
    assert!(waited(true, false) < within);
    // One of its own that is stuck is waited for in the same time.
    let both = waited(false, true);
    assert!(both >= within && both < within * 2, "{both:?}");
}

/// The person can stop it at any moment, and each part looks again before it
/// tells the computer anything or answers for it.
#[test]
fn a_stop_while_it_looks_or_answers_counts() {
    if isolated(&format!(
        "{MODULE}::a_stop_while_it_looks_or_answers_counts"
    ))
    .is_some()
    {
        return;
    }
    let (device, session) = Device::asking();
    let approval = device.decide(session, yes());
    let registry = device.registry();
    // It was allowed as it asked.
    let asker = device.asker();
    device.set(Vec::new());
    let look = asker.look(&registry, approval.prompt.clone()).unwrap();
    assert_eq!(look, Reply::NotAllowed);
    // Stopped after its turn came and before the answer was sent.
    let became = asker.apply(&registry, approval).unwrap().unwrap();
    assert_eq!(became.outcome, Outcome::Withdrawn, "{became:?}");
    assert_eq!(device.sessions(), BTreeSet::from([session]));
    assert_eq!(device.decisions(), "");
}

#[test]
fn a_prompt_too_long_to_send_is_left_for_the_person() {
    if isolated(&format!(
        "{MODULE}::a_prompt_too_long_to_send_is_left_for_the_person"
    ))
    .is_some()
    {
        return;
    }
    let (device, session) = Device::asking();
    let prompt = device.decide(session, yes()).prompt;
    let mut asker = device.asker();
    asker.look_bytes = 1;
    let look = asker.look(&device.registry(), prompt).unwrap();
    assert_eq!(look, Reply::Gone);
    assert!(device.offered().is_empty());
    eventually(
        || {
            let notes = device.notes(session);
            notes.iter().any(|note| note.contains("too long to send"))
        },
        "the session never said why",
    );
    assert_eq!(device.sessions(), BTreeSet::from([session]));
}

#[test]
fn what_waits_stays_the_persons_as_another_computer_is_allowed() {
    if isolated(&format!(
        "{MODULE}::what_waits_stays_the_persons_as_another_computer_is_allowed"
    ))
    .is_some()
    {
        return;
    }
    let (first, waiting) = Device::asking();
    let second = first.another_computers();
    second.gives_nothing(&first.decide(waiting, yes()));
    second.allow();
    assert!(first.offered().is_empty());
    assert!(second.offered().is_empty());

    // Stopping one and allowing it again starts over, whoever else is allowed:
    // what it decided before the stop answers nothing.
    let next = first.ask("ASK_PERMISSION next");
    let before = first.decide(next, yes());
    assert_eq!(second.offered(), [next]);
    first.set(Vec::new());
    assert_eq!(second.offered(), [next]);
    first.allow();
    assert!(first.offered().is_empty());
    assert_eq!(first.answer(&before).outcome, Outcome::Withdrawn);
    assert_eq!(first.sessions(), BTreeSet::from([waiting, next]));

    // Allowing what is allowed, under a new name, takes nothing from it.
    let last = first.ask("ASK_PERMISSION last");
    let decided = first.decide(last, yes());
    let mut named = trust::prompt_deciders(first.laptop).unwrap().unwrap();
    named[0].name = "Renamed".into();
    first.set(named);
    assert_eq!(first.answer(&decided).outcome, Outcome::Approved);
    let notes = first.notes(last);
    assert!(notes[0].starts_with("Allowed by Renamed"), "{notes:?}");
}

/// What was left for the person a day ago is about to be forgotten, and
/// whatever a computer or the person does first must not forget it.
#[test]
fn what_was_left_for_the_person_is_never_offered_for_its_age() {
    if isolated(&format!(
        "{MODULE}::what_was_left_for_the_person_is_never_offered_for_its_age"
    ))
    .is_some()
    {
        return;
    }
    let (device, left) = Device::asking();
    let leave = |session| {
        let leave = Request::Leave {
            by: reviewer().automation,
            prompt: device.prompt(session),
            why: None,
        };
        assert_eq!(device.serve(leave), Reply::Left);
    };
    leave(left);
    let registry = device.registry();
    let age = || {
        let past: i64 = 49 * 30 * 60 * 1000;
        let aged = registry
            .lock()
            .unwrap()
            .fixture_connection()
            .execute(
                "UPDATE automation_prompt_settled SET at_ms = at_ms - ?1",
                [past],
            )
            .unwrap();
        assert!(aged > 0);
    };

    // The device slept, and the first it hears is an answer from before.
    let next = device.ask("ASK_PERMISSION next");
    let before = device.decide(next, yes());
    age();
    assert_eq!(device.answer(&before).outcome, Outcome::Approved);
    assert!(device.offered().is_empty());

    // As before, but a computer is allowed while another prompt waits.
    device.set(Vec::new());
    let waiting = device.ask("ASK_PERMISSION waiting");
    age();
    device.allow();
    assert!(device.offered().is_empty());

    // And something here settles a prompt before anything looks.
    age();
    let (key, request) = waiting_prompts(&device.host)
        .into_iter()
        .find(|(session, _, _)| *session == waiting)
        .map(|(session, _, requests)| ((session, requests[0].id.clone()), requests[0].clone()))
        .unwrap();
    let now = super::super::now().unwrap();
    keep_settled(&registry, &[(key, request)], now).unwrap();
    assert!(device.offered().is_empty());
    assert_eq!(device.sessions(), BTreeSet::from([left, waiting]));
}

/// A daemon that was away kept nothing fresh, and forgets what is old as it
/// next settles something, before each session had time to come back.
#[test]
fn what_was_left_for_the_person_outlasts_a_long_time_away() {
    if isolated(&format!(
        "{MODULE}::what_was_left_for_the_person_outlasts_a_long_time_away"
    ))
    .is_some()
    {
        return;
    }
    let (device, slow) = Device::asking();
    let quick = device.ask("ASK_PERMISSION quick");
    for session in [slow, quick] {
        let leave = Request::Leave {
            by: reviewer().automation,
            prompt: device.prompt(session),
            why: None,
        };
        assert_eq!(device.serve(leave), Reply::Left);
    }
    let registry = device.registry();
    let two_days: i64 = 2 * 24 * 60 * 60 * 1000;
    registry
        .lock()
        .unwrap()
        .fixture_connection()
        .execute(
            "UPDATE automation_prompt_settled SET at_ms = at_ms - ?1",
            [two_days],
        )
        .unwrap();
    // The next daemon starts, and only one of the sessions is back.
    let offers = device.host.services().prompt_offers();
    *offers.restored.lock().unwrap() = false;
    let now = super::super::now().unwrap();
    offers
        .restore_settled(&registry.lock().unwrap(), now)
        .unwrap();
    let (key, request) = waiting_prompts(&device.host)
        .into_iter()
        .find(|(session, _, _)| *session == quick)
        .map(|(session, _, requests)| ((session, requests[0].id.clone()), requests[0].clone()))
        .unwrap();
    keep_settled(&registry, &[(key, request)], now).unwrap();
    assert!(device.offered().is_empty());
}

#[test]
fn only_a_linked_computers_daemon_is_given_prompts() {
    if isolated(&format!(
        "{MODULE}::only_a_linked_computers_daemon_is_given_prompts"
    ))
    .is_some()
    {
        return;
    }
    let (host, _, _) = fixture();
    let _delivery = host.lock().unwrap().register_client(CLIENT);
    let by = reviewer().automation;
    denied_to(serve(&host, CLIENT, Request::Watch { by, seen: None }).unwrap_err());
}

#[test]
fn a_restarted_device_still_knows_whom_it_let_answer() {
    if isolated(&format!(
        "{MODULE}::a_restarted_device_still_knows_whom_it_let_answer"
    ))
    .is_some()
    {
        return;
    }
    let device = Device::linked();
    device.allow();
    let (laptop, key) = (device.laptop, device.key.clone());
    drop(device);
    let next = Device::of(fixture_after_a_restart(), laptop, key);
    next.connect();
    let session = next.ask("ASK_PERMISSION after the restart");
    assert_eq!(next.offered(), [session]);
}

/// The bot that would decide them may be what started the agent, and is there.
#[test]
fn the_prompts_of_an_agent_a_linked_computer_started_stay_the_persons() {
    if isolated(&format!(
        "{MODULE}::the_prompts_of_an_agent_a_linked_computer_started_stay_the_persons"
    ))
    .is_some()
    {
        return;
    }
    let (device, session) = Device::asking();
    let theirs = device.ask("ASK_PERMISSION theirs");
    let linked = Lineage(TerminalId::new());
    {
        let registry = device.registry();
        let registry = registry.lock().unwrap();
        let mut agent = registry.agent_for_session(theirs).unwrap().unwrap();
        agent.origin = crate::agent_execution::Origin::Child { parent: linked };
        let changed = registry.fixture_connection().execute(
            "UPDATE agents SET origin=?2, record=?3 WHERE id=?1",
            rusqlite::params![
                agent.id.to_string(),
                serde_json::to_string(&agent.origin).unwrap(),
                serde_json::to_string(&agent).unwrap()
            ],
        );
        assert_eq!(changed.unwrap(), 1);
    }
    assert_eq!(
        device.offered(),
        [session, theirs]
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
    );
    let noted = device.registry().lock().unwrap().note_peer_lineage(
        device.laptop,
        Lineage(TerminalId::new()),
        linked,
        1,
    );
    noted.unwrap();
    assert_eq!(device.offered(), [session]);
    assert_eq!(device.sessions().len(), 2, "both still wait");
}
