//! The steps with other agents a saved rollout holds, as the live chat reads
//! them.
//!
//! A rollout records the app-server's items under Codex's own spelling, and
//! the calls behind them as the model made them. Either is put back into the
//! app-server's shape and read by the live conversation's own reader, so a
//! saved step says what it said live.
use serde_json::{Map, Value, json};

use super::parse_item;
use crate::chat::{ItemContent, Role};

/// A `CollabAgentToolCall` or `SubAgentActivity` turn item. `None` for an
/// activity that shows nothing: an agent's report has a record of its own.
pub(super) fn item(item: &Value) -> Option<(Role, ItemContent)> {
    let live = match item["type"].as_str()? {
        "CollabAgentToolCall" => {
            let mut states = Map::new();
            if let Some(recorded) = item["agents_states"].as_object() {
                for (agent, status) in recorded {
                    states.insert(agent.clone(), state(status));
                }
            }
            json!({
                "type": "collabAgentToolCall",
                "tool": camel(item["tool"].as_str().unwrap_or("agent")),
                "status": camel(item["status"].as_str().unwrap_or("completed")),
                "prompt": item["prompt"],
                "receiverThreadIds": item["receiver_thread_ids"],
                "agentsStates": states,
            })
        }
        "SubAgentActivity" if item["kind"] != "completed" => json!({
            "type": "subAgentActivity",
            "kind": item["kind"],
            // A record without the thread still names the agent's path.
            "agentThreadId": item["agent_thread_id"].as_str().or(item["agent_path"].as_str()),
            "agentPath": item["agent_path"],
            "model": item["model"],
            "reasoningEffort": item["reasoning_effort"],
        }),
        _ => return None,
    };
    read(live)
}

/// A call the model made that no item describes, by the tool's `name` and
/// `arguments` and, where it has answered, what it `returned`. `None` when
/// the tool reaches no agent.
pub(super) fn call(
    name: &str,
    arguments: &str,
    returned: Option<&str>,
) -> Option<(Role, ItemContent)> {
    let arguments = serde_json::from_str::<Value>(arguments).unwrap_or_default();
    let listed = |key: &str| arguments[key].as_array().into_iter().flatten();
    let tool = match name {
        "spawn_agent" | "send_input" | "close_agent" | "resume_agent" | "send_message"
        | "followup_task" | "interrupt_agent" | "list_agents" => camel(name),
        "wait_agent" => "wait".into(),
        // The third version's name for it.
        "stop_agent" => "interruptAgent".into(),
        // Code mode has a `wait` of its own, for a cell that yielded.
        "wait" if arguments["ids"].is_array() || arguments["targets"].is_array() => "wait".into(),
        _ => return None,
    };
    let reply = returned
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .filter(Value::is_object);
    let replied = reply.as_ref().unwrap_or(&Value::Null);

    // Codex's second multi-agent version addresses agents by path, and has
    // the model encrypt what it tells them.
    let by_path = arguments["task_name"].is_string()
        || matches!(
            name,
            "send_message" | "followup_task" | "interrupt_agent" | "stop_agent"
        );
    let mut states = Map::new();
    if name == "spawn_agent" {
        let path = replied["task_name"]
            .as_str()
            .or(arguments["task_name"].as_str());
        if let Some(agent) = replied["agent_id"].as_str().or(path) {
            let started = json!({
                "agentPath": path,
                "model": arguments["model"],
                "reasoningEffort": arguments["reasoning_effort"],
            });
            states.insert(agent.to_owned(), started);
        }
    }
    // A wait answers with a status for each agent, a resume with its one's.
    if name == "resume_agent" {
        if let Some(agent) = arguments["id"].as_str() {
            states.insert(agent.to_owned(), state(&replied["status"]));
        }
    } else {
        for (agent, status) in replied["status"].as_object().into_iter().flatten() {
            states.insert(agent.clone(), state(status));
        }
    }
    for agent in [&arguments["target"], &arguments["id"]]
        .into_iter()
        .chain(listed("targets"))
        .chain(listed("ids"))
        .filter_map(Value::as_str)
    {
        if by_path {
            let known = crate::chat::codex_agent_task(agent);
            states
                .entry(known.unwrap_or_else(|| agent.to_owned()))
                .or_insert_with(|| json!({"agentPath": agent}));
        } else {
            states.entry(agent).or_insert_with(|| json!({}));
        }
    }

    // Codex answers a call that failed with its reason alone, and one that
    // was cut short with its turn by saying so.
    let refused = returned
        .map(str::trim)
        .filter(|text| reply.is_none() && !text.is_empty());
    let stopped = refused.is_some_and(|text| {
        text == "aborted"
            || text.starts_with("aborted by user")
            || text.starts_with("aborted before ")
    });
    let reason = refused.filter(|_| !stopped);
    // Codex counts a wait as failed where an agent it waited for did.
    let agent_failed = tool == "wait"
        && states
            .values()
            .any(|state| matches!(state["status"].as_str(), Some("errored" | "notFound")));
    let unnamed = states.is_empty();
    if let Some(reason) = reason {
        if tool == "wait" {
            // An agent's message is what it answered the wait with, and none
            // of them said this.
            if let Some(state) = states.values_mut().next() {
                state["waitError"] = reason.into();
            }
        } else {
            for state in states.values_mut() {
                state["status"] = "errored".into();
                state["message"] = reason.into();
            }
        }
    }
    let prompt = (!by_path)
        .then(|| {
            arguments["message"].as_str().map_or_else(
                || {
                    let parts = listed("items").filter_map(|part| part["text"].as_str());
                    parts.collect::<Vec<_>>().join("\n")
                },
                str::to_owned,
            )
        })
        .unwrap_or_default();
    let mut read = read(json!({
        "type": "collabAgentToolCall",
        "tool": tool,
        "status": if stopped {
            "interrupted"
        } else if reason.is_some() || agent_failed {
            "failed"
        } else {
            "completed"
        },
        "prompt": prompt,
        "agentsStates": states,
    }))?;
    if let (true, Some(reason), ItemContent::Tool { output, .. }) = (unnamed, reason, &mut read.1) {
        reason.clone_into(output);
    }
    Some(read)
}

