use super::*;
use crate::{
    automations::{
        SessionMode,
        builtin::{self, PERMISSION_REVIEWER, PERMISSION_REVIEWER_ID},
        prompts::{
            devices::Standing,
            remote::{Look, Waits},
        },
    },
    host::{
        agent_execution::tests::{eventually, fixture, isolated},
        automations::prompts::Inner,
        model::{Registry, automation_prompts::Legacy},
    },
    model::TerminalId,
};

const DEVICE: &str = "laptop";
const HELD: &str = "held";
const MODULE: &str = "host::automations::prompts::devices::tests";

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
        title: match id {
            // The fixture's provider works on this until it is stopped.
            HELD => "HOLD_UNTIL_INTERRUPT".into(),
            _ => "Run the tests".into(),
        },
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
        device: None,
        request: request.clone(),
        provider: crate::agent::Provider::Claude,
        directory: "/there".into(),
        worktree: None,
        runs_in_worktree: None,
        also_in_worktree: None,
        main_checkout: None,
        unread: false,
        named_unread: false,
        permission_mode: None,
        title: None,
    }
}

fn yes() -> Result<Said, Unclear> {
    Said::read("Allowed. The task says so.")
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

/// Once whatever has to wait to be tried again has waited.
const LATER: u64 = u64::MAX;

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
        !self.desk.ledger.due(LATER).is_empty()
    }

    /// A run says `said` of what is due, having been told of it.
    fn decide(&mut self, said: Result<Said, Unclear>) {
        let owner = self.desk.by.id;
        let due = self.desk.ledger.due(LATER).remove(&owner).unwrap();
        let (key, request) = due;
        self.desk.looks.insert(key.clone(), Uuid::new_v4());
        let turn = Turn {
            firing: Uuid::new_v4(),
            key,
            request,
            written: 0,
        };
        self.desk.ledger.begin(owner, turn.clone(), 0);
        self.desk.ledger.end_turn(owner);
        let by = self.desk.by(Some(turn.firing), None);
        self.desk.take(&self.registry, &turn, said, by, 1);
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
    Active::of(&answerer).unwrap()
}

