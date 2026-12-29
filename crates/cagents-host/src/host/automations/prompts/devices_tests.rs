use super::*;
use crate::{
    automations::{
        SessionMode,
        builtin::{self, PERMISSION_REVIEWER, PERMISSION_REVIEWER_ID},
        prompts::{VerdictKind, remote::Look, remote::Waits},
    },
    host::{
        agent_execution::tests::{eventually, fixture, isolated},
        automations::prompts::Inner,
        model::{Registry, automation_prompts::Legacy},
    },
    model::TerminalId,
};

const DEVICE: &str = "laptop";

/// A linked device as its daemon answers, with replies given by the test.
struct Device {
    session: TerminalId,
    /// The requests that wait there.
    waiting: Vec<chat::Request>,
    allowed: bool,
    /// What becomes of the next answers.
    becomes: VecDeque<Result<Reply, Failure>>,
    answers: Vec<Answer>,
    left: Vec<(String, Option<String>)>,
}

impl Device {
    fn asking(ids: &[&str]) -> Self {
        Self {
            session: TerminalId::new(),
            waiting: ids.iter().map(|id| request(id)).collect(),
            allowed: true,
            becomes: VecDeque::new(),
            answers: Vec::new(),
            left: Vec::new(),
        }
    }

    fn ask(&mut self, request: Request, _: Duration) -> Result<Reply, Failure> {
        if !self.allowed {
            return Ok(Reply::NotAllowed);
        }
        Ok(match request {
            Request::Watch { .. } => Reply::Waiting(Waiting {
                seen: format!("{} waiting", self.waiting.len()),
                prompts: self
                    .waiting
                    .iter()
                    .map(|request| Waits {
                        prompt: Named {
                            session: self.session,
                            digest: request.id.clone(),
                        },
                        request: request.clone(),
                    })
                    .collect(),
            }),
            Request::Look { prompt, .. } => {
                let asked = self.waiting.iter().find(|asks| asks.id == prompt.digest);
                asked.map_or(Reply::Gone, |request| {
                    Reply::Look(Box::new(Look {
                        id: Uuid::new_v4(),
                        context: described(request),
                    }))
                })
            }
            Request::Answer(answer) => {
                self.answers.push(answer);
                return self.becomes.pop_front().expect("no more is answered");
            }
            Request::Leave { prompt, why, .. } => {
                self.waiting.retain(|asks| asks.id != prompt.digest);
                self.left.push((prompt.digest, why));
                Reply::Left
            }
            Request::SetAllowed { .. } => panic!("a desk says nobody may answer"),
        })
    }
}

fn request(id: &str) -> chat::Request {
    let choice = |(id, label): (&str, &str)| chat::Choice {
        id: id.into(),
        label: label.into(),
        description: String::new(),
    };
    chat::Request {
        id: id.into(),
        kind: chat::RequestKind::Approval,
        title: "Run the tests".into(),
        actions: [("allow", "Allow once"), ("deny", "Deny")]
            .map(choice)
            .into(),
        description: String::new(),
        fields: Vec::new(),
        subject: None,
    }
}

fn described(request: &chat::Request) -> PromptContext {
    PromptContext {
        reference: String::new(),
        device: None,
        request: request.clone(),
        provider: crate::agent::Provider::Claude,
        directory: "/there".into(),
        permission_mode: None,
        off: None,
        title: None,
        person: Default::default(),
        person_unclear: false,
        task: None,
        mail: Vec::new(),
        transcript: String::new(),
    }
}

fn verdicts() -> Result<shared::Verdicts, String> {
    shared::parse_verdicts(
        r#"{"prompts": [{"ref": "P1", "decision": "answer", "action": "allow", "reason": "The task says so."}]}"#,
    )
}

fn approved() -> Result<Reply, Failure> {
    became(Outcome::Approved)
}

fn became(outcome: Outcome) -> Result<Reply, Failure> {
    Ok(Reply::Answered(Answered {
        outcome,
        action: Some("Allow once".into()),
        reason: "The task says so.".into(),
    }))
}

/// The Permission reviewer here, on, at the desk of one device.
struct Deciding {
    registry: agent_execution::SharedRegistry,
    desk: Desk,
    control: Control,
    _directory: tempfile::TempDir,
}

