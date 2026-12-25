use super::*;
use crate::pull_request_signals::{PullRequestKeyOrd, RepoKeyOrd};
use serde_json::json;

fn key(number: u64) -> Reference {
    Reference::PullRequest(PullRequestKeyOrd {
        repository: RepoKeyOrd {
            host: "github.com".into(),
            port: None,
            owner: "o".into(),
            name: "r".into(),
        },
        number,
    })
}

/// A bare `#number` in prose whose message names `message`.
fn bare(number: u64, message: &[RepoKeyOrd]) -> Reference {
    Reference::Bare {
        number,
        message: message.into(),
        numbered: false,
    }
}

fn read(format: Format, subagent: bool, lines: &[Value]) -> Vec<(Reference, Relation, bool)> {
    read_with(&mut Reader::new(format, subagent), lines)
}

fn read_with(reader: &mut Reader, lines: &[Value]) -> Vec<(Reference, Relation, bool)> {
    let mut found = Vec::new();
    for line in lines {
        reader.line(line.to_string().as_bytes(), &mut found);
    }
    found
        .into_iter()
        .map(|found| {
            (
                found.signal.reference,
                found.signal.relation,
                found.by_subagent,
            )
        })
        .collect()
}

fn claude_call(id: &str, name: &str, input: Value) -> Value {
    json!({"type": "assistant", "message": {"content": [
        {"type": "tool_use", "id": id, "name": name, "input": input}
    ]}})
}

fn claude_result(id: &str, content: Value, is_error: bool) -> Value {
    json!({"type": "user", "message": {"content": [
        {"type": "tool_result", "tool_use_id": id, "content": content, "is_error": is_error}
    ]}})
}

#[test]
fn a_claude_command_is_read_with_its_result() {
    let found = read(
        Format::Claude,
        false,
        &[
            claude_call("t1", "Bash", json!({"command": "gh pr create --fill"})),
            json!({"type": "user", "message": {"content": "Please open #7 too"}}),
            claude_result(
                "t1",
                json!([{"type": "text", "text": "https://github.com/o/r/pull/12"}]),
                false,
            ),
        ],
    );
    assert_eq!(
        found,
        vec![
            (bare(7, &[]), Relation::Mentioned, false),
            (key(12), Relation::Created, false),
        ]
    );
}

#[test]
fn a_failed_claude_push_with_no_report_names_nothing() {
    let found = read(
        Format::Claude,
        false,
        &[
            claude_call("t1", "Bash", json!({"command": "git push -q origin feat"})),
            claude_result("t1", json!("fatal: unable to access"), true),
        ],
    );
    assert!(found.is_empty());
}

/// The harness's note that the background command `id` ended.
fn notification(id: &str, status: &str) -> String {
    format!(
        "<task-notification>\n<task-id>b1</task-id>\n<tool-use-id>{id}</tool-use-id>\n\
         <output-file>/tasks/b1.output</output-file>\n<status>{status}</status>\n\
         <summary>Background command \"Push\" ended</summary>\n</task-notification>"
    )
}

