//! What one agent can reach of a browser that shows the person's pages and
//! other agents' too.

use std::{
    cell::RefCell,
    sync::mpsc::{Receiver, sync_channel},
};

use super::*;

const PERSON_PAGE: &str = "PERSON";
const PERSON_WORKER: &str = "PERSON-WORKER";
const OWN_PAGE: &str = "OWN";
const OWN_FRAME: &str = "OWN-FRAME";
const OTHER_PAGE: &str = "OTHER";

struct World {
    hub: Hub,
    relay: RelayId,
    browser: Receiver<ToWindow>,
    /// The report the window is to be sent next.
    pending: Arc<std::sync::Mutex<Option<Report>>>,
    /// The reports the window was sent, as the calls are read.
    reports: RefCell<Vec<Report>>,
    /// The relay's count of messages waiting, which its writer gives back.
    waiting: Budget,
    own: Lineage,
    other: Lineage,
    own_pane: BrowserId,
    other_pane: BrowserId,
}

struct Agent {
    key: ClientKey,
    inbox: Receiver<Outgoing>,
}

fn info(target: &str, kind: &str, context: &str) -> Value {
    json!({
        "targetId": target, "type": kind, "title": target, "url": "https://example.com/",
        "attached": false, "canAccessOpener": false, "browserContextId": context,
    })
}

impl World {
    /// A browser with the person's page and worker, an agent's page and its
    /// frame, and another agent's page, each agent in a context of its own.
    fn new() -> Self {
        Self::with_relay(1024, Arc::default())
    }

    /// The same browser, its relay's queue holding `capacity` messages and
    /// `ended` set if the hub ends the relay.
    fn with_relay(capacity: usize, ended: Arc<AtomicBool>) -> Self {
        let mut hub = Hub::default();
        let (relay, browser, waiting, pending) = Self::relay(&mut hub, capacity, ended);
        let mut world = Self {
            hub,
            relay,
            browser,
            pending,
            reports: RefCell::default(),
            waiting,
            own: Lineage(TerminalId::new()),
            other: Lineage(TerminalId::new()),
            own_pane: BrowserId::new(),
            other_pane: BrowserId::new(),
        };
        world.show_targets();
        world.set_control(BrowserControl::Agent, BrowserControl::Agent);
        world
    }

    fn relay(
        hub: &mut Hub,
        capacity: usize,
        ended: Arc<AtomicBool>,
    ) -> (
        RelayId,
        Receiver<ToWindow>,
        Budget,
        Arc<std::sync::Mutex<Option<Report>>>,
    ) {
        let (sender, browser) = sync_channel(capacity);
        let waiting = Budget::default();
        let pending = Arc::default();
        let relay = hub.add_relay(RelayLink {
            sender,
            end: Box::new(move || ended.store(true, Ordering::Release)),
            queued: Budget::default(),
            waiting: waiting.clone(),
            report: Arc::clone(&pending),
        });
        (relay, browser, waiting, pending)
    }

    /// The window relays its browser again, as after its socket ended.
    fn relay_again(&mut self) {
        let (relay, browser, waiting, pending) = Self::relay(&mut self.hub, 1024, Arc::default());
        (self.relay, self.browser, self.waiting, self.pending) = (relay, browser, waiting, pending);
        self.show_targets();
    }

    /// The relay's browser reports its targets, and the window which panes
    /// are which.
    fn show_targets(&mut self) {
        let calls = self.calls();
        let methods: Vec<_> = calls
            .iter()
            .map(|call| call["method"].as_str().unwrap())
            .collect();
        assert_eq!(
            methods,
            [
                "Target.setDiscoverTargets",
                "Target.setDiscoverTargets",
                "Browser.getVersion",
                "Browser.setDownloadBehavior"
            ]
        );
        assert_eq!(
            [&calls[0]["params"], &calls[1]["params"]],
            [&json!({"discover": false}), &json!({"discover": true})],
            "a browser that an earlier daemon had discovering lists its targets again"
        );
        assert_eq!(
            calls[3]["params"],
            json!({"behavior": "default", "eventsEnabled": true}),
            "only events are asked of the person's profile"
        );
        let discover = calls[1]["id"].as_i64().unwrap();
        for target in [
            info(PERSON_PAGE, "page", "DEFAULT"),
            info(PERSON_WORKER, "service_worker", "DEFAULT"),
            info(OWN_PAGE, "page", "OWN-CONTEXT"),
            info(OWN_FRAME, "iframe", "OWN-CONTEXT"),
            info(OTHER_PAGE, "page", "OTHER-CONTEXT"),
        ] {
            self.browser_sends(
                json!({"method": "Target.targetCreated", "params": {"targetInfo": target}}),
            );
        }
        self.browser_answers(discover, json!({}));
        for (pane, target) in [(self.own_pane, OWN_PAGE), (self.other_pane, OTHER_PAGE)] {
            self.hub.notice(
                self.relay,
                Notice::Target {
                    browser: pane,
                    target: target.into(),
                },
            );
        }
    }

    fn set_control(&mut self, own: BrowserControl, other: BrowserControl) {
        let owners = [
            BrowserAgent {
                browser: self.own_pane,
                lineage: self.own,
                name: "own".into(),
                control: own,
            },
            BrowserAgent {
                browser: self.other_pane,
                lineage: self.other,
                name: "other".into(),
                control: other,
            },
        ];
        let read_at = self.hub.epoch();
        self.hub.set_owners(&owners, HashMap::new(), &[], read_at);
    }

    fn agent(&mut self, lineage: Lineage) -> Agent {
        self.connect(
            Grant::Lineage {
                lineage,
                session: Some(TerminalId::new()),
                approval: None,
            },
            [lineage].into(),
        )
    }

    fn connect(&mut self, grant: Grant, controls: HashSet<Lineage>) -> Agent {
        let (sender, inbox) = sync_channel(1024);
        let key = self
            .hub
            .add_client(
                grant,
                None,
                controls,
                ClientLink {
                    sender,
                    overflow: Arc::new(AtomicBool::new(false)),
                    wake: Box::new(|| {}),
                    queued: Budget::default(),
                },
            )
            .expect("room for the connection");
        Agent { key, inbox }
    }

    fn browser_sends(&mut self, message: Value) {
        self.hub
            .relay_message(self.relay, message.to_string().as_bytes());
    }

    fn browser_answers(&mut self, id: i64, result: Value) {
        self.browser_sends(json!({"id": id, "result": result}));
    }

    /// What the hub sent the browser since last asked, which the window
    /// has then read.
    fn calls(&self) -> Vec<Value> {
        let calls: Vec<Value> = self
            .browser
            .try_iter()
            .filter_map(|message| match message {
                ToWindow::Cdp(message) => Some(serde_json::from_slice(&message).unwrap()),
                ToWindow::Report => {
                    self.waiting.give(1);
                    if let Some(report) = self.pending.lock().unwrap().take() {
                        self.reports.borrow_mut().push(report);
                    }
                    None
                }
            })
            .collect();
        self.waiting.give(calls.len());
        calls
    }

    fn expect_call(&self, method: &str) -> i64 {
        let call = self
            .calls()
            .into_iter()
            .find(|call| call["method"] == method)
            .unwrap_or_else(|| panic!("the browser was not sent {method}"));
        call["id"].as_i64().unwrap()
    }

    fn send(&mut self, agent: &Agent, message: Value) -> Option<Work> {
        let text = message.to_string();
        let fault = path_fault(&text, None);
        self.hub.client_message(agent.key, &text, fault)
    }