impl Deciding {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let repository = directory.path().canonicalize().unwrap();
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        registry
            .apply(&crate::workspace_model::ModelEdit::OpenProject {
                repository: repository.clone(),
                name: "Prompts".into(),
                kind: crate::model::ProjectKind::Folder,
            })
            .unwrap();
        let target = crate::agent_execution::Target {
            repository: repository.clone(),
            directory: repository,
            placement: None,
        };
        let identity = crate::automations::DirectoryIdentity {
            device: 1,
            inode: 1,
        };
        let on = Legacy {
            enabled: true,
            ..Default::default()
        };
        let definition = builtin::default(PERMISSION_REVIEWER, target).unwrap();
        registry
            .add_builtin(PERMISSION_REVIEWER_ID, definition, identity, on, 100)
            .unwrap();
        let by = active(&registry);
        Self {
            registry: Arc::new(Mutex::new(registry)),
            desk: Desk::new(DEVICE.into(), by),
            control: Control::default(),
            _directory: directory,
        }
    }

    fn watch(&mut self, device: &mut Device) {
        let watched = self
            .desk
            .watch(&mut |request, within| device.ask(request, within), None, 0);
        assert!(watched.is_ok());
    }

    fn is_due(&self) -> bool {
        !self.desk.ledger.due(0).is_empty()
    }

    /// A run decides what is due, having been told of it, with `verdicts`.
    fn decide(&mut self, verdicts: Result<shared::Verdicts, String>) {
        let owner = self.desk.by.id;
        let due = self.desk.ledger.due(0).remove(&owner).unwrap();
        let mut turn = Turn {
            firing: Uuid::new_v4(),
            prompts: Vec::new(),
            shown: BTreeMap::new(),
        };
        for (key, request) in due {
            self.desk.looks.insert(key.clone(), Uuid::new_v4());
            let reference = format!("P{}", turn.prompts.len() + 1);
            turn.prompts.push((reference, key, request));
        }
        self.desk.ledger.begin(owner, turn.clone(), 0);
        self.desk.ledger.end_turn(owner);
        let by = self.desk.by(Some(turn.firing), None);
        self.desk
            .take_verdicts(&self.registry, &turn, verdicts, by, 1);
    }

    fn deliver(&mut self, device: &mut Device) -> Result<(), End> {
        self.desk.deliver(
            &self.registry,
            &self.control,
            &mut |request, within| device.ask(request, within),
            1,
        )
    }

    fn told(&mut self, device: &mut Device) {
        assert!(self.deliver(device).is_ok(), "the device was told");
    }

    /// What the history here says, newest first.
    fn recorded(&self) -> Vec<Decision> {
        let registry = self.registry.lock().unwrap();
        registry.prompt_decisions(None, None, 10).unwrap()
    }
}

fn active(registry: &Registry) -> Active {
    let [answerer] = <[_; 1]>::try_from(registry.prompt_answerers().unwrap()).unwrap();
    Active {
        id: answerer.id,
        revision: answerer.revision,
        execution_revision: answerer.execution_revision,
        created_ms: answerer.created_ms,
    }
}

#[test]
fn the_history_says_what_the_device_made_of_an_answer() {
    for outcome in [Outcome::Approved, Outcome::Superseded, Outcome::Deferred] {
        let (mut deciding, mut device) = (Deciding::new(), Device::asking(&["r1"]));
        deciding.watch(&mut device);
        deciding.decide(verdicts());
        assert!(deciding.recorded().is_empty(), "only the device knows");
        device.becomes.push_back(became(outcome));
        deciding.told(&mut device);

        let [decision] = <[_; 1]>::try_from(deciding.recorded()).unwrap();
        assert_eq!(decision.outcome, outcome);
        assert_eq!(decision.device.as_deref(), Some(DEVICE));
        assert_eq!(decision.id, device.answers[0].id);
        assert!(!deciding.is_due(), "it is decided once");
        deciding.watch(&mut device);
        assert!(!deciding.is_due(), "though the device still shows it");
    }
}

