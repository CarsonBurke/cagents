//! A conversation started from before one of the reader's messages, which a
//! second Claude Code process copies, through the real pipe.

use super::{LocalHandle, Rejection, Snapshot, preflight};
use crate::{
    agent::Provider,
    chat::{Command, Launch, PromptMode, Session, protocol},
    model::{LaunchRecipe, TerminalId},
};
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

const FIRST: &str = "aaaaaaaa-0000-4000-8000-000000000001";
const ANSWER: &str = "aaaaaaaa-0000-4000-8000-000000000002";
const SECOND: &str = "aaaaaaaa-0000-4000-8000-000000000003";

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

fn wait_for(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !path.exists() {
        assert!(Instant::now() < deadline, "no {}", path.display());
        thread::sleep(Duration::from_millis(20));
    }
}

/// The transcript of `session`, wherever its project's folder is.
fn transcript(config: &Path, session: &str) -> PathBuf {
    fs::read_dir(config.join("projects"))
        .unwrap()
        .map(|project| {
            let project = project.unwrap().path();
            project.join(format!("{session}.jsonl"))
        })
        .find(|path| path.exists())
        .expect("the conversation is saved")
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "tests/fixtures/chat-composer-claude.sh requires bash 5+, which macOS does not ship by default"
)]
fn whoever_asks_for_a_copy_hears_once_it_is_made_or_was_not() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    fs::write(root.join(".cagents-fixture-root"), "").unwrap();
    let config = root.join("config");
    fs::create_dir(&config).unwrap();
    fs::write(config.join("fixture-first-turn-seconds"), "0\n").unwrap();
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/chat-composer-claude.sh");
    let claude = root.join("claude");
    // The copy waits for `go`, holds what came up to the point it is given,
    // and fails while `fail` exists.
    fs::write(
        &claude,
        r#"#!/usr/bin/env bash
case " $* " in *" --fork-session "*) ;; *) exec "$FIXTURE" "$@" ;; esac
for argument in "$@"; do
    case "$argument" in
        --resume=*) from=${argument#*=} ;;
        --session-id=*) new=${argument#*=} ;;
        --resume-session-at=*) at=${argument#*=} ;;
    esac
done
: > "$ROOT/asked"
until [ -e "$ROOT/go" ]; do sleep 0.02; done
rm "$ROOT/go" "$ROOT/asked"
[ ! -e "$ROOT/fail" ] || exit 1
source=$(echo "$CLAUDE_CONFIG_DIR"/projects/*/"$from.jsonl")
sed "/\"uuid\":\"$at\"/q" "$source" > "$(dirname "$source")/$new.jsonl"
printf '{"type":"result","subtype":"success","is_error":false,"session_id":"%s"}\n' "$new"
"#,
    )
    .unwrap();
    fs::set_permissions(&claude, fs::Permissions::from_mode(0o700)).unwrap();
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let source = Session {
        id: TerminalId::new(),
        launch: Launch {
            provider: Provider::Claude,
            recipe: LaunchRecipe {
                program: text(&claude),
                arguments: Vec::new(),
                working_directory: root.clone(),
                environment: BTreeMap::from([
                    ("HOME".into(), text(&root)),
                    ("CLAUDE_CONFIG_DIR".into(), text(&config)),
                    ("ROOT".into(), text(&root)),
                    ("FIXTURE".into(), text(&fixture)),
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
    eventually(&handle, |snapshot| snapshot.ready);
    handle
        .command(Command::Prompt {
            text: "Look around".into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        })
        .unwrap();
    let settled = eventually(&handle, |snapshot| {
        snapshot.ready && !snapshot.busy && snapshot.session_id.is_some()
    });
    let session = settled.session_id.unwrap();
    let saved = transcript(&config, &session);
    let record = |kind: &str, id: &str, parent: Option<&str>| {
        let record = serde_json::json!({
            "type": kind, "uuid": id, "parentUuid": parent, "sessionId": session,
            "message": {"role": kind, "content": "Text"},
        });
        format!("{record}\n")
    };
    let conversation = [
        record("user", FIRST, None),
        record("assistant", ANSWER, Some(FIRST)),
        record("user", SECOND, Some(ANSWER)),
    ]
    .concat();
    fs::write(&saved, &conversation).unwrap();

    let branch = |before: &str| handle.branch_before(format!("{before}:0"), "Edited".into());
    thread::scope(|scope| {
        let asker = scope.spawn(|| branch(SECOND));
        wait_for(&root.join("asked"));
        // The answer waits for the copy, and there is one at a time.
        assert!(!asker.is_finished());
        assert_eq!(
            branch(SECOND),
            Err(Rejection::Refused(crate::chat::BRANCH_UNDER_WAY.into()))
        );
        fs::write(root.join("go"), "").unwrap();
        assert_eq!(asker.join().unwrap(), Ok(()));
    });
    let copied = eventually(&handle, |snapshot| snapshot.forked.is_some());
    let copy = fs::read_to_string(transcript(&config, copied.forked.as_ref().unwrap())).unwrap();
    assert!(copy.contains(ANSWER) && !copy.contains(SECOND));
    assert_eq!(fs::read_to_string(&saved).unwrap(), conversation);

    // One that fails says so to its asker, and the conversation goes on.
    fs::write(root.join("fail"), "").unwrap();
    fs::write(root.join("go"), "").unwrap();
    assert_eq!(
        branch(SECOND),
        Err(Rejection::Refused(protocol::BRANCH_FAILED.into()))
    );
    assert!(matches!(branch(FIRST), Err(Rejection::Refused(_))));
    let after = handle.snapshot(None).unwrap();
    assert!(after.error.is_none(), "{:?}", after.error);
    assert_eq!(after.forked, copied.forked);
}
