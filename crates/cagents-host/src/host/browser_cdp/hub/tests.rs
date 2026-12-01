//! What one agent can reach of a browser that shows the person's pages and
//! other agents' too.

use std::sync::mpsc::{Receiver, sync_channel};

use super::*;

const PERSON_PAGE: &str = "PERSON";
const PERSON_WORKER: &str = "PERSON-WORKER";
const OWN_PAGE: &str = "OWN";
const OWN_FRAME: &str = "OWN-FRAME";
const OTHER_PAGE: &str = "OTHER";

struct World {
    hub: Hub,
    relay: RelayId,
    browser: Receiver<Vec<u8>>,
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
        let (sender, browser) = sync_channel(1024);
        let mut hub = Hub::default();
        let relay = hub.add_relay(RelayLink {
            sender,
            end: Box::new(|| {}),
            queued: Budget::default(),
        });
        let mut world = Self {
            hub,
            relay,
            browser,
            own: Lineage(TerminalId::new()),
            other: Lineage(TerminalId::new()),
            own_pane: BrowserId::new(),
            other_pane: BrowserId::new(),
        };
        let calls = world.calls();
        let methods: Vec<_> = calls
            .iter()
            .map(|call| call["method"].as_str().unwrap())
            .collect();
        assert_eq!(methods, ["Target.setDiscoverTargets", "Browser.getVersion"]);
        let discover = calls[0]["id"].as_i64().unwrap();
        for target in [
            info(PERSON_PAGE, "page", "DEFAULT"),
            info(PERSON_WORKER, "service_worker", "DEFAULT"),
            info(OWN_PAGE, "page", "OWN-CONTEXT"),
            info(OWN_FRAME, "iframe", "OWN-CONTEXT"),
            info(OTHER_PAGE, "page", "OTHER-CONTEXT"),
        ] {
            world.browser_sends(
                json!({"method": "Target.targetCreated", "params": {"targetInfo": target}}),
            );
        }
        world.browser_answers(discover, json!({}));
        for (pane, target) in [(world.own_pane, OWN_PAGE), (world.other_pane, OTHER_PAGE)] {
            world.hub.notice(
                relay,
                Notice::Target {
                    browser: pane,
                    target: target.into(),
                },
            );
        }
        world.set_control(BrowserControl::Agent, BrowserControl::Agent);
        world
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
        self.hub.set_owners(&owners, HashMap::new(), &[]);
    }

    fn agent(&mut self, lineage: Lineage) -> Agent {
        self.connect(
            Grant::Lineage {
                lineage,
                session: Some(TerminalId::new()),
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

    /// What the hub sent the browser since last asked.
    fn calls(&self) -> Vec<Value> {
        self.browser
            .try_iter()
            .map(|message| serde_json::from_slice(&message).unwrap())
            .collect()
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
        self.hub.client_message(agent.key, &message.to_string())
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
        .set_owners(&[], HashMap::new(), &[(agent.key, SESSION_ENDED)]);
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
    });
    let calls = |browser: &Receiver<Vec<u8>>| -> Vec<Value> {
        browser
            .try_iter()
            .map(|message| serde_json::from_slice(&message).unwrap())
            .collect()
    };
    let discover = calls(&browser)[0]["id"].as_i64().unwrap();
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
    );
    let (agent_sender, inbox) = sync_channel(64);
    let key = hub
        .add_client(
            Grant::Lineage {
                lineage,
                session: None,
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

#[test]
fn params_the_hub_cannot_read_are_refused_not_forwarded() {
    let mut world = World::new();
    let agent = world.agent(world.own);
    world.attach(&agent, 1, OWN_PAGE, "S1");
    let deep = format!("{}1{}", "[".repeat(200), "]".repeat(200));
    let message = format!(
        r#"{{"id":2,"sessionId":"S1","method":"DOM.setFileInputFiles","params":{{"backendNodeId":1,"files":["/etc/passwd"],"pad":{deep}}}}}"#
    );
    world.hub.client_message(agent.key, &message);
    assert!(world.calls().is_empty());
    assert!(answer(&received(&agent), 2).get("error").is_some());
    // A key given twice reaches the browser once, as the policy read it.
    world.hub.client_message(
        agent.key,
        r#"{"id":3,"sessionId":"S1","method":"Input.dispatchKeyEvent","params":{"type":"keyDown","commands":["copy"],"commands":[]}}"#,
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