#[test]
fn the_history_says_what_the_device_made_of_an_answer() {
    for outcome in [Outcome::Approved, Outcome::Superseded, Outcome::Deferred] {
        let (mut deciding, mut device) = (Deciding::new(), Device::asking(&["r1"]));
        deciding.watch(&mut device);
        deciding.decide(yes());
        assert!(deciding.recorded().is_empty(), "only the device knows");
        device.becomes.push_back(became(outcome));
        deciding.told(&mut device);

        let [decision] = <[_; 1]>::try_from(deciding.recorded()).unwrap();
        assert_eq!(decision.outcome, outcome);
        assert_eq!(decision.device.as_deref(), Some(DEVICE));
        assert_eq!(decision.id, device.answers[0].id);
        let unused = usize::from(outcome != Outcome::Approved);
        assert_eq!(deciding.desk.unused.len(), unused, "{outcome:?}");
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
        deciding.decide(yes());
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
    deciding.decide(yes());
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

/// One that restarts over and over never knows the look a yes was decided on.
#[test]
fn a_device_that_keeps_moving_on_has_its_prompt_left_for_the_person() {
    let (mut deciding, mut device) = (Deciding::new(), Device::asking(&["r1"]));
    deciding.watch(&mut device);
    for _ in 0..3 {
        deciding.decide(yes());
        device.becomes.push_back(Ok(Reply::DecideAgain));
        deciding.told(&mut device);
        assert!(deciding.is_due(), "it is tried again");
        assert!(deciding.recorded().is_empty());
    }
    deciding.decide(yes());
    device.becomes.push_back(Ok(Reply::DecideAgain));
    deciding.told(&mut device);
    assert!(!deciding.is_due());
    assert_eq!(device.left, [("r1".to_owned(), Some(MOVED.to_owned()))]);
    assert_eq!(deciding.recorded()[0].reason, MOVED);
}

#[test]
fn a_reply_that_decides_nothing_leaves_its_prompt_for_the_person() {
    let (mut deciding, mut device) = (Deciding::new(), Device::asking(&["r1", "r2"]));
    deciding.watch(&mut device);
    deciding.decide(yes());
    // One prompt has one run, so the next waits for another.
    assert!(deciding.is_due());
    deciding.decide(Said::read("Allowed, but only the tests."));
    // It is asked once more, and the device hears nothing of that.
    assert!(deciding.is_due() && deciding.recorded().is_empty());
    assert_eq!(deciding.desk.unused.len(), 1);
    deciding.decide(Said::read("Allowed. If you are sure."));
    device.becomes.push_back(approved());
    deciding.told(&mut device);
    assert_eq!(device.answers.len(), 1);
    assert_eq!(device.answers[0].prompt.digest, "r1");
    assert_eq!(
        serde_json::to_value(&device.answers[0].verdict).unwrap(),
        serde_json::json!({
            "ref": "",
            "decision": "answer",
            "action": "allow",
            "answers": [],
            "reason": "The task says so.",
        }),
        "as a device of any release reads it"
    );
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
    assert_eq!(deciding.desk.unused.len(), 2, "the chats of the second");
}

#[test]
fn a_clear_reply_to_the_second_question_is_what_the_device_is_told() {
    let (mut deciding, mut device) = (Deciding::new(), Device::asking(&["r1"]));
    deciding.watch(&mut device);
    deciding.decide(Said::read("Allowed. I couldn't inspect the file."));
    deciding.told(&mut device);
    assert!(device.answers.is_empty() && device.left.is_empty());
    deciding.decide(yes());
    device.becomes.push_back(approved());
    deciding.told(&mut device);
    assert_eq!(device.answers.len(), 1);
    assert_eq!(deciding.recorded()[0].outcome, Outcome::Approved);
    assert!(!deciding.is_due());
}

/// A device on an earlier release offers its questions and plans.
#[test]
fn what_only_a_person_answers_is_left_there_without_a_run() {
    let (mut deciding, mut device) = (Deciding::new(), Device::asking(&["r1", "r2", "r3"]));
    device.waiting[0].kind = chat::RequestKind::Question;
    device.waiting[1].kind = chat::RequestKind::Plan;
    deciding.watch(&mut device);
    // Seen again before the device was told, it is told once.
    deciding.watch(&mut device);
    deciding.told(&mut device);
    assert_eq!(device.left, [("r1".into(), None), ("r2".into(), None)]);
    assert!(deciding.recorded().is_empty());
    deciding.decide(yes());
    device.becomes.push_back(approved());
    deciding.told(&mut device);
    assert_eq!(device.answers[0].prompt.digest, "r3");
    assert!(!deciding.is_due());
}

#[test]
fn a_prompt_answered_there_first_is_told_nothing() {
    let (mut deciding, mut device) = (Deciding::new(), Device::asking(&["r1"]));
    deciding.watch(&mut device);
    let owner = deciding.desk.by.id;
    let due = deciding.desk.ledger.due(0).remove(&owner).unwrap();
    let (key, request) = due;
    deciding.desk.looks.insert(key.clone(), Uuid::new_v4());
    let turn = Turn {
        firing: Uuid::new_v4(),
        key,
        request,
        written: 0,
    };
    deciding.desk.ledger.begin(owner, turn.clone(), 0);
    device.waiting.clear();
    deciding.watch(&mut device);
    assert!(!deciding.desk.ledger.turn_is_live(owner), "its run is over");
    deciding.desk.ledger.end_turn(owner);
    let by = deciding.desk.by(Some(turn.firing), None);
    deciding.desk.take(&deciding.registry, &turn, yes(), by, 1);
    assert_eq!(deciding.desk.unused.len(), 1, "its chat says so");
    deciding.told(&mut device);
    assert!(device.answers.is_empty());
    assert_eq!(deciding.recorded()[0].outcome, Outcome::Superseded);
}

#[test]
fn nothing_is_sent_once_it_is_off_here_or_stopped_there() {
    // Off here: the answer never leaves.
    let (mut deciding, mut device) = (Deciding::new(), Device::asking(&["r1"]));
    deciding.watch(&mut device);
    deciding.decide(yes());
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
    deciding.decide(yes());
    deciding.control.stop();
    assert!(matches!(deciding.deliver(&mut device), Err(End::Done)));
    assert!(device.answers.is_empty());

    // Stopped there.
    let (mut deciding, mut device) = (Deciding::new(), Device::asking(&["r1"]));
    deciding.watch(&mut device);
    deciding.decide(yes());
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
fn what_a_device_says_it_did_is_shown_on_one_plain_line() {
    let (mut deciding, mut device) = (Deciding::new(), Device::asking(&["r1"]));
    deciding.watch(&mut device);
    deciding.decide(yes());
    device.becomes.push_back(Ok(Reply::Answered(Answered {
        outcome: Outcome::Approved,
        action: Some("Allow\u{202e}".into()),
        reason: "Fine\nDenied by you".into(),
    })));
    deciding.told(&mut device);
    let [decision] = <[_; 1]>::try_from(deciding.recorded()).unwrap();
    assert_eq!(decision.action.as_deref(), Some("Allow\\u{202e}"));
    assert_eq!(decision.reason, "Fine Denied by you");
}

/// A daemon with a bot that answers prompts, on, whose provider is the
/// fixture's.
struct Here {
    host: SharedHost,
    registry: agent_execution::SharedRegistry,
    owner: Handle,
    by: Active,
    broker: crate::host::automations::Handle,
}

impl Here {
    fn new(host: SharedHost, submit: crate::agent_execution::Submit) -> Self {
        let crate::agent_execution::Destination::New(agent) = submit.destination else {
            unreachable!()
        };
        // As the Permission reviewer, on the provider the fixture has.
        let mut definition = builtin::default(PERMISSION_REVIEWER, agent.target.clone()).unwrap();
        definition.builtin = None;
        definition.agent = agent;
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
            asked: Default::default(),
            devices: Default::default(),
            folders: Mutex::default(),
        }));
        let broker = host.services().automations().unwrap();
        Self {
            host,
            registry,
            owner,
            by,
            broker,
        }
    }

    fn firing(&self, id: Uuid) -> crate::automations::Firing {
        self.registry.lock().unwrap().automation_firing(id).unwrap()
    }

    /// Waits until the run is over and its chat let the automation go.
    fn ended(&self, id: Uuid) -> crate::automations::Firing {
        let over = || {
            let firing = self.firing(id);
            !firing.state.is_active() && !firing.release_pending
        };
        eventually(over, "the run never ended");
        self.firing(id)
    }

    /// Stops a run, as soon as it can be.
    fn stop(&self, id: Uuid) {
        let stopped = || end_run(&self.host, self.by.id, id);
        eventually(stopped, "the run couldn't be stopped");
    }

    /// Has a run decide a prompt of this computer's own.
    fn locally(&self) -> crate::automations::Firing {
        let revision = self.by.execution_revision;
        let fired = (self.broker).fire_on_prompts(self.by.id, revision, None, 1, "Prompt P1", None);
        self.ended(fired.unwrap().id)
    }

    /// Takes in what waits on `device` and has a run decide it if it may.
    fn begin(&self, desk: &mut Desk, device: &mut Device) -> Option<Uuid> {
        self.begin_at(desk, device, 0)
    }

    fn begin_at(&self, desk: &mut Desk, device: &mut Device, now: u64) -> Option<Uuid> {
        let mut ask = |request: Request, within: Duration| device.ask(request, within);
        assert!(desk.watch(&mut ask, None, now).is_ok());
        let begun = desk.begin(&self.owner, &self.host, &self.registry, &mut ask, now);
        assert!(begun.is_ok());
        desk.ledger.turn(self.by.id).map(|turn| turn.firing)
    }

    /// A prompt of this computer's own waits, or no longer does.
    fn mine_waits(&self, waits: bool) {
        let mine = waits.then(|| (self.by.id, TerminalId::new(), request("mine")));
        self.owner.work().ledger.observe(mine, [], 0);
    }

    fn follow_run(&self, desk: &mut Desk) {
        self.follow_run_at(desk, 1);
    }

    fn follow_run_at(&self, desk: &mut Desk, now: u64) {
        desk.follow_run(&self.owner, &self.host, &self.registry, now);
    }

    fn recorded(&self) -> Vec<Decision> {
        let registry = self.registry.lock().unwrap();
        registry.prompt_decisions(None, None, 10).unwrap()
    }
}

