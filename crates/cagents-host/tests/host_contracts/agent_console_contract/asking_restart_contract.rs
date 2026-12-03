use super::*;
use cagents::{
    agent::Provider,
    chat::{ANTIGRAVITY_BYPASS, Command, Launch, PromptMode, Snapshot},
    model::{LaunchRecipe, TerminalId},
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

    let mut wire = ChatWire::connect(&fixture.socket_path());
    let mut source = start(
        &mut wire,
        Session {
            id: TerminalId::new(),
            launch: Launch {
                provider: Provider::Antigravity,
                recipe: LaunchRecipe {
                    program: root.join("bin/agy").to_str().unwrap().into(),
                    arguments: vec!["--dangerously-skip-permissions".into()],
                    working_directory: root.join("project"),
                    environment: [("HOME".into(), home.to_str().unwrap().into())].into(),
                    unset_environment: Default::default(),
                },
                session_id: None,
                draft_model: None,
            },
            proof: None,
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        },
    );
    let chat_id = source.id;
    let bypass = wait_for(&mut wire, chat_id, |snapshot| {
        snapshot.ready && snapshot.permission_mode.as_deref() == Some(ANTIGRAVITY_BYPASS)
    });
    source.launch.session_id = bypass.session_id;
    source.native_continuity = bypass.native_continuity;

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
    assert!(matches!(
        wire.request(ClientRequest::ChatClose { chat_id }),
        ServerResponse::ChatClosed { .. }
    ));

    // Reopen by the original saved launch, including its obsolete bypass
    // flag. The remembered asking policy has priority over it.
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