#[test]
fn a_claude_command_in_the_background_did_nothing_until_it_worked() {
    let started = "Command running in background with ID: b1. Output is being written to: \
                   /tasks/b1.output. You will be notified when it completes.";
    let moved = "Command did not complete within its 120s timeout and was moved to the \
                 background (ID: b1).";
    let mut structured = claude_result("t1", json!("Running."), false);
    structured["toolUseResult"] = json!({"backgroundTaskId": "b1"});
    let queued = |status: &str| {
        json!({"type": "attachment", "attachment": {"type": "queued_command",
            "commandMode": "task-notification", "prompt": notification("t1", status)}})
    };
    let said =
        |status: &str| json!({"type": "user", "message": {"content": notification("t1", status)}});
    let push = claude_call(
        "t1",
        "Bash",
        json!({"command": "git push origin feat", "run_in_background": true}),
    );
    let pushed = Reference::Branch {
        repository: None,
        name: "feat".into(),
    };
    for result in [
        claude_result("t1", json!(started), false),
        claude_result("t1", json!(moved), false),
        structured,
    ] {
        let started = [push.clone(), result.clone()];
        let mut reader = Reader::work_only(Format::Claude, false);
        assert_eq!(read_with(&mut reader, &started), []);
        // A daemon that starts now has to read the call again.
        assert!(!reader.settled());
        let other = notification("t2", "completed");
        let other = json!({"type": "user", "message": {"content": other}});
        assert_eq!(read_with(&mut reader, &[other]), []);
        let pushed = [(pushed.clone(), Relation::Pushed, false)];
        assert_eq!(read_with(&mut reader, &[queued("completed")]), pushed);
        assert!(reader.settled());
        assert_eq!(read_with(&mut reader, &[said("completed")]), []);

        for (end, count) in [
            (said("completed"), 1),
            (said("failed"), 0),
            (queued("killed"), 0),
        ] {
            let mut reader = Reader::work_only(Format::Claude, false);
            let lines = [push.clone(), result.clone(), end];
            assert_eq!(read_with(&mut reader, &lines).len(), count, "{lines:?}");
            assert!(reader.settled());
        }
        // The chat points at the branch from the start.
        assert_eq!(read(Format::Claude, false, &started), pushed);
    }

    // One that can do no work isn't waited for.
    let mut reader = Reader::work_only(Format::Claude, false);
    let tests = claude_call("t1", "Bash", json!({"command": "cargo test && git status"}));
    read_with(
        &mut reader,
        &[tests, claude_result("t1", json!(started), false)],
    );
    assert!(reader.settled());
}

#[test]
fn claude_edits_point_at_their_directory_s_branch() {
    let edit = claude_call(
        "t1",
        "Edit",
        json!({"file_path": "/w/app/src/main.rs", "old_string": "#1", "new_string": "#2"}),
    );
    let refused = claude_result("t1", json!("String to replace not found in file."), true);
    assert_eq!(read(Format::Claude, false, &[edit.clone(), refused]), []);
    let found = read(
        Format::Claude,
        false,
        &[edit, claude_result("t1", json!("Updated."), false)],
    );
    assert_eq!(
        found,
        vec![(
            Reference::CurrentBranch {
                directory: Some("/w/app/src".into())
            },
            Relation::Edited,
            false
        )]
    );
}

/// Only an edit's files say whether anyone would commit them.
#[test]
fn an_edit_keeps_the_files_it_changed() {
    let mut reader = Reader::work_only(Format::Claude, false);
    let mut found = Vec::new();
    for line in [
        claude_call("t1", "Write", json!({"file_path": "/w/app/src/main.rs"})),
        claude_result("t1", json!("Written."), false),
        claude_call("t2", "Bash", json!({"command": "git commit -qam 'Fix it'"})),
        claude_result("t2", json!(""), false),
    ] {
        reader.line(line.to_string().as_bytes(), &mut found);
    }
    let files = found
        .iter()
        .map(|found| (found.signal.relation, found.origin.files.clone()))
        .collect::<Vec<_>>();
    assert_eq!(
        files,
        [
            (Relation::Edited, vec!["main.rs".to_owned()]),
            (Relation::Edited, Vec::new()),
        ]
    );

    let files = edits(["src/b.rs", "a.rs", "src/c.rs"])
        .into_iter()
        .map(|edit| (edit.signal.reference, edit.files))
        .collect::<Vec<_>>();
    let of = |directory: Option<&str>| Reference::CurrentBranch {
        directory: directory.map(str::to_owned),
    };
    assert_eq!(
        files,
        [
            (of(None), vec!["a.rs".to_owned()]),
            (of(Some("src")), vec!["b.rs".to_owned(), "c.rs".to_owned()]),
        ]
    );
}