#[test]
fn a_devices_prompts_wait_for_this_computers_and_share_no_chat_with_them() {
    let name =
        format!("{MODULE}::a_devices_prompts_wait_for_this_computers_and_share_no_chat_with_them");
    if isolated(&name).is_some() {
        return;
    }
    let (host, submit, _) = fixture();
    let _broker = crate::host::automations::start(&host).unwrap();
    let here = Here::new(host, submit);
    let first = here.locally();
    assert_eq!(first.state, FiringState::Succeeded);

    let mut device = Device::asking(&["r1"]);
    let mut desk = Desk::new(DEVICE.into(), here.by.clone());
    here.mine_waits(true);
    let begun = here.begin(&mut desk, &mut device);
    assert_eq!(begun, None, "this computer's own go first");
    here.mine_waits(false);

    let firing = here.begin(&mut desk, &mut device);
    let there = here.ended(firing.expect("nothing else waits"));
    assert_eq!(there.asked_by(), Some(DEVICE));
    assert_ne!(there.agent, first.agent, "it has a chat of its own");
    assert_eq!(
        here.locally().agent,
        first.agent,
        "which is not the one this computer's go on in"
    );

    // The fixture's reply holds no verdict, so it is asked once more.
    let told = |firing: &crate::automations::Firing| {
        let registry = here.registry.lock().unwrap();
        registry.agent_request(firing.run.unwrap()).unwrap().prompt
    };
    const AGAIN: &str = "- Asked again, ";
    assert!(!told(&there).contains(AGAIN));
    here.follow_run(&mut desk);
    assert!(here.recorded().is_empty() && desk.untold.is_empty());
    let second = here.begin(&mut desk, &mut device).expect("it is due");
    let second = told(&here.ended(second));
    assert!(second.contains(AGAIN), "{second}");
    assert!(second.contains(&Unclear::NoRuling.to_string()), "{second}");
    here.follow_run(&mut desk);
    let [decision] = <[_; 1]>::try_from(here.recorded()).unwrap();
    assert_eq!(decision.outcome, Outcome::Failed);
    assert_eq!(decision.device.as_deref(), Some(DEVICE));
    assert!(matches!(desk.untold.pop_front(), Some(Untold::Leave(..))));

    // Past the most runs one device may take, its prompts are the person's.
    desk.runs = Some(std::iter::repeat_n(0, RUN_BUDGET).collect());
    device.waiting = vec![request("r2")];
    assert_eq!(here.begin(&mut desk, &mut device), None);
    let Some(Untold::Leave(prompt, Some(why))) = desk.untold.pop_front() else {
        panic!("it is left for the person");
    };
    assert_eq!((prompt.digest.as_str(), why.as_str()), ("r2", SPENT));
}

