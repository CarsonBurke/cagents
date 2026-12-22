use super::*;
use crate::{
    agent_execution::{Authority, Destination, Submit},
    automations::{
        Definition, PromptScope, SessionMode, When,
        prompts::{Verdict, VerdictKind},
    },
    device_trust::{LinkKey, Relay, Request as Trust, relay_proof},
    host::agent_execution::tests::{eventually, fixture, isolated},
};

const MODULE: &str = "host::automations::prompts::remote::tests";
const CLIENT: ClientId = 71;

/// A device a linked laptop's daemon is connected to, where one session
/// waits on a permission prompt.
struct Device {
    host: SharedHost,
    submit: Submit,
    root: std::path::PathBuf,
    session: TerminalId,
    laptop: Uuid,
}

impl Device {
    fn new() -> Self {
        let (host, mut submit, path) = fixture();
        submit.prompt = "ASK_PERMISSION to fix the parser".into();
        // As in a daemon that answers prompts with automations of its own.
        host.lock().unwrap().workspace_reopening = true;
        let device = Self {
            session: ask(&host, submit.clone()),
            root: path.parent().unwrap().to_owned(),
            host,
            submit,
            laptop: Uuid::new_v4(),
        };
        device.link();
        device
    }

    fn link(&self) {
        let trust = trust::trust_path().unwrap();
        let (peer, key) = (self.laptop, LinkKey::generate().unwrap());
        trust::process_at(
            &trust,
            Trust::RegisterPeer {
                peer,
                label: "laptop".into(),
                key: key.clone(),
            },
        )
        .unwrap();
        let _delivery = self.host.lock().unwrap().register_client(CLIENT);
        let nonce = trust::challenge(&self.host, CLIENT).unwrap();
        mailbox::relay::serve_at(
            &trust,
            &self.host,
            CLIENT,
            Relay::Authenticate {
                peer,
                proof: relay_proof(&key, &nonce, peer),
            },
        )
        .unwrap();
    }

    /// What the laptop is given that it hasn't `seen`.
    fn watch(&self, seen: Option<&str>) -> Waiting {
        let request = Request::Watch {
            seen: seen.map(str::to_owned),
            by: reviewer(),
        };
        match serve(&self.host, CLIENT, request).unwrap() {
            Reply::Waiting(waiting) => waiting,
            reply => panic!("{reply:?}"),
        }
    }

    /// The one prompt offered to the laptop.
    fn offer(&self) -> Offer {
        let [offer] = <[Offer; 1]>::try_from(self.watch(None).prompts).unwrap();
        offer
    }

    fn answer(&self, answer: &Answer) -> Answered {
        match serve(&self.host, CLIENT, Request::Answer(answer.clone())).unwrap() {
            Reply::Answered(answered) => answered,
            reply => panic!("{reply:?}"),
        }
    }

    fn status(&self) -> crate::automations::prompts::Status {
        let request = crate::automations::Request::PromptAnswering;
        match super::super::process(&self.host, request).unwrap() {
            crate::automations::Response::PromptAnswering(status) => status,
            response => panic!("{response:?}"),
        }
    }

    fn decisions(&self) -> String {
        std::fs::read_to_string(self.root.join("decisions")).unwrap_or_default()
    }

    fn requests(&self) -> Vec<chat::Request> {
        self.host.lock().unwrap().chats[&self.session]
            .handle()
            .requests()
    }