#[test]
fn an_answer_whose_reply_was_lost_is_sent_again_as_the_same() {
    // The device says what it did the first time or, once it restarted, only
    // that the prompt is gone.
    for (again, outcome, reason) in [
        (approved(), Outcome::Approved, "The task says so."),
        (became(Outcome::Superseded), Outcome::Failed, UNHEARD),
    ] {
        let (mut deciding, mut device) = (Deciding::new(), Device::asking(&["r1"]));
        deciding.watch(&mut device);
        deciding.decide(verdicts());
        device.becomes = [Err(Failure::Failed("lost".into())), again].into();
        assert!(matches!(
            deciding.deliver(&mut device),
            Err(End::Failed(Failure::Failed(_)))
        ));
        assert!(deciding.recorded().is_empty(), "it isn't known yet");

        deciding.told(&mut device);
        let [first, second] = &device.answers[..] else {
            panic!("{:?}", device.answers)
        };
        assert_eq!(first, second);
        let [decision] = <[_; 1]>::try_from(deciding.recorded()).unwrap();
        assert_eq!((decision.outcome, &*decision.reason), (outcome, reason));
    }
}

#[test]
fn an_answer_a_stopping_device_refused_was_not_applied() {
    let (mut deciding, mut device) = (Deciding::new(), Device::asking(&["r1"]));
    deciding.watch(&mut device);
    deciding.decide(verdicts());
    let stopping = Failure::Refused(ControlError::Remote {
        code: ProtocolErrorCode::DaemonShutdownCommitted,
        message: "stopping".into(),
        retryable: true,
    });
    device.becomes = [Err(stopping), became(Outcome::Superseded)].into();
    assert!(deciding.deliver(&mut device).is_err());
    deciding.told(&mut device);
    // The person answered it meanwhile, which is in no doubt.
    assert_eq!(deciding.recorded()[0].outcome, Outcome::Superseded);
}

#[test]
fn a_device_that_keeps_moving_on_has_its_prompt_left_for_the_person() {
    let (mut deciding, mut device) = (Deciding::new(), Device::asking(&["r1"]));
    deciding.watch(&mut device);
    for _ in 0..2 {
        deciding.decide(verdicts());
        device.becomes.push_back(Ok(Reply::DecideAgain));
        deciding.told(&mut device);
        assert!(deciding.is_due(), "it is decided on what is there now");
        assert!(deciding.recorded().is_empty());
    }
    deciding.decide(verdicts());
    device.becomes.push_back(Ok(Reply::DecideAgain));
    deciding.told(&mut device);
    assert!(!deciding.is_due());
    assert_eq!(device.left, [("r1".to_owned(), Some(MOVED.to_owned()))]);
    assert_eq!(deciding.recorded()[0].reason, MOVED);
}

#[test]
fn a_reply_that_says_nothing_of_a_prompt_leaves_it_for_the_person() {
    let (mut deciding, mut device) = (Deciding::new(), Device::asking(&["r1", "r2"]));
    deciding.watch(&mut device);
    // It speaks of the first only.
    deciding.decide(verdicts());
    device.becomes.push_back(approved());
    deciding.told(&mut device);
    assert_eq!(device.answers.len(), 1);
    assert_eq!(device.answers[0].prompt.digest, "r1");
    assert_eq!(device.answers[0].verdict.decision, VerdictKind::Answer);
    let [(left, why)] = &device.left[..] else {
        panic!("{:?}", device.left)
    };
    assert_eq!(left, "r2");
    let failed = deciding
        .recorded()
        .into_iter()
        .find(|decision| decision.outcome == Outcome::Failed)
        .unwrap();
    assert_eq!(why.as_ref(), Some(&failed.reason));
}