#[test]
fn a_devices_run_gives_way_and_one_that_stalled_is_tried_again() {
    let name = format!("{MODULE}::a_devices_run_gives_way_and_one_that_stalled_is_tried_again");
    if isolated(&name).is_some() {
        return;
    }
    let (host, submit, _) = fixture();
    let _broker = crate::host::automations::start(&host).unwrap();
    let here = Here::new(host, submit);
    let mut device = Device::asking(&[HELD]);
    let mut desk = Desk::new(DEVICE.into(), here.by.clone());
    let firing = here.begin(&mut desk, &mut device).unwrap();
    here.follow_run(&mut desk);
    assert!(desk.ledger.turn(here.by.id).is_some(), "nothing else waits");

    // It can't be stopped before its chat is open, so that is tried again.
    here.mine_waits(true);
    let gave_way = || {
        here.follow_run(&mut desk);
        desk.ledger.turn(here.by.id).is_none()
    };
    eventually(gave_way, "it never gave way");
    assert_eq!(here.ended(firing).state, FiringState::Cancelled);
    assert!(here.recorded().is_empty() && desk.untold.is_empty());
    assert_eq!(desk.runs, Some([].into()), "it isn't held against it");
    assert_eq!(here.begin(&mut desk, &mut device), None);
    here.mine_waits(false);

    // What it was to decide waits for the next run, and is no worse for it.
    let firing = here.begin(&mut desk, &mut device).unwrap();
    here.owner.0.devices.stalled(here.by.id, firing);
    here.stop(firing);
    assert_eq!(here.ended(firing).state, FiringState::Cancelled);
    here.follow_run(&mut desk);
    assert!(here.recorded().is_empty() && desk.untold.is_empty());
    assert!(desk.ledger.due(1).is_empty(), "not at once");
    assert!(desk.ledger.due(u64::MAX).contains_key(&here.by.id));

    // One the person stopped is theirs.
    let now = u64::MAX;
    let mut ask = |request: Request, within: Duration| device.ask(request, within);
    let begun = desk.begin(&here.owner, &here.host, &here.registry, &mut ask, now);
    assert!(begun.is_ok());
    let firing = desk.ledger.turn(here.by.id).unwrap().firing;
    here.stop(firing);
    here.ended(firing);
    here.follow_run(&mut desk);
    assert!(matches!(desk.untold.front(), Some(Untold::Leave(..))));
}

