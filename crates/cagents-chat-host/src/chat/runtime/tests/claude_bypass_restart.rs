//! An open Claude chat switching to bypassPermissions, which Claude Code
//! takes only in a process launched in it, through the real pipe.

use super::{LocalHandle, Snapshot, preflight};
use crate::{
    agent::Provider,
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

const BYPASS: &str = "bypassPermissions";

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

fn launches(record: &Path) -> Vec<Vec<String>> {
    fs::read_to_string(record)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "tests/fixtures/chat-composer-claude.sh requires bash 5+, which macOS does not ship by default"
)]
fn an_open_claude_chat_goes_on_in_a_process_launched_in_bypass() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    fs::write(root.join(".cagents-fixture-root"), "").unwrap();
    let config = root.join("config");
    fs::create_dir(&config).unwrap();
    // The first turn ends once the mode was chosen during it.
    fs::write(config.join("fixture-first-turn-seconds"), "0\n").unwrap();
    let hold = config.join("fixture-hold-turn");
    fs::write(&hold, "").unwrap();
    let record = root.join("launches");
    fs::write(&record, "").unwrap();
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/chat-composer-claude.sh");
    let claude = root.join("claude");
    fs::write(
        &claude,
        r#"#!/usr/bin/env bash
printf '%s\0' "$@" | jq -Rsc 'split("\u0000")[:-1]' >> "$LAUNCHES"
exec "$FIXTURE" "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&claude, fs::Permissions::from_mode(0o700)).unwrap();

    let source = Session {
        id: TerminalId::new(),
        launch: Launch {
            provider: Provider::Claude,
            recipe: LaunchRecipe {
                program: claude.to_string_lossy().into_owned(),
                arguments: vec!["--permission-mode".into(), "default".into()],
                working_directory: root.clone(),
                environment: BTreeMap::from([
                    ("HOME".into(), root.to_string_lossy().into_owned()),
                    (
                        "CLAUDE_CONFIG_DIR".into(),
                        config.to_string_lossy().into_owned(),
                    ),
                    ("LAUNCHES".into(), record.to_string_lossy().into_owned()),
                    ("FIXTURE".into(), fixture.to_string_lossy().into_owned()),
                    // Whoever runs the test, Claude Code would start in it.
                    ("IS_SANDBOX".into(), "1".into()),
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
        snapshot.ready && snapshot.permission_mode.is_some()
    });
    assert_eq!(opened.permission_mode.as_deref(), Some("manual"));

    let prompt = |text: &str, mode: PromptMode| {
        handle
            .command(Command::Prompt {
                text: text.into(),
                attachments: Vec::new(),
                mode,
            })
            .unwrap();
    };
    let choose = |mode: &str| {
        handle
            .command(Command::SetPermissionMode { mode: mode.into() })
            .unwrap();
    };
    let users = |snapshot: &Snapshot| {
        snapshot
            .items
            .iter()
            .filter(|item| item.role == Role::User)
            .count()
    };

    // A running turn holds the switch, and what is queued behind it, until
    // it ends. The choice shows at once, beside the mode the turn goes on in.
    prompt("Look around", PromptMode::Send);
    let running = eventually(&handle, |snapshot| {
        snapshot.busy && snapshot.session_id.is_some()
    });
    choose(BYPASS);
    prompt("Then tidy up", PromptMode::Queue);
    let waiting = eventually(&handle, |snapshot| {
        snapshot.detail.contains("when this turn ends") && snapshot.next_permission_mode.is_some()
    });
    assert_eq!(waiting.permission_mode.as_deref(), Some("manual"));
    assert_eq!(waiting.permission_mode_ahead(), Some(BYPASS));
    assert_eq!(launches(&record).len(), 1);
    fs::remove_file(&hold).unwrap();

    let switched = eventually(&handle, |snapshot| {
        snapshot.ready
            && !snapshot.busy
            && snapshot.queued_messages.is_empty()
            && users(snapshot) == 2
            && snapshot.permission_mode.as_deref() == Some(BYPASS)
    });
    assert_eq!(switched.next_permission_mode, None);
    assert_eq!(switched.session_id, running.session_id);
    assert!(switched.error.is_none(), "{:?}", switched.error);
    let started = launches(&record);
    assert_eq!(started.len(), 2);
    let session = switched.session_id.as_deref().unwrap();
    assert!(!started[0].iter().any(|argument| argument == BYPASS));
    assert!(started[0].contains(&format!("--session-id={session}")));
    assert!(started[1].contains(&format!("--resume={session}")));
    assert!(
        !started[1]
            .iter()
            .any(|argument| argument.starts_with("--session-id"))
    );
    assert!(started[1].ends_with(&["--permission-mode".into(), BYPASS.into()]));

    // From there every mode is taken by request, in the same process.
    for mode in ["acceptEdits", BYPASS] {
        choose(mode);
        eventually(&handle, |snapshot| {
            snapshot.ready && snapshot.permission_mode.as_deref() == Some(mode)
        });
    }
    prompt("And once more", PromptMode::Send);
    let last = eventually(&handle, |snapshot| !snapshot.busy && users(snapshot) == 3);
    assert_eq!(launches(&record).len(), 2);
    assert!(last.error.is_none(), "{:?}", last.error);
}
