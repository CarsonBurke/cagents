use super::*;
use crate::model::LaunchRecipe;
use serde_json::json;
use std::io::Write as _;

const CHAT: &str = "0199d2a0-0000-7000-8000-000000000001";
const OTHER: &str = "0199d2a0-0000-7000-8000-000000000002";

fn text(lines: &[Value]) -> String {
    lines.iter().map(|line| format!("{line}\n")).collect()
}

fn end(text: &str, bytes: u64) -> End {
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(text.as_bytes()).unwrap();
    End::of(file, bytes).unwrap()
}

fn claude_mode(lines: &[Value]) -> Option<String> {
    claude(&mut end(&text(lines), LOOKS_BACK), CHAT)
}

fn codex_last(lines: &[Value]) -> Option<String> {
    codex(&mut end(&text(lines), LOOKS_BACK), CHAT)
}

/// A line of Claude's transcript, with `more` in it.
fn said(kind: &str, more: Value) -> Value {
    let mut line = json!({
        "type": kind, "sessionId": CHAT, "timestamp": "2026-11-01T00:00:00.000Z",
    });
    let fields = line.as_object_mut().unwrap();
    fields.extend(more.as_object().unwrap().clone());
    line
}

fn sent(mode: &str) -> Value {
    said("user", json!({"permissionMode": mode}))
}

fn calls(id: &str, name: &str) -> Value {
    let call = json!({"type": "tool_use", "id": id, "name": name, "input": {}});
    said("assistant", json!({"message": {"content": [call]}}))
}

fn answers(id: &str, failed: bool) -> Value {
    let result = json!({
        "type": "tool_result", "tool_use_id": id, "is_error": failed, "content": "",
    });
    said("user", json!({"message": {"content": [result]}}))
}

#[test]
fn what_was_sent_last_in_a_claude_chat_names_its_mode() {
    assert_eq!(
        claude_mode(&[
            sent("plan"),
            sent("acceptEdits"),
            calls("a", "Bash"),
            answers("a", false)
        ])
        .as_deref(),
        Some("acceptEdits")
    );
    assert_eq!(claude_mode(&[calls("a", "Bash")]), None);
    assert_eq!(claude_mode(&[]), None);
}

/// A subagent has a mode of its own, and so has another conversation.
#[test]
fn only_the_conversation_itself_names_its_mode() {
    let aside = |more: Value| {
        let mut line = sent("plan");
        line.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        line
    };
    let lines = [
        sent("acceptEdits"),
        aside(json!({"isSidechain": true})),
        aside(json!({"parent_tool_use_id": "a"})),
        aside(json!({"sessionId": OTHER})),
    ];
    assert_eq!(claude_mode(&lines).as_deref(), Some("acceptEdits"));
}

/// Claude goes on in another mode once a plan is approved, and says so only
/// with the next message.
#[test]
fn an_approved_plan_leaves_no_claude_mode_known() {
    let ended = |failed| {
        claude_mode(&[
            sent("plan"),
            calls("a", "ExitPlanMode"),
            answers("a", failed),
        ])
    };
    assert_eq!(ended(false), None);
    assert_eq!(ended(true).as_deref(), Some("plan"));
    let unanswered = [sent("plan"), calls("a", "ExitPlanMode")];
    assert_eq!(claude_mode(&unanswered).as_deref(), Some("plan"));
}

#[test]
fn a_record_that_cannot_be_read_to_the_mode_names_none() {
    let lines = text(&[sent("plan"), calls("a", "Bash")]);
    let broken = format!("{lines}{{\"permissionMode\"\n");
    assert_eq!(claude(&mut end(&broken, LOOKS_BACK), CHAT), None);
    // Too far back, and a line that is still being written.
    assert_eq!(claude(&mut end(&lines, 20), CHAT), None);
    let writing = format!("{lines}{{\"permissionMode\"");
    let mode = claude(&mut end(&writing, LOOKS_BACK), CHAT);
    assert_eq!(mode.as_deref(), Some("plan"));
}