#[test]
fn a_devices_run_holds_up_another_device_only_for_its_share() {
    let name = format!("{MODULE}::a_devices_run_holds_up_another_device_only_for_its_share");
    if isolated(&name).is_some() {
        return;
    }
    let (host, submit, _) = fixture();
    let _broker = crate::host::automations::start(&host).unwrap();
    let here = Here::new(host, submit);
    let mut busy = Device::asking(&[HELD]);
    let mut desk = Desk::new(DEVICE.into(), here.by.clone());
    let firing = here.begin(&mut desk, &mut busy).unwrap();
    here.follow_run_at(&mut desk, SHARE_MS);
    assert!(desk.ledger.turn(here.by.id).is_some(), "nothing else waits");

    let mut other = Device::asking(&["r1"]);
    let mut others = Desk::new("workstation".into(), here.by.clone());
    assert_eq!(here.begin_at(&mut others, &mut other, 1), None);
    here.follow_run_at(&mut desk, SHARE_MS - 1);
    assert!(desk.ledger.turn(here.by.id).is_some(), "it has its share");
    let gave_way = || {
        here.follow_run_at(&mut desk, SHARE_MS);
        desk.ledger.turn(here.by.id).is_none()
    };
    eventually(gave_way, "it never gave way");
    assert_eq!(here.ended(firing).state, FiringState::Cancelled);
    assert!(here.recorded().is_empty() && desk.untold.is_empty());

    // Whoever waited longest goes next, though the first has more to decide.
    busy.waiting.push(request("r2"));
    assert_eq!(here.begin_at(&mut desk, &mut busy, SHARE_MS), None);
    let firing = here.begin_at(&mut others, &mut other, SHARE_MS).unwrap();
    here.ended(firing);
    here.follow_run_at(&mut others, SHARE_MS);
    assert!(here.begin_at(&mut desk, &mut busy, SHARE_MS).is_some());
}

#[test]
fn a_prompt_whose_run_always_takes_too_long_is_left_for_the_person() {
    let name = format!("{MODULE}::a_prompt_whose_run_always_takes_too_long_is_left_for_the_person");
    if isolated(&name).is_some() {
        return;
    }
    let (host, submit, _) = fixture();
    let _broker = crate::host::automations::start(&host).unwrap();
    let here = Here::new(host, submit);
    let mut device = Device::asking(&[HELD]);
    let mut desk = Desk::new(DEVICE.into(), here.by.clone());
    let devices = &here.owner.0.devices;
    let mut now = 0;
    for round in 0..4 {
        assert!(desk.untold.is_empty(), "round {round}");
        let firing = here.begin_at(&mut desk, &mut device, now).unwrap();
        devices.is_next(here.by.id, "workstation", now);
        now += SHARE_MS;
        let gave_way = || {
            here.follow_run_at(&mut desk, now);
            desk.ledger.turn(here.by.id).is_none()
        };
        eventually(gave_way, "it never gave way");
        here.ended(firing);
        devices.waits_no_more(here.by.id, "workstation");
        // Longer than any wait between two tries.
        now += BUDGET_WINDOW_MS;
    }
    assert!(matches!(desk.untold.front(), Some(Untold::Leave(_, Some(why))) if why == SLOW));
}

#[test]
fn a_device_that_cannot_start_holds_no_place_before_another() {
    let name = format!("{MODULE}::a_device_that_cannot_start_holds_no_place_before_another");
    if isolated(&name).is_some() {
        return;
    }
    let (host, submit, _) = fixture();
    let _broker = crate::host::automations::start(&host).unwrap();
    let here = Here::new(host, submit);
    let mut device = Device::asking(&["r1"]);
    let mut desk = Desk::new(DEVICE.into(), here.by.clone());
    let mut unread = |request: Request, within: Duration| match request {
        Request::Look { .. } => Ok(Reply::Unread),
        request => device.ask(request, within),
    };
    assert!(desk.watch(&mut unread, None, 0).is_ok());
    let begun = desk.begin(&here.owner, &here.host, &here.registry, &mut unread, 0);
    assert!(begun.is_ok() && desk.ledger.turn(here.by.id).is_none());
    let devices = &here.owner.0.devices;
    assert!(!devices.another_waits(here.by.id, "workstation"));

    // Nor one whose run is refused, as after an edit it hasn't heard of.
    let mut desk = Desk::new(DEVICE.into(), here.by.clone());
    desk.by.execution_revision += 1;
    assert_eq!(here.begin(&mut desk, &mut device), None);
    assert!(desk.ledger.due(0).is_empty(), "it was tried");
    assert!(!devices.another_waits(here.by.id, "workstation"));
}