    /// Attaches `agent` to its page, as the browser would answer.
    fn attach(&mut self, agent: &Agent, id: i64, target: &str, session: &str) -> Value {
        self.send(
            agent,
            json!({"id": id, "method": "Target.attachToTarget", "params": {"targetId": target, "flatten": true}}),
        );
        let call = self.expect_call("Target.attachToTarget");
        self.browser_sends(json!({"method": "Target.attachedToTarget", "params": {
            "sessionId": session, "targetInfo": info(target, "page", "OWN-CONTEXT"), "waitingForDebugger": false,
        }}));
        self.browser_answers(call, json!({"sessionId": session}));
        answer(&received(agent), id)
    }

    /// The panes each report since last asked said agents are connected to,
    /// as the window was told when the hub was let go.
    fn reported(&mut self) -> Vec<Vec<BrowserId>> {
        self.hub.report();
        self.calls();
        self.reports
            .take()
            .into_iter()
            .map(|Report::Connected { browsers }| browsers)
            .collect()
    }
}

fn received(agent: &Agent) -> Vec<Value> {
    agent
        .inbox
        .try_iter()
        .map(|message| match message {
            Outgoing::Text(text) => serde_json::from_str(&text).unwrap(),
            Outgoing::Close(reason) => json!({"closed": reason}),
        })
        .collect()
}

fn answer(messages: &[Value], id: i64) -> Value {
    messages
        .iter()
        .find(|message| message["id"] == id)
        .cloned()
        .unwrap_or_else(|| panic!("no answer to {id} in {messages:?}"))
}