#[test]
fn a_message_steered_into_a_claude_turn_mentions_what_it_names() {
    let queued = |origin: &str, text: &str| {
        json!({"type": "attachment", "attachment": {"type": "queued_command",
            "commandMode": "prompt", "origin": {"kind": origin}, "prompt": text}})
    };
    let found = read(
        Format::Claude,
        false,
        &[
            queued("human", "Look at #6 too"),
            queued("coordinator", "Internal note about #7"),
        ],
    );
    assert_eq!(found, vec![(bare(6, &[]), Relation::Mentioned, false)]);
}

#[test]
fn harness_text_and_reads_are_not_mentions() {
    let found = read(
        Format::Claude,
        false,
        &[
            json!({"type": "user", "isMeta": true, "message": {"content": "Skill text about #4"}}),
            json!({"type": "user", "message": {"content": "<command-name>/review</command-name> #5"}}),
            json!({"type": "user", "message": {"content": [{"type": "text",
                "text": "Look at #6<system-reminder>ignore #8</system-reminder>"}]}}),
            json!({"type": "assistant", "message": {"content": [{"type": "thinking",
                "thinking": "maybe #9"}]}}),
            claude_call("t2", "Read", json!({"file_path": "/x"})),
            claude_result("t2", json!("https://github.com/o/r/pull/10"), false),
        ],
    );
    assert_eq!(found, vec![(bare(6, &[]), Relation::Mentioned, false)]);
}

#[test]
fn subagent_lines_and_reports_are_marked_as_such() {
    let found = read(
        Format::Claude,
        true,
        &[
            claude_call("t1", "Bash", json!({"command": "gh pr checkout 3"})),
            claude_result("t1", json!("Switched to branch 'feat'"), false),
        ],
    );
    assert_eq!(
        found,
        vec![(Reference::Number(3), Relation::CheckedOut, true)]
    );
    let sidechain = read(
        Format::Claude,
        false,
        &[
            json!({"type": "assistant", "isSidechain": true, "message": {"content": [
            {"type": "text", "text": "Done: https://github.com/o/r/pull/4"}]}}),
        ],
    );
    assert_eq!(sidechain, vec![(key(4), Relation::Mentioned, true)]);
    // A delegated agent's report reaches the conversation as its result.
    let report = read(
        Format::Claude,
        false,
        &[
            claude_call("a1", "Agent", json!({"prompt": "Review #5"})),
            claude_result(
                "a1",
                json!([{"type": "text", "text": "Reviewed https://github.com/o/r/pull/5"}]),
                false,
            ),
        ],
    );
    assert_eq!(
        report,
        vec![
            (bare(5, &[]), Relation::Mentioned, false),
            (key(5), Relation::Mentioned, false),
        ]
    );
}

