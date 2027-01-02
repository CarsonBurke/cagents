//! An open Antigravity chat switching to and from Always proceed, which the
//! provider takes only as a launch switch, through the real pipe.

use super::{LocalHandle, Snapshot, preflight, prepare_python_provider_fixture};
use crate::{
    agent::Provider,
    chat::{ANTIGRAVITY_BYPASS, Command, Launch, PromptMode, Role, Session, protocol},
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

const SWITCH: &str = crate::agent::antigravity::BYPASS_SWITCH;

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

fn launches(state: &Path) -> Vec<Vec<String>> {
    fs::read_to_string(state.join("launches"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn an_open_antigravity_chat_restarts_to_and_from_always_proceed() {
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
    fs::write(state.join("permission-follows-switch"), b"").unwrap();
    // The switch alone doesn't cover edits on an organisation's account.
    fs::write(state.join("organisation-account"), b"").unwrap();
    fs::write(state.join("launches"), b"").unwrap();
    fs::create_dir_all(root.join(".gemini/antigravity-cli")).unwrap();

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
                ("FAKE_ACP_BACKGROUND_SECONDS".into(), "2".into()),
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
    assert_eq!(opened.permission_mode.as_deref(), Some("default"));
    assert!(
        opened
            .capabilities
            .permission_modes
            .iter()
            .any(|mode| mode == ANTIGRAVITY_BYPASS),
        "{:?}",
        opened.capabilities.permission_modes
    );
    assert!(
        !launches(&state)[0]
            .iter()
            .any(|argument| argument == SWITCH)
    );

    let send = |text: &str| {
        let before = handle.snapshot(None).unwrap().turn_generation;
        handle
            .command(Command::Prompt {
                text: text.into(),
                attachments: Vec::new(),
                mode: PromptMode::Send,
            })
            .unwrap();
        before
    };
    let finished = |before: u64| {
        eventually(&handle, |snapshot| {
            snapshot.turn_generation > before && !snapshot.busy && snapshot.ready
        })
    };
    // Asking, the edit waits for approval.
    let edit = "permission to edit the fixture configuration";
    let before = send(edit);
    let asked = eventually(&handle, |snapshot| !snapshot.requests.is_empty());
    handle
        .command(Command::Answer {
            request_id: asked.requests[0].id.clone(),
            action: asked.requests[0].actions[0].id.clone(),
            answers: Vec::new(),
        })
        .unwrap();
    finished(before);

    // A running turn holds the switch until it ends.
    let before = send("Run it in the background");
    eventually(&handle, |snapshot| snapshot.busy);
    handle
        .command(Command::SetPermissionMode {
            mode: ANTIGRAVITY_BYPASS.into(),
        })
        .unwrap();
    // It shows at once, beside the mode the turn goes on in.
    let waiting = eventually(&handle, |snapshot| snapshot.next_permission_mode.is_some());
    assert_eq!(waiting.permission_mode.as_deref(), Some("default"));
    assert_eq!(waiting.permission_mode_ahead(), Some(ANTIGRAVITY_BYPASS));
    // A message queued meanwhile goes to the new process, which no longer
    // asks before the edit.
    handle
        .command(Command::Prompt {
            text: format!("Queued {edit}"),
            attachments: Vec::new(),
            mode: PromptMode::Queue,
        })
        .unwrap();
    assert_eq!(launches(&state).len(), 1);
    let users = |snapshot: &Snapshot| {
        snapshot
            .items
            .iter()
            .filter(|item| item.role == Role::User)
            .count()
    };
    let switched = eventually(&handle, |snapshot| {
        snapshot.turn_generation > before
            && snapshot.ready
            && !snapshot.busy
            && snapshot.queued_messages.is_empty()
            && users(snapshot) == 3
            && snapshot.permission_mode.as_deref() == Some(ANTIGRAVITY_BYPASS)
    });
    assert!(switched.requests.is_empty());
    assert_eq!(switched.next_permission_mode, None);
    assert_eq!(switched.session_id, session);
    assert!(switched.error.is_none(), "{:?}", switched.error);
    let started = launches(&state);
    assert_eq!(started.len(), 2);
    assert_eq!(
        started[1]
            .iter()
            .filter(|argument| *argument == SWITCH)
            .count(),
        1
    );
    let private = |launch: &[String]| {
        let named = launch
            .iter()
            .filter(|argument| *argument == "--cli_dir_name")
            .count();
        assert_eq!(named, 1, "{launch:?}");
        launch.last().unwrap().clone()
    };
    assert_ne!(private(&started[0]), private(&started[1]));

    // Now the same edit proceeds without asking.
    let before = send(edit);
    let proceeded = finished(before);
    assert!(proceeded.requests.is_empty());

    // Asking again moves it to a process without the switch.
    handle
        .command(Command::SetPermissionMode {
            mode: "default".into(),
        })
        .unwrap();
    let asking = eventually(&handle, |snapshot| {
        snapshot.ready
            && !snapshot.busy
            && launches(&state).len() == 3
            && snapshot.permission_mode.as_deref() == Some("default")
    });
    assert_eq!(asking.session_id, session);
    assert_eq!(asking.next_permission_mode, None);
    let started = launches(&state);
    assert!(!started[2].iter().any(|argument| argument == SWITCH));
    assert_ne!(private(&started[1]), private(&started[2]));
    let before = send(edit);
    let asked = eventually(&handle, |snapshot| !snapshot.requests.is_empty());
    handle
        .command(Command::Answer {
            request_id: asked.requests[0].id.clone(),
            action: asked.requests[0].actions[0].id.clone(),
            answers: Vec::new(),
        })
        .unwrap();
    let last = finished(before);

    // The transcript holds each message once: no reopening repeated it.
    assert_eq!(users(&last), 5, "{:?}", last.items);
    assert!(last.error.is_none(), "{:?}", last.error);
}
