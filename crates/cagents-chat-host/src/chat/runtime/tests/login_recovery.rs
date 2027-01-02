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
        &Default::default(),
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
                    sign_in_address: None,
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

#[test]
fn antigravity_login_recovery_releases_sign_in_held_queue_once_and_keeps_prior_error() {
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
                ("FAKE_ACP_FOREGROUND_SECONDS".into(), "30".into()),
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
        &Default::default(),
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
    until(&handle, |snapshot| snapshot.ready);

    handle
        .command(Command::Prompt {
            text: "foreground".into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        })
        .unwrap();
    until(&handle, |snapshot| snapshot.busy && snapshot.turn_confirmed);
    handle
        .command(Command::Prompt {
            text: "Queued after sign-in".into(),
            attachments: Vec::new(),
            mode: PromptMode::Queue,
        })
        .unwrap();
    until(&handle, |snapshot| snapshot.queued_messages.len() == 1);

    let signed_out = state.join("signed-out");
    fs::write(&signed_out, b"").unwrap();
    fs::write(state.join("release-foreground"), b"").unwrap();

    let refused = until(&handle, |snapshot| {
        !snapshot.busy && snapshot.error.is_some()
    });
    let failure = refused.error.clone().unwrap();
    assert!(crate::chat::requires_sign_in(
        Provider::Antigravity,
        &failure
    ));
    assert_eq!(refused.queued_messages.len(), 1);
    assert_eq!(refused.queued_messages[0].text, "Queued after sign-in");
    assert!(refused.items.iter().any(|item| {
        crate::chat::failure::provider_error_text(Provider::Antigravity, item)
            == Some(failure.as_str())
    }));
    let prompt_count = || {
        fs::read_to_string(&trace)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|frame| frame["method"] == "session/prompt")
            .count()
    };
    assert_eq!(prompt_count(), 1, "queued prompt stayed held on sign-in");

    fs::remove_file(&signed_out).unwrap();
    handle
        .command(Command::ResumeAfterLogin {
            failure: failure.clone(),
            expected: None,
        })
        .unwrap();
    assert!(completed.recv_timeout(Duration::from_secs(10)).unwrap());

    let resumed = until(&handle, |snapshot| {
        !snapshot.busy
            && snapshot.queued_messages.is_empty()
            && snapshot.items.iter().any(|item| {
                item.role == Role::Assistant
                    && matches!(
                        &item.content,
                        ItemContent::Text { text, .. } if text.contains("Queued after sign-in")
                    )
            })
    });
    assert_eq!(resumed.error, None);
    assert_eq!(prompt_count(), 2, "queued prompt was sent exactly once");
    let error_index = resumed
        .items
        .iter()
        .position(|item| {
            crate::chat::failure::provider_error_text(Provider::Antigravity, item)
                == Some(failure.as_str())
        })
        .expect("prior-turn sign-in failure remains recorded");
    let second_prompt_index = resumed
        .items
        .iter()
        .position(|item| {
            item.role == Role::User
                && matches!(
                    &item.content,
                    ItemContent::Text { text, .. } if text == "Queued after sign-in"
                )
        })
        .expect("queued prompt starts turn 2");
    assert!(error_index < second_prompt_index);
    handle.close().unwrap();
}

#[test]
fn antigravity_login_recovery_does_not_release_queue_held_by_stop() {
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
                ("FAKE_ACP_FOREGROUND_SECONDS".into(), "30".into()),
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
        &Default::default(),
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
    until(&handle, |snapshot| snapshot.ready);

    handle
        .command(Command::Prompt {
            text: "foreground".into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        })
        .unwrap();
    until(&handle, |snapshot| snapshot.busy && snapshot.turn_confirmed);
    handle
        .command(Command::Prompt {
            text: "Keep held after stop".into(),
            attachments: Vec::new(),
            mode: PromptMode::Queue,
        })
        .unwrap();
    until(&handle, |snapshot| snapshot.queued_messages.len() == 1);
    handle.command(Command::Interrupt).unwrap();
    let stopped = until(&handle, |snapshot| !snapshot.busy);
    assert_eq!(stopped.queued_messages.len(), 1);
    assert_eq!(stopped.queued_messages[0].text, "Keep held after stop");
    assert!(
        stopped.items.iter().all(|item| {
            crate::chat::failure::provider_error_text(Provider::Antigravity, item).is_none()
        }),
        "stopping a turn must not record a provider error item"
    );

    let signed_out = state.join("signed-out");
    fs::write(&signed_out, b"").unwrap();
    handle
        .command(Command::Slash {
            command: "/compact".into(),
        })
        .unwrap();
    let refused = until(&handle, |snapshot| {
        !snapshot.busy && snapshot.error.is_some()
    });
    let failure = refused.error.clone().unwrap();
    assert!(crate::chat::requires_sign_in(
        Provider::Antigravity,
        &failure
    ));
    assert_eq!(refused.queued_messages.len(), 1);

    fs::remove_file(&signed_out).unwrap();
    handle
        .command(Command::ResumeAfterLogin {
            failure,
            expected: None,
        })
        .unwrap();
    assert!(completed.recv_timeout(Duration::from_secs(10)).unwrap());

    let recovered = handle.snapshot(None).unwrap();
    assert_eq!(recovered.error, None);
    assert!(!recovered.busy);
    assert_eq!(recovered.queued_messages.len(), 1);
    assert_eq!(recovered.queued_messages[0].text, "Keep held after stop");
    let prompts = fs::read_to_string(&trace)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|frame| frame["method"] == "session/prompt")
        .count();
    assert_eq!(prompts, 2, "only the stopped turn and /compact were sent");
    handle.close().unwrap();
}