#[test]
fn codex_commands_outputs_and_patches_are_read() {
    let found = read(
        Format::Codex,
        false,
        &[
            json!({"type": "response_item", "payload": {"type": "message", "role": "user",
                "content": [{"type": "input_text", "text": "<environment_context>#1</environment_context>"}]}}),
            json!({"type": "response_item", "payload": {"type": "message", "role": "user",
                "content": [{"type": "input_text", "text": "Land #2 please"}]}}),
            json!({"type": "response_item", "payload": {"type": "function_call", "name": "shell",
                "call_id": "c1", "arguments": json!({"command": ["bash", "-lc", "git push origin feat"],
                "workdir": "/w/app"}).to_string()}}),
            json!({"type": "response_item", "payload": {"type": "function_call_output", "call_id": "c1",
                "output": json!({"output": "To github.com:o/r.git\n * [new branch]      feat -> feat\n",
                "metadata": {"exit_code": 0}}).to_string()}}),
            json!({"type": "response_item", "payload": {"type": "custom_tool_call", "name": "apply_patch",
                "call_id": "c2", "input": "*** Begin Patch\n*** Update File: src/a.rs\n@@\n-#3\n+#4\n*** End Patch"}}),
            json!({"type": "response_item", "payload": {"type": "custom_tool_call_output", "call_id": "c2",
                "output": json!({"output": "Success. Updated the following files:\nM src/a.rs\n",
                "metadata": {"exit_code": 0}}).to_string()}}),
            json!({"type": "response_item", "payload": {"type": "function_call", "name": "exec_command",
                "call_id": "c3", "arguments": json!({"cmd": "gh pr merge 2 --squash"}).to_string()}}),
            json!({"type": "response_item", "payload": {"type": "function_call_output", "call_id": "c3",
                "output": "Exit code: 1\nWall time: 1s\nOutput:\nnot mergeable"}}),
        ],
    );
    assert_eq!(
        found,
        vec![
            (bare(2, &[]), Relation::Mentioned, false),
            (
                Reference::Branch {
                    repository: Some(RepoKeyOrd {
                        host: "github.com".into(),
                        port: None,
                        owner: "o".into(),
                        name: "r".into(),
                    }),
                    name: "feat".into()
                },
                Relation::Pushed,
                false
            ),
            (
                Reference::CurrentBranch {
                    directory: Some("src".into())
                },
                Relation::Edited,
                false
            ),
            // The merge failed, so it only named the pull request.
            (Reference::Number(2), Relation::Mentioned, false),
        ]
    );
}

#[test]
fn a_codex_patch_that_was_not_applied_is_not_work() {
    let patch = "*** Begin Patch\n*** Update File: src/a.rs\n*** End Patch";
    let calls = [
        json!({"type": "custom_tool_call", "name": "apply_patch", "call_id": "c1", "input": patch}),
        json!({"type": "function_call", "name": "apply_patch", "call_id": "c1",
            "arguments": json!({"input": patch}).to_string()}),
    ];
    for (output, count) in [
        (
            json!("apply_patch verification failed: Failed to find expected lines"),
            0,
        ),
        (json!("patch rejected by user"), 0),
        (
            json!(json!({"output": "", "metadata": {"exit_code": 1}}).to_string()),
            0,
        ),
        (json!("Exit code: 0\nWall time: 0 seconds\nOutput:\n"), 1),
        (
            json!("Success. Updated the following files:\nM src/a.rs\n"),
            1,
        ),
    ] {
        for call in &calls {
            let kind = format!("{}_output", call["type"].as_str().unwrap());
            let lines = [
                call.clone(),
                json!({"type": kind, "call_id": "c1", "output": output}),
            ]
            .map(|payload| json!({"type": "response_item", "payload": payload}));
            let found = read(Format::Codex, false, &lines);
            assert_eq!(found.len(), count, "{call}: {output}");
        }
    }
}

#[test]
fn unanswered_calls_are_bounded() {
    let mut reader = Reader::new(Format::Claude, false);
    let mut found = Vec::new();
    for index in 0..(PENDING * 3) {
        let line = claude_call(&format!("t{index}"), "Bash", json!({"command": "true"}));
        reader.line(line.to_string().as_bytes(), &mut found);
    }
    assert!(reader.pending.len() <= PENDING);
    reader.line(b"not json", &mut found);
    assert!(found.is_empty());
}

/// What the conversation in `tests/fixtures/conversation-work` says and does.
fn conversation_work() -> Vec<Value> {
    let template = include_str!("../../../../../../tests/fixtures/conversation-work/frames.jsonl");
    template
        .lines()
        .map(|line| {
            serde_json::from_str::<Value>(&line.replace("@PROJECT@", "/w/app"))
                .expect("a frame is JSON")
        })
        .filter(|frame| frame["type"] == "assistant" || frame["type"] == "user")
        .collect()
}

