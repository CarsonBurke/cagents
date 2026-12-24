//! What a person's Codex hooks did that the conversation would not show.
//!
//! Hooks run around a turn, and Codex reports each in a notification of its
//! own rather than as an item. Most did their work quietly, and need no row.
//! One that refused something does: Codex drops a message a hook blocked
//! without recording it, and starts no item for a tool call one blocked, so
//! neither would leave a trace.
use super::*;

/// How a turn's hook refused, as a sentence before its reason.
fn refusal(event: &str, status: &str) -> Option<&'static str> {
    Some(match (event, status) {
        ("userPromptSubmit", "blocked" | "stopped") => "A hook blocked this message",
        ("preToolUse", "blocked") => "A hook blocked a tool call",
        ("permissionRequest", "blocked") => "A hook refused an approval",
        ("preCompact", "blocked" | "stopped") => "A hook stopped the compaction",
        // One that blocks the end of a turn asks the agent to go on, which
        // the hook's own row in the turn says.
        (_, "stopped") => "A hook stopped the turn",
        _ => return None,
    })
}

impl Codex {
    pub(super) fn hook_completed(&mut self, params: &Value, step: &mut Step) -> Result<(), String> {
        let run = &params["run"];
        let event = run["eventName"].as_str().unwrap_or_default();
        let Some(refused) = refusal(event, run["status"].as_str().unwrap_or_default()) else {
            return Ok(());
        };
        if event == "userPromptSubmit"
            && let Some(input) = self.unrecorded_input.take()
        {
            // Codex keeps nothing of it, so the text the person wrote is
            // shown from what was sent.
            let message = json!({
                "type": "userMessage",
                "id": format!("blocked-{}", uuid::Uuid::new_v4()),
                "content": input,
            });
            let turn = params["turnId"].as_str().unwrap_or("hook");
            step.events.extend(
                parse_item(&message, true, turn)?
                    .into_iter()
                    .map(Event::Item),
            );
        }
        let reasons = run["entries"]
            .as_array()
            .into_iter()
            .flatten()
            // What a hook adds for the model alone.
            .filter(|entry| entry["kind"] != "context")
            .filter_map(|entry| entry["text"].as_str())
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        step.events.push(session_notice(if reasons.is_empty() {
            format!("{refused}.")
        } else {
            format!("{refused}: {reasons}")
        }));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::adapter;
    use super::*;

    fn hook(adapter: &mut Codex, event: &str, status: &str, entries: Value) -> Vec<(Role, String)> {
        adapter
            .receive(json!({"method":"hook/completed","params":{
                "threadId":"thread-exact","turnId":"turn-1",
                "run":{"id":"run","eventName":event,"status":status,"entries":entries},
            }}))
            .unwrap()
            .events
            .into_iter()
            .map(|event| match event {
                Event::Item(Item {
                    role,
                    content: ItemContent::Text { text, .. },
                    ..
                }) => (role, text),
                other => panic!("unexpected {other:?}"),
            })
            .collect()
    }

    fn prompt(adapter: &mut Codex, text: &str) {
        adapter
            .command(Command::Prompt {
                text: text.into(),
                attachments: Vec::new(),
                mode: PromptMode::Send,
            })
            .unwrap();
    }

    #[test]
    fn a_message_a_hook_blocked_stays_with_its_reason() {
        let mut codex = adapter();
        prompt(&mut codex, "ship it");
        let feedback = json!([{"kind":"feedback","text":"No deploys today\n"},
            {"kind":"context","text":"for the model"}]);
        assert_eq!(
            hook(&mut codex, "userPromptSubmit", "blocked", feedback.clone()),
            [
                (Role::User, "ship it".into()),
                (
                    Role::System,
                    "A hook blocked this message: No deploys today".into()
                ),
            ]
        );
        // A second hook refusing the same message doesn't repeat it.
        assert_eq!(
            hook(&mut codex, "userPromptSubmit", "blocked", feedback).len(),
            1
        );
    }

    #[test]
    fn a_message_codex_recorded_is_not_shown_again() {
        let mut codex = adapter();
        prompt(&mut codex, "ship it");
        codex
            .receive(json!({"method":"item/completed","params":{
                "threadId":"thread-exact","turnId":"turn-1",
                "item":{"type":"userMessage","id":"u1","content":[{"type":"text","text":"ship it"}]},
            }}))
            .unwrap();
        assert_eq!(
            hook(&mut codex, "userPromptSubmit", "blocked", json!([])),
            [(Role::System, "A hook blocked this message.".into())]
        );
    }

    #[test]
    fn only_a_refusal_leaves_a_row() {
        let mut codex = adapter();
        let warning = json!([{"kind":"warning","text":"checked"}]);
        for (event, status) in [
            ("preToolUse", "completed"),
            ("postToolUse", "blocked"),
            ("stop", "blocked"),
            ("preToolUse", "failed"),
        ] {
            assert!(hook(&mut codex, event, status, warning.clone()).is_empty());
        }
        assert_eq!(
            hook(&mut codex, "preToolUse", "blocked", warning),
            [(Role::System, "A hook blocked a tool call: checked".into())]
        );
    }
}