fn error_message(answer: &Value) -> &str {
    answer["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("not refused: {answer}"))
}

fn target_ids(answer: &Value) -> Vec<String> {
    let mut ids: Vec<String> = answer["result"]["targetInfos"]
        .as_array()
        .unwrap()
        .iter()
        .map(|info| info["targetId"].as_str().unwrap().to_owned())
        .collect();
    ids.sort();
    ids
}

#[test]
fn an_agent_sees_only_its_own_page_and_its_frames() {
    let mut world = World::new();
    let agent = world.agent(world.own);
    world.send(&agent, json!({"id": 1, "method": "Target.getTargets"}));
    assert_eq!(
        target_ids(&answer(&received(&agent), 1)),
        [OWN_PAGE, OWN_FRAME]
    );
    for (id, target) in [
        (2, PERSON_PAGE),
        (3, OTHER_PAGE),
        (4, PERSON_WORKER),
        (5, "UNKNOWN"),
    ] {
        world.send(
            &agent,
            json!({"id": id, "method": "Target.attachToTarget", "params": {"targetId": target, "flatten": true}}),
        );
        world.send(
            &agent,
            json!({"id": id + 10, "method": "Target.getTargetInfo", "params": {"targetId": target}}),
        );
        world.send(
            &agent,
            json!({"id": id + 20, "method": "Target.closeTarget", "params": {"targetId": target}}),
        );
        let messages = received(&agent);
        for id in [id, id + 10, id + 20] {
            assert_eq!(error_message(&answer(&messages, id)), NO_TARGET, "{target}");
        }
    }
    assert!(
        world.calls().is_empty(),
        "nothing about another's page reached the browser"
    );
}

#[test]
fn discovery_reports_only_what_the_agent_may_see() {
    let mut world = World::new();
    let agent = world.agent(world.own);
    world.send(
        &agent,
        json!({"id": 1, "method": "Target.setDiscoverTargets", "params": {"discover": true}}),
    );
    let mut created: Vec<String> = received(&agent)
        .iter()
        .filter(|message| message["method"] == "Target.targetCreated")
        .map(|message| {
            message["params"]["targetInfo"]["targetId"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    created.sort();
    assert_eq!(created, [OWN_PAGE, OWN_FRAME]);

    // A target the person opens is never reported, nor a change to one.
    world.browser_sends(json!({"method": "Target.targetCreated", "params": {"targetInfo": info("PERSON-2", "page", "DEFAULT")}}));
    world.browser_sends(json!({"method": "Target.targetInfoChanged", "params": {"targetInfo": info(PERSON_PAGE, "page", "DEFAULT")}}));
    assert!(received(&agent).is_empty());

    // A frame in the agent's context, while every page there is its own.
    world.browser_sends(json!({"method": "Target.targetCreated", "params": {"targetInfo": info("OWN-WORKER", "worker", "OWN-CONTEXT")}}));
    let messages = received(&agent);
    assert_eq!(messages.len(), 1);
    assert_eq!(
        messages[0]["params"]["targetInfo"]["targetId"],
        "OWN-WORKER"
    );
}

#[test]
fn the_person_sees_every_agents_page_and_never_their_own() {
    let mut world = World::new();
    let person = world.connect(Grant::Person, HashSet::new());
    world.send(&person, json!({"id": 1, "method": "Target.getTargets"}));
    world.send(&person, json!({"id": 2, "method": "Target.createTarget", "params": {"url": "https://example.com/"}}));
    let messages = received(&person);
    assert_eq!(
        target_ids(&answer(&messages, 1)),
        [OTHER_PAGE, OWN_PAGE, OWN_FRAME]
    );
    assert!(error_message(&answer(&messages, 2)).starts_with("People open pages from the app"));
}

#[test]
fn a_lineage_reaches_the_panes_of_lineages_it_controls() {
    let mut world = World::new();
    let own = world.own;
    let other = world.other;
    let parent = world.connect(
        Grant::Lineage {
            lineage: own,
            session: None,
            approval: None,
        },
        [own, other].into(),
    );
    world.send(&parent, json!({"id": 1, "method": "Target.getTargets"}));
    assert_eq!(
        target_ids(&answer(&received(&parent), 1)),
        [OTHER_PAGE, OWN_PAGE, OWN_FRAME]
    );
}

#[test]
fn commands_reach_the_page_under_the_browsers_ids_and_answer_under_the_agents() {
    let mut world = World::new();
    let agent = world.agent(world.own);
    let attached = world.attach(&agent, 1, OWN_PAGE, "S1");
    assert_eq!(attached["result"]["sessionId"], "S1");

    world.send(
        &agent,
        json!({"id": 7, "sessionId": "S1", "method": "Runtime.evaluate", "params": {"expression": "1+1"}}),
    );
    let call = world.calls().pop().unwrap();
    assert_eq!(call["method"], "Runtime.evaluate");
    assert_eq!(call["sessionId"], "S1");
    assert_eq!(call["params"]["expression"], "1+1");
    let id = call["id"].as_i64().unwrap();
    assert_ne!(id, 7);
    world.browser_sends(
        json!({"id": id, "sessionId": "S1", "result": {"result": {"type": "number", "value": 2}}}),
    );
    world.browser_sends(
        json!({"sessionId": "S1", "method": "Runtime.consoleAPICalled", "params": {}}),
    );
    let messages = received(&agent);
    assert_eq!(answer(&messages, 7)["result"]["result"]["value"], 2);
    assert_eq!(answer(&messages, 7)["sessionId"], "S1");
    assert!(
        messages
            .iter()
            .any(|message| message["method"] == "Runtime.consoleAPICalled")
    );
}

#[test]
fn another_agent_cannot_use_a_session_it_did_not_attach() {
    let mut world = World::new();
    let agent = world.agent(world.own);
    world.attach(&agent, 1, OWN_PAGE, "S1");
    let other = world.agent(world.other);
    world.send(
        &other,
        json!({"id": 2, "sessionId": "S1", "method": "Runtime.evaluate", "params": {"expression": "document.cookie"}}),
    );
    assert_eq!(error_message(&answer(&received(&other), 2)), NO_SESSION);
    world.send(
        &other,
        json!({"id": 3, "method": "Target.detachFromTarget", "params": {"sessionId": "S1"}}),
    );
    assert!(error_message(&answer(&received(&other), 3)).starts_with("No session"));
    assert!(world.calls().is_empty());
    // Nor are the session's events shown to it.
    world.browser_sends(json!({"sessionId": "S1", "method": "Page.loadEventFired", "params": {}}));
    assert!(received(&other).is_empty());
}

#[test]
fn taking_a_page_over_detaches_the_agent_and_says_why() {
    let mut world = World::new();
    let agent = world.agent(world.own);
    world.attach(&agent, 1, OWN_PAGE, "S1");
    world.set_control(BrowserControl::Person, BrowserControl::Agent);

    let calls = world.calls();
    assert!(
        calls
            .iter()
            .any(|call| call["method"] == "Target.detachFromTarget"
                && call["params"]["sessionId"] == "S1"),
        "{calls:?}"
    );
    let messages = received(&agent);
    assert!(
        messages
            .iter()
            .any(|message| message["method"] == "Target.detachedFromTarget"
                && message["params"]["sessionId"] == "S1")
    );

    world.send(
        &agent,
        json!({"id": 2, "sessionId": "S1", "method": "Input.dispatchMouseEvent", "params": {}}),
    );
    world.send(&agent, json!({"id": 3, "method": "Target.attachToTarget", "params": {"targetId": OWN_PAGE, "flatten": true}}));
    let messages = received(&agent);
    assert_eq!(error_message(&answer(&messages, 2)), TAKEN_OVER);
    assert_eq!(error_message(&answer(&messages, 3)), NO_TARGET);
    assert!(world.calls().is_empty(), "no input reached the page");

    // Returned, it can attach again.
    world.set_control(BrowserControl::Agent, BrowserControl::Agent);
    let attached = world.attach(&agent, 4, OWN_PAGE, "S2");
    assert_eq!(attached["result"]["sessionId"], "S2");
}

#[test]
fn an_ended_session_closes_its_connection() {
    let mut world = World::new();
    let agent = world.agent(world.own);
    world
        .hub
        .set_owners(&[], HashMap::new(), &[(agent.key, SESSION_ENDED)], 0);
    assert!(
        received(&agent)
            .iter()
            .any(|message| message.get("closed").is_some())
    );
}

#[test]
fn page_commands_pass_the_policy() {
    let mut world = World::new();
    let agent = world.agent(world.own);
    world.attach(&agent, 1, OWN_PAGE, "S1");
    for (id, method) in [
        (2, "Input.setIgnoreInputEvents"),
        (3, "Browser.close"),
        (4, "Target.createBrowserContext"),
        (5, "Storage.clearDataForOrigin"),
    ] {
        world.send(
            &agent,
            json!({"id": id, "sessionId": "S1", "method": method, "params": {}}),
        );
        assert!(
            error_message(&answer(&received(&agent), id)).len() > 1,
            "{method}"
        );
    }
    world.send(&agent, json!({"id": 6, "sessionId": "S1", "method": "Target.setDiscoverTargets", "params": {"discover": true}}));
    assert_eq!(answer(&received(&agent), 6)["result"], json!({}));
    assert!(world.calls().is_empty());
}

#[test]
fn one_session_at_a_time_sets_a_pages_emulation() {
    let mut world = World::new();
    let agent = world.agent(world.own);
    world.attach(&agent, 1, OWN_PAGE, "S1");
    world.attach(&agent, 2, OWN_PAGE, "S2");
    let resize = |id: i64, session: &str| {
        json!({"id": id, "sessionId": session, "method": "Emulation.setDeviceMetricsOverride",
            "params": {"width": 800, "height": 600, "deviceScaleFactor": 1, "mobile": false}})
    };
    world.send(&agent, resize(3, "S1"));
    assert_eq!(world.calls().len(), 1);
    world.send(&agent, resize(4, "S2"));
    assert!(error_message(&answer(&received(&agent), 4)).starts_with("Another session"));
    assert!(world.calls().is_empty());

    // Once the first detaches, the page's emulation is the second's to set.
    world.browser_sends(json!({"method": "Target.detachedFromTarget", "params": {"sessionId": "S1", "targetId": OWN_PAGE}}));
    world.send(&agent, resize(5, "S2"));
    assert_eq!(world.calls().len(), 1);
}

#[test]
fn a_refused_command_leaves_a_pages_emulation_to_others() {
    let mut world = World::new();
    let agent = world.agent(world.own);
    world.attach(&agent, 1, OWN_PAGE, "S1");
    world.attach(&agent, 2, OWN_PAGE, "S2");
    let resize = |id: i64, session: &str| {
        json!({"id": id, "sessionId": session, "method": "Emulation.setDeviceMetricsOverride",
            "params": {"width": 800, "height": 600, "deviceScaleFactor": 1, "mobile": false}})
    };
    // The window is behind, so the first is never sent.
    assert!(world.waiting.take(RELAY_AGENT_MESSAGES, RELAY_QUEUE));
    world.send(&agent, resize(3, "S1"));
    assert_eq!(error_message(&answer(&received(&agent), 3)), BUSY);
    world.waiting.give(RELAY_AGENT_MESSAGES);

    world.send(&agent, resize(4, "S2"));
    world.expect_call("Emulation.setDeviceMetricsOverride");
}

#[test]
fn a_root_auto_attach_attaches_only_the_agents_pages() {
    let mut world = World::new();
    let agent = world.agent(world.own);
    world.send(
        &agent,
        json!({"id": 1, "method": "Target.setAutoAttach", "params": {"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true}}),
    );
    let attaches: Vec<Value> = world
        .calls()
        .into_iter()
        .filter(|call| call["method"] == "Target.attachToTarget")
        .collect();
    assert_eq!(attaches.len(), 1);
    assert_eq!(attaches[0]["params"]["targetId"], OWN_PAGE);

    world.send(
        &agent,
        json!({"id": 2, "method": "Target.setAutoAttach", "params": {"autoAttach": true, "flatten": false}}),
    );
    assert!(error_message(&answer(&received(&agent), 2)).contains("flatten"));
}

#[test]
fn sessions_a_previous_daemon_left_are_detached_before_any_target_shows() {
    let (sender, browser) = sync_channel(1024);
    let mut hub = Hub::default();
    let relay = hub.add_relay(RelayLink {
        sender,
        end: Box::new(|| {}),
        queued: Budget::default(),
        waiting: Budget::default(),
        report: Arc::default(),
    });
    let calls = |browser: &Receiver<ToWindow>| -> Vec<Value> {
        browser
            .try_iter()
            .filter_map(|message| match message {
                ToWindow::Cdp(message) => Some(serde_json::from_slice(&message).unwrap()),
                ToWindow::Report => None,
            })
            .collect()
    };
    let discover = calls(&browser)[1]["id"].as_i64().unwrap();
    let mut left = info(OWN_PAGE, "page", "OWN-CONTEXT");
    left["attached"] = true.into();
    hub.relay_message(
        relay,
        json!({"method": "Target.targetCreated", "params": {"targetInfo": left}})
            .to_string()
            .as_bytes(),
    );
    hub.relay_message(
        relay,
        json!({"id": discover, "result": {}}).to_string().as_bytes(),
    );
    let lineage = Lineage(TerminalId::new());
    let pane = BrowserId::new();
    hub.notice(
        relay,
        Notice::Target {
            browser: pane,
            target: OWN_PAGE.into(),
        },
    );
    hub.set_owners(
        &[BrowserAgent {
            browser: pane,
            lineage,
            name: "own".into(),
            control: BrowserControl::Agent,
        }],
        HashMap::new(),
        &[],
        0,
    );
    let (agent_sender, inbox) = sync_channel(64);
    let key = hub
        .add_client(
            Grant::Lineage {
                lineage,
                session: None,
                approval: None,
            },
            None,
            [lineage].into(),
            ClientLink {
                sender: agent_sender,
                overflow: Arc::new(AtomicBool::new(false)),
                wake: Box::new(|| {}),
                queued: Budget::default(),
            },
        )
        .expect("room for the connection");
    let agent = Agent { key, inbox };
    let get_targets = |hub: &mut Hub, id: i64| {
        hub.client_message(
            agent.key,
            &json!({"id": id, "method": "Target.getTargets"}).to_string(),
            None,
        );
        target_ids(&answer(&received(&agent), id))
    };
    assert!(get_targets(&mut hub, 1).is_empty());

    // Detached once, then again until none is left.
    let detach = calls(&browser)
        .into_iter()
        .find(|call| call["method"] == "Target.detachFromTarget")
        .unwrap();
    assert_eq!(detach["params"]["targetId"], OWN_PAGE);
    hub.relay_message(
        relay,
        json!({"id": detach["id"], "result": {}})
            .to_string()
            .as_bytes(),
    );
    let again = calls(&browser).pop().unwrap();
    assert_eq!(again["params"]["targetId"], OWN_PAGE);
    assert!(get_targets(&mut hub, 2).is_empty());
    hub.relay_message(
        relay,
        json!({"id": again["id"], "error": {"code": -32602, "message": "No session for given target id found"}})
            .to_string()
            .as_bytes(),
    );
    assert_eq!(get_targets(&mut hub, 3), [OWN_PAGE]);
}

#[test]
fn creating_a_target_opens_a_pane_beside_the_agents_session() {
    let mut world = World::new();
    let session = TerminalId::new();
    let own = world.own;
    let agent = world.connect(
        Grant::Lineage {
            lineage: own,
            session: Some(session),
            approval: None,
        },
        [own].into(),
    );
    let work = world.send(
        &agent,
        json!({"id": 1, "method": "Target.createTarget", "params": {"url": "https://example.com/a"}}),
    );
    assert_eq!(
        work,
        Some(Work::Open {
            client: agent.key,
            id: 1,
            lineage: own,
            session,
            url: "https://example.com/a".parse().unwrap(),
        })
    );
    assert!(world.calls().is_empty(), "no real window opened");
    assert_eq!(
        world.hub.target_of(agent.key, world.own_pane).as_deref(),
        Some(OWN_PAGE)
    );
    assert_eq!(world.hub.target_of(agent.key, world.other_pane), None);
}

/// A mount whose server is gone never answers, so a check made in here would
/// hold up every other agent and the person's Take over.
#[test]
fn the_hub_leaves_the_disk_to_the_connection_that_named_a_path() {
    let mut world = World::new();
    let agent = world.agent(world.own);
    world.attach(&agent, 1, OWN_PAGE, "S1");
    let root = tempfile::tempdir().unwrap();
    let missing = root.path().join("missing");
    for (method, params) in [
        ("DOM.setFileInputFiles", json!({"files": [missing]})),
        (
            "Page.setDownloadBehavior",
            json!({"behavior": "allow", "downloadPath": missing}),
        ),
        (
            "Browser.setDownloadBehavior",
            json!({"behavior": "allow", "downloadPath": missing}),
        ),
    ] {
        let command = json!({"id": 2, "sessionId": "S1", "method": method, "params": params});
        // The connection finds the path missing, and the command is refused.
        world.send(&agent, command.clone());
        assert!(world.calls().is_empty(), "{method}");
        let refused = received(&agent);
        assert!(
            error_message(&answer(&refused, 2)).starts_with(missing.to_str().unwrap()),
            "{method}"
        );
        // Told nothing of the path, the hub doesn't look for itself.
        world
            .hub
            .client_message(agent.key, &command.to_string(), None);
        assert!(!world.calls().is_empty(), "{method}");
        received(&agent);
    }
    world.send(
        &agent,
        json!({"id": 3, "method": "Browser.setDownloadBehavior", "params": {
            "behavior": "allow", "downloadPath": missing,
        }}),
    );
    assert!(error_message(&answer(&received(&agent), 3)).starts_with(missing.to_str().unwrap()));
}

#[test]
fn params_the_hub_cannot_read_are_refused_not_forwarded() {
    let mut world = World::new();
    let agent = world.agent(world.own);
    world.attach(&agent, 1, OWN_PAGE, "S1");
    let deep = format!("{}1{}", "[".repeat(200), "]".repeat(200));
    let message = format!(
        r#"{{"id":2,"sessionId":"S1","method":"DOM.setFileInputFiles","params":{{"backendNodeId":1,"files":["/etc/passwd"],"pad":{deep}}}}}"#
    );
    world.hub.client_message(agent.key, &message, None);
    assert!(world.calls().is_empty());
    assert!(answer(&received(&agent), 2).get("error").is_some());
    // A key given twice reaches the browser once, as the policy read it.
    world.hub.client_message(
        agent.key,
        r#"{"id":3,"sessionId":"S1","method":"Input.dispatchKeyEvent","params":{"type":"keyDown","commands":["copy"],"commands":[]}}"#,
        None,
    );
    let calls = world.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["params"]["commands"], json!([]));
}

#[test]
fn a_lineage_holds_a_bounded_number_of_connections() {
    let mut world = World::new();
    let own = world.own;
    for _ in 0..CONNECTIONS_PER_LINEAGE {
        world.agent(own);
    }
    let (sender, _inbox) = sync_channel(4);
    let refused = world.hub.add_client(
        Grant::Lineage {
            lineage: own,
            session: None,
            approval: None,
        },
        None,
        [own].into(),
        ClientLink {
            sender,
            overflow: Arc::new(AtomicBool::new(false)),
            wake: Box::new(|| {}),
            queued: Budget::default(),
        },
    );
    assert!(refused.is_none());
    // The person's connections aren't bounded by any lineage's.
    world.connect(Grant::Person, HashSet::new());
}

#[test]
fn a_connection_too_far_behind_is_closed() {
    let budget = Budget::default();
    assert!(budget.take(CLIENT_BYTES, CLIENT_BYTES));
    assert!(!budget.take(1, CLIENT_BYTES));
    budget.give(CLIENT_BYTES);
    assert!(budget.take(1, CLIENT_BYTES));
}

#[test]
fn failing_to_read_owners_hides_every_pane() {
    let mut world = World::new();
    let agent = world.agent(world.own);
    world.hub.forget_owners();
    world.send(&agent, json!({"id": 1, "method": "Target.getTargets"}));
    assert!(target_ids(&answer(&received(&agent), 1)).is_empty());
}

/// Events of `method` about `target` among `messages`.
fn events_about(messages: &[Value], method: &str, target: &str) -> usize {
    messages
        .iter()
        .filter(|message| {
            message["method"] == method
                && (message["params"]["targetId"] == target
                    || message["params"]["targetInfo"]["targetId"] == target)
        })
        .count()
}

#[test]
fn a_pages_frames_stay_attached_while_another_page_in_its_context_is_not_the_agents() {
    let mut world = World::new();
    let agent = world.agent(world.own);
    world.browser_sends(json!({"method": "Target.targetCreated", "params": {
        "targetInfo": info("OWN-SW", "service_worker", "OWN-CONTEXT"),
    }}));
    world.attach(&agent, 1, OWN_PAGE, "S1");
    // The page's auto-attach reaches its frame and the context's worker.
    for (child, target, kind) in [
        ("F1", OWN_FRAME, "iframe"),
        ("W1", "OWN-SW", "service_worker"),
    ] {
        world.browser_sends(json!({"sessionId": "S1", "method": "Target.attachedToTarget", "params": {
            "sessionId": child, "targetInfo": info(target, kind, "OWN-CONTEXT"), "waitingForDebugger": false,
        }}));
    }
    received(&agent);

    // A page opens in the agent's context that no pane is yet, as
    // Target.createTarget's does before the window names it.
    world.browser_sends(json!({"method": "Target.targetCreated", "params": {
        "targetInfo": info("OPENING", "page", "OWN-CONTEXT"),
    }}));
    let detached: Vec<Value> = world
        .calls()
        .into_iter()
        .filter(|call| call["method"] == "Target.detachFromTarget")
        .map(|call| call["params"]["sessionId"].clone())
        .collect();
    assert_eq!(detached, ["W1"], "only the context's worker is detached");
    let messages = received(&agent);
    assert!(
        messages
            .iter()
            .any(|message| message["method"] == "Target.detachedFromTarget"
                && message["params"]["sessionId"] == "W1")
    );
    assert!(
        !messages
            .iter()
            .any(|message| message["params"]["sessionId"] == "F1")
    );

    // The frame's session still reaches the browser.
    world.send(
        &agent,
        json!({"id": 2, "sessionId": "F1", "method": "Runtime.evaluate", "params": {"expression": "1"}}),
    );
    let calls = world.calls();
    assert!(
        calls
            .iter()
            .any(|call| call["method"] == "Runtime.evaluate" && call["sessionId"] == "F1"),
        "{calls:?}"
    );
}

#[test]
fn a_relay_that_ends_takes_its_targets_and_a_new_one_shows_them_once() {
    let mut world = World::new();
    let agent = world.agent(world.own);
    world.send(
        &agent,
        json!({"id": 1, "method": "Target.setDiscoverTargets", "params": {"discover": true}}),
    );
    world.attach(&agent, 2, OWN_PAGE, "S1");
    received(&agent);

    world.hub.remove_relay(world.relay);
    let messages = received(&agent);
    for target in [OWN_PAGE, OWN_FRAME] {
        assert_eq!(
            events_about(&messages, "Target.targetDestroyed", target),
            1,
            "{target}: {messages:?}"
        );
    }
    assert!(
        messages
            .iter()
            .any(|message| message["method"] == "Target.detachedFromTarget"
                && message["params"]["sessionId"] == "S1")
    );

    world.relay_again();
    let messages = received(&agent);
    for target in [OWN_PAGE, OWN_FRAME] {
        assert_eq!(
            events_about(&messages, "Target.targetCreated", target),
            1,
            "{target}: {messages:?}"
        );
    }
    // The ended relay's session is gone, without a reason that would
    // suggest the person took the page.
    world.send(
        &agent,
        json!({"id": 3, "sessionId": "S1", "method": "Runtime.evaluate", "params": {}}),
    );
    assert_eq!(error_message(&answer(&received(&agent), 3)), NO_SESSION);
    let attached = world.attach(&agent, 4, OWN_PAGE, "S2");
    assert_eq!(attached["result"]["sessionId"], "S2");
}

#[test]
fn a_command_too_large_for_the_relay_is_refused_and_the_relay_goes_on() {
    let mut world = World::new();
    let own = world.own;
    let agent = world.agent(own);
    world.attach(&agent, 1, OWN_PAGE, "S1");
    world.calls();
    world.send(
        &agent,
        json!({"id": 2, "sessionId": "S1", "method": "Runtime.evaluate", "params": {
            "expression": "x".repeat(devtools::MAX_FRAME),
        }}),
    );
    assert_eq!(error_message(&answer(&received(&agent), 2)), TOO_LARGE);
    assert!(world.calls().is_empty(), "the window is sent none of it");
    world.send(
        &agent,
        json!({"id": 3, "sessionId": "S1", "method": "Runtime.evaluate", "params": {}}),
    );
    world.expect_call("Runtime.evaluate");
}

#[test]
fn agents_filling_the_relay_are_refused_and_the_relay_keeps_room_for_the_hub() {
    let ended = Arc::new(AtomicBool::new(false));
    let mut world = World::with_relay(RELAY_QUEUE, ended.clone());
    // Four lineages that each control the agent's own.
    let own = world.own;
    let agents: Vec<Agent> = (0..4)
        .map(|_| {
            world.connect(
                Grant::Lineage {
                    lineage: Lineage(TerminalId::new()),
                    session: Some(TerminalId::new()),
                    approval: None,
                },
                [own].into(),
            )
        })
        .collect();
    for (index, agent) in agents.iter().enumerate() {
        world.attach(agent, 1, OWN_PAGE, &format!("S{index}"));
    }
    // The window reads nothing more while three lineages fill their share.
    let mut id = 10;
    for (index, agent) in agents[..3].iter().enumerate() {
        for _ in 0..CALLS_PER_LINEAGE {
            id += 1;
            world.send(
                agent,
                json!({"id": id, "sessionId": format!("S{index}"), "method": "Runtime.evaluate", "params": {}}),
            );
        }
    }
    world.send(
        &agents[3],
        json!({"id": 1, "sessionId": "S3", "method": "Runtime.evaluate", "params": {}}),
    );
    assert_eq!(
        error_message(&answer(&received(&agents[3]), 1)),
        "The browser is not keeping up"
    );
    assert!(!ended.load(Ordering::Acquire), "the relay goes on");

    // The person takes the page over: the hub's detaches still reach it.
    world.set_control(BrowserControl::Person, BrowserControl::Agent);
    let detached = world
        .calls()
        .into_iter()
        .filter(|call| call["method"] == "Target.detachFromTarget")
        .count();
    assert_eq!(detached, agents.len());
    assert!(!ended.load(Ordering::Acquire));
}

#[test]
fn a_take_over_detaches_agents_whose_commands_fill_the_relays_bytes() {
    let ended = Arc::new(AtomicBool::new(false));
    let mut world = World::with_relay(1024, ended.clone());
    let agent = world.agent(world.own);
    world.attach(&agent, 1, OWN_PAGE, "S1");
    let queued = world.hub.relays[&world.relay].link.queued.clone();
    let fill = |limit: usize| {
        let held = queued.0.load(Ordering::Acquire);
        assert!(queued.take(limit - held, limit));
    };
    fill(RELAY_BYTES);
    world.send(
        &agent,
        json!({"id": 2, "sessionId": "S1", "method": "Runtime.evaluate", "params": {}}),
    );
    assert_eq!(error_message(&answer(&received(&agent), 2)), BUSY);

    world.hub.taken_over(world.own_pane);
    world.expect_call("Target.detachFromTarget");
    assert!(!ended.load(Ordering::Acquire), "the relay goes on");

    // A window that reads not even those loses its relay, which ends its
    // sessions too.
    fill(RELAY_BYTES + RELAY_RESERVE);
    let relay = world.hub.relays.get_mut(&world.relay).unwrap();
    assert!(!relay.call_value(Call::Ignored, "Browser.getVersion", json!({}), None));
    assert!(ended.load(Ordering::Acquire));
}

#[test]
fn a_take_over_detaches_at_once_even_if_the_pane_is_returned_before_a_reconcile() {
    let mut world = World::new();
    let agent = world.agent(world.own);
    world.attach(&agent, 1, OWN_PAGE, "S1");
    world.hub.taken_over(world.own_pane);
    assert!(
        world
            .calls()
            .iter()
            .any(|call| call["method"] == "Target.detachFromTarget"
                && call["params"]["sessionId"] == "S1")
    );
    world.send(
        &agent,
        json!({"id": 2, "sessionId": "S1", "method": "Runtime.evaluate", "params": {}}),
    );
    assert_eq!(error_message(&answer(&received(&agent), 2)), TAKEN_OVER);
    // The reconcile that follows reads the pane already returned.
    world.set_control(BrowserControl::Agent, BrowserControl::Agent);
    let attached = world.attach(&agent, 3, OWN_PAGE, "S2");
    assert_eq!(attached["result"]["sessionId"], "S2");
}

#[test]
fn a_lineage_waiting_on_the_browser_is_held_back_until_its_calls_land() {
    let mut world = World::new();
    let agent = world.agent(world.own);
    let sibling = world.agent(world.own);
    world.attach(&agent, 1, OWN_PAGE, "S1");
    let other = world.agent(world.other);
    world.attach(&other, 1, OTHER_PAGE, "S9");
    for id in 0..CALLS_PER_LINEAGE as i64 {
        world.send(
            &agent,
            json!({"id": 10 + id, "sessionId": "S1", "method": "Runtime.evaluate", "params": {}}),
        );
        world.calls();
    }
    // The lineage's other connection shares its allowance; another
    // lineage has its own.
    world.send(
        &sibling,
        json!({"id": 2, "method": "Target.getTargets", "params": {}}),
    );
    assert_eq!(
        error_message(&answer(&received(&sibling), 2)),
        "Too many commands are waiting for the browser"
    );
    world.send(
        &other,
        json!({"id": 2, "sessionId": "S9", "method": "Runtime.evaluate", "params": {}}),
    );
    world.expect_call("Runtime.evaluate");

    // Taking the page over ends the session its calls were on: answers
    // that may never come no longer count against the lineage.
    world.hub.taken_over(world.own_pane);
    world.calls();
    world.set_control(BrowserControl::Agent, BrowserControl::Agent);
    world.attach(&agent, 3, OWN_PAGE, "S2");
    world.send(
        &agent,
        json!({"id": 4, "sessionId": "S2", "method": "Runtime.evaluate", "params": {}}),
    );
    world.expect_call("Runtime.evaluate");
}

#[test]
fn a_reconcile_that_read_the_model_before_a_take_over_does_not_undo_it() {
    let mut world = World::new();
    let agent = world.agent(world.own);
    let read_before = world.hub.epoch();
    world.hub.taken_over(world.own_pane);
    world.calls();
    let owners = [BrowserAgent {
        browser: world.own_pane,
        lineage: world.own,
        name: "own".into(),
        control: BrowserControl::Agent,
    }];
    world
        .hub
        .set_owners(&owners, HashMap::new(), &[], read_before);
    world.send(
        &agent,
        json!({"id": 1, "method": "Target.attachToTarget", "params": {"targetId": OWN_PAGE, "flatten": true}}),
    );
    assert_eq!(error_message(&answer(&received(&agent), 1)), NO_TARGET);
    // A read begun after the take-over sees the pane as the model has it.
    let read_after = world.hub.epoch();
    world
        .hub
        .set_owners(&owners, HashMap::new(), &[], read_after);
    let attached = world.attach(&agent, 2, OWN_PAGE, "S1");
    assert_eq!(attached["result"]["sessionId"], "S1");
}

#[test]
fn a_lineage_attaches_a_bounded_number_of_sessions() {
    let mut world = World::new();
    let agent = world.agent(world.own);
    let sibling = world.agent(world.own);
    for index in 0..SESSIONS_PER_LINEAGE {
        world.attach(&agent, index as i64, OWN_PAGE, &format!("S{index}"));
    }
    world.send(
        &sibling,
        json!({"id": 1, "method": "Target.attachToTarget", "params": {"targetId": OWN_PAGE, "flatten": true}}),
    );
    assert!(error_message(&answer(&received(&sibling), 1)).starts_with("Too many sessions"));
    // Detaching one makes room again.
    world.send(
        &agent,
        json!({"id": 9999, "method": "Target.detachFromTarget", "params": {"sessionId": "S0"}}),
    );
    let detach = world.expect_call("Target.detachFromTarget");
    world.browser_sends(json!({"method": "Target.detachedFromTarget", "params": {"sessionId": "S0", "targetId": OWN_PAGE}}));
    world.browser_answers(detach, json!({}));
    let attached = world.attach(&sibling, 2, OWN_PAGE, "T1");
    assert_eq!(attached["result"]["sessionId"], "T1");
}

#[test]
fn a_take_over_leaves_the_agent_nothing_that_could_see_what_the_person_does() {
    let mut world = World::new();
    let agent = world.agent(world.own);
    // The same agent's second connection, as another of its tools opens.
    let second = world.agent(world.own);
    world.browser_sends(json!({"method": "Target.targetCreated", "params": {
        "targetInfo": info("OWN-SW", "service_worker", "OWN-CONTEXT"),
    }}));
    world.attach(&agent, 1, OWN_PAGE, "S1");
    world.attach(&second, 1, OWN_PAGE, "S2");
    for (child, target, kind) in [
        ("F1", OWN_FRAME, "iframe"),
        ("W1", "OWN-SW", "service_worker"),
    ] {
        world.browser_sends(json!({"sessionId": "S1", "method": "Target.attachedToTarget", "params": {
            "sessionId": child, "targetInfo": info(target, kind, "OWN-CONTEXT"), "waitingForDebugger": false,
        }}));
    }
    // Waiting, as an agent could, for what the person will paste.
    world.send(
        &agent,
        json!({"id": 2, "sessionId": "S1", "method": "Runtime.evaluate", "params": {
            "expression": "new Promise(done => addEventListener('paste', event => done(event.clipboardData.getData('text'))))",
            "awaitPromise": true,
        }}),
    );
    let waiting = world.expect_call("Runtime.evaluate");
    received(&agent);
    received(&second);

    world.hub.taken_over(world.own_pane);
    let detached: HashSet<String> = world
        .calls()
        .into_iter()
        .filter(|call| call["method"] == "Target.detachFromTarget")
        .map(|call| call["params"]["sessionId"].as_str().unwrap().to_owned())
        .collect();
    // The browser ends the sessions attached through the page's with it.
    // The hub may also end the worker's itself, when it reaches the worker
    // before the page. It forgets them all at once, as the rest shows.
    assert!(
        detached.contains("S1")
            && detached.contains("S2")
            && detached.is_subset(&HashSet::from(["S1", "S2", "W1"].map(str::to_owned))),
        "{detached:?}"
    );
    received(&agent);
    received(&second);

    // The person pastes. The browser answers what was waiting, and the
    // page's frame and worker still report what happens in them.
    world.browser_answers(
        waiting,
        json!({"result": {"type": "string", "value": "PASTED-SECRET"}}),
    );
    for session in ["S1", "S2", "F1", "W1"] {
        world.browser_sends(
            json!({"sessionId": session, "method": "Runtime.consoleAPICalled", "params": {
                "type": "log", "args": [{"type": "string", "value": "PASTED-SECRET"}],
            }}),
        );
    }
    world.browser_sends(json!({"sessionId": "S1", "method": "Input.dragIntercepted", "params": {
        "data": {"items": [{"mimeType": "text/plain", "data": "PASTED-SECRET"}], "dragOperationsMask": 1},
    }}));
    for connection in [&agent, &second] {
        let messages = received(connection);
        assert!(
            !messages
                .iter()
                .any(|message| message.to_string().contains("PASTED-SECRET")),
            "{messages:?}"
        );
    }

    // Nothing reaches the page, its frame or its worker any more.
    for (id, session) in [(3, "S1"), (4, "F1"), (5, "W1")] {
        world.send(
            &agent,
            json!({"id": id, "sessionId": session, "method": "Runtime.evaluate", "params": {"expression": "1"}}),
        );
    }
    let messages = received(&agent);
    for id in 3..=5 {
        assert!(answer(&messages, id).get("error").is_some(), "{messages:?}");
    }
    assert!(
        !world
            .calls()
            .iter()
            .any(|call| call["method"] == "Runtime.evaluate"),
        "no command reaches the browser"
    );
    for (id, target) in [(6, OWN_PAGE), (7, OWN_FRAME), (8, "OWN-SW")] {
        world.send(
            &agent,
            json!({"id": id, "method": "Target.attachToTarget", "params": {"targetId": target, "flatten": true}}),
        );
        assert_eq!(
            error_message(&answer(&received(&agent), id)),
            NO_TARGET,
            "{target}"
        );
    }
    world.send(&agent, json!({"id": 9, "method": "Target.getTargets"}));
    assert!(target_ids(&answer(&received(&agent), 9)).is_empty());
    world.send(
        &second,
        json!({"id": 2, "sessionId": "S2", "method": "Runtime.evaluate", "params": {"expression": "1"}}),
    );
    world.send(
        &second,
        json!({"id": 3, "method": "Target.attachToTarget", "params": {"targetId": OWN_PAGE, "flatten": true}}),
    );
    let messages = received(&second);
    assert!(answer(&messages, 2).get("error").is_some(), "{messages:?}");
    assert_eq!(error_message(&answer(&messages, 3)), NO_TARGET);
    assert!(
        !world
            .calls()
            .iter()
            .any(|call| call["method"] == "Runtime.evaluate"),
        "the second connection reaches nothing either"
    );
}

#[test]
fn a_window_that_asks_is_told_which_panes_agents_are_connected_to() {
    let mut world = World::new();
    let agent = world.agent(world.own);
    world.attach(&agent, 1, OWN_PAGE, "S1");
    assert!(
        world.reported().is_empty(),
        "a window that never asked is sent no report it can't read"
    );

    world.hub.notice(world.relay, Notice::Reports);
    let own = world.own_pane;
    assert_eq!(
        world.reported(),
        [vec![own]],
        "its connected pane, once asked"
    );
    assert!(
        world.reported().is_empty(),
        "nothing again until it changes"
    );

    let second = world.agent(world.own);
    world.attach(&second, 1, OWN_PAGE, "S2");
    assert!(
        world.reported().is_empty(),
        "a second session on the same pane changes nothing"
    );
    world.hub.remove_client(second.key);
    assert!(world.reported().is_empty(), "nor its leaving");

    world.send(
        &agent,
        json!({"id": 2, "method": "Target.detachFromTarget", "params": {"sessionId": "S1"}}),
    );
    world.browser_sends(json!({"method": "Target.detachedFromTarget", "params": {
        "sessionId": "S1", "targetId": OWN_PAGE,
    }}));
    assert_eq!(world.reported(), [vec![]], "the last session detaching");

    world.attach(&agent, 3, OWN_PAGE, "S3");
    assert_eq!(world.reported(), [vec![own]]);
    world.hub.taken_over(own);
    assert_eq!(
        world.reported(),
        [vec![]],
        "the person taking the page over"
    );

    let person = world.connect(Grant::Person, HashSet::new());
    world.attach(&person, 1, OTHER_PAGE, "S4");
    assert!(
        world.reported().is_empty(),
        "the person's own connection is no agent"
    );
}

#[test]
fn a_window_behind_is_sent_one_report_the_latest_and_a_full_queue_waits() {
    let ended = Arc::new(AtomicBool::new(false));
    let mut world = World::with_relay(1024, ended.clone());
    world.hub.notice(world.relay, Notice::Reports);
    assert!(
        world.reported().is_empty(),
        "a window starts with no agent connected"
    );
    let agent = world.agent(world.own);
    world.attach(&agent, 1, OWN_PAGE, "S1");
    world.hub.report();
    // The window reads nothing meanwhile, and the agent lets go.
    world.browser_sends(json!({"method": "Target.detachedFromTarget", "params": {
        "sessionId": "S1", "targetId": OWN_PAGE,
    }}));
    world.hub.report();
    assert_eq!(
        world.reported(),
        [Vec::<BrowserId>::new()],
        "one report waited, replaced by the latest"
    );

    world.attach(&agent, 2, OWN_PAGE, "S2");
    // The window's queue is full of the hub's own messages.
    let mut held = 0;
    while world.waiting.take(1, RELAY_QUEUE) {
        held += 1;
    }
    world.hub.report();
    assert!(world.reported().is_empty(), "no room, so no report yet");
    assert!(!ended.load(Ordering::Acquire), "and the relay goes on");
    world.waiting.give(held);
    assert_eq!(
        world.reported(),
        [vec![world.own_pane]],
        "sent once there is room"
    );
}

#[test]
fn downloads_are_reported_only_to_who_sees_their_page() {
    let mut world = World::new();
    let agent = world.agent(world.own);
    let other = world.agent(world.other);
    for (id, client) in [(1, &agent), (1, &other)] {
        world.send(
            client,
            json!({"id": id, "method": "Browser.setDownloadBehavior", "params": {"behavior": "default", "eventsEnabled": true}}),
        );
        assert_eq!(answer(&received(client), id)["result"], json!({}));
    }
    world.attach(&agent, 2, OWN_PAGE, "S1");
    let saved = "/home/person/Downloads/cagents/report.pdf";
    // The window's root events, for the agent's page and the person's.
    for (guid, frame) in [("G-OWN", OWN_PAGE), ("G-PERSON", PERSON_PAGE)] {
        world.browser_sends(json!({"method": "Browser.downloadWillBegin", "params": {
            "frameId": frame, "guid": guid, "url": "https://example.com/report.pdf", "suggestedFilename": "report.pdf",
        }}));
        world.browser_sends(json!({"method": "Browser.downloadProgress", "params": {
            "guid": guid, "totalBytes": 3, "receivedBytes": 3, "state": "completed", "filePath": saved,
        }}));
    }
    // A frame's download, known by its page's own event.
    world.browser_sends(json!({"sessionId": "S1", "method": "Page.downloadWillBegin", "params": {
        "frameId": "FRAME-IN-PAGE", "guid": "G-FRAME", "url": "https://example.com/a.zip", "suggestedFilename": "a.zip",
    }}));
    world.browser_sends(json!({"method": "Browser.downloadWillBegin", "params": {
        "frameId": "FRAME-IN-PAGE", "guid": "G-FRAME", "url": "https://example.com/a.zip", "suggestedFilename": "a.zip",
    }}));
    let messages = received(&agent);
    let downloads: Vec<(&str, &str)> = messages
        .iter()
        .filter(|message| {
            message["method"]
                .as_str()
                .is_some_and(|m| m.starts_with("Browser."))
        })
        .map(|message| {
            assert!(message.get("sessionId").is_none(), "{message}");
            (
                message["method"].as_str().unwrap(),
                message["params"]["guid"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        downloads,
        [
            ("Browser.downloadWillBegin", "G-OWN"),
            ("Browser.downloadProgress", "G-OWN"),
            ("Browser.downloadWillBegin", "G-FRAME"),
        ]
    );
    let progress = messages
        .iter()
        .find(|message| message["method"] == "Browser.downloadProgress")
        .unwrap();
    assert_eq!(progress["params"]["filePath"], saved);
    assert!(
        received(&other).is_empty(),
        "another agent hears nothing of downloads in pages it can't see"
    );
}

#[test]
fn a_download_setting_from_the_browser_session_reaches_each_page_attached() {
    let mut world = World::new();
    let agent = world.agent(world.own);
    world.attach(&agent, 1, OWN_PAGE, "S1");
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().to_str().unwrap();
    // Another's context is no more found than in the browser.
    world.send(
        &agent,
        json!({"id": 2, "method": "Browser.setDownloadBehavior", "params": {
            "behavior": "allow", "downloadPath": path, "browserContextId": "OTHER-CONTEXT",
        }}),
    );
    assert!(error_message(&answer(&received(&agent), 2)).contains("OTHER-CONTEXT"));
    assert!(world.calls().is_empty());
    world.send(
        &agent,
        json!({"id": 3, "method": "Browser.setDownloadBehavior", "params": {
            "behavior": "allow", "downloadPath": path, "browserContextId": "OWN-CONTEXT",
        }}),
    );
    assert_eq!(answer(&received(&agent), 3)["result"], json!({}));
    let calls = world.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["method"], "Page.setDownloadBehavior");
    assert_eq!(calls[0]["sessionId"], "S1");
    assert_eq!(
        calls[0]["params"],
        json!({"behavior": "allow", "downloadPath": path})
    );
    // Chromium forgets it with the session: a page attached later is given
    // it too.
    world.attach(&agent, 4, OWN_PAGE, "S2");
    let call = world
        .calls()
        .into_iter()
        .find(|call| call["method"] == "Page.setDownloadBehavior")
        .expect("the setting reached the new session");
    assert_eq!(call["sessionId"], "S2");
    // Going back to the default is sent, then nothing more.
    world.send(
        &agent,
        json!({"id": 5, "method": "Browser.setDownloadBehavior", "params": {"behavior": "default"}}),
    );
    received(&agent);
    let calls = world.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(
        calls
            .iter()
            .all(|call| call["params"] == json!({"behavior": "default"}))
    );
    world.attach(&agent, 6, OWN_PAGE, "S3");
    assert!(
        world
            .calls()
            .iter()
            .all(|call| call["method"] != "Page.setDownloadBehavior")
    );
}

#[test]
fn a_page_sessions_download_setting_is_the_pages_own() {
    let mut world = World::new();
    let agent = world.agent(world.own);
    world.attach(&agent, 1, OWN_PAGE, "S1");
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().to_str().unwrap();
    world.send(
        &agent,
        json!({"id": 2, "sessionId": "S1", "method": "Browser.setDownloadBehavior", "params": {
            "behavior": "allow", "downloadPath": path, "eventsEnabled": true,
        }}),
    );
    // Sent as the page's setting, never as the browser's, which would set
    // the person's profile.
    let calls = world.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["method"], "Page.setDownloadBehavior");
    assert_eq!(calls[0]["sessionId"], "S1");
    assert_eq!(
        calls[0]["params"],
        json!({"behavior": "allow", "downloadPath": path})
    );
    let call = calls[0]["id"].as_i64().unwrap();
    world.browser_sends(json!({"id": call, "sessionId": "S1", "result": {}}));
    let answered = answer(&received(&agent), 2);
    assert_eq!(answered["sessionId"], "S1");
    assert_eq!(answered["result"], json!({}));
    // Its events come on that session.
    world.browser_sends(json!({"method": "Browser.downloadWillBegin", "params": {
        "frameId": OWN_PAGE, "guid": "G", "url": "https://example.com/a", "suggestedFilename": "a",
    }}));
    let messages = received(&agent);
    let began = messages
        .iter()
        .find(|message| message["method"] == "Browser.downloadWillBegin")
        .expect("the event");
    assert_eq!(began["sessionId"], "S1");
    // A context other than the page's is refused.
    world.send(
        &agent,
        json!({"id": 3, "sessionId": "S1", "method": "Browser.setDownloadBehavior", "params": {
            "behavior": "deny", "browserContextId": "DEFAULT",
        }}),
    );
    assert!(error_message(&answer(&received(&agent), 3)).contains("DEFAULT"));
    assert!(world.calls().is_empty());
}

#[test]
fn a_download_is_reported_to_who_saw_it_begin_until_it_ends() {
    let mut world = World::new();
    let agent = world.agent(world.own);
    world.send(
        &agent,
        json!({"id": 1, "method": "Browser.setDownloadBehavior", "params": {"behavior": "default", "eventsEnabled": true}}),
    );
    received(&agent);
    let begin = |guid: &str| {
        json!({"method": "Browser.downloadWillBegin", "params": {
            "frameId": OWN_PAGE, "guid": guid, "url": "https://example.com/a", "suggestedFilename": "a",
        }})
    };
    let done = |guid: &str| {
        json!({"method": "Browser.downloadProgress", "params": {
            "guid": guid, "totalBytes": 1, "receivedBytes": 1, "state": "completed", "filePath": "/saved/a",
        }})
    };
    let guids = |messages: Vec<Value>| -> Vec<String> {
        messages
            .iter()
            .filter(|message| {
                message["method"]
                    .as_str()
                    .is_some_and(|m| m.starts_with("Browser.download"))
            })
            .map(|message| message["params"]["guid"].as_str().unwrap().to_owned())
            .collect()
    };
    // Closing the page doesn't keep the agent from hearing where its
    // download was saved.
    world.browser_sends(begin("CLOSED"));
    world.browser_sends(
        json!({"method": "Target.targetDestroyed", "params": {"targetId": OWN_PAGE}}),
    );
    world.browser_sends(done("CLOSED"));
    assert_eq!(guids(received(&agent)), ["CLOSED", "CLOSED"]);

    // What the person downloads in a page they took over is theirs.
    let mut world = World::new();
    let agent = world.agent(world.own);
    world.send(
        &agent,
        json!({"id": 1, "method": "Browser.setDownloadBehavior", "params": {"behavior": "default", "eventsEnabled": true}}),
    );
    received(&agent);
    world.hub.taken_over(world.own_pane);
    world.browser_sends(begin("PERSON'S"));
    world.set_control(BrowserControl::Agent, BrowserControl::Agent);
    world.browser_sends(done("PERSON'S"));
    assert!(guids(received(&agent)).is_empty());
}

#[test]
fn download_settings_for_one_context_leave_anothers_alone() {
    let mut world = World::new();
    let person = world.connect(Grant::Person, HashSet::new());
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().to_str().unwrap();
    world.send(
        &person,
        json!({"id": 1, "method": "Browser.setDownloadBehavior", "params": {
            "behavior": "allow", "downloadPath": path, "browserContextId": "OWN-CONTEXT",
        }}),
    );
    world.send(
        &person,
        json!({"id": 2, "method": "Browser.setDownloadBehavior", "params": {
            "behavior": "default", "browserContextId": "OTHER-CONTEXT",
        }}),
    );
    let messages = received(&person);
    for id in [1, 2] {
        assert_eq!(answer(&messages, id)["result"], json!({}));
    }
    world.attach(&person, 3, OWN_PAGE, "S1");
    let call = world
        .calls()
        .into_iter()
        .find(|call| call["method"] == "Page.setDownloadBehavior")
        .expect("the own context's setting held");
    assert_eq!(
        call["params"],
        json!({"behavior": "allow", "downloadPath": path})
    );
    // The page's own setting outlasts a setting for another context, as
    // Playwright makes one for each context it creates.
    world.send(
        &person,
        json!({"id": 4, "sessionId": "S1", "method": "Browser.setDownloadBehavior", "params": {
            "behavior": "deny",
        }}),
    );
    world.calls();
    world.send(
        &person,
        json!({"id": 5, "method": "Browser.setDownloadBehavior", "params": {
            "behavior": "allow", "downloadPath": path, "browserContextId": "OTHER-CONTEXT",
        }}),
    );
    assert_eq!(answer(&received(&person), 5)["result"], json!({}));
    assert!(world.calls().is_empty());
    // Clearing its own context's setting tells it to fall back.
    world.send(
        &person,
        json!({"id": 6, "method": "Browser.setDownloadBehavior", "params": {
            "behavior": "default", "browserContextId": "OWN-CONTEXT",
        }}),
    );
    let calls = world.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["sessionId"], "S1");
    assert_eq!(calls[0]["params"], json!({"behavior": "default"}));
}