/// Neither a restart nor another edit of the automation gives a device more.
#[test]
fn the_runs_a_device_took_are_counted_from_the_history() {
    let name = format!("{MODULE}::the_runs_a_device_took_are_counted_from_the_history");
    if isolated(&name).is_some() {
        return;
    }
    let (host, submit, _) = fixture();
    let _broker = crate::host::automations::start(&host).unwrap();
    let here = Here::new(host, submit);
    let mut device = Device::asking(&["r1"]);
    let mut desk = Desk::new(DEVICE.into(), here.by.clone());
    let record = |firing: usize| {
        let by = desk.by(Some(Uuid::from_u128(firing as u128)), None);
        let key = (device.session, "earlier".to_owned());
        let decision = failed(&key, &request("earlier"), UNREAD, by, 1);
        desk.record(&here.registry, decision);
    };
    // Two prompts of one run count once.
    record(1);
    (1..=RUN_BUDGET).for_each(record);
    assert_eq!(here.begin(&mut desk, &mut device), None);
    assert!(matches!(desk.untold.front(), Some(Untold::Leave(_, Some(why))) if why == SPENT));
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
        asked: Default::default(),
        devices: Default::default(),
        folders: Mutex::default(),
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

/// A device as this computer reaches it.
struct There {
    device: Device,
    dials: usize,
    /// Whom it was told may answer, each time.
    told: Vec<Vec<Decider>>,
    /// The choices that ended there.
    ended: Vec<Uuid>,
    /// Whether the connection is lost at the next request.
    lost: bool,
}

/// This computer, following a device linked to it.
struct Linked {
    here: Here,
    there: Arc<Mutex<There>>,
}

impl Linked {
    fn new(host: SharedHost, submit: crate::agent_execution::Submit) -> Self {
        let here = Here::new(host, submit);
        let link = crate::device_trust::Request::SaveLink {
            device: DEVICE.into(),
            peer: Uuid::new_v4(),
            key: crate::device_trust::LinkKey::generate().unwrap(),
            agents_allowed: false,
        };
        let trust = crate::host::device_trust::trust_path().unwrap();
        crate::host::device_trust::process_at(&trust, link).unwrap();
        let there = Arc::new(Mutex::new(There {
            device: Device::asking(&[]),
            dials: 0,
            told: Vec::new(),
            ended: Vec::new(),
            lost: false,
        }));
        let reached = there.clone();
        here.owner.0.devices.state().dial = Some(Arc::new(move |device, proved| {
            assert_eq!(device, DEVICE);
            let there = reached.clone();
            {
                let mut there = there.lock().unwrap();
                there.dials += 1;
                there.lost = false;
            }
            Ok(Box::new(move |request, within| {
                there.lock().unwrap().ask(request, within, proved)
            }))
        }));
        Self { here, there }
    }

    fn there(&self) -> MutexGuard<'_, There> {
        self.there.lock().unwrap()
    }

    /// The person chooses the device for the bot, or no longer does.
    fn choose(&self, chosen: bool) {
        let devices: &[String] = if chosen { &[DEVICE.into()] } else { &[] };
        chosen::choose_prompt_devices(self.here.by.id, false, &[], devices).unwrap();
        self.here.owner.0.devices.changed();
        self.look();
    }

    /// What the thread that answers prompts does at each look.
    fn look(&self) {
        let Here {
            owner, registry, ..
        } = &self.here;
        let answerers = registry.lock().unwrap().prompt_answerers().unwrap();
        owner.0.devices.follow(owner, registry, &answerers);
    }

    /// Looks until `then`, as each change wakes that thread.
    fn until(&self, then: impl Fn(&Self) -> bool, why: &str) {
        let looked = || {
            self.look();
            then(self)
        };
        eventually(looked, why);
    }

    fn standing(&self) -> Standing {
        let devices = chosen::prompt_devices(self.here.by.id).unwrap().devices;
        let [device] = <[_; 1]>::try_from(devices).unwrap();
        device.standing
    }

    fn followed(&self) -> usize {
        self.here.owner.0.devices.state().followers.len()
    }

    fn run(&self) -> Option<Uuid> {
        let registry = self.here.registry.lock().unwrap();
        let answerers = registry.prompt_answerers().unwrap();
        answerers[0].active_firing
    }

    /// The device asks for something a run then works on until stopped.
    fn hold(&self) -> Uuid {
        self.there().device.waiting = vec![request(HELD)];
        self.until(|this| this.run().is_some(), "no run started");
        self.run().unwrap()
    }
}

