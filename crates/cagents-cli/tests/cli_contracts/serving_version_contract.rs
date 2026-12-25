//! What an earlier version's chat or terminal still calls once the service
//! doesn't read that version's messages any more.
#![cfg(target_os = "linux")]

use crate::user_fixture;
use cagents::{
    agent_execution::{AUTHORITY_ENV, schedule::TOOLS_ARG, terminal_hook::HOOK_ARG},
    terminal_ipc::{
        OLDEST_PROTOCOL, PROTOCOL_VERSION,
        any_version::{Answer, HELLO, Hello, write_any_version},
    },
};
use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicU16, Ordering},
    },
    thread,
};

/// Answers which version it is, and closes the connection on everything else.
fn serve(listener: UnixListener, tree: PathBuf, protocol: Arc<AtomicU16>) {
    let payload = |stream: &mut UnixStream| -> std::io::Result<Vec<u8>> {
        let mut length = [0; 4];
        stream.read_exact(&mut length)?;
        let mut payload = vec![0; u32::from_be_bytes(length) as usize];
        stream.read_exact(&mut payload)?;
        Ok(payload)
    };
    for stream in listener.incoming() {
        let mut stream = stream.unwrap();
        let Ok(asked) = payload(&mut stream) else {
            continue;
        };
        if serde_json::from_slice::<Value>(&asked).is_ok_and(|asked| asked["ask"] == HELLO) {
            let protocol = protocol.load(Ordering::SeqCst);
            let answer = Answer {
                hello: Some(Hello {
                    protocol,
                    oldest_protocol: protocol,
                    tree: Some(tree.clone()),
                    ..Hello::default()
                }),
                ..Answer::default()
            };
            write_any_version(&mut stream, &answer).unwrap();
        }
    }
}

#[test]
fn what_an_earlier_version_started_is_answered_by_the_serving_versions_cli() {
    if !user_fixture::enter() {
        return;
    }
    let versions = Path::new(&std::env::var_os("HOME").unwrap()).join("versions");
    let own = versions.join("own/bin/cagents");
    let serving = versions.join("serving/bin/cagents");
    for cli in [&own, &serving] {
        fs::create_dir_all(cli.parent().unwrap()).unwrap();
    }
    crate::copy_executable(env!("CARGO_BIN_EXE_cagents"), &own);
    fs::write(
        &serving,
        r#"#!/bin/sh
if [ "$*" = --cagents-schedule-tools ]; then
    read -r call
    case "$call" in *'"id":7'*) ;; *) exit 1 ;; esac
    printf '{"jsonrpc":"2.0","id":7,"result":"%s"}\n' "$CAGENTS_AGENT_AUTHORITY"
    exit
fi
printf '%s\n' "$*" "$CAGENTS_AGENT_AUTHORITY"
cat
"#,
    )
    .unwrap();
    fs::set_permissions(&serving, fs::Permissions::from_mode(0o755)).unwrap();

    let paths = cagents::daemon::RuntimePaths::discover().unwrap();
    fs::create_dir_all(&paths.directory).unwrap();
    fs::set_permissions(&paths.directory, fs::Permissions::from_mode(0o700)).unwrap();
    let listener = UnixListener::bind(&paths.socket).unwrap();
    let protocol = Arc::new(AtomicU16::new(0));
    thread::spawn({
        let (tree, protocol) = (versions.join("serving"), protocol.clone());
        move || serve(listener, tree, protocol)
    });

    let run = |arguments: &[&str], input: &str| {
        let mut child = Command::new(&own)
            .args(arguments)
            .env(AUTHORITY_ENV, "synthetic-agent-token")
            .env("CAGENTS_CONVERSATION_SOCKET", "/nonexistent")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // One that never reads it closes the pipe.
        let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let hook = [HOOK_ARG, "claude", "UserPromptSubmit"];
    let event = r#"{"hook_event_name":"UserPromptSubmit"}"#;
    let calls = format!(
        "{}\n{}\n",
        json!({"jsonrpc":"2.0","id":1,"method":"ping"}),
        json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"CronList"}}),
    );
    let replies = |output: String| -> Vec<Value> {
        output
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    };

    // Newer than this one, and older after going back.
    for other in [PROTOCOL_VERSION + 1, OLDEST_PROTOCOL - 1] {
        protocol.store(other, Ordering::SeqCst);
        assert_eq!(
            run(&["agent", "spawn", "-"], "the instructions"),
            "agent spawn -\nsynthetic-agent-token\nthe instructions"
        );
        assert_eq!(
            run(&hook, event),
            format!("{}\nsynthetic-agent-token\n{event}", hook.join(" "))
        );
        assert_eq!(
            replies(run(&[TOOLS_ARG], &calls)),
            [
                json!({"jsonrpc":"2.0","id":1,"result":{}}),
                json!({"jsonrpc":"2.0","id":7,"result":"synthetic-agent-token"}),
            ]
        );
    }

    // One that this version can speak to is asked by this version, here in vain.
    protocol.store(PROTOCOL_VERSION, Ordering::SeqCst);
    assert_eq!(run(&hook, event), "");
    let answered = replies(run(&[TOOLS_ARG], &calls));
    assert_eq!(answered[1]["result"]["isError"], true, "{answered:?}");
}