#[test]
fn a_prompt_answered_there_first_is_told_nothing() {
    let (mut deciding, mut device) = (Deciding::new(), Device::asking(&["r1"]));
    deciding.watch(&mut device);
    let owner = deciding.desk.by.id;
    let due = deciding.desk.ledger.due(0).remove(&owner).unwrap();
    let [(key, request)] = <[_; 1]>::try_from(due).unwrap();
    deciding.desk.looks.insert(key.clone(), Uuid::new_v4());
    let turn = Turn {
        firing: Uuid::new_v4(),
        prompts: vec![("P1".into(), key, request)],
        shown: BTreeMap::new(),
    };
    deciding.desk.ledger.begin(owner, turn.clone(), 0);
    device.waiting.clear();
    deciding.watch(&mut device);
    assert!(!deciding.desk.ledger.turn_is_live(owner), "its run is over");
    deciding.desk.ledger.end_turn(owner);
    let by = deciding.desk.by(Some(turn.firing), None);
    deciding
        .desk
        .take_verdicts(&deciding.registry, &turn, verdicts(), by, 1);
    deciding.told(&mut device);
    assert!(device.answers.is_empty());
    assert_eq!(deciding.recorded()[0].outcome, Outcome::Superseded);
}

#[test]
fn nothing_is_sent_once_it_is_off_here_or_stopped_there() {
    // Off here: the answer never leaves.
    let (mut deciding, mut device) = (Deciding::new(), Device::asking(&["r1"]));
    deciding.watch(&mut device);
    deciding.decide(verdicts());
    deciding
        .registry
        .lock()
        .unwrap()
        .set_event_automation_enabled(
            PERMISSION_REVIEWER_ID,
            deciding.desk.by.revision,
            false,
            true,
            200,
        )
        .unwrap();
    assert!(matches!(deciding.deliver(&mut device), Err(End::Done)));
    assert!(device.answers.is_empty());

    // Told to stop before the registry says so.
    let (mut deciding, mut device) = (Deciding::new(), Device::asking(&["r1"]));
    deciding.watch(&mut device);
    deciding.decide(verdicts());
    deciding.control.stop();
    assert!(matches!(deciding.deliver(&mut device), Err(End::Done)));
    assert!(device.answers.is_empty());

    // Stopped there.
    let (mut deciding, mut device) = (Deciding::new(), Device::asking(&["r1"]));
    deciding.watch(&mut device);
    deciding.decide(verdicts());
    device.allowed = false;
    assert!(matches!(
        deciding.deliver(&mut device),
        Err(End::Stopped(automations)) if automations == [PERMISSION_REVIEWER_ID]
    ));
    assert!(device.answers.is_empty());
}

#[test]
fn what_waited_as_it_was_turned_on_is_left_for_the_person() {
    let (mut deciding, mut device) = (Deciding::new(), Device::asking(&["r1", "r2"]));
    let left = deciding
        .desk
        .leave_what_waits(&mut |request, within| device.ask(request, within));
    assert!(left.is_ok());
    assert_eq!(device.left, [("r1".into(), None), ("r2".into(), None)]);
    deciding.watch(&mut device);
    assert!(!deciding.is_due());

    device.waiting.push(request("r3"));
    deciding.watch(&mut device);
    assert!(deciding.is_due(), "one that came since is decided");
}