/// Native evidence replays these frames; what they point at is what its Work
/// list shows.
#[test]
fn the_conversation_work_fixture_reads_as_its_documented_work() {
    let lines = conversation_work();
    let repository = RepoKeyOrd {
        host: "github.com".into(),
        port: None,
        owner: "octo-org".into(),
        name: "fixture-app".into(),
    };
    let pull_request = |number| {
        Reference::PullRequest(PullRequestKeyOrd {
            repository: repository.clone(),
            number,
        })
    };
    let pushed = |name: &str| Reference::Branch {
        repository: Some(repository.clone()),
        name: name.into(),
    };
    let edited = |directory: &str| Reference::CurrentBranch {
        directory: Some(format!("/w/app/.worktrees/{directory}")),
    };
    let found = read(Format::Claude, false, &lines)
        .into_iter()
        .map(|(reference, relation, _)| (reference, relation))
        .collect::<Vec<_>>();
    assert_eq!(
        found,
        vec![
            (pull_request(12), Relation::Mentioned),
            (
                bare(29, std::slice::from_ref(&repository)),
                Relation::Mentioned
            ),
            (edited("cache-key/src"), Relation::Edited),
            (pull_request(41), Relation::Created),
            (pushed("fix/cache-key"), Relation::Pushed),
            (edited("cache-key/src"), Relation::Edited),
            (edited("retry-budget/src"), Relation::Edited),
            (pushed("feat/retry-budget"), Relation::Pushed),
            (edited("cache-metrics/src"), Relation::Edited),
            (pushed("feat/cache-metrics"), Relation::Pushed),
            (Reference::Number(35), Relation::Updated),
            (edited("locale-notes/docs"), Relation::Edited),
            (Reference::Number(47), Relation::Mentioned),
            (
                Reference::Branch {
                    repository: None,
                    name: "pr-47-rework".into(),
                },
                Relation::CheckedOut
            ),
            (edited("page-rework/src"), Relation::Edited),
            (pull_request(41), Relation::Mentioned),
            (
                bare(47, std::slice::from_ref(&repository)),
                Relation::Mentioned
            ),
        ]
    );
}

#[test]
fn reading_only_work_misses_none_of_it() {
    let codex = [
        json!({"type": "session_meta", "payload": {"id": "t", "cwd": "/w/app"}}),
        json!({"type": "response_item", "payload": {"type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": "Landing #2"}]}}),
        json!({"type": "response_item", "payload": {"type": "function_call", "name": "shell",
            "call_id": "c1", "arguments": json!({"command": "git push"}).to_string()}}),
        json!({"type": "response_item", "payload": {"type": "function_call_output", "call_id": "c1",
            "output": "To github.com:o/r.git\n * [new branch]      feat -> feat\n"}}),
        json!({"type": "response_item", "payload": {"type": "local_shell_call", "call_id": "c2",
            "action": {"command": ["git", "push"]}}}),
        json!({"type": "response_item", "payload": {"type": "local_shell_call_output",
            "call_id": "c2",
            "output": "To github.com:o/r.git\n * [new branch]      more -> more\n"}}),
        json!({"type": "response_item", "payload": {"type": "custom_tool_call",
            "name": "apply_patch", "call_id": "c3",
            "input": "*** Begin Patch\n*** Update File: src/a.rs\n*** End Patch"}}),
        json!({"type": "response_item", "payload": {"type": "custom_tool_call_output",
            "call_id": "c3", "output": "Success. Updated the following files:\nM src/a.rs\n"}}),
        json!({"type": "response_item", "payload": {"type": "function_call",
            "name": "create_pull_request", "call_id": "c4", "arguments": "{}"}}),
        json!({"type": "response_item", "payload": {"type": "function_call_output", "call_id": "c4",
            "output": "https://github.com/o/r/pull/8"}}),
        json!({"type": "event_msg", "payload": {"type": "item_completed", "item": {
            "type": "CommandExecution", "command": ["/bin/bash", "-lc", "gh pr edit 8 --title A"],
            "cwd": "file:///w/app", "aggregated_output": "https://github.com/o/r/pull/8\n",
            "exit_code": 0}}}),
        json!({"type": "event_msg", "payload": {"type": "item_completed", "item": {
            "type": "FileChange", "status": "completed",
            "changes": {"/w/app/src/b.rs": {}, "/w/app/src/c.rs": {}}}}}),
        json!({"type": "event_msg", "payload": {"type": "item_completed", "item": {
            "type": "McpToolCall", "tool": "create_pull_request", "arguments": {},
            "result": {"content": [{"type": "text", "text": "https://github.com/o/r/pull/9"}]}}}}),
    ];
    // Commits point at no pull request, so only a reader of work has them.
    // The quiet one of #41 isn't among them: its line goes on whether or not
    // it worked, and only the push beside it says that it did.
    for (format, lines, expected, commits) in [
        (Format::Claude, conversation_work(), 12, 2),
        (Format::Codex, codex.to_vec(), 7, 0),
    ] {
        let work = |found: Vec<(Reference, Relation, bool)>| {
            found
                .into_iter()
                .filter(|(_, relation, _)| relation.worked_on())
                .collect::<Vec<_>>()
        };
        let all = work(read(format, false, &lines));
        assert_eq!(all.len(), expected, "{all:#?}");
        let mut reader = Reader::work_only(format, false);
        let read = work(read_with(&mut reader, &lines));
        assert_eq!(read.len(), expected + commits, "{read:#?}");
        for one in &all {
            assert!(read.contains(one), "{one:?} is missing of {read:#?}");
        }
        assert!(reader.settled());
    }
}

