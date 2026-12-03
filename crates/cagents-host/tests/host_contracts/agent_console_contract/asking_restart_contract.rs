use super::*;
use cagents::{
    agent::Provider,
    chat::{ANTIGRAVITY_BYPASS, Command, PromptMode, Snapshot},
    model::TerminalId,
};

#[test]
fn antigravity_restarts_under_asking_with_an_exact_saved_identity() {
    if retained_fixture::run_isolated() {
        return;
    }
    let fixture = Fixture::with_claude();
    let marks = fixture.install_antigravity();
    fs::write(marks.join("enforce-agy-policy"), "").unwrap();
    let root = fixture.root.path();
    let home = root.join("home");
    let settings = home.join(".gemini/antigravity-cli/settings.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    let ambient = br#"{"toolPermission":"always-proceed"}"#;
    fs::write(&settings, ambient).unwrap();
    let config = root.join("project/config.toml");
    fs::write(&config, "debug = false\n").unwrap();

    let project = root.join("project");
    let project = project.to_str().unwrap();
    fixture.cli(&["project", "open", project]);
    let accepted = fixture.cli(&[
        "agent",
        "spawn",
        "--provider",
        "agy",
        "--repository",
        project,
        "--surface",
        "chat",
        "--prompt",
        "Initialize the conversation",
    ]);
    let agent = accepted["agent"]["id"].as_str().unwrap();
    let run = accepted["run"]["id"].as_str().unwrap();
    fixture.wait(&["agent", "wait", run, "--timeout", "10"], 0);

    let mut wire = ChatWire::connect(&fixture.socket_path());
    let ServerResponse::ChatListed { sessions } = wire.request(ClientRequest::ChatList) else {
        panic!("expected the private daemon's conversation inventory");
    };
    let source = sessions
        .into_iter()
        .find(|session| session.launch.provider == Provider::Antigravity)
        .expect("the managed Antigravity conversation");
    let chat_id = source.id;
    wire.attach_visible(source.clone());
    wait_for(&mut wire, chat_id, |snapshot| {
        snapshot.ready && snapshot.permission_mode.as_deref() == Some(ANTIGRAVITY_BYPASS)
    });

    prompt(&mut wire, chat_id, "permission");
    let first = wait_for(&mut wire, chat_id, |snapshot| {
        !snapshot.busy
            && snapshot.items.iter().any(|item| {
                matches!(
                    &item.content, cagents::chat::ItemContent::Text { text, .. }
                        if text == "Turned on debugging in config.toml."
                )
            })
    });
    assert!(first.requests.is_empty());
    assert_eq!(fs::read_to_string(&config).unwrap(), "debug = true\n");
    fs::write(&config, "debug = false\n").unwrap();
    prompt(&mut wire, chat_id, "hold");
    let busy = wait_for(&mut wire, chat_id, |snapshot| snapshot.busy);
    assert!(wire.try_request(restart(&source, busy.generation)).is_err());
    command(&mut wire, chat_id, Command::Interrupt);
    let idle = wait_for(&mut wire, chat_id, |snapshot| !snapshot.busy);
    assert_eq!(idle.permission_mode.as_deref(), Some(ANTIGRAVITY_BYPASS));
    assert!(
        wire.try_request(restart(&source, idle.generation - 1))
            .is_err()
    );

    let request = restart(&source, idle.generation);
    let signed_out = marks.join("signed-out");
    fs::write(&signed_out, "").unwrap();
    assert!(wire.try_request(request.clone()).is_err());
    let handoff = wire.try_request(ClientRequest::ChatReturnTerminal { chat_id });
    assert!(
        handoff.unwrap_err().message.contains("Finish that restart"),
        "a stopped source must never hand off its old bypass policy"
    );
    assert!(
        wire.try_request(ClientRequest::ChatResumeDirect {
            source: source.clone(),
            execution_environment: Default::default(),
        })
        .is_err(),
        "the asking receipt is only used by the operation that owns its dispatch gate"
    );
    fs::remove_file(signed_out).unwrap();

    let ServerResponse::ChatAttached { session, snapshot } = wire.request(request.clone()) else {
        panic!("the exact asking replacement did not attach");
    };
    assert_eq!(session, source);
    assert_eq!(snapshot.session_id, source.launch.session_id);
    assert_eq!(snapshot.permission_mode.as_deref(), Some("default"));
    assert!(matches!(
        wire.request(request),
        ServerResponse::ChatAttached { session: again, .. } if again == session
    ));
    wire.request(ClientRequest::ChatVisibility {
        chat_id,
        visible: true,
    });
    prompt(&mut wire, chat_id, "permission");
    let waiting = wait_for(&mut wire, chat_id, |snapshot| !snapshot.requests.is_empty());
    let choice = waiting.requests[0]
        .actions
        .iter()
        .find(|action| action.id == "cancel")
        .expect("the provider should ask before the edit");
    command(
        &mut wire,
        chat_id,
        Command::Answer {
            request_id: waiting.requests[0].id.clone(),
            action: choice.id.clone(),
            answers: Vec::new(),
        },
    );
    wait_for(&mut wire, chat_id, |snapshot| {
        !snapshot.busy && snapshot.requests.is_empty()
    });
    assert_eq!(fs::read_to_string(&config).unwrap(), "debug = false\n");
    let sent = fixture.cli(&[
        "agent",
        "send",
        agent,
        "Continue the same managed conversation",
        "--wait",
        "--timeout",
        "10",
    ]);
    assert_eq!(sent["run"]["state"], "Succeeded", "{sent}");
    fixture.cli(&["agent", "close", agent]);

    // Reopen with the original saved launch while its account still always
    // proceeds by default. The conversation remembers asking.
    let reopened = start(
        &mut wire,
        Session {
            id: TerminalId::new(),
            proof: None,
            ..source
        },
    );
    let ready = wait_for(&mut wire, reopened.id, |snapshot| snapshot.ready);
    assert_eq!(ready.permission_mode.as_deref(), Some("default"));
    assert_eq!(ready.session_id, reopened.launch.session_id);
    assert_eq!(fs::read(settings).unwrap(), ambient);
    wire.request(ClientRequest::ChatClose {
        chat_id: reopened.id,
    });
}

fn start(wire: &mut ChatWire, session: Session) -> Session {
    let ServerResponse::ChatAttached { session, .. } = wire.request(ClientRequest::ChatStart {
        session,
        source: None,
        terminate_source: false,
        execution_environment: Default::default(),
    }) else {
        panic!("expected the exact native chat attachment");
    };
    wire.request(ClientRequest::ChatVisibility {
        chat_id: session.id,
        visible: true,
    });
    session
}

fn command(wire: &mut ChatWire, chat_id: TerminalId, command: Command) {
    assert!(matches!(
        wire.request(ClientRequest::ChatCommand { chat_id, command }),
        ServerResponse::Accepted
    ));
}

fn prompt(wire: &mut ChatWire, chat_id: TerminalId, text: &str) {
    command(
        wire,
        chat_id,
        Command::Prompt {
            text: text.into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        },
    );
}

fn restart(source: &Session, idle_generation: u64) -> ClientRequest {
    ClientRequest::ChatRestartAntigravityAsking {
        source: Box::new(source.clone()),
        idle_generation,
    }
}

fn wait_for(
    wire: &mut ChatWire,
    chat_id: TerminalId,
    when: impl Fn(&Snapshot) -> bool,
) -> Snapshot {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let ServerResponse::ChatSnapshot {
            snapshot: Some(snapshot),
            ..
        } = wire.request(ClientRequest::ChatRead {
            chat_id,
            after_generation: None,
        })
        else {
            panic!("expected a snapshot of the exact conversation");
        };
        if when(&snapshot) {
            return snapshot;
        }
        assert!(
            Instant::now() < deadline,
            "Antigravity did not reach the expected state"
        );
        thread::sleep(Duration::from_millis(20));
    }
}