impl There {
    fn ask(&mut self, request: Request, within: Duration, proved: bool) -> Result<Reply, Failure> {
        if self.lost {
            return Err(Failure::Failed("the connection was lost".into()));
        }
        if let Request::SetAllowed { deciders, .. } = request {
            let ended = |to: &&Decider| self.ended.contains(&to.choice);
            let ended: Vec<Uuid> = deciders
                .iter()
                .filter(ended)
                .map(|to| to.automation)
                .collect();
            if !ended.is_empty() {
                return Ok(Reply::Stopped(ended));
            }
            self.told.push(deciders);
            return Ok(Reply::Set);
        }
        assert!(proved, "only a proved connection is given prompts");
        self.device.ask(request, within)
    }
}

#[test]
fn a_chosen_device_is_told_followed_and_told_again_once_it_isnt() {
    let name = format!("{MODULE}::a_chosen_device_is_told_followed_and_told_again_once_it_isnt");
    if isolated(&name).is_some() {
        return;
    }
    let (host, submit, _) = fixture();
    let _broker = crate::host::automations::start(&host).unwrap();
    let this = Linked::new(host, submit);
    this.look();
    assert_eq!((this.followed(), this.there().dials), (0, 0));

    this.there().device.waiting = vec![request("before")];
    this.choose(true);
    this.until(
        |this| this.standing() == Standing::Allowed && !this.there().device.left.is_empty(),
        "it was never told",
    );
    let told = this.there().told.clone();
    assert_eq!(told.len(), 1);
    assert_eq!(told[0][0].automation, this.here.by.id);
    let left = std::mem::take(&mut this.there().device.left);
    assert_eq!(left, [("before".into(), None)], "it is the person's");

    // Being told is no reason to connect again, nor is another look.
    this.until(|this| this.followed() == 1, "it isn't followed");
    let dials = this.there().dials;
    let firing = this.hold();
    for _ in 0..3 {
        this.look();
    }
    assert_eq!(this.there().dials, dials, "one connection does");

    // A connection lost meanwhile loses neither the run nor the prompt.
    this.there().lost = true;
    this.until(
        |this| {
            this.here.owner.0.devices.reached(DEVICE);
            this.there().dials > dials
        },
        "it didn't connect again",
    );
    assert_eq!(this.run(), Some(firing));
    assert!(this.here.recorded().is_empty());

    this.choose(false);
    this.until(
        |this| this.standing() == Standing::NotChosen && this.followed() == 0,
        "it wasn't told it is chosen no more",
    );
    assert_eq!(this.there().told.last(), Some(&Vec::new()));
    assert_eq!(this.here.ended(firing).state, FiringState::Cancelled);
    let [decision] = <[_; 1]>::try_from(this.here.recorded()).unwrap();
    assert_eq!(decision.device.as_deref(), Some(DEVICE));
    assert!(this.there().device.answers.is_empty());
    this.here.owner.0.devices.close();
}

#[test]
fn a_stop_on_the_device_holds_until_it_is_chosen_again() {
    let name = format!("{MODULE}::a_stop_on_the_device_holds_until_it_is_chosen_again");
    if isolated(&name).is_some() {
        return;
    }
    let (host, submit, _) = fixture();
    let _broker = crate::host::automations::start(&host).unwrap();
    let this = Linked::new(host, submit);
    this.choose(true);
    this.until(|this| this.standing() == Standing::Allowed, "never told");
    let firing = this.hold();
    let choice = this.there().told[0][0].choice;
    {
        let mut there = this.there();
        there.device.allowed = false;
        there.ended.push(choice);
    }
    this.until(
        |this| this.standing() == Standing::Stopped && this.followed() == 0,
        "the stop wasn't taken in",
    );
    assert_eq!(this.here.ended(firing).state, FiringState::Cancelled);
    let dials = this.there().dials;
    this.here.owner.0.devices.changed();
    this.look();
    assert_eq!((this.followed(), this.there().dials), (0, dials));

    // Chosen again it is another choice, which one that ended doesn't hold.
    {
        let mut there = this.there();
        there.device.allowed = true;
        there.device.waiting.clear();
    }
    this.choose(true);
    this.until(|this| this.standing() == Standing::Allowed, "never told");
    let again = this.there().told.last().unwrap()[0].choice;
    assert_ne!(again, choice);
    this.here.owner.0.devices.close();
}