fn thread(id: &str, settings: Value) -> Value {
    json!({"type": "event_msg", "payload": {
        "type": "thread_settings_applied", "thread_id": id, "thread_settings": settings,
    }})
}

fn restricted(entries: Value) -> Value {
    json!({
        "approval_policy": "on-request",
        "active_permission_profile": {"id": ":workspace"},
        "permission_profile": {
            "type": "managed",
            "file_system": {"type": "restricted", "entries": entries},
            "network": "restricted",
        },
    })
}

fn reads() -> Value {
    json!({"path": {"type": "special", "value": {"kind": "root"}}, "access": "read"})
}

fn writes() -> Value {
    json!({"path": {"type": "path", "path": "/project"}, "access": "write"})
}

fn full() -> Value {
    json!({"approval_policy": "never", "permission_profile": {"type": "disabled"}})
}

fn turn(approval: &str, sandbox: &str) -> Value {
    json!({"type": "turn_context", "payload": {
        "approval_policy": approval, "sandbox_policy": {"type": sandbox},
    }})
}

#[test]
fn a_codex_threads_own_settings_name_its_mode() {
    let own = |settings| codex_last(&[thread(CHAT, settings)]);
    assert_eq!(own(full()).as_deref(), Some("yolo"));
    assert_eq!(
        own(restricted(json!([reads()]))).as_deref(),
        Some("readOnly")
    );
    let workspace = restricted(json!([reads(), writes()]));
    assert_eq!(own(workspace.clone()).as_deref(), Some("workspaceWrite"));
    let mut untrusted = workspace.clone();
    untrusted["approval_policy"] = json!("untrusted");
    assert_eq!(own(untrusted).as_deref(), Some("untrusted/workspace-write"));

    // The last ones count, and another thread's never do.
    let lines = [
        thread(CHAT, full()),
        thread(CHAT, workspace),
        thread(OTHER, restricted(json!([reads()]))),
    ];
    assert_eq!(codex_last(&lines).as_deref(), Some("workspaceWrite"));
    assert_eq!(codex_last(&lines[2..]), None);
}

#[test]
fn a_codex_turn_since_counts_only_where_it_allowed_less() {
    let workspace = || thread(CHAT, restricted(json!([reads(), writes()])));
    let since = |turn| codex_last(&[workspace(), turn]);
    let less = since(turn("on-request", "read-only"));
    assert_eq!(less.as_deref(), Some("readOnly"));
    let more = since(turn("never", "danger-full-access"));
    assert_eq!(more.as_deref(), Some("workspaceWrite"));
    let before = [turn("on-request", "read-only"), workspace()];
    assert_eq!(codex_last(&before).as_deref(), Some("workspaceWrite"));
    // Without the thread's own, nothing says whose it was.
    assert_eq!(codex_last(&[turn("on-request", "read-only")]), None);
}

fn named(id: &str, reasoning: Option<&str>) -> Option<LastModel> {
    Some(LastModel {
        id: id.into(),
        reasoning: reasoning.map(str::to_owned),
    })
}

#[test]
fn a_codex_threads_last_settings_or_turn_name_its_model() {
    let model = |lines: &[Value]| codex_model(&mut end(&text(lines), LOOKS_BACK), CHAT);
    let sets = |id, model: &str, effort: Value| {
        thread(id, json!({"model": model, "reasoning_effort": effort}))
    };
    let turn = json!({"type": "turn_context", "payload": {"model": "turned", "effort": "high"}});
    let set = sets(CHAT, "set", json!("low"));
    assert_eq!(
        model(&[set.clone(), turn.clone()]),
        named("turned", Some("high"))
    );
    assert_eq!(model(&[turn.clone(), set]), named("set", Some("low")));
    let aside = sets(OTHER, "aside", json!("low"));
    assert_eq!(
        model(&[sets(CHAT, "set", Value::Null), aside.clone()]),
        named("set", None)
    );
    assert_eq!(model(&[aside]), None);
}