/// The live conversation's reading of `value`, whose ID the caller gives.
fn read(mut value: Value) -> Option<(Role, ItemContent)> {
    value["id"] = "recorded".into();
    let item = parse_item(&value, true, "").ok()?.into_iter().next()?;
    Some((item.role, item.content))
}

/// An agent's recorded status, `"running"` or `{"completed": "Done."}`.
fn state(recorded: &Value) -> Value {
    if let Some(status) = recorded.as_str() {
        return json!({"status": camel(status)});
    }
    match recorded.as_object().and_then(|status| status.iter().next()) {
        Some((status, message)) => json!({"status": camel(status), "message": message}),
        None => json!({}),
    }
}

/// A recorded `snake_case` name as the app-server spells it.
fn camel(name: &str) -> String {
    let mut spelled = String::with_capacity(name.len());
    for (index, word) in name.split('_').enumerate() {
        let mut letters = word.chars();
        match letters.next() {
            Some(first) if index > 0 => {
                spelled.extend(first.to_uppercase());
                spelled.push_str(letters.as_str());
            }
            _ => spelled.push_str(word),
        }
    }
    spelled
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Provider;
    use crate::chat::coordination::{Act, Coordination, Kind, Text, recognize};
    use crate::chat::{Item, ToolStatus};

    /// What the chat makes of the step, and how it went.
    fn told((role, content): (Role, ItemContent)) -> (Coordination, ToolStatus) {
        let status = content.status().unwrap();
        let step = Item {
            id: "step".into(),
            role,
            content,
            started_at: None,
            at: None,
        };
        (recognize(&step, Provider::Codex).remove(0), status)
    }

    /// Turn items as Codex writes them to a rollout.
    #[test]
    fn a_recorded_step_reads_as_it_did_live() {
        let recorded = |tool: &str, states: Value| {
            told(
                item(&json!({"type":"CollabAgentToolCall","id":"c","tool":tool,
                    "status":"completed","sender_thread_id":"main",
                    "receiver_thread_ids":["thread-a"],"prompt":"Check the docs",
                    "agents_states":states}))
                .unwrap(),
            )
        };
        let agents = || vec!["thread-a".to_owned()];
        let live = json!({"thread-a":"running"});
        let (spawned, status) = recorded("spawn_agent", live.clone());
        assert!(matches!(&spawned.kind, Kind::Spawn(spawn)
            if spawn.agents[0].prompt == Text::Inline("Check the docs".into())));
        assert_eq!(spawned.subagents, agents());
        assert_eq!(status, ToolStatus::Succeeded);
        assert!(
            matches!(recorded("send_input", live.clone()).0.kind, Kind::Message(message)
                if message.body == Text::Inline("Check the docs".into()))
        );
        let (waited, _) = recorded("wait", json!({"thread-a":{"completed":"All good."}}));
        assert_eq!(waited.kind, Kind::Act(Act::Wait { agents: agents() }));
        assert_eq!(waited.outcome.messages[0].body, "All good.");
        for (tool, act) in [
            ("close_agent", Act::Close { agents: agents() }),
            ("resume_agent", Act::Resume { agents: agents() }),
        ] {
            assert_eq!(recorded(tool, live.clone()).0.kind, Kind::Act(act));
        }

        let activity = |kind: &str| {
            item(&json!({"type":"SubAgentActivity","id":"a","kind":kind,
                "agent_thread_id":"thread-a","agent_path":"/root/review_docs",
                "model":"gpt-5","reasoning_effort":"high"}))
        };
        let started = told(activity("started").unwrap()).0;
        assert!(matches!(&started.kind, Kind::Spawn(spawn)
            if spawn.agents[0].description == "Review docs" && spawn.effort == "high"));
        assert!(
            matches!(told(activity("interacted").unwrap()).0.kind, Kind::Message(message)
                if message.to == "Review docs")
        );
        assert_eq!(
            told(activity("interrupted").unwrap()).0.kind,
            Kind::Act(Act::Interrupt {
                agent: "thread-a".into()
            })
        );
        // Its report is a record of its own.
        assert!(activity("completed").is_none());
    }

    /// Calls of a Codex that recorded no items for them.
    #[test]
    fn a_call_without_an_item_says_what_it_did() {
        let (spawned, _) = told(
            call(
                "spawn_agent",
                r#"{"message":"Check the docs","agent_type":"explorer"}"#,
                Some(r#"{"agent_id":"thread-a","nickname":"Ada"}"#),
            )
            .unwrap(),
        );
        assert_eq!(spawned.subagents, ["thread-a"]);
        assert!(matches!(&spawned.kind, Kind::Spawn(spawn)
            if spawn.agents[0].prompt == Text::Inline("Check the docs".into())));
        let (waited, _) = told(
            call(
                "wait",
                r#"{"ids":["thread-a","thread-b"]}"#,
                Some(r#"{"status":{"thread-a":{"completed":"All good."}},"timed_out":false}"#),
            )
            .unwrap(),
        );
        assert_eq!(waited.subagents, ["thread-a", "thread-b"]);
        assert_eq!(waited.outcome.messages.len(), 1);
        // A message Codex keeps encrypted is not shown.
        let (sent, _) = told(
            call(
                "send_message",
                r#"{"target":"/root/review_docs","message":"gAAAA"}"#,
                Some(""),
            )
            .unwrap(),
        );
        assert!(matches!(&sent.kind, Kind::Message(message)
            if message.to == "Review docs" && message.body == Text::Inline(String::new())));
        // One that failed says why.
        let (closed, status) = told(
            call(
                "close_agent",
                r#"{"target":"thread-a"}"#,
                Some("agent with id thread-a not found"),
            )
            .unwrap(),
        );
        assert_eq!(status, ToolStatus::Failed);
        assert_eq!(
            closed.outcome.agent_error.as_deref(),
            Some("agent with id thread-a not found")
        );
        // A wait's failure is its own, not what an agent answered it with.
        let wait = |returned| {
            told(call("wait_agent", r#"{"targets":["thread-a"]}"#, Some(returned)).unwrap())
        };
        let (failed, status) = wait("agent with id thread-a not found");
        assert_eq!(status, ToolStatus::Failed);
        assert_eq!(failed.subagents, ["thread-a"]);
        assert!(failed.outcome.messages.is_empty());
        assert_eq!(
            failed.outcome.agent_error.as_deref(),
            Some("agent with id thread-a not found")
        );
        // So it is where it named no agent, as Codex's second version never
        // does.
        let limit = "timeout_ms must be at most 3600000";
        let (refused, status) = told(call("wait_agent", "{}", Some(limit)).unwrap());
        assert_eq!(status, ToolStatus::Failed);
        assert_eq!(refused.outcome.agent_error.as_deref(), Some(limit));
        // An agent that failed fails the wait for it, and says why itself.
        let (failed, status) = wait(r#"{"status":{"thread-a":{"errored":"Out of quota"}}}"#);
        assert_eq!(status, ToolStatus::Failed);
        assert_eq!(failed.outcome.messages[0].body, "Out of quota");
        // Stop cuts a wait short, which is no failure and no answer.
        for aborted in [
            "aborted by user after 3.1s",
            "aborted before dispatch",
            "aborted",
        ] {
            let (stopped, status) = wait(aborted);
            assert_eq!(status, ToolStatus::Stopped);
            assert_eq!(stopped.subagents, ["thread-a"]);
            assert!(stopped.outcome.messages.is_empty());
            assert_eq!(stopped.outcome.agent_error, None);
        }
        // A resumed agent's status is its own, not a map of agents.
        let (resumed, _) = told(
            call(
                "resume_agent",
                r#"{"id":"thread-a"}"#,
                Some(r#"{"status":{"completed":"Done."}}"#),
            )
            .unwrap(),
        );
        assert_eq!(resumed.subagents, ["thread-a"]);
        // An agent that stops itself leaves only the call.
        let (stopped, _) =
            told(call("stop_agent", r#"{"target":"/root/review_docs"}"#, Some("")).unwrap());
        assert!(matches!(stopped.kind, Kind::Act(Act::Interrupt { .. })));
        let limit = "collab spawn failed: agent thread limit reached";
        let refused = call("spawn_agent", r#"{"message":"More"}"#, Some(limit)).unwrap();
        assert!(
            matches!(refused.1, ItemContent::Tool { output, status: ToolStatus::Failed, .. }
            if output == limit)
        );
        // Code mode's own `wait`, and tools that reach no agent.
        assert!(call("wait", r#"{"cell_id":"1"}"#, None).is_none());
        assert!(call("exec_command", "{}", None).is_none());
    }
}
