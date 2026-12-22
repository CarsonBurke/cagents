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
    let mut reader = Reader::new(format, subagent);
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

#[test]
fn claude_edits_point_at_their_directory_s_branch() {
    let found = read(
        Format::Claude,
        false,
        &[claude_call(
            "t1",
            "Edit",
            json!({"file_path": "/w/app/src/main.rs", "old_string": "#1", "new_string": "#2"}),
        )],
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

/// The native-evidence conversation in `tests/fixtures/conversation-work`
/// replays these frames; what they point at is what its Work list shows.
#[test]
fn the_conversation_work_fixture_reads_as_its_documented_work() {
    let template = include_str!("../../../../../../tests/fixtures/conversation-work/frames.jsonl");
    let lines = template
        .lines()
        .map(|line| {
            serde_json::from_str::<Value>(&line.replace("@PROJECT@", "/w/app"))
                .expect("a frame is JSON")
        })
        .filter(|frame| frame["type"] == "assistant" || frame["type"] == "user")
        .collect::<Vec<_>>();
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
