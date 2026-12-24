//! What Codex's automatic reviewer kept it from doing.
//!
//! A person can have Codex's approvals decided by a reviewer of its own rather
//! than by them. What it lets through shows as the action it is. What it
//! refuses never runs, so that is told as a block, as Claude's are.
use super::*;

/// The most of a reviewer's reason that is kept.
const REASON_BYTES: usize = 4096;

impl Codex {
    /// A finished review, when it kept the action from running.
    pub(super) fn auto_reviewed(&self, params: &Value) -> Option<Event> {
        let review = &params["review"];
        let unexplained = match review["status"].as_str()? {
            "denied" => "",
            "timedOut" => "Codex's automatic reviewer didn't decide in time.",
            // Allowed, or dropped along with the turn that asked.
            _ => return None,
        };
        let mut reason = review["rationale"]
            .as_str()
            .map(str::trim)
            .filter(|rationale| !rationale.is_empty())
            .unwrap_or(unexplained)
            .to_owned();
        reason.truncate(reason.floor_char_boundary(REASON_BYTES));
        let action = &params["action"];
        Some(Event::PermissionDenied(chat::PermissionDenial {
            tool_use_id: params["reviewId"].as_str()?.to_owned(),
            tool_name: action_name(action),
            tool_input: action_input(action),
            reason,
            reason_type: None,
            agent_id: self.is_child.then(|| self.thread.clone()).flatten(),
        }))
    }
}

fn action_name(action: &Value) -> String {
    match action["type"].as_str() {
        Some("command" | "execve") => "Command",
        Some("writeStdin") => "Input to a command",
        Some("applyPatch") => "File change",
        Some("networkAccess") => "Network access",
        Some("requestPermissions") => "Access request",
        Some("mcpToolCall") => {
            let server = action["connectorName"]
                .as_str()
                .or_else(|| action["server"].as_str());
            // As the transcript names an MCP server's tool.
            match (server, action["toolName"].as_str()) {
                (Some(server), Some(tool)) => return format!("{server} / {tool}"),
                (None, Some(tool)) => return tool.to_owned(),
                (_, None) => "Tool call",
            }
        }
        _ => "Action",
    }
    .into()
}

/// What the action would have done, without the terms Codex files it under.
fn action_input(action: &Value) -> Option<String> {
    let input: serde_json::Map<_, _> = action
        .as_object()?
        .iter()
        .filter(|(key, value)| {
            !value.is_null() && !matches!(key.as_str(), "type" | "source" | "approvalId")
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    (!input.is_empty())
        .then(|| Value::Object(input).to_string())
        .filter(|input| input.len() <= chat::PermissionDenial::INPUT_LIMIT)
}
