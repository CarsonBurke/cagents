//! An open Muse chat switching to and from allowing everything, which it does
//! without Muse's sandbox, fixed as its server starts, through the real pipe.

use super::{LocalHandle, Snapshot, preflight, prepare_python_provider_fixture};
use crate::{
    agent::{Provider, muse::DISABLE_SANDBOX},
    agent_execution::permission::{Confinement, Restriction},
    chat::{Command, Launch, PromptMode, Role, Session, protocol},
    model::{LaunchRecipe, TerminalId},
};
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::PermissionsExt as _,
    path::Path,
    thread,
    time::{Duration, Instant},
};

/// A restart stops one process and opens the conversation in another, so
/// allow more than a single reply's time.
fn eventually(handle: &LocalHandle, predicate: impl Fn(&Snapshot) -> bool) -> Snapshot {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let snapshot = handle.snapshot(None).unwrap();
        if predicate(&snapshot) {
            return snapshot;
        }
        assert!(Instant::now() < deadline, "fixture timed out: {snapshot:?}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// How many times each process the chat has had was told to leave the sandbox.
fn switches(state: &Path) -> Vec<usize> {
    fs::read_to_string(state.join("launches"))
        .unwrap()
        .lines()
        .map(|line| {
            let arguments: Vec<String> = serde_json::from_str(line).unwrap();
            arguments
                .iter()
                .filter(|argument| *argument == DISABLE_SANDBOX)
                .count()
        })
        .collect()
}

#[test]
fn an_open_muse_chat_leaves_its_sandbox_to_allow_everything_and_returns_to_ask() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    prepare_python_provider_fixture(&root);
    let agent = root.join("muse");
    fs::write(
        &agent,
        include_str!("../../../../../../tests/fixtures/fake-acp-agent.py"),
    )
    .unwrap();
    fs::set_permissions(&agent, fs::Permissions::from_mode(0o700)).unwrap();
    let state = root.join("state");
    fs::create_dir(&state).unwrap();
    fs::write(state.join("launches"), b"").unwrap();

    let source = Session {
        id: TerminalId::new(),
        launch: Launch {
            provider: Provider::Muse,
            recipe: LaunchRecipe {
                program: agent.to_string_lossy().into_owned(),
                arguments: ["--approval-mode", "on-request"].map(str::to_owned).into(),
                working_directory: root.clone(),
                environment: BTreeMap::from([
                    ("HOME".into(), root.to_string_lossy().into_owned()),
                    (
                        "XDG_DATA_HOME".into(),
                        root.join("data").to_string_lossy().into_owned(),
                    ),
                    (
                        "FAKE_ACP_STATE".into(),
                        state.to_string_lossy().into_owned(),
                    ),
                ]),
                unset_environment: Default::default(),
            },
            session_id: None,
            draft_model: None,
        },
        proof: None,
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    };
    let (spec, mut adapter) = protocol::create_for_start(&source.launch).unwrap();
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start_owned(
        &Default::default(),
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
    let opened = eventually(&handle, |snapshot| {
        snapshot.ready && snapshot.session_id.is_some()
    });
    let session = opened.session_id.clone();
    assert_eq!(opened.permission_mode.as_deref(), Some("auto"));
    let sandboxed = || Confinement {
        restrictions: vec![Restriction::Sandbox],
        sandbox_lifted: false,
    };
    assert_eq!(handle.confinement(), sandboxed());

    let say = |text: &str| {
        let before = handle.snapshot(None).unwrap().turn_generation;
        handle
            .command(Command::Prompt {
                text: text.into(),
                attachments: Vec::new(),
                mode: PromptMode::Send,
            })
            .unwrap();
        eventually(&handle, |snapshot| {
            snapshot.turn_generation > before && !snapshot.busy && snapshot.ready
        })
    };
    let choose = |mode: &str, processes: usize| {
        handle
            .command(Command::SetPermissionMode { mode: mode.into() })
            .unwrap();
        let chosen = eventually(&handle, |snapshot| {
            switches(&state).len() == processes
                && snapshot.ready
                && !snapshot.busy
                && snapshot.permission_mode.as_deref() == Some(mode)
        });
        assert_eq!(chosen.session_id, session);
        assert!(chosen.error.is_none(), "{:?}", chosen.error);
    };
    say("First");

    choose("bypassPermissions", 2);
    assert_eq!(switches(&state), [0, 1]);
    assert_eq!(
        handle.confinement(),
        Confinement {
            restrictions: Vec::new(),
            sandbox_lifted: true,
        }
    );
    say("Second");

    choose("auto", 3);
    assert_eq!(switches(&state), [0, 1, 0]);
    assert_eq!(handle.confinement(), sandboxed());
    // Another mode that asks is set in the process that runs.
    choose("manual", 3);

    // The transcript holds each message once: no reopening repeated it.
    let last = say("Third");
    let said = last
        .items
        .iter()
        .filter(|item| item.role == Role::User)
        .count();
    assert_eq!(said, 3, "{:?}", last.items);
    assert!(last.error.is_none(), "{:?}", last.error);
}