#[test]
fn a_device_that_ended_a_choice_isnt_told_it_again() {
    let name = format!("{MODULE}::a_device_that_ended_a_choice_isnt_told_it_again");
    if isolated(&name).is_some() {
        return;
    }
    let (host, submit, _) = fixture();
    let _broker = crate::host::automations::start(&host).unwrap();
    let this = Linked::new(host, submit);
    this.choose(true);
    this.until(|this| this.standing() == Standing::Allowed, "never told");
    // Stopped there while out of reach, then something else is to be told.
    let choice = this.there().told[0][0].choice;
    this.there().ended.push(choice);
    {
        let registry = this.here.registry.lock().unwrap();
        let mut bots = registry.prompt_deciders().unwrap();
        bots[0].name = "Renamed".into();
        let followed = chosen::followed_devices(&bots).unwrap();
        drop(registry);
        let active = [this.here.by.clone()];
        let mut state = this.here.owner.0.devices.state();
        state.reconcile(&this.here.owner, follows(followed, &active));
    }
    let stopped = || this.standing() == Standing::Stopped;
    eventually(stopped, "the stop wasn't taken in");
    assert_eq!(this.there().told.len(), 1, "it was told nothing more");
    this.until(|this| this.followed() == 0, "still followed");
    this.here.owner.0.devices.close();
}

#[test]
fn a_person_is_told_which_bots_decide_and_which_cannot() {
    use crate::{
        automations::{
            PromptScope, When,
            prompts::devices::{Reply, Request},
        },
        terminal_ipc::named::{PromptDevices, PromptDevicesReply},
    };

    let name = format!("{MODULE}::a_person_is_told_which_bots_decide_and_which_cannot");
    if isolated(&name).is_some() {
        return;
    }
    let (host, submit, _) = fixture();
    let _broker = crate::host::automations::start(&host).unwrap();
    let here = Linked::new(host, submit).here;
    let ask = |request| {
        let reply = crate::host::client::ask_fixture(&here.host, 72, PromptDevices(request));
        reply.map(|PromptDevicesReply(reply)| reply)
    };
    let choose = |automation, every| Request::Choose {
        automation,
        every,
        devices: Vec::new(),
        again: Vec::new(),
    };

    let mut definition = {
        let registry = here.registry.lock().unwrap();
        registry.automation(here.by.id).unwrap().definition
    };
    definition.when = When::PermissionPrompt {
        scope: PromptScope::Project,
    };
    let narrow = crate::host::automations::service::create(&here.host, definition).unwrap();
    let unknown = Uuid::from_u128(9);
    for (request, why) in [
        (
            Request::Read {
                automation: unknown,
            },
            crate::automations::NOT_FOUND,
        ),
        (choose(unknown, false), crate::automations::NOT_FOUND),
        (choose(narrow.id, false), "of every project"),
    ] {
        let error = ask(request).unwrap_err();
        assert!(error.message.contains(why), "{}", error.message);
    }
    // Its form shows them as it is made to answer every project.
    let read = Request::Read {
        automation: narrow.id,
    };
    let Ok(Reply::Devices(devices)) = ask(read) else {
        panic!("its devices weren't read");
    };
    assert_eq!(devices.devices.len(), 1);

    ask(choose(here.by.id, true)).unwrap();
    let linked = || {
        let device = DEVICE.into();
        let Ok(Reply::Linked(linked)) = ask(Request::Linked { device }) else {
            panic!("it wasn't told of the link");
        };
        assert!(linked.confirmed);
        assert_eq!(linked.automations.len(), 1);
        linked.paused
    };
    assert!(!linked());
    let now = super::super::now().unwrap();
    let mut registry = here.registry.lock().unwrap();
    registry
        .set_event_automation_enabled(here.by.id, here.by.revision, false, true, now)
        .unwrap();
    drop(registry);
    assert!(linked());
}