#[test]
fn a_devices_prompts_wait_for_this_computers_and_share_no_chat_with_them() {
    let name = "host::automations::prompts::devices::tests::a_devices_prompts_wait_for_this_computers_and_share_no_chat_with_them";
    if isolated(name).is_some() {
        return;
    }
    let (host, submit, _) = fixture();
    let _broker = crate::host::automations::start(&host).unwrap();
    let crate::agent_execution::Destination::New(agent) = submit.destination else {
        unreachable!()
    };
    // As the Permission reviewer, on the provider the fixture has.
    let mut definition = builtin::default(PERMISSION_REVIEWER, agent.target.clone()).unwrap();
    definition.builtin = None;
    definition.agent = agent;
    definition.agent.permission_mode =
        shared::read_only_mode(definition.agent.provider).map(Into::into);
    assert_eq!(definition.session_mode, SessionMode::Reuse);
    let bot = crate::host::automations::service::create(&host, definition).unwrap();
    let registry = agent_execution::registry(&host).unwrap();
    let by = {
        let mut registry = registry.lock().unwrap();
        let now = super::super::now().unwrap();
        registry
            .set_event_automation_enabled(bot.id, bot.revision, true, true, now)
            .unwrap();
        active(&registry)
    };
    let owner = Handle(Arc::new(Inner {
        host: Arc::downgrade(&host),
        watching: std::sync::atomic::AtomicBool::new(true),
        wake: Default::default(),
        work: Default::default(),
        progress: Default::default(),
        marks: Default::default(),
        started_ms: 0,
        asked: Default::default(),
        devices: Default::default(),
    }));
    let broker = host.services().automations().unwrap();
    let ended = |firing: Uuid| {
        let read = || registry.lock().unwrap().automation_firing(firing).unwrap();
        // Its chat holds the automation until it is let go too.
        let over = || {
            let firing = read();
            !firing.state.is_active() && !firing.release_pending
        };
        eventually(over, "the run never ended");
        read()
    };
    let locally = || {
        let revision = by.execution_revision;
        let fired = broker.fire_on_prompts(by.id, revision, 1, "Prompt P1", None);
        ended(fired.unwrap().id)
    };
    let first = locally();
    assert_eq!(first.state, FiringState::Succeeded);

    let mut device = Device::asking(&["r1"]);
    let mut desk = Desk::new(DEVICE.into(), by.clone());
    let mut begin = |desk: &mut Desk| {
        let mut ask = |request: Request, within: Duration| device.ask(request, within);
        assert!(desk.watch(&mut ask, None, 0).is_ok());
        let begun = desk.begin(&owner, &host, &registry, &mut ask, 0);
        assert!(begun.is_ok());
        desk.ledger.turn(by.id).map(|turn| turn.firing)
    };
    let here = TerminalId::new();
    let mine = [(by.id, here, request("mine"))];
    owner.work().ledger.observe(mine, [], 0);
    assert_eq!(begin(&mut desk), None, "this computer's own go first");
    owner.work().ledger.observe([], [], 0);

    let firing = begin(&mut desk).expect("nothing else waits");
    let there = ended(firing);
    assert_eq!(there.asked_by(), Some(DEVICE));
    assert_ne!(there.agent, first.agent, "it has a chat of its own");
    assert_eq!(
        locally().agent,
        first.agent,
        "which is not the one this computer's go on in"
    );

    // The fixture's reply holds no verdict.
    desk.follow_run(&host, &registry, 1);
    let decisions = registry.lock().unwrap().prompt_decisions(None, None, 10);
    let [decision] = <[_; 1]>::try_from(decisions.unwrap()).unwrap();
    assert_eq!(decision.outcome, Outcome::Failed);
    assert_eq!(decision.device.as_deref(), Some(DEVICE));
    assert!(matches!(desk.untold.front(), Some(Untold::Leave(..))));
}

/// What a device says of choices it wasn't sent stops nothing, and is no
/// reason to connect to it again at once.
#[test]
fn only_what_a_device_was_told_can_be_stopped_there() {
    let owner = Handle(Arc::new(Inner {
        host: std::sync::Weak::new(),
        watching: std::sync::atomic::AtomicBool::new(true),
        wake: Default::default(),
        work: Default::default(),
        progress: Default::default(),
        marks: Default::default(),
        started_ms: 0,
        asked: Default::default(),
        devices: Default::default(),
    }));
    let decider = |id| Decider {
        automation: Uuid::from_u128(id),
        name: "Bot".into(),
        choice: Uuid::from_u128(id * 10),
    };
    let peer = Uuid::new_v4();
    let key = crate::device_trust::LinkKey::generate().unwrap();
    let following = Following {
        device: DEVICE.into(),
        link: LinkId::of(peer, &key),
        peer,
        deciders: vec![decider(1), decider(2)],
        by: None,
    };
    let watcher = Watcher::new(owner, following, Default::default());
    let told = |stopped: &[u128]| {
        let stopped: Vec<Uuid> = stopped.iter().map(|id| Uuid::from_u128(*id)).collect();
        watcher.tell(&mut |request, _| {
            assert!(matches!(request, Request::SetAllowed { .. }));
            Ok(Reply::Stopped(stopped.clone()))
        })
    };
    assert!(matches!(told(&[2]), Err(End::Stopped(ids)) if ids == [Uuid::from_u128(2)]));
    assert!(matches!(told(&[7, 1]), Err(End::Stopped(ids)) if ids == [Uuid::from_u128(1)]));
    for unknown in [&[][..], &[7]] {
        assert!(matches!(
            told(unknown),
            Err(End::Failed(Failure::Failed(_)))
        ));
    }
}
