use super::*;
use crate::chat::ForkMade;

const COPY: &str = "4be4d4a9-6a2c-4f0e-9f33-0d1b6a7a5e11";

/// A ready conversation with an agent that advertises `sessions`, and what it
/// told of whether it forks.
fn ready_with(sessions: Value) -> (Acp, bool) {
    let mut acp = adapter(&[], None);
    let initialize = acp.initialize().unwrap();
    let mut capabilities = agy_initialize();
    capabilities["agentCapabilities"]["sessionCapabilities"] = sessions;
    let opened = acp
        .receive(reply(only_write(&initialize), capabilities))
        .unwrap();
    let mut step = acp.receive(reply(only_write(&opened), agy_new())).unwrap();
    let mut events = std::mem::take(&mut step.events);
    while let Some(setting) = step.writes.first().cloned() {
        let options = agy_new()["configOptions"].clone();
        step = acp
            .receive(reply(&setting, json!({"configOptions": options})))
            .unwrap();
        events.append(&mut step.events);
    }
    let offered = events.iter().rev().find_map(|event| match event {
        Event::Capabilities(capabilities) => Some(capabilities.branch),
        _ => None,
    });
    (acp, offered.expect("its capabilities are told"))
}

fn fork(acp: &mut Acp) -> Result<Value, String> {
    acp.command(Command::Branch { id: None })
        .map(|step| only_write(&step).clone())
}

#[test]
fn a_fork_is_offered_where_the_agent_advertises_it() {
    let (mut acp, offered) = ready_with(json!({"close": {}, "resume": {}}));
    assert!(!offered);
    assert!(fork(&mut acp).is_err());

    let (mut acp, offered) = ready_with(json!({"fork": {}}));
    assert!(offered);
    let asked = fork(&mut acp).unwrap();
    assert_eq!(asked["method"], "session/fork");
    assert_eq!(
        asked["params"],
        json!({"sessionId": acp.session_id(), "cwd": "/work/project", "mcpServers": []})
    );
}

/// The copy's process loads it in the agent's own default mode, so the mode
/// this chat has is told first, and only once the agent let go of the copy.
#[test]
fn a_copy_is_let_go_of_then_opens_in_the_mode_of_its_chat() {
    let (mut acp, _) = ready_with(json!({"close": {}, "fork": {}}));
    let session = acp.session_id().to_owned();
    let asked = fork(&mut acp).unwrap();
    assert_eq!(
        fork(&mut acp).unwrap_err(),
        chat::BRANCH_UNDER_WAY,
        "one at a time"
    );
    let made = acp
        .receive(reply(&asked, json!({"sessionId": COPY})))
        .unwrap();
    assert!(made.events.is_empty(), "{:?}", made.events);
    let close = only_write(&made).clone();
    assert_eq!(close["method"], "session/close");
    assert_eq!(close["params"], json!({"sessionId": COPY}));

    // Another window chose a mode meanwhile.
    let chosen = json!({"sessionUpdate": "current_mode_update", "currentModeId": "plan"});
    acp.receive(update(&session, chosen)).unwrap();
    // It opens also where the agent refuses to let go.
    let closed = acp.receive(refusal(&close, -32603, "No")).unwrap();
    assert_eq!(
        closed.events,
        [
            Event::ForkMade(ForkMade {
                id: COPY.into(),
                permission_mode: Some("plan".into()),
                confirmed: false,
                left_to_do: String::new(),
            }),
            Event::Forked(COPY.into()),
        ]
    );
    assert_eq!(acp.session_id(), session, "this chat goes on as it was");
    assert!(fork(&mut acp).is_ok(), "and can be forked again");
}

#[test]
fn a_refused_fork_says_why_and_the_chat_goes_on() {
    let said = |acp: &mut Acp, answer: fn(&Value) -> Value| {
        let asked = fork(acp).unwrap();
        let step = acp.receive(answer(&asked)).unwrap();
        assert!(step.writes.is_empty());
        let [Event::Error { message, fatal }] = &step.events[..] else {
            panic!("{:?}", step.events);
        };
        assert!(!fatal);
        message.clone()
    };
    let (mut acp, _) = ready_with(json!({"close": {}, "fork": {}}));
    assert_eq!(
        said(&mut acp, |asked| refusal(asked, -32603, "Disk full")),
        "Fake ACP agent couldn't fork this chat: Disk full"
    );
    // Neither no name nor this chat's own is a copy.
    for answer in [
        (|asked| reply(asked, json!({}))) as fn(&Value) -> Value,
        |asked| reply(asked, json!({"sessionId": agy_new()["sessionId"]})),
    ] {
        assert_eq!(
            said(&mut acp, answer),
            "Fake ACP agent didn't name the chat it forked."
        );
    }

    // A copy made during a turn would hold half of it.
    prompt(&mut acp, "Go on");
    let busy = fork(&mut acp).unwrap_err();
    assert!(busy.contains("still working"), "{busy}");
}

#[test]
fn a_copy_opens_without_an_answer_to_its_close() {
    let (mut acp, _) = ready_with(json!({"close": {}, "fork": {}}));
    let asked = fork(&mut acp).unwrap();
    let made = acp
        .receive(reply(&asked, json!({"sessionId": COPY})))
        .unwrap();
    let close = only_write(&made).clone();
    let until = acp.observation_deadline().unwrap();
    assert!(acp.observe(until - Duration::from_millis(1)).is_none());
    let opened = acp.observe(until).unwrap();
    assert_eq!(opened.events.last(), Some(&Event::Forked(COPY.into())));
    assert_eq!(acp.observation_deadline(), None);
    // What it answers later opens nothing again.
    assert!(
        acp.receive(reply(&close, json!({})))
            .unwrap()
            .events
            .is_empty()
    );

    // One that is never made doesn't keep another from being asked for.
    fork(&mut acp).unwrap();
    let until = acp.observation_deadline().unwrap();
    let given_up = acp.observe(until).unwrap();
    assert!(
        matches!(&given_up.events[..], [Event::Error { fatal: false, .. }]),
        "{:?}",
        given_up.events
    );
    assert!(fork(&mut acp).is_ok());
}

/// A mode counts from when it is chosen where it allows less, and from when
/// the agent has it where it allows more.
#[test]
fn a_copy_takes_a_stricter_mode_that_is_still_on_its_way() {
    for (has, chosen, expected) in [
        ("accept-edits", "plan", "plan"),
        ("plan", "accept-edits", "plan"),
    ] {
        let (mut acp, _) = ready_with(json!({"close": {}, "fork": {}}));
        let session = acp.session_id().to_owned();
        let told = json!({"sessionUpdate": "current_mode_update", "currentModeId": has});
        acp.receive(update(&session, told)).unwrap();
        let asked = fork(&mut acp).unwrap();
        let made = acp
            .receive(reply(&asked, json!({"sessionId": COPY})))
            .unwrap();
        let close = only_write(&made).clone();
        let mode = chosen.to_owned();
        acp.command(Command::SetPermissionMode { mode }).unwrap();
        let opened = acp.receive(reply(&close, json!({}))).unwrap();
        let [Event::ForkMade(made), Event::Forked(_)] = &opened.events[..] else {
            panic!("{:?}", opened.events);
        };
        assert_eq!(made.permission_mode.as_deref(), Some(expected), "{chosen}");
    }
}