    fn notes(&self) -> Vec<String> {
        let handle = self.host.lock().unwrap().chats[&self.session].handle();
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
}

/// Starts an agent and returns its session once it waits on a prompt.
pub(in super::super) fn ask(host: &SharedHost, submit: Submit) -> TerminalId {
    let accepted = agent_execution::submit(host, &Authority::default(), submit).unwrap();
    let mut session = None;
    eventually(
        || {
            session = agent_execution::registry(host)
                .unwrap()
                .lock()
                .unwrap()
                .agent(accepted.agent.id)
                .unwrap()
                .session
                .map(|session| session.id());
            session.is_some_and(|session| {
                waiting(host)
                    .iter()
                    .any(|(waiting, _, _)| *waiting == session)
            })
        },
        "the agent never asked",
    );
    session.unwrap()
}

pub(in super::super) fn verdict(decision: VerdictKind, action: Option<&str>) -> Verdict {
    Verdict {
        reference: String::new(),
        decision,
        action: action.map(str::to_owned),
        answers: Vec::new(),
        reason: "It only runs the tests".into(),
    }
}

fn reviewer() -> Decider {
    Decider {
        automation: Uuid::from_u128(3),
        name: "Permission\nreviewer".into(),
    }
}

fn answer(offer: &Offer, verdict: Verdict) -> Answer {
    Answer {
        id: Uuid::new_v4(),
        session: offer.session,
        digest: offer.digest.clone(),
        by: reviewer(),
        verdict,
    }
}

#[test]
fn a_linked_computers_automation_answers_a_prompt_here_once() {
    let name = format!("{MODULE}::a_linked_computers_automation_answers_a_prompt_here_once");
    if isolated(&name).is_some() {
        return;
    }
    let device = Device::new();
    let first = device.watch(None);
    let [offer] = first.prompts.as_slice() else {
        panic!("{first:?}")
    };
    assert_eq!(offer.session, device.session);
    assert_eq!(offer.prompt.request, device.requests()[0]);
    assert_eq!(offer.prompt.directory, device.root.join("project"));
    let task = offer.prompt.task.as_ref().unwrap();
    assert!(task.by_person && task.text.contains("fix the parser"));

    // Another prompt is given as soon as it waits, beside the first.
    std::thread::scope(|scope| {
        let next = scope.spawn(|| device.watch(Some(&first.seen)));
        let mut submit = device.submit.clone();
        submit.idempotency_key = "second".into();
        ask(&device.host, submit);
        let next = next.join().unwrap();
        assert_ne!(next.seen, first.seen);
        assert_eq!(next.prompts.len(), 2);
    });

    let approval = answer(offer, verdict(VerdictKind::Answer, Some("allow")));
    // A prompt that changed since isn't the one decided.
    let stale = Answer {
        id: Uuid::new_v4(),
        digest: "another prompt".into(),
        ..approval.clone()
    };
    assert_eq!(device.answer(&stale).outcome, Outcome::Superseded);
    assert_eq!(device.requests().len(), 1);

    let answered = device.answer(&approval);
    assert_eq!(answered.outcome, Outcome::Approved, "{answered:?}");
    eventually(
        || device.decisions() == "allow\n",
        "the session never went on",
    );
    assert_eq!(
        device.notes(),
        ["Approved by Permission reviewer on laptop: It only runs the tests"]
    );
    // Its reply was lost, so the laptop sends it again; then another late one.
    assert_eq!(device.answer(&approval), answered);
    let late = Answer {
        id: Uuid::new_v4(),
        ..approval
    };
    assert_eq!(device.answer(&late).outcome, Outcome::Superseded);
    assert_eq!(device.decisions(), "allow\n");
    assert_eq!(device.watch(None).prompts.len(), 1);
}

#[test]
fn an_answer_an_automation_here_could_not_give_is_refused_and_the_prompt_left() {
    let name = format!(
        "{MODULE}::an_answer_an_automation_here_could_not_give_is_refused_and_the_prompt_left"
    );
    if isolated(&name).is_some() {
        return;
    }
    let device = Device::new();
    let offer = device.offer();
    let refused = device.answer(&answer(
        &offer,
        verdict(VerdictKind::Answer, Some("not offered")),
    ));
    assert_eq!(refused.outcome, Outcome::Failed);
    assert_eq!(device.requests().len(), 1);
    assert!(
        device.watch(None).prompts.is_empty(),
        "it stays the person's"
    );

    let mut submit = device.submit.clone();
    submit.idempotency_key = "second".into();
    let second = ask(&device.host, submit);
    let offer = device.offer();
    assert_eq!(offer.session, second);
    let left = device.answer(&answer(&offer, verdict(VerdictKind::Defer, None)));
    assert_eq!(left.outcome, Outcome::Deferred);
    assert!(device.watch(None).prompts.is_empty());

    // One the laptop couldn't decide, as when its run failed.
    let mut submit = device.submit.clone();
    submit.idempotency_key = "third".into();
    ask(&device.host, submit);
    let Offer {
        session, digest, ..
    } = device.offer();
    let request = Request::Leave { session, digest };
    assert_eq!(serve(&device.host, CLIENT, request).unwrap(), Reply::Left);
    assert!(device.watch(None).prompts.is_empty());
    // Nor after the laptop was away for a week, when nothing looked.
    let registry = agent_execution::registry(&device.host).unwrap();
    registry
        .lock()
        .unwrap()
        .fixture_connection()
        .execute(
            "UPDATE automation_prompt_settled SET at_ms = at_ms - ?1",
            [7 * 24 * 60 * 60 * 1000_i64],
        )
        .unwrap();
    assert!(device.watch(None).prompts.is_empty());

    // One it answers with a permission that outlasts the prompt.
    let mut submit = device.submit.clone();
    submit.idempotency_key = "fourth".into();
    submit.prompt = "ASK_LASTING".into();
    ask(&device.host, submit);
    let offer = device.offer();
    let lasting = "allow_session";
    let actions = &offer.prompt.request.actions;
    assert!(actions.iter().any(|action| action.id == lasting));
    let refused = device.answer(&answer(&offer, verdict(VerdictKind::Answer, Some(lasting))));
    assert_eq!(refused.outcome, Outcome::Failed);
    assert!(refused.reason.contains("only you can give"), "{refused:?}");
    assert!(device.watch(None).prompts.is_empty());

    // The prompts here say whose they are, and who decides the next.
    let status = device.status();
    assert_eq!(status.left.len(), 4);
    assert_eq!(status.sessions.len(), 4);
    assert!(
        status
            .sessions
            .iter()
            .all(|covered| covered.on && covered.name == "Permission reviewer on laptop"),
        "{status:?}"
    );
    assert_eq!(device.decisions(), "");
}

#[test]
fn what_answering_is_off_for_or_an_automation_here_covers_is_not_offered() {
    let name =
        format!("{MODULE}::what_answering_is_off_for_or_an_automation_here_covers_is_not_offered");
    if isolated(&name).is_some() {
        return;
    }
    let device = Device::new();
    let offer = device.offer();
    let approval = || answer(&offer, verdict(VerdictKind::Answer, Some("allow")));

    // An automation here comes first, even once the laptop decided.
    let Destination::New(agent) = device.submit.destination.clone() else {
        unreachable!()
    };
    let covering = crate::host::automations::service::create(
        &device.host,
        Definition {
            name: "Local reviewer".into(),
            prompt: "Decide".into(),
            agent,
            when: When::Schedule(crate::automations::Schedule {
                pattern: crate::automations::SchedulePattern::Daily { hour: 3, minute: 0 },
                timezone: "UTC".into(),
            }),
            builtin: None,
            visibility: None,
            session_mode: SessionMode::Reuse,
            reuse_minutes: None,
            precheck: None,
        },
    )
    .unwrap();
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
    assert!(device.watch(None).prompts.is_empty());
    assert_eq!(device.answer(&approval()).outcome, Outcome::Withdrawn);
    cover(false);
    assert_eq!(device.watch(None).prompts.len(), 1);

    // What waits while answering is off for the session stays the person's.
    let answered = |on| {
        super::super::process(
            &device.host,
            crate::automations::Request::SetSessionPrompts {
                session: device.session,
                answered: on,
            },
        )
        .unwrap()
    };
    answered(false);
    assert!(device.watch(None).prompts.is_empty());
    assert_eq!(device.answer(&approval()).outcome, Outcome::Withdrawn);
    answered(true);
    assert!(device.watch(None).prompts.is_empty());
    assert_eq!(device.requests().len(), 1);
    assert_eq!(device.decisions(), "");
}

#[test]
fn a_computer_unlinked_before_its_answer_is_applied_decides_nothing() {
    let name =
        format!("{MODULE}::a_computer_unlinked_before_its_answer_is_applied_decides_nothing");
    if isolated(&name).is_some() {
        return;
    }
    let device = Device::new();
    let approval = answer(&device.offer(), verdict(VerdictKind::Answer, Some("allow")));
    let offers = device.host.services().prompt_offers();
    std::thread::scope(|scope| {
        // Another computer's answer is being applied.
        let applying = offers.answered.lock().unwrap();
        let late =
            scope.spawn(|| serve(&device.host, CLIENT, Request::Answer(approval)).unwrap_err());
        trust::process_with(
            &device.host,
            &trust::trust_path().unwrap(),
            Trust::ForgetPeer {
                peer: device.laptop,
            },
        )
        .unwrap();
        drop(applying);
        let error = late.join().unwrap();
        assert_eq!(error.code, ProtocolErrorCode::PermissionDenied, "{error:?}");
    });
    assert_eq!(device.requests().len(), 1);
    assert_eq!(device.decisions(), "");
}

#[test]
fn only_a_linked_computers_daemon_is_given_prompts() {
    let name = format!("{MODULE}::only_a_linked_computers_daemon_is_given_prompts");
    if isolated(&name).is_some() {
        return;
    }
    let (host, _, _) = fixture();
    let _delivery = host.lock().unwrap().register_client(CLIENT);
    let request = Request::Watch {
        seen: None,
        by: reviewer(),
    };
    let error = serve(&host, CLIENT, request).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
}
