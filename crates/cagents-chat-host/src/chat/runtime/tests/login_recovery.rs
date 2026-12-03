use super::{LocalHandle, Snapshot, preflight, prepare_python_provider_fixture, until};
use crate::{
    agent::Provider,
    chat::{Command, ItemContent, Launch, PromptMode, Role, Session, protocol},
    model::{LaunchRecipe, TerminalId},
};
use std::{collections::BTreeMap, fs, os::unix::fs::PermissionsExt as _};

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
    let handle = LocalHandle::start_owned(
        spec,
        adapter,
        initial,
        store,
        source,
        BTreeMap::new(),
        None,
        |_| {},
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

    let verify = || {
        handle
            .command(Command::ResumeAfterLogin {
                failure: failure.clone(),
                expected: None,
            })
            .unwrap();
    };
    verify();
    let still_signed_out = until(&handle, |snapshot| snapshot.generation > refused.generation);
    assert_eq!(still_signed_out.error.as_deref(), Some(failure.as_str()));
    assert_eq!(still_signed_out.session_id, original);
    assert_eq!(still_signed_out.turn_generation, refused.turn_generation);

    let incompatible = state.join("version");
    fs::write(&incompatible, b"1.5.23").unwrap();
    fs::remove_file(&signed_out).unwrap();
    verify();
    let wrong_version = until(&handle, |snapshot| {
        snapshot.generation > still_signed_out.generation
    });
    assert_eq!(wrong_version.error.as_deref(), Some(failure.as_str()));
    fs::remove_file(incompatible).unwrap();

    let retired_home = root.join("retired-home");
    fs::rename(&home, &retired_home).unwrap();
    fs::create_dir_all(sign_in.parent().unwrap()).unwrap();
    fs::write(&sign_in, b"a different account's fixture sign-in").unwrap();
    verify();
    let replaced_home = until(&handle, |snapshot| {
        snapshot.generation > wrong_version.generation
    });
    assert_eq!(replaced_home.error.as_deref(), Some(failure.as_str()));
    fs::remove_dir_all(&home).unwrap();
    fs::rename(retired_home, home).unwrap();

    verify();
    let recovered = until(&handle, |snapshot| snapshot.error.is_none());
    assert_eq!(recovered.session_id, original);
    assert_eq!(recovered.turn_generation, refused.turn_generation);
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