#[test]
fn a_forks_copies_are_not_its_work() {
    let pushed = |at: &str| {
        json!({"timestamp": at, "type": "event_msg", "payload": {"type": "item_completed",
            "item": {"type": "CommandExecution", "command": "git push", "exit_code": 0,
            "aggregated_output": "To github.com:o/r.git\n * [new branch]      feat -> feat\n"}}})
    };
    let meta = |more: Value| {
        let mut payload = json!({"id": "t", "cwd": "/w/app"});
        payload
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        json!({"timestamp": "2026-11-01T10:00:00Z", "type": "session_meta", "payload": payload})
    };
    let count =
        |lines: &[Value]| read_with(&mut Reader::work_only(Format::Codex, false), lines).len();
    let (copied, own) = (
        pushed("2026-11-01T10:00:01Z"),
        pushed("2026-11-01T10:00:09Z"),
    );
    let forked = meta(json!({"forked_from_id": "s"}));
    // The original's own first line is copied too.
    let original = meta(json!({}));
    assert_eq!(count(&[forked.clone(), original, copied.clone()]), 0);
    assert_eq!(count(&[forked, copied.clone(), own]), 1);
    assert_eq!(count(&[meta(json!({})), copied]), 1);

    let mut call = claude_call("t1", "Edit", json!({"file_path": "/w/app/a.rs"}));
    let count = |call: &Value| {
        let mut reader = Reader::work_only(Format::Claude, false);
        let result = claude_result("t1", json!("Updated."), false);
        read_with(&mut reader, &[call.clone(), result]).len()
    };
    assert_eq!(count(&call), 1);
    call["forkedFrom"] = json!({"sessionId": "s", "messageUuid": "m"});
    assert_eq!(count(&call), 0);
}

#[test]
fn a_codex_thread_names_those_it_started_but_not_its_parent() {
    let mut reader = Reader::work_only(Format::Codex, false);
    let item = |item: Value| json!({"type": "event_msg", "payload": {"type": "item_completed", "item": item}});
    read_with(
        &mut reader,
        &[
            json!({"type": "session_meta", "payload": {"id": "t", "parent_thread_id": "p"}}),
            item(json!({"type": "SubAgentActivity", "agent_thread_id": "a"})),
            item(json!({"type": "CollabAgentToolCall", "receiver_thread_ids": ["b", "p"]})),
        ],
    );
    assert_eq!(reader.take_threads(), ["a", "b"].map(str::to_owned).into());
    assert!(reader.take_threads().is_empty());
}
