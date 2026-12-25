use super::{LocalHandle, Snapshot, Update, preflight, prepare_python_provider_fixture, until};
use crate::{
    agent::Provider,
    chat::{Command, ItemContent, Launch, PromptMode, Role, Session, protocol},
    model::{LaunchRecipe, TerminalId},
};
use std::{collections::BTreeMap, fs, os::unix::fs::PermissionsExt as _, time::Duration};

#[test]
fn an_antigravity_chat_checks_its_file_sign_in_without_replaying_the_prompt() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    prepare_python_provider_fixture(&root);
    let agent = root.join("agy");
    fs::write(
        &agent,
        include_str!("../../../../../../tests/fixtures/fake-acp-agent.py"),
    )
    .unwrap();
    fs::set_permissions(&agent, fs::Permissions::from_mode(0o700)).unwrap();
    let state = root.join("state");
    fs::create_dir(&state).unwrap();
    let home = root.join(".gemini");
    let sign_in = crate::agent::antigravity::oauth_token(&home);
    fs::create_dir_all(sign_in.parent().unwrap()).unwrap();
    fs::write(&sign_in, b"fixture sign-in record").unwrap();

    let trace = root.join("trace");
    let launch = Launch {
        provider: Provider::Antigravity,
        recipe: LaunchRecipe {
            program: agent.to_string_lossy().into_owned(),
            arguments: Vec::new(),
            working_directory: root.clone(),
            environment: BTreeMap::from([
                ("HOME".into(), root.to_string_lossy().into_owned()),
                (
                    "FAKE_ACP_STATE".into(),
                    state.to_string_lossy().into_owned(),
                ),
                ("FAKE_ACP_LOG".into(), trace.to_string_lossy().into_owned()),
            ]),
            unset_environment: Default::default(),
        },
        session_id: None,
        draft_model: None,
    };
    let source = Session {
        id: TerminalId::new(),
        launch,
        proof: None,
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    };
    let (spec, mut adapter) = protocol::create(&source.launch).unwrap();
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let (finished, completed) = crossbeam_channel::unbounded();
    let handle = LocalHandle::start_owned(
        spec,
        adapter,
        initial,
        store,
        source,
        BTreeMap::new(),
        None,
        move |update| {
            if let Update::LoginVerificationFinished { recovered } = update {
                let _ = finished.send(recovered);
            }
        },
    )
    .unwrap();
    let original = until(&handle, |snapshot| snapshot.ready).session_id;

    let signed_out = state.join("signed-out");
    fs::write(&signed_out, b"").unwrap();
    let send = |text: &str| {
        handle
            .command(Command::Prompt {
                text: text.into(),
                attachments: Vec::new(),
                mode: PromptMode::Send,
            })
            .unwrap();
    };
    send("Keeper message");
    let refused = until(&handle, |snapshot| {
        !snapshot.busy && snapshot.error.is_some()
    });
    let failure = refused.error.clone().unwrap();
    assert!(crate::chat::requires_sign_in(
        Provider::Antigravity,
        &failure
    ));
    assert_eq!(
        refused
            .items
            .iter()
            .filter(|item| {
                item.role == Role::User
                    && matches!(
                        &item.content,
                        ItemContent::Text { text, .. } if text == "Keeper message"
                    )
            })
            .count(),
        1,
    );
    assert!(
        handle
            .command(Command::ResumeAfterLogin {
                failure: failure.clone(),
                expected: Some(crate::account::Identity {
                    email: Some("not-confirmed@example.invalid".into()),
                    organization: None,
                    plan: None,
                    disputed_by: None,
                }),
            })
            .is_err()
    );
    assert_eq!(
        handle.snapshot(None).unwrap().error.as_deref(),
        Some(failure.as_str()),
    );

    let unconfirmed =
        crate::chat::sign_in_verification_failure(&failure, super::super::login_probe::UNCONFIRMED);
    assert!(crate::chat::requires_sign_in(
        Provider::Antigravity,
        &unconfirmed
    ));
    let verify = |recovered: bool| {
        let shown = handle.snapshot(None).unwrap().error.clone().unwrap();
        handle
            .command(Command::ResumeAfterLogin {
                failure: shown,
                expected: None,
            })
            .unwrap();
        // The fixture changes the probe's inputs between checks. A generic
        // snapshot generation can advance before this exact check finishes.
        assert_eq!(
            completed.recv_timeout(Duration::from_secs(5)).unwrap(),
            recovered,
        );
        let snapshot = handle.snapshot(None).unwrap();
        assert_eq!(
            snapshot.error.as_deref(),
            (!recovered).then_some(unconfirmed.as_str()),
            "a check that settles nothing says so instead of seeming to do nothing"
        );
        assert_eq!(snapshot.session_id, original);
        assert_eq!(snapshot.turn_generation, refused.turn_generation);
        snapshot
    };
    verify(false);

    let incompatible = state.join("version");
    fs::write(&incompatible, b"1.5.23").unwrap();
    fs::remove_file(&signed_out).unwrap();
    verify(false);
    fs::remove_file(incompatible).unwrap();

    let retired_home = root.join("retired-home");
    fs::rename(&home, &retired_home).unwrap();
    fs::create_dir_all(sign_in.parent().unwrap()).unwrap();
    fs::write(&sign_in, b"a different account's fixture sign-in").unwrap();
    verify(false);
    fs::remove_dir_all(&home).unwrap();
    fs::rename(retired_home, home).unwrap();

    let recovered = verify(true);
    assert_eq!(
        recovered.items, refused.items,
        "the refused user message remains once"
    );
    let requests = fs::read_to_string(&trace).unwrap();
    let methods: Vec<_> = requests
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter_map(|frame| frame["method"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(
        methods
            .iter()
            .filter(|method| method.as_str() == "session/prompt")
            .count(),
        1
    );
    assert!(!methods.iter().any(|method| method == "session/load"));

    send("New explicit message");
    let replied = |snapshot: &Snapshot| {
        !snapshot.busy
            && snapshot.items.iter().any(|item| {
                item.role == Role::Assistant && matches!(&item.content, ItemContent::Text { text, .. } if text.contains("New explicit message"))
            })
    };
    until(&handle, replied);
    handle.close().unwrap();
}