/// A sandbox cagents would name in their place could allow what they forbid.
#[test]
fn codex_permissions_that_no_mode_stands_for_name_none() {
    let denied = json!({"path": {"type": "path", "path": "/secret"}, "access": "deny"});
    let anywhere = json!({
        "path": {"type": "special", "value": {"kind": "root"}}, "access": "write",
    });
    let mut own = restricted(json!([reads()]));
    own["active_permission_profile"]["id"] = json!("mine");
    let mut granular = full();
    granular["approval_policy"] = json!({"granular": {}});
    for settings in [
        restricted(json!([reads(), denied])),
        restricted(json!([anywhere])),
        own,
        granular,
        json!({}),
    ] {
        let lines = [thread(CHAT, settings.clone())];
        assert_eq!(codex_last(&lines), None, "{settings}");
    }
}

/// A mode its provider doesn't take would never arrive, so each name a record
/// can hold is one that provider takes, or none.
#[test]
fn every_mode_a_record_names_is_one_its_provider_takes() {
    for (recorded, taken) in [
        ("default", Some("manual")),
        ("manual", Some("manual")),
        ("acceptEdits", Some("acceptEdits")),
        ("auto", Some("auto")),
        ("plan", Some("plan")),
        ("dontAsk", Some("dontAsk")),
        ("bypassPermissions", Some("bypassPermissions")),
        ("a-later-mode", None),
        ("", None),
    ] {
        assert_eq!(
            claude_mode(&[sent(recorded)]).as_deref(),
            taken,
            "{recorded}"
        );
    }

    let approvals = ["untrusted", "on-request", "on-failure", "never"];
    let sandboxes = ["read-only", "workspace-write", "danger-full-access"];
    let settings = |approval: &str, sandbox: &str| json!({"approval_policy": approval, "sandbox_policy": {"type": sandbox}});
    for approval in approvals {
        for sandbox in sandboxes {
            let mode = codex_mode(&settings(approval, sandbox)).unwrap();
            let pair = spec_mode(Provider::Codex, &mode);
            assert_eq!(pair, format!("{approval}/{sandbox}"));
        }
        for unknown in ["external-sandbox", "workspaceWrite", ""] {
            assert_eq!(codex_mode(&settings(approval, unknown)), None, "{unknown}");
        }
    }
    for unknown in ["on-any-request", "", "never/read-only"] {
        assert_eq!(codex_mode(&settings(unknown, "read-only")), None);
    }
}

/// It is found by the launch alone, as the provider finds it.
#[test]
fn a_codex_rollout_is_found_from_its_launch() {
    let home = tempfile::tempdir().unwrap();
    let launch = |provider| Launch {
        provider,
        recipe: LaunchRecipe {
            program: "codex".into(),
            arguments: Vec::new(),
            working_directory: home.path().into(),
            environment: [("HOME".into(), home.path().to_str().unwrap().into())].into(),
            unset_environment: Default::default(),
        },
        session_id: Some(CHAT.into()),
        draft_model: None,
    };
    let codex = launch(Provider::Codex);
    assert_eq!(last_mode(&codex), None);
    let root = Provider::Codex.session_root(&codex.recipe).unwrap();
    let day = root.join("sessions/2026/11/06");
    std::fs::create_dir_all(&day).unwrap();
    std::fs::write(
        day.join(format!("rollout-2026-11-06T12-00-00-{CHAT}.jsonl")),
        text(&[thread(CHAT, restricted(json!([reads()])))]),
    )
    .unwrap();
    assert_eq!(last_mode(&codex).as_deref(), Some("readOnly"));
    assert_eq!(last_mode(&launch(Provider::Muse)), None);
}
